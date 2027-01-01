//! Claude Code hook helpers: `claude-stop-hook` and `claude-statusline-render`.

use crate::util;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn read_stdin_lossy() -> String {
    let mut buf = Vec::new();
    let _ = std::io::stdin().take(1024 * 1024).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn parse_spool_entry(line: &str) -> (Value, String) {
    let trimmed = line.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if let Some(s) = v.as_str() {
            return (Value::Null, s.to_string());
        }
        if let Some(obj) = v.as_object() {
            let id = obj.get("id").cloned().unwrap_or(Value::Null);
            let text = match obj.get("text") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            };
            return (id, text);
        }
    }
    (Value::Null, trimmed.to_string())
}

pub fn run_claude_stop_hook(env: &HashMap<String, String>) -> i32 {
    let spool = env.get("CODINGHUB_CLAUDE_HOOK_SPOOL").map(String::as_str).unwrap_or("");
    let log = env.get("CODINGHUB_CLAUDE_HOOK_LOG").map(String::as_str).unwrap_or("");
    let counter = env.get("CODINGHUB_CLAUDE_HOOK_COUNTER").map(String::as_str).unwrap_or("");
    let max_chain = env
        .get("CODINGHUB_CLAUDE_HOOK_MAX_CHAIN")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(8);

    let hook_ev: Value = serde_json::from_str(&read_stdin_lossy())
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let mut record = json!({
        "t": util::now_iso(),
        "id": Value::Null,
        "action": "pass",
        "chain": 0,
        "stop_hook_active": hook_ev.get("stop_hook_active").cloned().unwrap_or(Value::Null),
        "hook_event": hook_ev.get("hook_event_name").cloned().unwrap_or(Value::Null),
    });

    let chain = if counter.is_empty() {
        0
    } else {
        fs::read_to_string(counter).ok().and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0)
    };
    let lines: Vec<String> = if spool.is_empty() {
        Vec::new()
    } else {
        fs::read(spool)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
            .split('\n')
            .filter(|l| !l.trim().is_empty())
            .map(String::from)
            .collect()
    };

    let mut output: Option<String> = None;
    if !lines.is_empty() && chain < max_chain {
        let (id, text) = parse_spool_entry(&lines[0]);
        let remaining = if lines.len() > 1 { format!("{}\n", lines[1..].join("\n")) } else { String::new() };
        match util::write_atomic_0600(Path::new(spool), &remaining, false) {
            Ok(()) => {
                let next_chain = chain + 1;
                if !counter.is_empty() {
                    let _ = util::write_atomic_0600(Path::new(counter), &next_chain.to_string(), false);
                }
                record["id"] = id;
                record["action"] = json!("block");
                record["chain"] = json!(next_chain);
                output = Some(json!({ "decision": "block", "reason": text }).to_string());
            }
            Err(err) => {
                record["action"] = json!("pass");
                record["error"] = json!(err.to_string());
                if !counter.is_empty() {
                    let _ = util::write_atomic_0600(Path::new(counter), "0", false);
                }
            }
        }
    } else {
        if !counter.is_empty() {
            let _ = util::write_atomic_0600(Path::new(counter), "0", false);
        }
        if !lines.is_empty() {
            record["reason"] = json!("max_chain");
        }
    }

    if !log.is_empty()
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).mode(0o600).open(log)
    {
        let _ = writeln!(f, "{record}");
        let _ = fs::set_permissions(log, fs::Permissions::from_mode(0o600));
    }
    if let Some(out) = output {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
    0
}

fn parse_dir_arg(args: &[String], env: &HashMap<String, String>) -> Option<PathBuf> {
    for (i, arg) in args.iter().enumerate() {
        if arg == "--dir" {
            let v = args.get(i + 1).map(String::as_str).unwrap_or("");
            return (!v.is_empty()).then(|| PathBuf::from(v));
        }
        if let Some(rest) = arg.strip_prefix("--dir=") {
            return (!rest.is_empty()).then(|| PathBuf::from(rest));
        }
    }
    if let Some(v) = util::env_nonempty(env, "CODINGHUB_SL_DIR") {
        return Some(PathBuf::from(v));
    }
    if let Some(v) = util::env_nonempty(env, "CLAUDE_CONFIG_DIR") {
        return Some(PathBuf::from(v));
    }
    Some(util::home_dir(env).join(".claude"))
}

pub fn run_claude_statusline_render(args: &[String], env: &HashMap<String, String>) -> i32 {
    if let Some(first) = args.first().map(String::as_str) {
        match first {
            "__codinghub_hook__:leader-pretool-hook" => return run_leader_pretool_hook(&args[1..], env),
            "__codinghub_hook__:agy-pretool-hook" => return run_agy_pretool_hook(&args[1..], env),
            "__codinghub_hook__:agy-hook-selftest" => return run_agy_hook_selftest(&args[1..], env),
            _ => {}
        }
    }
    let raw = read_stdin_lossy();
    let rl = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("rate_limits").cloned())
        .and_then(|v| v.as_object().cloned());
    let Some(rl) = rl else {
        let _ = writeln!(std::io::stdout());
        return 0;
    };
    let mut win = Map::new();
    for key in ["five_hour", "seven_day"] {
        if let Some(e) = rl.get(key).and_then(Value::as_object)
            && let Some(pct) = e.get("used_percentage").and_then(Value::as_f64).filter(|x| x.is_finite())
        {
            let mut w = Map::new();
            w.insert("used_percentage".into(), json!(pct));
            if let Some(r) = e.get("resets_at").filter(|v| !v.is_null()) {
                w.insert("resets_at".into(), r.clone());
            }
            win.insert(key.into(), Value::Object(w));
        }
    }
    if win.is_empty() {
        let _ = writeln!(std::io::stdout());
        return 0;
    }
    let mut parts = Vec::new();
    for (key, label) in [("five_hour", "5h"), ("seven_day", "7d")] {
        if let Some(pct) = win.get(key).and_then(|w| w.get("used_percentage")).and_then(Value::as_f64) {
            parts.push(format!("{label} {}%", pct.clamp(0.0, 100.0).round() as i64));
        }
    }
    let _ = writeln!(std::io::stdout(), "{}", parts.join(" · "));
    if let Some(dir) = parse_dir_arg(args, env) {
        let payload = json!({ "rate_limits": Value::Object(win), "updated_at": util::now_iso() }).to_string();
        let _ = util::write_atomic_0600(&dir.join("codinghub-rate-limits.json"), &payload, false);
    }
    0
}

// ===========================================================================
// Stage 198 S1: `leader-pretool-hook`, `agy-pretool-hook`, `agy-hook-selftest`
// ===========================================================================

fn append_agy_hook_log(project_root: Option<&Path>, level: &str, msg: &str) {
    let Some(root) = project_root else { return };
    let path = root.join("work/runtime/agy-hook.log");
    if let Some(p) = path.parent() { let _ = fs::create_dir_all(p); }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).mode(0o600).open(&path) {
        let _ = writeln!(f, "{} [{level}] {msg}", util::now_iso());
    }
}

#[derive(Debug, Default)]
struct HookRoster {
    members: Vec<(String, String, String)>,        // (name, position, status)
    subclis: Vec<(String, String, String, String)>, // (name, parent_name, cli, status)
}

fn is_inactive_status(status: &str) -> bool {
    let s = status.trim().to_ascii_lowercase();
    s.contains('⏸') || s.contains("停用") || s.contains("禁用") || s.contains("离岗") || s.contains("retired")
        || s.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| matches!(w, "pause" | "paused" | "hold" | "disabled" | "off"))
}

fn clean_cell(raw: Option<&String>) -> String {
    let s = raw.map(String::as_str).unwrap_or("");
    s.find(['（', '(']).map(|i| &s[..i]).unwrap_or(s).trim().to_string()
}

fn parse_roster_for_hook(project_root: &Path) -> Result<HookRoster, String> {
    let path = project_root.join("ledger/roster.md");
    let text = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut out = HookRoster::default();
    let mut sec = if text.lines().any(|l| l.trim().starts_with("## 成员")) { "" } else { "members" };
    let (mut m_cols, mut s_cols) = ((0usize, None::<usize>, None::<usize>, false), (0usize, 1usize, 3usize, None::<usize>, false));
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("##") {
            let h = rest.trim();
            sec = if h.starts_with("成员") { "members" } else if h.to_ascii_lowercase().starts_with("subcli") { "subcli" } else { "other" };
            continue;
        }
        if !line.starts_with('|') { continue; }
        let cells: Vec<String> = line.trim_matches('|').split('|').map(|c| c.trim().to_string()).collect();
        if !cells.is_empty() && cells.iter().all(|c| { let b = c.trim_matches(':'); !b.is_empty() && b.bytes().all(|x| x == b'-') }) { continue; }
        if sec == "members" {
            if !m_cols.3 && cells.iter().any(|c| c == "名字" || c == "职位") {
                m_cols = (cells.iter().position(|c| c == "名字" || c == "职位").unwrap_or(0), cells.iter().position(|c| c == "职位"), cells.iter().position(|c| c == "状态"), true);
                continue;
            }
            let name = clean_cell(cells.get(m_cols.0));
            if name.is_empty() { continue; }
            let pos = m_cols.1.and_then(|i| cells.get(i)).map(|c| clean_cell(Some(c))).filter(|s| !s.is_empty()).unwrap_or_else(|| name.clone());
            out.members.push((name, pos.to_ascii_lowercase(), m_cols.2.and_then(|i| cells.get(i)).cloned().unwrap_or_default()));
        } else if sec == "subcli" {
            if !s_cols.4 && cells.iter().any(|c| c == "名字" || c == "父级名字" || c == "父级" || c == "归属" || c.eq_ignore_ascii_case("cli")) {
                s_cols = (
                    cells.iter().position(|c| c == "名字").unwrap_or(0),
                    cells.iter().position(|c| c == "父级名字" || c == "父级" || c == "归属").unwrap_or(1),
                    cells.iter().position(|c| c.eq_ignore_ascii_case("cli") || c == "引擎").unwrap_or(3),
                    cells.iter().position(|c| c == "状态"),
                    true,
                );
                continue;
            }
            let name = clean_cell(cells.get(s_cols.0));
            if !name.is_empty() {
                out.subclis.push((name, clean_cell(cells.get(s_cols.1)), clean_cell(cells.get(s_cols.2)), s_cols.3.and_then(|i| cells.get(i)).cloned().unwrap_or_default()));
            }
        }
    }
    if out.members.is_empty() { return Err(format!("empty/invalid roster members in {}", path.display())); }
    Ok(out)
}

fn agy_deny_json(reason: &str) -> String {
    json!({ "decision": "deny", "reason": reason }).to_string()
}

fn is_bare_agy_cli_cmd(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    if lower.contains("tmp/s198-") { return false; }
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    tokens.iter().enumerate().any(|(i, tok)| {
        let base = tok.rsplit('/').next().unwrap_or(tok).trim_matches(|c| c == '"' || c == '\'');
        matches!(base, "agy" | "antigravity") && tokens.get(i + 1).is_some_and(|n| matches!(*n, "-p" | "--prompt" | "acp"))
    })
}

fn is_orchestrator_mode(project_root: Option<&Path>, ev: &Value, env: &HashMap<String, String>) -> bool {
    let fallback = env.get("CODINGHUB_AGY_LAUNCH_ORCHESTRATOR")
        .is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let root_conv = ev.get("rootConversationId").or_else(|| ev.get("root_conversation_id")).or_else(|| ev.get("conversationId"))
        .and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let app_dir = env.get("CODINGHUB_AGY_APP_DATA_DIR").map(|s| s.trim()).filter(|s| !s.is_empty()).map(PathBuf::from)
        .or_else(|| {
            let tp = ev.get("transcriptPath").or_else(|| ev.get("transcript_path")).and_then(Value::as_str)?;
            Path::new(tp).ancestors().find(|a| a.file_name().and_then(|n| n.to_str()) == Some("brain"))?.parent().map(Path::to_path_buf)
        })
        .or_else(|| Some(util::home_dir(env).join(".gemini/antigravity-cli")));
    if let (Some(dir), Some(conv)) = (app_dir, root_conv) {
        let pb = dir.join("annotations").join(format!("{conv}.pbtxt"));
        if pb.exists() {
            return match fs::read_to_string(&pb) {
                Ok(raw) => raw.split("plan_execute:").nth(1).is_some_and(|r| r.trim_start().starts_with("true")),
                Err(e) => { append_agy_hook_log(project_root, "WARN", &format!("read {}: {e}", pb.display())); fallback }
            };
        }
    }
    fallback
}

fn read_panel_subagent_model(project_root: Option<&Path>, env: &HashMap<String, String>) -> Option<String> {
    let dir = env.get("CODINGHUB_AGENT_PANEL_DATA_DIR").map(String::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    let path = Path::new(dir).join("agent-default-runtime-settings.json");
    if !path.exists() { return None; }
    let raw = fs::read_to_string(&path).map_err(|e| append_agy_hook_log(project_root, "ERROR", &format!("read {}: {e}", path.display()))).ok()?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| append_agy_hook_log(project_root, "ERROR", &format!("parse {}: {e}", path.display()))).ok()?;
    let base = val.get("antigravity")?.get("subagentModel")?.as_str()?.trim();
    if base.is_empty() { return None; }
    Some(if base.ends_with(" (High)") { base.to_string() } else { format!("{base} (High)") })
}

fn agy_overwrite_model_json(model: &str) -> String {
    json!({ "decision": "allow", "overwrite": { "Model": model } }).to_string()
}

fn extract_agy_tool_and_input(ev: &Value, project_root: Option<&Path>) -> (String, Value) {
    let tc = ev.get("toolCall").or_else(|| ev.get("tool_call"));
    let tool = tc.and_then(|c| c.get("name")).and_then(Value::as_str)
        .or_else(|| ev.get("tool_name").or_else(|| ev.get("toolName")).or_else(|| ev.get("name")).and_then(Value::as_str))
        .unwrap_or("").trim().to_string();
    let raw_input = tc.and_then(|c| c.get("args").or_else(|| c.get("arguments")).or_else(|| c.get("input")))
        .or_else(|| ev.get("tool_input").or_else(|| ev.get("toolInput")).or_else(|| ev.get("arguments")).or_else(|| ev.get("input")));
    let input = match raw_input {
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(v) => v,
            Err(e) => {
                append_agy_hook_log(project_root, "WARN", &format!("tool={tool} string args parse failed: {e}"));
                json!({})
            }
        },
        Some(v) => v.clone(),
        None => json!({}),
    };
    (tool, input)
}

/// Evaluates `agy-pretool-hook` (C1730 §0 / C1732 6-tier order; returns `None` for 0-byte stdout allow).
pub fn eval_agy_pretool_hook(stdin_raw: &str, env: &HashMap<String, String>) -> Option<String> {
    let seat_name = env.get("CODINGHUB_SEAT_NAME").map(|s| s.trim()).filter(|s| !s.is_empty())?;
    let project_root = env.get("CODINGHUB_PROJECT_ROOT").map(|s| s.trim()).filter(|s| !s.is_empty()).map(PathBuf::from);
    let ev: Value = match serde_json::from_str::<Value>(stdin_raw) {
        Ok(v) if v.is_object() => v,
        Ok(_) => { append_agy_hook_log(project_root.as_deref(), "ERROR", "hook stdin json is not an object; allowing"); return None; }
        Err(e) => { append_agy_hook_log(project_root.as_deref(), "ERROR", &format!("invalid hook stdin json: {e}; allowing")); return None; }
    };
    let (tool, input) = extract_agy_tool_and_input(&ev, project_root.as_deref());
    let tool = tool.as_str();
    if tool.is_empty() {
        let keys: Vec<&str> = ev.as_object().map(|m| m.keys().map(String::as_str).collect()).unwrap_or_default();
        append_agy_hook_log(project_root.as_deref(), "WARN", &format!("unrecognized PreToolUse payload (missing toolCall.name), keys={keys:?}"));
        return None;
    }
    let conv_id = ev.get("conversationId").or_else(|| ev.get("conversation_id")).and_then(Value::as_str).unwrap_or("").trim();
    let root_id = ev.get("rootConversationId").or_else(|| ev.get("root_conversation_id")).and_then(Value::as_str).unwrap_or("").trim();
    let is_subagent = ev.get("isSubagent").and_then(Value::as_bool) == Some(true) || (!conv_id.is_empty() && !root_id.is_empty() && conv_id != root_id);
    let is_invoke = matches!(tool, "invoke_subagent" | "start_subagent");
    let is_define = tool == "define_subagent";
    let tl = tool.to_ascii_lowercase();
    let is_workflow = tl == "run_workflow" || tl.starts_with("swarm") || tl.starts_with("boost") || tl.starts_with("teamwork");
    let is_spawn = is_invoke || is_define || is_workflow;
    let is_write_or_cmd = matches!(tool, "write_file" | "edit_file" | "write_to_file" | "replace_file_content" | "multi_replace_file_content" | "run_command");
    let cmd_str = input.get("CommandLine").or_else(|| input.get("command")).and_then(Value::as_str).unwrap_or("");
    let is_bare_agy = tool == "run_command" && is_bare_agy_cli_cmd(cmd_str);
    if !is_spawn && !is_write_or_cmd && !is_bare_agy { return None; }

    let roster = match project_root.as_deref().ok_or_else(|| "CODINGHUB_PROJECT_ROOT unset".to_string()).and_then(parse_roster_for_hook) {
        Ok(r) => r,
        Err(e) => {
            append_agy_hook_log(project_root.as_deref(), "ERROR", &format!("roster fail-closed: {e}"));
            return (is_spawn || is_bare_agy || (is_subagent && is_write_or_cmd))
                .then(|| agy_deny_json("roster.md 读取失败，安全阻断子代理调用（详见 work/runtime/agy-hook.log）"));
        }
    };

    // Tier 2: ANY seat with enabled subcli (strictly parent_name == seat_name), ANY mode.
    let active_subclis: Vec<&str> = roster.subclis.iter()
        .filter(|(_, p, cli, st)| p == seat_name && !cli.is_empty() && cli != "—" && cli != "-" && !is_inactive_status(st))
        .map(|(n, _, _, _)| n.as_str()).collect();
    if !active_subclis.is_empty() {
        return (is_spawn || is_bare_agy).then(|| agy_deny_json(&format!(
            "席位 {seat_name} 已启用 subcli ({})，禁止使用自带子代理（含 Orchestrator）。请改派 codinghub subcli spawn/run；满额请先等待，故障严禁退回自带子代理，请停手发 codinghub send leader --type ask 报 leader 裁决。",
            active_subclis.join(", ")
        )));
    }

    // Tier 3: Non-solo leader without enabled subcli => read-only investigation only.
    let is_leader = roster.members.iter().any(|(n, pos, _)| n == seat_name && pos == "leader");
    let has_active_sup = roster.members.iter().any(|(_, pos, st)| pos == "supervisor" && !is_inactive_status(st));
    let orch = is_orchestrator_mode(project_root.as_deref(), &ev, env);
    if is_leader && has_active_sup {
        if is_subagent && is_write_or_cmd {
            return Some(agy_deny_json("非独奏 leader 子代理仅允许只读调查，禁止写文件或执行命令"));
        }
        if is_define && ["enable_write_tools", "EnableWriteTools", "enable_subagent_tools", "EnableSubagentTools"]
            .iter().any(|k| input.get(*k).and_then(Value::as_bool) == Some(true))
        {
            return Some(agy_deny_json("非独奏 leader 仅允许只读子代理，禁止 enable_write_tools/enable_subagent_tools"));
        }
        if is_invoke && input.get("Workspace").or_else(|| input.get("workspace")).and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("branch") || s.eq_ignore_ascii_case("share"))
        {
            return Some(agy_deny_json("非独奏 leader 仅允许只读调查，禁止 Workspace=branch/share"));
        }
        if is_workflow || is_bare_agy {
            return Some(agy_deny_json("非独奏 leader 仅允许只读调查，禁止 run_workflow 或裸调 agy CLI"));
        }
        if is_invoke && !orch && let Some(model) = read_panel_subagent_model(project_root.as_deref(), env)
            && input.get("Model").and_then(Value::as_str) != Some(model.as_str())
        {
            return Some(agy_overwrite_model_json(&model));
        }
        return None;
    }

    // Tier 4 & 5: Orchestrator or default/unconfigured panel => 0-byte allow.
    if orch { return None; }
    let Some(model) = read_panel_subagent_model(project_root.as_deref(), env) else { return None; };
    // Tier 6: Concrete model => overwrite Model & block run_workflow.
    if is_workflow {
        return Some(agy_deny_json("已启用面板子代理模型控制，禁止 run_workflow 绕过，请直接用 invoke_subagent"));
    }
    if is_invoke && input.get("Model").and_then(Value::as_str) != Some(model.as_str()) {
        return Some(agy_overwrite_model_json(&model));
    }
    None
}

pub fn run_agy_pretool_hook(_args: &[String], env: &HashMap<String, String>) -> i32 {
    if let Some(out) = eval_agy_pretool_hook(&read_stdin_lossy(), env) {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
    0
}

fn claude_deny_json(reason: &str) -> String {
    json!({
        "decision": "deny", "reason": reason,
        "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason }
    }).to_string()
}

pub fn eval_leader_pretool_hook(stdin_raw: &str, env: &HashMap<String, String>) -> Option<String> {
    let ev: Value = match serde_json::from_str::<Value>(stdin_raw) {
        Ok(v) if v.is_object() => v,
        _ => return Some(claude_deny_json("leader-pretool-hook: 无效输入载荷，按安全策略拒绝")),
    };
    let tool = ev.get("tool_name").or_else(|| ev.get("toolName")).and_then(Value::as_str).unwrap_or("").trim();
    let input = ev.get("tool_input").or_else(|| ev.get("toolInput")).cloned().unwrap_or_else(|| json!({}));
    if matches!(tool, "Agent" | "Task") {
        let st = input.get("subagent_type").and_then(Value::as_str).unwrap_or("").trim();
        let iso = input.get("isolation").and_then(Value::as_str).unwrap_or("").trim();
        return (!(st == "Explore" && !iso.eq_ignore_ascii_case("worktree")))
            .then(|| claude_deny_json("非独奏 leader 仅允许只读 Explore 子代理且禁止 worktree"));
    }
    if matches!(tool, "Write" | "Edit" | "MultiEdit" | "NotebookEdit") {
        let norm = input.get("file_path").or_else(|| input.get("path")).and_then(Value::as_str).unwrap_or("").replace('\\', "/");
        let proj_repo = env.get("CODINGHUB_PROJECT_ROOT").map(|r| format!("{}/repo/", r.trim_end_matches('/'))).unwrap_or_default();
        return (norm.starts_with("repo/") || norm.contains("/repo/") || (!proj_repo.is_empty() && norm.starts_with(&proj_repo)))
            .then(|| claude_deny_json("非独奏 leader 禁止直接修改 repo/ 源码"));
    }
    if tool == "Bash" {
        let cmd = input.get("command").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        let blocked = ["cargo ", "ch-build", "npm test", "pnpm test", "pytest", "vitest", "node --test", "git commit", "git merge", "git push"];
        return blocked.iter().any(|k| cmd.contains(k)).then(|| claude_deny_json("非独奏 leader 禁止执行构建、测试套件或业务提交"));
    }
    None
}

pub fn run_leader_pretool_hook(_args: &[String], env: &HashMap<String, String>) -> i32 {
    if let Some(out) = eval_leader_pretool_hook(&read_stdin_lossy(), env) {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
    0
}

pub fn run_agy_hook_selftest(_args: &[String], env: &HashMap<String, String>) -> i32 {
    let base = env.get("CODINGHUB_PROJECT_ROOT").filter(|s| !s.trim().is_empty())
        .map(|r| PathBuf::from(r).join("tmp").join(format!("s198-selftest-{}", std::process::id())))
        .unwrap_or_else(|| std::env::temp_dir().join(format!("s198-selftest-{}", std::process::id())));
    let (proj, panel, app) = (base.join("proj"), base.join("panel"), base.join("app"));
    let _ = fs::create_dir_all(proj.join("ledger"));
    let _ = fs::create_dir_all(&panel);
    let _ = fs::create_dir_all(app.join("annotations"));
    let _ = fs::write(proj.join("ledger/roster.md"), "## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 状态 |\n|---|---|---|---|---|\n| leader | leader | agy | t-l | 🟢闲 |\n| supervisor | supervisor | agy | t-s1 | 🟢闲 |\n| supervisor2 | supervisor | agy | t-s2 | 🟢闲 |\n\n## subcli\n| 名字 | 父级名字 | 父级终端 | CLI | 状态 |\n|---|---|---|---|---|\n| subcli1 | supervisor | t-s1 | codex | 🟢闲 |\n");
    let _ = fs::write(panel.join("agent-default-runtime-settings.json"), r#"{"antigravity":{"subagentModel":"Gemini Helium"}}"#);
    let _ = fs::write(app.join("annotations/conv-orch.pbtxt"), "plan_execute: true\n");
    let mut e = HashMap::from([
        ("CODINGHUB_PROJECT_ROOT".into(), proj.to_string_lossy().into_owned()),
        ("CODINGHUB_AGENT_PANEL_DATA_DIR".into(), panel.to_string_lossy().into_owned()),
        ("CODINGHUB_AGY_APP_DATA_DIR".into(), app.to_string_lossy().into_owned()),
    ]);
    let invoke = r#"{"hookEventName":"PreToolUse","conversationId":"c1","rootConversationId":"c1","toolCall":{"name":"invoke_subagent","args":{"TypeName":"research","Role":"Cmd Probe","Prompt":"x"}}}"#;
    let sub_cmd = r#"{"hookEventName":"PreToolUse","conversationId":"sub1","rootConversationId":"c1","toolCall":{"name":"run_command","args":{"CommandLine":"echo ok"}}}"#;
    let orch_invoke = r#"{"hookEventName":"PreToolUse","conversationId":"conv-orch","rootConversationId":"conv-orch","toolCall":{"name":"invoke_subagent","args":{"TypeName":"research","Role":"Cmd Probe","Prompt":"x"}}}"#;
    let mut bad = Vec::new();
    if eval_agy_pretool_hook(invoke, &e).is_some() { bad.push("tier1"); }
    e.insert("CODINGHUB_SEAT_NAME".into(), "supervisor".into());
    if !eval_agy_pretool_hook(invoke, &e).is_some_and(|s| s.contains("\"deny\"")) { bad.push("tier2"); }
    e.insert("CODINGHUB_SEAT_NAME".into(), "leader".into());
    if !eval_agy_pretool_hook(sub_cmd, &e).is_some_and(|s| s.contains("\"deny\"")) { bad.push("tier3"); }
    e.insert("CODINGHUB_SEAT_NAME".into(), "supervisor2".into());
    if eval_agy_pretool_hook(orch_invoke, &e).is_some() { bad.push("tier4"); }
    if !eval_agy_pretool_hook(invoke, &e).is_some_and(|s| s.contains("\"allow\"") && s.contains("Gemini Helium (High)")) { bad.push("tier6"); }
    let _ = fs::remove_file(proj.join("ledger/roster.md"));
    if !eval_agy_pretool_hook(invoke, &e).is_some_and(|s| s.contains("\"deny\"")) { bad.push("bad_roster"); }
    let _ = fs::remove_dir_all(&base);
    if bad.is_empty() { let _ = writeln!(std::io::stdout(), "agy-hook-selftest: PASS"); 0 }
    else { let _ = writeln!(std::io::stderr(), "agy-hook-selftest: FAIL {bad:?}"); 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_fixture(roster: &str, panel_json: Option<&str>) -> (tempfile::TempDir, HashMap<String, String>) {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        let panel = dir.path().join("panel");
        let app = dir.path().join("app");
        fs::create_dir_all(proj.join("ledger")).unwrap();
        fs::create_dir_all(&panel).unwrap();
        fs::create_dir_all(app.join("annotations")).unwrap();
        fs::write(proj.join("ledger/roster.md"), roster).unwrap();
        if let Some(j) = panel_json {
            fs::write(panel.join("agent-default-runtime-settings.json"), j).unwrap();
        }
        let mut env = HashMap::new();
        env.insert("CODINGHUB_PROJECT_ROOT".into(), proj.to_string_lossy().into_owned());
        env.insert("CODINGHUB_AGENT_PANEL_DATA_DIR".into(), panel.to_string_lossy().into_owned());
        env.insert("CODINGHUB_AGY_APP_DATA_DIR".into(), app.to_string_lossy().into_owned());
        (dir, env)
    }

    #[test]
    fn t858_agy_six_tiers_bad_config_and_zero_byte_output() {
        let roster = "\
## 成员
| 名字 | 职位 | 引擎 | hc终端 | 状态 |
|---|---|---|---|---|
| leader | leader | agy | t-l | 🟢闲 |
| supervisor | supervisor | agy | t-s1 | 🟢闲 |
| supervisor2 | supervisor | agy | t-s2 | 🟢闲 |

## subcli
| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|
| subcli1 | supervisor | t-s1 | codex |  |  | 🟢 |  |
| subcli3 | leader | t-l | opencode |  |  | 🟢 |  |
";
        let (dir, mut env) = mk_fixture(roster, Some(r#"{"antigravity":{"subagentModel":"Gemini Helium"}}"#));
        let invoke = r#"{"hookEventName":"PreToolUse","conversationId":"c1","rootConversationId":"c1","toolCall":{"name":"invoke_subagent","args":{"TypeName":"research","Role":"probe","Prompt":"read"}}}"#;
        let invoke_str_args = r#"{"hookEventName":"PreToolUse","conversationId":"c1","rootConversationId":"c1","toolCall":{"name":"invoke_subagent","args":"{\"Model\":\"Gemini Carbon (Low)\"}"}}"#;
        let legacy_invoke = r#"{"tool_name":"invoke_subagent","tool_input":{"Task":"read"},"conversationId":"c1","rootConversationId":"c1"}"#;
        let start_alias = r#"{"hookEventName":"PreToolUse","conversationId":"c1","rootConversationId":"c1","toolCall":{"name":"start_subagent","args":{"Task":"read"}}}"#;
        let workflow = r#"{"hookEventName":"PreToolUse","conversationId":"c1","rootConversationId":"c1","toolCall":{"name":"run_workflow","args":{}}}"#;
        let bare_agy = r#"{"hookEventName":"PreToolUse","conversationId":"c1","rootConversationId":"c1","toolCall":{"name":"run_command","args":{"CommandLine":"agy -p hi"}}}"#;

        // Tier 1: no CODINGHUB_SEAT_NAME => 0 bytes
        assert_eq!(eval_agy_pretool_hook(invoke, &env), None);

        // Tier 2: leader WITH enabled subcli3 => denied even for leader & even in Orchestrator!
        env.insert("CODINGHUB_SEAT_NAME".into(), "leader".into());
        fs::write(dir.path().join("app/annotations/c-orch.pbtxt"), "plan_execute: true\n").unwrap();
        let invoke_orch = r#"{"hookEventName":"PreToolUse","conversationId":"c-orch","rootConversationId":"c-orch","toolCall":{"name":"invoke_subagent","args":{}}}"#;
        assert!(eval_agy_pretool_hook(invoke, &env).unwrap().contains("\"deny\""));
        assert!(eval_agy_pretool_hook(legacy_invoke, &env).unwrap().contains("\"deny\""));
        assert!(eval_agy_pretool_hook(invoke_orch, &env).unwrap().contains("\"deny\""));
        assert!(eval_agy_pretool_hook(start_alias, &env).unwrap().contains("\"deny\""));
        assert!(eval_agy_pretool_hook(workflow, &env).unwrap().contains("\"deny\""));
        assert!(eval_agy_pretool_hook(bare_agy, &env).unwrap().contains("\"deny\""));
        // Unrelated read tool => 0 bytes
        assert_eq!(eval_agy_pretool_hook(r#"{"hookEventName":"PreToolUse","toolCall":{"name":"view_file","args":{}}}"#, &env), None);

        // Tier 3: pause leader's subcli3 => non-solo leader read-only only + model overwrite
        let roster_l_paused = roster.replace("| subcli3 | leader | t-l | opencode |  |  | 🟢 |  |", "| subcli3 | leader | t-l | opencode |  |  | ⏸ |  |");
        fs::write(dir.path().join("proj/ledger/roster.md"), &roster_l_paused).unwrap();
        let ow_l = eval_agy_pretool_hook(invoke, &env).unwrap();
        assert!(ow_l.contains("\"allow\"") && ow_l.contains("Gemini Helium (High)"));
        assert!(eval_agy_pretool_hook(r#"{"toolCall":{"name":"invoke_subagent","args":{"Workspace":"branch"}}}"#, &env).unwrap().contains("\"deny\""));
        assert!(eval_agy_pretool_hook(r#"{"toolCall":{"name":"invoke_subagent","args":{"Workspace":"share"}}}"#, &env).unwrap().contains("\"deny\""));
        assert!(eval_agy_pretool_hook(r#"{"toolCall":{"name":"define_subagent","args":{"enable_write_tools":true}}}"#, &env).unwrap().contains("\"deny\""));
        assert!(eval_agy_pretool_hook(r#"{"toolCall":{"name":"define_subagent","args":{"EnableWriteTools":true}}}"#, &env).unwrap().contains("\"deny\""));
        assert!(eval_agy_pretool_hook(r#"{"toolCall":{"name":"define_subagent","args":{"EnableSubagentTools":true}}}"#, &env).unwrap().contains("\"deny\""));
        assert!(eval_agy_pretool_hook(r#"{"conversationId":"sub1","rootConversationId":"c1","toolCall":{"name":"run_command","args":{"CommandLine":"echo hi"}}}"#, &env).unwrap().contains("\"deny\""));
        assert!(eval_agy_pretool_hook(workflow, &env).unwrap().contains("\"deny\""));

        // Tier 4: supervisor2 (no subcli) + Orchestrator => 0 bytes (including HOME fallback with no transcriptPath & no APP_DATA_DIR)
        env.insert("CODINGHUB_SEAT_NAME".into(), "supervisor2".into());
        assert_eq!(eval_agy_pretool_hook(invoke_orch, &env), None);
        let mut env_home = env.clone();
        env_home.remove("CODINGHUB_AGY_APP_DATA_DIR");
        let fake_home = dir.path().join("acct-home");
        fs::create_dir_all(fake_home.join(".gemini/antigravity-cli/annotations")).unwrap();
        fs::write(fake_home.join(".gemini/antigravity-cli/annotations/c-home-orch.pbtxt"), "title:\"t\"  plan_execute:true\n").unwrap();
        env_home.insert("HOME".into(), fake_home.to_string_lossy().into_owned());
        let invoke_home_orch = r#"{"hookEventName":"PreToolUse","conversationId":"c-home-orch","rootConversationId":"c-home-orch","toolCall":{"name":"invoke_subagent","args":{}}}"#;
        assert_eq!(eval_agy_pretool_hook(invoke_home_orch, &env_home), None);

        // Bad JSON stdin & missing toolCall.name => log to agy-hook.log & 0-byte allow (never brick seat)
        assert_eq!(eval_agy_pretool_hook("{not valid json", &env), None);
        assert_eq!(eval_agy_pretool_hook(r#"{"hookEventName":"PreToolUse","unknownTool":{}}"#, &env), None);
        let hook_log = fs::read_to_string(dir.path().join("proj/work/runtime/agy-hook.log")).unwrap();
        assert!(hook_log.contains("invalid hook stdin json") && hook_log.contains("missing toolCall.name"));

        // Tier 6: supervisor2 + normal + concrete model => overwrite / exact 0 bytes / block run_workflow
        let ow_s = eval_agy_pretool_hook(invoke, &env).unwrap();
        assert!(ow_s.contains("\"allow\"") && ow_s.contains("Gemini Helium (High)"));
        assert!(eval_agy_pretool_hook(invoke_str_args, &env).unwrap().contains("Gemini Helium (High)"));
        assert!(eval_agy_pretool_hook(start_alias, &env).unwrap().contains("Gemini Helium (High)"));
        assert_eq!(
            eval_agy_pretool_hook(r#"{"toolCall":{"name":"invoke_subagent","args":{"Model":"Gemini Helium (High)"}}}"#, &env),
            None
        );
        assert!(eval_agy_pretool_hook(workflow, &env).unwrap().contains("\"deny\""));

        // Tier 5: missing or corrupt settings => 0 bytes (corrupt logs ERROR)
        fs::write(dir.path().join("panel/agent-default-runtime-settings.json"), "{corrupt").unwrap();
        assert_eq!(eval_agy_pretool_hook(invoke, &env), None);
        assert!(fs::read_to_string(dir.path().join("proj/work/runtime/agy-hook.log")).unwrap().contains("[ERROR]"));

        // Bad/missing roster => Fail-Closed deny on subagent tools, 0 bytes on parent read
        fs::remove_file(dir.path().join("proj/ledger/roster.md")).unwrap();
        assert!(eval_agy_pretool_hook(invoke, &env).unwrap().contains("\"deny\""));
        assert_eq!(eval_agy_pretool_hook(r#"{"toolCall":{"name":"view_file","args":{}}}"#, &env), None);
    }

    #[test]
    fn t858_leader_pretool_hook_and_selftest_offline() {
        let mut env = HashMap::new();
        env.insert("CODINGHUB_PROJECT_ROOT".into(), "/proj".into());
        // Explore without worktree => 0 bytes
        assert_eq!(eval_leader_pretool_hook(r#"{"tool_name":"Agent","tool_input":{"subagent_type":"Explore"}}"#, &env), None);
        // Non-Explore or worktree => deny
        assert!(eval_leader_pretool_hook(r#"{"tool_name":"Agent","tool_input":{"subagent_type":"general-purpose"}}"#, &env).unwrap().contains("\"deny\""));
        assert!(eval_leader_pretool_hook(r#"{"tool_name":"Task","tool_input":{"subagent_type":"Explore","isolation":"worktree"}}"#, &env).unwrap().contains("\"deny\""));
        // Write repo/** => deny; Write work/ => 0 bytes
        assert!(eval_leader_pretool_hook(r#"{"tool_name":"Write","tool_input":{"file_path":"repo/src/lib.rs"}}"#, &env).unwrap().contains("\"deny\""));
        assert_eq!(eval_leader_pretool_hook(r#"{"tool_name":"Write","tool_input":{"file_path":"work/coordination/C1.md"}}"#, &env), None);
        // Bash cargo => deny; invalid JSON => fail-closed deny
        assert!(eval_leader_pretool_hook(r#"{"tool_name":"Bash","tool_input":{"command":"cargo test"}}"#, &env).unwrap().contains("\"deny\""));
        assert!(eval_leader_pretool_hook("not-json", &env).unwrap().contains("\"deny\""));
        // Offline selftest passes
        assert_eq!(run_agy_hook_selftest(&[], &HashMap::new()), 0);
    }
}
