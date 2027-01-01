# ovis-copilot-reader

Pure-Rust port of the GitHub Copilot CLI transcript reader, process-owned session store, and dialog/record matchers from Ovis (`copilot.ts`, `copilot-store.ts`, `dialogs/copilot-question.ts`, `dialogs/copilot-record.ts`).

## Modules

- `copilot` — Transcript record parsing (`copilot_records`, `parse_copilot_transcript`), interned picture extraction (`copilot_prompt_pictures`, `copilot_prompt_opens`, `copilot_image`), set-aside placeholders (`copilot_set_aside`), HMAC-SHA256 signed offset tool-output lookups (`copilot_offset_output`), and bounded legacy output scanning (`copilot_output`).
- `copilot_store` — Canonical safe file opening (`open_copilot_file`), Linux `/proc` process-owned foreground log tracking with rotation/truncation/metadata verification (`read_copilot_process_session`, `copilot_process_session`), held session marker scanning (`held_sessions`), terminal ownership checks (`copilot_terminal_owner`), parent-to-child handoff verification (`copilot_handoff_session`), and unwritten/resume helpers.
- `dialogs::copilot_question` — Live single-choice question panel detection (`copilot_question`, `copilot_other_editor`, `copilot_question_command`, `readers`).
- `dialogs::copilot_record` — Pending approval (`CopilotRecord`) and `ask_user` (`CopilotAskRecord`) session-record matchers.
- `error` — Strongly typed `CopilotReaderError`.

## Example

```rust
use ovis_copilot_reader::{
    CopilotAskRecord, parse_copilot_transcript,
};
use ovis_dialogs_registry_records::record::AgentRecord;

let jsonl = concat!(
    r#"{"type":"user.message","timestamp":"2026-10-21T00:00:00Z","data":{"content":"Hello"}}"#, "\n",
    r#"{"type":"assistant.message","timestamp":"2026-10-21T00:00:01Z","data":{"content":"Hi there!","phase":"final_answer"}}"#, "\n",
);

let turns = parse_copilot_transcript(jsonl, None, None).expect("valid transcript");
assert_eq!(turns.len(), 2);
assert_eq!(turns[1].parts[0]["text"], "Hi there!");

let ask_jsonl = r#"{"type":"tool.execution_start","data":{"toolName":"ask_user","toolCallId":"ask-1","arguments":{"question":"Pick one?","choices":["A","B"]}}}"#;
let pending = CopilotAskRecord.pending(ask_jsonl).expect("pending ask");
assert_eq!(pending.id, "ask-1");
assert_eq!(pending.command, r#"["Pick one?",["A","B"]]"#);
```
