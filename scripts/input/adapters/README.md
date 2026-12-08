# 081 S4 · 可选原生输入通道

默认关闭。原生通道只对 **Claude Code 2.1.333** 与 **pi 1.6.0** 的公开扩展 API 做了类型核对；
它不读屏、不按 PTY 键，也不安装到用户配置目录。

## 组成

| 文件 | 作用 |
|---|---|
| `protocol.mjs` | 适配器目录里的请求/响应协议：一次一文件、原子落盘、正文 0600、owner/mode 校验、超时与超龄清理 |
| `core.mjs` | 六个动作的语义（status/locate/copy/clear/paste/submit），只依赖注入的 native 接口 |
| `client.mjs` | 通用 Node 客户端，输出与 S2 小件一致的 JSON 与退出码 |
| `claude/` | Claude 插件三件套：`.claude-plugin/plugin.json`、`hooks/hooks.json`、`hooks/adapter.mjs` |
| `pi/adapter.mjs` | pi 单文件扩展，可由 `pi -e` 加载 |

Claude 的 hooks 模块与同目录 `hooks/core.mjs` 只使用插件 API（`$`），没有 Node import；根部 `core.mjs` 仅 re-export 给 Pi/客户端。
共享处理器实际位于插件内，满足 Claude“不得 import 插件目录外文件”的加载约束；插件仍只经 `--plugin-dir` 会话加载。

## 启用（会话级，不改用户配置）

一个终端一个适配器目录；目录必须由当前用户创建，owner 为当前 uid，root/requests/responses 均不得 group/world 可写，且拒绝符号链接。
客户端还核验响应的 action/engine/term/requestId，身份不符一律 `response_invalid`。

```bash
ADAPTER_ROOT="$(mktemp -d)"
chmod 700 "$ADAPTER_ROOT"
mkdir -m 700 "$ADAPTER_ROOT/ipc"
export CODINGHUB_INPUT_ADAPTER_DIR="$ADAPTER_ROOT/ipc"
export CODINGHUB_INPUT_ADAPTER_ENABLE=1          # 仅探针/临时会话；配置里 enabled 仍为 false

# Claude：先复制自包含插件，避免引擎热加载在仓库写 .claude-plugin/types/
cp -R repo/scripts/input/adapters/claude "$ADAPTER_ROOT/claude"
claude --plugin-dir "$ADAPTER_ROOT/claude"

# pi：会话级加载扩展（另一个独立 ADAPTER_ROOT/ipc）
pi -e repo/scripts/input/adapters/pi/adapter.mjs
```

适配器自己从 `HC_TERMINAL_ID` 取终端地址（探针可用 `CODINGHUB_INPUT_ADAPTER_TERM` 覆盖），
在 `session.start` 写入 `state.json`；客户端必须看到 `term`/`engine` 都匹配才写请求。
`CODINGHUB_INPUT_ADAPTER_ENABLE=1` 只是绕过 `engines.json` 的默认关闭，不改变任何配置。

## 协议

```text
<dir>/state.json                 { version, engine, term, testedVersion, at }
<dir>/requests/<id>.json         客户端写入；适配器处理后删除
<dir>/responses/<id>.json        适配器写入；客户端读到后删除
```

请求：`{ id, version, term, engine, action, text?, expectText? }`。
响应：`{ ok, action, engine, term, reason?, exitCode?, ...结果 }`。
`id` 只允许 `[A-Za-z0-9._-]{1,80}`。超时即撤回请求，**绝不重发**；submit 超时额外返回
`uncertain:true, sideEffectPossible:true`，S5 禁止自动重试。响应竞争用独占创建，只有一个适配器能赢。
请求/响应与临时文件超过 60 秒会被清理，避免邮件正文长期留盘。state 仅含 term/engine/version 等非敏感元数据，
不承载邮件正文；正文请求/响应文件为 0600。客户端对 `submit` 额外多等 5 秒，其余动作按 `timeoutMs` 等。

## 动作语义

- `status`：只有 `idle` 放行；`busy`/`waiting`/未知一律 hold（退出 3）。
- `locate`/`copy`：只读当前输入框，返回逐字原文；空框为 `ready`，非空为 `draft`。
- `clear`：仅 `idle`；用 `fill('')` 替换后复读，空才 `cleared:true`，否则 `clear_failed`。
- `paste`：仅空框；`fill(text)` 后复读全等才成功；不一致 `paste_mismatch`，不重试。
- `submit`：**直接投递文本，不读/不清/不覆盖输入框里的人类草稿**。`text` 必填；
  `expectText` 核对的是要投的这封信（不是输入框内容）。Claude 默认 `wait:true` 忙时接受排队并立即返回；
  pi 忙时 `deliverAs:'followUp'`。响应区分 `accepted/queued/submitted`：followUp/忙时 wait 只算 queued，
  不得记成已提交。已被接受但缺 turn 证据时返回 `ok + uncertain`，调用方不得重发。
  queued 只是引擎接受排队，S5 必须等后续 turn/原生记录确认，不得直接记 delivered。

## 已知回退边界

- Claude `/clear` 会触发 `session.end` 且不再触发 `session.start`；适配器移除 state 并停止，后续客户端 fail closed，S5 必须回退 PTY，直到新进程重新加载插件。
- Claude 忙时排队Promise 的异步拒绝无法改成同步失败；queued 不是送达凭据，必须按上一条后续确认。
- state 是启动期非敏感元数据；若恰好遇到 `adapter_state_unreadable`，稍后重试状态读取即可，不得放宽文件校验。

## 版本锁

`claude/hooks/adapter.mjs` 导出 `CLAUDE_TESTED_VERSION = '2.1.333'`，`pi/adapter.mjs` 导出
`PI_TESTED_VERSION = '1.6.0'`。换版本时先对照
`plugin-authoring/types/claude-code.d.ts`（Claude）与 `dist/core/extensions/types.d.ts`（pi）
重新核对 `prompt.read/fill/submit`、`fs.*`、`clock.every`、`session.info`、`sendUserMessage`。
