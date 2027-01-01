//! Plain-text rendering of RPC results (mirrors `formatResultText`).

use crate::locales;
use serde_json::Value;

fn get_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn cell(value: &Value) -> String {
    let text = value.as_str().unwrap_or_default().replace(['\t', '\r', '\n'], " ").trim().to_string();
    if text.is_empty() { "—".to_string() } else { text }
}

fn ensure_newline(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else if text.ends_with('\n') {
        text.to_string()
    } else {
        format!("{text}\n")
    }
}

fn pretty(value: &Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".to_string()))
}

fn format_schedule_trigger(trigger: &Value) -> String {
    let kind = trigger.get("kind").and_then(Value::as_str).unwrap_or("");
    let pad2 = |v: Option<i64>| format!("{:02}", v.unwrap_or(0));
    match kind {
        "once_at" => format!("once_at {}", get_str(trigger, "runAt").unwrap_or("—")),
        "once_delay" => {
            let mins = trigger.get("delayMinutes").and_then(Value::as_i64).unwrap_or(0);
            if mins > 0 {
                let (h, m) = (mins / 60, mins % 60);
                let span = if h > 0 {
                    if m > 0 { format!("{h}h{m}m") } else { format!("{h}h") }
                } else {
                    format!("{m}m")
                };
                format!("once_delay {span}")
            } else {
                "once_delay —".to_string()
            }
        }
        "daily" => format!("daily {}:{}", pad2(trigger.get("hour").and_then(Value::as_i64)), pad2(trigger.get("minute").and_then(Value::as_i64))),
        "weekly" => {
            let days = trigger.get("weekdays").and_then(Value::as_array).map(|arr| {
                arr.iter().map(|d| match d.as_i64() {
                    Some(0) => "sun".to_string(),
                    Some(1) => "mon".to_string(),
                    Some(2) => "tue".to_string(),
                    Some(3) => "wed".to_string(),
                    Some(4) => "thu".to_string(),
                    Some(5) => "fri".to_string(),
                    Some(6) => "sat".to_string(),
                    Some(other) => other.to_string(),
                    None => "—".to_string(),
                }).collect::<Vec<_>>().join(",")
            }).unwrap_or_else(|| "—".to_string());
            format!("weekly {days}@{}:{}", pad2(trigger.get("hour").and_then(Value::as_i64)), pad2(trigger.get("minute").and_then(Value::as_i64)))
        }
        "monthly" => format!(
            "monthly {}@{}:{}",
            trigger.get("dayOfMonth").and_then(Value::as_i64).map_or_else(|| "—".to_string(), |d| d.to_string()),
            pad2(trigger.get("hour").and_then(Value::as_i64)),
            pad2(trigger.get("minute").and_then(Value::as_i64))
        ),
        _ => {
            if kind.is_empty() { "—".to_string() } else { kind.to_string() }
        }
    }
}

/// Renders a successful RPC result as plain text for `cmd_key`.
pub fn format_result_text(cmd_key: &str, result: &Value, lang: &str) -> String {
    match cmd_key {
        "mail read" | "send" | "read" => {
            return ensure_newline(result.get("output").and_then(Value::as_str).unwrap_or(""));
        }
        "send --next-id" => {
            return format!("{}\n", get_str(result, "coordId").unwrap_or(""));
        }
        "status" => {
            let herdr = result.get("herdr").cloned().unwrap_or(Value::Null);
            let methods = result.get("methods").and_then(Value::as_array).map(|arr| {
                arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")
            }).unwrap_or_default();
            let num = |v: &Value, k: &str| v.get(k).and_then(|x| x.as_i64().or_else(|| x.as_u64().and_then(|u| i64::try_from(u).ok()))).map_or_else(|| "—".to_string(), |n| n.to_string());
            let mut lines = vec![
                format!("ok: {}", result.get("ok").and_then(Value::as_bool).unwrap_or(false)),
                format!("pid: {}", num(result, "pid")),
                format!("socket: {}", get_str(result, "socketPath").unwrap_or("—")),
                format!(
                    "herdr: connected={} seq={} terminals={} reconnects={}",
                    herdr.get("connected").and_then(Value::as_bool).unwrap_or(false),
                    herdr.get("seq").and_then(Value::as_i64).unwrap_or(0),
                    herdr.get("terminalCount").and_then(Value::as_i64).unwrap_or(0),
                    herdr.get("reconnects").and_then(Value::as_i64).unwrap_or(0)
                ),
                format!("methods: {}", if methods.is_empty() { "—".to_string() } else { methods }),
            ];
            if let Some(v) = get_str(result, "version") {
                lines.push(format!("version: {v}"));
            }
            if let Some(s) = get_str(result, "scriptsDir") {
                lines.push(format!("scriptsDir: {s}"));
            }
            if let Some(pv) = result.get("protocolVersion")
                && !pv.is_null() {
                    lines.push(format!("protocolVersion: {}", pv.as_i64().map_or_else(|| pv.to_string(), |n| n.to_string())));
                }
            if let Some(caps) = result.get("capabilities").and_then(Value::as_array) {
                let joined = caps.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
                lines.push(format!("capabilities: {}", if joined.is_empty() { "—".to_string() } else { joined }));
            }
            if let Some(engines) = result.get("engines").and_then(Value::as_object) {
                let names: Vec<&str> = engines.keys().map(String::as_str).collect();
                lines.push(if names.is_empty() {
                    format!("engines: {}", engines.len())
                } else {
                    format!("engines: {} ({})", engines.len(), names.join(", "))
                });
            }
            lines.push(String::new());
            return lines.join("\n");
        }
        "resolve" => {
            let caller = result.get("caller").cloned().unwrap_or(Value::Null);
            let in_hc = caller.get("inHc").and_then(Value::as_bool).unwrap_or(false);
            let unmapped = caller.get("unmapped").and_then(Value::as_bool).unwrap_or(false);
            return [
                format!("projectRoot: {}", get_str(result, "projectRoot").unwrap_or("—")),
                format!("via: {}", get_str(result, "via").unwrap_or("—")),
                format!("role: {}", get_str(&caller, "role").unwrap_or("—")),
                format!("name: {}", get_str(&caller, "name").unwrap_or("—")),
                format!("position: {}", get_str(&caller, "position").unwrap_or("—")),
                format!("hcTerm: {}", get_str(&caller, "hcTerm").unwrap_or("—")),
                format!("inHc: {in_hc}"),
                format!("unmapped: {unmapped}"),
                String::new(),
            ].join("\n");
        }
        "who" => {
            let mut lines = vec![
                format!("mode: {}", result.get("mode").and_then(Value::as_str).unwrap_or("M")),
                locales::t(lang, "result.who.header", &[]),
            ];
            let live = result.get("liveByTerm").cloned().unwrap_or(Value::Null);
            if let Some(members) = result.get("members").and_then(Value::as_array) {
                for m in members {
                    let name = get_str(m, "name").or_else(|| get_str(m, "role")).unwrap_or("—");
                    let position = get_str(m, "position").or_else(|| get_str(m, "role")).unwrap_or("—");
                    let term = get_str(m, "hcTerm").unwrap_or("—");
                    let eff = get_str(m, "hcTerm")
                        .and_then(|t| live.get(t))
                        .and_then(|info| info.get("effectiveState"))
                        .and_then(Value::as_str)
                        .unwrap_or("—");
                    let runtime = m.get("runtime").cloned().unwrap_or(Value::Null);
                    let rc = |k: &str| cell(runtime.get(k).unwrap_or(&Value::Null));
                    lines.push(format!(
                        "{name}\t{position}\t{}\t{term}\t{}\t{}\t{eff}\t{}\t{}\t{}",
                        get_str(m, "engine").unwrap_or("—"),
                        get_str(m, "nativeId").unwrap_or("—"),
                        get_str(m, "status").unwrap_or("—"),
                        rc("model"),
                        rc("effort"),
                        rc("readAt")
                    ));
                }
            }
            if let Some(warnings) = result.get("warnings").and_then(Value::as_array) {
                for w in warnings.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()) {
                    lines.push(w.to_string());
                }
            }
            return format!("{}\n", lines.join("\n"));
        }
        "hc ls" => {
            let terms = result.get("terminals").and_then(Value::as_array).cloned().unwrap_or_default();
            if terms.is_empty() {
                return format!("{}\n", locales::t(lang, "result.hcLs.empty", &[]));
            }
            let mut lines = vec![locales::t(lang, "result.hcLs.header", &[])];
            for t in &terms {
                let pid = t.get("pid").and_then(Value::as_i64).map_or_else(|| "—".to_string(), |n| n.to_string());
                lines.push(format!(
                    "{}\t{}\t{}\t{}\t{pid}\t{}",
                    get_str(t, "address").unwrap_or("—"),
                    get_str(t, "name").unwrap_or("—"),
                    get_str(t, "state").unwrap_or("—"),
                    get_str(t, "effectiveState").unwrap_or("—"),
                    get_str(t, "cwd").unwrap_or("—")
                ));
            }
            return format!("{}\n", lines.join("\n"));
        }
        "hc get" => {
            let t = result.get("terminal").cloned().unwrap_or(Value::Null);
            let pid = |k: &str| t.get(k).and_then(Value::as_i64).map_or_else(|| "—".to_string(), |n| n.to_string());
            let status = t.get("status").and_then(|s| s.get("state")).and_then(Value::as_str).unwrap_or("—");
            return [
                format!("address: {}", get_str(&t, "address").unwrap_or("—")),
                format!("name: {}", get_str(&t, "name").unwrap_or("—")),
                format!("state: {}", get_str(&t, "state").unwrap_or("—")),
                format!("effectiveState: {}", get_str(&t, "effectiveState").unwrap_or("—")),
                format!("pid: {}", pid("pid")),
                format!("fgPid: {}", pid("fgPid")),
                format!("cwd: {}", get_str(&t, "cwd").unwrap_or("—")),
                format!("status: {status}"),
                String::new(),
            ].join("\n");
        }
        "schedule list" => {
            let tasks = result.get("tasks").and_then(Value::as_array).cloned().unwrap_or_default();
            if tasks.is_empty() {
                return format!("{}\n", locales::t(lang, "result.scheduleList.empty", &[]));
            }
            let mut lines = vec![locales::t(lang, "result.scheduleList.header", &[])];
            for t in &tasks {
                let enabled = t.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                let status = locales::t(lang, if enabled { "result.scheduleList.enabled" } else { "result.scheduleList.disabled" }, &[]);
                let name = get_str(t, "name").unwrap_or("—").replace(['\t', '\r', '\n'], " ");
                let last_status = get_str(t, "lastStatus").map(str::to_string).or_else(|| {
                    get_str(t, "lastError").map(|e| locales::t(lang, "result.scheduleList.failed", &[("error", e.to_string())]))
                }).unwrap_or_else(|| "—".to_string());
                lines.push(format!(
                    "{}\t{status}\t{name}\t{}\t{}\t{}\t{last_status}",
                    get_str(t, "id").unwrap_or("—"),
                    get_str(t, "to").unwrap_or("—"),
                    format_schedule_trigger(t.get("trigger").unwrap_or(&Value::Null)),
                    get_str(t, "nextRunAt").unwrap_or("—")
                ));
            }
            return format!("{}\n", lines.join("\n"));
        }
        "schedule add" => {
            let t = result.get("task").filter(|v| v.is_object()).unwrap_or(result);
            return [
                format!("id: {}", get_str(t, "id").unwrap_or("—")),
                format!("name: {}", get_str(t, "name").unwrap_or("—")),
                format!("to: {}", get_str(t, "to").unwrap_or("—")),
                format!("enabled: {}", if t.get("enabled").and_then(Value::as_bool) == Some(false) { "false" } else { "true" }),
                format!("trigger: {}", format_schedule_trigger(t.get("trigger").unwrap_or(&Value::Null))),
                format!("nextRunAt: {}", get_str(t, "nextRunAt").unwrap_or("—")),
                String::new(),
            ].join("\n");
        }
        "schedule enable" | "schedule disable" => {
            let t = result.get("task").filter(|v| v.is_object()).unwrap_or(result);
            let enabled = t.get("enabled").and_then(Value::as_bool).unwrap_or(cmd_key == "schedule enable");
            return [
                format!("id: {}", get_str(t, "id").or_else(|| get_str(result, "id")).unwrap_or("—")),
                format!("enabled: {enabled}"),
                format!("nextRunAt: {}", get_str(t, "nextRunAt").or_else(|| get_str(result, "nextRunAt")).unwrap_or("—")),
                String::new(),
            ].join("\n");
        }
        "schedule run" => {
            let t = result.get("task").cloned().unwrap_or(Value::Null);
            let id = get_str(result, "id").or_else(|| get_str(&t, "id")).unwrap_or("—").to_string();
            let ok = result.get("ok").and_then(Value::as_bool).unwrap_or_else(|| get_str(result, "error").is_none() && get_str(&t, "lastError").is_none());
            let mail_id = get_str(result, "mailId").or_else(|| get_str(&t, "lastMailId")).map(str::to_string);
            let err_msg = get_str(result, "error").or_else(|| get_str(&t, "lastError")).map(str::to_string);
            let mut lines = vec![format!("ok: {ok}"), format!("id: {id}")];
            if let Some(mail_id) = mail_id {
                lines.push(format!("mailId: {mail_id}"));
            }
            if let Some(err_msg) = err_msg {
                lines.push(format!("error: {err_msg}"));
            }
            if let Some(next) = get_str(&t, "nextRunAt").or_else(|| get_str(result, "nextRunAt")) {
                lines.push(format!("nextRunAt: {next}"));
            }
            lines.push(String::new());
            return lines.join("\n");
        }
        "schedule delete" => {
            let id = get_str(result, "id")
                .or_else(|| get_str(result, "deletedId"))
                .or_else(|| result.get("task").and_then(|t| t.get("id")).and_then(Value::as_str))
                .unwrap_or("—");
            let deleted = result.get("deleted").and_then(Value::as_bool).unwrap_or(true);
            return format!("deleted: {deleted}\nid: {id}\n\n");
        }
        _ => {}
    }
    // Generic fallbacks for the native command families.
    if let Some(output) = result.get("output").and_then(Value::as_str)
        && !output.is_empty() {
            return ensure_newline(output);
        }
    if let Some(message) = result.get("message").and_then(Value::as_str)
        && !message.is_empty() {
            return ensure_newline(message);
        }
    if let Some(stdout) = result.get("stdout").and_then(Value::as_str) {
        let stderr = result.get("stderr").and_then(Value::as_str).unwrap_or("");
        let combined = format!("{stdout}{stderr}");
        if !combined.is_empty() {
            return ensure_newline(&combined);
        }
    }
    pretty(result)
}
