---
name: codinghub-discipline
description: CodingHub 核心工作纪律：单活跃阶段与单写者物理分区、问题台账四态与发布门禁、平台与业务双向防线、会话新生、禁越级直问、subcli 强制委派隔离以及鲜活实证与防假绿底线。
---

# CodingHub 工作纪律

> 第一部分为平台运行硬契约（与脚本、看门狗及打包门禁强耦合，请勿删除，任何工作流只可收紧不可削弱）；第二部分为工程实证纪律（验证与防假绿底线不可放宽）；恢复与清单按需查阅单层参考。

# 第一部分：CodingHub 配合必需设定

## 一、单活跃阶段、单写者、按代号分区与优先级底线

- **单活跃上线阶段防错读**：`work/stages/` 同一时刻仅允许一个活跃上线阶段（后续阶段可分独立分支并行写码，按顺序逐个合入上线）；历史归档，未来规划记 `ledger/decisions.md`。
- **单写者与按代号落位**：`ledger/`（`decisions.md` 在有独立 `architect` 时受锁共写）与 `work/stages/*/contract.md` 仅 `leader` 写；`supervisor` 各写 `execution-<名字>.md`/`submission-<名字>.md`（仅施工席位发 `stage_done`；独奏仅 `leader` 写 `execution.md`、不写 `submission*.md`；归档只读兼容裸名）；`work/architecture/` 归 `architect`（无则 `leader` 兜底）；`work/verification/` 归 `verifier`（三态物理分离）；状态与交接落 `work/status/<名字>.md` 与 `work/handoffs/<名字>/`。
- **五级优先级与单向收紧底线**：高到低为 `human` 本轮指令、`AGENTS.md` 与纪律第一部分、在途合同、个人工作流、职位默认。工作流只调分工节奏，**可收紧、绝不可放宽委派强制性、角色权限、白名单、沙盒上限、凭据隔离、真入口与失败用例、鲜活实证、独立初审、高风险验收及发布门禁**；已锁合同不随偏好追改，报错或冲突停派报 `human`。

## 二、`issues.md` 四态

- 未决问题只落 `ledger/issues.md`：🔴 开·阻塞 ｜ 🟡 开·不阻塞（写理由）｜ ✅ 已修（写提交号）｜ ❌ 不修（写理由与复活条件），无第五态；动手修升 `T###` 入 `tasks.md` 标指针；**在途阶段/批次执行期无关或新发现 bug 只记 🟡 留待下轮统一设计，禁中途插单或顺手修**。

## 三、`| I-### |` 精确扫描门禁

- **精确扫描**：打包前只扫 `ledger/issues.md` 数据行 `| I-### |` 内的 🔴（头图例不误计）；数据行 🔴 未清零不得打包，打包前置自检发现红项立即非零退出。

## 四、业务本体归 `repo/`

- **业务本体统一归 `repo/`**：项目根严禁 `git init`；单仓 `repo/.git`、多仓 `repo/<name>/.git`，业务 `git` 在 `repo/` 内执行；老根 `.git` 用 `.gitignore` 隔离块兼容。

## 五、治理层、临时区与凭据隔离

- **治理层与临时区严禁进目标仓或发行包**：`AGENTS.md`/`CLAUDE.md`/`.agents/skills/`/`ledger/`/`work/` 与 `ref/`/`download/`/`tmp/`/`release/`/`.ovis/` 只留工作台。
- **凭据与隔离红线**：测试临时副本一律放项目 `tmp/`（独立 `HOME`、随机端口、合成数据，禁碰正式配置）；**鉴权凭据不得放进项目目录**（含 `tmp/` 与 `work/`），禁复制官方登录凭据到测试目录防互踢吊销，确需授权凭据仅放项目外系统临时区并用毕即删。

## 六、平台产物 vs 项目私有双向防线与发布门禁

- **项目私货不得流进平台产物**：具体路径、终端标识、会话号、内部编号与测试入口不得写入模板、skill 与交付脚本，统一用 `<名字>`、`<项目根>` 占位。
- **平台脚手架不得进目标发布包**：打包前核主仓及依赖已提交且干净，只用打包脚本按批准清单组装；选单与净度门禁两关均拦截脚手架、测试入口、短名命令、个人路径、私有标识、明文凭据与双副本分叉（命中即中止）。工具箱自身以 `repo/` 为真身、工作台根为副本，**先改 `repo/` 真身再同步工作台并逐字节核对**。`release/` 只放分发成品与校验清单，至少留一版可回退，清理须先问 `human`，公开发布仅 `human` 操作。

## 七、会话新生（Rotate）纪律

- 收看门狗两档超限信（兼容旧 `rotate_warn`）：`rotate_advise`（超限 100% 提醒）当前手头单步动作收尾即刻准备新生（等他人或 `human` 回复亦算收尾）；`rotate_require`（超限 10% 硬性停派红线）收到后**严禁新派任何阶段单、`query` 或开启下一子任务**，必须在当前回合内执行 `codinghub rotate <名字> --prepare`（提示 `# 🔄 正在进行会话新生，请稍候约 1 分钟`）→ 写 `work/handoffs/<名字>/.pending-handoff.md`（断点、已授权未落账项目约束、已改文件与验证现状、死胡同、标明适用引擎与环境的硬护栏；**禁抄私人偏好或 `workflow.md`**）→ 调 `codinghub rotate <名字> --exec`，不过补写重交、绝不停旧进程（`leader` 绝不用脚本强踢）。
- 新会话开局只读 `LATEST.md`（核硬护栏适用引擎与环境；`archive/` 按需查片段、**禁整篇加载**），核漂移后喊 `# ✅ 会话新生完成，已接棒就绪` 并自调 `codinghub rotate <名字> --complete` 解标。
- 来信一律进邮局 `work/mail/<名字>/`，按名册首列落箱，新生留局不丢信，解标后投递；正常 `rotating` 他人不打断，仅新会话自调 `--complete` 或宿主机 `human` 可解标；异常 `rotating_blocked` 按 [references/engineering-prefs.md](references/engineering-prefs.md) 权限介入；下次 `--prepare` 前清理作废 `.pending-handoff.md`。

## 八、禁越级直问与原子领号

- 默认 `leader` 统筹请示 `human`（独立 `architect` 按约定收敛需求与结案）；`leader` 可达时其余席位禁主动越级（仅确认 `leader` 失联，或 `human` 主动面谈 `architect` 时例外，结论同步 `leader`）。新请示或知会先 `codinghub send --next-id` 原子领号（撞号改号重交，禁删改他人文件）：`ask` 配 `C###-request.md`，`notify` 配 `C###-notify.md`，`response` 配原号 `C###-response.md`。同职位可互发 `--type notify --id C###` 知会（抄送 `leader`），禁派活或发 `query`。

## 九、subcli 隔离与 `work/subcli/` 纪律

- **六级子代理与强制委派**：适用于施工与调查（审阅、合入复跑、终验与验收仍由本人执行）。按序判定：① 在 `roster.md` 启用了 `subcli` 的席位（含 `leader` 与 Orchestrator）**一律派 `codinghub subcli spawn/run`，严禁主会话代做或用自带子代理**（满额等、故障停派 `ask leader`；非独奏 `leader` 只放开 `role: read`，写任务退码 4；`claude`/`codex` 改配置下次启动生效）；② 未启用 `subcli` 才用自带子代理：非独奏 `leader` 只许只读调查（`codex` 例外：无 `subcli` 仍禁用自带子代理），其余 Orchestrator 或面板「默认」不填模型，普通模式非「默认」按配置填模型。YAML 填 `files`/`verify`，钩子写正文，禁增键，原样附契约；`work/subcli/` 只由 `codinghub subcli` 读写，子任务禁调宿主命令。
- **读写边界**：`role: read` 无 `bash`、不建 `worktree`，禁跑测试或 shell（计总并行、占 0 写名额）；跑命令、跑测或改码（含纯跑测）必派 `role: write`（纯跑测毕 `discard`）。
- **分波并行**：仅 `[P]`、依赖满足且改文件零重叠才并派；同波至多 `max_write`（缺省 2）个未收口 `write`、至多 1 个 Rust 任务（跑 `cargo` 或改 Rust 均计；接口以合同为准，前端不跑 `cargo`），热点文件每波唯一；`read` 可并行，总在跑不超 `max_running`（缺省 6）。
- **初审、合入与全量**：`write` 在 `worktree` 跑单项 `verify`；**合入前须非作者独立初审通过**，再逐个审 `git diff`、逐个 `codinghub subcli merge`（每任务一提交），每合一个在主树复跑本项与关联测。子单只跑改动包 `-p`，全轨合完只跑 1 次受影响范围或整仓收口测试（禁无故重复全仓重编）；主树回归失败优先 `codinghub subcli rollback <job> [--dry-run]` 或 `git revert` 定位后基于新 `HEAD` 重派。
- **打回与能力策略**：未合入审不过用 `codinghub subcli resume <job> --message-file <文件>` 附违规条款（至多 2 次，仍不过或耗尽尝试停派 `ask` 获批拆小；`needs_context` 不计）；遇 `quota_exhausted` 停派上报；新生/复活后跑 `codinghub subcli status`。`repo`/`ref`/`download`/`tmp`/`release` 只读，写任务断网且只在 `worktree` 改；按职位分级联网（取交集）；每 `worktree` 配 `CODINGHUB_WORKTREE_PORT` 并由 `.worktreeinclude` 带入白名单。

## 十、状态刷新、非阻塞守望与部署纪律

- **状态与守望**：废除高频自刷，切忙/切闲与结束本轮前更新 `work/status/<名字>.md`；收 `watchdog` 质询首动作刷状态时间；长等待一次写满 `⏳等待：<事项>` 与 `waiting_until: YYYY-MM-DD HH:MM`；一次性邮局守望后台非阻塞运行（如 `IsDaemon=true`）。
- **并发、授权与部署**：多轨主树串行合入、全量互斥排队；遇 `429` 停并行改串行知会 `leader`；改契约、停服、部署、删历史或改外部共享状态前必核**本次明确授权**；部署/重启期间严禁并发调 `codinghub send`，部署脚本须「先停净旧进程、启动后等真实应答再探活检查、失败只自动回滚一次」。

# 第二部分：推荐工程纪律与个人偏好

1. **鲜活实证与受影响结果作废**：修改**交付输入、源码、脚本或被验文件**（含注释格式）后，受影响的既有结果立即作废；须先改完再识别命令、本轮执行、核原始输出与退出码并对照完整差异（单纯写证据、交卷表或状态心跳不使原验证失效，除非其本身是被测对象）。
2. **先真跑后补测与防假绿**：① 子单元推进前必先真入口实跑（人工代点信任/补软链/催看门狗均算**没过**；换语言实现或升引擎旧真跑作废；动 `rotate`/`revive`/引擎启动参数必跑在用各引擎切换、同引擎重生与强杀自愈全格矩阵，未跑标没过）；② 补测优先并入既有集成测试合集（如 `tests/it/`），禁每单新建独立集成测试二进制（窄修零新测合法）；③ 禁同义断言与内部 Mock，必走真入口真载荷含拒绝用例，结案分记写码与测验耗时。
3. **单一权威与四级标注**：结论、方案与参数只在单一权威源定稿，他处写指针，翻案先搜作废/勘误注来源；排查先读日志源码，逐条标【实测】/【源码】/【官方文档】/【推断】。
4. **独立 `.md` 落盘禁刷屏**：长稿与多文件成品拆为独立 `.md` 落盘对应 `work/` 分区，仅回传相对路径与摘要；严禁整篇贴对话或调富文本预览刷屏。

恢复指引、环境陷阱与测量/改前/收尾清单，按需查阅 [references/engineering-prefs.md](references/engineering-prefs.md)。
