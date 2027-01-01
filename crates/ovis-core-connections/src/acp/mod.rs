//! ACP keeper client session state machine (`server/acp/client.ts`).

pub mod client;
pub mod messages;
pub mod question_form;
pub mod questions;

pub use client::{
    ANSWER_TIMEOUT_MS, AcpMode, AcpStatus, AnswerHandle, AnswerOutcome, BACKOFF_MS,
    ConversationDeltaEvent, InitialPermissions, KeeperClient, KeeperClientOptions, KeeperLiveness,
    KeeperTransport, PlanStep, PromptInput, ReadyHandle, RequestId, SUBMIT_RECEIPT_TIMEOUT_MS,
    SessionError, TOOL_CALLS_KEPT, Usage, UsageCost,
};
pub use messages::{
    AcpApproval, AcpOption, AcpToolCall, AcpTurn, AnnouncedToolCall, Message, ParsedLine, Row,
    build_approval, parse_line,
};
pub use question_form::{
    QuestionAudience, QuestionChoice, QuestionField, ValidatedQuestionForm, has_question_forms,
    question_form, showable,
};
pub use questions::{
    CurrentQuestion, KeeperQuestions, QUESTION_WINDOW_MS, QuestionInput, QuestionOutcome,
    QuestionReply, QuestionResponseStep,
};
