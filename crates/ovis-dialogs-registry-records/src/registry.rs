use std::sync::OnceLock;

use regex::Regex;

use crate::agy::{agy_approval_left_to_terminal, agy_approval_waits, agy_write_in_waits};
use crate::core_compat::claude::{claude_effort_list_waits, claude_model_list_waits};
use crate::core_compat::codex::codex_model_list_waits;
use crate::core_compat::fallback::agent_picker_owns_screen;
use crate::core_compat::shared::{
    DialogReader, ReaderContext, cached_regex, prompt_line_re, strip_ansi,
};
use crate::index;
use crate::js_blank::{is_js_whitespace, js_trim};

pub use crate::core_compat::shared::{
    DialogReader as RegisteredDialogReader, ReaderContext as DialogReaderContext,
};

/// Supported engines whose own screen readers handle their pickers (pruned to the 9 supported engines + `""`).
pub const SCREEN_READ_AGENTS: &[&str] = &["claude", "omp", "codex", "pi", "opencode", ""];

pub fn is_screen_read_agent(agent: &str) -> bool {
    SCREEN_READ_AGENTS.contains(&agent)
}

fn tail_utf16(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    let mut start = s.len();
    for (idx, ch) in s.char_indices().rev() {
        let w = ch.len_utf16();
        if units + w > max_units {
            break;
        }
        units += w;
        start = idx;
    }
    &s[start..]
}

fn pi_stats_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"\d+(?:\.\d+)?%/\d")
}

fn pi_prompt_prefix_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^[>›❯]")
}

fn pi_folder_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:[A-Za-z]:[\\/]|[~\/])")
}

fn pi_rule_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^─{8,}$")
}

fn pi_q_single_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"↑↓navigate•Enterselect(?:•Esc(?:cancel)?)?$")
}

fn pi_q_multi_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"Tab/←→navigate•↑↓select(?:•Enterconfirm(?:•Esc(?:cancel)?)?)?$",
    )
}

fn pi_q_input_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"Entertosubmit•Esc(?:tocancel)?$")
}

fn pi_stats(line: &str) -> bool {
    pi_stats_re().is_some_and(|re| re.is_match(line))
        && !pi_prompt_prefix_re().is_some_and(|re| re.is_match(js_trim(line)))
}

fn pi_folder(line: &str) -> bool {
    pi_folder_re().is_some_and(|re| re.is_match(line))
}

fn pi_status(lines: &[String], at: usize) -> bool {
    if cfg!(windows) || at < 2 {
        return false;
    }
    let cur = lines.get(at).map(String::as_str).unwrap_or("");
    let prev1 = lines.get(at - 1).map(String::as_str).unwrap_or("");
    let prev2 = lines.get(at - 2).map(String::as_str).unwrap_or("");
    !pi_stats(cur)
        && !prompt_line_re().is_some_and(|re| re.is_match(js_trim(cur)))
        && pi_stats(prev1)
        && pi_folder(prev2)
}

/// Self-contained port of `isPiQuestionnaireScreen` from `pi-questionnaire.ts`.
pub fn is_pi_questionnaire_screen(screen: &str) -> bool {
    let tail_src = tail_utf16(screen, 8192);
    let stripped = strip_ansi(tail_src);
    let mut lines: Vec<String> = stripped
        .split('\n')
        .map(|l| js_trim(l.strip_suffix('\r').unwrap_or(l)).to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if !lines.is_empty() && pi_status(&lines, lines.len() - 1) {
        lines.pop();
    }
    if lines.len() >= 2 {
        let last = &lines[lines.len() - 1];
        let prev = &lines[lines.len() - 2];
        if pi_stats_re().is_some_and(|re| re.is_match(last))
            && !pi_prompt_prefix_re().is_some_and(|re| re.is_match(last))
            && pi_folder_re().is_some_and(|re| re.is_match(prev))
        {
            lines.truncate(lines.len() - 2);
        }
    }
    if let Some(last) = lines.last()
        && pi_rule_re().is_some_and(|re| re.is_match(last))
    {
        lines.pop();
    }
    let start = lines.len().saturating_sub(32);
    let joined = lines[start..].join(" ");
    let tail: String = joined.chars().filter(|&c| !is_js_whitespace(c)).collect();
    pi_q_single_re().is_some_and(|re| re.is_match(&tail))
        || pi_q_multi_re().is_some_and(|re| re.is_match(&tail))
        || pi_q_input_re().is_some_and(|re| re.is_match(&tail))
}

/// Whether a picker of its own owns an agent's input for agents not in `SCREEN_READ_AGENTS`.
pub fn agent_picker_waits(agent: &str, screen: &str) -> bool {
    !is_screen_read_agent(agent)
        && (agent_picker_owns_screen(screen) || (agent == "agy" && agy_approval_waits(screen)))
}

/// Returns all readers applicable to `agent`, sorted stably by ascending priority.
pub fn readers_for(agent: &str) -> Vec<DialogReader> {
    readers_for_in(&index::readers(), agent)
}

pub fn readers_for_in(all: &[DialogReader], agent: &str) -> Vec<DialogReader> {
    let mut matched: Vec<DialogReader> = all
        .iter()
        .filter(|reader| reader.matches_agent(agent))
        .cloned()
        .collect();
    matched.sort_by_key(|reader| reader.priority);
    matched
}

/// Finds the registered reader with `id == responder`.
pub fn reader_for(responder: &str) -> Option<DialogReader> {
    reader_for_in(&index::readers(), responder)
}

pub fn reader_for_in(all: &[DialogReader], responder: &str) -> Option<DialogReader> {
    all.iter().find(|reader| reader.id == responder).cloned()
}

/// Whether `screen` shows a modal/picker that must wait for user action (scoped to the 9 supported engines).
pub fn waits(agent: &str, screen: &str) -> bool {
    (agent == "pi" && is_pi_questionnaire_screen(screen))
        || claude_model_list_waits(screen)
        || claude_effort_list_waits(screen)
        || (agent == "codex" && codex_model_list_waits(screen))
        || (agent == "agy" && (agy_write_in_waits(screen) || agy_approval_left_to_terminal(screen)))
}

/// Injectable registry wrapper supporting optional extra readers (e.g. `omp`/`pi` readers).
#[derive(Clone)]
pub struct Registry {
    readers: Vec<DialogReader>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self {
            readers: index::readers(),
        }
    }

    pub fn with_extra(extra: &[DialogReader]) -> Self {
        Self {
            readers: index::readers_with_extra(extra),
        }
    }

    pub fn all_readers(&self) -> &[DialogReader] {
        &self.readers
    }

    pub fn readers_for(&self, agent: &str) -> Vec<DialogReader> {
        readers_for_in(&self.readers, agent)
    }

    pub fn reader_for(&self, responder: &str) -> Option<DialogReader> {
        reader_for_in(&self.readers, responder)
    }

    pub fn waits(&self, agent: &str, screen: &str) -> bool {
        waits(agent, screen)
    }

    pub fn default_context(&self, agent: &str) -> ReaderContext {
        ReaderContext::for_agent(agent)
    }
}
