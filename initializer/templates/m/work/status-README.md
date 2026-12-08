# status（角色心跳）

> 每角色一文件 `leader.md` / `supervisor.md` / `verifier.md`。
> git/文件系统**事实推导为准绳**、自报为辅；有 `supervisor` 时激活，0 位 `supervisor`（独奏阵容）时保持空。
> 推荐首行以状态符号开头（`🟡忙：...` / `⏳等待：...` / `🟢闲：...`，亦兼容 `# <role> status` + `- **state**: ...`）。
> 挂后台长任务、等待子 agent 或长实验观测时，可补两行结构化等待声明供 `watchdog` 识别：
> `waiting_for: <等待事项>`
> `waiting_until: <YYYY-MM-DD HH:MM 或 +90m>`（亦可写 `ETA: <时刻>`）
