#!/usr/bin/env bash
set -euo pipefail

for _d in /usr/local/sbin /usr/sbin /sbin; do
  case ":$PATH:" in *":$_d:"*) ;; *) PATH="$PATH:$_d" ;; esac
done
export PATH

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

Removes CodingHub user-level deployment (~/.local/share/codinghub, including
bundled bin/agent-panel), CLI wrappers (~/.local/bin/codinghub-* and any
~/.local/bin/agent-panel symlink pointing into ~/.local/share/codinghub), and
codinghub.service.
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

echo "== CodingHub user-level uninstaller =="

if [[ -x "$SHARE_DIR/initializer/start.sh" ]]; then
  CODINGHUB_SKIP_SYSTEMD="$SKIP_SYSTEMD" "$SHARE_DIR/initializer/start.sh" --stop >/dev/null 2>&1 || true
fi

if [[ "$SKIP_SYSTEMD" != "1" ]] && command -v systemctl >/dev/null 2>&1 && systemctl --user status >/dev/null 2>&1; then
  for unit in codinghub.service codinghub-health.timer codinghub-health.service multi-cli-initializer.service multi-cli-portal.service; do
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

rm -f "$SYSTEMD_USER_DIR/codinghub.service" "$SYSTEMD_USER_DIR/codinghub-health.service" "$SYSTEMD_USER_DIR/codinghub-health.timer" "$SYSTEMD_USER_DIR/multi-cli-initializer.service" "$SYSTEMD_USER_DIR/multi-cli-portal.service"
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

rm -f "$BIN_DIR/codinghub-start" "$BIN_DIR/codinghub-scaffold" "$BIN_DIR/codinghub-auth" "$BIN_DIR/codinghub-uninstall" "$BIN_DIR/codinghub"
if [[ -L "$BIN_DIR/chub" ]]; then
  CHUB_LINK_TARGET="$(readlink "$BIN_DIR/chub" 2>/dev/null || true)"
  if [[ "$CHUB_LINK_TARGET" == "codinghub" || "$CHUB_LINK_TARGET" == "$BIN_DIR/codinghub" ]]; then
    rm -f "$BIN_DIR/chub"
    echo "  [OK] Removed managed chub alias symlink: $BIN_DIR/chub"
  else
    echo "  [INFO] Preserved non-CodingHub chub symlink: $BIN_DIR/chub -> $CHUB_LINK_TARGET"
  fi
elif [[ -f "$BIN_DIR/chub" ]]; then
  if grep -qE 'cli/chub\.mjs|# codinghub-managed' "$BIN_DIR/chub" 2>/dev/null; then
    rm -f "$BIN_DIR/chub"
    echo "  [OK] Removed legacy CodingHub chub wrapper: $BIN_DIR/chub"
  else
    echo "  [INFO] Preserved non-CodingHub chub command: $BIN_DIR/chub"
  fi
fi
if [[ -L "$BIN_DIR/agent-panel" ]]; then
  PANEL_LINK_TARGET="$(readlink "$BIN_DIR/agent-panel" 2>/dev/null || true)"
  case "$PANEL_LINK_TARGET" in
    "$SHARE_DIR"/*)
      rm -f "$BIN_DIR/agent-panel"
      echo "  [OK] Removed managed agent-panel symlink: $BIN_DIR/agent-panel"
      ;;
  esac
fi
echo "  [OK] Removed wrappers & service unit files"

if [[ -n "$SHARE_DIR" && "$SHARE_DIR" != "/" && -d "$SHARE_DIR" ]]; then
  rm -rf "$SHARE_DIR"
  echo "  [OK] Removed deployed payload (initializer / scripts / core / cli / .agents / config): $SHARE_DIR"
else
  echo "  [OK] No deployed payload found at $SHARE_DIR"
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
