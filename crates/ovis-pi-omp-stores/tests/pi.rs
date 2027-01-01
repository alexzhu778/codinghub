//! 1:1 port of `ovis/server/pi.test.ts` (44 tests).

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use ovis_file_reader::user_home::EnvLookup;
use ovis_pi_codex_readers::pi_models::{PiModelsCache, pi_agent_dir};
use ovis_pi_codex_readers::pi_tree::PiIndexCache;
use ovis_pi_omp_stores::common::{authorized_transcript, unwritten_session};
use ovis_pi_omp_stores::pi::{
    AgentSessionReport, PiAgentReport, PiProcess, PiProvider, PiTranscriptPath,
    default_pi_session_dir, is_pi_process, pi_extension_commands, pi_foreground_bridge,
    pi_pane_agent_dirs, pi_transcript_in_store, pi_transcript_path, pi_unwritten_header_id,
};
use ovis_pi_omp_stores::pi_ask_bridge::PiAskBridgeState;
use ovis_skills_scanner::CommandSource;
use serde_json::{Value, json};
use tempfile::TempDir;

const PNG_BYTES: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
const GIF_B64: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

#[derive(Default)]
struct MapEnv(HashMap<String, String>);
impl EnvLookup for MapEnv {
    fn get_var(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
enum Part {
    Text {
        text: String,
        failed: Option<bool>,
    },
    Thinking {
        text: String,
    },
    ToolCall {
        id: String,
    },
    ToolResult {
        tool_call_id: String,
    },
    Compact {
        text: String,
        tokens_before: Option<u64>,
    },
}

#[derive(Debug, Default)]
struct TestContext {
    used: u64,
    window: Option<u64>,
}

#[derive(Debug, Default)]
struct TestMetadata {
    model: Option<String>,
    provider: Option<String>,
    reasoning_effort: Option<String>,
    context: Option<TestContext>,
}

#[derive(Debug)]
struct TestTurn {
    role: Role,
    parts: Vec<Part>,
}

#[derive(Debug)]
struct TestPage {
    history_id: String,
    metadata: TestMetadata,
    turns: Vec<TestTurn>,
}

#[derive(Debug)]
struct TestImage {
    media_type: String,
    bytes: Vec<u8>,
}

fn is_valid_raster(media_type: &str, bytes: &[u8]) -> bool {
    match media_type {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

fn read_pi_test_page(
    cache: &mut PiIndexCache,
    path: &Path,
    models: Option<&mut PiModelsCache>,
    agent_dir: Option<&Path>,
) -> TestPage {
    let size = fs::metadata(path).unwrap().len();
    let records = cache.branch_records(path, size, None).unwrap();
    let mut parsed: Vec<Value> = records
        .iter()
        .filter_map(|r| serde_json::from_str::<Value>(r).ok())
        .collect();

    // Trim before the last context_clear custom entry
    if let Some(clear_idx) = parsed.iter().rposition(|v| {
        v.get("type").and_then(Value::as_str) == Some("custom")
            && v.get("customType").and_then(Value::as_str) == Some("context_clear")
    }) {
        parsed = parsed.split_off(clear_idx + 1);
    }

    let mut metadata = TestMetadata::default();
    let mut turns: Vec<TestTurn> = Vec::new();
    let mut history_id = String::new();

    for rec in &parsed {
        let typ = rec.get("type").and_then(Value::as_str).unwrap_or("");
        match typ {
            "session" => {
                if let Some(id) = rec.get("id").and_then(Value::as_str) {
                    history_id = id.to_string();
                }
            }
            "model_change" => {
                if let Some(m) = rec.get("modelId").and_then(Value::as_str) {
                    metadata.model = Some(m.to_string());
                }
                if let Some(p) = rec.get("provider").and_then(Value::as_str) {
                    metadata.provider = Some(p.to_string());
                }
            }
            "thinking_level_change" => {
                if let Some(l) = rec.get("thinkingLevel").and_then(Value::as_str) {
                    metadata.reasoning_effort = Some(l.to_string());
                }
            }
            "compaction" => {
                let summary = rec.get("summary").and_then(Value::as_str).unwrap_or("");
                if !summary.is_empty() {
                    let tokens_before = rec.get("tokensBefore").and_then(Value::as_u64);
                    turns.push(TestTurn {
                        role: Role::System,
                        parts: vec![Part::Compact {
                            text: summary.to_string(),
                            tokens_before,
                        }],
                    });
                }
            }
            "message" => {
                let Some(msg) = rec.get("message") else {
                    continue;
                };
                let role_str = msg.get("role").and_then(Value::as_str).unwrap_or("");
                match role_str {
                    "user" => {
                        let mut parts = Vec::new();
                        if let Some(s) = msg.get("content").and_then(Value::as_str) {
                            parts.push(Part::Text {
                                text: s.to_string(),
                                failed: None,
                            });
                        } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                            for item in arr {
                                if item.get("type").and_then(Value::as_str) == Some("text")
                                    && let Some(t) = item.get("text").and_then(Value::as_str)
                                {
                                    parts.push(Part::Text {
                                        text: t.to_string(),
                                        failed: None,
                                    });
                                }
                            }
                        }
                        turns.push(TestTurn {
                            role: Role::User,
                            parts,
                        });
                    }
                    "assistant" => {
                        if let Some(m) = msg.get("model").and_then(Value::as_str) {
                            metadata.model = Some(m.to_string());
                        }
                        if let Some(p) = msg.get("provider").and_then(Value::as_str) {
                            metadata.provider = Some(p.to_string());
                        }
                        if let Some(usage) = msg.get("usage") {
                            let used = usage
                                .get("totalTokens")
                                .and_then(Value::as_u64)
                                .unwrap_or_else(|| {
                                    usage.get("input").and_then(Value::as_u64).unwrap_or(0)
                                        + usage.get("output").and_then(Value::as_u64).unwrap_or(0)
                                        + usage
                                            .get("cacheRead")
                                            .and_then(Value::as_u64)
                                            .unwrap_or(0)
                                        + usage
                                            .get("cacheWrite")
                                            .and_then(Value::as_u64)
                                            .unwrap_or(0)
                                });
                            if used > 0 {
                                metadata.context = Some(TestContext { used, window: None });
                            }
                        }
                        let mut parts = Vec::new();
                        if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                            for item in arr {
                                match item.get("type").and_then(Value::as_str).unwrap_or("") {
                                    "thinking" => {
                                        if let Some(t) =
                                            item.get("thinking").and_then(Value::as_str)
                                        {
                                            parts.push(Part::Thinking {
                                                text: t.to_string(),
                                            });
                                        }
                                    }
                                    "text" => {
                                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                                            parts.push(Part::Text {
                                                text: t.to_string(),
                                                failed: None,
                                            });
                                        }
                                    }
                                    "toolCall" => {
                                        if let Some(id) = item.get("id").and_then(Value::as_str) {
                                            parts.push(Part::ToolCall { id: id.to_string() });
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        if parts.is_empty()
                            && msg.get("stopReason").and_then(Value::as_str) == Some("error")
                            && let Some(err) = msg.get("errorMessage").and_then(Value::as_str)
                        {
                            parts.push(Part::Text {
                                text: format!("Error: {err}"),
                                failed: Some(true),
                            });
                        }
                        if let Some(last) = turns.last_mut()
                            && last.role == Role::Assistant
                        {
                            last.parts.extend(parts);
                        } else {
                            turns.push(TestTurn {
                                role: Role::Assistant,
                                parts,
                            });
                        }
                    }
                    "toolResult" => {
                        // Tool results attach to their existing toolCall part in Pi turn rendering.
                        let _ = msg.get("toolCallId");
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    if let (Some(ctx), Some(model), Some(m_cache), Some(dir)) = (
        metadata.context.as_mut(),
        metadata.model.as_deref(),
        models,
        agent_dir,
    ) {
        ctx.window = m_cache
            .context_window(model, metadata.provider.as_deref(), dir)
            .map(|w| w as u64);
    }

    if history_id.is_empty() {
        history_id = path.to_string_lossy().to_string();
    }

    TestPage {
        history_id,
        metadata,
        turns,
    }
}

fn pi_transcript_image(path: &Path, image_ref: &str) -> Result<Option<TestImage>, ()> {
    let mut cache = PiIndexCache::new();
    let size = fs::metadata(path).map_err(|_| ())?.len();
    let records = cache.branch_records(path, size, None).map_err(|_| ())?;
    let mut parsed: Vec<Value> = records
        .iter()
        .filter_map(|r| serde_json::from_str::<Value>(r).ok())
        .collect();
    if let Some(clear_idx) = parsed.iter().rposition(|v| {
        v.get("type").and_then(Value::as_str) == Some("custom")
            && v.get("customType").and_then(Value::as_str) == Some("context_clear")
    }) {
        parsed = parsed.split_off(clear_idx + 1);
    }

    let parts: Vec<&str> = image_ref.split(':').collect();
    if parts.len() != 3 {
        return Ok(None);
    }
    let kind = parts[0];
    let target_id = parts[1];
    let Ok(target_idx) = parts[2].parse::<usize>() else {
        return Ok(None);
    };
    if target_id.contains('/') || target_id.contains("..") {
        return Ok(None);
    }

    let extract_valid_images = |arr: &[Value]| -> Vec<TestImage> {
        let mut imgs = Vec::new();
        for item in arr {
            if item.get("type").and_then(Value::as_str) != Some("image") {
                continue;
            }
            let Some(mime) = item.get("mimeType").and_then(Value::as_str) else {
                continue;
            };
            let Some(data) = item.get("data").and_then(Value::as_str) else {
                continue;
            };
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
                continue;
            };
            if is_valid_raster(mime, &bytes) {
                imgs.push(TestImage {
                    media_type: mime.to_string(),
                    bytes,
                });
            }
        }
        imgs
    };

    if kind == "pi" {
        for rec in &parsed {
            if rec.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            let Some(msg) = rec.get("message") else {
                continue;
            };
            if msg.get("role").and_then(Value::as_str) == Some("toolResult")
                && msg.get("toolCallId").and_then(Value::as_str) == Some(target_id)
                && let Some(arr) = msg.get("content").and_then(Value::as_array)
            {
                let imgs = extract_valid_images(arr);
                return Ok(imgs.into_iter().nth(target_idx));
            }
            if msg.get("role").and_then(Value::as_str) == Some("assistant")
                && let Some(arr) = msg.get("content").and_then(Value::as_array)
            {
                for item in arr {
                    if item.get("type").and_then(Value::as_str) == Some("toolResult")
                        && item.get("toolCallId").and_then(Value::as_str) == Some(target_id)
                        && let Some(nested) = item.get("content").and_then(Value::as_array)
                    {
                        let imgs = extract_valid_images(nested);
                        return Ok(imgs.into_iter().nth(target_idx));
                    }
                }
            }
        }
        return Ok(None);
    }

    if kind == "pi-prompt" {
        for rec in &parsed {
            if rec.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            if rec.get("id").and_then(Value::as_str) != Some(target_id) {
                continue;
            }
            let Some(msg) = rec.get("message") else {
                continue;
            };
            if msg.get("role").and_then(Value::as_str) != Some("user") {
                continue;
            }
            if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                let imgs = extract_valid_images(arr);
                return Ok(imgs.into_iter().nth(target_idx));
            }
        }
        return Ok(None);
    }

    Ok(None)
}

fn png_b64() -> String {
    base64::engine::general_purpose::STANDARD.encode(PNG_BYTES)
}

fn make_session(slug: &Path, root: &Path, name: &str, body: &[Value]) -> PathBuf {
    let path = slug.join(format!("{name}.jsonl"));
    let mut lines = Vec::with_capacity(body.len() + 1);
    lines.push(
        json!({
            "type": "session",
            "version": 3,
            "id": name,
            "timestamp": "2026-09-30T00:00:00.000Z",
            "cwd": root.to_string_lossy(),
        })
        .to_string(),
    );
    for entry in body {
        lines.push(entry.to_string());
    }
    fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    path
}

fn fixture_root() -> (TempDir, PathBuf, PathBuf) {
    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let store = root.join("sessions");
    let slug_name = format!(
        "--{}--",
        root.to_string_lossy().replace(['\\', '/', ':'], "-")
    );
    let slug = store.join(slug_name);
    fs::create_dir_all(&slug).unwrap();
    (dir, store, slug)
}

fn conversation() -> Vec<Value> {
    vec![
        json!({ "type": "model_change", "id": "m1", "parentId": null, "timestamp": "2026-09-30T00:00:00.000Z", "provider": "test", "modelId": "qwen-test" }),
        json!({ "type": "thinking_level_change", "id": "t1", "parentId": "m1", "timestamp": "2026-09-30T00:00:00.000Z", "thinkingLevel": "medium" }),
        json!({ "type": "message", "id": "s1", "parentId": "t1", "timestamp": "2026-09-30T00:00:01.000Z", "message": { "role": "system", "content": "instructions the chat must not show" } }),
        json!({ "type": "message", "id": "u1", "parentId": "s1", "timestamp": "2026-09-30T00:00:02.000Z", "message": { "role": "user", "content": [{ "type": "text", "text": "fix the crash" }] } }),
        json!({
            "type": "message", "id": "a1", "parentId": "u1", "timestamp": "2026-09-30T00:00:03.000Z",
            "message": {
                "role": "assistant", "model": "qwen-test", "provider": "test", "stopReason": "toolUse",
                "usage": { "input": 100, "output": 20, "cacheRead": 300, "cacheWrite": 0, "totalTokens": 420 },
                "content": [
                    { "type": "thinking", "thinking": "the null check is missing" },
                    { "type": "text", "text": "I'll add the guard." },
                    { "type": "toolCall", "id": "c1", "name": "read", "arguments": { "path": "src/app.ts" } },
                ],
            }
        }),
        json!({
            "type": "message", "id": "r1", "parentId": "a1", "timestamp": "2026-09-30T00:00:04.000Z",
            "message": { "role": "toolResult", "toolCallId": "c1", "toolName": "read", "content": [{ "type": "text", "text": "export const app = null;" }] }
        }),
        json!({
            "type": "message", "id": "a2", "parentId": "r1", "timestamp": "2026-09-30T00:00:05.000Z",
            "message": {
                "role": "assistant", "model": "qwen-test", "provider": "test", "stopReason": "stop",
                "usage": { "input": 150, "output": 30, "cacheRead": 300, "cacheWrite": 0, "totalTokens": 480 },
                "content": [{ "type": "text", "text": "Guarded. The crash came from a null export." }],
            }
        }),
    ]
}

struct MockPiProvider {
    home: String,
    bridge_agent_dir: String,
    agent: Option<PiAgentReport>,
    processes: Option<Vec<PiProcess>>,
    processes_after: RefCell<Option<Option<Vec<PiProcess>>>>,
    argvs: HashMap<u64, Vec<String>>,
    environs: HashMap<u64, Vec<String>>,
    bridge_state: RefCell<Option<PiAskBridgeState>>,
    bridge_commands: RefCell<Option<Value>>,
    on_after: Option<Box<dyn Fn()>>,
}

impl MockPiProvider {
    fn new(home: &Path, bridge_agent_dir: &Path) -> Self {
        Self {
            home: home.to_string_lossy().to_string(),
            bridge_agent_dir: bridge_agent_dir.to_string_lossy().to_string(),
            agent: None,
            processes: None,
            processes_after: RefCell::new(None),
            argvs: HashMap::new(),
            environs: HashMap::new(),
            bridge_state: RefCell::new(None),
            bridge_commands: RefCell::new(None),
            on_after: None,
        }
    }
}

impl PiProvider for MockPiProvider {
    fn home(&self) -> String {
        self.home.clone()
    }

    fn bridge_agent_dir(&self) -> String {
        self.bridge_agent_dir.clone()
    }

    fn agent_get(&self, _pane_id: &str) -> Option<PiAgentReport> {
        self.agent.clone()
    }

    fn foreground_processes(&self, _pane_id: &str) -> Option<Vec<PiProcess>> {
        self.processes.clone()
    }

    fn foreground_processes_after(&self, _pane_id: &str) -> Option<Vec<PiProcess>> {
        if let Some(cb) = &self.on_after {
            cb();
        }
        if let Some(override_val) = self.processes_after.borrow().as_ref() {
            return override_val.clone();
        }
        self.processes.clone()
    }

    fn argv_of(&self, pid: u64) -> Option<Vec<String>> {
        self.argvs.get(&pid).cloned()
    }

    fn environ_of(&self, pid: u64) -> Option<Vec<String>> {
        self.environs.get(&pid).cloned()
    }

    fn bridge_state(&self, _socket: &Path) -> Option<PiAskBridgeState> {
        self.bridge_state.borrow().clone()
    }

    fn bridge_commands(&self, _socket: &Path) -> Option<Value> {
        self.bridge_commands.borrow().clone()
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

// ============================================================================
// Group 1: Pi session store containment & unwritten sessions (11 tests)
// ============================================================================

#[test]
fn t01_accepts_session_file_inside_store() {
    let (dir, store, slug) = fixture_root();
    let path = make_session(&slug, dir.path(), "inside", &[]);
    assert_eq!(
        pi_transcript_in_store(&path, &store),
        Some(path.to_string_lossy().to_string())
    );
}

#[test]
fn t02_refuses_paths_that_leave_store() {
    let (dir, store, _slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let outside = root.join("elsewhere.jsonl");
    fs::write(&outside, "{}\n").unwrap();
    assert_eq!(pi_transcript_in_store(&outside, &store), None);
    assert_eq!(
        pi_transcript_in_store(&store.join("..").join("elsewhere.jsonl"), &store),
        None
    );
    assert_eq!(pi_transcript_in_store(&store, &store), None);
    assert_eq!(
        pi_transcript_in_store(&root.join("missing.jsonl"), &store),
        None
    );
}

#[test]
fn t03_refuses_link_out_of_store() {
    let (dir, store, slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let outside = root.join("target.jsonl");
    fs::write(&outside, "{}\n").unwrap();
    let link = slug.join("link.jsonl");
    symlink(&outside, &link).unwrap();
    assert_eq!(pi_transcript_in_store(&link, &store), None);
}

#[test]
fn t04_refuses_directory_and_non_jsonl_file() {
    let (_dir, store, slug) = fixture_root();
    fs::create_dir_all(slug.join("dir.jsonl")).unwrap();
    assert_eq!(
        pi_transcript_in_store(&slug.join("dir.jsonl"), &store),
        None
    );
    let other = slug.join("notes.txt");
    fs::write(&other, "{}\n").unwrap();
    assert_eq!(pi_transcript_in_store(&other, &store), None);
}

#[test]
fn t05_names_unwritten_session_only_when_in_store() {
    let (dir, store, slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let uw1 = unwritten_session(&slug.join("2026-10-06_fresh.jsonl"), &store).unwrap();
    assert_eq!(uw1.id, "2026-10-06_fresh");
    assert_eq!(
        uw1.path,
        slug.join("2026-10-06_fresh.jsonl").to_string_lossy()
    );

    let uw2 = unwritten_session(&store.join("new-cwd").join("fresh.jsonl"), &store).unwrap();
    assert_eq!(uw2.id, "fresh");
    assert_eq!(
        uw2.path,
        store.join("new-cwd").join("fresh.jsonl").to_string_lossy()
    );

    let written = make_session(&slug, &root, "written", &[]);
    assert_eq!(unwritten_session(&written, &store), None);
    assert_eq!(unwritten_session(&root.join("missing.jsonl"), &store), None);
    assert_eq!(
        unwritten_session(&store.join("..").join("missing.jsonl"), &store),
        None
    );
    assert_eq!(unwritten_session(&slug.join("fresh.txt"), &store), None);
    assert_eq!(unwritten_session(Path::new("fresh.jsonl"), &store), None);
    assert_eq!(
        unwritten_session(
            &root.join("no-store").join("fresh.jsonl"),
            &root.join("no-store")
        ),
        None
    );
}

#[test]
fn t06_derives_unwritten_pi_header_id_only_from_exact_production_filename() {
    let (_dir, store, slug) = fixture_root();
    let id = "12345678-1234-4123-8123-123456789abc";
    let uw = unwritten_session(
        &slug.join(format!("2026-10-12T22-06-12-992Z_{id}.jsonl")),
        &store,
    )
    .unwrap();
    assert_eq!(pi_unwritten_header_id(&uw.path).as_deref(), Some(id));
    assert_eq!(
        pi_unwritten_header_id(&slug.join(format!("{id}.jsonl")).to_string_lossy()),
        None
    );
}

#[test]
fn t07_refuses_dangling_session_link() {
    let (dir, store, slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let dangling = slug.join("dangling.jsonl");
    symlink(root.join("nowhere.jsonl"), &dangling).unwrap();
    assert_eq!(unwritten_session(&dangling, &store), None);
}

#[test]
fn t08_resolves_directories_around_unwritten_session_before_trusting() {
    let (dir, store, slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir_all(root.join("outside-dir")).unwrap();
    symlink(root.join("outside-dir"), store.join("escape")).unwrap();
    assert_eq!(
        unwritten_session(&store.join("escape").join("fresh.jsonl"), &store),
        None
    );

    symlink(root.join("nowhere-dir"), store.join("broken")).unwrap();
    assert_eq!(
        unwritten_session(&store.join("broken").join("fresh.jsonl"), &store),
        None
    );

    let alias = root.join("store-alias");
    symlink(&store, &alias).unwrap();
    let uw1 = unwritten_session(&slug.join("fresh.jsonl"), &alias).unwrap();
    assert_eq!(uw1.id, "fresh");
    assert_eq!(uw1.path, slug.join("fresh.jsonl").to_string_lossy());
    let uw2 = unwritten_session(&alias.join("fresh.jsonl"), &store).unwrap();
    assert_eq!(uw2.id, "fresh");
    assert_eq!(uw2.path, store.join("fresh.jsonl").to_string_lossy());
}

#[test]
fn t09_file_where_directory_should_be_holds_no_unwritten_session() {
    let (_dir, store, slug) = fixture_root();
    fs::write(slug.join("plain"), "").unwrap();
    assert_eq!(
        unwritten_session(&slug.join("plain").join("fresh.jsonl"), &store),
        None
    );
}

#[test]
fn t10_default_pi_session_dir_follows_pi_coding_agent_session_dir() {
    let (dir, store, _slug) = fixture_root();
    let mut env = MapEnv::default();
    env.0.insert(
        "PI_CODING_AGENT_SESSION_DIR".to_string(),
        store.to_string_lossy().to_string(),
    );
    assert_eq!(default_pi_session_dir(&env, dir.path()), store);
}

#[test]
fn t11_default_pi_session_dir_looks_under_pi_coding_agent_dir() {
    let (dir, store, _slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let mut env = MapEnv::default();
    env.0.insert(
        "PI_CODING_AGENT_DIR".to_string(),
        root.to_string_lossy().to_string(),
    );
    assert_eq!(default_pi_session_dir(&env, &root), store);
}

// ============================================================================
// Group 2: Pi transcript rendering & compaction via baseline `pi_tree` (7 tests)
// ============================================================================

#[test]
fn t12_reads_prompts_thinking_tool_results_and_recorded_settings() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(&slug, dir.path(), "readable", &conversation());
    let mut cache = PiIndexCache::new();
    let mut models = PiModelsCache::new();
    let page = read_pi_test_page(&mut cache, &path, Some(&mut models), None);
    assert_eq!(page.metadata.model.as_deref(), Some("qwen-test"));
    assert_eq!(page.metadata.reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(page.metadata.provider.as_deref(), Some("test"));
    assert_eq!(
        page.metadata.context.as_ref().map(|c| (c.used, c.window)),
        Some((480, None))
    );
    assert_eq!(page.turns.len(), 2);
    assert_eq!(page.turns[0].role, Role::User);
    assert_eq!(page.turns[1].role, Role::Assistant);
    assert!(matches!(&page.turns[0].parts[0], Part::Text { text, .. } if text == "fix the crash"));
    assert_eq!(page.turns[1].parts.len(), 4);
    assert!(!format!("{:?}", page.turns).contains("instructions the chat must not show"));
}

#[test]
fn t13_reads_window_from_agent_dir_and_answers_anew_when_dir_changes() {
    let (dir, _store, slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let dir_a = root.join("agent-a");
    let dir_b = root.join("agent-b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::write(dir_a.join("models.json"), json!({ "providers": { "lwsa": { "models": [{ "id": "qwen-test", "contextWindow": 100_000 }] } } }).to_string()).unwrap();
    fs::write(dir_b.join("models.json"), json!({ "providers": { "lwsa": { "models": [{ "id": "qwen-test", "contextWindow": 200_000 }] } } }).to_string()).unwrap();

    let path = make_session(
        &slug,
        &root,
        "two-dirs",
        &[
            json!({ "type": "message", "id": "u1", "parentId": null, "timestamp": "2026-09-30T00:00:01.000Z", "message": { "role": "user", "content": "first" } }),
            json!({ "type": "message", "id": "a1", "parentId": "u1", "timestamp": "2026-09-30T00:00:02.000Z", "message": { "role": "assistant", "model": "qwen-test", "provider": "lwsa", "usage": { "totalTokens": 50_000 }, "content": [{ "type": "text", "text": "answer" }] } }),
        ],
    );

    let mut cache = PiIndexCache::new();
    let mut models = PiModelsCache::new();
    let first = read_pi_test_page(&mut cache, &path, Some(&mut models), Some(&dir_a));
    let second = read_pi_test_page(&mut cache, &path, Some(&mut models), Some(&dir_b));
    assert_eq!(
        first.metadata.context.as_ref().map(|c| (c.used, c.window)),
        Some((50_000, Some(100_000)))
    );
    assert_eq!(
        second.metadata.context.as_ref().map(|c| (c.used, c.window)),
        Some((50_000, Some(200_000)))
    );
}

#[test]
fn t14_shows_failed_request_instead_of_prompt_with_no_answer() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "failed",
        &[
            json!({ "type": "message", "id": "u1", "parentId": null, "timestamp": "2026-09-30T00:00:02.000Z", "message": { "role": "user", "content": "hello" } }),
            json!({ "type": "message", "id": "a1", "parentId": "u1", "timestamp": "2026-09-30T00:00:03.000Z", "message": { "role": "assistant", "content": [], "stopReason": "error", "errorMessage": "401 unauthorized" } }),
        ],
    );
    let mut cache = PiIndexCache::new();
    let page = read_pi_test_page(&mut cache, &path, None, None);
    assert!(
        matches!(&page.turns[1].parts[0], Part::Text { text, failed: Some(true) } if text == "Error: 401 unauthorized")
    );
}

#[test]
fn t15_starts_fresh_history_when_pane_moves_to_another_file() {
    let (dir, _store, slug) = fixture_root();
    let p1 = make_session(&slug, dir.path(), "first", &conversation());
    let p2 = make_session(
        &slug,
        dir.path(),
        "second",
        &[
            json!({ "type": "message", "id": "u1", "parentId": null, "timestamp": "2026-09-30T00:10:00.000Z", "message": { "role": "user", "content": "new topic" } }),
        ],
    );
    let mut cache = PiIndexCache::new();
    let before = read_pi_test_page(&mut cache, &p1, None, None);
    let after = read_pi_test_page(&mut cache, &p2, None, None);
    assert_ne!(after.history_id, before.history_id);
    assert_eq!(after.turns.len(), 1);
}

#[test]
fn t16_marks_where_compact_folded_conversation_with_summary() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "compacted",
        &[
            json!({ "type": "message", "id": "u1", "parentId": null, "timestamp": "2026-09-30T00:00:01.000Z", "message": { "role": "user", "content": "the first question" } }),
            json!({ "type": "compaction", "id": "c1", "parentId": "u1", "timestamp": "2026-09-30T00:00:02.000Z", "summary": "## Session Goal\n- fold the older turns", "firstKeptEntryId": "u1", "tokensBefore": 178366 }),
            json!({ "type": "message", "id": "u2", "parentId": "c1", "timestamp": "2026-09-30T00:00:03.000Z", "message": { "role": "user", "content": "and now the next one" } }),
        ],
    );
    let mut cache = PiIndexCache::new();
    let page = read_pi_test_page(&mut cache, &path, None, None);
    assert_eq!(page.turns.len(), 3);
    assert!(
        matches!(&page.turns[1].parts[0], Part::Compact { text, tokens_before: Some(178366) } if text == "## Session Goal\n- fold the older turns")
    );
}

#[test]
fn t17_keeps_compaction_on_abandoned_tree_branch_out_of_chat() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "compacted-nav",
        &[
            json!({ "type": "message", "id": "u1", "parentId": null, "timestamp": "2026-09-30T00:00:01.000Z", "message": { "role": "user", "content": "the first question" } }),
            json!({ "type": "compaction", "id": "c1", "parentId": "u1", "timestamp": "2026-09-30T00:00:02.000Z", "summary": "the fold on the branch left behind" }),
            json!({ "type": "message", "id": "u2", "parentId": "c1", "timestamp": "2026-09-30T00:00:03.000Z", "message": { "role": "user", "content": "a turn on that branch" } }),
        ],
    );
    let mut cache = PiIndexCache::new();
    assert_eq!(
        read_pi_test_page(&mut cache, &path, None, None).turns.len(),
        3
    );
    OpenOptions::new().append(true).open(&path).unwrap().write_all(
        format!("{}\n", json!({ "type": "message", "id": "a2", "parentId": "u1", "timestamp": "2026-09-30T00:10:00.000Z", "message": { "role": "assistant", "stopReason": "stop", "content": [{ "type": "text", "text": "the answer in play" }] } })).as_bytes()
    ).unwrap();
    let page = read_pi_test_page(&mut cache, &path, None, None);
    assert_eq!(page.turns.len(), 2);
}

#[test]
fn t18_shows_nothing_for_compaction_with_empty_summary() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "compaction-empty",
        &[
            json!({ "type": "message", "id": "u1", "parentId": null, "timestamp": "2026-09-30T00:00:01.000Z", "message": { "role": "user", "content": "hello" } }),
            json!({ "type": "compaction", "id": "c1", "parentId": "u1", "timestamp": "2026-09-30T00:00:02.000Z", "summary": "", "firstKeptEntryId": "u1" }),
        ],
    );
    let mut cache = PiIndexCache::new();
    assert_eq!(
        read_pi_test_page(&mut cache, &path, None, None).turns.len(),
        1
    );
}

// ============================================================================
// Group 3: Tool result & prompt images via baseline `pi_tree` (12 tests)
// ============================================================================

fn asked() -> Value {
    json!({ "type": "message", "id": "u1", "parentId": null, "timestamp": "2026-09-30T00:00:02.000Z", "message": { "role": "user", "content": "what is in this screenshot?" } })
}

fn calling_read(id: &str) -> Value {
    json!({
        "type": "message", "id": "a1", "parentId": "u1", "timestamp": "2026-09-30T00:00:03.000Z",
        "message": { "role": "assistant", "model": "qwen-test", "provider": "test", "stopReason": "toolUse", "usage": { "input": 10, "output": 1 }, "content": [{ "type": "toolCall", "id": id, "name": "read", "arguments": { "path": "shot.png" } }] }
    })
}

fn with_image(tool_call_id: &str, extra: Vec<Value>) -> Value {
    let mut content = vec![
        json!({ "type": "text", "text": "read 1 image" }),
        json!({ "type": "image", "mimeType": "image/png", "data": png_b64() }),
    ];
    content.extend(extra);
    json!({
        "type": "message", "id": format!("r-{tool_call_id}"), "parentId": "a1", "timestamp": "2026-09-30T00:00:04.000Z",
        "message": { "role": "toolResult", "toolCallId": tool_call_id, "toolName": "read", "content": content }
    })
}

#[test]
fn t19_addresses_image_a_call_returned_and_decodes_on_request() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "image-result",
        &[asked(), calling_read("c1"), with_image("c1", vec![])],
    );
    let img = pi_transcript_image(&path, "pi:c1:0").unwrap().unwrap();
    assert_eq!(img.media_type, "image/png");
    assert_eq!(img.bytes, PNG_BYTES);
}

#[test]
fn t20_numbers_several_images_and_skips_svg() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "image-many",
        &[
            asked(),
            calling_read("c1"),
            with_image(
                "c1",
                vec![
                    json!({ "type": "image", "mimeType": "image/svg+xml", "data": "PHN2Zz4=" }),
                    json!({ "type": "image", "mimeType": "image/jpeg", "data": "/9j/4AAQSkZJRg==" }),
                ],
            ),
        ],
    );
    assert_eq!(
        pi_transcript_image(&path, "pi:c1:0")
            .unwrap()
            .unwrap()
            .media_type,
        "image/png"
    );
    assert_eq!(
        pi_transcript_image(&path, "pi:c1:1")
            .unwrap()
            .unwrap()
            .media_type,
        "image/jpeg"
    );
    assert!(pi_transcript_image(&path, "pi:c1:2").unwrap().is_none());
    assert!(pi_transcript_image(&path, "c1:0").unwrap().is_none());
    assert!(pi_transcript_image(&path, "pi:c9:0").unwrap().is_none());
}

#[test]
fn t21_finds_image_on_nested_assistant_tool_result() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "image-nested",
        &[
            asked(),
            json!({
                "type": "message", "id": "a1", "parentId": "u1", "timestamp": "2026-09-30T00:00:03.000Z",
                "message": {
                    "role": "assistant", "model": "qwen-test", "provider": "test", "stopReason": "toolUse",
                    "content": [
                        { "type": "toolCall", "id": "c1", "name": "read", "arguments": {} },
                        { "type": "toolResult", "toolCallId": "c1", "toolName": "read", "content": [{ "type": "image", "mimeType": "image/png", "data": png_b64() }] },
                    ]
                }
            }),
        ],
    );
    assert_eq!(
        pi_transcript_image(&path, "pi:c1:0")
            .unwrap()
            .unwrap()
            .bytes,
        PNG_BYTES
    );
}

#[test]
fn t22_keeps_off_branch_image_out_of_reach() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "image-off-branch",
        &[asked(), calling_read("c1"), with_image("c1", vec![])],
    );
    assert!(pi_transcript_image(&path, "pi:c1:0").unwrap().is_some());
    OpenOptions::new().append(true).open(&path).unwrap().write_all(
        format!("{}\n", json!({ "type": "message", "id": "a9", "parentId": "u1", "timestamp": "2026-09-30T00:20:00.000Z", "message": { "role": "assistant", "stopReason": "stop", "content": [{ "type": "text", "text": "another" }] } })).as_bytes()
    ).unwrap();
    assert!(pi_transcript_image(&path, "pi:c1:0").unwrap().is_none());
}

#[test]
fn t23_offers_no_image_for_missing_call_id() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(&slug, dir.path(), "claude-shaped", &[asked()]);
    assert!(pi_transcript_image(&path, "pi:c1:0").unwrap().is_none());
}

#[test]
fn t24_rejects_svg_bytes_masquerading_as_png() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "image-not-raster",
        &[
            asked(),
            calling_read("c1"),
            json!({ "type": "message", "id": "r-c1", "parentId": "a1", "timestamp": "2026-09-30T00:00:04.000Z", "message": { "role": "toolResult", "toolCallId": "c1", "toolName": "read", "content": [{ "type": "image", "mimeType": "image/png", "data": "PHN2Zz4=" }] } }),
        ],
    );
    assert!(pi_transcript_image(&path, "pi:c1:0").unwrap().is_none());
}

#[test]
fn t25_serves_first_result_answering_call() {
    let (dir, _store, slug) = fixture_root();
    let again = json!({ "type": "message", "id": "r2", "parentId": "r-c1", "timestamp": "2026-09-30T00:00:05.000Z", "message": { "role": "toolResult", "toolCallId": "c1", "toolName": "read", "content": [{ "type": "image", "mimeType": "image/gif", "data": GIF_B64 }] } });
    let path = make_session(
        &slug,
        dir.path(),
        "image-twice",
        &[asked(), calling_read("c1"), with_image("c1", vec![]), again],
    );
    assert_eq!(
        pi_transcript_image(&path, "pi:c1:0")
            .unwrap()
            .unwrap()
            .media_type,
        "image/png"
    );
}

#[test]
fn t26_puts_tool_picture_before_context_clear_out_of_reach() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "image-cleared",
        &[
            asked(),
            calling_read("c1"),
            with_image("c1", vec![]),
            json!({ "type": "custom", "customType": "context_clear", "id": "x1", "parentId": "r-c1", "timestamp": "2026-09-30T00:00:05.000Z" }),
        ],
    );
    let mut cache = PiIndexCache::new();
    assert!(
        read_pi_test_page(&mut cache, &path, None, None)
            .turns
            .is_empty()
    );
    assert!(pi_transcript_image(&path, "pi:c1:0").unwrap().is_none());
}

#[test]
fn t27_shows_prompt_pictures_by_prompt_id_and_index() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "prompt-pictures",
        &[
            json!({ "type": "message", "id": "u1", "parentId": null, "timestamp": "2026-09-30T00:00:02.000Z", "message": { "role": "user", "content": [{ "type": "image", "mimeType": "image/png", "data": png_b64() }] } }),
            json!({ "type": "message", "id": "a1", "parentId": "u1", "timestamp": "2026-09-30T00:00:03.000Z", "message": { "role": "assistant", "stopReason": "stop", "content": [{ "type": "text", "text": "a pixel" }] } }),
            json!({ "type": "message", "id": "u2", "parentId": "a1", "timestamp": "2026-09-30T00:00:04.000Z", "message": { "role": "user", "content": [
            { "type": "text", "text": "and these?" },
            { "type": "image", "mimeType": "image/svg+xml", "data": "PHN2Zz4=" },
            { "type": "image", "mimeType": "image/png", "data": "bm90IGEgcGljdHVyZQ==" },
            { "type": "image", "mimeType": "image/gif", "data": GIF_B64 },
        ] } }),
        ],
    );
    assert_eq!(
        pi_transcript_image(&path, "pi-prompt:u1:0")
            .unwrap()
            .unwrap()
            .bytes,
        PNG_BYTES
    );
    assert_eq!(
        pi_transcript_image(&path, "pi-prompt:u2:0")
            .unwrap()
            .unwrap()
            .media_type,
        "image/gif"
    );
    for bad in [
        "pi-prompt:u2:1",
        "pi-prompt:a1:0",
        "pi-prompt:u1",
        "pi-prompt:../u1:0",
    ] {
        assert!(pi_transcript_image(&path, bad).unwrap().is_none());
    }
}

#[test]
fn t28_prompt_picture_left_behind_by_tree_or_clear_is_out_of_reach() {
    let (dir, _store, slug) = fixture_root();
    let path = make_session(
        &slug,
        dir.path(),
        "prompt-pic-left",
        &[
            json!({ "type": "message", "id": "u1", "parentId": null, "timestamp": "2026-09-30T00:00:02.000Z", "message": { "role": "user", "content": [{ "type": "image", "mimeType": "image/png", "data": png_b64() }] } }),
            json!({ "type": "message", "id": "a1", "parentId": "u1", "timestamp": "2026-09-30T00:00:03.000Z", "message": { "role": "assistant", "stopReason": "stop", "content": [{ "type": "text", "text": "a pixel" }] } }),
        ],
    );
    assert!(
        pi_transcript_image(&path, "pi-prompt:u1:0")
            .unwrap()
            .is_some()
    );
    OpenOptions::new().append(true).open(&path).unwrap().write_all(
        format!("{}\n", json!({ "type": "message", "id": "u9", "parentId": null, "timestamp": "2026-09-30T00:00:04.000Z", "message": { "role": "user", "content": [{ "type": "text", "text": "start over" }] } })).as_bytes()
    ).unwrap();
    assert!(
        pi_transcript_image(&path, "pi-prompt:u1:0")
            .unwrap()
            .is_none()
    );
}

#[test]
fn t29_reads_escaped_clear_and_entry_id_as_json_parser_does() {
    let (dir, _store, slug) = fixture_root();
    let cleared = make_session(
        &slug,
        dir.path(),
        "escaped-clear",
        &[
            json!({ "type": "message", "id": "u1", "parentId": null, "timestamp": "2026-09-30T00:00:02.000Z", "message": { "role": "user", "content": [{ "type": "image", "mimeType": "image/png", "data": png_b64() }] } }),
            json!({ "type": "custom", "customType": "context_clear", "id": "x1", "parentId": "u1", "timestamp": "2026-09-30T00:00:04.000Z" }),
        ],
    );
    let text = fs::read_to_string(&cleared).unwrap().replace(
        "\"customType\":\"context_clear\"",
        "\"customType\":\"context\\u005fclear\"",
    );
    fs::write(&cleared, text).unwrap();
    assert!(
        pi_transcript_image(&cleared, "pi-prompt:u1:0")
            .unwrap()
            .is_none()
    );

    let escaped = make_session(
        &slug,
        dir.path(),
        "escaped-id",
        &[
            json!({ "type": "message", "id": "u1", "parentId": null, "timestamp": "2026-09-30T00:00:02.000Z", "message": { "role": "user", "content": [{ "type": "image", "mimeType": "image/png", "data": png_b64() }] } }),
        ],
    );
    let text2 = fs::read_to_string(&escaped)
        .unwrap()
        .replace("\"id\":\"u1\"", "\"id\":\"\\u00751\"");
    fs::write(&escaped, text2).unwrap();
    assert_eq!(
        pi_transcript_image(&escaped, "pi-prompt:u1:0")
            .unwrap()
            .unwrap()
            .bytes,
        PNG_BYTES
    );
}

#[test]
fn t30_authorized_transcript_returns_identity_and_canonical_path() {
    let (dir, store, slug) = fixture_root();
    let path = make_session(&slug, dir.path(), "auth", &[]);
    let auth = authorized_transcript(&path, &store).unwrap();
    assert_eq!(auth.path, path.to_string_lossy());
    assert!(auth.identity.contains(':'));
}

// ============================================================================
// Group 4: Pi process/profile resolution, commands, foreground bridge (14 tests)
// ============================================================================

#[test]
fn t31_reads_resumed_transcript_from_panes_pi_profile_store() {
    let (dir, _store, _slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let profile = root.join("compound-profile");
    let profile_sessions = profile.join("sessions");
    fs::create_dir_all(&profile_sessions).unwrap();
    let custom = profile_sessions.join("resumed-profile.jsonl");
    fs::write(&custom, "{\"type\":\"session\"}\n").unwrap();

    let mut provider = MockPiProvider::new(&root, &root.join("bridge-default"));
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("pi".into()),
            source: Some("herdr:pi".into()),
            kind: Some("path".into()),
            value: Some(custom.to_string_lossy().to_string()),
        }),
    });
    provider.processes = Some(vec![PiProcess {
        pid: Some(777),
        argv: Some(s(&["/usr/bin/pi"])),
        ..Default::default()
    }]);
    provider.environs.insert(
        777,
        vec![format!("PI_CODING_AGENT_DIR={}", profile.display())],
    );

    let res = pi_transcript_path(
        "pi-profile-pane",
        &root.join("bridge-default/sessions").to_string_lossy(),
        false,
        &provider,
    )
    .unwrap();
    match res {
        PiTranscriptPath::Written {
            path,
            agent_dir,
            identity,
        } => {
            assert_eq!(path, custom.to_string_lossy());
            assert_eq!(
                agent_dir.as_deref(),
                Some(profile.to_string_lossy().as_ref())
            );
            assert!(!identity.is_empty());
        }
        other => panic!("expected Written, got {other:?}"),
    }
}

#[test]
fn t32_resolves_profile_and_session_directory_overrides_from_each_panes_pi() {
    let (dir, _store, _slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    for (idx, name) in ["profile-a", "profile-b"].iter().enumerate() {
        let profile = root.join(name);
        let profile_store = profile.join("sessions");
        fs::create_dir_all(&profile_store).unwrap();
        let target = profile_store.join(format!("{name}.jsonl"));
        fs::write(&target, "{\"type\":\"session\"}\n").unwrap();

        let mut provider = MockPiProvider::new(&root, &root.join("bridge-default"));
        provider.agent = Some(PiAgentReport {
            agent: Some("pi".into()),
            agent_session: Some(AgentSessionReport {
                agent: Some("pi".into()),
                source: Some("herdr:pi".into()),
                kind: Some("path".into()),
                value: Some(target.to_string_lossy().to_string()),
            }),
        });
        let pid = 790 + idx as u64;
        let argv = if idx == 0 {
            s(&["pi.exe"])
        } else {
            s(&["bun", "/opt/pi.cjs"])
        };
        provider.processes = Some(vec![PiProcess {
            pid: Some(pid),
            argv: Some(argv),
            ..Default::default()
        }]);
        provider.environs.insert(
            pid,
            vec![format!("PI_CODING_AGENT_DIR={}", profile.display())],
        );

        let res = pi_transcript_path(
            "pane",
            &root.join("bridge-default").to_string_lossy(),
            false,
            &provider,
        )
        .unwrap();
        assert!(
            matches!(res, PiTranscriptPath::Written { ref path, ref agent_dir, .. } if path == &target.to_string_lossy() && agent_dir.as_deref() == Some(profile.to_string_lossy().as_ref()))
        );
    }

    let session_dir = root.join("direct-session-dir");
    fs::create_dir_all(&session_dir).unwrap();
    let target = session_dir.join("explicit.jsonl");
    fs::write(&target, "{\"type\":\"session\"}\n").unwrap();
    let mut provider = MockPiProvider::new(&root, &root.join("bridge-default"));
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("pi".into()),
            source: Some("herdr:pi".into()),
            kind: Some("path".into()),
            value: Some(target.to_string_lossy().to_string()),
        }),
    });
    provider.processes = Some(vec![PiProcess {
        pid: Some(792),
        argv: Some(s(&["/usr/bin/pi"])),
        ..Default::default()
    }]);
    provider.environs.insert(
        792,
        vec![format!(
            "PI_CODING_AGENT_SESSION_DIR={}",
            session_dir.display()
        )],
    );
    let res = pi_transcript_path(
        "pane",
        &root.join("bridge-default").to_string_lossy(),
        false,
        &provider,
    )
    .unwrap();
    assert!(
        matches!(res, PiTranscriptPath::Written { ref agent_dir, .. } if agent_dir.as_deref() == Some(root.join(".pi/agent").to_string_lossy().as_ref()))
    );
}

#[test]
fn t33_recognizes_pis_official_npm_bundle_entry_and_renamed_runtime_argv() {
    let (dir, _store, _slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let profile = root.join("npm-profile");
    let profile_store = profile.join("sessions");
    fs::create_dir_all(&profile_store).unwrap();
    let target = profile_store.join("npm.jsonl");
    fs::write(&target, "{\"type\":\"session\"}\n").unwrap();

    let official =
        "/home/test/.local/lib/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js";
    assert!(is_pi_process(&s(&["/usr/bin/node", official])));
    assert!(is_pi_process(&s(&["pi", "--offline"])));

    let mut provider = MockPiProvider::new(
        &root.join("bridge-home"),
        &root.join("bridge-home/.pi/agent"),
    );
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("pi".into()),
            source: Some("herdr:pi".into()),
            kind: Some("path".into()),
            value: Some(target.to_string_lossy().to_string()),
        }),
    });
    provider.processes = Some(vec![PiProcess {
        pid: Some(812),
        argv: Some(s(&["/usr/bin/pi"])),
        ..Default::default()
    }]);
    provider.environs.insert(
        812,
        vec![
            format!("USERPROFILE={}", root.display()),
            "PI_CODING_AGENT_DIR=~/npm-profile".into(),
        ],
    );

    let res = pi_transcript_path(
        "pane",
        &root
            .join("bridge-home/.pi/agent/sessions")
            .to_string_lossy(),
        false,
        &provider,
    )
    .unwrap();
    assert!(
        matches!(res, PiTranscriptPath::Written { ref agent_dir, .. } if agent_dir.as_deref() == Some(profile.to_string_lossy().as_ref()))
    );
}

#[test]
fn t34_recovers_pi_argv_and_process_home_via_provider_when_herdr_omits_argv() {
    let (dir, _store, _slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let process_home = root.join("pane-home");
    let profile = process_home.join("custom-agent");
    let profile_store = profile.join("sessions");
    fs::create_dir_all(&profile_store).unwrap();
    let target = profile_store.join("pid-profile.jsonl");
    fs::write(&target, "{\"type\":\"session\"}\n").unwrap();

    let bridge_home = root.join("bridge-home");
    let mut provider = MockPiProvider::new(&bridge_home, &bridge_home.join(".pi/agent"));
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("pi".into()),
            source: Some("herdr:pi".into()),
            kind: Some("path".into()),
            value: Some(target.to_string_lossy().to_string()),
        }),
    });
    provider.processes = Some(vec![PiProcess {
        pid: Some(999),
        name: Some("pi".into()),
        argv: None,
        cwd: Some(root.to_string_lossy().to_string()),
    }]);
    provider.argvs.insert(999, s(&["pi"]));
    provider.environs.insert(
        999,
        vec![
            format!("HOME={}", process_home.display()),
            "PI_CODING_AGENT_DIR=~/custom-agent".into(),
        ],
    );

    let res = pi_transcript_path(
        "pane",
        &bridge_home.join(".pi/agent/sessions").to_string_lossy(),
        false,
        &provider,
    )
    .unwrap();
    assert!(
        matches!(res, PiTranscriptPath::Written { ref path, ref agent_dir, .. } if path == &target.to_string_lossy() && agent_dir.as_deref() == Some(profile.to_string_lossy().as_ref()))
    );
}

#[test]
fn t35_keeps_custom_pi_profile_scoped_to_process_and_canonical_store() {
    let (dir, store, slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let profile = root.join("profile-identity");
    let profile_store = profile.join("sessions");
    fs::create_dir_all(&profile_store).unwrap();
    let target = profile_store.join("active.jsonl");
    fs::write(&target, "{\"type\":\"session\"}\n").unwrap();

    let default_session = make_session(&slug, &root, "default-profile", &[]);
    let mut provider = MockPiProvider::new(&root, &root.join(".pi/agent"));
    provider.processes = Some(vec![PiProcess {
        pid: Some(781),
        argv: Some(s(&["pi"])),
        ..Default::default()
    }]);

    // Unreadable env falls back to default store with agent_dir = None when store != bridge_agent_dir/sessions.
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("pi".into()),
            source: Some("herdr:pi".into()),
            kind: Some("path".into()),
            value: Some(default_session.to_string_lossy().to_string()),
        }),
    });
    let r = pi_transcript_path("pane", &store.to_string_lossy(), false, &provider).unwrap();
    assert!(matches!(
        r,
        PiTranscriptPath::Written {
            agent_dir: None,
            ..
        }
    ));

    // OMP agent session is rejected by Pi store.
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("omp".into()),
            source: Some("herdr:omp".into()),
            kind: Some("path".into()),
            value: Some(target.to_string_lossy().to_string()),
        }),
    });
    assert!(pi_transcript_path("pane", &store.to_string_lossy(), false, &provider).is_none());

    // Two Pi processes with different stores -> rejected.
    let other_profile = root.join("other-profile");
    fs::create_dir_all(other_profile.join("sessions")).unwrap();
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("pi".into()),
            source: Some("herdr:pi".into()),
            kind: Some("path".into()),
            value: Some(target.to_string_lossy().to_string()),
        }),
    });
    provider.processes = Some(vec![
        PiProcess {
            pid: Some(781),
            argv: Some(s(&["pi"])),
            ..Default::default()
        },
        PiProcess {
            pid: Some(783),
            argv: Some(s(&["pi"])),
            ..Default::default()
        },
    ]);
    provider.environs.insert(
        781,
        vec![format!("PI_CODING_AGENT_DIR={}", profile.display())],
    );
    provider.environs.insert(
        783,
        vec![format!("PI_CODING_AGENT_DIR={}", other_profile.display())],
    );
    assert!(pi_transcript_path("pane", &store.to_string_lossy(), false, &provider).is_none());

    // Shared PI_CODING_AGENT_SESSION_DIR but two different PI_CODING_AGENT_DIR -> accepted with agent_dir: None.
    provider.environs.insert(
        781,
        vec![
            format!("PI_CODING_AGENT_SESSION_DIR={}", profile_store.display()),
            format!("PI_CODING_AGENT_DIR={}", profile.display()),
        ],
    );
    provider.environs.insert(
        783,
        vec![
            format!("PI_CODING_AGENT_SESSION_DIR={}", profile_store.display()),
            format!("PI_CODING_AGENT_DIR={}", other_profile.display()),
        ],
    );
    assert!(matches!(
        pi_transcript_path("pane", &store.to_string_lossy(), false, &provider),
        Some(PiTranscriptPath::Written {
            agent_dir: None,
            ..
        })
    ));

    // file:// URL for PI_CODING_AGENT_DIR works.
    provider.processes = Some(vec![PiProcess {
        pid: Some(781),
        argv: Some(s(&["pi"])),
        ..Default::default()
    }]);
    provider.environs.insert(
        781,
        vec![format!("PI_CODING_AGENT_DIR=file://{}", profile.display())],
    );
    assert!(
        matches!(pi_transcript_path("pane", &store.to_string_lossy(), false, &provider), Some(PiTranscriptPath::Written { agent_dir: Some(ref d), .. }) if d == &profile.to_string_lossy())
    );
}

#[test]
fn t36_keeps_fresh_unmessaged_session_inside_custom_profile() {
    let (dir, _store, _slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let profile = root.join("fresh-profile");
    let profile_store = profile.join("sessions");
    fs::create_dir_all(&profile_store).unwrap();
    let reported = profile_store.join("--fresh-project--").join("fresh.jsonl");

    let mut provider = MockPiProvider::new(&root, &root.join("bridge-default"));
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("pi".into()),
            source: Some("herdr:pi".into()),
            kind: Some("path".into()),
            value: Some(reported.to_string_lossy().to_string()),
        }),
    });
    provider.processes = Some(vec![PiProcess {
        pid: Some(799),
        argv: Some(s(&["/usr/bin/pi"])),
        ..Default::default()
    }]);
    provider.environs.insert(
        799,
        vec![format!("PI_CODING_AGENT_DIR={}", profile.display())],
    );

    let res = pi_transcript_path(
        "fresh-pi-pane",
        &root.join("bridge-default/sessions").to_string_lossy(),
        false,
        &provider,
    )
    .unwrap();
    match res {
        PiTranscriptPath::Unwritten { unwritten: uw } => {
            assert_eq!(uw.id, "fresh");
            assert_eq!(uw.path, reported.to_string_lossy());
        }
        other => panic!("expected Unwritten, got {other:?}"),
    }
}

#[test]
fn t37_does_not_fall_back_to_bridge_default_when_pane_names_custom_profile() {
    let (dir, _store, _slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let default_store = root.join("stale-default/sessions");
    fs::create_dir_all(&default_store).unwrap();
    let stale = default_store.join("stale.jsonl");
    fs::write(&stale, "{\"type\":\"session\"}\n").unwrap();

    let mut provider = MockPiProvider::new(&root, &root.join("stale-default"));
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("pi".into()),
            source: Some("herdr:pi".into()),
            kind: Some("path".into()),
            value: Some(stale.to_string_lossy().to_string()),
        }),
    });
    provider.processes = Some(vec![PiProcess {
        pid: Some(800),
        argv: Some(s(&["/usr/bin/pi"])),
        ..Default::default()
    }]);
    provider.environs.insert(
        800,
        vec![format!(
            "PI_CODING_AGENT_DIR={}",
            root.join("different-profile").display()
        )],
    );

    assert!(
        pi_transcript_path("pane", &default_store.to_string_lossy(), false, &provider).is_none()
    );
}

#[test]
fn t38_keeps_native_default_store_reports_when_process_argv_unavailable() {
    let (dir, store, slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let target = make_session(&slug, &root, "unverified-process", &[]);
    let custom_store = root.join("unverified-profile/sessions");
    fs::create_dir_all(&custom_store).unwrap();
    let custom_target = custom_store.join("custom.jsonl");
    fs::write(&custom_target, "{\"type\":\"session\"}\n").unwrap();

    let mut provider = MockPiProvider::new(&root, &root.join(".pi/agent"));
    provider.processes = Some(vec![PiProcess {
        pid: Some(802),
        name: Some("pi".into()),
        argv: None,
        cwd: None,
    }]);
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("pi".into()),
            source: Some("herdr:pi".into()),
            kind: Some("path".into()),
            value: Some(target.to_string_lossy().to_string()),
        }),
    });
    assert!(matches!(
        pi_transcript_path("pane", &store.to_string_lossy(), false, &provider),
        Some(PiTranscriptPath::Written {
            agent_dir: None,
            ..
        })
    ));

    provider
        .agent
        .as_mut()
        .unwrap()
        .agent_session
        .as_mut()
        .unwrap()
        .value = Some(custom_target.to_string_lossy().to_string());
    assert!(pi_transcript_path("pane", &store.to_string_lossy(), false, &provider).is_none());

    // When bridge_agent_dir/sessions == store, agent_dir is populated.
    let mut p2 = MockPiProvider::new(&root, &root);
    p2.processes = Some(vec![]);
    p2.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("pi".into()),
            source: Some("herdr:pi".into()),
            kind: Some("path".into()),
            value: Some(target.to_string_lossy().to_string()),
        }),
    });
    assert!(
        matches!(pi_transcript_path("pane", &store.to_string_lossy(), false, &p2), Some(PiTranscriptPath::Written { agent_dir: Some(ref d), .. }) if d == &root.to_string_lossy())
    );
    let _ = pi_agent_dir(None, &root);
}

#[test]
fn t39_rejects_pi_session_dir_cli_overrides_it_cannot_verify() {
    let (dir, store, slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let target = make_session(&slug, &root, "cli-session-dir", &[]);

    let mut provider = MockPiProvider::new(&root, &root.join(".pi/agent"));
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: Some(AgentSessionReport {
            agent: Some("pi".into()),
            source: Some("herdr:pi".into()),
            kind: Some("path".into()),
            value: Some(target.to_string_lossy().to_string()),
        }),
    });
    provider.processes = Some(vec![PiProcess {
        pid: Some(801),
        argv: Some(s(&[
            "/usr/bin/pi",
            "--session-dir",
            &root.join("other").to_string_lossy(),
        ])),
        ..Default::default()
    }]);
    provider.environs.insert(801, vec![]);

    assert!(pi_transcript_path("pane", &store.to_string_lossy(), false, &provider).is_none());
}

#[test]
fn t40_offers_extension_commands_and_filters_builtins_and_invalid_names() {
    let dir = TempDir::new().unwrap();
    let profile = dir.path();
    let sockets = profile.join("herdr-web-ui-ask");
    fs::create_dir_all(&sockets).unwrap();
    fs::set_permissions(&sockets, fs::Permissions::from_mode(0o700)).unwrap();
    let sock_path = sockets.join("840.sock");
    let _listener = UnixListener::bind(&sock_path).unwrap();

    let mut provider = MockPiProvider::new(profile, profile);
    provider.processes = Some(vec![PiProcess {
        pid: Some(840),
        argv: Some(s(&["/usr/bin/pi"])),
        ..Default::default()
    }]);
    provider.environs.insert(
        840,
        vec![format!("PI_CODING_AGENT_DIR={}", profile.display())],
    );
    *provider.bridge_commands.borrow_mut() = Some(json!({
        "version": 1,
        "pid": 840,
        "commands": [
            { "name": "team", "description": "Start specialist agents", "scope": "user", "origin": "top-level" },
            { "name": "ponytail", "scope": "user", "origin": "package" },
            { "name": "deploy", "description": "Deploy", "scope": "project", "origin": "top-level" },
            { "name": "model", "scope": "user", "origin": "top-level" },
            { "name": "model:2", "scope": "user", "origin": "top-level" },
            { "name": "", "scope": "user", "origin": "top-level" },
            { "name": "two words", "scope": "user", "origin": "top-level" },
        ]
    }));

    let cmds = pi_extension_commands("pane", &provider).unwrap();
    assert_eq!(cmds.len(), 4);
    assert_eq!(
        (cmds[0].name.as_str(), cmds[0].source),
        ("team", CommandSource::User)
    );
    assert_eq!(
        (cmds[1].name.as_str(), cmds[1].source),
        ("ponytail", CommandSource::Plugin)
    );
    assert_eq!(
        (cmds[2].name.as_str(), cmds[2].source),
        ("deploy", CommandSource::Project)
    );
    assert_eq!(
        (cmds[3].name.as_str(), cmds[3].source),
        ("model:2", CommandSource::User)
    );

    // Pi left the foreground while extension answered -> None.
    *provider.processes_after.borrow_mut() = Some(Some(vec![PiProcess {
        pid: Some(843),
        argv: Some(s(&["bash"])),
        ..Default::default()
    }]));
    assert!(pi_extension_commands("pane", &provider).is_none());

    // Wrong PID in reply -> None.
    *provider.processes_after.borrow_mut() = None;
    *provider.bridge_commands.borrow_mut() =
        Some(json!({ "version": 1, "pid": 841, "commands": [] }));
    assert!(pi_extension_commands("pane", &provider).is_none());

    // Empty commands list -> Some([]).
    *provider.bridge_commands.borrow_mut() =
        Some(json!({ "version": 1, "pid": 840, "commands": [] }));
    assert_eq!(pi_extension_commands("pane", &provider).unwrap().len(), 0);
}

#[test]
fn t41_finds_panes_one_foreground_pi_and_extension_socket_and_checks_still() {
    let dir = TempDir::new().unwrap();
    let profile = dir.path();
    let sockets = profile.join("herdr-web-ui-ask");
    fs::create_dir_all(&sockets).unwrap();
    fs::set_permissions(&sockets, fs::Permissions::from_mode(0o700)).unwrap();
    let sock_path = sockets.join("850.sock");
    let _listener = UnixListener::bind(&sock_path).unwrap();

    let pi = PiProcess {
        pid: Some(850),
        argv: Some(s(&["/usr/bin/pi"])),
        ..Default::default()
    };
    let mut provider = MockPiProvider::new(profile, profile);
    provider.processes = Some(vec![pi.clone()]);
    provider.environs.insert(
        850,
        vec![format!("PI_CODING_AGENT_DIR={}", profile.display())],
    );

    let found = pi_foreground_bridge("pane", &provider).unwrap();
    assert_eq!(found.pid, 850);
    assert_eq!(found.socket, sock_path.to_string_lossy());
    assert!(found.still("pane", &provider));

    // Replaced by another Pi -> still() == false.
    *provider.processes_after.borrow_mut() = Some(Some(vec![PiProcess {
        pid: Some(851),
        argv: Some(s(&["/usr/bin/pi"])),
        ..Default::default()
    }]));
    assert!(!found.still("pane", &provider));

    // Two Pis in front -> None.
    provider.processes = Some(vec![
        pi,
        PiProcess {
            pid: Some(851),
            argv: Some(s(&["/usr/bin/pi"])),
            ..Default::default()
        },
    ]);
    assert!(pi_foreground_bridge("pane", &provider).is_none());
}

#[test]
fn t42_names_agent_directory_of_panes_pi_whatever_its_session_store() {
    let (dir, _store, _slug) = fixture_root();
    let root = fs::canonicalize(dir.path()).unwrap();
    let profile = root.join("custom-pi-profile");
    let bridge_dir = root.join(".pi/agent");

    for argv in [
        s(&["/usr/bin/pi", "--session-dir", "/elsewhere"]),
        s(&["/usr/bin/pi", "--session-dir=/elsewhere"]),
        s(&["/usr/bin/pi"]),
    ] {
        let mut provider = MockPiProvider::new(&root, &bridge_dir);
        provider.processes = Some(vec![PiProcess {
            pid: Some(901),
            argv: Some(argv),
            ..Default::default()
        }]);
        provider.environs.insert(
            901,
            vec![format!("PI_CODING_AGENT_DIR={}", profile.display())],
        );
        let found = pi_pane_agent_dirs("pane", &provider);
        assert_eq!(found.pids, Some(vec![901]));
        assert!(
            found
                .agent_dirs
                .contains(&profile.to_string_lossy().to_string())
        );
        assert!(
            found
                .agent_dirs
                .contains(&bridge_dir.to_string_lossy().to_string())
        );
    }
}

#[test]
fn t43_reads_session_from_web_ui_extension_when_herdr_reports_none() {
    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let profile = root.join("core-profile");
    let sessions = profile.join("sessions/--core-project--");
    fs::create_dir_all(&sessions).unwrap();
    let written =
        sessions.join("2026-11-05T09-00-00-000Z_0b0e7f1c-3c62-4a51-9b5e-5d1f2a3b4c5d.jsonl");
    fs::write(&written, "{\"type\":\"session\"}\n").unwrap();

    let sockets = profile.join("herdr-web-ui-ask");
    fs::create_dir_all(&sockets).unwrap();
    fs::set_permissions(&sockets, fs::Permissions::from_mode(0o700)).unwrap();
    let _listener = UnixListener::bind(sockets.join("830.sock")).unwrap();

    let mut provider = MockPiProvider::new(&root, &root.join(".pi/agent"));
    provider.agent = Some(PiAgentReport {
        agent: Some("pi".into()),
        agent_session: None,
    });
    provider.processes = Some(vec![PiProcess {
        pid: Some(830),
        argv: Some(s(&["/usr/bin/pi"])),
        ..Default::default()
    }]);
    provider.environs.insert(
        830,
        vec![format!("PI_CODING_AGENT_DIR={}", profile.display())],
    );
    *provider.bridge_state.borrow_mut() = Some(PiAskBridgeState {
        version: 1,
        pid: 830,
        session_file: Some(written.to_string_lossy().to_string()),
        flows: vec![],
        open_calls: Some(vec![]),
    });

    let res = pi_transcript_path(
        "core-pane",
        &root.join(".pi/agent/sessions").to_string_lossy(),
        false,
        &provider,
    )
    .unwrap();
    assert!(
        matches!(res, PiTranscriptPath::Written { ref path, ref agent_dir, .. } if path == &written.to_string_lossy() && agent_dir.as_deref() == Some(profile.to_string_lossy().as_ref()))
    );

    // Unwritten fresh session via extension.
    let fresh =
        sessions.join("2026-11-05T09-01-00-000Z_1b0e7f1c-3c62-4a51-9b5e-5d1f2a3b4c5d.jsonl");
    provider
        .bridge_state
        .borrow_mut()
        .as_mut()
        .unwrap()
        .session_file = Some(fresh.to_string_lossy().to_string());
    assert!(matches!(
        pi_transcript_path(
            "core-pane",
            &root.join(".pi/agent/sessions").to_string_lossy(),
            false,
            &provider
        ),
        Some(PiTranscriptPath::Unwritten { .. })
    ));

    // Outside store -> None.
    let outside = root.join("outside-store.jsonl");
    fs::write(&outside, "{}\n").unwrap();
    provider
        .bridge_state
        .borrow_mut()
        .as_mut()
        .unwrap()
        .session_file = Some(outside.to_string_lossy().to_string());
    assert!(
        pi_transcript_path(
            "core-pane",
            &root.join(".pi/agent/sessions").to_string_lossy(),
            false,
            &provider
        )
        .is_none()
    );

    // Wrong PID -> None.
    provider.bridge_state.borrow_mut().as_mut().unwrap().pid = 831;
    provider
        .bridge_state
        .borrow_mut()
        .as_mut()
        .unwrap()
        .session_file = Some(written.to_string_lossy().to_string());
    assert!(
        pi_transcript_path(
            "core-pane",
            &root.join(".pi/agent/sessions").to_string_lossy(),
            false,
            &provider
        )
        .is_none()
    );
}

#[test]
fn t44_reads_pi_in_gentle_shell_pane_from_fixture_4198() {
    let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/herdr-0.9.5-gentle-shell-pane.json");
    let recorded: Value =
        serde_json::from_str(&fs::read_to_string(&fixture_path).unwrap()).unwrap();
    let agent_val = &recorded["agent.get"]["agent"];
    let fg = recorded["pane.process_info"]["process_info"]["foreground_processes"]
        .as_array()
        .unwrap();
    let pid = fg[0]["pid"].as_u64().unwrap();
    let argv: Vec<String> = fg[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(ToString::to_string))
        .collect();

    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let profile = root.join("gentle-shell-home");
    let sessions = profile.join("sessions/--home-user-project--");
    fs::create_dir_all(&sessions).unwrap();
    let written =
        sessions.join("2026-11-17T14-06-52-131Z_01a1e9d4-fce1-73a2-82b6-11a1ac60faa8.jsonl");
    fs::write(&written, "{\"type\":\"session\"}\n").unwrap();

    let sockets = profile.join("herdr-web-ui-ask");
    fs::create_dir_all(&sockets).unwrap();
    fs::set_permissions(&sockets, fs::Permissions::from_mode(0o700)).unwrap();
    let _listener = UnixListener::bind(sockets.join(format!("{pid}.sock"))).unwrap();

    let mut provider = MockPiProvider::new(&root, &root.join(".pi/agent"));
    provider.agent = Some(PiAgentReport {
        agent: agent_val["agent"].as_str().map(ToString::to_string),
        agent_session: None,
    });
    provider.processes = Some(vec![PiProcess {
        pid: Some(pid),
        argv: Some(argv),
        ..Default::default()
    }]);
    provider.environs.insert(
        pid,
        vec![format!("PI_CODING_AGENT_DIR={}", profile.display())],
    );
    *provider.bridge_state.borrow_mut() = Some(PiAskBridgeState {
        version: 1,
        pid,
        session_file: Some(written.to_string_lossy().to_string()),
        flows: vec![],
        open_calls: Some(vec![]),
    });

    let pane_id = agent_val["pane_id"].as_str().unwrap();
    let res = pi_transcript_path(
        pane_id,
        &root.join(".pi/agent/sessions").to_string_lossy(),
        false,
        &provider,
    )
    .unwrap();
    assert!(
        matches!(res, PiTranscriptPath::Written { ref path, ref agent_dir, .. } if path == &written.to_string_lossy() && agent_dir.as_deref() == Some(profile.to_string_lossy().as_ref()))
    );

    // Non-Pi process in front -> None.
    provider.processes = Some(vec![PiProcess {
        pid: Some(pid),
        argv: Some(s(&["node", "/home/user/server.js"])),
        ..Default::default()
    }]);
    assert!(
        pi_transcript_path(
            pane_id,
            &root.join(".pi/agent/sessions").to_string_lossy(),
            false,
            &provider
        )
        .is_none()
    );
}
