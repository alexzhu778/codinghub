<div align="center">

# ⚡ CodingHub

**The Linux-native command deck for multi-AI-agent engineering — with a zero-copy control plane for every coding account you run.**

![Release](https://img.shields.io/badge/Release-v4.9.2-blue)
![Platform](https://img.shields.io/badge/Platform-Linux%20Native-2ea44f)
![Docker](https://img.shields.io/badge/Docker-Planned-orange)
![Stack](https://img.shields.io/badge/Stack-Node%2022%2B%20%26%20Rust-informational)
![License](https://img.shields.io/badge/License-MIT-yellow)

**English** | [简体中文](README.zh-CN.md)

[Why](#features) · [Panels & Walkthrough](#panels) · [Architecture](#architecture) · [Post Office](#mail) · [subcli Worktrees](#subcli) · [Compliance](#compliance) · [Compatibility](#matrix) · [Quick Start](#quickstart) · [Credits](#credits) · [Acknowledgments](#acknowledgments) · [Roadmap](#roadmap)

![CodingHub single-port portal — the Ovis panel with chat and terminal workspaces side by side](docs/screenshots/01-ovis-workspace.jpg)

</div>

---

<a name="features"></a>
## 🧭 Why CodingHub & Core Features

- **📬 Anti-Collision Post Office with 6 official hard channels.** Every inter-agent and watchdog message is queued on disk (`work/mail/<recipient>/`) and delivered through the best available official hard channel — Claude (`claude-socket` / `claude-stop-hook`), Codex (`app-server`), Antigravity (background `watch`), OpenCode (`HTTP` / `plugin`), and Pi/OMP (`ext-inbox`) — falling back to PTY screen-reading only when no hard channel is attached. The `ws-gate` proxy layer takes a true input lock, a unified 10-second mail-icon preview announces every batch, the complete `stash → clear → deliver → paste back → verify` loop protects unsent drafts, and atomic `C###` claim numbering with typed collaboration protocols prevents duplicate IDs and cross-role impersonation.
- **🌿 `subcli` — isolated Git worktrees & multi-CLI worker pool.** The strongest main session (`leader` / `supervisor`) keeps architecture, diff review and evidence work, while bounded implementation and reconnaissance jobs are sliced by file boundary into asynchronous waves and dispatched to configurable heterogeneous child CLIs (such as `pi`, `opencode`, `codex`, `claude`). Every write job gets its own `work/subcli/worktrees/<job>` checkout on branch `subcli/<job>`, a private `tmux -L codinghub` pane, front-end dependencies seeded from `worktree_seed`, and a shared `work/subcli/cargo-target/` Rust cache — parallel waves never contaminate the main tree. The leader reviews each `git diff` and closes jobs one at a time with `merge` / `resume` / `discard`, and can `adopt` a job whose parent exhausted its quota or went offline.
- **One port, three panels.** A single unified gateway on `:7320` serves everything: the **Ovis Panel** (a replaceable chat & terminal shell for your agent sessions), the **Project Panel** at `/_init/` (project governance & multi-agent orchestration), and the built-in Rust **Agent Panel** at `/_panel/` (accounts, sessions & quotas) — the Agent Panel is wired over a `0600` Unix Domain Socket, so zero extra ports are opened.
- **Unified dynamic-seat governance — single skeleton, S/M merged.** One required `leader`, 0–3 dynamic `supervisor` seats and 0–1 optional `verifier` share a single-seat contract with independent adversarial acceptance: the `leader` is the sole designer, sole `ledger/` writer and sole decision outlet to the human; supervisors own `execution` / `submission` records, and a 0-supervisor solo lineup has the `leader` dispatch `subcli` / subagent jobs and maintain `execution.md` directly. Single-skeleton scaffolding creates the governed workspace, the Project Panel edits sparse seat subsets with solo / three-seat-limit hints and upgrades legacy S projects losslessly, a single-writer `ledger/` records every task's fate, 10 declarative TOML files (`config/agents/*.toml`) define engine capabilities, and a systemd watchdog self-heals crashed sessions.
- **Mandatory first-device password change.** A fresh install still signs in with **`admin` / `111111`**, but the first browser must change that password in a mandatory dialog before it can join the permanent whitelist without a pairing code — keeping `111111` is rejected. Administrators who already changed the password over SSH still pass in one step, and existing installs plus every later device keep the usual two-step token pairing.
- **Seat-environment persistence & whole-machine reboot self-healing.** The `## 席位环境` block in `ledger/roster.md` stores each active seat's account directory and engine identity, so revival, relaunch, recycling, watchdog self-heal and panel restarts restore the exact same account. On the host, `agy` uses a single-directory dual-credential backend that recovers automatically even while the desktop keyring is locked and after a whole-machine reboot; isolated `claude` instances resume their original instance directory.
- **Cross-engine Session Rotation (`/new`).** Swap engine, model or thinking level inside the very same terminal: a structured `LATEST.md` handoff package, seamless takeover by the new engine in the original shell, PTY lock-screen & draft rescue, lightweight on-demand archive retrieval, and a `--complete` five-gate cleanup that retires the old session automatically.
- **Five-platform zero-copy accounts & compliant quota reads.** `antigravity` / `claude` / `codex` / `kimi` / `grok` each get an isolated account directory where the native CLI keeps owning its credentials in place — no token replay, no forged clients, no background polling; quota snapshots come only through official channels (the local `statusLine` hook, the official `agy usage --json` CLI for `agy >= 1.5.22` — stale plan-tier cache is no longer reused, the official `/coding/v1/usages` endpoint, and vendor balance endpoints).
- **Bilingual live switching & mobile-friendly.** One `🌐 EN / 中文` toggle flips the portal and all three panels without a refresh; long Agy sessions stream through a chunked reverse proxy past the 64 MiB history wall with cold-attach auto-scroll, and mobile browsers get compact capsule pickers instead of a cramped top bar.

**What CodingHub deliberately does not do:** no AI API reverse-proxying or account-pool relays, no automated or scheduled account switching (manual only, by design), and no macOS / Windows builds — Linux native only.

<a name="panels"></a>
## 🧩 Panels & Walkthrough — Three-Panel Feature Guide

### ① Ovis Panel — chat & terminal workbench

![Ovis panel workspace: chat pane, live PTY terminal and the top-bar tool strip of the CodingHub portal](docs/screenshots/01-ovis-workspace.jpg)

- **Multi-agent chat & terminal workbench.** Every agent session is a live PTY with a paired chat pane in the same console — drive and observe several engines side by side.
- **`🌐 EN / 中文` live language switching.** The top-left toggle flips the portal language; all three panels and the Ovis shell re-render in the new language with zero refresh.
- **Mobile left/right capsule pickers.** Below 768 px the top bar folds into two capsule dropdowns (panel picker + command picker) — no hamburger `☰` icon, nothing covering the terminal.
- **`⚡ 立即插话` (steer now) & TUI shortcut passthrough.** Inject a message into a running agent mid-task without stealing its keyboard focus; TUI keyboard shortcuts keep working inside the terminal pane.
- **Agy long-session proxy & cold-attach auto-scroll.** Chat history beyond the 64 MiB wall streams through an incremental chunked reverse proxy; attaching to a running session lands you at the live bottom automatically.
- **PTY lock-screen & draft rescue.** A lock overlay can hide the terminal while you step away, and an unsent draft comes back verbatim — no accidental Enter is ever delivered.
- **Top-bar security pairing & watchdog alerts.** `🔐 Security & Pairing` manages device whitelisting and 10-minute pairing codes; a live alert strip surfaces watchdog warnings as they happen.

### ② Project Panel (/_init/) — project governance & scaffolding

![Project panel dashboard: the CodingHub project list with stage and task state at a glance](docs/screenshots/02-project-dashboard.jpg)

| ![Project panel init wizard: the dry-run scaffold plan for a governed multi-agent workspace before applying](docs/screenshots/03-project-init-wizard.jpg) | ![Project panel open-project configuration with role drift detection and sync repair](docs/screenshots/04-project-open-config.jpg) |
|---|---|
| *Init wizard — dry-run plan first, apply second.* | *Open an existing project — drift check, then sync.* |

- **Single-skeleton scaffolding with dynamic seats, zero `scripts/` copies, and dry-run.** `codinghub-scaffold` lays out a clean governed workspace (`ledger/`, `work/stages/`, `.agents/skills/`, `repo/`) with one required leader (`--leader <term>`), 0–3 supervisors (`--supervisor <term>`) and an optional verifier (`--verifier <term>`): dry-run prints the full plan first, `--apply` writes it, and a target that already has a `ledger/` is refused. All collaboration commands run through the global **`codinghub`** CLI + `codinghub.service` daemon kernel (zero per-project `scripts/` copies; legacy workspaces can clean up safely via `codinghub-scaffold --sync --prune-scripts --apply`).
- **Open existing projects & role-drift repair.** Adopt an existing repository, let the panel detect configuration/role drift, and repair it with `--sync` — with self-protection that blocks syncing CodingHub's own toolbox repo.
- **Unified watchdog HQ & `subcli` isolated worktrees.** One watchdog ledger covers self-heal after crashes, anti-fake-idle detection and completion cleanup (with per-role hold markers to pause auto-revival for one member); delegated `subcli` jobs execute in isolated git worktrees and private `tmux -L codinghub` panes, backed by 10 declarative engine TOML files in `config/agents/`.
- **Three-mode session rotation.** Rebirth the same agent in place (`/new`), cascade to a different engine/model/thinking level through the three-level picker, or force a rebirth (`--force`) when a session is wedged — past handoffs stay retrievable on demand from the archive.
- **Scheduled mail tasks & native MCP integration.** Manage one-shot or recurring timed messages (`once_at` / `once_delay` / `daily` / `weekly` / `monthly`) from the Project Panel's Scheduled Tasks card or `codinghub schedule`, and expose minimal per-seat collaboration tools to MCP-capable engines via `codinghub mcp`.

### ③ Agent Panel (/_panel/) — accounts, instances & quotas

| ![Agent panel overview: official OAuth account cards in three columns with plan badges](docs/screenshots/05-agent-overview-oauth.jpg) | ![Agent panel overview: third-party API profile cards in four columns with vendor brand badges](docs/screenshots/06-agent-overview-api.jpg) |
|---|---|
| *Official OAuth accounts — 3-column dashboard.* | *Third-party API profiles — 4-column dashboard.* |

- **Two-section overview dashboard.** Official OAuth accounts render as 3-column cards and third-party API profiles as 4-column cards, each with vendor brand badges and plan badges; every refresh is an explicit user action — zero background polling.
- **Five-platform zero-copy accounts & manual default switching.** `antigravity` / `claude` / `codex` / `kimi` / `grok` accounts are created through isolated directory wizards; switching the default account happens in place, by hand — the panel never copies or replays already-invalidated refresh tokens.
- **Per-card runtime settings + Pi/OMP pinned global runtime config.** Each account card carries its own runtime settings, while Pi and Oh My Pi get a pinned global config card: up to 10 enabled models, a subagent model & thinking level, per-model thinking flags — removing a model card cascades its cleanup.
- **Compliant native quota channels.** Claude via the local `statusLine` hook; Antigravity via the official `agy usage --json` CLI (`agy >= 1.5.22`, zero conversation, zero token); Kimi via the official `/coding/v1/usages` endpoint; third-party profiles via each vendor's official balance endpoint.
- **12-platform isolated multi-open & history-session resume.** Isolated instances across the 12 visible platforms; running sessions offer "swap account in the original shell" and "restart session", history sessions offer "resume with a selected auth" or plain "resume session" — all guarded by a Deny-over-Allow safety table.
- **AES-256-GCM vault & backups.** All secrets at rest are encrypted with AES-256-GCM under `0600` permissions, with one-command backup and restore.

| ![Agent panel launch modal: choosing platform, engine, model and thinking level for a new isolated instance](docs/screenshots/07-agent-launch-modal.jpg) | ![Agent panel instances and sessions: running instances with in-place account swap plus resumable history sessions](docs/screenshots/08-agent-instances-sessions.jpg) |
|---|---|
| *Launch modal — platform, engine, model, thinking.* | *Instances & sessions — swap, restart, resume.* |

<a name="architecture"></a>
## 🏗️ Architecture

```mermaid
flowchart TB
    BR["Desktop browser"]
    MB["Mobile browser / Ovis app"]

    GW["CodingHub Gateway :7320<br/>Auth + ws-gate + Agy JSONL proxy + portal"]

    S1["Ovis Panel<br/>replaceable chat and terminal shell"]
    S2["Project Panel /_init/<br/>project governance and multi-agent orchestration"]
    S3["Agent Panel /_panel/<br/>built-in Rust console<br/>over a 0600 Unix Domain Socket"]

    CORE["herdr-core session engine"]
    ZCD["Five-platform zero-copy account dirs<br/>antigravity / claude / codex / kimi / grok"]
    TMUX["Private tmux -L codinghub<br/>subcli isolated task panes and worktrees"]

    BR --> GW
    MB --> GW
    GW --> S1
    GW --> S2
    GW --> S3
    S2 --> CORE
    S2 --> TMUX
    S3 --> CORE
    S3 --> ZCD
```

One process, one port: the gateway authenticates, enforces `ws-gate` input locking during mail delivery, proxies Agy JSONL traffic and routes the three panels; sessions run under `herdr-core`, `subcli` isolated task panes run on a private `tmux -L codinghub` server, credentials stay in the five zero-copy account directories, and Antigravity quotas are queried via official `agy usage --json`.

<a name="mail"></a>
## 📬 Anti-Collision Mail Delivery

Ordinary terminal-injection scripts only know how to wait and blindly collide on timeout — or drop the message when a human is mid-sentence or an agent is mid-turn. CodingHub routes every inter-agent and watchdog message through a disk-backed mail queue (`work/mail/<recipient>/`) with four coordinated safeguards:

- **① Official hard channels first, PTY fallback.** Prioritizes 6 official hard channels whenever active — Claude (`claude-socket` / `claude-stop-hook`), Codex (`app-server`), Antigravity (background `watch`), OpenCode (`HTTP` / `plugin`), and Pi/OMP (`ext-inbox` extension) — falling back to PTY screen-reading only when no hard channel is attached.
- **② Proxy-layer true input lock (`ws-gate`).** During delivery, `ws-gate` locks terminal input inside the `:7320` gateway, blocks concurrent keystrokes with a visible on-screen notice, and keeps the user's typed text intact instead of interleaving characters.
- **③ Unified 10-second mail-icon preview.** Every delivery batch shows a consistent 10-second mail-icon countdown before input is locked, so incoming messages never ambush an active terminal session.
- **④ Fallback stash-and-restore loop.** When PTY fallback is used, the courier executes the full `stash → clear → deliver → paste back → verify` cycle; if paste-back or verification fails, the unsent draft remains backed up on disk (`work/mail/<recipient>/.stash/`, `0600`) for recovery.

**Honest boundary:** PTY fallback depends on per-engine input-box recognition rules; when an upstream CLI ships a major TUI layout redesign, re-run the five-engine input-box regression fixtures (`test-stage079`) to verify or update the selectors.

<a name="subcli"></a>
## 🌿 subcli — Isolated Git Worktrees & Multi-CLI Worker Pool

![Agent panel subagent pool (subclis): live independent tmux pane tasks and read-only architecture inspection status](docs/screenshots/09-subcli-worker-pool.jpg)

`subcli` turns one strong main session into a cost-tiered workshop: architecture, diff review and final acceptance stay with the top-tier models, while bounded writing and reconnaissance jobs run asynchronously on cheaper or specialized CLIs outside the main working tree.

- **① Master–worker division and cost tiers.** The main session (`leader` / `supervisor`) owns design, `git diff` review and evidence; high-volume coding, search and mechanical edits are delegated asynchronously across waves to configurable heterogeneous child CLIs such as `pi`, `opencode`, `codex` and `claude`. The `## subcli` table in `ledger/roster.md` binds each worker row to a CLI, model and thinking effort.
- **② Isolated Git worktrees and dependency seeding.** Every write job is checked out to `work/subcli/worktrees/<job>` on branch `subcli/<job>` and runs in a private `tmux -L codinghub` pane. Front-end dependencies are linked or copied according to `worktree_seed`, Rust jobs share `work/subcli/cargo-target/`, and parallel waves therefore never pollute the main tree.
- **③ Diff-gated merge and failover handoff.** The main session reviews each job's `git diff` and lands it one job at a time with `subcli.mjs merge`; substandard work is sent back with `resume` or dropped with `discard`. A `needs_context` job can be resumed with more context, and when a parent seat runs out of quota or goes offline, the `leader` can transfer the job seamlessly with `subcli.mjs adopt`. Every merge automatically records a checkpoint in `meta.json`, so any landed job can be reverted cleanly without rewriting history via `codinghub subcli rollback <job> [--dry-run]`.
- **④ Built-in safety boundaries.** Write jobs are launched with `CODINGHUB_TEST=1` by default, so accidental writes to the production project registry or ledger are refused. Delegated jobs are also forbidden from calling host collaboration scripts back (`send.mjs`, `mail.mjs`, `rotate.mjs`, `watchdog.mjs`), and per-job worktrees, private panes and isolated branches keep concurrent waves from colliding.
- **⑤ Tiered capability policy & optional Pi web-access extension.**
  The single-source policy `config/subcli-policy.toml` automatically authorizes each job by parent position × role: `leader` read-only research gets network access by default, `supervisor` read-only runs offline by default and can opt in per task with `network: true` in the task brief, and all write jobs have network access forcibly disabled.
  Read-only directory access is permitted only for the five non-governance directories (`repo/`, `ref/`, `download/`, `tmp/`, `release/`), keeping `ledger/`, `work/`, `.agents/`, and `.ovis/` isolated.
  `opencode` and `omp` provide native read-only web access; if you use `pi` as a networked read-only research `subcli`, optionally install the MIT extension via `pi install npm:pi-web-access`.
  In networked read-only mode, CodingHub automatically loads `pi-web-access` and enforces `PI_WEB_ACCESS_RETRIEVAL_ONLY=1`; if it is not installed, CodingHub degrades gracefully to local-only read-only with zero errors.

<a name="compliance"></a>
## 🛡️ Compliance & Anti-Ban Design

> [!IMPORTANT]
> **Anti-ban by design.** CodingHub never fakes an official client's user-agent, never
> touches reverse-engineered internal billing endpoints, and never polls in the
> background with `setInterval` timers. Credentials are zero-copy: your native CLIs
> keep owning their own auth files — in place.

**① Nothing forged, nothing reversed, nothing polled.**
- Zero forged official-client user-agents anywhere in the codebase (the legacy fake-OAuth path was fully removed).
- Zero reverse-engineered internal quota/billing interfaces — official channels only (see ③).
- Zero background `setInterval` polling loops; quota views refresh on explicit user action.

**② Five-platform declarative zero-copy account directories (`antigravity` / `claude` / `codex` / `kimi` / `grok`).**
Every account lives in its own isolated directory where the native CLI logs in and rotates credentials **in place** — the panel never copies or replays already-invalidated refresh tokens. Claude's host-machine `userID` fingerprint is automatically stripped from `.claude.json`, and per-platform behavior ships as hot-reloadable JSON manifests (`~/.agent-panel/account-manifests/<agent>.json`) — tweak the manifest, no rebuild required.

**③ Fully compliant native quota reads.**
- **Claude**: the native `statusLine` hook — pure local JSON, zero network.
- **Antigravity**: the official `agy usage --json` CLI (`agy >= 1.5.22`) — zero conversation, zero token, no OAuth replay.
- **Kimi**: the official `/coding/v1/usages` endpoint.
- **Third-party API profiles**: each vendor's official balance / coding-plan endpoint (GLM, Z.ai, DeepSeek, Moonshot, Kimi Coding, …).

> [!CAUTION]
> **Responsible Use & Anti-Abuse Warning.** CodingHub is intended solely for legitimate
> software engineering collaboration and compliant local multi-account isolation by
> individuals or teams on their **own** Linux workstations and servers.
>
> **CodingHub itself contains no AI API reverse-proxy, no account-pool relay, and no
> network-proxy / censorship-circumvention functionality whatsoever** — it is purely a
> local workbench and configuration manager running on your own Linux machine, and all
> AI requests go directly from each official CLI to its official service.
>
> We firmly oppose — and provide **zero support** for — using or adapting it as a
> gray-market account pool, a commercial API resale/distribution relay, a
> reverse-proxy relay or censorship-circumvention tool, or any means to bypass
> platform quotas or anti-abuse controls.
> We likewise do **not** recommend, support, or welcome forks, modified builds or re-skins
> that add AI reverse-proxy, account-pool forwarding, or proxy/circumvention features;
> gray-market use is categorically rejected — only compliant, lawful software engineering
> is supported.
>
> **Manual-Only Account Switching.** Account switching must be performed entirely by hand:
> multi-account isolation exists solely for convenient everyday manual switching between
> accounts an individual legitimately holds. We do **not** recommend, support, or condone
> any automated or scheduler-driven account rotation, load balancing, or treating multiple
> accounts as a pooled "account farm".
>
> Users must strictly comply with every upstream AI vendor's Terms of Service (ToS) and all
> applicable local laws; any violation or gray-market use is entirely at the user's own risk,
> has nothing to do with the author(s), and receives no support whatsoever.

<a name="matrix"></a>
## 🔌 Agent Compatibility & Default Paths

| Platform (CLI) | Auth & multi-account | Runtime config | Quota channel (compliant) | Multi-open / engine swap | Default host config dir | Override env vars | Verification |
|---|---|---|---|---|---|---|---|
| **Antigravity** (`agy`) | Google OAuth · zero-copy dirs | Per-account `settings.json`, never symlinked | Official `agy usage --json` (`>= 1.5.22`, zero token) | Zero-copy in-place default switch + isolated multi-open | `~/.gemini/antigravity-cli/` | `HOME`, `AGY_SHIM_BYPASS` | Verified (Linux desktop) |
| **Claude Code** (`claude`) | OAuth / API key · zero-copy dirs | Seed-copied `settings.json`, third-party env keys stripped | Native `statusLine` local JSON, zero network | Zero-copy in-place default switch + isolated multi-open | `~/.claude/` (+ `~/.claude.json`) | `CLAUDE_CONFIG_DIR`, `CLAUDE_SHIM_BYPASS` | Verified (Linux desktop) |
| **Codex CLI** (`codex`) | ChatGPT OAuth / API key · zero-copy dirs | `config.toml` + editable model catalog | Official usage endpoint, local JWT fallback offline | Zero-copy in-place default switch + isolated multi-open | `~/.codex/` | `CODEX_HOME`, `CODEX_SHIM_BYPASS` | Verified (Linux desktop) |
| **Kimi Code** (`kimi`) | OAuth / API key · zero-copy dirs | `config.toml` incl. `[thinking]` / `[secondary_model]` | Official `/coding/v1/usages` (CN & global) | Zero-copy in-place default switch + isolated multi-open | `~/.kimi-code/` (fallback `~/.kimi/`) | `KIMI_CODE_HOME`, `KIMI_SHIM_BYPASS` | Verified (Linux desktop) |
| **Grok** (`grok`) | OAuth · zero-copy dirs | `config.toml` | Official subscription & credits endpoints | Zero-copy in-place default switch + isolated multi-open | `~/.grok/` | `GROK_HOME`, `GROK_SHIM_BYPASS` | Untested (code integrated, no live account test) |
| **Pi** (`pi`) | Third-party API-key profiles | `auth.json` / `settings.json` write-through | Official vendor balance endpoints (GLM / Z.ai / DeepSeek / Moonshot / Kimi Coding…) | Provider cascade sync + isolated instances | `~/.pi/agent/` | Per-instance `HOME` | Verified (Linux desktop) |
| **Oh My Pi** (`omp`) | Host read-only providers (`agent.db` / `models.yml` / `auth.json`) | Read-only host config (`config.yml` restored verbatim) | Official vendor balance endpoints where public | Direct host multi-open (isolated instances) | `~/.omp/agent/` | Per-instance `HOME` | Verified (Linux desktop) |
| **OpenCode** (`opencode`) | Third-party API-key profiles | `opencode.json(c)` | Official vendor balance endpoints where public | Isolated instances | `~/.config/opencode/` | Per-instance `HOME` | Verified (Linux desktop) |
| **Gemini** (`gemini`) | Google OAuth / API key | `settings.json` + `.env` | Plan badge snapshot, no live polling | Isolated instances | `~/.gemini/` | `GEMINI_API_KEY`, `GOOGLE_GEMINI_BASE_URL`, `GEMINI_MODEL` | Code integrated (snapshot-only, not full-flow live verified) |
| **GitHub Copilot** (`copilot`) | GitHub OAuth snapshot | `config.json` + providers file | Official Copilot user endpoint | Isolated instances | `~/.copilot/` | Per-instance `HOME` | Code integrated (snapshot-only, not full-flow live verified) |
| **ZCode** (`zcode`) | Credential snapshot, desktop app & CLI share `~/.zcode/v2` | `~/.zcode/cli/config.json` | Plan badge snapshot, no live polling | Isolated instances | `~/.zcode/` | Per-instance `HOME` | Verified (Linux desktop) |
| **Muse** (`muse`) | API key / credential snapshot | `~/.config/muse/{auth,trust}.json` | Plan badge snapshot, no live polling | Isolated instances | `~/.config/muse/` | Per-instance `HOME` | Untested (code integrated, no live account test) |

**Platform Verification Status.** All 12 visible platforms are divided transparently by real-device test coverage: **8 verified on native Linux desktop** (`claude`, `codex`, `agy`, `pi`, `omp`, `opencode`, `kimi`, `zcode`); **2 code integrated, snapshot-only** (`gemini`, `copilot` — credential snapshot implemented, not full-flow live verified with real accounts); **2 untested** (`grok`, `muse` — code integrated, no live account verification yet). Host live tests also verified agy falling back to the 0600 file token (~/.gemini/antigravity-cli/antigravity-oauth-token) and reboot auto-recovery while the desktop keyring is locked; clean minimal headless distro installs and full outbound proxy environments have not been separately verified in a standalone VM.

**How CLIs are found — and how your `PATH` & shims work.** Launchers resolve along `PATH` (with Kimi Code v2's `~/.kimi-code/bin/kimi` as the sole fallback), and CodingHub never modifies system-wide `/etc` `PATH`. During install, `install.sh` places thin zero-copy shims for `agy` / `claude` / `codex` / `kimi` / `grok` under `$DEPLOY_ROOT/shims/`, maintains a reversible `# >>> codinghub agy shim >>>` block in `~/.bashrc` (and `~/.profile` if present, cleanly removed by `uninstall.sh`), deploys 10 TOML agent definitions (`_sample.toml` + 9 engines) to `$DEPLOY_ROOT/config/agents/`, and sets up `codinghub-health.service` + `codinghub-health.timer` (probing `:7320/_portal/health` every 2 minutes). For `codinghub.service`, `install.sh` dynamically collects existing user-level `bin` directories — `~/.local/bin`, `~/.kimi-code/bin`, `~/.npm-global/bin`, `~/.cargo/bin`, `~/.volta/bin`, `~/.local/share/pnpm`, `~/.opencode/bin`, plus any existing `$HOME`-relative dirs from the invoking `$PATH` (`nvm` / `fnm` / `volta`) — deduplicates them, and writes `Environment=PATH=` so systemd-launched sessions see your installed tools.

<a name="quickstart"></a>
## 🚀 Quick Start (Linux Native)

**Prerequisites.** Linux x86_64 / arm64; Node.js on `PATH` (`>= 18` required; unflagged `node:sqlite` requires `>= 22.13`), `curl`, `ss` (`iproute2`), and `tar`; `herdr-core` / `hc` installed separately (session discovery and the multi-agent bridge depend on it); Ovis (`ovis-server`) optional — the portal proxies it at `127.0.0.1:7317` when present; `tmux` for `subcli` isolated task panes (`tmux -L codinghub`); `agy >= 1.5.22` for Antigravity's official `agy usage --json` quota reads; `systemd --user` recommended (skippable with `CODINGHUB_SKIP_SYSTEMD=1` in containers and tests).

**Linux `inotify` limit (multi-agent tuning).** Debian/Ubuntu defaults `fs.inotify.max_user_instances` to `128`, which can trigger `EMFILE` under multi-seat workspaces (`leader` + `supervisor` + `verifier` + `subcli`). Raise it immediately with `sudo sysctl -w fs.inotify.max_user_instances=512`, or persist it across reboots via `/etc/sysctl.d/99-codinghub-inotify.conf`:

```bash
echo 'fs.inotify.max_user_instances=512' | sudo tee /etc/sysctl.d/99-codinghub-inotify.conf
sudo sysctl --system
```

1. **Grab the offline bundle** for your architecture from [Releases](https://github.com/alexzhu778/codinghub/releases) — e.g. `codinghub-v4.9.2-linux-x86_64.tar.gz`.
2. **Extract & install** (one command, no sudo):

   ```bash
   tar -xzf codinghub-v4.9.2-linux-x86_64.tar.gz
   cd codinghub-v4.9.2-linux-x86_64
   ./install.sh --no-apt --start
   ```

   Building from a source checkout? Just run `./install.sh --build-panel --start` inside the repo instead.
3. **Open** `http://<your-machine>:7320` and sign in with the default administrator account: **`admin` / `111111`**. On a fresh install the first browser must then change that password in the mandatory dialog — keeping `111111` is rejected — and only after the change does it join the permanent whitelist automatically, with no pairing code.

**First device, no SSH needed.** A freshly installed instance walks the very first browser through that forced password change and then whitelists it — no pairing dance. If the administrator has already changed the password over SSH, the first browser still signs in directly. Every later device must pair in two steps: a 10-minute one-time code generated on an already-authorized device, or `codinghub-auth token` over SSH. Once you revoke access (or lose a device), the token-free bootstrap stays closed — recovery requires SSH or a reinstall.

<details>
<summary><b>Common CLI commands</b></summary>

```bash
codinghub              # unified global CLI (status / who / read / send / mail / subcli / schedule / mcp / lang / rotate / revive / watchdog / hc)
codinghub --lang en    # one-shot CLI language override (--lang <en|zh> or --language <en|zh>)
codinghub lang zh      # persist CLI language (zh | en | auto) in ~/.config/codinghub/cli.json
codinghub schedule     # manage scheduled timed mail tasks (list / add / enable / disable / run / delete)
codinghub mcp          # minimal per-seat native MCP JSON-RPC 2.0 server & config snippet generator
codinghub-start        # start / inspect the unified :7320 service
codinghub-scaffold     # scaffold a clean governed workspace (--sync --prune-scripts cleans legacy scripts/ copies)
codinghub-auth token   # mint a 10-minute one-time pairing token over SSH
codinghub-uninstall    # remove the user-level deployment cleanly
```

</details>

<details>
<summary><b>Key environment variables</b></summary>

| Variable | Purpose |
|---|---|
| `CODINGHUB_PREFIX` | Install prefix, default `~/.local` |
| `CODINGHUB_LANG` | CLI language override (`en` / `zh` / `auto`); 4-tier priority: `--lang` → `CODINGHUB_LANG` → `~/.config/codinghub/cli.json` (`codinghub lang`) → POSIX locale (`LC_ALL`/`LC_MESSAGES`/`LANG`/`LANGUAGE`, fallback `en`) |
| `INITIALIZER_PORT` / `PORTAL_PORT` | Unified listen port, default `7320` |
| `CODINGHUB_SKIP_SYSTEMD` | Skip systemd user-unit setup (containers, tests) |
| `CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `KIMI_CODE_HOME` / `GROK_HOME` | Per-agent config-dir overrides (see matrix above) |

</details>

<details>
<summary><b>Security & privacy release promises</b></summary>

- All secrets at rest are encrypted with **AES-256-GCM**; credential files and sockets carry `0600` permissions.
- Release binaries are linked with `--remap-path-prefix`, so **no build-machine paths** are embedded in the shipped artifacts.
- Every release tarball is automatically **unpacked and re-audited** file-by-file before publication — a package that fails the purity gate never ships.

</details>

<a name="credits"></a>
## 🤖 Built by CodingHub Itself

CodingHub is an AI-native engineering experiment in the open: the human founder set the vision, the architecture and every compliance call — and CodingHub's own multi-agent team bootstrapped the entire implementation, coding, testing and adversarially reviewing itself, stage by stage.

| Role | Who |
|---|---|
| **Human Architect & Creator** | [@alexzhu778](https://github.com/alexzhu778) — product vision, system architecture, compliance sign-off & real-device acceptance |
| **Leader** | Gemini 4 Neon |
| **Supervisor** | GLM-5.4 |
| **Verifier** | Kimi K3.1 Pro |

<a name="acknowledgments"></a>
## 🙏 Acknowledgments

CodingHub stands on the shoulders of open-source giants — with clear credit to what we integrate versus what inspired us.

**Core runtime foundations & integrations**

- **[herdrdev/herdr](https://github.com/herdrdev/herdr)** (`herdr-core` / `hc`) — the terminal-persistence and agent-state-aware runtime base CodingHub is built on.
- **[devswha/ovis](https://github.com/devswha/ovis)** — an excellent open-source web / mobile terminal & chat shell (the default human-interaction layer of CodingHub's single-port portal, and the integration target for native language / device whitelisting).

**Design benchmarks & inspiration**

- **[farion1231/cc-switch](https://github.com/farion1231/cc-switch)** — a key benchmark and design-inspiration source for the Agent Panel's third-party API presets, Codex model catalog and multi-platform runtime-config architecture.
- **[jlcodes99/cockpit-tools](https://github.com/jlcodes99/cockpit-tools)** — the Agent Panel's original multi-platform account management & quota dashboard form was inspired by Cockpit Tools and then reworked: the local relay reverse-proxy and auto-routing were proactively removed to focus on pure-local zero-copy manual switching and the native CLI login compliance route.
- **[pingdotgg/t3code](https://github.com/pingdotgg/t3code)** — a design and engineering inspiration reference.

And a heartfelt thanks to the wider open-source ecosystem: `xterm.js`, `React`, `Vite`, `Axum`, `Rust`, `Node.js`, `tmux` and `skills.sh`.

<a name="roadmap"></a>
## 🗺️ Roadmap & License

CodingHub targets **Linux native plus a planned Docker edition only** — there are no macOS / Windows builds on the roadmap.

- ✅ **v4.9.2 (current)** — full-stack security & concurrency hardening across `agent-panel` (Rust backend + React frontend read-only PTY lock, force-kill confirmation, `extraEnvPatch`/`clearApiKey`, endpoint URL drift protection), atomic mail/watchdog/revive locking, non-blocking event-loop coordination & schedule updates, and bilingual CLI `--` / `--lang` argument hardening.
- ✅ **v4.9.1** — single-source `subcli` capability policy (`config/subcli-policy.toml` 5-directory read-only allowlist & role-based network gating) with workspace `tmp/` isolation, optional read-only `pi-web-access` extension with graceful fallback, per-worktree dynamic ports (`CODINGHUB_WORKTREE_PORT`), `.worktreeinclude` safe ignored-file copying, `worktree_setup`/`worktree_teardown` lifecycle hooks & `:7320` Project Panel Worktree Inspector/Safe GC card, offline `codinghub -v/--version`, and anti-orphan mail/schedule governance for removed seats.
- ✅ **v4.9.0** — unified L1/L2/L3 UDS RPC daemon kernel & global `codinghub` CLI (zero per-project `scripts/` copies with `--prune-scripts` cleanup), event-driven instant mail push & zero-`hc`-subprocess snapshot bridge, minimal per-seat `codinghub mcp` native JSON-RPC server, `codinghub subcli rollback` lossless checkpoint revert, `codinghub schedule` timed mail tasks with bilingual Project Panel UI, Linux `inotify` multi-agent warning & tuning guidance, and protocol version handshake with single-source engine capability reads.
- ✅ **v4.8.0** — anti-collision post office with 6 official hard channels, `subcli` isolated Git worktrees and a multi-CLI async worker pool, S/M-unified single-skeleton dynamic seat orchestration (1 leader + 0–3 supervisors + 0–1 verifier), mandatory first-device password change, seat-environment persistence with whole-machine reboot self-healing, 10 declarative TOML engine configs, and platform purity gates.
- ✅ **v4.7.0** — unified anti-collision mail delivery with 6 official hard channels (graduated from the earlier Mail Switcher roadmap item), `/new` cross-engine session rotation, `subcli` isolated git worktrees, 10 declarative TOML engine configs, five-platform zero-copy account directories, live EN/中文 switching across all three panels, this bilingual visual homepage, and the mobile-compact top bar.
- 🚧 **Headless Linux & outbound proxy verification** — live VM verification for SSH-only headless Linux (without desktop keyring) and HTTP/SOCKS proxy environments, backfilling compatibility results once verified.
- 🚧 **Docker edition** — a dual-volume minimal container: CodingHub core baked into the image at `/opt/codinghub`, a named volume for `$HOME` (your own CLIs & state), `/workspace` bind-mounted to your business projects, and `tmpfs /tmp`.

This project is licensed under the MIT License — see [LICENSE](LICENSE).

**More docs:** [initializer/README.md](initializer/README.md) · [scripts/README.md](scripts/README.md) · [agent-panel/README.md](agent-panel/README.md) · [CHANGELOG.md](CHANGELOG.md)
