use std::fs;
use std::path::PathBuf;

use ovis_conv_aux::ConvAuxError;
use ovis_conv_aux::conversation_monitor::NativeTranscript;
use ovis_conv_aux::pane_context::{pane_agent_of, pane_context, resolve_agent, version_source_of};
use ovis_launch_process_utils::agent_version::{FileByteReader, VersionSource};
use ovis_pane_state::{AgentSessionInfo, AgentStatus, HerdrPane};
use tempfile::TempDir;

fn base_pane() -> HerdrPane {
    HerdrPane {
        pane_id: "w1:p1".to_string(),
        workspace_id: "w1".to_string(),
        tab_id: "t1".to_string(),
        focused: false,
        cwd: Some("/work/base".to_string()),
        foreground_cwd: None,
        agent: None,
        agent_status: AgentStatus::Idle,
        agent_session: None,
        agent_kind: None,
        agent_message: None,
    }
}

#[test]
fn resolve_agent_prefers_pane_agent_then_session_agent() {
    let mut pane = base_pane();
    pane.agent = Some("claude".to_string());
    let r1 = resolve_agent(&pane, None, &FileByteReader, None);
    assert_eq!(r1.agent.as_deref(), Some("claude"));
    assert_eq!(r1.version, None);

    pane.agent = None;
    pane.agent_session = Some(AgentSessionInfo {
        agent: "codex".to_string(),
        kind: "id".to_string(),
        source: "herdr".to_string(),
        value: "t1".to_string(),
    });
    let r2 = resolve_agent(&pane, None, &FileByteReader, None);
    assert_eq!(r2.agent.as_deref(), Some("codex"));
}

#[test]
fn resolve_agent_reads_version_from_claude_transcript_store() {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join("claude.jsonl");
    fs::write(&file, "{\"type\":\"user\",\"version\":\"2.1.330\"}\n").expect("write");

    let mut pane = base_pane();
    pane.agent = Some("claude".to_string());
    let src = VersionSource {
        path: file,
        session_id: None,
    };
    let resolved = resolve_agent(&pane, Some(&src), &FileByteReader, None);
    assert_eq!(resolved.agent.as_deref(), Some("claude"));
    assert_eq!(resolved.version.as_deref(), Some("2.1.330"));
}

#[test]
fn version_source_of_maps_supported_transcripts_and_skips_others() {
    assert_eq!(
        version_source_of(&NativeTranscript::OpenCode {
            path: "/tmp/oc.db".to_string(),
            session: "ses_1".to_string(),
        }),
        Some(VersionSource {
            path: PathBuf::from("/tmp/oc.db"),
            session_id: Some("ses_1".to_string()),
        })
    );
    assert_eq!(
        version_source_of(&NativeTranscript::Codex {
            path: "/tmp/codex.jsonl".to_string(),
        }),
        Some(VersionSource {
            path: PathBuf::from("/tmp/codex.jsonl"),
            session_id: None,
        })
    );
    assert_eq!(
        version_source_of(&NativeTranscript::File {
            source: "claude-transcript".to_string(),
            path: "/tmp/claude.jsonl".to_string(),
        }),
        Some(VersionSource {
            path: PathBuf::from("/tmp/claude.jsonl"),
            session_id: None,
        })
    );
    assert_eq!(
        version_source_of(&NativeTranscript::Agy {
            path: "/tmp/agy.pb".to_string(),
        }),
        None
    );
}

#[test]
fn pane_context_prefers_foreground_cwd_over_cwd() {
    let mut pane = base_pane();
    pane.agent = Some("pi".to_string());
    pane.foreground_cwd = Some("/work/fg".to_string());
    let ctx = pane_context("w1:p1", |_| Ok(pane.clone())).expect("ctx");
    assert_eq!(ctx.cwd, "/work/fg");
    assert_eq!(ctx.agent.as_deref(), Some("pi"));
}

#[test]
fn pane_context_errors_with_cwd_not_found_when_missing() {
    let mut pane = base_pane();
    pane.cwd = None;
    pane.foreground_cwd = None;
    let err = pane_context("w1:p1", |_| Ok(pane.clone())).expect_err("missing cwd");
    match err {
        ConvAuxError::Herdr(he) => assert_eq!(he.code, "cwd_not_found"),
        other => panic!("expected HerdrError, got {other:?}"),
    }
}

#[test]
fn pane_agent_of_returns_canonical_agent_or_none() {
    let mut pane = base_pane();
    pane.agent = Some("opencode".to_string());
    assert_eq!(
        pane_agent_of("w1:p1", |_| Ok(pane.clone())).expect("agent"),
        Some("opencode".to_string())
    );

    let empty = base_pane();
    assert_eq!(
        pane_agent_of("w1:p1", |_| Ok(empty.clone())).expect("none"),
        None
    );
}
