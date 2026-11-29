# Changelog

All notable changes to `agent_panel` will be documented in this file.

## [0.2.5] - 2026-11-25

### Added
- **历史会话单个 / 批量彻底删除（带强制不可逆警告弹窗）**：
  - 后端新增 `POST /api/v1/sessions/delete`（单次支持 1~100 条），彻底清理 **Antigravity / Claude Code / Codex CLI / ZCode** 四个平台的本地会话文件、Brain/注释/锁文件及 SQLite 索引记录（含 `conversation_parents` 动态列检测防 schema 差异、严格 Session ID 校验与防软链逃逸，绝不触碰项目代码目录）。
  - 运行中会话强制保护：实时核验活跃终端，单删运行中会话返回 `409 Conflict`，批删自动跳过运行中项并明确汇报。
  - 前端「应用多开 · 历史会话恢复」页新增多选勾选框（运行中会话自动禁用）、全选/取消/批量彻底删除工具栏，以及置于「选鉴权恢复」左侧的紧凑浅红实底垃圾桶按钮（整列主按钮右对齐）；无论单删还是批删一律弹出带红色不可逆警示与待删明细清单的二次确认弹窗。

### Fixed
- **移除实例默认同步清理隔离配置目录**：`DELETE /api/v1/instances/{target}` 将 `cleanup_dir` 默认改为 `true`（同时兼容 `cleanupDir` / `cleanup_dir` 参数别名，支持显式 `false` 保留），移除已终止实例时自动删除其隔离配置目录（不跟随软链影响宿主机原会话），并在删除前核验无其他 DB 记录及活进程占用防止误删。
- **实况进程真身识别与跨终端并发防呆（5 项闭环修复）**：
  - `HerdrTerminal` 补全 `pid` 与 `status.app`，`enrich_live_terminals` 移除 `labels.is_empty()` 门控，杜绝带标签活终端漏查实时前台进程。
  - 新增 `is_idle_shell_terminal` 精准识别重启后退化为空 Shell 的旧终端，实况进程优先解析 `agent` 与 `session_id`，彻底解决重启后 Ovis 复活新终端号时旧空壳冒充真身、抢占运行中会话的问题。
  - Linux 下核对 `/proc/<pid>/environ` 与 `profile_dir` 是否一致，杜绝退出隔离重开宿主机进程后界面仍显示旧 `profileName` 张冠李戴。
  - `run-session.sh` 末尾改用 `exec` 消除多余子 shell 层，`stop_foreground_agent_in_shell` 严格确认退回顶层 Shell，超时返回 `409 Conflict` 中止，绝不把启动命令误打进旧对话框。
  - 原壳换号隔离目录命名加入终端地址 `{agent}-s-{addr}-{short_id}` 防撞目录；`resume_session` 与 `switch_instance_profile` 拦截跨终端同 `session_id` 并发冲突并返回 `409 Conflict`。

## [0.2.4] - 2026-11-24

### Added
- **联动 `multi_cli` / `initializer` 进行中项目表（`~/.config/multi-cli/projects.json`）**：
  - 后端 `GET /api/v1/sessions` 只读解析 `projects.json`（支持 `MULTI_CLI_PROJECTS_FILE` 覆盖），按路径段精准匹配并返回 `projectActive` 字段。
  - 「应用多开」→「历史会话恢复」在每条会话的项目路径后展示带颜色的 **「项目进行中」** 胶囊标签；搜索框左侧提供双状态切换按钮：**「全部项目 / 进行中项目」** 与 **「全部会话 / 运行中会话」**，支持独立与组合筛选。

### Improved
- **未终止实例清理友好提醒**：对运行中实例点击「清理移除」时，前端直接弹出中文警告提醒先点击「终止」再清理；后端 `DELETE /api/v1/instances/{target}` 同步将 `herdr-core` `live` 错误转为清晰的 `409 Conflict` 中文提示。
- **全站筛选栏统一“工具行置顶 + 弹性多行 Agent 筛选区”布局**：统一优化「应用多开 · 历史会话恢复」、「全部账号库」与「仪表盘」，第 1 行固定放置状态开关/搜索/刷新/视图切换，第 2 行起独立平铺 Agent 平台筛选按钮，支持未来 13/14+ 个平台自动整齐折行到第 3、4 行而不互相挤压。

## [0.2.3] - 2026-11-24

### Added
- **原壳原地换号（Ovis / `multi_cli` 看门狗零感知）**：
  - `POST /api/v1/instances/{target}/switch-profile` 自动检测目标终端是否为常驻 Shell 壳（如 Ovis 的 `/bin/bash` 终端）：若是则不销毁壳号，优雅退出壳内前台 CLI 后通过 `0600` 权限启动脚本 `run-session.sh`（空值环境变量自动转 `unset`、绝不向屏幕与 bash history 暴露明文 Key）在**同一壳内原地拉起新账号**（响应返回 `reusedShell: true`），壳编号、Ovis 窗口与全部标签保持不变。
  - 非 Shell 裸进程兜底重建时完整继承原终端全部 `labels`（保住 `herdr.space`、`herdr.tab`、`ovis.workspace`、`ovis.tab`），并统一使用可复用 `/bin/bash -c "bash '<script>'; exec /bin/bash"` 外壳启动（`resume_session` 同步升级），后续均支持无限次原壳复用。
- **「历史会话恢复」运行中筛选开关与防重复接管**：
  - 搜索会话标题输入框正左侧新增状态切换按钮，按下切换为 `仅显示运行中 (N)`，再按一次恢复 `显示全部`，按钮文字直观呈现当前筛选状态。
  - 对已在运行的历史会话，右侧操作按钮自动切换为「原壳换号」，直接走原地换号接口，杜绝重复会话窗口。
- **活终端元信息补全**：`list_instances` 与 `list_sessions` 对活跃终端调用 `terminal.get` 补全 `argv`/`foreground`/`labels`，精确识别 Ovis bash 壳内运行的 Agent 与原生会话 ID。

- **隔离 `$HOME` 开发工具链浅软链**：为改写 `HOME` 的 `Antigravity` 与 `ZCode` 隔离实例自动软链宿主机已存在的 `.cargo` / `.rustup` / `.gitconfig` / `.ssh` / `.npm` / `.nvm` / `.local/bin` 等通用开发目录与配置，确保换号后的开发编译/Git/CLI 体验与宿主机 100% 一致，同时保持 AI 鉴权目录严格隔离。

## [0.2.2] - 2026-11-24

### Added
- **浅隔离共享历史会话**：`Antigravity`、`Claude Code`、`Codex CLI`、`ZCode` 隔离实例改为仅隔离鉴权凭据与配置，通过 symlink 共享宿主机历史会话目录/数据库（Claude 同步默认注入 `CLAUDE_CODE_DISABLE_AGENT_VIEW=1` 防止重连宿主主进程），清理实例不误删宿主机历史数据。
- **选鉴权恢复历史会话**：新增 `GET /api/v1/sessions`（只读扫描本机 Antigravity / Claude / Codex / ZCode 历史会话并标注运行中终端）与 `POST /api/v1/instances/resume`，在「应用多开」页内新增「历史会话恢复」Tab（支持平台筛选、关键字搜索、复制会话 ID 及选鉴权 Profile 一键恢复）。
- **运行中实例一键换号续聊**：新增 `POST /api/v1/instances/{target}/switch-profile`，在「应用多开」页「运行中实例」卡片新增「换号续聊」入口，自动提取/反查原生会话 ID → 结束旧进程 → 切换隔离目录鉴权 → 原地以同会话 ID 复活续聊，100% 保留上下文且坚守零反代红线。

## [0.2.1] - 2026-11-24

### Changed
- **取消默认 Token 鉴权（为并轨 `multi_cli` / `initializer` 铺路）**：默认仅通过局域网来源 IP CIDR 白名单（`127.0.0.0/8`、`::1/128`、`192.168.0.0/16`）保护，不再强制生成或要求 `~/.agent-panel/access_token`；如需启用令牌鉴权，仍可通过 `--token` 或 `AGENT_PANEL_TOKEN` 按需开启。设置页同步更新为清爽的「局域网白名单直连（免令牌）」状态卡片。

### Fixed
- **修复重启后 GNOME Keyring 锁定导致 `/api/v1/system/overview` 阻塞超时**：`src/keyring_store.rs` 在访问 Linux Secret Service 前主动检查 `is_locked()` 并增加 2 秒超时保护，绝不触发阻塞式桌面解锁弹窗；Keyring 锁定时自动优雅降级读写 `~/.gemini/antigravity-cli/antigravity-oauth-token`（与 `agy` CLI 行为一致）。

## [0.2.0] - 2026-11-24

### Added
- **12 AI Agent 平台统一托管**：在原有 4 平台（Antigravity / Claude Code / Codex CLI / Gemini CLI）基础上新增 **8 个平台**：
  - **GitHub Copilot CLI (`copilot`)**：支持 `COPILOT_HOME` 目录隔离、GitHub OAuth Device Flow 网页设备码登录、Token 导入与 `/copilot_internal/user` 按需配额查询。
  - **Grok CLI (`grok`)**：支持 `GROK_HOME` 目录隔离、xAI OIDC Refresh Token 自动续期与 `cli-chat-proxy.grok.com` 按需配额查询。
  - **ZCode (`zcode`)**：基于实机取证同时兼容 Desktop App 与 TUI/CLI 共享 `~/.zcode/v2/` 凭据，支持 `ZCODE_DATA_BASE_DIR` / `ZCODE_HOME` / `ZCODE_CREDENTIALS_FILE` / `ZCODE_CREDENTIAL_SECRET_FILE` 双兼容隔离与明文 JWT 配额查询。
  - **Kimi CLI (`kimi`)**：兼容 `~/.kimi/` 与 `~/.kimi-code/` 配置目录及 `KIMI_SHARE_DIR` / `KIMI_CODE_HOME` 隔离。
  - **Pi (`pi`)** & **OMP (`omp` / `oh-my-pi`)**：支持叶目录 `PI_CODING_AGENT_DIR` / `OMP_CONFIG_DIR` 隔离与多模型 `models.json` 写入，前端自动适配 API-First 交互。
  - **Devin CLI (`devin`)** & **Muse Code (`muse`)**：支持 `XDG_DATA_HOME` / `XDG_CONFIG_HOME` 与 `DEVIN_API_KEY` / `META_API_KEY` 隔离。
- **全套 12 家矢量 SVG 品牌图标 & 浅蓝渐变毛玻璃浅色主题**：保留深色主题，升级浅色主题为对角浅蓝渐变 + 毛玻璃层次。
- **`cc-switch` 级精细化 API 预设系统（零反代、零返佣推广）**：
  - 置顶 4 大高频快填模板：**DeepSeek**、**智谱 GLM**（BigModel 国内 / Z.ai 国际候选端点一键切换）、**月之暗面 Kimi**（Kimi For Coding / Moonshot K2 候选端点一键切换）、**OpenAI**，外加 9 家扩展厂商模板。
  - 支持分平台精细化参数：Claude Code 鉴权字段切换（`ANTHROPIC_AUTH_TOKEN` vs `ANTHROPIC_API_KEY`）+ 4 槽位模型映射 + 超时/遥测开关；Codex CLI `config.toml` 结构化字段（`model_provider` / `wire_api` / `model_reasoning_effort` / `env_key` / `disable_response_storage`）；Pi / OMP 自定义 Provider ID、4 种协议与多模型列表。
  - 新增实时脱敏配置写入预览、跨平台一键复制预设，以及纯手动只读端点连通性测试（`POST /api/v1/profiles/test-endpoint`，仅发轻量 `GET /models`，不触发推理扣费）。
- **默认开启持久访问令牌保护（封堵 `I-001`）**：
  - 首次启动自动生成高熵随机令牌并以 `0600` 权限持久化至 `~/.agent-panel/access_token`（支持 `--token` / `AGENT_PANEL_TOKEN` 覆盖，或显式 `--no-auth` 关闭）。
  - 后端升级常量时间比对，覆盖全部 `/api/v1/*` 与 WebSocket `/ws?token=...`；前端支持在线校验与设置页令牌管理。
- **运维与部署交付**：新增 `README.md`、`CHANGELOG.md` 与 `deploy/agent-panel.service` systemd 用户服务模板（含重启扩容后恢复指引）。

### Changed
- **前端构建分包优化**：通过 Vite `manualChunks` 将 `@xterm/xterm`、`lucide-react` 与 `react` 独立拆包，消除 >500 kB chunk 体积告警。

## [0.1.0] - 2026-11-24

### Added
- **核心架构**：Rust Axum + SQLite + AES-256-GCM + `rust-embed` 单二进制纯 Web 控制面，配合 React 19 + TypeScript + Tailwind CSS Web UI。
- **零违规架构红线**：零 AI 推理反向代理、零后台配额定时轮询、零自动唤醒任务、零商业推广广告。
- **首批 4 平台完整鉴权托管**：Antigravity（含纯 Rust `dbus-secret-service` GNOME Keyring 真读写与回滚）、Claude Code、Codex CLI、Gemini CLI。
- **Web OAuth 登录 & 局域网支持**：支持本机回调与局域网手动粘贴回调 URL / `code#state` 完成换票；内置来源 IP CIDR 白名单（默认 `127.0.0.0/8`、`::1/128`、`192.168.0.0/16`）。
- **浏览器实时交互终端**：`xterm.js` + WebSocket 双向桥接 `herdr-core` Framed `terminal.attach` 协议，实现隔离目录多开与直连交互。
- **分账户按需配额监控与自动续期**：纯手动按需查询 Antigravity（4 官方配额池）、Codex、Claude 剩余配额，并自动通过 `refresh_token` 续期持久化。
