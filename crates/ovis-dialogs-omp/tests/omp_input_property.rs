use ovis_dialogs_omp::omp_input::parse_omp_suggestion;

// Original: "a dim Claude-style gutter never turns an empty input's right-aligned hint into a prediction (#3714)"
#[test]
fn dim_claude_gutter_never_turns_right_aligned_hint_into_prediction() {
    let reset = "\x1b[0m";
    let dim = "\x1b[38;5;244m";
    for spaces in 40usize..=125usize {
        let rule = format!("\x1b[38;2;61;66;74m{}{reset}", "─".repeat(spaces + 20));
        let status = format!(
            " \x1b[38;2;107;114;128mπ{reset} > ◒ GPT-6.1 Sol > ─2%{}",
            "─".repeat(40)
        );
        let prompt = format!(
            "{dim}❯ {reset}{}{dim}Shift+Tab effort{reset}",
            " ".repeat(spaces)
        );
        let screen = ["The tests passed.", "", &rule, &prompt, &rule, &status, ""].join("\r\n");
        assert_eq!(parse_omp_suggestion(&screen), None, "spaces={spaces}");
    }
}
