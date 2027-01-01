//! C1497: Legacy Node -> Rust mail library migration tests (18 items merged into 8 tests).
//!
//! Covers uncovered assertions from `work/stages/185-核心全量Rust与命令行/scratch/test-migration.md`
//! (L112-140) across 5 groups:
//! - Group 1 (存储与入队): S1-047, S1-048, S2-031, S2-106
//! - Group 2 (投递与目标): S1-063, S1-058, S1-071, S2-008, S2-028, S1-098, S2-114
//! - Group 3 (锁): S2-110, S2-113, S2-115
//! - Group 4 (通道): S1-109, S1-110
//! - Group 5 (留存与放行): S2-208, S1-090
//!
//! Fixture rule: every seat name and terminal address MUST differ
//! (e.g. `leader -> t1xm`, `supervisor -> t2sp`, `verifier -> t3vr`, `worker -> t4wk`).

use codinghub_mail::channel::{ChannelContext, ChannelMeta, ChannelOutcome, ChannelProbe, MailChannel, PayloadKind};
use codinghub_mail::channels::claude_socket::{
    CLAUDE_SOCKET_DISABLE_ENV, CLAUDE_SOCKET_ENV, ClaudeSocketChannel, ProcSocketOpts,
    ProcTerminalInfo, claude_socket_send_via_proc,
};
use codinghub_mail::config::{EngineMailConfig, load_raw_engines_mail_map};
use codinghub_mail::constants::{
    HC_CIRCUIT_COOLDOWN_MS, SERVER_MAIL_HC_WRITE_TIMEOUT_MS, StuckTimings, mark_letters_notified,
    MarkNotifiedOpts,
};
use codinghub_mail::core_send::{SendMailParams, send_mail_core};
use codinghub_mail::flow::{
    CourierCtxOpts, DeliverSystemNowOpts, build_courier_ctx, deliver_system_now, manual_send,
    recover_in_flight, reset_housekeeping_throttle, resolve_engine_retry_ms, run_courier_tick,
};
use codinghub_mail::hc::HcResult;
use codinghub_mail::mail::{
    DEFAULT_TTL_MS, EnqueueMailRequest, FALLBACK_TRAIL_MAX, append_fallback_log, apply_hold,
    create_stash, enqueue_mail, expire_and_notify, list_mail_roles, list_queue, mail_paths,
    migrate_legacy_handoffs, read_mail, read_mail_log_lines, read_own_mailbox,
    release_rotate_overlimit_hold, reset_seat_notifications_on_session_change,
    supersede_queued_alerts, sweep_delivered, transition_mail, with_channel_attempt,
};
use codinghub_mail::steps::confirm::{ReminderOutcome, advance_stuck_letters};
use codinghub_mail::steps::dispatch::{
    RegisteredChannel, UnifiedLockHooks, deliver_with_unified_lock,
};
use codinghub_mail::steps::identity::{
    CheckGateOpts, IdentityCtx, TerminalBreakerStore, check_gate, get_terminal_circuit_state,
    is_terminal_circuit_open, prune_expired_breakers, reset_terminal_circuit_breakers,
    run_hc_async,
};
use codinghub_mail::steps::lock::{
    AcquireDeliverOpts, DELIVER_LOCK_FILENAME, acquire_deliver_lock, deliver_lock_path,
    read_deliver_lock, release_deliver_lock, renew_locks, with_deliver_lock_mutex_sync,
    RenewState,
};
use codinghub_mail::steps::screen::{ScreenPair, ScreenRec};
use codinghub_mail::steps::slash_probe::SlashProbeResult;
use codinghub_project::roster::RosterMember;
use codinghub_project::rotate_overlimit::{
    is_rotate_passable_letter, is_seat_hold_active_for_rotate_with_env,
    read_rotate_overlimit_state, update_rotate_overlimit_state,
};
use codinghub_rpc_types::caller::VerifiedCaller;
use codinghub_rpc_types::lifecycle::RotateOverlimitSeat;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Shared helpers (seat name != terminal address everywhere)
// ---------------------------------------------------------------------------

fn sha256_hex_local(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    format!("{:x}", h.finalize())
}

fn rotating_state_lookup(root: &Path, role: &str, labels: &Map<String, Value>) -> Option<String> {
    if labels.get("codinghub.lifecycle").and_then(Value::as_str) == Some("rotating") {
        return Some("rotating".to_string());
    }
    let lock = root.join("work/handoffs").join(role).join(".rotate.lock");
    if lock.exists() {
        return Some("rotating".to_string());
    }
    None
}

fn base_courier_opts(root: &Path) -> CourierCtxOpts {
    CourierCtxOpts {
        root: Some(root.to_path_buf()),
        hc: None,
        hc_timeout_ms: None,
        hc_write_timeout_ms: None,
        log: None,
        breaker: None,
        paste: None,
        now: None,
        sleep: Some(Arc::new(|_| {})),
        mail_stuck_remind: None,
        channel_registry: None,
        mail_spec_override: None,
        get_seat_state: Arc::new(|_| None),
        saw_typed_input: Arc::new(|_, _| false),
        gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(rotating_state_lookup),
        env: Some(HashMap::new()),
    }
}

fn repo_root_c1497() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn setup_project_with_roster(mode: &str, members: &[(&str, &str, &str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("ledger")).unwrap();
    fs::create_dir_all(root.join("work/mail")).unwrap();
    let mut roster = format!(
        "# 名册\nmode: {mode}\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n"
    );
    for (role, engine, term, native_id) in members {
        assert_ne!(
            role, term,
            "fixture invariant: seat name `{role}` must differ from terminal address `{term}`"
        );
        roster.push_str(&format!(
            "| {role} | {role} | {engine} | {term} | {native_id} |  |  | local | active |  |\n"
        ));
    }
    fs::write(root.join("ledger/roster.md"), roster).unwrap();
    dir
}

fn caller_human(root: &Path) -> VerifiedCaller {
    VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: true,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: root.to_path_buf(),
        project_root: Some(root.to_path_buf()),
        is_external: false,
        source: "host".into(),
        pid: Some(std::process::id()),
        lang: Some("zh".into()),
    }
}

fn caller_seat(seat: &str, term: &str, root: &Path) -> VerifiedCaller {
    assert_ne!(seat, term, "seat name must differ from terminal address");
    VerifiedCaller {
        seat: Some(seat.into()),
        position: Some(seat.into()),
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: Some(term.into()),
        cwd: root.to_path_buf(),
        project_root: Some(root.to_path_buf()),
        is_external: false,
        source: "hc_env".into(),
        pid: Some(std::process::id()),
        lang: Some("zh".into()),
    }
}

fn live_hc_json(term: &str, engine_app: &str, state: &str, labels: Value) -> String {
    json!({
        "name": term,
        "state": "live",
        "agent": engine_app,
        "status": { "state": state, "app": engine_app },
        "labels": labels,
    })
    .to_string()
}

fn render_claude_box(payload: &str) -> String {
    let mut out = String::from("output line\n");
    out.push_str(&"─".repeat(40));
    out.push('\n');
    if payload.is_empty() {
        out.push_str("❯ \n");
    } else {
        let mut lines = payload.split('\n');
        if let Some(first) = lines.next() {
            out.push_str("❯ ");
            out.push_str(first);
            out.push('\n');
        }
        for rest in lines {
            out.push_str("  ");
            out.push_str(rest);
            out.push('\n');
        }
    }
    out.push_str(&"─".repeat(40));
    out.push('\n');
    out
}

fn make_fake_proc_entry(
    proc_root: &Path,
    pid: u32,
    ppid: u32,
    comm: &str,
    cmdline: &str,
    environ: Option<&str>,
) {
    let dir = proc_root.join(pid.to_string());
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("stat"), format!("{pid} ({comm}) S {ppid} 1 1 0 -1 0\n")).unwrap();
    fs::write(dir.join("cmdline"), cmdline.replace(' ', "\0")).unwrap();
    if let Some(env_str) = environ {
        fs::write(dir.join("environ"), env_str).unwrap();
    }
}

#[allow(clippy::type_complexity)]
fn spawn_unix_collector(sock_path: PathBuf) -> (Arc<Mutex<Vec<String>>>, Arc<AtomicUsize>, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = UnixListener::bind(&sock_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let conns = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let r_c = Arc::clone(&received);
    let c_c = Arc::clone(&conns);
    let s_c = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !s_c.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    c_c.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                        r_c.lock().unwrap().push(line.trim().to_string());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (received, conns, stop, handle)
}

// ===========================================================================
// Group 1 (存储与入队): S1-047, S1-048, S2-031, S2-106
// ===========================================================================

#[test]
fn c1497_g1_storage_enqueue_concurrency_session_and_read() {
    // --- S1-047: 21-field record shape, same-ms seq+1/FIFO, TTL, mail.log 7 cols zero body,
    //     mail_dead anti-loop, S-mode expiry, 0600 stash, collision suffix ---
    // Legacy: initializer/test-stage079-mail.mjs D1-a..f (L185-309), E-a..f (L315-418), M-a..f (L424-531)
    let dir = setup_project_with_roster(
        "M",
        &[
            ("leader", "claude", "t1xm", "nid-lead-1"),
            ("supervisor", "claude", "t2sp", "nid-sup-1"),
            ("verifier", "codex", "t3vr", "nid-ver-1"),
        ],
    );
    let root = dir.path();
    let t0: i64 = 1_732_950_000_000;
    let secret_body = "机密正文标记-不可入日志-9f2c";

    let e1 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "human".into(),
            to: "supervisor".into(),
            signed: format!("[from: human] {secret_body}"),
            now: Some(t0),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!e1.deduped);
    assert_eq!(e1.id, format!("{t0}-000000-human"));

    // D1-a: exact 21 keys & defaults (L185-222)
    let rec = read_mail(root, "supervisor", &e1.id).unwrap();
    let obj = rec.as_object().unwrap();
    let expected_keys: BTreeSet<&str> = [
        "attempts",
        "deadReason",
        "deliveredAt",
        "deliveredEngine",
        "deliveredTerm",
        "expiresAt",
        "from",
        "holdReason",
        "id",
        "sha256",
        "signed",
        "stashId",
        "state",
        "system",
        "targetEngine",
        "targetTerm",
        "to",
        "ts",
        "type",
        "v",
        "via",
    ]
    .into_iter()
    .collect();
    let actual_keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
    assert_eq!(actual_keys, expected_keys, "D1-a exact 21-field shape");
    assert_eq!(rec["v"], 1);
    assert!(rec["type"].is_null());
    assert_eq!(rec["system"], false);
    assert_eq!(
        rec["sha256"].as_str().unwrap(),
        sha256_hex_local(&format!("[from: human] {secret_body}"))
    );
    assert_eq!(rec["expiresAt"], t0 + DEFAULT_TTL_MS);
    assert_eq!(rec["state"], "queued");
    assert_eq!(rec["attempts"], 0);
    assert!(rec["holdReason"].is_null());
    assert!(rec["via"].is_null());
    assert!(rec["deliveredAt"].is_null());
    assert!(rec["deadReason"].is_null());
    assert!(rec["stashId"].is_null());
    assert!(rec["targetTerm"].is_null());
    assert!(rec["targetEngine"].is_null());
    assert!(rec["deliveredTerm"].is_null());
    assert!(rec["deliveredEngine"].is_null());

    // D1-b: same-ms seq+1 and scan across delivered/dead (L224-240)
    let e2 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "human".into(),
            to: "supervisor".into(),
            signed: "[from: human] second".into(),
            now: Some(t0),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(e2.id, format!("{t0}-000001-human"));
    let mut deliv_patch = Map::new();
    deliv_patch.insert("state".into(), json!("delivered"));
    deliv_patch.insert("deliveredAt".into(), json!(t0 + 10));
    deliv_patch.insert("via".into(), json!("pty"));
    transition_mail(root, "supervisor", &e2.id, deliv_patch, Some("delivered")).unwrap();
    let e3 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "human".into(),
            to: "supervisor".into(),
            signed: "[from: human] third-after-delivered".into(),
            now: Some(t0),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        e3.id,
        format!("{t0}-000002-human"),
        "same-ms seq must scan delivered/ too"
    );
    let q_ids: Vec<String> = list_queue(root, "supervisor")
        .into_iter()
        .map(|v| v["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(q_ids, vec![e1.id.clone(), e3.id.clone()]);

    // D1-c: TTL override (L242-253)
    let e_ttl = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "human".into(),
            to: "supervisor".into(),
            signed: "[from: human] short-ttl".into(),
            now: Some(t0 + 1),
            ttl_ms: Some(5_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        read_mail(root, "supervisor", &e_ttl.id).unwrap()["expiresAt"],
        t0 + 5_001
    );

    // D1-e: unknown ID returns None; empty signed returns Err (L274-288)
    assert!(
        transition_mail(root, "supervisor", "1999999999999-999999-ghost", Map::new(), None)
            .unwrap()
            .is_none()
    );
    assert!(enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "human".into(),
            to: "supervisor".into(),
            signed: "".into(),
            now: Some(t0 + 2),
            ..Default::default()
        },
    )
    .is_err());

    // D1-f: mail.log 7 TSV columns and zero body text (L290-309)
    let log_lines = read_mail_log_lines(root, "supervisor");
    assert!(!log_lines.is_empty());
    for line in &log_lines {
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 7, "mail.log must be 7 TSV columns: {line}");
        assert!(cols[0].parse::<u64>().unwrap() >= 1);
        assert!(cols[1].contains('T'));
        assert!(!line.contains(secret_body), "secret body must never leak into mail.log");
    }

    // E-b: mail_dead anti-loop (L344-362)
    let dead_notice = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "watchdog".into(),
            to: "leader".into(),
            msg_type: Some("mail_dead".into()),
            system: true,
            signed: "[MAIL_DEAD 1700000000000-000000-x]".into(),
            now: Some(t0),
            ttl_ms: Some(100),
            ..Default::default()
        },
    )
    .unwrap();
    let (exp_cnt, not_cnt, alm_cnt) = expire_and_notify(root, Some(t0 + 500)).unwrap();
    assert_eq!((exp_cnt, not_cnt, alm_cnt), (1, 0, 0), "mail_dead must never loop");
    assert_eq!(
        read_mail(root, "leader", &dead_notice.id).unwrap()["state"],
        "dead"
    );

    // E-d: S-mode expiry (no leader in roster) -> no work/status created (L378-386)
    let s_dir = setup_project_with_roster("S", &[("agent", "claude", "t5ag", "nid-ag-1")]);
    enqueue_mail(
        s_dir.path(),
        &EnqueueMailRequest {
            from: "human".into(),
            to: "agent".into(),
            signed: "[from: human] s-mode-exp".into(),
            now: Some(t0),
            ttl_ms: Some(100),
            ..Default::default()
        },
    )
    .unwrap();
    let (se, sn, sa) = expire_and_notify(s_dir.path(), Some(t0 + 500)).unwrap();
    assert_eq!((se, sn, sa), (1, 0, 0));
    assert!(!s_dir.path().join("work/status").exists());

    // E-e & E-f: sweep_delivered retains 6-day delivered and 100-day dead; empty project returns empty roles
    let empty_dir = TempDir::new().unwrap();
    assert_eq!(expire_and_notify(empty_dir.path(), Some(t0)).unwrap(), (0, 0, 0));
    assert_eq!(sweep_delivered(empty_dir.path(), Some(t0)).unwrap(), 0);
    assert!(list_mail_roles(empty_dir.path()).is_empty());

    // M-c & M-e: 0600 stash mode and collision suffix (L478-479, L500-531)
    fs::create_dir_all(root.join("work/handoffs/verifier")).unwrap();
    fs::write(root.join("work/handoffs/verifier/.stashed-draft.txt"), "draft-0600").unwrap();
    let mig = migrate_legacy_handoffs(root, "verifier").unwrap();
    assert_eq!(mig.stashes, 1);
    let stash_dir = mail_paths(root, "verifier").stash;
    let md_files: Vec<PathBuf> = fs::read_dir(&stash_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("md"))
        .collect();
    assert_eq!(md_files.len(), 1);
    let mode = fs::metadata(&md_files[0]).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "migrated .stash/*.md must be 0600");
    let st1 = create_stash(
        root,
        "verifier",
        Some("t3vr"),
        "dup-draft-1",
        "stashed",
        Some("m-col"),
        Some("codex"),
        Some(t0),
        Some(false),
    )
    .unwrap();
    let st2 = create_stash(
        root,
        "verifier",
        Some("t3vr"),
        "dup-draft-2",
        "stashed",
        Some("m-col"),
        Some("codex"),
        Some(t0),
        Some(true),
    )
    .unwrap();
    assert_ne!(st1, st2);
    assert!(st2.ends_with("-1"), "same-ms stash collision must append -1: {st2}");

    // --- S1-048: 20-process concurrent enqueue zero loss zero .tmp + bypass_rotate_queue permission ---
    // Legacy: initializer/test-stage079-mail.mjs C-a (L957-1001) & S-d (L799-823)
    let conc_dir = setup_project_with_roster(
        "M",
        &[
            ("leader", "claude", "t1xm", "nid-lead-1"),
            ("supervisor", "claude", "t2sp", "nid-sup-1"),
        ],
    );
    let exe = std::env::current_exe().unwrap();
    let go_file = conc_dir.path().join("go.flag");
    let mut children = Vec::new();
    for i in 0..20 {
        let child = Command::new(&exe)
            .args(["--exact", "c1497_g3_lock_worker_helper", "--nocapture"])
            .env("CODINGHUB_C1497_LOCK_WORKER", "enqueue")
            .env("CODINGHUB_C1497_ROOT", conc_dir.path())
            .env("CODINGHUB_C1497_ROLE", "supervisor")
            .env("CODINGHUB_C1497_IDX", i.to_string())
            .env("CODINGHUB_C1497_GO", &go_file)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        children.push(child);
    }
    thread::sleep(Duration::from_millis(80));
    fs::write(&go_file, "go").unwrap();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "enqueue worker failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let q_dir = mail_paths(conc_dir.path(), "supervisor").queue;
    let entries: Vec<String> = fs::read_dir(&q_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(entries.len(), 20, "20 concurrent processes must yield 20 queue files");
    assert!(
        !entries.iter().any(|n| n.contains(".tmp")),
        "zero .tmp leftovers allowed: {entries:?}"
    );
    let q_items = list_queue(conc_dir.path(), "supervisor");
    assert_eq!(q_items.len(), 20);
    let ids: Vec<&str> = q_items.iter().map(|v| v["id"].as_str().unwrap()).collect();
    let mut sorted_ids = ids.clone();
    sorted_ids.sort();
    sorted_ids.dedup();
    assert_eq!(ids, sorted_ids, "strict ascending unique IDs");
    assert_eq!(
        read_mail_log_lines(conc_dir.path(), "supervisor")
            .iter()
            .filter(|l| l.contains("\tqueued\t"))
            .count(),
        20
    );

    // S-d: bypass_rotate_queue rejected for in-HC seat (exit_code 2), allowed for host human
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let lead_caller = caller_seat("leader", "t1xm", conc_dir.path());
    let human_caller = caller_human(conc_dir.path());
    let err = rt
        .block_on(send_mail_core(
            conc_dir.path(),
            &SendMailParams {
                to: "supervisor".into(),
                bypass_rotate_queue: true,
                free_text: vec!["blocked-bypass".into()],
                ..Default::default()
            },
            Some(&lead_caller),
            None,
        ))
        .unwrap_err();
    assert_eq!(err.exit_code, 2);
    let ok_bypass = rt
        .block_on(send_mail_core(
            conc_dir.path(),
            &SendMailParams {
                to: "supervisor".into(),
                bypass_rotate_queue: true,
                free_text: vec!["host-bypass".into()],
                ..Default::default()
            },
            Some(&human_caller),
            None,
        ))
        .unwrap();
    assert!(read_mail(conc_dir.path(), "supervisor", &ok_bypass.id).unwrap()["system"] == true);

    // --- S2-031: D1-a 21-key ordinary shape + urgent/sessionScoped dedup upgrade +
    //     reset_seat_notifications_on_session_change (cancel_session_scoped=true/false) ---
    // Legacy: initializer/test-stage093.mjs L1047-1098, L1178-1289
    let s31_dir = setup_project_with_roster(
        "M",
        &[
            ("leader", "claude", "t1xm", "nid-lead-1"),
            ("agent", "claude", "t5ag", "old-sess"),
        ],
    );
    let s31_root = s31_dir.path();
    let plain = enqueue_mail(
        s31_root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "agent".into(),
            signed: "[from: leader] normal-body".into(),
            now: Some(t0),
            ..Default::default()
        },
    )
    .unwrap();
    let plain_rec = read_mail(s31_root, "agent", &plain.id).unwrap();
    assert!(plain_rec.get("urgent").is_none());
    assert!(plain_rec.get("sessionScoped").is_none());
    assert!(plain_rec.get("boundNativeId").is_none());

    // Dedup upgrades urgent & sessionScoped onto existing ID
    let up = enqueue_mail(
        s31_root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "agent".into(),
            signed: "[from: leader] normal-body".into(),
            urgent: true,
            session_scoped: true,
            now: Some(t0 + 1),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(up.deduped && up.id == plain.id);
    let up_rec = read_mail(s31_root, "agent", &plain.id).unwrap();
    assert_eq!(up_rec["urgent"], true);
    assert_eq!(up_rec["sessionScoped"], true);
    assert!(up_rec.get("boundNativeId").is_none());

    // Session-scoped dedup: same boundNativeId dedupes, different does not, missing on one side dedupes
    let sa_1 = enqueue_mail(
        s31_root,
        &EnqueueMailRequest {
            from: "watchdog".into(),
            to: "agent".into(),
            signed: "[from: watchdog] scoped-same".into(),
            session_scoped: true,
            bound_native_id: Some("sess-a".into()),
            now: Some(t0 + 10),
            ..Default::default()
        },
    )
    .unwrap();
    let sa_2 = enqueue_mail(
        s31_root,
        &EnqueueMailRequest {
            from: "watchdog".into(),
            to: "agent".into(),
            signed: "[from: watchdog] scoped-same".into(),
            session_scoped: true,
            bound_native_id: Some("sess-a".into()),
            now: Some(t0 + 11),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(sa_2.deduped && sa_2.id == sa_1.id);
    let sb = enqueue_mail(
        s31_root,
        &EnqueueMailRequest {
            from: "watchdog".into(),
            to: "agent".into(),
            signed: "[from: watchdog] scoped-same".into(),
            session_scoped: true,
            bound_native_id: Some("sess-b".into()),
            now: Some(t0 + 12),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!sb.deduped && sb.id != sa_1.id);
    let no_sess = enqueue_mail(
        s31_root,
        &EnqueueMailRequest {
            from: "watchdog".into(),
            to: "agent".into(),
            signed: "[from: watchdog] scoped-same".into(),
            now: Some(t0 + 13),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(no_sess.deduped, "missing boundNativeId on one side must dedupe");

    // Session change: cancels old-sess scoped mail silently (no fallback.log, no leader mail_dead),
    // keeps new-sess scoped mail, resets pre-beforeMs plain notifiedAt, preserves post-beforeMs firstSentence
    let before_ms = t0 + 1000;
    let first_sent = enqueue_mail(
        s31_root,
        &EnqueueMailRequest {
            from: "rotate".into(),
            to: "agent".into(),
            signed: "[from: rotate] first-sentence".into(),
            now: Some(before_ms + 500),
            ..Default::default()
        },
    )
    .unwrap();
    let mut p_fs = Map::new();
    p_fs.insert("notifiedAt".into(), json!(before_ms + 1000));
    p_fs.insert("holdReason".into(), json!("notified_unread"));
    transition_mail(s31_root, "agent", &first_sent.id, p_fs, None).unwrap();

    let (cancelled, _reset) = reset_seat_notifications_on_session_change(
        s31_root,
        "agent",
        Some("sess-a"),
        Some("sess-b"),
        Some(before_ms),
        true,
        "superseded_by_rotate",
    );
    // Both `plain` (upgraded to sessionScoped with no boundNativeId above) and `sa_1` (sess-a)
    // are session-scoped for the old session and cancelled silently.
    assert_eq!(cancelled, vec![plain.id.clone(), sa_1.id.clone()]);
    let dead_sa = read_mail(s31_root, "agent", &sa_1.id).unwrap();
    assert_eq!(dead_sa["state"], "dead");
    assert_eq!(dead_sa["deadReason"], "superseded_by_rotate");
    assert!(!s31_root.join("work/mail/fallback.log").exists());
    assert!(list_queue(s31_root, "leader").is_empty());
    assert_eq!(
        read_mail(s31_root, "agent", &sb.id).unwrap()["state"],
        "queued"
    );
    assert_eq!(
        read_mail(s31_root, "agent", &first_sent.id).unwrap()["notifiedAt"],
        before_ms + 1000
    );

    // Revive path: cancel_session_scoped = false keeps scoped letter queued & clears notifiedAt
    let mut p_sb = Map::new();
    p_sb.insert("notifiedAt".into(), json!(t0 + 20));
    transition_mail(s31_root, "agent", &sb.id, p_sb, None).unwrap();
    let (rev_cancelled, _) = reset_seat_notifications_on_session_change(
        s31_root,
        "agent",
        Some("sess-b"),
        Some("sess-c"),
        None,
        false,
        "superseded_by_rotate",
    );
    assert!(rev_cancelled.is_empty());
    let sb_after = read_mail(s31_root, "agent", &sb.id).unwrap();
    assert_eq!(sb_after["state"], "queued");
    assert_eq!(sb_after["boundNativeId"], "sess-b");
    assert!(sb_after["notifiedAt"].is_null());

    // --- S2-106: concurrent two reads claim/output only once without transition_refused ---
    // Legacy: initializer/test-stage123.mjs AT3-6 (L967-992)
    let r106_dir = setup_project_with_roster(
        "M",
        &[("supervisor", "claude", "t2sp", "nid-sup-1")],
    );
    let r106_root = r106_dir.path().to_path_buf();
    let unique_marker = "stage123-read-marker-unique";
    let enq = enqueue_mail(
        &r106_root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: format!("[from: leader] {unique_marker}"),
            now: Some(t0),
            ..Default::default()
        },
    )
    .unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let root_c = r106_root.clone();
        let b_c = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let sup = caller_seat("supervisor", "t2sp", &root_c);
            b_c.wait();
            read_own_mailbox(&root_c, "supervisor", Some(&sup), Some(t0 + 50), None, None).unwrap()
        }));
    }
    let out_a = handles.remove(0).join().unwrap();
    let out_b = handles.remove(0).join().unwrap();
    assert!(out_a.ok && out_b.ok);
    assert_eq!(
        out_a.delivered.len() + out_b.delivered.len(),
        1,
        "concurrent two reads must claim letter exactly once"
    );
    let combined = format!("{}\n{}", out_a.lines.join("\n"), out_b.lines.join("\n"));
    assert_eq!(combined.matches(unique_marker).count(), 1);
    assert_eq!(combined.matches(&format!("===== {}", enq.id)).count(), 1);
    assert!(!combined.contains("transition_refused"));
    assert_eq!(
        read_mail(&r106_root, "supervisor", &enq.id).unwrap()["state"],
        "delivered"
    );
}

// ===========================================================================
// Group 2 (投递与目标): S1-063 (pinned targetTerm isolation & recovery)
// ===========================================================================

#[test]
fn c1497_g2_pinned_target_term_isolation_and_recovery() {
    // Legacy: initializer/test-stage080-target.mjs A1-A7, B1-B3, C1, E1, E3 (L290-591)
    // Roster default pane for `supervisor` is `t6g`; pinned targets are `t6x` and `t6y`.
    const T0: i64 = 1_700_630_000_000;
    let dir = setup_project_with_roster(
        "M",
        &[
            ("leader", "claude", "t1xm", "nid-lead-1"),
            ("supervisor", "claude", "t6g", "nid-sup-1"),
        ],
    );
    let root = dir.path();
    reset_housekeeping_throttle(Some(root));

    // A5: dedup distinguishes targetTerm (L379-387)
    let m_x = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] target-body".into(),
            target_term: Some("t6x".into()),
            target_engine: Some("pi".into()),
            now: Some(T0),
            ..Default::default()
        },
    )
    .unwrap();
    let m_y = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] target-body".into(),
            target_term: Some("t6y".into()),
            target_engine: Some("pi".into()),
            now: Some(T0 + 1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_ne!(m_x.id, m_y.id, "dedup must distinguish targetTerm");
    let m_x_dup = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] target-body".into(),
            target_term: Some("t6x".into()),
            target_engine: Some("pi".into()),
            now: Some(T0 + 2),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(m_x_dup.deduped && m_x_dup.id == m_x.id);

    // Track every terminal touched by hc and channel delivery
    struct RecordingChannel {
        delivered_terms: Arc<Mutex<Vec<(String, String)>>>,
    }
    impl MailChannel for RecordingChannel {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta {
                name: "rec-ch",
                needs: &[],
            }
        }
        fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
            ChannelProbe::available()
        }
        fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
            self.delivered_terms.lock().unwrap().push((
                ctx.terminal.clone().unwrap_or_default(),
                ctx.payload.clone(),
            ));
            ChannelOutcome::delivered("rec-ch", None)
        }
        fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
            Some(true)
        }
    }

    let delivered_terms = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let hc_touched_terms = Arc::new(Mutex::new(Vec::<String>::new()));
    let hc_t_c = Arc::clone(&hc_touched_terms);
    let mut reg = BTreeMap::new();
    reg.insert(
        "rec-ch".into(),
        RegisteredChannel {
            channel: Arc::new(RecordingChannel {
                delivered_terms: Arc::clone(&delivered_terms),
            }),
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    let clock = Arc::new(AtomicI64::new(T0 + 100));
    let clock_c = Arc::clone(&clock);
    let ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(root.to_path_buf()),
        hc: Some(Arc::new(move |args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            let term = args.get(1).cloned().unwrap_or_default();
            if matches!(cmd, "get" | "read" | "send" | "keys" | "label") {
                hc_t_c.lock().unwrap().push(format!("{cmd}:{term}"));
            }
            if cmd == "read" {
                return HcResult {
                    status: 0,
                    out: render_claude_box(""),
                    err: String::new(),
                    error: None,
                };
            }
            let app = if term == "t6g" { "claude" } else { "pi" };
            HcResult {
                status: 0,
                out: live_hc_json(&term, app, "idle", json!({})),
                err: String::new(),
                error: None,
            }
        })),
        hc_timeout_ms: Some(1_000),
        hc_write_timeout_ms: Some(1_000),
        log: None,
        breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
        paste: None,
        now: Some(Arc::new(move || clock_c.load(Ordering::SeqCst))),
        sleep: Some(Arc::new(|_| {})),
        mail_stuck_remind: None,
        channel_registry: Some(Arc::new(reg)),
        mail_spec_override: Some(Arc::new(|_| {
            Some(EngineMailConfig {
                channels: vec!["rec-ch".into()],
                retry_wait_ms: 50,
                max_fail_rounds: 1,
                ..Default::default()
            })
        })),
        get_seat_state: Arc::new(|_| None),
        saw_typed_input: Arc::new(|_, _| false),
        gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(rotating_state_lookup),
        env: Some(HashMap::new()),
    });

    // A1 & A4: Tick 1 notifies only t6x; Tick 2 notifies t6y; roster default t6g is NEVER touched!
    let tick1 = run_courier_tick(&ctx);
    assert_eq!(tick1.roles[0].outcome, "notified", "tick1: {tick1:?}");
    let rx1 = read_mail(root, "supervisor", &m_x.id).unwrap();
    let ry1 = read_mail(root, "supervisor", &m_y.id).unwrap();
    assert_eq!(rx1["notifiedTerm"], "t6x");
    assert!(ry1["notifiedAt"].is_null(), "t6y must wait for next tick");

    clock.fetch_add(600_001, Ordering::SeqCst);
    let tick2 = run_courier_tick(&ctx);
    assert_eq!(tick2.roles[0].outcome, "notified", "tick2: {tick2:?}");
    let ry2 = read_mail(root, "supervisor", &m_y.id).unwrap();
    assert_eq!(ry2["notifiedTerm"], "t6y");

    let terms_delivered: Vec<String> = delivered_terms
        .lock()
        .unwrap()
        .iter()
        .map(|(t, _)| t.clone())
        .collect();
    assert_eq!(terms_delivered, vec!["t6x".to_string(), "t6y".to_string()]);
    assert!(
        !hc_touched_terms
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.ends_with(":t6g") && !s.starts_with("get:")),
        "roster default pane t6g must have zero read/send/keys/label: {:?}",
        hc_touched_terms.lock().unwrap()
    );

    // A2: deliver_system_now with mismatched targetTerm rejects with target_mismatch (L316-329)
    let mismatch = deliver_system_now(
        &ctx,
        "supervisor",
        "[from: leader] mismatch",
        &DeliverSystemNowOpts {
            from: "leader".into(),
            enqueued_id: Some(m_x.id.clone()),
            term: Some("t6g".into()),
            engine: Some("claude".into()),
            await_ms: 50,
            ..Default::default()
        },
    );
    assert!(!mismatch.ok);
    assert!(
        mismatch
            .code
            .as_deref()
            .unwrap_or("")
            .contains("target_mismatch"),
        "expected target_mismatch, got: {mismatch:?}"
    );

    // E3: manual_send on t6x when only t6g mail exists returns nothing_to_send
    let e3_dir = setup_project_with_roster("M", &[("supervisor", "claude", "t6g", "nid-sup-1")]);
    enqueue_mail(
        e3_dir.path(),
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] for-t6g".into(),
            target_term: Some("t6g".into()),
            now: Some(T0),
            ..Default::default()
        },
    )
    .unwrap();
    let e3_ctx = build_courier_ctx(CourierCtxOpts {
        hc: Some(Arc::new(|args: &[String], _| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            let term = args.get(1).cloned().unwrap_or_default();
            if cmd == "read" {
                HcResult {
                    status: 0,
                    out: render_claude_box(""),
                    err: String::new(),
                    error: None,
                }
            } else {
                HcResult {
                    status: 0,
                    out: live_hc_json(&term, "claude", "idle", json!({})),
                    err: String::new(),
                    error: None,
                }
            }
        })),
        now: Some(Arc::new(move || T0 + 10)),
        ..base_courier_opts(e3_dir.path())
    });
    let ms_res = manual_send(&e3_ctx, "t6x", Some("supervisor"));
    assert_eq!(ms_res.outcome.as_deref(), Some("nothing_to_send"));

    // C1: crash recovery on `sending` letter with targetTerm=t6x confirms via t6x without reading t6g
    let c1_dir = setup_project_with_roster("M", &[("supervisor", "claude", "t6g", "nid-sup-1")]);
    let c1_m = enqueue_mail(
        c1_dir.path(),
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] recover-t6x".into(),
            target_term: Some("t6x".into()),
            target_engine: Some("claude".into()),
            now: Some(T0),
            ..Default::default()
        },
    )
    .unwrap();
    let mut sp = Map::new();
    sp.insert("state".into(), json!("sending"));
    sp.insert("notificationId".into(), json!("n-c1-t6x"));
    sp.insert("lastNotifyAttemptAt".into(), json!(T0));
    transition_mail(c1_dir.path(), "supervisor", &c1_m.id, sp, None).unwrap();

    let c1_reads = Arc::new(Mutex::new(Vec::<String>::new()));
    let c1_r = Arc::clone(&c1_reads);
    let c1_ctx = build_courier_ctx(CourierCtxOpts {
        hc: Some(Arc::new(move |args: &[String], _| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            let term = args.get(1).cloned().unwrap_or_default();
            if cmd == "read" {
                c1_r.lock().unwrap().push(term.clone());
                let marker = codinghub_mail::constants::notification_marker("n-c1-t6x");
                let is_history = args.iter().any(|a| a == "--lines");
                let out = if is_history {
                    json!({ "text": format!("❯ 通知 {marker}\n{}", render_claude_box("")) }).to_string()
                } else {
                    render_claude_box("")
                };
                return HcResult {
                    status: 0,
                    out,
                    err: String::new(),
                    error: None,
                };
            }
            HcResult {
                status: 0,
                out: live_hc_json(&term, "claude", "idle", json!({})),
                err: String::new(),
                error: None,
            }
        })),
        now: Some(Arc::new(move || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64
                + 300_000
        })),
        ..base_courier_opts(c1_dir.path())
    });
    let _rec_out = recover_in_flight(&c1_ctx);
    let after_c1 = read_mail(c1_dir.path(), "supervisor", &c1_m.id).unwrap();
    assert_eq!(after_c1["state"], "queued");
    assert!(after_c1["notifiedAt"].as_i64().unwrap_or(0) > 0);
    assert_eq!(after_c1["notifiedTerm"], "t6x");
    assert!(
        !c1_reads.lock().unwrap().iter().any(|t| t == "t6g"),
        "C1 recovery must never read roster default pane t6g"
    );
}

// ===========================================================================
// Group 2 (投递与目标): S1-058 (fallback.log), S2-008 (placeholder/unsafe),
//                       S2-028 (notified log dedup / retryWaitMs / 6-engine pty 15s / slashProbe)
// ===========================================================================

#[test]
fn c1497_g2_fallback_log_placeholder_unsafe_and_retry_matrix() {
    const T0: i64 = 1_700_700_000_000;

    // --- S1-058: fallback.log abnormal channel trace, 0600, 5 cols, zero pollution, E1 cap ---
    // Legacy: initializer/test-stage080-fallback.mjs A1-A4, B1-B3, D2, D5, E1 (L247-592)
    let fb_dir = setup_project_with_roster(
        "M",
        &[
            ("leader", "claude", "t1xm", "nid-lead-1"),
            ("verifier", "claude", "t3vr", "nid-ver-1"),
        ],
    );
    let fb_root = fb_dir.path();
    reset_housekeeping_throttle(Some(fb_root));

    // A2: normal delivery writes 0 lines to fallback.log (file not created)
    let norm_id = enqueue_mail(
        fb_root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "verifier".into(),
            signed: "[from: leader] normal-ok".into(),
            now: Some(T0),
            ..Default::default()
        },
    )
    .unwrap()
    .id;
    let rec_norm = read_mail(fb_root, "verifier", &norm_id).unwrap();
    let ok_trail = with_channel_attempt(&rec_norm, "pty", true, "ok");
    assert!(!append_fallback_log(fb_root, "leader", "verifier", &norm_id, &ok_trail, false).unwrap());
    assert!(!fb_root.join("work/mail/fallback.log").exists());

    // D5: same-channel retry (pty fail -> pty ok) writes 0 lines
    let mut rec_same = rec_norm.clone();
    let t1 = with_channel_attempt(&rec_same, "pty", false, "send_refused");
    rec_same["fallbackTrail"] = serde_json::to_value(&t1).unwrap();
    let t2 = with_channel_attempt(&rec_same, "pty", true, "ok");
    assert!(!append_fallback_log(fb_root, "leader", "verifier", &norm_id, &t2, false).unwrap());
    assert!(!fb_root.join("work/mail/fallback.log").exists());

    // A1: claude-socket fail(env_missing) -> pty ok writes 1 line, 0600, 5 TSV columns
    let mut rec_fb = rec_norm.clone();
    let tr1 = with_channel_attempt(&rec_fb, "claude-socket", false, "env_missing");
    rec_fb["fallbackTrail"] = serde_json::to_value(&tr1).unwrap();
    let tr2 = with_channel_attempt(&rec_fb, "pty", true, "ok");
    assert!(append_fallback_log(fb_root, "leader", "verifier", &norm_id, &tr2, false).unwrap());
    let fb_path = fb_root.join("work/mail/fallback.log");
    let fb_mode = fs::metadata(&fb_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(fb_mode, 0o600, "fallback.log must be 0600");
    let fb_lines: Vec<String> = fs::read_to_string(&fb_path)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(fb_lines.len(), 1);
    let cols: Vec<&str> = fb_lines[0].split('\t').collect();
    assert_eq!(cols.len(), 5, "fallback.log must have 5 TSV columns");
    assert_eq!(cols[1], "leader");
    assert_eq!(cols[2], "verifier");
    assert_eq!(cols[3], norm_id);
    assert_eq!(cols[4], "claude-socket 失败(env_missing) → pty 成功");

    // B1: all channels fail -> dead writes 1 line ending in `→ 投递失败`
    let tr_dead = with_channel_attempt(&rec_fb, "pty", false, "send_refused");
    assert!(append_fallback_log(fb_root, "leader", "verifier", &norm_id, &tr_dead, true).unwrap());
    let fb_lines2: Vec<String> = fs::read_to_string(&fb_path)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(fb_lines2.len(), 2);
    assert!(
        fb_lines2[1].ends_with("claude-socket 失败(env_missing) → pty 失败(send_refused) → 投递失败"),
        "got: {}",
        fb_lines2[1]
    );
    // D2: mail.log must not contain "fallback"
    assert!(
        !read_mail_log_lines(fb_root, "verifier")
            .iter()
            .any(|l| l.contains("fallback"))
    );

    // E1: with_channel_attempt cap (40 alternating failures -> <= FALLBACK_TRAIL_MAX, keeps r0/r1 + last 8)
    let mut rec_cap = json!({});
    let mut capped = Vec::new();
    for i in 0..40 {
        let ch = if i % 2 == 0 { "claude-socket" } else { "pty" };
        capped = with_channel_attempt(&rec_cap, ch, false, &format!("r{i}"));
        rec_cap["fallbackTrail"] = serde_json::to_value(&capped).unwrap();
    }
    assert!(capped.len() <= FALLBACK_TRAIL_MAX);
    assert!(capped.iter().any(|e| e.reason == "r0"));
    assert!(capped.iter().any(|e| e.reason == "r1"));
    for k in 32..40 {
        assert!(
            capped.iter().any(|e| e.reason == format!("r{k}")),
            "last 8 must be retained: missing r{k}"
        );
    }

    // --- S2-008: placeholder confirmedDraft:false discarded + unsafe overlay zero keys/paste/stash ---
    // Legacy: initializer/test-stage090-s3.mjs 3b (L323-393) & 6f (L695-708)
    let s08_dir = setup_project_with_roster("M", &[("agent", "agy", "t5ag", "nid-ag-1")]);
    let s08_root = s08_dir.path();
    let l_unsafe = enqueue_mail(
        s08_root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "agent".into(),
            signed: "[from: leader] unsafe-test".into(),
            now: Some(T0),
            ..Default::default()
        },
    )
    .unwrap();
    let unsafe_keys = Arc::new(AtomicUsize::new(0));
    let unsafe_pastes = Arc::new(AtomicUsize::new(0));
    let uk_c = Arc::clone(&unsafe_keys);
    let up_c = Arc::clone(&unsafe_pastes);
    let unsafe_ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(s08_root.to_path_buf()),
        hc: Some(Arc::new(move |args: &[String], _| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            if cmd == "keys" {
                uk_c.fetch_add(1, Ordering::SeqCst);
            }
            if cmd == "send" {
                up_c.fetch_add(1, Ordering::SeqCst);
            }
            if cmd == "read" {
                // Unsafe modal overlay without input box
                return HcResult {
                    status: 0,
                    out: json!({
                        "text": "Allow tool execution?\n  1. Allow once\n  2. Deny\n",
                        "complete": true
                    })
                    .to_string(),
                    err: String::new(),
                    error: None,
                };
            }
            HcResult {
                status: 0,
                out: live_hc_json("t5ag", "agy", "idle", json!({})),
                err: String::new(),
                error: None,
            }
        })),
        now: Some(Arc::new(move || T0 + 100)),
        ..base_courier_opts(s08_root)
    });
    let _unsafe_tick = run_courier_tick(&unsafe_ctx);
    assert_eq!(unsafe_keys.load(Ordering::SeqCst), 0, "unsafe overlay: 0 keys");
    assert_eq!(unsafe_pastes.load(Ordering::SeqCst), 0, "unsafe overlay: 0 pastes");
    let after_unsafe = read_mail(s08_root, "agent", &l_unsafe.id).unwrap();
    assert_eq!(after_unsafe["state"], "queued");
    assert_eq!(after_unsafe["holdReason"], "no_input_box");
    assert!(after_unsafe["notifiedAt"].is_null());

    // 3b: truncated placeholder ("Type your message...") treated as placeholder, not restored as draft
    let ph_dir = setup_project_with_roster("M", &[("agent", "claude", "t5ag", "nid-ag-2")]);
    let ph_root = ph_dir.path();
    reset_housekeeping_throttle(Some(ph_root));
    let _l_ph = enqueue_mail(
        ph_root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "agent".into(),
            signed: "[from: leader] ph-3b".into(),
            now: Some(T0),
            ..Default::default()
        },
    )
    .unwrap();
    let ph_pasted = Arc::new(Mutex::new(Vec::<String>::new()));
    let ph_p_c = Arc::clone(&ph_pasted);
    let ph_box = Arc::new(Mutex::new("Try \"refactor utils\"".to_string()));
    let ph_box_hc = Arc::clone(&ph_box);
    let ph_box_paste = Arc::clone(&ph_box);
    let ph_submitted = Arc::new(AtomicBool::new(false));
    let ph_sub_c = Arc::clone(&ph_submitted);
    let ph_last_notify = Arc::new(Mutex::new(String::new()));
    let ph_ln_read = Arc::clone(&ph_last_notify);
    let ph_ln_paste = Arc::clone(&ph_last_notify);
    struct PhOkCh;
    impl MailChannel for PhOkCh {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta {
                name: "ph-ch",
                needs: &[],
            }
        }
        fn probe(&self, _: &ChannelContext) -> ChannelProbe {
            ChannelProbe::available()
        }
        fn deliver(&self, _: &ChannelContext) -> ChannelOutcome {
            ChannelOutcome::delivered("ph-ch", None)
        }
        fn idle(&self, _: &ChannelContext) -> Option<bool> {
            Some(true)
        }
    }
    let mut ph_reg = BTreeMap::new();
    ph_reg.insert(
        "ph-ch".into(),
        RegisteredChannel {
            channel: Arc::new(PhOkCh),
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    let ph_ctx = build_courier_ctx(CourierCtxOpts {
        hc: Some(Arc::new(move |args: &[String], _| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            if cmd == "read" {
                let text = if ph_sub_c.load(Ordering::SeqCst) {
                    format!("❯ {}\n{}", ph_ln_read.lock().unwrap(), render_claude_box(""))
                } else {
                    render_claude_box(&ph_box_hc.lock().unwrap())
                };
                return HcResult {
                    status: 0,
                    out: text,
                    err: String::new(),
                    error: None,
                };
            }
            if cmd == "keys" {
                // Placeholder text ("Try ...") cannot be erased by ctrl+u; clear_input
                // detects this as `placeholder_dropped` and discards the stash without restore.
                if args.iter().any(|a| a == "enter" || a == "Enter") {
                    ph_sub_c.store(true, Ordering::SeqCst);
                }
                return HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                };
            }
            HcResult {
                status: 0,
                out: live_hc_json("t5ag", "claude", "idle", json!({})),
                err: String::new(),
                error: None,
            }
        })),
        paste: Some(Arc::new(move |_term: &str, text: &str| {
            ph_p_c.lock().unwrap().push(text.to_string());
            *ph_box_paste.lock().unwrap() = text.to_string();
            if text.contains("〔通知") {
                *ph_ln_paste.lock().unwrap() = text.to_string();
            }
            codinghub_mail::pty_lock::PasteOutcome {
                ok: true,
                skipped: false,
                reason: None,
                error: None,
                bytes: text.len(),
                cols: 120,
                rows: 40,
            }
        })),
        channel_registry: Some(Arc::new(ph_reg)),
        mail_spec_override: Some(Arc::new(|_| {
            Some(EngineMailConfig {
                channels: vec!["ph-ch".into()],
                retry_wait_ms: 50,
                max_fail_rounds: 1,
                ..Default::default()
            })
        })),
        now: Some(Arc::new(move || T0 + 200)),
        ..base_courier_opts(ph_root)
    });
    let res_3b = manual_send(&ph_ctx, "t5ag", Some("agent"));
    assert!(res_3b.ok, "3b placeholder must still notify: {res_3b:?}");
    assert!(
        !ph_pasted
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("Try \"refactor utils\"")),
        "placeholder must be discarded, never restored: {:?}",
        ph_pasted.lock().unwrap()
    );

    // --- S2-028: first notify 1 log line / repeat 0 extra lines; retryWaitMs precedence;
    //     6 engines trailing pty 15000ms; slashProbe runs 0x if earlier channel succeeds, 1x if reached ---
    // Legacy: initializer/test-stage093.mjs S1-1/2/3 (L606-822)
    let s28_dir = setup_project_with_roster("M", &[("supervisor", "claude", "t2sp", "nid-sup-1")]);
    let s28_root = s28_dir.path();
    let m28_id = enqueue_mail(
        s28_root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] s2-028".into(),
            now: Some(T0),
            ..Default::default()
        },
    )
    .unwrap()
    .id;
    let m28 = read_mail(s28_root, "supervisor", &m28_id).unwrap();
    mark_letters_notified(
        s28_root,
        "supervisor",
        std::slice::from_ref(&m28),
        &MarkNotifiedOpts {
            notification_id: "n1",
            now_ms: T0 + 10,
            via: "pty",
            term: "t2sp",
            engine: "claude",
            queued: false,
            log_reason: None,
        },
    );
    let n1_rec = read_mail(s28_root, "supervisor", &m28_id).unwrap();
    assert_eq!(n1_rec["notificationCount"], 1);
    assert_eq!(n1_rec["notifiedAt"], T0 + 10);
    let notified_lines_1 = read_mail_log_lines(s28_root, "supervisor")
        .iter()
        .filter(|l| l.contains("\tnotified\t"))
        .count();
    assert_eq!(notified_lines_1, 1);

    mark_letters_notified(
        s28_root,
        "supervisor",
        std::slice::from_ref(&n1_rec),
        &MarkNotifiedOpts {
            notification_id: "n2",
            now_ms: T0 + 60_000,
            via: "pty",
            term: "t2sp",
            engine: "claude",
            queued: false,
            log_reason: None,
        },
    );
    let n2_rec = read_mail(s28_root, "supervisor", &m28_id).unwrap();
    assert_eq!(n2_rec["notificationCount"], 2);
    assert_eq!(n2_rec["notificationId"], "n2");
    let notified_lines_2 = read_mail_log_lines(s28_root, "supervisor")
        .iter()
        .filter(|l| l.contains("\tnotified\t"))
        .count();
    assert_eq!(
        notified_lines_2, 1,
        "repeat notify must NOT append extra notified log line"
    );

    // S1-②: resolve_engine_retry_ms precedence: default < mail_spec_override (5000) < env MAIL_RETRY_INTERVAL_MS (25)
    let ctx_spec = build_courier_ctx(CourierCtxOpts {
        mail_spec_override: Some(Arc::new(|_| {
            Some(EngineMailConfig {
                retry_wait_ms: 5_000,
                ..Default::default()
            })
        })),
        ..base_courier_opts(s28_root)
    });
    assert_eq!(resolve_engine_retry_ms(&ctx_spec, "claude"), 5_000);
    let mut env_override = HashMap::new();
    env_override.insert("MAIL_RETRY_INTERVAL_MS".into(), "25".into());
    let ctx_env = build_courier_ctx(CourierCtxOpts {
        mail_spec_override: Some(Arc::new(|_| {
            Some(EngineMailConfig {
                retry_wait_ms: 5_000,
                ..Default::default()
            })
        })),
        env: Some(env_override),
        ..base_courier_opts(s28_root)
    });
    assert_eq!(resolve_engine_retry_ms(&ctx_env, "claude"), 25);

    // S1-③: all 6 engines end channels with "pty" and have pty.ackTimeoutMs == 15000
    let engines_json = repo_root_c1497().join("scripts/engines.json");
    let mail_map = load_raw_engines_mail_map(Some(&engines_json)).unwrap();
    for eng in ["claude", "codex", "agy", "pi", "omp", "opencode"] {
        let cfg = mail_map
            .get(eng)
            .unwrap_or_else(|| panic!("missing engine {eng} in engines.json"));
        assert_eq!(
            cfg.channels.last().map(String::as_str),
            Some("pty"),
            "{eng} must end with pty"
        );
        assert_eq!(
            cfg.param_u64("pty", "ackTimeoutMs", 0),
            15_000,
            "{eng} pty.ackTimeoutMs must be 15000"
        );
    }

    // S1-③: slashProbe runs 0x when earlier channel succeeds, 1x when fallback channel needs slashProbe
    struct StaticCh {
        name: &'static str,
        needs: &'static [&'static str],
        ok: bool,
    }
    impl MailChannel for StaticCh {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta {
                name: self.name,
                needs: self.needs,
            }
        }
        fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
            ChannelProbe::available()
        }
        fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
            if self.ok {
                ChannelOutcome::delivered(self.name, None)
            } else {
                ChannelOutcome::failed(self.name, "fail")
            }
        }
        fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
            None
        }
    }
    let run_slash_case = |first_ok: bool| -> usize {
        let mut reg = BTreeMap::new();
        reg.insert(
            "first".into(),
            RegisteredChannel {
                channel: Arc::new(StaticCh {
                    name: "first",
                    needs: &[],
                    ok: first_ok,
                }),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        reg.insert(
            "second".into(),
            RegisteredChannel {
                channel: Arc::new(StaticCh {
                    name: "second",
                    needs: &["slashProbe"],
                    ok: true,
                }),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        let cfg = EngineMailConfig {
            channels: vec!["first".into(), "second".into()],
            slash_probe: true,
            ..Default::default()
        };
        let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hi");
        ctx.seat = Some("supervisor".into());
        ctx.terminal = Some("t2sp".into());
        let slash_calls = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&slash_calls);
        let mut lock_ok = || Ok(());
        let mut unlock_ok = || Ok(());
        let mut slash_fn = move |_: &ChannelContext, _: &EngineMailConfig| {
            sc.fetch_add(1, Ordering::SeqCst);
            SlashProbeResult {
                skipped: false,
                ok: true,
                menu_detected: true,
                restored: true,
                reason: None,
            }
        };
        let mut hooks = UnifiedLockHooks {
            lock: &mut lock_ok,
            unlock: &mut unlock_ok,
            read_screen: None,
            is_circuit_open: None,
            slash_probe: Some(&mut slash_fn),
            wait_receipt: None,
            sleep_fn: None,
        };
        let r = deliver_with_unified_lock(&ctx, &cfg, &reg, &[], &mut hooks);
        assert_eq!(r.outcome, "queued");
        slash_calls.load(Ordering::SeqCst)
    };
    assert_eq!(run_slash_case(true), 0, "slashProbe must not run if earlier channel succeeds");
    assert_eq!(run_slash_case(false), 1, "slashProbe must run once when fallback channel is reached");
}

// ===========================================================================
// Group 2 (投递与目标): S1-071 (circuit breaker matrix), S1-098 (write cap & 2-strike keys),
//                       S2-114 (lock contention / unified lock no blind PTY fallback)
// ===========================================================================

#[test]
fn c1497_g2_circuit_breaker_write_timeout_and_lock_guard() {
    const T0: i64 = 1_700_820_000_000;

    // --- S1-098: SERVER_MAIL_HC_WRITE_TIMEOUT_MS == 15_000, keys vs read/get/label caps, 2-strike keys breaker ---
    // Legacy: initializer/test-stage083-s9.mjs Tests 0, 1, 3, 4, 5 (L172-492)
    assert_eq!(SERVER_MAIL_HC_WRITE_TIMEOUT_MS, 15_000);
    let dir = setup_project_with_roster(
        "M",
        &[
            ("leader", "claude", "t1xm", "nid-lead-1"),
            ("supervisor", "claude", "t-kbad", "nid-sup-1"),
        ],
    );
    let root = dir.path();
    reset_terminal_circuit_breakers(Some(root));
    let seen_timeouts = Arc::new(Mutex::new(Vec::<(String, u64)>::new()));
    let st_c = Arc::clone(&seen_timeouts);
    let clock = Arc::new(AtomicI64::new(T0));
    let clock_c = Arc::clone(&clock);
    let breaker = Arc::new(Mutex::new(TerminalBreakerStore::default()));

    let make_id_ctx = |hc_timeout: Option<u64>, hc_write: Option<u64>, timeout_keys: bool| {
        let st_c = Arc::clone(&st_c);
        let clock_c = Arc::clone(&clock_c);
        IdentityCtx {
            root: Some(root.to_path_buf()),
            breaker: Some(Arc::clone(&breaker)),
            now: Some(Arc::new(move || clock_c.load(Ordering::SeqCst))),
            hc: Some(Arc::new(move |args: &[String], eff_ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("").to_string();
                st_c.lock().unwrap().push((cmd.clone(), eff_ms));
                if timeout_keys && cmd == "keys" {
                    return HcResult {
                        status: 124,
                        out: String::new(),
                        err: "hc_timeout".into(),
                        error: Some("hc_timeout".into()),
                    };
                }
                HcResult {
                    status: 0,
                    out: live_hc_json("t-kbad", "claude", "idle", json!({})),
                    err: String::new(),
                    error: None,
                }
            })),
            hc_timeout_ms: hc_timeout,
            hc_write_timeout_ms: hc_write,
            log: None,
            get_seat_state: Arc::new(|_| None),
            rotating_state_safe: Arc::new(rotating_state_lookup),
            is_member_paused: Arc::new(|_, _| false),
            read_screen_pair: Arc::new(|_, _, _| ScreenPair {
                error: None,
                plain: String::new(),
                ansi: None,
                rec: ScreenRec {
                    state: "ready".into(),
                    draft_text: String::new(),
                    typed: false,
                    mode: "plain".into(),
                },
                why: None,
            }),
            env: HashMap::new(),
        }
    };

    // Test 1 & 3: with hc_timeout_ms=2000 & hc_write_timeout_ms=None, keys gets 15000 while read/get/label cap at 2000
    let id_ctx = make_id_ctx(Some(2_000), None, false);
    run_hc_async(&id_ctx, &["read".into(), "t-kbad".into()], 15_000);
    run_hc_async(&id_ctx, &["get".into(), "t-kbad".into()], 15_000);
    run_hc_async(&id_ctx, &["label".into(), "t-kbad".into(), "k=v".into()], 15_000);
    run_hc_async(&id_ctx, &["keys".into(), "t-kbad".into(), "enter".into()], 20_000);
    {
        let log = seen_timeouts.lock().unwrap();
        assert_eq!(log[0], ("read".into(), 2_000));
        assert_eq!(log[1], ("get".into(), 2_000));
        assert_eq!(log[2], ("label".into(), 2_000));
        assert_eq!(log[3], ("keys".into(), 15_000));
    }
    // Explicit hc_write_timeout_ms=5000 overrides default 15000 for keys
    let id_ctx_5k = make_id_ctx(Some(2_000), Some(5_000), false);
    run_hc_async(&id_ctx_5k, &["keys".into(), "t-kbad".into(), "enter".into()], 20_000);
    assert_eq!(seen_timeouts.lock().unwrap().last().unwrap(), &("keys".into(), 5_000));

    // Test 4: CLI ctx without hc_timeout_ms keeps caller-supplied 15000
    let id_ctx_cli = make_id_ctx(None, None, false);
    run_hc_async(&id_ctx_cli, &["keys".into(), "t-kbad".into(), "enter".into()], 15_000);
    assert_eq!(seen_timeouts.lock().unwrap().last().unwrap(), &("keys".into(), 15_000));

    // Test 5: 2 keys timeouts trip breaker -> 3rd call short-circuits with circuit_open=true
    let id_ctx_hang = make_id_ctx(Some(2_000), Some(150), true);
    let k1 = run_hc_async(&id_ctx_hang, &["keys".into(), "t-kbad".into(), "enter".into()], 5_000);
    assert!(k1.timed_out && !is_terminal_circuit_open(&id_ctx_hang, "t-kbad"));
    assert_eq!(get_terminal_circuit_state(&id_ctx_hang, "t-kbad").unwrap().failures, 1);
    let k2 = run_hc_async(&id_ctx_hang, &["keys".into(), "t-kbad".into(), "enter".into()], 5_000);
    assert!(k2.timed_out && is_terminal_circuit_open(&id_ctx_hang, "t-kbad"));
    assert_eq!(get_terminal_circuit_state(&id_ctx_hang, "t-kbad").unwrap().failures, 2);
    let before_k3 = seen_timeouts.lock().unwrap().len();
    let k3 = run_hc_async(&id_ctx_hang, &["keys".into(), "t-kbad".into(), "enter".into()], 5_000);
    assert!(k3.circuit_open);
    assert_eq!(k3.result.error.as_deref(), Some("circuit_open"));
    assert_eq!(seen_timeouts.lock().unwrap().len(), before_k3, "3rd call must short-circuit");

    // --- S1-071: B3 alias keyed by terminal address (not seat name) + manual_send circuit_open +
    //     B4/B5 seat moves from tripped t-old -> healthy t-new succeeds immediately ---
    // Legacy: initializer/test-stage082-g6.mjs B3-B5 (L600-948)
    assert!(is_terminal_circuit_open(&id_ctx_hang, "t-kbad"));
    assert!(
        !is_terminal_circuit_open(&id_ctx_hang, "supervisor"),
        "breaker must be keyed by terminal address, NOT seat name"
    );
    // Prune after cooldown
    clock.fetch_add(HC_CIRCUIT_COOLDOWN_MS as i64 + 10, Ordering::SeqCst);
    prune_expired_breakers(&id_ctx_hang, true);
    assert!(get_terminal_circuit_state(&id_ctx_hang, "t-kbad").is_none());

    // B4/B5: move seat from tripped t-old to healthy t-new
    let b4_dir = setup_project_with_roster(
        "M",
        &[
            ("leader", "claude", "t1xm", "nid-lead-1"),
            ("supervisor", "claude", "t-old", "nid-sup-1"),
        ],
    );
    let b4_root = b4_dir.path();
    reset_housekeeping_throttle(Some(b4_root));
    let b4_breaker = Arc::new(Mutex::new(TerminalBreakerStore::default()));
    let b4_clock = Arc::new(AtomicI64::new(T0));
    let b4_clock_c = Arc::clone(&b4_clock);
    let b4_hc_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let b4_calls_c = Arc::clone(&b4_hc_calls);

    let b4_ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(b4_root.to_path_buf()),
        hc: Some(Arc::new(move |args: &[String], _| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            let term = args.get(1).cloned().unwrap_or_default();
            b4_calls_c.lock().unwrap().push(format!("{cmd}:{term}"));
            if term == "t-old" && cmd == "read" {
                return HcResult {
                    status: 124,
                    out: String::new(),
                    err: "hc_timeout".into(),
                    error: Some("hc_timeout".into()),
                };
            }
            if cmd == "read" {
                return HcResult {
                    status: 0,
                    out: json!({ "text": render_claude_box(""), "complete": true }).to_string(),
                    err: String::new(),
                    error: None,
                };
            }
            HcResult {
                status: 0,
                out: live_hc_json(&term, "claude", "idle", json!({})),
                err: String::new(),
                error: None,
            }
        })),
        breaker: Some(Arc::clone(&b4_breaker)),
        now: Some(Arc::new(move || b4_clock_c.load(Ordering::SeqCst))),
        ..base_courier_opts(b4_root)
    });
    // Trip t-old via 2 read timeouts
    let b4_id_ctx = b4_ctx.identity_ctx();
    let _ = run_hc_async(&b4_id_ctx, &["read".into(), "t-old".into()], 2_000);
    let _ = run_hc_async(&b4_id_ctx, &["read".into(), "t-old".into()], 2_000);
    assert!(is_terminal_circuit_open(&b4_id_ctx, "t-old"));

    // manual_send on tripped t-old -> circuit_open with 0 extra reads
    enqueue_mail(
        b4_root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] b4-msg".into(),
            now: Some(T0),
            ..Default::default()
        },
    )
    .unwrap();
    let calls_before_ms = b4_hc_calls.lock().unwrap().len();
    let ms_open = manual_send(&b4_ctx, "t-old", Some("supervisor"));
    assert!(!ms_open.ok);
    assert_eq!(ms_open.state.as_deref(), Some("circuit_open"));
    assert_eq!(b4_hc_calls.lock().unwrap().len(), calls_before_ms);

    // Move supervisor in roster from t-old -> t-new -> tick succeeds immediately on t-new!
    fs::write(
        b4_root.join("ledger/roster.md"),
        "# Roster\nmode: M\n\n| 职位 | Agent | 类型 | hc终端 | 原生ID | 状态 | 备注 |\n|---|---|---|---|---|---|---|\n| leader | claude | cli | t1xm | nid-lead-1 | active | - |\n| supervisor | claude | cli | t-new | nid-sup-2 | active | - |\n",
    )
    .unwrap();
    let mut b4_reg = BTreeMap::new();
    struct OkCh;
    impl MailChannel for OkCh {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta { name: "ok-ch", needs: &[] }
        }
        fn probe(&self, _: &ChannelContext) -> ChannelProbe {
            ChannelProbe::available()
        }
        fn deliver(&self, _: &ChannelContext) -> ChannelOutcome {
            ChannelOutcome::delivered("ok-ch", None)
        }
        fn idle(&self, _: &ChannelContext) -> Option<bool> {
            Some(true)
        }
    }
    b4_reg.insert(
        "ok-ch".into(),
        RegisteredChannel {
            channel: Arc::new(OkCh),
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    let b4_ctx_new = build_courier_ctx(CourierCtxOpts {
        hc: b4_ctx.hc.clone(),
        breaker: Some(Arc::clone(&b4_breaker)),
        now: b4_ctx.now.clone(),
        channel_registry: Some(Arc::new(b4_reg)),
        mail_spec_override: Some(Arc::new(|_| {
            Some(EngineMailConfig {
                channels: vec!["ok-ch".into()],
                retry_wait_ms: 50,
                max_fail_rounds: 1,
                ..Default::default()
            })
        })),
        ..base_courier_opts(b4_root)
    });
    b4_clock.fetch_add(1_000, Ordering::SeqCst);
    let tick_new = run_courier_tick(&b4_ctx_new);
    assert_eq!(tick_new.roles[0].outcome, "notified");
    assert!(is_terminal_circuit_open(&b4_id_ctx, "t-old"), "t-old stays open inside 5m");

    // --- S2-114: unified lock contention holds letter in queue with zero PTY/socket writes ---
    // Legacy: initializer/test-stage126.mjs AT1-3b (L632-735)
    // Note: in Rust's unified-lock architecture (`steps/dispatch.rs:581`), lock is acquired ONCE
    // per round (never released between claude-socket -> pty); external lock hold aborts with 0 writes.
    let s114_dir = setup_project_with_roster("M", &[("supervisor", "claude", "t2sp", "nid-sup-1")]);
    let s114_root = s114_dir.path();
    let t_lock = codinghub_mail::constants::now_epoch_ms();
    let m114 = enqueue_mail(
        s114_root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] s2-114".into(),
            now: Some(t_lock),
            ..Default::default()
        },
    )
    .unwrap();
    // Hold a fresh deliver lock (using wall-clock now so TTL is fresh) so courier cannot acquire it
    let held = acquire_deliver_lock(s114_root, "supervisor", t_lock, std::process::id(), &Default::default());
    assert!(held.ok);
    let pty_writes = Arc::new(AtomicUsize::new(0));
    let pw_c = Arc::clone(&pty_writes);
    let s114_ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(s114_root.to_path_buf()),
        hc: Some(Arc::new(move |args: &[String], _| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            if matches!(cmd, "send" | "keys") {
                pw_c.fetch_add(1, Ordering::SeqCst);
            }
            if cmd == "read" {
                return HcResult {
                    status: 0,
                    out: render_claude_box(""),
                    err: String::new(),
                    error: None,
                };
            }
            HcResult {
                status: 0,
                out: live_hc_json("t2sp", "claude", "idle", json!({})),
                err: String::new(),
                error: None,
            }
        })),
        now: Some(Arc::new(move || t_lock + 100)),
        ..base_courier_opts(s114_root)
    });
    let tick_locked = run_courier_tick(&s114_ctx);
    assert_eq!(pty_writes.load(Ordering::SeqCst), 0, "must never write PTY when lock busy");
    assert_eq!(tick_locked.roles[0].outcome, "held");
    assert_eq!(
        read_mail(s114_root, "supervisor", &m114.id).unwrap()["state"],
        "queued"
    );
    let rel = release_deliver_lock(
        s114_root,
        "supervisor",
        std::process::id(),
        held.token.as_deref(),
        150,
    );
    assert!(rel.released);
    assert!(read_deliver_lock(s114_root, "supervisor").is_none());
}

// ===========================================================================
// Group 3 (锁): S2-110, S2-113, S2-115 (real multi-process race, SIGKILL, zero sidecars)
// ===========================================================================

#[test]
fn c1497_g3_lock_worker_helper() {
    let Ok(mode) = std::env::var("CODINGHUB_C1497_LOCK_WORKER") else {
        return;
    };
    let root = PathBuf::from(std::env::var("CODINGHUB_C1497_ROOT").unwrap());
    let role = std::env::var("CODINGHUB_C1497_ROLE").unwrap();
    match mode.as_str() {
        "enqueue" => {
            let idx = std::env::var("CODINGHUB_C1497_IDX").unwrap();
            let go = PathBuf::from(std::env::var("CODINGHUB_C1497_GO").unwrap());
            while !go.exists() {
                thread::sleep(Duration::from_millis(2));
            }
            let r = enqueue_mail(
                &root,
                &EnqueueMailRequest {
                    from: format!("p{idx}"),
                    to: role,
                    signed: format!("[from: p{idx}] concurrent body {idx}"),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(!r.deduped);
        }
        "race" => {
            let ready_file = PathBuf::from(std::env::var("CODINGHUB_C1497_READY").unwrap());
            let go = PathBuf::from(std::env::var("CODINGHUB_C1497_GO").unwrap());
            let result_file = PathBuf::from(std::env::var("CODINGHUB_C1497_OUT").unwrap());
            let now_ms: i64 = std::env::var("CODINGHUB_C1497_NOW").unwrap().parse().unwrap();
            let pid = std::process::id();
            fs::write(&ready_file, pid.to_string()).unwrap();
            while !go.exists() {
                thread::sleep(Duration::from_millis(2));
            }
            let got = acquire_deliver_lock(&root, &role, now_ms, pid, &Default::default());
            if got.ok {
                let tok = got.token.clone().unwrap();
                // Hold briefly so losers can try wrong-token attacks, then renew and release
                thread::sleep(Duration::from_millis(60));
                let mut st = RenewState {
                    last_renew_ms: now_ms,
                    token: Some(tok.clone()),
                };
                let fake_hc = codinghub_mail::pty_lock::RealHcRunner;
                let renewed = renew_locks(
                    &fake_hc,
                    &root,
                    &role,
                    &mut st,
                    None,
                    None,
                    now_ms + 35_000,
                    pid,
                );
                let after_at = read_deliver_lock(&root, &role).map(|r| r.at).unwrap_or(0);
                let rel = release_deliver_lock(&root, &role, pid, Some(&tok), 500);
                fs::write(
                    &result_file,
                    json!({
                        "kind": "winner",
                        "stole": got.stole,
                        "token": tok,
                        "renewed": renewed,
                        "afterAt": after_at,
                        "released": rel.released,
                    })
                    .to_string(),
                )
                .unwrap();
            } else {
                // Attempt wrong-token release; must NOT clobber winner
                let wrong = release_deliver_lock(&root, &role, pid, Some("wrong-token-attacker"), 200);
                let snap = read_deliver_lock(&root, &role).map(|r| (r.pid, r.token));
                fs::write(
                    &result_file,
                    json!({
                        "kind": "loser",
                        "error": got.error,
                        "wrongReleased": wrong.released,
                        "snapPid": snap.as_ref().map(|s| s.0),
                        "snapTok": snap.and_then(|s| s.1),
                    })
                    .to_string(),
                )
                .unwrap();
            }
        }
        "hold_sigkill" => {
            let ready_file = PathBuf::from(std::env::var("CODINGHUB_C1497_READY").unwrap());
            let lock_file = deliver_lock_path(&root, &role);
            let _ = with_deliver_lock_mutex_sync(&lock_file, 2_000, || {
                fs::write(&ready_file, std::process::id().to_string()).unwrap();
                thread::sleep(Duration::from_secs(30));
            });
        }
        "hold_slow" => {
            let ready_file = PathBuf::from(std::env::var("CODINGHUB_C1497_READY").unwrap());
            let marker_file = PathBuf::from(std::env::var("CODINGHUB_C1497_MARKER").unwrap());
            let hold_ms: u64 = std::env::var("CODINGHUB_C1497_HOLD_MS").unwrap().parse().unwrap();
            let lock_file = deliver_lock_path(&root, &role);
            let _ = with_deliver_lock_mutex_sync(&lock_file, 2_000, || {
                fs::write(&ready_file, "locked").unwrap();
                thread::sleep(Duration::from_millis(hold_ms));
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis();
                fs::write(&marker_file, format!("STILL_HOLDING {ts}")).unwrap();
            });
        }
        other => panic!("unknown worker mode: {other}"),
    }
}

#[test]
fn c1497_g3_multiprocess_deliver_lock_race_sigkill_and_sidecars() {
    let exe = std::env::current_exe().unwrap();
    let dir = setup_project_with_roster("M", &[("supervisor", "claude", "t2sp", "nid-sup-1")]);
    let root = dir.path();
    let role = "supervisor";
    let lock_file = deliver_lock_path(root, role);
    let mb_dir = lock_file.parent().unwrap();
    fs::create_dir_all(mb_dir).unwrap();

    // --- S2-115: critical section has ONLY .deliver.lock.db (0 bytes, zero sidecars) ---
    // Legacy: initializer/test-stage127.mjs AT1-1 (L382-424)
    let entries_during = with_deliver_lock_mutex_sync(&lock_file, 1_000, || {
        let mut names: Vec<String> = fs::read_dir(mb_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        let db_len = fs::metadata(mb_dir.join(".deliver.lock.db")).unwrap().len();
        (names, db_len)
    })
    .unwrap();
    assert_eq!(entries_during.0, vec![".deliver.lock.db".to_string()]);
    assert_eq!(entries_during.1, 0, ".deliver.lock.db must be 0 bytes with zero sidecars");

    // --- S2-110: 6 real processes x 3 rounds racing expired lock -> 1 winner, 5 losers, no clobber ---
    // Legacy: initializer/test-stage125.mjs AT1-1 (L354-416)
    let mut winner_tokens = BTreeSet::new();
    for round in 0..3 {
        let now_ms: i64 = 1_700_900_000_000 + round * 100_000;
        // Seed expired sentinel
        fs::write(
            &lock_file,
            json!({
                "pid": 999_999,
                "owner": "courier",
                "token": "old-dead-token",
                "at": now_ms - 180_000
            })
            .to_string(),
        )
        .unwrap();
        let round_dir = root.join(format!("race-r{round}"));
        fs::create_dir_all(&round_dir).unwrap();
        let go_file = round_dir.join("go");
        let mut children = Vec::new();
        for p in 0..6 {
            let ready = round_dir.join(format!("ready-{p}"));
            let out = round_dir.join(format!("out-{p}.json"));
            let child = Command::new(&exe)
                .args(["--exact", "c1497_g3_lock_worker_helper", "--nocapture"])
                .env("CODINGHUB_C1497_LOCK_WORKER", "race")
                .env("CODINGHUB_C1497_ROOT", root)
                .env("CODINGHUB_C1497_ROLE", role)
                .env("CODINGHUB_C1497_READY", &ready)
                .env("CODINGHUB_C1497_GO", &go_file)
                .env("CODINGHUB_C1497_OUT", &out)
                .env("CODINGHUB_C1497_NOW", now_ms.to_string())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            children.push((child, ready, out));
        }
        // Wait for all 6 ready
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if children.iter().all(|(_, r, _)| r.exists()) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(children.iter().all(|(_, r, _)| r.exists()), "all 6 race workers must be ready");
        fs::write(&go_file, "go").unwrap();
        let mut winners = 0usize;
        let mut losers = 0usize;
        for (child, _, out) in children {
            let res = child.wait_with_output().unwrap();
            assert!(
                res.status.success(),
                "race worker failed: {}",
                String::from_utf8_lossy(&res.stderr)
            );
            let v: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
            if v["kind"] == "winner" {
                winners += 1;
                assert_eq!(v["stole"], true);
                assert_eq!(v["renewed"], true);
                assert!(v["afterAt"].as_i64().unwrap() > now_ms);
                assert_eq!(v["released"], true);
                winner_tokens.insert(v["token"].as_str().unwrap().to_string());
            } else {
                losers += 1;
                let err = v["error"].as_str().unwrap_or("");
                assert!(
                    err == "lock_busy" || err == "lock_steal_raced",
                    "unexpected loser error: {err}"
                );
                assert_eq!(v["wrongReleased"], false);
                assert_ne!(v["snapTok"].as_str(), Some("wrong-token-attacker"));
            }
        }
        assert_eq!(winners, 1, "round {round}: exactly 1 winner");
        assert_eq!(losers, 5, "round {round}: exactly 5 losers");
        assert!(read_deliver_lock(root, role).is_none(), "clean after release");
    }
    assert_eq!(winner_tokens.len(), 3, "unique winner token per round");

    // --- S2-113 & S2-115: independent holder SIGKILL releases kernel flock in < 500ms, zero sidecars ---
    // Legacy: initializer/test-stage126.mjs AT1-1 (L429-474), initializer/test-stage127.mjs AT1-1 (L426-454)
    let ready_kill = root.join("ready-kill");
    let mut holder = Command::new(&exe)
        .args(["--exact", "c1497_g3_lock_worker_helper", "--nocapture"])
        .env("CODINGHUB_C1497_LOCK_WORKER", "hold_sigkill")
        .env("CODINGHUB_C1497_ROOT", root)
        .env("CODINGHUB_C1497_ROLE", role)
        .env("CODINGHUB_C1497_READY", &ready_kill)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !ready_kill.exists() {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(ready_kill.exists(), "sigkill holder must acquire flock");

    // While held: acquire (200ms) and release (60ms) both return lock_mutex_timeout
    let acq_to = acquire_deliver_lock(
        root,
        role,
        1_700_950_000_000,
        std::process::id(),
        &AcquireDeliverOpts { mutex_timeout_ms: 120 },
    );
    assert!(!acq_to.ok && acq_to.error.as_deref() == Some("lock_mutex_timeout"));
    let rel_to = release_deliver_lock(root, role, std::process::id(), Some("any-tok"), 60);
    assert!(!rel_to.released && rel_to.error.as_deref() == Some("lock_mutex_timeout"));

    // SIGKILL holder -> re-acquire succeeds in < 500ms
    holder.kill().unwrap();
    let _ = holder.wait();
    let t_start = Instant::now();
    let acq_after = acquire_deliver_lock(
        root,
        role,
        1_700_950_000_100,
        std::process::id(),
        &AcquireDeliverOpts { mutex_timeout_ms: 1_000 },
    );
    let elapsed = t_start.elapsed();
    assert!(acq_after.ok, "must acquire immediately after SIGKILL: {acq_after:?}");
    assert!(elapsed < Duration::from_millis(500), "SIGKILL release took {elapsed:?}");
    let rel_ok = release_deliver_lock(
        root,
        role,
        std::process::id(),
        acq_after.token.as_deref(),
        500,
    );
    assert!(rel_ok.released);
    let mut final_entries: Vec<String> = fs::read_dir(mb_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    final_entries.sort();
    assert_eq!(final_entries, vec![".deliver.lock.db".to_string()]);
    assert_eq!(fs::metadata(mb_dir.join(".deliver.lock.db")).unwrap().len(), 0);
    assert!(!mb_dir.join(DELIVER_LOCK_FILENAME).exists());

    // --- S2-113 AT1-2 slow holder: short timeout fails, 3 waiters -> 1 winner after holder exits ---
    // Legacy: initializer/test-stage126.mjs AT1-2 (L480-524)
    let ready_slow = root.join("ready-slow");
    let marker_slow = root.join("marker-slow");
    let mut slow_holder = Command::new(&exe)
        .args(["--exact", "c1497_g3_lock_worker_helper", "--nocapture"])
        .env("CODINGHUB_C1497_LOCK_WORKER", "hold_slow")
        .env("CODINGHUB_C1497_ROOT", root)
        .env("CODINGHUB_C1497_ROLE", role)
        .env("CODINGHUB_C1497_READY", &ready_slow)
        .env("CODINGHUB_C1497_MARKER", &marker_slow)
        .env("CODINGHUB_C1497_HOLD_MS", "350")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !ready_slow.exists() {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(ready_slow.exists());
    let short_res = acquire_deliver_lock(
        root,
        role,
        1_700_960_000_000,
        std::process::id(),
        &AcquireDeliverOpts { mutex_timeout_ms: 80 },
    );
    assert_eq!(short_res.error.as_deref(), Some("lock_mutex_timeout"));

    let mut waiters = Vec::new();
    for _i in 0..3u32 {
        let r_c = root.to_path_buf();
        waiters.push(thread::spawn(move || {
            let res = acquire_deliver_lock(
                &r_c,
                role,
                1_700_960_000_500,
                std::process::id(),
                &AcquireDeliverOpts { mutex_timeout_ms: 4_000 },
            );
            let done_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis();
            (res, done_ms)
        }));
    }
    let _ = slow_holder.wait();
    let marker_ts: u128 = fs::read_to_string(&marker_slow)
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut slow_winners = 0usize;
    let mut slow_losers = 0usize;
    for h in waiters {
        let (res, done_ms) = h.join().unwrap();
        if res.ok {
            slow_winners += 1;
            assert!(done_ms >= marker_ts, "winner must acquire after slow holder finished");
            let _ = release_deliver_lock(root, role, 0, res.token.as_deref(), 500);
        } else {
            slow_losers += 1;
            assert_eq!(res.error.as_deref(), Some("lock_busy"));
        }
    }
    assert_eq!((slow_winners, slow_losers), (1, 2));
}

// ===========================================================================
// Group 4 (通道): S1-109, S1-110 (claude-socket pid precedence, wrapper child,
//                 regular file skip, environ fallback, guards, XDG, PTY fallback + 5-col log)
// ===========================================================================

#[test]
fn c1497_g4_claude_socket_pid_precedence_guards_xdg_and_pty_fallback() {
    // Legacy: initializer/test-stage084-s6.mjs A1-A3, B1-B2, C1-C2 (L249-433)
    let tmp = TempDir::new().unwrap();
    let proc_root = tmp.path().join("proc");
    let cc_socks = tmp.path().join("cc-socks");
    fs::create_dir_all(&proc_root).unwrap();
    fs::create_dir_all(&cc_socks).unwrap();
    let empty_env = BTreeMap::new();

    // A1 (L251-267): cc-socks/<fgPid>.sock takes precedence over /proc/<pid>/environ
    let pid_sock = cc_socks.join("3000.sock");
    let env_sock = tmp.path().join("env-3000.sock");
    let (pid_rx, pid_conns, pid_stop, pid_srv) = spawn_unix_collector(pid_sock.clone());
    let (_env_rx, env_conns, env_stop, env_srv) = spawn_unix_collector(env_sock.clone());
    make_fake_proc_entry(
        &proc_root,
        3000,
        1,
        "claude",
        "claude",
        Some(&format!("{CLAUDE_SOCKET_ENV}={}\0", env_sock.display())),
    );
    let info_a1 = ProcTerminalInfo {
        state: "live".into(),
        pid: Some(3001),
        fg_pid: Some(3000),
        ..Default::default()
    };
    let opts_a1 = ProcSocketOpts {
        proc_root: proc_root.clone(),
        cc_socks_dir: Some(cc_socks.clone()),
        timeout_ms: 1_000,
        ..Default::default()
    };
    let r_a1 = claude_socket_send_via_proc(&info_a1, "pid 优先正文", &opts_a1, &empty_env);
    pid_stop.store(true, Ordering::Relaxed);
    env_stop.store(true, Ordering::Relaxed);
    pid_srv.join().unwrap();
    env_srv.join().unwrap();
    assert!(r_a1.ok, "A1 failed: {r_a1:?}");
    assert_eq!(pid_conns.load(Ordering::SeqCst), 1);
    assert_eq!(env_conns.load(Ordering::SeqCst), 0);
    let parsed_a1: Value = serde_json::from_str(&pid_rx.lock().unwrap()[0]).unwrap();
    assert_eq!(parsed_a1, json!({"type": "user", "message": {"role": "user", "content": "pid 优先正文"}}));

    // A2 (L269-283): wrapper shell child process hits cc-socks/<childPid>.sock
    let child_sock = cc_socks.join("4101.sock");
    let (c_rx, c_conns, c_stop, c_srv) = spawn_unix_collector(child_sock);
    make_fake_proc_entry(&proc_root, 4000, 1, "herdr", "herdr-core", None);
    make_fake_proc_entry(&proc_root, 4100, 1, "bash", "bash -lc claude", None);
    make_fake_proc_entry(&proc_root, 4101, 4100, "claude", "claude", None);
    let info_a2 = ProcTerminalInfo {
        state: "live".into(),
        pid: Some(4000),
        fg_pid: Some(4100),
        ..Default::default()
    };
    let r_a2 = claude_socket_send_via_proc(&info_a2, "子进程 socket", &opts_a1, &empty_env);
    c_stop.store(true, Ordering::Relaxed);
    c_srv.join().unwrap();
    assert!(r_a2.ok, "A2 failed: {r_a2:?}");
    assert_eq!(c_conns.load(Ordering::SeqCst), 1);
    let parsed_a2: Value = serde_json::from_str(&c_rx.lock().unwrap()[0]).unwrap();
    assert_eq!(parsed_a2["message"]["content"], "子进程 socket");

    // A3 (L285-300): regular file at cc-socks/5000.sock skipped -> falls back to environ
    let fake_regular = cc_socks.join("5000.sock");
    fs::write(&fake_regular, "not a socket\n").unwrap();
    let env_sock_5 = tmp.path().join("env-5000.sock");
    let (e5_rx, e5_conns, e5_stop, e5_srv) = spawn_unix_collector(env_sock_5.clone());
    make_fake_proc_entry(
        &proc_root,
        5000,
        1,
        "claude",
        "claude",
        Some(&format!("{CLAUDE_SOCKET_ENV}={}\0", env_sock_5.display())),
    );
    let info_a3 = ProcTerminalInfo {
        state: "live".into(),
        pid: Some(5001),
        fg_pid: Some(5000),
        ..Default::default()
    };
    let r_a3 = claude_socket_send_via_proc(&info_a3, "regular-file-skip", &opts_a1, &empty_env);
    e5_stop.store(true, Ordering::Relaxed);
    e5_srv.join().unwrap();
    assert!(r_a3.ok, "A3 failed: {r_a3:?}");
    assert_eq!(e5_conns.load(Ordering::SeqCst), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&e5_rx.lock().unwrap()[0]).unwrap()["message"]["content"],
        "regular-file-skip"
    );

    // B1 (L305-318): no cc-socks/<pid>.sock -> falls back to /proc/<pid>/environ
    let env_sock_6 = tmp.path().join("env-6000.sock");
    let (e6_rx, e6_conns, e6_stop, e6_srv) = spawn_unix_collector(env_sock_6.clone());
    make_fake_proc_entry(
        &proc_root,
        6000,
        1,
        "claude",
        "claude",
        Some(&format!("{CLAUDE_SOCKET_ENV}={}\0", env_sock_6.display())),
    );
    let info_b1 = ProcTerminalInfo {
        state: "live".into(),
        pid: Some(6001),
        fg_pid: Some(6000),
        ..Default::default()
    };
    let r_b1 = claude_socket_send_via_proc(&info_b1, "environ 兜底", &opts_a1, &empty_env);
    e6_stop.store(true, Ordering::Relaxed);
    e6_srv.join().unwrap();
    assert!(r_b1.ok && e6_conns.load(Ordering::SeqCst) == 1);
    assert_eq!(
        serde_json::from_str::<Value>(&e6_rx.lock().unwrap()[0]).unwrap()["message"]["content"],
        "environ 兜底"
    );

    // C1 (L360-408): isolation guards (test_disabled, mock_hc_env, invalid_pid_root) -> 0 connections
    let guard_sock = cc_socks.join("7000.sock");
    let (_, g_conns, g_stop, g_srv) = spawn_unix_collector(guard_sock);
    make_fake_proc_entry(&proc_root, 7000, 1, "claude", "claude", None);
    let info_g = ProcTerminalInfo {
        state: "live".into(),
        pid: Some(7001),
        fg_pid: Some(7000),
        ..Default::default()
    };
    let mut env_dis = BTreeMap::new();
    env_dis.insert(CLAUDE_SOCKET_DISABLE_ENV.into(), "1".into());
    let rg1 = claude_socket_send_via_proc(&info_g, "nope", &opts_a1, &env_dis);
    assert!(!rg1.ok && rg1.reason.as_deref() == Some("test_disabled"));

    let mut env_hc = BTreeMap::new();
    env_hc.insert("HC_BIN".into(), "/nonexistent/fake-hc".into());
    let rg2 = claude_socket_send_via_proc(&info_g, "nope", &opts_a1, &env_hc);
    assert!(!rg2.ok && rg2.reason.as_deref() == Some("mock_hc_env"));

    let rg3 = claude_socket_send_via_proc(
        &ProcTerminalInfo {
            state: "live".into(),
            pid: Some(1),
            fg_pid: Some(2),
            ..Default::default()
        },
        "nope",
        &opts_a1,
        &empty_env,
    );
    assert!(!rg3.ok && rg3.reason.as_deref() == Some("invalid_pid_root"));
    let rg4 = claude_socket_send_via_proc(
        &ProcTerminalInfo {
            state: "live".into(),
            pid: Some(7001),
            fg_pid: Some(2),
            ..Default::default()
        },
        "nope",
        &opts_a1,
        &empty_env,
    );
    assert!(!rg4.ok && rg4.reason.as_deref() == Some("invalid_pid_root"));
    g_stop.store(true, Ordering::Relaxed);
    g_srv.join().unwrap();
    assert_eq!(g_conns.load(Ordering::SeqCst), 0, "C1 guards must make 0 connections");

    // C2 (L410-433): XDG_RUNTIME_DIR/cc-socks/<pid>.sock auto-locate without cc_socks_dir
    let xdg_dir = tmp.path().join("xdg");
    fs::create_dir_all(xdg_dir.join("cc-socks")).unwrap();
    let xdg_sock = xdg_dir.join("cc-socks/8000.sock");
    let (x_rx, x_conns, x_stop, x_srv) = spawn_unix_collector(xdg_sock);
    make_fake_proc_entry(&proc_root, 8000, 1, "claude", "claude", None);
    let opts_xdg = ProcSocketOpts {
        proc_root: proc_root.clone(),
        xdg_runtime_dir: Some(xdg_dir),
        cc_socks_dir: None,
        timeout_ms: 1_000,
    };
    let r_c2 = claude_socket_send_via_proc(
        &ProcTerminalInfo {
            state: "live".into(),
            pid: Some(8001),
            fg_pid: Some(8000),
            ..Default::default()
        },
        "XDG 自动定位",
        &opts_xdg,
        &empty_env,
    );
    x_stop.store(true, Ordering::Relaxed);
    x_srv.join().unwrap();
    assert!(r_c2.ok && x_conns.load(Ordering::SeqCst) == 1);
    assert_eq!(
        serde_json::from_str::<Value>(&x_rx.lock().unwrap()[0]).unwrap()["message"]["content"],
        "XDG 自动定位"
    );

    // B2 (L320-355): both missing -> env_missing same-round fallback to PTY + 5-col fallback.log
    let b2_dir = setup_project_with_roster(
        "M",
        &[
            ("leader", "claude", "t1xm", "nid-lead-1"),
            ("verifier", "claude", "t3vr", "nid-ver-1"),
        ],
    );
    let b2_root = b2_dir.path();
    reset_housekeeping_throttle(Some(b2_root));
    make_fake_proc_entry(&proc_root, 940_001, 1, "herdr", "herdr-core", None);
    make_fake_proc_entry(&proc_root, 940_101, 940_001, "claude", "claude", None);
    let m_b2 = enqueue_mail(
        b2_root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "verifier".into(),
            signed: "[from: leader] socket 两者都无".into(),
            now: Some(1_700_840_000_000),
            ..Default::default()
        },
    )
    .unwrap();
    // Use real ClaudeSocketChannel (with fake proc_root -> env_missing) + mock pty success channel
    struct OkPtyCh;
    impl MailChannel for OkPtyCh {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta { name: "pty", needs: &[] }
        }
        fn probe(&self, _: &ChannelContext) -> ChannelProbe {
            ChannelProbe::available()
        }
        fn deliver(&self, _: &ChannelContext) -> ChannelOutcome {
            ChannelOutcome::delivered("pty", None)
        }
        fn idle(&self, _: &ChannelContext) -> Option<bool> {
            Some(true)
        }
    }
    struct ProcBoundClaudeSocket {
        proc_root: PathBuf,
        cc_socks: PathBuf,
    }
    impl MailChannel for ProcBoundClaudeSocket {
        fn meta(&self) -> ChannelMeta {
            ClaudeSocketChannel.meta()
        }
        fn probe(&self, ctx: &ChannelContext) -> ChannelProbe {
            let mut c = ctx.clone();
            c.proc_root = Some(self.proc_root.clone());
            c.cc_socks_dir = Some(self.cc_socks.clone());
            ClaudeSocketChannel.probe(&c)
        }
        fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
            let mut c = ctx.clone();
            c.proc_root = Some(self.proc_root.clone());
            c.cc_socks_dir = Some(self.cc_socks.clone());
            ClaudeSocketChannel.deliver(&c)
        }
        fn idle(&self, ctx: &ChannelContext) -> Option<bool> {
            ClaudeSocketChannel.idle(ctx)
        }
    }
    let mut b2_reg = BTreeMap::new();
    b2_reg.insert(
        "claude-socket".into(),
        RegisteredChannel {
            channel: Arc::new(ProcBoundClaudeSocket {
                proc_root: proc_root.clone(),
                cc_socks: tmp.path().join("empty-socks"),
            }),
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    b2_reg.insert(
        "pty".into(),
        RegisteredChannel {
            channel: Arc::new(OkPtyCh),
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    let b2_ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(b2_root.to_path_buf()),
        hc: Some(Arc::new(|args: &[String], _| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            if cmd == "read" {
                return HcResult {
                    status: 0,
                    out: render_claude_box(""),
                    err: String::new(),
                    error: None,
                };
            }
            HcResult {
                status: 0,
                out: json!({
                    "name": "t3vr",
                    "state": "live",
                    "pid": 940_001,
                    "fgPid": 940_101,
                    "agent": "claude",
                    "status": { "state": "idle", "app": "claude" },
                    "labels": {}
                })
                .to_string(),
                err: String::new(),
                error: None,
            }
        })),
        now: Some(Arc::new(|| 1_700_840_000_100)),
        sleep: Some(Arc::new(|_| {})),
        channel_registry: Some(Arc::new(b2_reg)),
        mail_spec_override: Some(Arc::new(|_| {
            Some(EngineMailConfig {
                channels: vec!["claude-socket".into(), "pty".into()],
                retry_wait_ms: 50,
                max_fail_rounds: 1,
                ..Default::default()
            })
        })),
        ..base_courier_opts(b2_root)
    });
    let b2_tick = run_courier_tick(&b2_ctx);
    assert_eq!(b2_tick.roles[0].outcome, "notified");
    assert_eq!(b2_tick.roles[0].via.as_deref(), Some("pty"));
    let fb_txt = fs::read_to_string(b2_root.join("work/mail/fallback.log")).unwrap();
    let fb_cols: Vec<&str> = fb_txt.lines().next().unwrap().split('\t').collect();
    assert_eq!(fb_cols.len(), 5);
    assert_eq!(fb_cols[1], "leader");
    assert_eq!(fb_cols[2], "verifier");
    assert_eq!(fb_cols[3], m_b2.id);
    assert_eq!(fb_cols[4], "claude-socket 失败(env_missing) → pty 成功");
}

// ===========================================================================
// Group 5 (留存与放行): S2-208 (rotate_overlimit hold/flush/anti-bypass),
//                       S1-090 (subcli_done held during rotating, delivered after clear)
// ===========================================================================

#[test]
fn c1497_g5_rotate_overlimit_hold_flush_and_subcli_done_rotating() {
    const T0: i64 = 1_760_001_000_000;

    // --- S2-208: T-169-10, T-169-11, Supp #6, R1, #7 ---
    // Legacy: tests/stage169-w4b-mail-hold-and-flush.test.mjs L70-478
    let dir = setup_project_with_roster(
        "M",
        &[
            ("leader", "claude", "t1xm", "nid-lead-1"),
            ("supervisor", "claude", "t2sp", "nid-sup-1"),
        ],
    );
    let root = dir.path();
    reset_housekeeping_throttle(Some(root));

    // Seed rotate-overlimit state (tier=require, holdActive=false)
    let _ = update_rotate_overlimit_state(root, |st| {
        st.seats.insert(
            "supervisor".into(),
            RotateOverlimitSeat {
                role: "supervisor".into(),
                tier: "require".into(),
                hold_active: false,
                exempt_hold: false,
                bound_native_id: Some(Some("nid-sup-1".into())),
                require_letter_id: None,
                require_delivered_at_ms: None,
                ..Default::default()
            },
        );
    });

    // T-169-10: enqueue rotate_require + peer1; read_own_mailbox delivers ONLY req and activates holdActive
    let req = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "watchdog".into(),
            to: "supervisor".into(),
            msg_type: Some("watchdog_alert".into()),
            system: true,
            system_code: Some("rotate_require".into()),
            signed: "[from: watchdog] rotate require".into(),
            now: Some(T0),
            ..Default::default()
        },
    )
    .unwrap();
    // Bind require_letter_id in rotate-overlimit state (mirrors watchdog enqueue -> state update)
    let _ = update_rotate_overlimit_state(root, |st| {
        if let Some(seat) = st.seats.get_mut("supervisor") {
            seat.require_letter_id = Some(Some(req.id.clone()));
        }
    });
    // R1: later watchdog_alert (seat_error) must NOT supersede rotate_require
    let other_alert = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "watchdog".into(),
            to: "supervisor".into(),
            msg_type: Some("watchdog_alert".into()),
            system: true,
            system_code: Some("seat_error".into()),
            signed: "[from: watchdog] seat error".into(),
            now: Some(T0 + 1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        read_mail(root, "supervisor", &req.id).unwrap()["state"],
        "queued",
        "R1: rotate_require must not be superseded by seat_error"
    );
    let _ = supersede_queued_alerts(root, "supervisor", "watchdog_alert", &other_alert.id);
    assert_eq!(read_mail(root, "supervisor", &req.id).unwrap()["state"], "queued");

    let peer1 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            msg_type: Some("task".into()),
            signed: "[from: leader] peer1".into(),
            now: Some(T0 + 2),
            ..Default::default()
        },
    )
    .unwrap();
    let sup_caller = caller_seat("supervisor", "t2sp", root);
    let read_res = read_own_mailbox(
        root,
        "supervisor",
        Some(&sup_caller),
        Some(T0 + 500),
        Some("nid-sup-1"),
        None,
    )
    .unwrap();
    assert!(read_res.ok);
    assert_eq!(
        read_res.delivered,
        vec![req.id.clone()],
        "T-169-10: only rotate_require delivered; same-batch peers held"
    );
    let st_after = read_rotate_overlimit_state(root);
    let seat_st = st_after.seats.get("supervisor").unwrap();
    assert!(seat_st.hold_active);
    assert_eq!(seat_st.require_delivered_at_ms, Some(Some(T0 + 500)));

    // send_mail_core reports held_for_rotate = true
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let lead_caller = caller_seat("leader", "t1xm", root);
    fs::create_dir_all(root.join("work/stages/185-test")).unwrap();
    fs::write(root.join("work/stages/185-test/contract.md"), "# Contract 185\n").unwrap();
    let sent_held = rt
        .block_on(send_mail_core(
            root,
            &SendMailParams {
                to: "supervisor".into(),
                msg_type: Some("stage_dispatch".into()),
                stage: Some("185".into()),
                ..Default::default()
            },
            Some(&lead_caller),
            None,
        ))
        .unwrap();
    assert!(sent_held.held_for_rotate);

    // Forged systemCode from normal peer / external (via enqueue_mail) rejected by is_rotate_passable_letter (R1 L346-366)
    let forged_ext = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "ext-bot".into(),
            to: "supervisor".into(),
            origin: Some("external".into()),
            msg_type: Some("task".into()),
            system: true,
            system_code: Some("rotate_require".into()),
            signed: "[from: ext-bot] forged external".into(),
            now: Some(T0 + 600),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!is_rotate_passable_letter(&read_mail(root, "supervisor", &forged_ext.id).unwrap()));
    assert!(!is_rotate_passable_letter(&json!({
        "from": "leader", "system": false, "systemCode": "rotate_require"
    })));
    assert!(!is_rotate_passable_letter(&json!({
        "from": "watchdog", "system": true, "systemCode": "custom_non_rotate", "signed": "重生"
    })));
    assert!(is_rotate_passable_letter(&json!({
        "from": "rotate", "type": "rotate_instruct", "system": true, "systemCode": "rotate_instruct"
    })));

    // check_gate under awaiting_rotate: holds peer1 & forged, passes rotate_instruct & human
    let mut gate_env = HashMap::new();
    gate_env.insert("CODINGHUB_STATE_FOR_MAIL".into(), "legacy".into());
    gate_env.insert("CODINGHUB_ROTATE_OVERLIMIT_V2".into(), "1".into());
    let make_gate_ctx = |env: HashMap<String, String>, labels: Value| {
        let labels_s = labels.clone();
        IdentityCtx {
            root: Some(root.to_path_buf()),
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            now: Some(Arc::new(move || T0 + 1_000)),
            hc: Some(Arc::new(move |_args, _| HcResult {
                status: 0,
                out: live_hc_json("t2sp", "claude", "idle", labels_s.clone()),
                err: String::new(),
                error: None,
            })),
            hc_timeout_ms: None,
            hc_write_timeout_ms: None,
            log: None,
            get_seat_state: Arc::new(|_| None),
            rotating_state_safe: Arc::new(rotating_state_lookup),
            is_member_paused: Arc::new(|_, _| false),
            read_screen_pair: Arc::new(|_, _, _| ScreenPair {
                error: None,
                plain: String::new(),
                ansi: None,
                rec: ScreenRec {
                    state: "ready".into(),
                    draft_text: String::new(),
                    typed: false,
                    mode: "plain".into(),
                },
                why: None,
            }),
            env,
        }
    };
    let member_sup = RosterMember {
        role: "supervisor".into(),
        engine: Some("claude".into()),
        hc_term: Some("t2sp".into()),
        native_id: Some("nid-sup-1".into()),
        ..Default::default()
    };
    let g_ctx = make_gate_ctx(gate_env.clone(), json!({}));
    let g_peer = check_gate(
        &g_ctx,
        Some(&member_sup),
        &CheckGateOpts {
            system_only: false,
            letters: Some(&[json!({"id": peer1.id, "from": "leader", "type": "task", "system": false})]),
            require_screen: false,
        },
    );
    assert!(!g_peer.pass && g_peer.hold.as_deref() == Some("awaiting_rotate"));
    let g_rot = check_gate(
        &g_ctx,
        Some(&member_sup),
        &CheckGateOpts {
            system_only: false,
            letters: Some(&[json!({"id": "r1", "from": "rotate", "type": "rotate_instruct", "system": true, "systemCode": "rotate_instruct"})]),
            require_screen: false,
        },
    );
    assert!(g_rot.pass);
    let g_human = check_gate(
        &g_ctx,
        Some(&member_sup),
        &CheckGateOpts {
            system_only: false,
            letters: Some(&[json!({"id": "h1", "from": "human", "type": null, "system": false})]),
            require_screen: false,
        },
    );
    assert!(g_human.pass);

    // Supp #6: rotating takes precedence over awaiting_rotate; rotate_instruct passes with system_only=true
    let g_rot_ctx = make_gate_ctx(gate_env.clone(), json!({ "codinghub.lifecycle": "rotating" }));
    let g_prec = check_gate(
        &g_rot_ctx,
        Some(&member_sup),
        &CheckGateOpts {
            system_only: false,
            letters: Some(&[json!({"id": peer1.id, "from": "leader", "type": "task", "system": false})]),
            require_screen: false,
        },
    );
    assert!(!g_prec.pass && g_prec.hold.as_deref() == Some("rotating"));
    let g_sys_pass = check_gate(
        &g_rot_ctx,
        Some(&member_sup),
        &CheckGateOpts {
            system_only: true,
            letters: Some(&[json!({"id": "r2", "from": "rotate", "type": "rotate_instruct", "system": true})]),
            require_screen: false,
        },
    );
    assert!(g_sys_pass.pass);

    // Stuck & expire immunity + apply_hold("rotating") does not overwrite awaiting_rotate
    let _ = apply_hold(root, "supervisor", &peer1.id, "awaiting_rotate", Some(T0), Map::new()).unwrap();
    let _ = apply_hold(root, "supervisor", &peer1.id, "rotating", Some(T0 + 100), Map::new()).unwrap();
    assert_eq!(
        read_mail(root, "supervisor", &peer1.id).unwrap()["holdReason"],
        "awaiting_rotate"
    );
    let stuck = advance_stuck_letters(
        root,
        T0 + 120 * 60_000,
        StuckTimings {
            escalate_ms: 30 * 60_000,
            unhandled_ms: 60 * 60_000,
            retry_ms: 30_000,
        },
        |_| ReminderOutcome {
            ok: true,
            via: "noop".into(),
            term: None,
            osc: None,
            osc_reason: None,
        },
    );
    assert!(stuck.escalated.is_empty() && stuck.dead.is_empty());
    let _ = expire_and_notify(root, Some(T0 + 48 * 3_600_000)).unwrap();
    let after_exp = read_mail(root, "supervisor", &peer1.id).unwrap();
    assert_eq!(after_exp["state"], "queued");
    assert_eq!(after_exp["holdReason"], "awaiting_rotate");

    // T-169-11: nativeId change self-heals; V2=0 rollback passes; missing nativeId ("—") -> false
    let member_new_nid = RosterMember {
        native_id: Some("nid-sup-NEW".into()),
        ..member_sup.clone()
    };
    assert!(
        check_gate(
            &g_ctx,
            Some(&member_new_nid),
            &CheckGateOpts {
                system_only: false,
                letters: Some(&[json!({"id": peer1.id, "from": "leader", "type": "task", "system": false})]),
                require_screen: false,
            },
        )
        .pass
    );
    let mut env_v2_off = gate_env.clone();
    env_v2_off.insert("CODINGHUB_ROTATE_OVERLIMIT_V2".into(), "0".into());
    assert!(
        check_gate(
            &make_gate_ctx(env_v2_off, json!({})),
            Some(&member_sup),
            &CheckGateOpts {
                system_only: false,
                letters: Some(&[json!({"id": peer1.id, "from": "leader", "type": "task", "system": false})]),
                require_screen: false,
            },
        )
        .pass
    );
    assert!(!is_seat_hold_active_for_rotate_with_env(
        root,
        "supervisor",
        Some("—"),
        &gate_env,
        true
    ));

    // release_rotate_overlimit_hold clears state and preserves FIFO; corrupt state fails open
    let (cleared, released) = release_rotate_overlimit_hold(root, "supervisor", true).unwrap();
    assert!(cleared && released >= 1);
    assert!(read_rotate_overlimit_state(root).seats.get("supervisor").is_none());
    fs::write(root.join("work/runtime/rotate-overlimit.json"), "{not-valid-json").unwrap();
    let fail_open = read_own_mailbox(root, "supervisor", Some(&sup_caller), Some(T0 + 2_000), None, None).unwrap();
    assert!(fail_open.ok && !fail_open.delivered.is_empty());

    // --- S1-090: subcli_done (system:false) held during rotating, delivered after clear ---
    // Legacy: initializer/test-stage083-s5.mjs Check 2 (L498-501) & Check 8 (L695-781)
    let s90_dir = setup_project_with_roster("M", &[("supervisor", "claude", "t2sp", "nid-sup-1")]);
    let s90_root = s90_dir.path();
    reset_housekeeping_throttle(Some(s90_root));
    let done_mail = enqueue_mail(
        s90_root,
        &EnqueueMailRequest {
            from: "subcli1".into(),
            to: "supervisor".into(),
            msg_type: Some("subcli_done".into()),
            system: false,
            signed: "[from: subcli1] done".into(),
            now: Some(T0),
            ..Default::default()
        },
    )
    .unwrap();
    let done_rec = read_mail(s90_root, "supervisor", &done_mail.id).unwrap();
    assert_eq!(done_rec["from"], "subcli1");
    assert_eq!(done_rec["to"], "supervisor");
    assert_eq!(done_rec["type"], "subcli_done");
    assert_eq!(done_rec["system"], false);

    // Parent rotating (.rotate.lock + codinghub.lifecycle=rotating) -> held, 0 pastes
    fs::create_dir_all(s90_root.join("work/handoffs/supervisor")).unwrap();
    fs::write(
        s90_root.join("work/handoffs/supervisor/.rotate.lock"),
        json!({ "phase": "prepared", "at": T0 }).to_string(),
    )
    .unwrap();
    let rotating_flag = Arc::new(AtomicBool::new(true));
    let rf_c = Arc::clone(&rotating_flag);
    let clock_90 = Arc::new(AtomicI64::new(T0 + 100));
    let c90_c = Arc::clone(&clock_90);
    let delivered_90 = Arc::new(AtomicUsize::new(0));
    let d90_c = Arc::clone(&delivered_90);
    struct CountCh(Arc<AtomicUsize>);
    impl MailChannel for CountCh {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta { name: "cnt-ch", needs: &[] }
        }
        fn probe(&self, _: &ChannelContext) -> ChannelProbe {
            ChannelProbe::available()
        }
        fn deliver(&self, _: &ChannelContext) -> ChannelOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            ChannelOutcome::delivered("cnt-ch", None)
        }
        fn idle(&self, _: &ChannelContext) -> Option<bool> {
            Some(true)
        }
    }
    let mut reg90 = BTreeMap::new();
    reg90.insert(
        "cnt-ch".into(),
        RegisteredChannel {
            channel: Arc::new(CountCh(d90_c)),
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    let ctx90 = build_courier_ctx(CourierCtxOpts {
        root: Some(s90_root.to_path_buf()),
        hc: Some(Arc::new(move |args: &[String], _| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            if cmd == "read" {
                return HcResult {
                    status: 0,
                    out: render_claude_box(""),
                    err: String::new(),
                    error: None,
                };
            }
            let labels = if rf_c.load(Ordering::SeqCst) {
                json!({ "codinghub.lifecycle": "rotating" })
            } else {
                json!({})
            };
            HcResult {
                status: 0,
                out: live_hc_json("t2sp", "claude", "idle", labels),
                err: String::new(),
                error: None,
            }
        })),
        now: Some(Arc::new(move || c90_c.load(Ordering::SeqCst))),
        sleep: Some(Arc::new(|_| {})),
        channel_registry: Some(Arc::new(reg90)),
        mail_spec_override: Some(Arc::new(|_| {
            Some(EngineMailConfig {
                channels: vec!["cnt-ch".into()],
                retry_wait_ms: 30_000,
                max_fail_rounds: 1,
                ..Default::default()
            })
        })),
        ..base_courier_opts(s90_root)
    });
    let t_hold = run_courier_tick(&ctx90);
    assert_eq!(t_hold.roles[0].outcome, "held");
    assert_eq!(t_hold.roles[0].hold.as_deref(), Some("rotating"));
    assert_eq!(delivered_90.load(Ordering::SeqCst), 0);
    assert_eq!(list_queue(s90_root, "supervisor").len(), 1);

    // Clear .rotate.lock + lifecycle label + advance +35_000ms -> delivered!
    let _ = fs::remove_file(s90_root.join("work/handoffs/supervisor/.rotate.lock"));
    rotating_flag.store(false, Ordering::SeqCst);
    clock_90.fetch_add(35_000, Ordering::SeqCst);
    let t_go = run_courier_tick(&ctx90);
    assert_eq!(t_go.roles[0].outcome, "notified");
    assert_eq!(delivered_90.load(Ordering::SeqCst), 1);
    assert!(
        read_mail(s90_root, "supervisor", &done_mail.id).unwrap()["notifiedAt"]
            .as_i64()
            .unwrap_or(0)
            > 0
    );
}
