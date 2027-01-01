#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use ovis_approvals_hub::{ApprovalDecision, ApprovalRequest};
use ovis_codex_session_store::CodexThreadRecord;
use ovis_conv_aux::error::Result as ConvAuxResult;
use ovis_conv_aux::pane_model::{
    ModelChangeTarget, ModelControl, PaneModelChoice, PaneModelSelection, PaneModelState,
    PaneModelVia,
};
use ovis_core_connections::connections::ClientRole;
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_session_core::adapters::{encode_codex_approval_answer, evaluate_codex_approval_card};
use ovis_session_core::http_routes::HttpRequest;
use ovis_session_core::seen::SeenFinish;
use ovis_session_core::session_core::{SessionCore, SessionCoreDeps};
use ovis_session_core::traits::{
    BoxFuture, BrowserHost, BrowserInputOutcome, BrowserTakeOutcome, ClientId, ClientMeta,
    ClientSink, ConversationHost, EXCLUDED_ENGINES, FapCursor, FapEventsHost, HerdrEventStream,
    HerdrTransport, OutboundFrame, ProcessProbe, PtyAttachOpts, PtyStreamHandle, RETAINED_ENGINES,
    RealSessionFs, STRICT_HERDR_METHODS, SendOutcome, SessionClock, SessionCoreConfig,
    is_retained_engine, is_strict_herdr_method, unsupported_herdr_method_error,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// Real multi-agent dialog fixtures from `ref-ovisd-r6-deep-replay.mjs`
// ---------------------------------------------------------------------------

const DIALOG_CLAUDE: &str = "\
Bash command

  curl -I https://example.com
  Fetch HTTP headers.

This command requires approval

Do you want to proceed?
❯ 1. Yes
  2. Yes, and don’t ask again for: curl *
  3. No

Esc to cancel · Tab to amend · ctrl+e to explain";

const DIALOG_CODEX: &str = "\
Would you like to run the following command?
$ git status
› 1. Yes, proceed (y)
  2. Yes, and don't ask again for commands that start with `git status` (p)
  3. No, and tell Codex what to do differently (esc)
Press enter to confirm or esc to cancel";

const DIALOG_PI: &str = "\
────────────────────────
 Delete branch?
 This cannot be undone. (5s)

 → Yes
   No

 ↑↓ navigate  enter select  escape/ctrl+c cancel";

const DIALOG_OMP: &str = "\
╭─ Allow tool: bash ─────────────────────────────────────────╮
│ Command: ls -la .                                          │
│ ❯ Approve                                                  │
│   Approve bash for this session                            │
│   Deny                                                     │
├────────────────────────────────────────────────────────────┤
│ ↑/↓ choose · ⏎ select · Ctrl+⏎/Ctrl+Q approve · ⎋ deny     │
╰────────────────────────────────────────────────────────────╯";

const CLAUDE_REWIND_SCREEN: &str = "\
▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔
Rewind

Restore the code and/or conversation to the point before...

❯ 1. Restore code and conversation
  2. Restore conversation only
  3. Never mind

Enter to continue · Esc to exit";

const CLAUDE_IDLE_SCREEN: &str = "\
────────────────────────
❯ 
────────────────────────";

// ---------------------------------------------------------------------------
// Deterministic Fake Herdr + Clock + Sink + Browser + FAP + ModelControl
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct MockPane {
    id: String,
    agent: Option<String>,
    status: String,
    screen: String,
    argv: Vec<String>,
}

struct MockHerdrState {
    panes: Vec<MockPane>,
    rpc_calls: Vec<(String, Value)>,
    sent_texts: Vec<(String, String)>,
    sent_keys: Vec<(String, Vec<String>)>,
}

struct MockHerdr {
    state: Mutex<MockHerdrState>,
}

impl MockHerdr {
    fn new(panes: Vec<MockPane>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MockHerdrState {
                panes,
                rpc_calls: Vec::new(),
                sent_texts: Vec::new(),
                sent_keys: Vec::new(),
            }),
        })
    }

    fn set_status(&self, pane_id: &str, status: &str) {
        let mut g = self.state.lock().unwrap();
        if let Some(p) = g.panes.iter_mut().find(|p| p.id == pane_id) {
            p.status = status.to_owned();
        }
    }

    fn set_screen(&self, pane_id: &str, screen: &str) {
        let mut g = self.state.lock().unwrap();
        if let Some(p) = g.panes.iter_mut().find(|p| p.id == pane_id) {
            p.screen = screen.to_owned();
        }
    }

    fn rename_pane(&self, from: &str, to: &str) {
        let mut g = self.state.lock().unwrap();
        if let Some(p) = g.panes.iter_mut().find(|p| p.id == from) {
            p.id = to.to_owned();
        }
    }

    fn remove_pane(&self, pane_id: &str) {
        let mut g = self.state.lock().unwrap();
        g.panes.retain(|p| p.id != pane_id);
    }

    fn sent_texts(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().sent_texts.clone()
    }

    fn sent_keys(&self) -> Vec<(String, Vec<String>)> {
        self.state.lock().unwrap().sent_keys.clone()
    }

    fn rpc_methods(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .rpc_calls
            .iter()
            .map(|(m, _)| m.clone())
            .collect()
    }
}

impl HerdrTransport for MockHerdr {
    fn call(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        if !is_strict_herdr_method(method) {
            return Box::pin(std::future::ready(Err(unsupported_herdr_method_error(
                method,
            ))));
        }
        let mut g = self.state.lock().unwrap();
        g.rpc_calls.push((method.to_owned(), params.clone()));
        let res = match method {
            "terminal.list" => {
                let terminals: Vec<Value> = g
                    .panes
                    .iter()
                    .map(|p| {
                        let fg_name = p.argv.first().cloned().unwrap_or_else(|| "sh".to_owned());
                        let mut obj = json!({
                            "address": p.id,
                            "cwd": "/workspace",
                            "state": "live",
                            "argv": p.argv,
                            "cols": 80,
                            "rows": 24,
                            "foreground": {
                                "pid": 1001,
                                "name": fg_name,
                                "argv": p.argv,
                                "cwd": "/workspace",
                            },
                        });
                        if let Some(agent) = &p.agent {
                            obj["status"] = json!({
                                "state": p.status,
                                "app": agent,
                            });
                        }
                        obj
                    })
                    .collect();
                Ok(json!({ "terminals": terminals }))
            }
            "doc.get" => Ok(json!({ "value": Value::Null })),
            "terminal.info" => {
                let id = params.get("terminal").and_then(Value::as_str).unwrap_or("");
                if let Some(p) = g.panes.iter().find(|p| p.id == id) {
                    let fg_name = p.argv.first().cloned().unwrap_or_else(|| "sh".to_owned());
                    Ok(json!({
                        "terminal": p.id,
                        "shell_pid": 1000,
                        "foreground_pid": 1001,
                        "foreground_argv": p.argv,
                        "processes": [{
                            "pid": 1001,
                            "ppid": 1000,
                            "name": fg_name,
                            "argv": p.argv,
                            "cwd": "/workspace",
                        }],
                    }))
                } else {
                    Err(anyhow::anyhow!("pane {id} not found"))
                }
            }
            "terminal.read" => {
                let id = params.get("terminal").and_then(Value::as_str).unwrap_or("");
                if let Some(p) = g.panes.iter().find(|p| p.id == id) {
                    Ok(json!({ "text": p.screen }))
                } else {
                    Err(anyhow::anyhow!("pane {id} not found"))
                }
            }
            "terminal.send" => {
                let id = params
                    .get("terminal")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                g.sent_texts.push((id, text));
                Ok(json!({ "ok": true }))
            }
            "terminal.keys" => {
                let id = params
                    .get("terminal")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let keys: Vec<String> = params
                    .get("keys")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                g.sent_keys.push((id, keys));
                Ok(json!({ "ok": true }))
            }
            _ => Ok(json!({ "ok": true })),
        };
        Box::pin(std::future::ready(res))
    }

    fn socket_path(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/tmp/mock-herdr.sock"))
    }

    fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
        let (_tx, rx) = mpsc::channel(8);
        Box::pin(std::future::ready(Ok(HerdrEventStream { rx })))
    }

    fn attach_pane(
        &self,
        _pane_id: &str,
        _opts: PtyAttachOpts,
    ) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
        let (_out_tx, output_rx) = mpsc::channel(8);
        let (input_tx, _in_rx) = mpsc::channel(8);
        Box::pin(std::future::ready(Ok(PtyStreamHandle {
            output_rx,
            input_tx,
        })))
    }
}

struct FakeClock {
    now: AtomicU64,
}

impl FakeClock {
    fn new(start: u64) -> Arc<Self> {
        Arc::new(Self {
            now: AtomicU64::new(start),
        })
    }
}

impl SessionClock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }

    fn elapsed_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }

    fn sleep_ms(&self, ms: u64) -> BoxFuture<'_, ()> {
        self.now.fetch_add(ms, Ordering::SeqCst);
        Box::pin(std::future::ready(()))
    }
}

struct MockSink {
    frames: Mutex<Vec<Value>>,
}

impl MockSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            frames: Mutex::new(Vec::new()),
        })
    }

    fn frames(&self) -> Vec<Value> {
        self.frames.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.frames.lock().unwrap().clear();
    }
}

impl ClientSink for MockSink {
    fn try_send(&self, frame: OutboundFrame) -> SendOutcome {
        if let OutboundFrame::Text(t) = frame
            && let Ok(v) = serde_json::from_str::<Value>(&t)
        {
            self.frames.lock().unwrap().push(v);
        }
        SendOutcome::Sent
    }

    fn buffered_bytes(&self) -> usize {
        0
    }

    fn close(&self, _code: u16, _reason: &str) {}
}

struct MockBrowserHost {
    holder: Mutex<Option<ClientId>>,
}

impl MockBrowserHost {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            holder: Mutex::new(None),
        })
    }
}

impl BrowserHost for MockBrowserHost {
    fn take(&self, _tab: &str, holder: ClientId) -> BoxFuture<'_, BrowserTakeOutcome> {
        let mut g = self.holder.lock().unwrap();
        let outcome = if g.is_none() || *g == Some(holder) {
            *g = Some(holder);
            BrowserTakeOutcome::Taken
        } else {
            BrowserTakeOutcome::Busy
        };
        Box::pin(std::future::ready(outcome))
    }

    fn give(&self, _tab: &str, holder: ClientId) -> BoxFuture<'_, ()> {
        let mut g = self.holder.lock().unwrap();
        if *g == Some(holder) {
            *g = None;
        }
        Box::pin(std::future::ready(()))
    }

    fn leave(&self, holder: ClientId) {
        let mut g = self.holder.lock().unwrap();
        if *g == Some(holder) {
            *g = None;
        }
    }

    fn input(
        &self,
        _tab: &str,
        holder: ClientId,
        _input: Value,
    ) -> BoxFuture<'_, anyhow::Result<BrowserInputOutcome>> {
        let g = self.holder.lock().unwrap();
        let res = if *g == Some(holder) {
            Ok(BrowserInputOutcome::Applied {
                copied: Some("copied-text".to_owned()),
            })
        } else {
            Ok(BrowserInputOutcome::NotHeld)
        };
        Box::pin(std::future::ready(res))
    }
}

struct MockFapHost;

impl FapEventsHost for MockFapHost {
    fn subscribe(
        &self,
        device_id: &str,
        _after: Option<FapCursor>,
    ) -> BoxFuture<'_, anyhow::Result<mpsc::Receiver<Value>>> {
        let (tx, rx) = mpsc::channel(4);
        let ev = json!({ "device_id": device_id, "event": "turn_started", "seq": 1 });
        Box::pin(async move {
            let _ = tx.send(ev).await;
            Ok(rx)
        })
    }
}

struct MockClaudeModelControl {
    current: String,
}

impl ModelControl for MockClaudeModelControl {
    fn read(&mut self) -> ConvAuxResult<Option<PaneModelState>> {
        Ok(Some(PaneModelState {
            via: PaneModelVia::Claude,
            models: vec![
                PaneModelChoice {
                    id: "claude-opus-4".to_owned(),
                    label: "Claude Opus 4".to_owned(),
                },
                PaneModelChoice {
                    id: "claude-sonnet-4-5".to_owned(),
                    label: "Claude Sonnet 4.5".to_owned(),
                },
            ],
            efforts: vec![],
            current: PaneModelSelection {
                model: Some(self.current.clone()),
                effort: None,
            },
        }))
    }

    fn change(&mut self, target: &ModelChangeTarget) -> ConvAuxResult<()> {
        if let ModelChangeTarget::Model { model } = target {
            self.current = model.clone();
        }
        Ok(())
    }
}

struct MockConvHost;

impl ConversationHost for MockConvHost {
    fn terminal_model_control(
        &self,
        pane_id: &str,
    ) -> BoxFuture<'_, Option<Box<dyn ModelControl + Send + Sync>>> {
        let matched = pane_id == "pane-claude";
        Box::pin(async move {
            if matched {
                Some(Box::new(MockClaudeModelControl {
                    current: "claude-opus-4".to_owned(),
                }) as Box<dyn ModelControl + Send + Sync>)
            } else {
                None
            }
        })
    }
}

fn http_get(path: &str, query: impl AsRef<str>) -> HttpRequest {
    let q = query.as_ref();
    let pairs = if q.is_empty() {
        Vec::new()
    } else {
        q.split('&')
            .filter_map(|part| {
                let (k, v) = part.split_once('=')?;
                Some((k.to_owned(), v.to_owned()))
            })
            .collect()
    };
    HttpRequest {
        method: "GET".to_owned(),
        path: path.to_owned(),
        query: pairs,
        body: Vec::new(),
        read_only: false,
    }
}

fn http_post_json(path: &str, body: &Value, read_only: bool) -> HttpRequest {
    HttpRequest {
        method: "POST".to_owned(),
        path: path.to_owned(),
        query: Vec::new(),
        body: serde_json::to_vec(body).unwrap(),
        read_only,
    }
}

struct MockProcessProbe(Arc<MockHerdr>);

impl ProcessProbe for MockProcessProbe {
    fn pane_process_info(&self, pane_id: &str) -> Option<PaneProcessInfo> {
        let g = self.0.state.lock().unwrap();
        let pane = g.panes.iter().find(|p| p.id == pane_id)?;
        let fg_name = pane
            .argv
            .first()
            .cloned()
            .unwrap_or_else(|| "sh".to_owned());
        Some(PaneProcessInfo {
            pane_id: pane.id.clone(),
            shell_pid: Some(1000),
            tty: None,
            foreground_process_group_id: Some(1001),
            foreground_processes: vec![PaneProcessInfoProcess {
                name: fg_name.clone(),
                pid: 1001,
                argv: Some(pane.argv.clone()),
                argv0: Some(fg_name),
                cmdline: Some(pane.argv.join(" ")),
                cwd: Some("/workspace".to_owned()),
            }],
        })
    }
}

fn build_core(
    herdr: Arc<MockHerdr>,
    tmp: &TempDir,
    mut cfg: SessionCoreConfig,
    browser: Option<Arc<dyn BrowserHost>>,
    fap: Option<Arc<dyn FapEventsHost>>,
    conv: Option<Arc<dyn ConversationHost>>,
) -> Arc<SessionCore> {
    cfg.state_dir = tmp.path().join("state");
    cfg.approvals_dir = tmp.path().join("approvals");
    cfg.typed_settle_ms = 0;
    cfg.key_settle_ms = 0;
    cfg.submit_delay_ms = 0;
    SessionCore::new(SessionCoreDeps {
        config: cfg,
        herdr: Arc::clone(&herdr) as Arc<dyn HerdrTransport>,
        clock: FakeClock::new(1_700_000_000_000),
        fs: Arc::new(RealSessionFs),
        probe: Arc::new(MockProcessProbe(herdr)),
        acp: None,
        browser,
        fap_events: fap,
        conversation: conv,
    })
    .expect("SessionCore::new")
}

fn extract_pending_id_for_text(frames: &[Value], text: &str) -> Option<String> {
    for f in frames {
        if f.get("type").and_then(Value::as_str) == Some("submit-result")
            && let Some(p) = f.get("pending")
            && p.get("text").and_then(Value::as_str) == Some(text)
            && let Some(id) = p.get("id").and_then(Value::as_str)
            && !id.is_empty()
        {
            return Some(id.to_owned());
        }
        if f.get("type").and_then(Value::as_str) == Some("pending-input")
            && let Some(arr) = f.get("messages").and_then(Value::as_array)
        {
            for item in arr {
                if item.get("text").and_then(Value::as_str) == Some(text)
                    && let Some(id) = item.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    return Some(id.to_owned());
                }
            }
        }
    }
    None
}

// ===========================================================================
// 1. Multi-Agent Screen Approvals (Claude/Codex/Pi/OMP) + Hook Approval + Stale 409
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t01_approvals_multi_agent_and_hook_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![
        MockPane {
            id: "pane-claude".to_owned(),
            agent: Some("claude".to_owned()),
            status: "waiting".to_owned(),
            screen: DIALOG_CLAUDE.to_owned(),
            argv: vec!["claude".to_owned()],
        },
        MockPane {
            id: "pane-codex".to_owned(),
            agent: Some("codex".to_owned()),
            status: "waiting".to_owned(),
            screen: DIALOG_CODEX.to_owned(),
            argv: vec!["codex".to_owned()],
        },
        MockPane {
            id: "pane-pi".to_owned(),
            agent: Some("pi".to_owned()),
            status: "waiting".to_owned(),
            screen: DIALOG_PI.to_owned(),
            argv: vec!["pi".to_owned()],
        },
        MockPane {
            id: "pane-omp".to_owned(),
            agent: Some("omp".to_owned()),
            status: "waiting".to_owned(),
            screen: DIALOG_OMP.to_owned(),
            argv: vec!["omp".to_owned()],
        },
    ]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        None,
    );

    // Verify all 4 agents detect real dialogs and answer with real terminal.keys.
    for pane_id in ["pane-claude", "pane-codex", "pane-pi", "pane-omp"] {
        let get_req = http_get("/api/pane/prompt", format!("pane_id={pane_id}"));
        let get_reply = core.handle_http(&get_req).await;
        assert_eq!(get_reply.status, StatusCode::OK, "GET prompt for {pane_id}");
        let body: Value = serde_json::from_slice(&get_reply.body).unwrap();
        let prompt = body.get("prompt").expect("prompt object must be present");
        let prompt_id = prompt["id"]
            .as_str()
            .unwrap_or_else(|| panic!("missing prompt.id for {pane_id}: {body}"));
        assert!(!prompt_id.is_empty(), "prompt_id non-empty for {pane_id}");
        let options = prompt["options"].as_array().expect("options array");
        assert!(!options.is_empty(), "options non-empty for {pane_id}");

        let keys_before = herdr.sent_keys().len();
        let ans_req = http_post_json(
            "/api/pane/prompt/answer",
            &json!({
                "pane_id": pane_id,
                "prompt_id": prompt_id,
                "option_index": 0,
            }),
            false,
        );
        let ans_reply = core.handle_http(&ans_req).await;
        assert_eq!(
            ans_reply.status,
            StatusCode::OK,
            "POST prompt answer for {pane_id}: {}",
            String::from_utf8_lossy(&ans_reply.body)
        );
        assert!(
            herdr.sent_keys().len() > keys_before,
            "answering {pane_id} must send keys to terminal.keys"
        );
    }

    // Stale prompt 409: read prompt on pane-claude, then change screen to idle, then answer stale ID.
    let get_req = http_get("/api/pane/prompt", "pane_id=pane-claude");
    let get_reply = core.handle_http(&get_req).await;
    assert_eq!(get_reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&get_reply.body).unwrap();
    let stale_id = body["prompt"]["id"].as_str().unwrap().to_owned();
    herdr.set_screen("pane-claude", CLAUDE_IDLE_SCREEN);
    let keys_before_stale = herdr.sent_keys().len();
    let stale_reply = core
        .handle_http(&http_post_json(
            "/api/pane/prompt/answer",
            &json!({
                "pane_id": "pane-claude",
                "prompt_id": stale_id,
                "option_index": 0,
            }),
            false,
        ))
        .await;
    assert_eq!(
        stale_reply.status,
        StatusCode::CONFLICT,
        "stale prompt must return 409"
    );
    assert_eq!(
        herdr.sent_keys().len(),
        keys_before_stale,
        "stale 409 must send 0 keys"
    );

    // ApprovalHub hook approval end-to-end: callback must actually receive ApprovalDecision::Allow!
    herdr.set_screen("pane-omp", DIALOG_OMP);
    let hook_req = ApprovalRequest {
        command: "ls -la .".to_owned(),
        description: Some("List directory".to_owned()),
        subject: None,
        dialog: None,
        question: None,
        input: None,
    };
    let (hook_id, decision_rx) = core
        .register_approval_hook("pane-omp", "omp", hook_req)
        .await
        .unwrap()
        .expect("hook must be held by ApprovalHub");
    assert!(!hook_id.is_empty());
    assert_eq!(core.held_approvals("pane-omp").await.len(), 1);

    let hook_get = core
        .handle_http(&http_get("/api/pane/prompt", "pane_id=pane-omp"))
        .await;
    assert_eq!(hook_get.status, StatusCode::OK);
    let hook_body: Value = serde_json::from_slice(&hook_get.body).unwrap();
    let hook_prompt_id = hook_body["prompt"]["id"].as_str().unwrap().to_owned();
    assert!(
        hook_prompt_id.contains(&hook_id),
        "held hook approval must bind hook_id into prompt.id: prompt_id={hook_prompt_id}, hook_id={hook_id}"
    );
    let hook_ans = core
        .handle_http(&http_post_json(
            "/api/pane/prompt/answer",
            &json!({
                "pane_id": "pane-omp",
                "prompt_id": hook_prompt_id,
                "option_index": 0,
            }),
            false,
        ))
        .await;
    assert_eq!(hook_ans.status, StatusCode::OK);
    let decision = tokio::time::timeout(Duration::from_secs(2), decision_rx)
        .await
        .expect("hook callback must resolve within 2s")
        .expect("hook channel must not drop");
    assert_eq!(
        decision,
        Some(ApprovalDecision::Allow),
        "hook callback must receive ApprovalDecision::Allow"
    );
    assert!(core.held_approvals("pane-omp").await.is_empty());

    core.stop().await;
}

// ===========================================================================
// 2. Busy Queue & Exact Single Idle Drain (Valid UUID v4, deliveries == 1)
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t02_pending_busy_queue_and_exact_single_idle_drain() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-1".to_owned(),
        agent: Some("claude".to_owned()),
        status: "working".to_owned(),
        screen: CLAUDE_IDLE_SCREEN.to_owned(),
        argv: vec!["claude".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        None,
    );
    let sink = MockSink::new();
    let cid = ClientId(1);
    core.register_client(
        cid,
        ClientMeta {
            connection_id: "conn-1".to_owned(),
            ..ClientMeta::default()
        },
        Arc::clone(&sink) as Arc<dyn ClientSink>,
    );
    core.set_client_attached(cid, "pane-1", true, None).await;

    let cmd_key = "11111111-1111-4111-8111-111111111111";
    core.handle_client_request(
        cid,
        &json!({
            "type": "submit",
            "delivery": "queue",
            "id": 1,
            "pane_id": "pane-1",
            "text": "hello while busy",
            "command_key": cmd_key,
        })
        .to_string(),
    )
    .await;

    // Preconditions: queued (not error), holds_pending == true, 0 writes while busy.
    let frames = sink.frames();
    let submit_res = frames
        .iter()
        .find(|f| f.get("type").and_then(Value::as_str) == Some("submit-result"))
        .expect("submit-result frame must be emitted");
    assert_eq!(
        submit_res.get("ok").and_then(Value::as_bool),
        Some(true),
        "submit while busy must succeed as queued: {submit_res}"
    );
    assert!(
        core.holds_pending("pane-1").await,
        "precondition: pane-1 must hold pending message while working"
    );
    assert_eq!(
        herdr.sent_texts().len(),
        0,
        "precondition: 0 terminal writes while busy"
    );

    // Transition to idle and drain.
    herdr.set_status("pane-1", "idle");
    core.tick_once().await;

    let sent = herdr.sent_texts();
    assert_eq!(
        sent.len(),
        1,
        "postcondition: exact deliveries == 1 (never <= 1): {sent:?}"
    );
    assert_eq!(sent[0].0, "pane-1");
    assert!(
        sent[0].1.contains("hello while busy"),
        "delivered text must contain submitted payload: {:?}",
        sent[0].1
    );
    assert!(
        !core.holds_pending("pane-1").await,
        "postcondition: pending queue drained"
    );

    core.stop().await;
}

// ===========================================================================
// 3. Dedup Same Valid UUID v4 command_key -> Exact deliveries == 1
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t03_pending_dedup_same_uuid_v4_command_key() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-1".to_owned(),
        agent: Some("claude".to_owned()),
        status: "working".to_owned(),
        screen: CLAUDE_IDLE_SCREEN.to_owned(),
        argv: vec!["claude".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        None,
    );
    let sink = MockSink::new();
    let cid = ClientId(2);
    core.register_client(
        cid,
        ClientMeta {
            connection_id: "conn-2".to_owned(),
            ..ClientMeta::default()
        },
        Arc::clone(&sink) as Arc<dyn ClientSink>,
    );
    core.set_client_attached(cid, "pane-1", true, None).await;

    let dup_key = "22222222-2222-4222-8222-222222222222";
    for req_id in [10, 11] {
        core.handle_client_request(
            cid,
            &json!({
                "type": "submit",
                "delivery": "queue",
                "id": req_id,
                "pane_id": "pane-1",
                "text": "dedup payload",
                "command_key": dup_key,
            })
            .to_string(),
        )
        .await;
    }

    assert!(core.holds_pending("pane-1").await);
    assert_eq!(herdr.sent_texts().len(), 0);

    herdr.set_status("pane-1", "idle");
    core.tick_once().await;

    let sent = herdr.sent_texts();
    assert_eq!(
        sent.len(),
        1,
        "duplicate UUID v4 command_key must deliver exactly once: {sent:?}"
    );
    assert!(sent[0].1.contains("dedup payload"));

    core.stop().await;
}

// ===========================================================================
// 4. 3 Submits + Discard #2 -> Exact Order #1 then #3 (`ref-ovisd` suite 11)
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t04_pending_three_submits_discard_second_exact_order() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-1".to_owned(),
        agent: Some("claude".to_owned()),
        status: "working".to_owned(),
        screen: CLAUDE_IDLE_SCREEN.to_owned(),
        argv: vec!["claude".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        None,
    );
    let sink = MockSink::new();
    let cid = ClientId(3);
    core.register_client(
        cid,
        ClientMeta {
            connection_id: "conn-3".to_owned(),
            ..ClientMeta::default()
        },
        Arc::clone(&sink) as Arc<dyn ClientSink>,
    );
    core.set_client_attached(cid, "pane-1", true, None).await;

    let items = [
        (1, "first-msg", "31111111-1111-4111-8111-111111111111"),
        (2, "second-msg", "32222222-2222-4222-8222-222222222222"),
        (3, "third-msg", "33333333-3333-4333-8333-333333333333"),
    ];
    for (id, text, key) in items {
        core.handle_client_request(
            cid,
            &json!({
                "type": "submit",
                "delivery": "queue",
                "id": id,
                "pane_id": "pane-1",
                "text": text,
                "command_key": key,
            })
            .to_string(),
        )
        .await;
    }

    assert!(core.holds_pending("pane-1").await);
    assert_eq!(herdr.sent_texts().len(), 0);

    let second_id = extract_pending_id_for_text(&sink.frames(), "second-msg")
        .expect("precondition: second-msg must have a non-empty pending_id");

    core.handle_client_request(
        cid,
        &json!({
            "type": "pending-action",
            "id": 99,
            "pane_id": "pane-1",
            "pending_id": second_id,
            "action": "discard",
        })
        .to_string(),
    )
    .await;

    herdr.set_status("pane-1", "idle");
    // Drain #1 on first idle transition, then agent cycles working -> idle to drain #3.
    core.tick_once().await;
    assert_eq!(
        herdr.sent_texts().len(),
        1,
        "first idle cycle delivers exactly #1"
    );
    herdr.set_status("pane-1", "working");
    core.tick_once().await;
    herdr.set_status("pane-1", "idle");
    core.tick_once().await;

    let sent = herdr.sent_texts();
    assert_eq!(
        sent.len(),
        2,
        "must deliver exactly #1 and #3 after discarding #2: {sent:?}"
    );
    assert!(
        sent[0].1.contains("first-msg"),
        "first delivered must be #1: {:?}",
        sent[0].1
    );
    assert!(
        sent[1].1.contains("third-msg"),
        "second delivered must be #3: {:?}",
        sent[1].1
    );
    assert!(
        sent.iter().all(|(_, t)| !t.contains("second-msg")),
        "#2 must NEVER be sent"
    );

    core.stop().await;
}

// ===========================================================================
// 5. Discard vs Drain Race -> 0 Sends, No Dangling Lease
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t05_pending_discard_vs_drain_race_zero_sends() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-1".to_owned(),
        agent: Some("claude".to_owned()),
        status: "working".to_owned(),
        screen: CLAUDE_IDLE_SCREEN.to_owned(),
        argv: vec!["claude".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        None,
    );
    let sink = MockSink::new();
    let cid = ClientId(4);
    core.register_client(
        cid,
        ClientMeta {
            connection_id: "conn-4".to_owned(),
            ..ClientMeta::default()
        },
        Arc::clone(&sink) as Arc<dyn ClientSink>,
    );
    core.set_client_attached(cid, "pane-1", true, None).await;

    core.handle_client_request(
        cid,
        &json!({
            "type": "submit",
            "delivery": "queue",
            "id": 1,
            "pane_id": "pane-1",
            "text": "cancel me before drain",
            "command_key": "44444444-4444-4444-8444-444444444444",
        })
        .to_string(),
    )
    .await;

    assert!(core.holds_pending("pane-1").await);
    let pid = extract_pending_id_for_text(&sink.frames(), "cancel me before drain")
        .expect("precondition: non-empty pending_id");

    core.handle_client_request(
        cid,
        &json!({
            "type": "pending-action",
            "id": 2,
            "pane_id": "pane-1",
            "pending_id": pid,
            "action": "discard",
        })
        .to_string(),
    )
    .await;
    assert!(
        !core.holds_pending("pane-1").await,
        "after discard, holds_pending must be false"
    );

    herdr.set_status("pane-1", "idle");
    core.tick_once().await;
    assert_eq!(
        herdr.sent_texts().len(),
        0,
        "discarded message must result in 0 sends on idle drain"
    );

    core.stop().await;
}

// ===========================================================================
// 6. Pane Move Migrates Pending + SeenStore and Drains on New Pane Only
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t06_pane_moved_migrates_pending_seen_and_drains_target() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-old".to_owned(),
        agent: Some("claude".to_owned()),
        status: "working".to_owned(),
        screen: CLAUDE_IDLE_SCREEN.to_owned(),
        argv: vec!["claude".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        None,
    );
    let sink = MockSink::new();
    let cid = ClientId(5);
    core.register_client(
        cid,
        ClientMeta {
            connection_id: "conn-5".to_owned(),
            ..ClientMeta::default()
        },
        Arc::clone(&sink) as Arc<dyn ClientSink>,
    );
    core.set_client_attached(cid, "pane-old", true, None).await;

    core.record_seen(SeenFinish {
        pc: "local".to_owned(),
        pane: "pane-old".to_owned(),
        epoch: "ep-1".to_owned(),
        id: 42,
        answer: None,
    })
    .await
    .unwrap();

    core.handle_client_request(
        cid,
        &json!({
            "type": "submit",
            "delivery": "queue",
            "id": 1,
            "pane_id": "pane-old",
            "text": "after move",
            "command_key": "55555555-5555-4555-8555-555555555555",
        })
        .to_string(),
    )
    .await;

    assert!(
        core.holds_pending("pane-old").await,
        "precondition: pane-old holds pending"
    );
    assert!(!core.holds_pending("pane-new").await);
    assert_eq!(herdr.sent_texts().len(), 0);

    // Move pane in mock Herdr + SessionCore.
    herdr.rename_pane("pane-old", "pane-new");
    core.pane_moved("pane-old", "pane-new").await;

    assert!(
        !core.holds_pending("pane-old").await,
        "postcondition: pane-old no longer holds pending"
    );
    assert!(
        core.holds_pending("pane-new").await,
        "postcondition: pane-new now holds migrated pending"
    );
    let seen_after = core.seen_store().list();
    assert!(
        seen_after
            .iter()
            .any(|s| s.pane == "pane-new" && s.id == 42),
        "SeenStore must migrate pane-old -> pane-new: {seen_after:?}"
    );
    assert!(
        seen_after
            .iter()
            .any(|s| s.pane == "pane-new" && s.epoch == "ep-1"),
        "migrated SeenFinish must preserve epoch on pane-new"
    );

    // Ovis `move_pending_pane` holds migrated items with fault `pane_moved` until explicitly sent.
    herdr.set_status("pane-new", "idle");
    core.tick_once().await;
    assert_eq!(
        herdr.sent_texts().len(),
        0,
        "pane_moved fault must hold item until user explicitly releases it"
    );

    let frames_after_move = sink.frames();
    assert!(
        frames_after_move.iter().any(|f| {
            f.get("type").and_then(Value::as_str) == Some("pane-moved")
                && f.get("from").and_then(Value::as_str) == Some("pane-old")
                && f.get("to").and_then(Value::as_str) == Some("pane-new")
        }),
        "must emit pane-moved frame: {frames_after_move:?}"
    );
    assert!(
        frames_after_move.iter().any(|f| {
            f.get("type").and_then(Value::as_str) == Some("pending-messages")
                && f.get("pane_id").and_then(Value::as_str) == Some("pane-new")
                && f.get("messages")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|m| {
                            m.get("state").and_then(Value::as_str) == Some("held")
                                && m.get("error")
                                    .and_then(|e| e.get("code"))
                                    .and_then(Value::as_str)
                                    == Some("pane_moved")
                        })
                    })
        }),
        "must migrate pending message to pane-new with pane_moved hold fault: {frames_after_move:?}"
    );

    // Discard the held pre-move item and submit fresh queued message on pane-new -> exact 1 delivery on idle.
    let migrated_id = extract_pending_id_for_text(&frames_after_move, "after move")
        .expect("migrated pending message must have non-empty pending_id");
    core.handle_client_request(
        cid,
        &json!({
            "type": "pending-action",
            "id": 77,
            "pane_id": "pane-new",
            "pending_id": migrated_id,
            "action": "discard",
        })
        .to_string(),
    )
    .await;
    assert!(!core.holds_pending("pane-new").await);

    herdr.set_status("pane-new", "working");
    core.tick_once().await;
    core.handle_client_request(
        cid,
        &json!({
            "type": "submit",
            "delivery": "queue",
            "id": 78,
            "pane_id": "pane-new",
            "text": "after move fresh",
            "command_key": "55555555-5555-4555-8555-555555555556",
        })
        .to_string(),
    )
    .await;
    assert!(core.holds_pending("pane-new").await);
    herdr.set_status("pane-new", "idle");
    core.tick_once().await;

    let sent = herdr.sent_texts();
    assert_eq!(sent.len(), 1, "exact 1 send on pane-new: {sent:?}");
    assert_eq!(sent[0].0, "pane-new");
    assert!(sent[0].1.contains("after move fresh"));

    core.stop().await;
}

// ===========================================================================
// 7. Disconnect & Observe Hold Pending with Zero Unauthorized Writes
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t07_disconnect_and_observe_hold_pending_zero_unauthorized_writes() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-1".to_owned(),
        agent: Some("claude".to_owned()),
        status: "working".to_owned(),
        screen: CLAUDE_IDLE_SCREEN.to_owned(),
        argv: vec!["claude".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        None,
    );

    // Subcase A: switch to Observe while pending is queued -> held, 0 writes on idle.
    let sink_a = MockSink::new();
    let cid_a = ClientId(6);
    core.register_client(
        cid_a,
        ClientMeta {
            connection_id: "conn-6".to_owned(),
            ..ClientMeta::default()
        },
        Arc::clone(&sink_a) as Arc<dyn ClientSink>,
    );
    core.set_client_attached(cid_a, "pane-1", true, None).await;
    core.handle_client_request(
        cid_a,
        &json!({
            "type": "submit",
            "delivery": "queue",
            "id": 1,
            "pane_id": "pane-1",
            "text": "hold on observe",
            "command_key": "66666666-6666-4666-8666-666666666666",
        })
        .to_string(),
    )
    .await;
    assert!(core.holds_pending("pane-1").await);
    sink_a.clear();

    core.set_client_role(cid_a, ClientRole::Observe).await;
    herdr.set_status("pane-1", "idle");
    core.tick_once().await;

    assert_eq!(
        herdr.sent_texts().len(),
        0,
        "Observe client must cause 0 unauthorized terminal writes on idle"
    );
    let obs_frames = sink_a.frames();
    assert!(
        obs_frames.iter().any(|f| {
            f.get("type").and_then(Value::as_str) == Some("pending-messages")
                && f.get("messages")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|m| {
                            m.get("state").and_then(Value::as_str) == Some("held")
                                && m.get("error")
                                    .and_then(|e| e.get("code"))
                                    .and_then(Value::as_str)
                                    == Some("pending_lease_lost")
                        })
                    })
        }),
        "Observe transition must emit explicit pending-messages held/pending_lease_lost update: {obs_frames:?}"
    );

    // Subcase B: fresh client submits while busy, then disconnects -> 0 unauthorized writes on idle.
    herdr.set_status("pane-1", "working");
    let sink_b = MockSink::new();
    let cid_b = ClientId(7);
    core.register_client(
        cid_b,
        ClientMeta {
            connection_id: "conn-7".to_owned(),
            ..ClientMeta::default()
        },
        Arc::clone(&sink_b) as Arc<dyn ClientSink>,
    );
    core.set_client_attached(cid_b, "pane-1", true, None).await;
    core.handle_client_request(
        cid_b,
        &json!({
            "type": "submit",
            "delivery": "queue",
            "id": 2,
            "pane_id": "pane-1",
            "text": "hold on disconnect",
            "command_key": "77777777-7777-4777-8777-777777777777",
        })
        .to_string(),
    )
    .await;
    assert!(core.holds_pending("pane-1").await);

    core.on_client_disconnected(cid_b).await;
    herdr.set_status("pane-1", "idle");
    core.tick_once().await;

    assert_eq!(
        herdr.sent_texts().len(),
        0,
        "Disconnected client must cause 0 unauthorized writes on idle"
    );

    core.stop().await;
}

// ===========================================================================
// 8. Read-Only & Observe Reject All Write Domain Frames & HTTP Mutations
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t08_read_only_and_observe_reject_all_write_domain_and_http() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-1".to_owned(),
        agent: Some("claude".to_owned()),
        status: "idle".to_owned(),
        screen: CLAUDE_IDLE_SCREEN.to_owned(),
        argv: vec!["claude".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        Some(MockBrowserHost::new()),
        None,
        None,
    );
    let sink = MockSink::new();
    let cid = ClientId(8);
    core.register_client(
        cid,
        ClientMeta {
            connection_id: "conn-ro".to_owned(),
            read_only: true,
            ..ClientMeta::default()
        },
        Arc::clone(&sink) as Arc<dyn ClientSink>,
    );

    for frame in [
        json!({"type": "submit", "id": 1, "pane_id": "pane-1", "text": "x"}),
        json!({"type": "pending-action", "id": 2, "pane_id": "pane-1", "pending_id": "p", "action": "discard"}),
        json!({"type": "input", "pane_id": "pane-1", "data": "ls"}),
        json!({"type": "keys", "pane_id": "pane-1", "keys": ["Enter"]}),
        json!({"type": "secret", "pane_id": "pane-1", "prompt": "Password:", "secret": "s"}),
        json!({"type": "insert", "pane_id": "pane-1", "text": "hi"}),
        json!({"type": "notice-answer", "answer": {"pane_id": "pane-1", "prompt_id": "p", "option_index": 0}}),
        json!({"type": "browser-control", "action": "take", "tab": "tab-1"}),
    ] {
        sink.clear();
        core.handle_client_request(cid, &frame.to_string()).await;
        let out = sink.frames();
        assert!(
            !out.is_empty(),
            "read-only write frame {frame} must emit an error frame"
        );
        let code = out[0].get("code").and_then(Value::as_str).unwrap_or("");
        assert!(
            code == "read_only" || code == "browser_refused",
            "unexpected read-only response for {frame}: {:?}",
            out[0]
        );
    }

    // Read-only HTTP writes must return 403.
    for req in [
        http_post_json(
            "/api/pane/input",
            &json!({"pane_id":"pane-1","text":"hi"}),
            true,
        ),
        http_post_json(
            "/api/pane/keys",
            &json!({"pane_id":"pane-1","keys":["Enter"]}),
            true,
        ),
        http_post_json(
            "/api/pane/prompt/answer",
            &json!({"pane_id":"pane-1","prompt_id":"p","option_index":0}),
            true,
        ),
        http_post_json(
            "/api/pane/model",
            &json!({"pane_id":"pane-1","model":"m"}),
            true,
        ),
        http_post_json("/api/pane/turn/cancel", &json!({"pane_id":"pane-1"}), true),
        http_post_json(
            "/api/seen",
            &json!({"pc":"local","pane":"pane-1","epoch":"e","id":1}),
            true,
        ),
    ] {
        let reply = core.handle_http(&req).await;
        assert_eq!(
            reply.status,
            StatusCode::FORBIDDEN,
            "read-only HTTP {} must be 403",
            req.path
        );
    }

    assert_eq!(herdr.sent_texts().len(), 0);
    assert_eq!(herdr.sent_keys().len(), 0);

    core.stop().await;
}

// ===========================================================================
// 9. HTTP Seen + POSIX CR + Browser + FAP + Exact `prompt_watch_ended` Frame
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t09_http_seen_posix_cr_browser_fap_and_prompt_watch_ended() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![
        MockPane {
            id: "pane-bash".to_owned(),
            agent: None,
            status: "idle".to_owned(),
            screen: "$ ".to_owned(),
            argv: vec!["bash".to_owned()],
        },
        MockPane {
            id: "pane-gone".to_owned(),
            agent: Some("claude".to_owned()),
            status: "waiting".to_owned(),
            screen: DIALOG_CLAUDE.to_owned(),
            argv: vec!["claude".to_owned()],
        },
    ]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        Some(MockBrowserHost::new()),
        Some(Arc::new(MockFapHost)),
        None,
    );

    // 1. /api/seen POST + GET
    let seen_post = core
        .handle_http(&http_post_json(
            "/api/seen",
            &json!({"pc": "local", "pane": "pane-bash", "epoch": "ep-9", "id": 7}),
            false,
        ))
        .await;
    assert_eq!(seen_post.status, StatusCode::OK);
    let seen_get = core.handle_http(&http_get("/api/seen", "")).await;
    assert_eq!(seen_get.status, StatusCode::OK);
    let seen_val: Value = serde_json::from_slice(&seen_get.body).unwrap();
    assert!(seen_val.to_string().contains("ep-9"));

    // 2. POSIX bash pane normalizes \n -> \r
    let input_reply = core
        .handle_http(&http_post_json(
            "/api/pane/input",
            &json!({"pane_id": "pane-bash", "text": "echo hi\n"}),
            false,
        ))
        .await;
    assert_eq!(input_reply.status, StatusCode::OK);
    let sent = herdr.sent_texts();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1, "echo hi\r");

    // 3. Browser control take/input + FAP events + prompt-watch exact `prompt_watch_ended`
    let sink = MockSink::new();
    let cid = ClientId(9);
    core.register_client(
        cid,
        ClientMeta {
            connection_id: "conn-9".to_owned(),
            device_id: Some("dev-9".to_owned()),
            ..ClientMeta::default()
        },
        Arc::clone(&sink) as Arc<dyn ClientSink>,
    );

    core.handle_client_request(
        cid,
        &json!({"type": "browser-control", "action": "take", "tab": "tab-1"}).to_string(),
    )
    .await;
    core.handle_client_request(
        cid,
        &json!({"type": "fap-events", "enabled": true}).to_string(),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Watch `pane-gone`, verify prompt-changed, then remove pane and assert exact `prompt_watch_ended`.
    sink.clear();
    core.handle_client_request(
        cid,
        &json!({"type": "prompt-watch", "pane_id": "pane-gone", "enabled": true}).to_string(),
    )
    .await;
    core.tick_prompt_monitor().await;
    assert!(
        sink.frames()
            .iter()
            .any(|f| f.get("type").and_then(Value::as_str) == Some("prompt-changed")),
        "prompt-watch must emit prompt-changed when dialog is visible"
    );

    sink.clear();
    herdr.remove_pane("pane-gone");
    core.tick_prompt_monitor().await;
    let ended_frames = sink.frames();
    assert!(
        ended_frames.iter().any(|f| {
            f.get("type").and_then(Value::as_str) == Some("error")
                && f.get("code").and_then(Value::as_str) == Some("prompt_watch_ended")
                && f.get("message").and_then(Value::as_str)
                    == Some("the pane closed or its screen could not be read")
                && f.get("pane_id").and_then(Value::as_str) == Some("pane-gone")
        }),
        "on_prompt_ended must emit exact prompt_watch_ended error frame: {ended_frames:?}"
    );

    core.stop().await;
}

// ===========================================================================
// 10. Strict 20 Herdr Methods & 12+gemini Retained Engines
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t10_strict_20_herdr_methods_and_12_plus_gemini_engines() {
    assert_eq!(STRICT_HERDR_METHODS.len(), 20);
    assert_eq!(RETAINED_ENGINES.len(), 13);
    assert_eq!(EXCLUDED_ENGINES.len(), 10);
    for e in RETAINED_ENGINES {
        assert!(is_retained_engine(e));
    }
    for e in EXCLUDED_ENGINES {
        assert!(!is_retained_engine(e));
    }

    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-1".to_owned(),
        agent: Some("claude".to_owned()),
        status: "idle".to_owned(),
        screen: CLAUDE_IDLE_SCREEN.to_owned(),
        argv: vec!["claude".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        None,
    );
    core.tick_once().await;
    let _ = core
        .handle_http(&http_get("/api/pane/prompt", "pane_id=pane-1"))
        .await;
    let methods = herdr.rpc_methods();
    assert!(!methods.is_empty());
    for m in &methods {
        assert!(
            is_strict_herdr_method(m),
            "unexpected non-strict Herdr RPC method: {m}"
        );
    }

    core.stop().await;
}

// ===========================================================================
// 11. CodexLiveReader + MemoryCodexThreadStore + HerdrCoreRuntime Capabilities
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t11_codex_live_reader_store_and_herdr_runtime_capabilities_wired() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-codex".to_owned(),
        agent: Some("codex".to_owned()),
        status: "idle".to_owned(),
        screen: "$ ".to_owned(),
        argv: vec!["codex".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        None,
    );

    // HerdrCoreRuntime::capabilities() genuinely wired and queryable.
    let caps = core
        .runtime_capabilities()
        .await
        .expect("runtime_capabilities must return RuntimeCapabilities");
    assert!(!format!("{caps:?}").is_empty());

    // MemoryCodexThreadStore + CodexLiveReader genuinely wired.
    core.register_codex_thread(CodexThreadRecord {
        id: "thread-1".to_owned(),
        rollout_path: "/tmp/codex-rollout-1.jsonl".to_owned(),
        cwd: "/workspace".to_owned(),
        archived: false,
        agent_role: None,
        created_at: 1_700_000_000,
        created_at_ms: None,
        updated_at: 1_700_000_001,
        source: Some("cli".to_owned()),
        first_user_message: Some("Fix session core".to_owned()),
        name: None,
        title: Some("Fix session core".to_owned()),
    })
    .await;
    let _rollout = core
        .codex_open_rollout("pane-codex", Some("/workspace"))
        .await;
    core.tick_once().await;

    // Codex approval card + answer encoding wired from ovis-approvals-codex.
    let params = json!({ "command": "git status" });
    let card = evaluate_codex_approval_card("item/commandExecution/requestApproval", &params);
    assert!(card.is_some(), "codex_card must parse command approval");
    let encoded = encode_codex_approval_answer(
        "item/commandExecution/requestApproval",
        &params,
        ApprovalDecision::Allow,
    )
    .expect("codex_answer_checked must succeed");
    assert!(!encoded.is_empty());

    core.stop().await;
}

// ===========================================================================
// 12. FreeAgentInput & InputEmpty Real Composer/Prompt-Detect Wiring
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t12_free_agent_input_and_input_empty_real_composer_wiring() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-claude".to_owned(),
        agent: Some("claude".to_owned()),
        status: "idle".to_owned(),
        screen: CLAUDE_IDLE_SCREEN.to_owned(),
        argv: vec!["claude".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        None,
    );

    assert!(
        core.free_agent_input("pane-claude").await,
        "clean idle Claude screen must be free for agent input"
    );
    assert!(
        core.input_empty("pane-claude").await,
        "clean idle Claude screen must have empty input box"
    );

    // When Claude rewind dialog is open, claude_box_reads/free_claude_box must report NOT free.
    herdr.set_screen("pane-claude", CLAUDE_REWIND_SCREEN);
    assert!(
        !core.free_agent_input("pane-claude").await,
        "Claude rewind screen must NOT be free for agent input"
    );
    assert!(
        !core.input_empty("pane-claude").await,
        "Claude rewind screen must NOT report input_empty == true"
    );

    core.stop().await;
}

// ===========================================================================
// 13. MANDATORY NEW TEST 1: POST /api/pane/model confirm_claude: true (Zero block_on Panic)
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t13_pane_model_confirm_claude_async_no_block_on_panic() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-claude".to_owned(),
        agent: Some("claude".to_owned()),
        status: "idle".to_owned(),
        screen: CLAUDE_IDLE_SCREEN.to_owned(),
        argv: vec!["claude".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        Some(Arc::new(MockConvHost)),
    );

    // Must NOT panic with "Cannot start a runtime from within a runtime" in Tokio runtime!
    let reply = core
        .handle_http(&http_post_json(
            "/api/pane/model",
            &json!({
                "pane_id": "pane-claude",
                "model": "claude-sonnet-4-5",
                "confirm_claude": true,
            }),
            false,
        ))
        .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "POST /api/pane/model with confirm_claude: true must succeed without block_on panic: {}",
        String::from_utf8_lossy(&reply.body)
    );
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["current"]["model"].as_str(), Some("claude-sonnet-4-5"));

    core.stop().await;
}

// ===========================================================================
// 14. MANDATORY NEW TEST 2: POST /api/pane/keys Allows Escape on Rewind, Input Returns 409
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t14_pane_keys_allows_escape_on_claude_rewind_while_input_returns_409() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-claude".to_owned(),
        agent: Some("claude".to_owned()),
        status: "idle".to_owned(),
        screen: CLAUDE_REWIND_SCREEN.to_owned(),
        argv: vec!["claude".to_owned()],
    }]);
    let core = build_core(
        Arc::clone(&herdr),
        &tmp,
        SessionCoreConfig::default(),
        None,
        None,
        None,
    );

    // 1. POST /api/pane/input MUST return 409 rewind_dialog_open and send 0 text.
    let input_reply = core
        .handle_http(&http_post_json(
            "/api/pane/input",
            &json!({"pane_id": "pane-claude", "text": "should be blocked"}),
            false,
        ))
        .await;
    assert_eq!(
        input_reply.status,
        StatusCode::CONFLICT,
        "POST /api/pane/input on rewind screen must return 409"
    );
    let err_body: Value = serde_json::from_slice(&input_reply.body).unwrap();
    assert_eq!(
        err_body["error"]["code"].as_str(),
        Some("rewind_dialog_open")
    );
    assert_eq!(herdr.sent_texts().len(), 0);

    // 2. POST /api/pane/keys with ["Escape"] on the SAME rewind screen MUST return 200 OK
    //    and genuinely deliver terminal.keys(["Escape"]).
    let keys_reply = core
        .handle_http(&http_post_json(
            "/api/pane/keys",
            &json!({"pane_id": "pane-claude", "keys": ["Escape"]}),
            false,
        ))
        .await;
    assert_eq!(
        keys_reply.status,
        StatusCode::OK,
        "POST /api/pane/keys on rewind screen must return 200 OK: {}",
        String::from_utf8_lossy(&keys_reply.body)
    );
    let sent_keys = herdr.sent_keys();
    assert_eq!(sent_keys.len(), 1);
    assert_eq!(sent_keys[0].0, "pane-claude");
    assert_eq!(sent_keys[0].1, vec!["Escape".to_owned()]);

    core.stop().await;
}

// ===========================================================================
// 15. MANDATORY NEW TEST 3: pane_locks Timeout Returns 408 Without Deadlock
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t15_pane_lock_timeout_returns_408_without_deadlock() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![MockPane {
        id: "pane-lock".to_owned(),
        agent: None,
        status: "idle".to_owned(),
        screen: "$ ".to_owned(),
        argv: vec!["bash".to_owned()],
    }]);
    let cfg = SessionCoreConfig {
        pane_lock_timeout: Duration::from_millis(60),
        ..SessionCoreConfig::default()
    };
    let core = build_core(Arc::clone(&herdr), &tmp, cfg, None, None, None);

    // Hold the per-pane write lock past pane_lock_timeout.
    let held_guard = core.pane_lock("pane-lock").lock_owned().await;

    let started = std::time::Instant::now();
    let timeout_reply = core
        .handle_http(&http_post_json(
            "/api/pane/input",
            &json!({"pane_id": "pane-lock", "text": "blocked by lock"}),
            false,
        ))
        .await;
    let elapsed = started.elapsed();

    assert_eq!(
        timeout_reply.status,
        StatusCode::REQUEST_TIMEOUT,
        "holding pane_lock past timeout must return 408: {}",
        String::from_utf8_lossy(&timeout_reply.body)
    );
    let body: Value = serde_json::from_slice(&timeout_reply.body).unwrap();
    assert_eq!(body["error"]["code"].as_str(), Some("pane_busy_timeout"));
    assert!(
        elapsed < Duration::from_secs(2),
        "must fail fast without deadlocking, took {elapsed:?}"
    );
    assert_eq!(herdr.sent_texts().len(), 0);

    // Release lock -> subsequent request succeeds cleanly.
    drop(held_guard);
    let ok_reply = core
        .handle_http(&http_post_json(
            "/api/pane/input",
            &json!({"pane_id": "pane-lock", "text": "after unlock"}),
            false,
        ))
        .await;
    assert_eq!(ok_reply.status, StatusCode::OK);
    assert_eq!(herdr.sent_texts().len(), 1);

    core.stop().await;
}

/// S21 + S20 regression: a slow `herdr` RPC on one pane MUST NOT stall another pane's
/// concurrent input/keys requests, and `pane_locks` must be pruned when panes close or move.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s21_slow_pane_does_not_block_fast_pane_and_s20_pane_locks_pruned() {
    struct SlowPaneHerdr {
        slow_pane: String,
        delay: Duration,
    }
    impl HerdrTransport for SlowPaneHerdr {
        fn call(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
            let slow_pane = self.slow_pane.clone();
            let delay = self.delay;
            let method_owned = method.to_owned();
            Box::pin(async move {
                let term = params
                    .get("terminal")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if term == slow_pane
                    && matches!(
                        method_owned.as_str(),
                        "terminal.send" | "terminal.keys" | "terminal.read"
                    )
                {
                    tokio::time::sleep(delay).await;
                }
                match method_owned.as_str() {
                    "terminal.list" => Ok(json!({
                        "terminals": [
                            { "address": "pane-slow", "cols": 80, "rows": 24, "cwd": "/tmp", "state": "live" },
                            { "address": "pane-fast", "cols": 80, "rows": 24, "cwd": "/tmp", "state": "live" }
                        ]
                    })),
                    "doc.get" => Ok(json!({ "value": null })),
                    "terminal.read" => Ok(json!({ "text": "$ " })),
                    "terminal.send" | "terminal.keys" => Ok(json!({ "ok": true })),
                    other => Err(unsupported_herdr_method_error(other)),
                }
            })
        }
        fn socket_path(&self) -> Option<PathBuf> {
            None
        }
        fn attach_pane(
            &self,
            _pane_id: &str,
            _opts: PtyAttachOpts,
        ) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
            Box::pin(async { Err(anyhow::anyhow!("not used")) })
        }
        fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
            Box::pin(async { Err(anyhow::anyhow!("not used")) })
        }
    }

    let tmp = TempDir::new().unwrap();
    let cfg = SessionCoreConfig {
        state_dir: tmp.path().join("state"),
        approvals_dir: tmp.path().join("approvals"),
        typed_settle_ms: 0,
        key_settle_ms: 0,
        herdr_call_timeout: Duration::from_secs(2),
        ..Default::default()
    };
    struct NoopProbe;
    impl ProcessProbe for NoopProbe {
        fn pane_process_info(&self, _pane_id: &str) -> Option<PaneProcessInfo> {
            None
        }
    }
    let core = SessionCore::new(SessionCoreDeps {
        config: cfg,
        herdr: Arc::new(SlowPaneHerdr {
            slow_pane: "pane-slow".to_owned(),
            delay: Duration::from_millis(600),
        }),
        clock: FakeClock::new(1_700_000_000_000),
        fs: Arc::new(RealSessionFs),
        probe: Arc::new(NoopProbe),
        acp: None,
        browser: None,
        fap_events: None,
        conversation: None,
    })
    .unwrap();

    // Launch a slow request on `pane-slow` in the background.
    let core_slow = Arc::clone(&core);
    let slow_task = tokio::spawn(async move {
        core_slow
            .handle_http(&http_post_json(
                "/api/pane/keys",
                &json!({"pane_id": "pane-slow", "keys": ["Enter"]}),
                false,
            ))
            .await
    });

    // Give `slow_task` a moment to enter the slow herdr call.
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Issue a request on `pane-fast`: MUST complete quickly without waiting for `pane-slow`.
    let t0 = std::time::Instant::now();
    let fast_reply = core
        .handle_http(&http_post_json(
            "/api/pane/keys",
            &json!({"pane_id": "pane-fast", "keys": ["Enter"]}),
            false,
        ))
        .await;
    let fast_elapsed = t0.elapsed();
    assert_eq!(fast_reply.status, StatusCode::OK);
    assert!(
        fast_elapsed < Duration::from_millis(250),
        "fast pane was stalled by slow pane! elapsed={fast_elapsed:?}"
    );

    let slow_reply = slow_task.await.unwrap();
    assert_eq!(slow_reply.status, StatusCode::OK);
    assert_eq!(core.pane_lock_count(), 2);

    // S20: closing/moving panes prunes idle `pane_locks` entries.
    let _ = core.hub_forget("pane-slow".to_owned()).await;
    assert_eq!(core.pane_lock_count(), 1);
    core.pane_moved("pane-fast", "pane-fast-2").await;
    assert_eq!(core.pane_lock_count(), 0);

    core.stop().await;
}

/// S21 + M38 regression: a wedged pane's READ hits `herdr_call_timeout` and trips the per-pane
/// READ circuit breaker, while human writes (`terminal.keys` / `terminal.send`) are NEVER rejected
/// by the read circuit breaker; write timeouts return `504 write_uncertain` without auto-retrying.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s21_and_m38_read_circuit_never_blocks_writes_and_write_timeout_is_uncertain() {
    struct SelectiveHangHerdr {
        hang_reads: Arc<std::sync::atomic::AtomicBool>,
        hang_writes: Arc<std::sync::atomic::AtomicBool>,
        writes: Arc<Mutex<Vec<String>>>,
    }
    impl HerdrTransport for SelectiveHangHerdr {
        fn call(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
            let method_owned = method.to_owned();
            let hang_reads = Arc::clone(&self.hang_reads);
            let hang_writes = Arc::clone(&self.hang_writes);
            let writes = Arc::clone(&self.writes);
            Box::pin(async move {
                let term = params.get("terminal").and_then(Value::as_str).unwrap_or("");
                if term == "pane-hung"
                    && method_owned == "terminal.read"
                    && hang_reads.load(Ordering::SeqCst)
                {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                if term == "pane-hung"
                    && matches!(method_owned.as_str(), "terminal.keys" | "terminal.send")
                    && hang_writes.load(Ordering::SeqCst)
                {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                match method_owned.as_str() {
                    "terminal.list" => Ok(json!({
                        "terminals": [
                            {
                                "address": "pane-hung",
                                "cols": 80,
                                "rows": 24,
                                "cwd": "/tmp",
                                "state": "live",
                                "argv": ["claude"],
                                "status": { "state": "waiting", "app": "claude" },
                                "foreground": { "pid": 1001, "name": "claude", "argv": ["claude"] }
                            },
                            { "address": "pane-ok", "cols": 80, "rows": 24, "cwd": "/tmp", "state": "live" }
                        ]
                    })),
                    "doc.get" => Ok(json!({ "value": null })),
                    "terminal.read" => Ok(json!({ "text": DIALOG_CLAUDE })),
                    "terminal.keys" | "terminal.send" => {
                        writes.lock().unwrap().push(format!("{method_owned}:{term}"));
                        Ok(json!({ "ok": true }))
                    }
                    other => Err(unsupported_herdr_method_error(other)),
                }
            })
        }
        fn socket_path(&self) -> Option<PathBuf> {
            None
        }
        fn attach_pane(
            &self,
            _pane_id: &str,
            _opts: PtyAttachOpts,
        ) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
            Box::pin(async { Err(anyhow::anyhow!("not used")) })
        }
        fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
            Box::pin(async { Err(anyhow::anyhow!("not used")) })
        }
    }

    let hang_reads = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let hang_writes = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writes = Arc::new(Mutex::new(Vec::new()));

    let tmp = TempDir::new().unwrap();
    let cfg = SessionCoreConfig {
        state_dir: tmp.path().join("state"),
        approvals_dir: tmp.path().join("approvals"),
        typed_settle_ms: 0,
        key_settle_ms: 0,
        herdr_call_timeout: Duration::from_millis(80),
        herdr_circuit_cooldown: Duration::from_millis(2_000),
        ..Default::default()
    };
    struct NoopProbe;
    impl ProcessProbe for NoopProbe {
        fn pane_process_info(&self, _pane_id: &str) -> Option<PaneProcessInfo> {
            None
        }
    }
    let core = SessionCore::new(SessionCoreDeps {
        config: cfg,
        herdr: Arc::new(SelectiveHangHerdr {
            hang_reads: Arc::clone(&hang_reads),
            hang_writes: Arc::clone(&hang_writes),
            writes: Arc::clone(&writes),
        }),
        clock: FakeClock::new(1_700_000_000_000),
        fs: Arc::new(RealSessionFs),
        probe: Arc::new(NoopProbe),
        acp: None,
        browser: None,
        fap_events: None,
        conversation: None,
    })
    .unwrap();

    // 1. Trigger a read timeout on `pane-hung` (opens read circuit breaker for 2s).
    let _ = core
        .handle_http(&http_post_json(
            "/api/pane/input",
            &json!({"pane_id": "pane-hung", "text": "human typing during read hang"}),
            false,
        ))
        .await;
    // Despite the read timing out, the human write itself MUST still succeed!
    assert!(
        writes.lock().unwrap().iter().any(|w| w == "terminal.send:pane-hung"),
        "read timeout/circuit must NOT block human input writes"
    );

    // 2. While read circuit is still open, human keys on `pane-hung` MUST succeed immediately.
    let r_keys = core
        .handle_http(&http_post_json(
            "/api/pane/keys",
            &json!({"pane_id": "pane-hung", "keys": ["Enter"]}),
            false,
        ))
        .await;
    assert_eq!(r_keys.status, StatusCode::OK);

    // 3. Now make writes hang on `pane-hung`, keep reads healthy so prompt detection works.
    hang_reads.store(false, Ordering::SeqCst);
    hang_writes.store(true, Ordering::SeqCst);

    // 3a. HTTP keys write timeout returns 504 `write_uncertain` (NOT generic failure).
    let r_timeout = core
        .handle_http(&http_post_json(
            "/api/pane/keys",
            &json!({"pane_id": "pane-hung", "keys": ["Enter"]}),
            false,
        ))
        .await;
    assert_eq!(r_timeout.status, StatusCode::GATEWAY_TIMEOUT);
    let body_t: Value = serde_json::from_slice(&r_timeout.body).unwrap();
    assert_eq!(body_t["error"]["code"].as_str(), Some("write_uncertain"));

    // 3b. Approval answer write timeout returns 504 `reply_unconfirmed` (NEVER 400 `invalid_answer`).
    // Wait for read circuit cooldown to clear or use a fresh read (cooldown is 2s, wait or test prompt answer after).
    let _ = core.hub_forget("pane-hung".to_owned()).await; // clears read circuit
    let prompt_resp = core
        .handle_http(&HttpRequest {
            method: "GET".to_owned(),
            path: "/api/pane/prompt".to_owned(),
            query: vec![("pane_id".to_owned(), "pane-hung".to_owned())],
            body: Vec::new(),
            read_only: false,
        })
        .await;
    assert_eq!(prompt_resp.status, StatusCode::OK);
    let prompt_json: Value = serde_json::from_slice(&prompt_resp.body).unwrap();
    let prompt_id = prompt_json["prompt"]["id"].as_str().expect("prompt id");
    let ans_resp = core
        .handle_http(&http_post_json(
            "/api/pane/prompt/answer",
            &json!({
                "pane_id": "pane-hung",
                "prompt_id": prompt_id,
                "option_index": 0
            }),
            false,
        ))
        .await;
    assert_eq!(
        ans_resp.status,
        StatusCode::GATEWAY_TIMEOUT,
        "approval answer timeout must return 504 reply_unconfirmed, got {}: {}",
        ans_resp.status,
        String::from_utf8_lossy(&ans_resp.body)
    );
    let ans_json: Value = serde_json::from_slice(&ans_resp.body).unwrap();
    assert_eq!(ans_json["error"]["code"].as_str(), Some("reply_unconfirmed"));

    // Healthy pane still succeeds immediately.
    let r_ok = core
        .handle_http(&http_post_json(
            "/api/pane/keys",
            &json!({"pane_id": "pane-ok", "keys": ["Enter"]}),
            false,
        ))
        .await;
    assert_eq!(r_ok.status, StatusCode::OK);

    core.stop().await;
}

/// M37 regression: 100 mixed concurrent writes (HTTP input, HTTP keys, WS input, WS keys) to the
/// same pane MUST be strictly serialized (max in-flight == 1) with zero lost writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m37_same_pane_100_mixed_writes_strictly_serialized() {
    use std::sync::atomic::AtomicUsize;

    struct ConcurrencyAuditHerdr {
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        completed: Arc<Mutex<Vec<String>>>,
    }
    impl HerdrTransport for ConcurrencyAuditHerdr {
        fn call(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
            let method_owned = method.to_owned();
            let in_flight = Arc::clone(&self.in_flight);
            let max_in_flight = Arc::clone(&self.max_in_flight);
            let completed = Arc::clone(&self.completed);
            Box::pin(async move {
                match method_owned.as_str() {
                    "terminal.list" => Ok(json!({
                        "terminals": [
                            { "address": "pane-fifo", "cols": 80, "rows": 24, "cwd": "/tmp", "state": "live" }
                        ]
                    })),
                    "doc.get" => Ok(json!({ "value": null })),
                    "terminal.read" => Ok(json!({ "text": "$ " })),
                    "terminal.send" | "terminal.keys" => {
                        let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(cur, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        let tag = if method_owned == "terminal.send" {
                            params.get("text").and_then(Value::as_str).unwrap_or("").to_owned()
                        } else {
                            "keys".to_owned()
                        };
                        completed.lock().unwrap().push(tag);
                        Ok(json!({ "ok": true }))
                    }
                    other => Err(unsupported_herdr_method_error(other)),
                }
            })
        }
        fn socket_path(&self) -> Option<PathBuf> {
            None
        }
        fn attach_pane(
            &self,
            _pane_id: &str,
            _opts: PtyAttachOpts,
        ) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
            Box::pin(async { Err(anyhow::anyhow!("not used")) })
        }
        fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
            Box::pin(async { Err(anyhow::anyhow!("not used")) })
        }
    }

    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(Mutex::new(Vec::new()));

    let tmp = TempDir::new().unwrap();
    let cfg = SessionCoreConfig {
        state_dir: tmp.path().join("state"),
        approvals_dir: tmp.path().join("approvals"),
        typed_settle_ms: 0,
        key_settle_ms: 0,
        herdr_call_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    struct NoopProbe;
    impl ProcessProbe for NoopProbe {
        fn pane_process_info(&self, _pane_id: &str) -> Option<PaneProcessInfo> {
            None
        }
    }
    let core = SessionCore::new(SessionCoreDeps {
        config: cfg,
        herdr: Arc::new(ConcurrencyAuditHerdr {
            in_flight: Arc::clone(&in_flight),
            max_in_flight: Arc::clone(&max_in_flight),
            completed: Arc::clone(&completed),
        }),
        clock: FakeClock::new(1_700_000_000_000),
        fs: Arc::new(RealSessionFs),
        probe: Arc::new(NoopProbe),
        acp: None,
        browser: None,
        fap_events: None,
        conversation: None,
    })
    .unwrap();

    let sink = MockSink::new();
    let cid = ClientId(77);
    core.register_client(
        cid,
        ClientMeta {
            connection_id: "conn-m37".to_owned(),
            device_id: Some("dev-m37".to_owned()),
            ..ClientMeta::default()
        },
        sink.clone(),
    );
    core.set_client_attached(cid, "pane-fifo", true, None).await;

    let mut handles = Vec::with_capacity(100);
    for i in 0..100usize {
        let c = Arc::clone(&core);
        handles.push(tokio::spawn(async move {
            match i % 4 {
                0 => {
                    let r = c
                        .handle_http(&http_post_json(
                            "/api/pane/input",
                            &json!({"pane_id": "pane-fifo", "text": format!("hi-{i}")}),
                            false,
                        ))
                        .await;
                    assert_eq!(r.status, StatusCode::OK);
                }
                1 => {
                    let r = c
                        .handle_http(&http_post_json(
                            "/api/pane/keys",
                            &json!({"pane_id": "pane-fifo", "keys": ["Enter"]}),
                            false,
                        ))
                        .await;
                    assert_eq!(r.status, StatusCode::OK);
                }
                2 => {
                    c.handle_client_request(
                        cid,
                        &json!({"type": "input", "pane_id": "pane-fifo", "data": format!("wi-{i}")})
                            .to_string(),
                    )
                    .await;
                }
                _ => {
                    c.handle_client_request(
                        cid,
                        &json!({"type": "keys", "pane_id": "pane-fifo", "keys": ["Enter"]})
                            .to_string(),
                    )
                    .await;
                }
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    assert_eq!(
        max_in_flight.load(Ordering::SeqCst),
        1,
        "same-pane writes overlapped concurrently! max_in_flight={}",
        max_in_flight.load(Ordering::SeqCst)
    );
    assert_eq!(
        completed.lock().unwrap().len(),
        100,
        "expected all 100 mixed writes to complete"
    );

    core.stop().await;
}

/// M36 regression: `first_message` MUST NOT write into a shell while a slow agent takes 5s to
/// start, AND if the agent fails to launch and falls back to shell, it MUST stay held/never write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m36_first_message_waits_for_slow_agent_5s_and_refuses_failed_shell() {
    let tmp = TempDir::new().unwrap();
    let herdr = MockHerdr::new(vec![
        // Pane 1: slow agent (starts as plain bash for 5s, then becomes ready claude).
        MockPane {
            id: "pane-slow-launch".to_owned(),
            agent: None,
            status: "idle".to_owned(),
            screen: "$ ".to_owned(),
            argv: vec!["bash".to_owned()],
        },
        // Pane 2: agent fails to start and remains plain bash shell forever.
        MockPane {
            id: "pane-failed-launch".to_owned(),
            agent: None,
            status: "idle".to_owned(),
            screen: "$ ".to_owned(),
            argv: vec!["bash".to_owned()],
        },
    ]);

    let clock = FakeClock::new(1_700_000_000_000);
    let cfg = SessionCoreConfig {
        state_dir: tmp.path().join("state"),
        approvals_dir: tmp.path().join("approvals"),
        typed_settle_ms: 0,
        key_settle_ms: 0,
        submit_delay_ms: 0,
        ..Default::default()
    };
    let core = SessionCore::new(SessionCoreDeps {
        config: cfg,
        herdr: Arc::clone(&herdr) as Arc<dyn HerdrTransport>,
        clock: Arc::clone(&clock) as Arc<dyn SessionClock>,
        fs: Arc::new(RealSessionFs),
        probe: Arc::new(MockProcessProbe(Arc::clone(&herdr))),
        acp: None,
        browser: None,
        fap_events: None,
        conversation: None,
    })
    .unwrap();

    let sink = MockSink::new();
    let cid = ClientId(88);
    core.register_client(
        cid,
        ClientMeta {
            connection_id: "conn-m36".to_owned(),
            device_id: Some("dev-m36".to_owned()),
            ..ClientMeta::default()
        },
        sink.clone(),
    );
    core.set_client_attached(cid, "pane-slow-launch", true, None)
        .await;
    core.set_client_attached(cid, "pane-failed-launch", true, None)
        .await;

    // Queue first_message for both panes while both are still running plain `bash`.
    let m1 = core
        .queue_first_message(
            "pane-slow-launch".to_owned(),
            "hello slow claude".to_owned(),
            "claude".to_owned(),
            Some("conn-m36".to_owned()),
            None,
        )
        .await
        .expect("queue slow-launch first_message");
    assert_eq!(m1.text, "hello slow claude");

    let m2 = core
        .queue_first_message(
            "pane-failed-launch".to_owned(),
            "echo NEVER_RUN_IN_SHELL".to_owned(),
            "claude".to_owned(),
            Some("conn-m36".to_owned()),
            None,
        )
        .await
        .expect("queue failed-launch first_message");
    assert_eq!(m2.text, "echo NEVER_RUN_IN_SHELL");

    // Advance 5 seconds in 1s increments while both panes are still plain shell.
    for _ in 0..5 {
        clock.now.fetch_add(1_000, Ordering::SeqCst);
        core.tick_once().await;
        assert!(
            herdr.sent_texts().is_empty(),
            "first_message MUST NEVER be written to plain bash shell! sent={:?}",
            herdr.sent_texts()
        );
    }

    // After 5s: `pane-slow-launch` finally brings up `claude` in foreground & idle.
    {
        let mut g = herdr.state.lock().unwrap();
        let p = g
            .panes
            .iter_mut()
            .find(|p| p.id == "pane-slow-launch")
            .unwrap();
        p.agent = Some("claude".to_owned());
        p.status = "idle".to_owned();
        p.argv = vec!["claude".to_owned()];
        p.screen = CLAUDE_IDLE_SCREEN.to_owned();
    }
    clock.now.fetch_add(500, Ordering::SeqCst);
    core.tick_once().await;

    // `pane-slow-launch` MUST now receive its first_message; `pane-failed-launch` MUST NOT!
    let sent = herdr.sent_texts();
    assert!(
        sent.iter()
            .any(|(pid, txt)| pid == "pane-slow-launch" && txt.contains("hello slow claude")),
        "expected slow-launch claude to receive first_message once ready, got {sent:?}"
    );
    assert!(
        !sent.iter().any(|(pid, _)| pid == "pane-failed-launch"),
        "failed-launch shell MUST NEVER receive first_message! got {sent:?}"
    );

    // Advance past startup wait window (120s) on `pane-failed-launch`: still ZERO bytes to shell!
    clock.now.fetch_add(120_000, Ordering::SeqCst);
    core.tick_once().await;
    assert!(
        !herdr
            .sent_texts()
            .iter()
            .any(|(pid, _)| pid == "pane-failed-launch"),
        "failed-launch shell MUST NEVER receive first_message even after timeout!"
    );

    core.stop().await;
}
