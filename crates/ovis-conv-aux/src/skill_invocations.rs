use std::sync::OnceLock;

use js_blank::{is_js_whitespace, js_trim, js_trim_start};
use ovis_agent_rules::skill_activity::{SkillActivity, SkillEvidence, SkillStatus};
pub use ovis_devin_muse_pack::{
    devin_prompt_skill, devin_session_skills, devin_tool_skill, devin_user_text,
};
pub use ovis_opencode_core::opencode::opencode_skill_invocation;
use ovis_skills_scanner::claude::claude_command_names;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const JS_WS_CLASS: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

/// Result of parsing a recorded Claude command echo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeCommandEcho {
    pub text: String,
    pub skill: SkillActivity,
}

fn agy_envelope_tag_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"</?(?:USER_REQUEST|ADDITIONAL_METADATA)>").ok())
        .as_ref()
}

fn agy_first_mention_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = concat!(
            r"^<ADDITIONAL_METADATA>\nThe current local time is: [^\n]*\n\n",
            r"The user has mentioned some items in the form @\[ITEM\]\. ",
            r"Here is extra information about the items that were mentioned by the user, ",
            r"in the order that they appear:\n\n",
            r"/([^\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}()<>]{1,200}) ",
            r"is a \[Slash Command\]:\n<SKILL>The user has explicitly invoked the ",
            r"\(([^()\r\n<>]{1,200})\) skill\.",
        );
        Regex::new(pattern).ok()
    })
    .as_ref()
}

fn claude_command_echo_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(
            r"^<command-message>([\p{{L}}\p{{N}}_:-]+)</command-message>{ws}*<command-name>/([\p{{L}}\p{{N}}_:-]+)</command-name>{ws}*<command-args>([\s\S]*)</command-args>$",
            ws = JS_WS_CLASS,
        );
        Regex::new(&pattern).ok()
    })
    .as_ref()
}

fn grok_prompt_skill_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(
            r"^/([\p{{L}}\p{{N}}_.:-]{{1,200}})(?:{ws}|$)",
            ws = JS_WS_CLASS,
        );
        Regex::new(&pattern).ok()
    })
    .as_ref()
}

/// Checks whether `/name` appears in `request` bounded by start/JS-whitespace and end/JS-whitespace.
fn request_mentions_slash_command(request: &str, name: &str) -> bool {
    let needle = format!("/{name}");
    let mut search_from = 0usize;
    while let Some(rel) = request[search_from..].find(&needle) {
        let start = search_from + rel;
        let end = start + needle.len();
        let before_ok = start == 0
            || request[..start]
                .chars()
                .next_back()
                .is_some_and(is_js_whitespace);
        let after_ok =
            end == request.len() || request[end..].chars().next().is_some_and(is_js_whitespace);
        if before_ok && after_ok {
            return true;
        }
        search_from = start + 1;
    }
    false
}

/// Extracts the explicitly invoked Agy skill from `request` and `metadata`.
///
/// Only the first item sits before any skill body: a later one could be text inside a body, so it
/// gives no row, and a request holding the envelope's own tags gives none either.
#[must_use]
pub fn agy_invoked_skills(request: &str, metadata: &str) -> Vec<SkillActivity> {
    if agy_envelope_tag_re().is_some_and(|re| re.is_match(request)) {
        return Vec::new();
    }
    let trimmed = js_trim_start(metadata);
    let Some(caps) = agy_first_mention_re().and_then(|re| re.captures(trimmed)) else {
        return Vec::new();
    };
    let (Some(cmd), Some(skill)) = (caps.get(1), caps.get(2)) else {
        return Vec::new();
    };
    if cmd.as_str() != skill.as_str() {
        return Vec::new();
    }
    let name = cmd.as_str();
    if request_mentions_slash_command(request, name) {
        vec![SkillActivity {
            name: name.to_string(),
            evidence: SkillEvidence::Instructions,
            status: SkillStatus::Loaded,
            path: None,
        }]
    } else {
        Vec::new()
    }
}

/// Parses a recorded Claude command echo, rejecting built-in Claude commands and arbitrary XML.
#[must_use]
pub fn claude_command_echo(text: &str) -> Option<ClaudeCommandEcho> {
    let trimmed = js_trim(text);
    let caps = claude_command_echo_re()?.captures(trimmed)?;
    let msg = caps.get(1)?.as_str();
    let cmd = caps.get(2)?.as_str();
    if msg != cmd || msg.is_empty() {
        return None;
    }
    if claude_command_names().iter().any(|builtin| builtin == msg) {
        return None;
    }
    let args = caps.get(3).map_or("", |m| js_trim(m.as_str()));
    let formatted = if args.is_empty() {
        format!("/{msg}")
    } else {
        format!("/{msg} {args}")
    };
    Some(ClaudeCommandEcho {
        text: formatted,
        skill: SkillActivity {
            name: msg.to_string(),
            evidence: SkillEvidence::Invocation,
            status: SkillStatus::Requested,
            path: None,
        },
    })
}

/// Extracts a Grok 1.0.67 TUI skill invocation marker from a chunk's content object.
#[must_use]
pub fn grok_prompt_skill(content: &Value) -> Option<SkillActivity> {
    let meta = content.as_object()?.get("_meta")?.as_object()?;
    if meta.get("displayAsSkill").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let display_text = meta.get("displayText").and_then(Value::as_str)?;
    let caps = grok_prompt_skill_re()?.captures(display_text)?;
    let name = caps.get(1)?.as_str();
    Some(SkillActivity {
        name: name.to_string(),
        evidence: SkillEvidence::Invocation,
        status: SkillStatus::Requested,
        path: None,
    })
}
