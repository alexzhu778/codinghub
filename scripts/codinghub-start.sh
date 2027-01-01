#!/usr/bin/env bash
# Stage 192: pure-bash codinghub-start (replaces initializer/start.sh; zero node dependency).
set -euo pipefail

ACTION="${1:-start}"
DEPLOY_ROOT="${CODINGHUB_DEPLOY_ROOT:-$HOME/.local/share/codinghub}"
BIN_DIR="${CODINGHUB_BIN_DIR:-$HOME/.local/bin}"
if [ -n "${XDG_RUNTIME_DIR:-}" ]; then
  RUN_DIR="$XDG_RUNTIME_DIR/codinghub"
else
  _uid="$(id -u)"
  if [ -d "/run/user/$_uid" ] && [ -O "/run/user/$_uid" ] && [ -w "/run/user/$_uid" ]; then
    RUN_DIR="/run/user/$_uid/codinghub"
  else
    _state_root="${XDG_STATE_HOME:-$HOME/.local/state}"
    RUN_DIR="$_state_root/codinghub/run/codinghub"
    mkdir -p "$(dirname "$RUN_DIR")"
    chmod 0700 "$(dirname "$RUN_DIR")"
  fi
fi
mkdir -p "$RUN_DIR"

# C756 guard: prevent accidental launch against a non-home sandbox unless explicitly allowed.
REAL_HOME="$(getent passwd "$(id -un)" 2>/dev/null | cut -d: -f6 || echo "$HOME")"
if [ "$HOME" != "$REAL_HOME" ] && [ "${CODINGHUB_ALLOW_SANDBOX_START:-0}" != "1" ]; then
  echo "codinghub-start: refusing to start with overridden HOME=$HOME (set CODINGHUB_ALLOW_SANDBOX_START=1 to override)" >&2
  exit 2
fi

use_systemd() {
  [ "${CODINGHUB_NO_SYSTEMD:-0}" != "1" ] \
    && command -v systemctl >/dev/null 2>&1 \
    && systemctl --user show-environment >/dev/null 2>&1
}

find_bin() {
  local name="$1"
  if [ -x "$BIN_DIR/$name" ]; then
    echo "$BIN_DIR/$name"
  elif [ -x "$DEPLOY_ROOT/bin/$name" ]; then
    echo "$DEPLOY_ROOT/bin/$name"
  else
    command -v "$name" 2>/dev/null || true
  fi
}

find_ovis_bin() {
  local p
  p="$(find_bin ovis-server)"
  if [ -n "$p" ]; then
    echo "$p"
  elif [ -x "$HOME/.local/share/ovis/bin/ovis-server" ]; then
    echo "$HOME/.local/share/ovis/bin/ovis-server"
  fi
}

plugin_ovis_enabled() {
  local cf="${CODINGHUB_PLUGINS_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/codinghub/plugins}/plugins.conf"
  [ -f "$cf" ] || return 1
  awk -F= '
    { sub(/#.*/, "", $0); gsub(/^[ \t]+|[ \t]+$/, "", $0) }
    $0 == "" { next }
    {
      k = $1; sub(/^[ \t]+|[ \t]+$/, "", k)
      v = $2; sub(/^[ \t]+|[ \t]+$/, "", v)
      if (k == "plugin_ovis") { lv = tolower(v); val = (lv == "1" || lv == "true") ? "1" : "0" }
    }
    END { exit (val == "1" ? 0 : 1) }
  ' "$cf"
}

case "$ACTION" in
  start)
    if use_systemd; then
      exec systemctl --user start codinghub.service
    fi
    CORE_BIN="$(find_bin codinghub-core)"
    WEBD_BIN="$(find_bin codinghub-webd)"
    [ -n "$CORE_BIN" ] || { echo "codinghub-start: codinghub-core not found" >&2; exit 1; }
    [ -n "$WEBD_BIN" ] || { echo "codinghub-start: codinghub-webd not found" >&2; exit 1; }
    nohup "$CORE_BIN" >>"$RUN_DIR/core.log" 2>&1 &
    echo $! >"$RUN_DIR/core.pid"
    nohup "$WEBD_BIN" >>"$RUN_DIR/webd.log" 2>&1 &
    echo $! >"$RUN_DIR/webd.pid"
    if plugin_ovis_enabled; then
      OVIS_BIN="$(find_ovis_bin)"
      if [ -n "$OVIS_BIN" ]; then
        mkdir -p "$HOME/.config/ovis" "$HOME/.local/state/ovis"
        (
          [ -f "$HOME/.config/ovis/env" ] && set -a && . "$HOME/.config/ovis/env" && set +a
          HOST=127.0.0.1 PORT=7317 OVIS_RUNTIME=herdr-core OVIS_NO_OPEN=1 \
            HERDR_PLUGIN_CONFIG_DIR="$HOME/.config/ovis" HERDR_PLUGIN_STATE_DIR="$HOME/.local/state/ovis" \
            nohup "$OVIS_BIN" serve >>"$RUN_DIR/ovis.log" 2>&1 &
          echo $! >"$RUN_DIR/ovis.pid"
        )
      fi
    fi
    ;;
  stop)
    if use_systemd; then
      exec systemctl --user stop codinghub.service
    fi
    stop_pid_file() {
      local f="$1" expected="$2" pid exe want
      [ -f "$f" ] || return 0
      pid="$(tr -cd '0-9' <"$f" 2>/dev/null || true)"
      if [ -z "$pid" ] || ! kill -0 "$pid" 2>/dev/null; then rm -f "$f"; return 0; fi
      exe="$(readlink "/proc/$pid/exe" 2>/dev/null || true)"
      exe="$(readlink -m "${exe% (deleted)}" 2>/dev/null || true)"
      want="$(readlink -m "$expected" 2>/dev/null || printf '%s' "$expected")"
      if [ -z "$exe" ] || [ -z "$want" ] || [ "$exe" != "$want" ]; then rm -f "$f"; return 0; fi
      kill -TERM "$pid" 2>/dev/null || true
      local i
      for i in 1 2 3 4 5 6 7 8 9 10; do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
      done
      kill -0 "$pid" 2>/dev/null && kill -KILL "$pid" 2>/dev/null || true
      rm -f "$f"
    }
    for dir in "$RUN_DIR" /tmp/codinghub; do
      stop_pid_file "$dir/ovis.pid" "$(find_ovis_bin 2>/dev/null || true)"
      stop_pid_file "$dir/webd.pid" "$(find_bin codinghub-webd 2>/dev/null || true)"
      stop_pid_file "$dir/core.pid" "$(find_bin codinghub-core 2>/dev/null || true)"
    done
    ;;
  restart)
    if use_systemd; then
      exec systemctl --user restart codinghub.service
    fi
    "$0" stop
    "$0" start
    ;;
  status)
    if use_systemd; then
      exec systemctl --user status codinghub.service --no-pager
    fi
    for name in core webd ovis; do
      f="$RUN_DIR/$name.pid"
      if [ -f "$f" ] && kill -0 "$(cat "$f" 2>/dev/null || echo 0)" 2>/dev/null; then
        echo "$name: running (pid $(cat "$f"))"
      else
        echo "$name: stopped"
      fi
    done
    ;;
  *)
    echo "usage: codinghub-start {start|stop|restart|status}" >&2
    exit 2
    ;;
esac
