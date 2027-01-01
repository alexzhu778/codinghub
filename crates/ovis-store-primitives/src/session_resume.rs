use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use js_blank::is_js_blank;
pub use ovis_agent_rules::agent_identity::AgentSessionInfo;
use regex::Regex;

use crate::error::StorePrimitivesError;

/// Retained agent engines from the single source of truth (D-083: 12 engines + `gemini`).
pub const SUPPORTED_ENGINES: &[&str] = ovis_agent_rules::agent_identity::RETAINED_ENGINES;

/// Exact-id CLI flags for supported engines that accept a stored-session launch argument.
pub const STORED_SESSION_ARG: &[(&str, &str)] = &[
    ("claude", "--resume"),
    ("codex", "resume"),
    ("pi", "--session"),
    ("omp", "--resume"),
    ("opencode", "--session"),
    ("grok", "--resume"),
    ("agy", "--conversation"),
    ("devin", "--resume"),
];

fn session_id_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_-]{7,127}$").ok())
        .as_ref()
}

fn file_id_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[_-])([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})\.jsonl$").ok()
    })
    .as_ref()
}

fn stored_session_id_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.:-]{0,199}$").ok())
        .as_ref()
}

/// Returns `true` if `harness` is one of the 9 supported engines.
pub fn is_supported_engine(harness: &str) -> bool {
    SUPPORTED_ENGINES.contains(&harness)
}

/// Returns `true` if `value` matches `SESSION_ID`.
pub fn is_valid_session_id(value: &str) -> bool {
    session_id_regex().is_some_and(|re| re.is_match(value))
}

/// Returns `true` if `value` matches `STORED_SESSION_ID`.
pub fn is_valid_stored_session_id(value: &str) -> bool {
    stored_session_id_regex().is_some_and(|re| re.is_match(value))
}

/// Looks up the exact-id CLI flag for `harness` if it is in the pruned 9-engine table.
pub fn stored_session_arg(harness: &str) -> Option<&'static str> {
    STORED_SESSION_ARG
        .iter()
        .find_map(|&(engine, flag)| (engine == harness).then_some(flag))
}

/// Extracts a valid stored session ID from launch CLI `args` for `harness`, or `None`.
///
/// Mirrors `storedSessionOfLaunch(harness, args)` from `server/session-resume.ts` with 9-engine pruning.
pub fn stored_session_of_launch(harness: &str, args: &[String]) -> Option<String> {
    let flag = stored_session_arg(harness)?;
    for (at, arg) in args.iter().enumerate() {
        if arg == "--" {
            break;
        }
        let (key, inline_val) = match arg.find('=') {
            Some(eq) => (&arg[..eq], Some(&arg[eq + 1..])),
            None => (arg.as_str(), None),
        };
        let is_short_resume = key == "-r" && (harness == "claude" || harness == "omp");
        if key != flag && !is_short_resume {
            continue;
        }
        let id = match inline_val {
            Some(v) => Some(v),
            None => args.get(at + 1).map(String::as_str),
        };
        if let Some(candidate) = id
            && is_valid_stored_session_id(candidate)
        {
            return Some(candidate.to_string());
        }
    }
    None
}

/// Extracts the canonical resume session ID from an [`AgentSessionInfo`], or `None`.
///
/// Mirrors `resumeSessionId(harness, info)` from `server/session-resume.ts`, restricted to the
/// 9 supported engines.
pub fn resume_session_id(harness: &str, info: Option<&AgentSessionInfo>) -> Option<String> {
    if !is_supported_engine(harness) {
        return None;
    }
    let info = info?;
    if info.agent != harness {
        return None;
    }
    match info.kind.as_str() {
        "id" => is_valid_session_id(&info.value).then(|| info.value.clone()),
        "path" => {
            let file_name = info.value.rsplit(['/', '\\']).next().unwrap_or("");
            file_id_regex()
                .and_then(|re| re.captures(file_name))
                .and_then(|caps| caps.get(1))
                .map(|m| m.as_str().to_string())
        }
        _ => None,
    }
}

/// RAII lock guard for an in-flight session resume (Rust equivalent of JS `Disposable`).
#[derive(Debug)]
pub struct ResumeLock {
    registry: Arc<Mutex<HashSet<String>>>,
    key: String,
    harness: String,
    session: String,
    held: bool,
}

impl ResumeLock {
    /// Returns `true` while held and matching `(harness, session)`.
    pub fn matches(&self, harness: &str, session: &str) -> bool {
        self.held && self.harness == harness && self.session == session
    }

    /// Explicitly releases the lock early (also released automatically on `Drop`).
    pub fn release(&mut self) {
        if self.held {
            if let Ok(mut set) = self.registry.lock() {
                set.remove(&self.key);
            }
            self.held = false;
        }
    }
}

impl Drop for ResumeLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Isolated lock registry for session resumes (recommended over global state in tests).
#[derive(Debug, Default, Clone)]
pub struct ResumeLockRegistry {
    launching: Arc<Mutex<HashSet<String>>>,
}

impl ResumeLockRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires a resume lock for `(harness, session)`, returning `None` if already held.
    pub fn lock(&self, harness: &str, session: &str) -> Option<ResumeLock> {
        let key = format!("{harness}\0{session}");
        let mut set = self.launching.lock().ok()?;
        if set.contains(&key) {
            return None;
        }
        set.insert(key.clone());
        Some(ResumeLock {
            registry: Arc::clone(&self.launching),
            key,
            harness: harness.to_string(),
            session: session.to_string(),
            held: true,
        })
    }

    /// Checked variant returning explicit errors for unsupported engines, blank session IDs,
    /// or lock contention.
    pub fn lock_checked(
        &self,
        harness: &str,
        session: &str,
    ) -> Result<ResumeLock, StorePrimitivesError> {
        if !is_supported_engine(harness) {
            return Err(StorePrimitivesError::InvalidArgument(format!(
                "unsupported engine '{harness}'"
            )));
        }
        if is_js_blank(session) {
            return Err(StorePrimitivesError::InvalidArgument(
                "session id cannot be empty or whitespace".to_string(),
            ));
        }
        self.lock(harness, session)
            .ok_or_else(|| StorePrimitivesError::ResumeLockHeld {
                harness: harness.to_string(),
                session: session.to_string(),
            })
    }
}

fn global_registry() -> &'static ResumeLockRegistry {
    static REGISTRY: OnceLock<ResumeLockRegistry> = OnceLock::new();
    REGISTRY.get_or_init(ResumeLockRegistry::new)
}

/// Acquires a process-wide session resume lock, mirroring `lockSessionResume(harness, session)`.
pub fn lock_session_resume(harness: &str, session: &str) -> Option<ResumeLock> {
    global_registry().lock(harness, session)
}

/// Checked process-wide variant returning [`StorePrimitivesError`] on invalid input or contention.
pub fn lock_session_resume_checked(
    harness: &str,
    session: &str,
) -> Result<ResumeLock, StorePrimitivesError> {
    global_registry().lock_checked(harness, session)
}
