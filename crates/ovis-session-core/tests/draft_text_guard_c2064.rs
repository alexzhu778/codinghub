//! C2064/C2068 (Stage 212) integration tests for pure-text draft guard (`codinghub-mail`),
//! `send_anyway` (2-min TTL, one-shot, draft/terminal/session mismatch rejections, Claude
//! single/multi-line/folded-paste), menu popup blocking, `status_unknown`, fail-open, and queued dequeue.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use ovis_approvals_hub::ApprovalHub;
use ovis_codex_live_reader::CodexLiveReader;
use ovis_codex_session_store::{CodexThreadStore, MemoryCodexThreadStore};
use ovis_core_composer_input::{
    ComposerError, SubmitRequest, SubmitTextConfig, Submitter, create_submit_text,
};
use ovis_core_connections::connections::ClientRole;
use ovis_herdr_runtime_misc::HerdrCoreRuntime;
use ovis_pending_leases::{ImmediateSubmitRequest, PendingLeasesHost};
use ovis_pending_queue::{PendingQueueError, PendingQueueHost};
use ovis_session_core::adapters::{
    ClientEntry, SessionComposerHost, SessionPendingHost, SyncHerdrBridge,
};
use ovis_session_core::traits::{
    BoxFuture, ClientId, ClientMeta, ClientSink, HerdrEventStream, HerdrTransport,
    NullProcessProbe, OutboundFrame, PtyAttachOpts, PtyStreamHandle, SendOutcome, SessionClock,
    SessionCoreConfig,
};
use pending_input::PendingIdentity;
use serde_json::{Value, json};

const RULE: &str = "────────────────────────────────────────────────────────────";

fn fixture(name: &str) -> String {
    match name {
        "agy-busy-draft.txt" => format!(
            "  Antigravity CLI 1.6.4 · user-redacted-account\n{RULE}\n> Write numbers\n  1 - one\n⣟ Generating...\n{RULE}\n> draftb\n{RULE}\nesc to cancel  auto · Gemini Neon · medium\n"
        ),
        "agy-idle-draft.txt" => format!(
            "  Antigravity CLI 1.6.4 · user-redacted-account\n{RULE}\n> drafti\n{RULE}\n  auto · Gemini Neon · medium\n"
        ),
        "claude-send-anyway-before.txt" => format!(
            " Claude Code v2.1.354 · Haiku 4.5\n{RULE}\n❯\u{a0}drafti\n{RULE}\n  ⏸ manual mode on\n"
        ),
        "codex-busy-draft.txt" => "› Write numbers\n  Worked for 6s • 4:43 AM\n\n› draftb\n\n  GPT-6.2 Sol low · ~/tmp/project\n  ⚠ 2 warnings · f2 to view\n".to_owned(),
        "codex-busy-empty.txt" => "  >_ OpenAI Codex (v0.180.0)\n› Write numbers\n• one\n\n› Ask Codex to do anything\n\n  GPT-6.2 Sol low · ~/tmp/project\n  ← for agents · esc to interrupt  ⚠ 2 warnings · f2 to view\n".to_owned(),
        "codex-idle-draft.txt" => "  >_ OpenAI Codex (v0.180.0)\n  Local  ^x b cycle\n\n› drafti\n\n  GPT-6.2 Sol low · ~/tmp/project\n  ⚠ 2 warnings · f2 to view\n".to_owned(),
        "codex-idle-empty.txt" => "  >_ OpenAI Codex (v0.180.0)\n  Local  ^x b cycle\n\n› Ask Codex to do anything\n\n  GPT-6.2 Sol low · ~/tmp/project\n  ← for agents · ? for shortcuts  ⚠ 2 warnings · f2 to view\n".to_owned(),
        other => panic!("unknown fixture: {other}"),
    }
}

struct NoopSink;
impl ClientSink for NoopSink {
    fn try_send(&self, _frame: OutboundFrame) -> SendOutcome { SendOutcome::Sent }
    fn buffered_bytes(&self) -> usize { 0 }
    fn close(&self, _code: u16, _reason: &str) {}
}

struct FakeClock { now: AtomicU64 }
impl FakeClock {
    fn new(now: u64) -> Self { Self { now: AtomicU64::new(now) } }
    fn advance(&self, ms: u64) { self.now.fetch_add(ms, Ordering::SeqCst); }
}
impl SessionClock for FakeClock {
    fn now_ms(&self) -> u64 { self.now.load(Ordering::SeqCst) }
    fn elapsed_ms(&self) -> u64 { self.now.load(Ordering::SeqCst) }
    fn sleep_ms(&self, _ms: u64) -> BoxFuture<'_, ()> { Box::pin(async {}) }
}

struct PlainMockHerdr {
    agent: Mutex<String>,
    status: Mutex<Option<String>>,
    session: Mutex<String>,
    pane_id: Mutex<String>,
    plain_text: Mutex<String>,
    fail_read: Mutex<bool>,
    send_calls: AtomicUsize,
    terminal_send_calls: AtomicUsize,
    raw_write_calls: AtomicUsize,
    last_raw_text: Mutex<Option<String>>,
    after_raw_write: Mutex<Option<(Option<String>, Option<String>)>>,
    fail_read_after_raw_write: Mutex<bool>,
    read_queue: Mutex<std::collections::VecDeque<String>>,
    keys_calls: AtomicUsize,
    read_calls: AtomicUsize,
}

impl PlainMockHerdr {
    fn new(agent: &str, status: Option<&str>, plain: &str) -> Self {
        Self {
            agent: Mutex::new(agent.to_owned()), status: Mutex::new(status.map(ToOwned::to_owned)),
            session: Mutex::new("sess-1".to_owned()), pane_id: Mutex::new("p1".to_owned()),
            plain_text: Mutex::new(plain.to_owned()), fail_read: Mutex::new(false),
            send_calls: AtomicUsize::new(0), terminal_send_calls: AtomicUsize::new(0),
            raw_write_calls: AtomicUsize::new(0), last_raw_text: Mutex::new(None),
            after_raw_write: Mutex::new(None), fail_read_after_raw_write: Mutex::new(false),
            read_queue: Mutex::new(std::collections::VecDeque::new()),
            keys_calls: AtomicUsize::new(0), read_calls: AtomicUsize::new(0),
        }
    }
}
impl HerdrTransport for PlainMockHerdr {
    fn call(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        let (method, agent, status, session, pane_id) = (method.to_owned(), self.agent.lock().unwrap().clone(), self.status.lock().unwrap().clone(), self.session.lock().unwrap().clone(), self.pane_id.lock().unwrap().clone());
        let plain = if method == "terminal.read" { self.read_queue.lock().unwrap().pop_front().unwrap_or_else(|| self.plain_text.lock().unwrap().clone()) } else { self.plain_text.lock().unwrap().clone() };
        let fail_read = *self.fail_read.lock().unwrap();
        match method.as_str() {
            "terminal.read" => { self.read_calls.fetch_add(1, Ordering::SeqCst); }
            "terminal.send" => { self.send_calls.fetch_add(1, Ordering::SeqCst); self.terminal_send_calls.fetch_add(1, Ordering::SeqCst); }
            "terminal.keys" => { self.keys_calls.fetch_add(1, Ordering::SeqCst); }
            _ => {}
        }
        Box::pin(async move {
            let status_json = match status { Some(st) => json!({ "state": st, "app": agent }), None => json!({ "app": agent }) };
            let term_obj = json!({ "address": pane_id, "cols": 120, "rows": 36, "cwd": "/work", "state": "live", "status": status_json, "labels": { "codinghub.session": session } });
            match method.as_str() {
                "terminal.get" => Ok(term_obj),
                "terminal.list" => Ok(json!({ "terminals": [term_obj] })),
                "doc.get" => Ok(json!({ "value": {} })),
                "terminal.read" => { if fail_read { anyhow::bail!("read_failed"); } let _ = params.get("format"); Ok(json!({ "text": plain, "complete": true })) }
                "terminal.send" | "terminal.keys" => Ok(json!({ "ok": true })),
                _ => Ok(json!({})),
            }
        })
    }

    fn socket_path(&self) -> Option<std::path::PathBuf> { None }
    fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        Box::pin(async move { Ok(HerdrEventStream { rx }) })
    }
    fn attach_pane(&self, _pane_id: &str, _opts: PtyAttachOpts) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
        let (in_tx, _in_rx) = tokio::sync::mpsc::channel(1);
        let (_out_tx, out_rx) = tokio::sync::mpsc::channel(1);
        Box::pin(async move { Ok(PtyStreamHandle { output_rx: out_rx, input_tx: in_tx }) })
    }
    fn write_pane_raw(&self, _pane_id: &str, bytes: Bytes, _automatic: bool) -> BoxFuture<'_, anyhow::Result<()>> {
        self.send_calls.fetch_add(1, Ordering::SeqCst);
        self.raw_write_calls.fetch_add(1, Ordering::SeqCst);
        *self.last_raw_text.lock().unwrap() = String::from_utf8(bytes.to_vec()).ok();
        if let Some((next_plain, next_agent)) = self.after_raw_write.lock().unwrap().take() {
            if let Some(p) = next_plain {
                *self.plain_text.lock().unwrap() = p;
            }
            if let Some(a) = next_agent {
                *self.agent.lock().unwrap() = a;
            }
        }
        if std::mem::take(&mut *self.fail_read_after_raw_write.lock().unwrap()) {
            *self.fail_read.lock().unwrap() = true;
        }
        Box::pin(async { Ok(()) })
    }
}

struct Harness {
    herdr: Arc<PlainMockHerdr>,
    clock: Arc<FakeClock>,
    bridge: SyncHerdrBridge,
    submitter: Submitter,
    approvals: ApprovalHub,
    codex_reader: CodexLiveReader,
    codex_store: Arc<dyn CodexThreadStore>,
    runtime: HerdrCoreRuntime,
    waiting_panes: HashSet<String>,
    next_sighting_id: u64,
    sightings: HashMap<u64, (ClientId, String)>,
}

impl Harness {
    fn new(rt: &tokio::runtime::Runtime, agent: &str, status: Option<&str>, plain: &str) -> Self {
        let herdr = Arc::new(PlainMockHerdr::new(agent, status, plain));
        let clock = Arc::new(FakeClock::new(10_000));
        let clients = Arc::new(Mutex::new(HashMap::new()));
        let mut attached = HashSet::new();
        attached.insert("p1".to_owned());
        attached.insert("p2".to_owned());
        let tmp_dir = tempfile::tempdir().unwrap();
        let meta = ClientMeta {
            connection_id: format!("conn-{}", uuid::Uuid::new_v4()), device_id: Some("dev-1".to_owned()),
            bridge: false, read_only: false, ingress: Some("ws".to_owned()), open: true, recheck_ms: None, surface: None,
        };
        clients.lock().unwrap().insert(ClientId(1), ClientEntry {
            id: ClientId(1), meta, role: ClientRole::Interact, closing: false, present: true,
            sink: Arc::new(NoopSink), attached_panes: attached, receipt_resume_ids: HashMap::new(), prompt_watches: HashSet::new(),
        });
        let bridge = SyncHerdrBridge {
            rt: rt.handle().clone(), herdr: Arc::clone(&herdr) as Arc<dyn HerdrTransport>,
            clock: Arc::clone(&clock) as Arc<dyn SessionClock>, probe: Arc::new(NullProcessProbe),
            config: Arc::new(SessionCoreConfig::default()), clients,
            pane_circuits: Arc::new(Mutex::new(HashMap::new())), pane_writers: Arc::new(Mutex::new(HashMap::new())),
        };
        Self {
            herdr, clock, bridge, submitter: create_submit_text(SubmitTextConfig::default()),
            approvals: ApprovalHub::new(tmp_dir.keep(), Vec::new(), Default::default()),
            codex_reader: CodexLiveReader::default(), codex_store: Arc::new(MemoryCodexThreadStore::new()),
            runtime: HerdrCoreRuntime::new(), waiting_panes: HashSet::new(), next_sighting_id: 1, sightings: HashMap::new(),
        }
    }

    fn pending_host(&mut self) -> SessionPendingHost<'_> {
        SessionPendingHost {
            bridge: &self.bridge,
            submitter: &mut self.submitter,
            approvals: &self.approvals,
            codex_reader: &mut self.codex_reader,
            codex_store: &self.codex_store,
            herdr_runtime: &self.runtime,
            waiting_panes: &self.waiting_panes,
            next_sighting_id: &mut self.next_sighting_id,
            sightings: &mut self.sightings,
        }
    }

    fn send_immediate(&mut self, pane_id: &str, text: &str, send_anyway: bool) -> Result<(), PendingQueueError> {
        self.send_immediate_with_payload(pane_id, text, text, send_anyway)
    }

    fn send_immediate_with_payload(
        &mut self,
        pane_id: &str,
        text: &str,
        payload: &str,
        send_anyway: bool,
    ) -> Result<(), PendingQueueError> {
        let now = self.clock.now_ms();
        let mut host = self.pending_host();
        let req = ImmediateSubmitRequest {
            client_id: 1,
            pane_id,
            text,
            payload,
            arrived_at: now,
            typed: false,
            clear_draft: None,
            draft_confirmation: None,
            send_anyway,
            agent_only: false,
            is_resend: false,
        };
        let mut cb = || {};
        host.submit_immediate(req, &mut cb).map(|_| ())
    }

    fn send_direct(&mut self, pane_id: &str, text: &str) -> Result<(), ComposerError> {
        let mut host = SessionComposerHost { bridge: &self.bridge };
        let req = SubmitRequest::new(pane_id, text, text, self.clock.now_ms(), false);
        let mut auth = || Ok(());
        self.submitter.submit_text(&mut host, &req, &mut auth, None).map(|_| ())
    }

    fn queued_free_agent_input(&mut self, pane_id: &str, agent: &str) -> Result<(), PendingQueueError> {
        let id = PendingIdentity::new(Some(agent.to_owned()), pane_id.to_owned(), Some("sess-1".to_owned()));
        self.pending_host().free_agent_input(pane_id, Some(agent), &id)
    }

    fn queued_free_claude_box(&mut self, pane_id: &str) -> Result<(), PendingQueueError> {
        let deadline = self.clock.now_ms() + 10_000;
        self.pending_host().free_claude_box(pane_id, false, deadline, true)
    }
}

fn assert_draft_blocked(h: &mut Harness, label: &str) {
    let before_keys = h.herdr.keys_calls.load(Ordering::SeqCst);
    let before_send = h.herdr.send_calls.load(Ordering::SeqCst);
    let res = h.send_immediate("p1", "hello", false);
    match &res {
        Err(PendingQueueError::Composer(ComposerError::InputDraft(d))) => {
            assert!(d.draft.is_none(), "{label}: InputDraft.draft must be None, got {:?}", d.draft);
            assert!(d.box_content.is_some(), "{label}: InputDraft.box_content must be Some");
        }
        other => panic!("{label}: expected InputDraft, got {other:?}"),
    }
    assert_eq!(h.herdr.keys_calls.load(Ordering::SeqCst), before_keys, "{label}: zero keys");
    assert_eq!(h.herdr.send_calls.load(Ordering::SeqCst), before_send, "{label}: zero sends");
}

fn assert_allowed(h: &mut Harness, label: &str) {
    let res = h.send_immediate("p1", "hello", false);
    assert!(res.is_ok(), "{label}: expected Ok, got {res:?}");
    assert!(h.herdr.send_calls.load(Ordering::SeqCst) > 0, "{label}: expected send call");
}

#[test]
fn matrix_12_cells_plain_text_fixtures() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let claude_idle_empty = format!("{RULE}\n❯ \n{RULE}\n  ⏸ manual mode on");
    let claude_busy_empty = format!("{RULE}\n❯ \n{RULE}\n  esc to interrupt");
    let claude_idle_draft = fixture("claude-send-anyway-before.txt");
    let claude_busy_draft = format!("{RULE}\n❯ draftb\n{RULE}\n  esc to interrupt");
    let agy_idle_empty = format!("{RULE}\n> \n{RULE}\n  auto · Gemini Neon · medium");
    let agy_busy_empty = format!("⣟ Generating...\n{RULE}\n> \n{RULE}\nesc to cancel  auto · Gemini Neon · medium");

    let cases: [(&str, &str, Option<&str>, String, bool); 12] = [
        ("claude idle draft", "claude", Some("idle"), claude_idle_draft, true),
        ("claude idle empty", "claude", Some("idle"), claude_idle_empty, false),
        ("claude busy draft", "claude", Some("working"), claude_busy_draft, true),
        ("claude busy empty", "claude", Some("working"), claude_busy_empty, false),
        ("codex idle draft", "codex", Some("idle"), fixture("codex-idle-draft.txt"), true),
        ("codex idle empty", "codex", Some("idle"), fixture("codex-idle-empty.txt"), false),
        ("codex busy draft", "codex", Some("working"), fixture("codex-busy-draft.txt"), true),
        ("codex busy empty", "codex", Some("working"), fixture("codex-busy-empty.txt"), false),
        ("agy idle draft", "agy", Some("idle"), fixture("agy-idle-draft.txt"), true),
        ("agy idle empty", "agy", Some("idle"), agy_idle_empty, false),
        ("agy busy draft", "agy", Some("working"), fixture("agy-busy-draft.txt"), true),
        ("agy busy empty", "agy", Some("working"), agy_busy_empty, false),
    ];

    for (label, agent, status, screen, expect_block) in cases {
        let mut h = Harness::new(&rt, agent, status, &screen);
        if expect_block {
            assert_draft_blocked(&mut h, label);
        } else {
            assert_allowed(&mut h, label);
        }
    }
}

#[test]
fn menu_popup_rejected_as_agent_blocked() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let menu = "› 1. Yes, allow once\n  2. No, cancel\n  ↑↓ choose · enter select";
    let mut h = Harness::new(&rt, "codex", Some("idle"), menu);
    let res = h.send_immediate("p1", "hello", false);
    assert!(
        matches!(&res, Err(PendingQueueError::Composer(e)) if e.code() == Some("agent_blocked")),
        "expected agent_blocked, got {res:?}"
    );
    assert_eq!(h.herdr.send_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn status_unknown_still_blocks_draft_and_allows_empty() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut h_draft = Harness::new(&rt, "codex", Some("unknown"), &fixture("codex-idle-draft.txt"));
    assert_draft_blocked(&mut h_draft, "codex status_unknown with draft");
    let mut h_empty = Harness::new(&rt, "codex", Some("unknown"), &fixture("codex-idle-empty.txt"));
    assert_allowed(&mut h_empty, "codex status_unknown with empty");
}

#[test]
fn read_failure_fails_open_without_blocking() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut h = Harness::new(&rt, "codex", Some("idle"), &fixture("codex-idle-empty.txt"));
    *h.herdr.fail_read.lock().unwrap() = true;
    let res = h.send_direct("p1", "hello");
    assert!(
        !matches!(res, Err(ComposerError::InputDraft(_))),
        "read failure must not falsely reject as InputDraft: {res:?}"
    );
}

#[test]
fn queued_dequeue_blocks_draft_and_allows_after_clear_all_three_engines() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let cases = [
        (
            "claude",
            fixture("claude-send-anyway-before.txt"),
            format!("{RULE}\n❯ \n{RULE}\n  ⏸ manual mode on\n"),
        ),
        (
            "codex",
            fixture("codex-idle-draft.txt"),
            fixture("codex-idle-empty.txt"),
        ),
        (
            "agy",
            fixture("agy-idle-draft.txt"),
            format!("{RULE}\n> \n{RULE}\n  auto · Gemini Neon · medium\n"),
        ),
    ];

    for (agent, draft_screen, empty_screen) in cases {
        let mut h = Harness::new(&rt, agent, Some("idle"), &draft_screen);
        let res = if agent == "claude" {
            h.queued_free_claude_box("p1")
        } else {
            h.queued_free_agent_input("p1", agent)
        };
        match &res {
            Err(PendingQueueError::Composer(ComposerError::InputDraft(d))) => {
                assert!(d.draft.is_none(), "{agent}: queued InputDraft.draft must be None");
            }
            other => panic!("{agent}: expected InputDraft on queued dequeue, got {other:?}"),
        }
        assert_eq!(h.herdr.send_calls.load(Ordering::SeqCst), 0, "{agent}: zero sends");
        assert_eq!(h.herdr.keys_calls.load(Ordering::SeqCst), 0, "{agent}: zero keys");

        *h.herdr.plain_text.lock().unwrap() = empty_screen;
        let ok = if agent == "claude" {
            h.queued_free_claude_box("p1")
        } else {
            h.queued_free_agent_input("p1", agent)
        };
        assert!(ok.is_ok(), "{agent}: expected Ok after clearing draft, got {ok:?}");
    }
}

#[test]
fn other_engines_kimi_pi_unchanged_no_text_guard() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for agent in ["kimi", "pi"] {
        let mut h = Harness::new(&rt, agent, Some("idle"), "› looks like draft");
        let res = h.send_immediate("p1", "hello", false);
        assert!(res.is_ok(), "{agent} should not be blocked by text guard: {res:?}");
    }
}

#[test]
fn claude_send_anyway_single_multiline_and_folded_paste() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let cases = [
        (
            "single-line",
            fixture("claude-send-anyway-before.txt"),
            format!(" Claude Code v2.1.354\n{RULE}\n❯\u{a0}modified\n{RULE}\n  ⏸ manual mode on\n"),
        ),
        (
            "multi-line",
            format!(" Claude Code v2.1.354\n{RULE}\n❯ line one\n  line two\n{RULE}\n  ⏸ manual mode on\n"),
            format!(" Claude Code v2.1.354\n{RULE}\n❯ line one\n  line two changed\n{RULE}\n  ⏸ manual mode on\n"),
        ),
        (
            "folded-paste",
            format!(" Claude Code v2.1.354\n{RULE}\n❯ [Pasted text #1 +12 lines]\n{RULE}\n  ⏸ manual mode on\n"),
            format!(" Claude Code v2.1.354\n{RULE}\n❯ [Pasted text #2 +15 lines]\n{RULE}\n  ⏸ manual mode on\n"),
        ),
    ];

    for (kind, draft_screen, changed_screen) in cases {
        let mut h = Harness::new(&rt, "claude", Some("idle"), &draft_screen);
        assert_draft_blocked(&mut h, &format!("claude {kind} initial"));
        *h.herdr.after_raw_write.lock().unwrap() = Some((Some(draft_screen.replace("drafti", "draftihello").replace("line two", "line twohello").replace("+12 lines]", "+12 lines]hello")), None));
        assert!(
            h.send_immediate("p1", "hello", true).is_ok(),
            "claude {kind}: 1st send_anyway should succeed"
        );
        assert!(
            h.send_immediate("p1", "hello", true).is_err(),
            "claude {kind}: 2nd send_anyway must fail (one-shot)"
        );

        let mut h2 = Harness::new(&rt, "claude", Some("idle"), &draft_screen);
        assert_draft_blocked(&mut h2, &format!("claude {kind} prime changed"));
        *h2.herdr.plain_text.lock().unwrap() = changed_screen;
        let res = h2.send_immediate("p1", "hello", true);
        match &res {
            Err(PendingQueueError::Composer(ComposerError::InputDraft(d))) => {
                assert!(d.draft.is_none(), "claude {kind} changed: draft must be None");
            }
            other => panic!("claude {kind} changed: expected InputDraft, got {other:?}"),
        }
    }
}

#[test]
fn send_anyway_one_success_and_four_rejections() {
    let rt = tokio::runtime::Runtime::new().unwrap();

    // 1. Success (codex draft refused -> send_anyway succeeds once)
    let mut h = Harness::new(&rt, "codex", Some("idle"), &fixture("codex-idle-draft.txt"));
    assert_draft_blocked(&mut h, "prime codex cache");
    *h.herdr.after_raw_write.lock().unwrap() = Some((Some(fixture("codex-idle-draft.txt").replace("drafti", "draftihello")), None));
    assert!(h.send_immediate("p1", "hello", true).is_ok(), "1st send_anyway should succeed");

    // 2. Rejection: 2nd click (one-shot consumed)
    assert!(h.send_immediate("p1", "hello", true).is_err(), "2nd send_anyway must reject");

    // 3. Rejection: draft text changed
    let mut h_changed = Harness::new(&rt, "codex", Some("idle"), &fixture("codex-idle-draft.txt"));
    assert_draft_blocked(&mut h_changed, "prime draft changed");
    *h_changed.herdr.plain_text.lock().unwrap() =
        fixture("codex-idle-draft.txt").replace("drafti", "different-draft");
    let res_changed = h_changed.send_immediate("p1", "hello", true);
    assert!(
        matches!(res_changed, Err(PendingQueueError::Composer(ComposerError::InputDraft(ref d))) if d.draft.is_none()),
        "draft changed must reject with draft=None: {res_changed:?}"
    );

    // 4. Rejection: terminal changed (p1 refused, p2 sent)
    let mut h_term = Harness::new(&rt, "codex", Some("idle"), &fixture("codex-idle-draft.txt"));
    assert_draft_blocked(&mut h_term, "prime terminal changed");
    assert!(h_term.send_immediate("p2", "hello", true).is_err(), "terminal changed must reject");

    // 5. Rejection: > 2 minutes TTL expired
    let mut h_exp = Harness::new(&rt, "codex", Some("idle"), &fixture("codex-idle-draft.txt"));
    assert_draft_blocked(&mut h_exp, "prime ttl");
    h_exp.clock.advance(120_001);
    assert!(h_exp.send_immediate("p1", "hello", true).is_err(), "expired >2m TTL must reject");
}

#[test]
fn i669_3_claude_rewind_dialog_blocks_and_fallthrough() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let rewind = "header\n▔▔▔▔▔▔▔▔\nRewind\n\n1. Turn one\n\nEsc to cancel";
    let mut h = Harness::new(&rt, "claude", Some("idle"), rewind);
    assert!(matches!(h.queued_free_claude_box("p1"), Err(PendingQueueError::Composer(e)) if e.code() == Some("rewind_dialog_open")));
    assert_eq!((h.herdr.keys_calls.load(Ordering::SeqCst), h.herdr.send_calls.load(Ordering::SeqCst)), (0, 0));
    let mut h_box = Harness::new(&rt, "claude", Some("idle"), &format!("{rewind}\n{RULE}\n❯ draftb\n{RULE}"));
    assert!(matches!(h_box.queued_free_claude_box("p1"), Err(PendingQueueError::Composer(ComposerError::InputDraft(_)))));
    let mut h_codex = Harness::new(&rt, "codex", Some("idle"), rewind);
    assert!(!matches!(h_codex.queued_free_agent_input("p1", "codex"), Err(PendingQueueError::Composer(e)) if e.code() == Some("rewind_dialog_open")));
}

#[test]
fn i669_4_free_agent_input_skips_duplicate_check_draft_text_for_reads_typed_draft() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut h = Harness::new(&rt, "codex", Some("idle"), &fixture("codex-idle-empty.txt"));
    assert!(h.queued_free_agent_input("p1", "codex").is_ok());
    assert_eq!(h.herdr.read_calls.load(Ordering::SeqCst), 3);
    let mut h_agy = Harness::new(&rt, "agy", Some("idle"), &fixture("agy-idle-draft.txt"));
    assert!(matches!(h_agy.queued_free_agent_input("p1", "agy"), Err(PendingQueueError::Composer(ComposerError::InputDraft(_)))));
    assert_eq!(h_agy.herdr.read_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn c2110_i669_1_send_anyway_direct_write_and_guards() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let folded = format!(" Claude Code v2.1.354\n{RULE}\n❯ [Pasted text #1 +11 lines]\n{RULE}\n  ⏸ manual mode on\n");
    let folded_after = format!(" Claude Code v2.1.354\n{RULE}\n❯ [Pasted text #1 +11 lines]hello\n{RULE}\n  ⏸ manual mode on\n");
    let empty = format!(" Claude Code v2.1.354\n{RULE}\n❯ \n{RULE}\n  ⏸ manual mode on\n");
    let menu = "❯ 1. Yes, allow once\n  2. No, cancel\n  ↑↓ choose · enter select".to_owned();
    let rewind = "header\n▔▔▔▔▔▔▔▔\nRewind\n\n1. Turn one\n\nEsc to cancel".to_owned();
    let mut h_ord = Harness::new(&rt, "claude", Some("idle"), &empty);
    assert!(h_ord.send_immediate("p1", "hello", false).is_ok());
    assert_eq!((h_ord.herdr.terminal_send_calls.load(Ordering::SeqCst), h_ord.herdr.raw_write_calls.load(Ordering::SeqCst)), (1, 0));
    let mut h = Harness::new(&rt, "claude", Some("idle"), &folded);
    assert_draft_blocked(&mut h, "c2110 folded");
    *h.herdr.after_raw_write.lock().unwrap() = Some((Some(folded_after), None));
    assert!(h.send_immediate("p1", "hello", true).is_ok());
    assert_eq!((h.herdr.terminal_send_calls.load(Ordering::SeqCst), h.herdr.raw_write_calls.load(Ordering::SeqCst), h.herdr.keys_calls.load(Ordering::SeqCst)), (0, 1, 1));
    assert_eq!(h.herdr.last_raw_text.lock().unwrap().as_deref(), Some("\x1b[200~hello\x1b[201~"));
    for chg in [format!(" Claude Code v2.1.354\n{RULE}\n❯ [Pasted text #2 +11 lines]\n{RULE}\n  ⏸ manual mode on\n"), format!(" Claude Code v2.1.354\n{RULE}\n❯ [Pasted text #1 +12 lines]\n{RULE}\n  ⏸ manual mode on\n")] {
        let mut hc = Harness::new(&rt, "claude", Some("idle"), &folded);
        assert_draft_blocked(&mut hc, "chg");
        *hc.herdr.plain_text.lock().unwrap() = chg;
        assert!(matches!(hc.send_immediate("p1", "hello", true), Err(PendingQueueError::Composer(ComposerError::InputDraft(_)))));
        assert_eq!((hc.herdr.raw_write_calls.load(Ordering::SeqCst), hc.herdr.keys_calls.load(Ordering::SeqCst), hc.herdr.terminal_send_calls.load(Ordering::SeqCst)), (0, 0, 0));
    }
    for (lbl, np, na, code) in [("pre-rw", Some(rewind.clone()), None, "rewind_dialog_open"), ("pre-menu", Some(menu.clone()), None, "agent_blocked"), ("pre-tgt", None, Some("codex".to_owned()), "agent_blocked")] {
        let mut hp = Harness::new(&rt, "claude", Some("idle"), &folded);
        assert_draft_blocked(&mut hp, lbl);
        if let Some(p) = np { *hp.herdr.plain_text.lock().unwrap() = p; }
        if let Some(a) = na { *hp.herdr.agent.lock().unwrap() = a; }
        assert!(matches!(hp.send_immediate("p1", "hello", true), Err(PendingQueueError::Composer(e)) if e.code() == Some(code)), "{lbl}");
        assert_eq!((hp.herdr.raw_write_calls.load(Ordering::SeqCst), hp.herdr.keys_calls.load(Ordering::SeqCst), hp.herdr.terminal_send_calls.load(Ordering::SeqCst)), (0, 0, 0));
    }
    for (lbl, np, na) in [("post-rw", Some(rewind), None), ("post-menu", Some(menu), None), ("post-tgt", None, Some("codex".to_owned()))] {
        let mut hp = Harness::new(&rt, "claude", Some("idle"), &folded);
        assert_draft_blocked(&mut hp, lbl);
        *hp.herdr.after_raw_write.lock().unwrap() = Some((np, na));
        let msg = format!("{:?}", hp.send_immediate("p1", "hello", true));
        assert!(msg.contains("pasted_not_sent") && msg.contains("留言已贴进输入框但没发送"), "{lbl}: {msg}");
        assert_eq!((hp.herdr.raw_write_calls.load(Ordering::SeqCst), hp.herdr.keys_calls.load(Ordering::SeqCst), hp.herdr.terminal_send_calls.load(Ordering::SeqCst)), (1, 0, 0));
    }
}
#[test]
fn c2111_c2112_real_rewind_multiline_paste_and_read_errors() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let list1 = " ▐▛███▛█   Claude Code v2.1.354\n▝▜██████▀  Haiku 4.5 · Claude Pro\n ▝▝   ▝▝   ~/tmp/codinghub-test/s217-rw-yce8h7/proj\n\n\n❯ Reply with ONLY the word ALPHA1\n\n● ALPHA1\n\n✻ Brewed for 5s · done 4:54 PM\n\n❯ Reply with ONLY the word BETA2\n\n● BETA2\n\n✻ Cogitated for 1s · done 4:54 PM\n\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n  Rewind\n\n  Restore the code and/or conversation to the point before…\n\n    Reply with ONLY the word ALPHA1\n    No code changes\n\n    Reply with ONLY the word BETA2\n    No code changes\n\n  ❯ (current)\n\n\n\n  ↑/↓ to navigate · enter to continue · esc to cancel";
    let mut hr = Harness::new(&rt, "claude", Some("idle"), list1);
    assert!(matches!(hr.send_immediate("p1", "hello", false), Err(PendingQueueError::Composer(e)) if e.code() == Some("rewind_dialog_open")));
    assert_eq!((hr.herdr.raw_write_calls.load(Ordering::SeqCst), hr.herdr.keys_calls.load(Ordering::SeqCst), hr.herdr.terminal_send_calls.load(Ordering::SeqCst)), (0, 0, 0));
    let draft = format!(" Claude Code v2.1.354\n{RULE}\n❯ draft\n{RULE}\n  ⏸ manual mode on\n");
    let mut hm = Harness::new(&rt, "claude", Some("idle"), &draft);
    assert_draft_blocked(&mut hm, "c2112 multi");
    let msg = "line one\nline two\nline three";
    *hm.herdr.after_raw_write.lock().unwrap() = Some((Some(format!(" Claude Code v2.1.354\n{RULE}\n❯ draftline one\n  line two\n  line three\n{RULE}\n  ⏸ manual mode on\n")), None));
    assert!(hm.send_immediate_with_payload("p1", msg, &msg.replace('\n', "\r"), true).is_ok());
    assert_eq!((hm.herdr.raw_write_calls.load(Ordering::SeqCst), hm.herdr.terminal_send_calls.load(Ordering::SeqCst), hm.herdr.keys_calls.load(Ordering::SeqCst)), (1, 0, 1));
    assert_eq!(hm.herdr.last_raw_text.lock().unwrap().as_deref(), Some("\x1b[200~line one\nline two\nline three\x1b[201~"));
    let mut h_pre = Harness::new(&rt, "claude", Some("idle"), &draft);
    assert_draft_blocked(&mut h_pre, "pre-read");
    *h_pre.herdr.fail_read.lock().unwrap() = true;
    assert!(h_pre.send_immediate("p1", "hello", true).is_err());
    assert_eq!((h_pre.herdr.raw_write_calls.load(Ordering::SeqCst), h_pre.herdr.keys_calls.load(Ordering::SeqCst), h_pre.herdr.terminal_send_calls.load(Ordering::SeqCst)), (0, 0, 0));
    let mut h_post = Harness::new(&rt, "claude", Some("idle"), &draft);
    assert_draft_blocked(&mut h_post, "post-read");
    *h_post.herdr.fail_read_after_raw_write.lock().unwrap() = true;
    let em = format!("{:?}", h_post.send_immediate("p1", "hello", true));
    assert!(em.contains("pasted_not_sent") && em.contains("留言已贴进输入框但没发送"), "{em}");
    assert_eq!((h_post.herdr.raw_write_calls.load(Ordering::SeqCst), h_post.herdr.keys_calls.load(Ordering::SeqCst), h_post.herdr.terminal_send_calls.load(Ordering::SeqCst)), (1, 0, 0));
}
#[test]
fn c2116_strict_guard_8neg_positives_poll_and_single_paste() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let cl_d = format!(" Claude Code v2.1.354\n{RULE}\n❯ draft\n{RULE}\n  ⏸ manual mode on\n");
    let cl_m = format!(" Claude Code v2.1.354\n{RULE}\n❯ [Pasted text #1 +5 lines]\n{RULE}\n  ⏸ manual mode on\n");
    let cx_d = fixture("codex-idle-draft.txt");
    let ag_d = fixture("agy-idle-draft.txt");
    let negs = [
        ("cl-trust", "claude", cl_d.clone(), "Do you trust the files in this folder?\n  1. Yes, proceed\n  2. No, exit\n".to_owned()),
        ("cl-model", "claude", cl_d.clone(), format!("{RULE}\nSelect model\n❯ 1. Default\n  2. Sonnet\n  Enter to set as default\n")),
        ("ag-trust", "agy", ag_d.clone(), "Trust this workspace?\n  1. Yes\n  2. No\n".to_owned()),
        ("cx-pager", "codex", cx_d.clone(), "Browsing transcript · q to quit\n  line 1\n  line 2\n".to_owned()),
    ];
    for (lbl, ag, before, bad) in negs {
        let mut hp = Harness::new(&rt, ag, Some("idle"), &before);
        assert_draft_blocked(&mut hp, lbl);
        *hp.herdr.plain_text.lock().unwrap() = bad.clone();
        assert!(hp.send_immediate("p1", "hi", true).is_err(), "pre-{lbl}");
        assert_eq!((hp.herdr.raw_write_calls.load(Ordering::SeqCst), hp.herdr.keys_calls.load(Ordering::SeqCst)), (0, 0), "pre-{lbl}");
        let mut hq = Harness::new(&rt, ag, Some("idle"), &before);
        assert_draft_blocked(&mut hq, lbl);
        *hq.herdr.after_raw_write.lock().unwrap() = Some((Some(bad), None));
        let em = format!("{:?}", hq.send_immediate("p1", "hi", true));
        assert!(em.contains("pasted_not_sent") && hq.herdr.keys_calls.load(Ordering::SeqCst) == 0, "post-{lbl}: {em}");
    }
    let cx_f = fixture("codex-idle-draft.txt").replace("drafti", "[Pasted Content 120 chars]");
    let ag_f = fixture("agy-idle-draft.txt").replace("drafti", "[Pasted text #1 +5 lines]");
    let cl_e = format!(" Claude Code v2.1.354\n{RULE}\n❯ \n{RULE}\n  ⏸ manual mode on\n");
    let cx_e = fixture("codex-idle-draft.txt").replace("drafti", "");
    let ag_e = fixture("agy-idle-draft.txt").replace("drafti", "");
    for (lbl, ag, before, cleared, after) in [
        ("cl-fold", "claude", cl_m, None, format!(" Claude Code v2.1.354\n{RULE}\n❯ [Pasted text #1 +5 lines]hi\n{RULE}\n  ⏸ manual mode on\n")),
        ("cx-fold", "codex", cx_f.clone(), None, cx_f.replace("chars]", "chars]hi")),
        ("ag-fold", "agy", ag_f.clone(), None, ag_f.replace("lines]", "lines]hi")),
        ("cl-short", "claude", cl_d.clone(), None, format!(" Claude Code v2.1.354\n{RULE}\n❯ drafthi\n{RULE}\n  ⏸ manual mode on\n")),
        ("cx-short", "codex", cx_d.clone(), None, cx_d.replace("drafti", "draftihi")),
        ("ag-short", "agy", ag_d.clone(), None, ag_d.replace("drafti", "draftihi")),
        ("cl-empty", "claude", cl_d.clone(), Some(cl_e), format!(" Claude Code v2.1.354\n{RULE}\n❯ hi\n{RULE}\n  ⏸ manual mode on\n")),
        ("cx-empty", "codex", cx_d, Some(cx_e), fixture("codex-idle-draft.txt").replace("drafti", "hi")),
        ("ag-empty", "agy", ag_d, Some(ag_e), fixture("agy-idle-draft.txt").replace("drafti", "hi")),
    ] {
        let mut h = Harness::new(&rt, ag, Some("idle"), &before);
        assert_draft_blocked(&mut h, lbl);
        if let Some(e) = cleared { *h.herdr.plain_text.lock().unwrap() = e; }
        *h.herdr.after_raw_write.lock().unwrap() = Some((Some(after), None));
        assert!(h.send_immediate("p1", "hi", true).is_ok() && h.herdr.keys_calls.load(Ordering::SeqCst) == 1, "{lbl}");
    }
    let mut hp = Harness::new(&rt, "claude", Some("idle"), &cl_d);
    assert_draft_blocked(&mut hp, "poll");
    let cl_after = format!(" Claude Code v2.1.354\n{RULE}\n❯ drafthi\n{RULE}\n  ⏸ manual mode on\n");
    hp.herdr.read_queue.lock().unwrap().extend([cl_d.clone(), cl_d.clone(), cl_d.clone(), cl_after.clone()]);
    assert!(hp.send_immediate("p1", "hi", true).is_ok());
    assert_eq!(hp.herdr.last_raw_text.lock().unwrap().as_deref(), Some("\x1b[200~hi\x1b[201~"));
    assert_eq!(hp.herdr.keys_calls.load(Ordering::SeqCst), 1);
}
#[test]
fn i680_unsafe_placeholder_and_strict_needle_len() {
    let (rt, ag_d, msg) = (tokio::runtime::Runtime::new().unwrap(), fixture("agy-idle-draft.txt"), "相同前缀草稿内容在这里并续写");
    let (mut ha, mut hs) = (Harness::new(&rt, "agy", Some("idle"), &ag_d), Harness::new(&rt, "claude", Some("idle"), &format!("{RULE}\n❯ 相同前缀草稿内容在这里\n{RULE}\n  ⏸ manual mode on\n")));
    assert_draft_blocked(&mut ha, "i680-agy"); assert_draft_blocked(&mut hs, "i680-same");
    *ha.herdr.after_raw_write.lock().unwrap() = Some((Some(format!("{RULE}\n> no editor configured and no fallback editor found, set $editor or configure in /settings\n{RULE}\n  auto\n")), None));
    *hs.herdr.after_raw_write.lock().unwrap() = Some((Some(format!("{RULE}\n❯ 相同前缀草稿内容在这里x\n{RULE}\n  ⏸ manual mode on\n")), None));
    assert!(format!("{:?}", ha.send_immediate("p1", "hello", true)).contains("pasted_not_sent") && ha.herdr.keys_calls.load(Ordering::SeqCst) == 0);
    assert!(format!("{:?}", hs.send_immediate("p1", msg, true)).contains("pasted_not_sent") && hs.herdr.keys_calls.load(Ordering::SeqCst) == 0);
}
