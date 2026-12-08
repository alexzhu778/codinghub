#!/usr/bin/env bash
# Stage 082 S2 (D-028 / I-149): Launch codex with a private per-pane app-server
# connected via `--remote unix://<dir>/codex.sock` so session rollout/lock fds
# live inside the pane's process tree instead of escaping to a global daemon.

set -u

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
fa_source=""
fa_raw=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --full-access-flags)
      if [ "$#" -lt 2 ]; then
        printf '[codex-pane-launch] 错误：--full-access-flags 缺少参数值\n' >&2
        exit 2
      fi
      fa_source="arg"
      fa_raw="$2"
      shift 2
      ;;
    --full-access-flags=*)
      fa_source="arg"
      fa_raw="${1#*=}"
      shift
      ;;
    --)
      shift
      break
      ;;
    *)
      break
      ;;
  esac
done

bin="${1:-codex}"
if [ "$#" -gt 0 ]; then
  shift
fi
orig_args=("$@")

load_fa_flags_from_engines_json() {
  local json_path="$1"
  [ -f "$json_path" ] || return 0
  if command -v node >/dev/null 2>&1; then
    node -e '
      const fs = require("node:fs");
      try {
        const doc = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
        const arr = doc?.engines?.codex?.fullAccessFlags;
        if (Array.isArray(arr)) {
          for (const t of arr) {
            if (typeof t === "string" && t.trim()) process.stdout.write(t.trim() + "\n");
          }
        }
      } catch {}
    ' "$json_path" 2>/dev/null || true
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c '
import json, sys
try:
    with open(sys.argv[1], "r", encoding="utf-8") as f:
        doc = json.load(f)
    arr = (doc.get("engines") or {}).get("codex", {}).get("fullAccessFlags")
    if isinstance(arr, list):
        for t in arr:
            if isinstance(t, str) and t.strip():
                sys.stdout.write(t.strip() + "\n")
except Exception:
    pass
' "$json_path" 2>/dev/null || true
  fi
}

fa_flags=()
if [ "$fa_source" = "arg" ]; then
  if [ -n "$fa_raw" ]; then
    IFS=$' \t\r\n' read -r -a fa_flags <<< "$fa_raw"
  fi
elif [ "${CODINGHUB_PANE_FULL_ACCESS_FLAGS+set}" = "set" ]; then
  if [ -n "$CODINGHUB_PANE_FULL_ACCESS_FLAGS" ]; then
    IFS=$' \t\r\n' read -r -a fa_flags <<< "$CODINGHUB_PANE_FULL_ACCESS_FLAGS"
  fi
else
  engines_json="${CODINGHUB_ENGINES_JSON:-${AGENT_PANEL_ENGINES_JSON:-}}"
  if [ -z "$engines_json" ] && [ -n "${AGENT_PANEL_DATA_DIR:-}" ] && [ -f "$AGENT_PANEL_DATA_DIR/engines.json" ]; then
    engines_json="$AGENT_PANEL_DATA_DIR/engines.json"
  fi
  if [ -z "$engines_json" ]; then
    engines_json="$script_dir/engines.json"
  fi
  if [ -f "$engines_json" ]; then
    while IFS= read -r _tok; do
      [ -n "$_tok" ] && fa_flags+=("$_tok")
    done < <(load_fa_flags_from_engines_json "$engines_json")
  fi
fi

has_resume=0
resume_sid=""
has_full_access=0
has_explicit_restriction=0
has_approve_for_me=0
explicit_sandbox=""
explicit_approval=""
has_c_approval=0
has_c_sandbox=0
c_approval_val=""
c_sandbox_val=""
server_c_args=()
args_without_fa=()
args_without_perm=()

i=0
n=${#orig_args[@]}
end_of_opts=0

match_fa_at() {
  local idx="$1"
  local fa_len="${#fa_flags[@]}"
  [ "$fa_len" -gt 0 ] || return 1
  [ $((idx + fa_len)) -le "$n" ] || return 1
  local k=0
  while [ "$k" -lt "$fa_len" ]; do
    if [ "${orig_args[$((idx + k))]}" != "${fa_flags[$k]}" ]; then
      return 1
    fi
    k=$((k + 1))
  done
  return 0
}

is_perm_c_val() {
  local raw="$1"
  local trimmed="${raw#"${raw%%[![:space:]]*}"}"
  case "$trimmed" in
    approval_policy=*|approval_policy[[:space:]]*=*|\
    sandbox_mode=*|sandbox_mode[[:space:]]*=*|\
    approvals_reviewer=*|approvals_reviewer[[:space:]]*=*)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

extract_toml_scalar() {
  local v="$1"
  v="${v#"${v%%[![:space:]]*}"}"
  v="${v%"${v##*[![:space:]]}"}"
  if [[ "$v" == \"*\" && "$v" == *\" && ${#v} -ge 2 ]]; then
    v="${v:1:${#v}-2}"
  elif [[ "$v" == \'*\' && "$v" == *\' && ${#v} -ge 2 ]]; then
    v="${v:1:${#v}-2}"
  fi
  printf '%s' "$v"
}

classify_c_val() {
  local raw="$1"
  local trimmed="${raw#"${raw%%[![:space:]]*}"}"
  case "$trimmed" in
    approval_policy=*|approval_policy[[:space:]]*=*)
      has_c_approval=1
      has_explicit_restriction=1
      c_approval_val="$(extract_toml_scalar "${trimmed#*=}")"
      ;;
    sandbox_mode=*|sandbox_mode[[:space:]]*=*)
      has_c_sandbox=1
      has_explicit_restriction=1
      c_sandbox_val="$(extract_toml_scalar "${trimmed#*=}")"
      ;;
    approvals_reviewer=*|approvals_reviewer[[:space:]]*=*)
      has_explicit_restriction=1
      ;;
  esac
}

escape_toml_str() {
  local s="$1"
  if [[ "$s" =~ ^[A-Za-z0-9_-]+$ ]]; then
    printf '"%s"' "$s"
  else
    s="${s//\\/\\\\}"
    s="${s//\"/\\\"}"
    printf '"%s"' "$s"
  fi
}

while [ "$i" -lt "$n" ]; do
  tok="${orig_args[$i]}"
  if [ "$end_of_opts" -eq 1 ]; then
    if [ "$tok" = "resume" ]; then
      has_resume=1
    elif [ "$has_resume" -eq 1 ] && [ -z "$resume_sid" ] && [[ "$tok" =~ ^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$ ]]; then
      resume_sid="$tok"
    fi
    args_without_fa+=("$tok")
    args_without_perm+=("$tok")
    i=$((i + 1))
    continue
  fi

  if [ "$tok" = "--" ]; then
    end_of_opts=1
    args_without_fa+=("$tok")
    args_without_perm+=("$tok")
    i=$((i + 1))
    continue
  fi

  if match_fa_at "$i"; then
    has_full_access=1
    i=$((i + ${#fa_flags[@]}))
    continue
  fi

  case "$tok" in
    -s|--sandbox)
      has_explicit_restriction=1
      args_without_fa+=("$tok")
      if [ $((i + 1)) -lt "$n" ]; then
        explicit_sandbox="${orig_args[$((i + 1))]}"
        args_without_fa+=("$explicit_sandbox")
        i=$((i + 2))
      else
        i=$((i + 1))
      fi
      ;;
    -s=*|--sandbox=*)
      has_explicit_restriction=1
      explicit_sandbox="${tok#*=}"
      args_without_fa+=("$tok")
      i=$((i + 1))
      ;;
    -a|--ask-for-approval)
      has_explicit_restriction=1
      args_without_fa+=("$tok")
      if [ $((i + 1)) -lt "$n" ]; then
        explicit_approval="${orig_args[$((i + 1))]}"
        args_without_fa+=("$explicit_approval")
        i=$((i + 2))
      else
        i=$((i + 1))
      fi
      ;;
    -a=*|--ask-for-approval=*)
      has_explicit_restriction=1
      explicit_approval="${tok#*=}"
      args_without_fa+=("$tok")
      i=$((i + 1))
      ;;
    --approve-for-me)
      has_explicit_restriction=1
      has_approve_for_me=1
      args_without_fa+=("$tok")
      i=$((i + 1))
      ;;
    -c|--config)
      args_without_fa+=("$tok")
      server_c_args+=("$tok")
      if [ $((i + 1)) -lt "$n" ]; then
        val="${orig_args[$((i + 1))]}"
        args_without_fa+=("$val")
        server_c_args+=("$val")
        classify_c_val "$val"
        if ! is_perm_c_val "$val"; then
          args_without_perm+=("$tok" "$val")
        fi
        i=$((i + 2))
      else
        args_without_perm+=("$tok")
        i=$((i + 1))
      fi
      ;;
    -c=*|--config=*)
      val="${tok#*=}"
      args_without_fa+=("$tok")
      server_c_args+=("$tok")
      classify_c_val "$val"
      if ! is_perm_c_val "$val"; then
        args_without_perm+=("$tok")
      fi
      i=$((i + 1))
      ;;
    -m|--model|-p|--profile|-C|--cd|--remote)
      args_without_fa+=("$tok")
      args_without_perm+=("$tok")
      if [ $((i + 1)) -lt "$n" ]; then
        args_without_fa+=("${orig_args[$((i + 1))]}")
        args_without_perm+=("${orig_args[$((i + 1))]}")
        i=$((i + 2))
      else
        i=$((i + 1))
      fi
      ;;
    --model=*|--profile=*|--cd=*|--remote=*)
      args_without_fa+=("$tok")
      args_without_perm+=("$tok")
      i=$((i + 1))
      ;;
    --disable|--enable)
      args_without_fa+=("$tok")
      args_without_perm+=("$tok")
      server_c_args+=("$tok")
      if [ $((i + 1)) -lt "$n" ]; then
        val="${orig_args[$((i + 1))]}"
        args_without_fa+=("$val")
        args_without_perm+=("$val")
        server_c_args+=("$val")
        i=$((i + 2))
      else
        i=$((i + 1))
      fi
      ;;
    --disable=*|--enable=*)
      args_without_fa+=("$tok")
      args_without_perm+=("$tok")
      server_c_args+=("$tok")
      i=$((i + 1))
      ;;
    -*)
      args_without_fa+=("$tok")
      args_without_perm+=("$tok")
      i=$((i + 1))
      ;;
    *)
      if [ "$tok" = "resume" ]; then
        has_resume=1
      elif [ "$has_resume" -eq 1 ] && [ -z "$resume_sid" ] && [[ "$tok" =~ ^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$ ]]; then
        resume_sid="$tok"
      fi
      args_without_fa+=("$tok")
      args_without_perm+=("$tok")
      i=$((i + 1))
      ;;
  esac
done

if [ "$has_explicit_restriction" -eq 1 ]; then
  if [ -n "$explicit_sandbox" ] && [ "$has_c_sandbox" -eq 0 ]; then
    server_c_args+=(-c "sandbox_mode=$(escape_toml_str "$explicit_sandbox")")
  fi
  if [ -n "$explicit_approval" ] && [ "$has_c_approval" -eq 0 ]; then
    server_c_args+=(-c "approval_policy=$(escape_toml_str "$explicit_approval")")
  fi
  if [ "$has_approve_for_me" -eq 1 ]; then
    if [ -z "$explicit_sandbox" ] && [ "$has_c_sandbox" -eq 0 ]; then
      server_c_args+=(-c 'sandbox_mode="workspace-write"')
    fi
    if [ -z "$explicit_approval" ] && [ "$has_c_approval" -eq 0 ]; then
      server_c_args+=(-c 'approval_policy="on-request"')
    fi
  fi
fi

pre_resume_sandbox=""
pre_resume_approval=""
if [ "$has_resume" -eq 1 ]; then
  remote_args=(${args_without_perm[@]+"${args_without_perm[@]}"})
  if [ "$has_explicit_restriction" -eq 1 ]; then
    if [ "$has_c_sandbox" -eq 1 ]; then
      pre_resume_sandbox="$c_sandbox_val"
    elif [ -n "$explicit_sandbox" ]; then
      pre_resume_sandbox="$explicit_sandbox"
    elif [ "$has_approve_for_me" -eq 1 ]; then
      pre_resume_sandbox="workspace-write"
    fi
    if [ "$has_c_approval" -eq 1 ]; then
      pre_resume_approval="$c_approval_val"
    elif [ -n "$explicit_approval" ]; then
      pre_resume_approval="$explicit_approval"
    elif [ "$has_approve_for_me" -eq 1 ]; then
      pre_resume_approval="on-request"
    fi
  elif [ "$has_full_access" -eq 1 ]; then
    if [ "$has_c_approval" -eq 0 ]; then
      server_c_args+=(-c 'approval_policy="never"')
      pre_resume_approval="never"
    else
      pre_resume_approval="$c_approval_val"
    fi
    if [ "$has_c_sandbox" -eq 0 ]; then
      server_c_args+=(-c 'sandbox_mode="danger-full-access"')
      pre_resume_sandbox="danger-full-access"
    else
      pre_resume_sandbox="$c_sandbox_val"
    fi
  fi
elif [ "$has_explicit_restriction" -eq 1 ]; then
  remote_args=(${args_without_fa[@]+"${args_without_fa[@]}"})
else
  remote_args=(${orig_args[@]+"${orig_args[@]}"})
fi

utf8_byte_len() {
  local LC_ALL=C
  printf '%s' "${#1}"
}

dir=""
sock=""
srv=""
cli=""
_stopped=0

stop() {
  trap '' HUP INT TERM
  if [ "$_stopped" -eq 1 ]; then
    if [ -n "$dir" ]; then
      rm -rf "$dir" 2>/dev/null || true
      dir=""
    fi
    return 0
  fi
  _stopped=1

  # Unconditionally send TERM to client and private app-server (and its process group).
  if [ -n "$cli" ]; then
    kill -TERM "$cli" 2>/dev/null || true
  fi
  if [ -n "$srv" ]; then
    kill -TERM -- "-$srv" 2>/dev/null || true
    kill -TERM "$srv" 2>/dev/null || true
  fi

  # Bounded grace (8 * 50ms = 400ms) checking client, app-server PID, and app-server PGID.
  local ticks=0
  while [ "$ticks" -lt 8 ]; do
    local alive=0
    if [ -n "$cli" ] && kill -0 "$cli" 2>/dev/null; then
      alive=1
    fi
    if [ -n "$srv" ]; then
      if kill -0 -- "-$srv" 2>/dev/null || kill -0 "$srv" 2>/dev/null; then
        alive=1
      fi
    fi
    if [ "$alive" -eq 0 ]; then
      break
    fi
    sleep 0.05
    ticks=$((ticks + 1))
  done

  if [ -n "$cli" ]; then
    kill -KILL "$cli" 2>/dev/null || true
    wait "$cli" 2>/dev/null || true
    cli=""
  fi

  if [ -n "$srv" ]; then
    kill -KILL -- "-$srv" 2>/dev/null || true
    kill -KILL "$srv" 2>/dev/null || true
    wait "$srv" 2>/dev/null || true
    local kill_ticks=0
    while [ "$kill_ticks" -lt 10 ]; do
      if ! kill -0 -- "-$srv" 2>/dev/null && ! kill -0 "$srv" 2>/dev/null; then
        break
      fi
      kill -KILL -- "-$srv" 2>/dev/null || true
      kill -KILL "$srv" 2>/dev/null || true
      sleep 0.02
      kill_ticks=$((kill_ticks + 1))
    done
    srv=""
  fi

  if [ -n "$dir" ]; then
    rm -rf "$dir" 2>/dev/null || true
    dir=""
  fi

  # I-159：前台客户端/私有服务端已停，退回常驻 shell 前复位终端模式
  # （鼠标上报/括号粘贴/Kitty 键盘协议/modifyOtherKeys/备屏），与 rotate.mjs 的
  # SHELL_PTY_RESET_SEQ 逐字一致；仅在真实 tty 且未显式禁用 PTY 写入时输出。
  if { [ -t 0 ] || [ -t 1 ]; } && [ "${ROTATE_DISABLE_PTY_WRITE:-0}" != "1" ]; then
    printf '\033[?1000l\033[?1002l\033[?1003l\033[?1006l\033[?1004l\033[?2004l\033[=0;1u\033[<99u\033[>4;0m\033[?1049l\033[?25h' 2>/dev/null || true
  fi
}

fallback_no_server() {
  stop
  trap - EXIT HUP INT TERM
  printf '[codex-pane-launch] 警告：codex 私有 app-server 未能就绪（无 server 模式回退），直接前台启动 codex\n' >&2
  export CODINGHUB_CODEX_NO_SERVER=1
  if [ "$has_explicit_restriction" -eq 1 ]; then
    exec "$bin" ${args_without_fa[@]+"${args_without_fa[@]}"}
  else
    exec "$bin" ${orig_args[@]+"${orig_args[@]}"}
  fi
}

# 阶段 086 S2（D5 / I-167 路线 A）：exec 化后的伴随守护。
# 守护在独立进程组内阻塞读取一条匿名管道；写端只在 exec 之后由 codex 持有，
# codex 以任何方式结束（EOF 或进程消失）即执行与 stop() 相同的私有 app-server
# 善后，并输出 PTY 复位序列。守护的 stdin 是管道、stdout/stderr 指向 /dev/null，
# 因此复位写入改用 fork 前保留的真实 tty fd 7，而非 [ -t 0 ]/[ -t 1 ]。
codex_guard_proc_live() {
  local pid="$1"
  local line="" rest="" st=""
  [ -r "/proc/$pid/stat" ] || return 1
  IFS= read -r line < "/proc/$pid/stat" 2>/dev/null || return 1
  case "$line" in
    *") "*) ;;
    *) return 1 ;;
  esac
  rest="${line##*) }"
  st="${rest%% *}"
  case "$st" in
    Z|X|x) return 1 ;;
  esac
  return 0
}

codex_guard_cleanup() {
  trap '' HUP INT TERM TTOU
  local srv_pid="${srv:-}"
  local sock_dir="${dir:-}"
  if [ -n "$srv_pid" ]; then
    kill -TERM -- "-$srv_pid" 2>/dev/null || true
    if codex_guard_proc_live "$srv_pid"; then
      kill -TERM "$srv_pid" 2>/dev/null || true
    fi

    # 与 stop() 相同的有界宽限（8 * 50ms = 400ms）：/proc/<srv>/stat 判别
    # app-server 僵尸/消失，kill -0 判别进程组；两者都无即提前结束等待，
    # 避免僵尸把善后拖到 1s 门槛之外。
    local ticks=0
    while [ "$ticks" -lt 8 ]; do
      if ! codex_guard_proc_live "$srv_pid" && ! kill -0 -- "-$srv_pid" 2>/dev/null; then
        break
      fi
      sleep 0.05
      ticks=$((ticks + 1))
    done

    local kill_ticks=0
    while [ "$kill_ticks" -lt 10 ]; do
      kill -KILL -- "-$srv_pid" 2>/dev/null || true
      if codex_guard_proc_live "$srv_pid"; then
        kill -KILL "$srv_pid" 2>/dev/null || true
      fi
      if ! codex_guard_proc_live "$srv_pid" && ! kill -0 -- "-$srv_pid" 2>/dev/null; then
        break
      fi
      sleep 0.02
      kill_ticks=$((kill_ticks + 1))
    done
    srv=""
  fi

  if [ -n "$sock_dir" ]; then
    rm -rf "$sock_dir" 2>/dev/null || true
    dir=""
  fi

  # I-159：与 stop() 逐字相同的 11-ESC PTY 复位；守护内只能经 fork 前保留的
  # 真实 tty fd 7 判断/输出。
  if [ "${pane_tty_ok:-0}" = "1" ] && [ "${ROTATE_DISABLE_PTY_WRITE:-0}" != "1" ] && [ -t 7 ]; then
    printf '\033[?1000l\033[?1002l\033[?1003l\033[?1006l\033[?1004l\033[?2004l\033[=0;1u\033[<99u\033[>4;0m\033[?1049l\033[?25h' >&7 2>/dev/null || true
  fi
}

codex_guard_wait() {
  trap '' HUP INT TERM TTOU
  exec >/dev/null 2>&1
  local wake_pid="${codex_pid:-}"
  local read_rc=0 st=""
  while :; do
    if IFS= read -r -t 0.05 _; then
      continue
    else
      read_rc=$?
      if [ "$read_rc" -le 128 ]; then
        break
      fi
    fi
    # 防 codex 派生的长期孙进程继承写端导致 EOF 延迟：codex 消失或成僵尸即走善后。
    if [ -z "$wake_pid" ] || ! kill -0 "$wake_pid" 2>/dev/null; then
      break
    fi
    st=""
    st="$(< "/proc/$wake_pid/stat")" 2>/dev/null || st=""
    case "$st" in
      *") Z "*) break ;;
    esac
  done
  codex_guard_cleanup
  exit 0
}

set -m
trap stop EXIT
trap 'stop; exit 129' HUP
trap 'stop; exit 130' INT
trap 'stop; exit 143' TERM

if [ "${CODINGHUB_CODEX_PANE_FORCE_NO_SERVER:-0}" = "1" ]; then
  fallback_no_server
fi

base="${CODINGHUB_CODEX_SOCK_BASE:-/tmp}"
base="${base%/}"
if [ -z "$base" ]; then
  base="/tmp"
fi
probe_sock="$base/codex-pane-XXXXXX/codex.sock"
if [ "$(utf8_byte_len "$probe_sock")" -le 107 ]; then
  mkdir -p "$base" 2>/dev/null || true
  dir=$(mktemp -d "$base/codex-pane-XXXXXX" 2>/dev/null || true)
  if [ -n "$dir" ]; then
    chmod 700 "$dir" 2>/dev/null || true
    sock="$dir/codex.sock"
  fi
fi

if [ -z "$dir" ] || [ "$(utf8_byte_len "$sock")" -gt 107 ]; then
  if [ -n "$dir" ]; then
    rm -rf "$dir" 2>/dev/null || true
    dir=""
  fi
  dir=$(mktemp -d "/tmp/codex-pane-XXXXXX" 2>/dev/null || true)
  if [ -n "$dir" ]; then
    chmod 700 "$dir" 2>/dev/null || true
    sock="$dir/codex.sock"
  fi
fi

if [ -z "$dir" ] || [ "$(utf8_byte_len "$sock")" -gt 107 ]; then
  fallback_no_server
fi

"$bin" app-server ${server_c_args[@]+"${server_c_args[@]}"} --listen "unix://$sock" </dev/null >/dev/null 2>"$dir/app-server.log" &
srv=$!

ready=0
attempt=0
while [ "$attempt" -lt 160 ]; do
  if [ -S "$sock" ] && kill -0 "$srv" 2>/dev/null; then
    ready=1
    break
  fi
  if ! kill -0 "$srv" 2>/dev/null; then
    break
  fi
  sleep 0.05
  attempt=$((attempt + 1))
done

if [ "$ready" -ne 1 ]; then
  fallback_no_server
fi

# Codex 0.173 app-server thread/resume restores permissions from the rollout file
# unless the thread is already loaded with the requested overrides before `--remote`
# TUI connects (TUI itself refuses permission override flags under `--remote resume`).
if [ "$has_resume" -eq 1 ] && [ -n "$resume_sid" ] && { [ -n "$pre_resume_sandbox" ] || [ -n "$pre_resume_approval" ]; }; then
  if command -v node >/dev/null 2>&1; then
    node -e '
      const net = require("node:net");
      const crypto = require("node:crypto");
      const [sockPath, threadId, approvalPolicy, sandbox] = process.argv.slice(1);
      const sock = net.createConnection(sockPath);
      const key = crypto.randomBytes(16).toString("base64");
      let buf = Buffer.alloc(0);
      let upgraded = false;
      let done = false;
      const finish = () => { if (done) return; done = true; clearTimeout(timer); try { sock.destroy(); } catch {} process.exit(0); };
      const timer = setTimeout(finish, 1500);
      const sendFrame = (obj) => {
        const p = Buffer.from(JSON.stringify(obj), "utf8");
        const mask = crypto.randomBytes(4);
        const hdr = p.length < 126
          ? Buffer.from([0x81, 0x80 | p.length])
          : Buffer.from([0x81, 0x80 | 126, (p.length >> 8) & 0xff, p.length & 0xff]);
        const masked = Buffer.alloc(p.length);
        for (let i = 0; i < p.length; i++) masked[i] = p[i] ^ mask[i & 3];
        sock.write(Buffer.concat([hdr, mask, masked]));
      };
      const resumeParams = { threadId };
      if (approvalPolicy) resumeParams.approvalPolicy = approvalPolicy;
      if (sandbox) resumeParams.sandbox = sandbox;
      sock.on("connect", () => {
        sock.write(`GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: ${key}\r\nSec-WebSocket-Version: 13\r\n\r\n`);
      });
      sock.on("data", (chunk) => {
        buf = Buffer.concat([buf, chunk]);
        if (!upgraded) {
          const i = buf.indexOf("\r\n\r\n");
          if (i < 0) return;
          buf = buf.subarray(i + 4);
          upgraded = true;
          sendFrame({ jsonrpc: "2.0", id: 1, method: "initialize", params: { clientInfo: { name: "codex-pane-launch", version: "1.0" } } });
        }
        while (buf.length >= 2) {
          const op = buf[0] & 0x0f;
          let len = buf[1] & 0x7f;
          let off = 2;
          if (len === 126) { if (buf.length < 4) return; len = buf.readUInt16BE(2); off = 4; }
          else if (len === 127) { if (buf.length < 10) return; len = Number(buf.readBigUInt64BE(2)); off = 10; }
          if (buf.length < off + len) return;
          const payload = buf.subarray(off, off + len);
          buf = buf.subarray(off + len);
          if (op === 1) {
            let msg = null;
            try { msg = JSON.parse(payload.toString("utf8")); } catch {}
            if (msg?.id === 1) {
              sendFrame({ jsonrpc: "2.0", method: "initialized" });
              sendFrame({ jsonrpc: "2.0", id: 2, method: "thread/resume", params: resumeParams });
            } else if (msg?.id === 2) {
              finish();
              return;
            }
          } else if (op === 8) {
            finish();
            return;
          }
        }
      });
      sock.on("end", finish);
      sock.on("close", finish);
      sock.on("error", finish);
    ' "$sock" "$resume_sid" "$pre_resume_approval" "$pre_resume_sandbox" </dev/null >/dev/null 2>&1 || true
  fi
fi

# 阶段 086 S2（D5 / I-167 路线 A）：前台进程直接 exec 成 codex（PID/进程组/PTY
# 前台组不变），由独立进程组内的伴随守护负责 codex 结束后的善后。写端只由 exec
# 之后的 codex 持有：app-server 在此前启动、守护在 fork 时已关闭 coproc 写端。
pane_tty_ok=0
if [ -t 0 ] || [ -t 1 ]; then
  pane_tty_ok=1
  if [ -t 1 ]; then
    exec 7>&1
  else
    exec 7>&0
  fi
fi

codex_pid=$$
coproc CODEX_GUARD { codex_guard_wait; }
guard_read_fd="${CODEX_GUARD[0]}"
guard_write_fd="${CODEX_GUARD[1]}"
# 重新 open 写端以清除 coproc fd 的 CLOEXEC（exec 后 codex 必须继续持有该 fd）。
if [ -e "/proc/self/fd/$guard_write_fd" ]; then
  exec 9>"/proc/self/fd/$guard_write_fd"
else
  exec 9>"/dev/fd/$guard_write_fd"
fi
eval "exec ${guard_read_fd}<&-"
eval "exec ${guard_write_fd}>&-"
if [ "$pane_tty_ok" -eq 1 ]; then
  exec 7>&-
fi
trap - EXIT HUP INT TERM
set +m

exec "$bin" --remote "unix://$sock" ${remote_args[@]+"${remote_args[@]}"}

# 仅 exec 自身失败时可达：关闭写端让守护善后，同时走启动期 stop() 兜底。
rc=$?
exec 9>&- 2>/dev/null || true
stop
exit "$rc"
