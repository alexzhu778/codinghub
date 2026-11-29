# Agent Panel (`agent-panel`)

A clean, single-binary, pure-Web control plane for multi-AI-Agent authentication vaulting, atomic default-profile switching, on-demand quota monitoring, structured direct API presets, shallow-isolated multi-instance launching, history session resuming, and in-place shell account switching via `herdr-core` (`hc`).

> 中文说明请见 [README.zh-CN.md](README.zh-CN.md) · 变更日志见 [CHANGELOG.md](CHANGELOG.md)

## Hard Design Principles
- **Zero AI Inference Reverse Proxy**: All API presets write directly to native CLI configuration files or isolated process environments — never proxying inference traffic.
- **Zero Background Quota Polling / Zero Wakeup Tasks**: Quota queries and endpoint probes are 100% manual and on-demand (`setInterval` = 0 in frontend).
- **Zero Ads / Zero Affiliate Links / Zero Telemetry**: All secrets and OAuth tokens are encrypted locally in `~/.agent-panel/agent_panel.db` using **AES-256-GCM** (`0600` master key).

## Supported 12 AI Agent Platforms
- **Antigravity (`agy`)**, **Claude Code (`claude`)**, **Codex CLI (`codex`)**, **Gemini CLI (`gemini`)**
- **GitHub Copilot (`copilot`)**, **Grok CLI (`grok`)**, **Kimi CLI (`kimi`)**, **Devin CLI (`devin`)**
- **Muse Code (`muse`)**, **Pi (`pi`)**, **Oh My Pi (`omp`)**, **OpenCode (`opencode`)**

## D-017 Zero-Copy Account Directories (Single & Multi-Account Modes)

`Antigravity` / `Claude` / `Codex` / `Kimi` / `Grok` uniformly adopt the single compliant integration path:

- **Zero token ingestion**: the panel never copies, pastes, or proxies any OAuth credential / refresh token into its vault;
- **Official CLI login with self-managed renewal**: login and token renewal are always handled by the original CLI's official flow (the panel no longer issues OAuth or refreshes tokens on the CLI's behalf);
- **Thin-shim zero-copy switching**: thin shims under `~/.local/share/codinghub/shims/` (`agy` / `claude` / `codex` / `kimi` / `grok`) switch accounts via pointer files with zero copying — the real binaries are never duplicated and credentials are never rewritten;
- **Soft-link sharing of non-sensitive files**: sessions, history, skills, and other non-sensitive files are soft-link shared via the hot-updatable per-account manifest whitelist; core auth entries (credentials / tokens / device IDs) are always isolated and never soft-linked.

Account creation modes and single / multi-account combinations:

- **Bind host primary account (`host_default`)**: binds the host's native CLI directory (e.g. `~/.kimi-code`, `~/.claude`) directly — no migration, no re-login; ideal for single-account use and as the first primary account in multi-account setups;
- **Create isolated secondary account (`isolated`)**: creates a physically isolated directory under `~/.agent-panel/`; credentials and configs never cross-contaminate;
- **Single vs multi-account combinations**: single = 1 "bind host primary" account; multi = **"1 host primary + N isolated secondaries"** or **"all N isolated secondaries"** — start with the primary alone, then append isolated secondaries in place at any time to upgrade to multi-account seamlessly, without redoing the primary.

> Third-party `ApiKey` preset cards are unaffected by the five platforms' zero-copy official accounts; non-D-017 platforms keep their existing login / import flows unchanged; legacy credential cards already in the vault can still be viewed and deleted as usual.

## D-018 Antigravity Private tmux 4-Tier Quota Monitor Tree (Hot-Reload Roster + Single Watchdog)

Antigravity on-demand quota monitoring runs inside a CodingHub-private single `tmux` cluster organized as a 4-tier tree (zero-network / zero-OAuth-refresh red lines unchanged; automatic first-run theme onboarding skip fully retained):

- **`-L codinghub` (private session cluster)**: all quota monitoring shares one private socket `tmux -L codinghub` (prefers `AGENT_PANEL_TMUX_SOCKET`, falls back to legacy `AGENT_PANEL_AGY_TMUX_SOCKET` for test isolation); before any window/pane creation the daemon runs a clean `start-server \; set-option -s exit-empty off`, so the tmux server's `/proc/<pid>/cmdline` never contains any account directory and deleted accounts release their directories immediately via the `/proc` liveness check;
- **`session=quota` (function tier)**: dedicated to session quota queries;
- **`window=agy` (agent tier)**: i.e. `quota:agy`, distinguishing agents;
- **account `pane` (account tier)**: each logged-in account owns one dedicated pane (`%n`) precisely bound via the native tmux pane user option `@codinghub_account=<id8>`; the window is pinned to `window-size manual` + `even-vertical` with dynamic height so **every pane stays a constant `200×40` with zero line wrapping**.

Watchdog and card-deletion safety:

- **Hot-reload roster, single watchdog**: exactly one `agent-panel` background watchdog coroutine hot-reads `~/.agent-panel/tmux-quota-roster.json` (`0600` atomic writes, account metadata only — zero credentials / zero emails) every pass, no monitor restarts required; if a pane of an `enabled: true` account is accidentally closed or crashes, the next pass re-spawns it in place; hot-editing the JSON to `enabled: false` pauses auto-respawn for that account;
- **Pane-level precise removal**: card deletion never runs `kill-server`; it resolves the exact pane ID via `@codinghub_account=<id8>` and executes `tmux -L codinghub kill-pane -t %n`, leaving all other account panes in the same window untouched;
- **Race-free 4-step card deletion**: ① remove the account from `tmux-quota-roster.json` first (prevents watchdog race re-spawn) → ② precise `kill-pane` → ③ `/proc` live-process occupancy check → ④ delete the account directory and DB record.

## Key Capabilities
- **Encrypted Auth Vault & Atomic Switching**: D-017 zero-copy account directories for `Antigravity` / `Claude` / `Codex` / `Kimi` / `Grok` (bind host primary / isolated secondary, zero token ingestion); legacy OAuth & live-snapshot import retained only for non-zero-copy platforms (e.g. GitHub Device Flow); GNOME Keyring read/write with non-blocking locked fallback; automatic pre-switch backup & one-click rollback.
- **Structured API Presets**: Built-in quick-fill templates (DeepSeek, Zhipu GLM, Moonshot Kimi, OpenAI, plus 9 extended providers), per-agent model slots/protocols, live masked config preview, cross-agent preset cloning, and manual read-only `GET /models` endpoint probing.
- **Shallow-Isolated Multi-Instance & Session Control**:
  - Real-time `xterm.js` WebSocket terminal bridged to `herdr-core` Framed `terminal.attach`.
  - Shallow isolation shares host conversation history & developer toolchains (`.cargo`, `.rustup`, `.gitconfig`, `.ssh`, `.local/bin`, etc.) via symlinks while isolating auth files.
  - History session discovery (`Antigravity`, `Claude Code`, `Codex CLI`, `Kimi CLI`), resume with chosen profile, in-place shell account switching (preserving Ovis/herdr terminal address & labels), and `multi_cli` active project registry tagging (`~/.config/multi-cli/projects.json`).

## Build from Source

Prerequisites: Rust (`rustc` / `cargo` >= 1.80) and Node.js (>= 20).

```bash
# 1. Build embedded frontend bundle
cd web
npm install
npm run build

# 2. Build single Rust release binary
cd ..
touch src/api/mod.rs
cargo test
cargo build --release

# 3. Optional: install locally
install -Dm755 target/release/agent-panel ~/.local/bin/agent-panel
```

## Running & Access Control

By default, `agent-panel` binds `0.0.0.0:7890` with LAN IP CIDR allowlist protection (`127.0.0.0/8`, `::1/128`, `192.168.0.0/16`) and no mandatory Bearer Token (for frictionless LAN usage and embedding into `multi_cli` / `initializer`).

```bash
# Default start (LAN CIDR allowlist)
agent-panel

# Optional Bearer Token authentication
agent-panel --token "CHANGE_ME_STRONG_TOKEN"

# Custom CIDR allowlist
agent-panel --allow-cidr "127.0.0.0/8,192.168.10.0/24"
```

### systemd User Service Template
See [`deploy/agent-panel.service`](deploy/agent-panel.service):

```bash
install -Dm755 target/release/agent-panel ~/.local/bin/agent-panel
mkdir -p ~/.config/systemd/user
cp deploy/agent-panel.service ~/.config/systemd/user/agent-panel.service
systemctl --user daemon-reload
systemctl --user enable --now agent-panel.service
```

## Release Packaging

Use the automated release script (runs gate checks, builds, archives via `git archive`, and generates `SHA256SUMS.txt`):

```bash
./packaging/build-release.sh
```

## License

MIT — see [LICENSE](LICENSE).
