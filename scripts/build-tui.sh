#!/bin/sh
# Builds the Miso TUI (a local, modified copy of the Apache-2.0 openai/codex TUI) and installs it
# as ~/.miso/bin/miso-tui. The sources live in vendor/codex (gitignored), on the local branch
# `miso` of a clone of tag rust-v0.179.0. `miso ui` uses the binary when it finds it.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
src="$root/vendor/codex"
if [ ! -d "$src/.git" ]; then
    mkdir -p "$root/vendor"
    git clone --depth 1 --branch rust-v0.179.0 https://github.com/openai/codex "$src"
    git -C "$src" checkout -q -b miso
    git -C "$src" am "$root/tui/miso-codex.patch"
fi
cd "$src/codex-rs"
# thin LTO and debug info make the release build several times slower for no use here
CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_DEBUG=0 cargo build --release -p codex-cli --bin codex
dest="${MISO_TUI_DEST:-$HOME/.miso/bin/miso-tui}"
mkdir -p "$(dirname "$dest")"
cp target/release/codex "$dest.new" && mv "$dest.new" "$dest"
echo "installed $dest"
