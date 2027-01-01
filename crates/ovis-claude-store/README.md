# `ovis-claude-store`

1:1 Rust port of Ovis `v0.5.16` `server/claude-store.ts` — Claude Code local session directory indexing, path safety & ownership verification, injectable process/environment/clock abstractions, and conversation metadata resolution.

## What It Does

- **Project directory & path safety**: Encodes working directories to Claude Code project folder names (`claude_project_dir`, UTF-16 code units + Java `hashCode` base-36 suffix for paths > 200 chars), validates custom project folder names (`claude_project_dir_name`, blocking path traversal and Windows reserved device names), and normalizes store keys (`claude_store_key`, `claude_store_of`).
- **Process & CLI inspection**: Identifies Claude Code processes across Linux/macOS/Windows (`is_claude_process`), parses `claude attach` invocations (`claude_attach_args`), builds safe `--resume` command lines (`claude_resume_argv`), parses Darwin `KERN_PROCARGS2` / `kern.proc.pid` buffers (`proc_args_environment`, `proc_start_time`), and extracts `CLAUDE_CONFIG_DIR` from `ps` output (`config_dir_in_ps_line`).
- **Session, job, and transcript resolution (`ClaudeStore<R>`)**: Resolves live PID session records (`claude_process_session*`, `claude_foreground_session`, `claude_foreground_waiting`), background job & attach-client sessions (`claude_job_session`, `claude_attached_job`), multi-cwd / `/branch` / `continuedIn` / `/resume` transcript files (`claude_transcript_file`), restored paste verification (`claude_restored_paste`), owned session temp dirs (`claude_session_temp_dir`), and Windows/Linux/macOS process-store discovery (`process_claude_source`, `pane_claude_source`, `win_claude_record_only_in`, `win_claude_processes`).
- **Injectable runtime**: All filesystem metadata, `/proc` reads, environment queries, process tables, and clocks are abstracted via `ClaudeStoreRuntime` (with `LocalRuntime` for production and deterministic in-memory test doubles for unit/differential tests).

## What It Does Not Do

- Does not spawn Claude Code or manage PTYs, sockets, or network connections.
- Does not parse full transcript conversation turns or subagent trees (delegated to `ovis-claude-transcript` and `ovis-claude-subagents`).
- Does not handle non-Claude agent stores.

## Main Inputs & Return Values

| Entry Point | Main Inputs | Return Value |
| --- | --- | --- |
| `claude_project_dir(cwd)` | Working directory path (`&str`) | Encoded Claude project folder name (`String`) |
| `claude_project_dir_name(raw, has_config_dir)` | Raw env value (`Option<&str>`), config-dir flag (`bool`) | Validated folder name (`Option<String>`) |
| `is_claude_process(candidate)` | `ProcessCandidate { name, argv0, argv }` | `bool` |
| `claude_attach_args(argv)` | `Option<&[String]>` | `Option<ClaudeAttach>` |
| `claude_resume_argv(argv, session_id, file_exists)` | Original argv, session UUID, file existence predicate | `Option<Vec<String>>` |
| `ClaudeStore::claude_process_session(home, pid, config_dir)` | Home path, PID, optional config dir | `Result<Option<String>, ClaudeStoreError>` |
| `ClaudeStore::claude_transcript_file(session_id, cwds, store, opts)` | Session ID, candidate cwds, optional `StoreLocation`, `TranscriptOptions` | `Result<Option<String>, ClaudeStoreError>` |
| `ClaudeStore::claude_restored_paste(processes, box_text, sent, pane_home)` | Pane processes, prompt box text, sent text, optional pane home | `bool` |

## Error Types (`ClaudeStoreError`)

- `ClaudeStoreError::AmbiguousStore { home, candidates }` — Multiple candidate Claude stores hold conflicting live records for the same PID.
- `ClaudeStoreError::UnreadableRecord { path, detail }` — A PID session record or job state file exists but cannot be safely read (e.g. `EACCES`, symlink, FIFO, or directory when `UnreadablePolicy::Throw` is active).
- `ClaudeStoreError::InvalidArgument(String)` — Invalid caller argument (e.g. non-positive PID or malformed session identifier).
- `ClaudeStoreError::PathOutOfBounds { path, reason }` — Path escapes the expected store root, traverses an untrusted symlink, or fails ownership checks.
- `ClaudeStoreError::InvalidFormat { path, detail }` — File exists but violates the expected JSON or binary structure.
- `ClaudeStoreError::Io { path, source }` — Underlying non-ignorable I/O failure.

## Preconditions

- `src/` enforces `#![forbid(unsafe_code)]` and uses `js_blank` for JavaScript whitespace semantics.
- Callers on production hosts use `ClaudeStore::new(LocalRuntime::new())`; tests and sandboxed callers should inject a custom `ClaudeStoreRuntime` with temporary directories and zero external subprocesses.

## Minimal Runnable Example

```rust
use ovis_claude_store::{
    ClaudeStore, LocalRuntime, claude_attach_args, claude_project_dir, claude_resume_argv,
};

fn main() {
    // 1. Encode a working directory into Claude Code's project folder name
    assert_eq!(claude_project_dir("/home/u/my_project"), "-home-u-my-project");

    // 2. Parse a `claude attach` command line
    let argv: Vec<String> = ["claude", "--model", "opus", "attach", "dc5643bd"]
        .into_iter()
        .map(String::from)
        .collect();
    let attach = claude_attach_args(Some(&argv)).expect("valid attach invocation");
    assert_eq!(attach.r#ref, "dc5643bd");
    assert!(attach.behind_options);

    // 3. Build a `--resume` argv preserving safe options
    let resume = claude_resume_argv(
        &["claude".into(), "--model".into(), "opus".into()],
        "0b8e6f0e-8d3f-4c1a-9a53-6c2b7a1d9e42",
        |_| true,
    )
    .expect("resumable argv");
    assert_eq!(
        resume,
        vec![
            "claude",
            "--model",
            "opus",
            "--resume",
            "0b8e6f0e-8d3f-4c1a-9a53-6c2b7a1d9e42"
        ]
    );

    // 4. Construct a store backed by the local runtime
    let store = ClaudeStore::new(LocalRuntime::new());
    store.forget_claude_sessions();
}
```
