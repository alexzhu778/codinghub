use std::sync::Arc;

use crate::shared::{AnswerStep, ParsedPrompt, key};

pub type ReadScreenFn = Arc<dyn Fn(&str) -> Option<ParsedPrompt> + Send + Sync>;
pub type RowIdentityFn = Arc<dyn Fn(&ParsedPrompt, isize, usize) -> Option<String> + Send + Sync>;

#[derive(Clone)]
pub struct InteractionPlan {
    pub cursor: isize,
    /// Tabs sent so far: each flips a switch beside the rows (Claude's Ultracode), and moves no cursor.
    pub toggles: usize,
    parsed: ParsedPrompt,
    seen: ParsedPrompt,
    read_fn: ReadScreenFn,
    sequences: Vec<Vec<AnswerStep>>,
    row_identity_fn: RowIdentityFn,
}

impl std::fmt::Debug for InteractionPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InteractionPlan")
            .field("cursor", &self.cursor)
            .field("toggles", &self.toggles)
            .field("sequences", &self.sequences)
            .finish()
    }
}

impl InteractionPlan {
    pub fn moves(&self, answer: usize) -> Vec<AnswerStep> {
        match self.sequences.get(answer) {
            Some(seq) if seq.len() > 1 => seq[..seq.len() - 1].to_vec(),
            _ => Vec::new(),
        }
    }

    pub fn matches(&mut self, screen: &str) -> bool {
        let Some(shown) = (self.read_fn)(screen) else {
            return false;
        };
        let shown_id = (self.row_identity_fn)(&shown, shown.selected_index, 0);
        let expected_id = (self.row_identity_fn)(&self.parsed, self.cursor, self.toggles);
        if shown_id != expected_id {
            return false;
        }
        self.seen = shown;
        true
    }

    pub fn commit(&self, answer: usize) -> AnswerStep {
        let step = self
            .sequences
            .get(answer)
            .and_then(|seq| seq.last())
            .cloned()
            .unwrap_or_else(AnswerStep::pick);
        if step.pick == Some(true) {
            self.seen
                .row_key
                .as_ref()
                .and_then(|rk| rk.clone())
                .unwrap_or_else(AnswerStep::pick)
        } else {
            step
        }
    }

    pub fn terminal_fallback(&self, answer: usize) -> bool {
        self.commit(answer).pick == Some(true)
    }
}

pub fn picker_plan(
    parsed: ParsedPrompt,
    read: impl Fn(&str) -> Option<ParsedPrompt> + Send + Sync + 'static,
    sequences: Vec<Vec<AnswerStep>>,
    row_identity: impl Fn(&ParsedPrompt, isize, usize) -> Option<String> + Send + Sync + 'static,
) -> InteractionPlan {
    let cursor = parsed.selected_index;
    let seen = parsed.clone();
    InteractionPlan {
        cursor,
        toggles: 0,
        parsed,
        seen,
        read_fn: Arc::new(read),
        sequences,
        row_identity_fn: Arc::new(row_identity),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionOutcome {
    Answered,
    PromptChanged,
}

pub trait InteractionIo {
    fn reread_moves(&self) -> bool;
    fn read(&mut self) -> Option<String>;
    fn send(&mut self, step: &AnswerStep, commit: bool);
    fn active(&self) -> bool;
    fn cancelled(&self) -> bool;
}

pub fn execute_interaction_plan(
    plan: &mut InteractionPlan,
    answer: usize,
    io: &mut dyn InteractionIo,
) -> ExecutionOutcome {
    let mut walked = false;
    let steps = plan.moves(answer);
    for step in &steps {
        if !io.active() {
            return ExecutionOutcome::PromptChanged;
        }
        if walked && io.reread_moves() {
            let Some(screen) = io.read() else {
                return ExecutionOutcome::PromptChanged;
            };
            if !plan.matches(&screen) {
                return ExecutionOutcome::PromptChanged;
            }
        }
        io.send(step, false);
        if let Some(keys) = &step.keys {
            for k in keys {
                if k == key::DOWN || k == key::RIGHT {
                    plan.cursor += 1;
                } else if k == key::UP || k == key::LEFT {
                    plan.cursor = (plan.cursor - 1).max(0);
                } else if k == key::TAB {
                    plan.toggles += 1;
                }
            }
        }
        walked = true;
    }

    let Some(screen) = io.read() else {
        return ExecutionOutcome::PromptChanged;
    };
    if !plan.matches(&screen) || !io.active() || io.cancelled() || plan.terminal_fallback(answer) {
        return ExecutionOutcome::PromptChanged;
    }
    let commit_step = plan.commit(answer);
    io.send(&commit_step, true);
    ExecutionOutcome::Answered
}
