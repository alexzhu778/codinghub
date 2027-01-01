use indexmap::IndexMap;
use ovis_herdr_core_proto::{HcError, Platform};
use ovis_herdr_runtime_misc::{
    core_env_fix, core_start_env, env_after_command, for_core, list_hc_machines, resume_report,
    runtime_lock, with_shell_hook, with_terminal_command, EnvMap, MachineListClient, MachineScope,
    ResumeReport, ResumeReportPayload,
};
use serde_json::{json, Map, Value};
use std::io::{self, BufRead, Write};

fn parse_env_map(val: Option<&Value>) -> EnvMap {
    let mut map = IndexMap::new();
    if let Some(Value::Object(obj)) = val {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                map.insert(k.clone(), s.to_owned());
            }
        }
    }
    map
}

fn env_map_to_value(env: &EnvMap) -> Value {
    let mut obj = Map::new();
    for (k, v) in env {
        obj.insert(k.clone(), Value::String(v.clone()));
    }
    Value::Object(obj)
}

fn parse_platform(s: &str) -> Platform {
    match s {
        "darwin" => Platform::Darwin,
        "win32" => Platform::Win32,
        _ => Platform::Linux,
    }
}

struct MockMachineListClient {
    listed: Value,
}

impl MachineListClient for MockMachineListClient {
    fn machine_list(&self) -> Result<Value, HcError> {
        Ok(self.listed.clone())
    }
}

fn handle_request(req: &Value) -> Value {
    let Some(op) = req.get("op").and_then(Value::as_str) else {
        return json!({ "error": "missing op" });
    };

    match op {
        "resume_report" => {
            let pid = req.get("pid").and_then(Value::as_i64).unwrap_or(0);
            let time = req.get("time").and_then(Value::as_i64).unwrap_or(0);
            let token = req.get("token").and_then(Value::as_str).unwrap_or("");
            let clear = req.get("clear").and_then(Value::as_bool).unwrap_or(false);
            let payload = if clear {
                ResumeReportPayload::Clear { clear: true }
            } else {
                let argv = req
                    .get("argv")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let cwd = req
                    .get("cwd")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                ResumeReportPayload::Command { argv, cwd }
            };
            let report = ResumeReport { pid, time, payload };
            json!({ "result": resume_report(&report, token) })
        }

        "for_core" => {
            let terminal = parse_env_map(req.get("terminal"));
            let core = parse_env_map(req.get("core"));
            json!({ "result": env_map_to_value(&for_core(&terminal, &core)) })
        }

        "core_start_env" => {
            let base = parse_env_map(req.get("base"));
            let terminal = parse_env_map(req.get("terminal"));
            let platform = req
                .get("platform")
                .and_then(Value::as_str)
                .map(parse_platform)
                .unwrap_or(Platform::Linux);
            json!({ "result": env_map_to_value(&core_start_env(&base, &terminal, platform)) })
        }

        "core_env_fix" => {
            let core = parse_env_map(req.get("core"));
            let login = parse_env_map(req.get("login"));
            let res = core_env_fix(&core, &login).map(|m| env_map_to_value(&m));
            json!({ "result": res })
        }

        "env_after_command" => {
            let command = req.get("command").and_then(Value::as_str).unwrap_or("");
            let with_env = req.get("withEnv").and_then(Value::as_str).unwrap_or("");
            let res = env_after_command(command, with_env).map(|m| env_map_to_value(&m));
            json!({ "result": res })
        }

        "with_terminal_command" => {
            let terminal = parse_env_map(req.get("terminal"));
            let base = parse_env_map(req.get("base"));
            let platform = req
                .get("platform")
                .and_then(Value::as_str)
                .map(parse_platform)
                .unwrap_or(Platform::Linux);
            json!({ "result": env_map_to_value(&with_terminal_command(&terminal, &base, platform)) })
        }

        "with_shell_hook" => {
            let terminal = parse_env_map(req.get("terminal"));
            let pane = parse_env_map(req.get("pane"));
            let zsh_dir = req.get("zshDir").and_then(Value::as_str).unwrap_or("");
            let platform = req
                .get("platform")
                .and_then(Value::as_str)
                .map(parse_platform)
                .unwrap_or(Platform::Linux);
            json!({ "result": env_map_to_value(&with_shell_hook(&terminal, &pane, zsh_dir, platform)) })
        }

        "machine_scope" => {
            let machine = req.get("machine").and_then(Value::as_str).unwrap_or("");
            let id = req.get("id").and_then(Value::as_str).unwrap_or("");
            let scope = MachineScope::new(machine, id);
            let sub = req.get("sub").and_then(Value::as_str).unwrap_or("");
            match sub {
                "address" => {
                    let local = req.get("local").and_then(Value::as_str).unwrap_or("");
                    json!({ "result": scope.address(local) })
                }
                "local" => {
                    let addr = req.get("addr").and_then(Value::as_str).unwrap_or("");
                    json!({ "result": scope.local(addr) })
                }
                "scoped" => {
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
                    json!({ "result": scope.scoped(method, &params) })
                }
                "record" => {
                    let value = req.get("value").cloned().unwrap_or(Value::Null);
                    let timed = req.get("timed").and_then(Value::as_bool).unwrap_or(false);
                    json!({ "result": scope.record(&value, timed) })
                }
                "mine" => {
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let value = req.get("value").cloned().unwrap_or(Value::Null);
                    let timed = req.get("timed").and_then(Value::as_bool).unwrap_or(false);
                    json!({ "result": scope.mine(method, &value, timed) })
                }
                "event_line" => {
                    let line = req.get("line").and_then(Value::as_str).unwrap_or("");
                    let timed = req.get("timed").and_then(Value::as_bool).unwrap_or(false);
                    let out = scope.event_line(line, timed).map(|s| {
                        serde_json::from_str::<Value>(&s)
                            .map(|v| json!({ "json": v }))
                            .unwrap_or_else(|_| json!({ "raw": s }))
                    });
                    json!({ "result": out })
                }
                _ => json!({ "error": format!("unknown machine_scope sub: {sub}") }),
            }
        }

        "list_hc_machines" => {
            let listed = req.get("listed").cloned().unwrap_or(Value::Null);
            let client = MockMachineListClient { listed };
            match list_hc_machines(&client) {
                Ok(machines) => match serde_json::to_value(&machines) {
                    Ok(v) => json!({ "result": v }),
                    Err(err) => json!({ "error": err.to_string() }),
                },
                Err(err) => json!({ "error": err.to_string() }),
            }
        }

        "runtime_lock" => {
            let env = parse_env_map(req.get("env"));
            let platform = req
                .get("platform")
                .and_then(Value::as_str)
                .unwrap_or("linux");
            let managed = req.get("managed").and_then(Value::as_bool);
            let ipc = req.get("ipc").and_then(Value::as_bool).unwrap_or(false);
            match runtime_lock(&env, platform, managed, ipc) {
                Ok(lock) => json!({ "result": { "ok": lock } }),
                Err(_) => json!({ "result": { "throws": true } }),
            }
        }

        _ => json!({ "error": format!("unknown op: {op}") }),
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(trimmed) {
            Ok(req) => handle_request(&req),
            Err(err) => json!({ "error": format!("invalid json: {err}") }),
        };
        if serde_json::to_writer(&mut out, &resp).is_err() {
            break;
        }
        if writeln!(out).is_err() || out.flush().is_err() {
            break;
        }
    }
}
