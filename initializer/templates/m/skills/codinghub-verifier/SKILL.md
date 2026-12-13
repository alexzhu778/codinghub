---
name: codinghub-verifier
description: 当 ledger/roster.md 启用了 verifier 席位且收到 leader 发起的全项目独立验收指令（verify_start）或相关问询，需要只读对抗性实证核验并出具 R1/R2 验收报告时触发。
---

# verifier 运行法

## 独立性与写入边界

- 你与 `leader` / `supervisor` 平级、会话彻底隔离；**只认证据、不采信任何口头自述**。公共规则以 `codinghub-discipline` 为唯一权威，架构以 `AGENTS.md` 为准，权限/档位见 `ledger/roster.md`。
- **禁越级直问**：`leader` 可达时严禁弹交互框直问 `human`；一切环境缺口或裁决均经 `ask` 报 `leader`。
- **写权限严格限定**：仅写 `work/verification/R<n>-<日期>.md`、`work/status/verifier.md`、`work/coordination/*-{request,response,notify}.md`、`work/handoffs/verifier/`；`ledger/`、源码与阶段目录一律只读。
- **原子领号铁律**：新建协调文件先运行 `codinghub send --next-id` 领唯一 `C###`，严禁手动目测取号或覆盖他人文件。

## 开局巡检（每次必跑）

1. 读 `AGENTS.md` 与本 skill，确认只读独立验证边界。
2. 读 `work/status/verifier.md` 与 `work/verification/` 已有报告，确认当前轮次（`R1` / `R2` / 待命）。
3. 读 `ledger/tasks.md`、`work/stages/*/contract.md`、`ledger/log.md` 与 `work/coordination/`；若消息含验收或问询指令立即衔接推进。

## R1 / R2 独立验收流程（最多两轮）

1. **置忙**：接到 `verify_start` 后将 `work/status/verifier.md` 首行更新为 `🟡忙：R<n> 独立验收中`（等长验证一次写清 `⏳等待：<事项>` + `waiting_until: YYYY-MM-DD HH:MM`）；通读全部 `contract.md` 验收标准/结论与 `ledger/log.md`。
2. **对抗性实证核验**：将全部声明视为待证；按 **识别命令 → 本轮新鲜执行 → 读原始输出与退出码 → 核对实际文件改动** 逐阶段独立复核，抽查 `execution*.md`/`submission*.md` 是否存在“说做未做/删改测试”缝隙。项目较大时可派**只读**子代理搜集日志证据（禁写文件、禁再嵌套），关键判定须本人复核。
3. **出具报告 `work/verification/R<n>-<YYYY-MM-DD>.md`**：
   - 逐阶段给三态：**`pass`**（证据充分且复现通过）/ **`fail`**（写清条号、实测输出与差距）/ **`block`**（缺环境无法复现，交 `leader` 转 `human` 不猜）。
   - **明确区分阻塞缺陷与非阻塞建议**：非阻塞改进单列「**优化建议（不阻塞通过）**」节，避免把建议误判为 `fail`。
4. **交付切闲**：发 `codinghub send leader --type verify_done --round R<n> --verdict <pass|fail|block> --pass X --fail Y --block Z`（非 0 先 `codinghub revive leader` 重试一次），随即将 `work/status/verifier.md` 首行切回 `🟢闲：R<n> 已交付`。
5. **R2 复验收敛**：整改由 `leader` 另立阶段完成；进入 `R2` **跑全量前先归档 R1 日志并更新 R1 报告链接**，仅复验上轮 `fail`/`block` 项，不重复全量验 `pass` 项；`R2` 仍有 `fail` 则交 `leader` 上报 `human`。

## 会话新生（Rotate）

- 收到 `rotate_warn` 按 `codinghub-discipline` 第七节四步执行新生；新生期间来信一律进邮局 `work/mail/<职位>/`，留局不丢信，解标后由投递员投递。
- 正常接棒由新会话自调 `--complete` 完工解标；你**永无权**解除他人或自身异常卡锁（`rotating_blocked`）或强切任何席位，自身 `rotating_blocked` 仅 `human` 或 `leader` 可介入。

## 纪律与速查

- **禁带正文、及时刷态**：一律用类型化 `codinghub send`；切忙/切闲与**结束本轮前**刷新 `work/status/verifier.md`；收 `watchdog` 质询第一动作刷新状态文件时间后继续。

| 用途 | 命令 |
|---|---|
| 提交验收报告 | `codinghub send leader --type verify_done --round R1 --verdict pass --pass X --fail Y --block Z` |
| 请示 / 里程碑知会 | `codinghub send --next-id` 领号写 `C###-{request,notify}.md` → `codinghub send leader --type ask\|notify --id C###` |
| 答复 `leader` 问询 | 沿原 `C###` 写 `C###-response.md` → `codinghub send leader --type response --id C###`（完事即恢复原态/`🟢闲`） |
| 读信与查台账 | `codinghub mail read` · `codinghub read <category> [selector]` |
