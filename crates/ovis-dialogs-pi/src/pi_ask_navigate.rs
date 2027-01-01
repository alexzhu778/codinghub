use crate::core_compat::shared::{ParsedPrompt, TabIdentity, key};

/// How long a tab lit over the question it left must stay so before it counts: two tabs may ask the same.
pub const SAME_QUESTION_SETTLE_MS: u64 = 150;

pub trait NavigateIo {
    fn read(&mut self) -> Option<ParsedPrompt>;
    fn send(&mut self, key_name: &str, from: &dyn Fn(&ParsedPrompt, bool) -> bool);
    fn active(&self) -> bool;
    fn now_ms(&self) -> u64;
    fn deadline_ms(&self) -> u64;
    fn sleep_ms(&mut self, ms: u64);
}

fn question_of(prompt: &ParsedPrompt) -> String {
    serde_json::to_string(&(
        prompt.prompt.kind,
        &prompt.prompt.question,
        &prompt.prompt.options,
    ))
    .unwrap_or_default()
}

pub fn navigate_pi_ask(
    initial: &ParsedPrompt,
    target: isize,
    io: &mut dyn NavigateIo,
) -> Option<ParsedPrompt> {
    navigate_pi_ask_with_tabs(initial, target, io, |prompt| prompt.pi_ask_form.as_ref())
}

pub fn navigate_pi_ask_with_tabs<F>(
    initial: &ParsedPrompt,
    target: isize,
    io: &mut dyn NavigateIo,
    tabs_of: F,
) -> Option<ParsedPrompt>
where
    F: Fn(&ParsedPrompt) -> Option<&TabIdentity>,
{
    let form = tabs_of(initial)?.clone();
    if target < 0 {
        return None;
    }
    let target_idx = target as usize;
    if target_idx == form.index {
        return None;
    }
    let can_nav = initial
        .prompt
        .steps
        .as_ref()
        .and_then(|steps| steps.get(target_idx))
        .and_then(|step| step.can_navigate)
        .unwrap_or(false);
    if !can_nav {
        return None;
    }

    let mut previous = initial.clone();
    let mut is_initial = true;
    let mut index = form.index;

    while index != target_idx {
        if !io.active() || io.now_ms() >= io.deadline_ms() {
            return None;
        }
        let mut before = io.read();
        while before.is_some()
            && before.as_ref().and_then(&tabs_of).is_none()
            && initial.claude_tabs.is_some()
            && io.active()
            && io.now_ms() < io.deadline_ms()
        {
            let sleep_for = 50u64.min(io.deadline_ms().saturating_sub(io.now_ms()));
            io.sleep_ms(sleep_for);
            before = io.read();
        }
        let before = before?;
        let before_tabs = tabs_of(&before)?;
        if before_tabs.identity != form.identity
            || before_tabs.index != index
            || (is_initial && before.prompt.id != initial.prompt.id)
            || !io.active()
        {
            return None;
        }
        previous = before;
        is_initial = false;

        let direction: isize = if target_idx > index { 1 } else { -1 };
        let at = index;
        let left_id = previous.prompt.id.clone();
        let form_identity = form.identity.clone();
        let key_name = if direction == 1 {
            key::RIGHT
        } else {
            key::LEFT
        };
        io.send(key_name, &|shown, active| {
            tabs_of(shown).is_some_and(|t| t.identity == form_identity && t.index == at)
                && shown.prompt.id == left_id
                && active
        });

        let expected = (index as isize + direction) as usize;
        let mut moved = false;
        let mut lit_over_old: Option<u64> = None;

        while io.active() && io.now_ms() < io.deadline_ms() {
            let shown = io.read()?;
            let Some(tabs) = tabs_of(&shown) else {
                initial.claude_tabs.as_ref()?;
                let sleep_for = 50u64.min(io.deadline_ms().saturating_sub(io.now_ms()));
                io.sleep_ms(sleep_for);
                continue;
            };
            if tabs.identity != form.identity {
                return None;
            }
            if tabs.index == expected {
                let first_lit = *lit_over_old.get_or_insert_with(|| io.now_ms());
                if question_of(&shown) != question_of(&previous)
                    || io.now_ms().saturating_sub(first_lit) >= SAME_QUESTION_SETTLE_MS
                {
                    previous = shown;
                    index = expected;
                    moved = true;
                    break;
                }
                let sleep_for = 50u64.min(io.deadline_ms().saturating_sub(io.now_ms()));
                io.sleep_ms(sleep_for);
                continue;
            }
            lit_over_old = None;
            if tabs.index != index || shown.prompt.id != previous.prompt.id {
                return None;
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
