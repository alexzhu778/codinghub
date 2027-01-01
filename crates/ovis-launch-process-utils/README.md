# `ovis-launch-process-utils`

1:1 Rust port of Ovis `v0.5.16` agent launch orchestration, version probing, process inspection, and Codex socket/replay utilities (12 modules).

## What It Does / Does Not Do

- **Does**:
  - Validates agent launch payloads and CLI arguments (`agent_launch`), enforcing the 9-engine allowlist (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`) for engine-specific command construction while falling back generically for other kinds.
  - Manages browser-tool MCP config/argument injection (`claude`, `codex`) and built-in browser token lifecycles with atomic symlink-safe writes.
  - Selects foreground agent processes (`agent_process`), tracks newly launched unbegun panes (`launched_agents`), and reads stored agent versions from transcripts/stores without spawning agent binaries (`agent_version`).
  - Inspects foreground job process trees (`foreground_job`), Linux/macOS process environments (`process_env`), process birth/ownership records (`process_owner`), kernel process start times and bounds (`process_start`), Linux Unix-domain socket peers (`unix_peer`, `codex_unix_peer`), Codex executable/mode classification (`codex_executable`), and bounded Codex consumed-ID replay ledgers (`codex_consumed`).
- **Does Not**:
  - Spawn live host processes implicitly (all command execution is abstracted behind injectable traits such as `ovis_herdr_env::env_traits::CommandRunner`).
  - Use `unsafe` code, network I/O, `build.rs`, or `char::is_whitespace()` (ECMAScript whitespace semantics are delegated to `js-blank`).

## Main Inputs & Return Values

- `agent_launch::agent_launch(pane_id, request, options, ctx) -> AgentLaunchResult`
- `agent_launch::agent_fault(Option<&Value>) -> Option<String>` / `launch_args_fault(kind, args) -> Option<String>`
- `agent_process::agent_process_in_front(info, agent, bound, held) -> Option<&PaneProcessInfoProcess>`
- `agent_version::store_agent_version_checked(agent, source, reader, opencode) -> Result<Option<String>, LaunchProcessError>`
- `launched_agents::LaunchedAgents::{launched, not_begun, settle, started_panes}`
- `foreground_job::job_processes_below(pid, platform, proc_fs, darwin) -> Option<Vec<JobProcess>>`
- `process_env::{read_linux_environ, env_entry, ps_environment_line}`
- `process_owner::{linux_start_ticks, parse_lstart, parse_birth, parse_owner_record, read_process_birth, owner_gone, legacy_owner_replaced}`
- `process_start::{process_started_at, process_start_identity, process_alive, process_start_upper_bound, process_start_lower_bound}`
- `unix_peer::{ss_inode, descriptor_targets, socket_inodes, same_descriptors, unix_socket_table}`
- `codex_executable::{is_codex_interpreter, is_codex_executable, codex_args_at, option_value, codex_app_server_socket, codex_conversation_mode}`
- `codex_consumed::{remember_codex_consumed, codex_consumed_replay}`
- `codex_unix_peer::{parse_codex_unix_peer, codex_unix_peer}`

## Error Types (`LaunchProcessError`)

`InvalidAgentPayload`, `InvalidLaunchArgs`, `OtherMachine`, `ExecutableNotFound`, `MissingHome`, `Herdr`, `Command`, `Io`, `Json`, `SettingsFile`, `InvalidPid`, `InvalidInode`, `MalformedStat`, `Database`, `LaunchFailed`.

## Preconditions

- Callers provide injectable host/filesystem/clock/command-runner implementations (`CommandRunner`, `ProcFs`, `ProcessOwnerHost`, `ProcessStartHost`, `HerdrLaunchClient`) and explicit paths (`proc_root`, `state_dir`, `settings_dir`).
- Requires Rust 1.94.1+ (`#![forbid(unsafe_code)]`).

## Minimal Runnable Example

```rust
use ovis_agent_rules::agent_identity::AgentStatus;
use ovis_launch_process_utils::agent_launch::{agent_fault, is_supported_engine};
use ovis_launch_process_utils::codex_executable::{
    CodexConversationMode, codex_conversation_mode,
};
use ovis_launch_process_utils::launched_agents::LaunchedAgents;
use serde_json::json;

assert!(is_supported_engine("codex"));
assert!(!is_supported_engine("unsupported-engine"));

// Validate launch payload
assert_eq!(
    agent_fault(Some(&json!({ "kind": "claude", "args": ["--effort", "high"] }))),
    None
);
assert!(agent_fault(Some(&json!({ "kind": "claude", "args": ["--effort", "bogus"] }))).is_some());

// Track a newly launched pane before its first turn
let mut tracker = LaunchedAgents::new();
tracker.launched("pane-1", "codex", 1_000);
assert_eq!(tracker.settle("pane-1", AgentStatus::Working, 2_000), AgentStatus::Idle);

// Classify Codex CLI invocation mode
let argv = vec!["/usr/local/bin/codex".to_string(), "--remote=https://example.test".to_string()];
assert_eq!(codex_conversation_mode(Some(&argv)), CodexConversationMode::Remote);
```
