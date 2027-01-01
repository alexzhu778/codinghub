#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use indexmap::IndexMap;
use ovis_conversation_and_ledgers::agent_task_lines::{
    NonPiTaskAgent, START_SLACK_MS, SessionTasks, agy_tasks, read_task_line, task_count,
};
use ovis_conversation_and_ledgers::agy_task_ledger::{AgyTaskState, read_agy_task};
use ovis_conversation_and_ledgers::claude_question::{
    HeldQuestion, held_question_answer, shows_held_question,
};
use ovis_conversation_and_ledgers::codex_images::{
    DataUrlPictureScan, InlinePictureScan, TranscriptSegment, base64_size, codex_image_parts,
    codex_output_picture, codex_transcript_image, image_type, inline_image_type, omp_blob_digest,
    omp_blob_picture,
};
use ovis_conversation_and_ledgers::codex_queue::{
    QueueFront, QueuedQuestion, codex_queued_prompt, queued_question_count,
};
use ovis_conversation_and_ledgers::conversation_shared::{
    ConversationPage, ConversationReadPending, ConversationUnavailable, FileIdValue, FileIdentity,
    PaginateTurnsOptions, check_bound_file, copilot_recoverable, paginate_turns, read_bound,
    unavailable_reason,
};
use ovis_conversation_and_ledgers::held_open::{
    Held, HeldKind, held_open_platform, open_held_directory,
};
use ovis_conversation_and_ledgers::pending_requests::{
    EntryState, PendingInputErrorCode, PendingRequestBook,
};
use ovis_conversation_and_ledgers::protocol::{
    ConversationMetadata, ConversationTurn, InteractivePrompt, ListOnlyAgent, PromptAnswer,
};
use ovis_conversation_and_ledgers::recorded_task_ledger::{
    RecordedTaskState, grok_snapshot, read_recorded_task, recorded_rows,
};
use ovis_conversation_and_ledgers::transcript_store::{
    authorized_transcript, flag_values, is_path_inside, lru_set, unwritten_session,
};
use serde_json::{Value, json};

struct State {
    agy: AgyTaskState,
    recorded: RecordedTaskState,
    session: SessionTasks,
    pending: PendingRequestBook<i64, String>,
}

impl State {
    fn new() -> Self {
        Self {
            agy: AgyTaskState::default(),
            recorded: RecordedTaskState::default(),
            session: SessionTasks::default(),
            pending: PendingRequestBook::with_options(|&v| v % 2 == 1, 4),
        }
    }
}

fn parse_file_id_value(v: &Value) -> FileIdValue {
    let kind = v.get("kind").and_then(Value::as_str).unwrap_or("unsigned");
    match kind {
        "signed" => FileIdValue::Signed(
            v.get("value")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0),
        ),
        "float" => FileIdValue::Float(v.get("value").and_then(Value::as_f64).unwrap_or(0.0)),
        _ => FileIdValue::Unsigned(
            v.get("value")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0),
        ),
    }
}

fn parse_file_identity(v: &Value) -> FileIdentity {
    FileIdentity::new(
        parse_file_id_value(v.get("dev").unwrap_or(&Value::Null)),
        parse_file_id_value(v.get("ino").unwrap_or(&Value::Null)),
    )
}

fn handle(state: &mut State, req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "reset" => {
            *state = State::new();
            let limit = req
                .get("pending_limit")
                .and_then(Value::as_u64)
                .map_or(4, |n| n as usize);
            state.pending = PendingRequestBook::with_options(|&v| v % 2 == 1, limit);
            json!({ "ok": true })
        }

        // 1. conversation_shared
        "conv_copilot_recoverable" => {
            let diag = req.get("diagnostic").and_then(Value::as_str);
            json!({ "res": copilot_recoverable(diag) })
        }
        "conv_unavailable_reason" => {
            let reason = req.get("reason").and_then(Value::as_str).unwrap_or("");
            let diag = req
                .get("diagnostic")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let err = ConversationUnavailable::new(reason, None, diag, None);
            json!({ "res": unavailable_reason(&err) })
        }
        "conv_check_bound_file" => {
            let path = PathBuf::from(req.get("path").and_then(Value::as_str).unwrap_or(""));
            let auth = parse_file_identity(req.get("authorized").unwrap_or(&Value::Null));
            let opened = parse_file_identity(req.get("opened").unwrap_or(&Value::Null));
            let res = match read_bound(&[(path.clone(), auth)], || check_bound_file(&path, opened))
            {
                Ok(()) => "open",
                Err(ConversationReadPending) => "refused",
            };
            json!({ "res": res })
        }
        "conv_paginate" => {
            let turns: Vec<ConversationTurn> = req
                .get("turns")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let history = req.get("history").and_then(Value::as_str).unwrap_or("h");
            let page: ConversationPage = req
                .get("page")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let default_window = req
                .get("defaultWindow")
                .and_then(Value::as_u64)
                .map_or(50, |n| n as usize);
            let supports_prompts = req
                .get("supportsPrompts")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match paginate_turns(PaginateTurnsOptions {
                source: "codex-transcript".into(),
                turns: &turns,
                history,
                metadata: ConversationMetadata::default(),
                text_digest: "d",
                page,
                default_window,
                supports_prompts,
            }) {
                Ok(conv) => json!({
                    "ok": true,
                    "turns": conv.turns,
                    "cursor": conv.cursor,
                    "history_id": conv.history_id,
                }),
                Err(_) => json!({ "ok": false, "error": "history_changed" }),
            }
        }

        // 2. held_open
        "held_open_platform" => {
            let platform = req.get("platform").and_then(Value::as_str).unwrap_or("");
            json!({ "res": held_open_platform(platform) })
        }
        "held_open_check" => {
            let dir = PathBuf::from(req.get("dir").and_then(Value::as_str).unwrap_or(""));
            let entry = req.get("entry").and_then(Value::as_str).unwrap_or("");
            let as_kind = match req.get("as").and_then(Value::as_str) {
                Some("directory") => HeldKind::Directory,
                _ => HeldKind::File,
            };
            let check_path =
                PathBuf::from(req.get("checkPath").and_then(Value::as_str).unwrap_or(""));
            let Ok(held_dir) = open_held_directory(&dir) else {
                return json!({ "openedDir": false });
            };
            let is_at = held_dir.is_at(&check_path);
            let Ok(child) = held_dir.open(entry, as_kind) else {
                return json!({ "openedDir": true, "isAt": is_at, "openedChild": false });
            };
            let stat = child.stat().ok();
            let mut content = None;
            if let Some(ref st) = stat
                && st.file
            {
                let mut buf = vec![0u8; st.size as usize];
                if let Ok(n) = child.read_at(&mut buf, 0) {
                    buf.truncate(n);
                    content = Some(String::from_utf8_lossy(&buf).to_string());
                }
            }
            json!({
                "openedDir": true,
                "isAt": is_at,
                "openedChild": true,
                "file": stat.as_ref().map(|s| s.file),
                "size": stat.as_ref().map(|s| s.size),
                "content": content,
            })
        }

        // 3. transcript_store
        "store_is_path_inside" => {
            let root = PathBuf::from(req.get("root").and_then(Value::as_str).unwrap_or(""));
            let path = PathBuf::from(req.get("path").and_then(Value::as_str).unwrap_or(""));
            let allow_equal = req
                .get("allowEqual")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            json!({ "res": is_path_inside(&root, &path, allow_equal) })
        }
        "store_flag_values" => {
            let argv: Vec<String> = req
                .get("argv")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let name = req.get("name").and_then(Value::as_str).unwrap_or("");
            json!({ "res": flag_values(&argv, name) })
        }
        "store_lru_seq" => {
            let max = req.get("max").and_then(Value::as_u64).unwrap_or(0) as usize;
            let pairs: Vec<(String, i64)> = req
                .get("pairs")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let mut map: IndexMap<String, i64> = IndexMap::new();
            for (k, v) in pairs {
                lru_set(&mut map, k, v, max);
            }
            let out: Vec<(String, i64)> = map.into_iter().collect();
            json!({ "res": out })
        }
        "store_authorized_and_unwritten" => {
            let path = PathBuf::from(req.get("path").and_then(Value::as_str).unwrap_or(""));
            let session_dir =
                PathBuf::from(req.get("sessionDir").and_then(Value::as_str).unwrap_or(""));
            let auth = authorized_transcript(&path, &session_dir).map(|a| {
                json!({
                    "path": a.path.to_string_lossy(),
                    "root": a.root.to_string_lossy(),
                    "identity": a.identity,
                })
            });
            let unwritten = unwritten_session(&path, &session_dir).map(|u| {
                json!({
                    "id": u.id,
                    "path": u.path.to_string_lossy(),
                })
            });
            json!({ "auth": auth, "unwritten": unwritten })
        }

        // 4. codex_images
        "img_checks" => {
            let declared = req.get("declared").and_then(Value::as_str);
            let data = req.get("data").and_then(Value::as_str);
            let bytes = req
                .get("bytesB64")
                .and_then(Value::as_str)
                .and_then(|s| STANDARD.decode(s).ok())
                .unwrap_or_default();
            let pieces: Vec<String> = req
                .get("pieces")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let url_pieces: Vec<String> = req
                .get("urlPieces")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();

            let mut inline_scan = InlinePictureScan::new();
            for p in &pieces {
                inline_scan.push(p);
            }
            let mut url_scan = DataUrlPictureScan::new();
            for p in &url_pieces {
                url_scan.push(p);
            }

            let entry = req.get("entry").unwrap_or(&Value::Null);
            let out_pic_input = req.get("outputPic").unwrap_or(&Value::Null);

            json!({
                "base64Size": data.map(base64_size),
                "imageType": image_type(&bytes),
                "inlineImageType": inline_image_type(declared, data),
                "inlineScan": inline_scan.media_type(declared),
                "urlScan": url_scan.media_type(),
                "ompDigest": omp_blob_digest(declared, data),
                "outputPicture": codex_output_picture(out_pic_input),
                "imageParts": codex_image_parts(entry),
            })
        }
        "img_files" => {
            let rollout = PathBuf::from(req.get("rollout").and_then(Value::as_str).unwrap_or(""));
            let end = req.get("end").and_then(Value::as_u64).unwrap_or(0);
            let ref_id = req.get("ref").and_then(Value::as_str).unwrap_or("");
            let cwd = PathBuf::from(req.get("cwd").and_then(Value::as_str).unwrap_or(""));
            let blobs = PathBuf::from(req.get("blobs").and_then(Value::as_str).unwrap_or(""));
            let blob_declared = req.get("blobDeclared").and_then(Value::as_str);
            let blob_data = req.get("blobData").and_then(Value::as_str);

            let t_img = codex_transcript_image(
                &[TranscriptSegment {
                    path: rollout,
                    end,
                    identity: None,
                }],
                ref_id,
                &cwd,
            )
            .map(|r| json!({ "mediaType": r.media_type, "b64": STANDARD.encode(&r.bytes) }));

            let b_img = omp_blob_picture(&blobs, blob_declared, blob_data, None)
                .map(|r| json!({ "mediaType": r.media_type, "b64": STANDARD.encode(&r.bytes) }));

            json!({ "transcriptImage": t_img, "blobImage": b_img })
        }

        // 5. agy_task_ledger
        "agy_step" => {
            let res = req
                .get("entry")
                .and_then(Value::as_object)
                .and_then(|obj| read_agy_task(&mut state.agy, obj));
            let active: Vec<String> = state.agy.tasks.keys().cloned().collect();
            json!({ "res": res, "active": active })
        }

        // 6. recorded_task_ledger
        "recorded_line" => {
            let agent = match req.get("agent").and_then(Value::as_str) {
                Some("muse") => ListOnlyAgent::Muse,
                _ => ListOnlyAgent::Kimi,
            };
            let line = req.get("line").and_then(Value::as_str).unwrap_or("");
            read_recorded_task(agent, &mut state.recorded, line);
            let since = req.get("since").and_then(Value::as_i64).unwrap_or(0);
            let now = req.get("now").and_then(Value::as_i64).unwrap_or(0);
            json!({ "rows": recorded_rows(&state.recorded, since, now) })
        }
        "recorded_grok_snapshot" => {
            let tasks = req
                .get("tasks")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            grok_snapshot(&mut state.recorded, &tasks);
            let since = req.get("since").and_then(Value::as_i64).unwrap_or(0);
            let now = req.get("now").and_then(Value::as_i64).unwrap_or(0);
            json!({ "rows": recorded_rows(&state.recorded, since, now) })
        }

        // 7. agent_task_lines
        "agent_line" => {
            let agent = match req.get("agent").and_then(Value::as_str) {
                Some("grok") => NonPiTaskAgent::Grok,
                Some("kimi") => NonPiTaskAgent::Kimi,
                Some("muse") => NonPiTaskAgent::Muse,
                _ => NonPiTaskAgent::Agy,
            };
            let line = req.get("line").and_then(Value::as_str).unwrap_or("");
            read_task_line(agent, &mut state.session, line);
            let started = req.get("started").and_then(Value::as_i64);
            let now = req.get("now").and_then(Value::as_i64).unwrap_or(0);
            let slack = req
                .get("slack")
                .and_then(Value::as_i64)
                .unwrap_or(START_SLACK_MS);
            json!({
                "agyTasks": agy_tasks(&state.session, started, now, slack),
                "count": task_count(&state.session, started, now, slack),
            })
        }

        // 8. codex_queue
        "codex_queue" => {
            let screen = req.get("screen").and_then(Value::as_str).unwrap_or("");
            let unanswered: Vec<QueuedQuestion> = req
                .get("unanswered")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let front: Option<QueueFront> = req
                .get("front")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            json!({
                "count": queued_question_count(screen),
                "prompt": codex_queued_prompt(screen, &unanswered, front.as_ref()),
            })
        }

        // 9. pending_requests
        "pending_op" => {
            let action = req.get("action").and_then(Value::as_str).unwrap_or("run");
            let id = req.get("id").and_then(Value::as_i64).unwrap_or(0);
            let fp = req.get("fp").and_then(Value::as_str).unwrap_or("");
            let val = req.get("val").and_then(Value::as_i64).unwrap_or(0);
            let reject = req.get("reject").and_then(Value::as_bool).unwrap_or(false);
            let err_code = |c: PendingInputErrorCode| match c {
                PendingInputErrorCode::InvalidSubmitId => "invalid_submit_id",
                PendingInputErrorCode::RetiredSubmitId => "retired_submit_id",
                PendingInputErrorCode::PendingLimit => "pending_limit",
            };
            let res = match action {
                "get" => match state.pending.get(id, fp) {
                    Ok(None) => json!({ "status": "miss" }),
                    Ok(Some(EntryState::Resolved(v))) => json!({ "status": "hit", "val": v }),
                    Ok(Some(EntryState::Rejected(e))) => json!({ "status": "rejected", "err": e }),
                    Ok(Some(EntryState::Pending)) => json!({ "status": "pending" }),
                    Err(e) => json!({ "status": "error", "code": err_code(e.code) }),
                },
                _ => match state.pending.run(id, fp, || {
                    if reject {
                        Err("fail".to_string())
                    } else {
                        Ok(val)
                    }
                }) {
                    Ok(EntryState::Resolved(v)) => json!({ "status": "ok", "val": v }),
                    Ok(EntryState::Rejected(e)) => json!({ "status": "rejected", "err": e }),
                    Ok(EntryState::Pending) => json!({ "status": "pending" }),
                    Err(e) => json!({ "status": "error", "code": err_code(e.code) }),
                },
            };
            json!({ "res": res, "size": state.pending.size(), "has": state.pending.has(id) })
        }

        // 10. claude_question
        "claude_question" => {
            let card: InteractivePrompt = match req
                .get("card")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
            {
                Some(c) => c,
                None => return json!({ "error": "bad_card" }),
            };
            let question: HeldQuestion = match req
                .get("question")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
            {
                Some(q) => q,
                None => return json!({ "error": "bad_question" }),
            };
            let body: PromptAnswer = match req
                .get("body")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
            {
                Some(b) => b,
                None => return json!({ "error": "bad_body" }),
            };
            json!({
                "shows": shows_held_question(&card, &question),
                "answer": held_question_answer(&card, &body),
            })
        }

        _ => json!({ "error": "unknown_op" }),
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut state = State::new();

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let resp = handle(&mut state, &req);
        if writeln!(out, "{resp}").is_err() || out.flush().is_err() {
            break;
        }
    }
}
