use crate::herdr_adapter::{
    canonical_terminal_id, find_member_by_names, find_terminal_by_id, terminal_names,
    NormalizedTerminal,
};
use crate::registry::{
    has_roster, is_projects_registered_dir, list_projects_only_dirs, parse_roster_file,
    safe_realpath,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CallerContext {
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default, rename = "hcTerminalId", alias = "hcTermId", alias = "hcTerm")]
    pub hc_terminal_id: Option<String>,
    #[serde(default, rename = "projectRoot")]
    pub project_root: Option<String>,
    #[serde(default)]
    pub seat: Option<String>,
    #[serde(default, rename = "subcliJob")]
    pub subcli_job: Option<String>,
    #[serde(default, rename = "subcliName")]
    pub subcli_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

/// Normalize caller language strictly to `"zh"` or `"en"` (matching legacy `normalizeOpsLang`).
pub fn normalize_caller_lang(raw: Option<&str>) -> Option<&'static str> {
    let s = raw?.trim().to_ascii_lowercase();
    match s.as_str() {
        "zh" => Some("zh"),
        "en" => Some("en"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectResolveResult {
    pub ok: bool,
    #[serde(rename = "projectRoot")]
    pub project_root: Option<String>,
    pub source: String,
    pub role: Option<String>,
    pub seat: Option<String>,
    pub position: Option<String>,
    #[serde(rename = "hcTerm")]
    pub hc_term: Option<String>,
    #[serde(rename = "isSubcli")]
    pub is_subcli: bool,
    #[serde(rename = "subcliJob")]
    pub subcli_job: Option<String>,
    #[serde(rename = "subcliName")]
    pub subcli_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

pub fn proc_root_from_env(env: &HashMap<String, String>) -> PathBuf {
    env.get("CODINGHUB_SUBCLI_PROC_ROOT")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/proc"))
}

fn read_proc_env(proc_root: &Path, pid: u32) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(bytes) = std::fs::read(proc_root.join(pid.to_string()).join("environ")) else {
        return map;
    };
    for part in bytes.split(|b| *b == 0) {
        if part.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(part);
        if let Some((k, v)) = s.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

fn read_proc_ppid(proc_root: &Path, pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let after = stat.get(rparen + 2..)?;
    let mut fields = after.split_whitespace();
    let _state = fields.next()?;
    let ppid_str = fields.next()?;
    let ppid = ppid_str.parse::<u32>().ok()?;
    if ppid == 0 || ppid == pid {
        None
    } else {
        Some(ppid)
    }
}

struct AncestorScan {
    hc_terminal_id: Option<String>,
    project_root: Option<String>,
    seat: Option<String>,
    subcli_job: Option<String>,
    subcli_name: Option<String>,
    is_subcli_flag: bool,
    pids: Vec<u32>,
}

fn scan_proc_ancestors(proc_root: &Path, start_pid: u32) -> AncestorScan {
    let mut out = AncestorScan {
        hc_terminal_id: None,
        project_root: None,
        seat: None,
        subcli_job: None,
        subcli_name: None,
        is_subcli_flag: false,
        pids: Vec::new(),
    };
    let mut cur = Some(start_pid);
    // C1483 §3.5: Keep 64-layer ancestor scan depth cap and recognize CODINGHUB_SUBCLI=1.
    for _ in 0..64 {
        let Some(pid) = cur else {
            break;
        };
        if pid <= 1 || out.pids.contains(&pid) {
            break;
        }
        out.pids.push(pid);
        let env = read_proc_env(proc_root, pid);
        if out.hc_terminal_id.is_none() {
            out.hc_terminal_id = env
                .get("HC_TERMINAL_ID")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
        if out.project_root.is_none() {
            out.project_root = env
                .get("CODINGHUB_PROJECT_ROOT")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
        if out.seat.is_none() {
            out.seat = env
                .get("CODINGHUB_SEAT")
                .or_else(|| env.get("CODINGHUB_ROLE"))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
        if out.subcli_job.is_none() {
            out.subcli_job = env
                .get("CODINGHUB_SUBCLI_JOB")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
        if out.subcli_name.is_none() {
            out.subcli_name = env
                .get("CODINGHUB_SUBCLI_NAME")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
        if !out.is_subcli_flag && env.get("CODINGHUB_SUBCLI").map(|s| s.trim()) == Some("1") {
            out.is_subcli_flag = true;
        }
        cur = read_proc_ppid(proc_root, pid);
    }
    out
}

fn find_terminal_address_by_ancestors(
    live_terminals: &[NormalizedTerminal],
    ancestor_pids: &[u32],
) -> Option<String> {
    if ancestor_pids.is_empty() {
        return None;
    }
    for pid in ancestor_pids {
        if let Some(t) = live_terminals
            .iter()
            .find(|t| t.pid == Some(*pid) || t.fg_pid == Some(*pid))
            && let Some(addr) = t
                .address
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "—")
        {
            return Some(addr.to_string());
        }
    }
    None
}

fn resolve_term_names(hc_term: &str, live_terminals: &[NormalizedTerminal]) -> (Vec<String>, String) {
    let trimmed = hc_term.trim();
    if let Some(t) = find_terminal_by_id(live_terminals, trimmed) {
        let mut names = terminal_names(t);
        if !names.iter().any(|n| n == trimmed) {
            names.push(trimmed.to_string());
        }
        let canon = t
            .address
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "—")
            .unwrap_or(trimmed)
            .to_string();
        (names, canon)
    } else {
        (vec![trimmed.to_string()], trimmed.to_string())
    }
}

fn match_seat_in_project(
    project_root: &Path,
    hc_term: Option<&str>,
    _seat_hint: Option<&str>,
    live_terminals: &[NormalizedTerminal],
) -> (Option<String>, Option<String>, Option<String>, Option<String>) {
    let Ok(roster) = parse_roster_file(project_root, "S") else {
        return (None, None, None, hc_term.map(ToString::to_string));
    };
    if let Some(term) = hc_term.map(str::trim).filter(|s| !s.is_empty() && *s != "—") {
        let (names, canon) = resolve_term_names(term, live_terminals);
        if let Some(m) = find_member_by_names(&roster.members, &names) {
            return (
                Some(m.role.clone()),
                Some(m.name.clone()),
                Some(m.position.clone()),
                Some(canon),
            );
        }
        return (None, None, None, Some(canon));
    }
    // C1479 §1.2: Self-reported `seat` / `CODINGHUB_SEAT` is ONLY a hint and
    // must NEVER grant seat identity or backfill another member's `hc_term`.
    (None, None, None, hc_term.map(ToString::to_string))
}

impl ProjectResolveResult {
    /// Normalize internal source labels to legacy RPC `via` values (`core/l2/resolver.mjs`).
    pub fn rpc_via(&self) -> &str {
        match self.source.as_str() {
            "cwd_registry" | "cwd_prefix" => "cwd",
            other => other,
        }
    }

    /// Wire shape matching `core/l3/methods.mjs::handleProjectResolve` and `core/l2/resolver.mjs`.
    pub fn to_rpc_value(&self) -> serde_json::Value {
        let in_hc = self.hc_term.as_deref().is_some_and(|s| !s.trim().is_empty());
        let unmapped = in_hc && self.seat.is_none() && self.role.is_none();
        // Host caller (no hcTerm and no matched member) resolves as `human` (`hostCaller()`).
        let is_host_human = !in_hc
            && self.role.is_none()
            && self.seat.is_none()
            && self.position.is_none();
        let role = if is_host_human {
            Some("human")
        } else {
            self.role.as_deref()
        };
        let name = if is_host_human {
            Some("human")
        } else {
            self.seat.as_deref()
        };
        let position = if is_host_human {
            Some("human")
        } else {
            self.position.as_deref()
        };
        serde_json::json!({
            "projectRoot": self.project_root,
            "via": self.rpc_via(),
            "caller": {
                "role": role,
                "name": name,
                "position": position,
                "hcTerm": self.hc_term,
                "inHc": in_hc,
                "unmapped": unmapped,
            },
        })
    }
}

pub fn resolve_project(
    explicit_project_root: Option<&str>,
    caller: &CallerContext,
    server_env: &HashMap<String, String>,
    live_terminals: &[NormalizedTerminal],
) -> ProjectResolveResult {
    let proc_root = proc_root_from_env(server_env);
    let ancestor = caller
        .pid
        .map(|p| scan_proc_ancestors(&proc_root, p))
        .unwrap_or(AncestorScan {
            hc_terminal_id: None,
            project_root: None,
            seat: None,
            subcli_job: None,
            subcli_name: None,
            is_subcli_flag: false,
            pids: Vec::new(),
        });

    // C1479 §1.1/§1.2: Do NOT trust identity keys smuggled via request `caller.env`.
    let subcli_job = ancestor
        .subcli_job
        .or_else(|| caller.subcli_job.clone())
        .filter(|s| !s.trim().is_empty());
    let subcli_name = ancestor
        .subcli_name
        .or_else(|| caller.subcli_name.clone())
        .filter(|s| !s.trim().is_empty());
    let is_subcli = subcli_job.is_some() || subcli_name.is_some() || ancestor.is_subcli_flag;

    // C1494: Prefer kernel ancestor PID match against live herdr terminals over
    // the spoofable `HC_TERMINAL_ID` environment variable. Only fall back to
    // env/caller hints when no ancestor PID matches any live terminal.
    let pid_term = find_terminal_address_by_ancestors(live_terminals, &ancestor.pids);
    let hc_term = pid_term
        .or(ancestor.hc_terminal_id)
        .or_else(|| caller.hc_terminal_id.clone())
        .filter(|s| !s.trim().is_empty());

    let seat_hint = ancestor
        .seat
        .or_else(|| caller.seat.clone())
        .filter(|s| !s.trim().is_empty());

    // 1) Explicit projectRoot param or caller.projectRoot
    let explicit = explicit_project_root
        .or(caller.project_root.as_deref())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    if let Some(dir_str) = explicit {
        let p = PathBuf::from(dir_str);
        if has_roster(&p) {
            let (role, seat, position, term) =
                match_seat_in_project(&p, hc_term.as_deref(), seat_hint.as_deref(), live_terminals);
            return ProjectResolveResult {
                ok: true,
                project_root: Some(p.to_string_lossy().into_owned()),
                source: "explicit".to_string(),
                role,
                seat,
                position,
                hc_term: term,
                is_subcli,
                subcli_job,
                subcli_name,
                reason: None,
            };
        }
        return ProjectResolveResult {
            ok: false,
            project_root: None,
            source: "unresolved".to_string(),
            role: None,
            seat: seat_hint,
            position: None,
            hc_term,
            is_subcli,
            subcli_job,
            subcli_name,
            reason: Some(format!("显式 projectRoot 缺少 ledger/roster.md: {dir_str}")),
        };
    }

    // 2) Caller env or ancestor CODINGHUB_PROJECT_ROOT
    let env_root = caller
        .env
        .get("CODINGHUB_PROJECT_ROOT")
        .cloned()
        .or(ancestor.project_root)
        .filter(|s| !s.trim().is_empty());
    if let Some(dir_str) = env_root {
        let p = PathBuf::from(&dir_str);
        let blocked = codinghub_project::test_guard::is_isolated_runtime_with_env(server_env)
            && codinghub_project::test_guard::is_real_registered_root_with_env(&p, server_env)
                .is_some();
        if !blocked && has_roster(&p) {
            let (role, seat, position, term) =
                match_seat_in_project(&p, hc_term.as_deref(), seat_hint.as_deref(), live_terminals);
            return ProjectResolveResult {
                ok: true,
                project_root: Some(p.to_string_lossy().into_owned()),
                source: "env".to_string(),
                role,
                seat,
                position,
                hc_term: term,
                is_subcli,
                subcli_job,
                subcli_name,
                reason: None,
            };
        }
    }

    // 3) Match hc_term across registered projects' roster.md (`projects.json` only)
    // C1486 §1: Always expand terminal address/name aliases before matching roster.
    let registered_dirs = list_projects_only_dirs(server_env);
    if let Some(ref term) = hc_term {
        let (names, canon) = resolve_term_names(term, live_terminals);
        for dir in &registered_dirs {
            if !has_roster(dir) {
                continue;
            }
            if let Ok(roster) = parse_roster_file(dir, "S")
                && let Some(m) = find_member_by_names(&roster.members, &names)
            {
                return ProjectResolveResult {
                    ok: true,
                    project_root: Some(dir.to_string_lossy().into_owned()),
                    source: "roster_term".to_string(),
                    role: Some(m.role.clone()),
                    seat: Some(m.name.clone()),
                    position: Some(m.position.clone()),
                    hc_term: Some(canon),
                    is_subcli,
                    subcli_job,
                    subcli_name,
                    reason: None,
                };
            }
        }
    }

    // 4) Exact cwd match against registered projects (never bypass projects.json registry)
    if let Some(cwd_str) = caller.cwd.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let cwd_path = PathBuf::from(cwd_str);
        if has_roster(&cwd_path) && is_projects_registered_dir(&cwd_path, server_env) {
            let (role, seat, position, term) =
                match_seat_in_project(&cwd_path, hc_term.as_deref(), seat_hint.as_deref(), live_terminals);
            return ProjectResolveResult {
                ok: true,
                project_root: Some(cwd_path.to_string_lossy().into_owned()),
                source: "cwd_registry".to_string(),
                role,
                seat,
                position,
                hc_term: term,
                is_subcli,
                subcli_job,
                subcli_name,
                reason: None,
            };
        }
        // Also check if cwd is inside a registered project dir (longest prefix match)
        let real_cwd = safe_realpath(&cwd_path);
        let mut best: Option<PathBuf> = None;
        for dir in &registered_dirs {
            if !has_roster(dir) {
                continue;
            }
            let real_dir = safe_realpath(dir);
            if real_cwd.starts_with(&real_dir)
                && best
                    .as_ref()
                    .map(|b| real_dir.as_os_str().len() > b.as_os_str().len())
                    .unwrap_or(true)
            {
                best = Some(dir.clone());
            }
        }
        if let Some(found) = best {
            let (role, seat, position, term) =
                match_seat_in_project(&found, hc_term.as_deref(), seat_hint.as_deref(), live_terminals);
            return ProjectResolveResult {
                ok: true,
                project_root: Some(found.to_string_lossy().into_owned()),
                source: "cwd_prefix".to_string(),
                role,
                seat,
                position,
                hc_term: term,
                is_subcli,
                subcli_job,
                subcli_name,
                reason: None,
            };
        }
    }

    ProjectResolveResult {
        ok: false,
        project_root: None,
        source: "unresolved".to_string(),
        role: None,
        seat: seat_hint,
        position: None,
        hc_term,
        is_subcli,
        subcli_job,
        subcli_name,
        reason: Some("未能在注册表项目中定位调用方归属（终端与 cwd 均未命中）".to_string()),
    }
}

/// C1483 §3.1: Single authoritative caller verification entry point in
/// `codinghub-core`. Combines the request's `caller` block with the
/// kernel-verified `SO_PEERCRED` `peer_pid` ancestor chain and REJECTS
/// requests whose self-reported `hcTermId`/`subcliJob` contradicts it.
pub fn verify_caller_strict(
    explicit_project_root: Option<&str>,
    caller: &CallerContext,
    peer_pid: Option<u32>,
    server_env: &HashMap<String, String>,
    live_terminals: &[NormalizedTerminal],
) -> Result<codinghub_rpc_types::VerifiedCaller, crate::CoreRpcError> {
    let (verified, mismatch) = verify_caller_inner(
        explicit_project_root,
        caller,
        peer_pid,
        server_env,
        live_terminals,
    );
    if let Some(reason) = mismatch {
        return Err(crate::CoreRpcError::new("ROLE_FORBIDDEN", reason, 2));
    }
    Ok(verified)
}

fn verify_caller_inner(
    explicit_project_root: Option<&str>,
    caller: &CallerContext,
    peer_pid: Option<u32>,
    server_env: &HashMap<String, String>,
    live_terminals: &[NormalizedTerminal],
) -> (codinghub_rpc_types::VerifiedCaller, Option<String>) {
    let mut effective_caller = caller.clone();
    if effective_caller.pid.is_none() {
        effective_caller.pid = peer_pid;
    }
    let resolved = resolve_project(
        explicit_project_root,
        &effective_caller,
        server_env,
        live_terminals,
    );

    let mut is_subcli = resolved.is_subcli;
    let mut subcli_job = resolved.subcli_job.clone();
    let mut subcli_name = resolved.subcli_name.clone();
    let mut hc_term = resolved.hc_term.clone();
    let mut seat = resolved.seat.clone();
    let mut position = resolved.position.clone();

    // C1479 §1.1: ALWAYS scan the kernel SO_PEERCRED `peer_pid` when present
    // (never only when `caller.pid != peer_pid`).
    let mut peer_mismatch: Option<String> = None;
    if let Some(ppid) = peer_pid {
        let proc_root = proc_root_from_env(server_env);
        let peer_scan = scan_proc_ancestors(&proc_root, ppid);
        let peer_subcli_job = peer_scan.subcli_job.filter(|s| !s.trim().is_empty());
        let peer_subcli_name = peer_scan.subcli_name.filter(|s| !s.trim().is_empty());
        if peer_subcli_job.is_some() || peer_subcli_name.is_some() || peer_scan.is_subcli_flag {
            if let Some(claimed_job) = caller
                .subcli_job
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && peer_subcli_job.as_deref().is_some_and(|pj| pj != claimed_job)
            {
                peer_mismatch = Some(format!(
                    "caller.subcliJob ({claimed_job}) 与对端真实子任务不一致"
                ));
            }
            is_subcli = true;
            if peer_subcli_job.is_some() {
                subcli_job = peer_subcli_job;
            }
            if peer_subcli_name.is_some() {
                subcli_name = peer_subcli_name;
            }
        }
        // C1494: Kernel ancestor PID match against live herdr terminals takes
        // strict priority over the caller-editable `HC_TERMINAL_ID` env var.
        let pid_term = find_terminal_address_by_ancestors(live_terminals, &peer_scan.pids);
        let env_term = peer_scan.hc_terminal_id.filter(|s| !s.trim().is_empty());
        let peer_term = if let Some(pt) = pid_term {
            let pt_canon = canonical_terminal_id(live_terminals, &pt);
            if let Some(et) = env_term.as_deref() {
                let et_canon = canonical_terminal_id(live_terminals, et);
                if et_canon != pt_canon {
                    tracing::warn!(
                        env_term = %et,
                        env_canon = %et_canon,
                        pid_term = %pt,
                        pid_canon = %pt_canon,
                        peer_pid = ppid,
                        "SO_PEERCRED env HC_TERMINAL_ID mismatch against owning terminal PID"
                    );
                    peer_mismatch = Some(format!(
                        "环境变量 HC_TERMINAL_ID ({et}) 与进程所属真实终端 ({pt}) 不一致"
                    ));
                }
            }
            Some(pt)
        } else {
            env_term
        };
        if let Some(pt) = peer_term {
            let pt_canon = canonical_terminal_id(live_terminals, &pt);
            let claimed_term = caller
                .hc_terminal_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(claimed) = claimed_term {
                let claimed_canon = canonical_terminal_id(live_terminals, claimed);
                if claimed_canon != pt_canon {
                    tracing::warn!(
                        claimed_term = %claimed,
                        claimed_canon = %claimed_canon,
                        peer_term = %pt,
                        peer_canon = %pt_canon,
                        peer_pid = ppid,
                        "SO_PEERCRED terminal mismatch: preferring kernel peer_pid terminal"
                    );
                    peer_mismatch = Some(format!(
                        "caller.hcTermId ({claimed}) 与对端真实终端 ({pt}) 不一致"
                    ));
                }
            }
            hc_term = Some(pt_canon.clone());
            if let Some(root_str) = resolved.project_root.as_deref() {
                let (_, s, p, _) = match_seat_in_project(
                    Path::new(root_str),
                    Some(&pt_canon),
                    None,
                    live_terminals,
                );
                seat = s;
                position = p;
            } else {
                seat = None;
                position = None;
            }
        }
    }

    let is_external = caller
        .env
        .get("CODINGHUB_EXTERNAL_FROM")
        .is_some_and(|s| !s.trim().is_empty());
    let is_host_human = !is_subcli
        && !is_external
        && hc_term.is_none()
        && seat.is_none()
        && position.is_none();
    let cwd = caller
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_default();
    let source = if is_external {
        "external".to_string()
    } else if is_host_human && resolved.source == "unresolved" {
        "host_human".to_string()
    } else {
        resolved.source
    };
    (
        codinghub_rpc_types::VerifiedCaller {
            seat,
            position,
            is_host_human,
            is_subcli,
            subcli_job,
            subcli_name,
            hc_term,
            cwd,
            project_root: resolved.project_root.map(PathBuf::from),
            is_external,
            source,
            pid: peer_pid.or(caller.pid),
            lang: normalize_caller_lang(caller.lang.as_deref()).map(str::to_string),
        },
        peer_mismatch,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fake_proc_node(proc_root: &Path, pid: u32, ppid: u32, env_pairs: &[(&str, &str)]) {
        let dir = proc_root.join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stat"), format!("{pid} (sh) S {ppid} 0 0 0 0\n")).unwrap();
        let mut raw = String::new();
        for (k, v) in env_pairs {
            raw.push_str(&format!("{k}={v}\0"));
        }
        std::fs::write(dir.join("environ"), raw.as_bytes()).unwrap();
    }

    #[test]
    fn codinghub_subcli_env_flag_sets_is_subcli() {
        let tmp = tempfile::tempdir().unwrap();
        write_fake_proc_node(tmp.path(), 500, 1, &[("CODINGHUB_SUBCLI", "1")]);
        let mut server_env = HashMap::new();
        server_env.insert(
            "CODINGHUB_SUBCLI_PROC_ROOT".to_string(),
            tmp.path().to_string_lossy().into_owned(),
        );
        let caller = CallerContext::default();
        let verified = verify_caller_strict(None, &caller, Some(500), &server_env, &[]).unwrap();
        assert!(verified.is_subcli, "CODINGHUB_SUBCLI=1 must mark caller as subcli");
        assert!(!verified.is_host_human);
    }

    #[test]
    fn ancestor_scan_depth_cap_is_64() {
        let tmp = tempfile::tempdir().unwrap();
        // Put CODINGHUB_SUBCLI=1 at hop 40 (beyond old 32 cap, within 64 cap).
        let base = 1000u32;
        write_fake_proc_node(tmp.path(), base, 1, &[("CODINGHUB_SUBCLI", "1")]);
        for i in 1..=40u32 {
            write_fake_proc_node(tmp.path(), base + i, base + i - 1, &[("PATH", "/usr/bin")]);
        }
        let mut server_env = HashMap::new();
        server_env.insert(
            "CODINGHUB_SUBCLI_PROC_ROOT".to_string(),
            tmp.path().to_string_lossy().into_owned(),
        );
        let caller = CallerContext::default();
        let verified =
            verify_caller_strict(None, &caller, Some(base + 40), &server_env, &[]).unwrap();
        assert!(
            verified.is_subcli,
            "ancestor at depth 40 must be reached with 64-layer cap"
        );
    }

    #[test]
    fn c1486_address_vs_name_normalization_both_roster_styles() {
        // Real terminals have HC_TERMINAL_ID = address ("t1xm", "t1xg"), while
        // rosters may write either name ("leader") or address ("t1xg").
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let proc_root = tmp.path().join("proc");
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        std::fs::write(
            proj.join("ledger/roster.md"),
            "# roster\n模式：M\n| 名字 | 职位 | 引擎 | hc 终端 | 原生会话 id |\n|---|---|---|---|---|\n| leader | leader | claude | leader | — |\n| supervisor2 | supervisor | codex | t1xg | — |\n",
        )
        .unwrap();
        let reg = tmp.path().join("projects.json");
        std::fs::write(
            &reg,
            serde_json::to_string(&serde_json::json!({
                "projects": [{ "dir": proj.to_string_lossy() }]
            }))
            .unwrap(),
        )
        .unwrap();
        write_fake_proc_node(&proc_root, 2001, 1, &[("HC_TERMINAL_ID", "t1xm")]);
        write_fake_proc_node(&proc_root, 2002, 1, &[("HC_TERMINAL_ID", "t1xg")]);

        let live = vec![
            NormalizedTerminal {
                address: Some("t1xm".to_string()),
                name: Some("leader".to_string()),
                state: Some("live".to_string()),
                ..Default::default()
            },
            NormalizedTerminal {
                address: Some("t1xg".to_string()),
                name: Some("supervisor2".to_string()),
                state: Some("live".to_string()),
                ..Default::default()
            },
        ];
        let mut server_env = HashMap::new();
        server_env.insert(
            "CODINGHUB_PROJECTS_FILE".to_string(),
            reg.to_string_lossy().into_owned(),
        );
        server_env.insert(
            "CODINGHUB_SUBCLI_PROC_ROOT".to_string(),
            proc_root.to_string_lossy().into_owned(),
        );

        // Style 1: roster writes NAME ("leader"), caller process has ADDRESS ("t1xm").
        let v_leader = verify_caller_strict(
            None,
            &CallerContext {
                hc_terminal_id: Some("leader".to_string()),
                ..Default::default()
            },
            Some(2001),
            &server_env,
            &live,
        )
        .expect("claiming same terminal name from its address must succeed");
        assert_eq!(v_leader.seat.as_deref(), Some("leader"));
        assert_eq!(v_leader.position.as_deref(), Some("leader"));
        assert_eq!(v_leader.hc_term.as_deref(), Some("t1xm"));
        assert!(!v_leader.is_host_human);

        // Style 2: roster writes ADDRESS ("t1xg"), caller process has ADDRESS ("t1xg").
        let v_sup2 = verify_caller_strict(
            None,
            &CallerContext::default(),
            Some(2002),
            &server_env,
            &live,
        )
        .unwrap();
        assert_eq!(v_sup2.seat.as_deref(), Some("supervisor2"));
        assert_eq!(v_sup2.position.as_deref(), Some("supervisor"));
        assert_eq!(v_sup2.hc_term.as_deref(), Some("t1xg"));

        // Cross-terminal spoof (claiming "supervisor2" from inside "t1xm") MUST fail.
        let err = verify_caller_strict(
            None,
            &CallerContext {
                hc_terminal_id: Some("supervisor2".to_string()),
                ..Default::default()
            },
            Some(2001),
            &server_env,
            &live,
        )
        .unwrap_err();
        assert_eq!(err.code, "ROLE_FORBIDDEN");
    }

    #[test]
    fn c1494_ancestor_pid_wins_over_spoofed_env_hc_terminal_id() {
        // Real terminal chain: PID 3000 is terminal `t1xm` ("leader"),
        // PID 3001 is child process that overwrites its own HC_TERMINAL_ID="t1xg".
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let proc_root = tmp.path().join("proc");
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        std::fs::write(
            proj.join("ledger/roster.md"),
            "# roster\n模式：M\n| 名字 | 职位 | 引擎 | hc 终端 | 原生会话 id |\n|---|---|---|---|---|\n| leader | leader | claude | leader | — |\n| supervisor2 | supervisor | codex | t1xg | — |\n",
        )
        .unwrap();
        let reg = tmp.path().join("projects.json");
        std::fs::write(
            &reg,
            serde_json::to_string(&serde_json::json!({
                "projects": [{ "dir": proj.to_string_lossy() }]
            }))
            .unwrap(),
        )
        .unwrap();

        write_fake_proc_node(&proc_root, 3000, 1, &[("HC_TERMINAL_ID", "t1xm")]);
        write_fake_proc_node(&proc_root, 3001, 3000, &[("HC_TERMINAL_ID", "t1xg")]);
        write_fake_proc_node(&proc_root, 3002, 3000, &[("HC_TERMINAL_ID", "t1xm")]);
        write_fake_proc_node(&proc_root, 4000, 1, &[("CODINGHUB_SUBCLI", "1")]);
        write_fake_proc_node(&proc_root, 5000, 1, &[("PATH", "/usr/bin")]);

        let live = vec![
            NormalizedTerminal {
                address: Some("t1xm".to_string()),
                name: Some("leader".to_string()),
                state: Some("live".to_string()),
                pid: Some(3000),
                ..Default::default()
            },
            NormalizedTerminal {
                address: Some("t1xg".to_string()),
                name: Some("supervisor2".to_string()),
                state: Some("live".to_string()),
                pid: Some(3999),
                ..Default::default()
            },
        ];
        let mut server_env = HashMap::new();
        server_env.insert(
            "CODINGHUB_PROJECTS_FILE".to_string(),
            reg.to_string_lossy().into_owned(),
        );
        server_env.insert(
            "CODINGHUB_SUBCLI_PROC_ROOT".to_string(),
            proc_root.to_string_lossy().into_owned(),
        );

        // 1) Spoofed env `HC_TERMINAL_ID=t1xg` inside PID 3000's terminal -> ROLE_FORBIDDEN.
        let spoof = verify_caller_strict(
            None,
            &CallerContext {
                hc_terminal_id: Some("t1xg".to_string()),
                ..Default::default()
            },
            Some(3001),
            &server_env,
            &live,
        )
        .unwrap_err();
        assert_eq!(spoof.code, "ROLE_FORBIDDEN");

        // 2) Spoofed env even with empty `caller.hc_terminal_id` -> STILL ROLE_FORBIDDEN.
        let spoof_env_only = verify_caller_strict(
            None,
            &CallerContext::default(),
            Some(3001),
            &server_env,
            &live,
        )
        .unwrap_err();
        assert_eq!(spoof_env_only.code, "ROLE_FORBIDDEN");

        // 3) Normal call inside seat terminal -> leader / t1xm.
        let ok = verify_caller_strict(None, &CallerContext::default(), Some(3002), &server_env, &live)
            .unwrap();
        assert_eq!(ok.seat.as_deref(), Some("leader"));
        assert_eq!(ok.hc_term.as_deref(), Some("t1xm"));

        // 4) tmux subcli (no matching terminal PID) -> still recognized as subcli.
        let sub = verify_caller_strict(None, &CallerContext::default(), Some(4000), &server_env, &live)
            .unwrap();
        assert!(sub.is_subcli);

        // 5) :7320 host daemon (outside any terminal PID, no HC_TERMINAL_ID) -> still host human.
        let host = verify_caller_strict(None, &CallerContext::default(), Some(5000), &server_env, &live)
            .unwrap();
        assert!(host.is_host_human);
    }
}
