//! Resolve the effective foreground agent PID and argv when a shell launch
//! wrapper sits between the terminal foreground process and the real engine.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

const MAX_DEPTH: usize = 4;
const MAX_VISITED: usize = 32;
const ENGINE_NAMES: &[&str] = &[
    "claude", "claude-code", "codex", "agy", "antigravity", "pi", "omp", "opencode", "kimi",
    "kimi-code", "grok", "zcode", "zcode-cli",
];
const SHELL_NAMES: &[&str] = &["sh", "bash", "zsh", "fish", "dash", "env"];

fn basename_lower(s: &str) -> String {
    Path::new(s).file_name().and_then(|n| n.to_str()).unwrap_or(s)
        .trim().trim_start_matches('-').to_ascii_lowercase()
}

fn is_shell_argv(argv: &[String]) -> bool {
    argv.first().is_some_and(|a| SHELL_NAMES.contains(&basename_lower(a).as_str()))
}

fn is_engine_argv(argv: &[String]) -> bool {
    let Some(first) = argv.first() else { return false };
    let b0 = basename_lower(first);
    if ENGINE_NAMES.contains(&b0.as_str()) { return true; }
    if !matches!(b0.as_str(), "node" | "bun") { return false; }
    let rest = &argv[1..];
    !rest.iter().any(|a| a.to_ascii_lowercase().contains("mcp"))
        && rest.iter().any(|a| {
            let b = basename_lower(a);
            ENGINE_NAMES.iter().any(|e| b == *e || b.starts_with(&format!("{e}.")) || b.starts_with(&format!("{e}-")))
        })
}

fn parse_stat(raw: &str) -> Option<(u32, char, u32)> {
    let (open, close) = (raw.find('(')?, raw.rfind(')')?);
    if open == 0 || close <= open { return None; }
    let pid = raw[..open].trim().parse().ok()?;
    let mut f = raw[close + 1..].trim_start().split_ascii_whitespace();
    Some((pid, f.next()?.chars().next()?, f.next()?.parse().ok()?))
}

fn is_dead_or_zombie(proc_root: &Path, pid: u32) -> bool {
    std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()
        .and_then(|s| parse_stat(&s)).is_some_and(|(_, st, _)| matches!(st, 'Z' | 'X' | 'x'))
}

fn read_cmdline_tokens(proc_root: &Path, pid: u32) -> Vec<String> {
    std::fs::read(proc_root.join(pid.to_string()).join("cmdline")).map(|b| {
        b.split(|c| *c == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
    }).unwrap_or_default()
}

fn read_task_children(proc_root: &Path, pid: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(proc_root.join(pid.to_string()).join("task")) else { return Vec::new() };
    entries.flatten().flat_map(|e| {
        std::fs::read_to_string(e.path().join("children")).unwrap_or_default()
            .split_ascii_whitespace().filter_map(|s| s.parse::<u32>().ok()).collect::<Vec<_>>()
    }).collect()
}

fn scan_children_by_ppid(proc_root: &Path) -> HashMap<u32, Vec<u32>> {
    let mut map: HashMap<u32, Vec<u32>> = HashMap::new();
    let Ok(entries) = std::fs::read_dir(proc_root) else { return map };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) { continue; }
        if let Ok(raw) = std::fs::read_to_string(entry.path().join("stat"))
            && let Some((pid, st, ppid)) = parse_stat(&raw)
            && !matches!(st, 'Z' | 'X' | 'x')
        {
            map.entry(ppid).or_default().push(pid);
        }
    }
    for kids in map.values_mut() { kids.sort_unstable(); }
    map
}

pub fn resolve_effective_fg(
    proc_root: &Path,
    fg_pid: Option<i64>,
    term_pid: Option<i64>,
    fg_argv: &[String],
) -> (Option<i64>, Vec<String>) {
    let fallback = || (fg_pid, fg_argv.to_vec());
    if is_engine_argv(fg_argv) || (!fg_argv.is_empty() && !is_shell_argv(fg_argv)) { return fallback(); }
    let Some(start) = fg_pid.or(term_pid).filter(|&p| p > 0).map(|p| p as u32) else { return fallback() };
    let (mut queue, mut visited) = (VecDeque::from([(start, 0usize)]), HashSet::from([start]));
    let mut stat_index: Option<HashMap<u32, Vec<u32>>> = None;
    while let Some((cur, depth)) = queue.pop_front() {
        if depth >= MAX_DEPTH { continue; }
        let mut kids = read_task_children(proc_root, cur);
        if kids.is_empty() {
            kids = stat_index.get_or_insert_with(|| scan_children_by_ppid(proc_root)).get(&cur).cloned().unwrap_or_default();
        }
        for kid in kids {
            if !visited.insert(kid) { continue; }
            if visited.len() > MAX_VISITED { return fallback(); }
            if is_dead_or_zombie(proc_root, kid) { continue; }
            let argv = read_cmdline_tokens(proc_root, kid);
            if is_engine_argv(&argv) { return (Some(kid as i64), argv); }
            if is_shell_argv(&argv) { queue.push_back((kid, depth + 1)); }
        }
    }
    fallback()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_proc(root: &Path, pid: u32, ppid: u32, state: char, argv: &[&str], kids: &[u32]) {
        let pdir = root.join(pid.to_string());
        std::fs::create_dir_all(pdir.join("task").join(pid.to_string())).unwrap();
        std::fs::write(pdir.join("stat"), format!("{pid} (cmd) {state} {ppid} 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n")).unwrap();
        let mut cmd = Vec::new();
        for a in argv { cmd.extend_from_slice(a.as_bytes()); cmd.push(0); }
        std::fs::write(pdir.join("cmdline"), cmd).unwrap();
        if !kids.is_empty() {
            let line = kids.iter().map(u32::to_string).collect::<Vec<_>>().join(" ");
            std::fs::write(pdir.join("task").join(pid.to_string()).join("children"), format!("{line}\n")).unwrap();
        }
    }

    #[test]
    fn resolves_four_engines_under_rotate_launch_wrapper() {
        for eng in ["claude", "codex", "agy", "pi"] {
            let dir = tempfile::tempdir().unwrap();
            mk_proc(dir.path(), 100, 1, 'S', &["bash", "/tmp/.rotate-launch-1.sh"], &[200]);
            mk_proc(dir.path(), 200, 100, 'S', &[eng, "--flag"], &[]);
            let (pid, argv) = resolve_effective_fg(dir.path(), Some(100), Some(99), &["bash".into(), "/tmp/.rotate-launch-1.sh".into()]);
            assert_eq!((pid, argv), (Some(200), vec![eng.to_string(), "--flag".to_string()]), "{eng}");
        }
    }

    #[test]
    fn resolves_nested_iso_wrapper_and_stops_at_codex_before_child_bash() {
        let dir = tempfile::tempdir().unwrap();
        mk_proc(dir.path(), 100, 1, 'S', &["bash", "/tmp/.rotate-launch-a.sh"], &[150]);
        mk_proc(dir.path(), 150, 100, 'S', &["bash", "/tmp/.rotate-iso-a.sh"], &[200]);
        mk_proc(dir.path(), 200, 150, 'S', &["codex", "resume", "s1"], &[300]);
        mk_proc(dir.path(), 300, 200, 'S', &["bash", "-lc", "echo hi"], &[]);
        let (pid, argv) = resolve_effective_fg(dir.path(), Some(100), None, &["bash".into(), "/tmp/.rotate-launch-a.sh".into()]);
        assert_eq!((pid, argv[0].as_str()), (Some(200), "codex"));
    }

    #[test]
    fn stat_fallback_and_direct_engine_zero_proc_fast_path() {
        let dir = tempfile::tempdir().unwrap();
        mk_proc(dir.path(), 10, 1, 'S', &["sh", "/tmp/agent-shim.sh"], &[]);
        mk_proc(dir.path(), 20, 10, 'S', &["node", "/opt/cli/claude.js", "--resume", "id1"], &[]);
        std::fs::remove_dir_all(dir.path().join("10/task")).unwrap();
        let (pid, argv) = resolve_effective_fg(dir.path(), Some(10), None, &["sh".into(), "/tmp/agent-shim.sh".into()]);
        assert_eq!((pid, argv[1].as_str()), (Some(20), "/opt/cli/claude.js"));
        let direct = vec!["claude".into(), "--print".into()];
        assert_eq!(resolve_effective_fg(Path::new("/nonexistent-proc-s224"), Some(77), None, &direct), (Some(77), direct));
    }

    #[test]
    fn no_false_positive_for_dir_name_bare_shell_zombie_or_cargo_sleep() {
        let dir = tempfile::tempdir().unwrap();
        mk_proc(dir.path(), 1, 0, 'S', &["bash", "/tmp/claude-dir/.rotate-launch.sh"], &[2, 3, 4]);
        mk_proc(dir.path(), 2, 1, 'Z', &["claude"], &[]);
        mk_proc(dir.path(), 3, 1, 'S', &["cargo", "test"], &[]);
        mk_proc(dir.path(), 4, 1, 'S', &["sleep", "30"], &[]);
        let wrap = vec!["bash".into(), "/tmp/claude-dir/.rotate-launch.sh".into()];
        assert_eq!(resolve_effective_fg(dir.path(), Some(1), None, &wrap), (Some(1), wrap));
        assert!(crate::seat_env::is_idle_shell("bash /tmp/.rotate-launch.sh"));
        let bare = vec!["bash".into()];
        assert_eq!(resolve_effective_fg(dir.path(), Some(1), None, &bare), (Some(1), bare));
        assert!(crate::seat_env::is_idle_shell("bash"));
        assert!(!is_engine_argv(&["node".into(), "/opt/claude-mcp-server.js".into()]));
    }
}
