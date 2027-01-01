use std::collections::HashMap;

use ovis_approvals_ext::codex_status::{ServedStatus, ServedThreadSettings};
use ovis_conv_aux::ConvAuxError;
use ovis_conv_aux::conversation_monitor::{
    AcpHistorySnapshot, ConversationMonitor, MonitorHost, NativeTranscript,
};
use ovis_conversation_and_ledgers::conversation_shared::{
    ConversationNotStarted, ConversationUnavailable,
};
use ovis_pane_state::SessionSnapshot;

struct MockMonitorHost {
    now: u64,
    identities: HashMap<String, String>,
    transcripts: HashMap<String, Result<NativeTranscript, &'static str>>,
    acp: HashMap<String, AcpHistorySnapshot>,
    codex_status: HashMap<String, ServedStatus>,
    agy_db: HashMap<String, String>,
    events: Vec<(String, String)>,
}

impl MockMonitorHost {
    fn new() -> Self {
        Self {
            now: 1_000,
            identities: HashMap::new(),
            transcripts: HashMap::new(),
            acp: HashMap::new(),
            codex_status: HashMap::new(),
            agy_db: HashMap::new(),
            events: Vec::new(),
        }
    }
}

impl MonitorHost for MockMonitorHost {
    fn now_ms(&self) -> u64 {
        self.now
    }

    fn file_identity(&self, path: &str) -> String {
        self.identities
            .get(path)
            .cloned()
            .unwrap_or_else(|| "missing".to_string())
    }

    fn acp_history(&self, pane_id: &str) -> Option<AcpHistorySnapshot> {
        self.acp.get(pane_id).cloned()
    }

    fn agy_database_path(&self, transcript_path: &str) -> Option<String> {
        self.agy_db.get(transcript_path).cloned()
    }

    fn served_codex_status(&self, pane_id: &str) -> Option<ServedStatus> {
        self.codex_status.get(pane_id).cloned()
    }

    fn session_snapshot(&mut self) -> ovis_conv_aux::Result<SessionSnapshot> {
        Ok(SessionSnapshot::default())
    }

    fn pane_transcript(
        &mut self,
        pane_id: &str,
        _snapshot: &SessionSnapshot,
    ) -> ovis_conv_aux::Result<NativeTranscript> {
        match self.transcripts.get(pane_id) {
            Some(Ok(t)) => Ok(t.clone()),
            Some(Err("not_started")) => Err(ConvAuxError::from(ConversationNotStarted::new(
                "sess-1",
                Some("codex-transcript".to_string()),
                Some("id-1".to_string()),
            ))),
            Some(Err(reason)) => Err(ConvAuxError::from(ConversationUnavailable::new(
                *reason, None, None, None,
            ))),
            None => Err(ConvAuxError::from(ConversationUnavailable::new(
                "no_session_path",
                None,
                None,
                None,
            ))),
        }
    }

    fn on_changed(&mut self, pane_id: &str, signature: &str) {
        self.events
            .push((pane_id.to_string(), signature.to_string()));
    }
}

#[test]
fn emits_22_char_signature_on_file_identity_change_and_deduplicates() {
    let mut host = MockMonitorHost::new();
    host.transcripts.insert(
        "p1".to_string(),
        Ok(NativeTranscript::File {
            source: "claude-transcript".to_string(),
            path: "/tmp/c.jsonl".to_string(),
        }),
    );
    host.identities
        .insert("/tmp/c.jsonl".to_string(), "1:2:100:10:10".to_string());

    let mut mon = ConversationMonitor::new("fixed-salt");
    mon.watch("p1", &mut host);
    assert_eq!(mon.size(), 1);
    assert_eq!(host.events.len(), 1);
    assert_eq!(host.events[0].1.len(), 22);

    // Polling again without change emits nothing
    mon.poll(&mut host);
    assert_eq!(host.events.len(), 1);

    // Updating file identity emits a new signature
    host.identities
        .insert("/tmp/c.jsonl".to_string(), "1:2:200:20:20".to_string());
    mon.poll(&mut host);
    assert_eq!(host.events.len(), 2);
    assert_ne!(host.events[0].1, host.events[1].1);
}

#[test]
fn tracks_opencode_wal_and_session_changes() {
    let mut host = MockMonitorHost::new();
    host.transcripts.insert(
        "p1".to_string(),
        Ok(NativeTranscript::OpenCode {
            path: "/tmp/opencode.db".to_string(),
            session: "ses_1".to_string(),
        }),
    );
    host.identities
        .insert("/tmp/opencode.db".to_string(), "1:1:10:1:1".to_string());
    host.identities
        .insert("/tmp/opencode.db-wal".to_string(), "1:2:5:1:1".to_string());

    let mut mon = ConversationMonitor::new("salt");
    mon.watch("p1", &mut host);
    assert_eq!(host.events.len(), 1);

    // WAL file change triggers notification even when main DB file is unchanged
    host.identities
        .insert("/tmp/opencode.db-wal".to_string(), "1:2:99:2:2".to_string());
    mon.poll(&mut host);
    assert_eq!(host.events.len(), 2);
}

#[test]
fn tracks_codex_served_settings_only_when_thread_matches() {
    let mut host = MockMonitorHost::new();
    let thread = "019a0000-0000-7000-8000-000000000001";
    let rollout = format!("/tmp/rollout-2026-10-01T00-00-00-{thread}.jsonl");
    host.transcripts.insert(
        "p1".to_string(),
        Ok(NativeTranscript::Codex {
            path: rollout.clone(),
        }),
    );
    host.identities.insert(rollout, "1:1:50:1:1".to_string());

    let mut mon = ConversationMonitor::new("salt");
    mon.watch("p1", &mut host);
    assert_eq!(host.events.len(), 1);

    // Mismatched thread does not wake monitor
    host.codex_status.insert(
        "p1".to_string(),
        ServedStatus {
            thread_id: "019a0000-0000-7000-8000-999999999999".to_string(),
            context: None,
            model: None,
            settings: Some(ServedThreadSettings {
                model: Some("gpt-5".to_string()),
                effort: Some("high".to_string()),
                plan: None,
                initial: None,
            }),
        },
    );
    mon.poll(&mut host);
    assert_eq!(host.events.len(), 1);

    // Matching thread wakes monitor on settings change
    host.codex_status.insert(
        "p1".to_string(),
        ServedStatus {
            thread_id: thread.to_string(),
            context: None,
            model: None,
            settings: Some(ServedThreadSettings {
                model: Some("gpt-5".to_string()),
                effort: Some("high".to_string()),
                plan: Some(true),
                initial: None,
            }),
        },
    );
    mon.poll(&mut host);
    assert_eq!(host.events.len(), 2);
}

#[test]
fn tracks_acp_history_and_agy_catalog_wal() {
    let mut host = MockMonitorHost::new();
    host.transcripts.insert(
        "acp1".to_string(),
        Ok(NativeTranscript::Acp {
            path: "/acp/1".to_string(),
        }),
    );
    host.acp.insert(
        "acp1".to_string(),
        AcpHistorySnapshot {
            path: "/acp/1".to_string(),
            signature: "sig-a".to_string(),
        },
    );
    host.transcripts.insert(
        "agy1".to_string(),
        Ok(NativeTranscript::Agy {
            path: "/tmp/agy.pb".to_string(),
        }),
    );
    host.identities
        .insert("/tmp/agy.pb".to_string(), "1:1:10:1:1".to_string());
    host.agy_db
        .insert("/tmp/agy.pb".to_string(), "/tmp/state.vscdb".to_string());
    host.identities
        .insert("/tmp/state.vscdb".to_string(), "1:2:20:1:1".to_string());

    let mut mon = ConversationMonitor::new("salt");
    mon.watch("acp1", &mut host);
    mon.watch("agy1", &mut host);
    assert_eq!(host.events.len(), 2);

    host.acp.get_mut("acp1").expect("acp").signature = "sig-b".to_string();
    host.identities
        .insert("/tmp/state.vscdb-wal".to_string(), "1:3:40:2:2".to_string());
    mon.poll(&mut host);
    assert_eq!(host.events.len(), 4);
}

#[test]
fn unavailable_not_started_wakes_on_codex_settings_and_stop_clears_panes() {
    let mut host = MockMonitorHost::new();
    host.transcripts
        .insert("p1".to_string(), Err("not_started"));

    let mut mon = ConversationMonitor::new("salt");
    mon.watch("p1", &mut host);
    assert_eq!(host.events.len(), 1);

    // Codex mode switch while greeting still shown wakes unavailable pane
    host.codex_status.insert(
        "p1".to_string(),
        ServedStatus {
            thread_id: "t1".to_string(),
            context: None,
            model: None,
            settings: Some(ServedThreadSettings {
                model: Some("gpt-5".to_string()),
                effort: None,
                plan: Some(true),
                initial: None,
            }),
        },
    );
    mon.poll(&mut host);
    assert_eq!(host.events.len(), 2);

    mon.unwatch("p1");
    assert_eq!(mon.size(), 0);
    mon.stop();
    assert!(mon.is_stopped());
    mon.watch("p2", &mut host);
    assert_eq!(mon.size(), 0);
}
