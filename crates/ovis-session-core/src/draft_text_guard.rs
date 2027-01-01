//! Pure-text input-box guard via `codinghub-mail` and one-shot `send_anyway` cache (C2064).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use codinghub_mail::input::lib::{get_input_spec, locate_input};
use ovis_core_composer_input::{
    ComposerError, InputDraftError, PromptSet, SubmitConfirmation, pending_identity, secret_prompt,
};
use ovis_dialogs_core::claude::CLAUDE_REWIND_OPEN_MESSAGE;
use ovis_dialogs_core::codex::codex_own_screen_open;
use ovis_herdr_client::HerdrError;
use ovis_pane_state::mirror_input::{PASTE_END, PASTE_START};
use ovis_pane_state::types::AgentStatus;
use ovis_prompt_detect::{claude_rewind_open, parse_interactive_prompt};
use pending_input::PendingIdentity;

use crate::adapters::SyncHerdrBridge;
use crate::traits::ClientId;

const SEND_ANYWAY_TTL_MS: u64 = 120_000;
const DRAFT_MESSAGE: &str = "The terminal input box is not empty (draft detected); send or clear it in the terminal, then send this message";
const MENU_MESSAGE: &str = "The terminal is showing an interactive menu; respond to it in the terminal before sending";
const PASTED_NOT_SENT_MESSAGE: &str = "留言已贴进输入框但没发送";
const POST_PASTE_POLL_STEP: Duration = Duration::from_millis(100);
const POST_PASTE_POLL_MAX: Duration = Duration::from_millis(1_000);

fn is_guard_agent(agent: Option<&str>) -> bool {
    matches!(agent, Some("claude" | "codex" | "agy"))
}

fn cache_key(bridge: &SyncHerdrBridge, client_id: u64, pane_id: &str) -> (String, String) {
    let conn = bridge.clients.lock().unwrap_or_else(|e| e.into_inner()).get(&ClientId(client_id))
        .map(|c| c.meta.connection_id.clone()).filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("client:{client_id}"));
    (conn, pane_id.to_owned())
}

fn cache() -> &'static Mutex<HashMap<(String, String), (SubmitConfirmation, u64)>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), (SubmitConfirmation, u64)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn take_confirmation(
    bridge: &SyncHerdrBridge,
    client_id: u64,
    pane_id: &str,
    send_anyway: bool,
) -> Option<SubmitConfirmation> {
    if !send_anyway { return None; }
    let (conf, at) = cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&cache_key(bridge, client_id, pane_id))?;
    (bridge.clock.now_ms().saturating_sub(at) <= SEND_ANYWAY_TTL_MS).then_some(conf)
}

pub(crate) fn record_rejection(bridge: &SyncHerdrBridge, client_id: u64, pane_id: &str, err: &ComposerError) {
    let ComposerError::InputDraft(d) = err else { return; };
    let Some(identity) = d.identity.clone() else { return; };
    let conf = SubmitConfirmation { draft: None, identity, box_content: d.box_content.clone() };
    let now = bridge.clock.now_ms();
    cache().lock().unwrap_or_else(|e| e.into_inner()).insert(cache_key(bridge, client_id, pane_id), (conf, now));
}

pub(crate) fn check_draft_text(
    bridge: &SyncHerdrBridge,
    pane_id: &str,
    agent: Option<&str>,
    identity: Option<&PendingIdentity>,
    expected_box: Option<&str>,
) -> Result<(), ComposerError> {
    let Some(ag) = agent.filter(|a| is_guard_agent(Some(*a))) else { return Ok(()); };
    let Ok(screen) = bridge.read_pane_text(pane_id, "text", None) else {
        return if expected_box.is_some() { Err(ComposerError::herdr("agent_blocked", MENU_MESSAGE)) } else { Ok(()) };
    };
    if ag == "claude" && claude_rewind_open(&screen) {
        return Err(ComposerError::herdr("rewind_dialog_open", CLAUDE_REWIND_OPEN_MESSAGE));
    }
    let loc = locate_input(&screen, &get_input_spec(ag));
    if loc.state == "draft" {
        if expected_box.is_some_and(|exp| exp == loc.text) { return Ok(()); }
        return Err(ComposerError::input_draft(InputDraftError::new(None, identity.cloned(), Some(loc.text), DRAFT_MESSAGE)));
    }
    if matches!(loc.state.as_str(), "ready" | "placeholder") {
        return Ok(());
    }
    if (loc.state == "ambiguous" && loc.reason.as_deref() == Some("menu")) || expected_box.is_some() {
        return Err(ComposerError::herdr("agent_blocked", MENU_MESSAGE));
    }
    Ok(())
}

thread_local! {
    static ACTIVE_SEND_ANYWAY: RefCell<Option<(String, PendingIdentity, Option<String>)>> = const { RefCell::new(None) };
}

pub(crate) struct SendAnywayScope;
impl Drop for SendAnywayScope {
    fn drop(&mut self) { ACTIVE_SEND_ANYWAY.with(|slot| { *slot.borrow_mut() = None; }); }
}

pub(crate) fn arm_send_anyway(pane_id: &str, conf: Option<&SubmitConfirmation>) -> SendAnywayScope {
    let val = conf.map(|c| (pane_id.to_owned(), c.identity.clone(), c.box_content.clone()));
    ACTIVE_SEND_ANYWAY.with(|slot| { *slot.borrow_mut() = val; });
    SendAnywayScope
}

fn check_screen_popups(ag: &str, screen: &str) -> Result<(), HerdrError> {
    if ag == "claude" && claude_rewind_open(screen) {
        return Err(HerdrError::new("rewind_dialog_open", CLAUDE_REWIND_OPEN_MESSAGE));
    }
    if secret_prompt(screen, None, PromptSet::V3).is_some()
        || (ag == "codex" && codex_own_screen_open(screen))
        || parse_interactive_prompt(ag, screen, None, false).is_some()
    {
        return Err(HerdrError::new("agent_blocked", MENU_MESSAGE));
    }
    Ok(())
}

fn check_send_anyway_pre(
    bridge: &SyncHerdrBridge,
    pane_id: &str,
    expected: &PendingIdentity,
    expected_box: Option<&str>,
) -> Result<String, HerdrError> {
    let pane = bridge.fetch_composer_pane(pane_id)?;
    let now = pending_identity(&pane);
    if now.agent != expected.agent || now.terminal_id != expected.terminal_id || now.session != expected.session {
        return Err(HerdrError::new("pending_target_changed", "The refused message's terminal or session changed; nothing was sent"));
    }
    if pane.agent_status == AgentStatus::Blocked {
        return Err(HerdrError::new("agent_blocked", MENU_MESSAGE));
    }
    let screen = bridge.read_pane_text(pane_id, "text", None)?;
    if let Some(ag) = now.agent.as_deref().filter(|a| is_guard_agent(Some(*a))) {
        check_screen_popups(ag, &screen)?;
        let loc = locate_input(&screen, &get_input_spec(ag));
        if loc.state == "draft" && expected_box.is_some_and(|exp| exp == loc.text) {
            return Ok(loc.text);
        }
        if matches!(loc.state.as_str(), "ready" | "placeholder") {
            return Ok(String::new());
        }
        return Err(HerdrError::new("agent_blocked", MENU_MESSAGE));
    }
    Ok(String::new())
}

fn pasted_tags(s: &str) -> Vec<&str> {
    s.match_indices("[Pasted ")
        .map(|(i, _)| { let r = &s[i..]; r.find(']').map_or(r, |e| &r[..=e]) })
        .collect()
}

fn post_paste_ready(ag: &str, screen: &str, before_text: &str, clean: &str) -> Result<bool, HerdrError> {
    check_screen_popups(ag, screen)?;
    let loc = locate_input(screen, &get_input_spec(ag));
    if loc.state == "draft" {
        let strip_ws = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        let (before_ws, now_ws, msg_ws) = (strip_ws(before_text), strip_ws(&loc.text), strip_ws(clean));
        if now_ws.is_empty() || now_ws == before_ws { return Ok(false); }
        let needle: String = msg_ws.chars().take(12).collect();
        let text_gained = !needle.is_empty() && now_ws.contains(&needle) && now_ws.len() >= before_ws.len() + needle.len();
        let tail: String = msg_ws.chars().rev().take(12).collect::<String>().chars().rev().collect();
        let tail_gained = !tail.is_empty() && now_ws.ends_with(&tail) && !before_ws.ends_with(&tail);
        let (bt, nt) = (pasted_tags(before_text), pasted_tags(&loc.text));
        let folded_gained = !nt.is_empty() && (nt.len() > bt.len() || nt != bt);
        return Ok(text_gained || tail_gained || folded_gained || msg_ws.is_empty());
    }
    if before_text.is_empty() && matches!(loc.state.as_str(), "ready" | "placeholder") {
        return Ok(false);
    }
    if loc.state == "ambiguous"
        && matches!(loc.reason.as_deref(), Some("too_many_rows"))
        && loc.prompt_row.is_some()
        && loc.body_end_row.is_some()
    {
        return Ok(true);
    }
    Err(HerdrError::new("pasted_not_sent", PASTED_NOT_SENT_MESSAGE))
}

fn check_send_anyway_post(
    bridge: &SyncHerdrBridge,
    pane_id: &str,
    expected: &PendingIdentity,
    before_text: &str,
    clean: &str,
) -> Result<(), HerdrError> {
    let deadline = Instant::now() + POST_PASTE_POLL_MAX;
    loop {
        let pane = bridge.fetch_composer_pane(pane_id)?;
        let now = pending_identity(&pane);
        if now.agent != expected.agent || now.terminal_id != expected.terminal_id || now.session != expected.session
            || pane.agent_status == AgentStatus::Blocked
        {
            return Err(HerdrError::new("pasted_not_sent", PASTED_NOT_SENT_MESSAGE));
        }
        let screen = bridge.read_pane_text(pane_id, "text", None)
            .map_err(|_| HerdrError::new("pasted_not_sent", PASTED_NOT_SENT_MESSAGE))?;
        let ready = match now.agent.as_deref().filter(|a| is_guard_agent(Some(*a))) {
            Some(ag) => post_paste_ready(ag, &screen, before_text, clean)?,
            None => true,
        };
        if ready { return Ok(()); }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(HerdrError::new("pasted_not_sent", PASTED_NOT_SENT_MESSAGE));
        }
        std::thread::sleep(rem.min(POST_PASTE_POLL_STEP));
    }
}

fn format_send_anyway_payload(text: &str) -> String {
    let clean = text.replace(PASTE_START, "").replace(PASTE_END, "");
    format!("{PASTE_START}{clean}{PASTE_END}")
}

pub(crate) fn try_send_anyway_direct(
    bridge: &SyncHerdrBridge,
    pane_id: &str,
    text: &str,
) -> Option<Result<(), HerdrError>> {
    let (expected, expected_box) = ACTIVE_SEND_ANYWAY.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.as_ref().is_some_and(|(p, _, _)| p == pane_id) {
            guard.take().map(|(_, id, b)| (id, b))
        } else {
            None
        }
    })?;
    let before_text = match check_send_anyway_pre(bridge, pane_id, &expected, expected_box.as_deref()) {
        Ok(b) => b,
        Err(mut err) => { err.from_reply = true; return Some(Err(err)); }
    };
    let payload = format_send_anyway_payload(text);
    let clean = payload.strip_prefix(PASTE_START).and_then(|s| s.strip_suffix(PASTE_END)).unwrap_or(&payload);
    if let Err(err) = bridge.send_text(pane_id, &payload) { return Some(Err(err)); }
    if check_send_anyway_post(bridge, pane_id, &expected, &before_text, clean).is_err() {
        return Some(Err(HerdrError::new("pasted_not_sent", PASTED_NOT_SENT_MESSAGE)));
    }
    if bridge.send_keys(pane_id, &["Enter".to_owned()]).is_err() {
        return Some(Err(HerdrError::new("pasted_not_sent", PASTED_NOT_SENT_MESSAGE)));
    }
    Some(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::{format_send_anyway_payload, post_paste_ready};

    #[test]
    fn format_send_anyway_payload_strips_markers_and_frames_all() {
        assert_eq!(format_send_anyway_payload("hello"), "\x1b[200~hello\x1b[201~");
        assert_eq!(format_send_anyway_payload("\x1b[200~a\x1b[201~b"), "\x1b[200~ab\x1b[201~");
        assert_eq!(format_send_anyway_payload("l1\n\x1b[201~l2\nl3"), "\x1b[200~l1\nl2\nl3\x1b[201~");
    }

    #[test]
    fn post_paste_ready_handles_wrapped_cjk_codex_folded_and_same_prefix_draft() {
        let r = "──────────────────────────────────────────────────";
        let cjk = "这是一段用于验证长中文折行粘贴之后是否能够正确识别的测试文本";
        let scr_cjk = format!("{r}\n❯ drafti这是一段用于\n  验证长中文折行粘贴之后\n{r}\n  ⏸ manual mode on\n");
        assert_eq!(post_paste_ready("claude", &scr_cjk, "drafti", cjk).unwrap(), true);
        let scr_codex = format!("{r}\n› drafti [Pasted Content 1234 chars]\n{r}\n  gpt-6.2-sol · 100% left\n");
        assert_eq!(post_paste_ready("codex", &scr_codex, "drafti", cjk).unwrap(), true);
        let scr_same = format!("{r}\n❯ 相同前缀草稿内容在这里\n{r}\n  ⏸ manual mode on\n");
        assert_eq!(post_paste_ready("claude", &scr_same, "相同前缀草稿内容在这里", "相同前缀草稿内容在这里并续写").unwrap(), false);
        let scr_same_gained = format!("{r}\n❯ 相同前缀草稿内容在这里相同前缀草稿内容在这里并续写\n{r}\n  ⏸ manual mode on\n");
        assert_eq!(post_paste_ready("claude", &scr_same_gained, "相同前缀草稿内容在这里", "相同前缀草稿内容在这里并续写").unwrap(), true);
        let lines40: String = (1..=40).map(|i| if i == 1 { "HEAD_L01_S217".into() } else if i == 40 { "TAIL_L40_S217".into() } else { format!("MID_L{i:02}_S217") }).collect::<Vec<_>>().join("\n");
        let scr_codex40 = "  Local  ^x b cycle\n\n› MID_L19_S217   ↑\n  MID_L20_S217\n  MID_L39_S217\n  TAIL_L40_S217\n";
        assert_eq!(post_paste_ready("codex", scr_codex40, "drafti", &lines40).unwrap(), true);
        let scr_same_tail = format!("{r}\n❯ prefix_TAIL_L40_S217\n{r}\n  ⏸ manual mode on\n");
        assert_eq!(post_paste_ready("claude", &scr_same_tail, "prefix_TAIL_L40_S217", "other_TAIL_L40_S217").unwrap(), false);
    }

    #[test]
    fn i680_unsafe_placeholder_rejected_and_strict_needle_len_plus_positives() {
        let r = "──────────────────────────────────────────────────";
        let agy_unsafe = format!("{r}\n> no editor configured and no fallback editor found, set $editor or configure in /settings\n{r}\n  auto · Gemini Neon · medium\n");
        assert_eq!(post_paste_ready("agy", &agy_unsafe, "drafti", "hello").unwrap_err().code, "pasted_not_sent");
        let scr_typed1 = format!("{r}\n❯ 相同前缀草稿内容在这里x\n{r}\n  ⏸ manual mode on\n");
        assert_eq!(post_paste_ready("claude", &scr_typed1, "相同前缀草稿内容在这里", "相同前缀草稿内容在这里并续写").unwrap(), false);
        let scr_short = format!("{r}\n❯ draftiok\n{r}\n  ⏸ manual mode on\n");
        assert_eq!(post_paste_ready("claude", &scr_short, "drafti", "ok").unwrap(), true);
        let long_msg = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let scr_long = format!("{r}\n❯ drafti{long_msg}\n{r}\n  ⏸ manual mode on\n");
        assert_eq!(post_paste_ready("claude", &scr_long, "drafti", long_msg).unwrap(), true);
        let scr_folded_nbsp = format!("{r}\n❯\u{a0}[Pasted text #1 +11 lines]\n{r}\n  ⏸ manual mode on\n");
        assert_eq!(post_paste_ready("claude", &scr_folded_nbsp, "drafti", long_msg).unwrap(), true);
    }
}
