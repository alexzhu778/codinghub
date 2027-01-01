//! Port of `server/background-agent.ts`.
//!
//! Handles `GET /api/pane/background-agent?pane_id=&agent_id=` by reusing
//! [`ovis_claude_subagents`] for Claude Code subagents and an injectable OpenCode store reader,
//! enforcing before/after session consistency (`409 background_target_changed`) and strict input
//! validation (`valid_detail_id`).

use std::path::{Path, PathBuf};

use ovis_claude_subagents::{
    BackgroundAgentDetailData, BackgroundAgentDetailResult, DetailRefusal, HerdrPane,
    PaneSessionInfo, background_agent_detail, background_command, format_iso_timestamp,
    valid_detail_id,
};
use serde::{Deserialize, Serialize};

/// Canonical HTTP route path for background agent detail requests.
pub const BACKGROUND_AGENT_PATH: &str = "/api/pane/background-agent";

/// Incoming HTTP-like request parameters for [`handle_background_agent_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundAgentRequest {
    pub method: String,
    pub pane_id: Option<String>,
    pub agent_id: Option<String>,
}

impl BackgroundAgentRequest {
    #[must_use]
    pub fn get(pane_id: impl Into<String>, agent_id: impl Into<String>) -> Self {
        Self {
            method: "GET".to_owned(),
            pane_id: Some(pane_id.into()),
            agent_id: Some(agent_id.into()),
        }
    }
}

/// Wire payload for `200 OK` (`PaneBackgroundAgentDetail` in `shared/protocol.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneBackgroundAgentDetail {
    #[serde(flatten)]
    pub detail: BackgroundAgentDetailData,
    pub server_time: String,
}

/// Wire payload for non-200 JSON API errors (`ApiError` in `shared/protocol.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorDetail {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub error: ApiErrorDetail,
}

/// Response body returned by [`handle_background_agent_request`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BackgroundAgentResponseBody {
    Detail(PaneBackgroundAgentDetail),
    Error(ApiErrorBody),
}

/// Full HTTP-like response returned by [`handle_background_agent_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundAgentResponse {
    pub status: u16,
    pub body: BackgroundAgentResponseBody,
}

impl BackgroundAgentResponse {
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match &self.body {
            BackgroundAgentResponseBody::Error(e) => Some(e.error.code.as_str()),
            BackgroundAgentResponseBody::Detail(_) => None,
        }
    }

    #[must_use]
    pub fn detail(&self) -> Option<&PaneBackgroundAgentDetail> {
        match &self.body {
            BackgroundAgentResponseBody::Detail(d) => Some(d),
            BackgroundAgentResponseBody::Error(_) => None,
        }
    }
}

/// OpenCode session handle returned by `opencodeAgents.sessionOf(paneId)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpencodeSessionInfo {
    pub path: PathBuf,
    pub session: String,
    pub live: bool,
}

/// Refusal reason returned by `opencodeAgentDetail`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpencodeDetailRefusal {
    NotFound,
    Command,
    Unavailable,
}

/// Result of reading an OpenCode subagent detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpencodeAgentDetailResult {
    Detail(BackgroundAgentDetailData),
    Refusal(OpencodeDetailRefusal),
}

/// Error returned by `pane_get` (e.g. herdr's `pane_not_found`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneLookupError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl PaneLookupError {
    #[must_use]
    pub fn not_found(pane_id: &str) -> Self {
        Self {
            status: 404,
            code: "pane_not_found".to_owned(),
            message: format!("pane not found: {pane_id}"),
        }
    }
}

/// Injectable dependencies for [`handle_background_agent_request`] (`BackgroundAgentDeps` in TS).
pub trait BackgroundAgentDeps {
    /// Looks up the pane as herdr currently reports it.
    ///
    /// # Errors
    /// Returns [`PaneLookupError`] (e.g. `404 pane_not_found`) if lookup fails.
    fn pane_get(&mut self, pane_id: &str) -> Result<HerdrPane, PaneLookupError>;

    /// Ensures Claude subagent session state is resolved for `pane`.
    fn ensure_claude(&mut self, pane: &HerdrPane);

    /// Returns the currently known Claude session for `pane_id`.
    fn claude_session_of(&self, pane_id: &str) -> Option<PaneSessionInfo>;

    /// Whether an OpenCode subagent tracker is wired in.
    fn has_opencode(&self) -> bool {
        false
    }

    /// Starts an OpenCode read generation (`beginRead`).
    fn opencode_begin_read(&mut self) -> u64 {
        0
    }

    /// Ensures OpenCode session state is resolved for `pane`.
    fn ensure_opencode(&mut self, _pane: &HerdrPane, _begun: u64) {}

    /// Returns the currently known OpenCode session for `pane_id`.
    fn opencode_session_of(&self, _pane_id: &str) -> Option<OpencodeSessionInfo> {
        None
    }

    /// Reads an OpenCode subagent's detail from `store`.
    fn read_opencode_detail(
        &mut self,
        _store: &Path,
        _session: &str,
        _agent_id: &str,
    ) -> OpencodeAgentDetailResult {
        OpencodeAgentDetailResult::Refusal(OpencodeDetailRefusal::NotFound)
    }

    /// Checks whether `agent_id` is a Claude background command rather than a subagent.
    fn is_claude_background_command(&self, parent_path: &Path, agent_id: &str) -> bool {
        background_command(parent_path, agent_id)
    }

    /// Reads a Claude subagent's bounded detail.
    fn read_claude_detail(
        &mut self,
        parent_path: &Path,
        agent_id: &str,
    ) -> BackgroundAgentDetailResult {
        background_agent_detail(parent_path, agent_id)
    }

    /// Current wall-clock time in epoch milliseconds (for `server_time`).
    fn now_ms(&self) -> i64;
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedSession {
    Other,
    None,
    Claude { path: PathBuf },
    Opencode { store: PathBuf, session: String },
}

fn same_session(before: &ResolvedSession, after: &ResolvedSession) -> bool {
    match (before, after) {
        (
            ResolvedSession::Opencode {
                store: s1,
                session: id1,
            },
            ResolvedSession::Opencode {
                store: s2,
                session: id2,
            },
        ) => s1 == s2 && id1 == id2,
        (ResolvedSession::Claude { path: p1 }, ResolvedSession::Claude { path: p2 }) => p1 == p2,
        _ => false,
    }
}

fn resolve_session(
    pane_id: &str,
    deps: &mut dyn BackgroundAgentDeps,
) -> Result<ResolvedSession, PaneLookupError> {
    let begun = if deps.has_opencode() {
        Some(deps.opencode_begin_read())
    } else {
        None
    };
    let pane = deps.pane_get(pane_id)?;
    if pane.agent.as_deref() == Some("opencode") && deps.has_opencode() {
        deps.ensure_opencode(&pane, begun.unwrap_or(0));
        return match deps.opencode_session_of(pane_id) {
            Some(known) if known.live => Ok(ResolvedSession::Opencode {
                store: known.path,
                session: known.session,
            }),
            _ => Ok(ResolvedSession::None),
        };
    }
    if pane.agent.as_deref() != Some("claude") {
        return Ok(ResolvedSession::Other);
    }
    deps.ensure_claude(&pane);
    match deps.claude_session_of(pane_id) {
        Some(info) => Ok(ResolvedSession::Claude {
            path: PathBuf::from(info.path),
        }),
        None => Ok(ResolvedSession::None),
    }
}

fn error_response(status: u16, code: &str, message: &str) -> BackgroundAgentResponse {
    BackgroundAgentResponse {
        status,
        body: BackgroundAgentResponseBody::Error(ApiErrorBody {
            error: ApiErrorDetail {
                code: code.to_owned(),
                message: message.to_owned(),
            },
        }),
    }
}

fn bad_request(code: &str, message: &str) -> BackgroundAgentResponse {
    error_response(400, code, message)
}

fn conflict_response(code: &str, message: &str) -> BackgroundAgentResponse {
    error_response(409, code, message)
}

fn unsupported(message: &str) -> BackgroundAgentResponse {
    error_response(501, "background_detail_unsupported", message)
}

fn not_found() -> BackgroundAgentResponse {
    error_response(
        404,
        "background_agent_not_found",
        "no such subagent in the pane's session",
    )
}

fn unavailable(message: &str) -> BackgroundAgentResponse {
    error_response(503, "background_store_unavailable", message)
}

fn ok_detail(detail: BackgroundAgentDetailData, now_ms: i64) -> BackgroundAgentResponse {
    BackgroundAgentResponse {
        status: 200,
        body: BackgroundAgentResponseBody::Detail(PaneBackgroundAgentDetail {
            detail,
            server_time: format_iso_timestamp(now_ms),
        }),
    }
}

/// Handles `GET /api/pane/background-agent?pane_id=&agent_id=` (`handleBackgroundAgentRequest` in TS).
pub fn handle_background_agent_request(
    request: &BackgroundAgentRequest,
    deps: &mut dyn BackgroundAgentDeps,
) -> BackgroundAgentResponse {
    if request.method != "GET" {
        return bad_request("method_not_allowed", "use GET");
    }
    let pane_id = match request.pane_id.as_deref() {
        Some(id) if !id.is_empty() => id,
        _ => return bad_request("missing_pane_id", "pane_id query parameter is required"),
    };
    let agent_id = match request.agent_id.as_deref() {
        Some(id) if !id.is_empty() => id,
        _ => return bad_request("missing_agent_id", "agent_id query parameter is required"),
    };
    if !valid_detail_id(agent_id) {
        return bad_request(
            "invalid_agent_id",
            "agent_id must be a word of letters, digits, - and _, at most 128 characters",
        );
    }

    let before = match resolve_session(pane_id, deps) {
        Ok(session) => session,
        Err(err) => return error_response(err.status, &err.code, &err.message),
    };

    match &before {
        ResolvedSession::Other => {
            unsupported("details can be read for a Claude Code or OpenCode subagent only")
        }
        ResolvedSession::None => unavailable("the pane's session is not known yet"),
        ResolvedSession::Opencode { store, session } => {
            let read = deps.read_opencode_detail(store, session, agent_id);
            let after = match resolve_session(pane_id, deps) {
                Ok(s) => s,
                Err(err) => return error_response(err.status, &err.code, &err.message),
            };
            if !same_session(&before, &after) {
                return conflict_response(
                    "background_target_changed",
                    "the pane no longer runs the session the agent belongs to",
                );
            }
            match read {
                OpencodeAgentDetailResult::Detail(detail) => ok_detail(detail, deps.now_ms()),
                OpencodeAgentDetailResult::Refusal(OpencodeDetailRefusal::Command) => {
                    unsupported("a background command's output is not read")
                }
                OpencodeAgentDetailResult::Refusal(OpencodeDetailRefusal::Unavailable) => {
                    unavailable("the session's store cannot be read as it is")
                }
                OpencodeAgentDetailResult::Refusal(OpencodeDetailRefusal::NotFound) => not_found(),
            }
        }
        ResolvedSession::Claude { path } => {
            if deps.is_claude_background_command(path, agent_id) {
                return unsupported("a background command's output is not read");
            }
            let read = deps.read_claude_detail(path, agent_id);
            let after = match resolve_session(pane_id, deps) {
                Ok(s) => s,
                Err(err) => return error_response(err.status, &err.code, &err.message),
            };
            if !same_session(&before, &after) {
                return conflict_response(
                    "background_target_changed",
                    "the pane no longer runs the session the agent belongs to",
                );
            }
            match read {
                BackgroundAgentDetailResult::Detail { detail } => ok_detail(detail, deps.now_ms()),
                BackgroundAgentDetailResult::Refusal {
                    refusal: DetailRefusal::Unavailable,
                } => unavailable("the session's files cannot be read as they are"),
                BackgroundAgentDetailResult::Refusal {
                    refusal: DetailRefusal::NotFound,
                } => not_found(),
            }
        }
    }
}
