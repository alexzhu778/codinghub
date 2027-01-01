#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod claude_settings_file;
pub mod herdr_sidebar;
pub mod pane_tokens;
pub mod toml_parser;

pub use claude_settings_file::{
    DefaultFsOps, SettingsFileError, SettingsFsOps, agent_start_args, agent_start_args_with_ops,
    claude_settings_dir, is_inline_json, settings_file, settings_file_args, settings_file_with_ops,
    sha256_hex, try_settings_file_args,
};
pub use herdr_sidebar::{
    AgentRecord, HerdrSidebarConfig, MAX_CONFIG_BYTES, Machine, POLL_MS, PaneRecord,
    SessionSnapshot, Subscription, agent_row_tokens, decided_row_tokens, herdr_config_path,
    is_valid_agent_id, normalize_config_bom, read_herdr_config, reported_token_values,
    snapshot_without_hidden_tokens, without_hidden_tokens,
};
pub use pane_tokens::{
    AgentRowTokens, PaneTokenRule, PaneTokenSpec, ROLE_TOKEN, ascii_lower, is_background_role,
    is_valid_number, is_valid_pane_token_name, pane_token_rule_matches, pane_token_specs,
    pane_token_values,
};
pub use toml_parser::{TomlError, parse_toml};
