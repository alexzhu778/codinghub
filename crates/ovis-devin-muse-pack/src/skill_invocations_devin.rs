//! Port of `ovis/server/skill-invocations/devin.ts`.
//!
//! Recognizes Devin CLI skill invocations from `cogs_json`, expanded prompt slash commands,
//! `skill` tool calls, and ACP content blocks.

use std::sync::OnceLock;

use indexmap::IndexSet;
use ovis_agent_rules::skill_activity::{SkillActivity, SkillEvidence, SkillStatus};
use regex::Regex;
use serde_json::{Map, Value};

const MAX_COGS_BYTES: usize = 8 * 1024 * 1024;

/// JavaScript `\s` whitespace character class (matching ECMAScript RegExp `\s`).
const JS_WS_CLASS: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";
const NOT_JS_WS_SLASH_ANGLE: &str = r"[^\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}/<>]";

fn cog_skill_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"^skill/({NOT_JS_WS_SLASH_ANGLE}{{1,200}})$")).ok())
        .as_ref()
}

fn prompt_skill_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"^/({NOT_JS_WS_SLASH_ANGLE}{{1,200}})(?:{JS_WS_CLASS}|$)"
        ))
        .ok()
    })
    .as_ref()
}

fn tool_skill_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"^{NOT_JS_WS_SLASH_ANGLE}{{1,200}}$")).ok())
        .as_ref()
}

fn user_slash_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"^/[\p{{L}}\p{{N}}_:-]+(?:{JS_WS_CLASS}|$)")).ok())
        .as_ref()
}

/// The skills a session's `cogs_json` keeps active: Devin 3000.11 adds one `skill/<name>` cog
/// per invoked skill.
#[must_use]
pub fn devin_session_skills(cogs: Option<&str>) -> IndexSet<String> {
    let mut names = IndexSet::new();
    let Some(raw) = cogs else {
        return names;
    };
    if raw.encode_utf16().count() > MAX_COGS_BYTES {
        return names;
    }
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return names;
    };
    let Some(re) = cog_skill_re() else {
        return names;
    };
    for cog in items {
        let Some(unique) = cog
            .as_object()
            .and_then(|o| o.get("lifetime"))
            .and_then(Value::as_object)
            .and_then(|l| l.get("Unique"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if let Some(name) = re
            .captures(unique)
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str())
            && !name.is_empty()
        {
            names.insert(name.to_string());
        }
    }
    names
}

/// A typed `/name` Devin expanded into the stored content, for a skill the session records.
#[must_use]
pub fn devin_prompt_skill(
    content: &str,
    typed: &str,
    skills: &IndexSet<String>,
) -> Option<SkillActivity> {
    if typed == content {
        return None;
    }
    let name = prompt_skill_re()?
        .captures(typed)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str())?;
    if !name.is_empty() && skills.contains(name) {
        Some(SkillActivity {
            name: name.to_string(),
            evidence: SkillEvidence::Instructions,
            status: SkillStatus::Loaded,
            path: None,
        })
    } else {
        None
    }
}

/// Devin's `skill` tool names the skill it invokes in `skill`.
#[must_use]
pub fn devin_tool_skill(
    name: &str,
    args: &Map<String, Value>,
    status: Option<&str>,
) -> Option<SkillActivity> {
    if name != "skill" {
        return None;
    }
    let skill_name = args.get("skill").and_then(Value::as_str)?;
    if !tool_skill_re()?.is_match(skill_name) {
        return None;
    }
    let skill_status = match status {
        Some("completed") => SkillStatus::Loaded,
        Some("error" | "failed") => SkillStatus::Failed,
        _ => SkillStatus::Requested,
    };
    Some(SkillActivity {
        name: skill_name.to_string(),
        evidence: SkillEvidence::Invocation,
        status: skill_status,
        path: None,
    })
}

/// Devin's recorded ACP blocks retain the user's input before skill expansion.
#[must_use]
pub fn devin_user_text(content: &str, metadata: Option<&Value>) -> String {
    let Some(blocks) = metadata
        .and_then(Value::as_object)
        .and_then(|m| m.get("extensions"))
        .and_then(Value::as_object)
        .and_then(|ext| ext.get("chisel/acp-content-blocks"))
        .and_then(Value::as_array)
    else {
        return content.to_string();
    };
    if blocks.len() != 1 {
        return content.to_string();
    }
    let Some(block) = blocks[0].as_object() else {
        return content.to_string();
    };
    if block.get("type").and_then(Value::as_str) != Some("text") {
        return content.to_string();
    }
    let Some(text) = block.get("text").and_then(Value::as_str) else {
        return content.to_string();
    };
    if user_slash_re().is_some_and(|re| re.is_match(text)) {
        text.to_string()
    } else {
        content.to_string()
    }
}
