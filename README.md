<div align="center">

# ⚡ CodingHub

**Coordinate a team of AI coding assistants from one browser page on a Linux machine.**

![Release](https://img.shields.io/badge/Release-v6.0.0-blue)
![Platform](https://img.shields.io/badge/Platform-Linux%20x86__64-2ea44f)
![Stack](https://img.shields.io/badge/Stack-Rust%20%2B%20herdr-informational)
![License](https://img.shields.io/badge/License-MIT-yellow)

**English** | [简体中文](README.zh-CN.md)

[What It Does](#what) · [How to Install](#install) · [First-Time Setup](#first-use) · [Features](#features) · [Post Office & Draft Protection](#mail) · [Verified vs Untested](#verification) · [Architecture & Safety](#architecture)

![CodingHub unified workbench: workspaces, live chat, and pinned usage bars](docs/screenshots/01-workspace-chat.jpg)

<sub>All screenshots use demo data.</sub>

</div>

---

<a name="what"></a>
## 1. What It Does for You

If you use several AI assistants at once, juggling browser tabs and terminals gets messy fast. CodingHub puts them in **one web page (`:7320`)**:

- **Clear team roles**: flexible role lineup — 1 coordinator (`leader`), 0–1 planner (`architect`), 0–3 executors (`supervisor`), 0–1 independent checker (`verifier`, or shared by `leader`/`architect` when not standalone), plus on-demand worker assistants (`subcli`).
- **Messages don't collide**: if you are typing a draft, incoming messages back it up, warn you first, and restore it instead of overwriting your text.
- **Accounts and spending in one view**: keep official logins isolated and switch manually; manage third-party APIs in one pool; view pay-as-you-go balance directly in **`¥`** and quota windows as **`5h / 7d / 30d`**.
- **Work keeps running when you close the tab**: sessions stay alive in the background on your Linux machine; reconnect from desktop or phone anytime.

**What it deliberately does not do**: no AI API reverse proxy or account-pool relay, no automatic account switching (manual only), and **Linux x86_64 only** (no macOS / Windows / ARM64 builds).

---

<a name="install"></a>
## 2. How to Install

> **Platform requirement: Linux x86_64 only** (`glibc 2.31+`). macOS, Windows, and ARM64 are not supported.

### Prerequisites

- **OS**: Linux x86_64 (prebuilt binaries target `glibc 2.31+`).
- **Basic tools**: `curl`, `ss` (`iproute2`), and `tar`. The core server and CLI are pure Rust — you do **not** need Node.js.
- **Runtime base**:
  - **[herdr-core](https://github.com/herdrdev/herdr)** (`hc 0.1.21` verified, required; `install.sh` can install it automatically without overwriting an existing binary): keeps terminal sessions and assistant states alive.
  - **Built-in `codinghub-webd`**: default pure-Rust chat, terminal streaming, auth, and embedded panel backend on `:7320` (no separate chat server required).
- **Optional**: **[Ovis](https://github.com/ovis-sh/ovis)** (`ovis-server v0.5.16` verified, optional compatibility backend for the native Ovis mobile app — skip during install with `--no-ovis`), `tmux` (only if you want `subcli` to use the `tmux` backend; default is `herdr`), and `systemd --user` (for autostart and background persistence).

### Install in 3 Commands

Download the release tarball from [Releases](https://github.com/alexzhu778/codinghub/releases), then run:

```bash
tar -xzf codinghub-v6.0.0-linux-x86_64.tar.gz
cd codinghub-v6.0.0-linux-x86_64
./install.sh --yes --start
```

- Want to skip optional `ovis-server`? Add `--no-ovis`. Want to install `hc` yourself? Replace `--yes` with `--no-deps`.
- No `systemd --user` on your host? `install.sh` falls back automatically (or pass `--autostart=none`); without `/run/user/<uid>` the runtime directory falls back to `~/.local/state/codinghub/run` (0700).
- Building from source? Requires `bun` and `cargo`; run `./install.sh --build-panel --start`.

<details>
<summary><b>Small Linux tuning tip for multi-assistant workspaces (<code>inotify</code>)</b></summary>

Debian/Ubuntu defaults to `fs.inotify.max_user_instances=128`. Running several seats plus worker tasks can trigger `EMFILE`. Raising it to `512` prevents that:

```bash
echo 'fs.inotify.max_user_instances=512' | sudo tee /etc/sysctl.d/99-codinghub-inotify.conf
sudo sysctl --system
```

</details>

---

<a name="first-use"></a>
## 3. First-Time Setup

1. **Open the page and change the password**: visit `http://<your-machine>:7320` and sign in with **`admin` / `111111`**. On first login, a required dialog asks you to set a new password (`111111` is rejected). Your first browser is then added to the allowlist.
2. **Pair other devices**: a phone or second computer needs a pairing code. Generate a 10-minute one-time code in Settings on an authorized device, or run `codinghub auth token` over SSH.
3. **Create a workspace**: pick **Chat** or **Project** mode in the sidebar. Project mode sets up coordination folders (`ledger/`, `work/stages/`, `repo/`) without touching your existing code.
4. **Configure your team and start**: open **Team Config** from the workspace menu to choose your `leader`, `architect`, `supervisor`, and `verifier`, then open **Settings** to sign in or add API keys.

---

<a name="features"></a>
## 4. Interface & Feature Details

### 4.1 Chat, Terminal & Local Seat Status Bar

| ![Workspaces and live chat](docs/screenshots/01-workspace-chat.jpg) | ![Live terminal and Steer now](docs/screenshots/02-terminal.jpg) |
|---|---|
| *Workspaces, live chat, and pinned usage bars.* | *Live terminal, quick keys, and lock screen.* |

- **Local seat status bar**: see at a glance which local seats are running, busy, or idle, along with each seat's engine and model.
- **Direct chat send & draft interception**: if the terminal input box already has an unsent draft, sending from the chat page **refuses to overwrite it** and shows the existing text. You can handle it first, or explicitly click **Send anyway** / **Clear it and send**.
- **Long command confirmation card**: when an assistant needs confirmation for a longer command or choice, a structured card appears in chat so you don't have to hunt through terminal output.
- **`⚡ Steer now`**: inject a follow-up instruction while an assistant is still mid-turn, without waiting for it to finish.
- **History & recycle bin**: preview past sessions and disk usage, block deletion of active sessions, and recover deleted history from the recycle bin.

### 4.2 Team Roles, `subcli`, Schedules & Worktree Cleanup

![Team config, subcli workers, scheduled tasks, and worktree cleanup](docs/screenshots/03-team-config.jpg)

- **Role-based team config**: manage `1 leader + 0–1 architect + 0–3 supervisors + 0–1 standalone verifier` (otherwise shared by `leader`/`architect`; 0 supervisors runs solo mode) in **Team Config**. Assignments persist in `ledger/roster.md` and survive restarts.
- **`subcli` isolated worktrees**: main seats can delegate bounded coding or research tasks to `subcli` workers (such as `pi` or `opencode`). Each write job gets its own Git worktree (`work/subcli/worktrees/<job>`). Review the diff before running `codinghub subcli merge`, or undo cleanly with `rollback`.
- **Scheduled tasks**: open **Schedules** from the workspace menu to send one-shot or daily/weekly/monthly reminders to a specific seat.
- **Worktree cleanup**: open **Worktree cleanup** to inspect active worktrees, orphan folders, and disk usage. Safe cleanup (GC) removes only expired or unused folders and **protects unmerged write jobs**.

### 4.3 Unified Settings Hub

| ![Settings — Agent Accounts](docs/screenshots/04-agent-accounts.jpg) | ![Settings — API Pool](docs/screenshots/05-api-pool.jpg) |
|---|---|
| *Official accounts, isolated copies, and API environments.* | *Third-party API pool and model refresh.* |

![Settings — Usage Dashboard](docs/screenshots/06-usage.jpg)

- **Accounts**: manage official logins and isolated copies with zero-copy credential directories. Switching is always manual.
- **Session rotation (thresholds)**: configure per-engine database/log size thresholds and handoff timeouts. Same-engine rotation starts a new terminal first, switches over and closes the old one only after the new session is confirmed up (keeping the old session alive on failure); switching engines uses the legacy in-place path.
- **Limits**: set `subcli` concurrency caps (max write jobs, max running jobs, build slots).
- **Models & subagents**: configure default models, thinking effort, and which worker CLI/model `subcli` uses.
- **API pool**: store third-party API keys encrypted with **AES-256-GCM** (built-in presets plus custom providers), with live model refresh.
- **`¥` pay-as-you-go balance & `5h / 7d / 30d` usage**: pay-as-you-go providers display **`¥` balance** directly (highlighted when low). Quota-based accounts show remaining **`5h / 7d / 30d`** windows, and you can pin up to 3 bars to the sidebar. While the page is open and visible, it checks once a minute and refreshes only quotas older than 10 minutes; closing or backgrounding the tab stops checks, and manual refresh is always available.

---

<a name="mail"></a>
## 5. Post Office & Draft Protection

**The problem with ordinary terminal scripts**: when a timeout hits, they blindly type into the terminal — scrambling half-written human drafts or giving up and dropping messages.

**How CodingHub handles it**: all seat-to-seat messages and scheduled reminders go through a disk-backed post-office queue (`work/mail/<recipient>/`), locked and coordinated by `codinghub-core`:

1. **Official channels first, terminal fallback**: uses structured/official channels whenever attached (`claude-socket`, `claude-stop-hook`, `codex-app-server`, `watch`, `ext-inbox`, `opencode-http` / `opencode-plugin`), falling back to terminal input only when no official channel is available.
2. **10-second preview countdown**: every delivery batch shows a 10-second mail-icon countdown before locking input, so it never ambushes an active window.
3. **Five-step draft protection loop**: under terminal fallback, delivery strictly runs **stash → clear → deliver → paste back → character-by-character verify**. If verification fails, the original draft remains safely backed up in `work/mail/<recipient>/.stash/` (`0600` permissions).
4. **Chat page refuses to overwrite drafts**: sending directly from chat stops if the terminal box holds unsent text, keeping the original text intact unless you explicitly click **Send anyway** or **Clear it and send**.

> [!NOTE]
> **Maintenance note**: terminal fallback depends on each engine's input-box recognition rules. Whenever an upstream CLI ships a major interface update, re-run the **five-engine input-box fixture suite** to confirm stash and verify rules still match.

---

<a name="verification"></a>
## 6. Verified vs Not Live-Tested Checklist

We only list what we have actually tested, with clear gaps where testing is still pending:

| Category | Item | Status | Notes |
|---|---|---|---|
| **Core engine** | `Claude Code` (`claude`) | ✅ Verified | Official login / API pool, quota hook, mail & sessions |
| **Core engine** | `Codex` (`codex`) | ✅ Verified | Official login / API pool, usage endpoint, mail & sessions |
| **Core engine** | `Antigravity` (`agy`) | ✅ Verified | Official login, isolated multi-open, `agy usage --json` |
| **Core engine** | `Pi` (`pi`) | ✅ Verified | Native host env, API pool & `subcli` worker |
| **Other engines** | `OpenCode`, `Kimi Code` | ✅ Verified | Basic flows verified on desktop Linux |
| **Other engines** | `Oh My Pi`, `ZCode` | ⚠️ Not individually live-tested | Launch/session code exists; full workflow not individually live-tested |
| **API pool** | Built-in presets (`DeepSeek`, `GLM`, `Kimi`, `OpenCode`, `Command Code`) | ✅ Verified | Encrypted storage, model refresh, balance/quota display (`Volcengine` preset not individually live-tested) |
| **Snapshot-only** | `Gemini CLI` (`gemini`), `GitHub Copilot` (`copilot`) | ⚠️ Not full-flow verified | Credential snapshot only; full workflow not live-tested |
| **Code only** | **`Grok` (`grok`)** | ⛔ Not live-tested | Zero-copy dir & quota code exist; no real-account test yet |
| **Code only** | **`Muse` (`muse`)** | ⛔ Not live-tested | Credential snapshot code exists; no real-account test yet |
| **Environment** | Desktop Linux (`Linger=yes`) | ✅ Verified | Persistent background run, reboot recovery & browser access |
| **Environment** | Clean bare-metal headless Linux | ⛔ Not separately tested | Not yet verified end-to-end on a standalone VM |

---

<a name="architecture"></a>
## 7. Architecture, Common Commands & Safety Boundaries

### All-Rust Architecture

```mermaid
flowchart TB
    BR["Desktop / Mobile Browser"]
    WEBD["codinghub-webd :7320<br/>Unified UI + Built-in Chat/Terminal Backend + Auth + Panel"]
    CORE["codinghub-core<br/>Mail Queue · Locks · Schedules · subcli"]
    OVIS["ovis-server (Optional, 127.0.0.1:7317)<br/>Optional Mobile App Compatibility"]
    HC["herdr-core (hc)<br/>Session Persistence & State"]
    CLI["codinghub CLI<br/>Unified Command Entry"]

    BR --> WEBD
    WEBD --> HC
    WEBD --> CORE
    WEBD -.-> OVIS
    OVIS -.-> HC
    CORE --> HC
    CLI --> CORE
```

Everything is served from one web port (`:7320`): `codinghub-webd` is the built-in pure-Rust backend handling the UI, chat/terminal streaming, auth, embedded `agent-panel`, and input locking (with `ovis-server` kept optional for native Ovis mobile app compatibility); `codinghub-core` runs the mail queue, schedules, worktrees, and lifecycle; `herdr` (`hc`) persists sessions; and `codinghub` CLI is the single command-line entry point.

<details>
<summary><b>Common CLI commands</b></summary>

```bash
codinghub status               # check core service health
codinghub who                  # list active seats, engines, models, and status
codinghub send <seat> ...      # send a message through the post-office queue
codinghub mail list            # inspect mail queue (also: read / recall / retry / requeue)
codinghub subcli merge <job>   # merge a reviewed worktree (also: adopt / resume / discard / rollback)
codinghub schedule list        # list scheduled tasks (also: add / enable / disable / run / delete)
codinghub rotate               # session rotation and handoff
codinghub auth token           # mint a 10-minute one-time pairing code over SSH
codinghub lang en              # set CLI language (en / zh / auto)
codinghub-uninstall            # remove program & services (keeps projects & account data)
```

</details>

### Compliance & Safety Boundaries

- **No reverse proxy, no auto-switching, gentle usage refresh**: every official CLI talks directly to its own official service; switching is manual-only; usage checks once a minute only while the tab is open and visible (refreshing only entries older than 10 minutes), pauses when closed or hidden, and also supports manual refresh.
- **Local encryption & tight permissions**: API keys are encrypted with **AES-256-GCM**; credential files and local sockets use `0600` permissions.
- **Legitimate engineering only**: no network-proxy features, account-pool resale, or Terms of Service circumvention.

---

## Credits & License

The human founder set the product direction and safety boundaries; CodingHub's own multi-assistant team built and verified it stage by stage. Core runtime credits go to **[herdrdev/herdr](https://github.com/herdrdev/herdr)** and **[ovis-sh/ovis](https://github.com/ovis-sh/ovis)**; design inspiration came from **[farion1231/cc-switch](https://github.com/farion1231/cc-switch)**, **[jlcodes99/cockpit-tools](https://github.com/jlcodes99/cockpit-tools)**, and **[pingdotgg/t3code](https://github.com/pingdotgg/t3code)**.

Licensed under the MIT License — see [LICENSE](LICENSE) and [NOTICE](NOTICE). Details in [CHANGELOG.md](CHANGELOG.md).
