# `ovis-core-composer-input`

Rust port of Ovis `server/core/composer.ts` and `server/core/input.ts` (Task 016, Crate 2), scoped strictly to the 12 retained engines (`agy`, `claude`, `codex`, `copilot`, `devin`, `grok`, `kimi`, `muse`, `omp`, `opencode`, `pi`, `zcode`) plus the `gemini` exception.

## Modules

- `composer`: Message framing (`submit_framing`, `pending_text`), agent shaping (`close_mention`, `close_backslash`, `model_switch_text`, `codex_takes_as_data`), identity & screen checks (`pending_identity`, `shows_live`, `free_agent_input`, `free_codex_input`, `free_claude_box`, `claude_box_reads`, `claude_dialog_closed`, `blocked_only_by_codex_queue`, `until_omp_reported`, `omp_starting_until`), and the injectable `Submitter` (`create_submit_text`).
- `input`: Per-pane serialized `InputLane` (`create_input_lane`) handling `input`, `keys` (with coalescing up to `MAX_WAITING_KEYS`), `secret`, and `insert` frames, plus `typed_into` LRU tracking (cap 256) and settle waits.
- `input_row`: Pruned ANSI screen parser (`screen_from_ansi`, `draws_colour`) and input-row/draft recognizers for the retained engines.
- `text_rules`: `without_trailing_breaks`, `secret_prompt`, `valid_secret`, `insert_text_problem`, and submit-outcome message constants.
- `error`: Strongly typed `ComposerError`, `InputDraftError`, `ClaudeDialogRefusal`, `refused_first_write`, and `pending_fault`.

## Quick Example

```rust
use ovis_core_composer_input::{
    close_backslash, close_mention, codex_takes_as_data, model_switch_text, pending_text,
    submit_framing,
};

assert_eq!(close_mention("check @src/lib.rs"), "check @src/lib.rs ");
assert_eq!(close_backslash(Some("pi"), "line\\"), "line\\ ");
assert_eq!(model_switch_text(Some("omp"), " /model "), "/switch");
assert!(codex_takes_as_data("explain this diff", "explain this diff"));
assert!(!codex_takes_as_data("see shot.png", "see shot.png"));

let framed = submit_framing("hello\r\nworld\n\n", "hello\rworld", false).unwrap();
assert_eq!(framed.text, "hello\nworld");
assert_eq!(pending_text("hello\r\n").unwrap(), "hello");
```

## Verification

```bash
cargo +1.94.1 fmt -p ovis-core-composer-input -- --check
cargo +1.94.1 clippy --offline -p ovis-core-composer-input --all-targets -- -D warnings
cargo +1.94.1 test --offline -p ovis-core-composer-input -q -- --test-threads=2
```
