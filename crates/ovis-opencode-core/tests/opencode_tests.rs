use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Mutex;

use ovis_claude_transcript::stubs::{ConversationPart, TextPhase, ToolState, TurnRole};
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_opencode_core::{
    FreshSessionHost, MemoryOpenCodeStore, MemoryStoreRegistry, MemoryStoreState,
    OPENCODE_LAST_SEEN_SOURCE, OpenCodeConversationReader, OpenCodeError, OpenCodeStore,
    OpenCodeStoreProvider, OpencodeAnswer, OpencodePage, OpencodeRowSize, RowMeta, SessionHeader,
    StoreError, V1MessageRow, V1PartRow, is_valid_message_id, is_valid_session_id,
    no_session_folder, opencode_database_path, opencode_fresh_session, opencode_read_key,
    opencode_record, opencode_record_inline, opencode_session_id, opencode_session_on_screen,
    opencode_skill_invocation, opencode_tabs_on, opencode_terminal_title, opencode_turns,
    page_start, validate_supported_engine,
};
use ovis_pane_state::{AgentSessionInfo, AgentStatus, HerdrPane};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

const BASE_TS: i64 = 1_791_363_600_000;

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

fn make_pane(session: Option<AgentSessionInfo>) -> HerdrPane {
    HerdrPane {
        pane_id: "pane_1".to_owned(),
        workspace_id: "ws_1".to_owned(),
        tab_id: "tab_1".to_owned(),
        focused: true,
        cwd: Some("/repo/app".to_owned()),
        foreground_cwd: Some("/repo/app".to_owned()),
        agent: Some("opencode".to_owned()),
        agent_kind: None,
        agent_status: AgentStatus::Idle,
        agent_message: None,
        agent_session: session,
    }
}

fn make_v2_header(
    id: &str,
    directory: &str,
    title: &str,
    parent_id: Option<&str>,
    created: i64,
) -> SessionHeader {
    SessionHeader {
        id: id.to_owned(),
        parent_id: parent_id.map(str::to_owned),
        directory: directory.to_owned(),
        title: Some(title.to_owned()),
        version: "2.2.2".to_owned(),
        revert: None,
        time_created: created,
    }
}

fn add_v2_user(
    state: &mut MemoryStoreState,
    session_id: &str,
    id: &str,
    seq: i64,
    text: &str,
    ts: i64,
) {
    let data = json!({
        "role": "user",
        "time": { "created": ts },
        "text": text
    });
    state.insert_v2_message(id, session_id, "user", seq, ts, data.to_string());
}

fn add_v2_assistant(
    state: &mut MemoryStoreState,
    session_id: &str,
    id: &str,
    seq: i64,
    parts: Value,
    ts: i64,
    extra: Value,
) {
    let mut data = obj(json!({
        "role": "assistant",
        "time": { "created": ts, "completed": ts + 100 },
        "content": parts,
        "finish": "stop"
    }));
    if let Some(ex) = extra.as_object() {
        for (k, v) in ex {
            data.insert(k.clone(), v.clone());
        }
    }
    state.insert_v2_message(
        id,
        session_id,
        "assistant",
        seq,
        ts + 100,
        Value::Object(data).to_string(),
    );
}

fn reg_with(path: &str, state: MemoryStoreState) -> (MemoryStoreRegistry, MemoryOpenCodeStore) {
    let store = MemoryOpenCodeStore::new(state);
    let mut reg = MemoryStoreRegistry::new();
    reg.register(path, store.clone());
    (reg, store)
}

struct MockFreshHost {
    info: Option<PaneProcessInfo>,
    dirs: HashSet<String>,
    identities: HashMap<i64, i64>,
    starts: HashMap<i64, i64>,
}

impl FreshSessionHost for MockFreshHost {
    fn pane_process_info(&mut self, _pane_id: &str) -> Option<PaneProcessInfo> {
        self.info.clone()
    }

    fn process_start_identity(&self, pid: i64) -> Option<i64> {
        self.identities.get(&pid).copied()
    }

    fn process_start_lower_bound(&self, pid: i64) -> Option<i64> {
        self.starts.get(&pid).copied()
    }

    fn is_directory(&self, path: &str) -> bool {
        self.dirs.contains(path)
    }

    fn realpath(&self, path: &str) -> Option<String> {
        Some(path.to_owned())
    }
}

// =========================================================================
// opencode.test.ts: opencodeDatabasePath
// =========================================================================

// original: "uses XDG_DATA_HOME when set"
#[test]
fn opencode_database_path_uses_xdg_data_home_when_set() {
    let mut env = HashMap::new();
    env.insert("XDG_DATA_HOME".to_owned(), "/custom/data".to_owned());
    assert_eq!(
        opencode_database_path(&env, "/home/alice").as_deref(),
        Some("/custom/data/opencode/opencode.db")
    );
}

// original: "falls back to ~/.local/share when XDG_DATA_HOME is unset or empty"
#[test]
fn opencode_database_path_falls_back_to_local_share() {
    let env = HashMap::new();
    assert_eq!(
        opencode_database_path(&env, "/home/alice").as_deref(),
        Some("/home/alice/.local/share/opencode/opencode.db")
    );
    let mut empty = HashMap::new();
    empty.insert("XDG_DATA_HOME".to_owned(), String::new());
    assert_eq!(
        opencode_database_path(&empty, "/home/alice").as_deref(),
        Some("/home/alice/.local/share/opencode/opencode.db")
    );
}

// original: "returns null when OPENCODE_DB is :memory: and resolves custom OPENCODE_DB"
#[test]
fn opencode_database_path_handles_memory_and_named_db() {
    let mut env = HashMap::new();
    env.insert("OPENCODE_DB".to_owned(), ":memory:".to_owned());
    assert_eq!(opencode_database_path(&env, "/home/alice"), None);

    env.insert("OPENCODE_DB".to_owned(), "custom.db".to_owned());
    assert_eq!(
        opencode_database_path(&env, "/home/alice").as_deref(),
        Some("/home/alice/.local/share/opencode/custom.db")
    );
}

// =========================================================================
// opencode.test.ts: opencodeTabsOn
// =========================================================================

// original: "defaults to true when config file does not exist"
#[test]
fn opencode_tabs_on_defaults_true_when_missing() {
    let dir = TempDir::new().unwrap();
    let env = HashMap::new();
    assert!(opencode_tabs_on(&env, dir.path().to_str().unwrap()));
}

// original: "reads tabs.mode and tabs.enabled from ~/.config/opencode/cli.json"
#[test]
fn opencode_tabs_on_reads_cli_json() {
    let dir = TempDir::new().unwrap();
    let cfg = dir.path().join(".config/opencode");
    fs::create_dir_all(&cfg).unwrap();
    fs::write(cfg.join("cli.json"), r#"{"tabs":{"mode":"off"}}"#).unwrap();
    let env = HashMap::new();
    assert!(!opencode_tabs_on(&env, dir.path().to_str().unwrap()));

    fs::write(
        cfg.join("cli.json"),
        r#"{
  // comment
  "tabs": { "enabled": true, },
}
"#,
    )
    .unwrap();
    assert!(opencode_tabs_on(&env, dir.path().to_str().unwrap()));
}

// original: "respects XDG_CONFIG_HOME and OPENCODE_CLI_CONFIG_CONTENT overlay"
#[test]
fn opencode_tabs_on_respects_xdg_and_overlay() {
    let dir = TempDir::new().unwrap();
    let xdg = dir.path().join("xdg");
    fs::create_dir_all(xdg.join("opencode")).unwrap();
    fs::write(
        xdg.join("opencode/cli.json"),
        r#"{"tabs":{"enabled":true}}"#,
    )
    .unwrap();
    let mut env = HashMap::new();
    env.insert(
        "XDG_CONFIG_HOME".to_owned(),
        xdg.to_str().unwrap().to_owned(),
    );
    assert!(opencode_tabs_on(&env, dir.path().to_str().unwrap()));

    env.insert(
        "OPENCODE_CLI_CONFIG_CONTENT".to_owned(),
        r#"{"tabs":{"mode":"off"}}"#.to_owned(),
    );
    assert!(!opencode_tabs_on(&env, dir.path().to_str().unwrap()));
}

// original: "defaults true on invalid JSON"
#[test]
fn opencode_tabs_on_defaults_true_on_invalid_json() {
    let dir = TempDir::new().unwrap();
    let cfg = dir.path().join(".config/opencode");
    fs::create_dir_all(&cfg).unwrap();
    fs::write(cfg.join("cli.json"), "{not valid json").unwrap();
    let env = HashMap::new();
    assert!(opencode_tabs_on(&env, dir.path().to_str().unwrap()));
}

// original: "opencodeTabsOn handles unreadable directory paths gracefully"
#[test]
fn opencode_tabs_on_handles_nonexistent_xdg_path() {
    let mut env = HashMap::new();
    env.insert(
        "XDG_CONFIG_HOME".to_owned(),
        Path::new("/nonexistent/ovis/test/path")
            .to_str()
            .unwrap()
            .to_owned(),
    );
    assert!(opencode_tabs_on(&env, "/nonexistent/home"));
}

// =========================================================================
// opencode.test.ts: opencodeSessionId, opencodeSessionOnScreen, opencodeTerminalTitle
// =========================================================================

// original: "extracts ses_* id from pane agent_session"
#[test]
fn opencode_session_id_extracts_valid_session_from_pane() {
    let p_ok = make_pane(Some(AgentSessionInfo {
        agent: "opencode".to_owned(),
        kind: "id".to_owned(),
        source: "herdr:opencode".to_owned(),
        value: "ses_abc123".to_owned(),
    }));
    assert_eq!(opencode_session_id(&p_ok).as_deref(), Some("ses_abc123"));

    let p_bad = make_pane(Some(AgentSessionInfo {
        agent: "opencode".to_owned(),
        kind: "id".to_owned(),
        source: "cli".to_owned(),
        value: "not-a-session".to_owned(),
    }));
    assert_eq!(opencode_session_id(&p_bad), None);
    assert!(is_valid_session_id("ses_abc123"));
    assert!(!is_valid_session_id("bad_id"));
    assert!(is_valid_message_id("msg_01ABC"));
    assert!(!is_valid_message_id(""));
}

// original: "opencodeSessionOnScreen returns screen session id only when source is screen"
#[test]
fn opencode_session_on_screen_checks_screen_source() {
    let p_screen = make_pane(Some(AgentSessionInfo {
        agent: "opencode".to_owned(),
        kind: "id".to_owned(),
        source: "herdr:opencode".to_owned(),
        value: "ses_scr01".to_owned(),
    }));
    assert_eq!(
        opencode_session_on_screen(&p_screen).as_deref(),
        Some("ses_scr01")
    );

    let p_cli = make_pane(Some(AgentSessionInfo {
        agent: "opencode".to_owned(),
        kind: "id".to_owned(),
        source: OPENCODE_LAST_SEEN_SOURCE.to_owned(),
        value: "ses_cli01".to_owned(),
    }));
    assert_eq!(opencode_session_on_screen(&p_cli), None);
}

// original: "formats terminal title matching OpenCode's OC | prefix and truncation"
#[test]
fn opencode_terminal_title_formats_and_truncates() {
    assert_eq!(opencode_terminal_title("Fix bug"), "OC | Fix bug");
    assert_eq!(opencode_terminal_title(""), "OC | ");
    let long = "a".repeat(60);
    let formatted = opencode_terminal_title(&long);
    assert!(formatted.starts_with("OC | "));
    assert!(formatted.ends_with('\u{2026}'));
    assert_eq!(formatted.chars().count(), 43);
}

// original: "opencodeSkillInvocation formats skill prompt line"
#[test]
fn opencode_skill_invocation_formats_prompt() {
    let out = opencode_skill_invocation("deploy-prod");
    assert!(out.contains("deploy-prod"));
}

// =========================================================================
// opencode.test.ts: opencodeRecord & opencodeTurns (v2 & v1 folding)
// =========================================================================

// original: "folds user + assistant text, reasoning, tool calls, and skips synthetic/ignored parts"
#[test]
fn opencode_turns_folds_text_reasoning_tools_and_skips_synthetic() {
    let user_data = obj(json!({
        "time": { "created": BASE_TS },
        "text": "Explain main.rs"
    }));
    let asst_data = obj(json!({
        "time": { "created": BASE_TS + 1000, "completed": BASE_TS + 2000 },
        "content": [
            { "type": "reasoning", "text": "Let me read main.rs" },
            {
                "type": "tool",
                "callID": "call_1",
                "name": "read",
                "state": {
                    "status": "completed",
                    "input": { "filePath": "src/main.rs" },
                    "output": "fn main() {}"
                }
            },
            { "type": "text", "text": "Here is the explanation." }
        ],
        "finish": "stop"
    }));
    let turns = opencode_turns(&[
        opencode_record_inline("m1", "user", &user_data),
        opencode_record_inline("m2", "assistant", &asst_data),
    ]);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].role, TurnRole::User);
    assert_eq!(turns[1].role, TurnRole::Assistant);
    assert_eq!(turns[1].parts.len(), 3);
    assert!(
        matches!(&turns[1].parts[0], ConversationPart::Thinking { text } if text == "Let me read main.rs")
    );
    assert!(
        matches!(&turns[1].parts[1], ConversationPart::Tool(t) if t.name == "read" && t.state == Some(ToolState::Ok))
    );
    assert!(
        matches!(&turns[1].parts[2], ConversationPart::Text { text, phase: Some(TextPhase::FinalAnswer), .. } if text == "Here is the explanation.")
    );
}

// original: "merges consecutive assistant messages in the same turn and marks intermediate text as commentary"
#[test]
fn opencode_turns_merges_consecutive_assistant_and_marks_commentary() {
    let u = obj(json!({ "time": { "created": BASE_TS }, "text": "Do work" }));
    let a1 = obj(json!({
        "time": { "created": BASE_TS + 100 },
        "content": [
            { "type": "text", "text": "Checking files..." },
            { "type": "tool", "callID": "c1", "name": "bash", "state": { "status": "completed", "input": { "command": "ls" }, "output": "ok" } }
        ],
        "finish": "tool-calls"
    }));
    let a2 = obj(json!({
        "time": { "created": BASE_TS + 200, "completed": BASE_TS + 300 },
        "content": [
            { "type": "text", "text": "All done." }
        ],
        "finish": "stop"
    }));
    let turns = opencode_turns(&[
        opencode_record_inline("u1", "user", &u),
        opencode_record_inline("a1", "assistant", &a1),
        opencode_record_inline("a2", "assistant", &a2),
    ]);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].parts.len(), 3);
    assert!(
        matches!(&turns[1].parts[0], ConversationPart::Text { text, .. } if text == "Checking files...")
    );
    assert!(
        matches!(&turns[1].parts[2], ConversationPart::Text { text, phase: Some(TextPhase::FinalAnswer), .. } if text == "All done.")
    );
}

// original: "renders pending/running/error tool states and error messages"
#[test]
fn opencode_turns_renders_tool_states_and_errors() {
    let a = obj(json!({
        "time": { "created": BASE_TS },
        "content": [
            { "type": "tool", "callID": "c1", "name": "bash", "state": { "status": "pending", "input": { "command": "sleep 1" } } },
            { "type": "tool", "callID": "c2", "name": "bash", "state": { "status": "running", "input": { "command": "sleep 2" } } },
            { "type": "tool", "callID": "c3", "name": "bash", "state": { "status": "error", "input": { "command": "false" }, "error": { "message": "exit 1" } } }
        ]
    }));
    let turns = opencode_turns(&[opencode_record_inline("a1", "assistant", &a)]);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].parts.len(), 3);
    assert!(
        matches!(&turns[0].parts[0], ConversationPart::Tool(t) if t.state == Some(ToolState::Pending))
    );
    assert!(
        matches!(&turns[0].parts[1], ConversationPart::Tool(t) if t.state == Some(ToolState::Pending))
    );
    assert!(
        matches!(&turns[0].parts[2], ConversationPart::Tool(t) if t.state == Some(ToolState::Error) && t.output == "exit 1")
    );
}

// original: "handles message-level assistant error notice"
#[test]
fn opencode_turns_handles_assistant_error_notice() {
    let a = obj(json!({
        "time": { "created": BASE_TS },
        "error": { "type": "api", "message": "Rate limit exceeded" }
    }));
    let turns = opencode_turns(&[opencode_record_inline("a1", "assistant", &a)]);
    assert_eq!(turns.len(), 1);
    assert!(turns[0].parts.iter().any(
        |p| matches!(p, ConversationPart::Text { text, .. } if text.contains("Rate limit exceeded"))
    ));
}

// original: "handles opencodeRecord with oversized tool output setting output_ref"
#[test]
fn opencode_record_sets_output_ref_when_truncated() {
    let msg = obj(json!({
        "role": "assistant",
        "time": { "created": BASE_TS, "completed": BASE_TS + 50 },
        "content": [
            {
                "type": "tool",
                "callID": "call_big",
                "name": "bash",
                "state": {
                    "status": "completed",
                    "input": { "command": "cat big.log" },
                    "content": [{ "type": "text", "text": "x".repeat(5000) }]
                }
            },
            { "type": "text", "text": "Done reading" }
        ],
        "finish": "stop"
    }));
    let rec = opencode_record("msg_1", "assistant", &msg, Some(&|_hash: &str| true));
    let turns = opencode_turns(&[rec]);
    assert_eq!(turns.len(), 1);
    let tool = turns[0]
        .parts
        .iter()
        .find_map(|p| match p {
            ConversationPart::Tool(t) => Some(t),
            _ => None,
        })
        .expect("tool part");
    assert_eq!(tool.output_ref.as_deref(), Some("msg_1:0"));
}

// original: "skips empty assistant messages without parts or errors"
#[test]
fn opencode_turns_skips_empty_assistant_messages() {
    let u = obj(json!({ "time": { "created": BASE_TS }, "text": "hi" }));
    let empty_a = obj(json!({ "time": { "created": BASE_TS + 1 }, "content": [] }));
    let turns = opencode_turns(&[
        opencode_record_inline("u1", "user", &u),
        opencode_record_inline("a1", "assistant", &empty_a),
    ]);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].role, TurnRole::User);
}

// original: "maps skill tool invocations to SkillActivity"
#[test]
fn opencode_turns_maps_skill_tool_to_skill_activity() {
    let a = obj(json!({
        "time": { "created": BASE_TS, "completed": BASE_TS + 10 },
        "content": [
            {
                "type": "tool",
                "callID": "c_sk",
                "name": "skill",
                "state": {
                    "status": "completed",
                    "input": { "name": "deploy-guide" },
                    "output": "loaded"
                }
            }
        ],
        "finish": "stop"
    }));
    let turns = opencode_turns(&[opencode_record_inline("a1", "assistant", &a)]);
    assert_eq!(turns.len(), 1);
    let has_skill = turns[0]
        .parts
        .iter()
        .any(|p| matches!(p, ConversationPart::Tool(t) if t.skill.as_ref().is_some_and(|sk| sk.name == "deploy-guide")));
    assert!(has_skill);
}

// original: "captures omo task result blocks"
#[test]
fn opencode_turns_captures_omo_task_result() {
    let sh = obj(json!({
        "time": { "created": BASE_TS },
        "command": "cargo test",
        "output": { "output": "ok\n" }
    }));
    let turns = opencode_turns(&[opencode_record_inline("s1", "shell", &sh)]);
    assert_eq!(turns.len(), 1);
    let has_shell = turns[0]
        .parts
        .iter()
        .any(|p| matches!(p, ConversationPart::Notice { text, source: Some(src) } if src == "shell" && text.contains("cargo test")));
    assert!(has_shell);
}

// =========================================================================
// opencode.test.ts: pageStart
// =========================================================================

// original: "computes pageStart bounded by MAX_PAGE_PROMPTS and byte window"
#[test]
fn page_start_respects_prompt_and_byte_bounds() {
    let make_row = |id: &str, seq: i64, row_type: &str, size: usize| RowMeta {
        id: id.to_owned(),
        seq,
        row_type: row_type.to_owned(),
        updated: BASE_TS + seq,
        size,
        parts_updated: None,
        parts_max_updated: None,
    };
    let rows = [
        make_row("u0", 1, "user", 100),
        make_row("a0", 2, "assistant", 200),
        make_row("u1", 3, "user", 100),
        make_row("a1", 4, "assistant", 200),
        make_row("u2", 5, "user", 100),
        make_row("a2", 6, "assistant", 200),
    ];
    assert_eq!(page_start(rows.iter(), 6, false, 100_000, 2), 3);
    assert_eq!(page_start(rows.iter(), 6, false, 350, 10), 1);
    assert_eq!(page_start(rows.iter(), 0, false, 100_000, 10), 0);
}

// =========================================================================
// opencode.test.ts: OpenCodeConversationReader (v2 & v1 DB reading, paging, caching, tool output, image)
// =========================================================================

// original: "reads v2 session turns and metadata by sessionId"
#[test]
fn reader_v2_reads_session_turns_and_metadata() {
    let mut state = MemoryStoreState::new_v2();
    state.insert_v2_session(make_v2_header(
        "ses_1",
        "/repo/app",
        "My Session",
        None,
        BASE_TS,
    ));
    add_v2_user(&mut state, "ses_1", "msg_1", 1, "Hello", BASE_TS);
    add_v2_assistant(
        &mut state,
        "ses_1",
        "msg_2",
        2,
        json!([{ "type": "text", "text": "World" }]),
        BASE_TS + 1000,
        json!({ "model": { "modelID": "claude-sonnet-4" }, "usage": { "inputTokens": 100, "outputTokens": 50 } }),
    );
    let (reg, _store) = reg_with("/db/opencode.db", state);
    let mut reader = OpenCodeConversationReader::new();
    let ans = reader
        .conversation(
            &reg,
            "/db/opencode.db",
            "ses_1",
            &OpencodePage::default(),
            None,
        )
        .unwrap();
    let page = ans.into_page_result().expect("page");
    assert_eq!(page.turns.len(), 2);
    assert_eq!(page.cursor, None);
    assert!(!page.history_id.is_empty());
}

// original: "paginates v2 session with before cursor"
#[test]
fn reader_v2_paginates_with_before_cursor() {
    let mut state = MemoryStoreState::new_v2();
    state.insert_v2_session(make_v2_header(
        "ses_pg",
        "/repo/app",
        "Paged",
        None,
        BASE_TS,
    ));
    for i in 0..25_i64 {
        let ts = BASE_TS + i * 2000;
        add_v2_user(
            &mut state,
            "ses_pg",
            &format!("msg_u{i:02}"),
            i * 2 + 1,
            &format!("prompt {i}"),
            ts,
        );
        add_v2_assistant(
            &mut state,
            "ses_pg",
            &format!("msg_a{i:02}"),
            i * 2 + 2,
            json!([{ "type": "text", "text": format!("reply {i}") }]),
            ts + 1000,
            json!({}),
        );
    }
    let (reg, _store) = reg_with("/db/opencode.db", state);
    let mut reader = OpenCodeConversationReader::new();

    let first = reader
        .conversation(
            &reg,
            "/db/opencode.db",
            "ses_pg",
            &OpencodePage {
                prompts: Some(10),
                ..Default::default()
            },
            None,
        )
        .unwrap()
        .into_page_result()
        .expect("first page");
    let cursor = first.cursor.clone().expect("cursor");
    assert_eq!(first.turns.len(), 20);

    let second = reader
        .conversation(
            &reg,
            "/db/opencode.db",
            "ses_pg",
            &OpencodePage {
                before: Some(cursor),
                prompts: Some(10),
                ..Default::default()
            },
            None,
        )
        .unwrap()
        .into_page_result()
        .expect("second page");
    assert!(second.cursor.is_some());
    assert_eq!(second.turns.len(), 20);

    let third = reader
        .conversation(
            &reg,
            "/db/opencode.db",
            "ses_pg",
            &OpencodePage {
                before: second.cursor,
                prompts: Some(10),
                ..Default::default()
            },
            None,
        )
        .unwrap()
        .into_page_result()
        .expect("third page");
    assert!(third.cursor.is_none());
    assert_eq!(third.turns.len(), 10);
}

// original: "filters out reverted messages at or after session revert messageID"
#[test]
fn reader_v2_filters_reverted_messages() {
    let mut state = MemoryStoreState::new_v2();
    state.insert_v2_session(make_v2_header(
        "ses_rev",
        "/repo/app",
        "Reverted",
        None,
        BASE_TS,
    ));
    state.set_v2_revert("ses_rev", Some(r#"{"messageID":"msg_u2"}"#.to_owned()));
    add_v2_user(&mut state, "ses_rev", "msg_u1", 1, "keep me", BASE_TS);
    add_v2_assistant(
        &mut state,
        "ses_rev",
        "msg_a1",
        2,
        json!([{"type":"text","text":"kept"}]),
        BASE_TS + 10,
        json!({}),
    );
    add_v2_user(
        &mut state,
        "ses_rev",
        "msg_u2",
        3,
        "reverted prompt",
        BASE_TS + 20,
    );
    add_v2_assistant(
        &mut state,
        "ses_rev",
        "msg_a2",
        4,
        json!([{"type":"text","text":"reverted reply"}]),
        BASE_TS + 30,
        json!({}),
    );

    let (reg, _store) = reg_with("/db/opencode.db", state);
    let mut reader = OpenCodeConversationReader::new();
    let page = reader
        .conversation(
            &reg,
            "/db/opencode.db",
            "ses_rev",
            &OpencodePage::default(),
            None,
        )
        .unwrap()
        .into_page_result()
        .expect("page");
    assert_eq!(page.turns.len(), 2);
}

// original: "reads v1 session messages and parts"
#[test]
fn reader_v1_reads_session_messages_and_parts() {
    let mut state = MemoryStoreState::new_v1();
    state.insert_v1_session(make_v2_header(
        "ses_v1",
        "/repo/v1",
        "V1 Session",
        None,
        BASE_TS,
    ));
    state.insert_v1_message(
        "ses_v1",
        V1MessageRow {
            id: "msg_1".to_owned(),
            time_created: BASE_TS,
            time_updated: BASE_TS,
            data: json!({ "role": "user", "time": { "created": BASE_TS } }).to_string(),
        },
    );
    state.insert_v1_part(
        "ses_v1",
        V1PartRow {
            id: "prt_1".to_owned(),
            message_id: "msg_1".to_owned(),
            data: json!({ "type": "text", "text": "Hello v1" }).to_string(),
            time_created: BASE_TS,
            time_updated: BASE_TS,
        },
    );
    state.insert_v1_message(
        "ses_v1",
        V1MessageRow {
            id: "msg_2".to_owned(),
            time_created: BASE_TS + 100,
            time_updated: BASE_TS + 200,
            data: json!({ "role": "assistant", "time": { "created": BASE_TS + 100, "completed": BASE_TS + 200 }, "finish": "stop" }).to_string(),
        },
    );
    state.insert_v1_part(
        "ses_v1",
        V1PartRow {
            id: "prt_2".to_owned(),
            message_id: "msg_2".to_owned(),
            data: json!({ "type": "text", "text": "Hi from v1" }).to_string(),
            time_created: BASE_TS + 100,
            time_updated: BASE_TS + 200,
        },
    );

    let (reg, _store) = reg_with("/db/v1.db", state);
    let mut reader = OpenCodeConversationReader::new();
    let page = reader
        .conversation(&reg, "/db/v1.db", "ses_v1", &OpencodePage::default(), None)
        .unwrap()
        .into_page_result()
        .expect("v1 page");
    assert_eq!(page.turns.len(), 2);
}

// original: "caches latest page when stats match and invalidates on new message"
#[test]
fn reader_v2_caches_and_invalidates_on_change() {
    let mut state = MemoryStoreState::new_v2();
    state.insert_v2_session(make_v2_header("ses_c", "/repo/c", "Cached", None, BASE_TS));
    add_v2_user(&mut state, "ses_c", "msg_u1", 1, "first", BASE_TS);
    let (reg, store) = reg_with("/db/c.db", state);
    let mut reader = OpenCodeConversationReader::new();

    let p1 = reader
        .conversation(&reg, "/db/c.db", "ses_c", &OpencodePage::default(), None)
        .unwrap()
        .into_page_result()
        .unwrap();
    let p2 = reader
        .conversation(&reg, "/db/c.db", "ses_c", &OpencodePage::default(), None)
        .unwrap()
        .into_page_result()
        .unwrap();
    assert_eq!(p1.turns.len(), 1);
    assert_eq!(p2.turns.len(), 1);

    store.with_mut(|st| {
        add_v2_assistant(
            st,
            "ses_c",
            "msg_a1",
            2,
            json!([{"type":"text","text":"second"}]),
            BASE_TS + 50,
            json!({}),
        );
    });
    let p3 = reader
        .conversation(&reg, "/db/c.db", "ses_c", &OpencodePage::default(), None)
        .unwrap()
        .into_page_result()
        .unwrap();
    assert_eq!(p3.turns.len(), 2);
}

// original: "tool_output resolves <msg_id>:<block_index> ref on v2"
#[test]
fn reader_resolves_tool_output_ref() {
    let mut state = MemoryStoreState::new_v2();
    state.insert_v2_session(make_v2_header("ses_t", "/repo/t", "Tool", None, BASE_TS));
    add_v2_assistant(
        &mut state,
        "ses_t",
        "msg_tool",
        1,
        json!([{
            "type": "tool",
            "callID": "call_99",
            "name": "bash",
            "state": { "status": "completed", "input": { "command": "echo hi" }, "content": [{ "type": "text", "text": "FULL_OUTPUT_DATA" }] }
        }]),
        BASE_TS,
        json!({}),
    );
    let (reg, _store) = reg_with("/db/t.db", state);
    let reader = OpenCodeConversationReader::new();
    let out = reader
        .tool_output(&reg, "/db/t.db", "ses_t", "msg_tool:0")
        .unwrap();
    assert_eq!(out.as_deref(), Some("FULL_OUTPUT_DATA"));
    assert_eq!(
        reader
            .tool_output(&reg, "/db/t.db", "ses_t", "invalid:ref")
            .unwrap(),
        None
    );
}

// original: "image decodes base64 data URL from opencode:<msg_id>:<index> ref"
#[test]
fn reader_decodes_image_from_opencode_ref() {
    let mut state = MemoryStoreState::new_v2();
    state.insert_v2_session(make_v2_header("ses_i", "/repo/i", "Img", None, BASE_TS));
    let data = json!({
        "role": "user",
        "time": { "created": BASE_TS },
        "files": [
            { "mime": "image/png", "uri": "data:image/png;base64,SGVsbG8=" }
        ]
    });
    state.insert_v2_message("msg_img", "ses_i", "user", 1, BASE_TS, data.to_string());
    let (reg, _store) = reg_with("/db/i.db", state);
    let reader = OpenCodeConversationReader::new();
    let img = reader
        .image(&reg, "/db/i.db", "ses_i", "opencode:msg_img:0")
        .unwrap()
        .expect("image");
    assert_eq!(img.media_type, "image/png");
    assert_eq!(img.bytes, b"Hello");
}

// original: "sessions_titled matches sessions by terminal title"
#[test]
fn reader_sessions_titled_matches_title() {
    let mut state = MemoryStoreState::new_v2();
    state.insert_v2_session(make_v2_header(
        "ses_older",
        "/repo/app",
        "Older Task",
        None,
        BASE_TS,
    ));
    state.insert_v2_session(make_v2_header(
        "ses_newer",
        "/repo/app",
        "Target Task",
        None,
        BASE_TS + 100,
    ));
    let (reg, _store) = reg_with("/db/app.db", state);
    let reader = OpenCodeConversationReader::new();
    let matches = reader
        .sessions_titled(&reg, Some("/db/app.db"), "OC | Target Task")
        .unwrap();
    assert_eq!(matches, vec!["ses_newer".to_owned()]);
}

// original: "root_sessions returns non-child sessions preserving order"
#[test]
fn reader_root_sessions_skips_child_sessions() {
    let mut state = MemoryStoreState::new_v2();
    state.insert_v2_session(make_v2_header(
        "ses_root",
        "/repo/app",
        "Root",
        None,
        BASE_TS,
    ));
    state.insert_v2_session(make_v2_header(
        "ses_child",
        "/repo/app",
        "Child",
        Some("ses_root"),
        BASE_TS + 200,
    ));
    let (reg, _store) = reg_with("/db/root.db", state);
    let reader = OpenCodeConversationReader::new();
    let ids = vec!["ses_root".to_owned(), "ses_child".to_owned()];
    let roots = reader
        .root_sessions(&reg, Some("/db/root.db"), &ids)
        .unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].id, "ses_root");
}

// original: "opencodeReadKey distinguishes path and session_id"
#[test]
fn opencode_read_key_distinguishes_inputs() {
    let k1 = opencode_read_key("/db/a.db", "ses_1");
    let k2 = opencode_read_key("/db/a.db", "ses_2");
    let k3 = opencode_read_key("/db/b.db", "ses_1");
    assert_ne!(k1, k2);
    assert_ne!(k1, k3);
}

// original: "noSessionFolder extracts directory from argv or falls back to cwd"
#[test]
fn no_session_folder_extracts_from_argv_or_cwd() {
    let dirs: HashSet<&str> = ["/repo/arg", "/repo/cwd"].into_iter().collect();
    let is_dir = |p: &str| dirs.contains(p);

    let argv = vec!["opencode".to_owned(), "/repo/arg".to_owned()];
    assert_eq!(
        no_session_folder(Some(&argv), Some("/repo/cwd"), is_dir).as_deref(),
        Some("/repo/arg")
    );
    let argv_flags = vec!["opencode".to_owned(), "--standalone".to_owned()];
    assert_eq!(
        no_session_folder(Some(&argv_flags), Some("/repo/cwd"), is_dir).as_deref(),
        Some("/repo/cwd")
    );
    let argv_session = vec!["opencode".to_owned(), "-s".to_owned(), "ses_1".to_owned()];
    assert_eq!(
        no_session_folder(Some(&argv_session), Some("/repo/cwd"), is_dir),
        None
    );
}

// original: "opencodeFreshSession detects newly created root session started after process start"
#[test]
fn opencode_fresh_session_detects_new_session() {
    let state = MemoryStoreState::new_v2();
    let (reg, store) = reg_with("/db/fresh.db", state);

    let mut dirs = HashSet::new();
    dirs.insert("/repo/fresh".to_owned());
    let mut identities = HashMap::new();
    identities.insert(4200, 999_111);
    let mut starts = HashMap::new();
    starts.insert(4200, BASE_TS);

    let mut host = MockFreshHost {
        info: Some(PaneProcessInfo {
            pane_id: "pane_1".to_owned(),
            tty: None,
            shell_pid: Some(4100),
            foreground_process_group_id: Some(4200),
            foreground_processes: vec![PaneProcessInfoProcess {
                pid: 4200,
                name: "opencode".to_owned(),
                argv0: Some("opencode".to_owned()),
                cmdline: Some("opencode".to_owned()),
                cwd: Some("/repo/fresh".to_owned()),
                argv: Some(vec!["opencode".to_owned()]),
            }],
        }),
        dirs,
        identities,
        starts,
    };

    let res = opencode_fresh_session(
        "pane_1",
        Some("/repo/fresh"),
        "█▀▀█ █▀▀█ █▀▀█ █▀▀▄ █▀▀▀ █▀▀█ █▀▀█ █▀▀█\n█  █ █  █ █▀▀▀ █  █ █    █  █ █  █ █▀▀▀\n▀▀▀▀ █▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀\n┃ Ask anything...\n╹▀▀▀▀\n",
        Some("/db/fresh.db"),
        &reg,
        &mut host,
    );
    assert_eq!(
        res.as_deref(),
        Some("unwritten:opencode:pane_1:4200:999111")
    );

    // Once a session is written after process start, opencode_fresh_session returns None
    store.with_mut(|st| {
        st.insert_v2_session(make_v2_header(
            "ses_new",
            "/repo/fresh",
            "Fresh",
            None,
            BASE_TS + 5000,
        ));
    });
    let res_after = opencode_fresh_session(
        "pane_1",
        Some("/repo/fresh"),
        "█▀▀█ █▀▀█ █▀▀█ █▀▀▄ █▀▀▀ █▀▀█ █▀▀█ █▀▀█\n█  █ █  █ █▀▀▀ █  █ █    █  █ █  █ █▀▀▀\n▀▀▀▀ █▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀\n┃ Ask anything...\n╹▀▀▀▀\n",
        Some("/db/fresh.db"),
        &reg,
        &mut host,
    );
    assert_eq!(res_after, None);
}

// original: "returns Unavailable transcript_missing when store path is unregistered"
#[test]
fn reader_returns_unavailable_on_missing_database() {
    let reg = MemoryStoreRegistry::new();
    let mut reader = OpenCodeConversationReader::new();
    let ans = reader
        .conversation(&reg, "/db/nope.db", "ses_1", &OpencodePage::default(), None)
        .unwrap();
    assert!(matches!(
        ans,
        OpencodeAnswer::Unavailable { reason } if reason == "transcript_missing"
    ));
}

// original: "returns Unavailable no_session_id when session id is invalid"
#[test]
fn reader_returns_unavailable_on_invalid_session_id() {
    let reg = MemoryStoreRegistry::new();
    let mut reader = OpenCodeConversationReader::new();
    let ans = reader
        .conversation(&reg, "/db/nope.db", "bad", &OpencodePage::default(), None)
        .unwrap();
    assert!(matches!(
        ans,
        OpencodeAnswer::Unavailable { reason } if reason == "no_session_id"
    ));
}

// original: "9-engine scope check rejects unsupported engines"
#[test]
fn supported_engine_validation_enforces_nine_engines() {
    for eng in [
        "agy", "claude", "codex", "grok", "kimi", "omp", "opencode", "pi", "zcode",
    ] {
        assert_eq!(validate_supported_engine(eng).unwrap(), eng);
    }
    assert!(matches!(
        validate_supported_engine("aider"),
        Err(OpenCodeError::UnsupportedEngine(_))
    ));
}

// =========================================================================
// opencode-last-seen.test.ts (3 tests)
// =========================================================================

// original: "session_version returns None when session does not exist"
#[test]
fn opencode_last_seen_returns_none_when_no_session() {
    let state = MemoryStoreState::new_v2();
    let (reg, _store) = reg_with("/db/ls.db", state);
    let reader = OpenCodeConversationReader::new();
    let ver = reader
        .session_version(&reg, "/db/ls.db", "ses_missing")
        .unwrap();
    assert!(ver.is_none());
}

// original: "session_version returns version token & OPENCODE_LAST_SEEN_SOURCE constant matches"
#[test]
fn opencode_last_seen_returns_version_and_source_constant() {
    let mut state = MemoryStoreState::new_v2();
    state.insert_v2_session(make_v2_header(
        "ses_ls",
        "/repo/ls",
        "Last Seen",
        None,
        BASE_TS,
    ));
    add_v2_user(&mut state, "ses_ls", "msg_u1", 1, "ping", BASE_TS);
    add_v2_assistant(
        &mut state,
        "ses_ls",
        "msg_a1",
        2,
        json!([{ "type": "text", "text": "pong" }]),
        BASE_TS + 5000,
        json!({}),
    );
    let (reg, store) = reg_with("/db/ls.db", state);
    let reader = OpenCodeConversationReader::new();
    let v1 = reader
        .session_version(&reg, "/db/ls.db", "ses_ls")
        .unwrap()
        .expect("v1");
    assert_eq!(v1, "2.2.2");
    assert_eq!(OPENCODE_LAST_SEEN_SOURCE, "ovis:opencode-last-seen");
    let _ = store;
}

// original: "supports injectable OpenCodeStoreProvider wrapper and explicit row_size"
struct CountingProvider {
    inner: MemoryStoreRegistry,
    opens: Mutex<usize>,
}

impl OpenCodeStoreProvider for CountingProvider {
    fn exists(&self, path: &str) -> bool {
        self.inner.exists(path)
    }

    fn open(&self, path: &str, busy_ms: u64) -> Result<Box<dyn OpenCodeStore + '_>, StoreError> {
        *self.opens.lock().unwrap() += 1;
        self.inner.open(path, busy_ms)
    }
}

#[test]
fn opencode_last_seen_and_injectable_provider_work_end_to_end() {
    let mut state = MemoryStoreState::new_v2();
    state.insert_v2_session(make_v2_header("ses_p", "/repo/p", "Prov", None, BASE_TS));
    add_v2_user(&mut state, "ses_p", "msg_u1", 1, "hi", BASE_TS);
    let (reg, _store) = reg_with("/db/p.db", state);
    let provider = CountingProvider {
        inner: reg,
        opens: Mutex::new(0),
    };
    let mut reader = OpenCodeConversationReader::new();
    let page = reader
        .conversation(
            &provider,
            "/db/p.db",
            "ses_p",
            &OpencodePage::default(),
            Some(OpencodeRowSize::Bytes),
        )
        .unwrap()
        .into_page_result()
        .expect("page");
    assert_eq!(page.turns.len(), 1);
    assert!(*provider.opens.lock().unwrap() >= 1);
}
