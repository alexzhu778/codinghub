//! Pane-level session plan & context tracker.
//!
//! Direct port of `ovis/server/session-plan.ts`, reusing `ovis-claude-subagents`,
//! `ovis-conversation-and-ledgers`, `ovis-herdr-layout`, `ovis-pane-state`,
//! and `ovis-approvals-ext`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use ovis_approvals_ext::codex_status::ServedStatus;
use ovis_claude_subagents::plain;
use ovis_conversation_and_ledgers::protocol::{ConversationMetadata, PaneContext};
use ovis_herdr_layout::types::{PlanStep, PlanSummary};
use ovis_pane_state::types::HerdrPane;
use regex::Regex;

pub use ovis_herdr_layout::snapshot::plan_summary;

use crate::files::current_time_ms;
pub use crate::session_plan_reader::{
    PLAN_BUDGET, PlanBudget, PlanReadState, PlanSource, forget_plans, plan_state, read_plan,
};

/// Dependencies injected into [`SessionPlans`].
pub trait SessionPlanDeps {
    /// Resolve the Claude transcript file path for `pane_id`, if known.
    fn claude_path(&mut self, pane_id: &str) -> Option<String>;

    /// Resolve the Codex rollout transcript file path for `pane`, if known.
    fn codex_path(&mut self, pane: &HerdrPane) -> Option<String>;

    /// Return the live Codex server status for `pane_id`, if any.
    fn codex_served(&mut self, _pane_id: &str) -> Option<ServedStatus> {
        None
    }

    /// Notification callback when a pane's plan summary changes.
    fn on_change(&mut self, pane_id: &str, summary: Option<PlanSummary>);

    /// Notification callback when a pane's context usage changes.
    fn on_context(&mut self, _pane_id: &str, _context: Option<PaneContext>) {}

    /// Resolve Claude's status-line captured context window for `(transcript_path, model)`.
    fn claude_window(&mut self, _transcript_path: &str, _model: Option<&str>) -> Option<u64> {
        None
    }

    /// Clock source in milliseconds since Unix epoch.
    fn now(&self) -> u64 {
        current_time_ms()
    }

    /// Retry interval in ms when a Codex pane has no rollout path yet (default `15_000`).
    fn retry_ms(&self) -> u64 {
        15_000
    }

    /// Relocate interval in ms when a Codex pane already has a rollout path (default `30_000`).
    fn relocate_ms(&self) -> u64 {
        30_000
    }

    /// Poll interval in ms (default `2_000`).
    fn poll_ms(&self) -> u64 {
        2_000
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedWhere {
    source: PlanSource,
    path: String,
}

#[derive(Debug, Clone)]
struct Tracked {
    key: String,
    at: u64,
    where_at: Option<TrackedWhere>,
    sig: Option<String>,
    summary: Option<PlanSummary>,
    metadata: Option<ConversationMetadata>,
    context: Option<PaneContext>,
}

/// Tracks plans and context usage for active Claude and Codex panes.
pub struct SessionPlans<D: SessionPlanDeps> {
    deps: D,
    panes: HashMap<String, Tracked>,
    wanted: HashMap<String, String>,
    refreshed: bool,
    looking: HashSet<String>,
    running: bool,
    stopped: bool,
}

impl<D: SessionPlanDeps> SessionPlans<D> {
    /// Construct a new [`SessionPlans`] tracker with the given dependencies.
    #[must_use]
    pub fn new(deps: D) -> Self {
        Self {
            deps,
            panes: HashMap::new(),
            wanted: HashMap::new(),
            refreshed: false,
            looking: HashSet::new(),
            running: false,
            stopped: false,
        }
    }

    /// Access the underlying dependencies (useful in tests).
    #[must_use]
    pub fn deps(&self) -> &D {
        &self.deps
    }

    /// Mutably access the underlying dependencies (useful in tests).
    pub fn deps_mut(&mut self) -> &mut D {
        &mut self.deps
    }

    /// Mark the tracker as started (clears stopped state).
    pub fn start(&mut self) {
        self.stopped = false;
        self.running = true;
    }

    /// Stop the tracker; prevents subsequent [`refresh`] and [`ensure`] lookups.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.running = false;
    }

    /// Return whether the tracker is currently marked running.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        self.running
    }

    /// Configured poll interval in milliseconds.
    #[must_use]
    pub fn poll_ms(&self) -> u64 {
        self.deps.poll_ms()
    }

    /// Latest cached [`PlanSummary`] for `pane_id`.
    #[must_use]
    pub fn summary_of(&self, pane_id: &str) -> Option<PlanSummary> {
        self.panes.get(pane_id).and_then(|t| t.summary.clone())
    }

    /// Latest cached [`PaneContext`] for `pane_id`.
    #[must_use]
    pub fn context_of(&self, pane_id: &str) -> Option<PaneContext> {
        self.panes.get(pane_id).and_then(|t| t.context.clone())
    }

    /// Return the last-polled plan steps for `pane` (zero-budget read; does not advance file offset).
    #[must_use]
    pub fn plan_of(&self, pane: Option<&HerdrPane>) -> Option<Vec<PlanStep>> {
        let pane = pane?;
        if !self.known(pane) {
            return None;
        }
        let where_at = self.panes.get(&pane.pane_id)?.where_at.as_ref()?;
        let mut budget = PlanBudget { left: 0 };
        read_plan(where_at.source, Path::new(&where_at.path), &mut budget)
    }

    /// Whether `pane` has a resolved transcript path matching its current session key.
    #[must_use]
    pub fn known(&self, pane: &HerdrPane) -> bool {
        self.panes
            .get(&pane.pane_id)
            .is_some_and(|tracked| tracked.where_at.is_some() && tracked.key == key_of(pane))
    }

    /// Synchronize tracked panes against the current Herdr snapshot.
    pub fn refresh(&mut self, panes: &[HerdrPane]) {
        if self.stopped {
            return;
        }
        self.wanted.clear();
        self.refreshed = true;
        for pane in panes {
            if is_plan_agent(pane.agent.as_deref()) {
                self.wanted.insert(pane.pane_id.clone(), key_of(pane));
            }
        }
        let removed: Vec<(String, Tracked)> = {
            let wanted = &self.wanted;
            let keys: Vec<String> = self
                .panes
                .keys()
                .filter(|id| !wanted.contains_key(*id))
                .cloned()
                .collect();
            let mut out = Vec::with_capacity(keys.len());
            for id in keys {
                if let Some(tracked) = self.panes.remove(&id) {
                    out.push((id, tracked));
                }
            }
            out
        };
        for (pane_id, tracked) in removed {
            if tracked.summary.is_some() {
                self.deps.on_change(&pane_id, None);
            }
            if tracked.context.is_some() {
                self.deps.on_context(&pane_id, None);
            }
        }
        for pane in panes {
            self.ensure(pane, false);
        }
    }

    /// Ensure `pane`'s transcript binding is resolved (respecting retry/relocate intervals for Codex).
    pub fn ensure(&mut self, pane: &HerdrPane, asked: bool) {
        if self.stopped {
            return;
        }
        let Some(agent) = pane.agent.as_deref() else {
            return;
        };
        if !is_plan_agent(Some(agent)) {
            return;
        }
        let key = key_of(pane);
        if agent == "claude" {
            let where_at = self
                .deps
                .claude_path(&pane.pane_id)
                .map(|path| TrackedWhere {
                    source: PlanSource::ClaudeTranscript,
                    path,
                });
            self.track(&pane.pane_id, key, where_at);
            return;
        }

        let now = self.deps.now();
        let retry_ms = self.deps.retry_ms();
        let relocate_ms = self.deps.relocate_ms();
        let due = match self.panes.get(&pane.pane_id) {
            None => true,
            Some(tracked) => {
                if tracked.key != key {
                    true
                } else {
                    let gap = if tracked.where_at.is_none() {
                        retry_ms
                    } else {
                        relocate_ms
                    };
                    now.saturating_sub(tracked.at) >= gap
                }
            }
        };
        if !due || self.looking.contains(&pane.pane_id) {
            return;
        }
        self.looking.insert(pane.pane_id.clone());
        let path = self.deps.codex_path(pane);
        self.looking.remove(&pane.pane_id);
        if self.stopped
            || (!asked
                && self.refreshed
                && self.wanted.get(&pane.pane_id).map(String::as_str) != Some(key.as_str()))
        {
            return;
        }
        let where_at = path.map(|p| TrackedWhere {
            source: PlanSource::CodexTranscript,
            path: p,
        });
        self.track(&pane.pane_id, key, where_at);
    }

    fn track(&mut self, pane_id: &str, key: String, where_at: Option<TrackedWhere>) {
        let now = self.deps.now();
        let current = self.panes.get(pane_id).cloned();
        let same = current.as_ref().is_some_and(|c| c.where_at == where_at);
        let same_session = same && current.as_ref().is_some_and(|c| c.key == key);
        let key_changed = current.as_ref().is_some_and(|c| c.key != key);
        let had_context = current.as_ref().is_some_and(|c| c.context.is_some());

        let tracked = Tracked {
            key: key.clone(),
            at: now,
            where_at,
            sig: if same_session {
                current.as_ref().and_then(|c| c.sig.clone())
            } else {
                None
            },
            summary: current.as_ref().and_then(|c| c.summary.clone()),
            metadata: if same_session {
                current.as_ref().and_then(|c| c.metadata.clone())
            } else {
                None
            },
            context: if current.as_ref().is_some_and(|c| c.key == key) {
                current.and_then(|c| c.context)
            } else {
                None
            },
        };
        self.panes.insert(pane_id.to_owned(), tracked);
        if key_changed && had_context {
            self.deps.on_context(pane_id, None);
        }
    }

    /// Poll all tracked panes within a single [`PLAN_BUDGET`] pass.
    pub fn poll(&mut self) {
        let mut budget = PlanBudget { left: PLAN_BUDGET };
        let pane_ids: Vec<String> = self.panes.keys().cloned().collect();
        for pane_id in pane_ids {
            let Some(mut tracked) = self.panes.remove(&pane_id) else {
                continue;
            };
            if let Some(where_at) = tracked.where_at.clone() {
                let stat = plain(Path::new(&where_at.path), None);
                let sig = stat.as_ref().map(|s| format!("{}:{}", s.id, s.size));
                if sig.is_none() || sig != tracked.sig {
                    let read = plan_state(where_at.source, Path::new(&where_at.path), &mut budget);
                    if !read.behind {
                        tracked.sig = sig;
                    }
                    if read.steps.is_some() || !read.behind {
                        tracked.metadata = read.metadata;
                        let summary = plan_summary(read.steps.as_deref());
                        self.tell_summary(&pane_id, &mut tracked, summary);
                    }
                }
            } else {
                tracked.metadata = None;
                self.tell_summary(&pane_id, &mut tracked, None);
            }
            self.tell_context(&pane_id, &mut tracked);
            self.panes.insert(pane_id, tracked);
        }
    }

    /// Notify that the Codex server for `pane_id` reported a new served status.
    pub fn served_changed(&mut self, pane_id: &str) {
        let Some(mut tracked) = self.panes.remove(pane_id) else {
            return;
        };
        self.tell_context(pane_id, &mut tracked);
        self.panes.insert(pane_id.to_owned(), tracked);
    }

    fn tell_summary(&mut self, pane_id: &str, tracked: &mut Tracked, summary: Option<PlanSummary>) {
        if summary == tracked.summary {
            return;
        }
        tracked.summary = summary.clone();
        self.deps.on_change(pane_id, summary);
    }

    fn tell_context(&mut self, pane_id: &str, tracked: &mut Tracked) {
        let read = tracked.metadata.as_ref().and_then(|m| m.context.clone());
        let window = if read.is_some()
            && tracked
                .where_at
                .as_ref()
                .is_some_and(|w| w.source == PlanSource::ClaudeTranscript)
        {
            let path = tracked
                .where_at
                .as_ref()
                .map(|w| w.path.as_str())
                .unwrap_or("");
            let model = tracked.metadata.as_ref().and_then(|m| m.model.as_deref());
            self.deps.claude_window(path, model)
        } else {
            None
        };
        let context = self.served_context(pane_id, tracked).or_else(|| {
            read.map(|mut ctx| {
                if let Some(w) = window {
                    ctx.window = Some(w);
                }
                ctx
            })
        });
        if context == tracked.context {
            return;
        }
        tracked.context = context.clone();
        self.deps.on_context(pane_id, context);
    }

    fn served_context(&mut self, pane_id: &str, tracked: &Tracked) -> Option<PaneContext> {
        let where_at = tracked.where_at.as_ref()?;
        if where_at.source != PlanSource::CodexTranscript {
            return None;
        }
        let served = self.deps.codex_served(pane_id)?;
        let thread = rollout_thread(&where_at.path)?;
        if thread == served.thread_id.to_ascii_lowercase() {
            served.context.map(|c| PaneContext {
                used: c.used.max(0.0) as u64,
                window: c.window.map(|w| w.max(0.0) as u64),
            })
        } else {
            None
        }
    }
}

fn is_plan_agent(agent: Option<&str>) -> bool {
    matches!(agent, Some("claude" | "codex"))
}

fn key_of(pane: &HerdrPane) -> String {
    format!(
        "{}\0{}\0{}",
        pane.agent.as_deref().unwrap_or(""),
        pane.agent_session
            .as_ref()
            .map(|s| s.value.as_str())
            .unwrap_or(""),
        pane.cwd.as_deref().unwrap_or("")
    )
}

/// Extract the lowercased thread UUID carried by a canonical Codex rollout filename.
#[must_use]
pub fn rollout_thread(path: &str) -> Option<String> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?i)^rollout-\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})(?:_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})?\.jsonl$",
        )
        .ok()
    });
    let file_name = Path::new(path).file_name()?.to_str()?;
    re.as_ref()?
        .captures(file_name)?
        .get(1)
        .map(|m| m.as_str().to_ascii_lowercase())
}
