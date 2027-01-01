//! Stage 196 (S2 + Errata C1670 + C1673 + C1674) regression tests:
//! - Direct `herdr-core` UDS JSON-RPC `hello` + `terminal.{run,list,read,kill,rm}`
//! - C1674 Option A: whitelisted safe keys only in `params["env"]`, ZERO secrets in `argv` / `params["env"]`,
//!   `0600` NUL-delimited one-shot file under `$XDG_RUNTIME_DIR/codinghub-subcli-env/` (no `/tmp` fallback),
//!   quotes/newlines/`$()` preserved verbatim without `source`/`eval`, file unlinked before `exec`,
//!   and caller cleanup on spawn failure, cancel, and TTL expiry
//! - Strict fake-`hc` anti-fake-green CLI fallback (`hc run --bg`, never `--env`/secrets in argv)
//! - Project-wide concurrency gates + hot-reloaded `limits.json` + concurrent race serialization + `resume` limits
//! - Failure rollback (`resume` restores status/review_resumes; `spawn` failed worktree cleanup records error without blocking quota)
//! - Non-solo `leader` rejection (`ROLE_FORBIDDEN`, exit 4) vs solo `leader` allowed; managed worktree fail-closed

use codinghub_rpc_types::subcli::{SubcliJobMeta, SubcliResumeParams, SubcliRole, SubcliTaskParams};
use codinghub_subcli::backends::herdr::HerdrBackend;
use codinghub_subcli::backends::{
    ONE_SHOT_ENV_DIR_NAME, SpawnPaneRequest, TerminalBackend, cleanup_one_shot_env_files_for_job,
};
use codinghub_subcli::jobs::*;
use codinghub_subcli::rpc::{SubcliService, SubcliServiceConfig};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier, Mutex};
use tempfile::tempdir;

const MULTI_SEAT_ROSTER: &str = "\
mode: M
full_access: true
verifier_mode: leader

## 成员
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 | 备注 |
|---|---|---|---|---|---|---|
| leader | leader | claude | term-leader | nat-leader | 在线 |  |
| supA | supervisor | claude | term-supA | nat-supA | 在线 |  |
| supB | supervisor | claude | term-supB | nat-supB | 在线 |  |
| human | human | — | — | — | — | 宿主机 |

## subcli
max_running: 9
max_write: 9
backend: herdr

| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|
| sub_l | leader | term-leader | opencode | demo-model | — | 在线 |  |
| sub_a | supA | term-supA | opencode | demo-model | — | 在线 |  |
| sub_b | supB | term-supB | opencode | demo-model | — | 在线 |  |
";

const SOLO_LEADER_ROSTER: &str = "\
mode: S
full_access: true
verifier_mode: leader

## 成员
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 | 备注 |
|---|---|---|---|---|---|---|
| leader | leader | claude | term-leader | nat-leader | 在线 |  |
| supPaused | supervisor | claude | term-supP | nat-supP | ⏸ |  |
| human | human | — | — | — | — | 宿主机 |

## subcli
max_running: 6
max_write: 2

| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|
| sub_l | leader | term-leader | opencode | demo-model | — | 在线 |  |
";

const POLICY_TOML: &str = "\
schema_version = 1\n\
[defaults]\n\
allowed_read_dirs = [\"repo\", \"tmp\"]\n\
forbidden_dirs = [\"ledger\", \"work\"]\n\
[profiles.default.read]\n\
network = false\n\
allow_task_network_override = true\n\
[profiles.default.write]\n\
network = false\n\
allow_task_network_override = false\n\
write_scope = \"worktree\"\n\
[profiles.supervisor.read]\n\
network = false\n\
allow_task_network_override = true\n\
[profiles.supervisor.write]\n\
network = false\n\
allow_task_network_override = false\n\
write_scope = \"worktree\"\n\
";

fn make_caller(seat: &str, position: &str) -> VerifiedCaller {
    VerifiedCaller {
        seat: Some(seat.to_string()),
        position: Some(position.to_string()),
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: Some(format!("term-{seat}")),
        cwd: PathBuf::from("/tmp"),
        project_root: None,
        is_external: false,
        source: "test".to_string(),
        pid: None,
        lang: None,
    }
}

fn make_job_meta(job: &str, parent: &str, role: SubcliRole, status: &str) -> SubcliJobMeta {
    let mut meta: SubcliJobMeta = serde_json::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/meta-sample-full.json"),
        )
        .unwrap(),
    )
    .unwrap();
    meta.job = job.to_string();
    meta.parent_name = parent.to_string();
    meta.role = role;
    meta.status = status.to_string();
    meta.rust = false;
    meta.files = vec!["docs/a.md".to_string()];
    meta.worktree = Some(None);
    meta.runner_pid = Some(None);
    meta
}

fn write_job(root: &Path, meta: &SubcliJobMeta) {
    let dir = job_dir_for(root, &meta.job);
    std::fs::create_dir_all(&dir).unwrap();
    write_job_meta(&dir, meta).unwrap();
}

fn write_limits_json(home: &Path, body: &str) {
    let dir = home.join(".config").join("codinghub");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("limits.json"), body).unwrap();
}

fn init_git_repo(repo: &Path) {
    std::fs::create_dir_all(repo).unwrap();
    for args in [
        &["init", "--initial-branch=main"][..],
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.com"][..],
    ] {
        assert!(Command::new("git").args(args).current_dir(repo).status().unwrap().success());
    }
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    assert!(Command::new("git").args(["add", "README.md"]).current_dir(repo).status().unwrap().success());
    assert!(Command::new("git").args(["commit", "-m", "init"]).current_dir(repo).status().unwrap().success());
}

fn count_env_files(rt: &Path) -> usize {
    let dir = rt.join(ONE_SHOT_ENV_DIR_NAME);
    std::fs::read_dir(&dir)
        .map(|d| d.flatten().filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("env")).count())
        .unwrap_or(0)
}

#[test]
fn herdr_uds_direct_terminal_run_zero_secrets_in_argv_and_params_env_and_verbatim_loader() {
    let tmp = tempdir().unwrap();
    let rt_dir = tmp.path().join("rt");
    std::fs::create_dir_all(&rt_dir).unwrap();
    let sock_path = tmp.path().join("herdr-core.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let captured: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);
    let live_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let live_srv = Arc::clone(&live_flag);

    // 6 sequential RPC calls: spawn #1 (with sensitive secret), spawn #2 (safe-only, no parent),
    // list, read, kill, rm
    let server = std::thread::spawn(move || {
        for _ in 0..6 {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;

            let mut hello_line = String::new();
            reader.read_line(&mut hello_line).unwrap();
            let hello: Value = serde_json::from_str(hello_line.trim()).unwrap();
            assert_eq!(hello["method"], "hello");
            writeln!(writer, "{}", json!({"jsonrpc":"2.0","id":0,"result":{"version":"test"}})).unwrap();
            writer.flush().unwrap();

            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            let req: Value = serde_json::from_str(req_line.trim()).unwrap();
            let method = req["method"].as_str().unwrap().to_string();
            let params = req["params"].clone();
            captured_srv.lock().unwrap().push((method.clone(), params.clone()));

            let result = match method.as_str() {
                "terminal.run" => {
                    let name = params["name"].as_str().unwrap();
                    json!({ "address": format!("t-uds-{name}"), "name": name, "state": "live" })
                }
                "terminal.list" => {
                    let st = if live_srv.load(std::sync::atomic::Ordering::SeqCst) { "live" } else { "exited" };
                    json!({ "terminals": [{ "address": "t-uds-suba-20261226-090000-aa01", "name": "suba-20261226-090000-aa01", "state": st, "labels": { "kind": "subcli", "job": "suba-20261226-090000-aa01", "project": "proj" } }] })
                }
                "terminal.read" => json!({ "text": "uds screen output", "complete": true }),
                "terminal.kill" => { live_srv.store(false, std::sync::atomic::Ordering::SeqCst); json!({ "ok": true }) }
                "terminal.rm" => json!({ "ok": true }),
                other => panic!("unexpected RPC method: {other}"),
            };
            writeln!(writer, "{}", json!({"jsonrpc":"2.0","id":req["id"],"result":result})).unwrap();
            writer.flush().unwrap();
        }
    });

    let pwn_marker = tmp.path().join("must-not-exist");
    let tricky_secret = format!("sk-fake-'single'-\"double\"\nline2-$(touch {})", pwn_marker.display());

    let mut env = BTreeMap::new();
    env.insert("HC_SOCKET".to_string(), sock_path.display().to_string());
    env.insert("XDG_RUNTIME_DIR".to_string(), rt_dir.display().to_string());
    env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    env.insert("HOME".to_string(), tmp.path().display().to_string());
    env.insert("HC_TERMINAL_ID".to_string(), "should-strip".to_string());
    env.insert("CLAUDE_SESSION_ID".to_string(), "should-strip".to_string());

    let backend = HerdrBackend::new(None, &env);
    let proj_root = tmp.path().join("proj");
    std::fs::create_dir_all(&proj_root).unwrap();

    // 1. Spawn WITH parent + fake API key + newly added unknown key (default sensitive per C1674 #4)
    let loc1 = backend
        .spawn_pane(&SpawnPaneRequest {
            project_root: proj_root.clone(),
            job_id: "suba-20261226-090000-aa01".to_string(),
            parent_name: "supA".to_string(),
            parent_term: Some("term-supA".to_string()),
            cwd: proj_root.clone(),
            argv: vec![
                "/usr/bin/python3".to_string(),
                "-c".to_string(),
                "import json,os,sys; print(json.dumps({'k':os.environ.get('DEEPSEEK_API_KEY'),'n':os.environ.get('BRAND_NEW_KEY'),'hc':os.environ.get('HC_TERMINAL_ID')}))".to_string(),
            ],
            env: BTreeMap::from([
                ("DEEPSEEK_API_KEY".to_string(), tricky_secret.clone()),
                ("BRAND_NEW_KEY".to_string(), "new-secret-val".to_string()),
            ]),
            labels: BTreeMap::new(),
        })
        .unwrap();
    assert_eq!(loc1.herdr_address.as_deref(), Some("t-uds-suba-20261226-090000-aa01"));
    assert_eq!(count_env_files(&rt_dir), 1);

    // 2. Spawn WITHOUT sensitive keys and WITHOUT parent (`—` -> no_parent: true) -> bare argv, no env file
    let _loc2 = backend
        .spawn_pane(&SpawnPaneRequest {
            project_root: proj_root.clone(),
            job_id: "suba-20261226-090001-aa02".to_string(),
            parent_name: "supA".to_string(),
            parent_term: Some("—".to_string()),
            cwd: proj_root.clone(),
            argv: vec!["/bin/true".to_string()],
            env: BTreeMap::new(),
            labels: BTreeMap::new(),
        })
        .unwrap();

    assert!(backend.is_pane_alive(&loc1));
    assert_eq!(backend.capture_pane(&loc1, Some(25)), "uds screen output");

    // Verify captured RPC payloads BEFORE running loader
    {
        let log = captured.lock().unwrap();
        let (m1, p1) = &log[0];
        assert_eq!(m1, "terminal.run");
        let serialized_p1 = p1.to_string();
        assert!(!serialized_p1.contains("sk-fake-"), "secret leaked into terminal.run payload: {serialized_p1}");
        assert!(!serialized_p1.contains("new-secret-val"), "new unknown key leaked into terminal.run payload: {serialized_p1}");
        assert!(p1["env"].get("DEEPSEEK_API_KEY").is_none());
        assert!(p1["env"].get("BRAND_NEW_KEY").is_none());
        assert!(p1["env"].get("HC_TERMINAL_ID").is_none());
        assert!(p1["env"].get("CLAUDE_SESSION_ID").is_none());
        assert_eq!(p1["env"]["CODINGHUB_SUBCLI_JOB"], json!("suba-20261226-090000-aa01"));
        assert_eq!(p1["outlive_parent"], json!(true));
        assert_eq!(p1["no_notify"], json!(true));
        assert_eq!(p1["no_parent"], json!(false));
        assert_eq!(p1["parent"], json!("term-supA"));

        // Verify env dir is 0700 and file is 0600
        let argv1: Vec<String> = p1["argv"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        let env_file_path = PathBuf::from(&argv1[3]);
        assert_eq!(std::fs::metadata(rt_dir.join(ONE_SHOT_ENV_DIR_NAME)).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&env_file_path).unwrap().permissions().mode() & 0o777, 0o600);

        // Execute loader argv directly (with leaked HC_TERMINAL_ID in env) -> verifies:
        // (1) quotes/newlines/$() arrive verbatim, (2) $(touch ...) was NOT executed,
        // (3) HC_TERMINAL_ID stripped, (4) one-shot file unlinked BEFORE exec!
        let out = Command::new(&argv1[0])
            .args(&argv1[1..])
            .env("HC_TERMINAL_ID", "leaked-from-core")
            .output()
            .unwrap();
        assert!(out.status.success(), "loader stderr: {}", String::from_utf8_lossy(&out.stderr));
        let got: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(got["k"].as_str(), Some(tricky_secret.as_str()));
        assert_eq!(got["n"].as_str(), Some("new-secret-val"));
        assert!(got["hc"].is_null());
        assert!(!pwn_marker.exists(), "command substitution must NOT execute");
        assert!(!env_file_path.exists(), "one-shot env file must be deleted before exec");

        // Spawn #2 had NO sensitive keys -> bare req.argv verbatim
        let (m2, p2) = &log[1];
        assert_eq!(m2, "terminal.run");
        assert_eq!(p2["argv"], json!(["/bin/true"]));
        assert_eq!(p2["no_parent"], json!(true));
        assert!(p2.get("parent").is_none());
    }

    assert!(backend.kill_pane(&loc1));
    server.join().unwrap();
}

#[test]
fn herdr_one_shot_env_no_tmp_fallback_and_three_cleanup_paths() {
    let tmp = tempdir().unwrap();
    let rt_dir = tmp.path().join("rt");
    std::fs::create_dir_all(&rt_dir).unwrap();

    // 1. Missing XDG_RUNTIME_DIR -> refuses spawn (NO /tmp fallback, C1674 #1)
    let mut env_no_rt = BTreeMap::new();
    env_no_rt.insert("HC_SOCKET".to_string(), tmp.path().join("unused.sock").display().to_string());
    env_no_rt.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    let b_no_rt = HerdrBackend::new(None, &env_no_rt);
    let err = b_no_rt
        .spawn_pane(&SpawnPaneRequest {
            project_root: tmp.path().to_path_buf(),
            job_id: "sub-20261226-093000-aa01".to_string(),
            parent_name: "supA".to_string(),
            parent_term: None,
            cwd: tmp.path().to_path_buf(),
            argv: vec!["/bin/true".to_string()],
            env: BTreeMap::from([("DEEPSEEK_API_KEY".to_string(), "sk-secret".to_string())]),
            labels: BTreeMap::new(),
        })
        .unwrap_err();
    assert!(err.message.contains("XDG_RUNTIME_DIR"), "{}", err.message);

    // 2a. Cleanup on spawn failure (UDS socket missing -> fails -> 0 env files left)
    let mut env_fail = BTreeMap::new();
    env_fail.insert("HC_SOCKET".to_string(), tmp.path().join("missing.sock").display().to_string());
    env_fail.insert("XDG_RUNTIME_DIR".to_string(), rt_dir.display().to_string());
    env_fail.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    let b_fail = HerdrBackend::new(None, &env_fail);
    assert!(
        b_fail
            .spawn_pane(&SpawnPaneRequest {
                project_root: tmp.path().to_path_buf(),
                job_id: "sub-20261226-093001-aa02".to_string(),
                parent_name: "supA".to_string(),
                parent_term: None,
                cwd: tmp.path().to_path_buf(),
                argv: vec!["/bin/true".to_string()],
                env: BTreeMap::from([("DEEPSEEK_API_KEY".to_string(), "sk-fail".to_string())]),
                labels: BTreeMap::new(),
            })
            .is_err()
    );
    assert_eq!(count_env_files(&rt_dir), 0, "spawn failure must delete env file");

    // 2b. Cleanup on cancel (`cleanup_one_shot_env_files_for_job` / `kill_pane`)
    let fake_hc = tmp.path().join("noop-hc");
    std::fs::write(&fake_hc, "#!/bin/sh\nprintf '{\"terminal\":{\"address\":\"cli-1\",\"name\":\"x\",\"state\":\"live\"}}\\n'\n").unwrap();
    std::fs::set_permissions(&fake_hc, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut env_cancel = BTreeMap::new();
    env_cancel.insert("XDG_RUNTIME_DIR".to_string(), rt_dir.display().to_string());
    env_cancel.insert("HC_BIN".to_string(), fake_hc.display().to_string());
    env_cancel.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    let b_cancel = HerdrBackend::new(Some(&fake_hc), &env_cancel);
    let loc = b_cancel
        .spawn_pane(&SpawnPaneRequest {
            project_root: tmp.path().to_path_buf(),
            job_id: "sub-20261226-093002-aa03".to_string(),
            parent_name: "supA".to_string(),
            parent_term: None,
            cwd: tmp.path().to_path_buf(),
            argv: vec!["/bin/true".to_string()],
            env: BTreeMap::from([("DEEPSEEK_API_KEY".to_string(), "sk-cancel".to_string())]),
            labels: BTreeMap::new(),
        })
        .unwrap();
    assert_eq!(count_env_files(&rt_dir), 1);
    assert!(b_cancel.kill_pane(&loc));
    assert_eq!(count_env_files(&rt_dir), 0, "cancel/kill_pane must delete unread env file");

    // 2c. Cleanup on unread > TTL (configured to 150ms for fast deterministic test; default 60s)
    env_cancel.insert("CODINGHUB_SUBCLI_ENV_TTL_MS".to_string(), "150".to_string());
    let b_ttl = HerdrBackend::new(Some(&fake_hc), &env_cancel);
    let _loc_ttl = b_ttl
        .spawn_pane(&SpawnPaneRequest {
            project_root: tmp.path().to_path_buf(),
            job_id: "sub-20261226-093003-aa04".to_string(),
            parent_name: "supA".to_string(),
            parent_term: None,
            cwd: tmp.path().to_path_buf(),
            argv: vec!["/bin/true".to_string()],
            env: BTreeMap::from([("DEEPSEEK_API_KEY".to_string(), "sk-ttl".to_string())]),
            labels: BTreeMap::new(),
        })
        .unwrap();
    assert_eq!(count_env_files(&rt_dir), 1);
    std::thread::sleep(std::time::Duration::from_millis(350));
    assert_eq!(count_env_files(&rt_dir), 0, "unread env file must be deleted after TTL");
    let _ = cleanup_one_shot_env_files_for_job(&env_cancel, "sub-20261226-093003-aa04");
}

#[test]
fn herdr_cli_fallback_strict_hc_rejects_unsupported_flags_and_hides_secrets() {
    let tmp = tempdir().unwrap();
    let rt_dir = tmp.path().join("rt");
    std::fs::create_dir_all(&rt_dir).unwrap();
    let fake_hc = tmp.path().join("strict-hc");
    let log_file = tmp.path().join("strict-hc.log");

    let script = format!(
        r#"#!/bin/sh
cmd="$1"; shift
if [ "$cmd" != "run" ]; then exit 2; fi
printf '%s\n' "$*" > "{}"
seen_bg=0; name=""
while [ $# -gt 0 ]; do
  case "$1" in
    --bg) seen_bg=1; shift ;;
    --keep) shift ;;
    --name) name="$2"; shift 2 ;;
    --cwd|--label) shift 2 ;;
    --) shift; break ;;
    --*) echo "cannot start \"$1\": No such file or directory" >&2; exit 127 ;;
    *) break ;;
  esac
done
[ "$seen_bg" = "1" ] || exit 127
printf '{{"terminal":{{"address":"cli-%s","name":"%s","state":"live"}}}}\n' "$name" "$name"
"#,
        log_file.display()
    );
    std::fs::write(&fake_hc, script).unwrap();
    std::fs::set_permissions(&fake_hc, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut env = BTreeMap::new();
    env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    env.insert("HOME".to_string(), tmp.path().display().to_string());
    env.insert("XDG_RUNTIME_DIR".to_string(), rt_dir.display().to_string());
    env.insert("HC_BIN".to_string(), fake_hc.display().to_string());
    let backend = HerdrBackend::new(Some(&fake_hc), &env);

    let loc = backend
        .spawn_pane(&SpawnPaneRequest {
            project_root: tmp.path().to_path_buf(),
            job_id: "subb-20261226-090002-bb01".to_string(),
            parent_name: "supA".to_string(),
            parent_term: Some("term-supA".to_string()),
            cwd: tmp.path().to_path_buf(),
            argv: vec!["/bin/true".to_string()],
            env: BTreeMap::from([("DEEPSEEK_API_KEY".to_string(), "sk-cli-secret-999".to_string())]),
            labels: BTreeMap::new(),
        })
        .unwrap();
    assert_eq!(loc.herdr_address.as_deref(), Some("cli-subb-20261226-090002-bb01"));
    let logged = std::fs::read_to_string(&log_file).unwrap();
    assert!(logged.contains("--bg"), "{logged}");
    assert!(logged.contains("codinghub-subcli-env/"), "{logged}");
    assert!(!logged.contains("sk-cli-secret-999"), "secret leaked into hc CLI args: {logged}");
    for forbidden in ["--env", "--outlive-parent", "--no-notify", "--no-parent", "--parent"] {
        assert!(!logged.contains(forbidden), "forbidden flag {forbidden} leaked: {logged}");
    }
    let _ = cleanup_one_shot_env_files_for_job(&env, "subb-20261226-090002-bb01");
}

#[test]
fn non_solo_leader_rejected_with_exit_4_while_solo_leader_allowed() {
    let multi = parse_roster_content(MULTI_SEAT_ROSTER);
    let leader_caller = make_caller("leader", "leader");
    let err = select_subcli_row_for_spawn(
        &multi,
        Some(&leader_caller),
        &SelectRowOpts { subcli: Some("sub_l".to_string()), parent: None },
    )
    .unwrap_err();
    assert_eq!(err.code, "ROLE_FORBIDDEN");
    assert_eq!(err.exit_code, 4);

    let sup_caller = make_caller("supA", "supervisor");
    assert_eq!(
        select_subcli_row_for_spawn(&multi, Some(&sup_caller), &SelectRowOpts::default()).unwrap().row.name,
        "sub_a"
    );
    let solo = parse_roster_content(SOLO_LEADER_ROSTER);
    assert_eq!(
        select_subcli_row_for_spawn(&solo, Some(&leader_caller), &SelectRowOpts::default()).unwrap().row.name,
        "sub_l"
    );
}

#[test]
fn write_job_without_valid_managed_worktree_fails_closed() {
    let root = tempdir().unwrap();
    let wt_root = root.path().join("work/subcli/worktrees");
    std::fs::create_dir_all(&wt_root).unwrap();

    let mut meta = make_job_meta("sub-20261226-091000-aa01", "supA", SubcliRole::Write, "pending");
    meta.worktree = Some(None);
    assert_eq!(init_job_directory(root.path(), &meta, "body").unwrap_err().exit_code, 4);

    meta.worktree = Some(Some(wt_root.join("missing").display().to_string()));
    assert_eq!(init_job_directory(root.path(), &meta, "body").unwrap_err().exit_code, 4);

    let outside = root.path().join("outside-wt");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join(".git"), "gitdir: /tmp/x").unwrap();
    meta.worktree = Some(Some(outside.display().to_string()));
    assert_eq!(init_job_directory(root.path(), &meta, "body").unwrap_err().exit_code, 4);

    let sym = wt_root.join("sym-wt");
    std::os::unix::fs::symlink(&outside, &sym).unwrap();
    meta.worktree = Some(Some(sym.display().to_string()));
    assert_eq!(init_job_directory(root.path(), &meta, "body").unwrap_err().exit_code, 4);

    let no_git = wt_root.join("no-git-wt");
    std::fs::create_dir_all(&no_git).unwrap();
    meta.worktree = Some(Some(no_git.display().to_string()));
    assert_eq!(init_job_directory(root.path(), &meta, "body").unwrap_err().exit_code, 4);

    let valid_wt = wt_root.join("sub-20261226-091000-aa01");
    std::fs::create_dir_all(&valid_wt).unwrap();
    std::fs::write(valid_wt.join(".git"), "gitdir: /tmp/repo/.git/worktrees/x").unwrap();
    meta.worktree = Some(Some(valid_wt.display().to_string()));
    init_job_directory(root.path(), &meta, "body").unwrap();
}

#[test]
fn limits_json_hot_reload_corrupt_out_of_range_and_non_killing_lower() {
    let root = tempdir().unwrap();
    let fake_home = tempdir().unwrap();
    let roster = parse_roster_content(MULTI_SEAT_ROSTER);
    let mut env = BTreeMap::new();
    env.insert("HOME".to_string(), fake_home.path().display().to_string());
    let live_pid = std::process::id() as i64;

    for (idx, parent) in [(1, "supA"), (2, "supB")] {
        let wt = root.path().join(format!("work/subcli/worktrees/w{idx}"));
        std::fs::create_dir_all(&wt).unwrap();
        let mut m = make_job_meta(&format!("suba-20261226-09200{idx}-aa0{idx}"), parent, SubcliRole::Write, "running");
        m.runner_pid = Some(Some(live_pid));
        m.worktree = Some(Some(wt.display().to_string()));
        write_job(root.path(), &m);
    }

    let err = check_concurrency_gates_with_env(root.path(), &roster.subcli_config, &SubcliRole::Write, false, &[], &env, None, None).unwrap_err();
    assert_eq!(err.code, "CONCURRENCY_LIMIT");
    assert_eq!(err.exit_code, 5);

    write_limits_json(fake_home.path(), r#"{"maxWrite":4,"maxRunning":8,"buildSlots":2}"#);
    check_concurrency_gates_with_env(root.path(), &roster.subcli_config, &SubcliRole::Write, false, &[], &env, None, None).unwrap();

    let wt3 = root.path().join("work/subcli/worktrees/w3");
    std::fs::create_dir_all(&wt3).unwrap();
    let mut m3 = make_job_meta("subb-20261226-092003-aa03", "leader", SubcliRole::Write, "running");
    m3.runner_pid = Some(Some(live_pid));
    m3.worktree = Some(Some(wt3.display().to_string()));
    write_job(root.path(), &m3);

    write_limits_json(fake_home.path(), r#"{"maxWrite":1,"maxRunning":2,"buildSlots":1}"#);
    assert_eq!(check_concurrency_gates_with_env(root.path(), &roster.subcli_config, &SubcliRole::Write, false, &[], &env, None, None).unwrap_err().code, "CONCURRENCY_LIMIT");
    assert_eq!(check_concurrency_gates_with_env(root.path(), &roster.subcli_config, &SubcliRole::Read, false, &[], &env, None, None).unwrap_err().code, "CONCURRENCY_LIMIT");
    assert_eq!(list_open_write_jobs(root.path()).len(), 3);
    assert_eq!(list_active_running_jobs_with_env(root.path(), &env, None, None).len(), 3);

    for bad in ["{corrupt json", r#"{"maxWrite":0,"maxRunning":0}"#, r#"{"maxWrite":7,"maxRunning":13}"#, r#"{"maxWrite":-1,"maxRunning":999}"#, r#"{"maxWrite":true,"maxRunning":"10"}"#, r#"{"maxWrite":2.5,"maxRunning":null}"#] {
        write_limits_json(fake_home.path(), bad);
        let eff = resolve_effective_limits(&roster.subcli_config, &env);
        assert_eq!(eff.max_write, 2, "bad payload: {bad}");
        assert_eq!(eff.max_running, 6, "bad payload: {bad}");
    }

    for idx in 4..=6 {
        let mut mr = make_job_meta(&format!("suba-20261226-09200{idx}-rr0{idx}"), "supA", SubcliRole::Read, "running");
        mr.runner_pid = Some(Some(live_pid));
        write_job(root.path(), &mr);
    }
    assert_eq!(check_concurrency_gates_with_env(root.path(), &roster.subcli_config, &SubcliRole::Read, false, &[], &env, None, None).unwrap_err().exit_code, 5);
}

#[test]
fn concurrent_spawn_race_for_last_write_slot_allows_only_one_and_resume_obeys_limits_and_rolls_back() {
    let tmp = tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let fake_home = tmp.path().join("home");
    let rt_dir = tmp.path().join("rt");
    std::fs::create_dir_all(proj.join("ledger")).unwrap();
    std::fs::create_dir_all(proj.join("work/stages/196-demo")).unwrap();
    std::fs::create_dir_all(&fake_home).unwrap();
    std::fs::create_dir_all(&rt_dir).unwrap();
    init_git_repo(&proj.join("repo"));
    std::fs::write(proj.join("ledger/roster.md"), MULTI_SEAT_ROSTER).unwrap();
    let policy_file = tmp.path().join("policy.toml");
    std::fs::write(&policy_file, POLICY_TOML).unwrap();
    write_limits_json(&fake_home, r#"{"maxWrite":2,"maxRunning":6,"buildSlots":1}"#);

    // Register kickoff for both supA and supB
    let roster = parse_roster(&proj).unwrap();
    let leader = make_caller("leader", "leader");
    register_kickoff(&proj, &roster, Some(&leader), "196", "supA", None).unwrap();
    register_kickoff(&proj, &roster, Some(&leader), "196", "supB", None).unwrap();

    // Seed 1 open write job -> only 1 write slot remaining (maxWrite=2)
    let wt1 = proj.join("work/subcli/worktrees/existing-w1");
    std::fs::create_dir_all(&wt1).unwrap();
    std::fs::write(wt1.join(".git"), "gitdir: /tmp/x").unwrap();
    let mut existing = make_job_meta("sub_a-20261226-094000-aa01", "supA", SubcliRole::Write, "done");
    existing.worktree = Some(Some(wt1.display().to_string()));
    existing.review_resumes = Some(Some(1));
    write_job(&proj, &existing);

    let fake_hc = tmp.path().join("ok-hc");
    std::fs::write(&fake_hc, "#!/bin/sh\n[ \"$1\" = \"run\" ] && printf '{\"terminal\":{\"address\":\"t-ok\",\"name\":\"n\",\"state\":\"live\"}}\\n' && exit 0\nprintf '{\"terminals\":[]}\\n'\n").unwrap();
    std::fs::set_permissions(&fake_hc, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut env = BTreeMap::new();
    env.insert("HOME".to_string(), fake_home.display().to_string());
    env.insert("XDG_RUNTIME_DIR".to_string(), rt_dir.display().to_string());
    env.insert("HC_BIN".to_string(), fake_hc.display().to_string());
    env.insert("PATH".to_string(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()));

    let svc = Arc::new(SubcliService::new(SubcliServiceConfig {
        project_root: Some(proj.clone()),
        env: env.clone(),
        install_root: None,
        tmux_socket: None,
        hc_bin: Some(fake_hc.clone()),
        pane_bin: Some(PathBuf::from("/bin/true")),
        policy_path: Some(policy_file.clone()),
        backend: Some("herdr".to_string()),
        mail_notifier: None,
    }));

    // C1673 #3: Two concurrent threads race for the last remaining write slot -> exactly ONE wins!
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for (seat, file) in [("supA", "a.txt"), ("supB", "b.txt")] {
        let svc_c = Arc::clone(&svc);
        let bar = Arc::clone(&barrier);
        let proj_c = proj.clone();
        handles.push(std::thread::spawn(move || {
            let caller = make_caller(seat, "supervisor");
            let task = format!("---\ntitle: race {seat}\nrole: write\nfiles:\n  - {file}\n---\nbody\n");
            let params = SubcliTaskParams {
                project_root: Some(proj_c.to_string_lossy().into_owned()),
                task: Some(Some(task)),
                ..SubcliTaskParams::default()
            };
            bar.wait();
            svc_c.spawn(Some(&caller), &params)
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let limit_count = results.iter().filter(|r| matches!(r, Err(e) if e.code == "CONCURRENCY_LIMIT")).count();
    assert_eq!(ok_count, 1, "expected exactly 1 winner in last-slot race: {results:?}");
    assert_eq!(limit_count, 1, "expected exactly 1 CONCURRENCY_LIMIT loser: {results:?}");

    // C1673 #3: `resume` respects lowered `limits.json` `maxRunning=1`
    write_limits_json(&fake_home, r#"{"maxWrite":2,"maxRunning":1,"buildSlots":1}"#);
    let mut active_r = make_job_meta("sub_a-20261226-094001-rr01", "supA", SubcliRole::Read, "running");
    active_r.runner_pid = Some(Some(std::process::id() as i64));
    write_job(&proj, &active_r);
    let sup_a = make_caller("supA", "supervisor");
    let res_err = svc
        .resume(
            Some(&sup_a),
            &SubcliResumeParams {
                project_root: Some(proj.to_string_lossy().into_owned()),
                job: existing.job.clone(),
                message: Some("try resume".to_string()),
                ..SubcliResumeParams::default()
            },
        )
        .unwrap_err();
    assert_eq!(res_err.code, "CONCURRENCY_LIMIT");

    // C1673 #4: `resume` launch failure restores exact `status="done"` and `review_resumes=1`
    write_limits_json(&fake_home, r#"{"maxWrite":2,"maxRunning":6,"buildSlots":1}"#);
    let fail_hc = tmp.path().join("fail-hc");
    std::fs::write(&fail_hc, "#!/bin/sh\n[ \"$1\" = \"run\" ] && echo 'boom' >&2 && exit 1\nprintf '{\"terminals\":[]}\\n'\n").unwrap();
    std::fs::set_permissions(&fail_hc, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut env_fail = env.clone();
    env_fail.insert("HC_BIN".to_string(), fail_hc.display().to_string());
    let svc_fail = SubcliService::new(SubcliServiceConfig {
        project_root: Some(proj.clone()),
        env: env_fail,
        install_root: None,
        tmux_socket: None,
        hc_bin: Some(fail_hc),
        pane_bin: Some(PathBuf::from("/bin/true")),
        policy_path: Some(policy_file),
        backend: Some("herdr".to_string()),
        mail_notifier: None,
    });
    assert!(
        svc_fail
            .resume(
                Some(&sup_a),
                &SubcliResumeParams {
                    project_root: Some(proj.to_string_lossy().into_owned()),
                    job: existing.job.clone(),
                    message: Some("retry after fail".to_string()),
                    ..SubcliResumeParams::default()
                },
            )
            .is_err()
    );
    let after = read_job_meta(&job_dir_for(&proj, &existing.job)).unwrap().unwrap();
    assert_eq!(after.status, "done", "resume launch failure must restore status");
    assert_eq!(opt_value(&after.review_resumes).copied(), Some(1), "resume launch failure must restore review_resumes");
}

#[test]
fn spawn_launch_failure_with_leftover_worktree_records_error_and_does_not_leak_write_slot() {
    let tmp = tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let fake_home = tmp.path().join("home");
    let rt_dir = tmp.path().join("rt");
    std::fs::create_dir_all(proj.join("ledger")).unwrap();
    std::fs::create_dir_all(proj.join("work/stages/196-demo")).unwrap();
    std::fs::create_dir_all(&fake_home).unwrap();
    std::fs::create_dir_all(&rt_dir).unwrap();
    init_git_repo(&proj.join("repo"));
    // Configure a failing teardown hook + failing hc so spawn fails AND cleanup fails/reports honestly.
    let roster_with_bad_teardown = MULTI_SEAT_ROSTER.replace(
        "backend: herdr",
        "backend: herdr\nworktree_teardown: exit 1",
    );
    std::fs::write(proj.join("ledger/roster.md"), roster_with_bad_teardown).unwrap();
    let policy_file = tmp.path().join("policy.toml");
    std::fs::write(&policy_file, POLICY_TOML).unwrap();
    write_limits_json(&fake_home, r#"{"maxWrite":1,"maxRunning":6,"buildSlots":1}"#);

    let roster = parse_roster(&proj).unwrap();
    let leader = make_caller("leader", "leader");
    register_kickoff(&proj, &roster, Some(&leader), "196", "supA", None).unwrap();

    // Also test direct `launch_failed` job with an existing leftover worktree dir: must NOT occupy write slot!
    let leftover = proj.join("work/subcli/worktrees/leftover-wt");
    std::fs::create_dir_all(&leftover).unwrap();
    let mut lf = make_job_meta("sub_a-20261226-095000-lf01", "supA", SubcliRole::Write, "failed");
    lf.reason = Some(Some("launch_failed".to_string()));
    lf.worktree = Some(Some(leftover.display().to_string()));
    write_job(&proj, &lf);
    assert_eq!(list_open_write_jobs(&proj).len(), 0, "launch_failed leftover must not permanently consume maxWrite");

    let fail_hc = tmp.path().join("fail-hc");
    std::fs::write(&fail_hc, "#!/bin/sh\necho 'herdr down' >&2; exit 1\n").unwrap();
    std::fs::set_permissions(&fail_hc, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut env = BTreeMap::new();
    env.insert("HOME".to_string(), fake_home.display().to_string());
    env.insert("XDG_RUNTIME_DIR".to_string(), rt_dir.display().to_string());
    env.insert("HC_BIN".to_string(), fail_hc.display().to_string());
    env.insert("PATH".to_string(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()));

    let svc = SubcliService::new(SubcliServiceConfig {
        project_root: Some(proj.clone()),
        env: env.clone(),
        install_root: None,
        tmux_socket: None,
        hc_bin: Some(fail_hc),
        pane_bin: Some(PathBuf::from("/bin/true")),
        policy_path: Some(policy_file),
        backend: Some("herdr".to_string()),
        mail_notifier: None,
    });
    let sup_a = make_caller("supA", "supervisor");
    let err = svc
        .spawn(
            Some(&sup_a),
            &SubcliTaskParams {
                project_root: Some(proj.to_string_lossy().into_owned()),
                task: Some(Some("---\ntitle: fail cleanup\nrole: write\nfiles:\n  - x.txt\n---\nbody\n".to_string())),
                ..SubcliTaskParams::default()
            },
        )
        .unwrap_err();
    assert!(err.message.contains("herdr down"), "{}", err.message);
    assert_eq!(list_open_write_jobs(&proj).len(), 0, "failed spawn must not block subsequent writes");
    assert_eq!(count_env_files(&rt_dir), 0, "failed spawn must not leave env files");
}
