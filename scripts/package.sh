#!/bin/sh
# Package a built Linux binary into dist/forgetrain-<name>.tar.gz
# Usage: scripts/package.sh <rust-target> <asset-name>   e.g. x86_64-unknown-linux-musl linux-x86_64
set -eu
target="$1"; name="$2"
root=$(cd "$(dirname "$0")/.." && pwd)
bin="$root/target/$target/release/forgetrain"
[ -x "$bin" ] || { echo "missing $bin; run cargo build --release --target $target" >&2; exit 1; }
stage="$root/dist/forgetrain-$name"
rm -rf "$stage" && mkdir -p "$stage"
cp "$bin" "$stage/forgetrain"
cp "$root/README.md" "$root/LICENSE" "$root/ForgeTrain.toml.example" "$root/scripts/install.sh" "$stage/"
mkdir -p "$stage/skill" && cp "$root/skills/forgetrain/SKILL.md" "$stage/skill/"
mkdir -p "$stage/docs" "$stage/examples" && cp "$root/docs/connectors.md" "$stage/docs/"
cp -R "$root/examples/connectors" "$stage/examples/"
chmod 755 "$stage/forgetrain" "$stage/install.sh"
tar -C "$root/dist" -czf "$root/dist/forgetrain-$name.tar.gz" "forgetrain-$name"
rm -rf "$stage"
echo "$root/dist/forgetrain-$name.tar.gz"
