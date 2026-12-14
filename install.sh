#!/bin/sh
set -eu

fail() {
    printf 'jsloom: %s\n' "$1" >&2
    exit 1
}

download() {
    curl -q --proto '=https' --proto-redir '=https' -fsSL "$release/$1" -o "$tmp/$1"
}

main() {
    case $(uname -s) in
        Darwin) os=macos ;;
        Linux) os=linux ;;
        *) fail 'Supported systems: macOS and Linux. Use install.ps1 on Windows.' ;;
    esac
    case $(uname -m) in
        arm64|aarch64) arch=aarch64 ;;
        x86_64|amd64) arch=x86_64 ;;
        *) fail 'Expected an x86-64 or ARM64 system.' ;;
    esac
    asset=jsl-$os-$arch
    version=${JSLOOM_VERSION:-}
    release=https://github.com/Jelias95/jsloom/releases
    if [ -n "$version" ]; then
        version=${version#v}
        case $version in *[!0-9.]*) fail 'Expected JSLOOM_VERSION=x.y.z.' ;; esac
        printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || fail 'Expected JSLOOM_VERSION=x.y.z.'
        release=$release/download/v$version
    else
        release=$release/latest/download
    fi

    bin=${JSLOOM_INSTALL_DIR:-"$HOME/.local/bin"}
    case $bin in /*) ;; *) fail 'JSLOOM_INSTALL_DIR must be an absolute path.' ;; esac
    dest=$bin/jsl
    if [ -L "$dest" ] || { [ -e "$dest" ] && [ ! -f "$dest" ]; }; then
        fail "Refusing to replace $dest. Choose another JSLOOM_INSTALL_DIR."
    fi
    mkdir -p "$bin"
    tmp=$(mktemp -d "$bin/.jsloom-install.XXXXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    download SHA256SUMS
    download "$asset"
    expected=$(awk -v file="$asset" '$2 == file {print $1}' "$tmp/SHA256SUMS")
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum < "$tmp/$asset")
    else
        actual=$(shasum -a 256 < "$tmp/$asset")
    fi
    [ "$expected" = "${actual%% *}" ] || fail "SHA-256 verification failed for $asset."
    chmod 755 "$tmp/$asset"
    installed=$("$tmp/$asset" --version)
    if [ -n "$version" ] && [ "$installed" != "jsl $version" ]; then
        fail "Expected jsl $version, got $installed."
    fi
    mv -f "$tmp/$asset" "$dest"
    printf 'Installed %s at %s\n' "$installed" "$dest"
    if [ "$(command -v jsl || :)" != "$dest" ]; then
        if [ -z "${JSLOOM_INSTALL_DIR:-}" ]; then
            printf '%s\n' "Run: export PATH=\"\$HOME/.local/bin:\$PATH\""
        else
            printf 'Put %s first on PATH to use jsl.\n' "$bin"
        fi
    fi
}

main
