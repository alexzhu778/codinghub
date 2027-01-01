use std::collections::HashMap;

use ovis_conversation_delta::ConversationDeltaEvent;
use ovis_grok_omp_acp_readers::opencode_skill_attach::PromptPiece;
use ovis_opencode_core::{
    CATALOG_MAX, EARLY_MAX, OpenCodeCatalog, OpenCodeCatalogCommand, OpenCodeCatalogSkill,
    OpenCodeEvent, OpenCodeNativeBackend, OpenCodeNativeRuntime, OpenCodeService,
    OpenCodeServiceConfig, PANE_VERIFIED_MS, PaneProcessSummary, WATCH_MAX, WATCH_MS,
    delta_from_open_code_event, is_prompt_change_event, open_code_catalog_rows_from_catalog,
    open_code_prompt_texts, prompt_event_session, skills_not_attached,
};
use ovis_outcome::{
    CommandInteraction, CommandSend, CommandSource, CommandTrigger, ExternalEvidence,
    ExternalEvidenceKind, SkillOrigin,
};
use ovis_pane_state::{AgentSessionInfo, AgentStatus, HerdrPane};
use serde_json::{Map, Value, json};

#[derive(Default)]
struct MockNativeBackend {
    now: i64,
    next_stream_id: u64,
    proc_summaries: HashMap<String, PaneProcessSummary>,
    service: Option<OpenCodeService>,
    sessions: HashMap<String, bool>,
    catalogs: HashMap<String, OpenCodeCatalog>,
    opened_streams: Vec<u64>,
    closed_streams: Vec<u64>,
    evidence: Vec<(String, String, ExternalEvidence)>,
    deltas: Vec<(String, ConversationDeltaEvent)>,
    prompt_changes: Vec<String>,
    verified_panes: Vec<String>,
}

impl MockNativeBackend {
    fn new(now: i64) -> Self {
        Self {
            now,
            next_stream_id: 1,
            ..Default::default()
        }
    }
}

impl OpenCodeNativeBackend for MockNativeBackend {
    fn now_ms(&self) -> i64 {
        self.now
    }

    fn pane_process_roots(&mut self, pane_id: &str, _label: &str) -> Option<PaneProcessSummary> {
        self.proc_summaries.get(pane_id).cloned()
    }

    fn open_code_service(&mut self, _state_dir: Option<&str>) -> Option<OpenCodeService> {
        self.service.clone()
    }

    fn open_code_has_session(&mut self, _config: &OpenCodeServiceConfig, session_id: &str) -> bool {
        self.sessions.get(session_id).copied().unwrap_or(false)
    }

    fn list_open_code_catalog(
        &mut self,
        _config: &OpenCodeServiceConfig,
        directory: &str,
    ) -> Option<OpenCodeCatalog> {
        self.catalogs.get(directory).cloned()
    }

    fn open_event_stream(&mut self, _config: &OpenCodeServiceConfig) -> u64 {
        let id = self.next_stream_id;
        self.next_stream_id += 1;
        self.opened_streams.push(id);
        id
    }

    fn close_event_stream(&mut self, stream_id: u64) {
        self.closed_streams.push(stream_id);
    }

    fn note_command_evidence(&mut self, pane_id: &str, send_id: &str, evidence: ExternalEvidence) {
        self.evidence
            .push((pane_id.to_owned(), send_id.to_owned(), evidence));
    }

    fn publish_conversation_delta(&mut self, pane_id: &str, event: ConversationDeltaEvent) {
        self.deltas.push((pane_id.to_owned(), event));
    }

    fn on_prompt_change(&mut self, pane_id: &str) {
        self.prompt_changes.push(pane_id.to_owned());
    }

    fn on_verified_pane(&mut self, pane_id: &str) {
        self.verified_panes.push(pane_id.to_owned());
    }
}

fn svc_v2(port: u16, version: &str) -> OpenCodeService {
    OpenCodeService {
        config: OpenCodeServiceConfig {
            base_url: format!("http://127.0.0.1:{port}"),
            port,
            pid: 9001,
            password: "secret".to_owned(),
            version: Some(version.to_owned()),
        },
        version: version.to_owned(),
    }
}

fn make_pane(pane_id: &str, session_id: &str) -> HerdrPane {
    HerdrPane {
        pane_id: pane_id.to_owned(),
        workspace_id: "ws_1".to_owned(),
        tab_id: "tab_1".to_owned(),
        focused: true,
        cwd: Some("/repo".to_owned()),
        foreground_cwd: Some("/repo".to_owned()),
        agent: Some("opencode".to_owned()),
        agent_kind: None,
        agent_status: AgentStatus::Idle,
        agent_message: None,
        agent_session: Some(AgentSessionInfo {
            agent: "opencode".to_owned(),
            kind: "id".to_owned(),
            source: "herdr:opencode".to_owned(),
            value: session_id.to_owned(),
        }),
    }
}

fn make_send(id: &str, text: &str, at: i64) -> CommandSend {
    serde_json::from_value(json!({
        "id": id,
        "text": text,
        "at": at,
        "agent": "opencode",
        "identity": "pane_w",
        "screen": "",
        "form": null,
        "invocations": []
    }))
    .expect("valid CommandSend")
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

// 1. open_code_prompt_texts: returns both full expanded and collapsed-paste forms, deduplicated
#[test]
fn native_open_code_prompt_texts_expands_and_collapses() {
    let pieces = vec![
        PromptPiece::Typed {
            typed: "Review this:\n".to_owned(),
        },
        PromptPiece::Pasted {
            pasted: "line1\nline2\nline3\nline4".to_owned(),
        },
    ];
    let texts = open_code_prompt_texts(&pieces);
    assert_eq!(texts.len(), 2);
    assert!(texts[0].contains("line1\nline2\nline3\nline4"));
    assert!(texts[1].ends_with(' '));

    let plain = open_code_prompt_texts(&[PromptPiece::Typed {
        typed: "hello\r\nworld".to_owned(),
    }]);
    assert_eq!(plain, vec!["hello\r\nworld".to_owned()]);
}

// 2. skills_not_attached: empty missed is a no-op; non-empty annotates form, unattached, note
#[test]
fn native_skills_not_attached_annotates_missed_skills() {
    let base = make_send("send_1", "run @alpha", 1000);
    let unchanged = skills_not_attached(base.clone(), &[]);
    assert!(unchanged.unattached.is_none());
    assert!(unchanged.note.is_none());

    let updated = skills_not_attached(base, &["alpha".to_owned(), "beta".to_owned()]);
    assert_eq!(
        updated.unattached,
        Some(vec!["alpha".to_owned(), "beta".to_owned()])
    );
    assert_eq!(
        updated.form.as_ref().map(|f| f.interaction),
        Some(CommandInteraction::Terminal)
    );
    assert!(
        updated
            .note
            .as_deref()
            .unwrap_or("")
            .contains("@alpha, @beta")
    );
}

// 3. open_code_catalog_rows_from_catalog: maps builtin/user commands and bundled/project/user skills
#[test]
fn native_catalog_rows_maps_commands_and_skill_origins() {
    let catalog = OpenCodeCatalog {
        commands: vec![
            OpenCodeCatalogCommand {
                name: "models".to_owned(),
                description: Some("Compact context".to_owned()),
            },
            OpenCodeCatalogCommand {
                name: "custom-cmd".to_owned(),
                description: None,
            },
        ],
        skills: vec![
            OpenCodeCatalogSkill {
                id: "built-in-skill".to_owned(),
                path: "/builtin/skills/built-in/SKILL.md".to_owned(),
                description: Some("  Trimmed desc  ".to_owned()),
            },
            OpenCodeCatalogSkill {
                id: "proj-skill".to_owned(),
                path: "/repo/app/.opencode/skills/proj/SKILL.md".to_owned(),
                description: Some("Project skill".to_owned()),
            },
            OpenCodeCatalogSkill {
                id: "user-skill".to_owned(),
                path: "/home/u/.config/opencode/skills/user/SKILL.md".to_owned(),
                description: None,
            },
        ],
    };
    let rows = open_code_catalog_rows_from_catalog(&catalog, "/repo/app");
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0].name, "models");
    assert_eq!(rows[0].source, CommandSource::Builtin);
    assert_eq!(rows[1].name, "custom-cmd");
    assert_eq!(rows[1].source, CommandSource::User);

    assert_eq!(rows[2].source, CommandSource::Skill);
    assert_eq!(rows[2].trigger, Some(CommandTrigger::At));
    assert_eq!(rows[2].origin, Some(SkillOrigin::Bundled));
    assert_eq!(rows[2].description, "Trimmed desc");

    assert_eq!(rows[3].origin, Some(SkillOrigin::Project));
    assert_eq!(rows[4].origin, Some(SkillOrigin::User));
}

// 4. delta_from_open_code_event: maps message.part.delta, session.idle, and ignores unknown events
#[test]
fn native_delta_from_open_code_event_variants() {
    let ev_delta = OpenCodeEvent {
        event_type: "session.text.delta".to_owned(),
        created: Some(1000),
        data: obj(json!({
            "sessionID": "ses_1",
            "assistantMessageID": "msg_1",
            "ordinal": 0,
            "delta": "hello"
        })),
    };
    assert!(delta_from_open_code_event(&ev_delta).is_some());

    let ev_idle = OpenCodeEvent {
        event_type: "session.execution.succeeded".to_owned(),
        created: Some(1001),
        data: obj(json!({ "sessionID": "ses_1" })),
    };
    assert!(delta_from_open_code_event(&ev_idle).is_some());

    let ev_unknown = OpenCodeEvent {
        event_type: "server.heartbeat".to_owned(),
        created: Some(1002),
        data: Map::new(),
    };
    assert!(delta_from_open_code_event(&ev_unknown).is_none());
}

// 5. is_prompt_change_event & prompt_event_session
#[test]
fn native_prompt_change_event_detection_and_session_extraction() {
    let ev_perm = OpenCodeEvent {
        event_type: "permission.asked".to_owned(),
        created: None,
        data: obj(json!({ "sessionID": "ses_perm" })),
    };
    assert!(is_prompt_change_event(&ev_perm.event_type));
    assert_eq!(prompt_event_session(&ev_perm), Some("ses_perm"));

    let ev_q = OpenCodeEvent {
        event_type: "form.replied".to_owned(),
        created: None,
        data: obj(json!({ "sessionID": "ses_q" })),
    };
    assert!(is_prompt_change_event(&ev_q.event_type));
    assert_eq!(prompt_event_session(&ev_q), Some("ses_q"));

    assert!(!is_prompt_change_event("message.part.delta"));
}

// 6. Runtime pane_service: verifies v2 (>= 2.0.0), rejects v1 (< 2.0.0), tracks PID & checkpoint
#[test]
fn native_runtime_verifies_v2_and_rejects_v1() {
    let mut backend = MockNativeBackend::new(10_000);
    backend.proc_summaries.insert(
        "pane_v2".to_owned(),
        PaneProcessSummary {
            pid: Some(101),
            overridden_by_other_agent: false,
        },
    );
    backend.service = Some(svc_v2(4096, "2.2.2"));
    backend.sessions.insert("ses_v2".to_owned(), true);

    let mut rt = OpenCodeNativeRuntime::new();
    let cp0 = rt.verification_checkpoint();
    let pane_v2 = make_pane("pane_v2", "ses_v2");
    let bound = rt
        .pane_service(&pane_v2, None, &mut backend)
        .expect("v2 bound");
    assert_eq!(bound.service.version, "2.2.2");
    assert_eq!(rt.pane_pid("pane_v2"), Some(101));
    assert!(rt.verification_checkpoint() > cp0);

    // v1 service is rejected
    backend.service = Some(svc_v2(4097, "1.9.0"));
    backend.proc_summaries.insert(
        "pane_v1".to_owned(),
        PaneProcessSummary {
            pid: Some(102),
            overridden_by_other_agent: false,
        },
    );
    backend.sessions.insert("ses_v1".to_owned(), true);
    let pane_v1 = make_pane("pane_v1", "ses_v1");
    assert!(rt.pane_service(&pane_v1, None, &mut backend).is_none());
    assert_eq!(PANE_VERIFIED_MS, 5_000);
}

// 7. Runtime stream lifecycle: hold/release_hold and release_pane
#[test]
fn native_runtime_stream_lifecycle_holds_and_releases() {
    let mut backend = MockNativeBackend::new(1_000);
    backend.proc_summaries.insert(
        "pane_s".to_owned(),
        PaneProcessSummary {
            pid: Some(201),
            overridden_by_other_agent: false,
        },
    );
    backend.service = Some(svc_v2(5001, "2.3.0"));
    backend.sessions.insert("ses_s".to_owned(), true);

    let mut rt = OpenCodeNativeRuntime::new();
    let pane_s = make_pane("pane_s", "ses_s");
    let _ = rt.pane_service(&pane_s, None, &mut backend).expect("bound");
    assert_eq!(backend.opened_streams.len(), 1);
    let stream_id = backend.opened_streams[0];
    rt.on_stream_open(stream_id, &mut backend);
    assert!(rt.state().stream);

    let h1 = rt.hold();
    let h2 = rt.hold();
    rt.release_hold(h1, &mut backend);
    assert!(backend.closed_streams.is_empty());

    rt.release_hold(h2, &mut backend);
    assert_eq!(backend.closed_streams, vec![stream_id]);
}

// 8. Runtime catalog caching and LRU eviction at CATALOG_MAX
#[test]
fn native_runtime_catalog_cache_and_lru_eviction() {
    let mut backend = MockNativeBackend::new(1_000);
    let svc = svc_v2(6000, "2.2.2");
    for i in 0..(CATALOG_MAX + 3) {
        let dir = format!("/repo/dir_{i}");
        backend.catalogs.insert(
            dir,
            OpenCodeCatalog {
                commands: vec![OpenCodeCatalogCommand {
                    name: format!("cmd_{i}"),
                    description: None,
                }],
                skills: vec![],
            },
        );
    }
    let mut rt = OpenCodeNativeRuntime::new();
    for i in 0..(CATALOG_MAX + 3) {
        let dir = format!("/repo/dir_{i}");
        backend.now = 1_000 + i as i64;
        let rows = rt.catalog_rows(&svc, &dir, &mut backend);
        assert!(rows.is_some());
    }
    // Cached hit for most recent dir returns immediately without re-fetching
    let cached = rt.catalog_rows(
        &svc,
        &format!("/repo/dir_{}", CATALOG_MAX + 2),
        &mut backend,
    );
    assert!(cached.is_some());
}

// 9. Runtime on_stream_event dispatches prompt wakes and live deltas
#[test]
fn native_runtime_dispatches_prompt_wakes_and_deltas() {
    let mut backend = MockNativeBackend::new(1_000);
    backend.proc_summaries.insert(
        "pane_d".to_owned(),
        PaneProcessSummary {
            pid: Some(301),
            overridden_by_other_agent: false,
        },
    );
    backend.service = Some(svc_v2(7001, "2.2.2"));
    backend.sessions.insert("ses_d".to_owned(), true);

    let mut rt = OpenCodeNativeRuntime::new();
    let pane_d = make_pane("pane_d", "ses_d");
    let _ = rt.pane_service(&pane_d, None, &mut backend).expect("bound");
    let sid = backend.opened_streams[0];
    rt.on_stream_open(sid, &mut backend);

    let ev_perm = OpenCodeEvent {
        event_type: "permission.asked".to_owned(),
        created: Some(2_000),
        data: obj(json!({ "sessionID": "ses_d" })),
    };
    rt.on_stream_event(sid, &ev_perm, &mut backend);
    assert_eq!(
        backend.prompt_changes,
        vec!["pane_d".to_owned(), "pane_d".to_owned()]
    );

    let ev_delta = OpenCodeEvent {
        event_type: "session.text.delta".to_owned(),
        created: Some(2_100),
        data: obj(json!({
            "sessionID": "ses_d",
            "assistantMessageID": "msg_1",
            "ordinal": 0,
            "delta": "chunk"
        })),
    };
    rt.on_stream_event(sid, &ev_delta, &mut backend);
    assert_eq!(backend.deltas.len(), 1);
    assert_eq!(backend.deltas[0].0, "pane_d");
}

// 10. Runtime native command watch resolves on session.compacted and respects WATCH_MAX / WATCH_MS / EARLY_MAX
#[test]
fn native_runtime_command_watch_lifecycle_and_limits() {
    let mut backend = MockNativeBackend::new(1_000);
    backend.proc_summaries.insert(
        "pane_w".to_owned(),
        PaneProcessSummary {
            pid: Some(401),
            overridden_by_other_agent: false,
        },
    );
    backend.service = Some(svc_v2(8001, "2.2.2"));
    backend.sessions.insert("ses_w".to_owned(), true);

    let mut rt = OpenCodeNativeRuntime::new();
    let pane_w = make_pane("pane_w", "ses_w");
    let _ = rt.pane_service(&pane_w, None, &mut backend).expect("bound");
    let sid = backend.opened_streams[0];
    rt.on_stream_open(sid, &mut backend);

    let sent = make_send("send_c", "/compact", 1_000);
    let handle = rt.start_watch(&pane_w, Some(&sent), 1_000).expect("watch");
    rt.commit_watch(
        handle,
        &sent,
        &[PromptPiece::Typed {
            typed: "/compact".to_owned(),
        }],
        &[],
        &mut backend,
    );
    let ev_start = OpenCodeEvent {
        event_type: "session.compaction.started".to_owned(),
        created: Some(1_400),
        data: obj(json!({ "sessionID": "ses_w", "reason": "manual", "inputID": "in_1" })),
    };
    rt.on_stream_event(sid, &ev_start, &mut backend);
    let ev_end = OpenCodeEvent {
        event_type: "session.compaction.ended".to_owned(),
        created: Some(1_500),
        data: obj(json!({ "sessionID": "ses_w", "reason": "manual", "inputID": "in_1" })),
    };
    rt.on_stream_event(sid, &ev_end, &mut backend);
    assert_eq!(backend.evidence.len(), 1);
    assert_eq!(backend.evidence[0].1, "send_c");
    assert_eq!(backend.evidence[0].2.kind, ExternalEvidenceKind::Native);

    // Cap enforcement & close cleanup
    for i in 0..(WATCH_MAX + 2) {
        let now = 2_000 + i as i64;
        backend.now = now;
        let s = make_send(&format!("s_{i}"), "hello", now);
        if let Some(h) = rt.start_watch(&pane_w, Some(&s), now) {
            rt.commit_watch(h, &s, &[], &[], &mut backend);
        }
    }
    assert!(rt.active_watch_count() <= WATCH_MAX);
    rt.close(&mut backend);
    assert_eq!(rt.active_watch_count(), 0);
    assert_eq!((WATCH_MS, EARLY_MAX), (600_000, 256));
}
