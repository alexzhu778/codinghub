//! C1717: agy has in-place `/new` disabled even when the model/tier is
//! unchanged, so rotation must fall back to stop-and-relaunch.

use codinghub_lifecycle::rotate::prepare::resolve_rotate_context;
use codinghub_lifecycle::rotate::surgery::{
    ExecSurgeryParams, exec_surgery,
};
use codinghub_lifecycle::rotate::{
    DeliverOutcome, HcResult, LogFn, NativeIdLookupOutcome, RawDeliverOutcome, RotateDeps,
    RotateTermObs, StorageInfo, StopOutcome,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::{MailSender, TerminalIo};
use codinghub_rpc_types::CoreRpcError;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const ROSTER_AGY: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | agy | t-leader | sess-old-agy1 | — | — | local | 在岗 | |\n";
const VALID_PENDING: &str = "# 交接草稿\n\n## 目标与精确断点\n接下来继续修复任务：把门禁补齐。\n\n## 偏好与约定\n偏好：先验证再动手。\n\n## 已改与验证现状\n已修改文件并验证现状通过。\n";

type CallLog = Arc<Mutex<Vec<String>>>;

struct StubTerminalIo;

impl TerminalIo for StubTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_terminal(&self, _term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(None)
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Err(CoreRpcError::internal("no screen".to_string()))
    }
    fn write_terminal(&self, _term: &str, _text: &str) -> Result<(), CoreRpcError> {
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
}

#[derive(Default)]
struct StubMailSender;

impl MailSender for StubMailSender {
    fn send_mail(&self, _req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        Ok(OutboundMailResult {
            mail_id: "mail-test".to_string(),
        })
    }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _project_root: &Path, _to: &str) -> Result<(), MailSendError> {
        Ok(())
    }
}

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

fn write_roster(root: &Path, text: &str) {
    write_file(&root.join("ledger").join("roster.md"), text);
}

fn pending_path(root: &Path, role: &str) -> PathBuf {
    codinghub_lifecycle::rotate::handoff::pending_handoff_path(root, role)
        .expect("pending path")
}

fn advancing_clock() -> Arc<dyn Fn() -> i64 + Send + Sync> {
    let base = Arc::new(AtomicI64::new(1_700_000_000_000));
    Arc::new(move || base.fetch_add(1, Ordering::SeqCst))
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
        fg_argv: "agy --resume sess-old-agy1".to_string(),
        argv: String::new(),
        cwd: Some("/tmp/ch1717-fake-cwd".to_string()),
        ..Default::default()
    }
}

fn obs_new() -> RotateTermObs {
    RotateTermObs {
        error: false,
        state: Some("live".to_string()),
        status: Some(json!({ "state": "idle", "app": "antigravity" })),
        labels: BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        )]),
        pid: Some(987_654),
        fg_pid: Some(987_655),
        fg_argv: "agy".to_string(),
        argv: String::new(),
        cwd: Some("/tmp/ch1717-fake-cwd".to_string()),
        ..Default::default()
    }
}

fn surgery_deps(
    home: &Path,
    calls: &CallLog,
    old_obs: RotateTermObs,
    new_obs: RotateTermObs,
    stop_calls: Arc<AtomicUsize>,
) -> RotateDeps {
    let calls_hc = Arc::clone(calls);
    let mut deps = RotateDeps::new(Arc::new(StubTerminalIo), Arc::new(StubMailSender));
    deps.env = env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", &home.to_string_lossy()),
        ("ROTATE_POLL_MS", "1"),
        ("XDG_RUNTIME_DIR", &home.to_string_lossy()),
    ]);
    deps.hc = Some(Arc::new(move |args: &[String], _timeout: i64| {
        calls_hc
            .lock()
            .expect("calls")
            .push(format!("hc:{}", args.join(" ")));
        HcResult::ok("")
    }));
    let seq = Arc::new(AtomicUsize::new(0));
    let old_c = old_obs;
    let new_c = new_obs;
    deps.hc_get = Some(Arc::new(move |_term: &str| {
        if seq.fetch_add(1, Ordering::SeqCst) < 2 {
            old_c.clone()
        } else {
            new_c.clone()
        }
    }));
    deps.hc_read = Some(Arc::new(|_term: &str| "────────────\n> \n────────────\n".to_string()));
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
    deps.stop_engine = Some(Arc::new(move |_term: &str, _fg_pid: Option<i64>| {
        stop_calls.fetch_add(1, Ordering::SeqCst);
        StopOutcome {
            ok: true,
            new_pid: Some(987_655),
            ..Default::default()
        }
    }));
    deps.list_engine_session_ids = Some(Arc::new(|_engine: &str, _ctx| {
        vec!["sess-old-agy1".to_string()]
    }));
    deps.measure_session_storage = Some(Arc::new(|_engine: &str, _ctx| StorageInfo::default()));
    deps.resolve_transcript_path = Some(Arc::new(|_e: &str, _id: &str, _ctx| None));
    deps.lookup_native_id = Some(Arc::new(
        |_engine: &str, _ctx: &codinghub_lifecycle::rotate::LookupNativeIdCtx| {
            NativeIdLookupOutcome {
                native_id: Some("sess-new-agy1".to_string()),
                how: Some("fake-lookup".to_string()),
            }
        },
    ));
    deps.deliver_system_now = Some(Arc::new(
        |_root: &Path, _role: &str, _text: &str, _opts, _deps| DeliverOutcome {
            ok: true,
            id: Some("m-first".to_string()),
            ..Default::default()
        },
    ));
    deps
}

#[test]
fn agy_with_unchanged_model_and_tier_takes_stop_relaunch_not_new() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    std::fs::create_dir_all(&home).expect("home");
    write_roster(root, ROSTER_AGY);

    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut old_obs = obs_old();
    old_obs.labels = BTreeMap::from([
        (
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        ),
        (
            "codinghub.agy_home".to_string(),
            home.to_string_lossy().to_string(),
        ),
    ]);
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let mut deps = surgery_deps(
        &home,
        &calls,
        old_obs,
        obs_new(),
        Arc::clone(&stop_calls),
    );
    deps.enable_mail_inject = Some(false);

    let delivered: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let delivered_c = Arc::clone(&delivered);
    deps.deliver_raw_command = Some(Arc::new(move |text: &str| {
        delivered_c
            .lock()
            .expect("delivered")
            .push(text.to_string());
        RawDeliverOutcome {
            outcome: "queued".to_string(),
            reason: None,
        }
    }));
    deps.registry_path = Some(home.join("projects.json"));

    let (roster, member) = resolve_rotate_context(root, "leader").expect("context");
    write_file(&pending_path(root, "leader"), VALID_PENDING);
    let logs = Arc::new(Mutex::new(Vec::new()));
    let logs_c = Arc::clone(&logs);
    let collect_log: LogFn = Arc::new(move |name: &str, detail: &str| {
        logs_c
            .lock()
            .expect("logs")
            .push(format!("{name}: {detail}"));
    });

    let outcome = exec_surgery(
        &ExecSurgeryParams {
            root: root.to_path_buf(),
            member,
            lock: json!({
                "phase": "preparing",
                "pid": std::process::id(),
                "mode": "auto",
                "oldNativeId": "sess-old-agy1",
                "hcTerm": "t-leader",
                "engine": "agy",
                "startedAt": 1_700_000_000_000_i64,
            }),
            hard_fallback: false,
            full_access: true,
            target: None,
            mode: Some("M".to_string()),
            roster: Some(roster),
            resolved_profile: None,
            detached_worker: false,
        },
        &deps,
        &collect_log,
    );
    let logs_text = logs.lock().expect("logs").join("\n");
    assert!(outcome.ok, "stop/relaunch surgery must succeed: {outcome:?}\n{logs_text}");
    assert_eq!(outcome.new_native_id.as_deref(), Some("sess-new-agy1"));
    assert_eq!(stop_calls.load(Ordering::SeqCst), 0, "same-engine agy uses blue-green without stop_engine\n{logs_text}");
    assert!(
        !delivered
            .lock()
            .expect("delivered")
            .iter()
            .any(|t| t.contains("/new")),
        "in-place /new must not be delivered for agy"
    );
    let roster_text = std::fs::read_to_string(root.join("ledger/roster.md")).expect("roster");
    assert!(
        roster_text.contains("sess-new-agy1"),
        "roster must be rewritten with captured id: {roster_text}"
    );
}
