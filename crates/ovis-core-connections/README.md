# `ovis-core-connections`

1:1 deterministic Rust port of Ovis `v0.5.16` connection management (`server/core/connections.ts`), sidebar turn coalescing (`server/core/sidebar-turns.ts`), and the ACP keeper client session state machine (`server/acp/client.ts`).

## 做什么 / 不做什么

- **做什么**：
  - 管理 WebSocket 客户端连接状态、角色切换（`interact` / `observe`）、前台 Chat 路由判定（`chat_connected`）、`OUTPUT_HARD_BYTES` / `OUTPUT_LOW_BYTES` 背压预算与大帧豁免（excused frames）、最多 64 路 `watch_pane` 观测槽位队列，以及 `machine-event` 紧凑编码（`compact_agents`）与 `notify` 修订号补发。
  - 实现侧栏 `fap_working` 乐观工作提示归并（`SidebarTurns`）、15s 宽限期、epoch/agent 校验与 `checkpoint` 防过期读保护。
  - 实现 ACP Keeper JSON-RPC 客户端状态机（`KeeperClient`）：日志行解析与重放、权限审批（`pending` / `start_answer` / 抢答仲裁）、`tool_call` 元数据补全、9 引擎裁剪后的提问表单（`claude`, `codex`, `opencode`, `agy`）、流式 Delta 与指数退避重连。
- **不做什么**：
  - 不直接打开真实网络套接字、Unix Domain Socket、子进程或读取宿主机文件系统 / 系统墙钟；所有 I/O、存活检测与时钟均通过 Trait 注入。
  - 不保留 9 引擎（`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`）之外的专用分支（如 `gjc`）。

## 主要输入与返回值

- **连接管理（`connections::ConnectionManager`）**：输入 `ConnectionInit`、`SocketTransport`、`ConnectionHooks`、`Clock` 与 JSON 消息；返回 `ClientId`、`ConnectionInfo`、发送字节/排队状态（`i64`）、背压字节数（`backlog`）及授权结果 `Result<(), ConnectionError>`。
- **侧栏回合归并（`sidebar_turns::SidebarTurns`）**：输入 `SidebarDeps`、`SidebarSend`、`SessionSnapshot` 与 `StatusFrame`；返回 `Option<SendHandle>`、标注 `fap_working` 后的快照/帧，并通过 `SidebarDeps::publish` 发出重推帧。
- **ACP 客户端（`acp::KeeperClient`）**：输入 `KeeperTransport`、`KeeperLiveness`、`Clock`、NDJSON 数据块及请求/应答指令；返回 `RequestId` / `AnswerHandle` / `ReadyHandle`、状态 `AcpStatus`、待审批列表 `Vec<AcpApproval>` 与流式 `ConversationDeltaEvent`。

## 错误列表

- `ConnectionError`：`MissingState`（未知客户端 ID）、`PairingRequired`（配对门已关）、`DeviceRevoked`（设备已撤销）、`ReadOnly`（只读/观察模式）、`Transport`、`Serialization`、`WatchSpawnFailed`、`CompactAgents`、`Closed`、`InvalidParameter`。
- `AcpError`：`Disconnected`（连接断开或未就绪）、`RequestError { code, message }`（JSON-RPC 错误响应）、`Timeout { operation, timeout_ms }`（投递回执超时）、`Protocol`、`Transport`、`Closed`、`InvalidParameter`。

## 前置条件

- Rust 1.94+（2024 edition），`#![forbid(unsafe_code)]`，无 `build.rs`，零外部网络依赖。
- 调用方需实现对应注入 Trait（`Clock`、`SocketTransport` / `ConnectionHooks`、`SidebarDeps`、`KeeperTransport` / `KeeperLiveness`）并周期性调用 `tick()` 推进确定性定时器。

## 最小可运行示例

```rust
use ovis_core_connections::clock::ManualClock;
use ovis_core_connections::connections::{
    AttachedPane, ClientId, ClientRole, ConnectionHooks, ConnectionInit, ConnectionManager,
    Geometry, SocketTransport, WS_READY_STATE_OPEN,
};
use ovis_core_connections::error::ConnectionError;

struct MemSocket {
    sent: Vec<String>,
}

impl SocketTransport for MemSocket {
    fn ready_state(&self) -> u16 { WS_READY_STATE_OPEN }
    fn send(&mut self, data: &str) -> Result<i64, ConnectionError> {
        self.sent.push(data.to_owned());
        Ok(data.len() as i64)
    }
    fn buffered_amount(&self) -> usize { 0 }
    fn close(&mut self, _code: Option<u16>, _reason: Option<&str>) {}
}

struct NoopHooks;
impl ConnectionHooks for NoopHooks {
    fn start_watch(&mut self, _: ClientId, _: &str, _: Geometry) -> Result<u64, ConnectionError> { Ok(1) }
    fn kill_watch(&mut self, _: u64) {}
    fn on_pending_close(&mut self, _: ClientId) {}
    fn on_detach_claimed(&mut self, _: ClientId) {}
    fn on_drop_claims(&mut self, _: ClientId) {}
    fn on_relay_close(&mut self, _: ClientId, _: Option<u16>, _: Option<&str>) {}
    fn on_unwatch_device(&mut self, _: ClientId) {}
    fn on_unwatch_gate(&mut self, _: ClientId) {}
    fn on_unwatch_lock(&mut self, _: ClientId) {}
}

let clock = ManualClock::new(1_000);
let mut mgr = ConnectionManager::new(NoopHooks);
let id = mgr.register(ConnectionInit::default(), MemSocket { sent: Vec::new() });

// Configure foreground Chat visibility and verify driver authorization
mgr.data_mut(id).unwrap().conversation_interests.insert("pane-1".to_owned());
mgr.data_mut(id).unwrap().attached.insert(
    "pane-1".to_owned(),
    AttachedPane { keep_size: false, visible_cards: true, receipt_resume_id: None },
);
assert!(mgr.chat_connected("pane-1"));
assert!(mgr.authorize_socket(id).is_ok());

// Switching to Observe disables driving and foreground Chat card delivery
mgr.set_role(id, ClientRole::Observe).unwrap();
assert!(!mgr.chat_connected("pane-1"));
assert_eq!(mgr.authorize_socket(id), Err(ConnectionError::ReadOnly));
mgr.tick(&clock);
```
