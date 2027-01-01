//! C1035 regression tests: `/api/pane/conversation` Codex rollout selection must follow the pane's
//! bound session (`labels["agent_panel.session_id"]`), never the first open `.jsonl` fd of the
//! shared Codex app-server. Rollout metadata must come from the selected file only, without any
//! config fallback.
//!
//! All fixtures live in per-test temp directories; fake Codex processes only hold open fds to
//! those temp rollout files and never touch a real Codex account/home.

use super::*;
use ovis_conv_normalize::parse_conversation_metadata;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const OLD_SID: &str = "11111111-1111-4111-8111-111111111111";
const NEW_SID: &str = "22222222-2222-4222-8222-222222222222";

fn session_meta(sid: &str) -> Value {
    json!({
        "type": "session_meta",
        "payload": {
            "id": sid,
            "session_id": sid,
            "source": "cli",
            "thread_source": "user",
        },
    })
}

fn turn_context(model: &str, effort: &str) -> Value {
    json!({
        "type": "turn_context",
        "payload": {
            "model": model,
            "effort": effort,
        },
    })
}

fn token_count(used: u64, window: u64) -> Value {
    json!({
        "type": "event_msg",
        "payload": {
            "type": "token_count",
            "info": {
                "last_token_usage": { "total_tokens": used },
                "model_context_window": window,
            },
        },
    })
}

fn write_rollout(
    codex_home: &Path,
    file_sid: &str,
    timestamp: &str,
    lines: &[Value],
) -> PathBuf {
    let dir = codex_home.join("sessions").join("2026").join("12").join("20");
    fs::create_dir_all(&dir).expect("create sessions dir");
    let path = dir.join(format!("rollout-2026-12-20T{timestamp}-{file_sid}.jsonl"));
    let mut text = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    text.push('\n');
    fs::write(&path, text).expect("write rollout");
    path
}


fn screen_for_lines(user_text: &str, assistant_text: &str) -> String {
    format!("› {user_text}\n• {assistant_text}\n")
}

fn mixed_turn_lines(user_text: &str, assistant_text: &str) -> [Value; 2] {
    [
        json!({
            "type": "event_msg",
            "payload": {
                "type": "user_message",
                "message": user_text,
            },
        }),
        json!({
            "type": "event_msg",
            "payload": {
                "type": "agent_message",
                "message": assistant_text,
            },
        }),
    ]
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fd_numbers_for(pid: u64, targets: &[&Path]) -> Vec<Option<u32>> {
    let canonical: Vec<PathBuf> = targets
        .iter()
        .map(|path| fs::canonicalize(path).expect("canonical rollout path"))
        .collect();
    let mut found = vec![None; canonical.len()];
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let resolved = fs::canonicalize(&target).unwrap_or(target);
        if let Some(index) = canonical.iter().position(|path| *path == resolved)
            && found[index].is_none()
        {
            found[index] = entry.file_name().to_string_lossy().parse::<u32>().ok();
        }
    }
    found
}

/// Spawns a fake shared Codex process holding the old rollout on a lower fd (`3`) and the current
/// rollout on a higher fd (`4`), then `exec sleep` keeps the same pid and fds alive.
fn spawn_codex_holding_rollouts(old: &Path, new: &Path, home: &Path) -> (ChildGuard, u64) {
    let child = Command::new("/bin/sh")
        .arg("-c")
        .arg("exec 3<\"$1\"; exec 4<\"$2\"; exec sleep 30")
        .arg("c1035-holder")
        .arg(old)
        .arg(new)
        .env_remove("CODEX_HOME")
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn fake codex process holding rollout fds");
    let pid = u64::from(child.id());
    let guard = ChildGuard(child);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let found = fd_numbers_for(pid, &[old, new]);
        if let (Some(old_fd), Some(new_fd)) = (found[0], found[1]) {
            assert!(
                old_fd < new_fd,
                "fixture requires old rollout on the lower fd (old={old_fd}, new={new_fd})"
            );
            return (guard, pid);
        }
        assert!(
            Instant::now() < deadline,
            "fake codex process {pid} never opened both rollout fds: {found:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn terminal_entry(pane_id: &str, cwd: &str, pid: u64, session_label: Option<&str>) -> Value {
    let mut entry = json!({
        "address": pane_id,
        "cwd": cwd,
        "status": { "state": "running", "app": "codex" },
        "agent": "codex",
        "pid": pid,
        "foreground": {
            "pid": pid,
            "name": "codex",
            "argv": ["codex"],
            "cwd": cwd,
        },
    });
    if let Some(sid) = session_label {
        // Deliberately no `agent_session` / `labels["herdr.agent_session"]`: the Agent Panel binds the
        // session through its own label.
        entry["labels"] = json!({
            "agent_panel.session_id": sid,
            "agent_panel.agent": "codex",
        });
    }
    entry
}

fn runtime_from_terminal(
    home: &Path,
    pane_id: &str,
    cwd: &str,
    pid: u64,
    session_label: Option<&str>,
) -> HerdrPaneRuntime {
    let list = json!({
        "terminals": [terminal_entry(pane_id, cwd, pid, session_label)],
    });
    let mut runtime =
        HerdrPaneRuntime::from_terminal_list("/tmp/c1035-test.sock".to_string(), &list);
    runtime.home = home.to_string_lossy().into_owned();
    runtime
}

fn pane_ctx<'a>(
    pane: &'a HerdrPane,
    panes: &'a [HerdrPane],
    codex_home: &'a str,
) -> EngineResolveContext<'a> {
    let cwd = pane.cwd.as_deref().unwrap_or("");
    EngineResolveContext {
        pane,
        cwd,
        session_cwd: cwd,
        panes,
        codex_home: Some(codex_home),
        opencode_db: None,
        grok_home: None,
        known_processes: None,
        agy_history_id: None,
        fresh_kimi: false,
        kimi_fresh_after: None,
    }
}

fn expect_codex_path(res: NativeTranscript, expected: &Path) -> PathBuf {
    match res {
        NativeTranscript::Codex { path, .. } => {
            let got = PathBuf::from(path);
            assert_eq!(
                fs::canonicalize(&got).expect("canonical resolved path"),
                fs::canonicalize(expected).expect("canonical expected path"),
                "resolved rollout {got:?} should be {}",
                expected.display()
            );
            got
        }
        other => panic!("expected a Codex transcript, got {other:?}"),
    }
}

#[test]
fn c1035_default_home_label_selects_current_rollout_among_multiple_open_fds() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
        ],
    );
    let new_lines = mixed_turn_lines(
        "c1035 default current user prompt",
        "c1035 default current assistant reply with enough distinct words to pass screen transcript matching thresholds",
    );
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            token_count(100, 1000),
            new_lines[0].clone(),
            new_lines[1].clone(),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    let runtime = runtime_from_terminal(&home, "c1035-default", &ws_str, pid, Some(NEW_SID))
        .with_screen_text(Some(screen_for_lines(
            "c1035 default current user prompt",
            "c1035 default current assistant reply with enough distinct words to pass screen transcript matching thresholds",
        )));
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1035-default")
        .expect("pane present")
        .clone();
    // The temp HOME's default `.codex/sessions` layout; pin `codex_home` to it so an ambient host
    // `CODEX_HOME` in the test runner environment cannot redirect the lookup outside the tempdir.
    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);

    expect_codex_path(
        runtime
            .resolve_codex(&ctx)
            .expect("codex rollout resolves from label"),
        &new,
    );
}

#[test]
fn c1035_account_copy_codex_home_label_selects_current_rollout() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("host-home");
    let copy = tmp.path().join("codex-account-copy");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&copy).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();

    let old = write_rollout(
        &copy,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
        ],
    );
    let new_lines = mixed_turn_lines(
        "c1035 copy current user prompt",
        "c1035 copy current assistant reply with enough distinct words to pass screen transcript matching thresholds",
    );
    let new = write_rollout(
        &copy,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.3-astra", "medium"),
            new_lines[0].clone(),
            new_lines[1].clone(),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    let mut runtime = runtime_from_terminal(&home, "c1035-copy", &ws_str, pid, Some(NEW_SID))
        .with_screen_text(Some(screen_for_lines(
            "c1035 copy current user prompt",
            "c1035 copy current assistant reply with enough distinct words to pass screen transcript matching thresholds",
        )));
    runtime.test_env_by_pid.insert(
        pid,
        HashMap::from([(
            "CODEX_HOME".to_string(),
            copy.to_string_lossy().to_string(),
        )]),
    );
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1035-copy")
        .expect("pane present")
        .clone();
    let ctx_codex_home = home.join(".codex");
    let codex_home_str = ctx_codex_home.to_string_lossy().into_owned();
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);

    let resolved = expect_codex_path(
        runtime
            .resolve_codex(&ctx)
            .expect("account-copy codex rollout resolves from label"),
        &new,
    );
    assert!(
        fs::canonicalize(&resolved)
            .expect("canonical resolved")
            .starts_with(fs::canonicalize(&copy).expect("canonical copy dir")),
        "resolved rollout {resolved:?} must be under the child's CODEX_HOME copy {copy:?}"
    );
}

#[test]
fn c1035_rollout_model_switch_updates_metadata_from_current_file() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
            token_count(5_000, 258_400),
        ],
    );
    let new_lines = mixed_turn_lines(
        "c1035 switch current user prompt",
        "c1035 switch current assistant reply with enough distinct words to pass screen transcript matching thresholds",
    );
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.1-terra", "high"),
            token_count(10_000, 258_400),
            turn_context("gpt-6.3-astra", "medium"),
            token_count(67_723, 258_400),
            new_lines[0].clone(),
            new_lines[1].clone(),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    let runtime = runtime_from_terminal(&home, "c1035-switch", &ws_str, pid, Some(NEW_SID))
        .with_screen_text(Some(screen_for_lines(
            "c1035 switch current user prompt",
            "c1035 switch current assistant reply with enough distinct words to pass screen transcript matching thresholds",
        )));
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1035-switch")
        .expect("pane present")
        .clone();
    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);

    let selected = expect_codex_path(
        runtime
            .resolve_codex(&ctx)
            .expect("current codex rollout resolves"),
        &new,
    );
    let text = fs::read_to_string(&selected).expect("read resolved rollout");
    let meta = parse_conversation_metadata(
        &text,
        ConversationSource::CodexTranscript,
        None,
        None,
        None,
    );

    assert_eq!(meta.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(meta.reasoning_effort.as_deref(), Some("medium"));
    let context = meta.context.expect("latest token_count provides context");
    assert_eq!(context.used, 67_723);
    assert_eq!(context.window, Some(258_400));
}

#[test]
fn c1035_new_session_without_turn_context_reports_unknown_metadata() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
            token_count(12_000, 200_000),
        ],
    );
    // A brand-new current session: only session_meta + messages, no turn_context / token_count yet.
    let new_lines = mixed_turn_lines(
        "c1035 brand new current user prompt",
        "c1035 brand new current assistant reply with enough distinct words to pass screen transcript matching thresholds",
    );
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            new_lines[0].clone(),
            new_lines[1].clone(),
        ],
    );

    // Even if a Codex config with fallback model text sits next to the rollouts, metadata must stay
    // empty: the conversation reports only what its own transcript attests.
    fs::write(
        codex_home.join("config.toml"),
        "[models.fallback]\nmodel = \"gpt-6.1-terra\"\neffort = \"high\"\n",
    )
    .unwrap();

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    let runtime = runtime_from_terminal(&home, "c1035-new-session", &ws_str, pid, Some(NEW_SID))
        .with_screen_text(Some(screen_for_lines(
            "c1035 brand new current user prompt",
            "c1035 brand new current assistant reply with enough distinct words to pass screen transcript matching thresholds",
        )));
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1035-new-session")
        .expect("pane present")
        .clone();
    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);

    let selected = expect_codex_path(
        runtime
            .resolve_codex(&ctx)
            .expect("new session rollout resolves from label"),
        &new,
    );
    let text = fs::read_to_string(&selected).expect("read resolved rollout");
    let meta = parse_conversation_metadata(
        &text,
        ConversationSource::CodexTranscript,
        None,
        None,
        None,
    );

    assert_eq!(meta.model, None, "no model may be guessed or read from config");
    assert_eq!(meta.reasoning_effort, None, "no effort may be guessed");
    assert_eq!(meta.context, None, "no context may be guessed");
}

#[test]
fn c1035_multiple_open_rollouts_without_session_id_returns_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
        ],
    );
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.3-astra", "medium"),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    // No `agent_panel.session_id` label and `codex` argv carries no resume sid.
    let runtime = runtime_from_terminal(&home, "c1035-ambiguous", &ws_str, pid, None);
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1035-ambiguous")
        .expect("pane present")
        .clone();
    assert!(
        pane.agent_session.is_none(),
        "fixture pane must have no bound session id"
    );
    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);

    let err = runtime
        .resolve_codex(&ctx)
        .expect_err("must not guess the first open rollout without a session id");
    let text = format!("{err:?} {err}");
    assert!(
        text.contains("no_session")
            || text.to_ascii_lowercase().contains("ambiguous")
            || text.to_ascii_lowercase().contains("multiple"),
        "expected a no-session-path style error, got {err:?}"
    );
}

#[test]
fn c1035_extract_agent_session_reads_agent_panel_session_id_label() {
    let term = json!({
        "address": "c1035-label",
        "cwd": "/tmp/c1035-ws",
        "agent": "codex",
        "labels": {
            "agent_panel.session_id": NEW_SID,
            "agent_panel.agent": "codex",
        },
    });

    let direct = extract_agent_session(&term, Some("codex"))
        .expect("extract_agent_session must read labels[agent_panel.session_id]");
    assert_eq!(direct.value, NEW_SID);
    assert_eq!(direct.agent, "codex");

    let list = json!({ "terminals": [term] });
    let runtime =
        HerdrPaneRuntime::from_terminal_list("/tmp/c1035-test.sock".to_string(), &list);
    let pane = runtime
        .snapshot
        .panes
        .iter()
        .find(|pane| pane.pane_id == "c1035-label")
        .expect("pane built from terminal list");
    let session = pane
        .agent_session
        .as_ref()
        .expect("pane.agent_session must be populated from labels[agent_panel.session_id]");
    assert_eq!(session.value, NEW_SID);
}

#[test]
fn c1035_dispatch_conversation_reports_current_rollout_metadata() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.2-legacy", "low"),
            token_count(1_000, 200_000),
        ],
    );
    let new_lines = mixed_turn_lines(
        "c1035 dispatch current user prompt",
        "c1035 dispatch current assistant reply with enough distinct words to pass screen transcript matching thresholds",
    );
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.1-terra", "high"),
            token_count(10_000, 258_400),
            turn_context("gpt-6.3-astra", "medium"),
            token_count(64_600, 258_400),
            new_lines[0].clone(),
            new_lines[1].clone(),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    let runtime = runtime_from_terminal(&home, "c1035-dispatch", &ws_str, pid, Some(NEW_SID))
        .with_screen_text(Some(screen_for_lines(
            "c1035 dispatch current user prompt",
            "c1035 dispatch current assistant reply with enough distinct words to pass screen transcript matching thresholds",
        )));
    let mut dispatcher = ConversationDispatcher::new(runtime);
    let conv = dispatcher
        .pane_conversation(
            "c1035-dispatch",
            &ConversationPage::default(),
            &DispatchOptions::default(),
        )
        .expect("conversation dispatch succeeds from the bound rollout");
    assert_eq!(conv.metadata.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(conv.metadata.reasoning_effort.as_deref(), Some("medium"));
    let context = conv.metadata.context.expect("context from latest token_count");
    assert_eq!(context.used, 64_600);
    assert_eq!(context.window, Some(258_400));
    // The old open-fd rollout's values (gpt-6.2-legacy / low / 1000) must not leak.
    assert_ne!(conv.metadata.model.as_deref(), Some("gpt-6.2-legacy"));
    assert_ne!(conv.metadata.reasoning_effort.as_deref(), Some("low"));
}

// -----------------------------------------------------------------------------
// C1036: pane session label is authoritative over argv resume; argv is only the fallback.
// -----------------------------------------------------------------------------

const OLD_USER_TEXT: &str = "OLD_SESSION_USER_TEXT_C1036 how do kernel page tables rotate safely";
const OLD_ASSISTANT_TEXT: &str = "OLD_SESSION_ASSISTANT_TEXT_C1036 detailed explanation of page table walks and complete tlb invalidation semantics";
const NEW_USER_TEXT: &str = "CURRENT_SESSION_USER_TEXT_C1036 how do tokio select macros handle cancellation safely";
const NEW_ASSISTANT_TEXT: &str = "CURRENT_SESSION_ASSISTANT_TEXT_C1036 detailed explanation of pinned futures cancellation safety and dropped channel handling";

fn conversation_text_lines(user_text: &str, assistant_text: &str) -> [Value; 2] {
    [
        json!({
            "type": "event_msg",
            "payload": {
                "type": "user_message",
                "message": user_text,
            },
        }),
        json!({
            "type": "event_msg",
            "payload": {
                "type": "agent_message",
                "message": assistant_text,
            },
        }),
    ]
}

fn runtime_from_terminal_with_argv(
    home: &Path,
    pane_id: &str,
    cwd: &str,
    pid: u64,
    session_label: Option<&str>,
    argv: &[&str],
) -> HerdrPaneRuntime {
    let mut entry = terminal_entry(pane_id, cwd, pid, session_label);
    let argv_vals: Vec<Value> = argv.iter().map(|arg| json!(arg)).collect();
    entry["foreground"]["argv"] = Value::Array(argv_vals);
    let list = json!({ "terminals": [entry] });
    let mut runtime =
        HerdrPaneRuntime::from_terminal_list("/tmp/c1036-test.sock".to_string(), &list);
    runtime.home = home.to_string_lossy().into_owned();
    runtime
}

fn spawn_codex_holding_rollout(rollout: &Path, home: &Path) -> (ChildGuard, u64) {
    let child = Command::new("/bin/sh")
        .arg("-c")
        .arg("exec 3<\"$1\"; exec sleep 30")
        .arg("c1036-holder")
        .arg(rollout)
        .env_remove("CODEX_HOME")
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn fake codex process holding one rollout fd");
    let pid = u64::from(child.id());
    let guard = ChildGuard(child);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let found = fd_numbers_for(pid, &[rollout]);
        if found[0].is_some() {
            return (guard, pid);
        }
        assert!(
            Instant::now() < deadline,
            "fake codex process {pid} never opened rollout fd: {found:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn c1036_label_wins_over_resume_argv() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
            conversation_text_lines(OLD_USER_TEXT, OLD_ASSISTANT_TEXT)[0].clone(),
            conversation_text_lines(OLD_USER_TEXT, OLD_ASSISTANT_TEXT)[1].clone(),
        ],
    );
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.3-astra", "medium"),
            conversation_text_lines(NEW_USER_TEXT, NEW_ASSISTANT_TEXT)[0].clone(),
            conversation_text_lines(NEW_USER_TEXT, NEW_ASSISTANT_TEXT)[1].clone(),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    // Pane label binds B while the codex argv resumes A. With live multi-fd evidence the visible
    // screen must uniquely prove B (H3: stale label/argv alone is not enough).
    let runtime = runtime_from_terminal_with_argv(
        &home,
        "c1036-label-wins",
        &ws_str,
        pid,
        Some(NEW_SID),
        &["codex", "resume", OLD_SID],
    )
    .with_screen_text(Some(screen_for_lines(NEW_USER_TEXT, NEW_ASSISTANT_TEXT)));
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1036-label-wins")
        .expect("pane present")
        .clone();
    assert_eq!(
        pane.agent_session.as_ref().map(|s| s.value.as_str()),
        Some(NEW_SID),
        "fixture pane must carry the label-bound session id"
    );
    // Fixture sanity: find_engine_process must really surface resume A in its matched argv.
    let (_matched_pid, matched_argv) = runtime
        .find_engine_process(&pane.pane_id, "no_codex_process", |a| {
            is_binary_named(a, &["codex"])
        })
        .expect("codex process matched");
    assert!(
        matched_argv.iter().any(|arg| arg == OLD_SID),
        "find_engine_process argv must carry resume A, got {matched_argv:?}"
    );

    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);
    expect_codex_path(
        runtime
            .resolve_codex(&ctx)
            .expect("label-bound rollout B resolves instead of argv resume A"),
        &new,
    );
}

#[test]
fn c1036_argv_only_selects_resume_rollout() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old_lines = conversation_text_lines(OLD_USER_TEXT, OLD_ASSISTANT_TEXT);
    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
            old_lines[0].clone(),
            old_lines[1].clone(),
        ],
    );
    let new_lines = conversation_text_lines(NEW_USER_TEXT, NEW_ASSISTANT_TEXT);
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.3-astra", "medium"),
            new_lines[0].clone(),
            new_lines[1].clone(),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    // No label at all: argv resume A + screen showing A uniquely selects A over also-open B.
    let runtime = runtime_from_terminal_with_argv(
        &home,
        "c1036-argv-only",
        &ws_str,
        pid,
        None,
        &["codex", "resume", OLD_SID],
    )
    .with_screen_text(Some(screen_for_lines(OLD_USER_TEXT, OLD_ASSISTANT_TEXT)));
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1036-argv-only")
        .expect("pane present")
        .clone();
    assert!(
        pane.agent_session.is_none(),
        "fixture pane must have no bound session id"
    );
    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);

    expect_codex_path(
        runtime
            .resolve_codex(&ctx)
            .expect("argv-only resume rollout A resolves"),
        &old,
    );
}

#[test]
fn c1036_wrapper_codex_argv_finds_tui_resume_behind_app_server() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old_lines = conversation_text_lines(OLD_USER_TEXT, OLD_ASSISTANT_TEXT);
    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
            old_lines[0].clone(),
            old_lines[1].clone(),
        ],
    );
    let new_lines = conversation_text_lines(NEW_USER_TEXT, NEW_ASSISTANT_TEXT);
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.3-astra", "medium"),
            new_lines[0].clone(),
            new_lines[1].clone(),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    let tui_argv = vec![
        "codex".to_string(),
        "--remote".to_string(),
        "ws://127.0.0.1:1".to_string(),
        "resume".to_string(),
        OLD_SID.to_string(),
    ];
    let app_server_pid = 999_999_999u64;
    let app_server_argv = vec![
        "codex".to_string(),
        "app-server".to_string(),
        "--listen".to_string(),
        "stdio://".to_string(),
    ];

    let mut runtime = runtime_from_terminal_with_argv(
        &home,
        "c1036-wrapper",
        &ws_str,
        pid,
        None,
        &["codex", "--remote", "ws://127.0.0.1:1", "resume", OLD_SID],
    )
    .with_screen_text(Some(screen_for_lines(OLD_USER_TEXT, OLD_ASSISTANT_TEXT)));
    // Wrapper shape: TUI carries resume A while an app-server child has no resume. Deepest child
    // first makes find_engine_process pick the app-server child; the resume id must still be
    // recovered from the pane's TUI codex argv.
    runtime.process_by_pane.insert(
        "c1036-wrapper".to_string(),
        PaneProcessInfo {
            pane_id: "c1036-wrapper".to_string(),
            shell_pid: Some(pid),
            foreground_process_group_id: Some(pid),
            tty: None,
            foreground_processes: vec![
                PaneProcessInfoProcess {
                    pid,
                    name: "codex".to_string(),
                    argv0: Some("codex".to_string()),
                    argv: Some(tui_argv),
                    cmdline: None,
                    cwd: Some(ws_str.clone()),
                },
                PaneProcessInfoProcess {
                    pid: app_server_pid,
                    name: "codex".to_string(),
                    argv0: Some("codex".to_string()),
                    argv: Some(app_server_argv),
                    cmdline: None,
                    cwd: Some(ws_str.clone()),
                },
            ],
        },
    );
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1036-wrapper")
        .expect("pane present")
        .clone();
    assert!(pane.agent_session.is_none(), "fixture pane must have no label");
    let (matched_pid, matched_argv) = runtime
        .find_engine_process(&pane.pane_id, "no_codex_process", |a| {
            is_binary_named(a, &["codex"])
        })
        .expect("codex process matched");
    assert_eq!(
        matched_pid,
        Some(app_server_pid),
        "fixture requires find_engine_process to select the app-server child"
    );
    assert!(
        !matched_argv.iter().any(|arg| arg == OLD_SID),
        "fixture requires the matched app-server argv to omit resume A, got {matched_argv:?}"
    );

    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);
    expect_codex_path(
        runtime
            .resolve_codex(&ctx)
            .expect("TUI resume A resolves even when app-server argv is matched"),
        &old,
    );
}

#[test]
fn c1036_missing_label_file_fails_closed_without_argv_fallback() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
        ],
    );
    // Deliberately no rollout file for NEW_SID: the label names a missing session.

    let (_guard, pid) = spawn_codex_holding_rollout(&old, &home);
    let runtime = runtime_from_terminal_with_argv(
        &home,
        "c1036-missing-label",
        &ws_str,
        pid,
        Some(NEW_SID),
        &["codex", "resume", OLD_SID],
    );
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1036-missing-label")
        .expect("pane present")
        .clone();
    assert_eq!(
        pane.agent_session.as_ref().map(|s| s.value.as_str()),
        Some(NEW_SID),
        "fixture pane must carry the missing-session label"
    );
    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);

    let err = runtime
        .resolve_codex(&ctx)
        .expect_err("missing label rollout must fail closed, not fall back to argv resume A");
    let text = format!("{err:?} {err}");
    assert!(
        text.contains("no_session_path"),
        "expected no_session_path, got {err:?}"
    );
}

#[test]
fn c1036_conversation_body_and_metadata_from_current_rollout() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old_lines = conversation_text_lines(OLD_USER_TEXT, OLD_ASSISTANT_TEXT);
    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
            token_count(5_000, 200_000),
            old_lines[0].clone(),
            old_lines[1].clone(),
        ],
    );
    let new_lines = conversation_text_lines(NEW_USER_TEXT, NEW_ASSISTANT_TEXT);
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.3-astra", "medium"),
            token_count(67_723, 258_400),
            new_lines[0].clone(),
            new_lines[1].clone(),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    // Label points at B while argv resumes A: both metadata and turn bodies must come from B.
    let runtime = runtime_from_terminal_with_argv(
        &home,
        "c1036-conversation",
        &ws_str,
        pid,
        Some(NEW_SID),
        &["codex", "resume", OLD_SID],
    )
    .with_screen_text(Some(screen_for_lines(NEW_USER_TEXT, NEW_ASSISTANT_TEXT)));
    let mut dispatcher = ConversationDispatcher::new(runtime);
    let conv = dispatcher
        .pane_conversation(
            "c1036-conversation",
            &ConversationPage::default(),
            &DispatchOptions::default(),
        )
        .expect("conversation dispatch succeeds from the bound rollout");

    assert_eq!(conv.metadata.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(conv.metadata.reasoning_effort.as_deref(), Some("medium"));
    let context = conv
        .metadata
        .context
        .expect("context comes from the current rollout token_count");
    assert_eq!(context.used, 67_723);
    assert_eq!(context.window, Some(258_400));

    let turns = serde_json::to_string(&conv.turns).expect("serialize conversation turns");
    assert!(
        turns.contains(NEW_USER_TEXT),
        "turns must include current rollout user text, got {turns}"
    );
    assert!(
        turns.contains(NEW_ASSISTANT_TEXT),
        "turns must include current rollout assistant text, got {turns}"
    );
    assert!(
        !turns.contains(OLD_USER_TEXT),
        "turns must not leak old rollout user text, got {turns}"
    );
    assert!(
        !turns.contains(OLD_ASSISTANT_TEXT),
        "turns must not leak old rollout assistant text, got {turns}"
    );
}

// -----------------------------------------------------------------------------
// C1037: new-session fallback via `state_5.sqlite` when a pane has no label / no resume argv
// and the Codex process holds multiple rollout fds open. Fail closed on 0 or >1 candidates and
// when a same-cwd peer terminal cannot be ruled out as the creator.
// -----------------------------------------------------------------------------

const C1037_OLD_USER_TEXT: &str = "C1037_OLD_SESSION_USER_TEXT";
const C1037_OLD_ASSISTANT_TEXT: &str = "C1037_OLD_SESSION_ASSISTANT_TEXT";
const C1037_NEW_USER_TEXT: &str = "C1037_CURRENT_SESSION_USER_TEXT";
const C1037_NEW_ASSISTANT_TEXT: &str = "C1037_CURRENT_SESSION_ASSISTANT_TEXT";
const C1037_X_SID: &str = "33333333-3333-4333-8333-333333333333";
const C1037_Y_SID: &str = "44444444-4444-4444-8444-444444444444";
const C1037_SUB_THREAD_SID: &str = "55555555-5555-4555-8555-555555555555";
const C1037_SUB_PARENT_SID: &str = "66666666-6666-4666-8666-666666666666";
const C1037_SUB_OBJECT_SID: &str = "77777777-7777-4777-8777-777777777777";
const C1037_EXEC_SID: &str = "88888888-8888-4888-8888-888888888888";
const C1037_ROLE_SID: &str = "99999999-9999-4999-8999-999999999999";

fn session_meta_with_cwd(sid: &str, cwd: &str) -> Value {
    json!({
        "type": "session_meta",
        "payload": {
            "id": sid,
            "session_id": sid,
            "cwd": cwd,
            "source": "cli",
            "thread_source": "user",
        },
    })
}

fn session_meta_with_payload(sid: &str, extra: Value) -> Value {
    let mut payload = json!({
        "id": sid,
        "session_id": sid,
        "source": "cli",
        "thread_source": "user",
    });
    if let (Some(payload_obj), Some(extra_obj)) = (payload.as_object_mut(), extra.as_object()) {
        for (key, value) in extra_obj {
            payload_obj.insert(key.clone(), value.clone());
        }
    }
    json!({ "type": "session_meta", "payload": payload })
}

fn spawn_codex_holding_rollouts_n(rollouts: &[&Path], home: &Path) -> (ChildGuard, u64) {
    assert!(!rollouts.is_empty(), "must hold at least one rollout");
    let mut script = String::new();
    for index in 0..rollouts.len() {
        let fd = index + 3;
        script.push_str(&format!("exec {fd}<\"${}\"; ", index + 1));
    }
    script.push_str("exec sleep 60");

    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(script).arg("c1037-holder");
    for rollout in rollouts {
        command.arg(rollout);
    }
    let child = command
        .env_remove("CODEX_HOME")
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn fake codex process holding rollout fds");
    let pid = u64::from(child.id());
    let guard = ChildGuard(child);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let found = fd_numbers_for(pid, rollouts);
        if found.iter().all(Option::is_some) {
            return (guard, pid);
        }
        assert!(
            Instant::now() < deadline,
            "fake codex process {pid} never opened all rollout fds: {found:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn thread_row(
    id: &str,
    rollout_path: &Path,
    cwd: &str,
    created_at_ms: i64,
    source: &str,
) -> Value {
    json!({
        "id": id,
        "rollout_path": rollout_path.to_string_lossy(),
        "cwd": cwd,
        "archived": 0,
        "agent_role": null,
        "created_at": created_at_ms.div_euclid(1000),
        "created_at_ms": created_at_ms,
        "updated_at": created_at_ms.div_euclid(1000),
        "source": source,
        "first_user_message": "c1037 fixture first message",
        "name": null,
        "title": null,
    })
}

fn write_threads_db(codex_home: &Path, rows: &[Value]) {
    fs::create_dir_all(codex_home).expect("create codex home");
    let db = codex_home.join("state_5.sqlite");
    let script = r#"
import json, sqlite3, sys
db_path = sys.argv[1]
rows = json.loads(sys.argv[2])
con = sqlite3.connect(db_path)
con.execute("DROP TABLE IF EXISTS threads")
con.execute(
    "CREATE TABLE threads ("
    "id TEXT, rollout_path TEXT, cwd TEXT, archived INTEGER, agent_role TEXT, "
    "created_at INTEGER, created_at_ms INTEGER, updated_at INTEGER, source TEXT, "
    "first_user_message TEXT, name TEXT, title TEXT)"
)
for row in rows:
    con.execute(
        "INSERT INTO threads (id, rollout_path, cwd, archived, agent_role, created_at, "
        "created_at_ms, updated_at, source, first_user_message, name, title) "
        "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        (
            row.get("id", ""),
            row.get("rollout_path", ""),
            row.get("cwd", ""),
            1 if row.get("archived") else 0,
            row.get("agent_role"),
            int(row.get("created_at", 0)),
            row.get("created_at_ms"),
            int(row.get("updated_at", 0)),
            row.get("source"),
            row.get("first_user_message"),
            row.get("name"),
            row.get("title"),
        ),
    )
con.commit()
con.close()
"#;
    let out = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&db)
        .arg(Value::Array(rows.to_vec()).to_string())
        .output()
        .expect("run python3 to create threads db");
    assert!(
        out.status.success(),
        "state_5.sqlite fixture failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn runtime_from_terminal_entries(home: &Path, entries: Vec<Value>) -> HerdrPaneRuntime {
    let list = json!({ "terminals": entries });
    let mut runtime =
        HerdrPaneRuntime::from_terminal_list("/tmp/c1037-test.sock".to_string(), &list);
    runtime.home = home.to_string_lossy().into_owned();
    runtime
}

fn resolve_codex_for(
    runtime: &HerdrPaneRuntime,
    pane_id: &str,
    codex_home: &str,
) -> DispatchResult<NativeTranscript> {
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == pane_id)
        .unwrap_or_else(|| panic!("pane {pane_id} missing from runtime snapshot"))
        .clone();
    let ctx = pane_ctx(&pane, &panes, codex_home);
    runtime.resolve_codex(&ctx)
}

fn expect_no_session_path(result: DispatchResult<NativeTranscript>, context: &str) {
    let err = result.expect_err(context);
    let text = format!("{err:?} {err}");
    assert!(
        text.contains("no_session_path"),
        "{context}: expected no_session_path, got {err:?}"
    );
}

#[test]
fn c1037_new_session_single_candidate_resolves_with_body_and_metadata() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old_lines = conversation_text_lines(C1037_OLD_USER_TEXT, C1037_OLD_ASSISTANT_TEXT);
    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
            token_count(5_000, 200_000),
            old_lines[0].clone(),
            old_lines[1].clone(),
        ],
    );
    let new_lines = conversation_text_lines(C1037_NEW_USER_TEXT, C1037_NEW_ASSISTANT_TEXT);
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.3-astra", "medium"),
            token_count(67_723, 258_400),
            new_lines[0].clone(),
            new_lines[1].clone(),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    let start_ms = read_proc_start_ms(pid).expect("read TUI process start time");
    write_threads_db(
        &codex_home,
        &[thread_row(NEW_SID, &new, &ws_str, start_ms + 5_000, "cli")],
    );

    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let runtime = runtime_from_terminal(&home, "c1037-single", &ws_str, pid, None);
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1037-single")
        .expect("pane present")
        .clone();
    assert!(
        pane.agent_session.is_none(),
        "fixture pane must have no label or argv session id"
    );
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);
    expect_codex_path(
        runtime
            .resolve_codex(&ctx)
            .expect("single new interactive thread resolves for a fresh session"),
        &new,
    );

    let runtime = runtime_from_terminal(&home, "c1037-single", &ws_str, pid, None);
    let mut dispatcher = ConversationDispatcher::new(runtime);
    let conv = dispatcher
        .pane_conversation(
            "c1037-single",
            &ConversationPage::default(),
            &DispatchOptions::default(),
        )
        .expect("conversation dispatch succeeds for the new session fallback");
    assert_eq!(conv.metadata.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(conv.metadata.reasoning_effort.as_deref(), Some("medium"));
    let context = conv
        .metadata
        .context
        .expect("context comes from the selected rollout token_count");
    assert_eq!(context.used, 67_723);
    assert_eq!(context.window, Some(258_400));
    let turns = serde_json::to_string(&conv.turns).expect("serialize conversation turns");
    assert!(
        turns.contains(C1037_NEW_USER_TEXT),
        "turns must include selected rollout user text, got {turns}"
    );
    assert!(
        turns.contains(C1037_NEW_ASSISTANT_TEXT),
        "turns must include selected rollout assistant text, got {turns}"
    );
    assert!(
        !turns.contains(C1037_OLD_USER_TEXT),
        "turns must not leak old open rollout user text, got {turns}"
    );
    assert!(
        !turns.contains(C1037_OLD_ASSISTANT_TEXT),
        "turns must not leak old open rollout assistant text, got {turns}"
    );
}

#[test]
fn c1037_new_session_two_candidates_fails_closed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
        ],
    );
    let x = write_rollout(
        &codex_home,
        C1037_X_SID,
        "10-00-01",
        &[
            session_meta(C1037_X_SID),
            turn_context("gpt-6.3-astra", "medium"),
        ],
    );
    let y = write_rollout(
        &codex_home,
        C1037_Y_SID,
        "10-00-02",
        &[
            session_meta(C1037_Y_SID),
            turn_context("gpt-6.3-astra", "high"),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts_n(&[&old, &x, &y], &home);
    let start_ms = read_proc_start_ms(pid).expect("read TUI process start time");
    write_threads_db(
        &codex_home,
        &[
            thread_row(C1037_X_SID, &x, &ws_str, start_ms + 5_000, "cli"),
            thread_row(C1037_Y_SID, &y, &ws_str, start_ms + 6_000, "cli"),
        ],
    );

    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let runtime = runtime_from_terminal(&home, "c1037-two", &ws_str, pid, None);
    expect_no_session_path(
        resolve_codex_for(&runtime, "c1037-two", &codex_home_str),
        "two valid new threads must fail closed instead of picking the newest",
    );
}

#[test]
fn c1037_new_session_no_candidate_fails_closed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    let other_ws = tmp.path().join("other-repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&other_ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let other_ws_str = other_ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
        ],
    );
    let current = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.3-astra", "medium"),
        ],
    );
    let other = write_rollout(
        &codex_home,
        C1037_X_SID,
        "10-00-02",
        &[
            session_meta(C1037_X_SID),
            turn_context("gpt-6.3-astra", "medium"),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts_n(&[&old, &current], &home);
    let start_ms = read_proc_start_ms(pid).expect("read TUI process start time");
    write_threads_db(
        &codex_home,
        &[
            thread_row(OLD_SID, &old, &ws_str, start_ms - 60_000, "cli"),
            thread_row(
                C1037_X_SID,
                &other,
                &other_ws_str,
                start_ms + 5_000,
                "cli",
            ),
        ],
    );

    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let runtime = runtime_from_terminal(&home, "c1037-none", &ws_str, pid, None);
    expect_no_session_path(
        resolve_codex_for(&runtime, "c1037-none", &codex_home_str),
        "no qualifying new interactive thread must fail closed",
    );
}

#[test]
fn c1037_same_cwd_two_terminals_do_not_crosstalk() {
    // Scenario 4a: exactly one new thread, created after both terminals started. Neither pane can
    // prove it owns the thread, so both must fail closed rather than guess.
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let ws = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().into_owned();
        let codex_home = home.join(".codex");

        let old = write_rollout(
            &codex_home,
            OLD_SID,
            "10-00-00",
            &[
                session_meta(OLD_SID),
                turn_context("gpt-6.1-terra", "high"),
            ],
        );
        let x = write_rollout(
            &codex_home,
            C1037_X_SID,
            "10-00-01",
            &[
                session_meta(C1037_X_SID),
                turn_context("gpt-6.3-astra", "medium"),
            ],
        );

        let (_guard_a, pid_a) = spawn_codex_holding_rollouts_n(&[&old, &x], &home);
        let (_guard_b, pid_b) = spawn_codex_holding_rollouts_n(&[&old, &x], &home);
        let start_ms = read_proc_start_ms(pid_a)
            .expect("read pane A start")
            .max(read_proc_start_ms(pid_b).expect("read pane B start"));
        write_threads_db(
            &codex_home,
            &[thread_row(C1037_X_SID, &x, &ws_str, start_ms + 5_000, "cli")],
        );

        let entries = vec![
            terminal_entry("c1037-peer-a", &ws_str, pid_a, None),
            terminal_entry("c1037-peer-b", &ws_str, pid_b, None),
        ];
        let runtime = runtime_from_terminal_entries(&home, entries);
        let codex_home_str = codex_home.to_string_lossy().into_owned();
        expect_no_session_path(
            resolve_codex_for(&runtime, "c1037-peer-a", &codex_home_str),
            "pane A must not claim X while same-cwd peer B could have created it",
        );
        expect_no_session_path(
            resolve_codex_for(&runtime, "c1037-peer-b", &codex_home_str),
            "pane B must not claim X while same-cwd peer A could have created it",
        );
    }

    // Scenario 4b: two new threads created after both terminals started; both panes fail closed.
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let ws = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().into_owned();
        let codex_home = home.join(".codex");

        let old = write_rollout(
            &codex_home,
            OLD_SID,
            "10-00-00",
            &[
                session_meta(OLD_SID),
                turn_context("gpt-6.1-terra", "high"),
            ],
        );
        let x = write_rollout(
            &codex_home,
            C1037_X_SID,
            "10-00-01",
            &[
                session_meta(C1037_X_SID),
                turn_context("gpt-6.3-astra", "medium"),
            ],
        );
        let y = write_rollout(
            &codex_home,
            C1037_Y_SID,
            "10-00-02",
            &[
                session_meta(C1037_Y_SID),
                turn_context("gpt-6.3-astra", "high"),
            ],
        );

        let (_guard_a, pid_a) =
            spawn_codex_holding_rollouts_n(&[&old, &x, &y], &home);
        let (_guard_b, pid_b) =
            spawn_codex_holding_rollouts_n(&[&old, &x, &y], &home);
        let start_ms = read_proc_start_ms(pid_a)
            .expect("read pane A start")
            .max(read_proc_start_ms(pid_b).expect("read pane B start"));
        write_threads_db(
            &codex_home,
            &[
                thread_row(C1037_X_SID, &x, &ws_str, start_ms + 5_000, "cli"),
                thread_row(C1037_Y_SID, &y, &ws_str, start_ms + 6_000, "cli"),
            ],
        );

        let entries = vec![
            terminal_entry("c1037-peer2-a", &ws_str, pid_a, None),
            terminal_entry("c1037-peer2-b", &ws_str, pid_b, None),
        ];
        let runtime = runtime_from_terminal_entries(&home, entries);
        let codex_home_str = codex_home.to_string_lossy().into_owned();
        expect_no_session_path(
            resolve_codex_for(&runtime, "c1037-peer2-a", &codex_home_str),
            "pane A must fail closed when two new threads exist in the same cwd",
        );
        expect_no_session_path(
            resolve_codex_for(&runtime, "c1037-peer2-b", &codex_home_str),
            "pane B must fail closed when two new threads exist in the same cwd",
        );
    }
}

#[test]
fn c1037_different_cwd_peer_not_candidate() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws_a = tmp.path().join("repo-a");
    let ws_b = tmp.path().join("repo-b");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws_a).unwrap();
    fs::create_dir_all(&ws_b).unwrap();
    let ws_a_str = ws_a.to_string_lossy().into_owned();
    let ws_b_str = ws_b.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
        ],
    );
    let x = write_rollout(
        &codex_home,
        C1037_X_SID,
        "10-00-01",
        &[
            session_meta(C1037_X_SID),
            turn_context("gpt-6.3-astra", "medium"),
        ],
    );
    let y = write_rollout(
        &codex_home,
        C1037_Y_SID,
        "10-00-02",
        &[
            session_meta(C1037_Y_SID),
            turn_context("gpt-6.3-astra", "high"),
        ],
    );

    let (_guard_a, pid_a) = spawn_codex_holding_rollouts_n(&[&old, &x], &home);
    let (_guard_b, pid_b) = spawn_codex_holding_rollouts_n(&[&old, &y], &home);
    let start_ms = read_proc_start_ms(pid_a)
        .expect("read target pane start")
        .max(read_proc_start_ms(pid_b).expect("read peer pane start"));
    write_threads_db(
        &codex_home,
        &[
            thread_row(C1037_X_SID, &x, &ws_a_str, start_ms + 5_000, "cli"),
            thread_row(C1037_Y_SID, &y, &ws_b_str, start_ms + 6_000, "cli"),
        ],
    );

    let entries = vec![
        terminal_entry("c1037-cwd-a", &ws_a_str, pid_a, None),
        terminal_entry("c1037-cwd-b", &ws_b_str, pid_b, None),
    ];
    let runtime = runtime_from_terminal_entries(&home, entries);
    let codex_home_str = codex_home.to_string_lossy().into_owned();
    expect_codex_path(
        resolve_codex_for(&runtime, "c1037-cwd-a", &codex_home_str)
            .expect("different-cwd peer must neither block nor be selected"),
        &x,
    );
}

#[test]
fn c1037_account_copy_codex_home_uses_copy_state_db() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("host-home");
    let copy = tmp.path().join("codex-account-copy");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&copy).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();

    let old = write_rollout(
        &copy,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
        ],
    );
    let new = write_rollout(
        &copy,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.3-astra", "medium"),
            token_count(10_000, 258_400),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    let start_ms = read_proc_start_ms(pid).expect("read TUI process start time");
    write_threads_db(
        &copy,
        &[thread_row(NEW_SID, &new, &ws_str, start_ms + 5_000, "cli")],
    );

    let mut runtime = runtime_from_terminal(&home, "c1037-copy", &ws_str, pid, None);
    runtime.test_env_by_pid.insert(
        pid,
        HashMap::from([(
            "CODEX_HOME".to_string(),
            copy.to_string_lossy().to_string(),
        )]),
    );
    let codex_home_str = home.join(".codex").to_string_lossy().into_owned();
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1037-copy")
        .expect("pane present")
        .clone();
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);

    match runtime
        .resolve_codex(&ctx)
        .expect("account-copy new session resolves from the copy's state_5.sqlite")
    {
        NativeTranscript::Codex {
            path, codex_home, ..
        } => {
            assert_eq!(
                fs::canonicalize(&path).expect("canonical resolved path"),
                fs::canonicalize(&new).expect("canonical expected path"),
            );
            let resolved_home = codex_home.expect("resolved codex_home must be reported");
            assert_eq!(
                fs::canonicalize(&resolved_home).expect("canonical resolved codex_home"),
                fs::canonicalize(&copy).expect("canonical account copy home"),
                "resolved codex_home {resolved_home:?} must be the child's CODEX_HOME copy"
            );
        }
        other => panic!("expected a Codex transcript, got {other:?}"),
    }
}

#[test]
fn c1037_subagent_threads_not_candidates() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
        ],
    );
    let sub_thread = write_rollout(
        &codex_home,
        C1037_SUB_THREAD_SID,
        "10-00-01",
        &[session_meta_with_payload(
            C1037_SUB_THREAD_SID,
            json!({ "thread_source": "subagent" }),
        )],
    );
    let sub_parent = write_rollout(
        &codex_home,
        C1037_SUB_PARENT_SID,
        "10-00-02",
        &[session_meta_with_payload(
            C1037_SUB_PARENT_SID,
            json!({ "parent_thread_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa" }),
        )],
    );
    let sub_object = write_rollout(
        &codex_home,
        C1037_SUB_OBJECT_SID,
        "10-00-03",
        &[session_meta_with_payload(
            C1037_SUB_OBJECT_SID,
            json!({ "source": { "kind": "subagent" } }),
        )],
    );
    let exec_rollout = write_rollout(
        &codex_home,
        C1037_EXEC_SID,
        "10-00-04",
        &[
            session_meta(C1037_EXEC_SID),
            turn_context("gpt-6.3-astra", "medium"),
        ],
    );
    let role_rollout = write_rollout(
        &codex_home,
        C1037_ROLE_SID,
        "10-00-05",
        &[
            session_meta(C1037_ROLE_SID),
            turn_context("gpt-6.3-astra", "medium"),
        ],
    );

    let held = [
        old.as_path(),
        sub_thread.as_path(),
        sub_parent.as_path(),
        sub_object.as_path(),
        exec_rollout.as_path(),
        role_rollout.as_path(),
    ];
    let (_guard, pid) = spawn_codex_holding_rollouts_n(&held, &home);
    let start_ms = read_proc_start_ms(pid).expect("read TUI process start time");
    let created_ms = start_ms + 5_000;
    let mut exec_row = thread_row(C1037_EXEC_SID, &exec_rollout, &ws_str, created_ms, "exec");
    exec_row["first_user_message"] = json!("exec run");
    let mut role_row = thread_row(C1037_ROLE_SID, &role_rollout, &ws_str, created_ms, "cli");
    role_row["agent_role"] = json!("worker");

    write_threads_db(
        &codex_home,
        &[
            thread_row(
                C1037_SUB_THREAD_SID,
                &sub_thread,
                &ws_str,
                created_ms,
                "cli",
            ),
            thread_row(
                C1037_SUB_PARENT_SID,
                &sub_parent,
                &ws_str,
                created_ms,
                "cli",
            ),
            thread_row(
                C1037_SUB_OBJECT_SID,
                &sub_object,
                &ws_str,
                created_ms,
                "cli",
            ),
            exec_row,
            role_row,
        ],
    );

    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let runtime = runtime_from_terminal(&home, "c1037-subagents", &ws_str, pid, None);
    expect_no_session_path(
        resolve_codex_for(&runtime, "c1037-subagents", &codex_home_str),
        "subagent/exec/non-interactive rows must not be adopted as a new session",
    );
}

#[test]
fn c1037_stale_label_keeps_label_when_newer_thread_exists() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
        ],
    );
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta(NEW_SID),
            turn_context("gpt-6.3-astra", "medium"),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    let start_ms = read_proc_start_ms(pid).expect("read TUI process start time");
    write_threads_db(
        &codex_home,
        &[thread_row(NEW_SID, &new, &ws_str, start_ms + 5_000, "cli")],
    );

    let runtime = runtime_from_terminal(&home, "c1037-stale-label", &ws_str, pid, Some(OLD_SID));
    let panes = runtime.snapshot.panes.clone();
    let pane = panes
        .iter()
        .find(|pane| pane.pane_id == "c1037-stale-label")
        .expect("pane present")
        .clone();
    assert_eq!(
        pane.agent_session.as_ref().map(|s| s.value.as_str()),
        Some(OLD_SID),
        "fixture pane must carry the bound session label"
    );
    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let ctx = pane_ctx(&pane, &panes, &codex_home_str);

    // H3 semantic change: with multiple live open rollouts and no screen, a stale label is not
    // unique proof anymore and must fail closed rather than silently winning.
    expect_no_session_path(
        runtime.resolve_codex(&ctx),
        "multi-fd live evidence without screen must fail closed even with an old label",
    );
}

#[test]
fn c1037_new_session_with_no_state_db_fails_closed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let codex_home = home.join(".codex");

    let old = write_rollout(
        &codex_home,
        OLD_SID,
        "10-00-00",
        &[
            session_meta(OLD_SID),
            turn_context("gpt-6.1-terra", "high"),
        ],
    );
    let new = write_rollout(
        &codex_home,
        NEW_SID,
        "10-00-01",
        &[
            session_meta_with_cwd(NEW_SID, &ws_str),
            turn_context("gpt-6.3-astra", "medium"),
        ],
    );

    let (_guard, pid) = spawn_codex_holding_rollouts(&old, &new, &home);
    let start_ms = read_proc_start_ms(pid).expect("read TUI process start time");
    // Make the sessions-file fallback tempting: matching cwd header and a fresh mtime after the
    // TUI process started. Without state_5.sqlite the resolver must still fail closed.
    let new_mtime = (start_ms + 5_000) as f64 / 1000.0;
    let status = Command::new("python3")
        .arg("-c")
        .arg("import os, sys; ts = float(sys.argv[2]); os.utime(sys.argv[1], (ts, ts))")
        .arg(&new)
        .arg(new_mtime.to_string())
        .status()
        .expect("run python3 to set rollout mtime");
    assert!(status.success(), "setting rollout mtime failed");
    assert!(
        !codex_home.join("state_5.sqlite").exists(),
        "fixture must not have state_5.sqlite"
    );

    let codex_home_str = codex_home.to_string_lossy().into_owned();
    let runtime = runtime_from_terminal(&home, "c1037-no-db", &ws_str, pid, None);
    expect_no_session_path(
        resolve_codex_for(&runtime, "c1037-no-db", &codex_home_str),
        "missing state_5.sqlite must fail closed instead of scanning sessions mtime",
    );
}
