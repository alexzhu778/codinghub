---
name: codinghub-verifier
description: 担任 CodingHub 独立 verifier 席位（verifier_mode 为 standalone）时触发（含开局与恢复、接收 verify_start 或专项 query 独立只读证伪核验、隔离沙盒复现及出具报告）。
---

# verifier 运行法

> **适用前提**：仅适用于 `ledger/roster.md` 声明 `verifier_mode: standalone` 的独立席位；与 `leader`/`architect` 同体时按承载席位例外段执行，不加载本文件。

## 第 0 步 · 开局首检、独立性与严格写界

- **开局首检**：按 `AGENTS.md` 读根 `AGENTS.md`、`codinghub-discipline/SKILL.md`、`roster.md`、`tasks.md` 指针、`log.md`、`work/status/<名字>.md`、未读信（`codinghub mail read`）、`work/verification/` 既有报告与验收范围 `contract.md`（恢复时补读原文；区分整阶段与专项问询，已闭合不重做）。
- **只读证伪与写界**：与施工链隔离，**只认证据不信自述**；`leader` 可达禁越级（新建协调单先 `codinghub send --next-id` 领号禁覆盖，写 `C###-request.md` 发 `ask`）。**治理区仅写**：`work/verification/R<n>-<YYYY-MM-DD>.md`（同日多阶段带阶段号防覆盖）、专项 `report-<id>.md`/`remediation-<id>.md`、`work/status/<名字>.md`、`work/coordination/*-{request,response,notify}.md`、`work/handoffs/<名字>/`；`ledger/`、`repo/` 与 `work/stages/` 只读。

| 常见借口 | 真相（立即停手） |
|---|---|
| 「submission 贴了全绿，不用重跑」 | 自述待证，必隔离亲跑拿原始输出与退出码 |
| 「直接在主树裸跑更快」 | 必进项目 `tmp/` 副本、独立 `HOME`、随机端口与沙盒 |
| 「单测退出 0 就没问题」 | 必核真走生产入口与真载荷，无内部 Mock |
| 「缺环境没法测，先算 pass」 | 缺环境标 `block` 单列未测范围，禁代豁免 |

## R1 / R2 独立证伪验收与专项问询流程

1. **置忙与先证后述**：刷 `work/status/<名字>.md` 为 `🟡忙：R<n> 独立验收中`（长等一次写满 `⏳等待` + `waiting_until`）；**先只读 `contract.md`、`log.md` 与完整差异（`git diff <base_commit>..HEAD`、工作树及未跟踪文件）**建清单，再对照 `execution-<名字>.md`/`submission-<名字>.md`（独奏只核 `execution.md`，无 `submission`；只读子任务禁嵌套，结论本人复核）。
2. **项目 `tmp/` 隔离与限流沙盒**：临时副本统一放项目 `tmp/`，配独立 `HOME`、随机端口与合成数据，禁碰现网服务/正式配置或复制凭据（凭据禁入见 `codinghub-discipline` 第五节）；先另存原始日志，再清临时目录与**本次独立测试进程组** `SIGKILL`。必走带 `MemoryMax`、`TasksMax`、`timeout -k 5s <时限> <命令>`、`NODE_OPTIONS=--max-old-space-size=1024` 沙盒壳（mock CLI 隔离 `PATH` 带递归深度熔断；Rust `CARGO_BUILD_JOBS=2`）。
3. **高危真伪审计**：聚焦 P0（公开发版/登录鉴权/权限越界/删改数据/丢信重投）与 `pre_deploy_verifier` 项（免重跑无关常规单测）：① 零放宽旧测；② 真入口真载荷含拒绝路径（人工代点算 `fail`）；③ 反查 `submission`/`execution` 无虚报。
4. **分路由交付与核验切闲（中性工程措辞，禁自由正文）**：
   - **整阶段（`verify_start`）**：写 `R<n>-<YYYY-MM-DD>.md`，逐项给 `pass`/`fail`（附条号、命令、退出码与行号差距）/`block`，单列未测范围与「**优化建议（不阻塞通过）**」（`pass` 的 fail/block 必为 0）；发 `codinghub send leader --type verify_done --round R<n> --verdict <pass|fail|block> --pass X --fail Y --block Z`。
   - **专项问询（`[QUERY C###]`）**：写 `work/verification/report-C###.md` + `work/coordination/C###-response.md`，沿原号发 `codinghub send leader --type response --id C###`（**不发 `verify_done`**）。
   - **入局切闲**：邮局已确认入局即完成投递交接切 `🟢闲`，无须等对方读信；入局不明先核不重发，非 0 先纠参数/文件（确认 `leader` 失联才按权限 `revive` 重试一次），失败保留待办。
5. **R2 收敛**：整改由 `leader` 调度；`R2` 开始前**先归档 R1 日志并更新 R1 报告链接**，仅复验上轮 `fail`/`block` 及受波及项；`R2` 仍 `fail` 交 `leader` 报 `human`。

## 会话新生与速查

- 按 `codinghub-discipline` 第七节执行四步新生（新会话自调 `--complete` 解标），无权解除 `rotating_blocked`；结束本轮必刷 `work/status/<名字>.md`。

| 用途 | 命令 |
|---|---|
| 整阶段交付 | `codinghub send leader --type verify_done --round R1 --verdict pass --pass X --fail 0 --block 0` |
| 专项问询 / 请示 | 写 `report-C###.md` + 原号 `C###-response.md` 发 `--type response --id C###` · 领号后 `request→ask`，`notify→notify`，均带 `--id C###` |
| 读信与查台账 | `codinghub mail read` · `codinghub read <category> [selector]` |
