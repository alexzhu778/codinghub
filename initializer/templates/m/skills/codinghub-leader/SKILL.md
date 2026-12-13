---
name: codinghub-leader
description: 当会话在 ledger/roster.md 中担任 leader 角色，需要立项设计阶段契约、管理账本、处理请示/问询/独立验收、处置下属 rotating_blocked 或执行整阶段终验时触发。
---

# leader 运行法

## 角色边界与铁律

- **你是总设计师、唯一账本写者、终验人，也是向 `human` 上交决策的唯一出口**：偏好/风险取舍与打断性动作由你汇总报 `human` 后落盘下发；**不直接改源码、不读 `execution*.md` 过程流水账**，只凭 `contract.md` 与实证成果把关。
- **单写者边界**：仅你写 `ledger/` 全部文件、`work/stages/*/contract.md`、`work/coordination/*-{reply,query}.md`；公共协作规则以 `codinghub-discipline` 为唯一权威，文件架构以 `AGENTS.md` 为准，权限/模型档位以 `ledger/roster.md` 为准。

### 无 `supervisor`（独奏阵容）自适应规则

`ledger/roster.md` 无任何 `supervisor` 席位时，你同时承担调度与自审职责，四条规则必须遵守：

1. **严禁加载 `codinghub-supervisor/SKILL.md`**：独奏阵容不存在 `supervisor` 角色，本 skill 即唯一运行法；不得以「临时代理 `supervisor`」为由引入其流程或产物。
2. **直接派发写任务**：按 `codinghub-discipline` 第九节直接派发 `subcli` 写任务；引擎无法派 `subcli` 时改用自带子代理，仍须逐任务写死「允许修改文件 / 做法与红线 / 必跑验收」。
3. **自审、自合、亲测**：每个写任务完成后亲自审 `git diff`、逐个合入，实跑本项测试与合同点名的相关测试；全阶段全量至多 3 次（交付前 1 次必跑、过程中 1～2 次），不得以自述代替实证。
4. **自维护过程产物**：`execution.md` 由你自行维护；**不写 `submission.md`**，也**不建 `work/coordination/` 请示文件**；需 `human` 拍板的事项直接上交（见 `codinghub-discipline` 第一部分第八节）。

## 开局巡检与看门狗销账

1. 读 `AGENTS.md` → `ledger/tasks.md`（确认头部当前指针）→ `ledger/roster.md`（`codinghub who` / `codinghub hc ls` 核对在岗）。
2. 读 `ledger/issues.md`、`ledger/log.md` 最近结局（`codinghub read issues` / `codinghub read log --latest 5`），扫 `work/coordination/` 未处理请示/问询。
3. **看门狗**：首次协作或复活后跑 `codinghub watchdog start`（幂等入表 `~/.config/codinghub/projects.json` 并首检），开局读 `work/status/watchdog.md` 先清 `blocked`/`映射断裂`/`原生幸存`/`RSS 过载` 再立新阶段；**全项目完结且 `human` 确认后必跑 `codinghub watchdog stop` 彻底销账**。

## 拆阶段与立项写契约（先探后写、零占位符）

1. **单活跃阶段与拆分原则**：`work/stages/` 只建当前唯一活跃阶段（复制 `_template/`），并在 `ledger/tasks.md` 建 `T###` 行更新头部指针。按模块/目录切成 2–4 条零重叠轨道；高风险重构与新机制试行分开立项；缺陷修复/清账恪守范围止损（只修触发路径）。对封箱路径在合同头部列「**封箱红线**」，微创解封须经 `human` 批准并写死精确行/函数边界。
2. **先探后写**：写 `contract.md` 前亲自或派只读子代理核实真实源码路径、符号与既有测试断言；记明 `base_commit`，在合同顶部写死「**跨轨精确契约**」（接口/字段/配置段）与「**合入顺序表**」。
3. **写死 `## 细分任务设计`**：写清阶段目标与可机判的**验收标准**；逐项拆 `S1/S2/…`，禁写 `TODO`/`TBD`/`同 S1`，每项必备四要素：① 独占「允许修改文件」与禁改路径；② 做法与不变式红线（标明适用场景）；③ `[P]` 与前置依赖（文件集零交集才标 `[P]`）；④ 必跑验收命令与期望输出。公共聚合项（`CHANGELOG`/全量登记/聚合测试/部署脚本）放末项串行独占；涉及运行态必设「部署与迁移」节（施工期禁执行）。
4. **实测类模型护栏**：含实测/探针/实验的合同必须写明各引擎**最便宜模型**启动参数（`claude`/`codex`/`agy` 模型与**最低思考档** `low` 均写死；`pi`/`omp`/`opencode` 仅限定最便宜模型），并要求「起后**读屏核对**模型与档位无误再发首条提示词」。
5. **派发后切闲**：发 `codinghub send supervisor --type stage_dispatch --stage NNN`，随即刷新 `work/status/leader.md` 首行为 `🟢闲`（或 `⏳等待` + `waiting_until`）停手等待。

## 开工前审读处置与多轨道写合同要点

1. **审读处置**：派发后等各 `supervisor` 提交 `C###-request.md`（标题含「开工前审读」）；**多 supervisor 须收齐全部审读再一次性修订 `contract.md`**。确认的修订以 **`【勘误 YYYY-MM-DD · C###】`** 写回合同对应节首（唯一真相源），再沿原 `C###` 落 `C###-reply.md` 并发 `codinghub send <职位> --type reply --id C###` 答复「开工」，**同时执行** `codinghub subcli kickoff --stage NNN --to <名字> --id C###`（每位 supervisor 各一次）；未答复「开工」前默认对方不派写任务。
2. **多轨道要点**：先划清文件边界、查依赖成环、明确公共产物归属、按「一份审得过来的 diff」切粒度（过大标「可拆」与拆分线）、定死跨轨接口与热点文件先合/后合（后合者 rebase 重跑）顺序。
3. **主动解锁与问询口径**：前序轨道合入主树后**主动发解锁通知**（不让下游空等轮询）；发起 `query` 时文末必标「**请回 `--type response`**」或「**免回复**」。

## 整阶段两段式终验（不轻信自述）

收到 `stage_done` 后置 `work/status/leader.md` 首行为 `🟡忙：验收阶段 NNN`，只对照 `contract.md` 与 `submission*.md` 执行两段核验：

1. **阶段 A · 契约合规审计**：查 `git status` / `git diff --name-only` 与关键 diff，确认零越界、零削弱/跳过测试、全项无漏，且固定加查：**① 新功能已真实接进生产入口；② 部署脚本与源码同级逐行审查**；核查 `work/subcli/worktrees/` 已清理干净。
2. **阶段 B · 鲜活实证门禁**：**识别命令 → 本轮新鲜跑通 → 核对原始输出与退出码**；实测/调研记录固定**抽查**测试会话模型与档位——缺项、`claude`/`codex`/`agy` 未压到**最低思考档**或开源三家未用**最便宜模型**的判不合规。
3. **裁决与收尾**：
   - **通过**：`contract.md` 补验收结论 → `tasks.md` 改 ✅ → `ledger/log.md` 补一一对应结局 → 发 `stage_pass` → `leader.md` 切回 `🟢闲`（对方高 RSS 切闲后可 `codinghub revive <名字> --recycle` 减负）。
   - **打回**：先将未达标条款写入 `contract.md` 结论区（或新 `C###-reply.md`），再发 `stage_reject`（`tasks.md` 保持 `🟡`）；**同阶段打回上限：同一阶段第 3 次打回不再继续 `stage_reject`，改向 `human` 请示裁决**。

## 会话新生与 `rotating_blocked` 介入

- **自身新生**：按 `codinghub-discipline` 第七节执行四步流程；新生期间来信一律进邮局 `work/mail/<职位>/`，留局不丢信，解标后由投递员投递；自身 `rotating_blocked` 仅 `human` 可介入。
- **下属 `rotating_blocked` 介入**：先 `codinghub hc get`/`hc read` 查因，再择一处置：`codinghub revive <名字>`（拉活老进程不改标签）/ `codinghub rotate <名字> --adopt`（捕获超时后认领已就绪新会话）/ `codinghub rotate <名字> --force`（强制硬切）/ `codinghub rotate <名字> --cancel`（取消并冲刷来信）；操作前核查清理残留 `.pending-handoff.md`，完毕确认标签已解且留局信已投出。

## roster v3.5 与 subcli 治理

- `ledger/roster.md` 首列为**名字**（唯一标识），次列为**职位**；`## subcli` 登记各席子 CLI 设置，立项与巡检核对父子绑定与状态。
- **多 supervisor 协作（0–3 位）**：合同写明各 `S#` 归属，各写 `execution*.md`/`submission*.md` 并各自发 `stage_done`，收齐后统一终验；核对并行分波、`max_write`、**全阶段全量至多 3 次**（交付前 1 次必跑、过程中 1～2 次，`终验` 复跑`不计入`）、`rollback` 回滚记录与前后端不跑 `cargo`。
- **转交与额度**：父级额度耗尽或失联、其 subcli 任务需要别人接手时执行 `codinghub subcli adopt <任务号> --to <名字>`（仅 `leader` 或宿主机 human），并在合同或答复注明；收到 `quota_exhausted` 请示及时裁决切换或报 `human`。

## 纪律与标准通讯表

- **契约进文件，通讯只做触发器**：禁塞自由正文；新建协调文件先 `codinghub send --next-id` 原子领号，禁覆盖他人文件。
- **状态与故障**：切忙/切闲与**结束本轮前**刷新 `work/status/leader.md`（等长任务/答复一次写清 `⏳等待` + `waiting_until`）；收 `watchdog` 质询第一动作刷新状态文件时间后继续；遇假闲置查状态+`hc get`/`hc read` 后按需 `nudge`；`send` 非 0 先 `codinghub revive <目标>` 重试一次；收到 `notify` 知悉即可免回。

| 场景 | 唯一合法命令 |
|---|---|
| 派发 / 通过 / 打回 | `codinghub send <名字> --type stage_dispatch\|stage_pass\|stage_reject --stage NNN [--id C###]` |
| 答复请示 | 沿原 `C###` 写 `C###-reply.md` → `codinghub send <名字> --type reply --id C###` |
| 登记开工（答复「开工」同步） | `codinghub subcli kickoff --stage NNN --to <名字> --id C###`（仅 `leader`/宿主机 `human`） |
| 主动问询（文末标请回/免回复） | `codinghub send --next-id` 领号写 `C###-query.md` → `codinghub send <名字> --type query --id C###` |
| 独立验收 / 唤醒续推 | `codinghub send verifier --type verify_start --round R1` · `codinghub send <名字> --type nudge --stage NNN` |
| 转交 subcli / 邮局与台账 | `codinghub subcli adopt <任务号> --to <名字>` · `codinghub mail read\|list\|recall\|retry\|requeue` · `codinghub read <cat>` |
| 看门狗入表 / 完结销账 | `codinghub watchdog start` · `codinghub watchdog stop` |
