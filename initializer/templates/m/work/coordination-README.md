# coordination（请示/答复与问询/知会）

> mailbox 语义：每条协调按 `C###-<type>.md` 落盘，收件人独占、不可变、坏条目隔离。
> - `C###-request.md` ↔ `C###-reply.md`：`supervisor`/`verifier` 遇阻塞/缺口向 `leader` 请示及裁决答复（`--type ask` / `reply`）。
> - `C###-query.md` ↔ `C###-response.md`：`leader` 主动向 `supervisor`/`verifier` 发起核查/调研问询及答复（`--type query` / `response`）。
> - `C###-notify.md`：`supervisor`/`verifier` 向 `leader` 发送里程碑/阶段进展通报，单向免等答复（`--type notify`）。
> 有 `supervisor` 时激活；0 位 `supervisor`（独奏阵容）时保持空。
