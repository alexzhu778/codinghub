use std::sync::OnceLock;

use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};

/// Model and reasoning effort parsed from an agent's start screen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScreenMetadata {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

const fn nothing() -> ScreenMetadata {
    ScreenMetadata {
        model: None,
        reasoning_effort: None,
    }
}

/// Claude's model families and a version part, as its ids and display names write them.
pub const CLAUDE_FAMILY: &str = "opus|sonnet|haiku|fable|mythos";
pub const VERSION: &str = r"[1-9]\d?";
const EFFORT: &str = "none|minimal|low|medium|high|xhigh|max";

fn last_match<'a>(lines: &[&'a str], re: &Regex) -> Option<(&'a str, Captures<'a>)> {
    for &line in lines.iter().rev() {
        if let Some(caps) = re.captures(line) {
            return Some((line, caps));
        }
    }
    None
}

fn claude_screen(lines: &[&str]) -> ScreenMetadata {
    static TITLE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static NAMED_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let Some(title_re) = TITLE_RE
        .get_or_init(|| Regex::new(r"Claude Code v[0-9]").ok())
        .as_ref()
    else {
        return nothing();
    };
    let Some((title_line, _)) = last_match(lines, title_re) else {
        return nothing();
    };
    let Some(first_index) = lines.iter().position(|&l| l == title_line) else {
        return nothing();
    };
    let next_line = lines.get(first_index + 1).copied().unwrap_or("");
    let Some(named_re) = NAMED_RE
        .get_or_init(|| {
            Regex::new(&format!(
                r"(?:^|\s)(?i:({CLAUDE_FAMILY})) ([1-9][0-9]?)(?:\.(0|[1-9][0-9]?))? · "
            ))
            .ok()
        })
        .as_ref()
    else {
        return nothing();
    };
    let Some(caps) = named_re.captures(next_line) else {
        return nothing();
    };
    let Some(family) = caps.get(1).map(|m| m.as_str().to_lowercase()) else {
        return nothing();
    };
    let Some(major) = caps.get(2).map(|m| m.as_str()) else {
        return nothing();
    };
    let model = match caps.get(3).map(|m| m.as_str()) {
        Some(minor) => format!("claude-{family}-{major}-{minor}"),
        None => format!("claude-{family}-{major}"),
    };
    ScreenMetadata {
        model: Some(model),
        reasoning_effort: None,
    }
}

fn codex_prompt_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*[›»](?:\s|$)").ok())
        .as_ref()
}

fn codex_cell_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*[•⚠■]").ok()).as_ref()
}

struct CodexLayout<'a> {
    header: usize,
    visible: &'a [&'a str],
    end: usize,
    model: String,
    effort: String,
}

fn codex_layout<'a>(lines: &'a [&'a str]) -> Option<CodexLayout<'a>> {
    static HEADER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FOOTER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SHORTCUTS_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let header_re = HEADER_RE
        .get_or_init(|| {
            Regex::new(r"^[\s\u{2502}|]*>_ OpenAI Codex \(v[0-9][^)]*\)[\s\u{2502}|]*$").ok()
        })
        .as_ref()?;
    let footer_re = FOOTER_RE
        .get_or_init(|| {
            Regex::new(&format!(
                r"^\s*([^\s·]+) ({EFFORT}|ultra)(?: [A-Za-z0-9_]+)? · "
            ))
            .ok()
        })
        .as_ref()?;
    let shortcuts_re = SHORTCUTS_RE
        .get_or_init(|| Regex::new(r"^\s*[←?][^\r\n]*(?:for agents|shortcuts)").ok())
        .as_ref()?;
    let prompt_re = codex_prompt_re()?;

    let header = lines.iter().rposition(|line| header_re.is_match(line))?;
    let visible = &lines[header + 1..];
    let end = visible.iter().rposition(|line| !line.trim().is_empty())?;
    if end < 1 || !shortcuts_re.is_match(visible[end]) {
        return None;
    }
    let caps = footer_re.captures(visible[end - 1])?;
    if !visible[..end - 1]
        .iter()
        .any(|line| prompt_re.is_match(line))
    {
        return None;
    }
    let model = caps.get(1)?.as_str().to_string();
    let effort = caps.get(2)?.as_str().to_string();
    Some(CodexLayout {
        header,
        visible,
        end,
        model,
        effort,
    })
}

fn codex_screen(lines: &[&str]) -> ScreenMetadata {
    let Some(layout) = codex_layout(lines) else {
        return nothing();
    };
    let model = if layout.model.starts_with("GPT-") {
        layout.model.to_lowercase()
    } else {
        layout.model
    };
    ScreenMetadata {
        model: Some(model),
        reasoning_effort: Some(layout.effort),
    }
}

/// Whether a Codex screen is its start screen with nothing said in it yet.
pub fn codex_start_screen_unused(screen: &str) -> bool {
    let all: Vec<&str> = screen.split('\n').collect();
    let Some(layout) = codex_layout(&all) else {
        return false;
    };
    let (Some(prompt_re), Some(cell_re)) = (codex_prompt_re(), codex_cell_re()) else {
        return false;
    };
    if all[..layout.header]
        .iter()
        .any(|line| prompt_re.is_match(line) || cell_re.is_match(line))
    {
        return false;
    }
    let lines = &layout.visible[..layout.end - 1];
    let Some(composer) = lines.iter().position(|line| prompt_re.is_match(line)) else {
        return false;
    };
    !lines[..composer].iter().any(|line| cell_re.is_match(line))
        && !lines[composer + 1..]
            .iter()
            .any(|line| prompt_re.is_match(line) || cell_re.is_match(line))
}

/// Whether an Agy screen is its start screen with nothing said in it yet.
pub fn agy_start_screen_unused(screen: &str) -> bool {
    static HEADER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static RULE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PROMPT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CELL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FOOTER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CONT_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let (
        Some(header_re),
        Some(rule_re),
        Some(prompt_re),
        Some(cell_re),
        Some(footer_re),
        Some(cont_re),
    ) = (
        HEADER_RE
            .get_or_init(|| Regex::new(r"^(?:\s*[▄▀]+)*\s*Antigravity CLI [0-9][0-9.]*\s*$").ok())
            .as_ref(),
        RULE_RE
            .get_or_init(|| Regex::new(r"^\s*─{10,}\s*$").ok())
            .as_ref(),
        PROMPT_RE
            .get_or_init(|| Regex::new(r"^\s*>(?:\s|$)").ok())
            .as_ref(),
        CELL_RE
            .get_or_init(|| Regex::new(r"^\s*[✦●•■](?:\s|$)").ok())
            .as_ref(),
        FOOTER_RE
            .get_or_init(|| Regex::new(r"^\s*\? for shortcuts(?:\s|$)").ok())
            .as_ref(),
        CONT_RE
            .get_or_init(|| Regex::new(r"^\s{2,}\S").ok())
            .as_ref(),
    )
    else {
        return false;
    };

    let all: Vec<&str> = screen.split('\n').collect();
    let Some(header) = all.iter().rposition(|line| header_re.is_match(line)) else {
        return false;
    };
    if all[..header]
        .iter()
        .any(|line| rule_re.is_match(line) || prompt_re.is_match(line) || cell_re.is_match(line))
    {
        return false;
    }
    let visible = &all[header + 1..];
    let Some(end) = visible.iter().rposition(|line| !line.trim().is_empty()) else {
        return false;
    };
    if end < 3 || !footer_re.is_match(visible[end]) {
        return false;
    }
    let Some(lower) = visible[..end]
        .iter()
        .rposition(|line| !line.trim().is_empty())
    else {
        return false;
    };
    if lower < 2 || !rule_re.is_match(visible[lower]) {
        return false;
    }
    let Some(upper) = visible[..lower]
        .iter()
        .rposition(|line| rule_re.is_match(line))
    else {
        return false;
    };
    if visible[..upper]
        .iter()
        .any(|line| rule_re.is_match(line) || prompt_re.is_match(line) || cell_re.is_match(line))
    {
        return false;
    }
    let box_lines: Vec<&str> = visible[upper + 1..lower]
        .iter()
        .copied()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let Some((&first, rest)) = box_lines.split_first() else {
        return false;
    };
    prompt_re.is_match(first) && rest.iter().all(|line| cont_re.is_match(line))
}

const OPENCODE_OPEN: [&str; 3] = [
    "█▀▀█ █▀▀█ █▀▀█ █▀▀▄",
    "█  █ █  █ █▀▀▀ █  █",
    "▀▀▀▀ █▀▀▀ ▀▀▀▀ ▀▀▀▀",
];
const OPENCODE_CODE: [&str; 3] = [
    "█▀▀▀ █▀▀█ █▀▀█ █▀▀█",
    "█    █  █ █  █ █▀▀▀",
    "▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀",
];
const OPENCODE_LOGO: [&str; 3] = [
    "█▀▀█ █▀▀█ █▀▀█ █▀▀▄ █▀▀▀ █▀▀█ █▀▀█ █▀▀█",
    "█  █ █  █ █▀▀▀ █  █ █    █  █ █  █ █▀▀▀",
    "▀▀▀▀ █▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀",
];
const OPENCODE_DOT: &str = "▄";

/// Whether an OpenCode screen is its home screen, which shows no session.
pub fn opencode_start_screen_unused(screen: &str) -> bool {
    static FRAME_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BOTTOM_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let (Some(frame_re), Some(bottom_re)) = (
        FRAME_RE
            .get_or_init(|| Regex::new(r"[┃╹│┌┐└┘╭╮╰╯]").ok())
            .as_ref(),
        BOTTOM_RE.get_or_init(|| Regex::new(r"^╹▀+$").ok()).as_ref(),
    ) else {
        return false;
    };

    let lines: Vec<&str> = screen.split('\n').map(str::trim).collect();
    let Some(top) = lines
        .iter()
        .position(|&line| !line.is_empty() && line != OPENCODE_DOT)
    else {
        return false;
    };
    let drawn = |at: usize, logo: &[&str]| {
        logo.iter()
            .enumerate()
            .all(|(i, &row)| lines.get(at + i).copied() == Some(row))
    };
    let below = if drawn(top, &OPENCODE_LOGO) {
        top + OPENCODE_LOGO.len()
    } else if drawn(top, &OPENCODE_OPEN)
        && lines.get(top + 3).copied() == Some(OPENCODE_DOT)
        && drawn(top + 4, &OPENCODE_CODE)
    {
        top + 7
    } else {
        return false;
    };

    let Some(offset) = lines
        .get(below..)
        .and_then(|tail| tail.iter().position(|line| frame_re.is_match(line)))
    else {
        return false;
    };
    let composer = below + offset;
    if !lines
        .get(composer)
        .is_some_and(|line| line.starts_with('┃'))
    {
        return false;
    }
    let mut end = composer;
    while lines.get(end).is_some_and(|line| line.starts_with('┃')) {
        end += 1;
    }
    let bottom_line = lines.get(end).copied().unwrap_or("");
    bottom_re.is_match(bottom_line)
        && !lines
            .get(end + 1..)
            .unwrap_or(&[])
            .iter()
            .any(|line| frame_re.is_match(line))
}

/// Regex pattern matching the background tasks suffix Agy 1.5.24 appends to its status row.
pub const AGY_TASKS_SUFFIX_PATTERN: &str = r" · [0-9]+ tasks?\(s\) · /tasks\s*$";

fn agy_screen(lines: &[&str]) -> ScreenMetadata {
    static EFFORT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TASKS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static HINTED_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ALIGNED_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static WS_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let (Some(effort_re), Some(tasks_re), Some(hinted_re), Some(aligned_re), Some(ws_re)) = (
        EFFORT_RE
            .get_or_init(|| Regex::new(&format!(r"^(?:{EFFORT}|extra-low)$")).ok())
            .as_ref(),
        TASKS_RE
            .get_or_init(|| Regex::new(AGY_TASKS_SUFFIX_PATTERN).ok())
            .as_ref(),
        HINTED_RE
            .get_or_init(|| {
                Regex::new(r"^\s*(?:\? for shortcuts|esc to cancel)\s{2,}(\S(?:[^\r\n]*\S)?)\s*$")
                    .ok()
            })
            .as_ref(),
        ALIGNED_RE
            .get_or_init(|| Regex::new(r"^\s{2,}(\S(?:[^\r\n]*\S)?)\s*$").ok())
            .as_ref(),
        WS_RE.get_or_init(|| Regex::new(r"\s").ok()).as_ref(),
    ) else {
        return nothing();
    };

    let Some(end) = lines.iter().rposition(|line| !line.trim().is_empty()) else {
        return nothing();
    };
    let row = tasks_re.replace(lines[end], "");
    let aligned = hinted_re
        .captures(&row)
        .or_else(|| aligned_re.captures(&row));
    let Some(captured) = aligned.and_then(|c| c.get(1).map(|m| m.as_str())) else {
        return nothing();
    };
    let parts: Vec<&str> = captured.split(" · ").collect();
    if parts.len() < 2 || parts.len() > 3 {
        return nothing();
    }
    let Some(&effort) = parts.last() else {
        return nothing();
    };
    if !effort_re.is_match(effort) {
        return nothing();
    }
    if parts.len() == 3 && ws_re.is_match(parts[0]) {
        return nothing();
    }
    let model = if parts.len() == 3 { parts[1] } else { parts[0] };
    if model.is_empty() || model != model.trim() {
        return nothing();
    }
    ScreenMetadata {
        model: Some(model.to_string()),
        reasoning_effort: Some(effort.to_string()),
    }
}

fn pi_screen(lines: &[&str]) -> ScreenMetadata {
    static STATS_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let Some(stats_re) = STATS_RE
        .get_or_init(|| {
            Regex::new(&format!(
                r"(?:[0-9]+(?:\.[0-9])?%|\?)/[0-9]+(?:\.[0-9])?[kM]?(?: \(auto\))?(?: • xp)? {{3,}}(?:\([^()\s]+\) )?(\S+)(?: • (?:thinking (off)|({EFFORT})))?(?: → \S+(?: • \S+)?)?\s*$"
            ))
            .ok()
        })
        .as_ref()
    else {
        return nothing();
    };

    let Some((_, caps)) = last_match(lines, stats_re) else {
        return nothing();
    };
    let Some(model) = caps.get(1).map(|m| m.as_str()) else {
        return nothing();
    };
    if model == "no-model" {
        return nothing();
    }
    let reasoning_effort = caps
        .get(2)
        .or_else(|| caps.get(3))
        .map(|m| m.as_str().to_string());
    ScreenMetadata {
        model: Some(model.to_string()),
        reasoning_effort,
    }
}

/// Whether `source` has a known start-screen parser.
pub fn reads_start_screen(source: &str) -> bool {
    matches!(
        source,
        "agy-transcript"
            | "claude-transcript"
            | "codex-transcript"
            | "pi-transcript"
    )
}

/// Extracts model and reasoning effort from an agent's start screen for `source`.
pub fn start_screen_metadata(source: &str, screen: &str) -> ScreenMetadata {
    let lines: Vec<&str> = screen.split('\n').collect();
    match source {
        "agy-transcript" => agy_screen(&lines),
        "claude-transcript" => claude_screen(&lines),
        "codex-transcript" => codex_screen(&lines),
        "pi-transcript" => pi_screen(&lines),
        _ => nothing(),
    }
}
