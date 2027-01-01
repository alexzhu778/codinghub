//! NDJSON stdin/stdout differential test driver for `ovis-grok-omp-acp-readers`.
//!
//! Covers all 9 ported modules against Ovis v0.5.16 across the 9 supported engines.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ovis_grok_omp_acp_readers::acp::history::{AcpAsset, AcpHistory};
use ovis_grok_omp_acp_readers::acp::updates::{
    ProjectionOptions, UpdateEvent, digest_of, project_updates, update_pictures,
};
use ovis_grok_omp_acp_readers::commands::{builtin_commands, pane_commands};
use ovis_grok_omp_acp_readers::core::grok_queue::{
    GrokBeforeSend, GrokEcho, GrokPaneSight, SendNowDecision, echoes_message, grok_echo,
    grok_prompt_empty, grok_queue, send_now_step, shows_message,
};
use ovis_grok_omp_acp_readers::grok::{
    FileStat, forget_grok_state, grok_event, grok_image, grok_projection, grok_tool_output,
    parse_grok_transcript,
};
use ovis_grok_omp_acp_readers::json_order::{JsonValue, parse_json};
use ovis_grok_omp_acp_readers::omp_status::omp_status_context;
use ovis_grok_omp_acp_readers::opencode_skill_attach::{
    skill_accepted, skill_row_selected, skill_tokens,
};
use ovis_grok_omp_acp_readers::protocol::{ConversationPage, SupportedEngine};
use ovis_grok_omp_acp_readers::skills::grok as skills_grok;
use ovis_grok_omp_acp_readers::skills::index::{
    AgentCommandContext, ProcessRoots, lookup_agent_source,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

fn json_string_map(v: Option<&Value>) -> Option<HashMap<String, String>> {
    let obj = v?.as_object()?;
    let mut out = HashMap::new();
    for (k, val) in obj {
        if let Some(s) = val.as_str() {
            out.insert(k.clone(), s.to_string());
        }
    }
    Some(out)
}

fn json_string_vec(v: Option<&Value>) -> Option<Vec<String>> {
    let arr = v?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|x| x.as_str().map(ToString::to_string))
            .collect(),
    )
}

fn handle_request(req: &Value) -> Result<Value, String> {
    let op = req
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing op".to_string())?;

    match op {
        "grok_event" => {
            let line = req
                .get("line")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing line".to_string())?;
            let expected = req.get("expected_session").and_then(Value::as_str);
            match grok_event(line, expected) {
                Ok(Some(ev)) => Ok(json!({
                    "session": ev.session,
                    "ts": ev.ts,
                    "updateType": ev.update.get("sessionUpdate").and_then(JsonValue::as_str),
                })),
                Ok(None) => Ok(Value::Null),
                Err(e) => Err(e.to_string()),
            }
        }
        "grok_projection" => {
            let path_str = req
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing path".to_string())?;
            if req.get("forget_first").and_then(Value::as_bool) == Some(true) {
                forget_grok_state(Some(path_str));
            }
            let path = Path::new(path_str);
            let stat = FileStat::from_path(path).map_err(|e| e.to_string())?;
            let proj = grok_projection(path, stat).map_err(|e| e.to_string())?;
            Ok(json!({
                "activity": proj.activity,
                "segments": proj.segments,
                "promptStarts": proj.prompt_starts,
                "revision": proj.revision,
            }))
        }
        "parse_grok_transcript" => {
            let text = req
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing text".to_string())?;
            let path = req.get("path").and_then(Value::as_str).map(Path::new);
            let whole_call = req.get("whole_call").and_then(Value::as_str);
            let turns = parse_grok_transcript(text, path, whole_call).map_err(|e| e.to_string())?;
            Ok(json!(turns))
        }
        "grok_tool_output" => {
            let path_str = req
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing path".to_string())?;
            let r#ref = req
                .get("ref")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing ref".to_string())?;
            Ok(json!(grok_tool_output(Path::new(path_str), r#ref)))
        }
        "grok_image" => {
            let path_str = req
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing path".to_string())?;
            let r#ref = req
                .get("ref")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing ref".to_string())?;
            Ok(match grok_image(Path::new(path_str), r#ref) {
                Some(img) => json!({
                    "mediaType": img.media_type,
                    "base64": STANDARD.encode(&img.bytes),
                }),
                None => Value::Null,
            })
        }
        "grok_queue" => {
            let screen = req
                .get("screen")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing screen".to_string())?;
            Ok(json!(grok_queue(screen)))
        }
        "shows_message" => {
            let row = req
                .get("row")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing row".to_string())?;
            let message = req
                .get("message")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing message".to_string())?;
            Ok(json!(shows_message(row, message)))
        }
        "grok_echo" => {
            let screen = req
                .get("screen")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing screen".to_string())?;
            Ok(json!(grok_echo(screen)))
        }
        "echoes_message" => {
            let screen = req
                .get("screen")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing screen".to_string())?;
            let message = req
                .get("message")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing message".to_string())?;
            let before: Option<GrokEcho> = match req.get("before") {
                Some(v) if !v.is_null() => {
                    Some(serde_json::from_value(v.clone()).map_err(|e| e.to_string())?)
                }
                _ => None,
            };
            Ok(json!(echoes_message(screen, before.as_ref(), message)))
        }
        "grok_prompt_empty" => {
            let screen = req
                .get("screen")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing screen".to_string())?;
            Ok(json!(grok_prompt_empty(screen)))
        }
        "send_now_step" => {
            let status = req
                .get("status")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing status".to_string())?;
            let screen = req
                .get("screen")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing screen".to_string())?;
            let message = req
                .get("message")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing message".to_string())?;
            let before: GrokBeforeSend = serde_json::from_value(
                req.get("before")
                    .cloned()
                    .ok_or_else(|| "missing before".to_string())?,
            )
            .map_err(|e| e.to_string())?;
            let sight = GrokPaneSight {
                status: status.to_string(),
                screen: screen.to_string(),
            };
            match send_now_step(&sight, &before, message) {
                Ok(SendNowDecision::Press) => Ok(json!("press")),
                Ok(SendNowDecision::Done) => Ok(json!("done")),
                Err(e) => Err(format!("{}:{}", e.herdr_code().unwrap_or("error"), e)),
            }
        }
        "skill_row_selected" => {
            let screen = req
                .get("screen")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing screen".to_string())?;
            let id = req
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing id".to_string())?;
            Ok(json!(skill_row_selected(screen, id)))
        }
        "skill_accepted" => {
            let screen = req
                .get("screen")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing screen".to_string())?;
            let id = req
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing id".to_string())?;
            let agent = req
                .get("agent")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing agent".to_string())?;
            let input_fg = req.get("input_fg").and_then(Value::as_str);
            Ok(json!(skill_accepted(screen, id, agent, input_fg)))
        }
        "skill_tokens" => {
            let text = req
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing text".to_string())?;
            let skills_owned =
                json_string_vec(req.get("skills")).ok_or_else(|| "missing skills".to_string())?;
            let refs: Vec<&str> = skills_owned.iter().map(String::as_str).collect();
            Ok(json!(skill_tokens(text, &refs)))
        }
        "omp_status_context" => {
            let screen = req
                .get("screen")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing screen".to_string())?;
            Ok(json!(omp_status_context(screen)))
        }
        "skills_grok_discover" => {
            let home = req
                .get("home")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing home".to_string())?;
            let cwd = req.get("cwd").and_then(Value::as_str).map(PathBuf::from);
            let env = json_string_vec(req.get("env"));
            let server_env = json_string_map(req.get("server_env"));
            let version = req
                .get("version")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let ctx = AgentCommandContext {
                home: PathBuf::from(home),
                cwd,
                repo_root: None,
                env: env.clone(),
                roots: ProcessRoots {
                    agent_dir: None,
                    plugin_dir: None,
                    environ: env,
                },
                version,
                server_env,
            };
            let cmds = skills_grok::discover(&ctx);
            Ok(json!(cmds))
        }
        "lookup_agent_source" => {
            let agent = req
                .get("agent")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing agent".to_string())?;
            match lookup_agent_source(agent) {
                Ok(Some(src)) => Ok(json!({
                    "supported": true,
                    "hasSource": true,
                    "builtinsCount": src.builtins.len(),
                })),
                Ok(None) => Ok(json!({
                    "supported": true,
                    "hasSource": false,
                    "builtinsCount": 0,
                })),
                Err(e) => Err(e.to_string()),
            }
        }
        "supported_engines" => {
            let list: Vec<&str> = SupportedEngine::ALL.iter().map(|e| e.as_str()).collect();
            Ok(json!(list))
        }
        "builtin_commands" => {
            let agent = req
                .get("agent")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing agent".to_string())?;
            let version = req.get("version").and_then(Value::as_str);
            let cmds = builtin_commands(agent, version).map_err(|e| e.to_string())?;
            Ok(json!(cmds))
        }
        "pane_commands" => {
            let agent = req
                .get("agent")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing agent".to_string())?;
            let home = req
                .get("home")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing home".to_string())?;
            let cwd = req.get("cwd").and_then(Value::as_str).map(Path::new);
            let version = req.get("version").and_then(Value::as_str);
            let server_env = json_string_map(req.get("server_env"));
            let environ = json_string_vec(req.get("environ"));
            let process = ProcessRoots {
                agent_dir: req
                    .get("agent_dir")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                plugin_dir: req
                    .get("plugin_dir")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                environ,
            };
            let cmds = pane_commands(agent, cwd, Path::new(home), &process, version, server_env)
                .map_err(|e| e.to_string())?;
            Ok(json!(cmds))
        }
        "update_pictures" => {
            let update_str = serde_json::to_string(
                req.get("update")
                    .ok_or_else(|| "missing update".to_string())?,
            )
            .map_err(|e| e.to_string())?;
            let val = parse_json(&update_str).map_err(|e| e.to_string())?;
            let obj = val
                .as_object()
                .ok_or_else(|| "update must be object".to_string())?;
            let pics = update_pictures(obj);
            let arr: Vec<Value> = pics
                .into_iter()
                .map(|p| {
                    json!({
                        "mediaType": p.media_type,
                        "digest": digest_of(&p.data),
                    })
                })
                .collect();
            Ok(Value::Array(arr))
        }
        "project_updates" => {
            let raw_events = req
                .get("events")
                .and_then(Value::as_array)
                .ok_or_else(|| "missing events".to_string())?;
            let keeper = req.get("keeper").and_then(Value::as_bool).unwrap_or(false);
            let whole_call = req.get("whole_call").and_then(Value::as_str);
            let mut events: Vec<Option<UpdateEvent>> = Vec::with_capacity(raw_events.len());
            for item in raw_events {
                if item.is_null() {
                    events.push(None);
                    continue;
                }
                let ts = item
                    .get("ts")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let u_str = serde_json::to_string(
                    item.get("update")
                        .ok_or_else(|| "event missing update".to_string())?,
                )
                .map_err(|e| e.to_string())?;
                let val = parse_json(&u_str).map_err(|e| e.to_string())?;
                let obj = val
                    .as_object()
                    .cloned()
                    .ok_or_else(|| "event update must be object".to_string())?;
                events.push(Some(UpdateEvent { update: obj, ts }));
            }
            let mut img_ref = |pic: &ovis_grok_omp_acp_readers::acp::updates::Picture| {
                format!("img:{}", digest_of(&pic.data))
            };
            let mut out_ref = |call_id: &str, _output: &str| format!("out:{call_id}");
            let mut opts = ProjectionOptions {
                keeper,
                whole_call,
                image_ref: &mut img_ref,
                output_ref: &mut out_ref,
            };
            let turns = project_updates(events, &mut opts).map_err(|e| e.to_string())?;
            Ok(json!(turns))
        }
        "acp_history_run" => {
            let root = req
                .get("root")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing root".to_string())?;
            let lines =
                json_string_vec(req.get("lines")).ok_or_else(|| "missing lines".to_string())?;
            let salt = req
                .get("salt")
                .and_then(Value::as_str)
                .unwrap_or("diff-test-salt");
            let mut history = AcpHistory::with_salt(root, salt.to_string());
            for line in &lines {
                history.observe_raw_line(line);
            }
            let page_req: ConversationPage = match req.get("page") {
                Some(v) if !v.is_null() => {
                    let before = v
                        .get("before")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    let since = v
                        .get("since")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    let from = v
                        .get("from")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    let history_id = v
                        .get("historyId")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    let prompts = v
                        .get("prompts")
                        .and_then(Value::as_u64)
                        .and_then(|n| usize::try_from(n).ok());
                    ConversationPage {
                        before,
                        since,
                        from,
                        history_id,
                        prompts,
                    }
                }
                _ => ConversationPage::default(),
            };
            let page_res = history.page(&page_req).map_err(|e| e.to_string())?;
            let plan = history
                .plan()
                .map(|steps| json!(steps))
                .unwrap_or(Value::Null);
            let mut assets = serde_json::Map::new();
            if let Some(refs) = json_string_vec(req.get("asset_refs")) {
                for r in refs {
                    let val = match history.asset(&r).map_err(|e| e.to_string())? {
                        Some(AcpAsset::ToolOutput(s)) => {
                            json!({ "kind": "output", "text": s })
                        }
                        Some(AcpAsset::Image { media_type, bytes }) => {
                            json!({
                                "kind": "image",
                                "mediaType": media_type,
                                "base64": STANDARD.encode(&bytes),
                            })
                        }
                        None => Value::Null,
                    };
                    assets.insert(r, val);
                }
            }
            Ok(json!({
                "signature": history.signature(),
                "session": history.session(),
                "plan": plan,
                "page": json!(page_res),
                "assets": Value::Object(assets),
            }))
        }
        other => Err(format!("unknown op: {other}")),
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(e) => {
                let _ = writeln!(out, "{}", json!({ "ok": false, "error": e.to_string() }));
                let _ = out.flush();
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => match handle_request(&req) {
                Ok(val) => json!({ "ok": true, "value": val }),
                Err(err) => json!({ "ok": false, "error": err }),
            },
            Err(e) => json!({ "ok": false, "error": format!("invalid json: {e}") }),
        };
        if writeln!(out, "{resp}").is_err() || out.flush().is_err() {
            break;
        }
    }
}
