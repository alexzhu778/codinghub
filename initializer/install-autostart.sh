#!/usr/bin/env bash
# 为 CodingHub 统一单服务（默认 :7320）安装并启用 user systemd 开机自启（幂等、无 sudo）
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
NODE_BIN="$(command -v node)"
PORT="${INITIALIZER_PORT:-${PORTAL_PORT:-7320}}"
UDIR="$HOME/.config/systemd/user"
mkdir -p "$UDIR" "$DIR/logs"

LINGER=$(loginctl show-user "$USER" --property=Linger 2>/dev/null || true)
if ! echo "$LINGER" | grep -q 'Linger=yes'; then
  echo "✗ Linger 未开启，无法在无登录会话时保活。请先执行：sudo loginctl enable-linger $USER" >&2
  exit 1
fi

# 清理旧拆分的单元（multi-cli-portal.service / multi-cli-initializer.service）
for legacy_unit in multi-cli-portal.service multi-cli-initializer.service; do
  if systemctl --user list-unit-files "$legacy_unit" --no-legend 2>/dev/null | grep -q "${legacy_unit%%.service}"; then
    systemctl --user disable --now "$legacy_unit" 2>/dev/null || true
  fi
  rm -f "$UDIR/$legacy_unit"
done

# 068：动态构建 codinghub.service 的用户态 PATH——首位为 $HOME/.local/share/codinghub/shims
# （存在时），再加 $HOME/.local/bin；其后探测真实存在的常见用户态 CLI bin 目录
# （kimi/npm-global/cargo/volta/pnpm）与安装当下 $PATH 中位于 $HOME/ 下的目录
# （如 nvm/fnm 的 node bin），最后补标准系统路径；全程去重、零空项、零硬编码个人路径。
build_service_path() {
  local out="" rest="$PATH" d
  local -a items=("$@")
  for d in "$HOME/.kimi-code/bin" "$HOME/.npm-global/bin" "$HOME/.cargo/bin" "$HOME/.volta/bin" "$HOME/.local/share/pnpm"; do
    if [[ -d "$d" ]]; then
      items+=("$d")
    fi
  done
  while [[ -n "$rest" ]]; do
    if [[ "$rest" == *:* ]]; then
      d="${rest%%:*}"
      rest="${rest#*:}"
    else
      d="$rest"
      rest=""
    fi
    if [[ -n "$d" && -d "$d" && "$d" == "$HOME/"* ]]; then
      items+=("$d")
    fi
  done
  for d in "${items[@]:-}" /usr/local/bin /usr/bin /bin; do
    if [[ -n "$d" && ":$out:" != *":$d:"* ]]; then
      out="${out:+$out:}$d"
    fi
  done
  printf '%s\n' "$out"
}

if [[ -d "$HOME/.local/share/codinghub/shims" ]]; then
  SERVICE_PATH="$(build_service_path "$HOME/.local/share/codinghub/shims" "$HOME/.local/bin")"
else
  SERVICE_PATH="$(build_service_path "$HOME/.local/bin")"
fi

cat > "$UDIR/codinghub.service" <<EOF
[Unit]
Description=CodingHub unified service (Ovis + Project Config + Agent Panel, :$PORT)
After=network-online.target ovis.service

[Service]
Type=simple
WorkingDirectory=$DIR
Environment=HOME=$HOME
Environment=PATH=$SERVICE_PATH
Environment=INITIALIZER_PORT=$PORT
ExecStart=$NODE_BIN $DIR/src/server.mjs
Restart=on-failure
RestartSec=3
StandardOutput=append:$DIR/logs/server.log
StandardError=append:$DIR/logs/server.log

[Install]
WantedBy=default.target
EOF

systemctl --user daemon-reload
systemctl --user enable codinghub.service
echo "✓ 已安装并启用开机自启：codinghub.service（:$PORT，单进程合一）"
