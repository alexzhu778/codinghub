use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttachMode {
    #[serde(rename = "pty-cli")]
    PtyCli,
    #[serde(rename = "hc")]
    Hc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentsMode {
    Detected,
    Reported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForegroundMode {
    Job,
    Leader,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeenMode {
    Label,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnerMode {
    Server,
    Core,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeCapabilities {
    pub runtime: String,
    pub attach: AttachMode,
    pub agents: AgentsMode,
    pub foreground: ForegroundMode,
    pub seen: Option<SeenMode>,
    pub pins: bool,
    pub machines: bool,
    pub spawner: SpawnerMode,
    #[serde(rename = "acpChildren")]
    pub acp_children: bool,
    pub launcher: bool,
}

pub fn herdr_capabilities() -> RuntimeCapabilities {
    RuntimeCapabilities {
        runtime: "herdr".to_string(),
        attach: AttachMode::PtyCli,
        agents: AgentsMode::Detected,
        foreground: ForegroundMode::Job,
        seen: None,
        pins: false,
        machines: false,
        spawner: SpawnerMode::Server,
        launcher: false,
        acp_children: false,
    }
}

pub fn herdr_core_capabilities() -> RuntimeCapabilities {
    RuntimeCapabilities {
        runtime: "herdr-core".to_string(),
        attach: AttachMode::Hc,
        agents: AgentsMode::Reported,
        foreground: ForegroundMode::Leader,
        seen: Some(SeenMode::Label),
        pins: true,
        machines: true,
        spawner: SpawnerMode::Core,
        launcher: true,
        acp_children: true,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeState {
    served: Option<RuntimeCapabilities>,
}

impl RuntimeState {
    pub fn new() -> Self {
        Self { served: None }
    }

    pub fn capabilities(&self) -> RuntimeCapabilities {
        self.served.clone().unwrap_or_else(herdr_capabilities)
    }

    pub fn serve_runtime(&mut self, runtime: Option<RuntimeCapabilities>) {
        self.served = runtime;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrCoreLayout {
    pub rename: bool,
    pub split: bool,
    #[serde(rename = "move")]
    pub move_: bool,
    pub arrange: bool,
    pub worktrees: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeIdentity {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<HerdrCoreLayout>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_screen: Option<bool>,
}

/// Extracts `herdr-core` runtime identity and layout capabilities from a ping payload.
pub fn runtime_identity(said: Option<&Value>) -> RuntimeIdentity {
    let Some(obj) = said.and_then(Value::as_object) else {
        return RuntimeIdentity::default();
    };
    if obj.get("runtime").and_then(Value::as_str) != Some("herdr-core") {
        return RuntimeIdentity::default();
    }
    let offered = obj.get("layout").and_then(Value::as_object);
    let yes = |key: &str| -> bool {
        offered
            .and_then(|map| map.get(key))
            .and_then(Value::as_bool)
            == Some(true)
    };
    let restore_screen = if obj.get("restore_screen").and_then(Value::as_bool) == Some(true) {
        Some(true)
    } else {
        None
    };
    RuntimeIdentity {
        runtime: Some("herdr-core".to_string()),
        layout: Some(HerdrCoreLayout {
            rename: yes("rename"),
            split: yes("split"),
            move_: yes("move"),
            arrange: yes("arrange"),
            worktrees: yes("worktrees"),
        }),
        restore_screen,
    }
}
