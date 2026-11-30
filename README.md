<div align="center">

# ⚡ CodingHub

**The Linux-native command deck for multi-AI-agent engineering — with a zero-copy control plane for every coding account you run.**

![Release](https://img.shields.io/badge/Release-v4.7.0-blue)
![Platform](https://img.shields.io/badge/Platform-Linux%20Native-2ea44f)
![Docker](https://img.shields.io/badge/Docker-Planned-orange)
![Stack](https://img.shields.io/badge/Stack-Node%2022%2B%20%26%20Rust-informational)
![License](https://img.shields.io/badge/License-MIT-yellow)

**English** | [简体中文](README.zh-CN.md)

[Why](#features) · [Panels & Walkthrough](#panels) · [Architecture](#architecture) · [Compliance](#compliance) · [Compatibility](#matrix) · [Quick Start](#quickstart) · [Credits](#credits) · [Acknowledgments](#acknowledgments) · [Roadmap](#roadmap)

![CodingHub single-port portal — the Ovis panel with chat and terminal workspaces side by side](docs/screenshots/01-ovis-workspace.jpg)

</div>

---

<a name="features"></a>
## 🧭 Why CodingHub & Core Features

- **One port, three panels.** A single unified gateway on `:7320` serves everything: the **Ovis Panel** (a replaceable chat & terminal shell for your agent sessions), the **Project Panel** at `/_init/` (project governance & multi-agent orchestration), and the built-in Rust **Agent Panel** at `/_panel/` (accounts, sessions & quotas) — the Agent Panel is wired over a `0600` Unix Domain Socket, so zero extra ports are opened.
- **S/M dual-mode multi-agent governance.** Run solo (`S`) or as a fleet (`M`): `leader` / `supervisor` / `verifier` roles cross-check each other with independent adversarial acceptance, a single-writer `ledger/` records every task's fate, `work/stages/` keeps exactly one active stage, and a systemd watchdog self-heals crashed sessions.
- **Cross-engine Session Rotation.** Swap engine, model or thinking level inside the very same terminal: a structured `LATEST.md` handoff package, seamless takeover by the new engine in the original shell, PTY lock-screen & draft rescue, lightweight on-demand archive retrieval, and a `--complete` five-gate cleanup that retires the old session automatically.
- **Five-platform zero-copy accounts & compliant quota reads.** `antigravity` / `claude` / `codex` / `kimi` / `grok` each get an isolated account directory where the native CLI keeps owning its credentials in place — no token replay, no forged clients, no background polling; quota snapshots come only through official channels (the local `statusLine` hook, the private `tmux -L codinghub` `/usage` tree, the official `/coding/v1/usages` endpoint, vendor balance endpoints).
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

- **S/M dual-mode scaffolding with dry-run.** `codinghub-scaffold` lays out a governed workspace (`ledger/`, `work/stages/`, `.agents/skills/`): dry-run prints the full plan first, `--apply` writes it, and a target that already has a `ledger/` is refused.
- **Open existing projects & role-drift repair.** Adopt an existing repository, let the panel detect configuration/role drift, and repair it with `--sync` — with self-protection that blocks syncing CodingHub's own toolbox repo.
- **Unified watchdog HQ for S and M.** One watchdog ledger covers self-heal after crashes, anti-fake-idle detection and completion cleanup; a per-role hold marker suspends auto-revival for that member only.
- **Three-mode session rotation.** Rebirth the same agent in place, cascade to a different engine/model/thinking level through the three-level picker, or force a rebirth (`--force`) when a session is wedged — past handoffs stay retrievable on demand from the archive.

### ③ Agent Panel (/_panel/) — accounts, instances & quotas

| ![Agent panel overview: official OAuth account cards in three columns with plan badges](docs/screenshots/05-agent-overview-oauth.jpg) | ![Agent panel overview: third-party API profile cards in four columns with vendor brand badges](docs/screenshots/06-agent-overview-api.jpg) |
|---|---|
| *Official OAuth accounts — 3-column dashboard.* | *Third-party API profiles — 4-column dashboard.* |

- **Two-section overview dashboard.** Official OAuth accounts render as 3-column cards and third-party API profiles as 4-column cards, each with vendor brand badges and plan badges; every refresh is an explicit user action — zero background polling.
- **Five-platform zero-copy accounts & manual default switching.** `antigravity` / `claude` / `codex` / `kimi` / `grok` accounts are created through isolated directory wizards; switching the default account happens in place, by hand — the panel never copies or replays already-invalidated refresh tokens.
- **Per-card runtime settings + Pi/OMP pinned global runtime config.** Each account card carries its own runtime settings, while Pi and Oh My Pi get a pinned global config card: up to 10 enabled models, a subagent model & thinking level, per-model thinking flags — removing a model card cascades its cleanup.
- **Compliant native quota channels.** Claude via the local `statusLine` hook; Antigravity via its own `/usage` TUI read from a private `tmux -L codinghub` tree; Kimi via the official `/coding/v1/usages` endpoint; third-party profiles via each vendor's official balance endpoint.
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

    GW["CodingHub Gateway :7320<br/>Auth + Agy JSONL proxy + portal"]

    S1["Ovis Panel<br/>replaceable chat and terminal shell"]
    S2["Project Panel /_init/<br/>project governance and multi-agent orchestration"]
    S3["Agent Panel /_panel/<br/>built-in Rust console<br/>over a 0600 Unix Domain Socket"]

    CORE["herdr-core session engine"]
    ZCD["Five-platform zero-copy account dirs<br/>antigravity / claude / codex / kimi / grok"]
    TMUX["Private tmux -L codinghub quota tree<br/>native /usage TUI reads"]

    BR --> GW
    MB --> GW
    GW --> S1
    GW --> S2
    GW --> S3
    S2 --> CORE
    S3 --> CORE
    S3 --> ZCD
    S3 --> TMUX
```

One process, one port: the gateway authenticates, proxies Agy JSONL traffic and routes the three panels; sessions run under `herdr-core`, credentials stay in the five zero-copy account directories, and quota snapshots come from the private `tmux -L codinghub` tree.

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
- **Antigravity**: the CLI's own `/usage` TUI, read from a private `tmux -L codinghub` session.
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

| Platform (CLI) | Auth & multi-account | Runtime config | Quota channel (compliant) | Multi-open / engine swap | Default host config dir | Override env vars |
|---|---|---|---|---|---|---|
| **Antigravity** (`agy`) | Google OAuth · zero-copy dirs | Per-account `settings.json`, never symlinked | Native `/usage` TUI via private `tmux -L codinghub` | Zero-copy in-place default switch + isolated multi-open | `~/.gemini/antigravity-cli/` | `HOME`, `AGY_SHIM_BYPASS` |
| **Claude Code** (`claude`) | OAuth / API key · zero-copy dirs | Seed-copied `settings.json`, third-party env keys stripped | Native `statusLine` local JSON, zero network | Zero-copy in-place default switch + isolated multi-open | `~/.claude/` (+ `~/.claude.json`) | `CLAUDE_CONFIG_DIR`, `CLAUDE_SHIM_BYPASS` |
| **Codex CLI** (`codex`) | ChatGPT OAuth / API key · zero-copy dirs | `config.toml` + editable model catalog | Official usage endpoint, local JWT fallback offline | Zero-copy in-place default switch + isolated multi-open | `~/.codex/` | `CODEX_HOME`, `CODEX_SHIM_BYPASS` |
| **Kimi Code** (`kimi`) | OAuth / API key · zero-copy dirs | `config.toml` incl. `[thinking]` / `[secondary_model]` | Official `/coding/v1/usages` (CN & global) | Zero-copy in-place default switch + isolated multi-open | `~/.kimi-code/` (fallback `~/.kimi/`) | `KIMI_CODE_HOME`, `KIMI_SHIM_BYPASS` |
| **Grok** (`grok`) | OAuth · zero-copy dirs | `config.toml` | Official subscription & credits endpoints | Zero-copy in-place default switch + isolated multi-open | `~/.grok/` | `GROK_HOME`, `GROK_SHIM_BYPASS` |
| **Pi** (`pi`) | Third-party API-key profiles | `auth.json` / `settings.json` write-through | Official vendor balance endpoints (GLM / Z.ai / DeepSeek / Moonshot / Kimi Coding…) | Provider cascade sync + isolated instances | `~/.pi/agent/` | Per-instance `HOME` |
| **OpenCode** (`opencode`) | Third-party API-key profiles | `opencode.json(c)` | Official vendor balance endpoints where public | Isolated instances | `~/.config/opencode/` | Per-instance `HOME` |
| **Gemini** (`gemini`) | Google OAuth / API key | `settings.json` + `.env` | Plan badge snapshot, no live polling | Isolated instances | `~/.gemini/` | `GEMINI_API_KEY`, `GOOGLE_GEMINI_BASE_URL`, `GEMINI_MODEL` |
| **GitHub Copilot** (`copilot`) | GitHub OAuth snapshot | `config.json` + providers file | Official Copilot user endpoint | Isolated instances | `~/.copilot/` | Per-instance `HOME` |
| **ZCode** (`zcode`) | Credential snapshot, desktop app & CLI share `~/.zcode/v2` | `~/.zcode/cli/config.json` | Plan badge snapshot, no live polling | Isolated instances | `~/.zcode/` | Per-instance `HOME` |

> `omp` (Oh My Pi) rides the same Pi-family pipeline with its own dir at `~/.omp/agent/`.

**How CLIs are found — and how your `PATH` stays intact.** Launchers are resolved by walking `PATH` (which normally includes `~/.local/bin`); the only fallback is Kimi Code v2's bundled binary at `~/.kimi-code/bin/kimi`, and CodingHub never mutates your global `PATH`. During install, `install.sh` collects the user-level `bin` directories that actually exist on your machine — `~/.local/bin`, `~/.kimi-code/bin`, `~/.npm-global/bin`, `~/.cargo/bin`, `~/.volta/bin`, `~/.local/share/pnpm`, plus live `nvm` / `fnm` / `volta` node bins found in `$PATH` — de-duplicates them, and writes them into the `codinghub.service` `Environment=PATH=` line, so systemd-launched sessions see exactly the tools you installed.

<a name="quickstart"></a>
## 🚀 Quick Start (Linux Native)

**Prerequisites.** Linux x86_64 / arm64; Node.js 22+ on `PATH` (unflagged `node:sqlite` needs ≥ 22.13); `herdr-core` / `hc` installed separately (session discovery and the M-mode bridge depend on it); Ovis (`ovis-server`) optional — the portal proxies it at `127.0.0.1:7317` when present; `tmux` for Antigravity's native `/usage` monitoring; `systemd --user` recommended (skippable with `CODINGHUB_SKIP_SYSTEMD=1` in containers and tests).

1. **Grab the offline bundle** for your architecture from [Releases](https://github.com/alexzhu778/codinghub/releases) — e.g. `codinghub-v4.7.0-linux-x86_64.tar.gz`.
2. **Extract & install** (one command, no sudo):

   ```bash
   tar -xzf codinghub-v4.7.0-linux-x86_64.tar.gz
   cd codinghub-v4.7.0-linux-x86_64
   ./install.sh --no-apt --start
   ```

   Building from a source checkout? Just run `./install.sh --build-panel --start` inside the repo instead.
3. **Open** `http://<your-machine>:7320` and sign in with the default administrator account: **`admin` / `111111`**.

**First device, no SSH needed.** A freshly installed instance whitelists the very first browser device that completes login — no pairing dance. Change the default password immediately via the top-bar `🔐 Security & Pairing`. Every later device must pair in two steps: a 10-minute one-time code generated on an already-authorized device, or `codinghub-auth token` over SSH. Once you revoke access (or lose a device), the token-free bootstrap stays closed — recovery requires SSH or a reinstall.

<details>
<summary><b>Common CLI commands</b></summary>

```bash
codinghub-start        # start / inspect the unified :7320 service
codinghub-scaffold     # scaffold a governed multi-agent project workspace
codinghub-auth token   # mint a 10-minute one-time pairing token over SSH
codinghub-uninstall    # remove the user-level deployment cleanly
```

</details>

<details>
<summary><b>Key environment variables</b></summary>

| Variable | Purpose |
|---|---|
| `CODINGHUB_PREFIX` | Install prefix, default `~/.local` |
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

CodingHub is an AI-native engineering experiment in the open: the human founder set the vision, the architecture and every compliance call — and CodingHub's own M-mode multi-agent team bootstrapped the entire implementation, coding, testing and adversarially reviewing itself, stage by stage.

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

- ✅ **v4.7.0 (current)** — five-platform zero-copy account directories, session rotation, live EN/中文 switching across all three panels, this bilingual visual homepage, and the mobile-compact top bar.
- 🚧 **Docker edition** — a dual-volume minimal container: CodingHub core baked into the image at `/opt/codinghub`, a named volume for `$HOME` (your own CLIs & state), `/workspace` bind-mounted to your business projects, and `tmpfs /tmp`.
- 🔭 **Mail Switcher** — the next-generation unified async inbox for agent-to-agent and human-to-agent messaging.

This project is licensed under the MIT License — see [LICENSE](LICENSE).

**More docs:** [initializer/README.md](initializer/README.md) · [scripts/README.md](scripts/README.md) · [agent-panel/README.md](agent-panel/README.md) · [CHANGELOG.md](CHANGELOG.md)
