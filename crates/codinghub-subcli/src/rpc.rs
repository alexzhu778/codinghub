//! Unified subcli RPC facade (Stage 185 M3b wave 2).
//!
//! [`SubcliService`] covers all 15 frozen `subcli.*` methods of
//! `codinghub-rpc-types`, returning the frozen `*Result` DTOs
//! (spawn/run have no frozen DTO, so local result structs with the
//! legacy CLI fields are defined here). Every method first passes
//! the unified entry gate (nested `SUBCLI_FORBIDDEN`/2, verifier
//! `FORBIDDEN_VERIFIER_SUBCLI`/4, caller-resolved), and write
//! dispatch additionally passes the kickoff gate
//! (`KICKOFF_REQUIRED`/6) where the legacy CLI applies it.
//!
//! The service is intentionally synchronous and library-shaped so
//! `codinghub-core` and `codinghub-cli` can call it directly; the
//! `--json` serialization and legacy text formatters live here too.

use crate::backends::{PaneLocator, SpawnPaneRequest, TerminalBackend};
use crate::error::{SubcliError, SubcliResult, codes};
use crate::jobs::{
    Roster, SelectRowOpts, assert_can_manage_job, assert_entry_allowed,
    assert_caller_resolved, assert_leader_spawn_allowed, build_spawn_meta, detect_rust_task,
    generate_job_id, init_job_directory, is_native_copy_job, is_terminal_status,
    is_valid_job_id, job_dir_for, job_paths, now_iso, now_ms, opt_str,
    opt_value, pid_alive, read_job_meta, read_wait_lock, remove_wait_lock,
    require_verified_caller, select_subcli_row_for_spawn_with_role, update_job_meta_locked,
    with_job_lock, write_job_meta, write_wait_lock,
};
use crate::runner::{
    MailNotifier, cancel_job as runner_cancel_job, reap_jobs_with_notifier,
    resolve_policy_for_job,
};
use crate::worktree::{
    CreateWorktreeOpts, DiscardJobOpts, Seed, SeedSelection, allocate_free_port, create_worktree,
    discard_job as wt_discard_job, gc_jobs_meta, merge_job_meta, rollback_job_meta,
};
use codinghub_rpc_types::subcli::{
    SubcliAdoptParams, SubcliAdoptResult, SubcliAttachInfoParams, SubcliAttachInfoResult,
    SubcliCancelParams, SubcliCancelResult, SubcliDiscardParams, SubcliDiscardResult,
    SubcliGcParams, SubcliGcResult, SubcliKickoffParams, SubcliKickoffResult, SubcliMergeParams,
    SubcliMergeResult, SubcliReapParams, SubcliReapResult, SubcliResumeParams, SubcliResumeResult,
    SubcliRole, SubcliRollbackParams, SubcliRollbackResult, SubcliStatusParams,
    SubcliStatusResult, SubcliTaskParams, SubcliWorktreeCreateParams, SubcliWorktreeCreateResult,
    SubcliWorktreeParams, SubcliWorktreesHttpResult,
};
use codinghub_rpc_types::{RpcRequest, RpcResponse};

/// Core-verified caller identity (C1410 #1), re-exported for
/// core/CLI callers of this facade.
pub use crate::jobs::VerifiedCaller;
pub use crate::runner::MailNotifier as SubcliMailNotifier;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// All 15 `subcli.*` RPC method names handled by [`SubcliService`].
pub const SUBCLI_RPC_METHODS: &[&str] = &[
    "subcli.spawn",
    "subcli.run",
    "subcli.status",
    "subcli.resume",
    "subcli.cancel",
    "subcli.merge",
    "subcli.rollback",
    "subcli.discard",
    "subcli.reap",
    "subcli.kickoff",
    "subcli.adopt",
    "subcli.worktree",
    "subcli.attachInfo",
    "subcli.worktrees",
    "subcli.gc",
];

/// `subcli.spawn` result (legacy CLI prints `<job>\n<cardPath>`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliSpawnResult {
    /// Always `true` on success.
    pub ok: bool,
    /// Created job id.
    pub job: String,
    /// Job status right after launch.
    pub status: String,
    /// `card.md` path.
    pub card: String,
    /// Output message line(s).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: codinghub_rpc_types::ExtraFields,
}

/// `subcli.run` result (spawn + wait; legacy CLI prints the card).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliRunResult {
    /// Whether a terminal state was reached within the wait.
    pub ok: bool,
    /// Job id.
    pub job: String,
    /// Final (or still-running) job status.
    pub status: String,
    /// `card.md` path.
    pub card: String,
    /// Card text when terminal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_text: Option<String>,
    /// Still-running guidance when the wait timed out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: codinghub_rpc_types::ExtraFields,
}

/// Service configuration: caller environment plus injectable
/// terminal/pane/policy overrides (tests pin an isolated tmux
/// socket and a fake `hc`, never the host terminals). Caller
/// identity itself is never read from this env (C1417): every
/// RPC method receives the official core-verified `VerifiedCaller`
/// explicitly, and `None` is rejected as `CALLER_UNVERIFIED`.
#[derive(Clone)]
pub struct SubcliServiceConfig {
    /// Default project root when params carry none.
    pub project_root: Option<PathBuf>,
    /// Caller process environment (pane forwarding, backend
    /// probing, bin overrides). Identity fields in here are
    /// ignored for authorization (C1410 #1).
    pub env: BTreeMap<String, String>,
    /// Explicit install root; its
    /// `<install_root>/config/subcli-policy.toml` is the baseline
    /// policy when no explicit policy path is injected (C1410 #3).
    pub install_root: Option<PathBuf>,
    /// Explicit tmux socket name (`-L` isolation); implies tmux.
    pub tmux_socket: Option<String>,
    /// Explicit `hc` binary for the herdr backend.
    pub hc_bin: Option<PathBuf>,
    /// Explicit pane runner binary (`_pane` entry process).
    pub pane_bin: Option<PathBuf>,
    /// Explicit policy file path.
    pub policy_path: Option<PathBuf>,
    /// Explicit backend override (`tmux`/`herdr`).
    pub backend: Option<String>,
    /// Injected completion-mail notifier. `None` (until total
    /// assembly wires codinghub-mail) means reap settlements with
    /// no live waiter honestly record `notify="failed"`.
    pub mail_notifier: Option<Arc<dyn MailNotifier>>,
}

impl std::fmt::Debug for SubcliServiceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubcliServiceConfig")
            .field("project_root", &self.project_root)
            .field("env", &self.env)
            .field("install_root", &self.install_root)
            .field("tmux_socket", &self.tmux_socket)
            .field("hc_bin", &self.hc_bin)
            .field("pane_bin", &self.pane_bin)
            .field("policy_path", &self.policy_path)
            .field("backend", &self.backend)
            .field(
                "mail_notifier",
                &self.mail_notifier.as_ref().map(|_| "<dyn MailNotifier>"),
            )
            .finish()
    }
}

impl Default for SubcliServiceConfig {
    fn default() -> Self {
        Self {
            project_root: None,
            env: crate::jobs::process_env(),
            install_root: None,
            tmux_socket: None,
            hc_bin: None,
            pane_bin: None,
            policy_path: None,
            backend: None,
            mail_notifier: None,
        }
    }
}

/// Unified subcli service facade for core/CLI callers.
#[derive(Debug, Clone)]
#[derive(Default)]
pub struct SubcliService {
    config: SubcliServiceConfig,
}

impl SubcliService {
    /// Builds a service from an explicit configuration.
    pub fn new(config: SubcliServiceConfig) -> Self {
        Self { config }
    }

    /// Builds a service for one project root with the process env.
    pub fn with_project_root(project_root: impl Into<PathBuf>) -> Self {
        Self {
            config: SubcliServiceConfig {
                project_root: Some(project_root.into()),
                ..SubcliServiceConfig::default()
            },
        }
    }

    /// Service configuration (cloned snapshot).
    pub fn config(&self) -> &SubcliServiceConfig {
        &self.config
    }

    fn env(&self) -> &BTreeMap<String, String> {
        &self.config.env
    }

    fn resolve_root(&self, explicit: Option<&str>, dir: Option<&str>) -> SubcliResult<PathBuf> {
        let root = if let Some(root) = explicit.filter(|s| !s.trim().is_empty()) {
            PathBuf::from(root)
        } else if let Some(root) = self.config.project_root.clone() {
            root
        } else if let Some(d) = dir.filter(|s| !s.trim().is_empty()) {
            PathBuf::from(d)
        } else if let Some(root) = self
            .env()
            .get("CODINGHUB_PROJECT_ROOT")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            PathBuf::from(root)
        } else {
            return Err(SubcliError::project_not_found(
                "未找到项目根——请传 projectRoot（或设置 CODINGHUB_PROJECT_ROOT）",
            ));
        };
        let env_map: std::collections::HashMap<String, String> = self
            .env()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        codinghub_project::test_guard::assert_writable_root_with_env(&root, "subcli.rpc", &env_map)
            .map_err(|e| SubcliError::for_code(e.code, e.message))?;
        Ok(root)
    }

    fn load_roster(&self, root: &Path) -> SubcliResult<Roster> {
        crate::jobs::parse_roster(root).map_err(|err| {
            SubcliError::for_code(codes::PROJECT_NOT_FOUND, format!("读取 ledger/roster.md 失败: {err}"))
        })
    }

    fn caller_and_roster(
        &self,
        root: &Path,
        subcommand: &str,
        caller: Option<&VerifiedCaller>,
    ) -> SubcliResult<(Roster, VerifiedCaller)> {
        let caller = require_verified_caller(caller)?.clone();
        let roster = self.load_roster(root)?;
        assert_entry_allowed(subcommand, &caller)?;
        assert_caller_resolved(&caller)?;
        Ok((roster, caller))
    }

    fn backend_for(&self, name: &str) -> Box<dyn TerminalBackend> {
        crate::backends::make_backend(
            name,
            self.env(),
            self.config.tmux_socket.as_deref(),
            self.config.hc_bin.as_deref(),
        )
    }

    fn pane_argv(&self, meta: &codinghub_rpc_types::SubcliJobMeta, root: &Path) -> Vec<String> {
        if let Some(p) = &self.config.pane_bin {
            return vec![
                p.to_string_lossy().into_owned(),
                meta.job.clone(),
                "--project-root".to_string(),
                root.to_string_lossy().into_owned(),
            ];
        }
        // C1483 §1.1: Production spawns the assembled `codinghub-core` binary
        // itself via its built-in `subcli-pane` subcommand (zero separate binary lookup).
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("codinghub-core"));
        vec![
            exe.to_string_lossy().into_owned(),
            "subcli-pane".to_string(),
            meta.job.clone(),
            "--project-root".to_string(),
            root.to_string_lossy().into_owned(),
        ]
    }

    fn forwarded_pane_env(&self) -> BTreeMap<String, String> {
        // C1410 #13: the pane inherits the caller's full
        // environment (PATH, HOME, provider secrets, …) exactly
        // like the legacy runner, minus only the keys the legacy
        // surface strips (`HC_*`, `HERDR_*`, `TMUX*`, `CLAUDE*`,
        // `CODINGHUB_PANE_*`, the caller's own
        // `CODINGHUB_SUBCLI_JOB`, and test-only isolation keys).
        // The backend re-checks strip keys when it collects the
        // final pane environment.
        let mut out = BTreeMap::new();
        for (k, v) in self.env() {
            if crate::backends::is_stripped_env_key(k)
                || crate::backends::is_test_only_env_key(k)
                || k.starts_with("TMUX")
                || k == "CODINGHUB_SUBCLI_JOB"
            {
                continue;
            }
            out.insert(k.clone(), v.clone());
        }
        if let Some(policy) = &self.config.policy_path {
            out.insert(
                "CODINGHUB_SUBCLI_POLICY_PATH".to_string(),
                policy.to_string_lossy().into_owned(),
            );
        }
        if let Some(install) = &self.config.install_root {
            out.insert(
                "CODINGHUB_INSTALL_ROOT".to_string(),
                install.to_string_lossy().into_owned(),
            );
        }
        out.remove("CODINGHUB_SUBCLI_JOB");
        out
    }

    fn spawn_pane_for_job(
        &self,
        root: &Path,
        meta: &codinghub_rpc_types::subcli::SubcliJobMeta,
        backend_name: &str,
        parent_term: Option<String>,
    ) -> SubcliResult<PaneLocator> {
        let cwd: PathBuf = if meta.role == SubcliRole::Write {
            // Write jobs never fall back to <root>/repo: a missing
            // worktree is a hard launch failure.
            let wt = opt_str(&meta.worktree)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            match wt {
                Some(wt) if wt.exists() => wt,
                _ => {
                    return Err(crate::backends::launch_failed(format!(
                        "写任务缺少已存在的 worktree，拒绝回退主仓执行: {}",
                        meta.job
                    )));
                }
            }
        } else if Path::new(&meta.cwd).is_absolute() {
            PathBuf::from(&meta.cwd)
        } else if meta.cwd.trim().is_empty() {
            root.join("repo")
        } else {
            root.join(&meta.cwd)
        };
        let argv = self.pane_argv(meta, root);
        let mut labels = BTreeMap::new();
        labels.insert("kind".to_string(), "subcli".to_string());
        labels.insert("job".to_string(), meta.job.clone());
        labels.insert(
            "project".to_string(),
            root.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        let backend = self.backend_for(backend_name);
        let locator = backend.spawn_pane(&SpawnPaneRequest {
            project_root: root.to_path_buf(),
            job_id: meta.job.clone(),
            parent_name: meta.parent_name.clone(),
            parent_term,
            cwd,
            argv,
            env: self.forwarded_pane_env(),
            labels,
        })?;
        // Persist locator coords (terminal coords must never fail
        // an already-launched job — legacy behaviour).
        let loc = locator.clone();
        let backend_name_owned = backend_name.to_string();
        let _ = update_job_meta_locked(&job_dir_for(root, &meta.job), |cur| {
            if backend_name_owned == "herdr" {
                cur.herdr_address = Some(loc.herdr_address.clone());
                cur.herdr_name = Some(loc.herdr_name.clone());
                if loc.labels.is_empty() {
                    // keep stored labels
                } else {
                    cur.herdr_labels = Some(Some(codinghub_rpc_types::subcli::SubcliHerdrLabels {
                        job: loc.labels.get("job").cloned().unwrap_or_default(),
                        kind: loc.labels.get("kind").cloned().unwrap_or_default(),
                        project: loc.labels.get("project").cloned().unwrap_or_default(),
                        extra: Default::default(),
                    }));
                }
            } else {
                cur.tmux_socket = Some(loc.socket.clone());
                cur.tmux_session = Some(loc.session.clone());
                cur.tmux_window = Some(loc.window.clone());
                cur.tmux_pane_id = Some(loc.pane_id.clone());
                cur.tmux_target = Some(loc.target.clone());
            }
        });
        Ok(locator)
    }

    fn resolve_spawn_backend(&self, roster: &Roster) -> (String, String) {
        if let Some(b) = self
            .config
            .backend
            .as_deref()
            .and_then(crate::backends::normalize_backend_name)
        {
            return (b.to_string(), "service-config".to_string());
        }
        if self.config.tmux_socket.is_some() {
            return ("tmux".to_string(), "tmux-socket".to_string());
        }
        crate::backends::resolve_subcli_backend(roster, self.env())
    }

    fn mark_parent_waiting(&self, root: &Path, parent_name: &str, job_id: &str) {
        let name = parent_name.trim();
        if name.is_empty() || job_id.is_empty() {
            return;
        }
        let status_path = root.join("work").join("status").join(format!("{name}.md"));
        let Ok(raw) = std::fs::read_to_string(&status_path) else {
            return;
        };
        let new_first = format!("⏳等待：subcli {job_id}");
        let next = match raw.find('\n') {
            Some(idx) => {
                let ending = if idx > 0 && raw.as_bytes()[idx - 1] == b'\r' {
                    "\r\n"
                } else {
                    "\n"
                };
                format!("{new_first}{ending}{}", &raw[idx + 1..])
            }
            None => {
                if raw.ends_with('\r') {
                    format!("{new_first}\r")
                } else {
                    new_first
                }
            }
        };
        if let Some(err) = crate::jobs::write_file_atomic(&status_path, &next).err() {
            eprintln!("[subcli] 警告：更新父席位状态文件失败（{name}）：{err}");
        }
    }

    // -----------------------------------------------------------------
    // spawn / run
    // -----------------------------------------------------------------

    fn spawn_or_run(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliTaskParams,
        wait_mode: bool,
    ) -> SubcliResult<(SubcliSpawnResult, Option<SubcliRunResult>)> {
        self.spawn_or_run_cancellable(caller, params, wait_mode, None)
    }

    /// Spawn or run with an optional cancellation flag (`C1486 §2`).
    /// When the waiting RPC client disconnects or times out, setting `cancel`
    /// releases `wait.lock` immediately so the pane still mails the parent.
    pub fn spawn_or_run_cancellable(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliTaskParams,
        wait_mode: bool,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> SubcliResult<(SubcliSpawnResult, Option<SubcliRunResult>)> {
        let subcommand = if wait_mode { "run" } else { "spawn" };
        // C1410 #10: validate --wait before creating anything.
        let explicit_wait_secs = validate_wait_param(params)?;
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (roster, caller) = self.caller_and_roster(&root, subcommand, caller)?;

        // Load the task (file > inline text > message wrap).
        let task = self.load_spawn_task(&root, &roster, &caller, params)?;
        let role = task.role.clone();
        if role == SubcliRole::Read && !task.verify.is_empty() {
            return Err(reject_read_verify(&roster, &caller));
        }

        let picked = select_subcli_row_for_spawn_with_role(
            &roster,
            Some(&caller),
            &SelectRowOpts {
                subcli: params.subcli.clone(),
                parent: params.parent.clone(),
            },
            Some(&role),
        )?;
        let row = picked.row.clone();
        let parent_member = picked.parent_member.clone();

        // Kickoff gate (write role, M-mode supervisors).
        crate::jobs::require_kickoff_gate(&root, &roster, Some(&caller), &role)?;

        // Policy gate before any directory/worktree creation.
        let parent_position = parent_member
            .as_ref()
            .map(|m| m.position.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "default".to_string());
        let adapter = crate::adapters::subcli_spec(&row.cli)
            .map(|s| s.adapter)
            .unwrap_or_else(|| row.cli.clone());
        let policy = resolve_policy_for_job(
            &root,
            self.config.policy_path.as_deref(),
            self.config.install_root.as_deref(),
            self.env(),
            &crate::policy::ResolvePolicyOpts {
                parent_position: parent_position.clone(),
                role: role.as_str().to_string(),
                adapter,
                task_network: task.network,
                project_root: root.clone(),
                worktree_dir: PathBuf::new(),
            },
        )
        .map_err(|e| {
            SubcliError::for_code(codes::POLICY_INVALID, e)
        })?;

        let (is_rust, rust_reason) = detect_rust_task(&task.files, &task.verify, task.rust);
        let is_write = role == SubcliRole::Write;
        let (backend_name, backend_reason) = self.resolve_spawn_backend(&roster);
        let title = match &params.title {
            Some(Some(t)) if !t.trim().is_empty() => t.clone(),
            _ => task.title.clone(),
        };
        let proj_base = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();

        // C1673 #3: Hold project-level lock across concurrency gate check -> pending reservation;
        // slow worktree creation runs AFTER releasing the lock.
        let (job_id, mut meta) = crate::jobs::with_project_subcli_lock(&root, || {
            crate::jobs::check_concurrency_gates_with_env(
                &root, &roster.subcli_config, &role, is_rust, &task.files,
                self.env(), self.config.tmux_socket.as_deref(), self.config.hc_bin.as_deref(),
            )?;
            let job_id = generate_job_id(&root, &row.name)?;
            let mut meta = build_spawn_meta(
                &job_id, &row, parent_member.as_ref(), &backend_name, Some(&backend_reason),
                &parent_position, task.network, policy.network, &role, &title, is_rust,
                rust_reason.clone(), if is_write { "" } else { &task.cwd }, &task.repo,
                None, None, None, None, Vec::new(), false, None,
                is_write.then(|| roster.subcli_config.worktree_setup.clone()).flatten().map(Value::String),
                is_write.then(|| roster.subcli_config.worktree_teardown.clone()).flatten().map(Value::String),
                &roster.subcli_config, task.timeout_minutes, task.verify.clone(), task.files.clone(), &proj_base,
            );
            if backend_name == "tmux" {
                let socket = self.config.tmux_socket.clone().unwrap_or_else(|| crate::backends::tmux::resolve_tmux_socket(self.env()));
                let wp = if row.parent_name.trim().is_empty() { job_id.as_str() } else { row.parent_name.as_str() };
                let window = crate::backends::tmux_window_name(&root, wp);
                meta.tmux_socket = Some(Some(socket));
                meta.tmux_session = Some(Some(crate::backends::SUBCLI_TMUX_SESSION.to_string()));
                meta.tmux_window = Some(Some(window.clone()));
                meta.tmux_target = Some(Some(format!("{}:{window}", crate::backends::SUBCLI_TMUX_SESSION)));
            }
            if let Err(err) = crate::jobs::reserve_pending_job_directory(&root, &meta, &task.raw_text) {
                let _ = std::fs::remove_dir_all(job_dir_for(&root, &job_id));
                return Err(err);
            }
            Ok((job_id, meta))
        })?;

        let paths = job_paths(&root, &job_id);
        let mut wt_result: Option<crate::worktree::CreateWorktreeResult> = None;
        let mut worktree_port: Option<u16> = None;
        if is_write {
            worktree_port = Some(allocate_free_port().inspect_err(|_| { let _ = std::fs::remove_dir_all(&paths.dir); })?);
            let created = create_worktree(&CreateWorktreeOpts {
                project_root: root.clone(), repo_dir: root.join(&task.repo), job_id: job_id.clone(),
                allow_dirty_base: params.allow_dirty_base.unwrap_or(false),
                seeds: seed_selection_from_roster(&roster), port: worktree_port,
                setup_hook: roster.subcli_config.worktree_setup.clone().unwrap_or_default(),
                setup_timeout_ms: crate::worktree::DEFAULT_HOOK_TIMEOUT_MS,
                include_budget: Default::default(), base_env: self.env().clone(),
            }).inspect_err(|_| { let _ = std::fs::remove_dir_all(&paths.dir); })?;
            let wt_str = created.worktree_dir.to_string_lossy().into_owned();
            meta.cwd = wt_str.clone();
            meta.worktree = Some(Some(wt_str));
            meta.branch = Some(Some(created.branch.clone()));
            meta.base_sha = Some(Some(created.base_sha.clone()));
            meta.base_branch = Some(created.base_branch.clone());
            meta.seeded_paths = created.seeded_paths.clone();
            meta.dirty_base = created.dirty_base;
            meta.worktree_port = Some(created.worktree_port.or(worktree_port).map(i64::from));
            wt_result = Some(created);
        }

        let parent_term = parent_member.as_ref().map(|m| m.hc_term.clone()).filter(|t| !t.is_empty() && t != "—")
            .or_else(|| (!row.parent_term.is_empty()).then(|| row.parent_term.clone()));
        let waiter_pid = caller.pid.map(i64::from).unwrap_or_else(|| std::process::id() as i64);
        let mut launch_err: Option<SubcliError> = None;
        if is_write && let Err(err) = crate::jobs::validate_write_job_worktree(&root, &meta).and_then(|_| crate::jobs::write_job_meta(&paths.dir, &meta)) {
            launch_err = Some(err);
        } else if wait_mode && let Err(err) = write_wait_lock(&paths.dir, waiter_pid) {
            launch_err = Some(err);
        }
        if launch_err.is_none() && let Err(err) = self.spawn_pane_for_job(&root, &meta, &backend_name, parent_term) {
            launch_err = Some(err);
        }
        if let Some(err) = launch_err {
            let _ = remove_wait_lock(&paths.dir);
            let _ = crate::backends::cleanup_one_shot_env_files_for_job(self.env(), &job_id);
            let mut cleanup_err: Option<String> = None;
            if let Some(wt) = &wt_result {
                let res = wt_discard_job(&DiscardJobOpts {
                    repo_dir: root.join(&task.repo), worktree_dir: Some(wt.worktree_dir.clone()),
                    branch: Some(wt.branch.clone()), job_id: job_id.clone(), force: true,
                    worktree_port: wt.worktree_port.or(worktree_port),
                    teardown_hook: roster.subcli_config.worktree_teardown.clone().unwrap_or_default(),
                    teardown_timeout_ms: crate::worktree::DEFAULT_HOOK_TIMEOUT_MS,
                    base_env: self.env().clone(), seeded_paths: wt.seeded_paths.clone(),
                });
                if let Err(d_err) = res {
                    cleanup_err = Some(format!("清理失败，残留 worktree {}：{}", wt.worktree_dir.display(), d_err.message));
                } else if wt.worktree_dir.exists() {
                    cleanup_err = Some(format!("清理未移除残留 worktree 目录：{}", wt.worktree_dir.display()));
                }
            }
            let full_msg = cleanup_err.as_ref().map(|c| format!("{}；{c}", err.message)).unwrap_or_else(|| err.message.clone());
            if paths.meta.exists() {
                let _ = update_job_meta_locked(&paths.dir, |cur| {
                    cur.status = "failed".to_string();
                    cur.reason = Some(Some("launch_failed".to_string()));
                    cur.error_message = Some(Some(full_msg.clone()));
                    cur.ended_at = Some(Some(now_iso()));
                    if let Some(c) = &cleanup_err {
                        cur.extra.insert("worktreeCleanupError".to_string(), Value::String(c.clone()));
                    }
                });
            } else {
                let _ = std::fs::remove_dir_all(&paths.dir);
            }
            return Err(SubcliError::new(err.code, format!("启动 subcli 任务失败: {full_msg}"), 4));
        }
        self.mark_parent_waiting(&root, &row.parent_name, &job_id);

        let status_now = read_job_meta(&paths.dir)
            .ok()
            .flatten()
            .map(|m| m.status)
            .unwrap_or_else(|| "pending".to_string());
        let spawn_result = SubcliSpawnResult {
            ok: true,
            job: job_id.clone(),
            status: status_now,
            card: paths.card.to_string_lossy().into_owned(),
            message: None,
            extra: Default::default(),
        };
        if !wait_mode {
            return Ok((spawn_result, None));
        }
        let wait_ms = effective_wait_ms(self.env(), explicit_wait_secs);
        let (status, card_text, message) =
            self.wait_for_terminal(&root, &paths.dir, &job_id, wait_ms, cancel.as_deref());
        let ok = is_terminal_status(&status);
        Ok((
            spawn_result.clone(),
            Some(SubcliRunResult {
                ok,
                job: job_id,
                status,
                card: paths.card.to_string_lossy().into_owned(),
                card_text,
                message,
                extra: Default::default(),
            }),
        ))
    }

    fn load_spawn_task(
        &self,
        root: &Path,
        roster: &Roster,
        caller: &VerifiedCaller,
        params: &SubcliTaskParams,
    ) -> SubcliResult<crate::taskfile::ParsedTask> {
        let role_override = params.role.as_ref().map(|r| r.as_str().to_string());
        let opts = crate::taskfile::ParseTaskOpts {
            project_root: root.to_path_buf(),
            role_override,
            default_timeout_minutes: if roster.subcli_config.timeout_minutes > 0 {
                roster.subcli_config.timeout_minutes
            } else {
                60
            },
        };
        let file = crate::jobs::opt_str(&params.file)
            .or_else(|| opt_str(&params.task_file))
            .map(str::to_string);
        if let Some(file) = file {
            // Relative task paths resolve against the verified
            // caller's cwd only (official resolve_path_checked),
            // never the project root or the daemon cwd.
            let resolved = caller.resolve_path_checked(&file)?;
            return crate::taskfile::load_task_file(&resolved, &opts).map_err(|e| {
                SubcliError::invalid_params(format!("任务单解析失败: {}", e.message))
            });
        }
        let inline = crate::jobs::opt_str(&params.task).map(str::to_string);
        if let Some(text) = inline {
            return crate::taskfile::parse_task_markdown(&text, &opts).map_err(|e| {
                SubcliError::invalid_params(format!("任务单解析失败: {}", e.message))
            });
        }
        if let Some(message) = crate::jobs::opt_str(&params.message) {
            let title = crate::jobs::opt_str(&params.title)
                .unwrap_or("subcli 任务")
                .to_string();
            let role = params
                .role
                .as_ref()
                .map(|r| r.as_str())
                .unwrap_or("read");
            let text = format!(
                "---\ntitle: {}\nrole: {}\n---\n\n{}\n",
                serde_json::to_string(&title).unwrap_or_else(|_| "\"subcli 任务\"".to_string()),
                role,
                message
            );
            return crate::taskfile::parse_task_markdown(&text, &opts).map_err(|e| {
                SubcliError::invalid_params(format!("任务单解析失败: {}", e.message))
            });
        }
        Err(SubcliError::invalid_params("缺少必填参数 --task <file>"))
    }

    fn wait_for_terminal(
        &self,
        root: &Path,
        job_dir: &Path,
        job_id: &str,
        wait_ms: u64,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> (String, Option<String>, Option<String>) {
        let poll_ms: u64 = self
            .env()
            .get("CODINGHUB_SUBCLI_WAIT_POLL_MS")
            .and_then(|v| v.trim().parse().ok())
            .filter(|n: &u64| *n > 0)
            .map(|n| n.max(20))
            .unwrap_or(80);
        let deadline = std::time::Instant::now() + Duration::from_millis(wait_ms);
        loop {
            if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
                let _ = remove_wait_lock(job_dir);
                return (
                    "running".to_string(),
                    None,
                    Some(format!("等待端已断开 {job_id}，完成后邮局通知")),
                );
            }
            let cur = read_job_meta(job_dir).ok().flatten();
            match &cur {
                Some(meta) if is_terminal_status(&meta.status) => {
                    let _ = remove_wait_lock(job_dir);
                    let card_text = read_card_text(root, meta);
                    return (meta.status.clone(), card_text, None);
                }
                _ => {}
            }
            if std::time::Instant::now() >= deadline {
                let _ = remove_wait_lock(job_dir);
                let latest = read_job_meta(job_dir).ok().flatten();
                match &latest {
                    Some(meta) if is_terminal_status(&meta.status) => {
                        return (meta.status.clone(), read_card_text(root, meta), None);
                    }
                    _ => {
                        return (
                            "running".to_string(),
                            None,
                            Some(format!("仍在运行 {job_id}，完成后邮局通知")),
                        );
                    }
                }
            }
            let remain = deadline.saturating_duration_since(std::time::Instant::now());
            std::thread::sleep(Duration::from_millis(
                poll_ms.min(remain.as_millis().max(10) as u64),
            ));
        }
    }

    /// `subcli.spawn`: registers a job and launches its pane.
    pub fn spawn(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliTaskParams,
    ) -> SubcliResult<SubcliSpawnResult> {
        Ok(self.spawn_or_run(caller, params, false)?.0)
    }

    /// `subcli.run`: spawn + wait for a terminal state.
    pub fn run(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliTaskParams,
    ) -> SubcliResult<SubcliRunResult> {
        self.run_cancellable(caller, params, None)
    }

    /// `subcli.run` with an optional client-disconnect / timeout cancellation flag (`C1486 §2`).
    pub fn run_cancellable(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliTaskParams,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> SubcliResult<SubcliRunResult> {
        Ok(self
            .spawn_or_run_cancellable(caller, params, true, cancel)?
            .1
            .expect("run result"))
    }

    /// `subcli.status`.
    pub fn status(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliStatusParams,
    ) -> SubcliResult<SubcliStatusResult> {
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (roster, caller) = self.caller_and_roster(&root, "status", caller)?;
        crate::jobs::handle_status(
            &root,
            &roster,
            Some(&caller),
            self.env(),
            params.job.as_deref(),
            params.all.unwrap_or(false),
        )
    }

    /// `subcli.resume`.
    pub fn resume(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliResumeParams,
    ) -> SubcliResult<SubcliResumeResult> {
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (roster, caller) = self.caller_and_roster(&root, "resume", caller)?;
        resume_impl(self, &root, &roster, &caller, params)
    }

    /// `subcli.cancel`.
    pub fn cancel(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliCancelParams,
    ) -> SubcliResult<SubcliCancelResult> {
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (roster, caller) = self.caller_and_roster(&root, "cancel", caller)?;
        let _ = crate::backends::cleanup_one_shot_env_files_for_job(self.env(), &params.job);
        runner_cancel_job(
            &root,
            &params.job,
            Some(&caller),
            &roster,
            self.env(),
            self.config.tmux_socket.as_deref(),
            self.config.hc_bin.as_deref(),
        )
    }

    /// `subcli.merge`.
    pub fn merge(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliMergeParams,
    ) -> SubcliResult<SubcliMergeResult> {
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (roster, caller) = self.caller_and_roster(&root, "merge", caller)?;
        merge_impl(self, &root, &roster, &caller, params)
    }

    /// `subcli.rollback`.
    pub fn rollback(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliRollbackParams,
    ) -> SubcliResult<SubcliRollbackResult> {
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (roster, caller) = self.caller_and_roster(&root, "rollback", caller)?;
        let job_id = crate::jobs::opt_str(&params.job)
            .ok_or_else(|| {
                SubcliError::invalid_params(
                    "用法：subcli rollback <job> [--dry-run] [--message <m>]",
                )
            })?
            .to_string();
        let dry_run = params.dry_run.unwrap_or(false);
        let result = rollback_job_meta(
            &root,
            &job_id,
            Some(&caller),
            &roster,
            self.env(),
            dry_run,
            crate::jobs::opt_str(&params.message).map(str::to_string),
        )?;
        let mut out = SubcliRollbackResult {
            ok: Some(true),
            job: Some(Some(job_id.clone())),
            merged_sha: Some(Some(result.merged_sha.clone())),
            rollback_sha: Some(result.rollback_sha.clone()),
            clean_revert: Some(result.clean_revert),
            files: result.files.clone(),
            diff_stat: Some(Some(result.diff_stat.clone())),
            status: None,
            rolled_back_at: None,
            rolled_back_by: None,
            extra: Default::default(),
        };
        if !dry_run
            && let Some(meta) = read_job_meta(&job_dir_for(&root, &job_id)).ok().flatten() {
                out.status = Some(Some(meta.status.clone()));
                out.rolled_back_at = meta.rolled_back_at.clone();
                out.rolled_back_by = meta.rolled_back_by.clone();
            }
        Ok(out)
    }

    /// `subcli.discard` (force via legacy `--force` extra field).
    pub fn discard(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliDiscardParams,
    ) -> SubcliResult<SubcliDiscardResult> {
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (roster, caller) = self.caller_and_roster(&root, "discard", caller)?;
        let force = params
            .extra
            .get("force")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        discard_impl(self, &root, &roster, &caller, &params.job, force)
    }

    /// `subcli.reap`.
    pub fn reap(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliReapParams,
    ) -> SubcliResult<SubcliReapResult> {
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (_roster, caller) = self.caller_and_roster(&root, "reap", caller)?;
        let _ = caller;
        reap_jobs_with_notifier(
            &root,
            self.env(),
            self.config.tmux_socket.as_deref(),
            self.config.hc_bin.as_deref(),
            now_ms(),
            self.config.mail_notifier.clone(),
        )
    }

    /// `subcli.kickoff`.
    pub fn kickoff(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliKickoffParams,
    ) -> SubcliResult<SubcliKickoffResult> {
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (roster, caller) = self.caller_and_roster(&root, "kickoff", caller)?;
        let message = crate::jobs::register_kickoff(
            &root,
            &roster,
            Some(&caller),
            &params.stage,
            &params.to,
            crate::jobs::opt_str(&params.id),
        )?;
        let at = crate::jobs::read_kickoff_record(&root)
            .and_then(|record| record.members.get(&params.to).cloned())
            .and_then(|member| crate::jobs::opt_str(&member.at).map(str::to_string));
        Ok(SubcliKickoffResult {
            ok: true,
            stage: crate::jobs::active_stage_dir_name(&root)
                .unwrap_or_else(|| params.stage.clone()),
            to: params.to.clone(),
            id: params.id.clone(),
            at,
            message: Some(message),
            extra: Default::default(),
        })
    }

    /// `subcli.adopt`.
    pub fn adopt(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliAdoptParams,
    ) -> SubcliResult<SubcliAdoptResult> {
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (roster, caller) = self.caller_and_roster(&root, "adopt", caller)?;
        adopt_impl(self, &root, &roster, &caller, params)
    }

    /// `subcli.worktree` (native copy creation, `--repo` supported).
    pub fn worktree(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliWorktreeCreateParams,
    ) -> SubcliResult<SubcliWorktreeCreateResult> {
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (roster, caller) = self.caller_and_roster(&root, "worktree", caller)?;
        worktree_impl(self, &root, &roster, &caller, params)
    }

    /// `subcli.attachInfo` (read-only).
    pub fn attach_info(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliAttachInfoParams,
    ) -> SubcliResult<SubcliAttachInfoResult> {
        let root = self.resolve_root(params.project_root.as_deref(), None)?;
        let (_roster, _caller) = self.caller_and_roster(&root, "attachInfo", caller)?;
        if !is_valid_job_id(&params.job) {
            return Err(SubcliError::new(
                codes::STATE_INVALID,
                "用法：subcli attach <job>",
                4,
            ));
        }
        let meta = read_job_meta(&job_dir_for(&root, &params.job))?.ok_or_else(|| {
            SubcliError::not_found_cli(format!("未找到任务 {}", params.job))
        })?;
        if is_native_copy_job(&meta) {
            let wt = opt_str(&meta.worktree).map(str::to_string);
            match &wt {
                Some(p) if Path::new(p).exists() => {}
                _ => {
                    return Err(SubcliError::new(
                        codes::STATE_INVALID,
                        format!(
                            "副本 {} 的 worktree 不存在（{}）",
                            params.job,
                            wt.as_deref().unwrap_or("无")
                        ),
                        4,
                    ));
                }
            }
        }
        Ok(crate::backends::attach_info_for_meta(
            &root,
            &meta,
            self.env(),
            self.config.tmux_socket.as_deref(),
            self.config.hc_bin.as_deref(),
        ))
    }

    /// `subcli.worktrees`.
    pub fn worktrees(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliWorktreeParams,
    ) -> SubcliResult<SubcliWorktreesHttpResult> {
        let root = self.resolve_root(params.project_root.as_deref(), params.dir.as_deref())?;
        let (_roster, _caller) = self.caller_and_roster(&root, "worktrees", caller)?;
        Ok(crate::jobs::inspect_subcli_worktrees(&root, true, 20))
    }

    /// `subcli.gc`.
    pub fn gc(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SubcliGcParams,
    ) -> SubcliResult<SubcliGcResult> {
        let root = self.resolve_root(params.project_root.as_deref(), params.dir.as_deref())?;
        let (roster, caller) = self.caller_and_roster(&root, "gc", caller)?;
        let days = params.days.unwrap_or(7);
        if days < 0 {
            return Err(SubcliError::invalid_params(format!(
                "--days 必须为非负数字，收到: \"{days}\""
            )));
        }
        let result = gc_jobs_meta(
            &root,
            Some(&caller),
            &roster,
            self.env(),
            days,
            params.force.unwrap_or(false),
        )?;
        let snapshot = crate::jobs::inspect_subcli_worktrees(&root, true, 20);
        // Surface the detailed GC outcome (incl. corrupt-meta
        // `errors`, C1408 #2) in the frozen DTO's extra fields.
        let mut extra: codinghub_rpc_types::ExtraFields = Default::default();
        extra.insert(
            "deletedJobs".to_string(),
            serde_json::to_value(&result.deleted_jobs).unwrap_or(Value::Null),
        );
        extra.insert(
            "protectedJobs".to_string(),
            serde_json::to_value(&result.protected_jobs).unwrap_or(Value::Null),
        );
        extra.insert(
            "skippedFreshJobs".to_string(),
            serde_json::to_value(&result.skipped_fresh_jobs).unwrap_or(Value::Null),
        );
        extra.insert(
            "prunedWorktrees".to_string(),
            serde_json::to_value(&result.pruned_worktrees).unwrap_or(Value::Null),
        );
        extra.insert(
            "errors".to_string(),
            serde_json::to_value(&result.errors).unwrap_or(Value::Null),
        );
        extra.insert(
            "teardownWarnings".to_string(),
            serde_json::to_value(&result.teardown_warnings).unwrap_or(Value::Null),
        );
        Ok(SubcliGcResult {
            ok: Some(true),
            exit_code: Some(0),
            stdout: Some(Some(format!(
                "gc 完成：删除 {} 个任务，保护未合并写任务 {} 个，清理孤儿 worktree {} 个",
                result.deleted_jobs.len(),
                result.protected_jobs.len(),
                result.pruned_worktrees.len()
            ))),
            stderr: Some(None),
            days: Some(days),
            snapshot: Some(snapshot),
            extra,
        })
    }

    /// Generic dispatcher for `codinghub-core` style callers:
    /// `method` is one of [`SUBCLI_RPC_METHODS`], `params` is the
    /// JSON params object. Returns the JSON result value.
    pub fn dispatch(
        &self,
        caller: Option<&VerifiedCaller>,
        method: &str,
        params: Value,
    ) -> SubcliResult<Value> {
        let de = |v: Value| -> SubcliResult<Value> { Ok(v) };
        match method {
            "subcli.spawn" => de(serde_json::to_value(self.spawn(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.run" => de(serde_json::to_value(self.run(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.status" => de(serde_json::to_value(self.status(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.resume" => de(serde_json::to_value(self.resume(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.cancel" => de(serde_json::to_value(self.cancel(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.merge" => de(serde_json::to_value(self.merge(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.rollback" => de(serde_json::to_value(self.rollback(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.discard" => de(serde_json::to_value(self.discard(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.reap" => de(serde_json::to_value(self.reap(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.kickoff" => de(serde_json::to_value(self.kickoff(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.adopt" => de(serde_json::to_value(self.adopt(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.worktree" => de(serde_json::to_value(self.worktree(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.attachInfo" => de(serde_json::to_value(self.attach_info(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.worktrees" => de(serde_json::to_value(self.worktrees(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            "subcli.gc" => de(serde_json::to_value(self.gc(caller, &de_params(params)?)?).map_err(SubcliError::from)?),
            other => Err(SubcliError::invalid_params(format!(
                "未知 subcli RPC 方法: {other}"
            ))),
        }
    }

    /// Full RPC envelope handling (id echoed, errors mapped to the
    /// frozen `CoreRpcError` shape with the subcli exit table).
    pub fn handle_rpc(
        &self,
        caller: Option<&VerifiedCaller>,
        request: &RpcRequest<Value>,
    ) -> RpcResponse<Value> {
        match self.dispatch(caller, &request.method, request.params.clone()) {
            Ok(result) => RpcResponse::ok(request.id.clone(), result),
            Err(err) => RpcResponse::err(
                request.id.clone(),
                codinghub_rpc_types::CoreRpcError::new(
                    err.code.clone(),
                    err.message.clone(),
                    err.exit_code,
                )
                .with_details(serde_json::json!({
                    "reason": err.reason.clone().unwrap_or_else(|| err.code.to_lowercase()),
                })),
            ),
        }
    }
}


fn de_params<T: serde::de::DeserializeOwned>(value: Value) -> SubcliResult<T> {
    serde_json::from_value(value).map_err(|e| SubcliError::invalid_params(e.to_string()))
}

/// C1410 #10: validates the explicit `--wait` value *before* any
/// task directory/worktree exists. Non-numeric, negative or
/// non-finite (`NaN`/`inf`) values are `INVALID_PARAMS`/2.
/// Returns the explicit wait in seconds, or `None` when `--wait`
/// was not passed at all (only then may the env default apply).
fn validate_wait_param(params: &SubcliTaskParams) -> SubcliResult<Option<f64>> {
    let Some(raw) = &params.wait else {
        return Ok(None);
    };
    let bad = |shown: String| {
        SubcliError::invalid_params(format!(
            "--wait 必须为非负数字（秒），收到: {shown}"
        ))
    };
    match raw {
        Value::Number(n) => match n.as_f64() {
            Some(v) if v.is_finite() && v >= 0.0 => Ok(Some(v)),
            _ => Err(bad(n.to_string())),
        },
        Value::Bool(true) => Ok(Some(600.0)),
        Value::Bool(false) => Ok(Some(0.0)),
        Value::String(s) => {
            let trimmed = s.trim();
            match trimmed.parse::<f64>() {
                Ok(v) if v.is_finite() && v >= 0.0 => Ok(Some(v)),
                _ => Err(bad(format!("\"{s}\""))),
            }
        }
        other => Err(bad(other.to_string())),
    }
}

/// Effective wait budget (C1410 #10): an explicit `--wait` always
/// wins; `CODINGHUB_SUBCLI_WAIT_MS` applies only when no explicit
/// `--wait` was given; otherwise the 600s default.
fn effective_wait_ms(env: &BTreeMap<String, String>, explicit_wait_secs: Option<f64>) -> u64 {
    if let Some(secs) = explicit_wait_secs {
        return (secs * 1000.0) as u64;
    }
    if let Some(ms) = env
        .get("CODINGHUB_SUBCLI_WAIT_MS")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 0.0)
    {
        return ms as u64;
    }
    600_000
}

fn seed_selection_from_roster(roster: &Roster) -> SeedSelection {
    if roster.subcli_config.worktree_seed.is_empty() {
        SeedSelection::Auto
    } else {
        SeedSelection::List(
            roster
                .subcli_config
                .worktree_seed
                .iter()
                .map(|s| Seed {
                    path: s.path.clone(),
                    mode: s.mode.clone(),
                })
                .collect(),
        )
    }
}

fn read_card_text(root: &Path, meta: &codinghub_rpc_types::subcli::SubcliJobMeta) -> Option<String> {
    let paths = job_paths(root, &meta.job);
    if let Ok(text) = std::fs::read_to_string(&paths.card) {
        return Some(text);
    }
    Some(crate::card::format_card_markdown(
        meta,
        root,
        "",
        crate::runner::DEFAULT_SUBCLI_SCRIPT_PATH,
    ))
}

fn job_not_found(job_id: &str) -> SubcliError {
    SubcliError::not_found_cli(format!("未找到任务 {job_id}"))
}

fn state_err(message: impl Into<String>) -> SubcliError {
    SubcliError::new(codes::STATE_INVALID, message, 4)
}

fn reject_read_verify(roster: &Roster, caller: &VerifiedCaller) -> SubcliError {
    const MSG: &str = "role: read 任务禁止携带 verify 命令";
    if assert_leader_spawn_allowed(roster, caller, Some(&SubcliRole::Write)).is_err() {
        SubcliError::role_forbidden(MSG)
    } else {
        SubcliError::invalid_params(MSG)
    }
}

fn resume_impl(
    service: &SubcliService,
    root: &Path,
    roster: &Roster,
    caller: &VerifiedCaller,
    params: &SubcliResumeParams,
) -> SubcliResult<SubcliResumeResult> {
    let job_id = params.job.trim().to_string();
    if job_id.is_empty() || !is_valid_job_id(&job_id) {
        return Err(SubcliError::invalid_params(
            "用法：subcli resume <job> (--message <text> | --message-file <f>)",
        ));
    }
    let msg: String = match (&params.message, &params.message_file) {
        (Some(_), Some(_)) => {
            return Err(SubcliError::invalid_params(
                "--message 与 --message-file 不能同时指定",
            ));
        }
        (Some(m), None) => m.trim().to_string(),
        (None, Some(file)) => {
            // Relative message files resolve against the verified
            // caller's cwd only, never the project root.
            let resolved = caller.resolve_path_checked(file)?;
            if !resolved.exists() {
                return Err(SubcliError::invalid_params(format!(
                    "消息文件不存在: {file}"
                )));
            }
            std::fs::read_to_string(&resolved)?.trim().to_string()
        }
        (None, None) => {
            return Err(SubcliError::invalid_params(
                "resume 必须提供 --message <text> 或 --message-file <f>",
            ));
        }
    };
    if msg.is_empty() {
        return Err(SubcliError::invalid_params("resume 消息内容不能为空"));
    }
    let paths = job_paths(root, &job_id);
    let meta = read_job_meta(&paths.dir)?.ok_or_else(|| job_not_found(&job_id))?;
    assert_can_manage_job(caller, roster, &meta)?;
    if meta.role == SubcliRole::Write {
        assert_leader_spawn_allowed(roster, caller, Some(&SubcliRole::Write))?;
    }
    if meta.role == SubcliRole::Read
        && opt_value(&meta.verify).is_some_and(|cmds| cmds.iter().any(|c| !c.trim().is_empty()))
    {
        return Err(reject_read_verify(roster, caller));
    }
    if matches!(meta.status.as_str(), "merged" | "discarded" | "rolled_back") {
        return Err(state_err(format!(
            "任务 {job_id} 状态为 {}，无法续接",
            meta.status
        )));
    }
    if is_native_copy_job(&meta) {
        return Err(state_err(format!(
            "任务 {job_id} 为副本任务（无会话），请在副本内施工后 merge / discard"
        )));
    }
    let pane_alive = crate::backends::is_backend_job_alive(
        root,
        &meta,
        service.env(),
        service.config.tmux_socket.as_deref(),
        service.config.hc_bin.as_deref(),
    );
    let runner_alive = opt_value(&meta.runner_pid).is_some_and(|p| pid_alive(*p));
    if meta.status == "running" || runner_alive || pane_alive {
        return Err(state_err(format!(
            "任务 {job_id} 仍在运行中，必须等 runner 退出后再 resume"
        )));
    }
    if meta.role == SubcliRole::Write {
        let wt_ok = opt_str(&meta.worktree).map(Path::new).map(Path::exists).unwrap_or(false);
        if !wt_ok {
            return Err(state_err(format!(
                "任务 {job_id} 的 worktree 不存在（{}），无法续接",
                opt_str(&meta.worktree).unwrap_or("无")
            )));
        }
    }
    let is_review = meta.status == "done";
    let prev_reviews = opt_value(&meta.review_resumes).copied().unwrap_or(0);
    if is_review && prev_reviews >= 2 {
        return Err(state_err(format!(
            "任务 {job_id} 已达审 diff 打回上限（2 次），请先 discard 后拆小重派。"
        )));
    }
    // C1673 #3 & #4: Hold project-level lock across limits.json check + pending reservation;
    // keep `prev_meta` so a pane launch failure restores exact status & review_resumes count.
    let resumed_at = now_iso();
    let (job_id_for_lock, msg_for_lock) = (job_id.clone(), msg.clone());
    let (prev_meta, updated) = crate::jobs::with_project_subcli_lock(root, || {
        let max_running = crate::jobs::resolve_effective_limits(&roster.subcli_config, service.env()).max_running;
        let active = crate::jobs::list_active_running_jobs_with_env(
            root, service.env(), service.config.tmux_socket.as_deref(), service.config.hc_bin.as_deref(),
        );
        if (active.len() as i64) >= max_running {
            let names: Vec<String> = active.iter().map(|j| j.job.clone()).collect();
            return Err(SubcliError::concurrency_limit(format!("达到并发上限 ({}/{max_running})，当前在跑任务：{}", active.len(), names.join(", "))));
        }
        with_job_lock(&paths.dir, Duration::from_secs(15), Duration::from_secs(5), || {
            let cur = read_job_meta(&paths.dir)?.ok_or_else(|| job_not_found(&job_id_for_lock))?;
            let cur_running = cur.status == "running"
                || opt_value(&cur.runner_pid).is_some_and(|p| pid_alive(*p))
                || crate::backends::is_backend_job_alive(root, &cur, service.env(), service.config.tmux_socket.as_deref(), service.config.hc_bin.as_deref());
            if cur_running { return Err(state_err(format!("任务 {job_id_for_lock} 仍在运行中，无法续接"))); }
            let cur_is_review = cur.status == "done";
            let cur_prev = opt_value(&cur.review_resumes).copied().unwrap_or(0);
            if cur_is_review && cur_prev >= 2 {
                return Err(state_err(format!("任务 {job_id_for_lock} 已达审 diff 打回上限（2 次），请先 discard 后拆小重派。")));
            }
            let mut next = cur.clone();
            next.status = "pending".to_string(); next.reason = Some(None); next.ended_at = Some(None); next.attempts = 0;
            if cur_is_review { next.review_resumes = Some(Some(cur_prev + 1)); }
            next.runner_pid = Some(None); next.child_pid = Some(None); next.notify = "none".to_string(); next.mail_id = Some(None);
            next.resume_message = Some(Some(msg_for_lock.clone())); next.resumed_at = Some(Some(resumed_at.clone()));
            if opt_str(&next.parent_position).is_none() { next.parent_position = Some(Some("default".to_string())); }
            write_job_meta(&paths.dir, &next)?;
            Ok((cur, next))
        })
    })?;
    let backend_name = crate::backends::backend_name_of_meta(&updated);
    let parent_term = crate::backends::valid_parent_term(Some(updated.parent_term.as_str()));
    if let Err(err) = service.spawn_pane_for_job(root, &updated, &backend_name, parent_term) {
        let _ = crate::backends::cleanup_one_shot_env_files_for_job(service.env(), &job_id);
        let _ = with_job_lock(&paths.dir, Duration::from_secs(15), Duration::from_secs(5), || write_job_meta(&paths.dir, &prev_meta));
        return Err(err);
    }
    service.mark_parent_waiting(root, &updated.parent_name, &job_id);
    let status_now = read_job_meta(&paths.dir)
        .ok()
        .flatten()
        .map(|m| m.status)
        .unwrap_or_else(|| "pending".to_string());
    Ok(SubcliResumeResult {
        ok: true,
        job: job_id.clone(),
        status: Some(status_now),
        resumed_at: Some(resumed_at),
        message: Some(format!("resumed {job_id}")),
        extra: Default::default(),
    })
}

fn merge_impl(
    service: &SubcliService,
    root: &Path,
    roster: &Roster,
    caller: &VerifiedCaller,
    params: &SubcliMergeParams,
) -> SubcliResult<SubcliMergeResult> {
    let job_id = params.job.trim().to_string();
    if job_id.is_empty() || !is_valid_job_id(&job_id) {
        return Err(SubcliError::invalid_params(
            "用法：subcli merge <job> [--message <m>] [--force]",
        ));
    }
    // C1408 #3: backend pane liveness with the service's socket/hc
    // pins (resume/discard口径) — a live pane blocks merging even
    // when the runner pid is gone. Missing/unreadable meta is left
    // for merge_job_meta to report as NOT_FOUND.
    if let Ok(Some(meta)) = read_job_meta(&job_dir_for(root, &job_id)) {
        assert_can_manage_job(caller, roster, &meta)?;
        if meta.role == SubcliRole::Write {
            assert_leader_spawn_allowed(roster, caller, Some(&SubcliRole::Write))?;
        }
        let pane_alive = crate::backends::is_backend_job_alive(
            root,
            &meta,
            service.env(),
            service.config.tmux_socket.as_deref(),
            service.config.hc_bin.as_deref(),
        );
        let runner_alive = opt_value(&meta.runner_pid).is_some_and(|p| pid_alive(*p));
        if meta.status == "running" || runner_alive || pane_alive {
            return Err(state_err(format!(
                "任务 {job_id} 仍在运行中，禁止合并"
            ))
            .with_reason("job_running"));
        }
    }
    // Wave-1 meta wrapper re-checks entry/caller/manage gates.
    let result = merge_job_meta(
        root,
        &job_id,
        Some(caller),
        roster,
        service.env(),
        params.message.clone(),
        params.force.unwrap_or(false),
    )?;
    let meta = read_job_meta(&job_dir_for(root, &job_id)).ok().flatten();
    Ok(SubcliMergeResult {
        ok: true,
        job: job_id.clone(),
        merged_sha: Some(
            meta.as_ref()
                .and_then(|m| opt_str(&m.merged_sha).map(str::to_string))
                .or_else(|| result.merged_sha.clone()),
        ),
        merged_at: Some(
            meta.as_ref()
                .and_then(|m| opt_str(&m.merged_at).map(str::to_string)),
        ),
        checkpoint: Some(result.checkpoint.clone()),
        status: Some(meta.map(|m| m.status).unwrap_or_else(|| "merged".to_string())),
        message: Some(if result.no_changes {
            format!("merged {job_id} (no changes)")
        } else {
            format!(
                "merged {job_id} -> {} ({})",
                result.merged_sha.clone().unwrap_or_default(),
                if result.diff_stat.is_empty() {
                    "ok".to_string()
                } else {
                    result.diff_stat.clone()
                }
            )
        }),
        extra: Default::default(),
    })
}

fn discard_impl(
    service: &SubcliService,
    root: &Path,
    roster: &Roster,
    caller: &VerifiedCaller,
    job_id_raw: &str,
    force: bool,
) -> SubcliResult<SubcliDiscardResult> {
    let job_id = job_id_raw.trim().to_string();
    if job_id.is_empty() || !is_valid_job_id(&job_id) {
        return Err(SubcliError::invalid_params(
            "用法：subcli discard <job>",
        ));
    }
    let paths = job_paths(root, &job_id);
    let meta = read_job_meta(&paths.dir)?.ok_or_else(|| job_not_found(&job_id))?;
    assert_can_manage_job(caller, roster, &meta)?;
    let pane_alive = crate::backends::is_backend_job_alive(
        root,
        &meta,
        service.env(),
        service.config.tmux_socket.as_deref(),
        service.config.hc_bin.as_deref(),
    );
    let runner_alive = opt_value(&meta.runner_pid).is_some_and(|p| pid_alive(*p));
    if meta.status == "running" || runner_alive || pane_alive {
        return Err(state_err(format!(
            "任务 {job_id} 仍在运行中，请先 cancel 再 discard"
        )));
    }
    if meta.role == SubcliRole::Write {
        let repo_dir = root.join(if meta.repo.trim().is_empty() {
            "repo"
        } else {
            &meta.repo
        });
        wt_discard_job(&DiscardJobOpts {
            repo_dir,
            worktree_dir: opt_str(&meta.worktree).map(PathBuf::from),
            branch: opt_str(&meta.branch).map(str::to_string),
            job_id: meta.job.clone(),
            force,
            worktree_port: opt_value(&meta.worktree_port)
                .copied()
                .and_then(|p| u16::try_from(p).ok())
                .filter(|p| *p > 0),
            teardown_hook: crate::jobs::opt_hook_str(&meta.worktree_teardown).to_string(),
            teardown_timeout_ms: crate::worktree::DEFAULT_HOOK_TIMEOUT_MS,
            base_env: service.env().clone(),
            seeded_paths: meta.seeded_paths.clone(),
        })?;
    }
    let discarded_at = now_iso();
    let _ = update_job_meta_locked(&paths.dir, |cur| {
        cur.status = "discarded".to_string();
        cur.discarded_at = Some(Some(discarded_at.clone()));
    })?;
    Ok(SubcliDiscardResult {
        ok: true,
        job: job_id.clone(),
        status: Some("discarded".to_string()),
        discarded_at: Some(discarded_at),
        message: Some(format!("discarded {job_id}")),
        extra: Default::default(),
    })
}

fn adopt_impl(
    _service: &SubcliService,
    root: &Path,
    roster: &Roster,
    caller: &VerifiedCaller,
    params: &SubcliAdoptParams,
) -> SubcliResult<SubcliAdoptResult> {
    let caller_name = caller.owner_label().to_string();
    if !(caller.is_verified_host_human() || caller.position.as_deref() == Some("leader")) {
        return Err(SubcliError::role_forbidden_cli(format!(
            "越权：仅 leader 或宿主机 human 可转交 subcli 任务，当前调用者为 {caller_name}"
        )));
    }
    let job_id = params.job.trim().to_string();
    if job_id.is_empty() || !is_valid_job_id(&job_id) {
        return Err(SubcliError::invalid_params(
            "用法：subcli adopt <job> --to <名字>",
        ));
    }
    let to = params.to.trim().to_string();
    if to.is_empty() {
        return Err(SubcliError::invalid_params("缺少必填参数 --to <名字>"));
    }
    if to == "human" {
        return Err(SubcliError::invalid_params("--to 不能为 human"));
    }
    let target = roster.member(&to).ok_or_else(|| {
        SubcliError::for_code(codes::PROJECT_NOT_FOUND, format!("roster 无此成员 \"{to}\""))
    })?;
    if target.position != "supervisor" && target.position != "leader" {
        return Err(SubcliError::invalid_params(format!(
            "--to \"{to}\" 的职位为 {}，仅 supervisor 或 leader 可接手",
            target.position
        )));
    }
    let job_dir = job_paths(root, &job_id).dir;
    let meta = read_job_meta(&job_dir)?.ok_or_else(|| {
        SubcliError::new(codes::NOT_FOUND, format!("未找到任务 {job_id}"), 3)
    })?;
    if meta.role == SubcliRole::Write && target.position == "leader" {
        assert_leader_spawn_allowed(roster, caller, Some(&SubcliRole::Write))?;
    }
    if matches!(meta.status.as_str(), "merged" | "discarded" | "rolled_back") {
        return Err(state_err(format!(
            "任务 {job_id} 已终态（{}），无法转交",
            meta.status
        )));
    }
    if let Some(wait_pid) = read_wait_lock(&job_dir)
        && pid_alive(wait_pid) {
            return Err(state_err(format!(
                "原父级仍在等待（pid {wait_pid}），先让它退出"
            )));
        }
    let parent_term = if target.hc_term.is_empty() || target.hc_term == "—" {
        "—".to_string()
    } else {
        target.hc_term.clone()
    };
    let parent_native_id = if target.native_id.is_empty() || target.native_id == "—" {
        "—".to_string()
    } else {
        target.native_id.clone()
    };
    let target_position = if target.position.trim().is_empty() {
        "default".to_string()
    } else {
        target.position.clone()
    };
    let at = now_iso();
    let mut from_name = String::new();
    let mut patched_window: Option<String> = None;
    let _ = update_job_meta_locked(&job_dir, |cur| {
        from_name = cur.parent_name.clone();
        let copy = is_native_copy_job(cur);
        if !copy && opt_str(&cur.tmux_window).is_none() {
            let window = crate::backends::tmux_window_name(root, &from_name);
            cur.tmux_window = Some(Some(window.clone()));
            patched_window = Some(window);
        }
        cur.parent_name = to.clone();
        cur.parent_position = Some(Some(target_position.clone()));
        cur.parent_term = parent_term.clone();
        cur.parent_native_id = parent_native_id.clone();
        let mut adoptions = progress_adoptions(cur).unwrap_or_default();
        adoptions.push(codinghub_rpc_types::subcli::SubcliAdoption {
            from: Some(Some(from_name.clone())),
            to: Some(Some(to.clone())),
            by: Some(Some(caller_name.clone())),
            at: Some(Some(at.clone())),
            extra: Default::default(),
        });
        cur.adoptions = Some(Some(adoptions));
    })?;
    let mut message = format!("adopt {job_id}: {from_name} → {to}");
    if let Some(window) = patched_window {
        message.push_str(&format!("（已按原父级补写窗口名 {window}）"));
    }
    Ok(SubcliAdoptResult {
        ok: true,
        job: job_id,
        from: Some(from_name),
        to,
        by: Some(caller_name),
        at: Some(at),
        message: Some(message),
        extra: Default::default(),
    })
}

fn progress_adoptions(
    meta: &codinghub_rpc_types::subcli::SubcliJobMeta,
) -> Option<Vec<codinghub_rpc_types::subcli::SubcliAdoption>> {
    meta.adoptions.as_ref().and_then(|o| o.as_ref()).cloned()
}

/// A seat is "subcli-hosted" when `## subcli` has an active row whose
/// `parent_name` is that seat: non-empty real CLI and status carrying no
/// paused/disabled marker.
fn has_active_subcli_row(roster: &Roster, caller_name: &str) -> bool {
    const INACTIVE_MARKERS: &[&str] = &[
        "⏸", "停用", "禁用", "离岗", "retired", "pause", "paused", "hold", "disabled", "off",
    ];
    roster.subclis.iter().any(|row| {
        row.parent_name.trim() == caller_name.trim()
            && {
                let cli = row.cli.trim();
                !cli.is_empty() && cli != "—"
            }
            && {
                let status = row.status.trim().to_lowercase();
                !INACTIVE_MARKERS.iter().any(|m| status.contains(m))
            }
    })
}

fn worktree_impl(
    service: &SubcliService,
    root: &Path,
    roster: &Roster,
    caller: &VerifiedCaller,
    params: &SubcliWorktreeCreateParams,
) -> SubcliResult<SubcliWorktreeCreateResult> {
    let title = params.title.trim().to_string();
    if title.is_empty() {
        return Err(SubcliError::invalid_params("缺少必填参数 --title <标题>"));
    }
    let host_human = caller.is_verified_host_human();
    let caller_name = caller.owner_label().to_string();
    let caller_member = if host_human {
        None
    } else {
        roster.member(&caller_name)
    };
    assert_leader_spawn_allowed(roster, caller, Some(&SubcliRole::Write))?;
    if !host_human {
        let pos = caller_member
            .map(|m| m.position.trim())
            .or_else(|| caller.position.as_deref().map(str::trim))
            .unwrap_or("");
        let allowed = pos == "supervisor"
            || (pos == "leader" && !crate::jobs::has_active_supervisor(roster));
        if !allowed {
            return Err(SubcliError::role_forbidden_cli(format!(
                "席位 \"{caller_name}\"（职位 \"{pos}\"）无权开写副本；仅 supervisor、独奏 leader 或宿主机 human 可调 worktree"
            )));
        }
    }
    if !host_human && has_active_subcli_row(roster, &caller_name) {
        return Err(SubcliError::role_forbidden_cli(format!(
            "席位 \"{caller_name}\" 已登记启用中的 subcli 行，请用 spawn；worktree 只用于无启用 subcli 行的席位"
        )));
    }
    crate::jobs::require_kickoff_gate(root, roster, Some(caller), &SubcliRole::Write)?;

    let open_writes = crate::jobs::list_open_write_jobs(root);
    let max_write =
        crate::jobs::resolve_effective_limits(&roster.subcli_config, service.env()).max_write;
    if (open_writes.len() as i64) >= max_write {
        let desc = open_writes
            .iter()
            .map(|m| format!("{} ({})", m.job, if m.status.is_empty() { "unknown" } else { &m.status }))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(SubcliError::concurrency_limit(format!(
            "达到写任务并发上限 ({}/{max_write})，未收口写任务：{desc}。请先 merge 或 discard 释放名额后再开副本。",
            open_writes.len()
        )));
    }

    let repo_given = crate::jobs::opt_str(&params.repo)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    // An explicit --repo relative path resolves against the
    // verified caller's cwd via the official checked resolver
    // (refused without one); the no---repo default stays the
    // project `repo/` directory.
    let (repo_rel, repo_dir) = match &repo_given {
        Some(rel) => {
            let dir = caller.resolve_path_checked(rel)?;
            let stored = dir
                .strip_prefix(root)
                .map(|r| {
                    // Lexically collapse `.`/`..` so the stored
                    // repo stays a clean project-relative path.
                    let mut cleaned = PathBuf::new();
                    for comp in r.components() {
                        match comp {
                            std::path::Component::CurDir => {}
                            std::path::Component::ParentDir => {
                                cleaned.pop();
                            }
                            other => cleaned.push(other.as_os_str()),
                        }
                    }
                    cleaned.to_string_lossy().replace('\\', "/")
                })
                .unwrap_or_else(|_| dir.to_string_lossy().into_owned());
            (stored, dir)
        }
        None => ("repo".to_string(), root.join("repo")),
    };
    if !repo_dir.exists() {
        return Err(SubcliError::for_code(
            codes::PROJECT_NOT_FOUND,
            format!("repo 目录不存在: {repo_rel}"),
        ));
    }
    let job_id = generate_job_id(root, &caller_name)?;
    let port = match allocate_free_port() {
        Ok(port) => port,
        Err(err) => {
            let _ = std::fs::remove_dir_all(job_dir_for(root, &job_id));
            return Err(err);
        }
    };
    let created = match create_worktree(&CreateWorktreeOpts {
        project_root: root.to_path_buf(),
        repo_dir: repo_dir.clone(),
        job_id: job_id.clone(),
        allow_dirty_base: params.allow_dirty_base.unwrap_or(false),
        seeds: seed_selection_from_roster(roster),
        port: Some(port),
        setup_hook: roster.subcli_config.worktree_setup.clone().unwrap_or_default(),
        setup_timeout_ms: crate::worktree::DEFAULT_HOOK_TIMEOUT_MS,
        include_budget: Default::default(),
        base_env: service.env().clone(),
    }) {
        Ok(created) => created,
        Err(err) => {
            let _ = std::fs::remove_dir_all(job_dir_for(root, &job_id));
            return Err(err);
        }
    };
    let effective_port = created.worktree_port.or(Some(port));
    let parent_term = caller_member
        .map(|m| m.hc_term.clone())
        .filter(|t| !t.is_empty() && t != "—")
        .unwrap_or_else(|| "—".to_string());
    let parent_native_id = caller_member
        .map(|m| m.native_id.clone())
        .filter(|t| !t.is_empty() && t != "—")
        .unwrap_or_else(|| "—".to_string());
    let model = caller_member
        .map(|m| m.engine.clone())
        .filter(|s| !s.is_empty() && s != "—")
        .unwrap_or_else(|| "—".to_string());
    let meta: codinghub_rpc_types::subcli::SubcliJobMeta = codinghub_rpc_types::subcli::SubcliJobMeta {
        job: job_id.clone(),
        subcli: "native".to_string(),
        parent_name: caller_name.clone(),
        parent_term,
        parent_native_id,
        cli: "native".to_string(),
        model,
        role: SubcliRole::Write,
        title: title.clone(),
        cwd: created.worktree_dir.to_string_lossy().into_owned(),
        repo: repo_rel.clone(),
        worktree: Some(Some(created.worktree_dir.to_string_lossy().into_owned())),
        branch: Some(Some(created.branch.clone())),
        base_sha: Some(Some(created.base_sha.clone())),
        base_branch: Some(created.base_branch.clone()),
        seeded_paths: created.seeded_paths.clone(),
        dirty_base: created.dirty_base,
        worktree_port: Some(effective_port.map(i64::from)),
        worktree_setup: Some(roster.subcli_config.worktree_setup.clone().map(Value::String)),
        worktree_teardown: Some(
            roster
                .subcli_config
                .worktree_teardown
                .clone()
                .map(Value::String),
        ),
        status: "worktree".to_string(),
        reason: Some(Some("copy".to_string())),
        attempts: 0,
        max_attempts: 1,
        timeout_minutes: Some(None),
        stall_minutes: Some(None),
        verify: Some(None),
        files: Vec::new(),
        session_id: Some(None),
        runner_pid: Some(None),
        child_pid: Some(None),
        tmux_socket: Some(None),
        tmux_session: Some(None),
        tmux_window: Some(None),
        tmux_pane_id: Some(None),
        tmux_target: Some(None),
        created_at: now_iso(),
        started_at: Some(None),
        ended_at: Some(None),
        notify: "none".to_string(),
        mail_id: Some(None),
        ..Default::default()
    };

    let task_body = format!(
        "---\ntitle: {}\nrole: write\n---\n\n副本任务：由 `{caller_name}` 的引擎自带子代理在本 worktree 内施工，无 runner / tmux 窗口。\n完成后由 `{caller_name}` 执行 `merge {job_id}`（或 discard 丢弃）。\n",
        serde_json::to_string(&title).unwrap_or_else(|_| "\"副本任务\"".to_string())
    );
    if let Err(err) = init_job_directory(root, &meta, &task_body) {
        if crate::jobs::job_paths(root, &job_id).meta.exists() {
            let _ = crate::jobs::update_job_meta_locked(
                &job_dir_for(root, &job_id),
                |cur| {
                    cur.status = "failed".to_string();
                    cur.reason = Some(Some("launch_failed".to_string()));
                    cur.error_message = Some(Some(err.message.clone()));
                    cur.ended_at = Some(Some(now_iso()));
                },
            );
        } else {
            let _ = std::fs::remove_dir_all(job_dir_for(root, &job_id));
        }
        let _ = wt_discard_job(&DiscardJobOpts {
            repo_dir: repo_dir.clone(),
            worktree_dir: Some(created.worktree_dir.clone()),
            branch: Some(created.branch.clone()),
            job_id: job_id.clone(),
            force: true,
            worktree_port: created.worktree_port.or(Some(port)),
            teardown_hook: roster
                .subcli_config
                .worktree_teardown
                .clone()
                .unwrap_or_default(),
            teardown_timeout_ms: crate::worktree::DEFAULT_HOOK_TIMEOUT_MS,
            base_env: service.env().clone(),
            seeded_paths: created.seeded_paths.clone(),
        });
        return Err(SubcliError::new(
            err.code,
            format!("初始化副本任务失败: {}", err.message),
            4,
        ));
    }
    Ok(SubcliWorktreeCreateResult {
        job: job_id,
        worktree: created.worktree_dir.to_string_lossy().into_owned(),
        branch: created.branch.clone(),
        base_sha: created.base_sha.clone(),
        base_branch: Some(created.base_branch.clone()),
        worktree_port: Some(effective_port.map(i64::from)),
        extra: Default::default(),
    })
}

// ---------------------------------------------------------------------
// Text formatting (legacy CLI surfaces)
// ---------------------------------------------------------------------

/// Formats a byte count (legacy `formatBytes`).
pub fn format_bytes(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b < 1024.0 {
        format!("{bytes} B")
    } else if b < 1024.0 * 1024.0 {
        format!("{:.1} KiB", b / 1024.0)
    } else if b < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} MiB", b / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GiB", b / (1024.0 * 1024.0 * 1024.0))
    }
}

/// Legacy text output for `subcli.spawn`.
pub fn format_spawn_text(result: &SubcliSpawnResult) -> String {
    format!("{}\n{}\n", result.job, result.card)
}

/// Legacy text output for `subcli.run` (card or still-running line).
pub fn format_run_text(result: &SubcliRunResult) -> String {
    if let Some(card) = &result.card_text {
        if card.ends_with('\n') {
            card.clone()
        } else {
            format!("{card}\n")
        }
    } else if let Some(message) = &result.message {
        format!("{message}\n")
    } else {
        String::new()
    }
}

/// Legacy text output for `subcli.status` (single and list shapes).
pub fn format_status_text(result: &SubcliStatusResult) -> String {
    let cargo = result.cargo_target_bytes.unwrap_or(0);
    if let Some(job) = &result.job {
        let meta = &job.meta;
        // C1410 #12: text output shows native-copy jobs as 副本.
        let display_owned;
        let display = if meta.status == "worktree" {
            display_owned = "副本".to_string();
            display_owned.as_str()
        } else {
            job.display_status
                .as_ref()
                .and_then(|o| o.as_deref())
                .unwrap_or(&meta.status)
        };
        let mut out = format!(
            "{}\t{}\t{}\t{}({})\t{}/{}\tattempts={}/{}\treason={}\n",
            meta.job,
            display,
            meta.role.as_str(),
            meta.subcli,
            meta.parent_name,
            meta.cli,
            meta.model,
            meta.attempts,
            meta.max_attempts,
            opt_str(&meta.reason).unwrap_or("—")
        );
        if meta.cli.trim() == "native" {
            out.push_str("tmux: —（副本任务，无窗口）\n");
            out.push_str(&format!("worktree: {}\n", opt_str(&meta.worktree).unwrap_or("—")));
        } else if opt_str(&meta.backend) == Some("herdr") {
            let target = opt_str(&meta.herdr_address)
                .or_else(|| opt_str(&meta.herdr_name))
                .unwrap_or(&meta.job);
            out.push_str(&format!(
                "herdr: address={} name={}（hc read {}）\n",
                opt_str(&meta.herdr_address).unwrap_or("—"),
                opt_str(&meta.herdr_name).unwrap_or("—"),
                target
            ));
        } else {
            out.push_str(&format!(
                "tmux: socket={} session={} window={} pane={}\n",
                opt_str(&meta.tmux_socket).unwrap_or(""),
                opt_str(&meta.tmux_session).unwrap_or(""),
                opt_str(&meta.tmux_window).unwrap_or(""),
                opt_str(&meta.tmux_pane_id).unwrap_or("—")
            ));
        }
        out.push_str(&format!("cargo-target: {}\n", format_bytes(cargo)));
        return out;
    }
    if result.jobs.is_empty() {
        return format!("（无任务）\ncargo-target: {}\n", format_bytes(cargo));
    }
    let mut out = "任务号\t状态\t角色\tsubcli(父级)\tCLI/模型\t尝试\t原因\ttmux\n".to_string();
    for job in &result.jobs {
        let meta = &job.meta;
        let display_owned;
        let display = if meta.status == "worktree" {
            display_owned = "副本".to_string();
            display_owned.as_str()
        } else {
            job.display_status
                .as_ref()
                .and_then(|o| o.as_deref())
                .unwrap_or(&meta.status)
        };
        let summary = if opt_str(&meta.backend) == Some("herdr") {
            opt_str(&meta.herdr_name)
                .or_else(|| opt_str(&meta.herdr_address))
                .unwrap_or(&meta.job)
                .to_string()
        } else if opt_str(&meta.tmux_session).is_none() || opt_str(&meta.tmux_window).is_none() {
            "—".to_string()
        } else {
            let pane = opt_str(&meta.tmux_pane_id)
                .map(|p| format!(" {p}"))
                .unwrap_or_default();
            format!(
                "{}/{}{pane}",
                opt_str(&meta.tmux_session).unwrap_or(""),
                opt_str(&meta.tmux_window).unwrap_or("")
            )
        };
        out.push_str(&format!(
            "{}\t{}\t{}\t{}({})\t{}/{}\t{}/{}\t{}\t{}\n",
            meta.job,
            display,
            meta.role.as_str(),
            meta.subcli,
            meta.parent_name,
            meta.cli,
            meta.model,
            meta.attempts,
            meta.max_attempts,
            opt_str(&meta.reason).unwrap_or("—"),
            summary
        ));
    }
    out.push_str(&format!("cargo-target: {}\n", format_bytes(cargo)));
    out
}

/// Pretty JSON text for any result value (legacy `--json` surface).
pub fn format_json<T: Serialize>(value: &T) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_default();
    text.push('\n');
    text
}

/// Legacy text output for `subcli.gc`.
pub fn format_gc_text(result: &SubcliGcResult) -> String {
    let mut out = result
        .stdout
        .clone()
        .flatten()
        .unwrap_or_default();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// All method names handled by the dispatcher (stable order).
pub fn rpc_method_names() -> &'static [&'static str] {
    SUBCLI_RPC_METHODS
}

#[cfg(test)]
mod t858_r2_tests {
    use super::*;
    use crate::jobs::parse_roster_content;

    #[test]
    fn t858_r2_non_solo_leader_write_gates_exit_4_and_adopt_to_supervisor_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let roster_txt = "\
## 成员
| 名字 | 职位 | 引擎 | hc终端 | 状态 |
|---|---|---|---|---|
| leader | leader | agy | t-l | 🟢闲 |
| supervisor | supervisor | codex | t-s1 | 🟢闲 |
| supervisor2 | supervisor | codex | t-s2 | 🟢闲 |
";
        std::fs::create_dir_all(root.join("ledger")).unwrap();
        std::fs::write(root.join("ledger/roster.md"), roster_txt).unwrap();
        let roster = parse_roster_content(roster_txt);
        let job_id = "sub1-20261226-120000-ab12";
        let job_dir = job_paths(root, job_id).dir;
        std::fs::create_dir_all(&job_dir).unwrap();
        let meta = codinghub_rpc_types::subcli::SubcliJobMeta {
            job: job_id.to_string(),
            subcli: "sub1".to_string(),
            parent_name: "leader".to_string(),
            parent_term: "t-l".to_string(),
            cli: "opencode".to_string(),
            role: SubcliRole::Write,
            status: "done".to_string(),
            ..Default::default()
        };
        write_job_meta(&job_dir, &meta).unwrap();
        let leader = VerifiedCaller {
            seat: Some("leader".into()),
            position: Some("leader".into()),
            is_host_human: false,
            is_subcli: false,
            subcli_job: None,
            subcli_name: None,
            hc_term: Some("t-l".into()),
            cwd: root.to_path_buf(),
            project_root: Some(root.to_path_buf()),
            is_external: false,
            source: "test".into(),
            pid: None,
            lang: None,
        };
        let svc = SubcliService::new(SubcliServiceConfig {
            project_root: Some(root.to_path_buf()),
            ..Default::default()
        });
        let e1 = resume_impl(&svc, root, &roster, &leader, &SubcliResumeParams {
            job: job_id.into(),
            message: Some("x".into()),
            ..Default::default()
        }).unwrap_err();
        assert_eq!(e1.exit_code, 4);
        assert_eq!(e1.code, codes::ROLE_FORBIDDEN);

        let e2 = merge_impl(&svc, root, &roster, &leader, &SubcliMergeParams {
            job: job_id.into(),
            ..Default::default()
        }).unwrap_err();
        assert_eq!(e2.exit_code, 4);
        assert_eq!(e2.code, codes::ROLE_FORBIDDEN);

        let e3 = adopt_impl(&svc, root, &roster, &leader, &SubcliAdoptParams {
            job: job_id.into(),
            to: "leader".into(),
            ..Default::default()
        }).unwrap_err();
        assert_eq!(e3.exit_code, 4);
        assert_eq!(e3.code, codes::ROLE_FORBIDDEN);

        let e4 = worktree_impl(&svc, root, &roster, &leader, &SubcliWorktreeCreateParams {
            title: "t".into(),
            ..Default::default()
        }).unwrap_err();
        assert_eq!(e4.exit_code, 4);
        assert_eq!(e4.code, codes::ROLE_FORBIDDEN);

        let ok = adopt_impl(&svc, root, &roster, &leader, &SubcliAdoptParams {
            job: job_id.into(),
            to: "supervisor2".into(),
            ..Default::default()
        }).unwrap();
        assert!(ok.ok);
        assert_eq!(ok.to, "supervisor2");
    }
}

#[cfg(test)]
mod c1758_tests {
    use super::*;
    use serde_json::json;

    const ROSTER: &str = "mode: M\nfull_access: true\nverifier_mode: leader\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 | 备注 |\n|---|---|---|---|---|---|---|\n| leader | leader | claude | t-l | n-l | 在线 |  |\n| supervisor | supervisor | codex | t-s | n-s | 在线 |  |\n";

    fn setup() -> (tempfile::TempDir, VerifiedCaller, VerifiedCaller, SubcliService) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("ledger")).unwrap();
        std::fs::create_dir_all(root.join("repo")).unwrap();
        std::fs::write(root.join("ledger/roster.md"), ROSTER).unwrap();
        let caller = |root: &Path, seat: &str, pos: &str, term: &str| -> VerifiedCaller {
            serde_json::from_value(json!({
                "seat": seat, "position": pos, "hcTerm": term,
                "isHostHuman": false, "isSubcli": false, "isExternal": false,
                "cwd": root, "projectRoot": root, "source": "test"
            })).unwrap()
        };
        let svc = SubcliService::new(SubcliServiceConfig {
            project_root: Some(root.to_path_buf()),
            ..Default::default()
        });
        let leader = caller(root, "leader", "leader", "t-l");
        let sup = caller(root, "supervisor", "supervisor", "t-s");
        (dir, leader, sup, svc)
    }

    fn params(root: &Path, verify: Option<&Path>) -> SubcliTaskParams {
        let v = verify
            .map(|m| format!("verify:\n  - touch {}\n", m.display()))
            .unwrap_or_default();
        SubcliTaskParams {
            project_root: Some(root.to_string_lossy().into_owned()),
            role: Some(SubcliRole::Read),
            task: Some(Some(format!("---\ntitle: t\nrole: read\n{v}---\n\nbody\n"))),
            ..Default::default()
        }
    }

    fn jobs_empty(root: &Path) -> bool {
        std::fs::read_dir(root.join("work/subcli/jobs"))
            .map(|it| it.count() == 0)
            .unwrap_or(true)
    }

    #[test]
    fn read_verify_rejected_before_job_creation() {
        let (dir, leader, sup, svc) = setup();
        let root = dir.path();
        let m1 = root.join("m1");
        let e1 = svc.spawn(Some(&leader), &params(root, Some(&m1))).unwrap_err();
        assert_eq!(e1.code, codes::ROLE_FORBIDDEN);
        assert_eq!(e1.exit_code, 4);
        assert!(!m1.exists() && jobs_empty(root));
        let m2 = root.join("m2");
        let e2 = svc.run(Some(&sup), &params(root, Some(&m2))).unwrap_err();
        assert_eq!(e2.code, codes::INVALID_PARAMS);
        assert!(!m2.exists() && jobs_empty(root));
    }

    #[test]
    fn read_without_verify_passes_verify_gate() {
        let (dir, leader, sup, svc) = setup();
        let root = dir.path();
        for c in [&leader, &sup] {
            let e = svc.spawn(Some(c), &params(root, None)).unwrap_err();
            assert_eq!(e.code, codes::PROJECT_NOT_FOUND, "reaches row selection: {e:?}");
        }
        assert!(jobs_empty(root));
    }
}
