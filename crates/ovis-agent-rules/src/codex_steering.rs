use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const STEERING_HINT: &str =
    "Messages to be submitted after next tool call (press esc to interrupt and send immediately)";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexSteeringContext {
    pub agent: Option<String>,
    pub working: bool,
    pub screen: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteeringOutcome {
    Unconfirmed,
    Queued,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SteeringError<E> {
    #[error("Immediate delivery was not confirmed. Check the terminal before sending again.")]
    Unconfirmed,
    #[error(transparent)]
    Io(#[from] E),
}

pub trait SteeringIo {
    type Error;

    fn read(&mut self) -> Result<CodexSteeringContext, Self::Error>;
    /// Presses `key`. Implementations can check `self.now() < deadline` before committing the key.
    fn press(&mut self, key: &str, deadline: u64) -> Result<(), Self::Error>;
    fn restarting(&mut self);
    fn now(&mut self) -> u64;
    fn wait(&mut self, ms: u64);
}

fn vt_control_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    // Matches Node.js / Bun `util.stripVTControlCharacters` regex exactly.
    RE.get_or_init(|| {
        Regex::new(
            r"[\u{001B}\u{009B}][\[\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z0-9/#&.:=?%@~_]+)*|[a-zA-Z0-9]+(?:;[-a-zA-Z0-9/#&.:=?%@~_]*)*)?(?:\u{0007}|\u{001B}\\|[\u{009C}]))|(?:(?:[0-9]{1,4}(?:;[0-9]{0,4})*)?[0-9A-PR-TZcf-nq-uy=><~]))",
        )
        .ok()
    })
    .as_ref()
}

/// Pure-Rust equivalent of Node/Bun `node:util` `stripVTControlCharacters`.
pub fn strip_vt_control_characters(input: &str) -> String {
    match vt_control_regex() {
        Some(re) => re.replace_all(input, "").into_owned(),
        None => input.to_string(),
    }
}

fn is_js_ws(c: char) -> bool {
    c.is_whitespace() && c != '\u{0085}'
}

fn compact(text: &str) -> String {
    text.chars().filter(|&c| !is_js_ws(c)).collect()
}

fn last_line<T, F>(lines: &[T], matches: F) -> Option<usize>
where
    F: Fn(&T) -> bool,
{
    lines.iter().rposition(matches)
}

fn empty_composer_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[›»](?:\s+Ask Codex to do anything)?$").ok())
        .as_ref()
}

fn before_enter_composer_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[›»](?:\s|$)").ok())
        .as_ref()
}

fn working_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^[•◦]\s*(?:Working|Reconnecting(?:\.{3}|…)?(?: waiting for network)?)\s*\((?:[0-9]+[hms]\s*)+•\s*esc to interrupt\)$",
        )
        .ok()
    })
    .as_ref()
}

fn model_row_pattern() -> &'static str {
    r"^\S+(?:[ \t]+\S+){0,3}[ \t]+(?:default|minimal|none|low|medium|high|xhigh|max|ultra)(?:[ \t]+[Ff]ast)?[ \t]*·"
}

fn footer_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        let pat = format!(
            r"{}|^(?:[0-9]+% context left\b|⚠\s*[0-9]+\s*warnings?\b|(?:←[^·]*·\s*)?\?\s*for shortcuts\b|[/\\]|[A-Za-z]:\\)",
            model_row_pattern()
        );
        Regex::new(&pat).ok()
    })
    .as_ref()
}

fn trailing_box_border_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s*│\s*$").ok()).as_ref()
}

fn is_entry_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^↳\s*\S").ok()).as_ref()
}

fn bullet_prefix_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[•◦]\s*").ok()).as_ref()
}

fn agy_composer_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^>(?:\s|$)").ok()).as_ref()
}

fn agy_rule_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^─+$").ok()).as_ref()
}

fn agy_entry_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^▸\s*(.*?)\s*\(alt\+m to send immediately\)$").ok())
        .as_ref()
}

struct ScreenRow {
    indent: usize,
    text: String,
}

/// Checks whether a native Codex pending-steering panel is visible in `screen` whose last entry
/// matches `text`.
pub fn codex_steering_pending(screen: &str, text: &str, before_enter: bool) -> bool {
    let Some(border_re) = trailing_box_border_regex() else {
        return false;
    };
    let Some(composer_re) = (if before_enter {
        before_enter_composer_regex()
    } else {
        empty_composer_regex()
    }) else {
        return false;
    };
    let Some(footer_re) = footer_regex() else {
        return false;
    };
    let Some(working_re) = working_regex() else {
        return false;
    };
    let Some(entry_re) = is_entry_regex() else {
        return false;
    };
    let Some(bullet_re) = bullet_prefix_regex() else {
        return false;
    };

    let stripped = strip_vt_control_characters(screen);
    let rows: Vec<ScreenRow> = stripped
        .split('\n')
        .map(|raw| raw.strip_suffix('\r').unwrap_or(raw))
        .filter_map(|raw| {
            let without_left = raw.strip_prefix('│').unwrap_or(raw);
            let without_right = border_re.replace(without_left, "");
            let line = without_right.trim_end();
            let trimmed_start = line.trim_start();
            let indent = line.encode_utf16().count() - trimmed_start.encode_utf16().count();
            let trimmed = line.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(ScreenRow {
                    indent,
                    text: trimmed.to_string(),
                })
            }
        })
        .collect();

    let Some(composer) = last_line(&rows, |row| composer_re.is_match(&row.text)) else {
        return false;
    };
    let footer = &rows[composer + 1..];
    if footer.len() > 4 || footer.iter().any(|row| !footer_re.is_match(&row.text)) {
        return false;
    }
    let Some(status) = last_line(&rows[..composer], |row| working_re.is_match(&row.text)) else {
        return false;
    };
    let panel = &rows[status + 1..composer];
    let Some(first) = panel.iter().position(|row| entry_re.is_match(&row.text)) else {
        return false;
    };
    if first < 1 {
        return false;
    }

    let header_joined: String = panel[..first].iter().map(|r| r.text.as_str()).collect();
    let header_no_bullet = bullet_re.replace(&header_joined, "");
    if compact(&header_no_bullet) != compact(STEERING_HINT) {
        return false;
    }

    let next_section = panel
        .iter()
        .enumerate()
        .skip(first + 1)
        .find(|(_, row)| row.text.starts_with('•') || row.text.starts_with('◦'))
        .map(|(idx, _)| idx);
    let section = &panel[first..next_section.unwrap_or(panel.len())];
    let indent = section[0].indent;
    let Some(last_entry_idx) = last_line(section, |row| {
        row.indent == indent && entry_re.is_match(&row.text)
    }) else {
        return false;
    };
    let entry = &section[last_entry_idx..];
    let cut = entry.len() > 1 && entry.last().is_some_and(|row| row.text == "…");
    let content_rows = if cut {
        &entry[..entry.len() - 1]
    } else {
        entry
    };
    let joined_entry: String = content_rows.iter().map(|r| r.text.as_str()).collect();
    let without_arrow = joined_entry.strip_prefix('↳').unwrap_or(&joined_entry);
    let shown = compact(without_arrow);
    let sent = compact(text);
    if sent.is_empty() || shown.is_empty() {
        return false;
    }
    if cut {
        sent.starts_with(&shown)
    } else {
        shown == sent
    }
}

/// Checks whether an agy queued-message row for `text` is visible right above an empty input box.
pub fn agy_steering_pending(screen: &str, text: &str) -> bool {
    let Some(composer_re) = agy_composer_regex() else {
        return false;
    };
    let Some(rule_re) = agy_rule_regex() else {
        return false;
    };
    let Some(entry_re) = agy_entry_regex() else {
        return false;
    };

    let stripped = strip_vt_control_characters(screen);
    let lines: Vec<&str> = stripped
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).trim())
        .filter(|line| !line.is_empty())
        .collect();

    let Some(composer) = last_line(&lines, |line| composer_re.is_match(line)) else {
        return false;
    };
    if composer < 2 {
        return false;
    }
    let empty = lines[composer] == ">"
        && lines
            .get(composer + 1)
            .is_some_and(|next| rule_re.is_match(next));
    if !empty || !rule_re.is_match(lines[composer - 1]) {
        return false;
    }
    let Some(caps) = entry_re.captures(lines[composer - 2]) else {
        return false;
    };
    let shown = compact(caps.get(1).map_or("", |m| m.as_str()));
    let sent = compact(text);
    if sent.is_empty() {
        return false;
    }
    if shown == sent {
        return true;
    }
    let cut_prefix = shown
        .strip_suffix("...")
        .or_else(|| shown.strip_suffix('…'));
    matches!(cut_prefix, Some(prefix) if !prefix.is_empty() && sent.starts_with(prefix))
}

struct SendNowSpec {
    key: &'static str,
    restart: bool,
    pending: fn(&str, &str) -> bool,
}

fn codex_pending_default(screen: &str, text: &str) -> bool {
    codex_steering_pending(screen, text, false)
}

fn send_now_for(agent: Option<&str>) -> Option<SendNowSpec> {
    match agent? {
        "codex" => Some(SendNowSpec {
            key: "Escape",
            restart: true,
            pending: codex_pending_default,
        }),
        "agy" => Some(SendNowSpec {
            key: "alt+m",
            restart: false,
            pending: agy_steering_pending,
        }),
        _ => None,
    }
}

/// Pure state-machine port of `interruptCodexSteering`.
pub fn interrupt_codex_steering<Io: SteeringIo>(
    explicit: bool,
    text: &str,
    submitted: &CodexSteeringContext,
    io: &mut Io,
) -> Result<Option<SteeringOutcome>, SteeringError<Io::Error>> {
    let agent = submitted.agent.as_deref();
    let Some(steer) = send_now_for(agent) else {
        return Ok(None);
    };
    if !explicit {
        return Ok(None);
    }
    if !submitted.working {
        if !steer.restart {
            return Ok(None);
        }
        let current = io.read().map_err(SteeringError::Io)?;
        if current.agent.as_deref() != agent {
            return Err(SteeringError::Unconfirmed);
        }
        return Ok(if current.working {
            Some(SteeringOutcome::Unconfirmed)
        } else {
            None
        });
    }
    let deadline = io.now().saturating_add(1500);
    if agent == Some("codex") && codex_steering_pending(&submitted.screen, text, true) {
        return Err(SteeringError::Unconfirmed);
    }
    while io.now() < deadline {
        let current = io.read().map_err(SteeringError::Io)?;
        if current.agent.as_deref() != agent {
            return Err(SteeringError::Unconfirmed);
        }
        if io.now() >= deadline {
            break;
        }
        if !current.working {
            return Ok(if steer.restart {
                Some(SteeringOutcome::Unconfirmed)
            } else {
                None
            });
        }
        if (steer.pending)(&current.screen, text) {
            if steer.restart {
                io.restarting();
            }
            io.press(steer.key, deadline).map_err(SteeringError::Io)?;
            return Ok(if steer.restart {
                Some(SteeringOutcome::Unconfirmed)
            } else {
                None
            });
        }
        let remaining = deadline.saturating_sub(io.now());
        io.wait(remaining.min(50));
    }
    if !steer.restart {
        return Ok(Some(SteeringOutcome::Queued));
    }
    Err(SteeringError::Unconfirmed)
}
