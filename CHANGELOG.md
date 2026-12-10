# Changelog

All notable changes to `CodingHub` (formerly `multi_cli`) are documented in this file.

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

## Unreleased（内部）

### Added & Fixed

- **阶段 123 收口：并发底座稳态收口与 `v4.9.2` 正式发版准备（阶段 `123`，`v4.9.2`，`T526`–`T528`，`D-058` 第三批，`I-253`）**：
  - **S1（`T526`）**：并发底座与事件循环解耦：活终端优先与重连重置序号、会话发现过滤非存活态并动态净化环境、面板异步非阻塞席位环境同步、按成员维度消警、计划任务串行锁跨异步重读防丢更新、核心纯异步领号去除阻塞等待、邮局撤回清横幅与看门狗超时阶梯（`I-253`）。
  - **S2（`T527`）**：邮局、看门狗与复活锁全面原子写盘与 inode 复核，邮局全入串行链；全局 CLI 双分隔与双语参数解析加固、`opencode` 写任务剥离主仓与只读参考目录、`taskfile` 单遍反转义；`initializer/package.json` 升级至 `4.9.2` 并同步双语 README 至 `v4.9.2`（`I-253`）。
  - **S3（`T528`）**：新增 `## [4.9.2] - 2026-12-10` 正式发版节与阶段 123 收口条，汇总阶段 119–123 核心能力与安全修复；收敛 9 份历史测试脚本至 `v4.9.2`（`test-stage067.mjs`、`test-stage068.mjs`、`test-stage114.mjs`、`test-stage115.mjs`、`test-stage118.mjs`、`test-stage119.mjs`、`test-stage120.mjs`、`test-stage121.mjs`、`test-stage122.mjs`），保持永久封箱零放松并逐套实跑全绿。

- **阶段 122 收口：`agent-panel` 全栈安全加固与 `2.5` 项微创解封（阶段 `122`，`v4.9.16-internal`，`T523`–`T525`，`D-058` 第二批，`I-248`–`I-251`）**：
  - **S1（`T523`）**：加固 Rust 面板与会话底座（`B5-01`–`B5-10`、`B6-01`–`B6-07`）：删除会话禁子串匹配且跳过软链、备份恢复根校验与 `0600` 落盘、Copilot BYOK 隔离绝不写 OAuth 或 GitHub 令牌环境、TCP 绑定与同源及常量时间比较、清单不安全字段拒绝、探测跨源复用密钥拒绝、终端锁态矩阵与强杀旁路、环境剥离三端统一、Node JSON 与 Pi 模型列表同步排空、默认模型按运行时设置优先、删除会话在终端不可用时 Fail-Closed、磁盘删除多根覆盖与工作目录回落尊重隔离绑定及占用排除、供应商配置 `0600` 与损坏 JSON 拒绝覆盖、错误文本脱敏并限定 64 KiB 与 240 字符，以及更新档案的环境补丁三态与清除密钥丢弃旧秘密（`I-248`、`I-249`）。
  - **S2（`T524`）**：前端与微创解封（`B7-01`–`B7-07`、`I-250`、`I-251`）：终止接口支持强杀参数并在令牌清除或未授权时清缓存、终端抽屉与实例页识别会话新生及 PTY 保护锁并阻断输入快捷键与发送、中断仅二次强确认后才强杀、重启沿用实例全权限且历史会话匹配补齐档案标识、档案表单补环境补丁与清除密钥且改址不再透传旧档案回落标识、运行时设置删模型清思考等级并按上下文窗口换算保留量、触发下限与零值格式化及后缀词元兼容、总览零拷贝三处并入与三页竞态保护；解封四份引擎档位清单并同步引擎注册表，服务端新生触发校验档位且强杀错误重定向落盘，新生盘检改走正确脑目录、清理门禁透传隔离家目录选项、接管收尾改用实例脚本解析（`I-252` 封箱函数保持零差异）。
  - **S3（`T525`）**：新增聚合门禁 `initializer/test-stage122.mjs`（`100755`，覆盖 AT1–AT6：Rust 检查与全量单测及 Release 编译零告警、前端构建与锁态强杀及表单与运行时行为核验、`2.5` 项解封实证与 `I-252` 封箱逐字节核验、永久封箱与交付净度及全量登记与变更日志只增核验，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'122'` 紧排 `'121'` 之前，`stage122: 35`）。

- **阶段 121 收口：网关门户、核心鉴权、面板必崩与 `subcli` 防丢止血（阶段 `121`，`v4.9.15-internal`，`T520`–`T522`，`D-058` 第一批，`I-244`–`I-247`）**：
  - **S1（`T520`）**：修复面板 `renderSubcliSection` 未定义符号必崩、`escJs` 转义不全的 XSS 与 `copyText` 按钮缺闭合引号、全部 SVG 图标补 `xmlns` 并新增 `opencode` 图标、门户邮局锁态不再抢救草稿；收紧上游鉴权透传（开放态任意 Cookie 不再绕过、`watch` 不提权）、`watch` 只读角色统一拦截写与管理接口、`readBody` 超限回 413、同源校验补无来源 Cookie 写请求门禁，并拒绝 `/api/save` 含换行的工作树钩子与非法成员状态。
  - **S1 续（`T520`）**：加固允许根软链逃逸预检（含悬空软链与指向根本身）、WS 门禁分片累计超限关连接与 HTTP 体超限 413／残缺 JSON 锁态 423 的 Fail-Closed、密码接口非字符串参数拒绝、成员表渲染净化（`|` 与换行折叠）防破表注入（`I-244`、`I-245`、`I-246`），并补齐配置面板代理的 `watch` 深挖拒绝。
  - **S2（`T521`）**：`subcli` 提交失败标 `failed` 且保留工作树现场、合并前脏工作树拒绝删树删分支、播种清单软链越界拦截与合法软链入预算；核心解析经 `/proc` 环境强锁 `subcli` 身份并按真实终端补齐席位、终端不可用拒绝回落宿主机身份、高权写方法校验存活调用方、内核直接拒绝 `verifier` 调用 `subcli`，MCP 席位解析瞬时失败不缓存空值且拒绝执行（`I-246` / `I-247`）。
  - **S3（`T522`）**：新增聚合门禁 `initializer/test-stage121.mjs`（`100755`，覆盖 AT1–AT6：面板必崩与 XSS/SVG/邮局锁、网关鉴权与同源矩阵、`allowlist`／`ws-gate`／`auth`／`render` 加固、`subcli` 防丢与播种预算、核心 UDS 身份与 MCP 门禁、架构红线与交付净度及封箱核验，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'121'` 紧排 `'120'` 之前，`stage121: 25`）。

- **阶段 120 收口：全局 `codinghub` CLI 与核心协作输出四层双语化（阶段 `120`，`v4.9.14-internal`，`T517`–`T519`，`I-240`）**：
  - **S1（`T517`）**：新建四层优先级双语词典 `cli/locales/en.json` 与 `cli/locales/zh.json`（键集合与 `{var}` 占位符集合完全对齐、零空值），全局 CLI 新增单次 `--lang` / `--language` 旗标与完全离线 `codinghub lang` 持久化子命令；生效语言按「本次旗标 → `CODINGHUB_LANG` → `cli.json` 持久化偏好 → 系统 POSIX Locale（回退英文）」四层解析，全部帮助、报错与结果文本按目标语言输出且零短名残留。
  - **S2（`T518`）**：新建零外部依赖共享解析模块 `scripts/cli-i18n.mjs` 与全局 CLI 同口径实现四层解析；内核 RPC 透传调用方语言（`caller.lang` → `ops-runner` 注入 `CODINGHUB_LANG`），台账读取参数错误、空信箱、计划任务收件人等报错与 `seat-env` / `mail-admin` 文本中英切换、JSON 字段与退出码不变；双语 `README.md` / `README.zh-CN.md` 同步补入 `--lang` 与 `codinghub lang` 说明（正式版本号仍为 `v4.9.1`）。
  - **S3（`T519`）**：新增聚合门禁 `initializer/test-stage120.mjs`（`100755`，覆盖 AT1–AT5：词典奇偶性与离线四层矩阵、语言持久化与非法参数拒止、全命令帮助/报错/结果文本双语实证、内核 RPC 语言端到端透传、架构红线与交付净度及封箱核验，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'120'` 紧排 `'119'` 之前，`stage120: 25`），并对齐历史测试 `test-stage105.mjs` / `test-stage106.mjs` / `test-stage098.mjs` 在英文宿主机下的双语兼容断言（不削弱原语义）。

- **阶段 119 收口：Pi 本机 OAuth 订阅供应商只读识别与一键公开发版脚本（阶段 `119`，`v4.9.13-internal`，`T514`–`T516`，`I-164` / `I-243`）**：
  - **S1（`T514`）**：只读识别 Pi 本机 OAuth 订阅供应商（`agent-panel/src/providers/pi.rs::read_pi_auth_oauth_providers_in` 仅认 OAuth 形状）；`agent-panel/src/api/profiles.rs` 全局响应中 OAuth 供应商与 API 卡限定模型合并，`agent-panel/src/api/system.rs` `rotate-capabilities` 在无卡时使用宿主 OAuth 入口、OAuth 模型可进入已存全局配置或在无全局配置时追加（`I-164`）。
  - **S2（`T515`）**：新增受控一键公开发版脚本 `initializer/publish-public.mjs`（默认 `--dry-run` 零写远端，显式 `--confirm-publish` 才在隔离临时 worktree 生成纯净公开提交、仅推公开分支至 `main` 与精确正式标签并经 GitHub Releases API 上传与回读校验，硬拒 `*-internal` 标签且全程脱敏不泄露凭据）；`initializer/package-release.mjs` 将该脚本排除出交付清单并在拆包终审中拒收（`I-243`）。
  - **S3（`T516`）**：新增聚合门禁 `initializer/test-stage119.mjs`（`100755`，覆盖 AT1–AT5 含 Rust OAuth 单测与零告警、隔离 `--dry-run`、本地裸远端与本地回环假 GitHub API 端到端发版上传及失败脱敏、打包禁入与交付净度，逐项 `[timing]` 且零 skip）、收敛阶段 115–118 的 `agent-panel` 专属封箱区间、登记 `initializer/fullrun.mjs`（`'119'` 紧排 `'118'` 之前，`stage119: 30`），并落盘轻量部署脚本 `work/runtime/deploy-119.sh` / `rollback-119.sh`（`--build-panel`）。

- **阶段 118 收口：计划任务离线收件人防孤儿与 `v4.9.1` 发版（阶段 `118`，`v4.9.1`，`T511`–`T513`，`I-242`）**：
  - **S1（`T511`）**：调度核心与 L3 RPC、HTTP/Ticker 投递前校验收件人席位，已撤席位任务落盘 `lastStatus: error` 并自动停用且绝不新建孤儿信箱；`toggle` 拒启已撤席位；邮局撤席全态队列一次直落 `dead/no_route`；面板「席位已撤」徽章与 `Seat removed` 双语词条。
  - **S2（`T512`）**：`initializer/package.json` 升级至 `4.9.1`，补齐 `## [4.9.1] - 2026-12-10` 发行节并同步双语 README 徽章与离线包名至 `v4.9.1`（`## [4.9.0]` 逐字节原样保留）。
  - **S3（`T513`）**：新增聚合门禁 `initializer/test-stage118.mjs`（`100755`，覆盖 AT1–AT5，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'118'` 紧排 `'117'` 之前，`stage118: 25`），并落盘轻量部署脚本 `work/runtime/deploy-118.sh` / `rollback-118.sh`。

- **阶段 117 收口：`subcli` worktree 动态端口、`.worktreeinclude` 与生命周期钩子、面板状态巡检与安全 GC（阶段 `117`，`v4.9.12-internal`，`T508`–`T510`，`D-056`）**：
  - **S1（`T508`）**：`scripts/subcli/worktree.mjs` 新增 `allocateFreePort()` 动态端口分配与 `meta.json` 的 `worktreePort` 落盘，`scripts/subcli/runner.mjs` 向子 CLI 与 `verify` 统一直注 `CODINGHUB_WORKTREE_PORT`；业务仓根 `.worktreeinclude` 仅拷贝被 `.gitignore` 忽略的存在路径并执行文件数/字节数安全预算与非法路径回滚，`commitWorktree` 恒剔除播种路径绝不进提交；`worktree_setup` / `worktree_teardown` 生命周期钩子贯通创建、丢弃、合并（含冲突绝不触发）、安全 GC 删除前执行与 `scripts/roster.mjs` 解析，只读任务钩子恒为 null。
  - **S2（`T509`）**：新建零同步子进程纯异步巡检器 `initializer/src/subcli-status.mjs`（软链跳过计体积、孤儿检测与 `protected` 标记），`initializer/src/server.mjs` 新增受鉴权 `GET /api/subcli/worktrees` 与面板一键安全 GC `POST /api/subcli/gc`（`watch` 角色 403、非法 `days` 400、绝不传 `--force` 保留未合并写任务）；`initializer/web/index.html` 新增 `subcliSection` 巡检卡片与 `initializer/web/i18n.js` 双语词条，`initializer/src/render.mjs` 往返渲染不丢钩子行。
  - **S3（`T510`）**：新增聚合门禁 `initializer/test-stage117.mjs`（`100755`，覆盖 AT1–AT6 含真实隔离 Git 仓 `createWorktree` + 假 CLI `_pane` 端到端端口透传、随机端口真实 `server.mjs` HTTP 鉴权与安全 GC 闭环、前端 DOM 与双语词条门禁，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'117'` 紧排 `'116'` 之前，`stage117: 30`），并落盘轻量部署脚本 `work/runtime/deploy-117.sh` / `rollback-117.sh`。

- **阶段 116 收口：`pi` `subcli` 只读联网扩展集成与优雅降级（阶段 `116`，`v4.9.11-internal`，`T505`–`T507`，`D-055` 第二批）**：
  - **S1（`T505`）**：在 `config/subcli-policy.toml` 的 `[adapters.pi]` 声明 `pi-web-access` 扩展与 5 只读网络工具白名单（`web_search` / `fetch_content` / `get_search_content` / `source_check` / `web_enable`、`network_retrieval_only = true`）；`scripts/subcli/policy.mjs` 增补扩展字段校验透传与零同步子进程纯函数 `resolvePiNetworkExtension`；`scripts/engines.mjs` 的 `buildSubcliArgv` 仅在 `pi + read + network=true` 且定位到已安装扩展时追加 `-e`、5 只读网络工具与 `PI_WEB_ACCESS_RETRIEVAL_ONLY=1`，未安装时优雅降级零报错，`write`/离线/旧调用绝不注入；同步对齐 `initializer/test-stage115.mjs` 隔离家目录断言。
  - **S2（`T506`）**：双语 `README.md` 与 `README.zh-CN.md` 同步补入 `config/subcli-policy.toml` 分级联网与 `pi install npm:pi-web-access` 可选只读联网指引。
  - **S3（`T507`）**：新增聚合门禁 `initializer/test-stage116.mjs`（`100755`，覆盖 AT1–AT6 含隔离 `mkdtemp` 扩展发现矩阵、假 `pi` runner 端到端闭环与双语文档净度，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'116'` 紧排 `'115'` 之前，`stage116: 20`），并落盘轻量部署脚本 `work/runtime/deploy-116.sh` / `rollback-116.sh`（`--skip-panel`）。

- **阶段 115 收口：`subcli` 单源能力策略、`tmp/` 辅助隔离层与离线 `codinghub -v/--version`（阶段 `115`，`v4.9.10-internal`，`T502`–`T504`，`D-055` / `I-239`）**：
  - **S1（`T502`）**：新建单源策略真身 `config/subcli-policy.toml` 与解析引擎 `scripts/subcli/policy.mjs`（零同步子进程、五目录只读白名单 `repo/ref/download/tmp/release`、禁用治理/剪贴板目录、按父级职位 × 任务角色分级联网及越权 `NETWORK_OVERRIDE_FORBIDDEN` fail-closed 拦截）；打通 `scripts/subcli/taskfile.mjs`（`network` 字段）、`scripts/subcli.mjs`（前置闸门 + `meta.json` 与 `adopt`/`resume` 继承）、`scripts/subcli/runner.mjs`（二次防绕过校验）与 `scripts/engines.mjs`（`opencode` `external_directory` 有序白名单与联网工具翻译、`omp` 只读联网追加 `web_search`、`pi` 保持零联网）。
  - **S2（`T503`）**：将 `tmp/` 辅助隔离层同步至 `initializer/templates/AGENTS.md.toolbox`、双副本 `codinghub-discipline/SKILL.md`、`initializer/src/scaffold.mjs`（`.gitignore` 含 `/tmp/`）、`initializer/package-release.mjs`（净度/打包拒收 `tmp/`）与 `initializer/test-install-uninstall.sh`；修复 `I-239`，在 `cli/chub.mjs` 新增完全离线可用的 `codinghub -v` / `--version` / `version`（支持 `--json`，顶层静态导入仍仅限 `node:*`）。
  - **S3（`T504`）**：新增聚合门禁 `initializer/test-stage115.mjs`（`100755`，覆盖 AT1–AT7，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'115'` 紧排 `'114'` 之前，`stage115: 25`），并落盘轻量部署脚本 `work/runtime/deploy-115.sh` / `rollback-115.sh`（`--skip-panel`）。

- **阶段 114 收口：`v4.9.0` 正式发版对齐、唤醒提示升级与全栈回归准备（阶段 `114`，`v4.9.0`，`T499`–`T501`）**：
  - **S1（`T499`）**：邮局唤醒提示全面升级为全称 `codinghub mail read`（零短别名残留），并清除 `agent-panel` 剩余 4 条 Rust `dead_code` 编译警告实现全目标零告警。
  - **S2（`T500`）**：`initializer/package.json` 版本号升级至 `4.9.0`；`CHANGELOG.md` 补齐 `v4.9.0` 正式发行节与阶段 114 内部记录；双语 `README.md` / `README.zh-CN.md` 同步更新至 `v4.9.0` 核心能力与命令体系；`initializer/test-stage083-s6-web.mjs` UI4 对齐阶段 106 去根 `scripts/` 副本契约。
  - **S3（`T501`）**：收敛历史阶段专属封箱区间，新增聚合门禁 `initializer/test-stage114.mjs` 并登记 `initializer/fullrun.mjs`，完成全栈回归实测并落盘带老脚本清退的 `work/runtime/deploy-114.sh` / `rollback-114.sh` 部署准备。

- **阶段 113 收口：计划任务调度器、内核 RPC / HTTP API、自动 Ticker、CLI 与配置面板双语 UI（阶段 `113`，`v4.9.9-internal`，`T496`–`T498`，`I-115`）**：
  - **S1（`T496`）**：新建零外部依赖的 L2 调度引擎 `core/l2/schedules.mjs`（支持 `once_at` / `once_delay` / `daily` / `weekly` / `monthly` 五种本地时区触发模式，含 2 月平闰年小月 31→28/29 钳位与 12 月跨年、非法日期溢出拒止、`work/runtime/schedules.json` `0600` 原子落盘、防并发重入与关机补跑防风暴）；`core/l3/methods.mjs` 新增 `schedule.list` / `schedule.upsert` / `schedule.delete` / `schedule.toggle` / `schedule.runNow` 五条声明式 RPC（全量接入 `assertNotInSubcliRpc` 护栏）；`initializer/src/server.mjs` 新增 5 条受鉴权 `/api/schedules*` HTTP API 与 `setupScheduleTicker()` 自动巡检（`CODINGHUB_SCHEDULE_TICK_MS` 可配、`0` 关闭、测试态缺省跳过、`shutdown` 清理）。
  - **S2（`T497`）**：`cli/chub.mjs` 新增全局全称 `codinghub schedule <list|add|enable|disable|run|delete>` 子命令与 5 种触发参数本地解析；`initializer/web/index.html` 与 `initializer/web/i18n.js` 新增项目配置面板独立「⏰ 计划任务（定时发信）」卡片、动态表单与完整中英双语词条，既有 `#pswitch` 与动态席位编排零回归。
  - **S3（`T498`）**：新增聚合门禁 `initializer/test-stage113.mjs`（`0755`，覆盖 AT1–AT5 全链路含真实 `createCoreRpcServer`、`codinghub schedule` CLI、随机端口 `server.mjs` HTTP 与短周期自动 Ticker 实测，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'113'` 紧排 `'111'` 之前，`stage113: 25`），并落盘轻量部署脚本 `work/runtime/deploy-113.sh` / `rollback-113.sh`（`--skip-panel`）。

- **阶段 112 收口：Pi 共存卡改模型实时落盘、全局配置严格按卡过滤与 `087-s11` 对齐（阶段 `112`，`v4.9.8-internal`，`T493`–`T495`，`I-236`–`I-238`）**：
  - **S1（`T493`）**：修复 `I-237`（`agent-panel/src/api/profiles.rs::update_profile` 放宽已挂载 Pi/OMP 共存 API 卡同步触发条件至 `api_key`/`base_url`/`model`/`provider_options` 任一变化，保存即自动同步 `~/.pi/agent/{auth,models}.json` 且绝不动 `settings.json`）与 `I-238`（Pi 全局运行配置 `GET`/`PUT`/`POST /refresh-models` 严格遵循生效卡片限定模型并按 `store → host → builtin → CLI` 逐源补齐缺失元数据，0 模型卡与未托管厂商保持兜底），并在 `agent-panel/src/api/mod.rs` 新增 3 组端到端 HTTP 集成测试。
  - **S2（`T494`）**：`RuntimeSettingsModal.tsx` 与 `modals.{zh-CN,en-US}.json` 在 Pi 全局配置模式增补双语提示条，引导在对应 API 卡片维护启用模型；修复 `I-236`（`initializer/test-stage087-s11.mjs` 断言对齐阶段 106 全称 `codinghub` 技能文案，恢复 `test-stage087.mjs` 9/9 全绿）。
  - **S3（`T495`）**：按 `C326`/`C369` 裁决收敛 `initializer/test-stage{103,105,106,108,109,110,111}.mjs` 的阶段专属封箱区间（永久封箱仍锁死至 `HEAD`），完成全量前端构建、`cargo test --all-targets` 与 `cargo build --release --offline --locked`，并落盘 `work/runtime/deploy-112.sh` / `rollback-112.sh`（`--build-panel`）。

- **阶段 111 收口：`subcli` 合并检查点与一键无损回滚（阶段 `111`，`v4.9.7-internal`，`T490`–`T492`，`D-030` / `D-054`）**：
  - **S1（`T490`）**：`scripts/subcli/worktree.mjs` 与 `scripts/subcli.mjs` 升级：`mergeJob` 合并前记录 `baseHead` 与分支并在成功后原子落盘 `checkpoint`；新增 `rollbackJob` 与 `codinghub subcli rollback <job> [--dry-run] [--message <m>] [--json]`（`--dry-run` 基于 `git merge-tree --write-tree` 零副作用冲突预检，正式回滚采用 `git revert --no-commit` + 双尾注提交，不破坏后续无关提交，遇冲突自动还原洁净主树），并将 `rolled_back` 纳入终态清理与写配额释放。
  - **S2（`T491`）**：`cli/chub.mjs`、`cli/mcp-server.mjs` 与双语 `README.md` / `README.zh-CN.md` 同步暴露 `rollback` 子命令与文档指引（MCP 三工具 schema 仍保持 `<= 3800` 字符）。
  - **S3（`T492`）**：新增聚合门禁 `initializer/test-stage111.mjs`（`0755`，覆盖 AT1–AT5 与 CLI/MCP 双轨 E2E，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'111'` 紧排 `'110'` 之前，`stage111: 25`），并落盘轻量部署脚本 `work/runtime/deploy-111.sh` / `rollback-111.sh`。

- **阶段 110 收口：新内核能力直读、协议版本握手与 `inotify` 预警收官（阶段 `110`，`v4.9.6-internal`，`T487`–`T489`，`D-054` / `G-034`）**：
  - **S1（`T487`）**：新建只读 L2 引擎能力目录 `core/l2/capabilities.mjs`（单源直读 `scripts/engines.json` 派生 8 家引擎运行时能力位）；`core/l1/herdr-client.mjs`、`core/l3/methods.mjs` 与 `scripts/watchdog.mjs` 改由能力位驱动 `watchIdleCorrection` 并移除硬编码引擎特判；`core/l3/rpc-server.mjs` 落地协议版本握手（响应统一附带 `v: 1`，不兼容版本返回 `PROTOCOL_UNSUPPORTED` / `exitCode: 3`），`core.health`、`cli/chub.mjs` 与 `cli/mcp-server.mjs` 同步暴露协议版本与引擎能力摘要。
  - **S2（`T488`）**：`install.sh` 新增只读 `fs.inotify.max_user_instances` 检查（`<= 128` 输出 `[WARN]` 与 `512` 调优建议，支持 `CODINGHUB_INOTIFY_LIMIT_FILE` 隔离测试），`README.md` 与 `README.zh-CN.md` 补齐 Linux 多 Agent `inotify` 调优指引；`scripts/protocol.mjs`、`scripts/send.mjs`、`scripts/mail.mjs` 及 `scripts/watchdog.mjs` 死信/未读告警提示收口为全称 `codinghub mail ...`，并同步更新 `initializer/test-install-uninstall.sh` 与 `initializer/test-stage079-mail.mjs`。
  - **S3（`T489`）**：新增聚合门禁 `initializer/test-stage110.mjs`（`0755`，覆盖 AT1–AT5，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'110'` 紧排 `'109'` 之前，`stage110: 25`），并落盘轻量部署脚本 `work/runtime/deploy-110.sh` / `rollback-110.sh`。

- **阶段 109 收口：极简三席 `codinghub mcp` 原生协议服务与配置生成（阶段 `109`，`v4.9.5-internal`，`T484`–`T486`，`D-054`）**：
  - **S1（`T484`）**：新建 `cli/mcp-server.mjs`（`0755`，零外部依赖、零同步子进程），在 stdin/stdout 提供 MCP JSON-RPC 2.0 原生协议服务，按席位只暴露 `codinghub_mail_read` / `codinghub_send` / `codinghub_subcli` 三工具（verifier 两工具、subcli 任务零工具），并内置 `agy` / `claude` / `codex` / `opencode` / `generic` 只读配置片段生成。
  - **S2（`T485`）**：`cli/chub.mjs` 新增 `mcp` / `mcp config` 入口（`--role` / `--engine` / `--command` / `--json`，help 零连接、非法参数退出 `2`），`install.sh` 与 `initializer/test-install-uninstall.sh` 对齐全局 `codinghub mcp` 安装与契约。
  - **S3（`T486`）**：新增 `initializer/test-stage109.mjs`（`0755`，覆盖 AT1–AT5，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'109'` 紧排 `'108'` 之前，`stage109: 25`），并落盘轻量部署脚本 `work/runtime/deploy-109.sh` / `rollback-109.sh`。

- **阶段 108 收口：事件驱动邮局秒推、L1 快照零 `hc` 子进程直读与 `core.health` `bridgeMetrics`（阶段 `108`，`v4.9.4-internal`，`T480`–`T483`）**：
  - **S1（`T480`）**：`core/l1/herdr-client.mjs` 新增多监听 `subscribe`、`raw` 增量保真与 `getHealth()`；新建 `core/l2/herdr-bridge.mjs`，以 40ms 防抖把 `status` / `turn` / `created` / `labels` / `missed` 事件秒推为邮局 tick，并提供零 `hc` 子进程的只读快照桥。
  - **S2（`T481`）**：`initializer/src/sessions.mjs` 新增 `registerHerdrSnapshotProvider`、`getSessionsHcMetrics` 与 `resetSessionsHcMetrics`，会话发现 / 标签读取 / 原生 id 反查优先直读 L1 快照，显式 `HC_BIN` 或断连时精准回退。
  - **S3（`T482`）**：`initializer/src/server.mjs` 的 `startCoreRpcService` 完成 herdr 客户端、sessions 快照提供者、邮局快照桥与事件秒推桥全链路接线，`shutdown` 统一解绑；`core/l3/{methods,rpc-server}.mjs` 在 `core.health` 暴露 8 字段 `bridgeMetrics`。
  - **S4（`T483`）**：新增 `initializer/test-stage108.mjs`（`0755`，覆盖 AT1–AT5，逐项 `[timing]` 且零 skip）、登记 `initializer/fullrun.mjs`（`'108'` 紧排 `'106'` 之前，`stage108: 25`），并落盘轻量部署脚本 `work/runtime/deploy-108.sh` / `rollback-108.sh`。

- **阶段 107 收口：`agy` 守望 `IsDaemon=true` 真闲置根治（阶段 `107`，`v4.9.3-internal`，`T479`，`G-036`）**：
  - **双入口提示补齐 `IsDaemon=true` 与 `WaitMsBeforeAsync=500`**：更新 `scripts/mail/channels/watch.mjs::buildRearmInstruction` 的 `agy` 分支与 `scripts/engines.mjs::AGY_WATCH_RESTART_PROMPT`，显式要求 `run_command` 传 `IsDaemon=true` 与 `WaitMsBeforeAsync=500`，使 `agy` 挂起一次性守望结束回合后原生发射 `OSC 7501 state=done`（`herdr-core` / Ovis 恢复真闲置，且 `NEWMAIL` 退出 `0` 仍毫秒级唤醒）。
  - **门禁断言与部署准备**：`initializer/test-stage092-ch-watch.mjs` 与 `initializer/test-stage094-s5.mjs` 增补 `IsDaemon=true` 断言；落盘轻量部署脚本 `work/runtime/deploy-107.sh` / `rollback-107.sh`。

- **阶段 106 收口：去项目 `scripts/` 副本、老项目安全清退与契约/Skill 全称 `codinghub` 化（阶段 `106`，`v4.9.2-internal`，`T475`–`T478`，`D-054` 1C 收官）**：
  - **S1（`T475`）**：`initializer/src/scaffold.mjs` 新项目不再复制 `<project>/scripts/` 副本，`validateTree` 与 `ensureTargetGitignore` 对齐 1C 布局，新增导出 `pruneLegacyScripts` 与 `codinghub-scaffold --sync --prune-scripts` 安全清退；`initializer/src/server.mjs` 的 `/api/save` 统一架构判据，`POST /api/sync` 透传 `pruneScripts` 与 `pruned` 结果。
  - **S2（`T476`）**：`AGENTS.md.toolbox`、4 份 Skill（`codinghub-discipline` 双副本一致，`leader` / `supervisor` / `verifier`）与双语 `README.md` / `README.zh-CN.md` 全面切换全局全称 `codinghub` 命令。
  - **S3（`T477`）**：5 份既有脚手架与安装测试（`test-stage079-package.mjs`、`test-stage084-s2.mjs`、`test-stage084-s3.mjs`、`test-stage100.mjs`、`test-install-uninstall.sh`）对齐 1C 布局与老项目兼容，并完成 `test-stage083-s8.mjs` 的 `Unreleased` 切片勘误。
  - **S4（`T478`）**：新增 `initializer/test-stage106.mjs`（`0755`）、登记 `initializer/fullrun.mjs`（`'106'` 紧排 `'105'` 之前，`stage106: 25`）、落盘轻量部署脚本 `work/runtime/deploy-106.sh` / `rollback-106.sh`。

- **阶段 105 收口：全量协作命令内核化、Paseo 式幂等回执、`ops.exec` 全局脚本桥与 `watchdog` 真忙闲接入（阶段 `105`，`v4.9.1-internal`，`T470`–`T474`，`D-054` 1B）**：
  - **S1 幂等回执、台账只读与传话内核（`T470`）**：新增 `core/l2/idempotency.mjs`（稳定递归载荷哈希、同键在途折叠、异载荷 `IDEMPOTENCY_CONFLICT`（exit 2）、TTL / 条目上限与原子落盘）、`core/l2/ledger-read.mjs`（九类台账、选择器与 `--latest` 语义对齐 `scripts/read.mjs`）与 `core/l2/send.mjs`（roster 寻址、权限与协议校验、邮局入队、在场提示与 `--wait` 异步轮询），全部只依赖 Node 内建模块与 L2 同层库。
  - **全局非阻塞运维脚本桥与 watchdog 真忙闲（`T471`）**：新增 `core/l2/ops-runner.mjs`，把 `subcli` / `rotate` / `revive` / `watchdog` / `watchdog-start` / `watchdog-stop` / `seat-env` / `mail-admin` 八项白名单 op 以异步 `spawn` 映射到全局 `repo/scripts/`，精确注入 `projectRoot` 与核实后的 `HC_TERMINAL_ID`、超时 SIGTERM→SIGKILL 收割且绝不泄漏服务端自身席位标识；`scripts/watchdog.mjs` 新增 `resolveEffectiveStateForWatchdog`，`working` 态叠加守望 / 在跑子任务探针，真 `idle_watching` 不再误发 120min 超时质询，`inquiry` / `stuck` 态切入 `idle_watching` 自动恢复 `normal`。
  - **L3 十个声明式 RPC 方法与 1B 元数据（`T472`）**：`core/l3/methods.mjs` 在既有六方法上扩容 `coord.nextId` / `mail.send` / `ledger.read` / `ops.exec`，统一参数校验、`subcli` 护栏与错误码映射；`core/l3/rpc-server.mjs` 透传 `spawnImpl` / `waitPollMs` / `sleepImpl`；`core.health` 新增 `scriptsDir` 与 `version: '1B'`。
  - **薄 CLI 全量 1B 协作命令与 `subcli attach`（`T473`）**：`cli/chub.mjs` 新增 `send`（`--next-id` / 结构化协议 / `--wait` / `--idempotency-key`）、`read`（九类台账 / 选择器 / `--latest`）、`mail list|recall|retry|requeue`、`subcli` / `rotate` / `revive` / `watchdog` / `seat-env` 透传与 `subcli attach` 本地异步 TTY 透传，按命令动态协商超时并保持零同步子进程。
  - **聚合门禁与轻量部署准备（`T474`）**：新增 `initializer/test-stage105.mjs`（`0755`，全程 `mkdtemp` 隔离 HOME / 项目注册表 / 假 `herdr-core` UDS / 临时 `codinghub-core.sock`，覆盖 AT1–AT6 全部契约点，逐项 `[timing]` 且零 skip）；`initializer/fullrun.mjs` 的 `STAGE_NUMBERS` 与 `STAGE_EST_SEC` 已登记阶段 `105`（紧排 `103` 之前，`stage105: 25`）；`work/runtime/deploy-105.sh` / `rollback-105.sh` 轻量部署准备落盘。

- **阶段 104 收口：CLI 主名扶正 `codinghub` 与短别名 `chub` 冲突防覆盖/防误删护栏（阶段 `104`，`v4.9.0-internal`，`T469`，`D-054` 修订）**：
  - **主命令实体扶正与帮助文案对齐**：`cli/chub.mjs` 保持路径与零业务依赖不变，`--help` 与错误提示主名改为 `codinghub`（标注短别名 `chub`）；`install.sh` 原子写入实体可执行包装 `$BIN_DIR/codinghub`（含 `# codinghub-managed` 标记），对 `$BIN_DIR/chub` 执行归属判别后再建 `chub -> codinghub` 软链（支持从阶段 103 无缝原地升级，遇第三方 `chub` 绝不覆盖并打印告警）。
  - **卸载防误删与安装/卸载专项测试**：`uninstall.sh` 直接移除 `$BIN_DIR/codinghub`，对 `$BIN_DIR/chub` 核验归属后方移除（第三方 `chub` 原样保留）；`initializer/test-install-uninstall.sh` 更新实体 `codinghub` + 软链 `chub` 断言并新增第三方 `chub` 防覆盖/防误删隔离专项校验；落盘合并部署脚本 `work/runtime/deploy-104.sh` / `rollback-104.sh`。

- **阶段 103 收口：分层内核（L1/L2/L3）、全局薄 CLI `chub` 与 UDS RPC 端到端打通（阶段 `103`，`v4.9.0-internal`，`T464`–`T468`，`D-054`）**：
  - **L1 herdr-core 长连接门面（S1 / `T464`）**：新增 `core/l1/herdr-client.mjs`，以 RPC 与事件订阅双 UDS 长连接维护终端快照，提供并发 RPC、`events.subscribe` 快照 + `created` / `status` / `turn` / `missed` 增量同步、断线指数退避自动重连、终端规整、只读守望 / subcli 探测与 `computeEffectiveState` 合成（`offline` / `blocked` / `error` / `idle` / `idle_watching` / `waiting_subcli` / `working` / `unknown`）。
  - **L2 自动项目 / 席位归属解析（S2 / `T465`）**：新增 `core/l2/resolver.mjs`，同步追溯 `/proc` 祖先链并以纯异步 `execFile` 探测 tmux `subcli` 上下文；按「显式项目根 > 终端 `hcTerm` / 祖先链精准反查 > `cwd` 最长目录前缀」解析项目与调用方席位，支持隔离注册表内多项目并行与重名消歧；`subcli` 环境内 `mail.read` 一律 `SUBCLI_FORBIDDEN`（exit 2）拒绝。
  - **L3 统一 UDS RPC 服务端与 6 个声明式方法（S3 / `T466` / `C329` 勘误）**：新增 `core/l3/methods.mjs` 与 `core/l3/rpc-server.mjs`，单行 NDJSON 一请求一响应，落地 `core.health` / `hc.list` / `hc.get` / `project.resolve` / `who.list` / `mail.read` 六个方法（权限 + 参数校验 + 处理器声明式收口），临时 socket 原子创建并强制 `0600`，陈旧 socket 探测清理；`initializer/src/server.mjs` 在端口绑定成功后挂载核心 RPC（`CODINGHUB_CORE_RPC=0` 可关、测试态未显式 `CODINGHUB_CORE_SOCK` 时温和跳过），`shutdown` 优雅停止；按 `C329` 勘误对齐测试态 herdr socket 与核心 socket 的隔离解析。
  - **全局薄 CLI `chub` 与打包 / 安装 / 卸载链路（S4 / `T467` / `C332`）**：新增 `cli/chub.mjs`（零业务逻辑、零同步子进程）提供 `status` / `resolve` / `who` / `hc ls` / `hc get` / `mail read` 与 `--help` / `--json` / `--project-root`；断线自动退避重试，`CODINGHUB_TEST=1` 且未设 `CODINGHUB_CORE_SOCK` 时立即 exit 3；`initializer/package-release.mjs` 将 `core/` 与 `cli/` 纳入交付清单与净度门禁，`install.sh` / `uninstall.sh` 部署并回收 `chub` 与 `codinghub` 软链，`initializer/test-install-uninstall.sh` 补齐安装 / 卸载断言；按 `C332` 对齐 `initializer/test-stage079-package.mjs` 的 Unreleased 切片口径。
  - **聚合门禁与轻量部署脚本（S5 / `T468`）**：新增 `initializer/test-stage103.mjs`（`0755`，全程 `mkdtemp` 隔离 HOME / 项目注册表 / 假 `herdr-core` UDS / 临时 `codinghub-core.sock`，覆盖 AT1–AT5 全部契约点，逐项 `[timing]` 且零 skip）；`initializer/fullrun.mjs` 的 `STAGE_NUMBERS` 与 `STAGE_EST_SEC` 已登记阶段 `103`（紧排 `100` 之前，`stage103: 20`）；`work/runtime/deploy-103.sh` / `rollback-103.sh` 轻量部署准备落盘。

- **阶段 100 收口：统一席位编排契约、0–3 supervisor 动态引擎、项目配置面板新 UI、测试对齐与轻量部署准备（阶段 `100`，`v4.8.0-internal`，`T454`–`T459`）**：
  - **契约、4 份 Skill、模板、`agents-md`、`watchdog` 与双语 README（S1 / `T454`）**：`AGENTS.md.toolbox` 与工作台根 `AGENTS.md` 统一为「1 位必选 `leader` + 0–3 位动态 `supervisor`（`supervisor` / `supervisor2` / `supervisor3`）+ 0–1 位可选 `verifier`」的单一席位编排，删除旧 S/M 双模式开关语义并保留 `mode: M` 兼容字段；`initializer/src/agents-md.mjs::deriveAgentsMd` 派生零 `D-###` 内部决策号；`codinghub-leader/SKILL.md` 新增 0-supervisor 独奏阵容 4 条自适应规则（明确禁加载 `codinghub-supervisor/SKILL.md`、直接派发写任务、自审自合亲测、自维护过程产物）；`codinghub-discipline` 模板与 `.agents` 真身逐字节一致；`watchdog.mjs` / `roster.mjs` 对新旧两版合同模板头注均零 `I-235` 误判；同步更新中英双语 README。
  - **后端统一引擎与缺省 `mode`（S2 / `T455`）**：`initializer/src/scaffold.mjs` 的 `buildPlan` / `applyPlan` / `validateTree` 与 `initializer/src/server.mjs` 的 `validateMembers` / `/api/save` 统一支持 0–3 位 supervisor 任意子集与 0–1 位 verifier，`<名字>` 写权限精确展开并自动补齐 `work/status/<名字>.md` 与 `work/handoffs/<名字>/`；缺省或缺失 `mode:` 的 roster 在 `watchdog` / `watchdog-start` / `server` / `rotate` 运行时均按 `'M'` 解释，旧显式 `mode: S` 保持兼容。
  - **项目配置面板新 UI 与 `i18n.js`（S3 / `T456`）**：`initializer/web/index.html` 移除旧 `#pswitch` / `#mS` / `#mM` / `switchMode` / `setMode` 模式开关，改为动态 0–3 位 supervisor 席位编排（0 位独奏提示、3 位上限提示、稀疏子集增删）与旧版 S 项目一键无损升级条；`initializer/web/i18n.js` 保留既有 `'切换模式'` 文案并补齐新增中英词条。
  - **前端 E2E 与静态测试对齐（S4 / `T457`）**：`initializer/test-stage083-s6-web.mjs` 与 `initializer/test-stage088-s18.mjs` 对齐统一动态席位编排，覆盖独奏、1S、2S、3S+1V 与旧 S 升级提示。
  - **6 份非 UI 测试对齐与 `C321` / `C324` 闭包下沉（S5 / `T458`）**：`test-install-uninstall.sh` / `test-stage079-package` / `test-stage083-s8` / `test-stage084-s2` / `test-stage085-s7` / `test-stage096-s2` 等 6 份非 UI 测试完成统一席位契约对齐；按 `C321` 将 `isContractClosed` / `isContractAssignedToSupervisor` 下沉至 `scripts/roster.mjs`、接通 `parseRoster(..., { defaultMode })` 并对齐 `test-stage083-s1.mjs` L608，按 `C324` 将 `isMemberPaused` 下沉至 `scripts/roster.mjs`，彻底断开 `server → flow → revive` 静态闭包。
  - **聚合门禁与轻量部署准备（S6 / `T459`）**：新增 `initializer/test-stage100.mjs`（`0755`，全程 `mkdtemp` 隔离 HOME / 项目注册表 / 伪 `hc` / 伪设备令牌，随机空闲端口真实起 `server.mjs`，覆盖 AT1–AT6 全部契约点，逐项 `[timing]` 且零 skip）；`initializer/fullrun.mjs` 的 `STAGE_NUMBERS` 与 `STAGE_EST_SEC` 已登记阶段 `100`（紧排 `099` 之前，`stage100: 25`）；`work/runtime/deploy-100.sh` / `rollback-100.sh` 轻量部署准备落盘。

- **阶段 099 收口：壳复用严格归属、宿主机 `agy` 单目录双凭据后端、看门狗契约对账与聚合门禁（阶段 `099`，`v4.7.21-internal`，`T450`–`T453`）**：
  - **壳复用严格归属与宿主机原生 `agy` JS/sh 双凭据后端及过期钥匙串缓存自清（S1 / `T450` / `I-233`、`I-234`、`G-035`）**：`scripts/revive.mjs::selectOwnedCorpseShell` 以「本席精确原壳优先 + 明确标签归属兜底」重写候选判定，硬拒绝非本席命名（含已撤编 `verifier` / 编外 `human` 空壳）与其他 `ovis.tab`，空名壳仅凭精确原地址或 `ovis.tab === role` / `codinghub.role` 才可复用，`healMember` 无本席原壳时经 `hc run` 新建壳绝不劫持他人终端；`scripts/agy-shim.sh` 在未切换副号且宿主 `~/.gemini/antigravity-cli/antigravity-oauth-token` 存在时仅导出 `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`（不改写 `DBUS_SESSION_BUS_ADDRESS`、不关闭自动更新）；`scripts/rotate.mjs` 新增 `hasHostAgyFileToken` / `AGY_HOST_FILE_TOKEN_ENV_PREFIX`，`rebuildAgyLaunchCommand` 与 `applyHostAccountEnvironment` 对宿主文件令牌走 `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` + 保留 DBus（`-u` 全部位于首个赋值前，相对与绝对路径一致覆盖）；`scripts/revive.mjs::maybeClearStaleAgyKeyringCache` 仅在钥匙串模式且标记存在、探测明确解锁时删除 `cache/antigravity-keyring-unavailable`；`initializer/test-stage079-scripts.mjs` 3 处真实宿主路径用例完成环境脱耦。
  - **看门狗契约对账与面板同源消警（S2 / `T451` / `I-235`）**：`scripts/watchdog.mjs` 新增 `isContractClosed` / `isContractAssignedToSupervisor`，已结案阶段（含 `## 四、验收结论` 实质结论）与多 supervisor 单轨阶段的未分配席位不再发送待开工对账；仅 `（待）` / `待验收。` / `TBD` / `暂无` 等占位仍视为未结案；`initializer/src/server.mjs::isReconcileAlertStillActive` 直接同源导入两判定，对已结案与未分配单轨提醒及时消警，对未结案双轨 / 通用未指名阶段（含无 `roster.md` 安全降级）保持活跃。
  - **`agent-panel` Rust 宿主机单目录双凭据后端（S3 / `T452` / `I-234`）**：`agent-panel/src/providers/antigravity.rs` 新增 `has_host_file_token` 并在 `build_account_env` 宿主默认分支按文件令牌存在性注入 `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`（保留 DBus 与自动更新）；`agent-panel/src/agy_usage.rs` 原样保留宿主文件令牌态额度查询环境；`agent-panel/src/api/instances.rs` 在宿主重启（`AgyRestartHomeMode::Host`）与 `preserved_agy_home == None` 默认恢复/重启路径均支持宿主机文件令牌双后端，并补齐 5 条临时目录解耦单测。
  - **聚合回归门禁与阶段级封箱收敛（S4 / `T453`）**：新增 `initializer/test-stage099.mjs`（0755，全程 `mkdtemp` 隔离 HOME / 项目注册表 / 伪 `hc` / 伪 `agy`，真实执行 `scripts/agy-shim.sh` 并以 `bash -c` 实跑启动前缀，覆盖 I-233 壳复用正反矩阵、I-234 + G-035 JS/sh 双端、I-235 纯函数与 `server.mjs` 消警矩阵、静态卫生 / 增量隐私 / `tests/testenv` 永久封箱 / `fullrun` 登记 / `CHANGELOG` 只增不改），逐项 `[timing]`（`suite: 'stage099'`）且零 skip；`initializer/fullrun.mjs` 已登记阶段 `099`（紧排 `098` 之前，`stage099: 20`）；按 `C315` 批复收敛 `test-stage098.mjs` / `test-stage097.mjs` 阶段级封箱上界，保持 `tests/testenv` 永久封箱。

- **席位环境持久化接线、独立 10 分钟巡查与回归门禁（阶段 `098`，`v4.7.20-internal`，`T449`）**：
  - **`ledger/roster.md` `## 席位环境` 解析 / 回写（`scripts/roster.mjs` / `scripts/seat-env.mjs`）**：共享解析内核新增 `seatEnvs` 透出（路径 `~` 缩写读取时统一展开），`renderSeatEnvSection` / `upsertRosterSeatEnv` 支持原子回写、幂等零写盘、离职成员自动清行、死壳 / 关机 / 探测失败保留既有有效记录；新增单文件 `scripts/seat-env.mjs`（`--project-root` / `--all`），按总台注册表仅同步在职非 human 席位，并校准活 `agy` 席位 `/proc` HOME 与 `codinghub.agy_home` 标签。
  - **`initializer` 接线（`initializer/src/render.mjs` / `project.mjs` / `scaffold.mjs` / `server.mjs`）**：`rosterMd(...)` 支持可选 `seatEnvs` 并在 `## subcli` 之后追加、空/未传时逐字节兼容；`readProject` 透出 `seatEnvs`，`/api/save` 重新渲染时保留未改席位并在落盘后尽力刷新，`/api/sync` 与初始化铺设自动携带 `scripts/seat-env.mjs`（`TOOLBOX_SCRIPT_FILES`）并在真实宿主落盘后尽力同步；`/_panel/` 反代的实例 `resume` / `restart` / `switch-profile` 成功（2xx）后 1500ms 合并触发一次全项目刷新（`/launch` 与 GET 绝不命中）；`server.listen` 回调内新增 `setupSeatEnvAuditScheduler()` 独立巡查（默认 `600_000ms`，`CODINGHUB_SEAT_ENV_AUDIT_INTERVAL_MS` 覆盖、下限 `5000ms`、`0` 关闭，防重入、`.unref?.()` 且 `shutdown` 清理）。
  - **复活 / 新生 / 回收接线（`scripts/revive.mjs` / `scripts/rotate.mjs` / `scripts/watchdog.mjs`）**：整机重启后 `healMember` / `recycleMember` 按 `## 席位环境` 精确还原 `agy` 副号 `HOME` + `AGY_SHIM_BYPASS=1` + `codinghub.agy_home` 标签（新建壳与壳复用双分支）及隔离 `claude` 实例 `bash '<instanceDir>/run-session.sh'` + `agent_panel.instance_dir` 标签，严格匹配 `engine` + `nativeId` 防止旧账串号；新生 / 复活 / 回收成功后同步刷新 `## 席位环境`。
  - **回归门禁**：新增 `initializer/test-stage098.mjs`（0755，全程 `mkdtemp` 隔离 HOME / 项目注册表 / 伪 `hc` / 伪 `/proc`，覆盖解析与原子回写、幂等零写盘、离职清行、死壳保底、7 类触发与 render 保留、整机重启 agy 副号与 claude 隔离实例还原、非在职终端零写入、10 分钟巡查与反代触发路径正反例、静态卫生与增量隐私扫描），逐项 `[timing]`（`suite: 'stage098'`）且零 skip；`initializer/fullrun.mjs` 已登记阶段 `098`（紧排 `097` 之前，`stage098: 20`）。

- **首机强制改密：默认初始密码先改密再入白名单、前端强制改密步骤与回归门禁（阶段 `097`，`v4.7.19-internal`，`T448`）**：
  - **首机鉴权状态机（`initializer/src/auth.mjs` / `initializer/src/server.mjs`）**：新增 `completeFirstDeviceBootstrapPassword(newPassword, authPath)` 纯函数，同步原子完成「更新 `passwordHash` + `isDefaultPassword=false` + `firstDeviceClaimed=true`」；`POST /_portal/api/auth/login-password` 在 `isFirstDeviceBootstrapAvailable() && v.isDefaultPassword === true` 时只签发短效 `ch_pw_ok` 并返回 `step: 'bootstrap_change_password_required'`，绝不调用 `markFirstDeviceClaimed()`、绝不入白名单、绝不签发 `ch_device`；管理员已 SSH 预先改密（`isDefaultPassword === false`）仍保持原一步直通 `step: 'done'`，非首机 / 存量安装完全保持原两步 Token 登录。
  - **强制改密接口 `POST /_portal/api/auth/bootstrap-complete`**：先校验 `ch_pw_ok`（缺失 / 过期 `401 password_step_required`），在 `readBody` 之前与之后各同步复检一次 `isFirstDeviceBootstrapAvailable()`（已被并发抢占或既有设备锁闭立即 `409 bootstrap_already_claimed`，改密与入白名单均不发生）；密码长度 `6..128` 且严禁仍为 `111111`（`400 invalid_password` / `400 default_password_forbidden`，失败不锁死 `firstDeviceClaimed` 允许重填）；合法后零 `await` 同步改密 + 入永久白名单 + 清除 `ch_pw_ok` + 签发 `ch_device` / `ch_ovis_device`，返回 `200 step: 'done'`。
  - **刷新态与前端弹窗（`initializer/web/portal.html` / `initializer/web/i18n.js`）**：`GET /_portal/api/auth/status` 未登录态新增 `bootstrapPasswordChangeRequired`（`pwStepPassed && firstBootstrapAvailable && state.isDefaultPassword`），刷新页面直接停留在强制改密框而不是回退或错进 Token 框；登录遮罩新增 `stepBootstrapPwBox`（新密码 + 确认新密码 + 可选设备名称 + 「保存新密码并加入永久白名单」）与 `submitBootstrapPasswordStep()`（前端同验 6..128 且非 `111111`；`401` 退回第一步，`409` 刷新状态切回标准两步，`200` 关闭遮罩并重载 iframe / `bootstrapAuth()`），首次登录提示文案改为准确描述「先改密再免配对码入白名单」，中英词典与 `showStep` / `applyPortalLanguage` 同步支持该步骤。
  - **回归门禁**：新增 `initializer/test-stage097.mjs`（0755，全程 `mkdtemp` 隔离 HOME / auth / devices / Ovis devices / 项目注册表与随机空闲端口真实 HTTP 实测：首机默认密码 → 强制改密 → 刷新态 → 401 / 409 / 400 矩阵 → 合法改密入白名单 → 旧密码失效 → 认领后 `409` 与第二台设备 `token_required` → 预先改密首机一步直通，外加静态卫生 / 增量隐私 / `git diff --check` / `tests/testenv` 与 `agent-panel` 零改动 / i18n 对齐 / `fullrun` 登记与 `CHANGELOG` 只增不改），逐项 `[timing]` 且零 skip；`initializer/fullrun.mjs` 的 `STAGE_NUMBERS` 与 `STAGE_EST_SEC` 已登记阶段 `097`（紧排 `096` 之前，`stage097: 15`）。

- **阶段 096 收口：面板 `agy` 重启保号、守望孤儿自愈、平台产物净度、双语 README 与聚合门禁（阶段 `096`，`v4.7.18-internal`）**：
  - **面板重启 `agy` 按原账号保号（S1 / `T442` / `I-231`）**：`agent-panel` 的 `restart_instance` 优先读取 `codinghub.agy_home` 标签（缺失时回落只读前台 `/proc/<fg_pid>/environ` 绝对 `HOME`），新增 `preserved_agy_home` / `apply_antigravity_restart_home_env` / `read_home_from_proc_environ` / `build_restart_shell_command_for_preserved_home` 三态保号链路：隔离副号显式唯一 `HOME=<原账号目录>` + `AGY_SHIM_BYPASS=1` + `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` + `DBUS_SESSION_BUS_ADDRESS=disabled:` + `AGY_CLI_DISABLE_AUTO_UPDATE=true`；宿主原生目录增补 `AGY_SHIM_BYPASS=1` 与可展开的 `DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus` 并剥除隔离/SSH 变量；无 `preserved_agy_home` 保持既有默认命令不变；原壳复用与终端重建双分支经 `sync_antigravity_preserved_home_label` 回写 `codinghub.agy_home`，补齐 4 条保号单测。
  - **守望孤儿自毁与接管（S1b / `T447` / `I-232`）**：`watch-once.mjs` 在父进程退出后 2 秒内自毁并清理 `watch.pid`、在 `watch.state.json` 记 `orphan_exit`；新守望识别活占位子进程挂着已退出父 `ppid` 的旧版孤儿并输出 `WATCH-TAKEOVER-ORPHAN` 接管布防，同活父重复启动仍保持 `WATCH-ALREADY-ARMED` 不叠塔；新增 `initializer/test-stage096-i232.mjs`，并复跑 `initializer/test-stage092-ch-watch.mjs` 回归。
  - **平台产物净度与打包门禁（S2 / `T443`）**：`codinghub-discipline` 拆分为「CodingHub 配合必需设定」与「推荐工程纪律与个人偏好」两板块，清理私有项目名 / 终端示例并统一 `agy --settings` 示例；`initializer/package-release.mjs` 新增 `auditDeliverablePurity`（开发入口 / 测试树、`tests/testenv` 依赖、个人家目录与私有标识、skill 双副本分叉四类 fail-closed 门禁），`AGENTS.md` 派生与 `scripts/engines.mjs` 示例同步去私有化；新增 `initializer/test-stage096-s2.mjs`。
  - **双语 README 对齐（S3 / `T444`）**：新增「Anti-Collision Mail Delivery / 邮局防撞车」专节，讲清 6 家官方硬通道优先 + PTY 兜底、`ws-gate` 代理层真锁、统一 10 秒邮件图标预告与暂存恢复闭环，并标注 `test-stage079` 五引擎输入框回归边界；平台矩阵补全 12 个平台的实机验证状态（`grok` / `muse` 明确未实测、无头 Linux 与代理出网待 098 验证），移除过时 `Mail Switcher` 路线图条目并修正全部本地相对链接。
  - **D-050 三席反馈精选沉淀建议（S4 / `T445`）**：只读梳理 088–095 三席默契与 skill 反馈归档，产出决策级建议稿（≤10 条跨项目通用候选规则，逐条区分必需配合设定与推荐工程偏好并附落地预览），本阶段零改动三份 M 角色 skill 模板，交由 human 审定后再择机落盘。
  - **聚合门禁（S5 / `T446`）**：新增 `initializer/test-stage096.mjs`（静态卫生 / 增量隐私扫描 / CHANGELOG 只增不改 / 可执行位 / `fullrun` 登记与 `--plan-v1` / `tests/testenv` 与三份 M skill 模板封箱 / S1 源码与新增单测锚点 / S1b 与 S2 子套件实跑聚合 / S3 双语 README 锚点与零坏相对链接），逐项 `[timing]`、全程 `mkdtemp` 沙箱且零 skip；`initializer/fullrun.mjs` 的 `STAGE_NUMBERS` 与 `STAGE_EST_SEC` 已登记阶段 `096`（`stage096: 25`）。
  - **8 条通用 Skill 规则落盘（C309 补记）**：经 human 批复将 S4 建议清单中的 8 条跨项目通用规则（`P-01`–`P-07` + `P-09`；`P-08` 暂缓）落盘至 `codinghub-leader`、`codinghub-supervisor` 与 `codinghub-discipline` 双副本（逐字节一致，零私有词），并将 `test-stage096.mjs` 的 M 角色 skill 封箱检查锚定至阶段 096 原始提交段 `96abcb5..0342358`。
- **阶段 095 十项收口：协调编号原子领号、`agy` 模型 / 输入框 / 环境对齐、面板 Pi 会话级联清理、测试态设置守卫、原始日志跳过宽匹配、临时目录零残留与聚合门禁（阶段 `095`，`v4.7.17-internal`）**：
  - **协调编号原子领号（S1 / `T432` / `I-225`）**：`scripts/protocol.mjs` 与 `scripts/send.mjs` 协调编号改为 `O_EXCL` 原子领取并补齐可见占位 `C###-.reserved`、跨角色归属护栏（`.coord-claims/C###.json`）、锁释放 inode 校验与 `test-guard` 接入，防并发重号与跨角色抢占；新增 `initializer/test-stage095-s1.mjs`。
  - **`agy` 模型覆写走 `--settings`（S2 / `T433` / `I-223` 分支 1）**：`agy` 模型与思考档位统一经 `--settings '{"model":"..."}'` 传入，`agent-panel`、`scripts/engines.mjs`、`scripts/rotate.mjs` 与 `tests/testenv/engines.mjs` 全链路对齐，绝不单独传 `--effort`；新增 `initializer/test-stage095-s2.mjs`。
  - **`agy` 输入框后台任务行识别（S3 / `T434` / `I-217`）**：`scripts/input/lib.mjs` / `scripts/pty-lock.mjs` 识别输入框下边界之后的后台任务行（状态符 + 时间戳 + 终态），不再把任务块吞进正文；未知行仍 fail-closed；新增 `initializer/test-stage095-s3.mjs`。
  - **`agy` 宿主 / 隔离环境对齐（S4 / `T435` / `I-114` + `I-188`）**：启动前缀与 SSH 会话变量剥离对齐，GNU `env -u` 全部前置到首个 `NAME=VALUE` 之前；`agent-panel` 的 `STRIP_ENV_KEYS`、`append_antigravity_host_default_ssh_strip` 与 `agy_usage.rs::agy_child_env` 在宿主默认态同步剥除 `AGY_CLI_DISABLE_AUTO_UPDATE` / `SSH_*`；新增 `initializer/test-stage095-s4.mjs`。
  - **面板 Pi 会话级联清理（S5 / `T436` / `I-146`）**：`agent-panel` 的 `sessions.rs::delete_pi_session` 级联删除同名伴随目录与归属 `subagent-artifacts/`，软链与越界 stem 一律拒绝，并补齐 4 条 `delete_pi_session_*` 单测。
  - **测试卡设置文件并发守卫（S6 / `T437` / `I-228`）**：`tests/testenv` 为测试卡设置文件建立同 HOME 并发基准（短持锁 + 原始字节 + 活体退出还原），宿主默认设置变化只报告不盲目覆盖；`selftest.mjs` 扩至 8/8。
  - **原始日志跳过宽匹配（S7 / `T438` / `I-229`）**：`initializer/fullrun.mjs::parseRawLogSkips` 宽匹配项目符号 / 全角括号 / `N SKIP` 形态，真实漏计与零跳过双向覆盖；新增 `initializer/test-stage095-s7.mjs`。
  - **宿主 Claude 设置变动审计闭环（S8 / `T439` / `I-230`）**：完成 094 R2 全量窗口 `~/.claude/settings.json` 变动来源动静双证审计（全仓静态普查 0 处未隔离写入、只读隔离复证全绿、时间窗交叉归因确证系并发在用会话所致，已由 S6 `I-228` 宿主不盲还原消除风险）。
  - **临时目录零残留与 G5 软链（S9 / `T440` / `I-193` + `I-200`）**：`test-stage080-window.mjs` / `test-stage085-s4.mjs` 补齐退出钩子清理，正常与中途失败路径均零残留；`test-stage053.mjs` G5 对 worktree 播种 `node_modules` 软链改用 `lstat` 跳过，隐私反向断言不放松，`.gitignore` 兼容软链；新增 `initializer/test-stage095-s9.mjs`。
  - **聚合门禁（S10 / `T441`）**：新增 `initializer/test-stage095.mjs`（静态卫生 / 增量隐私扫描 / CHANGELOG / 可执行位 / `fullrun` 登记与 `--plan-v1` / 发布选择器与 4 份平台 skill 模板零差 / S1–S4、`testenv`、S7、S9 子套件聚合 / Rust 源码锚点），逐项 `[timing]`、全程 `mkdtemp` 沙箱且零 skip；`initializer/fullrun.mjs` 的 `STAGE_NUMBERS` 与 `STAGE_EST_SEC` 已登记阶段 `095`（`stage095: 90`），`test-stage094.mjs` 的顺序断言同步改为相对位次。
- **统一测试环境落地、项目根只认配置与 `agy` 重启自动布防（阶段 `094`，`v4.7.16-internal`）**：
  - **项目根只认配置（S1 / `T423`）**：`scripts/roster.mjs::findProjectRoot` 删除逐级向上爬找 `ledger/roster.md` 的隐式发现，只认显式 `--project-root` / `CODINGHUB_PROJECT_ROOT`、部署目录（`scripts/` / `~/.local/share/codinghub/scripts/`）精确命中注册表、以及 `mail.mjs` 的精确 cwd 命中注册表；同步对齐 15 处调用方与 `who.mjs` / `read.mjs` 的报错路径，未注册目录一律提示显式根；新增 `initializer/test-stage094-s1.mjs`。
  - **测试态拒写真实项目（S2 / `T424`）**：新增零依赖、零引擎名字面量的 `scripts/test-guard.mjs`，统一判定 `CODINGHUB_TEST=1` 下对真实注册项目根与真实注册表（含伴生 `.lock` / `.tmp-*` / `.seed-*`）的写入，12 处生产写文件全部接入 `assertWritableRoot` / `assertWritableRegistry`；`scripts/engines.mjs::buildSubcliEnv` 为 `role === 'write'` 的子代理注入 `CODINGHUB_TEST=1`；新增 `initializer/test-stage094-s2.mjs`。
  - **统一测试入口与 `bwrap` 只读外层（S3 / `T425`）**：新增 `tests/testenv/{lib,sandbox,run,selftest}.mjs` 与 `README.md`，形成「临时项目骨架 → 隔离 env → 测前快照 → `bwrap` 只读外层 → 测后哈希核对与自动清零」5 步闭环，支持 `--panel` 回环面板、`--rw-bind` 例外与 `--json` 汇总。
  - **完整副本隔离与七引擎测试接入（S4 / S4a / `T426`）**：`agent-panel` 支持 `test-full-copy` 完整实体副本隔离（`providers/{mod,antigravity,claude,codex}.rs` + `account_dirs.rs` + `api/instances.rs`），新增 `main.rs --no-startup-tasks` 启动开关；新增 `tests/testenv/engines.mjs`（按 profile ID 取卡、零凭据复制、`kimi-test-dir` 独立测试目录且绝不回退默认目录）。
  - **`agy` 重启模型识别与自动布防守望（S5 / `T427` / `I-223` / `I-224`）**：`engines.mjs --mail-inject` 为项目内 `agy` 输出 `restartArgv`（`-i` 幂等挂起 `watch-once.mjs`），由 `revive.mjs::healMember` 与 `agent-panel` `restart_instance` 统一消费（`launch_instance` 不变）；`engines.mjs::extractAgyScreenModelEffort` 补齐 `agy 1.5.25` 屏底状态栏（`auto · <模型> · <档位>`）识别，消除重启回落默认模型；新增 `initializer/test-stage094-s5.mjs`。
  - **全量驱动接入统一测试入口（S6 / `T428`）**：`initializer/fullrun.mjs` 全部测试泳道改经 `tests/testenv/run.mjs` 运行，Phase 0 构建保持直跑，093 工作台哈希哨兵继续作为第二道防线；按 `I-227` / `C289` 三份平台 skill 模板不写入开发态测试入口条款。
  - **边角缺陷修复（S8a / S8b / `T430`）**：`initializer/test-stage094-s8a.mjs` 聚合面板与 subcli 配置侧回归（`I-213` / `I-204` / `I-214` / `I-173`），`agent-panel` 源码侧补齐运行中零拷贝账号归属与同目录多开定位（`I-181` / `I-172`）：
    - `I-213`：`agent-panel` OMP `agent.db` 存在时仅读取 `agent.db` + `models.yml`（缺失才回退 `auth.json`）。
    - `I-204`：`agy` 面板模型选单 3 个 Orchestrator 合并为单条 `gemini-pro-orchestrator` / `Orchestrator`（落盘 `"Orchestrator (Carbon)"` 并兼容旧 3 项）。
    - `I-214`：项目配置面板 subcli `omp` 模型支持动态下拉（`<datalist>`）与手填。
    - `I-173`：`OpenCode-live` 本机档案复用同库 Go API 档案展示实时 Go 额度。
    - `I-181`：`agent-panel` `sessions.rs` + `api/instances.rs` 支持运行中零拷贝终端经 `/proc/<pid>/environ` 反查账号卡，以及历史 `agy` 会话经账号自有非软链 `log/` 反查最后使用账号。
    - `I-172`：`sessions.rs` 为 `claude` / `kimi` / `zcode` / `pi` 补齐终端整棵进程树与文件句柄精确匹配，消除同目录多开串台。
  - **聚合门禁（S7 / `T429`）**：新增 `initializer/test-stage094.mjs`（AT1 静态 / `git diff --check` / 增量隐私扫描 / CHANGELOG / 0755 / `fullrun` 登记与 `--plan-v1` / `scripts/test-guard.mjs` 零引擎名 / `C289` skill 模板零差，S1–S5 与 S8a 子套件聚合，S4 / S5 / S8b 源码静态锚点），全程 `mkdtemp` 沙箱、逐项 `[timing]` 且零 skip；`initializer/fullrun.mjs` 的 `STAGE_NUMBERS` 与 `STAGE_EST_SEC` 已登记阶段 `094`。
- **邮局首报去重、引擎重试窗口、六家 pty 兜底、在位 `/new` 后置核验与会话换新静默收口（阶段 `093`，`v4.7.15-internal`）**：
  - **首报去重与重试窗口（S1 / `I-143`）**：`markLettersNotified` 只在首次通知（`firstNotify`）写一行 `notified` 审计，重复通知仅递增 `notificationCount`；生产 `runCourierTick` 与 `deliverSystemNow` 的重试等待改为按信件实际目标引擎的 `[engine.mail] retryWaitMs` 门控，`MAIL_RETRY_INTERVAL_MS` 仅作最高优先级覆盖；未到窗口保持 `retry_wait`，满窗立即重新尝试。
  - **六家 `pty` 第三兜底与 `slashProbe` 门控（S1）**：`claude` / `codex` / `agy` / `pi` / `omp` / `opencode` 的 `channels` 末尾统一补 `pty`，`ackTimeoutMs` 提至 `15000`（适配真实 `hc keys enter`），`dispatch.mjs` 只在真正走到声明 `slashProbe` 的通道时执行一次空框探针，前序通道 `queued` 时零多余 `hc read`。
  - **在位 `/new` 后置观测（S2 / `C255`）**：`codex` 声明 `rotate.effortObservable = true`（其余引擎 `false`）；`executeInPlaceNewRotate` 在 `expectedModel` 非空却读不出新会话模型时返回 `model_unverified_after_new`，可观测引擎的 `expectedEffort` 读不出时返回 `effort_unverified_after_new`，均 `fallback: true` 且零 roster / 注册表回写；`expectedModel` 为空保持既有放行路径。
  - **面板重启注入与自动寻根（S2 / `C258` 前置）**：`agent-panel` 的 `restart_instance` 接入邮局通道注入，新增 `panel_mail_inject_engine_id`（`Antigravity -> agy`）与六引擎重启注入单测；`engines.mjs::resolveMailInjectContext` 在缺 `--project-root` 时从 `--cwd` 上溯 `ledger/roster.md` 定位项目根，并把 `hcTerm`（如 `t1dv -> supervisor2`、`t5w -> leader`）映射为成员名，使 `CODINGHUB_EXT_INBOX_DIR` / `CODINGHUB_WATCH_DIR` 与投递员同根，非项目目录仍回退 `$XDG_RUNTIME_DIR`。
  - **并发短窗等待（S2 / `C258`）**：`deliverSystemNow` 遇到未过期的 `lastNotifyAttemptAt` 且带存活 `attemptInFlight`（或 `state = sending`）的信件时，按在途等待另一路写入 `notifiedAt` 后直接返回 `ok: true`；无在途锁 / PID 的纯重试窗仍零等待返回 `retry_wait`。
  - **21 键兼容与结构化去重（S2 / `D1-a` / `C085-D1`）**：普通 `enqueueMail` 精确保持 21 键；同文普通旧信与 `urgent` / `sessionScoped` 同引擎入队命中去重并静默补齐缺失标记；仅双方非空 `boundNativeId` 不同时跨会话不命中去重。
  - **`urgent` 旁路与会话换新静默作废（S2 / `C261` / `C263`–`C266` / `C268`）**：`urgent: true` 系统信在 `notified_unread` / `rotating` 窗口经 `filterGateBatch` 立即独立投出，旧已通知信 `notifiedAt` 与普通搭车信不动；`resetSeatNotificationsOnSessionChange` 只按 `sessionScoped` / `boundNativeId` / `beforeMs` 把旧会话作用域信静默移入 `dead/`（`deadReason: superseded_by_rotate`、记录新旧原生会话 id、仅 1 行 `dead` 日志、零 `fallback.log` / leader `mail_dead`），绑定新会话的信与切后接棒首句完整保留，切前普通旧信 `notifiedAt` 与 `notified_unread` hold 一并清零；`cancelSessionScoped: false`（revive 口径）仅清旧通知身份；`sendAutoRotateShout` 的 auto 写作指令带 `sessionScoped: true` + `boundNativeId` + `urgent: true`，`send.mjs` 三旗标仅放行 watchdog / human。
  - **opencode 忙投与 021 夹具收口（S3）**：补齐 `opencode` 忙投实证与 `test-stage021` 夹具 / D3 断言适配 `superseded_by_rotate`，消除竞态且不改变既有等待预算。
  - **重启与复活运行时模型继承（R1-1）**：`agent-panel` `restart_instance` 与 `scripts/revive.mjs` 在停止旧进程前统一经 `engines.mjs::resolveResumeRuntimeConfig`（同源 `extractSessionRuntimeConfig`，支持读屏 / transcript / 配置）提取当前模型与思考档位，经 `applyResumeRuntimeToTokens` 注入续接命令；覆盖 `claude` / `codex` / `agy` / `pi` / `omp` / `kimi` / `opencode` 7 家引擎（含 `agy` `"Display (Effort)"` 与 `omp` C220 `OmpConfigGuard` / 快照逐字节与权限还原）；不可读时记录原因并按原样续接。
  - **S 模式未读提醒入邮局（R1-2）**：`scripts/watchdog.mjs` `S_MODE_MAIL_ALERT_CODES` 纳入 `reconcile`，对非 `human` 收件方在记账本外同时入邮局生成 `urgent: true, system: true` 提醒信（穿透 `notified_unread`），`human` 仍仅走账本。
  - **I-222 止血护栏（C278）**：`scripts/watchdog.mjs` 新增 `IS_WATCHDOG_CLI` 精确导入守卫，模块导入态零 tick / 零账本 / 零 `assertNotInSubcli`，`checkUnreadMailAlerts` 经 `createSendTyped({ root, isSMode })` 自洽；`initializer/fullrun.mjs` 工作台哨兵仅比对真实 `ledger/roster.md` 与真实注册表 `~/.config/codinghub/projects.json` 的前后哈希（移除看门狗账本守望误报）；`initializer/test-mode.mjs` 统一设置 `CODINGHUB_TEST=1`；`scripts/subcli/roles/write.md` 新增禁删 `CODINGHUB_SUBCLI_JOB` / `CODINGHUB_TEST` / `CODINGHUB_SUBCLI_PROC_ROOT` 与隔离 `--project-root` / `CODINGHUB_PROJECTS_FILE` 护栏条款。
  - **聚合门禁**：新增 `initializer/test-stage093.mjs`（AT1 静态 / 隐私 / CHANGELOG / `fullrun` 登记，S1 首报与重试，S2 能力矩阵 / 注入寻根 / 并发等待 / 结构化标记与静默收口，R1-1 七引擎重启/复活保留模型与档位 + `OmpConfigGuard` 快照还原，R1-2 S 模式 `reconcile` 入邮局，C278 / I-222 模块导入守卫与工作台哨兵止血单测），全程 `mkdtemp` 沙箱、逐项 `[timing]` 且零 skip；`initializer/fullrun.mjs` 的 `STAGE_NUMBERS` 与 `STAGE_EST_SEC` 已登记阶段 `093`。
- **邮局三层重构、统一锁屏投递与九通道插件、共用底座收口、会话内 `/new` 重生（阶段 `092`）**：
  - **邮局分层与九通道插件（S1 / S2 / S3）**：`courier.mjs` 收薄为 ≤150 行入口（98 个导出零缺失），框架层拆至 `scripts/mail/{constants,flow}.mjs` 与 `scripts/mail/steps/*.mjs`，投递行为全部由 `[engine.mail]` 与通道 `meta` 驱动且核心/步骤层零引擎名字面量；`scripts/mail/channels/` 新增 `claude-socket` / `claude-stop-hook` / `codex-app-server` / `watch` / `ext-inbox` / `opencode-http` / `opencode-plugin` / `editor` / `pty` 九个插件，统一 `meta` / `probe` / `deliver`（`queued` / `rejected` / `unknown`）/ `inject`（`panel` / `revive` / `rotate`）契约与严格参数表校验；`validate-agents` 对越界、类型错、未知键与引用 `support = "no"` 通道一律 fail-closed。
  - **统一锁屏投递循环与信件上层（S3 / AT4）**：`deliverWithUnifiedLock` 整轮只挂一次窗格锁，第一道 `rejected` 立刻转第二道、`unknown` 在 `ackTimeoutMs` 内等回执、两道失败才解锁回队并按轮次连续 3 轮进卡信，首道 `queued` 后清理 `claude-stop-hook` 信筒副本防双投；新增 `/` 空框探针（不回车 + 退格复原）、I-208 去掉封数的「你有新信」通知（读屏新旧文案均识别）、D-048 等读搭车 / 读空复位 / 读信并发新信 `kickMail` 不漏投 / `watch` 通道读信即续挂、已送达未读满 30 分钟（`MAIL_UNREAD_ALERT_MS` 活参数）看门狗提醒收件人 + human + M 模式 leader 且同一窗口只提醒一次。
  - **三条启动路径注入与配置化席位（S6 / S7 / S8 / I-215 / I-216）**：`assembleMailChannelInject` 统一为面板 / 复活 / 重生三条启动路径装配通道注入，`engines.mjs` 作为单源驱动面板启动；开源三家席位配置化（I-215）移除白名单写死引擎名，Stop 钩子 shim 置顶修复（I-216）。
  - **共用底座（AT7）**：I-191 投递前 herdr 身份初判（未注册 agent → `agent_absent`、异种引擎 → `agent_mismatch`、匹配放行）接入 `checkGate` 与硬通道；I-125 `lifecycle=rotating` 期间浏览器 / Ovis 原生 App 输入由 `ws-gate` 拒收并返回 `code: rotating`，结束后补发 `input-ready` 恢复，邮局 `setPhase` 与重生锁正交且 `rotating_blocked` 照旧放开；I-206 多进程协调编号 `O_EXCL` 原子领取并发零重号；subcli 429 拆分 `rate_limit` 与硬性 `quota`，按 `rate_limit_wait_seconds`（缺省 180 秒，`CODINGHUB_SUBCLI_RATE_LIMIT_WAIT_MS` 可覆写）自动等待重派一次，仍失败才按 `quota_exhausted` 结束。
  - **会话内重生（S5 / AT8 / I-209 / I-210）**：`[engine.rotate]` 活参数驱动 `/new`，7 家引擎运行时配置严格按「显式 > 会话记录 > 设置文件 > 旧 `fgArgv`」只读提取，非法档位经 `validateEngineEffort` 丢弃；agy 以带档位显示名的 `--model` 表达思考档位（绝不传 `--effort`），omp 构建/剥离模型参数严格对称，opencode 不传无效 CLI model flag；`captureOmpConfigSnapshot` / `restoreOmpConfigSnapshot` / `withOmpConfigGuard` 在 omp 启动前后逐字节还原用户 `config.yml`（SHA-256 与原权限一致），不落盘改写默认模型；`evaluateInPlaceNewEligibility` 覆盖 `cwd_changed` / `inject_changed` / `cli_upgraded` / `tui_unresponsive` / `engine_changed` 等回退条件，`executeInPlaceNewRotate` 在 claude / codex / agy / kimi 成功并把新原生会话 id 写回 roster 与总台注册表，pi `/new` 后自动补投 `/thinking <档位>`，任何失败 / 超时回退「退出再启动」。
  - **聚合门禁**：新增 `initializer/test-stage092.mjs`（AT1 静态与隐私、AT3 通道与 9 份子套件聚合、AT4 统一锁屏 / D-048 / I-208、AT7 共用底座、AT8 重生；全程 mkdtemp 沙箱、`[timing]` 逐项记录、零 skip），并同步 `CHANGELOG`。
- **全量提速与并行全量驱动（阶段 `091`）**：
  - **逐项计时埋点（S1）**：13 个历史测试套件（`021` / `042` / `043` / `045` / `048` / `053` / `056` / `060` / `068` / `077` / `078` / `081` / `085`）补齐 `[timing]` 机器可读输出，逐项记录 `suite` / `check` / `ms` / `status`。
  - **重复构建与子套件去重（S2）**：`test-stage084.mjs` 不再跑 `test:panel`、`test-stage085.mjs` 不再跑 `test-install-uninstall.sh`、`test-stage086.mjs` 不再跑 `test-stage079-server.mjs` / `test:panel` / web 构建、`test-stage087.mjs` 不再跑 `test-stage082-s2.mjs`、`test-stage088.mjs` 不再跑 `test:panel` / `cargo build` / web 构建 / `test-install-uninstall.sh` / `test-stage079-package.mjs`（并校验自身可执行位）、`test-stage090.mjs` 只保留 `web/dist/index.html` 存在断言；对应覆盖由 `test-stage079.mjs`、`test-stage082.mjs` 与全量的 `web_pre` / `build` / `install` / `panel` 唯一执行。
  - **并行全量驱动 `initializer/fullrun.mjs`（S3）**：串行 Phase 0（`web_pre` → `build`，带 `web/dist` 与面板二进制新鲜度后置断言）加亲和感知 LPT 泳道（`--lanes N` / `--serial` / `--quick`），逐项日志、`timings.jsonl`（`kind=item` / `kind=check`）与 `summary.txt`，任一非零项或任一 `[timing]` 为 `skip` / `fail`（`check_skips` 非零即败）即整轮失败；独占锁冲突打印 `LOCK_BUSY` 并退出 `2`，单项超时 `SIGKILL` 进程组记 `rc=124`，结束时清理由 `_SHIM_BYPASS` 注入的子进程环境。
  - **AT6 冻结基线改写（S4）**：`test-stage088-s15.mjs` / `test-stage088-s16.mjs` 移除 `880f2fc` / `96485ac` / `git show` 冻结提交断言，改为确定性与结构化不变量校验。
  - **平台 skill 测试模型与凭据目录隔离（S6）**：`codinghub-discipline` 与 `.agents` 真身同步新增测试 / 探针会话「最便宜模型 + 低思考档」启动示例（`haiku`、`gpt-6-luna`、`Gemini 4 Hydrogen (Low)`）与起后读屏核对要求，并新增「鉴权凭据不得放进项目目录」硬规则；`codinghub-leader` / `codinghub-supervisor` 补齐合同与任务卡护栏及实测记录抽查。
  - **聚合门禁（S5）**：新增 `initializer/test-stage091.mjs`（S1 埋点、S2 去重与规范唯一执行、S3 `fullrun.mjs` 自检含锁冲突负例、S4 AT6、S6 skill 模板，以及只扫 `d9a7dc0..HEAD` 与工作树新增行的 AT1 卫生隐私门禁，零写仓库、零触发 Phase 0）。
- **OMP 只读分组重做与 agy 窄窗占位识别收口（`D-046` · `I-205` · `I-199` · `C194` · 阶段 `090`）**：
  - **OMP 只读刷新与宿主直启（`D-046` · `I-205` · S1 / S2）**：新增 `GET /api/v1/agents/omp/providers` 聚合只读接口（`agent.db` 只读打开、`models.yml` / `auth.json` / `config.yml` 行级扫描，绝不回传凭据列、密钥字段或宿主绝对路径）；`POST /api/v1/instances/launch` 对 OMP 免 `profileId` 走宿主 `~/.omp/agent/` 直启，复用原多开 `exec` + `env -u` 启动链路与 `agent_panel.managed/agent` 标签；`ProfilesPage` / `OverviewPage` 重做 OMP 专属只读分组（provider 卡片无启用/设为默认/使用中/单卡多开，分组级唯一「多开」+「刷新」），`LaunchInstanceModal` 显示宿主鉴权来源说明并允许 0 DB Profile 直接提交；接入官方 `oh-my-pi` `packages/collab-web/public/favicon.svg`（commit `8079c28c3803d6c5de5378ca884c9d178680f55c`，MIT）并同步 `NOTICE` 声明；AT3 核对 Pi `api_key` 卡保留「接入 Pi」实义入口、不出现「启用(设为默认)」。
  - **agy 窄窗截断占位与 Ctrl+G 安全门（`I-199` · `C194` · S3）**：`scripts/input/lib.mjs` 支持按配置 `truncatedCandidates` 识别 40 / 50 / 60 / 62 / 80 列尾部 `...` / `…` 截断的 agy 模式占位符，并保持真实 human 草稿不误判；补齐 agy 1.5.25 实机 `accept-edits` / `plan` 模式占位；`unsafeCandidates`（仅 agy 非空）对 Ctrl+G 无编辑器提示句在 40–100 列软折行 / 硬折词 / 单行 / 尾部省略号形态 fail-closed，`isPlaceholder` 一律 false，courier 零按键零粘贴零暂存留局 `no_input_box`。
  - **聚合门禁**：新增 `initializer/test-stage090-s3.mjs`（AT4 / C194 单测矩阵）与 `initializer/test-stage090.mjs`（S3 聚合 + Rust `--all-targets` + web 构建 + 无头 Firefox OMP/Pi 端到端 + AT1/AT5 卫生隐私只扫 `892fe9a..HEAD` 与工作区新增行）。
- **面板实时模型列表与卡片摘要能力裁剪整改（`D-045` · `I-202` · `I-203` · `T386` · 阶段 `089`）**：
  - **OpenCode 实时分支按模型补全 `variants`（S1 / AT2）**：抽取共享只读声明解析器 `opencode_host_model_declarations`（复用原 `host_config_models` 解析逻辑），`("command", "opencode-models")` 实时成功分支仅按模型为缺失项补齐本地 `opencode.json(c)` 声明的 `variants`（`reasoning_levels`）并写入 `cached_models_json`，绝不新增、删减或改写实时列表模型条目（不泄入未在实时列表中的本地配置模型）；后续 `GET /profiles/{id}/runtime-settings` 持续保留该 `variants`。
  - **全引擎显式 `is_fallback` 对齐与非兜底整池替换（S1 / S2 / AT3 / AT4 / R1）**：对齐 `refresh_profile_runtime_models_inner` 全部分支的 `is_fallback`（TOML 声明的实时源为 `Some(false)`，回落内置 / 本地 / `agy-disk-cache` 探测失败保留缓存等带告警兜底一律为 `Some(true)`）；前端 `RuntimeSettingsModal.tsx` 的 `handleRefreshModels` 放开「仅 Antigravity」特判，改为任意引擎当 `profileRes?.isFallback === false` 时仅保留真正配置过的模型行（`enabledModels`、`modelThinkingLevels`、`defaultModel`、`subagentModel` 及手动添加），连同候选池清除空卡自动灌入的旧兜底占位，兜底或全局模式维持既有合并追加行为；补齐 AT2/AT4/R1-2 单测。
  - **卡片摘要能力裁剪、历史残留清理与表达式触发展示（S4 / `I-203` / `T386`）**：后端提取共享 `strip_unsupported_runtime_settings`（按 TOML 静态 `support = "no"`，不受 `pi-subagents` 运行态探测影响而误洗配置），在 `GET /profiles`（`ProfileListEntry` 附带实时 `runtimeCapabilities`）、`GET /profiles/{id}`、`GET /profiles/{id}/runtime-settings` 读路径过滤不支持的遗留字段（不改库），在 `PUT` 校验通过后同步清库（并保证仅当 `supports_default_model` 为真时双向同步 `profiles.model`，防止 Grok 等丢失建卡模型）；前端 `ProfilesPage.tsx` `hasConfiguredRuntimeSettings` 纳入 `autoCompactTriggerExpr` / `subagentModelForce` / `modelKeepRecentOverrides`，`buildRuntimeSummaryItems` 优先展示 `autoCompactTriggerExpr`、不支持项显示「不支持」（中英 `modals.*.json` 齐平），`initializer/test-stage089.mjs` 完成 AT1–AT4 + S4 全自动门禁。
- **CLI 配置文件奠基、D3 七引擎运行设置重写、OMP 退场、subcli 只开副本与窄窗软换行（`D-042` · `D-043` · `D-044` · `I-175` · `I-185` · `I-186` · `I-190` · `I-193` · `I-194` · `I-195` · `I-196` · `I-197` · `I-198` · 阶段 `088`）**：
  - **统一声明体系 `config/agents/*.toml`（S14–S17）**：新增零依赖子集解析器 `scripts/config/toml.mjs`、引擎注册单源生成器 `gen-engines.mjs`（重生成 `scripts/engines.json`）、校验器 `validate-agents.mjs` 与全键字典 `_sample.toml` 及 9 份 `<id>.toml`（`[identity]` / `[engine]` / `[runtime.*]` / `[models]`）；`install.sh` / `uninstall.sh` / `package-release.mjs` 将 10 份 TOML 纳入安装部署与发布门禁（不进目标项目）。
  - **面板读 TOML 与 OMP 退场（S2 / S2b / S2c / S8 / S9）**：`agent-panel` 新增 `agent_config.rs` 读取 `config/agents/*.toml` 自动派生 `capabilities`、`settingNotes`、兜底模型表及 `[models]` 实时模型源（含 `opencode models` 命令直调与 `codex` 卡目录优先缓存）；`omp` 退出新建 / 全局配置 / `models.json` 写通道并补齐 `I-195` Claude 官方宿主残留与 `subagentModel` 修复；`ProfileRuntimeSettings` 新增 `autoCompactTriggerExpr` / `modelKeepRecentOverrides` / `subagentModelForce`，`RuntimeSettingsModal.tsx` 与 `PiGlobalRuntimeCard.tsx` 去除了逐模型 `max` / Pi 阶梯硬编码并按能力矩阵、`settingNotes` 及双语 i18n（847 键齐平）自适应渲染。
  - **五引擎运行设置 D3 写入与校验对齐（S3–S7 / S9）**：`claude` 默认思考切为 `modelSettings.<model>.effortLevel`（`max` 仅走 `env.CLAUDE_CODE_EFFORT_LEVEL` 并拒收逐模型 `max`）、新增「包括内置子代理」`CLAUDE_CODE_SUBAGENT_MODEL_FORCE` 与三态 `autoCompactEnabled`；`codex` 支持 `persistent`、全局与逐模型思考互斥清理及列表外 `subagentModel`/不支持档位 400 拒收；`agy` 写入官方展示名（注入实时映射）并支持 `K`/`M`/`%` 触发表达式；`pi` 补 `pi-subagents` 只读探测灰锁、`compaction.enabled` 非破坏保存、触发换算、逐模型 `keepRecentTokens` 及全局非空启用列表自动并入默认模型；`opencode` 改写 `agent.<id>.model`（`provider/model#<variant>`，清 `small_model`）、`compaction.buffer`（`1%-99%` 或 tokens）与 `compaction.keep.tokens`。注：`S10` 已落地 `I-175`（opencode/各平台模型实时与兜底表），其余项（恢复 opencode 第三方 API、opencode 历史会话、`I-173` 额度、`I-181` 账号归属）按合同条款顺延。
  - **`subcli.mjs worktree`、I-194 逐行校验、第二位 supervisor 与 D-042 流程（S12 / S13 / S18 / S19）**：`subcli.mjs worktree` 为自带子代理席位仅建隔离副本；`validateSubcliRows` 改为选中行校验；初始化面板支持添加/移除 `supervisor2` 与因父席位 `canSpawn=false` 的逐行自动停用；流程与模板改写为「全阶段至多 3 次全量（终验不计入）」。
  - **I-196 窄窗软换行、I-197/I-198 与四项小修（S20 / S22）**：`scripts/input/lib.mjs` 容忍单行通知软换行并清邮局残留；`courier.mjs` 通知缩为单行 ≤120 列且 `mail.mjs` 支持 cwd 上溯找项目根、`recallMail` 已读不卡暂存；修复 `I-185`/`I-186`/`I-190`/`I-193`。
- **会话新生统一、I-157/I-184/I-182 修复、审读闸门与锁定遮罩透视（`D-041` · `D-038` · `D-039` · `I-156` · `I-157` · `I-182` · `I-184` · 阶段 `087`）**：
  - **会话新生草稿 / 写作指令 / 启动命令统一与隔离回滚修复（S1 / S3 / S4 / S6 / S7）**：`rotate.mjs` 导出 `buildRotateWriteInstruction` 与 `buildRelaunchCommand`，`cmdForce` 不再直写 `.stashed-draft.txt` 或直发 `ctrl+u`，草稿统一交邮局暂存；重生正常态 `from=rotate` 信以 `pending_restore` + `deferredBy=rotate` 暂缓贴回并记 `restore_deferred`，`recoverInFlight` / `sweepStashes` 重生期跳过，`restoreStashedDraftIfAny` 无回车还回一次；隔离实例拉新失败回滚前以旧会话 id 写回 `run-session.sh`，写回失败转 `blocked`。
  - **I-157 重生信闸门放行与抓 id 等首句（S2）**：重生期 `from=rotate && system` 信跳过暂停与看门狗异常闸门；`execSurgery` 先轮询确认接棒首句送达（`ROTATE_FIRST_SENTENCE_WAIT_MS` 缺省 180s、`dead` 立即终止）再 `captureNewNativeId`，失败返回 `first_sentence_undelivered:*` / `capture_timeout_after_first_sentence` 并提示 `--adopt`。
  - **I-184 滚轮编码不随信提交（S5）**：`input/lib.mjs` 定位结果新增 `noise` 字段，`sgr_noise` 使 `verifyKnownPayload` / `actionClear` / `actionSubmit` fail closed（零回车），`actionPaste` 清空重贴一次后仍噪返回 `paste_sgr_noise`；`restoreStashedDraftIfAny` 贴回人类草稿后仅记 `restore_sgr_noise`、不自动清空。
  - **开工前审读脚本闸门 `kickoff` 与受控转交 `adopt`（S9 / S10）**：`subcli.mjs` 新增 `kickoff`（leader / 宿主机 human，0600 原子写 `work/runtime/subcli-kickoff.json`）与 `adopt`（按原父级补齐 `tmuxWindow`、改父级三项并留 `adoptions`）；M 模式 supervisor 未登记开工派写任务退出码 6，转交终态 / 原父级等待锁存活退出码 4。
  - **M 模式 skill 补句与 I-182 夹具修正（S11 / S12）**：supervisor / leader skill 补退出码 6、引擎自带 subagent 同样适用审读闸门及 `kickoff` / `adopt` 通讯条目；`test-stage082-s2.mjs` 假 codex 客户端先装信号处理器再写 PID 文件，49/49 断言不变。
  - **锁定遮罩透视与提示框 0.82 缩小（S14）**：`portal.html` 的 `.ch-pty-lock-overlay` 背景改 `transparent` 并移除 `backdrop-filter`，`.ch-pty-card` 及子元素按 0.82 等比缩小，全窗格点击 / 键盘拦截不变。
  - **聚合回归与 086 区间封顶（S8）**：新增 `initializer/test-stage087.mjs` 串行聚合 S2/S3/S5/S6/S9/S10/S11/S14 与 `test-stage082-s2.mjs` 并内置 AT1/AT12 卫生隐私门禁；`test-stage086.mjs` 的 diff / 隐私扫描区间终点固定为 `193b980`。
- **设备白名单分家、官方 agy 额度与只读子代理池（`I-153` · `I-154` · `T307` · `I-167` · `I-180` · `D-034` · 阶段 `086`）**：
  - **面板 agy 额度改用官方 `agy usage --json` 并移除旧守护（`T307` · S4）**：新增 `agent-panel/src/agy_usage.rs`，删除 `agy_quota_daemon.rs` 及旧监控路由与 `tmux-quota-roster.json` 名单；同卡并发查询复用单个后台任务、全局信号量上限 3、版本门槛 `>= 1.5.22`，查询前清除继承的隔离账号环境变量；面板启动仅做一次性后台清理：删除旧名单文件并只对 `quota` 会话中带 `@codinghub_account` 标签的旧监控 pane 逐个 `kill-pane`，绝不对 tmux server/session 做级联终止。
  - **面板只读「子代理池」（`D-034` 第 6 点 · S5 / S6 / S7）**：新增 `agent-panel/src/subcli_pool.rs` 与只读接口 `GET /api/v1/instances/subclis`（按 `subcli` session 的 `@codinghub_job` 关联任务 meta，无 server / 无 session 时返回空列表）；实例页新增「子代理池（subclis）」分区，按 `<项目>/<父级>` 分组展示全部在跑子代理并在页面可见时每 10 s 自动刷新；全量 5 处额度刷新入口补齐进行中禁用防连点；同步更新 `agent-panel` 中英 README。
  - **设备白名单分家与代理代为鉴权（`I-153` · `I-154` · S1）**：彻底删除 Ovis 设备文件写入、`syncWhitelistsBidirectional`、`/_portal/api/auth/sync`、`auth-cli sync` 及登录期 `enrollDeviceInOvis`；`isFirstDeviceBootstrapAvailable` 改为只读统计 Ovis 名单并锁死首设备直通；Ovis 代理 HTTP / WebSocket / `fetchUpstreamJson` 对 CodingHub `drive` 设备自动剥除认证 Cookie 并向环回上游注入主令牌。
  - **codex 启动脚本 exec 化与伴随守护（`I-167` 路线 A · S2）**：`codex-pane-launch.sh` 末尾改为 `exec codex --remote unix://...`，恢复 Ovis chat 显示所需的前台进程组 leader；独立进程组伴随守护经匿名管道 EOF（叠加进程存活性兜底）在 ≤1 s 内善后私有 `app-server`、socket 目录与 I-159 11-ESC PTY 复位。
  - **079 C8 去时间依赖（`I-180` · S3）**：假 hc 新增确定性门闩与原子写，消除高负载下的锁窗取证竞态。
  - **skill 增补「开工前审读」与多轨道写合同要点（S9）**：supervisor / leader skill 分别新增开工前审读、拆分权限、多 supervisor 收齐再审与一次性勘误，以及文件边界、依赖无环、公共产物归属、任务粒度与红线适用场景。
  - **聚合回归与隐私门禁收口（S8 / S10）**：新增 `initializer/test-stage086.mjs` 顺序聚合 S1/S1-compat/S2/S3/面板测试/前端构建/S9 与 AT13 卫生隐私门禁；隐私扫描只审计 `847f83a..HEAD` 的新增行，并按 C149 勘误口径把 084/085 历史聚合测试区间分别封顶到各自阶段末提交，避免误扫存量历史测试文件。
- **subcli 并行写、统一 tmux 命名与多 supervisor 支撑（`I-174` · `I-177` · 阶段 `085`）**：
  - **写并发上限、Rust 独占与审 diff 打回计数（S1）**：`roster.mjs` / `render.mjs` 的 `## subcli` 新增 `max_write`（缺省 3）与 `gc_days`（缺省 3）的解析、渲染、升级回写及非法值回落；`subcli.mjs` 对未收口写任务达到 `max_write` 后再派 `write` 以退出码 5 硬拦，按 `files` 命中 `.rs` / `Cargo.toml` / `Cargo.lock` / `build.rs`、`verify` 含 `cargo` 或 `test:panel`、头字段 `rust: true` 三路判定 Rust 并保证未收口 Rust 写任务独占（纯前端目录不判 Rust），`merge` 发现未标记却实际改动 Rust 文件时打印并回写 `result.md` 误判警告；`done` 任务 `resume` 计入 `reviewResumes`、同一任务最多 2 次，打回时清零 `attempts` 重新给满自动尝试次数，`needs_context` 续接不计数。
  - **统一 tmux 命名、外壳环境收窄与 identity 判据（S2 / `I-174`）**：subcli 固定 `tmux -L codinghub` + session `subcli` + window `<项目名>/<父级名字>`，每任务独立 pane 并以 `@codinghub_job` 与 pane id 精确定位，旧任务按 meta 记录的 socket/session/window 兼容；任务 pane 外壳 `HOME` 固定宿主真实家目录，仅转发白名单、`CODINGHUB_SUBCLI_*` 与全部引擎 `envPassthrough` 并集并剥离父席位会话变量；`identity.mjs` 生产路径改为 `subcli` session `pane_pid` 祖先命中判据，避免同 socket 其他 session 误判。
  - **看门狗每日自动清理 subcli 旧任务（S3）**：`watchdog.mjs` 每项目每 24h 至多一次调用 `gcProject`，按 `gc_days`（缺省 3）清理已收口旧任务并保护未合并写任务与在跑任务；`subcliGcAt` 持久化节流锚点，异常只记账本事件且不阻断 tick。
  - **按职位权限与多 supervisor 支撑（S4）**：`protocol.mjs` / `send.mjs` / `watchdog.mjs` / `rotate.mjs` / `server.mjs` 按 roster v3.5「职位」校验与路由（未显式传职位时回落名字，旧单 supervisor 行为不变）；第二位 supervisor 使用 `execution-<名字>.md` / `submission-<名字>.md` 及 `work/status/<名字>.md` / `work/handoffs/<名字>/`；看门狗按职位做活跃度判定、契约/提交对账与告警路由，`server.mjs` 消警识别按名字的提交与执行文件。
  - **安装器健康探测定时器独立启用（S5 / `I-177`）**：`install.sh` 将 `codinghub-health.{service,timer}` 独立于 `codinghub.service` 自动启动模式写入，systemd 或已有服务单元时均落盘；非测试模式统一 `daemon-reload` 后 `systemctl --user enable --now codinghub-health.timer`，纯 `none` 且无既有单元时明确跳过且不调用 systemctl。
  - **架构契约与 skill 模板并行写/多 supervisor 规则（S7）**：`AGENTS.md` / `AGENTS.md.toolbox` 补充多 supervisor 各写 `execution*.md` / `submission*.md`；`render.mjs` 按成员名字展开 `work/status/<名字>.md`、`work/handoffs/<名字>/`；discipline / supervisor / leader 三份 skill 模板改写为并行写分波、热点文件每波唯一、逐任务 merge 与每波收尾主树全量、审 diff 至多打回 2 次、前后端拆分不跑 `cargo` 及多 supervisor 归属与收齐终验纪律。
- **健壮性收口、外部健康探测与邮局日志分卷（`D-032` · `I-170` · `I-158` · `I-127` · `I-171` · `T299` · `I-141` · `I-144` · `I-159` · `I-169` · 阶段 `084`）**：
  - **看门狗等待态与 subcli 父席位等待标注（S1 / `I-170`）**：`watchdog.mjs` 对无 `waiting_until` 的 `⏳` 采用默认 60 分钟等待窗（`waitDefaultMin` 可由账本参数覆盖），窗内零打扰、超窗才按询问窗升级；`subcli.mjs` 的 `spawn` / `run --wait` / `resume` 派发时原子改写父席位 `work/status/<父席位>.md` 首行为 `⏳等待：subcli <任务号>`，其余内容逐字节保留，不新增 `waiting_until`、任务结束不回写。
  - **I-158 防：异步化与卡顿自检（S2）**：`initializer/src/{sessions,scaffold,server}.mjs` 的外部命令调用全面异步化并带显式超时，`initializer/src/*.mjs` 零 `spawnSync` / `execSync` / `execFileSync`（`server.mjs` 导入闭包仅保留 `hc.mjs` / `rotate.mjs` 两条既有白名单）；新增事件循环卡顿自检（默认 2s 阈值、同窗限频日志），`/_portal/health` 暴露 `eventLoopStalls`；`watchdog-stop` 同步改为异步并保留超时 / `SIGKILL` 兜底。
  - **I-158 查 / 测：外部健康探测、半死屏识别与故障注入（S3–S5）**：新增 `scripts/health-probe.mjs` 与 `codinghub-health.{service,timer}`（GET `/_portal/health` 5s 超时、连续 5 次失败判卡死、按 `autoRestart` 重启 `codinghub.service`、1 MiB 轮转日志），`watchdog.mjs` 读取探测日志的卡死 / 重启 / 恢复行；`engines.json` 新增 `halfDeadRules` 并接入看门狗半死屏识别（codex 断连、agy 额度耗尽等）与去重告警 / 恢复解除；补齐故障注入与 ESM import 闭包同步命令静态门禁回归。
  - **I-127 `claude-socket` 按 pid 定位（S6）**：优先用前台主进程 pid 定位 `$XDG_RUNTIME_DIR/cc-socks/<pid>.sock`（缺省 `/run/user/<uid>`），仅接受真实 Unix socket，找不到再回落 `/proc/<pid>/environ` 的 socket 环境变量。
  - **I-171 工作中席位排队送达证据（S7）**：`engines.json` 为 `claude` / `codex` / `agy` / `pi` 增加 `submit.queuedEvidence`，`actionSubmit` 命中排队证据时返回 `queued: true`；投递员按已通知结算并记 `notified\tqueued`，不再误报 `send_uncertain` / `send_submit_submit_timeout`。
  - **T299 邮局日志分卷（S8 / `I-141` / `I-144`）**：日志改为 `work/mail/<role>/log/<起>-<止>.log`（默认 500 条/卷、7 列递增序号、`log/INDEX.md`、统一跨进程文件锁），`fallback.log` 单文件独立加锁；`appendHoldLogOnce` 改读轻量 `log/.letter-state.json`，零全量日志读取且跨卷 / 重启仍同因去重；新增 `scripts/mail-log-migrate.mjs` 按 D-026 归并连续同因 `hold`、备份原文件并幂等迁移旧单文件日志。
  - **I-159 终端复位与安全停止（S9）**：`rotate.mjs` 导出单一 `SHELL_PTY_RESET_SEQ`（与 Rust 侧逐字对齐），停旧回壳、回滚与全保留 shell 停止路径（含 `codex-pane-launch.sh`）统一 PTY 复位；新增 `scripts/stop-agent.mjs`（`SIGTERM` → 3s → `SIGKILL` 仅结束前台 agent，绝不删终端，入口受 subcli 拦截）；`scripts/input/` 增加 SGR 鼠标上报噪声过滤。
  - **I-169 面板 Antigravity presence 精确对应（S10）**：`agent-panel/src/sessions.rs` 按 Antigravity 进程树 presence 锁 fd 精确匹配 `agent_session_id`，并以 `.db` mtime 修正 `updated_at`。
- **subcli 便宜模型无头子代理体系与投递提交超时拆分（`D-030` · `I-163` · `I-166` · 阶段 `083`）**：
  - **roster v3.5 与统一认人拦截（S1 / S2）**：`roster.mjs` 与脚手架/面板服务端升级支持成员表首列「名字」与次列「职位」分离、按章节与表头映射解析、`## subcli` 配置章节与校验、`updateRosterMember` 原子同步父级终端及 `roster.mjs upgrade` 备份升级命令；新增 `scripts/identity.mjs` 统一认人并按 `CODINGHUB_SUBCLI_JOB` 与私有 tmux socket 祖先链硬拦截 subcli 内调用宿主协作脚本（`send` / `mail` / `mail-admin` / `revive` / `rotate` / `read` / `watchdog*` / `subcli` 除 `_pane` 外，放行 `who`）。
  - **无头子 CLI 适配、worktree 隔离与编排运行器（S3 / S4 / S5）**：`engines.json` / `engines.mjs` 补齐 `subcli` 能力块与环境/参数装配；新增 `scripts/subcli/{adapters,worktree,runner,taskfile,card,jobs}.mjs`、`roles/{read,write}.md` 与 `scripts/subcli.mjs`（`spawn` / `run` / `resume` / `status` / `cancel` / `merge` / `discard` / `gc` / `attach` / `reap`），支持 `pi` / `omp` / `opencode` 只读硬限与写类任务 worktree 隔离、种子播种、D5 任务单、≤1200 字结果卡、`system:false` 邮局交付及 `CARGO_TARGET_DIR` 共享缓存。
  - **配置面板、原生子代理硬关与看门狗/规范收口（S6 / S7 / S8）**：`:7320` 初始化/配置面板支持各席位 subcli 启用勾选与参数校验回显；启用 subcli 的席位在 Node 侧启动/恢复链（含 `codex-pane-launch.sh` 私有 `app-server`）按实测参数硬关原生子代理（`claude` `--disallowedTools=Agent,Task`、`codex` `--disable multi_agent_v2 --disable multi_agent`、`agy` 置 `[]` 由 skill 软控）；`watchdog.mjs` tick 末尾集成 `reapSubcliJobs` 孤儿回收，同步更新 `AGENTS.md.toolbox`（D13）、三份 skill 模板与 `scripts/README.md`。
  - **投递员读写分离超时（`I-166` · S9）**：`scripts/courier.mjs` 拆分服务端异步 `hc` 超时封顶，读探针（`get` / `read` / `label`）维持 `SERVER_MAIL_HC_TIMEOUT_MS = 2_000` 保留 I-158 卡死防线，写终端命令 `hc keys` 单独放宽至 `SERVER_MAIL_HC_WRITE_TIMEOUT_MS = 15_000`（支持 `buildCourierCtx({ hcWriteTimeoutMs })` 注入），消除常态提交误报 `send_submit_submit_transport_hc_timeout` → `send_uncertain`。
- **邮局与服务端投递编排（`D-022` · 阶段 `079`）**：新增 `work/mail/<收件人>/{queue,delivered,dead,.stash}/` 四态邮局存储与只追加 `mail.log`（一信一 JSON `<ts13>-<seq6>-<发件人>.json`、字典序 FIFO、同 `from·to·sha256` 去重、过期转死信并通知、delivered 7 天清理，旧 `work/handoffs/<role>/.inbox/` 与 `.stashed-draft.txt` 幂等迁移）；`send.mjs` 一律入局零秒返回信件 ID；常驻投递员 `scripts/courier.mjs` 按统一门禁逐项判定后投递（claude 跨会话消息 socket 直投 / 默认 PTY 暂存投递：预告 → 真锁 → 草稿落盘 → 清空 → 投递 → 无回车贴回比对 → 解锁）；`:7320` 代理层帧解析对投递中窗格真锁拦截（`I-112` 代理层部分）；`scripts/input-row.mjs` 带样式读屏输入框识别（部分改编自 Ovis `shared/input-row.ts`，MIT，已登记 `NOTICE`）；重生 / 看门狗 / 复活旧信箱与旧暂存并入邮局（吸收 `I-114` 的 A6 / A7），脚手架与模板（AGENTS / skill）同步邮局契约。
- **邮局窗格地址统一与无感投递（阶段 `080`）**：roster 名称只负责路由，投递员、门户状态、浏览器 / 原生 App 代理门禁与同步投递统一使用真实 hc address；新增仅 loopback 的 id-only 内部同步投递接口，rotate 先落盘、在线经 server `mailGate`、离线同 ID 安全回退。所有非 manual 投递统一邮件图标预告 10 秒（claude socket 同样标记但不锁 PTY），LOCK 前以 800ms 静默双读和最近输入检测确认草稿稳定，变化时最长顺延 60 秒；CLEAR / RESTORE 改为 80ms 条件驱动首探，保留原读回总窗与贴回核对。新增项目级 `work/mail/fallback.log` 记录跨通道回退与全部通道失败；agy `Auto mode` 占位不再误判为草稿，显式换 Agent 即使 agy→agy 也使用面板当前默认账户。
- **输入框四件套、通知自取与卡信闭环（阶段 `081`）**：`engines.json` 驱动 claude / codex / pi / agy / kimi 五引擎 locate / read / copy / delete / paste / submit，投递员改走统一 action 层，移除主链 Ovis 读屏；五引擎长信折叠规则经真实采样入配置。原生 Claude 插件与 Pi 扩展保持默认关闭。投递改为单行通知「你有 N 封信，运行 mail.mjs read 看」，信留 `queue/`，本人按 HC 终端＋地址＋roster 唯一身份执行 `read` 后才原子转 `delivered/readAt`；读屏、定位、提交异常与状态不确定全部 fail closed，`submit_timeout` / socket 不确定绝不自动重投。新增卡信 30 秒节流、30 分钟升级、60 分钟死信与 durable 分因提醒，`mail-admin list/recall/retry/requeue`、门户【丢弃】、WS 手动发送与拒收审计、rotate 通知作废及 OSC 7501 `codinghub/mail-stuck` 诊断子记录；OSC 不写根状态。
- **启动参数单一来源（`D-031` · `I-138` · 阶段 `082` S1）**：`scripts/engines.json` 收敛全部 8 引擎（`claude` / `codex` / `agy` / `zcode` / `pi` / `omp` / `kimi` / `opencode`）的 `binary`、`fullAccessFlags`、`sessionArg`、`launchCmd` 与 `resumeCmd` 为唯一权威配置源；`agent-panel` 新增 `src/engines.rs` 与 `GET /api/v1/system/engines`，前后端（`LaunchInstanceModal` / `ResumeSessionModal` / `sessions.rs` / `api/instances.rs`）及脚本侧（`engines.mjs` / `revive.mjs` / `rotate.mjs` / `watchdog.mjs`）统一按注册表生成启动与恢复命令，手动启动与恢复/换号弹窗默认启用并透传 `fullAccess` 开关与动态参数提示。
- **Codex 终端内私有 `app-server` 启动与进程树适配（`D-028` / `E17` / `I-149` · 阶段 `082` S2）**：新增 `scripts/codex-pane-launch.sh` 为每窗格 Codex 拉起私有 `app-server --listen unix://...` 并以 `--remote` 前台连接（将 rollout 与锁 fd 收敛至窗格进程树内，HUP/TERM 有界清理并支持无 server 模式回退）；`engines.mjs`、`revive.mjs`、`rotate.mjs`、`courier.mjs`、`initializer/src/sessions.mjs` 与 `agent-panel` 统一经 `paneLauncher` 包装并适配子进程树反查、`--remote` 前后置会话参数提取及停止梯度。
- **Agent 面板与看门狗总台多项修复（`I-139` / `I-137` / `I-135` / `I-140` / `I-116` / `I-117` / `I-147` / `I-155` · 阶段 `082` S3）**：新增只读活跃项目目录接口 `GET /api/v1/system/active-projects` 及 `LaunchInstanceModal` 工作目录快捷下拉（`I-139`）；宿主默认启动与恢复不再建冗余隔离目录，补齐运行时模型/思考参数及秒退清理报错（`I-137`）；Antigravity 模型列表新增磁盘缓存、兜底徽章及过时模型告警，并过滤无效旧模型注入（`I-135`）；Codex OpenCode Go 预设自动将遗留 `wire_api = "chat"` 升级为 `responses`（`I-140`）；OMP 新增 `omp models --json` 刷新及多供应商合并（`I-116`）；补全 OpenCode 独立二进制路径探测、`install.sh` `build_service_path` 纳入 `$HOME/.opencode/bin` 与 SQLite 2.x `opencode.db` 无密文泄露导入（`I-117`）；`initializer/web/index.html` 修复看门狗总台会话卡片双行布局、状态灯右上角钉死与操作钮底行靠左对齐（`I-147`）；历史会话卡片 `DiscoveredSession.profileName` 展示实例/零拷贝账号目录 Profile 名称或「宿主默认」，会话 ID 显示前 8 位并保留完整悬停、复制与全文搜索（`I-155`）。
- **会话新生清理、日志限频、部署路径与抓草稿底座升级（`I-146` / `I-141` / `I-124` / `I-152` · 阶段 `082` S4）**：`engines.mjs` 与 `rotate.mjs --complete` 五门禁通过后按 `parentSessionId` 安全清理 Pi 老会话伴随目录及子代理产物并拒绝软链逃逸（`I-146`）；`captureNewNativeId` 轮询日志起止与去重限频并附心跳（`I-141`）；`resolveStarterRotatePath` 修复 S 模式接棒首句指向已部署工具箱 `rotate.mjs` 路径（`I-124`）；`pty-lock.mjs` 切换至 081 读屏底座并结合 7501 状态门禁及 `cmdForce` 有界等待输入框稳定，杜绝历史回显误抓为未发草稿（`I-152`）。
- **OpenCode Go 官方订阅额度查询（`I-151` · 阶段 `082` S5）**：`agent-panel/src/quota.rs` 与 `OverviewPage.tsx` 新增 OpenCode Go 官方订阅额度查询与三窗口（5h rolling / 7d weekly / monthly）解析展示及脱敏错误处理。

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
- **统一终端短编号显示**：无隔离「重启会话」拉起新终端时不再强制生成 `antigravity-r-<hash>` 长名（改由 herdr 自动分配简洁 `tXX` 编号）；前端「运行中实例」与「历史会话恢复」对存量自动生成长名优先展示短地址 `tXX`（如 `t4z`），与 `t4x`/`t4g`/`t4k` 保持一致。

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
