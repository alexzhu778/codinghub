#!/usr/bin/env bash
# CodingHub 单端口服务启动 / 停止入口（默认 :7320，支持 systemd 与无 systemd 环境）
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEPLOY_ROOT="$(cd "$DIR/.." && pwd)"
if [[ -r "$DIR/.install-env" ]]; then
  # shellcheck disable=SC1091
  source "$DIR/.install-env"
fi
PORT="${INITIALIZER_PORT:-${PORTAL_PORT:-7320}}"
OVIS_PORT="${CODINGHUB_OVIS_PORT:-7317}"
NODE_EXEC="${CODINGHUB_NODE_BIN:-}"
if [[ -z "$NODE_EXEC" || ! -x "$NODE_EXEC" ]]; then
  NODE_EXEC="$(command -v node 2>/dev/null || true)"
fi
CUSTOM_BIN_DIR="${CODINGHUB_BIN_DIR:-}"
RUN_PATH="$DEPLOY_ROOT/shims"
for _p in "$CUSTOM_BIN_DIR" "$HOME/.local/bin" "${NODE_EXEC:+$(dirname "$NODE_EXEC")}"; do
  if [[ -n "$_p" && ":$RUN_PATH:" != *":$_p:"* ]]; then
    RUN_PATH="$RUN_PATH:$_p"
  fi
done
RUN_PATH="$RUN_PATH:$PATH"
LOG="$DIR/logs/server.log"
OVIS_LOG="$DIR/logs/ovis.log"
SERVER_PID_FILE="$DIR/logs/server.pid"
OVIS_PID_FILE="$DIR/logs/ovis.pid"
mkdir -p "$DIR/logs"

UNIT="codinghub.service"
OVIS_UNIT="ovis.service"
UDIR="$HOME/.config/systemd/user"
SKIP_SYSTEMD="${CODINGHUB_SKIP_SYSTEMD:-${MULTI_CLI_SKIP_SYSTEMD:-0}}"
ACTION="${1:-start}"

use_systemd() {
  [[ "$SKIP_SYSTEMD" != "1" ]] && [[ -f "$UDIR/$UNIT" ]] \
    && command -v systemctl >/dev/null 2>&1 \
    && systemctl --user status >/dev/null 2>&1
}

stop_pid_file() {
  local pf="$1" expected="$2"
  if [[ -f "$pf" ]]; then
    local pid cmdline
    pid="$(tr -d '[:space:]' < "$pf" 2>/dev/null || true)"
    if [[ "$pid" =~ ^[0-9]+$ ]] && kill -0 "$pid" 2>/dev/null; then
      cmdline="$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)"
      if [[ -n "$expected" && "$cmdline" == *"$expected"* ]]; then
        kill "$pid" 2>/dev/null || true
        for _ in $(seq 1 25); do
          kill -0 "$pid" 2>/dev/null || break
          sleep 0.2
        done
        kill -9 "$pid" 2>/dev/null || true
      fi
    fi
    rm -f "$pf"
  fi
}

wait_ready() {
  for _ in $(seq 1 30); do
    if curl -sf "http://127.0.0.1:$PORT/_portal/health" >/dev/null; then
      return 0
    fi
    sleep 0.2
  done
  return 1
}

find_ovis_bin() {
  if command -v ovis-server >/dev/null 2>&1; then command -v ovis-server; return 0; fi
  if [[ -x "$HOME/.local/share/ovis/bin/ovis-server" ]]; then echo "$HOME/.local/share/ovis/bin/ovis-server"; return 0; fi
  return 1
}

if [[ "$ACTION" == "--stop" || "$ACTION" == "stop" ]]; then
  if use_systemd; then
    systemctl --user stop "$UNIT" >/dev/null 2>&1 || true
    echo "✓ systemd 用户服务已停止: $UNIT"
    exit 0
  fi
  stop_pid_file "$SERVER_PID_FILE" "server.mjs"
  stop_pid_file "$OVIS_PID_FILE" "ovis-server"
  echo "✓ CodingHub 服务已停止（非 systemd 模式）"
  exit 0
fi

if use_systemd; then
  if [[ -f "$UDIR/$OVIS_UNIT" ]]; then
    systemctl --user start "$OVIS_UNIT" >/dev/null 2>&1 || true
  fi
  if [[ "$ACTION" == "--restart" || "$ACTION" == "restart" ]]; then
    systemctl --user restart "$UNIT"
  else
    systemctl --user start "$UNIT"
  fi
  wait_ready
  curl -sf "http://127.0.0.1:$PORT/_portal/health" && echo ""
  echo "✓ systemd 用户服务已就绪: http://127.0.0.1:$PORT/"
  exit 0
fi

# 非 systemd 模式：按需拉起纯回环 Ovis 127.0.0.1:$OVIS_PORT，并按 pid 文件管理主服务
if [[ "$ACTION" == "--restart" || "$ACTION" == "restart" ]]; then
  stop_pid_file "$SERVER_PID_FILE" "server.mjs"
fi

existing_ovis_health="$(curl -sf "http://127.0.0.1:$OVIS_PORT/api/health" 2>/dev/null || true)"
if echo "$existing_ovis_health" | grep -q '"ok":true'; then
  if ! echo "$existing_ovis_health" | grep -q '"runtime":"herdr-core"'; then
    echo "error: existing Ovis on http://127.0.0.1:$OVIS_PORT is not running on herdr-core runtime" >&2
    exit 1
  fi
else
  OVIS_BIN="$(find_ovis_bin || true)"
  if [[ -z "$OVIS_BIN" ]]; then
    echo "error: ovis-server binary not found and http://127.0.0.1:$OVIS_PORT/api/health is unreachable" >&2
    exit 1
  fi
  mkdir -p "$HOME/.config/ovis" "$HOME/.local/state/ovis"
  HOST=127.0.0.1 PORT="$OVIS_PORT" OVIS_RUNTIME=herdr-core OVIS_NO_OPEN=1 \
    HERDR_PLUGIN_CONFIG_DIR="$HOME/.config/ovis" \
    HERDR_PLUGIN_STATE_DIR="$HOME/.local/state/ovis" \
    PATH="$RUN_PATH" \
    setsid nohup "$OVIS_BIN" serve >> "$OVIS_LOG" 2>&1 < /dev/null &
  echo "$!" > "$OVIS_PID_FILE"
  ovis_ready=0
  for _ in $(seq 1 25); do
    ovis_health="$(curl -sf "http://127.0.0.1:$OVIS_PORT/api/health" 2>/dev/null || true)"
    if echo "$ovis_health" | grep -q '"ok":true'; then
      ovis_ready=1
      break
    fi
    sleep 0.2
  done
  if [[ "$ovis_ready" -ne 1 ]]; then
    echo "error: failed to start Ovis backend on http://127.0.0.1:$OVIS_PORT/api/health (see $OVIS_LOG)" >&2
    exit 1
  fi
fi

if ss -tlnp 2>/dev/null | grep -q ":$PORT "; then
  port_health="$(curl -sf "http://127.0.0.1:$PORT/_portal/health" 2>/dev/null || true)"
  if echo "$port_health" | grep -q '"ok":true'; then
    echo "CodingHub 服务已在运行（http://127.0.0.1:$PORT/ 健康），无需重复启动"
    exit 0
  fi
  echo "error: port $PORT is already occupied by another process (http://127.0.0.1:$PORT/_portal/health is not healthy)" >&2
  exit 1
fi

if [[ -z "$NODE_EXEC" || ! -x "$NODE_EXEC" ]]; then
  echo "error: Node.js binary not found (checked CODINGHUB_NODE_BIN and PATH)" >&2
  exit 1
fi

cd "$DIR"
PATH="$RUN_PATH" \
  INITIALIZER_PORT="$PORT" \
  OVIS_URL="${OVIS_URL:-http://127.0.0.1:$OVIS_PORT}" \
  CODINGHUB_WEB_DIST_DIR="${CODINGHUB_WEB_DIST_DIR:-$DEPLOY_ROOT/web/dist}" \
  CODINGHUB_PORTAL_AUTH_SCOPE="${CODINGHUB_PORTAL_AUTH_SCOPE:-web}" \
  setsid nohup "$NODE_EXEC" src/server.mjs >> "$LOG" 2>&1 < /dev/null &
echo "$!" > "$SERVER_PID_FILE"
wait_ready
curl -sf "http://127.0.0.1:$PORT/_portal/health" && echo ""
echo "✓ CodingHub 服务已启动: http://127.0.0.1:$PORT/ （日志 $LOG）"
