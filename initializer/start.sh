#!/usr/bin/env bash
# CodingHub 单端口服务启动入口（Ovis + 项目配置面板 + Agent 面板合一，默认 :7320）
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PORT="${INITIALIZER_PORT:-${PORTAL_PORT:-7320}}"
LOG="$DIR/logs/server.log"
mkdir -p "$DIR/logs"

UNIT="codinghub.service"
UDIR="$HOME/.config/systemd/user"

wait_ready() {
  for _ in $(seq 1 25); do
    if curl -sf "http://127.0.0.1:$PORT/_portal/health" >/dev/null; then
      return 0
    fi
    sleep 0.2
  done
  return 1
}

if [ -f "$UDIR/$UNIT" ]; then
  if [ "${1:-}" = "--restart" ]; then
    systemctl --user restart "$UNIT"
  else
    systemctl --user start "$UNIT"
  fi
  wait_ready
  curl -sf "http://127.0.0.1:$PORT/_portal/health" && echo ""
  echo "✓ systemd 用户服务已就绪: http://0.0.0.0:$PORT （CodingHub 三板块合一）"
  exit 0
fi

if ss -tlnp 2>/dev/null | grep -q ":$PORT "; then
  echo "CodingHub 服务已在运行（:$PORT 被占用），无需重复启动"
  exit 0
fi

cd "$DIR"
INITIALIZER_PORT="$PORT" setsid nohup node src/server.mjs >> "$LOG" 2>&1 &
wait_ready
curl -sf "http://127.0.0.1:$PORT/_portal/health" && echo ""
echo "✓ CodingHub 服务已启动: http://0.0.0.0:$PORT （日志 $LOG）"
