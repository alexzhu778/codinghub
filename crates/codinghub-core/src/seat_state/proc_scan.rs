//! Async Linux `/proc` process-tree & terminal-environment inspector.
//!
//! Design constraints:
//! - Zero sync child processes; reads `/proc` directly in Rust.
//! - Sanitized output: records ONLY `{ pid, ppid, comm, category }`.
//!   NEVER returns raw command-line arguments, conversation text, or env values.
//! - `/proc` children CANNOT distinguish foreground vs background; unexplained running
//!   children are classified as `bg_command` (never `main_turn`).
//! - Excluded infra (desktop portals, dbus, herdr-core, pipewire, etc.), engine helpers
//!   (`ps -o command= -p`, `claude-statusline-hook`, `codex-pane-launch.sh`), mail-watch
//!   processes, MCP servers, engine daemons, and baselined resident PIDs are filtered out.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

const USER_HZ: f64 = 100.0;
const RESIDENT_CANDIDATE_MIN_AGE_MS: u64 = 15_000;

const DESKTOP_AND_INFRA_EXCLUSIONS: &[&str] = &[
    "dbus-daemon", "dbus-broker", "dbus-broker-launch", "gvfsd", "gvfsd-fuse", "gvfsd-metadata",
    "gvfsd-trash", "gvfsd-network", "gvfsd-http", "gvfs-udisks2-volume-monitor",
    "xdg-desktop-portal", "xdg-desktop-portal-gtk", "xdg-desktop-portal-gnome",
    "xdg-desktop-portal-kde", "xdg-permission-store", "xdg-document-portal", "at-spi-bus-launcher",
    "at-spi2-registryd", "dconf-service", "pipewire", "pipewire-pulse", "wireplumber",
    "pulseaudio", "gnome-keyring-daemon", "gpg-agent", "ssh-agent", "systemd", "herdr-core",
    "herdr", "ovisd",
];

const DESKTOP_COMM_PREFIXES: &[&str] = &[
    "gvfsd-", "gvfs-", "xdg-desktop-por", "xdg-desktop-portal", "xdg-permission-",
    "xdg-document-", "at-spi", "gnome-keyring-", "dbus-broker",
];

const MCP_CMDLINE_HINTS: &[&str] = &[
    "mcp-server", "mcp_server", "@modelcontextprotocol", "modelcontextprotocol", "mcp-stdio", "ch-mcp",
];

const ENGINE_DAEMON_HINTS: &[&str] = &[
    "app-server", "opencode serve", "language-server", "typescript-language-server", "rust-analyzer",
    "pyright-langserver", "codex-code-mode", "codex-computer-use", "__omp_worker_daemon",
    "omp daemon", "opencode-pty",
];

const ENGINE_COMM_EXACT: &[&str] = &[
    "claude", "claude-code", "codex", "agy", "antigravity", "pi", "omp", "opencode", "kimi", "grok", "zcode",
];

const TRANSIENT_COMM_EXCLUSIONS: &[&str] = &[
    "sleep", "bash", "sh", "dash", "zsh", "curl", "wget", "git", "grep", "egrep", "rg", "sed",
    "awk", "cat", "head", "tail", "ls", "find", "ps", "cp", "mv", "rm", "mkdir", "tar", "gzip",
    "unzip", "ssh", "scp", "rsync", "test", "true", "false", "env",
];

const WATCH_CMDLINE_HINTS: &[&str] = &["watch-once.mjs", "watch-once", "mail-watch"];

#[derive(Debug, Clone)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub comm: String,
    pub state: char,
    pub start_time_ticks: Option<u64>,
    pub age_ms: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct ProcSnapshot {
    pub procs: HashMap<u32, ProcEntry>,
    pub children_by_ppid: HashMap<u32, Vec<u32>>,
    pub uptime_sec: Option<f64>,
    pub scan_ok: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TerminalProcInspection {
    pub scan_ok: bool,
    pub engine_root_pid: Option<u32>,
    pub active_bg_pids: Vec<u32>,
    pub resident_candidate_pids: Vec<u32>,
    pub watch_pid_present: bool,
    pub subtree_pids: HashSet<u32>,
    pub unattributed_pids: Vec<u32>,
}

/// Parse `/proc/<pid>/stat` safely even when `comm` contains spaces or `)`.
pub fn parse_proc_stat(raw: &str, uptime_sec: Option<f64>) -> Option<ProcEntry> {
    let open_idx = raw.find('(')?;
    let close_idx = raw.rfind(')')?;
    if open_idx == 0 || close_idx <= open_idx {
        return None;
    }
    let pid: u32 = raw[..open_idx].trim().parse().ok()?;
    if pid == 0 {
        return None;
    }
    let comm = raw[open_idx + 1..close_idx].to_string();
    let rest = raw[close_idx + 1..].trim_start();
    let mut fields = rest.split_ascii_whitespace();
    let state_str = fields.next()?;
    let state = state_str.chars().next()?;
    let ppid: u32 = fields.next()?.parse().ok()?;

    // Field 19 after comm (0-indexed: state=0, ppid=1, ..., starttime=19) -> skip 17 more
    let start_time_ticks = fields.nth(17).and_then(|s| s.parse::<u64>().ok());
    let age_ms = match (uptime_sec, start_time_ticks) {
        (Some(up), Some(ticks)) => {
            let started_sec = (ticks as f64) / USER_HZ;
            let age_sec = (up - started_sec).max(0.0);
            Some((age_sec * 1000.0) as u64)
        }
        _ => None,
    };

    Some(ProcEntry {
        pid,
        ppid,
        comm,
        state,
        start_time_ticks,
        age_ms,
    })
}

/// Single-pass `/proc` snapshot shared across all terminals in one tick.
pub fn scan_proc_snapshot(proc_root: &Path) -> ProcSnapshot {
    let uptime_sec = std::fs::read_to_string(proc_root.join("uptime"))
        .ok()
        .and_then(|s| s.split_ascii_whitespace().next()?.parse::<f64>().ok());

    let mut procs = HashMap::new();
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();

    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return ProcSnapshot::default();
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(info) = parse_proc_stat(&raw, uptime_sec) else {
            continue;
        };
        if matches!(info.state, 'Z' | 'X' | 'x') {
            continue;
        }
        children_by_ppid
            .entry(info.ppid)
            .or_default()
            .push(info.pid);
        procs.insert(info.pid, info);
    }

    ProcSnapshot {
        procs,
        children_by_ppid,
        uptime_sec,
        scan_ok: true,
    }
}

fn read_cmdline_tokens(proc_root: &Path, pid: u32) -> Vec<String> {
    let Ok(bytes) = std::fs::read(proc_root.join(pid.to_string()).join("cmdline")) else {
        return Vec::new();
    };
    bytes
        .split(|b| *b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect()
}

fn basename_lower(s: &str) -> String {
    Path::new(s)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(s)
        .trim()
        .to_ascii_lowercase()
}

pub fn is_excluded_infra_comm(comm: &str, argv: &[String]) -> bool {
    let c = comm.trim().to_ascii_lowercase();
    let mut names = Vec::with_capacity(2);
    if !c.is_empty() {
        names.push(c);
    }
    if let Some(first) = argv.first() {
        let b = basename_lower(first);
        if !b.is_empty() {
            names.push(b);
        }
    }
    for name in &names {
        if DESKTOP_AND_INFRA_EXCLUSIONS.contains(&name.as_str()) {
            return true;
        }
        if DESKTOP_COMM_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            return true;
        }
    }
    false
}

fn looks_like_mcp_server(comm: &str, argv: &[String]) -> bool {
    let c = comm.to_ascii_lowercase();
    let joined = format!("{c} {}", argv.join(" ")).to_ascii_lowercase();
    if MCP_CMDLINE_HINTS.iter().any(|h| joined.contains(h)) {
        return true;
    }
    let lower_tokens: Vec<String> = argv.iter().map(|t| t.to_ascii_lowercase()).collect();
    let head_base = argv.first().map(|s| basename_lower(s)).unwrap_or_default();
    if (head_base == "codinghub" || c == "codinghub")
        && lower_tokens.get(1).map(String::as_str) == Some("mcp")
        && lower_tokens.get(2).map(String::as_str) != Some("config")
    {
        return true;
    }
    if let Some(mcp_idx) = lower_tokens.iter().position(|t| t == "mcp")
        && mcp_idx > 0
    {
        let trailing_only_flags = lower_tokens[mcp_idx + 1..]
            .iter()
            .all(|t| t.starts_with('-'));
        let head = argv
            .first()
            .map(|s| basename_lower(s))
            .unwrap_or_default();
        let interpreter_head = matches!(
            head.as_str(),
            "node" | "nodejs" | "bun" | "deno" | "python" | "python3" | "npx" | "uvx" | "sh" | "bash"
        ) || matches!(
            c.as_str(),
            "node" | "nodejs" | "bun" | "deno" | "python" | "python3"
        );
        let serverish_head = head.contains("mcp")
            || head.contains("chub")
            || head.contains("computer-use")
            || c.starts_with("codex-computer")
            || c.starts_with("chub");
        let pred = &lower_tokens[mcp_idx - 1];
        let script_like_pred = pred.ends_with(".mjs")
            || pred.ends_with(".js")
            || pred.ends_with(".cjs")
            || pred.ends_with(".py")
            || pred.contains("chub");
        if trailing_only_flags
            && (interpreter_head || serverish_head)
            && (script_like_pred || serverish_head || mcp_idx == 1)
        {
            return true;
        }
    }
    for t in &lower_tokens {
        if t.starts_with("mcp-") || t.starts_with("mcp_") || t.contains("/mcp-server") {
            return true;
        }
    }
    false
}

fn looks_like_engine_daemon(comm: &str, argv: &[String]) -> bool {
    let joined = format!("{comm} {}", argv.join(" ")).to_ascii_lowercase();
    ENGINE_DAEMON_HINTS.iter().any(|h| joined.contains(h))
}

fn looks_like_mail_watch(comm: &str, argv: &[String]) -> bool {
    let joined = format!("{comm} {}", argv.join(" ")).to_ascii_lowercase();
    WATCH_CMDLINE_HINTS.iter().any(|h| joined.contains(h))
}

fn looks_like_engine_process(info: &ProcEntry, argv: &[String]) -> bool {
    let comm = info.comm.to_ascii_lowercase();
    if ENGINE_COMM_EXACT.contains(&comm.as_str()) {
        return true;
    }
    if let Some(first) = argv.first() {
        let base = basename_lower(first);
        if ENGINE_COMM_EXACT.contains(&base.as_str()) {
            return true;
        }
        if matches!(base.as_str(), "node" | "bun" | "deno") {
            let joined = argv.join(" ").to_ascii_lowercase();
            return joined.contains("claude-code")
                || joined.contains("@anthropic-ai/claude")
                || joined.contains("codex-cli")
                || joined.contains("opencode")
                || joined.contains("antigravity");
        }
    }
    false
}

fn is_engine_helper_process(comm: &str, argv: &[String]) -> bool {
    let c = comm.to_ascii_lowercase();
    let lower_tokens: Vec<String> = argv.iter().map(|t| t.to_ascii_lowercase()).collect();
    let joined = lower_tokens.join(" ");
    let base_head = argv
        .first()
        .map(|s| basename_lower(s))
        .unwrap_or_default();

    if c == "ps" || base_head == "ps" {
        if lower_tokens.iter().any(|t| t == "-o")
            && lower_tokens.iter().any(|t| t.starts_with("command="))
            && lower_tokens.iter().any(|t| t == "-p")
        {
            return true;
        }
        if joined.contains("ps -o command= -p") {
            return true;
        }
    }
    if matches!(c.as_str(), "sh" | "bash" | "dash")
        && lower_tokens.iter().any(|t| t.contains("ps -o command= -p"))
    {
        return true;
    }
    if c.starts_with("claude-statusli")
        || c.starts_with("statusline-tee")
        || c.contains("statusline-hook")
    {
        return true;
    }
    if lower_tokens
        .iter()
        .any(|t| t.contains("claude-statusline-hook") || t.contains("statusline-tee.sh"))
    {
        return true;
    }
    if argv
        .iter()
        .any(|t| basename_lower(t) == "codex-pane-launch.sh")
    {
        return true;
    }
    false
}

fn is_resident_candidate(
    info: &ProcEntry,
    has_transcript_bg_commands: bool,
    has_active_engine_work: bool,
) -> bool {
    if info.age_ms.unwrap_or(0) < RESIDENT_CANDIDATE_MIN_AGE_MS {
        return false;
    }
    let comm = info.comm.to_ascii_lowercase();
    if TRANSIENT_COMM_EXCLUSIONS.contains(&comm.as_str()) {
        return false;
    }
    if has_transcript_bg_commands || has_active_engine_work {
        return false;
    }
    true
}

#[derive(Debug, Clone, Default)]
pub struct BareShellProbe { pub is_bare_shell_no_children: bool, pub proc_age_ms: Option<u64> }

pub fn inspect_bare_shell_no_children(
    proc_root: &Path, snapshot: &ProcSnapshot, shell_pid: Option<u32>, fg_pid: Option<u32>, fg_argv: &[String],
) -> BareShellProbe {
    let Some(fp) = fg_pid.or(shell_pid).filter(|_| snapshot.scan_ok) else { return Default::default(); };
    let Some(info) = snapshot.procs.get(&fp) else { return Default::default(); };
    let cmd = read_cmdline_tokens(proc_root, fp);
    let argv = if cmd.is_empty() { fg_argv } else { cmd.as_slice() };
    if !crate::herdr_adapter::is_plain_shell_argv(Some(&info.comm), argv)
        || snapshot.children_by_ppid.get(&fp).is_some_and(|k| !k.is_empty())
        || shell_pid.is_some_and(|sp| sp != fp && snapshot.children_by_ppid.get(&sp).is_some_and(|k| k.iter().any(|&c| c != fp)))
    { return Default::default(); }
    let proc_age_ms = shell_pid.and_then(|sp| snapshot.procs.get(&sp)).and_then(|e| e.age_ms).or(info.age_ms);
    BareShellProbe { is_bare_shell_no_children: true, proc_age_ms }
}

fn find_first_engine_descendant(proc_root: &Path, snapshot: &ProcSnapshot, start_pid: u32) -> Option<u32> {
    if let Some(info) = snapshot.procs.get(&start_pid)
        && looks_like_engine_process(info, &read_cmdline_tokens(proc_root, start_pid))
    {
        return Some(start_pid);
    }
    let mut visited = HashSet::from([start_pid]);
    let mut queue = VecDeque::from([start_pid]);
    while let Some(pid) = queue.pop_front() {
        let Some(kids) = snapshot.children_by_ppid.get(&pid) else { continue };
        let mut sorted: Vec<u32> = kids.iter().copied().filter(|k| visited.insert(*k)).collect();
        sorted.sort_unstable();
        for kid in sorted {
            if let Some(info) = snapshot.procs.get(&kid)
                && looks_like_engine_process(info, &read_cmdline_tokens(proc_root, kid))
            {
                return Some(kid);
            }
            queue.push_back(kid);
        }
    }
    None
}

/// Inspect the process subtree of a terminal using a pre-scanned `ProcSnapshot`.
#[allow(clippy::too_many_arguments)]
pub fn inspect_terminal_processes(
    proc_root: &Path,
    snapshot: &ProcSnapshot,
    shell_pid: Option<u32>,
    fg_pid: Option<u32>,
    has_transcript_bg_commands: bool,
    has_active_engine_work: bool,
    resident_baseline: Option<&HashSet<u32>>,
) -> TerminalProcInspection {
    let mut out = TerminalProcInspection {
        scan_ok: snapshot.scan_ok,
        ..Default::default()
    };

    // Determine engine root PID: drill through wrapper scripts via shallowest BFS match for fg_pid or shell_pid
    let engine_root = if let Some(fp) = fg_pid.filter(|p| snapshot.procs.contains_key(p)) {
        find_first_engine_descendant(proc_root, snapshot, fp).or(Some(fp))
    } else if let Some(sp) = shell_pid.filter(|p| snapshot.procs.contains_key(p)) {
        find_first_engine_descendant(proc_root, snapshot, sp).or(Some(sp))
    } else {
        None
    };

    out.engine_root_pid = engine_root;
    let Some(root_pid) = engine_root else {
        return out;
    };

    // BFS subtree under root_pid (excluding root_pid itself)
    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    visited.insert(root_pid);
    if let Some(kids) = snapshot.children_by_ppid.get(&root_pid) {
        for &k in kids {
            if visited.insert(k) {
                queue.push_back(k);
            }
        }
    }

    let mut subtree_order = Vec::new();
    while let Some(pid) = queue.pop_front() {
        subtree_order.push(pid);
        out.subtree_pids.insert(pid);
        if let Some(kids) = snapshot.children_by_ppid.get(&pid) {
            for &k in kids {
                if visited.insert(k) {
                    queue.push_back(k);
                }
            }
        }
    }

    // Read cmdlines only for subtree PIDs
    let mut tokens_by_pid: HashMap<u32, Vec<String>> = HashMap::new();
    for &pid in &subtree_order {
        tokens_by_pid.insert(pid, read_cmdline_tokens(proc_root, pid));
    }

    // Reconstruct short-lived empty-cmdline `sh` -> `ps` helper pairs
    let mut empty_helpers: HashSet<u32> = HashSet::new();
    for &pid in &subtree_order {
        let Some(info) = snapshot.procs.get(&pid) else {
            continue;
        };
        let comm = info.comm.to_ascii_lowercase();
        if (comm == "sh" || comm == "bash")
            && info.ppid == root_pid
            && tokens_by_pid.get(&pid).map(|v| v.is_empty()).unwrap_or(true)
            && snapshot
                .children_by_ppid
                .get(&pid)
                .map(|kids| {
                    kids.iter().any(|k| {
                        snapshot
                            .procs
                            .get(k)
                            .map(|ki| ki.comm.eq_ignore_ascii_case("ps"))
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false)
        {
            empty_helpers.insert(pid);
        }
    }
    for &pid in &subtree_order {
        let Some(info) = snapshot.procs.get(&pid) else {
            continue;
        };
        if info.comm.eq_ignore_ascii_case("ps")
            && tokens_by_pid.get(&pid).map(|v| v.is_empty()).unwrap_or(true)
            && empty_helpers.contains(&info.ppid)
        {
            empty_helpers.insert(pid);
        }
    }

    for pid in subtree_order {
        let Some(info) = snapshot.procs.get(&pid) else {
            continue;
        };
        let argv = tokens_by_pid.get(&pid).map(|v| v.as_slice()).unwrap_or(&[]);

        if is_excluded_infra_comm(&info.comm, argv) {
            continue;
        }
        if empty_helpers.contains(&pid) || is_engine_helper_process(&info.comm, argv) {
            continue;
        }
        if looks_like_mail_watch(&info.comm, argv) {
            out.watch_pid_present = true;
            continue;
        }
        if looks_like_mcp_server(&info.comm, argv) || looks_like_engine_daemon(&info.comm, argv) {
            continue;
        }
        if resident_baseline.map(|b| b.contains(&pid)).unwrap_or(false) {
            continue;
        }
        if is_resident_candidate(info, has_transcript_bg_commands, has_active_engine_work) {
            out.resident_candidate_pids.push(pid);
        }
        out.active_bg_pids.push(pid);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_with_spaces_and_parens_in_comm() {
        let line = "1234 (my (weird) proc) S 100 1234 1234 0 -1 4194304 100 0 0 0 10 10 0 0 20 0 1 0 95000\n";
        let entry = parse_proc_stat(line, Some(1000.0)).expect("parse");
        assert_eq!(entry.pid, 1234);
        assert_eq!(entry.ppid, 100);
        assert_eq!(entry.comm, "my (weird) proc");
        assert_eq!(entry.state, 'S');
        assert_eq!(entry.start_time_ticks, Some(95000));
        assert_eq!(entry.age_ms, Some(50_000));
    }

    #[test]
    fn filters_infra_watch_mcp_and_keeps_real_bg_child() {
        let tmp = tempfile::tempdir().expect("tmp");
        std::fs::write(tmp.path().join("uptime"), "1000.00 5000.00\n").unwrap();
        write_proc(tmp.path(), 1000, 1, "bash", &["bash"]);
        write_proc(tmp.path(), 1001, 1000, "claude", &["claude"]);
        write_proc(tmp.path(), 1002, 1001, "node", &["node", "/path/watch-once.mjs"]);
        write_proc(tmp.path(), 1003, 1001, "node", &["node", "/path/chub.mjs", "mcp"]);
        write_proc(tmp.path(), 1004, 1001, "sleep", &["sleep", "90"]);
        let snap = scan_proc_snapshot(tmp.path());
        let res = inspect_terminal_processes(tmp.path(), &snap, Some(1000), Some(1001), false, false, None);
        assert_eq!((res.engine_root_pid, res.watch_pid_present, res.active_bg_pids), (Some(1001), true, vec![1004]));
    }

    #[test]
    fn i556_codinghub_mcp_is_helper_while_other_subcommands_stay_bg_tasks() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(looks_like_mcp_server("codinghub", &s(&["codinghub", "mcp"])));
        assert!(looks_like_mcp_server("codinghub", &s(&["/home/user/.local/bin/codinghub", "mcp", "--project-root", "/proj"])));
        assert!(!looks_like_mcp_server("codinghub", &s(&["codinghub", "send", "leader"])));
        assert!(!looks_like_mcp_server("codinghub", &s(&["codinghub", "subcli", "status"])));
        assert!(!looks_like_mcp_server("codinghub", &s(&["codinghub", "mcp", "config"])));
        let tmp = tempfile::tempdir().expect("tmp");
        std::fs::write(tmp.path().join("uptime"), "1000.00 5000.00\n").unwrap();
        write_proc(tmp.path(), 2000, 1, "bash", &["bash"]);
        write_proc(tmp.path(), 2001, 2000, "claude", &["claude"]);
        write_proc(tmp.path(), 2002, 2001, "codinghub", &["/usr/local/bin/codinghub", "mcp"]);
        write_proc(tmp.path(), 2003, 2001, "codinghub", &["codinghub", "subcli", "run", "--task", "t.md"]);
        let snap = scan_proc_snapshot(tmp.path());
        let res = inspect_terminal_processes(tmp.path(), &snap, Some(2000), Some(2001), false, false, None);
        assert_eq!(res.active_bg_pids, vec![2003]);
    }

    fn write_proc(root: &Path, pid: u32, ppid: u32, comm: &str, argv: &[&str]) {
        let d = root.join(pid.to_string());
        std::fs::create_dir_all(&d).unwrap();
        let stat = format!("{pid} ({comm}) S {ppid} {pid} {pid} 0 -1 4194304 100 0 0 0 10 10 0 0 20 0 1 0 99900\n");
        std::fs::write(d.join("stat"), stat).unwrap();
        std::fs::write(d.join("cmdline"), format!("{}\0", argv.join("\0"))).unwrap();
    }

    #[test]
    fn drills_through_rotate_script_for_all_four_engines_and_both_entry_paths() {
        for (idx, engine) in ["claude", "codex", "agy", "pi"].iter().enumerate() {
            let tmp = tempfile::tempdir().expect("tmp");
            std::fs::write(tmp.path().join("uptime"), "1000.00 5000.00\n").unwrap();
            let b = 3000 + (idx as u32) * 10;
            write_proc(tmp.path(), b, 1, "bash", &["bash"]);
            write_proc(tmp.path(), b + 1, b, "bash", &["bash", ".rotate-launch-leader.sh"]);
            write_proc(tmp.path(), b + 2, b + 1, engine, &[engine]);
            write_proc(tmp.path(), b + 3, b + 2, "codinghub", &["codinghub", "mcp"]);
            write_proc(tmp.path(), b + 4, b + 2, "codinghub", &["codinghub", "watch-once"]);
            let snap = scan_proc_snapshot(tmp.path());
            for fg in [Some(b + 1), None] {
                let res = inspect_terminal_processes(tmp.path(), &snap, Some(b), fg, false, false, None);
                assert_eq!(res.engine_root_pid, Some(b + 2), "{engine} fg={fg:?}");
                assert!(res.watch_pid_present, "{engine} fg={fg:?}");
                assert!(res.active_bg_pids.is_empty(), "{engine} fg={fg:?}: {:?}", res.active_bg_pids);
            }
        }
    }

    #[test]
    fn rotate_script_cargo_and_nested_agent_and_direct_and_bare_bash() {
        let tmp = tempfile::tempdir().expect("tmp");
        std::fs::write(tmp.path().join("uptime"), "1000.00 5000.00\n").unwrap();
        write_proc(tmp.path(), 4000, 1, "bash", &["bash"]);
        write_proc(tmp.path(), 4001, 4000, "bash", &["bash", ".rotate-launch-leader.sh"]);
        write_proc(tmp.path(), 4002, 4001, "claude", &["claude"]);
        write_proc(tmp.path(), 4003, 4002, "codinghub", &["codinghub", "mcp"]);
        write_proc(tmp.path(), 4004, 4002, "codinghub", &["codinghub", "watch-once"]);
        write_proc(tmp.path(), 4005, 4002, "cargo", &["cargo", "test"]);
        let snap = scan_proc_snapshot(tmp.path());
        let res = inspect_terminal_processes(tmp.path(), &snap, Some(4000), Some(4001), false, false, None);
        assert_eq!((res.engine_root_pid, res.watch_pid_present, res.active_bg_pids), (Some(4002), true, vec![4005]));

        // Nested child agent under shallow agent: keep shallow root, count child agent as 1 bg task
        let tmp2 = tempfile::tempdir().expect("tmp2");
        std::fs::write(tmp2.path().join("uptime"), "1000.00 5000.00\n").unwrap();
        write_proc(tmp2.path(), 5000, 1, "bash", &["bash"]);
        write_proc(tmp2.path(), 5001, 5000, "bash", &["bash", ".rotate-launch-leader.sh"]);
        write_proc(tmp2.path(), 5002, 5001, "claude", &["claude"]);
        write_proc(tmp2.path(), 5003, 5002, "claude", &["claude", "-p", "sub"]);
        let snap2 = scan_proc_snapshot(tmp2.path());
        let res2 = inspect_terminal_processes(tmp2.path(), &snap2, Some(5000), Some(5001), false, false, None);
        assert_eq!((res2.engine_root_pid, res2.active_bg_pids), (Some(5002), vec![5003]));
        // Direct launch (fg is agent itself) keeps root at 5002 and counts nested 5003 as bg
        let res_direct = inspect_terminal_processes(tmp2.path(), &snap2, Some(5000), Some(5002), false, false, None);
        assert_eq!((res_direct.engine_root_pid, res_direct.active_bg_pids), (Some(5002), vec![5003]));

        // Bare bash without any agent falls back to bash
        let tmp3 = tempfile::tempdir().expect("tmp3");
        std::fs::write(tmp3.path().join("uptime"), "1000.00 5000.00\n").unwrap();
        write_proc(tmp3.path(), 6000, 1, "bash", &["bash"]);
        let snap3 = scan_proc_snapshot(tmp3.path());
        let res3 = inspect_terminal_processes(tmp3.path(), &snap3, Some(6000), Some(6000), false, false, None);
        assert_eq!((res3.engine_root_pid, res3.active_bg_pids), (Some(6000), Vec::<u32>::new()));
    }
}
