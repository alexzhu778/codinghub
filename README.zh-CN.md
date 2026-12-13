<div align="center">

# ⚡ CodingHub

**在一台 Linux 电脑上，用浏览器同时指挥多个 AI 编程助手协同干活。**

![Release](https://img.shields.io/badge/Release-v5.0.0-blue)
![Platform](https://img.shields.io/badge/Platform-Linux%20x86__64-2ea44f)
![Stack](https://img.shields.io/badge/Stack-Node%2022%2B%20%26%20Rust-informational)
![License](https://img.shields.io/badge/License-MIT-yellow)

[English](README.md) | **简体中文**

[快速开始](#quickstart) · [统一界面导览](#ui) · [架构](#architecture) · [防撞车邮局](#mail) · [subcli 工作树](#subcli) · [合规与防封](#compliance) · [引擎兼容表](#matrix) · [致谢](#credits) · [路线图](#roadmap)

![CodingHub 统一 Web 工作台 — :7320 左侧工作区、实时聊天与钉选用量栏](docs/screenshots/01-workspace-chat.jpg)

<sub>截图使用演示数据</sub>

</div>

---

## 🧭 CodingHub 是什么

CodingHub 让你在自己的一台 Linux 电脑上，通过**一个网页（`:7320`）**同时管理多个 AI 编程助手（Claude Code、Codex、Antigravity、Kimi、Pi、OpenCode 等）：

- **分工明确，不是开一堆杂乱窗口** —— 有人负责定方案和盯进度，有人在独立分支里写代码，还可以配一位独立验收员把关。
- **官方账号与第三方 API 都能用** —— 既能把自己的官方账号隔离开方便手动切换，也能集中管理第三方 API（智谱 GLM、DeepSeek、Kimi 或自定义接口），在设置里一键改模型、看余量。
- **关掉网页，活也照样继续** —— 所有会话都在你的 Linux 本机后台运行，电脑或手机随时重新连上，查看实时进度、中途插话或翻看历史记录。

**CodingHub 明确不做的事：** 不提供任何 AI API 反向代理或号池中转，不做自动/定时轮换切号（仅手动切换），且**仅支持 Linux x86_64**（不提供 macOS / Windows / ARM64 构建）。

---

<a name="quickstart"></a>
## 🚀 快速开始（Linux x86_64）

### 安装前准备

- **系统与架构**：**仅支持 Linux x86_64**（预编译二进制面向 `glibc 2.31+`；已在 Debian 12 与 Ubuntu 22.04 干净环境验证，`v4.9.2` 升级已在 Ubuntu 24.04 验证）。
- **基础工具**：Node.js **`>= 22.13`**（需内置 `node:sqlite`）、`curl`、`ss`（`iproute2`）、`tar`。
- **必需运行底座**：
  - **[herdr-core](https://github.com/herdrdev/herdr)**（已验证 `hc 0.1.21`）—— 终端持久化与 Agent 状态引擎。
  - **[Ovis](https://github.com/ovis-sh/ovis)**（已验证 `ovis-server v0.5.16`，仅监听 `127.0.0.1:7317`）—— 终端与聊天流后端。
  - 缺失任一底座时，`install.sh` 支持自动安装已验证固定版本（交互确认或传 `--yes`）；如希望自行安装，可传 `--no-deps`，缺失时会中止并打印可直接复制的安装命令。已安装版本绝不覆盖或降级。
- **可选依赖**：`tmux`（仅在 `subcli` 选用 `backend: tmux` 时需要；默认后端为 `herdr`）、`systemd --user`（无 systemd 容器/主机自动降级，或传 `--autostart=none`）、`agy >= 1.5.22`（用于 Antigravity 官方 `agy usage --json` 查额）。
- **仅从源码构建时需要**：`bun`（构建 `web/dist/`）与 `cargo`（编译 `agent-panel`）。

### 三条命令安装启动

从 [Releases](https://github.com/alexzhu778/codinghub/releases) 下载 `codinghub-v5.0.0-linux-x86_64.tar.gz`，执行：

```bash
tar -xzf codinghub-v5.0.0-linux-x86_64.tar.gz
cd codinghub-v5.0.0-linux-x86_64
./install.sh --yes --start
```

> [!IMPORTANT]
> **装完请马上登录并改密码。** 浏览器打开 `http://<你的机器>:7320`，使用默认管理员账号 **`admin` / `111111`** 登录。全新安装的首台浏览器必须在强制弹窗中修改密码（禁止保留 `111111`），改密完成后自动免配对码加入永久设备白名单。

- 希望手动安装 `hc` 与 `ovis-server`？运行 `./install.sh --no-deps --start`。
- 无 `systemd --user` 环境？`install.sh` 会自动检测并降级（或显式传 `--autostart=none`）。
- 从源码仓库直接构建？在仓库根目录运行 `./install.sh --build-panel --start`（需要 `bun` 与 `cargo`）。

<details>
<summary><b>Linux <code>inotify</code> 上限调优（多 Agent 工作区建议配置）</b></summary>

Debian/Ubuntu 默认 `fs.inotify.max_user_instances=128`，多席位加 `subcli` 并行时容易触发 `EMFILE`。建议调高并持久化：

```bash
echo 'fs.inotify.max_user_instances=512' | sudo tee /etc/sysctl.d/99-codinghub-inotify.conf
sudo sysctl --system
```

</details>

<details>
<summary><b>首机免配对引导与后续设备配对机制</b></summary>

全新安装的首台浏览器在完成强制改密后自动加入永久白名单；若管理员已提前通过 SSH（`codinghub-auth`）改密，首台浏览器可直接登录。后续每台新设备均须走两步配对：由已授权设备生成 10 分钟一次性 6 位配对码，或经 SSH 运行 `codinghub-auth token` 签发。

</details>

---

<a name="ui"></a>
## 🧩 三合一统一界面导览（`:7320`）

CodingHub v5.0.0 将工作区、聊天/终端会话、团队治理与账号/API/用量设置收敛为一个自适应桌面与手机键盘的统一 Web 应用。

### 1. 工作区、实时聊天与 PTY 终端

| ![左侧工作区与实时聊天界面及钉选用量栏](docs/screenshots/01-workspace-chat.jpg) | ![实时 PTY 终端、立即插话与快捷键条](docs/screenshots/02-terminal.jpg) |
|---|---|
| *工作区（聊天 / 项目双模式）、实时聊天与钉选用量栏。* | *实时 PTY 终端、立即插话、TUI 快捷键与防撞锁屏。* |

- **聊天 / 项目双模式工作区**：侧边栏直接管理轻量聊天目录与受控多 Agent 项目（`ledger/`、`work/stages/`、`.agents/skills/`、`repo/`）；切换模式仅安全替换 `AGENTS.md` 与对应 skill，不触碰业务代码。
- **实时聊天与 PTY 终端**：每个会话同时提供结构化聊天视图与原生 PTY 终端，内置 **⚡ 立即插话**、TUI 快捷键条、邮局投递防撞锁屏与草稿抢救，并对运行中的 `subcli` 窗格启用只读保护。
- **历史会话预览与回收站**：支持首尾句预览、磁盘占用查看与宿主存活进程判活（防止误删活跃会话）；删除的历史会话先进入可恢复回收站，避免误删不可逆。
- **侧栏钉选用量栏**：可在首页左侧栏固定最多 3 条常用 OAuth 账号或 API 供应商额度条，随时一览余量。

### 2. 团队配置、计划任务与工作树清理

![项目团队配置：动态席位、subcli 工人池、计划任务与工作树巡检](docs/screenshots/03-team-config.jpg)

- **动态席位编排**：统一维护 `ledger/roster.md`（`1 leader + 0–3 supervisor + 0–1 verifier`，0 位 supervisor 自动进入独奏模式），并持久化在职席位账户环境，复活与整机重启均原样恢复。
- **同终端跨引擎会话新生（`/new`）**：通过 `work/handoffs/<名字>/LATEST.md` 在原终端无缝切换引擎、模型或思考等级，新生全程锁屏防误触并自动收尾旧会话。
- **计划任务与工作树巡检 GC**：支持一次性与周期性定时邮局任务（`once_at` / `once_delay` / `daily` / `weekly` / `monthly`），并提供一键安全工作树 GC（自动保护未合并写任务）。

### 3. 统一设置中心

| ![设置 — Agent 账户：官方 OAuth、隔离副本与专用 API 环境](docs/screenshots/04-agent-accounts.jpg) | ![设置 — API 池：内置与自定义第三方供应商及实时刷新模型](docs/screenshots/05-api-pool.jpg) |
|---|---|
| *Agent 账户 — 官方 OAuth、隔离副本与专用 API 环境。* | *API 池 — 内置与自定义供应商、实时刷新可用模型。* |

![设置 — 用量总表：跨 OAuth 账号与第三方 API 供应商按需刷新](docs/screenshots/06-usage.jpg)

- **权限与模型**：统一配置默认启动权限（`full_access` 与自定义参数），并支持按引擎批量下发默认模型与思考等级。
- **Agent 账户**：清晰区分官方 OAuth 账号、隔离副本与 Claude / Codex 专用 API 环境；`pi`、`omp`、`opencode`、`copilot` 统一走原生宿主环境启动，稳定零拷贝。
- **API 池**：AES-256-GCM 加密集中管理第三方 API 密钥（内置中英双语供应商预设 + 用户自定义供应商）、实时刷新模型列表、过期警告徽标与分引擎模型/思考等级映射。
- **GitHub 账号与用量总表**：支持设备码或 PAT 管理 GitHub 账号、单轮去重按需刷新用量，以及在设置页直接查看/撤销已授权白名单设备。

---

<a name="architecture"></a>
## 🏗️ 架构

```mermaid
flowchart TB
    BR["桌面 / 手机浏览器"]
    GW["CodingHub 网关 :7320<br/>统一前端 (web/dist) + 鉴权 + ws-gate + 守护内核"]
    OVIS["ovis-server (127.0.0.1:7317)<br/>聊天与终端流后端"]
    AP["agent-panel（内置 Rust）<br/>0600 Unix Domain Socket<br/>账号 · API 池 · 会话 · 用量"]
    CORE["herdr-core (hc)<br/>会话持久化与 subcli 默认后端"]
    ZCD["零拷贝账号目录<br/>antigravity / claude / codex / kimi / grok"]
    SUB["subcli 隔离 Git 工作树<br/>herdr（默认）或私有 tmux -L codinghub"]

    BR --> GW
    GW --> OVIS
    GW --> AP
    OVIS --> CORE
    GW --> CORE
    GW --> SUB
    AP --> CORE
    AP --> ZCD
```

单端口（`:7320`）入口：CodingHub 直接提供统一前端、浏览器鉴权与邮局 `ws-gate` 帧边界真锁，向本机 `ovis-server`（`127.0.0.1:7317`）代理终端/聊天流，并通过 `0600` Unix Domain Socket 连接内置 Rust `agent-panel`。所有协作命令（`codinghub send/mail/who/subcli/schedule/mcp/...`）统一由全局 `codinghub` CLI 与守护内核提供，目标项目不再铺设 `scripts/` 副本。

---

<a name="mail"></a>
## 📬 防撞车邮局投递

普通终端注入脚本只会在超时后盲目灌字，极易打断人工输入或与运行中的 Agent 撞车。CodingHub 将所有 Agent 间消息与看门狗通知收口到落盘邮局队列（`work/mail/<收件人>/`），采用 `node:sqlite` 内核级互斥锁（零副文件、进程异常退出即刻释锁）与四层防护：

- **① 6 家官方硬通道优先，PTY 仅作兜底**：优先走 Claude（`claude-socket` / `claude-stop-hook`）、Codex（`app-server`）、Antigravity（后台 `watch`）、OpenCode（`HTTP` / `plugin`）与 Pi/OMP（`ext-inbox`），仅在无硬通道时回退 PTY 读屏。
- **② 代理层真输入锁（`ws-gate`）**：投递临界区在 `:7320` 网关按精确 WebSocket 帧边界锁住输入，不打乱人类未发送草稿。
- **③ 统一 10 秒邮件图标预告**：每批投递前统一展示 10 秒倒计时提示，不突袭正在交互的终端。
- **④ 兜底暂存回贴闭环**：PTY 兜底严格执行「暂存 → 清空 → 投递 → 贴回 → 核对」，核对未过时草稿留盘于 `work/mail/<收件人>/.stash/`（`0600`）可随时找回。

**诚实边界**：PTY 兜底依赖各引擎输入框识别规则；若上游 CLI 出现大幅 TUI 改版，需重跑五引擎输入框回归套件验证或更新选择器。

---

<a name="subcli"></a>
## 🌿 `subcli` — 隔离 Git 工作树与多 CLI 工人池

`subcli` 让高阶主会话（`leader` / `supervisor`）专注架构、审 diff 与实证，将边界明确的编码与调研任务按波次异步派发给更经济或专精的子 CLI（`pi`、`opencode`、`codex`、`claude` 等）。

- **双终端后端与只读保护**：默认采用 **`herdr` 后端**，并保留 **`tmux`（`tmux -L codinghub`）** 可选（在 `ledger/roster.md` 的 `## subcli` 区块配置 `backend: herdr|tmux`）。`:7320` 界面自动将活跃 `subcli` 窗格设为只读，防误输入干扰。
- **隔离工作树与动态端口**：每个写任务独占 `work/subcli/worktrees/<job>` 工作树与 `subcli/<job>` 分支，自动分配 `CODINGHUB_WORKTREE_PORT`，支持 `.worktreeinclude` 安全播种（带体积与文件数预算）、`worktree_setup`/`worktree_teardown` 钩子及共享 `work/subcli/cargo-target/` Rust 缓存。
- **审 diff 合入、接管与无损回滚**：主会话审阅 diff 后使用 `codinghub subcli merge` / `resume` / `discard` 逐项收口；父席失联或额度耗尽时可由 `leader` 执行 `codinghub subcli adopt` 接管；已合入任务可经 `codinghub subcli rollback <job> [--dry-run]` 无损回滚。
- **单源能力策略**：`config/subcli-policy.toml` 限制只读任务仅可访问五个非治理目录（`repo/`、`ref/`、`download/`、`tmp/`、`release/`），写任务强制断网；使用 `pi` 联网只读调研时，可选装 `pi install npm:pi-web-access`（自动注入 `PI_WEB_ACCESS_RETRIEVAL_ONLY=1`，未装时优雅降级零报错）。

---

<a name="compliance"></a>
## 🛡️ 合规与防封设计

> [!IMPORTANT]
> **从设计上防封。** CodingHub 绝不伪造官方客户端 User-Agent，绝不触碰逆向计费/配额接口，也绝不跑后台 `setInterval` 轮询。所有凭据零拷贝：原生 CLI 始终原地持有自己的认证文件。

- **零伪造、零逆向、零后台轮询**：额度视图仅在用户显式操作时按需刷新（带单轮去重）。
- **五平台声明式零拷贝账号目录（`antigravity` / `claude` / `codex` / `kimi` / `grok`）**：原生 CLI 原地登录与轮换凭据，绝不复制或重放旧刷新令牌；隔离 Claude 副本自动剥离宿主机 `userID` 指纹。
- **全合规原生查额渠道**：Claude 走本地 `statusLine` 钩子（`codinghub claude-statusline install`，零网络）；Antigravity 走官方 `agy usage --json`（`agy >= 1.5.22`）；Kimi 走官方 `/coding/v1/usages`；第三方 API 走各厂商官方余额/套餐接口。

> [!CAUTION]
> **合规使用与反滥用声明。** CodingHub 仅面向个人或团队在**自有** Linux 工作站与服务器上进行正当的软件工程协作与合规本地多账号隔离。
>
> **CodingHub 不包含任何 AI API 反代、号池转发或网络代理/翻墙功能**，所有 AI 请求均由官方 CLI 直连官方服务。账号切换**仅支持手动操作**，我们坚决反对且**零支持**灰产号池、商业转售分发、自动轮换切号或任何违反上游服务条款的行为。

---

<a name="matrix"></a>
## 🔌 引擎兼容性与默认配置路径

| 平台（CLI） | 鉴权与启动模式 | 运行时配置 | 查额通道（全合规） | 默认宿主配置目录 | 实测状态 |
|---|---|---|---|---|---|
| **Antigravity**（`agy`） | Google OAuth · 零拷贝目录 + 隔离多开 | 逐账号 `settings.json` | 官方 `agy usage --json`（`>= 1.5.22`） | `~/.gemini/antigravity-cli/` | 已实测（Linux 桌面） |
| **Claude Code**（`claude`） | OAuth / API 池 · 零拷贝目录 + 专用 API 环境 | `settings.json` | 原生 `statusLine` 本地 JSON（零网络） | `~/.claude/` | 已实测（Linux 桌面） |
| **Codex CLI**（`codex`） | ChatGPT OAuth / API 池 · 零拷贝目录 + 专用 API 环境 | `config.toml` + 模型目录 | 官方用量接口 / 离线 JWT 回退 | `~/.codex/` | 已实测（Linux 桌面） |
| **Kimi Code**（`kimi`） | OAuth / API Key · 零拷贝目录 + 隔离多开 | `config.toml` | 官方 `/coding/v1/usages`（中国 / 国际） | `~/.kimi-code/` | 已实测（Linux 桌面） |
| **Pi**（`pi`） | 原生宿主环境 + API 池与宿主 OAuth 只读识别 | `auth.json` / `settings.json` / `models.json` | 各厂商官方余额接口 | `~/.pi/agent/` | 已实测（Linux 桌面） |
| **Oh My Pi**（`omp`） | 原生宿主环境（宿主供应商只读） | 只读宿主配置 | 各厂商官方余额接口 | `~/.omp/agent/` | 已实测（Linux 桌面） |
| **OpenCode**（`opencode`） | 原生宿主环境 + 实时模型刷新 | `opencode.json(c)` | 各厂商官方余额 / OpenCode Go 接口 | `~/.config/opencode/` | 已实测（Linux 桌面） |
| **ZCode**（`zcode`） | 凭据快照 | `~/.zcode/cli/config.json` | 套餐徽标快照 | `~/.zcode/` | 已实测（Linux 桌面） |
| **Gemini**（`gemini`） | Google OAuth / API Key | `settings.json` + `.env` | 套餐徽标快照 | `~/.gemini/` | 仅凭据快照（未全链路实测） |
| **GitHub Copilot**（`copilot`） | 原生宿主环境 + GitHub OAuth 快照 | `config.json` | 官方 Copilot 用户接口 | `~/.copilot/` | 仅凭据快照（未全链路实测） |
| **Grok**（`grok`） | OAuth · 零拷贝目录 | `config.toml` | 官方订阅与额度接口 | `~/.grok/` | 未实测（尚无实号验证） |
| **Muse**（`muse`） | API Key / 凭据快照 | `~/.config/muse/{auth,trust}.json` | 套餐徽标快照 | `~/.config/muse/` | 未实测（尚无实号验证） |

**实测透明度**：8 家已在 Linux x86_64 实机验证（`claude`、`codex`、`agy`、`pi`、`omp`、`opencode`、`kimi`、`zcode`）；2 家仅实现凭据快照（`gemini`、`copilot`）；2 家尚未实号验证（`grok`、`muse`）。当前已知限制详见 [CHANGELOG.md](CHANGELOG.md)。

---

<details>
<summary><b>常用 CLI 命令</b></summary>

```bash
codinghub                      # 统一全局 CLI（status / who / read / send / mail / subcli / schedule / mcp / lang / rotate / revive / watchdog / claude-statusline / hc）
codinghub who                  # 查看活跃席位状态、引擎、当前运行模型、思考等级与读取时间
codinghub --lang zh            # 单次指定 CLI 语言（--lang <en|zh> 或 --language <en|zh>）
codinghub lang zh              # 持久化 CLI 语言偏好（zh | en | auto）至 ~/.config/codinghub/cli.json
codinghub claude-statusline install [--chain]  # 安装按账户隔离的 Claude 本地状态栏查额钩子
codinghub subcli merge <job>   # 审阅后合入 subcli 工作树任务（另支持 adopt / resume / discard / rollback）
codinghub schedule             # 管理定时邮局计划任务（list / add / enable / disable / run / delete）
codinghub mcp                  # 按席位最小权限暴露原生 MCP JSON-RPC 2.0 服务及配置生成器
codinghub-start                # 启动或检查 :7320 统一服务
codinghub-scaffold             # 初始化或同步受控工作区（--sync --apply）
codinghub-auth token           # 经 SSH 签发 10 分钟一次性设备配对码
codinghub-uninstall            # 卸载 CodingHub 服务与程序文件（保留 hc、Ovis、项目目录与账号/配置等用户数据）
```

如需连同账号、配置与 Ovis 数据一起删除，卸载后可手动删除 `~/.config/codinghub`、`~/.agent-panel`、`~/.local/share/ovis`、`~/.config/ovis`（卸载时传 `--purge-backups` 可一并清理 `~/.cache/codinghub`）。

</details>

<details>
<summary><b>常用环境变量与安全发布承诺</b></summary>

| 变量 | 用途 |
|---|---|
| `CODINGHUB_PREFIX` | 安装前缀，默认 `~/.local` |
| `CODINGHUB_LANG` | CLI 语言覆盖（`en` / `zh` / `auto`） |
| `INITIALIZER_PORT` / `PORTAL_PORT` | 统一监听端口，默认 `7320` |
| `CODINGHUB_SKIP_SYSTEMD` | 跳过 `systemd --user` 注册（容器、测试环境） |
| `CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `KIMI_CODE_HOME` / `GROK_HOME` | 各引擎配置目录覆盖 |

- 所有落盘密钥均以 **AES-256-GCM** 加密存储，凭据文件与 socket 权限锁定为 `0600`。
- 发行版二进制编译启用 `--remap-path-prefix`（零构建机路径）并面向 `glibc 2.31` 兼容目标构建。
- 每个发行包发布前都会自动解包并逐文件复检净度门禁，未通过绝不发布。

</details>

---

<a name="credits"></a>
## 🤖 由 CodingHub 自举构建与致谢

CodingHub 是一场公开的 AI 原生工程实验：人类创始人（[@alexzhu778](https://github.com/alexzhu778)）设定产品愿景、系统架构与全部合规红线，CodingHub 自身的多 Agent 团队按阶段逐轮完成开发、测试与独立对抗验收。

**核心运行底座与集成**
- **[herdrdev/herdr](https://github.com/herdrdev/herdr)**（`herdr-core` / `hc`）—— 终端持久化与 Agent 状态感知运行底座。
- **[ovis-sh/ovis](https://github.com/ovis-sh/ovis)**（`ovis-server` 与 Fork 的 `web/` 前端）—— 优秀的开源 Web / 移动端终端与聊天工作台。

**设计标杆与灵感来源**
- **[farion1231/cc-switch](https://github.com/farion1231/cc-switch)** —— 第三方 API 预设、Codex 模型目录与多平台运行时配置架构的重要参考。
- **[jlcodes99/cockpit-tools](https://github.com/jlcodes99/cockpit-tools)** —— 多平台账号与用量视图的早期灵感来源（已彻底移除反代中转与自动路由，专注纯本地零拷贝手动切换）。
- **[pingdotgg/t3code](https://github.com/pingdotgg/t3code)** —— 设计与工程参考。

同时感谢开源生态：`xterm.js`、`React`、`Vite`、`Bun`、`Axum`、`Rust`、`Node.js`、`tmux`、`skills.sh`。

---

<a name="roadmap"></a>
## 🗺️ 路线图与开源许可

- ✅ **v5.0.0（当前版本）** —— 基于 Ovis Fork 的三合一统一 Web 界面、统一设置中心（权限 / 模型 / Agent 账户 / API 池 / GitHub 账号 / 用量）、`pi`/`omp`/`opencode`/`copilot` 原生宿主模式、`subcli` `herdr`/`tmux` 双后端与只读视图、历史会话预览与回收站、Claude `statusLine` 安装器、`glibc 2.31` 预编译兼容以及固定版本依赖自动安装器。
- 🚧 **无头 Linux 与出口代理实测** —— 在独立虚拟机完成纯 SSH 无头 Linux 与 HTTP/SOCKS 代理环境实测并回填兼容矩阵。
- 🚧 **Docker 版本** —— 面向 Linux 宿主的双卷精简容器方案。

本项目基于 MIT 协议开源 —— 详见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)。

**更多文档**：[CHANGELOG.md](CHANGELOG.md) · [initializer/README.md](initializer/README.md) · [scripts/README.md](scripts/README.md) · [agent-panel/README.md](agent-panel/README.md)
