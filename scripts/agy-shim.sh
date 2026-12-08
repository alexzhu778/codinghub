#!/usr/bin/env bash
# CodingHub thin wrapper for the Antigravity CLI (`agy`) — stage 033 / D-015
# "no-copy default switch". install.sh deploys this as <deploy-root>/shims/agy
# and prepends <deploy-root>/shims to PATH (interactive rc blocks + service
# unit Environment=PATH), so `agy` resolves to this shim without copying the
# real CLI. When <agent-panel-data>/antigravity-default-home points at an
# existing secondary account HOME different from the current HOME, re-exec
# `agy` inside it with file-based token storage, DBus disabled and auto-update
# off; otherwise pass the caller's environment through untouched.
# AGY_SHIM_BYPASS=1 forces plain pass-through.
set -euo pipefail

# Resolve this shim's real directory so the PATH walk below can skip its own
# location: <deploy-root>/shims is first on PATH and matching the shim again
# would recurse forever.
SELF_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"

# First executable `agy` on PATH that does not live in this shim's directory.
REAL_AGY=""
while IFS= read -r path_dir; do
  [[ -n "$path_dir" ]] || continue
  [[ -x "$path_dir/agy" ]] || continue
  CAND_DIR="$(cd "$path_dir" 2>/dev/null && pwd -P)" || CAND_DIR="$path_dir"
  if [[ "$CAND_DIR" != "$SELF_DIR" ]]; then
    REAL_AGY="$path_dir/agy"
    break
  fi
done < <(printf '%s\n' "${PATH:-}" | tr ':' '\n')

# Fallback: the standard CodingHub CLI wrapper location.
if [[ -z "$REAL_AGY" && -x "$HOME/.local/bin/agy" ]]; then
  REAL_AGY="$HOME/.local/bin/agy"
fi
if [[ -z "$REAL_AGY" ]]; then
  echo "agy: command not found" >&2
  exit 127
fi

# Escape hatch: run the real CLI with the caller's environment untouched.
if [[ "${AGY_SHIM_BYPASS:-0}" == "1" ]]; then
  exec "$REAL_AGY" "$@"
fi

# First line of the pointer file names the secondary account HOME (trimmed).
POINTER_FILE="${AGENT_PANEL_DATA_DIR:-$HOME/.agent-panel}/antigravity-default-home"
SWITCHED=0
if [[ -f "$POINTER_FILE" ]]; then
  TARGET_HOME="$(sed -n '1{s/^[[:space:]]*//;s/[[:space:]]*$//;p;q}' "$POINTER_FILE")"
  if [[ -n "$TARGET_HOME" && -d "$TARGET_HOME" ]]; then
    TARGET_REAL="$(cd "$TARGET_HOME" && pwd -P)"
    CURRENT_REAL="$(cd "$HOME" 2>/dev/null && pwd -P)" || CURRENT_REAL=""
    if [[ -n "$TARGET_REAL" && "$TARGET_REAL" != "$CURRENT_REAL" ]]; then
      export HOME="$TARGET_HOME"
      export AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1
      export DBUS_SESSION_BUS_ADDRESS="disabled:"
      export AGY_CLI_DISABLE_AUTO_UPDATE="true"
      SWITCHED=1
    fi
  fi
fi

# Stage 099 / I-234: when no secondary-account switch happened (host HOME is
# kept, AGY_SHIM_BYPASS handled above), a host-native 0600 file token means the
# CLI must use its file backend. Set only FORCE_FILE=1: never disable DBus or
# auto-update here, so host tooling and normal updates stay unaffected.
if [[ "$SWITCHED" == 0 && -f "$HOME/.gemini/antigravity-cli/antigravity-oauth-token" ]]; then
  export AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1
fi

# Stage 035: whitelisted runtime override from the settled account HOME above
# (the switched secondary account HOME, or the caller's own HOME when no
# switch happened). Only consulted when the caller has not exported
# AGY_CLI_AUTO_COMPACT_OVERRIDE explicitly — the caller's value always wins.
# The file is consumed strictly line-by-line: every non-blank line must itself
# be an `AGY_CLI_AUTO_COMPACT_OVERRIDE=<value>` assignment whose value matches
# ^[0-9]+(\.[0-9]+)?[KM%]?$ ; the first such assignment is exported verbatim.
# The file is NEVER `source`d / `eval`ed / `.`-executed, and any stray or
# hostile line silently disqualifies the whole file, so injected commands or
# variable writes (EVIL=1, PATH=...) can never execute or leak into the
# environment. Missing file / no valid assignment => pass through untouched.
if [[ -z "${AGY_CLI_AUTO_COMPACT_OVERRIDE:-}" ]]; then
  CODINGHUB_ENV_FILE="$HOME/.gemini/antigravity-cli/.codinghub-env"
  if [[ -f "$CODINGHUB_ENV_FILE" ]]; then
    CODINGHUB_ENV_RE='^[0-9]+(\.[0-9]+)?[KM%]?$'
    CODINGHUB_ENV_FOUND=0
    CODINGHUB_ENV_TRUSTED=1
    CODINGHUB_ENV_VALUE=""
    while IFS= read -r CODINGHUB_ENV_LINE || [[ -n "$CODINGHUB_ENV_LINE" ]]; do
      if [[ "$CODINGHUB_ENV_LINE" =~ ^[[:space:]]*$ ]]; then
        continue
      fi
      if [[ "$CODINGHUB_ENV_LINE" == AGY_CLI_AUTO_COMPACT_OVERRIDE=* ]]; then
        if [[ "$CODINGHUB_ENV_FOUND" == 0 ]]; then
          CODINGHUB_ENV_FOUND=1
          CODINGHUB_ENV_VALUE="${CODINGHUB_ENV_LINE#AGY_CLI_AUTO_COMPACT_OVERRIDE=}"
        fi
      else
        # Any unrecognized line (e.g. `export EVIL=1`, `PATH=/tmp/evil`)
        # poisons the file: silently ignore everything.
        CODINGHUB_ENV_TRUSTED=0
        break
      fi
    done < "$CODINGHUB_ENV_FILE"
    if [[ "$CODINGHUB_ENV_TRUSTED" == 1 && "$CODINGHUB_ENV_FOUND" == 1 ]] \
      && [[ "$CODINGHUB_ENV_VALUE" =~ $CODINGHUB_ENV_RE ]]; then
      export AGY_CLI_AUTO_COMPACT_OVERRIDE="$CODINGHUB_ENV_VALUE"
    fi
  fi
fi

exec "$REAL_AGY" "$@"
