#!/usr/bin/env bash
set -euo pipefail

# Isolated portal lifecycle & prod-binary verification helper.
# Never kills by process name; always verifies PID + /proc/<pid>/stat starttime.

TIMEOUT_SEC="${ISO_PORTAL_CMD_TIMEOUT:-20}"
TTL_SEC="${ISO_PORTAL_TTL_SEC:-1800}"
MARKER=".iso-portal-owned"
LEDGER_SUM_FILE="ledger.sha256"
SELF="$(readlink -f "$0")"
SCRIPT_PROJECT="$(cd "$(dirname "$SELF")/.." && pwd)"
if [[ -n "${ISO_PORTAL_PROJECT_ROOT:-}" ]]; then PROJECT_ROOT="$ISO_PORTAL_PROJECT_ROOT"
elif [[ -d "$(dirname "$SCRIPT_PROJECT")/ledger" ]]; then PROJECT_ROOT="$(cd "$(dirname "$SCRIPT_PROJECT")" && pwd)"
else PROJECT_ROOT="$SCRIPT_PROJECT"; fi
PROJECT_ROOT="$(readlink -f "$PROJECT_ROOT")"
HERDR_BIN="${ISO_PORTAL_HERDR_BIN:-$(command -v herdr-core || true)}"
CORE_BIN="${ISO_PORTAL_CORE_BIN:-$(command -v codinghub-core || true)}"
HC_BIN="${ISO_PORTAL_HC_BIN:-$(command -v hc || true)}"
RUN_ROOT=""; RUN_NAME=""; RUN_CMD_PID=""; RUN_CMD_START=""

die() { echo "ERROR: $*" >&2; exit 2; }

proc_starttime() {
  local pid="$1"
  [[ -r "/proc/$pid/stat" ]] || return 1
  awk '{ pos=index($0,") "); rest=substr($0,pos+2); split(rest,f," "); print f[20] }' "/proc/$pid/stat"
}

is_alive_exact() {
  local pid="$1" start="$2"
  [[ -n "$pid" && -n "$start" ]] || return 1
  [[ -d "/proc/$pid" ]] || return 1
  local cur
  cur="$(proc_starttime "$pid" 2>/dev/null || true)"
  [[ "$cur" == "$start" ]]
}

record_pid() {
  local file="$1" pid="$2" start
  start="$(proc_starttime "$pid")" || die "failed to read starttime for pid $pid"
  printf '%s %s\n' "$pid" "$start" >"$file"
}
self_pgid() { ps -o pgid= -p $$ 2>/dev/null | tr -d ' '; }

kill_group_pid() {
  local pid="$1" start="${2:-}" label="${3:-proc}" pgid target
  [[ -n "$pid" ]] || return 0
  if [[ -n "$start" ]] && ! is_alive_exact "$pid" "$start" && ! kill -0 -- -"$pid" 2>/dev/null; then return 0; fi
  kill -0 "$pid" 2>/dev/null || kill -0 -- -"$pid" 2>/dev/null || return 0
  pgid="$(ps -o pgid= -p "$pid" 2>/dev/null | tr -d ' ' || true)"; target="${pgid:-$pid}"
  if [[ "$target" == "$pid" && "$(self_pgid)" != "$pid" ]]; then kill -TERM -- -"$pid" "$pid" 2>/dev/null || true
  else kill -TERM "$pid" 2>/dev/null || true; fi
  for _ in $(seq 1 20); do
    if ! kill -0 -- -"$target" 2>/dev/null && ! { [[ -n "$start" ]] && is_alive_exact "$pid" "$start"; }; then break; fi
    sleep 0.1
  done
  if kill -0 -- -"$target" 2>/dev/null || { [[ -n "$start" ]] && is_alive_exact "$pid" "$start"; }; then
    if [[ "$target" == "$pid" && "$(self_pgid)" != "$pid" ]]; then kill -KILL -- -"$pid" "$pid" 2>/dev/null || true
    else kill -KILL "$pid" 2>/dev/null || true; fi
  fi
  echo "stopped $label pid=$pid"
}

kill_recorded_pid() {
  local file="$1" label="${2:-proc}" pid start
  [[ -f "$file" ]] || return 0
  read -r pid start <"$file" || { rm -f "$file"; return 0; }
  if is_alive_exact "$pid" "$start" || kill -0 -- -"$pid" 2>/dev/null; then kill_group_pid "$pid" "$start" "$label"; fi
  rm -f "$file"
}
require_owned_root() {
  local root="$1"
  [[ -n "$root" && -d "$root" && -f "$root/$MARKER" ]] || die "missing $MARKER in $root"
}

capture_ledger_sha256() {
  local repo_root="$1" out="$2"
  if [[ -d "$repo_root/ledger" ]]; then
    (cd "$repo_root" && find ledger -type f | sort | xargs -r sha256sum) >"$out"
  else
    : >"$out"
  fi
}

verify_ledger_sha256() {
  local repo_root="$1" sumfile="$2"
  [[ -s "$sumfile" ]] || return 0
  (cd "$repo_root" && sha256sum -c --quiet "$sumfile") || die "ledger/* SHA-256 mismatch!"
}
g049_self_check() {
  local root="$1" port="$2" uid real_home svc pid start fd target pat pats=("/tmp/codinghub-ovisd-")
  uid="$(id -u)"; pats+=("/run/user/$uid/")
  real_home="$(getent passwd "$uid" 2>/dev/null | cut -d: -f6 || true)"
  if [[ -n "$real_home" ]]; then
    pats+=("$real_home/.config/codinghub" "$real_home/.local/share/codinghub" "$real_home/.local/state/codinghub" "$real_home/.config/ovis")
  fi
  for svc in herdr core webd; do
    [[ -f "$root/run/$svc.pid" ]] || die "g049: missing $svc pid file"
    read -r pid start <"$root/run/$svc.pid"
    is_alive_exact "$pid" "$start" || die "g049: $svc pid=$pid dead/stale"
    [[ -d "/proc/$pid/fd" ]] || die "g049: missing /proc/$pid/fd for $svc"
    for fd in "/proc/$pid/fd"/*; do
      target="$(readlink "$fd" 2>/dev/null || true)"; [[ -n "$target" ]] || continue
      for pat in "${pats[@]}"; do
        if [[ -n "$pat" && "$target" == *"$pat"* ]]; then die "g049: $svc fd=$fd points to host path $target"; fi
      done
    done
  done
  local lines; lines="$(ss -Htln "sport = :$port" 2>/dev/null || true)"
  [[ -n "$lines" ]] || die "g049: no TCP listener on :$port"
  while IFS= read -r line; do
    [[ -n "$line" ]] || continue
    [[ "$(awk '{print $4}' <<<"$line")" == "127.0.0.1:$port" ]] || die "g049: unexpected listener [$line] (expected only 127.0.0.1:$port)"
  done <<<"$lines"
  [[ -n "$HC_BIN" && -x "$HC_BIN" ]] || die "g049: hc binary not found"
  local hc_out hc_count
  hc_out="$(timeout -k 1s "$TIMEOUT_SEC" env HOME="$root/home" XDG_CONFIG_HOME="$root/cfg" HC_SOCKET="$root/rt/herdr.sock" HERDR_CORE_SOCKET="$root/rt/herdr.sock" "$HC_BIN" ls 2>/dev/null)" || die "g049: hc ls failed"
  hc_count="$(python3 -c 'import json,sys; print(len(json.load(sys.stdin).get("terminals",[])))' <<<"$hc_out" 2>/dev/null)" || die "g049: bad hc ls output: $hc_out"
  [[ "$hc_count" == "0" ]] || die "g049: isolated hc ls terminals=$hc_count (expected 0)"
  echo "g049: sockets-ok listen=127.0.0.1:$port hc_terminals=0"
}

validate_port() { [[ "$1" =~ ^[0-9]+$ && "$1" -ge 17300 && "$1" -le 17999 ]] || die "port must be in 17300..=17999: $1"; }
validate_name() { [[ "$1" =~ ^[A-Za-z0-9_-]{1,16}$ ]] || die "invalid --name (need [A-Za-z0-9_-]{1,16}): $1"; }
root_for_name() { validate_name "$1"; printf '%s/tmp/iso-portal-%s\n' "$PROJECT_ROOT" "$1"; }

build_env() {
  local abs_root="$1" port="$2"
  ENV_ARGS=(
    PATH="$abs_root/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" LANG="${LANG:-C.UTF-8}" TZ="${TZ:-UTC}"
    INITIALIZER_HOST="127.0.0.1" INITIALIZER_PORT="$port" HOME="$abs_root/home"
    XDG_CONFIG_HOME="$abs_root/cfg" XDG_DATA_HOME="$abs_root/data" XDG_STATE_HOME="$abs_root/state" XDG_RUNTIME_DIR="$abs_root/rt"
    CODINGHUB_AUTH_FILE="$abs_root/cfg/auth.json" CODINGHUB_DEVICES_FILE="$abs_root/cfg/devices.json" CODINGHUB_PROJECTS_FILE="$abs_root/cfg/projects.json"
    CODINGHUB_WORKSPACES_FILE="$abs_root/cfg/workspaces.json" CODINGHUB_PLUGINS_DIR="$abs_root/cfg/plugins"
    CODINGHUB_OVIS_ENV_FILE="$abs_root/cfg/ovis.env" OVIS_ENV_FILE="$abs_root/cfg/ovis.env" OVIS_DEVICES_FILE="$abs_root/cfg/ovis-devices.json"
    HERDR_CORE_SOCKET="$abs_root/rt/herdr.sock" HC_SOCKET="$abs_root/rt/herdr.sock" HERDR_CONFIG_PATH="$abs_root/cfg/herdr.toml" HERDR_PLUGIN_CONFIG_DIR="$abs_root/cfg/herdr-plugins"
    CODINGHUB_CORE_SOCK="$abs_root/rt/core.sock" CODINGHUB_CORE_SOCKET="$abs_root/rt/core.sock"
    CODINGHUB_OVISD_SOCKET="$abs_root/rt/ovisd.sock" OVISD_UNIX_SOCKET="$abs_root/rt/ovisd.sock" CODINGHUB_OVISD_STATE_DIR="$abs_root/state/ovisd"
    AGENT_PANEL_DATA_DIR="$abs_root/data/agent-panel" AGENT_PANEL_UNIX_SOCKET="$abs_root/rt/agent-panel.sock"
    CODINGHUB_AGENT_PANEL_SOCKET="$abs_root/rt/agent-panel.sock" CODINGHUB_PANEL_SOCKET="$abs_root/rt/agent-panel.sock"
    OVIS_URL="http://127.0.0.1:1" CODINGHUB_WEBD_EMBED="off"
  )
}

proc_alive_from_pidfile() { local pid start; [[ -f "$1" ]] && read -r pid start <"$1" && is_alive_exact "$pid" "$start"; }

wait_for_socket() {
  local root="$1" svc="$2" sock="$3"
  for _ in $(seq 1 150); do
    [[ -S "$sock" ]] && return 0
    if ! proc_alive_from_pidfile "$root/run/$svc.pid"; then tail -n 30 "$root/logs/$svc.log" >&2 2>/dev/null || true; die "$svc exited before creating $sock"; fi
    sleep 0.1
  done
  tail -n 30 "$root/logs/$svc.log" >&2 2>/dev/null || true; die "$svc timeout waiting for $sock"
}

wait_for_webd() {
  local root="$1" port="$2" body
  for _ in $(seq 1 200); do
    if timeout -k 1s 2s curl -fsS "http://127.0.0.1:$port/_portal/health" >/dev/null 2>&1; then
      body="$(timeout -k 1s 2s curl -fsS "http://127.0.0.1:$port/_portal/api/auth/status" 2>/dev/null || true)"
      if grep -q '"authenticated":true' <<<"$body" && grep -q '"testMode":true' <<<"$body"; then return 0; fi
    fi
    if ! proc_alive_from_pidfile "$root/run/webd.pid"; then tail -n 40 "$root/logs/webd.log" >&2 2>/dev/null || true; die "webd exited before becoming healthy"; fi
    sleep 0.1
  done
  tail -n 40 "$root/logs/webd.log" >&2 2>/dev/null || true; die "webd failed health/auth check on 127.0.0.1:$port"
}
cmd_start() {
  local port="" name="" ttl="$TTL_SEC" webd_bin="${ISO_PORTAL_WEBD_BIN:-$(command -v codinghub-webd || true)}"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --port) port="${2:-}"; shift 2 ;; --port=*) port="${1#*=}"; shift ;;
      --name) name="${2:-}"; shift 2 ;; --name=*) name="${1#*=}"; shift ;;
      --ttl-sec) ttl="${2:-}"; shift 2 ;; --ttl-sec=*) ttl="${1#*=}"; shift ;;
      --webd-bin) webd_bin="${2:-}"; shift 2 ;; --webd-bin=*) webd_bin="${1#*=}"; shift ;;
      *) die "unknown start option: $1" ;;
    esac
  done
  [[ -n "$port" && -n "$name" ]] || die "start requires --port and --name"
  validate_port "$port"; validate_name "$name"
  [[ "$ttl" =~ ^[0-9]+$ && "$ttl" -ge 1 ]] || die "invalid --ttl-sec: $ttl"
  [[ -n "$webd_bin" && -x "$webd_bin" ]] || die "webd binary not executable: $webd_bin"
  [[ -n "$HERDR_BIN" && -x "$HERDR_BIN" ]] || die "herdr-core binary not found"
  [[ -n "$CORE_BIN" && -x "$CORE_BIN" ]] || die "codinghub-core binary not found"
  local root; root="$(root_for_name "$name")"
  local bin="$webd_bin" repo_root="$PROJECT_ROOT"
  [[ ! -e "$root" && ! -L "$root" ]] || die "iso root already exists: $root (stop first)"
  mkdir -p "$PROJECT_ROOT/tmp"; mkdir "$root"; chmod 0700 "$root"
  mkdir -p "$root/home" "$root/cfg" "$root/data" "$root/state" "$root/rt" "$root/run" "$root/logs" "$root/bin"
  printf 'owned\n' >"$root/$MARKER"
  printf '%s\n' "$port" >"$root/run/port"
  printf '%s\n' "$repo_root" >"$root/run/repo_root"
  cat >"$root/bin/systemctl" <<'EOF'
#!/usr/bin/env bash
echo "iso-portal stub systemctl: disabled in isolated mode" >&2
exit 0
EOF
  chmod 0755 "$root/bin/systemctl"
  capture_ledger_sha256 "$repo_root" "$root/run/$LEDGER_SUM_FILE"
  build_env "$root" "$port"
  setsid env -i "${ENV_ARGS[@]}" "$HERDR_BIN" serve </dev/null >>"$root/logs/herdr.log" 2>&1 &
  record_pid "$root/run/herdr.pid" "$!"; wait_for_socket "$root" herdr "$root/rt/herdr.sock"
  setsid env -i "${ENV_ARGS[@]}" "$CORE_BIN" </dev/null >>"$root/logs/core.log" 2>&1 &
  record_pid "$root/run/core.pid" "$!"; wait_for_socket "$root" core "$root/rt/core.sock"
  setsid env -i "${ENV_ARGS[@]}" "$bin" --test-no-auth "$root" </dev/null >>"$root/logs/webd.log" 2>&1 &
  record_pid "$root/run/webd.pid" "$!"; wait_for_webd "$root" "$port"
  setsid env ISO_PORTAL_PROJECT_ROOT="$PROJECT_ROOT" bash -c 'sleep "$1"; "$2" stop --name "$3" >/dev/null 2>&1 || true' _ "$ttl" "$SELF" "$name" </dev/null >/dev/null 2>&1 &
  record_pid "$root/run/watchdog.pid" "$!"
  echo "started iso-portal name=$name port=$port root=$root ttl=${ttl}s"
  g049_self_check "$root" "$port"
}

cmd_status() {
  local name=""
  while [[ $# -gt 0 ]]; do case "$1" in --name) name="${2:-}"; shift 2 ;; --name=*) name="${1#*=}"; shift ;; *) die "unknown status option: $1" ;; esac; done
  [[ -n "$name" ]] || die "missing --name"
  local root; root="$(root_for_name "$name")"; require_owned_root "$root"
  local port; port="$(cat "$root/run/port" 2>/dev/null || echo 17320)"
  local svc state out="status=running port=$port"
  for svc in herdr core webd; do proc_alive_from_pidfile "$root/run/$svc.pid" && state=alive || state=dead; out+=" $svc=$state"; done
  verify_ledger_sha256 "$PROJECT_ROOT" "$root/run/$LEDGER_SUM_FILE"
  g049_self_check "$root" "$port"; echo "$out"
}

reap_isolated_root_procs() {
python3 - "$1" "$$" "$PPID" <<'PY'
import os,sys,time,re,signal,subprocess
root=(sys.argv[1].rstrip('/')+'/').encode(); skip={str(os.getpid()),sys.argv[2],sys.argv[3]}; mypgid=str(os.getpgrp())
def info(pid):
    try:
        st=open('/proc/%s/stat'%pid,'rb').read().rsplit(b') ',1)[1].split()
        return (root in open('/proc/%s/cmdline'%pid,'rb').read()+open('/proc/%s/environ'%pid,'rb').read(), st[19].decode(), st[2].decode())
    except Exception: return (False,'','')
def kill(pid,sig):
    try: os.kill(pid,sig)
    except Exception: pass
for _ in range(4):
    pids={}
    for d in os.listdir('/proc'):
        if d.isdigit() and d not in skip:
            own,st,pg=info(d)
            if own and pg!=mypgid: pids[int(d)]=st
    units=set()
    for p in pids:
        try:
            m=re.search(r'[/ ](hc-[^/]*\.service)$',open('/proc/%d/cgroup'%p).read().strip())
            if m: units.add(m.group(1))
        except Exception: pass
    for u in units:
        try:
            mp=subprocess.check_output(['/usr/bin/systemctl','--user','show','-p','MainPID','--value',u],timeout=5,text=True).strip()
            if mp.isdigit() and (int(mp) in pids or info(mp)[0]):
                print('stopping isolated unit '+u,flush=True); subprocess.run(['timeout','10','/usr/bin/systemctl','--user','stop',u],timeout=12)
        except Exception: pass
    for p in pids: kill(p,signal.SIGTERM)
    end=time.time()+2
    while time.time()<end and any(info(str(p))[1]==s for p,s in pids.items()): time.sleep(0.05)
    for p,s in pids.items(): info(str(p))[1]==s and kill(p,signal.SIGKILL)
    time.sleep(0.15)
PY
}
cmd_stop() {
  local name=""
  while [[ $# -gt 0 ]]; do case "$1" in --name) name="${2:-}"; shift 2 ;; --name=*) name="${1#*=}"; shift ;; *) die "unknown stop option: $1" ;; esac; done
  [[ -n "$name" ]] || die "missing --name"
  local root; root="$(root_for_name "$name")"; require_owned_root "$root"
  local wd_pid="" wd_start=""
  [[ -f "$root/run/watchdog.pid" ]] && read -r wd_pid wd_start <"$root/run/watchdog.pid" || true
  kill_recorded_pid "$root/run/webd.pid" webd
  kill_recorded_pid "$root/run/core.pid" core
  kill_recorded_pid "$root/run/herdr.pid" herdr
  reap_isolated_root_procs "$root"
  verify_ledger_sha256 "$PROJECT_ROOT" "$root/run/$LEDGER_SUM_FILE"
  rm -rf "$root"
  reap_isolated_root_procs "$root"
  if [[ -n "$wd_pid" ]]; then
    local wd_pgid; wd_pgid="$(ps -o pgid= -p "$wd_pid" 2>/dev/null | tr -d ' ' || true)"
    if [[ -n "$wd_pgid" && "$(self_pgid)" == "$wd_pgid" ]]; then echo "skip watchdog pid=$wd_pid (stop caller in same group)"
    else kill_group_pid "$wd_pid" "$wd_start" watchdog || true; fi
  fi
  echo "stopped iso-portal name=$name"
}

cleanup_run() {
  if [[ -n "$RUN_CMD_PID" ]]; then kill_group_pid "$RUN_CMD_PID" "$RUN_CMD_START" "run-cmd" >/dev/null 2>&1 || true; RUN_CMD_PID=""; fi
  if [[ -n "$RUN_ROOT" && -d "$RUN_ROOT" ]]; then "$SELF" stop --name "$RUN_NAME" >/dev/null 2>&1 || true; fi
  RUN_ROOT=""
}

cmd_run() {
  local port="" name="" ttl="$TTL_SEC" webd_bin="${ISO_PORTAL_WEBD_BIN:-$(command -v codinghub-webd || true)}" cmd_timeout="180"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --port) port="${2:-}"; shift 2 ;; --port=*) port="${1#*=}"; shift ;;
      --name) name="${2:-}"; shift 2 ;; --name=*) name="${1#*=}"; shift ;;
      --ttl-sec) ttl="${2:-}"; shift 2 ;; --ttl-sec=*) ttl="${1#*=}"; shift ;;
      --timeout) cmd_timeout="${2:-}"; shift 2 ;; --timeout=*) cmd_timeout="${1#*=}"; shift ;;
      --webd-bin) webd_bin="${2:-}"; shift 2 ;; --webd-bin=*) webd_bin="${1#*=}"; shift ;;
      --) shift; break ;; *) die "unknown run option: $1" ;;
    esac
  done
  [[ -n "$port" && -n "$name" ]] || die "run requires --port and --name"
  validate_port "$port"; validate_name "$name"
  [[ "$ttl" =~ ^[0-9]+$ && "$ttl" -ge 1 ]] || die "invalid --ttl-sec: $ttl"
  [[ "$cmd_timeout" =~ ^[0-9]+$ && "$cmd_timeout" -ge 1 ]] || die "invalid --timeout: $cmd_timeout"
  [[ -n "$webd_bin" && -x "$webd_bin" ]] || die "webd binary not executable: $webd_bin"
  [[ $# -gt 0 ]] || die "run requires -- <cmd...>"
  cmd_start --port "$port" --name "$name" --ttl-sec "$ttl" --webd-bin "$webd_bin"
  local root; root="$(root_for_name "$name")"
  RUN_ROOT="$root"; RUN_NAME="$name"; RUN_CMD_PID=""; RUN_CMD_START=""
  trap cleanup_run EXIT
  build_env "$root" "$port"
  setsid timeout -k 3s "$cmd_timeout" env -i "${ENV_ARGS[@]}" "$@" </dev/null &
  RUN_CMD_PID=$!; RUN_CMD_START="$(proc_starttime "$RUN_CMD_PID" 2>/dev/null || true)"
  local rc=0; wait "$RUN_CMD_PID" || rc=$?
  kill_group_pid "$RUN_CMD_PID" "$RUN_CMD_START" "run-cmd" || true; RUN_CMD_PID=""
  "$SELF" stop --name "$name" >/dev/null 2>&1 || true; RUN_ROOT=""; trap - EXIT
  exit "$rc"
}
cmd_verify_prod_bin() {
  local bin="${1:?usage: iso-portal.sh verify-prod-bin <prod-webd-bin> [port]}"
  local port="${2:-17399}"
  [[ -x "$bin" ]] || die "binary not executable: $bin"
  [[ "$port" -ge 17300 && "$port" -le 17999 ]] || die "port must be in 17300..=17999"

  if LC_ALL=C grep -a -E 'test[-_]no[-_]auth' "$bin" >/dev/null; then
    die "prod binary contains forbidden test-no-auth/test_no_auth symbol/string"
  fi
  echo "PASS [1/3] strings clean (no test-no-auth/test_no_auth)"

  if timeout 5 "$bin" --test-no-auth </dev/null >/dev/null 2>&1; then
    die "prod binary accepted --test-no-auth (expected non-zero exit)"
  fi
  echo "PASS [2/3] --test-no-auth exited non-zero"

  local tmp
  tmp="$(mktemp -d)"
  trap 'kill_recorded_pid "$tmp/run/webd.pid" "verify-webd" >/dev/null 2>&1 || true; rm -rf "$tmp"' RETURN
  mkdir -p "$tmp/home" "$tmp/cfg" "$tmp/data" "$tmp/state" "$tmp/rt" "$tmp/run" "$tmp/logs" "$tmp/bin"
  printf 'owned\n' >"$tmp/$MARKER"
  printf '#!/usr/bin/env bash\nexit 0\n' >"$tmp/bin/systemctl"
  chmod 0755 "$tmp/bin/systemctl"

  setsid timeout 30 env -i \
    PATH="$tmp/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    LANG="${LANG:-C.UTF-8}" \
    TZ="${TZ:-UTC}" \
    HOME="$tmp/home" \
    XDG_CONFIG_HOME="$tmp/cfg" \
    XDG_DATA_HOME="$tmp/data" \
    XDG_STATE_HOME="$tmp/state" \
    XDG_RUNTIME_DIR="$tmp/rt" \
    CODINGHUB_AUTH_FILE="$tmp/cfg/auth.json" \
    CODINGHUB_DEVICES_FILE="$tmp/cfg/devices.json" \
    CODINGHUB_PROJECTS_FILE="$tmp/cfg/projects.json" \
    HERDR_CORE_SOCKET="$tmp/rt/herdr.sock" \
    HC_SOCKET="$tmp/rt/hc.sock" \
    CODINGHUB_CORE_SOCK="$tmp/rt/core.sock" \
    CODINGHUB_AUTH="0" \
    MULTI_CLI_AUTH="0" \
    INITIALIZER_HOST="127.0.0.1" \
    INITIALIZER_PORT="$port" \
    CODINGHUB_WEBD_EMBED="off" \
    OVIS_URL="http://127.0.0.1:1" \
    "$bin" </dev/null >>"$tmp/logs/webd.log" 2>&1 &
  record_pid "$tmp/run/webd.pid" "$!"

  local ready=0
  for _ in $(seq 1 30); do
    if timeout 2 curl -sf "http://127.0.0.1:$port/_portal/health" >/dev/null 2>&1; then
      ready=1; break
    fi
    sleep 0.2
  done
  [[ "$ready" -eq 1 ]] || die "prod binary failed health check on :$port"

  local auth_status
  auth_status="$(timeout 5 curl -s "http://127.0.0.1:$port/_portal/api/auth/status")"
  echo "$auth_status" | grep -q '"testMode"' && die "auth/status leaked testMode: $auth_status"
  echo "$auth_status" | grep -q '"authenticated":false' || die "expected authenticated:false with CODINGHUB_AUTH=0: $auth_status"

  for p in /_portal/api/runtime-status /_portal/api/workspaces /_init/api/plugins /_panel/api/v1/agents /api/session; do
    local code
    code="$(timeout 5 curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port$p")"
    [[ "$code" == "401" ]] || die "expected 401 for $p with CODINGHUB_AUTH=0, got $code"
  done
  echo "PASS [3/3] CODINGHUB_AUTH=0 enforced 401 on protected routes and no testMode"
}
sub="${1:-}"
shift || true
case "$sub" in
  start) cmd_start "$@" ;;
  status) cmd_status "$@" ;;
  stop) cmd_stop "$@" ;;
  run) cmd_run "$@" ;;
  verify-prod-bin) cmd_verify_prod_bin "$@" ;;
  *) die "usage: $0 {start|status|stop|run|verify-prod-bin} ..." ;;
esac
