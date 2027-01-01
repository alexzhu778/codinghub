use std::fs;

use ovis_dialogs_omp_form::core_compat::shared::{
    AnswerInput, CardWords, HashedOverrides, InteractivePromptOption, ParsedPrompt, PromptDraft,
    PromptDraftOption, PromptInternal, PromptKind, TextFormat, answer_keys, finish_prompt,
    public_prompt, strip_ansi,
};
use ovis_dialogs_omp_form::js_blank::{is_js_blank, js_trim};
use ovis_dialogs_omp_form::omp_ask::{
    OmpAskCall, card_drawn, omp_asks_after, omp_markdown_prompt, read_omp_asks_jsonl,
};
use serde_json::{Value, json};

const FIXTURE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
const VERSIONS: [&str; 2] = ["18.12.6", "18.13.2"];

fn fixture_text(name: &str) -> String {
    fs::read_to_string(format!("{FIXTURE_DIR}/omp-ask-{name}")).expect("fixture should exist")
}

fn screen(version: &str, name: &str, width: usize) -> String {
    fixture_text(&format!("{version}-md-{name}-{width}.txt"))
}

fn open_asks(version: &str, state: &str) -> Vec<OmpAskCall> {
    read_omp_asks_jsonl(&fixture_text(&format!("{version}-md-{state}.jsonl")))
}

/// Test-only OMP 18.x Ask dialog parser (matching `dialogs/omp.ts` for the `omp-ask-18.*` fixtures).
fn parse_omp18_card(shown: &str) -> ParsedPrompt {
    let clean = strip_ansi(shown);
    let lines: Vec<&str> = clean
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let top = lines
        .iter()
        .rposition(|l| js_trim(l).starts_with("╭─ Ask "))
        .expect("expected omp 18 Ask top border");
    let bottom = lines
        .iter()
        .enumerate()
        .skip(top + 1)
        .find(|(_, l)| js_trim(l).starts_with("╰─"))
        .map(|(i, _)| i)
        .expect("expected omp 18 Ask bottom border");

    let mut sections: Vec<Vec<String>> = vec![Vec::new()];
    for line in &lines[top + 1..bottom] {
        let t = js_trim(line);
        if t.starts_with("├─") {
            sections.push(Vec::new());
            continue;
        }
        if let Some(inner) = t.strip_prefix("│ ").and_then(|s| s.strip_suffix(" │"))
            && let Some(cur) = sections.last_mut()
        {
            cur.push(inner.to_string());
        }
    }
    assert!(sections.len() >= 2, "expected header and body sections");

    let header = &sections[0];
    let body = &sections[1];

    // Check if review/submit screen
    let q_lines: Vec<&str> = header
        .iter()
        .skip(1)
        .map(|s| js_trim(s))
        .filter(|s| !s.is_empty())
        .collect();
    if q_lines.first().copied() == Some("Review answers") {
        let draft = PromptDraft {
            kind: PromptKind::Menu,
            title: CardWords::Plain("Review answers".to_string()),
            question: CardWords::Plain("Submit these answers?".to_string()),
            options: vec![PromptDraftOption::new("Submit", None)],
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        };
        let internal = PromptInternal {
            responder: "omp-submit".to_string(),
            menu_labels: vec!["Submit".to_string()],
            selected_index: 0,
            ..Default::default()
        };
        return finish_prompt("omp", draft, internal, HashedOverrides::default());
    }

    let question = q_lines.join(" ");

    struct Opt {
        label: String,
        desc_lines: Vec<String>,
        multi: bool,
        checked: bool,
        selected: bool,
    }
    let mut opts: Vec<Opt> = Vec::new();
    for raw in body {
        if is_js_blank(raw) {
            continue;
        }
        let selected = raw.starts_with("❯ ");
        let rest_after_cursor = if selected {
            &raw["❯ ".len()..]
        } else if let Some(s) = raw.strip_prefix("  ") {
            s
        } else {
            raw.as_str()
        };
        if let Some(after_mark) = rest_after_cursor
            .strip_prefix("○ ")
            .or_else(|| rest_after_cursor.strip_prefix("◉ "))
            .or_else(|| rest_after_cursor.strip_prefix("☐ "))
            .or_else(|| rest_after_cursor.strip_prefix("☑ "))
        {
            let mark = rest_after_cursor.chars().next().unwrap_or('○');
            let multi = matches!(mark, '☐' | '☑');
            let checked = matches!(mark, '◉' | '☑');
            let label = js_trim(after_mark)
                .strip_suffix(" (Recommended)")
                .unwrap_or_else(|| js_trim(after_mark))
                .to_string();
            opts.push(Opt {
                label,
                desc_lines: Vec::new(),
                multi,
                checked,
                selected,
            });
        } else if let Some(last) = opts.last_mut() {
            let trimmed = js_trim(raw);
            if !trimmed.is_empty() {
                last.desc_lines.push(trimmed.to_string());
            }
        }
    }

    let multi = opts.first().is_some_and(|o| o.multi);
    let selected_index = opts.iter().position(|o| o.selected).unwrap_or(0) as isize;
    let custom_option_index = opts
        .last()
        .is_some_and(|o| o.label.starts_with("Other"))
        .then(|| opts.len() - 1);
    if custom_option_index.is_some() {
        opts.pop();
    }
    let checked_indices: Vec<usize> = opts
        .iter()
        .enumerate()
        .filter_map(|(i, o)| o.checked.then_some(i))
        .collect();
    let draft_opts: Vec<PromptDraftOption> = opts
        .iter()
        .map(|o| {
            let desc = if o.desc_lines.is_empty() {
                None
            } else {
                Some(CardWords::Plain(o.desc_lines.join(" ")))
            };
            PromptDraftOption::new(o.label.clone(), desc)
        })
        .collect();
    let mut menu_labels: Vec<String> = opts.iter().map(|o| o.label.clone()).collect();
    if custom_option_index.is_some() {
        menu_labels.push("Other".to_string());
    }

    let draft = PromptDraft {
        kind: PromptKind::Question,
        title: CardWords::Plain("Question".to_string()),
        question: CardWords::Plain(question),
        options: draft_opts,
        multi_select: multi,
        custom_option_index,
        ..Default::default()
    };
    let internal = PromptInternal {
        responder: "omp-question".to_string(),
        menu_labels,
        selected_index,
        checked_option_indices: checked_indices,
        custom_menu_index: custom_option_index,
        ..Default::default()
    };
    finish_prompt("omp", draft, internal, HashedOverrides::default())
}

fn with_args(asks: &[OmpAskCall], change: impl Fn(&mut Value)) -> Vec<OmpAskCall> {
    asks.iter()
        .map(|c| {
            let mut next = c.clone();
            change(&mut next.args);
            next
        })
        .collect()
}

fn opt(label: &str, description: Option<&str>) -> InteractivePromptOption {
    InteractivePromptOption {
        action: None,
        label: label.to_string(),
        description: description.map(str::to_string),
        recommended: None,
    }
}

// Test 1 (covers 4 version x width matrix cases):
// "gives the open call's Markdown to the question on screen (${version}, ${width} columns)"
#[test]
fn test_01_gives_the_open_calls_markdown_to_the_question_on_screen() {
    for version in VERSIONS {
        for width in [120usize, 60] {
            let single = parse_omp18_card(&screen(version, "single", width));
            let rich = omp_markdown_prompt(&single, &open_asks(version, "open"));
            let pub_single = public_prompt(&single);
            let pub_rich = public_prompt(&rich);
            assert_eq!(pub_single.text_format, None);
            assert_eq!(pub_rich.id, pub_single.id);
            assert_eq!(pub_rich.text_format, Some(TextFormat::Markdown));
            assert!(!pub_rich.multi_select);
            assert_eq!(pub_rich.custom_option_index, Some(2));
            assert_eq!(
                pub_rich.question,
                "Which **route** should carry the `fixture` session? See [the guide](https://example.com/guide)."
            );
            assert_eq!(
                pub_rich.options,
                vec![
                    opt(
                        "Use `local` socket",
                        Some("Keeps the **session** on *this* PC.")
                    ),
                    opt(
                        "Remote relay",
                        Some("Goes through [the relay](https://example.com/relay) with `ssh`.")
                    ),
                ]
            );
            for answer in [
                AnswerInput {
                    option_index: Some(0),
                    ..Default::default()
                },
                AnswerInput {
                    option_index: Some(1),
                    ..Default::default()
                },
                AnswerInput {
                    custom_text: Some("Keep `it`".to_string()),
                    ..Default::default()
                },
            ] {
                assert_eq!(
                    answer_keys(&rich, &answer),
                    answer_keys(&single, &answer),
                    "answer_keys mismatch for {version} {width}"
                );
            }

            let multi = parse_omp18_card(&screen(version, "multi", width));
            assert!(multi.prompt.question.ends_with('…'));
            let multi_after = omp_markdown_prompt(&multi, &open_asks(version, "open"));
            assert_eq!(multi_after.prompt, multi.prompt);
        }
    }
}

// Test 2 (covers 4 version x width matrix cases):
// "leaves an option with a preview as drawn (${version}, ${width} columns)"
#[test]
fn test_02_leaves_an_option_with_a_preview_as_drawn() {
    for version in VERSIONS {
        for width in [120usize, 60] {
            let preview = parse_omp18_card(&screen(version, "preview", width));
            let after = omp_markdown_prompt(&preview, &open_asks(version, "open"));
            assert_eq!(after.prompt, preview.prompt);
        }
    }
}

// Test 3: "leaves the card as drawn when no open call is provably the menu on screen"
#[test]
fn test_03_leaves_the_card_as_drawn_when_no_open_call_is_provably_the_menu_on_screen() {
    let version = "18.12.6";
    let single = parse_omp18_card(&screen(version, "single", 120));
    let asks = open_asks(version, "open");
    assert!(open_asks(version, "settled").is_empty());

    let unproved: Vec<(&str, Vec<OmpAskCall>)> = vec![
        (
            "no open call: the session recorded the answer",
            open_asks(version, "settled"),
        ),
        (
            "two open calls",
            vec![
                asks[0].clone(),
                OmpAskCall {
                    id: "another".to_string(),
                    ..asks[0].clone()
                },
            ],
        ),
        (
            "another question",
            with_args(&asks, |args| {
                args["questions"][0]["question"] =
                    json!("Which **route** should carry the `other` session?");
            }),
        ),
        (
            "the options in another order",
            with_args(&asks, |args| {
                if let Some(arr) = args["questions"][0]["options"].as_array_mut() {
                    arr.reverse();
                }
            }),
        ),
        (
            "another label",
            with_args(&asks, |args| {
                args["questions"][0]["options"][1]["label"] = json!("Remote `relay` host");
            }),
        ),
        (
            "a label with a path",
            with_args(&asks, |args| {
                args["questions"][0]["options"][0]["label"] = json!("Use `local/socket`");
            }),
        ),
        (
            "another address",
            with_args(&asks, |args| {
                let q = args["questions"][0]["question"]
                    .as_str()
                    .unwrap_or("")
                    .replace("/guide", "/Guide");
                args["questions"][0]["question"] = json!(q);
            }),
        ),
        (
            "a description with a mark more",
            with_args(&asks, |args| {
                args["questions"][0]["options"][0]["description"] =
                    json!("Keeps the **session** on *this* P/C.");
            }),
        ),
        (
            "a label in another case",
            with_args(&asks, |args| {
                args["questions"][0]["options"][1]["label"] = json!("remote relay");
            }),
        ),
        (
            "code with an underscore",
            with_args(&asks, |args| {
                args["questions"][0]["options"][0]["label"] = json!("Use `local_socket`");
            }),
        ),
        (
            "code with an asterisk",
            with_args(&asks, |args| {
                args["questions"][0]["options"][0]["label"] = json!("Use `local*socket`");
            }),
        ),
        (
            "an address with an underscore",
            with_args(&asks, |args| {
                let q = args["questions"][0]["question"]
                    .as_str()
                    .unwrap_or("")
                    .replace("/guide", "/gui_de");
                args["questions"][0]["question"] = json!(q);
            }),
        ),
        (
            "a space less",
            with_args(&asks, |args| {
                args["questions"][0]["options"][0]["label"] = json!("Use `local`socket");
            }),
        ),
        (
            "an unpaired asterisk",
            with_args(&asks, |args| {
                args["questions"][0]["options"][0]["label"] = json!("Use `local` *socket");
            }),
        ),
        (
            "an unpaired underscore",
            with_args(&asks, |args| {
                args["questions"][0]["options"][0]["label"] = json!("Use `local` _socket");
            }),
        ),
        (
            "an HTML entity",
            with_args(&asks, |args| {
                args["questions"][0]["options"][0]["label"] = json!("Use `local`&#32;socket");
            }),
        ),
        (
            "single tildes",
            with_args(&asks, |args| {
                args["questions"][0]["options"][0]["label"] = json!("Use `local` ~socket~");
            }),
        ),
        (
            "a table in the question",
            with_args(&asks, |args| {
                let q = format!(
                    "{}\n\n| a | b |\n|---|---|\n| 1 | 2 |",
                    args["questions"][0]["question"].as_str().unwrap_or("")
                );
                args["questions"][0]["question"] = json!(q);
            }),
        ),
        (
            "another description",
            with_args(&asks, |args| {
                args["questions"][0]["options"][0]["description"] =
                    json!("Keeps the **session** elsewhere.");
            }),
        ),
        (
            "a description omp does not show",
            with_args(&asks, |args| {
                if let Some(obj) = args["questions"][0]["options"][0].as_object_mut() {
                    obj.remove("description");
                }
            }),
        ),
        (
            "one more option",
            with_args(&asks, |args| {
                if let Some(arr) = args["questions"][0]["options"].as_array_mut() {
                    arr.push(json!({ "label": "Third" }));
                }
            }),
        ),
        (
            "the same question twice in the call",
            with_args(&asks, |args| {
                let first = args["questions"][0].clone();
                if let Some(arr) = args["questions"].as_array_mut() {
                    arr.push(first);
                }
            }),
        ),
        (
            "arguments in no shape omp asks with",
            asks.iter()
                .map(|c| OmpAskCall {
                    args: json!({ "questions": "route" }),
                    ..c.clone()
                })
                .collect(),
        ),
    ];

    for (name, calls) in unproved {
        assert_eq!(
            omp_markdown_prompt(&single, &calls).prompt,
            single.prompt,
            "expected unchanged for case: {name}"
        );
    }

    let row =
        "Which route should carry the fixture session? See the guide (https://example.com/guide).";
    let drawn_screen = screen(version, "single", 120);
    let at = drawn_screen.rfind(row).expect("row");
    let repl = "Which route should carry the fixture session\u{2026}";
    let padded = format!(
        "{repl}{}",
        " ".repeat(row.chars().count() - repl.chars().count())
    );
    let ending = parse_omp18_card(&format!(
        "{}{padded}{}",
        &drawn_screen[..at],
        &drawn_screen[at + row.len()..]
    ));
    assert_eq!(
        ending.prompt.question,
        "Which route should carry the fixture session\u{2026}"
    );
    let longer = with_args(&asks, |args| {
        args["questions"][0]["question"] =
            json!("Which **route** should carry the `fixture` session into production?");
    });
    assert_eq!(omp_markdown_prompt(&ending, &longer).prompt, ending.prompt);

    let full = screen(version, "multi", 120).replace(" \u{00b7} Ctrl+O expand", "               ");
    let unexpanded = parse_omp18_card(&full);
    assert!(unexpanded.prompt.question.ends_with('\u{2026}'));
    assert_eq!(
        omp_markdown_prompt(&unexpanded, &open_asks(version, "open")).prompt,
        unexpanded.prompt
    );

    let review = parse_omp18_card(&fixture_text("18.12.6-submit-60.txt"));
    assert_eq!(review.prompt.title, "Review answers");
    assert_eq!(omp_markdown_prompt(&review, &asks).prompt, review.prompt);
}

// Test 4: "leaves the card as drawn where the chat's own Markdown scanner would show other characters (#2220 review)"
#[test]
fn test_04_leaves_the_card_as_drawn_where_chats_markdown_scanner_differs() {
    let version = "18.12.6";
    let drawn_screen = screen(version, "single", 120);
    let relabel = |shown: &str, labels: [&str; 2]| -> String {
        let mut out = shown.to_string();
        for (from, to) in [
            ("Use local socket (Recommended)", labels[0]),
            ("Remote relay", labels[1]),
        ] {
            let at = out.rfind(from).expect("from");
            let pad = from.chars().count().saturating_sub(to.chars().count());
            out = format!(
                "{}{to}{}{}",
                &out[..at],
                " ".repeat(pad),
                &out[at + from.len()..]
            );
        }
        out
    };

    let cases: [(&str, [&str; 2], [&str; 2]); 3] = [
        (
            "a glob pair",
            ["Keep *.log and *.tmp", "Keep .log and .tmp"],
            ["Keep *.log and *.tmp", "Keep .log and .tmp"],
        ),
        (
            "an escape",
            [r"Keep \*literal\* files", "Remote relay"],
            ["Keep *literal* files", "Remote relay"],
        ),
        (
            "a two-backtick code span",
            ["Run `` a`b ``", "Remote relay"],
            ["Run a`b", "Remote relay"],
        ),
    ];

    for (name, asked, shown) in cases {
        let menu = parse_omp18_card(&relabel(&drawn_screen, shown));
        let menu_labels: Vec<&str> = menu
            .prompt
            .options
            .iter()
            .map(|o| o.label.as_str())
            .collect();
        assert_eq!(menu_labels, shown.to_vec(), "{name}");
        let calls = with_args(&open_asks(version, "open"), |args| {
            args["questions"][0]["options"][0]["label"] = json!(asked[0]);
            args["questions"][0]["options"][1]["label"] = json!(asked[1]);
        });
        assert_eq!(
            omp_markdown_prompt(&menu, &calls).prompt,
            menu.prompt,
            "{name}"
        );
    }

    let row =
        "Which route should carry the fixture session? See the guide (https://example.com/guide).";
    let at = drawn_screen.rfind(row).expect("row");
    let replace_q = |text: &str| -> ParsedPrompt {
        let pad = row.chars().count().saturating_sub(text.chars().count());
        parse_omp18_card(&format!(
            "{}{text}{}{}",
            &drawn_screen[..at],
            " ".repeat(pad),
            &drawn_screen[at + row.len()..]
        ))
    };

    let globs = replace_q("Keep *.log and *.tmp?");
    let asked = with_args(&open_asks(version, "open"), |args| {
        args["questions"][0]["question"] = json!("Keep *.log and *.tmp?");
    });
    assert_eq!(omp_markdown_prompt(&globs, &asked).prompt, globs.prompt);

    let listed = |question: &str| {
        with_args(&open_asks(version, "open"), |args| {
            args["questions"][0]["question"] = json!(question);
        })
    };
    let renumbered = replace_q("1. keep 2. drop");
    assert_eq!(
        omp_markdown_prompt(&renumbered, &listed("1. keep\n3. drop")).prompt,
        renumbered.prompt
    );
    assert_eq!(
        omp_markdown_prompt(&renumbered, &listed("1. keep\n2. drop"))
            .prompt
            .text_format,
        Some(TextFormat::Markdown)
    );

    let picture = replace_q("Use production or staging?");
    let pictured = listed("Use ![production](/etc/prod.conf) or staging?");
    assert_eq!(
        omp_markdown_prompt(&picture, &pictured).prompt,
        picture.prompt
    );
}

// Test 5: "leaves the card as drawn for a question the card would draw as a diagram, or options it would show alike (#2233)"
#[test]
fn test_05_leaves_the_card_as_drawn_for_diagram_or_alike_options() {
    let multi = parse_omp18_card(&screen("18.13.2", "multi", 120));
    assert_eq!(
        omp_markdown_prompt(&multi, &open_asks("18.13.2", "open")).prompt,
        multi.prompt
    );
    for language in ["mermaid", "svg", "math"] {
        let diagram = with_args(&open_asks("18.13.2", "open"), |args| {
            let q = args["questions"][1]["question"]
                .as_str()
                .unwrap_or("")
                .replace("```sh", &format!("```{language}"));
            args["questions"][1]["question"] = json!(q);
        });
        assert_eq!(omp_markdown_prompt(&multi, &diagram).prompt, multi.prompt);
    }

    for info in [
        "mermaid",
        "svg",
        "math",
        "mermaid title=\"Flow\"",
        "SVG width=120",
        "math display",
    ] {
        assert_eq!(
            card_drawn(
                &format!("Which one?\n\n```{info}\ngraph TD; A-->B\n```"),
                true
            ),
            None,
            "{info}"
        );
    }
    assert_eq!(
        card_drawn("Which one?\n\n```sh title=\"run\"\nls\n```", true).as_deref(),
        Some("Which one?\nls")
    );

    let version = "18.12.6";
    let drawn_screen = screen(version, "single", 120);
    let relabel = |labels: [&str; 2]| -> String {
        let mut out = drawn_screen.clone();
        for (from, to) in [
            ("Use local socket (Recommended)", labels[0]),
            ("Remote relay", labels[1]),
        ] {
            let at = out.rfind(from).expect("from");
            let pad = from.chars().count().saturating_sub(to.chars().count());
            out = format!(
                "{}{to}{}{}",
                &out[..at],
                " ".repeat(pad),
                &out[at + from.len()..]
            );
        }
        out
    };

    let cases: [(&str, [&str; 2], [&str; 2]); 3] = [
        (
            "spacing twins",
            ["Keep **production**", "Keep  **production**"],
            ["Keep production", "Keep  production"],
        ),
        (
            "one link's words to two addresses",
            [
                "Keep [production](https://a.example)",
                "Keep [production](https://b.example)",
            ],
            ["Keep production", "Keep production"],
        ),
        (
            "case twins",
            ["Keep **Production**", "Keep **production**"],
            ["Keep Production", "Keep production"],
        ),
    ];

    for (name, asked, shown) in cases {
        let menu = parse_omp18_card(&relabel(shown));
        let calls = with_args(&open_asks(version, "open"), |args| {
            args["questions"][0]["options"][0]["label"] = json!(asked[0]);
            args["questions"][0]["options"][1]["label"] = json!(asked[1]);
        });
        assert_eq!(
            omp_markdown_prompt(&menu, &calls).prompt,
            menu.prompt,
            "{name}"
        );
    }

    let apart = parse_omp18_card(&relabel(["Keep production", "Keep staging"]));
    let named = with_args(&open_asks(version, "open"), |args| {
        args["questions"][0]["options"][0]["label"] = json!("Keep **production**");
        args["questions"][0]["options"][1]["label"] = json!("Keep **staging**");
    });
    assert_eq!(
        omp_markdown_prompt(&apart, &named).prompt.text_format,
        Some(TextFormat::Markdown)
    );
}

// Test 6: "closes an omp session's ask call at its result and at the next user message"
#[test]
fn test_06_closes_an_omp_sessions_ask_call_at_its_result_and_at_next_user_message() {
    let call_entry = json!({
        "type": "message",
        "message": {
            "role": "assistant",
            "content": [{ "type": "toolCall", "id": "a", "name": "ask", "arguments": { "questions": [] } }]
        }
    });
    let opened = omp_asks_after(&[], &call_entry);
    assert_eq!(
        opened.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
        vec!["a"]
    );
    assert!(
        omp_asks_after(
            &opened,
            &json!({ "type": "message", "message": { "role": "toolResult", "toolCallId": "a" } })
        )
        .is_empty()
    );
    assert!(
        omp_asks_after(
            &opened,
            &json!({ "type": "message", "message": { "role": "user", "content": "next" } })
        )
        .is_empty()
    );
    assert_eq!(
        omp_asks_after(
            &opened,
            &json!({ "type": "custom", "customType": "tool_execution_start" })
        ),
        opened
    );
    assert!(
        omp_asks_after(
            &[],
            &json!({
                "type": "message",
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "toolCall", "id": "b", "name": "bash", "arguments": {} }]
                }
            })
        )
        .is_empty()
    );
    assert!(
        omp_asks_after(
            &[],
            &json!({
                "type": "message",
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "toolCall", "id": "c", "name": "ask", "arguments": {}, "incomplete": true }]
                }
            })
        )
        .is_empty()
    );
}
