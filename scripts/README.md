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
| `protocol.mjs` | M 模式硬类型传话表（`stage_*`/`ask`/`reply`/`query`/`response`/`notify`/`verify_*`/`nudge`/`watchdog_*`）、权限矩阵、落盘与验收结论/计数一致性及防伪造校验（协作约定 + 防模型误操作护栏） |
| `send.mjs` | 插话桥（`$HC_TERMINAL_ID` + `/proc` `ppid` 祖先进程链双重身份识别、强协议封装、`inputGuard`/`--clear-draft`、`--wait` 与 socket fallback） |
| `engines.json` / `engines.mjs` | 双分类注册表、`isPidAlive`（排 `Z`/`X` 僵尸态）与 `readPidRssMb` |
| `revive.mjs` | 独立复活与安全减负工具（`<职位\|all> [--recycle [--force]]`，含 `.revive-<role>.lock` 原子互斥锁、跳过注释原子回写 `roster.md`、进程拉起校验与 `⏸`/`.hold` 暂停跳过） |
| `hc.mjs` | herdr-core 公共封装（净环境、只读 CLI 代理 `node scripts/hc.mjs <ls\|get\|read>`、`/proc` 祖先链匹配与 socket RPC 兜底） |
| `roster.mjs` | 地址簿解析（`mode`/`full_access`/成员表） |
| `read.mjs` / `who.mjs` | ledger 只读查询与 roster 视图 |
| `watchdog{,-start,-stop}.mjs` | 三级巡检 + `hcCoreDown` 短路 + 复活后 `watchdog_revived` 唤醒 + 空闲盘面对账 + `hc × 心跳 mtime × 阶段产物` 交叉校验 + `waiting_until` 等待窗 + RSS 告警 |

## 退出码（send）

0=投递+回执 ｜ 2=用法/协议/权限越界 ｜ 3=roster 无此职位/未锁终端 ｜ 4=通道或文件前置/草稿守卫失败
