# `ovis-conv-dispatcher`

Layer 3 of Ovis's conversation aggregator (`server/conversation.ts`), providing the unified facade over Layer 1 (`ovis-conv-normalize`) and Layer 2 (`ovis-conv-pagination`) strictly scoped to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).

## Capabilities

- **9-Engine Routing (`ConversationDispatcher`)**: Trait-injected (`PaneRuntime`, `EngineReader`) routing for `pane_transcript`, `pane_conversation`, `read_command_transcript`, `tool_output`, and `conversation_image`, rejecting unsupported engines with `ConvDispatcherError::UnsupportedEngine`.
- **Process & Store Primitives**: `agent_processes_checked`, `stopped_agent_job`, `hc_attach_word`, `claude_processes`, `claude_pane_pid`, `pane_process_roots`, `omp_session_store`, `omp_authorized_transcript`, and `resolve_omp_transcript`.
- **Asset & Command Readers**: `CommandTranscriptCache` (windowed overlap digests + Pi branch tracking), `transcript_tool_output`, `pi_tool_output`, `transcript_image`, `codex_prompt_image`, `codex_tool_image`, `pi_transcript_image`, and `omp_transcript_image`.
- **Push/Watch Coordinator**: `ConversationWatchCoordinator` enforcing attached/detached watch validation, shared monitor reference counts, and scoped live delta delivery.

## Example

```rust
use ovis_conv_dispatcher::{
    ConvDispatcherError, ConversationDispatcher, ConversationPage, DispatchOptions,
    InMemoryPaneRuntime, NativeTranscript, omp_session_store,
};
use ovis_pane_state::{AgentStatus, HerdrPane};

assert_eq!(
    omp_session_store("/home/u/.omp/agent/sessions/proj/s1.jsonl", "/home/u", false).as_deref(),
    Some("/home/u/.omp/agent/sessions")
);

let runtime = InMemoryPaneRuntime::new();
runtime.add_pane(HerdrPane {
    pane_id: "w1:p1".to_string(),
    workspace_id: "w1".to_string(),
    tab_id: "t1".to_string(),
    focused: true,
    cwd: Some("/work/proj".to_string()),
    foreground_cwd: None,
    agent: Some("hermes".to_string()),
    agent_status: AgentStatus::Idle,
    agent_session: None,
    agent_kind: None,
    agent_message: None,
});

let mut dispatcher = ConversationDispatcher::new(runtime);
let err = dispatcher.pane_transcript("w1:p1", None, &DispatchOptions::default());
assert!(matches!(err, Err(ConvDispatcherError::UnsupportedEngine(ref e)) if e == "hermes"));
let _ = (ConversationPage::default(), NativeTranscript::Acp { path: "acp".into() });
```
