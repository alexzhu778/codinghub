pub use crate::core_compat::shared::NativeSteps;

use crate::core_compat::shared::{ParsedPrompt, PromptAnswer, PromptAnswerDraft};
use crate::pi_ask_navigate::NavigateIo;

pub fn native_step_target(prompt: &ParsedPrompt, body: &PromptAnswer) -> Result<usize, String> {
    let Some(form) = prompt.native_steps.as_ref() else {
        return Err("Invalid question to navigate to.".to_string());
    };
    let actions = usize::from(body.step_back == Some(true))
        + usize::from(body.step_next == Some(true))
        + usize::from(body.step_index.is_some());
    if actions != 1
        || body.option_index.is_some()
        || body.option_indices.is_some()
        || body.custom_text.is_some()
    {
        return Err("Exactly one supported navigation action is required.".to_string());
    }
    if body.step_back == Some(true) {
        return if prompt.prompt.can_step_back == Some(true) {
            form.index
                .checked_sub(1)
                .ok_or_else(|| "Cannot step back from here.".to_string())
        } else {
            Err("Cannot step back from here.".to_string())
        };
    }
    if body.step_next == Some(true) {
        return if prompt.prompt.can_step_next == Some(true) {
            Ok(form.index + 1)
        } else {
            Err("Cannot go on from here.".to_string())
        };
    }
    let Some(target) = body.step_index else {
        return Err("Invalid question to navigate to.".to_string());
    };
    let can_nav = prompt
        .prompt
        .steps
        .as_ref()
        .and_then(|steps| steps.get(target))
        .and_then(|step| step.can_navigate)
        .unwrap_or(false);
    if target < form.count && target != form.index && can_nav {
        Ok(target)
    } else {
        Err("Invalid question to navigate to.".to_string())
    }
}

/// The card's edits sent with a move must be the ones the form already shows: the agent's keys
/// carry none of the card's own over, so a move never drops a choice the user made in the card.
pub fn draft_kept(prompt: &ParsedPrompt, draft: Option<&PromptAnswerDraft>) -> bool {
    let Some(draft) = draft else {
        return true;
    };
    let shown: Vec<usize> = if prompt.prompt.multi_select {
        prompt
            .prompt
            .default_option_indices
            .clone()
            .unwrap_or_default()
    } else if let Some(idx) = prompt.prompt.default_option_index {
        vec![idx]
    } else {
        Vec::new()
    };
    let mut sorted = draft.option_indices.clone();
    sorted.sort_unstable();
    let expected_custom = prompt.prompt.default_custom_text.as_deref().unwrap_or("");
    sorted == shown && draft.custom_text == expected_custom
}

pub fn navigate_native_steps(
    initial: &ParsedPrompt,
    target: usize,
    io: &mut dyn NavigateIo,
) -> Option<ParsedPrompt> {
    let form = initial.native_steps.as_ref()?.clone();
    let mut previous = initial.clone();
    let mut index = form.index;

    while index != target {
        if !io.active() || io.now_ms() >= io.deadline_ms() {
            return None;
        }
        let before = io.read()?;
        let before_steps = before.native_steps.as_ref()?;
        if before_steps.identity != form.identity
            || before_steps.index != index
            || before.prompt.id != previous.prompt.id
            || !io.active()
        {
            return None;
        }
        let direction: isize = if target > index { 1 } else { -1 };
        let at = index;
        let from_id = previous.prompt.id.clone();
        let form_identity = form.identity.clone();
        let key_name = if direction == 1 {
            form.next.as_str()
        } else {
            form.previous.as_str()
        };
        io.send(key_name, &|shown, active| {
            shown
                .native_steps
                .as_ref()
                .is_some_and(|s| s.identity == form_identity && s.index == at)
                && shown.prompt.id == from_id
                && active
        });
        let expected = (index as isize + direction) as usize;
        let mut moved = false;
        while io.active() && io.now_ms() < io.deadline_ms() {
            let shown = io.read();
            if let Some(ref shown_prompt) = shown {
                if let Some(steps) = shown_prompt.native_steps.as_ref() {
                    if steps.identity == form.identity && steps.index == expected {
                        previous = shown_prompt.clone();
                        index = expected;
                        moved = true;
                        break;
                    }
                    if steps.identity != form.identity
                        || steps.index != index
                        || shown_prompt.prompt.id != previous.prompt.id
                    {
                        return None;
                    }
                } else if shown_prompt.prompt.agent == "omp" {
                    let call_changed = shown_prompt.omp_call.is_some()
                        && shown_prompt.omp_call != initial.omp_call;
                    let labels_changed =
                        shown_prompt
                            .prompt
                            .steps
                            .as_ref()
                            .is_some_and(|shown_steps| {
                                let shown_labels: Vec<&str> =
                                    shown_steps.iter().map(|s| s.label.as_str()).collect();
                                let initial_labels: Option<Vec<&str>> = initial
                                    .prompt
                                    .steps
                                    .as_ref()
                                    .map(|st| st.iter().map(|s| s.label.as_str()).collect());
                                initial_labels.as_deref() != Some(shown_labels.as_slice())
                            });
                    if call_changed || labels_changed {
                        return None;
                    }
                }
            }
            let sleep_for = 50u64.min(io.deadline_ms().saturating_sub(io.now_ms()));
            io.sleep_ms(sleep_for);
        }
        if !moved {
            return None;
        }
    }

    if io.active() { Some(previous) } else { None }
}
