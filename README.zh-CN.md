<div align="center">

# ⚡ CodingHub

**Linux 原生多 AI Agent 工程指挥台 · 为你的每一个编码账号提供零拷贝控制面。**

![Release](https://img.shields.io/badge/Release-v4.7.0-blue)
![Platform](https://img.shields.io/badge/Platform-Linux%20Native-2ea44f)
![Docker](https://img.shields.io/badge/Docker-Planned-orange)
![Stack](https://img.shields.io/badge/Stack-Node%2022%2B%20%26%20Rust-informational)
![License](https://img.shields.io/badge/License-MIT-yellow)

[English](README.md) | **简体中文**

[核心特性](#features) · [三面板功能详解](#panels) · [架构总览](#architecture) · [合规设计](#compliance) · [平台矩阵](#matrix) · [快速开始](#quickstart) · [自举致谢](#credits) · [开源前辈](#acknowledgments) · [路线图](#roadmap)

![CodingHub 单端口门户总览——Ovis 面板的聊天与终端双工作区](docs/screenshots/01-ovis-workspace.jpg)

</div>

---

<a name="features"></a>
## 🧭 为什么是 CodingHub · 核心特性

- **单端口，三面板合一。** 统一网关独占 `:7320` 一个端口服务全部能力：**Ovis 面板**（可替换的 Agent 聊天/终端壳层）、`/_init/` 的**项目配置面板**（项目治理与多 Agent 编排）、内置 Rust **Agent 面板**（`/_panel/`，账号/会话/配额控制台）——Agent 面板经 `0600` Unix Domain Socket 接线，零额外监听端口。
- **S/M 双模式多 Agent 工程治理。** 单人（`S`）或舰队（`M`）皆宜：`leader` / `supervisor` / `verifier` 三角色独立对抗验收互查，单写者 `ledger/` 账本记录每个任务的结局，`work/stages/` 全程只保持一个活跃阶段，systemd 看门狗自动自愈崩溃会话。
- **跨引擎「会话新生（Session Rotation）」。** 在同一终端内原壳换引擎、换模型、换思考强度：结构化交接包 `LATEST.md`、新引擎在原壳无缝接棒、PTY 锁屏与草稿抢救、归档轻量按需检索，`--complete` 五门禁自动清理老会话。
- **五平台零拷贝账号与全合规查额。** `antigravity` / `claude` / `codex` / `kimi` / `grok` 各自拥有隔离账号目录，原生 CLI 原地持有并轮换自己的凭据——零 Token 重放、零伪造客户端、零后台轮询；配额快照只走官方通道（本地 `statusLine` 钩子、私有 `tmux -L codinghub` `/usage` 树、官方 `/coding/v1/usages` 接口、各厂商官方余额接口）。
- **双语实时联动与移动端友好。** 顶栏 `🌐 EN / 中文` 一键切换门户与全三面板、零刷新换语；Agy 长会话历史经增量分块反代突破 64 MiB 硬墙、冷切入自动落底；手机端获得紧凑胶囊下拉而非拥挤顶栏。

**CodingHub 明确不做什么：** 不做任何 AI API 反向代理或号池中转，不做任何自动化/定时切号（仅限人工手动切换），不支持 macOS / Windows——只做 Linux 原生。

<a name="panels"></a>
## 🧩 三面板功能详解与截图画廊

### ① Ovis 面板——聊天与终端工作台

![Ovis 面板工作区：聊天窗格、实时 PTY 终端与 CodingHub 门户顶栏工具条](docs/screenshots/01-ovis-workspace.jpg)

- **多 Agent 聊天与终端工作台。** 每个 Agent 会话都是一条实时 PTY 终端加同一控制台内的配对聊天窗格——多引擎并肩驱动、并肩观察。
- **左上角 `🌐 EN / 中文` 实时语言切换。** 顶栏一键切换门户语言；全三面板与 Ovis 壳层零刷新即时换语重绘。
- **手机端左右分区胶囊下拉。** ≤768px 时顶栏折叠为左右两枚胶囊下拉（面板选择 + 命令选择）——零 `☰` 汉堡图标，绝不遮挡终端。
- **`⚡ 立即插话` 与 TUI 快捷键透传。** Agent 任务运行中直接注入消息插话，不抢占终端键盘焦点；终端窗格内 TUI 快捷键照常生效。
- **Agy 长会话反代与冷切入自动落底。** 聊天历史突破 64 MiB 硬墙：反代增量分块读取流式接管；切入运行中的会话自动落到最新消息底部。
- **PTY 锁屏与草稿无回车还回。** 离席时锁屏遮罩隐藏终端输出；未发送草稿原样还回——绝不误触回车投递。
- **顶栏安全配对与看门狗实时告警条。** `🔐 安全与配对` 管理设备白名单与 10 分钟一次性配对码；实时告警条即时呈现看门狗告警。

### ② 项目配置面板（/_init/）——项目治理与脚手架

![项目配置面板总览：CodingHub 项目列表与阶段/任务状态一览](docs/screenshots/02-project-dashboard.jpg)

| ![项目配置面板铺设向导：受治理多 Agent 工作区的干跑铺设计划（落盘前先出全量计划）](docs/screenshots/03-project-init-wizard.jpg) | ![项目配置面板打开已有项目：角色漂移检测与 --sync 修复](docs/screenshots/04-project-open-config.jpg) |
|---|---|
| *铺设向导——先干跑出计划，再 --apply 落盘。* | *打开已有项目——先漂移检查，再 --sync 修复。* |

- **S/M 双模式脚手架 + 干跑铺设。** `codinghub-scaffold` 铺设受治理工作区（`ledger/`、`work/stages/`、`.agents/skills/`）：默认干跑只出全量计划，`--apply` 才落盘；目标已有 `ledger/` 一律拒绝覆盖。
- **打开已有项目与角色漂移修复。** 收编既有仓库，面板自动检测配置/角色漂移，`--sync` 一键修复——并自带保护：严禁对 CodingHub 工具箱自身仓库执行 `--sync`。
- **S/M 统一看门狗总台。** 一份看门狗账本统一承接崩溃自愈、防假闲置检测与完结销账清理；逐角色 hold 标记可只暂停该成员的自动复活。
- **三入口会话新生。** 原地按原 Agent 重生；经三级联动（引擎/模型/思考强度）换 Agent 重生；会话卡死时 `--force` 强制重生——历史交接包随时可按需从归档检索。

### ③ Agent 面板（/_panel/）——账号、实例与配额

| ![Agent 面板总览：官方 OAuth 账号卡片三列排布并带套餐徽章](docs/screenshots/05-agent-overview-oauth.jpg) | ![Agent 面板总览：第三方 API Profile 卡片四列排布并带厂商标识栏](docs/screenshots/06-agent-overview-api.jpg) |
|---|---|
| *官方 OAuth 账号——三列仪表盘。* | *第三方 API Profile——四列仪表盘。* |

- **总览仪表盘双分区。** 官方 OAuth 账号以三列卡片呈现，第三方 API Profile 以四列卡片呈现，逐卡带厂商标识栏与套餐徽章；每次刷新均为用户主动操作——零后台轮询。
- **五平台零拷贝建号与人工手动切默认。** `antigravity` / `claude` / `codex` / `kimi` / `grok` 走隔离目录建号向导；默认账号切换全程原地、纯人工——面板绝不拷贝或重放已作废的 Refresh Token。
- **单卡独立运行配置 + Pi/OMP 常驻置顶全局运行配置。** 每张账号卡自带独立运行配置；Pi 与 Oh My Pi 另有置顶全局配置卡：已启用模型 ≤10、Subagent 模型与思考强度、逐模型思考开关——移除模型卡即级联清理。
- **全合规原生配额通道。** Claude 走本地 `statusLine` 钩子；Antigravity 走私有 `tmux -L codinghub` 树内自带的 `/usage` TUI；Kimi 走官方 `/coding/v1/usages` 接口；第三方 Profile 走各厂商官方余额接口。
- **12 平台隔离多开与历史会话恢复。** 12 个可见平台均可隔离多开实例；运行中会话提供「原壳换号」与「重启会话」，历史会话提供「选鉴权恢复」或直接「恢复会话」——全程 Deny>Allow 防呆双表守卫。
- **AES-256-GCM 加密库与备份。** 落盘密钥全部 AES-256-GCM 加密、权限 `0600`，备份与恢复一条命令完成。

| ![Agent 面板启动弹窗：为新隔离实例选择平台、引擎、模型与思考强度](docs/screenshots/07-agent-launch-modal.jpg) | ![Agent 面板实例与会话：运行中实例原壳换号，历史会话一键恢复](docs/screenshots/08-agent-instances-sessions.jpg) |
|---|---|
| *启动弹窗——平台、引擎、模型、思考强度。* | *实例与会话——换号、重启、恢复。* |

<a name="architecture"></a>
## 🏗️ 架构总览

```mermaid
flowchart TB
    BR["桌面浏览器"]
    MB["手机浏览器 / Ovis App"]

    GW["CodingHub 网关 :7320<br/>鉴权 + Agy JSONL 反代 + 门户"]

    S1["Ovis 面板<br/>可替换聊天与终端壳层"]
    S2["项目配置面板 /_init/<br/>项目治理与多 Agent 编排"]
    S3["Agent 面板 /_panel/<br/>内置 Rust 控制台<br/>经 0600 Unix Domain Socket"]

    CORE["herdr-core 会话引擎"]
    ZCD["五平台零拷贝账号目录<br/>antigravity / claude / codex / kimi / grok"]
    TMUX["私有 tmux -L codinghub 配额树<br/>原生 /usage TUI 读取"]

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

一个进程、一个端口：网关负责鉴权、Agy JSONL 反代与三面板路由；会话运行在 `herdr-core` 之上，凭据始终留在五平台零拷贝账号目录内，配额快照来自私有 `tmux -L codinghub` 配额树。

<a name="compliance"></a>
## 🛡️ 合规与防风控设计

> [!IMPORTANT]
> **防风控是设计前提。** CodingHub 绝不伪造官方客户端 UA，绝不触碰逆向的内部计费接口，
> 绝不以后台 `setInterval` 定时器轮询。凭据零拷贝：你的原生 CLI 始终原地持有并轮换
> 自己的鉴权文件。

**① 零伪造、零逆向、零轮询。**
- 全代码库零伪造官方客户端 user-agent（遗留的伪造 OAuth 链路已整体移除）。
- 零逆向内部计费/查额接口——只走官方通道（见 ③）。
- 零后台 `setInterval` 轮询循环；配额视图仅在用户主动操作时刷新。

**② 五平台统一声明式零拷贝账号目录（`antigravity` / `claude` / `codex` / `kimi` / `grok`）。**
每个账号拥有独立隔离目录，原生 CLI 在其中**原地**登录并轮换凭据——面板绝不拷贝或重放已作废的 Refresh Token。`.claude.json` 中宿主机 `userID` 指纹会被自动剥离，各平台行为以可热更新的 JSON 清单交付（`~/.agent-panel/account-manifests/<agent>.json`）——改清单即生效，无需重新编译。

**③ 全合规原生配额读取。**
- **Claude**：原生 `statusLine` 钩子——纯本地 JSON，零网络。
- **Antigravity**：CLI 自带的 `/usage` TUI，读取自私有 `tmux -L codinghub` 会话。
- **Kimi**：官方 `/coding/v1/usages` 接口。
- **第三方 API Profile**：各厂商官方余额 / 编码套餐接口（GLM、Z.ai、DeepSeek、Moonshot、Kimi Coding 等）。

> [!CAUTION]
> **合规使用警示与免责声明（Responsible Use & Anti-Abuse Warning）。** CodingHub 仅面向个人/团队在**自有** Linux 工作站/服务器上开展合法软件工程协作与合规本地多账号隔离。
>
> **本项目本身完全不包含任何 AI API 反向代理、账号池中转或网络代理/梯子功能**——它只是运行在用户自有 Linux 机器上的本地工作台与配置管理工具，所有 AI 请求均由各官方 CLI 直连对应官方服务。
>
> 我们严正反对、且绝不提供任何支持地禁止将其改造或用于：灰产账号池/倒卖、商业 API 分销转售、反向代理中转或翻墙梯子工具、绕过平台配额或风控限制的滥用行为；同样**不建议、不支持且不希望任何人在本项目基础上 Fork 二次开发或魔改增加 AI 反代、号池转发或代理梯子功能**——我们坚决反对灰产，只支持合规合法的软件工程用途。
>
> **账号切换仅限人工手动（Manual-Only Account Switching）。** 账号切换必须完全由人工手动操作：多账号隔离仅用于个人合法持有多个账号时的日常手动便捷切换。我们**不建议、不支持且反对**任何基于自动化脚本/调度器实现的自动轮换切号、负载均衡，或将多账号当作「号池」使用的行为。
>
> 使用者须严格遵守各上游 AI 厂商服务条款（ToS）与所在地区法律法规；任何违规滥用行为后果自负，与本项目作者无关，作者概不提供任何支持。

<a name="matrix"></a>
## 🔌 全平台兼容与默认路径矩阵

| 平台（CLI） | 鉴权 / 多号模式 | 运行配置 | 配额通道（全合规） | 多开 / 换引擎 | 默认宿主配置目录 | 覆盖环境变量 |
|---|---|---|---|---|---|---|
| **Antigravity**（`agy`） | Google OAuth · 零拷贝目录 | 每账号独立 `settings.json`，绝不软链 | 原生 `/usage` TUI，经私有 `tmux -L codinghub` | 零拷贝原地切默认 + 隔离多开 | `~/.gemini/antigravity-cli/` | `HOME`、`AGY_SHIM_BYPASS` |
| **Claude Code**（`claude`） | OAuth / API Key · 零拷贝目录 | 种子复制 `settings.json`，剥离第三方 env 键 | 原生 `statusLine` 本地 JSON，零网络 | 零拷贝原地切默认 + 隔离多开 | `~/.claude/`（+ `~/.claude.json`） | `CLAUDE_CONFIG_DIR`、`CLAUDE_SHIM_BYPASS` |
| **Codex CLI**（`codex`） | ChatGPT OAuth / API Key · 零拷贝目录 | `config.toml` + 可编辑模型目录 | 官方用量接口，离线本地 JWT 兜底 | 零拷贝原地切默认 + 隔离多开 | `~/.codex/` | `CODEX_HOME`、`CODEX_SHIM_BYPASS` |
| **Kimi Code**（`kimi`） | OAuth / API Key · 零拷贝目录 | `config.toml` 含 `[thinking]` / `[secondary_model]` | 官方 `/coding/v1/usages`（国内与全球） | 零拷贝原地切默认 + 隔离多开 | `~/.kimi-code/`（兜底 `~/.kimi/`） | `KIMI_CODE_HOME`、`KIMI_SHIM_BYPASS` |
| **Grok**（`grok`） | OAuth · 零拷贝目录 | `config.toml` | 官方订阅与额度接口 | 零拷贝原地切默认 + 隔离多开 | `~/.grok/` | `GROK_HOME`、`GROK_SHIM_BYPASS` |
| **Pi**（`pi`） | 第三方 API Key Profile | `auth.json` / `settings.json` 直写 | 官方厂商余额接口（GLM / Z.ai / DeepSeek / Moonshot / Kimi Coding 等） | Provider 级联同步 + 隔离实例 | `~/.pi/agent/` | 逐实例 `HOME` |
| **OpenCode**（`opencode`） | 第三方 API Key Profile | `opencode.json(c)` | 有公开接口的厂商官方余额通道 | 隔离实例 | `~/.config/opencode/` | 逐实例 `HOME` |
| **Gemini**（`gemini`） | Google OAuth / API Key | `settings.json` + `.env` | 套餐徽章快照，不实时轮询 | 隔离实例 | `~/.gemini/` | `GEMINI_API_KEY`、`GOOGLE_GEMINI_BASE_URL`、`GEMINI_MODEL` |
| **GitHub Copilot**（`copilot`） | GitHub OAuth 快照 | `config.json` + providers 文件 | 官方 Copilot 用户接口 | 隔离实例 | `~/.copilot/` | 逐实例 `HOME` |
| **ZCode**（`zcode`） | 凭据快照，桌面 App 与 CLI 共享 `~/.zcode/v2` | `~/.zcode/cli/config.json` | 套餐徽章快照，不实时轮询 | 隔离实例 | `~/.zcode/` | 逐实例 `HOME` |

> `omp`（Oh My Pi）与 Pi 同族同管线，独立目录 `~/.omp/agent/`。

**CLI 启动程序如何被找到——你的 `PATH` 又如何保持原样。** 启动器沿 `PATH` 查找（其中通常已含 `~/.local/bin`）；唯一兜底是 Kimi Code v2 的自带二进制 `~/.kimi-code/bin/kimi`，CodingHub 绝不改写你的全局 `PATH`。安装时，`install.sh` 收集宿主机上真实存在的用户态 `bin` 目录——`~/.local/bin`、`~/.kimi-code/bin`、`~/.npm-global/bin`、`~/.cargo/bin`、`~/.volta/bin`、`~/.local/share/pnpm`，以及 `$PATH` 中实际存在的 `nvm` / `fnm` / `volta` node `bin`——去重后写入 `codinghub.service` 的 `Environment=PATH=` 行，让 systemd 拉起的会话看到你所装的全部工具。

<a name="quickstart"></a>
## 🚀 快速开始（Linux 原生）

**运行前提。** Linux x86_64 / arm64；`PATH` 上的 Node.js 22+（无警示 `node:sqlite` 需 ≥ 22.13）；单独安装的 `herdr-core` / `hc`（会话发现与 M 模式桥接依赖它）；Ovis（`ovis-server`）可选——在场时门户经 `127.0.0.1:7317` 反代；`tmux` 用于 Antigravity 原生 `/usage` 监控；推荐 `systemd --user`（容器与测试可用 `CODINGHUB_SKIP_SYSTEMD=1` 跳过）。

1. **获取离线包**：在 [Releases](https://github.com/alexzhu778/codinghub/releases) 下载对应架构的包，例如 `codinghub-v4.7.0-linux-x86_64.tar.gz`。
2. **解压并安装**（一条命令，无需 sudo）：

   ```bash
   tar -xzf codinghub-v4.7.0-linux-x86_64.tar.gz
   cd codinghub-v4.7.0-linux-x86_64
   ./install.sh --no-apt --start
   ```

   从源码构建？在仓库内改跑 `./install.sh --build-panel --start` 即可。
3. **打开** `http://<你的主机>:7320`，用默认管理员账号登录：**`admin` / `111111`**。

**首台设备，免 SSH。** 全新安装的实例会直接把第一台完成登录的浏览器设备加入白名单——无需配对仪式。请立即在顶栏「🔐 安全与配对」修改默认密码。此后的每台新设备都需两步配对：由已授权设备生成 10 分钟一次性配对码，或经 SSH 执行 `codinghub-auth token`。一旦全撤销（或设备丢失），免 Token 引导通道永久锁闭——恢复须走 SSH 或重装。

<details>
<summary><b>常用 CLI 命令</b></summary>

```bash
codinghub-start        # 启动 / 查看统一 :7320 服务
codinghub-scaffold     # 脚手架铺设受治理的多 Agent 项目工作区
codinghub-auth token   # 经 SSH 签发 10 分钟一次性配对 Token
codinghub-uninstall    # 干净卸载用户级部署
```

</details>

<details>
<summary><b>关键环境变量</b></summary>

| 变量 | 用途 |
|---|---|
| `CODINGHUB_PREFIX` | 安装前缀，默认 `~/.local` |
| `INITIALIZER_PORT` / `PORTAL_PORT` | 统一监听端口，默认 `7320` |
| `CODINGHUB_SKIP_SYSTEMD` | 跳过 systemd user-unit 配置（容器、测试用） |
| `CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `KIMI_CODE_HOME` / `GROK_HOME` | 各 Agent 配置目录覆盖（见上表） |

</details>

<details>
<summary><b>安全与隐私发布承诺</b></summary>

- 落盘密钥全部以 **AES-256-GCM** 加密；凭据文件与 socket 权限 `0600`。
- Release 二进制以 `--remap-path-prefix` 链接，**产物内零构建机本机路径**。
- 每个发版 `.tar.gz` 发布前自动**拆包终审**、逐文件校验纯净度——不过门禁的包绝不交付。

</details>

<a name="credits"></a>
## 🤖 由 CodingHub 自己构建（AI 原生工程自举）

CodingHub 是一场公开进行的 AI 原生工程实验：人类创始人定下构想、系统架构与每一次合规拍板——CodingHub 自身的 M 模式多 Agent 团队则全程自举了整个工程，逐阶段完成编码、测试与独立对抗验收。

| 角色 | 是谁 |
|---|---|
| **人类架构师 & 创始人（Human Architect & Creator）** | [@alexzhu778](https://github.com/alexzhu778)——产品构想、系统架构、合规拍板与真机验收 |
| **Leader** | Gemini 4 Neon |
| **Supervisor** | GLM-5.4 |
| **Verifier** | Kimi K3.1 Pro |

<a name="acknowledgments"></a>
## 🙏 致谢开源前辈

CodingHub 站在开源巨人的肩膀上——集成什么、受谁启发，一一坦荡列明。

**核心运行底座与集成**

- **[herdrdev/herdr](https://github.com/herdrdev/herdr)**（`herdr-core` / `hc`）——CodingHub 的核心终端持久化与 Agent 状态感知运行底座。
- **[devswha/ovis](https://github.com/devswha/ovis)**——优秀的开源 Web / 移动端终端与聊天界面壳层（CodingHub 单端口门户默认人类交互层，亦是原生语言/设备白名单的对接对象）。

**架构对标与设计灵感**

- **[farion1231/cc-switch](https://github.com/farion1231/cc-switch)**——Agent 面板第三方 API 预设、Codex 模型目录与多平台运行配置架构的重要对标与设计灵感来源。
- **[jlcodes99/cockpit-tools](https://github.com/jlcodes99/cockpit-tools)**——Agent 面板最初的多平台账号管理与额度看板形态受 Cockpit Tools 启发并重构，随后主动移除了本地中转反代与自动路由，专注纯本地零拷贝手动切换与原生 CLI 登录合规路线。
- **[pingdotgg/t3code](https://github.com/pingdotgg/t3code)**——部分工程思路与架构设计的学习参考。

同时衷心感谢 `xterm.js`、`React`、`Vite`、`Axum`、`Rust`、`Node.js`、`tmux` 与 `skills.sh` 等开源社区生态。

<a name="roadmap"></a>
## 🗺️ 路线图与许可证

CodingHub 只专注 **Linux 原生版 + 规划中的 Docker 版**——路线图上没有 macOS / Windows 构建。

- ✅ **v4.7.0（当前）**——五平台零拷贝账号目录、会话新生、全三面板中英实时语言联动、双语可视化主页、手机紧凑顶栏。
- 🚧 **Docker 版**——双卷极简容器架构：CodingHub 本体进镜像 `/opt/codinghub`，`$HOME` 命名卷承载你自装的 CLI 与状态，`/workspace` 映射业务项目，`tmpfs /tmp`。
- 🔭 **邮件交换机（Mail Switcher）**——下一代统一异步收件箱，承接 Agent 之间与人对 Agent 的异步通信。

本项目基于 MIT License 开源——详见 [LICENSE](LICENSE)。

**更多文档：** [initializer/README.md](initializer/README.md) · [scripts/README.md](scripts/README.md) · [agent-panel/README.md](agent-panel/README.md) · [CHANGELOG.md](CHANGELOG.md)
