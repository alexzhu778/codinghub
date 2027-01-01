use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::posix_path::{posix_basename, posix_dirname};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillEvidence {
    Invocation,
    Instructions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillStatus {
    Requested,
    Loaded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillActivity {
    pub name: String,
    pub evidence: SkillEvidence,
    pub status: SkillStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillPromptResult {
    pub skills: Vec<SkillActivity>,
    pub request: String,
}

fn label(value: Option<&str>) -> Option<String> {
    let s = value?;
    let utf16_len = s.encode_utf16().count();
    if utf16_len == 0 || utf16_len > 200 || s.contains(['\r', '\n', '<', '>']) {
        return None;
    }
    Some(s.to_string())
}

fn label_value(value: Option<&Value>) -> Option<String> {
    label(value.and_then(Value::as_str))
}

pub fn skill_document(path: &str) -> Option<SkillActivity> {
    if path.encode_utf16().count() > 4096 || path.contains(['\r', '\n']) {
        return None;
    }
    let normalized = path.replace('\\', "/");
    if !normalized.ends_with("/SKILL.md") {
        return None;
    }
    let dir = posix_dirname(&normalized);
    let name = label(Some(posix_basename(dir)))?;
    if name == "." {
        return None;
    }
    Some(SkillActivity {
        name,
        path: Some(path.to_string()),
        evidence: SkillEvidence::Instructions,
        status: SkillStatus::Loaded,
    })
}

pub fn skill_document_value(value: Option<&Value>) -> Option<SkillActivity> {
    skill_document(value.and_then(Value::as_str)?)
}

fn selected_skill_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?s)^<skill>\s*<name>([^<>\r\n]+)</name>\s*<path>([^<>\r\n]+)</path>.*</skill>$",
        )
        .ok()
    })
    .as_ref()
}

pub fn selected_skill(text: &str) -> Option<SkillActivity> {
    let re = selected_skill_regex()?;
    let caps = re.captures(text.trim())?;
    let name = label(caps.get(1).map(|m| m.as_str()))?;
    let mut doc = skill_document(caps.get(2)?.as_str())?;
    doc.name = name;
    Some(doc)
}

fn skill_instruction_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?s)^The user explicitly invoked the "([^"]+)" skill\. Follow the instructions in <skill-instruction> as binding for this request, while respecting higher-priority instructions\.\n\n<skill-instruction name="([^"]+)" location="([^"]+)">\n.*?\n</skill-instruction>"#,
        )
        .ok()
    })
    .as_ref()
}

fn user_request_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)^\n\n<user-request>\n(.*?)\n</user-request>$").ok())
        .as_ref()
}

fn legacy_skill_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?s)^<skill name="([^"]+)" location="([^"]+)">\n.*?\n</skill>(?:\n\n(.+))?$"#)
            .ok()
    })
    .as_ref()
}

fn loaded_skill(name: Option<&str>, location: Option<&str>) -> Option<SkillActivity> {
    let skill = label(name)?;
    let location = location?;
    let utf16_len = location.encode_utf16().count();
    if utf16_len == 0 || utf16_len > 4096 || location.contains(['\r', '\n']) {
        return None;
    }
    Some(SkillActivity {
        name: skill,
        path: Some(location.to_string()),
        evidence: SkillEvidence::Instructions,
        status: SkillStatus::Loaded,
    })
}

pub fn skill_invocation_prompt(text: &str) -> Option<SkillPromptResult> {
    let instr_re = skill_instruction_regex()?;
    let mut skills: Vec<SkillActivity> = Vec::new();
    let mut remainder = text;
    let mut current = instr_re.captures(remainder);

    while let Some(caps) = current {
        let m0 = caps.get(0)?;
        let n1 = caps.get(1).map(|m| m.as_str());
        let n2 = caps.get(2).map(|m| m.as_str());
        let loc = caps.get(3).map(|m| m.as_str());
        if n1 != n2 {
            return None;
        }
        let skill = loaded_skill(n1, loc)?;
        skills.push(skill);
        remainder = &remainder[m0.end()..];
        if !remainder.starts_with("\n\nThe user explicitly invoked the ") {
            break;
        }
        remainder = &remainder[2..];
        current = instr_re.captures(remainder);
        current.as_ref()?;
    }

    if !skills.is_empty() {
        if remainder.is_empty() {
            return Some(SkillPromptResult {
                skills,
                request: String::new(),
            });
        }
        let req_re = user_request_regex()?;
        let req_caps = req_re.captures(remainder)?;
        return Some(SkillPromptResult {
            skills,
            request: req_caps.get(1)?.as_str().trim().to_string(),
        });
    }

    let legacy_re = legacy_skill_regex()?;
    let legacy = legacy_re.captures(text)?;
    let skill = loaded_skill(
        legacy.get(1).map(|m| m.as_str()),
        legacy.get(2).map(|m| m.as_str()),
    )?;
    let request = legacy
        .get(3)
        .map_or_else(String::new, |m| m.as_str().trim().to_string());
    Some(SkillPromptResult {
        skills: vec![skill],
        request,
    })
}

pub fn skill_prompt_message(value: &Value) -> Option<SkillPromptResult> {
    let entry = value.as_object()?;
    if entry.get("type").and_then(Value::as_str) != Some("custom_message")
        || entry.get("customType").and_then(Value::as_str) != Some("skill-prompt")
        || entry.get("display") == Some(&Value::Bool(false))
    {
        return None;
    }
    let details = entry.get("details").and_then(Value::as_object)?;
    let name = label_value(details.get("name"))?;
    let args = match details.get("args") {
        None => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return None,
    };
    let path = details
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_string);
    let skill = SkillActivity {
        name: name.clone(),
        path,
        evidence: SkillEvidence::Instructions,
        status: SkillStatus::Loaded,
    };
    let request = match args {
        Some(a) if !a.is_empty() => format!("/skill:{name} {a}"),
        _ => format!("/skill:{name}"),
    };
    Some(SkillPromptResult {
        skills: vec![skill],
        request,
    })
}

fn hermes_single_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^\[IMPORTANT: The user has invoked the "([^"\r\n]+)" skill, indicating they want you to follow its instructions\. The full skill content is loaded below\.\]\n\n"#).ok()
    })
    .as_ref()
}

fn hermes_bundle_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^\[IMPORTANT: The user has invoked the "([^"\r\n]+)" skill bundle, loading ([0-9]+) skills together\. Treat every skill below as active guidance for this turn\.\]\n\n"#).ok()
    })
    .as_ref()
}

fn hermes_directory_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n\[Skill directory: ([^\r\n]+)\]\n").ok())
        .as_ref()
}

fn hermes_bundle_metadata_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?s)^Bundle: ([^\r\n]+)\nSkills loaded: ([^\r\n]+)(?:\n\nUser instruction: (.*))?$",
        )
        .ok()
    })
    .as_ref()
}

pub fn hermes_skill_prompt(text: &str) -> Option<SkillPromptResult> {
    let single = hermes_single_regex()?.captures(text);
    let bundle = hermes_bundle_regex()?.captures(text);
    let raw_name = single
        .as_ref()
        .and_then(|c| c.get(1))
        .or_else(|| bundle.as_ref().and_then(|c| c.get(1)))
        .map(|m| m.as_str());
    let name = label(raw_name)?;
    let dir_re = hermes_directory_regex()?;

    let mut skills: Vec<SkillActivity> = Vec::new();
    let mut instruction = String::new();

    if single.is_some() {
        let marker =
            "\n\nThe user has provided the following instruction alongside the skill invocation: ";
        let index = match text.rfind(marker) {
            Some(last) if dir_re.is_match(&text[..last]) => Some(last),
            _ => None,
        };
        let search_slice = match index {
            Some(idx) => &text[..idx],
            None => text,
        };
        let dir_caps = dir_re.captures(search_slice)?;
        let dir = dir_caps.get(1)?.as_str();
        let skill = loaded_skill(Some(&name), Some(&format!("{dir}/SKILL.md")))?;
        skills.push(skill);
        if let Some(idx) = index {
            instruction = text[idx + marker.len()..].trim().to_string();
        }
    } else if let Some(bundle_caps) = bundle {
        let bundle_prefix_len = bundle_caps.get(0)?.end();
        let expected_count: usize = bundle_caps.get(2)?.as_str().parse().ok()?;
        let marker = format!("\n\n[Loaded as part of the \"{name}\" skill bundle.]\n\n");
        let mut blocks: Vec<&str> = text[bundle_prefix_len..].split(&marker).collect();
        let header = if blocks.is_empty() {
            ""
        } else {
            blocks.remove(0)
        };
        let meta_caps = hermes_bundle_metadata_regex()?.captures(header)?;
        if meta_caps.get(1)?.as_str() != name || blocks.len() != expected_count {
            return None;
        }
        let names: Vec<&str> = meta_caps.get(2)?.as_str().split(", ").collect();
        if names.len() != blocks.len() {
            return None;
        }
        for (idx, body) in blocks.iter().enumerate() {
            let dir_caps = dir_re.captures(body)?;
            let dir = dir_caps.get(1)?.as_str();
            let skill = loaded_skill(Some(names[idx]), Some(&format!("{dir}/SKILL.md")))?;
            skills.push(skill);
        }
        if let Some(instr) = meta_caps.get(3) {
            instruction = instr.as_str().trim().to_string();
        }
    }

    let request = if instruction.is_empty() {
        format!("/{name}")
    } else {
        format!("/{name} {instruction}")
    };
    Some(SkillPromptResult { skills, request })
}

pub fn invoked_skill(name: &str, input: &Map<String, Value>) -> Option<SkillActivity> {
    if name != "Skill" {
        return None;
    }
    let skill = label_value(input.get("skill"))?;
    Some(SkillActivity {
        name: skill,
        evidence: SkillEvidence::Invocation,
        status: SkillStatus::Requested,
        path: None,
    })
}

pub fn codex_read_skills(value: &Value) -> Vec<SkillActivity> {
    let Some(item) = value.as_object() else {
        return Vec::new();
    };
    if item.get("type").and_then(Value::as_str) != Some("CommandExecution") {
        return Vec::new();
    }
    let Some(parsed_cmd) = item.get("parsed_cmd").and_then(Value::as_array) else {
        return Vec::new();
    };
    let status_str = item.get("status").and_then(Value::as_str);
    if status_str != Some("completed") && status_str != Some("failed") {
        return Vec::new();
    }
    let status = match item.get("exit_code") {
        Some(Value::Number(n)) if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) => {
            SkillStatus::Loaded
        }
        Some(Value::Number(_)) => SkillStatus::Failed,
        _ => return Vec::new(),
    };
    let mut results = Vec::new();
    for entry in parsed_cmd {
        if let Some(cmd) = entry.as_object() {
            if cmd.get("type").and_then(Value::as_str) == Some("read") {
                if let Some(mut skill) = skill_document_value(cmd.get("path")) {
                    skill.status = status;
                    results.push(skill);
                }
            }
        }
    }
    results
}

fn codex_shell_read_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^(?:cat|head(?:\s+-n\s+[0-9]+)?|sed\s+-n\s+['"]?[0-9]+(?:,[0-9]+)?p['"]?)\s+(?:"([^"\n]+)"|'([^'\n]+)'|(\S+))\s*$"#,
        )
        .ok()
    })
    .as_ref()
}

fn non_null_value<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        Some(v) if !v.is_null() => Some(v),
        _ => b,
    }
}

pub fn codex_read_call(name: &str, args: &Map<String, Value>) -> Option<SkillActivity> {
    if name == "read_file" || name == "Read" {
        let mut skill =
            skill_document_value(non_null_value(args.get("file_path"), args.get("path")))?;
        skill.status = SkillStatus::Requested;
        return Some(skill);
    }
    if name != "exec_command" && name != "shell_command" && name != "shell" {
        return None;
    }
    let cmd = non_null_value(args.get("cmd"), args.get("command")).and_then(Value::as_str)?;
    if cmd.contains(['\n', ';', '&', '|', '<', '>', '`', '$']) {
        return None;
    }
    let caps = codex_shell_read_regex()?.captures(cmd.trim())?;
    let path = caps
        .get(1)
        .or_else(|| caps.get(2))
        .or_else(|| caps.get(3))?
        .as_str();
    let mut skill = skill_document(path)?;
    skill.status = SkillStatus::Requested;
    Some(skill)
}
