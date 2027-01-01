//! Codex collapsed async-question queue opening and closing (`openQueuedQuestion`,
//! `closeOpenQuestion`, `closeQueue`).

use js_blank::js_trim;
use ovis_conversation_and_ledgers::codex_queue::{queued_question_count, QueueFront};
use ovis_dialogs_core::shared::{key, ParsedPrompt};
use ovis_prompt_detect::{parse_prompt_full, PromptTracker, StoredQueueFront, SMALL_LRU_MAX};

use crate::error::PromptAnswerError;
use crate::host::PromptAnswerHost;

/// Normalizes text for `sameText` comparison (collapses whitespace runs via `js_blank` semantics).
fn same_text(a: &str, b: &str) -> bool {
    let norm = |s: &str| -> String {
        let trimmed = js_trim(s);
        let mut out = String::with_capacity(trimmed.len());
        let mut in_ws = false;
        for ch in trimmed.chars() {
            if js_blank::is_js_whitespace(ch) {
                if !in_ws {
                    out.push(' ');
                    in_ws = true;
                }
            } else {
                out.push(ch);
                in_ws = false;
            }
        }
        out
    };
    norm(a) == norm(b)
}

/// Closes an open Codex async question if one is currently shown on screen.
pub fn close_open_question<H: PromptAnswerHost>(
    host: &mut H,
    pane_id: &str,
) -> Result<(), PromptAnswerError> {
    let screen = host.live_screen(pane_id)?;
    let parsed = parse_prompt_full("codex", &screen, None, false);
    if parsed
        .as_ref()
        .is_some_and(|p| p.responder == "codex-async-question")
    {
        host.send_keys(pane_id, &[key::CLOSE_QUEUE.to_string()], false)?;
    }
    Ok(())
}

/// After an answer from the chat: if Codex opened its next question, close the queue so the main
/// prompt has the input back. Only once another question shows (`answered` is the content ID of
/// the one just answered, which can still be on screen for a moment; after 600ms it is its twin).
pub fn close_queue<H: PromptAnswerHost>(
    host: &mut H,
    pane_id: &str,
    answered: &str,
) -> Result<(), PromptAnswerError> {
    let since = host.now_ms();
    for _ in 0..10 {
        host.sleep_ms(100);
        let screen = host.live_screen(pane_id)?;
        let shown = parse_prompt_full("codex", &screen, None, false);
        if let Some(ref p) = shown {
            if p.responder == "codex-async-question" {
                if p.prompt.id == answered && host.now_ms().saturating_sub(since) < 600 {
                    continue;
                }
                host.send_keys(pane_id, &[key::CLOSE_QUEUE.to_string()], false)?;
                return Ok(());
            }
        }
        if queued_question_count(&screen) > 0 || shown.is_none() {
            return Ok(());
        }
    }
    Ok(())
}

/// Opens Codex's collapsed queue on its first question and returns that parsed question only if
/// it matches `queued` (title and options). If another question opened instead, records it in
/// `tracker.queue_fronts` and closes the queue again.
///
/// Updates `queue_opened` right before sending `KEY.openQueue` and right before closing it again,
/// matching the exact crash/cancel boundary in `server/prompt.ts`.
pub fn open_queued_question<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    pane_id: &str,
    queued: &ParsedPrompt,
    queue_opened: &mut bool,
) -> Result<Option<ParsedPrompt>, PromptAnswerError> {
    let initial_screen = host.live_screen(pane_id)?;
    if queued_question_count(&initial_screen) == 0 || host.is_aborted() {
        return Ok(None);
    }

    *queue_opened = true;
    host.send_keys(pane_id, &[key::OPEN_QUEUE.to_string()], false)?;

    for _ in 0..20 {
        host.sleep_ms(100);
        let screen = host.live_screen(pane_id)?;
        let Some(opened) = parse_prompt_full("codex", &screen, None, false) else {
            continue;
        };
        if opened.responder != "codex-async-question" {
            continue;
        }
        let matches = same_text(&opened.prompt.question, &queued.prompt.question)
            && opened.prompt.options.len() == queued.prompt.options.len()
            && opened
                .prompt
                .options
                .iter()
                .zip(queued.prompt.options.iter())
                .all(|(a, b)| same_text(&a.label, &b.label));
        if matches {
            return Ok(Some(opened));
        }

        if let Some(rollout) = tracker
            .queue_rollouts
            .get(pane_id)
            .and_then(|r| r.path.clone())
        {
            tracker.queue_fronts.insert(
                pane_id.to_string(),
                StoredQueueFront {
                    front: QueueFront {
                        question: opened.prompt.question.clone(),
                        options: opened
                            .prompt
                            .options
                            .iter()
                            .map(|o| o.label.clone())
                            .collect(),
                    },
                    rollout,
                },
            );
            while tracker.queue_fronts.len() > SMALL_LRU_MAX {
                tracker.queue_fronts.shift_remove_index(0);
            }
        }
        break;
    }

    *queue_opened = false;
    close_open_question(host, pane_id)?;
    Ok(None)
}
