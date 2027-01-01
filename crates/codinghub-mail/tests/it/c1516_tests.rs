//! C1516 strict behavioral tests (items 1, 3, 4, 5, 6) against the real
//! production entry points (`run_courier_tick` / `deliver_system_now` /
//! `capture_and_clear_terminal_draft` / `paste_draft_verified` /
//! `recognize_input_row` + `is_placeholder`). The only fakes sit at the
//! `hc` boundary (absent terminal hardware): every gate, split, stash and
//! settlement decision is the real implementation.

use codinghub_mail::channel::{
    ChannelContext, ChannelMeta, ChannelOutcome, ChannelProbe, MailChannel,
};
use codinghub_mail::config::EngineMailConfig;
use codinghub_mail::flow::{
    build_courier_ctx, deliver_system_now, run_courier_tick, CourierCtx, CourierCtxOpts,
    DeliverSystemNowOpts, MailSpecOverrideFn,
};
use codinghub_mail::hc::HcResult;
use codinghub_mail::input::lib;
use codinghub_mail::input_row;
use codinghub_mail::mail::{enqueue_mail, read_mail, transition_mail, EnqueueMailRequest};
use codinghub_mail::pty_lock::{self, HcRunner, PasteOutcome};
use codinghub_mail::steps::dispatch::{rotating_state_safe, RegisteredChannel};
use codinghub_mail::steps::identity::{CoreSeatState, HcExecFn};
use codinghub_mail::steps::screen::{self as screen_step, ScreenTransport};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

const T0: i64 = 1_700_000_000_000;

// ---------------------------------------------------------------------------
// Shared scaffolding (real roster/mail files; fake only at the hc boundary)
// ---------------------------------------------------------------------------

fn setup_project() -> TempDir {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("ledger")).unwrap();
    fs::write(
        tmp.path().join("ledger").join("roster.md"),
        concat!(
            "# 名册\n\n",
            "## 成员\n\n",
            "| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n",
            "|---|---|---|---|---|---|---|---|---|---|\n",
            "| leader | leader | claude | t0 |  |  |  | local | active |  |\n",
            "| supervisor | supervisor | claude | t1 |  |  |  | local | active |  |\n",
        ),
    )
    .unwrap();
    tmp
}

fn ok(out: &str) -> HcResult {
    HcResult {
        status: 0,
        out: out.to_string(),
        err: String::new(),
        error: None,
    }
}

fn live_hc_json(term: &str, state: &str) -> String {
    json!({
        "name": term,
        "address": term,
        "state": "live",
        "agent": "claude",
        "status": { "state": state, "app": "claude" },
        "labels": {}
    })
    .to_string()
}

/// Records every hc invocation; `get` answers live/idle, `read` answers the
/// scripted screen (or history when `--lines` is present).
#[derive(Clone)]
struct RecordingHc {
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    screen: Arc<Mutex<String>>,
    history: Arc<Mutex<String>>,
}

impl RecordingHc {
    fn new(screen: &str) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            screen: Arc::new(Mutex::new(screen.to_string())),
            history: Arc::new(Mutex::new(String::new())),
        }
    }
    fn handler(&self) -> HcExecFn {
        let calls = Arc::clone(&self.calls);
        let screen = Arc::clone(&self.screen);
        let history = Arc::clone(&self.history);
        Arc::new(move |args: &[String], _ms: u64| {
            calls.lock().unwrap().push(args.to_vec());
            match args.first().map(String::as_str) {
                Some("get") => {
                    let term = args.get(1).map(String::as_str).unwrap_or("t1");
                    ok(&live_hc_json(term, "idle"))
                }
                Some("read") => {
                    let text = if args.iter().any(|a| a == "--lines") {
                        (*history.lock().unwrap()).clone()
                    } else {
                        (*screen.lock().unwrap()).clone()
                    };
                    ok(&json!({ "text": text, "complete": true }).to_string())
                }
                _ => ok("{}"),
            }
        })
    }
    fn verbs(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|a| a.first().cloned())
            .collect()
    }
    fn flat_args(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().flatten().cloned().collect()
    }
}

/// Counting channel at the public `MailChannel` extension point (same
/// pattern as the existing m1e harness): counts real delivery attempts.
struct CountingChannel {
    calls: Arc<AtomicUsize>,
    needs: &'static [&'static str],
}

impl MailChannel for CountingChannel {
    fn meta(&self) -> ChannelMeta {
        ChannelMeta {
            name: "count-chan",
            needs: self.needs,
        }
    }
    fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
        ChannelProbe::available()
    }
    fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ChannelOutcome::delivered("count-chan", Some(json!({ "ok": true })))
    }
    fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
        Some(true)
    }
}

fn counting_registry(calls: Arc<AtomicUsize>) -> Arc<BTreeMap<String, RegisteredChannel>> {
    let mut reg = BTreeMap::new();
    reg.insert(
        "count-chan".into(),
        RegisteredChannel {
            channel: Arc::new(CountingChannel {
                calls,
                needs: &[],
            }) as Arc<dyn MailChannel>,
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    Arc::new(reg)
}

fn counting_spec() -> Option<MailSpecOverrideFn> {
    Some(Arc::new(|_eng: &str| {
        Some(EngineMailConfig {
            channels: vec!["count-chan".into()],
            retry_wait_ms: 5_000,
            max_fail_rounds: 3,
            ..Default::default()
        })
    }))
}

fn make_ctx(
    root: &Path,
    hc: RecordingHc,
    registry: Arc<BTreeMap<String, RegisteredChannel>>,
    spec: Option<MailSpecOverrideFn>,
    seat_state: Option<CoreSeatState>,
    now_ms: i64,
) -> CourierCtx {
    // Advancing fake clock: `sleep` moves `now` forward so every wait
    // loop in production code is bounded by its deadline even on the
    // failure path (a frozen clock would spin forever).
    let clock = Arc::new(AtomicI64::new(now_ms));
    let now_clock = Arc::clone(&clock);
    build_courier_ctx(CourierCtxOpts {
        root: Some(root.to_path_buf()),
        hc: Some(hc.handler()),
        hc_timeout_ms: None,
        hc_write_timeout_ms: None,
        log: None,
        breaker: None,
        paste: None,
        now: Some(Arc::new(move || now_clock.load(Ordering::SeqCst))),
        sleep: Some(Arc::new(move |ms: u64| {
            clock.fetch_add(ms as i64, Ordering::SeqCst);
        })),
        mail_stuck_remind: None,
        channel_registry: Some(registry),
        mail_spec_override: spec,
        get_seat_state: Arc::new(move |_m| seat_state.clone()),
        saw_typed_input: Arc::new(|_, _| false),
        gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(rotating_state_safe),
        env: Some(HashMap::new()),
    })
}

fn enqueue(
    root: &Path,
    from: &str,
    to: &str,
    msg_type: &str,
    system: bool,
    signed: &str,
    now: i64,
) -> String {
    enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: from.into(),
            to: to.into(),
            msg_type: Some(msg_type.into()),
            system,
            signed: signed.into(),
            now: Some(now),
            ..Default::default()
        },
    )
    .expect("enqueue")
    .id
}

fn render_claude(payload: &str) -> String {
    let rule = "─".repeat(8);
    if payload.is_empty() {
        return format!("{rule}\n❯\n{rule}");
    }
    let mut lines: Vec<String> = payload.lines().map(str::to_string).collect();
    if lines.is_empty() {
        lines.push(String::new());
    }
    let first = lines.remove(0);
    let mut out = format!("{rule}\n❯ {first}");
    for line in lines {
        out.push_str(&format!("\n  {line}"));
    }
    out.push_str(&format!("\n{rule}"));
    out
}

fn patch(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// Item 1: mixed-queue split at the flow layer
// ---------------------------------------------------------------------------

#[test]
fn item1_false_idle_split_delivers_only_watchdog_knock() {
    let tmp = setup_project();
    let root = tmp.path();
    // Real on-disk watchdog ledger shape: <!-- machine\n{...}\n-->
    let wd_dir = root.join("work/status");
    fs::create_dir_all(&wd_dir).unwrap();
    fs::write(
        wd_dir.join("watchdog.md"),
        concat!(
            "# watchdog\n",
            "<!-- machine\n",
            "{\"members\":{\"supervisor\":{\"st\":\"working\",\"falseIdleMtimeMs\":1700000000000}}}\n",
            "-->\n"
        ),
    )
    .unwrap();

    let knock_id = enqueue(
        root,
        "watchdog",
        "supervisor",
        "watchdog_inquiry",
        true,
        "[from: watchdog] knock knock",
        T0,
    );
    let normal_id = enqueue(
        root,
        "leader",
        "supervisor",
        "task",
        false,
        "[from: leader] ordinary work",
        T0 + 1,
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let hc = RecordingHc::new(&render_claude(""));
    let ctx = make_ctx(
        root,
        hc,
        counting_registry(Arc::clone(&calls)),
        counting_spec(),
        None,
        T0 + 60_000,
    );
    let tick = run_courier_tick(&ctx);
    assert!(tick.skipped.is_none(), "tick skipped: {:?}", tick.skipped);
    let sup = tick
        .roles
        .iter()
        .find(|r| r.role == "supervisor")
        .expect("supervisor role result");
    assert_eq!(sup.outcome, "notified", "role result: {sup:?}");
    assert_eq!(sup.notified, vec![knock_id.clone()]);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one delivery");

    let knock = read_mail(root, "supervisor", &knock_id).expect("knock letter");
    assert!(
        knock["notifiedAt"].as_i64().unwrap_or(0) > 0,
        "knock must be notified: {knock}"
    );

    let normal = read_mail(root, "supervisor", &normal_id).expect("normal letter");
    assert_eq!(
        normal["state"], json!("queued"),
        "normal letter must stay queued: {normal}"
    );
    assert_eq!(
        normal["holdReason"],
        json!("watchdog_false_idle"),
        "normal letter must carry the watchdog hold: {normal}"
    );
    assert_eq!(
        normal["notifiedAt"].as_i64().unwrap_or(0),
        0,
        "normal letter must not be marked notified: {normal}"
    );
    assert!(
        root.join("work/mail/supervisor/queue")
            .join(format!("{normal_id}.json"))
            .is_file(),
        "normal letter file must remain in the queue"
    );
}

#[test]
fn item1_blocked_seat_holds_both_letters_no_split() {
    let tmp = setup_project();
    let root = tmp.path();
    let knock_id = enqueue(
        root,
        "watchdog",
        "supervisor",
        "watchdog_inquiry",
        true,
        "[from: watchdog] knock knock",
        T0,
    );
    let normal_id = enqueue(
        root,
        "leader",
        "supervisor",
        "task",
        false,
        "[from: leader] ordinary work",
        T0 + 1,
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let hc = RecordingHc::new(&render_claude(""));
    let ctx = make_ctx(
        root,
        hc,
        counting_registry(Arc::clone(&calls)),
        counting_spec(),
        Some(CoreSeatState {
            state: "blocked".into(),
            probe_tier: Some("full".into()),
            terminal_live: Some(true),
            foreground_busy: Some(false),
            ..Default::default()
        }),
        T0 + 60_000,
    );
    let tick = run_courier_tick(&ctx);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "blocked seat must deliver nothing"
    );
    for id in [&knock_id, &normal_id] {
        let rec = read_mail(root, "supervisor", id).expect("letter");
        assert_eq!(rec["state"], json!("queued"), "{id}: {rec}");
        assert_eq!(rec["holdReason"], json!("blocked"), "{id}: {rec}");
        assert_eq!(rec["notifiedAt"].as_i64().unwrap_or(0), 0, "{id}: {rec}");
    }
    let sup = tick
        .roles
        .iter()
        .find(|r| r.role == "supervisor")
        .expect("supervisor role result");
    assert_eq!(sup.outcome, "held", "role result: {sup:?}");
    assert!(sup.notified.is_empty(), "nothing notified: {sup:?}");
}

// ---------------------------------------------------------------------------
// Item 3: drafts with internal blank lines; ambiguous drafts
// ---------------------------------------------------------------------------

struct ScriptTransport {
    screen: Mutex<String>,
    keys: Mutex<Vec<Vec<String>>>,
    pastes: Mutex<Vec<String>>,
    clock: AtomicI64,
}

impl ScriptTransport {
    fn new(screen: &str) -> Self {
        Self {
            screen: Mutex::new(screen.to_string()),
            keys: Mutex::new(Vec::new()),
            pastes: Mutex::new(Vec::new()),
            clock: AtomicI64::new(T0),
        }
    }
    fn flat_keys(&self) -> Vec<String> {
        self.keys.lock().unwrap().iter().flatten().cloned().collect()
    }
}

impl ScreenTransport for ScriptTransport {
    fn run_hc(&self, args: &[String], _timeout_ms: u64) -> HcResult {
        match args.first().map(String::as_str) {
            Some("get") => {
                assert_eq!(args.get(1).map(String::as_str), Some("t1"));
                ok(&live_hc_json("t1", "idle"))
            }
            Some("read") => {
                assert_eq!(args.get(1).map(String::as_str), Some("t1"));
                let text = (*self.screen.lock().unwrap()).clone();
                ok(&json!({ "text": text, "complete": true }).to_string())
            }
            Some("keys") => {
                self.keys.lock().unwrap().push(args.to_vec());
                ok("")
            }
            _ => ok("{}"),
        }
    }
    fn is_circuit_open(&self, _term: &str) -> bool {
        false
    }
    fn sleep_ms(&self, _ms: u64) {}
    fn now_ms(&self) -> i64 {
        self.clock.fetch_add(200, Ordering::SeqCst) + 200
    }
    fn paste_no_enter(&self, term: &str, text: &str) -> PasteOutcome {
        assert_eq!(term, "t1");
        self.pastes.lock().unwrap().push(text.to_string());
        *self.screen.lock().unwrap() = render_claude(text);
        PasteOutcome {
            ok: true,
            skipped: false,
            reason: None,
            error: None,
            bytes: text.len(),
            cols: 120,
            rows: 36,
        }
    }
}

#[test]
fn item3_stash_with_internal_blank_pastes_back_verbatim_without_enter() {
    let dir = TempDir::new().unwrap();
    let stash_path: PathBuf = dir.path().join("draft.txt");
    let draft = "first line\n\nthird line";
    assert!(pty_lock::write_stashed_draft(&stash_path, draft));
    // On-disk stash bytes are verbatim, internal blank line included.
    assert_eq!(fs::read(&stash_path).unwrap(), draft.as_bytes());
    let restored = pty_lock::read_stashed_draft(&stash_path);
    assert_eq!(restored, draft);

    let transport = ScriptTransport::new(&render_claude(""));
    let spec = lib::get_input_spec("claude");
    let pasted = screen_step::paste_draft_verified(&transport, "t1", "claude", &spec, &restored);
    assert!(pasted.ok, "verified paste-back failed: {pasted:?}");

    let pastes = transport.pastes.lock().unwrap();
    assert_eq!(pastes.len(), 1, "exactly one paste, got: {pastes:?}");
    assert_eq!(pastes[0], draft, "pasted text must be verbatim");
    assert!(pastes[0].contains("\n\n"), "internal blank preserved");
    drop(pastes);

    let keys = transport.flat_keys();
    assert!(
        !keys
            .iter()
            .any(|k| matches!(k.to_ascii_lowercase().as_str(), "enter" | "return")),
        "paste-back must never press Enter/Return, keys: {keys:?}"
    );
}

#[derive(Default)]
struct QueueHc {
    results: Mutex<VecDeque<HcResult>>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl QueueHc {
    fn queue(&self, r: HcResult) {
        self.results.lock().unwrap().push_back(r);
    }
    fn verbs(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|a| a.first().cloned())
            .collect()
    }
    fn flat(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().flatten().cloned().collect()
    }
}

impl HcRunner for QueueHc {
    fn hc(&self, args: &[String], _timeout_ms: u64) -> HcResult {
        self.calls.lock().unwrap().push(args.to_vec());
        self.results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ok(""))
    }
}

#[test]
fn item3_ambiguous_draft_never_clear_keys() {
    // A claude menu screen is the canonical ambiguous shape (`1. option`).
    let menu = render_claude("1. option");
    let inspected = pty_lock::inspect_prompt_draft_from_screen(&menu, "claude");
    assert_eq!(inspected.state, "ambiguous", "{inspected:?}");

    let dir = TempDir::new().unwrap();
    let stash_path = dir.path().join("draft.txt");
    let runner = QueueHc::default();
    runner.queue(ok(&json!({"state": "live", "status": {"state": "idle"}}).to_string()));
    runner.queue(ok(&menu));
    let res = pty_lock::capture_and_clear_terminal_draft(
        &runner,
        "t1",
        &pty_lock::CaptureOpts {
            engine: "claude",
            stash_path: Some(&stash_path),
            mode: "tui",
            ..Default::default()
        },
    );
    assert!(res.cleared.is_none(), "ambiguous must refuse clear: {res:?}");
    assert_eq!(res.draft, "", "{res:?}");
    assert!(!res.stashed, "{res:?}");
    assert!(res.reason.is_some(), "refusal must carry a reason: {res:?}");
    // The terminal saw a status read and one screen read — and no keys at
    // all, so provably zero `ctrl+u` presses.
    assert_eq!(runner.verbs(), vec!["get".to_string(), "read".to_string()]);
    assert!(
        !runner.flat().iter().any(|a| a == "ctrl+u"),
        "ctrl+u must never be pressed for an ambiguous draft"
    );
    assert!(!stash_path.exists(), "nothing may be stashed");

    // The step-level clear refuses too (letter held upstream), still with
    // zero ctrl+u.
    let transport = ScriptTransport::new(&menu);
    let spec = lib::get_input_spec("claude");
    let cleared = screen_step::clear_input(&transport, "t1", "claude", &spec, &|| {});
    assert!(cleared.is_err(), "ambiguous clear must refuse: {cleared:?}");
    assert!(
        !transport
            .flat_keys()
            .iter()
            .any(|k| k == "ctrl+u"),
        "clear_input must not fall back to ctrl+u on ambiguity"
    );
}

// ---------------------------------------------------------------------------
// Item 4: placeholder hint vs real draft (five engines)
// ---------------------------------------------------------------------------

#[test]
fn item4_placeholder_only_is_not_draft_real_draft_with_substring_is() {
    // (engine, placeholder-only text, real draft containing that substring)
    let cases: [(&str, &str, &str, &str, &str); 5] = [
        (
            "claude",
            "Type your message",
            "❯ Type your message",
            "Type your message: please fix the parser",
            "❯ Type your message: please fix the parser",
        ),
        (
            "codex",
            "Ask codex to do anything",
            "› Ask codex to do anything",
            "Ask codex to do anything about the parser",
            "› Ask codex to do anything about the parser",
        ),
        (
            "agy",
            "Type your message",
            "> Type your message",
            "Type your message: please fix the parser",
            "> Type your message: please fix the parser",
        ),
        (
            "kimi",
            "Type your message",
            "│ > Type your message │",
            "Type your message: please fix the parser",
            "│ > Type your message: please fix the parser │",
        ),
        (
            "opencode",
            "Ask anything",
            "┃ Ask anything",
            "Please RE Ask anything about parsers",
            "┃ Please RE Ask anything about parsers",
        ),
    ];
    for (engine, placeholder, ph_screen, draft, draft_screen) in cases {
        let spec = lib::get_input_spec(engine);
        assert!(
            lib::is_placeholder(placeholder, &spec),
            "{engine}: {placeholder:?} must be a placeholder per spec"
        );
        assert!(
            !lib::is_placeholder(draft, &spec),
            "{engine}: real draft containing the placeholder must not \
             classify as placeholder: {draft:?}"
        );

        let ph = input_row::recognize_input_row(engine, None, ph_screen);
        assert_ne!(
            ph.state, "draft",
            "{engine}: placeholder-only box must not be a draft: {ph:?}"
        );
        assert_eq!(
            ph.state, "ready",
            "{engine}: placeholder-only box must read ready: {ph:?}"
        );
        assert!(ph.draft_text.is_empty(), "{engine}: {ph:?}");

        let real = input_row::recognize_input_row(engine, None, draft_screen);
        assert_eq!(
            real.state, "draft",
            "{engine}: real draft must be recognized as draft: {real:?}"
        );
        assert_eq!(
            real.draft_text, draft,
            "{engine}: draft text must survive verbatim"
        );
        assert!(
            real.draft_text.contains(placeholder),
            "{engine}: draft must still contain the placeholder substring"
        );
    }
}

// ---------------------------------------------------------------------------
// Item 5: claimed in-flight letter waits, never re-delivered
// ---------------------------------------------------------------------------

#[test]
fn item5_claimed_letter_waits_for_terminal_state_no_redeliver() {
    let tmp = setup_project();
    let root = tmp.path().to_path_buf();
    let id = enqueue(
        &root,
        "leader",
        "supervisor",
        "task",
        false,
        "[from: leader] in flight",
        T0,
    );
    // Another courier owns it now.
    transition_mail(
        &root,
        "supervisor",
        &id,
        patch(&[
            ("state", json!("claimed")),
            ("claimedAt", json!(T0)),
        ]),
        None,
    )
    .expect("claim transition")
    .expect("letter exists");

    let calls = Arc::new(AtomicUsize::new(0));
    let hc = RecordingHc::new(&render_claude(""));
    // Real clock + real sleeps: the wait loop must actually wait.
    let real_now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
    let ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(root.clone()),
        hc: Some(hc.handler()),
        hc_timeout_ms: None,
        hc_write_timeout_ms: None,
        log: None,
        breaker: None,
        paste: None,
        now: Some(Arc::new(real_now)),
        sleep: Some(Arc::new(|ms: u64| {
            std::thread::sleep(Duration::from_millis(ms));
        })),
        mail_stuck_remind: None,
        channel_registry: Some(counting_registry(Arc::clone(&calls))),
        mail_spec_override: counting_spec(),
        get_seat_state: Arc::new(|_| None),
        saw_typed_input: Arc::new(|_, _| false),
        gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(rotating_state_safe),
        env: Some(HashMap::new()),
    });

    // The owning courier finishes ~0.4s later.
    let root2 = root.clone();
    let id2 = id.clone();
    let flipper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let _ = transition_mail(
            &root2,
            "supervisor",
            &id2,
            patch(&[
                ("state", json!("delivered")),
                ("notifiedAt", json!(now)),
                ("notifiedVia", json!("other-courier")),
            ]),
            None,
        );
    });

    let started = Instant::now();
    let res = deliver_system_now(
        &ctx,
        "supervisor",
        "[from: leader] in flight",
        &DeliverSystemNowOpts {
            await_ms: 8_000,
            enqueued_id: Some(id.clone()),
            ..Default::default()
        },
    );
    let elapsed = started.elapsed();
    flipper.join().unwrap();

    assert!(res.ok && res.notified, "must settle as notified: {res:?}");
    assert_eq!(res.id.as_deref(), Some(id.as_str()));
    assert!(
        elapsed >= Duration::from_millis(300),
        "must wait for the in-flight letter ({elapsed:?})"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "claimed letter must never be re-delivered by this caller"
    );
    let rec = read_mail(&root, "supervisor", &id).expect("letter");
    assert_eq!(rec["state"], json!("delivered"), "{rec}");
}

// ---------------------------------------------------------------------------
// Item 6: no input box -> zero terminal writes, no false delivery mark
// ---------------------------------------------------------------------------

#[test]
fn item6_no_input_box_zero_terminal_writes() {
    let tmp = setup_project();
    let root = tmp.path();
    let hc = RecordingHc::new("some output\nno input box anywhere\n");
    // The sole channel declares `needs: ["screen"]`, so the gate must
    // consult the screen and hold with `no_input_box` before any
    // delivery attempt.
    let calls = Arc::new(AtomicUsize::new(0));
    let mut reg: BTreeMap<String, RegisteredChannel> = BTreeMap::new();
    reg.insert(
        "count-chan".into(),
        RegisteredChannel {
            channel: Arc::new(CountingChannel {
                calls: Arc::clone(&calls),
                needs: &["screen"],
            }) as Arc<dyn MailChannel>,
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    let ctx = make_ctx(
        root,
        hc.clone(),
        Arc::new(reg),
        Some(Arc::new(|_eng: &str| {
            Some(EngineMailConfig {
                channels: vec!["count-chan".into()],
                retry_wait_ms: 5_000,
                max_fail_rounds: 3,
                ..Default::default()
            })
        })),
        None,
        T0 + 60_000,
    );
    let res = deliver_system_now(
        &ctx,
        "supervisor",
        "[from: watchdog] ping without a box",
        &DeliverSystemNowOpts {
            await_ms: 3_000,
            from: "watchdog".into(),
            msg_type: Some("watchdog_inquiry".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "no channel delivery may be attempted without an input box"
    );
    assert!(!res.ok && !res.notified, "must not claim delivery: {res:?}");
    assert_eq!(
        res.hold.as_deref(),
        Some("no_input_box"),
        "gate must hold with no_input_box: {res:?}"
    );
    let id = res.id.clone().expect("enqueued id");
    let rec = read_mail(root, "supervisor", &id).expect("letter");
    assert_eq!(rec["state"], json!("queued"), "{rec}");
    assert_eq!(rec["holdReason"], json!("no_input_box"), "{rec}");
    assert_eq!(
        rec["notifiedAt"].as_i64().unwrap_or(0),
        0,
        "must not be falsely marked delivered: {rec}"
    );

    let verbs = hc.verbs();
    assert!(!verbs.is_empty(), "gate must at least have looked");
    for v in &verbs {
        assert!(
            v == "get" || v == "read",
            "only read-only hc verbs allowed without an input box, got {v:?} in {verbs:?}"
        );
    }
    let flat = hc.flat_args();
    assert!(
        !flat.iter().any(|a| a == "ctrl+u" || a == "enter" || a == "return"),
        "no keys may be pressed without an input box: {flat:?}"
    );
}

#[test]
fn c1546_duplicate_live_terminals_holds_then_delivers_and_allows_fallback() {
    let dir = setup_project();
    let root = dir.path();
    let id = enqueue(root, "leader", "supervisor", "stage_dispatch", false, "dup-live-check", T0);

    // 1. duplicate_live_terminals holds the letter in queue (0 deliveries).
    let calls = Arc::new(AtomicUsize::new(0));
    let ctx_dup = make_ctx(
        root,
        RecordingHc::new(&render_claude("")),
        counting_registry(Arc::clone(&calls)),
        counting_spec(),
        Some(CoreSeatState {
            state: "unknown".into(),
            probe_tier: Some("primary".into()),
            terminal_live: Some(true),
            foreground_busy: Some(false),
            mail_deliverable: Some(false),
            unknown_reason: Some("duplicate_live_terminals:t1,t2".into()),
        }),
        T0 + 60_000,
    );
    let _ = run_courier_tick(&ctx_dup);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "duplicate live must hold");
    let rec_held = read_mail(root, "supervisor", &id).expect("held letter");
    assert_eq!(rec_held["state"], json!("queued"));
    assert_eq!(rec_held["holdReason"], json!("duplicate_live_terminals"));

    // 2. Once duplicate exits, next tick delivers exactly once.
    let ctx_ok = make_ctx(
        root,
        RecordingHc::new(&render_claude("")),
        counting_registry(Arc::clone(&calls)),
        counting_spec(),
        Some(CoreSeatState {
            state: "idle".into(),
            probe_tier: Some("primary".into()),
            terminal_live: Some(true),
            foreground_busy: Some(false),
            mail_deliverable: Some(true),
            unknown_reason: None,
        }),
        T0 + 65_000,
    );
    let _ = run_courier_tick(&ctx_ok);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "must deliver once after exit");

    // 3. degraded and ordinary unknown must fall back and deliver normally (e.g. omp).
    for (tag, st) in [
        ("degraded", CoreSeatState { state: "unknown".into(), probe_tier: Some("degraded".into()), terminal_live: Some(true), foreground_busy: Some(false), mail_deliverable: Some(true), unknown_reason: Some("no_screen".into()) }),
        ("plain-unknown", CoreSeatState { state: "unknown".into(), probe_tier: Some("primary".into()), terminal_live: Some(true), foreground_busy: Some(false), mail_deliverable: Some(true), unknown_reason: Some("probe_timeout".into()) }),
    ] {
        let fb_dir = setup_project();
        let c = Arc::new(AtomicUsize::new(0));
        let _mid = enqueue(fb_dir.path(), "leader", "supervisor", "stage_dispatch", false, tag, T0 + 70_000);
        let ctx_fb = make_ctx(fb_dir.path(), RecordingHc::new(&render_claude("")), counting_registry(Arc::clone(&c)), counting_spec(), Some(st), T0 + 75_000);
        let _ = run_courier_tick(&ctx_fb);
        assert_eq!(c.load(Ordering::SeqCst), 1, "{tag} must fall back and deliver");
    }
}
