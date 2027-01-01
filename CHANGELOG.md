# Changelog

All notable changes to `CodingHub` (formerly `multi_cli`) are documented in this file.

## [6.0.0] - 2026-12-31

### 新增

- **网页后台换成自带的 `codinghub-webd`**：聊天、终端、登录和账号面板都由它提供，运行时不再需要 Node.js。Ovis 变成可选，只有要用 Ovis 手机 App 才需要，安装时可以用 `--no-ovis` 跳过。
- **核心服务独立运行**：信件、锁、计划任务和席位状态由 `codinghub-core` 负责，重启网页后台不会断开终端里的会话。
- **席位掉线自动恢复**：意外退出的席位会接着原来的会话拉起来；开机后也会自动恢复。
- **席位卡死提醒**：席位一直显示工作中，但画面 30 分钟没有变化、子任务也没有动静时，给 `leader` 发一封提醒，不会动它。
- **需要你拿主意时亮黄标**：侧栏和顶栏会标出等你决定的席位，处理完自动熄灭。
- **支持 pi 和 Command Code**。
- **按量付费的 API 直接显示剩余金额**。
- **编译缓存位置可以自己定**：环境变量 `CH_BUILD_CACHE_ROOT`，或 `~/.config/codinghub/ch-build.conf`。

### 改进

- **网页首次打开更省流量**：主程序下载量从 3.6 MB 降到约 0.9 MB。
- **换会话更稳**：在新终端里接班，保留没发出去的草稿；遇到折叠的大段粘贴或图片会停手，不会清掉。
- **席位忙闲以真实状态为准**，不再只看终端画面。
- **助手忙的时候也能发话**：聊天页里先排队，空下来再送。
- **设置页重新整理**：去掉没有作用的选项；Codex 终端里拖选复制默认可用。

### 修复

- 修复在终端里打字偶尔被吞掉。
- 修复聊天里的话显示已发送、实际没有送到。
- 修复闲着的席位误显示工作中。
- 修复换绑终端后认错会话。
- 修复查询额度出错时，把服务商返回的原文显示出来。

## [5.1.0] - 2026-12-15

### Added & Fixed

- **新增可试用的纯 Rust 浏览器后端（`codinghub-ovisd`，默认仍走 Ovis）**：升级到 5.1.0 后，**默认后端依然是原版 Ovis**，新程序 `codinghub-ovisd` 不会自己启动，手机 App 也固定走 Ovis、完全不受影响。只有你在某一台电脑的浏览器里主动进入「设置 → 实验功能 → 浏览器后端」切到「新后端（试用）」，才会仅对当前浏览器按需拉起 `codinghub-ovisd`；遇到异常可随时在页面内一键切回 Ovis（包含 HTTP 503 全页切回与 `/ws` 连续断连 10 秒非遮挡切回提示条）。
- **试用期能力门控与前端收敛**：切到新后端时，页面会自动隐藏试用期未接入的入口（如 Ovis 自带历史会话弹窗、`/btw` 侧问框、OMO 子代理角标等），并补齐本地机器列表、Worktree 安全删除（未提交改动拦截/强制删除/主仓保护）以及 13 引擎工作区拉起支持。
- **内置面板代理（`panel-proxy`）自愈修复**：修复托管子进程在启动宽限期内与 socket 探活之间的竞态，避免 `agent-panel` 意外掉线后无法自动拉起。

## [5.0.3] - 2026-12-14

### Fixed

- **Copy-Environment `agy` Conversation Takeover**: `agy-proxy` now falls back to bounded same-user `/proc` descendant lookup when a live pane's foreground process is a wrapper shell (such as `bash -c "bash .../run-session.sh; exec /bin/bash"`) and `agent_panel.agent=antigravity`, adopting a uniquely matched descendant `agy` PID so isolated copy-environment `agy` sessions reliably use the JSONL conversation proxy instead of falling back to upstream Ovis.

## [5.0.2] - 2026-12-14

### Security

- **Native Mobile App Passthrough Guard & Path Validation**: Preserved the `:7320` native Ovis mobile App channel while requiring active verification that upstream Ovis rejects unauthenticated proxied requests (refusing passthrough if Ovis is open or unconfirmed, with short-TTL caching invalidated on upstream errors). New `install.sh` setups now generate and enable `OVIS_TOKEN` for `ovis.service` without modifying existing installations. Path normalization now rejects `//`, encoded sensitive prefixes, and case variants with HTTP 400.
- **Session Revocation on Password Change / Reset & Rate Limiting**: Changing the portal password now rotates `sessionSecret` (invalidating prior step tokens) and revokes all other whitelisted devices while keeping the current device logged in; SSH password resets revoke all devices. Added sliding-window rate limiting (`429`) to `/change-password` and `/verify-token`.
- **Credential Stripping Across Proxies**: `panel-proxy` now unconditionally strips client `Cookie` and `Authorization` headers before injecting its own upstream token; `portal.mjs` now strips `ch_pw_ok` / `chw_pw_ok` across all modes.
- **WebSocket Gate & Read-Only (`watch`) Enforcement**: Locked and read-only panes now only permit genuine terminal auto-reply sequences (`REPLY_RE`) when `automatic: true` is set, and malformed client WebSocket frames now fail-close (`1002`) instead of failing open. Read-only `watch` devices are now blocked from all write HTTP requests (`403`) and write/control WebSocket messages (`read_only`).

## [5.0.1] - 2026-12-14

### Fixed

- **Unix Socket Isolation & Anti-Hijack Guard**: Product runtime paths (`server.mjs`, `panel-proxy.mjs`, `core/l3/rpc-server.mjs`, and `agent-panel`) now hard-refuse touching host `/run/user/<uid>/codinghub-*` or host `~/.local/share/codinghub`, `~/.config/codinghub`, and `~/.agent-panel` when running in isolated/test contexts (`CODINGHUB_TEST=1` or overridden `HOME` differing from the system account home).
- **Live Socket Protection & Self-Healing**: Both `panel-proxy` and `agent-panel` now probe existing Unix sockets before unlinking (refusing to hijack live listeners and retrying every 10s with deduplicated logs), verify `(dev, ino)` ownership before cleanup on exit, and automatically restart a managed `agent-panel` child when its socket disappears or becomes unreachable.
- **Usage Bar Error Feedback**: When usage quota fetching fails with no cached data, the sidebar usage bar now displays an explicit load-error notice with a **Retry** button instead of blank rows.

## [5.0.0] - 2026-12-14

### Highlights

- **Unified Web Workbench**: Replaced the legacy three-tab portal with one cohesive browser UI on `:7320` (forked from Ovis). Workspaces (Chat & Project modes), live chat & terminals, team configuration, scheduled tasks, worktree cleanup, history sessions (with previews and a recoverable Recycle Bin), and all settings now live in one desktop- and mobile-friendly interface.
- **Third-Party API Pool & Dedicated API Environments**: Manage built-in and custom API providers in one encrypted pool with localized English/Chinese names, one-click model refresh, and per-agent model/thinking mapping. Claude and Codex can mount a dedicated API environment per session without touching your official OAuth accounts.
- **Clearer Agent Accounts & Usage Tracking**: Official OAuth accounts, isolated copies, and API environments are cleanly separated; `pi`, `omp`, `opencode`, and `copilot` now launch directly in your native host environment. Pin up to 3 usage bars to the sidebar, manage GitHub accounts in Settings, and install the isolated Claude local quota status bar via `codinghub claude-statusline install`.
- **Simpler Installation & Broader Linux Compatibility**: Prebuilt `agent-panel` binaries now target `glibc 2.31+` on Linux x86_64 (clean-room verified on Debian 12 and Ubuntu 22.04; upgrade from `v4.9.2` verified on Ubuntu 24.04). The installer works without `systemd --user` and can automatically install fixed versions of `herdr-core` (`hc 0.1.21`) and `ovis-server` (`v0.5.16`) — or pass `--no-deps` to fail fast with copy-pasteable commands.
- **Everyday Reliability & `subcli` Upgrades**: Fixed intermittent web UI freezes under busy terminals and false "menu open" blocks when sending messages. `subcli` now defaults to the `herdr` terminal backend (with `tmux` still optional), active `subcli` panes are read-only in the browser, and `codinghub who` now displays each seat's active model and thinking level.

### Upgrade Notes (from v4.9.2)

- **Workspaces, Passwords & Devices**: Existing registered projects, passwords, and authorized devices are preserved automatically; browsers will prompt for one sign-in after upgrading.
- **Third-Party API Profiles**: Open **Settings → API Pool** and click **Import Existing API Cards** to migrate existing API-key cards, then mount an API environment under **Settings → Agents** if needed.
- **Native Host Mode (`pi` / `omp` / `opencode` / `copilot`)**: If a `v4.9.2` `pi` or `omp` session exists only inside a legacy isolated copy directory, restarting it returns HTTP 409 with the exact path so you can migrate it manually without data loss.
- **`subcli` Backend & Optional Steps**: New `subcli` jobs default to `herdr` (set `backend: tmux` under `## subcli` in `ledger/roster.md` to keep `tmux`). Optionally run `codinghub claude-statusline install` and `codinghub-scaffold --sync --apply` in existing projects.

### Known Limitations

- **Supported Platforms**: Currently built and supported for **Linux x86_64** only; macOS, Windows, and ARM64 Linux are not yet supported.
- **Engine Verification Coverage**: End-to-end collaboration, account isolation, and quota tracking are primarily verified on `claude`, `codex`, `agy`, `pi`, `omp`, `opencode`, and `kimi`; other listed engines (`grok`, `copilot`, `gemini`, `muse`, etc.) have limited or untested coverage.
- **Codex Subagent Chat View**: In Codex sessions, the Chat view may occasionally appear blank after Codex spawns subagents; switching to the Terminal view shows live output normally.

## [4.9.2] - 2026-12-10

### Added & Fixed

- **🌐 全局 `codinghub` CLI 四层双语化（`--lang` / `codinghub lang`）与 Pi 本机 OAuth 只读识别**：支持单次 `--lang`/`--language` 旗标与离线持久化 `codinghub lang`（四层优先级解析 + 内核 RPC 透传）；Pi 面板支持本机 OAuth 订阅供应商只读识别与全局配置模型合并。
- **🛡️ `:7320` 网关门户与统一内核全链路安全加固**：修复项目配置面板 `renderSubcliSection` 必崩、DOM XSS `escJs` 转义、SVG `xmlns` 与 `opencode` 图标、门户邮局锁屏原因匹配与防误发 `ctrl+u`；收紧上游健康探针鉴权与角色防提权、`watch` 只读角色全局写/面板拦截、`readBody` 1 MiB 413 上限、Cookie-only 同源 CSRF 校验、`allowlist` 软链逃逸拦截、`ws-gate` 分片累计上限与 >1MiB 413/锁态残缺 JSON 423 Fail-Closed、密码非字符串拒绝、`roster.md` 单元格净化；Core UDS 接入 Linux `/proc` 身份强锁与终端不可用 Fail-Closed、服务端 `verifier` 禁调 `subcli` 与 MCP 负缓存修复；`subcli` 提交失败保现场与 `seedWorktree` 软链预算防逃逸。
- **🔒 `agent-panel` Rust + React 全栈安全与稳定性加固**：独立 TCP 默认收紧为 `127.0.0.1` 并在非环回无 `--token` 时拒启动，移除通配 CORS 补同源校验与 SHA-256 常量时间比对；修复 Pi 会话精确删除、`account-api` 备份精确还原与全文件 `0600`、Copilot BYOK 隔离、敏感配置 `0600` 与损坏 JSON 拒覆盖、测活复用密钥同源守卫与 4 MiB 上限、终端锁门禁（`409`/`423` + `?force=true` 管理员强破锁逃生口）、三态 `extraEnvPatch` / `clearApiKey`、零拷贝 Kimi 磁盘直读与存活原生 Codex/Grok 跳过代刷防 RT 吊销、64 KiB 错误上限与 240 字符脱敏；前端同步落地锁态只读拦截与二次强确认破锁、三态环境补丁、运行时设置 4 项修复与零拷贝入口补齐。
- **⚙️ 并发底座原子化、事件循环解耦与引擎档位微创修复**：`herdr-client` 活终端优先与重连重置 `seq`、`sessions.mjs` 过滤非 `live` 与动态净环境、`server.mjs` 异步非阻塞 `seat-env`、按成员维度消警、邮局全入串行链与撤回清横幅、看门狗 240s 超时阶梯；`core/l2` 纯异步领号去 `Atomics.wait`、`schedules.mjs` 串行锁跨 `await` 重读防丢更新；邮局/看门狗/复活锁全面原子写盘与 inode 复核；CLI `--`/`--lang` 参数解析加固、`opencode` `subcli-write` 剥离主仓 `repo`/`ref` 与 `taskfile` 单遍反转义；补齐 `claude`/`codex`/`kimi`/`pi` 引擎轮换思考档位与 `rotate.mjs` 3 处局部路径/隔离修复。

## [4.9.1] - 2026-12-10

### Added & Fixed

- **🛡️ `subcli` 单源能力策略与工作台 `tmp/` 辅助隔离层**：新增单源策略文件 `config/subcli-policy.toml`（五目录只读白名单 `repo/`、`ref/`、`download/`、`tmp/`、`release/`，禁用治理/剪贴板目录，按父级职位 × 任务角色分级联网与越权 fail-closed 拦截）；工作台与打包净度门禁统一纳管 `tmp/` 非敏感临时隔离层。
- **🌐 `pi` `subcli` 可选只读联网扩展与优雅降级**：集成 `pi-web-access` 扩展的 5 只读网络工具白名单与 `PI_WEB_ACCESS_RETRIEVAL_ONLY=1`，仅在 `pi + read + network=true` 且本机已安装扩展时注入，未安装时优雅降级零报错。
- **🌿 `subcli` Worktree 动态端口、`.worktreeinclude`、生命周期钩子与面板巡检卡片**：为每个写任务 / worktree 副本自动分配独立本地端口（`CODINGHUB_WORKTREE_PORT`）；支持 `.worktreeinclude` 仅拷贝被 `.gitignore` 忽略的安全路径（带文件数与字节预算门禁及 `commitWorktree` 自动去污染）与可选 `worktree_setup` / `worktree_teardown` 钩子；`:7320` 项目配置面板新增零同步子进程的「🧰 Subcli 与 Worktree 巡检」双语卡片与一键安全 GC（保护未合并写任务）。
- **📌 离线 `codinghub -v/--version` 与计划任务/邮局离线收件人防孤儿治理（`I-239` / `I-242`）**：新增离线版本号查询 `codinghub -v` / `--version` / `version`（支持 `--json`）；计划任务投递前校验收件人是否在当前 `ledger/roster.md` 席位清单内，已撤席位绝不创建孤儿信箱并自动停用标红（`席位已撤` / `Seat removed`），邮局对已撤席位的全态队列信件一次直落 `dead/no_route` 零滞留。

## [4.9.0] - 2026-12-09

### Added & Fixed

- **🏛️ 统一分层内核与全局全称 `codinghub` CLI**：落地 L1（`herdr-core` 长连接门面）/ L2（项目席位解析、幂等回执、传话、只读台账、运维脚本桥）/ L3（统一 UDS RPC 服务）分层内核，全局 CLI 主名正式扶正为全称 `codinghub`（支持全部协作命令、幂等回执与看门狗真忙闲探针）；新项目不再铺设根 `scripts/` 副本，存量老项目支持 `codinghub-scaffold --sync --prune-scripts --apply` 安全清退。
- **⚡ 事件驱动邮局秒推、L1 零 `hc` 快照与唤醒升级**：`herdr-core` 事件流经 40ms 防抖秒推邮局投递，会话发现与邮局状态优先直读 L1 快照（断连自动回退），`core.health` 暴露 8 字段 `bridgeMetrics`；`agy` 守望指令补齐 `IsDaemon=true` 恢复真闲置，邮局唤醒与未读/死信提示全面统一为全称 `codinghub mail read`。
- **🔌 极简三席 `codinghub mcp` 原生协议服务**：零外部依赖的 stdin/stdout MCP JSON-RPC 2.0 服务，按席位最小权限收敛暴露 `codinghub_mail_read` / `codinghub_send` / `codinghub_subcli` 三工具（`verifier` 两工具、`subcli` 零工具），内置 `codinghub mcp config` 主流客户端配置片段生成。
- **⏪ `codinghub subcli rollback` 合并检查点与无损回滚**：`subcli merge` 合并前自动记录 `baseHead` 检查点，新增 `codinghub subcli rollback <job> [--dry-run] [--message <m>] [--json]`，支持零副作用冲突预检与基于 `git revert --no-commit` 的无损回滚，不破坏后续无关提交并自动释放写配额。
- **⏰ 群晖风格 `codinghub schedule` 计划任务调度器与面板 UI**：零外部依赖 L2 定时引擎支持 `once_at` / `once_delay` / `daily` / `weekly` / `monthly` 五种本地时区触发模式（含小月钳位、防并发重入与关机补跑防风暴），打通 L3 RPC、受鉴权 `/api/schedules*` HTTP API、后台自动巡检 Ticker、全局 `codinghub schedule` CLI 与项目配置面板双语 UI。
- **🧭 单源引擎能力矩阵、`inotify` 预警与 Pi 体验优化**：新建单源引擎能力目录驱动运行时行为，L3 RPC 落地协议版本握手；`install.sh` 新增只读 `fs.inotify.max_user_instances` 检查与调优指引；修复 Pi 共存 API 卡改模型实时落盘与全局配置按卡严格过滤，并清零 `agent-panel` Rust 编译 `dead_code` 警告。

## [4.8.0] - 2026-12-08

### Added & Fixed

- **📬 邮局防撞车系统与 6 家官方硬通道**：所有 Agent 间通信与看门狗通知统一收口到落盘邮局队列，优先走 Claude / Codex / Antigravity / OpenCode / Pi / OMP 的官方硬通道，仅在无硬通道时回退 PTY 读屏；`ws-gate` 代理层提供真锁、统一 10 秒邮件图标预告与完整「暂存 → 清空 → 投递 → 贴回 → 核对」闭环，未发送草稿全程留盘可恢复，原子 `C###` 领号与类型化协作协议杜绝并发重号、跨角色冒用与投递撞车。
- **🌿 `subcli` 隔离 Git 工作树与多 CLI 异步工人池**：主会话专注架构、审 diff 与实证，写任务按文件边界分波派发到异构子 CLI；每个任务独占 `subcli/<job>` 分支、`work/subcli/worktrees/<job>` 工作树与私有 `tmux -L codinghub` 窗格，自动按 `worktree_seed` 播种前端依赖并共享 Rust 编译缓存，支持逐项 `merge` / `resume` / `discard` 及父席额度耗尽或失联时的 `adopt` 转交。
- **🧩 S/M 彻底大一统的单骨架动态席位编排**：统一为 `1 leader + 0–3 supervisor + 0–1 verifier` 的单一席位合同，0 位 supervisor 自动进入独奏阵容；项目配置面板支持任意稀疏子集增删、0 位独奏提示与 3 位上限提示，旧版 S 项目可一键无损升级，历史 `mode: M` 与显式 `mode: S` 保持兼容。
- **🔐 首机首次登录强制改密**：全新安装的首台浏览器以默认密码登录后，必须先按弹窗修改密码（禁止保留 `111111`），改密完成才自动免配对码加入永久白名单；管理员已通过 SSH 预先改密时仍保持一步直通，非首机与存量安装的两步 Token 登录不变。
- **♻️ 在职席位账户环境持久化与整机重启无感自愈**：`ledger/roster.md` 的 `## 席位环境` 持久化在职席位的账户目录与引擎身份，复活、新生、回收、看门狗自愈与面板重启均按原账号精确还原；宿主机 `agy` 单目录双凭据后端在桌面钥匙串锁定态下亦可自动恢复，隔离 `claude` 实例按原目录无缝续跑。
- **🎫 原子领号与平台净度门禁**：协作编号 `C###` 改为 `O_EXCL` 原子领取并带跨角色归属护栏，杜绝并发重号与冒用；打包链新增交付面净度审计（开发入口 / 测试树、个人路径与私有标识、skill 双副本分叉四类 fail-closed 门禁），不过门禁的包绝不交付。
- **📊 `agy` 官方查额去旧缓存**：Antigravity 配额只认当前官方 `agy usage --json` 响应，清理沿用旧套餐档缓存的历史遗留，官方未返回订阅等级时不再误显过期档位。
- **🖥️ 五平台零拷贝与全合规查额**：`antigravity` / `claude` / `codex` / `kimi` / `grok` 账号继续在隔离目录内由原生 CLI 原地持有凭据，配额只走本地 `statusLine`、官方 `agy usage --json`、官方 `/coding/v1/usages` 与厂商官方余额接口；12 平台隔离多开、原壳换号与历史会话恢复保持 Deny-over-Allow 防呆守卫。

## [4.7.0] - 2026-11-29

### Added & Fixed

- **五平台统一声明式零拷贝账号目录体系（`D-017` · 阶段 `060`–`063`）**：
  - `antigravity` / `claude` / `codex` / `kimi` / `grok` 五平台统一零拷贝登录向导与热更新清单 JSON，通用薄 shim 一键切默认；Claude 合规零风控改造与原生 `statusLine` 零网络额度读取；Kimi v2 `[thinking]` / `[secondary_model]` 配置对齐；`revive.mjs` 复活修复。
- **CodingHub 私有 `tmux -L codinghub` 四级树与热更新单看门狗（`D-018` · 阶段 `064`）**：
  - `quota:agy` 多账号独立 pane + `tmux-quota-roster.json` 单看门狗热更新托管 + 删卡四步序防竞态；Agy `/usage` 延迟重绘与过期缓存自动补刷（`I-101`）。
- **Agy 聊天冷切入滚底修复与多重回退确定性（`I-102` / `I-103` · 阶段 `065`–`066`）**：
  - `agy-proxy.mjs` 逐行可见步回退确定性 `history_id`；`portal.html` 非侵入 2.5s 防抢滚自动落底。
- **独立非 Agent「GitHub 鉴权」（`I-048` · 阶段 `065`）**：
  - 独立凭据表与侧栏运维区入口（与 AI Agent / Copilot 物理隔离），支持 PAT 验活与独立 RFC 8628 Device Flow；零 `gh` CLI 强依赖，`0600` `git-credentials` 与 `https://github.com` 精准 helper 绑定及提交署名即时同步。
- **会话新生与跨引擎能力升级（阶段 `042`–`059`）**：
  - 双入口三级联动换 Agent 重生、Kimi CLI 纳管与运行配置、通用 PTY 锁屏连招与草稿抢救、`--complete` 五门禁自动清理老会话、历史会话恢复扩展。
- **Docker 友好首设备免 SSH 白名单鉴权与发版隐私加固（`D-020` · 阶段 `067`）**：
  - 默认管理员账号统一 `admin`（初始密码 `111111`）；全新安装首台设备免配对码直通白名单（认领后永久锁闭，后续新设备须经已授权设备 Web 或宿主机 SSH 生成一次性 Token）；`package-release.mjs` 二进制 `--remap-path-prefix` 本机路径清零 + 排除开发期测试脚本 + 成包后拆包终审门禁。
- **GitHub 开源双语主页、portal 手机端胶囊下拉与动态 systemd PATH（阶段 `068`）**：
  - 新增 `README.md` / `README.zh-CN.md` / `LICENSE` 开源三件套（双语 Hero + shields 徽章 + mermaid 架构图 + 合规专节与四仓致谢）；`portal.html` 手机端左右半区清晰隔离：左半区「CodingHub 面板选择」胶囊下拉（三面板选择/短名同步/Esc 收起），右半区窄屏保留 `⚡ 立即插话` + `🔐 安全`；`install.sh` 动态汇聚用户态工具链路径写入 systemd `Environment=PATH=`（shims/.cargo/nvm 等九元有序去重），`package-release.mjs` 拆包终审 `strings` 显式 `maxBuffer` 防 ENOBUFS。
- **全三面板中英双语一键切换与 Ovis 原生语言实时联动（阶段 `069`）**：
  - 门户左上角 `Language` 一键切换按钮 + 统一语言真源 `localStorage["codinghub:lang"]`；共享双语引擎 `web/i18n.js` 经 `/_portal/i18n.js` 与 `/_init/i18n.js` 静态路由分发；`syncOvisLanguage` 安全合并 `ovis:settings`（保留其余全部设置键）并向 `frameOvis` 派发 `StorageEvent`，Ovis 原生界面零刷新中英切换，`postMessage({ type: 'codinghub:lang' })` 实时同步项目配置面板与 Agent 面板；Agent 面板新建零 npm 依赖 `src/i18n/` 体系（`I18nProvider` + `core`/`modals` 双命名空间词典，en↔zh 100% 键对等、占位符一致），5 页面 + 8 弹窗 + 壳层与侧栏切换钮全量双语。

## [4.6.0] - 2026-11-27

### Added & Fixed

- **OpenCode 平台接入与统一第三方 API 模板（阶段 `022`–`025`）**：
  - 后端新增 `AgentKind::Opencode` 与 `providers/opencode.rs`，各 Agent 直连落盘升级（`pi`/`omp`/`codex`/`claude`/`kimi`/`copilot`/`grok`/`gemini`），`api/profiles.rs` 补齐 `fetch-models` 元数据提取与 `zcode`/`devin` API 注入边界守护。
  - 前端统一 6 大供应商注册表（GLM / Kimi / DeepSeek / OpenCode Go / 火山引擎 / 自定义），`ProfileFormModal` 逐模型能力卡片（扩展思考开关、三态档位、`compat`），并新增统一「默认 Subagent 模型」区。
  - 后端拉模补认 `slug` 与 `supported_reasoning_levels`，提取 `reasoningLevels`/`defaultReasoningLevel`；`codex.rs` 1:1 对标 `cc-switch` 生成 `agent-panel-model-catalog.json`，前端配套 `CodexCatalogEditor`；仪表盘账户配额区改为「官方鉴权登录 / 第三方 API 接入」上下两块分区。
- **每卡独立运行配置与 API 表单↔运行配置单源同步（阶段 `026`–`029`）**：
  - 后端新增 `ProfileRuntimeSettings` 与 `runtime_settings_json` 列，6 个 CLI 纯配置落盘（物理零触碰凭据）；前端新建全平台统一 4 段式独立「运行配置」页签，账号库卡片顶部双层页签条。
  - `api/{profiles,instances,mod}.rs` 落地 API 表单↔运行配置三映射双向同步；`enabled_models` 逐模型解锁（Claude `max`、Codex/Pi/OMP/OpenCode 同步）；修复 Pi/OMP Subagent 投影键分叉并保持自动 Compact 默认开启。
  - Opus 审查缺陷修复（R1–R4 / Y1/Y2/Y4/Y6：空配置永存防密文复活、Claude Compact 开关、全平台同步审计）。
- **Antigravity 合规化独立账号目录与无拷贝切默认（`D-015` · 阶段 `033`）**：
  - 清除 `oauth.rs`/`quota.rs` 全部伪造客户端 OAuth/刷新/配额 UA 代码；每账号固定独立 `HOME` + `shims/agy` 无拷贝切默认 + 独立 `settings.json`（不软链）。
- **Antigravity 隐藏 `tmux` 额度监控守护与模型→思考强度二级联动（阶段 `035`–`039`）**：
  - `agy_quota_daemon.rs` 独立 `tmux -L codinghub-quota` 隐藏常驻 `/usage` 监控；分组名对齐、200 列宽、续行拼接与四条统一 `Refreshes in …` 倒计时归一化；真实套餐级别从 TUI 首页横幅提取（不再硬编码）。
  - `agy models` 输出按基座模型聚合去重并挂精确 `reasoning_levels`（无档位显式为空集），进程内按卡缓存；前端 `RuntimeSettingsModal` 修复 Antigravity 误追加 `max`，Section ①② 实现严格二级联动（未选模型禁用并提示「请先选模型」）。
  - 换号实例托管标记（`I-045`）：`instances.rs` 统一注入 `AGENT_PANEL_INSTANCE_DIR` 并纳入托管比对键，修复实例经多开后从运行实例页消失。
- **五家订阅平台套餐短徽章归一化与仪表盘/账号库排版精简（阶段 `036`–`038`、`040`）**：
  - 后端 `format_plan_tier` 统一剥厂商前缀 + 16 档映射 + 逐词大小写保真（Codex / Claude / ZCode / BigModel / Copilot / Grok 共用），Claude 优先 `rateLimitTier` 保留 `Max 5x`/`20x` 精度，Codex JWT 本地零网络兜底；前端 `normalizePlanTierLabel` 同源，历史快照免刷新即显短徽章，查表阶梯配色。
  - 仪表盘 `/system/overview` CLI 探测 30s TTL 缓存 + `?refresh=1` 穿透；前端解除 `Promise.all` 阻塞、模块级 SWR 快照切回秒开；共用 `profileOrdering.ts` 消除账号库按 `updated_at` 混排。
  - 去重同名 `PlanTierBadge`、收紧 3 列卡片底栏单行齐平；去「续期 Token」按钮、「查配额」→「刷新」、去卡片内重复平台徽章；`Toast` 上下文 `useMemo` 修复点按钮后回顶部。
- **未安装 Agent 护栏、切页秒开与按钮文案统一（阶段 `030`–`032`）**：
  - 未安装 Agent 默认激活态启动/总览双护栏（`I-044` 切页卡顿修复：`detect_clis()` 并行探测）；「启用」按钮与「使用中」状态文案全平台统一。
- **`agy-proxy.mjs` 无锁回落链与进程日志尾扫（阶段 `031`、`035`）**：
  - 兼容 `agy 1.5.18` 无 `presence/*.lock` 的四级解析回落链（`I-042`）；进程独占 `log/cli-*.log` 尾扫零盲区补强（`I-046` watchdog 自愈后唤醒修复）。

## [4.5.1] - 2026-11-26

### Fixed
- **修复 `zcode` 实机进程名 `zcode-cli` 导致的两处真机问题**：
  - `scripts/rotate.mjs`：`freshLaunchCommand()` 改为优先使用 `engines.json` 权威 `resumeCmd`（按 `roster.fullAccess` 剥参生成，如 `zcode --mode yolo`），不再回放被 `process.title` 改写为不可执行别名的 `fgArgv`（`zcode-cli`）；同时 `waitEngineForeground()` 对配置了 `screenRules.idle` 的 `customShell` 引擎等待输入提示符就绪后再发接棒首句，防止 TUI 启动期吞字。
  - `agent-panel/src/models.rs`：`AgentKind::from_str` 补齐 `"zcode-cli"` 别名（新增单测），使 Agent 面板准确识别运行中的 `zcode` 终端、显示「运行中 `tXX`」及会话新生状态灯/防撞禁用。

## [4.5.0] - 2026-11-26

### Added & Fixed
- **跨引擎「会话新生（Rotate）」完整体系（`D-014` · 阶段 `021`）**：
  - **交接目录与全局配置**：确立 `work/handoffs/<role>/{LATEST.md, archive/, .inbox/}` 规范并同步至 `AGENTS.md`、脚手架与三份纪律 / M 角色技能；新增 `scripts/rotate-config.mjs` 管理宿主机全局阈值 `~/.config/codinghub/rotate-settings.json`（原子落盘、严格类型门、上下限钳制，严禁入包）。
  - **核心手术脚本 `scripts/rotate.mjs` 与存储探测**：支持 `--prepare` / `--exec` / `--complete` / `--force` / `--cancel` 原壳换新原生 ID（不换壳、隔离目录 `instance_dir` 原位不改名、不用 `/clear`）；包含 `.pending-handoff.md` 机械质检打回、旧 JSONL 纯人机对话清洗归档、YAML Git 漂移头 + 归档索引拼装、`LATEST.md` 原子替换、detached 后台手术进程防自杀，以及 `roster.md` 第 4 列 / `run-session.sh` / `hc` 标签自动回写；`scripts/engines.mjs` 新增只读五引擎 `measureSessionStorage()`。
  - **分级权限与并发联动**：`scripts/send.mjs` 遇 `rotating` / `rotating_blocked` 0 秒原子入队 `.inbox/` 并在 `--complete` / `watchdog` 恢复正常态后按 FIFO 冲刷（零丢信）；`scripts/revive.mjs` 对 `rotating` 硬拒止、`rotating_blocked` 放行拉活且原样保留标签；`scripts/watchdog.mjs` 新增分引擎体积警示与冷却（M 模式 `sendTyped`、S 模式直投代理 PTY）、`preparing` 3 分钟超时同壳重试×2 → `rotating_blocked` 暂停告警与死锁检测。
  - **`agent-panel` 前后端并发防撞硬锁**：Rust 后端与 React 前端全面识别 `codinghub.lifecycle`；`rotating` 期禁用「原壳换号 / 换号续聊 / 选鉴权恢复 / 重启会话 / 删除会话」并返回 HTTP `409 Conflict`；`rotating_blocked` 期仅放行「重启会话」且重建标签时原样保留 `rotating_blocked`；展示统一蓝底/红底圆角方块循环双箭头 SVG 状态灯。
  - **`:7320` 项目配置面板 UI 与插话映射补齐**：新增 `/api/rotate/{settings,settings/reset,trigger}`（鉴权 + 同源 CSRF + 只读 `watch` 拦截），看门狗成员行展示会话体积、待发信箱数、蓝/红状态灯与「全自动重生 / 强制重生 / 取消新生」按钮，新增可折叠「全局会话新生阈值设置」面板；顺带补齐 `zcode` / `pi` 顶栏插话前置键映射（`esc`）。
- **修复测试退出误删宿主机 `agent-panel` Unix Socket（`I-027`）**：
  - `initializer/src/panel-proxy.mjs` 增加 `managedOwned` 守卫（仅清理自身拉起子进程对应的 socket）并兼容双环境变量名；`initializer/test-stage020.mjs` 与新增 `initializer/test-stage021.mjs`（80 项）全程使用隔离 socket 与临时配置路径，绝不触碰宿主机运行态服务。

## [4.4.0] - 2026-11-25

### Added & Fixed
- **方案 A+：`agy` 全量聊天数据接口纯 `transcript_full.jsonl` 门户增量接管（彻底解决 `I-026` 64 MiB 墙，零修改 Ovis 二进制）**：
  - 新增 `initializer/src/agy-proxy.mjs` 并接入 `server.mjs` / `portal.mjs`：对所有已有非空 `transcript_full.jsonl` 的 `agy` 会话透明接管 `GET /api/pane/conversation`、`/tool-output`、`/search` 与 `/api/pane/summary`（兼容混合多引擎合并与 `/summaries` 别名），完全不读不拷 SQLite `.db`；
  - 取消总文件大小硬墙，采用 64 KiB 分块增量扫描、`16 MiB`/50 轮分页、`step_index` 回落自动 rewind 剪枝、`ETag`/304、2 MiB 工具输出截断与 500,000 步索引上限；未鉴权/非 `agy`/空白/异常 Fail-safe 透传原版 Ovis。
- **`:7320` 信号源分流（单端口纯 HTTP 统一兼容浏览器与 Ovis 手机 App）**：
  - `initializer/src/server.mjs` 与 `web/portal.html`：识别 Android Ovis App（`X-Requested-With: sh.ovis.app`）与 iOS Ovis App（`<head>` 同步检测 `window.Capacitor.isNativePlatform()` 种植 1 年 Cookie `ch_native_app=1` 后重入 `/`）直出顶层原生 Ovis；电脑/手机浏览器维持三板块门户；`/portal` 强制进门户；原生 HTTPS `:7318` 零改动。
- **`:7320` 门户顶栏「⚡ 立即插话」与常用 TUI 快捷键透传**：
  - 新增 `POST /_portal/api/pane/keys`（白名单鉴权 + 同源 CSRF + 非只读角色 + `pane_id` 校验 + 6 键严格白名单，净环境直调 `hc keys`），`steer` 模式按引擎自动映射 `agy→alt+m`、`codex→esc`、`claude→提示直发`；
  - `portal.html` 顶栏在 Ovis 工作台激活时展示「⚡ 立即插话」（附目标终端名防误触）及常用键下拉（`Alt+M`/`Esc`/`Ctrl+C`/`Ctrl+O`/`Shift+Tab`/`Ctrl+U`）。
- **`agent-panel` 隔离 `agy` 实例默认禁用 CLI 自动更新**：
  - `agent-panel/src/providers/antigravity.rs`：`prepare_isolated_dir()` 注入 `AGY_CLI_DISABLE_AUTO_UPDATE="true"`（明确不加 `SSH_CONNECTION`），防止多开/换号隔离实例并发更新覆盖宿主二进制；宿主真身终端不受影响。

## [4.3.2] - 2026-11-25

### Added & Improved
- **编辑已保存 API Profile 时支持密码掩码回显与点击「眼睛」按需明文查看**：
  - 后端新增 `POST /api/v1/profiles/{id}/reveal-key`（列表与详情 `GET` 接口仍保持脱敏不返回明文，仅在用户主动点击查看时按需解密返回）。
  - 前端 `ProfileFormModal` 打开已存有密钥的 Profile 编辑界面时，API Key 输入框自动显示密码掩码圆点（不再为空框），点击右侧眼睛按钮即可解密回显明文并支持直接修改，未改动时保存自动保持原密钥不变。

## [4.3.1] - 2026-11-25

### Fixed
- **修复编辑已启用的默认 Profile 保存后未同步落盘生效的问题**：
  - `agent-panel/src/api/profiles.rs`：`update_profile` 在保存数据库后，若该 Profile 当前为 `isActiveDefault`，自动在平台串行锁内立即调用 `apply_to_default` 重新写入宿主机配置文件，改模型/改 Base URL/改槽位保存即生效，无需再手动重设默认。
- **修复 Pi / OMP 修改或删减模型列表后旧模型残留与未同步默认模型的问题**：
  - `agent-panel/src/providers/pi.rs`：`merge_models_json` 改为按当前 Profile 的期望模型清单精准重建该 Provider 的 `models` 数组（保留已留用模型的自定义元数据、移除已取消勾选的旧模型）；同时新增 `merge_settings_json` 将 `defaultProvider` / `defaultModel` 同步合并写入 `~/.pi/agent/settings.json`，打开 `pi` 即默认选中最新模型。

## [4.3.0] - 2026-11-25

### Added
- **「获取模型」一键拉取端点模型列表 + 全表单下拉选择**：
  - 后端新增 `POST /api/v1/profiles/fetch-models`（并同步增强 `POST /api/v1/profiles/test-endpoint` 返回全量 `models`），支持按协议自动探测并逐级剥离 `/api/coding/paas/v4`、`/api/anthropic`、`/anthropic`、`/coding` 等兼容子路径回退请求 `/v1/models`、`/models` 与 Gemini `/v1beta/models`（自动去除 `models/` 前缀）。
  - 前端 `ProfileFormModal` 在「默认 Model」旁新增 **「获取模型」** 按钮：拉取成功后自动为主模型输入框、Claude Code 四个映射槽位（Haiku / Sonnet / Opus / Small Fast）提供可搜索下拉菜单（保留自由手输兜底），并为 Pi / OMP 提供一键勾选写入 `models.json` 附加模型列表的快捷标签栏。
- **CodingHub 工具箱与面板全链路接入 `pi` 引擎**：
  - `scripts/engines.json` 与 `scripts/engines.mjs`：正式登记 `pi` 为 `herdrNative` 引擎（`hcAgent: "pi"`、`--session {id}` / `--approve --session {id}`、`~/.pi/agent/sessions` 原生 ID 反查与 `piProc` 存活检测），使立项绑定、看门狗巡检与复活链路完整支持 Pi。
  - `agent-panel/src/sessions.rs`、`providers/pi.rs` 与前端「历史会话恢复」：新增 Pi 会话发现、原壳换号/恢复（`--session` / `--approve`）、历史会话删除，以及隔离实例共享软链 `sessions`/`trust.json`/`bin`/`install`。

## [4.2.1] - 2026-11-25

### Fixed
- **修复隔离换号后的 Antigravity 会话在 Ovis 聊天界面报「找不到或无法读取对话文件」的问题**：
  - `agent-panel/src/providers/antigravity.rs`：`prepare_isolated_dir` 新增软链共享宿主 `~/.gemini/antigravity-cli/presence` 目录（并自动迁移清理存量隔离目录内仅含临时 `*.lock` 的旧 `presence/` 实体目录），使 Ovis 通过 `realpath(presence/<uuid>.lock)` 推导出的 `brain/` 与 `conversations/` 路径均落回宿主真实路径，满足 Ovis 严格的 `realpathSync(path) === path` 校验。

## [4.2.0] - 2026-11-25

### Added & Fixed
- **切号前反向回写最新轮转 OAuth Token + 平台级串行锁（防止 Claude / Codex 单次轮转 Token 失效）**：
  - `agent-panel/src/quota.rs`：新增按平台分桶的异步互斥锁 `agent_switch_lock(agent)`，串行化所有 OAuth Token 刷新与账号切换操作，避免后台刷新与前台切号竞态消费同一个单次 `refresh_token`。
  - 新增 `sync_live_oauth_back_to_profile()`：在 `activate_profile` 切换宿主机默认账号、`switch_instance_profile` 隔离换号与 `restart_instance` 脱隔离重启之前，自动从宿主机/旧隔离目录回读 CLI 后台已轮转更新的最新 OAuth 凭据回写进原 Profile 保险库；严格校验账号身份匹配与过期时间单调递增（`live_exp > saved_exp`），绝不以旧覆新或跨号污染。
- **Codex `config.toml` `[projects."..."]` 信任表并集合并**：
  - `agent-panel/src/providers/codex.rs`：`merge_config_toml` 对 `[projects."<dir>"]` 项目信任表改为去重并集合并（始终以宿主最新 `trust_level` 优先，同时补入快照独有的已信任目录），并保留 `check_for_update_on_startup` 等偏好设置。

## [4.1.3] - 2026-11-25

### Fixed
- **消除切换账号/隔离换号后反复弹「信任工作区」与「软件初始化向导」问题**：
  - `agent-panel/src/providers/antigravity.rs`：`prepare_isolated_dir` 新增共享软链宿主 `jetski_state.pbtxt`（含全部 onboarding/migration 完成态）、`installation_id` 与非覆写的 `.gemini/config/*`，彻底避免隔离实例误以为全新安装而重弹 Finish setup / 终端设置向导。
  - `agent-panel/src/providers/antigravity.rs`：`merge_settings_json` 对 `trustedWorkspaces`、`permissions.allow`/`deny` 改为去重并集合并，且保留宿主已配置的 `toolPermission`/`theme`，防止旧账号快照覆盖抹掉近期新信任的项目目录。
  - `agent-panel/src/providers/claude.rs`：隔离实例生成 `.claude.json` 时继承宿主 `~/.claude.json` 中的 `projects` 信任记录与偏好，仅替换 `oauthAccount` 并置 `hasCompletedOnboarding: true`。

## [4.1.2] - 2026-11-25

### Fixed
- **修复门户看门狗「陈年 blocked 幽灵告警」不清除的问题**：
  - `scripts/watchdog.mjs`：成员从 `blocked` 恢复为正常状态时补记一条 `blocked 告警解除` 事件（与 RSS 告警解除对称），不再静默置 `bl=false`。
  - `initializer/src/server.mjs`：`collectWatchdogAlerts()` 优先核对 `<!-- machine ... -->` 实时机读状态块，当 `state !== 'paused'` 且全员 `st === 'normal'`、`bl !== true`、`rssWarned !== true`、`falseIdleMtimeMs == null` 且无全局异常时直接判定已解除，彻底消除存量历史事件行卡在门户顶栏的误报。

## [4.1.1] - 2026-11-25

### Fixed
- **修复 `bash -c` 包装壳（如 `t4z`）无法原壳重启/换号的问题**：`stop_foreground_agent_in_shell` 新增 `/proc` 后代子进程查找，当 `foreground.pid` 为 `bash -c` 包装壳自身时自动向其子 Agent 进程发送 `SIGTERM`/`SIGKILL`（不误杀外层壳），使 `bash -c` 平滑推进至交互式 `/bin/bash` 后完成原壳重启；同时无隔离恢复与非壳重建改为直接拉起原生交互式 `/bin/bash` 并注入命令，与 Ovis 终端完全同构。
- **统一终端短编号显示**：无隔离「重启会话」拉起新终端时不再强制生成 `antigravity-r-<hash>` 长名（改由 herdr 自动分配简洁 `tXX` 编号）；前端「运行中实例」与「历史会话恢复」对存量自动生成长名优先展示短地址 `tXX`（如 `t4z`），与 `t1`/`t2`/`t3` 保持一致。

## [4.1.0] - 2026-11-25

### Added
- **「重启会话」一键原 ID 宿主默认鉴权重启（阶段 019 `T058`–`T060`）**：
  - 后端新增 `POST /api/v1/instances/{target}/restart`：对运行中常驻 Shell 壳原壳原地停进程、显式 `unset` 隔离环境变量并还原宿主机真实 `HOME` 与默认 D-Bus，以原原生 `session_id` 重新拉起，同时清理旧隔离标签与 DB 绑定、完整保留 Ovis `herdr.space`/`herdr.tab` 标签与壳号；非 Shell 壳则保留非隔离标签按原名重建。
  - `POST /api/v1/instances/resume` 的 `profileId` 改为可选：省略时直接以宿主机当前默认鉴权按原 `session_id` 拉起常驻 Shell 壳（零隔离目录），并自动继承同工作目录活跃终端的 `herdr.space` 归属 Ovis 工作区。
  - 前端在「运行中实例 → 换号续聊」、「历史会话恢复 → 原壳换号 / 选鉴权恢复」右侧统一新增 **「重启会话」** 按钮（带防连点加载态与 Toast 反馈），支持先切换默认鉴权后连续一键重启多个会话。

## [4.0.0] - 2026-11-25

### Added & Changed
- **`agent_panel` 单仓并案进入 `repo/agent-panel/`（`D-012` / 阶段 018 `T054`–`T057`）**：
  - 通过 `git subtree add` 保留完整提交史将 `agent_panel`（Rust 后端 + Vite/React 内嵌前端）并入 `CodingHub` 业务仓 `repo/agent-panel/`；规范化双语 README（`README.md` / `README.zh-CN.md`）并清理原独立打包脚本与重复 `.gitignore`，保持「Node 门户 `:7320` + Rust `agent-panel` Unix Socket 托管子进程」运行架构零重写。
  - **统一二进制发现与生命周期**：`initializer/src/panel-proxy.mjs` 升级 `findAgentPanelBinary()` 优先定位 `AGENT_PANEL_BIN` → 部署同级 `bin/agent-panel` → Monorepo 开发构建 `agent-panel/target/release/agent-panel` → `~/.local/bin/agent-panel`；`install.sh` 支持离线包内 `bin/agent-panel` 原子部署至 `~/.local/share/codinghub/bin/agent-panel` 并软链至 `~/.local/bin/agent-panel`，支持 `--build-panel` / `--skip-panel` 与 `--in-place`；`uninstall.sh` 仅精准移除指向 `~/.local/share/codinghub/` 的软链，绝不误删外部独立二进制或 `~/.agent-panel/` 保险库数据。
  - **全栈统一发版打包**：`initializer/package-release.mjs` 默认执行前端零 `setInterval` 红线校验、`tsc` + Vite 构建、Rust 全量单测（93/93）、`cargo build --release`、`strip` 及 `test-install-uninstall.sh` 回归测试，产出即装即用的自包含离线包 `release/codinghub-v4.0.0-linux-<arch>.tar.gz`（同时支持 `--no-panel` 纯 Node 轻量包）；`initializer/package.json` 新增 `build:panel` / `test:panel` 脚本。
- **随 `agent-panel` 并入的近期核心修复（`f598d0d` / `8d9df10`）**：
  - Antigravity 隔离换号注入 `DBUS_SESSION_BUS_ADDRESS="disabled:"` 阻断 `godbus` 回退读取宿主 GNOME Keyring 串号；杀/删运行中实例时按 `/proc` 清理孤儿进程并在启动失败时自动回滚隔离目录；`sanitize_instance_name` 预拒 `t[1-9][0-9a-z]*` 形状名称防与 herdr ID 冲突。
  - `discover_antigravity_sessions` SQL 增加 `COALESCE(nesting_depth, 0) = 0 AND COALESCE(agent_name, '') = ''`（兼容旧表回退）彻底过滤无 `parent_conversation_id` 的重复 `self` 子代理；`read_active_project_dirs` 优先读取 `~/.config/codinghub/projects.json` 并平滑回退 `~/.config/multi-cli/projects.json`。

## [3.9.0] - 2026-11-25

### Added & Changed
- **品牌全链统一 `CodingHub` 与三层业务仓独立交付（`D-011`）**：
  - 工具箱本体独立收口至 `repo/` 纯净业务仓，部署目录、CLI 包装器、systemd 服务单元与配置/缓存目录全面统一为 `~/.local/share/codinghub`、`~/.local/bin/codinghub-{start,scaffold,auth,uninstall}`、`codinghub.service`、`~/.config/codinghub/{auth,devices,projects}.json`、`~/.cache/codinghub/backups/`、技能名 `codinghub-{discipline,leader,supervisor,verifier}` 及 `CODINGHUB_*` 环境变量 / `ch_*` Cookie。
  - 保留平滑向后兼容：`CODINGHUB_*` 未设时回退读取旧 `MULTI_CLI_*`；`~/.config/codinghub/` 缺失且 `~/.config/multi-cli/` 存在时首启自动只读拷贝迁入；门户继续兼容旧 Cookie（`mc_device` / `mc_ovis_device`）与自动清理旧 `multi-cli-{portal,initializer}.service`；`scaffold.mjs --sync` 新增工具箱自身源码防误刷守卫，并排除工具箱专属 `scripts/auth-cli.mjs` 进入目标 M 项目。
- **统一三层目标项目目录契约（`D-010` / 阶段 015 `T044`）**：
  - 所有新目标项目统一为「工作台壳 + `repo/` 纯净业务仓」布局（工作台根严禁 `git init`，业务源码/文档/`CHANGELOG.md`/`scripts/`/`deploy/`/`tests/`/`vendor/` 整体收口进 `repo/`，根 `scripts/` 原位保留专归 M 模式协作脚本）。
  - 修正 `agents-md.mjs` 裁剪过度，完整保留 `ref/`（禁 `references/`）、`download/`、`release/`（纯产物区禁放脚本/补丁源码）、`.ovis/`、`work/probes/`、`work/runtime/`、`work/stages/NNN-<slug>/{evidence,scratch}/` 规范。
  - `scaffold.mjs` S 模式自动建空 `repo/`、不再铺设/校验 `work/stages/_template/submission.md`、`.gitignore` 补齐 `/.ovis/` `/ref/` `/download/` `/release/` 且 S 模式不再误加 `/scripts/`，并平滑兼容存量根 `.git` 老项目 `--sync`。
- **S/M 统一总台注册表与看门狗 + 运行时 7 项加固（阶段 015 `T045`–`T047`）**：
  - 新增唯一带原子文件锁的 `scripts/registry.mjs` 统一读写 `~/.config/codinghub/projects.json`（v2 schema 扩展 `mode: "S" | "M"`，首次启动自动兼容迁入旧 `~/.config/multi-cli/projects.json`）；S 模式项目自动入表并由总台直调工具箱 `scripts/watchdog.mjs` 巡检自愈与告警（账本落 `work/runtime/watchdog.md`，不向 S 项目复制 `scripts/`）。
  - 移除 `GET /_init/api/watchdogs` 与 `/_init/api/alerts` 的静默删表副作用，改标 `health: "missing"` 并返回成员会话明细；`revive.mjs` 支持识别 `agent_panel.instance_dir` / `run-session.sh` 隔离复活、保留 `agent_panel.*` 标签与发送前 `ctrl+u` + 前导空格；`engines.{mjs,json}` 加固 `agy` `/proc/<pid>/fd` + `conversation_summaries.db`、`codex` `codexProc` 存活校验与 `claude` `CLAUDE_CONFIG_DIR` 隔离；`sessions.mjs` 异步并行化 `hcLsAsync` 并清除 v2 死代码。
- **独立 `CodingHub` 鉴权体系 + 与 Ovis 独立双白名单双向同步（阶段 016 `T048`–`T050`）**：
  - 新增 `initializer/src/auth.mjs` 与 SSH 工具 `scripts/auth-cli.mjs`（`codinghub-auth` 已接入 `install.sh`/`uninstall.sh`）：运行态独立存储 `~/.config/codinghub/{auth,devices}.json`（`0600`，永不入发布包）；新安装默认管理员账号 + `scrypt` 哈希初始密码 `111111`；非白名单设备须通过「账号密码 + 10 分钟一次性 Token」两步认证后永久入白名单。
  - 严格关闭态配对窗口：默认关闭，首次由 SSH `codinghub-auth token` 生成，已入白名单设备可在网页「🔐 安全与配对」弹窗生成/关闭 10 分钟一次性 Token、修改管理密码、管理设备及保留 Ovis 手机配对入口；Token 一旦使用或过期即刻销毁并关闭通道。
  - 独立双白名单（`~/.config/codinghub/devices.json` ↔ `~/.config/ovis/devices.json`）支持实时环回注册、双向合并与撤销墓碑防复活，任一方缺失均不影响另一方独立运行。
- **三板块门户合一（`CodingHub`）与「项目配置面板」UI 全面升级（阶段 017 `T051`–`T053`）**：
  - 门户顶栏升级为三板块：`Ovis 工作台` | `项目配置面板` | `Agent 面板`（新增 `initializer/src/panel-proxy.mjs` 统一白名单鉴权反代 `/_panel/*` 及 WebSocket 至 `CodingHub` 托管的 `agent-panel` Unix Domain Socket 后端，**不设独立 TCP 端口**，同时兼容 `AGENT_PANEL_URL` 覆盖）。
  - 抽取全套 12 个 Agent 品牌 SVG 图标至 `initializer/web/agent-icons.js`；「项目配置面板」升级看门狗进行中项目与会话明细列表（含 Agent 图标 + herdr 会话 ID + 原生会话 ID 复制）、「打开已有项目」在管项目下拉菜单（含空白手填选项），以及全角色带图标会话下拉选择器。

## [3.8.0] - 2026-11-23

### Added & Changed
- **`:7320` 统一门户直接复用 Ovis 原生设备鉴权、顶栏配对码生成与看门狗告警横幅（`T043`）**：
  - `initializer/src/portal.mjs` 停止无条件代填 `Authorization: Bearer $OVIS_TOKEN`，改为向 Ovis（`127.0.0.1:7317`）透传浏览器自身的 `Cookie`（`ovis_token` / `ovis_device` / `herdr_web_token` / `herdr_web_device`）与 `Authorization` 头，并注入真实客户端 `X-Forwarded-For` / `X-Forwarded-Host`（确保 Ovis 按真实内网客户端 IP 实施防爆破限流与设备配对门禁）。首次在 Ovis 工作台输入 Token 或一次性配对码登录后，浏览器获 1 年有效期 `HttpOnly; SameSite=Strict` Cookie 与 `~/.config/ovis/devices.json` 持久信任，后续访问自动免鉴权。
  - `initializer/src/server.mjs` 对 `/_init/api/*` 复用同一套 Ovis 鉴权校验（本地 `timingSafeEqual` 比对 `OVIS_TOKEN`、`~/.config/ovis/devices.json` SHA-256 `token_hash` 比对及上游 `/api/health` 实时复核）；所有 `POST` 与 `/ws` Upgrade 强制校验同源 `Origin` / `Sec-Fetch-Site` 及 `Content-Type: application/json`，封死跨站 CSRF 与 WebSocket 劫持；`/_portal/health` 未鉴权时自动脱敏隐藏 `homeDir` / `allowedRoots`。
  - `initializer/web/portal.html` 透传顶层 `?pair=` 参数至 Ovis iframe，顶栏新增 **「🔑 配对新设备」** 按钮（已登录设备经 `POST /_init/api/pair/start` 调用 Ovis `/api/devices/pair/start` 生成 10 分钟一次性 6 位配对码）与 **看门狗告警横条**（轮询 `GET /_init/api/alerts` 展示 M 项目 `paused` / `leader` 异常等事件）；`initializer/web/index.html` 未鉴权时展示引导横幅一键切回 Ovis 工作台登录。
- **协议防伪、`/proc` 祖先进程链身份识别与只读 `hc.mjs` 收口（`T043`）**：
  - `scripts/hc.mjs` 新增 `collectAncestorPids` 与 `resolveFromProcAncestry`，当 `$HC_TERMINAL_ID` 被 `env -i` 清空时自动沿 `/proc/<pid>/stat` `ppid` 链比对 `hc ls` 各终端 `pid`/`fgPid` 识别真实角色，彻底堵死 `env -i` 误落 `human` 自由正文旁路；`hc.mjs` CLI 限定仅放行只读子命令（`ls` / `get` / `read` / `who` / `version`）。
  - `scripts/send.mjs` 与 `scripts/protocol.mjs` 在 hc 终端内锁定 `fromRole = detected.role` 并拒绝不一致的 `--from`；`stage_pass` 新增校验 `contract.md` 的 `## 验收结论` 小节非空；`verify_done` 在 `--verdict pass` 时强制校验 `--fail 0 --block 0`。
- **看门狗总台在管项目记录表（`~/.config/multi-cli/projects.json`）、`hcCoreDown` 短路、复活唤醒续推、空闲盘面对账与 `revive.mjs` 原子锁（`T043`）**：
  - **总台统一按表调度看门狗与告警**：取消每项目散装注册 `systemd` 开机自启 timer 与磁盘盲扫，改由常驻的 `initializer` 服务端（`:7320`）维护在管项目记录表 `~/.config/multi-cli/projects.json`（每条仅存 `{ dir, time }`，以项目真实绝对路径为唯一键）。Web 界面首次铺设 M 项目（`/api/scaffold`）、切 M 模式保存（`/api/save`，已存在同一地址则不重复添加）或运行 `node scripts/watchdog-start.mjs` 时写入总表并**当场 0 秒延迟触发首轮 `watchdog.mjs --tick`**，后续由总台每 5 分钟按表统一拉起；项目完结或切回 S 模式时由 `leader` 执行 `node scripts/watchdog-stop.mjs`（或在 Web 界面点「完结删表」）从总表删除条目并立即触发总台重扫销账（已写入 `multi-cli-leader/SKILL.md` 铁律）；`/_init/api/alerts` 仅读取总表在册项目。
  - `scripts/watchdog.mjs` 在 `hcCoreDown` 时立即短路退出避免误判 `paused`；支持 `roster.md` 状态列标 `⏸` 或建 `work/status/<role>.hold` 暂停单成员监控；复活成功后自动投递 `--type watchdog_revived` 唤醒被复活成员并通知 `leader`；无 `waiting_until` 的 `⏳` 状态赋予默认 `suspiciousMin` 超时窗口；新增空闲态盘面对账（未答复 `C###-request.md`、待验收 `submission.md`、待接单 `contract.md` 自动补发 `reconcile` 提醒）；账本事件表格自动转义 `|`；`engines.json` 收紧 `zcode` `trust` 匹配规则防误触回车。
  - `scripts/revive.mjs` 新增 `.revive-<role>.lock` 原子目录锁、跳过 HTML 注释块的 `tmp + rename` 原子回写 `roster.md`、拉起后轮询校验未秒退回空闲 shell、限制 hc 终端内非 `leader` 调用 `--recycle`。
- **Initializer 冲突预检、精准忽略、`nativeId` 防串号与 `S → M` 自动补齐（`T043`）**：
  - `initializer/src/scaffold.mjs` 对已有合法 `nativeId` 且终端未变的成员仅在精确命中（`argv直提`/`pid精确`）时更新，避免同 cwd 启发式反查覆盖，并对跨角色重复 `nativeId` 自动降级为 `?`；铺设前自动备份既有非 `multi_cli` 的 `AGENTS.md`/`CLAUDE.md`；当目标仓 `scripts/` 含业务脚本时，`.gitignore` 与 `.git/info/exclude` 自动切换为精准忽略工具箱脚本文件名。
  - `initializer/src/server.mjs` `/api/save` 在 `S → M` 切换时自动执行 `applySyncPlan` 补齐 `scripts/`、角色 skill 与 `work/{coordination,status,verification}`，并保留成员状态列；`render.mjs` 为 `leader` 补 `work/status/leader.md`；`install.sh` 修正 Node `22.13` `node:sqlite` 免 flag 版本提示。

## [3.7.1] - 2026-11-23

### Added & Fixed
- **根级一键部署与一键卸载工具（`install.sh` / `uninstall.sh`）**：
  - 新增 `install.sh`：部署前自动判定运行依赖（`node` / `curl` / `iproute2`(`ss`) / `tar` / `systemd`）与版本校验（Node `>= 18` 硬门、`< 22.5` 告警提示 `node:sqlite` 需求）；缺包时支持交互式询问用户是否通过 `sudo apt-get install -y --no-install-recommends` 自动安装、`--yes` 自动补齐或 `--no-apt` 仅报告缺口中止；只读检测 `hc`/`herdr-core`、`ovis-server` 与 `loginctl` `Linger` 状态；支持部署至 `~/.local/share/multi_cli` + `~/.local/bin/multi-cli-{start,scaffold,uninstall}`（或 `--in-place` 原地部署）、可选 `--start` 与 `--port`。
  - 新增 `uninstall.sh`：停止并清理 `multi-cli-initializer.service` / `multi-cli-portal.service` 单元、CLI 封装与已部署文件（不动业务项目目录），支持 `--stop-watchdogs` 与 `--purge-backups`。
- **修复离线发行包 `deriveAgentsMd()` 缺失根 `AGENTS.md` 报错（`I-024`）**：`initializer/package-release.mjs` 打包时自动将权威 `AGENTS.md` 置入包内 `initializer/templates/AGENTS.md.toolbox`（保持包顶层零违规 `AGENTS.md`），`initializer/src/agents-md.mjs` 支持回退读取，彻底解决离线解包/独立部署运行 `scaffold` 报 `ENOENT`；打包脚本同时纳入 `install.sh`/`uninstall.sh`、shell `bash -n` 与个人路径安检并执行 `initializer/test-install-uninstall.sh` 回归测试。

## [3.7.0] - 2026-11-23

### Added & Changed
- **M 模式防越级弹窗与纪律链路收敛（`I-018` / `I-023`）**：
  - `.agents/skills/multi-cli-discipline/SKILL.md` 及模板副本明确 M 模式下「上交用户」仅限 `leader` 对人出口；`supervisor` / `verifier` 仅可在 `leader` 失联或死亡时直报 `human`。
  - `initializer/templates/m/skills/multi-cli-{leader,supervisor,verifier}/SKILL.md` 新增禁用弹窗/直问 `human` 越级打断禁令（偏好与风险须先走 `C###-request.md` 报 `leader`），并在 `multi-cli-supervisor` 为高密度排障与长等待实测阶段新增主会话自裁执行例外。
- **双向结构化通讯 `query` / `response` / `notify`（`I-020` / `I-022`）**：
  - `scripts/protocol.mjs` 新增 `leader → supervisor|verifier` 的 `--type query --id C###`（`C###-query.md`）与 `supervisor|verifier → leader` 的 `--type response --id C###`（`C###-response.md`）及非阻塞 `--type notify --id C###`（`C###-notify.md`，不要求答复且不强制长挂 `🟡`）；`nudge --id` 兼容回查 `-query.md`；`TEMPLATE_UNEDITED_RE` 细化提示改写首行 `# T###-<slug>` 占位。
  - `initializer/src/render.mjs` `DEFAULT_WRITE` 补全 `leader`（`*-{reply,query}.md`）、`supervisor` 与 `verifier`（`*-{request,response,notify}.md`）写权限；三角色 skill、`coordination-README.md`、`scripts/README.md` 与 `AGENTS.md` 同步对齐。
- **`watchdog.mjs` 心跳 `mtime` 交叉验证、结构化等待窗与 `leader.md` 解析兼容（`I-019`）**：
  - `readRoleStatusFile` 同时识别首行符号（`🟡`/`⏳`/`🟢`）与 `# <role> status` + `- **state**: ...` 写法，并解析 `waiting_until:` / `ETA:`（`+Nm`/`+Nh`/`+Ns`、`HH:MM` 锚定 `mtimeMs`、`YYYY-MM-DD HH:MM` / ISO8601）。
  - `working` 超时、`inquiry` 恢复（`activityAdvanced`）与 `false_idle` 接入「`hc` 状态 × 心跳 `mtime` × 角色交付目录活跃文件 `mtime`」交叉核验；有效 `waiting_until` / `ETA` 窗口内免报 `working` 超时与 `false_idle`，超期仍卡再告警。

### Fixed
- **安全 `env -i` `PATH` 与 `scripts/hc.mjs` CLI 透传（`I-021`）**：`scripts/hc.mjs` 新增 `node scripts/hc.mjs <args>` CLI 入口；`AGENTS.md`、`multi-cli-leader/SKILL.md`、`initializer/src/{render,scaffold}.mjs`、`scripts/README.md` 与 `ledger/roster.md` 统一在 `env -i` 示例中携带 `HOME="$HOME" PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin"`，消除裸 `env -i hc` 报 `127` 故障。

## [3.6.0] - 2026-11-22

### Added & Changed
- **M 模式强 `leader` 全量设计 + Flash `supervisor` 仅调度/亲测契约与角色 skill 重写（`I-015` / `D-009`）**：
  - 微调 `AGENTS.md`（同步 `deriveAgentsMd()`）与 `work/stages/_template/{contract,execution}.md`，保持 `contract.md`（`leader` 写）/`execution.md`（`supervisor` 写）单写者边界不变，由强模型 `leader` 在先导探路后把 `S1/S2/…` 细项（精确修改范围/禁改路径/步骤红线/并行 `[P]`/必跑验收命令）一次写死进 `contract.md`。
  - 重写 `multi-cli-{leader,supervisor,verifier}/SKILL.md`：撤销 `supervisor`「自主拆解」与 Flash 免委派例外，接入「零占位符任务卡」「单层叶子 subagent 锁定」「`DONE | DONE_WITH_CONCERNS | NEEDS_CONTEXT | BLOCKED` 4 态回报」「`IDENTIFY → RUN → READ → VERIFY` 验证铁律与禁改测试锁定」「2–3 轮卡壳与设计缺口立即升级」及强弱分层的指示风格。
- **硬类型零私货传话协议 `scripts/protocol.mjs` & `scripts/send.mjs`（`I-012` / `I-016` / `G-011`）**：
  - M 模式 `hc` 代理调用 `send.mjs` 彻底禁止传自由正文，必须走 `--type` 枚举（`stage_dispatch`/`stage_done`/`stage_pass`/`stage_reject`/`ask`/`reply`/`verify_start`/`verify_done`/`nudge`）与锚点参数，自动校验角色权限、`$HC_TERMINAL_ID` 防伪造以及对应阶段/请示/验收文档盘上存在非空后拼接标准短指针；支持 `--project-root`。
  - `customShell`（`zcode`）投递回执明确输出 `status=shell(已粘贴提交)`；`engines.json` 新增声明式 `inputGuard`（仅匹配安全空框提示，不放行 `esc to interrupt` 防忙态草稿漏检），遇残余草稿/弹窗默认拒发 exit 4，支持 `--clear-draft`（`ctrl+u` via CLI `hc keys` / socket `terminal.keys`）与 `--force`。
- **僵尸进程判活与 ZCode RSS 治理（`I-017` / `G-012`）**：
  - `scripts/engines.mjs` 新增 `isPidAlive(pid)`（读 `/proc/<pid>/stat` 排除 `Z`/`X` 态修复 `sqlitePresence`/`claudeSocket` `survivor` 误判）与 `readPidRssMb(pid)`；`scripts/hc.mjs` 补提 `pid`/`fgPid`。
  - `scripts/watchdog.mjs` 新增 `rssWarnMb`（默认 `2500`）超限告警与消警并全量改走 `--type watchdog_*`；`scripts/revive.mjs` 新增 `--recycle [--force]` 安全减负换壳重拉。
- **全分支 Git 隔离、备份迁出与 `--sync` 升级扩展（`I-013` / `I-014`）**：
  - `.agents/skills/multi-cli-discipline/SKILL.md` 及模板副本明确工具台目录禁入目标项目任何 Git 分支（含 `dev` 与 `main`）；`initializer/src/scaffold.mjs` 新增幂等 `ensureTargetGitignore(targetDir)` 并在 `--sync` 一并同步 `AGENTS.md`、`work/stages/_template/` 与 `.gitignore`（不动 `ledger/` 与已开展阶段）。
  - `initializer/src/server.mjs` `/api/save` 备份改存 `~/.cache/multi-cli/backups/<proj>-<hash8>/`（保留最新 10 份），保持目标 `ledger/` 零 `.bak-*` 污染；`package-release.mjs` 增检 `scripts/protocol.mjs`。

## [3.5.0] - 2026-11-22

### Added
- **双分类引擎注册表 `scripts/engines.json` & `scripts/engines.mjs`**：将宿主原生 `herdrNative`（`claude`、`codex`、`agy`）与自定义壳 `customShell`（`zcode`）统一收编为声明式配置表（包含 `hcAgent`、`matchArgv`、`sessionStore` SQLite/文件反查、`liveness`、`resumeCmd`、`trustKeys`/`postResumeKeys` 与 `screenRules`），利用 Node 22 内建 `node:sqlite` lazy `createRequire` 只读查询，新增同构引擎免改 `.mjs`。
- **ZCode CLI（`customShell`）全链路支持**：`sessions.mjs` 支持通过 `hc get` 前景 `argv`（`zcode-cli`/`zcode.cjs`）识别并绑定 `~/.zcode/cli/db/db.sqlite` 会话，配套 `revive.mjs` 原位 `--resume` 复活及基于实屏校准的 `screenRules`。
- **`scripts/watchdog.mjs` `I-005` 假闲置交叉比对**：当终端处于 `idle`/`done`/`null` 且 `work/status/<role>.md` 首行为 `🟡` 并超出 `suspiciousMin`（默认 30min）时恰报一次 `[WATCHDOG] <role> 疑似假闲置`，状态改回 `🟢闲` 或恢复 `working` 后自动消警。
- **开局/压缩巡检与规范纯化（阶段 009）**：`AGENTS.md` 去历史叙事纯化并同步 `deriveAgentsMd()`；`multi-cli-discipline` 补齐先修不是报及单活跃阶段/精准扫描纪律；M 三角色 skill 补齐 `supervisor` 委派子 agent 闭环（附 **`flash`/轻量模型自由例外**）、压缩恢复固定入口巡检、`verifier` 心跳及 `leader` 假闲置核处规则，全模板审计零引擎特定词。

### Changed & Fixed
- **`scripts/watchdog.mjs` 屏幕探测改走 `hc read --json`（G-012）**：规避 `hc read --lines > 0` 在 alternate-screen 全屏 TUI（如 ZCode）下 12s+ 超时阻塞，`screenRules` 尾行窗口扩为 `blocked:-14 / working:-10 / idle:-6` 以完整覆盖 6 行 `InputPane`。
- **`initializer/src/{sessions,render,scaffold}.mjs` & `scripts/revive.mjs` 去硬编码**：统一改为读取 `scripts/engines.json`，`validateTree` M 模式增加校验 `engines.{json,mjs}`。
- **`initializer/package-release.mjs` 门禁正则收紧（I-010）**：由 `/^\|[^|\n]+\|\s*🔴/m` 收紧为 `/^\|\s*I-\d+\s*\|\s*🔴/m`，仅拦真实 `I-###` 阻塞行。

## [3.4.0] - 2026-11-20

### Added
- **统一单端口门户（`:7320`）**：将 `initializer`（`/_init/`）与 Ovis 门户合并为单进程服务（[server.mjs](initializer/src/server.mjs)），提供 `GET /` 顶部切换壳页、透传 Ovis HTTP/WebSocket 并自动注入 `OVIS_TOKEN`。
- **一键拉起与开机自启**：[start.sh](initializer/start.sh) 支持直接启动/拉起 `multi-cli-initializer.service`，[install-autostart.sh](initializer/install-autostart.sh) 一键安装并启用 user systemd 开机自启。
- **独立会话复活工具 `scripts/revive.mjs`**：从 watchdog 抽离复活引擎至公共模块与 CLI（`node scripts/revive.mjs <职位|all> [--project-root <dir>]`），支持三引擎（`claude` / `codex` / `agy`）、`full_access` 开关、原生会话回溯及 Ovis 标签原位恢复。
- **公共 herdr-core 辅助 `scripts/hc.mjs`**：统一净环境调用（G-010）、`core.lock` 只读沙箱自动回退 Unix socket（`$XDG_RUNTIME_DIR/herdr-core/default.sock`）及 `terminal.get` 解析。
- **全权限开关 `full_access`**：`ledger/roster.md` 新增 `full_access: true|false`（默认 `true`），可在 `initializer` 向导与打开视图切换，控制三引擎自愈/复活参数并在 M→S 切换时自动清理项目 watchdog timer。
- **发布打包门禁脚本 `initializer/package-release.mjs`**：打包前强制校验 `ledger/issues.md` 无 🔴 阻塞项、Git 工作区干净、`.mjs` 语法通过、无明文凭据，并核验产物清单不含 `ledger/`、`AGENTS.md`、`CLAUDE.md`、`ref/` 与 `work/`。

### Changed
- **`scripts/send.mjs` 自动解析 `--from`**：省略 `--from` 时读取 `$HC_TERMINAL_ID` 反查 `ledger/roster.md` 自动填入发送方职位名（未入册回退终端名，非 `hc` 环境 M 模式回退 `human`、S 模式回退 `agent`），保留 `--from` 显式覆盖与 Unix socket 兜底。
- **`scripts/watchdog.mjs` 精简重构**：复用 `hc.mjs` 与 `revive.mjs`，事件日志严格截断、信任框自动放行及 L2/L3 真实 `send.mjs --from watchdog` 告警。
- **同步能力 `--sync` / `POST /_init/api/sync`**：支持仅增量同步 `scripts/` 与 `.agents/skills/` 至已初始化项目，不动 `ledger/` 与 `work/`。
- **账本与技能模板对齐**：`ledger/roster.md` 升级为 8 列（含 `主目录` 与 `space`）、角色 skill 全面重写为 `hc` 语义与 `revive.mjs` 指引。

## [3.3.0] - 2026-11-20

### Added
- **v3 统一 `hc`（herdr-core）通信架构**：废除 v2 分引擎路由，全量迁移至 `hc` 通道并支持 Ovis 标签寻址与双地址映射。
- **`initializer` v3**：重写的项目初始化与会话绑定系统，按 `AGENTS.md` 文件架构契约铺设 S/M 模式骨架并将 `ledger/roster.md` 定为唯一配置文件。
