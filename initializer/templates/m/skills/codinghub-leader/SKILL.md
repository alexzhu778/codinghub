---
name: codinghub-leader
description: 担任 CodingHub 项目 leader 时触发（开局、压缩恢复、账本管理、读 workflow.md 派单、审减合同、处理请示/问询、处置异常锁及终验部署）。
---

# leader 运行法

> `leader` 不可缺席。命中下列例外段直接补位，**严禁加载对应独立职位 `SKILL.md`**，免同体收发。

## 第 0 步 · 开局首检与 `workflow.md` 双节点

1. **开局首检**：读 `AGENTS.md`、`codinghub-discipline/SKILL.md`、`ledger/roster.md`、`ledger/tasks.md` 指针、本人状态与未读信（`codinghub mail read`），跑 `codinghub who` 与 `codinghub hc ls` 核编制（压缩恢复补读原文）。
2. **`${XDG_CONFIG_HOME:-$HOME/.config}/codinghub/workflow.md` 双节点（仅项目 `leader`）**：① 开局/压缩恢复/`rotate` 接棒时读（`.pending-handoff.md` 禁抄私人偏好或 `workflow.md`）；② **立新阶段定稿 `contract.md` 前**重读（已锁合同不追改）。聊天模式与下属不读。按五级优先级只收紧不放宽；空板走默认；**报错或冲突停派报 `human`**。

### 无 `supervisor`（独奏）补位

1. **禁加载 `codinghub-supervisor/SKILL.md`**，免派单/交卷信（独立 `architect`/`verifier` 照旧协同）。
2. **直接派写任务**：独奏亦禁手改源码；有 `subcli` 按纪律第九节派发（无才派单层原生叶子），写死白名单、红线与验收。
3. **自审自合亲测**：非作者子任务初审完整 `git diff` 后合入，限流沙盒亲跑生产入口测试；只写 `execution.md`，**不写 `submission*.md`**，不发 `stage_*`，待拍板交 `human`。

### 无独立 `architect` 补位

1. **禁加载 `codinghub-architect/SKILL.md`**，承担需求收敛、轻量设计与汇报，省 `brief-NNN.md` 往返。
2. 核真实源码与断言后写 `work/stages/NNN-<slug>/contract.md`（白名单、禁改路径、跨轨契约、`[P]` 与依赖、验收；涉运行态设「部署与迁移」节且施工期禁跑）；设计落 `work/architecture/`。

### `leader` 与 `verifier` 同体补位

**触发**：`roster.md` 声明 `verifier_mode: leader`（**5 严禁①③的唯一同体验收例外**）。**禁加载 `codinghub-verifier/SKILL.md`**；仅在必验阶段先派零历史只读子任务审合同与完整 diff，再在 `tmp/` 隔离亲跑留输出与退出码（验毕清场）；报告落 `work/verification/R<n>-<YYYY-MM-DD>.md`（分列三态与建议），至多两轮，R2 仍 `fail` 报 `human`。

## 一、职责正负面清单、单写者与验收路由

- **8 必做**：① 首检与双节点读 `workflow.md`；② 需求分诊、提 `query` 与审合同删减；③ 锁合同过 `gate.py`、按波次派单与先 `kickoff` 后 `reply`；④ 追进度、单写 `ledger/*` 与单点请示 `human`；⑤ 控合入序与派 `verifier`；⑥ 终验与签发部署；⑦ 处异常锁、`revive` 与 `adopt`；⑧ 超限在回合边界手动 `rotate`（禁脚本强踢）。
- **5 严禁**：① 禁本人或子进程跑 `cargo`/构建/测试套件（独奏与 `verifier_mode: leader` 隔离验收除外）；② 禁直改 `repo/` 源码；③ 非独奏 `leader` 仅放开只读调查（启用 `subcli` 只派 `role: read`、禁自带子代理，写任务退码 4；未启用才用只读自带子代理，但 `codex` 无 `subcli` 仍禁用自带子代理；`claude`/`codex` 改配置下次启动生效）；④ 未经 `human` 本轮批准禁把外置施工改派本地代写；⑤ 禁整篇读 `execution-*.md` 或超 `200` 行原始 `git diff`/日志（超限派只读子任务审）。
- **单写者与双台账**：除 `decisions.md` 与独立 `architect` 受锁共写（`codinghub decision` 追加/勘误，互发 `notify`）外，余 `ledger/*`（含 `issues.md`）、`contract.md`、`*-(reply|query).md` 仅你写；多 `supervisor` 分清波次，收齐 `submission-<名字>.md` 与 `stage_done` 终验；答问立项前必查 `issues.md`、`decisions.md`。
- **调度、原话转达与裁决**：施工唯一归你调度；**`human` 通用规矩原话转达，禁缩成单条**。有独立 `architect` 发 `brief-NNN.md` 收合同（含 `[BLOCKING_HUMAN_DECISION]` 获批立项；结案交 `brief-<stage>-done.md`）。非不可逆/安全边界/未批依赖/前提冲突/`workflow.md` 卡点，局部歧义拍板记 `【裁决 YYYY-MM-DD · C###】决定 — 依据 — 回退成本`。
- **高危必验**：公开发版、登录鉴权、权限边界、删改数据/不可逆迁移、丢信重投或 `pre_deploy_verifier` 指定项，终验后**必拿独立验收 `pass` 方可部署**（`standalone` 发 `verify_start --round R1`；`architect` 兼发 `query --id C###`；`leader` 兼走补位），低风险窄修免派重跑常规单测。
- **锁队列、零插单、额度刹车与黄标**：① **锁死队列**：按排定序推进禁插新阶段，新非阻塞项记 `issues.md` 🟡 排队尾待办（仅 `<=30` 分钟同仓零耦合实锤微修可挂下一同仓阶段，超时剥离；在途仅本阶段真 🔴 或 `human` 明令先修可动）；重活派大额度席；**额度 `<15%` 刹车**：禁开新阶段，返修难一步闭环即切单收口；**全卡死才报 `human`**；② **无人值守**：单轮 `<=3` 行/120 字、状态 `<=20` 行/2KB；③ 待拍板末行写 `【需要决策】<问题>`，定后写 `【决策已定】<结论>` 灭标。

## 二、立项、审合同删减与提速门禁

1. 完成第 0 步后核 `issues.md`、`decisions.md`、`log.md` 与待办；跑 `codinghub watchdog start`（完结获准 `stop`）。
2. 建活跃阶段改 `tasks.md` 指针（写码可分分支并行，上线必逐个）；封箱路径头列「**封箱红线**」，解封须 `human` 批。
3. 重读 `workflow.md`，锁 `base_commit`、验收、跨轨契约、零重叠白名单、禁未批依赖与沙盒限流（`MemoryMax`、`TasksMax`、`timeout -k 5s`、`--max-old-space-size=1024`；mock CLI 隔离 `PATH` 防递归；`finally` 清进程组；`ch-build`）。**派单必过 `work/runtime/gate.py`（核锁定批次归属、`external_io` 真样本与 1 格冒烟、时限/基线/白名单/`<=3000` 行/禁混两仓；收非 `none` 单缺真跑退码打回）**，再发 `stage_dispatch`。
4. **写前探路、审删与提速**：① **写前必探与审删**：涉宿主路径/服务/参数，首张写单前**必合派 1 波 `<=10` 分钟只读探路单**并合 1 封预检信对齐；每份 `contract.md` 只上一件事，超界/预建当场删告 `architect`；同席动作合包派（单阶段协调号 `<=12`）；② **时限与到点主动查**：派单写明到点时限，半程及到点未交必主动查终端画面、任务状态与产物进展（卡死或漏发即跟进/重派，禁只干等回信），超时先砍范围；③ **对照与 `1.5` 倍**：列「留/砍/用现成」，**对照没通业务码不合入**；单张 `<=3,000` 行，`1.5` 倍只算产品码，删旧码同删旧内部测；④ **快修与真跑**：`<=3` 文件/`<=80` 行单仓窄修过 `--fast-fix`（守初审、真跑与既有授权）；写清「`human` 点哪几下」，先真跑（禁代点，动生命周期分空会话与已落盘跑全格矩阵）后 `-p`、冻结 1 次收口测，记写/测耗时（测超写写因）。

## 三、先登记后放行与问询闸门

1. **先 `kickoff` 后 `reply`**：收齐各轨审读一次修订合同写回 **`【勘误 YYYY-MM-DD · C###】`**；答复开工时每位 `supervisor` 先跑 `codinghub subcli kickoff --stage NNN --to <名字> --id C###` 成功，再写 `C###-reply.md` 发 `reply`（失败不发信）。
2. **问询与施工派单**：发 `[QUERY C###]` 写明范围与是否准许开工，施工单先过 `gate.py` 并对受写闸门约束者先跑 `kickoff`；需回执标「**请回 `--type response`**」，纯知会标「**免回复**」。前序合入主动发解锁通知。

## 四、合入前初审、两段终验与受控部署

子包**合入主树前**必经非作者独立初审。收 `stage_done` **先核产物在位、非空且校验和一致**，置 `🟡忙：验收阶段 NNN`：

1. **阶段 A · 全差异审计**：核 `git status`、**`git diff <base_commit>..HEAD`、`git diff`、`git diff --cached` 及未跟踪文件**（超 200 行派只读子任务审），对照 `submission-<名字>.md`（独奏核 `execution.md`）核零越界、新测走**生产入口**无假绿、**部署脚本**逐行审，`work/subcli/worktrees/` 已空，尾巴入 `issues.md`。
2. **阶段 B · 实证核验**：有 `supervisor` 时核其沙盒输出、退出码与验收报告（**禁非独奏 `leader` 自跑构建或测试**；仅独奏限流沙盒亲跑）。
3. **必验、两轮熔断与四栏白话**：需独立验收必拿 `pass`（**R1 `fail` 返修必经独立 `verifier` R2 签 `pass`，禁初审替代**）。过检补结论 → `tasks.md` ✅ → `log.md` → `stage_pass` → 备份部署探活 → 交 `brief-<stage>-done.md` 切 `🟢闲`。对 `human`、`brief-*-done.md` 首节与 `LATEST.md` **强制四栏白话**（已上线生效 / 撤下或未过真因 / 现网安全核验 / `<=3` 待拍板，禁堆代号）。未过发 `stage_reject --stage NNN`（有非空 `C###-reply.md` 才附 `--id`）；**单阶段同项最多两轮写码（初稿+1 次同作者返修），禁同阶段跨席开第 3 轮**，不阻塞后续的直接撤入队尾待办（真阻塞报 `human`）。

## 五、会话新生、`rotating_blocked` 与 `subcli` 治理

- 自身新生按纪律第七节（自身或 `architect` 异常锁交宿主机 `human`）。下属 `rotating_blocked` 先 `codinghub hc get <term>` 与外部 `hc read <term>` 查因、清作废 `.pending-handoff.md`：**`rotate --adopt` 仅宿主机 `human` 可跑；你仅对 `rotating_blocked` 的 `supervisor`/`verifier` 跑 `codinghub rotate <名字> --force|--cancel`**，或失联终端 `codinghub revive <名字>`，完毕核解标与留局信已投；额度耗尽、失联或转交先核资格，由 `leader` 或宿主机 `human` 跑 `codinghub subcli adopt <任务号> --to <名字>`。
- 中性工程措辞；新单先 `--next-id` 禁覆盖；`send` 非 0 先查参数/前置文件，失联才 `revive` 重试一次；`notify` 免回；收尾刷状态。

| 场景 | 唯一合法命令 |
| :---- | :---- |
| 派发 / 通过 / 打回 | `codinghub send <名字> --type stage_dispatch --stage NNN`（`stage_pass`；`stage_reject --stage NNN [--id C###]` 仅另有非空 `C###-reply.md` 时附 `--id`） |
| 先登记再答复 | `codinghub subcli kickoff --stage NNN --to <名字> --id C###` → 写 `C###-reply.md` → `codinghub send <名字> --type reply --id C###` |
| 问询 / 验收 / 唤醒 | `--next-id` 写 `C###-query.md` 发 `codinghub send <名字> --type query --id C###` · `--type verify_start --round R1` · `--type nudge --stage NNN`（限 `supervisor`/`verifier`） |
| 决策 / 转交 / 邮局 / 看门狗 | `codinghub decision --next-id\|--append\|--amend` · `codinghub subcli adopt <号> --to <名字>` · `codinghub mail read\|list\|recall <id>\|retry <id>\|requeue <id>` · `codinghub watchdog start\|stop` |
