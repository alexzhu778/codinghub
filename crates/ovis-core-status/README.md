# ovis-core-status

Rust port of Ovis `server/core/status.ts`: pane status aggregation, exit/close/focus/move/structural-change broadcast state machine, alert/push/webhook event dispatch, turn-end/completion/waiting-card reconciliation, Copilot activity/hook integration, and sidebar status tracking.

## Scope & Architecture

- **Reused Baseline-009 Crates**: Delegates completion tracking (`ovis-conv-aux::completion`), finish epoch/ID numbering (`ovis-conv-aux::finishes`), background wait windows (`ovis-pane-state::background_wait`), waiting-card reconciliation (`ovis-pane-state::card_waits`), sidebar turn coalescing (`ovis-core-connections::sidebar_turns`), task-agent classification (`ovis-acp-tasks::agent_tasks`), runtime capabilities (`ovis-agent-rules::capabilities`), and ECMAScript whitespace rules (`js-blank`).
- **Retained Engine Allowlist**: Supports all 12 dedicated engines (`agy`, `claude`, `codex`, `copilot`, `devin`, `grok`, `kimi`, `muse`, `omp`, `opencode`, `pi`, `zcode`) plus `gemini`. Pruned engines (`omo`, `gjc`, `letta`, `cmd`, `hermes`, `kiro`, `dsh-tui`, `droid`, `qwen`, `prime-agent`) are excluded.
- **Injectable Host & Decoupled Copilot Activity**: All clocks, broadcasts, push/webhook sinks, pending queues, browser tokens, process queries, and filesystem reads are injected via `StatusHubHost`. Copilot activity polling is decoupled through `CopilotActivityProvider`.

## Quick Example

```rust
use ovis_core_status::{
    AgentStatus, PushEvent, StatusHub, StatusHubConfig, StatusHubHost, StatusServerMessage,
};

struct SimpleHost {
    now: i64,
    frames: Vec<StatusServerMessage>,
    pushes: Vec<PushEvent>,
}

impl StatusHubHost for SimpleHost {
    fn now_ms(&self) -> i64 {
        self.now
    }
    fn broadcast(&mut self, msg: StatusServerMessage) {
        self.frames.push(msg);
    }
    fn push_event(&mut self, event: PushEvent) {
        self.pushes.push(event);
    }
}

let mut host = SimpleHost {
    now: 10_000,
    frames: Vec::new(),
    pushes: Vec::new(),
};
let mut hub = StatusHub::new(
    StatusHubConfig::default(),
    Box::new(|| Some("herdr-1".to_owned())),
    Box::new(|| false),
);

hub.on_status(&mut host, "w1:p1", AgentStatus::Working, Some("claude"), None, None)
    .expect("valid pane id");
hub.on_status(&mut host, "w1:p1", AgentStatus::Idle, Some("claude"), None, None)
    .expect("valid pane id");

assert!(matches!(
    host.frames.last(),
    Some(StatusServerMessage::PaneStatus {
        agent_status: AgentStatus::Done,
        ..
    })
));
```
