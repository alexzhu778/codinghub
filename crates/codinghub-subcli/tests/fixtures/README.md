# 脱敏日志夹具来源说明

本目录夹具均为**合成脱敏样本**（虚构 session id、模型与正文，无任何真实凭据或真实任务内容）。

- `opencode-events.jsonl`：按 `scripts/subcli/adapters.mjs::parseOpencodeEvent`
  的字段规则构造（`sessionID` / `tool_use.part.state.status` /
  `text.part.messageID+text` 分片拼接 / `step_finish.part.tokens+cost+reason`）。
  本会话受 `subcli-write` 开发禁区约束（禁读工作台 `work/`），未直接采样
  本机真实 `pane.log`；形状与解析器逐字段对齐，字段级对拍由
  `tests/parity.rs` 的环境门控真实记录对拍在宿主侧补齐。
- `pi-events.jsonl`：按 `parsePiOrOmpEvent` 规则构造
  （`session.id` / `message_end.message.usage` / `stopReason`）。
- `claude`/`codex`/`agy`：`engines.json` 中 `canBeSubcli=false`，旧 JS 与本 crate
  均拒绝为其构建 argv / 解析事件（无夹具、无解析面）。

`meta-sample-full.json` / `meta-sample-minimal.json`：按
`crates/codinghub-rpc-types/src/subcli.rs::SubcliJobMeta` 的真实记录
字段清单合成的对拍样本（含未知字段、显式 `null`、缺省可选字段、
浮点 cost），用于无损往返断言；真实 312+ 份记录对拍见
`tests/parity.rs`（环境变量门控，默认跳过并明确报告）。
