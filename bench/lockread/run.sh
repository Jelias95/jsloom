#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
src=$root/bench/lockread
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$src"/{package,main}.blood "$work/"
cd "$work"
curl -fsSL https://raw.githubusercontent.com/npm/cli/7acc37758c66bd6c7fb04d80e21b61c2e886a71a/package-lock.json -o package-lock.json
echo '87171b3c43a73fe677dc275b0ed08b07726a038bc17f9dcced7e0e39473c8af7  package-lock.json' | sha256sum -c -
blood build --release --opt 3 -o lockread
cargo build --manifest-path "$root/Cargo.toml" --target-dir target --release --locked -p serde -p serde_json -p serde_derive
libs=()
for dir in target/release/deps target/release/build/*/*/out; do
    if [[ -d $dir ]]; then libs+=("-Ldependency=$dir"); fi
done
rustc --edition 2024 -C opt-level=3 -C target-cpu=x86-64-v3 -C strip=symbols "${libs[@]}" \
    --extern serde=target/release/libserde.rlib --extern serde_json=target/release/libserde_json.rlib \
    "$src/scan.rs" -o rustscan
python3 "$src/compare.py"
