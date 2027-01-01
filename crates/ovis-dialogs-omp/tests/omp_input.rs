use ovis_dialogs_omp::omp_input::{parse_gjc_suggestion, parse_omp_suggestion};
use regex::Regex;

const RESET: &str = "\x1b[0m";

fn fg(r: u8, g: u8, b: u8) -> String {
    format!("\x1b[38;2;{r};{g};{b}m")
}

// ===========================================================================
// describe("gjc's suggested next prompt")
// ===========================================================================

fn gjc_border() -> String {
    fg(255, 59, 48)
}

fn gjc_dim() -> String {
    fg(111, 71, 67)
}

fn gjc_top() -> String {
    format!("{RESET}{}╭{}╮{RESET} ", gjc_border(), "─".repeat(116))
}

fn gjc_bottom() -> String {
    format!("{RESET}{}╰{}╯{RESET} ", gjc_border(), "─".repeat(116))
}

fn gjc_row(input: &str) -> String {
    let ansi_re = Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("re");
    let shown = ansi_re.replace_all(input, "");
    let width = 40usize;
    let shown_len = shown.encode_utf16().count();
    let pad = width.saturating_sub(shown_len);
    format!(
        "{RESET}{}│ {RESET}{}>{RESET} {input}{}{RESET}{} │{RESET} ",
        gjc_border(),
        fg(255, 106, 61),
        " ".repeat(pad),
        gjc_border()
    )
}

fn gjc_ghost(text: &str) -> String {
    format!("{RESET}{}{text}{RESET}", gjc_dim())
}

fn gjc_screen(box_lines: &[String]) -> String {
    let mut lines = vec![
        " 다 끝났습니다. 테스트도 모두 통과했어요.".to_string(),
        String::new(),
        format!(
            "{RESET}{}\x1b[48;2;42;21;21m {RESET}{}\x1b[48;2;42;21;21m⬢ opus-5.5 · ◕ high · {RESET}{}\x1b[48;2;42;21;21m3.4%{RESET}",
            fg(255, 231, 220),
            fg(255, 106, 61),
            fg(125, 211, 199)
        ),
    ];
    lines.extend_from_slice(box_lines);
    lines.push(String::new());
    lines.join("\r\n")
}

// Original: "reads the ghost text in the empty box"
#[test]
fn gjc_reads_ghost_text_in_empty_box() {
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&gjc_ghost("커밋하고 PR 올려줘")),
            gjc_bottom(),
        ])),
        Some("커밋하고 PR 올려줘".to_string())
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&gjc_ghost("run the tests again")),
            gjc_bottom(),
        ])),
        Some("run the tests again".to_string())
    );
    let ascii = |input: &str| {
        gjc_row(input)
            .replacen("│ ", "| ", 1)
            .replacen(" │", " |", 1)
    };
    let ascii_border = format!("+{}+", "-".repeat(116));
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            ascii_border.clone(),
            ascii(&gjc_ghost("run the tests again")),
            ascii_border,
        ])),
        Some("run the tests again".to_string())
    );
}

// Original: "past gjc's own cursor, drawn when the hardware cursor is off"
#[test]
fn gjc_past_own_blinking_cursor() {
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&format!(
                "\x1b[5m▏{RESET}{}",
                gjc_ghost("run the tests again")
            )),
            gjc_bottom(),
        ])),
        Some("run the tests again".to_string())
    );
}

// Original: "nothing while text is typed, for the placeholder, or for an empty box"
#[test]
fn gjc_nothing_for_typed_placeholder_or_empty() {
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row("hello typed text"),
            gjc_bottom(),
        ])),
        None
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&format!("hello {}", gjc_ghost("typed text"))),
            gjc_bottom(),
        ])),
        None
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&gjc_ghost(
                "Type your message... ⌥↩: Queue (busy) · ⌃C: Clear"
            )),
            gjc_bottom(),
        ])),
        None
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[gjc_top(), gjc_row(""), gjc_bottom()])),
        None
    );
}

// Original: "nothing for a colored glyph alone: gjc's microphone while it records speech is no prompt"
#[test]
fn gjc_nothing_for_colored_glyph_alone() {
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&format!("{}🎤{RESET}", fg(200, 40, 40))),
            gjc_bottom(),
        ])),
        None
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&gjc_ghost("●")),
            gjc_bottom(),
        ])),
        None
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&gjc_ghost("계속")),
            gjc_bottom(),
        ])),
        Some("계속".to_string())
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&gjc_ghost("2")),
            gjc_bottom(),
        ])),
        Some("2".to_string())
    );
}

// Original: "nothing for a suggestion cut short at the box's edge: only part of it would go into the box"
#[test]
fn gjc_nothing_for_truncated_suggestion() {
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&gjc_ghost(
                "공통 규칙이랑 화면 줄 수정 커밋하고, 새 강의 몇 개로 한 번씩만 돌려서 원…"
            )),
            gjc_bottom(),
        ])),
        None
    );
}

// Original: "only the box that ends the screen, with one row"
#[test]
fn gjc_only_single_row_box_ending_screen() {
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&gjc_ghost("first row")),
            gjc_row(&gjc_ghost("second row")),
            gjc_bottom(),
        ])),
        None
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&gjc_ghost("run the tests")),
            gjc_bottom(),
            "  /review  Review the changes".to_string(),
        ])),
        None
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_row(&gjc_ghost("run the tests")),
            gjc_bottom(),
        ])),
        None
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_ghost("│ > run the tests │"),
            gjc_bottom(),
        ])),
        None
    );
}

// Original: "a suggestion with a character outside the BMP"
#[test]
fn gjc_suggestion_outside_bmp() {
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&gjc_ghost("🚀 ship it, 𠮷野家 다음")),
            gjc_bottom(),
        ])),
        Some("🚀 ship it, 𠮷野家 다음".to_string())
    );
}

// Original: "a typed `|` or `▏` is no cursor: it does not blink"
#[test]
fn gjc_typed_bar_is_no_cursor() {
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&format!("|{}", gjc_ghost("continue"))),
            gjc_bottom(),
        ])),
        None
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&format!("▏{}", gjc_ghost("continue"))),
            gjc_bottom(),
        ])),
        None
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&gjc_ghost("▏continue")),
            gjc_bottom(),
        ])),
        Some("▏continue".to_string())
    );
}

// Original: "colors in their colon form, and a background whose channels look like codes"
#[test]
fn gjc_colon_colors_and_background_channels() {
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&format!("\x1b[38:2::111:71:67mrun the tests{RESET}")),
            gjc_bottom(),
        ])),
        Some("run the tests".to_string())
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&format!("\x1b[48:2::0:7:2mhello typed{RESET}")),
            gjc_bottom(),
        ])),
        None
    );
    assert_eq!(
        parse_gjc_suggestion(&gjc_screen(&[
            gjc_top(),
            gjc_row(&format!("\x1b[48;2;0;7;2mhello typed{RESET}")),
            gjc_bottom(),
        ])),
        None
    );
}

// ===========================================================================
// describe("omp's predicted next prompt")
// ===========================================================================

fn omp_status() -> String {
    format!(
        " {}π{RESET} {}>{RESET} {}◒ GPT-6.1 Sol{RESET} {}>{RESET} {}─2%{RESET}{}{}{RESET}",
        fg(107, 114, 128),
        fg(42, 48, 56),
        fg(0, 180, 255),
        fg(42, 48, 56),
        fg(0, 180, 255),
        fg(42, 48, 56),
        "─".repeat(40)
    )
}

fn omp_band(input: &str) -> String {
    format!(
        "{RESET}{}╰─ {RESET}{input}{}",
        fg(0, 180, 255),
        " ".repeat(60)
    )
}

fn dark_dim() -> String {
    fg(95, 102, 115)
}

fn light_dim() -> String {
    fg(118, 118, 118)
}

fn omp_screen(composer: &[String]) -> String {
    let mut lines = vec![
        " Done: the tests pass and the branch is pushed.".to_string(),
        String::new(),
    ];
    lines.extend_from_slice(composer);
    lines.push(String::new());
    lines.join("\r\n")
}

// Original: "reads the prediction in the empty composer, over a dark or a light background"
#[test]
fn omp_reads_prediction_dark_or_light() {
    let status = omp_status();
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("{}open the PR{RESET}", dark_dim())),
        ])),
        Some("open the PR".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("{}그럼 다음 단계는 뭐야?{RESET}", light_dim())),
        ])),
        Some("그럼 다음 단계는 뭐야?".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status,
            omp_band(&format!("\x1b[38;5;242mopen the PR{RESET}")),
        ])),
        Some("open the PR".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            String::new(),
            omp_band(&format!("{}open the PR{RESET}", dark_dim())),
        ])),
        Some("open the PR".to_string())
    );
}

// Original: "past omp's own cursor, drawn steady when the hardware cursor is off"
#[test]
fn omp_past_own_steady_cursor() {
    let status = omp_status();
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("▏{}open the PR{RESET}", dark_dim())),
        ])),
        Some("open the PR".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("\x1b[7m \x1b[0m{}open the PR{RESET}", dark_dim())),
        ])),
        Some("open the PR".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status,
            omp_band(&format!("|{}open the PR{RESET}", dark_dim())),
        ])),
        None
    );
}

// Original: "in the other composer shapes"
#[test]
fn omp_in_other_composer_shapes() {
    let status = omp_status();
    let rule = format!("{}{}{RESET}", fg(61, 66, 74), "─".repeat(118));
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            format!(
                "{}╭─ π > GPT-6.1 Sol {}╮{RESET}",
                fg(61, 66, 74),
                "─".repeat(90)
            ),
            format!(
                "{}╰─ {RESET}{}open the PR{RESET}{}{}─╯{RESET}",
                fg(61, 66, 74),
                dark_dim(),
                " ".repeat(80),
                fg(61, 66, 74)
            ),
        ])),
        Some("open the PR".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            rule.clone(),
            format!(
                "{}❯ {RESET}{}open the PR{RESET}",
                fg(0, 180, 255),
                dark_dim()
            ),
            rule.clone(),
            status.clone(),
        ])),
        Some("open the PR".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            rule.clone(),
            format!("{}open the PR{RESET}", dark_dim()),
            rule,
            status,
        ])),
        Some("open the PR".to_string())
    );
}

// Original: "a pi prediction that begins like another shape's gutter keeps it (#3643)"
#[test]
fn omp_pi_prediction_keeps_leading_gutter_like_prefix() {
    let status = omp_status();
    let rule = format!("{}{}{RESET}", fg(61, 66, 74), "─".repeat(118));
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            rule.clone(),
            format!("{}| continue{RESET}", dark_dim()),
            rule.clone(),
            status.clone(),
        ])),
        Some("| continue".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            rule.clone(),
            format!("\x1b[38;5;244m❯ {RESET}\x1b[38;5;244mopen the PR{RESET}"),
            rule.clone(),
            status.clone(),
        ])),
        Some("open the PR".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            rule.clone(),
            format!(
                "\x1b[38;5;244m❯ {RESET}{}\x1b[38;5;244mShift+Tab effort{RESET}",
                " ".repeat(80)
            ),
            rule.clone(),
            status.clone(),
        ])),
        None
    );
    for cap in ["+ ", "▐ ", "▎ ", "╰─ "] {
        assert_eq!(
            parse_omp_suggestion(&omp_screen(&[
                rule.clone(),
                format!("{}{cap}check the diff{RESET}", dark_dim()),
                rule.clone(),
                status.clone(),
            ])),
            Some(format!("{cap}check the diff")),
            "{cap}"
        );
    }
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            format!(
                "{}╭─ π > GPT-6.1 Sol {}╮{RESET}",
                fg(61, 66, 74),
                "─".repeat(90)
            ),
            format!(
                "{}│ {RESET}{}open the PR{RESET}",
                fg(61, 66, 74),
                dark_dim()
            ),
            format!("{}╰{}╯{RESET}", fg(61, 66, 74), "─".repeat(116)),
        ])),
        Some("open the PR".to_string())
    );
}

// Original: "nothing while text is typed: omp paints it in its contrast-safe fallback for the theme's text"
#[test]
fn omp_nothing_while_text_is_typed() {
    let status = omp_status();
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("{}hello typed text{RESET}", fg(229, 229, 231))),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("{}hello typed text{RESET}", fg(0, 0, 0))),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("\x1b[38;5;254mhello typed text{RESET}")),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[status.clone(), omp_band("hello typed text")])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status,
            omp_band(&format!(
                "{}open {RESET}{}the PR{RESET}",
                fg(229, 229, 231),
                dark_dim()
            )),
        ])),
        None
    );
}

// Original: "nothing for the empty composer's right-aligned hint, or an empty composer"
#[test]
fn omp_nothing_for_right_aligned_hint_or_empty() {
    let status = omp_status();
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!(
                "{}{}⇧⇥{RESET} {}effort{RESET}",
                " ".repeat(70),
                fg(0, 180, 255),
                dark_dim()
            )),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[status, omp_band("")])),
        None
    );
}

// Original: "nothing for a prediction cut short at the row's edge"
#[test]
fn omp_nothing_for_truncated_prediction() {
    let status = omp_status();
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status,
            omp_band(&format!(
                "{}update the changelog, then open the PR and ask for a rev…{RESET}",
                dark_dim()
            )),
        ])),
        None
    );
}

// Original: "nothing for typed text in a theme's own text color, a named color, or a custom theme's color"
#[test]
fn omp_nothing_for_theme_named_or_custom_colors() {
    let status = omp_status();
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("{}hello typed text{RESET}", fg(166, 172, 205))),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("{}hello typed text{RESET}", fg(205, 214, 244))),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("\x1b[90mhello typed text{RESET}")),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("{}hello typed text{RESET}", fg(80, 100, 119))),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("\x1b[1m{}/skill:review{RESET}", fg(126, 87, 194))),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("\x1b[38;5;60mhello typed text{RESET}")),
        ])),
        None
    );
    for cell in [59u8, 248u8] {
        assert_eq!(
            parse_omp_suggestion(&omp_screen(&[
                status.clone(),
                omp_band(&format!(
                    "\x1b[38;5;{cell}m\x1b[1m◆ opus-5.5\x1b[22m\x1b[39m{RESET}"
                )),
            ])),
            None
        );
        assert_eq!(
            parse_omp_suggestion(&omp_screen(&[
                status.clone(),
                omp_band(&format!("\x1b[38;5;{cell}mopen the PR{RESET}")),
            ])),
            Some("open the PR".to_string())
        );
    }
}

// Original: "nothing for a queue draft's header, drawn in the same dim over the draft's blank first row"
#[test]
fn omp_nothing_for_queue_draft_header() {
    let status = omp_status();
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("{}Queueing ➤{RESET}", dark_dim())),
            "   ".to_string(),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status,
            omp_band(&format!("{}Queueing \u{f054}{RESET}", dark_dim())),
        ])),
        None
    );
}

// Original: "a prediction with a character outside the BMP"
#[test]
fn omp_prediction_outside_bmp() {
    let status = omp_status();
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status,
            omp_band(&format!("{}🚀 ship it, 𠮷野家 다음{RESET}", dark_dim())),
        ])),
        Some("🚀 ship it, 𠮷野家 다음".to_string())
    );
}

// Original: "a typed `|` or `▏` is no cursor: omp paints it in its text color"
#[test]
fn omp_typed_bar_is_no_cursor() {
    let status = omp_status();
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!(
                "{}|{RESET}{}continue{RESET}",
                fg(229, 229, 231),
                dark_dim()
            )),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!(
                "{}▏{RESET}{}continue{RESET}",
                fg(229, 229, 231),
                dark_dim()
            )),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("{}▏continue{RESET}", fg(229, 229, 231))),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("{}▏continue{RESET}", dark_dim())),
        ])),
        Some("▏continue".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status,
            omp_band(&format!("|{}continue{RESET}", dark_dim())),
        ])),
        None
    );
}

// Original: "colors in their colon form"
#[test]
fn omp_colors_in_colon_form() {
    let status = omp_status();
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("\x1b[38:2::95:102:115mopen the PR{RESET}")),
        ])),
        Some("open the PR".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("\x1b[38:2:95:102:115mopen the PR{RESET}")),
        ])),
        Some("open the PR".to_string())
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("\x1b[38:2::229:229:231mhello typed text{RESET}")),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status,
            omp_band(&format!(
                "{}\x1b[4:3m\x1b[58:2::255:95:95mhelo\x1b[4:0m\x1b[59m{RESET}",
                fg(229, 229, 231)
            )),
        ])),
        None
    );
}

// Original: "only a composer that ends the screen"
#[test]
fn omp_only_composer_ending_screen() {
    let status = omp_status();
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status.clone(),
            omp_band(&format!("{}open the PR{RESET}", dark_dim())),
            "  /review  Review the changes".to_string(),
        ])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[format!("{}open the PR{RESET}", dark_dim())])),
        None
    );
    assert_eq!(
        parse_omp_suggestion(&omp_screen(&[
            status,
            format!("{}open the PR{RESET}", dark_dim()),
        ])),
        None
    );
}
