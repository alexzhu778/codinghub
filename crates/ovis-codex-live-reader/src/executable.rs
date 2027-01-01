//! Codex executable detection, option parsing, and conversation mode classification.
//!
//! Thin adapter delegating to [`ovis_launch_process_utils::codex_executable`] and
//! [`ovis_launch_process_utils::process_env`].

pub use ovis_launch_process_utils::codex_executable::{CodexConversationMode, is_codex_interpreter};

fn to_string_vec<S: AsRef<str>>(items: &[S]) -> Vec<String> {
    items.iter().map(|s| s.as_ref().to_owned()).collect()
}

/// Returns `true` if `argv` represents a direct Codex binary or an interpreter launching Codex.
#[must_use]
pub fn is_codex_executable<S: AsRef<str>>(argv: &[S]) -> bool {
    ovis_launch_process_utils::codex_executable::is_codex_executable(&to_string_vec(argv))
}

/// Returns the index where Codex's own arguments start in `argv`, or `None` if not Codex.
#[must_use]
pub fn codex_args_at<S: AsRef<str>>(argv: &[S]) -> Option<usize> {
    ovis_launch_process_utils::codex_executable::codex_args_at(&to_string_vec(argv))
}

/// Returns the value of a long CLI option before the `--` end-of-options marker.
#[must_use]
pub fn option_value<S: AsRef<str>>(argv: &[S], name: &str) -> Option<String> {
    ovis_launch_process_utils::codex_executable::option_value(&to_string_vec(argv), name)
}

/// Returns the `--listen` socket of a `codex app-server` invocation, if present.
#[must_use]
pub fn codex_app_server_socket<S: AsRef<str>>(argv: &[S]) -> Option<String> {
    ovis_launch_process_utils::codex_executable::codex_app_server_socket(&to_string_vec(argv))
}

/// Classifies a process argv into its `CodexConversationMode`.
#[must_use]
pub fn codex_conversation_mode<S: AsRef<str>>(argv: Option<&[S]>) -> CodexConversationMode {
    let owned = argv.map(to_string_vec);
    ovis_launch_process_utils::codex_executable::codex_conversation_mode(owned.as_deref())
}

/// Returns `true` if `argv` carries `--remote` or `--remote=...` before `--`.
#[must_use]
pub fn is_remote_codex<S: AsRef<str>>(argv: &[S]) -> bool {
    let end = argv
        .iter()
        .position(|a| a.as_ref() == "--")
        .unwrap_or(argv.len());
    argv[..end]
        .iter()
        .any(|w| w.as_ref() == "--remote" || w.as_ref().starts_with("--remote="))
}

/// Returns `true` if `argv` is a `codex exec` or `codex e` invocation (`execRun` in `codex.ts`).
#[must_use]
pub fn is_exec_run<S: AsRef<str>>(argv: &[S]) -> bool {
    matches!(argv.get(1).map(AsRef::as_ref), Some("exec" | "e"))
}

/// Looks up `NAME=value` in a NUL-split environment array; returns `None` when absent or empty.
#[must_use]
pub fn env_entry<S: AsRef<str>>(entries: &[S], name: &str) -> Option<String> {
    ovis_launch_process_utils::process_env::env_entry(&to_string_vec(entries), name)
}
