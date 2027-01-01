//! 1:1 port of Ovis `server/opencode-skill-attach.test.ts`.

use ovis_grok_omp_acp_readers::error::ReaderError;
use ovis_grok_omp_acp_readers::opencode_skill_attach::{
    OPENCODE_SKILL_ACCEPT_KEY, OPENCODE_SKILL_ACCEPT_WAIT_MS, OPENCODE_SKILL_ROW_WAIT_MS,
    PromptPiece, SkillAttachIo, TypeWithSkillsResult, skill_accepted, skill_row_selected,
    skill_tokens, type_with_skills,
};
use regex::Regex;
use std::fs;
use std::path::Path;

const AGENT: &str = "                      ┃  Build · MiniMax M3.1 Flash Free OpenCode";
const MODEL_ONLY: &str = " ┃ MiniMax M3.1 Flash Free";

fn fixture(width: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(format!("opencode-autocomplete-2.0.32-skill-{width}.txt"));
    fs::read_to_string(p).unwrap()
}

fn ansi(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(format!("opencode-autocomplete-2.0.32-ansi-{name}.ansi"));
    fs::read_to_string(p).unwrap()
}

fn narrow(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(format!(
            "opencode-autocomplete-2.0.32-ansi-narrow-{name}.ansi"
        ));
    fs::read_to_string(p).unwrap()
}

fn strip_sgr(s: &str) -> String {
    let re = Regex::new(r"\x1b\[[0-9;:]*m").unwrap();
    re.replace_all(s, "").into_owned()
}

fn without_dropdown(screen: &str) -> String {
    let re = Regex::new(r"^ *┃ .* ┃$").unwrap();
    screen
        .split('\n')
        .filter(|line| !re.is_match(strip_sgr(line).trim_end()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn same_padding(screen: &str) -> String {
    screen.replace("\x1b[38;2;238;238;238m", "\x1b[38;2;255;255;255m")
}

fn accepted_two() -> String {
    ansi("accepted").replacen("@effect", "@effect-two", 1)
}

fn typed_two(screen: &str) -> String {
    let re = Regex::new(r"┃ {2}@effect$").unwrap();
    screen
        .split('\n')
        .map(|line| {
            if re.is_match(strip_sgr(line).trim_end()) {
                line.replacen("@effect", "@effect-two", 1)
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn accepted_variation(kind: &str) -> String {
    let screen = ansi("accepted");
    if kind == "redrawn agent" {
        screen.replacen("Build", " Build ", 1).replacen(
            "MiniMax M3.1 Flash Free",
            "another model",
            1,
        )
    } else if kind == "bordered content" {
        format!("┃ unrelated content ┃\n{screen}")
    } else {
        screen.replace("\x1b[1m", "")
    }
}

fn join_prompt(prompt: &[PromptPiece]) -> String {
    prompt
        .iter()
        .map(|p| match p {
            PromptPiece::Typed { typed } => typed.as_str(),
            PromptPiece::Pasted { pasted } => pasted.as_str(),
        })
        .collect()
}

struct MockPane<F> {
    writes: Vec<String>,
    clock: u64,
    screen_fn: F,
}

impl<F> MockPane<F>
where
    F: FnMut(&[String], &mut u64) -> String,
{
    fn new(screen_fn: F) -> Self {
        Self {
            writes: Vec::new(),
            clock: 0,
            screen_fn,
        }
    }
}

impl<F> SkillAttachIo for MockPane<F>
where
    F: FnMut(&[String], &mut u64) -> String,
{
    fn send_text(
        &mut self,
        text: &str,
        _allowed: &mut dyn FnMut() -> bool,
    ) -> Result<(), ReaderError> {
        self.writes.push(format!("text:{text}"));
        Ok(())
    }

    fn send_keys(
        &mut self,
        keys: &[&str],
        _allowed: &mut dyn FnMut() -> bool,
    ) -> Result<(), ReaderError> {
        self.writes.push(format!("keys:{}", keys.join(",")));
        Ok(())
    }

    fn screen(&mut self) -> Result<String, ReaderError> {
        Ok((self.screen_fn)(&self.writes, &mut self.clock))
    }

    fn wait(&mut self, ms: u64) {
        self.clock += ms;
    }

    fn now(&self) -> u64 {
        self.clock
    }
}

struct SimulatedInput<F> {
    writes: Vec<String>,
    clock: u64,
    input: String,
    entered: bool,
    before: String,
    after_tab: String,
    screen_after: F,
}

impl<F> SimulatedInput<F>
where
    F: FnMut(u64, &mut u64) -> String,
{
    fn new(screen_after: F, after_tab: &str, before: String) -> Self {
        Self {
            writes: Vec::new(),
            clock: 0,
            input: String::new(),
            entered: false,
            before,
            after_tab: after_tab.to_string(),
            screen_after,
        }
    }
}

impl<F> SkillAttachIo for SimulatedInput<F>
where
    F: FnMut(u64, &mut u64) -> String,
{
    fn send_text(
        &mut self,
        text: &str,
        _allowed: &mut dyn FnMut() -> bool,
    ) -> Result<(), ReaderError> {
        self.writes.push(format!("text:{text}"));
        let stripped = text.strip_prefix("\x1b[200~").unwrap_or(text);
        let stripped = stripped.strip_suffix("\x1b[201~").unwrap_or(stripped);
        self.input.push_str(stripped);
        Ok(())
    }

    fn send_keys(
        &mut self,
        keys: &[&str],
        _allowed: &mut dyn FnMut() -> bool,
    ) -> Result<(), ReaderError> {
        self.writes.push(format!("keys:{}", keys.join(",")));
        if keys.contains(&OPENCODE_SKILL_ACCEPT_KEY) {
            self.input = self.after_tab.clone();
        }
        if keys.contains(&"Enter") {
            self.entered = true;
        }
        Ok(())
    }

    fn screen(&mut self) -> Result<String, ReaderError> {
        let key_sent = self
            .writes
            .iter()
            .any(|w| w == &format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"));
        if key_sent {
            let now = self.clock;
            Ok((self.screen_after)(now, &mut self.clock))
        } else {
            Ok(self.before.clone())
        }
    }

    fn wait(&mut self, ms: u64) {
        self.clock += ms;
    }

    fn now(&self) -> u64 {
        self.clock
    }
}

fn run_default<IO: SkillAttachIo>(
    text: &str,
    skills: &[&str],
    io: &mut IO,
) -> Result<TypeWithSkillsResult, ReaderError> {
    type_with_skills(text, skills, || true, io, || Ok(()), |_| Ok(()))
}

// =========================================================================
// describe("skillRowSelected")
// =========================================================================

#[test]
fn skill_row_selected_finds_no_selection_without_colours() {
    // Original: "finds no selection in the recorded %s box of three rows without its colours"
    for width in ["narrow", "wide"] {
        assert!(!skill_row_selected(&fixture(width), "effect"));
    }
}

#[test]
fn skill_row_selected_reads_selected_row_from_colours() {
    // Original: "reads the selected row from the recorded screen's colours"
    assert_eq!(
        [
            skill_row_selected(&ansi("first-selected"), "effect"),
            skill_row_selected(&ansi("first-selected"), "effect-two"),
        ],
        [true, false]
    );
    assert_eq!(
        [
            skill_row_selected(&ansi("second-selected"), "effect"),
            skill_row_selected(&typed_two(&ansi("second-selected")), "effect-two"),
        ],
        [false, true]
    );
    assert_eq!(
        [
            skill_row_selected(&ansi("third-selected"), "effect"),
            skill_row_selected(&typed_two(&ansi("third-selected")), "effect-two"),
        ],
        [false, false]
    );
    assert!(!skill_row_selected(&ansi("closed"), "effect"));
}

#[test]
fn skill_row_selected_reads_narrow_40x24_recording() {
    // Original: "reads the selection and the accept the same way in the narrow (40x24) recording"
    assert_eq!(
        [
            skill_row_selected(&narrow("first-selected"), "effect"),
            skill_row_selected(&narrow("second-selected"), "effect"),
            skill_row_selected(&narrow("third-selected"), "effect"),
        ],
        [true, false, false]
    );
    assert!(skill_accepted(
        &narrow("accepted"),
        "effect",
        MODEL_ONLY,
        None
    ));
    assert!(!skill_accepted(
        &narrow("closed"),
        "effect",
        MODEL_ONLY,
        None
    ));
}

#[test]
fn skill_row_selected_takes_single_skill_row_with_or_without_colours() {
    // Original: "takes a box of a single skill row as selected, with or without colours"
    let single = ansi("first-selected")
        .split('\n')
        .filter(|line| {
            let plain = strip_sgr(line);
            !plain.contains("@effect-two") && !plain.contains("effect.ts")
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(skill_row_selected(&single, "effect"));
    assert!(skill_row_selected(&strip_sgr(&single), "effect"));
}

#[test]
fn skill_row_selected_refuses_another_id_prefix_and_swapped_rows() {
    // Original: "refuses another id, a prefix, and a box whose first row is another option (%s)"
    for width in ["narrow", "wide"] {
        let screen = fixture(width);
        assert!(!skill_row_selected(&screen, "eff"));
        assert!(!skill_row_selected(&screen, "later"));
        let mut lines: Vec<String> = screen.split('\n').map(ToString::to_string).collect();
        let first = lines.iter().position(|l| l.contains("┃ @effect ")).unwrap();
        lines.swap(first, first + 1);
        assert!(!skill_row_selected(&lines.join("\n"), "effect"));
    }
}

fn mutate_fixture(width: &str, edit: impl FnOnce(&mut Vec<String>, usize)) -> String {
    let mut lines: Vec<String> = fixture(width)
        .split('\n')
        .map(ToString::to_string)
        .collect();
    let row = lines.iter().position(|l| l.contains("┃ @effect ")).unwrap();
    edit(&mut lines, row);
    lines.join("\n")
}

#[test]
fn skill_row_selected_refuses_row_of_another_kind_with_same_id() {
    // Original: "refuses a row of another kind with the same @id (%s)"
    let re = Regex::new(r"@effect .* ┃$").unwrap();
    for width in ["narrow", "wide"] {
        let s1 = mutate_fixture(width, |lines, row| {
            lines[row] = lines[row].replacen("skill ┃", " file ┃", 1);
        });
        assert!(!skill_row_selected(&s1, "effect"));
        let s2 = mutate_fixture(width, |lines, row| {
            let orig = lines[row].clone();
            lines[row] = re
                .replace(&orig, |caps: &regex::Captures<'_>| {
                    let m = caps.get(0).unwrap().as_str();
                    let pad = m.chars().count().saturating_sub(2);
                    format!("{:<width$} ┃", "@effect file", width = pad)
                })
                .into_owned();
        });
        assert!(!skill_row_selected(&s2, "effect"));
    }
}

#[test]
fn skill_row_selected_refuses_box_whose_rows_do_not_share_right_border() {
    // Original: "refuses a box whose rows do not share its right border (%s)"
    for width in ["narrow", "wide"] {
        let s = mutate_fixture(width, |lines, row| {
            let trimmed = lines[row + 1].trim_end();
            let mut chars: Vec<char> = trimmed.chars().collect();
            chars.pop();
            let without_bar: String = chars.into_iter().collect();
            lines[row + 1] = format!("{} ┃", without_bar.trim_end());
        });
        assert!(!skill_row_selected(&s, "effect"));
    }
}

#[test]
fn skill_row_selected_refuses_box_without_recorded_input_area_under_it() {
    // Original: "refuses the box without the recorded input area under it (%s)"
    for width in ["narrow", "wide"] {
        let s1 = mutate_fixture(width, |lines, row| {
            lines.remove(row + 3);
        });
        assert!(!skill_row_selected(&s1, "effect"));
        let s2 = mutate_fixture(width, |lines, _| {
            for line in lines.iter_mut() {
                if line.contains('╹') {
                    *line = String::new();
                }
            }
        });
        assert!(!skill_row_selected(&s2, "effect"));
    }
}

#[test]
fn skill_row_selected_refuses_prompt_bottom_not_full_width() {
    // Original: "refuses a prompt bottom that is not the recorded full-width border (%s)"
    for width in ["narrow", "wide"] {
        let s = mutate_fixture(width, |lines, _| {
            let at = lines.iter().position(|l| l.contains("╹▀")).unwrap();
            let idx = lines[at].find('╹').unwrap();
            lines[at] = format!("{}╹▀", &lines[at][..idx]);
        });
        assert!(!skill_row_selected(&s, "effect"));
    }
}

#[test]
fn skill_row_selected_refuses_two_line_layout_and_closed_box() {
    // Original: "refuses a two-line layout that only looks like a box and an input row"
    // Original: "refuses the screen once the box has closed"
    assert!(!skill_row_selected(
        "┃ @effect Apply  skill ┃\n┃ @effect",
        "effect"
    ));
    assert!(!skill_row_selected(
        "┃ @effect file ┃\n┃\n┃ @effect\n┃\n┃ x\n╹▀▀▀▀",
        "effect"
    ));
    let re = Regex::new(r"┃.*┃$").unwrap();
    let closed = fixture("wide")
        .split('\n')
        .filter(|line| !re.is_match(line.trim_end()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!skill_row_selected(&closed, "effect"));
}

// =========================================================================
// describe("skillAccepted")
// =========================================================================

#[test]
fn skill_accepted_rejects_ordinary_input_colour_after_dropdown_closes() {
    // Original: "rejects ordinary input colour after the recorded dropdown closes"
    assert!(!skill_accepted(
        &without_dropdown(&ansi("first-selected")),
        "effect",
        AGENT,
        None
    ));
}

#[test]
fn skill_accepted_accepts_styled_token_after_model_only_status_changes() {
    // Original: "accepts a styled token after a model-only status row changes"
    let screen = narrow("accepted").replacen("MiniMax M3.1 Flash Free", "Another Model", 1);
    assert!(skill_accepted(&screen, "effect", MODEL_ONLY, None));
}

#[test]
fn skill_accepted_across_resize_during_tab() {
    // Original: "accepts a styled token across a resize during Tab, whichever row names no agent"
    assert!(skill_accepted(&narrow("accepted"), "effect", AGENT, None));
    assert!(skill_accepted(
        &ansi("accepted"),
        "effect",
        MODEL_ONLY,
        None
    ));
    assert!(!skill_accepted(
        &ansi("accepted").replacen("Build", "Plan ", 1),
        "effect",
        AGENT,
        None
    ));
}

#[test]
fn skill_accepted_recognizes_attached_token_variations() {
    // Original: "recognizes an attached token with %s" (redrawn agent, bordered content, no bold)
    for kind in ["redrawn agent", "bordered content", "no bold"] {
        assert!(
            skill_accepted(&accepted_variation(kind), "effect", AGENT, None),
            "kind={kind}"
        );
    }
}

#[test]
fn skill_accepted_does_not_accept_plain_text_and_sees_only_recorded_accept() {
    // Original: "does not accept plain text without bold or token colour"
    // Original: "sees an attached skill only as the recorded accept draws it"
    assert!(!skill_accepted(
        &strip_sgr(&ansi("accepted")),
        "effect",
        AGENT,
        None
    ));
    assert!(!skill_accepted(
        &ansi("closed").replace("\x1b[1m", ""),
        "effect",
        AGENT,
        None
    ));
    assert!(skill_accepted(&ansi("accepted"), "effect", AGENT, None));
    assert!(!skill_accepted(&ansi("closed"), "effect", AGENT, None));
    assert!(!skill_accepted(
        &ansi("first-selected"),
        "effect",
        AGENT,
        None
    ));
    assert!(!skill_accepted(
        &ansi("accepted").replacen("Build", "Plan ", 1),
        "effect",
        AGENT,
        None
    ));
}

#[test]
fn skill_accepted_finds_attached_token_after_emoji() {
    // Original: "finds the attached token after an emoji, which is one cell but two UTF-16 units"
    let bold = "\x1b[1m\x1b[38;2;157;124;216m\x1b[48;2;30;30;30m@effect";
    let acc = ansi("accepted");
    assert!(acc.contains(bold));
    assert!(skill_accepted(
        &acc.replacen(bold, &format!("😀 {bold}"), 1),
        "effect",
        AGENT,
        None
    ));
}

// =========================================================================
// describe("skillTokens")
// =========================================================================

#[test]
fn skill_tokens_keeps_only_known_ids_in_order_and_once() {
    // Original: "keeps only known skill ids, in order and once"
    assert_eq!(
        skill_tokens(
            "@effect apply it @other and @effect again, mail@effect",
            &["effect", "review"]
        ),
        vec!["effect"]
    );
    assert_eq!(
        skill_tokens("@review then @effect", &["effect", "review"]),
        vec!["review", "effect"]
    );
}

// =========================================================================
// describe("typeWithSkills")
// =========================================================================

#[test]
fn type_with_skills_refuses_another_accepted_skill_when_token_wraps_after_prefix() {
    // Original: "refuses another accepted skill when the token wraps after the typed prefix"
    let re_before = Regex::new(r"┃ {2}@effect$").unwrap();
    let before = ansi("first-selected")
        .split('\n')
        .map(|line| {
            if re_before.is_match(strip_sgr(line).trim_end()) {
                line.replacen("@effect", "hello @effect", 1)
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let re_after = Regex::new(r"┃ {2}@effect-two$").unwrap();
    let re_rep = Regex::new(r"@effect-two.*$").unwrap();
    let after = accepted_two()
        .split('\n')
        .flat_map(|line| {
            if re_after.is_match(strip_sgr(line).trim_end()) {
                vec![
                    re_rep.replace(line, "hello\x1b[0m").into_owned(),
                    line.to_string(),
                ]
            } else {
                vec![line.to_string()]
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut io = SimulatedInput::new(move |_, _| after.clone(), "hello @effect-two ", before);
    let res = run_default("hello @effect go", &["effect"], &mut io);
    assert_eq!(res.unwrap_err().herdr_code(), Some("submit_changed"));
    assert_eq!(io.input, "hello @effect-two ");
    assert!(!io.entered);
}

#[test]
fn type_with_skills_refuses_another_accepted_skill_wrapping_across_rows_without_bold() {
    // Original: "refuses another accepted skill whose own name wraps across rows, without bold"
    let tab = "@effect\x1b[0m\x1b[38;2;238;238;238m\x1b[48;2;30;30;30m \x1b[0m";
    let after = ansi("accepted")
        .replace("\x1b[1m", "")
        .split('\n')
        .flat_map(|line| {
            if line.contains(tab) {
                vec![
                    line.replacen(
                        tab,
                        "@effect\x1b[0m\x1b[38;2;255;255;255m\x1b[48;2;30;30;30m \x1b[0m",
                        1,
                    ),
                    line.replacen("@effect", "-two", 1),
                ]
            } else {
                vec![line.to_string()]
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut io = SimulatedInput::new(
        move |_, _| after.clone(),
        "@effect-two ",
        ansi("first-selected"),
    );
    let res = run_default("@effect go", &["effect"], &mut io);
    assert_eq!(res.unwrap_err().herdr_code(), Some("submit_changed"));
    assert_eq!(io.input, "@effect-two ");
    assert!(!io.entered);
}

#[test]
fn type_with_skills_ignores_earlier_token_space_during_partial_redraw() {
    // Original: "ignores an earlier token's space during a partial redraw with input-record parity"
    let re = Regex::new(r"┃ {2}@effect$").unwrap();
    let before = ansi("first-selected")
        .split('\n')
        .map(|line| {
            if re.is_match(strip_sgr(line).trim_end()) {
                line.replacen("@effect", "@a.ts @effect", 1)
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let earlier = ansi("accepted")
        .replace("\x1b[1m", "")
        .replacen("157;124;216", "238;238;238", 1)
        .replacen("@effect", "@a.ts", 1);
    let fallback = without_dropdown(&before);
    let mut io = SimulatedInput::new(
        move |now, _| {
            if now == 0 {
                earlier.clone()
            } else {
                fallback.clone()
            }
        },
        "@a.ts @effect",
        before,
    );
    let result = run_default("@a.ts @effect go", &["effect"], &mut io).unwrap();
    assert_eq!(result.missed, vec!["effect"]);
    assert_eq!(io.input, "@a.ts @effect go");
    assert_eq!(join_prompt(&result.prompt), io.input);
}

#[test]
fn type_with_skills_refuses_confirmed_agent_switch_when_input_and_padding_colours_match() {
    // Original: "refuses a confirmed agent switch with %s styling when input and padding colours match"
    for style in ["bold", "no bold"] {
        let before = same_padding(&ansi("first-selected"));
        let after_base = same_padding(&ansi("accepted")).replacen("Build", "Plan ", 1);
        let after = if style == "bold" {
            after_base
        } else {
            after_base.replace("\x1b[1m", "")
        };
        let mut io = SimulatedInput::new(move |_, _| after.clone(), "@effect ", before);
        let res = run_default("@effect go", &["effect"], &mut io);
        assert_eq!(res.unwrap_err().herdr_code(), Some("submit_changed"));
        assert_eq!(io.input, "@effect ");
        assert!(!io.entered);
    }
}

#[test]
fn type_with_skills_refuses_another_accepted_skill_before_recording() {
    // Original: "refuses another accepted skill before recording the prompt or sending the rest and Enter"
    let after = accepted_two();
    let mut io = SimulatedInput::new(
        move |_, _| after.clone(),
        "@effect-two ",
        ansi("first-selected"),
    );
    let res = run_default("@effect go", &["effect"], &mut io);
    assert_eq!(res.unwrap_err().herdr_code(), Some("submit_changed"));
    assert_eq!(io.input, "@effect-two ");
    assert!(!io.entered);
}

#[test]
fn type_with_skills_keeps_input_and_record_equal_on_delayed_and_partial_separator_redraw() {
    // Original: "keeps input and record equal when an unconfirmed separator redraw is delayed"
    let early = without_dropdown(&ansi("first-selected"));
    let settled = ansi("accepted")
        .replace("\x1b[1m", "")
        .replacen("157;124;216", "238;238;238", 1);
    {
        let early_c = early.clone();
        let settled_c = settled.clone();
        let mut io = SimulatedInput::new(
            move |now, _| {
                if now < 200 {
                    early_c.clone()
                } else {
                    settled_c.clone()
                }
            },
            "@effect ",
            ansi("first-selected"),
        );
        let result = run_default("@effect go", &["effect"], &mut io).unwrap();
        assert_eq!(result.missed, vec!["effect"]);
        assert_eq!(io.input, "@effect go");
        assert_eq!(join_prompt(&result.prompt), io.input);
    }
    // Original: "keeps observed separator evidence through a partial redraw with input-record parity"
    {
        let mut io = SimulatedInput::new(
            move |now, _| {
                if now == 0 {
                    settled.clone()
                } else {
                    early.clone()
                }
            },
            "@effect ",
            ansi("first-selected"),
        );
        let result = run_default("@effect go", &["effect"], &mut io).unwrap();
        assert_eq!(result.missed, vec!["effect"]);
        assert_eq!(io.input, "@effect go");
        assert_eq!(join_prompt(&result.prompt), io.input);
    }
}

#[test]
fn type_with_skills_records_tab_space_when_input_and_padding_colours_match() {
    // Original: "records Tab's space with %s skill styling when input and padding colours match"
    for style in ["bold", "no bold"] {
        let before = same_padding(&ansi("first-selected"));
        let after_base = same_padding(&ansi("accepted"));
        let after = if style == "bold" {
            after_base
        } else {
            after_base.replace("\x1b[1m", "")
        };
        let mut io = MockPane::new(move |writes, _| {
            if writes
                .iter()
                .any(|w| w == &format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
            {
                after.clone()
            } else {
                before.clone()
            }
        });
        let result = run_default("@effect go", &["effect"], &mut io).unwrap();
        assert_eq!(
            result,
            TypeWithSkillsResult {
                attached: vec!["effect".to_string()],
                missed: vec![],
                prompt: vec![
                    PromptPiece::Typed {
                        typed: "@effect ".to_string()
                    },
                    PromptPiece::Pasted {
                        pasted: "go".to_string()
                    },
                ],
            }
        );
        assert_eq!(
            io.writes,
            vec![
                "text:@effect".to_string(),
                format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"),
                "text:\x1b[200~go\x1b[201~".to_string(),
            ]
        );
    }
}

#[test]
fn type_with_skills_ignores_transient_agent_row_that_settles_back() {
    // Original: "ignores a transient agent row that settles back after Tab"
    let mut screens = vec![
        ansi("accepted").replacen("Build", "Plan ", 1),
        ansi("accepted"),
    ];
    let mut io = MockPane::new(move |writes, _| {
        if writes
            .iter()
            .any(|w| w == &format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
        {
            if !screens.is_empty() {
                screens.remove(0)
            } else {
                ansi("accepted")
            }
        } else {
            ansi("first-selected")
        }
    });
    let result = run_default("@effect go", &["effect"], &mut io).unwrap();
    assert_eq!(
        result,
        TypeWithSkillsResult {
            attached: vec!["effect".to_string()],
            missed: vec![],
            prompt: vec![
                PromptPiece::Typed {
                    typed: "@effect ".to_string()
                },
                PromptPiece::Pasted {
                    pasted: "go".to_string()
                },
            ],
        }
    );
}

#[test]
fn type_with_skills_refuses_agent_switch_on_deadline_or_budget_exhausted() {
    // Original: "refuses an agent switch that %s, with no remainder or Enter"
    let plain = without_dropdown(&ansi("first-selected"));
    let switched = plain.replacen("Build", "Plan ", 1);
    for spend_on_first in [false, true] {
        let plain_c = plain.clone();
        let switched_c = switched.clone();
        let mut spent = false;
        let mut io = SimulatedInput::new(
            move |now, clock| {
                let effective_now = if spend_on_first && !spent {
                    spent = true;
                    *clock += OPENCODE_SKILL_ACCEPT_WAIT_MS;
                    *clock
                } else {
                    now
                };
                if effective_now >= OPENCODE_SKILL_ACCEPT_WAIT_MS {
                    switched_c.clone()
                } else {
                    plain_c.clone()
                }
            },
            "@effect",
            ansi("first-selected"),
        );
        let err = run_default("@effect go", &["effect"], &mut io).unwrap_err();
        assert_eq!(err.herdr_code(), Some("submit_changed"));
        assert!(err.to_string().contains("\"Plan\""));
        assert_eq!(
            io.writes,
            vec![
                "text:@effect".to_string(),
                format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}")
            ]
        );
        assert!(!io.entered);
    }
}

#[test]
fn type_with_skills_stops_at_first_confirmed_agent_change_and_plain_agent_switch() {
    // Original: "stops at the first confirmed agent change before typing later skill tokens"
    {
        let mut io = MockPane::new(|writes, _| {
            if writes
                .iter()
                .any(|w| w == &format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
            {
                ansi("accepted").replacen("Build", "Plan ", 1)
            } else {
                ansi("first-selected")
            }
        });
        let err =
            run_default("@effect @effect-two go", &["effect", "effect-two"], &mut io).unwrap_err();
        assert_eq!(err.herdr_code(), Some("submit_changed"));
        assert_eq!(
            io.writes,
            vec![
                "text:@effect".to_string(),
                format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}")
            ]
        );
    }
    // Original: "refuses a confirmed agent switch when the token stayed plain"
    {
        let after = without_dropdown(&ansi("first-selected")).replacen("Build", "Plan ", 1);
        let mut io = MockPane::new(move |writes, _| {
            if writes
                .iter()
                .any(|w| w == &format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
            {
                after.clone()
            } else {
                ansi("first-selected")
            }
        });
        let err = run_default("@effect go", &["effect"], &mut io).unwrap_err();
        assert_eq!(err.herdr_code(), Some("submit_changed"));
        assert_eq!(
            io.writes,
            vec![
                "text:@effect".to_string(),
                format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}")
            ]
        );
    }
}

#[test]
fn type_with_skills_records_attached_on_resize_and_handles_model_only_switches() {
    // Original: "records a skill attached when the pane resizes from %s to %s during Tab"
    for (from, to) in [("wide", "narrow"), ("narrow", "wide")] {
        let before = if from == "wide" {
            ansi("first-selected")
        } else {
            narrow("first-selected")
        };
        let after = if to == "wide" {
            ansi("accepted")
        } else {
            narrow("accepted")
        };
        let mut io = SimulatedInput::new(move |_, _| after.clone(), "@effect ", before);
        let result = run_default("@effect go", &["effect"], &mut io).unwrap();
        assert_eq!(result.attached, vec!["effect"]);
        assert_eq!(io.input, "@effect go");
    }

    // Original: "refuses a switch seen after Tab that a model-only redraw hides and then %s"
    for settles_other in [true, false] {
        let switched = ansi("accepted").replacen("Build", "Plan ", 1);
        let mut io = SimulatedInput::new(
            move |now, _| {
                if now == 0 || (settles_other && now >= 100) {
                    switched.clone()
                } else {
                    narrow("accepted")
                }
            },
            "@effect ",
            ansi("first-selected"),
        );
        let err = run_default("@effect go", &["effect"], &mut io).unwrap_err();
        assert_eq!(err.herdr_code(), Some("submit_changed"));
        assert!(err.to_string().contains("\"Plan\""));
        assert!(!io.entered);
    }

    // Original: "refuses a switch that shows only after a first model-only read"
    {
        let mut io = SimulatedInput::new(
            |now, _| {
                if now == 0 {
                    narrow("accepted")
                } else {
                    ansi("accepted").replacen("Build", "Plan ", 1)
                }
            },
            "@effect ",
            ansi("first-selected"),
        );
        let err = run_default("@effect go", &["effect"], &mut io).unwrap_err();
        assert_eq!(err.herdr_code(), Some("submit_changed"));
        assert!(err.to_string().contains("\"Plan\""));
    }

    // Original: "accepts after a transient other agent is named back before a model-only redraw"
    {
        let mut screens = vec![
            ansi("accepted").replacen("Build", "Plan ", 1),
            without_dropdown(&ansi("first-selected")),
            narrow("accepted"),
        ];
        let mut io = MockPane::new(move |writes, _| {
            if writes
                .iter()
                .any(|w| w == &format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
            {
                if !screens.is_empty() {
                    screens.remove(0)
                } else {
                    narrow("accepted")
                }
            } else {
                ansi("first-selected")
            }
        });
        let result = run_default("@effect go", &["effect"], &mut io).unwrap();
        assert_eq!(result.attached, vec!["effect"]);
    }
}

#[test]
fn type_with_skills_narrow_same_padding_and_model_only_after_attachment() {
    // Original: "keeps input and record equal when a narrow redraw drops the agent and input matches the padding colour"
    {
        let mut io = SimulatedInput::new(
            |_, _| same_padding(&narrow("accepted")),
            "@effect ",
            same_padding(&ansi("first-selected")),
        );
        let result = run_default("@effect go", &["effect"], &mut io).unwrap();
        assert_eq!(result.attached, vec!["effect"]);
        assert_eq!(io.input, "@effect go");
        assert_eq!(join_prompt(&result.prompt), io.input);
    }

    // Original: "types Tab's padding-coloured space once when a model-only wait ends on a blank redraw"
    {
        let mut io = SimulatedInput::new(
            |now, _| {
                if now >= OPENCODE_SKILL_ACCEPT_WAIT_MS {
                    String::new()
                } else {
                    same_padding(&narrow("accepted"))
                }
            },
            "@effect ",
            same_padding(&ansi("first-selected")),
        );
        let result = run_default("@effect go", &["effect"], &mut io).unwrap();
        assert_eq!(io.input, "@effect go");
        assert_eq!(join_prompt(&result.prompt), io.input);
    }

    // Original: "does not record a model-only redraw as an agent switch after attachment"
    {
        let after = narrow("accepted").replacen("MiniMax M3.1 Flash Free", "Another Model", 1);
        let mut io = MockPane::new(move |writes, _| {
            if writes
                .iter()
                .any(|w| w == &format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
            {
                after.clone()
            } else {
                narrow("first-selected")
            }
        });
        let result = run_default("@effect go", &["effect"], &mut io).unwrap();
        assert_eq!(result.attached, vec!["effect"]);
    }
}

#[test]
fn type_with_skills_unconfirmed_tab_and_variations_and_core_flows() {
    // Original: "delivers the rest as plain text after an unconfirmed Tab with %s"
    for kind in [
        "blank redraw",
        "open dropdown",
        "plain token",
        "input space",
    ] {
        let screen = match kind {
            "blank redraw" => String::new(),
            "open dropdown" => ansi("first-selected"),
            "plain token" => without_dropdown(&ansi("first-selected")),
            _ => ansi("accepted")
                .replace("\x1b[1m", "")
                .replacen("157;124;216", "238;238;238", 1),
        };
        let mut io = MockPane::new(move |writes, _| {
            if writes
                .iter()
                .any(|w| w == &format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
            {
                screen.clone()
            } else {
                ansi("first-selected")
            }
        });
        let result = run_default("@effect go", &["effect"], &mut io).unwrap();
        let inserted = kind == "input space";
        assert_eq!(result.attached, Vec::<String>::new());
        assert_eq!(result.missed, vec!["effect"]);
        assert_eq!(
            result.prompt,
            vec![
                PromptPiece::Typed {
                    typed: if inserted { "@effect " } else { "@effect" }.to_string()
                },
                PromptPiece::Pasted {
                    pasted: if inserted { "go" } else { " go" }.to_string()
                },
            ]
        );
        assert_eq!(
            io.writes,
            vec![
                "text:@effect".to_string(),
                format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"),
                format!(
                    "text:\x1b[200~{}go\x1b[201~",
                    if inserted { "" } else { " " }
                ),
            ]
        );
    }

    // Original: "records the inserted space exactly once with %s"
    for kind in ["redrawn agent", "bordered content", "no bold"] {
        let var = accepted_variation(kind);
        let mut io = MockPane::new(move |writes, _| {
            if writes
                .iter()
                .any(|w| w == &format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
            {
                var.clone()
            } else {
                ansi("first-selected")
            }
        });
        let result = run_default("@effect", &["effect"], &mut io).unwrap();
        assert_eq!(result.attached, vec!["effect"]);
        assert_eq!(
            result.prompt,
            vec![PromptPiece::Typed {
                typed: "@effect ".to_string()
            }]
        );
        assert_eq!(
            io.writes,
            vec![
                "text:@effect".to_string(),
                format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}")
            ]
        );
    }

    // Original: "refuses a confirmed agent switch even with a styled token and visible separator"
    {
        let mut io = MockPane::new(|writes, _| {
            if writes
                .iter()
                .any(|w| w == &format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
            {
                ansi("accepted").replacen("Build", "Plan ", 1)
            } else {
                ansi("first-selected")
            }
        });
        let err = run_default("@effect go", &["effect"], &mut io).unwrap_err();
        assert_eq!(err.herdr_code(), Some("submit_changed"));
    }

    // Original: "types the token, accepts its recognized row with the recorded key, then types the rest once"
    {
        let mut io = MockPane::new(|writes, _| match writes.last().map(String::as_str) {
            Some("text:@effect") => ansi("first-selected"),
            Some(s) if s == format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}") => ansi("accepted"),
            _ => String::new(),
        });
        let result = run_default("@effect apply it", &["effect"], &mut io).unwrap();
        assert_eq!(
            result,
            TypeWithSkillsResult {
                attached: vec!["effect".to_string()],
                missed: vec![],
                prompt: vec![
                    PromptPiece::Typed {
                        typed: "@effect ".to_string()
                    },
                    PromptPiece::Pasted {
                        pasted: "apply it".to_string()
                    },
                ],
            }
        );
        assert_eq!(
            io.writes,
            vec![
                "text:@effect".to_string(),
                format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"),
                "text:\x1b[200~apply it\x1b[201~".to_string(),
            ]
        );
    }

    // Original: "leaves an unrecognized token as plain text after the wait, closing the box with the text's own space"
    {
        let mut io = MockPane::new(|_, _| String::new());
        let result = run_default("please @effect apply it", &["effect"], &mut io).unwrap();
        assert_eq!(result.attached, Vec::<String>::new());
        assert_eq!(result.missed, vec!["effect"]);
        assert_eq!(
            io.writes,
            vec![
                "text:\x1b[200~please \x1b[201~",
                "text:@effect",
                "text:\x1b[200~ apply it\x1b[201~",
            ]
        );
        assert!(io.now() >= OPENCODE_SKILL_ROW_WAIT_MS);
    }

    // Original: "closes a trailing @file mention after an attached skill with a space, as the paste path does"
    {
        let mut io = MockPane::new(|writes, _| match writes.last().map(String::as_str) {
            Some("text:@effect") => ansi("first-selected"),
            Some(s) if s == format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}") => ansi("accepted"),
            _ => String::new(),
        });
        let result = run_default("@effect see @src/app.ts", &["effect"], &mut io).unwrap();
        assert_eq!(
            io.writes.last().unwrap(),
            "text:\x1b[200~see @src/app.ts \x1b[201~"
        );
        assert_eq!(
            result.prompt.last().unwrap(),
            &PromptPiece::Pasted {
                pasted: "see @src/app.ts ".to_string()
            }
        );
    }

    // Original: "adds a space after a trailing unrecognized token, so Enter cannot take the box"
    {
        let mut io = MockPane::new(|_, _| String::new());
        let _ = run_default("run @effect", &["effect"], &mut io).unwrap();
        assert_eq!(io.writes.last().unwrap(), "text: ");
    }

    // Original: "sends no key when the box closed between recognising the row and the key"
    {
        let mut read = 0usize;
        let mut io = MockPane::new(move |_, _| {
            let r = read;
            read += 1;
            if r == 0 {
                ansi("first-selected")
            } else {
                ansi("closed")
            }
        });
        let result = run_default("@effect apply it", &["effect"], &mut io).unwrap();
        assert_eq!(result.missed, vec!["effect"]);
        assert!(
            !io.writes
                .contains(&format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
        );
    }

    // Original: "sends no key when another row became selected before the key"
    {
        let mut read = 0usize;
        let mut io = MockPane::new(move |_, _| {
            let r = read;
            read += 1;
            if r == 0 {
                ansi("first-selected")
            } else {
                ansi("second-selected")
            }
        });
        let result = run_default("@effect apply it", &["effect"], &mut io).unwrap();
        assert_eq!(result.missed, vec!["effect"]);
        assert!(
            !io.writes
                .contains(&format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
        );
    }

    // Original: "accepts a selected skill row that is not the first, and records it from the screen after the key"
    {
        let mut io = MockPane::new(|writes, _| match writes.last().map(String::as_str) {
            Some("text:@effect-two") => typed_two(&ansi("second-selected")),
            Some(s) if s == format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}") => accepted_two(),
            _ => String::new(),
        });
        let result = run_default("@effect-two go", &["effect-two"], &mut io).unwrap();
        assert_eq!(result.attached, vec!["effect-two"]);
        assert!(
            io.writes
                .contains(&format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}"))
        );
    }

    // Original: "records a skill as not attached when the screen after the key does not show it attached"
    {
        let mut io = MockPane::new(|writes, _| match writes.last().map(String::as_str) {
            Some("text:@effect") => ansi("first-selected"),
            Some(s) if s == format!("keys:{OPENCODE_SKILL_ACCEPT_KEY}") => {
                without_dropdown(&ansi("first-selected"))
            }
            _ => String::new(),
        });
        let result = run_default("@effect apply it", &["effect"], &mut io).unwrap();
        assert_eq!(result.missed, vec!["effect"]);
    }
}

#[test]
fn type_with_skills_revalidation_and_cancellation_guards() {
    // Original: "re-checks before every write, and stops typing at the first refused check"
    {
        let mut io = MockPane::new(|writes, _| {
            if writes.last().map(String::as_str) == Some("text:@effect") {
                ansi("first-selected")
            } else {
                String::new()
            }
        });
        let mut checks = 0usize;
        let err = type_with_skills(
            "@effect apply it",
            &["effect"],
            || true,
            &mut io,
            || {
                checks += 1;
                if checks == 2 {
                    Err(ReaderError::SubmitChanged(
                        "pending_target_changed".to_string(),
                    ))
                } else {
                    Ok(())
                }
            },
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(err, ReaderError::SubmitChanged(_)));
        assert_eq!(io.writes, vec!["text:@effect"]);
    }

    // Original: "types nothing when the first check refuses"
    {
        let mut io = MockPane::new(|_, _| fixture("wide"));
        let err = type_with_skills(
            "please @effect",
            &["effect"],
            || true,
            &mut io,
            || Err(ReaderError::SubmitChanged("session changed".to_string())),
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("session changed"));
        assert!(io.writes.is_empty());
    }

    // Original: "writes nothing once the sender may no longer type"
    {
        let mut io = MockPane::new(|_, _| fixture("wide"));
        let err = type_with_skills(
            "@effect apply it",
            &["effect"],
            || false,
            &mut io,
            || Ok(()),
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err.herdr_code(), Some("cancelled"));
        assert!(io.writes.is_empty());
    }
}
