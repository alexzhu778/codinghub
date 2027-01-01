//! Store & thread index abstraction for Codex's `state_5.sqlite` store.
//!
//! Abstracts SQLite `threads` queries behind [`CodexThreadStore`] with a deterministic
//! in-memory implementation ([`MemoryCodexThreadStore`]) and a filesystem snapshot/mtime
//! change detector ([`StoreSnapshotGuard`]) corresponding to `openCodexStore` and
//! `CodexStoreChanged` in `ovis/server/codex.ts`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(unix))]
use std::time::UNIX_EPOCH;

use indexmap::IndexMap;
use js_blank::is_js_blank;
use ovis_codex_rollout_parser::{codex_rollout_path, stored_cwd_condition};
use ovis_pane_state::AgentSessionInfo;
use serde::{Deserialize, Serialize};

use crate::error::{CodexSessionStoreError, Result};
use crate::matching::{as_codex_title, is_uuid, titled_thread};

/// Side files that indicate a live Codex process holds the SQLite store open.
const SIDE_FILE_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

/// A single row from Codex's `threads` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexThreadRecord {
    pub id: String,
    pub rollout_path: String,
    pub cwd: String,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub agent_role: Option<String>,
    /// Unix timestamp in seconds.
    #[serde(default)]
    pub created_at: i64,
    /// Optional millisecond-precision creation timestamp (Codex 0.163+).
    #[serde(default)]
    pub created_at_ms: Option<i64>,
    /// Unix timestamp in seconds.
    #[serde(default)]
    pub updated_at: i64,
    /// Thread source (e.g. `"cli"`, `"vscode"`, `"exec"`, or subagent JSON).
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub first_user_message: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

/// Optional columns present in the `threads` table schema (`pragma_table_info('threads')`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexStoreSchema {
    pub has_source: bool,
    pub has_first_user_message: bool,
    pub has_created_at_ms: bool,
    pub has_name: bool,
    pub has_title: bool,
}

impl Default for CodexStoreSchema {
    fn default() -> Self {
        Self {
            has_source: true,
            has_first_user_message: true,
            has_created_at_ms: true,
            has_name: true,
            has_title: true,
        }
    }
}

/// Metadata snapshot of `state_5.sqlite` for immutable read settlement detection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

fn read_file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
        let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
        Some(FileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime_ns,
            ctime_ns,
        })
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i128);
        Some(FileStamp {
            dev: 0,
            ino: 0,
            size: meta.len(),
            mtime_ns,
            ctime_ns: mtime_ns,
        })
    }
}

fn has_side_files(store: &Path) -> bool {
    let Some(base) = store.to_str() else {
        return false;
    };
    SIDE_FILE_SUFFIXES
        .iter()
        .any(|suffix| Path::new(&format!("{base}{suffix}")).exists())
}

/// File-based snapshot and settlement guard mirroring `openCodexStore` in `ovis/server/codex.ts`.
///
/// Tracks whether the store was opened immutably (no `-wal`/`-shm`/`-journal` side files)
/// and verifies via [`StoreSnapshotGuard::settled`] that the store neither moved nor changed
/// while queries were executed.
#[derive(Debug, Clone)]
pub struct StoreSnapshotGuard {
    named: PathBuf,
    resolved: Option<PathBuf>,
    before: Option<FileStamp>,
    immutable: bool,
}

impl StoreSnapshotGuard {
    /// Captures a snapshot of `<home>/state_5.sqlite` matching `openCodexStore(home)`.
    pub fn open(home: &Path) -> Result<Self> {
        let named = home.join("state_5.sqlite");
        let Ok(store) = fs::canonicalize(&named) else {
            return Ok(Self {
                named,
                resolved: None,
                before: None,
                immutable: false,
            });
        };
        let before = read_file_stamp(&store).ok_or_else(|| {
            CodexSessionStoreError::StoreUnavailable(format!(
                "cannot stat codex store {}",
                store.display()
            ))
        })?;
        let held = has_side_files(&store);
        Ok(Self {
            named,
            resolved: Some(store),
            before: Some(before),
            immutable: !held,
        })
    }

    /// Returns `true` if no WAL/SHM/journal side file was present when opened.
    #[must_use]
    pub const fn is_immutable(&self) -> bool {
        self.immutable
    }

    /// Verifies that the store has not moved or changed since [`Self::open`].
    ///
    /// Returns [`CodexSessionStoreError::StoreChanged`] on any detected change.
    pub fn settled(&self) -> Result<()> {
        let (Some(store), Some(before)) = (&self.resolved, &self.before) else {
            return Ok(());
        };
        let same = || -> bool {
            let Ok(now_path) = fs::canonicalize(&self.named) else {
                return false;
            };
            let Some(now_stamp) = read_file_stamp(&now_path) else {
                return false;
            };
            now_path == *store && now_stamp.dev == before.dev && now_stamp.ino == before.ino
        };

        if !self.immutable {
            if !same() {
                return Err(CodexSessionStoreError::StoreChanged(
                    "Codex's store was moved while it was read".to_string(),
                ));
            }
            return Ok(());
        }

        let Some(now) = read_file_stamp(store) else {
            return Err(CodexSessionStoreError::StoreChanged(
                "Codex's store changed while it was read".to_string(),
            ));
        };
        if !same()
            || has_side_files(store)
            || now.size != before.size
            || now.mtime_ns != before.mtime_ns
            || now.ctime_ns != before.ctime_ns
        {
            return Err(CodexSessionStoreError::StoreChanged(
                "Codex's store changed while it was read".to_string(),
            ));
        }
        Ok(())
    }

    /// Mirrors `storeUnchanged(opened)` in `ovis/server/codex.ts`.
    #[must_use]
    pub fn store_unchanged(&self) -> bool {
        if !self.immutable {
            return true;
        }
        self.settled().is_ok()
    }
}

/// Returns whether a thread row's `source` column qualifies as interactive (`cli` or `vscode`),
/// mirroring `interactive(db)` in `ovis/server/codex.ts`.
#[must_use]
pub fn is_interactive_source(source: Option<&str>, has_source_col: bool) -> bool {
    if !has_source_col {
        return true;
    }
    matches!(source, Some("cli" | "vscode"))
}

/// Earliest creation timestamp in milliseconds (`COALESCE(created_at_ms, created_at * 1000)`).
#[must_use]
pub fn thread_created_earliest_ms(record: &CodexThreadRecord, has_created_at_ms: bool) -> i64 {
    if has_created_at_ms && let Some(ms) = record.created_at_ms {
        return ms;
    }
    record.created_at.saturating_mul(1000)
}

/// Latest creation timestamp in milliseconds (`COALESCE(created_at_ms, created_at * 1000 + 999)`).
#[must_use]
pub fn thread_created_latest_ms(record: &CodexThreadRecord, has_created_at_ms: bool) -> i64 {
    if has_created_at_ms && let Some(ms) = record.created_at_ms {
        return ms;
    }
    record.created_at.saturating_mul(1000).saturating_add(999)
}

/// Trait abstracting read-only queries against Codex's `threads` index.
///
/// Designed so Layer 2/3 can run deterministically against [`MemoryCodexThreadStore`]
/// without a native SQLite C dependency, while supporting any future SQLite adapter.
pub trait CodexThreadStore: Send + Sync {
    /// Returns the schema capabilities of the `threads` table.
    fn schema(&self) -> CodexStoreSchema;

    /// Verifies that the store remained consistent across the queries just issued.
    fn settled(&self) -> Result<()>;

    /// Looks up a single thread by exact `id`.
    fn thread_by_id(&self, id: &str) -> Result<Option<CodexThreadRecord>>;

    /// Lists unarchived interactive threads in `cwd`, ordered by `updated_at DESC`, up to `limit`.
    fn list_interactive_in_cwd(&self, cwd: &str, limit: usize) -> Result<Vec<CodexThreadRecord>>;

    /// Lists unarchived interactive threads in `cwd` with `created_at >= since_secs`,
    /// excluding `except_id` if provided.
    fn list_newer_interactive_in_cwd(
        &self,
        cwd: &str,
        since_secs: i64,
        except_id: Option<&str>,
    ) -> Result<Vec<CodexThreadRecord>>;

    /// Returns `true` if any unarchived interactive thread in any of `cwds` has
    /// `max(created_at, updated_at) >= since_secs` (and non-empty `first_user_message`
    /// when that column exists).
    fn has_begun_interactive_since(&self, cwds: &[String], since_secs: i64) -> Result<bool>;

    /// Finds unarchived threads whose `id` starts with `prefix` (`id >= prefix AND id < prefix + "g"`),
    /// up to `limit` rows.
    fn find_unarchived_by_id_prefix(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<CodexThreadRecord>>;

    /// Returns `true` if any thread's `cwd`, `name`, or `title` (for columns present in schema)
    /// renders via [`as_codex_title`] (in normal or GNU Screen mode, whitespace stripped, lowercased)
    /// to contain `id`.
    fn any_thread_text_shows_id(&self, id: &str) -> Result<bool>;

    /// Lists threads whose lowercased `id` is in `ids`.
    fn list_by_ids_case_insensitive(&self, ids: &[String]) -> Result<Vec<CodexThreadRecord>>;
}

impl<T: CodexThreadStore + ?Sized> CodexThreadStore for std::sync::Arc<T> {
    fn schema(&self) -> CodexStoreSchema {
        (**self).schema()
    }
    fn settled(&self) -> Result<()> {
        (**self).settled()
    }
    fn thread_by_id(&self, id: &str) -> Result<Option<CodexThreadRecord>> {
        (**self).thread_by_id(id)
    }
    fn list_interactive_in_cwd(&self, cwd: &str, limit: usize) -> Result<Vec<CodexThreadRecord>> {
        (**self).list_interactive_in_cwd(cwd, limit)
    }
    fn list_newer_interactive_in_cwd(
        &self,
        cwd: &str,
        since_secs: i64,
        except_id: Option<&str>,
    ) -> Result<Vec<CodexThreadRecord>> {
        (**self).list_newer_interactive_in_cwd(cwd, since_secs, except_id)
    }
    fn has_begun_interactive_since(&self, cwds: &[String], since_secs: i64) -> Result<bool> {
        (**self).has_begun_interactive_since(cwds, since_secs)
    }
    fn find_unarchived_by_id_prefix(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<CodexThreadRecord>> {
        (**self).find_unarchived_by_id_prefix(prefix, limit)
    }
    fn any_thread_text_shows_id(&self, id: &str) -> Result<bool> {
        (**self).any_thread_text_shows_id(id)
    }
    fn list_by_ids_case_insensitive(&self, ids: &[String]) -> Result<Vec<CodexThreadRecord>> {
        (**self).list_by_ids_case_insensitive(ids)
    }
}

/// Deterministic in-memory implementation of [`CodexThreadStore`].
#[derive(Debug)]
pub struct MemoryCodexThreadStore {
    threads: IndexMap<String, CodexThreadRecord>,
    schema: CodexStoreSchema,
    guard: Option<StoreSnapshotGuard>,
    changed: AtomicBool,
}

impl Default for MemoryCodexThreadStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for MemoryCodexThreadStore {
    fn clone(&self) -> Self {
        Self {
            threads: self.threads.clone(),
            schema: self.schema,
            guard: self.guard.clone(),
            changed: AtomicBool::new(self.changed.load(Ordering::SeqCst)),
        }
    }
}

impl MemoryCodexThreadStore {
    /// Creates an empty in-memory thread store with default modern schema.
    #[must_use]
    pub fn new() -> Self {
        Self {
            threads: IndexMap::new(),
            schema: CodexStoreSchema::default(),
            guard: None,
            changed: AtomicBool::new(false),
        }
    }

    /// Creates an in-memory store with a custom [`CodexStoreSchema`].
    #[must_use]
    pub fn with_schema(schema: CodexStoreSchema) -> Self {
        Self {
            threads: IndexMap::new(),
            schema,
            guard: None,
            changed: AtomicBool::new(false),
        }
    }

    /// Attaches a filesystem [`StoreSnapshotGuard`] so [`CodexThreadStore::settled`] also
    /// verifies the on-disk `state_5.sqlite` snapshot.
    #[must_use]
    pub fn with_snapshot_guard(mut self, guard: StoreSnapshotGuard) -> Self {
        self.guard = Some(guard);
        self
    }

    /// Updates the simulated schema columns.
    pub fn set_schema(&mut self, schema: CodexStoreSchema) {
        self.schema = schema;
    }

    /// Inserts or replaces a thread record keyed by `record.id`.
    pub fn insert(&mut self, record: CodexThreadRecord) {
        self.threads.insert(record.id.clone(), record);
    }

    /// Removes a thread record by `id`.
    pub fn remove(&mut self, id: &str) -> Option<CodexThreadRecord> {
        self.threads.shift_remove(id)
    }

    /// Clears all thread records.
    pub fn clear(&mut self) {
        self.threads.clear();
    }

    /// Marks the store as changed so the next [`CodexThreadStore::settled`] call fails with
    /// [`CodexSessionStoreError::StoreChanged`].
    pub fn mark_changed(&self, changed: bool) {
        self.changed.store(changed, Ordering::SeqCst);
    }

    /// Returns all stored thread records in insertion order.
    #[must_use]
    pub fn all_threads(&self) -> Vec<&CodexThreadRecord> {
        self.threads.values().collect()
    }
}

fn cwd_param_set(cwds: &[String]) -> HashSet<String> {
    let mut set = HashSet::new();
    for cwd in cwds {
        let cond = stored_cwd_condition(cwd);
        for param in cond.params {
            set.insert(param);
        }
    }
    set
}

/// Returns `true` if `text` formatted via [`as_codex_title`] (normal or GNU Screen mode,
/// spaces removed, lowercased) contains `id`.
#[must_use]
pub fn title_text_shows_id(text: &str, id: &str) -> bool {
    [false, true].into_iter().any(|screen| {
        as_codex_title(text, screen)
            .replace(' ', "")
            .to_lowercase()
            .contains(id)
    })
}

impl CodexThreadStore for MemoryCodexThreadStore {
    fn schema(&self) -> CodexStoreSchema {
        self.schema
    }

    fn settled(&self) -> Result<()> {
        if self.changed.load(Ordering::SeqCst) {
            return Err(CodexSessionStoreError::StoreChanged(
                "Codex's store changed while it was read".to_string(),
            ));
        }
        if let Some(ref guard) = self.guard {
            guard.settled()?;
        }
        Ok(())
    }

    fn thread_by_id(&self, id: &str) -> Result<Option<CodexThreadRecord>> {
        Ok(self.threads.get(id).cloned())
    }

    fn list_interactive_in_cwd(&self, cwd: &str, limit: usize) -> Result<Vec<CodexThreadRecord>> {
        let allowed = cwd_param_set(&[cwd.to_string()]);
        let mut rows: Vec<CodexThreadRecord> = self
            .threads
            .values()
            .filter(|row| {
                allowed.contains(&row.cwd)
                    && !row.archived
                    && row.agent_role.is_none()
                    && is_interactive_source(row.source.as_deref(), self.schema.has_source)
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        rows.truncate(limit);
        Ok(rows)
    }

    fn list_newer_interactive_in_cwd(
        &self,
        cwd: &str,
        since_secs: i64,
        except_id: Option<&str>,
    ) -> Result<Vec<CodexThreadRecord>> {
        let allowed = cwd_param_set(&[cwd.to_string()]);
        let rows = self
            .threads
            .values()
            .filter(|row| {
                allowed.contains(&row.cwd)
                    && !row.archived
                    && row.agent_role.is_none()
                    && is_interactive_source(row.source.as_deref(), self.schema.has_source)
                    && row.created_at >= since_secs
                    && except_id.is_none_or(|ex| row.id != ex)
            })
            .cloned()
            .collect();
        Ok(rows)
    }

    fn has_begun_interactive_since(&self, cwds: &[String], since_secs: i64) -> Result<bool> {
        if cwds.is_empty() {
            return Ok(false);
        }
        let mut expanded = Vec::new();
        for cwd in cwds {
            if cwd.is_empty() {
                continue;
            }
            expanded.push(cwd.clone());
            if let Ok(real) = fs::canonicalize(cwd)
                && let Some(s) = real.to_str()
            {
                expanded.push(s.to_string());
            }
        }
        if expanded.is_empty() {
            return Ok(false);
        }
        let allowed = cwd_param_set(&expanded);
        let found = self.threads.values().any(|row| {
            let has_msg = !self.schema.has_first_user_message
                || row
                    .first_user_message
                    .as_deref()
                    .is_some_and(|m| !m.is_empty());
            allowed.contains(&row.cwd)
                && !row.archived
                && row.agent_role.is_none()
                && is_interactive_source(row.source.as_deref(), self.schema.has_source)
                && has_msg
                && row.created_at.max(row.updated_at) >= since_secs
        });
        Ok(found)
    }

    fn find_unarchived_by_id_prefix(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<CodexThreadRecord>> {
        let upper = format!("{prefix}g");
        let rows = self
            .threads
            .values()
            .filter(|row| {
                !row.archived && row.id.as_str() >= prefix && row.id.as_str() < upper.as_str()
            })
            .take(limit)
            .cloned()
            .collect();
        Ok(rows)
    }

    fn any_thread_text_shows_id(&self, id: &str) -> Result<bool> {
        let found = self.threads.values().any(|row| {
            if title_text_shows_id(&row.cwd, id) {
                return true;
            }
            if self.schema.has_name
                && row
                    .name
                    .as_deref()
                    .is_some_and(|n| title_text_shows_id(n, id))
            {
                return true;
            }
            if self.schema.has_title
                && row
                    .title
                    .as_deref()
                    .is_some_and(|t| title_text_shows_id(t, id))
            {
                return true;
            }
            false
        });
        Ok(found)
    }

    fn list_by_ids_case_insensitive(&self, ids: &[String]) -> Result<Vec<CodexThreadRecord>> {
        let wanted: HashSet<String> = ids.iter().map(|id| id.to_lowercase()).collect();
        let rows = self
            .threads
            .values()
            .filter(|row| wanted.contains(&row.id.to_lowercase()))
            .cloned()
            .collect();
        Ok(rows)
    }
}

/// Resolves the rollout path reported by herdr's `agent_session` (either direct path or UUID
/// looked up in the thread store), mirroring `reportedRollout` in `ovis/server/codex.ts`.
pub fn reported_rollout(
    store: &dyn CodexThreadStore,
    session: Option<&AgentSessionInfo>,
    home: &Path,
) -> Result<Option<PathBuf>> {
    let Some(session) = session else {
        return Ok(None);
    };
    if session.value.is_empty() {
        return Ok(None);
    }
    if session.kind == "path" {
        return Ok(codex_rollout_path(Path::new(&session.value), home)?);
    }
    if !is_uuid(&session.value) {
        return Ok(None);
    }
    let row = store.thread_by_id(&session.value)?;
    store.settled()?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(codex_rollout_path(Path::new(&row.rollout_path), home)?)
}

/// Resolves the rollout candidate named by a pane's terminal title (`titledCandidate` in
/// `ovis/server/codex.ts`).
///
/// Returns `Ok(None)` when the title has no unambiguous thread-id item, no Codex processes
/// are running, any pane cwd or stored thread text could have rendered the same id as a name,
/// or zero / multiple unarchived threads match the id prefix.
pub fn titled_candidate(
    store: &dyn CodexThreadStore,
    title: Option<&str>,
    pane_cwds: &[Option<&str>],
    has_codex_processes: bool,
    home: &Path,
) -> Result<Option<PathBuf>> {
    let Some(id) = titled_thread(title) else {
        return Ok(None);
    };
    if !has_codex_processes || is_js_blank(&id) {
        return Ok(None);
    }
    if pane_cwds
        .iter()
        .flatten()
        .any(|cwd| title_text_shows_id(cwd, &id))
    {
        return Ok(None);
    }
    if store.any_thread_text_shows_id(&id)? {
        return Ok(None);
    }
    let rows = store.find_unarchived_by_id_prefix(&id, 2)?;
    store.settled()?;
    if rows.len() != 1 {
        return Ok(None);
    }
    Ok(codex_rollout_path(Path::new(&rows[0].rollout_path), home)?)
}
