use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{ConvAuxError, Result};

/// Transport through which a pane's model/effort is controlled (supported engines only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneModelVia {
    Acp,
    Codex,
    Claude,
    Pi,
}

/// One model choice offered by the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneModelChoice {
    pub id: String,
    pub label: String,
}

/// One reasoning effort choice offered by the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneModelEffort {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
}

/// Current model and effort selection reported by the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneModelSelection {
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// State returned by `GET /api/pane/model?pane_id=`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneModelState {
    pub via: PaneModelVia,
    pub models: Vec<PaneModelChoice>,
    pub efforts: Vec<PaneModelEffort>,
    pub current: PaneModelSelection,
}

/// Single model or effort change request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ModelChangeTarget {
    Model { model: String },
    Effort { effort: String },
}

/// Parsed `POST /api/pane/model` body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneModelChange {
    pub pane_id: String,
    pub target: ModelChangeTarget,
}

/// State returned by `POST /api/pane/model`, annotated with whether the change took effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneModelChanged {
    #[serde(flatten)]
    pub state: PaneModelState,
    pub applied: bool,
}

/// Returns whether `state` reflects the requested `change`.
#[must_use]
pub fn change_applied(state: &PaneModelState, change: &ModelChangeTarget) -> bool {
    match change {
        ModelChangeTarget::Model { model } => {
            state.current.model.as_deref() == Some(model.as_str())
        }
        ModelChangeTarget::Effort { effort } => {
            state.current.effort.as_deref() == Some(effort.as_str())
        }
    }
}

/// Driver interface for reading and changing a pane's model or effort.
pub trait ModelControl {
    fn read(&mut self) -> Result<Option<PaneModelState>>;
    fn change(&mut self, target: &ModelChangeTarget) -> Result<()>;
}

/// Sources passed to [`handle_pane_model_request`].
pub trait PaneModelSources {
    fn read_only(&self) -> bool;
    fn control(&mut self, pane_id: &str) -> Result<Option<Box<dyn ModelControl + '_>>>;
    fn in_terminal(&mut self, _pane_id: &str) -> Option<String> {
        None
    }
}

/// HTTP-like request representation for `/api/pane/model`.
#[derive(Debug, Clone, PartialEq)]
pub struct PaneModelRequest {
    pub method: String,
    pub pathname: String,
    pub pane_id_query: Option<String>,
    pub body: Option<Value>,
}

/// HTTP-like JSON response returned by [`handle_pane_model_request`].
#[derive(Debug, Clone, PartialEq)]
pub struct PaneModelResponse {
    pub status: u16,
    pub body: Value,
}

fn json_error(status: u16, code: &str, message: &str) -> PaneModelResponse {
    PaneModelResponse {
        status,
        body: json!({ "error": { "code": code, "message": message } }),
    }
}

fn no_control(reason: Option<String>) -> PaneModelResponse {
    match reason {
        None => json_error(
            404,
            "no_model_control",
            "This pane's agent takes no model change from here",
        ),
        Some(msg) => json_error(404, "model_in_terminal", &msg),
    }
}

/// Parses a `POST /api/pane/model` JSON object body.
pub fn parse_change(body: &Value) -> std::result::Result<PaneModelChange, PaneModelResponse> {
    let Some(obj) = body.as_object() else {
        return Err(json_error(400, "invalid_json", "Expected a JSON object."));
    };
    let Some(pane_id) = obj
        .get("pane_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Err(json_error(400, "missing_pane_id", "pane_id is required."));
    };
    let model = obj.get("model");
    let effort = obj.get("effort");
    if let Some(m) = model.and_then(Value::as_str)
        && effort.is_none()
    {
        return Ok(PaneModelChange {
            pane_id: pane_id.to_string(),
            target: ModelChangeTarget::Model {
                model: m.to_string(),
            },
        });
    }
    if let Some(e) = effort.and_then(Value::as_str)
        && model.is_none()
    {
        return Ok(PaneModelChange {
            pane_id: pane_id.to_string(),
            target: ModelChangeTarget::Effort {
                effort: e.to_string(),
            },
        });
    }
    Err(json_error(
        400,
        "invalid_model_change",
        "Name either a model or an effort.",
    ))
}

/// Handles `GET` and `POST` requests to `/api/pane/model`. Returns `None` for other pathnames.
pub fn handle_pane_model_request(
    request: &PaneModelRequest,
    sources: &mut dyn PaneModelSources,
) -> Option<PaneModelResponse> {
    if request.pathname != "/api/pane/model" {
        return None;
    }
    let response = match handle_inner(request, sources) {
        Ok(resp) => resp,
        Err(ConvAuxError::ModelChangeFailed(msg)) => json_error(409, "model_change_failed", &msg),
        Err(ConvAuxError::Herdr(err)) => json_error(500, &err.code, &err.message),
        Err(err) => json_error(500, "internal_error", &err.to_string()),
    };
    Some(response)
}

fn handle_inner(
    request: &PaneModelRequest,
    sources: &mut dyn PaneModelSources,
) -> Result<PaneModelResponse> {
    if request.method == "GET" {
        let Some(pane_id) = request.pane_id_query.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(json_error(
                400,
                "missing_pane_id",
                "pane_id query parameter is required",
            ));
        };
        let state = match sources.control(pane_id)? {
            Some(mut ctl) => ctl.read()?,
            None => None,
        };
        return match state {
            Some(st) => Ok(PaneModelResponse {
                status: 200,
                body: serde_json::to_value(st)?,
            }),
            None => Ok(no_control(sources.in_terminal(pane_id))),
        };
    }

    if request.method != "POST" {
        return Ok(json_error(400, "method_not_allowed", "Use GET or POST."));
    }
    if sources.read_only() {
        return Ok(json_error(403, "read_only", "This device can only watch."));
    }
    let Some(ref body) = request.body else {
        return Ok(json_error(400, "invalid_json", "Request body is required."));
    };
    let parsed = match parse_change(body) {
        Ok(c) => c,
        Err(resp) => return Ok(resp),
    };

    let post_result: Option<PaneModelResponse> = {
        let ctl_opt = sources.control(&parsed.pane_id)?;
        if let Some(mut ctl) = ctl_opt {
            if let Some(before) = ctl.read()? {
                let offered = match &parsed.target {
                    ModelChangeTarget::Model { model } => {
                        before.models.iter().any(|c| c.id == *model)
                    }
                    ModelChangeTarget::Effort { effort } => {
                        before.efforts.iter().any(|c| c.id == *effort)
                    }
                };
                if !offered {
                    Some(json_error(
                        400,
                        "invalid_model_choice",
                        "That choice is not one the agent offers now.",
                    ))
                } else {
                    match ctl.change(&parsed.target) {
                        Ok(()) => match ctl.read()? {
                            None => Some(json_error(
                                409,
                                "model_change_failed",
                                "The agent did not report its model after the change",
                            )),
                            Some(after) => {
                                let applied = change_applied(&after, &parsed.target);
                                let changed = PaneModelChanged {
                                    state: after,
                                    applied,
                                };
                                Some(PaneModelResponse {
                                    status: 200,
                                    body: serde_json::to_value(changed)?,
                                })
                            }
                        },
                        Err(ConvAuxError::ModelChangeFailed(msg)) => {
                            Some(json_error(409, "model_change_failed", &msg))
                        }
                        Err(err) => return Err(err),
                    }
                }
            } else {
                None
            }
        } else {
            None
        }
    };
    match post_result {
        Some(resp) => Ok(resp),
        None => Ok(no_control(sources.in_terminal(&parsed.pane_id))),
    }
}
