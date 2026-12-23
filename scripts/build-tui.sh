#!/bin/sh
# Builds the Miso TUI (a local, modified copy of the Apache-2.0 openai/codex TUI) and installs it
# as ~/.miso/bin/miso-tui. The sources live in vendor/codex (gitignored), on the local branch
# `miso` of a clone of tag rust-v0.179.0. `miso ui` uses the binary when it finds it.
#
#   scripts/build-tui.sh          optimised build (slower to compile, for everyday use)
#   scripts/build-tui.sh --fast   unoptimised build (much quicker to compile, for trying a change)
#
# When sccache is installed it caches compiled crates across builds, profiles and test runs.
set -eu
mode=release
case "${1:-}" in
    --fast) mode=fast ;;
    "") ;;
    *) echo "usage: $0 [--fast]" >&2; exit 2 ;;
esac
root=$(cd "$(dirname "$0")/.." && pwd)
src="$root/vendor/codex"
if [ ! -d "$src/.git" ]; then
    mkdir -p "$root/vendor"
    git clone --depth 1 --branch rust-v0.179.0 https://github.com/openai/codex "$src"
    git -C "$src" checkout -q -b miso
    git -C "$src" am "$root/tui/miso-codex.patch"
fi
cd "$src/codex-rs"
if [ -z "${RUSTC_WRAPPER:-}" ] && command -v sccache >/dev/null 2>&1; then
    export RUSTC_WRAPPER=sccache
fi
if [ "$mode" = fast ]; then
    # codex's own profile: no optimisation, no debug info, stripped
    cargo build --profile dev-small -p codex-cli --bin codex
    out=target/dev-small/codex
else
    # thin LTO and debug info make the release build several times slower for no use here
    CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_DEBUG=0 cargo build --release -p codex-cli --bin codex
    out=target/release/codex
fi
dest="${MISO_TUI_DEST:-$HOME/.miso/bin/miso-tui}"
mkdir -p "$(dirname "$dest")"
cp "$out" "$dest.new" && mv "$dest.new" "$dest"
echo "installed $dest ($mode build)"
