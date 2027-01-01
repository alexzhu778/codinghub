//! Protocol types matching `work/ovis/shared/protocol.ts` 1:1.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandSource {
    Builtin,
    User,
    Project,
    Skill,
    Plugin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandTrigger {
    #[serde(rename = "$")]
    Dollar,
    #[serde(rename = "@")]
    At,
}

impl CommandTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dollar => "$",
            Self::At => "@",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillOrigin {
    User,
    Project,
    Bundled,
    Plugin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandVisibility {
    #[serde(rename = "offered")]
    Offered,
    #[serde(rename = "terminal")]
    Terminal,
    #[serde(rename = "agent-hidden")]
    AgentHidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandProvenanceTransport {
    Scan,
    Static,
    Native,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandProvenance {
    pub transport: CommandProvenanceTransport,
    pub verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandFormMatch {
    Bare,
    Sub { sub: String },
    Other,
}

impl Serialize for CommandFormMatch {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct SubObj<'a> {
            sub: &'a str,
        }
        match self {
            Self::Bare => serializer.serialize_str("bare"),
            Self::Other => serializer.serialize_str("other"),
            Self::Sub { sub } => SubObj { sub }.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for CommandFormMatch {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Str(String),
            Sub { sub: String },
        }
        match Raw::deserialize(deserializer)? {
            Raw::Str(s) if s == "bare" => Ok(Self::Bare),
            Raw::Str(s) if s == "other" => Ok(Self::Other),
            Raw::Str(other) => Err(serde::de::Error::unknown_variant(
                &other,
                &["bare", "other"],
            )),
            Raw::Sub { sub } => Ok(Self::Sub { sub }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandInteraction {
    None,
    Dialog,
    Terminal,
    Unknown,
}

/// One way a command can be typed and what it needs from the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandForm {
    #[serde(rename = "match")]
    pub match_kind: CommandFormMatch,
    pub interaction: CommandInteraction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog: Option<String>,
}

/// One slash command the pane's agent understands (`GET /api/pane/commands`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub source: CommandSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<CommandTrigger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<SkillOrigin>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forms: Option<Vec<CommandForm>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<CommandVisibility>,
    #[serde(rename = "chatPaletteHidden", skip_serializing_if = "Option::is_none")]
    pub chat_palette_hidden: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<CommandProvenance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadows: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandOutcomeState {
    #[serde(rename = "accepted")]
    Accepted,
    #[serde(rename = "interaction-required")]
    InteractionRequired,
    #[serde(rename = "result-observed")]
    ResultObserved,
    #[serde(rename = "terminal-required")]
    TerminalRequired,
    #[serde(rename = "unknown")]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandEvidenceKind {
    #[serde(rename = "transcript")]
    Transcript,
    #[serde(rename = "dialog")]
    Dialog,
    #[serde(rename = "recognized-result")]
    RecognizedResult,
    #[serde(rename = "native")]
    Native,
    #[serde(rename = "side-store")]
    SideStore,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcomeEvidence {
    pub kind: CommandEvidenceKind,
    pub at: String,
}

/// What the bridge knows about a command a user sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcome {
    pub id: String,
    pub pane_id: String,
    pub text: String,
    pub state: CommandOutcomeState,
    pub evidence: Vec<CommandOutcomeEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unattached_skills: Option<Vec<String>>,
    pub created_at: String,
    pub updated_at: String,
}
