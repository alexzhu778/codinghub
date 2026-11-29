#!/usr/bin/env bash
# CodingHub generic thin wrapper for Claude / Codex / Kimi / Grok CLIs —
# stage 060 / D-017 "five-platform declarative zero-copy account dirs".
# install.sh deploys this single script as <deploy-root>/shims/agent-shim.sh
# and symlinks <deploy-root>/shims/{claude,codex,kimi,grok} to it, so each
# CLI resolves to this shim without copying the real binary. When the panel
# pins a secondary account via the pointer file
# <agent-panel-data>/accounts/<agent>-default-dir (first line = account dir),
# the shim exports the platform's config-dir env var (CLAUDE_CONFIG_DIR /
# CODEX_HOME / KIMI_CODE_HOME / GROK_HOME) for that account before re-exec;
# otherwise the caller's environment passes through untouched.
# <AGENT>_SHIM_BYPASS=1 forces plain pass-through, and a caller-exported
# non-empty config-dir env var always wins over the pointer (explicit env
# first). The pointer file is parsed line-by-line and never sourced/eval'ed.
set -euo pipefail

# Resolve this shim's real directory so the PATH walk below can skip its own
# location: <deploy-root>/shims is first on PATH and matching a sibling
# symlink of this same shim would recurse forever.
SELF_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"

# Dispatch on the invocation name (basename of the symlink target of $0).
AGENT_NAME="$(basename "$0")"
case "$AGENT_NAME" in
  claude)
    ENV_VAR="CLAUDE_CONFIG_DIR"
    BYPASS_VAR="CLAUDE_SHIM_BYPASS"
    POINTER_REL="accounts/claude-default-dir"
    ;;
  codex)
    ENV_VAR="CODEX_HOME"
    BYPASS_VAR="CODEX_SHIM_BYPASS"
    POINTER_REL="accounts/codex-default-dir"
    ;;
  kimi)
    ENV_VAR="KIMI_CODE_HOME"
    BYPASS_VAR="KIMI_SHIM_BYPASS"
    POINTER_REL="accounts/kimi-default-dir"
    ;;
  grok)
    ENV_VAR="GROK_HOME"
    BYPASS_VAR="GROK_SHIM_BYPASS"
    POINTER_REL="accounts/grok-default-dir"
    ;;
  *)
    echo "agent-shim: unsupported agent '$AGENT_NAME' (expected claude/codex/kimi/grok symlink)" >&2
    exit 2
    ;;
esac

# First executable <bin> on PATH that does not live in this shim's directory.
REAL_BIN=""
while IFS= read -r path_dir; do
  [[ -n "$path_dir" ]] || continue
  [[ -x "$path_dir/$AGENT_NAME" ]] || continue
  CAND_DIR="$(cd "$path_dir" 2>/dev/null && pwd -P)" || CAND_DIR="$path_dir"
  if [[ "$CAND_DIR" != "$SELF_DIR" ]]; then
    REAL_BIN="$path_dir/$AGENT_NAME"
    break
  fi
done < <(printf '%s\n' "${PATH:-}" | tr ':' '\n')

# Kimi-specific fallback: the standard Kimi Code CLI bundled location.
if [[ -z "$REAL_BIN" && "$AGENT_NAME" == "kimi" && -x "$HOME/.kimi-code/bin/kimi" ]]; then
  REAL_BIN="$HOME/.kimi-code/bin/kimi"
fi

# Fallback: the standard user-local CLI wrapper location.
if [[ -z "$REAL_BIN" && -x "$HOME/.local/bin/$AGENT_NAME" ]]; then
  REAL_BIN="$HOME/.local/bin/$AGENT_NAME"
fi

if [[ -z "$REAL_BIN" ]]; then
  echo "$AGENT_NAME: command not found" >&2
  exit 127
fi

# Escape hatch & explicit env priority: run the real CLI with the caller's
# environment untouched when the bypass switch is set, or when the caller
# already exported a non-empty <ENV_VAR> explicitly (caller always wins).
if [[ "${!BYPASS_VAR:-0}" == "1" ]]; then
  exec "$REAL_BIN" "$@"
fi
if [[ -n "${!ENV_VAR:-}" ]]; then
  exec "$REAL_BIN" "$@"
fi

# First line of the pointer file names the pinned account config dir (trimmed).
# Safety: the value must be an absolute path without any whitespace/newline
# and must name an existing directory; anything else is silently ignored.
POINTER_FILE="${AGENT_PANEL_DATA_DIR:-$HOME/.agent-panel}/$POINTER_REL"
if [[ -f "$POINTER_FILE" ]]; then
  TARGET_DIR="$(sed -n '1{s/^[[:space:]]*//;s/[[:space:]]*$//;p;q}' "$POINTER_FILE")"
  if [[ -n "$TARGET_DIR" && "$TARGET_DIR" == /* && ! "$TARGET_DIR" =~ [[:space:]] && -d "$TARGET_DIR" ]]; then
    export "$ENV_VAR=$TARGET_DIR"
  fi
fi

exec "$REAL_BIN" "$@"
