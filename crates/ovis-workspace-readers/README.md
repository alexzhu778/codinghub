# ovis-workspace-readers

Rust port of Ovis `v0.5.16` workspace-reading server subsystems (`files.ts`, `repo-log.ts`, `session-plan.ts`, `session-plan-reader.ts`, and `shell-agent.ts`).

## Scope

- **Does**: Workspace file inventory, UTF-16-faithful fuzzy scoring, Markdown document discovery, and suffix lookup (`files`); read-only Git log, branch listing, and commit detail inspection (`repo_log`); incremental Claude/Codex plan and context-window tracking (`session_plan_reader`, `session_plan`); shell-launched agent discovery, login-shell PATH/alias/env probing, and POSIX/PowerShell/cmd quoting (`shell_agent`).
- **Does not**: Perform network I/O, mutate Git repositories, manage PTY/tmux lifecycles, or spawn background daemons. External `git`, shell probes, and pane RPCs are injected via traits (`CommandRunner`, `ShellProbeRunner`, `PaneDriver`, `SessionPlanDeps`).

## Main Inputs & Outputs

| Module | Key Inputs | Key Outputs |
| --- | --- | --- |
| `files` | Workspace root `Path`, `PaneFilesOptions`, `CommandRunner` | `PaneFilesResult`, `PaneDocumentsResult`, `Vec<String>` |
| `repo_log` | Repo root `Path`, `RepoLogParams`, `RepoLogOptions`, `CommandRunner` | `RepoLogResponse`, `RepoBranchesResponse`, `RepoCommitResponse` |
| `session_plan_reader` / `session_plan` | `PlanSource`, JSONL `Path`, `PlanBudget`, `&[HerdrPane]` | `PlanReadState`, `Option<Vec<PlanStep>>`, `Option<PlanSummary>`, `Option<PaneContext>` |
| `shell_agent` | `PaneShell`, `PowerShellEdition`, `LoginShellOptions`, `ShellProbeRunner`, `PaneDriver` | Quoted command lines, `LoginPathResult`, `LoginEnvResult`, `Option<u64>` PID |

## Errors

- `WorkspaceFilesError`: `InvalidRoot`, `Io`, `GitCommand`
- `RepoLogError`: `NotARepository`, `InvalidRevision`, `InvalidCommitOid`, `InvalidPath`, `InvalidLimit`, `GitCommand`, `RepoDiff`
- `ShellAgentError`: `UnknownShellAgent`, `InvalidPowerShellLiteral`, `InvalidCmdArgument`, `UnsafeCmdMetaArgument`, `UnsafePwshArgument`, `UnsafePowerShell51Argument`, `ExecutableNotFound`, `StartTimeout`, `Herdr`

## Prerequisites

- Rust 1.94+ (`#![forbid(unsafe_code)]`, no `build.rs`).
- Local `git` binary only when using `SystemCommandRunner` with `files` or `repo_log`.

## Minimal Example

```rust
use ovis_workspace_readers::shell_agent::{
    PaneShell, PowerShellEdition, pane_shell, powershell_native_args, shell_command_line,
};

let shell = pane_shell(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
assert_eq!(shell, PaneShell::Powershell);

let encoded = powershell_native_args(PowerShellEdition::Powershell, &["--", r#"fix "x""#]).unwrap();
let refs: Vec<&str> = encoded.iter().map(String::as_str).collect();
let line = shell_command_line(shell, "codex", &refs).unwrap();
assert_eq!(line, r#"& 'codex' '--' 'fix \"x\"'"#);
```
