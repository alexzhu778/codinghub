//! Process-evidence-backed [`PaneRuntime`] + [`ConversationDispatcher`] bridge for `codinghub-ovisd`.
//!
//! Strictly follows upstream Ovis `server/conversation.ts`:
//! - Never accepts a client-supplied `transcript_path` query parameter.
//! - Never resolves a transcript from a pane label or by picking "the latest file in a folder".
//! - Verifies live process evidence (`foreground` / `pid` / `argv` / `/proc/<pid>/cmdline`) and
//!   routes every conversation read, tool output, image, search, and summary through
//!   [`ovis_conv_dispatcher::ConversationDispatcher`] across all 13 supported engines
//!   (`agy`, `claude`, `codex`, `copilot`, `devin`, `gemini`, `grok`, `kimi`, `muse`, `omp`,
//!   `opencode`, `pi`, `zcode`).

use crate::codex_binding::{
    classify_rollout_file, classify_thread_read_metadata, decide_codex_binding,
    decide_codex_binding_with_evidence, extract_private_app_server_unix_socket,
    screen_matches_single_candidate, select_terminal_session_label, thread_id_cache_key,
    CodexBindingCache, CodexBindingEvidence, CodexBindingOutcome, CodexCandidate,
    RolloutClassification, TerminalSessionLabel, ThreadReadKind, ThreadReadOutcome,
    PRIVATE_APP_SERVER_TIMEOUT,
};
use crate::codex_store::FsCodexThreadStore;
use crate::process_probe::RealOsProcessProbe;
use chrono::{SecondsFormat, Utc};
use ovis_claude_store::cli::{claude_attach_args, is_claude_process};
use ovis_claude_store::paths::{claude_project_dir, is_session_id};
use ovis_claude_store::types::ProcessCandidate;
use ovis_conv_aux::conversation_search::{
    search_conversation_pages, search_pattern, SearchConversationOptions,
};
use ovis_conv_aux::ConvAuxError;
use ovis_conv_dispatcher::{
    ConvDispatcherError, ConversationDispatcher, ConversationPage, DispatchOptions,
    EngineResolveContext, ForegroundCapability, NativeTranscript, PaneRuntime, ProcessProbe,
    RecognizedConversation, Result as DispatchResult, SupportedEngine, TranscriptPicture,
};
use ovis_conv_normalize::{
    answer_version, ConversationMetadata, ConversationSource, ConversationTurn, TurnRole,
};
use ovis_codex_session_store::{
    CodexThreadStore, is_interactive_source, thread_created_earliest_ms,
    thread_created_latest_ms,
};
use ovis_copilot_reader::parse_copilot_transcript;
use ovis_devin_muse_pack::{
    default_devin_db_path, default_muse_data, is_devin_process, is_muse_executable,
    parse_muse_transcript,
};
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_launch_process_utils::process_start::{
    ProcFsStartHost, process_start_lower_bound, process_start_upper_bound,
};
use ovis_pane_state::start_screen::codex_start_screen_unused;
use ovis_pane_state::{AgentSessionInfo, AgentStatus, HerdrPane, SessionSnapshot};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Live Codex binding outcome observed during a single `resolve_codex` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexBindingReport {
    /// Set only when live terminal-owned evidence uniquely proved the active Codex session ID.
    pub proven_codex_session: Option<String>,
    /// Set when multiple live candidates or conflicting evidence exist and visible terminal
    /// screen text has not yet been inspected, signaling the caller to fetch `terminal.read` once.
    pub needs_screen_disambiguation: bool,
}

/// Result of dispatching a pane conversation together with any live Codex binding report.
pub struct DispatchedConversation {
    pub result: DispatchResult<RecognizedConversation>,
    pub binding: CodexBindingReport,
}

/// Snapshot-backed [`PaneRuntime`] + [`ProcessProbe`] for one blocking conversation operation.
pub struct HerdrPaneRuntime {
    herdr_socket: String,
    home: String,
    snapshot: SessionSnapshot,
    process_by_pane: HashMap<String, PaneProcessInfo>,
    argv_by_pane: HashMap<String, Vec<String>>,
    screen_text: Option<String>,
    codex_binding_report: std::sync::Arc<std::sync::Mutex<CodexBindingReport>>,
    binding_cache: std::sync::Arc<CodexBindingCache>,
    agent_session_label_conflicts: std::collections::HashSet<String>,
    #[cfg(test)]
    test_env_by_pid: HashMap<u64, HashMap<String, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConventionalSocketTrust {
    /// Socket path is owned by the expected user and its layout is safe (or disappeared after
    /// launch, which must fail closed at query time).
    Trusted,
    /// Socket or its pane directory is missing; still a configured private socket path.
    Missing,
    /// Unsafe ownership/permissions, symlink to non-socket/dangling target, or wrong type.
    Rejected,
}

/// Strict fd-free layout validation for the conventional `.../codex-pane-*/codex.sock` path.
///
/// Real codex 0.179 creates `codex.sock` as a symlink to `/tmp/codex-daemon-<uid>/<hash>` (daemon
/// dir mode 700, socket mode 600, both owned by the current user). Plain sockets are still
/// accepted. Any group/other-writable socket or target/parent directory, foreign owner, secondary
/// symlink, non-socket target, or dangling symlink is rejected fail-closed.
fn evaluate_conventional_private_codex_socket(
    sock_path: &Path,
    expected_uid: u32,
) -> ConventionalSocketTrust {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    let Some(parent) = sock_path.parent() else {
        return ConventionalSocketTrust::Rejected;
    };
    match fs::symlink_metadata(parent) {
        Ok(meta) => {
            if !meta.is_dir()
                || meta.uid() != expected_uid
                || meta.permissions().mode() & 0o022 != 0
            {
                return ConventionalSocketTrust::Rejected;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return ConventionalSocketTrust::Missing;
        }
        Err(_) => return ConventionalSocketTrust::Rejected,
    }
    let sock_meta = match fs::symlink_metadata(sock_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return ConventionalSocketTrust::Missing;
        }
        Err(_) => return ConventionalSocketTrust::Rejected,
    };
    if sock_meta.file_type().is_symlink() {
        let Ok(raw_target) = fs::read_link(sock_path) else {
            return ConventionalSocketTrust::Rejected;
        };
        let target = if raw_target.is_absolute() {
            raw_target
        } else {
            parent.join(raw_target)
        };
        let Ok(target_meta) = fs::symlink_metadata(&target) else {
            return ConventionalSocketTrust::Rejected;
        };
        if !target_meta.file_type().is_socket()
            || target_meta.uid() != expected_uid
            || target_meta.permissions().mode() & 0o022 != 0
        {
            return ConventionalSocketTrust::Rejected;
        }
        let Some(target_parent) = target.parent() else {
            return ConventionalSocketTrust::Rejected;
        };
        let Ok(target_parent_meta) = fs::symlink_metadata(target_parent) else {
            return ConventionalSocketTrust::Rejected;
        };
        if !target_parent_meta.is_dir()
            || target_parent_meta.uid() != expected_uid
            || target_parent_meta.permissions().mode() & 0o022 != 0
        {
            return ConventionalSocketTrust::Rejected;
        }
        return ConventionalSocketTrust::Trusted;
    }
    if sock_meta.file_type().is_socket() && sock_meta.uid() == expected_uid {
        // The enclosing `codex-pane-*` directory is already owner-only (mode & 0o022 == 0),
        // so a plain socket created under the process umask stays unreachable to others.
        ConventionalSocketTrust::Trusted
    } else {
        ConventionalSocketTrust::Rejected
    }
}

impl HerdrPaneRuntime {
    pub fn from_terminal_list(herdr_socket: String, list_val: &Value) -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
        let mut panes = Vec::new();
        let mut process_by_pane = HashMap::new();
        let mut argv_by_pane = HashMap::new();
        let mut agent_session_label_conflicts = std::collections::HashSet::new();

        if let Some(terminals) = list_val.get("terminals").and_then(Value::as_array) {
            for term in terminals {
                let pane_id = term
                    .get("address")
                    .or_else(|| term.get("id"))
                    .or_else(|| term.get("pane_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if pane_id.is_empty() {
                    continue;
                }
                if select_terminal_session_label(term.get("labels").and_then(Value::as_object))
                    == TerminalSessionLabel::Conflict
                {
                    agent_session_label_conflicts.insert(pane_id.clone());
                }
                let cwd = term
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let agent = crate::routes::resolve_terminal_agent(term);

                let status_str = term
                    .get("status")
                    .and_then(|s| s.get("state"))
                    .and_then(Value::as_str)
                    .or_else(|| term.get("agent_status").and_then(Value::as_str))
                    .unwrap_or("idle");

                let agent_session = extract_agent_session(term, agent.as_deref());

                // Extract process evidence from `foreground` + `pid`/`argv` + `/proc/<pid>/cmdline`.
                let fg = term.get("foreground");
                let fg_pid = fg.and_then(|f| f.get("pid")).and_then(Value::as_u64);
                let fg_name = fg
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let fg_cwd = fg
                    .and_then(|f| f.get("cwd"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let mut fg_argv: Vec<String> = fg
                    .and_then(|f| f.get("argv"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();

                let term_pid = term.get("pid").and_then(Value::as_u64);
                let term_argv: Vec<String> = term
                    .get("argv")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();

                if fg_argv.is_empty() {
                    if let Some(pid) = fg_pid {
                        if let Some(proc_argv) = read_proc_cmdline(pid) {
                            fg_argv = proc_argv;
                        }
                    }
                }
                if fg_argv.is_empty() && !term_argv.is_empty() {
                    fg_argv = term_argv.clone();
                }
                if fg_argv.is_empty() {
                    if let Some(pid) = term_pid {
                        if let Some(proc_argv) = read_proc_cmdline(pid) {
                            fg_argv = proc_argv;
                        }
                    }
                }

                let mut fg_processes = Vec::new();
                if let Some(pid) = fg_pid.or(term_pid) {
                    let name = fg_name.clone().unwrap_or_else(|| {
                        fg_argv
                            .first()
                            .and_then(|s| Path::new(s).file_name())
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string()
                    });
                    fg_processes.push(PaneProcessInfoProcess {
                        pid,
                        name,
                        argv0: fg_argv.first().cloned(),
                        argv: if fg_argv.is_empty() {
                            None
                        } else {
                            Some(fg_argv.clone())
                        },
                        cmdline: None,
                        cwd: fg_cwd.clone().or_else(|| cwd.clone()),
                    });
                }

                if !fg_argv.is_empty() {
                    argv_by_pane.insert(pane_id.clone(), fg_argv);
                }

                let os_probe = RealOsProcessProbe::new();
                let mut proc_info = PaneProcessInfo {
                    pane_id: pane_id.clone(),
                    shell_pid: term_pid,
                    foreground_process_group_id: fg_pid,
                    tty: None,
                    foreground_processes: fg_processes,
                };
                // Always enrich foreground job children (even when `fg_pid` is set, it may be a
                // wrapper/shim whose child binary holds the open transcript/presence-lock FD).
                os_probe.enrich_pane_process_info(&mut proc_info);
                let agent = agent.or_else(|| infer_agent_from_processes(&proc_info.foreground_processes));
                process_by_pane.insert(pane_id.clone(), proc_info);

                panes.push(HerdrPane {
                    pane_id,
                    workspace_id: term
                        .get("workspace_id")
                        .and_then(Value::as_str)
                        .unwrap_or("default")
                        .to_string(),
                    tab_id: term
                        .get("tab_id")
                        .and_then(Value::as_str)
                        .unwrap_or("default")
                        .to_string(),
                    focused: term
                        .get("focused")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    cwd,
                    foreground_cwd: fg_cwd,
                    agent,
                    agent_kind: None,
                    agent_message: None,
                    agent_status: AgentStatus::from_str_lossy(status_str),
                    agent_session,
                });
            }
        }

        Self {
            herdr_socket,
            home,
            snapshot: SessionSnapshot {
                panes,
                agents: Vec::new(),
            },
            process_by_pane,
            argv_by_pane,
            screen_text: None,
            codex_binding_report: std::sync::Arc::new(std::sync::Mutex::new(
                CodexBindingReport::default(),
            )),
            binding_cache: std::sync::Arc::new(CodexBindingCache::new()),
            agent_session_label_conflicts,
            #[cfg(test)]
            test_env_by_pid: HashMap::new(),
        }
    }

    pub fn with_screen_text(mut self, screen_text: Option<String>) -> Self {
        self.screen_text = screen_text;
        self
    }

    pub fn with_binding_cache(mut self, binding_cache: std::sync::Arc<CodexBindingCache>) -> Self {
        self.binding_cache = binding_cache;
        self
    }

    pub fn binding_report_handle(&self) -> std::sync::Arc<std::sync::Mutex<CodexBindingReport>> {
        std::sync::Arc::clone(&self.codex_binding_report)
    }

    fn record_proven_codex_session(&self, session_id: String) {
        if let Ok(mut guard) = self.codex_binding_report.lock() {
            guard.proven_codex_session = Some(session_id);
            guard.needs_screen_disambiguation = false;
        }
    }

    fn record_codex_needs_screen(&self) {
        if let Ok(mut guard) = self.codex_binding_report.lock() {
            guard.needs_screen_disambiguation = true;
        }
    }

    fn pane_argv(&self, pane_id: &str) -> Option<&[String]> {
        self.argv_by_pane.get(pane_id).map(Vec::as_slice)
    }

    fn candidate_pids(&self, pane_id: &str, preferred_pid: Option<u64>) -> Vec<u64> {
        let mut pids = Vec::new();
        if let Some(p) = preferred_pid {
            if p > 0 {
                pids.push(p);
            }
        }
        if let Some(info) = self.process_by_pane.get(pane_id) {
            for fp in info.foreground_processes.iter().rev() {
                if fp.pid > 0 && !pids.contains(&fp.pid) {
                    pids.push(fp.pid);
                }
            }
            if let Some(fg) = info.foreground_process_group_id {
                if fg > 0 && !pids.contains(&fg) {
                    pids.push(fg);
                }
            }
            if let Some(sh) = info.shell_pid {
                if sh > 0 && !pids.contains(&sh) {
                    pids.push(sh);
                }
            }
        }
        pids
    }

    /// Searches all enriched foreground child processes (deepest child first) and `pane_argv`
    /// so wrapper shells (`bash -c "bash '.../run-session.sh'; exec /bin/bash"`) never mask
    /// the real agent child process (`claude --resume ...`, `codex`, `agy`, etc.).
    fn find_engine_process<F>(
        &self,
        pane_id: &str,
        not_found_reason: &'static str,
        matcher: F,
    ) -> DispatchResult<(Option<u64>, Vec<String>)>
    where
        F: Fn(&[String]) -> bool,
    {
        let mut saw_any_process = false;
        if let Some(info) = self.process_by_pane.get(pane_id) {
            for fp in info.foreground_processes.iter().rev() {
                let argv = fp
                    .argv
                    .clone()
                    .or_else(|| read_proc_cmdline(fp.pid))
                    .unwrap_or_else(|| {
                        if fp.name.is_empty() {
                            Vec::new()
                        } else {
                            vec![fp.name.clone()]
                        }
                    });
                if !argv.is_empty() {
                    saw_any_process = true;
                    if matcher(&argv) {
                        return Ok((Some(fp.pid), argv));
                    }
                }
            }
        }
        if let Some(argv) = self.pane_argv(pane_id) {
            if !argv.is_empty() {
                saw_any_process = true;
                if matcher(argv) {
                    let pid = self
                        .process_by_pane
                        .get(pane_id)
                        .and_then(|p| p.foreground_process_group_id.or(p.shell_pid));
                    return Ok((pid, argv.to_vec()));
                }
            }
        }
        if !saw_any_process {
            Err(ConvDispatcherError::unavailable("no_process"))
        } else {
            Err(ConvDispatcherError::unavailable(not_found_reason))
        }
    }

    /// Collects a Codex resume session id from any Codex process argv in the pane: the matched
    /// process argv, the pane's foreground argv, and every enriched foreground process entry.
    /// This recovers the TUI `resume <id>` arg even when `find_engine_process` matched a wrapper
    /// app-server child whose argv carries no resume flag.
    fn pane_codex_argv_session(&self, pane_id: &str, matched_argv: &[String]) -> Option<String> {
        let extract = |argv: &[String]| -> Option<String> {
            if !is_binary_named(argv, &["codex"]) {
                return None;
            }
            extract_flag_or_subcmd_session(argv, &["resume", "--resume", "--session"])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };

        if let Some(sid) = extract(matched_argv) {
            return Some(sid);
        }
        if let Some(argv) = self.pane_argv(pane_id) {
            if let Some(sid) = extract(argv) {
                return Some(sid);
            }
        }
        if let Some(info) = self.process_by_pane.get(pane_id) {
            for fp in &info.foreground_processes {
                let argv = fp
                    .argv
                    .clone()
                    .filter(|a| !a.is_empty())
                    .or_else(|| read_proc_cmdline(fp.pid))
                    .unwrap_or_default();
                if let Some(sid) = extract(&argv) {
                    return Some(sid);
                }
            }
        }
        None
    }

    fn process_environ_var(&self, pid: u64, key: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(val) = self
            .test_env_by_pid
            .get(&pid)
            .and_then(|m| m.get(key))
            .filter(|v| !v.trim().is_empty())
        {
            return Some(val.clone());
        }
        let prefix = format!("{key}=");
        self.process_environ(pid)?
            .into_iter()
            .find_map(|entry| entry.strip_prefix(&prefix).map(ToString::to_string))
            .filter(|v| !v.trim().is_empty())
    }

    /// Reads a strictly whitelisted directory/path environment variable from the matched agent
    /// child process's `/proc/<pid>/environ` (never reads or logs any secret/token/key).
    fn pane_dir_env_var(
        &self,
        pane_id: &str,
        preferred_pid: Option<u64>,
        key: &str,
    ) -> Option<String> {
        const ALLOWED_DIR_VARS: &[&str] = &[
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "HOME",
            "PI_CODING_AGENT_DIR",
            "PI_CONFIG_DIR",
            "PI_CODING_AGENT_SESSION_DIR",
            "PI_SESSION_FILE",
            "OMP_AGENT_DIR",
            "OMP_CONFIG_DIR",
            "OMP_CODING_AGENT_DIR",
            "OPENCODE_DB",
            "KIMI_CODE_HOME",
            "KIMI_HOME",
            "GROK_HOME",
            "COPILOT_HOME",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
        ];
        if !ALLOWED_DIR_VARS.contains(&key) {
            return None;
        }
        self.candidate_pids(pane_id, preferred_pid)
            .into_iter()
            .find_map(|pid| self.process_environ_var(pid, key))
    }

    fn effective_home(&self, pane_id: &str, preferred_pid: Option<u64>) -> String {
        self.pane_dir_env_var(pane_id, preferred_pid, "HOME")
            .unwrap_or_else(|| self.home.clone())
    }

    fn resolve_claude(&self, ctx: &EngineResolveContext<'_>) -> DispatchResult<NativeTranscript> {
        let (matched_pid, argv) =
            self.find_engine_process(&ctx.pane.pane_id, "no_claude_process", |a| {
                let candidate = ProcessCandidate {
                    name: a
                        .first()
                        .and_then(|s| Path::new(s).file_name())
                        .and_then(|s| s.to_str())
                        .map(ToString::to_string),
                    argv0: a.first().cloned(),
                    argv: Some(a.to_vec()),
                };
                is_claude_process(&candidate) || is_binary_named(a, &["claude"])
            })?;

        let proc_home = self.effective_home(&ctx.pane.pane_id, matched_pid);
        let mut config_dirs: Vec<PathBuf> = Vec::new();
        if let Some(child_cfg) =
            self.pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "CLAUDE_CONFIG_DIR")
        {
            config_dirs.push(PathBuf::from(child_cfg));
        }
        let mut env_map: std::collections::HashMap<String, String> = std::env::vars().collect();
        env_map.insert("HOME".to_string(), proc_home.clone());
        let default_cfg = PathBuf::from(
            ovis_claude_store::paths::default_claude_config_dir_with_env(&proc_home, &env_map),
        );
        if !config_dirs.contains(&default_cfg) {
            config_dirs.push(default_cfg);
        }
        let host_cfg = PathBuf::from(&self.home).join(".claude");
        if !config_dirs.contains(&host_cfg) {
            config_dirs.push(host_cfg);
        }

        let candidate_pids = self.candidate_pids(&ctx.pane.pane_id, matched_pid);
        let proj_slug = claude_project_dir(ctx.session_cwd);

        // 1. Open FD under any candidate Claude config dir's projects/<slug>/
        for cfg_dir in &config_dirs {
            let proj_dir = cfg_dir.join("projects").join(&proj_slug);
            if let Some(fd_path) = candidate_pids
                .iter()
                .find_map(|&pid| find_open_fd_under(pid, &proj_dir, "jsonl"))
            {
                return Ok(NativeTranscript::Claude {
                    path: fd_path.to_string_lossy().into_owned(),
                    file_identity: None,
                });
            }
        }

        // 2. Explicit CLI args on matched child argv, or validated PID session file, or pane.agent_session
        let pid_session_id = config_dirs.iter().find_map(|cfg_dir| {
            candidate_pids
                .iter()
                .find_map(|&pid| read_claude_pid_session_id(cfg_dir, pid, ctx.session_cwd))
        });
        let sid = claude_attach_args(Some(&argv))
            .map(|a| a.r#ref)
            .or_else(|| {
                extract_flag_or_subcmd_session(&argv, &["--resume", "-r", "--session-id"])
            })
            .or(pid_session_id)
            .or_else(|| ctx.pane.agent_session.as_ref().map(|s| s.value.clone()))
            .ok_or_else(|| ConvDispatcherError::unavailable("no_session_id"))?;
        if !is_session_id(&sid) {
            return Err(ConvDispatcherError::unavailable("invalid_session_id"));
        }

        for cfg_dir in &config_dirs {
            let path = cfg_dir
                .join("projects")
                .join(&proj_slug)
                .join(format!("{sid}.jsonl"));
            if path.is_file() {
                return Ok(NativeTranscript::Claude {
                    path: path.to_string_lossy().into_owned(),
                    file_identity: None,
                });
            }
        }
        Err(ConvDispatcherError::NotStarted {
            session_id: sid.clone(),
            transcript_source: ConversationSource::ClaudeTranscript,
            identity: sid,
        })
    }

    fn codex_tui_start_bounds(&self, pane_id: &str) -> Option<(f64, f64)> {
        let info = self.process_by_pane.get(pane_id)?;
        let mut pids: Vec<u64> = Vec::new();
        for fp in &info.foreground_processes {
            if codex_is_tui_argv(&process_argv(fp)) && !pids.contains(&fp.pid) {
                pids.push(fp.pid);
            }
        }
        if pids.len() != 1 {
            return None;
        }
        let pid = pids[0];
        let host = ProcFsStartHost::default();
        let lower = process_start_lower_bound(pid, &host)?;
        let upper = process_start_upper_bound(pid, &host)?;
        if !lower.is_finite() || !upper.is_finite() {
            return None;
        }
        Some((lower, upper))
    }

    fn pane_has_live_codex_process(&self, pane_id: &str) -> bool {
        if let Some(info) = self.process_by_pane.get(pane_id) {
            if info
                .foreground_processes
                .iter()
                .any(|fp| is_binary_named(&process_argv(fp), &["codex"]))
            {
                return true;
            }
        }
        self.pane_argv(pane_id)
            .is_some_and(|argv| is_binary_named(argv, &["codex"]))
    }

    fn codex_same_cwd_peers(
        &self,
        ctx: &EngineResolveContext<'_>,
        target_cwd: &str,
    ) -> Vec<Option<(f64, f64)>> {
        let mut peers = Vec::new();
        for peer in ctx.panes {
            if peer.pane_id == ctx.pane.pane_id {
                continue;
            }
            let Some(peer_cwd) = peer
                .foreground_cwd
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| peer.cwd.as_deref().filter(|s| !s.trim().is_empty()))
            else {
                continue;
            };
            if !same_cwd(peer_cwd, target_cwd) {
                continue;
            }
            let is_codex = peer.agent.as_deref() == Some("codex")
                || peer.agent_kind.as_deref() == Some("codex")
                || self.pane_has_live_codex_process(&peer.pane_id);
            if !is_codex {
                continue;
            }
            peers.push(self.codex_tui_start_bounds(&peer.pane_id));
        }
        peers
    }

    fn codex_new_session_fallback(
        &self,
        ctx: &EngineResolveContext<'_>,
        codex_homes: &[PathBuf],
    ) -> Option<(PathBuf, PathBuf)> {
        let target_cwd = if !ctx.session_cwd.trim().is_empty() {
            ctx.session_cwd.trim()
        } else {
            ctx.cwd
        };
        if target_cwd.trim().is_empty() {
            return None;
        }
        let (target_lb, target_ub) = self.codex_tui_start_bounds(&ctx.pane.pane_id)?;
        let peers = self.codex_same_cwd_peers(ctx, target_cwd);
        let since_secs = (target_lb / 1000.0).floor() as i64 - 1;
        let mut seen_homes: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        let mut seen_candidates: std::collections::HashSet<PathBuf> =
            std::collections::HashSet::new();
        let mut candidates: Vec<(PathBuf, PathBuf)> = Vec::new();
        for ch in codex_homes {
            let home_key = fs::canonicalize(ch).unwrap_or_else(|_| ch.clone());
            if !seen_homes.insert(home_key) {
                continue;
            }
            let store = FsCodexThreadStore::new(ch.clone());
            if !store.loaded_from_sqlite() {
                continue;
            }
            let schema = store.schema();
            let Ok(rows) = store.list_newer_interactive_in_cwd(target_cwd, since_secs, None)
            else {
                continue;
            };
            if store.settled().is_err() {
                continue;
            }
            for row in rows {
                if row.archived || row.agent_role.is_some() {
                    continue;
                }
                if !is_interactive_source(row.source.as_deref(), schema.has_source) {
                    continue;
                }
                if !same_cwd(&row.cwd, target_cwd) {
                    continue;
                }
                let earliest = thread_created_earliest_ms(&row, schema.has_created_at_ms);
                let latest = thread_created_latest_ms(&row, schema.has_created_at_ms);
                if earliest as f64 <= target_ub {
                    continue;
                }
                if !peers_allow_candidate(&peers, latest) {
                    continue;
                }
                let Ok(Some(canonical)) = ovis_codex_rollout_parser::codex_rollout_path(
                    Path::new(&row.rollout_path),
                    ch,
                ) else {
                    continue;
                };
                if !codex_rollout_matches_session(&canonical, &row.id) {
                    continue;
                }
                if seen_candidates.insert(canonical.clone()) {
                    candidates.push((canonical, ch.clone()));
                }
            }
        }
        if candidates.len() == 1 {
            candidates.pop()
        } else {
            None
        }
    }

    fn pane_codex_private_app_server_socket(
        &self,
        pane_id: &str,
        matched_argv: &[String],
    ) -> Option<PathBuf> {
        if let Some(sock) = extract_private_app_server_unix_socket(matched_argv) {
            return Some(sock);
        }
        if let Some(argv) = self.pane_argv(pane_id)
            && is_binary_named(argv, &["codex"])
            && let Some(sock) = extract_private_app_server_unix_socket(argv)
        {
            return Some(sock);
        }
        if let Some(info) = self.process_by_pane.get(pane_id) {
            for fp in &info.foreground_processes {
                let fp_argv = process_argv(fp);
                if is_binary_named(&fp_argv, &["codex"])
                    && let Some(sock) = extract_private_app_server_unix_socket(&fp_argv)
                {
                    return Some(sock);
                }
            }
        }
        None
    }

    fn argv_listens_on_unix(argv: &[String], sock_path: &Path) -> bool {
        let mut i = 0;
        while i < argv.len() {
            let arg = argv[i].as_str();
            let raw = if arg == "--listen" {
                argv.get(i + 1).map(String::as_str)
            } else {
                arg.strip_prefix("--listen=")
            };
            if let Some(ep) = raw
                && let Some(path_str) = ep.trim().strip_prefix("unix://")
            {
                let candidate = Path::new(path_str.trim());
                if candidate == sock_path
                    || (candidate.exists()
                        && sock_path.exists()
                        && fs::canonicalize(candidate).ok() == fs::canonicalize(sock_path).ok())
                {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    fn is_trusted_private_codex_socket(
        &self,
        sock_path: &Path,
        candidate_pids: &[u64],
    ) -> bool {
        let conventional = sock_path.file_name().and_then(|n| n.to_str()) == Some("codex.sock")
            && sock_path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with("codex-pane-"));
        if conventional {
            return !matches!(
                evaluate_conventional_private_codex_socket(sock_path, unsafe { libc::geteuid() }),
                ConventionalSocketTrust::Rejected
            );
        }
        // Non-conventional socket: only accept if a process in this pane's process tree is the
        // `codex app-server --listen unix://<same path>` owner.
        candidate_pids.iter().any(|&pid| {
            read_proc_cmdline(pid)
                .is_some_and(|argv| Self::argv_listens_on_unix(&argv, sock_path))
        })
    }

    fn find_codex_candidate_for_sid(
        &self,
        sid: &str,
        codex_homes: &[PathBuf],
        pane_cwd: Option<&str>,
    ) -> Option<CodexCandidate> {
        for ch in codex_homes {
            let sessions_dir = ch.join("sessions");
            if let Some(found) = self.binding_cache.find_rollout_for_session(&sessions_dir, sid)
                && let RolloutClassification::Interactive(candidate) =
                    classify_rollout_file(Some(sid), &found, ch, pane_cwd)
            {
                return Some(candidate);
            }
        }
        None
    }

    fn resolve_codex_by_sid(
        &self,
        sid: &str,
        codex_homes: &[PathBuf],
        candidate_pids: &[u64],
    ) -> DispatchResult<NativeTranscript> {
        for ch in codex_homes {
            let sessions_dir = ch.join("sessions");
            let mut open_matches = Vec::new();
            for &pid in candidate_pids {
                for path in find_open_fds_under(pid, &sessions_dir, "jsonl") {
                    if codex_rollout_matches_session(&path, sid) {
                        open_matches.push(path);
                    }
                }
            }
            if let Some(found) = select_latest_rollout(open_matches) {
                return Ok(NativeTranscript::Codex {
                    path: found.to_string_lossy().into_owned(),
                    codex_home: Some(ch.to_string_lossy().into_owned()),
                    file_identity: None,
                });
            }
            if let Some(found) = self.binding_cache.find_rollout_for_session(&sessions_dir, sid) {
                return Ok(NativeTranscript::Codex {
                    path: found.to_string_lossy().into_owned(),
                    codex_home: Some(ch.to_string_lossy().into_owned()),
                    file_identity: None,
                });
            }
        }
        Err(ConvDispatcherError::unavailable("no_session_path"))
    }

    fn codex_transcript_from_proof(
        &self,
        proof: crate::codex_binding::CodexBindingProof,
    ) -> NativeTranscript {
        self.record_proven_codex_session(proof.session_id);
        NativeTranscript::Codex {
            path: proof.rollout_path.to_string_lossy().into_owned(),
            codex_home: Some(proof.codex_home.to_string_lossy().into_owned()),
            file_identity: None,
        }
    }

    fn codex_transcript_from_candidate(candidate: &CodexCandidate) -> NativeTranscript {
        NativeTranscript::Codex {
            path: candidate.rollout_path.to_string_lossy().into_owned(),
            codex_home: Some(candidate.codex_home.to_string_lossy().into_owned()),
            file_identity: None,
        }
    }

    fn resolve_codex(&self, ctx: &EngineResolveContext<'_>) -> DispatchResult<NativeTranscript> {
        let (matched_pid, argv) =
            self.find_engine_process(&ctx.pane.pane_id, "no_codex_process", |a| {
                is_binary_named(a, &["codex"])
            })?;

        let proc_home = self.effective_home(&ctx.pane.pane_id, matched_pid);
        let mut codex_homes: Vec<PathBuf> = Vec::new();
        if let Some(child_ch) =
            self.pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "CODEX_HOME")
        {
            codex_homes.push(PathBuf::from(child_ch));
        }
        let ctx_or_default = ctx
            .codex_home
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let env_codex = std::env::var("CODEX_HOME").ok();
                ovis_codex_rollout_parser::paths::default_codex_home_with(
                    env_codex.as_deref(),
                    Some(Path::new(&proc_home)),
                )
            });
        if !codex_homes.contains(&ctx_or_default) {
            codex_homes.push(ctx_or_default);
        }
        let host_codex = PathBuf::from(&self.home).join(".codex");
        if !codex_homes.contains(&host_codex) {
            codex_homes.push(host_codex);
        }

        let target_cwd = if !ctx.session_cwd.trim().is_empty() {
            ctx.session_cwd.trim()
        } else {
            ctx.cwd
        };
        let candidate_pids = self.candidate_pids(&ctx.pane.pane_id, matched_pid);
        let label_conflict = self
            .agent_session_label_conflicts
            .contains(&ctx.pane.pane_id);
        let pane_sid = ctx
            .pane
            .agent_session
            .as_ref()
            .map(|s| s.value.trim())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let argv_sid = self.pane_codex_argv_session(&ctx.pane.pane_id, &argv);
        let sid = pane_sid.or(argv_sid);

        // Collect live open rollout `.jsonl` fds held by this pane's Codex process tree.
        let mut open_candidates: Vec<CodexCandidate> = Vec::new();
        let mut unresolved_open: usize = 0;
        let mut seen_open: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        for ch in &codex_homes {
            let sessions_dir = ch.join("sessions");
            for &pid in &candidate_pids {
                for path in find_open_fds_under(pid, &sessions_dir, "jsonl") {
                    let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if !seen_open.insert(key) {
                        continue;
                    }
                    match classify_rollout_file(None, &path, ch, Some(target_cwd)) {
                        RolloutClassification::Interactive(candidate) => {
                            open_candidates.push(candidate);
                        }
                        RolloutClassification::NonInteractive => {}
                        RolloutClassification::Unresolved => unresolved_open += 1,
                    }
                }
            }
        }
        open_candidates = crate::codex_binding::dedup_candidates(&open_candidates);

        // Query private per-pane `codex app-server` (`--remote unix://<sock>`) when present
        // and verified as owned by this pane rather than a shared socket.
        let raw_private_sock = self.pane_codex_private_app_server_socket(&ctx.pane.pane_id, &argv);
        let private_sock = raw_private_sock
            .filter(|sock| self.is_trusted_private_codex_socket(sock, &candidate_pids));

        if let Some(sock_path) = private_sock.as_deref() {
            let query = {
                let binding_cache = &self.binding_cache;
                let homes = &codex_homes;
                let mut needs_thread_read = |thread_id: &str| -> bool {
                    !homes.iter().any(|ch| {
                        binding_cache
                            .find_rollout_for_session_cached(&ch.join("sessions"), thread_id)
                            .is_some()
                    })
                };
                binding_cache.query_loaded_threads_resolved(
                    sock_path,
                    PRIVATE_APP_SERVER_TIMEOUT,
                    &mut needs_thread_read,
                )
            };
            let loaded = match query {
                Ok(loaded) if !loaded.ids.is_empty() => loaded,
                Ok(_) => return Err(ConvDispatcherError::unavailable("no_session_path")),
                Err(_) => return Err(ConvDispatcherError::unavailable("no_session_path")),
            };
            let mut app_server_candidates: Vec<CodexCandidate> = Vec::new();
            let mut unresolved_app_server: usize = 0;
            for index in 0..loaded.ids.len() {
                let thread_id = loaded.ids[index].clone();
                let read_outcome = loaded
                    .thread_reads
                    .get(&thread_id_cache_key(&thread_id));
                // Ephemeral / non-interactive metadata or stale "thread not loaded" ids are
                // ignored; interactive threads whose rollout is missing still fail closed below.
                if matches!(read_outcome, Some(ThreadReadOutcome::StaleNotLoaded)) {
                    continue;
                }
                if let Some(ThreadReadOutcome::Thread(thread)) = read_outcome
                    && classify_thread_read_metadata(thread) == ThreadReadKind::NonInteractive
                {
                    continue;
                }
                let mut classification = RolloutClassification::Unresolved;
                for ch in &codex_homes {
                    let sessions_dir = ch.join("sessions");
                    let Some(found) =
                        self.binding_cache.find_rollout_for_session(&sessions_dir, &thread_id)
                    else {
                        continue;
                    };
                    classification =
                        classify_rollout_file(Some(&thread_id), &found, ch, Some(target_cwd));
                    if !matches!(classification, RolloutClassification::Unresolved) {
                        break;
                    }
                }
                match classification {
                    RolloutClassification::Interactive(candidate) => {
                        app_server_candidates.push(candidate);
                    }
                    RolloutClassification::NonInteractive => {}
                    RolloutClassification::Unresolved => unresolved_app_server += 1,
                }
            }
            if unresolved_open > 0 || unresolved_app_server > 0 {
                return Err(ConvDispatcherError::unavailable("no_session_path"));
            }
            let evidence = CodexBindingEvidence {
                open_candidates,
                app_server_candidates,
                unresolved_open,
                unresolved_app_server,
            };
            return match decide_codex_binding_with_evidence(
                &evidence,
                self.screen_text.as_deref(),
            ) {
                CodexBindingOutcome::Proven(proof) => {
                    Ok(self.codex_transcript_from_proof(proof))
                }
                CodexBindingOutcome::Ambiguous { needs_screen, .. } => {
                    if needs_screen {
                        self.record_codex_needs_screen();
                    }
                    Err(ConvDispatcherError::unavailable("no_session_path"))
                }
                CodexBindingOutcome::NoLiveEvidence => {
                    Err(ConvDispatcherError::unavailable("no_session_path"))
                }
            };
        }

        // Legacy / non-private-app-server path.
        if label_conflict && open_candidates.is_empty() && unresolved_open == 0 {
            // H1: conflicting stale labels with no live proof must fail closed, even when argv has
            // a stale resume hint.
            return Err(ConvDispatcherError::unavailable("no_session_path"));
        }
        if let Some(sid) = sid.as_deref() {
            if unresolved_open > 0 {
                return Err(ConvDispatcherError::unavailable("no_session_path"));
            }
            // F4: legacy label/argv branches must never return a stale session without first
            // checking the visible screen. A fresh `/new` start screen fails closed; an unseen
            // screen triggers the caller's terminal.read retry instead of returning the old id.
            match self.screen_text.as_deref() {
                None => {
                    self.record_codex_needs_screen();
                    return Err(ConvDispatcherError::unavailable("no_session_path"));
                }
                Some(screen) if codex_start_screen_unused(screen) => {
                    return Err(ConvDispatcherError::unavailable("no_session_path"));
                }
                Some(_) => {}
            }
            if open_candidates.is_empty() {
                return self.resolve_codex_by_sid(sid, &codex_homes, &candidate_pids);
            }
            if open_candidates.len() == 1
                && open_candidates[0].session_id.eq_ignore_ascii_case(sid)
            {
                let candidate = &open_candidates[0];
                if label_conflict {
                    self.record_proven_codex_session(candidate.session_id.clone());
                }
                return Ok(Self::codex_transcript_from_candidate(candidate));
            }
            // Live open rollout fd(s) conflict with (or are not uniquely covered by) the old
            // label/argv hint: require visible screen to prove a unique session, else fail closed.
            let mut candidates = open_candidates.clone();
            if let Some(candidate) =
                self.find_codex_candidate_for_sid(sid, &codex_homes, Some(target_cwd))
                && !candidates
                    .iter()
                    .any(|c| c.session_id.eq_ignore_ascii_case(&candidate.session_id))
            {
                candidates.push(candidate);
            }
            return match self.screen_text.as_deref() {
                Some(screen) => {
                    let outcome = if candidates.len() == 1 {
                        if codex_start_screen_unused(screen) {
                            CodexBindingOutcome::Ambiguous {
                                reason: "unused_start_screen",
                                needs_screen: false,
                            }
                        } else if screen_matches_single_candidate(screen, &candidates[0]) {
                            let c = &candidates[0];
                            let proof = crate::codex_binding::CodexBindingProof {
                                session_id: c.session_id.clone(),
                                rollout_path: c.rollout_path.clone(),
                                codex_home: c.codex_home.clone(),
                                source: crate::codex_binding::CodexEvidenceSource::ScreenMatchedCandidate,
                            };
                            CodexBindingOutcome::Proven(proof)
                        } else {
                            CodexBindingOutcome::Ambiguous {
                                reason: "conflicting_live_evidence",
                                needs_screen: false,
                            }
                        }
                    } else {
                        decide_codex_binding(&candidates, &[], Some(screen))
                    };
                    match outcome {
                        CodexBindingOutcome::Proven(proof) => {
                            Ok(self.codex_transcript_from_proof(proof))
                        }
                        CodexBindingOutcome::Ambiguous { needs_screen, .. } => {
                            if needs_screen {
                                self.record_codex_needs_screen();
                            }
                            Err(ConvDispatcherError::unavailable("no_session_path"))
                        }
                        CodexBindingOutcome::NoLiveEvidence => {
                            Err(ConvDispatcherError::unavailable("no_session_path"))
                        }
                    }
                }
                None => {
                    self.record_codex_needs_screen();
                    Err(ConvDispatcherError::unavailable("no_session_path"))
                }
            };
        }

        // Without an explicit label/argv, require live proof (unique open fd or screen-matched
        // multi-fd) before falling back to single-candidate time-bound resolution.
        if unresolved_open > 0 {
            return Err(ConvDispatcherError::unavailable("no_session_path"));
        }
        match decide_codex_binding(&open_candidates, &[], self.screen_text.as_deref()) {
            CodexBindingOutcome::Proven(proof) => {
                return Ok(self.codex_transcript_from_proof(proof));
            }
            CodexBindingOutcome::Ambiguous {
                reason: "unused_start_screen" | "conflicting_live_evidence",
                needs_screen,
            } => {
                if needs_screen {
                    self.record_codex_needs_screen();
                }
                return Err(ConvDispatcherError::unavailable("no_session_path"));
            }
            CodexBindingOutcome::Ambiguous { needs_screen, .. } => {
                if needs_screen {
                    self.record_codex_needs_screen();
                }
            }
            CodexBindingOutcome::NoLiveEvidence => {}
        }

        if label_conflict {
            return Err(ConvDispatcherError::unavailable("no_session_path"));
        }
        if let Some((found, ch)) = self.codex_new_session_fallback(ctx, &codex_homes) {
            return Ok(NativeTranscript::Codex {
                path: found.to_string_lossy().into_owned(),
                codex_home: Some(ch.to_string_lossy().into_owned()),
                file_identity: None,
            });
        }
        Err(ConvDispatcherError::unavailable("no_session_path"))
    }

    fn resolve_pi(&self, ctx: &EngineResolveContext<'_>) -> DispatchResult<NativeTranscript> {
        let (matched_pid, argv) =
            self.find_engine_process(&ctx.pane.pane_id, "no_pi_process", |a| {
                is_binary_named(a, &["pi"]) || a.iter().any(|s| s.contains("pi-bridge"))
            })?;
        let proc_home = self.effective_home(&ctx.pane.pane_id, matched_pid);
        let pi_env = self
            .pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "PI_CODING_AGENT_DIR")
            .or_else(|| self.pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "PI_CONFIG_DIR"))
            .or_else(|| std::env::var("PI_CODING_AGENT_DIR").ok());
        let agent_dir = ovis_pi_codex_readers::pi_models::pi_agent_dir(
            pi_env.as_deref(),
            Path::new(&proc_home),
        );
        let mut session_dirs = Vec::new();
        if let Some(sdir) =
            self.pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "PI_CODING_AGENT_SESSION_DIR")
        {
            session_dirs.push(PathBuf::from(sdir));
        }
        let default_sessions = agent_dir.join("sessions");
        if !session_dirs.contains(&default_sessions) {
            session_dirs.push(default_sessions);
        }
        for pid in self.candidate_pids(&ctx.pane.pane_id, matched_pid) {
            if let Some(path) = query_pi_bridge_session_file(&agent_dir, pid)
                .or_else(|| self.process_environ_var(pid, "PI_SESSION_FILE").map(PathBuf::from))
                .filter(|p| p.is_file())
            {
                return Ok(NativeTranscript::Pi {
                    path: path.to_string_lossy().into_owned(),
                    agent_dir: Some(agent_dir.to_string_lossy().into_owned()),
                    file_identity: None,
                });
            }
            for sdir in &session_dirs {
                if let Some(found) = find_open_fd_under(pid, sdir, "jsonl") {
                    return Ok(NativeTranscript::Pi {
                        path: found.to_string_lossy().into_owned(),
                        agent_dir: Some(agent_dir.to_string_lossy().into_owned()),
                        file_identity: None,
                    });
                }
            }
        }
        let sid = extract_flag_or_subcmd_session(&argv, &["--session", "-s", "--resume"])
            .or_else(|| ctx.pane.agent_session.as_ref().map(|s| s.value.clone()));
        if let Some(sid) = sid.as_deref() {
            for sdir in &session_dirs {
                if let Some(found) = find_file_containing(sdir, sid, "jsonl") {
                    return Ok(NativeTranscript::Pi {
                        path: found.to_string_lossy().into_owned(),
                        agent_dir: Some(agent_dir.to_string_lossy().into_owned()),
                        file_identity: None,
                    });
                }
            }
        }

        // Fallback: Pi CLI closes its `.jsonl` handle after writing and may be launched without
        // `--session`, so derive the cwd-encoded session directory (`--<cwd-with-dashes>--`) and
        // bind only a fresh, unclaimed candidate from this pane's own startup window.
        let target_cwd = ctx.session_cwd.trim().trim_end_matches('/');
        let target_cwd = if target_cwd.is_empty() {
            "/"
        } else {
            target_cwd
        };
        let created_ms = matched_pid
            .and_then(read_proc_start_ms)
            .ok_or_else(|| ConvDispatcherError::unavailable("no_session_path"))?;
        let min_mtime_ms = created_ms.saturating_sub(5_000).max(0) as u64;
        let mut claimed_paths: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        let mut claimed_sids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut unbound_siblings = 0usize;
        for other in ctx.panes {
            if other.pane_id == ctx.pane.pane_id {
                continue;
            }
            let other_pi = self
                .find_engine_process(&other.pane_id, "no_pi_process", |a| {
                    is_binary_named(a, &["pi"]) || a.iter().any(|s| s.contains("pi-bridge"))
                })
                .ok();
            let other_is_pi = other_pi.is_some()
                || other.agent.as_deref() == Some("pi")
                || other.agent_kind.as_deref() == Some("pi");
            if !other_is_pi {
                continue;
            }
            let mut other_has_evidence = false;
            if let Some((_, other_argv)) = other_pi.as_ref() {
                if let Some(csid) =
                    extract_flag_or_subcmd_session(other_argv, &["--session", "-s", "--resume"])
                {
                    other_has_evidence = true;
                    record_pi_claimed_session(&csid, &mut claimed_paths, &mut claimed_sids);
                }
            }
            if let Some(agent_sess) = other.agent_session.as_ref() {
                if !agent_sess.value.trim().is_empty() {
                    other_has_evidence = true;
                    record_pi_claimed_session(
                        &agent_sess.value,
                        &mut claimed_paths,
                        &mut claimed_sids,
                    );
                }
            }
            let other_pids = self.candidate_pids(
                &other.pane_id,
                other_pi.as_ref().and_then(|(pid, _)| *pid),
            );
            for pid in other_pids {
                if let Some(env_file) = self.process_environ_var(pid, "PI_SESSION_FILE") {
                    let p = PathBuf::from(&env_file);
                    if p.is_file() {
                        other_has_evidence = true;
                        claimed_paths.insert(normalize_pi_claim_path(&p));
                    }
                    record_pi_claimed_session(&env_file, &mut claimed_paths, &mut claimed_sids);
                }
                for p in collect_open_fd_jsonl_paths(pid) {
                    if path_under_any_dir(&p, &session_dirs) {
                        other_has_evidence = true;
                        claimed_paths.insert(normalize_pi_claim_path(&p));
                    }
                }
            }
            if !other_has_evidence {
                let other_cwd_raw = other
                    .foreground_cwd
                    .as_deref()
                    .or(other.cwd.as_deref())
                    .unwrap_or("")
                    .trim();
                let other_cwd = other_cwd_raw.trim_end_matches('/');
                let other_cwd = if other_cwd.is_empty() {
                    "/"
                } else {
                    other_cwd
                };
                if other_cwd == target_cwd {
                    unbound_siblings += 1;
                }
            }
        }
        if unbound_siblings > 0 {
            return Err(ConvDispatcherError::unavailable("no_session_path"));
        }
        if let Some(found) = find_recent_pi_cwd_session(
            &session_dirs,
            target_cwd,
            min_mtime_ms,
            &claimed_paths,
            &claimed_sids,
        ) {
            return Ok(NativeTranscript::Pi {
                path: found.to_string_lossy().into_owned(),
                agent_dir: Some(agent_dir.to_string_lossy().into_owned()),
                file_identity: None,
            });
        }
        Err(ConvDispatcherError::unavailable("no_session_path"))
    }

    fn resolve_omp(&self, ctx: &EngineResolveContext<'_>) -> DispatchResult<NativeTranscript> {
        let (matched_pid, argv) =
            self.find_engine_process(&ctx.pane.pane_id, "no_omp_process", |a| {
                is_binary_named(a, &["omp"])
            })?;
        let proc_home = self.effective_home(&ctx.pane.pane_id, matched_pid);
        let omp_env = self
            .pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "OMP_CODING_AGENT_DIR")
            .or_else(|| self.pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "OMP_AGENT_DIR"))
            .or_else(|| self.pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "OMP_CONFIG_DIR"));
        let base = ovis_pi_omp_stores::omp::omp_config_dir(&argv, None, &proc_home)
            .map(PathBuf::from)
            .or_else(|| omp_env.map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(&proc_home).join(".omp").join("agent"));
        let xdg_data_home = self
            .pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(&proc_home).join(".local").join("share"));
        let mut session_dirs = vec![base.join("sessions")];
        let xdg_sessions = xdg_data_home.join("omp").join("sessions");
        if !session_dirs.contains(&xdg_sessions) {
            session_dirs.push(xdg_sessions);
        }
        let mut lock_dirs: Vec<PathBuf> = Vec::new();
        if let Some(parent) = base.parent() {
            lock_dirs.push(parent.join("run").join("session-owners"));
        }
        for d in [
            base.join("run").join("session-owners"),
            PathBuf::from(&proc_home)
                .join(".omp")
                .join("run")
                .join("session-owners"),
        ] {
            if !lock_dirs.contains(&d) {
                lock_dirs.push(d);
            }
        }

        let candidate_pids = self.candidate_pids(&ctx.pane.pane_id, matched_pid);
        for &pid in &candidate_pids {
            for sdir in &session_dirs {
                if let Some(found) = find_open_fd_under(pid, sdir, "jsonl") {
                    return Ok(NativeTranscript::Omp {
                        path: found.to_string_lossy().into_owned(),
                        blobs: Some(base.join("blobs").to_string_lossy().into_owned()),
                        file_identity: None,
                    });
                }
            }
        }

        // Real OMP holds an open FD on `<omp_root>/run/session-owners/<sid>.lock` rather than the `.jsonl`.
        let lock_sid = candidate_pids.iter().find_map(|&pid| {
            lock_dirs.iter().find_map(|ldir| {
                let lock_path = find_open_fd_under(pid, ldir, "lock")?;
                lock_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            })
        });
        if let Some(sid) = lock_sid {
            for sdir in &session_dirs {
                if let Some(found) = find_file_containing(sdir, &sid, "jsonl") {
                    return Ok(NativeTranscript::Omp {
                        path: found.to_string_lossy().into_owned(),
                        blobs: Some(base.join("blobs").to_string_lossy().into_owned()),
                        file_identity: None,
                    });
                }
            }
            // Active lock exists for a brand-new 0-turn session not flushed to disk yet: never crosstalk.
            return Err(ConvDispatcherError::unavailable("no_session_path"));
        }

        let sid = extract_flag_or_subcmd_session(&argv, &["--session", "-s", "--resume"])
            .or_else(|| ctx.pane.agent_session.as_ref().map(|s| s.value.clone()))
            .ok_or_else(|| ConvDispatcherError::unavailable("no_session_path"))?;
        for sdir in &session_dirs {
            if let Some(found) = find_file_containing(sdir, &sid, "jsonl") {
                return Ok(NativeTranscript::Omp {
                    path: found.to_string_lossy().into_owned(),
                    blobs: Some(base.join("blobs").to_string_lossy().into_owned()),
                    file_identity: None,
                });
            }
        }
        Err(ConvDispatcherError::unavailable("no_session_path"))
    }

    fn resolve_grok(&self, ctx: &EngineResolveContext<'_>) -> DispatchResult<NativeTranscript> {
        let (matched_pid, argv) =
            self.find_engine_process(&ctx.pane.pane_id, "no_grok_process", |a| {
                is_binary_named(a, &["grok"])
            })?;
        let sid = extract_flag_or_subcmd_session(&argv, &["--session", "--resume"])
            .or_else(|| ctx.pane.agent_session.as_ref().map(|s| s.value.clone()))
            .ok_or_else(|| ConvDispatcherError::unavailable("no_session_path"))?;
        let proc_home = self.effective_home(&ctx.pane.pane_id, matched_pid);
        let grok_home = self
            .pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "GROK_HOME")
            .map(PathBuf::from)
            .or_else(|| ctx.grok_home.map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(&proc_home).join(".grok"));
        if let Some(found) = find_file_containing(&grok_home.join("sessions"), &sid, "jsonl") {
            Ok(NativeTranscript::Grok {
                path: found.to_string_lossy().into_owned(),
            })
        } else {
            Err(ConvDispatcherError::unavailable("no_session_path"))
        }
    }

    fn resolve_kimi(&self, ctx: &EngineResolveContext<'_>) -> DispatchResult<NativeTranscript> {
        let (matched_pid, argv) =
            self.find_engine_process(&ctx.pane.pane_id, "no_kimi_process", |a| {
                is_binary_named(a, &["kimi", "kimi-code"])
            })?;
        let proc_home = self.effective_home(&ctx.pane.pane_id, matched_pid);
        let mut kimi_bases: Vec<PathBuf> = Vec::new();
        for key in ["KIMI_CODE_HOME", "KIMI_HOME"] {
            if let Some(kh) = self.pane_dir_env_var(&ctx.pane.pane_id, matched_pid, key) {
                let p = PathBuf::from(kh);
                if !kimi_bases.contains(&p) {
                    kimi_bases.push(p);
                }
            }
        }
        for rel in [".kimi-code", ".kimi"] {
            let p = PathBuf::from(&proc_home).join(rel);
            if !kimi_bases.contains(&p) {
                kimi_bases.push(p);
            }
        }
        let candidate_pids = self.candidate_pids(&ctx.pane.pane_id, matched_pid);
        for &pid in &candidate_pids {
            for base in &kimi_bases {
                if let Some(found) = find_open_fd_under(pid, &base.join("sessions"), "jsonl") {
                    return Ok(NativeTranscript::Kimi {
                        path: found.to_string_lossy().into_owned(),
                        owner: Some(ctx.pane.pane_id.clone()),
                    });
                }
            }
        }
        // 1) New Kimi CLI presence/<pid>-*.json under <kimi_root>/sessions/*/*/presence/
        // 2) Legacy Kimi CLI locks/sessions/<sid>.lock under <kimi_root>/locks/sessions/
        for base in &kimi_bases {
            if let Some(found) =
                find_kimi_wire_by_presence(&base.join("sessions"), &candidate_pids)
                    .or_else(|| find_kimi_wire_by_lock(base, &candidate_pids))
            {
                return Ok(NativeTranscript::Kimi {
                    path: found.to_string_lossy().into_owned(),
                    owner: Some(ctx.pane.pane_id.clone()),
                });
            }
        }
        let sid = extract_flag_or_subcmd_session(&argv, &["--session", "--resume", "-s"])
            .or_else(|| ctx.pane.agent_session.as_ref().map(|s| s.value.clone()))
            .ok_or_else(|| ConvDispatcherError::unavailable("no_session_path"))?;
        for base in &kimi_bases {
            if let Some(found) = find_file_containing(&base.join("sessions"), &sid, "jsonl") {
                return Ok(NativeTranscript::Kimi {
                    path: found.to_string_lossy().into_owned(),
                    owner: Some(ctx.pane.pane_id.clone()),
                });
            }
        }
        Err(ConvDispatcherError::unavailable("no_session_path"))
    }

    fn resolve_agy(&self, ctx: &EngineResolveContext<'_>) -> DispatchResult<NativeTranscript> {
        let (matched_pid, argv) =
            self.find_engine_process(&ctx.pane.pane_id, "no_agy_process", |a| {
                is_binary_named(a, &["agy", "antigravity", "antigravity-cli"])
            })?;
        let candidate_pids = self.candidate_pids(&ctx.pane.pane_id, matched_pid);
        let proc_home = self.effective_home(&ctx.pane.pane_id, matched_pid);
        let agy_root_default = PathBuf::from(&proc_home)
            .join(".gemini")
            .join("antigravity-cli");
        let lock_hit = candidate_pids.iter().find_map(|&pid| {
            let lock_path = find_open_fd_under(pid, &agy_root_default.join("presence"), "lock")
                .or_else(|| {
                    let fd_dir = PathBuf::from(format!("/proc/{pid}/fd"));
                    fs::read_dir(fd_dir).ok()?.flatten().find_map(|entry| {
                        let target = fs::read_link(entry.path()).ok()?;
                        if target.extension().and_then(|e| e.to_str()) == Some("lock")
                            && target
                                .parent()
                                .and_then(|d| d.file_name())
                                .and_then(|n| n.to_str())
                                == Some("presence")
                        {
                            Some(target)
                        } else {
                            None
                        }
                    })
                })?;
            let sid = lock_path.file_stem()?.to_str()?.to_string();
            if !is_session_id(&sid) {
                return None;
            }
            let root = lock_path.parent()?.parent()?.to_path_buf();
            Some((pid, root, sid))
        });

        let (pid_found, agy_root, sid) = if let Some(hit) = lock_hit {
            hit
        } else {
            let sid = extract_flag_or_subcmd_session(&argv, &["--resume", "--conversation", "-c"])
                .or_else(|| ctx.pane.agent_session.as_ref().map(|s| s.value.clone()))
                .ok_or_else(|| ConvDispatcherError::unavailable("no_session_path"))?;
            let pid = matched_pid.unwrap_or(0);
            (pid, agy_root_default, sid)
        };

        let logs_dir = agy_root
            .join("brain")
            .join(&sid)
            .join(".system_generated")
            .join("logs");
        let full = logs_dir.join("transcript_full.jsonl");
        let compact = logs_dir.join("transcript.jsonl");
        let candidate = if full.is_file() {
            full
        } else if compact.is_file() {
            compact
        } else {
            return Err(ConvDispatcherError::NotStarted {
                session_id: sid.clone(),
                transcript_source: ConversationSource::AgyTranscript,
                identity: sid,
            });
        };
        Ok(NativeTranscript::Agy {
            path: candidate.to_string_lossy().into_owned(),
            store: ovis_conv_dispatcher::AgyStoreRef {
                path: candidate.to_string_lossy().into_owned(),
                session: sid,
                pid: pid_found as u32,
                started: 0,
            },
        })
    }

    fn resolve_copilot(&self, ctx: &EngineResolveContext<'_>) -> DispatchResult<NativeTranscript> {
        let (matched_pid, argv) =
            self.find_engine_process(&ctx.pane.pane_id, "no_copilot_process", |a| {
                is_binary_named(a, &["copilot", "gh"])
            })?;
        let sid = extract_flag_or_subcmd_session(&argv, &["--resume", "--session"])
            .or_else(|| ctx.pane.agent_session.as_ref().map(|s| s.value.clone()))
            .ok_or_else(|| ConvDispatcherError::unavailable("no_session_path"))?;
        let proc_home = self.effective_home(&ctx.pane.pane_id, matched_pid);
        let copilot_home = self
            .pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "COPILOT_HOME")
            .or_else(|| {
                std::env::var("COPILOT_HOME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(&proc_home).join(".copilot"));
        let direct = copilot_home
            .join("session-state")
            .join(&sid)
            .join("events.jsonl");
        let file = if direct.is_file() {
            Some(direct)
        } else {
            find_file_containing(&copilot_home, &sid, "jsonl")
        };
        if let Some(file) = file {
            Ok(NativeTranscript::Copilot {
                path: file.to_string_lossy().into_owned(),
                session: sid,
            })
        } else {
            Err(ConvDispatcherError::unavailable("no_session_path"))
        }
    }

    fn resolve_devin(&self, ctx: &EngineResolveContext<'_>) -> DispatchResult<NativeTranscript> {
        let (_matched_pid, argv) =
            self.find_engine_process(&ctx.pane.pane_id, "no_devin_process", is_devin_process)?;
        let sid = extract_flag_or_subcmd_session(&argv, &["--resume", "--session", "-r"])
            .or_else(|| ctx.pane.agent_session.as_ref().map(|s| s.value.clone()))
            .ok_or_else(|| ConvDispatcherError::unavailable("no_session_path"))?;
        let db = default_devin_db_path();
        if Path::new(&db).is_file() {
            Ok(NativeTranscript::Devin {
                path: db,
                session: sid,
            })
        } else {
            Err(ConvDispatcherError::unavailable("no_session_path"))
        }
    }

    fn resolve_muse(&self, ctx: &EngineResolveContext<'_>) -> DispatchResult<NativeTranscript> {
        let (_matched_pid, argv) =
            self.find_engine_process(&ctx.pane.pane_id, "no_muse_process", |a| {
                a.first().map(String::as_str).is_some_and(is_muse_executable)
            })?;
        let sid = extract_flag_or_subcmd_session(&argv, &["--resume", "--session"])
            .or_else(|| ctx.pane.agent_session.as_ref().map(|s| s.value.clone()))
            .ok_or_else(|| ConvDispatcherError::unavailable("no_session_path"))?;
        let data_dir = default_muse_data();
        if let Some(found) = find_file_containing(Path::new(&data_dir), &sid, "jsonl") {
            Ok(NativeTranscript::Muse {
                path: found.to_string_lossy().into_owned(),
                session: sid,
            })
        } else {
            Err(ConvDispatcherError::unavailable("no_session_path"))
        }
    }

    fn resolve_opencode(&self, ctx: &EngineResolveContext<'_>) -> DispatchResult<NativeTranscript> {
        let (matched_pid, argv) =
            self.find_engine_process(&ctx.pane.pane_id, "no_opencode_process", |a| {
                is_binary_named(a, &["opencode"])
            })?;
        let proc_home = self.effective_home(&ctx.pane.pane_id, matched_pid);
        let db = ctx
            .opencode_db
            .filter(|p| !p.trim().is_empty() && p.trim() != ":memory:")
            .map(PathBuf::from)
            .or_else(|| {
                self.pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "OPENCODE_DB")
                    .filter(|p| p.trim() != ":memory:")
                    .map(PathBuf::from)
            })
            .or_else(|| {
                self.pane_dir_env_var(&ctx.pane.pane_id, matched_pid, "XDG_DATA_HOME")
                    .map(|xdg| PathBuf::from(xdg).join("opencode").join("opencode.db"))
            })
            .unwrap_or_else(|| {
                PathBuf::from(&proc_home)
                    .join(".local")
                    .join("share")
                    .join("opencode")
                    .join("opencode.db")
            });
        if !db.is_file() {
            return Err(ConvDispatcherError::unavailable("no_session_path"));
        }

        let explicit_agent_session = |pane: &HerdrPane| -> Option<String> {
            pane.agent_session
                .as_ref()
                .filter(|s| {
                    matches!(
                        s.source.as_str(),
                        "herdr:opencode" | "herdr:opencode:last-seen" | "herdr"
                    ) && !s.value.trim().is_empty()
                })
                .map(|s| s.value.clone())
        };

        if let Some(sid) = extract_flag_or_subcmd_session(&argv, &["--session", "-s", "--resume"])
            .or_else(|| explicit_agent_session(ctx.pane))
        {
            return Ok(NativeTranscript::Opencode {
                path: db.to_string_lossy().into_owned(),
                session: sid,
            });
        }

        // Strict anti-crosstalk fallback: NEVER blindly attach to historical/subcli rows.
        // Require exact process start time (`proc_start_ms`), no other unbound opencode pane
        // sharing the same cwd, and exclude sessions explicitly claimed by sibling panes.
        let proc_start_ms = matched_pid
            .and_then(read_proc_start_ms)
            .ok_or_else(|| ConvDispatcherError::unavailable("no_session_id"))?;
        let norm_dir = |s: &str| {
            let trimmed = s.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                "/".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let target_cwd = norm_dir(ctx.session_cwd);
        let mut claimed_sids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut unbound_siblings = 0usize;
        for other in ctx.panes {
            if other.pane_id == ctx.pane.pane_id {
                continue;
            }
            let other_opencode = self
                .find_engine_process(&other.pane_id, "no_opencode_process", |a| {
                    is_binary_named(a, &["opencode"])
                })
                .ok();
            let other_is_opencode = other_opencode.is_some()
                || other.agent.as_deref() == Some("opencode")
                || other.agent_kind.as_deref() == Some("opencode");
            if !other_is_opencode {
                continue;
            }
            let other_explicit = other_opencode
                .as_ref()
                .and_then(|(_, a)| {
                    extract_flag_or_subcmd_session(a, &["--session", "-s", "--resume"])
                })
                .or_else(|| explicit_agent_session(other));
            if let Some(csid) = other_explicit {
                claimed_sids.insert(csid);
            } else {
                let other_cwd = other
                    .foreground_cwd
                    .as_deref()
                    .or(other.cwd.as_deref())
                    .map(&norm_dir);
                if other_cwd.as_deref() == Some(target_cwd.as_str()) {
                    unbound_siblings += 1;
                }
            }
        }
        if unbound_siblings > 0 {
            return Err(ConvDispatcherError::unavailable("no_session_id"));
        }

        let min_created_ms = proc_start_ms.saturating_sub(5_000);
        let sid =
            lookup_opencode_session_by_cwd(&db, ctx.session_cwd, min_created_ms, &claimed_sids)
                .ok_or_else(|| ConvDispatcherError::unavailable("no_session_id"))?;
        Ok(NativeTranscript::Opencode {
            path: db.to_string_lossy().into_owned(),
            session: sid,
        })
    }
}

impl ProcessProbe for HerdrPaneRuntime {
    fn pane_process_info(&self, pane_id: &str) -> Option<PaneProcessInfo> {
        self.process_by_pane.get(pane_id).cloned()
    }

    fn foreground_capability(&self) -> ForegroundCapability {
        ForegroundCapability::Leader
    }

    fn process_environ(&self, pid: u64) -> Option<Vec<String>> {
        RealOsProcessProbe::new().read_environ(pid)
    }
}

impl PaneRuntime for HerdrPaneRuntime {
    fn herdr_socket_path(&self) -> String {
        self.herdr_socket.clone()
    }

    fn user_home(&self) -> String {
        self.home.clone()
    }

    fn session_snapshot(&self) -> DispatchResult<SessionSnapshot> {
        Ok(self.snapshot.clone())
    }

    fn agy_projection(&self, path: &Path) -> Option<ovis_conv_dispatcher::AgyProjection> {
        ovis_conv_dispatcher::build_agy_projection(path, None, None).ok()
    }

    fn agy_store(&self, pane: &HerdrPane) -> Option<ovis_conv_dispatcher::AgyStoreRef> {
        let cwd = pane.cwd.as_deref().unwrap_or("");
        let session_cwd = pane
            .foreground_cwd
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(cwd);
        let ctx = EngineResolveContext {
            pane,
            cwd,
            session_cwd,
            panes: &self.snapshot.panes,
            codex_home: None,
            opencode_db: None,
            grok_home: None,
            known_processes: None,
            agy_history_id: None,
            fresh_kimi: false,
            kimi_fresh_after: None,
        };
        match self.resolve_agy(&ctx) {
            Ok(NativeTranscript::Agy { store, .. }) => Some(store),
            _ => None,
        }
    }

    fn resolve_engine(
        &self,
        engine: SupportedEngine,
        ctx: &EngineResolveContext<'_>,
    ) -> DispatchResult<NativeTranscript> {
        match engine {
            SupportedEngine::Claude => self.resolve_claude(ctx),
            SupportedEngine::Codex => self.resolve_codex(ctx),
            SupportedEngine::Pi => self.resolve_pi(ctx),
            SupportedEngine::Omp => self.resolve_omp(ctx),
            SupportedEngine::Grok => self.resolve_grok(ctx),
            SupportedEngine::Kimi => self.resolve_kimi(ctx),
            SupportedEngine::Agy => self.resolve_agy(ctx),
            SupportedEngine::Copilot => self.resolve_copilot(ctx),
            SupportedEngine::Devin => self.resolve_devin(ctx),
            SupportedEngine::Muse => self.resolve_muse(ctx),
            SupportedEngine::Opencode => self.resolve_opencode(ctx),
            SupportedEngine::Zcode | SupportedEngine::Gemini => {
                Err(ConvDispatcherError::unavailable("no_recognized_transcript"))
            }
        }
    }

    fn opencode_conversation(
        &self,
        db_path: &str,
        session: &str,
        _page: &ConversationPage,
    ) -> DispatchResult<RecognizedConversation> {
        read_opencode_conversation_readonly(Path::new(db_path), session)
            .ok_or_else(|| ConvDispatcherError::unavailable("no_session_path"))
    }

    fn copilot_conversation(
        &self,
        path: &str,
        session: &str,
        _page: &ConversationPage,
    ) -> DispatchResult<RecognizedConversation> {
        let text = fs::read_to_string(path)
            .map_err(|_| ConvDispatcherError::unavailable("transcript_unreadable"))?;
        let raw_turns = parse_copilot_transcript(&text, None, None)
            .map_err(|_| ConvDispatcherError::unavailable("transcript_unreadable"))?;
        let turns: Vec<ConversationTurn> = serde_json::from_value(
            serde_json::to_value(&raw_turns).unwrap_or_else(|_| json!([])),
        )
        .unwrap_or_default();
        let version = answer_version(session, &format!("{}:{}", path, turns.len()));
        Ok(RecognizedConversation {
            source: ConversationSource::CopilotTranscript.as_str().to_string(),
            turns,
            metadata: ConversationMetadata::default(),
            screen: None,
            cursor: None,
            abandoned: None,
            history_id: session.to_string(),
            version,
            transcript_bytes: Some(text.len() as u64),
            activity: None,
        })
    }

    fn muse_conversation(
        &self,
        path: &str,
        session: &str,
        _page: &ConversationPage,
    ) -> DispatchResult<RecognizedConversation> {
        let text = fs::read_to_string(path)
            .map_err(|_| ConvDispatcherError::unavailable("transcript_unreadable"))?;
        let raw_turns = parse_muse_transcript(&text, session)
            .map_err(|_| ConvDispatcherError::unavailable("transcript_unreadable"))?;
        let turns: Vec<ConversationTurn> = serde_json::from_value(
            serde_json::to_value(&raw_turns).unwrap_or_else(|_| json!([])),
        )
        .unwrap_or_default();
        let version = answer_version(session, &format!("{}:{}", path, turns.len()));
        Ok(RecognizedConversation {
            source: ConversationSource::MuseTranscript.as_str().to_string(),
            turns,
            metadata: ConversationMetadata::default(),
            screen: None,
            cursor: None,
            abandoned: None,
            history_id: session.to_string(),
            version,
            transcript_bytes: Some(text.len() as u64),
            activity: None,
        })
    }
}

/// Dispatches `GET /api/pane/conversation` through [`ConversationDispatcher`] and returns any
/// live Codex binding report observed during resolution.
pub fn dispatch_pane_conversation_with_binding(
    herdr_socket: String,
    list_val: &Value,
    pane_id: &str,
    page: &ConversationPage,
    screen_text: Option<String>,
) -> DispatchedConversation {
    dispatch_pane_conversation_with_binding_cached(
        herdr_socket,
        list_val,
        pane_id,
        page,
        screen_text,
        std::sync::Arc::new(CodexBindingCache::new()),
    )
}

pub fn dispatch_pane_conversation_with_binding_cached(
    herdr_socket: String,
    list_val: &Value,
    pane_id: &str,
    page: &ConversationPage,
    screen_text: Option<String>,
    binding_cache: std::sync::Arc<CodexBindingCache>,
) -> DispatchedConversation {
    let runtime = HerdrPaneRuntime::from_terminal_list(herdr_socket, list_val)
        .with_screen_text(screen_text)
        .with_binding_cache(binding_cache);
    let report_handle = runtime.binding_report_handle();
    let mut dispatcher = ConversationDispatcher::new(runtime);
    let result = dispatcher.pane_conversation(pane_id, page, &DispatchOptions::default());
    let binding = report_handle
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    DispatchedConversation { result, binding }
}

/// Dispatches `GET /api/pane/conversation` through [`ConversationDispatcher`].
pub fn dispatch_pane_conversation(
    herdr_socket: String,
    list_val: &Value,
    pane_id: &str,
    page: &ConversationPage,
) -> DispatchResult<RecognizedConversation> {
    dispatch_pane_conversation_with_binding(herdr_socket, list_val, pane_id, page, None).result
}

/// Dispatches `GET /api/pane/conversation/tool-output` through [`ConversationDispatcher::tool_output`].
pub fn dispatch_tool_output(
    herdr_socket: String,
    list_val: &Value,
    pane_id: &str,
    tool_ref: &str,
) -> DispatchResult<Option<String>> {
    let runtime = HerdrPaneRuntime::from_terminal_list(herdr_socket, list_val);
    let mut dispatcher = ConversationDispatcher::new(runtime);
    Ok(dispatcher.tool_output(pane_id, tool_ref, &DispatchOptions::default()))
}

/// Dispatches `GET /api/pane/conversation/image` through [`ConversationDispatcher::conversation_image`].
pub fn dispatch_conversation_image(
    herdr_socket: String,
    list_val: &Value,
    pane_id: &str,
    image_ref: &str,
) -> DispatchResult<Option<TranscriptPicture>> {
    let runtime = HerdrPaneRuntime::from_terminal_list(herdr_socket, list_val);
    let mut dispatcher = ConversationDispatcher::new(runtime);
    Ok(dispatcher.conversation_image(pane_id, image_ref, &DispatchOptions::default()))
}

/// Dispatches `GET /api/pane/conversation/search` via `ovis-conv-aux::conversation_search::search_conversation_pages`.
pub fn dispatch_conversation_search(
    herdr_socket: String,
    list_val: &Value,
    pane_id: &str,
    query: &str,
) -> DispatchResult<Value> {
    let Some(pattern) = search_pattern(query) else {
        return Ok(json!({
            "query": query,
            "matches": [],
            "truncated": false,
        }));
    };
    let runtime = HerdrPaneRuntime::from_terminal_list(herdr_socket, list_val);
    let mut dispatcher = ConversationDispatcher::new(runtime);
    let opts = DispatchOptions::default();
    let search_opts = SearchConversationOptions::default();
    let result = search_conversation_pages(
        |page| {
            dispatcher
                .pane_conversation(pane_id, &page, &opts)
                .map_err(|e| ConvAuxError::Internal(e.to_string()))
        },
        &pattern,
        &search_opts,
        || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        },
    )
    .map_err(|e| ConvDispatcherError::unavailable(e.to_string()))?;
    Ok(serde_json::to_value(result).unwrap_or_else(|_| json!({ "matches": [] })))
}

/// Dispatches `GET /api/pane/summary` for one pane via [`ConversationDispatcher::pane_conversation`],
/// returning the upstream per-pane summary entry (`{ role, text, at, asked_at }`).
pub fn dispatch_pane_summary_entry(
    herdr_socket: String,
    list_val: &Value,
    pane_id: &str,
) -> Option<Value> {
    let page = ConversationPage {
        before: None,
        since: None,
        from: None,
        history_id: None,
        prompts: Some(1.0),
    };
    let conv = dispatch_pane_conversation(herdr_socket, list_val, pane_id, &page).ok()?;
    let last_turn = conv.turns.last()?;
    let role = match last_turn.role {
        TurnRole::User => "user",
        TurnRole::Assistant => "assistant",
    };
    let text = last_turn
        .parts
        .iter()
        .find_map(|p| {
            p.get("text")
                .and_then(Value::as_str)
                .map(|s| s.trim().chars().take(240).collect::<String>())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();
    let asked_at = conv
        .turns
        .iter()
        .rev()
        .find(|t| t.role == TurnRole::User)
        .and_then(|t| t.ts.clone());
    Some(json!({
        "role": role,
        "text": text,
        "at": last_turn.ts,
        "asked_at": asked_at,
    }))
}

/// Builds a `200 OK` scrollback fallback conversation when no live agent transcript is recognized
/// (matches upstream `server/conversation.ts` returning `source: "scrollback"` with empty parsed turns
/// when raw screen text has no recognized conversation turns).
pub fn build_scrollback_conversation(pane_id: &str, screen_text: &str) -> RecognizedConversation {
    let trimmed = screen_text.trim();
    let version = answer_version(pane_id, trimmed);
    RecognizedConversation {
        source: "scrollback".to_string(),
        turns: Vec::new(),
        metadata: ConversationMetadata::default(),
        screen: Some(true),
        cursor: None,
        abandoned: None,
        history_id: format!("scrollback:{pane_id}"),
        version,
        transcript_bytes: Some(screen_text.len() as u64),
        activity: None,
    }
}

/// Returns a lightweight change signature for a watched pane's resolved transcript file (for `conversation-watch`).
pub fn watched_pane_signature(herdr_socket: String, list_val: &Value, pane_id: &str) -> Option<String> {
    let runtime = HerdrPaneRuntime::from_terminal_list(herdr_socket, list_val);
    let mut dispatcher = ConversationDispatcher::new(runtime);
    let resolved = dispatcher
        .pane_transcript(pane_id, None, &DispatchOptions::default())
        .ok()?;
    let path = resolved.path();
    let meta = fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(format!("{}:{}:{}", resolved.source().as_str(), meta.len(), mtime_ns))
}

/// Formats current UTC timestamp as ISO-8601 milliseconds (`server_time`).
pub fn now_iso_ms() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

// -----------------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------------

fn extract_agent_session(term: &Value, agent: Option<&str>) -> Option<AgentSessionInfo> {
    let label_selection = select_terminal_session_label(term.get("labels").and_then(Value::as_object));
    if label_selection == TerminalSessionLabel::Conflict {
        // H1: never arbitrarily pick either stale label when they disagree.
        return None;
    }
    if let Some(obj) = term.get("agent_session").and_then(Value::as_object) {
        if let Ok(info) = serde_json::from_value::<AgentSessionInfo>(Value::Object(obj.clone())) {
            return Some(info);
        }
    }
    let label_value = match label_selection {
        TerminalSessionLabel::Value(v) => Some(v),
        TerminalSessionLabel::Absent | TerminalSessionLabel::Conflict => None,
    };
    let val = term
        .get("agent_session")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or(label_value)
        .or_else(|| {
            term.get("records")
                .and_then(Value::as_object)
                .and_then(|recs| recs.keys().next())
                .map(String::as_str)
                .map(ToString::to_string)
        })
        .filter(|s| !s.trim().is_empty())?;
    Some(AgentSessionInfo {
        agent: agent.unwrap_or("unknown").to_string(),
        kind: "session".to_string(),
        source: "herdr".to_string(),
        value: val,
    })
}

fn decode_http_chunked_body(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = raw;
    loop {
        let (size_line, after_line) = rest.split_once("\r\n").or_else(|| rest.split_once('\n'))?;
        let hex = size_line.split(';').next()?.trim();
        let size = usize::from_str_radix(hex, 16).ok()?;
        if size == 0 {
            return Some(out);
        }
        if after_line.len() < size {
            return None;
        }
        out.push_str(&after_line[..size]);
        rest = &after_line[size..];
        rest = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
            .unwrap_or(rest);
    }
}

fn query_pi_bridge_session_file(agent_dir: &Path, pid: u64) -> Option<PathBuf> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    if pid == 0 {
        return None;
    }
    let sock = agent_dir
        .join("herdr-web-ui-ask")
        .join(format!("{pid}.sock"));
    if !sock.exists() {
        return None;
    }
    let mut stream = UnixStream::connect(&sock).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    stream
        .write_all(b"GET /v1/state HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let (headers, raw_body) = text
        .split_once("\r\n\r\n")
        .or_else(|| text.split_once("\n\n"))?;
    let status_line = headers.lines().next()?;
    let status_code = status_line.split_whitespace().nth(1)?;
    if status_code != "200" {
        return None;
    }
    let is_chunked = headers.lines().any(|line| {
        line.to_ascii_lowercase()
            .starts_with("transfer-encoding:")
            && line.to_ascii_lowercase().contains("chunked")
    });
    let decoded_body = if is_chunked {
        decode_http_chunked_body(raw_body)?
    } else {
        raw_body.to_string()
    };
    let val: Value = serde_json::from_str(decoded_body.trim()).ok()?;
    if val.get("version").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    if val.get("pid").and_then(Value::as_u64) != Some(pid) {
        return None;
    }
    val.get("sessionFile")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
}

fn encode_pi_cwd_session_slug(cwd: &str) -> Option<String> {
    let trimmed = cwd.trim().trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(format!("--{}--", trimmed.replace('/', "-")))
}

fn normalize_pi_claim_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn path_under_any_dir(path: &Path, dirs: &[PathBuf]) -> bool {
    let norm = normalize_pi_claim_path(path);
    dirs.iter().any(|dir| {
        let norm_dir = normalize_pi_claim_path(dir);
        norm.starts_with(&norm_dir)
    })
}

fn record_pi_claimed_session(
    value: &str,
    claimed_paths: &mut std::collections::HashSet<PathBuf>,
    claimed_sids: &mut std::collections::HashSet<String>,
) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return;
    }
    let candidate = PathBuf::from(trimmed);
    if candidate.is_file() {
        claimed_paths.insert(normalize_pi_claim_path(&candidate));
    }
    if let Some(name) = candidate.file_name().and_then(|n| n.to_str()) {
        if let Some(stem) = name.strip_suffix(".jsonl") {
            claimed_sids.insert(stem.to_string());
        }
    }
    claimed_sids.insert(trimmed.to_string());
}

fn collect_open_fd_jsonl_paths(pid: u64) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        if target.extension().and_then(|e| e.to_str()) == Some("jsonl")
            && !out.contains(&target)
        {
            out.push(target);
        }
    }
    out
}

fn find_recent_pi_cwd_session(
    session_dirs: &[PathBuf],
    cwd: &str,
    min_mtime_ms: u64,
    claimed_paths: &std::collections::HashSet<PathBuf>,
    claimed_sids: &std::collections::HashSet<String>,
) -> Option<PathBuf> {
    let slug = encode_pi_cwd_session_slug(cwd)?;
    let mut best: Option<(u128, PathBuf)> = None;
    for sdir in session_dirs {
        let dir = sdir.join(&slug);
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if !path.is_file() {
                continue;
            }
            if claimed_paths.contains(&normalize_pi_claim_path(&path)) {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if claimed_sids
                    .iter()
                    .any(|sid| !sid.is_empty() && name.contains(sid))
                {
                    continue;
                }
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH) else {
                continue;
            };
            let mtime_ms = dur.as_millis() as u64;
            if mtime_ms < min_mtime_ms {
                continue;
            }
            let mtime_ns = dur.as_nanos();
            if best
                .as_ref()
                .map_or(true, |(best_ns, _)| mtime_ns > *best_ns)
            {
                best = Some((mtime_ns, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

fn file_mtime_ms(path: &Path) -> u64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Resolves Kimi CLI's active `agents/main/wire.jsonl` via newer `presence/<pid>-*.json` files
/// under `<kimi_root>/sessions/<store>/<session>/presence/`.
fn find_kimi_wire_by_presence(sessions_dir: &Path, candidate_pids: &[u64]) -> Option<PathBuf> {
    if candidate_pids.is_empty() || !sessions_dir.is_dir() {
        return None;
    }
    // Map each matched wire.jsonl path to its newest `startedAt` (or mtime fallback).
    let mut best_by_wire: HashMap<PathBuf, u64> = HashMap::new();
    let stores = std::fs::read_dir(sessions_dir).ok()?;
    for store_entry in stores.flatten() {
        let store_path = store_entry.path();
        if !store_path.is_dir() {
            continue;
        }
        let Ok(sessions) = std::fs::read_dir(&store_path) else {
            continue;
        };
        for sess_entry in sessions.flatten() {
            let sess_path = sess_entry.path();
            let presence_dir = sess_path.join("presence");
            if !presence_dir.is_dir() {
                continue;
            }
            let wire_path = sess_path.join("agents").join("main").join("wire.jsonl");
            if !wire_path.is_file() {
                continue;
            }
            let Ok(pres_entries) = std::fs::read_dir(&presence_dir) else {
                continue;
            };
            for pe in pres_entries.flatten() {
                let p = pe.path();
                if p.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if std::fs::metadata(&p).map(|m| m.len()).unwrap_or(u64::MAX) > 16 * 1024 {
                    continue;
                }
                let Ok(raw) = std::fs::read_to_string(&p) else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                let Some(pid) = val.get("pid").and_then(Value::as_u64) else {
                    continue;
                };
                if !candidate_pids.contains(&pid) {
                    continue;
                }
                let stamp = val
                    .get("startedAt")
                    .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
                    .unwrap_or_else(|| file_mtime_ms(&p));
                best_by_wire
                    .entry(wire_path.clone())
                    .and_modify(|cur| *cur = (*cur).max(stamp))
                    .or_insert(stamp);
            }
        }
    }
    if best_by_wire.is_empty() {
        return None;
    }
    let mut ranked: Vec<(PathBuf, u64)> = best_by_wire.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1));
    if ranked.len() > 1 && ranked[0].1 == ranked[1].1 {
        return None;
    }
    Some(ranked.remove(0).0)
}

/// Resolves Kimi CLI's active `agents/main/wire.jsonl` via legacy `<kimi_root>/locks/sessions/<sid>.lock`
/// files (aligned with `ovis-kimi-grok-stores::kimi::KimiStore`).
fn find_kimi_wire_by_lock(kimi_root: &Path, candidate_pids: &[u64]) -> Option<PathBuf> {
    if candidate_pids.is_empty() {
        return None;
    }
    let locks_dir = kimi_root.join("locks").join("sessions");
    let sessions_dir = kimi_root.join("sessions");
    if !locks_dir.is_dir() || !sessions_dir.is_dir() {
        return None;
    }
    let mut matched: Vec<(String, u64)> = Vec::new();
    for entry in std::fs::read_dir(&locks_dir).ok()?.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(sid) = name.strip_suffix(".lock") else {
            continue;
        };
        if std::fs::metadata(&p).map(|m| m.len()).unwrap_or(u64::MAX) > 16 * 1024 {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(pid) = val.get("pid").and_then(Value::as_u64) else {
            continue;
        };
        if !candidate_pids.contains(&pid) {
            continue;
        }
        let stamp = val
            .get("startedAt")
            .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
            .unwrap_or_else(|| file_mtime_ms(&p));
        matched.push((sid.to_string(), stamp));
    }
    if matched.is_empty() {
        return None;
    }
    matched.sort_by(|a, b| b.1.cmp(&a.1));
    if matched.len() > 1 && matched[0].1 == matched[1].1 {
        return None;
    }
    let sid = &matched[0].0;
    for store_entry in std::fs::read_dir(&sessions_dir).ok()?.flatten() {
        let wire = store_entry
            .path()
            .join(sid)
            .join("agents")
            .join("main")
            .join("wire.jsonl");
        if wire.is_file() {
            return Some(wire);
        }
    }
    None
}

fn lookup_opencode_session_by_cwd(
    db: &Path,
    cwd: &str,
    min_created_ms: i64,
    claimed_sids: &std::collections::HashSet<String>,
) -> Option<String> {
    if !db.is_file() || cwd.trim().is_empty() {
        return None;
    }
    let out = std::process::Command::new("python3")
        .arg("-c")
        .arg(
            "import sqlite3, sys
con = sqlite3.connect(f'file:{sys.argv[1]}?mode=ro', uri=True)
def table_exists(name):
    return con.execute('SELECT 1 FROM sqlite_master WHERE type=? AND name=?', ('table', name)).fetchone() is not None
for tbl in ('session', 'session_v2'):
    if not table_exists(tbl):
        continue
    rows = con.execute(f'SELECT id FROM {tbl} WHERE directory = ? AND time_created >= ? ORDER BY time_updated DESC, time_created DESC LIMIT 32', (sys.argv[2], int(sys.argv[3]))).fetchall()
    for row in rows:
        if row and row[0]:
            print(row[0])
",
        )
        .arg(db)
        .arg(cwd)
        .arg(min_created_ms.to_string())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let sid = line.trim();
        if !sid.is_empty() && !claimed_sids.contains(sid) {
            return Some(sid.to_string());
        }
    }
    None
}

fn read_opencode_conversation_readonly(db: &Path, session: &str) -> Option<RecognizedConversation> {
    if !db.is_file() || session.trim().is_empty() {
        return None;
    }
    let out = std::process::Command::new("python3")
        .arg("-c")
        .arg(
            "import datetime, json, sqlite3, sys
con = sqlite3.connect(f'file:{sys.argv[1]}?mode=ro', uri=True)
sid = sys.argv[2]

def ms_to_iso(val):
    if val is None:
        return None
    if isinstance(val, str):
        s = val.strip()
        return s or None
    if isinstance(val, (int, float)):
        ms = int(val if val >= 10**12 else val * 1000)
        dt = datetime.datetime.fromtimestamp(ms / 1000.0, tz=datetime.timezone.utc)
        return dt.strftime('%Y-%m-%dT%H:%M:%S.') + f'{ms % 1000:03d}Z'
    return None

def parse_json(raw):
    if not raw:
        return {}
    try:
        v = json.loads(raw)
        return v if isinstance(v, dict) else {}
    except Exception:
        return {}

def to_str(v):
    if v is None:
        return ''
    if isinstance(v, str):
        return v
    return json.dumps(v, ensure_ascii=False)

def table_exists(name):
    return con.execute(\"SELECT 1 FROM sqlite_master WHERE type='table' AND name=?\", (name,)).fetchone() is not None

def parse_part_block(raw_p):
    try:
        blk = parse_json(raw_p)
    except Exception:
        return None
    return blk if isinstance(blk, dict) and blk else None

parts_by_msg = {}
rows = []

is_v1 = table_exists('message') and table_exists('part')
if is_v1:
    try:
        mcols = {r[1] for r in con.execute('PRAGMA table_info(message)').fetchall()}
        pcols = {r[1] for r in con.execute('PRAGMA table_info(part)').fetchall()}
        if {'id', 'data', 'session_id'} <= mcols:
            ts_col = 'time_created' if 'time_created' in mcols else 'NULL'
            morder = ', '.join(f'{c} ASC' for c in ('time_created', 'id') if c in mcols) or 'rowid ASC'
            for mid, ts_raw, raw in con.execute(f'SELECT id, {ts_col}, data FROM message WHERE session_id = ? ORDER BY {morder}', (sid,)).fetchall():
                d = parse_json(raw)
                typ = d.get('role')
                if typ not in ('user', 'assistant'):
                    typ = d.get('type')
                if typ in ('user', 'assistant'):
                    rows.append((mid, typ, ts_raw if ts_raw is not None else d.get('time', {}).get('created') if isinstance(d.get('time'), dict) else ts_raw, d))
        if {'message_id', 'data'} <= pcols:
            porder = ', '.join(f'{c} ASC' for c in ('time_created', 'id') if c in pcols) or 'rowid ASC'
            if 'session_id' in pcols:
                pq = f'SELECT message_id, data FROM part WHERE session_id = ? ORDER BY {porder}'
                pparams = (sid,)
            else:
                pq = f'SELECT message_id, data FROM part ORDER BY {porder}'
                pparams = ()
            for mid, raw_p in con.execute(pq, pparams).fetchall():
                blk = parse_part_block(raw_p)
                if blk:
                    parts_by_msg.setdefault(mid, []).append(blk)
    except Exception:
        rows = []
else:
    end_seq = None
    try:
        srow = con.execute('SELECT revert FROM session_v2 WHERE id = ?', (sid,)).fetchone()
        if srow and srow[0]:
            rev = parse_json(srow[0])
            mid = rev.get('messageID')
            if isinstance(mid, str) and mid:
                rseq = con.execute('SELECT seq FROM session_message WHERE session_id = ? AND id = ?', (sid, mid)).fetchone()
                if rseq is not None and rseq[0] is not None:
                    end_seq = int(rseq[0])
    except Exception:
        pass

    has_part = table_exists('session_part')
    if has_part:
        cols = {r[1] for r in con.execute('PRAGMA table_info(session_part)').fetchall()}
        order_col = 'ordinal' if 'ordinal' in cols else ('part_index' if 'part_index' in cols else ('seq' if 'seq' in cols else 'rowid'))
        for mid, raw_p in con.execute(f'SELECT message_id, data FROM session_part WHERE session_id = ? ORDER BY {order_col} ASC', (sid,)).fetchall():
            blk = parse_part_block(raw_p)
            if blk:
                parts_by_msg.setdefault(mid, []).append(blk)

    if end_seq is not None:
        rows = con.execute('SELECT id, type, time_created, data FROM session_message WHERE session_id = ? AND seq < ? ORDER BY seq ASC', (sid, end_seq)).fetchall()
    else:
        rows = con.execute('SELECT id, type, time_created, data FROM session_message WHERE session_id = ? ORDER BY seq ASC', (sid,)).fetchall()

turns = []
for mid, typ, ts_raw, raw in rows:
    if typ not in ('user', 'assistant'):
        continue
    d = raw if isinstance(raw, dict) else parse_json(raw)
    t_val = ts_raw
    if t_val is None:
        t_obj = d.get('time')
        if isinstance(t_obj, dict):
            t_val = t_obj.get('created')
    ts_iso = ms_to_iso(t_val)
    parts = []
    if typ == 'user':
        txt = d.get('text', '')
        if isinstance(txt, str) and txt:
            parts.append({'kind': 'text', 'text': txt})
        else:
            blocks = list(parts_by_msg.get(mid, []))
            inline = d.get('content')
            if isinstance(inline, list):
                blocks.extend([x for x in inline if isinstance(x, dict)])
            for c in blocks:
                if c.get('type') == 'text' and isinstance(c.get('text'), str) and c['text']:
                    parts.append({'kind': 'text', 'text': c['text']})
    else:
        blocks = list(parts_by_msg.get(mid, []))
        inline = d.get('content')
        if isinstance(inline, list):
            blocks.extend([x for x in inline if isinstance(x, dict)])
        for c in blocks:
            ct = c.get('type')
            if ct == 'reasoning' and isinstance(c.get('text'), str) and c['text']:
                parts.append({'kind': 'thinking', 'text': c['text']})
            elif ct == 'text' and isinstance(c.get('text'), str) and c['text']:
                parts.append({'kind': 'text', 'text': c['text']})
            elif ct in ('tool', 'tool-call', 'tool_use'):
                name = str(c.get('tool') or c.get('name') or 'tool')
                state = c.get('state') if isinstance(c.get('state'), dict) else {}
                inp = state.get('input') if 'input' in state else c.get('input')
                outp = state.get('output') if 'output' in state else c.get('output')
                err_txt = state.get('error') if 'error' in state else c.get('error')
                summary = str(state.get('title') or c.get('summary') or name)
                is_err = bool(state.get('status') == 'error' or err_txt)
                part = {
                    'kind': 'tool',
                    'name': name,
                    'summary': summary,
                    'input': to_str(inp),
                    'output': to_str(err_txt if (is_err and not outp) else outp),
                }
                if is_err:
                    part['error'] = True
                parts.append(part)
    if parts:
        turns.append({'role': typ, 'ts': ts_iso, 'parts': parts})
print(json.dumps(turns))
",
        )
        .arg(db)
        .arg(session)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let turns: Vec<ConversationTurn> = serde_json::from_slice(&out.stdout).ok()?;
    let version = answer_version(session, &format!("{}:{}", db.display(), turns.len()));
    Some(RecognizedConversation {
        source: ConversationSource::OpencodeTranscript.as_str().to_string(),
        turns,
        metadata: ConversationMetadata::default(),
        screen: None,
        cursor: None,
        abandoned: None,
        history_id: session.to_string(),
        version,
        transcript_bytes: None,
        activity: None,
    })
}

fn read_proc_start_ticks(pid: u64) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let close = stat.rfind(") ")?;
        let fields: Vec<&str> = stat[close + 2..].split(' ').collect();
        let raw = fields.get(19).copied()?;
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(raw.to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

fn read_proc_start_ms(pid: u64) -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        // Parse `/proc/<pid>/stat` field 22 (starttime in clock ticks after boot)
        // and `/proc/stat` `btime` (boot epoch seconds) to prevent PID-reuse false binding.
        let start_ticks: u64 = read_proc_start_ticks(pid)?.parse().ok()?;
        let proc_stat = fs::read_to_string("/proc/stat").ok()?;
        let btime_secs: u64 = proc_stat
            .lines()
            .find_map(|line| line.strip_prefix("btime ")?.trim().parse().ok())?;
        let ticks_per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if ticks_per_sec <= 0 {
            return None;
        }
        let start_ms = (btime_secs as i128 * 1000)
            + (start_ticks as i128 * 1000 / ticks_per_sec as i128);
        i64::try_from(start_ms).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

fn normalized_dir_for_compare(raw: &str) -> PathBuf {
    let p = PathBuf::from(raw.trim_end_matches('/'));
    fs::canonicalize(&p).unwrap_or(p)
}

fn read_claude_pid_session_id(
    config_dir: &Path,
    pid: u64,
    session_cwd: &str,
) -> Option<String> {
    let path = config_dir.join("sessions").join(format!("{pid}.json"));
    let text = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    let sid = val
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && is_session_id(s))?;

    // Require `pid` field to exist and match `pid` exactly.
    let file_pid = val.get("pid").and_then(Value::as_u64)?;
    if file_pid != pid {
        return None;
    }

    if let Some(proc_start_val) = val.get("procStart") {
        // When `procStart` is present, it MUST be an ASCII-digit tick string matching `/proc/<pid>/stat` field 22.
        let proc_start = proc_start_val.as_str()?;
        if proc_start.is_empty() || !proc_start.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let actual_ticks = read_proc_start_ticks(pid)?;
        if actual_ticks != proc_start {
            return None;
        }
        if let Some(file_cwd) = val.get("cwd").and_then(Value::as_str) {
            if !session_cwd.trim().is_empty()
                && normalized_dir_for_compare(file_cwd) != normalized_dir_for_compare(session_cwd)
            {
                return None;
            }
        }
        return Some(sid.to_string());
    }

    // Without `procStart` (native Claude `<pid>.json`): MUST have matching normalized `cwd` AND
    // `startedAt` within ±5s of real process start time; missing any field fails closed.
    let file_cwd = val
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())?;
    if session_cwd.trim().is_empty()
        || normalized_dir_for_compare(file_cwd) != normalized_dir_for_compare(session_cwd)
    {
        return None;
    }
    let started_at_ms = val.get("startedAt").and_then(Value::as_i64)?;
    let proc_start_ms = read_proc_start_ms(pid)?;
    if (started_at_ms - proc_start_ms).abs() > 5_000 {
        return None;
    }
    Some(sid.to_string())
}

fn find_open_fd_under(pid: u64, root: &Path, ext: &str) -> Option<PathBuf> {
    RealOsProcessProbe::new().find_open_fd_under(pid, root, ext)
}

fn find_open_fds_under(pid: u64, root: &Path, ext: &str) -> Vec<PathBuf> {
    RealOsProcessProbe::new().find_open_fds_under(pid, root, ext)
}

/// Whether `path` is a Codex rollout for exactly `sid` (case-insensitive): its canonical filename
/// thread id matches (including history `-<sid>_<segment>.jsonl` names), or — for a nonstandard
/// filename — its `session_meta` header payload names that session.
pub(crate) fn codex_rollout_matches_session(path: &Path, sid: &str) -> bool {
    let sid = sid.trim();
    if sid.is_empty() {
        return false;
    }
    if let Some(thread) = ovis_codex_rollout_parser::rollout_thread(&path.to_string_lossy()) {
        return thread.eq_ignore_ascii_case(sid);
    }
    // Legacy/abbreviated fixture names (`rollout-<sid>.jsonl`) that the canonical regex does not
    // match: accept only a bounded occurrence of the full id in the basename, never a path substring.
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower_name = name.to_ascii_lowercase();
        let lower_sid = sid.to_ascii_lowercase();
        if let Some(pos) = lower_name.find(&lower_sid) {
            let before_ok = pos == 0
                || !lower_name.as_bytes()[pos - 1].is_ascii_alphanumeric();
            let after = pos + lower_sid.len();
            let after_ok = after == lower_name.len()
                || !lower_name.as_bytes()[after].is_ascii_alphanumeric();
            if before_ok && after_ok {
                return true;
            }
        }
    }
    let Ok(Some(header)) = ovis_codex_rollout_parser::rollout_header(path) else {
        return false;
    };
    ["id", "session_id"].iter().any(|key| {
        header
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|value| value.eq_ignore_ascii_case(sid))
    })
}

fn codex_rollout_sort_key(path: &Path) -> (std::time::SystemTime, PathBuf) {
    let mtime = fs::metadata(path)
        .and_then(|meta| meta.modified())
        .unwrap_or(std::time::UNIX_EPOCH);
    (mtime, path.to_path_buf())
}

fn select_latest_rollout(mut paths: Vec<PathBuf>) -> Option<PathBuf> {
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .max_by(|a, b| codex_rollout_sort_key(a).cmp(&codex_rollout_sort_key(b)))
}

/// Finds the newest rollout file under a Codex `sessions` tree whose thread id is exactly `sid`.
pub(crate) fn find_codex_rollout_for_session(sessions_dir: &Path, sid: &str) -> Option<PathBuf> {
    if sid.trim().is_empty() || !sessions_dir.is_dir() {
        return None;
    }
    let mut stack = vec![sessions_dir.to_path_buf()];
    let mut matches = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if codex_rollout_matches_session(&path, sid) {
                matches.push(path);
            }
        }
    }
    select_latest_rollout(matches)
}

fn read_proc_cmdline(pid: u64) -> Option<Vec<String>> {
    RealOsProcessProbe::new().read_cmdline(pid)
}

fn infer_agent_from_processes(procs: &[PaneProcessInfoProcess]) -> Option<String> {
    for fp in procs.iter().rev() {
        let argv = fp.argv.as_deref().unwrap_or(&[]);
        if argv.is_empty() {
            continue;
        }
        if is_binary_named(argv, &["claude"]) {
            return Some("claude".to_string());
        }
        if is_binary_named(argv, &["codex"]) {
            return Some("codex".to_string());
        }
        if is_binary_named(argv, &["agy", "antigravity", "antigravity-cli"]) {
            return Some("agy".to_string());
        }
        if is_binary_named(argv, &["pi"]) || argv.iter().any(|a| a.contains("pi-bridge")) {
            return Some("pi".to_string());
        }
        if is_binary_named(argv, &["omp"]) {
            return Some("omp".to_string());
        }
        if is_binary_named(argv, &["kimi", "kimi-code"]) {
            return Some("kimi".to_string());
        }
        if is_binary_named(argv, &["grok"]) {
            return Some("grok".to_string());
        }
        if is_binary_named(argv, &["opencode"]) {
            return Some("opencode".to_string());
        }
        if is_binary_named(argv, &["copilot"]) {
            return Some("copilot".to_string());
        }
    }
    None
}

fn process_argv(fp: &PaneProcessInfoProcess) -> Vec<String> {
    if let Some(argv) = fp.argv.as_ref().filter(|a| !a.is_empty()) {
        return argv.clone();
    }
    if let Some(argv) = read_proc_cmdline(fp.pid).filter(|a| !a.is_empty()) {
        return argv;
    }
    if fp.name.is_empty() {
        Vec::new()
    } else {
        vec![fp.name.clone()]
    }
}

fn codex_is_tui_argv(argv: &[String]) -> bool {
    is_binary_named(argv, &["codex"])
        && !argv.iter().any(|a| a == "app-server" || a == "--managed-daemon")
}

fn same_cwd(left: &str, right: &str) -> bool {
    if ovis_codex_rollout_parser::same_directory(left, right) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        if let (Ok(a), Ok(b)) = (fs::canonicalize(left), fs::canonicalize(right)) {
            return a == b;
        }
    }
    false
}

fn peers_allow_candidate(peers: &[Option<(f64, f64)>], candidate_latest_ms: i64) -> bool {
    peers.iter().all(|bounds| match bounds {
        Some((lower, _)) => *lower > candidate_latest_ms as f64,
        None => false,
    })
}

fn is_binary_named(argv: &[String], names: &[&str]) -> bool {
    let matches_name = |token: &str| {
        let base = Path::new(token)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(token);
        let stem = base
            .strip_suffix(".js")
            .or_else(|| base.strip_suffix(".mjs"))
            .or_else(|| base.strip_suffix(".cjs"))
            .or_else(|| base.strip_suffix(".ts"))
            .or_else(|| base.strip_suffix(".sh"))
            .unwrap_or(base);
        names
            .iter()
            .any(|n| base.eq_ignore_ascii_case(n) || stem.eq_ignore_ascii_case(n))
    };
    let Some(arg0) = argv.first() else {
        return false;
    };
    if matches_name(arg0) {
        return true;
    }
    // Unwrap script runners (`node /.../codex.js`, `bash /.../shims/codex`, `env ...`)
    let runner = Path::new(arg0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(arg0);
    if matches!(
        runner,
        "node" | "nodejs" | "bun" | "deno" | "bash" | "sh" | "zsh" | "env" | "python" | "python3"
    ) {
        for arg in argv.iter().skip(1).take(4) {
            if !arg.starts_with('-') && matches_name(arg) {
                return true;
            }
        }
    }
    false
}

fn extract_flag_or_subcmd_session(argv: &[String], flags: &[&str]) -> Option<String> {
    for i in 0..argv.len() {
        if flags.iter().any(|f| argv[i] == *f) {
            if let Some(next) = argv.get(i + 1) {
                if !next.starts_with('-') && !next.trim().is_empty() {
                    return Some(next.clone());
                }
            }
        }
        for flag in flags {
            if let Some(rest) = argv[i].strip_prefix(&format!("{flag}=")) {
                if !rest.trim().is_empty() {
                    return Some(rest.to_string());
                }
            }
        }
    }
    None
}

fn find_file_containing(root: &Path, needle: &str, ext: &str) -> Option<PathBuf> {
    if needle.trim().is_empty() || !root.is_dir() {
        return None;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            if p.extension().and_then(|e| e.to_str()) != Some(ext) {
                continue;
            }
            if p.to_string_lossy().contains(needle) {
                return Some(p);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_claude_pane(pane_id: &str, cwd: &str, session_id: Option<&str>) -> HerdrPane {
        HerdrPane {
            pane_id: pane_id.to_string(),
            workspace_id: "ws-1".to_string(),
            tab_id: "tab-1".to_string(),
            focused: false,
            cwd: Some(cwd.to_string()),
            foreground_cwd: Some(cwd.to_string()),
            agent: Some("claude".to_string()),
            agent_kind: Some("claude".to_string()),
            agent_message: None,
            agent_status: AgentStatus::Idle,
            agent_session: session_id.map(|s| AgentSessionInfo {
                agent: "claude".to_string(),
                kind: "session_id".to_string(),
                value: s.to_string(),
                source: "test".to_string(),
            }),
        }
    }

    fn make_ctx<'a>(pane: &'a HerdrPane, ws: &'a str, panes: &'a [HerdrPane]) -> EngineResolveContext<'a> {
        EngineResolveContext {
            pane,
            cwd: ws,
            session_cwd: ws,
            panes,
            codex_home: None,
            opencode_db: None,
            grok_home: None,
            known_processes: None,
            agy_history_id: None,
            fresh_kimi: false,
            kimi_fresh_after: None,
        }
    }

    #[test]
    fn claude_two_panes_same_dir_never_bleed_into_unbound_pane() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();
        let ws = tmp.path().join("same-repo");
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().to_string();

        let claude_dir = home.join(".claude");
        let proj_dir = claude_dir.join("projects").join(claude_project_dir(&ws_str));
        fs::create_dir_all(&proj_dir).unwrap();
        let existing_sid = "11111111-1111-4111-8111-111111111111";
        let existing_jsonl = proj_dir.join(format!("{existing_sid}.jsonl"));
        fs::write(&existing_jsonl, "{\"type\":\"user\"}\n").unwrap();

        let mut argv_by_pane = HashMap::new();
        argv_by_pane.insert(
            "pane-old".to_string(),
            vec![
                "claude".to_string(),
                "--resume".to_string(),
                existing_sid.to_string(),
            ],
        );
        argv_by_pane.insert("pane-new".to_string(), vec!["claude".to_string()]);

        let old_pane = make_claude_pane("pane-old", &ws_str, None);
        let new_pane = make_claude_pane("pane-new", &ws_str, None);
        let all_panes = vec![old_pane.clone(), new_pane.clone()];

        let runtime = HerdrPaneRuntime {
            herdr_socket: "/tmp/test.sock".to_string(),
            home: home.to_string_lossy().to_string(),
            snapshot: SessionSnapshot {
                panes: all_panes.clone(),
                agents: Vec::new(),
            },
            argv_by_pane,
            process_by_pane: HashMap::new(),
            screen_text: None,
            codex_binding_report: std::sync::Arc::new(std::sync::Mutex::new(
                CodexBindingReport::default(),
            )),
            binding_cache: std::sync::Arc::new(CodexBindingCache::new()),
            agent_session_label_conflicts: std::collections::HashSet::new(),
            test_env_by_pid: HashMap::new(),
        };

        let old_ctx = make_ctx(&old_pane, &ws_str, &all_panes);
        let old_res = runtime.resolve_claude(&old_ctx).expect("bound pane resolves");
        match old_res {
            NativeTranscript::Claude { path, .. } => assert_eq!(PathBuf::from(path), existing_jsonl),
            other => panic!("unexpected transcript: {other:?}"),
        }

        // Unbound new pane in the SAME directory must NOT pick up existing_sid!
        let new_ctx = make_ctx(&new_pane, &ws_str, &all_panes);
        let err = runtime
            .resolve_claude(&new_ctx)
            .expect_err("unbound pane must not bleed old transcript");
        assert!(
            format!("{err:?}").contains("no_session_id"),
            "expected no_session_id, got {err:?}"
        );
    }

    #[test]
    fn claude_pid_session_file_rejects_pid_reuse_and_wrong_cwd() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = tmp.path().join(".claude");
        let sess_dir = cfg.join("sessions");
        fs::create_dir_all(&sess_dir).unwrap();
        let ws_a = tmp.path().join("repo-a");
        let ws_b = tmp.path().join("repo-b");
        fs::create_dir_all(&ws_a).unwrap();
        fs::create_dir_all(&ws_b).unwrap();

        let my_pid = std::process::id() as u64;
        let sid = "22222222-2222-4222-8222-222222222222";
        let actual_ticks = read_proc_start_ticks(my_pid).expect("linux proc start ticks");
        let proc_start_ms = read_proc_start_ms(my_pid).expect("linux proc start ms");
        let wrong_ticks = "999999999";

        // 1. Wrong procStart + 30s-earlier startedAt -> rejected
        fs::write(
            sess_dir.join(format!("{my_pid}.json")),
            json!({
                "pid": my_pid,
                "sessionId": sid,
                "cwd": ws_a.to_string_lossy(),
                "procStart": wrong_ticks,
                "startedAt": proc_start_ms - 30_000,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            read_claude_pid_session_id(&cfg, my_pid, &ws_a.to_string_lossy()),
            None
        );

        // 2. Wrong procStart + missing startedAt -> rejected
        fs::write(
            sess_dir.join(format!("{my_pid}.json")),
            json!({
                "pid": my_pid,
                "sessionId": sid,
                "cwd": ws_a.to_string_lossy(),
                "procStart": wrong_ticks,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            read_claude_pid_session_id(&cfg, my_pid, &ws_a.to_string_lossy()),
            None
        );

        // 3. No procStart + missing cwd -> rejected
        fs::write(
            sess_dir.join(format!("{my_pid}.json")),
            json!({
                "pid": my_pid,
                "sessionId": sid,
                "startedAt": proc_start_ms,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            read_claude_pid_session_id(&cfg, my_pid, &ws_a.to_string_lossy()),
            None
        );

        // 4. No procStart + missing startedAt -> rejected
        fs::write(
            sess_dir.join(format!("{my_pid}.json")),
            json!({
                "pid": my_pid,
                "sessionId": sid,
                "cwd": ws_a.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            read_claude_pid_session_id(&cfg, my_pid, &ws_a.to_string_lossy()),
            None
        );

        // 5. No procStart + startedAt off by 30s (>5s) -> rejected
        fs::write(
            sess_dir.join(format!("{my_pid}.json")),
            json!({
                "pid": my_pid,
                "sessionId": sid,
                "cwd": ws_a.to_string_lossy(),
                "startedAt": proc_start_ms - 30_000,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            read_claude_pid_session_id(&cfg, my_pid, &ws_a.to_string_lossy()),
            None
        );

        // 6. Valid exact procStart match -> accepted (and wrong cwd still rejected)
        fs::write(
            sess_dir.join(format!("{my_pid}.json")),
            json!({
                "pid": my_pid,
                "sessionId": sid,
                "cwd": ws_a.to_string_lossy(),
                "procStart": actual_ticks,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            read_claude_pid_session_id(&cfg, my_pid, &ws_a.to_string_lossy()),
            Some(sid.to_string())
        );
        assert_eq!(
            read_claude_pid_session_id(&cfg, my_pid, &ws_b.to_string_lossy()),
            None
        );

        // 7. Valid native file (no procStart, matching pid + cwd + startedAt within 5s) -> accepted
        fs::write(
            sess_dir.join(format!("{my_pid}.json")),
            json!({
                "pid": my_pid,
                "sessionId": sid,
                "cwd": ws_a.to_string_lossy(),
                "startedAt": proc_start_ms + 1_500,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            read_claude_pid_session_id(&cfg, my_pid, &ws_a.to_string_lossy()),
            Some(sid.to_string())
        );
    }

    #[test]
    fn wrapper_processes_recognized_for_claude_and_codex() {
        assert!(is_binary_named(
            &[
                "bash".to_string(),
                "/home/user/.local/share/codinghub/shims/claude".to_string(),
                "--model".to_string(),
                "haiku".to_string(),
            ],
            &["claude"]
        ));
        assert!(is_binary_named(
            &[
                "node".to_string(),
                "/usr/local/lib/node_modules/@openai/codex/bin/codex.js".to_string(),
                "-m".to_string(),
                "gpt-6-luna".to_string(),
            ],
            &["codex"]
        ));
        assert!(!is_binary_named(
            &["bash".to_string(), "-lc".to_string(), "echo hi".to_string()],
            &["claude", "codex"]
        ));
    }

    #[test]
    fn c793_wrapper_run_session_sh_resolves_child_claude_and_codex_with_isolated_env() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let host_home = tmp.path().join("host-home");
        let ws = tmp.path().join("repo");
        let claude_inst = tmp.path().join("instances").join("claude-1");
        let codex_inst = tmp.path().join("instances").join("codex-1");
        fs::create_dir_all(&host_home).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().to_string();

        // Seed Claude transcript inside isolated CLAUDE_CONFIG_DIR (NOT in host ~/.claude!)
        let claude_sid = "33333333-3333-4333-8333-333333333333";
        let claude_proj = claude_inst
            .join("projects")
            .join(claude_project_dir(&ws_str));
        fs::create_dir_all(&claude_proj).unwrap();
        let claude_jsonl = claude_proj.join(format!("{claude_sid}.jsonl"));
        fs::write(&claude_jsonl, "{\"type\":\"user\"}\n").unwrap();

        // Seed Codex rollout inside isolated CODEX_HOME (NOT in host ~/.codex!)
        let codex_sid = "44444444-4444-4444-8444-444444444444";
        let codex_sess = codex_inst.join("sessions").join("2026").join("12").join("15");
        fs::create_dir_all(&codex_sess).unwrap();
        let codex_jsonl = codex_sess.join(format!("rollout-{codex_sid}.jsonl"));
        fs::write(&codex_jsonl, "{\"type\":\"event_msg\"}\n").unwrap();

        let wrapper_argv = vec![
            "/bin/bash".to_string(),
            "-c".to_string(),
            "bash '/home/user/.agent-panel/instances/claude-1/run-session.sh'; exec /bin/bash"
                .to_string(),
        ];

        let claude_pane = make_claude_pane("t-claude-1", &ws_str, None);
        let codex_pane = HerdrPane {
            pane_id: "t-codex-1".to_string(),
            workspace_id: "ws-1".to_string(),
            tab_id: "tab-2".to_string(),
            focused: false,
            cwd: Some(ws_str.clone()),
            foreground_cwd: Some(ws_str.clone()),
            agent: Some("codex".to_string()),
            agent_kind: Some("codex".to_string()),
            agent_message: None,
            agent_status: AgentStatus::Idle,
            agent_session: None,
        };
        let all_panes = vec![claude_pane.clone(), codex_pane.clone()];

        let mut argv_by_pane = HashMap::new();
        argv_by_pane.insert("t-claude-1".to_string(), wrapper_argv.clone());
        argv_by_pane.insert("t-codex-1".to_string(), wrapper_argv.clone());

        let mut process_by_pane = HashMap::new();
        process_by_pane.insert(
            "t-claude-1".to_string(),
            PaneProcessInfo {
                pane_id: "t-claude-1".to_string(),
                shell_pid: Some(1000),
                foreground_process_group_id: Some(1001),
                tty: None,
                foreground_processes: vec![
                    PaneProcessInfoProcess {
                        pid: 1001,
                        name: "bash".to_string(),
                        argv0: Some("/bin/bash".to_string()),
                        argv: Some(wrapper_argv.clone()),
                        cmdline: None,
                        cwd: Some(ws_str.clone()),
                    },
                    PaneProcessInfoProcess {
                        pid: 1002,
                        name: "claude".to_string(),
                        argv0: Some("claude".to_string()),
                        argv: Some(vec![
                            "claude".to_string(),
                            "--resume".to_string(),
                            claude_sid.to_string(),
                        ]),
                        cmdline: None,
                        cwd: Some(ws_str.clone()),
                    },
                ],
            },
        );
        process_by_pane.insert(
            "t-codex-1".to_string(),
            PaneProcessInfo {
                pane_id: "t-codex-1".to_string(),
                shell_pid: Some(2000),
                foreground_process_group_id: Some(2001),
                tty: None,
                foreground_processes: vec![
                    PaneProcessInfoProcess {
                        pid: 2001,
                        name: "bash".to_string(),
                        argv0: Some("/bin/bash".to_string()),
                        argv: Some(wrapper_argv),
                        cmdline: None,
                        cwd: Some(ws_str.clone()),
                    },
                    PaneProcessInfoProcess {
                        pid: 2002,
                        name: "codex".to_string(),
                        argv0: Some("codex".to_string()),
                        argv: Some(vec![
                            "codex".to_string(),
                            "resume".to_string(),
                            codex_sid.to_string(),
                        ]),
                        cmdline: None,
                        cwd: Some(ws_str.clone()),
                    },
                ],
            },
        );

        let mut test_env_by_pid = HashMap::new();
        test_env_by_pid.insert(
            1002,
            HashMap::from([(
                "CLAUDE_CONFIG_DIR".to_string(),
                claude_inst.to_string_lossy().to_string(),
            )]),
        );
        test_env_by_pid.insert(
            2002,
            HashMap::from([(
                "CODEX_HOME".to_string(),
                codex_inst.to_string_lossy().to_string(),
            )]),
        );

        let runtime = HerdrPaneRuntime {
            herdr_socket: "/tmp/test.sock".to_string(),
            home: host_home.to_string_lossy().to_string(),
            snapshot: SessionSnapshot {
                panes: all_panes.clone(),
                agents: Vec::new(),
            },
            argv_by_pane,
            process_by_pane,
            // F4: legacy argv-sid resolution now requires a visible non-start screen.
            screen_text: Some("wrapper legacy codex screen\n".to_string()),
            codex_binding_report: std::sync::Arc::new(std::sync::Mutex::new(
                CodexBindingReport::default(),
            )),
            binding_cache: std::sync::Arc::new(CodexBindingCache::new()),
            agent_session_label_conflicts: std::collections::HashSet::new(),
            test_env_by_pid,
        };

        let claude_ctx = make_ctx(&claude_pane, &ws_str, &all_panes);
        match runtime
            .resolve_claude(&claude_ctx)
            .expect("wrapper child claude resolves")
        {
            NativeTranscript::Claude { path, .. } => {
                assert_eq!(PathBuf::from(path), claude_jsonl);
            }
            other => panic!("unexpected transcript: {other:?}"),
        }

        let codex_ctx = make_ctx(&codex_pane, &ws_str, &all_panes);
        match runtime
            .resolve_codex(&codex_ctx)
            .expect("wrapper child codex resolves")
        {
            NativeTranscript::Codex { path, .. } => {
                assert_eq!(PathBuf::from(path), codex_jsonl);
            }
            other => panic!("unexpected transcript: {other:?}"),
        }
    }

    #[test]
    fn c793r2_pi_bridge_v1_state_validates_version_pid_and_chunked_encoding() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let tmp = tempfile::tempdir().unwrap();
        let agent_dir = tmp.path().join("pi-agent");
        let ask_dir = agent_dir.join("herdr-web-ui-ask");
        std::fs::create_dir_all(&ask_dir).unwrap();
        let sess_dir = agent_dir.join("sessions");
        std::fs::create_dir_all(&sess_dir).unwrap();
        let session_file = sess_dir.join("pi-sess-1.jsonl");
        std::fs::write(&session_file, "{}\n").unwrap();

        let pid: u64 = 424242;
        let sock_path = ask_dir.join(format!("{pid}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let expected_sf = session_file.to_string_lossy().to_string();

        // Spawn mock Pi bridge answering /v1/state with chunked HTTP/1.1 JSON.
        let srv = std::thread::spawn(move || {
            let mut served = 0usize;
            for conn in listener.incoming().take(3) {
                let Ok(mut stream) = conn else {
                    break;
                };
                let mut req_buf = [0u8; 512];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                assert!(
                    req_str.starts_with("GET /v1/state HTTP/1.0\r\n"),
                    "must request /v1/state HTTP/1.0, got: {req_str:?}"
                );
                let body = match served {
                    0 => serde_json::json!({
                        "version": 1,
                        "pid": pid,
                        "sessionFile": expected_sf,
                    })
                    .to_string(),
                    1 => serde_json::json!({
                        "version": 1,
                        "pid": pid + 1,
                        "sessionFile": expected_sf,
                    })
                    .to_string(),
                    _ => serde_json::json!({
                        "version": 2,
                        "pid": pid,
                        "sessionFile": expected_sf,
                    })
                    .to_string(),
                };
                served += 1;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        assert_eq!(
            query_pi_bridge_session_file(&agent_dir, pid),
            Some(session_file.clone())
        );
        // Mismatched pid -> rejected
        assert_eq!(query_pi_bridge_session_file(&agent_dir, pid), None);
        // Mismatched version -> rejected
        assert_eq!(query_pi_bridge_session_file(&agent_dir, pid), None);
        srv.join().unwrap();
    }

    #[test]
    fn c793r2_kimi_resolves_presence_json_legacy_lock_and_kimi_code_home() {
        let tmp = tempfile::tempdir().unwrap();
        let host_home = tmp.path().join("host-home");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&host_home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        // Case A: new Kimi CLI presence/<pid>-<uuid>.json under KIMI_CODE_HOME
        let kimi_inst_a = tmp.path().join("inst-kimi-a");
        let sess_a = kimi_inst_a
            .join("sessions")
            .join("wd_codinghub_596f0cbe2b6a")
            .join("session_52b6ddf1-f426-40f3-ae2a-ef3347b3c989");
        std::fs::create_dir_all(sess_a.join("presence")).unwrap();
        std::fs::create_dir_all(sess_a.join("agents").join("main")).unwrap();
        let wire_a = sess_a.join("agents").join("main").join("wire.jsonl");
        std::fs::write(&wire_a, "{\"role\":\"user\",\"content\":\"hi\"}\n").unwrap();
        std::fs::write(
            sess_a.join("presence").join("31002-0db10eed.json"),
            r#"{"version":1,"pid":31002,"hostname":"debian","startedAt":1797306105331}"#,
        )
        .unwrap();

        // Case B: legacy locks/sessions/<sid>.lock under KIMI_CODE_HOME
        let kimi_inst_b = tmp.path().join("inst-kimi-b");
        let sess_b_id = "session_legacy_222";
        let sess_b = kimi_inst_b
            .join("sessions")
            .join("wd_codinghub_999999")
            .join(sess_b_id);
        std::fs::create_dir_all(kimi_inst_b.join("locks").join("sessions")).unwrap();
        std::fs::create_dir_all(sess_b.join("agents").join("main")).unwrap();
        let wire_b = sess_b.join("agents").join("main").join("wire.jsonl");
        std::fs::write(&wire_b, "{\"role\":\"user\",\"content\":\"legacy\"}\n").unwrap();
        std::fs::write(
            kimi_inst_b
                .join("locks")
                .join("sessions")
                .join(format!("{sess_b_id}.lock")),
            r#"{"pid":32002,"hostname":"debian","startedAt":1797306105999}"#,
        )
        .unwrap();

        let ws_str = ws.to_string_lossy().to_string();
        let wrapper_argv = vec![
            "/bin/bash".to_string(),
            "-c".to_string(),
            "bash '/home/user/.agent-panel/instances/kimi-1/run-session.sh'; exec /bin/bash"
                .to_string(),
        ];
        let mk_kimi_pane = |id: &str| HerdrPane {
            pane_id: id.to_string(),
            workspace_id: "ws-1".to_string(),
            tab_id: format!("tab-{id}"),
            focused: false,
            cwd: Some(ws_str.clone()),
            foreground_cwd: Some(ws_str.clone()),
            agent: Some("kimi".to_string()),
            agent_kind: Some("kimi".to_string()),
            agent_message: None,
            agent_status: AgentStatus::Idle,
            agent_session: None,
        };
        let pane_a = mk_kimi_pane("t-kimi-a");
        let pane_b = mk_kimi_pane("t-kimi-b");
        let all_panes = vec![pane_a.clone(), pane_b.clone()];

        let mut argv_by_pane = HashMap::new();
        argv_by_pane.insert("t-kimi-a".to_string(), wrapper_argv.clone());
        argv_by_pane.insert("t-kimi-b".to_string(), wrapper_argv.clone());

        let mut process_by_pane = HashMap::new();
        process_by_pane.insert(
            "t-kimi-a".to_string(),
            PaneProcessInfo {
                pane_id: "t-kimi-a".to_string(),
                shell_pid: Some(31000),
                foreground_process_group_id: Some(31001),
                tty: None,
                foreground_processes: vec![
                    PaneProcessInfoProcess {
                        pid: 31001,
                        name: "bash".to_string(),
                        argv0: Some("/bin/bash".to_string()),
                        argv: Some(wrapper_argv.clone()),
                        cmdline: None,
                        cwd: Some(ws_str.clone()),
                    },
                    PaneProcessInfoProcess {
                        pid: 31002,
                        name: "kimi-code".to_string(),
                        argv0: Some("kimi-code".to_string()),
                        argv: Some(vec!["kimi-code".to_string()]),
                        cmdline: None,
                        cwd: Some(ws_str.clone()),
                    },
                ],
            },
        );
        process_by_pane.insert(
            "t-kimi-b".to_string(),
            PaneProcessInfo {
                pane_id: "t-kimi-b".to_string(),
                shell_pid: Some(32000),
                foreground_process_group_id: Some(32001),
                tty: None,
                foreground_processes: vec![
                    PaneProcessInfoProcess {
                        pid: 32001,
                        name: "bash".to_string(),
                        argv0: Some("/bin/bash".to_string()),
                        argv: Some(wrapper_argv),
                        cmdline: None,
                        cwd: Some(ws_str.clone()),
                    },
                    PaneProcessInfoProcess {
                        pid: 32002,
                        name: "kimi".to_string(),
                        argv0: Some("kimi".to_string()),
                        argv: Some(vec!["kimi".to_string()]),
                        cmdline: None,
                        cwd: Some(ws_str.clone()),
                    },
                ],
            },
        );

        let mut test_env_by_pid = HashMap::new();
        test_env_by_pid.insert(
            31002,
            HashMap::from([(
                "KIMI_CODE_HOME".to_string(),
                kimi_inst_a.to_string_lossy().to_string(),
            )]),
        );
        test_env_by_pid.insert(
            32002,
            HashMap::from([(
                "KIMI_CODE_HOME".to_string(),
                kimi_inst_b.to_string_lossy().to_string(),
            )]),
        );

        let runtime = HerdrPaneRuntime {
            herdr_socket: "/tmp/test.sock".to_string(),
            home: host_home.to_string_lossy().to_string(),
            snapshot: SessionSnapshot {
                panes: all_panes.clone(),
                agents: Vec::new(),
            },
            argv_by_pane,
            process_by_pane,
            screen_text: None,
            codex_binding_report: std::sync::Arc::new(std::sync::Mutex::new(
                CodexBindingReport::default(),
            )),
            binding_cache: std::sync::Arc::new(CodexBindingCache::new()),
            agent_session_label_conflicts: std::collections::HashSet::new(),
            test_env_by_pid,
        };

        let ctx_a = make_ctx(&pane_a, &ws_str, &all_panes);
        match runtime
            .resolve_kimi(&ctx_a)
            .expect("kimi presence/<pid>-*.json must resolve")
        {
            NativeTranscript::Kimi { path, .. } => assert_eq!(PathBuf::from(path), wire_a),
            other => panic!("unexpected transcript: {other:?}"),
        }

        let ctx_b = make_ctx(&pane_b, &ws_str, &all_panes);
        match runtime
            .resolve_kimi(&ctx_b)
            .expect("kimi legacy locks/sessions/*.lock must resolve")
        {
            NativeTranscript::Kimi { path, .. } => assert_eq!(PathBuf::from(path), wire_b),
            other => panic!("unexpected transcript: {other:?}"),
        }
    }

    #[test]
    fn c793r3_opencode_never_crosstalks_history_subcli_and_matches_new_session_only() {
        let tmp = tempfile::tempdir().unwrap();
        let host_home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&host_home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().to_string();

        let db_path = tmp.path().join("opencode.db");
        let my_pid = u64::from(std::process::id());
        let proc_start_ms = read_proc_start_ms(my_pid).expect("linux proc start ms");

        // Seed SQLite with an older historical subcli session (60s before process start).
        let init_status = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                "import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute('CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, time_created INTEGER, time_updated INTEGER)')
con.execute('INSERT INTO session_v2 VALUES (?, ?, ?, ?)', ('ses_old_subcli_1', sys.argv[2], int(sys.argv[3]), int(sys.argv[3])))
con.commit()
",
            )
            .arg(&db_path)
            .arg(&ws_str)
            .arg((proc_start_ms - 60_000).to_string())
            .status()
            .expect("seed opencode sqlite");
        assert!(init_status.success());

        let mk_oc_pane = |id: &str| HerdrPane {
            pane_id: id.to_string(),
            workspace_id: "ws-1".to_string(),
            tab_id: format!("tab-{id}"),
            focused: false,
            cwd: Some(ws_str.clone()),
            foreground_cwd: Some(ws_str.clone()),
            agent: Some("opencode".to_string()),
            agent_kind: Some("opencode".to_string()),
            agent_message: None,
            agent_status: AgentStatus::Idle,
            agent_session: None,
        };
        let pane1 = mk_oc_pane("t-oc-1");
        let all_panes_1 = vec![pane1.clone()];

        let mut process_by_pane = HashMap::new();
        process_by_pane.insert(
            "t-oc-1".to_string(),
            PaneProcessInfo {
                pane_id: "t-oc-1".to_string(),
                shell_pid: Some(my_pid),
                foreground_process_group_id: Some(my_pid),
                tty: None,
                foreground_processes: vec![PaneProcessInfoProcess {
                    pid: my_pid,
                    name: "opencode".to_string(),
                    argv0: Some("opencode".to_string()),
                    argv: Some(vec!["opencode".to_string()]),
                    cmdline: None,
                    cwd: Some(ws_str.clone()),
                }],
            },
        );

        let mut test_env_by_pid = HashMap::new();
        test_env_by_pid.insert(
            my_pid,
            HashMap::from([("OPENCODE_DB".to_string(), db_path.to_string_lossy().to_string())]),
        );

        let runtime = HerdrPaneRuntime {
            herdr_socket: "/tmp/test.sock".to_string(),
            home: host_home.to_string_lossy().to_string(),
            snapshot: SessionSnapshot {
                panes: all_panes_1.clone(),
                agents: Vec::new(),
            },
            argv_by_pane: HashMap::new(),
            process_by_pane: process_by_pane.clone(),
            screen_text: None,
            codex_binding_report: std::sync::Arc::new(std::sync::Mutex::new(
                CodexBindingReport::default(),
            )),
            binding_cache: std::sync::Arc::new(CodexBindingCache::new()),
            agent_session_label_conflicts: std::collections::HashSet::new(),
            test_env_by_pid: test_env_by_pid.clone(),
        };

        // 1) Brand-new opencode pane MUST NOT crosstalk to historical subcli session.
        let ctx1 = make_ctx(&pane1, &ws_str, &all_panes_1);
        let err = runtime
            .resolve_opencode(&ctx1)
            .expect_err("must not attach old subcli session");
        assert!(format!("{err:?}").contains("no_session_id"));

        // 2) After a session is created >= proc_start_ms, it MUST resolve cleanly.
        let ins_status = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                "import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute('INSERT INTO session_v2 VALUES (?, ?, ?, ?)', ('ses_new_live_1', sys.argv[2], int(sys.argv[3]), int(sys.argv[3])))
con.commit()
",
            )
            .arg(&db_path)
            .arg(&ws_str)
            .arg((proc_start_ms + 1_000).to_string())
            .status()
            .expect("insert live opencode session");
        assert!(ins_status.success());

        match runtime
            .resolve_opencode(&ctx1)
            .expect("newly created opencode session must resolve")
        {
            NativeTranscript::Opencode { session, .. } => assert_eq!(session, "ses_new_live_1"),
            other => panic!("unexpected transcript: {other:?}"),
        }

        // 3) Second unbound opencode pane in same cwd -> refuse to guess (zero crosstalk).
        let pane2 = mk_oc_pane("t-oc-2");
        let all_panes_2 = vec![pane1.clone(), pane2.clone()];
        let ctx_two_unbound = make_ctx(&pane1, &ws_str, &all_panes_2);
        let err2 = runtime
            .resolve_opencode(&ctx_two_unbound)
            .expect_err("two unbound opencode panes in same cwd must not guess");
        assert!(format!("{err2:?}").contains("no_session_id"));

        // 4) If pane2 explicitly claims `ses_new_live_1`, pane1 must skip it and stay unbound.
        let mut proc_claimed = process_by_pane;
        proc_claimed.insert(
            "t-oc-2".to_string(),
            PaneProcessInfo {
                pane_id: "t-oc-2".to_string(),
                shell_pid: Some(99999),
                foreground_process_group_id: Some(99999),
                tty: None,
                foreground_processes: vec![PaneProcessInfoProcess {
                    pid: 99999,
                    name: "opencode".to_string(),
                    argv0: Some("opencode".to_string()),
                    argv: Some(vec![
                        "opencode".to_string(),
                        "--session".to_string(),
                        "ses_new_live_1".to_string(),
                    ]),
                    cmdline: None,
                    cwd: Some(ws_str.clone()),
                }],
            },
        );
        let runtime_claimed = HerdrPaneRuntime {
            herdr_socket: "/tmp/test.sock".to_string(),
            home: host_home.to_string_lossy().to_string(),
            snapshot: SessionSnapshot {
                panes: all_panes_2.clone(),
                agents: Vec::new(),
            },
            argv_by_pane: HashMap::new(),
            process_by_pane: proc_claimed,
            screen_text: None,
            codex_binding_report: std::sync::Arc::new(std::sync::Mutex::new(
                CodexBindingReport::default(),
            )),
            binding_cache: std::sync::Arc::new(CodexBindingCache::new()),
            agent_session_label_conflicts: std::collections::HashSet::new(),
            test_env_by_pid,
        };
        let err3 = runtime_claimed
            .resolve_opencode(&ctx_two_unbound)
            .expect_err("claimed session must be excluded");
        assert!(format!("{err3:?}").contains("no_session_id"));
    }

    fn make_opencode_pane(pane_id: &str, cwd: &str) -> HerdrPane {
        HerdrPane {
            pane_id: pane_id.to_string(),
            workspace_id: "ws-1".to_string(),
            tab_id: format!("tab-{pane_id}"),
            focused: false,
            cwd: Some(cwd.to_string()),
            foreground_cwd: Some(cwd.to_string()),
            agent: Some("opencode".to_string()),
            agent_kind: Some("opencode".to_string()),
            agent_message: None,
            agent_status: AgentStatus::Idle,
            agent_session: None,
        }
    }

    fn opencode_runtime_with_db(
        home: &Path,
        db_path: &Path,
        panes: Vec<HerdrPane>,
        pid: u64,
        ws: &str,
    ) -> HerdrPaneRuntime {
        let pane = panes[0].clone();
        let mut process_by_pane = HashMap::new();
        process_by_pane.insert(
            pane.pane_id.clone(),
            PaneProcessInfo {
                pane_id: pane.pane_id.clone(),
                shell_pid: Some(pid),
                foreground_process_group_id: Some(pid),
                tty: None,
                foreground_processes: vec![PaneProcessInfoProcess {
                    pid,
                    name: "opencode".to_string(),
                    argv0: Some("opencode".to_string()),
                    argv: Some(vec!["opencode".to_string()]),
                    cmdline: None,
                    cwd: Some(ws.to_string()),
                }],
            },
        );
        let test_env_by_pid = HashMap::from([(
            pid,
            HashMap::from([(
                "OPENCODE_DB".to_string(),
                db_path.to_string_lossy().to_string(),
            )]),
        )]);
        HerdrPaneRuntime {
            herdr_socket: "/tmp/test.sock".to_string(),
            home: home.to_string_lossy().to_string(),
            snapshot: SessionSnapshot {
                panes,
                agents: Vec::new(),
            },
            argv_by_pane: HashMap::new(),
            process_by_pane,
            screen_text: None,
            codex_binding_report: std::sync::Arc::new(std::sync::Mutex::new(
                CodexBindingReport::default(),
            )),
            binding_cache: std::sync::Arc::new(CodexBindingCache::new()),
            agent_session_label_conflicts: std::collections::HashSet::new(),
            test_env_by_pid,
        }
    }

    fn exec_python_script(script: &str, args: &[&str]) {
        let status = std::process::Command::new("python3")
            .arg("-c")
            .arg(script)
            .args(args)
            .status()
            .expect("run python3");
        assert!(status.success(), "python3 script failed");
    }

    #[test]
    fn opencode_lookup_v1_session_table_resolves_unique_cwd_hit_without_explicit_session_id() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().to_string();
        let db_path = tmp.path().join("opencode.db");
        let pid = u64::from(std::process::id());
        let proc_start_ms = read_proc_start_ms(pid).expect("linux proc start ms");
        let created = (proc_start_ms + 1_000).to_string();
        let db_str = db_path.to_string_lossy().to_string();
        exec_python_script(
            "import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute('CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER)')
con.execute('INSERT INTO session VALUES (?, ?, ?, ?, ?)', ('ses_v1_only', sys.argv[2], 'v1', int(sys.argv[3]), int(sys.argv[3])))
con.commit()
",
            &[&db_str, &ws_str, &created],
        );

        let pane = make_opencode_pane("t-oc-v1", &ws_str);
        let panes = vec![pane.clone()];
        let runtime = opencode_runtime_with_db(&home, &db_path, panes.clone(), pid, &ws_str);
        let ctx = make_ctx(&pane, &ws_str, &panes);
        match runtime
            .resolve_opencode(&ctx)
            .expect("v1 session table must resolve unique cwd hit")
        {
            NativeTranscript::Opencode { session, .. } => assert_eq!(session, "ses_v1_only"),
            other => panic!("unexpected transcript: {other:?}"),
        }
    }

    #[test]
    fn opencode_lookup_v2_session_v2_table_resolves_backward_compat_hit() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().to_string();
        let db_path = tmp.path().join("opencode.db");
        let pid = u64::from(std::process::id());
        let proc_start_ms = read_proc_start_ms(pid).expect("linux proc start ms");
        let created = (proc_start_ms + 1_000).to_string();
        let db_str = db_path.to_string_lossy().to_string();
        exec_python_script(
            "import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute('CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, time_created INTEGER, time_updated INTEGER)')
con.execute('INSERT INTO session_v2 VALUES (?, ?, ?, ?)', ('ses_v2_only', sys.argv[2], int(sys.argv[3]), int(sys.argv[3])))
con.commit()
",
            &[&db_str, &ws_str, &created],
        );

        let pane = make_opencode_pane("t-oc-v2", &ws_str);
        let panes = vec![pane.clone()];
        let runtime = opencode_runtime_with_db(&home, &db_path, panes.clone(), pid, &ws_str);
        let ctx = make_ctx(&pane, &ws_str, &panes);
        match runtime
            .resolve_opencode(&ctx)
            .expect("session_v2 table must still resolve backward compat hit")
        {
            NativeTranscript::Opencode { session, .. } => assert_eq!(session, "ses_v2_only"),
            other => panic!("unexpected transcript: {other:?}"),
        }
    }

    #[test]
    fn opencode_lookup_prefers_session_table_and_falls_back_to_session_v2() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("opencode.db");
        let cwd = "/tmp/ws-both";
        exec_python_script(
            "import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute('CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, time_created INTEGER, time_updated INTEGER)')
con.execute('CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, time_created INTEGER, time_updated INTEGER)')
con.execute('INSERT INTO session VALUES (?, ?, ?, ?)', ('ses_v1_pref', sys.argv[2], 2000, 2000))
con.execute('INSERT INTO session_v2 VALUES (?, ?, ?, ?)', ('ses_v2_fallback', sys.argv[2], 1000, 1000))
con.commit()
",
            &[&db_path.to_string_lossy(), cwd],
        );
        let claimed = std::collections::HashSet::new();
        assert_eq!(
            lookup_opencode_session_by_cwd(&db_path, cwd, 1_000, &claimed).as_deref(),
            Some("ses_v1_pref"),
            "both tables present must prefer session"
        );

        exec_python_script(
            "import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute('DELETE FROM session')
con.commit()
",
            &[&db_path.to_string_lossy()],
        );
        assert_eq!(
            lookup_opencode_session_by_cwd(&db_path, cwd, 1_000, &claimed).as_deref(),
            Some("ses_v2_fallback"),
            "when session yields no row must fall back to session_v2"
        );
    }

    #[test]
    fn opencode_lookup_excludes_claimed_sids_and_selects_unclaimed() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("opencode.db");
        let cwd = "/tmp/ws-claimed";
        exec_python_script(
            "import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute('CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, time_created INTEGER, time_updated INTEGER)')
con.execute('INSERT INTO session VALUES (?, ?, ?, ?)', ('ses_new', sys.argv[2], 1000, 2000))
con.execute('INSERT INTO session VALUES (?, ?, ?, ?)', ('ses_other', sys.argv[2], 1000, 1500))
con.commit()
",
            &[&db_path.to_string_lossy(), cwd],
        );
        let mut claimed = std::collections::HashSet::new();
        assert_eq!(
            lookup_opencode_session_by_cwd(&db_path, cwd, 1_000, &claimed).as_deref(),
            Some("ses_new")
        );

        claimed.insert("ses_new".to_string());
        assert_eq!(
            lookup_opencode_session_by_cwd(&db_path, cwd, 1_000, &claimed).as_deref(),
            Some("ses_other"),
            "claimed session must be skipped in favor of unclaimed one"
        );

        let mut claimed_other = std::collections::HashSet::new();
        claimed_other.insert("ses_other".to_string());
        assert_eq!(
            lookup_opencode_session_by_cwd(&db_path, cwd, 1_000, &claimed_other).as_deref(),
            Some("ses_new")
        );

        claimed.insert("ses_other".to_string());
        assert_eq!(
            lookup_opencode_session_by_cwd(&db_path, cwd, 1_000, &claimed),
            None,
            "all claimed sessions must yield no match"
        );
    }

    #[test]
    fn opencode_lookup_ignores_sessions_before_min_created_ms() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("opencode.db");
        let cwd = "/tmp/ws-window";
        exec_python_script(
            "import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute('CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, time_created INTEGER, time_updated INTEGER)')
con.execute('INSERT INTO session VALUES (?, ?, ?, ?)', ('ses_before_window', sys.argv[2], 999, 99999))
con.execute('INSERT INTO session VALUES (?, ?, ?, ?)', ('ses_in_window', sys.argv[2], 1000, 1000))
con.commit()
",
            &[&db_path.to_string_lossy(), cwd],
        );
        let claimed = std::collections::HashSet::new();
        assert_eq!(
            lookup_opencode_session_by_cwd(&db_path, cwd, 1_000, &claimed).as_deref(),
            Some("ses_in_window"),
            "session with time_created below min_created_ms must be ignored despite newer time_updated"
        );
        assert_eq!(
            lookup_opencode_session_by_cwd(&db_path, cwd, 1_001, &claimed),
            None,
            "nothing at or after min_created_ms must yield no match"
        );
    }

    #[test]
    fn opencode_lookup_multi_candidate_and_unbound_sibling_ambiguity_protection() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        let other_ws = tmp.path().join("other-ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&other_ws).unwrap();
        let ws_str = ws.to_string_lossy().to_string();
        let other_ws_str = other_ws.to_string_lossy().to_string();
        let db_path = tmp.path().join("opencode.db");
        let pid = u64::from(std::process::id());
        let proc_start_ms = read_proc_start_ms(pid).expect("linux proc start ms");
        let created_a = (proc_start_ms + 100).to_string();
        let created_b = (proc_start_ms + 200).to_string();
        let db_str = db_path.to_string_lossy().to_string();
        exec_python_script(
            "import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute('CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, time_created INTEGER, time_updated INTEGER)')
con.execute('INSERT INTO session VALUES (?, ?, ?, ?)', ('ses_candidate_old', sys.argv[2], int(sys.argv[3]), int(sys.argv[3])))
con.execute('INSERT INTO session VALUES (?, ?, ?, ?)', ('ses_candidate_new', sys.argv[2], int(sys.argv[4]), int(sys.argv[4])))
con.commit()
",
            &[&db_str, &ws_str, &created_a, &created_b],
        );

        let claimed = std::collections::HashSet::new();
        assert_eq!(
            lookup_opencode_session_by_cwd(&db_path, &ws_str, proc_start_ms, &claimed).as_deref(),
            Some("ses_candidate_new"),
            "multiple same-cwd candidates must deterministically pick newest"
        );

        let pane1 = make_opencode_pane("t-oc-multi-1", &ws_str);
        let pane2 = make_opencode_pane("t-oc-multi-2", &ws_str);
        let panes_ambiguous = vec![pane1.clone(), pane2.clone()];
        let runtime =
            opencode_runtime_with_db(&home, &db_path, panes_ambiguous.clone(), pid, &ws_str);
        let ctx_ambiguous = make_ctx(&pane1, &ws_str, &panes_ambiguous);
        let err = runtime
            .resolve_opencode(&ctx_ambiguous)
            .expect_err("two unbound opencode panes in same cwd must not guess");
        assert!(
            format!("{err:?}").contains("no_session_id"),
            "expected no_session_id, got {err:?}"
        );

        let pane_other = make_opencode_pane("t-oc-multi-other", &other_ws_str);
        let panes_other_cwd = vec![pane1.clone(), pane_other];
        let runtime_other =
            opencode_runtime_with_db(&home, &db_path, panes_other_cwd.clone(), pid, &ws_str);
        let ctx_other = make_ctx(&pane1, &ws_str, &panes_other_cwd);
        match runtime_other
            .resolve_opencode(&ctx_other)
            .expect("unbound sibling in another cwd must not block resolution")
        {
            NativeTranscript::Opencode { session, .. } => {
                assert_eq!(session, "ses_candidate_new")
            }
            other => panic!("unexpected transcript: {other:?}"),
        }
    }

    #[test]
    fn c793r3_omp_resolves_session_owners_lock_fd_and_xdg_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let proc_home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        let lock_dir = proc_home.join(".omp").join("run").join("session-owners");
        let xdg_data = tmp.path().join("xdg-data");
        let xdg_sess_dir = xdg_data.join("omp").join("sessions");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&lock_dir).unwrap();
        std::fs::create_dir_all(&xdg_sess_dir).unwrap();

        let sid = "01a27814-75d0-754c-8087-e2ac8801232a";
        let lock_path = lock_dir.join(format!("{sid}.lock"));
        std::fs::write(&lock_path, "locked").unwrap();
        // Hold a real open FD to `<omp_root>/run/session-owners/<sid>.lock` in this process.
        let _held_lock_fd = std::fs::File::open(&lock_path).unwrap();

        // Also put an unrelated old jsonl in sessions dir to verify zero crosstalk before flush.
        std::fs::write(xdg_sess_dir.join("unrelated-old.jsonl"), "{}\n").unwrap();

        let ws_str = ws.to_string_lossy().to_string();
        let my_pid = u64::from(std::process::id());
        let omp_pane = HerdrPane {
            pane_id: "t-omp-1".to_string(),
            workspace_id: "ws-1".to_string(),
            tab_id: "tab-omp-1".to_string(),
            focused: false,
            cwd: Some(ws_str.clone()),
            foreground_cwd: Some(ws_str.clone()),
            agent: Some("omp".to_string()),
            agent_kind: Some("omp".to_string()),
            agent_message: None,
            agent_status: AgentStatus::Idle,
            agent_session: None,
        };
        let all_panes = vec![omp_pane.clone()];
        let mut process_by_pane = HashMap::new();
        process_by_pane.insert(
            "t-omp-1".to_string(),
            PaneProcessInfo {
                pane_id: "t-omp-1".to_string(),
                shell_pid: Some(my_pid),
                foreground_process_group_id: Some(my_pid),
                tty: None,
                foreground_processes: vec![PaneProcessInfoProcess {
                    pid: my_pid,
                    name: "omp".to_string(),
                    argv0: Some("omp".to_string()),
                    argv: Some(vec!["omp".to_string()]),
                    cmdline: None,
                    cwd: Some(ws_str.clone()),
                }],
            },
        );
        let mut test_env_by_pid = HashMap::new();
        test_env_by_pid.insert(
            my_pid,
            HashMap::from([
                ("HOME".to_string(), proc_home.to_string_lossy().to_string()),
                (
                    "XDG_DATA_HOME".to_string(),
                    xdg_data.to_string_lossy().to_string(),
                ),
            ]),
        );

        let runtime = HerdrPaneRuntime {
            herdr_socket: "/tmp/test.sock".to_string(),
            home: proc_home.to_string_lossy().to_string(),
            snapshot: SessionSnapshot {
                panes: all_panes.clone(),
                agents: Vec::new(),
            },
            argv_by_pane: HashMap::new(),
            process_by_pane,
            screen_text: None,
            codex_binding_report: std::sync::Arc::new(std::sync::Mutex::new(
                CodexBindingReport::default(),
            )),
            binding_cache: std::sync::Arc::new(CodexBindingCache::new()),
            agent_session_label_conflicts: std::collections::HashSet::new(),
            test_env_by_pid,
        };

        let ctx = make_ctx(&omp_pane, &ws_str, &all_panes);
        // Before the matching jsonl is created on disk -> must return no_session_path (not unrelated-old.jsonl).
        let err = runtime
            .resolve_omp(&ctx)
            .expect_err("must not crosstalk before jsonl exists");
        assert!(format!("{err:?}").contains("no_session_path"));

        // Once the matching jsonl exists under $XDG_DATA_HOME/omp/sessions -> resolves cleanly!
        let expected_jsonl = xdg_sess_dir.join(format!("2026-12-15_{sid}.jsonl"));
        std::fs::write(&expected_jsonl, "{}\n").unwrap();
        match runtime
            .resolve_omp(&ctx)
            .expect("omp session-owners lock FD must resolve jsonl")
        {
            NativeTranscript::Omp { path, .. } => assert_eq!(PathBuf::from(path), expected_jsonl),
            other => panic!("unexpected transcript: {other:?}"),
        }
    }

    #[test]
    fn c793r4_opencode_session_part_reads_reasoning_text_tool_and_iso_ts() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("opencode.db");
        let sid = "ses_r4_parts_1";
        let status = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                "import json, sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute('CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, time_created INTEGER, time_updated INTEGER, revert TEXT)')
con.execute('CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, type TEXT, time_created INTEGER, data TEXT)')
con.execute('CREATE TABLE session_part (message_id TEXT, session_id TEXT, ordinal INTEGER, type TEXT, data TEXT)')
con.execute('INSERT INTO session_v2 VALUES (?, ?, ?, ?, ?)', (sys.argv[2], '/tmp/ws', 1765770000123, 1765770005456, None))
con.execute('INSERT INTO session_message VALUES (?, ?, ?, ?, ?, ?)', ('msg_u1', sys.argv[2], 0, 'user', 1765770000123, json.dumps({'text': 'test,收到请回1'})))
con.execute('INSERT INTO session_message VALUES (?, ?, ?, ?, ?, ?)', ('msg_a1', sys.argv[2], 1, 'assistant', 1765770002456, json.dumps({'content': []})))
con.execute('INSERT INTO session_part VALUES (?, ?, ?, ?, ?)', ('msg_a1', sys.argv[2], 0, 'reasoning', json.dumps({'type': 'reasoning', 'text': 'thinking about 1'})))
con.execute('INSERT INTO session_part VALUES (?, ?, ?, ?, ?)', ('msg_a1', sys.argv[2], 1, 'tool', json.dumps({'type': 'tool', 'tool': 'bash', 'state': {'title': 'run echo', 'input': {'cmd': 'echo 1'}, 'output': '1'}})))
con.execute('INSERT INTO session_part VALUES (?, ?, ?, ?, ?)', ('msg_a1', sys.argv[2], 2, 'text', json.dumps({'type': 'text', 'text': '1'})))
con.commit()
",
            )
            .arg(&db_path)
            .arg(sid)
            .status()
            .expect("seed opencode session_part db");
        assert!(status.success());

        let conv = read_opencode_conversation_readonly(&db_path, sid)
            .expect("must read opencode conversation with session_part");
        assert_eq!(conv.turns.len(), 2, "must have user + assistant turns");
        let u_ts = conv.turns[0]
            .ts
            .as_deref()
            .expect("user turn must have ISO-8601 ts");
        assert!(u_ts.ends_with('Z') && u_ts.contains('T'), "u_ts={u_ts}");
        let a_ts = conv.turns[1]
            .ts
            .as_deref()
            .expect("assistant turn must have ISO-8601 ts");
        assert!(a_ts.ends_with('Z') && a_ts.contains('T'), "a_ts={a_ts}");
        assert_eq!(
            conv.turns[1].parts.len(),
            3,
            "assistant turn must include thinking + tool + text parts"
        );
        let serialized = serde_json::to_value(&conv.turns[1].parts).unwrap();
        assert_eq!(serialized[0]["kind"], "thinking");
        assert_eq!(serialized[0]["text"], "thinking about 1");
        assert_eq!(serialized[1]["kind"], "tool");
        assert_eq!(serialized[1]["name"], "bash");
        assert_eq!(serialized[2]["kind"], "text");
        assert_eq!(serialized[2]["text"], "1");
    }

    #[test]
    fn read_opencode_conversation_reads_v1_message_and_part_tables() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("opencode.db");
        let sid = "ses_v1_legacy_1";
        let status = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                "import json, sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute('CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER)')
con.execute('CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT)')
con.execute('CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT)')
con.execute('INSERT INTO session VALUES (?, ?, ?, ?, ?)', (sys.argv[2], '/tmp/ws', 'v1 chat', 1765770000000, 1765770006000))
con.execute('INSERT INTO message VALUES (?, ?, ?, ?, ?)', ('msg_a1', sys.argv[2], 1765770002456, 1765770005456, json.dumps({'role': 'assistant', 'time': {'created': 1765770002456}})))
con.execute('INSERT INTO message VALUES (?, ?, ?, ?, ?)', ('msg_u1', sys.argv[2], 1765770000123, 1765770000123, json.dumps({'role': 'user', 'time': {'created': 1765770000123}})))
con.execute('INSERT INTO part VALUES (?, ?, ?, ?, ?, ?)', ('prt_u1_0', 'msg_u1', sys.argv[2], 1765770000124, 1765770000124, json.dumps({'type': 'text', 'text': 'v1 你好'})))
con.execute('INSERT INTO part VALUES (?, ?, ?, ?, ?, ?)', ('prt_a1_2', 'msg_a1', sys.argv[2], 1765770003459, 1765770003459, json.dumps({'type': 'text', 'text': 'v1 回复'})))
con.execute('INSERT INTO part VALUES (?, ?, ?, ?, ?, ?)', ('prt_a1_0', 'msg_a1', sys.argv[2], 1765770002460, 1765770002460, json.dumps({'type': 'reasoning', 'text': 'v1 thinking'})))
con.execute('INSERT INTO part VALUES (?, ?, ?, ?, ?, ?)', ('prt_a1_1', 'msg_a1', sys.argv[2], 1765770002461, 1765770002461, json.dumps({'type': 'tool', 'tool': 'bash', 'state': {'title': 'run echo', 'input': {'cmd': 'echo 1'}, 'output': '1'}})))
con.execute('INSERT INTO part VALUES (?, ?, ?, ?, ?, ?)', ('prt_a1_3', 'msg_a1', sys.argv[2], 1765770003460, 1765770003460, json.dumps({'type': 'step-start'})))
con.execute('INSERT INTO part VALUES (?, ?, ?, ?, ?, ?)', ('prt_a1_4', 'msg_a1', sys.argv[2], 1765770003461, 1765770003461, json.dumps({'type': 'text'})))
con.execute('INSERT INTO part VALUES (?, ?, ?, ?, ?, ?)', ('prt_a1_5', 'msg_a1', sys.argv[2], 1765770003462, 1765770003462, '{not valid json'))
con.commit()
",
            )
            .arg(&db_path)
            .arg(sid)
            .status()
            .expect("seed opencode v1 message/part db");
        assert!(status.success());
        let before_bytes = std::fs::read(&db_path).unwrap();

        let conv = read_opencode_conversation_readonly(&db_path, sid)
            .expect("must read opencode conversation with v1 message/part tables");
        assert_eq!(conv.turns.len(), 2, "must have user + assistant turns");
        assert_eq!(conv.turns[0].role, TurnRole::User);
        assert_eq!(conv.turns[1].role, TurnRole::Assistant);
        let u_ts = conv.turns[0]
            .ts
            .as_deref()
            .expect("user turn must have ISO-8601 ts");
        let a_ts = conv.turns[1]
            .ts
            .as_deref()
            .expect("assistant turn must have ISO-8601 ts");
        assert!(u_ts.ends_with('Z') && u_ts.contains('T'), "u_ts={u_ts}");
        assert!(a_ts.ends_with('Z') && a_ts.contains('T'), "a_ts={a_ts}");
        assert!(u_ts < a_ts, "turns must stay timestamp-ordered: {u_ts} vs {a_ts}");
        let user_parts = serde_json::to_value(&conv.turns[0].parts).unwrap();
        assert_eq!(user_parts[0]["kind"], "text");
        assert_eq!(user_parts[0]["text"], "v1 你好");
        let assistant_parts = serde_json::to_value(&conv.turns[1].parts).unwrap();
        assert_eq!(
            assistant_parts.as_array().unwrap().len(),
            3,
            "assistant turn must skip non-text/malformed parts and keep thinking + tool + text"
        );
        assert_eq!(assistant_parts[0]["kind"], "thinking");
        assert_eq!(assistant_parts[0]["text"], "v1 thinking");
        assert_eq!(assistant_parts[1]["kind"], "tool");
        assert_eq!(assistant_parts[1]["name"], "bash");
        assert_eq!(assistant_parts[2]["kind"], "text");
        assert_eq!(assistant_parts[2]["text"], "v1 回复");
        let after_bytes = std::fs::read(&db_path).unwrap();
        assert_eq!(before_bytes, after_bytes, "read must not modify opencode.db");
    }

    fn make_pi_pane(pane_id: &str, cwd: &str) -> HerdrPane {
        HerdrPane {
            pane_id: pane_id.to_string(),
            workspace_id: "ws-1".to_string(),
            tab_id: format!("tab-{pane_id}"),
            focused: false,
            cwd: Some(cwd.to_string()),
            foreground_cwd: Some(cwd.to_string()),
            agent: Some("pi".to_string()),
            agent_kind: Some("pi".to_string()),
            agent_message: None,
            agent_status: AgentStatus::Idle,
            agent_session: None,
        }
    }

    fn set_mtime_ms(path: &Path, ms: i64) {
        let t = std::time::UNIX_EPOCH
            + std::time::Duration::from_millis(ms.max(0) as u64);
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    fn pi_process(
        pid: u64,
        argv: Vec<String>,
        cwd: &str,
    ) -> (PaneProcessInfo, PaneProcessInfoProcess) {
        let fp = PaneProcessInfoProcess {
            pid,
            name: "pi".to_string(),
            argv0: Some("pi".to_string()),
            argv: Some(argv),
            cmdline: None,
            cwd: Some(cwd.to_string()),
        };
        let info = PaneProcessInfo {
            pane_id: String::new(),
            shell_pid: None,
            foreground_process_group_id: None,
            tty: None,
            foreground_processes: vec![fp.clone()],
        };
        (info, fp)
    }

    #[test]
    fn resolve_pi_falls_back_to_cwd_session_dir_without_open_fd() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("work").join("pi-project");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().to_string();

        let agent_dir = tmp.path().join("pi-agent");
        let sessions = agent_dir.join("sessions");
        let slug = format!("--{}--", ws_str.trim_matches('/').replace('/', "-"));
        let cwd_sessions = sessions.join(&slug);
        fs::create_dir_all(&cwd_sessions).unwrap();

        let my_pid = u64::from(std::process::id());
        let proc_start_ms = read_proc_start_ms(my_pid).expect("linux proc start ms");
        let old = cwd_sessions.join("2026-01-01_old-history.jsonl");
        fs::write(&old, "{\"type\":\"session\"}\n").unwrap();
        set_mtime_ms(&old, proc_start_ms - 60_000);
        let fresh = cwd_sessions.join("2026-12-15_fresh-live.jsonl");
        fs::write(&fresh, "{\"type\":\"session\"}\n").unwrap();
        set_mtime_ms(&fresh, proc_start_ms + 1_000);

        let pane = make_pi_pane("t-pi-fallback", &ws_str);
        let all_panes = vec![pane.clone()];
        let (mut info, _) = pi_process(my_pid, vec!["pi".to_string()], &ws_str);
        info.pane_id = pane.pane_id.clone();
        let process_by_pane = HashMap::from([(pane.pane_id.clone(), info)]);
        let test_env_by_pid = HashMap::from([(
            my_pid,
            HashMap::from([(
                "PI_CODING_AGENT_DIR".to_string(),
                agent_dir.to_string_lossy().to_string(),
            )]),
        )]);
        let runtime = HerdrPaneRuntime {
            herdr_socket: "/tmp/test.sock".to_string(),
            home: home.to_string_lossy().to_string(),
            snapshot: SessionSnapshot {
                panes: all_panes.clone(),
                agents: Vec::new(),
            },
            argv_by_pane: HashMap::new(),
            process_by_pane,
            screen_text: None,
            codex_binding_report: std::sync::Arc::new(std::sync::Mutex::new(
                CodexBindingReport::default(),
            )),
            binding_cache: std::sync::Arc::new(CodexBindingCache::new()),
            agent_session_label_conflicts: std::collections::HashSet::new(),
            test_env_by_pid,
        };

        let ctx = make_ctx(&pane, &ws_str, &all_panes);
        match runtime
            .resolve_pi(&ctx)
            .expect("cwd-encoded fallback must resolve fresh session")
        {
            NativeTranscript::Pi { path, .. } => assert_eq!(PathBuf::from(path), fresh),
            other => panic!("unexpected transcript: {other:?}"),
        }
    }

    #[test]
    fn resolve_pi_does_not_steal_claimed_session_in_same_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("work").join("pi-project");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().to_string();

        let agent_dir = tmp.path().join("pi-agent");
        let sessions = agent_dir.join("sessions");
        let slug = format!("--{}--", ws_str.trim_matches('/').replace('/', "-"));
        let cwd_sessions = sessions.join(&slug);
        fs::create_dir_all(&cwd_sessions).unwrap();

        let my_pid = u64::from(std::process::id());
        let proc_start_ms = read_proc_start_ms(my_pid).expect("linux proc start ms");
        let claimed_sid = "2026-12-15_claimed-a";
        let claimed = cwd_sessions.join(format!("{claimed_sid}.jsonl"));
        fs::write(&claimed, "{\"type\":\"session\"}\n").unwrap();
        set_mtime_ms(&claimed, proc_start_ms + 2_000);

        let pane_claim = make_pi_pane("t-pi-claim", &ws_str);
        let pane_late = make_pi_pane("t-pi-late", &ws_str);
        let all_panes = vec![pane_claim.clone(), pane_late.clone()];

        let (mut claim_info, _) = pi_process(
            999_999,
            vec![
                "pi".to_string(),
                "--session".to_string(),
                claimed_sid.to_string(),
            ],
            &ws_str,
        );
        claim_info.pane_id = pane_claim.pane_id.clone();
        let (mut late_info, _) =
            pi_process(my_pid, vec!["pi".to_string()], &ws_str);
        late_info.pane_id = pane_late.pane_id.clone();
        let process_by_pane = HashMap::from([
            (pane_claim.pane_id.clone(), claim_info),
            (pane_late.pane_id.clone(), late_info),
        ]);
        let test_env_by_pid = HashMap::from([(
            my_pid,
            HashMap::from([(
                "PI_CODING_AGENT_DIR".to_string(),
                agent_dir.to_string_lossy().to_string(),
            )]),
        )]);
        let runtime = HerdrPaneRuntime {
            herdr_socket: "/tmp/test.sock".to_string(),
            home: home.to_string_lossy().to_string(),
            snapshot: SessionSnapshot {
                panes: all_panes.clone(),
                agents: Vec::new(),
            },
            argv_by_pane: HashMap::new(),
            process_by_pane,
            screen_text: None,
            codex_binding_report: std::sync::Arc::new(std::sync::Mutex::new(
                CodexBindingReport::default(),
            )),
            binding_cache: std::sync::Arc::new(CodexBindingCache::new()),
            agent_session_label_conflicts: std::collections::HashSet::new(),
            test_env_by_pid,
        };

        let ctx_late = make_ctx(&pane_late, &ws_str, &all_panes);
        let err = runtime
            .resolve_pi(&ctx_late)
            .expect_err("late pane must not steal claimed session");
        assert!(
            format!("{err:?}").contains("no_session_path"),
            "expected no_session_path, got {err:?}"
        );

        let other = cwd_sessions.join("2026-12-15_other-b.jsonl");
        fs::write(&other, "{\"type\":\"session\"}\n").unwrap();
        set_mtime_ms(&other, proc_start_ms + 1_000);
        match runtime
            .resolve_pi(&ctx_late)
            .expect("late pane must resolve its own unclaimed session")
        {
            NativeTranscript::Pi { path, .. } => assert_eq!(PathBuf::from(path), other),
            other => panic!("unexpected transcript: {other:?}"),
        }
    }
}
#[cfg(test)] mod c1035_tests;
#[cfg(test)] mod i424_tests;
