#!/bin/sh
# claude-statusline-hook.sh —— Claude Code 原生 statusLine `rate_limits` 落盘与终端额度输出钩子（阶段 062 S3 / 阶段 134 S3）。
# 返工 R1：stdin 限量保留采用 0600 临时文件方案——POSIX command substitution
# 会剥掉全部尾随换行，破坏 `--chain` 的 byte-for-byte 透传。
#
# 用法（Claude Code `settings.json` 的 `statusLine.command`）：
#   <本脚本路径>                                  解析落盘 rate_limits 并输出一行额度（如 `5h 22% · 7d 17%`）；
#   <本脚本路径> --chain <原statusLine可执行脚本>  先落盘并输出额度行，再无损透传原 statusLine（stdin 原样转发）。
#
# 红线（对齐 I-094 / I-276）：
#   - 零网络请求：只读 stdin JSON，只写本地 `codinghub-rate-limits.json`；
#   - 非注释行零 `eval` / `source`；`--chain` 直接 exec 单一可执行路径；
#   - 递归守卫 `CODINGHUB_STATUSLINE_TEE`；
#   - `0600` 临时文件 + `renameSync` 原子替换；
#   - stdin 限量 256KiB 且字节保真（含全部尾随换行）；无 `rate_limits`（首次渲染前）绝不覆盖已有读数；
#   - 原始 payload 仅存 0600 临时文件（TMPDIR，不进账号目录），退出时 trap 清理；
#     落盘只写 `{ rate_limits, updated_at }`，绝不落 cwd / prompt / transcript / 凭据；
#   - 无读数时输出空行且静默退出 0，绝不阻断原状态栏渲染。

# 递归守卫：已处于本钩子派生的下游进程内则立即退出。
[ -n "${CODINGHUB_STATUSLINE_TEE:-}" ] && exit 0
export CODINGHUB_STATUSLINE_TEE=1

# 解析可选 `--chain <exec_path>`（原 statusLine 可执行脚本，须为单一路径）。
chain_cmd=""
while [ "$#" -gt 0 ]; do
    if [ "$1" = "--chain" ] && [ "$#" -ge 2 ]; then
        chain_cmd="$2"
        shift 2
    else
        shift
    fi
done

# stdin 限量保留（字节保真）：捕获进 0600 临时文件（上限 256KiB，含全部
# 尾随换行；空输入得零字节文件）。node 解析与 `--chain` 透传共用同一份文件。
payload_file=$(mktemp "${TMPDIR:-/tmp}/codinghub-sl-payload.XXXXXX") || exit 0
chmod 600 "$payload_file" 2>/dev/null || true
trap 'rm -f "$payload_file"' EXIT HUP INT TERM
head -c 262144 > "$payload_file" || true

# 目标目录与原版 claude CLI 同源（`CLAUDE_CONFIG_DIR` 优先）。
target_dir="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"

# 调用 codinghub claude-statusline-render 解析落盘并输出一行额度：子命令缺失、
# payload 无 `rate_limits` 或解析失败时绝不覆盖已有读数、输出空行并静默退出 0，
# 绝不阻断本钩子或下游状态栏（Stage 192 去 Node）。
ch_bin=""
if [ -n "${CODINGHUB_BIN:-}" ] && [ -x "$CODINGHUB_BIN" ]; then
    ch_bin="$CODINGHUB_BIN"
elif ch_found=$(command -v codinghub 2>/dev/null) && [ -n "$ch_found" ] && [ -x "$ch_found" ]; then
    ch_bin="$ch_found"
elif [ -x "${HOME:-}/.local/bin/codinghub" ]; then
    ch_bin="$HOME/.local/bin/codinghub"
fi
if [ -n "$ch_bin" ] && sl_out=$("$ch_bin" claude-statusline-render --dir "$target_dir" < "$payload_file" 2>/dev/null); then
    printf '%s\n' "$sl_out"
else
    printf '\n'
fi

# `--chain` 无损透传：仅当链式目标是存在的可执行文件时，把捕获的原始字节
# （含全部尾随换行）原样喂给 exec 替换的下游进程（直接 exec，绝不经
# `sh -c` / `eval` 二次解析）；主 shell 不被替换，管线结束后仍走 trap
# 清理临时文件。
if [ -n "$chain_cmd" ] && [ -f "$chain_cmd" ] && [ -x "$chain_cmd" ]; then
    cat "$payload_file" | exec "$chain_cmd"
fi

exit 0
