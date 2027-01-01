use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::interaction_plan::{InteractionPlan, picker_plan};
use js_blank::{is_js_whitespace, js_trim};

// ---------------------------------------------------------------------------
// Regex caching helper (zero unwrap/expect/panic)
// ---------------------------------------------------------------------------

pub fn cached_regex<'a>(
    cell: &'a OnceLock<Option<Regex>>,
    pattern: &str,
) -> Option<&'a Regex> {
    cell.get_or_init(|| Regex::new(pattern).ok()).as_ref()
}

pub const ANSI_PATTERN: &str = r"\x1b\[[0-?]*[ -/]*[@-~]";
pub const SELECTED_PATTERN: &str = r"^[❯›>]\s*";
pub const DIVIDER_PATTERN: &str = r"^[\s╭╮╰╯├┤┬┴┼─━═╌▔]+$";
pub const SOLID_RULE_PATTERN: &str = r"^[─━]{8,}$";
pub const NUMBERED_OPTION_PATTERN: &str = r"^\s*([›>❯])?\s*(\d+)\.\s+(.+)$";
pub const PI_ROW_PATTERN: &str = r"^([→❯➜])?\s*(?:[✓✔]\s+)?(\S.*)$";
pub const PI_MODEL_HINT_PATTERN: &str =
    r"(?i)enter to select\s*·\s*ctrl\+s to set as default\s*·\s*escape/ctrl\+c to cancel";
pub const PROMPT_LINE_PATTERN: &str = r"^(?:[❯›>➜]|[$#](?:\s|$))|[❯›>$#]$";
pub const PI_MODEL_CURRENT_PATTERN: &str = r"[✓✔]";
pub const PI_MODEL_PROVIDER_PATTERN: &str = r"\[[^\]]+\]";
pub const PI_MODEL_TAIL_PATTERN: &str = r"^\[[^\]]+\](\s*·\s*default)?(\s*[✓✔])?$";

pub fn ansi_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, ANSI_PATTERN)
}

pub fn selected_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, SELECTED_PATTERN)
}

pub fn divider_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, DIVIDER_PATTERN)
}

pub fn solid_rule_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, SOLID_RULE_PATTERN)
}

pub fn numbered_option_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, NUMBERED_OPTION_PATTERN)
}

pub fn pi_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, PI_ROW_PATTERN)
}

pub fn pi_model_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, PI_MODEL_HINT_PATTERN)
}

pub fn prompt_line_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, PROMPT_LINE_PATTERN)
}

pub fn pi_model_tail_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, PI_MODEL_TAIL_PATTERN)
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

pub mod key {
    pub const UP: &str = "up";
    pub const DOWN: &str = "down";
    pub const ENTER: &str = "enter";
    pub const ESCAPE: &str = "esc";
    pub const SPACE: &str = "space";
    pub const TAB: &str = "tab";
    pub const RIGHT: &str = "right";
    pub const LEFT: &str = "left";
    pub const BACKTAB: &str = "shift+tab";
    pub const BACKSPACE: &str = "backspace";
    pub const OPEN_QUEUE: &str = "alt+up";
    pub const CLOSE_QUEUE: &str = "alt+down";
}

// ---------------------------------------------------------------------------
// Skill syntax (from shared/skill-syntax.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSyntax {
    pub skill_triggers: Vec<String>,
    pub inline: Vec<String>,
    pub namespaced: bool,
    pub chip_forms: Vec<String>,
}

pub fn default_skill_syntax() -> SkillSyntax {
    SkillSyntax {
        skill_triggers: vec!["/".to_string()],
        inline: Vec::new(),
        namespaced: false,
        chip_forms: Vec::new(),
    }
}

pub fn skill_syntax(agent: Option<&str>) -> SkillSyntax {
    let Some(agent) = agent else {
        return default_skill_syntax();
    };
    match agent {
        "codex" => SkillSyntax {
            skill_triggers: vec!["$".to_string()],
            inline: vec!["/".to_string(), "$".to_string()],
            namespaced: true,
            chip_forms: Vec::new(),
        },
        "claude" | "omp" => SkillSyntax {
            skill_triggers: vec!["/".to_string()],
            inline: vec!["/".to_string()],
            namespaced: true,
            chip_forms: Vec::new(),
        },
        "pi" | "devin" => SkillSyntax {
            skill_triggers: vec!["/".to_string()],
            inline: Vec::new(),
            namespaced: true,
            chip_forms: Vec::new(),
        },
        "copilot" | "opencode" | "grok" | "agy" => default_skill_syntax(),
        _ => default_skill_syntax(),
    }
}

// ---------------------------------------------------------------------------
// Protocol types (exact JSON field names matching shared/protocol.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptKind {
    Question,
    Approval,
    Plan,
    Menu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextFormat {
    Markdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuedState {
    Collapsed,
    Open,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OptionAction {
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CardTextVar {
    Str(String),
    Num(i64),
    Float(f64),
    Text(CardText),
}

impl From<&str> for CardTextVar {
    fn from(s: &str) -> Self {
        Self::Str(s.to_string())
    }
}

impl From<String> for CardTextVar {
    fn from(s: String) -> Self {
        Self::Str(s)
    }
}

impl From<usize> for CardTextVar {
    fn from(n: usize) -> Self {
        Self::Num(n as i64)
    }
}

impl From<i64> for CardTextVar {
    fn from(n: i64) -> Self {
        Self::Num(n)
    }
}

impl From<CardText> for CardTextVar {
    fn from(t: CardText) -> Self {
        Self::Text(t)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardText {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vars: Option<IndexMap<String, CardTextVar>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OwnText {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<CardText>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<CardText>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<CardText>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<IndexMap<String, CardText>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptions: Option<IndexMap<String, CardText>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<IndexMap<String, CardText>>,
}

impl OwnText {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.question.is_none()
            && self.body.is_none()
            && self.labels.is_none()
            && self.descriptions.is_none()
            && self.steps.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractivePromptStep {
    pub label: String,
    pub answered: bool,
    pub current: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_navigate: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractivePromptAnswer {
    pub question: Option<String>,
    pub answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractivePromptOption {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<OptionAction>,
    pub label: String,
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionPreview {
    pub option_index: usize,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden_lines: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractivePrompt {
    pub id: String,
    pub agent: String,
    pub kind: PromptKind,
    pub title: String,
    pub question: String,
    pub body: Option<String>,
    pub options: Vec<InteractivePromptOption>,
    pub multi_select: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_format: Option<TextFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub optional: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks_with_text: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drafts_saved: Option<bool>,
    pub custom_option_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued: Option<QueuedState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<InteractivePromptStep>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answers: Option<Vec<InteractivePromptAnswer>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_step_back: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_step_next: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_option_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_option_indices: Option<Vec<usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_custom_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_words: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_preview: Option<OptionPreview>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own_text: Option<OwnText>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptAnswerDraft {
    pub option_indices: Vec<usize>,
    pub custom_text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptAnswer {
    pub pane_id: String,
    pub prompt_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_indices: Option<Vec<usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_back: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_next: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<PromptAnswerDraft>,
}

// ---------------------------------------------------------------------------
// Dialog shared types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AnswerStep {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pick: Option<bool>,
}

impl AnswerStep {
    pub fn keys(keys: Vec<String>) -> Self {
        Self {
            keys: Some(keys),
            text: None,
            pick: None,
        }
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self {
            keys: None,
            text: Some(text.into()),
            pick: None,
        }
    }

    pub fn pick() -> Self {
        Self {
            keys: None,
            text: None,
            pick: Some(true),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeSteps {
    pub identity: String,
    pub index: usize,
    pub count: usize,
    pub next: String,
    pub previous: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabIdentity {
    pub identity: String,
    pub index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OmoAskOption {
    pub label: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OmoAskQuestion {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub header: String,
    pub question: String,
    pub multi_select: bool,
    pub options: Vec<OmoAskOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OmoAsk {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub questions: Vec<OmoAskQuestion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OmpFormOther {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<String>>,
    pub text: String,
    pub ticked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OmpFormChoices {
    pub labels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<Vec<String>>>,
    pub checked: Vec<bool>,
    pub multi: bool,
    pub cursor: usize,
    pub other: Option<OmpFormOther>,
    pub caption: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption_rows: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OmpFormChoiceWindow {
    pub shown: OmpFormChoices,
    pub top: bool,
    pub bottom: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReaderContext {
    pub agent: String,
    pub omo_ask: Option<OmoAsk>,
    pub omo_trusted: bool,
    pub omo_open: Vec<OmoAsk>,
    pub sent: Option<String>,
    pub working: bool,
}

impl ReaderContext {
    pub fn for_agent(agent: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            omo_ask: None,
            omo_trusted: true,
            omo_open: Vec::new(),
            sent: None,
            working: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RereadMode {
    #[serde(rename = "each-move")]
    EachMove,
    #[serde(rename = "before-commit")]
    BeforeCommit,
    #[serde(rename = "none")]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ListMode {
    #[serde(rename = "none")]
    None,
    #[serde(rename = "letter-window")]
    LetterWindow,
    #[serde(rename = "slider")]
    Slider,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DialogReaderKind {
    Result,
}

pub type ParseFn = Arc<dyn Fn(&str, &ReaderContext) -> Option<ParsedPrompt> + Send + Sync>;
pub type EchoOfFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;
pub type ChromeStartFn = Arc<dyn Fn(&[String]) -> isize + Send + Sync>;
pub type InteractionFn = Arc<dyn Fn(&ParsedPrompt) -> InteractionPlan + Send + Sync>;

#[derive(Clone)]
pub struct DialogReader {
    pub id: String,
    pub agents: Vec<String>,
    pub priority: i32,
    pub kind: Option<DialogReaderKind>,
    pub echo_of: Option<EchoOfFn>,
    pub chrome_start: Option<ChromeStartFn>,
    pub parse_fn: ParseFn,
    pub reread: RereadMode,
    pub list: ListMode,
    pub interaction_fn: Option<InteractionFn>,
}

impl std::fmt::Debug for DialogReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DialogReader")
            .field("id", &self.id)
            .field("agents", &self.agents)
            .field("priority", &self.priority)
            .field("kind", &self.kind)
            .field("reread", &self.reread)
            .field("list", &self.list)
            .finish()
    }
}

impl DialogReader {
    pub fn parse(&self, screen: &str, ctx: &ReaderContext) -> Option<ParsedPrompt> {
        (self.parse_fn)(screen, ctx)
    }

    pub fn dialog_kind(&self) -> Option<DialogReaderKind> {
        self.kind
    }

    pub fn is_result(&self) -> bool {
        self.kind == Some(DialogReaderKind::Result)
    }

    pub fn matches_agent(&self, agent: &str) -> bool {
        self.agents.iter().any(|a| a == agent || a == "*")
    }

    pub fn echo_of(&self, line: &str, command: &str) -> Option<bool> {
        self.echo_of.as_ref().map(|f| f(line, command))
    }

    pub fn chrome_start(&self, lines: &[String]) -> Option<isize> {
        self.chrome_start.as_ref().map(|f| f(lines))
    }

    pub fn interaction(&self, parsed: &ParsedPrompt) -> Option<InteractionPlan> {
        self.interaction_fn.as_ref().map(|f| f(parsed))
    }
}

#[derive(Default)]
pub struct DialogReaderOptions {
    pub reread: Option<RereadMode>,
    pub list: Option<ListMode>,
    pub interaction: Option<InteractionFn>,
    pub kind: Option<DialogReaderKind>,
    pub echo_of: Option<EchoOfFn>,
    pub chrome_start: Option<ChromeStartFn>,
}

pub fn dialog_reader(
    id: impl Into<String>,
    agents: &[&str],
    priority: i32,
    parse: impl Fn(&str, &ReaderContext) -> Option<ParsedPrompt> + Send + Sync + 'static,
    options: DialogReaderOptions,
) -> DialogReader {
    let id_str = id.into();
    let expected_id = id_str.clone();
    DialogReader {
        id: id_str,
        agents: agents.iter().map(|s| (*s).to_string()).collect(),
        priority,
        kind: options.kind,
        echo_of: options.echo_of,
        chrome_start: options.chrome_start,
        parse_fn: Arc::new(move |screen, ctx| {
            let parsed = parse(screen, ctx)?;
            if parsed.responder == expected_id {
                Some(parsed)
            } else {
                None
            }
        }),
        reread: options.reread.unwrap_or(RereadMode::None),
        list: options.list.unwrap_or(ListMode::None),
        interaction_fn: options.interaction,
    }
}

pub fn menu_picker_interaction(
    parse: impl Fn(&str) -> Option<ParsedPrompt> + Send + Sync + 'static,
) -> InteractionFn {
    let parse = Arc::new(parse);
    Arc::new(move |parsed: &ParsedPrompt| {
        let parse_clone = Arc::clone(&parse);
        let sequences: Vec<Vec<AnswerStep>> = (0..parsed.prompt.options.len())
            .map(|index| {
                let mut keys = navigation_keys(index as isize - parsed.selected_index);
                keys.push(key::ENTER.to_string());
                key_steps(&keys)
            })
            .collect();
        picker_plan(
            parsed.clone(),
            move |screen| parse_clone(screen),
            sequences,
            |shown, cursor, _| {
                if cursor < 0 {
                    None
                } else {
                    shown
                        .prompt
                        .options
                        .get(cursor as usize)
                        .map(|o| o.label.clone())
                }
            },
        )
    })
}

pub fn steps_picker_interaction(
    parse: impl Fn(&str) -> Option<ParsedPrompt> + Send + Sync + 'static,
    label: impl Fn(&ParsedPrompt, isize, usize) -> Option<String> + Send + Sync + 'static,
) -> InteractionFn {
    let parse = Arc::new(parse);
    let label = Arc::new(label);
    Arc::new(move |parsed: &ParsedPrompt| {
        let parse_clone = Arc::clone(&parse);
        let label_clone = Arc::clone(&label);
        picker_plan(
            parsed.clone(),
            move |screen| parse_clone(screen),
            parsed.option_steps.clone().unwrap_or_default(),
            move |shown, cursor, toggles| label_clone(shown, cursor, toggles),
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorCursor {
    Editor,
    Submit,
}

pub type CustomStepsFn = Arc<dyn Fn(&str, Option<&[usize]>) -> Vec<AnswerStep> + Send + Sync>;
pub type CustomEditorMatchesFn =
    Arc<dyn Fn(&ParsedPrompt, &str, EditorCursor) -> bool + Send + Sync>;
pub type MultiStepsFn = Arc<dyn Fn(&[usize]) -> Vec<AnswerStep> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenCodePermissionDecision {
    Once,
    Always,
    Reject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodePermissionMeta {
    #[serde(rename = "requestID")]
    pub request_id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub decisions: Vec<OpenCodePermissionDecision>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordRequest {
    pub id: String,
    pub command: String,
}

#[derive(Debug, Clone)]
pub struct TypedEditorAnswer<'a> {
    pub prompt: &'a ParsedPrompt,
    pub text: &'a str,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ParsedPrompt {
    #[serde(flatten)]
    pub prompt: InteractivePrompt,
    #[serde(rename = "resultText", skip_serializing_if = "Option::is_none")]
    pub result_text: Option<String>,
    #[serde(rename = "catalogChanged", skip_serializing_if = "Option::is_none")]
    pub catalog_changed: Option<bool>,
    pub responder: String,
    #[serde(rename = "nativeSteps", skip_serializing_if = "Option::is_none")]
    pub native_steps: Option<NativeSteps>,
    #[serde(rename = "piAskForm", skip_serializing_if = "Option::is_none")]
    pub pi_ask_form: Option<TabIdentity>,
    #[serde(rename = "piAskTyping", skip_serializing_if = "Option::is_none")]
    pub pi_ask_typing: Option<bool>,
    #[serde(rename = "piAskDraft", skip_serializing_if = "Option::is_none")]
    pub pi_ask_draft: Option<String>,
    #[serde(
        rename = "piQuestionnaireInput",
        skip_serializing_if = "Option::is_none"
    )]
    pub pi_questionnaire_input: Option<String>,
    #[serde(
        rename = "piQuestionnaireInputRows",
        skip_serializing_if = "Option::is_none"
    )]
    pub pi_questionnaire_input_rows: Option<Vec<String>>,
    #[serde(rename = "ompCall", skip_serializing_if = "Option::is_none")]
    pub omp_call: Option<String>,
    #[serde(rename = "claudeTabs", skip_serializing_if = "Option::is_none")]
    pub claude_tabs: Option<TabIdentity>,
    #[serde(rename = "claudeModelSwitch", skip_serializing_if = "Option::is_none")]
    pub claude_model_switch: Option<String>,
    #[serde(rename = "gjcTitleRows", skip_serializing_if = "Option::is_none")]
    pub gjc_title_rows: Option<Vec<String>>,
    #[serde(rename = "gjcTitleWidth", skip_serializing_if = "Option::is_none")]
    pub gjc_title_width: Option<usize>,
    #[serde(rename = "gjcCall", skip_serializing_if = "Option::is_none")]
    pub gjc_call: Option<String>,
    #[serde(rename = "claudeUltracode", skip_serializing_if = "Option::is_none")]
    pub claude_ultracode: Option<Option<bool>>,
    #[serde(rename = "ompQuestionCut", skip_serializing_if = "Option::is_none")]
    pub omp_question_cut: Option<bool>,
    #[serde(rename = "approvalCommand", skip_serializing_if = "Option::is_none")]
    pub approval_command: Option<Option<String>>,
    #[serde(rename = "approvalHeldOnly", skip_serializing_if = "Option::is_none")]
    pub approval_held_only: Option<bool>,
    #[serde(rename = "approvalKind", skip_serializing_if = "Option::is_none")]
    pub approval_kind: Option<String>,
    #[serde(rename = "menuLabels")]
    pub menu_labels: Vec<String>,
    #[serde(rename = "selectedIndex")]
    pub selected_index: isize,
    #[serde(rename = "checkedOptionIndices")]
    pub checked_option_indices: Vec<usize>,
    #[serde(rename = "customMenuIndex")]
    pub custom_menu_index: Option<usize>,
    #[serde(rename = "rejectWithEscapeIndex")]
    pub reject_with_escape_index: Option<isize>,
    #[serde(rename = "optionSteps", skip_serializing_if = "Option::is_none")]
    pub option_steps: Option<Vec<Vec<AnswerStep>>>,
    #[serde(rename = "rowKey", skip_serializing_if = "Option::is_none")]
    pub row_key: Option<Option<AnswerStep>>,
    /// Internal identity saved for GJC fallback menu before screen hashing.
    #[serde(skip)]
    pub gjc_menu_identity: Option<String>,
    #[serde(skip)]
    pub custom_steps: Option<CustomStepsFn>,
    #[serde(skip)]
    pub custom_editor_matches: Option<CustomEditorMatchesFn>,
    #[serde(rename = "ompFormChoices", skip_serializing_if = "Option::is_none")]
    pub omp_form_choices: Option<OmpFormChoiceWindow>,
    #[serde(rename = "ompFormStepRows", skip_serializing_if = "Option::is_none")]
    pub omp_form_step_rows: Option<Vec<Vec<String>>>,
    #[serde(
        rename = "ompFormPositionUnverified",
        skip_serializing_if = "Option::is_none"
    )]
    pub omp_form_position_unverified: Option<bool>,
    #[serde(rename = "ompFormRadioGroup", skip_serializing_if = "Option::is_none")]
    pub omp_form_radio_group: Option<usize>,
    #[serde(rename = "openCodePermission", skip_serializing_if = "Option::is_none")]
    pub open_code_permission: Option<OpenCodePermissionMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<RecordRequest>,
    /// Internal identity for `agySameQuestion` (mirrors TS WeakMap without globals).
    #[serde(skip)]
    pub agy_question_id: Option<String>,
    #[serde(skip)]
    pub multi_steps: Option<MultiStepsFn>,
}

impl std::fmt::Debug for ParsedPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedPrompt")
            .field("prompt", &self.prompt)
            .field("responder", &self.responder)
            .field("selected_index", &self.selected_index)
            .field("menu_labels", &self.menu_labels)
            .finish()
    }
}

impl ParsedPrompt {
    pub fn public_prompt(&self) -> InteractivePrompt {
        public_prompt(self)
    }
}

// ---------------------------------------------------------------------------
// Display width & grapheme helpers (matching Bun.stringWidth & Intl.Segmenter)
// ---------------------------------------------------------------------------

fn is_zero_width_char(c: char) -> bool {
    let cp = c as u32;
    // Control chars
    if cp <= 0x1F || (0x7F..=0x9F).contains(&cp) {
        return true;
    }
    // Common zero-width / format / variation selectors / combining marks
    matches!(
        cp,
        0x00AD
            | 0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x061C
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x0711
            | 0x0730..=0x074A
            | 0x07A6..=0x07B0
            | 0x07EB..=0x07F3
            | 0x1160..=0x11FF
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xFEFF
            | 0xE0100..=0xE01EF
    )
}

fn is_wide_char(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x1100..=0x115F
            | 0x231A..=0x231B
            | 0x2329..=0x232A
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x2E80..=0x2E99
            | 0x2E9B..=0x2EF3
            | 0x2F00..=0x2FD5
            | 0x2FF0..=0x2FFF
            | 0x3000..=0x303E
            | 0x3041..=0x3096
            | 0x3099..=0x30FF
            | 0x3105..=0x312F
            | 0x3131..=0x318E
            | 0x3190..=0x31E3
            | 0x31F0..=0x321E
            | 0x3220..=0x3247
            | 0x3250..=0x4DBF
            | 0x4E00..=0xA48C
            | 0xA490..=0xA4C6
            | 0xA960..=0xA97C
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6B
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x16FE0..=0x16FE4
            | 0x17000..=0x187F7
            | 0x18800..=0x18CD5
            | 0x18D00..=0x18D08
            | 0x1AFF0..=0x1B167
            | 0x1B170..=0x1B2FB
            | 0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F200..=0x1F202
            | 0x1F210..=0x1F23B
            | 0x1F240..=0x1F248
            | 0x1F250..=0x1F251
            | 0x1F260..=0x1F265
            | 0x1F300..=0x1F64F
            | 0x1F680..=0x1F6FF
            | 0x1F900..=0x1F9FF
            | 0x1FA00..=0x1FAFF
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    )
}

fn is_regional_indicator(c: char) -> bool {
    (0x1F1E6..=0x1F1FF).contains(&(c as u32))
}

fn is_emoji_modifier(c: char) -> bool {
    (0x1F3FB..=0x1F3FF).contains(&(c as u32))
}

/// Splits a string into extended grapheme clusters with byte start offsets.
pub fn graphemes_with_indices(s: &str) -> Vec<(usize, &str)> {
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let start_byte = chars[i].0;
        let mut end = i + 1;
        // Handle CRLF or regional indicator pairs
        if (chars[i].1 == '\r' && end < chars.len() && chars[end].1 == '\n')
            || (is_regional_indicator(chars[i].1)
                && end < chars.len()
                && is_regional_indicator(chars[end].1))
        {
            end += 1;
        } else {
            loop {
                if end >= chars.len() {
                    break;
                }
                let next = chars[end].1;
                if next == '\u{200D}' {
                    // ZWJ joins with the following char if present
                    end += 1;
                    if end < chars.len() {
                        end += 1;
                    }
                    continue;
                }
                if is_emoji_modifier(next) || (is_zero_width_char(next) && (next as u32) >= 0x0300)
                {
                    end += 1;
                    continue;
                }
                break;
            }
        }
        let end_byte = if end < chars.len() {
            chars[end].0
        } else {
            s.len()
        };
        out.push((start_byte, &s[start_byte..end_byte]));
        i = end;
    }
    out
}

/// Display width of a single grapheme cluster in terminal columns.
pub fn grapheme_width(g: &str) -> usize {
    let mut has_vs16 = false;
    let mut has_zwj = false;
    let mut first_non_zw: Option<char> = None;
    for c in g.chars() {
        if c == '\u{FE0F}' {
            has_vs16 = true;
        } else if c == '\u{200D}' {
            has_zwj = true;
        } else if first_non_zw.is_none() && !is_zero_width_char(c) {
            first_non_zw = Some(c);
        }
    }
    if has_zwj {
        return 2;
    }
    let Some(base) = first_non_zw else {
        return 0;
    };
    if is_regional_indicator(base) && g.chars().count() >= 2 {
        return 2;
    }
    if is_wide_char(base) {
        return 2;
    }
    if has_vs16 && (base as u32) >= 0x2000 {
        return 2;
    }
    1
}

/// Terminal display width of a string (strips ANSI escape codes first, matching `Bun.stringWidth`).
pub fn display_width(s: &str) -> usize {
    let plain = strip_ansi(s);
    graphemes_with_indices(&plain)
        .into_iter()
        .map(|(_, g)| grapheme_width(g))
        .sum()
}

// ---------------------------------------------------------------------------
// Core line & text helpers
// ---------------------------------------------------------------------------

/// Strips ANSI CSI sequences matching `ANSI_RE`.
pub fn strip_ansi(raw: &str) -> String {
    match ansi_re() {
        Some(re) => re.replace_all(raw, "").into_owned(),
        None => raw.to_string(),
    }
}

/// Strips ANSI sequences and splits a terminal screen into lines (`/\r?\n/`).
pub fn plain_lines(screen: &str, trim_end: bool) -> Vec<String> {
    let plain = strip_ansi(screen);
    plain
        .split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if trim_end {
                line.trim_end().to_string()
            } else {
                line.to_string()
            }
        })
        .collect()
}

/// Splits a raw string on `/\r?\n/` without stripping ANSI.
pub fn split_raw_lines(screen: &str) -> Vec<&str> {
    screen
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

pub fn clean_line(raw_line: &str) -> String {
    let stripped = strip_ansi(raw_line);
    let mut line = stripped.trim();
    if let Some(rest) = line.strip_prefix('│') {
        line = rest.trim_start();
    }
    if let Some(rest) = line.strip_suffix('│') {
        line = rest.trim_end();
    }
    line.trim().to_string()
}

pub fn is_divider(line: &str) -> bool {
    let value = clean_line(line);
    !value.is_empty() && divider_re().is_some_and(|re| re.is_match(&value))
}

pub fn normalize_text(value: &str) -> String {
    static WS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    match cached_regex(&WS_RE, r"\s+") {
        Some(re) => re.replace_all(value, " ").trim().to_string(),
        None => value.split_whitespace().collect::<Vec<_>>().join(" "),
    }
}

pub fn find_last_index<T, F>(items: &[T], mut predicate: F) -> Option<usize>
where
    F: FnMut(&T, usize) -> bool,
{
    (0..items.len())
        .rev()
        .find(|&index| predicate(&items[index], index))
}

pub fn wrapped(lines: &[String], index: usize, span: usize) -> String {
    let end = (index + span).min(lines.len());
    lines[index..end]
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty() && !is_divider(l))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn nearest_question(lines: &[String], before_index: usize) -> Option<String> {
    static SKIP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SELECTED_PREFIX_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let skip_re = cached_regex(
        &SKIP_RE,
        r"(?i)^(?:Planning:|[←→].*Submit|[☐☑✔]\s+\S|Question \d+/\d+)",
    );
    let sel_prefix = cached_regex(&SELECTED_PREFIX_RE, r"(?i)^\(\d+\s+selected\)\s*");
    let min_idx = before_index.saturating_sub(14);
    for index in (min_idx..before_index).rev() {
        let line = clean_line(&lines[index]);
        if line.is_empty() || is_divider(&line) {
            continue;
        }
        if skip_re.is_some_and(|re| re.is_match(&line)) {
            continue;
        }
        let cleaned = match sel_prefix {
            Some(re) => re.replace(&line, "").trim().to_string(),
            None => line,
        };
        return Some(cleaned);
    }
    None
}

// ---------------------------------------------------------------------------
// Numbered rows & menus
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuRow {
    pub label: String,
    pub selected: bool,
    pub checked: bool,
    pub description: Option<String>,
    pub line_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumberedRow {
    pub number: usize,
    pub label: String,
    pub selected: bool,
    pub checked: bool,
    pub description: Option<String>,
    pub line_index: usize,
}

pub fn parse_numbered_rows(lines: &[String], start: usize, end: usize) -> Vec<NumberedRow> {
    static CHECKED_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CHECKBOX_PREFIX_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let checked_re = cached_regex(&CHECKED_RE, r"^\[[xX✓✔]\]");
    let checkbox_prefix_re = cached_regex(&CHECKBOX_PREFIX_RE, r"^\[[ xX✓✔]\]\s*");
    let Some(opt_re) = numbered_option_re() else {
        return Vec::new();
    };

    let end = end.min(lines.len());
    let mut rows = Vec::new();
    for (index, raw_line) in lines.iter().enumerate().take(end).skip(start) {
        let trimmed = strip_ansi(raw_line);
        let trimmed = trimmed.trim();
        let Some(caps) = opt_re.captures(trimmed) else {
            continue;
        };
        let selected = caps.get(1).is_some();
        let number = caps
            .get(2)
            .and_then(|m| m.as_str().parse::<usize>().ok())
            .unwrap_or(0);
        let raw_label = caps.get(3).map_or("", |m| m.as_str()).trim();
        let checked = checked_re.is_some_and(|re| re.is_match(raw_label));
        let label = match checkbox_prefix_re {
            Some(re) => re.replace(raw_label, "").trim().to_string(),
            None => raw_label.to_string(),
        };
        rows.push(NumberedRow {
            number,
            label,
            selected,
            checked,
            description: None,
            line_index: index,
        });
    }

    for i in 0..rows.len() {
        let row_line = rows[i].line_index;
        let next_line = rows.get(i + 1).map_or(end, |r| r.line_index);
        let mut description = Vec::new();
        for line in lines.iter().take(next_line).skip(row_line + 1) {
            let cleaned = clean_line(line);
            if !cleaned.is_empty() && !is_divider(&cleaned) {
                description.push(cleaned);
            } else if !description.is_empty() {
                break;
            }
        }
        if !description.is_empty() {
            rows[i].description = Some(normalize_text(&description.join(" ")));
        }
    }

    rows
}

fn utf16_index_of_first_digit(s: &str) -> Option<usize> {
    let mut u16_pos = 0usize;
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            return Some(u16_pos);
        }
        u16_pos += ch.len_utf16();
    }
    None
}

pub fn menu_rows(lines: &[String], start: usize, end: usize) -> Vec<NumberedRow> {
    let rows = parse_numbered_rows(lines, start, end);
    let column = |row: &NumberedRow| -> Option<usize> {
        let plain = strip_ansi(&lines[row.line_index]);
        utf16_index_of_first_digit(&plain)
    };
    let anchor = rows
        .iter()
        .rev()
        .find(|row| row.selected)
        .or_else(|| rows.last());
    let menu: Vec<NumberedRow> = match anchor {
        None => rows,
        Some(a) => {
            let anchor_col = column(a);
            rows.into_iter()
                .filter(|row| column(row) == anchor_col)
                .collect()
        }
    };
    let last_one = menu.iter().rposition(|row| row.number == 1).unwrap_or(0);
    menu[last_one..].to_vec()
}

pub fn sequential_rows(rows: &[NumberedRow]) -> bool {
    !rows.is_empty()
        && rows
            .iter()
            .enumerate()
            .all(|(index, row)| row.number == index + 1)
}

// ---------------------------------------------------------------------------
// CardWords / finishPrompt / publicPrompt
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum CardWords {
    Plain(String),
    Owned(CardText),
}

impl From<&str> for CardWords {
    fn from(s: &str) -> Self {
        Self::Plain(s.to_string())
    }
}

impl From<String> for CardWords {
    fn from(s: String) -> Self {
        Self::Plain(s)
    }
}

impl From<CardText> for CardWords {
    fn from(t: CardText) -> Self {
        Self::Owned(t)
    }
}

pub fn own(key: &str) -> CardText {
    CardText {
        key: key.to_string(),
        vars: None,
    }
}

pub fn own_vars(key: &str, vars: Vec<(&str, CardTextVar)>) -> CardText {
    let mut map = IndexMap::new();
    for (k, v) in vars {
        map.insert(k.to_string(), v);
    }
    CardText {
        key: key.to_string(),
        vars: Some(map),
    }
}

pub fn english_of(words: &CardWords) -> String {
    match words {
        CardWords::Plain(s) => s.clone(),
        CardWords::Owned(ct) => english_of_card_text(ct),
    }
}

pub fn english_of_card_text(ct: &CardText) -> String {
    static PLACEHOLDER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = cached_regex(&PLACEHOLDER_RE, r"\{(\w+)\}") else {
        return ct.key.clone();
    };
    re.replace_all(&ct.key, |caps: &regex::Captures<'_>| {
        let full = caps.get(0).map_or("", |m| m.as_str());
        let name = caps.get(1).map_or("", |m| m.as_str());
        match ct.vars.as_ref().and_then(|v| v.get(name)) {
            None => full.to_string(),
            Some(CardTextVar::Str(s)) => s.clone(),
            Some(CardTextVar::Num(n)) => n.to_string(),
            Some(CardTextVar::Float(f)) => f.to_string(),
            Some(CardTextVar::Text(nested)) => english_of_card_text(nested),
        }
    })
    .into_owned()
}

pub const CARD_BODY_MAX: usize = 12_000;

#[derive(Debug, Clone)]
pub struct PromptDraftOption {
    pub action: Option<OptionAction>,
    pub label: CardWords,
    pub description: Option<CardWords>,
    pub recommended: Option<bool>,
}

impl PromptDraftOption {
    pub fn new(label: impl Into<CardWords>, description: Option<CardWords>) -> Self {
        Self {
            action: None,
            label: label.into(),
            description,
            recommended: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PromptDraftStep {
    pub label: CardWords,
    pub answered: bool,
    pub current: bool,
    pub can_navigate: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct PromptDraft {
    pub kind: PromptKind,
    pub title: CardWords,
    pub question: CardWords,
    pub body: Option<CardWords>,
    pub options: Vec<PromptDraftOption>,
    pub multi_select: bool,
    pub text_format: Option<TextFormat>,
    pub optional: Option<bool>,
    pub checks_with_text: Option<bool>,
    pub drafts_saved: Option<bool>,
    pub custom_option_index: Option<usize>,
    pub queued: Option<QueuedState>,
    pub steps: Option<Vec<PromptDraftStep>>,
    pub answers: Option<Vec<InteractivePromptAnswer>>,
    pub can_step_back: Option<bool>,
    pub can_step_next: Option<bool>,
    pub default_option_index: Option<usize>,
    pub default_option_indices: Option<Vec<usize>>,
    pub default_custom_text: Option<String>,
    pub fallback: Option<bool>,
    pub plan_file: Option<String>,
    /// Match JS object literal key order when `fallback` appears right after `kind` (fallback.ts).
    pub hash_fallback_after_kind: bool,
    /// Match JS object literal key order when `answers` appears before `options` (claude-submit, pi-ask review, pi-questionnaire submit).
    pub hash_answers_before_options: bool,
    pub hash_body_options_after_custom: bool,
    /// Match JS `default_option_index: null` when explicitly present as null in draft (omp-form).
    pub default_option_index_explicit_null: bool,
    /// Match JS object literal key order when `checks_with_text` appears after default_* (omp-form).
    pub hash_checks_with_text_after_defaults: bool,
    /// Match JS object literal key order when `body` appears before `title`/`question` (parsePiDialog menu/confirm/permission).
    pub hash_body_before_title: bool,
}

impl Default for PromptDraft {
    fn default() -> Self {
        Self {
            kind: PromptKind::Menu,
            title: CardWords::Plain(String::new()),
            question: CardWords::Plain(String::new()),
            body: None,
            options: Vec::new(),
            multi_select: false,
            text_format: None,
            optional: None,
            checks_with_text: None,
            drafts_saved: None,
            custom_option_index: None,
            queued: None,
            steps: None,
            answers: None,
            can_step_back: None,
            can_step_next: None,
            default_option_index: None,
            default_option_indices: None,
            default_custom_text: None,
            fallback: None,
            plan_file: None,
            hash_fallback_after_kind: false,
            hash_answers_before_options: false,
            hash_body_options_after_custom: false,
            default_option_index_explicit_null: false,
            hash_checks_with_text_after_defaults: false,
            hash_body_before_title: false,
        }
    }
}

#[derive(Clone, Default)]
pub struct PromptInternal {
    pub result_text: Option<String>,
    pub catalog_changed: Option<bool>,
    pub responder: String,
    pub native_steps: Option<NativeSteps>,
    pub pi_ask_form: Option<TabIdentity>,
    pub pi_ask_typing: Option<bool>,
    pub pi_ask_draft: Option<String>,
    pub pi_questionnaire_input: Option<String>,
    pub pi_questionnaire_input_rows: Option<Vec<String>>,
    pub omp_call: Option<String>,
    pub claude_tabs: Option<TabIdentity>,
    pub claude_model_switch: Option<String>,
    pub gjc_title_rows: Option<Vec<String>>,
    pub gjc_title_width: Option<usize>,
    pub gjc_call: Option<String>,
    pub claude_ultracode: Option<Option<bool>>,
    pub omp_question_cut: Option<bool>,
    pub approval_command: Option<Option<String>>,
    pub approval_held_only: Option<bool>,
    pub approval_kind: Option<String>,
    pub menu_labels: Vec<String>,
    pub selected_index: isize,
    pub checked_option_indices: Vec<usize>,
    pub custom_menu_index: Option<usize>,
    pub reject_with_escape_index: Option<isize>,
    pub option_steps: Option<Vec<Vec<AnswerStep>>>,
    pub row_key: Option<Option<AnswerStep>>,
    pub custom_steps: Option<CustomStepsFn>,
    pub custom_editor_matches: Option<CustomEditorMatchesFn>,
    pub omp_form_choices: Option<OmpFormChoiceWindow>,
    pub omp_form_step_rows: Option<Vec<Vec<String>>>,
    pub omp_form_position_unverified: Option<bool>,
    pub omp_form_radio_group: Option<usize>,
    pub open_code_permission: Option<OpenCodePermissionMeta>,
    pub record: Option<RecordRequest>,
    pub multi_steps: Option<MultiStepsFn>,
}

/// Optional field override for the SHA-256 hash payload in `finish_prompt`.
/// `None` = do not override; `Some(None)` = omit key (JS `undefined`); `Some(Some(v))` = replace with `v`.
#[derive(Debug, Clone, Default)]
pub struct HashedOverrides {
    pub title: Option<Option<String>>,
    pub question: Option<Option<String>>,
    pub body: Option<Option<Option<String>>>,
    pub steps: Option<Option<Vec<InteractivePromptStep>>>,
    pub can_step_back: Option<Option<bool>>,
    pub can_step_next: Option<Option<bool>>,
    pub default_option_index: Option<Option<usize>>,
    pub default_option_indices: Option<Option<Vec<usize>>>,
    pub default_custom_text: Option<Option<String>>,
    pub call: Option<String>,
}

fn own_by_index(words: &[Option<&CardWords>]) -> Option<IndexMap<String, CardText>> {
    let mut map = IndexMap::new();
    for (index, entry) in words.iter().enumerate() {
        if let Some(CardWords::Owned(ct)) = entry {
            map.insert(index.to_string(), ct.clone());
        }
    }
    if map.is_empty() { None } else { Some(map) }
}

pub fn sha256_hex_12(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(12);
    for byte in digest.iter().take(6) {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Truncate a string to at most `max_utf16` UTF-16 code units, matching JS `String.prototype.slice(0, CARD_BODY_MAX)`.
pub fn slice_utf16(s: &str, max_utf16: usize) -> String {
    let mut count = 0usize;
    let mut byte_end = s.len();
    for (idx, ch) in s.char_indices() {
        let w = ch.len_utf16();
        if count + w > max_utf16 {
            byte_end = idx;
            break;
        }
        count += w;
    }
    s[..byte_end].to_string()
}

pub fn finish_prompt(
    agent: &str,
    draft: PromptDraft,
    internal: PromptInternal,
    hashed: HashedOverrides,
) -> ParsedPrompt {
    let title = english_of(&draft.title);
    let question = english_of(&draft.question);
    let body = draft.body.as_ref().map(english_of);
    let options: Vec<InteractivePromptOption> = draft
        .options
        .iter()
        .map(|opt| InteractivePromptOption {
            action: opt.action,
            label: english_of(&opt.label),
            description: opt.description.as_ref().map(english_of),
            recommended: opt.recommended,
        })
        .collect();
    let steps: Option<Vec<InteractivePromptStep>> = draft.steps.as_ref().map(|ss| {
        ss.iter()
            .map(|s| InteractivePromptStep {
                label: english_of(&s.label),
                answered: s.answered,
                current: s.current,
                can_navigate: s.can_navigate,
            })
            .collect()
    });

    let mut owned = OwnText::default();
    if let CardWords::Owned(ct) = &draft.title {
        owned.title = Some(ct.clone());
    }
    if let CardWords::Owned(ct) = &draft.question {
        owned.question = Some(ct.clone());
    }
    if let Some(CardWords::Owned(ct)) = &draft.body {
        owned.body = Some(ct.clone());
    }
    let opt_labels: Vec<Option<&CardWords>> =
        draft.options.iter().map(|o| Some(&o.label)).collect();
    owned.labels = own_by_index(&opt_labels);
    let opt_descs: Vec<Option<&CardWords>> = draft
        .options
        .iter()
        .map(|o| o.description.as_ref())
        .collect();
    owned.descriptions = own_by_index(&opt_descs);
    if let Some(draft_steps) = &draft.steps {
        let step_labels: Vec<Option<&CardWords>> =
            draft_steps.iter().map(|s| Some(&s.label)).collect();
        owned.steps = own_by_index(&step_labels);
    }

    // Build exact JS-key-ordered JSON object for `{ agent, ...input, ...hashed }`.
    // Serialize nested structs directly (never via serde_json::Value) so field order matches JS.
    #[derive(Serialize)]
    #[serde(untagged)]
    enum HashFieldValue<'a> {
        Str(&'a str),
        Bool(bool),
        Usize(usize),
        Null,
        Kind(PromptKind),
        TextFormat(TextFormat),
        Queued(QueuedState),
        Options(&'a [InteractivePromptOption]),
        Steps(&'a [InteractivePromptStep]),
        Answers(&'a [InteractivePromptAnswer]),
        UsizeSlice(&'a [usize]),
    }

    let mut hash_obj: IndexMap<&str, HashFieldValue<'_>> = IndexMap::new();
    hash_obj.insert("agent", HashFieldValue::Str(agent));
    hash_obj.insert("kind", HashFieldValue::Kind(draft.kind));
    if draft.hash_fallback_after_kind
        && let Some(true) = draft.fallback
    {
        hash_obj.insert("fallback", HashFieldValue::Bool(true));
    }

    if draft.hash_body_before_title {
        match &hashed.body {
            None => {
                hash_obj.insert(
                    "body",
                    match &body {
                        Some(b) => HashFieldValue::Str(b),
                        None => HashFieldValue::Null,
                    },
                );
            }
            Some(Some(b_opt)) => {
                hash_obj.insert(
                    "body",
                    match b_opt {
                        Some(b) => HashFieldValue::Str(b),
                        None => HashFieldValue::Null,
                    },
                );
            }
            Some(None) => {}
        }
    }

    // title
    match &hashed.title {
        None => {
            hash_obj.insert("title", HashFieldValue::Str(&title));
        }
        Some(Some(t)) => {
            hash_obj.insert("title", HashFieldValue::Str(t));
        }
        Some(None) => {}
    }
    // question
    match &hashed.question {
        None => {
            hash_obj.insert("question", HashFieldValue::Str(&question));
        }
        Some(Some(q)) => {
            hash_obj.insert("question", HashFieldValue::Str(q));
        }
        Some(None) => {}
    }
    if !draft.hash_body_options_after_custom {
        // body
        if !draft.hash_body_before_title {
            match &hashed.body {
                None => {
                    hash_obj.insert(
                        "body",
                        match &body {
                            Some(b) => HashFieldValue::Str(b),
                            None => HashFieldValue::Null,
                        },
                    );
                }
                Some(Some(b_opt)) => {
                    hash_obj.insert(
                        "body",
                        match b_opt {
                            Some(b) => HashFieldValue::Str(b),
                            None => HashFieldValue::Null,
                        },
                    );
                }
                Some(None) => {}
            }
        }
        // answers before options (parseClaudeSubmit / parseOmpSubmit)
        if draft.hash_answers_before_options
            && let Some(ans) = &draft.answers
        {
            hash_obj.insert("answers", HashFieldValue::Answers(ans));
        }
        // options
        hash_obj.insert("options", HashFieldValue::Options(&options));
    }
    // multi_select
    hash_obj.insert("multi_select", HashFieldValue::Bool(draft.multi_select));
    if let Some(tf) = draft.text_format {
        hash_obj.insert("text_format", HashFieldValue::TextFormat(tf));
    }
    if let Some(true) = draft.optional {
        hash_obj.insert("optional", HashFieldValue::Bool(true));
    }
    if !draft.hash_checks_with_text_after_defaults
        && let Some(true) = draft.checks_with_text
    {
        hash_obj.insert("checks_with_text", HashFieldValue::Bool(true));
    }
    if let Some(true) = draft.drafts_saved {
        hash_obj.insert("drafts_saved", HashFieldValue::Bool(true));
    }
    // custom_option_index
    match draft.custom_option_index {
        Some(idx) => {
            hash_obj.insert("custom_option_index", HashFieldValue::Usize(idx));
        }
        None => {
            hash_obj.insert("custom_option_index", HashFieldValue::Null);
        }
    }
    if draft.hash_body_options_after_custom {
        // body
        match &hashed.body {
            None => {
                hash_obj.insert(
                    "body",
                    match &body {
                        Some(b) => HashFieldValue::Str(b),
                        None => HashFieldValue::Null,
                    },
                );
            }
            Some(Some(b_opt)) => {
                hash_obj.insert(
                    "body",
                    match b_opt {
                        Some(b) => HashFieldValue::Str(b),
                        None => HashFieldValue::Null,
                    },
                );
            }
            Some(None) => {}
        }
        // options
        hash_obj.insert("options", HashFieldValue::Options(&options));
    }
    if let Some(q) = draft.queued {
        hash_obj.insert("queued", HashFieldValue::Queued(q));
    }
    // steps
    match &hashed.steps {
        None => {
            if let Some(st) = &steps {
                hash_obj.insert("steps", HashFieldValue::Steps(st));
            }
        }
        Some(Some(st)) => {
            hash_obj.insert("steps", HashFieldValue::Steps(st));
        }
        Some(None) => {}
    }
    if !draft.hash_answers_before_options
        && let Some(ans) = &draft.answers
    {
        hash_obj.insert("answers", HashFieldValue::Answers(ans));
    }
    // can_step_back
    match hashed.can_step_back {
        None => {
            if let Some(b) = draft.can_step_back {
                hash_obj.insert("can_step_back", HashFieldValue::Bool(b));
            }
        }
        Some(Some(b)) => {
            hash_obj.insert("can_step_back", HashFieldValue::Bool(b));
        }
        Some(None) => {}
    }
    // can_step_next
    match hashed.can_step_next {
        None => {
            if let Some(b) = draft.can_step_next {
                hash_obj.insert("can_step_next", HashFieldValue::Bool(b));
            }
        }
        Some(Some(b)) => {
            hash_obj.insert("can_step_next", HashFieldValue::Bool(b));
        }
        Some(None) => {}
    }
    // default_option_index
    match hashed.default_option_index {
        None => {
            if let Some(idx) = draft.default_option_index {
                hash_obj.insert("default_option_index", HashFieldValue::Usize(idx));
            } else if draft.default_option_index_explicit_null {
                hash_obj.insert("default_option_index", HashFieldValue::Null);
            }
        }
        Some(Some(idx)) => {
            hash_obj.insert("default_option_index", HashFieldValue::Usize(idx));
        }
        Some(None) => {}
    }
    // default_option_indices
    match &hashed.default_option_indices {
        None => {
            if let Some(idxs) = &draft.default_option_indices {
                hash_obj.insert("default_option_indices", HashFieldValue::UsizeSlice(idxs));
            }
        }
        Some(Some(idxs)) => {
            hash_obj.insert("default_option_indices", HashFieldValue::UsizeSlice(idxs));
        }
        Some(None) => {}
    }
    // default_custom_text
    match &hashed.default_custom_text {
        None => {
            if let Some(txt) = &draft.default_custom_text {
                hash_obj.insert("default_custom_text", HashFieldValue::Str(txt));
            }
        }
        Some(Some(txt)) => {
            hash_obj.insert("default_custom_text", HashFieldValue::Str(txt));
        }
        Some(None) => {}
    }
    if draft.hash_checks_with_text_after_defaults
        && let Some(true) = draft.checks_with_text
    {
        hash_obj.insert("checks_with_text", HashFieldValue::Bool(true));
    }
    if !draft.hash_fallback_after_kind
        && let Some(true) = draft.fallback
    {
        hash_obj.insert("fallback", HashFieldValue::Bool(true));
    }
    if let Some(pf) = &draft.plan_file {
        hash_obj.insert("plan_file", HashFieldValue::Str(pf));
    }
    if let Some(call) = &hashed.call {
        hash_obj.insert("call", HashFieldValue::Str(call));
    }

    let serialized = serde_json::to_string(&hash_obj).unwrap_or_default();
    let id = sha256_hex_12(&serialized);

    let capped_body = body.map(|b| slice_utf16(&b, CARD_BODY_MAX));

    let prompt = InteractivePrompt {
        id,
        agent: agent.to_string(),
        kind: draft.kind,
        title,
        question,
        body: capped_body,
        options,
        multi_select: draft.multi_select,
        text_format: draft.text_format,
        optional: draft.optional,
        checks_with_text: draft.checks_with_text,
        drafts_saved: draft.drafts_saved,
        custom_option_index: draft.custom_option_index,
        queued: draft.queued,
        steps,
        answers: draft.answers,
        can_step_back: draft.can_step_back,
        can_step_next: draft.can_step_next,
        default_option_index: draft.default_option_index,
        default_option_indices: draft.default_option_indices,
        default_custom_text: draft.default_custom_text,
        fallback: draft.fallback,
        plan_file: draft.plan_file,
        screen_words: None,
        option_preview: None,
        own_text: if owned.is_empty() { None } else { Some(owned) },
    };

    ParsedPrompt {
        prompt,
        result_text: internal.result_text,
        catalog_changed: internal.catalog_changed,
        responder: internal.responder,
        native_steps: internal.native_steps,
        pi_ask_form: internal.pi_ask_form,
        pi_ask_typing: internal.pi_ask_typing,
        pi_ask_draft: internal.pi_ask_draft,
        pi_questionnaire_input: internal.pi_questionnaire_input,
        pi_questionnaire_input_rows: internal.pi_questionnaire_input_rows,
        omp_call: internal.omp_call,
        claude_tabs: internal.claude_tabs,
        claude_model_switch: internal.claude_model_switch,
        gjc_title_rows: internal.gjc_title_rows,
        gjc_title_width: internal.gjc_title_width,
        gjc_call: internal.gjc_call,
        claude_ultracode: internal.claude_ultracode,
        omp_question_cut: internal.omp_question_cut,
        approval_command: internal.approval_command,
        approval_held_only: internal.approval_held_only,
        approval_kind: internal.approval_kind,
        menu_labels: internal.menu_labels,
        selected_index: internal.selected_index,
        checked_option_indices: internal.checked_option_indices,
        custom_menu_index: internal.custom_menu_index,
        reject_with_escape_index: internal.reject_with_escape_index,
        option_steps: internal.option_steps,
        row_key: internal.row_key,
        gjc_menu_identity: None,
        custom_steps: internal.custom_steps,
        custom_editor_matches: internal.custom_editor_matches,
        omp_form_choices: internal.omp_form_choices,
        omp_form_step_rows: internal.omp_form_step_rows,
        omp_form_position_unverified: internal.omp_form_position_unverified,
        omp_form_radio_group: internal.omp_form_radio_group,
        open_code_permission: internal.open_code_permission,
        record: internal.record,
        agy_question_id: None,
        multi_steps: internal.multi_steps,
    }
}

pub fn public_prompt(parsed: &ParsedPrompt) -> InteractivePrompt {
    let p = &parsed.prompt;
    InteractivePrompt {
        id: p.id.clone(),
        agent: p.agent.clone(),
        kind: p.kind,
        title: p.title.clone(),
        question: p.question.clone(),
        body: p.body.clone(),
        options: p.options.clone(),
        multi_select: p.multi_select,
        text_format: p.text_format,
        optional: p.optional.filter(|&b| b),
        checks_with_text: p.checks_with_text.filter(|&b| b),
        drafts_saved: p.drafts_saved.filter(|&b| b),
        custom_option_index: p.custom_option_index,
        queued: p.queued,
        steps: p.steps.clone(),
        answers: p.answers.clone(),
        can_step_back: p.can_step_back.filter(|&b| b),
        can_step_next: p.can_step_next.filter(|&b| b),
        default_option_index: p.default_option_index,
        default_option_indices: p.default_option_indices.clone(),
        default_custom_text: p
            .default_custom_text
            .as_ref()
            .filter(|s| !s.is_empty())
            .cloned(),
        fallback: p.fallback.filter(|&b| b),
        plan_file: p.plan_file.clone(),
        screen_words: p.screen_words.as_ref().filter(|s| !s.is_empty()).cloned(),
        option_preview: p.option_preview.clone(),
        own_text: p.own_text.clone(),
    }
}

// ---------------------------------------------------------------------------
// Wrapped joining, screen width, list rows, pi model rows
// ---------------------------------------------------------------------------

pub fn join_wrapped(raw: &[String], width: usize, lead: Option<&Regex>) -> String {
    let mut text = String::new();
    let mut previous = String::new();
    for line in raw {
        let mut clean = clean_line(line);
        if text.is_empty()
            && let Some(re) = lead
        {
            clean = re.replace(&clean, "").into_owned();
        }
        if clean.is_empty() {
            continue;
        }
        let first_char = clean.chars().next().unwrap_or(' ');
        let mut first_buf = [0u8; 4];
        let first_str = first_char.encode_utf8(&mut first_buf);
        let prev_trimmed = previous.trim_end();
        let prev_last_width = prev_trimmed
            .chars()
            .next_back()
            .map(|c| {
                let mut b = [0u8; 4];
                display_width(c.encode_utf8(&mut b))
            })
            .unwrap_or(0);
        let first_width = display_width(first_str);
        let is_closing_punct = matches!(
            first_char,
            '.' | ',' | '!' | '?' | ';' | ':' | ')' | ']' | '}' | '…'
        );
        let glued = !text.is_empty()
            && prev_last_width == 2
            && (first_width == 2 || is_closing_punct)
            && display_width(prev_trimmed) + first_width > width.saturating_sub(1);
        if text.is_empty() || glued {
            text.push_str(&clean);
        } else {
            text.push(' ');
            text.push_str(&clean);
        }
        previous = line.clone();
    }
    normalize_text(&text)
}

pub fn screen_width(lines: &[String]) -> usize {
    lines
        .iter()
        .map(|line| display_width(line.trim_end()))
        .max()
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListRow {
    pub number: usize,
    pub cursor: bool,
    pub edge: Option<String>,
    pub text: String,
    pub gap: Option<usize>,
    pub resumes: Option<usize>,
    pub column: Option<usize>,
    pub wrapped: Vec<String>,
}

fn list_row(line: &str, shape: &Regex) -> Option<ListRow> {
    static GAP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let caps = shape.captures(line)?;
    let marker = caps.get(1).map_or("", |m| m.as_str());
    let number = caps.get(2)?.as_str().parse::<usize>().ok()?;
    let text_match = caps.get(3)?;
    let text = text_match.as_str();
    let gap_match = cached_regex(&GAP_RE, r"\s{2,}").and_then(|re| re.find(text));
    let (gap, resumes, column) = match gap_match {
        Some(m) => {
            let prefix_len = line.len().saturating_sub(text.len()) + m.end();
            let col = line.get(..prefix_len).map(display_width).unwrap_or(0);
            (Some(m.start()), Some(m.end()), Some(col))
        }
        None => (None, None, None),
    };
    let cursor = selected_re().is_some_and(|re| re.is_match(marker));
    let edge = if marker == "↑" || marker == "↓" {
        Some(marker.to_string())
    } else {
        None
    };
    Some(ListRow {
        number,
        cursor,
        edge,
        text: text.to_string(),
        gap,
        resumes,
        column,
        wrapped: Vec::new(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListName {
    pub name: String,
    pub said: Option<String>,
}

pub fn list_names(rows: &[ListRow]) -> Option<Vec<ListName>> {
    let mut counts: IndexMap<usize, usize> = IndexMap::new();
    for row in rows {
        if let Some(col) = row.column {
            *counts.entry(col).or_insert(0) += 1;
        }
    }
    let best = counts.into_iter().max_by(|a, b| a.1.cmp(&b.1));
    // Match JS sort stability: pick the FIRST column with the highest count.
    let shared = match best {
        Some((col, count)) if count >= 2 => {
            // Re-scan to get first with `count` in insertion order
            let mut counts2: IndexMap<usize, usize> = IndexMap::new();
            for row in rows {
                if let Some(c) = row.column {
                    *counts2.entry(c).or_insert(0) += 1;
                }
            }
            counts2
                .into_iter()
                .find(|(_, c)| *c == count)
                .map(|(c, _)| c)
                .or(Some(col))
        }
        _ => None,
    };
    if rows
        .iter()
        .any(|row| row.column != shared && !row.wrapped.is_empty())
    {
        return None;
    }
    let out = rows
        .iter()
        .map(|row| {
            if shared.is_some()
                && row.column == shared
                && let (Some(gap), Some(resumes)) = (row.gap, row.resumes)
            {
                let name = row.text.get(..gap).unwrap_or(&row.text).to_string();
                let mut parts = vec![row.text.get(resumes..).unwrap_or("").to_string()];
                parts.extend(row.wrapped.iter().cloned());
                ListName {
                    name,
                    said: Some(parts.join(" ")),
                }
            } else {
                ListName {
                    name: normalize_text(&row.text),
                    said: None,
                }
            }
        })
        .collect();
    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListRowsResult {
    pub rows: Vec<ListRow>,
    pub below: usize,
    pub first: isize,
    pub last: isize,
    pub unread: bool,
}

pub fn list_rows(
    lines: &[String],
    hint_index: usize,
    shape: &Regex,
    more: Option<&Regex>,
) -> ListRowsResult {
    let mut rows: Vec<ListRow> = Vec::new();
    let mut below = 0usize;
    let mut ended = false;
    let mut unread = false;
    let mut first: isize = -1;
    let mut last: isize = -1;

    let start = hint_index.saturating_sub(80);
    let end = hint_index.min(lines.len());
    for (index, line) in lines.iter().enumerate().take(end).skip(start) {
        let text = line.trim();
        let leading_indent = line.chars().count() - line.trim_start().chars().count();
        if !ended
            && let Some(above) = rows.last_mut()
            && !text.is_empty()
            && above.column == Some(leading_indent)
        {
            above.wrapped.push(text.to_string());
            last = index as isize;
            continue;
        }
        if let Some(row) = list_row(line, shape) {
            let restart = if ended {
                true
            } else if let Some(above) = rows.last() {
                row.number != above.number + 1
                    || row.edge.as_deref() == Some("↑")
                    || above.edge.as_deref() == Some("↓")
            } else {
                true
            };
            if restart {
                rows.clear();
                first = index as isize;
            }
            rows.push(row);
            below = 0;
            ended = false;
            unread = false;
            last = index as isize;
            continue;
        }
        if ended || rows.is_empty() || text.is_empty() {
            ended = true;
            continue;
        }
        if let Some(caps) = more.and_then(|re| re.captures(text)) {
            below = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<usize>().ok())
                .unwrap_or(0);
            ended = true;
            last = index as isize;
        } else {
            ended = true;
            unread = true;
        }
    }

    ListRowsResult {
        rows,
        below,
        first,
        last,
        unread,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiModelRow {
    pub label: String,
    pub cursor: bool,
    pub current: bool,
}

pub fn pi_model_rows(
    lines: &[String],
    start_index: usize,
    min_rows: usize,
) -> Option<Vec<PiModelRow>> {
    static PROVIDER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CURRENT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CURSOR_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LEAD_SPACE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static INDENT2_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static GAP2_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let provider_re = cached_regex(&PROVIDER_RE, PI_MODEL_PROVIDER_PATTERN)?;
    let current_re = cached_regex(&CURRENT_RE, PI_MODEL_CURRENT_PATTERN)?;
    let cursor_re = cached_regex(&CURSOR_RE, r"^[→❯➜]\s*\S")?;
    let lead_space_re = cached_regex(&LEAD_SPACE_RE, r"^ {0,1}\S")?;
    let indent2_re = cached_regex(&INDENT2_RE, r"^ {2,}")?;
    let gap2_re = cached_regex(&GAP2_RE, r"\s{2,}")?;
    let tail_re = pi_model_tail_re()?;
    let hint_re = pi_model_hint_re()?;
    let row_re = pi_row_re()?;

    let mut start = start_index;
    while start < lines.len() && clean_line(&lines[start]).is_empty() {
        start += 1;
    }

    let mut block: Vec<String> = Vec::new();
    for raw_orig in lines.iter().skip(start) {
        let raw = strip_ansi(raw_orig);
        let line = clean_line(&raw);
        if let Some(prev) = block.last_mut() {
            let prev_clean = clean_line(prev);
            if !prev_clean.is_empty()
                && !provider_re.is_match(&prev_clean)
                && lead_space_re.is_match(&raw)
                && tail_re.is_match(&line)
            {
                prev.push(' ');
                prev.push_str(&line);
                continue;
            }
        }
        block.push(raw);
    }

    let cut_mid_bracket = |line: &str| line.contains('[') && !provider_re.is_match(line);
    let mut rows = Vec::new();
    for raw in &block {
        let line = clean_line(raw);
        if line.is_empty() || is_divider(&line) || hint_re.is_match(&line) {
            break;
        }
        let cursor = cursor_re.is_match(&line);
        if !cursor && !indent2_re.is_match(raw) {
            break;
        }
        let label = row_re
            .captures(&line)
            .and_then(|c| c.get(2))
            .map(|m| m.as_str().trim().to_string());
        let Some(label) = label else {
            if cut_mid_bracket(&line) {
                return None;
            }
            break;
        };
        if label.is_empty() || !provider_re.is_match(&label) || gap2_re.is_match(&label) {
            if cut_mid_bracket(&line) {
                return None;
            }
            break;
        }
        rows.push(PiModelRow {
            label,
            cursor,
            current: current_re.is_match(raw),
        });
    }

    if !rows.iter().all(|row| provider_re.is_match(&row.label)) {
        return None;
    }
    if rows.len() >= min_rows && rows.iter().any(|row| row.cursor) {
        Some(rows)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Editor rows matching
// ---------------------------------------------------------------------------

pub fn editor_rows_match(rows: &[String], text: &str) -> bool {
    let mut positions: HashSet<usize> = HashSet::new();
    positions.insert(0);
    for (index, raw) in rows.iter().enumerate() {
        let row = raw.trim_end();
        let following = rows.get(index + 1);
        let mut next: HashSet<usize> = HashSet::new();
        for &start in &positions {
            let Some(tail) = text.get(start..) else {
                continue;
            };
            if !tail.starts_with(row) {
                continue;
            }
            let end = start + row.len();
            if following.is_none()
                || (!row.is_empty() && following.is_some_and(|f| !f.trim_end().is_empty()))
            {
                next.insert(end);
                if following.is_some() && text.get(end..).is_some_and(|s| s.starts_with(' ')) {
                    next.insert(end + 1);
                }
            }
            if following.is_some() && text.get(end..).is_some_and(|s| s.starts_with('\n')) {
                next.insert(end + 1);
            }
        }
        if next.is_empty() {
            return false;
        }
        positions = next;
    }
    !rows.is_empty() && positions.contains(&text.len())
}

// ---------------------------------------------------------------------------
// Navigation / key helpers
// ---------------------------------------------------------------------------

pub fn navigation_keys(delta: isize) -> Vec<String> {
    let k = if delta > 0 { key::DOWN } else { key::UP };
    vec![k.to_string(); delta.unsigned_abs()]
}

pub fn toggle_multi_select_keys(
    count: usize,
    selected_index: usize,
    checked: &[usize],
    picked: &[usize],
) -> (Vec<String>, usize) {
    let want: HashSet<usize> = picked.iter().copied().collect();
    let have: HashSet<usize> = checked.iter().copied().collect();
    let mut cursor = selected_index;
    let mut keys = Vec::new();
    for index in 0..count {
        if want.contains(&index) == have.contains(&index) {
            continue;
        }
        keys.extend(navigation_keys(index as isize - cursor as isize));
        keys.push(key::SPACE.to_string());
        cursor = index;
    }
    (keys, cursor)
}

pub fn slider_keys(delta: isize) -> Vec<String> {
    let k = if delta > 0 { key::RIGHT } else { key::LEFT };
    vec![k.to_string(); delta.unsigned_abs()]
}

pub fn key_steps(keys: &[String]) -> Vec<AnswerStep> {
    keys.iter()
        .map(|k| AnswerStep::keys(vec![k.clone()]))
        .collect()
}

pub fn key_steps_str(keys: &[&str]) -> Vec<AnswerStep> {
    keys.iter()
        .map(|k| AnswerStep::keys(vec![(*k).to_string()]))
        .collect()
}

/// Simple char-index helpers to match JS UTF-16 `.search()` / `.indexOf()` / `.slice()`
pub fn char_slice_from(s: &str, char_start: usize) -> &str {
    match s.char_indices().nth(char_start) {
        Some((byte_idx, _)) => &s[byte_idx..],
        None => "",
    }
}

pub fn first_non_ws_char_index(s: &str) -> Option<usize> {
    s.chars().position(|c| !is_js_whitespace(c))
}

pub fn first_digit_char_index(s: &str) -> Option<usize> {
    s.chars().position(|c| c.is_ascii_digit())
}

pub fn utf16_index_of(s: &str, needle: char) -> Option<usize> {
    let mut pos = 0;
    for c in s.chars() {
        if c == needle {
            return Some(pos);
        }
        pos += c.len_utf16();
    }
    None
}

pub fn byte_to_utf16_index(s: &str, byte_idx: usize) -> usize {
    s.get(..byte_idx)
        .map(|prefix| prefix.chars().map(char::len_utf16).sum())
        .unwrap_or(0)
}

/// Helper for steady-line deduplication maps.
pub type StringMap = HashMap<String, String>;

// ---------------------------------------------------------------------------
// answer_keys & one_per_pass (unified from 006 core_compat)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_indices: Option<Vec<usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_text: Option<String>,
}

pub fn answer_keys(parsed: &ParsedPrompt, answer: &AnswerInput) -> Result<Vec<AnswerStep>, String> {
    let combined = parsed.prompt.checks_with_text == Some(true)
        && parsed.prompt.multi_select
        && answer.option_indices.is_some()
        && answer.custom_text.is_some()
        && answer.option_index.is_none();
    let supplied = usize::from(answer.option_index.is_some())
        + usize::from(answer.option_indices.is_some())
        + usize::from(answer.custom_text.is_some());
    if supplied != 1 && !combined {
        return Err("Exactly one answer is required.".to_string());
    }

    if let Some(custom_text) = &answer.custom_text {
        let text = js_trim(custom_text);
        if text.is_empty()
            || parsed.custom_menu_index.is_none()
            || (parsed.prompt.multi_select
                && parsed.responder != "claude-question"
                && parsed.prompt.checks_with_text != Some(true))
        {
            return Err("This prompt does not accept a custom answer.".to_string());
        }
        let mut picked: Option<Vec<usize>> = None;
        if let Some(indices) = &answer.option_indices {
            let mut seen = HashSet::new();
            let mut uniq = Vec::new();
            for &idx in indices {
                if idx >= parsed.prompt.options.len() {
                    return Err("An option index is outside the displayed range.".to_string());
                }
                if seen.insert(idx) {
                    uniq.push(idx);
                }
            }
            if parsed.custom_steps.is_none() {
                return Err("This prompt does not take ticks and typed text together.".to_string());
            }
            picked = Some(uniq);
        }
        if let Some(custom_fn) = &parsed.custom_steps {
            return Ok(custom_fn(text, picked.as_deref()));
        }
        let custom_idx = parsed.custom_menu_index.unwrap_or(0) as isize;
        let mut navigation = navigation_keys(custom_idx - parsed.selected_index);
        if ![
            "claude-question",
            "claude-plan",
            "codex-question",
            "codex-async-question",
            "pi-input",
        ]
        .contains(&parsed.responder.as_str())
        {
            navigation.push(key::ENTER.to_string());
        }
        let mut steps = key_steps(&navigation);
        steps.push(AnswerStep::text(text));
        steps.extend(key_steps_str(&[key::ENTER]));
        return Ok(steps);
    }

    if let Some(indices) = &answer.option_indices {
        if !parsed.prompt.multi_select || indices.is_empty() {
            return Err("This prompt requires one or more selections.".to_string());
        }
        let mut seen = HashSet::new();
        let mut choices = Vec::new();
        for &idx in indices {
            if idx >= parsed.prompt.options.len() {
                return Err("An option index is outside the displayed range.".to_string());
            }
            if seen.insert(idx) {
                choices.push(idx);
            }
        }
        if let Some(multi_fn) = &parsed.multi_steps {
            return Ok(multi_fn(&choices));
        }
        let desired: HashSet<usize> = choices.iter().copied().collect();
        let checked: HashSet<usize> = parsed.checked_option_indices.iter().copied().collect();
        let mut cursor = parsed.selected_index;
        let mut keys = Vec::new();
        for idx in 0..parsed.prompt.options.len() {
            if desired.contains(&idx) != checked.contains(&idx) {
                keys.extend(navigation_keys(idx as isize - cursor));
                keys.push(if parsed.responder == "omp-question" {
                    key::SPACE.to_string()
                } else {
                    key::ENTER.to_string()
                });
                cursor = idx as isize;
            }
        }
        if parsed.responder == "omp-question" {
            keys.push(key::TAB.to_string());
            keys.push(key::ENTER.to_string());
        } else {
            keys.push(key::ENTER.to_string());
        }
        return Ok(key_steps(&keys));
    }

    if let Some(option_index) = answer.option_index {
        if parsed.prompt.multi_select
            || option_index >= parsed.prompt.options.len()
            || parsed.prompt.custom_option_index == Some(option_index)
        {
            return Err("A valid option index is required.".to_string());
        }
        if let Some(opt_steps) = &parsed.option_steps
            && let Some(seq) = opt_steps.get(option_index)
        {
            return Ok(seq.clone());
        }
        let mut keys = navigation_keys(option_index as isize - parsed.selected_index);
        keys.push(key::ENTER.to_string());
        return Ok(key_steps(&keys));
    }

    Err("Exactly one answer is required.".to_string())
}

/// Memoizes a parser over the most recent `(screen, pass_id)` pair, mirroring JS `onePerPass`
/// where object identity of `ctx` identifies a single read pass.
pub fn one_per_pass<T, F>(mut parse: F) -> impl FnMut(&str, &ReaderContext) -> T
where
    T: Clone,
    F: FnMut(&str, &ReaderContext) -> T,
{
    let mut last: Option<(String, usize, T)> = None;
    move |screen: &str, ctx: &ReaderContext| {
        let pass_ptr = std::ptr::from_ref(ctx) as usize;
        if let Some((ref prev_screen, prev_ptr, ref value)) = last
            && prev_screen == screen
            && prev_ptr == pass_ptr
        {
            return value.clone();
        }
        let value = parse(screen, ctx);
        last = Some((screen.to_string(), pass_ptr, value.clone()));
        value
    }
}
