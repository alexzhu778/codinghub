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

YES_APT=0
NO_APT=0
AUTOSTART="auto"   # auto | systemd | none
IN_PLACE=0
START_NOW=0
SKIP_RUNTIME_CHECKS=0
BUILD_PANEL=0
SKIP_PANEL=0
PORT="${INITIALIZER_PORT:-${PORTAL_PORT:-7320}}"

usage() {
  cat <<'EOF'
Usage: install.sh [OPTIONS]

User-level installer for CodingHub (deploys initializer, Ovis portal wrapper,
bundled agent-panel binary, scripts/, and skills under ~/.local/share/codinghub
& ~/.local/bin).

Options:
  --yes, -y              Automatically install missing Debian/Ubuntu apt packages
                         via sudo apt-get without prompting (and offer linger setup)
  --no-apt               Never invoke sudo apt-get; report missing dependencies and exit
  --prefix=DIR           Install prefix (default: ~/.local)
  --port=PORT            Unified portal + initializer listen port (default: 7320)
  --autostart=MODE       Autostart mode: auto (default: systemd --user if live),
                         systemd, or none
  --in-place             Keep unit/wrappers pointing at current checkout directory
                         instead of copying into PREFIX/share/codinghub
  --build-panel          Build bundled agent-panel (Vite + Cargo release) from source
                         checkout before installing
  --skip-panel           Skip installing or building the agent-panel binary
  --start                Start CodingHub unified service immediately after install
  --skip-runtime-checks  Skip live systemd/linger/hc checks (for isolated tests)
  --help, -h             Show this help
EOF
}

for arg in "$@"; do
  case "$arg" in
    -y|--yes) YES_APT=1 ;;
    --no-apt) NO_APT=1 ;;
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

if [[ ! -f "$SCRIPT_DIR/initializer/src/server.mjs" || ! -f "$SCRIPT_DIR/scripts/send.mjs" ]]; then
  echo "error: invalid CodingHub bundle/checkout at $SCRIPT_DIR" >&2
  exit 1
fi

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
check_req "Node.js CLI (node)" nodejs command -v node >/dev/null 2>&1
check_req "curl CLI (health checks)" curl command -v curl >/dev/null 2>&1
check_req "ss CLI (port diagnostics)" iproute2 command -v ss >/dev/null 2>&1
check_req "tar archiver" tar command -v tar >/dev/null 2>&1
if [[ "$SKIP_RUNTIME_CHECKS" -eq 0 && "$AUTOSTART" != "none" ]]; then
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
    for req_cmd in node curl ss tar; do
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

NODE_BIN="$(command -v node)"
NODE_VER="$("$NODE_BIN" -v 2>/dev/null || echo "v0.0.0")"
NODE_CLEAN="${NODE_VER#v}"
IFS=. read -r NODE_MAJ NODE_MIN _ <<< "${NODE_CLEAN%%-*}"
NODE_MAJ="${NODE_MAJ:-0}"
NODE_MIN="${NODE_MIN:-0}"
if [[ "$NODE_MAJ" -lt 18 ]]; then
  echo "error: Node.js >= 18 is required (found $NODE_VER at $NODE_BIN)." >&2
  exit 1
elif [[ "$NODE_MAJ" -lt 22 ]] || [[ "$NODE_MAJ" -eq 22 && "$NODE_MIN" -lt 13 ]]; then
  echo "  [WARN] Node.js $NODE_VER found (< 22.13): initializer works, but unflagged node:sqlite requires Node >= 22.13."
else
  echo "  [OK] Node.js version $NODE_VER (>= 22.13, node:sqlite supported)"
fi

echo "[2/4] Checking CodingHub host integration tools (read-only)..."
find_hc() {
  if command -v hc >/dev/null 2>&1; then return 0; fi
  if command -v herdr-core >/dev/null 2>&1; then return 0; fi
  if [[ -x "$HOME/.local/bin/hc" || -x "$HOME/.local/bin/herdr-core" ]]; then return 0; fi
  return 1
}
if find_hc; then
  echo "  [OK] herdr-core (hc)"
else
  echo "  [WARN] hc / herdr-core not found (required for M-mode bridge scripts & session discovery; install herdr-core independently)."
fi

if command -v ovis-server >/dev/null 2>&1 || [[ -x "$HOME/.local/share/ovis/bin/ovis-server" ]]; then
  echo "  [OK] Ovis daemon binary found"
else
  echo "  [WARN] ovis-server not found (CodingHub proxies Ovis at http://127.0.0.1:7317 when present)."
fi

if [[ "$SKIP_PANEL" -eq 1 ]]; then
  echo "  [INFO] agent-panel installation skipped (--skip-panel)"
elif [[ -x "$SCRIPT_DIR/bin/agent-panel" ]]; then
  echo "  [OK] bundled agent-panel binary found in package (will deploy to $SHARE_DIR/bin/agent-panel)"
elif [[ -x "$SCRIPT_DIR/agent-panel/target/release/agent-panel" && "$BUILD_PANEL" -eq 0 ]]; then
  echo "  [OK] pre-built agent-panel binary found in monorepo checkout"
elif [[ -f "$SCRIPT_DIR/agent-panel/Cargo.toml" ]]; then
  echo "  [OK] agent-panel source found in monorepo checkout"
elif command -v agent-panel >/dev/null 2>&1 || [[ -x "$HOME/.local/bin/agent-panel" ]]; then
  echo "  [OK] host agent-panel binary found (CodingHub will manage it via Unix socket, no separate TCP port)"
else
  echo "  [WARN] agent-panel binary not found (/_panel/ will activate once agent-panel is installed)."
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

echo "[3/4] Deploying runtime files & CLI wrappers..."
mkdir -p "$BIN_DIR"
if [[ "$IN_PLACE" -eq 1 ]]; then
  DEPLOY_ROOT="$SCRIPT_DIR"
  mkdir -p "$DEPLOY_ROOT/initializer/logs"
  if [[ -f "$DEPLOY_ROOT/cli/chub.mjs" ]]; then
    chmod 0755 "$DEPLOY_ROOT/cli/chub.mjs"
  fi
  if [[ -f "$DEPLOY_ROOT/cli/mcp-server.mjs" ]]; then
    chmod 0755 "$DEPLOY_ROOT/cli/mcp-server.mjs"
  fi
else
  DEPLOY_ROOT="$SHARE_DIR"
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
  rm -rf "$DEPLOY_ROOT/initializer" "$DEPLOY_ROOT/scripts" "$DEPLOY_ROOT/.agents" "$DEPLOY_ROOT/config" "$DEPLOY_ROOT/core" "$DEPLOY_ROOT/cli"
  mkdir -p "$DEPLOY_ROOT/initializer/logs" "$DEPLOY_ROOT/.agents"
  cp -a "$SCRIPT_DIR/initializer/." "$DEPLOY_ROOT/initializer/"
  rm -rf "$DEPLOY_ROOT/initializer/logs" "$DEPLOY_ROOT/initializer/node_modules"
  mkdir -p "$DEPLOY_ROOT/initializer/logs"
  find "$DEPLOY_ROOT/initializer" -name '*.bak*' -delete
  cp -a "$SCRIPT_DIR/scripts" "$DEPLOY_ROOT/scripts"
  cp -a "$SCRIPT_DIR/config" "$DEPLOY_ROOT/config"
  echo "  [OK] Deployed agent definitions -> $DEPLOY_ROOT/config/agents ($config_toml_count TOMLs)"
  cp -a "$SCRIPT_DIR/.agents/." "$DEPLOY_ROOT/.agents/"
  if [[ -d "$SCRIPT_DIR/core" ]]; then
    cp -a "$SCRIPT_DIR/core" "$DEPLOY_ROOT/core"
  fi
  if [[ -d "$SCRIPT_DIR/cli" ]]; then
    cp -a "$SCRIPT_DIR/cli" "$DEPLOY_ROOT/cli"
    if [[ -f "$DEPLOY_ROOT/cli/chub.mjs" ]]; then
      chmod 0755 "$DEPLOY_ROOT/cli/chub.mjs"
    fi
    if [[ -f "$DEPLOY_ROOT/cli/mcp-server.mjs" ]]; then
      chmod 0755 "$DEPLOY_ROOT/cli/mcp-server.mjs"
    fi
  fi
  if [[ -f "$SCRIPT_DIR/CHANGELOG.md" ]]; then
    install -m 0644 "$SCRIPT_DIR/CHANGELOG.md" "$DEPLOY_ROOT/CHANGELOG.md"
  fi
  if [[ -f "$SCRIPT_DIR/AGENTS.md" ]]; then
    install -m 0644 "$SCRIPT_DIR/AGENTS.md" "$DEPLOY_ROOT/initializer/templates/AGENTS.md.toolbox"
  elif [[ -f "$SCRIPT_DIR/../AGENTS.md" && -d "$SCRIPT_DIR/../ledger" ]]; then
    install -m 0644 "$SCRIPT_DIR/../AGENTS.md" "$DEPLOY_ROOT/initializer/templates/AGENTS.md.toolbox"
  fi
  install -m 0755 "$SCRIPT_DIR/install.sh" "$DEPLOY_ROOT/install.sh"
  if [[ -f "$SCRIPT_DIR/uninstall.sh" ]]; then
    install -m 0755 "$SCRIPT_DIR/uninstall.sh" "$DEPLOY_ROOT/uninstall.sh"
  fi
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
  local rc_file="$1" tmp_rc
  tmp_rc="$(mktemp "${rc_file}.agyshim.XXXXXX")"
  {
    awk -v start="$AGY_SHIM_RC_START" -v end="$AGY_SHIM_RC_END" '
      $0 == start { skip = 1; next }
      $0 == end { skip = 0; next }
      skip { next }
      { print }
    ' "$rc_file"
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
  chmod 0644 "$tmp_rc"
  mv -f "$tmp_rc" "$rc_file"
}
if [[ ! -f "$HOME/.bashrc" ]]; then
  : > "$HOME/.bashrc"
fi
ensure_agy_shim_rc_block "$HOME/.bashrc"
if [[ -f "$HOME/.profile" ]]; then
  ensure_agy_shim_rc_block "$HOME/.profile"
fi

PANEL_BIN_SRC=""
if [[ "$SKIP_PANEL" -eq 0 ]]; then
  if [[ "$BUILD_PANEL" -eq 1 ]]; then
    if [[ ! -f "$SCRIPT_DIR/agent-panel/Cargo.toml" ]]; then
      echo "error: --build-panel requires monorepo source at $SCRIPT_DIR/agent-panel/Cargo.toml" >&2
      exit 1
    fi
    if ! command -v cargo >/dev/null 2>&1 || ! command -v npm >/dev/null 2>&1; then
      echo "error: --build-panel requires both 'cargo' and 'npm' in PATH" >&2
      exit 1
    fi
    echo "  [BUILD] Compiling agent-panel frontend & release binary..."
    (
      cd "$SCRIPT_DIR/agent-panel/web"
      if [[ ! -d node_modules ]]; then
        npm ci
      fi
      npm run build
    )
    (
      cd "$SCRIPT_DIR/agent-panel"
      cargo build --release
    )
    PANEL_BIN_SRC="$SCRIPT_DIR/agent-panel/target/release/agent-panel"
  elif [[ -x "$SCRIPT_DIR/bin/agent-panel" ]]; then
    PANEL_BIN_SRC="$SCRIPT_DIR/bin/agent-panel"
  elif [[ -x "$SCRIPT_DIR/agent-panel/target/release/agent-panel" ]]; then
    PANEL_BIN_SRC="$SCRIPT_DIR/agent-panel/target/release/agent-panel"
  elif [[ -f "$SCRIPT_DIR/agent-panel/Cargo.toml" && "$SKIP_RUNTIME_CHECKS" -eq 0 ]] \
       && command -v cargo >/dev/null 2>&1 && command -v npm >/dev/null 2>&1; then
    echo "  [BUILD] No pre-built agent-panel found; compiling from monorepo source..."
    (
      cd "$SCRIPT_DIR/agent-panel/web"
      if [[ ! -d node_modules ]]; then
        npm ci
      fi
      npm run build
    )
    (
      cd "$SCRIPT_DIR/agent-panel"
      cargo build --release
    )
    PANEL_BIN_SRC="$SCRIPT_DIR/agent-panel/target/release/agent-panel"
  fi

  if [[ -n "$PANEL_BIN_SRC" && -x "$PANEL_BIN_SRC" ]]; then
    if [[ "$IN_PLACE" -eq 1 ]]; then
      ln -sfn "$PANEL_BIN_SRC" "$BIN_DIR/agent-panel.new"
      mv -f "$BIN_DIR/agent-panel.new" "$BIN_DIR/agent-panel"
      echo "  [OK] Linked agent-panel -> $PANEL_BIN_SRC"
    else
      mkdir -p "$DEPLOY_ROOT/bin"
      install -m 0755 "$PANEL_BIN_SRC" "$DEPLOY_ROOT/bin/agent-panel.new"
      mv -f "$DEPLOY_ROOT/bin/agent-panel.new" "$DEPLOY_ROOT/bin/agent-panel"
      ln -sfn "$DEPLOY_ROOT/bin/agent-panel" "$BIN_DIR/agent-panel.new"
      mv -f "$BIN_DIR/agent-panel.new" "$BIN_DIR/agent-panel"
      echo "  [OK] Deployed agent-panel -> $DEPLOY_ROOT/bin/agent-panel (linked at $BIN_DIR/agent-panel)"
    fi
  fi
fi

cat > "$BIN_DIR/codinghub-start" <<EOF
#!/usr/bin/env bash
set -euo pipefail
export INITIALIZER_PORT="\${INITIALIZER_PORT:-$PORT}"
exec "$DEPLOY_ROOT/initializer/start.sh" "\$@"
EOF
chmod 0755 "$BIN_DIR/codinghub-start"

cat > "$BIN_DIR/codinghub-scaffold" <<EOF
#!/usr/bin/env bash
set -euo pipefail
NODE_EXEC="\$(command -v node 2>/dev/null || echo "$NODE_BIN")"
exec "\$NODE_EXEC" "$DEPLOY_ROOT/initializer/src/scaffold.mjs" "\$@"
EOF
chmod 0755 "$BIN_DIR/codinghub-scaffold"

cat > "$BIN_DIR/codinghub-auth" <<EOF
#!/usr/bin/env bash
set -euo pipefail
NODE_EXEC="\$(command -v node 2>/dev/null || echo "$NODE_BIN")"
exec "\$NODE_EXEC" "$DEPLOY_ROOT/scripts/auth-cli.mjs" "\$@"
EOF
chmod 0755 "$BIN_DIR/codinghub-auth"

if [[ -f "$DEPLOY_ROOT/cli/chub.mjs" ]]; then
  # Write primary CLI wrapper atomically so upgrading from a prior codinghub -> chub
  # symlink never follows the link and overwrites $BIN_DIR/chub.
  cat > "$BIN_DIR/codinghub.new" <<EOF
#!/usr/bin/env bash
# codinghub-managed
set -euo pipefail
NODE_EXEC="\$(command -v node 2>/dev/null || echo "$NODE_BIN")"
exec "\$NODE_EXEC" "$DEPLOY_ROOT/cli/chub.mjs" "\$@"
EOF
  chmod 0755 "$BIN_DIR/codinghub.new"
  mv -f "$BIN_DIR/codinghub.new" "$BIN_DIR/codinghub"

  CHUB_ALIAS_OWNED=0
  if [[ ! -e "$BIN_DIR/chub" && ! -L "$BIN_DIR/chub" ]]; then
    CHUB_ALIAS_OWNED=1
  elif [[ -L "$BIN_DIR/chub" ]]; then
    CHUB_LINK_TARGET="$(readlink "$BIN_DIR/chub" 2>/dev/null || true)"
    if [[ "$CHUB_LINK_TARGET" == "codinghub" || "$CHUB_LINK_TARGET" == "$BIN_DIR/codinghub" ]]; then
      CHUB_ALIAS_OWNED=1
    fi
  elif [[ -f "$BIN_DIR/chub" ]] && grep -qE 'cli/chub\.mjs|# codinghub-managed' "$BIN_DIR/chub" 2>/dev/null; then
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

SYSTEMD_DAEMON_RELOADED=0
if [[ "$RESOLVED_AUTOSTART" == "systemd" ]]; then
  mkdir -p "$SYSTEMD_USER_DIR" "$DEPLOY_ROOT/initializer/logs"
  if [[ "$SKIP_RUNTIME_CHECKS" -eq 0 && "$SKIP_SYSTEMD" != "1" ]]; then
    for legacy_unit in multi-cli-portal.service multi-cli-initializer.service; do
      if systemctl --user list-unit-files "$legacy_unit" --no-legend 2>/dev/null | grep -q "${legacy_unit%%.service}"; then
        systemctl --user disable --now "$legacy_unit" >/dev/null 2>&1 || true
      fi
    done
  fi
  rm -f "$SYSTEMD_USER_DIR/multi-cli-portal.service" "$SYSTEMD_USER_DIR/multi-cli-initializer.service"

  SERVICE_PATH="$(build_service_path "$DEPLOY_ROOT/shims" "$HOME/.local/bin")"
  cat > "$SYSTEMD_USER_DIR/codinghub.service" <<EOF
[Unit]
Description=CodingHub unified service (Ovis + Project Config + Agent Panel, :$PORT)
After=network-online.target ovis.service

[Service]
Type=simple
WorkingDirectory=$DEPLOY_ROOT/initializer
Environment=HOME=$HOME
Environment=PATH=$SERVICE_PATH
Environment=INITIALIZER_PORT=$PORT
ExecStart=$NODE_BIN $DEPLOY_ROOT/initializer/src/server.mjs
Restart=on-failure
RestartSec=3
StandardOutput=append:$DEPLOY_ROOT/initializer/logs/server.log
StandardError=append:$DEPLOY_ROOT/initializer/logs/server.log

[Install]
WantedBy=default.target
EOF
  if [[ "$SKIP_RUNTIME_CHECKS" -eq 0 && "$SKIP_SYSTEMD" != "1" ]]; then
    systemctl --user daemon-reload
    SYSTEMD_DAEMON_RELOADED=1
    systemctl --user enable codinghub.service >/dev/null
    echo "  [OK] Enabled systemd user service: $SYSTEMD_USER_DIR/codinghub.service"
  else
    echo "  [OK] Wrote systemd user unit (enable skipped in test mode): $SYSTEMD_USER_DIR/codinghub.service"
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
  SERVICE_PATH="$(build_service_path "$DEPLOY_ROOT/shims" "$HOME/.local/bin")"
  cat > "$SYSTEMD_USER_DIR/codinghub-health.service" <<EOF
[Unit]
Description=CodingHub external health probe (oneshot, :$PORT)

[Service]
Type=oneshot
Environment=HOME=$HOME
Environment=PATH=$SERVICE_PATH
Environment=INITIALIZER_PORT=$PORT
ExecStart=$NODE_BIN $DEPLOY_ROOT/scripts/health-probe.mjs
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
  echo "  [OK] Health probe timer skipped (mode=$RESOLVED_AUTOSTART, no codinghub.service)"
fi

if [[ "$START_NOW" -eq 1 && "$SKIP_RUNTIME_CHECKS" -eq 0 ]]; then
  INITIALIZER_PORT="$PORT" "$DEPLOY_ROOT/initializer/start.sh" --restart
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
echo "  Web UI URL  : http://127.0.0.1:$PORT/_init/"
if [[ ":$PATH:" != *":$BIN_DIR:"* ]]; then
  echo "  Note: add '$BIN_DIR' to your PATH (or invoke '$BIN_DIR/codinghub-start' directly)."
fi
