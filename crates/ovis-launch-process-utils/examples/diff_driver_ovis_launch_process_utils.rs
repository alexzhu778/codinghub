//! NDJSON stdin/stdout differential testing driver for `ovis-launch-process-utils`.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use ovis_agent_rules::agent_identity::AgentStatus;
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_herdr_env::env_traits::Platform;
use ovis_launch_process_utils::agent_launch::{
    agent_fault, browser_tool_args, browser_tool_config, with_browser_tool_args,
};
use ovis_launch_process_utils::agent_process::agent_process_in_front;
use ovis_launch_process_utils::agent_version::{ByteReader, VersionSource, store_agent_version};
use ovis_launch_process_utils::codex_consumed::{codex_consumed_replay, remember_codex_consumed};
use ovis_launch_process_utils::codex_executable::{
    codex_app_server_socket, codex_args_at, codex_conversation_mode, is_codex_executable,
    is_codex_interpreter, option_value,
};
use ovis_launch_process_utils::error::LaunchProcessError;
use ovis_launch_process_utils::launched_agents::{LaunchedAgents, PaneAgentEntry};
use ovis_launch_process_utils::process_env::env_entry;
use ovis_launch_process_utils::process_owner::{
    linux_start_ticks, parse_birth, parse_lstart, parse_owner_record,
};
use ovis_launch_process_utils::unix_peer::{same_descriptors, socket_inodes, ss_inode};
use serde_json::{Value, json};

struct MemReader(Vec<u8>);
impl ByteReader for MemReader {
    fn size(&self, _path: &Path) -> Result<u64, LaunchProcessError> {
        Ok(self.0.len() as u64)
    }

    fn read(
        &self,
        _path: &Path,
        position: u64,
        length: usize,
    ) -> Result<Vec<u8>, LaunchProcessError> {
        let start = usize::try_from(position)
            .unwrap_or(self.0.len())
            .min(self.0.len());
        let end = start.saturating_add(length).min(self.0.len());
        Ok(self.0[start..end].to_vec())
    }
}

fn parse_status(s: &str) -> AgentStatus {
    match s {
        "working" => AgentStatus::Working,
        "blocked" => AgentStatus::Blocked,
        "idle" => AgentStatus::Idle,
        "done" => AgentStatus::Done,
        _ => AgentStatus::Unknown,
    }
}

fn status_str(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::Working => "working",
        AgentStatus::Blocked => "blocked",
        AgentStatus::Idle => "idle",
        AgentStatus::Done => "done",
        AgentStatus::Unknown => "unknown",
    }
}

fn get_string_vec(val: &Value, key: &str) -> Vec<String> {
    val.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn get_btreemap(val: &Value, key: &str) -> Option<BTreeMap<String, String>> {
    let obj = val.get(key)?.as_object()?;
    let mut map = BTreeMap::new();
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            map.insert(k.clone(), s.to_string());
        }
    }
    Some(map)
}

fn handle_request(req: &Value, launched: &mut LaunchedAgents) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "reset_launched" => {
            *launched = LaunchedAgents::new();
            json!({ "ok": true })
        }
        "agent_fault" => {
            let agent = req.get("agent");
            let fault = match agent {
                Some(Value::Null) | None => agent_fault(None),
                Some(v) => agent_fault(Some(v)),
            };
            json!({ "result": fault })
        }
        "browser_tool_plan" => {
            let agent = req.get("agent").and_then(Value::as_str).unwrap_or("claude");
            let tool = req
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or("playwright");
            let platform = Platform::parse(
                req.get("platform")
                    .and_then(Value::as_str)
                    .unwrap_or("linux"),
            );
            let file = req
                .get("file")
                .and_then(Value::as_str)
                .unwrap_or("/tmp/cfg.json");
            let base = get_string_vec(req, "args");
            let cfg = if agent == "codex" {
                None
            } else {
                browser_tool_config(agent, tool, platform, None)
            };
            let added = browser_tool_args(agent, tool, platform, file, None).unwrap_or_default();
            let merged = with_browser_tool_args(&base, &added);
            json!({ "result": { "config": cfg, "args": merged } })
        }
        "agent_process_in_front" => {
            let procs: Vec<PaneProcessInfoProcess> = req
                .get("foreground_processes")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let info = PaneProcessInfo {
                foreground_process_group_id: None,
                foreground_processes: procs,
                pane_id: "p1".to_string(),
                shell_pid: None,
                tty: None,
            };
            let agent = req.get("agent").and_then(Value::as_str);
            let bound = req.get("bound").and_then(Value::as_u64);
            let held = req.get("held").and_then(Value::as_u64);
            let pid = agent_process_in_front(Some(&info), agent, bound, held).map(|p| p.pid);
            json!({ "result": pid })
        }
        "store_agent_version" => {
            let agent = req.get("agent").and_then(Value::as_str);
            let content = req.get("content").and_then(Value::as_str).unwrap_or("");
            let src = VersionSource {
                path: PathBuf::from("mem.jsonl"),
                session_id: None,
            };
            let reader = MemReader(content.as_bytes().to_vec());
            let ver = store_agent_version(agent, Some(&src), &reader, None);
            json!({ "result": ver })
        }
        "launched_step" => {
            let action = req.get("action").and_then(Value::as_str).unwrap_or("");
            let pane_id = req.get("paneId").and_then(Value::as_str).unwrap_or("p1");
            let now = req.get("now").and_then(Value::as_u64).unwrap_or(0);
            match action {
                "launched" => {
                    let kind = req.get("kind").and_then(Value::as_str).unwrap_or("codex");
                    launched.launched(pane_id, kind, now);
                    json!({ "result": null })
                }
                "not_begun" => {
                    let status = req.get("status").and_then(Value::as_str).map(parse_status);
                    let res = launched.not_begun(pane_id, status, now);
                    json!({ "result": res })
                }
                "settle" => {
                    let status =
                        parse_status(req.get("status").and_then(Value::as_str).unwrap_or("idle"));
                    let res = launched.settle(pane_id, status, now);
                    json!({ "result": status_str(res) })
                }
                "started_panes" => {
                    let panes: Vec<PaneAgentEntry> = req
                        .get("panes")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    let aliases: HashMap<String, Vec<String>> = req
                        .get("aliases")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    let mut list: Vec<String> = launched
                        .started_panes(&panes, &aliases)
                        .into_iter()
                        .collect();
                    list.sort();
                    json!({ "result": list })
                }
                "forget" => {
                    launched.forget(pane_id);
                    json!({ "result": null })
                }
                _ => json!({ "result": null }),
            }
        }
        "env_entry" => {
            let entries = get_string_vec(req, "entries");
            let name = req.get("name").and_then(Value::as_str).unwrap_or("");
            json!({ "result": env_entry(&entries, name) })
        }
        "process_owner" => {
            let sub = req.get("sub").and_then(Value::as_str).unwrap_or("");
            match sub {
                "linux_start_ticks" => {
                    let stat = req.get("stat").and_then(Value::as_str).unwrap_or("");
                    json!({ "result": linux_start_ticks(stat) })
                }
                "parse_lstart" => {
                    let text = req.get("text").and_then(Value::as_str).unwrap_or("");
                    json!({ "result": parse_lstart(text) })
                }
                "parse_birth" => {
                    let birth = req.get("birth").unwrap_or(&Value::Null);
                    json!({ "result": parse_birth(birth) })
                }
                "parse_owner_record" => {
                    let text = req.get("text").and_then(Value::as_str).unwrap_or("");
                    json!({ "result": parse_owner_record(text) })
                }
                _ => json!({ "result": null }),
            }
        }
        "unix_peer" => {
            let sub = req.get("sub").and_then(Value::as_str).unwrap_or("");
            match sub {
                "ss_inode" => {
                    let printed = req.get("printed").and_then(Value::as_str).unwrap_or("0");
                    json!({ "result": ss_inode(printed).ok() })
                }
                "socket_inodes" => {
                    let map = get_btreemap(req, "targets").unwrap_or_default();
                    let inodes: Vec<String> = socket_inodes(&map).into_iter().collect();
                    json!({ "result": inodes })
                }
                "same_descriptors" => {
                    let before = get_btreemap(req, "before").unwrap_or_default();
                    let after = get_btreemap(req, "after");
                    json!({ "result": same_descriptors(&before, after.as_ref()) })
                }
                _ => json!({ "result": null }),
            }
        }
        "codex_executable" => {
            let argv = get_string_vec(req, "argv");
            let exe = argv.first().map(String::as_str).unwrap_or("");
            let opt = req
                .get("option")
                .and_then(Value::as_str)
                .unwrap_or("--listen");
            json!({
                "result": {
                    "interpreter": is_codex_interpreter(exe),
                    "executable": is_codex_executable(&argv),
                    "argsAt": codex_args_at(&argv),
                    "optionValue": option_value(&argv, opt),
                    "appServerSocket": codex_app_server_socket(&argv),
                    "mode": codex_conversation_mode(Some(&argv)),
                }
            })
        }
        "codex_consumed" => {
            let sub = req.get("sub").and_then(Value::as_str).unwrap_or("");
            let dir = PathBuf::from(req.get("stateDir").and_then(Value::as_str).unwrap_or(""));
            let id = req.get("id").and_then(Value::as_str).unwrap_or("");
            let pane = req.get("pane").and_then(Value::as_str).unwrap_or("");
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            match sub {
                "remember" => match remember_codex_consumed(&dir, id, pane, text) {
                    Ok(v) => json!({ "result": v, "error": false }),
                    Err(_) => json!({ "result": null, "error": true }),
                },
                "replay" => match codex_consumed_replay(&dir, id, pane, text) {
                    Ok(v) => json!({ "result": v, "error": false }),
                    Err(_) => json!({ "result": null, "error": true }),
                },
                _ => json!({ "result": null, "error": true }),
            }
        }
        _ => json!({ "error": format!("unknown op: {op}") }),
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut launched = LaunchedAgents::new();

    for line in stdin.lock().lines() {
        let Ok(raw) = line else {
            break;
        };
        if raw.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&raw) {
            Ok(req) => handle_request(&req, &mut launched),
            Err(err) => json!({ "error": format!("invalid json: {err}") }),
        };
        if let Ok(encoded) = serde_json::to_string(&resp) {
            let _ = writeln!(out, "{encoded}");
        }
    }
    let _ = out.flush();
}
