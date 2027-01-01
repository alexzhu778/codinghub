//! Port of `server/acp/question-form.ts`.
//!
//! Directly re-exports the baseline 9-engine implementation from
//! [`ovis_core_connections::acp::question_form`] (`claude`, `codex`, `opencode`, `agy`;
//! unsupported `gjc` pruned).

pub use ovis_core_connections::acp::question_form::{
    QuestionAudience, QuestionChoice, QuestionField, ValidatedQuestionForm, has_question_forms,
    question_form, showable,
};
