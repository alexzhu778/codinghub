use std::sync::OnceLock;

use regex::Regex;

use crate::agy::{agy_approval_hint_re, agy_ask_hint_re, parse_agy_trust};
use crate::core_compat::claude::{
    claude_ask_hint_re, claude_confirm_hint_re, claude_effort_hint_re, claude_model_list_waits,
    without_claude_side_panel, without_claude_tasks, without_claude_tasks_with,
};
use crate::core_compat::codex::{
    codex_ask_hint_re, codex_async_ask_hint_re, codex_continue_hint_re,
};
use crate::core_compat::shared::{
    DialogReader, DialogReaderKind, PI_MODEL_HINT_PATTERN, ParsedPrompt, ReaderContext,
    cached_regex, clean_line, find_last_index, is_divider, prompt_line_re, strip_ansi,
};
use crate::opencode::opencode_v1_question_active;
use crate::registry::{is_pi_questionnaire_screen, readers_for, readers_for_in};

// ---------------------------------------------------------------------------
// Lightweight self-contained hint matchers for `omp` and `pi` (among the 9 engines)
// ---------------------------------------------------------------------------

fn omp_status_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏] \S+|π) · ")
}

fn omp_panel_bottom_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^╰─+╯$")
}

fn omp_single_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)(?:enter|⏎|\u{f0311})\s+select.*↑/↓\s*move.*(?:esc|⎋|\u{f12b7})\s*cancel",
    )
}

fn omp_single_clipped_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)(?:enter|\u{f0311}) select.*n note.*↑/↓ move.*(?:(?:tab|\u{f0312})/←/→|(?:esc|\u{f12b7})(?: c(?:a(?:n(?:c(?:e(?:l)?)?)?)?)?)?)(?:…|\.{3})$",
    )
}

fn omp_clipped_single_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)(?:enter|⏎|\u{f0311})\s+select.*\bn\s+note.*↑/↓\s*move.*(?:tab|⇥|\u{f0312}).*\b(?:question…?|(?:q|qu|que|ques|quest|questi|questio)…)(?:\s|$)",
    )
}

fn omp_multi_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)(?:space/enter toggle|(?:space|␠|␣|\u{f1050})\s+toggle.*(?:enter|⏎|\u{f0311})\s+(?:submit|next)).*↑/↓\s*move.*(?:esc|⎋|\u{f12b7})\s*cancel",
    )
}

fn omp_multi_clipped_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)(?:space|␠|␣|\u{f1050})\s+toggle.*(?:enter|⏎|\u{f0311})\s+(?:submit|next).*↑/↓\s*move.*(?:esc|⎋|\u{f12b7})(?:\s+c(?:a(?:n(?:c(?:e(?:l)?)?)?)?)?)?(?:…|\.{3})(?:\s|$)",
    )
}

fn omp_review_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)(?:enter|⏎|\u{f0311})\s+submit.*↑/↓\s*scroll.*(?:esc|⎋|\u{f12b7})\s*cancel",
    )
}

fn omp_approval_fallback_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^(?:[›>❯•]\s*)?(?:Approve|Deny)$|esc.*cancel")
}

fn omp_approval_panel_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^(?:(\S+) choose · (\S.*?) select · )?(\S.*?) approve · (\S.*?) deny(?: · \S.*? (?:details|less))?( · \S.*? scroll)?( · type to deny and steer)?$",
    )
}

fn claude_submit_tail_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^(?:[›>❯]\s*)?\d+\.\s+Cancel$")
}

fn codex_approval_tail_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)press enter to confirm|esc to cancel|enter continue\s*·\s*esc (?:back|quit)$|^(?:[›>❯]\s*)?\d+\.\s+(?:No|Reject|Cancel|Deny)\b",
    )
}

fn claude_approval_tail_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)esc to cancel.*(?:tab|ctrl\+e)|(?:tab|ctrl\+e).*esc to cancel|ctrl\+e to explain|^esc to cancel(?:\s*·\s*ctrl\+x ctrl\+k twice to stop background agents)?$|^(?:❯\s*)?\d+\.\s+No, and tell Claude what to do differently \(esc\)$",
    )
}

fn claude_goal_tail_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)esc to dismiss$")
}

fn codex_model_tail_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)(?:^|\s)enter select\s*·\s*esc back$|(?:^|\s)enter (?:default|apply)\s*·\s*s session\s*·\s*esc back$",
    )
}

fn claude_plan_tail_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)ctrl\+g to edit|shift\+tab to approve with this feedback",
    )
}

fn claude_plan_start_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^ctrl\+g to edit\b")
}

fn claude_plan_footer_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?is)^ctrl\+g to edit in [^·]+?[ \n]·[ \n](.+)$")
}

const PI_MENU_HINT_AT_END_PATTERN: &str =
    r"(?i)↑↓ navigate\s+enter select\s+esc(?:ape)?/ctrl\+c cancel$";
const PI_INPUT_HINT_AT_END_PATTERN: &str = r"(?i)enter submit\s+esc(?:ape)?/ctrl\+c cancel$";
const PI_THINKING_HINT_LINES: usize = 6;
const PI_FOOTER_LINES: usize = 2;

fn pi_menu_hint_at_end_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, PI_MENU_HINT_AT_END_PATTERN)
}

fn pi_input_hint_at_end_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, PI_INPUT_HINT_AT_END_PATTERN)
}

fn pi_model_hint_at_end_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let pat = format!("{PI_MODEL_HINT_PATTERN}$");
    cached_regex(&RE, &pat)
}

fn pi_stats_line_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^(?:↑[\d.]+[kKmMbB]? ↓[\d.]+[kKmMbB]?|(?:\$\d+\.\d{3}(?: \(sub\))? )?(?:\d+(?:\.\d+)?%|\?)/[\d.]+[kKmMbB]?)(?:\s|\.\.\.|$)",
    )
}

fn pi_folder_line_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:~(?:[\\/]|\s|$)|/|[A-Za-z]:[\\/])")
}

fn without_omp_status_row(visible: Vec<String>, clean_lines: &[String]) -> Vec<String> {
    let Some(end) = find_last_index(clean_lines, |line, _| !line.is_empty()) else {
        return visible;
    };
    let border_opt = if end >= 1 && clean_lines[end - 1].is_empty() {
        end.checked_sub(2)
    } else {
        end.checked_sub(1)
    };
    let Some(border) = border_opt else {
        return visible;
    };
    if border < 1 {
        return visible;
    }
    let prev_visible = visible.len().checked_sub(2).and_then(|i| visible.get(i));
    if !omp_status_row_re().is_some_and(|re| re.is_match(&clean_lines[end]))
        || !omp_panel_bottom_re().is_some_and(|re| re.is_match(&clean_lines[border]))
        || prev_visible != Some(&clean_lines[border - 1])
    {
        return visible;
    }
    let mut out = visible;
    out.pop();
    out
}

fn claude_plan_footer_ends(shown: &[String]) -> bool {
    let Some(start_re) = claude_plan_start_re() else {
        return false;
    };
    let Some(footer_re) = claude_plan_footer_re() else {
        return false;
    };
    let Some(at) = find_last_index(shown, |line, _| start_re.is_match(line)) else {
        return false;
    };
    let joined_lines = shown[at..].join("\n");
    let Some(path) = footer_re
        .captures(&joined_lines)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
    else {
        return false;
    };
    let joined = path.replace('\n', "");
    joined.find(".md") == joined.len().checked_sub(3)
}

fn pi_footer_lines(shown: &[String]) -> usize {
    if cfg!(windows) {
        return PI_FOOTER_LINES;
    }
    let status = shown.last().map(String::as_str).unwrap_or("");
    let prev2 = shown
        .len()
        .checked_sub(2)
        .and_then(|i| shown.get(i))
        .map(String::as_str)
        .unwrap_or("");
    let prev3 = shown
        .len()
        .checked_sub(3)
        .and_then(|i| shown.get(i))
        .map(String::as_str)
        .unwrap_or("");
    let footer = pi_folder_line_re().is_some_and(|re| re.is_match(prev3))
        && pi_stats_line_re().is_some_and(|re| re.is_match(prev2));
    if footer && !prompt_line_re().is_some_and(|re| re.is_match(status)) {
        PI_FOOTER_LINES + 1
    } else {
        PI_FOOTER_LINES
    }
}

fn hint_at_end(shown: &[String], at_end: &Regex, footer_lines: usize, span: usize) -> bool {
    if shown.is_empty() {
        return false;
    }
    let last_idx = shown.len() - 1;
    let min_end = last_idx.saturating_sub(footer_lines);
    for end in (min_end..=last_idx).rev() {
        for size in 1..=span {
            if size > end + 1 {
                break;
            }
            let from = end + 1 - size;
            if at_end.is_match(&shown[from..=end].join(" ")) {
                return true;
            }
        }
    }
    false
}

fn ends_with_hint(shown: &[String], re: &Regex) -> bool {
    [1usize, 2, 3].into_iter().any(|span| {
        let start = shown.len().saturating_sub(span);
        let full = shown[start..].join(" ");
        if !re.is_match(&full) {
            return false;
        }
        if span == 1 {
            return true;
        }
        let end_prev = shown.len().saturating_sub(1);
        let prev = if start <= end_prev {
            shown[start..end_prev].join(" ")
        } else {
            String::new()
        };
        !re.is_match(&prev)
    })
}

/// Checks whether a parsed prompt's tail/hint is still active at the bottom of `screen`.
/// Pruned to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).
pub fn prompt_tail_is_active(prompt: &ParsedPrompt, screen: &str) -> bool {
    let stripped = strip_ansi(screen);
    let clean_lines: Vec<String> = stripped
        .split('\n')
        .map(|l| clean_line(l.strip_suffix('\r').unwrap_or(l)))
        .collect();
    let visible: Vec<String> = clean_lines
        .iter()
        .filter(|line| !line.is_empty() && !is_divider(line))
        .cloned()
        .collect();

    let shown = if prompt.responder == "claude-submit" {
        without_claude_tasks_with(visible, |lines, end| {
            let prev = end
                .checked_sub(1)
                .and_then(|i| lines.get(i))
                .map(String::as_str)
                .unwrap_or("");
            claude_submit_tail_re().is_some_and(|re| re.is_match(prev))
        })
    } else if prompt.responder.starts_with("claude-") {
        without_claude_tasks(visible)
    } else if prompt.responder == "omp-question" || prompt.responder == "omp-submit" {
        without_omp_status_row(visible, &clean_lines)
    } else {
        visible
    };

    let last = shown.last().map(String::as_str).unwrap_or("");
    let responder = prompt.responder.as_str();

    if responder.starts_with("pi-questionnaire-") {
        return true;
    }
    if responder == "pi-ask-question" || responder == "pi-ask-submit" {
        return true;
    }
    if responder == "omp-question" {
        return omp_single_hint_re().is_some_and(|re| ends_with_hint(&shown, re))
            || omp_clipped_single_hint_re().is_some_and(|re| ends_with_hint(&shown, re))
            || omp_single_clipped_hint_re().is_some_and(|re| ends_with_hint(&shown, re))
            || omp_multi_hint_re().is_some_and(|re| ends_with_hint(&shown, re))
            || omp_multi_clipped_hint_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "omp-submit" {
        return omp_review_hint_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "omp-form" || responder == "omp-handoff" || responder == "omp-model" {
        return true;
    }
    if responder == "omp-approval" {
        return omp_approval_panel_hint_re().is_some_and(|re| shown.iter().any(|l| re.is_match(l)))
            || omp_approval_fallback_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "agy-question" {
        let Some(re) = agy_ask_hint_re() else {
            return false;
        };
        let tail_start = shown.len().saturating_sub(6);
        let tail = &shown[tail_start..];
        return (0..tail.len()).any(|at| {
            let end = (at + 3).min(tail.len());
            re.is_match(&tail[at..end].join(" "))
        });
    }
    if responder == "agy-approval" {
        let Some(re) = agy_approval_hint_re() else {
            return false;
        };
        let tail_start = shown.len().saturating_sub(6);
        let tail = &shown[tail_start..];
        return (0..tail.len()).any(|at| {
            let end = (at + 3).min(tail.len());
            re.is_match(&tail[at..end].join(" "))
        });
    }
    if responder == "agy-trust" {
        return parse_agy_trust(screen).is_some();
    }
    if responder == "codex-menu" {
        return codex_continue_hint_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "codex-question" {
        return codex_ask_hint_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "codex-async-question" {
        let Some(re) = codex_async_ask_hint_re() else {
            return false;
        };
        let tail_start = clean_lines.len().saturating_sub(4);
        return clean_lines[tail_start..]
            .iter()
            .any(|line| re.is_match(line))
            || ends_with_hint(&shown, re);
    }
    if responder == "claude-question" {
        return claude_ask_hint_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "claude-submit" {
        return claude_submit_tail_re().is_some_and(|re| re.is_match(last));
    }
    if responder == "codex-approval" {
        return codex_approval_tail_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "claude-approval" {
        return claude_approval_tail_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "claude-confirm" {
        return claude_confirm_hint_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "claude-held" {
        return true;
    }
    if responder == "claude-goal" {
        return claude_goal_tail_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "claude-model" {
        return claude_model_list_waits(screen);
    }
    if responder == "claude-effort" {
        return claude_effort_hint_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "codex-model" {
        return codex_model_tail_re().is_some_and(|re| ends_with_hint(&shown, re));
    }
    if responder == "pi-model" {
        return pi_model_hint_at_end_re()
            .is_some_and(|re| hint_at_end(&shown, re, pi_footer_lines(&shown), 3));
    }
    if responder == "pi-thinking" {
        return pi_model_hint_at_end_re().is_some_and(|re| {
            hint_at_end(&shown, re, pi_footer_lines(&shown), PI_THINKING_HINT_LINES)
        });
    }
    if responder == "pi-question" || responder == "pi-confirm" || responder == "pi-input" {
        let footer = pi_footer_lines(&shown);
        return pi_menu_hint_at_end_re().is_some_and(|re| hint_at_end(&shown, re, footer, 4))
            || pi_input_hint_at_end_re().is_some_and(|re| hint_at_end(&shown, re, footer, 4));
    }
    if responder == "opencode-v1-question" {
        return opencode_v1_question_active(screen);
    }

    claude_plan_tail_re().is_some_and(|re| ends_with_hint(&shown, re))
        || claude_plan_footer_ends(&shown)
}

/// Parses the active prompt for `agent` from `full_screen` using the default registry.
pub fn parse_prompt(
    agent: &str,
    full_screen: &str,
    sent: Option<&str>,
    working: bool,
) -> Option<ParsedPrompt> {
    parse_prompt_with_readers(&readers_for(agent), agent, full_screen, sent, working)
}

/// Parses the active prompt using an explicit slice of readers.
pub fn parse_prompt_with_readers(
    all_readers: &[DialogReader],
    agent: &str,
    full_screen: &str,
    sent: Option<&str>,
    working: bool,
) -> Option<ParsedPrompt> {
    let screen_owned: String;
    let screen: &str = if agent == "claude" {
        screen_owned = without_claude_side_panel(full_screen);
        &screen_owned
    } else {
        full_screen
    };
    if agent == "pi" && is_pi_questionnaire_screen(screen) {
        return None;
    }
    let ctx = ReaderContext {
        agent: agent.to_string(),
        omo_ask: None,
        omo_trusted: true,
        omo_open: Vec::new(),
        sent: sent.map(ToString::to_string),
        working,
    };
    for reader in readers_for_in(all_readers, agent) {
        if reader.kind == Some(DialogReaderKind::Result) {
            continue;
        }
        if let Some(candidate) = reader.parse(screen, &ctx)
            && prompt_tail_is_active(&candidate, screen)
        {
            return Some(candidate);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Zero-I/O injectable pane reader (`liveScreen`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneReadRequest {
    pub pane_id: String,
    pub source: &'static str,
    pub format: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneReadResponse {
    pub text: String,
}

/// Injectable pane-reading interface (replaces real `paneRead` I/O from `herdr/client.ts`).
pub trait PaneReader {
    type Error;
    fn pane_read(&self, req: PaneReadRequest) -> Result<PaneReadResponse, Self::Error>;
}

/// Reads the pane's live detection screen via an injected `PaneReader` (zero real I/O).
pub fn live_screen<R: PaneReader>(pane_id: &str, reader: &R) -> Result<String, R::Error> {
    let resp = reader.pane_read(PaneReadRequest {
        pane_id: pane_id.to_string(),
        source: "detection",
        format: "text",
    })?;
    Ok(resp.text)
}

/// Closure-based convenience wrapper for `live_screen` (zero real I/O).
pub fn live_screen_with<E, F>(pane_id: &str, mut pane_read: F) -> Result<String, E>
where
    F: FnMut(PaneReadRequest) -> Result<PaneReadResponse, E>,
{
    let resp = pane_read(PaneReadRequest {
        pane_id: pane_id.to_string(),
        source: "detection",
        format: "text",
    })?;
    Ok(resp.text)
}
