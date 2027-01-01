# ovis-prompt-detect

Pure-Rust (`#![forbid(unsafe_code)]`) port of Ovis `v0.5.16` `server/prompt.ts` Part 1: 9-engine prompt detection, terminal screen/dialog parsing, per-asking fingerprinting, waiting-state determination, draft/suggestion helpers, and shared state-machine types for `ovis-prompt-answer`.

## What It Does / Does Not Do
- **Does**: Assembles the full 9-engine dialog reader registry (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`), parses interactive prompts (`parse_interactive_prompt`, `parse_prompt_full`), detects Codex collapsed queues and Claude input boxes, manages deterministic per-asking identity and settling state (`PromptTracker`), classifies waiting cards (`waiting_kind_of`, `waiting_card`), binds approval-hub and Claude plan-file payloads, parses Claude/OMP suggestions and drafts, classifies Pi slash/shell commands (`pi_runs_command`), and provides the injectable `PromptDetectHost` trait for `read_known_prompt`, `fallback_card`, `read_prompt`, `current_prompt`, and `shown_prompt_text`.
- **Does Not**: Execute keystroke plans, send terminal keys, serve HTTP routes, or support pruned engines (`omo`, `kiro`, `cmd`, `copilot`, `letta`, `dsh`, `gjc`, `hermes`, `devin`, `muse`). Answer routing lives in `ovis-prompt-answer`.

## Main Inputs, Return Values & Errors
- **Parsing**: `parse_interactive_prompt(agent, screen, sent, working) -> Option<InteractivePrompt>`, `parse_prompt_full(...) -> Option<ParsedPrompt>`, `codex_questions_collapsed(screen) -> bool`, `claude_input_box_ends_screen(screen) -> bool`.
- **Orchestration**: `read_prompt(host, tracker, opencode_state, pane_id, options, now_ms) -> Result<ReadPromptResult, PromptDetectError>`, `waiting_card(...) -> WaitingCardOutcome`, `current_prompt(...) -> Result<Option<CurrentPromptResult>, PromptDetectError>`.
- **State & Binding**: `PromptTracker` (`asked`, `asking_answered`, `waiting_asking_id`, `prune_panes`), `with_held_permission`, `with_plan_file`, `waiting_kind_of`.
- **Errors**: `PromptDetectError` (`UnsupportedEngine`, `PaneNotFound`, `InvalidInput`, `Aborted`, `Stale`, `OpenCode`, `Backend`, `Io`, `Json`).

## Prerequisites
- Rust `1.94.1` (edition 2021), workspace baseline crates from `基线-007` and `ovis-approvals-hub`.

## Example

```rust
use ovis_prompt_detect::{
    PromptTracker, WaitingKind, parse_prompt_full, validate_supported_engine, waiting_kind_of,
};

assert_eq!(validate_supported_engine("claude").ok(), Some("claude"));
assert!(validate_supported_engine("kiro").is_err());

let rule = "─".repeat(60);
let screen = [
    rule.as_str(),
    " ☐ Setup",
    "",
    "│ Which setup?",
    "",
    "❯ 1. Automated",
    "     Use the prepared script.",
    "  2. Manual",
    "  3. Type something.",
    rule.as_str(),
    "  4. Chat about this",
    "",
    "Enter to select · ↑/↓ to navigate · Esc to cancel",
]
.join("\n");

let parsed = parse_prompt_full("claude", &screen, None, false).expect("parsed claude question");
assert_eq!(waiting_kind_of(&parsed), Some(WaitingKind::Question));
assert_eq!(parsed.prompt.options.len(), 2);

let mut tracker = PromptTracker::new("run001");
let stamped = tracker.asked("p1", Some(parsed), None, 0).expect("stamped");
assert_eq!(stamped.asking_n, 1);
assert_eq!(stamped.prompt.id.len(), 12);
```
