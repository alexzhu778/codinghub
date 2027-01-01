//! Agy input-row recognition with background task trays (1:1 with TS `agyInputRow`).

use ovis_core_composer_input::{InputRowState, ScreenSnapshot, agy_input_row, screen_from_ansi};

const RULE: &str = "────────────────────────────────────────────────────────────────────";

fn screen(lines: &[&str]) -> ScreenSnapshot {
    screen_from_ansi(&lines.join("\n"))
}

#[test]
fn agy_single_background_task_tray_is_ready() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        r#"  ● [21:35:05] node "$CODINGHUB_WATCH_SCRIPT" running"#,
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · 1 task(s) · /tasks",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Ready);
}

#[test]
fn agy_multi_background_task_tray_with_more_fold_is_ready() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        r#"  ● [21:35:05] node "$CODINGHUB_WATCH_SCRIPT" running"#,
        r#"  ○ [21:35:09] node "$CODINGHUB_OTHER_SCRIPT" running"#,
        "  … +2 more",
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · 4 task(s) · /tasks",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Ready);
}

#[test]
fn agy_background_task_tray_allows_indented_continuation() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        r#"  ● [21:35:05] node "$CODINGHUB_WATCH_SCRIPT" running"#,
        "    at /workspace/demo-project/scripts/mail/channels/assets/watch-once.mjs",
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · 1 task(s) · /tasks",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Ready);
}

#[test]
fn agy_tray_footer_with_esc_to_cancel_is_covered() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        r#"  ● [21:35:05] node "$CODINGHUB_WATCH_SCRIPT" running"#,
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · 1 task(s) · /tasks    Esc to cancel",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Covered);
}

#[test]
fn agy_classic_footer_with_esc_to_interrupt_is_covered() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        "? for shortcuts    Esc to interrupt",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Covered);
}

#[test]
fn agy_picker_without_background_tray_is_covered() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        "  ❯ 1. Allow once",
        "  ❯ 2. Allow always",
        "  ❯ 3. Reject",
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · 1 task(s) · /tasks",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Covered);
}

#[test]
fn agy_permission_card_without_tray_is_covered() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        "  Allow this command to run?",
        "  (y) allow  (n) deny",
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · /tasks",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Covered);
}

#[test]
fn agy_background_tray_missing_timestamp_shape_is_covered() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        "  ● background task running",
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · 1 task(s) · /tasks",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Covered);
}

#[test]
fn agy_tray_with_selector_options_is_covered() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        r#"  ● [21:35:05] node "$CODINGHUB_WATCH_SCRIPT" running"#,
        "  ❯ 1. Allow once",
        "  ❯ 2. Reject",
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · 1 task(s) · /tasks",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Covered);
}

#[test]
fn agy_tray_with_permission_prompt_is_covered() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        r#"  ● [21:35:05] node "$CODINGHUB_WATCH_SCRIPT" running"#,
        "  Allow this command to run?",
        "  (y) allow  (n) deny",
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · 1 task(s) · /tasks",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Covered);
}

#[test]
fn agy_tray_with_esc_to_cancel_row_is_covered() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        r#"  ● [21:35:05] node "$CODINGHUB_WATCH_SCRIPT" running"#,
        "  Esc to cancel",
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · 1 task(s) · /tasks",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Covered);
}

#[test]
fn agy_multi_task_tray_with_wrapped_continuation_is_ready() {
    let snap = screen(&[
        RULE,
        ">",
        RULE,
        r#"  ● [21:35:05] node "$CODINGHUB_WATCH_SCRIPT" running"#,
        r#"  ○ [21:35:09] node "$CODINGHUB_OTHER_SCRIPT" running"#,
        "    at /workspace/demo-project/scripts/mail/channels/assets/watch-once.mjs",
        "  … +1 more",
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · 3 task(s) · /tasks",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Ready);
}

#[test]
fn agy_draft_input_with_background_tray_is_draft() {
    let snap = screen(&[
        RULE,
        "> hello draft",
        "  second line",
        RULE,
        r#"  ● [21:35:05] node "$CODINGHUB_WATCH_SCRIPT" running"#,
        RULE,
        "? for shortcuts    auto · Gemini 4 Neon · high · 1 task(s) · /tasks",
    ]);
    assert_eq!(agy_input_row(&snap), InputRowState::Draft);
}
