#!/usr/bin/env bash
set -euo pipefail

# Ensure sbin directories are searchable even under non-login shells.
for _d in /usr/local/sbin /usr/sbin /sbin; do
  case ":$PATH:" in *":$_d:"*) ;; *) PATH="$PATH:$_d" ;; esac
done
export PATH

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PREFIX="${CODINGHUB_PREFIX:-${MULTI_CLI_PREFIX:-$HOME/.local}}"
BIN_DIR="$PREFIX/bin"
SHARE_DIR="$PREFIX/share/codinghub"
SYSTEMD_USER_DIR="$HOME/.config/systemd/user"
SKIP_SYSTEMD="${CODINGHUB_SKIP_SYSTEMD:-${MULTI_CLI_SKIP_SYSTEMD:-0}}"

# Stage 184 (C1351 Item 5): codinghub-core.service has a single source of
# truth — the deploy/codinghub-core.service template (owned by Track A1).
# This renderer substitutes the core binary path / home placeholders, pins
# Restart=always + RestartSec=1 + StartLimitIntervalSec=0, strips any
# PartOf=codinghub.service binding, and appends herdr-core.service to
# After=/Wants=/WantedBy= only when the caller says that unit exists on
# this host. It is also reachable standalone for tests:
#   bash install.sh --render-codinghub-core-service OUT [--with-herdr-core]
# with CODINGHUB_CORE_SERVICE_TEMPLATE / CODINGHUB_CORE_BIN env overrides.
render_codinghub_core_service() {
  local template_path="$1" out_path="$2" core_bin_path="$3" with_herdr="${4:-0}" home_dir="${5:-$HOME}"
  local service_path_value="${SERVICE_PATH:-$PATH}"
  local tmp_path="${out_path}.tmp.$$"
  sed -e "s|%h/.local/bin/codinghub-core|${core_bin_path}|g" \
      -e "s|__CODINGHUB_CORE_BIN__|${core_bin_path}|g" \
      -e "s|\${CODINGHUB_CORE_BIN}|${core_bin_path}|g" \
      -e "s|\$CODINGHUB_CORE_BIN|${core_bin_path}|g" \
      -e "s|\$BIN_DIR/codinghub-core|${core_bin_path}|g" \
      -e "s|\$HOME/.local/bin/codinghub-core|${core_bin_path}|g" \
      -e "s|~/\.local/bin/codinghub-core|${core_bin_path}|g" \
      -e "s|__SERVICE_PATH__|${service_path_value}|g" \
      -e "s|\$SERVICE_PATH|${service_path_value}|g" \
      -e "s|__HOME__|${home_dir}|g" \
      -e "s|%h|${home_dir}|g" \
      -e "s|\$HOME|${home_dir}|g" \
      "$template_path" > "$tmp_path"
  # The core daemon restarts independently: never bind it to codinghub.service.
  sed -i -E '/^[[:space:]]*PartOf=.*codinghub\.service/d' "$tmp_path"
  if grep -qE '^[[:space:]]*Restart=' "$tmp_path"; then
    sed -i -E 's|^[[:space:]]*Restart=.*|Restart=always|' "$tmp_path"
  elif grep -qE '^[[:space:]]*ExecStart=' "$tmp_path"; then
    sed -i -E '/^[[:space:]]*ExecStart=/a Restart=always' "$tmp_path"
  fi
  if grep -qE '^[[:space:]]*RestartSec=' "$tmp_path"; then
    sed -i -E 's|^[[:space:]]*RestartSec=.*|RestartSec=1|' "$tmp_path"
  elif grep -qE '^[[:space:]]*Restart=' "$tmp_path"; then
    sed -i -E '/^[[:space:]]*Restart=/a RestartSec=1' "$tmp_path"
  fi
  if grep -qE '^[[:space:]]*StartLimitIntervalSec=' "$tmp_path"; then
    sed -i -E 's|^[[:space:]]*StartLimitIntervalSec=.*|StartLimitIntervalSec=0|' "$tmp_path"
  elif grep -qE '^\[Unit\]' "$tmp_path"; then
    sed -i -E '/^\[Unit\]/a StartLimitIntervalSec=0' "$tmp_path"
  fi
  if [[ "$with_herdr" == "1" ]]; then
    if grep -qE '^[[:space:]]*After=' "$tmp_path"; then
      grep -E '^[[:space:]]*After=' "$tmp_path" | grep -q 'herdr-core\.service' \
        || sed -i -E 's|^[[:space:]]*After=.*|& herdr-core.service|' "$tmp_path"
    fi
    if grep -qE '^[[:space:]]*Wants=' "$tmp_path"; then
      grep -E '^[[:space:]]*Wants=' "$tmp_path" | grep -q 'herdr-core\.service' \
        || sed -i -E 's|^[[:space:]]*Wants=.*|& herdr-core.service|' "$tmp_path"
    elif grep -qE '^[[:space:]]*After=' "$tmp_path"; then
      sed -i -E '/^[[:space:]]*After=/a Wants=herdr-core.service' "$tmp_path"
    fi
    if grep -qE '^[[:space:]]*WantedBy=' "$tmp_path"; then
      grep -E '^[[:space:]]*WantedBy=' "$tmp_path" | grep -q 'herdr-core\.service' \
        || sed -i -E 's|^[[:space:]]*WantedBy=.*|& herdr-core.service|' "$tmp_path"
    elif grep -qE '^\[Install\]' "$tmp_path"; then
      sed -i -E '/^\[Install\]/a WantedBy=herdr-core.service' "$tmp_path"
    fi
  fi
  mv -f "$tmp_path" "$out_path"
}

if [[ "${1:-}" == "--render-codinghub-core-service" ]]; then
  _render_out="${2:-}"
  if [[ -z "$_render_out" ]]; then
    echo "error: --render-codinghub-core-service needs an output path" >&2
    exit 2
  fi
  _render_with_herdr=0
  if [[ "${3:-}" == "--with-herdr-core" || "${CODINGHUB_CORE_WITH_HERDR:-0}" == "1" ]]; then
    _render_with_herdr=1
  fi
  _render_template="${CODINGHUB_CORE_SERVICE_TEMPLATE:-$SCRIPT_DIR/deploy/codinghub-core.service}"
  _render_bin="${CODINGHUB_CORE_BIN:-$BIN_DIR/codinghub-core}"
  if [[ ! -f "$_render_template" ]]; then
    echo "error: codinghub-core.service template not found: $_render_template (set CODINGHUB_CORE_SERVICE_TEMPLATE=/path/to/codinghub-core.service)" >&2
    exit 1
  fi
  render_codinghub_core_service "$_render_template" "$_render_out" "$_render_bin" "$_render_with_herdr" "$HOME"
  exit 0
fi

YES_APT=0
NO_APT=0
NO_DEPS=0
NO_OVIS=0
AUTOSTART="auto"   # auto | systemd | none
IN_PLACE=0
START_NOW=0
SKIP_RUNTIME_CHECKS=0
BUILD_PANEL=0
SKIP_PANEL=0
PORT="${INITIALIZER_PORT:-${PORTAL_PORT:-7320}}"
PINNED_HC_VERSION="0.1.21"
PINNED_OVIS_VERSION="v0.5.16"
PINNED_OVIS_VER_NUM="0.5.16"
PINNED_OVIS_MANIFEST_SHA256="1be981c4b913ec239dd42bb1ffe1e65b417a7f8390efc1986a6e4442b0d8cc19"
PINNED_OVIS_SIG_SHA256="4bfadda19f068828ed8beddd5155dad625d96b4f3b134c7c7a663bc782ab587f"
PINNED_OVIS_SERVER_SHA256="b139a81474b72d472f0abbbcbb96002b4ecca849f5d9cedc86fbc683bedca74d"
PINNED_OVIS_DIST_SHA256="71bcb0213111e0cd0278085fadbffc0e5f62c20f305eb03530adcb805c7faccb"
PINNED_OVIS_PTY_SHA256="8b3e38a6ef522d6146d363a88fb5c2ea92a1f4c9ad9ce4dfe37813192583f7f5"
PINNED_OVIS_KEEPER_SHA256="9406abbbba9fe4e05a39162e5af4b94d2f1a8ea5f0e5d4fde91c852e9d64fcc6"

usage() {
  cat <<'EOF'
Usage: install.sh [OPTIONS]

User-level installer for CodingHub (deploys unified :7320 server, web/dist UI,
bundled codinghub-webd/codinghub-core/codinghub binaries with codinghub-ovisd
compatibility symlink, scripts/, and skills under
~/.local/share/codinghub & ~/.local/bin).

Options:
  --yes, -y              Automatically install missing Debian/Ubuntu apt packages
                         and missing runtime bases (herdr-core 0.1.21, Ovis v0.5.16)
                         without prompting (and offer linger setup)
  --no-apt               Never invoke sudo apt-get; report missing system packages and exit
  --no-deps              Never auto-install herdr-core (hc) or ovis-server; abort only
                         if required herdr-core is missing (missing Ovis only warns)
  --no-ovis              Skip installing optional Ovis mobile backend (sets plugin_ovis=0)
  --prefix=DIR           Install prefix (default: ~/.local)
  --port=PORT            Unified listen port (default: 7320)
  --autostart=MODE       Autostart mode: auto (default: systemd --user if live),
                         systemd, or none
  --in-place             Keep unit/wrappers pointing at current checkout directory
                         instead of copying into PREFIX/share/codinghub
  --build-panel          Build bundled web/dist (Bun) and Rust binaries
                         (codinghub-webd, codinghub-core, codinghub) from source
  --skip-panel           Legacy compatibility flag (no-op; agent-panel is embedded in codinghub-webd)
  --start                Start CodingHub unified service immediately and run self-checks
  --skip-runtime-checks  Skip live systemd/linger/hc/ovis checks (for isolated tests)
  --render-codinghub-core-service OUT [--with-herdr-core]
                         Render codinghub-core.service from its template
                         (CODINGHUB_CORE_SERVICE_TEMPLATE) to OUT and exit
  --help, -h             Show this help
EOF
}

for arg in "$@"; do
  case "$arg" in
    -y|--yes) YES_APT=1 ;;
    --no-apt) NO_APT=1 ;;
    --no-deps) NO_DEPS=1 ;;
    --no-ovis) NO_OVIS=1 ;;
    --prefix=*)
      PREFIX="${arg#*=}"
      BIN_DIR="$PREFIX/bin"
      SHARE_DIR="$PREFIX/share/codinghub"
      ;;
    --port=*) PORT="${arg#*=}" ;;
    --autostart=*) AUTOSTART="${arg#*=}" ;;
    --in-place) IN_PLACE=1 ;;
    --build-panel) BUILD_PANEL=1 ;;
    --skip-panel) SKIP_PANEL=1 ;;
    --start) START_NOW=1 ;;
    --skip-runtime-checks) SKIP_RUNTIME_CHECKS=1 ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $arg" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if ! [[ "$PORT" =~ ^[0-9]+$ ]] || [[ "$PORT" -lt 1 || "$PORT" -gt 65535 ]]; then
  echo "error: invalid --port=$PORT" >&2
  exit 2
fi

case "$AUTOSTART" in
  auto|systemd|none) ;;
  *)
    echo "error: invalid --autostart=$AUTOSTART (expected auto, systemd, or none)" >&2
    exit 2
    ;;
esac

if [[ ! -d "$SCRIPT_DIR/initializer/templates" || ! -f "$SCRIPT_DIR/scripts/engines.json" ]]; then
  echo "error: invalid CodingHub bundle/checkout at $SCRIPT_DIR" >&2
  exit 1
fi

# C756 硬拦截：从 Git 工作树运行且目标是本机真实账号（按 uid 查，不看 $HOME）已有安装时直接拒退，
# 防止测试误覆盖现网；正式发布包不含 .git，安装/升级不受影响。
_codinghub_real_home_by_uid() {
  local uid h=""
  uid="$(id -u 2>/dev/null || true)"
  [[ -n "$uid" ]] || return 1
  if command -v getent >/dev/null 2>&1; then
    h="$(getent passwd "$uid" 2>/dev/null | awk -F: 'NR==1{print $6}')"
  fi
  if [[ -z "$h" && -r /etc/passwd ]]; then
    h="$(awk -F: -v u="$uid" '$3 == u { print $6; exit }' /etc/passwd 2>/dev/null || true)"
  fi
  [[ -n "$h" ]] && printf '%s\n' "${h%/}"
}
_codinghub_norm_path() {
  local p="$1"
  if command -v realpath >/dev/null 2>&1; then
    realpath -m "$p" 2>/dev/null || printf '%s\n' "${p%/}"
  else
    printf '%s\n' "${p%/}"
  fi
}
if [[ "${CODINGHUB_ALLOW_LIVE:-0}" != "1" && -e "$SCRIPT_DIR/.git" ]]; then
  _REAL_HOME="$(_codinghub_real_home_by_uid || true)"
  if [[ -n "$_REAL_HOME" ]]; then
    _NORM_REAL_HOME="$(_codinghub_norm_path "$_REAL_HOME")"
    _NORM_LIVE_SHARE="$_NORM_REAL_HOME/.local/share/codinghub"
    _NORM_SHARE="$(_codinghub_norm_path "$SHARE_DIR")"
    _NORM_BIN="$(_codinghub_norm_path "$BIN_DIR")"
    _NORM_SYSTEMD="$(_codinghub_norm_path "$SYSTEMD_USER_DIR")"
    _HIT_LIVE=0
    if [[ "$_NORM_SHARE" == "$_NORM_REAL_HOME"/* && -e "$_NORM_SHARE" ]]; then
      _HIT_LIVE=1
    elif [[ "$SKIP_SYSTEMD" != "1" && "$_NORM_SYSTEMD" == "$_NORM_REAL_HOME"/* ]] && [[ -e "$_NORM_LIVE_SHARE" || -e "$_NORM_SYSTEMD/codinghub.service" ]]; then
      _HIT_LIVE=1
    elif [[ "$IN_PLACE" -eq 1 && -e "$_NORM_LIVE_SHARE" && "$_NORM_BIN" == "$_NORM_REAL_HOME"/* ]]; then
      _HIT_LIVE=1
    fi
    if [[ "$_HIT_LIVE" -eq 1 ]]; then
      echo "error: [CODINGHUB_INSTALL_GUARD] refusing to run install.sh from a Git worktree ($SCRIPT_DIR) against an existing installation under real account home ($_NORM_REAL_HOME). Set CODINGHUB_ALLOW_LIVE=1 only if you explicitly intend to modify the live installation." >&2
      exit 1
    fi
  fi
fi

HOST_ARCH="${CODINGHUB_ARCH_OVERRIDE:-$(uname -m 2>/dev/null || echo "${HOSTTYPE:-unknown}")}"
case "$HOST_ARCH" in
  x86_64|amd64) ;;
  *)
    echo "error: unsupported CPU architecture '$HOST_ARCH' (CodingHub prebuilt binaries currently support Linux x86_64/amd64 only)." >&2
    exit 1
    ;;
esac

echo "== CodingHub user-level installer =="

declare -a MISSING_PKGS=()
add_missing_pkg() {
  local pkg="$1" existing=0 p
  for p in "${MISSING_PKGS[@]:-}"; do
    if [[ "$p" == "$pkg" ]]; then existing=1; break; fi
  done
  if [[ "$existing" -eq 0 ]]; then
    MISSING_PKGS+=("$pkg")
  fi
}

check_req() {
  local desc="$1" pkg="$2"
  shift 2
  if "$@"; then
    echo "  [OK] $desc"
  else
    echo "  [MISSING] $desc (apt package: $pkg)"
    add_missing_pkg "$pkg"
  fi
}

echo "[1/4] Checking runtime system dependencies..."
check_req "curl CLI (health checks)" curl command -v curl >/dev/null 2>&1
check_req "ss CLI (port diagnostics)" iproute2 command -v ss >/dev/null 2>&1
check_req "tar archiver" tar command -v tar >/dev/null 2>&1
if [[ "$SKIP_RUNTIME_CHECKS" -eq 0 && "$SKIP_SYSTEMD" != "1" && "$AUTOSTART" == "systemd" ]]; then
  check_req "systemd user tools (systemctl)" systemd command -v systemctl >/dev/null 2>&1
fi

if [[ "${#MISSING_PKGS[@]}" -gt 0 ]]; then
  echo
  echo "Missing system runtime packages: ${MISSING_PKGS[*]}"
  if [[ "$NO_APT" -eq 1 ]] || ! command -v apt-get >/dev/null 2>&1; then
    echo "Install missing packages cleanly with:" >&2
    echo "  sudo apt-get update && sudo apt-get install -y --no-install-recommends ${MISSING_PKGS[*]}" >&2
    exit 1
  fi
  DO_INSTALL=0
  if [[ "$YES_APT" -eq 1 ]]; then
    DO_INSTALL=1
  elif [[ -t 0 ]]; then
    read -r -p "Install missing packages via 'sudo apt-get install -y --no-install-recommends ${MISSING_PKGS[*]}'? [Y/n] " reply
    reply="${reply:-Y}"
    if [[ "$reply" =~ ^[Yy]$ ]]; then
      DO_INSTALL=1
    fi
  else
    echo "Non-interactive shell without --yes; run:" >&2
    echo "  sudo apt-get update && sudo apt-get install -y --no-install-recommends ${MISSING_PKGS[*]}" >&2
    echo "(or re-run with '--yes' to allow automatic apt installation)" >&2
    exit 1
  fi

  if [[ "$DO_INSTALL" -eq 1 ]]; then
    sudo apt-get update
    sudo apt-get install -y --no-install-recommends "${MISSING_PKGS[@]}"
    for req_cmd in curl ss tar; do
      if ! command -v "$req_cmd" >/dev/null 2>&1; then
        echo "error: required command '$req_cmd' is still missing after apt install." >&2
        exit 1
      fi
    done
  else
    echo "Aborted before installing missing dependencies." >&2
    exit 1
  fi
fi

echo "[2/4] Checking CodingHub runtime bases (herdr-core & ovis-server)..."
find_hc_bin() {
  if command -v hc >/dev/null 2>&1; then command -v hc; return 0; fi
  if command -v herdr-core >/dev/null 2>&1; then command -v herdr-core; return 0; fi
  if [[ -x "$BIN_DIR/hc" ]]; then echo "$BIN_DIR/hc"; return 0; fi
  if [[ -x "$BIN_DIR/herdr-core" ]]; then echo "$BIN_DIR/herdr-core"; return 0; fi
  if [[ -x "$HOME/.local/bin/hc" ]]; then echo "$HOME/.local/bin/hc"; return 0; fi
  if [[ -x "$HOME/.local/bin/herdr-core" ]]; then echo "$HOME/.local/bin/herdr-core"; return 0; fi
  return 1
}

find_ovis_bin() {
  if command -v ovis-server >/dev/null 2>&1; then command -v ovis-server; return 0; fi
  if [[ -x "$HOME/.local/share/ovis/bin/ovis-server" ]]; then echo "$HOME/.local/share/ovis/bin/ovis-server"; return 0; fi
  if [[ -x "$PREFIX/share/ovis/bin/ovis-server" ]]; then echo "$PREFIX/share/ovis/bin/ovis-server"; return 0; fi
  return 1
}

install_pinned_hc() {
  mkdir -p "$BIN_DIR"
  local tmp_hc
  tmp_hc="$(mktemp -d)"
  echo "  [INSTALL] Installing herdr-core (hc $PINNED_HC_VERSION) into $BIN_DIR..."
  if ! curl -fsSL https://releases.herdr.dev/core/install.sh -o "$tmp_hc/install.sh" \
     || ! HC_VERSION="$PINNED_HC_VERSION" HC_INSTALL_DIR="$BIN_DIR" sh "$tmp_hc/install.sh"; then
    rm -rf "$tmp_hc"
    echo "error: failed to install herdr-core $PINNED_HC_VERSION" >&2
    exit 1
  fi
  rm -rf "$tmp_hc"
  if [[ ! -x "$BIN_DIR/herdr-core" ]]; then
    echo "error: herdr-core install did not produce $BIN_DIR/herdr-core" >&2
    exit 1
  fi
  local got_ver
  got_ver="$("$BIN_DIR/herdr-core" --version 2>/dev/null || true)"
  if [[ "$got_ver" != "hc $PINNED_HC_VERSION" ]]; then
    rm -f "$BIN_DIR/herdr-core"
    echo "error: installed herdr-core version mismatch (expected 'hc $PINNED_HC_VERSION', got '${got_ver:-empty}')" >&2
    exit 1
  fi
  if [[ ! -e "$BIN_DIR/hc" ]]; then
    ln -sf herdr-core "$BIN_DIR/hc"
  fi
  echo "  [OK] Installed herdr-core ($got_ver)"
}

verify_sha256_file() {
  local file="$1" expected="$2" label="$3" got
  got="$(sha256sum "$file" | awk '{print $1}')"
  if [[ "$got" != "$expected" ]]; then
    echo "error: $label sha256 mismatch (expected $expected, got ${got:-empty})" >&2
    return 1
  fi
}

install_pinned_ovis() {
  local ovis_home="$HOME/.local/share/ovis"
  local rel_dir="$ovis_home/releases/$PINNED_OVIS_VER_NUM"
  local base_url="https://github.com/ovis-sh/ovis/releases/download/$PINNED_OVIS_VERSION"
  mkdir -p "$ovis_home/releases"
  local stage
  stage="$(mktemp -d "$ovis_home/releases/.stage-$PINNED_OVIS_VER_NUM.XXXXXX")"
  OVIS_STAGE_CLEANUP="$stage"
  trap '[[ -n "${OVIS_STAGE_CLEANUP:-}" ]] && rm -rf "$OVIS_STAGE_CLEANUP"' EXIT
  mkdir -p "$stage/bin" "$stage/dist"

  echo "  [INSTALL] Downloading Ovis $PINNED_OVIS_VERSION full release (linux-x64, official layout, sha256-verified)..."
  curl -fsSL "$base_url/ovis-server.json" -o "$stage/ovis-server.json"
  verify_sha256_file "$stage/ovis-server.json" "$PINNED_OVIS_MANIFEST_SHA256" "ovis-server.json" || exit 1

  curl -fsSL "$base_url/ovis-server.json.sig" -o "$stage/ovis-server.json.sig"
  verify_sha256_file "$stage/ovis-server.json.sig" "$PINNED_OVIS_SIG_SHA256" "ovis-server.json.sig" || exit 1

  curl -fsSL "$base_url/ovis-server-linux-x64" -o "$stage/ovis-server"
  verify_sha256_file "$stage/ovis-server" "$PINNED_OVIS_SERVER_SHA256" "ovis-server-linux-x64" || exit 1
  chmod 0755 "$stage/ovis-server"

  curl -fsSL "$base_url/ovis-pty-sidecar-linux-x64" -o "$stage/bin/ovis-pty-sidecar"
  verify_sha256_file "$stage/bin/ovis-pty-sidecar" "$PINNED_OVIS_PTY_SHA256" "ovis-pty-sidecar-linux-x64" || exit 1
  chmod 0755 "$stage/bin/ovis-pty-sidecar"
  printf '{"sha256":"%s","version":"%s"}\n' "$PINNED_OVIS_PTY_SHA256" "$PINNED_OVIS_VER_NUM" > "$stage/bin/ovis-pty-sidecar.json"

  curl -fsSL "$base_url/ovis-acp-keeper-linux-x64" -o "$stage/bin/ovis-acp-keeper"
  verify_sha256_file "$stage/bin/ovis-acp-keeper" "$PINNED_OVIS_KEEPER_SHA256" "ovis-acp-keeper-linux-x64" || exit 1
  chmod 0755 "$stage/bin/ovis-acp-keeper"
  printf '{"sha256":"%s","version":"%s"}\n' "$PINNED_OVIS_KEEPER_SHA256" "$PINNED_OVIS_VER_NUM" > "$stage/bin/ovis-acp-keeper.json"

  curl -fsSL "$base_url/ovis-dist.tar.gz" -o "$stage/ovis-dist.tar.gz"
  verify_sha256_file "$stage/ovis-dist.tar.gz" "$PINNED_OVIS_DIST_SHA256" "ovis-dist.tar.gz" || exit 1

  # Path traversal & symlink safety checks before extraction (matching official install.sh L1320-1328)
  local dist_names dist_list
  dist_names="$(tar -tzf "$stage/ovis-dist.tar.gz")" || { echo "error: could not read ovis-dist.tar.gz" >&2; exit 1; }
  if printf '%s\n' "$dist_names" | grep -Eq '^/|(^|/)\.\.(/|$)'; then
    echo "error: ovis-dist.tar.gz contains unsafe path traversal" >&2
    exit 1
  fi
  dist_list="$(tar -tzvf "$stage/ovis-dist.tar.gz")" || { echo "error: could not list ovis-dist.tar.gz" >&2; exit 1; }
  if printf '%s\n' "$dist_list" | grep -q '^[^-d]'; then
    echo "error: ovis-dist.tar.gz contains non-file/non-directory entry (symlink/special)" >&2
    exit 1
  fi
  tar -xzf "$stage/ovis-dist.tar.gz" -C "$stage/dist" --no-same-owner
  if [[ -n "$(find "$stage/dist" ! -type f ! -type d)" ]]; then
    echo "error: ovis-dist.tar.gz unpacked unexpected non-regular entry" >&2
    exit 1
  fi
  if [[ ! -f "$stage/dist/index.html" ]]; then
    echo "error: ovis-dist.tar.gz missing dist/index.html" >&2
    exit 1
  fi
  rm -f "$stage/ovis-dist.tar.gz"

  # Atomic swap into official layout: releases/0.5.16 + bin -> releases/0.5.16 + runtime
  rm -rf "$rel_dir"
  mv "$stage" "$rel_dir"
  OVIS_STAGE_CLEANUP=""
  trap - EXIT
  ln -sfn "releases/$PINNED_OVIS_VER_NUM" "$ovis_home/bin.new"
  mv -f "$ovis_home/bin.new" "$ovis_home/bin"
  printf '%s\n' "herdr-core" > "$ovis_home/runtime"
  echo "  [OK] Installed Ovis $PINNED_OVIS_VERSION -> $rel_dir (linked at $ovis_home/bin)"
}

plugins_conf_path() {
  local pdir="${CODINGHUB_PLUGINS_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/codinghub/plugins}"
  printf '%s/plugins.conf\n' "$pdir"
}

read_plugin_ovis_conf() {
  local cf
  cf="$(plugins_conf_path)"
  [[ -f "$cf" ]] || return 0
  awk -F= '
    { sub(/#.*/, "", $0); gsub(/^[ \t]+|[ \t]+$/, "", $0) }
    $0 == "" { next }
    {
      k = $1; sub(/^[ \t]+|[ \t]+$/, "", k)
      v = $2; sub(/^[ \t]+|[ \t]+$/, "", v)
      if (k == "plugin_ovis") {
        lv = tolower(v)
        if (lv == "1" || lv == "true") val = "1"
        else if (lv == "0" || lv == "false") val = "0"
      }
    }
    END { if (val != "") print val }
  ' "$cf"
}

set_plugin_ovis_conf() {
  local val="$1" cf pdir tmp
  cf="$(plugins_conf_path)"
  pdir="$(dirname "$cf")"
  mkdir -p -m 0700 "$pdir"
  tmp="${cf}.tmp.$$"
  if [[ -f "$cf" ]]; then
    awk -v val="$val" '
      BEGIN { done = 0 }
      /^[[:space:]]*plugin_ovis[[:space:]]*=/ {
        if (!done) { print "plugin_ovis=" val; done = 1 }
        next
      }
      { print }
      END { if (!done) print "plugin_ovis=" val }
    ' "$cf" > "$tmp"
  else
    printf 'plugin_ovis=%s\n' "$val" > "$tmp"
  fi
  chmod 0600 "$tmp" 2>/dev/null || true
  mv -f "$tmp" "$cf"
}

HC_BIN_FOUND="$(find_hc_bin || true)"
OVIS_BIN_FOUND="$(find_ovis_bin || true)"
CHOSE_INSTALL_OVIS=0
CHOSE_SKIP_OVIS=0
if [[ "$NO_OVIS" -eq 1 ]]; then
  CHOSE_SKIP_OVIS=1
fi
if [[ "$SKIP_RUNTIME_CHECKS" -eq 1 ]]; then
  if [[ -n "$HC_BIN_FOUND" ]]; then echo "  [OK] herdr-core ($HC_BIN_FOUND)"; else echo "  [INFO] hc check skipped (--skip-runtime-checks)"; fi
  if [[ -n "$OVIS_BIN_FOUND" ]]; then echo "  [OK] ovis-server ($OVIS_BIN_FOUND)"; else echo "  [INFO] ovis-server check skipped (--skip-runtime-checks)"; fi
else
  # 1) herdr-core (required, asked separately)
  if [[ -n "$HC_BIN_FOUND" ]]; then
    HC_FOUND_VER="$("$HC_BIN_FOUND" --version 2>/dev/null || echo "unknown")"
    if [[ "$HC_FOUND_VER" != *"$PINNED_HC_VERSION"* ]]; then
      echo "  [OK] herdr-core found ($HC_FOUND_VER; tested with $PINNED_HC_VERSION — keeping existing installation)"
    else
      echo "  [OK] herdr-core ($HC_FOUND_VER)"
    fi
  else
    echo "  [MISSING] herdr-core (hc $PINNED_HC_VERSION)"
    print_missing_hc_help() {
      echo >&2
      echo "Missing required CodingHub runtime base: hc" >&2
      echo "Install it manually with:" >&2
      echo "  curl -fsSL https://releases.herdr.dev/core/install.sh | HC_VERSION=$PINNED_HC_VERSION HC_INSTALL_DIR=\"$BIN_DIR\" sh" >&2
      echo "(or re-run install.sh with '--yes' to install automatically)" >&2
    }
    if [[ "$NO_DEPS" -eq 1 ]]; then
      print_missing_hc_help
      exit 1
    fi
    DO_INSTALL_HC=0
    if [[ "$YES_APT" -eq 1 ]]; then
      DO_INSTALL_HC=1
    elif [[ -t 0 ]]; then
      read -r -p "Install required herdr-core (hc $PINNED_HC_VERSION)? [Y/n] " hreply || hreply=""
      hreply="${hreply:-Y}"
      [[ "$hreply" =~ ^[Yy]$ ]] && DO_INSTALL_HC=1
    else
      print_missing_hc_help
      exit 1
    fi
    if [[ "$DO_INSTALL_HC" -ne 1 ]]; then
      print_missing_hc_help
      exit 1
    fi
    install_pinned_hc
    HC_BIN_FOUND="$(find_hc_bin || true)"
  fi

  # 2) ovis-server (optional mobile backend; default install, asked separately; untouched on upgrade)
  if [[ "$NO_OVIS" -eq 1 ]]; then
    echo "  [INFO] Skipping Ovis (--no-ovis); setting plugin_ovis=0 (web UI and watchdog work normally)"
    CHOSE_SKIP_OVIS=1
  elif [[ -n "$OVIS_BIN_FOUND" ]]; then
    echo "  [OK] ovis-server found ($OVIS_BIN_FOUND; tested with $PINNED_OVIS_VERSION — keeping existing installation)"
  elif [[ "$NO_DEPS" -eq 1 ]]; then
    echo "  [WARN] ovis-server ($PINNED_OVIS_VERSION) not installed (--no-deps); continuing without Ovis (enable later in Settings -> Plugins or re-run install.sh)"
  else
    echo "  [MISSING] ovis-server ($PINNED_OVIS_VERSION, optional mobile backend)"
    DO_INSTALL_OVIS=0
    if [[ "$YES_APT" -eq 1 ]]; then
      DO_INSTALL_OVIS=1
    elif [[ -t 0 ]]; then
      read -r -p "Install optional Ovis mobile backend (Ovis $PINNED_OVIS_VERSION)? [Y/n] " oreply || oreply=""
      oreply="${oreply:-Y}"
      [[ "$oreply" =~ ^[Yy]$ ]] && DO_INSTALL_OVIS=1
    else
      echo "  [INFO] Non-interactive shell without --yes; skipping optional Ovis (re-run with '--yes' to install)"
      CHOSE_SKIP_OVIS=1
    fi
    if [[ "$DO_INSTALL_OVIS" -eq 1 ]]; then
      install_pinned_ovis
      OVIS_BIN_FOUND="$(find_ovis_bin || true)"
      CHOSE_INSTALL_OVIS=1
    else
      CHOSE_SKIP_OVIS=1
    fi
  fi
fi

if [[ "$CHOSE_INSTALL_OVIS" -eq 1 ]]; then
  set_plugin_ovis_conf 1
elif [[ "$CHOSE_SKIP_OVIS" -eq 1 ]]; then
  set_plugin_ovis_conf 0
fi

if [[ -x "$SCRIPT_DIR/bin/codinghub-webd" ]]; then
  echo "  [OK] bundled codinghub-webd binary found in package (will deploy to $SHARE_DIR/bin/codinghub-webd)"
elif [[ -x "$SCRIPT_DIR/crates/target/release/codinghub-webd" && "$BUILD_PANEL" -eq 0 ]]; then
  echo "  [OK] pre-built codinghub-webd binary found in monorepo checkout"
elif [[ -f "$SCRIPT_DIR/crates/codinghub-webd/Cargo.toml" ]]; then
  echo "  [OK] codinghub-webd source found in monorepo checkout"
elif command -v codinghub-webd >/dev/null 2>&1 || [[ -x "$HOME/.local/bin/codinghub-webd" ]]; then
  echo "  [OK] host codinghub-webd binary found (unified browser backend)"
fi

RESOLVED_AUTOSTART="$AUTOSTART"
if [[ "$RESOLVED_AUTOSTART" == "auto" ]]; then
  if [[ "$SKIP_RUNTIME_CHECKS" -eq 0 && "$SKIP_SYSTEMD" != "1" ]] \
     && command -v systemctl >/dev/null 2>&1 && systemctl --user status >/dev/null 2>&1; then
    RESOLVED_AUTOSTART="systemd"
  else
    RESOLVED_AUTOSTART="none"
  fi
fi

# I-343 ②：经 `su -` 等无用户会话总线方式安装时，systemctl --user status 会失败并降级
# AUTOSTART=none；只要宿主机存在 loginctl 且未跳过运行时检查，仍给出明确的 linger 提示。
if [[ "$AUTOSTART" == "auto" && "$RESOLVED_AUTOSTART" == "none" \
      && "$SKIP_RUNTIME_CHECKS" -eq 0 && "$SKIP_SYSTEMD" != "1" ]] \
   && command -v loginctl >/dev/null 2>&1; then
  USER_NAME="${USER:-$(id -un)}"
  echo "  [WARN] systemd user session bus unavailable (e.g. installed via 'su -'); autostart skipped. Enable lingering so user services can start without an active login session: sudo loginctl enable-linger $USER_NAME"
fi

if [[ "$RESOLVED_AUTOSTART" == "systemd" && "$SKIP_RUNTIME_CHECKS" -eq 0 && "$SKIP_SYSTEMD" != "1" ]]; then
  if command -v loginctl >/dev/null 2>&1; then
    USER_NAME="${USER:-$(id -un)}"
    LINGER="$(loginctl show-user "$USER_NAME" --property=Linger 2>/dev/null || true)"
    if echo "$LINGER" | grep -q 'Linger=yes'; then
      echo "  [OK] systemd user linger enabled ($USER_NAME)"
    else
      ENABLE_LINGER=0
      if [[ "$YES_APT" -eq 1 ]]; then
        ENABLE_LINGER=1
      elif [[ -t 0 ]]; then
        read -r -p "Enable systemd user linger for '$USER_NAME' via 'sudo loginctl enable-linger $USER_NAME'? [Y/n] " lreply
        lreply="${lreply:-Y}"
        [[ "$lreply" =~ ^[Yy]$ ]] && ENABLE_LINGER=1
      fi
      if [[ "$ENABLE_LINGER" -eq 1 ]] && command -v sudo >/dev/null 2>&1; then
        sudo loginctl enable-linger "$USER_NAME" || echo "  [WARN] could not enable linger automatically; run: sudo loginctl enable-linger $USER_NAME"
      else
        echo "  [WARN] loginctl Linger is disabled; background watchdog/service may stop after logout (run: sudo loginctl enable-linger $USER_NAME)."
      fi
    fi
  fi
fi

INOTIFY_LIMIT_FILE="${CODINGHUB_INOTIFY_LIMIT_FILE:-/proc/sys/fs/inotify/max_user_instances}"
if [[ -r "$INOTIFY_LIMIT_FILE" ]]; then
  inotify_raw="$(tr -d '[:space:]' < "$INOTIFY_LIMIT_FILE" 2>/dev/null || true)"
  if [[ "$inotify_raw" =~ ^[0-9]+$ && "$inotify_raw" -gt 0 ]]; then
    inotify_max="$inotify_raw"
    if [[ "$inotify_max" -le 128 ]]; then
      echo "  [WARN] fs.inotify.max_user_instances=${inotify_max} (<= 128): multi-agent setups (leader + supervisor + verifier + subcli) may hit EMFILE; recommend: sudo sysctl -w fs.inotify.max_user_instances=512"
    else
      echo "  [OK] fs.inotify.max_user_instances=${inotify_max}"
    fi
  fi
fi

echo "[3/4] Preparing & verifying deployment payload..."
# Pre-flight validation & source builds BEFORE any deletion/writes so a failed
# upgrade never leaves the existing deployment broken.
if [[ "$IN_PLACE" -eq 0 ]]; then
  # 088 S17（D1.1）：agent 定义 `config/agents/*.toml`（`_sample.toml` + 9 家）是面板能力表与
  # engines.json 的真身，随包交付；缺任一即中止，绝不装出「面板读不到能力表」的半套环境。
  if [[ ! -d "$SCRIPT_DIR/config/agents" ]]; then
    echo "error: missing $SCRIPT_DIR/config/agents (agent definition TOMLs are required)" >&2
    exit 1
  fi
  config_toml_count=0
  for config_toml in "$SCRIPT_DIR/config/agents/"*.toml; do
    [[ -f "$config_toml" ]] && config_toml_count=$((config_toml_count + 1))
  done
  if [[ ! -f "$SCRIPT_DIR/config/agents/_sample.toml" || "$config_toml_count" -ne 10 ]]; then
    echo "error: expected 10 agent TOMLs (_sample + 9) in $SCRIPT_DIR/config/agents, found $config_toml_count" >&2
    exit 1
  fi
  if [[ "$BUILD_PANEL" -eq 1 && -f "$SCRIPT_DIR/web/package.json" ]]; then
    BUN_BIN="$(command -v bun 2>/dev/null || true)"
    [[ -x "$HOME/.bun/bin/bun" ]] && BUN_BIN="$HOME/.bun/bin/bun"
    if [[ -z "$BUN_BIN" ]]; then
      echo "error: --build-panel requires 'bun' to build $SCRIPT_DIR/web" >&2
      exit 1
    fi
    echo "  [BUILD] Building unified web frontend ($BUN_BIN x --bun vite build)..."
    (
      cd "$SCRIPT_DIR/web"
      if [[ ! -d node_modules ]]; then
        "$BUN_BIN" install --frozen-lockfile
      fi
      "$BUN_BIN" x --bun vite build
    )
  fi
  if [[ ! -f "$SCRIPT_DIR/web/dist/index.html" && "$SKIP_RUNTIME_CHECKS" -eq 0 ]]; then
    echo "error: missing $SCRIPT_DIR/web/dist/index.html (unified web UI is required; pass --build-panel from source checkout)" >&2
    exit 1
  fi
fi

WEBD_BIN_SRC=""
if [[ "$BUILD_PANEL" -eq 1 && -f "$SCRIPT_DIR/crates/codinghub-webd/Cargo.toml" ]] && command -v cargo >/dev/null 2>&1; then
  echo "  [BUILD] Compiling codinghub-webd release binary..."
  (
    cd "$SCRIPT_DIR"
    cargo build --release --manifest-path crates/Cargo.toml -p codinghub-webd --locked
  )
  WEBD_BIN_SRC="$SCRIPT_DIR/crates/target/release/codinghub-webd"
elif [[ -x "$SCRIPT_DIR/bin/codinghub-webd" ]]; then
  WEBD_BIN_SRC="$SCRIPT_DIR/bin/codinghub-webd"
elif [[ -x "$SCRIPT_DIR/crates/target/release/codinghub-webd" ]]; then
  WEBD_BIN_SRC="$SCRIPT_DIR/crates/target/release/codinghub-webd"
elif [[ -f "$SCRIPT_DIR/crates/codinghub-webd/Cargo.toml" && "$SKIP_RUNTIME_CHECKS" -eq 0 ]] \
     && command -v cargo >/dev/null 2>&1; then
  echo "  [BUILD] No pre-built codinghub-webd found; compiling from monorepo source..."
  (
    cd "$SCRIPT_DIR"
    cargo build --release --manifest-path crates/Cargo.toml -p codinghub-webd --locked
  )
  WEBD_BIN_SRC="$SCRIPT_DIR/crates/target/release/codinghub-webd"
fi

CORE_BIN_SRC=""
if [[ "$BUILD_PANEL" -eq 1 && -f "$SCRIPT_DIR/crates/codinghub-core/Cargo.toml" ]] && command -v cargo >/dev/null 2>&1; then
  echo "  [BUILD] Compiling codinghub-core release binary..."
  (
    cd "$SCRIPT_DIR"
    cargo build --release --manifest-path crates/Cargo.toml -p codinghub-core --locked
  )
  CORE_BIN_SRC="$SCRIPT_DIR/crates/target/release/codinghub-core"
elif [[ -x "$SCRIPT_DIR/bin/codinghub-core" ]]; then
  CORE_BIN_SRC="$SCRIPT_DIR/bin/codinghub-core"
elif [[ -x "$SCRIPT_DIR/crates/target/release/codinghub-core" ]]; then
  CORE_BIN_SRC="$SCRIPT_DIR/crates/target/release/codinghub-core"
elif [[ -f "$SCRIPT_DIR/crates/codinghub-core/Cargo.toml" && "$SKIP_RUNTIME_CHECKS" -eq 0 ]] \
     && command -v cargo >/dev/null 2>&1; then
  echo "  [BUILD] No pre-built codinghub-core found; compiling from monorepo source..."
  (
    cd "$SCRIPT_DIR"
    cargo build --release --manifest-path crates/Cargo.toml -p codinghub-core --locked
  )
  CORE_BIN_SRC="$SCRIPT_DIR/crates/target/release/codinghub-core"
fi
if [[ -z "$CORE_BIN_SRC" && "$SKIP_RUNTIME_CHECKS" -eq 0 ]]; then
  echo "error: missing codinghub-core binary (no prebuilt bin/codinghub-core and source build unavailable)" >&2
  exit 1
fi
CORE_BIN_PATH="$BIN_DIR/codinghub-core"

CLI_BIN_SRC=""
if [[ "$BUILD_PANEL" -eq 1 && -f "$SCRIPT_DIR/crates/codinghub-cli/Cargo.toml" ]] && command -v cargo >/dev/null 2>&1; then
  echo "  [BUILD] Compiling codinghub CLI release binary..."
  (
    cd "$SCRIPT_DIR"
    cargo build --release --manifest-path crates/Cargo.toml -p codinghub-cli --locked
  )
  CLI_BIN_SRC="$SCRIPT_DIR/crates/target/release/codinghub"
elif [[ -x "$SCRIPT_DIR/bin/codinghub" ]]; then
  CLI_BIN_SRC="$SCRIPT_DIR/bin/codinghub"
elif [[ -x "$SCRIPT_DIR/crates/target/release/codinghub" ]]; then
  CLI_BIN_SRC="$SCRIPT_DIR/crates/target/release/codinghub"
elif [[ -f "$SCRIPT_DIR/crates/codinghub-cli/Cargo.toml" && "$SKIP_RUNTIME_CHECKS" -eq 0 ]] \
     && command -v cargo >/dev/null 2>&1; then
  echo "  [BUILD] No pre-built codinghub CLI found; compiling from monorepo source..."
  (
    cd "$SCRIPT_DIR"
    cargo build --release --manifest-path crates/Cargo.toml -p codinghub-cli --locked
  )
  CLI_BIN_SRC="$SCRIPT_DIR/crates/target/release/codinghub"
fi
if [[ -z "$CLI_BIN_SRC" && "$SKIP_RUNTIME_CHECKS" -eq 0 ]]; then
  echo "error: missing codinghub CLI binary (no prebuilt bin/codinghub and source build unavailable)" >&2
  exit 1
fi
CLI_BIN_PATH=""

mkdir -p "$BIN_DIR"
if [[ "$IN_PLACE" -eq 1 ]]; then
  DEPLOY_ROOT="$SCRIPT_DIR"
  mkdir -p "$DEPLOY_ROOT/initializer/logs"
else
  DEPLOY_ROOT="$SHARE_DIR"
  rm -rf "$DEPLOY_ROOT/initializer" "$DEPLOY_ROOT/scripts" "$DEPLOY_ROOT/.agents" "$DEPLOY_ROOT/config" "$DEPLOY_ROOT/core" "$DEPLOY_ROOT/cli" "$DEPLOY_ROOT/web"
  mkdir -p "$DEPLOY_ROOT/initializer/logs" "$DEPLOY_ROOT/.agents"
  cp -a "$SCRIPT_DIR/initializer/." "$DEPLOY_ROOT/initializer/"
  rm -rf "$DEPLOY_ROOT/initializer/logs" "$DEPLOY_ROOT/initializer/node_modules"
  mkdir -p "$DEPLOY_ROOT/initializer/logs"
  find "$DEPLOY_ROOT/initializer" -name '*.bak*' -delete
  cp -a "$SCRIPT_DIR/scripts" "$DEPLOY_ROOT/scripts"
  cp -a "$SCRIPT_DIR/config" "$DEPLOY_ROOT/config"
  echo "  [OK] Deployed agent definitions -> $DEPLOY_ROOT/config/agents ($config_toml_count TOMLs)"
  cp -a "$SCRIPT_DIR/.agents/." "$DEPLOY_ROOT/.agents/"
  if [[ -f "$SCRIPT_DIR/web/dist/index.html" ]]; then
    mkdir -p "$DEPLOY_ROOT/web"
    cp -a "$SCRIPT_DIR/web/dist" "$DEPLOY_ROOT/web/dist"
    echo "  [OK] Deployed unified web UI -> $DEPLOY_ROOT/web/dist"
  fi
  for lic_file in LICENSE NOTICE BUILD_INFO.json CHANGELOG.md; do
    if [[ -f "$SCRIPT_DIR/$lic_file" ]]; then
      install -m 0644 "$SCRIPT_DIR/$lic_file" "$DEPLOY_ROOT/$lic_file"
    fi
  done
  for web_lic in LICENSE THIRD_PARTY_NOTICES.md; do
    if [[ -f "$SCRIPT_DIR/web/$web_lic" ]]; then
      mkdir -p "$DEPLOY_ROOT/web"
      install -m 0644 "$SCRIPT_DIR/web/$web_lic" "$DEPLOY_ROOT/web/$web_lic"
    fi
  done
  if [[ -f "$SCRIPT_DIR/AGENTS.md" ]]; then
    install -m 0644 "$SCRIPT_DIR/AGENTS.md" "$DEPLOY_ROOT/initializer/templates/AGENTS.md.toolbox"
  elif [[ -f "$SCRIPT_DIR/../AGENTS.md" && -d "$SCRIPT_DIR/../ledger" ]]; then
    install -m 0644 "$SCRIPT_DIR/../AGENTS.md" "$DEPLOY_ROOT/initializer/templates/AGENTS.md.toolbox"
  fi
  install -m 0755 "$SCRIPT_DIR/install.sh" "$DEPLOY_ROOT/install.sh"
  if [[ -f "$SCRIPT_DIR/uninstall.sh" ]]; then
    install -m 0755 "$SCRIPT_DIR/uninstall.sh" "$DEPLOY_ROOT/uninstall.sh"
  fi
  cat > "$DEPLOY_ROOT/initializer/.install-env" <<EOF
CODINGHUB_BIN_DIR="\${CODINGHUB_BIN_DIR:-$BIN_DIR}"
EOF
  chmod 0644 "$DEPLOY_ROOT/initializer/.install-env"
fi

# Antigravity CLI shim (stage 033 / D-015 "no-copy default switch"): thin
# wrapper at $DEPLOY_ROOT/shims/agy; PATH is pointed at it below and in the
# service unit, so `agy` runs without copying the real CLI.
mkdir -p "$DEPLOY_ROOT/shims"
install -m 0755 "$DEPLOY_ROOT/scripts/agy-shim.sh" "$DEPLOY_ROOT/shims/agy.new"
mv -f "$DEPLOY_ROOT/shims/agy.new" "$DEPLOY_ROOT/shims/agy"

# Generic thin shim for Claude / Codex / Kimi / Grok (stage 060 / D-017
# "zero-copy account dirs"): one script dispatched by basename; install.sh
# symlinks claude/codex/kimi/grok to it so each CLI resolves to the shim
# without copying the real binary (uninstall.sh already removes $SHARE_DIR).
install -m 0755 "$DEPLOY_ROOT/scripts/agent-shim.sh" "$DEPLOY_ROOT/shims/agent-shim.sh.new"
mv -f "$DEPLOY_ROOT/shims/agent-shim.sh.new" "$DEPLOY_ROOT/shims/agent-shim.sh"
for shim_agent in claude codex kimi grok; do
  ln -sfn agent-shim.sh "$DEPLOY_ROOT/shims/${shim_agent}.new"
  mv -f "$DEPLOY_ROOT/shims/${shim_agent}.new" "$DEPLOY_ROOT/shims/${shim_agent}"
done

# Idempotently maintain the agy-shim PATH block in user shell rc files so
# interactive shells resolve `agy`/`claude`/`codex`/`kimi`/`grok` to
# $DEPLOY_ROOT/shims/<cli> (removed by uninstall.sh). I-216: the block must
# keep the shims dir FIRST on PATH -- rc files routinely prepend other dirs
# (~/.local/bin, ~/.opencode/bin, ...) AFTER this block, so merely checking
# "already present" let the shims sink below the real binaries and silently
# bypassed the zero-copy default. Skip only when it is already first; when it
# exists lower down, drop the stale copy and prepend the live one.
AGY_SHIM_RC_START='# >>> codinghub agy shim >>>'
AGY_SHIM_RC_END='# <<< codinghub agy shim <<<'
ensure_agy_shim_rc_block() {
  local rc_file="$1" rc_target tmp_rc
  rc_target="$(readlink -f "$rc_file" 2>/dev/null || echo "$rc_file")"
  tmp_rc="$(mktemp "${rc_target}.agyshim.XXXXXX")"
  {
    awk -v start="$AGY_SHIM_RC_START" -v end="$AGY_SHIM_RC_END" '
      $0 == start { skip = 1; next }
      $0 == end { skip = 0; next }
      skip { next }
      { print }
    ' "$rc_target"
    cat <<EOF

$AGY_SHIM_RC_START
_codinghub_shims="$DEPLOY_ROOT/shims"
case ":\$PATH:" in
  ":\$_codinghub_shims:"*) ;;
  *":\$_codinghub_shims:"*)
    _codinghub_old_ifs="\$IFS"
    IFS=':'
    _codinghub_path=""
    for _codinghub_dir in \$PATH; do
      [ -n "\$_codinghub_dir" ] || continue
      if [ "\$_codinghub_dir" = "\$_codinghub_shims" ]; then
        continue
      fi
      if [ -n "\$_codinghub_path" ]; then
        _codinghub_path="\$_codinghub_path:\$_codinghub_dir"
      else
        _codinghub_path="\$_codinghub_dir"
      fi
    done
    IFS="\$_codinghub_old_ifs"
    export PATH="\$_codinghub_shims:\$_codinghub_path"
    unset _codinghub_path _codinghub_old_ifs
    ;;
  *) export PATH="$DEPLOY_ROOT/shims:\$PATH" ;;
esac
unset _codinghub_shims
$AGY_SHIM_RC_END
EOF
  } > "$tmp_rc"
  # Write back to the resolved real target in place to preserve symlinks, mode, and ownership.
  cat "$tmp_rc" > "$rc_target"
  rm -f "$tmp_rc"
}
if [[ -f "$HOME/.bashrc" ]]; then
  ensure_agy_shim_rc_block "$HOME/.bashrc"
fi
if [[ -f "$HOME/.profile" ]]; then
  ensure_agy_shim_rc_block "$HOME/.profile"
fi

# Stage 191: agent-panel and codinghub-ovisd are embedded in codinghub-webd.
# Clean up legacy standalone agent-panel payload/managed symlink on upgrade,
# deploy codinghub-webd, and point bin/codinghub-ovisd -> codinghub-webd.
if [[ "$IN_PLACE" -eq 0 ]]; then
  rm -f "$DEPLOY_ROOT/bin/agent-panel"
fi
if [[ -L "$BIN_DIR/agent-panel" ]]; then
  _OLD_PANEL_TARGET="$(readlink "$BIN_DIR/agent-panel" 2>/dev/null || true)"
  _OLD_PANEL_ABS="$_OLD_PANEL_TARGET"
  [[ "$_OLD_PANEL_ABS" == /* ]] || _OLD_PANEL_ABS="$BIN_DIR/$_OLD_PANEL_ABS"
  _OLD_PANEL_NORM="$(_codinghub_norm_path "$_OLD_PANEL_ABS")"
  _SHARE_NORM="$(_codinghub_norm_path "$SHARE_DIR")"
  _DEPLOY_NORM="$(_codinghub_norm_path "$DEPLOY_ROOT")"
  if [[ "$_OLD_PANEL_NORM" == "$_SHARE_NORM"/* || "$_OLD_PANEL_NORM" == "$_DEPLOY_NORM"/* ]]; then
    rm -f "$BIN_DIR/agent-panel"
    echo "  [OK] Removed legacy managed agent-panel symlink: $BIN_DIR/agent-panel"
  fi
fi

if [[ -n "$WEBD_BIN_SRC" && -x "$WEBD_BIN_SRC" ]]; then
  if [[ "$IN_PLACE" -eq 1 ]]; then
    ln -sfn "$WEBD_BIN_SRC" "$BIN_DIR/codinghub-webd.new"
    mv -f "$BIN_DIR/codinghub-webd.new" "$BIN_DIR/codinghub-webd"
    echo "  [OK] Linked codinghub-webd -> $WEBD_BIN_SRC"
  else
    mkdir -p "$DEPLOY_ROOT/bin"
    install -m 0755 "$WEBD_BIN_SRC" "$DEPLOY_ROOT/bin/codinghub-webd.new"
    mv -f "$DEPLOY_ROOT/bin/codinghub-webd.new" "$DEPLOY_ROOT/bin/codinghub-webd"
    ln -sfn codinghub-webd "$DEPLOY_ROOT/bin/codinghub-ovisd.new"
    mv -f "$DEPLOY_ROOT/bin/codinghub-ovisd.new" "$DEPLOY_ROOT/bin/codinghub-ovisd"
    ln -sfn "$DEPLOY_ROOT/bin/codinghub-webd" "$BIN_DIR/codinghub-webd.new"
    mv -f "$BIN_DIR/codinghub-webd.new" "$BIN_DIR/codinghub-webd"
    echo "  [OK] Deployed codinghub-webd -> $DEPLOY_ROOT/bin/codinghub-webd (linked at $BIN_DIR/codinghub-webd)"
  fi
  ln -sfn codinghub-webd "$BIN_DIR/codinghub-ovisd.new"
  mv -f "$BIN_DIR/codinghub-ovisd.new" "$BIN_DIR/codinghub-ovisd"
  echo "  [OK] Linked codinghub-ovisd -> codinghub-webd (at $BIN_DIR/codinghub-ovisd)"
fi

if [[ -n "$CORE_BIN_SRC" && -x "$CORE_BIN_SRC" ]]; then
  if [[ "$IN_PLACE" -eq 1 ]]; then
    ln -sfn "$CORE_BIN_SRC" "$BIN_DIR/codinghub-core.new"
    mv -f "$BIN_DIR/codinghub-core.new" "$BIN_DIR/codinghub-core"
    CORE_BIN_PATH="$BIN_DIR/codinghub-core"
    echo "  [OK] Linked codinghub-core -> $CORE_BIN_SRC"
  else
    mkdir -p "$DEPLOY_ROOT/bin"
    install -m 0755 "$CORE_BIN_SRC" "$DEPLOY_ROOT/bin/codinghub-core.new"
    mv -f "$DEPLOY_ROOT/bin/codinghub-core.new" "$DEPLOY_ROOT/bin/codinghub-core"
    ln -sfn "$DEPLOY_ROOT/bin/codinghub-core" "$BIN_DIR/codinghub-core.new"
    mv -f "$BIN_DIR/codinghub-core.new" "$BIN_DIR/codinghub-core"
    CORE_BIN_PATH="$DEPLOY_ROOT/bin/codinghub-core"
    echo "  [OK] Deployed codinghub-core -> $DEPLOY_ROOT/bin/codinghub-core (linked at $BIN_DIR/codinghub-core)"
  fi
fi

if [[ -n "$CLI_BIN_SRC" && -x "$CLI_BIN_SRC" ]]; then
  if [[ "$IN_PLACE" -eq 1 ]]; then
    CLI_BIN_PATH="$CLI_BIN_SRC"
    ln -sfn "$CLI_BIN_SRC" "$BIN_DIR/codinghub.new"
    mv -f "$BIN_DIR/codinghub.new" "$BIN_DIR/codinghub"
    echo "  [OK] Linked codinghub CLI -> $CLI_BIN_SRC"
  else
    mkdir -p "$DEPLOY_ROOT/bin"
    install -m 0755 "$CLI_BIN_SRC" "$DEPLOY_ROOT/bin/codinghub.new"
    mv -f "$DEPLOY_ROOT/bin/codinghub.new" "$DEPLOY_ROOT/bin/codinghub"
    CLI_BIN_PATH="$DEPLOY_ROOT/bin/codinghub"
    ln -sfn "$DEPLOY_ROOT/bin/codinghub" "$BIN_DIR/codinghub.new"
    mv -f "$BIN_DIR/codinghub.new" "$BIN_DIR/codinghub"
    echo "  [OK] Deployed codinghub CLI -> $DEPLOY_ROOT/bin/codinghub (linked at $BIN_DIR/codinghub)"
  fi
fi

cat > "$BIN_DIR/codinghub-start" <<EOF
#!/usr/bin/env bash
set -euo pipefail
export INITIALIZER_PORT="\${INITIALIZER_PORT:-$PORT}"
export CODINGHUB_DEPLOY_ROOT="\${CODINGHUB_DEPLOY_ROOT:-$DEPLOY_ROOT}"
export CODINGHUB_BIN_DIR="\${CODINGHUB_BIN_DIR:-$BIN_DIR}"
exec "$DEPLOY_ROOT/scripts/codinghub-start.sh" "\$@"
EOF
chmod 0755 "$BIN_DIR/codinghub-start"
sync_ch_build_tools() {
  local src_scripts="$1" deploy_root="$2" bin_dir="$3" in_place="${4:-0}" ch_tool
  mkdir -p "$bin_dir"
  for ch_tool in ch-build ch-test; do
    if [[ -f "$src_scripts/$ch_tool" ]]; then
      if [[ "$in_place" -eq 1 ]]; then
        chmod 0755 "$src_scripts/$ch_tool"
      else
        mkdir -p "$deploy_root/scripts"
        install -m 0755 "$src_scripts/$ch_tool" "$deploy_root/scripts/$ch_tool"
      fi
      ln -sfn "$deploy_root/scripts/$ch_tool" "$bin_dir/$ch_tool.new"
      mv -f "$bin_dir/$ch_tool.new" "$bin_dir/$ch_tool"
    fi
  done
}
sync_ch_build_tools "$SCRIPT_DIR/scripts" "$DEPLOY_ROOT" "$BIN_DIR" "$IN_PLACE"

cat > "$BIN_DIR/codinghub-scaffold" <<EOF
#!/usr/bin/env bash
set -euo pipefail
CLI_EXEC="${CLI_BIN_PATH:-$DEPLOY_ROOT/bin/codinghub}"
[[ -x "\$CLI_EXEC" ]] || CLI_EXEC="$BIN_DIR/codinghub"
exec "\$CLI_EXEC" scaffold "\$@"
EOF
chmod 0755 "$BIN_DIR/codinghub-scaffold"

if [[ -n "$CLI_BIN_PATH" ]]; then
  cat > "$BIN_DIR/codinghub-auth.new" <<EOF
#!/usr/bin/env bash
# codinghub-managed
set -euo pipefail
exec "$CLI_BIN_PATH" auth "\$@"
EOF
  chmod 0755 "$BIN_DIR/codinghub-auth.new"
  mv -f "$BIN_DIR/codinghub-auth.new" "$BIN_DIR/codinghub-auth"
fi

if [[ -n "$CLI_BIN_PATH" ]]; then
  CHUB_ALIAS_OWNED=0
  if [[ ! -e "$BIN_DIR/chub" && ! -L "$BIN_DIR/chub" ]]; then
    CHUB_ALIAS_OWNED=1
  elif [[ -L "$BIN_DIR/chub" ]]; then
    CHUB_LINK_TARGET="$(readlink "$BIN_DIR/chub" 2>/dev/null || true)"
    if [[ "$CHUB_LINK_TARGET" == "codinghub" || "$CHUB_LINK_TARGET" == "$BIN_DIR/codinghub" || "$CHUB_LINK_TARGET" == */bin/codinghub ]]; then
      CHUB_ALIAS_OWNED=1
    fi
  elif [[ -f "$BIN_DIR/chub" ]] && grep -qE 'cli/chub\.mjs|bin/codinghub|# codinghub-managed' "$BIN_DIR/chub" 2>/dev/null; then
    CHUB_ALIAS_OWNED=1
  fi

  if [[ "$CHUB_ALIAS_OWNED" -eq 1 ]]; then
    ln -sfn codinghub "$BIN_DIR/chub"
  else
    echo "  [WARN] Existing non-CodingHub '$BIN_DIR/chub' detected; keeping it untouched and skipping short alias (use 'codinghub' directly)."
  fi
fi

if [[ -f "$DEPLOY_ROOT/uninstall.sh" ]]; then
  cat > "$BIN_DIR/codinghub-uninstall" <<EOF
#!/usr/bin/env bash
set -euo pipefail
export CODINGHUB_PREFIX="\${CODINGHUB_PREFIX:-$PREFIX}"
exec "$DEPLOY_ROOT/uninstall.sh" "\$@"
EOF
  chmod 0755 "$BIN_DIR/codinghub-uninstall"
fi

# Seed user workflow preference only when absent (never overwrite existing file or symlink).
_CH_CFG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/codinghub"
if [[ ! -e "$_CH_CFG_DIR/workflow.md" && ! -L "$_CH_CFG_DIR/workflow.md" && -f "$SCRIPT_DIR/config/defaults/workflow.md" ]]; then
  if mkdir -p -m 0700 "$_CH_CFG_DIR" 2>/dev/null && install -m 0600 "$SCRIPT_DIR/config/defaults/workflow.md" "$_CH_CFG_DIR/workflow.md" 2>/dev/null; then
    echo "  [OK] Seeded default workflow -> $_CH_CFG_DIR/workflow.md"
  else
    echo "  [WARN] Skipped seeding default workflow (directory not writable): $_CH_CFG_DIR" >&2
  fi
fi

# Seed editable system prompts only when absent (never overwrite existing file or symlink).
if [[ ! -e "$_CH_CFG_DIR/system-prompts.md" && ! -L "$_CH_CFG_DIR/system-prompts.md" && -f "$SCRIPT_DIR/config/defaults/system-prompts.md" ]]; then
  if mkdir -p -m 0700 "$_CH_CFG_DIR" 2>/dev/null && install -m 0600 "$SCRIPT_DIR/config/defaults/system-prompts.md" "$_CH_CFG_DIR/system-prompts.md" 2>/dev/null; then
    echo "  [OK] Seeded default system prompts -> $_CH_CFG_DIR/system-prompts.md"
  else
    echo "  [WARN] Skipped seeding default system prompts (directory not writable): $_CH_CFG_DIR" >&2
  fi
fi

echo "[4/4] Finalizing systemd autostart..."

# Stage 068: build the dynamic user-space PATH written into codinghub.service.
# Leading dirs are passed as arguments (deployed shims first, then
# ~/.local/bin), followed by well-known user-space CLI bin dirs that exist at
# install time, then every existing $HOME-relative dir from the invoking
# $PATH (nvm/fnm/volta/pnpm style node bins), then the standard system paths.
# Deduplicated, no empty entries, zero hardcoded personal paths.
build_service_path() {
  local out="" rest="$PATH" d
  local -a items=("$@")
  for d in "$HOME/.kimi-code/bin" "$HOME/.npm-global/bin" "$HOME/.cargo/bin" "$HOME/.volta/bin" "$HOME/.local/share/pnpm" "$HOME/.opencode/bin"; do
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
    # G-045: never leak isolated-account private shim/bin dirs into the global unit.
    if [[ -n "$d" && -d "$d" && "$d" == "$HOME/"* \
          && "$d" != *"/.agent-panel/antigravity-accounts/"* \
          && "$d" != *"/plugin_cli_shims/"* ]]; then
      items+=("$d")
    fi
  done
  for d in "${items[@]:-}" /usr/local/bin /usr/bin /bin; do
    if [[ -n "$d" \
          && "$d" != *"/.agent-panel/antigravity-accounts/"* \
          && "$d" != *"/plugin_cli_shims/"* \
          && ":$out:" != *":$d:"* ]]; then
      out="${out:+$out:}$d"
    fi
  done
  printf '%s\n' "$out"
}

SYSTEMD_DAEMON_RELOADED=0
if [[ "$RESOLVED_AUTOSTART" == "systemd" ]]; then
  mkdir -p "$SYSTEMD_USER_DIR" "$DEPLOY_ROOT/initializer/logs"
  if [[ "$SKIP_RUNTIME_CHECKS" -eq 0 && "$SKIP_SYSTEMD" != "1" ]]; then
    for legacy_unit in multi-cli-portal.service multi-cli-initializer.service codinghub-node.service; do
      if systemctl --user list-unit-files "$legacy_unit" --no-legend 2>/dev/null | grep -q "${legacy_unit%%.service}"; then
        systemctl --user disable --now "$legacy_unit" >/dev/null 2>&1 || true
      fi
    done
  fi
  rm -f "$SYSTEMD_USER_DIR/multi-cli-portal.service" "$SYSTEMD_USER_DIR/multi-cli-initializer.service" "$SYSTEMD_USER_DIR/codinghub-node.service"

  HC_BIN_DIR="${HC_BIN_FOUND:+$(dirname "$HC_BIN_FOUND")}"
  SERVICE_PATH="$(build_service_path "$DEPLOY_ROOT/shims" "$BIN_DIR" "$HOME/.local/bin" ${HC_BIN_DIR:+"$HC_BIN_DIR"})"
  # G-045: preserve user-customized Environment= lines across upgrades so a
  # re-run of install.sh never silently drops auth/device/root/plugin settings.
  EXISTING_CODINGHUB_UNIT="$SYSTEMD_USER_DIR/codinghub.service"
  OLD_UNIT_WANTED_OVIS=0
  if [[ -f "$EXISTING_CODINGHUB_UNIT" ]] && grep -qE '^[[:space:]]*Wants=.*\bovis\.service\b' "$EXISTING_CODINGHUB_UNIT" 2>/dev/null; then
    OLD_UNIT_WANTED_OVIS=1
  fi
  PRESERVED_ENV_LINES=()
  PORTAL_AUTH_SCOPE_ENV="Environment=CODINGHUB_PORTAL_AUTH_SCOPE=web"
  if [[ -f "$EXISTING_CODINGHUB_UNIT" ]]; then
    _PERSIST_ENV_RE="^[[:space:]]*Environment=[\"']?(CODINGHUB_AUTH_FILE|CODINGHUB_DEVICES_FILE|INITIALIZER_ALLOWED_ROOTS|CODINGHUB_PROJECTS_FILE|CODINGHUB_WORKSPACES_FILE|CODINGHUB_WEB_ONLY|CODINGHUB_OVISD_MANAGED|AGENT_PANEL_MANAGED)="
    _ENV_KEY_RE="^[[:space:]]*Environment=[\"']?([A-Za-z0-9_]+)="
    _PORTAL_SCOPE_RE="^[[:space:]]*Environment=[\"']?CODINGHUB_PORTAL_AUTH_SCOPE="
    _SEEN_ENV_KEYS=":"
    while IFS= read -r _prev_env_line; do
      [[ -n "$_prev_env_line" ]] || continue
      _prev_env_key=""
      if [[ "$_prev_env_line" =~ $_ENV_KEY_RE ]]; then
        _prev_env_key="${BASH_REMATCH[1]}"
      fi
      if [[ -n "$_prev_env_key" && "$_SEEN_ENV_KEYS" != *":$_prev_env_key:"* ]]; then
        _SEEN_ENV_KEYS="${_SEEN_ENV_KEYS}${_prev_env_key}:"
        PRESERVED_ENV_LINES+=("$_prev_env_line")
      fi
    done < <(grep -E "$_PERSIST_ENV_RE" "$EXISTING_CODINGHUB_UNIT" || true)
    _prev_portal_line="$(grep -E "$_PORTAL_SCOPE_RE" "$EXISTING_CODINGHUB_UNIT" | head -n 1 || true)"
    if [[ -n "$_prev_portal_line" ]]; then
      PORTAL_AUTH_SCOPE_ENV="$_prev_portal_line"
    fi
  fi
  # Stage 191: single web unit — codinghub.service runs codinghub-webd (:PORT)
  # directly without codinghub-node.service.
  _codinghub_env_lines() {
    printf 'Environment=HOME=%s\n' "$HOME"
    printf 'Environment=PATH=%s\n' "$SERVICE_PATH"
    printf 'Environment=INITIALIZER_PORT=%s\n' "$PORT"
    printf 'Environment=CODINGHUB_WEB_DIST_DIR=%s\n' "$DEPLOY_ROOT/web/dist"
    printf '%s\n' "$PORTAL_AUTH_SCOPE_ENV"
    local _l
    for _l in "${PRESERVED_ENV_LINES[@]:-}"; do
      [[ -n "$_l" ]] && printf '%s\n' "$_l"
    done
    return 0
  }
  CODINGHUB_UNIT_TMP="$SYSTEMD_USER_DIR/codinghub.service.new.$$"
  {
    cat <<EOF
[Unit]
Description=CodingHub web front door (:$PORT)
After=network-online.target codinghub-core.service
Wants=codinghub-core.service

[Service]
Type=simple
WorkingDirectory=$DEPLOY_ROOT/initializer
EOF
    _codinghub_env_lines
    cat <<EOF
Environment=INITIALIZER_HOST=0.0.0.0
Environment=INITIALIZER_PORT=$PORT
Environment=CODINGHUB_WEB_DIST_DIR=$DEPLOY_ROOT/web/dist
Environment=CODINGHUB_WEBD_STATIC=rust
ExecStart=$BIN_DIR/codinghub-webd
Restart=on-failure
RestartSec=3
TimeoutStopSec=5
StandardOutput=append:$DEPLOY_ROOT/initializer/logs/server.log
StandardError=append:$DEPLOY_ROOT/initializer/logs/server.log

[Install]
WantedBy=default.target
EOF
  } > "$CODINGHUB_UNIT_TMP"
  mv -f "$CODINGHUB_UNIT_TMP" "$SYSTEMD_USER_DIR/codinghub.service"
  EXISTING_OVIS_7317_OK=0
  if [[ "$SKIP_RUNTIME_CHECKS" -eq 0 ]]; then
    existing_ovis_health="$(curl -sf "http://127.0.0.1:7317/api/health" 2>/dev/null || true)"
    if echo "$existing_ovis_health" | grep -q '"ok":true'; then
      if ! echo "$existing_ovis_health" | grep -q '"runtime":"herdr-core"'; then
        echo "error: existing Ovis on http://127.0.0.1:7317 is not running on herdr-core runtime; switch it to herdr-core before installing CodingHub." >&2
        exit 1
      fi
      EXISTING_OVIS_7317_OK=1
      echo "  [OK] Existing Ovis on 127.0.0.1:7317 (herdr-core) detected; skipping ovis.service creation"
      ovis_non_loopback="$(ss -tln 2>/dev/null | awk '$4 ~ /:7317$/ && $4 != "127.0.0.1:7317" && $4 != "[::1]:7317" {print $4}' | head -n 1 || true)"
      if [[ -n "$ovis_non_loopback" ]]; then
        echo "  [NOTE] Existing Ovis on :7317 is listening on non-loopback address ($ovis_non_loopback); CodingHub keeps it untouched (consider binding Ovis to 127.0.0.1:7317 if you want local-only access)."
      fi
    fi
  fi
  if [[ "$EXISTING_OVIS_7317_OK" -eq 0 && -n "$OVIS_BIN_FOUND" && ! -f "$SYSTEMD_USER_DIR/ovis.service" ]]; then
    mkdir -p "$HOME/.config/ovis" "$HOME/.local/state/ovis"
    # C760 #1：仅在新装创建 ovis.service 时生成并启用 OVIS_TOKEN（已有安装的令牌和配置不动）
    OVIS_ENV_FILE="$HOME/.config/ovis/env"
    if [[ ! -f "$OVIS_ENV_FILE" ]] || ! grep -qE '^\s*OVIS_TOKEN=.+' "$OVIS_ENV_FILE" 2>/dev/null; then
      _new_ovis_token="$(openssl rand -hex 32 2>/dev/null || od -An -N32 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n' || true)"
      if [[ -n "$_new_ovis_token" ]]; then
        (umask 077; printf 'OVIS_TOKEN=%s\n' "$_new_ovis_token" >> "$OVIS_ENV_FILE")
        chmod 600 "$OVIS_ENV_FILE" 2>/dev/null || true
      fi
    fi
    cat > "$SYSTEMD_USER_DIR/ovis.service" <<EOF
[Unit]
Description=Ovis loopback backend for CodingHub (127.0.0.1:7317)
After=network-online.target

[Service]
Type=simple
Environment=HOME=$HOME
Environment=PATH=$SERVICE_PATH
Environment=HOST=127.0.0.1
Environment=PORT=7317
Environment=OVIS_RUNTIME=herdr-core
Environment=OVIS_NO_OPEN=1
Environment=HERDR_PLUGIN_CONFIG_DIR=$HOME/.config/ovis
Environment=HERDR_PLUGIN_STATE_DIR=$HOME/.local/state/ovis
EnvironmentFile=-$HOME/.config/ovis/env
ExecStart=$OVIS_BIN_FOUND serve
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
EOF
  fi
  # Stage 184 (C1351 Item 5): codinghub-core.service is rendered from the
  # single-source template deploy/codinghub-core.service (Track A1 owns
  # that file; CODINGHUB_CORE_SERVICE_TEMPLATE overrides its path). It
  # follows herdr-core.service only when that unit already exists on this
  # host, and is never bound to codinghub.service, so the core daemon can
  # restart independently. When the template has not landed yet, skip the
  # write with a clear note instead of embedding a second copy here.
  CORE_UNIT_TEMPLATE="${CODINGHUB_CORE_SERVICE_TEMPLATE:-$SCRIPT_DIR/deploy/codinghub-core.service}"
  CORE_UNIT_WITH_HERDR=0
  if [[ -f "$SYSTEMD_USER_DIR/herdr-core.service" ]]; then
    CORE_UNIT_WITH_HERDR=1
  fi
  CORE_UNIT_WRITTEN=0
  if [[ -f "$CORE_UNIT_TEMPLATE" ]]; then
    render_codinghub_core_service "$CORE_UNIT_TEMPLATE" "$SYSTEMD_USER_DIR/codinghub-core.service" "$CORE_BIN_PATH" "$CORE_UNIT_WITH_HERDR" "$HOME"
    CORE_UNIT_WRITTEN=1
  else
    echo "  [NOTE] codinghub-core.service template not found at $CORE_UNIT_TEMPLATE; skipping codinghub-core.service write (set CODINGHUB_CORE_SERVICE_TEMPLATE=/path/to/codinghub-core.service to provide one)."
  fi
  # S2 Erratum 4 (Blocker 3): backfill plugin_ovis=1 if Ovis was in use on this host
  # (legacy codinghub.service Wants=ovis.service, live :7317 herdr-core Ovis, or enabled/active ovis.service)
  # and plugins.conf has no explicit plugin_ovis= line (explicit plugin_ovis=0 is always respected).
  _OVIS_IN_USE=0
  if [[ "$OLD_UNIT_WANTED_OVIS" -eq 1 || "$EXISTING_OVIS_7317_OK" -eq 1 || -L "$SYSTEMD_USER_DIR/default.target.wants/ovis.service" ]]; then
    _OVIS_IN_USE=1
  fi
  if [[ "$SKIP_RUNTIME_CHECKS" -eq 0 && "$SKIP_SYSTEMD" != "1" ]]; then
    systemctl --user daemon-reload
    SYSTEMD_DAEMON_RELOADED=1
    _OVIS_WAS_ENABLED=0
    if [[ -L "$SYSTEMD_USER_DIR/default.target.wants/ovis.service" ]] \
       || [[ "$(systemctl --user is-enabled ovis.service 2>/dev/null || true)" == "enabled" ]]; then
      _OVIS_WAS_ENABLED=1
      _OVIS_IN_USE=1
    fi
    if systemctl --user is-active --quiet ovis.service 2>/dev/null; then
      _OVIS_IN_USE=1
    fi
    if [[ "$_OVIS_IN_USE" -eq 1 && -z "$(read_plugin_ovis_conf)" ]]; then
      set_plugin_ovis_conf 1
    fi
    if [[ "$_OVIS_WAS_ENABLED" -eq 1 ]]; then
      systemctl --user disable ovis.service >/dev/null 2>&1 || true
    fi
    if [[ "$CORE_UNIT_WRITTEN" -eq 1 ]]; then
      systemctl --user enable codinghub-core.service >/dev/null 2>&1 || true
      echo "  [OK] Enabled systemd user service: $SYSTEMD_USER_DIR/codinghub-core.service"
    fi
    systemctl --user enable codinghub.service >/dev/null
    echo "  [OK] Enabled systemd user service: $SYSTEMD_USER_DIR/codinghub.service"
  else
    if [[ "$_OVIS_IN_USE" -eq 1 && -z "$(read_plugin_ovis_conf)" ]]; then
      set_plugin_ovis_conf 1
    fi
    echo "  [OK] Wrote systemd user unit (enable skipped in test mode): $SYSTEMD_USER_DIR/codinghub.service"
    if [[ "$CORE_UNIT_WRITTEN" -eq 1 ]]; then
      echo "  [OK] Wrote systemd user unit (enable skipped in test mode): $SYSTEMD_USER_DIR/codinghub-core.service"
    fi
  fi
else
  echo "  [OK] Systemd autostart skipped (mode=$RESOLVED_AUTOSTART)"
fi

# Stage 085 / D9: health probe units are independent of codinghub.service
# autostart mode. Write them when systemd is explicitly selected, or when a
# codinghub.service unit already exists and the user systemd directory is
# available. In pure `none` mode without an existing unit nothing is created
# and systemctl is never invoked.
if [[ "$RESOLVED_AUTOSTART" == "systemd" ]] \
   || [[ ( -d "$SYSTEMD_USER_DIR" || -d "$HOME/.config/systemd" ) && -f "$SYSTEMD_USER_DIR/codinghub.service" ]]; then
  mkdir -p "$SYSTEMD_USER_DIR"
  HC_BIN_DIR="${HC_BIN_FOUND:+$(dirname "$HC_BIN_FOUND")}"
  SERVICE_PATH="$(build_service_path "$DEPLOY_ROOT/shims" "$BIN_DIR" "$HOME/.local/bin" ${HC_BIN_DIR:+"$HC_BIN_DIR"})"
  HEALTH_EXEC_START=""
  if [[ -n "$CLI_BIN_PATH" ]]; then
    HEALTH_EXEC_START="$CLI_BIN_PATH health-probe"
  fi
  # C1482 section 1: codinghub-health.service and codinghub-health.timer
  # advance and retreat together. Without the Rust CLI (CLI_BIN_PATH empty,
  # so HEALTH_EXEC_START is empty) neither unit is written and the systemd
  # enable step below is skipped, so the timer cannot fire empty or run a
  # stale unit.
  if [[ -n "$HEALTH_EXEC_START" ]]; then
    cat > "$SYSTEMD_USER_DIR/codinghub-health.service" <<EOF
[Unit]
Description=CodingHub external health probe (oneshot, :$PORT)

[Service]
Type=oneshot
Environment=HOME=$HOME
Environment=PATH=$SERVICE_PATH
Environment=INITIALIZER_PORT=$PORT
ExecStart=$HEALTH_EXEC_START
EOF
    cat > "$SYSTEMD_USER_DIR/codinghub-health.timer" <<EOF
[Unit]
Description=CodingHub external health probe timer (every 2 minutes)

[Timer]
OnBootSec=3min
OnUnitActiveSec=2min
Unit=codinghub-health.service

[Install]
WantedBy=timers.target
EOF
    if [[ "$SKIP_RUNTIME_CHECKS" -eq 0 && "$SKIP_SYSTEMD" != "1" ]] \
       && command -v systemctl >/dev/null 2>&1; then
      if [[ "$SYSTEMD_DAEMON_RELOADED" -eq 0 ]]; then
        systemctl --user daemon-reload
        SYSTEMD_DAEMON_RELOADED=1
      fi
      systemctl --user enable --now codinghub-health.timer || true
      echo "  [OK] Enabled systemd user health timer: $SYSTEMD_USER_DIR/codinghub-health.timer"
    else
      echo "  [OK] Wrote systemd user health timer (enable skipped in test mode): $SYSTEMD_USER_DIR/codinghub-health.timer"
    fi
  else
    echo "  [OK] Health probe service/timer skipped (no Rust codinghub CLI; codinghub-health.service and codinghub-health.timer not written, enable skipped)"
  fi
else
  echo "  [OK] Health probe timer skipped (mode=$RESOLVED_AUTOSTART, no codinghub.service)"
fi

if [[ "$START_NOW" -eq 1 && "$SKIP_RUNTIME_CHECKS" -eq 0 ]]; then
  INITIALIZER_PORT="$PORT" CODINGHUB_DEPLOY_ROOT="$DEPLOY_ROOT" CODINGHUB_BIN_DIR="$BIN_DIR" "$DEPLOY_ROOT/scripts/codinghub-start.sh" restart
  echo "[Self-Check] Verifying CodingHub :$PORT, unified UI, hc, and Ovis :7317..."
  _sc_max="${CODINGHUB_SELFCHECK_WAIT_SECS:-15}"
  health_json=""
  for ((_i = 0; _i < _sc_max; _i++)); do
    health_json="$(curl -sf "http://127.0.0.1:$PORT/_portal/health" 2>/dev/null || true)"
    if echo "$health_json" | grep -q '"ok":true' && echo "$health_json" | grep -q '"webDistActive":true'; then
      break
    fi
    sleep 1
  done
  if ! echo "$health_json" | grep -q '"ok":true' || ! echo "$health_json" | grep -q '"webDistActive":true'; then
    echo "error: self-check failed — CodingHub :$PORT/_portal/health did not report ok+webDistActive (got: ${health_json:-empty})" >&2
    exit 1
  fi
  root_html="$(curl -sf "http://127.0.0.1:$PORT/" || true)"
  if ! echo "$root_html" | grep -qi '<!doctype html\|<html'; then
    echo "error: self-check failed — CodingHub :$PORT/ did not return unified HTML UI" >&2
    exit 1
  fi
  _self_cli="${CLI_BIN_PATH:-$DEPLOY_ROOT/bin/codinghub}"
  _core_ok=0
  for ((_i = 0; _i < _sc_max; _i++)); do
    if env -u CODINGHUB_CORE_SOCK "$_self_cli" status >/dev/null 2>&1; then
      _core_ok=1
      break
    fi
    sleep 1
  done
  if [[ "$_core_ok" -ne 1 ]]; then
    echo "error: self-check failed — codinghub-core is not responding (codinghub status)" >&2
    exit 1
  fi
  if [[ -n "$HC_BIN_FOUND" ]]; then
    if ! "$HC_BIN_FOUND" ls >/dev/null 2>&1; then
      echo "error: self-check failed — herdr-core ($HC_BIN_FOUND ls) is not reachable" >&2
      exit 1
    fi
  else
    echo "error: self-check failed — hc / herdr-core not found" >&2
    exit 1
  fi
  if [[ "$(read_plugin_ovis_conf)" == "1" ]]; then
    _ovis_ok=0
    for ((_i = 0; _i < _sc_max; _i++)); do
      if curl -sf "http://127.0.0.1:7317/api/health" >/dev/null 2>&1; then
        _ovis_ok=1
        break
      fi
      sleep 1
    done
    if [[ "$_ovis_ok" -ne 1 ]]; then
      echo "error: self-check failed — Ovis backend on http://127.0.0.1:7317/api/health is not reachable" >&2
      exit 1
    fi
    echo "  [OK] Self-check passed (CodingHub :$PORT + unified UI + core + hc + Ovis 127.0.0.1:7317)"
  else
    echo "  [OK] Self-check passed (CodingHub :$PORT + unified UI + core + hc; Ovis plugin disabled)"
  fi
fi

echo
echo "== CodingHub installation complete! =="
echo "  Deploy root : $DEPLOY_ROOT"
config_deployed_count=0
if [[ -d "$DEPLOY_ROOT/config/agents" ]]; then
  config_deployed_count=$(find "$DEPLOY_ROOT/config/agents" -maxdepth 1 -type f -name '*.toml' | wc -l)
fi
echo "  Agent config: $DEPLOY_ROOT/config/agents ($config_deployed_count TOMLs)"
echo "  Commands    : $BIN_DIR/codinghub-start"
echo "                $BIN_DIR/codinghub-scaffold"
echo "                $BIN_DIR/codinghub-auth"
if [[ -x "$BIN_DIR/codinghub" ]]; then
  CHUB_SUMMARY_TARGET="$(readlink "$BIN_DIR/chub" 2>/dev/null || true)"
  if [[ -L "$BIN_DIR/chub" && ( "$CHUB_SUMMARY_TARGET" == "codinghub" || "$CHUB_SUMMARY_TARGET" == "$BIN_DIR/codinghub" ) ]]; then
    echo "                $BIN_DIR/codinghub (alias: $BIN_DIR/chub)"
  else
    echo "                $BIN_DIR/codinghub"
  fi
fi
echo "                $BIN_DIR/codinghub-uninstall"
echo "  Web UI URL  : http://127.0.0.1:$PORT/"
echo "  First login : admin / 111111 (change the password immediately on first login)"
if [[ ":$PATH:" != *":$BIN_DIR:"* ]]; then
  echo "  Note: add '$BIN_DIR' to your PATH (or invoke '$BIN_DIR/codinghub-start' directly)."
fi
