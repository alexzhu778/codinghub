<div align="center">

# ⚡ CodingHub

**Linux 原生多 AI Agent 工程指挥台 · 为你的每一个编码账号提供零拷贝控制面。**

![Release](https://img.shields.io/badge/Release-v4.9.2-blue)
![Platform](https://img.shields.io/badge/Platform-Linux%20Native-2ea44f)
![Docker](https://img.shields.io/badge/Docker-Planned-orange)
![Stack](https://img.shields.io/badge/Stack-Node%2022%2B%20%26%20Rust-informational)
![License](https://img.shields.io/badge/License-MIT-yellow)

[English](README.md) | **简体中文**

[核心特性](#features) · [三面板功能详解](#panels) · [架构总览](#architecture) · [邮局系统](#mail) · [subcli 异步工作树](#subcli) · [合规设计](#compliance) · [平台矩阵](#matrix) · [快速开始](#quickstart) · [自举致谢](#credits) · [开源前辈](#acknowledgments) · [路线图](#roadmap)

![CodingHub 单端口门户总览——Ovis 面板的聊天与终端双工作区](docs/screenshots/01-ovis-workspace.jpg)

</div>

---

<a name="features"></a>
## 🧭 为什么是 CodingHub · 核心特性

- **📬 邮局防撞车系统（Anti-Collision Post Office）与 6 家官方硬通道。** 所有 Agent 间通信与看门狗通知统一落盘到邮局队列（`work/mail/<收件人>/`），优先投递当时可用的最高优先级官方硬通道——Claude（`claude-socket` / `claude-stop-hook`）、Codex（`app-server`）、Antigravity（后台 `watch`）、OpenCode（`HTTP` / `plugin`）、Pi/OMP（`ext-inbox` 扩展）——仅在无硬通道时回退 PTY 读屏；`ws-gate` 代理层真锁、统一 10 秒邮件图标预告、完整「暂存 → 清空 → 投递 → 贴回 → 核对」闭环保护未发送草稿，原子 `C###` 领号与类型化协作协议杜绝并发重号与跨角色冒用。
- **🌿 `subcli` 隔离 Git 工作树与多 CLI 异步工人池。** 顶配主会话（`leader` / `supervisor`）专注架构、审 diff 与实证，边界清晰的编码与检索任务按文件边界分波异步派发给可配置的异构子 CLI（如 `pi`、`opencode`、`codex`、`claude`）。每个写任务独占 `work/subcli/worktrees/<job>` 工作树（分支 `subcli/<job>`）与私有 `tmux -L codinghub` 窗格，前端依赖按 `worktree_seed` 播种，Rust 任务共享 `work/subcli/cargo-target/` 编译缓存——多波写任务绝不污染主树。主会话逐项审 `git diff` 并用 `merge` / `resume` / `discard` 独立收口，父席额度耗尽或失联时可用 `adopt` 无缝转交。
- **单端口，三面板合一。** 统一网关独占 `:7320` 一个端口服务全部能力：**Ovis 面板**（可替换的 Agent 聊天/终端壳层）、`/_init/` 的**项目配置面板**（项目治理与多 Agent 编排）、内置 Rust **Agent 面板**（`/_panel/`，账号/会话/配额控制台）——Agent 面板经 `0600` Unix Domain Socket 接线，零额外监听端口。
- **S/M 彻底大一统的单骨架动态席位编排。** 1 位必选 `leader` + 0–3 位动态 `supervisor` + 0–1 位可选 `verifier` 共享单一席位合同并独立对抗验收：`leader` 是唯一总设计师、唯一 `ledger/` 写者与唯一面向 `human` 的决策出口，`supervisor` 负责 `execution` / `submission`，0 位 `supervisor`（独奏阵容）时由 `leader` 直接派发 `subcli` / 子代理并自维护 `execution.md`。统一骨架脚手架铺设受治理工作区，项目配置面板支持任意稀疏席位增删、0 位独奏与 3 位上限提示，并可一键无损升级旧版 S 项目；单写者 `ledger/` 账本记录每个任务的结局，10 份声明式 TOML（`config/agents/*.toml`）定义各引擎能力，systemd 看门狗自动自愈崩溃会话。
- **首机首次登录强制改密。** 全新安装仍以 **`admin` / `111111`** 登录，但首台浏览器必须先按弹窗强制修改密码（禁止保留 `111111`），改密完成才自动免配对码加入永久白名单。管理员已通过 SSH 预先改密时首台浏览器保持一步直通；非首机与存量安装的每台新设备仍走原有两步 Token 配对。
- **在职席位账户环境持久化与整机重启无感自愈。** `ledger/roster.md` 的 `## 席位环境` 块持久化在职席位的账户目录与引擎身份，复活、新生、回收、看门狗自愈与面板重启均按原账号精确还原。宿主机 `agy` 采用单目录双凭据后端，桌面钥匙串锁定态与整机重启后均可自动恢复；隔离 `claude` 实例按原实例目录无缝续跑。
- **跨引擎「会话新生（Session Rotation · `/new`）」。** 在同一终端内原壳换引擎、换模型、换思考强度：结构化交接包 `LATEST.md`、新引擎在原壳无缝接棒、PTY 锁屏与草稿抢救、归档轻量按需检索，`--complete` 五门禁自动清理老会话。
- **五平台零拷贝与全合规查额。** `antigravity` / `claude` / `codex` / `kimi` / `grok` 各自拥有隔离账号目录，原生 CLI 原地持有并轮换自己的凭据——零 Token 重放、零伪造客户端、零后台轮询；配额快照只走官方通道（本地 `statusLine` 钩子、官方 `agy usage --json` 接口（需 `agy >= 1.5.22`，不再沿用旧套餐档缓存）、官方 `/coding/v1/usages` 接口、各厂商官方余额接口）。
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

- **统一骨架 + 动态席位脚手架 + 零 `scripts/` 副本干跑铺设。** `codinghub-scaffold` 铺设纯净受治理工作区（`ledger/`、`work/stages/`、`.agents/skills/`、`repo/`）：1 位必选 `leader`（`--leader <term>`）+ 0–3 位 `supervisor`（`--supervisor <term>`）+ 0–1 位可选 `verifier`（`--verifier <term>`）；默认干跑只出全量计划，`--apply` 才落盘；目标已有 `ledger/` 一律拒绝覆盖。全部协作命令由全局 **`codinghub`** CLI + `codinghub.service` 常驻统一内核提供（新项目零 `scripts/` 副本污染；存量老项目支持 `codinghub-scaffold --sync --prune-scripts --apply` 安全清退）。
- **打开已有项目与角色漂移修复。** 收编既有仓库，面板自动检测配置/角色漂移，`--sync` 一键修复——并自带保护：严禁对 CodingHub 工具箱自身仓库执行 `--sync`。
- **统一看门狗总台与 `subcli` 隔离工作树。** 一份看门狗账本统一承接崩溃自愈、防假闲置检测与完结销账清理（逐角色 hold 标记可单独暂停某成员自动复活）；委托任务经 `subcli` 跑在隔离 Git 工作树与私有 `tmux -L codinghub` 窗格内，并由 `config/agents/` 下 10 份声明式 TOML 驱动引擎能力表。
- **三入口会话新生。** 原地按原 Agent 重生（`/new`）；经三级联动（引擎/模型/思考强度）换 Agent 重生；会话卡死时 `--force` 强制重生——历史交接包随时可按需从归档检索。
- **计划任务调度与原生 MCP 接入。** 通过项目配置面板「计划任务」卡片或 `codinghub schedule` 管理一次性与周期性定时发信（`once_at` / `once_delay` / `daily` / `weekly` / `monthly`），并通过 `codinghub mcp` 向支持 MCP 的引擎按席位提供极简三工具原生协议服务。

### ③ Agent 面板（/_panel/）——账号、实例与配额

| ![Agent 面板总览：官方 OAuth 账号卡片三列排布并带套餐徽章](docs/screenshots/05-agent-overview-oauth.jpg) | ![Agent 面板总览：第三方 API Profile 卡片四列排布并带厂商标识栏](docs/screenshots/06-agent-overview-api.jpg) |
|---|---|
| *官方 OAuth 账号——三列仪表盘。* | *第三方 API Profile——四列仪表盘。* |

- **总览仪表盘双分区。** 官方 OAuth 账号以三列卡片呈现，第三方 API Profile 以四列卡片呈现，逐卡带厂商标识栏与套餐徽章；每次刷新均为用户主动操作——零后台轮询。
- **五平台零拷贝建号与人工手动切默认。** `antigravity` / `claude` / `codex` / `kimi` / `grok` 走隔离目录建号向导；默认账号切换全程原地、纯人工——面板绝不拷贝或重放已作废的 Refresh Token。
- **单卡独立运行配置 + Pi/OMP 常驻置顶全局运行配置。** 每张账号卡自带独立运行配置；Pi 与 Oh My Pi 另有置顶全局配置卡：已启用模型 ≤10、Subagent 模型与思考强度、逐模型思考开关——移除模型卡即级联清理。
- **全合规原生配额通道。** Claude 走本地 `statusLine` 钩子；Antigravity 走官方 `agy usage --json` CLI（需 `agy >= 1.5.22`，零对话、零 Token）；Kimi 走官方 `/coding/v1/usages` 接口；第三方 Profile 走各厂商官方余额接口。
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

    GW["CodingHub 网关 :7320<br/>鉴权 + ws-gate + Agy JSONL 反代 + 门户"]

    S1["Ovis 面板<br/>可替换聊天与终端壳层"]
    S2["项目配置面板 /_init/<br/>项目治理与多 Agent 编排"]
    S3["Agent 面板 /_panel/<br/>内置 Rust 控制台<br/>经 0600 Unix Domain Socket"]

    CORE["herdr-core 会话引擎"]
    ZCD["五平台零拷贝账号目录<br/>antigravity / claude / codex / kimi / grok"]
    TMUX["私有 tmux -L codinghub<br/>subcli 隔离任务窗格与工作树"]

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

一个进程、一个端口：网关负责鉴权、邮局投递期 `ws-gate` 锁输入、Agy JSONL 反代与三面板路由；会话运行在 `herdr-core` 之上，`subcli` 隔离任务窗格托管在私有 `tmux -L codinghub` 服务中，凭据始终留在五平台零拷贝账号目录内，Antigravity 配额经官方 `agy usage --json` 直读。

<a name="mail"></a>
## 📬 邮局防撞车机制

普通终端注入脚本遇到人类正在打字或 Agent 正在执行回合时，只能「干等超时硬撞」或「直接丢弃消息」。CodingHub 将所有 Agent 间通信与看门狗通知收口到落盘邮局队列（`work/mail/<收件人>/`），由四层协同机制消除撞车：

- **① 官方硬通道优先，PTY 读屏兜底。** 优先走 6 家官方硬通道——Claude（`claude-socket` / `claude-stop-hook`）、Codex（`app-server`）、Antigravity（后台 `watch`）、OpenCode（`HTTP` / `plugin`）、Pi/OMP（`ext-inbox` 扩展）——仅在目标未挂载硬通道时才回退 PTY 读屏投递。
- **② 代理层真锁（`ws-gate`）。** 投递期间由 `:7320` 网关内 `ws-gate` 在代理层锁定终端输入，拒收并发按键并弹出可见提示，原样保住用户已敲文字、绝不串字。
- **③ 统一 10 秒邮件图标预告。** 每批投递前统一弹出 10 秒邮件图标倒计时预告，在锁输入前让终端前的人清晰感知来信。
- **④ 兜底态完整暂存恢复闭环。** 走 PTY 兜底时严格执行「暂存 → 清空 → 投递 → 贴回 → 核对」闭环；若贴回或核对异常，未发送草稿仍留盘备份（`work/mail/<收件人>/.stash/`，`0600`）随时可恢复。

**诚实边界说明：** PTY 兜底道依赖各引擎输入框识别规则；若上游 CLI 大版本重构 TUI 布局，需复跑五引擎输入框回归夹具（`test-stage079`）校验或更新识别规则。

<a name="subcli"></a>
## 🌿 subcli 隔离工作树与异步派单系统

![Agent 面板子代理池（subclis）：实时运行中的独立 tmux 窗格任务与只读架构巡检状态](docs/screenshots/09-subcli-worker-pool.jpg)

`subcli` 把一支多 Agent 团队变成按成本分层的车间：架构设计、diff 审查与终验留在顶配主会话，边界清晰的编码与检索任务则异步交给更便宜或更专长的 CLI，在主工作树之外执行。

- **① 主从分工与成本分层。** 主会话（`leader` / `supervisor`）专注架构、`git diff` 审查与实证；高强度编码、检索与机械修改按文件边界分波派发给 `pi`、`opencode`、`codex`、`claude` 等可配置的异构子 CLI。`ledger/roster.md` 的 `## subcli` 表为每个工人行绑定 CLI、模型与思考强度。
- **② 隔离 Git 工作树与依赖播种。** 每个写任务自动签出到 `work/subcli/worktrees/<job>`（分支 `subcli/<job>`）并跑在私有 `tmux -L codinghub` 窗格；前端依赖按 `worktree_seed` 链接或复制，Rust 任务共享 `work/subcli/cargo-target/` 编译缓存，多波写任务因此绝不污染主树。
- **③ 严格审 diff 合入与容错转交。** 主会话逐项审 `git diff` 并通过 `subcli.mjs merge` 逐任务独立合入；不达标用 `resume` 打回返工或 `discard` 丢弃。遇 `needs_context` 可补充上下文续接；遇父席额度耗尽或失联，由 `leader` 用 `subcli.mjs adopt` 无缝转交。每次合入自动在 `meta.json` 记录检查点，支持经 `codinghub subcli rollback <job> [--dry-run]` 一键无损回滚而不改写历史。
- **④ 内建安全边界。** 写类子任务默认注入 `CODINGHUB_TEST=1` 写保护，误碰生产项目注册表或账本会被拒绝；子任务亦禁止反向调用宿主协作脚本（`send.mjs`、`mail.mjs`、`rotate.mjs`、`watchdog.mjs`）。逐任务工作树、私有窗格与隔离分支共同保证并发波次互不撞车。
- **⑤ 分级能力策略与可选 Pi 联网调研扩展。**
  平台单源策略 `config/subcli-policy.toml` 自动按父级职位 × 角色分级授权：`leader` 只读调研默认联网，`supervisor` 只读默认离线并可按需在任务单中声明 `network: true` 临时开启，全部写任务强制禁网。
  只读目录权限仅对 5 个非治理目录（`repo/`、`ref/`、`download/`、`tmp/`、`release/`）放行，天然隔离 `ledger/`、`work/`、`.agents/` 与 `.ovis/`。
  `opencode` / `omp` 原生具备只读联网能力；若使用 `pi` 作为只读联网调研 `subcli`，可按需执行 `pi install npm:pi-web-access` 安装该 MIT 扩展。
  联网只读模式下 CodingHub 会自动加载 `pi-web-access` 并强制开启 `PI_WEB_ACCESS_RETRIEVAL_ONLY=1`；未安装时则优雅降级为纯本地只读，零报错。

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
- **Antigravity**：官方 `agy usage --json` CLI（需 `agy >= 1.5.22`）——零对话、零 Token，不触碰 OAuth 刷新链。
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

| 平台（CLI） | 鉴权 / 多号模式 | 运行配置 | 配额通道（全合规） | 多开 / 换引擎 | 默认宿主配置目录 | 覆盖环境变量 | 实机验证 |
|---|---|---|---|---|---|---|---|
| **Antigravity**（`agy`） | Google OAuth · 零拷贝目录 | 每账号独立 `settings.json`，绝不软链 | 官方 `agy usage --json`（`>= 1.5.22`，零 Token） | 零拷贝原地切默认 + 隔离多开 | `~/.gemini/antigravity-cli/` | `HOME`、`AGY_SHIM_BYPASS` | 已实机验证（Linux 桌面） |
| **Claude Code**（`claude`） | OAuth / API Key · 零拷贝目录 | 种子复制 `settings.json`，剥离第三方 env 键 | 原生 `statusLine` 本地 JSON，零网络 | 零拷贝原地切默认 + 隔离多开 | `~/.claude/`（+ `~/.claude.json`） | `CLAUDE_CONFIG_DIR`、`CLAUDE_SHIM_BYPASS` | 已实机验证（Linux 桌面） |
| **Codex CLI**（`codex`） | ChatGPT OAuth / API Key · 零拷贝目录 | `config.toml` + 可编辑模型目录 | 官方用量接口，离线本地 JWT 兜底 | 零拷贝原地切默认 + 隔离多开 | `~/.codex/` | `CODEX_HOME`、`CODEX_SHIM_BYPASS` | 已实机验证（Linux 桌面） |
| **Kimi Code**（`kimi`） | OAuth / API Key · 零拷贝目录 | `config.toml` 含 `[thinking]` / `[secondary_model]` | 官方 `/coding/v1/usages`（国内与全球） | 零拷贝原地切默认 + 隔离多开 | `~/.kimi-code/`（兜底 `~/.kimi/`） | `KIMI_CODE_HOME`、`KIMI_SHIM_BYPASS` | 已实机验证（Linux 桌面） |
| **Grok**（`grok`） | OAuth · 零拷贝目录 | `config.toml` | 官方订阅与额度接口 | 零拷贝原地切默认 + 隔离多开 | `~/.grok/` | `GROK_HOME`、`GROK_SHIM_BYPASS` | 未实测（代码已接入，未经真实账号实机验证） |
| **Pi**（`pi`） | 第三方 API Key Profile | `auth.json` / `settings.json` 直写 | 官方厂商余额接口（GLM / Z.ai / DeepSeek / Moonshot / Kimi Coding 等） | Provider 级联同步 + 隔离实例 | `~/.pi/agent/` | 逐实例 `HOME` | 已实机验证（Linux 桌面） |
| **Oh My Pi**（`omp`） | 宿主只读 Provider 聚合（`agent.db` / `models.yml` / `auth.json`） | 宿主只读配置（`config.yml` 启动前后逐字节还原） | 有公开接口的厂商官方余额通道 | 宿主直启隔离多开 | `~/.omp/agent/` | 逐实例 `HOME` | 已实机验证（Linux 桌面） |
| **OpenCode**（`opencode`） | 第三方 API Key Profile | `opencode.json(c)` | 有公开接口的厂商官方余额通道 | 隔离实例 | `~/.config/opencode/` | 逐实例 `HOME` | 已实机验证（Linux 桌面） |
| **Gemini**（`gemini`） | Google OAuth / API Key | `settings.json` + `.env` | 套餐徽章快照，不实时轮询 | 隔离实例 | `~/.gemini/` | `GEMINI_API_KEY`、`GOOGLE_GEMINI_BASE_URL`、`GEMINI_MODEL` | 代码已接入（仅凭据快照，未经真实账号全链路实测） |
| **GitHub Copilot**（`copilot`） | GitHub OAuth 快照 | `config.json` + providers 文件 | 官方 Copilot 用户接口 | 隔离实例 | `~/.copilot/` | 逐实例 `HOME` | 代码已接入（仅凭据快照，未经真实账号全链路实测） |
| **ZCode**（`zcode`） | 凭据快照，桌面 App 与 CLI 共享 `~/.zcode/v2` | `~/.zcode/cli/config.json` | 套餐徽章快照，不实时轮询 | 隔离实例 | `~/.zcode/` | 逐实例 `HOME` | 已实机验证（Linux 桌面） |
| **Muse**（`muse`） | API Key / 凭据快照 | `~/.config/muse/{auth,trust}.json` | 套餐徽章快照，不实时轮询 | 隔离实例 | `~/.config/muse/` | 逐实例 `HOME` | 未实测（代码已接入，未经真实账号实机验证） |

**平台实机验证状态。** 12 个可见平台按真实账号实测程度透明分层：**8 个已本机实机验证（Linux 桌面原生）**（`claude`、`codex`、`agy`、`pi`、`omp`、`opencode`、`kimi`、`zcode`）；**2 个代码已接入（仅凭据快照）**（`gemini`、`copilot`，支持凭据快照，未经真实账号全链路实测）；**2 个未实测**（`grok`、`muse`，仅完成代码接入，未经真实账号实机验证）。宿主机已在桌面钥匙串锁定态下实测验证 agy 走 0600 文件令牌（~/.gemini/antigravity-cli/antigravity-oauth-token）回退与开机自动恢复；纯净无桌面最小化发行版整机安装与公司代理全链路出网暂未在独立虚拟机中实测。

**CLI 启动程序如何被找到——`PATH` 与用户态 shims 机制。** 启动器沿 `PATH` 查找（唯一兜底是 Kimi Code v2 的自带二进制 `~/.kimi-code/bin/kimi`），CodingHub 绝不修改 `/etc` 系统全局 `PATH`。安装时，`install.sh` 会在 `$DEPLOY_ROOT/shims/` 布置 `agy` / `claude` / `codex` / `kimi` / `grok` 薄垫片，并在 `~/.bashrc`（及存在的 `~/.profile`）维护可逆的 `# >>> codinghub agy shim >>>` 块（`uninstall.sh` 会干净移除），将 10 份 TOML 引擎定义（`_sample.toml` + 9 家引擎）部署至 `$DEPLOY_ROOT/config/agents/`，并同步安装 `codinghub-health.service` 与 `codinghub-health.timer`（每 2 分钟外部探测 `:7320/_portal/health`）。同时，`install.sh` 会自动收集宿主机上真实存在的用户态 `bin` 目录——`~/.local/bin`、`~/.kimi-code/bin`、`~/.npm-global/bin`、`~/.cargo/bin`、`~/.volta/bin`、`~/.local/share/pnpm`、`~/.opencode/bin`，以及调用环境 `$PATH` 中位于 `$HOME` 下的实际目录（如 `nvm` / `fnm` / `volta`）——去重后写入 `codinghub.service` 的 `Environment=PATH=`，确保 systemd 拉起的会话看到你所装的全部工具。

<a name="quickstart"></a>
## 🚀 快速开始（Linux 原生）

**运行前提。** Linux x86_64 / arm64；`PATH` 上的 Node.js（硬门槛 `>= 18`，无警示 `node:sqlite` 需 `>= 22.13`）、`curl`、`ss`（`iproute2`）、`tar`；单独安装的 `herdr-core` / `hc`（会话发现与多 Agent 协作桥接依赖它）；Ovis（`ovis-server`）可选——在场时门户经 `127.0.0.1:7317` 反代；`tmux` 用于 `subcli` 隔离任务窗格（`tmux -L codinghub`）；若使用 Antigravity 官方 `agy usage --json` 查额需 `agy >= 1.5.22`；推荐 `systemd --user`（容器与测试可用 `CODINGHUB_SKIP_SYSTEMD=1` 跳过）。

**Linux 多 Agent `inotify` 上限调优。** Debian/Ubuntu 默认将 `fs.inotify.max_user_instances` 设为 `128`，在多席工作区（`leader` + `supervisor` + `verifier` + `subcli`）下易触发 `EMFILE`。可先执行 `sudo sysctl -w fs.inotify.max_user_instances=512` 立即生效，或写入 `/etc/sysctl.d/99-codinghub-inotify.conf` 持久化配置：

```bash
echo 'fs.inotify.max_user_instances=512' | sudo tee /etc/sysctl.d/99-codinghub-inotify.conf
sudo sysctl --system
```

1. **获取离线包**：在 [Releases](https://github.com/alexzhu778/codinghub/releases) 下载对应架构的包，例如 `codinghub-v4.9.2-linux-x86_64.tar.gz`。
2. **解压并安装**（一条命令，无需 sudo）：

   ```bash
   tar -xzf codinghub-v4.9.2-linux-x86_64.tar.gz
   cd codinghub-v4.9.2-linux-x86_64
   ./install.sh --no-apt --start
   ```

   从源码构建？在仓库内改跑 `./install.sh --build-panel --start` 即可。
3. **打开** `http://<你的主机>:7320`，用默认管理员账号登录：**`admin` / `111111`**。全新安装的首台浏览器登录后必须先在弹窗中强制修改密码（禁止保留 `111111`），改密完成才自动免配对码加入永久白名单。

**首台设备，免 SSH。** 全新安装的实例会引导第一台浏览器完成强制改密，随后自动将其加入白名单——无需配对仪式；若管理员已通过 SSH 预先改密，首台浏览器仍可直接登录。此后的每台新设备都需两步配对：由已授权设备生成 10 分钟一次性配对码，或经 SSH 执行 `codinghub-auth token`。一旦全撤销（或设备丢失），免 Token 引导通道永久锁闭——恢复须走 SSH 或重装。

<details>
<summary><b>常用 CLI 命令</b></summary>

```bash
codinghub              # 全局统一协作 CLI（status / who / read / send / mail / subcli / schedule / mcp / lang / rotate / revive / watchdog / hc）
codinghub --lang en    # 单次覆盖 CLI 输出语言（--lang <en|zh> 或 --language <en|zh>）
codinghub lang zh      # 持久化 CLI 语言偏好（zh | en | auto）至 ~/.config/codinghub/cli.json
codinghub schedule     # 管理计划任务定时发信（list / add / enable / disable / run / delete）
codinghub mcp          # 极简三席原生 MCP JSON-RPC 2.0 服务与配置片段生成
codinghub-start        # 启动 / 查看统一 :7320 服务
codinghub-scaffold     # 脚手架铺设纯净工作区（老项目可用 --sync --prune-scripts 安全清退根 scripts/ 副本）
codinghub-auth token   # 经 SSH 签发 10 分钟一次性配对 Token
codinghub-uninstall    # 干净卸载用户级部署
```

</details>

<details>
<summary><b>关键环境变量</b></summary>

| 变量 | 用途 |
|---|---|
| `CODINGHUB_PREFIX` | 安装前缀，默认 `~/.local` |
| `CODINGHUB_LANG` | CLI 语言环境变量（`en` / `zh` / `auto`）；四层优先级：`--lang` → `CODINGHUB_LANG` → `~/.config/codinghub/cli.json`（`codinghub lang`）→ 系统 Locale（`LC_ALL`/`LC_MESSAGES`/`LANG`/`LANGUAGE`，回退 `en`） |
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

CodingHub 是一场公开进行的 AI 原生工程实验：人类创始人定下构想、系统架构与每一次合规拍板——CodingHub 自身的多 Agent 团队则全程自举了整个工程，逐阶段完成编码、测试与独立对抗验收。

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

- ✅ **v4.9.2（当前版本）**——`agent-panel` 全栈安全加固（后端隔离/鉴权/锁保护 + 前端 PTY 只读锁定横幅、受锁强杀确认、`extraEnvPatch`/`clearApiKey`、端点变更密钥防外泄）、邮局/看门狗/自愈原子锁写盘、事件循环非阻塞协调与定时任务防丢更新，以及 CLI 双语 `--`/`--lang` 参数解析加固。
- ✅ **v4.9.1**——`subcli` 单源能力策略（`config/subcli-policy.toml` 五目录只读白名单与按职位×角色分级联网）与工作台 `tmp/` 隔离、`pi` 可选只读联网扩展 `pi-web-access` 优雅降级、Worktree 独立动态端口（`CODINGHUB_WORKTREE_PORT`）/`.worktreeinclude` 安全拷贝/`worktree_setup`·`worktree_teardown` 钩子与 `:7320` 面板巡检及一键安全 GC、离线 `codinghub -v/--version`，以及计划任务/邮局离线收件人防孤儿治理。
- ✅ **v4.9.0**——L1/L2/L3 统一内核与全局 `codinghub` CLI（新项目零 `scripts/` 副本并支持 `--prune-scripts` 清退）、事件驱动邮局秒推与零 `hc` 子进程快照直读、极简三席 `codinghub mcp` 原生协议服务、`codinghub subcli rollback` 合并检查点一键无损回滚、`codinghub schedule` 计划任务定时发信与配置面板双语 UI、Linux 多 Agent `inotify` 预警与调优指引，以及协议版本握手与单源引擎能力直读。
- ✅ **v4.8.0**——防撞车邮局与 6 家官方硬通道、`subcli` 隔离 Git 工作树与多 CLI 异步工人池、S/M 大一统单骨架动态席位编排（1 leader + 0–3 supervisor + 0–1 verifier）、首机首次登录强制改密、在职席位账户环境持久化与整机重启无感自愈、10 份声明式 TOML 引擎配置与平台净度门禁。
- ✅ **v4.7.0**——统一防撞车邮局与 6 家官方硬通道（原路线图 Mail Switcher 已落地）、`/new` 跨引擎会话新生、`subcli` 隔离 Git 工作树、10 份声明式 TOML 引擎配置、五平台零拷贝账号目录、全三面板中英实时语言联动、双语可视化主页与手机紧凑顶栏。
- 🚧 **无头 Linux 与代理出网实机验证**——针对纯 SSH 无头 Linux（无桌面钥匙串）与 HTTP/SOCKS 代理出网环境的虚拟机实机验证，验证后回填平台矩阵结果。
- 🚧 **Docker 版**——双卷极简容器架构：CodingHub 本体进镜像 `/opt/codinghub`，`$HOME` 命名卷承载你自装的 CLI 与状态，`/workspace` 映射业务项目，`tmpfs /tmp`。

本项目基于 MIT License 开源——详见 [LICENSE](LICENSE)。

**更多文档：** [initializer/README.md](initializer/README.md) · [scripts/README.md](scripts/README.md) · [agent-panel/README.md](agent-panel/README.md) · [CHANGELOG.md](CHANGELOG.md)
