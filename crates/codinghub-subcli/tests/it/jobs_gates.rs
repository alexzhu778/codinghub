//! Jobs store, roster, entry gates, kickoff, concurrency and status.

use codinghub_rpc_types::subcli::{SubcliJobMeta, SubcliRole, SubcliWorktreeCreateParams};
use codinghub_subcli::jobs::*;
use codinghub_subcli::rpc::{SubcliService, SubcliServiceConfig};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const ROSTER_TEXT: &str = "\
mode: M
full_access: true
verifier_mode: leader

## 成员
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 | 备注 |
|---|---|---|---|---|---|---|
| leaderA | leader | claude | term-leader | nat-leader | 在线 |  |
| supA | supervisor | claude | term-supA | nat-supA | 在线 |  |
| supB | supervisor | claude | term-supB | nat-supB | 在线 |  |
| verA | verifier | codex | term-verA | nat-verA | 在线 |  |
| human | human | — | — | — | — | 宿主机 |

## subcli
max_running: 2
max_write: 1
timeout_minutes: 45
stall_minutes: 7
max_attempts: 2
gc_days: 5
worktree_seed: link node_modules · copy .cache-seed
worktree_setup: echo setup-ok
worktree_teardown: echo teardown-ok

| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|
| subclia | supA | term-supA | pi | demo-model | high | 在线 |  |
| subclib | supA | term-supA | opencode | demo-model | — | 在线 |  |
| subclic | supB | term-supB | pi | demo-model | low | ⏸ | 暂停行不应拦截其它行选择 |

## 席位环境
| 名字 | 引擎 | 原生会话id | 账号目录 | 实例目录 |
|---|---|---|---|---|
| supA | claude | nat-supA | ~/.claude-a | /tmp/inst-a |
";

fn make_meta(job: &str, parent: &str, role: SubcliRole, status: &str) -> SubcliJobMeta {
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
    meta
}

fn write_meta(root: &Path, meta: &SubcliJobMeta) {
    let dir = job_dir_for(root, &meta.job);
    std::fs::create_dir_all(&dir).unwrap();
    write_job_meta(&dir, meta).unwrap();
}

/// Official-callers only (C1417): tests construct the core
/// `VerifiedCaller` struct literally, never via env guessing.
fn verified_caller(
    seat: Option<&str>,
    position: Option<&str>,
    hc_term: Option<&str>,
    cwd: &Path,
) -> VerifiedCaller {
    VerifiedCaller {
        seat: seat.map(str::to_string),
        position: position.map(str::to_string),
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: hc_term.map(str::to_string),
        cwd: cwd.to_path_buf(),
        project_root: None,
        is_external: false,
        source: "test".to_string(),
        pid: None,
        lang: None,
    }
}

/// (roster member -> VerifiedCaller), never via env guessing.
fn member_caller(roster: &Roster, name: &str) -> VerifiedCaller {
    let member = roster.member(name).expect("member");
    let hc_term = (!member.hc_term.is_empty() && member.hc_term != "—")
        .then_some(member.hc_term.as_str());
    verified_caller(
        Some(&member.name),
        Some(&member.position),
        hc_term,
        Path::new(""),
    )
}

fn host_caller(_roster: &Roster) -> VerifiedCaller {
    let mut caller = verified_caller(None, None, None, Path::new(""));
    caller.is_host_human = true;
    caller
}

fn unmapped_caller() -> VerifiedCaller {
    // hc terminal present but mapped to no seat/position.
    verified_caller(None, None, Some("term-ghost"), Path::new(""))
}

fn empty_caller() -> VerifiedCaller {
    verified_caller(None, None, None, Path::new(""))
}

#[test]
fn roster_parsing_full() {
    let roster = parse_roster_content(ROSTER_TEXT);
    assert_eq!(roster.mode, "M");
    assert!(roster.full_access);
    assert_eq!(roster.verifier_mode, "leader");
    assert_eq!(roster.members.len(), 5);
    let sup_a = roster.member("supA").unwrap();
    assert_eq!(sup_a.position, "supervisor");
    assert_eq!(sup_a.engine, "claude");
    assert_eq!(sup_a.hc_term, "term-supA");
    let cfg = &roster.subcli_config;
    assert_eq!(cfg.max_running, 2);
    assert_eq!(cfg.max_write, 1);
    assert_eq!(cfg.timeout_minutes, 45);
    assert_eq!(cfg.stall_minutes, 7);
    assert_eq!(cfg.max_attempts, 2);
    assert_eq!(cfg.gc_days, 5);
    assert_eq!(cfg.worktree_seed.len(), 2);
    assert_eq!(cfg.worktree_seed[0].mode, "link");
    assert_eq!(cfg.worktree_seed[1].path, ".cache-seed");
    assert_eq!(cfg.worktree_setup.as_deref(), Some("echo setup-ok"));
    assert_eq!(cfg.worktree_teardown.as_deref(), Some("echo teardown-ok"));
    assert_eq!(roster.subclis.len(), 3);
    assert_eq!(roster.subclis[0].cli, "pi");
    assert_eq!(roster.subclis[1].effort, "");
    assert_eq!(roster.seat_envs.len(), 1);
    assert_eq!(roster.seat_envs[0].name, "supA");
    // Standalone verifier derivation.
    let standalone = parse_roster_content(
        "## 成员\n| 名字 | 职位 | 引擎 | 状态 |\n|---|---|---|---|\n| v1 | verifier | codex | 在线 |\n",
    );
    assert_eq!(standalone.verifier_mode, "standalone");
    // Legacy defaults when the subcli block is absent.
    let bare = parse_roster_content("mode: S\n");
    assert_eq!(bare.subcli_config.max_running, 4);
    assert_eq!(bare.subcli_config.max_write, 3);
    assert_eq!(bare.subcli_config.gc_days, 3);
}

#[test]
fn roster_file_roundtrip_via_temp_project() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("ledger")).unwrap();
    std::fs::write(root.path().join("ledger/roster.md"), ROSTER_TEXT).unwrap();
    let roster = parse_roster(root.path()).unwrap();
    assert_eq!(roster.subclis.len(), 3);
    let err = parse_roster(&root.path().join("missing")).unwrap_err();
    assert_eq!(err.exit_code, 3);
}

#[test]
fn job_id_and_meta_io() {
    assert!(is_valid_job_id("subclia-20261224-120000-ab12"));
    assert!(is_valid_job_id("sub-cli_a-20261224-120000-ab12"));
    assert!(!is_valid_job_id("subcliA-20261224-120000-ab12"));
    assert!(!is_valid_job_id("SubcliA-20261224-120000-ab12"));
    assert!(!is_valid_job_id("subclia-2026122-120000-ab12"));
    assert!(!is_valid_job_id("../escape-20261224-120000-ab12"));
    let root = tempfile::tempdir().unwrap();
    let id = generate_job_id(root.path(), "subclia").unwrap();
    assert!(is_valid_job_id(&id), "{id}");

    let mut meta = make_meta(&id, "supA", SubcliRole::Write, "pending");
    let managed_wt = root.path().join("work/subcli/worktrees").join(&id);
    std::fs::create_dir_all(&managed_wt).unwrap();
    std::fs::write(managed_wt.join(".git"), "gitdir: /tmp/fake-repo/.git/worktrees/x").unwrap();
    meta.worktree = Some(Some(managed_wt.to_string_lossy().into_owned()));
    meta.extra.insert(
        "futureField".to_string(),
        serde_json::json!({"x": [1, true]}),
    );
    let dir = job_dir_for(root.path(), &id);
    init_job_directory(root.path(), &meta, "---\ntitle: t\n---\nbody").unwrap();
    let back = read_job_meta(&dir).unwrap().unwrap();
    assert_eq!(back.extra.get("futureField"), meta.extra.get("futureField"));
    assert_eq!(back.job, id);
    meta.status = "done".to_string();
    let updated = update_job_meta_locked(&dir, |cur| {
        cur.status = "done".to_string();
    })
    .unwrap();
    assert_eq!(updated.status, "done");
    assert!(dir.join("task.md").exists());
    // list + wait lock
    let listed = list_all_job_metas(root.path());
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].job_dir, dir);
    write_wait_lock(&dir, 4242).unwrap();
    assert_eq!(read_wait_lock(&dir), Some(4242));
    remove_wait_lock(&dir).unwrap();
    assert_eq!(read_wait_lock(&dir), None);
    assert!(pid_alive(std::process::id() as i64));
    assert!(!pid_alive(-5));
}

#[test]
fn entry_gates_nested_and_verifier() {
    let roster = parse_roster_content(ROSTER_TEXT);
    let sup = member_caller(&roster, "supA");
    assert_eq!(sup.seat.as_deref(), Some("supA"));
    assert_eq!(sup.position.as_deref(), Some("supervisor"));
    let verifier = member_caller(&roster, "verA");
    assert!(verifier.is_verifier());
    let host = host_caller(&roster);
    assert!(host.is_verified_host_human());

    // C1410 #1: nested context comes from the verified caller,
    // not from a CODINGHUB_SUBCLI_JOB env self-probe.
    let mut nested = host.clone();
    nested.is_subcli = true;
    nested.subcli_job = Some("subclia-20261224-120000-ab12".to_string());
    let err = assert_entry_allowed("spawn", &nested).unwrap_err();
    assert_eq!(err.code, "SUBCLI_FORBIDDEN");
    assert_eq!(err.exit_code, 2);
    // _pane is exempt from the nested check.
    assert_entry_allowed("_pane", &nested).unwrap();
    // Verifier seat: FORBIDDEN_VERIFIER_SUBCLI exit 4 (all commands).
    for cmd in ["spawn", "status", "merge", "worktree"] {
        let err = assert_entry_allowed(cmd, &verifier).unwrap_err();
        assert_eq!(err.code, "FORBIDDEN_VERIFIER_SUBCLI", "{cmd}");
        assert_eq!(err.exit_code, 4, "{cmd}");
    }
    // Unmapped terminal: ROLE_UNMAPPED exit 3.
    let unmapped = unmapped_caller();
    let err = assert_caller_resolved(&unmapped).unwrap_err();
    assert_eq!(err.code, "ROLE_UNMAPPED");
    assert_eq!(err.exit_code, 3);
    // C1410 #1: no verified identity at all is CALLER_UNVERIFIED,
    // never a silent human fallback.
    let err = require_verified_caller(None).unwrap_err();
    assert_eq!(err.code, "CALLER_UNVERIFIED");
    assert_eq!(err.exit_code, 4);
    let err = assert_caller_resolved(&empty_caller()).unwrap_err();
    assert_eq!(err.code, "CALLER_UNVERIFIED");
}

#[test]
fn spawn_row_selection() {
    let roster = parse_roster_content(ROSTER_TEXT);
    let sup_a = member_caller(&roster, "supA");
    // supA has two rows: ambiguous without --subcli.
    let err = select_subcli_row_for_spawn(&roster, Some(&sup_a), &SelectRowOpts::default()).unwrap_err();
    assert_eq!(err.exit_code, 2);
    assert!(err.message.contains("请指定 --subcli"), "{}", err.message);
    let picked = select_subcli_row_for_spawn(
        &roster, Some(&sup_a),
        &SelectRowOpts {
            subcli: Some("subclia".to_string()),
            parent: None,
        },
    )
    .unwrap();
    assert_eq!(picked.row.name, "subclia");
    assert_eq!(picked.parent_member.as_ref().unwrap().name, "supA");
    // Paused third row must not block, but selecting it reports paused (exit 3).
    let sup_b = member_caller(&roster, "supB");
    let err = select_subcli_row_for_spawn(&roster, Some(&sup_b), &SelectRowOpts::default()).unwrap_err();
    assert_eq!(err.exit_code, 3);
    assert!(err.message.contains("已暂停"), "{}", err.message);
    // Host human with --parent.
    let host = host_caller(&roster);
    let picked = select_subcli_row_for_spawn(
        &roster, Some(&host),
        &SelectRowOpts {
            subcli: Some("subclib".to_string()),
            parent: Some("supA".to_string()),
        },
    )
    .unwrap();
    assert_eq!(picked.row.name, "subclib");
    // Non-host --parent is forbidden.
    let err = select_subcli_row_for_spawn(
        &roster, Some(&sup_a),
        &SelectRowOpts {
            subcli: None,
            parent: Some("supA".to_string()),
        },
    )
    .unwrap_err();
    assert_eq!(err.exit_code, 2);
    // Other seat's subcli is forbidden.
    let err = select_subcli_row_for_spawn(
        &roster, Some(&sup_a),
        &SelectRowOpts {
            subcli: Some("subclic".to_string()),
            parent: None,
        },
    )
    .unwrap_err();
    assert_eq!(err.exit_code, 2);
    assert!(err.message.contains("越权"), "{}", err.message);
}

#[test]
fn kickoff_gate_lifecycle() {
    let root = tempfile::tempdir().unwrap();
    let stages = root.path().join("work/stages/185-demo");
    std::fs::create_dir_all(&stages).unwrap();
    std::fs::create_dir_all(root.path().join("work/stages/184-old")).unwrap();
    let roster = parse_roster_content(ROSTER_TEXT);
    let sup = member_caller(&roster, "supA");
    // Read role never gated.
    assert!(check_kickoff_gate(root.path(), &roster, &sup, &SubcliRole::Read).ok);
    // Write without registration: required + exit 6.
    let err = require_kickoff_gate(root.path(), &roster, Some(&sup), &SubcliRole::Write).unwrap_err();
    assert_eq!(err.code, "KICKOFF_REQUIRED");
    assert_eq!(err.exit_code, 6);
    assert!(err.message.contains("185-demo"), "{}", err.message);
    // Supervisor cannot register; leader can.
    let err = register_kickoff(root.path(), &roster, Some(&sup), "185", "supA", None).unwrap_err();
    assert_eq!(err.exit_code, 2);
    let leader = member_caller(&roster, "leaderA");
    let line =
        register_kickoff(root.path(), &roster, Some(&leader), "185", "supA", Some("C123")).unwrap();
    assert!(line.contains("185-demo"), "{line}");
    assert!(require_kickoff_gate(root.path(), &roster, Some(&sup), &SubcliRole::Write).is_ok());
    // Wrong-stage registration rejected (184 is not active).
    let err = register_kickoff(root.path(), &roster, Some(&leader), "184", "supB", None).unwrap_err();
    assert!(err.message.contains("不是当前活跃阶段"), "{}", err.message);
    // Record contents.
    let record = read_kickoff_record(root.path()).unwrap();
    assert_eq!(opt_str(&record.stage), Some("185-demo"));
    assert!(record.members.contains_key("supA"));
}

#[test]
fn concurrency_gates() {
    let root = tempfile::tempdir().unwrap();
    let roster = parse_roster_content(ROSTER_TEXT);
    let cfg = roster.subcli_config.clone(); // max_running 2, max_write 1
    let pid = std::process::id() as i64;
    // Two running jobs with live runner pid -> max_running hit.
    for (job, parent) in [
        ("subclia-20261224-120001-aa01", "supA"),
        ("subclia-20261224-120002-aa02", "supA"),
    ] {
        let mut meta = make_meta(job, parent, SubcliRole::Read, "running");
        meta.runner_pid = Some(Some(pid));
        meta.worktree = Some(None);
        write_meta(root.path(), &meta);
    }
    let err =
        check_concurrency_gates(root.path(), &cfg, &SubcliRole::Read, false, &[]).unwrap_err();
    assert_eq!(err.code, "CONCURRENCY_LIMIT");
    assert_eq!(err.exit_code, 5);
    assert!(err.message.contains("并发上限"), "{}", err.message);

    // Fresh root: one open write job blocks max_write=1, file overlap and Rust.
    let root2 = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root2.path().join("wt1")).unwrap();
    let mut open = make_meta(
        "subclia-20261224-120003-aa03",
        "supA",
        SubcliRole::Write,
        "done",
    );
    open.worktree = Some(Some(
        root2.path().join("wt1").to_string_lossy().into_owned(),
    ));
    open.files = vec!["crates/demo/**".to_string()];
    open.rust = true;
    write_meta(root2.path(), &open);
    // max_write hit first.
    let err =
        check_concurrency_gates(root2.path(), &cfg, &SubcliRole::Write, false, &[]).unwrap_err();
    assert!(err.message.contains("写任务并发上限"), "{}", err.message);
    // With max_write raised, Rust exclusivity and file overlap surface.
    let mut cfg2 = cfg.clone();
    cfg2.max_write = 9;
    let err =
        check_concurrency_gates(root2.path(), &cfg2, &SubcliRole::Write, true, &[]).unwrap_err();
    assert!(err.message.contains("Rust 任务独占"), "{}", err.message);
    // C1410 #11: overlapping file scope no longer rejects.
    check_concurrency_gates(
        root2.path(),
        &cfg2,
        &SubcliRole::Write,
        false,
        &["crates/demo/src/lib.rs".to_string()],
    )
    .unwrap();
    // Non-overlapping non-Rust dispatch passes.
    check_concurrency_gates(
        root2.path(),
        &cfg2,
        &SubcliRole::Write,
        false,
        &["docs/**".to_string()],
    )
    .unwrap();
}

#[test]
fn manage_job_ownership() {
    let roster = parse_roster_content(ROSTER_TEXT);
    let meta = make_meta(
        "subclia-20261224-120010-bb01",
        "supA",
        SubcliRole::Read,
        "done",
    );
    let sup_a = member_caller(&roster, "supA");
    let sup_b = member_caller(&roster, "supB");
    let host = host_caller(&roster);
    assert_can_manage_job(&sup_a, &roster, &meta).unwrap();
    assert_can_manage_job(&host, &roster, &meta).unwrap();
    let err = assert_can_manage_job(&sup_b, &roster, &meta).unwrap_err();
    assert_eq!(err.exit_code, 2);
}

#[test]
fn status_and_inspect_shapes() {
    let root = tempfile::tempdir().unwrap();
    let roster = parse_roster_content(ROSTER_TEXT);
    let host = host_caller(&roster);
    let sup_a = member_caller(&roster, "supA");
    // Two jobs: one supA done read, one supB running (dead pid -> orphaned).
    let mut mine = make_meta(
        "subclia-20261224-120020-cc01",
        "supA",
        SubcliRole::Read,
        "done",
    );
    mine.created_at = "2026-12-24T12:00:00.000Z".to_string();
    let mut theirs = make_meta(
        "subclic-20261224-120021-cc02",
        "supB",
        SubcliRole::Read,
        "running",
    );
    theirs.created_at = "2026-12-24T12:01:00.000Z".to_string();
    theirs.runner_pid = Some(Some(999_999_999));
    theirs.backend = Some(Some("herdr".to_string()));
    write_meta(root.path(), &mine);
    write_meta(root.path(), &theirs);
    // Cargo target bytes.
    let cargo = cargo_target_dir_for(root.path());
    std::fs::create_dir_all(&cargo).unwrap();
    std::fs::write(cargo.join("blob.bin"), vec![0u8; 100]).unwrap();

    // Host sees all; supervisor sees own only unless --all.
    let host_view =
        handle_status(root.path(), &roster, Some(&host), &BTreeMap::new(), None, false).unwrap();
    assert_eq!(host_view.jobs.len(), 2);
    assert_eq!(host_view.cargo_target_bytes, Some(100));
    let sup_view =
        handle_status(root.path(), &roster, Some(&sup_a), &BTreeMap::new(), None, false).unwrap();
    assert_eq!(sup_view.jobs.len(), 1);
    assert_eq!(sup_view.jobs[0].meta.job, mine.job);
    assert_eq!(sup_view.jobs[0].tmux_pane_matched, Some(false));
    let sup_all =
        handle_status(root.path(), &roster, Some(&sup_a), &BTreeMap::new(), None, true).unwrap();
    assert_eq!(sup_all.jobs.len(), 2);
    // Orphaned running job with dead pid.
    let orphan = sup_all
        .jobs
        .iter()
        .find(|j| j.meta.job == theirs.job)
        .unwrap();
    assert_eq!(orphan.orphaned, Some(true));
    assert_eq!(orphan.runner_alive, Some(false));
    assert_eq!(orphan.meta.backend, Some(Some("herdr".to_string())));
    // Single-job shape + not found + invalid id.
    let single = handle_status(
        root.path(),
        &roster, Some(&host),
        &BTreeMap::new(),
        Some(&mine.job),
        false,
    )
    .unwrap();
    assert_eq!(single.job.unwrap().meta.job, mine.job);
    let err = handle_status(
        root.path(),
        &roster, Some(&host),
        &BTreeMap::new(),
        Some("subclia-20261224-120099-ab99"),
        false,
    )
    .unwrap_err();
    assert_eq!(err.exit_code, 4);
    // Verifier caller is blocked at the unified entry.
    let verifier = member_caller(&roster, "verA");
    let err = handle_status(
        root.path(),
        &roster, Some(&verifier),
        &BTreeMap::new(),
        None,
        true,
    )
    .unwrap_err();
    assert_eq!(err.code, "FORBIDDEN_VERIFIER_SUBCLI");

    // Worktree inspection: add a write job with a real worktree dir and an orphan.
    let mut wm = make_meta(
        "subclia-20261224-120022-cc03",
        "supA",
        SubcliRole::Write,
        "merged",
    );
    wm.created_at = "2026-12-24T12:02:00.000Z".to_string();
    let wt = worktree_dir_for(root.path(), &wm.job);
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(wt.join("file.txt"), b"hello").unwrap();
    wm.worktree = Some(Some(wt.to_string_lossy().into_owned()));
    wm.branch = Some(Some(format!("subcli/{}", wm.job)));
    wm.worktree_port = Some(Some(41002));
    wm.diff_stat = String::new();
    wm.ended_at = Some(Some("2026-12-24T12:03:00.000Z".to_string()));
    wm.reason = Some(None);
    wm.changed_files = vec!["file.txt".to_string()];
    wm.base_sha = Some(None);
    wm.base_branch = Some(Some("main".to_string()));
    wm.checkpoint = None;
    wm.merged_sha = None;
    wm.merged_at = None;
    wm.discarded_at = None;
    wm.cancelled_at = None;
    wm.resumed_at = None;
    wm.review_resumes = None;
    wm.rollback_sha = None;
    wm.rolled_back_at = None;
    wm.rolled_back_by = None;
    wm.rollback_diff_stat = None;
    wm.adoptions = None;
    wm.herdr_labels = None;
    wm.herdr_address = None;
    wm.herdr_name = None;
    wm.herdr_parent = None;
    wm.backend = None;
    wm.backend_reason = None;
    wm.parent_position = None;
    wm.network = None;
    wm.effective_network = None;
    wm.rust_reason = None;
    wm.worktree_setup = None;
    wm.worktree_teardown = None;
    wm.session_id = None;
    wm.child_pid = None;
    wm.tmux_socket = None;
    wm.tmux_session = None;
    wm.tmux_window = None;
    wm.tmux_pane_id = None;
    wm.tmux_target = None;
    wm.started_at = None;
    wm.mail_id = None;
    wm.error_message = None;
    wm.resume_message = None;
    wm.extra.clear();
    write_meta(root.path(), &wm);
    let orphan_dir = worktree_dir_for(root.path(), "orphanJobX-20260101-000000-0000");
    std::fs::create_dir_all(&orphan_dir).unwrap();
    std::fs::write(orphan_dir.join("x.bin"), vec![0u8; 7]).unwrap();

    let snapshot = inspect_subcli_worktrees(root.path(), false, 12);
    assert_eq!(snapshot.ok, Some(true));
    assert_eq!(snapshot.summary.as_ref().unwrap().total_jobs, 3);
    assert_eq!(snapshot.summary.as_ref().unwrap().running_count, 1);
    assert_eq!(snapshot.summary.as_ref().unwrap().orphan_worktree_count, 1);
    let item = snapshot.jobs.iter().find(|j| j.job == wm.job).unwrap();
    assert!(item.worktree_exists);
    assert_eq!(item.worktree_bytes, 5);
    assert_eq!(item.worktree_port, Some(Some(41002)));
    assert_eq!(item.branch, format!("subcli/{}", wm.job));
    assert_eq!(item.ended_at, "2026-12-24T12:03:00.000Z");
    assert!(!item.protected);
    assert_eq!(
        snapshot.orphan_worktrees[0].name,
        "orphanJobX-20260101-000000-0000"
    );
    assert_eq!(snapshot.storage.as_ref().unwrap().cargo_target_bytes, 100);
}

fn seat_caller(name: &str) -> VerifiedCaller {
    let mut caller = verified_caller(Some(name), Some("supervisor"), None, Path::new(""));
    caller.hc_term = Some(format!("term-{name}"));
    caller
}

/// C1408 #2: corrupt/missing `meta.json` directories are listed by
/// `status`/`status --json` as `corrupt` (never silently dropped),
/// and `list_corrupt_job_entries` names them with reasons.
#[test]
fn status_lists_corrupt_meta() {
    let root = tempfile::tempdir().unwrap();
    let roster = parse_roster_content(ROSTER_TEXT);
    let host = host_caller(&roster);
    let good = make_meta(
        "subclia-20261224-130000-dd01",
        "supA",
        SubcliRole::Write,
        "done",
    );
    write_meta(root.path(), &good);
    let corrupt_id = "subclib-20261224-130001-dd02";
    let cdir = job_dir_for(root.path(), corrupt_id);
    std::fs::create_dir_all(&cdir).unwrap();
    std::fs::write(cdir.join("meta.json"), "not json at all\n").unwrap();
    let missing_id = "subclia-20261224-130002-dd03";
    std::fs::create_dir_all(job_dir_for(root.path(), missing_id)).unwrap();

    let corrupt = list_corrupt_job_entries(root.path());
    assert_eq!(corrupt.len(), 2, "{corrupt:?}");
    assert!(corrupt.iter().any(|c| c.job == corrupt_id
        && c.detail.contains("解析失败")));
    assert!(corrupt
        .iter()
        .any(|c| c.job == missing_id && c.detail.contains("缺失")));

    let host_view = handle_status(root.path(), &roster, Some(&host), &BTreeMap::new(), None, true).unwrap();
    assert_eq!(host_view.jobs.len(), 3, "{host_view:?}");
    let found = host_view
        .jobs
        .iter()
        .find(|j| j.meta.job == corrupt_id)
        .expect("corrupt job listed");
    assert_eq!(found.meta.status, "corrupt");
    assert_eq!(
        found.display_status,
        Some(Some("corrupt(meta不可读)".to_string()))
    );
    let json = serde_json::to_value(found).unwrap();
    assert_eq!(json["status"], "corrupt");
    assert_eq!(json["displayStatus"], "corrupt(meta不可读)");
    assert!(json["errorMessage"]
        .as_str()
        .unwrap_or("")
        .contains("解析失败"));
    // Single-job status surfaces it too.
    let single =
        handle_status(root.path(), &roster, Some(&host), &BTreeMap::new(), Some(corrupt_id), false)
            .unwrap();
    assert_eq!(single.job.unwrap().meta.status, "corrupt");
    // Own-jobs view (no --all, non-host) cannot attribute corrupt
    // entries; --all shows them.
    let sup_all = handle_status(
        root.path(),
        &roster,
        Some(&seat_caller("supA")),
        &BTreeMap::new(),
        None,
        true,
    )
    .unwrap();
    assert!(sup_all.jobs.iter().any(|j| j.meta.job == corrupt_id));
}

/// C1408 #1/#2 (jobs layer, no git repo): seat A's gc deletes only
/// A's expired job; seat B's job/worktree and a corrupt job's
/// worktree survive; a zero-job seat changes nothing.
#[test]
fn gc_jobs_meta_seat_isolation_without_git() {
    use codinghub_subcli::worktree::gc_jobs_meta;
    let root = tempfile::tempdir().unwrap();
    let roster = parse_roster_content(ROSTER_TEXT);
    let env: BTreeMap<String, String> = BTreeMap::new();
    let setup = |job: &str, parent: &str, status: &str| {
        let mut meta = make_meta(job, parent, SubcliRole::Write, status);
        meta.ended_at = Some(Some("2026-01-01T00:00:00.000Z".to_string()));
        meta.created_at = "2026-01-01T00:00:00.000Z".to_string();
        let wt = worktree_dir_for(root.path(), job);
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join("f.txt"), "x").unwrap();
        meta.worktree = Some(Some(wt.to_string_lossy().into_owned()));
        write_meta(root.path(), &meta);
        wt
    };
    let a_job = "subclia-20261224-130010-dd11";
    let a_wt = setup(a_job, "supA", "merged");
    let b_job = "subclib-20261224-130011-dd12";
    let b_wt = setup(b_job, "supB", "merged");
    let corrupt_job = "subclia-20261224-130012-dd13";
    let corrupt_wt = worktree_dir_for(root.path(), corrupt_job);
    std::fs::create_dir_all(&corrupt_wt).unwrap();
    std::fs::create_dir_all(job_dir_for(root.path(), corrupt_job)).unwrap();
    std::fs::write(
        job_dir_for(root.path(), corrupt_job).join("meta.json"),
        "{broken",
    )
    .unwrap();

    // Zero-job seat first: absolutely nothing changes.
    let res0 = gc_jobs_meta(root.path(), Some(&seat_caller("supC")), &roster, &env, 0, false).unwrap();
    assert!(res0.deleted_jobs.is_empty() && res0.pruned_worktrees.is_empty());
    assert!(a_wt.exists() && b_wt.exists() && corrupt_wt.exists());
    assert!(res0
        .errors
        .iter()
        .any(|v| v["job"].as_str() == Some(corrupt_job)));

    // Seat A: only A's expired merged job goes.
    let res_a = gc_jobs_meta(root.path(), Some(&seat_caller("supA")), &roster, &env, 0, false).unwrap();
    assert!(!a_wt.exists());
    assert!(!job_dir_for(root.path(), a_job).exists());
    assert!(b_wt.exists(), "seat B worktree untouched by A's gc");
    assert!(job_dir_for(root.path(), b_job).exists());
    assert!(corrupt_wt.exists(), "corrupt worktree untouched");
    assert!(job_dir_for(root.path(), corrupt_job).exists());
    assert!(res_a
        .errors
        .iter()
        .any(|v| v["job"].as_str() == Some(corrupt_job)));
}

#[test]
fn rust_detection() {
    assert!(is_rust_file_path("crates/a/src/lib.rs"));
    assert!(is_rust_file_path("Cargo.toml"));
    assert!(is_rust_file_path("build.rs"));
    assert!(!is_rust_file_path("src/main.ts"));
    assert!(!is_rust_file_path("crates/"));
    let (rust, reason) = detect_rust_task(&["crates/a/src/lib.rs".to_string()], &[], None);
    assert!(rust);
    assert_eq!(reason.as_deref(), Some("files:crates/a/src/lib.rs"));
    let (rust, _) = detect_rust_task(&[], &["cargo test -p demo".to_string()], None);
    assert!(rust);
    let (rust, reason) = detect_rust_task(&["src/a.ts".to_string()], &[], None);
    assert!(!rust);
    assert_eq!(reason, None);
    assert!(PathBuf::from("x").join("y").to_string_lossy().contains("x"));
}

#[test]
fn terminal_status_any_non_active_is_terminal() {
    // C1410 #12: pending/running are the only non-terminal states.
    assert!(!is_terminal_status("pending"));
    assert!(!is_terminal_status("running"));
    assert!(!is_terminal_status(""));
    assert!(is_terminal_status("done"));
    assert!(is_terminal_status("worktree"));
    assert!(is_terminal_status("some_future_status"));
}

#[test]
fn unknown_backend_falls_back_to_tmux() {
    // C1410 #12: unrecognized meta backend values probe as tmux.
    let mut meta = make_meta(
        "subclia-20261224-140000-ee01",
        "supA",
        SubcliRole::Read,
        "done",
    );
    meta.backend = Some(Some("carrier-pigeon".to_string()));
    assert_eq!(backend_name_of_meta(&meta), "tmux");
    meta.backend = Some(Some("herdr".to_string()));
    assert_eq!(backend_name_of_meta(&meta), "herdr");
    meta.backend = Some(None);
    assert_eq!(backend_name_of_meta(&meta), "tmux");
}

#[test]
fn pid_alive_conservative_on_unreadable_stat() {
    // C1410 #9: only Z/X/x are dead; a missing state token is alive.
    assert_eq!(proc_stat_state("123 (comm) Z 1 2"), Some("Z".to_string()));
    assert_eq!(proc_stat_state("123 (comm) X 1 2"), Some("X".to_string()));
    assert_eq!(proc_stat_state("123 (comm) x 1 2"), Some("x".to_string()));
    assert_eq!(proc_stat_state("123 (comm) R 1 2"), Some("R".to_string()));
    assert_eq!(proc_stat_state("123 (comm)"), None);
    assert_eq!(proc_stat_state("123 (comm)   "), None);
    assert!(pid_alive(std::process::id() as i64));
    assert!(!pid_alive(0));
    assert!(!pid_alive(-3));
}

#[test]
fn explicit_rust_false_wins_over_detection() {
    // C1410 #8: task-header rust:false is authoritative.
    let (rust, reason) = detect_rust_task(
        &["crates/a/src/lib.rs".to_string()],
        &["cargo test".to_string()],
        Some(false),
    );
    assert!(!rust);
    assert_eq!(reason, None);
}

#[test]
fn explicit_meta_rust_false_never_occupies_rust_slot() {
    // C1410 #8: a raw meta.json `rust: false` (even with Rust files
    // declared) does not block a later Rust dispatch.
    let root = tempfile::tempdir().unwrap();
    let roster = parse_roster_content(ROSTER_TEXT);
    let mut cfg = roster.subcli_config.clone();
    cfg.max_write = 9;
    std::fs::create_dir_all(root.path().join("wt-false")).unwrap();
    let mut open = make_meta(
        "subclia-20261224-140001-ee02",
        "supA",
        SubcliRole::Write,
        "done",
    );
    open.worktree = Some(Some(
        root.path().join("wt-false").to_string_lossy().into_owned(),
    ));
    open.files = vec!["crates/demo/src/lib.rs".to_string()];
    open.rust = false;
    write_meta(root.path(), &open);
    assert_eq!(
        meta_rust_explicit(&job_dir_for(root.path(), &open.job)),
        Some(false)
    );
    check_concurrency_gates(root.path(), &cfg, &SubcliRole::Write, true, &[]).unwrap();
}

#[test]
fn caller_relative_paths_resolve_against_caller_cwd_only() {
    // Official VerifiedCaller::resolve_path_checked: relative
    // paths anchor at caller cwd; without one they are refused
    // (never project-root or process cwd).
    let with_cwd = verified_caller(
        Some("supA"),
        Some("supervisor"),
        None,
        Path::new("/tmp/caller-work"),
    );
    assert_eq!(
        with_cwd.resolve_path_checked("tasks/t.md").unwrap(),
        PathBuf::from("/tmp/caller-work/tasks/t.md")
    );
    assert_eq!(
        with_cwd.resolve_path_checked("/abs/t.md").unwrap(),
        PathBuf::from("/abs/t.md")
    );
    let no_cwd = verified_caller(Some("supA"), Some("supervisor"), None, Path::new(""));
    let err = no_cwd.resolve_path_checked("tasks/t.md").unwrap_err();
    assert_eq!(err.code, "INVALID_PARAMS");
}

#[test]
fn limits_file_override_only_in_isolated_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let limits = dir.path().join("limits.json");
    std::fs::write(&limits, r#"{"maxWrite":5,"maxRunning":10}"#).unwrap();
    let roster = parse_roster_content(ROSTER_TEXT);

    // Non-isolated production ignores CODINGHUB_LIMITS_FILE (falls back to HOME path).
    let prod = BTreeMap::from([
        ("CODINGHUB_TEST_GUARD_DISABLE".to_string(), "1".to_string()),
        ("CODINGHUB_LIMITS_FILE".to_string(), limits.to_string_lossy().into_owned()),
        ("HOME".to_string(), "/tmp/fake-home".to_string()),
    ]);
    assert_eq!(
        resolve_limits_file_path(&prod),
        Some(PathBuf::from("/tmp/fake-home/.config/codinghub/limits.json"))
    );
    let eff_prod = resolve_effective_limits(&roster.subcli_config, &prod);
    assert!(!eff_prod.from_limits_file);
    assert_eq!((eff_prod.max_write, eff_prod.max_running), (1, 2));

    // Isolated runtime honors the override.
    let iso = BTreeMap::from([
        ("CODINGHUB_TEST".to_string(), "1".to_string()),
        ("CODINGHUB_LIMITS_FILE".to_string(), limits.to_string_lossy().into_owned()),
    ]);
    assert_eq!(resolve_limits_file_path(&iso), Some(limits.clone()));
    let eff_iso = resolve_effective_limits(&roster.subcli_config, &iso);
    assert!(eff_iso.from_limits_file);
    assert_eq!((eff_iso.max_write, eff_iso.max_running), (5, 10));
}

#[test]
fn symlinked_cargo_target_reports_zero_bytes() {
    let root = tempfile::tempdir().unwrap();
    let real_target = tempfile::tempdir().unwrap();
    std::fs::write(real_target.path().join("blob.bin"), vec![0u8; 100]).unwrap();
    let cargo = cargo_target_dir_for(root.path());
    std::fs::create_dir_all(cargo.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(real_target.path(), &cargo).unwrap();

    let roster = parse_roster_content(ROSTER_TEXT);
    let host = host_caller(&roster);
    let view =
        handle_status(root.path(), &roster, Some(&host), &BTreeMap::new(), None, false).unwrap();
    assert_eq!(view.cargo_target_bytes, Some(0));
    let snapshot = inspect_subcli_worktrees(root.path(), false, 12);
    assert_eq!(snapshot.storage.as_ref().unwrap().cargo_target_bytes, 0);
}

#[test]
fn worktree_gate_uses_active_subcli_rows_not_engine_and_respects_max_write() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("ledger")).unwrap();
    std::fs::write(root.path().join("ledger/roster.md"), ROSTER_TEXT).unwrap();
    let roster = parse_roster_content(ROSTER_TEXT);
    let svc = SubcliService::new(SubcliServiceConfig {
        project_root: Some(root.path().to_path_buf()),
        env: BTreeMap::new(),
        ..Default::default()
    });
    // supA has active subcli rows -> directed to spawn.
    let sup_a = member_caller(&roster, "supA");
    let err = svc
        .worktree(
            Some(&sup_a),
            &SubcliWorktreeCreateParams {
                title: "t".to_string(),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert_eq!(err.code, "ROLE_FORBIDDEN");
    assert_eq!(err.exit_code, 2);

    // supB only has a paused row: allowed past the gate, then capped by maxWrite=1.
    let wt = root.path().join("wt-open");
    std::fs::create_dir_all(&wt).unwrap();
    let mut open = make_meta(
        "subclib-20261224-120030-ff01",
        "supB",
        SubcliRole::Write,
        "running",
    );
    open.worktree = Some(Some(wt.to_string_lossy().into_owned()));
    write_meta(root.path(), &open);
    let sup_b = member_caller(&roster, "supB");
    let err = svc
        .worktree(
            Some(&sup_b),
            &SubcliWorktreeCreateParams {
                title: "t".to_string(),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert_eq!(err.code, "CONCURRENCY_LIMIT");
    assert_eq!(err.exit_code, 5);
    assert!(err.message.contains("写任务并发上限"), "{}", err.message);
}

#[test]
fn worktree_architect_forbidden_even_without_subcli_rows() {
    let root = tempfile::tempdir().unwrap();
    let roster_text = "mode: M\nfull_access: true\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 | 备注 |\n|---|---|---|---|---|---|---|\n| supA | supervisor | claude | term-sup | nat-sup | 在线 |  |\n| archA | architect | claude | term-arch | nat-arch | 在线 |  |\n";
    std::fs::create_dir_all(root.path().join("ledger")).unwrap();
    std::fs::write(root.path().join("ledger/roster.md"), roster_text).unwrap();
    let roster = parse_roster_content(roster_text);
    assert!(roster.subclis.is_empty());
    let svc = SubcliService::new(SubcliServiceConfig {
        project_root: Some(root.path().to_path_buf()),
        env: BTreeMap::new(),
        ..Default::default()
    });
    let err = svc
        .worktree(
            Some(&member_caller(&roster, "archA")),
            &SubcliWorktreeCreateParams { title: "t".to_string(), ..Default::default() },
        )
        .unwrap_err();
    assert_eq!(err.code, "ROLE_FORBIDDEN");
    assert_eq!(err.exit_code, 2);
    assert!(!root.path().join("work/subcli/worktrees").exists());
}
