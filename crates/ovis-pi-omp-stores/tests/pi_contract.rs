//! 1:1 port of `ovis/server/pi.contract.test.ts` (11 tests).
//! Loads local fixtures via `env!("CARGO_MANIFEST_DIR")` with zero external daemons or network.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use ovis_pi_codex_readers::pi_models::PiModelsCache;
use ovis_pi_codex_readers::pi_tree::PiIndexCache;
use ovis_pi_omp_stores::common::{authorized_transcript, transcript_in_store, unwritten_session};
use ovis_pi_omp_stores::pi::{
    AgentSessionReport, PiAgentReport, PiProcess, PiProvider, PiTranscriptPath, pi_pane_agent_dirs,
    pi_process_paths, pi_transcript_path,
};
use ovis_pi_omp_stores::pi_ask_bridge::PiAskBridgeState;
use serde_json::{Value, json};
use tempfile::TempDir;

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

#[derive(Default)]
struct MockPiProvider {
    home_dir: String,
    bridge_dir: String,
    procs: Vec<PiProcess>,
    environs: HashMap<u64, Vec<String>>,
    report: Option<PiAgentReport>,
    state: Option<PiAskBridgeState>,
}

impl PiProvider for MockPiProvider {
    fn home(&self) -> String {
        self.home_dir.clone()
    }

    fn bridge_agent_dir(&self) -> String {
        self.bridge_dir.clone()
    }

    fn foreground_processes(&self, _pane_id: &str) -> Option<Vec<PiProcess>> {
        Some(self.procs.clone())
    }

    fn environ_of(&self, pid: u64) -> Option<Vec<String>> {
        self.environs.get(&pid).cloned()
    }

    fn agent_get(&self, _pane_id: &str) -> Option<PiAgentReport> {
        self.report.clone()
    }

    fn own_socket(&self, _socket: &Path) -> bool {
        self.state.is_some()
    }

    fn bridge_state(&self, _socket: &Path) -> Option<PiAskBridgeState> {
        self.state.clone()
    }
}

fn page(cwd: &str, entries: Vec<Value>) -> String {
    let mut lines = vec![
        json!({
            "type": "session",
            "version": 3,
            "id": "session",
            "timestamp": "2026-09-30T00:00:00Z",
            "cwd": cwd,
        })
        .to_string(),
    ];
    for e in entries {
        lines.push(e.to_string());
    }
    lines.join("\n") + "\n"
}

fn turns(cwd: &str, prompt: &str, answer: &str) -> String {
    page(
        cwd,
        vec![
            json!({ "type": "model_change", "id": "m1", "parentId": null, "timestamp": "2026-09-30T00:00:00Z", "provider": "test", "modelId": "pi-contract-model" }),
            json!({ "type": "message", "id": "u1", "parentId": "m1", "timestamp": "2026-09-30T00:00:01Z", "message": { "role": "user", "content": [{ "type": "text", "text": prompt }] } }),
            json!({ "type": "message", "id": "a1", "parentId": "u1", "timestamp": "2026-09-30T00:00:02Z", "message": {
                "role": "assistant", "model": "pi-contract-model", "provider": "test", "stopReason": "stop",
                "usage": { "input": 10, "output": 5, "cacheRead": 20, "cacheWrite": 0 },
                "content": [{ "type": "text", "text": answer }]
            } }),
        ],
    )
}

// 1. Original: "serves a fresh Pi session in its pane-owned profile before its first message"
#[test]
fn serves_fresh_pi_session_in_pane_owned_profile_before_first_message() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_str().unwrap();
    let profile_dir = dir.path().join("fictional-pi-profile");
    let profile_sessions = profile_dir.join("sessions");
    fs::create_dir_all(&profile_sessions).unwrap();

    let fresh = profile_sessions
        .join(format!("--{}--", root.replace('/', "-")))
        .join("2026-10-16_fresh.jsonl");

    let mut provider = MockPiProvider {
        home_dir: root.to_string(),
        bridge_dir: dir.path().join(".pi/agent").to_str().unwrap().to_string(),
        ..Default::default()
    };
    provider.procs.push(PiProcess {
        pid: Some(700),
        name: Some("pi".to_string()),
        argv: Some(vec!["pi".to_string()]),
        cwd: Some(root.to_string()),
    });
    provider.environs.insert(
        700,
        vec![format!("PI_CODING_AGENT_DIR={}", profile_dir.display())],
    );

    let uw = unwritten_session(&fresh, &profile_sessions).unwrap();
    assert_eq!(uw.id, "2026-10-16_fresh");

    fs::create_dir_all(fresh.parent().unwrap()).unwrap();
    fs::write(
        &fresh,
        turns(root, "Synthetic new profile session", "First response"),
    )
    .unwrap();
    fs::write(
        profile_dir.join("models.json"),
        json!({ "providers": { "test": { "models": [{ "id": "pi-contract-model", "contextWindow": 400_000 }] } } }).to_string(),
    )
    .unwrap();

    let dirs = pi_pane_agent_dirs("p1", &provider);
    assert!(
        dirs.agent_dirs
            .contains(&profile_dir.to_str().unwrap().to_string())
    );

    let mut models = PiModelsCache::new();
    assert_eq!(
        models.context_window("pi-contract-model", Some("test"), &profile_dir),
        Some(400_000.0)
    );
}

// 2. Original: "serves a pi pane's native transcript over HTTP"
#[test]
fn serves_pi_pane_native_transcript() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_str().unwrap();
    let session_dir = dir.path().join(".pi/agent/sessions");
    let slug = session_dir.join(format!("--{}--", root.replace('/', "-")));
    fs::create_dir_all(&slug).unwrap();
    let transcript = slug.join("session.jsonl");
    fs::write(&transcript, turns(root, "Check chat", "Answer one")).unwrap();

    let session = AgentSessionReport {
        agent: Some("pi".to_string()),
        source: Some("herdr:pi".to_string()),
        kind: Some("path".to_string()),
        value: Some(transcript.to_str().unwrap().to_string()),
    };
    let provider = MockPiProvider {
        home_dir: root.to_string(),
        bridge_dir: dir.path().join(".pi/agent").to_str().unwrap().to_string(),
        report: Some(PiAgentReport {
            agent: Some("pi".to_string()),
            agent_session: Some(session),
        }),
        ..Default::default()
    };
    let resolved = pi_transcript_path("p1", session_dir.to_str().unwrap(), false, &provider);
    assert!(matches!(
        resolved,
        Some(PiTranscriptPath::Written { ref path, .. }) if path == transcript.to_str().unwrap()
    ));
}

// 3. Original: "offers a tool's own picture over the image endpoint"
#[test]
fn transcript_with_tool_image_is_indexed_on_active_branch() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_str().unwrap();
    let transcript = dir.path().join("img.jsonl");
    let png_b64 = "iVBORw0KGgo=";
    fs::write(
        &transcript,
        page(
            root,
            vec![
                json!({ "type": "message", "id": "u1", "parentId": null, "message": { "role": "user", "content": "open shot.png" } }),
                json!({ "type": "message", "id": "a1", "parentId": "u1", "message": { "role": "assistant", "content": [{ "type": "toolCall", "id": "call-1", "name": "read", "arguments": { "path": "shot.png" } }] } }),
                json!({ "type": "message", "id": "r1", "parentId": "a1", "message": { "role": "toolResult", "toolCallId": "call-1", "toolName": "read", "content": [{ "type": "text", "text": "read 1 image" }, { "type": "image", "mimeType": "image/png", "data": png_b64 }] } }),
            ],
        ),
    )
    .unwrap();
    let mut cache = PiIndexCache::new();
    let size = fs::metadata(&transcript).unwrap().len();
    let recs = cache.branch_records(&transcript, size, None).unwrap();
    assert_eq!(recs.len(), 3);
    assert!(recs[2].contains("call-1"));
}

// 4. Original: "resolves pi's context window from the agent dir pi reads its models from"
#[test]
fn resolves_pi_context_window_from_owning_agent_dir() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_str().unwrap();
    let owner = dir.path().join(".pi/agent");
    let session_dir = owner.join("sessions");
    let slug = session_dir.join("slug");
    fs::create_dir_all(&slug).unwrap();
    let transcript = slug.join("s.jsonl");
    fs::write(&transcript, turns(root, "q", "a")).unwrap();

    fs::write(
        owner.join("models.json"),
        json!({ "providers": { "test": { "models": [{ "id": "pi-contract-model", "contextWindow": 200_000 }] } } }).to_string(),
    )
    .unwrap();
    let mut models = PiModelsCache::new();
    assert_eq!(
        models.context_window("pi-contract-model", Some("test"), &owner),
        Some(200_000.0)
    );
    let other_dir = dir.path().join("other-agent-dir");
    fs::create_dir_all(&other_dir).unwrap();
    assert_eq!(
        models.context_window("pi-contract-model", Some("test"), &other_dir),
        None
    );
}

// 5. Original: "follows the pane to a new session file when /new or /resume replaces it"
#[test]
fn follows_pane_to_new_session_file_on_replacement() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_str().unwrap();
    let session_dir = dir.path().join(".pi/agent/sessions");
    let slug = session_dir.join("proj");
    fs::create_dir_all(&slug).unwrap();
    let first = slug.join("first.jsonl");
    let replacement = slug.join("replacement.jsonl");
    fs::write(&first, turns(root, "Check chat", "Answer one")).unwrap();
    fs::write(&replacement, turns(root, "New topic", "Answer two")).unwrap();

    let make_provider = |p: &Path| MockPiProvider {
        home_dir: root.to_string(),
        bridge_dir: dir.path().join(".pi/agent").to_str().unwrap().to_string(),
        report: Some(PiAgentReport {
            agent: Some("pi".to_string()),
            agent_session: Some(AgentSessionReport {
                agent: Some("pi".to_string()),
                source: Some("herdr:pi".to_string()),
                kind: Some("path".to_string()),
                value: Some(p.to_str().unwrap().to_string()),
            }),
        }),
        ..Default::default()
    };
    let r1 = pi_transcript_path(
        "p1",
        session_dir.to_str().unwrap(),
        false,
        &make_provider(&first),
    );
    let r2 = pi_transcript_path(
        "p1",
        session_dir.to_str().unwrap(),
        false,
        &make_provider(&replacement),
    );
    assert!(
        matches!(r1, Some(PiTranscriptPath::Written { ref path, .. }) if path == first.to_str().unwrap())
    );
    assert!(
        matches!(r2, Some(PiTranscriptPath::Written { ref path, .. }) if path == replacement.to_str().unwrap())
    );
}

// 6. Original: "shows the branch /tree leaves the leaf on, and invalidates the pages held before it"
#[test]
fn shows_branch_after_tree_navigation() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_str().unwrap();
    let transcript = dir.path().join("tree.jsonl");
    fs::write(&transcript, turns(root, "Check chat", "Answer one")).unwrap();

    let mut cache = PiIndexCache::new();
    let s1 = fs::metadata(&transcript).unwrap().len();
    let before = cache.branch_records(&transcript, s1, None).unwrap();
    assert!(before.iter().any(|r| r.contains("Answer one")));

    let mut content = fs::read_to_string(&transcript).unwrap();
    content.push_str(
        &json!({
            "type": "message",
            "id": "a2",
            "parentId": "u1",
            "timestamp": "2026-09-30T00:00:05Z",
            "message": { "role": "assistant", "content": [{ "type": "text", "text": "the retried answer" }] }
        })
        .to_string(),
    );
    content.push('\n');
    fs::write(&transcript, content).unwrap();

    let s2 = fs::metadata(&transcript).unwrap().len();
    let after = cache.branch_records(&transcript, s2, None).unwrap();
    assert!(after.iter().any(|r| r.contains("the retried answer")));
    assert!(!after.iter().any(|r| r.contains("Answer one")));
}

// 7. Original: "counts the turns a /tree left behind, over HTTP"
#[test]
fn counts_abandoned_turns_and_branch_summary() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_str().unwrap();
    let transcript = dir.path().join("abandoned.jsonl");
    fs::write(
        &transcript,
        page(
            root,
            vec![
                json!({ "type": "model_change", "id": "m1", "parentId": null }),
                json!({ "type": "message", "id": "u1", "parentId": "m1", "message": { "role": "user", "content": "q1" } }),
                json!({ "type": "message", "id": "a-gone", "parentId": "u1", "message": { "role": "assistant", "content": "gone" } }),
                json!({ "type": "message", "id": "u2", "parentId": "m1", "message": { "role": "user", "content": "q2" } }),
                json!({ "type": "message", "id": "a-live", "parentId": "u2", "message": { "role": "assistant", "content": "live" } }),
            ],
        ),
    )
    .unwrap();
    let mut cache = PiIndexCache::new();
    let s1 = fs::metadata(&transcript).unwrap().len();
    let ab = cache
        .abandoned_turns(&transcript, s1, None)
        .unwrap()
        .unwrap();
    assert_eq!(ab.count, 2);
    assert_eq!(ab.branches, 1);
    assert_eq!(ab.summary, None);

    fs::write(
        &transcript,
        page(
            root,
            vec![
                json!({ "type": "model_change", "id": "m1", "parentId": null }),
                json!({ "type": "message", "id": "u1", "parentId": "m1", "message": { "role": "user", "content": "q1" } }),
                json!({ "type": "message", "id": "a-gone", "parentId": "u1", "message": { "role": "assistant", "content": "gone" } }),
                json!({ "type": "branch_summary", "id": "bs", "parentId": "m1", "fromId": "a-gone", "summary": "Tried the first question; it failed." }),
                json!({ "type": "message", "id": "u2", "parentId": "bs", "message": { "role": "user", "content": "q2" } }),
                json!({ "type": "message", "id": "a-live", "parentId": "u2", "message": { "role": "assistant", "content": "live" } }),
            ],
        ),
    )
    .unwrap();
    let s2 = fs::metadata(&transcript).unwrap().len();
    let ab2 = cache
        .abandoned_turns(&transcript, s2, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        ab2.summary.as_deref(),
        Some("Tried the first question; it failed.")
    );
}

// 8. Original: "answers a session pi has not written yet as an empty conversation, then follows the file it writes"
#[test]
fn unwritten_session_becomes_readable_once_written() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_str().unwrap();
    let session_dir = dir.path().join(".pi/agent/sessions");
    let slug = session_dir.join("proj");
    fs::create_dir_all(&slug).unwrap();
    let fresh = slug.join("fresh.jsonl");

    assert!(authorized_transcript(&fresh, &session_dir).is_none());
    let uw = unwritten_session(&fresh, &session_dir).unwrap();
    assert_eq!(uw.id, "fresh");

    fs::write(&fresh, turns(root, "First prompt", "First answer")).unwrap();
    assert!(authorized_transcript(&fresh, &session_dir).is_some());
    assert!(unwritten_session(&fresh, &session_dir).is_none());
}

// 9. Original: "distinguishes unwritten sessions with the same filename in different folders"
#[test]
fn distinguishes_unwritten_sessions_with_same_filename_in_different_folders() {
    let dir = TempDir::new().unwrap();
    let session_dir = dir.path().join("sessions");
    let first_dir = session_dir.join("proj-a");
    let other_dir = session_dir.join("other-project");
    fs::create_dir_all(&first_dir).unwrap();
    fs::create_dir_all(&other_dir).unwrap();

    let first = first_dir.join("shared-name.jsonl");
    let fresh = other_dir.join("shared-name.jsonl");
    fs::write(&first, turns(dir.path().to_str().unwrap(), "p", "a")).unwrap();

    let u_fresh = unwritten_session(&fresh, &session_dir).unwrap();
    assert_eq!(u_fresh.id, "shared-name");
    assert_ne!(u_fresh.path, first.to_str().unwrap());

    let alias = session_dir.join("alias-project");
    std::os::unix::fs::symlink(&other_dir, &alias).unwrap();
    let u_alias = unwritten_session(&alias.join("shared-name.jsonl"), &session_dir).unwrap();
    assert_eq!(u_alias.path, u_fresh.path);
}

// 10. Original: "serves the chat of a pane herdr labels gentle-shell from the pi it runs (#4198)"
#[test]
fn serves_chat_of_gentle_shell_pane_from_its_bundled_pi_fixture() {
    let raw = fs::read_to_string(fixture_path("herdr-0.9.5-gentle-shell-pane.json")).unwrap();
    let fixture: Value = serde_json::from_str(&raw).unwrap();
    let pane = &fixture["agent.get"]["agent"];
    assert_eq!(pane["agent"].as_str(), Some("gentle-shell"));

    let dir = TempDir::new().unwrap();
    let root = dir.path().to_str().unwrap();
    let home = dir.path().join(".gentle-shell/agent");
    let file = home
        .join("sessions")
        .join("--work--")
        .join("2026-11-17T14-06-52-131Z_01a1e9d4-fce1-73a2-82b6-11a1ac60faa8.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, turns(root, "Gentle prompt", "Gentle answer")).unwrap();

    let paths = pi_process_paths(
        &[format!("PI_CODING_AGENT_DIR={}", home.display())],
        root,
        root,
    );
    assert_eq!(paths.agent_dir.as_deref(), home.to_str());

    let mut provider = MockPiProvider {
        home_dir: root.to_string(),
        bridge_dir: dir.path().join(".pi/agent").to_str().unwrap().to_string(),
        report: Some(PiAgentReport {
            agent: Some("gentle-shell".to_string()),
            agent_session: None,
        }),
        state: Some(PiAskBridgeState {
            version: 1,
            pid: 901,
            session_file: Some(file.to_str().unwrap().to_string()),
            flows: vec![],
            open_calls: Some(vec![]),
        }),
        ..Default::default()
    };
    provider.procs.push(PiProcess {
        pid: Some(901),
        name: Some("node".to_string()),
        argv: Some(vec![
            "node".to_string(),
            "/opt/gentle-shell/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js"
                .to_string(),
        ]),
        cwd: Some(root.to_string()),
    });
    provider
        .environs
        .insert(901, vec![format!("PI_CODING_AGENT_DIR={}", home.display())]);

    let default_sessions = dir.path().join(".pi/agent/sessions");
    let resolved = pi_transcript_path("p-gs", default_sessions.to_str().unwrap(), true, &provider);
    assert!(matches!(
        resolved,
        Some(PiTranscriptPath::Written { ref path, .. }) if path == file.to_str().unwrap()
    ));
}

// 11. Original: "falls back to the scrollback when the reported path leaves the store"
#[test]
fn falls_back_when_reported_path_leaves_the_store() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_str().unwrap();
    let session_dir = dir.path().join(".pi/agent/sessions");
    fs::create_dir_all(&session_dir).unwrap();
    let outside = dir.path().join("outside.jsonl");
    fs::write(&outside, turns(root, "Must not be read", "no")).unwrap();

    assert!(transcript_in_store(&outside, &session_dir).is_none());
    assert!(authorized_transcript(&outside, &session_dir).is_none());
}
