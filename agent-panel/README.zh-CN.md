# Agent Panel (`agent-panel`)

纯净、单二进制、纯 Web 的多 AI Agent 鉴权保险箱、快速切号、按需配额监控、精细化 API 预设管理与 `herdr-core` 隔离多开控制面。

## 设计原则（红线）
- **零 AI 推理反向代理**：所有 API 预设直连写入各 Agent 原生配置文件或独立进程环境变量，不经过任何本地代理端口转发。
- **零后台配额轮询 / 零自动唤醒**：配额查询与端点测试 100% 由用户在界面手动按需触发。
- **零广告 / 零返佣推广 / 零遥测**：完全离线可控，所有敏感密钥与 OAuth 凭据在本地 `~/.agent-panel/agent_panel.db` 中使用 **AES-256-GCM**（密钥权限 `0600`）加密托管。

## 支持的 12 个 AI Agent 平台

| 平台 | 标识 | 默认配置/凭据路径 | 多开隔离方式 | 能力支持 |
|---|---|---|---|---|
| **Antigravity** | `antigravity` (`agy`) | GNOME Keyring + `~/.gemini/antigravity-cli/` | 独立 `HOME` + 隔离 Keyring | 零拷贝账号目录 + 原版 `agy` CLI 登录 / 按需配额（私有 `tmux -L codinghub` 四级树 `quota:agy` 账号 pane + 热更新名单单看门狗 + 自动跳过首次配色引导）/ 多开 |
| **Claude Code** | `claude` | `~/.claude/.credentials.json` · `settings.json` | `CLAUDE_CONFIG_DIR` | 零拷贝账号目录 + 原版 CLI 登录 / 原生 `statusLine` 零网络按需配额 / 4 槽位 API 预设 / 多开 |
| **Codex CLI** | `codex` | `~/.codex/auth.json` · `config.toml` | `CODEX_HOME` | 零拷贝账号目录 + 原版 CLI 登录 / `config.toml` 预设 / 按需配额 / 多开 |
| **Gemini CLI** | `gemini` | `~/.gemini/oauth_creds.json` · `settings.json` | `GEMINI_CLI_HOME` | 快照导入 / 多开 |
| **GitHub Copilot** | `copilot` | `~/.copilot/config.json` · `oauth_token.json` | `COPILOT_HOME` + `GITHUB_TOKEN` | Device Flow OAuth / 按需配额 / 多开 |
| **Grok CLI** | `grok` | `~/.grok/auth.json` · `config.toml` | `GROK_HOME` | 零拷贝账号目录 + 原版 CLI 登录 / OAuth 刷新 / 按需配额 / 多开 |
| **Kimi CLI** | `kimi` | `~/.kimi-code/config.toml` · `credentials/`（兼容旧 `~/.kimi/`） | `KIMI_SHARE_DIR` / `KIMI_CODE_HOME` | 零拷贝账号目录 + 原版 CLI 登录 / Kimi v2 `[thinking]` + `[secondary_model]` 运行配置 / API 预设 / 按需配额 / 多开 |
| **Devin CLI** | `devin` | `~/.local/share/devin/credentials.toml` · `~/.config/devin/config.json` | `XDG_DATA_HOME` + `XDG_CONFIG_HOME` | 快照导入 / 多开 |
| **Muse Code** | `muse` | `~/.config/muse/auth.json` | `XDG_CONFIG_HOME` + `META_API_KEY` | 快照导入 / API 预设 / 多开 |
| **Pi** | `pi` | `~/.pi/agent/{auth,models,settings}.json` | `PI_CODING_AGENT_DIR`（叶目录） | 多厂商 API 预设 / 全局运行配置 / 本机快照 / 多开 |
| **OMP (`oh-my-pi`)** | `omp` | `~/.omp/agent/{auth,models,config}.*` | `PI_CODING_AGENT_DIR` / `OMP_CONFIG_DIR` | 多厂商 API 预设 / 全局运行配置 / 本机快照 / 多开 |
| **OpenCode** | `opencode` | `~/.config/opencode/opencode.json(c)` | `XDG_CONFIG_HOME` / `OPENCODE_CONFIG` | 仅原生鉴权（快照登录）/ 多开 |

## D-017 五平台零拷贝账号目录（单号 / 多号模式说明）

`Antigravity` / `Claude` / `Codex` / `Kimi` / `Grok` 五平台统一采用唯一合规接入方式：

- **零 Token 入库**：面板绝不拷贝、粘贴或代收任何 OAuth 凭据 / Refresh Token 入库；
- **原版 CLI 官方登录与自管续期**：登录与 Token 续期一律由原版 CLI 官方流程自行完成（面板不再代发 OAuth、不再代刷新）；
- **薄 shim 零拷贝切号**：`~/.local/share/codinghub/shims/` 下的薄 shim（`agy` / `claude` / `codex` / `kimi` / `grok`）按账号指针文件零拷贝切号，不复制真实二进制、不改写凭据；
- **非敏文件软链共享**：会话、历史、技能等非敏感文件按可热更新的账号清单白名单软链共享；核心鉴权项（凭据 / Token / 设备 ID 等）强制隔离，绝不软链。

两种建号模式与单号 / 多号组合：

- **绑定宿主主号（`host_default`）**：直接绑定宿主原生 CLI 目录（如 `~/.kimi-code`、`~/.claude`），免搬迁、免重登；适合单号使用，也适合作为多号场景下的第 1 个主号；
- **新建独立副号（`isolated`）**：在 `~/.agent-panel/` 下创建物理隔离独立目录，凭据与配置互不串扰；
- **单号 vs 多号组合**：单号 = 1 张「绑定宿主主号」；多号 = **「1 宿主主号 + N 独立副号」** 或 **「全部 N 张独立副号」**——先建主号单用，将来随时可原地追加独立副号无缝升级为多号，无需重做主号。

> 第三方 `ApiKey` 预设卡与上述五平台的零拷贝官方账号互不影响；非 D-017 平台既有导入 / 登录方式保持不变；已在库中的旧凭据卡片仍可正常查看与删除。

## D-018 Antigravity 私有 tmux 四级额度监控树（热更新名单 + 单看门狗）

Antigravity 按需配额监控采用 CodingHub 私有单一 `tmux` 簇的四级树形分层拓扑（零网络 / 零 OAuth 刷新红线不变，自动跳过首次配色引导完整保留）：

- **`-L codinghub`（私有会话簇）**：所有额度监控共用一个私有 socket `tmux -L codinghub`（优先读 `AGENT_PANEL_TMUX_SOCKET`，兼容旧 `AGENT_PANEL_AGY_TMUX_SOCKET` 供单测隔离）；建窗/建 pane 前先执行干净 `start-server \; set-option -s exit-empty off`，保证 tmux 守护进程 `/proc/<pid>/cmdline` 永不含任何账号目录，删卡后可直接通过 `/proc` 安全校验释放账号目录；
- **`session=quota`（功能层）**：专职会话额度查询；
- **`window=agy`（Agent 层）**：即 `quota:agy`，区分不同 Agent；
- **账号 `pane`（账号层）**：每个已登录账号 1 个独立 pane（`%n`），以 tmux 原生 pane 用户变量 `@codinghub_account=<id8>` 精确绑定；窗口固定 `window-size manual` + `even-vertical` + 动态高度，**每个 pane 恒定 `200×40` 零折行**。

看门狗与删卡安全：

- **热更新名单单看门狗**：唯一 1 个 `agent-panel` 后台看门狗协程每轮热读 `~/.agent-panel/tmux-quota-roster.json`（`0600` 原子读写，仅存账号元数据，零凭据 / 零邮箱），无需重启监控进程；名单中 `enabled: true` 的账号若 pane 被误关 / 崩溃，下轮巡检原样拉起；热编辑 JSON 将某账号改为 `enabled: false` 即暂停自动拉起；
- **pane 级精准摘除**：删卡时绝不 `kill-server`，按 `@codinghub_account=<id8>` 精确查找 pane ID 执行 `tmux -L codinghub kill-pane -t %n`，同窗口其他账号 pane 零中断；
- **删卡防竞态四步序**：① 先从 `tmux-quota-roster.json` 摘除该账号（防巡检竞态误拉） → ② 精准 `kill-pane` → ③ `/proc` 活进程占用检查 → ④ 删除账号独立目录与 DB 记录。

## 从源码构建

前置依赖：Rust (`rustc` / `cargo` >= 1.80) 与 Node.js (>= 20)。

```bash
# 1. 构建前端静态资源（将嵌入到单二进制中）
cd web
npm install
npm run build

# 2. 编译 Rust Release 单二进制（touch 确保 rust-embed 刷新 web/dist）
cd ..
touch src/api/mod.rs
cargo test
cargo build --release
# 产物位置：target/release/agent-panel
```

## 启动与访问控制

### 默认局域网直连启动
直接运行即可默认监听 `0.0.0.0:7890`：
1. **来源 IP CIDR 白名单**：默认仅放行 `127.0.0.0/8`、`::1/128`、`192.168.0.0/16`（可用 `--allow-cidr` 或 `AGENT_PANEL_ALLOW_CIDRS` 覆盖）。
2. **默认免 Token 鉴权**：方便局域网直连及后续作为页面组件并入 `multi_cli` / `initializer`；如需启用可选 Bearer Token 保护，传入 `--token` 或 `AGENT_PANEL_TOKEN` 即可。

```bash
# 默认启动（免令牌，局域网 CIDR 白名单保护）
./target/release/agent-panel

# 如需按需启用访问令牌
./target/release/agent-panel --token "your-strong-secret-token"
```

### 命令行参数一览
| 参数 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| `--host` | `AGENT_PANEL_HOST` | `0.0.0.0` | 监听地址 |
| `--port` | — | `7890` | 监听端口 |
| `--token` | `AGENT_PANEL_TOKEN` | 空（默认免鉴权） | 可选访问令牌，设置后启用 Bearer Token 校验 |
| `--no-auth` | `AGENT_PANEL_NO_AUTH=1` | `false` | 兼容开关：即使配置了 `AGENT_PANEL_TOKEN` 也强制关闭令牌校验 |
| `--data-dir` | `AGENT_PANEL_DATA_DIR` | `~/.agent-panel` | 数据库、密钥、备份与隔离实例根目录 |
| `--allow-cidr` | `AGENT_PANEL_ALLOW_CIDRS` | `127.0.0.0/8,::1/128,192.168.0.0/16` | 允许访问的客户端 IP/CIDR |

## 服务器重启 / 扩容后恢复运行

### 方式一：通过 `herdr-core` (`hc`) 一键后台拉起（与桌面 GNOME Keyring 联动）
重启虚拟机并登录桌面会话后，执行：

```bash
# 安装到本地可执行目录
install -Dm755 target/release/agent-panel ~/.local/bin/agent-panel

# 通过 herdr-core (hc) 一键后台拉起（与桌面 GNOME Keyring 联动）
XDG_RUNTIME_DIR=/run/user/$(id -u) hc run --bg --name agent-panel \
  --cwd "$HOME" \
  --outlive-parent --no-parent --no-notify -- \
  env HOME="$HOME" DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id -u)/bus \
  XDG_RUNTIME_DIR=/run/user/$(id -u) \
  "$HOME/.local/bin/agent-panel"
```

### 方式二：安装 `systemd --user` 开机自启服务
仓库已附带现成模板 [`deploy/agent-panel.service`](deploy/agent-panel.service)：

```bash
install -Dm755 target/release/agent-panel ~/.local/bin/agent-panel
mkdir -p ~/.config/systemd/user
cp deploy/agent-panel.service ~/.config/systemd/user/agent-panel.service
systemctl --user daemon-reload
systemctl --user enable --now agent-panel.service
systemctl --user status agent-panel.service
```

> **提示**：如果你使用 Antigravity (`agy`) 的 GNOME Keyring 凭据读写，请确保在已解锁的桌面用户会话中运行（保留 `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id -u)/bus`）；当 Keyring 处于锁定状态时，`agent-panel` 会自动非阻塞降级到 `~/.gemini/antigravity-cli/antigravity-oauth-token`。
