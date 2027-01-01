//! Faithful port of `server/core/grok-queue.ts` (fullscreen & minimal Grok send-now queue logic).
//!
//! Directly reuses `ovis_core_composer_input::{input_row_state, screen_from_ansi, InputRowState}`,
//! `ovis_herdr_client::HerdrError`, and `js_blank`.

use std::sync::LazyLock;

use js_blank::{js_trim, js_trim_end};
use ovis_core_composer_input::{InputRowState, input_row_state, screen_from_ansi};
use ovis_herdr_client::HerdrError;
use regex::Regex;

use crate::traits::{BoxFuture, SessionClock};

pub const GROK_QUEUED_MESSAGE: &str =
    "Grok queued this message behind its current turn; check the pane before sending again";
pub const GROK_SEND_UNCONFIRMED_MESSAGE: &str = "Could not confirm whether Grok sent or queued this message; check the pane before sending again";
pub const GROK_SEND_NOW_UNCONFIRMED_MESSAGE: &str = "Could not confirm whether Grok sent the queued message now; check the pane before sending again";

#[must_use]
pub fn grok_queued_behind_message(ahead: usize) -> String {
    format!(
        "Grok queued this message behind {ahead} earlier queued message{}; check the pane before sending again",
        if ahead == 1 { "" } else { "s" }
    )
}

/// Parsed Grok queue layout on screen (`server/core/grok-queue.ts:11`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrokQueue {
    Fullscreen {
        rows: Vec<String>,
        enter_sends_now: bool,
    },
    Minimal {
        count: usize,
        responding: bool,
    },
}

/// Most recent echoed prompt in Grok's transcript (`server/core/grok-queue.ts:73`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrokEcho {
    pub text: String,
    pub echoes: usize,
}

/// Snapshot captured right before sending a message to Grok (`server/core/grok-queue.ts:118`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrokBeforeSend {
    pub working: bool,
    pub queue: Option<GrokQueue>,
    pub echo: Option<GrokEcho>,
}

/// Live pane observation returned by `look` in [`send_grok_queued_now`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrokObservedScreen {
    pub status: String,
    pub screen: String,
}

static VT_STRIP: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]").ok()
});
static RE_QUEUE_ROW: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^ {4}#(\d+) (.*)$").ok());
static RE_OUTPUT_ROW: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^ {5}\S").ok());
static RE_INPUT_BOX: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^\s*│ ❯").ok());
static RE_MINIMAL_QUEUE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|· )(\d+) queued · /queue(?: ·|$)").ok());
static RE_MINIMAL_PROMPT: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^❯(?: |$)").ok());
static RE_RESPONDING: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[\u{2801}-\u{28ff}] Responding…(?:\s|$)").ok());
static RE_QUEUE_PANE_FOCUSED: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*│\s+#\d+ ").ok());
static RE_BOX_TOP: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^\s*╭").ok());
static RE_MORE_LINES: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r" \(\+(\d+) lines?\)$").ok());
static RE_WS_RUN: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+").ok());
static RE_ECHO_ROW: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^ {5}❯ (.*)$").ok());
static RE_ECHO_MORE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^ {7}\S").ok());
static RE_MINIMAL_ECHO_ROW: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^❯ (.*)$").ok());
static RE_MINIMAL_ECHO_MORE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^ {2}\S").ok());
static RE_TRAILING_BLOCK: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+█$").ok());
static RE_ECHO_TIME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\s{2,}\d{1,2}:\d{2}(?: [AP]M)?$").ok());

fn re_is_match(re: &Option<Regex>, s: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(s))
}

fn strip_vt(screen: &str) -> String {
    VT_STRIP.as_ref().map_or_else(
        || screen.to_owned(),
        |r| r.replace_all(screen, "").into_owned(),
    )
}

fn squash(text: &str) -> String {
    let collapsed = RE_WS_RUN.as_ref().map_or_else(
        || text.to_owned(),
        |r| r.replace_all(text, " ").into_owned(),
    );
    js_trim(&collapsed).to_owned()
}

/// Parses Grok's live queue layout from a terminal screen (`server/core/grok-queue.ts:25`).
#[must_use]
pub fn grok_queue(screen: &str) -> Option<GrokQueue> {
    let stripped = strip_vt(screen);
    let rows: Vec<&str> = stripped.split('\n').map(js_trim_end).collect();
    let last = rows
        .iter()
        .rev()
        .find(|row| !js_trim(row).is_empty())
        .copied()
        .unwrap_or("");
    let input = rows.iter().rposition(|row| re_is_match(&RE_INPUT_BOX, row));

    let Some(input_idx) = input else {
        let minimal = RE_MINIMAL_QUEUE.as_ref().and_then(|r| r.captures(last));
        let prompt = rows
            .iter()
            .rposition(|row| re_is_match(&RE_MINIMAL_PROMPT, row));
        let responding = prompt.is_some_and(|p| {
            p > 0
                && rows
                    .get(p - 1)
                    .is_some_and(|prev| re_is_match(&RE_RESPONDING, prev))
        });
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
        .any(|row| re_is_match(&RE_QUEUE_PANE_FOCUSED, row))
    {
        return None;
    }

    let top = rows[..input_idx]
        .iter()
        .rposition(|row| re_is_match(&RE_BOX_TOP, row));
    let above = &rows[..top.unwrap_or(input_idx)];
    let end = above
        .iter()
        .rposition(|row| re_is_match(&RE_QUEUE_ROW, row));

    let mut queued: Vec<String> = Vec::new();
    let mut numbered = true;
    if let Some(end_idx) = end {
        let mut idx = end_idx;
        loop {
            let Some(caps) = RE_QUEUE_ROW.as_ref().and_then(|r| r.captures(above[idx])) else {
                break;
            };
            queued.push(caps.get(2).map_or("", |m| m.as_str()).to_owned());
            if idx == 0 {
                break;
            }
            idx -= 1;
        }
        queued.reverse();
        let start_idx = end_idx + 1 - queued.len();
        for (i, _) in queued.iter().enumerate() {
            let expected = (i + 1).to_string();
            let got = RE_QUEUE_ROW
                .as_ref()
                .and_then(|r| r.captures(above[start_idx + i]))
                .and_then(|c| c.get(1))
                .map_or("", |m| m.as_str());
            if got != expected {
                numbered = false;
                break;
            }
        }
        if above[end_idx + 1..]
            .iter()
            .any(|r| re_is_match(&RE_OUTPUT_ROW, r))
        {
            numbered = false;
        }
    }

    let rows_of_queue = if numbered { queued } else { Vec::new() };
    let enter_sends_now = last
        .split('│')
        .any(|part| js_trim(part) == "Enter:send now");
    Some(GrokQueue::Fullscreen {
        rows: rows_of_queue,
        enter_sends_now,
    })
}

/// Checks whether a Grok queued row represents `message` (`server/core/grok-queue.ts:54`).
#[must_use]
pub fn shows_message(row: &str, message: &str) -> bool {
    let trimmed_msg = message.trim_end_matches('\n');
    let lines: Vec<&str> = trimmed_msg.split('\n').collect();
    let mut shown = squash(row);
    let extra_lines = if let Some(caps) = RE_MORE_LINES.as_ref().and_then(|r| r.captures(&shown)) {
        let n = caps
            .get(1)
            .and_then(|m| m.as_str().parse::<usize>().ok())
            .unwrap_or(0);
        if let Some(m) = caps.get(0) {
            shown.truncate(m.start());
        }
        n
    } else {
        0
    };
    if extra_lines != lines.len().saturating_sub(1) {
        return false;
    }
    let first = squash(lines.first().copied().unwrap_or(""));
    if !shown.ends_with('…') {
        return shown == first;
    }
    let cut = js_trim_end(shown.trim_end_matches('…'));
    !cut.is_empty() && first.starts_with(cut)
}

/// Parses the latest echoed user prompt in Grok's transcript (`server/core/grok-queue.ts:75`).
#[must_use]
pub fn grok_echo(screen: &str) -> Option<GrokEcho> {
    let stripped = strip_vt(screen);
    let rows: Vec<String> = stripped
        .split('\n')
        .map(|row| {
            let cleaned = RE_TRAILING_BLOCK
                .as_ref()
                .map_or_else(|| row.to_owned(), |r| r.replace(row, "").into_owned());
            js_trim_end(&cleaned).to_owned()
        })
        .collect();
    let box_idx = rows.iter().rposition(|row| re_is_match(&RE_BOX_TOP, row));
    let minimal =
        box_idx.is_none() && matches!(grok_queue(screen), Some(GrokQueue::Minimal { .. }));
    let (echo_row, echo_more): (&Option<Regex>, &Option<Regex>) = if minimal {
        (&RE_MINIMAL_ECHO_ROW, &RE_MINIMAL_ECHO_MORE)
    } else {
        (&RE_ECHO_ROW, &RE_ECHO_MORE)
    };
    let end = if minimal {
        rows.iter()
            .rposition(|row| re_is_match(&RE_MINIMAL_PROMPT, row))
    } else {
        box_idx
    };
    let above = match end {
        Some(idx) => &rows[..idx],
        None => &rows[..],
    };
    let flags: Vec<bool> = above.iter().map(|r| re_is_match(echo_row, r)).collect();
    let at = flags.iter().rposition(|&b| b)?;
    let first_line = echo_row
        .as_ref()
        .and_then(|r| r.captures(&above[at]))
        .and_then(|c| c.get(1))
        .map_or("", |m| m.as_str());
    let first_clean = RE_ECHO_TIME.as_ref().map_or_else(
        || first_line.to_owned(),
        |r| r.replace(first_line, "").into_owned(),
    );
    let mut parts = vec![first_clean];
    for row in &above[at + 1..] {
        if !re_is_match(echo_more, row) {
            break;
        }
        parts.push(row.clone());
    }
    let echoes = flags.iter().filter(|&&b| b).count();
    Some(GrokEcho {
        text: squash(&parts.join(" ")),
        echoes,
    })
}

fn echoes_message(screen: &str, before: Option<&GrokEcho>, message: &str) -> bool {
    let Some(echo) = grok_echo(screen) else {
        return false;
    };
    if let Some(prev) = before
        && echo.text == prev.text
        && echo.echoes <= prev.echoes
    {
        return false;
    }
    let whole = squash(message);
    if !echo.text.ends_with('…') {
        return echo.text == whole;
    }
    let cut = js_trim_end(echo.text.trim_end_matches('…'));
    !cut.is_empty() && whole.starts_with(cut)
}

fn grok_prompt_empty(screen: &str) -> bool {
    let parsed = screen_from_ansi(screen);
    input_row_state(Some("grok"), &parsed) == Some(InputRowState::Ready)
}

fn changed(message: impl Into<String>) -> HerdrError {
    HerdrError::new("submit_changed", message.into())
}

fn only_rows(screen: &str) -> Vec<String> {
    match grok_queue(screen) {
        Some(GrokQueue::Fullscreen { rows, .. }) => rows,
        _ => Vec::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendNowStep {
    Press,
    Done,
}

fn send_now_step(
    seen: &GrokObservedScreen,
    before: &GrokBeforeSend,
    message: &str,
) -> Result<SendNowStep, HerdrError> {
    let Some(queue) = grok_queue(&seen.screen) else {
        return Err(changed(GROK_SEND_UNCONFIRMED_MESSAGE));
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
                    return Err(changed(GROK_SEND_UNCONFIRMED_MESSAGE));
                }
                return Ok(SendNowStep::Done);
            }
            let earlier = match before.queue {
                Some(GrokQueue::Minimal { count: prev, .. }) => Some(prev),
                _ => None,
            };
            let Some(prev) = earlier else {
                return Err(changed(GROK_SEND_UNCONFIRMED_MESSAGE));
            };
            if count != prev + 1 {
                return Err(changed(GROK_SEND_UNCONFIRMED_MESSAGE));
            }
            Err(changed(if prev > 0 {
                grok_queued_behind_message(prev)
            } else {
                GROK_QUEUED_MESSAGE.to_owned()
            }))
        }
        GrokQueue::Fullscreen {
            rows,
            enter_sends_now,
        } => {
            if rows.is_empty() {
                if seen.status != "working" {
                    return Ok(SendNowStep::Done);
                }
                if before.working
                    || !matches!(before.queue, Some(GrokQueue::Fullscreen { .. }))
                    || !echoes_message(&seen.screen, before.echo.as_ref(), message)
                {
                    return Err(changed(GROK_SEND_UNCONFIRMED_MESSAGE));
                }
                return Ok(SendNowStep::Done);
            }
            let Some(at) = rows.iter().rposition(|row| shows_message(row, message)) else {
                return Err(changed(GROK_SEND_UNCONFIRMED_MESSAGE));
            };
            if at > 0 {
                return Err(changed(grok_queued_behind_message(at)));
            }
            let Some(GrokQueue::Fullscreen {
                rows: ref prev_rows,
                ..
            }) = before.queue
            else {
                return Err(changed(GROK_SEND_UNCONFIRMED_MESSAGE));
            };
            if !prev_rows.is_empty() || rows.len() > 1 {
                return Err(changed(GROK_QUEUED_MESSAGE));
            }
            if seen.status != "working" || !enter_sends_now || !grok_prompt_empty(&seen.screen) {
                return Err(changed(GROK_QUEUED_MESSAGE));
            }
            Ok(SendNowStep::Press)
        }
    }
}

/// Coordinates Grok's two-step send-now verification (`server/core/grok-queue.ts:171`).
pub async fn send_grok_queued_now<'a, Look, LastScreen, SendEnter>(
    clock: &dyn SessionClock,
    message: &str,
    before: &GrokBeforeSend,
    delay_ms: u64,
    mut look: Look,
    mut last_screen: Option<LastScreen>,
    mut send_enter: SendEnter,
) -> Result<(), HerdrError>
where
    Look: FnMut() -> BoxFuture<'a, Result<GrokObservedScreen, HerdrError>>,
    LastScreen: FnMut() -> BoxFuture<'a, Result<String, HerdrError>>,
    SendEnter: FnMut() -> BoxFuture<'a, Result<(), HerdrError>>,
{
    clock.sleep_ms(delay_ms).await;
    let seen = look()
        .await
        .map_err(|_| changed(GROK_SEND_UNCONFIRMED_MESSAGE))?;
    if send_now_step(&seen, before, message)? == SendNowStep::Done {
        return Ok(());
    }

    clock.sleep_ms(delay_ms).await;
    let again = look()
        .await
        .map_err(|_| changed(GROK_SEND_UNCONFIRMED_MESSAGE))?;
    let first_seen = only_rows(&seen.screen);
    let rows_again = only_rows(&again.screen);
    if !rows_again.is_empty() && rows_again.first() != first_seen.first() {
        return Err(changed(grok_queued_behind_message(1)));
    }
    if rows_again.len() > 1 {
        return Err(changed(GROK_QUEUED_MESSAGE));
    }
    if send_now_step(&again, before, message)? != SendNowStep::Press {
        return Err(changed(GROK_SEND_UNCONFIRMED_MESSAGE));
    }
    if let Some(ref mut read_last) = last_screen {
        let screen = read_last()
            .await
            .map_err(|_| changed(GROK_SEND_UNCONFIRMED_MESSAGE))?;
        let obs = GrokObservedScreen {
            status: again.status.clone(),
            screen,
        };
        if send_now_step(&obs, before, message)? != SendNowStep::Press {
            return Err(changed(GROK_SEND_UNCONFIRMED_MESSAGE));
        }
    }
    send_enter()
        .await
        .map_err(|_| changed(GROK_SEND_NOW_UNCONFIRMED_MESSAGE))
}
