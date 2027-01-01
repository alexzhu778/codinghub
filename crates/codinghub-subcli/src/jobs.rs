//! Job store, roster parsing, entry gates and status inspection.
//!
//! Covers `scripts/subcli/jobs.mjs` (meta IO + locking),
//! `scripts/roster.mjs` (`parseRosterContent` subset),
//! `scripts/subcli.mjs` spawn gates / kickoff gate / `handleStatus`,
//! and `initializer/src/subcli-status.mjs` (`inspectSubcliWorktrees`)
//! with exact output shapes. Meta records use
//! `codinghub_rpc_types::subcli::SubcliJobMeta` so unknown fields
//! round-trip through `extra` losslessly.

use crate::error::{SubcliError, SubcliResult, codes};
use chrono::{DateTime, Local, SecondsFormat, Utc};
use codinghub_rpc_types::subcli::{
    SubcliEnrichedJobMeta, SubcliHerdrLabels, SubcliJobMeta, SubcliKickoffFile, SubcliRole,
    SubcliStatusResult, SubcliWorktreeItem, SubcliWorktreesHttpResult, SubcliWorktreesStorage,
    SubcliWorktreesSummary,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Current timestamp in JS `toISOString()` shape (millis + `Z`).
pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Parses ISO-8601 / epoch-ish timestamps to epoch milliseconds.
pub fn parse_timestamp_ms(value: &str) -> Option<i64> {
    let s = value.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<i64>() {
        // Bare numbers in JS Date.parse are years; only accept long
        // epoch-millis values (>= 10 digits) as timestamps.
        if s.len() >= 10 {
            return Some(n);
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.fZ",
        "%Y-%m-%dT%H:%M:%SZ",
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d",
    ] {
        if fmt.contains("%:z") || fmt.contains("%.f") && !fmt.ends_with('Z') {
            if let Ok(dt) = DateTime::parse_from_str(s, fmt) {
                return Some(dt.timestamp_millis());
            }
        } else if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Some(ndt.and_utc().timestamp_millis());
        }
    }
    None
}

/// Epoch milliseconds now.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Formats epoch milliseconds as an ISO string.
pub fn iso_from_ms(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------
// Paths & meta IO
// ---------------------------------------------------------------------

/// Paths of one job directory (mirrors `jobPaths`).
#[derive(Debug, Clone, PartialEq)]
pub struct JobPaths {
    /// Job directory.
    pub dir: PathBuf,
    /// `task.md`.
    pub task: PathBuf,
    /// `meta.json`.
    pub meta: PathBuf,
    /// `pane.log`.
    pub pane_log: PathBuf,
    /// `verify.log`.
    pub verify_log: PathBuf,
    /// `result.md`.
    pub result: PathBuf,
    /// `card.md`.
    pub card: PathBuf,
    /// `session/` dir.
    pub session_dir: PathBuf,
    /// `.lock/` dir.
    pub lock_dir: PathBuf,
    /// `wait.lock`.
    pub wait_lock: PathBuf,
}

impl JobPaths {
    /// `events-<attempt>.jsonl` path.
    pub fn events_file(&self, attempt: i64) -> PathBuf {
        self.dir.join(format!("events-{attempt}.jsonl"))
    }
    /// `stderr-<attempt>.log` path.
    pub fn stderr_file(&self, attempt: i64) -> PathBuf {
        self.dir.join(format!("stderr-{attempt}.log"))
    }
}

/// `work/subcli/jobs` root.
pub fn jobs_root_dir(project_root: &Path) -> PathBuf {
    project_root.join("work").join("subcli").join("jobs")
}

/// Job directory for an id.
pub fn job_dir_for(project_root: &Path, job_id: &str) -> PathBuf {
    jobs_root_dir(project_root).join(job_id)
}

/// All paths for a job.
pub fn job_paths(project_root: &Path, job_id: &str) -> JobPaths {
    let dir = job_dir_for(project_root, job_id);
    JobPaths {
        task: dir.join("task.md"),
        meta: dir.join("meta.json"),
        pane_log: dir.join("pane.log"),
        verify_log: dir.join("verify.log"),
        result: dir.join("result.md"),
        card: dir.join("card.md"),
        session_dir: dir.join("session"),
        lock_dir: dir.join(".lock"),
        wait_lock: dir.join("wait.lock"),
        dir,
    }
}

/// `work/subcli/worktrees/<job>`.
pub fn worktree_dir_for(project_root: &Path, job_id: &str) -> PathBuf {
    project_root
        .join("work")
        .join("subcli")
        .join("worktrees")
        .join(job_id)
}

/// `work/subcli/cargo-target`.
pub fn cargo_target_dir_for(project_root: &Path) -> PathBuf {
    project_root
        .join("work")
        .join("subcli")
        .join("cargo-target")
}

/// Job id validity: `^[a-z][a-z0-9_-]{0,31}-\d{8}-\d{6}-[0-9a-f]{4}$`.
pub fn is_valid_job_id(job_id: &str) -> bool {
    // JS: ^[a-z][a-z0-9_-]{0,31}-\d{8}-\d{6}-[0-9a-f]{4}$
    if job_id.len() < 22 {
        return false;
    }
    let suffix_start = job_id.len() - 20;
    let Some(suffix) = job_id.get(suffix_start..) else {
        return false;
    };
    let Some(prefix) = job_id.get(..suffix_start) else {
        return false;
    };
    let Some(name) = prefix.strip_suffix('-') else {
        return false;
    };
    if name.is_empty() || name.len() > 32 {
        return false;
    }
    if !name.chars().next().is_some_and(|c| c.is_ascii_lowercase()) {
        return false;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return false;
    }
    let parts: Vec<&str> = suffix.split('-').collect();
    parts.len() == 3
        && parts[0].len() == 8
        && parts[0].chars().all(|c| c.is_ascii_digit())
        && parts[1].len() == 6
        && parts[1].chars().all(|c| c.is_ascii_digit())
        && parts[2].len() == 4
        && parts[2]
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// True-random lowercase hex string (`n_bytes` of CSPRNG output,
/// C1410 #4: workspace-locked `getrandom`, `/dev/urandom` fallback).
pub fn random_hex(n_bytes: usize) -> SubcliResult<String> {
    let mut buf = vec![0u8; n_bytes.max(1)];
    if getrandom::fill(&mut buf).is_err() {
        use std::io::Read as _;
        let mut f = fs::File::open("/dev/urandom")
            .map_err(|e| SubcliError::io(format!("读取 /dev/urandom 失败: {e}")))?;
        f.read_exact(&mut buf)
            .map_err(|e| SubcliError::io(format!("读取 /dev/urandom 失败: {e}")))?;
    }
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Generates a unique job id `<subcli>-<YYYYMMDD-HHMMSS>-<4 hex>`
/// (C1410 #4: local-time stamp via `chrono::Local`, true-random
/// suffix, atomic `create_dir` reservation — `AlreadyExists`
/// regenerates instead of trusting an `exists()` pre-check).
/// The returned id's job directory has been reserved (created
/// empty); [`init_job_directory`] fills it in.
pub fn generate_job_id(project_root: &Path, subcli_name: &str) -> SubcliResult<String> {
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    let jobs_root = jobs_root_dir(project_root);
    fs::create_dir_all(&jobs_root)?;
    for _ in 0..32 {
        let hex = random_hex(2)?;
        let candidate = format!("{subcli_name}-{stamp}-{hex}");
        if !is_valid_job_id(&candidate) {
            return Err(SubcliError::invalid_params(format!(
                "生成的任务号不符合规范: {candidate}"
            )));
        }
        match fs::create_dir(job_dir_for(project_root, &candidate)) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(SubcliError::io(err.to_string())),
        }
    }
    Err(SubcliError::invalid_params(format!(
        "无法生成唯一任务号（目录碰撞次数过多）: {subcli_name}"
    )))
}

/// Atomic file write: temp file in the same directory + rename.
/// The temp name carries true-random bytes and is created with
/// `create_new(true)` (C1410 #4), so concurrent writers can never
/// clobber each other's temp file.
pub fn write_file_atomic(target: &Path, content: &str) -> SubcliResult<()> {
    use std::io::Write as _;
    let dir = target.parent().ok_or_else(|| {
        SubcliError::invalid_params(format!("非法目标路径: {}", target.display()))
    })?;
    fs::create_dir_all(dir)?;
    let mut last_err: Option<std::io::Error> = None;
    for _ in 0..16 {
        let tmp = dir.join(format!(
            ".tmp-{}-{}-{}",
            std::process::id(),
            now_ms(),
            random_hex(8)?
        ));
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(SubcliError::io(err.to_string())),
        };
        if let Err(err) = file.write_all(content.as_bytes()) {
            let _ = fs::remove_file(&tmp);
            return Err(SubcliError::io(err.to_string()));
        }
        drop(file);
        return match fs::rename(&tmp, target) {
            Ok(()) => Ok(()),
            Err(err) => {
                let _ = fs::remove_file(&tmp);
                Err(SubcliError::io(err.to_string()))
            }
        };
    }
    Err(SubcliError::io(format!(
        "临时文件创建碰撞次数过多: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    )))
}

/// Reads one job meta (None when absent).
pub fn read_job_meta(job_dir: &Path) -> SubcliResult<Option<SubcliJobMeta>> {
    let meta_path = job_dir.join("meta.json");
    if !meta_path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&meta_path)?;
    let meta: SubcliJobMeta = serde_json::from_str(&text)?;
    Ok(Some(meta))
}

/// Writes one job meta atomically (pretty JSON + trailing newline).
pub fn write_job_meta(job_dir: &Path, meta: &SubcliJobMeta) -> SubcliResult<()> {
    let mut text = serde_json::to_string_pretty(meta)?;
    text.push('\n');
    write_file_atomic(&job_dir.join("meta.json"), &text)
}

/// One loaded job: meta + its directory (JS `listAllJobMetas` shape).
#[derive(Debug, Clone, PartialEq)]
pub struct JobRecord {
    /// Stored meta (job id backfilled from the directory name).
    pub meta: SubcliJobMeta,
    /// Job directory path.
    pub job_dir: PathBuf,
}

/// Lists all job metas sorted by `createdAt` descending (corrupt
/// entries skipped; missing `job` backfilled from the dir name).
pub fn list_all_job_metas(project_root: &Path) -> Vec<JobRecord> {
    let root = jobs_root_dir(project_root);
    let mut out: Vec<JobRecord> = Vec::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let meta_path = path.join("meta.json");
        if !meta_path.exists() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(mut meta) = serde_json::from_str::<SubcliJobMeta>(&text) else {
            continue;
        };
        if meta.job.trim().is_empty() {
            meta.job = entry.file_name().to_string_lossy().into_owned();
        }
        out.push(JobRecord {
            meta,
            job_dir: path,
        });
    }
    out.sort_by(|a, b| {
        b.meta
            .created_at
            .cmp(&a.meta.created_at)
            .then_with(|| b.meta.job.cmp(&a.meta.job))
    });
    out
}

/// One job directory whose `meta.json` is missing, unreadable or
/// unparseable (C1408 #2). Such directories are *known* jobs for
/// GC/status purposes: their worktrees/branches must never be
/// treated as orphans, and `status` must list them explicitly
/// instead of silently dropping them.
#[derive(Debug, Clone, PartialEq)]
pub struct CorruptJobEntry {
    /// Job directory name (the job id).
    pub job: String,
    /// Job directory path.
    pub job_dir: PathBuf,
    /// Human-readable failure detail (missing / unreadable / parse).
    pub detail: String,
}

/// Lists every `work/subcli/jobs/<id>/` directory whose `meta.json`
/// cannot be loaded, sorted ascending by directory name.
pub fn list_corrupt_job_entries(project_root: &Path) -> Vec<CorruptJobEntry> {
    let root = jobs_root_dir(project_root);
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    let mut out: Vec<CorruptJobEntry> = Vec::new();
    for dir in dirs {
        let job = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let meta_path = dir.join("meta.json");
        let detail: Option<String> = if !meta_path.exists() {
            Some("meta.json 缺失（jobs 目录存在但无 meta.json）".to_string())
        } else {
            match fs::read_to_string(&meta_path) {
                Err(err) => Some(format!("meta.json 不可读: {err}")),
                Ok(text) => match serde_json::from_str::<SubcliJobMeta>(&text) {
                    Ok(_) => None,
                    Err(err) => Some(format!("meta.json 解析失败: {err}")),
                },
            }
        };
        if let Some(detail) = detail {
            out.push(CorruptJobEntry {
                job,
                job_dir: dir,
                detail,
            });
        }
    }
    out
}

/// Builds the synthetic enriched entry shown by `status` for a
/// corrupt-meta job (`status: "corrupt"`,
/// `displayStatus: "corrupt(meta不可读)"`, `errorMessage` naming the
/// read/parse failure). Never probes a terminal for such jobs.
pub fn corrupt_enriched_job(entry: &CorruptJobEntry) -> SubcliEnrichedJobMeta {
    let mut meta = SubcliJobMeta {
        job: entry.job.clone(),
        status: "corrupt".to_string(),
        error_message: Some(Some(format!(
            "meta.json 不可读（corrupt）: {}",
            entry.detail
        ))),
        ..Default::default()
    };
    meta.extra.insert(
        "jobDir".to_string(),
        Value::String(entry.job_dir.to_string_lossy().into_owned()),
    );
    SubcliEnrichedJobMeta {
        meta,
        tmux_pane_matched: Some(false),
        tmux_pane_alive: Some(false),
        runner_alive: Some(false),
        pane_alive: Some(false),
        window_alive: Some(false),
        orphaned: Some(false),
        display_status: Some(Some("corrupt(meta不可读)".to_string())),
    }
}

/// Process state token from `/proc/<pid>/stat` text (first field
/// after the closing `)` of comm); `None` when no token is present.
pub fn proc_stat_state(stat_text: &str) -> Option<String> {
    let close = stat_text.rfind(')')?;
    let rest = stat_text[close + 1..].trim_start();
    rest.split_whitespace().next().map(str::to_string)
}

/// PID liveness via `/proc/<pid>/stat` (C1410 #9: only `Z`/`X`/`x`
/// count as dead; when `/proc/<pid>` exists but `stat` cannot be
/// read — `EACCES`/`hidepid` — or carries no state token, the
/// process is conservatively treated as alive).
pub fn pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    if !proc_dir.exists() {
        return false;
    }
    match fs::read_to_string(proc_dir.join("stat")) {
        Ok(stat) => match proc_stat_state(&stat) {
            Some(state) => !matches!(state.as_str(), "Z" | "X" | "x"),
            None => true,
        },
        Err(_) => true,
    }
}

/// mkdir-based job lock (`.lock/` + `owner.json`, stale recovery when
/// the owner pid is dead and the lock is older than the stale window).
pub fn with_job_lock<T>(
    job_dir: &Path,
    timeout: Duration,
    stale_after: Duration,
    f: impl FnOnce() -> SubcliResult<T>,
) -> SubcliResult<T> {
    let lock_dir = job_dir.join(".lock");
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match fs::create_dir(&lock_dir) {
            Ok(()) => {
                let owner = serde_json::json!({ "pid": std::process::id(), "at": now_ms() });
                let _ = fs::write(
                    lock_dir.join("owner.json"),
                    serde_json::to_string(&owner).unwrap_or_default(),
                );
                let result = f();
                let _ = fs::remove_dir_all(&lock_dir);
                return result;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(job_dir)?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if std::time::Instant::now() >= deadline {
                    if !try_recover_stale_lock(
                        &lock_dir,
                        Duration::from_millis(2000).min(stale_after),
                    ) {
                        return Err(SubcliError::state_invalid(format!(
                            "获取任务锁超时: {}",
                            lock_dir.display()
                        ))
                        .with_reason("lock_timeout"));
                    }
                    continue;
                }
                try_recover_stale_lock(&lock_dir, stale_after);
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(SubcliError::io(err.to_string())),
        }
    }
}

fn try_recover_stale_lock(lock_dir: &Path, stale_after: Duration) -> bool {
    let Ok(meta) = fs::metadata(lock_dir) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let age = SystemTime::now()
        .duration_since(modified)
        .unwrap_or_default();
    if age < stale_after {
        return false;
    }
    let owner_path = lock_dir.join("owner.json");
    if let Ok(text) = fs::read_to_string(&owner_path)
        && let Ok(value) = serde_json::from_str::<Value>(&text)
        && let Some(pid) = value.get("pid").and_then(Value::as_i64)
        && pid_alive(pid)
    {
        return false;
    }
    fs::remove_dir_all(lock_dir).is_ok()
}

/// Updates meta under the job lock: read-modify-write atomically.
pub fn update_job_meta_locked(
    job_dir: &Path,
    updater: impl FnOnce(&mut SubcliJobMeta),
) -> SubcliResult<SubcliJobMeta> {
    with_job_lock(
        job_dir,
        Duration::from_secs(15),
        Duration::from_secs(5),
        || {
            let mut cur = read_job_meta(job_dir)?.ok_or_else(|| {
                SubcliError::not_found_cli(format!(
                    "任务元信息不存在: {}",
                    job_dir.join("meta.json").display()
                ))
            })?;
            updater(&mut cur);
            write_job_meta(job_dir, &cur)?;
            Ok(cur)
        },
    )
}

/// Validates that a `Write` job's worktree is a real (non-symlink) git worktree
/// strictly inside `<project_root>/work/subcli/worktrees/` (fail-closed).
pub fn assert_write_worktree_managed(project_root: &Path, worktree: Option<&Path>) -> SubcliResult<PathBuf> {
    let wt = worktree.filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| {
        SubcliError::state_invalid("写任务缺少受管 worktree 路径，拒绝启动（fail-closed）").with_reason("worktree_required")
    })?;
    let meta = fs::symlink_metadata(wt).map_err(|_| {
        SubcliError::state_invalid(format!("写任务的受管 worktree 不存在: {}", wt.display())).with_reason("worktree_required")
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(SubcliError::state_invalid(format!("写任务的 worktree 须为真实目录: {}", wt.display())).with_reason("worktree_invalid"));
    }
    let managed = fs::canonicalize(project_root.join("work").join("subcli").join("worktrees")).map_err(|_| {
        SubcliError::state_invalid("项目受管 worktree 根目录不存在").with_reason("worktree_required")
    })?;
    let real = fs::canonicalize(wt).map_err(|_| {
        SubcliError::state_invalid(format!("无法解析写任务 worktree 路径: {}", wt.display())).with_reason("worktree_invalid")
    })?;
    if real == managed || !real.starts_with(&managed) {
        return Err(SubcliError::state_invalid(format!("写任务 worktree 不在受管目录 {} 内: {}", managed.display(), real.display())).with_reason("worktree_outside_managed_root"));
    }
    if !real.join(".git").exists() {
        return Err(SubcliError::state_invalid(format!("写任务 worktree 缺少 .git 元数据: {}", real.display())).with_reason("worktree_invalid"));
    }
    Ok(real)
}

/// Validates worktree invariants for a job metadata record before launch.
pub fn validate_write_job_worktree(project_root: &Path, meta: &SubcliJobMeta) -> SubcliResult<()> {
    if meta.role == SubcliRole::Write {
        assert_write_worktree_managed(project_root, opt_str(&meta.worktree).map(Path::new))?;
    }
    Ok(())
}

/// Project-wide dispatch lock serializing concurrency check + meta reservation (C1673 #3).
pub fn with_project_subcli_lock<T>(project_root: &Path, f: impl FnOnce() -> SubcliResult<T>) -> SubcliResult<T> {
    with_job_lock(&project_root.join("work").join("subcli"), Duration::from_secs(15), Duration::from_secs(5), f)
}

/// Reserves a pending job directory inside the project lock BEFORE slow worktree creation (C1673 #3).
pub fn reserve_pending_job_directory(project_root: &Path, meta: &SubcliJobMeta, raw_task_markdown: &str) -> SubcliResult<JobPaths> {
    init_job_directory_inner(project_root, meta, raw_task_markdown)
}

/// Creates the job directory (`task.md` + `meta.json` + `session/`).
pub fn init_job_directory(
    project_root: &Path,
    meta: &SubcliJobMeta,
    raw_task_markdown: &str,
) -> SubcliResult<JobPaths> {
    if meta.role == SubcliRole::Write && matches!(meta.status.as_str(), "pending" | "running" | "worktree") {
        validate_write_job_worktree(project_root, meta)?;
    }
    init_job_directory_inner(project_root, meta, raw_task_markdown)
}

fn init_job_directory_inner(
    project_root: &Path,
    meta: &SubcliJobMeta,
    raw_task_markdown: &str,
) -> SubcliResult<JobPaths> {
    let paths = job_paths(project_root, &meta.job);
    if let Some(parent) = paths.dir.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::create_dir(&paths.dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            if paths.task.exists() || paths.meta.exists() {
                return Err(SubcliError::state_invalid(format!(
                    "任务目录已存在（job id 碰撞）: {}",
                    paths.dir.display()
                ))
                .with_reason("job_id_collision"));
            }
            // Reserved by generate_job_id and still empty: ours.
        }
        Err(err) => return Err(SubcliError::io(err.to_string())),
    }
    fs::create_dir_all(&paths.session_dir)?;
    write_file_atomic(&paths.task, raw_task_markdown)?;
    write_job_meta(&paths.dir, meta)?;
    Ok(paths)
}

/// Writes `wait.lock` (`{pid, createdAt}`).
pub fn write_wait_lock(job_dir: &Path, pid: i64) -> SubcliResult<()> {
    let body = format!("{{\"pid\":{pid},\"createdAt\":{}}}\n", now_ms());
    write_file_atomic(&job_dir.join("wait.lock"), &body)
}

/// Reads `wait.lock`; corrupt/absent yields None.
pub fn read_wait_lock(job_dir: &Path) -> Option<i64> {
    let text = fs::read_to_string(job_dir.join("wait.lock")).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let pid = value.get("pid").and_then(Value::as_i64)?;
    (pid > 0).then_some(pid)
}

/// Removes `wait.lock` (absent is fine).
pub fn remove_wait_lock(job_dir: &Path) -> SubcliResult<()> {
    match fs::remove_file(job_dir.join("wait.lock")) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(SubcliError::io(err.to_string())),
    }
}

// Meta field accessors (double_option ergonomics).
/// String field from a double-option slot.
pub fn opt_str(value: &Option<Option<String>>) -> Option<&str> {
    value.as_ref().and_then(|inner| inner.as_deref())
}
/// Generic double-option accessor.
pub fn opt_value<T>(value: &Option<Option<T>>) -> Option<&T> {
    value.as_ref().and_then(|inner| inner.as_ref())
}

/// Hook-command accessor for opaque double-option Value slots
/// (`worktreeSetup`/`worktreeTeardown`): string values only.
pub fn opt_hook_str(value: &Option<Option<Value>>) -> &str {
    match opt_value(value) {
        Some(Value::String(s)) => s.as_str(),
        _ => "",
    }
}

/// Whether the meta is a native copy job (`cli == "native"`, no runner).
pub fn is_native_copy_job(meta: &SubcliJobMeta) -> bool {
    meta.cli.trim() == "native"
}

/// Whether the meta describes a Rust job. The typed DTO cannot
/// distinguish an absent `rust` key from explicit `false`, so
/// callers holding the job directory should prefer
/// [`is_rust_job_meta_with_explicit`] fed by
/// [`meta_rust_explicit`] (C1410 #8: explicit `false` wins and is
/// never overridden by files/verify detection).
pub fn is_rust_job_meta(meta: &SubcliJobMeta) -> bool {
    is_rust_job_meta_with_explicit(meta, None)
}

/// Rust judgement with the raw on-disk `rust` explicitness: an
/// explicit `false` is authoritative; explicit `true` (or the typed
/// `meta.rust` flag, for in-memory metas) marks a Rust job; absent
/// falls back to files/verify detection.
pub fn is_rust_job_meta_with_explicit(meta: &SubcliJobMeta, explicit: Option<bool>) -> bool {
    match explicit {
        Some(false) => false,
        Some(true) => true,
        None => {
            if meta.rust {
                return true;
            }
            let verify: Vec<String> = opt_value(&meta.verify).cloned().unwrap_or_default();
            detect_rust_task(&meta.files, &verify, None).0
        }
    }
}

/// Reads the raw `rust` value from a job's `meta.json` (`Some` only
/// when the key is present and boolean; C1410 #8 raw preservation).
pub fn meta_rust_explicit(job_dir: &Path) -> Option<bool> {
    let text = fs::read_to_string(job_dir.join("meta.json")).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.get("rust").and_then(Value::as_bool)
}

/// Single path is a Rust file (`.rs`, `Cargo.toml`, `Cargo.lock`, `build.rs`).
pub fn is_rust_file_path(raw_path: &str) -> bool {
    let s = raw_path.trim().replace('\\', "/");
    let s = s.strip_prefix("./").unwrap_or(&s);
    if s.is_empty() || s.ends_with('/') {
        return false;
    }
    let base = s.rsplit('/').next().unwrap_or(s);
    base.ends_with(".rs") || ["Cargo.toml", "Cargo.lock", "build.rs"].contains(&base)
}

/// Detects a Rust task from files/verify/explicit header.
/// Returns `(rust, reason)`.
pub fn detect_rust_task(
    files: &[String],
    verify: &[String],
    explicit: Option<bool>,
) -> (bool, Option<String>) {
    // C1410 #8: an explicit `rust: false` is authoritative and is
    // never overridden by files/verify hints.
    if explicit == Some(false) {
        return (false, None);
    }
    for file in files {
        if is_rust_file_path(file) {
            return (true, Some(format!("files:{}", file.trim())));
        }
    }
    for cmd in verify {
        if cmd_word_contains(cmd, "cargo") {
            return (true, Some(format!("verify:cargo:{}", cmd.trim())));
        }
        if cmd.contains("test:panel") {
            return (true, Some(format!("verify:test:panel:{}", cmd.trim())));
        }
    }
    if explicit == Some(true) {
        return (true, Some("header:rust".to_string()));
    }
    (false, None)
}

fn cmd_word_contains(cmd: &str, word: &str) -> bool {
    cmd.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|tok| tok.eq_ignore_ascii_case(word))
}

/// Terminal status (C1410 #12): anything other than the active
/// `pending`/`running` states — including future/unknown non-empty
/// statuses — is terminal and returns immediately. Empty status is
/// not terminal.
pub fn is_terminal_status(status: &str) -> bool {
    let s = status.trim();
    !s.is_empty() && s != "pending" && s != "running"
}

// ---------------------------------------------------------------------
// Roster parsing
// ---------------------------------------------------------------------

/// One `## 成员` row.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RosterMember {
    /// Member name (first column).
    pub name: String,
    /// Position column (falls back to name).
    pub position: String,
    /// Engine id.
    pub engine: String,
    /// hc terminal id/address (`—` when none).
    pub hc_term: String,
    /// Native session id (`—` when none).
    pub native_id: String,
    /// Home dir cell.
    pub home: Option<String>,
    /// Space cell.
    pub space: Option<String>,
    /// Runtime ownership (`local` default).
    pub runtime: String,
    /// Status cell.
    pub status: String,
    /// Note cell.
    pub note: String,
}

/// One `## subcli` row.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SubcliRow {
    /// Subcli config name.
    pub name: String,
    /// Parent seat name.
    pub parent_name: String,
    /// Parent terminal.
    pub parent_term: String,
    /// CLI/engine id.
    pub cli: String,
    /// Model id.
    pub model: String,
    /// Thinking effort (`—` normalized to empty).
    pub effort: String,
    /// Status cell.
    pub status: String,
    /// Note cell.
    pub note: String,
}

/// One seeded worktree path (`link <path>` / `copy <path>`).
#[derive(Debug, Clone, PartialEq)]
pub struct WorktreeSeed {
    /// `link` or `copy`.
    pub mode: String,
    /// Relative path.
    pub path: String,
}

/// Stage 196 / C1670 hot-reload defaults & ranges (`~/.config/codinghub/limits.json`).
pub const DEFAULT_MAX_WRITE: i64 = 2;
pub const DEFAULT_MAX_RUNNING: i64 = 6;
pub const LIMITS_MAX_WRITE_MIN: i64 = 1;
pub const LIMITS_MAX_WRITE_MAX: i64 = 6;
pub const LIMITS_MAX_RUNNING_MIN: i64 = 1;
pub const LIMITS_MAX_RUNNING_MAX: i64 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveConcurrencyLimits {
    pub max_write: i64,
    pub max_running: i64,
    pub from_limits_file: bool,
}

/// Resolves `~/.config/codinghub/limits.json` strictly from `env` (`CODINGHUB_LIMITS_FILE` > `HOME`).
/// The `CODINGHUB_LIMITS_FILE` override is honored only in an isolated runtime (test/dev);
/// production ignores it and reads `$HOME/.config/codinghub/limits.json`.
pub fn resolve_limits_file_path(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let env_map: std::collections::HashMap<String, String> =
        env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    if codinghub_project::test_guard::is_isolated_runtime(Some(&env_map))
        && let Some(p) = env.get("CODINGHUB_LIMITS_FILE").map(|s| s.trim()).filter(|s| !s.is_empty())
    {
        return Some(PathBuf::from(p));
    }
    env.get("HOME")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|h| PathBuf::from(h).join(".config").join("codinghub").join("limits.json"))
}

fn parse_limit_int(map: &serde_json::Map<String, Value>, key: &str, min: i64, max: i64, def: i64) -> i64 {
    map.get(key)
        .and_then(|v| v.as_i64())
        .filter(|v| (min..=max).contains(v))
        .unwrap_or(def)
}

/// Hot-reads `limits.json` fresh every call; falls back to defaults (2 / 6) on corrupt/out-of-range
/// and to roster config capped at 2 / 6 when the file is absent (C1670).
pub fn resolve_effective_limits(config: &SubcliConfig, env: &BTreeMap<String, String>) -> EffectiveConcurrencyLimits {
    if let Some(path) = resolve_limits_file_path(env) {
        match fs::read_to_string(&path) {
            Ok(text) => {
                let (max_write, max_running) = match serde_json::from_str::<Value>(&text) {
                    Ok(Value::Object(m)) => (
                        parse_limit_int(&m, "maxWrite", LIMITS_MAX_WRITE_MIN, LIMITS_MAX_WRITE_MAX, DEFAULT_MAX_WRITE),
                        parse_limit_int(&m, "maxRunning", LIMITS_MAX_RUNNING_MIN, LIMITS_MAX_RUNNING_MAX, DEFAULT_MAX_RUNNING),
                    ),
                    _ => (DEFAULT_MAX_WRITE, DEFAULT_MAX_RUNNING),
                };
                return EffectiveConcurrencyLimits { max_write, max_running, from_limits_file: true };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return EffectiveConcurrencyLimits {
                    max_write: DEFAULT_MAX_WRITE,
                    max_running: DEFAULT_MAX_RUNNING,
                    from_limits_file: true,
                };
            }
        }
    }
    EffectiveConcurrencyLimits {
        max_write: if config.max_write > 0 { config.max_write.clamp(1, DEFAULT_MAX_WRITE) } else { DEFAULT_MAX_WRITE },
        max_running: if config.max_running > 0 { config.max_running.clamp(1, DEFAULT_MAX_RUNNING) } else { DEFAULT_MAX_RUNNING },
        from_limits_file: false,
    }
}

/// `## subcli` numeric/string config with legacy defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct SubcliConfig {
    /// `max_running` (default 4).
    pub max_running: i64,
    /// `timeout_minutes` (default 60).
    pub timeout_minutes: i64,
    /// `stall_minutes` (default 10).
    pub stall_minutes: i64,
    /// `max_attempts` (default 3).
    pub max_attempts: i64,
    /// `rate_limit_wait_seconds` (default 180 when unset at runtime).
    pub rate_limit_wait_seconds: Option<i64>,
    /// `max_write` (default 3).
    pub max_write: i64,
    /// `gc_days` (default 3).
    pub gc_days: i64,
    /// `worktree_seed` entries.
    pub worktree_seed: Vec<WorktreeSeed>,
    /// `worktree_setup` hook command.
    pub worktree_setup: Option<String>,
    /// `worktree_teardown` hook command.
    pub worktree_teardown: Option<String>,
    /// Explicit `backend:` (`herdr`/`tmux`) when configured.
    pub backend: Option<String>,
}

impl Default for SubcliConfig {
    fn default() -> Self {
        Self {
            max_running: DEFAULT_MAX_RUNNING,
            timeout_minutes: 60,
            stall_minutes: 10,
            max_attempts: 3,
            rate_limit_wait_seconds: None,
            max_write: DEFAULT_MAX_WRITE,
            gc_days: 3,
            worktree_seed: Vec::new(),
            worktree_setup: None,
            worktree_teardown: None,
            backend: None,
        }
    }
}

/// One `## 席位环境` row.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SeatEnvRow {
    /// Seat name.
    pub name: String,
    /// Engine.
    pub engine: String,
    /// Native session id.
    pub native_id: String,
    /// Account home.
    pub account_home: Option<String>,
    /// Instance dir.
    pub instance_dir: Option<String>,
}

/// Parsed roster document.
#[derive(Debug, Clone, PartialEq)]
pub struct Roster {
    /// Mode line (`M` multi-seat / `S` single, default `S`).
    pub mode: String,
    /// `full_access:` flag (default true).
    pub full_access: bool,
    /// Derived/explicit verifier mode.
    pub verifier_mode: String,
    /// Members.
    pub members: Vec<RosterMember>,
    /// Subcli config block.
    pub subcli_config: SubcliConfig,
    /// Subcli rows.
    pub subclis: Vec<SubcliRow>,
    /// Seat-env rows.
    pub seat_envs: Vec<SeatEnvRow>,
}

impl Roster {
    /// Finds a member by name (or role fallback = name).
    pub fn member(&self, name: &str) -> Option<&RosterMember> {
        self.members.iter().find(|m| m.name == name)
    }
}

/// Converts a project-roster optional cell to the local string shape:
/// `None` (the JS `null` human cells) becomes `"—"`, while `Some` is
/// kept verbatim (including an empty string from an empty cell).
fn dash_if_none(value: Option<String>) -> String {
    value.unwrap_or_else(|| "—".to_string())
}

/// Parses roster markdown text (shared kernel of `parseRoster`).
///
/// Delegates all markdown parsing to
/// `codinghub_project::roster::parse_roster_content` (the single
/// `scripts/roster.mjs` port) and only adapts its DTOs onto the local
/// shapes this crate exposes:
///
/// - `space`/`home` keep the project `Option` verbatim, so a `—`
///   cell stays `Some("—")` (matching legacy JS `roster.mjs`).
/// - `runtime` keeps the project value (`"local"` for human rows
///   and placeholder cells).
/// - Human `engine`/`hc_term`/`native_id`/`status` are `None` in
///   the project DTO and become `"—"` here (see [`dash_if_none`]).
/// - `seat_envs[].account_home`/`instance_dir` keep the project's
///   tilde-expanded paths; they are only consumed for spawning and
///   are never written back into `roster.md` from here.
/// - The project-only `role` field on members is ignored (the
///   local DTO carries identity in `name`/`position` instead).
pub fn parse_roster_content(text: &str) -> Roster {
    let parsed = codinghub_project::roster::parse_roster_content(
        text,
        &codinghub_project::roster::ParseRosterOptions::default(),
    );
    let mode = parsed.mode_or("S");
    let codinghub_project::roster::Roster {
        full_access,
        verifier_mode,
        members,
        subcli_config,
        subclis,
        seat_envs,
        ..
    } = parsed;
    Roster {
        mode,
        full_access,
        verifier_mode,
        members: members
            .into_iter()
            .map(|m| RosterMember {
                name: m.name,
                position: m.position,
                engine: dash_if_none(m.engine),
                hc_term: dash_if_none(m.hc_term),
                native_id: dash_if_none(m.native_id),
                home: m.home,
                space: m.space,
                runtime: m.runtime,
                status: dash_if_none(m.status),
                note: m.note,
            })
            .collect(),
        subcli_config: SubcliConfig {
            max_running: i64::from(subcli_config.max_running),
            timeout_minutes: i64::from(subcli_config.timeout_minutes),
            stall_minutes: i64::from(subcli_config.stall_minutes),
            max_attempts: i64::from(subcli_config.max_attempts),
            rate_limit_wait_seconds: subcli_config.rate_limit_wait_seconds.map(i64::from),
            max_write: i64::from(subcli_config.max_write),
            gc_days: i64::from(subcli_config.gc_days),
            worktree_seed: subcli_config
                .worktree_seed
                .into_iter()
                .map(|seed| WorktreeSeed {
                    mode: seed.mode,
                    path: seed.path,
                })
                .collect(),
            worktree_setup: subcli_config.worktree_setup,
            worktree_teardown: subcli_config.worktree_teardown,
            backend: subcli_config.backend,
        },
        subclis: subclis
            .into_iter()
            .map(|row| SubcliRow {
                name: row.name,
                parent_name: row.parent_name,
                parent_term: row.parent_term,
                cli: row.cli,
                model: row.model,
                effort: row.effort,
                status: row.status,
                note: row.note,
            })
            .collect(),
        seat_envs: seat_envs
            .into_iter()
            .map(|row| SeatEnvRow {
                name: row.name,
                engine: row.engine,
                native_id: row.native_id,
                account_home: row.account_home,
                instance_dir: row.instance_dir,
            })
            .collect(),
    }
}

/// Parses `<project_root>/ledger/roster.md`.
pub fn parse_roster(project_root: &Path) -> SubcliResult<Roster> {
    let path = project_root.join("ledger").join("roster.md");
    let text = fs::read_to_string(&path).map_err(|err| {
        SubcliError::project_not_found(format!(
            "读取 ledger/roster.md 失败: {}（{}）",
            err,
            path.display()
        ))
        .with_reason("roster_read_failed")
    })?;
    Ok(parse_roster_content(&text))
}

// ---------------------------------------------------------------------
// Caller identity & entry gates (official VerifiedCaller, C1417)
// ---------------------------------------------------------------------

/// Core-verified caller identity: the official
/// `codinghub_rpc_types::caller::VerifiedCaller` (verified once by
/// `codinghub-core`). This crate never guesses identity from its
/// own environment or process ancestry; callers without a verified
/// identity pass `None` and are rejected with `CALLER_UNVERIFIED`.
pub use codinghub_rpc_types::caller::{VerifiedCaller, require_verified_caller};

/// Environment map from the process environment (pane
/// forwarding / backend probing input; never identity input).
pub fn process_env() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

/// Effective caller name for ownership checks (seat, else verified
/// host-human label, else position).
pub fn caller_name(caller: &VerifiedCaller) -> &str {
    caller.owner_label()
}

/// Unified entry gate: subcli-nested callers are rejected with
/// `SUBCLI_FORBIDDEN`/2 via the official `require_not_subcli`
/// (every subcommand except the `_pane` entry itself, matching the
/// legacy CLI guard), and verifier seats with
/// `FORBIDDEN_VERIFIER_SUBCLI`/4.
pub fn assert_entry_allowed(
    subcommand: &str,
    caller: &VerifiedCaller,
) -> SubcliResult<()> {
    if subcommand != "_pane" {
        caller.require_not_subcli()?;
    }
    if caller.is_verifier() {
        return Err(SubcliError::forbidden_verifier(
            "verifier 席位禁止调用 subcli",
        ));
    }
    Ok(())
}

/// Fails when the core could not map the caller to a seat or a
/// verified host human: a terminal/external caller with no seat is
/// `ROLE_UNMAPPED`/3; a caller carrying no identity at all is
/// `CALLER_UNVERIFIED`/4.
pub fn assert_caller_resolved(caller: &VerifiedCaller) -> SubcliResult<()> {
    if caller.is_verified_host_human() {
        return Ok(());
    }
    let has_seat = caller
        .seat
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_position = caller
        .position
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if has_seat || has_position {
        return Ok(());
    }
    if caller.is_external || caller.hc_term.is_some() {
        return Err(SubcliError::for_code(
            codes::ROLE_UNMAPPED,
            format!(
                "当前终端未映射至 roster 成员（{}），无权操作 subcli",
                caller.owner_label()
            ),
        )
        .with_reason("caller_unmapped"));
    }
    Err(SubcliError::caller_unverified(
        "调用者身份未经验真（VerifiedCaller 为空），拒绝执行 subcli 操作",
    ))
}

/// Job-management ownership check (verified host human passes;
/// others must be the recorded parent).
pub fn assert_can_manage_job(
    caller: &VerifiedCaller,
    _roster: &Roster,
    meta: &SubcliJobMeta,
) -> SubcliResult<()> {
    if caller.is_verified_host_human() {
        return Ok(());
    }
    let caller_name = caller.owner_label();
    if meta.parent_name != caller_name {
        return Err(SubcliError::role_forbidden_cli(format!(
            "越权：任务 {} 归属 {}，当前调用者为 {}",
            meta.job, meta.parent_name, caller_name
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Kickoff gate
// ---------------------------------------------------------------------

/// One `work/stages/NNN-*` directory entry.
#[derive(Debug, Clone, PartialEq)]
pub struct StageDir {
    /// Numeric prefix.
    pub num: i64,
    /// Directory name.
    pub dir_name: String,
}

/// Lists stage directories ascending by number.
pub fn list_stage_dirs(project_root: &Path) -> Vec<StageDir> {
    let stages_dir = project_root.join("work").join("stages");
    let Ok(entries) = fs::read_dir(&stages_dir) else {
        return Vec::new();
    };
    let mut out: Vec<StageDir> = Vec::new();
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let digits: String = name.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() == 3
            && name.chars().nth(3) == Some('-')
            && let Ok(num) = digits.parse::<i64>()
        {
            out.push(StageDir {
                num,
                dir_name: name,
            });
        }
    }
    out.sort_by(|a, b| a.num.cmp(&b.num).then_with(|| a.dir_name.cmp(&b.dir_name)));
    out
}

/// Active (highest-numbered) stage directory name.
pub fn active_stage_dir_name(project_root: &Path) -> Option<String> {
    list_stage_dirs(project_root)
        .last()
        .map(|s| s.dir_name.clone())
}

/// Kickoff record path: `work/runtime/subcli-kickoff.json`.
pub fn kickoff_record_path(project_root: &Path) -> PathBuf {
    project_root
        .join("work")
        .join("runtime")
        .join("subcli-kickoff.json")
}

/// Reads the kickoff record; absent/corrupt yields None.
pub fn read_kickoff_record(project_root: &Path) -> Option<SubcliKickoffFile> {
    let text = fs::read_to_string(kickoff_record_path(project_root)).ok()?;
    let parsed: SubcliKickoffFile = serde_json::from_str(&text).ok()?;
    let stage = opt_str(&parsed.stage).unwrap_or("").to_string();
    if stage.is_empty() {
        return None;
    }
    Some(parsed)
}

fn write_kickoff_record(project_root: &Path, record: &SubcliKickoffFile) -> SubcliResult<()> {
    let target = kickoff_record_path(project_root);
    let dir = target.parent().expect("parent").to_path_buf();
    fs::create_dir_all(&dir)?;
    let mut text = serde_json::to_string_pretty(record)?;
    text.push('\n');
    write_file_atomic(&target, &text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Kickoff gate evaluation result (legacy pure function shape).
#[derive(Debug, Clone, PartialEq)]
pub struct KickoffGate {
    /// Whether the gate passes.
    pub ok: bool,
    /// Whether the gate applies at all.
    pub required: bool,
    /// Active stage directory name.
    pub stage: Option<String>,
    /// Caller name when required.
    pub caller_name: Option<String>,
    /// Blocking message when not ok.
    pub message: Option<String>,
}

/// Pure kickoff-gate judgement (legacy `checkKickoffGate`): applies
/// only for write role + M mode + supervisor caller (not host human)
/// + an active stage directory exists.
pub fn check_kickoff_gate(
    project_root: &Path,
    roster: &Roster,
    caller: &VerifiedCaller,
    role: &SubcliRole,
) -> KickoffGate {
    let skip = KickoffGate {
        ok: true,
        required: false,
        stage: None,
        caller_name: None,
        message: None,
    };
    if *role != SubcliRole::Write {
        return skip;
    }
    if roster.mode != "M" {
        return skip;
    }
    if caller.is_verified_host_human() {
        return skip;
    }
    if caller.position.as_deref() != Some("supervisor") {
        return skip;
    }
    let Some(active_stage) = active_stage_dir_name(project_root) else {
        return skip;
    };
    let caller_name = caller.owner_label().to_string();
    let registered = read_kickoff_record(project_root).is_some_and(|record| {
        opt_str(&record.stage) == Some(active_stage.as_str())
            && record.members.contains_key(&caller_name)
    });
    if registered {
        return KickoffGate {
            ok: true,
            required: true,
            stage: Some(active_stage),
            caller_name: Some(caller_name),
            message: None,
        };
    }
    KickoffGate {
        ok: false,
        required: true,
        stage: Some(active_stage.clone()),
        caller_name: Some(caller_name),
        message: Some(format!(
            "未获 leader『开工』答复（阶段 {active_stage}）：先写开工前审读请示报 leader；只读任务不受限"
        )),
    }
}

/// Kickoff gate as a fallible check (`KICKOFF_REQUIRED`/6).
pub fn require_kickoff_gate(
    project_root: &Path,
    roster: &Roster,
    caller: Option<&VerifiedCaller>,
    role: &SubcliRole,
) -> SubcliResult<KickoffGate> {
    let caller = require_verified_caller(caller)?;
    let gate = check_kickoff_gate(project_root, roster, caller, role);
    if !gate.ok {
        return Err(SubcliError::kickoff_required(
            gate.message
                .clone()
                .unwrap_or_else(|| "缺少开工登记".to_string()),
        ));
    }
    Ok(gate)
}

/// Registers a kickoff member (legacy `handleKickoff` core):
/// leader/host-human only, stage must be the active one, target must
/// be a supervisor member. Returns the confirmation line.
pub fn register_kickoff(
    project_root: &Path,
    roster: &Roster,
    caller: Option<&VerifiedCaller>,
    stage_arg: &str,
    to: &str,
    id: Option<&str>,
) -> SubcliResult<String> {
    let caller = require_verified_caller(caller)?;
    let caller_name = caller.owner_label().to_string();
    if !(caller.is_verified_host_human() || caller.position.as_deref() == Some("leader")) {
        return Err(SubcliError::role_forbidden_cli(format!(
            "越权：仅 leader 或宿主机 human 可登记开工，当前调用者为 {caller_name}"
        )));
    }
    let stage_arg = stage_arg.trim();
    if stage_arg.len() != 3 || !stage_arg.chars().all(|c| c.is_ascii_digit()) {
        return Err(SubcliError::invalid_params(format!(
            "--stage 必须为三位阶段编号，收到: \"{stage_arg}\""
        )));
    }
    let dirs = list_stage_dirs(project_root);
    let Some(active) = dirs.last() else {
        return Err(SubcliError::for_code(
            codes::PROJECT_NOT_FOUND,
            "work/stages/ 下没有任何阶段目录，无法登记开工",
        ));
    };
    let stage_num: i64 = stage_arg.parse().unwrap_or(-1);
    if !dirs.iter().any(|d| d.num == stage_num) {
        return Err(SubcliError::for_code(
            codes::PROJECT_NOT_FOUND,
            format!("未找到阶段目录 work/stages/{stage_arg}-*"),
        ));
    }
    if !dirs
        .iter()
        .any(|d| d.num == stage_num && d.dir_name == active.dir_name)
    {
        return Err(SubcliError::for_code(
            codes::PROJECT_NOT_FOUND,
            format!(
                "--stage {stage_arg} 不是当前活跃阶段（编号最大为 {:03}：{}）",
                active.num, active.dir_name
            ),
        ));
    }
    let to = to.trim();
    if to.is_empty() {
        return Err(SubcliError::invalid_params("缺少必填参数 --to <名字>"));
    }
    let Some(target) = roster.member(to) else {
        return Err(SubcliError::for_code(
            codes::PROJECT_NOT_FOUND,
            format!("roster 无此成员 \"{to}\""),
        ));
    };
    if target.position != "supervisor" {
        return Err(SubcliError::invalid_params(format!(
            "--to \"{to}\" 的职位为 {}，仅 supervisor 可登记开工",
            target.position
        )));
    }
    let mut id_value: Option<String> = None;
    if let Some(id_raw) = id {
        let trimmed = id_raw.trim();
        let valid = trimmed.len() >= 4
            && trimmed.starts_with('C')
            && trimmed[1..].chars().all(|c| c.is_ascii_digit());
        if !valid {
            return Err(SubcliError::invalid_params(format!(
                "--id 必须形如 C###，收到: \"{trimmed}\""
            )));
        }
        id_value = Some(trimmed.to_string());
    }
    let prev = read_kickoff_record(project_root);
    let mut members = match &prev {
        Some(record) if opt_str(&record.stage) == Some(active.dir_name.as_str()) => {
            record.members.clone()
        }
        _ => Default::default(),
    };
    members.insert(
        to.to_string(),
        codinghub_rpc_types::subcli::SubcliKickoffMember {
            at: Some(Some(now_iso())),
            by: Some(Some(caller_name.clone())),
            id: Some(id_value.clone()),
            extra: Default::default(),
        },
    );
    let record = SubcliKickoffFile {
        stage: Some(Some(active.dir_name.clone())),
        members,
        extra: Default::default(),
    };
    write_kickoff_record(project_root, &record)?;
    Ok(format!(
        "kickoff {} → {}{}",
        active.dir_name,
        to,
        id.map(|v| format!(" ({v})")).unwrap_or_default()
    ))
}

// ---------------------------------------------------------------------
// Concurrency gates
// ---------------------------------------------------------------------

/// Active (running / fresh-pending) jobs for the max-running gate:
/// runner-pid liveness OR real backend pane probing (wave 2); with
/// an empty env the herdr probe is skipped (no hc resolution) while
/// tmux coords recorded in meta are still probed.
pub fn list_active_running_jobs(project_root: &Path) -> Vec<SubcliJobMeta> {
    list_active_running_jobs_with_env(project_root, &BTreeMap::new(), None, None)
}

/// [`list_active_running_jobs`] with an explicit probing environment
/// (legacy `listActiveRunningJobs`: runner pid OR backend pane).
pub fn list_active_running_jobs_with_env(
    project_root: &Path,
    env: &BTreeMap<String, String>,
    tmux_socket: Option<&str>,
    hc_bin: Option<&Path>,
) -> Vec<SubcliJobMeta> {
    let now = now_ms();
    let mut active = Vec::new();
    for record in list_all_job_metas(project_root) {
        let meta = &record.meta;
        let pid_alive = opt_value(&meta.runner_pid).is_some_and(|pid| pid_alive(*pid));
        let pane_alive = crate::backends::is_backend_job_alive(
            project_root,
            meta,
            env,
            tmux_socket,
            hc_bin,
        );
        if meta.status == "running" && (pid_alive || pane_alive) {
            active.push(meta.clone());
            continue;
        }
        if meta.status == "pending" {
            let ts = opt_str(&meta.resumed_at).unwrap_or(&meta.created_at);
            let fresh = parse_timestamp_ms(ts).is_some_and(|t| now - t < 15_000);
            if pane_alive || pid_alive || fresh {
                active.push(meta.clone());
            }
        }
    }
    active
}

fn is_open_write_job_meta(m: &SubcliJobMeta, now: i64) -> bool {
    if m.role != SubcliRole::Write
        || matches!(m.status.as_str(), "merged" | "discarded" | "rolled_back")
    {
        return false;
    }
    let pid_live = opt_value(&m.runner_pid).is_some_and(|pid| pid_alive(*pid));
    if m.status == "failed" && opt_str(&m.reason) == Some("launch_failed") && !pid_live {
        return false;
    }
    if opt_str(&m.worktree).is_some_and(|wt| Path::new(wt).exists()) || (m.status == "running" && pid_live) {
        return true;
    }
    let ts = opt_str(&m.resumed_at).unwrap_or(&m.created_at);
    m.status == "pending" && (pid_live || parse_timestamp_ms(ts).is_some_and(|t| now - t < 15_000))
}

/// Open (unmerged, worktree present or actively running/pending) write jobs
/// counted project-wide across all seats (including leader).
pub fn list_open_write_jobs(project_root: &Path) -> Vec<SubcliJobMeta> {
    let now = now_ms();
    list_all_job_metas(project_root)
        .into_iter()
        .map(|r| r.meta)
        .filter(|m| is_open_write_job_meta(m, now))
        .collect()
}

fn describe_open_write_jobs(jobs: &[SubcliJobMeta]) -> String {
    jobs.iter()
        .map(|m| {
            format!(
                "{} ({})",
                m.job,
                if m.status.is_empty() {
                    "unknown"
                } else {
                    &m.status
                }
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Spawn concurrency gates (legacy order): max-running, max-write,
/// single-Rust exclusivity — all `CONCURRENCY_LIMIT`/5. File-scope
/// overlap no longer rejects dispatch (C1410 #11: parallel write
/// jobs may declare overlapping scopes).
pub fn check_concurrency_gates(
    project_root: &Path,
    config: &SubcliConfig,
    role: &SubcliRole,
    is_rust: bool,
    new_files: &[String],
) -> SubcliResult<()> {
    check_concurrency_gates_with_env(
        project_root,
        config,
        role,
        is_rust,
        new_files,
        &BTreeMap::new(),
        None,
        None,
    )
}

/// [`check_concurrency_gates`] with the real probing environment
/// (C1410 #8: the herdr/tmux pane liveness probe runs against the
/// caller's actual env/socket/hc instead of being skipped, so
/// backend-pane jobs count toward the max-running gate). An open
/// write job whose raw `meta.json` says explicit `rust: false`
/// never occupies the Rust-exclusivity slot.
#[allow(clippy::too_many_arguments)]
pub fn check_concurrency_gates_with_env(
    project_root: &Path,
    config: &SubcliConfig,
    role: &SubcliRole,
    is_rust: bool,
    _new_files: &[String],
    env: &BTreeMap<String, String>,
    tmux_socket: Option<&str>,
    hc_bin: Option<&Path>,
) -> SubcliResult<()> {
    let limits = resolve_effective_limits(config, env);
    let max_running = limits.max_running;
    let active = list_active_running_jobs_with_env(project_root, env, tmux_socket, hc_bin);
    if (active.len() as i64) >= max_running {
        let names: Vec<String> = active.iter().map(|j| j.job.clone()).collect();
        return Err(SubcliError::concurrency_limit(format!(
            "达到并发上限 ({}/{max_running})，当前在跑任务：{}",
            active.len(),
            names.join(", ")
        )));
    }
    if *role == SubcliRole::Write {
        let open_writes = list_open_write_jobs(project_root);
        let max_write = limits.max_write;
        if (open_writes.len() as i64) >= max_write {
            return Err(SubcliError::concurrency_limit(format!(
                "达到写任务并发上限 ({}/{max_write})，未收口写任务：{}。请先 merge 或 discard 释放名额后再派发。",
                open_writes.len(),
                describe_open_write_jobs(&open_writes)
            )));
        }
        // C1410 #11: file-scope overlap no longer rejects dispatch.
        if is_rust {
            let now = now_ms();
            let occupied: Vec<SubcliJobMeta> = list_all_job_metas(project_root)
                .into_iter()
                .filter(|record| {
                    is_open_write_job_meta(&record.meta, now)
                        && is_rust_job_meta_with_explicit(
                            &record.meta,
                            meta_rust_explicit(&record.job_dir),
                        )
                })
                .map(|record| record.meta)
                .collect();
            if !occupied.is_empty() {
                return Err(SubcliError::concurrency_limit(format!(
                    "Rust 任务独占：未收口 Rust 写任务 {}。请先 merge 或 discard 占用者后再派发 Rust 任务。",
                    describe_open_write_jobs(&occupied)
                )));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Directory size & status
// ---------------------------------------------------------------------

/// Guarded cargo-target size: a missing or symlinked `cargo-target` reports `0`
/// (never follows a symlink that could point outside the project).
fn cargo_target_size_bytes(dir_path: &Path) -> i64 {
    match std::fs::symlink_metadata(dir_path) {
        Ok(meta) if !meta.file_type().is_symlink() => dir_size_bytes(dir_path),
        _ => 0,
    }
}

/// Recursive directory size in bytes (symlinks skipped).
pub fn dir_size_bytes(dir_path: &Path) -> i64 {
    let mut total: i64 = 0;
    let mut stack: Vec<PathBuf> = vec![dir_path.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file()
                && let Ok(meta) = entry.metadata()
            {
                total += meta.len() as i64;
            }
        }
    }
    total
}

/// Backend name for a meta (C1410 #12: unknown backend values
/// fall back to `tmux`).
pub fn backend_name_of_meta(meta: &SubcliJobMeta) -> String {
    match opt_str(&meta.backend) {
        Some(s) if !s.trim().is_empty() => crate::backends::normalize_backend_name(s)
            .unwrap_or("tmux")
            .to_string(),
        _ => "tmux".to_string(),
    }
}

/// Enriches a meta for status output with real backend pane
/// probing (legacy `enrich` in `handleStatus`): backend defaulting,
/// `tmuxPaneMatched`/`tmuxPaneAlive`/`paneAlive`/`windowAlive` from
/// the meta's backend (old metas probe as tmux), runner pid,
/// orphan/display status.
#[allow(clippy::too_many_arguments)]
pub fn enrich_meta_probed(
    project_root: &Path,
    meta: &SubcliJobMeta,
    for_text: bool,
    job_dir: Option<&Path>,
    env: &BTreeMap<String, String>,
    tmux_socket: Option<&str>,
    hc_bin: Option<&Path>,
) -> SubcliEnrichedJobMeta {
    let copy = is_native_copy_job(meta);
    let pid_alive_flag = opt_value(&meta.runner_pid).is_some_and(|pid| pid_alive(*pid));
    let backend = backend_name_of_meta(meta);
    let probe = if copy {
        crate::backends::PaneProbe::default()
    } else {
        crate::backends::probe_meta(project_root, meta, env, tmux_socket, hc_bin)
    };
    let pane_alive = probe.alive;
    // Legacy: herdr jobs report tmuxPaneMatched=false (no tmux pane).
    let pane_matched = if copy || backend == "herdr" {
        false
    } else {
        probe.matched
    };
    let orphaned = meta.status == "running" && !pid_alive_flag && !pane_alive;
    let raw_display = if orphaned { "orphaned" } else { &meta.status };
    let display_status = if for_text && meta.status == "worktree" {
        "副本".to_string()
    } else {
        raw_display.to_string()
    };
    let mut enriched_meta = meta.clone();
    enriched_meta.backend = Some(Some(backend.clone()));
    if enriched_meta.backend_reason.is_none() {
        enriched_meta.backend_reason = Some(None);
    }
    if copy {
        enriched_meta.tmux_socket = Some(None);
        enriched_meta.tmux_session = Some(None);
        enriched_meta.tmux_window = Some(None);
        // tmuxPaneId keeps the stored value for copy jobs (legacy).
    } else if backend == "herdr" {
        enriched_meta.tmux_socket = Some(opt_str(&meta.tmux_socket).map(str::to_string));
        enriched_meta.tmux_session = Some(opt_str(&meta.tmux_session).map(str::to_string));
        enriched_meta.tmux_window = Some(opt_str(&meta.tmux_window).map(str::to_string));
        enriched_meta.tmux_pane_id = Some(opt_str(&meta.tmux_pane_id).map(str::to_string));
    } else {
        enriched_meta.tmux_socket = Some(probe.socket.clone());
        enriched_meta.tmux_session = Some(probe.session.clone());
        enriched_meta.tmux_window = Some(probe.window_name.clone().or(probe.window.clone()));
        enriched_meta.tmux_pane_id = Some(
            probe
                .pane_id
                .clone()
                .or_else(|| opt_str(&meta.tmux_pane_id).map(str::to_string)),
        );
    }
    if let Some(dir) = job_dir {
        enriched_meta.extra.insert(
            "jobDir".to_string(),
            Value::String(dir.to_string_lossy().into_owned()),
        );
    }
    SubcliEnrichedJobMeta {
        meta: enriched_meta,
        tmux_pane_matched: Some(pane_matched),
        tmux_pane_alive: Some(pane_alive),
        runner_alive: Some(pid_alive_flag),
        pane_alive: Some(pane_alive),
        window_alive: Some(pane_alive),
        orphaned: Some(orphaned),
        display_status: Some(Some(display_status)),
    }
}

/// Compatibility wrapper with an empty probing env (project root
/// derived from the job dir when available).
pub fn enrich_meta(
    meta: &SubcliJobMeta,
    for_text: bool,
    job_dir: Option<&Path>,
) -> SubcliEnrichedJobMeta {
    let root: PathBuf = job_dir
        .and_then(|d| d.parent())
        .and_then(|d| d.parent())
        .and_then(|d| d.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    enrich_meta_probed(
        &root,
        meta,
        for_text,
        job_dir,
        &BTreeMap::new(),
        None,
        None,
    )
}

/// `subcli status` (legacy `handleStatus` JSON shapes): single job ->
/// `{job, cargoTargetBytes}`; list -> `{jobs, cargoTargetBytes}` with
/// host-human/all visibility filtering.
pub fn handle_status(
    project_root: &Path,
    _roster: &Roster,
    caller: Option<&VerifiedCaller>,
    env: &BTreeMap<String, String>,
    target_job: Option<&str>,
    all: bool,
) -> SubcliResult<SubcliStatusResult> {
    let caller = require_verified_caller(caller)?;
    assert_entry_allowed("status", caller)?;
    assert_caller_resolved(caller)?;
    let cargo_bytes = cargo_target_size_bytes(&cargo_target_dir_for(project_root));
    if let Some(job_id) = target_job {
        if !is_valid_job_id(job_id) {
            return Err(SubcliError::state_invalid(format!("非法任务号: {job_id}"))
                .with_reason("invalid_job_id"));
        }
        let dir = job_dir_for(project_root, job_id);
        let meta = match read_job_meta(&dir) {
            Ok(Some(meta)) => meta,
            Ok(None) | Err(_) => {
                // Corrupt/missing meta in an existing job directory:
                // list it explicitly instead of failing or dropping it
                // (C1408 #2). A wholly absent directory stays NOT_FOUND.
                if !dir.is_dir() {
                    return Err(SubcliError::not_found_cli(format!("未找到任务 {job_id}")));
                }
                let entry = list_corrupt_job_entries(project_root)
                    .into_iter()
                    .find(|e| e.job == job_id)
                    .unwrap_or(CorruptJobEntry {
                        job: job_id.to_string(),
                        job_dir: dir.clone(),
                        detail: "meta.json 不可读".to_string(),
                    });
                return Ok(SubcliStatusResult {
                    job: Some(corrupt_enriched_job(&entry)),
                    jobs: Vec::new(),
                    cargo_target_bytes: Some(cargo_bytes),
                    extra: Default::default(),
                });
            }
        };
        return Ok(SubcliStatusResult {
            job: Some(enrich_meta_probed(
                project_root,
                &meta,
                false,
                None,
                env,
                None,
                None,
            )),
            jobs: Vec::new(),
            cargo_target_bytes: Some(cargo_bytes),
            extra: Default::default(),
        });
    }
    let host_human = caller.is_verified_host_human();
    let caller_name = caller.owner_label();
    let mut jobs: Vec<SubcliEnrichedJobMeta> = list_all_job_metas(project_root)
        .iter()
        .filter(|record| all || host_human || record.meta.parent_name == caller_name)
        .map(|record| {
            enrich_meta_probed(
                project_root,
                &record.meta,
                false,
                Some(&record.job_dir),
                env,
                None,
                None,
            )
        })
        .collect();
    // Corrupt-meta directories must be listed, never silently
    // dropped (C1408 #2). Their parent is unknowable, so they are
    // shown to host-human / --all viewers only.
    if all || host_human {
        let mut corrupt = list_corrupt_job_entries(project_root);
        corrupt.sort_by(|a, b| b.job.cmp(&a.job));
        jobs.extend(corrupt.iter().map(corrupt_enriched_job));
    }
    Ok(SubcliStatusResult {
        job: None,
        jobs,
        cargo_target_bytes: Some(cargo_bytes),
        extra: Default::default(),
    })
}

// ---------------------------------------------------------------------
// Worktree inspection (initializer/src/subcli-status.mjs)
// ---------------------------------------------------------------------

fn dir_mtime_iso(path: &Path) -> String {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| {
            let ms = t
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            iso_from_ms(ms)
        })
        .unwrap_or_default()
}

fn collect_live_diff_stat(wt_dir: &Path, base_sha: &str) -> String {
    let reference = if base_sha.trim().is_empty() {
        "HEAD"
    } else {
        base_sha.trim()
    };
    let output = std::process::Command::new("git")
        .args(["-C"])
        .arg(wt_dir)
        .args(["diff", "--stat", reference])
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => String::new(),
    }
}

/// Pure-async-inspector port: scans `work/subcli/{jobs,worktrees,
/// cargo-target}` into the HTTP/RPC snapshot shape.
pub fn inspect_subcli_worktrees(
    project_root: &Path,
    include_live_diff: bool,
    max_diff_jobs: usize,
) -> SubcliWorktreesHttpResult {
    let subcli_root = project_root.join("work").join("subcli");
    let worktrees_root = subcli_root.join("worktrees");
    // name -> (path, bytes, mtime)
    let mut worktree_map: BTreeMap<String, (PathBuf, i64, String)> = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(&worktrees_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let mtime = dir_mtime_iso(&path);
            let bytes = dir_size_bytes(&path);
            worktree_map.insert(name, (path, bytes, mtime));
        }
    }
    let finished_write = ["merged", "discarded", "rolled_back"];
    let mut items: Vec<SubcliWorktreeItem> = Vec::new();
    let mut live_diff_candidates: Vec<(usize, PathBuf, String)> = Vec::new();
    let mut known_job_keys: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    // Corrupt-meta job directories are known jobs too: their
    // worktrees must not be reported as orphans (C1408 #2).
    if let Ok(entries) = fs::read_dir(jobs_root_dir(project_root)) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                known_job_keys.insert(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    for record in list_all_job_metas(project_root) {
        // list_all sorts desc; keep that order for the snapshot.
        let meta = &record.meta;
        let dir_name = record
            .job_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        known_job_keys.insert(dir_name.clone());
        known_job_keys.insert(meta.job.clone());
        let wt_info = worktree_map
            .get(&meta.job)
            .or_else(|| worktree_map.get(&dir_name));
        let worktree_exists = wt_info.is_some();
        let worktree_bytes = wt_info.map(|(_, b, _)| *b).unwrap_or(0);
        let role = meta.role.as_str().to_string();
        let protected = meta.status == "running"
            || (role == "write"
                && worktree_exists
                && !finished_write.contains(&meta.status.as_str()));
        let index = items.len();
        items.push(SubcliWorktreeItem {
            job: meta.job.clone(),
            title: meta.title.clone(),
            role,
            subcli: meta.subcli.clone(),
            parent_name: meta.parent_name.clone(),
            status: meta.status.clone(),
            reason: opt_str(&meta.reason).unwrap_or("").to_string(),
            branch: opt_str(&meta.branch).unwrap_or("").to_string(),
            worktree_port: Some(match opt_value(&meta.worktree_port) {
                Some(p) if *p > 0 => Some(*p),
                _ => None,
            }),
            worktree_exists,
            worktree_bytes,
            changed_files: meta.changed_files.clone(),
            diff_stat: meta.diff_stat.clone(),
            created_at: meta.created_at.clone(),
            ended_at: opt_str(&meta.ended_at).unwrap_or("").to_string(),
            protected,
            extra: Default::default(),
        });
        if worktree_exists
            && meta.diff_stat.is_empty()
            && let Some((wt_path, _, _)) = wt_info
        {
            live_diff_candidates.push((
                index,
                wt_path.clone(),
                opt_str(&meta.base_sha).unwrap_or("").to_string(),
            ));
        }
    }
    // Already sorted by createdAt desc via list_all_job_metas.
    if include_live_diff {
        for (index, wt_path, base_sha) in live_diff_candidates.iter().take(max_diff_jobs) {
            items[*index].diff_stat = collect_live_diff_stat(wt_path, base_sha);
        }
    }
    let mut orphan_worktrees: Vec<codinghub_rpc_types::subcli::SubcliOrphanWorktree> = Vec::new();
    for (name, (path, bytes, mtime)) in &worktree_map {
        if !known_job_keys.contains(name) {
            orphan_worktrees.push(codinghub_rpc_types::subcli::SubcliOrphanWorktree {
                name: name.clone(),
                path: path.to_string_lossy().into_owned(),
                bytes: *bytes,
                mtime: mtime.clone(),
                extra: Default::default(),
            });
        }
    }
    orphan_worktrees.sort_by(|a, b| {
        let ta = parse_timestamp_ms(&b.mtime).unwrap_or(0);
        let tb = parse_timestamp_ms(&a.mtime).unwrap_or(0);
        ta.cmp(&tb)
    });
    let worktrees_bytes: i64 = worktree_map.values().map(|(_, b, _)| *b).sum();
    let cargo_target_bytes = cargo_target_size_bytes(&subcli_root.join("cargo-target"));
    let running_count = items.iter().filter(|j| j.status == "running").count() as i64;
    let active_worktree_count = items.iter().filter(|j| j.worktree_exists).count() as i64;
    let protected_count = items.iter().filter(|j| j.protected).count() as i64;
    let orphan_count = orphan_worktrees.len() as i64;
    SubcliWorktreesHttpResult {
        ok: Some(true),
        project_root: Some(Some(project_root.to_string_lossy().into_owned())),
        jobs: items.clone(),
        orphan_worktrees,
        summary: Some(SubcliWorktreesSummary {
            total_jobs: items.len() as i64,
            running_count,
            active_worktree_count,
            orphan_worktree_count: orphan_count,
            protected_count,
            extra: Default::default(),
        }),
        storage: Some(SubcliWorktreesStorage {
            worktrees_bytes,
            cargo_target_bytes,
            total_bytes: worktrees_bytes + cargo_target_bytes,
            extra: Default::default(),
        }),
        extra: Default::default(),
    }
}

/// Builds a fresh pending meta for spawn (pure constructor mirroring
/// the `scripts/subcli.mjs` meta literal).
#[allow(clippy::too_many_arguments)]
pub fn build_spawn_meta(
    job_id: &str,
    row: &SubcliRow,
    parent_member: Option<&RosterMember>,
    backend: &str,
    backend_reason: Option<&str>,
    parent_position: &str,
    network: Option<bool>,
    effective_network: bool,
    role: &SubcliRole,
    title: &str,
    is_rust: bool,
    rust_reason: Option<String>,
    cwd: &str,
    repo: &str,
    worktree: Option<&str>,
    branch: Option<&str>,
    base_sha: Option<&str>,
    base_branch: Option<&str>,
    seeded_paths: Vec<String>,
    dirty_base: bool,
    worktree_port: Option<i64>,
    worktree_setup: Option<Value>,
    worktree_teardown: Option<Value>,
    config: &SubcliConfig,
    timeout_minutes: i64,
    verify: Vec<String>,
    files: Vec<String>,
    project_basename: &str,
) -> SubcliJobMeta {
    let parent_term = parent_member
        .map(|m| m.hc_term.clone())
        .filter(|t| !t.is_empty() && t != "—")
        .unwrap_or_else(|| {
            if row.parent_term.is_empty() {
                "—".to_string()
            } else {
                row.parent_term.clone()
            }
        });
    let parent_native_id = parent_member
        .map(|m| m.native_id.clone())
        .filter(|t| !t.is_empty() && t != "—")
        .unwrap_or_else(|| "—".to_string());
    let is_write = *role == SubcliRole::Write;
    let herdr_labels = (backend == "herdr").then(|| SubcliHerdrLabels {
        job: job_id.to_string(),
        kind: "subcli".to_string(),
        project: project_basename.to_string(),
        extra: Default::default(),
    });
    SubcliJobMeta {
        job: job_id.to_string(),
        subcli: row.name.clone(),
        parent_name: row.parent_name.clone(),
        parent_term: parent_term.clone(),
        parent_native_id,
        backend: Some(Some(backend.to_string())),
        backend_reason: Some(backend_reason.map(str::to_string)),
        parent_position: Some(Some(parent_position.to_string())),
        network: Some(network.map(Value::Bool)),
        effective_network: Some(Some(effective_network)),
        cli: row.cli.clone(),
        model: row.model.clone(),
        effort: row.effort.clone(),
        role: role.clone(),
        title: title.to_string(),
        rust: is_rust,
        rust_reason: Some(rust_reason),
        cwd: cwd.to_string(),
        repo: repo.to_string(),
        worktree: Some(worktree.map(str::to_string)),
        branch: Some(branch.map(str::to_string)),
        base_sha: Some(base_sha.map(str::to_string)),
        base_branch: Some(base_branch.map(str::to_string)),
        seeded_paths,
        dirty_base,
        worktree_port: Some(if is_write { worktree_port } else { None }),
        worktree_setup: Some(if is_write { worktree_setup } else { None }),
        worktree_teardown: Some(if is_write { worktree_teardown } else { None }),
        status: "pending".to_string(),
        reason: Some(None),
        attempts: 0,
        max_attempts: if config.max_attempts > 0 {
            config.max_attempts
        } else {
            3
        },
        timeout_minutes: Some(Some(timeout_minutes)),
        stall_minutes: Some(Some(if config.stall_minutes > 0 {
            config.stall_minutes
        } else {
            10
        })),
        verify: Some(Some(verify)),
        files,
        session_id: Some(None),
        runner_pid: Some(None),
        child_pid: Some(None),
        tmux_socket: Some(None),
        tmux_session: Some(None),
        tmux_window: Some(None),
        tmux_pane_id: Some(None),
        tmux_target: Some(None),
        herdr_address: if backend == "herdr" { Some(None) } else { None },
        herdr_name: if backend == "herdr" { Some(None) } else { None },
        herdr_parent: if backend == "herdr" {
            if parent_term.is_empty() || parent_term == "—" || parent_term == "-" {
                Some(None)
            } else {
                Some(Some(parent_term.clone()))
            }
        } else {
            None
        },
        herdr_labels: herdr_labels.map(Some),
        created_at: now_iso(),
        started_at: Some(None),
        ended_at: Some(None),
        notify: "none".to_string(),
        mail_id: Some(None),
        usage: Default::default(),
        verify_results: Vec::new(),
        out_of_scope_files: Vec::new(),
        changed_files: Vec::new(),
        diff_stat: String::new(),
        error_message: Some(None),
        resume_message: Some(None),
        checkpoint: None,
        merged_at: None,
        merged_sha: None,
        discarded_at: None,
        cancelled_at: None,
        resumed_at: None,
        review_resumes: None,
        adoptions: None,
        rollback_sha: None,
        rolled_back_at: None,
        rolled_back_by: None,
        rollback_diff_stat: None,
        extra: Default::default(),
    }
}

// ---------------------------------------------------------------------
// Spawn row selection (legacy selectSubcliRowForSpawn)
// ---------------------------------------------------------------------

/// Per-row validation report entry.
#[derive(Debug, Clone, PartialEq)]
pub struct SubcliRowReport {
    /// Row index in `roster.subclis`.
    pub index: usize,
    /// Validation errors (empty = ok).
    pub errors: Vec<String>,
}

/// Validates subcli rows against members/engines (legacy
/// `validateSubcliRows` subset: name shape/reserved/dup, parent
/// membership + canSpawn, cli canBeSubcli, model shape, effort list).
pub fn validate_subcli_rows(roster: &Roster) -> Vec<SubcliRowReport> {
    let reserved = [
        "human", "watchdog", "rotate", "courier", "system", "unknown", "subcli",
    ];
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut reports = Vec::new();
    for (i, row) in roster.subclis.iter().enumerate() {
        let label = format!("subcli[{i}]");
        let mut errors: Vec<String> = Vec::new();
        for (field, value) in [
            ("name", &row.name),
            ("parentName", &row.parent_name),
            ("parentTerm", &row.parent_term),
            ("cli", &row.cli),
            ("model", &row.model),
            ("effort", &row.effort),
            ("status", &row.status),
            ("note", &row.note),
        ] {
            if value.contains('|') || value.contains('\n') || value.contains('\r') {
                errors.push(format!("{label}.{field}: 禁止包含 | 或换行符"));
            }
        }
        let name = row.name.trim();
        let name_re_ok = !name.is_empty()
            && name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
            && name.len() <= 32
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
        if !name_re_ok {
            errors.push(format!(
                "{label}: 名字 \"{name}\" 不符合 ^[a-z][a-z0-9_-]{{0,31}}$"
            ));
        } else if reserved.contains(&name) {
            errors.push(format!("{label}: 名字 \"{name}\" 为保留名"));
        } else if roster.member(name).is_some() {
            errors.push(format!("{label}: 名字 \"{name}\" 与成员重名"));
        } else if seen.contains(name) {
            errors.push(format!("{label}: 名字 \"{name}\" 在 subcli 表内重复"));
        } else {
            seen.insert(name.to_string());
        }
        let parent_name = row.parent_name.trim();
        match roster.member(parent_name) {
            None => errors.push(format!("{label}: 父级名字 \"{parent_name}\" 不在成员表中")),
            Some(_parent) if parent_name == "human" => {
                errors.push(format!("{label}: 父级名字 \"{parent_name}\" 不在成员表中"))
            }
            Some(parent) => {
                if !crate::adapters::can_spawn_subcli(&parent.engine) {
                    errors.push(format!(
                        "{label}: 父级 \"{parent_name}\" 的引擎 \"{}\" 不允许派发 subcli（canSpawn=false）",
                        parent.engine
                    ));
                }
            }
        }
        let cli = row.cli.trim();
        if !crate::adapters::can_be_subcli(cli) {
            errors.push(format!(
                "{label}: CLI \"{cli}\" 不支持作为 subcli（canBeSubcli=false）"
            ));
        }
        let model = row.model.trim();
        if model.is_empty() || model.chars().any(char::is_whitespace) || model.contains('|') {
            errors.push(format!("{label}: 模型 \"{model}\" 非空且不得含空白或 |"));
        }
        let effort = row.effort.trim();
        if !effort.is_empty()
            && let Some(spec) = crate::adapters::subcli_spec(cli)
            && !spec.efforts.is_empty()
            && !spec.efforts.iter().any(|e| e == effort)
        {
            errors.push(format!(
                "{label}: 思考档位 \"{effort}\" 不在 {cli} 允许档位内（{}）",
                spec.efforts.join(", ")
            ));
        }
        reports.push(SubcliRowReport { index: i, errors });
    }
    reports
}

/// Options for spawn row selection.
#[derive(Debug, Clone, Default)]
pub struct SelectRowOpts {
    /// `--subcli <name>`.
    pub subcli: Option<String>,
    /// `--parent <name>` (host human only).
    pub parent: Option<String>,
}

/// Successful spawn selection.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectedSubcliRow {
    /// Selected row index.
    pub index: usize,
    /// Selected row (cloned).
    pub row: SubcliRow,
    /// Parent member, when found.
    pub parent_member: Option<RosterMember>,
    /// Warnings about other invalid rows (non-blocking).
    pub warnings: Vec<String>,
}

/// Whether the roster contains at least one active (non-paused/non-disabled) `supervisor` seat.
pub fn has_active_supervisor(roster: &Roster) -> bool {
    roster.members.iter().any(|m| {
        if m.position.trim() != "supervisor" {
            return false;
        }
        let st = m.status.trim().to_ascii_lowercase();
        !matches!(
            st.as_str(),
            "⏸" | "disabled" | "off" | "停用" | "已移除" | "retired"
        )
    })
}

/// Non-solo `leader` guard (Stage 196 R1 + Stage 198 I-587): when `>= 1` active
/// `supervisor` exists in the roster, `leader` is allowed to spawn `SubcliRole::Read`
/// (counted toward `max_running <= 6`, 0 write slots) but `Write`/`None` still fails
/// immediately with `ROLE_FORBIDDEN` (exit code `4`). Solo `leader` (0 active
/// supervisors) and verified host human remain allowed for all roles.
pub fn assert_leader_spawn_allowed(
    roster: &Roster,
    caller: &VerifiedCaller,
    role: Option<&SubcliRole>,
) -> SubcliResult<()> {
    if caller.is_verified_host_human() {
        return Ok(());
    }
    if matches!(role, Some(SubcliRole::Read)) {
        return Ok(());
    }
    let is_leader = caller.position.as_deref().map(str::trim) == Some("leader")
        || caller
            .seat
            .as_deref()
            .and_then(|name| roster.member(name.trim()))
            .is_some_and(|m| m.position.trim() == "leader");
    if is_leader && has_active_supervisor(roster) {
        return Err(SubcliError::role_forbidden(
            "非独奏阵容禁止 leader 派发写 subcli（仅放开 role: read 只读调查），请通过 stage_dispatch/query 交 supervisor 执行",
        ));
    }
    Ok(())
}

/// Selects the subcli row for spawn (legacy pure function port, default `role = None`).
pub fn select_subcli_row_for_spawn(
    roster: &Roster,
    caller: Option<&VerifiedCaller>,
    opts: &SelectRowOpts,
) -> SubcliResult<SelectedSubcliRow> {
    select_subcli_row_for_spawn_with_role(roster, caller, opts, None)
}

/// Selects the subcli row for spawn with an explicit task role (Stage 198 I-587).
/// Non-solo `leader` is allowed for `Some(SubcliRole::Read)` and rejected with
/// `ROLE_FORBIDDEN` (exit 4) for `Write`/`None`.
pub fn select_subcli_row_for_spawn_with_role(
    roster: &Roster,
    caller: Option<&VerifiedCaller>,
    opts: &SelectRowOpts,
    role: Option<&SubcliRole>,
) -> SubcliResult<SelectedSubcliRow> {
    let caller = require_verified_caller(caller)?;
    assert_leader_spawn_allowed(roster, caller, role)?;
    let subclis = &roster.subclis;
    if subclis.is_empty() {
        return Err(SubcliError::for_code(
            codes::PROJECT_NOT_FOUND,
            "当前项目未启用任何 subcli（ledger/roster.md ## subcli 为空）",
        ));
    }
    let row_label = |row: &SubcliRow| row.name.clone();
    let host_human = caller.is_verified_host_human();
    let parent_opt = opts.parent.as_deref().filter(|s| !s.trim().is_empty());
    let subcli_opt = opts.subcli.as_deref().filter(|s| !s.trim().is_empty());
    if parent_opt.is_some() && !host_human {
        return Err(SubcliError::role_forbidden_cli(
            "越权：仅宿主机 human（协作席位）可使用 --parent 参数",
        )
        .with_reason("forbidden_parent"));
    }
    let selected_idx: Option<usize>;
    if host_human {
        if let Some(parent) = parent_opt {
            let Some(parent_member) = roster
                .members
                .iter()
                .find(|m| m.name == parent && m.name != "human")
            else {
                return Err(SubcliError::for_code(
                    codes::PROJECT_NOT_FOUND,
                    format!("roster 无此父级成员 \"{parent}\""),
                ));
            };
            let _ = parent_member;
            let rows: Vec<usize> = subclis
                .iter()
                .enumerate()
                .filter(|(_, r)| r.parent_name == parent)
                .map(|(i, _)| i)
                .collect();
            if rows.is_empty() {
                return Err(SubcliError::for_code(
                    codes::PROJECT_NOT_FOUND,
                    format!("成员 \"{parent}\" 未启用 subcli"),
                ));
            }
            if let Some(want) = subcli_opt {
                match rows.iter().find(|&&i| subclis[i].name == want) {
                    Some(&i) => selected_idx = Some(i),
                    None => {
                        if let Some(other) = subclis.iter().find(|r| r.name == want) {
                            return Err(SubcliError::role_forbidden_cli(format!(
                                "越权/不匹配：subcli \"{want}\" 归属 {}，而非 {parent}",
                                other.parent_name
                            )));
                        }
                        return Err(SubcliError::for_code(
                            codes::PROJECT_NOT_FOUND,
                            format!("未找到 subcli \"{want}\""),
                        ));
                    }
                }
            } else if rows.len() == 1 {
                selected_idx = Some(rows[0]);
            } else {
                let names: Vec<String> = rows.iter().map(|&i| row_label(&subclis[i])).collect();
                return Err(SubcliError::role_forbidden_cli(format!(
                    "成员 \"{parent}\" 启用了多个 subcli（{}），请指定 --subcli",
                    names.join(", ")
                )));
            }
        } else if let Some(want) = subcli_opt {
            match subclis.iter().position(|r| r.name == want) {
                Some(i) => selected_idx = Some(i),
                None => {
                    return Err(SubcliError::for_code(
                        codes::PROJECT_NOT_FOUND,
                        format!("未找到 subcli \"{want}\""),
                    ));
                }
            }
        } else if subclis.len() == 1 {
            selected_idx = Some(0);
        } else {
            let names: Vec<String> = subclis.iter().map(row_label).collect();
            return Err(SubcliError::role_forbidden_cli(format!(
                "宿主机派活请指定 --parent 或 --subcli（可选：{}）",
                names.join(", ")
            )));
        }
    } else {
        let caller_name = caller.owner_label().to_string();
        let rows: Vec<usize> = subclis
            .iter()
            .enumerate()
            .filter(|(_, r)| r.parent_name == caller_name)
            .map(|(i, _)| i)
            .collect();
        if rows.is_empty() {
            return Err(SubcliError::for_code(
                codes::PROJECT_NOT_FOUND,
                format!("席位 \"{caller_name}\" 未启用 subcli"),
            ));
        }
        if let Some(want) = subcli_opt {
            match rows.iter().find(|&&i| subclis[i].name == want) {
                Some(&i) => selected_idx = Some(i),
                None => {
                    if let Some(other) = subclis.iter().find(|r| r.name == want) {
                        return Err(SubcliError::role_forbidden_cli(format!(
                            "越权：subcli \"{want}\" 归属 {}，当前调用者为 {caller_name}",
                            other.parent_name
                        )));
                    }
                    return Err(SubcliError::for_code(
                        codes::PROJECT_NOT_FOUND,
                        format!("未找到 subcli \"{want}\""),
                    ));
                }
            }
        } else if rows.len() == 1 {
            selected_idx = Some(rows[0]);
        } else {
            let names: Vec<String> = rows.iter().map(|&i| row_label(&subclis[i])).collect();
            return Err(SubcliError::role_forbidden_cli(format!(
                "席位 \"{caller_name}\" 启用了多个 subcli（{}），请指定 --subcli",
                names.join(", ")
            )));
        }
    }
    let selected_index = selected_idx.expect("selection resolved above");
    let reports = validate_subcli_rows(roster);
    let selected_errors = reports
        .iter()
        .find(|r| r.index == selected_index)
        .map(|r| r.errors.clone())
        .unwrap_or_default();
    let mut warnings: Vec<String> = Vec::new();
    for entry in &reports {
        if entry.index == selected_index || entry.errors.is_empty() {
            continue;
        }
        let row = &subclis[entry.index];
        warnings.push(format!(
            "subcli[{}] {}（父级 {}）不合法，已跳过：{}",
            entry.index,
            row_label(row),
            row.parent_name,
            entry.errors.join("；")
        ));
    }
    let selected = subclis[selected_index].clone();
    if !selected_errors.is_empty() {
        return Err(SubcliError::for_code(
            codes::PROJECT_NOT_FOUND,
            format!(
                "subcli \"{}\" 配置不合法（subcli[{selected_index}]）：{}",
                selected.name,
                selected_errors.join("；")
            ),
        ));
    }
    let status_trim = selected.status.trim();
    if status_trim == "⏸" || status_trim == "disabled" || status_trim == "off" {
        return Err(SubcliError::for_code(
            codes::PROJECT_NOT_FOUND,
            format!(
                "subcli \"{}\" 当前已暂停（状态 {status_trim}）",
                selected.name
            ),
        ));
    }
    let parent_member = roster.member(&selected.parent_name).cloned();
    Ok(SelectedSubcliRow {
        index: selected_index,
        row: selected,
        parent_member,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Realistic `roster.md` exercising every C1450 delegation ruling:
    /// a `—` space cell, a human row, tilde seat-env paths and a
    /// spawnable subcli row.
    const ROSTER_TEXT: &str = "\
mode: M
full_access: true
verifier_mode: leader

## 成员
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|---|---|
| leaderA | leader | claude | term-leader | nat-leader | — | — | local | 在线 |  |
| supA | supervisor | claude | term-supA | nat-supA | ~/home-a | space-a | local | 在线 |  |
| human | human | — | — | — | — | — | — | — | 宿主机 |

## subcli
max_running: 2
max_write: 1
timeout_minutes: 45
stall_minutes: 7
max_attempts: 2
gc_days: 5
worktree_seed: link node_modules · copy .cache-seed
worktree_setup: echo setup-ok
worktree_teardown: echo teardown-ok

| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|
| subclia | supA | term-supA | pi | demo-model | high | 在线 |  |

## 席位环境
| 名字 | 引擎 | 原生会话id | 账号目录 | 实例目录 |
|---|---|---|---|---|
| supA | claude | nat-supA | ~/.claude-a | ~/inst-a |
";

    #[test]
    fn parse_roster_content_delegates_to_codinghub_project() {
        let roster = parse_roster_content(ROSTER_TEXT);
        assert_eq!(roster.mode, "M");
        assert!(roster.full_access);
        assert_eq!(roster.verifier_mode, "leader");
        assert_eq!(roster.subcli_config.max_running, 2);
        assert_eq!(roster.subcli_config.worktree_seed.len(), 2);

        // Ruling 1: a `—` space cell stays `Some("—")`.
        let leader = roster.member("leaderA").expect("leaderA member");
        assert_eq!(leader.space.as_deref(), Some("—"));
        assert_eq!(leader.hc_term, "term-leader");

        // Rulings 2+3: human runtime is `local`, and the project
        // `None` cells (`engine`/`hc_term`/`native_id`/`status`)
        // become `"—"` in the local DTO.
        let human = roster.member("human").expect("human member");
        assert_eq!(human.runtime, "local");
        assert_eq!(human.engine, "—");
        assert_eq!(human.hc_term, "—");
        assert_eq!(human.native_id, "—");
        assert_eq!(human.status, "—");

        // Ruling 4: seat-env account home keeps the tilde-expanded
        // path (`$HOME` from the process environment, exactly like
        // the project parser's thin shell; unexpanded when unset).
        let seat_env = roster
            .seat_envs
            .iter()
            .find(|row| row.name == "supA")
            .expect("supA seat env");
        let expected_account_home = match std::env::var_os("HOME") {
            Some(home) if !home.is_empty() => {
                let home = home.to_string_lossy().trim_end_matches('/').to_string();
                format!("{home}/.claude-a")
            }
            _ => "~/.claude-a".to_string(),
        };
        assert_eq!(
            seat_env.account_home.as_deref(),
            Some(expected_account_home.as_str())
        );

        // Selecting the subcli seat + parent terminal matches legacy:
        // supA's row resolves with supA as parent member and the
        // row's parent terminal preserved verbatim.
        let caller = VerifiedCaller {
            seat: Some("supA".to_string()),
            position: Some("supervisor".to_string()),
            is_host_human: false,
            is_subcli: false,
            subcli_job: None,
            subcli_name: None,
            hc_term: Some("term-supA".to_string()),
            cwd: PathBuf::new(),
            project_root: None,
            is_external: false,
            source: "test".to_string(),
            pid: None,
            lang: None,
        };
        let picked = select_subcli_row_for_spawn(
            &roster,
            Some(&caller),
            &SelectRowOpts {
                subcli: Some("subclia".to_string()),
                parent: None,
            },
        )
        .expect("subclia selection");
        assert_eq!(picked.row.name, "subclia");
        assert_eq!(picked.row.parent_name, "supA");
        assert_eq!(picked.row.parent_term, "term-supA");
        let parent = picked.parent_member.expect("parent member");
        assert_eq!(parent.name, "supA");
        assert_eq!(parent.hc_term, "term-supA");
        assert_eq!(parent.native_id, "nat-supA");
    }

    #[test]
    fn t858_non_solo_leader_allows_read_subcli_and_rejects_write_exit_4() {
        let content = "\
## 成员
| 名字 | 职位 | 引擎 | hc终端 | 状态 |
|---|---|---|---|---|
| leader | leader | agy | t-leader | 🟢闲 |
| supervisor | supervisor | codex | t-sup | 🟢闲 |

## subcli
| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|
| sub_l | leader | t-leader | opencode | gpt-5 | low | 🟢闲 | - |
| sub_s | supervisor | t-sup | claude | sonnet | low | 🟢闲 | - |
";
        let roster = parse_roster_content(content);
        let leader = VerifiedCaller {
            seat: Some("leader".to_string()),
            position: Some("leader".to_string()),
            is_host_human: false,
            is_subcli: false,
            subcli_job: None,
            subcli_name: None,
            hc_term: Some("t-leader".to_string()),
            cwd: PathBuf::new(),
            project_root: None,
            is_external: false,
            source: "test".to_string(),
            pid: None,
            lang: None,
        };
        let picked = select_subcli_row_for_spawn_with_role(
            &roster,
            Some(&leader),
            &SelectRowOpts::default(),
            Some(&SubcliRole::Read),
        )
        .expect("non-solo leader must be allowed to spawn role: read");
        assert_eq!(picked.row.name, "sub_l");

        let write_err = select_subcli_row_for_spawn_with_role(
            &roster,
            Some(&leader),
            &SelectRowOpts::default(),
            Some(&SubcliRole::Write),
        )
        .unwrap_err();
        assert_eq!(write_err.code, codes::ROLE_FORBIDDEN);
        assert_eq!(write_err.exit_code, 4);

        let none_err = select_subcli_row_for_spawn(
            &roster,
            Some(&leader),
            &SelectRowOpts::default(),
        )
        .unwrap_err();
        assert_eq!(none_err.code, codes::ROLE_FORBIDDEN);
        assert_eq!(none_err.exit_code, 4);
    }
}
