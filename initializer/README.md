# CodingHub initializer v3

按统一路径与席位编排契约实现的项目初始化系统与统一门户。

## 功能

1. **动态席位编排**：1 位必选 `leader` + 0–3 位动态 `supervisor`（`supervisor` / `supervisor2` / `supervisor3`）+ 0–1 位可选 `verifier`
2. **会话发现**：`hc ls` 统一发现（`claude` / `codex` / `agy` / `zcode` 等）
3. **会话锁定** → 写目标项目 `ledger/roster.md`（席位编排 + 成员地址 + 角色定义）
4. **铺设骨架**（保护门：目标已有 `ledger/` 则拒绝覆盖）：
   - 统一骨架：`AGENTS.md`（由工具箱契约裁剪生成）· `CLAUDE.md` · `ledger/` 十件 · `work/stages/_template/` · `work/{coordination,status,verification}/` · 根 `scripts/`（桥脚本副本）· `.agents/skills/codinghub-discipline/` 与角色 skills（`codinghub-{leader,supervisor,verifier}`）· 空 `repo/`
   - **唯一配置文件 = `ledger/roster.md`**（席位编排 + 成员地址 + 角色定义）
   - 0 位 `supervisor`（独奏阵容）时 `leader` 按 `codinghub-leader` 自适应规则直接派发 `subcli` / 子代理，不写 `submission.md`、不建 `work/coordination/`

## CLI（后端先行，UI 面板改造在后）

```bash
# 一键部署与卸载（仓库根目录执行，自动检查依赖并提供 apt 安装选项）
./install.sh                  # 部署至 ~/.local/share/codinghub 并生成 codinghub-{start,scaffold,auth,uninstall}
./install.sh --yes --start    # 自动补齐缺失 apt 依赖并立即拉起 :7320 服务
./install.sh --no-apt         # 仅检测依赖缺口，不触发 sudo apt
codinghub-uninstall           # 卸载已部署副本与 systemd unit（附加 --stop-watchdogs / --purge-backups）

# 源码开发直接 CLI / 原地启动
node src/scaffold.mjs --dir <目标目录> --leader <hc终端名> [--supervisor <hc终端名>] [--verifier <hc终端名>] [--apply]   # 干跑预览默认；supervisor 0–3 位
node src/scaffold.mjs --dir <目标目录> --sync [--apply]                        # 仅同步 AGENTS.md / 模板 / .gitignore / scripts / skills
./start.sh             # 启动单端口合一服务（Ovis 工作台 + /_init/ + /_panel/，默认 :7320）
./install-autostart.sh # 原地安装并启用 user systemd 开机自启（codinghub.service）
```

入口：`GET /`（三板块顶部切换壳页：Ovis 工作台 / 项目配置面板 / Agent 面板）· `GET /_portal/health` · `GET /_init/`（Initializer UI）· `GET /_panel/`（Agent 面板反代）· `GET /_init/api/{health,alerts,watchdogs,sessions,browse,project}` · `POST /_init/api/{preview,scaffold,save,sync,pair/start,watchdogs/remove}` · `POST /_portal/api/auth/*`。

## 依据

`AGENTS.md`（文件架构契约）· `ledger/roster.md`（唯一配置）· `work/stages/_template/`（阶段与目录模板）
