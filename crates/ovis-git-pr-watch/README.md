# `ovis-git-pr-watch`

1:1 Rust port of Ovis `v0.5.16` server modules for GitHub pull request inspection/merging (`pull_request`), read-only Git repository diffs & branch refs (`repo_diff`), directory browsing & creation with Windows UNC share guards (`directories`), and NDJSON terminal watch stream parsing & session lifecycle (`watch`).

## Scope

**Does:**
- Parse and validate `gh` pull request views, Actions job logs (stripping timestamps/ANSI/controls), and guarded merges (`--match-head-commit` + base/merge-queue checks).
- Read repository metadata, changed file lists, single-file unified patches, and branch refs across `workspace`, `staged`, `commit`, and `branch` (pinned merge-base) scopes without writing to the repository.
- Resolve folder paths (`~`, `~/...`, relative, POSIX/Windows), guard against foreign Windows UNC shares, list directories/files with natural numeric sorting, and create direct child folders safely.
- Stream-parse `herdr terminal session observe` NDJSON frames (with incremental UTF-8 decoding) and enforce watch geometry & lifecycle semantics.

**Does not:**
- Expose HTTP/WebSocket servers, authentication cookies, or network clients.
- Invoke a shell (`sh -c`) for any external command; all external calls are argv-only via `CommandRunner`.
- Mutate git repositories (never fetches, checks out, or writes).

## Main Inputs & Outputs

| Module | Primary Entry Points | Key Inputs | Return Value |
| --- | --- | --- | --- |
| `pull_request` | `pull_request_view`, `pull_request_log`, `merge_input_of`, `merge_pull_request` | `cwd: &Path`, `job_id`/`host` or `MergeInput`, `PullRequestOptions`, `&dyn CommandRunner` | `PullRequestView`, `PullRequestCheckLog`, `Option<MergeInput>`, `()` |
| `repo_diff` | `repo_diff_files`, `repo_diff_file`, `repo_diff_refs`, `repository_of` | `cwd: &Path`, `RepoDiffQuery`, `RepoDiffOptions`, `&dyn CommandRunner` | `RepoDiffFileList`, `RepoDiffFilePatch`, `RepoDiffRefs`, `RepoDiffRepository` |
| `directories` | `resolve_folder`, `expanded_path`, `list_directories`, `create_directory`, `directory_listing` | `path`/`parent`/`name`, `ListDirectoriesOptions`, `home`, `cwd`, `PathStyle`, `&HashSet<String>` | `Option<String>`, `DirectoryListing`, `DirectoryCreated` |
| `watch` | `WatchStreamParser`, `validate_watch_geometry`, `run_pane_watch`, `WatchSessionRegistry` | NDJSON chunks, `cols`/`rows`, `PaneWatchOptions`, `&dyn CommandRunner` | `Vec<WatchEvent>`, `(u32, u32)`, `PaneWatchRunResult`, `Vec<WatchServerMessage>` |

## Error Types

All fallible APIs return strongly-typed `thiserror` enums (never silently swallowing failures):

- `CommandError`: `SpawnFailed`, `TimedOut`, `Io`.
- `PullRequestError`: `GhMissing`, `GhTimeout`, `GhSignedOut`, `NoPullRequest`, `NotARepository`, `NoGithubRemote`, `InvalidJob`, `InvalidHost`, `PullRequestChanged`, `MergeQueue`, `MergeRefused`, `OutputOverflow`, `JsonParse`, `GhFailed` (each exposes `.code()` and `.status()`).
- `RepoDiffError`: `GitUnavailable`, `GitTimeout`, `NotARepository`, `InvalidRevision`, `RevisionNotFound`, `InvalidScope`, `InvalidComparison`, `ComparisonChanged`, `UnbornHead`, `NoCommonAncestor`, `InvalidPath`, `NotFound`, `GitFailed` (each exposes `.code()` and `.status()`).
- `DirectoryError`: `InvalidCwd`, `InvalidName`, `FolderExists`, `PermissionDenied`, `Io` (each exposes `.code()` and `.status()`).
- `WatchError`: `InvalidGeometry`, `Command`.

## Preconditions & `CommandRunner` Injection

External `gh`, `git`, and `herdr` invocations go through the `CommandRunner` trait (`command::CommandRunner`). Use `SystemCommandRunner` in production (requires `git`/`gh` on `PATH` or configured in options) or inject a deterministic in-memory `CommandRunner` in offline tests without network access or host `gh` login state.

## Minimal Runnable Example

```rust
use std::path::Path;
use ovis_git_pr_watch::command::{CommandError, CommandOutput, CommandRunner, CommandSpec};
use ovis_git_pr_watch::pull_request::{PullRequestOptions, pull_request_log};
use ovis_git_pr_watch::watch::{WatchEvent, WatchStreamParser};

struct StubRunner;
impl CommandRunner for StubRunner {
    fn run(&self, _spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: b"2026-11-05T08:52:40.0000000Z \x1b[32mbuild ok\x1b[0m\n".to_vec(),
            stderr: Vec::new(),
            stdout_overflow: false,
        })
    }
}

let log = pull_request_log(
    Path::new("."),
    "103",
    "github.com",
    &PullRequestOptions::default(),
    &StubRunner,
)
.expect("log parsed");
assert_eq!(log.text, "build ok");
assert!(!log.truncated);

let mut parser = WatchStreamParser::new();
let events = parser.push("{\"type\":\"terminal.frame\",\"encoding\":\"ansi\",\"bytes\":\"aGk=\"}\n");
assert_eq!(events, vec![WatchEvent::Frame { data: "hi".to_string() }]);
```
