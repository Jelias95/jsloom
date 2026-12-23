#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
src=$root/bench/dispatch
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$src"/{package,main}.blood "$work/"
triple=x86_64-unknown-linux-musl
(cd "$work" && blood build --target "$triple" --release --opt 3 -o blood-dispatch)
RUSTFLAGS='-C target-cpu=x86-64-v3' cargo build --manifest-path "$root/Cargo.toml" \
    --target-dir "$work/target" --target "$triple" --release --locked -p serde_json
d=$work/target/$triple/release
libs=()
for dir in "$d"/deps "$d"/build/*/*/out; do
    if [[ -d $dir ]]; then libs+=("-Ldependency=$dir"); fi
done
rustc --edition 2024 --target "$triple" -C opt-level=3 -C target-cpu=x86-64-v3 -C strip=symbols \
    "${libs[@]}" --extern serde_json="$d/libserde_json.rlib" "$src/control.rs" -o "$work/rust-dispatch"
python3 -B "$src/compare.py" --rust "$work/rust-dispatch" --blood "$work/blood-dispatch" "$@"
