> ⚠ 本工作区当前为**聊天模式**。以下内容只在做项目时才用到，**无需预读**；只有 human 交代的任务需要时才按需查阅。聊天模式说明见 `.agents/skills/codinghub-chat/SKILL.md`。

# 项目文件架构契约（AGENTS.md）

Guidance for AI coding agents (Claude Code, Codex, Cursor, Gemini CLI, …) in this repository.

> **本文件只定义文件架构体系**：文件位置与内容归属。纪律归 `.agents/skills/codinghub-discipline/`，决策归 `ledger/decisions.md`，路径速查归 `ledger/params.md`。
> `CLAUDE.md` 仅 `@AGENTS.md` 导入；修改本文件须用户确认（规范先行）。
> **开局先读**：在 `ledger/roster.md` 找到自己的职位，读 `.agents/skills/codinghub-discipline/` 与 `.agents/skills/codinghub-<职位>/`。

## 项目根白名单（写死，不自创位置）

- **目标项目（initializer 铺设产物 · 统一三层工作台布局）**：项目根为**工作台壳**（**严禁根目录 `git init`**，会话 `cwd` 固定于此），分三层：
  1. **治理层**：`AGENTS.md`·`CLAUDE.md`·`.agents/skills/`·`ledger/`（唯一配置 `ledger/roster.md`，无 `config/` 或第二份配置）·`work/`。协作由全局 **`codinghub`** CLI + `codinghub.service` 提供（`codinghub send/read/who/mail/subcli/rotate/revive/watchdog/seat-env/hc/status/resolve`）；新项目不再铺设根 `scripts/` 副本，存量老项目经 `codinghub-scaffold --sync --prune-scripts --apply` 安全清退。
  2. **辅助隔离层（按需、统一命名、永不进业务 Git 或发布包）**：`ref/` 只读参考（严禁自造 `references/`，永不修改/进包）·`download/` 下载/待交付暂存·`tmp/` 非敏感临时中转（禁存凭据，凭据归项目外 `/tmp/`）·`release/` 发布产物唯一落点（仅 `.tar.gz`/`.tar.xz`/`.deb`/版本目录+`SHA256SUMS`，禁放脚本源码，清理先问用户）·`.ovis/` 剪贴板/上传暂存。
  3. **业务本体层（`repo/`，初始化即建空目录）**：发布内容整体收口——单仓 `repo/.git`，多仓 `repo/<name>/.git`（禁嵌套仓命名 `src/`），与治理层物理隔离。内部约定：`README.md`（双语默认英文+`README.zh-CN.md`，不用 `README.en.md`；纯中文单 `README.md`）·`CHANGELOG.md`·`LICENSE`/`NOTICE`·`install.sh`/`uninstall.sh`；`docs/` 仅随仓正式文档（禁提示词/草稿/交接书，归 `work/stages/`）；`scripts/` 业务脚本（替代 `tools/`、`packaging/`）；`deploy/` 部署模板；`tests/` 集成/E2E；`vendor/` 随仓第三方源码；其余按语言惯例（`src/`、`crates/` 等）。
  - *存量老项目兼容*：根目录旧 `.git` 项目由 `scaffold.mjs --sync` 维护 `.gitignore` 隔离块；新项目用 `repo/` 布局。

## ledger/（账本：记阶段承诺与结局。永远单写者：仅 leader）

| 文件 | 放什么 | 何时读 |
|---|---|---|
| `ledger/tasks.md` | 任务总表：`T###` 一行一任务（编号/标题/状态/指针/阶段）+ 头部**当前任务指针** | 每会话开局 |
| `ledger/log.md` | 结局台账：一行一 `T###`（结局/结论/存放处），与 tasks.md **一一对应** | 收尾/交接 |
| `ledger/roster.md` | **唯一配置文件**：席位编排（1 必选 leader + 0–3 supervisor + 0–1 verifier）+ 成员表（名字 / 职位 / 引擎 / hc 终端 / 原生会话 id…）+ 角色定义（写权限/模型档位）+ subcli 与席位环境 | 每会话开局 / 投递路由时 |
| `ledger/decisions.md` | 关键决策（`D###` 全文就地，跨任务知识） | 引用结论前 |
| `ledger/issues.md` | **问题台账**（`I-###` 四态）——**未决问题只许落这里**（见下契约） | 每轮收尾 |
| `ledger/gotchas.md` | 坑记录（`G-###` 全文：现象/根因/解法/复发条件） | 排查/踩坑前 |
| `ledger/params.md` | 参数 + 关键路径速查（布局/端口/命令/废弃表） | 改配置前后 |
| `ledger/experiments.md` | **`E#` 索引**：一行一实验（编号/标题/所属 T）；结论摘要入 `submission.md`，原始日志/数据入 `evidence/`，过程记 `execution.md` | 查实验数据 |
| `ledger/research.md` | **`R#` 索引**：一行一调研（编号/标题/所属 T）；跨阶段正文落此或 `work/probes/`，阶段内摘要亦可入 `submission.md` | 查调研结论 |
| `ledger/archive/` | 归档（`YYYY-MM-DD-` 前缀命名） | — |

### roster.md（唯一配置 · 席位编排 · hc 终端地址簿 · 角色定义）

- 全部配置只在此文件（无第二份配置）：`full_access: true|false`（默认 `true`），不再设 S/M 模式开关；成员表 **1 位必选 `leader` + 0–3 位动态 `supervisor`（`supervisor`/`supervisor2`/`supervisor3`）+ 0–1 位可选 `verifier`**。成员表首列为**名字**（唯一标识：信箱、交接、父子关系均按名字），次列为**职位**（类型：权限、信件类型、skill）；同职位多人时第二个起名字带编号。`## subcli` 章节登记各席位的子 CLI 设置（名字 / 父级名字 / 父级终端 / CLI / 模型 / 思考 / 状态，及并发、超时、worktree 播种参数），`## 席位环境` 章节记录在职席位账号目录与实例目录，均由项目配置面板与协作脚本维护。
- 写入：初始化写首版；运行期仅 `leader` 更新（地址列可由面板/自愈自动更新）。席位增减自下一立项阶段生效，进行中按原阵容收尾；0 位 `supervisor`（独奏阵容）时由 `leader` 直接派发 `subcli`/子代理并维护 `execution*.md`。

## work/（工地：记阶段怎么干，禁在 `work/` 根放散落文件）

```
work/stages/NNN-<slug>/           # 阶段文件夹（NNN 递增，复制 _template/ 建立）
├── contract.md                    # 纲领：目标 · 验收标准 · 验收结论（仅 leader 写）
├── execution.md                   # 任务清单 + 逐项执行结果（有 supervisor 时由 supervisor 写，leader 不读，多 supervisor 时第二位起各写 execution-<名字>.md；0 位 supervisor 独奏时由 leader 自行维护）
├── submission.md                  # supervisor 向 leader 的提交（自检摘要+指针；多 supervisor 时第二位起各写 submission-<名字>.md；0 位 supervisor 独奏时不写）
├── evidence/                      # [可选] 验收铁证：日志/截图/数据/压测报告（实验原始数据亦入此）
└── scratch/                       # [可选] 一次性草稿/提示词/临时脚本（禁自造 data/prompts/tools）
work/probes/                       # [可选] 探针/PoC（不放仓库根，转正迁入 repo/tests/；跨阶段调研正文可落此）
work/runtime/                      # [可选] 运行态（pid、部署/备份脚本、临时日志）
work/coordination/                 # 请示答复/问询知会（C###-{request,reply,query,response,notify}.md；独奏时不建）
work/status/                       # 心跳与看门狗账本（支持 waiting_until）
work/mail/<收件人>/                # 邮局：先落盘再投递，仅 `codinghub mail` 读写
│                                  #   human 输入不进邮局；流程归 discipline skill
├── queue/                         # 待投：一信一 JSON，字典序即 FIFO
├── delivered/                     # 已投（保留 7 天）
├── dead/                          # 死信：过期/无法投递，附原因并通知相关方
├── .stash/                        # 未发草稿暂存（0600，触发即删，兜底 24 小时）
└── mail.log                       # 追加流水：时间/发件人/收件人/ID/状态，不记正文
work/mail/fallback.log             # 异常投递日志：一信至多一行，正常不记
work/subcli/                       # 仅 `codinghub subcli` 读写；流程归 discipline skill
├── jobs/<任务号>/                 # 一任务一目录：任务/元数据/事件/结果/日志/会话文件
├── worktrees/<任务号>/            # 写类任务隔离副本（分支 subcli/<任务号>），合入/丢弃后删除
└── cargo-target/                  # 共享 Rust 编译缓存（与主树 target 分开）
work/verification/                 # verifier 验收报告 `R<n>-<日期>.md`（最多两轮；pass/fail/block）
work/handoffs/<名字>/              # 会话新生交接区（按成员名字物理隔离）
├── LATEST.md                      # 活体入口：新会话恒定只读此份（机读头+热记忆+索引）
├── archive/                       # 不可变快照：按需检索、永不整篇加载
└── .pending-handoff.md            # 新生过程暂存：写作唯一触碰文件，吸收后由脚本删除
```

- **禁放散落文件**：`work/` 根与项目根禁建 `BRIEFING.md`/`HANDOFF*.md` 等草稿（交接靠 `ledger/tasks.md`+`ledger/log.md`，新生统一走 `work/handoffs/<名字>/`）。
- **会话新生（Rotate）**：见 `work/handoffs/` 段，`rotate_warn` 四步归 discipline skill，新生期禁打断。
- **任务分解与过程记录永不进 ledger**；细分长成大活 ⇒ 另立新 `T###`，原行改指针 `[→ T###]`。
- **开工先建骨架**：启动即建齐 `ledger/`、`work/stages/_template/` 与空 `repo/`。

## 账本法则

- **两级立项：阶段 ⊃ 任务**。阶段 = `work/stages/NNN-<slug>/`；**只立当前唯一活跃阶段**（历史归档，未来路线先记 `ledger/decisions.md`，验收后建下一阶段）；任务 = `T###`（从属阶段，可并行加 `[P]`）。立阶段 = 建文件夹（复制 `_template/`）+ 写 `contract.md`；立任务 = `tasks.md` 建行 + `execution*.md` 加项。阶段内追踪**不立账**。
- **账随动作走**：立项建行、验收改行（`contract.md` 补结论 + `tasks.md` 改状态 + `log.md` 记结局）。
- **`log.md` 一一对应铁律**：`tasks.md` 每行 `T###` 必在 `log.md` 有结局行（含回退/放弃原因与存放处）；事后翻案当日补条，标「事后追溯」+ 契机。
- **触发更新**：改参数→`params.md`；做实验→摘要入 `submission.md`（原始日志/数据入 `evidence/`）+ `experiments.md` 索引；查资料→跨阶段正文落 `ledger/research.md` 或 `work/probes/`（阶段内摘要亦入 `submission.md`）+ `research.md` 索引；踩坑→`gotchas.md`；定方向→`decisions.md`；**未决问题→`issues.md`**；**终结/翻案→`log.md`**；**发版→`repo/CHANGELOG.md`**（随产物分发）。
- **本文件预算**：超限信息下沉 skill（`@import` 不省上下文）。

### ledger/issues.md 四态与发布门禁契约

- **未决问题只许落 `ledger/issues.md`**，状态**只有四种**：🔴 开·阻塞 ｜ 🟡 开·不阻塞（写明**为何不阻塞**）｜ ✅ 已修（写**提交号**）｜ ❌ 不修（写清**理由 + 复活条件**）——禁第五种状态。
- **升级追踪**：动手修复时升级为 `T###` 记入 `ledger/tasks.md`，本表行标指针。
- **发布门禁**：数据行（`| I-### |`）内 `🔴` 未清零 ⇒ **不得打包**（打包前置自检中止；说明头示例不计）。
