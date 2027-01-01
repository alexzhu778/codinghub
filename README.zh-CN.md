<div align="center">

# ⚡ CodingHub

**在一台 Linux 电脑上，用一个网页同时安排几位 AI 助手分工做事。**

![版本](https://img.shields.io/badge/版本-v6.0.0-blue)
![平台](https://img.shields.io/badge/平台-Linux%20x86__64-2ea44f)
![架构](https://img.shields.io/badge/架构-Rust%20%2B%20herdr-informational)
![协议](https://img.shields.io/badge/协议-MIT-yellow)

[English](README.md) | **简体中文**

[能帮你做什么](#what) · [怎么安装](#install) · [第一次怎么用](#first-use) · [界面与功能](#features) · [防撞车邮局与草稿保护](#mail) · [实测与未实机验证清单](#verification) · [架构与合规](#architecture)

![CodingHub 统一工作台：左侧工作区、实时聊天与钉选用量栏](docs/screenshots/01-workspace-chat.jpg)

<sub>截图均为假数据演示。</sub>

</div>

---

<a name="what"></a>
## 1. 能帮你做什么

如果你同时用好几位 AI 助手，手动切窗口很容易乱。CodingHub 把它们收到**一个网页（`:7320`）**里：

- **分工清楚**：1 位统筹（`leader`）、0–1 位方案（`architect`）、0–3 位执行（`supervisor`）、0–1 位独立验收（`verifier`，不单设时由 `leader` 或 `architect` 兼任），另加按需派出的干活助手（`subcli`）。
- **消息不撞车**：你正在打字时，后台投递会先留备份、再提示、再恢复，不会把你的草稿冲掉。
- **账号和账单在一起看**：官方账号彼此隔离，手动切换；第三方 API 集中管理；按量余额直接显示 **`¥`**，额度窗口按 **`5h / 7d / 30d`** 展示。
- **关掉网页也在跑**：会话留在你的 Linux 电脑后台，电脑或手机重新打开就能接着看。

**它明确不做的事**：不做 API 反向代理或号池中转，不做自动切号（仅手动切换），**只支持 Linux x86_64**（不提供 macOS / Windows / ARM64 安装包）。

---

<a name="install"></a>
## 2. 怎么安装

> **平台要求：仅支持 Linux x86_64**（`glibc 2.31+`），不提供 macOS / Windows / ARM64 支持。

### 安装前准备

- **系统**：Linux x86_64（预编译包兼容 `glibc 2.31+`）。
- **基础工具**：`curl`、`ss`（`iproute2`）、`tar`。核心服务与命令行均为纯 Rust 程序，**不需要**提前装 Node.js。
- **运行底座**：
  - **[herdr-core](https://github.com/herdrdev/herdr)**（已验证 `hc 0.1.21`，必需；`install.sh` 可自动安装，已有版本不会覆盖）：保存终端会话与助手状态。
  - **内置 `codinghub-webd`**：默认纯 Rust 聊天流、终端流、鉴权与内置面板后端（统一监听 `:7320`，无需额外安装聊天后端）。
- **可选**：**[Ovis](https://github.com/ovis-sh/ovis)**（已验证 `ovis-server v0.5.16`，仅原生 Ovis 手机 App 兼容所需，安装时可加 `--no-ovis` 跳过）、`tmux`（只有你想让 `subcli` 用 `tmux` 后端时才需要；默认用 `herdr`）、`systemd --user`（开机自启与后台保活）。

### 三条命令装好启动

从 [Releases](https://github.com/alexzhu778/codinghub/releases) 下载发行包后运行：

```bash
tar -xzf codinghub-v6.0.0-linux-x86_64.tar.gz
cd codinghub-v6.0.0-linux-x86_64
./install.sh --yes --start
```

- 想跳过可选的 `ovis-server`？加 `--no-ovis`。想自己安装 `hc`？把 `--yes` 换成 `--no-deps`。
- 没有 `systemd --user` 的环境？安装脚本会自动降级（也可加 `--autostart=none`）；没有 `/run/user/<uid>` 时运行目录回落到 `~/.local/state/codinghub/run`（0700）。
- 从源码编译？需要 `bun` 和 `cargo`，运行 `./install.sh --build-panel --start`。

<details>
<summary><b>多助手并发时的系统小建议（<code>inotify</code>）</b></summary>

Debian/Ubuntu 默认 `fs.inotify.max_user_instances=128`。同时开多个席位和子任务时可能报 `EMFILE`，可以调到 `512`：

```bash
echo 'fs.inotify.max_user_instances=512' | sudo tee /etc/sysctl.d/99-codinghub-inotify.conf
sudo sysctl --system
```

</details>

---

<a name="first-use"></a>
## 3. 第一次怎么用

1. **打开网页并改密码**：访问 `http://<你的机器>:7320`，默认账号密码是 **`admin` / `111111`**。首次登录必须在弹窗里改成新密码（不能保留 `111111`），改完后当前浏览器自动加入允许名单。
2. **添加后续设备**：新手机或电脑登录需要配对码。你可以在已登录设备的设置里生成 10 分钟一次性配对码，或在 SSH 里运行 `codinghub auth token`。
3. **建一个工作区**：在左侧栏选「聊天」或「项目」模式。项目模式会准备好协作目录（`ledger/`、`work/stages/`、`repo/`），不会碰你现有的业务代码。
4. **配好团队就能开始**：点工作区菜单里的「团队配置」，选好 `leader` 和需要的 `architect`、`supervisor`、`verifier`，再打开「设置」登录你的账号或填入 API 密钥。

---

<a name="features"></a>
## 4. 界面与功能细节

### 4.1 聊天、终端与本地席位状态栏

| ![工作区与实时聊天](docs/screenshots/01-workspace-chat.jpg) | ![实时终端与立即插话](docs/screenshots/02-terminal.jpg) |
|---|---|
| *左侧工作区、实时聊天与钉选用量栏。* | *实时终端、快捷按钮与防撞锁屏。* |

- **本地席位状态栏**：随时查看当前工作区各个本地席位在不在运行、正在忙还是空闲、用的是哪家助手和模型。
- **聊天直送与草稿拦截**：在聊天框直接发消息时，如果对应终端输入框里已经有未发出的草稿，系统会**拒绝直接覆盖**并提示原草稿内容；你可以先处理，或明确点「仍然发送」/「清除并发送」。
- **长命令确认卡**：助手要执行较长或需要确认的命令/选项时，聊天界面会弹出结构化确认卡，避免在终端里翻找。
- **`⚡ 立即插话`（`⚡ Steer now`）**：助手还在跑当前回合时，点一下就能把补充指令送进当前终端，不用等它跑完。
- **历史会话与回收站**：可预览历史会话的首尾内容和占用空间，删除前先检查是否仍在运行，误删还能从回收站找回。

### 4.2 团队角色配置、`subcli`、计划任务与工作树清理

![团队配置、subcli 工人池、计划任务与工作树清理](docs/screenshots/03-team-config.jpg)

- **团队角色配置**：在「团队配置」中维护 `1 leader + 0–1 architect + 0–3 supervisor + 0–1 独立 verifier`（不单设时由 `leader` 或 `architect` 兼任；0 位 `supervisor` 即独奏模式），席位配置持久化在 `ledger/roster.md`，重启后可按原样恢复。
- **`subcli` 隔离工作树**：主会话可以把边界清楚的编码或调研任务派给 `subcli` 子助手（如 `pi`、`opencode`）。每个写任务独占一个 Git 工作树分支（`work/subcli/worktrees/<job>`），审完 diff 后再合入（`codinghub subcli merge`），不满意也能无损回滚（`rollback`）。
- **计划任务**：在工作区菜单打开「计划任务」，可设置一次性或每日/每周/每月定时发信，提醒某个席位按点检查或汇报。
- **工作树清理**：在工作区菜单打开「清理工作树」，一眼看到活跃工作树、孤儿目录和磁盘占用；点击安全清理（GC）只删过期或已无用目录，**自动保护未合并的写任务**。

### 4.3 统一设置中心

| ![设置 — Agent 账户](docs/screenshots/04-agent-accounts.jpg) | ![设置 — API 池](docs/screenshots/05-api-pool.jpg) |
|---|---|
| *官方账号、隔离副本与专用 API 环境。* | *第三方 API 池与模型列表刷新。* |

![设置 — 用量总表](docs/screenshots/06-usage.jpg)

- **账号**：集中管理官方登录目录与隔离副本，零拷贝原地持有认证文件，切换由人手动操作。
- **新生（会话轮换阈值）**：可按引擎设置数据库/日志体积阈值与准备超时时间。同引擎换新先开新终端，确认新会话起来后才切过去并关掉旧终端（起不来则保留旧会话）；跨引擎切换仍沿用原地重拉路径。
- **上限**：集中调整 `subcli` 并发上限（最多写任务数、最多运行数、构建槽位）。
- **模型与子代理**：统一配置各引擎默认模型、思考等级及 `subcli` 使用的子助手 CLI 与模型。
- **API 池**：使用 **AES-256-GCM** 加密保存第三方 API 密钥（内置多家常用供应商预设，也支持自定义供应商），可实时刷新模型列表。
- **按量余额 `¥` 直显与 `5h / 7d / 30d` 用量**：按量计费的接口直接显示 **`¥` 余额**（余额偏低时高亮提醒）；额度型账号按 **`5h / 7d / 30d`** 窗口展示剩余比例，侧栏最多可固定 3 条。网页开着且可见时每分钟查一次，只刷新超过 10 分钟的旧额度；关掉网页或切到后台就停，也可随时手动刷新。

---

<a name="mail"></a>
## 5. 防撞车邮局与草稿保护

**普通终端脚本的问题**：只要超时就往终端里硬塞文字，容易把你刚打一半的话冲乱，或者遇到输入框异常时直接放弃投递、消息丢在半路。

**CodingHub 的做法**：所有席位之间的协作消息和定时提醒，都走落盘邮局队列（`work/mail/<收件人>/`），由 `codinghub-core` 统一排队并加锁保护：

1. **官方通道优先，终端兜底**：优先走各引擎的官方/结构化通道（如 `claude-socket`、`claude-stop-hook`、`codex-app-server`、`watch`、`ext-inbox`、`opencode-http` / `opencode-plugin`）；只有没有可用官方通道时，才回退到终端输入框兜底。
2. **投递前 10 秒预告**：每批投递开始前统一展示 10 秒邮件图标倒计时，不突袭正在操作的窗口。
3. **五步草稿保护闭环**：走终端兜底时，严格按 **暂存 → 清空 → 投递 → 贴回 → 逐字核对** 执行；只要核对发现不一致或未贴回，原草稿会保留在 `work/mail/<收件人>/.stash/`（`0600` 权限）里，随时可找回。
4. **聊天页拒送保原字**：你在网页聊天框发消息时，如果系统发现终端输入框里已经有草稿，会直接拦下并展示原草稿，**保留原字不覆盖**，除非你明确点击「仍然发送」或「清除并发送」。

> [!NOTE]
> **维护提示**：终端兜底依赖各引擎输入框的识别规则。每当上游 CLI 发布大版本并改动界面后，需要复跑**五引擎输入框夹具回归**，确认暂存与核对规则仍然准确。

---

<a name="verification"></a>
## 6. 实测与未实机验证清单

我们只如实列明实际测过的内容，没测到的地方直接标出：

| 类别 | 项目 | 当前状态 | 说明 |
|---|---|---|---|
| **核心引擎** | `Claude Code`（`claude`） | ✅ 已实测 | 官方登录/API 池、查额钩子、邮局与会话 |
| **核心引擎** | `Codex`（`codex`） | ✅ 已实测 | 官方登录/API 池、用量接口、邮局与会话 |
| **核心引擎** | `Antigravity`（`agy`） | ✅ 已实测 | 官方登录、隔离多开、官方 `agy usage --json` |
| **核心引擎** | `Pi`（`pi`） | ✅ 已实测 | 原生宿主环境、API 池与 `subcli` 子助手 |
| **其他引擎** | `OpenCode`、`Kimi Code` | ✅ 已实测 | 已在桌面 Linux 环境跑通基本流程 |
| **其他引擎** | `Oh My Pi`、`ZCode` | ⚠️ 未逐一实测 | 有启动与会话管理代码，未逐一跑完完整协作链路 |
| **第三方 API 池** | 内置预设（DeepSeek、智谱 GLM、Kimi、OpenCode、Command Code） | ✅ 已实测 | 加密保存、模型刷新、按量余额/额度展示（内置火山引擎预设未逐一实测） |
| **仅快照** | `Gemini CLI`（`gemini`）、`GitHub Copilot`（`copilot`） | ⚠️ 未全链路实测 | 仅支持凭据快照读取，未跑完完整协作链路 |
| **有代码未实测** | **`Grok`（`grok`）** | ⛔ 未实机验证 | 有零拷贝目录与配额接口代码，尚无真账号实测 |
| **有代码未实测** | **`Muse`（`muse`）** | ⛔ 未实机验证 | 有凭据快照代码，尚无真账号实测 |
| **运行环境** | 桌面 Linux（`Linger=yes`） | ✅ 已实测 | 长期后台运行、重启恢复与浏览器访问已验证 |
| **运行环境** | 纯净无头 Linux 裸机 | ⛔ 未单独实测 | 尚未在独立虚拟机上完成全流程实测 |

---

<a name="architecture"></a>
## 7. 架构、常用命令与合规边界

### 全 Rust 架构

```mermaid
flowchart TB
    BR["桌面 / 手机浏览器"]
    WEBD["codinghub-webd :7320<br/>统一网页 + 内置聊天/终端后端 + 鉴权 + 面板"]
    CORE["codinghub-core<br/>邮局队列 · 锁 · 计划任务 · subcli 调度"]
    OVIS["ovis-server（可选，127.0.0.1:7317）<br/>仅原生手机 App 兼容"]
    HC["herdr-core (hc)<br/>终端持久化与会话状态"]
    CLI["codinghub CLI<br/>统一命令行入口"]

    BR --> WEBD
    WEBD --> HC
    WEBD --> CORE
    WEBD -.-> OVIS
    OVIS -.-> HC
    CORE --> HC
    CLI --> CORE
```

整个服务只有一个对外网页端口（`:7320`）：`codinghub-webd` 是默认内置纯 Rust 后端，负责界面、聊天与终端流、鉴权、内置 `agent-panel` 与输入锁（`ovis-server` 仅保留为可选原生手机 App 兼容后端）；`codinghub-core` 负责邮局队列、计划任务、工作树与生命周期；`herdr`（`hc`）负责会话持久化；`codinghub` CLI 是所有命令行操作的统一入口。

<details>
<summary><b>常用命令行速查</b></summary>

```bash
codinghub status               # 查看核心服务状态
codinghub who                  # 查看当前活跃席位、引擎、模型与状态
codinghub send <席位> ...      # 通过防撞车邮局给席位发消息
codinghub mail list            # 查看邮局队列（另支持 read / recall / retry / requeue）
codinghub subcli merge <job>   # 合入审阅过的 subcli 工作树（另支持 adopt / resume / discard / rollback）
codinghub schedule list        # 查看定时计划任务（另支持 add / enable / disable / run / delete）
codinghub rotate               # 会话新生与交接
codinghub auth token           # 经 SSH 生成 10 分钟一次性配对码
codinghub lang zh              # 切换 CLI 显示语言（zh / en / auto）
codinghub-uninstall            # 卸载程序与服务（保留项目文件与账号数据）
```

</details>

### 合规与安全底线

- **零反代、零自动切号、低打扰查额**：所有 AI 请求都由各官方 CLI 直连官方服务，账号切换只允许人工操作；用量仅在网页开着且可见时每分钟查一次、只刷新超过 10 分钟的旧额度（关掉或切到后台即停），也支持手动刷新。
- **本地加密与最小权限**：API 密钥用 **AES-256-GCM** 加密存储，凭据文件与本地 socket 权限为 `0600`。
- **只面向正当工程协作**：不提供网络代理、灰产号池、商业转售或任何违反上游服务条款的能力。

---

## 致谢与许可

CodingHub 由人类创始人确定方向与红线，并由自身多助手团队分阶段开发与验收。核心运行底座感谢 **[herdrdev/herdr](https://github.com/herdrdev/herdr)** 与 **[ovis-sh/ovis](https://github.com/ovis-sh/ovis)**；设计思路参考了 **[farion1231/cc-switch](https://github.com/farion1231/cc-switch)**、**[jlcodes99/cockpit-tools](https://github.com/jlcodes99/cockpit-tools)** 与 **[pingdotgg/t3code](https://github.com/pingdotgg/t3code)**。

本项目采用 MIT 协议开源，详见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)。更多细节见 [CHANGELOG.md](CHANGELOG.md)。
