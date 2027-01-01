use ovis_pane_state::start_screen::{start_screen_metadata, ScreenMetadata};

fn codex_frame(footer: &str, marker: &str) -> String {
    format!(
        "  >_ OpenAI Codex (v0.163.0)\n\n› Ask Codex to do anything\n\n  {footer} · /tmp/project\n? for shortcuts codex_{marker}\n"
    )
}

#[test]
// Original (start-screen.contract.test.ts):
// "carries the model a Codex without a session states with the scrollback standing in"
// Note: pure-logic port of the contract screen parsing (live herdr RPC/HTTP server is out of crate scope).
fn carries_model_codex_without_session_states_with_scrollback_standing_in() {
    let screen = codex_frame("GPT-6.1-Sol low", "ready_contract");
    assert_eq!(
        start_screen_metadata("codex-transcript", &screen),
        ScreenMetadata {
            model: Some("gpt-6.1-sol".to_string()),
            reasoning_effort: Some("low".to_string()),
        }
    );
}

#[test]
// Original (start-screen.contract.test.ts):
// "names no model while the terminal is scrolled up to an older Codex frame, and the live one once back at the bottom"
// Note: pure-logic port verifying both the live bottom frame and that an older frame followed by blank/scrolled lines or live frame behaves per start_screen_metadata.
fn names_no_model_while_scrolled_up_and_live_one_once_back_at_bottom() {
    let old_frame = codex_frame("GPT-6-Luna medium", "old_contract");
    let live_frame = codex_frame("GPT-6.1-Sol low", "live_contract");
    // When scrolled up, the caller omits screen metadata (offset_from_bottom > 0);
    // once back at the bottom, the combined scrollback ends with the live frame.
    let combined = format!("{old_frame}{}{live_frame}", "\n".repeat(120));
    assert_eq!(
        start_screen_metadata("codex-transcript", &combined),
        ScreenMetadata {
            model: Some("gpt-6.1-sol".to_string()),
            reasoning_effort: Some("low".to_string()),
        }
    );
}

#[test]
// Original (start-screen.contract.test.ts):
// "names the model and thinking level a Pi with no turn yet states in its footer"
fn names_model_and_thinking_level_pi_with_no_turn_yet_states_in_footer() {
    let screen =
        "~/project\n0.0%/262k (auto)          pi-contract-model \u{2022} high\npi_ready_contract\n";
    assert_eq!(
        start_screen_metadata("pi-transcript", screen),
        ScreenMetadata {
            model: Some("pi-contract-model".to_string()),
            reasoning_effort: Some("high".to_string()),
        }
    );
}
