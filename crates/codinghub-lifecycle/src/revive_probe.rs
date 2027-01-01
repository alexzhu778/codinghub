//! Stage 207-S2 (T892): fail-closed native session probing, separate presence
//! tracking, 0-turn cold-start classification, codex lock disambiguation, and
//! agy untrusted-directory fast-fail detection.

use crate::revive::{NativeProbe, ReviveMemberObs};
use crate::roster;
use crate::watchdog::TerminalObservation;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub const PRESENCE_REL_PATH: &str = "work/runtime/seat-session-presence.json";
pub const BLOCKED_DIR_TRUST_REASON: &str = "blocked_directory_trust";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeatSessionPresence {
    pub native_id: String,
    pub transcript_seen: bool,
    pub checked_alive_absent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MissingNativeDisposition {
    ColdStartZeroTurn { old_native_id: String },
    Broken { reason: &'static str, detail: String },
}

pub fn presence_file_path(root: &Path) -> PathBuf {
    root.join(PRESENCE_REL_PATH)
}

pub fn is_usable_native_id(native_id: Option<&str>) -> bool {
    native_id.map(str::trim).is_some_and(|id| !id.is_empty() && !matches!(id, "?" | "—"))
}

/// Reads `<root>/work/runtime/seat-session-presence.json`.
/// Any missing, unreadable, or corrupt file yields an empty map (fail-closed).
pub fn read_presence_map(root: &Path) -> BTreeMap<String, SeatSessionPresence> {
    let Ok(raw) = std::fs::read_to_string(presence_file_path(root)) else { return BTreeMap::new() };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else { return BTreeMap::new() };
    if !val.is_object() { return BTreeMap::new(); }
    serde_json::from_value(val).unwrap_or_default()
}

/// Atomically writes `map` via same-directory temp file + sync + rename.
pub fn write_presence_map_atomic(root: &Path, map: &BTreeMap<String, SeatSessionPresence>) -> Result<(), String> {
    let target = presence_file_path(root);
    let parent = target.parent().ok_or_else(|| "presence parent missing".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| format!("create presence dir: {e}"))?;
    let tmp = parent.join(format!(".seat-session-presence.{}.{}.tmp", std::process::id(), crate::traits::random_hex(8)));
    let body = serde_json::to_string_pretty(map).map_err(|e| format!("serialize presence: {e}"))?;
    let res = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        std::fs::rename(&tmp, &target)
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write presence atomic: {e}"));
    }
    Ok(())
}

/// Records presence for `(seat, native_id)` with sticky `transcript_seen`.
/// Once `transcript_seen` is `true` for the same `(seat, native_id)`, it never flips back.
pub fn record_seat_presence(
    root: &Path,
    seat: &str,
    engine: Option<&str>,
    native_id: &str,
    transcript_exists: bool,
    now_ms: i64,
) -> Result<Option<SeatSessionPresence>, String> {
    let (seat, nid) = (seat.trim(), native_id.trim());
    if seat.is_empty() || !is_usable_native_id(Some(nid)) { return Ok(None); }
    let mut map = read_presence_map(root);
    let next = match map.get(seat) {
        Some(prev) if prev.native_id == nid => {
            let seen = prev.transcript_seen || transcript_exists;
            let absent = prev.checked_alive_absent || !seen;
            if prev.transcript_seen == seen && prev.checked_alive_absent == absent && prev.engine.as_deref() == engine {
                return Ok(Some(prev.clone()));
            }
            SeatSessionPresence { native_id: nid.into(), transcript_seen: seen, checked_alive_absent: absent, updated_ms: Some(now_ms), engine: engine.map(str::to_string) }
        }
        _ => SeatSessionPresence { native_id: nid.into(), transcript_seen: transcript_exists, checked_alive_absent: !transcript_exists, updated_ms: Some(now_ms), engine: engine.map(str::to_string) },
    };
    map.insert(seat.to_string(), next.clone());
    write_presence_map_atomic(root, &map)?;
    Ok(Some(next))
}

/// Reads NUL-delimited `/proc/<pid>/environ` into a map.
pub fn read_proc_environ(pid: Option<i64>, proc_root: &Path) -> HashMap<String, String> {
    let Some(pid) = pid.filter(|&p| p > 0) else { return HashMap::new() };
    let Ok(bytes) = std::fs::read(proc_root.join(pid.to_string()).join("environ")) else { return HashMap::new() };
    bytes.split(|&b| b == 0).filter_map(|e| {
        let (k, v) = std::str::from_utf8(e).ok()?.split_once('=')?;
        (!k.is_empty()).then(|| (k.to_string(), v.to_string()))
    }).collect()
}

fn non_empty_opt(v: Option<&str>) -> Option<String> {
    v.map(str::trim).filter(|s| !s.is_empty() && *s != "—").map(str::to_string)
}

/// Resolves real `HOME`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME` in priority order:
/// `/proc/<shell_pid>/environ` (pane) -> `env` map (daemon) -> `account_home` -> `host_home`.
/// Both pane `HOME` (`probe.home`) and daemon `HOME` (`probe.host_home`) remain search candidates.
#[allow(clippy::too_many_arguments)]
pub fn build_native_probe(
    engine: Option<&str>,
    env: &HashMap<String, String>,
    shell_pid: Option<i64>,
    account_home: Option<&str>,
    claude_iso_dir: Option<PathBuf>,
    agy_home: Option<String>,
    member_home: Option<String>,
    host_home: &Path,
    proc_root: &Path,
) -> NativeProbe {
    let proc_env = read_proc_environ(shell_pid, proc_root);
    let pick = |k: &str| {
        non_empty_opt(proc_env.get(k).map(String::as_str))
            .or_else(|| non_empty_opt(env.get(k).map(String::as_str)))
    };
    let pane_home = non_empty_opt(proc_env.get("HOME").map(String::as_str));
    let daemon_home = non_empty_opt(env.get("HOME").map(String::as_str))
        .unwrap_or_else(|| host_home.to_string_lossy().to_string());
    let acct = non_empty_opt(account_home);
    let claude_config_dir = claude_iso_dir
        .or_else(|| (engine == Some("claude")).then(|| pick("CLAUDE_CONFIG_DIR")).flatten().map(PathBuf::from))
        .or_else(|| (engine == Some("claude")).then(|| acct.as_ref().map(PathBuf::from)).flatten());
    NativeProbe {
        claude_config_dir,
        codex_home: if engine == Some("codex") { acct.clone().or_else(|| pick("CODEX_HOME")) } else { None },
        kimi_home: (engine == Some("kimi")).then(|| acct.clone()).flatten(),
        grok_home: (engine == Some("grok")).then(|| acct.clone()).flatten(),
        agy_home,
        home: pane_home.or_else(|| non_empty_opt(member_home.as_deref())).or_else(|| Some(daemon_home.clone())),
        host_home: Some(PathBuf::from(daemon_home)),
        proc_root: proc_root.to_path_buf(),
    }
}

/// Online-seat observation hook called from `revive::needs_heal` on every tick.
pub fn observe_online_seat_presence(
    obs: &ReviveMemberObs,
    root: Option<&Path>,
    env: &HashMap<String, String>,
    proc_root: &Path,
    now_ms: i64,
) {
    let Some(root) = root else { return };
    if obs.g.error || obs.g.state.as_deref() != Some("live") { return; }
    let Some(nid) = obs.native_id().filter(|id| is_usable_native_id(Some(id))) else { return };
    if read_presence_map(root).get(obs.role()).is_some_and(|p| p.native_id == nid && p.transcript_seen) {
        return;
    }
    let shell_pid = obs.g.fg_pid.or(obs.g.pid);
    let host_home = non_empty_opt(env.get("HOME").map(String::as_str))
        .map(PathBuf::from).unwrap_or_else(|| crate::test_guard::home_dir_path(None));
    let probe = build_native_probe(
        obs.engine(), env, shell_pid,
        obs.g.labels.get("agent_panel.account_home").map(String::as_str),
        None, obs.g.labels.get("codinghub.agy_home").cloned(),
        obs.member.home.clone(), &host_home, proc_root,
    );
    let exists = crate::revive::native_file_exists(obs.engine(), Some(nid), &probe);
    if !exists && read_proc_environ(shell_pid, proc_root).is_empty() {
        return;
    }
    let _ = record_seat_presence(root, obs.role(), obs.engine(), nid, exists, now_ms);
}

/// Sample 1 invariant: Claude writes `"promptedAt"` to `sessions/<pid>.json`
/// after the first user turn. If present while `<id>.jsonl` is missing, refuse cold-start.
pub fn claude_session_has_prompted_at(probe: &NativeProbe, native_id: &str) -> bool {
    let mut dirs: Vec<PathBuf> = probe.claude_config_dir.iter().map(|c| c.join("sessions")).collect();
    for home in native_probe_homes(probe) {
        let cand = home.join(".claude").join("sessions");
        if !dirs.contains(&cand) { dirs.push(cand); }
    }
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") { continue; }
            let Ok(raw) = std::fs::read_to_string(&p) else { continue };
            let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
            if v.get("sessionId").and_then(Value::as_str) == Some(native_id)
                && v.get("promptedAt").is_some_and(|x| !x.is_null())
            {
                return true;
            }
        }
    }
    false
}

/// Fail-closed classifier for missing native transcripts (Erratum 1 + Sample 1).
pub fn classify_missing_native_session(
    root: &Path,
    seat: &str,
    engine: Option<&str>,
    native_id: Option<&str>,
    probe: &NativeProbe,
) -> MissingNativeDisposition {
    let Some(nid) = native_id.map(str::trim).filter(|id| is_usable_native_id(Some(id))) else {
        return MissingNativeDisposition::Broken { reason: "broken", detail: "native_id 缺失或无效（拒绝冷启动）".into() };
    };
    let map = read_presence_map(root);
    let Some(rec) = map.get(seat) else {
        return MissingNativeDisposition::Broken { reason: "broken", detail: format!("原生会话在盘上找不到：seat-session-presence 缺少 {seat} 记录（fail-closed，拒绝冷启动）") };
    };
    if rec.native_id != nid {
        return MissingNativeDisposition::Broken { reason: "broken", detail: "presence native_id 不匹配（拒绝冷启动）".into() };
    }
    if rec.transcript_seen || !rec.checked_alive_absent {
        return MissingNativeDisposition::Broken { reason: "broken", detail: format!("session {nid} 曾有 transcript 或未经存活缺席确认（拒绝冷启动）") };
    }
    if engine == Some("claude") && claude_session_has_prompted_at(probe, nid) {
        return MissingNativeDisposition::Broken { reason: "broken", detail: "claude sessions/*.json 含 promptedAt，但 jsonl 缺失（拒绝冷启动）".into() };
    }
    MissingNativeDisposition::ColdStartZeroTurn { old_native_id: nid.to_string() }
}

/// Strips resume/session arguments so a 0-turn cold-start launches fresh in the same terminal.
pub fn strip_resume_args_for_cold_start(tokens: &[String], old_native_id: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "resume" { i += 1; continue; }
        if !old_native_id.is_empty() && t == old_native_id { i += 1; continue; }
        if matches!(t, "--resume" | "-r" | "--session" | "--session-id" | "--conversation") { i += if !old_native_id.is_empty() && i + 1 < tokens.len() && tokens[i + 1] == old_native_id { 2 } else { 1 }; continue; }
        if t.starts_with("--") && t.split_once('=').is_some_and(|(_, v)| !old_native_id.is_empty() && v == old_native_id) { i += 1; continue; }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

/// Detects untrusted directory block via `hc get` status (Sample 3).
pub fn is_trust_block_status(status_state: Option<&str>, status_msg: &str) -> bool {
    status_state == Some("blocked") && status_msg.to_ascii_lowercase().contains("trust this folder?")
}

fn is_agy_trust_prompt_tail(screen_text: &str) -> bool {
    let plain = crate::watchdog::strip_ansi(screen_text);
    let lines: Vec<&str> = plain.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(14)..].join("\n").to_ascii_lowercase();
    (tail.contains("do you trust") || tail.contains("trust this folder?"))
        && tail.contains("yes, i trust this folder")
}

/// Detects untrusted directory block via `hc get` blocked status (preferred for all engines),
/// with screen-tail fallback ONLY for `agy` (last 14 non-empty lines, question + option).
pub fn is_trust_block_observation(
    engine: Option<&str>,
    g: Option<&TerminalObservation>,
    screen_text: &str,
) -> bool {
    g.is_some_and(|obs| is_trust_block_status(obs.status_state.as_deref(), &obs.status_msg))
        || (engine == Some("agy") && is_agy_trust_prompt_tail(screen_text))
}

// --- Extracted pure probe helpers from revive.rs ---

pub(crate) fn expand_home_candidates(raw: &str, homes: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for home in homes {
        if let Some(expanded) = roster::expand_tilde(raw, home) {
            let p = PathBuf::from(expanded);
            if !out.contains(&p) { out.push(p); }
        }
    }
    if out.is_empty() && let Some(expanded) = roster::expand_tilde(raw, &crate::test_guard::home_dir_path(None)) {
        out.push(PathBuf::from(expanded));
    }
    out
}

pub(crate) fn collect_files_recursive(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() { stack.push(p); }
            else if p.extension().is_some_and(|e| e == suffix) { out.push(p); }
        }
    }
    out
}

pub(crate) fn find_codex_rollout_in_dir(sessions_dir: &Path, native_id: &str) -> Option<PathBuf> {
    if native_id.is_empty() || !sessions_dir.exists() { return None; }
    collect_files_recursive(sessions_dir, "jsonl").into_iter().find(|f| f.file_name().is_some_and(|n| n.to_string_lossy().contains(native_id)))
}

pub(crate) fn safe_sqlite_ident(name: &str) -> Option<String> {
    (!name.is_empty() && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then(|| format!("\"{name}\""))
}

pub(crate) fn native_probe_homes(probe: &NativeProbe) -> Vec<PathBuf> {
    let host = probe.host_home.clone().unwrap_or_else(|| crate::test_guard::home_dir_path(None));
    let mut homes = Vec::new();
    for c in [probe.kimi_home.clone(), probe.agy_home.clone(), probe.home.clone(), Some(host.to_string_lossy().to_string())].into_iter().flatten() {
        let p = PathBuf::from(c);
        if !homes.contains(&p) { homes.push(p); }
    }
    homes
}
