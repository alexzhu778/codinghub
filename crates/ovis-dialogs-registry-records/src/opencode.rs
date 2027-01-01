use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::core_compat::shared::{
    AnswerStep, CARD_BODY_MAX, CardWords, DialogReader, DialogReaderOptions, HashedOverrides,
    ListMode, OpenCodePermissionDecision, OpenCodePermissionMeta, ParsedPrompt, PromptDraft,
    PromptDraftOption, PromptInternal, PromptKind, RereadMode, TypedEditorAnswer, cached_regex,
    dialog_reader, editor_rows_match, finish_prompt, key, key_steps_str, own, own_vars,
    plain_lines,
};
use crate::js_blank::{is_js_whitespace, js_trim};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodePermissionSource {
    #[serde(rename = "messageID", default)]
    pub message_id: String,
    #[serde(rename = "callID", alias = "id", default)]
    pub call_id: String,
}

/// A request OpenCode 2's permission service holds for a session's tool call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenCodePermissionRequest {
    pub id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub action: String,
    pub resources: Vec<String>,
    #[serde(default)]
    pub save: Option<Vec<String>>,
    #[serde(default)]
    pub metadata: Option<Map<String, Value>>,
    #[serde(default)]
    pub source: Option<OpenCodePermissionSource>,
    #[serde(default)]
    pub input: Option<Map<String, Value>>,
}

/// OpenCode v2's native question reader (never reads a screen).
pub fn native_question_reader() -> DialogReader {
    DialogReader {
        id: "opencode-question".to_string(),
        agents: vec!["opencode".to_string()],
        priority: 0,
        kind: None,
        echo_of: None,
        chrome_start: None,
        parse_fn: Arc::new(|_, _| None),
        reread: RereadMode::BeforeCommit,
        list: ListMode::None,
        interaction_fn: None,
    }
}

/// OpenCode v2's native permission reader (never reads a screen).
pub fn native_permission_reader() -> DialogReader {
    DialogReader {
        id: "opencode-permission".to_string(),
        agents: vec!["opencode".to_string()],
        priority: 0,
        kind: None,
        echo_of: None,
        chrome_start: None,
        parse_fn: Arc::new(|_, _| None),
        reread: RereadMode::BeforeCommit,
        list: ListMode::None,
        interaction_fn: None,
    }
}

fn permission_words(request: &OpenCodePermissionRequest) -> Option<(CardWords, Option<String>)> {
    let listed: Vec<&str> = request
        .resources
        .iter()
        .map(String::as_str)
        .filter(|resource| *resource != "*")
        .collect();

    if request.action == "shell" {
        let cmd = request
            .input
            .as_ref()
            .and_then(|input| input.get("command"))
            .and_then(Value::as_str)?;
        if cmd.is_empty() {
            return None;
        }
        return Some((
            CardWords::Owned(own("Run a shell command")),
            Some(format!("$ {cmd}")),
        ));
    }

    if request.action == "edit" {
        let files = request
            .metadata
            .as_ref()
            .and_then(|m| m.get("files"))
            .and_then(Value::as_array)?;
        if files.is_empty() {
            return None;
        }
        let mut patches = Vec::with_capacity(files.len());
        for file in files {
            let patch = file
                .as_object()
                .and_then(|obj| obj.get("patch"))
                .and_then(Value::as_str)?;
            patches.push(patch);
        }
        return Some((
            CardWords::Owned(own_vars(
                "Edit {file}",
                vec![("file", listed.join(", ").into())],
            )),
            Some(patches.join("\n")),
        ));
    }

    if request.action == "webfetch" {
        let url = request
            .metadata
            .as_ref()
            .and_then(|m| m.get("url"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| listed.join(", "));
        return Some((
            CardWords::Owned(own_vars("Fetch {url}", vec![("url", url.into())])),
            None,
        ));
    }

    if request.action == "external_directory" {
        let joined = listed.join("\n");
        let body = if joined.is_empty() {
            None
        } else {
            Some(joined)
        };
        return Some((
            CardWords::Owned(own("Access a folder outside the project")),
            body,
        ));
    }

    let tool_input = request.metadata.as_ref().and_then(|m| m.get("input"));
    let body = match tool_input {
        None => {
            let joined = listed.join("\n");
            if joined.is_empty() {
                None
            } else {
                Some(joined)
            }
        }
        Some(val) => serde_json::to_string_pretty(val).ok(),
    };
    Some((
        CardWords::Owned(own_vars(
            "Use the tool {tool}",
            vec![("tool", request.action.clone().into())],
        )),
        body,
    ))
}

/// Builds a card for a pending OpenCode v2 permission request, or `None` if it cannot be shown whole.
pub fn open_code_permission_prompt(request: &OpenCodePermissionRequest) -> Option<ParsedPrompt> {
    let (question, body) = permission_words(request)?;
    if let Some(ref b) = body
        && b.encode_utf16().count() > CARD_BODY_MAX
    {
        return None;
    }

    let save = request.save.as_deref().unwrap_or(&[]);
    let mut options: Vec<PromptDraftOption> = Vec::with_capacity(3);
    let mut decisions: Vec<OpenCodePermissionDecision> = Vec::with_capacity(3);

    options.push(PromptDraftOption::new(own("Allow once"), None));
    decisions.push(OpenCodePermissionDecision::Once);

    if !save.is_empty() {
        let desc = if save.len() == 1 && save[0] == "*" {
            own_vars(
                "Allows every {action} request in this project from now on",
                vec![("action", request.action.clone().into())],
            )
        } else {
            own_vars(
                "Allows these in this project from now on: {patterns}",
                vec![("patterns", save.join(", ").into())],
            )
        };
        options.push(PromptDraftOption::new(
            own("Always allow"),
            Some(CardWords::Owned(desc)),
        ));
        decisions.push(OpenCodePermissionDecision::Always);
    }

    options.push(PromptDraftOption::new(own("Deny"), None));
    decisions.push(OpenCodePermissionDecision::Reject);

    Some(finish_prompt(
        "opencode",
        PromptDraft {
            kind: PromptKind::Approval,
            title: own("Permission request").into(),
            question,
            body: body.map(CardWords::from),
            options,
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "opencode-permission".to_string(),
            menu_labels: Vec::new(),
            selected_index: 0,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            open_code_permission: Some(OpenCodePermissionMeta {
                request_id: request.id.clone(),
                session_id: request.session_id.clone(),
                decisions,
            }),
            ..Default::default()
        },
        HashedOverrides {
            call: Some(format!("{}:{}", request.session_id, request.id)),
            ..Default::default()
        },
    ))
}

const CUSTOM_LABEL: &str = "Type your own answer";

fn row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^ *┃(?: {2}(.*))?$")
}

fn option_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(\d+)\. (.+)$")
}

fn footer_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^↑↓ select {2}enter submit {2}esc dismiss$")
}

fn footer_keys_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^↑↓ +enter +esc$")
}

fn footer_words_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^select +submit +dismiss$")
}

fn v2_form_header_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:Field \d+ of \d+|Review)(?: · |$)")
}

fn starts_with_three_spaces_and_non_ws(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("   ") else {
        return false;
    };
    rest.chars().next().is_some_and(|ch| !is_js_whitespace(ch))
}

fn read_opencode_v1_question(
    screen: &str,
    answer: Option<&TypedEditorAnswer<'_>>,
) -> Option<ParsedPrompt> {
    let row_re = row_re()?;
    let option_re = option_re()?;
    let footer_re = footer_re()?;
    let footer_keys_re = footer_keys_re()?;
    let footer_words_re = footer_words_re()?;
    let v2_header_re = v2_form_header_re()?;

    let lines = plain_lines(screen, true);
    let mut end_opt: Option<usize> = lines.len().checked_sub(1);
    while let Some(end) = end_opt {
        let line = &lines[end];
        let skip = if line.is_empty() {
            true
        } else if let Some(caps) = row_re.captures(line) {
            caps.get(1).is_none()
        } else {
            false
        };
        if !skip {
            break;
        }
        end_opt = end.checked_sub(1);
    }
    let end = end_opt?;

    let row = |index: usize| -> Option<&str> {
        let line = lines.get(index).map(String::as_str).unwrap_or("");
        let caps = row_re.captures(line)?;
        Some(caps.get(1).map(|m| m.as_str()).unwrap_or(""))
    };

    let footer = if footer_re.is_match(row(end).unwrap_or("")) {
        end
    } else if end > 0
        && footer_words_re.is_match(row(end).unwrap_or(""))
        && footer_keys_re.is_match(row(end - 1).unwrap_or(""))
    {
        end - 1
    } else {
        return None;
    };

    if footer == 0 || row(footer - 1) != Some("") {
        return None;
    }

    let mut top = footer - 1;
    while top > 0 && row(top - 1).is_some() {
        top -= 1;
    }

    let body: Vec<&str> = lines[top..footer - 1]
        .iter()
        .map(|line| {
            row_re
                .captures(line)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str())
                .unwrap_or("")
        })
        .collect();

    if body.iter().any(|text| v2_header_re.is_match(text)) {
        return None;
    }

    let first = body.iter().position(|text| option_re.is_match(text))?;
    if first < 2 || !body[first - 1].is_empty() {
        return None;
    }

    let question_joined = body[..first - 1]
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let question = js_trim(&question_joined).to_string();
    if question.is_empty() {
        return None;
    }

    struct RawOption {
        label: String,
        description: Option<String>,
    }

    let mut options: Vec<RawOption> = Vec::new();
    for (index, &text) in body.iter().enumerate() {
        if index < first {
            continue;
        }
        if let Some(caps) = option_re.captures(text) {
            let num: usize = caps.get(1)?.as_str().parse().ok()?;
            if num != options.len() + 1 {
                return None;
            }
            let label = js_trim(caps.get(2)?.as_str()).to_string();
            options.push(RawOption {
                label: label.clone(),
                description: None,
            });
            if let Some(ans) = answer
                && ans.prompt.custom_menu_index == Some(options.len() - 1)
            {
                if label != CUSTOM_LABEL {
                    return None;
                }
                let field = &body[index + 1..];
                if field.len() >= 6
                    || !field
                        .iter()
                        .all(|line| line.starts_with("   ") || line.is_empty())
                {
                    return None;
                }
                let rows: Vec<String> = field
                    .iter()
                    .map(|line| line.strip_prefix("   ").unwrap_or("").to_string())
                    .collect();
                if !editor_rows_match(&rows, ans.text) || editor_rows_match(&rows, CUSTOM_LABEL) {
                    return None;
                }
                break;
            }
        } else if starts_with_three_spaces_and_non_ws(text) && !options.is_empty() {
            if let Some(last) = options.last_mut() {
                let piece = js_trim(text);
                match last.description {
                    Some(ref mut desc) => {
                        desc.push(' ');
                        desc.push_str(piece);
                    }
                    None => {
                        last.description = Some(piece.to_string());
                    }
                }
            }
        } else if !text.is_empty() {
            return None;
        }
    }

    if options.len() < 2 || options.len() > 9 {
        return None;
    }

    let custom = if options.last().map(|o| o.label.as_str()) == Some(CUSTOM_LABEL) {
        Some(options.len() - 1)
    } else {
        None
    };

    let digit = |index: usize| AnswerStep::text((index + 1).to_string());
    let menu_labels: Vec<String> = options.iter().map(|o| o.label.clone()).collect();
    let option_steps: Vec<Vec<AnswerStep>> = (0..options.len()).map(|i| vec![digit(i)]).collect();
    let draft_options: Vec<PromptDraftOption> = options
        .into_iter()
        .map(|o| PromptDraftOption::new(o.label, o.description.map(CardWords::from)))
        .collect();

    let custom_steps = custom.map(|custom_idx| {
        Arc::new(move |text: &str, _picked: Option<&[usize]>| {
            let mut steps = vec![digit(custom_idx), AnswerStep::text(text)];
            steps.extend(key_steps_str(&[key::ENTER]));
            steps
        }) as Arc<dyn Fn(&str, Option<&[usize]>) -> Vec<AnswerStep> + Send + Sync>
    });

    Some(finish_prompt(
        "opencode",
        PromptDraft {
            kind: PromptKind::Question,
            title: own("Question").into(),
            question: CardWords::from(question),
            body: None,
            options: draft_options,
            multi_select: false,
            custom_option_index: custom,
            ..Default::default()
        },
        PromptInternal {
            responder: "opencode-v1-question".to_string(),
            menu_labels,
            selected_index: 0,
            checked_option_indices: Vec::new(),
            custom_menu_index: custom,
            reject_with_escape_index: None,
            option_steps: Some(option_steps),
            custom_steps,
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

/// Parses an OpenCode 1.x question prompt off the screen.
pub fn parse_opencode_v1_question(screen: &str) -> Option<ParsedPrompt> {
    read_opencode_v1_question(screen, None)
}

pub fn opencode_v1_custom_editor_matches(screen: &str, answer: &TypedEditorAnswer<'_>) -> bool {
    let Some(shown) = read_opencode_v1_question(screen, Some(answer)) else {
        return false;
    };
    shown.prompt.id == answer.prompt.prompt.id
        && shown.custom_menu_index == answer.prompt.custom_menu_index
}

pub fn opencode_v1_question_active(screen: &str) -> bool {
    parse_opencode_v1_question(screen).is_some()
}

pub fn v1_question_reader() -> DialogReader {
    dialog_reader(
        "opencode-v1-question",
        &["opencode"],
        90,
        |screen, _| parse_opencode_v1_question(screen),
        DialogReaderOptions::default(),
    )
}

pub fn readers() -> Vec<DialogReader> {
    vec![
        native_question_reader(),
        native_permission_reader(),
        v1_question_reader(),
    ]
}
