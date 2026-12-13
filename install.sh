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
NO_DEPS=0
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
bundled agent-panel binary, scripts/, core/, cli/, and skills under
~/.local/share/codinghub & ~/.local/bin).

Options:
  --yes, -y              Automatically install missing Debian/Ubuntu apt packages
                         and missing runtime bases (herdr-core 0.1.21, Ovis v0.5.16)
                         without prompting (and offer linger setup)
  --no-apt               Never invoke sudo apt-get; report missing system packages and exit
  --no-deps              Never auto-install herdr-core (hc) or ovis-server; abort with
                         copy-pasteable install commands if either is missing
  --prefix=DIR           Install prefix (default: ~/.local)
  --port=PORT            Unified listen port (default: 7320)
  --autostart=MODE       Autostart mode: auto (default: systemd --user if live),
                         systemd, or none
  --in-place             Keep unit/wrappers pointing at current checkout directory
                         instead of copying into PREFIX/share/codinghub
  --build-panel          Build bundled web/dist (Bun) and agent-panel (Vite + Cargo)
                         from source checkout before installing
  --skip-panel           Skip installing or building the agent-panel binary
  --start                Start CodingHub unified service immediately and run self-checks
  --skip-runtime-checks  Skip live systemd/linger/hc/ovis checks (for isolated tests)
  --help, -h             Show this help
EOF
}

for arg in "$@"; do
  case "$arg" in
    -y|--yes) YES_APT=1 ;;
    --no-apt) NO_APT=1 ;;
    --no-deps) NO_DEPS=1 ;;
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
if ! command -v node >/dev/null 2>&1; then
  echo "  [MISSING] Node.js >= 22.13 (with built-in node:sqlite) is required; do NOT install old Node via distro apt." >&2
  echo "  Install Node.js 22 LTS first, e.g.:" >&2
  echo "    curl -fsSL https://deb.nodesource.com/setup_22.x | sudo -E bash - && sudo apt-get install -y nodejs" >&2
  echo "    # or via nvm: curl -fsSL https://raw.githubusercontent.com/nvm-sh/nvm/v0.40.3/install.sh | bash && nvm install 22" >&2
  exit 1
fi
echo "  [OK] Node.js CLI (node)"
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
if ! [[ "$NODE_MAJ" =~ ^[0-9]+$ ]]; then
  NODE_MAJ=0
fi
if ! [[ "$NODE_MIN" =~ ^[0-9]+$ ]]; then
  NODE_MIN=0
fi
if [[ "$NODE_MAJ" -lt 22 ]] || [[ "$NODE_MAJ" -eq 22 && "$NODE_MIN" -lt 13 ]]; then
  echo "error: Node.js >= 22.13 with built-in node:sqlite is required (found $NODE_VER at $NODE_BIN)." >&2
  echo "Upgrade Node.js 22 LTS first (do not use Debian/Ubuntu default apt nodejs), e.g.:" >&2
  echo "  curl -fsSL https://deb.nodesource.com/setup_22.x | sudo -E bash - && sudo apt-get install -y nodejs" >&2
  echo "  # or via nvm: nvm install 22 && nvm use 22" >&2
  exit 1
fi
if ! "$NODE_BIN" -e "const { DatabaseSync } = require('node:sqlite'); const db = new DatabaseSync(':memory:'); db.close();" >/dev/null 2>&1; then
  echo "error: Node.js at $NODE_BIN ($NODE_VER) does not have usable built-in node:sqlite (Node.js >= 22.13 with node:sqlite enabled is required)." >&2
  exit 1
fi
echo "  [OK] Node.js version $NODE_VER (>= 22.13, node:sqlite verified)"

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

HC_BIN_FOUND="$(find_hc_bin || true)"
OVIS_BIN_FOUND="$(find_ovis_bin || true)"
if [[ "$SKIP_RUNTIME_CHECKS" -eq 1 ]]; then
  if [[ -n "$HC_BIN_FOUND" ]]; then echo "  [OK] herdr-core ($HC_BIN_FOUND)"; else echo "  [INFO] hc check skipped (--skip-runtime-checks)"; fi
  if [[ -n "$OVIS_BIN_FOUND" ]]; then echo "  [OK] ovis-server ($OVIS_BIN_FOUND)"; else echo "  [INFO] ovis-server check skipped (--skip-runtime-checks)"; fi
else
  MISSING_BASES=()
  if [[ -n "$HC_BIN_FOUND" ]]; then
    HC_FOUND_VER="$("$HC_BIN_FOUND" --version 2>/dev/null || echo "unknown")"
    if [[ "$HC_FOUND_VER" != *"$PINNED_HC_VERSION"* ]]; then
      echo "  [OK] herdr-core found ($HC_FOUND_VER; tested with $PINNED_HC_VERSION — keeping existing installation)"
    else
      echo "  [OK] herdr-core ($HC_FOUND_VER)"
    fi
  else
    echo "  [MISSING] herdr-core (hc $PINNED_HC_VERSION)"
    MISSING_BASES+=("hc")
  fi

  if [[ -n "$OVIS_BIN_FOUND" ]]; then
    echo "  [OK] ovis-server found ($OVIS_BIN_FOUND; tested with $PINNED_OVIS_VERSION — keeping existing installation)"
  else
    echo "  [MISSING] ovis-server ($PINNED_OVIS_VERSION)"
    MISSING_BASES+=("ovis-server")
  fi

  if [[ "${#MISSING_BASES[@]}" -gt 0 ]]; then
    print_missing_bases_help() {
      echo >&2
      echo "Missing required CodingHub runtime bases: ${MISSING_BASES[*]}" >&2
      echo "Install them manually with:" >&2
      for b in "${MISSING_BASES[@]}"; do
        if [[ "$b" == "hc" ]]; then
          echo "  curl -fsSL https://releases.herdr.dev/core/install.sh | HC_VERSION=$PINNED_HC_VERSION HC_INSTALL_DIR=\"$BIN_DIR\" sh" >&2
        elif [[ "$b" == "ovis-server" ]]; then
          echo "  # Re-run ./install.sh --yes to download and verify the full Ovis $PINNED_OVIS_VERSION release (ovis-server + pty-sidecar + acp-keeper + dist)" >&2
        fi
      done
      echo "(or re-run install.sh with '--yes' to install the pinned versions automatically)" >&2
    }
    if [[ "$NO_DEPS" -eq 1 ]]; then
      print_missing_bases_help
      exit 1
    fi
    DO_INSTALL_BASES=0
    if [[ "$YES_APT" -eq 1 ]]; then
      DO_INSTALL_BASES=1
    elif [[ -t 0 ]]; then
      read -r -p "Install missing pinned bases (${MISSING_BASES[*]}: hc $PINNED_HC_VERSION, Ovis $PINNED_OVIS_VERSION)? [Y/n] " breply
      breply="${breply:-Y}"
      [[ "$breply" =~ ^[Yy]$ ]] && DO_INSTALL_BASES=1
    else
      print_missing_bases_help
      exit 1
    fi
    if [[ "$DO_INSTALL_BASES" -ne 1 ]]; then
      print_missing_bases_help
      exit 1
    fi
    for b in "${MISSING_BASES[@]}"; do
      if [[ "$b" == "hc" ]]; then
        install_pinned_hc
        HC_BIN_FOUND="$(find_hc_bin || true)"
      elif [[ "$b" == "ovis-server" ]]; then
        install_pinned_ovis
        OVIS_BIN_FOUND="$(find_ovis_bin || true)"
      fi
    done
  fi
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
fi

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
CODINGHUB_NODE_BIN="\${CODINGHUB_NODE_BIN:-$NODE_BIN}"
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

if [[ "$SKIP_PANEL" -eq 0 && -n "$PANEL_BIN_SRC" && -x "$PANEL_BIN_SRC" ]]; then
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

cat > "$BIN_DIR/codinghub-start" <<EOF
#!/usr/bin/env bash
set -euo pipefail
export INITIALIZER_PORT="\${INITIALIZER_PORT:-$PORT}"
export CODINGHUB_NODE_BIN="\${CODINGHUB_NODE_BIN:-$NODE_BIN}"
export CODINGHUB_BIN_DIR="\${CODINGHUB_BIN_DIR:-$BIN_DIR}"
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

  NODE_BIN_DIR="$(dirname "$NODE_BIN")"
  HC_BIN_DIR="${HC_BIN_FOUND:+$(dirname "$HC_BIN_FOUND")}"
  SERVICE_PATH="$(build_service_path "$DEPLOY_ROOT/shims" "$BIN_DIR" "$HOME/.local/bin" "$NODE_BIN_DIR" ${HC_BIN_DIR:+"$HC_BIN_DIR"})"
  cat > "$SYSTEMD_USER_DIR/codinghub.service" <<EOF
[Unit]
Description=CodingHub unified service (:$PORT)
After=network-online.target ovis.service
Wants=ovis.service

[Service]
Type=simple
WorkingDirectory=$DEPLOY_ROOT/initializer
Environment=HOME=$HOME
Environment=PATH=$SERVICE_PATH
Environment=INITIALIZER_PORT=$PORT
Environment=CODINGHUB_WEB_DIST_DIR=$DEPLOY_ROOT/web/dist
Environment=CODINGHUB_PORTAL_AUTH_SCOPE=web
ExecStart=$NODE_BIN $DEPLOY_ROOT/initializer/src/server.mjs
Restart=on-failure
RestartSec=3
StandardOutput=append:$DEPLOY_ROOT/initializer/logs/server.log
StandardError=append:$DEPLOY_ROOT/initializer/logs/server.log

[Install]
WantedBy=default.target
EOF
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
ExecStart=$OVIS_BIN_FOUND serve
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
EOF
  fi
  if [[ "$SKIP_RUNTIME_CHECKS" -eq 0 && "$SKIP_SYSTEMD" != "1" ]]; then
    systemctl --user daemon-reload
    SYSTEMD_DAEMON_RELOADED=1
    if [[ -f "$SYSTEMD_USER_DIR/ovis.service" ]]; then
      systemctl --user enable ovis.service >/dev/null 2>&1 || true
    fi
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
  NODE_BIN_DIR="$(dirname "$NODE_BIN")"
  HC_BIN_DIR="${HC_BIN_FOUND:+$(dirname "$HC_BIN_FOUND")}"
  SERVICE_PATH="$(build_service_path "$DEPLOY_ROOT/shims" "$BIN_DIR" "$HOME/.local/bin" "$NODE_BIN_DIR" ${HC_BIN_DIR:+"$HC_BIN_DIR"})"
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
  echo "[Self-Check] Verifying CodingHub :$PORT, unified UI, hc, and Ovis :7317..."
  health_json="$(curl -sf "http://127.0.0.1:$PORT/_portal/health" || true)"
  if ! echo "$health_json" | grep -q '"ok":true' || ! echo "$health_json" | grep -q '"webDistActive":true'; then
    echo "error: self-check failed — CodingHub :$PORT/_portal/health did not report ok+webDistActive (got: ${health_json:-empty})" >&2
    exit 1
  fi
  root_html="$(curl -sf "http://127.0.0.1:$PORT/" || true)"
  if ! echo "$root_html" | grep -qi '<!doctype html\|<html'; then
    echo "error: self-check failed — CodingHub :$PORT/ did not return unified HTML UI" >&2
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
  if ! curl -sf "http://127.0.0.1:7317/api/health" >/dev/null 2>&1; then
    echo "error: self-check failed — Ovis backend on http://127.0.0.1:7317/api/health is not reachable" >&2
    exit 1
  fi
  echo "  [OK] Self-check passed (CodingHub :$PORT + unified UI + hc + Ovis 127.0.0.1:7317)"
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
