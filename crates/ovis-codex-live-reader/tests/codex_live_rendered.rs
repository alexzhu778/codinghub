//! Port of `ovis/server/codex-live-rendered.test.ts` (all 10 tests).

use ovis_codex_live_reader::{Candidate, match_codex_transcript};
use serde_json::json;
use std::collections::{HashMap, HashSet};

const ANSWER: &str = "**금융 운영 업무의 반복 작업을 분석하고 자동화하는 직무입니다.** 고객의 문의와 처리 기준을 먼저 확인하고, 담당자가 검토해야 하는 단계와 자동으로 처리할 수 있는 단계를 구분하겠습니다. 확인한 결과는 지원서 초안에 반영하겠습니다.";

fn drawn() -> String {
    ANSWER.replace("**", "")
}

fn message(text: &str, role: &str) -> String {
    json!({
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": role,
            "phase": "commentary",
            "content": [{ "type": "output_text", "text": text }]
        }
    })
    .to_string()
}

fn candidate(path: &str, text: &str) -> Candidate {
    Candidate {
        path: path.to_string(),
        text: message(text, "assistant"),
    }
}

fn screen(text: &str) -> String {
    [
        "› Check the application requirements",
        "",
        &format!("• {text}"),
        "",
        "• Ran inspect-application",
        "  └ Required fields are listed below",
        "",
        "• Working (4s • esc to interrupt)",
        "",
        "› Ask Codex to do anything",
        "",
        "  GPT-6.1-Sol medium · /tmp/project",
    ]
    .join("\n")
}

fn match_default(scr: &str, candidates: &[Candidate]) -> Option<String> {
    match_codex_transcript(
        scr,
        candidates,
        &HashSet::new(),
        &HashMap::new(),
        false,
        None,
    )
}

#[test]
fn recognizes_complete_emphasized_commentary_before_turn_finishes() {
    assert_eq!(
        match_default(&screen(&drawn()), &[candidate("own", ANSWER)]).as_deref(),
        Some("own")
    );
}

#[test]
fn recognizes_message_wrapped_inside_korean_word() {
    let wrapped = drawn().replace("검토해야", "검토\n  해야");
    assert_eq!(
        match_default(&screen(&wrapped), &[candidate("own", ANSWER)]).as_deref(),
        Some("own")
    );
}

#[test]
fn refuses_partial_message_or_changed_punctuation() {
    let d = drawn();
    let chars: Vec<char> = d.chars().collect();
    let slice_start: String = chars[10..].iter().collect();
    let slice_end: String = chars[..chars.len() - 12].iter().collect();
    let extra = format!("{d} extra");
    let punct = d.replace("직무입니다.", "직무입니다!");
    for changed in [slice_start, slice_end, extra, punct] {
        assert_eq!(
            match_default(&screen(&changed), &[candidate("own", ANSWER)]),
            None
        );
    }
}

#[test]
fn takes_no_message_from_rows_read_begins_with() {
    let d = drawn();
    let chars: Vec<char> = d.chars().collect();
    let head: String = chars[..60].iter().collect();
    let tail: String = chars[60..].iter().collect();
    let rest = [
        "",
        "• Ran inspect-application",
        "  └ Fields checked",
        "",
        "› Ask Codex to do anything",
    ]
    .join("\n");
    for cut in [format!("  {head}\n  {tail}"), format!("    {d}")] {
        let full = format!("{cut}\n{rest}");
        assert_eq!(match_default(&full, &[candidate("own", ANSWER)]), None);
    }
}

#[test]
fn refuses_two_conversations_whose_messages_render_identically() {
    let d = drawn();
    assert_eq!(
        match_default(
            &screen(&d),
            &[candidate("own", ANSWER), candidate("other", &d)]
        ),
        None
    );
}

#[test]
fn does_not_use_user_prompt_or_tool_output_quoting_message() {
    let d = drawn();
    for quoted in [format!("› {d}"), format!("• Ran command\n  └ {d}")] {
        let scr = format!("{quoted}\n\n› Ask Codex to do anything");
        assert_eq!(match_default(&scr, &[candidate("own", ANSWER)]), None);
    }
    let user_cand = Candidate {
        path: "prompt".into(),
        text: message(ANSWER, "user"),
    };
    assert_eq!(match_default(&screen(&d), &[user_cand]), None);
}

#[test]
fn does_not_turn_short_rendered_messages_into_persistent_evidence() {
    assert_eq!(
        match_default(
            &screen("확인했습니다."),
            &[candidate("short", "**확인했습니다.**")]
        ),
        None
    );
}

const PROGRESS: &str = "I will inspect the saved conversation and compare its messages with the terminal output before changing the matcher.";

fn collapsed_screen(summary: &str, text: &str) -> String {
    [
        "› Investigate the missing chat",
        &format!("• {text}"),
        summary,
        "      wrapped-command-argument",
        "",
        "• Working (4s • esc to interrupt)",
        "",
        "› Ask Codex to do anything",
    ]
    .join("\n")
}

#[test]
fn binds_complete_commentary_before_collapsed_tool_summary() {
    for summary in [
        "▸ Running inspect-records",
        "▸ Ran inspect-records",
        "▸ Edited codex.ts",
        "▸ 4 tool calls · Running inspect-records",
        "▸ Ran 5 commands",
        "⌕ Searched codex collapsed summary",
        "▾ 4 tool calls · Ran inspect-records",
    ] {
        let scr = collapsed_screen(&format!("    {summary}"), PROGRESS);
        assert_eq!(
            match_default(&scr, &[candidate("own", PROGRESS)]).as_deref(),
            Some("own")
        );
    }
}

#[test]
fn does_not_count_collapsed_summary_or_wrapped_rows_as_answer() {
    let quoted = format!("    ▸ 4 tool calls · {PROGRESS}");
    assert_eq!(
        match_default(
            &collapsed_screen(&quoted, "Checking."),
            &[candidate("other", PROGRESS)]
        ),
        None
    );
    let wrapped = collapsed_screen("    ▸ 4 tool calls · Ran inspect-records", "Checking.")
        .replace("wrapped-command-argument", PROGRESS);
    assert_eq!(
        match_default(&wrapped, &[candidate("other", PROGRESS)]),
        None
    );
}

#[test]
fn preserves_ambiguity_partial_rejection_and_ordinary_triangle_text() {
    let summary = "    ▸ 4 tool calls · Ran inspect-records";
    assert_eq!(
        match_default(
            &collapsed_screen(summary, PROGRESS),
            &[candidate("own", PROGRESS), candidate("other", PROGRESS)]
        ),
        None
    );
    assert_eq!(
        match_default(
            &collapsed_screen(summary, &PROGRESS[12..]),
            &[candidate("own", PROGRESS)]
        ),
        None
    );
    assert_eq!(
        match_default(
            &collapsed_screen("  ▸ additional answer text", PROGRESS),
            &[candidate("own", PROGRESS)]
        ),
        None
    );
}
