pub const PASTE_START: &str = "\x1b[200~";
pub const PASTE_END: &str = "\x1b[201~";

/// Whether `text` is a multi-line paste that needs bracketed paste framing on a mirrored pane.
pub fn needs_mirror_paste(text: &str) -> bool {
    let has_multiline = text
        .as_bytes()
        .windows(2)
        .any(|w| (w[0] == b'\r' || w[0] == b'\n') && w[1] != b'\r' && w[1] != b'\n');
    has_multiline && !text.contains(PASTE_START) && !text.contains(PASTE_END)
}

/// Frames multi-line pasted text in bracketed paste markers when an agent runs in the mirrored pane.
pub fn mirror_input<E>(
    text: &str,
    pane_agent: impl FnOnce() -> Result<Option<String>, E>,
) -> String {
    if !needs_mirror_paste(text) {
        return text.to_string();
    }
    match pane_agent() {
        Ok(Some(agent)) if !agent.is_empty() => format!("{PASTE_START}{text}{PASTE_END}"),
        _ => text.to_string(),
    }
}
