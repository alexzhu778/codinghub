//! Isolated tmux end-to-end tests (Stage 185 M3b wave 2).
//!
//! Every test drives a private `tmux -L codinghub-test-<pid>-<rand>`
//! server (RAII-guarded, killed on drop) and a throwaway project
//! under a tempdir. The host tmux/herdr and the real
//! `work/subcli` tree are never touched: the child CLI is a fake
//! shell script emitting opencode-shaped events offline.

#![recursion_limit = "256"]

use codinghub_rpc_types::subcli::*;
use codinghub_subcli::backends::herdr::HerdrBackend;
use codinghub_subcli::backends::{SpawnPaneRequest, TerminalBackend};
use codinghub_subcli::jobs::*;
use codinghub_subcli::rpc::{SubcliService, SubcliServiceConfig, format_status_text};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_tag() -> String {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!(
        "{:x}{:x}",
        (std::process::id() as u64) ^ nanos ^ (n.wrapping_mul(0x9e37_79b9_7f4a_7c15)),
        n
    )
}

/// RAII guard for a private tmux server (`-L codinghub-test-...`).
struct TmuxGuard {
    socket: String,
}

impl TmuxGuard {
    fn new() -> Self {
        let socket = format!("codinghub-test-{}-{}", std::process::id(), unique_tag());
        let guard = TmuxGuard { socket };
        // Start clean (idempotent): kill any stale server of the
        // same name, never the default socket.
        guard.kill_server();
        guard
    }

    fn socket(&self) -> &str {
        &self.socket
    }

    fn kill_server(&self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .status();
        // kill-server can leave the socket file behind; unlink it so
        // no `codinghub-test-*` residue remains in the tmux tmpdir.
        let base = std::env::var("TMUX_TMPDIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/tmp".to_string());
        let uid = std::env::var("UID")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .map(|u| u.to_string())
            .unwrap_or_else(|| {
                std::fs::read_to_string("/proc/self/status")
                    .ok()
                    .and_then(|text| {
                        text.lines()
                            .find_map(|l| l.strip_prefix("Uid:"))
                            .and_then(|rest| rest.split_whitespace().next())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| "0".to_string())
            });
        let _ = std::fs::remove_file(
            Path::new(&base)
                .join(format!("tmux-{uid}"))
                .join(&self.socket),
        );
    }
}

impl Drop for TmuxGuard {
    fn drop(&mut self) {
        self.kill_server();
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_repo(dir: &Path, file: &str, content: &str) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "--initial-branch=main"]);
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    std::fs::write(dir.join(file), content).unwrap();
    git(dir, &["add", file]);
    git(
        dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "init",
        ],
    );
}

const ROSTER_TEXT: &str = "\
mode: M
full_access: true
verifier_mode: leader

## 成员
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 | 备注 |
|---|---|---|---|---|---|---|
| leaderA | leader | claude | term-leader | nat-leader | 在线 |  |
| supA | supervisor | claude | term-supA | nat-supA | 在线 |  |
| supB | supervisor | pi | term-supB | nat-supB | 在线 |  |
| verA | verifier | codex | term-verA | nat-verA | 在线 |  |
| human | human | — | — | — | — | 宿主机 |

## subcli
max_running: 9
max_write: 9
timeout_minutes: 5
stall_minutes: 5
max_attempts: 2
backend: tmux

| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|
| suba | supA | term-supA | opencode | demo-model | — | 在线 |  |
";

const POLICY_TEXT: &str = "\
schema_version = 1\n\
\n\
[defaults]\n\
allowed_read_dirs = [\"repo\", \"ref\", \"download\", \"tmp\", \"release\"]\n\
forbidden_dirs = [\"ledger\", \"work\", \".agents\", \".ovis\"]\n\
\n\
[profiles.default.read]\n\
network = false\n\
allow_task_network_override = true\n\
\n\
[profiles.default.write]\n\
network = false\n\
allow_task_network_override = false\n\
write_scope = \"worktree\"\n\
\n\
[profiles.supervisor.read]\n\
network = false\n\
allow_task_network_override = true\n\
";

const FAKE_CLI_SCRIPT: &str = r#"#!/bin/sh
# Real role prompts must reach the opencode config content with
# frontmatter stripped (no fixture fallback text).
case "$OPENCODE_CONFIG_CONTENT" in
  *FIXTURE-READ-PROMPT*FIXTURE-WRITE-PROMPT*) ;;
  *) echo "role prompts missing from OPENCODE_CONFIG_CONTENT" >&2; exit 42 ;;
esac
case "$OPENCODE_CONFIG_CONTENT" in
  *FIXTURE-FRONTMATTER*) echo "frontmatter leaked into prompt" >&2; exit 42 ;;
esac
mode=__FAKE_CLI_MODE__
if [ "$mode" = "sleep" ]; then
  printf '%s\n' '{"timestamp":1766500000000,"type":"step_start","sessionID":"ses_fake_1","part":{"id":"prt_1"}}'
  sleep 60
  exit 0
fi
if [ "$mode" = "write" ]; then
  printf 'changed by fake subcli\n' > hello.txt
fi
printf '%s\n' '{"timestamp":1766500000000,"type":"step_start","sessionID":"ses_fake_1","part":{"id":"prt_1"}}'
printf '%s\n' '{"timestamp":1766500000100,"type":"text","sessionID":"ses_fake_1","part":{"messageID":"msg_1","text":"fake done"}}'
printf '%s\n' '{"timestamp":1766500000300,"type":"step_finish","sessionID":"ses_fake_1","part":{"reason":"stop","cost":0,"tokens":{"input":10,"output":5,"cache":{"read":0,"write":0},"reasoning":0}}}'
"#;

const FAKE_HC_SCRIPT: &str = r#"#!/bin/sh
# Fake hc: state under $FAKE_HC_STATE (one terminal record per file).
state=${FAKE_HC_STATE:?FAKE_HC_STATE required}
mkdir -p "$state"
cmd=${1:-}
case "$cmd" in
  run)
    printf '%s\n' "$*" >> "$state/run-args.log"
    name=""
    shift
    while [ $# -gt 0 ]; do
      case "$1" in
        --name) name=$2; shift 2 ;;
        --) shift; break ;;
        *) shift ;;
      esac
    done
    printf 'live\n' > "$state/$name.state"
    printf '{"terminal":{"address":"addr-%s","name":"%s","state":"live"}}' "$name" "$name"
    ;;
  ls)
    printf '{"terminals":['
    first=1
    for f in "$state"/*.state; do
      [ -e "$f" ] || continue
      base=$(basename "$f" .state)
      st=$(cat "$f")
      if [ "$first" = "1" ]; then first=0; else printf ','; fi
      printf '{"address":"addr-%s","name":"%s","state":"%s","labels":{"kind":"subcli","job":"%s","project":"x"}}' "$base" "$base" "$st" "$base"
    done
    printf ']}'
    ;;
  get)
    printf '{"terminal":{"address":"%s","name":"%s","state":"live"}}' "$2" "$2"
    ;;
  kill)
    case "$2" in
      addr-*) name=${2#addr-} ;;
      *) name=$2 ;;
    esac
    if [ -e "$state/$name.state" ]; then
      rm -f "$state/$name.state"
      exit 0
    fi
    exit 1
    ;;
  rm)
    case "$2" in
      addr-*) name=${2#addr-} ;;
      *) name=$2 ;;
    esac
    rm -f "$state/$name.state"
    printf 'rm %s\n' "$2" >> "$state/rm.log"
    ;;
  read)
    printf '%s\n' "$*" >> "$state/read-args.log"
    printf 'fake pane output\n'
    ;;
  *) echo "unknown hc command: $cmd" >&2; exit 1 ;;
esac
"#;

/// Fake-CLI script with its mode baked in as a literal.
///
/// C1426 root cause (captured 2026-12-24, run 108/110 parallel):
/// the fixture used to select the fake's behaviour through
/// `CODINGHUB_FAKE_CLI_MODE`, but the pane runner builds the CLI
/// child environment through `build_subcli_env` (whitelist +
/// engine `envPassthrough` only), so that variable never reached
/// the fake — it always ran in `write` mode and finished in
/// ~50 ms. `sleep`-mode tests (`explicit_wait_beats_env_wait_ms`,
/// lifecycle §2) then raced pane completion against the RPC's
/// first poll and flaked with `status="done" reason="ok"
/// errorMessage=null`. Baking the mode into a per-mode script
/// file makes the behaviour independent of env forwarding.
fn fake_cli_script_for_mode(mode: &str) -> String {
    let mode = match mode {
        "sleep" | "read" | "write" => mode,
        _ => "write",
    };
    FAKE_CLI_SCRIPT.replace("__FAKE_CLI_MODE__", mode)
}

/// Writes an executable script via a same-directory temp file:
/// write, `sync_all`, chmod, close, then an atomic rename onto
/// the target. The target path therefore never exists in a
/// half-written state, so no concurrent exec of it can observe
/// a partially written file (or `ETXTBSY` from a still-open
/// writer) — unlike a direct `fs::write` + chmod in place.
fn write_executable_atomic(path: &Path, content: &str) {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "script".to_string());
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}", unique_tag()));
    {
        let mut file = std::fs::File::create(&tmp).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        file.sync_all().unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::rename(&tmp, path).unwrap();
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    fake_cli: PathBuf,
    fake_cli_sleep: PathBuf,
    fake_cli_read: PathBuf,
    fake_hc: PathBuf,
    hc_state: PathBuf,
    install_root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("ledger")).unwrap();
        std::fs::write(root.join("ledger/roster.md"), ROSTER_TEXT).unwrap();
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(root.join("config/subcli-policy.toml"), POLICY_TEXT).unwrap();
        std::fs::create_dir_all(root.join("work/stages/185-m3b")).unwrap();
        std::fs::write(root.join("work/stages/185-m3b/contract.md"), "# stage\n").unwrap();
        let repo = root.join("repo");
        init_repo(&repo, "base.txt", "base\n");
        std::fs::write(repo.join("hello.txt"), "hello base\n").unwrap();
        git(&repo, &["add", "hello.txt"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "add hello",
            ],
        );
        let altrepo = root.join("altrepo");
        init_repo(&altrepo, "a.txt", "a\n");

        let fake_dir = root.join("fake-bin");
        std::fs::create_dir_all(&fake_dir).unwrap();
        let fake_cli = fake_dir.join("fake-opencode.sh");
        let fake_cli_sleep = fake_dir.join("fake-opencode-sleep.sh");
        let fake_cli_read = fake_dir.join("fake-opencode-read.sh");
        write_executable_atomic(&fake_cli, &fake_cli_script_for_mode("write"));
        write_executable_atomic(&fake_cli_sleep, &fake_cli_script_for_mode("sleep"));
        write_executable_atomic(&fake_cli_read, &fake_cli_script_for_mode("read"));
        let fake_hc = fake_dir.join("fake-hc.sh");
        write_executable_atomic(&fake_hc, FAKE_HC_SCRIPT);
        let hc_state = root.join("hc-state");
        std::fs::create_dir_all(&hc_state).unwrap();
        // Install root carrying the REAL role prompt files the
        // pane runner must read (frontmatter stripped, no fallback).
        let install_root = root.join("install");
        let roles_dir = install_root.join("scripts/subcli/roles");
        std::fs::create_dir_all(&roles_dir).unwrap();
        std::fs::write(
            roles_dir.join("read.md"),
            "---\nname: subcli-read\ndescription: FIXTURE-FRONTMATTER description\n---\n\nFIXTURE-READ-PROMPT read-only investigator body.\n",
        )
        .unwrap();
        std::fs::write(
            roles_dir.join("write.md"),
            "---\nname: subcli-write\ndescription: FIXTURE-FRONTMATTER description\n---\n\nFIXTURE-WRITE-PROMPT bounded worker body.\n",
        )
        .unwrap();
        Fixture {
            _tmp: tmp,
            root,
            repo,
            fake_cli,
            fake_cli_sleep,
            fake_cli_read,
            fake_hc,
            hc_state,
            install_root,
        }
    }

    /// Per-mode fake CLI script (mode baked in; see
    /// [`fake_cli_script_for_mode`]).
    fn fake_cli_for_mode(&self, mode: &str) -> &Path {
        match mode {
            "sleep" => &self.fake_cli_sleep,
            "read" => &self.fake_cli_read,
            _ => &self.fake_cli,
        }
    }

    fn service(&self, socket: &str, caller_env: &BTreeMap<String, String>, fake_mode: &str) -> SubcliService {
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        for key in ["PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "SHELL", "TERM", "TMPDIR"] {
            if let Ok(v) = std::env::var(key) {
                env.insert(key.to_string(), v);
            }
        }
        // The fake's mode is baked into the selected script: the
        // runner's child-env builder deliberately does not forward
        // arbitrary env vars (C1426), so an env-selected mode would
        // silently fall back to `write`.
        env.insert(
            "CODINGHUB_SUBCLI_BIN_OPENCODE".to_string(),
            self.fake_cli_for_mode(fake_mode)
                .to_string_lossy()
                .into_owned(),
        );
        env.insert("CODINGHUB_SUBCLI_TIMEOUT_MS".to_string(), "120000".to_string());
        env.insert("CODINGHUB_SUBCLI_STALL_MS".to_string(), "120000".to_string());
        env.insert("CODINGHUB_SUBCLI_RETRY_WAIT_MS".to_string(), "10".to_string());
        env.insert("CODINGHUB_SUBCLI_RATE_LIMIT_WAIT_MS".to_string(), "10".to_string());
        env.insert("CODINGHUB_SUBCLI_VERIFY_TIMEOUT_MS".to_string(), "60000".to_string());
        env.insert("CODINGHUB_SUBCLI_KILL_GRACE_MS".to_string(), "2000".to_string());
        env.insert("FAKE_HC_STATE".to_string(), self.hc_state.to_string_lossy().into_owned());
        for (k, v) in caller_env {
            env.insert(k.clone(), v.clone());
        }
        SubcliService::new(SubcliServiceConfig {
            project_root: Some(self.root.clone()),
            env,
            tmux_socket: Some(socket.to_string()),
            hc_bin: Some(self.fake_hc.clone()),
            pane_bin: Some({
                let wrapper = self.root.join("codinghub-core-subcli-pane.sh");
                if !wrapper.exists() {
                    let core = std::env::var_os("CODINGHUB_CORE_BIN")
                        .map(PathBuf::from)
                        .filter(|p| p.is_file())
                        .or_else(|| {
                            std::env::current_exe().ok().and_then(|exe| {
                                let deps = exe.parent()?;
                                let prof = deps.parent()?;
                                let c = prof.join("codinghub-core");
                                c.is_file().then_some(c)
                            })
                        })
                        .unwrap_or_else(|| PathBuf::from("codinghub-core"));
                    let body = format!("#!/bin/sh\nexec '{}' subcli-pane \"$@\"\n", core.display());
                    std::fs::write(&wrapper, body).unwrap();
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mut perms = std::fs::metadata(&wrapper).unwrap().permissions();
                        perms.set_mode(0o755);
                        std::fs::set_permissions(&wrapper, perms).unwrap();
                    }
                }
                wrapper
            }),
            // C1410 #3: policy is injected explicitly (the fixture
            // policy lives under the throwaway project root, which
            // baseline resolution must never read on its own).
            policy_path: Some(self.root.join("config").join("subcli-policy.toml")),
            install_root: Some(self.install_root.clone()),
            backend: None,
            mail_notifier: None,
        })
    }

    fn sup_service(&self, socket: &str, fake_mode: &str) -> SubcliService {
        self.service(
            socket,
            &BTreeMap::from([("HC_TERMINAL_ID".to_string(), "term-supA".to_string())]),
            fake_mode,
        )
    }

    fn leader_service(&self, socket: &str) -> SubcliService {
        self.service(
            socket,
            &BTreeMap::from([("HC_TERMINAL_ID".to_string(), "term-leader".to_string())]),
            "write",
        )
    }

    fn host_service(&self, socket: &str) -> SubcliService {
        self.service(socket, &BTreeMap::new(), "write")
    }

    fn verifier_service(&self, socket: &str) -> SubcliService {
        self.service(
            socket,
            &BTreeMap::from([("HC_TERMINAL_ID".to_string(), "term-verA".to_string())]),
            "write",
        )
    }

    /// Official core-verified callers for this fixture
    /// (identity + cwd = fixture root), passed explicitly.
    fn official_caller(
        &self,
        seat: Option<&str>,
        position: Option<&str>,
        hc_term: Option<&str>,
        is_host_human: bool,
    ) -> VerifiedCaller {
        VerifiedCaller {
            seat: seat.map(str::to_string),
            position: position.map(str::to_string),
            is_host_human,
            is_subcli: false,
            subcli_job: None,
            subcli_name: None,
            hc_term: hc_term.map(str::to_string),
            cwd: self.root.clone(),
            project_root: Some(self.root.clone()),
            is_external: false,
            source: "test".to_string(),
            pid: None,
            lang: None,
        }
    }

    fn sup_caller(&self) -> VerifiedCaller {
        self.official_caller(Some("supA"), Some("supervisor"), Some("term-supA"), false)
    }

    fn leader_caller(&self) -> VerifiedCaller {
        self.official_caller(Some("leaderA"), Some("leader"), Some("term-leader"), false)
    }

    fn host_caller(&self) -> VerifiedCaller {
        self.official_caller(None, None, None, true)
    }

    fn host_caller_without_cwd(&self) -> VerifiedCaller {
        let mut caller = self.host_caller();
        caller.cwd = PathBuf::new();
        caller
    }

    fn verifier_caller(&self) -> VerifiedCaller {
        self.official_caller(Some("verA"), Some("verifier"), Some("term-verA"), false)
    }

    fn nested_caller(&self) -> VerifiedCaller {
        let mut caller = self.sup_caller();
        caller.is_subcli = true;
        caller.subcli_job = Some("suba-20261224-120000-ab12".to_string());
        caller
    }

    fn write_task(&self, name: &str, title: &str) -> PathBuf {
        let dir = self.root.join("tasks");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        let text = format!(
            "---\ntitle: {title}\nrole: write\nrepo: repo\nfiles:\n  - hello.txt\nverify:\n  - test -f hello.txt\n---\n\n修改 hello.txt 并保持文件存在。\n"
        );
        std::fs::write(&path, text).unwrap();
        path
    }

    fn task_params(&self, task_file: &Path) -> SubcliTaskParams {
        SubcliTaskParams {
            project_root: Some(self.root.to_string_lossy().into_owned()),
            file: Some(Some(task_file.to_string_lossy().into_owned())),
            subcli: Some("suba".to_string()),
            role: Some(SubcliRole::Write),
            ..SubcliTaskParams::default()
        }
    }

    fn read_meta(&self, job_id: &str) -> SubcliJobMeta {
        read_job_meta(&job_dir_for(&self.root, job_id))
            .unwrap()
            .unwrap_or_else(|| panic!("meta missing for {job_id}"))
    }

    /// Failure diagnostics for a job: the raw meta fields that
    /// explain a non-terminal outcome (`status`/`reason`/
    /// `errorMessage`), the full `meta.json`, `pane.log`,
    /// `verify.log`, and every `stderr-*.log` / `events-*.jsonl`.
    /// Used only inside assertion messages so a flaky failure
    /// prints the real runner error instead of a bare status.
    fn job_diag(&self, job_id: &str) -> String {
        let paths = job_paths(&self.root, job_id);
        let meta_text = std::fs::read_to_string(&paths.meta)
            .unwrap_or_else(|e| format!("<meta.json unreadable: {e}>"));
        let summary = serde_json::from_str::<serde_json::Value>(&meta_text)
            .map(|v| {
                format!(
                    "status={} reason={} errorMessage={}",
                    v["status"], v["reason"], v["errorMessage"]
                )
            })
            .unwrap_or_else(|_| "<meta.json unparseable>".to_string());
        let mut out = format!(
            "--- diag job {job_id} ---\n{summary}\nmeta.json:\n{meta_text}\n"
        );
        for name in ["pane.log", "verify.log"] {
            let text = std::fs::read_to_string(paths.dir.join(name)).unwrap_or_default();
            out.push_str(&format!("{name}:\n{text}\n"));
        }
        if let Ok(entries) = std::fs::read_dir(&paths.dir) {
            let mut names: Vec<String> = entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| {
                    (n.starts_with("stderr-") && n.ends_with(".log"))
                        || (n.starts_with("events-") && n.ends_with(".jsonl"))
                })
                .collect();
            names.sort();
            for name in names {
                let text =
                    std::fs::read_to_string(paths.dir.join(&name)).unwrap_or_default();
                out.push_str(&format!("{name}:\n{text}\n"));
            }
        }
        out
    }

    fn wait_status(&self, job_id: &str, wanted: &str, timeout: Duration) -> SubcliJobMeta {
        let deadline = Instant::now() + timeout;
        loop {
            let meta = self.read_meta(job_id);
            if meta.status == wanted {
                return meta;
            }
            assert!(
                Instant::now() < deadline,
                "job {job_id} did not reach {wanted} (now {})\n{}",
                meta.status,
                self.job_diag(job_id)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn job_params(job_id: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("job".to_string(), job_id.to_string())])
}

#[test]
fn tmux_e2e_full_lifecycle() {
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let socket = guard.socket().to_string();
    let sup_caller = fx.sup_caller();
    let leader_caller = fx.leader_caller();
    let host_caller = fx.host_caller();
    let sup_write = fx.sup_service(&socket, "write");
    let sup_sleep = fx.sup_service(&socket, "sleep");
    let leader = fx.leader_service(&socket);
    let host = fx.host_service(&socket);

    // ---- 1. kickoff gate: unregistered write spawn exits 6, then
    //         leader kickoff registers supA and dispatch is allowed.
    let task_a = fx.write_task("task-a.md", "踢掉门禁任务");
    let err = sup_sleep.spawn(Some(&sup_caller), &fx.task_params(&task_a)).unwrap_err();
    assert_eq!(err.code, "KICKOFF_REQUIRED", "{err:?}");
    assert_eq!(err.exit_code, 6);
    let kick = leader.kickoff(Some(&leader_caller), &SubcliKickoffParams {
            stage: "185".to_string(),
            to: "supA".to_string(),
            id: Some(Some("C185".to_string())),
            ..SubcliKickoffParams::default()
        })
        .unwrap();
    assert!(kick.ok);
    assert_eq!(kick.stage, "185-m3b");
    assert_eq!(kick.to, "supA");

    // ---- 2. spawn (sleeping fake) + status paneAlive + cancel.
    let spawned = sup_sleep.spawn(Some(&sup_caller), &fx.task_params(&task_a)).unwrap();
    assert!(spawned.ok);
    let job_a = spawned.job.clone();
    assert!(is_valid_job_id(&job_a), "{job_a}");
    // The pane must appear promptly on the isolated server.
    let meta_a = fx.wait_status(&job_a, "running", Duration::from_secs(20));
    assert_eq!(opt_str(&meta_a.tmux_socket), Some(socket.as_str()));
    assert!(opt_str(&meta_a.tmux_pane_id).is_some_and(|p| p.starts_with('%')));
    let st = sup_sleep.status(Some(&sup_caller), &SubcliStatusParams {
            job: Some(job_a.clone()),
            ..SubcliStatusParams::default()
        })
        .unwrap();
    let enriched = st.job.clone().expect("single job");
    assert_eq!(enriched.pane_alive, Some(true), "pane must be alive: {enriched:?}");
    assert_eq!(enriched.tmux_pane_alive, Some(true));
    assert_eq!(enriched.tmux_pane_matched, Some(true));
    assert_eq!(enriched.window_alive, Some(true));
    assert_eq!(enriched.orphaned, Some(false));
    let text = format_status_text(&st);
    assert!(text.contains(&job_a), "{text}");

    let cancelled = sup_sleep.cancel(Some(&sup_caller), &SubcliCancelParams {
            job: job_a.clone(),
            ..SubcliCancelParams::default()
        })
        .unwrap();
    assert!(cancelled.ok);
    assert_eq!(cancelled.status.as_deref(), Some("cancelled"));
    let meta_a = fx.read_meta(&job_a);
    assert_eq!(meta_a.status, "cancelled");
    assert!(meta_a.cancelled_at.is_some());
    // Pane is gone on the isolated server.
    let st2 = sup_sleep.status(Some(&sup_caller), &SubcliStatusParams {
            job: Some(job_a.clone()),
            ..SubcliStatusParams::default()
        })
        .unwrap();
    assert_eq!(st2.job.expect("job").pane_alive, Some(false));
    // Discard the cancelled job to release its write slot/scope.
    let wt_a = opt_str(&meta_a.worktree).expect("worktree a").to_string();
    sup_sleep.discard(Some(&sup_caller), &SubcliDiscardParams {
            job: job_a.clone(),
            ..SubcliDiscardParams::default()
        })
        .unwrap();
    assert!(!Path::new(&wt_a).exists());

    // ---- 3. run (write job auto-commits in its worktree) -> done
    //         -> merge (checkpoint lands) -> rollback dry-run -> rollback.
    let task_b = fx.write_task("task-b.md", "写文件并合并");
    let mut params_b = fx.task_params(&task_b);
    params_b.wait = Some(serde_json::json!(30));
    let run = sup_write.run(Some(&sup_caller), &params_b).unwrap();
    let job_b = run.job.clone();
    assert_eq!(
        run.status, "done",
        "run={run:?}\n{}",
        fx.job_diag(&job_b)
    );
    assert!(run.ok);
    assert!(run.card_text.as_deref().unwrap_or("").contains("SUBCLI_DONE"));
    let meta_b = fx.read_meta(&job_b);
    assert_eq!(meta_b.status, "done");
    assert_eq!(meta_b.changed_files, vec!["hello.txt".to_string()]);
    assert_eq!(meta_b.verify_results.len(), 1);
    assert_eq!(meta_b.verify_results[0].exit_code, 0);
    let wt_b = opt_str(&meta_b.worktree).expect("worktree").to_string();
    assert_eq!(
        std::fs::read_to_string(Path::new(&wt_b).join("hello.txt")).unwrap(),
        "changed by fake subcli\n"
    );
    // Main repo untouched before merge.
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("hello.txt")).unwrap(),
        "hello base\n"
    );

    // attachInfo on the tmux job.
    let attach = sup_write.attach_info(Some(&sup_caller), &SubcliAttachInfoParams {
            job: job_b.clone(),
            ..SubcliAttachInfoParams::default()
        })
        .unwrap();
    assert_eq!(attach.backend, "tmux");
    assert_eq!(attach.tmux_socket.as_deref(), Some(socket.as_str()));
    assert!(attach
        .command
        .as_deref()
        .unwrap_or("")
        .contains(&format!("tmux -L {socket} attach")));

    // dispatch() covers the same surface with JSON params.
    let value = sup_write.dispatch(Some(&sup_caller), 
            "subcli.status",
            serde_json::json!({ "job": job_b, "projectRoot": fx.root.to_string_lossy() }),
        )
        .unwrap();
    assert_eq!(value["job"]["job"], job_b);

    let merged = sup_write.merge(Some(&sup_caller), &SubcliMergeParams {
            job: job_b.clone(),
            ..SubcliMergeParams::default()
        })
        .unwrap();
    assert!(merged.ok);
    assert!(merged.merged_sha.is_some());
    assert!(merged.checkpoint.is_some(), "checkpoint recorded");
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("hello.txt")).unwrap(),
        "changed by fake subcli\n"
    );
    let meta_b = fx.read_meta(&job_b);
    assert_eq!(meta_b.status, "merged");
    assert!(opt_value(&meta_b.checkpoint).is_some());

    let dry = sup_write.rollback(Some(&sup_caller), &SubcliRollbackParams {
            job: Some(Some(job_b.clone())),
            dry_run: Some(true),
            ..SubcliRollbackParams::default()
        })
        .unwrap();
    assert_eq!(dry.clean_revert, Some(true), "{dry:?}");
    assert_eq!(dry.rollback_sha, Some(None));
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("hello.txt")).unwrap(),
        "changed by fake subcli\n",
        "dry-run must not change the main tree"
    );
    let rolled = sup_write.rollback(Some(&sup_caller), &SubcliRollbackParams {
            job: Some(Some(job_b.clone())),
            ..SubcliRollbackParams::default()
        })
        .unwrap();
    assert_eq!(rolled.status, Some(Some("rolled_back".to_string())));
    assert_eq!(rolled.clean_revert, Some(true));
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("hello.txt")).unwrap(),
        "hello base\n",
        "rollback restores the original file"
    );
    assert_eq!(fx.read_meta(&job_b).status, "rolled_back");

    // ---- 4. resume (review resume bumps reviewResumes/message)
    //         -> cancel -> dirty discard refused -> force discard.
    let task_c = fx.write_task("task-c.md", "续接任务");
    let mut params_c = fx.task_params(&task_c);
    params_c.wait = Some(serde_json::json!(30));
    let run_c = sup_write.run(Some(&sup_caller), &params_c).unwrap();
    let job_c = run_c.job.clone();
    assert_eq!(
        run_c.status, "done",
        "run_c={run_c:?}\n{}",
        fx.job_diag(&job_c)
    );
    let meta_c = fx.read_meta(&job_c);
    let wt_c = opt_str(&meta_c.worktree).expect("worktree").to_string();

    let resumed = sup_sleep.resume(Some(&sup_caller), &SubcliResumeParams {
            job: job_c.clone(),
            message: Some("请按评审意见修正 hello.txt".to_string()),
            ..SubcliResumeParams::default()
        })
        .unwrap();
    assert!(resumed.ok);
    let meta_c2 = fx.read_meta(&job_c);
    assert_eq!(
        opt_str(&meta_c2.resume_message),
        Some("请按评审意见修正 hello.txt")
    );
    assert_eq!(opt_value(&meta_c2.review_resumes).copied(), Some(1));
    assert!(meta_c2.resumed_at.is_some() || opt_str(&meta_c2.resumed_at).is_some());

    sup_sleep.cancel(Some(&sup_caller), &SubcliCancelParams {
            job: job_c.clone(),
            ..SubcliCancelParams::default()
        })
        .unwrap();
    // Dirty the worktree behind the runner's back.
    std::fs::write(
        Path::new(&wt_c).join("hello.txt"),
        "dirty uncommitted\n",
    )
    .unwrap();
    let err = sup_sleep.discard(Some(&sup_caller), &SubcliDiscardParams {
            job: job_c.clone(),
            ..SubcliDiscardParams::default()
        })
        .unwrap_err();
    assert_eq!(err.exit_code, 4, "{err:?}");
    assert!(Path::new(&wt_c).exists(), "dirty worktree preserved");
    let mut discard_params = SubcliDiscardParams {
        job: job_c.clone(),
        ..SubcliDiscardParams::default()
    };
    discard_params.extra.insert("force".to_string(), serde_json::json!(true));
    let discarded = sup_sleep.discard(Some(&sup_caller), &discard_params).unwrap();
    assert!(discarded.ok);
    assert_eq!(fx.read_meta(&job_c).status, "discarded");
    assert!(!Path::new(&wt_c).exists(), "forced discard removes worktree");

    // ---- 5a. reap: forged running job with a dead pane.
    let dead_job = "suba-20260101-000000-dead";
    let dead_dir = job_dir_for(&fx.root, dead_job);
    std::fs::create_dir_all(&dead_dir).unwrap();
    let mut dead_meta: SubcliJobMeta = serde_json::from_value(serde_json::json!({
        "job": dead_job,
        "subcli": "suba",
        "parentName": "supA",
        "parentTerm": "term-supA",
        "parentNativeId": "nat-supA",
        "backend": "tmux",
        "cli": "opencode",
        "model": "demo-model",
        "effort": "",
        "role": "write",
        "title": "孤儿任务",
        "rust": false,
        "rustReason": null,
        "cwd": "repo",
        "repo": "repo",
        "worktree": null,
        "branch": null,
        "baseSha": null,
        "baseBranch": null,
        "seededPaths": [],
        "dirtyBase": false,
        "worktreePort": null,
        "worktreeSetup": null,
        "worktreeTeardown": null,
        "status": "running",
        "reason": null,
        "attempts": 1,
        "maxAttempts": 2,
        "timeoutMinutes": 5,
        "stallMinutes": 5,
        "verify": [],
        "files": [],
        "sessionId": null,
        "runnerPid": 999999999,
        "childPid": null,
        "tmuxSocket": "codinghub-test-nonexistent-dead",
        "tmuxSession": "subcli",
        "tmuxWindow": "nowhere/dead",
        "tmuxPaneId": "%999",
        "tmuxTarget": "subcli:nowhere/dead (%999)",
        "createdAt": "2026-01-01T00:00:00.000Z",
        "startedAt": "2026-01-01T00:00:01.000Z",
        "endedAt": null,
        "notify": "none",
        "mailId": null,
        "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"reasoning":0,"totalTokens":0,"cost":0},
        "verifyResults": [],
        "outOfScopeFiles": [],
        "changedFiles": [],
        "diffStat": "",
        "errorMessage": null,
        "resumeMessage": null
    }))
    .unwrap();
    dead_meta.job = dead_job.to_string();
    write_job_meta(&dead_dir, &dead_meta).unwrap();
    let reap = sup_write.reap(Some(&sup_caller), &SubcliReapParams::default()).unwrap();
    assert_eq!(reap.ok, Some(true));
    assert!(
        reap.reaped.iter().any(|r| r.job == dead_job),
        "reaped={:?}",
        reap.reaped
    );
    let dead_after = fx.read_meta(dead_job);
    assert_eq!(dead_after.status, "failed");
    assert_eq!(opt_str(&dead_after.reason), Some("runner_died"));
    // No live waiter and no injected MailNotifier: honest failure.
    assert_eq!(dead_after.notify, "failed");

    // ---- 5b. adopt: leader transfers the reaped job to supB.
    let adopted = leader.adopt(Some(&leader_caller), &SubcliAdoptParams {
            job: dead_job.to_string(),
            to: "supB".to_string(),
            ..SubcliAdoptParams::default()
        })
        .unwrap();
    assert!(adopted.ok);
    assert_eq!(adopted.from.as_deref(), Some("supA"));
    assert_eq!(adopted.to, "supB");
    let after_adopt = fx.read_meta(dead_job);
    assert_eq!(after_adopt.parent_name, "supB");
    let adoptions = after_adopt
        .adoptions
        .clone()
        .flatten()
        .expect("adoptions trail");
    assert_eq!(adoptions.len(), 1);
    assert_eq!(adoptions[0].to, Some(Some("supB".to_string())));

    // ---- 5c. worktree (host, --repo alt repo) + attachInfo copy.
    let created = host.worktree(Some(&host_caller), &SubcliWorktreeCreateParams {
            title: "副本任务".to_string(),
            repo: Some(Some("altrepo".to_string())),
            ..SubcliWorktreeCreateParams::default()
        })
        .unwrap();
    assert!(is_valid_job_id(&created.job));
    assert!(Path::new(&created.worktree).exists());
    assert_eq!(created.base_branch, Some(Some("main".to_string())));
    let copy_attach = host.attach_info(Some(&host_caller), &SubcliAttachInfoParams {
            job: created.job.clone(),
            ..SubcliAttachInfoParams::default()
        })
        .unwrap();
    assert_eq!(copy_attach.backend, "worktree");
    assert_eq!(copy_attach.worktree.as_deref(), Some(created.worktree.as_str()));
    // C1410 #5: native-copy meta carries explicit nulls on disk.
    let copy_meta_text =
        std::fs::read_to_string(job_dir_for(&fx.root, &created.job).join("meta.json")).unwrap();
    let copy_meta_json: serde_json::Value = serde_json::from_str(&copy_meta_text).unwrap();
    assert_eq!(copy_meta_json["timeoutMinutes"], serde_json::Value::Null);
    assert_eq!(copy_meta_json["stallMinutes"], serde_json::Value::Null);
    assert_eq!(copy_meta_json["verify"], serde_json::Value::Null);
    let copy_meta = fx.read_meta(&created.job);
    assert_eq!(copy_meta.timeout_minutes, Some(None));
    assert_eq!(copy_meta.stall_minutes, Some(None));
    assert_eq!(copy_meta.verify, Some(None));

    // ---- 5d. worktrees snapshot + gc (days=0 force).
    let snapshot = sup_write.worktrees(Some(&sup_caller), &SubcliWorktreeParams {
            dir: Some(fx.root.to_string_lossy().into_owned()),
            ..SubcliWorktreeParams::default()
        })
        .unwrap();
    assert_eq!(snapshot.ok, Some(true));
    assert!(snapshot.summary.expect("summary").total_jobs >= 5);
    // Orphan worktree dir for GC to prune.
    let orphan_wt = fx.root.join("work/subcli/worktrees/orphan-gc-x");
    std::fs::create_dir_all(&orphan_wt).unwrap();
    std::fs::write(orphan_wt.join("x.txt"), "orphan").unwrap();
    let gc = host.gc(Some(&host_caller), &SubcliGcParams {
            days: Some(0),
            force: Some(true),
            ..SubcliGcParams::default()
        })
        .unwrap();
    assert_eq!(gc.ok, Some(true));
    assert_eq!(gc.exit_code, Some(0));
    assert!(
        !gc.snapshot.expect("snapshot").jobs.iter().any(|j| j.job == dead_job),
        "expired reaped job must be GC'd"
    );
    assert!(!orphan_wt.exists(), "orphan worktree pruned");

    // ---- 6. verifier + nested gates.
    let verifier_caller = fx.verifier_caller();
    let verifier = fx.verifier_service(&socket);
    let err = verifier.spawn(Some(&verifier_caller), &fx.task_params(&task_b)).unwrap_err();
    assert_eq!(err.code, "FORBIDDEN_VERIFIER_SUBCLI");
    assert_eq!(err.exit_code, 4);
    let err = verifier.cancel(Some(&verifier_caller), &SubcliCancelParams {
            job: job_b.clone(),
            ..SubcliCancelParams::default()
        })
        .unwrap_err();
    assert_eq!(err.code, "FORBIDDEN_VERIFIER_SUBCLI");
    assert_eq!(err.exit_code, 4);

    let mut nested_env = BTreeMap::from([(
        "CODINGHUB_SUBCLI_JOB".to_string(),
        "suba-20261224-120000-ab12".to_string(),
    )]);
    nested_env.extend(BTreeMap::from([(
        "HC_TERMINAL_ID".to_string(),
        "term-supA".to_string(),
    )]));
    let nested_caller = fx.nested_caller();
    let nested = fx.service(&socket, &nested_env, "write");
    let err = nested.spawn(Some(&nested_caller), &fx.task_params(&task_b)).unwrap_err();
    assert_eq!(err.code, "SUBCLI_FORBIDDEN");
    assert_eq!(err.exit_code, 2);
    let err = nested.status(Some(&nested_caller), &SubcliStatusParams::default())
        .unwrap_err();
    assert_eq!(err.code, "SUBCLI_FORBIDDEN");
    assert_eq!(err.exit_code, 2);

    let err = sup_write.dispatch(Some(&sup_caller), "subcli.nope", serde_json::json!({}))
        .unwrap_err();
    assert_eq!(err.exit_code, 2);
}

/// C1408 #3: merge must probe the backend pane (resume/discard
///口径), not just `runner_pid` — a done job whose tmux pane is
/// still alive cannot merge; after the pane dies it can.
#[test]
fn merge_blocked_while_pane_alive() {
    use codinghub_subcli::worktree::{
        CommitWorktreeOpts, CreateWorktreeOpts, IncludeBudget, SeedSelection, commit_worktree,
        create_worktree,
    };
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let socket = guard.socket().to_string();
    let job_id = "suba-20261224-140000-ab12";
    let created = create_worktree(&CreateWorktreeOpts {
        project_root: fx.root.clone(),
        repo_dir: fx.repo.clone(),
        job_id: job_id.to_string(),
        allow_dirty_base: false,
        seeds: SeedSelection::List(vec![]),
        port: Some(41099),
        setup_hook: String::new(),
        setup_timeout_ms: 10_000,
        include_budget: IncludeBudget::default(),
        base_env: BTreeMap::new(),
    })
    .unwrap();
    std::fs::write(created.worktree_dir.join("pane-feature.txt"), "feature\n").unwrap();
    commit_worktree(&CommitWorktreeOpts {
        worktree_dir: created.worktree_dir.clone(),
        job_id: job_id.to_string(),
        subcli_name: "test".to_string(),
        title: "pane feature".to_string(),
        seeded_paths: vec![],
    })
    .unwrap();

    // A live sleep pane on the isolated server, recorded in meta.
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for key in ["PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "SHELL", "TERM", "TMPDIR"] {
        if let Ok(v) = std::env::var(key) {
            env.insert(key.to_string(), v);
        }
    }
    let backend = codinghub_subcli::backends::make_backend("tmux", &env, Some(&socket), None);
    let locator = backend
        .spawn_pane(&SpawnPaneRequest {
            project_root: fx.root.clone(),
            job_id: job_id.to_string(),
            parent_name: "supA".to_string(),
            parent_term: Some("term-supA".to_string()),
            cwd: created.worktree_dir.clone(),
            argv: vec!["/bin/sleep".to_string(), "60".to_string()],
            env: BTreeMap::new(),
            labels: BTreeMap::new(),
        })
        .unwrap();
    let locator_clone = locator.clone();
    let mut meta: SubcliJobMeta = serde_json::from_value(serde_json::json!({
        "job": job_id,
        "subcli": "suba",
        "parentName": "supA",
        "parentTerm": "term-supA",
        "parentNativeId": "nat-supA",
        "backend": "tmux",
        "cli": "opencode",
        "model": "demo-model",
        "effort": "",
        "role": "write",
        "title": "pane alive merge gate",
        "rust": false,
        "rustReason": null,
        "cwd": created.worktree_dir.to_string_lossy(),
        "repo": "repo",
        "worktree": created.worktree_dir.to_string_lossy(),
        "branch": created.branch,
        "baseSha": created.base_sha,
        "baseBranch": "main",
        "seededPaths": [],
        "dirtyBase": false,
        "worktreePort": 41099,
        "worktreeSetup": null,
        "worktreeTeardown": null,
        "status": "done",
        "reason": null,
        "attempts": 1,
        "maxAttempts": 2,
        "timeoutMinutes": 5,
        "stallMinutes": 5,
        "verify": [],
        "files": [],
        "sessionId": null,
        "runnerPid": null,
        "childPid": null,
        "tmuxSocket": locator.socket,
        "tmuxSession": locator.session,
        "tmuxWindow": locator.window,
        "tmuxPaneId": locator.pane_id,
        "tmuxTarget": locator.target,
        "createdAt": "2026-12-24T12:00:00.000Z",
        "startedAt": "2026-12-24T12:00:01.000Z",
        "endedAt": "2026-12-24T12:00:02.000Z",
        "notify": "none",
        "mailId": null,
        "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"reasoning":0,"totalTokens":0,"cost":0},
        "verifyResults": [],
        "outOfScopeFiles": [],
        "changedFiles": [],
        "diffStat": "",
        "errorMessage": null,
        "resumeMessage": null
    }))
    .unwrap();
    meta.job = job_id.to_string();
    let job_dir = job_dir_for(&fx.root, job_id);
    std::fs::create_dir_all(&job_dir).unwrap();
    write_job_meta(&job_dir, &meta).unwrap();
    let head_before = git(&fx.repo, &["rev-parse", "HEAD"]).trim().to_string();
    let branch_on_main = |fx: &Fixture, branch: &str| {
        Command::new("git")
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .current_dir(&fx.repo)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };

    let sup_caller = fx.sup_caller();
    let sup = fx.sup_service(&socket, "write");
    let err = sup.merge(Some(&sup_caller), &SubcliMergeParams {
            job: job_id.to_string(),
            ..SubcliMergeParams::default()
        })
        .unwrap_err();
    assert_eq!(err.exit_code, 4, "{err:?}");
    assert!(err.message.contains("仍在运行中"), "{}", err.message);
    assert!(err.message.contains("禁止合并"), "{}", err.message);
    // Zero mutation while the pane lives.
    assert!(created.worktree_dir.exists());
    assert!(branch_on_main(&fx, &format!("subcli/{job_id}")));
    assert!(!fx.repo.join("pane-feature.txt").exists());
    assert_eq!(git(&fx.repo, &["rev-parse", "HEAD"]).trim(), head_before);
    assert_eq!(fx.read_meta(job_id).status, "done");

    // Pane gone -> merge proceeds.
    assert!(backend.kill_pane(&locator_clone));
    let merged = sup.merge(Some(&sup_caller), &SubcliMergeParams {
            job: job_id.to_string(),
            ..SubcliMergeParams::default()
        })
        .unwrap();
    assert!(merged.ok);
    assert!(fx.repo.join("pane-feature.txt").exists());
    assert!(!created.worktree_dir.exists());
}

#[test]
fn herdr_backend_with_fake_hc() {
    // No tmux server is started in this test at all.
    let fx = Fixture::new();
    let rt_dir = fx.root.join("rt");
    std::fs::create_dir_all(&rt_dir).unwrap();
    let mut env = BTreeMap::new();
    for key in ["PATH", "HOME", "USER", "LANG", "TERM"] {
        if let Ok(v) = std::env::var(key) {
            env.insert(key.to_string(), v);
        }
    }
    env.insert("XDG_RUNTIME_DIR".to_string(), rt_dir.to_string_lossy().into_owned());
    env.insert("HC_BIN".to_string(), fx.fake_hc.to_string_lossy().into_owned());
    env.insert(
        "FAKE_HC_STATE".to_string(),
        fx.hc_state.to_string_lossy().into_owned(),
    );
    let backend = HerdrBackend::new(Some(&fx.fake_hc), &env);
    assert_eq!(backend.backend_name(), "herdr");
    let locator = backend
        .spawn_pane(&SpawnPaneRequest {
            project_root: fx.root.clone(),
            job_id: "suba-20261224-120000-ab12".to_string(),
            parent_name: "supA".to_string(),
            parent_term: Some("term-supA".to_string()),
            cwd: fx.root.clone(),
            argv: vec!["/bin/true".to_string()],
            env: BTreeMap::new(),
            labels: BTreeMap::new(),
        })
        .unwrap();
    assert_eq!(locator.backend, "herdr");
    assert_eq!(
        locator.herdr_name.as_deref(),
        Some("suba-20261224-120000-ab12")
    );
    assert!(backend.is_pane_alive(&locator));
    let pane_text = backend.capture_pane(&locator, Some(10));
    assert!(pane_text.contains("fake pane output"), "{pane_text}");
    // The lines argument must reach `hc read`.
    let read_args =
        std::fs::read_to_string(fx.hc_state.join("read-args.log")).unwrap_or_default();
    assert!(read_args.contains("--lines 10"), "{read_args}");
    // Stage 196 / C1674 CLI fallback (`hc run --bg`): carries env via 0600 one-shot
    // file under `$XDG_RUNTIME_DIR/codinghub-subcli-env/` and never passes env values
    // or unsupported `--env`/`--outlive-parent`/`--no-notify`/`--no-parent` flags.
    let run_args =
        std::fs::read_to_string(fx.hc_state.join("run-args.log")).unwrap_or_default();
    assert!(run_args.contains("--bg"), "{run_args}");
    assert!(run_args.contains("codinghub-subcli-env/"), "{run_args}");
    assert!(!run_args.contains("--env"), "{run_args}");
    assert!(!run_args.contains("--outlive-parent"), "{run_args}");
    assert!(!run_args.contains("--no-notify"), "{run_args}");
    assert!(!run_args.contains("--no-parent"), "{run_args}");
    assert!(backend.kill_pane(&locator));
    // kill is followed by a terminal-record rm.
    let rm_log = std::fs::read_to_string(fx.hc_state.join("rm.log")).unwrap_or_default();
    assert!(rm_log.contains("rm addr-suba-20261224-120000-ab12"), "{rm_log}");
    assert!(!backend.is_pane_alive(&locator));

    // attachInfo for a herdr meta (old meta without backend probes
    // as tmux — covered by the main flow; here an explicit herdr meta).
    let mut meta: SubcliJobMeta = serde_json::from_value(serde_json::json!({
        "job": "suba-20261224-120000-ab12",
        "subcli": "suba",
        "parentName": "supA",
        "cli": "opencode",
        "model": "demo-model",
        "role": "read",
        "title": "herdr job",
        "backend": "herdr",
        "herdrAddress": "addr-x",
        "herdrName": "x",
        "status": "running",
        "createdAt": "2026-12-24T00:00:00.000Z"
    }))
    .unwrap();
    meta.job = "suba-20261224-120000-ab12".to_string();
    let info = backend.attach_info(&fx.root, &meta);
    assert_eq!(info.backend, "herdr");
    assert!(info.command.unwrap_or_default().contains("hc read"));
}

#[test]
fn tmux_backend_probe_semantics() {
    // Direct backend probe: dead socket must report not-matched,
    // and a fresh isolated server reports matched=false until a
    // pane exists (never touching the host tmux).
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let service = fx.host_service(guard.socket());
    let _ = service;
    let mut env = BTreeMap::new();
    for key in ["PATH", "HOME", "USER", "TERM"] {
        if let Ok(v) = std::env::var(key) {
            env.insert(key.to_string(), v);
        }
    }
    let backend = codinghub_subcli::backends::make_backend(
        "tmux",
        &env,
        Some(guard.socket()),
        None,
    );
    let mut meta: SubcliJobMeta = serde_json::from_value(serde_json::json!({
        "job": "suba-20261224-120000-ab12",
        "subcli": "suba",
        "parentName": "supA",
        "cli": "opencode",
        "model": "demo-model",
        "role": "read",
        "title": "probe job",
        "status": "running",
        "tmuxSocket": guard.socket(),
        "tmuxSession": "subcli",
        "tmuxWindow": "probe/win",
        "tmuxPaneId": "%4242",
        "createdAt": "2026-12-24T00:00:00.000Z"
    }))
    .unwrap();
    meta.job = "suba-20261224-120000-ab12".to_string();
    let probe = backend.probe_meta(&fx.root, &meta);
    assert!(!probe.matched);
    assert!(!probe.alive);
    // Old meta without backend field defaults to tmux probing.
    assert_eq!(
        codinghub_subcli::backends::backend_name_of_meta(&meta),
        "tmux"
    );
    let _ = job_params("x");
}

/// C1410 #1: no core-verified caller -> CALLER_UNVERIFIED (never a
/// silent host-human fallback from env).
#[test]
fn missing_verified_caller_is_rejected() {
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let host = fx.host_service(guard.socket());
    let err = host
        .status(None, &SubcliStatusParams::default())
        .unwrap_err();
    assert_eq!(err.code, "CALLER_UNVERIFIED");
    assert_eq!(err.exit_code, 4);
    let task = fx.write_task("callerless.md", "无调用者派发");
    let err = host.spawn(None, &fx.task_params(&task)).unwrap_err();
    assert_eq!(err.code, "CALLER_UNVERIFIED");
    let err = host
        .dispatch(None, "subcli.status", serde_json::json!({}))
        .unwrap_err();
    assert_eq!(err.code, "CALLER_UNVERIFIED");
}

/// C1410 #10: an invalid explicit --wait is rejected before any
/// job directory/worktree is created (exit 2, zero residue).
#[test]
fn invalid_wait_rejected_before_creation() {
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let sup_caller = fx.sup_caller();
    let service = fx.sup_service(guard.socket(), "write");
    let task = fx.write_task("waitbad.md", "非法等待");
    let jobs_root = jobs_root_dir(&fx.root);
    for bad in [
        serde_json::json!("abc"),
        serde_json::json!(-5),
        serde_json::json!("NaN"),
        serde_json::json!("inf"),
    ] {
        let mut params = fx.task_params(&task);
        params.wait = Some(bad.clone());
        let err = service.run(Some(&sup_caller), &params).unwrap_err();
        assert_eq!(err.code, "INVALID_PARAMS", "{bad}");
        assert_eq!(err.exit_code, 2, "{bad}");
        let residue = std::fs::read_dir(&jobs_root)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        assert!(!residue, "invalid --wait {bad} left job residue");
    }
}

/// C1410 #2: a relative task-file path resolves against the
/// caller's cwd; without a caller cwd it is refused outright.
#[test]
fn relative_task_path_uses_caller_cwd() {
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let service = fx.sup_service(guard.socket(), "write");
    let task = fx.write_task("relpath.md", "相对路径派发");
    let mut params = fx.task_params(&task);
    params.file = Some(Some("tasks/relpath.md".to_string()));
    params.wait = Some(serde_json::json!(30));

    let no_cwd = VerifiedCaller {
        seat: Some("supA".to_string()),
        position: Some("supervisor".to_string()),
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: Some("term-supA".to_string()),
        cwd: PathBuf::new(),
        project_root: None,
        is_external: false,
        source: "test".to_string(),
        pid: None,
        lang: None,
    };
    let err = service.run(Some(&no_cwd), &params).unwrap_err();
    assert_eq!(err.code, "INVALID_PARAMS");
    assert!(err.message.contains("cwd"), "{}", err.message);

    // Supervisor write dispatch needs the leader kickoff first.
    let leader_caller = fx.leader_caller();
    let leader = fx.leader_service(guard.socket());
    leader
        .kickoff(
            Some(&leader_caller),
            &SubcliKickoffParams {
                stage: "185".to_string(),
                to: "supA".to_string(),
                ..SubcliKickoffParams::default()
            },
        )
        .unwrap();
    let caller = fx.sup_caller();
    let run = service.run(Some(&caller), &params).unwrap();
    assert!(
        run.ok,
        "relative task via caller_cwd failed: {run:?}\n{}",
        fx.job_diag(&run.job)
    );
}

/// C1410 #3: with neither an injected policy path nor an install
/// root, dispatch is rejected — a project-local policy file (the
/// fixture writes one) and any embedded default no longer count.
#[test]
fn policy_not_injected_rejects_dispatch() {
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let base = fx.host_service(guard.socket());
    let cfg = base.config().clone();
    let service = SubcliService::new(SubcliServiceConfig {
        policy_path: None,
        install_root: None,
        ..cfg
    });
    let caller = fx.host_caller();
    let task = fx.write_task("nopolicy.md", "无策略派发");
    let err = service
        .spawn(Some(&caller), &fx.task_params(&task))
        .unwrap_err();
    assert_eq!(err.code, "POLICY_INVALID", "{err:?}");
}

/// C1410 #13: the pane process inherits the caller's full
/// environment (PATH/HOME/provider secret) minus only the legacy
/// stripped keys.
#[test]
fn pane_env_forwards_full_env_minus_stripped() {
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let dump = fx.root.join("pane-env-dump.txt");
    let script = fx.root.join("fake-bin/dump-pane-env.sh");
    write_executable_atomic(
        &script,
        &format!("#!/bin/sh\nenv > '{}'\nexit 0\n", dump.display()),
    );
    let mut caller_env = BTreeMap::new();
    caller_env.insert("MY_PROVIDER_API_KEY".to_string(), "provider-secret-123".to_string());
    caller_env.insert("HC_TERMINAL_ID".to_string(), "term-supA".to_string());
    caller_env.insert("HERDR_SESSION".to_string(), "banned-herdr".to_string());
    caller_env.insert("TMUX_PANE".to_string(), "%banned".to_string());
    caller_env.insert("CLAUDE_CODE_TOKEN".to_string(), "banned-claude".to_string());
    caller_env.insert(
        "CODINGHUB_SUBCLI_JOB".to_string(),
        "suba-20990101-000000-0000".to_string(),
    );
    let base = fx.service(guard.socket(), &caller_env, "write");
    let cfg = base.config().clone();
    let service = SubcliService::new(SubcliServiceConfig {
        pane_bin: Some(script),
        ..cfg
    });
    let caller = fx.host_caller();
    let task = fx.write_task("paneenv.md", "透传环境");
    service
        .spawn(Some(&caller), &fx.task_params(&task))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let text = loop {
        if let Ok(text) = std::fs::read_to_string(&dump) {
            break text;
        }
        assert!(Instant::now() < deadline, "pane env dump never appeared");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(text.contains("MY_PROVIDER_API_KEY=provider-secret-123"), "{text}");
    assert!(text.contains("PATH="), "{text}");
    assert!(text.contains("HOME="), "{text}");
    assert!(!text.contains("HC_TERMINAL_ID="), "{text}");
    assert!(!text.contains("HERDR_SESSION="), "{text}");
    assert!(!text.contains("TMUX_PANE="), "{text}");
    assert!(!text.contains("CLAUDE_CODE_TOKEN="), "{text}");
    assert!(
        !text.contains("CODINGHUB_SUBCLI_JOB=suba-20990101-000000-0000"),
        "caller's own subcli job marker must be stripped: {text}"
    );
}

/// C1410 #2: an explicit --repo relative path resolves against
/// the caller's cwd (here a subdirectory of the project root),
/// not against the project root.
#[test]
fn worktree_repo_resolves_against_caller_cwd() {
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let host = fx.host_service(guard.socket());
    let tasks_dir = fx.root.join("tasks");
    std::fs::create_dir_all(&tasks_dir).unwrap();
    let caller = VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: true,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: tasks_dir,
        project_root: None,
        is_external: false,
        source: "test".to_string(),
        pid: None,
        lang: None,
    };
    let created = host
        .worktree(
            Some(&caller),
            &SubcliWorktreeCreateParams {
                title: "相对 repo 副本".to_string(),
                repo: Some(Some("../altrepo".to_string())),
                ..SubcliWorktreeCreateParams::default()
            },
        )
        .unwrap();
    assert!(Path::new(&created.worktree).exists());
    // Stored repo stays project-relative for later merge/discard.
    let meta = fx.read_meta(&created.job);
    assert_eq!(meta.repo, "altrepo");
}

/// C1410 #7: a pane-launch failure rolls back the worktree and
/// branch and marks the job failed/launch_failed (never a live
/// pending job pointing at a discarded worktree).
#[test]
fn launch_failure_rolls_back_worktree_and_marks_failed() {
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let base = fx.host_service(guard.socket());
    let mut cfg = base.config().clone();
    cfg.tmux_socket = None;
    cfg.backend = Some("herdr".to_string());
    cfg.hc_bin = Some(PathBuf::from("/nonexistent/hc-binary-for-rollout-test"));
    let service = SubcliService::new(cfg);
    let caller = fx.host_caller();
    let task = fx.write_task("launchfail.md", "启动失败回滚");
    let err = service
        .spawn(Some(&caller), &fx.task_params(&task))
        .unwrap_err();
    assert_eq!(err.exit_code, 4, "{err:?}");
    let jobs = list_all_job_metas(&fx.root);
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    let meta = &jobs[0].meta;
    assert_eq!(meta.status, "failed");
    assert_eq!(opt_str(&meta.reason), Some("launch_failed"));
    let wt = opt_str(&meta.worktree).expect("worktree recorded before rollback");
    assert!(!Path::new(wt).exists(), "worktree rolled back: {wt}");
    let branch = opt_str(&meta.branch).expect("branch recorded before rollback");
    let branch_check = Command::new("git")
        .args(["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
        .current_dir(&fx.repo)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(!branch_check, "branch rolled back: {branch}");
    assert!(!jobs[0].job_dir.join("wait.lock").exists());
}

/// C1410 #10: an explicit --wait always beats
/// CODINGHUB_SUBCLI_WAIT_MS (here: explicit 0 must return
/// immediately even though the env default asks for 60s).
#[test]
fn explicit_wait_beats_env_wait_ms() {
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let mut env = BTreeMap::new();
    env.insert("CODINGHUB_SUBCLI_WAIT_MS".to_string(), "60000".to_string());
    let service = fx.service(guard.socket(), &env, "sleep");
    let caller = fx.host_caller();
    let task = fx.write_task("waitprio.md", "等待优先级");
    let mut params = fx.task_params(&task);
    params.wait = Some(serde_json::json!(0));
    let started = Instant::now();
    let run = service.run(Some(&caller), &params).unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(45),
        "explicit --wait 0 must win over env WAIT_MS (took {elapsed:?})"
    );
    assert!(
        !run.ok,
        "run={run:?}\n{}",
        fx.job_diag(&run.job)
    );
    assert_eq!(
        run.status, "running",
        "run={run:?}\n{}",
        fx.job_diag(&run.job)
    );
    service
        .cancel(
            Some(&caller),
            &SubcliCancelParams {
                job: run.job.clone(),
                ..SubcliCancelParams::default()
            },
        )
        .unwrap();
}

/// C1410 #2: resume --message-file resolves against caller_cwd.
#[test]
fn resume_message_file_resolves_against_caller_cwd() {
    let fx = Fixture::new();
    let guard = TmuxGuard::new();
    let service = fx.host_service(guard.socket());
    let caller = fx.host_caller();
    let task = fx.write_task("resume-rel.md", "续接相对消息文件");
    let mut params = fx.task_params(&task);
    params.wait = Some(serde_json::json!(30));
    let run = service.run(Some(&caller), &params).unwrap();
    assert_eq!(
        run.status, "done",
        "run={run:?}\n{}",
        fx.job_diag(&run.job)
    );
    std::fs::write(
        fx.root.join("tasks/resume-msg.txt"),
        "请按评审意见修正。\n",
    )
    .unwrap();
    let resumed = service
        .resume(
            Some(&caller),
            &SubcliResumeParams {
                job: run.job.clone(),
                message_file: Some("tasks/resume-msg.txt".to_string()),
                ..SubcliResumeParams::default()
            },
        )
        .unwrap();
    assert!(resumed.ok);
    // A caller without cwd is refused the relative path outright.
    let no_cwd = fx.host_caller_without_cwd();
    let err = service
        .resume(
            Some(&no_cwd),
            &SubcliResumeParams {
                job: run.job.clone(),
                message_file: Some("tasks/resume-msg.txt".to_string()),
                ..SubcliResumeParams::default()
            },
        )
        .unwrap_err();
    // Either the job is already running again (state) or the
    // relative path is refused — never a silent project-root read.
    assert!(
        err.code == "INVALID_PARAMS" || err.code == "STATE_INVALID",
        "{err:?}"
    );
    let _ = service.cancel(
        Some(&caller),
        &SubcliCancelParams {
            job: run.job.clone(),
            ..SubcliCancelParams::default()
        },
    );
}

/// Item 14: completion notifications flow through the injected
/// `MailNotifier` (fake records the call, `notify="mail"` +
/// `mailId` land on the meta); without a notifier the honest
/// settlement is `notify="failed"`; with a live waiter it stays
/// `waiter` and the notifier is not called.
#[test]
fn mail_notifier_injected_missing_and_waiter() {
    use std::sync::{Arc, Mutex};

    struct FakeNotifier {
        calls: Mutex<Vec<(String, String)>>,
    }
    impl codinghub_subcli::runner::MailNotifier for FakeNotifier {
        fn notify_subcli_done(
            &self,
            _project_root: &Path,
            meta: &SubcliJobMeta,
            card_text: &str,
        ) -> Result<String, String> {
            self.calls
                .lock()
                .unwrap()
                .push((meta.job.clone(), card_text.to_string()));
            Ok("mail-fake-1".to_string())
        }
    }

    let fx = Fixture::new();
    let task_text =
        "---\ntitle: mail notifier probe\nrole: read\n---\n\n只读探查任务。\n";
    let make_job = |job_id: &str| {
        let mut meta: SubcliJobMeta = serde_json::from_value(serde_json::json!({
            "job": job_id,
            "subcli": "suba",
            "parentName": "supA",
            "cli": "opencode",
            "model": "demo-model",
            "role": "read",
            "title": "mail notifier probe",
            "backend": "tmux",
            "status": "pending",
            "cwd": "repo",
            "createdAt": "2026-12-24T00:00:00.000Z"
        }))
        .unwrap();
        meta.job = job_id.to_string();
        init_job_directory(&fx.root, &meta, task_text).unwrap();
        meta
    };
    let pane_env = |extra: &[(&str, &str)]| {
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        for key in ["PATH", "HOME", "USER", "LOGNAME", "LANG", "TERM"] {
            if let Ok(v) = std::env::var(key) {
                env.insert(key.to_string(), v);
            }
        }
        env.insert(
            "CODINGHUB_SUBCLI_POLICY_PATH".to_string(),
            fx.root
                .join("config")
                .join("subcli-policy.toml")
                .to_string_lossy()
                .into_owned(),
        );
        env.insert(
            "CODINGHUB_INSTALL_ROOT".to_string(),
            fx.install_root.to_string_lossy().into_owned(),
        );
        env.insert(
            "CODINGHUB_SUBCLI_BIN_OPENCODE".to_string(),
            fx.fake_cli_for_mode("read")
                .to_string_lossy()
                .into_owned(),
        );
        env.insert("CODINGHUB_SUBCLI_RETRY_WAIT_MS".to_string(), "10".to_string());
        for (k, v) in extra {
            env.insert(k.to_string(), v.to_string());
        }
        env
    };

    // 1. Injected fake notifier receives the card; mailId lands.
    let job1 = "suba-20261224-120000-ab12";
    make_job(job1);
    let fake = Arc::new(FakeNotifier {
        calls: Mutex::new(Vec::new()),
    });
    let finished = codinghub_subcli::runner::run_pane_with_env_and_notifier(
        &fx.root,
        job1,
        &pane_env(&[]),
        Some(fake.clone() as Arc<dyn codinghub_subcli::runner::MailNotifier>),
    )
    .unwrap();
    assert_eq!(finished.status, "done", "{finished:?}");
    assert_eq!(finished.notify, "mail");
    assert_eq!(finished.mail_id, Some(Some("mail-fake-1".to_string())));
    let calls = fake.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, job1);
    assert!(calls[0].1.contains(job1), "card text lacks job id");
    drop(calls);

    // 2. No notifier and no waiter: honest "failed", never "none".
    let job2 = "suba-20261224-120001-ab13";
    make_job(job2);
    let finished2 =
        codinghub_subcli::runner::run_pane_with_env(&fx.root, job2, &pane_env(&[])).unwrap();
    assert_eq!(finished2.status, "done", "{finished2:?}");
    assert_eq!(finished2.notify, "failed");
    assert_eq!(finished2.mail_id, Some(None));

    // 3. Live waiter: notify=waiter and the notifier stays silent.
    let job3 = "suba-20261224-120002-ab14";
    make_job(job3);
    write_wait_lock(
        &job_dir_for(&fx.root, job3),
        std::process::id() as i64,
    )
    .unwrap();
    let finished3 = codinghub_subcli::runner::run_pane_with_env_and_notifier(
        &fx.root,
        job3,
        &pane_env(&[]),
        Some(fake.clone() as Arc<dyn codinghub_subcli::runner::MailNotifier>),
    )
    .unwrap();
    assert_eq!(finished3.notify, "waiter", "{finished3:?}");
    assert_eq!(fake.calls.lock().unwrap().len(), 1);
}
