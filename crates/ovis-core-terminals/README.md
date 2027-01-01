# `ovis-core-terminals`

1:1 Rust port of Ovis `v0.5.16` `server/core/terminals.ts` and `server/core/terminal-process.ts`: terminal pane attachment registry, output flow-control window & replay buffer, attach-process refusal/takeover/read-race state machine, and deterministic virtual-timer coordination.

## 做什么 / 不做什么

- **做什么**：
  - 管理多客户端共享的终端窗格附着（`Pty`、`Core`、`Mirror` 及 Windows 原生 `Fit` 租约）、创建/关闭/迁移（`pane_moved`）、尺寸驱动与释放（`resize` / `release-size`）、焦点与输入守卫（`sight` / `SightingFacts`）。
  - 实现 `terminal-process` 进程探测、启动探针应答（`AttachStartupProbes`）、反显归一化（`AttachReverseVideo`）、接管诊断缓冲（`AttachOutputTail`）、同步帧网格解析（`screen_grid`）、读竞争指数退避重试、占位/接管（`attach_held` / `--takeover`）与断流恢复（`relookup`）状态机。
  - 提供确定性流控窗口（`OutputWindow`）、UTF-8 安全回放缓冲（`ReplayBuffer`）与 herdr-core 首屏合批（`AttachBatch`）。
  - 执行 **9 引擎裁剪**（`SupportedEngine` 仅保留 `agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`，其余引擎一律返回 `None` 走通用兜底）。
- **不做什么**：
  - 不直接启动宿主子进程、不访问真实 Unix Socket / 网络 / 文件系统，也不绑定真实操作系统定时器；所有外部依赖均通过 `ProcessProbe`、`CommandRunner`、`Clock`、`ConversationWatcher`、`ZstdCompressor` 与 `RegistryCallbacks` trait 注入。

## 主要输入与返回值

- **输入**：
  - 配置与依赖：`TerminalRegistryConfig`、`VirtualClock`、`ProcessProbe`、`CommandRunner`、`ConversationWatcher`、`RegistryCallbacks`。
  - 客户端协议帧：`AttachRequest`、`ResizeRequest`、`ConversationWatchRequest`、`PtyAckRequest`、`ConversationDeltaFrame`，以及 `handle_take_over` / `handle_detach` / `handle_release_size`。
  - 进程事件与纯函数输入：`on_pty_data` / `on_core_data` / `on_core_paint_end` / `on_pty_exit` / `on_mirror_data` / `on_fit_frame` / `advance_time_ms`；纯函数 `valid_geometry`、`attach_screen_started`、`refusal_line_start`、`screen_grid`、`pane_grid`、`terminal_info_for`。
- **返回值**：
  - 变更与校验接口返回 `Result<T, TerminalError>`；协议帧处理同时向客户端队列发送对应的 `ServerMessage`（`PtyData`、`PaneGeometry`、`InputReady`、`OutputRecovering`、`AttachResumed`、`PtyExit`、`ConversationChanged`、`ConversationDelta`、`Error`）。
  - 只读视图：`attachment_views()` 返回 `IndexMap<PaneId, AttachmentView>`；`sight()` / `sighting_facts()` 返回输入守卫快照。

## 错误类型（`TerminalError`）

| 变体 | 协议错误码 | 说明 |
| --- | --- | --- |
| `InvalidGeometry` | `invalid_geometry` | `cols`/`rows` 非 `1..=1000` 的有限整数 |
| `InvalidFlowControl` | `invalid_flow_control` | `flow_control` 非 `"ack"` |
| `InvalidConversationWatch` | `invalid_conversation_watch` | `pane_id` 为空或纯 JS 空白 |
| `TooManyConversationWatches` | `too_many_conversation_watches` | 超出单连接 32 个 detached watch 上限 |
| `NotAttached` | `not_attached` | 非 detached 订阅但客户端未附着该窗格 |
| `ReadOnly` | `read_only` | `observe` 只读连接尝试 `resize` 或 `take-over` |
| `InvalidAck` | `invalid_ack` | `pty-ack` 偏移量越界或非法 |
| `PaneNotFound` / `PaneNotRestored` / `NoTerminal` | `pane_not_found` / `pane_not_restored` / `no_terminal` | 快照中窗格缺失、未恢复或无终端 ID |
| `ServerStopped` | `server_stopped` | 注册表在创建附着期间已停止 |
| `ProcessProbeFailed` / `CommandFailed` | `attach_failed` / 自定义码 | 可执行文件探测失败或子进程启动失败 |
| `AttachHeld` / `InputNotReady` | `attach_held` / `input_not_ready` | 独占附着槽被占用或输入未就绪 |
| `InvalidStateTransition` / `UnknownClient` / `Io` | `invalid_state_transition` / `unknown_client` / `io_error` | 非法生命周期转换、未知客户端或底层 I/O 错误 |

## 前置条件

- 调用协议帧处理前需先通过 `TerminalRegistry::add_client` 注册客户端。
- 所有时间推进均通过 `VirtualClock` 与 `advance_time_ms` 驱动；Rust 源码严禁使用 `unsafe` 与 `char::is_whitespace()`（空白判断统一使用 `crate::js_blank`）。

## 最小可运行示例

以下示例与 `src/lib.rs` 文档测试一致，可直接通过 `cargo +1.94.1 test --doc --offline --locked -p ovis-core-terminals` 编译运行验证：

```rust
use ovis_core_terminals::error::{SupportedEngine, TerminalError};
use ovis_core_terminals::protocol::{
    AttachRequest, ClientState, HerdrPane, ServerMessage, SessionSnapshot,
};
use ovis_core_terminals::terminal_process::{attach_screen_started, screen_grid};
use ovis_core_terminals::terminals::{
    valid_geometry, TerminalRegistry, TerminalRegistryConfig,
};
use ovis_core_terminals::traits::{
    CommandRunner, ConversationMonitorConfig, CoreSpawnSpec, MemoryConversationWatcher,
    MirrorSpawnSpec, ProcessProbe, PtySpawnSpec, RecordingCallbacks, SessionCommand,
    VirtualClock, WindowsControlSpec,
};

struct InMemoryProbe;
impl ProcessProbe for InMemoryProbe {
    fn terminal_attach_supported(&mut self) -> Result<bool, TerminalError> { Ok(true) }
    fn session_snapshot(&mut self, _: Option<u64>) -> Result<SessionSnapshot, TerminalError> {
        Ok(SessionSnapshot {
            panes: vec![HerdrPane {
                pane_id: "pane-1".into(),
                terminal_id: Some("term-1".into()),
                restore_error: None,
                grid: None,
                cwd: Some("/workspace".into()),
                title: Some("codex".into()),
                engine: Some("codex".into()),
                focused: true,
            }],
            layouts: vec![],
        })
    }
    fn which(&mut self, _: &str, _: &str, _: &str) -> Result<Option<String>, TerminalError> {
        Ok(Some("/usr/local/bin/herdr".into()))
    }
    fn native_control(&mut self, _: &str) -> Result<Option<String>, TerminalError> { Ok(None) }
    fn is_core_runtime(&self) -> bool { false }
}

#[derive(Default)]
struct InMemoryRunner { next_id: u64 }
impl CommandRunner for InMemoryRunner {
    fn spawn_pty(&mut self, _: PtySpawnSpec) -> Result<u64, TerminalError> {
        self.next_id += 1; Ok(self.next_id)
    }
    fn spawn_core(&mut self, _: CoreSpawnSpec) -> Result<u64, TerminalError> {
        self.next_id += 1; Ok(self.next_id)
    }
    fn spawn_mirror(&mut self, _: MirrorSpawnSpec) -> Result<u64, TerminalError> {
        self.next_id += 1; Ok(self.next_id)
    }
    fn spawn_windows_control(&mut self, _: WindowsControlSpec) -> Result<u64, TerminalError> {
        self.next_id += 1; Ok(self.next_id)
    }
    fn control(&mut self, _: u64, _: SessionCommand) -> Result<bool, TerminalError> { Ok(true) }
    fn pane_read(&mut self, _: &str) -> Result<String, TerminalError> { Ok(String::new()) }
    fn pane_send_text(&mut self, _: &str, _: &str) -> Result<(), TerminalError> { Ok(()) }
}

fn main() -> Result<(), TerminalError> {
    assert!(valid_geometry(80.0, 24.0).is_some());
    assert_eq!(SupportedEngine::parse("codex"), Some(SupportedEngine::Codex));
    assert_eq!(SupportedEngine::parse("devin"), None);
    assert!(attach_screen_started("\x1b[?1049h\x1b[2J\x1b[1;1Hpane text"));
    assert_eq!(
        screen_grid("\x1b[1;1Hhello\x1b[2;1Hworld").map(|g| (g.cols, g.rows)),
        Some((5, 2))
    );

    let mut reg = TerminalRegistry::new(
        TerminalRegistryConfig::default(),
        VirtualClock::new(1_000),
        InMemoryProbe,
        InMemoryRunner::default(),
        MemoryConversationWatcher::new(ConversationMonitorConfig::default()),
        RecordingCallbacks::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &AttachRequest {
        pane_id: "pane-1".into(),
        cols: 80.0,
        rows: 24.0,
        keep_size: false,
        windows_fit: false,
        flow_control: Some("ack".into()),
        compress: None,
        receipt_resume_id: None,
    })?;
    reg.on_pty_data("pane-1", 1, "\x1b[?1049h\x1b[2J\x1b[1;1Hready");
    assert!(reg.clients["c1"]
        .sent_frames
        .iter()
        .any(|f| matches!(f, ServerMessage::InputReady { ready: None, .. })));
    Ok(())
}
```
