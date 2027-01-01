//! OpenCode subagent tree tracking, status derivation, and detail trimming
//! (1:1 port of Ovis `server/opencode-subagents.ts`, with trait-abstracted storage).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use indexmap::IndexMap;
use js_blank::js_trim;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub use ovis_claude_subagents::{
    BackgroundAgentDetailData, DETAIL_LIMITS, DetailEvent, DetailEventKind, DetailKind,
    DetailLimits, DetailRefusal, FitDetailResult, OmoTask, TaskStatus, TerminalStatus, fit_detail,
    format_iso_timestamp, parse_iso_timestamp,
};
pub use ovis_grok_omp_acp_readers::SupportedEngine;

use crate::error::OpenCodeRuntimeError;

/// `agent_session.source` value for last-seen OpenCode sessions.
pub const OPENCODE_LAST_SEEN_SOURCE: &str = "ovis:opencode-last-seen";

/// Window (24 hours) for retaining recently ended subagents and background shells.
pub const RECENT_MS: i64 = 24 * 60 * 60_000;

/// Maximum number of recently ended tasks returned.
pub const RECENT_LIMIT: usize = 10;

/// Page size for scanning child sessions and parent messages (`SUBAGENT_PAGE`).
pub const SUBAGENT_PAGE: usize = 1000;

/// Maximum number of running tasks materialized (`RUNNING_LIMIT`).
pub const RUNNING_LIMIT: usize = 1000;

/// Slack subtracted from `service_start` when classifying orphaned runs (`START_SLACK_MS`).
pub const START_SLACK_MS: i64 = 5_000;

/// Number of children whose work metrics are queried per step (`WORK_STEP`).
pub const WORK_STEP: usize = 50;

/// Maximum consecutive retry attempts on transient store errors during paged reads.
pub const STEP_TRIES: usize = 50;

/// Maximum byte size of a single extracted detail record (`DETAIL_RECORD_BYTES`).
pub const DETAIL_RECORD_BYTES: usize = 64 * 1024;

/// Maximum byte size of a raw `session_message.data` row inspected for detail (`DETAIL_ROW_BYTES`).
pub const DETAIL_ROW_BYTES: usize = 4 * 1024 * 1024;

const NAMED_SPAN: u64 = 1_u64 << 48;
const RUN_ROW_TYPES: [&str; 6] = [
    "user",
    "synthetic",
    "assistant",
    "idle",
    "shell",
    "compaction",
];

/// Validates whether `name` is one of the 9 supported engines.
#[must_use]
pub fn is_supported_engine(name: &str) -> bool {
    SupportedEngine::from_name(name).is_ok()
}

/// Session reference reported by herdr for an OpenCode pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeAgentSession {
    pub agent: String,
    pub source: String,
    pub kind: String,
    pub value: String,
}

/// Pane descriptor consumed by [`OpencodeSubagentStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodePane {
    pub pane_id: String,
    pub agent: Option<String>,
    #[serde(default)]
    pub agent_status: Option<String>,
    #[serde(default)]
    pub agent_session: Option<OpenCodeAgentSession>,
}

/// Extracts a valid OpenCode session ID from a pane (`opencodeSessionId` in `server/opencode.ts`).
#[must_use]
pub fn opencode_session_id(pane: &OpenCodePane) -> Option<String> {
    static SESSION_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let session = pane.agent_session.as_ref()?;
    if session.agent != "opencode"
        || (session.source != "herdr:opencode" && session.source != OPENCODE_LAST_SEEN_SOURCE)
        || session.kind != "id"
    {
        return None;
    }
    let valid = SESSION_RE
        .get_or_init(|| Regex::new(r"^ses_[A-Za-z0-9]{1,64}$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(&session.value));
    valid.then(|| session.value.clone())
}

/// Extracts the OpenCode session ID currently on screen (`herdr:opencode` only).
#[must_use]
pub fn opencode_session_on_screen(pane: &OpenCodePane) -> Option<String> {
    if pane
        .agent_session
        .as_ref()
        .is_some_and(|s| s.source == "herdr:opencode")
    {
        opencode_session_id(pane)
    } else {
        None
    }
}

/// Aggregate subagent & background shell state for an OpenCode session (`OpencodeSubagentState`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodeSubagentState {
    pub tasks: Vec<OmoTask>,
    pub running: usize,
    #[serde(rename = "turnRunning")]
    pub turn_running: usize,
    #[serde(rename = "promptAt")]
    pub prompt_at: Option<i64>,
    pub unlisted: usize,
}

impl OpencodeSubagentState {
    /// Empty state (`NOTHING`).
    #[must_use]
    pub fn empty() -> Self {
        Self {
            tasks: Vec::new(),
            running: 0,
            turn_running: 0,
            prompt_at: None,
            unlisted: 0,
        }
    }
}

/// Refusal reason returned by [`opencode_agent_detail`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpencodeAgentDetailRefusal {
    NotFound,
    Unavailable,
    Command,
}

impl From<DetailRefusal> for OpencodeAgentDetailRefusal {
    fn from(r: DetailRefusal) -> Self {
        match r {
            DetailRefusal::NotFound => Self::NotFound,
            DetailRefusal::Unavailable => Self::Unavailable,
        }
    }
}

/// Result of [`opencode_agent_detail`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OpencodeAgentDetailResult {
    Detail { detail: BackgroundAgentDetailData },
    Refusal { refusal: OpencodeAgentDetailRefusal },
}

/// Terminal outcome and timestamp for a subagent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct End {
    pub status: TerminalStatus,
    pub at: i64,
}

/// Parent's latest record about a child session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Told {
    pub id: String,
    pub seq: i64,
    pub end: Option<End>,
    pub waiting: bool,
    pub updated: i64,
    pub named: Option<u64>,
    pub notice: bool,
    #[serde(default)]
    pub set_aside: bool,
}

/// Incremental parent-session scan log (`ParentLog`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentLog {
    pub after: i64,
    pub rows: usize,
    pub since: i64,
    pub told: BTreeMap<String, Told>,
}

impl Default for ParentLog {
    fn default() -> Self {
        Self {
            after: -1,
            rows: 0,
            since: 0,
            told: BTreeMap::new(),
        }
    }
}

/// Reads the 48-bit monotonic timestamp+counter from an OpenCode `msg_` identifier (`named`).
#[must_use]
pub fn named(id: &str) -> Option<u64> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let matched = RE
        .get_or_init(|| Regex::new(r"^msg_[0-9a-f]{12}[0-9A-Za-z]{14}$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(id));
    if !matched {
        return None;
    }
    u64::from_str_radix(&id[4..16], 16).ok()
}

/// Modular 48-bit ordering comparison (`namedAfter`).
#[must_use]
pub const fn named_after(a: u64, b: u64) -> bool {
    a != b && (a.wrapping_sub(b) & (NAMED_SPAN - 1)) < (NAMED_SPAN / 2)
}

fn newer(said: &Told, was: Option<&Told>) -> bool {
    let Some(was) = was else {
        return true;
    };
    if let (Some(sn), Some(wn)) = (said.named, was.named) {
        if said.notice && was.waiting && named_after(wn, sn) {
            return false;
        }
        if was.notice && said.waiting && named_after(sn, wn) {
            return true;
        }
    }
    said.seq >= was.seq
}

fn slice_utf16(s: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for ch in s.chars() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        out.push(ch);
        units += len;
    }
    out
}

fn label_from_str(s: &str) -> Option<String> {
    let trimmed = js_trim(s);
    if trimmed.is_empty() {
        None
    } else {
        Some(slice_utf16(trimmed, 300))
    }
}

fn label_value(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).and_then(label_from_str)
}

fn stamp_value(v: Option<&Value>) -> Option<i64> {
    let val = v?;
    if let Some(i) = val.as_i64() {
        return (i > 0).then_some(i);
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f > 0.0
    {
        return Some(f as i64);
    }
    None
}

fn count_value(v: Option<&Value>) -> u64 {
    let Some(val) = v else {
        return 0;
    };
    if let Some(u) = val.as_u64() {
        return u;
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f > 0.0
    {
        return f as u64;
    }
    0
}

fn iso(at: Option<i64>) -> Option<String> {
    at.map(format_iso_timestamp)
}

fn parse_json_object(raw: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default()
}

/// Summary of a parent session's message head returned by [`OpenCodeStore::parent_head`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentHead {
    pub newest: Option<i64>,
    pub since: Option<i64>,
    pub idle: Option<i64>,
    pub changed: Vec<String>,
}

/// Extracted `subagent` tool call from a parent assistant message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentSubagentCall {
    pub status: Option<String>,
    pub child: Option<String>,
    pub answer: Option<String>,
    pub error: Option<String>,
    pub message: Option<String>,
    pub at: Option<i64>,
}

/// Parent message row carrying subagent calls or synthetic completion notices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentRow {
    pub id: String,
    pub seq: i64,
    pub msg_type: String,
    pub created: i64,
    pub updated: i64,
    pub calls: Vec<ParentSubagentCall>,
    pub notified: Option<String>,
    pub state: Option<String>,
    pub at: Option<i64>,
}

/// Background shell message row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRow {
    pub id: String,
    pub shell: Option<String>,
    pub command: Option<String>,
    pub status: Option<String>,
    pub exit: Option<i64>,
    pub started: Option<i64>,
    pub created: i64,
    pub updated: i64,
}

/// Result of querying background shells for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellQueryResult {
    pub running_count: usize,
    pub rows: Vec<ShellRow>,
}

/// Lightweight child session row returned during paged scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanPageRow {
    pub rid: i64,
    pub id: String,
    pub msg_type: Option<String>,
    pub ended: bool,
    pub ended_at: Option<i64>,
    pub archived: bool,
}

/// Full child run record loaded during the reread phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptRun {
    pub id: String,
    pub created: i64,
    pub msg_type: String,
    pub at: i64,
    pub outcome: Option<String>,
    pub created_at: Option<i64>,
    pub completed: Option<i64>,
    pub finish: Option<String>,
    pub error: Option<String>,
    pub error_type: Option<String>,
    pub dispatched: Option<i64>,
    pub title: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
}

/// Child session work metrics (`childWork`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildWork {
    pub turns: u64,
    pub tool_calls: u64,
    pub tokens: Option<u64>,
    pub model: Option<String>,
}

/// Extracted row for [`opencode_agent_detail`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakenRow {
    pub seq: i64,
    pub time_created: i64,
    pub created: Option<i64>,
    pub shown: Option<String>,
    pub bytes: Option<usize>,
}

/// Read-only storage trait abstracting OpenCode's `session_v2` and `session_message` tables.
/// `(title, agent)` metadata tuple returned by [`OpenCodeStore::find_child_meta`].
pub type ChildMeta = (Option<String>, Option<String>);

pub trait OpenCodeStore {
    /// Column names present on `session_v2` (`pragma_table_info('session_v2')`).
    fn session_v2_columns(&self) -> Result<HashSet<String>, OpenCodeRuntimeError>;

    /// `session_v2.revert` JSON text for `session_id`.
    fn session_revert(&self, session_id: &str) -> Result<Option<String>, OpenCodeRuntimeError>;

    /// `seq` of a specific message ID in `session_id`.
    fn message_seq_by_id(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<i64>, OpenCodeRuntimeError>;

    /// Aggregate head metadata for incremental parent scanning.
    fn parent_head(
        &self,
        session_id: &str,
        log_after: i64,
        log_since: i64,
        end_seq: i64,
    ) -> Result<ParentHead, OpenCodeRuntimeError>;

    /// Counts messages in `session_id` with `seq <= max_seq`.
    fn count_messages_up_to(
        &self,
        session_id: &str,
        max_seq: i64,
    ) -> Result<usize, OpenCodeRuntimeError>;

    /// Counts how many of `ids` still exist in `session_id`.
    fn count_kept_messages(
        &self,
        session_id: &str,
        ids: &[String],
    ) -> Result<usize, OpenCodeRuntimeError>;

    /// Returns IDs from `stamps` whose `time_updated` differs from the recorded timestamp.
    fn rewritten_message_ids(
        &self,
        session_id: &str,
        stamps: &[(String, i64)],
    ) -> Result<Vec<String>, OpenCodeRuntimeError>;

    /// Re-reads parent rows whose ID is in `reread_ids` and that either name a subagent or are
    /// in `kept_ids`.
    fn reread_parent_rows(
        &self,
        session_id: &str,
        reread_ids: &[String],
        kept_ids: &[String],
    ) -> Result<Vec<ParentRow>, OpenCodeRuntimeError>;

    /// Returns the max `seq` of the next page of up to `limit` messages with `after_seq < seq < end_seq`.
    fn next_parent_page_upto(
        &self,
        session_id: &str,
        after_seq: i64,
        end_seq: i64,
        limit: usize,
    ) -> Result<Option<i64>, OpenCodeRuntimeError>;

    /// Returns subagent-naming parent rows with `after_seq < seq <= upto_seq`.
    fn parent_rows_in_range(
        &self,
        session_id: &str,
        after_seq: i64,
        upto_seq: i64,
    ) -> Result<Vec<ParentRow>, OpenCodeRuntimeError>;

    /// Queries background shell rows and running count for `session_id`.
    #[allow(clippy::too_many_arguments)]
    fn query_shells(
        &self,
        session_id: &str,
        live: bool,
        service_start: Option<i64>,
        start_slack_ms: i64,
        recent_cutoff: i64,
        running_limit: usize,
        recent_limit: usize,
    ) -> Result<ShellQueryResult, OpenCodeRuntimeError>;

    /// Scans one page of child sessions (`parent_id = session_id AND rowid > after_rowid`).
    fn scan_child_page(
        &self,
        parent_id: &str,
        after_rowid: i64,
        limit: usize,
        has_time_archived: bool,
    ) -> Result<Vec<ScanPageRow>, OpenCodeRuntimeError>;

    /// Latest `time_created` of `user` or `synthetic` message in `session_id`.
    fn latest_dispatched_at(&self, session_id: &str) -> Result<Option<i64>, OpenCodeRuntimeError>;

    /// Latest `user` message `(data, time_created)` for `session_id`.
    fn latest_user_prompt(
        &self,
        session_id: &str,
    ) -> Result<Option<(String, i64)>, OpenCodeRuntimeError>;

    /// Loads full run details for one child session ID.
    fn load_kept_run(
        &self,
        session_id: &str,
        columns: &HashSet<String>,
    ) -> Result<Option<KeptRun>, OpenCodeRuntimeError>;

    /// Computes assistant turn count, tool call count, tokens, and model for a child session.
    fn child_work(&self, session_id: &str) -> Result<ChildWork, OpenCodeRuntimeError>;

    /// Looks up `(title, agent)` (each truncated to 300 UTF-16 units) for a child session.
    fn find_child_meta(
        &self,
        child_id: &str,
        parent_id: &str,
        columns: &HashSet<String>,
    ) -> Result<Option<ChildMeta>, OpenCodeRuntimeError>;

    /// Returns whether `child_id` matches a background shell row in `session_id`.
    fn has_background_shell(
        &self,
        session_id: &str,
        child_id: &str,
    ) -> Result<bool, OpenCodeRuntimeError>;

    /// Computes the revert boundary `end` seq for `session_id` (`sessionView(db, id)?.end`).
    fn session_view_end(&self, session_id: &str) -> Result<Option<i64>, OpenCodeRuntimeError>;

    /// Latest `user` message `seq` strictly less than `end_seq`.
    fn latest_user_seq_before(
        &self,
        session_id: &str,
        end_seq: i64,
    ) -> Result<Option<i64>, OpenCodeRuntimeError>;

    /// Extracts bounded `$.text` for a `user` prompt row.
    fn take_user_prompt_text(
        &self,
        session_id: &str,
        seq: i64,
        max_row_bytes: usize,
        max_record_bytes: usize,
    ) -> Result<Option<TakenRow>, OpenCodeRuntimeError>;

    /// Returns newest `assistant` message `seq`s with `after_seq < seq < end_seq`, descending,
    /// capped at `limit`.
    fn assistant_seqs_between(
        &self,
        session_id: &str,
        after_seq: i64,
        end_seq: i64,
        limit: usize,
    ) -> Result<Vec<i64>, OpenCodeRuntimeError>;

    /// Extracts bounded JSON array of `{type, text, name, input}` for `text`/`tool` parts.
    fn take_assistant_step_parts(
        &self,
        session_id: &str,
        seq: i64,
        max_row_bytes: usize,
        max_record_bytes: usize,
    ) -> Result<Option<TakenRow>, OpenCodeRuntimeError>;
}

/// Opener trait corresponding to `withStore(path, read, busyMs)`.
pub trait OpenCodeStoreOpener: Send + Sync {
    /// Opens the store at `path` and invokes `f` with a read-only [`OpenCodeStore`] handle.
    fn with_store<T>(
        &self,
        path: &str,
        busy_ms: Option<u64>,
        f: &mut dyn FnMut(&dyn OpenCodeStore) -> Result<T, OpenCodeRuntimeError>,
    ) -> Result<T, OpenCodeRuntimeError>;
}

fn run_end(run: &KeptRun) -> Option<End> {
    if run.msg_type == "idle" {
        let status = match run.outcome.as_deref() {
            Some("failed") => TerminalStatus::Failed,
            Some("interrupted") => TerminalStatus::Cancelled,
            _ => TerminalStatus::Completed,
        };
        return Some(End {
            status,
            at: run.created_at.unwrap_or(run.at),
        });
    }
    if run.msg_type == "assistant"
        && let Some(completed) = run.completed
    {
        if let Some(err) = run.error.as_deref()
            && err != "null"
        {
            let status = if run.error_type.as_deref() == Some("aborted") {
                TerminalStatus::Cancelled
            } else {
                TerminalStatus::Failed
            };
            return Some(End {
                status,
                at: completed,
            });
        }
        if let Some(finish) = run.finish.as_deref()
            && finish != "tool-calls"
        {
            return Some(End {
                status: TerminalStatus::Completed,
                at: completed,
            });
        }
    }
    None
}

fn parse_parent_row(row: &ParentRow) -> Vec<(String, Told)> {
    let mut told = Vec::new();
    let row_named = named(&row.id);
    let mut said = |child: String, end: Option<End>, waiting: bool, notice: bool| {
        told.push((
            child,
            Told {
                id: row.id.clone(),
                seq: row.seq,
                end,
                waiting,
                updated: row.updated,
                named: row_named,
                notice,
                set_aside: false,
            },
        ));
    };

    if row.msg_type == "synthetic"
        && let Some(child) = row.notified.as_deref().and_then(label_from_str)
    {
        let status = match row.state.as_deref() {
            Some("error") => TerminalStatus::Failed,
            Some("cancelled") => TerminalStatus::Cancelled,
            _ => TerminalStatus::Completed,
        };
        let at = row.at.filter(|&t| t > 0).unwrap_or(row.created);
        said(child, Some(End { status, at }), false, true);
    }

    for call in &row.calls {
        let Some(child) = call.child.as_deref().and_then(label_from_str) else {
            continue;
        };
        let at = call.at.filter(|&t| t > 0).unwrap_or(row.updated);
        match call.status.as_deref() {
            Some("running") => said(child, None, true, false),
            Some("error") => {
                let is_cancelled = call.error.as_deref() == Some("aborted")
                    || call
                        .message
                        .as_deref()
                        .is_some_and(|m| m.starts_with("Subagent cancelled"));
                let status = if is_cancelled {
                    TerminalStatus::Cancelled
                } else {
                    TerminalStatus::Failed
                };
                said(child, Some(End { status, at }), false, false);
            }
            Some("completed") => {
                let end = if call.answer.as_deref() == Some("running") {
                    None
                } else {
                    Some(End {
                        status: TerminalStatus::Completed,
                        at,
                    })
                };
                said(child, end, false, false);
            }
            _ => {}
        }
    }

    told
}

fn child_end(own: Option<End>, told: Option<&Told>, dispatched: Option<i64>) -> Option<End> {
    let Some(told) = told else {
        return own;
    };
    if let (Some(tend), Some(disp)) = (told.end, dispatched)
        && disp >= tend.at
    {
        return own;
    }
    told.end
}

#[derive(Debug, Clone)]
struct EndedEntry {
    id: String,
    at: i64,
}

#[derive(Debug, Clone)]
struct StoppedEntry {
    run: KeptRun,
    at: i64,
    end: Option<End>,
}

#[derive(Debug, Clone)]
struct ShownEntry {
    run: KeptRun,
    at: Option<i64>,
    end: Option<End>,
}

#[derive(Debug, Clone)]
struct Scan {
    session_id: String,
    now: i64,
    live: bool,
    service_start: Option<i64>,
    detail: bool,
    columns: Option<HashSet<String>>,
    after: i64,
    paged: bool,
    shells: Option<Vec<OmoTask>>,
    shell_running: usize,
    told: Option<BTreeMap<String, Told>>,
    log: ParentLog,
    since: Option<i64>,
    newest: i64,
    idle: i64,
    end: i64,
    parent_ends: bool,
    open: Vec<String>,
    ended: Vec<EndedEntry>,
    ids: Option<Vec<String>>,
    reread: usize,
    prompt_at: Option<i64>,
    running: usize,
    turn_running: usize,
    going: Vec<KeptRun>,
    stopped: Vec<StoppedEntry>,
    state: Option<OpencodeSubagentState>,
    shown: Vec<ShownEntry>,
    work: HashMap<String, ChildWork>,
    worked: usize,
    finished: bool,
}

impl Scan {
    fn new(
        session_id: String,
        now: i64,
        live: bool,
        service_start: Option<i64>,
        detail: bool,
        log: ParentLog,
        parent_ends: bool,
    ) -> Self {
        Self {
            session_id,
            now,
            live,
            service_start,
            detail,
            columns: None,
            after: 0,
            paged: false,
            shells: None,
            shell_running: 0,
            told: if parent_ends {
                None
            } else {
                Some(BTreeMap::new())
            },
            log,
            since: None,
            newest: 0,
            idle: -1,
            end: i64::MAX,
            parent_ends,
            open: Vec::new(),
            ended: Vec::new(),
            ids: None,
            reread: 0,
            prompt_at: None,
            running: 0,
            turn_running: 0,
            going: Vec::new(),
            stopped: Vec::new(),
            state: None,
            shown: Vec::new(),
            work: HashMap::new(),
            worked: 0,
            finished: false,
        }
    }
}

fn parent_step(store: &dyn OpenCodeStore, scan: &mut Scan) -> Result<(), OpenCodeRuntimeError> {
    let sid = scan.session_id.clone();
    if scan.since.is_none() {
        let mut log = scan.log.clone();
        if scan
            .columns
            .as_ref()
            .is_some_and(|cols| cols.contains("revert"))
            && let Some(rev) = store.session_revert(&sid)?
        {
            let rev_obj = parse_json_object(&rev);
            if let Some(boundary) = rev_obj.get("messageID").and_then(Value::as_str)
                && let Some(seq) = store.message_seq_by_id(&sid, boundary)?
            {
                scan.end = seq;
            }
        }
        if log.after >= scan.end {
            log = ParentLog::default();
        }
        let head = store.parent_head(&sid, log.after, log.since, scan.end)?;
        let since = head.since.unwrap_or(0);
        scan.since = Some(since);
        scan.idle = head.idle.unwrap_or(-1);
        if log.after >= 0 && since < log.since {
            log = ParentLog::default();
        }
        if log.after >= 0 {
            let rows = store.count_messages_up_to(&sid, log.after)?;
            let mut id_set = HashSet::new();
            let mut ids = Vec::new();
            for said in log.told.values() {
                if id_set.insert(said.id.clone()) {
                    ids.push(said.id.clone());
                }
            }
            let kept = store.count_kept_messages(&sid, &ids)?;
            let mut told = log.told.clone();
            let mut whole = rows == log.rows && kept == ids.len();
            if whole {
                let mut stamp_map: IndexMap<String, i64> = IndexMap::new();
                for said in log.told.values() {
                    stamp_map.insert(said.id.clone(), said.updated);
                }
                let stamps: Vec<(String, i64)> = stamp_map.into_iter().collect();
                let rewritten = store.rewritten_message_ids(&sid, &stamps)?;
                let mut reread_set = HashSet::new();
                let mut reread = Vec::new();
                for id in head.changed.into_iter().chain(rewritten) {
                    if reread_set.insert(id.clone()) {
                        reread.push(id);
                    }
                }
                for row in store.reread_parent_rows(&sid, &reread, &ids)? {
                    let now = parse_parent_row(&row);
                    if told.iter().any(|(child, said)| {
                        said.id == row.id && !now.iter().any(|(c, _)| c == child)
                    }) {
                        whole = false;
                        break;
                    }
                    if now.iter().any(|(child, said)| {
                        !said.waiting
                            && told
                                .get(child)
                                .is_some_and(|w| w.id == said.id && w.set_aside)
                    }) {
                        whole = false;
                        break;
                    }
                    for (child, mut said) in now {
                        let existing = told.get(&child);
                        let same_id = existing.is_some_and(|w| w.id == said.id);
                        if same_id || newer(&said, existing) {
                            said.set_aside = same_id && existing.is_some_and(|w| w.set_aside);
                            told.insert(child, said);
                        }
                    }
                }
            }
            log = if whole {
                ParentLog { told, ..log }
            } else {
                ParentLog::default()
            };
        }
        scan.log = log;
        scan.newest = head.newest.unwrap_or(0);
    }

    let upto = store.next_parent_page_upto(&sid, scan.log.after, scan.end, SUBAGENT_PAGE)?;
    if let Some(upto_seq) = upto
        && scan.log.after < scan.newest
    {
        for row in store.parent_rows_in_range(&sid, scan.log.after, upto_seq)? {
            for (child, said) in parse_parent_row(&row) {
                let was = scan.log.told.get(&child).cloned();
                if newer(&said, was.as_ref()) {
                    scan.log.told.insert(child, said);
                } else if said.notice
                    && let Some(mut w) = was
                    && w.waiting
                    && said.seq > w.seq
                {
                    w.set_aside = true;
                    scan.log.told.insert(child, w);
                }
            }
        }
        scan.log.after = upto_seq.min(scan.newest);
        if scan.log.after < scan.newest {
            return Ok(());
        }
    }

    let rows = store.count_messages_up_to(&sid, scan.log.after)?;
    scan.log.rows = rows;
    scan.log.since = scan.since.unwrap_or(0);
    let filtered: BTreeMap<String, Told> = scan
        .log
        .told
        .iter()
        .filter(|(_, said)| {
            let orphan = said.end.is_none()
                && scan
                    .service_start
                    .is_some_and(|start| said.updated < start - START_SLACK_MS);
            !(orphan || said.waiting && said.seq < scan.idle)
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    scan.told = Some(filtered);
    Ok(())
}

fn shell_step(store: &dyn OpenCodeStore, scan: &mut Scan) -> Result<(), OpenCodeRuntimeError> {
    let result = store.query_shells(
        &scan.session_id,
        scan.live,
        scan.service_start,
        START_SLACK_MS,
        scan.now - RECENT_MS,
        RUNNING_LIMIT,
        RECENT_LIMIT,
    )?;
    let mut shells = Vec::new();
    scan.shell_running = result.running_count;
    for row in result.rows {
        let id = row
            .shell
            .as_deref()
            .and_then(label_from_str)
            .unwrap_or_else(|| row.id.clone());
        let title = row
            .command
            .as_deref()
            .and_then(label_from_str)
            .unwrap_or_else(|| id.clone());
        let ended = if row.status.as_deref() == Some("running") {
            None
        } else {
            Some(End {
                status: if row.exit == Some(0) {
                    TerminalStatus::Completed
                } else {
                    TerminalStatus::Failed
                },
                at: row.updated,
            })
        };
        let orphan = scan
            .service_start
            .is_some_and(|start| row.updated < start - START_SLACK_MS);
        let started = row.started.unwrap_or(row.created);
        if ended.is_none() && scan.live && !orphan {
            shells.push(OmoTask {
                id,
                title,
                category: Some("shell".to_string()),
                model: None,
                status: TaskStatus::Running,
                started_at: iso(Some(started)),
                ended_at: None,
                turns: None,
                tool_calls: None,
                tokens: None,
                detail_kind: None,
            });
            continue;
        }
        let at = ended.map_or(row.updated, |e| e.at);
        if scan.now - at > RECENT_MS {
            continue;
        }
        shells.push(OmoTask {
            id,
            title,
            category: Some("shell".to_string()),
            model: None,
            status: ended.map_or(TaskStatus::Lost, |e| e.status.into()),
            started_at: iso(Some(started)),
            ended_at: iso(Some(at)),
            turns: None,
            tool_calls: None,
            tokens: None,
            detail_kind: None,
        });
    }
    scan.shells = Some(shells);
    Ok(())
}

fn scan_page(
    store: &dyn OpenCodeStore,
    scan: &mut Scan,
    columns: &HashSet<String>,
) -> Result<(), OpenCodeRuntimeError> {
    let rows = store.scan_child_page(
        &scan.session_id,
        scan.after,
        SUBAGENT_PAGE + 1,
        columns.contains("time_archived"),
    )?;
    let has_more = rows.len() > SUBAGENT_PAGE;
    let page_len = rows.len().min(SUBAGENT_PAGE);
    let mut last_rid = scan.after;

    for row in &rows[..page_len] {
        last_rid = row.rid;
        if row.msg_type.is_none() || row.archived {
            continue;
        }
        let told = scan.told.as_ref().and_then(|t| t.get(&row.id));
        let own = if row.ended {
            Some(End {
                status: TerminalStatus::Completed,
                at: row.ended_at.unwrap_or(0),
            })
        } else {
            None
        };
        let disp = if told.is_some_and(|t| t.end.is_some()) {
            store.latest_dispatched_at(&row.id)?
        } else {
            None
        };
        let end = child_end(own, told, disp);
        let Some(end) = end else {
            scan.open.push(row.id.clone());
            continue;
        };
        let at = end.at;
        let dominated =
            scan.ended.len() == RECENT_LIMIT && scan.ended.last().is_some_and(|last| at <= last.at);
        if scan.now - at > RECENT_MS || dominated {
            continue;
        }
        scan.ended.push(EndedEntry {
            id: row.id.clone(),
            at,
        });
        scan.ended.sort_by(|a, b| b.at.cmp(&a.at));
        scan.ended.truncate(RECENT_LIMIT);
    }
    scan.after = last_rid;
    scan.paged = !has_more;
    Ok(())
}

fn reread_page(
    store: &dyn OpenCodeStore,
    scan: &mut Scan,
    columns: &HashSet<String>,
) -> Result<(), OpenCodeRuntimeError> {
    if scan.ids.is_none() {
        let prompt = store.latest_user_prompt(&scan.session_id)?;
        scan.prompt_at = prompt.map(|(data, tc)| {
            let obj = parse_json_object(&data);
            stamp_value(
                obj.get("time")
                    .and_then(Value::as_object)
                    .and_then(|t| t.get("created")),
            )
            .unwrap_or(tc)
        });
        let mut ids = scan.open.clone();
        ids.extend(scan.ended.iter().map(|e| e.id.clone()));
        scan.ids = Some(ids);
    }

    let ids_slice: Vec<String> = match scan.ids.as_ref() {
        Some(all) => {
            let start = scan.reread.min(all.len());
            let end = (start + SUBAGENT_PAGE).min(all.len());
            all[start..end].to_vec()
        }
        None => Vec::new(),
    };

    // Load all rows for this page first so that a mid-page transient store error does not
    // partially mutate scan.running / scan.going / scan.stopped (matching JS flatMap before loop).
    let mut page = Vec::with_capacity(ids_slice.len());
    for id in &ids_slice {
        if let Some(run) = store.load_kept_run(id, columns)? {
            page.push(run);
        }
    }

    let last_at = |run: &KeptRun| run.completed.or(run.created_at).unwrap_or(run.at);
    let orphan = |run: &KeptRun| {
        scan.service_start
            .is_some_and(|start| last_at(run) < start - START_SLACK_MS)
    };

    for run in page {
        let told = scan.told.as_ref().and_then(|t| t.get(&run.id));
        let end = child_end(run_end(&run), told, run.dispatched);
        if end.is_none() && scan.live && !orphan(&run) {
            scan.running += 1;
            if scan
                .prompt_at
                .is_none_or(|p| run.dispatched.unwrap_or(run.created) >= p)
            {
                scan.turn_running += 1;
            }
            scan.going.push(run);
            continue;
        }
        let at = end.map_or_else(|| last_at(&run), |e| e.at);
        if scan.now - at <= RECENT_MS {
            scan.stopped.push(StoppedEntry { run, at, end });
        }
    }

    scan.going.sort_by(|a, b| b.created.cmp(&a.created));
    scan.going.truncate(RUNNING_LIMIT);
    scan.stopped.sort_by(|a, b| b.at.cmp(&a.at));
    scan.stopped.truncate(RECENT_LIMIT);
    scan.reread += SUBAGENT_PAGE;

    let total_ids = scan.ids.as_ref().map_or(0, Vec::len);
    if scan.reread < total_ids {
        return Ok(());
    }

    let mut oldest_going = scan.going.clone();
    oldest_going.sort_by(|a, b| a.created.cmp(&b.created));
    let mut shown: Vec<ShownEntry> = oldest_going
        .into_iter()
        .map(|run| ShownEntry {
            run,
            at: None,
            end: None,
        })
        .collect();
    shown.extend(scan.stopped.iter().cloned().map(|s| ShownEntry {
        run: s.run,
        at: Some(s.at),
        end: s.end,
    }));
    scan.shown = shown;
    scan.state = Some(OpencodeSubagentState {
        tasks: Vec::new(),
        running: scan.running,
        turn_running: scan.turn_running,
        prompt_at: scan.prompt_at,
        unlisted: scan.running.saturating_sub(scan.going.len()),
    });
    scan.finished = !scan.detail;
    Ok(())
}

fn work_step(store: &dyn OpenCodeStore, scan: &mut Scan) -> Result<(), OpenCodeRuntimeError> {
    let start = scan.worked.min(scan.shown.len());
    let end = (start + WORK_STEP).min(scan.shown.len());
    let ids: Vec<String> = scan.shown[start..end]
        .iter()
        .map(|s| s.run.id.clone())
        .collect();
    for id in ids {
        let work = store.child_work(&id)?;
        scan.work.insert(id, work);
    }
    scan.worked += WORK_STEP;
    scan.finished = scan.worked >= scan.shown.len();
    Ok(())
}

fn scan_step(store: &dyn OpenCodeStore, scan: &mut Scan) -> Result<(), OpenCodeRuntimeError> {
    if scan.columns.is_none() {
        let columns = store.session_v2_columns()?;
        if !columns.contains("parent_id") {
            scan.shells = Some(Vec::new());
            scan.state = Some(OpencodeSubagentState::empty());
            scan.finished = true;
            return Ok(());
        }
        scan.columns = Some(columns);
    }
    if scan.shells.is_none() {
        shell_step(store, scan)?;
    }
    if scan.told.is_none() {
        parent_step(store, scan)?;
        if scan.told.is_none() {
            return Ok(());
        }
    }
    let columns = scan.columns.clone().unwrap_or_default();
    if !scan.paged {
        scan_page(store, scan, &columns)?;
    } else if scan.state.is_none() {
        reread_page(store, scan, &columns)?;
    } else {
        work_step(store, scan)?;
    }
    Ok(())
}

fn scan_result(scan: &Scan) -> OpencodeSubagentState {
    let state = scan
        .state
        .clone()
        .unwrap_or_else(OpencodeSubagentState::empty);
    let tasks: Vec<OmoTask> = scan
        .shown
        .iter()
        .map(|entry| {
            let run = &entry.run;
            let work = scan.work.get(&run.id);
            let session_model = run.model.as_deref().and_then(|raw| {
                let obj = parse_json_object(raw);
                label_value(obj.get("id"))
            });
            let title = run
                .title
                .as_deref()
                .and_then(label_from_str)
                .or_else(|| run.agent.as_deref().and_then(label_from_str))
                .unwrap_or_else(|| run.id.clone());
            let status = if let Some(end) = entry.end {
                end.status.into()
            } else if entry.at.is_none() {
                TaskStatus::Running
            } else {
                TaskStatus::Lost
            };
            OmoTask {
                id: run.id.clone(),
                title,
                category: run.agent.as_deref().and_then(label_from_str),
                model: work.and_then(|w| w.model.clone()).or(session_model),
                status,
                started_at: iso(Some(run.created)),
                ended_at: iso(entry.at),
                turns: work.map(|w| w.turns),
                tool_calls: work.map(|w| w.tool_calls),
                tokens: work.and_then(|w| w.tokens),
                detail_kind: Some(DetailKind::OpencodeSubagent),
            }
        })
        .collect();

    let Some(shells) = scan.shells.as_ref() else {
        return OpencodeSubagentState { tasks, ..state };
    };
    if shells.is_empty() && scan.shell_running == 0 {
        return OpencodeSubagentState { tasks, ..state };
    }

    let started = |t: &OmoTask| -> i64 {
        t.started_at
            .as_deref()
            .and_then(parse_iso_timestamp)
            .unwrap_or(0)
    };
    let ended = |t: &OmoTask| -> i64 {
        t.ended_at
            .as_deref()
            .and_then(parse_iso_timestamp)
            .unwrap_or(0)
    };

    let mut running: Vec<OmoTask> = tasks
        .iter()
        .chain(shells.iter())
        .filter(|t| t.status == TaskStatus::Running)
        .cloned()
        .collect();
    running.sort_by_key(&started);
    if running.len() > RUNNING_LIMIT {
        let drain = running.len() - RUNNING_LIMIT;
        running.drain(..drain);
    }

    let mut settled: Vec<OmoTask> = tasks
        .iter()
        .chain(shells.iter())
        .filter(|t| t.status != TaskStatus::Running)
        .cloned()
        .collect();
    settled.sort_by_key(|b| std::cmp::Reverse(ended(b)));
    settled.truncate(RECENT_LIMIT);

    let total_running = state.running + scan.shell_running;
    let unlisted = total_running.saturating_sub(running.len());
    let mut merged = running;
    merged.extend(settled);

    OpencodeSubagentState {
        tasks: merged,
        running: total_running,
        turn_running: state.turn_running,
        prompt_at: state.prompt_at,
        unlisted,
    }
}

/// Reads complete subagent state directly from an open [`OpenCodeStore`] (`readSubagents`).
pub fn read_subagents(
    store: &dyn OpenCodeStore,
    session_id: &str,
    live: bool,
    now: i64,
    service_start: Option<i64>,
    detail: bool,
    parent_ends: bool,
) -> Result<OpencodeSubagentState, OpenCodeRuntimeError> {
    let mut scan = Scan::new(
        session_id.to_string(),
        now,
        live,
        service_start,
        detail,
        ParentLog::default(),
        parent_ends,
    );
    while !scan.finished {
        scan_step(store, &mut scan)?;
    }
    Ok(scan_result(&scan))
}

/// Opens the store at `path` and reads complete subagent state (`opencodeSubagentState`).
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn opencode_subagent_state<O: OpenCodeStoreOpener + ?Sized>(
    opener: &O,
    path: &str,
    session_id: &str,
    live: bool,
    now: i64,
    service_start: Option<i64>,
    detail: bool,
    parent_ends: bool,
) -> Option<OpencodeSubagentState> {
    opener
        .with_store(path, None, &mut |store| {
            read_subagents(
                store,
                session_id,
                live,
                now,
                service_start,
                detail,
                parent_ends,
            )
        })
        .ok()
}

/// Reads subagent state one page/step at a time with retry on transient errors (`pagedState`).
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn paged_state<O: OpenCodeStoreOpener + ?Sized>(
    opener: &O,
    path: &str,
    session_id: &str,
    live: bool,
    now: i64,
    service_start: Option<i64>,
    detail: bool,
    log: Option<ParentLog>,
) -> Option<OpencodeSubagentState> {
    let parent_ends = log.is_some();
    let mut scan = Scan::new(
        session_id.to_string(),
        now,
        live,
        service_start,
        detail,
        log.unwrap_or_default(),
        parent_ends,
    );

    if opener
        .with_store(path, None, &mut |store| scan_step(store, &mut scan))
        .is_err()
    {
        return None;
    }

    let mut failed = 0usize;
    while !scan.finished {
        match opener.with_store(path, Some(0), &mut |store| scan_step(store, &mut scan)) {
            Ok(()) => failed = 0,
            Err(OpenCodeRuntimeError::StoreUnavailable(_)) => return None,
            Err(_) => {
                failed += 1;
                if failed >= STEP_TRIES {
                    return None;
                }
            }
        }
    }

    Some(scan_result(&scan))
}

/// Reads bounded detail for a child subagent session (`opencodeAgentDetail`).
#[must_use]
pub fn opencode_agent_detail<O: OpenCodeStoreOpener + ?Sized>(
    opener: &O,
    path: &str,
    session_id: &str,
    child_id: &str,
) -> OpencodeAgentDetailResult {
    match opener.with_store(path, None, &mut |store| {
        child_detail(store, session_id, child_id)
    }) {
        Ok(res) => res,
        Err(_) => OpencodeAgentDetailResult::Refusal {
            refusal: OpencodeAgentDetailRefusal::Unavailable,
        },
    }
}

/// Reads bounded detail directly from an open [`OpenCodeStore`].
pub fn child_detail(
    store: &dyn OpenCodeStore,
    session_id: &str,
    child_id: &str,
) -> Result<OpencodeAgentDetailResult, OpenCodeRuntimeError> {
    let columns = store.session_v2_columns()?;
    if !columns.contains("parent_id") {
        return Ok(OpencodeAgentDetailResult::Refusal {
            refusal: OpencodeAgentDetailRefusal::NotFound,
        });
    }

    let Some((raw_title, raw_agent)) = store.find_child_meta(child_id, session_id, &columns)?
    else {
        let is_cmd = store.has_background_shell(session_id, child_id)?;
        return Ok(OpencodeAgentDetailResult::Refusal {
            refusal: if is_cmd {
                OpencodeAgentDetailRefusal::Command
            } else {
                OpencodeAgentDetailRefusal::NotFound
            },
        });
    };

    let mut incomplete = false;
    let end = store.session_view_end(child_id)?.unwrap_or(i64::MAX);

    fn keep_taken(
        row: Option<TakenRow>,
        incomplete: &mut bool,
    ) -> Option<(i64, Option<i64>, String, usize)> {
        let row = row?;
        match (row.shown, row.bytes) {
            (Some(shown), Some(bytes)) => Some((row.time_created, row.created, shown, bytes)),
            _ => {
                *incomplete = true;
                None
            }
        }
    }

    let prompt_seq = store.latest_user_seq_before(child_id, end)?;
    let dispatch = match prompt_seq {
        Some(seq) => keep_taken(
            store.take_user_prompt_text(child_id, seq, DETAIL_ROW_BYTES, DETAIL_RECORD_BYTES)?,
            &mut incomplete,
        ),
        None => None,
    };

    let prompt = dispatch
        .as_ref()
        .filter(|(_, _, shown, _)| !js_trim(shown).is_empty())
        .map(|(_, _, shown, _)| shown.clone());

    let steps = store.assistant_seqs_between(
        child_id,
        prompt_seq.unwrap_or(-1),
        end,
        DETAIL_LIMITS.max_events + 1,
    )?;
    let mut truncated = steps.len() > DETAIL_LIMITS.max_events;
    let dispatch_bytes = dispatch.as_ref().map_or(0, |(_, _, _, b)| *b);
    let mut left = DETAIL_LIMITS.max_read_bytes.saturating_sub(dispatch_bytes);

    let mut taken: Vec<Vec<DetailEvent>> = Vec::new();
    for &seq in steps.iter().take(DETAIL_LIMITS.max_events) {
        let Some((time_created, created, shown, bytes)) = keep_taken(
            store.take_assistant_step_parts(
                child_id,
                seq,
                DETAIL_ROW_BYTES,
                DETAIL_RECORD_BYTES,
            )?,
            &mut incomplete,
        ) else {
            continue;
        };
        if bytes > left {
            truncated = true;
            break;
        }
        left -= bytes;
        let at = iso(Some(created.filter(|&c| c > 0).unwrap_or(time_created)));
        let Ok(parts_val) = serde_json::from_str::<Value>(&shown) else {
            incomplete = true;
            continue;
        };
        let mut step_events = Vec::new();
        if let Some(arr) = parts_val.as_array() {
            for value in arr {
                let Some(part) = value.as_object() else {
                    continue;
                };
                match part.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str)
                            && !js_trim(text).is_empty()
                        {
                            step_events.push(DetailEvent {
                                kind: DetailEventKind::Text,
                                text: text.to_string(),
                                at: at.clone(),
                            });
                        }
                    }
                    Some("tool") => {
                        if let Some(name) = part.get("name").and_then(Value::as_str) {
                            let trimmed_name = js_trim(name);
                            if !trimmed_name.is_empty() {
                                let input_json = match part.get("input") {
                                    None | Some(Value::Null) => "{}".to_string(),
                                    Some(v) => serde_json::to_string(v)
                                        .unwrap_or_else(|_| "{}".to_string()),
                                };
                                step_events.push(DetailEvent {
                                    kind: DetailEventKind::Tool,
                                    text: format!("{trimmed_name} {input_json}"),
                                    at: at.clone(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        taken.push(step_events);
    }

    taken.reverse();
    let flat_events: Vec<DetailEvent> = taken.into_iter().flatten().collect();
    let fitted = fit_detail(prompt, flat_events, truncated);

    Ok(OpencodeAgentDetailResult::Detail {
        detail: BackgroundAgentDetailData {
            agent_id: child_id.to_string(),
            session_id: session_id.to_string(),
            title: raw_title.as_deref().and_then(label_from_str),
            agent: raw_agent.as_deref().and_then(label_from_str),
            prompt: fitted.prompt,
            events: fitted.events,
            truncated: fitted.truncated,
            incomplete,
            limits: DETAIL_LIMITS,
        },
    })
}

/// Active session binding returned by [`OpencodeSubagentStatus::session_of`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSessionBinding {
    pub path: String,
    pub session: String,
    pub live: bool,
}

/// Result returned by [`OpencodeSubagentStatus::tasks_of`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TasksOfResult {
    pub tasks: Vec<OmoTask>,
    pub unlisted: usize,
    pub read: PaneSessionBinding,
}

/// Callback invoked when a tracked pane resets (`pane_id`, `parent_ends`).
pub type OnResetCallback = Box<dyn Fn(&str, bool) + Send + Sync>;

/// Callback invoked when subagent counts or idle state change for a pane.
pub type OnChangeCallback = Box<dyn Fn(&str, usize, usize, Option<i64>, bool) + Send + Sync>;

/// Callback dependencies for [`OpencodeSubagentStatus`].
pub struct OpencodeSubagentDeps<O: OpenCodeStoreOpener> {
    pub opener: O,
    pub store: Box<dyn Fn() -> Option<String> + Send + Sync>,
    pub parent_ends: Box<dyn Fn() -> bool + Send + Sync>,
    pub service_start: Box<dyn Fn() -> Option<i64> + Send + Sync>,
    pub on_reset: Option<OnResetCallback>,
    pub on_change: OnChangeCallback,
    pub now: Box<dyn Fn() -> i64 + Send + Sync>,
    pub poll_ms: u64,
}

#[derive(Debug, Clone)]
struct TrackedPane {
    session: String,
    live: bool,
    running: usize,
    turn_running: usize,
    prompt_at: Option<i64>,
    reset: bool,
    log: ParentLog,
    parent_ends: Option<bool>,
}

#[derive(Debug)]
struct PendingReadBatch {
    path: String,
    scans: IndexMap<String, (u64, Scan)>,
    failed: usize,
}

/// Stateful tracker for OpenCode pane subagent counts (`OpencodeSubagentStatus`).
pub struct OpencodeSubagentStatus<O: OpenCodeStoreOpener> {
    deps: OpencodeSubagentDeps<O>,
    panes: IndexMap<String, TrackedPane>,
    agents: HashMap<String, Option<String>>,
    reads: u64,
    last_read: HashMap<String, u64>,
    reading: HashMap<String, (u64, String)>,
    next_token: u64,
    pending: Vec<PendingReadBatch>,
    running_timer: bool,
    stopped: bool,
}

impl<O: OpenCodeStoreOpener> OpencodeSubagentStatus<O> {
    /// Creates a new tracker with the given dependencies.
    #[must_use]
    pub fn new(deps: OpencodeSubagentDeps<O>) -> Self {
        Self {
            deps,
            panes: IndexMap::new(),
            agents: HashMap::new(),
            reads: 0,
            last_read: HashMap::new(),
            reading: HashMap::new(),
            next_token: 0,
            pending: Vec::new(),
            running_timer: false,
            stopped: false,
        }
    }

    /// Marks the tracker as started.
    pub fn start(&mut self) {
        self.stopped = false;
        self.running_timer = true;
    }

    /// Stops the tracker and prevents further polling/callbacks.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.running_timer = false;
    }

    /// Returns whether the tracker is stopped.
    #[must_use]
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Returns whether the tracker timer flag is active.
    #[must_use]
    pub const fn is_started(&self) -> bool {
        self.running_timer && !self.stopped
    }

    /// Returns the last known running subagent count for `pane_id`.
    #[must_use]
    pub fn count_of(&self, pane_id: &str) -> usize {
        self.panes.get(pane_id).map_or(0, |t| t.running)
    }

    /// Returns the current store path and session binding for `pane_id`.
    #[must_use]
    pub fn session_of(&self, pane_id: &str) -> Option<PaneSessionBinding> {
        let tracked = self.panes.get(pane_id)?;
        let path = (self.deps.store)()?;
        Some(PaneSessionBinding {
            path,
            session: tracked.session.clone(),
            live: tracked.live,
        })
    }

    /// Reads the full task list for `pane_id`, retrying up to 3 times if the pane's session
    /// binding or `parent_ends` setting changes during the read (`tasksOf`).
    #[must_use]
    pub fn tasks_of(&self, pane_id: &str) -> Option<TasksOfResult> {
        for _ in 0..3 {
            let known = self.session_of(pane_id)?;
            let parent_ends = (self.deps.parent_ends)();
            let log = if parent_ends {
                Some(
                    self.panes
                        .get(pane_id)
                        .map(|t| t.log.clone())
                        .unwrap_or_default(),
                )
            } else {
                None
            };
            let state = paged_state(
                &self.deps.opener,
                &known.path,
                &known.session,
                known.live,
                (self.deps.now)(),
                (self.deps.service_start)(),
                true,
                log,
            );
            let current = self.session_of(pane_id);
            let same_binding = current.as_ref().is_some_and(|c| {
                c.path == known.path && c.session == known.session && c.live == known.live
            });
            if same_binding && parent_ends == (self.deps.parent_ends)() {
                return state.map(|s| TasksOfResult {
                    tasks: s.tasks,
                    unlisted: s.unlisted,
                    read: known,
                });
            }
        }
        None
    }

    /// Allocates a monotonically increasing read token (`beginRead`).
    pub fn begin_read(&mut self) -> u64 {
        self.reads += 1;
        self.reads
    }

    fn is_newer(&self, pane_id: &str, read: u64) -> bool {
        self.last_read.get(pane_id).copied().unwrap_or(0) > read
    }

    /// Reconciles the tracked panes against `panes` and initiates a poll for any moved panes
    /// (`refresh`). Returns `true` if background paged reads remain pending (call
    /// [`Self::finish_pending_reads`] to complete them).
    pub fn refresh(&mut self, panes: &[OpenCodePane], read: Option<u64>) -> bool {
        if self.stopped {
            return false;
        }
        let read_id = read.unwrap_or_else(|| self.begin_read());
        let ids: HashSet<&str> = panes.iter().map(|p| p.pane_id.as_str()).collect();
        let existing_keys: Vec<String> = self.last_read.keys().cloned().collect();
        for pane_id in existing_keys {
            if ids.contains(pane_id.as_str()) || self.is_newer(&pane_id, read_id) {
                continue;
            }
            self.panes.shift_remove(&pane_id);
            self.agents.remove(&pane_id);
            self.last_read.remove(&pane_id);
        }
        let mut moved = HashSet::new();
        for pane in panes {
            if self.ensure(pane, Some(read_id)) {
                moved.insert(pane.pane_id.clone());
            }
        }
        if moved.is_empty() {
            false
        } else {
            self.poll(Some(&moved))
        }
    }

    /// Updates tracking state for a single pane (`ensure`).
    pub fn ensure(&mut self, pane: &OpenCodePane, read: Option<u64>) -> bool {
        let read_id = read.unwrap_or_else(|| self.begin_read());
        if self.is_newer(&pane.pane_id, read_id) {
            return false;
        }
        self.last_read.insert(pane.pane_id.clone(), read_id);
        let before = self.agents.get(&pane.pane_id).cloned().flatten();
        self.agents.insert(pane.pane_id.clone(), pane.agent.clone());

        let session = if pane.agent.as_deref() == Some("opencode") {
            opencode_session_id(pane)
        } else {
            None
        };

        let Some(session) = session else {
            if let Some(tracked) = self.panes.get_mut(&pane.pane_id) {
                if !tracked.live {
                    return false;
                }
                tracked.live = false;
                return true;
            }
            return false;
        };

        if let Some(tracked) = self.panes.get_mut(&pane.pane_id)
            && tracked.session == session
        {
            if tracked.live {
                return false;
            }
            tracked.live = true;
            if let Some(cb) = &self.deps.on_reset {
                cb(&pane.pane_id, false);
            }
            return true;
        }

        let prev = self.panes.get(&pane.pane_id).cloned();
        if prev.is_some() {
            if let Some(cb) = &self.deps.on_reset {
                cb(&pane.pane_id, false);
            }
        } else if before.as_deref().is_some_and(|a| a != "opencode")
            && let Some(cb) = &self.deps.on_reset
        {
            cb(&pane.pane_id, true);
        }

        self.panes.insert(
            pane.pane_id.clone(),
            TrackedPane {
                session,
                live: true,
                running: prev.as_ref().map_or(0, |p| p.running),
                turn_running: prev.as_ref().map_or(0, |p| p.turn_running),
                prompt_at: prev.as_ref().and_then(|p| p.prompt_at),
                reset: prev.is_some(),
                log: ParentLog::default(),
                parent_ends: prev.as_ref().and_then(|p| p.parent_ends),
            },
        );
        true
    }

    /// Runs the synchronous first 2 steps of polling (`poll`). If any pane needs additional
    /// paged reads, queues them in `pending` and returns `true`.
    pub fn poll(&mut self, only: Option<&HashSet<String>>) -> bool {
        if self.stopped {
            return false;
        }
        let path = (self.deps.store)();
        let wanted = |pane_id: &str| only.is_none_or(|set| set.contains(pane_id));
        let mut states: HashMap<String, OpencodeSubagentState> = HashMap::new();
        let mut scans: IndexMap<String, Scan> = IndexMap::new();

        let live: Vec<(String, TrackedPane)> = self
            .panes
            .iter()
            .filter(|(pane_id, tracked)| {
                wanted(pane_id)
                    && tracked.live
                    && self
                        .reading
                        .get(*pane_id)
                        .is_none_or(|(_, s)| s != &tracked.session)
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let service_start = if path.is_some() && !live.is_empty() {
            (self.deps.service_start)()
        } else {
            None
        };
        let parent_ends = (self.deps.parent_ends)();
        let mut updated_logs: HashMap<String, ParentLog> = HashMap::new();

        if let Some(store_path) = path.as_deref()
            && !live.is_empty()
        {
            let now_fn = &self.deps.now;
            let _ = self
                .deps
                .opener
                .with_store(store_path, Some(0), &mut |store| {
                    for (pane_id, tracked) in &live {
                        let mut scan = Scan::new(
                            tracked.session.clone(),
                            (now_fn)(),
                            true,
                            service_start,
                            false,
                            tracked.log.clone(),
                            parent_ends,
                        );
                        for _ in 0..2 {
                            if scan.finished {
                                break;
                            }
                            scan_step(store, &mut scan)?;
                        }
                        if scan.finished {
                            updated_logs.insert(pane_id.clone(), scan.log.clone());
                            states.insert(pane_id.clone(), scan_result(&scan));
                            continue;
                        }
                        let need_own = scan.told.is_none();
                        scans.insert(pane_id.clone(), scan);
                        if !need_own {
                            continue;
                        }
                        let mut own = Scan::new(
                            tracked.session.clone(),
                            (now_fn)(),
                            true,
                            service_start,
                            false,
                            ParentLog::default(),
                            false,
                        );
                        for _ in 0..2 {
                            if own.finished {
                                break;
                            }
                            scan_step(store, &mut own)?;
                        }
                        if own.finished {
                            let state = scan_result(&own);
                            if state.running >= tracked.running
                                && state.turn_running >= tracked.turn_running
                            {
                                states.insert(pane_id.clone(), state);
                            }
                        }
                    }
                    Ok(())
                });
        }

        for (pane_id, log) in updated_logs {
            if let Some(tracked) = self.panes.get_mut(&pane_id) {
                tracked.log = log;
            }
        }

        let pane_ids: Vec<String> = self.panes.keys().cloned().collect();
        for pane_id in pane_ids {
            if !wanted(&pane_id) {
                continue;
            }
            let is_live = self.panes.get(&pane_id).is_some_and(|t| t.live);
            let state = if is_live {
                states.remove(&pane_id)
            } else {
                Some(OpencodeSubagentState::empty())
            };
            if let Some(st) = state {
                self.tell(&pane_id, &st, parent_ends);
            }
        }

        let Some(store_path) = path else {
            return false;
        };
        if scans.is_empty() {
            return false;
        }

        let mut batch_scans = IndexMap::new();
        for (pane_id, scan) in scans {
            self.next_token += 1;
            let tok = self.next_token;
            self.reading
                .insert(pane_id.clone(), (tok, scan.session_id.clone()));
            batch_scans.insert(pane_id, (tok, scan));
        }
        self.pending.push(PendingReadBatch {
            path: store_path,
            scans: batch_scans,
            failed: 0,
        });
        true
    }

    /// Convenience helper that polls and drains all pending paged reads to completion.
    pub fn poll_all(&mut self, only: Option<&HashSet<String>>) {
        self.poll(only);
        self.finish_pending_reads();
    }

    /// Returns whether any multi-page background reads are currently in flight.
    #[must_use]
    pub fn has_pending_reads(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Advances all pending paged read batches by one turn (`nextTurn` in TS `readOn`).
    pub fn step_pending_reads(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let batches = std::mem::take(&mut self.pending);
        let mut remaining = Vec::new();

        for mut batch in batches {
            if self.stopped {
                self.release_batch_tokens(&batch);
                continue;
            }
            let any_unfinished = batch.scans.values().any(|(_, s)| !s.finished);
            if any_unfinished {
                let res = self
                    .deps
                    .opener
                    .with_store(&batch.path, Some(0), &mut |store| {
                        for (_, scan) in batch.scans.values_mut() {
                            if !scan.finished {
                                scan_step(store, scan)?;
                            }
                        }
                        Ok(())
                    });
                match res {
                    Ok(()) => batch.failed = 0,
                    Err(OpenCodeRuntimeError::StoreUnavailable(_)) => {
                        self.release_batch_tokens(&batch);
                        continue;
                    }
                    Err(_) => {
                        batch.failed += 1;
                        if batch.failed >= STEP_TRIES {
                            self.release_batch_tokens(&batch);
                            continue;
                        }
                    }
                }
            }

            if batch.scans.values().any(|(_, s)| !s.finished) {
                remaining.push(batch);
                continue;
            }

            let cur_parent_ends = (self.deps.parent_ends)();
            for (pane_id, (_, scan)) in &batch.scans {
                let matches = self.panes.get(pane_id).is_some_and(|t| {
                    t.live && t.session == scan.session_id && scan.parent_ends == cur_parent_ends
                });
                if matches {
                    if let Some(tracked) = self.panes.get_mut(pane_id) {
                        tracked.log = scan.log.clone();
                    }
                    let result = scan_result(scan);
                    self.tell(pane_id, &result, scan.parent_ends);
                }
            }
            self.release_batch_tokens(&batch);
        }

        self.pending = remaining;
    }

    /// Finishes all pending paged read batches to completion.
    pub fn finish_pending_reads(&mut self) {
        while !self.pending.is_empty() && !self.stopped {
            self.step_pending_reads();
        }
        if self.stopped {
            let batches = std::mem::take(&mut self.pending);
            for batch in batches {
                self.release_batch_tokens(&batch);
            }
        }
    }

    fn release_batch_tokens(&mut self, batch: &PendingReadBatch) {
        for (pane_id, (tok, _)) in &batch.scans {
            if self.reading.get(pane_id).is_some_and(|(t, _)| t == tok) {
                self.reading.remove(pane_id);
            }
        }
    }

    fn tell(&mut self, pane_id: &str, state: &OpencodeSubagentState, parent_ends: bool) {
        let Some(tracked) = self.panes.get_mut(pane_id) else {
            return;
        };
        let toggled = tracked.parent_ends.is_some_and(|prev| prev != parent_ends);
        tracked.parent_ends = Some(parent_ends);
        if !tracked.reset
            && state.running == tracked.running
            && state.turn_running == tracked.turn_running
            && state.prompt_at == tracked.prompt_at
        {
            return;
        }
        tracked.reset = false;
        tracked.running = state.running;
        tracked.turn_running = state.turn_running;
        tracked.prompt_at = state.prompt_at;
        (self.deps.on_change)(
            pane_id,
            state.running,
            state.turn_running,
            state.prompt_at,
            toggled,
        );
    }
}

// ---------------------------------------------------------------------------
// Reference in-memory OpenCodeStore & OpenCodeStoreOpener (for tests & diff)
// ---------------------------------------------------------------------------

/// Row in the in-memory `session_v2` table.
#[derive(Debug, Clone)]
pub struct InMemorySessionRow {
    pub rowid: i64,
    pub id: String,
    pub parent_id: Option<String>,
    pub title: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub revert: Option<String>,
    pub time_created: i64,
    pub time_updated: i64,
    pub time_archived: Option<i64>,
}

/// Row in the in-memory `session_message` table.
#[derive(Debug, Clone)]
pub struct InMemoryMessageRow {
    pub id: String,
    pub session_id: String,
    pub msg_type: String,
    pub seq: i64,
    pub time_created: i64,
    pub time_updated: i64,
    pub data: String,
}

/// Complete in-memory OpenCode store implementing [`OpenCodeStore`] with exact SQLite semantics.
#[derive(Debug, Clone)]
pub struct InMemoryOpenCodeStore {
    pub columns: HashSet<String>,
    pub sessions: Vec<InMemorySessionRow>,
    pub messages: Vec<InMemoryMessageRow>,
    next_rowid: i64,
    /// Optional counter of materialized running shell rows (for bounded-read verification).
    pub running_shell_rows_read: Arc<Mutex<usize>>,
    /// Optional fault injector: fails on the Nth `load_kept_run` call with `StoreBusy`.
    pub fail_load_kept_run_once_at: Arc<Mutex<Option<usize>>>,
    load_kept_run_calls: Arc<Mutex<usize>>,
}

impl Default for InMemoryOpenCodeStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryOpenCodeStore {
    /// Creates an empty OpenCode 2.x store with the standard `session_v2` columns.
    #[must_use]
    pub fn new() -> Self {
        let columns: HashSet<String> = [
            "id",
            "project_id",
            "parent_id",
            "slug",
            "directory",
            "title",
            "version",
            "revert",
            "agent",
            "model",
            "time_created",
            "time_updated",
            "time_archived",
        ]
        .into_iter()
        .map(ToString::to_string)
        .collect();
        Self {
            columns,
            sessions: Vec::new(),
            messages: Vec::new(),
            next_rowid: 0,
            running_shell_rows_read: Arc::new(Mutex::new(0)),
            fail_load_kept_run_once_at: Arc::new(Mutex::new(None)),
            load_kept_run_calls: Arc::new(Mutex::new(0)),
        }
    }

    /// Creates a legacy v1 store without `parent_id` column.
    #[must_use]
    pub fn legacy_v1() -> Self {
        let mut s = Self::new();
        s.columns.clear();
        s
    }

    /// Inserts a `session_v2` row and returns its assigned `rowid`.
    pub fn insert_session(&mut self, mut row: InMemorySessionRow) -> i64 {
        self.next_rowid += 1;
        row.rowid = self.next_rowid;
        self.sessions.push(row);
        self.next_rowid
    }

    /// Inserts a `session_message` row.
    pub fn insert_message(&mut self, row: InMemoryMessageRow) {
        self.messages.push(row);
    }

    /// Sets `revert` JSON on a session.
    pub fn set_revert(&mut self, session_id: &str, revert: Option<String>) {
        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == session_id) {
            s.revert = revert;
        }
    }

    /// Updates a message's `data` and `time_updated` by ID.
    pub fn update_message_data(&mut self, id: &str, data: String, time_updated: i64) {
        if let Some(m) = self.messages.iter_mut().find(|m| m.id == id) {
            m.data = data;
            m.time_updated = time_updated;
        }
    }

    /// Deletes a message by ID.
    pub fn delete_message(&mut self, id: &str) {
        self.messages.retain(|m| m.id != id);
    }

    fn newest_run_message(&self, session_id: &str) -> Option<&InMemoryMessageRow> {
        self.messages
            .iter()
            .filter(|m| m.session_id == session_id && RUN_ROW_TYPES.contains(&m.msg_type.as_str()))
            .max_by_key(|m| m.seq)
    }

    fn extract_parent_row(m: &InMemoryMessageRow) -> ParentRow {
        let parsed = serde_json::from_str::<Value>(&m.data).ok();
        let obj = parsed.as_ref().and_then(Value::as_object);
        let mut calls = Vec::new();
        if m.msg_type == "assistant"
            && let Some(content) = obj.and_then(|o| o.get("content")).and_then(Value::as_array)
        {
            for c in content {
                let Some(co) = c.as_object() else {
                    continue;
                };
                if co.get("type").and_then(Value::as_str) == Some("tool")
                    && co.get("name").and_then(Value::as_str) == Some("subagent")
                {
                    let state = co.get("state").and_then(Value::as_object);
                    let meta = state
                        .and_then(|s| s.get("metadata"))
                        .and_then(Value::as_object);
                    let err = state
                        .and_then(|s| s.get("error"))
                        .and_then(Value::as_object);
                    let message = err
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .map(|s| slice_utf16(s, 40));
                    let at = co
                        .get("time")
                        .and_then(Value::as_object)
                        .and_then(|t| stamp_value(t.get("completed")));
                    calls.push(ParentSubagentCall {
                        status: state
                            .and_then(|s| s.get("status"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        child: meta
                            .and_then(|md| md.get("sessionID"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        answer: meta
                            .and_then(|md| md.get("status"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        error: err
                            .and_then(|e| e.get("type"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        message,
                        at,
                    });
                }
            }
        }
        let (notified, state, at) = if m.msg_type == "synthetic" {
            let meta = obj
                .and_then(|o| o.get("metadata"))
                .and_then(Value::as_object);
            let notified = if meta.and_then(|md| md.get("source")).and_then(Value::as_str)
                == Some("subagent")
            {
                meta.and_then(|md| md.get("childID"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            } else {
                None
            };
            let state = meta
                .and_then(|md| md.get("state"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let at = obj
                .and_then(|o| o.get("time"))
                .and_then(Value::as_object)
                .and_then(|t| stamp_value(t.get("created")));
            (notified, state, at)
        } else {
            (None, None, None)
        };

        ParentRow {
            id: m.id.clone(),
            seq: m.seq,
            msg_type: m.msg_type.clone(),
            created: m.time_created,
            updated: m.time_updated,
            calls,
            notified,
            state,
            at,
        }
    }

    fn names_subagent(m: &InMemoryMessageRow) -> bool {
        (m.msg_type == "assistant" && m.data.contains("\"name\":\"subagent\""))
            || (m.msg_type == "synthetic" && m.data.contains("\"source\":\"subagent\""))
    }
}

impl OpenCodeStore for InMemoryOpenCodeStore {
    fn session_v2_columns(&self) -> Result<HashSet<String>, OpenCodeRuntimeError> {
        Ok(self.columns.clone())
    }

    fn session_revert(&self, session_id: &str) -> Result<Option<String>, OpenCodeRuntimeError> {
        Ok(self
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .and_then(|s| s.revert.clone()))
    }

    fn message_seq_by_id(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<i64>, OpenCodeRuntimeError> {
        Ok(self
            .messages
            .iter()
            .find(|m| m.session_id == session_id && m.id == message_id)
            .map(|m| m.seq))
    }

    fn parent_head(
        &self,
        session_id: &str,
        log_after: i64,
        log_since: i64,
        end_seq: i64,
    ) -> Result<ParentHead, OpenCodeRuntimeError> {
        let mut newest: Option<i64> = None;
        let mut since: Option<i64> = None;
        let mut idle: Option<i64> = None;
        let mut changed = Vec::new();

        for m in self.messages.iter().filter(|m| m.session_id == session_id) {
            since = Some(since.map_or(m.time_updated, |s| s.max(m.time_updated)));
            if m.seq < end_seq {
                newest = Some(newest.map_or(m.seq, |n| n.max(m.seq)));
                if m.msg_type == "idle" {
                    idle = Some(idle.map_or(m.seq, |i| i.max(m.seq)));
                }
            }
            if m.seq <= log_after && m.time_updated >= log_since {
                changed.push(m.id.clone());
            }
        }

        Ok(ParentHead {
            newest,
            since,
            idle,
            changed,
        })
    }

    fn count_messages_up_to(
        &self,
        session_id: &str,
        max_seq: i64,
    ) -> Result<usize, OpenCodeRuntimeError> {
        Ok(self
            .messages
            .iter()
            .filter(|m| m.session_id == session_id && m.seq <= max_seq)
            .count())
    }

    fn count_kept_messages(
        &self,
        session_id: &str,
        ids: &[String],
    ) -> Result<usize, OpenCodeRuntimeError> {
        let set: HashSet<&str> = ids.iter().map(String::as_str).collect();
        Ok(self
            .messages
            .iter()
            .filter(|m| m.session_id == session_id && set.contains(m.id.as_str()))
            .count())
    }

    fn rewritten_message_ids(
        &self,
        session_id: &str,
        stamps: &[(String, i64)],
    ) -> Result<Vec<String>, OpenCodeRuntimeError> {
        let mut out = Vec::new();
        for (id, expected_updated) in stamps {
            if let Some(m) = self
                .messages
                .iter()
                .find(|m| m.session_id == session_id && m.id == *id)
                && m.time_updated != *expected_updated
            {
                out.push(m.id.clone());
            }
        }
        Ok(out)
    }

    fn reread_parent_rows(
        &self,
        session_id: &str,
        reread_ids: &[String],
        kept_ids: &[String],
    ) -> Result<Vec<ParentRow>, OpenCodeRuntimeError> {
        let reread_set: HashSet<&str> = reread_ids.iter().map(String::as_str).collect();
        let kept_set: HashSet<&str> = kept_ids.iter().map(String::as_str).collect();
        let mut rows: Vec<&InMemoryMessageRow> = self
            .messages
            .iter()
            .filter(|m| {
                m.session_id == session_id
                    && reread_set.contains(m.id.as_str())
                    && (Self::names_subagent(m) || kept_set.contains(m.id.as_str()))
            })
            .collect();
        rows.sort_by_key(|m| m.seq);
        Ok(rows.into_iter().map(Self::extract_parent_row).collect())
    }

    fn next_parent_page_upto(
        &self,
        session_id: &str,
        after_seq: i64,
        end_seq: i64,
        limit: usize,
    ) -> Result<Option<i64>, OpenCodeRuntimeError> {
        let mut seqs: Vec<i64> = self
            .messages
            .iter()
            .filter(|m| m.session_id == session_id && m.seq > after_seq && m.seq < end_seq)
            .map(|m| m.seq)
            .collect();
        seqs.sort_unstable();
        Ok(seqs.into_iter().take(limit).next_back())
    }

    fn parent_rows_in_range(
        &self,
        session_id: &str,
        after_seq: i64,
        upto_seq: i64,
    ) -> Result<Vec<ParentRow>, OpenCodeRuntimeError> {
        let mut rows: Vec<&InMemoryMessageRow> = self
            .messages
            .iter()
            .filter(|m| {
                m.session_id == session_id
                    && m.seq > after_seq
                    && m.seq <= upto_seq
                    && Self::names_subagent(m)
            })
            .collect();
        rows.sort_by_key(|m| m.seq);
        Ok(rows.into_iter().map(Self::extract_parent_row).collect())
    }

    fn query_shells(
        &self,
        session_id: &str,
        live: bool,
        service_start: Option<i64>,
        start_slack_ms: i64,
        recent_cutoff: i64,
        running_limit: usize,
        recent_limit: usize,
    ) -> Result<ShellQueryResult, OpenCodeRuntimeError> {
        let mut running_rows = Vec::new();
        let mut other_rows = Vec::new();

        for m in self
            .messages
            .iter()
            .filter(|m| m.session_id == session_id && m.msg_type == "shell")
        {
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&m.data) else {
                continue;
            };
            let is_bg = obj
                .get("metadata")
                .and_then(Value::as_object)
                .and_then(|md| md.get("background"))
                .and_then(Value::as_bool)
                == Some(true);
            if !is_bg {
                continue;
            }
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let is_running = status.as_deref() == Some("running")
                && live
                && service_start.is_none_or(|s| m.time_updated >= s - start_slack_ms);
            let row = ShellRow {
                id: m.id.clone(),
                shell: obj
                    .get("shellID")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                command: obj
                    .get("command")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                status,
                exit: obj.get("exit").and_then(Value::as_i64),
                started: stamp_value(
                    obj.get("time")
                        .and_then(Value::as_object)
                        .and_then(|t| t.get("created")),
                ),
                created: m.time_created,
                updated: m.time_updated,
            };
            if is_running {
                running_rows.push(row);
            } else if m.time_updated >= recent_cutoff {
                other_rows.push(row);
            }
        }

        let running_count = running_rows.len();
        running_rows.sort_by(|a, b| {
            let ka = a.started.unwrap_or(a.created);
            let kb = b.started.unwrap_or(b.created);
            kb.cmp(&ka)
        });
        running_rows.truncate(running_limit);

        if let Ok(mut guard) = self.running_shell_rows_read.lock() {
            *guard += running_rows.len();
        }

        other_rows.sort_by(|a, b| b.updated.cmp(&a.updated));
        other_rows.truncate(recent_limit);

        running_rows.extend(other_rows);
        Ok(ShellQueryResult {
            running_count,
            rows: running_rows,
        })
    }

    fn scan_child_page(
        &self,
        parent_id: &str,
        after_rowid: i64,
        limit: usize,
        has_time_archived: bool,
    ) -> Result<Vec<ScanPageRow>, OpenCodeRuntimeError> {
        let mut children: Vec<&InMemorySessionRow> = self
            .sessions
            .iter()
            .filter(|s| s.parent_id.as_deref() == Some(parent_id) && s.rowid > after_rowid)
            .collect();
        children.sort_by_key(|s| s.rowid);
        children.truncate(limit);

        let mut out = Vec::with_capacity(children.len());
        for s in children {
            let newest = self.newest_run_message(&s.id);
            let (msg_type, ended, ended_at) = match newest {
                None => (None, false, None),
                Some(m) => {
                    let parsed = serde_json::from_str::<Value>(&m.data).ok();
                    let obj = parsed.as_ref().and_then(Value::as_object);
                    let ended = if m.msg_type == "idle" {
                        true
                    } else if m.msg_type == "assistant" {
                        if let Some(o) = obj {
                            let completed = stamp_value(
                                o.get("time")
                                    .and_then(Value::as_object)
                                    .and_then(|t| t.get("completed")),
                            );
                            let has_err = o.get("error").is_some_and(|v| !v.is_null());
                            let non_tool_finish = o
                                .get("finish")
                                .and_then(Value::as_str)
                                .is_some_and(|f| f != "tool-calls");
                            completed.is_some() && (has_err || non_tool_finish)
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    let ended_at = if m.msg_type == "idle" {
                        obj.and_then(|o| {
                            stamp_value(
                                o.get("time")
                                    .and_then(Value::as_object)
                                    .and_then(|t| t.get("created")),
                            )
                        })
                        .or(Some(m.time_created))
                    } else if m.msg_type == "assistant" {
                        obj.and_then(|o| {
                            stamp_value(
                                o.get("time")
                                    .and_then(Value::as_object)
                                    .and_then(|t| t.get("completed")),
                            )
                        })
                    } else {
                        None
                    };
                    (Some(m.msg_type.clone()), ended, ended_at)
                }
            };
            out.push(ScanPageRow {
                rid: s.rowid,
                id: s.id.clone(),
                msg_type,
                ended,
                ended_at,
                archived: has_time_archived && s.time_archived.is_some(),
            });
        }
        Ok(out)
    }

    fn latest_dispatched_at(&self, session_id: &str) -> Result<Option<i64>, OpenCodeRuntimeError> {
        Ok(self
            .messages
            .iter()
            .filter(|m| {
                m.session_id == session_id && matches!(m.msg_type.as_str(), "user" | "synthetic")
            })
            .max_by_key(|m| m.seq)
            .map(|m| m.time_created))
    }

    fn latest_user_prompt(
        &self,
        session_id: &str,
    ) -> Result<Option<(String, i64)>, OpenCodeRuntimeError> {
        Ok(self
            .messages
            .iter()
            .filter(|m| m.session_id == session_id && m.msg_type == "user")
            .max_by_key(|m| m.seq)
            .map(|m| (m.data.clone(), m.time_created)))
    }

    fn load_kept_run(
        &self,
        session_id: &str,
        columns: &HashSet<String>,
    ) -> Result<Option<KeptRun>, OpenCodeRuntimeError> {
        if let (Ok(mut calls), Ok(mut fail_at)) = (
            self.load_kept_run_calls.lock(),
            self.fail_load_kept_run_once_at.lock(),
        ) {
            *calls += 1;
            if *fail_at == Some(*calls) {
                *fail_at = None;
                return Err(OpenCodeRuntimeError::StoreBusy(
                    "database is locked".to_string(),
                ));
            }
        }

        let Some(s) = self.sessions.iter().find(|s| s.id == session_id) else {
            return Ok(None);
        };
        let Some(m) = self.newest_run_message(session_id) else {
            return Ok(None);
        };
        let parsed = serde_json::from_str::<Value>(&m.data).ok();
        let obj = parsed.as_ref().and_then(Value::as_object);
        let error = obj.and_then(|o| o.get("error")).map(|v| match v {
            Value::Null => "null".to_string(),
            Value::Bool(_) => "true".to_string(),
            Value::Number(_) => "integer".to_string(),
            Value::String(_) => "text".to_string(),
            Value::Array(_) => "array".to_string(),
            Value::Object(_) => "object".to_string(),
        });

        Ok(Some(KeptRun {
            id: s.id.clone(),
            created: s.time_created,
            msg_type: m.msg_type.clone(),
            at: m.time_created,
            outcome: obj
                .and_then(|o| o.get("outcome"))
                .and_then(Value::as_str)
                .map(ToString::to_string),
            created_at: obj.and_then(|o| {
                stamp_value(
                    o.get("time")
                        .and_then(Value::as_object)
                        .and_then(|t| t.get("created")),
                )
            }),
            completed: obj.and_then(|o| {
                stamp_value(
                    o.get("time")
                        .and_then(Value::as_object)
                        .and_then(|t| t.get("completed")),
                )
            }),
            finish: obj
                .and_then(|o| o.get("finish"))
                .and_then(Value::as_str)
                .map(ToString::to_string),
            error,
            error_type: obj
                .and_then(|o| o.get("error"))
                .and_then(Value::as_object)
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str)
                .map(ToString::to_string),
            dispatched: self.latest_dispatched_at(session_id)?,
            title: columns.contains("title").then(|| s.title.clone()).flatten(),
            agent: columns.contains("agent").then(|| s.agent.clone()).flatten(),
            model: columns.contains("model").then(|| s.model.clone()).flatten(),
        }))
    }

    fn child_work(&self, session_id: &str) -> Result<ChildWork, OpenCodeRuntimeError> {
        let mut assistants: Vec<&InMemoryMessageRow> = self
            .messages
            .iter()
            .filter(|m| m.session_id == session_id && m.msg_type == "assistant")
            .collect();
        assistants.sort_by_key(|m| m.seq);

        let turns = assistants.len() as u64;
        let mut tool_calls = 0_u64;
        for m in &assistants {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&m.data)
                && let Some(arr) = obj.get("content").and_then(Value::as_array)
            {
                for item in arr {
                    if item
                        .as_object()
                        .and_then(|o| o.get("type"))
                        .and_then(Value::as_str)
                        == Some("tool")
                    {
                        tool_calls += 1;
                    }
                }
            }
        }

        let last_data = assistants
            .last()
            .map(|m| parse_json_object(&m.data))
            .unwrap_or_default();
        let usage = last_data
            .get("tokens")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let cache = usage
            .get("cache")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let used = count_value(usage.get("input"))
            + count_value(usage.get("output"))
            + count_value(usage.get("reasoning"))
            + count_value(cache.get("read"))
            + count_value(cache.get("write"));
        let model = last_data
            .get("model")
            .and_then(Value::as_object)
            .and_then(|m| label_value(m.get("id")));

        Ok(ChildWork {
            turns,
            tool_calls,
            tokens: (used > 0).then_some(used),
            model,
        })
    }

    fn find_child_meta(
        &self,
        child_id: &str,
        parent_id: &str,
        columns: &HashSet<String>,
    ) -> Result<Option<ChildMeta>, OpenCodeRuntimeError> {
        let Some(s) = self
            .sessions
            .iter()
            .find(|s| s.id == child_id && s.parent_id.as_deref() == Some(parent_id))
        else {
            return Ok(None);
        };
        let title = if columns.contains("title") {
            s.title.as_deref().map(|t| slice_utf16(t, 300))
        } else {
            None
        };
        let agent = if columns.contains("agent") {
            s.agent.as_deref().map(|a| slice_utf16(a, 300))
        } else {
            None
        };
        Ok(Some((title, agent)))
    }

    fn has_background_shell(
        &self,
        session_id: &str,
        child_id: &str,
    ) -> Result<bool, OpenCodeRuntimeError> {
        Ok(self.messages.iter().any(|m| {
            if m.session_id != session_id || m.msg_type != "shell" {
                return false;
            }
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&m.data) else {
                return false;
            };
            let is_bg = obj
                .get("metadata")
                .and_then(Value::as_object)
                .and_then(|md| md.get("background"))
                .and_then(Value::as_bool)
                == Some(true);
            if !is_bg {
                return false;
            }
            m.id == child_id || obj.get("shellID").and_then(Value::as_str) == Some(child_id)
        }))
    }

    fn session_view_end(&self, session_id: &str) -> Result<Option<i64>, OpenCodeRuntimeError> {
        let Some(s) = self.sessions.iter().find(|s| s.id == session_id) else {
            return Ok(None);
        };
        let last = self
            .messages
            .iter()
            .filter(|m| m.session_id == session_id)
            .map(|m| m.seq)
            .max();
        let mut end = last.unwrap_or(-1) + 1;
        if let Some(rev) = s.revert.as_deref() {
            let rev_obj = parse_json_object(rev);
            if let Some(boundary) = rev_obj.get("messageID").and_then(Value::as_str)
                && let Some(seq) = self.message_seq_by_id(session_id, boundary)?
            {
                end = seq;
            }
        }
        Ok(Some(end))
    }

    fn latest_user_seq_before(
        &self,
        session_id: &str,
        end_seq: i64,
    ) -> Result<Option<i64>, OpenCodeRuntimeError> {
        Ok(self
            .messages
            .iter()
            .filter(|m| m.session_id == session_id && m.msg_type == "user" && m.seq < end_seq)
            .map(|m| m.seq)
            .max())
    }

    fn take_user_prompt_text(
        &self,
        session_id: &str,
        seq: i64,
        max_row_bytes: usize,
        max_record_bytes: usize,
    ) -> Result<Option<TakenRow>, OpenCodeRuntimeError> {
        let Some(m) = self
            .messages
            .iter()
            .find(|m| m.session_id == session_id && m.seq == seq)
        else {
            return Ok(None);
        };
        if m.data.len() > max_row_bytes {
            return Ok(Some(TakenRow {
                seq: m.seq,
                time_created: m.time_created,
                created: None,
                shown: None,
                bytes: None,
            }));
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&m.data) else {
            return Ok(Some(TakenRow {
                seq: m.seq,
                time_created: m.time_created,
                created: None,
                shown: None,
                bytes: None,
            }));
        };
        let created = stamp_value(
            obj.get("time")
                .and_then(Value::as_object)
                .and_then(|t| t.get("created")),
        );
        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let bytes = text.len();
        let shown = (bytes <= max_record_bytes).then_some(text);
        Ok(Some(TakenRow {
            seq: m.seq,
            time_created: m.time_created,
            created,
            shown,
            bytes: Some(bytes),
        }))
    }

    fn assistant_seqs_between(
        &self,
        session_id: &str,
        after_seq: i64,
        end_seq: i64,
        limit: usize,
    ) -> Result<Vec<i64>, OpenCodeRuntimeError> {
        let mut seqs: Vec<i64> = self
            .messages
            .iter()
            .filter(|m| {
                m.session_id == session_id
                    && m.msg_type == "assistant"
                    && m.seq > after_seq
                    && m.seq < end_seq
            })
            .map(|m| m.seq)
            .collect();
        seqs.sort_by(|a, b| b.cmp(a));
        seqs.truncate(limit);
        Ok(seqs)
    }

    fn take_assistant_step_parts(
        &self,
        session_id: &str,
        seq: i64,
        max_row_bytes: usize,
        max_record_bytes: usize,
    ) -> Result<Option<TakenRow>, OpenCodeRuntimeError> {
        let Some(m) = self
            .messages
            .iter()
            .find(|m| m.session_id == session_id && m.seq == seq)
        else {
            return Ok(None);
        };
        if m.data.len() > max_row_bytes {
            return Ok(Some(TakenRow {
                seq: m.seq,
                time_created: m.time_created,
                created: None,
                shown: None,
                bytes: None,
            }));
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&m.data) else {
            return Ok(Some(TakenRow {
                seq: m.seq,
                time_created: m.time_created,
                created: None,
                shown: None,
                bytes: None,
            }));
        };
        let created = stamp_value(
            obj.get("time")
                .and_then(Value::as_object)
                .and_then(|t| t.get("created")),
        );
        let mut parts = Vec::new();
        if let Some(arr) = obj.get("content").and_then(Value::as_array) {
            for item in arr {
                let Some(co) = item.as_object() else {
                    continue;
                };
                let kind = co.get("type").and_then(Value::as_str);
                if matches!(kind, Some("text" | "tool")) {
                    let input = co
                        .get("state")
                        .and_then(Value::as_object)
                        .and_then(|s| s.get("input"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    parts.push(json!({
                        "type": kind,
                        "text": co.get("text").cloned().unwrap_or(Value::Null),
                        "name": co.get("name").cloned().unwrap_or(Value::Null),
                        "input": input,
                    }));
                }
            }
        }
        let encoded = serde_json::to_string(&parts)?;
        let bytes = encoded.len();
        let shown = (bytes <= max_record_bytes).then_some(encoded);
        Ok(Some(TakenRow {
            seq: m.seq,
            time_created: m.time_created,
            created,
            shown,
            bytes: Some(bytes),
        }))
    }
}

/// Thread-safe registry mapping store paths to shared [`InMemoryOpenCodeStore`] instances.
#[derive(Debug, Default, Clone)]
pub struct InMemoryStoreRegistry {
    stores: Arc<Mutex<HashMap<String, Arc<Mutex<InMemoryOpenCodeStore>>>>>,
}

impl InMemoryStoreRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an [`InMemoryOpenCodeStore`] under `path`.
    pub fn register(&self, path: impl Into<String>, store: Arc<Mutex<InMemoryOpenCodeStore>>) {
        if let Ok(mut guard) = self.stores.lock() {
            guard.insert(path.into(), store);
        }
    }

    /// Removes the store registered at `path`.
    pub fn unregister(&self, path: &str) {
        if let Ok(mut guard) = self.stores.lock() {
            guard.remove(path);
        }
    }
}

impl OpenCodeStoreOpener for InMemoryStoreRegistry {
    fn with_store<T>(
        &self,
        path: &str,
        _busy_ms: Option<u64>,
        f: &mut dyn FnMut(&dyn OpenCodeStore) -> Result<T, OpenCodeRuntimeError>,
    ) -> Result<T, OpenCodeRuntimeError> {
        let store = {
            let guard = self.stores.lock().map_err(|_| {
                OpenCodeRuntimeError::StoreUnavailable("registry lock poisoned".to_string())
            })?;
            guard
                .get(path)
                .cloned()
                .ok_or_else(|| OpenCodeRuntimeError::StoreUnavailable(path.to_string()))?
        };
        let guard = store.lock().map_err(|_| {
            OpenCodeRuntimeError::StoreUnavailable("store lock poisoned".to_string())
        })?;
        f(&*guard)
    }
}
