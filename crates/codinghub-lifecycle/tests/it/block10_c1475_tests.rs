//! Stage 185 C1475 (final-review fixes) integration tests:
//! per-engine session recognition (opencode sqlite cwd, agy
//! summaries/head, codex rollout cwd + flagged resume argv, pi
//! cwd slug, kimi locks/index), capture never blind-picks an
//! ambiguous listing, exec/force concurrency + detached spawn,
//! surgery guard renew + foreign-owner protection, failure
//! propagation (adopt label, roster writeback, checked mail
//! patch, blocked-transition setter, corpse-reuse roster),
//! rotate.log mirroring, startup warn gating, rotate.active
//! across all projects with real PTY locks, capabilities
//! default snapshot, pi cleanup default dirs, panel HTTP total
//! timeout, omp guard defaults, watchdog four-segment isolation
//! and worker panic finalization. Everything writes only into
//! `tempfile` isolation dirs (tempfile honours `$TMPDIR`).

use codinghub_lifecycle::revive::{
    CorpseTerminal, HealContext, IsolatedObs, ReviveMemberObs, RuntimeOverride, heal_member,
    omp_guard_enabled, resolve_isolated_revive_command,
};
use codinghub_lifecycle::rotate::lock::{self as rotate_lock, SurgeryTerminalGuard};
use codinghub_lifecycle::rotate::prepare::{
    CmdOpts, CmdParams, cmd_adopt, cmd_exec, cmd_force, pi_cleanup_default,
    resolve_rotate_context,
};
use codinghub_lifecycle::rotate::surgery::{
    FinalizeCapturedParams, capture_new_native_id, extract_id_from_argv_default,
    finalize_captured_session, list_engine_session_ids_default,
    lookup_native_id_by_cwd_default, panel_unix_http,
};
use codinghub_lifecycle::rotate::{
    DetachedWorkerReq, HcResult, ListSessionsCtx, LogFn, LookupNativeIdCtx,
    NativeIdLookupOutcome, PiCleanupCtx, RotateCaller, RotateDeps, RotateTermObs,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{
    LookupNativeIdRequest, TerminalObservation, WatchdogDeps, WatchdogLedger,
    WatchdogTickContext, lookup_native_id_default, transition_to_rotating_blocked, watchdog_tick,
};
use codinghub_lifecycle::{LifecycleService, MailSender, SeatStateSource, TerminalIo};
use codinghub_project::roster::{self, RosterMember};
use codinghub_rpc_types::caller::VerifiedCaller;
use codinghub_rpc_types::{CoreRpcError, RotateActionParams, RotateSettings, RotateTriggerParams};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

const T0: i64 = 1_700_000_000_000;

// ---------------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct FakeMailSender {
    sent: Arc<Mutex<Vec<OutboundMailRequest>>>,
    kicks: Arc<Mutex<Vec<String>>>,
}

impl MailSender for FakeMailSender {
    fn send_mail(&self, req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        let mut g = self.sent.lock().expect("sent");
        g.push(req.clone());
        Ok(OutboundMailResult {
            mail_id: format!("mail-{}", g.len()),
        })
    }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _project_root: &Path, to: &str) -> Result<(), MailSendError> {
        self.kicks.lock().expect("kicks").push(to.to_string());
        Ok(())
    }
}

/// TerminalIo double with snapshot + `set_keep` recording.
#[derive(Default, Clone)]
struct FakeTerminalIo {
    snapshots: Vec<TerminalSnapshot>,
    keeps: Arc<Mutex<Vec<(String, bool)>>>,
    writes: Arc<Mutex<Vec<String>>>,
}

impl TerminalIo for FakeTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(self.snapshots.clone())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(self
            .snapshots
            .iter()
            .find(|s| {
                s.hc_term == term
                    || s.address.as_deref() == Some(term)
                    || s.name.as_deref() == Some(term)
                    || s.role == term
            })
            .cloned())
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Ok(String::new())
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.writes
            .lock()
            .expect("writes")
            .push(format!("{term}:{text}"));
        Ok(())
    }
    fn start_terminal(
        &self,
        _req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        Ok(TerminalStartOutcome::default())
    }
    fn stop_terminal(&self, _term: &str) -> Result<(), CoreRpcError> {
        Ok(())
    }
    fn set_keep(&self, term: &str, keep: bool) -> Result<(), CoreRpcError> {
        self.keeps
            .lock()
            .expect("keeps")
            .push((term.to_string(), keep));
        Ok(())
    }
}

struct StubSeatStateSource;

impl SeatStateSource for StubSeatStateSource {
    fn list_seat_states(
        &self,
        _project_root: &Path,
    ) -> Result<Vec<Value>, CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_seat_state(
        &self,
        _project_root: &Path,
        _role: &str,
    ) -> Result<Option<Value>, CoreRpcError> {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

type CallLog = Arc<Mutex<Vec<String>>>;

const ROSTER_TWO: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | codex | t-sup | sess-sup | — | — | local | 在岗 | |\n";

const ROSTER_AGY: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | agy | t-leader | sess-leader | — | — | local | 在岗 | |\n";

const VALID_PENDING: &str = "# 交接草稿\n\n## 目标与精确断点\n接下来继续修复任务：把门禁补齐。\n\n## 偏好与约定\n偏好：先验证再动手。\n\n## 已改与验证现状\n已修改文件并验证现状通过。\n";

fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, content).expect("write");
}

fn write_bytes(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, content).expect("write");
}

fn write_roster(root: &Path, text: &str) {
    write_file(&root.join("ledger").join("roster.md"), text);
}

fn noop_log() -> LogFn {
    Arc::new(|_, _| {})
}

fn advancing_clock() -> Arc<dyn Fn() -> i64 + Send + Sync> {
    let base = Arc::new(AtomicI64::new(T0));
    Arc::new(move || base.fetch_add(3, Ordering::SeqCst))
}

fn obs_old() -> RotateTermObs {
    RotateTermObs {
        error: false,
        state: Some("live".to_string()),
        status: None,
        labels: BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        )]),
        pid: Some(987_654),
        fg_pid: Some(987_654),
        fg_argv: "claude --resume sess-leader".to_string(),
        argv: String::new(),
        cwd: Some("/tmp/ch185-fake-cwd".to_string()),
        ..Default::default()
    }
}

fn base_deps(home: &Path, calls: &CallLog, obs: RotateTermObs) -> RotateDeps {
    let calls_hc = Arc::clone(calls);
    let mut deps = RotateDeps::new(
        Arc::new(FakeTerminalIo::default()) as Arc<dyn TerminalIo>,
        Arc::new(FakeMailSender::default()) as Arc<dyn MailSender>,
    );
    deps.env = env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", &home.to_string_lossy()),
        ("HC_BIN", "fake-hc"),
        ("ROTATE_POLL_MS", "1"),
    ]);
    deps.hc = Some(Arc::new(move |args: &[String], _timeout: i64| {
        calls_hc
            .lock()
            .expect("calls")
            .push(format!("hc:{}", args.join(" ")));
        HcResult::ok("")
    }));
    deps.hc_get = Some(Arc::new(move |_term: &str| obs.clone()));
    deps.hc_read = Some(Arc::new(|_term: &str| String::new()));
    deps.now_fn = Some(advancing_clock());
    deps.sleep_fn = Some(Arc::new(|_| {}));
    deps.poll_ms_fn = Some(Arc::new(|| 1));
    deps.signal_pid = Some(Arc::new(|_, _| false));
    deps.is_pid_alive = Some(Arc::new(|pid: i64, _root: &Path| {
        pid == std::process::id() as i64
    }));
    deps.write_pty = Some(Arc::new(|_, _| {}));
    deps.engine_wait_ms_fn = Some(Arc::new(|| 50));
    deps.new_id_timeout_ms_fn = Some(Arc::new(|| 50));
    deps.first_sentence_wait_ms = Some(0);
    deps.proc_root = Some(home.join("proc-fake"));
    deps.host_home = Some(home.to_path_buf());
    deps
}

fn deps_with_terminal(
    home: &Path,
    calls: &CallLog,
    obs: RotateTermObs,
    term: Arc<FakeTerminalIo>,
) -> RotateDeps {
    let mut deps = base_deps(home, calls, obs);
    deps.terminal_io = term as Arc<dyn TerminalIo>;
    deps
}

fn params_for(root: &Path, role: &str, caller: RotateCaller, opts: CmdOpts) -> CmdParams {
    let (roster, member) =
        resolve_rotate_context(root, role).expect("resolve rotate context");
    CmdParams {
        root: root.to_path_buf(),
        roster,
        member,
        caller,
        opts,
        worker_nonce: None,
    }
}

fn write_lock(root: &Path, role: &str, patch: Value) {
    rotate_lock::write_rotate_lock(root, role, &patch).expect("write rotate lock");
}

fn pending_path(root: &Path, role: &str) -> PathBuf {
    codinghub_lifecycle::rotate::handoff::pending_handoff_path(root, role)
        .expect("pending path")
}

fn calls_with(calls: &CallLog, needle: &str) -> bool {
    calls
        .lock()
        .expect("calls")
        .iter()
        .any(|c| c.contains(needle))
}

fn human_caller(project_root: Option<PathBuf>) -> VerifiedCaller {
    VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: true,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: project_root
            .clone()
            .unwrap_or_else(|| PathBuf::from("/tmp/ch185-caller-cwd")),
        project_root,
        is_external: false,
        source: "test".to_string(),
        pid: Some(4242),
        lang: Some("zh".to_string()),
    }
}

fn lookup_ctx(cwd: &Path, home: &Path) -> LookupNativeIdCtx {
    LookupNativeIdCtx {
        cwd: Some(cwd.to_path_buf()),
        home: Some(home.to_path_buf()),
        ..Default::default()
    }
}

fn list_ctx(cwd: &Path, home: &Path) -> ListSessionsCtx {
    ListSessionsCtx {
        cwd: Some(cwd.to_path_buf()),
        home: Some(home.to_path_buf()),
        ..Default::default()
    }
}

/// Build a real sqlite fixture via python3 (mirrors block6/block7).
fn make_sqlite(db_path: &Path, script: &str) -> bool {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir db");
    }
    std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(db_path)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn set_dir_readonly(dir: &Path, readonly: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if readonly { 0o555 } else { 0o755 };
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode))
        .expect("chmod dir");
}

// ---------------------------------------------------------------------------
// §1 per-engine recognition
// ---------------------------------------------------------------------------

#[test]
fn c1475_s1_opencode_sqlite_cwd_lookup_and_list_seat_home_first() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seat_home = dir.path().join("seat-home");
    let host_home = dir.path().join("host-home");
    let cwd = dir.path().join("proj-work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let db_path = seat_home
        .join(".local")
        .join("share")
        .join("opencode")
        .join("opencode.db");
    let cwd_s = cwd.to_string_lossy();
    let script = format!(
        "import sqlite3,sys\n\
         con=sqlite3.connect(sys.argv[1])\n\
         con.execute(\"CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, time_archived INTEGER, directory TEXT, time_updated INTEGER)\")\n\
         for row in [('ses-target-old',None,None,'{cwd_s}',100),('ses-target-newer',None,None,'{cwd_s}',200),('ses-other-dir',None,None,'/elsewhere',999),('ses-archived',None,5,'{cwd_s}',999),('ses-child','ses-target-old',None,'{cwd_s}',999)]:\n\
         \x20   con.execute(\"INSERT INTO session_v2 VALUES (?,?,?,?,?)\", row)\n\
         con.commit()\ncon.close()\n"
    );
    if !make_sqlite(&db_path, &script) {
        eprintln!("sqlite fixture skipped (python3/sqlite unavailable)");
        return;
    }
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&host_home, &calls, obs_old());
    let hit = lookup_native_id_by_cwd_default("opencode", &lookup_ctx(&cwd, &seat_home), &deps);
    assert_eq!(hit.native_id.as_deref(), Some("ses-target-newer"), "{hit:?}");
    let listed = list_engine_session_ids_default("opencode", &list_ctx(&cwd, &seat_home), &deps);
    assert!(listed.iter().any(|i| i == "ses-target-newer"), "{listed:?}");
    assert!(listed.iter().any(|i| i == "ses-target-old"), "{listed:?}");
    assert!(!listed.iter().any(|i| i == "ses-archived"), "{listed:?}");
    assert!(!listed.iter().any(|i| i == "ses-child"), "{listed:?}");
    assert!(!listed.iter().any(|i| i == "ses-other-dir"), "{listed:?}");
}

#[test]
fn c1475_s1_watchdog_sqlite_cwd_route_is_capture_only_never_backfill() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seat_home = dir.path().join("seat-home");
    let cwd = dir.path().join("proj-work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let db_path = seat_home
        .join(".local")
        .join("share")
        .join("opencode")
        .join("opencode.db");
    let cwd_s = cwd.to_string_lossy();
    let script = format!(
        "import sqlite3,sys\n\
         con=sqlite3.connect(sys.argv[1])\n\
         con.execute(\"CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, time_archived INTEGER, directory TEXT, time_updated INTEGER)\")\n\
         con.execute(\"INSERT INTO session_v2 VALUES ('ses-wd-target',NULL,NULL,?,100)\", ('{cwd_s}',))\n\
         con.execute(\"INSERT INTO session_v2 VALUES ('ses-wd-other',NULL,NULL,'/elsewhere',999)\")\n\
         con.commit()\ncon.close()\n"
    );
    if !make_sqlite(&db_path, &script) {
        eprintln!("sqlite fixture skipped (python3/sqlite unavailable)");
        return;
    }
    // Fake proc tree: pid 4242 with HOME=<seat_home> and cwd -> proj-work.
    let proc_root = dir.path().join("proc");
    let pid_dir = proc_root.join("4242");
    std::fs::create_dir_all(&pid_dir).expect("pid dir");
    write_bytes(
        &pid_dir.join("environ"),
        format!("HOME={}\0PATH=/usr/bin\0", seat_home.to_string_lossy()).as_bytes(),
    );
    std::os::unix::fs::symlink(&cwd, pid_dir.join("cwd")).expect("cwd symlink");
    let req = LookupNativeIdRequest {
        engine: Some("opencode".to_string()),
        pid: 4242,
        fg_pid: None,
        term_pid: None,
        fg_argv: Vec::new(),
        proc_root,
    };
    // C1490 §V.1: the strict default (watchdog backfill) must NOT
    // guess the same-directory most-recent row…
    let out = lookup_native_id_default(&req).expect("lookup");
    assert_eq!(out.native_id.as_deref(), Some("?"), "{out:?}");
    // …only the capture variant (rotate capture_new_native_id) may.
    let out_cap = codinghub_lifecycle::watchdog::lookup_native_id_for_capture(&req)
        .expect("capture lookup");
    assert_eq!(out_cap.native_id.as_deref(), Some("ses-wd-target"), "{out_cap:?}");
}

#[test]
fn c1475_s1_agy_summaries_cwd_lookup_and_conversations_list() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seat_home = dir.path().join("seat-home");
    let host_home = dir.path().join("host-home");
    let cwd = dir.path().join("proj-work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let db_path = seat_home
        .join(".gemini")
        .join("antigravity-cli")
        .join("conversation_summaries.db");
    let cwd_s = cwd.to_string_lossy();
    let script = format!(
        "import sqlite3,sys\n\
         con=sqlite3.connect(sys.argv[1])\n\
         con.execute(\"CREATE TABLE summaries (id TEXT PRIMARY KEY, cwd TEXT, updated_at INTEGER)\")\n\
         con.execute(\"INSERT INTO summaries VALUES ('agy-target-1',?,100)\", ('{cwd_s}',))\n\
         con.execute(\"INSERT INTO summaries VALUES ('agy-other-9','/elsewhere',999)\")\n\
         con.commit()\ncon.close()\n"
    );
    if !make_sqlite(&db_path, &script) {
        eprintln!("sqlite fixture skipped (python3/sqlite unavailable)");
        return;
    }
    let conv_dir = seat_home
        .join(".gemini")
        .join("antigravity-cli")
        .join("conversations");
    write_bytes(&conv_dir.join("conv-target-1.db"), b"head");
    write_bytes(&conv_dir.join("conv-other-2.db"), b"head");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&host_home, &calls, obs_old());
    let hit = lookup_native_id_by_cwd_default("agy", &lookup_ctx(&cwd, &seat_home), &deps);
    assert_eq!(hit.native_id.as_deref(), Some("agy-target-1"), "{hit:?}");
    let listed = list_engine_session_ids_default("agy", &list_ctx(&cwd, &seat_home), &deps);
    assert!(listed.iter().any(|i| i == "conv-target-1"), "{listed:?}");
    assert!(listed.iter().any(|i| i == "conv-other-2"), "{listed:?}");
}

const CODEX_NEW: &str = "11111111-2222-3333-4444-555555555555";
const CODEX_OTHER: &str = "99999999-8888-7777-6666-555555555555";

#[test]
fn c1475_s1_codex_rollout_cwd_lookup_and_list() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seat_home = dir.path().join("seat-home");
    let host_home = dir.path().join("host-home");
    let cwd = dir.path().join("proj-work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let sess_dir = seat_home.join(".codex").join("sessions").join("2026").join("01").join("02");
    let cwd_s = cwd.to_string_lossy();
    write_file(
        &sess_dir.join(format!("rollout-2026-01-02T00-00-00-{CODEX_OTHER}.jsonl")),
        &format!("{{\"payload\":{{\"id\":\"{CODEX_OTHER}\",\"cwd\":\"/elsewhere\"}}}}\n"),
    );
    write_file(
        &sess_dir.join(format!("rollout-2026-01-02T01-00-00-{CODEX_NEW}.jsonl")),
        &format!("{{\"payload\":{{\"id\":\"{CODEX_NEW}\",\"cwd\":\"{cwd_s}\"}}}}\n"),
    );
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&host_home, &calls, obs_old());
    let hit = lookup_native_id_by_cwd_default("codex", &lookup_ctx(&cwd, &seat_home), &deps);
    assert_eq!(hit.native_id.as_deref(), Some(CODEX_NEW), "{hit:?}");
    let listed = list_engine_session_ids_default("codex", &list_ctx(&cwd, &seat_home), &deps);
    assert!(listed.iter().any(|i| i == CODEX_NEW), "{listed:?}");
    assert!(listed.iter().any(|i| i == CODEX_OTHER), "{listed:?}");
}

#[test]
fn c1475_s1_codex_resume_flagged_argv_extracts_id() {
    let uuid = CODEX_NEW;
    assert_eq!(
        extract_id_from_argv_default("codex", &format!("codex -m gpt-x resume -m gpt-y -c k=v {uuid}")).as_deref(),
        Some(uuid)
    );
    assert_eq!(
        extract_id_from_argv_default("codex", &format!("codex resume --model=zz -c a=b {uuid}")).as_deref(),
        Some(uuid)
    );
    assert_eq!(extract_id_from_argv_default("codex", "codex resume --last"), None);
    assert_eq!(extract_id_from_argv_default("codex", "codex resume -m only-model"), None);
    assert_eq!(
        extract_id_from_argv_default("codex", &format!("codex resume -- {uuid}")).as_deref(),
        Some(uuid)
    );
}

fn pi_slug(cwd: &Path) -> String {
    let raw = cwd.to_string_lossy();
    let folded = raw.trim_start_matches('/').replace('/', "-");
    format!("--{folded}--")
}

const PI_NEW: &str = "22222222-3333-4444-5555-666666666666";
const PI_OTHER: &str = "77777777-8888-9999-aaaa-bbbbbbbbbbbb";

#[test]
fn c1475_s1_pi_slug_cwd_lookup_and_list() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seat_home = dir.path().join("seat-home");
    let host_home = dir.path().join("host-home");
    let cwd = dir.path().join("proj-work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let base = seat_home.join(".pi").join("agent").join("sessions");
    write_file(
        &base.join(pi_slug(&cwd)).join(format!("2026-01-01T00-00-00_{PI_NEW}.jsonl")),
        &format!("{{\"type\":\"session\",\"id\":\"{PI_NEW}\"}}\n"),
    );
    write_file(
        &base.join("--elsewhere--").join(format!("2026-01-01T00-00-00_{PI_OTHER}.jsonl")),
        &format!("{{\"type\":\"session\",\"id\":\"{PI_OTHER}\"}}\n"),
    );
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&host_home, &calls, obs_old());
    let hit = lookup_native_id_by_cwd_default("pi", &lookup_ctx(&cwd, &seat_home), &deps);
    assert_eq!(hit.native_id.as_deref(), Some(PI_NEW), "{hit:?}");
    let listed = list_engine_session_ids_default("pi", &list_ctx(&cwd, &seat_home), &deps);
    assert!(listed.iter().any(|i| i == PI_NEW), "{listed:?}");
    assert!(listed.iter().any(|i| i == PI_OTHER), "{listed:?}");
}

const KIMI_LOCK_NEW: &str = "33333333-4444-5555-6666-777777777777";
const KIMI_WIRE: &str = "44444444-5555-6666-7777-888888888888";
const KIMI_INDEX: &str = "55555555-6666-7777-8888-999999999999";
const KIMI_INDEX_PREFIXED: &str = "66666666-7777-8888-9999-aaaaaaaaaaaa";
const KIMI_OTHER_LOCK: &str = "77777777-8888-9999-aaaa-bbbbbbbbbbbb";

#[test]
fn c1475_s1_kimi_lock_cwd_lookup_and_list_sources() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seat_home = dir.path().join("seat-home");
    let host_home = dir.path().join("host-home");
    let cwd = dir.path().join("proj-work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let cwd_s = cwd.to_string_lossy();
    let kimi_home = seat_home.join(".kimi-code");
    // Loose locks: cwd-matching target + interference elsewhere.
    write_file(
        &kimi_home.join("locks").join("sessions").join(format!("{KIMI_LOCK_NEW}.lock")),
        &format!("{{\"sessionId\":\"{KIMI_LOCK_NEW}\",\"workDir\":\"{cwd_s}\"}}\n"),
    );
    write_file(
        &kimi_home.join("locks").join("sessions").join(format!("{KIMI_OTHER_LOCK}.lock")),
        "{\"sessionId\":\"77777777-8888-9999-aaaa-bbbbbbbbbbbb\",\"workDir\":\"/elsewhere\"}\n",
    );
    // Wire dir session.
    write_bytes(
        &kimi_home
            .join("sessions")
            .join("wd-a")
            .join(KIMI_WIRE)
            .join("agents")
            .join("main")
            .join("wire.jsonl"),
        b"{}\n",
    );
    // Session index rows (one prefixed id normalizes to bare form).
    write_file(
        &kimi_home.join("session_index.jsonl"),
        &format!(
            "{{\"sessionId\":\"{KIMI_INDEX}\",\"sessionDir\":\"{}\",\"workDir\":\"/elsewhere\"}}\n{{\"sessionId\":\"session_{KIMI_INDEX_PREFIXED}\",\"sessionDir\":\"{}\",\"workDir\":\"/elsewhere\"}}\n",
            kimi_home.join("sessions/wd-b").to_string_lossy(),
            kimi_home.join("sessions/wd-c").to_string_lossy()
        ),
    );
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&host_home, &calls, obs_old());
    let hit = lookup_native_id_by_cwd_default("kimi", &lookup_ctx(&cwd, &seat_home), &deps);
    assert_eq!(hit.native_id.as_deref(), Some(KIMI_LOCK_NEW), "{hit:?}");
    let listed = list_engine_session_ids_default("kimi", &list_ctx(&cwd, &seat_home), &deps);
    for want in [KIMI_LOCK_NEW, KIMI_WIRE, KIMI_INDEX, KIMI_INDEX_PREFIXED, KIMI_OTHER_LOCK] {
        assert!(listed.iter().any(|i| i == want), "missing {want}: {listed:?}");
    }
    assert!(
        !listed.iter().any(|i| i == &format!("session_{KIMI_INDEX_PREFIXED}")),
        "prefixed twin must be normalized away: {listed:?}"
    );
}

#[test]
fn c1475_s1_capture_never_blind_picks_ambiguous_listing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut obs = obs_old();
    obs.fg_argv = String::new();
    obs.cwd = Some(dir.path().to_string_lossy().to_string());
    let mut deps = base_deps(&home, &calls, obs);
    deps.extract_id_from_argv = Some(Arc::new(|_, _| None));
    deps.lookup_native_id = Some(Arc::new(|_, _| NativeIdLookupOutcome {
        native_id: None,
        how: Some("strict miss".to_string()),
    }));
    // Ambiguous: two new candidates beyond old -> timeout, never first.
    let listed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![
        "sess-old".to_string(),
        "hist-a".to_string(),
        "hist-b".to_string(),
    ]));
    let listed_c = Arc::clone(&listed);
    deps.list_engine_session_ids = Some(Arc::new(move |_, _| listed_c.lock().expect("listed").clone()));
    let out = capture_new_native_id(
        &deps,
        "t-leader",
        "claude",
        Some("sess-old"),
        dir.path(),
        &noop_log(),
        None,
    );
    assert!(!out.ok, "{out:?}");
    assert!(out.id.is_none(), "{out:?}");
    assert!(
        out.reason.as_deref().unwrap_or_default().contains("session_listing_ambiguous"),
        "{out:?}"
    );
    // Unambiguous after snapshot exclusion -> single candidate wins.
    *listed.lock().expect("listed") = vec![
        "sess-old".to_string(),
        "hist-a".to_string(),
        "sess-new".to_string(),
    ];
    let exclude: HashSet<String> = HashSet::from(["hist-a".to_string()]);
    let out2 = capture_new_native_id(
        &deps,
        "t-leader",
        "claude",
        Some("sess-old"),
        dir.path(),
        &noop_log(),
        Some(&exclude),
    );
    assert!(out2.ok, "{out2:?}");
    assert_eq!(out2.id.as_deref(), Some("sess-new"));
}

#[test]
fn c1475_s1_revive_isolated_argv_main_line_resolves() {
    let dir = tempfile::tempdir().expect("tempdir");
    let inst = dir.path().join("inst");
    let script = inst.join("run-session.sh");
    write_file(&script, "exec claude\n");
    // Script only on the MAIN argv line (fg_argv empty): the heal
    // call sites now pass the real argv join, so the resolver sees it.
    let obs = IsolatedObs {
        engine: Some("claude".into()),
        native_id: Some("sess-1".into()),
        labels: BTreeMap::new(),
        argv: format!("bash {}", script.to_string_lossy()),
        fg_argv: String::new(),
    };
    let r = resolve_isolated_revive_command(&obs, Some("fallback".into()), None);
    assert!(r.isolated, "{r:?}");
    assert_eq!(r.script_path.as_deref(), Some(script.as_path()));
}

// ---------------------------------------------------------------------------
// §2 concurrency, force spawn, surgery guard
// ---------------------------------------------------------------------------

#[test]
fn c1475_s2_exec_concurrent_second_launch_rotate_in_progress() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(&root, ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    type ExecGate = (Mutex<(bool, bool, usize)>, Condvar);
    let gate: Arc<ExecGate> = Arc::new((Mutex::new((false, false, 0)), Condvar::new()));
    let gate_c = Arc::clone(&gate);
    deps.spawn_detached_worker_fn = Some(Arc::new(move |req: &DetachedWorkerReq| {
        let (state, cvar) = &*gate_c;
        let mut g = state.lock().expect("gate");
        g.2 += 1;
        g.0 = true;
        cvar.notify_all();
        while !g.1 {
            g = cvar.wait(g).expect("gate wait");
        }
        // C1490 §I.5 + C1501 §I.1: fake worker reports adoption
        // for this launch's nonce before returning.
        let _ = rotate_lock::mark_worker_adopted(
            &req.root,
            &req.role,
            req.worker_nonce.as_deref().unwrap_or(""),
            codinghub_lifecycle::traits::now_ms(),
        );
        Ok(424_242)
    }));
    write_lock(
        &root,
        "leader",
        json!({"phase": "preparing", "pid": std::process::id() as i64, "mode": "auto", "oldNativeId": "sess-leader", "hcTerm": "t-leader", "engine": "claude", "startedAt": T0}),
    );
    write_file(&pending_path(&root, "leader"), VALID_PENDING);
    let params = params_for(&root, "leader", RotateCaller::human(), CmdOpts::default());
    let deps1 = deps.clone();
    let params1 = params.clone();
    let first = std::thread::spawn(move || cmd_exec(&params1, &deps1, &noop_log()));
    // Wait until the first launch is inside the spawner (slot held).
    {
        let (state, cvar) = &*gate;
        let mut g = state.lock().expect("gate");
        while !g.0 {
            let (ng, _) = cvar
                .wait_timeout(g, std::time::Duration::from_secs(10))
                .expect("gate timeout wait");
            g = ng;
            if !g.0 {
                panic!("first exec never reached the spawner");
            }
        }
    }
    // Second concurrent launch against the same seat.
    let err = cmd_exec(&params, &deps, &noop_log()).expect_err("second exec must be refused");
    assert_eq!(err.wire_code.as_deref(), Some("rotate_in_progress"), "{err:?}");
    assert_eq!(err.code, 5, "{err:?}");
    // Release the first launch.
    {
        let (state, cvar) = &*gate;
        let mut g = state.lock().expect("gate");
        g.1 = true;
        cvar.notify_all();
    }
    let outcome = first.join().expect("first thread").expect("first exec spawns");
    assert!(outcome.started, "{outcome:?}");
    assert_eq!(outcome.pid, Some(424_242));
    let spawns = gate.0.lock().expect("gate").2;
    assert_eq!(spawns, 1, "exactly one surgery spawn");
}

#[test]
fn c1475_s2_force_default_spawns_worker_and_returns_started_pid() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    // agy leader skips the implicit-profile precheck gate.
    write_roster(&root, ROSTER_AGY);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    let spawns = Arc::new(AtomicUsize::new(0));
    let spawns_c = Arc::clone(&spawns);
    deps.spawn_detached_worker_fn = Some(Arc::new(move |req: &DetachedWorkerReq| {
        spawns_c.fetch_add(1, Ordering::SeqCst);
        assert_eq!(req.role, "leader");
        // C1490 §I.5 + C1501 §I.1/§I.2: fake worker reports
        // adoption for this launch's nonce and stamps its own
        // (fake) pid itself — the launcher never writes it back.
        let _ = rotate_lock::mark_worker_adopted(
            &req.root,
            &req.role,
            req.worker_nonce.as_deref().unwrap_or(""),
            codinghub_lifecycle::traits::now_ms(),
        );
        let _ = rotate_lock::write_rotate_lock(
            &req.root,
            &req.role,
            &json!({"pid": 424_243}),
        );
        Ok(424_243)
    }));
    let params = params_for(&root, "leader", RotateCaller::human(), CmdOpts::default());
    let outcome = cmd_force(&params, &deps, &noop_log()).expect("force spawns detached worker");
    assert!(outcome.started, "{outcome:?}");
    assert_eq!(outcome.pid, Some(424_243));
    let stdout = outcome.stdout.expect("stdout");
    assert!(stdout.contains("脱离拉起（pid=424243）"), "{stdout}");
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("force lock present");
    assert_eq!(lock.get("mode").and_then(Value::as_str), Some("force"));
    assert_eq!(lock.get("pid").and_then(Value::as_i64), Some(424_243));
    assert_eq!(lock.get("phase").and_then(Value::as_str), Some("preparing"));
}

#[test]
fn c1475_s2_surgery_guard_renews_within_ttl() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    deps.env.insert("ROTATE_PTY_LOCK_RENEW_MS".to_string(), "30".to_string());
    let term = "t-c1475-guard-renew";
    let guard = SurgeryTerminalGuard::acquire(&deps, term, "leader").expect("guard acquired");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let acquires = calls
            .lock()
            .expect("calls")
            .iter()
            .filter(|c| c.contains("codinghub.pty_lock=rotate-surgery"))
            .count();
        if acquires >= 2 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "renewer never re-acquired: {acquires}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    drop(guard);
}

#[test]
fn c1475_s2_surgery_guard_never_releases_foreign_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    deps.env.insert("ROTATE_PTY_LOCK_RENEW_MS".to_string(), "0".to_string());
    // Pane labels now prove somebody else owns the lock.
    let mut foreign = obs_old();
    foreign.labels = BTreeMap::from([
        ("codinghub.pty_lock".to_string(), "other-owner".to_string()),
        ("codinghub.pty_lock_msg".to_string(), "someone else".to_string()),
        ("codinghub.pty_lock_at".to_string(), "999999999".to_string()),
    ]);
    deps.hc_get = Some(Arc::new(move |_term: &str| foreign.clone()));
    let term = "t-c1475-guard-foreign";
    let guard = SurgeryTerminalGuard::acquire(&deps, term, "leader").expect("guard acquired");
    drop(guard);
    let seen = calls.lock().expect("calls").clone();
    assert!(
        seen.iter().any(|c| c.contains("codinghub.pty_lock=rotate-surgery")),
        "acquire wrote our label: {seen:?}"
    );
    assert!(
        !seen.iter().any(|c| c.contains("codinghub.pty_lock= codinghub.pty_lock_msg=")),
        "foreign lock must be left untouched on drop: {seen:?}"
    );
}

// ---------------------------------------------------------------------------
// §3 failure propagation
// ---------------------------------------------------------------------------

#[test]
fn c1475_s3_adopt_label_failure_is_reported_not_success() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(&root, ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut obs = obs_old();
    obs.fg_argv = "claude --resume sess-new-999".to_string();
    let mut deps = base_deps(&home, &calls, obs);
    // Fail ONLY the lifecycle=rotating write (finalize's own label
    // writes succeed, so cmd_adopt reaches its final label step).
    let calls_hc = Arc::clone(&calls);
    deps.hc = Some(Arc::new(move |args: &[String], _t: i64| {
        calls_hc
            .lock()
            .expect("calls")
            .push(format!("hc:{}", args.join(" ")));
        if args.iter().any(|a| a == "codinghub.lifecycle=rotating") {
            HcResult::fail("label boom")
        } else {
            HcResult::ok("")
        }
    }));
    write_lock(
        &root,
        "leader",
        json!({"phase": "switching", "pid": std::process::id() as i64, "mode": "auto", "engine": "claude", "oldNativeId": "sess-leader", "hcTerm": "t-leader", "target": {"engine": "claude"}}),
    );
    let params = params_for(&root, "leader", RotateCaller::human(), CmdOpts::default());
    let err = cmd_adopt(&params, &deps, &noop_log()).expect_err("adopt label failure must error");
    assert_eq!(err.code, 7, "{err:?}");
    assert!(err.message.contains("adopt 收尾失败"), "{}", err.message);
    assert!(err.message.contains("hc label"), "{}", err.message);
    // Finalize did land the roster writeback before the label step.
    let roster_text = std::fs::read_to_string(root.join("ledger").join("roster.md")).expect("roster");
    assert!(roster_text.contains("sess-new-999"), "{roster_text}");
}

#[test]
fn c1475_s3_finalize_roster_writeback_failure_blocks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(&root, ROSTER_TWO);
    write_lock(
        &root,
        "leader",
        json!({"phase": "switching", "pid": std::process::id() as i64, "mode": "auto", "engine": "claude", "oldNativeId": "sess-leader", "hcTerm": "t-leader"}),
    );
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&home, &calls, obs_old());
    let handoff_dir = root.join("work").join("handoffs").join("leader");
    std::fs::create_dir_all(&handoff_dir).expect("handoff dir");
    let ledger_dir = root.join("ledger");
    set_dir_readonly(&ledger_dir, true);
    let outcome = finalize_captured_session(
        &FinalizeCapturedParams {
            root: root.clone(),
            role: "leader".to_string(),
            term: "t-leader".to_string(),
            engine: "claude".to_string(),
            launch_engine: "claude".to_string(),
            cross_engine: false,
            explicit_agent_choice: false,
            iso1: None,
            extra_args: Vec::new(),
            handoff_dir,
            old_id8: "sess-lea".to_string(),
            new_id: "sess-new-999".to_string(),
            ..Default::default()
        },
        &deps,
        &noop_log(),
    );
    set_dir_readonly(&ledger_dir, false);
    assert!(!outcome.ok, "{outcome:?}");
    assert_eq!(outcome.exit_code, 7);
    let reason = outcome.reason.expect("reason");
    assert!(reason.contains("roster"), "{reason}");
    let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("lock present");
    assert_eq!(lock.get("blocked"), Some(&Value::Bool(true)), "{lock}");
}

#[test]
fn c1475_s3_transition_mail_checked_surfaces_write_failure() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let queue_dir = root.join("work").join("mail").join("leader").join("queue");
    write_file(
        &queue_dir.join("m1.json"),
        "{\"id\":\"m1\",\"state\":\"queued\",\"from\":\"peer\",\"to\":\"leader\",\"body\":\"x\"}",
    );
    let patch = json!({"state": "delivered"});
    // Happy path first.
    let ok = rotate_lock::transition_mail_checked(&root, "leader", "m1", &patch, None)
        .expect("patch ok");
    assert!(ok.is_some());
    // Read-only queue dir: atomic tmp+rename must fail, and the
    // checked form surfaces Err instead of a flattened None.
    set_dir_readonly(&queue_dir, true);
    let res = rotate_lock::transition_mail_checked(&root, "leader", "m1", &patch, None);
    set_dir_readonly(&queue_dir, false);
    assert!(res.is_err(), "{res:?}");
}

#[test]
fn c1475_s3_transition_to_rotating_blocked_setter_failure_not_ledgered() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    std::fs::create_dir_all(&root).expect("root");
    let member = RosterMember::new(
        "leader", "leader", "claude", "t-leader", "sess-leader", "—", "—", "local", "在岗", "",
    );
    let send = |_to: &str, _args: &[String]| None;
    // A valid pre-existing lock (pid+phase) for the merge write.
    write_lock(
        &root,
        "leader",
        json!({"phase": "switching", "pid": std::process::id() as i64, "mode": "auto", "startedAt": T0}),
    );
    // Setter refuses -> no ledger event, machine state stays unblocked.
    let mut deps = WatchdogDeps::new(
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    );
    deps.set_lifecycle = Some(Arc::new(|_term: &str, _v: &str| false));
    let mut st = json!({});
    let mut ledger = WatchdogLedger::default();
    transition_to_rotating_blocked(
        &member,
        &mut st,
        &mut ledger,
        "deadlock",
        &root,
        T0,
        &deps,
        &send,
    );
    assert_ne!(st.get("rotateBlocked"), Some(&Value::Bool(true)), "{st}");
    assert!(ledger.events.is_empty(), "{:?}", ledger.events);
    // Setter lands -> blocked booked exactly once.
    deps.set_lifecycle = Some(Arc::new(|_term: &str, _v: &str| true));
    transition_to_rotating_blocked(
        &member,
        &mut st,
        &mut ledger,
        "deadlock",
        &root,
        T0,
        &deps,
        &send,
    );
    assert_eq!(st.get("rotateBlocked"), Some(&Value::Bool(true)));
    assert!(
        ledger.events.iter().any(|e| e.contains("会话新生阻塞")),
        "{:?}",
        ledger.events
    );
    let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("lock");
    assert_eq!(lock.get("blocked"), Some(&Value::Bool(true)));
}

// Revive corpse-reuse harness (mirrors block3 fixtures).

#[derive(Default, Clone)]
struct FakeReviveTerminalIo {
    calls: Arc<Mutex<Vec<String>>>,
    start_addr: Option<String>,
    start_name: Option<String>,
}

impl FakeReviveTerminalIo {
    fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            start_addr: Some("a-new".to_string()),
            start_name: Some("leader".to_string()),
        }
    }
}

impl TerminalIo for FakeReviveTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_terminal(&self, _term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(None)
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Err(CoreRpcError::internal("no screen"))
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.calls
            .lock()
            .expect("calls")
            .push(format!("write:{term}:{text}"));
        Ok(())
    }
    fn start_terminal(
        &self,
        req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        Ok(TerminalStartOutcome {
            terminal: Some(TerminalSnapshot {
                role: req.role.clone(),
                name: self.start_name.clone(),
                hc_term: req.role.clone(),
                address: self.start_addr.clone(),
                engine: req.engine.clone().unwrap_or_default(),
                live: true,
                ..Default::default()
            }),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        })
    }
    fn stop_terminal(&self, _term: &str) -> Result<(), CoreRpcError> {
        Ok(())
    }
}

fn rv_member() -> RosterMember {
    RosterMember::new(
        "leader", "leader", "claude", "t-leader", "sess-leader", "—", "—", "local", "在岗", "",
    )
}

fn rv_obs_live(fg: &[&str], labels: &[(&str, &str)], fg_pid: Option<i64>) -> TerminalObservation {
    TerminalObservation {
        error: false,
        not_found: false,
        state: Some("live".to_string()),
        status_present: false,
        status_state: None,
        status_msg: String::new(),
        status_app: None,
        status_ms: None,
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        fg_pid,
        pid: Some(555),
        cwd: None,
        argv: Vec::new(),
        fg_argv: fg.iter().map(|s| s.to_string()).collect(),
        address: None,
        name: None,
        screen: None,
    }
}

fn rv_dead_obs() -> TerminalObservation {
    TerminalObservation {
        error: true,
        state: Some("dead".to_string()),
        ..Default::default()
    }
}

fn rv_corpse(name: Option<&str>, addr: Option<&str>, cwd: &str, fg: &str, labels: &[(&str, &str)]) -> CorpseTerminal {
    CorpseTerminal {
        name: name.map(str::to_string),
        address: addr.map(str::to_string),
        cwd: Some(cwd.to_string()),
        state: Some("live".to_string()),
        fg_argv: fg.to_string(),
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

fn rv_heal_ctx(root: &Path, home: &Path, fake: Arc<FakeReviveTerminalIo>) -> HealContext {
    let mut ctx = HealContext::new(fake as Arc<dyn TerminalIo>, true);
    ctx.root = root.to_path_buf();
    ctx.members = vec![rv_member()];
    ctx.env = Some(env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", &home.to_string_lossy()),
    ]));
    ctx.home_dir = Some(home.to_path_buf());
    ctx.proc_root = root.join("proc");
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.resolve_runtime = Some(Arc::new(|_, _, _| RuntimeOverride {
        reason: Some("unreadable".to_string()),
        ..Default::default()
    }));
    ctx.list_corpses = Some(Arc::new(Vec::new));
    ctx
}

#[test]
fn c1475_s3_corpse_reuse_roster_failure_not_booked_healed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster(
        &root,
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n",
    );
    let fake = Arc::new(FakeReviveTerminalIo::new());
    let mut ctx = rv_heal_ctx(&root, &home, fake);
    let root_s = root.to_string_lossy().to_string();
    ctx.list_corpses = Some(Arc::new(move || {
        vec![rv_corpse(
            // Name differs from the roster term, so reuse must
            // rewrite the roster mapping (the failure point).
            Some("t-leader-new"),
            Some("a-corpse"),
            &root_s,
            "bash",
            &[("codinghub.role", "leader")],
        )]
    }));
    let calls = Arc::new(Mutex::new(0usize));
    let calls2 = calls.clone();
    ctx.get_terminal = Some(Arc::new(move |term| {
        let mut n = calls2.lock().expect("calls");
        *n += 1;
        if term == "a-corpse" && *n <= 2 {
            Some(rv_obs_live(&["bash"], &[("codinghub.role", "leader")], Some(777)))
        } else {
            let mut g = rv_obs_live(&["claude"], &[], Some(778));
            g.status_present = true;
            g.status_state = Some("working".to_string());
            Some(g)
        }
    }));
    ctx.set_label = Some(Arc::new(|_, _, _| {
        codinghub_lifecycle::LabelSetResult::success()
    }));
    let obs = ReviveMemberObs {
        member: rv_member(),
        g: rv_dead_obs(),
        core_seat_state: None,
        resume_runtime: None,
    };
    let ledger_dir = root.join("ledger");
    set_dir_readonly(&ledger_dir, true);
    let outcome = heal_member(&obs, &ctx).expect("heal runs");
    set_dir_readonly(&ledger_dir, false);
    assert!(!outcome.ok, "roster rewrite failure must not book healed: {outcome:?}");
    assert_eq!(outcome.reason, "roster_rewrite_failed", "{outcome:?}");
}

#[test]
fn c1475_s3_rotate_action_logs_land_in_rotate_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster(&root, ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&home, &calls, obs_old());
    write_lock(
        &root,
        "leader",
        json!({"phase": "switching", "pid": std::process::id() as i64, "mode": "auto", "engine": "claude", "startedAt": T0, "oldNativeId": "sess-leader", "hcTerm": "t-leader"}),
    );
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    )
    .with_rotate_deps(deps);
    let human = human_caller(None);
    let result = service
        .rotate_trigger(
            Some(&human),
            &RotateTriggerParams {
                role: Some("leader".to_string()),
                mode: Some("cancel".to_string()),
                ..Default::default()
            },
        )
        .expect("trigger cancel");
    assert_eq!(result.get("ok").and_then(Value::as_bool), Some(true));
    let log_path = root
        .join("work")
        .join("handoffs")
        .join("leader")
        .join("rotate.log");
    let text = std::fs::read_to_string(&log_path)
        .unwrap_or_else(|e| panic!("rotate.log must exist ({e}): {log_path:?}"));
    assert!(!text.trim().is_empty(), "rotate.log must carry the action lines: {text}");
}

// ---------------------------------------------------------------------------
// §4 startup / active / capabilities / pi cleanup / panel timeout / omp
// ---------------------------------------------------------------------------

fn startup_fixture(root: &Path, warn_enabled: bool) {
    write_roster(
        root,
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n",
    );
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    write_file(
        &root.join("work").join("runtime").join("rotate-overlimit.json"),
        "{\"v\":1,\"seats\":{\"leader\":{\"role\":\"leader\",\"tier\":\"require\",\"requireSentAtMs\":1,\"lastRatio\":1.5,\"thresholdBytes\":100,\"lastMeasuredBytes\":150,\"metricLabel\":\"x\"}}}", 
    );
    write_file(
        &root.join("work").join("mail").join("leader").join("queue").join("m-held.json"),
        "{\"id\":\"m-held\",\"state\":\"queued\",\"holdReason\":\"awaiting_rotate\",\"holdSince\":1,\"from\":\"peer\",\"to\":\"leader\",\"body\":\"held\"}",
    );
    write_file(
        &root.join("rotate-settings.json"),
        &format!("{{\"warnEnabled\":{warn_enabled}}}"),
    );
}

fn startup_service(root: &Path, extra_env: &[(&str, &str)]) -> LifecycleService {
    let registry = root.join("registry.json");
    write_file(
        &registry,
        &format!(
            "{{\"version\":2,\"projects\":[{{\"dir\":\"{}\"}}]}}",
            root.to_string_lossy()
        ),
    );
    let mut env = env_map(&[
        ("HOME", &root.join("home").to_string_lossy()),
        ("WATCHDOG_PROC_ROOT", &root.join("proc").to_string_lossy()),
    ]);
    for (k, v) in extra_env {
        env.insert(k.to_string(), v.to_string());
    }
    let service = LifecycleService::new(
        root.to_path_buf(),
        root.join("rotate-settings.json"),
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    )
    .with_registry_path(registry)
    .with_watchdog_env(env);
    service.loop_switches().set_watchdog_ticker_enabled(true);
    service
}

fn held_letter_hold_reason(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(
        root.join("work")
            .join("mail")
            .join("leader")
            .join("queue")
            .join("m-held.json"),
    )
    .ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("holdReason").and_then(Value::as_str).map(str::to_string)
}

#[test]
fn c1475_s4_startup_hooks_warn_on_holds_warn_off_and_v2_off_release() {
    // warn ON + V2 on: holds stay.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        startup_fixture(&root, true);
        let service = startup_service(&root, &[]);
        let out = service.run_startup_hooks(&root);
        assert!(!out.overlimit_released, "{out:?}");
        assert!(
            out.skipped.iter().any(|s| s == "overlimit_release_warn_enabled"),
            "{out:?}"
        );
        assert_eq!(held_letter_hold_reason(&root).as_deref(), Some("awaiting_rotate"));
    }
    // warn OFF: startup releases.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        startup_fixture(&root, false);
        let service = startup_service(&root, &[]);
        let out = service.run_startup_hooks(&root);
        assert!(out.overlimit_released, "{out:?}");
        assert!(out.released >= 1, "{out:?}");
        assert_ne!(held_letter_hold_reason(&root).as_deref(), Some("awaiting_rotate"));
    }
    // warn ON but V2 disabled via env: reminder is off, releases.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        startup_fixture(&root, true);
        let service = startup_service(&root, &[("CODINGHUB_ROTATE_OVERLIMIT_V2", "0")]);
        let out = service.run_startup_hooks(&root);
        assert!(out.overlimit_released, "{out:?}");
        assert!(out.released >= 1, "{out:?}");
    }
}

#[test]
fn c1475_s4_rotate_active_all_projects_locks_and_rotate_failed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let proj_a = dir.path().join("proj-a");
    let proj_b = dir.path().join("proj-b");
    let home = dir.path().join("home");
    let roster_a = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n";
    let roster_b = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| supervisor | supervisor | claude | t-supervisor | sess-sup | — | — | local | 在岗 | |\n";
    write_roster(&proj_a, roster_a);
    write_roster(&proj_b, roster_b);
    write_lock(
        &proj_a,
        "leader",
        json!({"phase": "rotate_failed", "pid": std::process::id() as i64, "mode": "auto", "engine": "claude", "startedAt": T0, "oldNativeId": "sess-leader", "hcTerm": "t-leader"}),
    );
    write_lock(
        &proj_b,
        "supervisor",
        json!({"phase": "preparing", "pid": std::process::id() as i64, "mode": "auto", "engine": "claude", "startedAt": T0, "oldNativeId": "sess-sup", "hcTerm": "t-supervisor"}),
    );
    let registry = dir.path().join("registry.json");
    write_file(
        &registry,
        &format!(
            "{{\"version\":2,\"projects\":[{{\"dir\":\"{}\"}},{{\"dir\":\"{}\"}}]}}",
            proj_a.to_string_lossy(),
            proj_b.to_string_lossy()
        ),
    );
    let now = codinghub_lifecycle::traits::now_ms();
    let mut leader_obs = obs_old();
    leader_obs.address = Some("addr-t-leader".to_string());
    leader_obs.labels.insert("codinghub.pty_lock".to_string(), "rotate-surgery".to_string());
    leader_obs.labels.insert("codinghub.pty_lock_msg".to_string(), "rotate surgery leader".to_string());
    leader_obs.labels.insert("codinghub.pty_lock_at".to_string(), now.to_string());
    let mut sup_obs = obs_old();
    sup_obs.address = Some("addr-t-supervisor".to_string());
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, leader_obs.clone());
    deps.hc_get = Some(Arc::new(move |term: &str| {
        if term == "t-supervisor" {
            sup_obs.clone()
        } else {
            leader_obs.clone()
        }
    }));
    let service = LifecycleService::new(
        proj_a.clone(),
        proj_a.join("rotate-settings.json"),
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    )
    .with_registry_path(registry)
    .with_rotate_deps(deps);
    let human = human_caller(Some(proj_a.clone()));
    let active = service
        .rotate_active(Some(&human), &RotateActionParams::default())
        .expect("rotate active");
    let roles: Vec<String> = active
        .active
        .iter()
        .filter_map(|i| i.role.clone().flatten())
        .collect();
    assert!(roles.iter().any(|r| r == "leader"), "{roles:?}");
    assert!(roles.iter().any(|r| r == "supervisor"), "registered project B scanned: {roles:?}");
    let leader_item = active
        .active
        .iter()
        .find(|i| i.role.clone().flatten().as_deref() == Some("leader"))
        .expect("leader item");
    assert_eq!(
        leader_item.lifecycle.clone().flatten().as_deref(),
        Some("rotating_blocked"),
        "{leader_item:?}"
    );
    assert_eq!(
        leader_item.phase.clone().flatten().as_deref(),
        Some("rotate_failed")
    );
    assert!(
        active
            .locks
            .iter()
            .any(|l| l.hc_term.clone().flatten().as_deref() == Some("t-leader")),
        "PTY locks really collected: {:?}",
        active.locks
    );
}

#[test]
fn c1475_s4_capabilities_default_snapshot_path_fallback() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    let panel_dir = dir.path().join("panel-data");
    write_file(
        &panel_dir.join("rotate-capabilities.json"),
        "{\"updatedAt\": 777, \"agents\": [{\"id\": \"agy\"}, {\"id\": \"codex\"}]}",
    );
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    deps.capabilities_fetch = None;
    deps.capabilities_snapshot_path = None;
    deps.env.insert(
        "AGENT_PANEL_DATA_DIR".to_string(),
        panel_dir.to_string_lossy().to_string(),
    );
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    )
    .with_rotate_deps(deps);
    let human = human_caller(None);
    let caps = service.rotate_capabilities(Some(&human)).expect("capabilities");
    assert_eq!(caps.agents.len(), 2, "{caps:?}");
    assert_eq!(caps.updated_at, Some(Some(json!(777))));
}

#[test]
fn c1475_s4_pi_cleanup_default_candidate_dirs_from_seat_home() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seat_home = dir.path().join("seat-home");
    let host_home = dir.path().join("host-home");
    let sid = "pi-old-session-1";
    let proj_dir = seat_home
        .join(".pi")
        .join("agent")
        .join("sessions")
        .join("--some-proj--");
    // Companion dir named by an exact matching stem + the jsonl itself.
    write_file(&proj_dir.join(format!("2026-01-01_{sid}").as_str()).join("payload.json"), "{}");
    write_file(&proj_dir.join(format!("2026-01-01_{sid}.jsonl")), "{}\n");
    write_file(&proj_dir.join("2026-01-01_other-session-9").join("payload.json"), "{}");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&host_home, &calls, obs_old());
    let ctx = PiCleanupCtx {
        pid: None,
        home: Some(seat_home.clone()),
        sessions_dir: None,
        proc_root: Some(host_home.join("proc-fake")),
        known_stems: Vec::new(),
    };
    let outcome = pi_cleanup_default(sid, &ctx, &deps);
    assert!(
        outcome.removed_dirs.iter().any(|d| d.contains(sid)),
        "default candidate dir must find the seat-home sessions: {outcome:?}"
    );
    assert!(
        proj_dir.join("2026-01-01_other-session-9").exists(),
        "interference stem untouched"
    );
}

#[test]
fn c1475_s4_panel_unix_http_drip_respects_total_timeout() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().expect("tempdir");
    let sock_path = dir.path().join("panel.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock_path).expect("bind panel sock");
    let server_sock = sock_path.clone();
    let server = std::thread::spawn(move || {
        let _ = server_sock;
        if let Ok((mut stream, _)) = listener.accept() {
            // Read the request head, then drip one byte every 100ms
            // without ever completing a response.
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            for _ in 0..30 {
                if stream.write_all(b"x").is_err() {
                    break;
                }
                let _ = stream.flush();
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    });
    let started = std::time::Instant::now();
    let res = panel_unix_http(&sock_path, "DELETE", "/sessions/x", None, &[], 300);
    let elapsed = started.elapsed();
    assert!(res.is_err(), "dripping server must time out: {res:?}");
    assert!(
        elapsed >= std::time::Duration::from_millis(250),
        "timeout budget not honored (too fast): {elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(4),
        "total deadline exceeded (per-read reset?): {elapsed:?}"
    );
    let _ = server.join();
}

#[test]
fn c1475_s4_omp_guard_helper_and_default_context_none() {
    // Default HealContext leaves both seams None (caller-injected only).
    let ctx = HealContext::new(
        Arc::new(FakeTerminalIo::default()) as Arc<dyn TerminalIo>,
        true,
    );
    assert!(ctx.capture_omp_snapshot.is_none());
    assert!(ctx.restore_omp_snapshot.is_none());
    // Guard truth table (JS revive.mjs formula).
    assert!(!omp_guard_enabled(None, false, true, true));
    assert!(omp_guard_enabled(None, true, true, true), "injected capture enables");
    assert!(omp_guard_enabled(Some(true), false, true, true), "explicit switch enables");
    assert!(!omp_guard_enabled(Some(false), false, true, true));
    assert!(omp_guard_enabled(None, false, false, false), "no HC_BIN and no injected hc enables");
    assert!(!omp_guard_enabled(None, false, false, true));
}

// ---------------------------------------------------------------------------
// §4 watchdog four-segment isolation
// ---------------------------------------------------------------------------

fn wd_live_obs() -> TerminalObservation {
    TerminalObservation {
        error: false,
        not_found: false,
        state: Some("live".to_string()),
        status_present: true,
        status_state: Some("idle".to_string()),
        status_msg: String::new(),
        status_app: None,
        status_ms: None,
        labels: BTreeMap::new(),
        fg_pid: Some(4242),
        pid: Some(4242),
        cwd: None,
        argv: Vec::new(),
        fg_argv: vec!["claude".to_string()],
        address: None,
        name: None,
        screen: Some("hello screen".to_string()),
    }
}

#[test]
fn c1475_s4_watchdog_four_segment_panics_are_isolated() {
    let now: i64 = 1_767_243_600_000;
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    write_roster(
        &root,
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | ? | — | — | local | 在岗 | |\n",
    );
    std::fs::create_dir_all(root.join("work").join("status")).expect("status dir");
    std::fs::create_dir_all(root.join("work").join("runtime")).expect("runtime dir");
    std::fs::create_dir_all(root.join("proc")).expect("proc");

    let mut deps = WatchdogDeps::new(
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    );
    deps.get_observation = Some(Arc::new(|_member: &RosterMember| wd_live_obs()));
    deps.needs_heal = Some(Arc::new(|_, _, _| false));
    deps.lookup_native_id = Some(Arc::new(|_req: &LookupNativeIdRequest| {
        panic!("lookup boom")
    }));
    deps.extract_native_id = Some(Arc::new(|_, _| panic!("extract boom")));
    deps.half_dead_match = Some(Arc::new(|_, _| panic!("half-dead boom")));
    deps.send_typed_fn = Some(Arc::new(|_to: &str, _args: &[String]| {
        Some("knock-1".to_string())
    }));

    let mut env = env_map(&[
        ("CODINGHUB_STATE_FOR_WATCHDOG", "legacy"),
        ("HOME", &dir.path().join("home").to_string_lossy()),
    ]);
    env.insert("WATCHDOG_NOW_MS".to_string(), now.to_string());
    let roster_parsed = roster::parse_roster(&root).expect("roster");
    let mut ctx = WatchdogTickContext {
        root: root.clone(),
        roster: roster_parsed,
        is_s_mode: false,
        now_ms: now,
        env,
        proc_root: root.join("proc"),
        rotate_settings_path: None,
        rotate_settings_override: Some(RotateSettings::default()),
        health_probe_log_path: Some(root.join("health-probe.log")),
        health_probe_port: Some("7320".to_string()),
    };
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
    let ledger_text =
        std::fs::read_to_string(root.join("work").join("status").join("watchdog.md"))
            .expect("ledger written");
    for marker in [
        "回填段异常已隔离",
        "半死屏段异常已隔离",
        "超限段异常已隔离",
    ] {
        assert!(ledger_text.contains(marker), "missing {marker}:\n{ledger_text}");
    }
}

// ---------------------------------------------------------------------------
// §5 worker panic finalization
// ---------------------------------------------------------------------------

#[test]
fn c1475_s5_worker_panic_finalizes_releases_keep_and_cleans_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(&root, ROSTER_TWO);
    let term = Arc::new(FakeTerminalIo::default());
    let keeps = Arc::clone(&term.keeps);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = deps_with_terminal(&home, &calls, obs_old(), Arc::clone(&term));
    deps.hc_get = Some(Arc::new(|_term: &str| panic!("hc-get boom")));
    write_lock(
        &root,
        "leader",
        // C1480 §2: the worker entry requires the lock credential
        // (workerNonce + caller) before it will run surgery at all.
        json!({"phase": "preparing", "pid": std::process::id() as i64, "mode": "auto", "engine": "claude", "startedAt": T0, "oldNativeId": "sess-leader", "hcTerm": "t-leader", "workerNonce": "nonce-panic-test", "caller": {"role": "human", "inHc": false, "position": null, "isSubcli": false, "isExternal": false}}),
    );
    let mut params = params_for(&root, "leader", RotateCaller::human(), CmdOpts::default());
    params.worker_nonce = Some("nonce-panic-test".to_string());
    // C1490 §II.3: keep is released on abort only when this
    // surgery enabled it — note it on the shared controller the
    // way the stop-old path would before the panic lands.
    let controller =
        Arc::new(codinghub_lifecycle::rotate::worker::WorkerSignalController::new());
    controller.note_keep_enabled_by_surgery();
    let err = codinghub_lifecycle::rotate::worker::run_detached_rotate_worker_with_signal(
        &params,
        &deps,
        &noop_log(),
        controller,
    )
    .expect_err("worker panic must surface as an error");
    assert_eq!(err.code, 7, "{err:?}");
    assert!(err.message.contains("worker panic"), "{}", err.message);
    // keep released (set_keep false) during abort finalization.
    let seen_keeps = keeps.lock().expect("keeps").clone();
    assert!(
        seen_keeps.iter().any(|(t, k)| t == "t-leader" && !k),
        "keep must be released: {seen_keeps:?}"
    );
    // Panic + abort both land in rotate.log.
    let log_text = std::fs::read_to_string(
        root.join("work").join("handoffs").join("leader").join("rotate.log"),
    )
    .expect("rotate.log");
    assert!(log_text.contains("worker_panic"), "{log_text}");
    assert!(log_text.contains("worker_abort"), "{log_text}");
    // Owned lock cleaned by the abort finalization.
    let lock_now = rotate_lock::read_rotate_lock(&root, "leader");
    assert!(
        lock_now.is_none()
            || lock_now
                .as_ref()
                .and_then(|l| l.get("blocked"))
                .and_then(Value::as_bool)
                == Some(true),
        "lock must be cleaned or terminally blocked: {lock_now:?}"
    );
    let _ = calls_with(&calls, "never");
}
