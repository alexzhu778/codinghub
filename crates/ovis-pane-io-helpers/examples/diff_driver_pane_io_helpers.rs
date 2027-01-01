//! NDJSON differential testing driver for `ovis-pane-io-helpers`.
//! Reads one JSON command per line from stdin and writes one JSON response per line to stdout.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::rc::Rc;

use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use ovis_pane_io_helpers::collector::{
    StructureEvent, parse_focus_frame, parse_status_frame, parse_structure_frame,
};
use ovis_pane_io_helpers::http::{
    HttpError, HttpResponse, RequestContext, bad_request, conflict_response, error_response,
    is_count, is_json_object, layout_response, read_json_object, run_with_request_context,
    word_herdr_failures,
};
use ovis_pane_io_helpers::mirror::{mirror_frame, mirror_rows};
use ovis_pane_io_helpers::paste::{
    PasteEnv, PastedImageOptions, paste_directory, paste_directory_for_all, pasted_image_with_id,
    read_image_body,
};
use ovis_pane_io_helpers::types::{EventFrame, Fault, FileBusyError, HerdrError};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    ParseStatusFrame {
        frame: EventFrame,
    },
    ParseStructureFrame {
        frame: EventFrame,
    },
    ParseFocusFrame {
        frame: EventFrame,
    },
    MirrorFrame {
        screen: String,
        grid_rows: Option<usize>,
    },
    MirrorRows {
        before: String,
        after: String,
        grid_rows: usize,
    },
    PasteDirectory {
        cwd: Option<String>,
        ovis_paste_dir: Option<String>,
        home_dir: String,
        tmp_dir: String,
        current_dir: String,
    },
    PastedImage {
        content_type: String,
        data_base64: String,
        name: Option<String>,
        max_bytes: usize,
    },
    ReadImageBody {
        content_length: Option<String>,
        chunks_base64: Vec<String>,
        max_bytes: usize,
    },
    IsJsonObject {
        value: Value,
    },
    IsCount {
        value: Value,
    },
    ErrorResponse {
        kind: String,
        code: Option<String>,
        message: String,
        failed_call: Option<bool>,
        req_id: Option<String>,
        worded: Option<bool>,
    },
    LayoutResponse {
        reason: Option<String>,
        worded: bool,
    },
    ConflictResponse {
        code: String,
        message: String,
        headers: Option<IndexMap<String, String>>,
    },
    BadRequest {
        code: String,
        message: String,
    },
    ReadJsonObject {
        raw_body: String,
    },
}

fn response_to_json(resp: HttpResponse) -> Value {
    let body_json: Value = serde_json::from_str(&resp.body).unwrap_or(Value::String(resp.body));
    let mut hdrs = Map::new();
    for (k, v) in resp.headers {
        hdrs.insert(k.to_ascii_lowercase(), Value::String(v));
    }
    json!({
        "status": resp.status,
        "headers": Value::Object(hdrs),
        "body": body_json,
    })
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn handle(cmd: Command) -> Value {
    match cmd {
        Command::ParseStatusFrame { frame } => match parse_status_frame(&frame) {
            None => Value::Null,
            Some(p) => {
                let mut obj = Map::new();
                obj.insert("paneId".to_string(), json!(p.pane_id));
                obj.insert("status".to_string(), json!(p.status));
                obj.insert("agent".to_string(), json!(p.agent));
                obj.insert("displayAgent".to_string(), json!(p.display_agent));
                if let Some(t) = p.time {
                    obj.insert(
                        "time".to_string(),
                        json!({ "state": t.state, "status_ms": t.status_ms }),
                    );
                }
                Value::Object(obj)
            }
        },
        Command::ParseStructureFrame { frame } => match parse_structure_frame(&frame) {
            None => Value::Null,
            Some(StructureEvent::PaneEnded { pane_id }) => {
                json!({ "kind": "pane-ended", "paneId": pane_id })
            }
            Some(StructureEvent::HolderLost) => json!({ "kind": "holder-lost" }),
            Some(StructureEvent::StructureChanged(c)) => {
                let mut obj = Map::new();
                obj.insert("kind".to_string(), json!("structure-changed"));
                if let Some(closed) = c.closed {
                    obj.insert("closed".to_string(), json!(closed));
                }
                if let Some(m) = c.moved {
                    obj.insert(
                        "moved".to_string(),
                        json!({
                            "previousPaneId": m.previous_pane_id,
                            "paneId": m.pane_id,
                            "status": m.status,
                            "agent": m.agent,
                        }),
                    );
                }
                if let Some(cr) = c.created {
                    obj.insert(
                        "created".to_string(),
                        json!({ "paneId": cr.pane_id, "status": cr.status }),
                    );
                }
                if c.scoped_close {
                    obj.insert("scopedClose".to_string(), json!(true));
                }
                Value::Object(obj)
            }
        },
        Command::ParseFocusFrame { frame } => json!(parse_focus_frame(&frame)),
        Command::MirrorFrame { screen, grid_rows } => {
            json!({ "frame": mirror_frame(&screen, grid_rows) })
        }
        Command::MirrorRows {
            before,
            after,
            grid_rows,
        } => json!({ "frame": mirror_rows(&before, &after, grid_rows) }),
        Command::PasteDirectory {
            cwd,
            ovis_paste_dir,
            home_dir,
            tmp_dir,
            current_dir,
        } => {
            let env = PasteEnv {
                ovis_paste_dir,
                home_dir: PathBuf::from(home_dir),
                tmp_dir: PathBuf::from(tmp_dir),
                current_dir: PathBuf::from(current_dir),
            };
            let dir = paste_directory(cwd.as_deref(), &env);
            let for_all = paste_directory_for_all(&env).map(|p| p.to_string_lossy().into_owned());
            json!({
                "dir": dir.to_string_lossy(),
                "forAll": for_all,
            })
        }
        Command::PastedImage {
            content_type,
            data_base64,
            name,
            max_bytes,
        } => {
            let opts = PastedImageOptions {
                content_type,
                data_base64,
                name,
            };
            match pasted_image_with_id(&opts, max_bytes, "20260101-000000", "deadbeef") {
                Ok(img) => {
                    // Split "<prefix>-20260101-000000-deadbeef.<ext>" into prefix & ext
                    let marker = "-20260101-000000-deadbeef.";
                    let (prefix, ext) = img
                        .name
                        .split_once(marker)
                        .unwrap_or((img.name.as_str(), ""));
                    json!({
                        "ok": true,
                        "dataHex": hex_encode(&img.data),
                        "prefix": prefix,
                        "ext": ext,
                    })
                }
                Err(err) => json!({
                    "ok": false,
                    "code": err.code,
                    "status": err.status,
                    "message": err.message,
                }),
            }
        }
        Command::ReadImageBody {
            content_length,
            chunks_base64,
            max_bytes,
        } => {
            let decoded: Vec<Vec<u8>> = chunks_base64
                .iter()
                .map(|c| ovis_pane_io_helpers::paste::decode_node_base64(c))
                .collect();
            let refs: Vec<&[u8]> = decoded.iter().map(Vec::as_slice).collect();
            match read_image_body(content_length.as_deref(), &refs, max_bytes) {
                Ok(body) => json!({ "ok": true, "body": body }),
                Err(err) => json!({
                    "ok": false,
                    "code": err.code,
                    "status": err.status,
                    "message": err.message,
                }),
            }
        }
        Command::IsJsonObject { value } => json!({ "result": is_json_object(&value) }),
        Command::IsCount { value } => json!({ "result": is_count(&value) }),
        Command::ErrorResponse {
            kind,
            code,
            message,
            failed_call,
            req_id,
            worded,
        } => {
            let err = match kind.as_str() {
                "herdr" => HttpError::Herdr(HerdrError::with_flags(
                    code.unwrap_or_default(),
                    message,
                    false,
                    failed_call.unwrap_or(false),
                    None,
                )),
                "file_busy" => HttpError::FileBusy(FileBusyError::new(message)),
                _ => HttpError::Other(message),
            };
            let resp = if let Some(id) = req_id {
                run_with_request_context(RequestContext::new(id, "/diff"), || {
                    if worded.unwrap_or(false) {
                        word_herdr_failures(
                            Rc::new(|e| Fault {
                                code: format!("worded_{}", e.code),
                                message: format!("worded: {}", e.code),
                            }),
                            Rc::new(|r| format!("reason: {r}")),
                        );
                    }
                    error_response(&err)
                })
            } else {
                error_response(&err)
            };
            response_to_json(resp)
        }
        Command::LayoutResponse { reason, worded } => {
            let mut body = Map::new();
            body.insert("ok".to_string(), json!(true));
            body.insert(
                "reason".to_string(),
                match reason {
                    Some(r) => Value::String(r),
                    None => Value::Null,
                },
            );
            let resp =
                run_with_request_context(RequestContext::new("req-layout", "/layout"), || {
                    if worded {
                        word_herdr_failures(
                            Rc::new(|e| Fault {
                                code: format!("worded_{}", e.code),
                                message: format!("worded: {}", e.code),
                            }),
                            Rc::new(|r| format!("reason: {r}")),
                        );
                    }
                    layout_response(body)
                });
            response_to_json(resp)
        }
        Command::ConflictResponse {
            code,
            message,
            headers,
        } => response_to_json(conflict_response(
            &code,
            &message,
            &headers.unwrap_or_default(),
        )),
        Command::BadRequest { code, message } => response_to_json(bad_request(&code, &message)),
        Command::ReadJsonObject { raw_body } => match read_json_object(&raw_body) {
            Ok(map) => json!({ "ok": true, "value": Value::Object(map) }),
            Err(resp) => json!({ "ok": false, "response": response_to_json(resp) }),
        },
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Command>(&line) {
            Ok(cmd) => handle(cmd),
            Err(err) => json!({ "driver_error": err.to_string() }),
        };
        if writeln!(out, "{resp}").is_err() {
            break;
        }
        if out.flush().is_err() {
            break;
        }
    }
}
