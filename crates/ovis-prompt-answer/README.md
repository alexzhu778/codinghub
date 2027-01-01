# ovis-prompt-answer

Pure-Rust (`#![forbid(unsafe_code)]`) port of Ovis `v0.5.16` `server/prompt.ts` Part 2 and complete `prompt.ts` facade aggregating `ovis-prompt-detect`: 9-engine answer routing, key-plan generation and guarded execution, held-approval / ACP / OpenCode / Codex / Pi / Claude native answering, card lifecycle management, and HTTP request/response shaping.

## What It Does / Does Not Do
- **Does**: Computes terminal key plans (`answer_keys`) for all 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`), routes answers via `answer_prompt` and `handle_prompt_request` (`GET /api/pane/prompt`, `POST /api/pane/prompt/answer`), executes guarded key plans and `InteractionPlan`s, navigates multi-step forms (`handle_native_step_navigation`, `handle_tab_navigation`), opens/closes Codex async queues (`open_queued_question`, `close_queue`), answers held `ApprovalHub` permissions/questions, ACP prompts (`answer_acp_prompt`), OpenCode permissions/forms (`answer_opencode_permission`, `answer_opencode_form`), Codex served asks, Pi ask-user forms, and Claude model-switch confirmations (`confirm_claude_model_switch`), and re-exports the full `ovis-prompt-detect` facade.
- **Does Not**: Perform real network, PTY, or subprocess I/O (all I/O, clock, and sleep calls are injected via `PromptAnswerHost`), or support pruned engines (`omo`, `kiro`, `cmd`, `copilot`, `letta`, `dsh`, `gjc`, `hermes`, `devin`, `muse`).

## Main Inputs, Return Values & Errors
- **Key Planning**: `answer_keys(parsed, answer) -> Result<Vec<AnswerStep>, PromptAnswerError>`, `single_line_inline_editor(responder) -> bool`.
- **Answer Routing**: `answer_prompt(host, tracker, opencode_state, body, options) -> Result<AnswerPromptOutcome, PromptAnswerError>`, `confirm_claude_model_switch(...) -> Result<Option<ClaudeModelSwitchOutcome>, PromptAnswerError>`, `read_request_card(...) -> Result<Option<InteractivePrompt>, PromptAnswerError>`.
- **HTTP Facade**: `handle_prompt_request(host, tracker, opencode_state, request, options) -> Option<PromptHttpResponse>`, `format_answer_log_line(entry) -> String`.
- **Errors**: `PromptAnswerError` (`InvalidAnswer`, `MissingPaneId`, `InvalidJson`, `MethodNotAllowed`, `UnsupportedEngine`, `PromptChanged`, `KeyRefused(KeyRefusalReason)`, `ServiceUnavailable`, `ReplyUnconfirmed`, `ReplyFailed`, `Herdr`, `Detect`, `ApprovalHub`, `CodexApprovals`, `Backend`).

## Prerequisites
- Rust `1.94.1` (edition 2021), workspace Crates 1–3 (`ovis-approvals-hub`, `ovis-approvals-codex`, `ovis-prompt-detect`), and `基线-007` baseline crates.

## Example

```rust
use ovis_prompt_answer::{answer_keys, parse_prompt_full, PromptAnswer};

let rule = "─".repeat(60);
let screen = [
    rule.as_str(),
    " ☐ Setup",
    "",
    "│ Which setup?",
    "",
    "❯ 1. Automated",
    "  2. Manual",
    "  3. Type something.",
    rule.as_str(),
    "  4. Chat about this",
    "",
    "Enter to select · ↑/↓ to navigate · Esc to cancel",
]
.join("\n");

let parsed = parse_prompt_full("claude", &screen, None, false).expect("parsed prompt");
let answer = PromptAnswer {
    pane_id: "p1".to_string(),
    prompt_id: parsed.prompt.id.clone(),
    option_index: Some(1),
    ..PromptAnswer::default()
};

let steps = answer_keys(&parsed, &answer).expect("valid answer keys");
let keys: Vec<&str> = steps
    .iter()
    .flat_map(|s| s.keys.iter().flatten().map(String::as_str))
    .collect();
assert_eq!(keys, vec!["down", "enter"]);
```
