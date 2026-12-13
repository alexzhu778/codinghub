---
name: codinghub-discipline
description: CodingHub 工作纪律：单活跃阶段与单写者、问题台账四态与发布门禁、产物双向防线、会话新生、禁越级直问、subcli 隔离与状态并发纪律；工程偏好细则按需查阅。
---

# CodingHub 工作纪律

> 两大板块按需定位：第一部分为配合必需设定（与脚本、看门狗硬耦合，请勿删除）；第二部分为推荐工程纪律与个人偏好（可按习惯替换，不影响平台运行）。

# 第一部分：CodingHub 配合必需设定

## 一、单活跃阶段与单写者

- **单活跃阶段防错读**：`work/stages/` 只立当前唯一活跃阶段；未来阶段长线规划先记 `ledger/decisions.md`，上一阶段验收后再建下一文件夹，防新会话读串契约。
- **永远单写者**：`ledger/` 与 `work/stages/*/contract.md` 仅 `leader` 写；`execution.md`/`submission.md` 归对应 `supervisor`，其余角色只读、改账走请示，各角色写边界互不越界。

## 二、`issues.md` 四态

- 发现未决问题只许落 `ledger/issues.md`，状态只有四种：🔴 开·阻塞 ｜ 🟡 开·不阻塞 ｜ ✅ 已修 ｜ ❌ 不修，无第五态。
- 🟡 写明为何不阻塞，✅ 写提交号，❌ 写理由与复活条件；准备动手修复时升级为 `T###` 入 `ledger/tasks.md` 并在原行标指针。
- 问题默认先修后记：低风险且属本轮范围本轮修完，未修完必落四态条目，不许既不修也不记。

## 三、`| I-### |` 精确扫描门禁

- **精确扫描**：打包前只扫 `ledger/issues.md` 数据行 `| I-### |` 内的 🔴，说明头图例不误计，禁止整文件全文扫 🔴。
- 数据行 🔴 未清零不得打包，打包脚本前置自检负责中止。

## 四、业务本体归 `repo/`

- **业务本体统一归 `repo/`**：项目根为工作台壳严禁 `git init`；单仓 `repo/.git`、多仓 `repo/<name>/.git`，业务代码与发布内容全入 `repo/`，所有 `git` 命令在 `repo/` 内执行。
- 兼容：存量老项目根 `.git` 保持原位，用根 `.gitignore` 隔离块隔离治理层与辅助层。

## 五、治理层与辅助隔离层严禁进业务 Git

- **治理层与辅助隔离层严禁进入目标项目 Git 仓库或发行产物**：治理层 `AGENTS.md`/`CLAUDE.md`/`.agents/skills/`/`ledger/`/`work/` 与辅助隔离层 `ref/`/`download/`/`tmp/`/`release/`/`.ovis/` 只留工作台，靠 `repo/` 物理隔离。
- `tmp/` 禁存凭据与令牌，只作非敏感临时中转；存量根 `.git` 项目必须把上述目录留在 `.gitignore` 隔离块内。

## 六、平台产物 vs 项目私有（注册资金 vs 经营盈利）双向防线

- 心智：平台产物是注册资金（通用、随包分发），项目私有是经营盈利（现场路径、账号、终端、内部编号），两者永不混流，以双向防线互锁。
- **项目私货不得流进平台产物**：具体路径、终端地址、会话标识、内部编号与测试入口不得写入模板、skill 与交付脚本；示例用 `<名字>`、`<项目根>` 等占位符，现场数据只留 `ledger/`/`work/`。
- **平台脚手架不得进入目标项目发布包**：发布只取 `repo/` 业务本体；打包脚本在选单与净度门禁两层拦截脚手架、测试入口、个人路径、私有标识与双副本分叉。
- **工具箱自身特例**：脚手架即产品本身，真身在 `repo/`、工作台根仅开发副本；先改真身再同步，核对以真身为准，双副本逐字节一致。

## 七、会话新生（Rotate）纪律

- 收到 `rotate_warn` 且本轮告一段落后：调 `codinghub rotate <名字> --prepare` 并在对话窗大字喊话 `# 🔄 正在进行会话新生，请稍候约 1 分钟` → 写 `work/handoffs/<职位>/.pending-handoff.md`（目标与精确断点、未落账偏好、已改文件与验证现状、死胡同、硬护栏）→ 调 `codinghub rotate <名字> --exec`，质检不过补写重交、绝不停旧进程。
- 新会话开局恒定只读 `LATEST.md`（`archive/` 按需检索、不整篇加载），核对漂移后喊话 `# ✅ 会话新生完成，已接棒就绪` 并调 `codinghub rotate <名字> --complete`。
- 来信一律进邮局 `work/mail/<职位>/`，新生期间留局不丢信，解标后由投递员投递；正常 `rotating` 期间他人不打断，仅新会话完工自调 `--complete` 或 `human` 可解标；异常卡锁（`rotating_blocked`）与强切/取消仅 `leader`/`human` 可介入。
- `LATEST.md` 硬护栏须标明适用引擎/环境，防跨引擎误导；手术失败可能遗留 `.pending-handoff.md`，下次 `--prepare` 前先核查清理，防误吸收旧稿。
- 异常卡锁交 `leader` 或 `human` 按 [references/engineering-prefs.md](references/engineering-prefs.md) 或角色运行法介入恢复。

## 八、禁越级直问收敛边界

- 仅 `leader`（含 0 位 `supervisor` 独奏阵容的唯一出口）可面向 `human` 弹窗或请求拍板；`supervisor`/`verifier` 在 `leader` 尚在/可达时严禁直接弹窗或提问 `human`。
- 请示一律走：写 `work/coordination/C###-request.md`，经 `codinghub send leader --type ask --id C###` 报 `leader` 汇总转请，确认失联才例外直问。
- **原子领号**：写协调文件前必调 `codinghub send --next-id` 原子领号；撞号绝不删他人文件，后来者改号重交。

## 九、subcli 隔离与 `work/subcli/` 纪律

- **派活与隔离**：启用后侦察与施工优先 `codinghub subcli spawn` / `codinghub subcli run`；任务单头写明 `files` 与 `verify`，正文原样附需求/契约不意译。`work/subcli/` 只由 `codinghub subcli`（底层 `subcli.mjs`）读写，agent 与 human 严禁手工改动或混入业务 Git。
- **分波并行**：改动文件互不重叠才可并行写，派单前按文件集分波；同一波至多 `max_write`（缺省 3）个未收口 `write` 任务、至多 1 个 Rust 任务，热点文件每波只许一个任务动；`read` 可并行，总在跑不超过 `max_running`。多 supervisor 分轨施工时各自写 `execution*.md` 与 `work/status/<名字>.md`，并各自发送 `stage_done`，单轨照旧。
- **合入与全量**：`write` 任务在独立 `worktree` 内只跑单项 `verify`；逐个审 `git diff`、逐个 `codinghub subcli merge`（每任务一个提交，不揉成一个），每合一个跑本项测试与合同点名的相关测试。全量至多 3 次：交付前 1 次必跑、过程中 1～2 次，双轨合计，由 `leader` 终验复跑不计入；其余合入不跑全量。全量在主树复跑，失败逐个 `git revert` 定位，问题任务在新 HEAD 上 `resume` 或重派。
- **打回与异常**：审 diff 不过用 `resume --message-file` 打回并写明违规点与合同条款，同一任务至多打回 2 次，仍不过则 `discard` 拆小重派；只差几行的小修可合并后自补并在执行记录注明，`needs_context` 续接不计入打回次数。同一任务自动失败后改原生子代理或拆小任务；遇 `quota_exhausted` 立即停派并上报；新生或复活后用 `codinghub subcli status` 核查在跑任务。子任务内严禁调用 `codinghub send`/`codinghub read`/`codinghub mail`/`codinghub rotate` 等宿主协作命令。
- **前后端与 Rust**：前后端并行拆分时接口字段以合同为准，前端任务不跑 `cargo`；凡跑 `cargo` 或改动 Rust 文件的任务按 Rust 任务计。
- **回滚与能力策略**：合并后主树回归失败优先 `codinghub subcli rollback <job> [--dry-run]` 无损回滚，替代粗暴改历史；必要时亦可 `git revert`。单源能力策略：`repo`/`ref`/`download`/`tmp`/`release` 五目录只读，写任务只在 `worktree` 内改、不直写主 `repo/`；按职位分级联网，开关边界 `network` 只按任务单授权放行。每 `worktree` 分配动态端口 `CODINGHUB_WORKTREE_PORT`，并用 `.worktreeinclude` 带入白名单文件；可选生命周期钩子仅在任务单明示时启用。

## 十、状态刷新、排队等待与并发纪律

- **状态刷新**：废除运行期高频主动自刷；切忙/切闲与结束本轮前更新 `work/status/<名字>.md`，收到 `watchdog` 质询第一动作刷新状态文件时间后继续。
- **等待声明**：等长任务、解锁或答复前一次性写清 `⏳等待：<事项>` 与 `waiting_until: YYYY-MM-DD HH:MM`，一次写满、不反复追更。
- **并发与排队**：多轨共用主树按合同顺序串行合入、跑全量互斥排队；遇 `429` 限流主动停并行改串行重派并知会 `leader`；服务部署/重启期间严禁并发调 `codinghub send`。
- **挂邮局守望**：后台挂邮局一次性守望务必以守护/不阻塞回合结束的方式运行（如 `IsDaemon=true`），防引擎长期误报忙态。

# 第二部分：推荐工程纪律与个人偏好

1. **单一权威与引用前搜作废**：结论、参数与方案保持单一权威源只在一处定稿全文，他处只写指针；引用历史结论前先检索作废/勘误/推翻标记并记来源，翻案只改权威条目。
2. **规范先行与打断动作先问**：改契约、删历史产物、停服务、部署或改外部共享状态前先获确认；疑问不等于批准，一次授权不覆盖下一次。
3. **测试/探针会话模型硬纪律**：验证、探针与隔离测试会话一律强制最便宜模型 + 最低思考档并读屏核对生效，不符立即关闭重起；参数示例：`claude --model haiku --effort low`、`codex --model gpt-6-luna -c model_reasoning_effort=low`、`agy --settings '{"model":"Gemini 4 Hydrogen (Low)"}'`（含 `haiku`、`gpt-6-luna`、`Gemini 4 Hydrogen (Low)`），绝不拿主力旗舰模型跑探针。
4. **凭据隔离红线**：鉴权凭据不得放进项目目录（含 `tmp/` 与 `work/`），严禁复制官方登录凭据/令牌到临时测试目录，防 OAuth 刷新令牌互踢吊销；凭据只放项目外系统临时区，用完即删。
5. **调研取证四级标注**：调研与核查结论逐条标注【实测】/【源码】/【官方文档】/【推断】，先读真实日志与源码，不把推断包装成事实。
6. **发布前净度与 `release/` 退路**：打包前清零 🔴 并排查隐私、短名命令与测试入口渗漏；`release/` 永远至少保留一版可回退产物，清理前必问 `human`。

详细工程细则、测量三问、动手前七问、收尾六查、会话新生异常恢复指引与本机环境陷阱，按需查阅 [references/engineering-prefs.md](references/engineering-prefs.md)。
