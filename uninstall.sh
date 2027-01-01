#!/usr/bin/env bash
set -euo pipefail

for _d in /usr/local/sbin /usr/sbin /sbin; do
  case ":$PATH:" in *":$_d:"*) ;; *) PATH="$PATH:$_d" ;; esac
done
export PATH

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PREFIX="${CODINGHUB_PREFIX:-${MULTI_CLI_PREFIX:-$HOME/.local}}"
BIN_DIR="$PREFIX/bin"
SHARE_DIR="$PREFIX/share/codinghub"
SYSTEMD_USER_DIR="$HOME/.config/systemd/user"
CACHE_DIR="${CODINGHUB_BACKUP_DIR:-${MULTI_CLI_BACKUP_DIR:-$HOME/.cache/codinghub}}"
SKIP_SYSTEMD="${CODINGHUB_SKIP_SYSTEMD:-${MULTI_CLI_SKIP_SYSTEMD:-0}}"

STOP_WATCHDOGS=0
PURGE_BACKUPS=0

usage() {
  cat <<'EOF'
Usage: uninstall.sh [OPTIONS]

Removes CodingHub user-level deployment (~/.local/share/codinghub),
CLI wrappers (~/.local/bin/codinghub-*, managed codinghub-webd/codinghub-ovisd
and legacy agent-panel symlinks), and codinghub.service / codinghub-core.service.
Does NOT modify your business repositories (ledger/, work/, repo/, scripts/),
~/.agent-panel/ vault data, or herdr-core/ovis services.

Options:
  --prefix=DIR       Uninstall prefix matching install.sh (default: ~/.local)
  --stop-watchdogs   Also stop, disable, and remove all codinghub-watchdog-* units
  --purge-backups    Also delete ~/.cache/codinghub roster backup cache
  --yes, -y          Non-interactive acknowledgement
  --help, -h         Show this help
EOF
}

for arg in "$@"; do
  case "$arg" in
    --prefix=*)
      PREFIX="${arg#*=}"
      BIN_DIR="$PREFIX/bin"
      SHARE_DIR="$PREFIX/share/codinghub"
      ;;
    --stop-watchdogs) STOP_WATCHDOGS=1 ;;
    --purge-backups) PURGE_BACKUPS=1 ;;
    -y|--yes) ;;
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

# C756 硬拦截：从 Git 工作树运行且目标是本机真实账号（按 uid 查，不看 $HOME）已有安装时直接拒退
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
    _NORM_SYSTEMD="$(_codinghub_norm_path "$SYSTEMD_USER_DIR")"
    if [[ "$_NORM_SHARE" == "$_NORM_REAL_HOME"/* && -e "$_NORM_SHARE" ]] \
      || { [[ "$_NORM_SYSTEMD" == "$_NORM_REAL_HOME"/* ]] && [[ -e "$_NORM_LIVE_SHARE" || -e "$_NORM_SYSTEMD/codinghub.service" ]]; }; then
      echo "error: [CODINGHUB_UNINSTALL_GUARD] refusing to run uninstall.sh from a Git worktree ($SCRIPT_DIR) against an existing installation under real account home ($_NORM_REAL_HOME). Set CODINGHUB_ALLOW_LIVE=1 only if you explicitly intend to modify the live installation." >&2
      exit 1
    fi
  fi
fi

# I-343 ①：识别 --in-place 安装场景（$SHARE_DIR 不存在，但 $BIN_DIR/codinghub 或
# $BIN_DIR/codinghub-uninstall wrapper 指向某工作树部署根 DEPLOY_ROOT）。
_codinghub_in_place_root_from_wrappers() {
  local wrapper line quoted root
  for wrapper in "$BIN_DIR/codinghub-uninstall" "$BIN_DIR/codinghub"; do
    [[ -f "$wrapper" && -r "$wrapper" ]] || continue
    while IFS= read -r line; do
      case "$line" in
        exec\ *) ;;
        *) continue ;;
      esac
      while IFS= read -r quoted; do
        [[ -n "$quoted" ]] || continue
        case "$quoted" in
          */uninstall.sh) root="${quoted%/uninstall.sh}" ;;
          */cli/chub.mjs) root="${quoted%/cli/chub.mjs}" ;;
          */bin/codinghub) root="${quoted%/bin/codinghub}" ;;
          *) continue ;;
        esac
        if [[ -n "$root" && "$root" != "/" && -d "$root" && ( -f "$root/scripts/codinghub-start.sh" || -f "$root/initializer/start.sh" ) ]]; then
          printf '%s\n' "$root"
          return 0
        fi
      done < <(printf '%s\n' "$line" | grep -o '"[^"]*"' | tr -d '"' || true)
    done < "$wrapper"
  done
  return 1
}
_codinghub_path_under() {
  local target="$1" base="$2" nt nb
  [[ -n "$target" && -n "$base" ]] || return 1
  nt="$(_codinghub_norm_path "$target")"
  nb="$(_codinghub_norm_path "$base")"
  [[ "$nt" == "$nb"/* ]]
}
IN_PLACE_DEPLOY_ROOT=""
if [[ ! -d "$SHARE_DIR" ]]; then
  IN_PLACE_DEPLOY_ROOT="$(_codinghub_in_place_root_from_wrappers || true)"
fi

echo "== CodingHub user-level uninstaller =="

if [[ -x "$SHARE_DIR/scripts/codinghub-start.sh" ]]; then
  CODINGHUB_NO_SYSTEMD=1 CODINGHUB_DEPLOY_ROOT="$SHARE_DIR" CODINGHUB_BIN_DIR="$BIN_DIR" "$SHARE_DIR/scripts/codinghub-start.sh" stop >/dev/null 2>&1 || true
elif [[ -n "$IN_PLACE_DEPLOY_ROOT" && -x "$IN_PLACE_DEPLOY_ROOT/scripts/codinghub-start.sh" ]]; then
  CODINGHUB_NO_SYSTEMD=1 CODINGHUB_DEPLOY_ROOT="$IN_PLACE_DEPLOY_ROOT" CODINGHUB_BIN_DIR="$BIN_DIR" "$IN_PLACE_DEPLOY_ROOT/scripts/codinghub-start.sh" stop >/dev/null 2>&1 || true
  echo "  [OK] Stopped in-place CodingHub service under $IN_PLACE_DEPLOY_ROOT"
fi

if [[ "$SKIP_SYSTEMD" != "1" ]] && command -v systemctl >/dev/null 2>&1 && systemctl --user status >/dev/null 2>&1; then
  for unit in codinghub.service codinghub-node.service codinghub-fallback.service codinghub-core.service codinghub-health.timer codinghub-health.service multi-cli-initializer.service multi-cli-portal.service; do
    if systemctl --user list-unit-files "$unit" --no-legend 2>/dev/null | grep -q "${unit%%.service}"; then
      systemctl --user disable --now "$unit" >/dev/null 2>&1 || true
    fi
  done
  if [[ -f "$SYSTEMD_USER_DIR/ovis.service" ]] && grep -q '^Description=Ovis loopback backend for CodingHub' "$SYSTEMD_USER_DIR/ovis.service" 2>/dev/null; then
    systemctl --user disable --now ovis.service >/dev/null 2>&1 || true
  fi
  if [[ "$STOP_WATCHDOGS" -eq 1 ]]; then
    while IFS= read -r wtimer; do
      [[ -n "$wtimer" ]] || continue
      systemctl --user disable --now "$wtimer" >/dev/null 2>&1 || true
    done < <(systemctl --user list-unit-files 'codinghub-watchdog-*.timer' 'multi-cli-watchdog-*.timer' --no-legend 2>/dev/null | awk '{print $1}')
  fi
fi

rm -f "$SYSTEMD_USER_DIR/codinghub.service" "$SYSTEMD_USER_DIR/codinghub-node.service" "$SYSTEMD_USER_DIR/codinghub-fallback.service" "$SYSTEMD_USER_DIR/codinghub-core.service" "$SYSTEMD_USER_DIR/codinghub-health.service" "$SYSTEMD_USER_DIR/codinghub-health.timer" "$SYSTEMD_USER_DIR/multi-cli-initializer.service" "$SYSTEMD_USER_DIR/multi-cli-portal.service"
if [[ -f "$SYSTEMD_USER_DIR/ovis.service" ]] && grep -q '^Description=Ovis loopback backend for CodingHub' "$SYSTEMD_USER_DIR/ovis.service" 2>/dev/null; then
  rm -f "$SYSTEMD_USER_DIR/ovis.service"
  echo "  [OK] Removed CodingHub-managed ovis.service unit"
fi
if [[ "$STOP_WATCHDOGS" -eq 1 ]]; then
  shopt -s nullglob
  for wf in "$SYSTEMD_USER_DIR"/codinghub-watchdog-*.timer "$SYSTEMD_USER_DIR"/codinghub-watchdog-*.service "$SYSTEMD_USER_DIR"/multi-cli-watchdog-*.timer "$SYSTEMD_USER_DIR"/multi-cli-watchdog-*.service; do
    rm -f "$wf"
  done
  shopt -u nullglob
  rm -f "${CODINGHUB_PROJECTS_FILE:-${MULTI_CLI_PROJECTS_FILE:-$HOME/.config/codinghub/projects.json}}"
  echo "  [OK] Cleared watchdog registry table & removed legacy watchdog units"
fi

if [[ "$SKIP_SYSTEMD" != "1" ]] && command -v systemctl >/dev/null 2>&1 && systemctl --user status >/dev/null 2>&1; then
  systemctl --user daemon-reload >/dev/null 2>&1 || true
fi

rm -f "$BIN_DIR/codinghub-start" "$BIN_DIR/codinghub-scaffold" "$BIN_DIR/codinghub-auth" "$BIN_DIR/codinghub-uninstall" "$BIN_DIR/codinghub" "$BIN_DIR/ch-build" "$BIN_DIR/ch-test"
if [[ -L "$BIN_DIR/chub" ]]; then
  CHUB_LINK_TARGET="$(readlink "$BIN_DIR/chub" 2>/dev/null || true)"
  if [[ "$CHUB_LINK_TARGET" == "codinghub" || "$CHUB_LINK_TARGET" == "$BIN_DIR/codinghub" || "$CHUB_LINK_TARGET" == */bin/codinghub ]]; then
    rm -f "$BIN_DIR/chub"
    echo "  [OK] Removed managed chub alias symlink: $BIN_DIR/chub"
  else
    echo "  [INFO] Preserved non-CodingHub chub symlink: $BIN_DIR/chub -> $CHUB_LINK_TARGET"
  fi
elif [[ -f "$BIN_DIR/chub" ]]; then
  if grep -qE 'cli/chub\.mjs|bin/codinghub|# codinghub-managed' "$BIN_DIR/chub" 2>/dev/null; then
    rm -f "$BIN_DIR/chub"
    echo "  [OK] Removed legacy CodingHub chub wrapper: $BIN_DIR/chub"
  else
    echo "  [INFO] Preserved non-CodingHub chub command: $BIN_DIR/chub"
  fi
fi
if [[ -L "$BIN_DIR/agent-panel" ]]; then
  PANEL_LINK_TARGET="$(readlink "$BIN_DIR/agent-panel" 2>/dev/null || true)"
  PANEL_LINK_ABS="$PANEL_LINK_TARGET"
  [[ "$PANEL_LINK_ABS" == /* ]] || PANEL_LINK_ABS="$BIN_DIR/$PANEL_LINK_ABS"
  PANEL_LINK_MANAGED=0
  if _codinghub_path_under "$PANEL_LINK_ABS" "$SHARE_DIR"; then
    PANEL_LINK_MANAGED=1
  elif [[ -n "$IN_PLACE_DEPLOY_ROOT" ]] && _codinghub_path_under "$PANEL_LINK_ABS" "$IN_PLACE_DEPLOY_ROOT"; then
    PANEL_LINK_MANAGED=1
  fi
  if [[ "$PANEL_LINK_MANAGED" -eq 1 ]]; then
    rm -f "$BIN_DIR/agent-panel"
    echo "  [OK] Removed managed agent-panel symlink: $BIN_DIR/agent-panel"
  fi
fi
if [[ -L "$BIN_DIR/codinghub-ovisd" ]]; then
  OVISD_LINK_TARGET="$(readlink "$BIN_DIR/codinghub-ovisd" 2>/dev/null || true)"
  OVISD_LINK_ABS="$OVISD_LINK_TARGET"
  [[ "$OVISD_LINK_ABS" == /* ]] || OVISD_LINK_ABS="$BIN_DIR/$OVISD_LINK_ABS"
  OVISD_LINK_MANAGED=0
  if [[ "$OVISD_LINK_TARGET" == "codinghub-webd" || "$OVISD_LINK_TARGET" == "$BIN_DIR/codinghub-webd" || "$OVISD_LINK_TARGET" == */bin/codinghub-webd ]]; then
    OVISD_LINK_MANAGED=1
  elif _codinghub_path_under "$OVISD_LINK_ABS" "$SHARE_DIR"; then
    OVISD_LINK_MANAGED=1
  elif [[ -n "$IN_PLACE_DEPLOY_ROOT" ]] && _codinghub_path_under "$OVISD_LINK_ABS" "$IN_PLACE_DEPLOY_ROOT"; then
    OVISD_LINK_MANAGED=1
  fi
  if [[ "$OVISD_LINK_MANAGED" -eq 1 ]]; then
    rm -f "$BIN_DIR/codinghub-ovisd"
    echo "  [OK] Removed managed codinghub-ovisd symlink: $BIN_DIR/codinghub-ovisd"
  fi
fi
if [[ -L "$BIN_DIR/codinghub-webd" ]]; then
  WEBD_LINK_TARGET="$(readlink "$BIN_DIR/codinghub-webd" 2>/dev/null || true)"
  WEBD_LINK_ABS="$WEBD_LINK_TARGET"
  [[ "$WEBD_LINK_ABS" == /* ]] || WEBD_LINK_ABS="$BIN_DIR/$WEBD_LINK_ABS"
  WEBD_LINK_MANAGED=0
  if _codinghub_path_under "$WEBD_LINK_ABS" "$SHARE_DIR"; then
    WEBD_LINK_MANAGED=1
  elif [[ -n "$IN_PLACE_DEPLOY_ROOT" ]] && _codinghub_path_under "$WEBD_LINK_ABS" "$IN_PLACE_DEPLOY_ROOT"; then
    WEBD_LINK_MANAGED=1
  fi
  if [[ "$WEBD_LINK_MANAGED" -eq 1 ]]; then
    rm -f "$BIN_DIR/codinghub-webd"
    echo "  [OK] Removed managed codinghub-webd symlink: $BIN_DIR/codinghub-webd"
  fi
fi
if [[ -L "$BIN_DIR/codinghub-core" ]]; then
  CORE_LINK_TARGET="$(readlink "$BIN_DIR/codinghub-core" 2>/dev/null || true)"
  CORE_LINK_ABS="$CORE_LINK_TARGET"
  [[ "$CORE_LINK_ABS" == /* ]] || CORE_LINK_ABS="$BIN_DIR/$CORE_LINK_ABS"
  CORE_LINK_MANAGED=0
  if _codinghub_path_under "$CORE_LINK_ABS" "$SHARE_DIR"; then
    CORE_LINK_MANAGED=1
  elif [[ -n "$IN_PLACE_DEPLOY_ROOT" ]] && _codinghub_path_under "$CORE_LINK_ABS" "$IN_PLACE_DEPLOY_ROOT"; then
    CORE_LINK_MANAGED=1
  fi
  if [[ "$CORE_LINK_MANAGED" -eq 1 ]]; then
    rm -f "$BIN_DIR/codinghub-core"
    echo "  [OK] Removed managed codinghub-core symlink: $BIN_DIR/codinghub-core"
  fi
fi
echo "  [OK] Removed wrappers & service unit files"

if [[ -n "$SHARE_DIR" && "$SHARE_DIR" != "/" && -d "$SHARE_DIR" ]]; then
  rm -rf "$SHARE_DIR"
  echo "  [OK] Removed deployed payload (initializer / scripts / core / cli / .agents / config): $SHARE_DIR"
else
  echo "  [OK] No deployed payload found at $SHARE_DIR"
fi

# I-343 ①：--in-place 部署根下仅清理 install.sh 生成的 shims/ 目录，绝不删除源码目录本身。
if [[ -n "$IN_PLACE_DEPLOY_ROOT" && "$IN_PLACE_DEPLOY_ROOT" != "/" && "$IN_PLACE_DEPLOY_ROOT" != "$HOME" && -d "$IN_PLACE_DEPLOY_ROOT/shims" ]]; then
  rm -rf "$IN_PLACE_DEPLOY_ROOT/shims"
  echo "  [OK] Removed in-place shims directory: $IN_PLACE_DEPLOY_ROOT/shims"
fi

# Remove the agy-shim PATH block from shell rc files (installed by install.sh,
# stage 033); preserves symlinks, file permissions, and ownership by writing
# back to the resolved real target in place, and leaves all other user lines untouched.
AGY_SHIM_RC_START='# >>> codinghub agy shim >>>'
AGY_SHIM_RC_END='# <<< codinghub agy shim <<<'
for agy_rc_file in "$HOME/.bashrc" "$HOME/.profile"; do
  if [[ -f "$agy_rc_file" ]] && grep -qF "$AGY_SHIM_RC_START" "$agy_rc_file"; then
    agy_rc_target="$(readlink -f "$agy_rc_file" 2>/dev/null || echo "$agy_rc_file")"
    agy_tmp_rc="$(mktemp "${agy_rc_target}.agyshim.XXXXXX")"
    awk -v start="$AGY_SHIM_RC_START" -v end="$AGY_SHIM_RC_END" '
      $0 == start { skip = 1; next }
      $0 == end { skip = 0; next }
      skip { next }
      { print }
    ' "$agy_rc_target" > "$agy_tmp_rc"
    cat "$agy_tmp_rc" > "$agy_rc_target"
    rm -f "$agy_tmp_rc"
    echo "  [OK] Removed agy shim PATH block from $agy_rc_file"
  fi
done

if [[ "$PURGE_BACKUPS" -eq 1 ]]; then
  if [[ -n "$CACHE_DIR" && "$CACHE_DIR" != "/" && -d "$CACHE_DIR" ]]; then
    rm -rf "$CACHE_DIR"
    echo "  [OK] Purged backup cache: $CACHE_DIR"
  fi
else
  echo "  [OK] Preserved backup cache in $CACHE_DIR (pass --purge-backups to remove)"
fi

echo "  [INFO] Preserved herdr-core (hc), ovis-server (~/.local/share/ovis), ~/.config/ovis, ~/.config/codinghub, and ~/.agent-panel user data."
echo "== CodingHub uninstall complete =="
