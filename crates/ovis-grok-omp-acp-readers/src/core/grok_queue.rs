//! Grok live-screen queue detection, echo verification, and send-now state machine (`server/core/grok-queue.ts`).

use crate::error::ReaderError;
use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// `submit_changed` message when Send now queued its message and pressed nothing more.
pub const GROK_QUEUED_MESSAGE: &str =
    "The message is in Grok's queue and goes when Grok gets to it; nothing more was pressed";

/// `submit_changed` message when the Enter that would send a queued message now may not have gone.
pub const GROK_SEND_NOW_UNCONFIRMED_MESSAGE: &str = "The message went to Grok's queue, but sending it now was not confirmed. Check the terminal before sending again.";

/// `submit_changed` message when Grok's screen did not show where the message went after Enter.
pub const GROK_SEND_UNCONFIRMED_MESSAGE: &str = "Grok's screen did not show where the message went after its Enter, so nothing more was pressed. Check the terminal before sending again.";

/// Formats the queued-behind-N message (`grokQueuedBehindMessage`).
#[must_use]
pub fn grok_queued_behind_message(count: usize) -> String {
    format!(
        "The message is in Grok's queue behind {count} queued before it and goes when they do; nothing more was pressed"
    )
}

/// Queue layout read from Grok's live terminal screen (`GrokQueue`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum GrokQueue {
    Fullscreen {
        rows: Vec<String>,
        #[serde(rename = "enterSendsNow")]
        enter_sends_now: bool,
    },
    Minimal {
        count: usize,
        responding: bool,
    },
}

/// Last echoed prompt in Grok's transcript (`GrokEcho`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrokEcho {
    pub text: String,
    pub echoes: usize,
}

/// Pre-send snapshot of Grok's pane (`GrokBeforeSend`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrokBeforeSend {
    pub working: bool,
    pub queue: Option<GrokQueue>,
    pub echo: Option<GrokEcho>,
}

/// Decision of one `send_now_step` evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendNowDecision {
    Press,
    Done,
}

/// One pane observation returned by `GrokSendNowIo::look`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrokPaneSight {
    pub status: String,
    pub screen: String,
}

/// Injectable I/O boundary for [`send_grok_queued_now`].
pub trait GrokSendNowIo {
    /// Sleeps `delay_ms` milliseconds.
    fn sleep(&mut self, delay_ms: u64);
    /// Reads the current pane status and ANSI screen.
    ///
    /// # Errors
    /// Returns an error if the pane read fails or the session changed.
    fn look(&mut self) -> Result<GrokPaneSight, ReaderError>;
    /// Optional final screen read right before pressing Enter.
    ///
    /// # Errors
    /// Returns an error if the screen read fails.
    fn last_screen(&mut self) -> Option<Result<String, ReaderError>> {
        None
    }
    /// Sends the Enter key to dispatch the queued row now.
    ///
    /// # Errors
    /// Returns an error if key transmission fails.
    fn send_enter(&mut self) -> Result<(), ReaderError>;
}

/// Strips VT/ANSI control sequences (matching Node's `util.stripVTControlCharacters`).
#[must_use]
pub fn strip_vt_control_characters(input: &str) -> String {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = RE
        .get_or_init(|| {
            Regex::new(
                r"\x1b(?:\][^\x07\x1b]*(?:\x07|\x1b\\)|\[[0-?]*[ -/]*[@-~]|[@-Z\\-_])|\x9b[0-?]*[ -/]*[@-~]",
            )
            .ok()
        })
        .as_ref()
    else {
        return input.to_string();
    };
    re.replace_all(input, "").into_owned()
}

fn squash(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_ws = false;
    for ch in text.chars() {
        if is_js_whitespace(ch) {
            if !out.is_empty() {
                in_ws = true;
            }
        } else {
            if in_ws {
                out.push(' ');
                in_ws = false;
            }
            out.push(ch);
        }
    }
    out
}

fn regex_queue_row() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {4}#(\d+) (.*)$").ok())
        .as_ref()
}

fn regex_output_row() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {5}\S").ok()).as_ref()
}

fn regex_input_line() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*│ ❯").ok()).as_ref()
}

fn regex_minimal_queued() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|· )(\d+) queued · /queue(?: ·|$)").ok())
        .as_ref()
}

fn regex_minimal_prompt() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^❯(?: |$)").ok()).as_ref()
}

fn regex_minimal_responding() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[\u{2801}-\u{28ff}] Responding…(?:\s|$)").ok())
        .as_ref()
}

fn regex_framed_queue() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*│\s+#\d+ ").ok())
        .as_ref()
}

fn regex_box_top() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*╭").ok()).as_ref()
}

/// Reads Grok's queue state from a terminal screen (`grokQueue`).
#[must_use]
pub fn grok_queue(screen: &str) -> Option<GrokQueue> {
    let stripped = strip_vt_control_characters(screen);
    let rows: Vec<&str> = stripped.split('\n').map(js_trim_end).collect();
    let last = rows
        .iter()
        .copied()
        .rfind(|row| !is_js_blank(row))
        .unwrap_or("");
    let input = rows
        .iter()
        .rposition(|row| regex_input_line().is_some_and(|re| re.is_match(row)));

    let Some(input_idx) = input else {
        let minimal = regex_minimal_queued().and_then(|re| re.captures(last));
        let prompt = rows
            .iter()
            .rposition(|row| regex_minimal_prompt().is_some_and(|re| re.is_match(row)));
        let responding = prompt
            .filter(|&p| p > 0)
            .and_then(|p| rows.get(p - 1))
            .is_some_and(|prev| regex_minimal_responding().is_some_and(|re| re.is_match(prev)));
        if let Some(caps) = minimal {
            let count = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<usize>().ok())
                .unwrap_or(0);
            return Some(GrokQueue::Minimal { count, responding });
        }
        return if last.ends_with("ctrl+o transcript") && prompt.is_some() {
            Some(GrokQueue::Minimal {
                count: 0,
                responding,
            })
        } else {
            None
        };
    };

    if rows
        .iter()
        .any(|row| regex_framed_queue().is_some_and(|re| re.is_match(row)))
    {
        return None;
    }

    let top = rows[..input_idx]
        .iter()
        .rposition(|row| regex_box_top().is_some_and(|re| re.is_match(row)));
    let above = &rows[..top.unwrap_or(input_idx)];

    let end = above
        .iter()
        .rposition(|row| regex_queue_row().is_some_and(|re| re.is_match(row)));

    let rows_of_queue = if let Some(end_idx) = end {
        let mut queued_nums: Vec<(usize, String)> = Vec::new();
        let mut idx = end_idx;
        loop {
            let Some(caps) = regex_queue_row().and_then(|re| re.captures(above[idx])) else {
                break;
            };
            let num = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<usize>().ok())
                .unwrap_or(0);
            let text = caps
                .get(2)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            queued_nums.push((num, text));
            if idx == 0 {
                break;
            }
            idx -= 1;
        }
        queued_nums.reverse();
        let numbered = queued_nums
            .iter()
            .enumerate()
            .all(|(i, (num, _))| *num == i + 1);
        let has_output_after = above[end_idx + 1..]
            .iter()
            .any(|row| regex_output_row().is_some_and(|re| re.is_match(row)));
        if numbered && !has_output_after {
            queued_nums.into_iter().map(|(_, t)| t).collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let enter_sends_now = last
        .split('│')
        .any(|part| js_trim(part) == "Enter:send now");
    Some(GrokQueue::Fullscreen {
        rows: rows_of_queue,
        enter_sends_now,
    })
}

/// Checks whether a rendered Grok queue row matches `message` (`showsMessage`).
#[must_use]
pub fn shows_message(row: &str, message: &str) -> bool {
    let trimmed_msg = message.trim_end_matches('\n');
    let lines: Vec<&str> = trimmed_msg.split('\n').collect();
    let shown_full = squash(row);

    static MORE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let more = MORE_RE
        .get_or_init(|| Regex::new(r" \(\+(\d+) lines?\)$").ok())
        .as_ref()
        .and_then(|re| re.captures(&shown_full));

    let (shown, more_count) = if let Some(caps) = more {
        let count = caps
            .get(1)
            .and_then(|m| m.as_str().parse::<usize>().ok())
            .unwrap_or(0);
        let start = caps.get(0).map_or(shown_full.len(), |m| m.start());
        (&shown_full[..start], count)
    } else {
        (shown_full.as_str(), 0)
    };

    if more_count != lines.len().saturating_sub(1) {
        return false;
    }
    let first = squash(lines.first().copied().unwrap_or(""));
    if !shown.ends_with('…') {
        return shown == first;
    }
    let cut = js_trim_end(shown.strip_suffix('…').unwrap_or(""));
    !cut.is_empty() && first.starts_with(cut)
}

/// Reads the most recent echoed user prompt from Grok's screen (`grokEcho`).
#[must_use]
pub fn grok_echo(screen: &str) -> Option<GrokEcho> {
    static TRAILING_BLOCK: OnceLock<Option<Regex>> = OnceLock::new();
    static ECHO_ROW: OnceLock<Option<Regex>> = OnceLock::new();
    static ECHO_MORE: OnceLock<Option<Regex>> = OnceLock::new();
    static MINIMAL_ECHO_ROW: OnceLock<Option<Regex>> = OnceLock::new();
    static MINIMAL_ECHO_MORE: OnceLock<Option<Regex>> = OnceLock::new();
    static TIME_SUFFIX: OnceLock<Option<Regex>> = OnceLock::new();

    let trailing_re = TRAILING_BLOCK
        .get_or_init(|| Regex::new(r"\s+█$").ok())
        .as_ref();
    let stripped = strip_vt_control_characters(screen);
    let rows: Vec<String> = stripped
        .split('\n')
        .map(|row| {
            let cleaned =
                trailing_re.map_or_else(|| row.to_string(), |re| re.replace(row, "").into_owned());
            js_trim_end(&cleaned).to_string()
        })
        .collect();

    let box_idx = rows
        .iter()
        .rposition(|row| regex_box_top().is_some_and(|re| re.is_match(row)));
    let minimal =
        box_idx.is_none() && matches!(grok_queue(screen), Some(GrokQueue::Minimal { .. }));

    let echo_row_re = if minimal {
        MINIMAL_ECHO_ROW
            .get_or_init(|| Regex::new(r"^❯ (.*)$").ok())
            .as_ref()?
    } else {
        ECHO_ROW
            .get_or_init(|| Regex::new(r"^ {5}❯ (.*)$").ok())
            .as_ref()?
    };
    let echo_more_re = if minimal {
        MINIMAL_ECHO_MORE
            .get_or_init(|| Regex::new(r"^ {2}\S").ok())
            .as_ref()?
    } else {
        ECHO_MORE
            .get_or_init(|| Regex::new(r"^ {7}\S").ok())
            .as_ref()?
    };

    let end = if minimal {
        rows.iter()
            .rposition(|row| regex_minimal_prompt().is_some_and(|re| re.is_match(row)))
    } else {
        box_idx
    };
    let above = &rows[..end.unwrap_or(rows.len())];

    let mut echo_count = 0usize;
    let mut last_at: Option<usize> = None;
    for (idx, row) in above.iter().enumerate() {
        if echo_row_re.is_match(row) {
            echo_count += 1;
            last_at = Some(idx);
        }
    }
    let at = last_at?;
    let first_raw = echo_row_re
        .captures(&above[at])
        .and_then(|c| c.get(1))
        .map_or("", |m| m.as_str());
    let time_re = TIME_SUFFIX
        .get_or_init(|| Regex::new(r"\s{2,}\d{1,2}:\d{2}(?: [AP]M)?$").ok())
        .as_ref();
    let first = time_re.map_or_else(
        || first_raw.to_string(),
        |re| re.replace(first_raw, "").into_owned(),
    );

    let mut parts = vec![first];
    for row in &above[at + 1..] {
        if !echo_more_re.is_match(row) {
            break;
        }
        parts.push(row.clone());
    }
    Some(GrokEcho {
        text: squash(&parts.join(" ")),
        echoes: echo_count,
    })
}

/// Checks whether `screen` newly echoes `message` compared to `before` (`echoesMessage`).
#[must_use]
pub fn echoes_message(screen: &str, before: Option<&GrokEcho>, message: &str) -> bool {
    let Some(echo) = grok_echo(screen) else {
        return false;
    };
    if let Some(prev) = before
        && echo.text == prev.text
        && echo.echoes <= prev.echoes
    {
        return false;
    }
    let shown = echo.text.as_str();
    let whole = squash(message);
    if !shown.ends_with('…') {
        return shown == whole;
    }
    let cut = js_trim_end(shown.strip_suffix('…').unwrap_or(""));
    !cut.is_empty() && whole.starts_with(cut)
}

/// Checks whether Grok's fullscreen input prompt is empty and unobstructed (`grokPromptEmpty`).
/// Mirrors `inputRowState("grok", screenFromAnsi(screen)) === "ready"` from `shared/input-row.ts`.
#[must_use]
pub fn grok_prompt_empty(screen: &str) -> bool {
    let stripped = strip_vt_control_characters(screen).replace('\r', "");
    let rows: Vec<&str> = stripped.split('\n').map(js_trim_end).collect();
    if rows.iter().all(|r| is_js_blank(r)) {
        return false;
    }
    let filled: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| (!is_js_blank(r)).then_some(i))
        .collect();

    static PROMPT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static QUESTION_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LEAD_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TRAIL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BOTTOM_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LEFT_BAR_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static RIGHT_BAR_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static MODAL_TITLE_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let Some(prompt_re) = PROMPT_RE
        .get_or_init(|| Regex::new(r"^\s*│ [❯?]").ok())
        .as_ref()
    else {
        return false;
    };
    let Some(&at) = filled
        .iter()
        .rev()
        .find(|&&idx| prompt_re.is_match(rows[idx]))
    else {
        return false;
    };

    let lead_re = LEAD_RE
        .get_or_init(|| Regex::new(r"^\s*│ [❯?]").ok())
        .as_ref();
    let trail_re = TRAIL_RE
        .get_or_init(|| Regex::new(r"\s*│\s*$").ok())
        .as_ref();
    let step1 = lead_re.map_or_else(
        || rows[at].to_string(),
        |r| r.replace(rows[at], "").into_owned(),
    );
    let step2 = trail_re.map_or(step1.clone(), |r| r.replace(&step1, "").into_owned());
    let body = js_trim(&step2);

    let last_two: Vec<&str> = filled
        .iter()
        .rev()
        .take(2)
        .rev()
        .map(|&idx| rows[idx])
        .collect();
    if last_two.join(" ").contains("Enter:create")
        || QUESTION_RE
            .get_or_init(|| Regex::new(r"^\s*│ \?").ok())
            .as_ref()
            .is_some_and(|r| r.is_match(rows[at]))
    {
        return false;
    }
    if body
        .chars()
        .any(|c| matches!(c, '│' | '└' | '┘' | '┌' | '┐'))
    {
        return false;
    }
    let bottom = filled.iter().copied().find(|&idx| {
        idx > at
            && BOTTOM_RE
                .get_or_init(|| Regex::new(r"^\s*╰").ok())
                .as_ref()
                .is_some_and(|r| r.is_match(rows[idx]))
    });
    let left_re = LEFT_BAR_RE
        .get_or_init(|| Regex::new(r"^\s*│").ok())
        .as_ref();
    let right_re = RIGHT_BAR_RE
        .get_or_init(|| Regex::new(r"│\s*$").ok())
        .as_ref();
    let has_extra_draft = bottom.is_some_and(|bot| {
        filled
            .iter()
            .copied()
            .filter(|&idx| idx > at && idx < bot)
            .any(|idx| {
                let s1 = left_re.map_or_else(
                    || rows[idx].to_string(),
                    |r| r.replace(rows[idx], "").into_owned(),
                );
                let s2 = right_re.map_or(s1.clone(), |r| r.replace(&s1, "").into_owned());
                !is_js_blank(&s2)
            })
    });
    if !body.is_empty() || has_extra_draft {
        return false;
    }
    let modal_title_re = MODAL_TITLE_RE
        .get_or_init(|| Regex::new(r"┌─ .* ─").ok())
        .as_ref();
    let modal = rows.iter().any(|r| {
        r.contains("Esc close")
            || r.contains("F2/Esc close")
            || r.contains("Esc:cancel")
            || modal_title_re.is_some_and(|re| re.is_match(r))
    });
    !modal && last_two.iter().any(|r| r.contains("Ctrl+.:shortcuts"))
}

fn only_rows(screen: &str) -> Vec<String> {
    match grok_queue(screen) {
        Some(GrokQueue::Fullscreen { rows, .. }) => rows,
        _ => Vec::new(),
    }
}

/// Evaluates one step of Grok's send-now state machine (`sendNowStep`).
///
/// # Errors
/// Returns [`ReaderError::SubmitChanged`] with the exact Ovis status message when the
/// message stayed queued or could not be confirmed.
pub fn send_now_step(
    seen: &GrokPaneSight,
    before: &GrokBeforeSend,
    message: &str,
) -> Result<SendNowDecision, ReaderError> {
    let Some(queue) = grok_queue(&seen.screen) else {
        return Err(ReaderError::SubmitChanged(
            GROK_SEND_UNCONFIRMED_MESSAGE.to_string(),
        ));
    };
    match queue {
        GrokQueue::Minimal { count, responding } => {
            if count == 0 {
                let was_responding = matches!(
                    before.queue,
                    Some(GrokQueue::Minimal {
                        responding: true,
                        ..
                    })
                );
                if (before.working || was_responding || seen.status == "working" || responding)
                    && !echoes_message(&seen.screen, before.echo.as_ref(), message)
                {
                    return Err(ReaderError::SubmitChanged(
                        GROK_SEND_UNCONFIRMED_MESSAGE.to_string(),
                    ));
                }
                return Ok(SendNowDecision::Done);
            }
            let earlier = match before.queue {
                Some(GrokQueue::Minimal { count: c, .. }) => Some(c),
                _ => None,
            };
            let Some(earlier_count) = earlier else {
                return Err(ReaderError::SubmitChanged(
                    GROK_SEND_UNCONFIRMED_MESSAGE.to_string(),
                ));
            };
            if count != earlier_count + 1 {
                return Err(ReaderError::SubmitChanged(
                    GROK_SEND_UNCONFIRMED_MESSAGE.to_string(),
                ));
            }
            Err(ReaderError::SubmitChanged(if earlier_count > 0 {
                grok_queued_behind_message(earlier_count)
            } else {
                GROK_QUEUED_MESSAGE.to_string()
            }))
        }
        GrokQueue::Fullscreen {
            rows,
            enter_sends_now,
        } => {
            if rows.is_empty() {
                if seen.status != "working" {
                    return Ok(SendNowDecision::Done);
                }
                if before.working
                    || !matches!(before.queue, Some(GrokQueue::Fullscreen { .. }))
                    || !echoes_message(&seen.screen, before.echo.as_ref(), message)
                {
                    return Err(ReaderError::SubmitChanged(
                        GROK_SEND_UNCONFIRMED_MESSAGE.to_string(),
                    ));
                }
                return Ok(SendNowDecision::Done);
            }
            let at = rows.iter().rposition(|row| shows_message(row, message));
            let Some(at_idx) = at else {
                return Err(ReaderError::SubmitChanged(
                    GROK_SEND_UNCONFIRMED_MESSAGE.to_string(),
                ));
            };
            if at_idx > 0 {
                return Err(ReaderError::SubmitChanged(grok_queued_behind_message(
                    at_idx,
                )));
            }
            let Some(GrokQueue::Fullscreen {
                rows: before_rows, ..
            }) = before.queue.as_ref()
            else {
                return Err(ReaderError::SubmitChanged(
                    GROK_SEND_UNCONFIRMED_MESSAGE.to_string(),
                ));
            };
            if !before_rows.is_empty() || rows.len() > 1 {
                return Err(ReaderError::SubmitChanged(GROK_QUEUED_MESSAGE.to_string()));
            }
            if seen.status != "working" || !enter_sends_now || !grok_prompt_empty(&seen.screen) {
                return Err(ReaderError::SubmitChanged(GROK_QUEUED_MESSAGE.to_string()));
            }
            Ok(SendNowDecision::Press)
        }
    }
}

/// Runs the two-stage verified "send now" flow for a working Grok pane (`sendGrokQueuedNow`).
///
/// # Errors
/// Returns [`ReaderError::SubmitChanged`] if confirmation fails, another row is ahead,
/// the queue grew, or Enter transmission fails.
pub fn send_grok_queued_now<IO: GrokSendNowIo>(
    message: &str,
    before: &GrokBeforeSend,
    delay_ms: u64,
    io: &mut IO,
) -> Result<(), ReaderError> {
    io.sleep(delay_ms);
    let seen = io
        .look()
        .map_err(|_| ReaderError::SubmitChanged(GROK_SEND_UNCONFIRMED_MESSAGE.to_string()))?;
    if send_now_step(&seen, before, message)? == SendNowDecision::Done {
        return Ok(());
    }
    io.sleep(delay_ms);
    let again = io
        .look()
        .map_err(|_| ReaderError::SubmitChanged(GROK_SEND_UNCONFIRMED_MESSAGE.to_string()))?;
    let first_rows = only_rows(&seen.screen);
    let again_rows = only_rows(&again.screen);
    if !again_rows.is_empty() && again_rows.first() != first_rows.first() {
        return Err(ReaderError::SubmitChanged(grok_queued_behind_message(1)));
    }
    if again_rows.len() > 1 {
        return Err(ReaderError::SubmitChanged(GROK_QUEUED_MESSAGE.to_string()));
    }
    if send_now_step(&again, before, message)? != SendNowDecision::Press {
        return Err(ReaderError::SubmitChanged(
            GROK_SEND_UNCONFIRMED_MESSAGE.to_string(),
        ));
    }
    if let Some(last_res) = io.last_screen() {
        let screen = last_res
            .map_err(|_| ReaderError::SubmitChanged(GROK_SEND_UNCONFIRMED_MESSAGE.to_string()))?;
        let sight = GrokPaneSight {
            status: again.status.clone(),
            screen,
        };
        if send_now_step(&sight, before, message)? != SendNowDecision::Press {
            return Err(ReaderError::SubmitChanged(
                GROK_SEND_UNCONFIRMED_MESSAGE.to_string(),
            ));
        }
    }
    io.send_enter()
        .map_err(|_| ReaderError::SubmitChanged(GROK_SEND_NOW_UNCONFIRMED_MESSAGE.to_string()))
}
