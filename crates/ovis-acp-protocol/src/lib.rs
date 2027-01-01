#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod answers;
pub mod messages;
pub mod model_choices;
pub mod requests;

pub use answers::{AnswerHandle, AnswerOutcome, AnswerStart, KeeperAnswers, ANSWER_TIMEOUT_MS};
pub use messages::{
    approval, parse_line, record, text, AcpApproval, AcpOption, AcpToolCall, AcpTurn,
    AnnouncedToolCall, KeeperError, ParsedLine, Row,
};
pub use model_choices::{
    choices, listed_models, model_selects, select_option, ModelSelects, PaneModelChoice,
    SelectOption,
};
pub use requests::{
    CallStatus, KeeperRequests, RequestOutcome, RequestStart, SubmitOutcome, SUBMIT_TIMEOUT_MS,
};
