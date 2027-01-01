//! `m1d` channel tests: per-channel delivered / peer-absent / no-ack
//! (retractable vs irretractable) / mid-write-disconnect scenarios, plus
//! legacy assertion ports (stage092 ch-*, stage095-s3 locate subset,
//! stage166 C954/C957 pty/editor semantics).
//!
//! Real-receiver tests spawn the actual JS assets from
//! `scripts/mail/channels/assets/` under `node` (watch-once, ext-inbox
//! extension with a fake pi, opencode plugin with the `@opencode/plugin`
//! import stubbed exactly like the legacy test transform). Missing
//! `node` or a missing receiver asset FAILS the test (C1434 §四.2 /
//! C1436) — never a silent pass. Only genuinely optional host tools
//! (tmux for the tmux-backed fake, read-only-permission honouring for
//! the mid-write scenario) may return early.

use codinghub_mail::channel::{ChannelContext, HcHook, MailChannel, PayloadKind};
use codinghub_mail::channels::editor::{
    EditorChannel, EditorTerminal, EnvCheck, FILE_PATTERNS, KeyResult,
};
use codinghub_mail::channels::ext_inbox::{ExtInboxChannel, strip_forbidden_flags};
use codinghub_mail::channels::opencode_plugin::{OpencodePluginChannel, safe_plugin_name};
use codinghub_mail::channels::pty::{
    ClearRec, LocateRec, PaneLockBackend,
    PaneLockSession, PasteRec, PtyChannel, PtyTerminal, ScreenRec, StashEntry, SubmitRec,
    TerminalInfoLite,
};
use codinghub_mail::channels::watch::WatchChannel;
use codinghub_mail::hc::HcResult;
use codinghub_mail::pty_lock::HcRunner;
use codinghub_mail::steps::stash::{
    delete_stash_files, stash_draft as m1b_stash_draft, update_stash_meta,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FAKE_PID: i64 = 424242;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn pmap(v: Value) -> Map<String, Value> {
    v.as_object().expect("params must be object").clone()
}

fn ctx_base() -> ChannelContext {
    let mut c = ChannelContext::new("", PayloadKind::MailNotify, "");
    c.seat = Some("agent".to_string());
    c.terminal = Some("term-1".to_string());
    c
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn write_json(path: &Path, v: &Value) {
    write_file(path, &format!("{v}\n"));
}

fn read_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

fn wait_until<F: FnMut() -> bool>(mut f: F, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn find_asset(name: &str) -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("CODINGHUB_MAIL_ASSETS_DIR") {
        let p = Path::new(&dir).join(name);
        if p.exists() {
            return Some(p);
        }
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    [
        manifest
            .join("../../scripts/mail/channels/assets")
            .join(name),
        manifest
            .join("../../../scripts/mail/channels/assets")
            .join(name),
        PathBuf::from("scripts/mail/channels/assets").join(name),
    ]
    .into_iter()
    .find(|cand| cand.exists())
}

fn find_bin(name: &str) -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            if dir.is_empty() {
                continue;
            }
            let cand = Path::new(dir).join(name);
            if cand.exists() {
                return Some(cand);
            }
        }
    }
    None
}

/// Unix permission bits of `path` (0o700 dir / 0o600 file assertions).
#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0)
}

/// `/tmp/m1d-sig-<pid>-<uniq>` scratch root (C1434 §四.1): created
/// directly under `/tmp` — never `tempfile::tempdir()`, which obeys
/// `$TMPDIR` and breaks the editor-wrapper signatures anchored at
/// `/tmp/...` when `TMPDIR` is a subdir. The `Drop` guard ALWAYS
/// cleans up the root and every tracked extra path (direct `/tmp`
/// signature files), on success or on panic.
struct SigTmpGuard {
    root: PathBuf,
    extra: Vec<PathBuf>,
}

impl SigTmpGuard {
    fn new(tag: &str) -> Self {
        let uniq = format!("{}-{}-{}", std::process::id(), tag, now_ms());
        let root = PathBuf::from("/tmp").join(format!("m1d-sig-{uniq}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        Self {
            root,
            extra: Vec::new(),
        }
    }
    fn root(&self) -> &Path {
        &self.root
    }
    fn track(&mut self, path: PathBuf) {
        self.extra.push(path);
    }
}

impl Drop for SigTmpGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
        for path in &self.extra {
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(path);
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn fake_pid_alive(_pid: i64) -> bool {
    true
}

fn fake_pid_dead(_pid: i64) -> bool {
    false
}

struct ChildGuard(Option<Child>);
impl ChildGuard {
    fn kill(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

// ===========================================================================
// watch
// ===========================================================================

fn watch_ctx(
    dir: &Path,
    asset: Option<&Path>,
    payload: &str,
    extra_params: Value,
    id: &str,
) -> ChannelContext {
    let mut c = ctx_base();
    c.payload = payload.to_string();
    c.letter_id = Some(id.to_string());
    let mut p = json!({
        "enabled": true,
        "ackTimeoutMs": 2000,
        "pollMs": 20,
        "heartbeatStaleMs": 30000,
        "notifyPattern": "^NEWMAIL",
        "watchDir": dir.display().to_string(),
    });
    if let Some(a) = asset {
        p["assetPath"] = json!(a.display().to_string());
    }
    if let Value::Object(m) = extra_params {
        for (k, v) in m {
            p[k] = v;
        }
    }
    c.params = pmap(p);
    c
}

fn arm_watch(dir: &Path, pid: i64, heartbeat_age_ms: i64) {
    std::fs::create_dir_all(dir).unwrap();
    write_json(
        &dir.join("watch.state.json"),
        &json!({"pid": pid, "armedAt": now_ms(), "heartbeatAt": now_ms() - heartbeat_age_ms, "cursor": 0, "state": "armed"}),
    );
    write_file(&dir.join("watch.pid"), &format!("{pid}\n"));
}

#[test]
fn watch_meta_and_validate() {
    let ch = WatchChannel::new();
    let meta = ch.meta();
    assert_eq!(meta.name, "watch");
    assert!(meta.needs.is_empty());
    let specs = codinghub_mail::channels::watch::param_specs();
    let keys: Vec<&str> = specs.iter().map(|(k, _)| *k).collect();
    assert_eq!(
        keys,
        [
            "enabled",
            "ackTimeoutMs",
            "visibleTimeoutMs",
            "pollMs",
            "heartbeatStaleMs",
            "notifyPattern",
            "watchDir"
        ]
    );
    let ack = specs
        .iter()
        .find(|(k, _)| *k == "ackTimeoutMs")
        .unwrap()
        .1
        .clone();
    assert_eq!(ack.default.as_f64(), Some(5000.0));
    assert_eq!(ack.min, Some(200.0));
    assert_eq!(ack.max, Some(60000.0));

    ch.validate_params(&pmap(json!({}))).unwrap();
    ch.validate_params(&pmap(
        json!({"ackTimeoutMs": 5000, "notifyPattern": "^NEWMAIL"}),
    ))
    .unwrap();
    ch.validate_params(&pmap(json!({"support": "yes", "seatKey": "s1"})))
        .unwrap();
    for bad in [
        json!({"ackTimeoutMs": 199}),
        json!({"ackTimeoutMs": 60001}),
        json!({"ackTimeoutMs": "5000"}),
        json!({"enabled": "yes"}),
        json!({"pollMs": 19}),
        json!({"pollMs": 2001}),
        json!({"heartbeatStaleMs": 999}),
        json!({"heartbeatStaleMs": 600001}),
        json!({"notifyPattern": "[unclosed"}),
        json!({"notifyPattern": 3}),
        json!({"watchDir": 7}),
        json!({"bogus": 1}),
        json!({"support": "maybe"}),
    ] {
        assert!(
            ch.validate_params(&pmap(bad.clone())).is_err(),
            "must reject {bad}"
        );
    }
    // legacy: valid overrides normalize
    ch.validate_params(&pmap(
        json!({"notifyPattern": "^MAIL", "ackTimeoutMs": 2500}),
    ))
    .unwrap();
}

#[test]
fn watch_probe_states() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("watchdir");
    let asset = find_asset("watch-once.sh");
    let asset_ref = asset.as_deref();
    let ch_alive = WatchChannel::with_hooks(Arc::new(fake_pid_alive), Arc::new(now_ms));
    let ch_dead = WatchChannel::with_hooks(Arc::new(fake_pid_dead), Arc::new(now_ms));

    // armed + fresh heartbeat -> available
    arm_watch(&dir, FAKE_PID, 10);
    let mut c = watch_ctx(&dir, asset_ref, "x", json!({}), "w1");
    let probe = ch_alive.probe(&c);
    assert!(probe.available, "probe must pass: {probe:?}");
    assert_eq!(probe.details.as_ref().unwrap()["pid"], json!(FAKE_PID));

    // dead pid -> watch_not_armed
    c.notification_id = Some("w1".to_string());
    let probe = ch_dead.probe(&c);
    assert!(!probe.available);
    assert_eq!(probe.reason.as_deref(), Some("watch_not_armed"));

    // stale heartbeat -> watch_stale
    arm_watch(&dir, FAKE_PID, 120_000);
    let mut c2 = watch_ctx(&dir, asset_ref, "x", json!({}), "w1");
    c2.params["heartbeatStaleMs"] = json!(30000);
    let probe = ch_alive.probe(&c2);
    assert!(!probe.available);
    assert_eq!(probe.reason.as_deref(), Some("watch_stale"));

    // missing state -> watch_not_armed
    let dir2 = tmp.path().join("empty");
    std::fs::create_dir_all(&dir2).unwrap();
    let c3 = watch_ctx(&dir2, asset_ref, "x", json!({}), "w1");
    let probe = ch_alive.probe(&c3);
    assert!(!probe.available);
    assert_eq!(probe.reason.as_deref(), Some("watch_not_armed"));

    // missing asset -> watch_asset_missing
    let c4 = watch_ctx(
        &dir,
        Some(Path::new("/nonexistent/watch-once.sh")),
        "x",
        json!({}),
        "w1",
    );
    let probe = ch_alive.probe(&c4);
    assert!(!probe.available);
    assert_eq!(probe.reason.as_deref(), Some("watch_asset_missing"));

    // disabled
    let c5 = watch_ctx(&dir, asset_ref, "x", json!({"enabled": false}), "w1");
    let probe = ch_alive.probe(&c5);
    assert_eq!(probe.reason.as_deref(), Some("disabled"));
}

#[test]
fn watch_deliver_real_watcher() {
    // C1434 §四.2 / C1436: missing receiver asset FAILS; Stage 192 uses pure-Rust watch-once.sh.
    let asset = find_asset("watch-once.sh").expect("watch-once.sh asset must be present in repo");
    let ch_bin = std::env::var_os("CODINGHUB_BIN").map(PathBuf::from).filter(|p| p.is_file())
        .or_else(|| std::env::current_exe().ok()?.parent()?.parent().map(|d| d.join("codinghub")).filter(|p| p.is_file()))
        .unwrap_or_else(|| PathBuf::from("codinghub"));
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("watchdir");
    // Deliberately NOT pre-created: watch-once creates it 0700 itself.
    let mut cmd = Command::new("sh");
    cmd.arg(&asset)
        .arg("--dir")
        .arg(&dir)
        .env("CODINGHUB_BIN", &ch_bin)
        .env("CODINGHUB_WATCH_DIR", &dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if ch_bin.is_file() {
        cmd.env("CODINGHUB_BIN", &ch_bin);
    }
    let child = cmd.spawn().expect("spawn watch-once.sh");
    let mut guard = ChildGuard(Some(child));
    let armed = wait_until(
        || dir.join("watch.state.json").exists() && dir.join("watch.pid").exists(),
        8000,
    );
    assert!(armed, "watch-once must arm (state+pid files)");
    // let heartbeat file settle
    std::thread::sleep(Duration::from_millis(150));

    let ch = WatchChannel::new();
    let c = watch_ctx(
        &dir,
        Some(&asset),
        "hello watch",
        json!({"ackTimeoutMs": 8000, "pollMs": 50}),
        "w-real-1",
    );
    let out = ch.deliver(&c);
    assert!(
        out.delivered && out.ok && !out.uncertain,
        "deliver must queue: {out:?}"
    );
    // All ack fields: id / ackMs / pid (C1436 receipt assertions).
    let ack = out.ack.clone().expect("watch ack present");
    assert_eq!(ack["id"], json!("w-real-1"));
    assert!(ack["ackMs"].as_i64().is_some_and(|v| v >= 0), "{ack}");
    assert!(ack["pid"].as_i64().is_some_and(|v| v > 0), "{ack}");

    // Receiver actual stdout text: the fired NEWMAIL line itself.
    let mut stdout_pipe = guard.0.as_mut().unwrap().stdout.take();
    let status = guard.0.as_mut().unwrap().wait().unwrap();
    assert!(status.success(), "watch-once exit must be 0");
    guard.0 = None;
    let mut receiver_stdout = String::new();
    if let Some(pipe) = stdout_pipe.as_mut() {
        use std::io::Read as _;
        let _ = pipe.read_to_string(&mut receiver_stdout);
    }
    assert!(
        receiver_stdout.contains("NEWMAIL w-real-1 hello watch"),
        "receiver stdout must be the fired line: {receiver_stdout:?}"
    );
    let ack_text = std::fs::read_to_string(dir.join("watch.ack.jsonl")).unwrap_or_default();
    assert!(
        ack_text.contains("\"fired\"") && ack_text.contains("w-real-1"),
        "ack must record fired: {ack_text}"
    );
    #[cfg(unix)]
    {
        assert_eq!(mode_of(&dir), 0o700, "watch dir must be 0700");
        assert_eq!(
            mode_of(&dir.join("signal.log")),
            0o600,
            "signal.log must be 0600"
        );
        assert_eq!(
            mode_of(&dir.join("watch.ack.jsonl")),
            0o600,
            "watch ack file must be 0600"
        );
    }
}

#[test]
fn watch_peer_absent_and_no_ack_retractable() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("watchdir");
    std::fs::create_dir_all(&dir).unwrap();
    let asset = find_asset("watch-once.sh");
    let ch = WatchChannel::with_hooks(Arc::new(fake_pid_alive), Arc::new(now_ms));

    // peer absent: not armed -> failed, uncertain=false, nothing appended
    let c = watch_ctx(&dir, asset.as_deref(), "hi", json!({}), "w-absent");
    let out = ch.deliver(&c);
    assert!(!out.ok && !out.delivered && !out.uncertain);
    assert_eq!(out.reason.as_deref(), Some("watch_not_armed"));
    assert!(
        !dir.join("signal.log").exists(),
        "absent peer must receive nothing"
    );

    // armed but no consumer: ack timeout -> retract entry, failed (fall-through safe)
    arm_watch(&dir, FAKE_PID, 5);
    let c2 = watch_ctx(
        &dir,
        asset.as_deref(),
        "hi there",
        json!({"ackTimeoutMs": 200, "pollMs": 20}),
        "w-retract",
    );
    let out = ch.deliver(&c2);
    assert!(
        !out.ok && out.uncertain,
        "C1430 legacy unknown: ack_timeout returns uncertain without retracting: {out:?}"
    );
    assert_eq!(out.reason.as_deref(), Some("ack_timeout"));
    let signal = std::fs::read_to_string(dir.join("signal.log")).unwrap_or_default();
    assert!(
        signal.contains("w-retract"),
        "C1430: signal.log keeps line for late ack / cleanupSiblingSpools: {signal}"
    );
}

#[test]
fn watch_no_ack_irretractable_consumed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("watchdir");
    std::fs::create_dir_all(&dir).unwrap();
    arm_watch(&dir, FAKE_PID, 5);
    let asset = find_asset("watch-once.sh");
    let signal_path = dir.join("signal.log");
    let state_path = dir.join("watch.state.json");
    let consumer = std::thread::spawn(move || {
        // Simulate the watcher consuming our line (cursor advances, state
        // flips to fired) while the ack write is lost.
        let _ = wait_until(
            || {
                let t = std::fs::read_to_string(&signal_path).unwrap_or_default();
                if t.contains("w-consumed") {
                    let mut st = read_json(&state_path);
                    st["cursor"] = json!(1);
                    st["state"] = json!("fired");
                    write_json(&state_path, &st);
                    true
                } else {
                    false
                }
            },
            5000,
        );
    });
    let ch = WatchChannel::with_hooks(Arc::new(fake_pid_alive), Arc::new(now_ms));
    let c = watch_ctx(
        &dir,
        asset.as_deref(),
        "hi",
        json!({"ackTimeoutMs": 1500, "pollMs": 20}),
        "w-consumed",
    );
    let out = ch.deliver(&c);
    let _ = consumer.join();
    assert!(
        out.uncertain && !out.delivered,
        "consumed-without-ack must be uncertain: {out:?}"
    );
    let signal = std::fs::read_to_string(dir.join("signal.log")).unwrap_or_default();
    assert!(
        signal.contains("w-consumed"),
        "consumed line must stay (irretractable): {signal}"
    );
}

#[test]
fn watch_idle_priority() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("watchdir");
    std::fs::create_dir_all(&dir).unwrap();
    let ch = WatchChannel::with_hooks(Arc::new(fake_pid_alive), Arc::new(now_ms));
    let c = watch_ctx(
        &dir,
        find_asset("watch-once.sh").as_deref(),
        "x",
        json!({}),
        "w-idle",
    );

    // no self-report -> Some(false)
    assert_eq!(ch.idle(&c), Some(false));
    // idle.json busy=true wins
    write_json(&dir.join("idle.json"), &json!({"busy": true}));
    assert_eq!(ch.idle(&c), Some(false));
    write_json(&dir.join("idle.json"), &json!({"idle": true}));
    assert_eq!(ch.idle(&c), Some(true));
    // ext.log fallback when idle.json has no verdict field
    std::fs::remove_file(dir.join("idle.json")).unwrap();
    write_file(
        &dir.join("ext.log"),
        "{\"ev\":\"agent_start\"}\n{\"ev\":\"agent_end\"}\n",
    );
    assert_eq!(ch.idle(&c), Some(true));
    // armed state fallback
    std::fs::remove_file(dir.join("ext.log")).unwrap();
    arm_watch(&dir, FAKE_PID, 5);
    assert_eq!(ch.idle(&c), Some(true));
}

#[test]
fn watch_inject_and_rearm() {
    let tmp = tempfile::tempdir().unwrap();
    let ch = WatchChannel::new();
    let asset = find_asset("watch-once.sh").expect("watch-once.sh asset must be present in repo");
    let mut c = ctx_base();
    c.params = pmap(
        json!({"watchDir": tmp.path().join("wd").display().to_string(), "assetPath": asset.display().to_string()}),
    );
    c.launch_path = Some("revive".to_string());
    let injected = ch
        .inject(&c)
        .expect("inject must succeed")
        .expect("inject descriptor");
    assert_eq!(injected["argv"], json!([]));
    assert_eq!(
        injected["env"]["CODINGHUB_WATCH_NOTIFY_PATTERN"],
        json!("^NEWMAIL")
    );
    assert!(
        injected["env"]["CODINGHUB_WATCH_DIR"]
            .as_str()
            .unwrap()
            .ends_with("wd")
    );
    // missing launch path -> Err (never silently default to panel, C1431)
    c.launch_path = None;
    assert!(ch.inject(&c).unwrap_err().contains("missing_launch_path"));
    // invalid launch path -> Err (never swallowed, C1431)
    c.launch_path = Some("bogus".to_string());
    assert!(
        ch.inject(&c)
            .unwrap_err()
            .contains("invalid_launch_path:bogus")
    );

    let params = pmap(json!({}));
    let omp = codinghub_mail::channels::watch::build_rearm_instruction(
        "omp",
        Path::new("/tmp/wd-x"),
        &params,
    )
    .unwrap();
    assert!(
        omp.contains("notify=\"^NEWMAIL\"")
            && omp.contains("timeout: 0")
            && omp.contains("CODINGHUB_WATCH_DIR=")
    );
    // C1436 #1 + Stage 192: the rearm script path is absolute (shared resolver),
    // never a bare relative `scripts/...` path, and no longer prefixed with `node `.
    assert!(
        omp.contains("\"/") && omp.contains("watch-once.sh") && !omp.contains(" node ") && !omp.contains("node \"") && !omp.contains("\"scripts/"),
        "rearm script path must be absolute and node-free: {omp}"
    );
    let agy = codinghub_mail::channels::watch::build_rearm_instruction(
        "agy",
        Path::new("/tmp/wd-x"),
        &params,
    )
    .unwrap();
    assert!(agy.contains("IsDaemon=true") && agy.contains("WaitMsBeforeAsync=500"));
}

#[test]
fn watch_raw_and_empty_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("watchdir");
    std::fs::create_dir_all(&dir).unwrap();
    arm_watch(&dir, FAKE_PID, 5);
    let ch = WatchChannel::with_hooks(Arc::new(fake_pid_alive), Arc::new(now_ms));
    let mut c = watch_ctx(
        &dir,
        find_asset("watch-once.sh").as_deref(),
        "/new",
        json!({}),
        "w-raw",
    );
    c.payload_kind = PayloadKind::RawCommand;
    let out = ch.deliver(&c);
    assert_eq!(out.reason.as_deref(), Some("raw_command_unsupported"));
    assert!(!out.uncertain);
    let c2 = watch_ctx(
        &dir,
        find_asset("watch-once.sh").as_deref(),
        "",
        json!({}),
        "w-empty",
    );
    let out2 = ch.deliver(&c2);
    assert_eq!(out2.reason.as_deref(), Some("empty_text"));
}

// ===========================================================================
// ext-inbox
// ===========================================================================

fn load_ext(dir: &Path, pid: i64, busy: bool) {
    std::fs::create_dir_all(dir).unwrap();
    write_json(
        &dir.join("ext.state.json"),
        &json!({"pid": pid, "loadedAt": "2026-01-01T00:00:00.000Z", "busy": busy, "lastEvent": if busy {"agent_start"} else {"ext-loaded"}}),
    );
}

fn ext_ctx(
    dir: &Path,
    asset: Option<&Path>,
    payload: &str,
    params: Value,
    id: &str,
) -> ChannelContext {
    let mut c = ctx_base();
    c.payload = payload.to_string();
    c.letter_id = Some(id.to_string());
    let mut p = json!({
        "enabled": true,
        "ackTimeoutMs": 2000,
        "pollMs": 20,
        "deliverAsBusy": "followUp",
        "inboxDir": dir.display().to_string(),
    });
    if let Some(a) = asset {
        p["assetPath"] = json!(a.display().to_string());
    }
    if let Value::Object(m) = params {
        for (k, v) in m {
            p[k] = v;
        }
    }
    c.params = pmap(p);
    c
}

#[test]
fn ext_meta_validate_and_strip_flags() {
    let ch = ExtInboxChannel::new();
    let meta = ch.meta();
    assert_eq!(meta.name, "ext-inbox");
    assert!(meta.needs.is_empty());
    ch.validate_params(&pmap(json!({}))).unwrap();
    for v in ["followUp", "steer", "nextTurn", "aside"] {
        ch.validate_params(&pmap(json!({"deliverAsBusy": v})))
            .unwrap();
    }
    for bad in [
        json!({"deliverAsBusy": "bogus"}),
        json!({"ackTimeoutMs": 99}),
        json!({"ackTimeoutMs": 30001}),
        json!({"pollMs": 19}),
        json!({"pollMs": 2001}),
        json!({"visibleTimeoutMs": 499}),
        json!({"inboxDir": 3}),
        json!({"nope": true}),
    ] {
        assert!(
            ch.validate_params(&pmap(bad.clone())).is_err(),
            "must reject {bad}"
        );
    }
    // stripForbiddenFlags (legacy inject assertion)
    let cleaned = strip_forbidden_flags(&[
        "-e".to_string(),
        "x.mjs".to_string(),
        "-ne".to_string(),
        "--no-extensions".to_string(),
        "--no-extensions=1".to_string(),
        "--model".to_string(),
        "y".to_string(),
    ]);
    assert_eq!(
        cleaned,
        vec![
            "-e".to_string(),
            "x.mjs".to_string(),
            "--model".to_string(),
            "y".to_string()
        ]
    );
}

#[test]
fn ext_probe_states_and_disabled_argv() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("inbox");
    let asset = find_asset("ext-inbox.mjs");
    let ch = ExtInboxChannel::with_hooks(Arc::new(fake_pid_alive));
    load_ext(&dir, FAKE_PID, false);
    let c = ext_ctx(&dir, asset.as_deref(), "x", json!({}), "e1");
    let probe = ch.probe(&c);
    assert!(probe.available, "{probe:?}");

    // -ne in fg argv disables extensions
    let mut c2 = ext_ctx(&dir, asset.as_deref(), "x", json!({}), "e1");
    c2.fg_argv = Some(vec!["pi".to_string(), "-ne".to_string()]);
    let probe = ch.probe(&c2);
    assert!(!probe.available);
    assert_eq!(probe.reason.as_deref(), Some("extensions_disabled_ne"));
    // explicit -e wins over -ne
    let mut c3 = ext_ctx(&dir, asset.as_deref(), "x", json!({}), "e1");
    c3.fg_argv = Some(vec![
        "pi".to_string(),
        "-ne".to_string(),
        "-e".to_string(),
        "x.mjs".to_string(),
    ]);
    assert!(ch.probe(&c3).available);

    // dead pid / missing state
    let ch_dead = ExtInboxChannel::with_hooks(Arc::new(fake_pid_dead));
    let probe = ch_dead.probe(&c);
    assert_eq!(probe.reason.as_deref(), Some("ext_not_loaded"));
    let dir2 = tmp.path().join("nope");
    std::fs::create_dir_all(&dir2).unwrap();
    let c4 = ext_ctx(&dir2, asset.as_deref(), "x", json!({}), "e1");
    assert_eq!(ch.probe(&c4).reason.as_deref(), Some("ext_not_loaded"));
}

fn spawn_ext_harness(
    node: &Path,
    asset: &Path,
    dir: &Path,
    calls_file: &Path,
    busy: bool,
) -> ChildGuard {
    let harness = tmp_harness_file(&format!("ext-inbox-harness-{}.mjs", std::process::id()));
    let asset_url = format!("file://{}", asset.display());
    let src = format!(
        "import ext from \"{asset_url}\";\n\
         import {{ writeFileSync }} from 'node:fs';\n\
         const calls = [];\n\
         const handlers = {{}};\n\
         const pi = {{\n\
           on(ev, fn) {{ handlers[ev] = fn; return () => {{}}; }},\n\
           sendUserMessage(text, opts) {{ if (text.includes('FAILME')) throw new Error('send boom'); calls.push({{text, opts: opts ?? null}}); writeFileSync(process.env.CALLS_FILE, JSON.stringify(calls)); }}\n\
         }};\n\
         const dispose = ext(pi);\n\
         if (process.env.FAKE_BUSY === '1' && handlers.agent_start) handlers.agent_start();\n\
         process.stdout.write('READY\\n');\n\
         setInterval(() => {{}}, 1000);\n"
    );
    write_file(&harness, &src);
    let child = Command::new(node)
        .arg(&harness)
        .env("CODINGHUB_EXT_INBOX_DIR", dir)
        .env("CALLS_FILE", calls_file)
        .env("FAKE_BUSY", if busy { "1" } else { "0" })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ext harness");
    ChildGuard(Some(child))
}

fn tmp_harness_file(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("m1d-test-{}-{name}", std::process::id()))
}

#[test]
fn ext_deliver_real_extension_idle_and_busy() {
    // C1434 §四.2 / C1436: missing node or receiver asset FAILS.
    let node = find_bin("node").expect("node binary must be present for real ext receiver test");
    let asset = find_asset("ext-inbox.mjs").expect("ext-inbox.mjs asset must be present in repo");

    // idle: single-arg sendUserMessage, immediate mode
    {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("inbox");
        // Not pre-created: the extension asset creates it 0700.
        let calls_file = tmp.path().join("calls.json");
        let _guard = spawn_ext_harness(&node, &asset, &dir, &calls_file, false);
        assert!(
            wait_until(|| dir.join("ext.state.json").exists(), 8000),
            "extension must write ext.state.json"
        );
        std::thread::sleep(Duration::from_millis(100));
        let ch = ExtInboxChannel::new();
        let c = ext_ctx(
            &dir,
            Some(&asset),
            "idle hello",
            json!({"ackTimeoutMs": 8000, "pollMs": 50}),
            "e-real-1",
        );
        let out = ch.deliver(&c);
        assert!(out.delivered && !out.uncertain, "idle deliver: {out:?}");
        let calls: Value =
            serde_json::from_str(&std::fs::read_to_string(&calls_file).unwrap_or_default())
                .unwrap_or(Value::Null);
        assert_eq!(calls[0]["text"], json!("idle hello"));
        assert_eq!(
            calls[0]["opts"],
            Value::Null,
            "idle must call sendUserMessage(text) single-arg"
        );
        let ack = out.ack.clone().unwrap();
        assert_eq!(ack["mode"], json!("immediate"));
        assert_eq!(ack["id"], json!("e-real-1"));
        assert_eq!(ack["busy"], json!(false));
        assert!(ack["ackMs"].as_i64().is_some_and(|v| v >= 0), "{ack}");
        #[cfg(unix)]
        {
            assert_eq!(mode_of(&dir), 0o700, "ext inbox dir must be 0700");
            let spool = dir.join("spool.jsonl");
            if spool.exists() {
                assert_eq!(mode_of(&spool), 0o600, "ext spool must be 0600");
            }
            assert_eq!(
                mode_of(&dir.join("ack.jsonl")),
                0o600,
                "ext ack file must be 0600"
            );
        }
    }

    // busy: deliverAs followUp (default) and nextTurn (custom)
    for (deliver_as, _label) in [("followUp", "default"), ("nextTurn", "custom")] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("inbox");
        std::fs::create_dir_all(&dir).unwrap();
        let calls_file = tmp.path().join("calls.json");
        let _guard = spawn_ext_harness(&node, &asset, &dir, &calls_file, true);
        assert!(
            wait_until(|| dir.join("ext.state.json").exists(), 8000),
            "extension must load (busy)"
        );
        std::thread::sleep(Duration::from_millis(150));
        let st: Value = read_json(&dir.join("ext.state.json"));
        assert_eq!(
            st["busy"],
            json!(true),
            "harness must have raised agent_start"
        );
        let ch = ExtInboxChannel::new();
        let c = ext_ctx(
            &dir,
            Some(&asset),
            "busy hello",
            json!({"ackTimeoutMs": 8000, "pollMs": 50, "deliverAsBusy": deliver_as}),
            "e-real-busy",
        );
        let out = ch.deliver(&c);
        assert!(
            out.delivered && !out.uncertain,
            "busy deliver {deliver_as}: {out:?}"
        );
        let calls: Value =
            serde_json::from_str(&std::fs::read_to_string(&calls_file).unwrap_or_default())
                .unwrap_or(Value::Null);
        assert_eq!(calls[0]["opts"]["deliverAs"], json!(deliver_as));
        assert_eq!(out.ack.clone().unwrap()["busy"], json!(true));
    }
}

#[test]
fn ext_peer_absent_no_ack_and_idle() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("inbox");
    std::fs::create_dir_all(&dir).unwrap();
    let asset = find_asset("ext-inbox.mjs");
    let ch = ExtInboxChannel::with_hooks(Arc::new(fake_pid_alive));

    // peer absent
    let c = ext_ctx(&dir, asset.as_deref(), "hi", json!({}), "e-absent");
    let out = ch.deliver(&c);
    assert!(!out.ok && !out.uncertain);
    assert_eq!(out.reason.as_deref(), Some("ext_not_loaded"));
    assert_eq!(ch.idle(&c), Some(false));

    // loaded but never consumes: retractable timeout
    load_ext(&dir, FAKE_PID, false);
    assert_eq!(ch.idle(&c), Some(true));
    let c2 = ext_ctx(
        &dir,
        asset.as_deref(),
        "hi",
        json!({"ackTimeoutMs": 100, "pollMs": 20}),
        "e-retract",
    );
    let out = ch.deliver(&c2);
    assert!(
        !out.ok && out.uncertain,
        "C1430 legacy unknown: ack_timeout returns uncertain without retracting: {out:?}"
    );
    assert_eq!(out.reason.as_deref(), Some("ack_timeout"));
    let spool = std::fs::read_to_string(dir.join("spool.jsonl")).unwrap_or_default();
    assert!(
        spool.contains("e-retract"),
        "C1430: spool keeps line for late ack / cleanupSiblingSpools: {spool}"
    );

    // busy idle follows state
    load_ext(&dir, FAKE_PID, true);
    let c3 = ext_ctx(&dir, asset.as_deref(), "x", json!({}), "e1");
    assert_eq!(ch.idle(&c3), Some(false));
}

#[test]
fn ext_no_ack_irretractable_taken() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("inbox");
    std::fs::create_dir_all(&dir).unwrap();
    load_ext(&dir, FAKE_PID, false);
    let spool = dir.join("spool.jsonl");
    let taken = dir.join("spool.taken");
    let spool2 = spool.clone();
    let taken2 = taken.clone();
    let taker = std::thread::spawn(move || {
        let _ = wait_until(
            || {
                let t = std::fs::read_to_string(&spool2).unwrap_or_default();
                if t.contains("e-taken") {
                    let _ = std::fs::rename(&spool2, &taken2);
                    true
                } else {
                    false
                }
            },
            5000,
        );
    });
    let ch = ExtInboxChannel::with_hooks(Arc::new(fake_pid_alive));
    let c = ext_ctx(
        &dir,
        find_asset("ext-inbox.mjs").as_deref(),
        "hi",
        json!({"ackTimeoutMs": 1500, "pollMs": 20}),
        "e-taken",
    );
    let out = ch.deliver(&c);
    let _ = taker.join();
    assert!(
        out.uncertain && !out.delivered,
        "taken-without-ack must be uncertain: {out:?}"
    );
    assert!(taken.exists(), "taker must have consumed the spool file");
}

#[test]
fn ext_inject_never_forbidden() {
    let tmp = tempfile::tempdir().unwrap();
    let ch = ExtInboxChannel::new();
    let asset = find_asset("ext-inbox.mjs").expect("ext-inbox.mjs asset must be present in repo");
    let mut c = ctx_base();
    c.params = pmap(
        json!({"inboxDir": tmp.path().join("inbox").display().to_string(), "assetPath": asset.display().to_string()}),
    );
    c.launch_path = Some("panel".to_string());
    let inj = ch.inject(&c).expect("inject ok").expect("inject desc");
    let argv: Vec<String> = inj["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    assert_eq!(argv[0], "-e");
    assert!(!argv.iter().any(|a| a == "-ne" || a == "--no-extensions"));
    assert_eq!(
        inj["env"]["CODINGHUB_EXT_DELIVER_AS_BUSY"],
        json!("followUp")
    );
}

// ===========================================================================
// opencode-plugin
// ===========================================================================

#[test]
fn plugin_meta_validate_safe_name() {
    let ch = OpencodePluginChannel::new();
    let meta = ch.meta();
    assert_eq!(meta.name, "opencode-plugin");
    assert!(meta.needs.is_empty());
    ch.validate_params(&pmap(json!({}))).unwrap();
    for bad in [
        json!({"ackTimeoutMs": 199}),
        json!({"pollMs": 49}),
        json!({"pollMs": 5001}),
        json!({"pluginName": 1}),
        json!({"spoolDir": false}),
        json!({"zzz": 1}),
    ] {
        assert!(
            ch.validate_params(&pmap(bad.clone())).is_err(),
            "must reject {bad}"
        );
    }
    assert_eq!(safe_plugin_name("codinghub-mail"), "codinghub-mail");
    assert_eq!(safe_plugin_name(""), "codinghub-mail");
    assert_eq!(safe_plugin_name("a b/c"), "a-b-c");
    assert_eq!(safe_plugin_name("../evil"), "--evil");
    assert!(!safe_plugin_name("../../etc/passwd").contains('/'));
}

fn load_plugin(dir: &Path, pid: i64, sessions: Option<Value>) {
    std::fs::create_dir_all(dir).unwrap();
    let mut st = json!({"pid": pid, "loadedAt": "2026-01-01T00:00:00.000Z", "version": "2.4.4", "directory": "/tmp"});
    if let Some(s) = sessions {
        st["sessions"] = s;
    }
    write_json(&dir.join("plugin.state.json"), &st);
}

fn plugin_ctx(
    dir: &Path,
    asset: Option<&Path>,
    payload: &str,
    params: Value,
    id: &str,
) -> ChannelContext {
    let mut c = ctx_base();
    c.payload = payload.to_string();
    c.letter_id = Some(id.to_string());
    let mut p = json!({
        "enabled": true,
        "ackTimeoutMs": 2000,
        "pollMs": 50,
        "pluginName": "codinghub-mail",
        "spoolDir": dir.display().to_string(),
    });
    if let Some(a) = asset {
        p["assetPath"] = json!(a.display().to_string());
    }
    if let Value::Object(m) = params {
        for (k, v) in m {
            p[k] = v;
        }
    }
    c.params = pmap(p);
    c
}

fn deploy_plugin(workdir: &Path) {
    let p = workdir.join(".opencode/plugins/codinghub-mail/index.ts");
    write_file(&p, "// deployed test plugin\n");
}

#[test]
fn plugin_probe_states() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("plugindir");
    let workdir = tmp.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    deploy_plugin(&workdir);
    let asset = find_asset("opencode-plugin-index.ts");
    let ch = OpencodePluginChannel::with_hooks(Arc::new(fake_pid_alive));
    load_plugin(&dir, FAKE_PID, None);
    let mut c = plugin_ctx(&dir, asset.as_deref(), "x", json!({}), "p1");
    c.cwd = Some(workdir.clone());
    let probe = ch.probe(&c);
    assert!(probe.available, "{probe:?}");

    // not deployed: fresh workdir without plugin file
    let work2 = tmp.path().join("work2");
    std::fs::create_dir_all(&work2).unwrap();
    let mut c2 = plugin_ctx(&dir, asset.as_deref(), "x", json!({}), "p1");
    c2.cwd = Some(work2);
    let probe = ch.probe(&c2);
    assert!(!probe.available);
    assert_eq!(probe.reason.as_deref(), Some("plugin_not_deployed"));

    // dead pid
    let ch_dead = OpencodePluginChannel::with_hooks(Arc::new(fake_pid_dead));
    assert_eq!(
        ch_dead.probe(&c).reason.as_deref(),
        Some("plugin_not_loaded")
    );

    // disabled / bad params
    let c3 = plugin_ctx(&dir, asset.as_deref(), "x", json!({"enabled": false}), "p1");
    assert_eq!(ch.probe(&c3).reason.as_deref(), Some("disabled"));
}

/// Spawns the real opencode-plugin asset (with the `@opencode/plugin`
/// import stubbed exactly like the legacy test transform) under node.
/// The fake session.prompt throws synchronously-rejecting on `FAILME`
/// text so the admitted:false path is a REAL receiver outcome.
fn spawn_plugin_harness(
    node: &Path,
    asset: &Path,
    dir: &Path,
    workdir: &Path,
    calls_file: &Path,
) -> ChildGuard {
    let source = std::fs::read_to_string(asset).unwrap();
    assert!(
        source.contains("from \"@opencode/plugin\""),
        "asset must use v2 import"
    );
    assert!(source.contains("Plugin.define("));
    assert!(
        !source.contains("session.list"),
        "must never fall back to session.list"
    );
    let transformed = source.replace(
        "import { Plugin } from \"@opencode/plugin\";",
        "const Plugin = { define: (x) => x };",
    );
    assert_ne!(transformed, source);
    let plugin_js = calls_file.with_extension("plugin-under-test.mjs");
    write_file(&plugin_js, &transformed);
    let harness = calls_file.with_extension("harness.mjs");
    let plugin_url = format!("file://{}", plugin_js.display());
    let harness_src = format!(
        "import plugin from \"{plugin_url}\";\n\
         import {{ writeFileSync }} from 'node:fs';\n\
         const calls = [];\n\
         const ctx = {{\n\
           session: {{ prompt: async (arg) => {{ if (arg.text && String(arg.text).includes('FAILME')) throw new Error('prompt boom'); calls.push(arg); writeFileSync(process.env.CALLS_FILE, JSON.stringify(calls)); }} }},\n\
           app: {{ version: '2.4.4' }},\n\
           location: {{ directory: process.env.WORKDIR }}\n\
         }};\n\
         const dispose = await plugin.setup(ctx);\n\
         process.stdout.write('READY\\n');\n\
         setInterval(() => {{}}, 1000);\n"
    );
    write_file(&harness, &harness_src);
    let child = Command::new(node)
        .arg(&harness)
        .env("CODINGHUB_OPENCODE_PLUGIN_DIR", dir)
        .env("CODINGHUB_OPENCODE_PLUGIN_POLL_MS", "50")
        .env("CALLS_FILE", calls_file)
        .env("WORKDIR", workdir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn plugin harness");
    let guard = ChildGuard(Some(child));
    assert!(
        wait_until(|| dir.join("plugin.state.json").exists(), 8000),
        "plugin must write plugin.state.json"
    );
    std::thread::sleep(Duration::from_millis(100));
    guard
}

#[test]
fn plugin_deliver_real_asset() {
    // C1434 §四.2 / C1436: missing node or receiver asset FAILS.
    let node = find_bin("node").expect("node binary must be present for real plugin receiver test");
    let asset = find_asset("opencode-plugin-index.ts")
        .expect("opencode-plugin-index.ts asset must be present in repo");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("plugindir");
    let workdir = tmp.path().join("work");
    // plugindir deliberately not pre-created: the plugin asset creates
    // it 0700 itself.
    std::fs::create_dir_all(&workdir).unwrap();
    deploy_plugin(&workdir);
    let calls_file = tmp.path().join("calls.json");
    let _guard = spawn_plugin_harness(&node, &asset, &dir, &workdir, &calls_file);

    std::thread::sleep(Duration::from_millis(100));

    let ch = OpencodePluginChannel::new();
    let mut c = plugin_ctx(
        &dir,
        Some(&asset),
        "plugin hello",
        json!({"ackTimeoutMs": 8000, "pollMs": 50}),
        "p-real-1",
    );
    c.native_id = Some("ses_line".to_string());
    c.cwd = Some(workdir.clone());
    let out = ch.deliver(&c);
    assert!(out.delivered && !out.uncertain, "plugin deliver: {out:?}");
    let calls: Value =
        serde_json::from_str(&std::fs::read_to_string(&calls_file).unwrap_or_default())
            .unwrap_or(Value::Null);
    assert_eq!(calls[0]["sessionID"], json!("ses_line"));
    assert_eq!(calls[0]["text"], json!("plugin hello"));
    assert!(
        !calls[0].as_object().unwrap().contains_key("model"),
        "no model unless line carries one"
    );
    // All ack fields: id / sessionId / ackMs.
    let ack = out.ack.clone().expect("plugin ack present");
    assert_eq!(ack["id"], json!("p-real-1"));
    assert_eq!(ack["sessionId"], json!("ses_line"));
    assert!(ack["ackMs"].as_i64().is_some_and(|v| v >= 0), "{ack}");
    #[cfg(unix)]
    {
        assert_eq!(mode_of(&dir), 0o700, "plugin dir must be 0700");
        let spool = dir.join("spool.jsonl");
        if spool.exists() {
            assert_eq!(mode_of(&spool), 0o600, "plugin spool must be 0600");
        }
        assert_eq!(
            mode_of(&dir.join("ack.jsonl")),
            0o600,
            "plugin ack file must be 0600"
        );
    }
}

#[test]
fn plugin_deliver_real_asset_passes_ctx_model() {
    // C1436 extra: `ctx.model` (explicit field) must reach the real
    // receiver as `{providerID, modelID}` on session.prompt.
    let node = find_bin("node").expect("node binary must be present for real plugin receiver test");
    let asset = find_asset("opencode-plugin-index.ts")
        .expect("opencode-plugin-index.ts asset must be present in repo");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("plugindir");
    let workdir = tmp.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    deploy_plugin(&workdir);
    let calls_file = tmp.path().join("calls.json");
    let _guard = spawn_plugin_harness(&node, &asset, &dir, &workdir, &calls_file);
    let ch = OpencodePluginChannel::new();
    let mut c = plugin_ctx(
        &dir,
        Some(&asset),
        "model hello",
        json!({"ackTimeoutMs": 8000, "pollMs": 50}),
        "p-model-1",
    );
    c.native_id = Some("ses_model".to_string());
    c.cwd = Some(workdir.clone());
    c.model = Some("testprov/testmodel".to_string());
    let out = ch.deliver(&c);
    assert!(out.delivered && !out.uncertain, "plugin deliver: {out:?}");
    let calls: Value =
        serde_json::from_str(&std::fs::read_to_string(&calls_file).unwrap_or_default())
            .unwrap_or(Value::Null);
    assert_eq!(calls[0]["sessionID"], json!("ses_model"));
    assert_eq!(
        calls[0]["model"],
        json!({"providerID": "testprov", "modelID": "testmodel"}),
        "real receiver must get ctx.model: {calls}"
    );
}

#[test]
fn plugin_deliver_real_admitted_false_rejected() {
    // C1436 extra: a REAL `admitted: false` ack from the plugin asset
    // (session.prompt rejects) maps to a definite rejection, never
    // delivered/uncertain.
    let node = find_bin("node").expect("node binary must be present for real plugin receiver test");
    let asset = find_asset("opencode-plugin-index.ts")
        .expect("opencode-plugin-index.ts asset must be present in repo");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("plugindir");
    let workdir = tmp.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    deploy_plugin(&workdir);
    let calls_file = tmp.path().join("calls.json");
    let _guard = spawn_plugin_harness(&node, &asset, &dir, &workdir, &calls_file);
    let ch = OpencodePluginChannel::new();
    let mut c = plugin_ctx(
        &dir,
        Some(&asset),
        "FAILME hello",
        json!({"ackTimeoutMs": 8000, "pollMs": 50}),
        "p-fail-1",
    );
    c.native_id = Some("ses_fail".to_string());
    c.cwd = Some(workdir.clone());
    let out = ch.deliver(&c);
    assert!(
        !out.ok && !out.delivered && !out.uncertain,
        "admitted:false must be a definite rejection: {out:?}"
    );
    assert!(
        out.reason.as_deref().unwrap_or("").contains("prompt boom"),
        "reason must carry receiver err: {out:?}"
    );
    let det = out.details.clone().expect("rejection details present");
    assert_eq!(det["id"], json!("p-fail-1"));
}

#[test]
fn plugin_session_resolution_and_peer_cases() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("plugindir");
    let asset = find_asset("opencode-plugin-index.ts");
    let ch = OpencodePluginChannel::with_hooks(Arc::new(fake_pid_alive));

    // peer absent (not loaded)
    let c = plugin_ctx(&dir, asset.as_deref(), "hi", json!({}), "p-absent");
    let out = ch.deliver(&c);
    assert!(!out.ok && !out.uncertain);
    assert_eq!(out.reason.as_deref(), Some("plugin_not_loaded"));

    // loaded, no session anywhere -> missing_session_id (never session.list[0])
    std::fs::create_dir_all(&dir).unwrap();
    load_plugin(&dir, FAKE_PID, None);
    let c2 = plugin_ctx(&dir, asset.as_deref(), "hi", json!({}), "p-nosess");
    let out = ch.deliver(&c2);
    assert_eq!(out.reason.as_deref(), Some("missing_session_id"));
    assert!(!out.uncertain);

    // C1436 #4: a stale `extra.liveSessions` snapshot must be IGNORED —
    // with no live state sessions the result stays missing_session_id.
    let mut c_stale = c2.clone();
    c_stale
        .extra
        .insert("liveSessions".to_string(), json!(["ses_stale_snapshot"]));
    let out = ch.deliver(&c_stale);
    assert_eq!(
        out.reason.as_deref(),
        Some("missing_session_id"),
        "stale extra.liveSessions must never resolve a session: {out:?}"
    );

    // two live sessions -> rejected, never guess
    load_plugin(
        &dir,
        FAKE_PID,
        Some(json!([
            {"id": "ses_a", "alive": true, "directory": "/tmp"},
            {"id": "ses_b", "alive": true, "directory": "/tmp"},
        ])),
    );
    let out = ch.deliver(&c2);
    assert_eq!(out.reason.as_deref(), Some("multiple_live_sessions_in_dir"));

    // exactly one live session -> resolves (then ack-timeout retracts: no consumer)
    load_plugin(
        &dir,
        FAKE_PID,
        Some(json!([{"id": "ses_only", "alive": true, "directory": "/tmp"}])),
    );
    let c3 = plugin_ctx(
        &dir,
        asset.as_deref(),
        "hi",
        json!({"ackTimeoutMs": 200}),
        "p-retract",
    );
    let out = ch.deliver(&c3);
    assert!(
        !out.ok && out.uncertain,
        "C1430 legacy unknown: ack_timeout returns uncertain without retracting: {out:?}"
    );
    assert_eq!(out.reason.as_deref(), Some("ack_timeout"));
    let spool = std::fs::read_to_string(dir.join("spool.jsonl")).unwrap_or_default();
    assert!(spool.contains("p-retract"));

    // rotate-first guard (stage167 W0-2): no fresh id -> fail closed before spool
    let load2 = tmp.path().join("plugindir2");
    std::fs::create_dir_all(&load2).unwrap();
    load_plugin(&load2, FAKE_PID, None);
    let mut c4 = plugin_ctx(
        &load2,
        asset.as_deref(),
        "first sentence",
        json!({}),
        "p-rot",
    );
    c4.is_rotate_first_sentence = true;
    let out = ch.deliver(&c4);
    assert_eq!(
        out.reason.as_deref(),
        Some("rotate_first_sentence_missing_fresh_id")
    );
    assert!(
        !dir.join("spool.jsonl").exists()
            || !std::fs::read_to_string(load2.join("spool.jsonl"))
                .unwrap_or_default()
                .contains("p-rot")
    );
}

#[test]
fn plugin_no_ack_irretractable_and_inject() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("plugindir");
    std::fs::create_dir_all(&dir).unwrap();
    load_plugin(&dir, FAKE_PID, None);
    let spool = dir.join("spool.jsonl");
    let spool2 = spool.clone();
    let taker = std::thread::spawn(move || {
        let _ = wait_until(
            || {
                let t = std::fs::read_to_string(&spool2).unwrap_or_default();
                if t.contains("p-taken") {
                    let _ = std::fs::rename(&spool2, spool2.with_extension("taken"));
                    true
                } else {
                    false
                }
            },
            5000,
        );
    });
    let ch = OpencodePluginChannel::with_hooks(Arc::new(fake_pid_alive));
    let mut c = plugin_ctx(
        &dir,
        find_asset("opencode-plugin-index.ts").as_deref(),
        "hi",
        json!({"ackTimeoutMs": 1500, "pollMs": 50}),
        "p-taken",
    );
    c.native_id = Some("ses_x".to_string());
    let out = ch.deliver(&c);
    let _ = taker.join();
    assert!(
        out.uncertain && !out.delivered,
        "taken-without-ack: {out:?}"
    );

    // inject deploys v2 plugin body + env (missing asset FAILS, C1434 §四.2)
    let ch2 = OpencodePluginChannel::new();
    let asset = find_asset("opencode-plugin-index.ts")
        .expect("opencode-plugin-index.ts asset must be present in repo");
    let mut c2 = ctx_base();
    let p = json!({"spoolDir": dir.display().to_string(), "pluginName": "codinghub-mail", "assetPath": asset.display().to_string()});
    c2.params = pmap(p);
    c2.launch_path = Some("panel".to_string());
    let inj = ch2
        .inject(&c2)
        .expect("inject with readable asset ok")
        .expect("inject descriptor");
    assert_eq!(
        inj["files"][0]["path"],
        json!(".opencode/plugins/codinghub-mail/index.ts")
    );
    assert!(
        inj["files"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Plugin.define(")
    );
    assert_eq!(
        inj["env"]["CODINGHUB_OPENCODE_PLUGIN_POLL_MS"],
        json!("300")
    );
}

// ===========================================================================
// editor
// ===========================================================================

#[derive(Clone, PartialEq)]
#[allow(dead_code)]
enum EnvMode {
    OkChecked,
    Mismatch,
    Unchecked,
}

#[derive(Default)]
struct FakeEditorState {
    keys: Vec<String>,
    box_text: String,
    wrapper: Option<PathBuf>,
    editor_dir: Option<PathBuf>,
    target: Option<PathBuf>,
    run_wrapper: bool,
    env_mode: Option<EnvMode>,
    submit_clears: bool,
    /// When true, a ctrl+g hotkey acks by reading the command `id` file
    /// the channel just wrote (proves which receipt id was generated).
    auto_ack: bool,
    /// Sleep this long inside a ctrl+g send (after the ack deadline has
    /// started) so the zero-remaining-ms re-check path is exercised.
    hotkey_delay_ms: u64,
}

struct FakeEditor {
    st: Mutex<FakeEditorState>,
}

impl FakeEditor {
    fn new() -> Self {
        Self {
            st: Mutex::new(FakeEditorState::default()),
        }
    }
    fn keys(&self) -> Vec<String> {
        self.st.lock().unwrap().keys.clone()
    }
    #[allow(dead_code)]
    fn box_text(&self) -> String {
        self.st.lock().unwrap().box_text.clone()
    }
}

impl EditorTerminal for FakeEditor {
    fn send_keys(&self, _ctx: &ChannelContext, key: &str) -> KeyResult {
        if key == "ctrl+g" {
            let delay = self.st.lock().unwrap().hotkey_delay_ms;
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay));
            }
        }
        let mut st = self.st.lock().unwrap();
        st.keys.push(key.to_string());
        if key == "ctrl+g" && st.auto_ack {
            if let Some(dir) = st.editor_dir.clone() {
                let id = std::fs::read_to_string(dir.join("id"))
                    .map(|t| t.trim().to_string())
                    .unwrap_or_default();
                if !id.is_empty() {
                    let line = format!(
                        "{{\"id\":\"{id}\",\"op\":\"replace\",\"ok\":true,\"draftBytes\":0}}\n"
                    );
                    use std::io::Write as _;
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(dir.join("ack.jsonl"))
                    {
                        let _ = f.write_all(line.as_bytes());
                    }
                }
            }
        } else if key == "ctrl+g" && st.run_wrapper {
            if let (Some(wrapper), Some(target), Some(dir)) =
                (st.wrapper.clone(), st.target.clone(), st.editor_dir.clone())
            {
                let _ = Command::new("bash")
                    .arg(&wrapper)
                    .arg(&target)
                    .env("CODINGHUB_EDITOR_DIR", &dir)
                    .output();
                if let Ok(content) = std::fs::read_to_string(&target) {
                    st.box_text = content;
                }
            }
        } else if key == "enter" && st.submit_clears {
            st.box_text = String::new();
        }
        KeyResult {
            ok: true,
            reason: None,
        }
    }

    fn read_screen_text(&self, _ctx: &ChannelContext) -> Option<String> {
        let st = self.st.lock().unwrap();
        // Render a rule-bounded claude box so the real m1b locate
        // oracle recognises it (single-line screens are ambiguous
        // under a `rule`-ended body spec).
        let rule = "─".repeat(8);
        if st.box_text.is_empty() {
            return Some(format!("{rule}\n❯\n{rule}"));
        }
        let mut lines: Vec<String> = st.box_text.lines().map(str::to_string).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        let first = lines.remove(0);
        let mut out = format!("{rule}\n❯ {first}");
        for line in lines {
            out.push_str(&format!("\n  {line}"));
        }
        out.push_str(&format!("\n{rule}"));
        Some(out)
    }

    fn locate(
        &self,
        _ctx: &ChannelContext,
        screen: &str,
    ) -> Option<codinghub_mail::input::lib::LocateResult> {
        // The fake screen is claude-shaped (`❯ …`); locate it with the
        // real m1b spec/locate oracle.
        let spec = codinghub_mail::input::lib::get_input_spec("claude");
        let loc = codinghub_mail::input::lib::locate_input(screen, &spec);
        if loc.state == "ambiguous" || loc.state == "unknown" {
            None
        } else {
            Some(loc)
        }
    }

    fn can_verify(&self, _ctx: &ChannelContext) -> bool {
        true
    }

    fn check_editor_env(&self, _ctx: &ChannelContext, _wrapper: &Path) -> EnvCheck {
        match self.st.lock().unwrap().env_mode.clone() {
            Some(EnvMode::Mismatch) => EnvCheck::Mismatch,
            Some(EnvMode::OkChecked) => EnvCheck::Ok { checked: true },
            _ => EnvCheck::Ok { checked: false },
        }
    }
}

fn editor_ctx(
    dir: &Path,
    wrapper: Option<&Path>,
    payload: &str,
    params: Value,
    id: &str,
) -> ChannelContext {
    let mut c = ctx_base();
    c.payload = payload.to_string();
    c.letter_id = Some(id.to_string());
    let mut p = json!({
        "enabled": true,
        "ackTimeoutMs": 3000,
        "hotkey": "ctrl+g",
        "submitKey": "enter",
        "wrapperTimeoutSec": 10,
        "editorDir": dir.display().to_string(),
    });
    if let Some(w) = wrapper {
        p["assetPath"] = json!(w.display().to_string());
    }
    if let Value::Object(m) = params {
        for (k, v) in m {
            p[k] = v;
        }
    }
    c.params = pmap(p);
    c
}

#[test]
fn editor_meta_validate() {
    let ch = EditorChannel::new();
    let meta = ch.meta();
    assert_eq!(meta.name, "editor");
    assert_eq!(meta.needs, &["screen", "stash"]);
    assert_eq!(FILE_PATTERNS.len(), 5);
    ch.validate_params(&pmap(json!({}))).unwrap();
    ch.validate_params(&pmap(
        json!({"wrapperTimeoutSec": 5, "hotkey": "ctrl+x", "filePatterns": ["/tmp/x-*.txt"]}),
    ))
    .unwrap();
    for bad in [
        json!({"ackTimeoutMs": 199}),
        json!({"wrapperTimeoutSec": 1}),
        json!({"wrapperTimeoutSec": 61}),
        json!({"hotkey": 1}),
        json!({"filePatterns": "x"}),
        json!({"filePatterns": [1]}),
        json!({"bogus": 1}),
    ] {
        assert!(
            ch.validate_params(&pmap(bad.clone())).is_err(),
            "must reject {bad}"
        );
    }
}

#[test]
fn editor_wrapper_signature_matrix() {
    // C1434 §四.1/#2: temp files under a `/tmp/m1d-sig-<pid>-<uniq>`
    // root (never `tempfile::tempdir()` / `$TMPDIR`), Drop-guarded;
    // missing bash/wrapper FAILS.
    let bash = find_bin("bash").expect("bash binary must be present for editor wrapper test");
    let wrapper =
        find_asset("editor-wrapper.sh").expect("editor-wrapper.sh asset must be present in repo");
    let mut guard = SigTmpGuard::new("sigmatrix");
    let tmp_root = guard.root().to_path_buf();
    let uniq = format!("{}-{}", std::process::id(), now_ms());
    // Wrapper signatures are anchored at /tmp: the agy/omp files sit
    // directly in /tmp and the claude/pi dirs are direct /tmp children.
    let direct_a = PathBuf::from("/tmp").join(format!("jetski-prompt-{uniq}.txt"));
    let direct_omp = PathBuf::from("/tmp").join(format!("omp-editor-{uniq}.omp.md"));
    let direct_claude_dir = PathBuf::from("/tmp").join(format!("claude-host-m1d-{uniq}"));
    let direct_pi_dir = PathBuf::from("/tmp").join(format!("pi-editor-m1d-{uniq}"));
    for extra in [
        direct_a.clone(),
        direct_omp.clone(),
        direct_claude_dir.clone(),
        direct_pi_dir.clone(),
    ] {
        guard.track(extra);
    }
    let cases: Vec<(PathBuf, &str)> = vec![
        (direct_a.clone(), "agy"),
        (direct_claude_dir.join("claude-prompt-a.md"), "claude"),
        (direct_pi_dir.join("prompt.md"), "pi"),
        (direct_omp.clone(), "omp"),
        (tmp_root.join("home/.codex/editor/.tmp-a.md"), "codex"),
    ];
    for (target, engine) in &cases {
        let edir = tmp_root.join(format!("edir-{engine}"));
        std::fs::create_dir_all(&edir).unwrap();
        write_file(target, "ORIGINAL");
        let out = Command::new(&bash)
            .arg(&wrapper)
            .arg(target)
            .env("CODINGHUB_EDITOR_DIR", &edir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "wrapper pass for {engine}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(target).unwrap(),
            "ORIGINAL",
            "no-command pass must not modify file ({engine})"
        );
        let ack_text = std::fs::read_to_string(edir.join("ack.jsonl")).unwrap_or_default();
        assert!(
            ack_text.contains("\"pass\"") && ack_text.contains(engine),
            "ack pass {engine}: {ack_text}"
        );
        assert!(
            std::fs::read_to_string(edir.join("editor.log"))
                .unwrap_or_default()
                .contains("pass")
        );
    }
    // unknown signature -> REJECT exit 1
    let edir = tmp_root.join("edir-reject");
    std::fs::create_dir_all(&edir).unwrap();
    let bad_target = tmp_root.join("random.txt");
    write_file(&bad_target, "ORIGINAL");
    let out = Command::new(&bash)
        .arg(&wrapper)
        .arg(&bad_target)
        .env("CODINGHUB_EDITOR_DIR", &edir)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let ack_text = std::fs::read_to_string(edir.join("ack.jsonl")).unwrap_or_default();
    assert!(ack_text.contains("unknown_file_signature"), "{ack_text}");
    // `guard` Drop removes the sig root + every tracked /tmp path,
    // on success or on panic above.
}

#[test]
fn editor_deliver_real_wrapper_restores_draft() {
    // C1434 §四.1/#2: `/tmp/m1d-sig-<pid>-<uniq>` root + Drop guard;
    // missing wrapper/bash FAILS (never a silent pass).
    let wrapper =
        find_asset("editor-wrapper.sh").expect("editor-wrapper.sh asset must be present in repo");
    let _bash = find_bin("bash").expect("bash binary must be present for editor wrapper test");
    let mut guard = SigTmpGuard::new("restore");
    let editor_dir = guard.root().join("editordir");
    let uniq = format!("{}-{}", std::process::id(), now_ms());
    let pi_direct_dir = PathBuf::from("/tmp").join(format!("pi-editor-m1d-restore-{uniq}"));
    guard.track(pi_direct_dir.clone());
    let target = pi_direct_dir.join("prompt.md");
    let draft = "用户原始草稿 café ☕\n第二行 draft";
    write_file(&target, draft);

    let fake = Arc::new(FakeEditor::new());
    {
        let mut st = fake.st.lock().unwrap();
        st.wrapper = Some(wrapper.clone());
        st.editor_dir = Some(editor_dir.clone());
        st.target = Some(target.clone());
        st.run_wrapper = true;
        st.submit_clears = true;
        st.env_mode = Some(EnvMode::OkChecked);
    }
    let ch = EditorChannel::with_terminal(fake.clone());
    let mut c = editor_ctx(
        &editor_dir,
        Some(&wrapper),
        "〔通知 e-real-1〕你有 1 封新信",
        json!({}),
        "e-real-1",
    );
    c.engine = "pi".to_string();
    let out = ch.deliver(&c);
    assert!(out.delivered && !out.uncertain, "editor deliver: {out:?}");
    assert_eq!(
        fake.keys(),
        vec![
            "ctrl+g".to_string(),
            "enter".to_string(),
            "ctrl+g".to_string()
        ]
    );
    // wrapper restore put the original draft back byte-for-byte
    assert_eq!(std::fs::read_to_string(&target).unwrap(), draft);
    let ack = out.ack.clone().expect("editor ack present");
    assert_eq!(ack["id"], json!("e-real-1"));
    assert!(ack["ackMs"].as_i64().is_some_and(|v| v >= 0), "{ack}");
    assert_eq!(ack["draftRestored"], json!(true));
    let ack_text = std::fs::read_to_string(editor_dir.join("ack.jsonl")).unwrap_or_default();
    assert!(
        ack_text.contains("\"replace\"") && ack_text.contains("\"restore\""),
        "{ack_text}"
    );
    #[cfg(unix)]
    {
        assert_eq!(mode_of(&editor_dir), 0o700, "editor dir must be 0700");
        assert_eq!(
            mode_of(&editor_dir.join("ack.jsonl")),
            0o600,
            "editor ack file must be 0600"
        );
    }
    // `guard` Drop cleans the sig root + the /tmp pi dir on any exit.
}

#[test]
fn editor_peer_absent_busy_env_and_handshake_cases() {
    let tmp = tempfile::tempdir().unwrap();
    let editor_dir = tmp.path().join("editordir");
    std::fs::create_dir_all(&editor_dir).unwrap();
    let wrapper = tmp.path().join("fake-wrapper.sh");
    write_file(&wrapper, "#!/bin/sh\nexit 0\n");
    // make executable
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755));
    }
    let fake = Arc::new(FakeEditor::new());
    let ch = EditorChannel::with_terminal(fake.clone());

    // busy -> probe editor_requires_idle, deliver editor_busy_unsupported, zero keys
    let mut c = editor_ctx(&editor_dir, Some(&wrapper), "hi", json!({}), "e-busy");
    c.is_busy = true;
    let probe = ch.probe(&c);
    assert_eq!(probe.reason.as_deref(), Some("editor_requires_idle"));
    let out = ch.deliver(&c);
    assert_eq!(out.reason.as_deref(), Some("editor_busy_unsupported"));
    assert!(!out.uncertain);
    assert!(fake.keys().is_empty(), "busy must send zero keys");

    // env mismatch
    fake.st.lock().unwrap().env_mode = Some(EnvMode::Mismatch);
    let probe = ch.probe(&editor_ctx(
        &editor_dir,
        Some(&wrapper),
        "hi",
        json!({}),
        "e-env",
    ));
    assert_eq!(probe.reason.as_deref(), Some("editor_env_mismatch"));
    fake.st.lock().unwrap().env_mode = Some(EnvMode::OkChecked);

    // wrapper missing -> peer absent clean failure
    let cm = editor_ctx(
        &editor_dir,
        Some(Path::new("/nonexistent/editor-wrapper.sh")),
        "hi",
        json!({}),
        "e-miss",
    );
    let out = ch.deliver(&cm);
    assert!(!out.ok && !out.uncertain);
    assert_eq!(out.reason.as_deref(), Some("wrapper_missing"));

    // handshake timeout: hotkey sent, wrapper never acks -> uncertain (no second delivery)
    let fake2 = Arc::new(FakeEditor::new());
    // run_wrapper stays false: wrapper script never invoked, no ack ever written
    let ch2 = EditorChannel::with_terminal(fake2.clone());
    let c2 = editor_ctx(
        &editor_dir,
        Some(&wrapper),
        "hi",
        json!({"ackTimeoutMs": 300}),
        "e-timeout",
    );
    let out = ch2.deliver(&c2);
    assert!(
        out.uncertain && !out.delivered,
        "handshake timeout must be uncertain: {out:?}"
    );
    assert_eq!(out.reason.as_deref(), Some("editor_handshake_timeout"));
    assert_eq!(fake2.keys(), vec!["ctrl+g".to_string()]);
    // command files cleaned for our id
    assert!(
        !editor_dir.join("cmd.json").exists(),
        "stale command must be cleaned"
    );

    // raw-command is accepted by editor (typing-capable channel)
    let fake3 = Arc::new(FakeEditor::new());
    {
        let mut st = fake3.st.lock().unwrap();
        st.run_wrapper = false;
        st.submit_clears = true;
    }
    // pre-write a reject ack flow: run wrapper? simpler: fake never acks -> uncertain proves raw not rejected upfront
    let ch3 = EditorChannel::with_terminal(fake3);
    let mut c3 = editor_ctx(
        &editor_dir,
        Some(&wrapper),
        "/new",
        json!({"ackTimeoutMs": 300}),
        "e-raw",
    );
    c3.payload_kind = PayloadKind::RawCommand;
    let out = ch3.deliver(&c3);
    assert_ne!(out.reason.as_deref(), Some("raw_command_unsupported"));
}

// ===========================================================================
// pty (fake terminal + real tmux)
// ===========================================================================

#[derive(Clone, PartialEq)]
#[allow(dead_code)]
enum FakeSubmit {
    Ok,
    Uncertain,
    NotReady,
}

#[derive(Default)]
struct FakePtyState {
    box_text: String,
    events: Vec<String>,
    stash_fail: bool,
    stash_seq: u32,
    stashes: HashMap<String, String>,
    meta_patches: Vec<(String, Value)>,
    paste_fail_phase: Option<String>, // "precheck" | "pasted"
    submit_mode: Option<FakeSubmit>,
    restore_fail: bool,
    locate_state: Option<String>, // override probe state
    /// When true, clear_input reports placeholder_dropped and leaves
    /// the (placeholder) box text untouched (PRESEND loop-back test).
    clear_placeholder_dropped: bool,
    /// PRESEND-sequence mode: 1st read ready (snapshot), later reads a
    /// placeholder draft (presend backdoor), exercising the loop-back.
    presend_placeholder: bool,
    presend_reads: u32,
    /// 1-based clear counter + failing call number (pre-enter scrub tests).
    clear_calls: usize,
    fail_clear_on_call: Option<usize>,
    /// 0 = plain `❯ …` screen, 1 = boxed `│ ❯ …`, 2 = boxed with trailing `│`.
    boxed_screen: u8,
}

struct FakePty {
    st: Mutex<FakePtyState>,
}

impl FakePty {
    fn new(box_text: &str) -> Self {
        Self {
            st: Mutex::new(FakePtyState {
                box_text: box_text.to_string(),
                ..Default::default()
            }),
        }
    }
    #[allow(dead_code)]
    fn box_text(&self) -> String {
        self.st.lock().unwrap().box_text.clone()
    }
    fn events(&self) -> Vec<String> {
        self.st.lock().unwrap().events.clone()
    }
}

impl PtyTerminal for FakePty {
    fn read_screen_pair(
        &self,
        _ctx: &ChannelContext,
        _term: &str,
        _engine: &str,
    ) -> Result<ScreenRec, String> {
        let mut st = self.st.lock().unwrap();
        st.events.push("read".to_string());
        if st.presend_placeholder {
            st.presend_reads += 1;
            if st.presend_reads == 1 {
                return Ok(ScreenRec {
                    state: "ready".to_string(),
                    draft_text: String::new(),
                    typed: false,
                });
            }
            st.box_text = "Type your message".to_string();
            return Ok(ScreenRec {
                state: "placeholder".to_string(),
                draft_text: st.box_text.clone(),
                typed: false,
            });
        }
        let state = st.locate_state.clone().unwrap_or_else(|| {
            if st.box_text.is_empty() {
                "ready".to_string()
            } else {
                "draft".to_string()
            }
        });
        let draft_text = if state == "draft" || state == "placeholder" {
            st.box_text.clone()
        } else {
            String::new()
        };
        Ok(ScreenRec {
            state,
            draft_text,
            typed: false,
        })
    }

    fn locate(&self, _ctx: &ChannelContext, _term: &str, _engine: &str) -> LocateRec {
        let st = self.st.lock().unwrap();
        let state = if st.box_text.is_empty() {
            "ready".to_string()
        } else {
            "draft".to_string()
        };
        LocateRec {
            ok: true,
            state,
            text: st.box_text.clone(),
            reason: None,
        }
    }

    fn clear_input(
        &self,
        _ctx: &ChannelContext,
        _term: &str,
        _engine: &str,
        _allow: bool,
    ) -> ClearRec {
        let mut st = self.st.lock().unwrap();
        st.events.push("clear".to_string());
        st.clear_calls += 1;
        if st.fail_clear_on_call == Some(st.clear_calls) {
            // Scrub failure (e.g. auth card blocking input): box untouched.
            return ClearRec {
                ok: false,
                reason: Some("blocked".to_string()),
                placeholder_dropped: false,
            };
        }
        if st.clear_placeholder_dropped {
            return ClearRec {
                ok: true,
                reason: None,
                placeholder_dropped: true,
            };
        }
        st.box_text = String::new();
        ClearRec {
            ok: true,
            reason: None,
            placeholder_dropped: false,
        }
    }

    fn paste_mail(
        &self,
        _ctx: &ChannelContext,
        _term: &str,
        _engine: &str,
        text: &str,
    ) -> PasteRec {
        let mut st = self.st.lock().unwrap();
        st.events.push("paste".to_string());
        match st.paste_fail_phase.as_deref() {
            Some("precheck") => PasteRec {
                ok: false,
                phase: Some("precheck".to_string()),
                reason: Some("not_ready".to_string()),
                verified_via: None,
                anchor: None,
            },
            Some("pasted") => {
                let half = text
                    .chars()
                    .take(text.chars().count() / 2)
                    .collect::<String>();
                st.box_text = half;
                PasteRec {
                    ok: false,
                    phase: Some("pasted".to_string()),
                    reason: Some("paste_mismatch".to_string()),
                    verified_via: None,
                    anchor: None,
                }
            }
            _ => {
                st.box_text = text.to_string();
                PasteRec {
                    ok: true,
                    phase: Some("pasted".to_string()),
                    reason: None,
                    verified_via: Some("locate".to_string()),
                    anchor: Some(codinghub_mail::input::lib::PasteAnchor {
                        prompt_row: 1,
                        body_end_row: 2,
                    }),
                }
            }
        }
    }

    fn submit(
        &self,
        _ctx: &ChannelContext,
        _term: &str,
        _engine: &str,
        _expect: &str,
        _anchor: Option<codinghub_mail::input::lib::PasteAnchor>,
    ) -> SubmitRec {
        let mut st = self.st.lock().unwrap();
        st.events.push("submit".to_string());
        match st.submit_mode.clone().unwrap_or(FakeSubmit::Ok) {
            FakeSubmit::Ok => {
                st.box_text = String::new();
                SubmitRec {
                    ok: true,
                    queued: false,
                    uncertain: false,
                    reason: None,
                }
            }
            FakeSubmit::Uncertain => SubmitRec {
                ok: false,
                queued: false,
                uncertain: true,
                reason: Some("submit_timeout".to_string()),
            },
            FakeSubmit::NotReady => SubmitRec {
                ok: false,
                queued: false,
                uncertain: false,
                reason: Some("not_ready".to_string()),
            },
        }
    }

    fn paste_no_enter(&self, _ctx: &ChannelContext, _term: &str, text: &str) -> Result<(), String> {
        let mut st = self.st.lock().unwrap();
        st.events.push("paste_no_enter".to_string());
        st.box_text = text.to_string();
        Ok(())
    }

    fn send_keys(&self, _ctx: &ChannelContext, _term: &str, keys: &[&str]) -> bool {
        let mut st = self.st.lock().unwrap();
        st.events.push(format!("keys:{}", keys.join(",")));
        if keys == ["enter"] {
            // slash-menu model: first enter never clears a slash draft
            if !st.box_text.trim_start().starts_with('/') {
                st.box_text = String::new();
            }
        }
        true
    }

    fn read_screen_text(&self, _ctx: &ChannelContext, _term: &str) -> Option<String> {
        let st = self.st.lock().unwrap();
        match st.boxed_screen {
            1 => Some(format!("│ ❯ {}\n", st.box_text)),
            2 => Some(format!("│ ❯ {} │\n", st.box_text)),
            _ => Some(format!("❯ {}\n", st.box_text)),
        }
    }

    fn stash_draft(
        &self,
        _ctx: &ChannelContext,
        _role: &str,
        _term: &str,
        text: &str,
        _mail_id: &str,
        _engine: &str,
        _confirmed: bool,
    ) -> Option<String> {
        let mut st = self.st.lock().unwrap();
        st.events.push("stash".to_string());
        if st.stash_fail {
            return None;
        }
        st.stash_seq += 1;
        let id = format!("stash-{}", st.stash_seq);
        st.stashes.insert(id.clone(), text.to_string());
        Some(id)
    }

    fn restore_drafts(
        &self,
        _ctx: &ChannelContext,
        _role: &str,
        _term: &str,
        _engine: &str,
        stashes: &[StashEntry],
    ) -> Result<(), String> {
        let mut st = self.st.lock().unwrap();
        st.events.push("restore".to_string());
        if st.restore_fail {
            for s in stashes {
                st.meta_patches
                    .push((s.stash_id.clone(), json!({"state": "pending_restore"})));
            }
            return Err("verify_mismatch".to_string());
        }
        st.box_text = stashes
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for s in stashes {
            st.stashes.remove(&s.stash_id);
        }
        Ok(())
    }

    fn emergency_restore(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        engine: &str,
        stashes: &[StashEntry],
    ) {
        let mut st = self.st.lock().unwrap();
        st.events.push("emergency_restore".to_string());
        drop(st);
        let _ = self.restore_drafts(ctx, role, term, engine, stashes);
    }

    fn update_stash_meta(&self, _ctx: &ChannelContext, _role: &str, stash_id: &str, patch: &Value) {
        let mut st = self.st.lock().unwrap();
        st.events.push("meta".to_string());
        st.meta_patches.push((stash_id.to_string(), patch.clone()));
    }

    fn is_circuit_open(&self, _ctx: &ChannelContext, _term: &str) -> bool {
        false
    }
}

fn pty_ctx(payload: &str, params: Value) -> ChannelContext {
    let mut c = ctx_base();
    c.payload = payload.to_string();
    c.letter_id = Some("m1".to_string());
    c.notification_id = Some("n1".to_string());
    c.params = pmap(params);
    c
}

#[test]
fn pty_meta_validate_and_probe() {
    let fake = Arc::new(FakePty::new(""));
    let ch = PtyChannel::with_terminal(fake.clone());
    let meta = ch.meta();
    assert_eq!(meta.name, "pty");
    assert_eq!(meta.needs, &["screen", "stash", "slashProbe"]);
    ch.validate_params(&pmap(json!({}))).unwrap();
    ch.validate_params(&pmap(json!({"ackTimeoutMs": 15000, "unknownKey": 1})))
        .unwrap(); // lenient like JS normalizeParams
    assert!(
        ch.validate_params(&pmap(json!({"ackTimeoutMs": 100})))
            .is_err()
    );
    assert!(ch.validate_params(&pmap(json!({"enabled": "x"}))).is_err());

    let mut c = pty_ctx("x", json!({}));
    assert!(ch.probe(&c).available, "ready box must probe ok");
    fake.st.lock().unwrap().locate_state = Some("unknown".to_string());
    let probe = ch.probe(&c);
    assert!(!probe.available);
    assert_eq!(probe.reason.as_deref(), Some("no_input_box"));
    fake.st.lock().unwrap().locate_state = None;
    c.params = pmap(json!({"enabled": false}));
    assert_eq!(ch.probe(&c).reason.as_deref(), Some("disabled"));
}

#[test]
fn pty_deliver_happy_restores_draft_byte_for_byte() {
    let draft = "human draft café ☕ $HOME 'quoted'";
    let fake = Arc::new(FakePty::new(draft));
    let ch = PtyChannel::with_terminal(fake.clone());
    let c = pty_ctx("〔通知 n1〕你有 1 封新信", json!({}));
    let out = ch.deliver(&c);
    assert!(out.delivered && out.ok && !out.uncertain, "{out:?}");
    assert_eq!(
        fake.box_text(),
        draft,
        "original draft must be restored byte-for-byte"
    );
    let events = fake.events();
    let pos = |name: &str| events.iter().position(|e| e == name).expect(name);
    assert!(
        pos("stash") < pos("clear")
            && pos("clear") < pos("paste")
            && pos("paste") < pos("submit")
            && pos("submit") < pos("restore"),
        "order: {events:?}"
    );
    assert!(
        fake.st.lock().unwrap().stashes.is_empty(),
        "stash must be deleted after exact restore"
    );
}

#[test]
fn pty_stash_failure_aborts_without_clearing() {
    let fake = Arc::new(FakePty::new("precious"));
    fake.st.lock().unwrap().stash_fail = true;
    let ch = PtyChannel::with_terminal(fake.clone());
    let out = ch.deliver(&pty_ctx("hello", json!({})));
    assert!(!out.ok && !out.uncertain);
    assert_eq!(out.reason.as_deref(), Some("stash_failed"));
    assert_eq!(fake.box_text(), "precious", "box must be untouched");
    assert!(
        !fake.events().contains(&"clear".to_string()),
        "zero clear keys on stash failure: {:?}",
        fake.events()
    );
}

#[test]
fn pty_paste_precheck_failure_restores_draft() {
    let fake = Arc::new(FakePty::new("keep me"));
    fake.st.lock().unwrap().paste_fail_phase = Some("precheck".to_string());
    let ch = PtyChannel::with_terminal(fake.clone());
    let out = ch.deliver(&pty_ctx("hello", json!({})));
    assert!(!out.ok && !out.uncertain);
    assert_eq!(
        fake.box_text(),
        "keep me",
        "draft must be emergency-restored"
    );
    assert!(fake.events().contains(&"emergency_restore".to_string()));
}

#[test]
fn pty_submit_uncertain_never_falls_through() {
    let fake = Arc::new(FakePty::new("draft x"));
    fake.st.lock().unwrap().submit_mode = Some(FakeSubmit::Uncertain);
    let ch = PtyChannel::with_terminal(fake.clone());
    let out = ch.deliver(&pty_ctx("hello", json!({})));
    assert!(out.uncertain && !out.delivered, "{out:?}");
    assert_eq!(out.reason.as_deref(), Some("submit_uncertain"));
    // payload still in box (not scrubbed) and stash marked pending_restore
    assert_eq!(fake.box_text(), "hello");
    let patches = fake.st.lock().unwrap().meta_patches.clone();
    assert!(
        patches
            .iter()
            .any(|(_, p)| p["state"] == json!("pending_restore"))
    );
}

#[test]
fn pty_restore_failure_after_submit_surfaces_uncertain() {
    let fake = Arc::new(FakePty::new("draft y"));
    fake.st.lock().unwrap().restore_fail = true;
    let ch = PtyChannel::with_terminal(fake.clone());
    let out = ch.deliver(&pty_ctx("hello", json!({})));
    assert!(
        out.delivered && !out.uncertain,
        "already submitted -> must stay delivered (no C1430 double-delivery): {out:?}"
    );
    let ack = out.ack.as_ref().expect("ack details must be present");
    assert_eq!(ack["draftRestored"], json!(false));
    assert_eq!(ack["restoreError"], json!("verify_mismatch"));
    assert!(ack["stashId"].as_str().is_some_and(|s| !s.is_empty()));
}

#[test]
fn pty_raw_command_paths() {
    // no-submit: paste only, zero enters
    let fake = Arc::new(FakePty::new(""));
    let ch = PtyChannel::with_terminal(fake.clone());
    let mut c = pty_ctx("/thinking", json!({}));
    c.payload_kind = PayloadKind::RawCommand;
    let out = ch.deliver(&c);
    assert!(out.delivered, "{out:?}");
    assert_eq!(out.ack.clone().unwrap()["phase"], json!("pasted"));
    assert!(
        !fake.events().iter().any(|e| e.starts_with("keys:")),
        "no-submit raw must send zero keys: {:?}",
        fake.events()
    );
    assert_eq!(fake.box_text(), "/thinking");

    // submit slash: first enter opens menu (box stays), screen shows ❯ /new -> second enter
    let fake2 = Arc::new(FakePty::new(""));
    let ch2 = PtyChannel::with_terminal(fake2.clone());
    let mut c2 = pty_ctx("/new", json!({}));
    c2.payload_kind = PayloadKind::RawCommand;
    c2.extra.insert("submit".to_string(), json!(true));
    let out = ch2.deliver(&c2);
    assert!(out.delivered, "{out:?}");
    let enters = fake2
        .events()
        .iter()
        .filter(|e| e.as_str() == "keys:enter")
        .count();
    assert_eq!(
        enters,
        2,
        "slash still in box after first enter -> second enter: {:?}",
        fake2.events()
    );
}

#[test]
fn pty_raw_slash_boxed_line_triggers_second_enter() {
    // C1441 §一.3/§一.8: JS regex `[❯>›]\s*<cmd>(?:\s*│)?\s*$` per line —
    // boxed prompt lines the naive first-char strip missed must still
    // trigger the second Enter.
    for boxed in [1u8, 2u8] {
        let fake = Arc::new(FakePty::new(""));
        fake.st.lock().unwrap().boxed_screen = boxed;
        let ch = PtyChannel::with_terminal(fake.clone());
        let mut c = pty_ctx("/new", json!({}));
        c.payload_kind = PayloadKind::RawCommand;
        c.extra.insert("submit".to_string(), json!(true));
        let out = ch.deliver(&c);
        assert!(out.delivered, "boxed={boxed}: {out:?}");
        let enters = fake
            .events()
            .iter()
            .filter(|e| e.as_str() == "keys:enter")
            .count();
        assert_eq!(
            enters,
            2,
            "boxed={boxed} screen must trigger second enter: {:?}",
            fake.events()
        );
    }
}

#[test]
fn pty_empty_unsupported_and_residue_and_fold() {
    let fake = Arc::new(FakePty::new(""));
    let ch = PtyChannel::with_terminal(fake.clone());
    let out = ch.deliver(&pty_ctx("", json!({})));
    assert_eq!(out.reason.as_deref(), Some("empty_text"));
    assert!(
        serde_json::from_value::<PayloadKind>(json!("bogus")).is_err(),
        "unknown payload kind must be rejected by typed enum (C1431)"
    );

    // courier residue: cleared without stash, never restored
    let fake2 = Arc::new(FakePty::new("[邮局] 你有新信 〔通知 old-1〕请读信"));
    let ch2 = PtyChannel::with_terminal(fake2.clone());
    let out = ch2.deliver(&pty_ctx("fresh notify", json!({})));
    assert!(out.delivered, "{out:?}");
    assert!(
        !fake2.events().contains(&"stash".to_string()),
        "residue must not be stashed: {:?}",
        fake2.events()
    );
    assert_eq!(
        fake2.box_text(),
        "",
        "residue path submits and leaves empty box"
    );

    // folded draft marker: abort untouched
    let fake3 = Arc::new(FakePty::new("[Pasted text #12 +3 lines]"));
    let ch3 = PtyChannel::with_terminal(fake3.clone());
    let c3 = pty_ctx(
        "hello",
        json!({"foldMarkers": ["[Pasted text #"], "foldChars": 851}),
    );
    let out = ch3.deliver(&c3);
    assert_eq!(out.reason.as_deref(), Some("draft_unrecoverable"));
    assert_eq!(fake3.box_text(), "[Pasted text #12 +3 lines]");
    assert!(!fake3.events().contains(&"clear".to_string()));
}

#[test]
fn pty_m1b_locate_input_basics() {
    // The compact duplicate locate is deleted (C1434 §一.1): the same
    // shapes are owned by m1b `input::lib::locate_input` over the real
    // `engines.json` claude spec.
    let spec = codinghub_mail::input::lib::get_input_spec("claude");
    let rule = "─".repeat(8);
    let ready =
        codinghub_mail::input::lib::locate_input(&format!("hello\n{rule}\n❯ \n{rule}"), &spec);
    assert_eq!(ready.state, "ready");
    let draft = codinghub_mail::input::lib::locate_input(
        &format!("hello\n{rule}\n❯ my draft here\n{rule}"),
        &spec,
    );
    assert_eq!(draft.state, "draft");
    assert_eq!(draft.text, "my draft here");
    let placeholder = codinghub_mail::input::lib::locate_input(
        &format!("{rule}\n❯ try \"codinghub status\"\n{rule}"),
        &spec,
    );
    assert_eq!(placeholder.state, "placeholder");
    let none = codinghub_mail::input::lib::locate_input("no prompt here", &spec);
    assert_eq!(none.state, "ambiguous");
}

// --- PaneLockSession with in-memory backends ---

#[derive(Default)]
struct FakeLockState {
    events: Vec<String>,
    foreign_lock: bool,
    token_seq: u32,
    /// When set, terminal_info reports this state verbatim (incl. "").
    terminal_state: Option<String>,
    /// Every `gate_set_phase(term, phase, until)` call, in order.
    gate_calls: Vec<(String, String, i64)>,
    /// 1-based `terminal_info` counter (observe-failure sequencing).
    terminal_info_calls: usize,
    /// 1-based terminal_info call that reports a gone terminal.
    fail_terminal_info_on_call: Option<usize>,
}

struct FakeLocks {
    st: Mutex<FakeLockState>,
}

impl FakeLocks {
    fn new() -> Self {
        Self {
            st: Mutex::new(FakeLockState::default()),
        }
    }
}

impl PaneLockBackend for FakeLocks {
    fn terminal_info(&self, _ctx: &ChannelContext, _term: &str) -> Option<TerminalInfoLite> {
        let mut st = self.st.lock().unwrap();
        st.terminal_info_calls += 1;
        if st.fail_terminal_info_on_call == Some(st.terminal_info_calls) {
            return Some(TerminalInfoLite {
                present: true,
                state: "gone".to_string(),
                blocked: false,
                labels: Map::new(),
            });
        }
        let mut labels = Map::new();
        if st.foreign_lock {
            labels.insert("codinghub.pty_lock".to_string(), json!("mail:other"));
            labels.insert("codinghub.pty_lock_at".to_string(), json!(now_ms()));
            labels.insert("codinghub.pty_lock_ttl".to_string(), json!(120000));
        }
        Some(TerminalInfoLite {
            present: true,
            state: st
                .terminal_state
                .clone()
                .unwrap_or_else(|| "live".to_string()),
            blocked: false,
            labels,
        })
    }
    fn acquire_deliver_lock(&self, _ctx: &ChannelContext, _role: &str) -> Result<String, String> {
        let mut st = self.st.lock().unwrap();
        st.token_seq += 1;
        st.events.push("claim".to_string());
        Ok(format!("tok-{}", st.token_seq))
    }
    fn release_deliver_lock(&self, _ctx: &ChannelContext, _role: &str, _token: Option<&str>) {
        self.st
            .lock()
            .unwrap()
            .events
            .push("release_deliver".to_string());
    }
    fn renew_deliver_lock(
        &self,
        _ctx: &ChannelContext,
        _role: &str,
        _token: Option<&str>,
        last: &mut i64,
        now_ms: i64,
    ) {
        // Confirm ownership the m1b way: advance `last` to `now` only on
        // the (fake) matched path, which the session gates PTY refresh on.
        self.st
            .lock()
            .unwrap()
            .events
            .push("renew_deliver".to_string());
        *last = now_ms;
    }
    fn acquire_pty_lock(
        &self,
        _ctx: &ChannelContext,
        _term: &str,
        reason: &str,
        _msg: &str,
        _ttl: i64,
    ) -> bool {
        self.st
            .lock()
            .unwrap()
            .events
            .push(format!("pty_lock:{reason}"));
        true
    }
    fn release_pty_lock(&self, _ctx: &ChannelContext, _term: &str) {
        self.st
            .lock()
            .unwrap()
            .events
            .push("pty_unlock".to_string());
    }
    fn clear_ttl_label(&self, _ctx: &ChannelContext, _term: &str) {}
    fn set_phase_labels(&self, _ctx: &ChannelContext, _term: &str, phase: &str, _until: i64) {
        self.st
            .lock()
            .unwrap()
            .events
            .push(format!("phase:{phase}"));
    }
    fn gate_set_phase(&self, term: &str, phase: &str, until_ms: i64) {
        self.st
            .lock()
            .unwrap()
            .gate_calls
            .push((term.to_string(), phase.to_string(), until_ms));
    }
    fn saw_typed_input(&self, _term: &str, _window_ms: i64) -> bool {
        false
    }
    fn is_circuit_open(&self, _ctx: &ChannelContext, _term: &str) -> bool {
        false
    }
    fn rotating_state(
        &self,
        _ctx: &ChannelContext,
        _role: &str,
        _labels: &Map<String, Value>,
    ) -> Option<String> {
        None
    }
}

#[test]
fn pane_lock_session_foreign_lock_and_claim() {
    let locks = FakeLocks::new();
    locks.st.lock().unwrap().foreign_lock = true;
    let mut session =
        PaneLockSession::new(&locks, "agent", "term-1", "mail:x", "信件投递中", false);
    let c = pty_ctx("x", json!({}));
    let err = session.observe(&c, true).unwrap_err();
    assert_eq!(err, "lock_busy");
    // own lock held becomes foreign to a second observer only via labels; here
    // claim + lock + unlock must release exactly our token
    locks.st.lock().unwrap().foreign_lock = false;
    session.claim(&c).unwrap();
    session.lock_pty(&c).unwrap();
    session.unlock(&c, false);
    let events = locks.st.lock().unwrap().events.clone();
    assert!(
        events.contains(&"claim".to_string())
            && events.contains(&"release_deliver".to_string())
            && events.contains(&"pty_unlock".to_string()),
        "{events:?}"
    );
    // second unlock is a no-op (idempotent)
    session.unlock(&c, false);
    let events2 = locks.st.lock().unwrap().events.clone();
    assert_eq!(
        events2
            .iter()
            .filter(|e| e.as_str() == "release_deliver")
            .count(),
        1
    );
}

#[test]
fn pane_lock_session_drop_releases_locks_on_panic() {
    // C1441 §一.2/§一.5/§一.8: a panic mid-session must drop-release the
    // deliver lock, the PTY lock and clear the gate phase via `Drop`
    // (no explicit `unlock` on this path).
    let locks = FakeLocks::new();
    let c = pty_ctx("x", json!({}));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut session =
            PaneLockSession::new(&locks, "agent", "term-1", "mail:x", "信件投递中", false);
        session.claim(&c).unwrap();
        let preview_until = now_ms() + 10_000;
        session.set_preview_phase(&c, preview_until);
        session.lock_pty(&c).unwrap();
        // Renew gating: not due yet (<< LOCK_RENEW_MS since claim), so
        // neither a deliver renew nor a PTY-lock refresh may fire.
        session.renew(&c);
        session.renew(&c);
        panic!("mid-session boom");
    }));
    assert!(result.is_err(), "panic must be caught by catch_unwind");
    let st = locks.st.lock().unwrap();
    let count = |name: &str| st.events.iter().filter(|e| e.as_str() == name).count();
    assert_eq!(
        count("release_deliver"),
        1,
        "Drop must release deliver lock: {:?}",
        st.events
    );
    assert_eq!(
        count("pty_unlock"),
        1,
        "Drop must release PTY lock: {:?}",
        st.events
    );
    assert_eq!(
        count("renew_deliver"),
        0,
        "renew before due must not reach backend: {:?}",
        st.events
    );
    assert_eq!(
        st.events
            .iter()
            .filter(|e| e.starts_with("pty_lock:"))
            .count(),
        1,
        "only the initial lock_pty may acquire: {:?}",
        st.events
    );
    // Gate phases preview -> locked -> "" all reached the backend gate.
    let phases: Vec<&str> = st
        .gate_calls
        .iter()
        .map(|(_, phase, _)| phase.as_str())
        .collect();
    assert_eq!(
        phases,
        vec!["preview", "locked", ""],
        "gate calls: {:?}",
        st.gate_calls
    );
    assert!(
        st.gate_calls.iter().all(|(term, _, _)| term == "term-1"),
        "gate calls must target our term: {:?}",
        st.gate_calls
    );
    assert_eq!(st.gate_calls[2].2, 0, "cleared gate until must be 0");
}

// --- real tmux test ---

fn tmux_run(sock: &str, args: &[&str]) -> Option<String> {
    let out = Command::new("tmux")
        .arg("-L")
        .arg(sock)
        .args(args)
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        None
    }
}

struct TmuxGuard {
    sock: String,
}
impl Drop for TmuxGuard {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .arg("-L")
            .arg(&self.sock)
            .args(["kill-server"])
            .output();
    }
}

#[derive(Default)]
struct TmuxState {
    seq: u32,
    stashes: HashMap<String, String>,
}

struct TmuxBackend {
    sock: String,
    session: String,
    st: Mutex<TmuxState>,
}

impl TmuxBackend {
    fn run(&self, args: &[&str]) -> Option<String> {
        tmux_run(&self.sock, args)
    }
    fn capture(&self) -> String {
        self.run(&["capture-pane", "-p", "-t", &self.session])
            .unwrap_or_default()
    }
    fn locate_capture(&self) -> (String, String) {
        let text = self.capture();
        let mut found: Option<String> = None;
        for line in text.lines() {
            let t = line.trim_start();
            if let Some(rest) = t.strip_prefix("❯ ") {
                found = Some(rest.trim_end().to_string());
            } else if t == "❯" {
                found = Some(String::new());
            }
        }
        match found {
            Some(d) if d.is_empty() => ("ready".to_string(), d),
            Some(d) => ("draft".to_string(), d),
            None => ("unknown".to_string(), String::new()),
        }
    }
    fn root_of(ctx: &ChannelContext) -> Option<PathBuf> {
        ctx.project_root.clone()
    }
}

impl PtyTerminal for TmuxBackend {
    fn read_screen_pair(
        &self,
        _ctx: &ChannelContext,
        _term: &str,
        _engine: &str,
    ) -> Result<ScreenRec, String> {
        let (state, text) = self.locate_capture();
        if state == "unknown" {
            return Err("read_failed".to_string());
        }
        Ok(ScreenRec {
            typed: state == "draft",
            state,
            draft_text: text,
        })
    }
    fn locate(&self, _ctx: &ChannelContext, _term: &str, _engine: &str) -> LocateRec {
        let (state, text) = self.locate_capture();
        if state == "unknown" {
            LocateRec {
                ok: false,
                state,
                text,
                reason: Some("no_input_box".to_string()),
            }
        } else {
            LocateRec {
                ok: true,
                state,
                text,
                reason: None,
            }
        }
    }
    fn clear_input(
        &self,
        _ctx: &ChannelContext,
        _term: &str,
        _engine: &str,
        _allow: bool,
    ) -> ClearRec {
        let _ = self.run(&["send-keys", "-t", &self.session, "C-u"]);
        std::thread::sleep(Duration::from_millis(200));
        let (state, _) = self.locate_capture();
        if state == "ready" {
            ClearRec {
                ok: true,
                reason: None,
                placeholder_dropped: false,
            }
        } else {
            ClearRec {
                ok: false,
                reason: Some("clear_failed".to_string()),
                placeholder_dropped: false,
            }
        }
    }
    fn paste_no_enter(&self, _ctx: &ChannelContext, _term: &str, text: &str) -> Result<(), String> {
        let name = {
            let mut st = self.st.lock().unwrap();
            st.seq += 1;
            format!("m1d-{}", st.seq)
        };
        self.run(&["set-buffer", "-b", &name, "--", text])
            .ok_or_else(|| "set_buffer_failed".to_string())?;
        self.run(&["paste-buffer", "-t", &self.session, "-b", &name, "-d"])
            .ok_or_else(|| "paste_buffer_failed".to_string())?;
        Ok(())
    }
    fn paste_mail(&self, ctx: &ChannelContext, term: &str, engine: &str, text: &str) -> PasteRec {
        let before = self.locate(ctx, term, engine);
        if !before.ok || (before.state != "ready" && before.state != "placeholder") {
            return PasteRec {
                ok: false,
                phase: Some("precheck".to_string()),
                reason: Some("not_ready".to_string()),
                verified_via: None,
                anchor: None,
            };
        }
        if self.paste_no_enter(ctx, term, text).is_err() {
            return PasteRec {
                ok: false,
                phase: Some("pasted".to_string()),
                reason: Some("paste_failed".to_string()),
                verified_via: None,
                anchor: None,
            };
        }
        let ok = wait_until(
            || {
                let loc = self.locate(ctx, term, engine);
                loc.ok && loc.state == "draft" && loc.text == text
            },
            3000,
        );
        if ok {
            PasteRec {
                ok: true,
                phase: Some("pasted".to_string()),
                reason: None,
                verified_via: Some("locate".to_string()),
                anchor: Some(codinghub_mail::input::lib::PasteAnchor {
                    prompt_row: 1,
                    body_end_row: 2,
                }),
            }
        } else {
            PasteRec {
                ok: false,
                phase: Some("pasted".to_string()),
                reason: Some("paste_mismatch".to_string()),
                verified_via: None,
                anchor: None,
            }
        }
    }
    fn submit(
        &self,
        ctx: &ChannelContext,
        term: &str,
        engine: &str,
        expect: &str,
        _anchor: Option<codinghub_mail::input::lib::PasteAnchor>,
    ) -> SubmitRec {
        let before = self.locate(ctx, term, engine);
        if !before.ok || before.text != expect {
            return SubmitRec {
                ok: false,
                queued: false,
                uncertain: false,
                reason: Some("not_ready".to_string()),
            };
        }
        if !self.send_keys(ctx, term, &["enter"]) {
            return SubmitRec {
                ok: false,
                queued: false,
                uncertain: true,
                reason: Some("submit_transport".to_string()),
            };
        }
        let ok = wait_until(
            || {
                let loc = self.locate(ctx, term, engine);
                loc.ok && loc.state == "ready"
            },
            5000,
        );
        if ok {
            SubmitRec {
                ok: true,
                queued: false,
                uncertain: false,
                reason: None,
            }
        } else {
            SubmitRec {
                ok: false,
                queued: false,
                uncertain: true,
                reason: Some("submit_timeout".to_string()),
            }
        }
    }
    fn send_keys(&self, _ctx: &ChannelContext, _term: &str, keys: &[&str]) -> bool {
        for k in keys {
            let key = match *k {
                "enter" => "Enter",
                other => other,
            };
            if self.run(&["send-keys", "-t", &self.session, key]).is_none() {
                return false;
            }
        }
        true
    }
    fn read_screen_text(&self, _ctx: &ChannelContext, _term: &str) -> Option<String> {
        Some(self.capture())
    }
    fn stash_draft(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        text: &str,
        mail_id: &str,
        engine: &str,
        confirmed: bool,
    ) -> Option<String> {
        let root = Self::root_of(ctx)?;
        let id = m1b_stash_draft(
            &root,
            role,
            if term.is_empty() { None } else { Some(term) },
            text,
            if mail_id.is_empty() {
                None
            } else {
                Some(mail_id)
            },
            if engine.is_empty() {
                None
            } else {
                Some(engine)
            },
            now_ms(),
            Some(confirmed),
        )?;
        self.st
            .lock()
            .unwrap()
            .stashes
            .insert(id.clone(), text.to_string());
        Some(id)
    }
    fn restore_drafts(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        engine: &str,
        stashes: &[StashEntry],
    ) -> Result<(), String> {
        let joined = stashes
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let pasted = self.paste_mail(ctx, term, engine, &joined);
        if pasted.ok {
            if let Some(root) = Self::root_of(ctx) {
                for s in stashes {
                    delete_stash_files(&root, role, &s.stash_id);
                }
            }
            self.st
                .lock()
                .unwrap()
                .stashes
                .retain(|k, _| !stashes.iter().any(|s| &s.stash_id == k));
            Ok(())
        } else {
            if let Some(root) = Self::root_of(ctx) {
                for s in stashes {
                    let _ = update_stash_meta(
                        &root,
                        role,
                        &s.stash_id,
                        &pmap(json!({"state": "pending_restore"})),
                    );
                }
            }
            Err(pasted
                .reason
                .unwrap_or_else(|| "restore_paste_failed".to_string()))
        }
    }
    fn emergency_restore(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        engine: &str,
        stashes: &[StashEntry],
    ) {
        let _ = self.restore_drafts(ctx, role, term, engine, stashes);
    }
    fn update_stash_meta(&self, ctx: &ChannelContext, role: &str, stash_id: &str, patch: &Value) {
        if let Some(root) = Self::root_of(ctx) {
            let patch_map = match patch {
                Value::Object(m) => m.clone(),
                _ => Map::new(),
            };
            let _ = update_stash_meta(&root, role, stash_id, &patch_map);
        }
    }
    fn is_circuit_open(&self, _ctx: &ChannelContext, _term: &str) -> bool {
        false
    }
}

#[test]
fn pty_real_tmux_draft_restored_byte_for_byte() {
    if find_bin("tmux").is_none() {
        eprintln!("pty_real_tmux: tmux binary absent; scenario not exercised");
        return;
    }
    let sock = format!("ch185-test-{}", std::process::id());
    let _guard = TmuxGuard { sock: sock.clone() };
    let session_name = "m1d";
    let started = tmux_run(
        &sock,
        &[
            "new-session",
            "-d",
            "-s",
            session_name,
            "-x",
            "120",
            "-y",
            "30",
            "PS1='❯ ' exec bash --norc -i",
        ],
    );
    if started.is_none() {
        eprintln!(
            "pty_real_tmux: tmux new-session failed (no usable tmux server in this environment); scenario not exercised"
        );
        return;
    }
    let backend = Arc::new(TmuxBackend {
        sock: sock.clone(),
        session: session_name.to_string(),
        st: Mutex::new(TmuxState::default()),
    });
    // wait for a ready prompt
    let ready = wait_until(
        || {
            let loc = backend.locate(&ctx_base(), session_name, "");
            loc.ok && loc.state == "ready"
        },
        8000,
    );
    assert!(
        ready,
        "tmux bash prompt must become ready; capture:\n{}",
        backend.capture()
    );

    let draft = "precious draft café $HOME 'quoted' 100%";
    tmux_run(&sock, &["send-keys", "-t", session_name, "-l", "--", draft]).expect("type draft");
    let typed = wait_until(
        || {
            let loc = backend.locate(&ctx_base(), session_name, "");
            loc.ok && loc.text == draft
        },
        5000,
    );
    assert!(
        typed,
        "draft must appear verbatim in the prompt; capture:\n{}",
        backend.capture()
    );

    let tmp = tempfile::tempdir().unwrap();
    let mut c = ctx_base();
    c.project_root = Some(tmp.path().to_path_buf());
    c.seat = Some("agent".to_string());
    c.terminal = Some(session_name.to_string());
    c.payload = "echo M1D-DELIVERED-42".to_string();
    // fold markers must not match our short draft/payload
    c.params = pmap(json!({"foldMarkers": ["[Pasted text #"], "foldChars": 851}));

    let ch = PtyChannel::with_terminal(backend.clone());
    let out = ch.deliver(&c);
    assert!(
        out.delivered && !out.uncertain,
        "tmux deliver must succeed: {out:?}"
    );

    let capture = backend.capture();
    assert!(
        capture.contains("M1D-DELIVERED-42"),
        "payload must have executed in tmux pane:\n{capture}"
    );
    let loc = backend.locate(&c, session_name, "");
    assert!(
        loc.ok && loc.state == "draft",
        "draft must be back in the box: {loc:?}\n{capture}"
    );
    assert_eq!(loc.text, draft, "original draft restored byte-for-byte");
    assert!(
        backend.st.lock().unwrap().stashes.is_empty(),
        "stash must be consumed after exact restore"
    );
}

// ===========================================================================
// mid-write disconnect (watch/ext/plugin spool append+retract both fail)
// ===========================================================================

fn epilogue_readonly_probe(dir: &Path, file: &Path) -> bool {
    // Sets dir 0555 + file 0444 and LEAVES them read-only (caller restores
    // after delivery). Returns true when the environment honors read-only
    // permissions (root bypasses them -> false -> scenario skipped).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o444));
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555));
        let probe_ok = std::fs::OpenOptions::new().append(true).open(file).is_ok();
        !probe_ok
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, file);
        false
    }
}

fn restore_perms(dir: &Path, file: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644));
    }
}

#[test]
fn midwrite_disconnect_is_rejected() {
    // C1436 #6: a signal/spool write failure is a definite REJECTION
    // (legacy JS `signal_write_failed` / `spool_unavailable`), never
    // `uncertain`. watch: signal.log (444 in a 555 dir); append fails.
    {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("watchdir");
        std::fs::create_dir_all(&dir).unwrap();
        arm_watch(&dir, FAKE_PID, 5);
        let signal = dir.join("signal.log");
        write_file(&signal, "NEWMAIL m-mid old\n");
        if epilogue_readonly_probe(&dir, &signal) {
            let ch = WatchChannel::with_hooks(Arc::new(fake_pid_alive), Arc::new(now_ms));
            let c = watch_ctx(
                &dir,
                find_asset("watch-once.sh").as_deref(),
                "new",
                json!({}),
                "m-mid",
            );
            let out = ch.deliver(&c);
            restore_perms(&dir, &signal);
            assert!(
                !out.ok && !out.delivered && !out.uncertain,
                "watch write failure must be rejected: {out:?}"
            );
            assert_eq!(out.reason.as_deref(), Some("signal_write_failed"));
        } else {
            eprintln!(
                "watch mid-write: read-only permissions not honored (euid 0?); scenario not exercised"
            );
            restore_perms(&dir, &signal);
        }
    }
    // ext-inbox: spool.jsonl same shape
    {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("inbox");
        std::fs::create_dir_all(&dir).unwrap();
        load_ext(&dir, FAKE_PID, false);
        let spool = dir.join("spool.jsonl");
        write_file(
            &spool,
            "{\"id\":\"m-mid-e\",\"text\":\"old\",\"deliverAs\":\"followUp\"}\n",
        );
        if epilogue_readonly_probe(&dir, &spool) {
            let ch = ExtInboxChannel::with_hooks(Arc::new(fake_pid_alive));
            let c = ext_ctx(
                &dir,
                find_asset("ext-inbox.mjs").as_deref(),
                "new",
                json!({}),
                "m-mid-e",
            );
            let out = ch.deliver(&c);
            restore_perms(&dir, &spool);
            assert!(
                !out.ok && !out.delivered && !out.uncertain,
                "ext write failure must be rejected: {out:?}"
            );
            assert_eq!(out.reason.as_deref(), Some("spool_unavailable"));
        } else {
            eprintln!("ext mid-write: read-only permissions not honored; scenario not exercised");
            restore_perms(&dir, &spool);
        }
    }
    // opencode-plugin: spool.jsonl same shape
    {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugindir");
        std::fs::create_dir_all(&dir).unwrap();
        load_plugin(&dir, FAKE_PID, None);
        let spool = dir.join("spool.jsonl");
        write_file(
            &spool,
            "{\"id\":\"m-mid-p\",\"sessionId\":\"ses_x\",\"text\":\"old\"}\n",
        );
        if epilogue_readonly_probe(&dir, &spool) {
            let ch = OpencodePluginChannel::with_hooks(Arc::new(fake_pid_alive));
            let mut c = plugin_ctx(
                &dir,
                find_asset("opencode-plugin-index.ts").as_deref(),
                "new",
                json!({}),
                "m-mid-p",
            );
            c.native_id = Some("ses_x".to_string());
            let out = ch.deliver(&c);
            restore_perms(&dir, &spool);
            assert!(
                !out.ok && !out.delivered && !out.uncertain,
                "plugin write failure must be rejected: {out:?}"
            );
            assert_eq!(out.reason.as_deref(), Some("spool_unavailable"));
        } else {
            eprintln!(
                "plugin mid-write: read-only permissions not honored; scenario not exercised"
            );
            restore_perms(&dir, &spool);
        }
    }
}

// ===========================================================================
// C1434 §二/§四 + C1436 new coverage
// ===========================================================================

#[test]
fn missing_seat_key_never_defaults_to_default_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hi");
    ctx.project_root = Some(tmp.path().to_path_buf());
    // seat / role / terminal all missing, no params.seatKey.
    let params = Map::new();
    assert_eq!(
        codinghub_mail::channels::watch::resolve_state(&ctx, &params).unwrap_err(),
        "missing_seat_key"
    );
    assert_eq!(
        codinghub_mail::channels::editor::resolve_state(&ctx, &params).unwrap_err(),
        "missing_seat_key"
    );
    assert_eq!(
        codinghub_mail::channels::ext_inbox::resolve_state(&ctx, &params).unwrap_err(),
        "missing_seat_key"
    );
    assert_eq!(
        codinghub_mail::channels::opencode_plugin::resolve_state(&ctx, &params).unwrap_err(),
        "missing_seat_key"
    );

    // watch deliver fails closed with missing_seat_key (never "default").
    let out = WatchChannel::new().deliver(&ctx);
    assert!(!out.ok && !out.uncertain, "{out:?}");
    assert_eq!(out.reason.as_deref(), Some("missing_seat_key"));

    // pty single deliver fails closed before touching the terminal.
    let fake = Arc::new(FakePty::new("draft"));
    let pch = PtyChannel::with_terminal(fake.clone());
    let out = pch.deliver(&ctx);
    assert_eq!(out.reason.as_deref(), Some("missing_seat_key"), "{out:?}");
    assert!(
        fake.events().is_empty(),
        "missing seat key must touch zero terminal primitives: {:?}",
        fake.events()
    );

    // inject (watch) also fails closed.
    let mut ictx = ctx.clone();
    ictx.launch_path = Some("panel".to_string());
    ictx.params = pmap(json!({"watchDir": tmp.path().join("wd").display().to_string()}));
    let err = WatchChannel::new().inject(&ictx).unwrap_err();
    assert!(err.contains("missing_seat_key"), "{err}");

    // An explicit params.seatKey rescues resolution (and is sanitized,
    // never the shared default).
    let rescue = pmap(json!({"seatKey": "agent-1"}));
    let st = codinghub_mail::channels::watch::resolve_state(&ctx, &rescue).unwrap();
    assert_eq!(st.seat_key, "agent-1");
    assert!(
        st.paths.dir.ends_with("agent-1"),
        "{}",
        st.paths.dir.display()
    );
}

#[test]
fn pty_observe_rejects_non_live_and_empty_terminal_state() {
    let locks = FakeLocks::new();
    let session = PaneLockSession::new(&locks, "agent", "term-1", "mail:x", "信件投递中", false);
    let c = pty_ctx("x", json!({}));
    // live -> ok
    assert!(session.observe(&c, true).is_ok());
    for state in ["", "dead", "suspended", "gone"] {
        locks.st.lock().unwrap().terminal_state = Some(state.to_string());
        let err = session.observe(&c, true).unwrap_err();
        assert_eq!(err, "terminal_absent", "state {state:?} must abort observe");
    }
    locks.st.lock().unwrap().terminal_state = Some("live".to_string());
    assert!(session.observe(&c, true).is_ok());
}

#[test]
fn receipt_id_generated_random_when_letter_id_missing() {
    // C1436 #3: no letter_id ⇒ fresh random receipt id; notification_id
    // and mail_ids[0] are never substituted. watch sanitization does
    // not strip underscores; ext/plugin trim only.
    // -- watch
    {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("watchdir");
        arm_watch(&dir, FAKE_PID, 5);
        let ch = WatchChannel::with_hooks(Arc::new(fake_pid_alive), Arc::new(now_ms));
        let asset = find_asset("watch-once.sh");
        let mut c = watch_ctx(
            &dir,
            asset.as_deref(),
            "hi",
            json!({"ackTimeoutMs": 200, "pollMs": 20}),
            "helper-id",
        );
        c.letter_id = None;
        c.notification_id = Some("notif-watch".to_string());
        c.mail_ids = vec!["mail-watch".to_string()];
        let out = ch.deliver(&c);
        assert!(out.uncertain, "{out:?}");
        let signal = std::fs::read_to_string(dir.join("signal.log")).unwrap_or_default();
        let gen_id = signal.split_whitespace().nth(1).unwrap_or("").to_string();
        assert!(!gen_id.is_empty(), "signal: {signal}");
        assert_ne!(gen_id, "notif-watch");
        assert_ne!(gen_id, "mail-watch");
        assert_ne!(gen_id, "helper-id");
    }
    // -- ext-inbox (trim-only; a letter id with surrounding spaces is
    //    trimmed, internal whitespace kept verbatim)
    {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("inbox");
        load_ext(&dir, FAKE_PID, false);
        let ch = ExtInboxChannel::with_hooks(Arc::new(fake_pid_alive));
        let asset = find_asset("ext-inbox.mjs");
        let mut c = ext_ctx(
            &dir,
            asset.as_deref(),
            "hi",
            json!({"ackTimeoutMs": 200, "pollMs": 20}),
            "helper-id",
        );
        c.letter_id = None;
        c.notification_id = Some("notif-ext".to_string());
        c.mail_ids = vec!["mail-ext".to_string()];
        let out = ch.deliver(&c);
        assert!(out.uncertain, "{out:?}");
        let spool = std::fs::read_to_string(dir.join("spool.jsonl")).unwrap_or_default();
        let entry: Value = serde_json::from_str(spool.trim()).unwrap_or(Value::Null);
        let gen_id = entry["id"].as_str().unwrap_or("");
        assert!(!gen_id.is_empty(), "spool: {spool}");
        assert_ne!(gen_id, "notif-ext");
        assert_ne!(gen_id, "mail-ext");
    }
    // -- opencode-plugin
    {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugindir");
        load_plugin(&dir, FAKE_PID, None);
        let ch = OpencodePluginChannel::with_hooks(Arc::new(fake_pid_alive));
        let asset = find_asset("opencode-plugin-index.ts");
        let mut c = plugin_ctx(
            &dir,
            asset.as_deref(),
            "hi",
            json!({"ackTimeoutMs": 200, "pollMs": 50}),
            "helper-id",
        );
        c.native_id = Some("ses_x".to_string());
        c.letter_id = None;
        c.notification_id = Some("notif-plugin".to_string());
        c.mail_ids = vec!["mail-plugin".to_string()];
        let out = ch.deliver(&c);
        assert!(out.uncertain, "{out:?}");
        let spool = std::fs::read_to_string(dir.join("spool.jsonl")).unwrap_or_default();
        let entry: Value = serde_json::from_str(spool.trim()).unwrap_or(Value::Null);
        let gen_id = entry["id"].as_str().unwrap_or("");
        assert!(!gen_id.is_empty(), "spool: {spool}");
        assert_ne!(gen_id, "notif-plugin");
        assert_ne!(gen_id, "mail-plugin");
    }
    // watch safeId keeps leading/trailing underscores (C1436 #3).
    assert_eq!(
        codinghub_mail::channels::watch::safe_id(Some("_abc_")).as_deref(),
        Some("_abc_")
    );
    assert_eq!(
        codinghub_mail::channels::watch::safe_id(Some("a b  c")).as_deref(),
        Some("a_b_c")
    );
}

#[test]
fn editor_missing_letter_id_generates_random_id_not_notification_id() {
    let tmp = tempfile::tempdir().unwrap();
    let editor_dir = tmp.path().join("editordir");
    let wrapper = tmp.path().join("fake-wrapper.sh");
    write_file(&wrapper, "#!/bin/sh\nexit 0\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755));
    }
    let fake = Arc::new(FakeEditor::new());
    {
        let mut st = fake.st.lock().unwrap();
        st.editor_dir = Some(editor_dir.clone());
        st.auto_ack = true;
        st.submit_clears = true;
        st.env_mode = Some(EnvMode::OkChecked);
    }
    let ch = EditorChannel::with_terminal(fake.clone());
    let mut c = editor_ctx(
        &editor_dir,
        Some(&wrapper),
        "hello editor",
        json!({"ackTimeoutMs": 3000}),
        "helper-id",
    );
    c.letter_id = None;
    c.notification_id = Some("notif-must-not-use".to_string());
    c.mail_ids = vec!["mail-must-not-use".to_string()];
    let out = ch.deliver(&c);
    assert!(out.delivered && !out.uncertain, "{out:?}");
    let ack = out.ack.clone().expect("editor ack present");
    let gen_id = ack["id"].as_str().unwrap_or("").to_string();
    assert!(!gen_id.is_empty(), "{ack}");
    assert_ne!(gen_id, "notif-must-not-use");
    assert_ne!(gen_id, "mail-must-not-use");
    assert_ne!(gen_id, "helper-id");
    let id_file = std::fs::read_to_string(editor_dir.join("id"))
        .map(|t| t.trim().to_string())
        .unwrap_or_default();
    assert_eq!(
        id_file, gen_id,
        "command id file must carry the generated id"
    );
}

#[test]
fn editor_zero_remaining_ms_still_checks_existing_ack() {
    // C1441 §一.7/§一.8: ack_timeout 200ms but the hotkey send itself
    // sleeps 400ms (ack written during the send), so remaining_ms == 0
    // when the channel computes it. The one-shot find_ack re-check must
    // still surface the on-disk replace ack instead of timing out.
    let tmp = tempfile::tempdir().unwrap();
    let editor_dir = tmp.path().join("editordir");
    let wrapper = tmp.path().join("fake-wrapper.sh");
    write_file(&wrapper, "#!/bin/sh\nexit 0\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755));
    }
    let fake = Arc::new(FakeEditor::new());
    {
        let mut st = fake.st.lock().unwrap();
        st.editor_dir = Some(editor_dir.clone());
        st.auto_ack = true;
        st.submit_clears = true;
        st.hotkey_delay_ms = 400;
        st.env_mode = Some(EnvMode::OkChecked);
    }
    let ch = EditorChannel::with_terminal(fake.clone());
    let c = editor_ctx(
        &editor_dir,
        Some(&wrapper),
        "hello editor",
        json!({"ackTimeoutMs": 200}),
        "e-zero-remaining",
    );
    let out = ch.deliver(&c);
    assert!(
        out.delivered && !out.uncertain,
        "existing ack at zero remaining must still deliver: {out:?}"
    );
    let ack = out.ack.clone().expect("editor ack present");
    assert_eq!(ack["id"], json!("e-zero-remaining"));
    assert!(
        fake.keys().contains(&"enter".to_string()),
        "submit enter must follow the re-checked ack: {:?}",
        fake.keys()
    );
}

#[test]
fn editor_submit_unverified_writes_diagnostic_log() {
    // C1441 §一.7/§一.8: submit never clears the payload from the box ->
    // submit_unverified, with a structured JSON diagnostic line appended
    // (0600) and detail["logged"] reflecting the write. With a project
    // root set the line lands in work/mail/<seat>/log/mail-verify.log;
    // without one in <editor_dir>/verify.log.
    for use_project_root in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let editor_dir = tmp.path().join("editordir");
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let wrapper = tmp.path().join("fake-wrapper.sh");
        write_file(&wrapper, "#!/bin/sh\nexit 0\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755));
        }
        let payload = "〔通知 e-unverified〕你有 1 封新信";
        let fake = Arc::new(FakeEditor::new());
        {
            let mut st = fake.st.lock().unwrap();
            st.editor_dir = Some(editor_dir.clone());
            st.auto_ack = true;
            st.submit_clears = false; // enter never clears: verify always fails
            st.box_text = payload.to_string(); // box keeps showing our payload
            st.env_mode = Some(EnvMode::OkChecked);
        }
        let ch = EditorChannel::with_terminal(fake.clone());
        let mut c = editor_ctx(
            &editor_dir,
            Some(&wrapper),
            payload,
            json!({"ackTimeoutMs": 3000}),
            "e-unverified",
        );
        if use_project_root {
            c.project_root = Some(proj.clone());
        }
        let out = ch.deliver(&c);
        assert!(
            !out.ok && !out.uncertain,
            "use_project_root={use_project_root}: {out:?}"
        );
        assert_eq!(out.reason.as_deref(), Some("submit_unverified"));
        let detail = out.details.clone().expect("diagnostic detail present");
        assert_eq!(detail["logged"], json!(true), "detail: {detail}");
        assert_eq!(detail["expected"], json!(payload));
        assert_eq!(detail["state"], json!("draft"));

        let log_path = if use_project_root {
            proj.join("work/mail/agent/log/mail-verify.log")
        } else {
            editor_dir.join("verify.log")
        };
        let text = std::fs::read_to_string(&log_path)
            .unwrap_or_else(|e| panic!("diagnostic log must exist at {log_path:?}: {e}"));
        let record: Value = serde_json::from_str(text.trim()).expect("one JSON diagnostic line");
        assert!(
            record["ts"].as_i64().is_some_and(|v| v > 0),
            "record: {record}"
        );
        assert_eq!(record["id"], json!("e-unverified"));
        assert_eq!(record["seat"], json!("agent"));
        assert_eq!(record["engine"], json!(""));
        assert_eq!(record["promptRow"], detail["promptRow"]);
        assert_eq!(record["selectedLine"], detail["selectedLine"]);
        assert_eq!(record["expected"], json!(payload));
        assert_eq!(record["actual"], detail["actual"]);
        assert_eq!(record["state"], json!("draft"));
        assert_eq!(record["verifyMs"], detail["verifyMs"]);
        #[cfg(unix)]
        assert_eq!(mode_of(&log_path), 0o600, "diagnostic log must be 0600");
    }
}

#[test]
fn inject_deliver_directory_parity_all_launch_paths() {
    // C1436 #7: inject and deliver compute the exact same directory
    // across panel / revive / rotate for all three spool channels.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let mut base = ctx_base();
    base.project_root = Some(proj.clone());

    // ---- watch
    let watch_asset =
        find_asset("watch-once.sh").expect("watch-once.sh asset must be present in repo");
    let mut watch_dir: Option<PathBuf> = None;
    for launch in ["panel", "revive", "rotate"] {
        let mut c = base.clone();
        c.params = pmap(json!({"assetPath": watch_asset.display().to_string()}));
        c.launch_path = Some(launch.to_string());
        let inj = WatchChannel::new()
            .inject(&c)
            .expect("watch inject ok")
            .expect("watch inject descriptor");
        let d = PathBuf::from(inj["env"]["CODINGHUB_WATCH_DIR"].as_str().unwrap());
        match &watch_dir {
            None => watch_dir = Some(d),
            Some(prev) => assert_eq!(prev, &d, "watch inject dir must not vary by launch path"),
        }
    }
    let watch_dir = watch_dir.unwrap();
    arm_watch(&watch_dir, FAKE_PID, 5);
    {
        let ch = WatchChannel::with_hooks(Arc::new(fake_pid_alive), Arc::new(now_ms));
        let mut c = base.clone();
        c.payload = "parity hi".to_string();
        c.letter_id = Some("parity-watch".to_string());
        c.params = pmap(json!({
            "assetPath": watch_asset.display().to_string(),
            "ackTimeoutMs": 200, "pollMs": 20,
        }));
        let _out = ch.deliver(&c);
        let signal = std::fs::read_to_string(watch_dir.join("signal.log")).unwrap_or_default();
        assert!(
            signal.contains("parity-watch"),
            "watch deliver must write into the inject dir: {signal}"
        );
    }

    // ---- ext-inbox
    let ext_asset =
        find_asset("ext-inbox.mjs").expect("ext-inbox.mjs asset must be present in repo");
    let mut ext_dir: Option<PathBuf> = None;
    for launch in ["panel", "revive", "rotate"] {
        let mut c = base.clone();
        c.params = pmap(json!({"assetPath": ext_asset.display().to_string()}));
        c.launch_path = Some(launch.to_string());
        let inj = ExtInboxChannel::new()
            .inject(&c)
            .expect("ext inject ok")
            .expect("ext inject descriptor");
        let d = PathBuf::from(inj["env"]["CODINGHUB_EXT_INBOX_DIR"].as_str().unwrap());
        match &ext_dir {
            None => ext_dir = Some(d),
            Some(prev) => assert_eq!(prev, &d, "ext inject dir must not vary by launch path"),
        }
    }
    let ext_dir = ext_dir.unwrap();
    load_ext(&ext_dir, FAKE_PID, false);
    {
        let ch = ExtInboxChannel::with_hooks(Arc::new(fake_pid_alive));
        let mut c = base.clone();
        c.payload = "parity hi".to_string();
        c.letter_id = Some("parity-ext".to_string());
        c.params = pmap(json!({
            "assetPath": ext_asset.display().to_string(),
            "ackTimeoutMs": 200, "pollMs": 20,
        }));
        let _out = ch.deliver(&c);
        let spool = std::fs::read_to_string(ext_dir.join("spool.jsonl")).unwrap_or_default();
        assert!(
            spool.contains("parity-ext"),
            "ext deliver must write into the inject dir: {spool}"
        );
    }

    // ---- opencode-plugin
    let plugin_asset = find_asset("opencode-plugin-index.ts")
        .expect("opencode-plugin-index.ts asset must be present in repo");
    let mut plugin_dir: Option<PathBuf> = None;
    for launch in ["panel", "revive", "rotate"] {
        let mut c = base.clone();
        c.params = pmap(json!({
            "assetPath": plugin_asset.display().to_string(),
            "pluginName": "codinghub-mail",
        }));
        c.launch_path = Some(launch.to_string());
        let inj = OpencodePluginChannel::new()
            .inject(&c)
            .expect("plugin inject ok")
            .expect("plugin inject descriptor");
        let d = PathBuf::from(
            inj["env"]["CODINGHUB_OPENCODE_PLUGIN_DIR"]
                .as_str()
                .unwrap(),
        );
        match &plugin_dir {
            None => plugin_dir = Some(d),
            Some(prev) => {
                assert_eq!(prev, &d, "plugin inject dir must not vary by launch path")
            }
        }
    }
    let plugin_dir = plugin_dir.unwrap();
    load_plugin(&plugin_dir, FAKE_PID, None);
    {
        let ch = OpencodePluginChannel::with_hooks(Arc::new(fake_pid_alive));
        let mut c = base.clone();
        c.payload = "parity hi".to_string();
        c.letter_id = Some("parity-plugin".to_string());
        c.native_id = Some("ses_parity".to_string());
        c.params = pmap(json!({
            "assetPath": plugin_asset.display().to_string(),
            "ackTimeoutMs": 200, "pollMs": 50,
        }));
        let _out = ch.deliver(&c);
        let spool = std::fs::read_to_string(plugin_dir.join("spool.jsonl")).unwrap_or_default();
        assert!(
            spool.contains("parity-plugin"),
            "plugin deliver must write into the inject dir: {spool}"
        );
    }
}

#[test]
fn ext_deliver_real_ok_false_rejected() {
    // C1436 extra: a REAL `ok: false` ack from ext-inbox.mjs (the fake
    // pi's sendUserMessage throws on FAILME) is a definite rejection.
    let node = find_bin("node").expect("node binary must be present for real ext receiver test");
    let asset = find_asset("ext-inbox.mjs").expect("ext-inbox.mjs asset must be present in repo");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("inbox");
    let calls_file = tmp.path().join("calls.json");
    let _guard = spawn_ext_harness(&node, &asset, &dir, &calls_file, false);
    assert!(
        wait_until(|| dir.join("ext.state.json").exists(), 8000),
        "extension must write ext.state.json"
    );
    std::thread::sleep(Duration::from_millis(100));
    let ch = ExtInboxChannel::new();
    let c = ext_ctx(
        &dir,
        Some(&asset),
        "FAILME now",
        json!({"ackTimeoutMs": 8000, "pollMs": 50}),
        "e-fail-1",
    );
    let out = ch.deliver(&c);
    assert!(
        !out.ok && !out.delivered && !out.uncertain,
        "ok:false must be a definite rejection: {out:?}"
    );
    assert!(
        out.reason.as_deref().unwrap_or("").contains("send boom"),
        "reason must carry receiver err: {out:?}"
    );
    let details = out.details.clone().expect("rejection details present");
    assert_eq!(details["id"], json!("e-fail-1"));
}

#[test]
fn c1431_channel_context_explicit_fields_and_hc_hook() {
    struct FakeHc {
        calls: Mutex<Vec<Vec<String>>>,
        out: String,
        status: i32,
    }
    impl HcRunner for FakeHc {
        fn hc(&self, args: &[String], _timeout_ms: u64) -> HcResult {
            self.calls.lock().unwrap().push(args.to_vec());
            HcResult {
                status: self.status,
                out: self.out.clone(),
                err: String::new(),
                error: None,
            }
        }
    }

    // Missing payloadKind must fail deserialization (no silent default).
    let missing_kind = json!({
        "engine": "codex",
        "payload": "hello",
        "mailIds": [],
        "isRotateFirstSentence": false,
        "isBusy": false,
        "isUrgent": false,
        "params": {},
        "extra": {}
    });
    assert!(
        serde_json::from_value::<ChannelContext>(missing_kind).is_err(),
        "ChannelContext deserialization must require payloadKind"
    );

    // Explicit fields take precedence and ignore legacy extra keys.
    let mut ctx = ChannelContext::new("codex", PayloadKind::MailNotify, "ping");
    ctx.role = Some("reviewer".to_string());
    ctx.seat = Some("agent".to_string());
    ctx.letter_id = Some("m-explicit-1".to_string());
    ctx.project_root = Some(PathBuf::from("/tmp/explicit-root"));
    ctx.extra.insert("letterId".to_string(), json!("m-legacy"));
    ctx.extra
        .insert("root".to_string(), json!("/tmp/legacy-root"));
    ctx.extra.insert("role".to_string(), json!("legacy-role"));
    assert_eq!(
        codinghub_mail::channels::watch::letter_id_of(&ctx).as_deref(),
        Some("m-explicit-1")
    );
    assert_eq!(
        codinghub_mail::channels::watch::project_root_of(&ctx, &Map::new()),
        Some(PathBuf::from("/tmp/explicit-root"))
    );
    assert_eq!(
        codinghub_mail::channels::pty::role_of(&ctx),
        "reviewer".to_string()
    );

    // ChannelContext::hc_get routes through injected fake HcRunner.
    let fake_ok = Arc::new(FakeHc {
        calls: Mutex::new(Vec::new()),
        out: json!({"id": "t-9", "state": "idle", "title": "demo"}).to_string(),
        status: 0,
    });
    ctx.hc_runner = Some(HcHook(fake_ok.clone()));
    let got = ctx.hc_get("t-9");
    assert!(got.error.is_none(), "{got:?}");
    assert!(!got.not_found);
    assert_eq!(got.terminal.unwrap().state.as_deref(), Some("idle"));
    assert_eq!(
        *fake_ok.calls.lock().unwrap(),
        vec![vec!["get".to_string(), "t-9".to_string()]]
    );

    // I-085 not_found preserved through shared parser.
    let mut ctx_nf = ChannelContext::new("codex", PayloadKind::MailNotify, "ping");
    struct FakeNotFound;
    impl HcRunner for FakeNotFound {
        fn hc(&self, _args: &[String], _timeout_ms: u64) -> HcResult {
            HcResult {
                status: 1,
                out: String::new(),
                err: "no terminal found".to_string(),
                error: None,
            }
        }
    }
    ctx_nf.hc_runner = Some(HcHook(Arc::new(FakeNotFound)));
    let nf = ctx_nf.hc_get("t-gone");
    assert!(nf.not_found, "{nf:?}");
}

#[test]
fn s218_i677_rotate_resets_ladder_trace_when_notified_at_zero_and_clears_only_seat() {
    use codinghub_mail::mail::{enqueue_mail, read_mail, reset_seat_notifications_on_session_change, transition_mail, EnqueueMailRequest};
    use codinghub_mail::steps::confirm::{read_stuck_ledger, save_mail_stuck_ledger, StuckLedger, StuckReminderEntry};

    let t0: i64 = 1_700_000_000_000;
    let m: i64 = 60_000;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("ledger")).unwrap();
    std::fs::write(
        root.join("ledger/roster.md"),
        "# 名册\n\nmode: M\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| leader | leader | claude | t0 |  |  |  | local | active |  |\n| supervisor2 | supervisor | claude | t1 |  |  |  | local | active |  |\n",
    ).unwrap();

    let id_old = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor2".into(),
            msg_type: Some("task".into()),
            signed: "[from: leader] old-ladder".into(),
            now: Some(t0 - 100 * m),
            ..Default::default()
        },
    ).unwrap().id;
    let mut patch = Map::new();
    patch.insert("notifiedAt".into(), Value::Null);
    patch.insert("firstNotifiedAt".into(), json!(t0 - 100 * m));
    patch.insert("notificationCount".into(), json!(3));
    patch.insert("unreadRemindStage".into(), json!(30));
    patch.insert("unreadEscalatedAt".into(), json!(t0 - 10 * m));
    let _ = transition_mail(root, "supervisor2", &id_old, patch, None).unwrap();

    let id_fresh = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor2".into(),
            msg_type: Some("task".into()),
            signed: "[from: leader] fresh-no-trace".into(),
            now: Some(t0),
            ..Default::default()
        },
    ).unwrap().id;

    let mut ledger = StuckLedger::default();
    ledger.reminders.push(StuckReminderEntry {
        key: "k1".into(),
        event: "unread_escalated".into(),
        role: "supervisor2".into(),
        reason: "unread".into(),
        ids: vec![id_old.clone()],
        at: t0 - 10 * m,
        via: "mail".into(),
        term: None,
        osc: None,
        last_osc_at: None,
        osc_reason: None,
    });
    ledger.reminders.push(StuckReminderEntry {
        key: "k2".into(),
        event: "unread_escalated".into(),
        role: "other_seat".into(),
        reason: "unread".into(),
        ids: vec!["m-other".into()],
        at: t0 - 10 * m,
        via: "mail".into(),
        term: None,
        osc: None,
        last_osc_at: None,
        osc_reason: None,
    });
    let _ = save_mail_stuck_ledger(root, &ledger);

    // Same-session recovery (cancel_session_scoped == false): must NOT clear ladder or stuck ledger.
    let (_c1, r1) = reset_seat_notifications_on_session_change(root, "supervisor2", Some("s1"), Some("s1"), Some(t0), false, "revive");
    assert!(r1.is_empty(), "same-session revive must not reset notifiedAt=0 ladder mail: {r1:?}");
    let kept = read_mail(root, "supervisor2", &id_old).unwrap();
    assert_eq!(kept["unreadRemindStage"].as_u64(), Some(30));
    assert_eq!(read_stuck_ledger(root).reminders.len(), 2);

    // Session rotate (cancel_session_scoped == true): resets ladder-trace letter even when notifiedAt == 0,
    // leaves fresh letter without ladder trace untouched, clears only supervisor2's stuck entry.
    let (_c2, r2) = reset_seat_notifications_on_session_change(root, "supervisor2", Some("s1"), Some("s2"), Some(t0), true, "rotate");
    assert!(r2.contains(&id_old), "rotate must reset ladder-trace mail even when notifiedAt=0: {r2:?}");
    assert!(!r2.contains(&id_fresh), "rotate must not reset fresh mail without ladder trace: {r2:?}");
    let reset_rec = read_mail(root, "supervisor2", &id_old).unwrap();
    for k in ["unreadRemindStage", "unreadEscalatedAt", "notificationCount", "firstNotifiedAt"] {
        assert!(reset_rec.get(k).is_none_or(Value::is_null), "{k} must be cleared: {reset_rec}");
    }
    let after_ledger = read_stuck_ledger(root);
    assert_eq!(after_ledger.reminders.len(), 1, "{after_ledger:?}");
    assert_eq!(after_ledger.reminders[0].role, "other_seat");
}

#[test]
fn s218_i677_pre_remind_block_reuses_read_plain_text_and_fails_closed() {
    use codinghub_mail::channel::{ChannelMeta, ChannelOutcome, ChannelProbe};
    use codinghub_mail::config::EngineMailConfig;
    use codinghub_mail::flow::{build_courier_ctx, run_courier_tick, CourierCtxOpts};
    use codinghub_mail::mail::{enqueue_mail, transition_mail, EnqueueMailRequest};
    use codinghub_mail::steps::dispatch::RegisteredChannel;
    use codinghub_mail::steps::identity::TerminalBreakerStore;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockChan(Arc<AtomicUsize>);
    impl MailChannel for MockChan {
        fn meta(&self) -> ChannelMeta { ChannelMeta { name: "pty", needs: &[] } }
        fn probe(&self, _c: &ChannelContext) -> ChannelProbe { ChannelProbe::available() }
        fn deliver(&self, _c: &ChannelContext) -> ChannelOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            ChannelOutcome::delivered("pty", None)
        }
        fn idle(&self, _c: &ChannelContext) -> Option<bool> { Some(true) }
    }

    let run_case = |read_out: &str, read_status: i32| -> usize {
        let t0: i64 = 1_700_000_000_000;
        let m: i64 = 60_000;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("ledger")).unwrap();
        std::fs::write(
            root.join("ledger/roster.md"),
            "# 名册\n\nmode: M\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| leader | leader | claude | t0 |  |  |  | local | active |  |\n| supervisor2 | supervisor | claude | t1 |  |  |  | local | active |  |\n",
        ).unwrap();
        let id = enqueue_mail(
            root,
            &EnqueueMailRequest {
                from: "leader".into(),
                to: "supervisor2".into(),
                msg_type: Some("task".into()),
                signed: "[from: leader] hello".into(),
                now: Some(t0 - 20 * m),
                ..Default::default()
            },
        ).unwrap().id;
        let mut p = Map::new();
        p.insert("notifiedAt".into(), json!(t0 - 15 * m));
        p.insert("firstNotifiedAt".into(), json!(t0 - 15 * m));
        p.insert("notificationCount".into(), json!(1));
        let _ = transition_mail(root, "supervisor2", &id, p, None).unwrap();

        let sends = Arc::new(AtomicUsize::new(0));
        let read_calls = Arc::new(AtomicUsize::new(0));
        let rc_c = Arc::clone(&read_calls);
        let ro = read_out.to_string();
        let mut reg = BTreeMap::new();
        reg.insert("pty".to_string(), RegisteredChannel {
            channel: Arc::new(MockChan(Arc::clone(&sends))),
            default_params: Map::new(),
            spool_cleaner: None,
        });
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(root.to_path_buf()),
            hc: Some(Arc::new(move |args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                if cmd == "get" {
                    let term = args.get(1).cloned().unwrap_or_else(|| "t1".into());
                    HcResult { status: 0, out: json!({"name": term, "address": term, "state": "live", "agent": "claude", "status": {"state": "idle"}, "labels": {}}).to_string(), err: String::new(), error: None }
                } else if cmd == "read" {
                    let n = rc_c.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // First screen read (read_screen_pair) is ready & clean.
                        HcResult { status: 0, out: json!({"text": "──────────────\n❯ \n──────────────\n", "complete": true}).to_string(), err: String::new(), error: None }
                    } else {
                        // Second full-screen read exercised by pre_remind_block.
                        HcResult { status: read_status, out: ro.clone(), err: String::new(), error: None }
                    }
                } else {
                    HcResult { status: 0, out: "ok".into(), err: String::new(), error: None }
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || t0)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: Some(Arc::new(reg)),
            mail_spec_override: Some(Arc::new(|_| Some(EngineMailConfig { channels: vec!["pty".into()], retry_wait_ms: 50, max_fail_rounds: 1, ..Default::default() }))),
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(|_, _, _| None),
            env: Some(HashMap::new()),
        });
        let _ = run_courier_tick(&ctx);
        sends.load(Ordering::SeqCst)
    };

    // JSON {"error": ...} -> fail-closed (0 sends)
    assert_eq!(run_case(r#"{"error":"boom"}"#, 0), 0, "JSON error must fail closed");
    // Non-zero exit code -> fail-closed (0 sends)
    assert_eq!(run_case("normal plain text", 1), 0, "non-zero exit must fail closed");
    // Non-JSON plain text without quota error -> allowed (1 send)
    assert_eq!(run_case("──────────────\n❯ \n──────────────\n", 0), 1, "plain text fallback must succeed");
    // Non-JSON plain text with quota exhausted -> blocked (0 sends)
    assert_eq!(run_case("You've hit your usage limit", 0), 0, "plain text quota exhausted must block");
}

