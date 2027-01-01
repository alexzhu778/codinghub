# `ovis-herdr-runtime-misc`

1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/{runtime,resume-report,terminal-env,machine-bridge,machine-scope,runtime-choice,runtime-file}.ts`, pruned to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).

## What It Does
- **Runtime orchestration (`runtime`, `runtime_choice`, `runtime_file`)**: Resolves `OVIS_RUNTIME`, tracks verified `hc` binaries with `HC_MOVED` recovery, hardens state directories (`0o700`), reads host TUI/core traces, atomically saves/rolls back `runtime-<port>.json`, and wires `start_herdr_core_adapter` + `SeenMarker` + `ResumeReports`.
- **OSC 7577 resume reports (`resume_report`)**: Formats and SHA-256-signs OSC 7577 sequences (`resume_report`), resolves foreground Claude/Codex resume commands (`agent_resume`), writes PTYs non-blockingly with `libc::O_NOCTTY | libc::O_NONBLOCK`, and coordinates deduplicated sweeps (`ResumeReports`).
- **Terminal environment (`terminal_env`)**: Filters login-shell probe output, merges `PATH` / `NO_COLOR` (`for_core`, `core_start_env`, `core_env_fix`), injects `OVIS_CLI` and zsh/bash hooks (`with_terminal_command`, `with_shell_hook`), and parses macOS `ps -wwE` output (`env_after_command`).
- **Remote machines (`machine_bridge`, `machine_scope`)**: Lists non-temporary machines with `LogoutWarning`, builds isolated machine-bridge launch specs, and scopes RPC calls and `events.subscribe` JSONL streams to a single remote machine ID.

## What It Does Not Do
- Does **not** reimplement `codexResumeArgv` (injected via `ConversationReaders::codex_resume_argv`).
- Does **not** include `letta-store` or non-9-engine branches.
- Does **not** spawn real subprocesses or sockets implicitly during library calls; external I/O is abstracted via traits (`LoginEnvProbe`, `TerminalEnvHcClient`, `ResumeProcesses`, `ScopedHcBackend`, `MachineBridgeLauncher`, `SocketProbe`, `RuntimeFs`).

## Main Inputs, Return Values & Errors
- Inputs: `EnvMap` (`IndexMap<String, String>`), `Platform`, `ResumeReport`, `FrontedTerminal`, `HcTerminal`, JSON-RPC `serde_json::Value` payloads, and injectable trait backends.
- Return values: `Option<String>` (OSC 7577 sequence), `EnvMap`, `Vec<HcMachine>`, `RuntimeChoice`, `StartedRuntime`, or `Result<T, RuntimeMiscError>`.
- Errors (`RuntimeMiscError`): `UnknownRuntime`, `NoHerdrCore`, `NoAltRuntime`, `UnsupportedPlatform`, `StateDirNotOwned`, `MachineRenamedOrRemoved`, `BridgeStartFailed`, `Hc`, `AdapterEvents`, `Io`, `Json`, `Other`.

## Prerequisites
- Rust `1.94.1` (edition `2021`), pure Rust with `#![forbid(unsafe_code)]`, workspace crates from `ovis-herdr-adapter-runtime` and baseline crates.

## Example

```rust
use ovis_herdr_runtime_misc::{
    for_core, resume_report, EnvMap, MachineScope, ResumeReport,
};
use serde_json::json;

// 1. Format and sign an OSC 7577 resume report.
let report = ResumeReport::command(
    4242,
    1_796_217_040,
    vec!["claude".into(), "--resume".into(), "5f3c1a2e-8b44-4d0e-9a51-2c8e6f0b1d77".into()],
    "/work/project",
);
let seq = resume_report(&report, "c2f56357bb1e8066364893769045aa00").unwrap();
assert!(seq.starts_with("\x1b]7577;pid=4242:time=1796217040:"));

// 2. Fit a login terminal environment to a running core with NO_COLOR=1.
let mut term = EnvMap::new();
term.insert("PATH".into(), "/login/bin:/usr/bin".into());
let mut core = EnvMap::new();
core.insert("PATH".into(), "/usr/bin:/core/tools".into());
core.insert("NO_COLOR".into(), "1".into());
let merged = for_core(&term, &core);
assert_eq!(merged.get("PATH").map(String::as_str), Some("/login/bin:/usr/bin:/core/tools"));
assert_eq!(merged.get("NO_COLOR").map(String::as_str), Some(""));

// 3. Scope a terminal RPC request to a remote machine's permanent ID.
let scope = MachineScope::new("lab", "core-abc");
let scoped = scope.scoped("terminal.get", &json!({ "terminal": "t3" }));
assert_eq!(scoped["terminal"], "core-abc/t3");
```
