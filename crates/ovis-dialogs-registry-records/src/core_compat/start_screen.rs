use std::sync::OnceLock;

use regex::Regex;

use crate::core_compat::shared::cached_regex;

pub use ovis_pane_state::start_screen::{
    AGY_TASKS_SUFFIX_PATTERN, ScreenMetadata as StartScreenMetadata, start_screen_metadata,
};

pub fn agy_tasks_suffix_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, AGY_TASKS_SUFFIX_PATTERN)
}
