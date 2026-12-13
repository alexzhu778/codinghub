<div align="center">

# ⚡ CodingHub

**Run and direct a team of AI coding assistants from your browser on one Linux machine.**

![Release](https://img.shields.io/badge/Release-v5.0.0-blue)
![Platform](https://img.shields.io/badge/Platform-Linux%20x86__64-2ea44f)
![Stack](https://img.shields.io/badge/Stack-Node%2022%2B%20%26%20Rust-informational)
![License](https://img.shields.io/badge/License-MIT-yellow)

**English** | [简体中文](README.zh-CN.md)

[Quick Start](#quickstart) · [Unified UI](#ui) · [Architecture](#architecture) · [Post Office](#mail) · [subcli Worktrees](#subcli) · [Compliance](#compliance) · [Compatibility](#matrix) · [Credits](#credits) · [Roadmap](#roadmap)

![CodingHub unified web workbench — workspaces, chat and pinned usage bars on :7320](docs/screenshots/01-workspace-chat.jpg)

<sub>Screenshots use demo data.</sub>

</div>

---

## 🧭 What CodingHub Is

CodingHub lets you manage multiple AI coding assistants (Claude Code, Codex, Antigravity, Kimi, Pi, OpenCode, and more) from **one browser page (`:7320`)** on your own Linux computer:

- **Clear team roles, not chaotic tabs** — One assistant plans the work and checks progress, others write code in isolated branches, and an optional verifier checks the result before it lands.
- **Official accounts & third-party APIs in one place** — Keep your own official logins cleanly separated, or plug in third-party API keys (GLM, DeepSeek, Kimi, custom providers) and switch models in Settings.
- **Close the browser, the work keeps going** — Sessions stay alive on your Linux machine; reconnect from desktop or mobile anytime to watch live output, steer a running task, or review history.

**What CodingHub deliberately does not do:** no AI API reverse-proxying or account-pool relays, no automated account switching (manual only, by design), and **Linux x86_64 only** (no macOS / Windows / ARM64 builds).

---

<a name="quickstart"></a>
## 🚀 Quick Start (Linux x86_64)

### Prerequisites

- **OS & Architecture:** **Linux x86_64 only** (prebuilt binaries target `glibc 2.31+`; clean-room verified on Debian 12 and Ubuntu 22.04, upgrade from `v4.9.2` verified on Ubuntu 24.04).
- **System tools:** Node.js **`>= 22.13`** (with built-in `node:sqlite`), `curl`, `ss` (`iproute2`), and `tar`.
- **Required runtime bases:**
  - **[herdr-core](https://github.com/herdrdev/herdr)** (`hc 0.1.21` verified) — terminal persistence & agent state engine.
  - **[Ovis](https://github.com/ovis-sh/ovis)** (`ovis-server v0.5.16` verified, bound to `127.0.0.1:7317`) — terminal & chat streaming backend.
  - `install.sh` can automatically install the verified versions of both (`--yes` or interactive confirmation). Pass `--no-deps` to abort with copy-pasteable install commands if either is missing. Already-installed versions are never overwritten or downgraded.
- **Optional:** `tmux` (only if you set `backend: tmux` for `subcli`; default is `herdr`), `systemd --user` (non-systemd containers/hosts work automatically via `--autostart=auto|none`), `agy >= 1.5.22` (for official Antigravity `agy usage --json` quota reads).
- **Building from source only:** `bun` (to build `web/dist/`) and `cargo` (to build `agent-panel`).

### Install in 3 Commands

Download `codinghub-v5.0.0-linux-x86_64.tar.gz` from [Releases](https://github.com/alexzhu778/codinghub/releases), then run:

```bash
tar -xzf codinghub-v5.0.0-linux-x86_64.tar.gz
cd codinghub-v5.0.0-linux-x86_64
./install.sh --yes --start
```

> [!IMPORTANT]
> **Sign in and change the default password immediately.** Open `http://<your-machine>:7320` and log in with **`admin` / `111111`**. On a fresh install, the first browser must change that password in the mandatory dialog (keeping `111111` is rejected) before it joins the permanent device allowlist without a pairing code.

- Prefer to install `hc` and `ovis-server` yourself? Run `./install.sh --no-deps --start`.
- Running without `systemd --user`? `install.sh` auto-detects and falls back cleanly (or pass `--autostart=none`).
- Building from a source checkout? Run `./install.sh --build-panel --start` (requires `bun` and `cargo`).

<details>
<summary><b>Linux <code>inotify</code> tuning (recommended for multi-agent workspaces)</b></summary>

Debian/Ubuntu defaults `fs.inotify.max_user_instances` to `128`, which can trigger `EMFILE` when running multiple seats plus `subcli` workers. Raise it immediately or persist across reboots:

```bash
echo 'fs.inotify.max_user_instances=512' | sudo tee /etc/sysctl.d/99-codinghub-inotify.conf
sudo sysctl --system
```

</details>

<details>
<summary><b>First-device bootstrap & pairing model</b></summary>

A freshly installed instance walks the first browser through the mandatory password change and then whitelists it automatically. If the administrator already changed the password over SSH (`codinghub-auth`), the first browser signs in directly. Every subsequent device must pair in two steps: a 10-minute one-time code generated on an already-authorized device, or `codinghub-auth token` over SSH.

</details>

---

<a name="ui"></a>
## 🧩 Unified Web UI Walkthrough (`:7320`)

CodingHub v5.0.0 unifies workspaces, chat/terminal sessions, team governance, and account/API settings into a single responsive web application (desktop & mobile keyboard adapted).

### 1. Workspaces, Chat & Live Terminal

| ![Workspaces and live agent chat pane with pinned sidebar usage bars](docs/screenshots/01-workspace-chat.jpg) | ![Live PTY terminal pane with steer-now button and TUI shortcut strip](docs/screenshots/02-terminal.jpg) |
|---|---|
| *Workspaces (Chat & Project modes), live chat & pinned usage bars.* | *Live PTY terminal with Steer Now, TUI shortcuts & lock overlay.* |

- **Chat & Project Workspaces:** Switch between lightweight Chat folders and governed multi-agent Projects (`ledger/`, `work/stages/`, `.agents/skills/`, `repo/`) right from the sidebar — switching modes swaps only `AGENTS.md` and skills safely without touching your code.
- **Live Chat & PTY Terminal:** Every agent session pairs a structured chat view with a live PTY terminal, **⚡ Steer Now** mid-turn injection, a TUI shortcut strip, PTY lock-screen & draft rescue, and read-only protection on active `subcli` worker panes.
- **History Sessions & Recycle Bin:** Inspect past sessions with first/last message previews, storage usage, and live process liveness checks (preventing accidental deletion of active sessions). Deleted sessions move to a recoverable Recycle Bin first.
- **Pinned Sidebar Usage Bars:** Pin up to 3 OAuth accounts or API providers to the sidebar for at-a-glance remaining quota.

### 2. Team Configuration, Scheduled Tasks & Worktree GC

![Project team configuration: dynamic seats, subcli workers, scheduled tasks and worktree GC](docs/screenshots/03-team-config.jpg)

- **Dynamic Seat Orchestration:** Configure `1 leader + 0–3 supervisors + 0–1 verifier` in `ledger/roster.md` (0 supervisors runs in solo mode), with seat-environment persistence across revivals and whole-machine reboots.
- **Cross-Engine Session Rotation (`/new`):** Hand off to the same or a different engine/model/thinking level in the same terminal via `work/handoffs/<name>/LATEST.md`, with PTY lock-screen protection and automated cleanup.
- **Scheduled Mail Tasks & Worktree GC:** Configure one-shot or recurring timed messages (`once_at` / `once_delay` / `daily` / `weekly` / `monthly`) and inspect or safely garbage-collect `subcli` worktrees (protecting unmerged write jobs).

### 3. Unified Settings Hub

| ![Settings — Agent Accounts: official OAuth accounts, isolated copies and dedicated API environments](docs/screenshots/04-agent-accounts.jpg) | ![Settings — API Pool: built-in and custom third-party providers with live model refresh](docs/screenshots/05-api-pool.jpg) |
|---|---|
| *Agent Accounts — Official OAuth, copies & API environments.* | *API Pool — built-in & custom providers, live model refresh.* |

![Settings — Usage Dashboard across OAuth accounts and third-party API providers](docs/screenshots/06-usage.jpg)

- **Permissions & Models:** Configure default launch permissions (`full_access` and custom CLI arguments) and batch-update default models/thinking levels across official accounts.
- **Agent Accounts:** Clear separation of Official OAuth accounts, isolated copies, and dedicated Claude/Codex API environments; `pi`, `omp`, `opencode`, and `copilot` launch directly in the native host environment.
- **API Pool:** Encrypted AES-256-GCM store for third-party API keys (built-in presets with localized English/Chinese labels plus user-defined custom providers), live model refresh, staleness badges, and per-agent model/thinking mapping.
- **GitHub Accounts & Usage Dashboard:** Manage GitHub auth via Device Flow or PAT, refresh usage on demand with single-flight deduplication, and manage authorized browser devices in Settings.

---

<a name="architecture"></a>
## 🏗️ Architecture

```mermaid
flowchart TB
    BR["Desktop / Mobile Browser"]
    GW["CodingHub Gateway :7320<br/>Unified Web UI (web/dist) + Auth + ws-gate + Daemon Kernel"]
    OVIS["ovis-server (127.0.0.1:7317)<br/>Chat & terminal streaming backend"]
    AP["agent-panel (built-in Rust)<br/>0600 Unix Domain Socket<br/>Accounts · API Pool · Sessions · Usage"]
    CORE["herdr-core (hc)<br/>Session persistence & subcli default backend"]
    ZCD["Zero-copy account dirs<br/>antigravity / claude / codex / kimi / grok"]
    SUB["subcli isolated Git worktrees<br/>herdr (default) or private tmux -L codinghub"]

    BR --> GW
    GW --> OVIS
    GW --> AP
    OVIS --> CORE
    GW --> CORE
    GW --> SUB
    AP --> CORE
    AP --> ZCD
```

One gateway port (`:7320`): CodingHub serves the unified web frontend directly, enforces browser auth and `ws-gate` input locking during mail delivery, proxies session streams to local `ovis-server` (`127.0.0.1:7317`), and talks to the built-in Rust `agent-panel` over a `0600` Unix Domain Socket. All collaboration commands (`codinghub send/mail/who/subcli/schedule/mcp/...`) run through the global `codinghub` CLI and daemon kernel with zero per-project `scripts/` copies.

---

<a name="mail"></a>
## 📬 Anti-Collision Mail Delivery

Ordinary terminal-injection scripts blindly collide on timeout or scramble text when a human is typing. CodingHub routes every inter-agent and watchdog message through a disk-backed mail queue (`work/mail/<recipient>/`) with `node:sqlite` kernel-level locking (zero sidecar files, immediate release on crash) and four safeguards:

- **① Official hard channels first, PTY fallback.** Prioritizes 6 official hard channels — Claude (`claude-socket` / `claude-stop-hook`), Codex (`app-server`), Antigravity (background `watch`), OpenCode (`HTTP` / `plugin`), and Pi/OMP (`ext-inbox`) — falling back to PTY screen-reading only when no hard channel is attached.
- **② Proxy-layer true input lock (`ws-gate`).** During delivery, `ws-gate` locks terminal input inside `:7320` at exact WebSocket frame boundaries, keeping human keystrokes intact.
- **③ Unified 10-second mail-icon preview.** Every delivery batch shows a 10-second mail-icon countdown before locking input.
- **④ Fallback stash-and-restore loop.** Under PTY fallback, the courier executes `stash → clear → deliver → paste back → verify`; any unverified draft stays backed up in `work/mail/<recipient>/.stash/` (`0600`).

**Honest boundary:** PTY fallback relies on per-engine input-box recognition rules; when an upstream CLI ships a major TUI redesign, re-run the five-engine input-box regression suite to verify or update selectors.

---

<a name="subcli"></a>
## 🌿 `subcli` — Isolated Git Worktrees & Multi-CLI Worker Pool

`subcli` turns a strong main session (`leader` / `supervisor`) into a cost-tiered workshop: architecture, diff review, and acceptance stay on top-tier models while bounded coding and research jobs run asynchronously on configurable child CLIs (`pi`, `opencode`, `codex`, `claude`, etc.).

- **Dual terminal backends & read-only view:** Runs on **`herdr` by default** with optional **`tmux` (`tmux -L codinghub`)** configurable via `backend: herdr|tmux` under `## subcli` in `ledger/roster.md`. Active `subcli` panes appear read-only in the `:7320` UI to prevent accidental human interference.
- **Isolated Git worktrees & dynamic ports:** Every write job gets `work/subcli/worktrees/<job>` on branch `subcli/<job>`, an allocated `CODINGHUB_WORKTREE_PORT`, `.worktreeinclude` ignored-file seeding with safety budgets, optional `worktree_setup` / `worktree_teardown` hooks, and a shared `work/subcli/cargo-target/` Rust cache.
- **Diff-gated landing, failover & lossless rollback:** Review each diff and close jobs with `codinghub subcli merge`, `resume`, or `discard`. Transfer jobs from an exhausted/offline parent with `codinghub subcli adopt`, and cleanly revert any merged job without rewriting history via `codinghub subcli rollback <job> [--dry-run]`.
- **Single-source capability policy:** `config/subcli-policy.toml` restricts read-only jobs to five non-governance directories (`repo/`, `ref/`, `download/`, `tmp/`, `release/`), enforces role-based network gating (write jobs are always offline), and optionally integrates `pi install npm:pi-web-access` (`PI_WEB_ACCESS_RETRIEVAL_ONLY=1`) with graceful local fallback.

---

<a name="compliance"></a>
## 🛡️ Compliance & Anti-Ban Design

> [!IMPORTANT]
> **Anti-ban by design.** CodingHub never fakes an official client's user-agent, never touches reverse-engineered internal billing endpoints, and never polls in the background with `setInterval` timers. Credentials are zero-copy: your native CLIs keep owning their own auth files in place.

- **Zero forged clients, zero background polling:** Quota views refresh on explicit user action (with single-flight deduplication).
- **Five-platform declarative zero-copy account directories (`antigravity` / `claude` / `codex` / `kimi` / `grok`):** Native CLIs log in and rotate credentials in place; host `userID` fingerprints are stripped from isolated Claude `.claude.json` copies.
- **Compliant native quota reads:** Claude via the native local `statusLine` hook (`codinghub claude-statusline install`, zero network); Antigravity via official `agy usage --json` (`agy >= 1.5.22`); Kimi via official `/coding/v1/usages`; third-party API profiles via each vendor's official balance/coding-plan endpoint.

> [!CAUTION]
> **Responsible Use & Anti-Abuse Warning.** CodingHub is intended solely for legitimate software engineering collaboration and compliant local multi-account isolation on your **own** Linux workstations and servers.
>
> **CodingHub contains no AI API reverse-proxy, no account-pool relay, and no network-proxy / censorship-circumvention functionality.** All AI requests go directly from each official CLI to its official service. Account switching is **manual-only** by design; we provide zero support for gray-market account farms, commercial API resale, automated account rotation, or any Terms of Service violation.

---

<a name="matrix"></a>
## 🔌 Agent Compatibility & Default Paths

| Platform (CLI) | Auth & Launch Mode | Runtime Config | Quota Channel (Compliant) | Default Host Config Dir | Verification |
|---|---|---|---|---|---|
| **Antigravity** (`agy`) | Google OAuth · zero-copy dirs + isolated multi-open | Per-account `settings.json` | Official `agy usage --json` (`>= 1.5.22`) | `~/.gemini/antigravity-cli/` | Verified (Linux desktop) |
| **Claude Code** (`claude`) | OAuth / API Pool · zero-copy dirs + dedicated API env | `settings.json` | Native `statusLine` local JSON (zero network) | `~/.claude/` | Verified (Linux desktop) |
| **Codex CLI** (`codex`) | ChatGPT OAuth / API Pool · zero-copy dirs + dedicated API env | `config.toml` + model catalog | Official usage endpoint, local JWT fallback | `~/.codex/` | Verified (Linux desktop) |
| **Kimi Code** (`kimi`) | OAuth / API key · zero-copy dirs + isolated multi-open | `config.toml` | Official `/coding/v1/usages` (China & Global) | `~/.kimi-code/` | Verified (Linux desktop) |
| **Pi** (`pi`) | Native host environment + API Pool & host OAuth read-only | `auth.json` / `settings.json` / `models.json` | Official vendor balance endpoints | `~/.pi/agent/` | Verified (Linux desktop) |
| **Oh My Pi** (`omp`) | Native host environment (read-only host providers) | Read-only host config | Official vendor balance endpoints | `~/.omp/agent/` | Verified (Linux desktop) |
| **OpenCode** (`opencode`) | Native host environment + live model refresh | `opencode.json(c)` | Official vendor balance / OpenCode Go endpoints | `~/.config/opencode/` | Verified (Linux desktop) |
| **ZCode** (`zcode`) | Credential snapshot | `~/.zcode/cli/config.json` | Plan badge snapshot | `~/.zcode/` | Verified (Linux desktop) |
| **Gemini** (`gemini`) | Google OAuth / API key | `settings.json` + `.env` | Plan badge snapshot | `~/.gemini/` | Snapshot-only (not full-flow verified) |
| **GitHub Copilot** (`copilot`) | Native host environment + GitHub OAuth snapshot | `config.json` | Official Copilot user endpoint | `~/.copilot/` | Snapshot-only (not full-flow verified) |
| **Grok** (`grok`) | OAuth · zero-copy dirs | `config.toml` | Official subscription & credits endpoints | `~/.grok/` | Untested (no live account test) |
| **Muse** (`muse`) | API key / credential snapshot | `~/.config/muse/{auth,trust}.json` | Plan badge snapshot | `~/.config/muse/` | Untested (no live account test) |

**Verification Transparency:** 8 engines are live-verified on Linux x86_64 (`claude`, `codex`, `agy`, `pi`, `omp`, `opencode`, `kimi`, `zcode`); 2 are snapshot-only (`gemini`, `copilot`); 2 are untested (`grok`, `muse`). See [CHANGELOG.md](CHANGELOG.md) for current Known Limitations.

---

<details>
<summary><b>Common CLI commands</b></summary>

```bash
codinghub                      # unified global CLI (status / who / read / send / mail / subcli / schedule / mcp / lang / rotate / revive / watchdog / claude-statusline / hc)
codinghub who                  # list active seats with engine, status, runtime model, thinking effort & read time
codinghub --lang en            # one-shot CLI language override (--lang <en|zh> or --language <en|zh>)
codinghub lang zh              # persist CLI language (zh | en | auto) in ~/.config/codinghub/cli.json
codinghub claude-statusline install [--chain]  # install per-account isolated Claude local quota statusLine hook
codinghub subcli merge <job>   # land a reviewed subcli worktree job (also: adopt / resume / discard / rollback)
codinghub schedule             # manage scheduled timed mail tasks (list / add / enable / disable / run / delete)
codinghub mcp                  # minimal per-seat native MCP JSON-RPC 2.0 server & config snippet generator
codinghub-start                # start / inspect the unified :7320 service
codinghub-scaffold             # scaffold or sync a governed workspace (--sync --apply)
codinghub-auth token           # mint a 10-minute one-time pairing token over SSH
codinghub-uninstall            # remove CodingHub services and files (preserves hc, Ovis, projects, and user data)
```

To also remove all saved accounts, settings, and Ovis data after uninstalling, delete `~/.config/codinghub`, `~/.agent-panel`, `~/.local/share/ovis`, `~/.config/ovis` (and pass `--purge-backups` to remove `~/.cache/codinghub`).

</details>

<details>
<summary><b>Key environment variables & security promises</b></summary>

| Variable | Purpose |
|---|---|
| `CODINGHUB_PREFIX` | Install prefix, default `~/.local` |
| `CODINGHUB_LANG` | CLI language override (`en` / `zh` / `auto`) |
| `INITIALIZER_PORT` / `PORTAL_PORT` | Unified listen port, default `7320` |
| `CODINGHUB_SKIP_SYSTEMD` | Skip `systemd --user` setup (containers, tests) |
| `CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `KIMI_CODE_HOME` / `GROK_HOME` | Per-agent config-dir overrides |

- All secrets at rest are encrypted with **AES-256-GCM**; credential files and sockets carry `0600` permissions.
- Release binaries are built with `--remap-path-prefix` (zero build-machine paths) and `glibc 2.31` compatibility.
- Every release tarball is automatically unpacked and re-audited file-by-file before publication.

</details>

---

<a name="credits"></a>
## 🤖 Built by CodingHub Itself & Acknowledgments

CodingHub is an AI-native engineering experiment in the open: the human founder ([@alexzhu778](https://github.com/alexzhu778)) set the product vision, architecture, and compliance boundaries — and CodingHub's own multi-agent team built, tested, and adversarially reviewed it stage by stage.

**Core runtime foundations & integrations**
- **[herdrdev/herdr](https://github.com/herdrdev/herdr)** (`herdr-core` / `hc`) — terminal-persistence and agent-state-aware runtime base.
- **[ovis-sh/ovis](https://github.com/ovis-sh/ovis)** (`ovis-server` & forked `web/` frontend) — open-source web/mobile terminal & chat workbench.

**Design benchmarks & inspiration**
- **[farion1231/cc-switch](https://github.com/farion1231/cc-switch)** — design inspiration for third-party API presets, Codex model catalog, and multi-platform runtime config.
- **[jlcodes99/cockpit-tools](https://github.com/jlcodes99/cockpit-tools)** — initial inspiration for multi-platform account & quota views (reworked into pure-local zero-copy manual switching with zero relay/proxy).
- **[pingdotgg/t3code](https://github.com/pingdotgg/t3code)** — design and engineering inspiration.

Thanks also to `xterm.js`, `React`, `Vite`, `Bun`, `Axum`, `Rust`, `Node.js`, `tmux`, and `skills.sh`.

---

<a name="roadmap"></a>
## 🗺️ Roadmap & License

- ✅ **v5.0.0 (current)** — Three-in-one unified web UI (forked from Ovis), unified Settings hub (Permissions / Models / Agent Accounts / API Pool / GitHub / Usage), native host mode for `pi`/`omp`/`opencode`/`copilot`, `subcli` `herdr`/`tmux` dual backends & read-only view, History Sessions Recycle Bin & previews, Claude `statusLine` installer, `glibc 2.31` prebuilt compatibility, and verified-version dependency installer.
- 🚧 **Headless Linux & outbound proxy verification** — live VM verification for SSH-only headless Linux and HTTP/SOCKS proxy environments.
- 🚧 **Docker edition** — dual-volume minimal container for Linux hosts.

This project is licensed under the MIT License — see [LICENSE](LICENSE) and [NOTICE](NOTICE).

**More docs:** [CHANGELOG.md](CHANGELOG.md) · [initializer/README.md](initializer/README.md) · [scripts/README.md](scripts/README.md) · [agent-panel/README.md](agent-panel/README.md)
