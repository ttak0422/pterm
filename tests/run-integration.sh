#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
: "${PTERM_CARGO_VENDOR:?Run this test from nix develop .#integration}"
work=$(mktemp -d "${TMPDIR:-/tmp}/pterm-integration.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT

export CARGO_HOME="$work/cargo"
export CARGO_TARGET_DIR="$work/target"
export CARGO_BUILD_BUILD_DIR="$work/build"
mkdir -p "$CARGO_HOME"
cat >"$CARGO_HOME/config.toml" <<CONFIG
[source.crates-io]
replace-with = "vendored"
[source.vendored]
directory = "$PTERM_CARGO_VENDOR"
CONFIG

timeout --kill-after=10s 180s cargo test --locked --offline --test cli
export XDG_CONFIG_HOME="$work/config" XDG_DATA_HOME="$work/data"
export XDG_STATE_HOME="$work/state" XDG_CACHE_HOME="$work/cache"
export NVIM_LOG_FILE="$work/nvim.log"
cd "${PTERM_REPO_SOURCE:?Run this test from nix develop .#integration}"
timeout --kill-after=5s 30s nvim --headless -u NONE -i NONE -l tests/neovim_handoff.lua
timeout --kill-after=5s 60s nvim --headless -u NONE -i NONE -l tests/neovim_view_regressions.lua
timeout --kill-after=5s 60s nvim --headless -u NONE -i NONE -c 'luafile tests/neovim_cursor_regressions.lua'
timeout --kill-after=5s 60s nvim --headless -u NONE -i NONE -l tests/neovim_grep_live_regressions.lua
timeout --kill-after=5s 60s nvim --headless -u NONE -l tests/neovim_region_home.lua
