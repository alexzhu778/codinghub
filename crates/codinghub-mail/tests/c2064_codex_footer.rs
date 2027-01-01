//! C2064 (Stage 212) Item 7: Codex 3rd-party model footer pattern tests through `read_screen_pair`.

use codinghub_mail::hc::HcResult;
use codinghub_mail::pty_lock::PasteOutcome;
use codinghub_mail::steps::screen::{ScreenTransport, read_screen_pair};
use serde_json::json;

struct PlainScreenTransport {
    status_state: &'static str,
    screen_text: String,
}

impl PlainScreenTransport {
    fn new(status_state: &'static str, screen_text: impl Into<String>) -> Self {
        Self {
            status_state,
            screen_text: screen_text.into(),
        }
    }
}

impl ScreenTransport for PlainScreenTransport {
    fn run_hc(&self, args: &[String], _timeout_ms: u64) -> HcResult {
        let cmd = args.first().map(String::as_str).unwrap_or("");
        let out = match cmd {
            "get" => json!({
                "address": "p1",
                "state": "live",
                "status": { "state": self.status_state, "app": "codex" }
            })
            .to_string(),
            "read" => json!({
                "text": self.screen_text,
                "complete": true
            })
            .to_string(),
            _ => "{}".to_string(),
        };
        HcResult {
            status: 0,
            out,
            err: String::new(),
            error: None,
        }
    }

    fn is_circuit_open(&self, _term: &str) -> bool {
        false
    }

    fn sleep_ms(&self, _ms: u64) {}

    fn now_ms(&self) -> i64 {
        1_000
    }

    fn paste_no_enter(&self, _term: &str, _text: &str) -> PasteOutcome {
        PasteOutcome {
            ok: false,
            skipped: false,
            reason: None,
            error: Some("unused".into()),
            bytes: 0,
            cols: 0,
            rows: 0,
        }
    }
}

fn read_codex(screen: &str) -> codinghub_mail::steps::screen::ScreenPair {
    let t = PlainScreenTransport::new("idle", screen);
    read_screen_pair(&t, "p1", "codex")
}

#[test]
fn codex_footer_pos1_third_party_model_ready() {
    let pair = read_codex("› \n\n  glm-5.4 · ~/projects/codinghub · 82% context left");
    assert_eq!(pair.rec.state, "ready", "pair={pair:?}");
}

#[test]
fn codex_footer_pos2_third_party_model_placeholder() {
    let pair = read_codex(
        "› Ask Codex to do anything\n\n  deepseek/deepseek-v4.1-flash · /mnt/work/repo",
    );
    assert_eq!(pair.rec.state, "placeholder", "pair={pair:?}");
}

#[test]
fn codex_footer_pos3_third_party_model_draft() {
    let pair = read_codex("› 请检查 mail.rs\n\n  k3.1-pro · ~/work");
    assert_eq!(pair.rec.state, "draft", "pair={pair:?}");
    assert_eq!(pair.rec.draft_text, "请检查 mail.rs", "pair={pair:?}");
}

#[test]
fn codex_footer_neg1_chinese_continuation_preserved() {
    let pair = read_codex("› 修改说明：\n  第一项 · 调整参数并跑通测试");
    assert_eq!(pair.rec.state, "draft", "pair={pair:?}");
    assert_eq!(
        pair.rec.draft_text,
        "修改说明：\n第一项 · 调整参数并跑通测试",
        "pair={pair:?}"
    );
}

#[test]
fn codex_footer_neg2_docs_path_continuation_preserved() {
    let pair = read_codex("› 请核对：\n  检查文件 · 见 docs/plan.md");
    assert_eq!(pair.rec.state, "draft", "pair={pair:?}");
    assert_eq!(
        pair.rec.draft_text,
        "请核对：\n检查文件 · 见 docs/plan.md",
        "pair={pair:?}"
    );
}

#[test]
fn codex_footer_neg3_tmp_log_continuation_preserved() {
    let pair = read_codex("› 备注：\n  输出日志 · /tmp/out.log 已清理");
    assert_eq!(pair.rec.state, "draft", "pair={pair:?}");
    assert_eq!(
        pair.rec.draft_text,
        "备注：\n输出日志 · /tmp/out.log 已清理",
        "pair={pair:?}"
    );
}

#[test]
fn codex_footer_neg4_no_leading_two_spaces_not_footer() {
    let pair = read_codex("› 选项\n1. Yes, allow · /usr/bin/git");
    assert_ne!(pair.rec.state, "ready", "pair={pair:?}");
    let spec = codinghub_mail::input::lib::get_input_spec("codex");
    let matched = spec.body.footer_patterns.iter().any(|p| {
        regex::Regex::new(p)
            .map(|r| r.is_match("1. Yes, allow · /usr/bin/git"))
            .unwrap_or(false)
    });
    assert!(!matched, "footerPatterns must not match unindented menu row");
}

#[test]
fn s221_folded_paste_markers_detected_as_draft() {
    let r = "──────────────────────────────────────────────────";
    let markers = [
        "[Pasted text #1 +24 lines]", // claude live
        "[Image #3]",                 // claude live
        "[Pasted Content 1699 chars]", // codex live
        "[Image #1]",                 // codex live
        "[Pasted text #1 +25 lines]", // agy live
        "[paste #1 +25 lines]",       // pi live
        "[...Truncated text #1]",     // inferred, not seen on live capture
    ];
    for marker in markers {
        let scr = format!("{r}\n❯ {marker}\n{r}\n  ⏸ manual mode on\n");
        let rec = codinghub_mail::input::lib::locate_input(&scr, &codinghub_mail::input::lib::get_input_spec("claude"));
        assert_eq!(rec.state, "draft", "marker={marker} rec={rec:?}");
    }
}
