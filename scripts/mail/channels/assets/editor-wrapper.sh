#!/usr/bin/env bash
# CodingHub 邮局外部编辑器包装脚本（editor 通道资产；转正自 091 Q6 q6-editor-wrapper.sh）。
#
# 只经启动环境注入（EDITOR / VISUAL），不写任何真实编辑器配置。行为完全由
# $CODINGHUB_EDITOR_DIR 下的指令文件控制：
#   cmd.json      { id, op: "replace" | "restore", text? }（首选；text 保留任意多行/中文/emoji）
#   cmd           "replace" | "restore"（兼容；replace:<文本> 仅适合单行）
#   replace.txt   op=replace 且 cmd 不带内联文本时的正文（逐字节保留）
#
# 分支：
#   replace  —— 先把当前草稿存到 draft-<engine>-<ts>.txt（按引擎隔离），再把新文本逐字节写入目标文件，
#               并向 ack.jsonl 记 { t, id, op: 'replace', engine, ok: true, draftBytes }；
#   restore  —— 严禁把当前文件存为草稿（防循环），取该引擎最新非空 draft-<engine>-*.txt 写回，
#               并记 { op: 'restore', engine, ok: true }；
#   无指令   —— 非交互快退（exit 0，只记 pass，不改文件、不阻塞）。
#
# 安全：只接受 5 家已知草稿文件签名，未知路径一律记 REJECT 并 exit 1。
# 配置：CODINGHUB_EDITOR_DIR（0700 目录，必需）；CODINGHUB_EDITOR_TIMEOUT（秒，默认 10）。
# 目录未设置或不存在时快速非交互失败退出（绝不挂起等待 tty）。
set -u

DIR=${CODINGHUB_EDITOR_DIR:-}
if [ -z "$DIR" ] || [ ! -d "$DIR" ]; then
  exit 1
fi
chmod 0700 "$DIR" 2>/dev/null || true

TIMEOUT_SEC=${CODINGHUB_EDITOR_TIMEOUT:-10}
case "$TIMEOUT_SEC" in
  ''|*[!0-9]*) TIMEOUT_SEC=10 ;;
esac
[ "$TIMEOUT_SEC" -ge 1 ] 2>/dev/null || TIMEOUT_SEC=10

# 整个包装脚本的时间上界（所有操作都是文件操作，不读 tty；timeout 只是最后防线）。
if [ "${CODINGHUB_EDITOR_WRAPPER_INNER:-}" != "1" ] && command -v timeout >/dev/null 2>&1; then
  export CODINGHUB_EDITOR_WRAPPER_INNER=1
  exec timeout --signal=TERM "$TIMEOUT_SEC" bash "$0" "$@"
fi

LOG="$DIR/editor.log"
ACK="$DIR/ack.jsonl"

log_line() {
  printf '%s\n' "$*" >> "$LOG" 2>/dev/null || true
}

json_escape() {
  printf '%s' "${1:-}" | sed 's/\\/\\\\/g; s/"/\\"/g'
}

write_ack() {
  # $1=op $2=ok(true|false) $3=engine $4=draftBytes $5=reason(可选)
  local op=$1 ok=$2 eng=$3 bytes=$4 reason=${5:-}
  if [ -n "$reason" ]; then
    printf '{"t":"%s","id":"%s","op":"%s","engine":"%s","ok":%s,"draftBytes":%s,"reason":"%s"}\n' \
      "$(date -Is)" "$(json_escape "$CMD_ID")" "$op" "$eng" "$ok" "$bytes" "$(json_escape "$reason")" >> "$ACK" 2>/dev/null || true
  else
    printf '{"t":"%s","id":"%s","op":"%s","engine":"%s","ok":%s,"draftBytes":%s}\n' \
      "$(date -Is)" "$(json_escape "$CMD_ID")" "$op" "$eng" "$ok" "$bytes" >> "$ACK" 2>/dev/null || true
  fi
  chmod 0600 "$ACK" 2>/dev/null || true
}

# 目标文件：取最后一个存在的参数；否则取最后一个非选项参数（编辑器可能先打开尚不存在的草稿）。
TARGET=""
for a in "$@"; do
  [ -f "$a" ] && TARGET="$a"
done
if [ -z "$TARGET" ]; then
  for a in "$@"; do
    case "$a" in
      -*) ;;
      *) TARGET="$a" ;;
    esac
  done
fi

log_line "=== $(date -Is) argv: $*"

if [ -z "$TARGET" ]; then
  log_line "REJECT: no file argument"
  CMD_ID=""
  write_ack reject false unknown 0 no_file_argument
  exit 1
fi

# 指令解析（在签名校验之前解析 id，便于拒收时也能回执到投递方）。
OP=""
CMD_ID=""
TEXT_FILE=""
INLINE_TEXT=""
CMD_JSON="$DIR/cmd.json"
CMD_PLAIN="$DIR/cmd"

if [ -f "$CMD_JSON" ] && command -v node >/dev/null 2>&1; then
  META_TMP="$DIR/.cmd-meta.$$.$RANDOM"
  TEXT_TMP="$DIR/.cmd-text.$$.$RANDOM"
  if node -e '
const fs = require("fs");
const [inFile, metaFile, textFile] = process.argv.slice(1);
let j = {};
try { j = JSON.parse(fs.readFileSync(inFile, "utf8")); } catch { process.exit(3); }
if (!j || typeof j !== "object" || Array.isArray(j)) process.exit(3);
fs.writeFileSync(metaFile, String(j.op || "") + "\n" + String(j.id || "") + "\n");
fs.writeFileSync(textFile, typeof j.text === "string" ? j.text : "");
' "$CMD_JSON" "$META_TMP" "$TEXT_TMP" 2>/dev/null; then
    OP=$(sed -n '1p' "$META_TMP" 2>/dev/null || true)
    CMD_ID=$(sed -n '2p' "$META_TMP" 2>/dev/null || true)
    TEXT_FILE="$TEXT_TMP"
  else
    rm -f "$TEXT_TMP" 2>/dev/null || true
  fi
  rm -f "$META_TMP" 2>/dev/null || true
fi

if [ -z "$OP" ] && [ -f "$CMD_PLAIN" ]; then
  RAW=$(cat "$CMD_PLAIN" 2>/dev/null || true)
  case "$RAW" in
    restore) OP=restore ;;
    replace:*) OP=replace; INLINE_TEXT=${RAW#replace:} ;;
    replace)
      OP=replace
      if [ -f "$DIR/replace.txt" ]; then
        TEXT_FILE="$DIR/replace.txt"
      fi
      ;;
  esac
fi

# 文件签名校验：只接受 5 家已知草稿路径模式（codex 含隔离 CODEX_HOME 布局），未知路径一律拒收。
ENGINE=unknown
SIGNATURE_OK=0
case "$TARGET" in
  /tmp/jetski-prompt-*.txt) ENGINE=agy; SIGNATURE_OK=1 ;;
  /tmp/claude-host-*/claude-prompt-*.md) ENGINE=claude; SIGNATURE_OK=1 ;;
  /tmp/pi-editor-*/prompt.md) ENGINE=pi; SIGNATURE_OK=1 ;;
  /tmp/omp-editor-*.omp.md) ENGINE=omp; SIGNATURE_OK=1 ;;
  */.codex/editor/.tmp*.md) ENGINE=codex; SIGNATURE_OK=1 ;;
  */codex/editor/.tmp*.md) ENGINE=codex; SIGNATURE_OK=1 ;;
esac
# 隔离多账号实例（如 agent-panel 隔离目录或 CODEX_HOME=/tmp/<ns>/codex）把编辑器临时文件放在
# $CODEX_HOME/editor/.tmpXXXXXX.md；仅当 CODEX_HOME 非空时按真实值精确放行该路径（不做任意路径通配）。
CODEX_HOME_DIR=${CODEX_HOME:-}
while [ -n "$CODEX_HOME_DIR" ] && [ "${CODEX_HOME_DIR%/}" != "$CODEX_HOME_DIR" ]; do
  CODEX_HOME_DIR=${CODEX_HOME_DIR%/}
done
if [ "$SIGNATURE_OK" != "1" ] && [ -n "$CODEX_HOME_DIR" ]; then
  case "$TARGET" in
    "$CODEX_HOME_DIR"/editor/.tmp*.md) ENGINE=codex; SIGNATURE_OK=1 ;;
  esac
fi
if [ "$SIGNATURE_OK" != "1" ]; then
  log_line "REJECT: unknown file signature: $TARGET"
  write_ack reject false unknown 0 unknown_file_signature
  rm -f "$CMD_JSON" "$CMD_PLAIN" "$DIR/replace.txt" "$DIR/id" 2>/dev/null || true
  exit 1
fi

consume_cmd() {
  rm -f "$CMD_JSON" "$CMD_PLAIN" "$DIR/replace.txt" "$DIR/id" 2>/dev/null || true
  case "$TEXT_FILE" in
    "$DIR"/.cmd-text.*) rm -f "$TEXT_FILE" 2>/dev/null || true ;;
  esac
}

if [ -z "$OP" ]; then
  log_line "pass: no command (file=$TARGET engine=$ENGINE)"
  write_ack pass true "$ENGINE" 0
  consume_cmd
  exit 0
fi

if [ "$OP" = "replace" ]; then
  DRAFT="$DIR/draft-${ENGINE}-$(date +%s%N).txt"
  if [ -f "$TARGET" ]; then
    cp -f "$TARGET" "$DRAFT" 2>/dev/null || cp -f /dev/null "$DRAFT"
  else
    : > "$DRAFT"
  fi
  DRAFT_BYTES=$(wc -c < "$DRAFT" 2>/dev/null | tr -d ' ')
  case "$DRAFT_BYTES" in ''|*[!0-9]*) DRAFT_BYTES=0 ;; esac
  if [ -n "$TEXT_FILE" ] && [ -f "$TEXT_FILE" ]; then
    cp -f "$TEXT_FILE" "$TARGET"
  else
    printf '%s' "$INLINE_TEXT" > "$TARGET"
  fi
  log_line "replace: file=$TARGET engine=$ENGINE draft=$DRAFT draftBytes=$DRAFT_BYTES"
  write_ack replace true "$ENGINE" "$DRAFT_BYTES"
  consume_cmd
  exit 0
fi

if [ "$OP" = "restore" ]; then
  # restore 不保存当前文件为草稿；取该引擎最新非空草稿（ls -1t 按 mtime 排序）。
  LAST=""
  while IFS= read -r candidate; do
    [ -n "$candidate" ] || continue
    if [ -s "$candidate" ]; then
      LAST="$candidate"
      break
    fi
  done <<EOF
$(ls -1t "$DIR"/draft-"$ENGINE"-*.txt 2>/dev/null || true)
EOF
  if [ -n "$LAST" ] && [ -f "$LAST" ]; then
    cp -f "$LAST" "$TARGET"
    log_line "restore: file=$TARGET engine=$ENGINE from=$LAST"
    write_ack restore true "$ENGINE" 0
  else
    log_line "restore: file=$TARGET engine=$ENGINE no draft"
    write_ack restore false "$ENGINE" 0 no_draft
  fi
  consume_cmd
  exit 0
fi

# 未知指令（防手滑写坏 cmd）：不阻塞、不改文件。
log_line "pass: unknown command op=$OP (file=$TARGET engine=$ENGINE)"
write_ack pass true "$ENGINE" 0
consume_cmd
exit 0
