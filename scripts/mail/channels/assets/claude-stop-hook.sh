#!/bin/sh
# Stage 192: pure-Rust claude-stop-hook entry (replaces claude-stop-hook.mjs).
_ch_bin=""
if [ -n "${CODINGHUB_BIN:-}" ] && [ -x "$CODINGHUB_BIN" ]; then
  _ch_bin="$CODINGHUB_BIN"
elif _ch_found=$(command -v codinghub 2>/dev/null) && [ -n "$_ch_found" ] && [ -x "$_ch_found" ]; then
  _ch_bin="$_ch_found"
elif [ -x "${HOME:-}/.local/bin/codinghub" ]; then
  _ch_bin="$HOME/.local/bin/codinghub"
fi
[ -n "$_ch_bin" ] && "$_ch_bin" claude-stop-hook "$@" || exit 0
