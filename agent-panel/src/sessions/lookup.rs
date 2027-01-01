use super::*;

pub(crate) fn is_uuid_36(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub(crate) fn extract_codex_rollout_uuid(path: &Path) -> Option<String> {
    let name = path.file_name().and_then(|s| s.to_str())?;
    if !name.starts_with("rollout-") {
        return None;
    }
    let stem = name.strip_suffix(".jsonl")?;
    if stem.len() < 36 + 8 {
        return None;
    }
    let cand = &stem[stem.len() - 36..];
    if !is_uuid_36(cand) {
        return None;
    }
    validate_session_id(cand).ok()
}

pub(crate) fn extract_codex_lock_uuid(path: &Path) -> Option<String> {
    let parent_name = path.parent()?.file_name()?.to_str()?;
    if parent_name != "thread-writer-locks" {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".lock")?;
    if !is_uuid_36(stem) {
        return None;
    }
    validate_session_id(stem).ok()
}

pub(crate) fn is_codex_binary_token(tok: &str) -> bool {
    let base = Path::new(tok)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(tok);
    if base.is_empty() || base.starts_with("codex-pane-launch") {
        return false;
    }
    base == "codex" || base.starts_with("codex-")
}

pub(crate) fn is_codex_managed_daemon_words(words: &[String]) -> bool {
    !words.is_empty()
        && words.iter().any(|w| is_codex_binary_token(w))
        && words.iter().any(|w| w == "app-server")
        && words.iter().any(|w| w == "--managed-daemon")
}

pub(crate) fn is_codex_app_server_words(words: &[String]) -> bool {
    words
        .first()
        .is_some_and(|w| is_codex_binary_token(w))
        && words.iter().skip(1).any(|w| w == "app-server")
        && !words.iter().any(|w| w == "--managed-daemon")
}

pub(crate) fn is_shell_or_launcher_parent(words: &[String], comm: &str) -> bool {
    let c = comm.trim();
    if matches!(c, "sh" | "bash" | "zsh" | "dash" | "fish") || c.starts_with("codex-pane-laun") {
        return true;
    }
    let Some(first) = words.first() else {
        return false;
    };
    let b0 = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first)
        .trim_start_matches('-')
        .to_ascii_lowercase();
    if matches!(b0.as_str(), "sh" | "bash" | "zsh" | "dash" | "fish")
        || b0.starts_with("codex-pane-launch")
    {
        return true;
    }
    if let Some(second) = words.get(1) {
        let b1 = Path::new(second)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(second)
            .to_ascii_lowercase();
        if b1.starts_with("codex-pane-launch") {
            return true;
        }
    }
    false
}

pub(crate) fn normalize_unix_socket_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix("unix://")?;
    (!rest.is_empty()).then(|| format!("unix://{rest}"))
}

pub(crate) fn extract_flag_socket_uri(words: &[String], flag_name: &str) -> Option<String> {
    let eq_prefix = format!("{flag_name}=");
    for (idx, tok) in words.iter().enumerate() {
        if tok == flag_name {
            if let Some(val) = words.get(idx + 1) {
                if let Some(uri) = normalize_unix_socket_uri(val) {
                    return Some(uri);
                }
            }
        } else if let Some(val) = tok.strip_prefix(&eq_prefix) {
            if let Some(uri) = normalize_unix_socket_uri(val) {
                return Some(uri);
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub(crate) struct ProcEntrySnapshot {
    pub(crate) ppid: Option<u32>,
    pub(crate) comm: String,
    pub(crate) words: Vec<String>,
}

pub(crate) fn read_proc_stat_entry(proc_dir: &Path) -> Option<(bool, Option<u32>, String)> {
    let stat = fs::read_to_string(proc_dir.join("stat")).ok()?;
    let lp = stat.find('(');
    let rp = stat.rfind(')')?;
    let comm = match lp {
        Some(l) if rp > l => stat[l + 1..rp].to_string(),
        _ => String::new(),
    };
    let rest = stat[rp + 1..].trim_start();
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    let alive = !matches!(state, "Z" | "X" | "x");
    let ppid = fields
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&p| p > 0);
    Some((alive, ppid, comm))
}

pub(crate) fn read_proc_cmdline_words(proc_dir: &Path) -> Vec<String> {
    let Ok(raw) = fs::read(proc_dir.join("cmdline")) else {
        return Vec::new();
    };
    raw.split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

pub(crate) fn read_proc_env_var(proc_root: &Path, pid: u32, key: &str) -> Option<String> {
    let raw = fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    let prefix = format!("{key}=");
    for item in raw.split(|&b| b == 0) {
        let Ok(s) = std::str::from_utf8(item) else {
            continue;
        };
        if let Some(val) = s.strip_prefix(&prefix) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn collect_codex_terminal_pids_in_proc(
    proc_root: &Path,
    term_pid: Option<u32>,
    fg_pid: Option<u32>,
    fg_argv: &[String],
) -> Vec<u32> {
    let mut proc_map: HashMap<u32, ProcEntrySnapshot> = HashMap::new();
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();

    if let Ok(entries) = fs::read_dir(proc_root) {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if pid <= 1 {
                continue;
            }
            let proc_dir = entry.path();
            let (alive, ppid, comm) = match read_proc_stat_entry(&proc_dir) {
                Some(info) => info,
                None => {
                    if proc_dir.join("cmdline").is_file() || proc_dir.join("fd").is_dir() {
                        (true, None, String::new())
                    } else {
                        continue;
                    }
                }
            };
            if !alive {
                continue;
            }
            let words = read_proc_cmdline_words(&proc_dir);
            if let Some(parent) = ppid.filter(|&p| p > 1) {
                children_by_ppid.entry(parent).or_default().push(pid);
            }
            proc_map.insert(pid, ProcEntrySnapshot { ppid, comm, words });
        }
    }

    let mut out = Vec::new();
    fn push_codex_pid(
        out: &mut Vec<u32>,
        proc_map: &HashMap<u32, ProcEntrySnapshot>,
        pid_opt: Option<u32>,
    ) {
        let Some(p) = pid_opt else { return };
        if p <= 1 || out.contains(&p) {
            return;
        }
        let Some(entry) = proc_map.get(&p) else {
            return;
        };
        if is_codex_managed_daemon_words(&entry.words) {
            return;
        }
        out.push(p);
    }

    push_codex_pid(&mut out, &proc_map, fg_pid);
    push_codex_pid(&mut out, &proc_map, term_pid);

    if let Some(tp) = term_pid.filter(|&p| p > 1) {
        let mut stack = vec![tp];
        let mut visited = std::collections::HashSet::from([tp]);
        while let Some(cur) = stack.pop() {
            if let Some(kids) = children_by_ppid.get(&cur) {
                for &kid in kids {
                    if kid <= 1 || !visited.insert(kid) {
                        continue;
                    }
                    if let Some(entry) = proc_map.get(&kid) {
                        if is_codex_managed_daemon_words(&entry.words) {
                            continue;
                        }
                    }
                    push_codex_pid(&mut out, &proc_map, Some(kid));
                    stack.push(kid);
                }
            }
        }
    }

    if let Some(fp) = fg_pid.filter(|&p| p > 1) {
        if let Some(ppid) = proc_map.get(&fp).and_then(|e| e.ppid).filter(|&p| p > 1) {
            if let Some(parent) = proc_map.get(&ppid) {
                if is_shell_or_launcher_parent(&parent.words, &parent.comm) {
                    if let Some(sibs) = children_by_ppid.get(&ppid) {
                        for &sib in sibs {
                            if sib <= 1 {
                                continue;
                            }
                            if let Some(entry) = proc_map.get(&sib) {
                                if is_codex_managed_daemon_words(&entry.words) {
                                    continue;
                                }
                            }
                            push_codex_pid(&mut out, &proc_map, Some(sib));
                        }
                    }
                }
            }
        }
    }

    let mut remote_uris: Vec<String> = Vec::new();
    if let Some(uri) = extract_flag_socket_uri(fg_argv, "--remote") {
        remote_uris.push(uri);
    }
    let snapshot_pids = out.clone();
    for &p in &snapshot_pids {
        if let Some(entry) = proc_map.get(&p) {
            if let Some(uri) = extract_flag_socket_uri(&entry.words, "--remote") {
                if !remote_uris.contains(&uri) {
                    remote_uris.push(uri);
                }
            }
        }
    }
    if !remote_uris.is_empty() {
        let mut sorted_pids: Vec<u32> = proc_map.keys().copied().collect();
        sorted_pids.sort_unstable();
        for cand_pid in sorted_pids {
            let Some(entry) = proc_map.get(&cand_pid) else {
                continue;
            };
            if !is_codex_app_server_words(&entry.words) {
                continue;
            }
            if let Some(listen_uri) = extract_flag_socket_uri(&entry.words, "--listen") {
                if remote_uris.contains(&listen_uri) {
                    push_codex_pid(&mut out, &proc_map, Some(cand_pid));
                }
            }
        }
    }

    out
}

pub(crate) fn collect_terminal_process_tree_pids_in_proc(
    proc_root: &Path,
    term_pid: Option<u32>,
    fg_pid: Option<u32>,
) -> Vec<u32> {
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    if let Ok(entries) = fs::read_dir(proc_root) {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if pid <= 1 {
                continue;
            }
            let Some((alive, ppid, _)) = read_proc_stat_entry(&entry.path()) else {
                continue;
            };
            if !alive {
                continue;
            }
            if let Some(parent) = ppid.filter(|&p| p > 1) {
                children_by_ppid.entry(parent).or_default().push(pid);
            }
        }
    }

    let mut out = Vec::new();
    let mut stack = Vec::new();
    let mut visited = HashSet::new();
    for root in [term_pid, fg_pid].into_iter().flatten() {
        if root <= 1 || !visited.insert(root) {
            continue;
        }
        if proc_root.join(root.to_string()).is_dir() {
            out.push(root);
            stack.push(root);
        }
    }
    while let Some(cur) = stack.pop() {
        if let Some(kids) = children_by_ppid.get(&cur) {
            for &kid in kids {
                if kid <= 1 || !visited.insert(kid) {
                    continue;
                }
                out.push(kid);
                stack.push(kid);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

pub(crate) fn extract_antigravity_presence_uuid(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".lock")?;
    if !is_uuid_36(stem) {
        return None;
    }
    let presence_dir = path.parent()?;
    if presence_dir.file_name()?.to_str()? != "presence" {
        return None;
    }
    let inside_antigravity_cli = presence_dir
        .ancestors()
        .skip(1)
        .any(|dir| dir.file_name().and_then(|n| n.to_str()) == Some("antigravity-cli"));
    if !inside_antigravity_cli {
        return None;
    }
    validate_session_id(stem).ok()
}

pub(crate) fn antigravity_presence_uuid_from_fd_target(target: &Path) -> Option<String> {
    if let Some(sid) = extract_antigravity_presence_uuid(target) {
        return Some(sid);
    }
    fs::canonicalize(target)
        .ok()
        .and_then(|canon| extract_antigravity_presence_uuid(&canon))
}

pub(crate) fn extract_claude_session_id_from_fd_target(target: &Path) -> Option<String> {
    if target.extension().and_then(|s| s.to_str()) != Some("jsonl") {
        return None;
    }
    let name = target.file_name()?.to_str()?;
    if name.starts_with("agent-") {
        return None;
    }
    let sid = validate_session_id(name.strip_suffix(".jsonl")?).ok()?;
    let projects_dir = target.parent()?.parent()?;
    if projects_dir.file_name()?.to_str()? != "projects" {
        return None;
    }
    Some(sid)
}

pub(crate) fn extract_kimi_lock_session_id(target: &Path) -> Option<String> {
    let name = target.file_name()?.to_str()?;
    let sid = validate_session_id(name.strip_suffix(".lock")?).ok()?;
    let sessions_dir = target.parent()?;
    if sessions_dir.file_name()?.to_str()? != "sessions" {
        return None;
    }
    if sessions_dir.parent()?.file_name()?.to_str()? != "locks" {
        return None;
    }
    Some(sid)
}

pub(crate) fn extract_kimi_session_dir_id(target: &Path) -> Option<String> {
    // Real layout: `<kimi_root>/sessions/<wd>/<sid>/agents/main/wire.jsonl`.
    let comps: Vec<&std::ffi::OsStr> = target.components().map(|c| c.as_os_str()).collect();
    for (idx, comp) in comps.iter().enumerate() {
        if *comp == "sessions" {
            let Some(sid_comp) = comps.get(idx + 2) else {
                continue;
            };
            if let Some(name) = sid_comp.to_str() {
                if let Ok(sid) = validate_session_id(name) {
                    return Some(sid);
                }
            }
        }
    }
    None
}

pub(crate) fn extract_pi_session_id_from_fd_target(target: &Path) -> Option<String> {
    if target.extension().and_then(|s| s.to_str()) != Some("jsonl") {
        return None;
    }
    let name = target.file_name()?.to_str()?;
    let stem = name.strip_suffix(".jsonl")?;
    if let Some((_, tail)) = stem.rsplit_once('_') {
        if let Ok(sid) = validate_session_id(tail) {
            return Some(sid);
        }
    }
    let inside_sessions = target
        .components()
        .any(|c| c.as_os_str() == "sessions");
    if inside_sessions {
        let file = File::open(target).ok()?;
        let first = BufReader::new(file).lines().next()?.ok()?;
        let val = serde_json::from_str::<Value>(first.trim()).ok()?;
        if val.get("type").and_then(Value::as_str) == Some("session") {
            if let Some(sid) = val
                .get("id")
                .and_then(Value::as_str)
                .and_then(|s| validate_session_id(s).ok())
            {
                return Some(sid);
            }
        }
    }
    None
}

pub fn lookup_session_id_for_terminal(
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
) -> Option<String> {
    lookup_session_id_for_terminal_in_proc(user_home, agent, term, Path::new("/proc"))
}

/// Lookup variant whose cwd fallback additionally excludes session ids already
/// occupied by other live terminals (`occupied`).
pub fn lookup_session_id_for_terminal_excluding(
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
    occupied: &HashSet<String>,
) -> Option<String> {
    lookup_session_id_for_terminal_in_proc_excluding(
        user_home,
        agent,
        term,
        Path::new("/proc"),
        occupied,
    )
}

pub(crate) fn lookup_session_id_for_terminal_in_proc(
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
    proc_root: &Path,
) -> Option<String> {
    lookup_session_id_for_terminal_in_proc_excluding(
        user_home,
        agent,
        term,
        proc_root,
        &HashSet::new(),
    )
}

/// Normalized host session roots for cwd-fallback host exclusion checks.
pub(crate) fn host_session_roots(user_home: &Path, agent: AgentKind) -> Vec<PathBuf> {
    let mut roots = host_default_normalized_roots(user_home, agent);
    match agent {
        AgentKind::Pi => {
            roots.push(normalize_path_for_match(
                &user_home.join(".pi").join("agent").join("sessions"),
            ));
            roots.push(normalize_path_for_match(
                &user_home.join(".pi").join("agent"),
            ));
        }
        AgentKind::Grok => {
            roots.push(normalize_path_for_match(&user_home.join(".grok")));
        }
        AgentKind::Zcode => {
            roots.push(normalize_path_for_match(&user_home.join(".zcode")));
        }
        _ => {}
    }
    roots
}

/// True when the terminal is explicitly bound to a non-host isolated account
/// location: an `agent_panel.instance_dir` label, a non-host
/// `codinghub.agy_home` / `agent_panel.account_home` label, or an account-dir
/// env var (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, ...) in its live process tree
/// pointing outside the host roots. Such terminals must never fall back to
/// scanning the host `user_home` in the cwd fallback below.
pub(crate) fn term_has_explicit_nonhost_account_binding(
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
    proc_root: &Path,
) -> bool {
    let label_nonempty = |key: &str| {
        term.labels
            .get(key)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if label_nonempty("agent_panel.instance_dir").is_some() {
        return true;
    }
    let home_norm = normalize_path_for_match(user_home);
    for key in ["codinghub.agy_home", "agent_panel.account_home"] {
        if let Some(raw) = label_nonempty(key) {
            if normalize_path_for_match(Path::new(&raw)) != home_norm {
                return true;
            }
        }
    }
    if term.foreground_pid().is_none() && term.pid.is_none() {
        return false;
    }
    let env_keys: &[&str] = match agent {
        AgentKind::Claude => &["CLAUDE_CONFIG_DIR"],
        AgentKind::Codex => &["CODEX_HOME"],
        AgentKind::Kimi => &["KIMI_CODE_HOME"],
        AgentKind::Pi => &["PI_CODING_AGENT_DIR", "PI_CODING_AGENT_SESSION_DIR"],
        AgentKind::Grok => &["GROK_HOME"],
        AgentKind::Antigravity => &["HOME"],
        AgentKind::Zcode => &["ZCODE_DATA_BASE_DIR", "ZCODE_HOME"],
        _ => &[],
    };
    if env_keys.is_empty() {
        return false;
    }
    let host_roots = host_session_roots(user_home, agent);
    let tree_pids =
        collect_terminal_process_tree_pids_in_proc(proc_root, term.pid, term.foreground_pid());
    for pid in tree_pids {
        for key in env_keys {
            if let Some(val) = read_proc_env_var(proc_root, pid, key) {
                let norm = normalize_path_for_match(Path::new(&val));
                if agent == AgentKind::Antigravity {
                    if norm != home_norm {
                        return true;
                    }
                } else if !host_roots.contains(&norm) {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn lookup_session_id_for_terminal_in_proc_excluding(
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
    proc_root: &Path,
    occupied: &HashSet<String>,
) -> Option<String> {
    if let Some(sid) = term
        .labels
        .get("agent_panel.session_id")
        .and_then(|s| validate_session_id(s).ok())
    {
        return Some(sid);
    }

    if let Some(sid) = extract_session_id_from_argv(agent, &term.argv)
        .or_else(|| extract_session_id_from_argv(agent, &term.foreground_argv()))
    {
        return Some(sid);
    }

    let mut codex_env_sessions_dirs: Vec<PathBuf> = Vec::new();
    if agent == AgentKind::Codex && (term.foreground_pid().is_some() || term.pid.is_some()) {
        let fg_argv = term.foreground_argv();
        let combined_fg = if !fg_argv.is_empty() {
            fg_argv
        } else {
            term.argv.clone()
        };
        let codex_pids = collect_codex_terminal_pids_in_proc(
            proc_root,
            term.pid,
            term.foreground_pid(),
            &combined_fg,
        );
        // Priority 1: rollout-...-<uuid>.jsonl open fd across terminal codex process tree
        for &spid in &codex_pids {
            let fd_dir = proc_root.join(spid.to_string()).join("fd");
            if let Ok(entries) = fs::read_dir(&fd_dir) {
                for entry in entries.flatten() {
                    if let Ok(target) = fs::read_link(entry.path()) {
                        if let Some(sid) = extract_codex_rollout_uuid(&target) {
                            return Some(sid);
                        }
                    }
                }
            }
        }
        // Priority 2: thread-writer-locks/<uuid>.lock open fd (brand new empty session before turn 1)
        for &spid in &codex_pids {
            let fd_dir = proc_root.join(spid.to_string()).join("fd");
            if let Ok(entries) = fs::read_dir(&fd_dir) {
                for entry in entries.flatten() {
                    if let Ok(target) = fs::read_link(entry.path()) {
                        if let Some(sid) = extract_codex_lock_uuid(&target) {
                            return Some(sid);
                        }
                    }
                }
            }
        }
        // Collect CODEX_HOME/sessions and HOME/.codex/sessions from process tree environ for cwd fallback
        for &spid in &codex_pids {
            if let Some(ch) = read_proc_env_var(proc_root, spid, "CODEX_HOME") {
                let sdir = PathBuf::from(ch).join("sessions");
                if !codex_env_sessions_dirs.contains(&sdir) {
                    codex_env_sessions_dirs.push(sdir);
                }
            }
            if let Some(h) = read_proc_env_var(proc_root, spid, "HOME") {
                let sdir = PathBuf::from(h).join(".codex").join("sessions");
                if !codex_env_sessions_dirs.contains(&sdir) {
                    codex_env_sessions_dirs.push(sdir);
                }
            }
        }
    }

    if agent == AgentKind::Antigravity && (term.foreground_pid().is_some() || term.pid.is_some()) {
        let agy_pids = collect_terminal_process_tree_pids_in_proc(
            proc_root,
            term.pid,
            term.foreground_pid(),
        );
        let mut presence_sids: BTreeSet<String> = BTreeSet::new();
        for &spid in &agy_pids {
            let fd_dir = proc_root.join(spid.to_string()).join("fd");
            let Ok(entries) = fs::read_dir(&fd_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(target) = fs::read_link(entry.path()) else {
                    continue;
                };
                if let Some(sid) = antigravity_presence_uuid_from_fd_target(&target) {
                    presence_sids.insert(sid);
                }
            }
        }
        if presence_sids.len() == 1 {
            return presence_sids.into_iter().next();
        }
    }

    // I-172: precise same-cwd multi-open matching via the terminal's whole live
    // process tree (wrapper scripts included), for the engines that previously only
    // inspected the single foreground pid and hard-coded host directories.
    let mut claude_extra_dirs: Vec<PathBuf> = Vec::new();
    let mut kimi_extra_roots: Vec<PathBuf> = Vec::new();
    let mut pi_extra_roots: Vec<PathBuf> = Vec::new();
    if term.foreground_pid().is_some() || term.pid.is_some() {
        let tree_pids = collect_terminal_process_tree_pids_in_proc(
            proc_root,
            term.pid,
            term.foreground_pid(),
        );
        if !tree_pids.is_empty() {
            match agent {
                AgentKind::Claude => {
                    let (outcome, roots) = claude_tree_lookup(proc_root, user_home, &tree_pids);
                    claude_extra_dirs = roots;
                    match outcome {
                        TreeSessionLookup::Found(sid) => return Some(sid),
                        TreeSessionLookup::Ambiguous => return None,
                        TreeSessionLookup::NotFound => {}
                    }
                }
                AgentKind::Kimi => {
                    let (outcome, roots) = kimi_tree_lookup(proc_root, user_home, &tree_pids);
                    kimi_extra_roots = roots;
                    match outcome {
                        TreeSessionLookup::Found(sid) => return Some(sid),
                        TreeSessionLookup::Ambiguous => return None,
                        TreeSessionLookup::NotFound => {}
                    }
                }
                AgentKind::Zcode => match zcode_tree_lookup(proc_root, user_home, &tree_pids) {
                    TreeSessionLookup::Found(sid) => return Some(sid),
                    TreeSessionLookup::Ambiguous => return None,
                    TreeSessionLookup::NotFound => {}
                },
                AgentKind::Pi => {
                    let (outcome, roots) = pi_tree_lookup(proc_root, user_home, &tree_pids);
                    pi_extra_roots = roots;
                    match outcome {
                        TreeSessionLookup::Found(sid) => return Some(sid),
                        TreeSessionLookup::Ambiguous => return None,
                        TreeSessionLookup::NotFound => {}
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(pid) = term.foreground_pid() {
        match agent {
            AgentKind::Claude => {
                let path = user_home
                    .join(".claude")
                    .join("sessions")
                    .join(format!("{pid}.json"));
                if let Ok(bytes) = fs::read(&path) {
                    if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                        if let Some(sid) = val
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .and_then(|s| validate_session_id(s).ok())
                        {
                            return Some(sid);
                        }
                    }
                }
            }
            AgentKind::Zcode => {
                let db_path = user_home.join(".zcode").join("cli").join("db").join("db.sqlite");
                if let Ok(conn) = open_sqlite_readonly(&db_path) {
                    if let Ok(raw_sid) = conn.query_row(
                        "SELECT session_id FROM session_runtime_presence WHERE process_id = ?1 LIMIT 1",
                        params![pid as i64],
                        |r| r.get::<_, String>(0),
                    ) {
                        if let Ok(sid) = validate_session_id(&raw_sid) {
                            return Some(sid);
                        }
                    }
                }
            }
            AgentKind::Kimi => {
                // Kimi Code v2 live lock: `~/.kimi-code/locks/sessions/<sid>.lock` JSON only
                // carries the owning `pid`; token/hostname are never interpreted here.
                let locks_dir = user_home.join(".kimi-code").join("locks").join("sessions");
                if let Ok(entries) = fs::read_dir(&locks_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if let Ok(bytes) = fs::read(&path) {
                            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                                if val.get("pid").and_then(Value::as_i64) == Some(pid as i64) {
                                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                                        if let Some(stem) = name.strip_suffix(".lock") {
                                            if let Ok(sid) = validate_session_id(stem) {
                                                return Some(sid);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                // No matching lock: fall through to the shared cwd-based lookup below.
            }
            _ => {}
        }
    }

    let term_cwd = term.cwd.trim();
    if !term_cwd.is_empty() {
        let term_cwd_norm = term_cwd.trim_end_matches('/');
        // B6-06: a terminal explicitly bound to a non-host isolated account
        // dir must never fall back to scanning host `user_home`; cwd-fallback
        // hits already occupied by other live terminals are excluded.
        let isolated_binding =
            term_has_explicit_nonhost_account_binding(user_home, agent, term, proc_root);
        let host_roots = host_session_roots(user_home, agent);
        let root_is_host = |root: &Path| host_roots.contains(&normalize_path_for_match(root));
        let cwd_hit = |s: &DiscoveredSession| {
            cwd_matches_term(&s.cwd, term_cwd, term_cwd_norm) && !occupied.contains(&s.session_id)
        };
        if agent == AgentKind::Codex {
            for sdir in &codex_env_sessions_dirs {
                if isolated_binding
                    && (root_is_host(sdir)
                        || root_is_host(&sdir.parent().unwrap_or(sdir)))
                {
                    continue;
                }
                let discovered = discover_codex_sessions_in_dir(sdir, 20);
                if let Some(found) = discovered.into_iter().find(&cwd_hit) {
                    return Some(found.session_id);
                }
            }
        }
        if agent == AgentKind::Claude {
            for root in &claude_extra_dirs {
                if isolated_binding && root_is_host(root) {
                    continue;
                }
                let discovered = discover_claude_sessions_at(root, 20, false, &|_| (None, None));
                if let Some(found) = discovered.into_iter().find(&cwd_hit) {
                    return Some(found.session_id);
                }
            }
        }
        if agent == AgentKind::Kimi {
            for root in &kimi_extra_roots {
                if isolated_binding && root_is_host(root) {
                    continue;
                }
                let discovered =
                    discover_kimi_sessions_at_root(root, user_home, 20, false, &|_, _| (None, None));
                if let Some(found) = discovered.into_iter().find(&cwd_hit) {
                    return Some(found.session_id);
                }
            }
        }
        if agent == AgentKind::Pi {
            for root in &pi_extra_roots {
                if isolated_binding && root_is_host(root) {
                    continue;
                }
                for (path, mtime) in collect_pi_session_files(root).into_iter().take(40) {
                    if let Some(found) = parse_pi_session_file(&path, mtime) {
                        if cwd_hit(&found) {
                            return Some(found.session_id);
                        }
                    }
                }
            }
        }
        if agent == AgentKind::Opencode {
            let mut db_candidates: Vec<PathBuf> = Vec::new();
            if term.foreground_pid().is_some() || term.pid.is_some() {
                let tree_pids = collect_terminal_process_tree_pids_in_proc(
                    proc_root,
                    term.pid,
                    term.foreground_pid(),
                );
                for &spid in &tree_pids {
                    if let Some(xdg) = read_proc_env_var(proc_root, spid, "XDG_DATA_HOME") {
                        let candidate = crate::providers::opencode::resolve_opencode_db_path_with_env(
                            user_home,
                            Some(&xdg),
                        );
                        push_unique_path(&mut db_candidates, candidate);
                    }
                }
            }
            push_unique_path(
                &mut db_candidates,
                crate::providers::opencode::resolve_opencode_db_path(user_home),
            );
            for db_path in db_candidates {
                if let Some(sid) =
                    lookup_opencode_v2_session_for_cwd(&db_path, term_cwd, term_cwd_norm, occupied)
                {
                    return Some(sid);
                }
            }
        }
        if !isolated_binding {
            let discovered = discover_sessions(user_home, Some(agent), 20);
            if let Some(found) = discovered.into_iter().find(&cwd_hit) {
                return Some(found.session_id);
            }
        }
    }

    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TreeSessionLookup {
    NotFound,
    Found(String),
    Ambiguous,
}

pub(crate) fn push_unique_path(out: &mut Vec<PathBuf>, path: PathBuf) {
    if !out.contains(&path) {
        out.push(path);
    }
}

pub(crate) fn env_path_if_set(proc_root: &Path, pid: u32, key: &str) -> Option<PathBuf> {
    read_proc_env_var(proc_root, pid, key).map(PathBuf::from)
}

pub(crate) fn merge_tree_candidate_ids(
    saw_ambiguous: &mut bool,
    candidates: &BTreeSet<String>,
) -> Option<String> {
    match candidates.len() {
        0 => None,
        1 => candidates.iter().next().cloned(),
        _ => {
            *saw_ambiguous = true;
            None
        }
    }
}

/// I-181: resolve the owning zero-copy account of a running terminal by inspecting
/// `/proc` environments/process trees instead of relying on panel DB records.
pub fn resolve_running_profile_from_proc(
    proc_root: &Path,
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
    account_roots: &[ZeroCopyAccountRoot],
) -> Option<String> {
    if !is_zero_copy_session_agent(agent) {
        return None;
    }
    let lookup = AccountLookupIndex::build(user_home, account_roots);
    if lookup.isolated_for(agent).is_empty() && !lookup.has_host_default(agent) {
        return None;
    }

    let pids = if agent == AgentKind::Codex {
        let fg_argv = term.foreground_argv();
        let combined_fg = if !fg_argv.is_empty() {
            fg_argv
        } else {
            term.argv.clone()
        };
        collect_codex_terminal_pids_in_proc(
            proc_root,
            term.pid,
            term.foreground_pid(),
            &combined_fg,
        )
    } else {
        collect_terminal_process_tree_pids_in_proc(proc_root, term.pid, term.foreground_pid())
    };

    let mut candidate_dirs: Vec<PathBuf> = Vec::new();
    match agent {
        AgentKind::Antigravity => {
            for &pid in &pids {
                if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
                    push_unique_path(&mut candidate_dirs, home);
                }
            }
            for key in ["agent_panel.account_home", "codinghub.agy_home"] {
                if let Some(raw) = term
                    .labels
                    .get(key)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    push_unique_path(&mut candidate_dirs, PathBuf::from(raw));
                }
            }
        }
        AgentKind::Claude => {
            let mut explicit: Vec<PathBuf> = Vec::new();
            for &pid in &pids {
                if let Some(cfg) = env_path_if_set(proc_root, pid, "CLAUDE_CONFIG_DIR") {
                    push_unique_path(&mut explicit, cfg);
                }
            }
            if explicit.is_empty() {
                for &pid in &pids {
                    if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
                        push_unique_path(&mut explicit, home.join(".claude"));
                    }
                }
            }
            candidate_dirs = explicit;
        }
        AgentKind::Codex => {
            let mut explicit: Vec<PathBuf> = Vec::new();
            for &pid in &pids {
                if let Some(home) = env_path_if_set(proc_root, pid, "CODEX_HOME") {
                    push_unique_path(&mut explicit, home);
                }
            }
            if explicit.is_empty() {
                for &pid in &pids {
                    if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
                        push_unique_path(&mut explicit, home.join(".codex"));
                    }
                }
            }
            candidate_dirs = explicit;
        }
        AgentKind::Kimi => {
            let mut explicit: Vec<PathBuf> = Vec::new();
            for &pid in &pids {
                if let Some(home) = env_path_if_set(proc_root, pid, "KIMI_CODE_HOME") {
                    push_unique_path(&mut explicit, home);
                }
            }
            if explicit.is_empty() {
                for &pid in &pids {
                    if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
                        push_unique_path(&mut explicit, home.join(".kimi-code"));
                        push_unique_path(&mut explicit, home.join(".kimi"));
                    }
                }
            }
            candidate_dirs = explicit;
        }
        _ => return None,
    }

    let host_roots = host_default_normalized_roots(user_home, agent);
    let mut state = ProfileMergeState::Unknown;
    for candidate in candidate_dirs {
        let norm = normalize_path_for_match(&candidate);
        match lookup.match_canonical_isolated(agent, &norm) {
            CanonicalIsolatedMatch::Unambiguous(name) => state.merge_profile(Some(&name)),
            CanonicalIsolatedMatch::Ambiguous => state = ProfileMergeState::Conflicted,
            CanonicalIsolatedMatch::NotMatched => {
                if host_roots.iter().any(|root| root == &norm)
                    && lookup.has_host_default(agent)
                {
                    state.merge_profile(Some(HOST_DEFAULT_PROFILE_NAME));
                }
            }
        }
    }
    state.as_profile_name()
}

pub(crate) fn claude_tree_lookup(
    proc_root: &Path,
    user_home: &Path,
    tree_pids: &[u32],
) -> (TreeSessionLookup, Vec<PathBuf>) {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut cmd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let words = read_proc_cmdline_words(&proc_root.join(pid.to_string()));
        if let Some(sid) = extract_session_id_from_argv(AgentKind::Claude, &words) {
            cmd_sids.insert(sid);
        }
        if let Some(cfg) = env_path_if_set(proc_root, pid, "CLAUDE_CONFIG_DIR") {
            push_unique_path(&mut roots, cfg);
        }
        if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
            push_unique_path(&mut roots, home.join(".claude"));
        }
    }
    push_unique_path(&mut roots, user_home.join(".claude"));

    if cmd_sids.len() == 1 {
        return (
            TreeSessionLookup::Found(cmd_sids.into_iter().next().unwrap()),
            roots,
        );
    }
    if cmd_sids.len() > 1 {
        return (TreeSessionLookup::Ambiguous, roots);
    }

    let mut saw_ambiguous = false;
    let mut pid_file_sids: BTreeSet<String> = BTreeSet::new();
    for root in &roots {
        for &pid in tree_pids {
            let path = root.join("sessions").join(format!("{pid}.json"));
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            if let Some(sid) = val
                .get("sessionId")
                .and_then(Value::as_str)
                .and_then(|s| validate_session_id(s).ok())
            {
                pid_file_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &pid_file_sids) {
        return (TreeSessionLookup::Found(sid), roots);
    }

    let mut fd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let fd_dir = proc_root.join(pid.to_string()).join("fd");
        let Ok(entries) = fs::read_dir(&fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if let Some(sid) = extract_claude_session_id_from_fd_target(&target) {
                fd_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &fd_sids) {
        return (TreeSessionLookup::Found(sid), roots);
    }

    let outcome = if saw_ambiguous {
        TreeSessionLookup::Ambiguous
    } else {
        TreeSessionLookup::NotFound
    };
    (outcome, roots)
}

pub(crate) fn kimi_tree_lookup(
    proc_root: &Path,
    user_home: &Path,
    tree_pids: &[u32],
) -> (TreeSessionLookup, Vec<PathBuf>) {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut cmd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let words = read_proc_cmdline_words(&proc_root.join(pid.to_string()));
        if let Some(sid) = extract_session_id_from_argv(AgentKind::Kimi, &words) {
            cmd_sids.insert(sid);
        }
        match env_path_if_set(proc_root, pid, "KIMI_CODE_HOME") {
            Some(home) => push_unique_path(&mut roots, home),
            None => {
                if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
                    push_unique_path(&mut roots, home.join(".kimi-code"));
                    push_unique_path(&mut roots, home.join(".kimi"));
                }
            }
        }
    }
    push_unique_path(&mut roots, user_home.join(".kimi-code"));
    push_unique_path(&mut roots, user_home.join(".kimi"));

    if cmd_sids.len() == 1 {
        return (
            TreeSessionLookup::Found(cmd_sids.into_iter().next().unwrap()),
            roots,
        );
    }
    if cmd_sids.len() > 1 {
        return (TreeSessionLookup::Ambiguous, roots);
    }

    let tree_pid_set: HashSet<u32> = tree_pids.iter().copied().collect();
    let mut saw_ambiguous = false;
    let mut lock_sids: BTreeSet<String> = BTreeSet::new();
    for root in &roots {
        let locks_dir = root.join("locks").join("sessions");
        let Ok(entries) = fs::read_dir(&locks_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let owner_pid = val
                .get("pid")
                .and_then(Value::as_i64)
                .and_then(|v| u32::try_from(v).ok());
            if !owner_pid.is_some_and(|p| tree_pid_set.contains(&p)) {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if let Some(stem) = name.strip_suffix(".lock") {
                    if let Ok(sid) = validate_session_id(stem) {
                        lock_sids.insert(sid);
                    }
                }
            }
            if let Some(sid) = val
                .get("sessionId")
                .and_then(Value::as_str)
                .and_then(|s| validate_session_id(s).ok())
            {
                lock_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &lock_sids) {
        return (TreeSessionLookup::Found(sid), roots);
    }

    let mut fd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let fd_dir = proc_root.join(pid.to_string()).join("fd");
        let Ok(entries) = fs::read_dir(&fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if let Some(sid) = extract_kimi_lock_session_id(&target)
                .or_else(|| extract_kimi_session_dir_id(&target))
            {
                fd_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &fd_sids) {
        return (TreeSessionLookup::Found(sid), roots);
    }

    let outcome = if saw_ambiguous {
        TreeSessionLookup::Ambiguous
    } else {
        TreeSessionLookup::NotFound
    };
    (outcome, roots)
}

pub(crate) fn zcode_tree_lookup(proc_root: &Path, user_home: &Path, tree_pids: &[u32]) -> TreeSessionLookup {
    let mut db_paths: Vec<PathBuf> = Vec::new();
    let mut cmd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let words = read_proc_cmdline_words(&proc_root.join(pid.to_string()));
        if let Some(sid) = extract_session_id_from_argv(AgentKind::Zcode, &words) {
            cmd_sids.insert(sid);
        }
        if let Some(base) = env_path_if_set(proc_root, pid, "ZCODE_DATA_BASE_DIR") {
            push_unique_path(&mut db_paths, base.join("db").join("db.sqlite"));
        }
        if let Some(home) = env_path_if_set(proc_root, pid, "ZCODE_HOME") {
            push_unique_path(&mut db_paths, home.join("cli").join("db").join("db.sqlite"));
        }
        if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
            push_unique_path(
                &mut db_paths,
                home.join(".zcode").join("cli").join("db").join("db.sqlite"),
            );
        }
    }
    push_unique_path(
        &mut db_paths,
        user_home
            .join(".zcode")
            .join("cli")
            .join("db")
            .join("db.sqlite"),
    );

    if cmd_sids.len() == 1 {
        return TreeSessionLookup::Found(cmd_sids.into_iter().next().unwrap());
    }
    if cmd_sids.len() > 1 {
        return TreeSessionLookup::Ambiguous;
    }

    let mut saw_ambiguous = false;
    let mut db_sids: BTreeSet<String> = BTreeSet::new();
    for db_path in &db_paths {
        let Ok(conn) = open_sqlite_readonly(db_path) else {
            continue;
        };
        for &pid in tree_pids {
            let Ok(raw_sid) = conn.query_row(
                "SELECT session_id FROM session_runtime_presence WHERE process_id = ?1 LIMIT 1",
                params![pid as i64],
                |r| r.get::<_, String>(0),
            ) else {
                continue;
            };
            if let Ok(sid) = validate_session_id(&raw_sid) {
                db_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &db_sids) {
        return TreeSessionLookup::Found(sid);
    }

    if saw_ambiguous {
        TreeSessionLookup::Ambiguous
    } else {
        TreeSessionLookup::NotFound
    }
}

pub(crate) fn pi_tree_lookup(
    proc_root: &Path,
    user_home: &Path,
    tree_pids: &[u32],
) -> (TreeSessionLookup, Vec<PathBuf>) {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut cmd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let words = read_proc_cmdline_words(&proc_root.join(pid.to_string()));
        if let Some(sid) = extract_session_id_from_argv(AgentKind::Pi, &words) {
            cmd_sids.insert(sid);
        }
        if let Some(dir) = env_path_if_set(proc_root, pid, "PI_CODING_AGENT_SESSION_DIR") {
            push_unique_path(&mut roots, dir);
        }
        if let Some(dir) = env_path_if_set(proc_root, pid, "PI_CODING_AGENT_DIR") {
            push_unique_path(&mut roots, dir.join("sessions"));
        }
    }
    push_unique_path(
        &mut roots,
        user_home.join(".pi").join("agent").join("sessions"),
    );

    if cmd_sids.len() == 1 {
        return (
            TreeSessionLookup::Found(cmd_sids.into_iter().next().unwrap()),
            roots,
        );
    }
    if cmd_sids.len() > 1 {
        return (TreeSessionLookup::Ambiguous, roots);
    }

    let mut saw_ambiguous = false;
    let mut fd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let fd_dir = proc_root.join(pid.to_string()).join("fd");
        let Ok(entries) = fs::read_dir(&fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if let Some(sid) = extract_pi_session_id_from_fd_target(&target) {
                fd_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &fd_sids) {
        return (TreeSessionLookup::Found(sid), roots);
    }

    let outcome = if saw_ambiguous {
        TreeSessionLookup::Ambiguous
    } else {
        TreeSessionLookup::NotFound
    };
    (outcome, roots)
}

pub(crate) fn cwd_matches_term(session_cwd: &str, term_cwd: &str, term_cwd_norm: &str) -> bool {
    let sc = session_cwd.trim();
    !sc.is_empty() && (sc == term_cwd || sc.trim_end_matches('/') == term_cwd_norm)
}

/// Stage 166 (M2-3 / I-391): 严格只读查询 OpenCode 2.x `opencode.db` 的 `session_v2` 表，
/// 按规范化 `directory == term_cwd` 过滤并排除已被其他活终端占用的 `occupied` 会话，
/// 返回 `time_updated` 最新的合法 `session_id`。
fn lookup_opencode_v2_session_for_cwd(
    db_path: &Path,
    term_cwd: &str,
    term_cwd_norm: &str,
    occupied: &HashSet<String>,
) -> Option<String> {
    let conn = open_sqlite_readonly(db_path).ok()?;
    let has_table: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_v2' LIMIT 1",
            [],
            |r| r.get::<_, i64>(0),
        )
        .is_ok();
    if !has_table {
        return None;
    }
    let mut stmt = conn
        .prepare(
            "SELECT id, COALESCE(directory, ''), COALESCE(time_updated, 0)
             FROM session_v2
             WHERE parent_id IS NULL AND time_archived IS NULL
             ORDER BY time_updated DESC",
        )
        .ok()?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .ok()?;
    for row in rows.flatten() {
        let (raw_id, directory, _) = row;
        let Ok(sid) = validate_session_id(&raw_id) else {
            continue;
        };
        if occupied.contains(&sid) {
            continue;
        }
        if cwd_matches_term(&directory, term_cwd, term_cwd_norm) {
            return Some(sid);
        }
    }
    None
}
