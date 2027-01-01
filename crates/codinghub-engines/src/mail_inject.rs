use crate::spec::{load_raw_engines_json, resolve_scripts_dir};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

const BUNDLED_OPENCODE_PLUGIN_INDEX_TS: &str =
    include_str!("../../../scripts/mail/channels/assets/opencode-plugin-index.ts");

const AGY_WATCH_RESTART_PROMPT: &str = "立即使用后台运行工具 run_command（必须设 IsDaemon=true、WaitMsBeforeAsync=500，异步、不等待）执行一次：\"$CODINGHUB_WATCH_SCRIPT\"。该守望幂等，已在运行会自动退出，绝不重复堆积；启动后立刻结束本回合待命，不执行其他操作。";

const VALID_LAUNCH_PATHS: &[&str] = &["panel", "revive", "rotate"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailInjectFile {
    pub path: String,
    pub content: String,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MailInjectPlan {
    pub ok: bool,
    pub engine: String,
    pub launch_path: String,
    pub channels: Vec<String>,
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub files: Vec<MailInjectFile>,
    pub strip_flags: Vec<String>,
    pub restart_argv: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct MailInjectOptions {
    pub seat_key: Option<String>,
    pub project_root: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub pane_wrapped: bool,
    pub engines_json_override: Option<PathBuf>,
    pub scripts_dir_override: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub user_home: Option<PathBuf>,
}

impl MailInjectOptions {
    pub fn for_panel(seat_key: &str, cwd: &Path, data_dir: &Path, user_home: &Path) -> Self {
        Self {
            seat_key: Some(seat_key.to_string()),
            project_root: None,
            cwd: Some(cwd.to_path_buf()),
            pane_wrapped: true,
            engines_json_override: None,
            scripts_dir_override: None,
            data_dir: Some(data_dir.to_path_buf()),
            user_home: Some(user_home.to_path_buf()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MailInjectContext {
    pub project_root: Option<PathBuf>,
    pub seat_key: Option<String>,
}

#[derive(Debug, Clone)]
struct RosterMemberRow {
    name: String,
    position: String,
    hc_term: String,
    status: String,
}

#[derive(Debug, Default)]
struct ChannelInjectOutput {
    argv: Vec<String>,
    env: Vec<(String, String)>,
    files: Vec<MailInjectFile>,
}

fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        clean_path(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        clean_path(&cwd.join(path))
    } else {
        clean_path(path)
    }
}

fn clean_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn find_mail_inject_project_root(start_dir: &Path) -> Option<PathBuf> {
    let mut dir = absolutize(start_dir);
    loop {
        if dir.join("ledger").join("roster.md").exists() {
            return Some(dir);
        }
        let parent = dir.parent()?;
        if parent == dir {
            return None;
        }
        dir = parent.to_path_buf();
    }
}

fn split_roster_cells(line: &str) -> Vec<String> {
    let trimmed = line
        .strip_prefix('|')
        .unwrap_or(line);
    let trimmed = trimmed.strip_suffix('|').unwrap_or(trimmed);
    trimmed.split('|').map(|c| c.trim().to_string()).collect()
}

fn is_roster_separator_row(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|cell| {
            if cell.is_empty() {
                return true;
            }
            let bytes = cell.as_bytes();
            let mut start = 0;
            let mut end = bytes.len();
            if bytes.first() == Some(&b':') {
                start += 1;
            }
            if end > start && bytes[end - 1] == b':' {
                end -= 1;
            }
            end > start && bytes[start..end].iter().all(|&b| b == b'-')
        })
}

fn is_roster_member_header(cells: &[String]) -> bool {
    let first = cells.first().map(String::as_str).unwrap_or("");
    first == "名字"
        || first == "职位"
        || (cells.iter().any(|c| c == "名字") && cells.iter().any(|c| c == "引擎"))
        || (cells.iter().any(|c| c == "职位") && cells.iter().any(|c| c == "引擎"))
}

fn normalize_roster_cell(cell: Option<&String>) -> String {
    let raw = cell.map(String::as_str).unwrap_or("");
    let cut = raw
        .find(['（', '('])
        .map(|idx| &raw[..idx])
        .unwrap_or(raw);
    cut.trim().to_string()
}

fn is_members_heading(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("##") else {
        return false;
    };
    let rest = rest.trim_start();
    if let Some(after) = rest.strip_prefix("成员") {
        after.is_empty()
            || after.starts_with(char::is_whitespace)
            || after.starts_with('（')
            || after.starts_with('(')
    } else {
        false
    }
}

fn is_stop_heading(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("##") else {
        return false;
    };
    let rest = rest.trim_start();
    let check_prefix = |s: &str, prefix: &str| -> bool {
        if let Some(after) = s.strip_prefix(prefix) {
            after.is_empty()
                || after.starts_with(char::is_whitespace)
                || after.starts_with('（')
                || after.starts_with('(')
        } else {
            false
        }
    };
    let lower = rest.to_ascii_lowercase();
    check_prefix(rest, "角色定义") || check_prefix(&lower, "subcli")
}

fn is_any_h2(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("##") else {
        return false;
    };
    !rest.is_empty()
        && rest.starts_with(char::is_whitespace)
        && !rest.trim().is_empty()
}

fn read_roster_member_rows(project_root: &Path) -> Vec<RosterMemberRow> {
    let Ok(text) = std::fs::read_to_string(project_root.join("ledger").join("roster.md")) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let has_members_heading = lines.iter().any(|l| is_members_heading(l.trim()));
    let mut rows = Vec::new();
    let mut in_members = !has_members_heading;
    let mut name_col = 0usize;
    let mut pos_col: Option<usize> = None;
    let mut hc_term_col = 3usize;
    let mut status_col: Option<usize> = None;
    let mut header_seen = false;

    for raw_line in lines {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if is_stop_heading(line) {
            break;
        }
        if is_members_heading(line) {
            in_members = true;
            continue;
        }
        if is_any_h2(line) {
            if has_members_heading && in_members {
                break;
            }
            continue;
        }
        if !in_members || !line.starts_with('|') {
            continue;
        }
        let cells = split_roster_cells(line);
        if is_roster_separator_row(&cells) {
            continue;
        }
        if !header_seen && is_roster_member_header(&cells) {
            header_seen = true;
            if let Some(idx) = cells.iter().position(|c| c == "名字" || c == "职位") {
                name_col = idx;
            }
            pos_col = cells.iter().position(|c| c == "职位");
            if let Some(idx) = cells.iter().position(|c| c == "hc终端" || c == "hc 终端") {
                hc_term_col = idx;
            }
            status_col = cells.iter().position(|c| c == "状态");
            continue;
        }
        let name = normalize_roster_cell(cells.get(name_col));
        let raw_pos = pos_col
            .and_then(|idx| cells.get(idx))
            .map(|c| normalize_roster_cell(Some(c)))
            .unwrap_or_default();
        let position = if raw_pos.is_empty() {
            name.clone()
        } else {
            raw_pos
        };
        let hc_term = normalize_roster_cell(cells.get(hc_term_col));
        let status = status_col
            .and_then(|idx| cells.get(idx))
            .map(|c| c.trim().to_string())
            .unwrap_or_default();
        if name.is_empty() && hc_term.is_empty() {
            continue;
        }
        rows.push(RosterMemberRow {
            name,
            position,
            hc_term,
            status,
        });
    }
    rows
}

fn is_inactive_roster_status(status: &str) -> bool {
    let s = status.trim().to_ascii_lowercase();
    s.contains("停用")
        || s.contains("禁用")
        || s.contains("离岗")
        || s.contains("retired")
        || s.contains("disabled")
        || s.contains("paused")
        || s.contains("off")
        || s.contains('⏸')
}

fn resolve_roster_seat_info(project_root: &Path, seat_key: &str) -> (Option<String>, bool) {
    let key = seat_key.trim();
    if key.is_empty() {
        return (None, false);
    }
    let rows = read_roster_member_rows(project_root);
    let matched = rows
        .iter()
        .find(|r| !r.name.is_empty() && r.name == key)
        .or_else(|| {
            rows.iter().find(|r| {
                !r.name.is_empty()
                    && !r.hc_term.is_empty()
                    && r.hc_term != "—"
                    && r.hc_term == key
            })
        });
    let Some(row) = matched else {
        return (None, false);
    };
    let pos = row.position.trim().to_ascii_lowercase();
    let has_active_supervisor = rows.iter().any(|r| {
        r.position.trim().eq_ignore_ascii_case("supervisor")
            && !is_inactive_roster_status(&r.status)
    });
    let is_non_solo_leader = pos == "leader" && has_active_supervisor;
    (
        if pos.is_empty() { None } else { Some(pos) },
        is_non_solo_leader,
    )
}

fn write_private_file_0600(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    std::fs::write(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

const AGY_PRETOOL_MATCHER: &str = "invoke_subagent|start_subagent|define_subagent|run_workflow|swarm.*|boost.*|teamwork.*|write_file|edit_file|write_to_file|replace_file_content|multi_replace_file_content|run_command";
const CLAUDE_LEADER_MATCHER: &str = "Agent|Task|Write|Edit|MultiEdit|NotebookEdit|Bash";

/// Shared Orchestrator detector for `agy` (launch env, `mail read`, and tests).
pub fn is_agy_orchestrator_active(app_dir: Option<&Path>, conv_id: Option<&str>, launch_orch_env: Option<&str>, home_dir: Option<&Path>) -> bool {
    let fallback = launch_orch_env.is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let dir = app_dir.filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf)
        .or_else(|| home_dir.filter(|p| !p.as_os_str().is_empty()).map(|h| h.join(".gemini/antigravity-cli")));
    if let (Some(d), Some(cid)) = (dir, conv_id.map(str::trim).filter(|s| !s.is_empty() && *s != "—")) {
        let pb = d.join("annotations").join(format!("{cid}.pbtxt"));
        if pb.exists() {
            return std::fs::read_to_string(&pb)
                .map(|raw| raw.split("plan_execute:").nth(1).is_some_and(|r| r.trim_start().starts_with("true")))
                .unwrap_or(fallback);
        }
    }
    fallback
}

fn resolve_codinghub_bin(user_home: Option<&Path>) -> String {
    if let Ok(v) = std::env::var("CODINGHUB_BIN") { if !v.trim().is_empty() { return v.trim().to_string(); } }
    if let Ok(exe) = std::env::current_exe() {
        if matches!(exe.file_name().and_then(|n| n.to_str()), Some("codinghub" | "chub")) { return exe.to_string_lossy().into_owned(); }
    }
    if let Some(cand) = user_home.filter(|p| !p.as_os_str().is_empty()).map(|h| h.join(".local/bin/codinghub")).filter(|p| p.is_file()) {
        return cand.to_string_lossy().into_owned();
    }
    if let Ok(pv) = std::env::var("PATH") {
        if let Some(c) = std::env::split_paths(&pv).map(|d| d.join("codinghub")).find(|p| p.is_file()) { return c.to_string_lossy().into_owned(); }
    }
    "codinghub".to_string()
}

fn resolve_roster_extra(project_root: &Path, seat_name: &str) -> (bool, Option<String>, Option<String>) {
    let key = seat_name.trim();
    let Ok(text) = std::fs::read_to_string(project_root.join("ledger/roster.md")) else { return (false, None, None); };
    if key.is_empty() { return (false, None, None); }
    let (mut sec, mut has_subcli, mut native_id, mut acct_home) = ("members", false, None, None);
    let (mut c0, mut c1, mut c2, mut c3, mut hdr) = (0usize, usize::MAX, 3usize, None::<usize>, false);
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(rest) = line.strip_prefix("##") {
            let h = rest.trim();
            sec = if h.starts_with("成员") { "members" } else if h.to_ascii_lowercase().starts_with("subcli") { "subcli" }
                else if h.starts_with("席位环境") || h.to_ascii_lowercase().starts_with("seat") { "seat_env" } else { "other" };
            hdr = false; continue;
        }
        if !line.starts_with('|') { continue; }
        let cells = split_roster_cells(line);
        if is_roster_separator_row(&cells) { continue; }
        if !hdr {
            if sec == "members" && is_roster_member_header(&cells) {
                c0 = cells.iter().position(|c| c == "名字" || c == "职位").unwrap_or(0);
                c1 = cells.iter().position(|c| c.contains("原生会话") || c == "会话地址" || c == "原生ID" || c.eq_ignore_ascii_case("native_id")).unwrap_or(usize::MAX);
                hdr = true; continue;
            } else if sec == "subcli" && cells.iter().any(|c| c == "父级名字" || c == "父级" || c == "归属" || c.eq_ignore_ascii_case("cli")) {
                c1 = cells.iter().position(|c| c == "父级名字" || c == "父级" || c == "归属").unwrap_or(1);
                c2 = cells.iter().position(|c| c.eq_ignore_ascii_case("cli") || c == "引擎").unwrap_or(3);
                c3 = cells.iter().position(|c| c == "状态");
                hdr = true; continue;
            } else if sec == "seat_env" && cells.iter().any(|c| c == "名字" || c == "席位" || c.contains("账号") || c.eq_ignore_ascii_case("account_home")) {
                c0 = cells.iter().position(|c| c == "名字" || c == "席位").unwrap_or(0);
                c1 = cells.iter().position(|c| c.contains("账号") || c.eq_ignore_ascii_case("account_home")).unwrap_or(usize::MAX);
                hdr = true; continue;
            }
        }
        let non_dash = |idx| { let v = normalize_roster_cell(cells.get(idx)); (!v.is_empty() && v != "—" && v != "-").then_some(v) };
        if sec == "members" && normalize_roster_cell(cells.get(c0)) == key && c1 != usize::MAX { native_id = non_dash(c1); }
        else if sec == "subcli" && normalize_roster_cell(cells.get(c1)) == key && non_dash(c2).is_some()
            && !is_inactive_roster_status(c3.and_then(|i| cells.get(i)).map(String::as_str).unwrap_or("")) { has_subcli = true; }
        else if sec == "seat_env" && normalize_roster_cell(cells.get(c0)) == key && c1 != usize::MAX { acct_home = non_dash(c1); }
    }
    (has_subcli, native_id, acct_home)
}

fn ensure_agy_project_hooks_json(project_root: &Path, codinghub_bin: &str) -> Option<String> {
    let path = project_root.join(".agents/hooks.json");
    let existing = std::fs::read_to_string(&path).ok();
    let mut root = match existing.as_deref() {
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(v) if v.is_object() => v,
            _ => {
                let msg = format!(".agents/hooks.json 不可解析，已保留原文件未改写，请通知 leader 处理: {}", path.display());
                let lp = project_root.join("work/runtime/agy-hook.log");
                if let Some(p) = lp.parent() { let _ = std::fs::create_dir_all(p); }
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&lp) { use std::io::Write; let _ = writeln!(f, "[ERROR] {msg}"); }
                eprintln!("[codinghub-engines] {msg}");
                return Some(msg);
            }
        },
        None => serde_json::json!({}),
    };
    let h_obj = root.as_object_mut().unwrap().entry("hooks").or_insert_with(|| serde_json::json!({}));
    if !h_obj.is_object() { *h_obj = serde_json::json!({}); }
    let pre = h_obj.as_object_mut().unwrap().entry("PreToolUse").or_insert_with(|| serde_json::json!([]));
    if !pre.is_array() { *pre = serde_json::json!([]); }
    let arr = pre.as_array_mut().unwrap();
    let desired = serde_json::json!({ "matcher": AGY_PRETOOL_MATCHER, "hooks": [{ "type": "command", "command": format!("{codinghub_bin} agy-pretool-hook") }] });
    let is_ours = |e: &Value| e.get("hooks").and_then(Value::as_array).is_some_and(|hs| hs.iter().any(|h| h.get("command").and_then(Value::as_str).is_some_and(|c| c.contains("agy-pretool-hook"))));
    if let Some(pos) = arr.iter().position(is_ours) { arr[pos] = desired; } else { arr.push(desired); }
    let next_text = format!("{}\n", serde_json::to_string_pretty(&root).ok()?);
    if existing.as_deref() == Some(next_text.as_str()) { return None; }
    if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    if std::fs::write(&tmp, &next_text).is_ok() { let _ = std::fs::rename(&tmp, &path); }
    None
}

fn detect_agy_launch_orchestrator(app_dir: &Path, native_id: Option<&str>, data_dir: Option<&Path>) -> bool {
    if is_agy_orchestrator_active(Some(app_dir), native_id, None, None) { return true; }
    let is_orch_json = |p: PathBuf, nested: bool| -> bool {
        let Ok(raw) = std::fs::read_to_string(p) else { return false };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else { return false };
        let m = if nested { v.get("antigravity").and_then(|a| a.get("model")) } else { v.get("model") };
        m.and_then(Value::as_str).is_some_and(crate::resume_runtime::is_agy_orchestrator_model)
    };
    is_orch_json(app_dir.join("settings.json"), false)
        || data_dir.is_some_and(|d| is_orch_json(d.join("agent-default-runtime-settings.json"), true))
}

fn build_non_solo_leader_system_prompt(seat_name: &str) -> String {
    format!(
        "# CodingHub 席位护栏（{seat_name} / leader）\n\
         - 禁本人或子进程跑 cargo/构建/测试套件（verifier_mode: leader 隔离验收除外），禁直改 repo/ 业务源码。\n\
         - 非独奏阵容（有 supervisor 在岗）仅放开只读调查：名下启用了 subcli 时只派 role: read 的 subcli 且禁用自带子代理；未启用 subcli 时才可用只读自带子代理。\n\
         - 无人值守（没人追问时）单轮终端纯文本输出 <=3 行/120 字；human 当面提问或要求详细时照常回答。\n\
         - 会话超 100% 后在任务边界手动执行 codinghub rotate，绝不依赖脚本强踢。\n"
    )
}

fn map_roster_seat_name(project_root: &Path, seat_key: &str) -> Option<String> {
    let key = seat_key.trim();
    if key.is_empty() {
        return None;
    }
    let rows = read_roster_member_rows(project_root);
    if let Some(row) = rows.iter().find(|r| !r.name.is_empty() && r.name == key) {
        return Some(row.name.clone());
    }
    rows.iter()
        .find(|r| {
            !r.name.is_empty()
                && !r.hc_term.is_empty()
                && r.hc_term != "—"
                && r.hc_term == key
        })
        .map(|r| r.name.clone())
}

pub fn resolve_mail_inject_context(
    project_root: Option<&Path>,
    cwd: Option<&Path>,
    seat_key: Option<&str>,
) -> MailInjectContext {
    let resolved_root = if let Some(root) = project_root {
        let s = root.to_string_lossy();
        if !s.trim().is_empty() {
            Some(absolutize(Path::new(s.trim())))
        } else {
            None
        }
    } else if let Some(cwd_path) = cwd {
        let s = cwd_path.to_string_lossy();
        if !s.trim().is_empty() {
            find_mail_inject_project_root(Path::new(s.trim()))
        } else {
            None
        }
    } else {
        None
    };

    let resolved_seat = seat_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|key| {
            if let Some(root) = resolved_root.as_deref() {
                map_roster_seat_name(root, key).unwrap_or_else(|| key.to_string())
            } else {
                key.to_string()
            }
        });

    MailInjectContext {
        project_root: resolved_root,
        seat_key: resolved_seat,
    }
}

fn sanitize_key(value: Option<&str>, replacement: char, fallback: &str) -> String {
    let raw = value.unwrap_or("").trim();
    if raw.is_empty() {
        return fallback.to_string();
    }
    let mut step1 = String::with_capacity(raw.len());
    let mut last_invalid = false;
    for ch in raw.chars() {
        let valid = ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-');
        if valid {
            step1.push(ch);
            last_invalid = false;
        } else if !last_invalid {
            step1.push(replacement);
            last_invalid = true;
        }
    }
    let step2 = if step1.starts_with('.') {
        let rest = step1.trim_start_matches('.');
        format!("{replacement}{rest}")
    } else {
        step1
    };
    let mut step3 = String::with_capacity(step2.len());
    let chars: Vec<char> = step2.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '.' && i + 1 < chars.len() && chars[i + 1] == '.' {
            while i < chars.len() && chars[i] == '.' {
                i += 1;
            }
            step3.push(replacement);
        } else {
            step3.push(chars[i]);
            i += 1;
        }
    }
    if step3.is_empty() {
        fallback.to_string()
    } else {
        step3
    }
}

fn safe_seat_key(value: Option<&str>) -> String {
    sanitize_key(value, '_', "default")
}

fn safe_plugin_name(value: Option<&str>) -> String {
    sanitize_key(value, '-', "codinghub-mail")
}

fn current_uid_string() -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata("/proc/self") {
            return meta.uid().to_string();
        }
    }
    std::env::var("UID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "user".to_string())
}

fn ensure_private_dir(dir: &Path) {
    let existed = dir.exists();
    let _ = std::fs::create_dir_all(dir);
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
}

fn resolve_seat_runtime_dir(
    explicit_dir: Option<&str>,
    project_root: Option<&Path>,
    project_subdir: &str,
    xdg_subdir: &str,
    seat_key: &str,
) -> PathBuf {
    if let Some(dir) = explicit_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return absolutize(Path::new(dir));
    }
    if let Some(root) = project_root {
        return root
            .join("work")
            .join("runtime")
            .join(project_subdir)
            .join(seat_key);
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        let s = xdg.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join(xdg_subdir).join(seat_key);
        }
    }
    let uid = current_uid_string();
    std::env::temp_dir()
        .join(format!("{xdg_subdir}-{uid}"))
        .join(seat_key)
}

fn resolve_codex_socket_root(explicit_dir: Option<&str>) -> PathBuf {
    if let Some(dir) = explicit_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        let s = xdg.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("codinghub-codex-rpc");
        }
    }
    let uid = current_uid_string();
    std::env::temp_dir().join(format!("codinghub-codex-rpc-{uid}"))
}

fn normalize_codex_endpoint(raw: Option<&str>) -> Option<String> {
    let value = raw?.trim();
    if value.is_empty() {
        return None;
    }
    if value.starts_with("unix://") || value.starts_with("ws://") || value.starts_with("wss://") {
        return Some(value.to_string());
    }
    if value.starts_with('/') {
        return Some(format!("unix://{value}"));
    }
    Some(format!("ws://{value}"))
}

fn cfg_str<'a>(cfg: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    cfg.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn cfg_u64(cfg: &Map<String, Value>, key: &str, default: u64) -> u64 {
    cfg.get(key)
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
        .unwrap_or(default)
}

fn resolve_asset_path(cfg: &Map<String, Value>, assets_dir: &Path, filename: &str) -> PathBuf {
    if let Some(explicit) = cfg_str(cfg, "assetPath") {
        return absolutize(Path::new(explicit));
    }
    assets_dir.join(filename)
}

fn inject_channel(
    channel_name: &str,
    engine: &str,
    cfg: &Map<String, Value>,
    ctx: &MailInjectContext,
    assets_dir: &Path,
) -> Option<ChannelInjectOutput> {
    let seat_key = safe_seat_key(ctx.seat_key.as_deref().or(Some(engine)));
    let project_root = ctx.project_root.as_deref();

    match channel_name {
        "claude-socket" | "pty" => Some(ChannelInjectOutput::default()),
        "claude-stop-hook" => {
            let dir = resolve_seat_runtime_dir(
                cfg_str(cfg, "spoolDir"),
                project_root,
                "mail-spool",
                "codinghub-claude-hook",
                &seat_key,
            );
            ensure_private_dir(&dir);
            let asset_path = resolve_asset_path(cfg, assets_dir, "claude-stop-hook.sh");
            let asset_str = asset_path.to_string_lossy().to_string();
            let quoted_asset = serde_json::to_string(&asset_str).ok()?;
            #[derive(Serialize)]
            struct ClaudeHookEntry {
                #[serde(rename = "type")]
                kind: &'static str,
                command: String,
            }
            #[derive(Serialize)]
            struct ClaudeStopMatcher {
                hooks: Vec<ClaudeHookEntry>,
            }
            #[derive(Serialize)]
            struct ClaudeHooks {
                #[serde(rename = "Stop")]
                stop: Vec<ClaudeStopMatcher>,
            }
            #[derive(Serialize)]
            struct ClaudeSettings {
                hooks: ClaudeHooks,
            }
            let settings_obj = ClaudeSettings {
                hooks: ClaudeHooks {
                    stop: vec![ClaudeStopMatcher {
                        hooks: vec![ClaudeHookEntry {
                            kind: "command",
                            command: quoted_asset,
                        }],
                    }],
                },
            };
            let settings_json = serde_json::to_string(&settings_obj).ok()?;
            let max_chain = cfg_u64(cfg, "maxChain", 8);
            Some(ChannelInjectOutput {
                argv: vec!["--settings".to_string(), settings_json],
                env: vec![
                    (
                        "CODINGHUB_CLAUDE_HOOK_SPOOL".to_string(),
                        dir.join("hook-spool.jsonl").to_string_lossy().to_string(),
                    ),
                    (
                        "CODINGHUB_CLAUDE_HOOK_LOG".to_string(),
                        dir.join("hook.log").to_string_lossy().to_string(),
                    ),
                    (
                        "CODINGHUB_CLAUDE_HOOK_COUNTER".to_string(),
                        dir.join("hook-chain-count").to_string_lossy().to_string(),
                    ),
                    (
                        "CODINGHUB_CLAUDE_HOOK_MAX_CHAIN".to_string(),
                        max_chain.to_string(),
                    ),
                ],
                files: Vec::new(),
            })
        }
        "codex-app-server" => {
            let explicit = cfg_str(cfg, "endpoint").or_else(|| cfg_str(cfg, "appServerUrl"));
            let endpoint = match normalize_codex_endpoint(explicit) {
                Some(ep) => ep,
                None => {
                    let dir = resolve_codex_socket_root(cfg_str(cfg, "socketDir"));
                    ensure_private_dir(&dir);
                    format!("unix://{}", dir.join(format!("{seat_key}.sock")).display())
                }
            };
            Some(ChannelInjectOutput {
                argv: vec!["--remote".to_string(), endpoint.clone()],
                env: vec![("CODINGHUB_CODEX_APP_SERVER_URL".to_string(), endpoint)],
                files: Vec::new(),
            })
        }
        "editor" => {
            let dir = resolve_seat_runtime_dir(
                cfg_str(cfg, "editorDir"),
                project_root,
                "mail-editor",
                "codinghub-editor",
                &seat_key,
            );
            ensure_private_dir(&dir);
            let wrapper_path = resolve_asset_path(cfg, assets_dir, "editor-wrapper.sh");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    &wrapper_path,
                    std::fs::Permissions::from_mode(0o755),
                );
            }
            let wrapper_str = wrapper_path.to_string_lossy().to_string();
            let timeout_sec = cfg_u64(cfg, "wrapperTimeoutSec", 10);
            Some(ChannelInjectOutput {
                argv: Vec::new(),
                env: vec![
                    ("EDITOR".to_string(), wrapper_str.clone()),
                    ("VISUAL".to_string(), wrapper_str),
                    (
                        "CODINGHUB_EDITOR_DIR".to_string(),
                        dir.to_string_lossy().to_string(),
                    ),
                    (
                        "CODINGHUB_EDITOR_TIMEOUT".to_string(),
                        timeout_sec.to_string(),
                    ),
                ],
                files: Vec::new(),
            })
        }
        "ext-inbox" => {
            let dir = resolve_seat_runtime_dir(
                cfg_str(cfg, "inboxDir"),
                project_root,
                "mail-ext",
                "codinghub-ext-inbox",
                &seat_key,
            );
            ensure_private_dir(&dir);
            let asset_path = resolve_asset_path(cfg, assets_dir, "ext-inbox.mjs");
            let deliver_as_busy = cfg_str(cfg, "deliverAsBusy").unwrap_or("followUp");
            Some(ChannelInjectOutput {
                argv: vec![
                    "-e".to_string(),
                    asset_path.to_string_lossy().to_string(),
                ],
                env: vec![
                    (
                        "CODINGHUB_EXT_INBOX_DIR".to_string(),
                        dir.to_string_lossy().to_string(),
                    ),
                    (
                        "CODINGHUB_EXT_DELIVER_AS_BUSY".to_string(),
                        deliver_as_busy.to_string(),
                    ),
                ],
                files: Vec::new(),
            })
        }
        "opencode-http" => {
            let mut env = Vec::new();
            if let Some(explicit) = cfg_str(cfg, "serviceJsonPath") {
                env.push((
                    "CODINGHUB_OPENCODE_SERVICE_JSON".to_string(),
                    absolutize(Path::new(explicit))
                        .to_string_lossy()
                        .to_string(),
                ));
            }
            Some(ChannelInjectOutput {
                argv: Vec::new(),
                env,
                files: Vec::new(),
            })
        }
        "opencode-plugin" => {
            let dir = resolve_seat_runtime_dir(
                cfg_str(cfg, "spoolDir"),
                project_root,
                "mail-opencode-plugin",
                "codinghub-opencode-plugin",
                &seat_key,
            );
            ensure_private_dir(&dir);
            let asset_path = resolve_asset_path(cfg, assets_dir, "opencode-plugin-index.ts");
            let content = std::fs::read_to_string(&asset_path)
                .unwrap_or_else(|_| BUNDLED_OPENCODE_PLUGIN_INDEX_TS.to_string());
            let plugin_name = safe_plugin_name(cfg_str(cfg, "pluginName"));
            let poll_ms = cfg_u64(cfg, "pollMs", 300);
            Some(ChannelInjectOutput {
                argv: Vec::new(),
                env: vec![
                    (
                        "CODINGHUB_OPENCODE_PLUGIN_DIR".to_string(),
                        dir.to_string_lossy().to_string(),
                    ),
                    (
                        "CODINGHUB_OPENCODE_PLUGIN_POLL_MS".to_string(),
                        poll_ms.to_string(),
                    ),
                ],
                files: vec![MailInjectFile {
                    path: format!(".opencode/plugins/{plugin_name}/index.ts"),
                    content,
                    mode: 0o644,
                }],
            })
        }
        "watch" => {
            let dir = resolve_seat_runtime_dir(
                cfg_str(cfg, "watchDir"),
                project_root,
                "mail-watch",
                "codinghub-watch",
                &seat_key,
            );
            ensure_private_dir(&dir);
            let asset_path = resolve_asset_path(cfg, assets_dir, "watch-once.sh");
            let notify_pattern = cfg_str(cfg, "notifyPattern").unwrap_or("^NEWMAIL");
            Some(ChannelInjectOutput {
                argv: Vec::new(),
                env: vec![
                    (
                        "CODINGHUB_WATCH_DIR".to_string(),
                        dir.to_string_lossy().to_string(),
                    ),
                    (
                        "CODINGHUB_WATCH_SCRIPT".to_string(),
                        asset_path.to_string_lossy().to_string(),
                    ),
                    (
                        "CODINGHUB_WATCH_NOTIFY_PATTERN".to_string(),
                        notify_pattern.to_string(),
                    ),
                ],
                files: Vec::new(),
            })
        }
        _ => None,
    }
}

fn merge_json_value(base: Value, overlay: Value) -> Value {
    match (base, overlay) {
        (Value::Array(mut a), Value::Array(b)) => {
            for item in b {
                if !a.contains(&item) {
                    a.push(item);
                }
            }
            Value::Array(a)
        }
        (Value::Object(mut a), Value::Object(b)) => {
            for (k, v) in b {
                if let Some(existing) = a.remove(&k) {
                    a.insert(k, merge_json_value(existing, v));
                } else {
                    a.insert(k, v);
                }
            }
            Value::Object(a)
        }
        (_, other) => other,
    }
}

fn merge_duplicate_settings(argv: Vec<String>) -> Vec<String> {
    struct Hit {
        index: usize,
        value: String,
        inline: bool,
    }
    let mut hits = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "--settings" && i + 1 < argv.len() {
            hits.push(Hit {
                index: i,
                value: argv[i + 1].clone(),
                inline: false,
            });
            i += 2;
            continue;
        }
        if let Some(rest) = argv[i].strip_prefix("--settings=") {
            hits.push(Hit {
                index: i,
                value: rest.to_string(),
                inline: true,
            });
        }
        i += 1;
    }
    if hits.len() < 2 {
        return argv;
    }
    let mut parsed_objs = Vec::with_capacity(hits.len());
    for hit in &hits {
        match serde_json::from_str::<Value>(&hit.value) {
            Ok(v) if v.is_object() => parsed_objs.push(v),
            _ => return argv,
        }
    }
    let merged = parsed_objs
        .into_iter()
        .fold(Value::Object(Map::new()), merge_json_value);
    let first_index = hits[0].index;
    let mut out = Vec::with_capacity(argv.len());
    let mut idx = 0;
    while idx < argv.len() {
        if let Some(hit) = hits.iter().find(|h| h.index == idx) {
            if hit.index == first_index {
                out.push("--settings".to_string());
                out.push(merged.to_string());
            }
            idx += if hit.inline { 1 } else { 2 };
            continue;
        }
        out.push(argv[idx].clone());
        idx += 1;
    }
    out
}

fn find_engine_spec<'a>(root: &'a Value, engine: &str) -> Option<(String, &'a Value)> {
    let engines = root
        .get("engines")
        .and_then(Value::as_object)
        .or_else(|| root.as_object())?;

    if let Some(spec) = engines.get(engine) {
        if spec.is_object() {
            return Some((engine.to_string(), spec));
        }
    }

    let wanted = engine.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return None;
    }
    for (id, spec) in engines {
        if !spec.is_object() {
            continue;
        }
        if id.eq_ignore_ascii_case(&wanted) {
            return Some((id.clone(), spec));
        }
        if let Some(hc) = spec.get("hcAgent").and_then(Value::as_str) {
            if hc.trim().eq_ignore_ascii_case(&wanted) {
                return Some((id.clone(), spec));
            }
        }
        for key in ["aliases", "hcAgentAliases"] {
            if let Some(arr) = spec.get(key).and_then(Value::as_array) {
                if arr
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|a| a.trim().eq_ignore_ascii_case(&wanted))
                {
                    return Some((id.clone(), spec));
                }
            }
        }
    }
    None
}

fn is_project_scoped_watch_dir(watch_dir: Option<&str>) -> bool {
    let Some(raw) = watch_dir.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let normalized = raw.replace('\\', "/");
    normalized.contains("/work/runtime/mail-watch/")
}

const AGY_WATCH_RESTART_MAX_CHARS: usize = 360;

fn resolve_system_prompts_file_with_env(
    user_home: Option<&Path>,
    process_env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    if let Some(raw) = process_env.get("CODINGHUB_SYSTEM_PROMPTS_FILE") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Some(xdg) = process_env.get("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join("codinghub")
                    .join("system-prompts.md"),
            );
        }
    }
    let home = user_home
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| {
            process_env
                .get("HOME")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })?;
    Some(home.join(".config").join("codinghub").join("system-prompts.md"))
}

fn system_prompts_env_from_process() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for key in ["CODINGHUB_SYSTEM_PROMPTS_FILE", "XDG_CONFIG_HOME", "HOME"] {
        if let Some(raw) = std::env::var_os(key) {
            out.insert(key.to_string(), raw.to_string_lossy().into_owned());
        }
    }
    out
}

fn parse_agy_watch_restart_section(content: &str) -> Option<String> {
    let lines: Vec<&str> = content.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let mut in_section = false;
    let mut fence_backticks: Option<usize> = None;
    let mut body_lines: Vec<&str> = Vec::new();

    for line in lines {
        let trimmed = line.trim();
        if let Some(fence_len) = fence_backticks {
            if trimmed.len() >= fence_len && trimmed.chars().all(|c| c == '`') {
                let text = body_lines.join("\n").trim().to_string();
                if text.is_empty() {
                    return None;
                }
                if text.chars().count() > AGY_WATCH_RESTART_MAX_CHARS {
                    return None;
                }
                if text.contains("{{") && text.contains("}}") {
                    return None;
                }
                if !text.contains("$CODINGHUB_WATCH_SCRIPT")
                    && !text.contains("${CODINGHUB_WATCH_SCRIPT}")
                {
                    return None;
                }
                return Some(text);
            }
            body_lines.push(line);
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("## [") {
            in_section = rest.starts_with("agy_watch_restart]")
                && rest["agy_watch_restart]".len()..]
                    .chars()
                    .next()
                    .map(|c| c.is_whitespace())
                    .unwrap_or(true);
            continue;
        }

        if in_section && trimmed.starts_with("```") {
            let backticks = trimmed.bytes().take_while(|b| *b == b'`').count();
            let lang = trimmed[backticks..].trim();
            if backticks >= 3 && lang == "prompt" {
                fence_backticks = Some(backticks);
                body_lines.clear();
            }
        }
    }
    None
}

fn strip_legacy_node_watch_prefix(text: &str) -> String {
    let mut out = text.to_string();
    for pat in [
        "\"$CODINGHUB_WATCH_SCRIPT\"", "'$CODINGHUB_WATCH_SCRIPT'",
        "\"${CODINGHUB_WATCH_SCRIPT}\"", "'${CODINGHUB_WATCH_SCRIPT}'",
        "${CODINGHUB_WATCH_SCRIPT}", "$CODINGHUB_WATCH_SCRIPT",
    ] {
        let needle = format!("node {pat}");
        let mut cur = 0;
        while let Some(rel) = out[cur..].find(&needle) {
            let pos = cur + rel;
            if out[..pos].chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_') {
                out.replace_range(pos..pos + 5, "");
                cur = pos + pat.len();
            } else { cur = pos + needle.len(); }
        }
    }
    out
}

fn load_agy_watch_restart_prompt_with_env(
    user_home: Option<&Path>,
    process_env: &BTreeMap<String, String>,
) -> String {
    if let Some(path) = resolve_system_prompts_file_with_env(user_home, process_env) {
        if let Ok(content) = std::fs::read_to_string(&path) {
            if let Some(custom) = parse_agy_watch_restart_section(&content) {
                return strip_legacy_node_watch_prefix(&custom);
            }
        }
    }
    AGY_WATCH_RESTART_PROMPT.to_string()
}

pub fn build_agy_watch_restart_args(env: &BTreeMap<String, String>) -> Vec<String> {
    build_agy_watch_restart_args_with_home(env, None)
}

pub fn build_agy_watch_restart_args_with_home(
    env: &BTreeMap<String, String>,
    user_home: Option<&Path>,
) -> Vec<String> {
    let process_env = system_prompts_env_from_process();
    build_agy_watch_restart_args_with_env(env, user_home, &process_env)
}

/// Prompt delivered interactively after an `agy` revive is ready.
pub fn build_agy_watch_restart_prompt(env: &BTreeMap<String, String>) -> Option<String> {
    build_agy_watch_restart_args(env).into_iter().next()
}

fn build_agy_watch_restart_args_with_env(
    env: &BTreeMap<String, String>,
    user_home: Option<&Path>,
    process_env: &BTreeMap<String, String>,
) -> Vec<String> {
    let script = env
        .get("CODINGHUB_WATCH_SCRIPT")
        .map(String::as_str)
        .map(str::trim)
        .unwrap_or("");
    if script.is_empty() {
        return Vec::new();
    }
    if !is_project_scoped_watch_dir(env.get("CODINGHUB_WATCH_DIR").map(String::as_str)) {
        return Vec::new();
    }
    vec![load_agy_watch_restart_prompt_with_env(user_home, process_env)]
}

/// Pure-Rust equivalent of `scripts/engines.mjs --mail-inject <engine> <launchPath>`.
pub fn assemble_mail_channel_inject(
    engine: &str,
    launch_path: &str,
    opts: &MailInjectOptions,
) -> Result<MailInjectPlan> {
    if !VALID_LAUNCH_PATHS.contains(&launch_path) {
        bail!("invalid_launch_path:{launch_path}");
    }

    let (raw_engines, resolved_engines_path) = load_raw_engines_json(
        opts.engines_json_override.as_deref(),
        opts.data_dir.as_deref(),
        opts.user_home.as_deref(),
    )
    .context("load engines.json for mail inject")?;

    let scripts_dir = opts
        .scripts_dir_override
        .clone()
        .or_else(|| {
            resolve_scripts_dir(
                resolved_engines_path.as_deref(),
                opts.data_dir.as_deref(),
                opts.user_home.as_deref(),
            )
        })
        .ok_or_else(|| anyhow::anyhow!("scripts_dir_not_found"))?;
    let assets_dir = scripts_dir.join("mail").join("channels").join("assets");

    let mail_ctx = resolve_mail_inject_context(
        opts.project_root.as_deref(),
        opts.cwd.as_deref(),
        opts.seat_key.as_deref(),
    );

    let spec_lookup = find_engine_spec(&raw_engines, engine);
    let canonical_engine = spec_lookup
        .as_ref()
        .map(|(id, _)| id.clone())
        .unwrap_or_else(|| engine.to_string());

    let mut channels = Vec::new();
    let mut raw_argv = Vec::new();
    let mut env = BTreeMap::new();
    let mut files = Vec::new();
    let mut file_seen = HashSet::new();

    if let Some((_, spec)) = spec_lookup {
        let mail = spec.get("mail").and_then(Value::as_object);
        let channel_names = mail
            .and_then(|m| m.get("channels"))
            .and_then(Value::as_array);
        let channel_cfg_map = mail
            .and_then(|m| m.get("channel"))
            .and_then(Value::as_object);

        if let Some(names) = channel_names {
            let empty_map = Map::new();
            for raw_name in names {
                let Some(name) = raw_name.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let cfg = channel_cfg_map
                    .and_then(|m| m.get(name))
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map);
                if cfg.get("support").and_then(Value::as_str) == Some("no")
                    || cfg.get("enabled").and_then(Value::as_bool) == Some(false)
                {
                    continue;
                }
                let Some(res) =
                    inject_channel(name, &canonical_engine, cfg, &mail_ctx, &assets_dir)
                else {
                    continue;
                };
                raw_argv.extend(res.argv);
                for (k, v) in res.env {
                    env.entry(k).or_insert(v);
                }
                for f in res.files {
                    if !f.path.trim().is_empty() && file_seen.insert(f.path.clone()) {
                        files.push(f);
                    }
                }
                channels.push(name.to_string());
            }
        }
    }

    let merged_argv = merge_duplicate_settings(raw_argv);
    let has_pane_launcher = spec_lookup
        .and_then(|(_, spec)| spec.get("paneLauncher"))
        .and_then(Value::as_str)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    let mut argv = if has_pane_launcher && opts.pane_wrapped {
        let mut filtered = Vec::with_capacity(merged_argv.len());
        let mut i = 0;
        while i < merged_argv.len() {
            let tok = &merged_argv[i];
            if tok == "--remote" {
                i += 2;
                continue;
            }
            if tok.starts_with("--remote=") {
                i += 1;
                continue;
            }
            filtered.push(tok.clone());
            i += 1;
        }
        filtered
    } else {
        merged_argv
    };

    let has_extension_flag = argv
        .iter()
        .any(|t| t == "-e" || t == "--extension" || t.starts_with("--extension="));
    let mut strip_flags = Vec::new();
    if has_extension_flag {
        strip_flags.push("-ne".to_string());
        strip_flags.push("--no-extensions".to_string());
        argv.retain(|t| {
            t != "-ne" && t != "--no-extensions" && !t.starts_with("--no-extensions=")
        });
    }

    // T856 (S1): inject cross-engine seat identity env vars (project sessions
    // only) and verified CLI guardrails (non-solo leader only; fail-open when
    // roster.md is missing/unreadable or prompt file cannot be written).
    if let Some(project_root) = mail_ctx.project_root.as_deref() {
        env.entry("CODINGHUB_PROJECT_ROOT".to_string())
            .or_insert_with(|| project_root.to_string_lossy().to_string());
        if let Some(seat_name) = mail_ctx.seat_key.as_deref().filter(|s| !s.is_empty()) {
            env.entry("CODINGHUB_SEAT_NAME".to_string())
                .or_insert_with(|| seat_name.to_string());
            let (seat_pos, is_non_solo_leader) = resolve_roster_seat_info(project_root, seat_name);
            let (has_subcli, native_id, acct_home) = resolve_roster_extra(project_root, seat_name);
            let codinghub_bin = resolve_codinghub_bin(opts.user_home.as_deref());
            if let Some(pos) = seat_pos {
                env.entry("CODINGHUB_SEAT_ROLE".to_string())
                    .or_insert_with(|| pos.clone());
                if is_non_solo_leader && canonical_engine == "claude" {
                    let safe_seat = safe_seat_key(Some(seat_name));
                    let prompt_path = project_root
                        .join("work")
                        .join("runtime")
                        .join(format!("seat-system-{safe_seat}.md"));
                    let prompt_body = build_non_solo_leader_system_prompt(seat_name);
                    match write_private_file_0600(&prompt_path, &prompt_body) {
                        Ok(()) => {
                            if !argv.iter().any(|t| t == "--append-system-prompt-file") {
                                argv.push("--append-system-prompt-file".to_string());
                                argv.push(prompt_path.to_string_lossy().to_string());
                            }
                        }
                        Err(e) => {
                            eprintln!(
                                "[codinghub-engines] 写入席位提示文件失败（跳过 --append-system-prompt-file，照常启动）: path={} err={e}",
                                prompt_path.display()
                            );
                        }
                    }
                    if has_subcli {
                        if !argv.iter().any(|t| t == "--disallowedTools=Agent,Task" || t == "--disallowedTools") {
                            argv.push("--disallowedTools=Agent,Task".to_string());
                        }
                    } else {
                        let pre_hook = serde_json::json!({
                            "hooks": { "PreToolUse": [{
                                "matcher": CLAUDE_LEADER_MATCHER,
                                "hooks": [{ "type": "command", "command": format!("{codinghub_bin} leader-pretool-hook") }]
                            }]}
                        }).to_string();
                        argv.push("--settings".to_string());
                        argv.push(pre_hook);
                        argv = merge_duplicate_settings(argv);
                    }
                } else if has_subcli && canonical_engine == "claude" {
                    if !argv.iter().any(|t| t == "--disallowedTools=Agent,Task" || t == "--disallowedTools") {
                        argv.push("--disallowedTools=Agent,Task".to_string());
                    }
                } else if (is_non_solo_leader || has_subcli) && canonical_engine == "codex" {
                    for feat in ["multi_agent_v2", "multi_agent"] {
                        let inline = format!("--disable={feat}");
                        let already = argv.windows(2).any(|w| w[0] == "--disable" && w[1] == feat)
                            || argv.iter().any(|t| t == &inline);
                        if !already {
                            argv.push("--disable".to_string());
                            argv.push(feat.to_string());
                        }
                    }
                }
            }
            if canonical_engine == "agy" {
                if let Some(data_dir) = opts.data_dir.as_deref().filter(|p| !p.as_os_str().is_empty()) {
                    env.entry("CODINGHUB_AGENT_PANEL_DATA_DIR".to_string())
                        .or_insert_with(|| data_dir.to_string_lossy().to_string());
                }
                let base_home = opts.user_home.clone().or_else(|| std::env::var_os("HOME").map(PathBuf::from));
                let seat_home = acct_home.as_deref().map(|raw| {
                    if let (Some(rest), Some(h)) = (raw.strip_prefix("~/"), base_home.as_deref()) { h.join(rest) } else { PathBuf::from(raw) }
                }).or(base_home);
                if let Some(sh) = seat_home {
                    let app_dir = sh.join(".gemini").join("antigravity-cli");
                    env.entry("CODINGHUB_AGY_APP_DATA_DIR".to_string())
                        .or_insert_with(|| app_dir.to_string_lossy().to_string());
                    let is_orch = detect_agy_launch_orchestrator(&app_dir, native_id.as_deref(), opts.data_dir.as_deref());
                    env.entry("CODINGHUB_AGY_LAUNCH_ORCHESTRATOR".to_string())
                        .or_insert_with(|| if is_orch { "1" } else { "0" }.to_string());
                }
                argv.push("--settings".to_string());
                argv.push(r#"{"sharedServer":"off"}"#.to_string());
                argv = merge_duplicate_settings(argv);
                if let Some(err_msg) = ensure_agy_project_hooks_json(project_root, &codinghub_bin) {
                    env.insert("CODINGHUB_AGY_HOOKS_JSON_ERROR".to_string(), err_msg);
                }
            }
        }
    }

    let restart_argv = if canonical_engine == "agy" {
        build_agy_watch_restart_args_with_home(&env, opts.user_home.as_deref())
    } else {
        Vec::new()
    };

    Ok(MailInjectPlan {
        ok: true,
        engine: canonical_engine,
        launch_path: launch_path.to_string(),
        channels,
        argv,
        env,
        files,
        strip_flags,
        restart_argv,
    })
}

/// Convenience entry point used by `agent-panel` (zero Node subprocesses).
pub fn resolve_panel_mail_inject(
    engine_id: &str,
    seat_name: &str,
    cwd: &Path,
    data_dir: &Path,
    user_home: &Path,
) -> Result<MailInjectPlan> {
    let opts = MailInjectOptions::for_panel(seat_name, cwd, data_dir, user_home);
    assemble_mail_channel_inject(engine_id, "panel", &opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_six_engines_produce_expected_mail_inject_plans() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();

        let claude =
            resolve_panel_mail_inject("claude", "panel-mail-inject-test", cwd, cwd, cwd).unwrap();
        assert!(claude.ok);
        let idx = claude
            .argv
            .iter()
            .position(|t| t == "--settings")
            .expect("claude --settings");
        let settings: Value = serde_json::from_str(&claude.argv[idx + 1]).unwrap();
        assert!(settings["hooks"]["Stop"].is_array());
        assert!(claude.env.contains_key("CODINGHUB_CLAUDE_HOOK_SPOOL"));

        let codex =
            resolve_panel_mail_inject("codex", "panel-mail-inject-test", cwd, cwd, cwd).unwrap();
        assert!(codex.env.contains_key("EDITOR"));
        assert!(codex.env.contains_key("CODINGHUB_CODEX_APP_SERVER_URL"));
        // codex has paneLauncher -> --remote stripped from argv
        assert!(!codex.argv.iter().any(|t| t == "--remote"));

        let agy =
            resolve_panel_mail_inject("agy", "panel-mail-inject-test", cwd, cwd, cwd).unwrap();
        assert!(agy.env.contains_key("CODINGHUB_WATCH_DIR"));
        assert!(agy.env.contains_key("EDITOR"));
        // Non-project watch dir must not emit restartArgv (independent of TMPDIR location).
        let mut non_project_env = BTreeMap::new();
        non_project_env.insert(
            "CODINGHUB_WATCH_SCRIPT".to_string(),
            "/opt/scripts/watch-once.mjs".to_string(),
        );
        non_project_env.insert(
            "CODINGHUB_WATCH_DIR".to_string(),
            "/var/tmp/codinghub-watch-1000/panel-mail-inject-test".to_string(),
        );
        assert!(
            build_agy_watch_restart_args(&non_project_env).is_empty(),
            "non-project agy has no restartArgv"
        );

        let pi =
            resolve_panel_mail_inject("pi", "panel-mail-inject-test", cwd, cwd, cwd).unwrap();
        assert!(pi.argv.iter().any(|t| t == "-e"));
        assert!(pi.env.contains_key("CODINGHUB_EXT_INBOX_DIR"));
        assert_eq!(pi.strip_flags, vec!["-ne", "--no-extensions"]);

        let omp =
            resolve_panel_mail_inject("omp", "panel-mail-inject-test", cwd, cwd, cwd).unwrap();
        assert!(omp.argv.iter().any(|t| t == "-e"));
        assert!(omp.env.contains_key("CODINGHUB_EXT_INBOX_DIR"));
        assert!(omp.env.contains_key("CODINGHUB_WATCH_DIR"));

        let opencode =
            resolve_panel_mail_inject("opencode", "panel-mail-inject-test", cwd, cwd, cwd).unwrap();
        assert!(opencode
            .files
            .iter()
            .any(|f| f.path == ".opencode/plugins/codinghub-mail/index.ts"));
    }

    #[test]
    fn project_scoped_agy_emits_restart_argv_and_maps_roster_term() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(project.join("ledger")).unwrap();
        std::fs::write(
            project.join("ledger/roster.md"),
            "## 成员\n| 名字 | 职位 | 引擎 | hc终端 |\n|---|---|---|---|\n| verifier | 验收 | agy | t4（主终端） |\n",
        )
        .unwrap();
        let subdir = project.join("sub/dir");
        std::fs::create_dir_all(&subdir).unwrap();

        let agy = resolve_panel_mail_inject("agy", "t4", &subdir, tmp.path(), tmp.path()).unwrap();
        assert!(
            agy.env["CODINGHUB_WATCH_DIR"].ends_with("/work/runtime/mail-watch/verifier"),
            "unexpected watch dir: {}",
            agy.env["CODINGHUB_WATCH_DIR"]
        );
        assert_eq!(agy.restart_argv.len(), 1);
        assert!(agy.restart_argv[0].contains("$CODINGHUB_WATCH_SCRIPT"));
        assert_eq!(
            build_agy_watch_restart_prompt(&agy.env).as_deref(),
            Some(agy.restart_argv[0].as_str())
        );
    }

    #[test]
    fn invalid_launch_path_is_rejected() {
        let opts = MailInjectOptions::default();
        let err = assemble_mail_channel_inject("claude", "invalid", &opts).unwrap_err();
        assert!(err.to_string().contains("invalid_launch_path:invalid"));
    }

    #[test]
    fn agy_watch_restart_custom_prompt_takes_effect_and_invalid_falls_back() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join(".config").join("codinghub");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let prompts_path = cfg_dir.join("system-prompts.md");

        let mut env = BTreeMap::new();
        env.insert(
            "CODINGHUB_WATCH_SCRIPT".to_string(),
            "/repo/scripts/watch-once.mjs".to_string(),
        );
        env.insert(
            "CODINGHUB_WATCH_DIR".to_string(),
            "/proj/work/runtime/mail-watch/leader".to_string(),
        );

        let empty_proc_env = BTreeMap::new();

        // 0) Built-in prompt stays byte-identical to config/defaults/system-prompts.md
        let default_md = include_str!("../../../config/defaults/system-prompts.md");
        assert_eq!(parse_agy_watch_restart_section(default_md).as_deref(), Some(AGY_WATCH_RESTART_PROMPT));

        // 1) Legacy `node <watch_var>` in user file is stripped in memory without modifying disk
        for var in [
            "\"$CODINGHUB_WATCH_SCRIPT\"", "'$CODINGHUB_WATCH_SCRIPT'", "$CODINGHUB_WATCH_SCRIPT",
            "\"${CODINGHUB_WATCH_SCRIPT}\"", "'${CODINGHUB_WATCH_SCRIPT}'", "${CODINGHUB_WATCH_SCRIPT}",
        ] {
            let raw = format!("## [agy_watch_restart] 自定义\n```prompt\n自定义布防提示：请运行 node {var} 后立刻结束本轮。\n```\n");
            std::fs::write(&prompts_path, &raw).unwrap();
            let args = build_agy_watch_restart_args_with_env(&env, Some(tmp.path()), &empty_proc_env);
            assert_eq!(args, vec![format!("自定义布防提示：请运行 {var} 后立刻结束本轮。")]);
            assert_eq!(std::fs::read_to_string(&prompts_path).unwrap(), raw);
        }

        // 2) Invalid custom prompt (missing $CODINGHUB_WATCH_SCRIPT) falls back to built-in
        std::fs::write(
            &prompts_path,
            "## [agy_watch_restart] 缺锚点\n```prompt\n没有脚本变量的非法提示词\n```\n",
        )
        .unwrap();
        let fallback_args =
            build_agy_watch_restart_args_with_env(&env, Some(tmp.path()), &empty_proc_env);
        assert_eq!(
            fallback_args,
            vec![AGY_WATCH_RESTART_PROMPT.to_string()]
        );
    }

    #[test]
    fn claude_settings_serializes_type_before_command() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = resolve_panel_mail_inject(
            "claude",
            "order-test",
            tmp.path(),
            tmp.path(),
            tmp.path(),
        )
        .unwrap();
        let idx = claude
            .argv
            .iter()
            .position(|t| t == "--settings")
            .expect("claude --settings");
        let raw = &claude.argv[idx + 1];
        let type_pos = raw.find("\"type\":\"command\"").expect("type field");
        let cmd_pos = raw.find("\"command\":\"").expect("command field");
        assert!(type_pos < cmd_pos, "expected type before command in {raw}");
        assert!(raw.contains("claude-stop-hook.sh"), "expected .sh hook in {raw}");
        assert!(!raw.contains("\"command\":\"node "), "must not contain node prefix in {raw}");
    }

    #[test]
    fn t856_seat_role_env_and_verified_cli_guardrails_with_negative_cases() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        let non_solo_roster = "\
| 名字 | 职位 | 引擎 | 状态 | native_id |
| :--- | :--- | :--- | :--- | :--- |
| leader | leader | claude | 🟢闲 | sess-l |
| supervisor | supervisor | codex | 🟢闲 | sess-s |
";
        std::fs::write(proj.join("ledger/roster.md"), non_solo_roster).unwrap();

        // 1) Non-solo leader on claude (cwd != project_root across panel/revive/rotate):
        //    env + 0600 system prompt file + --disallowedTools=Agent,Task, ZERO absolute paths in plan.files
        let sub_cwd = proj.join("repo");
        std::fs::create_dir_all(&sub_cwd).unwrap();
        let claude_leader =
            resolve_panel_mail_inject("claude", "leader", &proj, &sub_cwd, tmp.path()).unwrap();
        assert_eq!(
            claude_leader.env.get("CODINGHUB_SEAT_NAME").map(String::as_str),
            Some("leader")
        );
        assert_eq!(
            claude_leader.env.get("CODINGHUB_SEAT_ROLE").map(String::as_str),
            Some("leader")
        );
        assert_eq!(
            claude_leader.env.get("CODINGHUB_PROJECT_ROOT").map(String::as_str),
            Some(proj.to_string_lossy().as_ref())
        );
        assert!(
            claude_leader.files.iter().all(|f| !Path::new(&f.path).is_absolute()),
            "plan.files must never contain absolute paths: {:?}",
            claude_leader.files
        );
        let sp_idx = claude_leader
            .argv
            .iter()
            .position(|a| a == "--append-system-prompt-file")
            .expect("claude leader must receive --append-system-prompt-file");
        let sp_path = PathBuf::from(&claude_leader.argv[sp_idx + 1]);
        assert!(sp_path.exists(), "seat system prompt file must exist");
        let sp_text = std::fs::read_to_string(&sp_path).unwrap();
        assert!(sp_text.contains("非独奏") && sp_text.contains("human 当面提问"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&sp_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "seat system prompt file must be 0600");
        }
        // 1a) Non-solo leader WITHOUT subcli on claude: removes --disallowedTools=Agent,Task
        //     and attaches PreToolUse leader-pretool-hook
        assert!(
            !claude_leader.argv.iter().any(|a| a == "--disallowedTools=Agent,Task"),
            "non-solo claude leader without subcli must drop --disallowedTools=Agent,Task"
        );
        assert!(
            claude_leader.argv.iter().any(|a| a.contains("leader-pretool-hook")),
            "non-solo claude leader without subcli must attach leader-pretool-hook: {:?}",
            claude_leader.argv
        );

        // 1b) Non-solo leader WITH enabled subcli on claude/codex: keeps disable flags
        let sub_proj = tmp.path().join("subcli-proj");
        std::fs::create_dir_all(sub_proj.join("ledger")).unwrap();
        let subcli_roster = format!(
            "{non_solo_roster}\n## subcli\n| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| subcli3 | leader | leader | opencode |  |  | 🟢 |  |\n"
        );
        std::fs::write(sub_proj.join("ledger/roster.md"), &subcli_roster).unwrap();
        let claude_leader_sub =
            resolve_panel_mail_inject("claude", "leader", &sub_proj, &sub_proj, tmp.path()).unwrap();
        assert!(claude_leader_sub.argv.iter().any(|a| a == "--disallowedTools=Agent,Task"));
        let codex_leader_sub =
            resolve_panel_mail_inject("codex", "leader", &sub_proj, &sub_proj, tmp.path()).unwrap();
        assert_eq!(
            codex_leader_sub.argv.windows(2).filter(|w| w == &["--disable", "multi_agent_v2"]).count(),
            1
        );
        assert_eq!(
            codex_leader_sub.argv.windows(2).filter(|w| w == &["--disable", "multi_agent"]).count(),
            1
        );

        // 1c) Unwritable prompt file: skip --append-system-prompt-file, launch still succeeds
        let bad_proj = tmp.path().join("bad-proj");
        std::fs::create_dir_all(bad_proj.join("ledger")).unwrap();
        std::fs::write(bad_proj.join("ledger/roster.md"), &subcli_roster).unwrap();
        std::fs::create_dir_all(bad_proj.join("work/runtime/seat-system-leader.md")).unwrap();
        let unwritable =
            resolve_panel_mail_inject("claude", "leader", &bad_proj, &bad_proj, tmp.path())
                .expect("unwritable prompt file must not fail launch");
        assert!(
            !unwritable.argv.iter().any(|a| a == "--append-system-prompt-file"),
            "unwritable prompt file must not emit --append-system-prompt-file"
        );
        assert!(unwritable.argv.iter().any(|a| a == "--disallowedTools=Agent,Task"));
        assert_eq!(
            unwritable.env.get("CODINGHUB_SEAT_ROLE").map(String::as_str),
            Some("leader")
        );

        // 2) Non-solo leader WITHOUT subcli on codex: keeps --disable multi_agent* (no unverified agents.read_only)
        let codex_leader =
            resolve_panel_mail_inject("codex", "leader", &proj, &sub_cwd, tmp.path()).unwrap();
        assert_eq!(
            codex_leader.env.get("CODINGHUB_SEAT_ROLE").map(String::as_str),
            Some("leader")
        );
        assert!(codex_leader.argv.windows(2).any(|w| w == &["--disable", "multi_agent_v2"]));
        assert!(codex_leader.argv.windows(2).any(|w| w == &["--disable", "multi_agent"]));
        assert!(!codex_leader.argv.iter().any(|a| a.contains("agents.read_only")));

        // 3) Project seat on agy: injects app data dir, real orchestrator flag, sharedServer=off, .agents/hooks.json (no matcher="*")
        let agy_leader =
            resolve_panel_mail_inject("agy", "leader", &proj, &sub_cwd, tmp.path()).unwrap();
        assert_eq!(
            agy_leader.env.get("CODINGHUB_SEAT_ROLE").map(String::as_str),
            Some("leader")
        );
        assert!(agy_leader.env.contains_key("CODINGHUB_AGENT_PANEL_DATA_DIR"));
        assert!(agy_leader.env.contains_key("CODINGHUB_AGY_APP_DATA_DIR"));
        assert_eq!(
            agy_leader.env.get("CODINGHUB_AGY_LAUNCH_ORCHESTRATOR").map(String::as_str),
            Some("0")
        );
        assert!(agy_leader.argv.iter().any(|a| a.contains("sharedServer")));
        let hooks_txt = std::fs::read_to_string(proj.join(".agents/hooks.json")).unwrap();
        assert!(hooks_txt.contains("agy-pretool-hook"));
        assert!(!hooks_txt.contains(r#""matcher": "*""#));
        assert!(!agy_leader.argv.iter().any(|a| a.contains("disallowedTools")));
        assert!(!agy_leader.argv.iter().any(|a| a == "--disable"));

        // 3b) R2: Orchestrator settings.json sets LAUNCH_ORCHESTRATOR=1 & corrupt hooks.json is preserved untouched
        let orch_home = tmp.path().join("orch-home");
        std::fs::create_dir_all(orch_home.join(".gemini/antigravity-cli")).unwrap();
        std::fs::write(
            orch_home.join(".gemini/antigravity-cli/settings.json"),
            r#"{"model":"gemini-pro-orchestrator"}"#,
        ).unwrap();
        let corrupt_proj = tmp.path().join("corrupt-hooks-proj");
        std::fs::create_dir_all(corrupt_proj.join("ledger")).unwrap();
        std::fs::create_dir_all(corrupt_proj.join(".agents")).unwrap();
        std::fs::write(corrupt_proj.join("ledger/roster.md"), &subcli_roster).unwrap();
        std::fs::write(corrupt_proj.join(".agents/hooks.json"), "{ // user jsonc").unwrap();
        let agy_orch = resolve_panel_mail_inject("agy", "leader", &corrupt_proj, &corrupt_proj, &orch_home).unwrap();
        assert_eq!(agy_orch.env.get("CODINGHUB_AGY_LAUNCH_ORCHESTRATOR").map(String::as_str), Some("1"));
        assert_eq!(
            agy_orch.env.get("CODINGHUB_AGY_APP_DATA_DIR").map(String::as_str),
            Some(orch_home.join(".gemini/antigravity-cli").to_string_lossy().as_ref())
        );
        assert_eq!(std::fs::read_to_string(corrupt_proj.join(".agents/hooks.json")).unwrap(), "{ // user jsonc");
        assert!(agy_orch.env.contains_key("CODINGHUB_AGY_HOOKS_JSON_ERROR"));
        assert!(std::fs::read_to_string(corrupt_proj.join("work/runtime/agy-hook.log")).unwrap().contains("[ERROR]"));

        // 4) Negative case: supervisor NEVER receives prompt file, disallowedTools, or codex --disable
        let claude_sup =
            resolve_panel_mail_inject("claude", "supervisor", &proj, &sub_cwd, tmp.path()).unwrap();
        assert_eq!(
            claude_sup.env.get("CODINGHUB_SEAT_ROLE").map(String::as_str),
            Some("supervisor")
        );
        assert!(!claude_sup.argv.iter().any(|a| a == "--append-system-prompt-file"));
        assert!(!claude_sup.argv.iter().any(|a| a.contains("disallowedTools")));
        assert!(!proj.join("work/runtime/seat-system-supervisor.md").exists());
        let codex_sup =
            resolve_panel_mail_inject("codex", "supervisor", &proj, &sub_cwd, tmp.path()).unwrap();
        assert!(!codex_sup.argv.iter().any(|a| a == "--disable"));

        // 5) Negative case: solo leader (0 active supervisors) is NOT restricted and gets no prompt file
        let solo_proj = tmp.path().join("solo-proj");
        std::fs::create_dir_all(solo_proj.join("ledger")).unwrap();
        let solo_roster = "\
| 名字 | 职位 | 引擎 | 状态 | native_id |
| :--- | :--- | :--- | :--- | :--- |
| leader | leader | claude | 🟢闲 | sess-l |
| supervisor | supervisor | codex | 停用 | sess-s |
";
        std::fs::write(solo_proj.join("ledger/roster.md"), solo_roster).unwrap();
        let solo_claude =
            resolve_panel_mail_inject("claude", "leader", &solo_proj, &solo_proj, tmp.path())
                .unwrap();
        assert_eq!(
            solo_claude.env.get("CODINGHUB_SEAT_ROLE").map(String::as_str),
            Some("leader")
        );
        assert!(!solo_claude.argv.iter().any(|a| a == "--append-system-prompt-file"));
        assert!(!solo_claude.argv.iter().any(|a| a.contains("disallowedTools")));
        assert!(!solo_proj.join("work/runtime/seat-system-leader.md").exists());
        let solo_codex =
            resolve_panel_mail_inject("codex", "leader", &solo_proj, &solo_proj, tmp.path())
                .unwrap();
        assert!(!solo_codex.argv.iter().any(|a| a == "--disable"));

        // 6) Negative case: non-project session (project_root=None) receives zero T856 env/argv/files
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let non_proj_cwd = tmp.path().join("standalone-cwd");
        std::fs::create_dir_all(&non_proj_cwd).unwrap();
        let non_proj = assemble_mail_channel_inject(
            "claude",
            "panel",
            &MailInjectOptions {
                project_root: None,
                cwd: Some(non_proj_cwd),
                seat_key: Some("leader".to_string()),
                engines_json_override: Some(repo_root.join("scripts/engines.json")),
                scripts_dir_override: Some(repo_root.join("scripts")),
                data_dir: None,
                user_home: Some(tmp.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!non_proj.env.contains_key("CODINGHUB_SEAT_NAME"));
        assert!(!non_proj.env.contains_key("CODINGHUB_SEAT_ROLE"));
        assert!(!non_proj.env.contains_key("CODINGHUB_PROJECT_ROOT"));
        assert!(!non_proj.argv.iter().any(|a| a == "--append-system-prompt-file"));
        assert!(!non_proj.argv.iter().any(|a| a.contains("disallowedTools")));

        // 7) Negative case: missing roster.md fails open without breaking session launch
        let no_roster_proj = tmp.path().join("no-roster");
        std::fs::create_dir_all(&no_roster_proj).unwrap();
        let missing = resolve_panel_mail_inject(
            "claude",
            "leader",
            &no_roster_proj,
            &no_roster_proj,
            tmp.path(),
        )
        .expect("missing roster.md must not fail launch");
        assert!(!missing.env.contains_key("CODINGHUB_SEAT_ROLE"));
        assert!(!missing.argv.iter().any(|a| a == "--append-system-prompt-file"));
        assert!(!missing.argv.iter().any(|a| a.contains("disallowedTools")));
    }
}
