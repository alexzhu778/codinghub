# `ovis-copilot-ops-and-skills`

Pure-Rust port of the four GitHub Copilot CLI operations, approval-hook, and skill-discovery modules from Ovis:

- **`foreground`** (`server/copilot-foreground.ts`): Read-only Linux `/proc` ownership proof, npm launcher/child collapse (`collapse_copilot_launcher`), JSON-RPC `Content-Length` framing (`RpcFrameDecoder`), and pooled foreground/activity queries (`ForegroundClientPool`) over injectable `ForegroundProcHost` and `RpcConnector` traits.
- **`activity`** (`server/copilot-activity.ts`): Display-only round-robin `CopilotActivity` sampler with bounded concurrency (max 4 in-flight reads), lifetime/herdr/terminal identity guards, and `apply()` snapshot annotation.
- **`approvals`** (`server/approvals/copilot.ts`): Decoupled `ApprovalAdapter` contract and `CopilotApprovalAdapter` (`COPILOT_APPROVALS`) supporting `--plugin-dir` hook generation (`plugin.json` + `hooks.json`), version gating (`1.0.109`–`1.x`), and `SessionStart`/`UserPromptSubmit`/`Stop`/`SessionEnd` event parsing.
- **`skills`** (`server/skills/copilot.ts`): Copilot CLI `1.0.105` builtin slash-command catalog, terminal-bare form metadata, and `discover_copilot_skills` built on `ovis-skills-scanner`.

## Example

```rust
use ovis_copilot_ops_and_skills::{
    ApprovalAdapter, COPILOT_APPROVALS, CopilotSessionEvent, CopilotTurnEvent,
    copilot_command_source, is_valid_session_id,
};
use serde_json::json;

assert!(COPILOT_APPROVALS.supports("1.0.109"));
assert!(!COPILOT_APPROVALS.supports("2.0.0"));

let stop = json!({
    "hook_event_name": "Stop",
    "session_id": "42eec6eb-dbb8-403b-a959-bad5a446e598",
    "transcript_path": "/tmp/events.jsonl",
});
assert_eq!(
    COPILOT_APPROVALS.turn(&stop),
    Some(CopilotTurnEvent::Ended {
        prompt: None,
        transcript: Some("/tmp/events.jsonl".to_string()),
    })
);
assert_eq!(
    COPILOT_APPROVALS.session(&stop),
    Some(CopilotSessionEvent::Session {
        session: "42eec6eb-dbb8-403b-a959-bad5a446e598".to_string(),
    })
);
assert!(is_valid_session_id("42eec6eb-dbb8-403b-a959-bad5a446e598"));

let source = copilot_command_source();
assert!(source.builtins.iter().any(|b| b == "fleet"));
assert!(source.agent_hidden.iter().any(|h| h == "rewind"));
```
