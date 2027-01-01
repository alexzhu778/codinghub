#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod agy;
pub mod claude;
pub mod codex;
pub mod glob;
pub mod omp;
pub mod opencode;
pub mod pi;
pub mod skill_ignore;
pub mod toml;
pub mod types;
pub mod unicode_nfkc;
pub mod walk;
pub mod yaml;

pub use skill_ignore::SkillIgnore;
pub use types::{
    AgentCommandContext, AgentCommandSource, CommandForm, CommandFormMatch, CommandInteraction,
    CommandOrigin, CommandProvenance, CommandShadows, CommandSource, CommandTransport,
    CommandTrigger, CommandVisibility, PinVersion, ProcessRoots, SlashCommand, agent_source,
    builtin_commands, pane_commands,
};
