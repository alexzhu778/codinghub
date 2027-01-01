#!/usr/bin/env bash
# C1786: one-click isolated stack (herdr-core + codinghub-core + codinghub-webd).
set -euo pipefail

RUN_ID=""; PROJECT_ROOT="${CODINGHUB_PROJECT_ROOT:-}"; BIN_DIR=""
PORT=""; PROJECTS_FILE=""; EXIT_AFTER=""; KEEP_DIR=0
while [ $# -gt 0 ]; do
  case "$1" in
    --run-id) RUN_ID="$2"; shift 2 ;;
    --project-root) PROJECT_ROOT="$2"; shift 2 ;;
    --bin-dir) BIN_DIR="$2"; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    --projects-file) PROJECTS_FILE="$2"; shift 2 ;;
    --exit-after) EXIT_AFTER="$2"; shift 2 ;;
    --keep-dir) KEEP_DIR=1; shift ;;
    -h|--help) echo "usage: $0 [--run-id ID] [--project-root DIR] [--bin-dir DIR] [--port PORT] [--projects-file FILE] [--exit-after SEC] [--keep-dir]" >&2; exit 0 ;;
    *) echo "isolated-stack: unknown option: $1" >&2; exit 2 ;;
  esac
done

if [ -n "$RUN_ID" ] && { [ "$RUN_ID" = "." ] || [ "$RUN_ID" = ".." ] || ! [[ "$RUN_ID" =~ ^[A-Za-z0-9._-]+$ ]]; }; then
  echo "isolated-stack: invalid --run-id: $RUN_ID" >&2; exit 2
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ -z "$PROJECT_ROOT" ]; then
  d="$SCRIPT_DIR"
  while [ "$d" != "/" ] && [ ! -f "$d/ledger/roster.md" ]; do d="$(dirname "$d")"; done
  if [ -f "$d/ledger/roster.md" ]; then PROJECT_ROOT="$d"; else PROJECT_ROOT="$PWD"; fi
fi
PROJECT_ROOT="$(cd "$PROJECT_ROOT" && pwd)"
if [ -n "$BIN_DIR" ]; then BIN_DIR="$(cd "$BIN_DIR" && pwd)"; fi
case "$PROJECTS_FILE" in ""|/*) ;; *) PROJECTS_FILE="$PWD/$PROJECTS_FILE" ;; esac

find_bin() {
  local n="$1" d proj ds=() cfg_base="" conf_file="${CH_BUILD_CONF:-$HOME/.config/codinghub/ch-build.conf}"
  proj="$(basename "$PROJECT_ROOT")"
  if [ -n "$BIN_DIR" ]; then ds+=("$BIN_DIR"); fi
  if [ -n "${CH_BUILD_CACHE_ROOT:-}" ]; then
    for k in 1 2 3; do ds+=("$CH_BUILD_CACHE_ROOT/host-slot-$k/release" "$CH_BUILD_CACHE_ROOT/host-slot-$k/debug"); done
  fi
  if [ -r "$conf_file" ]; then
    cfg_base="$(awk -F= '/^[[:space:]]*cache_root[[:space:]]*=/{v=$2; sub(/#.*/,"",v); gsub(/^[[:space:]]+|[[:space:]]+$/,"",v); print v; exit}' "$conf_file" 2>/dev/null || true)"
    cfg_base="${cfg_base/#\~\//$HOME/}"
  fi
  if [ -n "$cfg_base" ]; then
    for k in 1 2 3; do ds+=("$cfg_base/$proj/cargo/host-slot-$k/release" "$cfg_base/$proj/cargo/host-slot-$k/debug"); done
  fi
  local def_base="${XDG_CACHE_HOME:-$HOME/.cache}/codinghub/build"
  for k in 1 2; do ds+=("$def_base/$proj/cargo/host-slot-$k/release" "$def_base/$proj/cargo/host-slot-$k/debug"); done
  ds+=("$PROJECT_ROOT/work/subcli/cargo-target/release" "$PROJECT_ROOT/crates/target/release"
       "$PROJECT_ROOT/work/subcli/cargo-target/debug" "$HOME/.local/bin")
  for d in "${ds[@]}"; do if [ -x "$d/$n" ]; then echo "$d/$n"; return 0; fi; done
  command -v "$n"
}
HERDR_BIN="$(find_bin herdr-core || true)"
CORE_BIN="$(find_bin codinghub-core || true)"
WEBD_BIN="$(find_bin codinghub-webd || true)"
if [ -z "$HERDR_BIN" ] || [ -z "$CORE_BIN" ] || [ -z "$WEBD_BIN" ]; then
  echo "isolated-stack: herdr-core / codinghub-core / codinghub-webd not found" >&2; exit 1
fi

if [ -z "$PORT" ]; then
  for _ in $(seq 1 100); do
    p=$((20000 + RANDOM % 40000)); [ "$p" = "7320" ] && continue
    if command -v ss >/dev/null 2>&1 && ss -H -ltn "sport = :$p" 2>/dev/null | grep -q .; then continue; fi
    PORT="$p"; break
  done
fi
if [ -z "$PORT" ] || [ "$PORT" = "7320" ]; then echo "isolated-stack: no free non-7320 port" >&2; exit 1; fi

RUN_ID="${RUN_ID:-iso-$(date +%Y%m%d-%H%M%S)-$$}"
RUN_DIR="$PROJECT_ROOT/tmp/$RUN_ID"; FIXTURE_DIR="$RUN_DIR/fixture"
HOME_ISO="$RUN_DIR/home"; RUN_ISO="/tmp/ch-iso-$RUN_ID"
mkdir -p "$HOME_ISO/.config/codinghub" "$HOME_ISO/.config/herdr" "$HOME_ISO/.local/share" \
  "$HOME_ISO/.local/state" "$RUN_ISO/herdr-core" "$RUN_DIR/logs" "$FIXTURE_DIR/ledger" \
  "$FIXTURE_DIR/work/status" "$FIXTURE_DIR/work/runtime" "$FIXTURE_DIR/work/mail" "$FIXTURE_DIR/repo"
chmod 700 "$RUN_ISO"
cat > "$FIXTURE_DIR/ledger/roster.md" <<'EOF'
mode: M
full_access: true
## 成员
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|---|---|
| human | human | — | — | — | — | — | local | — | |
| leader | leader | claude | t-iso-leader | iso-sess-leader-001 | — | — | local | 在岗 | |
EOF
if [ -z "$PROJECTS_FILE" ]; then
  PROJECTS_FILE="$HOME_ISO/.config/codinghub/projects.json"
  printf '{"version":2,"projects":[{"dir":"%s","mode":"M"}]}\n' "$FIXTURE_DIR" > "$PROJECTS_FILE"
fi
CORE_SOCK="$RUN_ISO/codinghub-core.sock"; HERDR_SOCK="$RUN_ISO/herdr-core/core.sock"
hash_ws() {
  ( cd "$1" 2>/dev/null || exit 0
    for f in ledger/* work/status/watchdog.md work/runtime/seat-runtime.json; do
      if [ -f "$f" ]; then sha256sum "$f"; fi
    done | LC_ALL=C sort )
}
hash_ws "$PROJECT_ROOT" > "$RUN_DIR/logs/before.sha256"

HERDR_PID=""; CORE_PID=""; WEBD_PID=""; STACK_READY=0; VERIFY_OK=0
collect_iso_pids() {
  local skip=" $$ " p="$PPID" d kv hit
  while [ -n "$p" ] && [ "$p" -gt 1 ] 2>/dev/null; do
    skip+="$p "
    p="$(awk '/^PPid:/{print $2}' "/proc/$p/status" 2>/dev/null || true)"
  done
  for d in /proc/[0-9]*; do
    p="${d##*/}"
    case "$skip" in *" $p "*) continue ;; esac
    [ -O "$d" ] && [ -r "$d/environ" ] || continue
    hit=0
    while IFS= read -r -d '' kv; do
      if { [ -n "$HERDR_SOCK" ] && { [ "$kv" = "HC_SOCKET=$HERDR_SOCK" ] || [ "$kv" = "HERDR_CORE_SOCKET=$HERDR_SOCK" ]; }; } \
        || { [ -n "$CORE_SOCK" ] && [ "$kv" = "CODINGHUB_CORE_SOCK=$CORE_SOCK" ]; } \
        || { [ -n "$RUN_ISO" ] && [ "$kv" = "XDG_RUNTIME_DIR=$RUN_ISO" ]; }; then
        hit=1; break
      fi
    done < "$d/environ" 2>/dev/null || true
    [ "$hit" = "1" ] && echo "$p"
  done
}
signal_iso_tree() {
  local sig="$1" p
  for p in "$WEBD_PID" "$CORE_PID" "$HERDR_PID"; do
    if [ -n "$p" ]; then kill "-$sig" -- "-$p" 2>/dev/null || kill "-$sig" "$p" 2>/dev/null || true; fi
  done
  while IFS= read -r p; do
    [ -n "$p" ] && kill "-$sig" "$p" 2>/dev/null || true
  done < <(collect_iso_pids)
}
cleanup() {
  rc=$?; trap - EXIT INT TERM
  signal_iso_tree TERM
  sleep 0.3
  signal_iso_tree KILL
  hash_ws "$PROJECT_ROOT" > "$RUN_DIR/logs/after.sha256" 2>/dev/null || true
  if cmp -s "$RUN_DIR/logs/before.sha256" "$RUN_DIR/logs/after.sha256"; then
    VERIFY_OK=1; echo "VERIFY_OK: real workspace unchanged"
  else
    echo "VERIFY_FAILED: real workspace changed" >&2
    diff -u "$RUN_DIR/logs/before.sha256" "$RUN_DIR/logs/after.sha256" >&2 || true; rc=1
  fi
  rm -rf "$RUN_ISO"
  tmp_base="$(realpath -m "$PROJECT_ROOT/tmp")"
  run_real="$(realpath -m "$RUN_DIR")"
  if [ "$KEEP_DIR" = "1" ] || [ "$STACK_READY" != "1" ] || [ "$VERIFY_OK" != "1" ] \
    || { [ "$rc" -ne 0 ] && [ "$rc" -ne 130 ] && [ "$rc" -ne 143 ]; }; then
    echo "isolated-stack: kept $RUN_DIR"
  elif [ -n "$RUN_DIR" ] && [ -n "$tmp_base" ] && [ -n "$run_real" ] \
    && [ "$run_real" != "$tmp_base" ] && [ "$(dirname "$run_real")" = "$tmp_base" ]; then
    rm -rf "$run_real"
  else
    echo "isolated-stack: refusing unsafe cleanup path: $RUN_DIR" >&2; rc=1
  fi
  exit "$rc"
}
trap cleanup EXIT; trap 'exit 130' INT; trap 'exit 143' TERM

ISO_ENV=(
  "PATH=$PATH" "HOME=$HOME_ISO" "XDG_RUNTIME_DIR=$RUN_ISO"
  "XDG_CONFIG_HOME=$HOME_ISO/.config" "XDG_DATA_HOME=$HOME_ISO/.local/share"
  "XDG_STATE_HOME=$HOME_ISO/.local/state"
  "CODINGHUB_TEST=1" "CODINGHUB_CORE_SOCK=$CORE_SOCK"
  "CODINGHUB_PROJECTS_FILE=$PROJECTS_FILE"
  "HERDR_CORE_SOCKET=$HERDR_SOCK" "HC_SOCKET=$HERDR_SOCK"
  "CODINGHUB_WEBD_PORT=$PORT" "CODINGHUB_WEBD_HOST=127.0.0.1"
  "CODINGHUB_DISABLE_DELIVERY=0" "CODINGHUB_DISABLE_WATCHDOG=0" "CODINGHUB_DISABLE_SCHEDULE=0"
)
cd "$RUN_DIR"; SECONDS=0
setsid env -i "${ISO_ENV[@]}" "$HERDR_BIN" serve >"$RUN_DIR/logs/herdr-core.log" 2>&1 & HERDR_PID=$!
setsid env -i "${ISO_ENV[@]}" "$CORE_BIN" >"$RUN_DIR/logs/codinghub-core.log" 2>&1 & CORE_PID=$!
setsid env -i "${ISO_ENV[@]}" "$WEBD_BIN" >"$RUN_DIR/logs/codinghub-webd.log" 2>&1 & WEBD_PID=$!
deadline=$((SECONDS + 25)); ready=0
while [ "$SECONDS" -lt "$deadline" ]; do
  if ! kill -0 "$HERDR_PID" 2>/dev/null || ! kill -0 "$CORE_PID" 2>/dev/null || ! kill -0 "$WEBD_PID" 2>/dev/null; then
    echo "isolated-stack: service exited before readiness" >&2
    tail -n 20 "$RUN_DIR"/logs/*.log >&2 || true; exit 1
  fi
  if [ -S "$HERDR_SOCK" ] && [ -S "$CORE_SOCK" ] \
    && curl -s -o /dev/null --max-time 1 "http://127.0.0.1:$PORT/" 2>/dev/null; then
    ready=1; break
  fi
  sleep 0.2
done
if [ "$ready" != "1" ]; then
  echo "isolated-stack: timed out waiting for services" >&2
  tail -n 20 "$RUN_DIR"/logs/*.log >&2 || true; exit 1
fi
STACK_READY=1
cat <<EOF
ISOLATED_STACK_READY elapsed=${SECONDS}s
URL=http://127.0.0.1:$PORT
RUN_DIR=$RUN_DIR
FIXTURE_DIR=$FIXTURE_DIR
PROJECTS_FILE=$PROJECTS_FILE
CORE_SOCK=$CORE_SOCK
HERDR_SOCK=$HERDR_SOCK
HERDR_PID=$HERDR_PID
CORE_PID=$CORE_PID
WEBD_PID=$WEBD_PID
EOF
if [ -n "$EXIT_AFTER" ]; then sleep "$EXIT_AFTER"; else wait "$WEBD_PID" 2>/dev/null || true; fi
