//! Stage 185 M2 block-2 integration tests: plugin watchdog hook,
//! watchdog-start/stop + registry, pid-file daemon lifecycle, the
//! watchdog.mjs pure decision functions, overlimit execution via
//! codinghub-project, native-id backfill, unread-mail alerts, daily
//! subcli GC, a full single-round tick with TerminalIo/MailSender
//! doubles, and the RPC caller gates. Everything writes only into
//! `tempfile` isolation dirs under the OS temp root.

use codinghub_lifecycle::plugin_watchdog_hook::{
    delegate_watchdog_if_overridden, is_local_seat_in_roster,
    is_local_seat_in_roster_value, parse_enabled_plugin_switches, resolve_plugins_conf_path_with_env,
    resolve_plugins_dir_with_env, resolve_watchdog_override_with_env, DelegateOptions,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{
    classify_watchdog_seat_state, evaluate_codex_policy_block_loop,
    evaluate_error_state_alert, evaluate_half_dead_alert, evaluate_preparing_takeover,
    fetch_core_seat_state_map, is_idle_for_rotate_overlimit,
    parse_half_dead_reset_until_ms, resolve_effective_state_for_watchdog, run_daily_subcli_gc,
    run_watchdog_overlimit_check, try_backfill_native_id, watchdog_core_state_mode, watchdog_tick,
    BackfillParams, ClassifiedSeatState, EffectiveState, ErrorStateOpts, GcRawOutcome,
    HalfDeadHit, HalfDeadOpts, LegacySeatStatus, LookupNativeIdOutcome, LookupNativeIdRequest,
    OverlimitCheckParams, PreparingSettings, ResolveEffectiveParams,
    TerminalObservation,
    WatchdogDeps, WatchdogTickContext,
};
use codinghub_lifecycle::watchdog_daemon::{watchdog_start, watchdog_stop};
use codinghub_lifecycle::{LifecycleService, MailSender, TerminalIo};
use codinghub_project::roster::{self, RosterMember};
use codinghub_project::rotate_overlimit::StorageMeasurement;
use codinghub_rpc_types::caller::VerifiedCaller;
use codinghub_rpc_types::{CoreRpcError, RotateSettings};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;


type SendLog = Arc<Mutex<Vec<(String, Vec<String>)>>>;
type EventLog = Arc<Mutex<Vec<(String, String)>>>;
type StringLog = Arc<Mutex<Vec<String>>>;

const T0: i64 = 1_767_243_600_000; // fixed tick clock for backfill/unread tests

struct StubSeatStateSource;

impl codinghub_lifecycle::SeatStateSource for StubSeatStateSource {
    fn list_seat_states(
        &self,
        _project_root: &std::path::Path,
    ) -> Result<Vec<serde_json::Value>, codinghub_rpc_types::CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_seat_state(
        &self,
        _project_root: &std::path::Path,
        _role: &str,
    ) -> Result<Option<serde_json::Value>, codinghub_rpc_types::CoreRpcError> {
        Ok(None)
    }
}

fn fixed_now() -> i64 {
    use chrono::TimeZone;
    chrono::Local
        .with_ymd_and_hms(2026, 1, 15, 10, 0, 0)
        .single()
        .expect("dt")
        .timestamp_millis()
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

fn set_mtime_ms(path: &Path, ms: i64) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open for mtime");
    let when = std::time::SystemTime::UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64);
    file.set_times(std::fs::FileTimes::new().set_modified(when))
        .expect("set mtime");
}

fn member(name: &str, position: &str, hc_term: &str) -> RosterMember {
    RosterMember::new(
        name,
        position,
        "claude",
        hc_term,
        "sess-x",
        "—",
        "—",
        "local",
        "在岗",
        "",
    )
}

#[derive(Default)]
struct FakeMailSender {
    sent: Arc<Mutex<Vec<OutboundMailRequest>>>,
    kicks: StringLog,
}

impl MailSender for FakeMailSender {
    fn send_mail(&self, req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        let mut guard = self.sent.lock().expect("sent lock");
        guard.push(req.clone());
        Ok(OutboundMailResult {
            mail_id: format!("mail-{}", guard.len()),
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

#[derive(Default)]
struct FakeTerminalIo {
    snapshots: Vec<TerminalSnapshot>,
    screens: HashMap<String, String>,
    reads: StringLog,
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
    fn read_terminal(&self, term: &str) -> Result<String, CoreRpcError> {
        self.reads.lock().expect("reads").push(term.to_string());
        match self.screens.get(term) {
            Some(text) => Ok(text.clone()),
            None => Err(CoreRpcError::internal("no screen")),
        }
    }
    fn write_terminal(&self, _term: &str, _text: &str) -> Result<(), CoreRpcError> {
        Ok(())
    }
    fn send_keys(&self, _term: &str, _key: &str) -> Result<(), CoreRpcError> {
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

fn verified_caller(root: &Path, seat: Option<&str>, position: Option<&str>, is_subcli: bool) -> VerifiedCaller {
    VerifiedCaller {
        seat: seat.map(str::to_string),
        position: position.map(str::to_string),
        is_host_human: seat.is_none() && position.is_none(),
        is_subcli,
        subcli_job: if is_subcli { Some("job-x".to_string()) } else { None },
        subcli_name: None,
        hc_term: if seat.is_some() { Some("t1".to_string()) } else { None },
        cwd: root.to_path_buf(),
        project_root: Some(root.to_path_buf()),
        is_external: false,
        source: "test".to_string(),
        pid: Some(4242),
        lang: Some("zh".to_string()),
    }
}

const ROSTER_MD: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | claude | t-supervisor | sess-sup | — | — | local | 在岗 | |\n";

fn make_project(root: &Path) {
    write_file(&root.join("ledger").join("roster.md"), ROSTER_MD);
    std::fs::create_dir_all(root.join("work").join("status")).expect("status dir");
    std::fs::create_dir_all(root.join("work").join("runtime")).expect("runtime dir");
}

fn service_env(root: &Path, registry: &Path) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    map.insert("HOME".to_string(), root.join("home").to_string_lossy().to_string());
    map.insert(
        "CODINGHUB_PROJECTS_FILE".to_string(),
        registry.to_string_lossy().to_string(),
    );
    map.insert(
        "CODINGHUB_HEALTH_PROBE_LOG_FILE".to_string(),
        root.join("health-probe.log").to_string_lossy().to_string(),
    );
    map.insert(
        "CODINGHUB_SYSTEM_PROMPTS_FILE".to_string(),
        root.join("missing-system-prompts.md").to_string_lossy().to_string(),
    );
    map.insert(
        "WATCHDOG_PROC_ROOT".to_string(),
        root.join("proc").to_string_lossy().to_string(),
    );
    map
}

fn live_idle_obs() -> TerminalObservation {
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
        fg_pid: None,
        pid: None,
        cwd: None,
        argv: Vec::new(),
        fg_argv: Vec::new(),
        address: None,
        name: None,
        screen: None,
    }
}

#[test]
fn plugin_hook_config_override_and_delegate() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let base = dir.path();
    let plugins_dir = base.join("plugins");
    write_file(
        &plugins_dir.join("plugins.conf"),
        "# comment\nplugin_alpha=1\nplugin_beta=true\nplugin_beta=0\ninvalid-line\nother=1\nplugin_gamma=yes\nplugin_delta=FALSE\nplugin_delta=true\n",
    );
    let conf_text = std::fs::read_to_string(plugins_dir.join("plugins.conf")).expect("conf");
    let enabled = parse_enabled_plugin_switches(Some(&conf_text));
    let expected: HashSet<String> = ["plugin_alpha", "plugin_delta"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(enabled, expected);

    let env = env_map(&[("CODINGHUB_PLUGINS_DIR", plugins_dir.to_string_lossy().as_ref())]);
    assert_eq!(
        resolve_plugins_dir_with_env(&env),
        plugins_dir.canonicalize().unwrap_or_else(|_| plugins_dir.clone())
    );
    assert_eq!(
        resolve_plugins_conf_path_with_env(&env),
        plugins_dir.join("plugins.conf")
    );
    // XDG fallback.
    let xdg = base.join("xdg");
    let env_xdg = {
        let v = xdg.to_string_lossy().to_string();
        env_map(&[("XDG_CONFIG_HOME", &v)])
    };
    assert_eq!(
        resolve_plugins_dir_with_env(&env_xdg),
        xdg.join("codinghub").join("plugins")
    );

    // Enabled plugin with overrides.watchdog inside its own dir.
    write_file(
        &plugins_dir.join("alpha").join("plugin.json"),
        r#"{"apiVersion":"plugin-api-v1","name":"alpha","switchKey":"plugin_alpha","overrides":{"watchdog":"hook.sh"}}"#,
    );
    let hook_path = plugins_dir.join("alpha").join("hook.sh");
    write_file(&hook_path, "#!/bin/sh\nexit 7\n");
    std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    let hit = resolve_watchdog_override_with_env(&env).expect("override hit");
    assert_eq!(hit.plugin_name, "alpha");
    assert!(hit.script_path.ends_with("hook.sh"));
    assert!(hit.plugin_dir.ends_with("alpha"));

    // Bypass switch short-circuits.
    let mut env_bypass = env.clone();
    env_bypass.insert("CODINGHUB_BYPASS_PLUGIN_OVERRIDE".to_string(), "1".to_string());
    assert!(resolve_watchdog_override_with_env(&env_bypass).is_none());

    // Delegation spawns <script> start --project-root <dir>.
    let delegated = delegate_watchdog_if_overridden(
        Some("start"),
        &["--project-root".to_string(), base.to_string_lossy().to_string()],
        &DelegateOptions { env: Some(env.clone()), cwd: Some(base.to_path_buf()) },
    )
    .expect("delegated");
    assert!(delegated.delegated);
    assert_eq!(delegated.plugin_name, "alpha");
    assert_eq!(delegated.status, 7);

    // Fail-closed: .mjs watchdog hook is explicitly rejected with reason.
    write_file(
        &plugins_dir.join("alpha").join("plugin.json"),
        r#"{"apiVersion":"plugin-api-v1","name":"alpha","switchKey":"plugin_alpha","overrides":{"watchdog":"hook.mjs"}}"#,
    );
    write_file(&plugins_dir.join("alpha").join("hook.mjs"), "process.exit(0);\n");
    let rejected = delegate_watchdog_if_overridden(
        Some("start"),
        &[],
        &DelegateOptions { env: Some(env.clone()), cwd: Some(base.to_path_buf()) },
    )
    .expect("rejected");
    assert!(rejected.delegated);
    assert_eq!(rejected.status, 2);
    let err = rejected.stderr.unwrap_or_default();
    assert!(err.contains("unsupported Node") && err.contains(".mjs"), "stderr: {err}");

    // Path traversal target must be rejected.
    let dir2 = tempfile::tempdir().expect("tempdir2");
    let pdir = dir2.path().join("plugins");
    write_file(&pdir.join("plugins.conf"), "plugin_escape=1\n");
    write_file(
        &pdir.join("escape").join("plugin.json"),
        r#"{"apiVersion":"plugin-api-v1","name":"escape","overrides":{"watchdog":"../outside.mjs"}}"#,
    );
    write_file(&pdir.join("outside.mjs"), "process.exit(0);\n");
    let env2 = {
        let v = pdir.to_string_lossy().to_string();
        env_map(&[("CODINGHUB_PLUGINS_DIR", &v)])
    };
    assert!(resolve_watchdog_override_with_env(&env2).is_none());
}

#[test]
fn plugin_hook_local_seat_roster_fallback() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write_file(
        &root.join("ledger").join("roster.md"),
        "| 名字 | 职位 | 引擎 | 运行归属 |\n|---|---|---|---|\n| leader | leader | claude | remote-box |\n| supervisor | supervisor | claude | local |\n",
    );
    // Missing runtime -> roster file fallback.
    assert!(!is_local_seat_in_roster_value(root, Some(&json!({"name": "leader", "role": "leader"}))));
    assert!(is_local_seat_in_roster_value(root, Some(&json!({"name": "supervisor"}))));
    // Unknown seat -> file returns null -> local.
    assert!(is_local_seat_in_roster_value(root, Some(&json!({"name": "ghost"}))));
    // Defined runtime wins over the file.
    assert!(is_local_seat_in_roster_value(root, Some(&json!({"name": "leader", "runtime": "local"}))));
    assert!(!is_local_seat_in_roster_value(root, Some(&json!({"name": "leader", "runtime": "REMOTE"}))));
    assert!(!is_local_seat_in_roster_value(root, None));
    // Typed members.
    let mut remote = member("leader", "leader", "t1");
    remote.runtime = "remote-box".to_string();
    assert!(!is_local_seat_in_roster(root, Some(&remote)));
    assert!(is_local_seat_in_roster(root, Some(&member("supervisor", "supervisor", "t2"))));
    assert!(!is_local_seat_in_roster(root, None));
}

#[test]
fn watchdog_start_stop_registry_ledger_and_messages() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    make_project(&root);
    let registry = dir.path().join("projects.json");
    let env = service_env(dir.path(), &registry);
    let root_string = codinghub_project::roster::safe_realpath(&root)
        .to_string_lossy()
        .to_string();
    let tick_calls: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let tick_calls_clone = tick_calls.clone();
    let result = watchdog_start(
        Some(&root),
        &registry,
        &env,
        T0,
        Some(&move |p: &Path| {
            tick_calls_clone.lock().expect("lock").push(p.to_path_buf());
            true
        }),
    )
    .expect("start");
    assert!(result.ok);
    assert_eq!(result.existed, Some(false));
    assert_eq!(result.mode.as_deref(), Some("M"));
    assert_eq!(result.initial_tick_ran, Some(true));
    assert!(result.message.expect("message").contains("已写入总台记录表"));
    assert_eq!(tick_calls.lock().expect("lock").len(), 1);
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(&registry).expect("registry")).expect("json");
    assert_eq!(stored["version"], json!(2));
    assert_eq!(stored["projects"].as_array().expect("projects").len(), 1);
    assert_eq!(stored["projects"][0]["dir"], json!(root_string));
    assert_eq!(stored["projects"][0]["mode"], json!("M"));

    // Idempotent second start + no-initial-tick suppression.
    let mut env_no_tick = env.clone();
    env_no_tick.insert("WATCHDOG_START_NO_INITIAL_TICK".to_string(), "1".to_string());
    let again = watchdog_start(Some(&root), &registry, &env_no_tick, T0 + 1000, None).expect("again");
    assert_eq!(again.existed, Some(true));
    assert_eq!(again.initial_tick_ran, Some(false));
    assert!(again.message.expect("message").contains("已在总台记录表中"));

    // Stop marks both ledger locations and unregisters idempotently.
    write_file(&root.join("work").join("status").join("watchdog.md"), "state: normal\n");
    write_file(&root.join("work").join("runtime").join("watchdog.md"), "state: paused\n");
    let stopped = watchdog_stop(Some(&root), &registry, &env, T0 + 2000).expect("stop");
    assert!(stopped.ok);
    assert_eq!(stopped.removed, Some(true));
    assert_eq!(stopped.count, Some(0));
    assert!(stopped.message.expect("message").contains("已关闭 watchdog"));
    for rel in ["work/status/watchdog.md", "work/runtime/watchdog.md"] {
        let text = std::fs::read_to_string(root.join(rel)).expect("ledger");
        assert!(text.contains("state: stopped"), "{rel}: {text}");
    }
    let stopped2 = watchdog_stop(Some(&root), &registry, &env, T0 + 3000).expect("stop2");
    assert_eq!(stopped2.removed, Some(false));
    assert!(stopped2.ok);

    // Missing root -> exit 3 with the JS message.
    let err = watchdog_start(Some(&dir.path().join("nope")), &registry, &env, T0, None).expect_err("missing");
    assert_eq!(err.exit_code, 3);
    assert!(err.message.contains("未找到项目根"), "{err}");
}

#[test]
fn watchdog_start_stop_are_registry_only_no_daemon_process() {
    // C1440 §4.1: the pid-file daemon surface is deleted; start/stop
    // only register/unregister in the watchdog registry (no process
    // is spawned or signalled by this module).
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    make_project(&root);
    let registry = dir.path().join("projects.json");
    let mut env = service_env(dir.path(), &registry);
    env.insert("WATCHDOG_START_NO_INITIAL_TICK".to_string(), "1".to_string());
    let started = watchdog_start(Some(&root), &registry, &env, T0, None).expect("start");
    assert!(started.ok);
    let text = std::fs::read_to_string(&registry).expect("registry written");
    assert!(text.contains("proj"), "registered: {text}");
    let stopped = watchdog_stop(Some(&root), &registry, &env, T0).expect("stop");
    assert!(stopped.ok);
    let text = std::fs::read_to_string(&registry).expect("registry rewritten");
    let parsed: Value = serde_json::from_str(&text).expect("registry json");
    assert_eq!(parsed["projects"].as_array().expect("projects").len(), 0);
}

#[test]
fn half_dead_reset_parsing_matrix() {
    let now = fixed_now();
    // Relative forms.
    assert_eq!(parse_half_dead_reset_until_ms("try again in 2h 15m", now), Some(now + 135 * 60_000));
    assert_eq!(parse_half_dead_reset_until_ms("resets in 30m", now), Some(now + 30 * 60_000));
    assert_eq!(parse_half_dead_reset_until_ms("available in 1h", now), Some(now + 3_600_000));
    // Beyond 24h never qualifies.
    assert_eq!(parse_half_dead_reset_until_ms("resets in 30h", now), None);
    assert_eq!(parse_half_dead_reset_until_ms("", now), None);
    assert_eq!(parse_half_dead_reset_until_ms("no reset info here", now), None);
    // Absolute ISO two hours ahead (UTC rendering of the local clock).
    let target = now + 2 * 3_600_000;
    let iso = chrono::DateTime::from_timestamp_millis(target)
        .expect("dt")
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    assert_eq!(parse_half_dead_reset_until_ms(&format!("quota resets at {iso}"), now), Some(target));
    // Past ISO does not qualify.
    let past = now - 3_600_000;
    let iso_past = chrono::DateTime::from_timestamp_millis(past)
        .expect("dt")
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    assert_eq!(parse_half_dead_reset_until_ms(&format!("resets at {iso_past}"), now), None);
    // HH:MM today (local), ahead of 10:00.
    use chrono::TimeZone;
    let expected = chrono::Local
        .with_ymd_and_hms(2026, 1, 15, 12, 30, 0)
        .single()
        .expect("dt")
        .timestamp_millis();
    assert_eq!(parse_half_dead_reset_until_ms("try again at 12:30", now), Some(expected));
    // HH:MM already past rolls to tomorrow.
    let expected_pm = chrono::Local
        .with_ymd_and_hms(2026, 1, 15, 15, 5, 0)
        .single()
        .expect("dt")
        .timestamp_millis();
    assert_eq!(parse_half_dead_reset_until_ms("available until 3:05 PM", now), Some(expected_pm));
}

#[test]
fn half_dead_and_error_alert_state_machines() {
    let now = fixed_now();
    let mut st = json!({});
    let hit = HalfDeadHit {
        pattern: "quota_exceeded".to_string(),
        line: " quota exceeded resets in 2h ".to_string(),
        matched: true,
    };
    let first = evaluate_half_dead_alert(
        "supervisor",
        Some(&hit),
        &mut st,
        &HalfDeadOpts { now_ms: Some(now), blocked_cooldown_min: None, screen_text: None },
        now,
    );
    assert_eq!(first.action, "alert");
    assert_eq!(first.key.as_deref(), Some("supervisor|quota_exceeded"));
    assert_eq!(first.summary.as_deref(), Some("quota exceeded resets in 2h"));
    assert_eq!(st["halfDeadResetUntilMs"], json!(now + 2 * 3_600_000));
    let second = evaluate_half_dead_alert(
        "supervisor",
        Some(&hit),
        &mut st,
        &HalfDeadOpts { now_ms: Some(now + 5_000), blocked_cooldown_min: None, screen_text: None },
        now,
    );
    assert_eq!(second.action, "suppress");
    let cleared = evaluate_half_dead_alert(
        "supervisor",
        None,
        &mut st,
        &HalfDeadOpts { now_ms: Some(now + 10_000), blocked_cooldown_min: None, screen_text: None },
        now,
    );
    assert_eq!(cleared.action, "cleared");
    assert_eq!(st["halfDeadKey"], Value::Null);
    let none = evaluate_half_dead_alert(
        "supervisor",
        None,
        &mut st,
        &HalfDeadOpts { now_ms: Some(now + 11_000), blocked_cooldown_min: None, screen_text: None },
        now,
    );
    assert_eq!(none.action, "none");

    // Error-state sustained machine.
    let mut est = json!({});
    let counting = evaluate_error_state_alert("supervisor", Some("error"), "  boom   happened  ", &mut est, now, &ErrorStateOpts::default());
    assert_eq!(counting.action, "counting");
    assert_eq!(counting.summary.as_deref(), Some("boom happened"));
    let early = evaluate_error_state_alert("supervisor", Some("error"), "boom happened", &mut est, now + 10_000, &ErrorStateOpts::default());
    assert_eq!(early.action, "none");
    let alert = evaluate_error_state_alert("supervisor", Some("error"), "boom happened", &mut est, now + 31_000, &ErrorStateOpts::default());
    assert_eq!(alert.action, "alert");
    assert_eq!(est["seatErrorActive"], json!(true));
    let suppressed = evaluate_error_state_alert("supervisor", Some("error"), "boom happened", &mut est, now + 40_000, &ErrorStateOpts::default());
    assert_eq!(suppressed.action, "suppress");
    // state=null never clears.
    let probe_none = evaluate_error_state_alert("supervisor", None, "", &mut est, now + 41_000, &ErrorStateOpts::default());
    assert_eq!(probe_none.action, "none");
    assert_eq!(est["seatErrorActive"], json!(true));
    let cleared2 = evaluate_error_state_alert("supervisor", Some("idle"), "", &mut est, now + 42_000, &ErrorStateOpts::default());
    assert_eq!(cleared2.action, "cleared");
    assert_eq!(cleared2.state.as_deref(), Some("idle"));
    assert_eq!(est["seatErrorActive"], json!(false));
    let again = evaluate_error_state_alert("supervisor", Some("idle"), "", &mut est, now + 43_000, &ErrorStateOpts::default());
    assert_eq!(again.action, "none");
    // Long summaries truncate to 80 chars, keys to 48 after the role.
    let mut est2 = json!({});
    let long_msg = "x".repeat(200);
    let counting2 = evaluate_error_state_alert("r", Some("error"), &long_msg, &mut est2, now, &ErrorStateOpts::default());
    assert_eq!(counting2.summary.expect("summary").chars().count(), 80);
    assert_eq!(counting2.key.expect("key").split('|').nth(1).expect("key tail").chars().count(), 48);
}

#[test]
fn classify_and_core_mode_matrix() {
    let legacy = LegacySeatStatus {
        state: Some("working".to_string()),
        msg: "legacy msg".to_string(),
        status_ms: Some(111),
    };
    let legacy_mode = classify_watchdog_seat_state(None, &legacy, "legacy");
    assert_eq!(legacy_mode.source, "legacy");
    assert!(legacy_mode.allow_false_idle_knock);
    assert_eq!(legacy_mode.state.as_deref(), Some("working"));

    let unavailable = classify_watchdog_seat_state(None, &legacy, "core");
    assert_eq!(unavailable.source, "core_unavailable");
    assert!(unavailable.degraded_or_unknown);
    assert!(!unavailable.allow_false_idle_knock);
    assert_eq!(unavailable.state.as_deref(), Some("working"));

    let working = classify_watchdog_seat_state(
        Some(&json!({"state": "working", "stateSinceMs": 999})),
        &legacy,
        "core",
    );
    assert_eq!(working.source, "core");
    assert_eq!(working.status_ms, Some(999));
    assert!(!working.allow_false_idle_knock);

    let idle = classify_watchdog_seat_state(Some(&json!({"state": "idle"})), &legacy, "core");
    assert!(idle.allow_false_idle_knock && idle.suppress_working_timeout);

    let error = classify_watchdog_seat_state(
        Some(&json!({"state": "error", "errorDetail": "api 404", "errorMsg": "ignored"})),
        &legacy,
        "core",
    );
    assert_eq!(error.state.as_deref(), Some("error"));
    assert_eq!(error.msg, "api 404");

    let degraded = classify_watchdog_seat_state(
        Some(&json!({"state": "working", "probeTier": "degraded"})),
        &legacy,
        "core",
    );
    assert_eq!(degraded.source, "core_degraded");
    assert_eq!(degraded.state.as_deref(), Some("working"));
    assert!(!degraded.allow_false_idle_knock);

    let unknown = classify_watchdog_seat_state(Some(&json!({"state": "unknown"})), &legacy, "core");
    assert_eq!(unknown.source, "core_unknown");

    let offline = classify_watchdog_seat_state(Some(&json!({"state": "offline"})), &legacy, "core");
    assert_eq!(offline.state.as_deref(), Some("offline"));
    assert!(offline.suppress_working_timeout);

    assert_eq!(watchdog_core_state_mode(Some(&env_map(&[("CODINGHUB_STATE_FOR_WATCHDOG", " legacy ")]))), "legacy");
    assert_eq!(watchdog_core_state_mode(Some(&env_map(&[("CODINGHUB_STATE_FOR_WATCHDOG", "LEGACY")]))), "legacy");
    assert_eq!(watchdog_core_state_mode(Some(&env_map(&[("CODINGHUB_STATE_FOR_WATCHDOG", "core")]))), "core");
    assert_eq!(watchdog_core_state_mode(Some(&env_map(&[]))), "core");

    // fetch map: legacy short-circuits without calling the fetcher;
    // timeout maths clamp to >= 50 with 0 -> 800.
    let calls: Arc<Mutex<Vec<i64>>> = Arc::default();
    let calls_clone = calls.clone();
    let fetcher = move |_root: &Path, timeout_ms: i64| -> Option<Vec<Value>> {
        calls_clone.lock().expect("lock").push(timeout_ms);
        Some(vec![
            json!({"seat": "leader", "terminal": "t1", "state": "idle"}),
            json!({"seat": 0, "terminal": "", "state": "working"}),
            json!(42),
        ])
    };
    let legacy_env = env_map(&[("CODINGHUB_STATE_FOR_WATCHDOG", "legacy")]);
    assert!(fetch_core_seat_state_map(Some(Path::new("/x")), Some(&legacy_env), None, Some(&fetcher)).is_none());
    assert!(calls.lock().expect("lock").is_empty());
    let map = fetch_core_seat_state_map(Some(Path::new("/x")), Some(&env_map(&[])), Some(0), Some(&fetcher)).expect("map");
    assert!(map.by_seat.contains_key("leader"));
    assert!(map.by_terminal.contains_key("t1"));
    assert!(!map.by_seat.contains_key("0"), "falsy seat values are skipped (JS truthiness)");
    assert_eq!(*calls.lock().expect("lock"), vec![800]);
    let _map2 = fetch_core_seat_state_map(Some(Path::new("/x")), Some(&env_map(&[])), Some(10), Some(&fetcher)).expect("map2");
    assert_eq!(*calls.lock().expect("lock"), vec![800, 50]);
}

#[test]
fn preparing_takeover_and_codex_loops() {
    let now = fixed_now();
    let settings = PreparingSettings {
        prepare_timeout_min: Some(3.0),
        max_prepare_retries: Some(2.0),
    };
    let lock = |extra: Value| {
        let mut base = json!({"phase": "preparing", "phaseStartedAt": now - 10 * 60_000, "retryCount": 0, "mode": "auto"});
        if let (Value::Object(a), Value::Object(b)) = (&mut base, extra) {
            for (k, v) in b {
                a.insert(k, v);
            }
        }
        base
    };
    assert_eq!(evaluate_preparing_takeover(None, false, now, &settings), "none");
    assert_eq!(evaluate_preparing_takeover(Some(&json!({"phase": "exec"})), false, now, &settings), "none");
    assert_eq!(evaluate_preparing_takeover(Some(&lock(json!({}))), false, now, &settings), "retry");
    assert_eq!(evaluate_preparing_takeover(Some(&lock(json!({"retryCount": 2}))), false, now, &settings), "blocked");
    assert_eq!(evaluate_preparing_takeover(Some(&lock(json!({"mode": "force"}))), false, now, &settings), "force_hard_fallback");
    let fresh = json!({"phase": "preparing", "phaseStartedAt": now - 60_000, "retryCount": 0});
    assert_eq!(evaluate_preparing_takeover(Some(&fresh), false, now, &settings), "wait");
    assert_eq!(evaluate_preparing_takeover(Some(&fresh), true, now, &settings), "hard_fallback");

    let mut st = json!({});
    let ignored = evaluate_codex_policy_block_loop("claude", "leader", "This content can't be shown", &mut st, now);
    assert_eq!(ignored.action, "none");
    let screen = "some output\n\x1b[31mThis content can't be shown\x1b[0m\nmore";
    let first = evaluate_codex_policy_block_loop("codex", "leader", screen, &mut st, now);
    assert_eq!(first.action, "counting");
    assert_eq!(first.hits, 1);
    let second = evaluate_codex_policy_block_loop("codex", "leader", screen, &mut st, now + 1000);
    assert_eq!(second.action, "alert");
    assert_eq!(second.hits, 2);
    assert!(second.line.expect("line").contains("This content"));
    let third = evaluate_codex_policy_block_loop("codex", "leader", screen, &mut st, now + 2000);
    assert_eq!(third.action, "counting");
    assert_eq!(third.hits, 3);
    let cleared = evaluate_codex_policy_block_loop("codex", "leader", "all clean now", &mut st, now + 3000);
    assert_eq!(cleared.action, "cleared");
    let clean = evaluate_codex_policy_block_loop("codex", "leader", "still clean", &mut st, now + 4000);
    assert_eq!(clean.action, "none");

    // Effective-state resolution over injected terminal records.
    let terminals = vec![
        json!({"address": "addr-1", "name": "term-a", "state": "working"}),
        json!({"address": "addr-2", "name": "term-b", "state": "working", "effectiveState": "idle", "watchArmed": true}),
    ];
    let seat_fn = |_term: &str, _root: Option<&Path>| -> Option<Value> {
        Some(json!({"seat": {"state": "done", "watchArmed": true}}))
    };
    let hit = resolve_effective_state_for_watchdog(&ResolveEffectiveParams {
        root: None,
        member_hc_term: Some("term-b".to_string()),
        terminal_address: None,
        terminal_name: None,
        hc_state: Some("working".to_string()),
        terminals: terminals.clone(),
        seat_state_fn: Some(&seat_fn),
    });
    assert_eq!(hit, EffectiveState { state: Some("idle".to_string()), watch_armed: true });
    // Top-up path: hit row carries neither effectiveState nor watchArmed
    // value we trust? addr-1 row has state only -> seat.state.get fills
    // watchArmed but state stays the hc.list state.
    let topped = resolve_effective_state_for_watchdog(&ResolveEffectiveParams {
        root: None,
        member_hc_term: Some("addr-1".to_string()),
        terminal_address: None,
        terminal_name: None,
        hc_state: Some("working".to_string()),
        terminals: terminals.clone(),
        seat_state_fn: Some(&seat_fn),
    });
    assert_eq!(topped.state.as_deref(), Some("working"));
    assert!(topped.watch_armed);
    let miss = resolve_effective_state_for_watchdog(&ResolveEffectiveParams {
        root: None,
        member_hc_term: Some("nope".to_string()),
        terminal_address: None,
        terminal_name: None,
        hc_state: Some("working".to_string()),
        terminals,
        seat_state_fn: Some(&seat_fn),
    });
    assert_eq!(miss, EffectiveState { state: Some("working".to_string()), watch_armed: false });
}

fn rotation_settings() -> RotateSettings {
    RotateSettings::default()
}

#[test]
fn overlimit_v2_require_advise_busy_clear_and_disabled() {
    let now = fixed_now();
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let sup = member("supervisor", "supervisor", "t2");
    let sends: SendLog = Arc::default();
    let sends_clone = sends.clone();
    let send_fn = move |to: &str, args: &[String]| -> Option<String> {
        sends_clone
            .lock()
            .expect("lock")
            .push((to.to_string(), args.to_vec()));
        Some(if to == "leader" { "leader-letter".to_string() } else { "req-letter".to_string() })
    };
    let events: EventLog = Arc::default();
    let events_clone = events.clone();
    let on_event = move |event: &str, detail: &str| {
        events_clone
            .lock()
            .expect("lock")
            .push((event.to_string(), detail.to_string()));
    };
    let run = |root: &Path,
               jsonl_bytes: f64,
               idle: bool,
               st: &mut Value,
               sends: &SendLog,
               events: &EventLog|
     -> codinghub_lifecycle::watchdog::OverlimitCheckOutcome {
        let sends_c = sends.clone();
        let send = move |to: &str, args: &[String]| -> Option<String> {
            sends_c.lock().expect("lock").push((to.to_string(), args.to_vec()));
            Some(if to == "leader" { "leader-letter".to_string() } else { "req-letter".to_string() })
        };
        let events_c = events.clone();
        let on_ev = move |event: &str, detail: &str| {
            events_c.lock().expect("lock").push((event.to_string(), detail.to_string()));
        };
        let measure = move || -> Option<StorageMeasurement> {
            Some(StorageMeasurement {
                db_bytes: None,
                jsonl_bytes: Some(jsonl_bytes),
                rss_mb: None,
                display_label: None,
            })
        };
        run_watchdog_overlimit_check(OverlimitCheckParams {
            root: root.to_path_buf(),
            member: &sup,
            position: Some("supervisor".to_string()),
            is_s_mode: false,
            native_id: Some("sess-sup".to_string()),
            settings: rotation_settings(),
            seat_idle: idle,
            check_idle_fn: None,
            measure_storage: Some(&measure),
            read_mail_fn: None,
            send_typed_fn: Some(&send),
            on_event: Some(&on_ev),
            st,
            now_ms: now,
            env: None,
            kick_fn: None,
        })
    };

    // 20MB vs 16MB threshold = 1.25x -> require tier, leader notified.
    let mut st = json!({});
    let _ = &send_fn;
    let _ = &on_event;
    let out = run(&root, 20.0 * 1024.0 * 1024.0, true, &mut st, &sends, &events);
    assert_eq!(out.action, "send_require", "{out:?}");
    assert_eq!(out.mode, "v2");
    assert_eq!(out.letter_id.as_deref(), Some("req-letter"));
    assert_eq!(out.leader_letter_id.as_deref(), Some("leader-letter"));
    assert_eq!(out.entry.expect("entry").require_letter_id, Some(Some("req-letter".to_string())));
    assert_eq!(sends.lock().expect("lock").len(), 2, "seat letter + leader report");
    let state_file = root.join("work").join("runtime").join("rotate-overlimit.json");
    let persisted: Value = serde_json::from_str(&std::fs::read_to_string(&state_file).expect("state")).expect("json");
    assert_eq!(persisted["seats"]["supervisor"]["requireLetterId"], json!("req-letter"));

    // Second run: already-sent require does not resend.
    sends.lock().expect("lock").clear();
    let out2 = run(&root, 20.0 * 1024.0 * 1024.0, true, &mut st, &sends, &events);
    assert_eq!(out2.action, "none");
    assert!(sends.lock().expect("lock").is_empty());

    // Below threshold clears the seat (hysteresis release).
    let out3 = run(&root, 1.0 * 1024.0 * 1024.0, true, &mut st, &sends, &events);
    assert_eq!(out3.action, "clear");
    assert_eq!(out3.clear_reason.as_deref(), Some("below_threshold"));
    let persisted: Value = serde_json::from_str(&std::fs::read_to_string(&state_file).expect("state")).expect("json");
    assert!(persisted["seats"].as_object().expect("seats").is_empty());

    // Advise tier (17MB = 1.0625x) on a fresh root.
    let dir2 = tempfile::tempdir().expect("tempdir2");
    let root2 = dir2.path().to_path_buf();
    sends.lock().expect("lock").clear();
    let mut st2 = json!({});
    let adv = run(&root2, 17.0 * 1024.0 * 1024.0, true, &mut st2, &sends, &events);
    assert_eq!(adv.action, "send_advise", "{adv:?}");
    assert_eq!(adv.letter_id.as_deref(), Some("req-letter"));

    // Busy seat sends require immediately too (busy no longer gates reminders).
    let dir3 = tempfile::tempdir().expect("tempdir3");
    let mut st3 = json!({});
    sends.lock().expect("lock").clear();
    let busy = run(dir3.path(), 20.0 * 1024.0 * 1024.0, false, &mut st3, &sends, &events);
    assert_eq!(busy.action, "send_require");
    assert_eq!(busy.letter_id.as_deref(), Some("req-letter"));
    assert!(!sends.lock().expect("lock").is_empty(), "busy seat must send immediately");

    // Disabled warnings clear the seat immediately.
    let mut disabled_settings = rotation_settings();
    disabled_settings.warn_enabled = false;
    let mut st4 = json!({});
    let measure = || -> Option<StorageMeasurement> {
        Some(StorageMeasurement { jsonl_bytes: Some(99.0 * 1024.0 * 1024.0), ..Default::default() })
    };
    let out4 = run_watchdog_overlimit_check(OverlimitCheckParams {
        root: root2.clone(),
        member: &sup,
        position: Some("supervisor".to_string()),
        is_s_mode: false,
        native_id: Some("sess-sup".to_string()),
        settings: disabled_settings,
        seat_idle: true,
        check_idle_fn: None,
        measure_storage: Some(&measure),
        read_mail_fn: None,
        send_typed_fn: None,
        on_event: None,
        st: &mut st4,
        now_ms: now,
        env: None,
        kick_fn: None,
    });
    assert_eq!(out4.mode, "disabled");
    assert!(out4.had_seat, "advise entry from before must be cleared");
    assert_eq!(out4.action, "clear");
}

#[test]
fn overlimit_legacy_warn_and_idle_matrix() {
    let now = fixed_now();
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let sup = member("supervisor", "supervisor", "t2");
    let env = env_map(&[("CODINGHUB_ROTATE_OVERLIMIT_V2", "0")]);
    let sends: StringLog = Arc::default();
    let sends_clone = sends.clone();
    let send = move |to: &str, args: &[String]| -> Option<String> {
        sends_clone.lock().expect("lock").push(format!("{to}:{}", args.join(" ")));
        Some("legacy-letter".to_string())
    };
    let measure = || -> Option<StorageMeasurement> {
        Some(StorageMeasurement {
            jsonl_bytes: Some(99.0 * 1024.0 * 1024.0),
            display_label: Some("99.0 MB".to_string()),
            ..Default::default()
        })
    };
    let mut st = json!({});
    let first = run_watchdog_overlimit_check(OverlimitCheckParams {
        root: root.clone(),
        member: &sup,
        position: Some("supervisor".to_string()),
        is_s_mode: false,
        native_id: None,
        settings: rotation_settings(),
        seat_idle: true,
        check_idle_fn: None,
        measure_storage: Some(&measure),
        read_mail_fn: None,
        send_typed_fn: Some(&send),
        on_event: None,
        st: &mut st,
        now_ms: now,
        env: Some(&env),
        kick_fn: None,
    });
    assert_eq!(first.mode, "legacy");
    assert_eq!(first.action, "send_warn");
    assert_eq!(first.over.as_deref(), Some("99.0 MB"));
    assert_eq!(st["rotateWarnAt"], json!(now));
    let second = run_watchdog_overlimit_check(OverlimitCheckParams {
        root: root.clone(),
        member: &sup,
        position: Some("supervisor".to_string()),
        is_s_mode: false,
        native_id: None,
        settings: rotation_settings(),
        seat_idle: true,
        check_idle_fn: None,
        measure_storage: Some(&measure),
        read_mail_fn: None,
        send_typed_fn: Some(&send),
        on_event: None,
        st: &mut st,
        now_ms: now + 1000,
        env: Some(&env),
        kick_fn: None,
    });
    assert_eq!(second.action, "none", "cooldown suppresses the repeat warn");

    // isIdleForRotateOverlimit matrix.
    let eval = |source: &str, state: Option<&str>| ClassifiedSeatState {
        source: source.to_string(),
        state: state.map(str::to_string),
        msg: String::new(),
        status_ms: None,
        allow_false_idle_knock: false,
        suppress_working_timeout: false,
        degraded_or_unknown: false,
    };
    assert!(!is_idle_for_rotate_overlimit(
        Some(&json!({"state": "working"})),
        &eval("core", Some("working")),
        Some("idle"),
        "core"
    ));
    assert!(is_idle_for_rotate_overlimit(
        Some(&json!({"state": "idle"})),
        &eval("core", Some("idle")),
        Some("working"),
        "core"
    ));
    assert!(!is_idle_for_rotate_overlimit(
        Some(&json!({"state": "idle"})),
        &eval("core_degraded", Some("working")),
        Some("working"),
        "core"
    ));
    assert!(is_idle_for_rotate_overlimit(
        Some(&json!({"state": "unknown", "unknownReason": "engine_probe_degraded"})),
        &eval("core_unknown", Some("idle")),
        Some("idle"),
        "core"
    ));
    assert!(!is_idle_for_rotate_overlimit(None, &eval("core_unavailable", Some("idle")), Some("idle"), "core"));
    assert!(is_idle_for_rotate_overlimit(None, &eval("legacy", Some("done")), Some("done"), "legacy"));
}

#[test]
fn backfill_native_id_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    make_project(&root);
    let mut sup = member("supervisor", "supervisor", "t2");
    sup.native_id = Some("?".to_string());
    let live = TerminalObservation {
        error: false,
        state: Some("live".to_string()),
        status_present: true,
        status_state: Some("idle".to_string()),
        fg_pid: Some(1234),
        pid: Some(123),
        ..Default::default()
    };
    let updates: StringLog = Arc::default();
    let updates_clone = updates.clone();
    let deps = WatchdogDeps {
        lookup_native_id: Some(Arc::new(|req: &LookupNativeIdRequest| {
            assert_eq!(req.pid, 1234);
            if req.engine.as_deref() == Some("lookup-miss") {
                Ok(LookupNativeIdOutcome::default())
            } else {
                Ok(LookupNativeIdOutcome {
                    native_id: Some("sess-found".to_string()),
                    how: Some("strict-proc".to_string()),
                })
            }
        })),
        update_member: Some(Arc::new(move |_root: &Path, name: &str, found: &str, _log| {
            updates_clone.lock().expect("lock").push(format!("{name}:{found}"));
            Ok(roster::UpdateRosterMemberResult {
                ok: true,
                matched: true,
                updated_subcli_rows: 0,
                error: None,
            })
        })),
        upsert_seat_env: Some(Arc::new(|_root: &Path, entries: &[roster::SeatEnv]| {
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].native_id, "sess-found");
            Ok(roster::UpsertSeatEnvResult { ok: true, changed: true, count: 1, error: None })
        })),
        ..WatchdogDeps::new(Arc::new(FakeTerminalIo::default()), Arc::new(FakeMailSender::default()), Arc::new(StubSeatStateSource))
    };
    let mut seat_envs = vec![roster::SeatEnv {
        name: "supervisor".to_string(),
        engine: "claude".to_string(),
        native_id: "?".to_string(),
        account_home: Some("/home/x".to_string()),
        instance_dir: Some("/tmp/i".to_string()),
    }];
    let mut sup_for_call = sup.clone();
    let outcome = try_backfill_native_id(BackfillParams {
        root: root.clone(),
        member: &mut sup_for_call,
        live: &live,
        roster_seat_envs: Some(&mut seat_envs),
        roster: None,
        proc_root: dir.path().join("proc"),
        on_log: None,
        ledger: None,
        now_ms: T0,
        deps: &deps,
        env: None,
        rotate_settings: None,
    });
    assert!(outcome.updated, "{outcome:?}");
    assert_eq!(outcome.native_id.as_deref(), Some("sess-found"));
    assert!(outcome.seat_synced);
    assert_eq!(sup_for_call.native_id.as_deref(), Some("sess-found"));
    assert_eq!(seat_envs[0].native_id, "sess-found");
    assert_eq!(*updates.lock().expect("lock"), vec!["supervisor:sess-found".to_string()]);

    // Not-live and lookup-miss rejections.
    let dead = TerminalObservation { error: true, ..Default::default() };
    let mut sup2 = sup.clone();
    let reject = try_backfill_native_id(BackfillParams {
        root: root.clone(),
        member: &mut sup2,
        live: &dead,
        roster_seat_envs: None,
        roster: None,
        proc_root: dir.path().join("proc"),
        on_log: None,
        ledger: None,
        now_ms: T0,
        deps: &deps,
        env: None,
        rotate_settings: None,
    });
    assert_eq!(reject.reason, "not_live");

    let mut sup3 = sup.clone();
    sup3.engine = Some("lookup-miss".to_string());
    let miss = try_backfill_native_id(BackfillParams {
        root: root.clone(),
        member: &mut sup3,
        live: &live,
        roster_seat_envs: None,
        roster: None,
        proc_root: dir.path().join("proc"),
        on_log: None,
        ledger: None,
        now_ms: T0,
        deps: &deps,
        env: None,
        rotate_settings: None,
    });
    assert_eq!(miss.reason, "lookup_miss");
    assert!(!miss.updated);
}

#[test]
fn daily_gc_throttle_error_and_skip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("work").join("subcli").join("jobs")).expect("jobs");
    let roster_parsed = roster::Roster::default();
    let mut ledger = codinghub_lifecycle::watchdog::WatchdogLedger::default();
    let gc_calls: Arc<Mutex<Vec<i64>>> = Arc::default();
    let gc_calls_clone = gc_calls.clone();
    let deps = WatchdogDeps {
        gc: Some(Arc::new(move |_root: &Path, _days: i64, _force: bool, now: i64, _timeout: i64, _env: &std::collections::BTreeMap<String, String>| {
            gc_calls_clone.lock().expect("lock").push(now);
            Ok(GcRawOutcome {
                ok: true,
                detail: None,
                deleted_jobs: vec![json!({"job": "a"}), json!({"job": "b"})],
                protected_jobs: vec![json!({"job": "c"})],
                timed_out: false,
                errors: vec![],
            })
        })),
        ..WatchdogDeps::new(Arc::new(FakeTerminalIo::default()), Arc::new(FakeMailSender::default()), Arc::new(StubSeatStateSource))
    };
    let env = env_map(&[]);
    let first = run_daily_subcli_gc(&root, &mut ledger, &roster_parsed, T0, &env, &deps);
    assert!(first.ran);
    assert_eq!(first.deleted, 2);
    assert_eq!(first.protected, 1);
    assert_eq!(ledger.machine["subcliGcAt"], json!(T0));
    assert!(ledger.events.iter().any(|e| e.contains("subcli 每日清理")), "{:?}", ledger.events);

    let throttled = run_daily_subcli_gc(&root, &mut ledger, &roster_parsed, T0 + 1000, &env, &deps);
    assert!(throttled.skipped);
    assert_eq!(throttled.reason.as_deref(), Some("throttled"));
    assert_eq!(gc_calls.lock().expect("lock").len(), 1);

    // Failure still advances the anchor and never throws.
    let err_deps = WatchdogDeps {
        gc: Some(Arc::new(|_root: &Path, _d: i64, _f: bool, _n: i64, _t: i64, _e: &std::collections::BTreeMap<String, String>| Err("boom".to_string()))),
        ..WatchdogDeps::new(Arc::new(FakeTerminalIo::default()), Arc::new(FakeMailSender::default()), Arc::new(StubSeatStateSource))
    };
    let later = T0 + 25 * 3_600_000;
    let failed = run_daily_subcli_gc(&root, &mut ledger, &roster_parsed, later, &env, &err_deps);
    assert!(failed.ran && failed.error);
    assert_eq!(failed.detail.as_deref(), Some("boom"));
    assert_eq!(ledger.machine["subcliGcAt"], json!(later));
    assert!(ledger.events.iter().any(|e| e.contains("subcli 每日清理异常")));

    // No jobs dir -> skip.
    let dir2 = tempfile::tempdir().expect("tempdir2");
    let mut ledger2 = codinghub_lifecycle::watchdog::WatchdogLedger::default();
    let skipped = run_daily_subcli_gc(dir2.path(), &mut ledger2, &roster_parsed, T0, &env, &deps);
    assert!(skipped.skipped);
    assert_eq!(skipped.reason.as_deref(), Some("no_jobs_dir"));
}

fn tick_ctx(root: &Path, now: i64, env: &HashMap<String, String>) -> WatchdogTickContext {
    let roster_parsed = roster::parse_roster(root).expect("roster");
    let mut env_owned = env.clone();
    env_owned.insert("WATCHDOG_NOW_MS".to_string(), now.to_string());
    WatchdogTickContext {
        root: root.to_path_buf(),
        roster: roster_parsed,
        is_s_mode: false,
        now_ms: now,
        env: env_owned,
        proc_root: root.join("proc"),
        rotate_settings_path: None,
        rotate_settings_override: Some(RotateSettings::default()),
        health_probe_log_path: Some(root.join("health-probe.log")),
        health_probe_port: Some("7320".to_string()),
    }
}

#[test]
fn tick_full_round_false_idle_knock_and_settle() {
    let now = fixed_now();
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    make_project(&root);
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    // Stage 205: supervisor heartbeat is busy and 2h stale; leader is idle/fresh.
    write_file(&root.join("work").join("status").join("leader.md"), "🟢 idle\n");
    set_mtime_ms(&root.join("work").join("status").join("leader.md"), now - 60_000);
    write_file(&root.join("work").join("status").join("supervisor.md"), "🟡 working on the task\n");
    set_mtime_ms(&root.join("work").join("status").join("supervisor.md"), now - 2 * 3_600_000);

    let mut term_io = FakeTerminalIo::default();
    term_io.snapshots.push(TerminalSnapshot { role: "supervisor".into(), name: Some("t-supervisor".into()), hc_term: "t-supervisor".into(), address: Some("t-supervisor".into()), engine: "claude".into(), live: true, state: Some("idle".into()), ..Default::default() });
    term_io.screens.insert("t-supervisor".into(), "────────\n❯ \n────────\n".into());
    let sends: SendLog = Arc::default();
    let sends_clone = sends.clone();
    let deps = WatchdogDeps {
        get_observation: Some(Arc::new(|_member: &RosterMember| live_idle_obs())),
        send_typed_fn: Some(Arc::new(move |to: &str, args: &[String]| {
            sends_clone
                .lock()
                .expect("lock")
                .push((to.to_string(), args.to_vec()));
            Some("knock-1".to_string())
        })),
        ..WatchdogDeps::new(Arc::new(term_io), Arc::new(FakeMailSender::default()), Arc::new(StubSeatStateSource))
    };
    let mut env = env_map(&[("CODINGHUB_STATE_FOR_WATCHDOG", "legacy")]);
    env.insert("HOME".to_string(), dir.path().join("home").to_string_lossy().to_string());

    let mut ctx = tick_ctx(&root, now, &env);
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
    assert!(!outcome.hc_core_down);
    let ledger_text = std::fs::read_to_string(root.join("work").join("status").join("watchdog.md"))
        .expect("ledger written");
    assert!(ledger_text.contains("state: normal"), "{ledger_text}");
    assert!(ledger_text.contains("疑似假闲置→终端瞬时敲门"), "{ledger_text}");
    let sent = sends.lock().expect("lock").clone();
    assert!(sent.is_empty(), "Stage 205 transient knock creates 0 mailbox letters: {sent:?}");
    let sup_state = outcome.ledger.machine["members"]["supervisor"].clone();
    assert_eq!(sup_state["idlePokeAt"], json!(now));
    assert_eq!(sup_state["idlePokeLetterId"], json!("transient_terminal_poke"));

    // 11 minutes later with no fresh activity: exactly one false_idle alert to leader.
    sends.lock().expect("lock").clear();
    let mut ctx2 = tick_ctx(&root, now + 11 * 60_000, &env);
    let outcome2 = watchdog_tick(&mut ctx2, &deps);
    assert!(outcome2.save_error.is_none());
    let sent2 = sends.lock().expect("lock").clone();
    assert!(
        sent2.iter().any(|(to, args)| {
            to == "leader" && args.windows(2).any(|w| w[0] == "--code" && w[1] == "false_idle")
        }),
        "expected false_idle to leader: {sent2:?}"
    );
    let sup_state2 = outcome2.ledger.machine["members"]["supervisor"].clone();
    assert_eq!(sup_state2["idlePokeAlerted"], json!(true));
    assert!(sup_state2["falseIdleMtimeMs"].as_i64().is_some_and(|v| v > 0));
}

#[test]
fn tick_hc_core_down_short_circuit() {
    let now = fixed_now();
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    make_project(&root);
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    let deps = WatchdogDeps {
        get_observation: Some(Arc::new(|_member: &RosterMember| TerminalObservation {
            error: true,
            not_found: false,
            ..Default::default()
        })),
        hc_core_reachable: Some(Arc::new(|| false)),
        ..WatchdogDeps::new(Arc::new(FakeTerminalIo::default()), Arc::new(FakeMailSender::default()), Arc::new(StubSeatStateSource))
    };
    let env = env_map(&[]);
    let mut ctx = tick_ctx(&root, now, &env);
    ctx.health_probe_log_path = Some(dir.path().join("no-health.log"));
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert!(outcome.hc_core_down);
    assert!(outcome.save_error.is_none());
    let ledger_text = std::fs::read_to_string(root.join("work").join("status").join("watchdog.md"))
        .expect("ledger");
    assert!(ledger_text.contains("hc core 不可达"), "{ledger_text}");
    assert!(ledger_text.contains("\"hcCoreDown\": true"), "{ledger_text}");
}

#[test]
fn tick_switch_default_off_via_service() {
    let now = fixed_now();
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    make_project(&root);
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    let registry = dir.path().join("projects.json");
    let mut env = service_env(dir.path(), &registry);
    env.insert("CODINGHUB_STATE_FOR_WATCHDOG".to_string(), "legacy".to_string());
    env.insert("WATCHDOG_NOW_MS".to_string(), now.to_string());
    let deps = WatchdogDeps {
        get_observation: Some(Arc::new(|_member: &RosterMember| live_idle_obs())),
        ..WatchdogDeps::new(Arc::new(FakeTerminalIo::default()), Arc::new(FakeMailSender::default()), Arc::new(StubSeatStateSource))
    };
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    )
    .with_registry_path(registry)
    .with_watchdog_env(env)
    .with_watchdog_deps(deps);
    assert!(!service.is_watchdog_ticker_enabled(), "watchdog loop defaults OFF");
    let skipped = service.tick_watchdog(&root, false).expect("skipped tick");
    assert_eq!(skipped.healed, 0);
    assert!(!root.join("work").join("status").join("watchdog.md").exists());
    let ran = service.tick_watchdog(&root, true).expect("forced tick");
    assert!(ran.save_error.is_none());
    assert!(root.join("work").join("status").join("watchdog.md").exists());
}

#[test]
fn rpc_watchdog_gates_dispatch_and_registry_views() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    make_project(&root);
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    let registry = dir.path().join("projects.json");
    let env = service_env(dir.path(), &registry);
    let mail = Arc::new(FakeMailSender::default());
    let terminal_io: Arc<dyn TerminalIo> = Arc::new(FakeTerminalIo {
        snapshots: vec![TerminalSnapshot {
            role: "leader".to_string(),
            name: Some("term-a".to_string()),
            hc_term: "t-leader".to_string(),
            address: Some("addr-leader".to_string()),
            engine: "claude".to_string(),
            native_id: Some("sess-leader".to_string()),
            live: true,
            state: Some("live".to_string()),
            fg_pid: None,
            env: BTreeMap::new(),
            ..Default::default()
        }],
        screens: HashMap::new(),
        reads: Arc::default(),
    });
    let deps = WatchdogDeps {
        get_observation: Some(Arc::new(|_member: &RosterMember| live_idle_obs())),
        ..WatchdogDeps::new(Arc::new(FakeTerminalIo::default()), Arc::new(FakeMailSender::default()), Arc::new(StubSeatStateSource))
    };
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        terminal_io,
        mail.clone(),
        Arc::new(StubSeatStateSource),
    )
    .with_registry_path(registry.clone())
    .with_watchdog_env(env)
    .with_watchdog_deps(deps);

    let leader = verified_caller(&root, Some("leader"), Some("leader"), false);
    let subcli = verified_caller(&root, Some("leader"), Some("leader"), true);

    // Fail-closed: missing caller -> exit 4 on every entry.
    for (label, err) in [
        ("status", service.watchdog_status(None).expect_err("status")),
        (
            "tick",
            service
                .watchdog_tick(None, &codinghub_rpc_types::WatchdogTickParams::default())
                .expect_err("tick"),
        ),
        (
            "start",
            service
                .watchdog_start(None, &codinghub_rpc_types::WatchdogStartParams::default())
                .expect_err("start"),
        ),
        (
            "stop",
            service
                .watchdog_stop(None, &codinghub_rpc_types::WatchdogStopParams::default())
                .expect_err("stop"),
        ),
        ("registry", service.watchdog_registry(None).expect_err("registry")),
        ("alerts", service.watchdog_alerts(None).expect_err("alerts")),
    ] {
        assert_eq!(err.code, "CALLER_UNVERIFIED", "{label}");
        assert_eq!(err.exit_code, 4, "{label}");
    }
    // Fail-closed: subcli caller -> exit 2.
    let err = service.watchdog_status(Some(&subcli)).expect_err("subcli status");
    assert_eq!(err.code, "SUBCLI_FORBIDDEN");
    assert_eq!(err.exit_code, 2);
    let err = service
        .dispatch_json("watchdog.tick", Some(&subcli), json!({}))
        .expect_err("subcli tick dispatch");
    assert_eq!(err.code, "SUBCLI_FORBIDDEN");

    // start (no initial tick) then registry/status/alerts/tick views.
    let started = service
        .watchdog_start(
            Some(&leader),
            &codinghub_rpc_types::WatchdogStartParams {
                project_root: Some(root.to_string_lossy().to_string()),
                no_initial_tick: Some(true),
                ..Default::default()
            },
        )
        .expect("start");
    assert!(started.ok);
    assert_eq!(started.existed, Some(false));

    let registry_view = service.watchdog_registry(Some(&leader)).expect("registry");
    assert_eq!(registry_view.projects.len(), 1);
    assert_eq!(registry_view.projects[0].health, "ok");
    assert_eq!(registry_view.projects[0].legacy_mode_s, Some(false));
    let leader_member = registry_view.projects[0]
        .members
        .iter()
        .find(|m| m.role == Some(Some("leader".to_string())))
        .expect("leader member row");
    assert_eq!(leader_member.live, Some(Some(true)));

    let status = service.watchdog_status(Some(&leader)).expect("status");
    assert_eq!(status.ok, Some(true));
    assert_eq!(status.state, Some(Some("normal".to_string())));

    let alerts = service.watchdog_alerts(Some(&leader)).expect("alerts");
    assert_eq!(alerts.ok, Some(true));
    assert_eq!(alerts.projects.len(), 1);

    let ticked = service
        .dispatch_json(
            "watchdog.tick",
            Some(&leader),
            json!({"projectRoot": root.to_string_lossy().to_string()}),
        )
        .expect("dispatch tick");
    assert_eq!(ticked["ok"], json!(true));
    assert_eq!(ticked["state"], json!("normal"));

    let stopped = service
        .dispatch_json(
            "watchdog.stop",
            Some(&leader),
            json!({"projectRoot": root.to_string_lossy().to_string()}),
        )
        .expect("dispatch stop");
    assert_eq!(stopped["removed"], json!(true));

    let err = service
        .dispatch_json("watchdog.bogus", Some(&leader), json!({}))
        .expect_err("unknown method");
    assert_eq!(err.code, "UNKNOWN_METHOD");
}

#[test]
fn real_roster_readonly_compare_when_pointed() {
    // Read-only compare against a real project root, only when the
    // operator explicitly points CODINGHUB_CH185_REAL_ROSTER_ROOT at
    // it (this session's discipline forbids touching the live
    // governance tree, so the default run is a no-op skip). When
    // pointed, the plugin-hook local-seat verdict must agree with
    // the shared roster parser verdict for every parsed member and
    // no file is written.
    let Some(root_raw) = std::env::var_os("CODINGHUB_CH185_REAL_ROSTER_ROOT") else {
        return;
    };
    let root = PathBuf::from(root_raw);
    if !root.join("ledger").join("roster.md").exists() {
        return;
    }
    let parsed = roster::parse_roster(&root).expect("parse real roster");
    assert!(!parsed.members.is_empty());
    for member in &parsed.members {
        let typed = is_local_seat_in_roster(&root, Some(member));
        assert_eq!(
            typed,
            roster::is_local_seat(member),
            "local-seat verdict drift for {}",
            member.name
        );
    }
}

#[test]
fn sha1_and_strip_ansi_anchors() {
    use codinghub_lifecycle::watchdog::{sha1_hex, strip_ansi};
    // FIPS SHA-1 test vector.
    assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    assert_eq!(strip_ansi("\x1b[31mred\x1b[0m\r\n"), "red\n");
}
