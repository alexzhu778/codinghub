# `ovis-opencode-runtime`

1:1 Rust port of Ovis `v0.5.16` OpenCode service discovery (`server/opencode-service.ts`) and OpenCode subagent tracking (`server/opencode-subagents.ts`).

## 做什么 / 不做什么

- **做什么**
  - **OpenCode 服务发现与 HTTP/SSE 协议客户端 (`service`)**：读取并校验 `service.json`（常规文件、≤ 64 KiB、仅信任 `http://127.0.0.1` / `http://[::1]`、PID 存活探测）、stat 变更缓存与 5 秒 `/api/info` 验证缓存、Basic 鉴权头、待回答问题表单列表/回复、目录命令与技能列表、SSE 事件块解析与指数退避重连状态机、会话命令/压缩提交，以及 OpenCode 2.x.y 权限请求查询/shell 工具输入补全/回复。
  - **OpenCode 子代理树追踪与详情裁剪 (`subagents`)**：通过 `OpenCodeStore` / `OpenCodeStoreOpener` trait 抽象底层存储，支持分页扫描子会话与父会话 `subagent` 调用/后台通知（含 48-bit `msg_` 命名时序与 `/undo` revert 边界）、后台 shell 命令合并、状态推导（`running` / `completed` / `failed` / `cancelled` / `lost`）、有界详情读取（复用 `ovis-claude-subagents::fit_detail` 与 `DETAIL_LIMITS`），以及多 pane 增量状态追踪器 `OpencodeSubagentStatus`。
- **不做什么**
  - 不发起真实公网/本地网络连接，不拉起任何外部宿主进程（HTTP/SSE、PID 探测、时钟、底层存储均通过 trait 注入）。
  - 不包含 `unsafe` 代码、不使用 `build.rs`、不在 `src/` 中使用 `char::is_whitespace()`（统一使用 `js_blank`），并严格遵守 9 引擎范围（`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`）。

## 主要输入与返回值

- **服务发现与客户端 (`service`)**
  - 输入：`state_dir: &Path`、`OpenCodeServiceConfig`、`&dyn ProcessProbe`、`&dyn HttpTransport`、`&dyn Clock`、`session_id: &str`、`directory: &str`。
  - 返回：`Result<OpenCodeServiceConfig, OpenCodeRuntimeError>`、`Option<OpenCodeService>`、`Option<Vec<OpenCodeFormInfo>>`、`Option<OpenCodeCatalog>`、`Option<OpenCodeEvent>`、`OpenCodeCommandAnswer`、`OpenCodeReplyResult`、`Option<Vec<OpenCodePermissionRequest>>`。
- **子代理追踪与详情 (`subagents`)**
  - 输入：`&dyn OpenCodeStore` / `&dyn OpenCodeStoreOpener`、`session_id: &str`、`live: bool`、`now: i64`、`service_start: Option<i64>`、`detail: bool`、`parent_ends: bool`、`&[OpenCodePane]`。
  - 返回：`Result<OpencodeSubagentState, OpenCodeRuntimeError>`、`Option<OpencodeSubagentState>`、`OpencodeAgentDetailResult`（含 `BackgroundAgentDetailData` 或 `OpencodeAgentDetailRefusal`）、`Option<TasksOfResult>`。

## 错误列表 (`OpenCodeRuntimeError`)

| 变体 | 含义 |
| --- | --- |
| `Io` / `Json` | 文件 I/O 或 JSON 编解码失败 |
| `NotRegularFile` / `ServiceFileTooLarge` | `service.json` 不是常规文件（如 FIFO）或超过 64 KiB |
| `InvalidServiceConfig` / `UntrustedServiceUrl` | 缺少必填字段或 URL 非受信任回环 `http://127.0.0.1` / `http://[::1]` |
| `ProcessNotRunning` | `service.json` 中记录的 PID 未存活 |
| `HttpTransport` / `HttpStatus` / `ResponseTooLarge` / `RequestAborted` / `RequestTimeout` | 传输层失败、非 2xx 响应、响应体超限、调用方取消或超时 |
| `InvalidResponseShape` / `ServiceVerificationFailed` / `UnsupportedPlatform` | 响应不符合固定接口形态、`/api/info` 校验失败或 Windows 未显式开启 |
| `SseBufferOverflow` | SSE 缓冲区超过 4 MiB |
| `StoreUnavailable` / `StoreBusy` / `StoreQuery` | 底层存储不可用、瞬时锁冲突或查询失败 |
| `UnsupportedEngine` | 引擎不在 9 引擎允许列表中 |

## 前置条件

- Rust 1.94.1（Edition 2024），离线依赖已就绪（直接复用基线 `js-blank`、`ovis-claude-subagents`、`ovis-grok-omp-acp-readers` 等 crate）。
- 生产环境接入时由调用方提供 `HttpTransport`、`ProcessProbe`、`Clock` 与 `OpenCodeStoreOpener` 实现；测试与无 IO 场景可直接使用内置 `InMemoryOpenCodeStore` 与 `InMemoryStoreRegistry`。

## 最小可运行示例

```rust
use std::collections::BTreeMap;
use std::path::Path;
use ovis_opencode_runtime::{
    InMemoryMessageRow, InMemoryOpenCodeStore, InMemorySessionRow, OpenCodeRuntimeError,
    ProcessProbe, ProcessProbeStatus, opencode_auth_header, opencode_state_dir,
    parse_opencode_event, parse_service_config_json, read_subagents,
};

struct AlwaysAlive;
impl ProcessProbe for AlwaysAlive {
    fn probe_pid(&self, _pid: u64) -> ProcessProbeStatus {
        ProcessProbeStatus::Alive
    }
}

fn main() -> Result<(), OpenCodeRuntimeError> {
    // 1. 解析 state 目录、service.json、鉴权头与 SSE 事件块
    let dir = opencode_state_dir(&BTreeMap::new(), Path::new("/home/user"));
    assert_eq!(dir, Path::new("/home/user/.local/state/opencode"));

    let cfg = parse_service_config_json(
        r#"{"url":"http://127.0.0.1:49374","pid":4242,"password":"secret","version":"2.0.32"}"#,
        &AlwaysAlive,
    )?;
    assert_eq!(cfg.port, 49374);
    assert!(opencode_auth_header(&cfg.password).starts_with("Basic "));

    let ev = parse_opencode_event("data: {\"type\":\"skill.updated\",\"created\":5,\"data\":{}}");
    assert_eq!(ev.map(|e| e.event_type).as_deref(), Some("skill.updated"));

    // 2. 在内存存储中追踪运行中的子代理会话
    let mut store = InMemoryOpenCodeStore::new();
    let now = 1_792_843_200_000_i64;
    store.insert_session(InMemorySessionRow {
        rowid: 0, id: "ses_parent".into(), parent_id: None, title: Some("Parent".into()),
        agent: Some("build".into()), model: None, revert: None,
        time_created: now - 60_000, time_updated: now - 60_000, time_archived: None,
    });
    store.insert_session(InMemorySessionRow {
        rowid: 0, id: "ses_child".into(), parent_id: Some("ses_parent".into()),
        title: Some("index repo".into()), agent: Some("explore".into()), model: None, revert: None,
        time_created: now - 10_000, time_updated: now - 10_000, time_archived: None,
    });
    store.insert_message(InMemoryMessageRow {
        id: "msg_000001".into(), session_id: "ses_child".into(), msg_type: "user".into(),
        seq: 2, time_created: now - 10_000, time_updated: now - 10_000,
        data: r#"{"text":"index the repo"}"#.into(),
    });

    let state = read_subagents(&store, "ses_parent", true, now, None, true, false)?;
    assert_eq!(state.running, 1);
    assert_eq!(state.tasks[0].id, "ses_child");
    Ok(())
}
```
