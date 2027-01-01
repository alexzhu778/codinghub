use std::collections::{HashMap, HashSet};
use std::path::Path;

use js_blank::is_js_whitespace;

use crate::paths::{is_absolute_path, is_job_id, is_session_id};
use crate::types::{ClaudeAttach, LaunchedProcess, ProcessCandidate, ProcessRow};

const CLAUDE_VALUE_OPTIONS: &[&str] = &[
    "--prefill",
    "--prefill-b64",
    "--deep-link-repo",
    "--deep-link-last-fetch",
    "--deep-link-cwd-b64",
    "--handle-uri",
    "--settings",
    "--managed-settings",
    "--setting-sources",
    "--client-data-url",
    "--watch-artifact",
    "--watch-artifact-no-autoreact",
    "--team-name",
    "--agent-id",
    "--agent-name",
    "--agent-color",
    "--parent-session-id",
    "--agent-type",
    "--model",
    "--agent",
    "--routine",
    "--effort",
    "--fast-mode",
    "--permission-mode",
    "--inherit-permission-mode",
    "--proactivity",
    "--debug-file",
    "--system-prompt",
    "--system-prompt-file",
    "--append-system-prompt",
    "--append-system-prompt-file",
    "--system-prompt-snapshot",
    "--append-subagent-system-prompt",
    "--append-subagent-system-prompt-file",
    "--plan-mode-instructions",
    "--permission-prompt-tool",
    "--permission-prompts",
    "--json-schema",
    "--fallback-model",
    "--advisor",
    "--agents",
    "--name",
    "-n",
    "--allowedTools",
    "--allowed-tools",
    "--disallowedTools",
    "--disallowed-tools",
    "--tools",
    "--add-dir",
    "--mcp-config",
    "--betas",
    "--file",
    "--channels",
    "--dangerously-load-development-channels",
    "--plugin-dir",
    "--plugin-dir-no-mcp",
    "--plugin-url",
    "--remote-control-session-name-prefix",
    "--exec",
    "-m",
    "--sdk-url",
    "--thinking",
    "--thinking-display",
    "--max-thinking-tokens",
    "--max-turns",
    "--max-budget-usd",
    "--task-budget",
    "--autocompact",
    "--rewind-files",
    "--resume-session-at",
    "--resume-drops-turn",
    "--workload",
    "--output-format",
    "--input-format",
    "--teammate-mode",
    "--messaging-socket-path",
    "--session-id",
    "--environment",
    "--pool",
    "--ref",
    "--on-branch",
    "--correlation-id",
    "--forward-home-settings",
    "--project-config-root",
    "--attach-serve",
    "--runner-declares",
];

const CLAUDE_LIST_OPTIONS: &[&str] = &[
    "--allowedTools",
    "--allowed-tools",
    "--disallowedTools",
    "--disallowed-tools",
    "--tools",
    "--add-dir",
    "--mcp-config",
    "--betas",
    "--file",
    "--channels",
    "--dangerously-load-development-channels",
];

const CLAUDE_OPTIONAL_VALUE_OPTIONS: &[&str] = &[
    "-d",
    "--debug",
    "-r",
    "--resume",
    "--from-pr",
    "-w",
    "--worktree",
    "--teleport",
    "--cloud",
    "--remote",
    "--project",
    "--remote-control",
    "--rc",
    "--prompt-suggestions",
];

const CLAUDE_FLAGS: &[&str] = &[
    "-d2e",
    "--debug-to-stderr",
    "--verbose",
    "-p",
    "--print",
    "--bare",
    "--safe-mode",
    "--init",
    "--init-only",
    "--maintenance",
    "--include-hook-events",
    "--include-partial-messages",
    "--forward-subagent-text",
    "--session-mirror",
    "--await-claim",
    "--await-initialize",
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
    "--replay-user-messages",
    "--host-auth-is-org-sign-in",
    "--enable-auth-status",
    "--restricted",
    "--allow-other-models",
    "--exclude-dynamic-system-prompt-sections",
    "--include-unsupported-models",
    "-c",
    "--continue",
    "--fork-session",
    "--deep-link-origin",
    "--no-session-persistence",
    "--reply-on-resume",
    "--ide",
    "--desktop",
    "--strict-mcp-config",
    "--disable-slash-commands",
    "--chrome",
    "--no-chrome",
    "--tmux",
    "--enable-auto-mode",
    "--bg",
    "--background",
    "--brief",
    "--ax-screen-reader",
    "--plan-mode-required",
    "--hard-fail",
];

const CLAUDE_NOT_BEFORE_VERB: &[&str] = &["--exec", "-m", "--handle-uri"];

const CLAUDE_NOT_WITH_VERB: &[&str] = &[
    "-p",
    "--print",
    "--bg",
    "--background",
    "--routine",
    "-h",
    "--help",
    "-v",
    "-V",
    "--version",
];

const CLAUDE_SESSION_OPTIONS: &[&str] = &[
    "-c",
    "--continue",
    "-r",
    "--resume",
    "--session-id",
    "--fork-session",
    "--resume-session-at",
    "--resume-drops-turn",
    "--from-pr",
    "--prefill",
    "--prefill-b64",
    "--reply-on-resume",
];

const CLAUDE_NOT_RESUMED_EXTRA: &[&str] = &[
    "--no-session-persistence",
    "-w",
    "--worktree",
    "--teleport",
    "--cloud",
    "--remote",
    "--init-only",
    "--maintenance",
    "--attach-serve",
    "--exec",
    "--sdk-url",
    "--handle-uri",
];

/// Returns `true` if `text` names Claude's executable (Windows paths/extensions matched case-insensitively).
pub(crate) fn is_claude_executable(text: &str) -> bool {
    let win = text.contains('\\')
        || (text.len() >= 4 && text[text.len() - 4..].eq_ignore_ascii_case(".exe"));
    let owned;
    let s = if win {
        owned = text.to_lowercase();
        owned.as_str()
    } else {
        text
    };
    let tail = match s.rfind(['/', '\\']) {
        Some(idx) => &s[idx + 1..],
        None => s,
    };
    tail == "claude" || tail == "claude.exe"
}

pub(crate) fn is_node_executable(path: &str) -> bool {
    let tail = match path.rfind(['/', '\\']) {
        Some(idx) => &path[idx + 1..],
        None => path,
    };
    tail.eq_ignore_ascii_case("node") || tail.eq_ignore_ascii_case("node.exe")
}

fn is_node_or_bun_executable(path: &str) -> bool {
    let tail = match path.rfind(['/', '\\']) {
        Some(idx) => &path[idx + 1..],
        None => path,
    };
    tail.eq_ignore_ascii_case("node")
        || tail.eq_ignore_ascii_case("node.exe")
        || tail.eq_ignore_ascii_case("bun")
        || tail.eq_ignore_ascii_case("bun.exe")
}

pub(crate) fn is_claude_cli_script(path: &str) -> bool {
    const SUFFIX: &str = "node_modules/@anthropic-ai/claude-code/cli.js";
    let normalized = path.replace('\\', "/");
    if let Some(prefix) = normalized.strip_suffix(SUFFIX) {
        prefix.is_empty() || prefix.ends_with('/')
    } else {
        false
    }
}

fn is_semver_digits(s: &str) -> bool {
    let mut parts = s.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(a), Some(b), Some(c), None) => {
            !a.is_empty()
                && !b.is_empty()
                && !c.is_empty()
                && a.bytes().all(|x| x.is_ascii_digit())
                && b.bytes().all(|x| x.is_ascii_digit())
                && c.bytes().all(|x| x.is_ascii_digit())
        }
        _ => false,
    }
}

/// Returns `true` if the process descriptor represents a Claude Code process.
pub fn is_claude_process(entry: &ProcessCandidate) -> bool {
    let name = entry.name.as_deref().unwrap_or("");
    let argv0 = entry.argv0.as_deref().unwrap_or("");
    let arg0 = entry
        .argv
        .as_deref()
        .and_then(|v| v.first())
        .map(String::as_str)
        .unwrap_or("");
    if is_claude_executable(name) || is_claude_executable(argv0) || is_claude_executable(arg0) {
        return true;
    }
    let arg1 = entry
        .argv
        .as_deref()
        .and_then(|v| v.get(1))
        .map(String::as_str)
        .unwrap_or("");
    if is_node_executable(arg0) && is_claude_cli_script(arg1) {
        return true;
    }
    is_semver_digits(name) && argv0 == "Claude" && arg0 == "Claude"
}

/// Splits a Windows command line into argv tokens (double quotes group; unquoted tokens split on JS whitespace).
pub fn windows_argv(command_line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut pos = 0usize;
    while pos < command_line.len() {
        let rest = &command_line[pos..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if is_js_whitespace(ch) {
            pos += ch.len_utf8();
            continue;
        }
        if ch == '"' {
            let after_open = pos + 1;
            if let Some(rel_close) = command_line[after_open..].find('"') {
                words.push(command_line[after_open..after_open + rel_close].to_string());
                pos = after_open + rel_close + 1;
            } else {
                // Unclosed quote falls back to \S+ starting at `"`
                let rel_end = rest
                    .char_indices()
                    .find(|&(_, c)| is_js_whitespace(c))
                    .map(|(i, _)| i)
                    .unwrap_or(rest.len());
                words.push(rest[..rel_end].to_string());
                pos += rel_end;
            }
        } else {
            let rel_end = rest
                .char_indices()
                .find(|&(_, c)| is_js_whitespace(c))
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            words.push(rest[..rel_end].to_string());
            pos += rel_end;
        }
    }
    words
}

/// Returns all descendant processes of `pid` in BFS order, filtering out processes started before
/// their parent (handling Windows PID reuse).
pub fn descendant_processes(rows: &[ProcessRow], pid: i64) -> Vec<LaunchedProcess> {
    let mut found = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    seen.insert(pid);
    let started: HashMap<i64, Option<i64>> = rows.iter().map(|r| (r.pid, r.started)).collect();
    let mut level = vec![pid];
    while !level.is_empty() {
        let mut next = Vec::new();
        for row in rows {
            if !level.contains(&row.parent) || seen.contains(&row.pid) {
                continue;
            }
            let parent_started = started.get(&row.parent).copied().flatten();
            if let (Some(rs), Some(ps)) = (row.started, parent_started)
                && rs < ps
            {
                continue;
            }
            seen.insert(row.pid);
            next.push(row.pid);
            let mut argv = windows_argv(row.command_line.as_deref().unwrap_or(""));
            if let Some(ref p) = row.path
                && !p.is_empty()
            {
                if argv.is_empty() {
                    argv.push(p.clone());
                } else {
                    argv[0] = p.clone();
                }
            }
            found.push(LaunchedProcess { pid: row.pid, argv });
        }
        level = next;
    }
    found
}

/// Parses a Windows FILETIME decimal string (100ns since 1601) into Unix epoch milliseconds.
pub(crate) fn file_time_ms(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ticks: i128 = text.parse().ok()?;
    let ms = ticks / 10_000 - 11_644_473_600_000;
    i64::try_from(ms).ok()
}

/// Extracts the last `CLAUDE_CONFIG_DIR=` assignment from a `ps -E -o command=` line.
pub fn config_dir_in_ps_line(text: &str) -> Option<String> {
    const PREFIX: &str = "CLAUDE_CONFIG_DIR=";
    let mut last_match: Option<String> = None;
    let mut search_from = 0usize;

    while search_from <= text.len() {
        let Some(rel) = text[search_from..].find(PREFIX) else {
            break;
        };
        let match_start = search_from + rel;
        // Must be at start of string or immediately preceded by JS whitespace
        let valid_boundary = if match_start == 0 {
            true
        } else {
            text[..match_start]
                .chars()
                .next_back()
                .is_some_and(is_js_whitespace)
        };
        if !valid_boundary {
            search_from = match_start + 1;
            while search_from < text.len() && !text.is_char_boundary(search_from) {
                search_from += 1;
            }
            continue;
        }
        let val_start = match_start + PREFIX.len();
        // Scan forward lazily for `\s+[A-Za-z_][A-Za-z0-9_]*=` or `\s*$` without crossing JS line terminators
        let mut val_end = None;
        let iter = text[val_start..].char_indices();
        // Check each position `pos` (offset from val_start) including the end of the line
        let mut positions: Vec<usize> = Vec::new();
        for (off, ch) in iter {
            positions.push(off);
            if matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
                break;
            }
        }
        let line_limit = match text[val_start..]
            .char_indices()
            .find(|&(_, ch)| matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
        {
            Some((off, _)) => val_start + off,
            None => text.len(),
        };
        positions.push(line_limit - val_start);

        for rel_pos in positions {
            let abs_pos = val_start + rel_pos;
            let rest = &text[abs_pos..];
            if matches_next_env_or_end(rest) {
                val_end = Some(abs_pos);
                break;
            }
        }

        if let Some(end) = val_end {
            let captured = &text[val_start..end];
            last_match = Some(captured.to_string());
            search_from = end;
            if search_from == match_start {
                search_from += PREFIX.len();
            }
        } else {
            search_from = val_start;
        }
    }

    last_match.filter(|s| !s.is_empty())
}

fn matches_next_env_or_end(rest: &str) -> bool {
    // Check `\s*$`
    let mut ws_end = 0usize;
    let mut ws_count = 0usize;
    for (idx, ch) in rest.char_indices() {
        if is_js_whitespace(ch) {
            ws_end = idx + ch.len_utf8();
            ws_count += 1;
        } else {
            break;
        }
    }
    if ws_end == rest.len() {
        return true;
    }
    if ws_count == 0 {
        return false;
    }
    // Check `[A-Za-z_][A-Za-z0-9_]*=`
    let after_ws = &rest[ws_end..];
    let bytes = after_ws.as_bytes();
    if bytes.is_empty() || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return false;
    }
    for &b in &bytes[1..] {
        if b == b'=' {
            return true;
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return false;
        }
    }
    false
}

/// Parses a macOS `KERN_PROCARGS2` buffer into its environment `NAME=value` entries.
pub fn proc_args_environment(answer: &[u8]) -> Option<Vec<String>> {
    if answer.len() < 4 {
        return None;
    }
    let argc = i32::from_le_bytes([answer[0], answer[1], answer[2], answer[3]]);
    if argc < 0 {
        return None;
    }
    let argc = argc as usize;
    let mut at = answer[4..].iter().position(|&b| b == 0).map(|p| p + 4)?;
    while at < answer.len() && answer[at] == 0 {
        at += 1;
    }
    let mut words = Vec::new();
    while at < answer.len() {
        let end = answer[at..].iter().position(|&b| b == 0).map(|p| p + at)?;
        let word = String::from_utf8_lossy(&answer[at..end]).into_owned();
        at = end + 1;
        if words.len() >= argc && word.is_empty() {
            break;
        }
        words.push(word);
    }
    if words.len() < argc {
        None
    } else {
        Some(words[argc..].to_vec())
    }
}

/// Extracts process birth time in microseconds from a Darwin `kinfo_proc` leading `timeval`.
pub fn proc_start_time(answer: &[u8]) -> Option<i64> {
    if answer.len() < 16 {
        return None;
    }
    let seconds = i64::from_le_bytes([
        answer[0], answer[1], answer[2], answer[3], answer[4], answer[5], answer[6], answer[7],
    ]);
    let micros = i32::from_le_bytes([answer[8], answer[9], answer[10], answer[11]]);
    if seconds > 0 && (0..1_000_000).contains(&micros) {
        seconds
            .checked_mul(1_000_000)
            .and_then(|s| s.checked_add(i64::from(micros)))
    } else {
        None
    }
}

fn option_like(arg: &str) -> bool {
    arg.len() > 1 && arg.starts_with('-')
}

fn is_bundled_short_flags(arg: &str) -> bool {
    arg.len() >= 3
        && arg.starts_with('-')
        && arg.as_bytes()[1..].iter().all(|b| b.is_ascii_alphabetic())
}

fn only_debug_options(args: &[String], at: usize) -> bool {
    let mut index = at;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "-d"
            || arg == "--debug"
            || arg == "-d2e"
            || arg == "--debug-to-stderr"
            || arg.starts_with("--debug=")
            || arg.starts_with("--setting-sources=")
        {
            index += 1;
            continue;
        }
        if arg == "--setting-sources"
            && let Some(next) = args.get(index + 1)
            && !option_like(next)
        {
            index += 2;
            continue;
        }
        return false;
    }
    true
}

fn option_end(args: &[String], at: usize) -> usize {
    let Some(option) = args.get(at).map(String::as_str) else {
        return at;
    };
    if CLAUDE_OPTIONAL_VALUE_OPTIONS.contains(&option) {
        if let Some(next) = args.get(at + 1)
            && !option_like(next)
        {
            return at + 1;
        }
        return at;
    }
    if !CLAUDE_VALUE_OPTIONS.contains(&option) {
        return at;
    }
    let mut end = at + 1;
    if CLAUDE_LIST_OPTIONS.contains(&option) {
        while let Some(next) = args.get(end + 1) {
            if option_like(next) {
                break;
            }
            end += 1;
        }
    }
    end
}

fn first_operand(args: &[String]) -> Option<usize> {
    let mut at = 0usize;
    while at < args.len() {
        let arg = args[at].as_str();
        if arg == "--" {
            return if at + 1 < args.len() {
                Some(at + 1)
            } else {
                None
            };
        }
        if !option_like(arg) {
            return Some(at);
        }
        at = option_end(args, at) + 1;
    }
    None
}

fn option_before_verb(option: &str) -> bool {
    if CLAUDE_NOT_WITH_VERB.contains(&option)
        || option.starts_with("--routine=")
        || is_bundled_short_flags(option)
    {
        return false;
    }
    if CLAUDE_FLAGS.contains(&option) {
        return true;
    }
    let name = match option.find('=') {
        Some(idx) => &option[..idx],
        None => option,
    };
    (CLAUDE_VALUE_OPTIONS.contains(&name) && !CLAUDE_NOT_BEFORE_VERB.contains(&name))
        || CLAUDE_OPTIONAL_VALUE_OPTIONS.contains(&name)
}

/// Parses `claude attach` arguments from a process's argv.
pub fn claude_attach_args(argv: Option<&[String]>) -> Option<ClaudeAttach> {
    let argv = argv?;
    let program = argv.first()?;
    let skip = if is_node_or_bun_executable(program) {
        2
    } else {
        1
    };
    let args = argv.get(skip..).unwrap_or(&[]);
    let at = first_operand(args)?;
    if args[at] != "attach" {
        return None;
    }
    let reference = args.get(at + 1)?;
    if reference.is_empty() || reference.starts_with('-') {
        return None;
    }
    if at == 0 {
        return Some(ClaudeAttach {
            r#ref: reference.clone(),
            behind_options: false,
            by_name: only_debug_options(args, 2),
        });
    }
    if args[at - 1] == "--" || !is_job_id(reference) {
        return None;
    }
    let mut index = 0usize;
    while index < at {
        if !option_before_verb(&args[index]) {
            return None;
        }
        index = option_end(args, index) + 1;
    }
    Some(ClaudeAttach {
        r#ref: reference.clone(),
        behind_options: true,
        by_name: false,
    })
}

/// Builds the argv to resume an interactive Claude session, preserving safe launch options.
pub fn claude_resume_argv<F>(argv: &[String], session: &str, exists: F) -> Option<Vec<String>>
where
    F: Fn(&str) -> bool,
{
    let program = argv.first()?;
    if !is_session_id(session) {
        return None;
    }
    let arg1 = argv.get(1).map(String::as_str).unwrap_or("");
    let script = is_node_executable(program) && is_claude_cli_script(arg1);
    let named: Vec<String> = if script {
        argv[..2].to_vec()
    } else {
        let base_is_claude = Path::new(program)
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|b| b == "claude");
        let prog = if program == "claude" || (is_absolute_path(program) && base_is_claude) {
            program.clone()
        } else {
            "claude".to_string()
        };
        vec![prog]
    };
    let args = if script { &argv[2..] } else { &argv[1..] };
    let mut kept: Vec<String> = Vec::new();
    let mut at = 0usize;
    while at < args.len() {
        let arg = args[at].as_str();
        if arg == "--" {
            break;
        }
        if !option_like(arg) || is_bundled_short_flags(arg) {
            return None;
        }
        let eq_idx = arg.find('=');
        let name = match eq_idx {
            Some(idx) => &arg[..idx],
            None => arg,
        };
        if CLAUDE_NOT_WITH_VERB.contains(&name)
            || CLAUDE_NOT_RESUMED_EXTRA.contains(&name)
            || name == "--routine"
        {
            return None;
        }
        if CLAUDE_VALUE_OPTIONS.contains(&name)
            && eq_idx.is_none()
            && option_like(args.get(at + 1).map(String::as_str).unwrap_or(""))
        {
            return None;
        }
        let end = if eq_idx.is_some() {
            at
        } else {
            option_end(args, at)
        };
        if CLAUDE_SESSION_OPTIONS.contains(&name) {
            at = end + 1;
            continue;
        }
        let slice_end = (end + 1).min(args.len());
        let mut option: Vec<String> = args[at..slice_end].to_vec();
        if name == "--settings" || name == "--mcp-config" {
            let values: Vec<String> = if let Some(idx) = eq_idx {
                vec![arg[idx + 1..].to_string()]
            } else {
                option.get(1..).unwrap_or(&[]).to_vec()
            }
            .into_iter()
            .filter(|v| !is_absolute_path(v) || exists(v))
            .collect();
            option = if values.is_empty() {
                Vec::new()
            } else if eq_idx.is_some() {
                option
            } else {
                let mut rebuilt = Vec::with_capacity(1 + values.len());
                rebuilt.push(name.to_string());
                rebuilt.extend(values);
                rebuilt
            };
        }
        kept.extend(option);
        at = end + 1;
    }
    let mut out = named;
    out.extend(kept);
    out.push("--resume".to_string());
    out.push(session.to_ascii_lowercase());
    Some(out)
}
