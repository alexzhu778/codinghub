# `ovis-codex-live-reader`

Layer 3 of the `ovis/server/codex.ts` Rust port: process/pane discovery traits, `CODEX_HOME` resolution, live rendered screen/transcript matching, incremental rollout reading, and a unified facade re-exporting Layer 1 (`ovis-codex-rollout-parser`) and Layer 2 (`ovis-codex-session-store`).

## What It Does / Does Not Do

- **Does**: Resolves a pane's active Codex processes (`codex_processes_of`, `pane_codex_process`, `windows_shell_codex`), determines its `CODEX_HOME` (`process_codex_home`, `pane_codex_home`, `pane_codex_home_placed`), resolves the active rollout with provenance (`codex_shown_rollout`, `codex_open_rollout`, `codex_transcript_path` returning `Served` / `Held` / `Inferred`), and reads growing rollout JSONL files incrementally (`CodexLiveReader::read_incremental_transcript`).
- **Does not**: Spawn real OS commands (`lsof`, `ps`), open network/IPC sockets, or mutate rollout files. All OS/Herdr/server probes are injected through `ProcessProbe`, `PaneProbe`, `ServedProbe`, and `CodexLiveEnv` (with `MockCodexLiveEnv` for deterministic tests).

## Inputs, Outputs & Errors

- **Inputs**: A `&dyn CodexLiveEnv`, pane ID, working directory (`cwd`), optional `CODEX_HOME` override, and `CodexTranscriptOptions`.
- **Outputs**: `PaneCodexHomePlacement`, `CodexProcessesResult`, `Option<CodexTranscript>` (`path` + `CodexTranscriptSource::{Served, Held, Inferred}`), and `Vec<ConversationTurn>`.
- **Errors (`CodexLiveReaderError`)**:
  - `Rollout(CodexRolloutError)` — Layer 1 JSONL/path boundary error.
  - `SessionStore(CodexSessionStoreError)` — Layer 2 store query or snapshot error.
  - `Herdr { code, message }` — Herdr pane/agent RPC failure (non-`agent_not_found`).
  - `StoreChanged(String)` — Codex thread store changed mid-read.
  - `Io { path, source }` — Rollout or store filesystem I/O failure.
  - `HistoryTextExceeded { path, limit }` — Scanned history text exceeded `HISTORY_TEXT`.
  - `InvalidInput(String)` — Invalid caller argument.

## Prerequisites

Rust 1.94+ (`edition = "2024"`). No external runtime binaries or network access required.

## Minimal Example

```rust
use ovis_codex_live_reader::{
    CodexLiveReader, CodexTranscriptOptions, CodexTranscriptSource, HeldRollouts,
    MockCodexLiveEnv, PaneProcessInfo, PaneProcessInfoProcess, HerdrPane,
};
use indexmap::IndexMap;
use tempfile::tempdir;

let dir = tempdir().expect("tempdir");
let sessions = dir.path().join("sessions/2026/12/13");
std::fs::create_dir_all(&sessions).expect("mkdir");
let rollout = sessions.join("rollout-2026-12-13T00-00-00-01a0c7a1-56d9-7e20-9f08-f7a2d973bc01.jsonl");
std::fs::write(&rollout, "{\"type\":\"session_meta\",\"payload\":{\"id\":\"01a0c7a1-56d9-7e20-9f08-f7a2d973bc01\"}}\n")
    .expect("write");
let canonical = std::fs::canonicalize(&rollout).expect("canon").to_string_lossy().into_owned();
let home = dir.path().to_string_lossy().into_owned();

let mut env = MockCodexLiveEnv::new(&home);
let pane: HerdrPane = serde_json::from_value(serde_json::json!({
    "pane_id": "p1",
    "agent": "codex",
    "agent_status": "idle",
    "cwd": "/repo"
})).expect("pane");
let proc_info = PaneProcessInfo {
    pane_id: "p1".into(),
    shell_pid: Some(100),
    foreground_process_group_id: Some(200),
    tty: None,
    foreground_processes: vec![PaneProcessInfoProcess {
        pid: 200,
        name: "codex".into(),
        argv: Some(vec!["codex".into()]),
        argv0: None,
        cmdline: None,
        cwd: Some("/repo".into()),
    }],
};
env.register_codex_pane(pane, Some(proc_info));
let mut held_map = IndexMap::new();
held_map.insert(canonical.clone(), "1:42".into());
env.held_rollouts.insert("200".into(), HeldRollouts {
    open: vec![canonical.clone()],
    held: held_map,
    complete: true,
});

let mut reader = CodexLiveReader::new();
let res = reader
    .codex_transcript_path(&env, "p1", "/repo", Some(&home), CodexTranscriptOptions::default(), None)
    .expect("resolve")
    .expect("found");
assert_eq!(res.path, canonical);
assert_eq!(res.how, CodexTranscriptSource::Held);
```
