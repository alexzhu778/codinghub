# scripts/ —— hc 时代协作脚本

> v2 历史归档见工具箱工作台 `ref/scripts-v2/`。

## 架构（hc 统一通道 + 硬类型防私货协议）

```
M 模式代理：send.mjs <职位> --type <枚举> [锚点参数] [--wait] [--clear-draft] [--force]
宿主机人工：send.mjs <职位> "<消息>" [--wait] [--clear-draft] [--force]
  → protocol.mjs 校验角色权限、$HC_TERMINAL_ID 防伪造及目标文件磁盘存在非空，合成固定短指针
  → engines.json inputGuard（customShell 防残余草稿/弹窗误拼接；--clear-draft 发送 ctrl+u）
  → hc send（失败非 0 退出；customShell 返回 status=shell(已粘贴提交)）
```

## 清单

| 脚本 | 职责 |
|---|---|
| `protocol.mjs` | M 模式硬类型传话表（`stage_*`/`ask`/`reply`/`query`/`response`/`notify`/`verify_*`/`nudge`/`watchdog_*`）、权限矩阵、落盘与验收结论/计数一致性及防伪造校验（协作约定 + 防模型误操作护栏）；阶段 085 起权限矩阵按 roster v3.5「职位」比对（未传职位时回落名字），`stage_done` 按名字读取执行/提交文件：名字为 supervisor 保持 `execution.md` / `submission.md`，第二位起为 `execution-<名字>.md` / `submission-<名字>.md` |
| `identity.mjs` | 统一调用方身份解析（`resolveCallerRole`，迁移自 `send.mjs`）与 subcli 进程树识别拦截（`detectSubcliContext` / `assertNotInSubcli`，按 `CODINGHUB_SUBCLI_JOB` 与私有 tmux 双路拦截）；阶段 085 起默认 socket 为 `codinghub`，生产路径以 `tmux -L codinghub list-panes -s -t subcli -F '#{pane_pid}'` 返回的 `subcli` session pane_pid 与祖先 pid 求交判定，绝不回退到同 socket 其他 session 的 cmdline 扫描；假 `/proc` 测试路径保留旧兼容 |
| `auth-cli.mjs` | SSH 独立鉴权管理工具（`codinghub-auth`：`token` / `close-token` / `status` / `passwd`）；CodingHub 白名单与 Ovis 白名单各自独立维护，本工具不提供跨白名单同步能力，登录期也不再写入 Ovis 设备文件 |
| `codex-pane-launch.sh` | Codex 窗格私有 `app-server` 启动器：在任务 pane 内拉起仅供本 pane 使用的 `app-server --listen unix://...`，末尾以 `exec codex --remote unix://...` 直接替换为 `codex`，使 PTY 前台进程组 leader 为 `codex`（修复 Ovis chat 显示）；独立进程组伴随守护经匿名管道 EOF（叠加进程存活性兜底）在 1 s 内终止私有 `app-server` 进程组、清理 socket 目录并执行 I-159 11-ESC PTY 复位 |
| `send.mjs` | 插话桥（调用 `identity.mjs` 认人并入口拦截 subcli、按职位解析 `fromPosition` / `toPosition` 后交 `protocol.mjs` 校验、强协议封装、入局 `mail.mjs` 返回信件 ID） |
| `mail.mjs` / `mail-admin.mjs` | 邮局存储与信件账务；日志按角色分卷 `work/mail/<role>/log/<起>-<止>.log`（默认 500 条/卷、7 列递增序号、`log/INDEX.md` 卷索引、`log/.mail-log.lock` 统一文件锁），`appendHoldLogOnce` 只读轻量 `log/.letter-state.json` 做跨卷/重启去重、零全量日志读取；项目级 `work/mail/fallback.log` 单文件独立加锁（5 列、0600）；`read`/`ls`/`show`/`retry` 与 `mail-admin list/recall/retry/requeue` 沿用同一邮局存储；日志读取 API `readMailLogLines`/`readMailLogEntries`/`listMailLogVolumes` 跨卷按序拼接 |
| `mail-log-migrate.mjs` | 幂等迁移旧单文件 `work/mail/<role>/mail.log` 到分卷日志：按信件 ID 与原因归并连续同因 `hold` 段（≥2 行才合并，段首第 8 列记 `merged count=…`），行数与逐信计数守恒；原文件备份到 `ledger/archive/`，目标校验通过后才删除旧文件（支持 `--role` / `--dry-run`） |
| `courier.mjs` | 常驻邮局投递员与适配器（D3 PTY 暂存/通知投递、`claude-socket` 直投、读写分离超时：`SERVER_MAIL_HC_TIMEOUT_MS = 2_000` 仅封顶 `get`/`read`/`label` 等读探针，`SERVER_MAIL_HC_WRITE_TIMEOUT_MS = 15_000` 专用于写终端 `hc keys`，避免 I-166 假超时卡信）；`claude-socket` 优先按前台主进程 pid 定位 `$XDG_RUNTIME_DIR/cc-socks/<pid>.sock`（缺省 `/run/user/<uid>`，仅认真实 Unix socket，再回落 `/proc/<pid>/environ`）；工作中席位命中 `submit.queuedEvidence` 时按已通知结算并记 `notified\tqueued`，不误判 `send_uncertain`；阶段 087 起重生正常态（`rotating`）收到 `from=rotate` 信时先置 `pending_restore` + `deferredBy=rotate` 并记 `restore_deferred`，重生期跳过贴回 |
| `subcli.mjs` & `subcli/` | 无头子 CLI 任务编排与执行体系（`spawn`/`run`/`resume`/`status`/`cancel`/`merge`/`discard`/`gc`/`attach`/`reap`/`_pane`；下设 `subcli/{adapters,worktree,runner,taskfile,card,jobs}.mjs` 与 `subcli/roles/{read,write}.md`）；阶段 085 新增写任务 `max_write` 硬上限（缺省 3，未收口写任务满额再派 write 退出码 5）、Rust 写任务独占、`done` 任务审 diff 打回计数 `reviewResumes`（最多 2 次，打回清零 `attempts`，`needs_context` 不计数）、统一 `codinghub` / `subcli` tmux 坐标与 pane 级定位，以及任务 pane 外壳环境隔离；阶段 087 新增 `kickoff` 开工记录登记与 `adopt` 受控转交（详见阶段 087 小节） |
| `engines.json` / `engines.mjs` | 双分类注册表、`isPidAlive`（排 `Z`/`X` 僵尸态）、`readPidRssMb` 与 `subcli` 能力/参数构建（`buildSubcliArgv`/`buildSubcliEnv`/`disableNativeSubagentFlags`）；`halfDeadRules` 半死屏规则（codex 断连 / agy 额度耗尽等）与 `submit.queuedEvidence` 排队送达证据 |
| `revive.mjs` | 独立复活与安全减负工具（`<职位\|all> [--recycle [--force]]`，含 `.revive-<role>.lock` 原子互斥锁、经 `roster.mjs` 统一回写、进程拉起校验与 `⏸`/`.hold` 暂停跳过） |
| `hc.mjs` | herdr-core 公共封装（净环境、只读 CLI 代理 `node scripts/hc.mjs <ls\|get\|read>`、`/proc` 祖先链匹配与 socket RPC 兜底） |
| `roster.mjs` | 地址簿解析与 v3.5 治理（`mode`/`full_access`/`## 成员` 名字列与表头映射、`## subcli` 配置解析与校验，含 `max_write` / `gc_days` 缺省 3、升级回写与非法值回落、`updateRosterMember` 原子回写联动父级终端、`node scripts/roster.mjs upgrade --project-root <dir> [--dry-run]` 备份升级 v3.5） |
| `read.mjs` / `who.mjs` | ledger 只读查询与 roster 视图 |
| `watchdog{,-start,-stop}.mjs` | 三级巡检 + `hcCoreDown` 短路 + 复活后 `watchdog_revived` 唤醒 + 空闲盘面对账 + `hc × 心跳 mtime × 阶段产物` 交叉校验 + `waiting_until` 等待窗（`⏳` 无显式截止时默认 60 分钟，`waitDefaultMin` 可覆盖）+ 半死屏识别与去重告警 + 读取外部健康探测日志的卡死/重启/恢复事件 + RSS 告警 + tick 末尾 `reapSubcliJobs` 孤儿 subcli 回收；阶段 085 起按 roster 职位识别 leader/supervisor/verifier，按成员名字核对各自的 `execution*.md` / `submission*.md` 并路由告警，且每项目每 24h 至多一次自动清理 `subcli` 旧任务（`gc_days` 缺省 3，保护未合并写任务与在跑任务，异常只记账本事件不阻断 tick） |
| `rotate.mjs` | 跨引擎会话新生：统一导出 `SHELL_PTY_RESET_SEQ`（与 Rust 侧逐字一致），在停旧回壳、回滚与全保留 shell 路径（含 `codex-pane-launch.sh` 退出路径）统一 PTY 复位，关闭鼠标上报/焦点/括号粘贴/Kitty 键盘协议/备屏等脏模式；阶段 085 起 `--force` / `--cancel` 按 roster 职位比对介入权限，支持 leader 介入第二位 supervisor 等非默认名字成员；阶段 087 导出纯函数 `buildRotateWriteInstruction` 与 `buildRelaunchCommand` 统一写作指令与启动命令拼装，重生期草稿经邮局暂存并在唯一出口 `restoreStashedDraftIfAny` 无回车还回 |
| `input/` | 引擎无关的读屏 / 定位 / 复制 / 删除 / 粘贴 / 提交底座；SGR 鼠标上报噪声过滤（完整 ESC 与 ESC 丢失残留两形态、数字范围护栏），避免噪声误判输入框或草稿；阶段 087 定位结果新增 `noise` 字段并区分 `sgr_noise` / `paste_sgr_noise` / `restore_sgr_noise`，滚轮编码不随信提交 |
| `health-probe.mjs` | 工具箱专用外部健康探测（由 systemd 用户定时器 `codinghub-health.timer` 周期拉起）：GET `:7320/_portal/health` 5s 超时，连续 5 次失败判定卡死并按 `autoRestart` 重启 `codinghub.service`，1 MiB 轮转日志；与 `codinghub.service` 解耦，不进 M 项目 scripts/ 同步；`install.sh` 独立写入 health 单元并在非测试模式 `enable --now` 定时器 |
| `stop-agent.mjs` | 人工安全停止单个终端内的前台 agent：`SIGTERM` → 3s → `SIGKILL` 仅结束前台 agent 进程并执行 PTY 复位，绝不删除终端或向 shell 主进程发停信号；终端 live 且 shell pid 有效时幂等复位，入口受 `assertNotInSubcli` 拦截（支持 `--grace-ms` / `--json`） |

## subcli 并行写与 tmux 定位（阶段 085）

- **写任务并发上限**：`ledger/roster.md` 的 `## subcli` 新增 `max_write`（缺省 3），按未收口（未 `merge` / 未 `discard` 且 worktree 存在）写任务计数；满额再派 `write` 以退出码 5 硬拦，需先释放名额。`max_running` 继续限制在跑任务总数。
- **Rust 写任务独占**：按任务单 `files` 命中 `.rs` / `Cargo.toml` / `Cargo.lock` / `build.rs`、`verify` 含 `cargo` 或 `test:panel`、头字段 `rust: true` 三路判定；存在未收口 Rust 写任务时拒绝再派 Rust 任务（退出码 5）。纯前端目录不判 Rust；`merge` 若发现任务未标记 Rust 却实际改了 Rust 文件，会打印警告并回写 `result.md` 的「Rust 误判警告」。
- **审 diff 打回计数**：`done` 任务 `resume` 计入 `reviewResumes`，同一任务最多打回 2 次；打回时清零 `attempts` 重新给满自动尝试次数，仍不过应 `discard` 后拆小重派；`needs_context` 续接不计数。
- **看门狗每日自动清理**：`watchdog.mjs` 每项目每 24h 至多一次调用 `gcProject`，按 `gc_days`（缺省 3）清理已收口旧任务，保护未合并写任务与在跑任务；节流锚点 `subcliGcAt` 持久化到账本，异常只记事件并推进锚点，不阻断 tick。
- **tmux 统一命名**：socket `codinghub` → session subcli → window `<项目名>/<父级名字>`（仅 `[A-Za-z0-9_-]`，不含 `.`）→ 每任务独立 pane，并以 `@codinghub_job=<任务号>` 标记；新任务按 meta 中的 `tmuxPaneId` 精确查找/停止 pane，旧任务按 meta 记录的 socket/session/window 兼容回退。置忙、wait lock、取消与 reap 均不做 tmux server/session 级销毁。
- **环境隔离**：任务 pane 外壳的 `HOME` 固定为宿主真实家目录（不继承父席位隔离 `HOME`），只转发白名单变量、`CODINGHUB_SUBCLI_*`、引擎 `envPassthrough` 并集与 runner 必要变量，并剥离 `HC_*` / `HERDR_*` / `CLAUDE*` / `ANTIGRAVITY_*` / `GEMINI_*` / `TMUX*`。
- **按职位权限与多 supervisor**：`protocol.mjs` / `send.mjs` 按 roster v3.5 职位校验发送/接收权限；第一位 supervisor（名字 `supervisor`）写 `execution.md` / `submission.md`，第二位起写 `execution-<名字>.md` / `submission-<名字>.md`，状态文件与交接目录同步使用 `work/status/<名字>.md` / `work/handoffs/<名字>/`；看门狗与 `server.mjs` 按文件集合分别对账和消警。

## subcli 双终端后端（阶段 134）

- **后端选择优先级**：`spawn` / `run` 时按以下顺序解析本次任务的终端后端（`scripts/subcli/backends/index.mjs::resolveSubcliBackend`）：roster `## subcli` 的 `backend: herdr|tmux`（大小写不敏感，非法值忽略；仅显式写了才生效）＞ 环境变量 `CODINGHUB_SUBCLI_BACKEND`（`herdr`|`tmux`）＞ 显式设置了的 `CODINGHUB_SUBCLI_TMUX_SOCKET`（回落 `tmux`）＞ 缺省 `herdr`。`meta.json` 写入 `backend` 与 `backendReason`（`roster`|`env`|`tmux-socket`|`default`）；herdr 任务额外写入 `herdrAddress` / `herdrName` / `herdrParent` / `herdrLabels`（`kind=subcli`、`job=<完整任务号>`、`project=<项目目录名>`），tmux 任务保持原有 `tmuxSocket` / `tmuxSession` / `tmuxWindow` / `tmuxPaneId` / `tmuxTarget` 字段不变。
- **按任务自身后端判活**：`status`（含 `--json` 带出 `backend` / `backendReason`）/ `cancel` / `reap` / `attach` / `resume` 一律按 `meta.backend` 走对应后端（老任务无 `backend` 字段自动按 `tmux` 兼容）；切换 roster 的 `backend:` 配置不影响已在跑任务。`attach` 对 herdr 任务输出只读指引（`hc read <address>` 或面板 7320 只读查看），tmux 任务维持 `tmux -L ... attach -r ...`。
- **herdr 终端名**：`herdrTerminalNameForJob(jobId)` 在 32 字符内原样返回任务号（不加前缀），超长时取前 23 字符 + `-` + sha1 前 8 位（总长严格 32，防截断撞名）；spawn 时带 `--parent`（父终端有效时）、`--cwd`、`--bg`、`--no<|reserved_token_163836|>`，环境隔离与 tmux 版一致（同套收窄逻辑传给 runner 命令）。

## subcli tmux 查询命令

统一 socket 与 session 下按 pane 查看全部 subcli 任务：

```bash
tmux -L codinghub list-panes -s -t subcli -F '#{window_name} #{pane_id} #{@codinghub_job}'
```

输出每行为 `window_name pane_id codinghub_job`，据此可用 pane id 精确查看或操作单个任务（例如 `tmux -L codinghub select-pane -t <pane_id>`）；不要按 window 名或整 session 批量操作。

- **面板查看入口**：除 CLI 外，也可在面板实例页「子代理池（subclis）」分区按 `<项目>/<父级>` 分组查看全部在跑子代理，数据来自只读接口 `GET /api/v1/instances/subclis`（无 server / 无 session 时返回空列表，不终止任何任务）。

## 阶段 087 更新（会话新生统一 / 审读闸门与转交 / 滚轮编码 / 锁定遮罩透视）

1. **会话新生草稿与启动统一（`I-156` / `I-157`）**：抓草稿统一交由邮局暂存（`cmdForce` 不再写 `.stashed-draft.txt` 或直发 `ctrl+u`，保留 `waitForceInputBoxReady` 等输入框稳定）；重生正常态（`rotating`）送达 `from=rotate` 信时投递员暂缓贴回（`pending_restore` + `deferredBy=rotate`，记 `restore_deferred`），`recoverInFlight` / `sweepStashes` 重生期跳过，待 `--complete` / `--cancel` / 回滚经唯一出口 `restoreStashedDraftIfAny` 无回车还回一次。写作指令统一由 `rotate.mjs` 导出纯函数 `buildRotateWriteInstruction(role, { mode, limitMinutes })` 生成，`server.mjs::sendAutoRotateShout` 显式钉住老会话 `term` 与 `engine`；启动命令拼装抽成导出纯函数 `buildRelaunchCommand(...)`（零 I/O）；隔离实例拉新失败回滚前用旧会话 id 写回 `run-session.sh`，写回失败不回滚并锁转 `blocked`。I-157：重生期 `from=rotate && system` 信经全部闸门跳过暂停与看门狗异常闸门；`execSurgery` 投接棒首句后轮询送达（上限 `ROTATE_FIRST_SENTENCE_WAIT_MS` 缺省 180s，遇 `dead` 立即终止）才进入 `captureNewNativeId`，失败返回 `first_sentence_undelivered:*` 或 `capture_timeout_after_first_sentence` 并提示 `--adopt`。
2. **`subcli.mjs kickoff` 与 `adopt`（`D-038`）**：`node scripts/subcli.mjs kickoff --stage <NNN> --to <名字> [--id C###] [--project-root <dir>]` 仅 leader 或宿主机 human 可执行；校验 `work/stages/<NNN>-*` 为最大编号活跃阶段且 `--to` 为 `supervisor` 职位，0600 原子写 `work/runtime/subcli-kickoff.json`；退出码 0 成功 / 2 越权或参数错 / 3 环境不符。M 模式 `supervisor` 派 `write` 任务未获当前阶段开工记录时以退出码 6 拒绝（`read` / `resume` / `merge` / `discard` / S 模式 / leader / 宿主机 human / 无阶段目录不拦）；`node scripts/subcli.mjs adopt <任务号> --to <名字> [--project-root <dir>]` 仅 leader 或宿主机 human 可执行，`--to` 须为 `supervisor` 或 `leader` 成员（非 human）；锁内按原父级补齐老任务 `tmuxWindow`、改 `parentName` / `parentTerm` / `parentNativeId` 并追加 `adoptions` 留痕；退出码 0 成功 / 2 越权或用法错 / 3 任务或成员不存在，任务已终态或原父级 `wait.lock` 存活时退出码 4。
3. **滚轮编码不随信提交（`I-184`）**：`scripts/input/lib.mjs` 定位结果新增 `noise` 布尔字段；`verifyKnownPayload` 见 `noise===true` 返回 `sgr_noise`；`actionClear` 同步校验 `noise!==true`；`actionPaste` 遇 `sgr_noise` 清空重贴一次，仍噪返回 `paste_sgr_noise`；`actionSubmit` 按回车前见 `sgr_noise` 零按键返回 `not_ready`（`why: 'sgr_noise'`）；`rotate.mjs::restoreStashedDraftIfAny` 贴回人类草稿后读屏见噪声仅经 `onLog` 记 `restore_sgr_noise`、不自动清空。
4. **锁定遮罩透视与提示框缩小**：`initializer/web/portal.html` 的 `.ch-pty-lock-overlay` 背景改 `transparent` 并移除 `backdrop-filter`（全窗格拦截点击与键盘行为不变），`.ch-pty-card` 及子元素按 0.82 等比缩小。

## 阶段 088 更新（轨道 2：配置文件奠基 / subcli 只开副本 / I-194 逐行校验 / 窄窗软换行）

1. **一 agent 一份 TOML（`config/agents/`）**：`_sample.toml` 是全键注释的变量字典（每个键写明含义 · 可填值 · 谁在用，不另设 README）；9 份 `<id>.toml` 含 `[identity]`（id = 文件名、显示名、面板类型名、herdr 报名、registry_order）、`[engine]`（1:1 生成 `scripts/engines.json`）、`[runtime.*]`（9 节运行设置能力表：support / scope / levels / write_file / write_key / format / precedence / evidence，可按鉴权类型 `auth.<official|api_key>` 覆盖）、`[models]`（实时来源 live_source / live_command / live_parser + 兜底表 `fallback.<id>` 与 agy 官方展示名 `labels`）。工具：`scripts/config/toml.mjs`（零依赖 TOML 子集解析器，fail-closed 报行列）、`node scripts/config/gen-engines.mjs [--check]`（由 `[engine]` 重生成 `engines.json`；`--check` 深度比对 + 顺序一致）、`node scripts/config/validate-agents.mjs`（键集合 ⊆ 样板、枚举、必填关系、唯一性、样板逐键注释；列出全部问题后退 1）。安装到 `$DEPLOY_ROOT/config/agents/`（**不进目标项目**，目标项目根禁止 `config/`），随发布包交付。
2. **`subcli.mjs worktree` 只开副本**：`node scripts/subcli.mjs worktree --title <标题> [--repo <相对路径>] [--allow-dirty-base] [--json]`——只建任务目录与 worktree（`meta.json`：`cli: native` / `status: worktree`，无 runner / tmux 窗口、不改父席位状态文件），供引擎自带子代理的席位（`canSpawn=false`，如 pi）在副本内施工。纪律与写任务一致：开工审读闸门未登记退 6、计入 `max_write` 退 5、`canSpawn=true` 席位退 2（请用 `spawn`）、宿主机 human 放行。回收：`merge` 若副本有未提交改动先自动提交（保留 `Subcli-Job:` 尾注）再 squash 合入；`resume` / `cancel` 退 4（副本无会话，请用 merge / discard）；`attach` 打印副本绝对路径；`status` 文本显示「副本」（`--json` 原样 `worktree`），tmux 列 `—`；副本永不被判「运行中」（不按父席位窗口名回退探测）。
3. **I-194 逐行校验**：`roster.mjs` `validateSubcliRows` 增返 `rows[{index,row,ok,errors}]`；`subcli.mjs` 派任务只校验选中的那一行，表内其它不合法行仅在 stderr 打 `[subcli] 警告：subcli[i] <名>（父级 X）不合法，已跳过：…`，不再全局退 3。项目配置面板 `/api/save`：仅「换引擎致父级 `canSpawn=false`」的行自动置 `⏸` + 备注「已停用：<原因>」+ 响应 `subcliWarnings`，其它输入错误仍整表 400；面板可添加 / 移除第二位 supervisor（固定名 `supervisor2`、职位 `supervisor`，payload 带 `name` + `position`），保存后 `ensureMemberRuntimeDirs` 建 `work/handoffs/<名字>/archive/` 与 `work/status/<名字>.md`（幂等不覆盖）。
4. **窄窗软换行（邮局通知，I-196）**：窗格比通知窄时输入框会把一行折成多行。`scripts/input/lib.mjs` 贴后核对容忍**单行** payload 的软换行（在每个行边界精确尝试「吐掉原文一个空格 / 不吐」，拼接结果与原文全等才通过；多行 payload 仍严格）；横向截断判「核对不可信」（不判成功、不当草稿）；框内若是投递员自己贴的邮局通知（`[邮局] ` 开头且含「封新信」/「〔通知」）直接清框重贴，不进 `.stash`、不贴回。通知文本缩为 `[邮局] 你有 N 封新信：node '<mail.mjs>' read 读取 〔通知 <id>〕`（≤120 列，CJK 记 2 列），不再带 `--project-root`；`mail.mjs` 项目根查找改为「显式 `--project-root` → cwd 上溯 → 脚本自身目录」（S 模式部署版脚本也能定位）。已知边界：agy 占位符在约 ≤62 列被截断成 `...` 后不被识别为占位符（会被当草稿暂存 → manual_clear），80 列正常。
5. **流程（D-042）**：全阶段全量至多 3 次——交付前（最后一波）1 次必跑，过程中 1～2 次由 supervisor 在开工前审读写明放在哪；双轨合计；leader 终验复跑不计入；其余合入只跑本项测试 + 合同点名的相关测试。模板（`initializer/templates/`）与 `repo/.agents/skills/codinghub-discipline` 真身同步。
6. **小修**：`auth-cli.mjs` 候选路径解析（安装态 → 工作台 `repo/`）；`rotate.mjs` `resolveInstanceScript` 同扫主进程 `argv`；`auth.mjs` 原子写失败删 `.tmp-*`；`test-stage021` 退出钩子清运行目录。
7. **面板运行设置与模型目录（轨道 1 · S1–S9）**：`agent-panel` 新增 `agent_config.rs` 从 `config/agents/*.toml` 动态读取 `[runtime.*]` 能力矩阵、`setting_notes`、`[models.fallback]` 兜底表及 `[models]` 实时模型源（含 `opencode models`、卡目录优先 `models_cache.json`）；`omp` 退出新建 / 全局配置 / 写通道并修复 `I-195`；五引擎写入与后端校验严格对齐 D3 实测（`claude` `modelSettings` + `CLAUDE_CODE_SUBAGENT_MODEL_FORCE`、`codex` 互斥清理与列表/档位 400 拒收、`agy` 展示名映射与 `K/M/%`、`pi` `pi-subagents` 只读探测 + `modelKeepRecentOverrides` + 全局默认模型并入、`opencode` `agent.<id>.model` 与 `compaction.buffer`）；前端 `RuntimeSettingsModal.tsx` 与 `PiGlobalRuntimeCard.tsx` 完全由 `capabilities` 与 `settingNotes` 驱动；`I-175`（`opencode models` 实时化与兜底表）已同步解决，其余 `S10` 顺延。

## 退出码（send）

0=投递+回执 ｜ 2=用法/协议/权限越界 ｜ 3=roster 无此职位/未锁终端 ｜ 4=通道或文件前置/草稿守卫失败
