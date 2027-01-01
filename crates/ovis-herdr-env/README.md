# `ovis-herdr-env`

1:1 Rust port of Ovis `v0.5.16` `herdr-core` environment discovery, remote machine file access, and Git worktree construction.

## What It Does / Does Not Do

- **Does**:
  - **Discovery (`discovery`)**: Locates `herdr-core` / `hc` binaries (`OVIS_HC_BIN`, bundled fallback, usual dirs, `PATH`, login shell `PATH`), enforces POSIX ownership/mode/ACL trust checks (`trust_refusal`, `owned_by_user`, `private_group`, `harmless_groups`, `linux_acl_grants_write`, `mac_acl_grants_write`) and Windows profile boundaries, parses `--version` output, and resolves `core_socket` / `plain_session` / `HerdrCoreFacts`.
  - **Machine Files (`machine_files`)**: Implements remote machine file listing (`/api/workspace/directories`), stat/read/byte-range serving (`/api/fs/stat`, `/api/fs/file`), and pasted image validation & upload (`/api/pane/image`) over an injectable `MachineHc` RPC trait.
  - **Worktrees (`worktrees`)**: Parses `git worktree list --porcelain` (both `-z` and newline fallback for Git < 2.36), builds clean `git` environments (`STRIPPED_GIT_VARS`), resolves repositories via `repository_of`, derives `WorkspaceWorktreeInfo`, matches containing checkouts (`checkout_holding`), and round-trips `ovis.worktree` labels.
- **Does Not**:
  - Never starts a `herdr-core` daemon or connects to its socket.
  - Never shells out via string interpolation (all external commands use argv arrays through `CommandRunner`).
  - Does not depend on host processes, network access, or `unsafe` code (`#![forbid(unsafe_code)]`).

## Primary Inputs & Return Values

| Module | Key Entry Points | Inputs | Return Value |
| --- | --- | --- | --- |
| `discovery` | `find_hc`, `core_socket`, `trust_refusal`, `HcDiscoveryState` | `FindHcOptions` (`EnvMap`, `Platform`, `&dyn CommandRunner`, optional hooks), `CoreSocketOptions`, `&dyn Clock` | `Option<FoundHc>`, `CoreSocket`, `Option<String>` (refusal reason), `Option<HerdrCoreFacts>` |
| `machine_files` | `handle_machine_file_request`, `list_folder`, `machine_file`, `pasted_image` | `MachineHttpRequest`, `&dyn MachineHc`, `pane_cwd` callback, `&dyn Clock` | `Option<MachineHttpResponse>`, `Result<DirectoryListing, MachineFileRefusal>`, `Result<Option<(FileInfo, Vec<u8>)>, MachineFileRefusal>` |
| `worktrees` | `repository_of`, `parse_checkouts`, `git_environment`, `checkout_holding`, `worktree_of_labels` | `folder: &str`, `&dyn CommandRunner`, `&EnvMap`, `real_path_fn`, porcelain text, label map | `Result<Repository, WorktreeError>`, `Vec<Checkout>`, `EnvMap`, `Option<String>`, `Option<HerdrWorkspaceWorktree>` |

## Error Types

- `CommandError`: `SpawnFailed`, `TimedOut`, `Io`
- `WorktreeError`: `NotGitWorktree` (`not_git_worktree`), `WorktreeListFailed` (`worktree_list_failed`), `WorktreeCreateFailed` (`worktree_create_failed`), `Other`
- `HcError` / `HcErrorKind`: `NotFound`, `Finished`, `InvalidParams`, `UnknownMethod`, `NeedsUpdate`, `SpawnFailed`, `Timeout`, `MachineUnknown`, `Unavailable`, `Closed`, `BadHello`, `BadFrame`, `Other`
- `MachineFileRefusal`: structured HTTP `(status, code, message)` (`400`, `403`, `404`, `409`, `413`, `501`, `502`, `503`, `504`)
- `EnvError`: unified top-level `thiserror` enum wrapping all of the above plus `InvalidArgument`, `InvalidFormat`, `Io`, `Json`

## Preconditions

- Real `SystemCommandRunner` usage for `worktrees::repository_of` requires `git >= 2.31` (supports `--path-format=absolute`; Git 2.31–2.35 automatically falls back from `-z` to newline porcelain).
- Remote `machine.exec` expects a POSIX `/bin/sh` on the target machine; `terminal.put` requires `hc` advertising `terminal.put` in `hello().methods`.
- Tests and deterministic callers may inject custom `CommandRunner`, `Clock`, `MachineHc`, and path resolvers with zero host dependencies.

## Minimal Runnable Example

This example is verified by `cargo +1.94.1 test --doc -p ovis-herdr-env`:

```rust
use ovis_herdr_env::env_traits::{CommandOutput, CommandRequest, CommandRunner, EnvMap};
use ovis_herdr_env::error::CommandError;
use ovis_herdr_env::worktrees::{checkout_holding, facts_of, repository_of};

struct StubGit;
impl CommandRunner for StubGit {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, CommandError> {
        let stdout = if req.args.iter().any(|a| a == "rev-parse") {
            "/srv/lab/wt\n/srv/lab/.git\n/srv/lab/.git/worktrees/wt\n"
        } else {
            "worktree /srv/lab\0HEAD abc\0branch refs/heads/main\0\0worktree /srv/lab/wt\0HEAD def\0branch refs/heads/fix\0\0"
        };
        Ok(CommandOutput {
            code: Some(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            truncated: false,
        })
    }
}

fn main() {
    let repo = repository_of("/srv/lab/wt/src", &StubGit, &EnvMap::new(), &|p| p.to_owned())
        .expect("worktree discovery succeeds");
    assert_eq!(repo.repo_name, "lab");
    assert_eq!(
        checkout_holding(&repo.checkouts, "/srv/lab/wt/src").as_deref(),
        Some("/srv/lab/wt")
    );
    assert!(facts_of(&repo, "/srv/lab/wt").is_linked_worktree);
}
```
