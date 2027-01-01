//! Real filesystem/SQLite-backed [`CodexThreadStore`] implementation for `codinghub-ovisd`.
//!
//! Reads Codex's on-disk `$CODEX_HOME/state_5.sqlite` (read-only `mode=ro`, guarded by
//! [`StoreSnapshotGuard`]) with fallback to `$CODEX_HOME/sessions/**/*.jsonl` `session_meta`
//! headers so `ovis-session-core` never relies on an empty in-memory test store in production.

use ovis_codex_session_store::{
    CodexStoreSchema, CodexThreadRecord, CodexThreadStore, MemoryCodexThreadStore,
    Result as StoreResult, StoreSnapshotGuard,
};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

struct CachedSnapshot {
    guard: Option<StoreSnapshotGuard>,
    store: MemoryCodexThreadStore,
    loaded_from_sqlite: bool,
}

/// Live on-disk [`CodexThreadStore`] backed by `$CODEX_HOME/state_5.sqlite` (read-only)
/// and `$CODEX_HOME/sessions/**/*.jsonl`.
pub struct FsCodexThreadStore {
    codex_home: PathBuf,
    cache: Mutex<Option<CachedSnapshot>>,
}

impl FsCodexThreadStore {
    #[must_use]
    pub fn new(codex_home: PathBuf) -> Self {
        Self {
            codex_home,
            cache: Mutex::new(None),
        }
    }

    /// Resolves `$CODEX_HOME` (or `$HOME/.codex`) via ported `ovis_codex_rollout_parser::paths::default_codex_home_with`.
    #[must_use]
    pub fn from_env() -> Self {
        let env_codex = std::env::var("CODEX_HOME").ok();
        let home = std::env::var("HOME").ok().map(PathBuf::from);
        let dir = ovis_codex_rollout_parser::paths::default_codex_home_with(
            env_codex.as_deref(),
            home.as_deref(),
        );
        Self::new(dir)
    }

    fn db_path(&self) -> PathBuf {
        self.codex_home.join("state_5.sqlite")
    }

    fn load_fresh(&self) -> CachedSnapshot {
        let db = self.db_path();
        if db.is_file() {
            let guard = StoreSnapshotGuard::open(&db).ok();
            if let Some((schema, records)) = read_threads_from_sqlite(&db) {
                let mut store = MemoryCodexThreadStore::with_schema(schema);
                for rec in records {
                    store.insert(rec);
                }
                return CachedSnapshot {
                    guard,
                    store,
                    loaded_from_sqlite: true,
                };
            }
        }

        // Fallback: scan `$CODEX_HOME/sessions/**/*.jsonl` first-line `session_meta` headers.
        let mut store = MemoryCodexThreadStore::new();
        let sessions_dir = self.codex_home.join("sessions");
        if sessions_dir.is_dir() {
            for rec in scan_session_rollouts(&sessions_dir) {
                store.insert(rec);
            }
        }
        CachedSnapshot {
            guard: None,
            store,
            loaded_from_sqlite: false,
        }
    }

    /// Whether the current snapshot was loaded from `state_5.sqlite` (not the sessions fallback).
    #[must_use]
    pub fn loaded_from_sqlite(&self) -> bool {
        self.with_current(|s| Ok(s.loaded_from_sqlite)).unwrap_or(false)
    }

    fn with_current<T>(&self, f: impl FnOnce(&CachedSnapshot) -> StoreResult<T>) -> StoreResult<T> {
        let mut slot = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let needs_reload = match slot.as_ref() {
            None => true,
            Some(snap) => {
                if snap.loaded_from_sqlite {
                    snap.guard
                        .as_ref()
                        .map(|g| !g.store_unchanged())
                        .unwrap_or(true)
                } else {
                    // Always re-check if state_5.sqlite appeared or sessions changed.
                    self.db_path().is_file()
                }
            }
        };
        if needs_reload {
            *slot = Some(self.load_fresh());
        }
        if let Some(snap) = slot.as_ref() {
            f(snap)
        } else {
            let empty = CachedSnapshot {
                guard: None,
                store: MemoryCodexThreadStore::new(),
                loaded_from_sqlite: false,
            };
            f(&empty)
        }
    }
}

impl CodexThreadStore for FsCodexThreadStore {
    fn schema(&self) -> CodexStoreSchema {
        self.with_current(|s| Ok(s.store.schema()))
            .unwrap_or_default()
    }

    fn settled(&self) -> StoreResult<()> {
        self.with_current(|s| {
            if let Some(g) = &s.guard {
                g.settled()?;
            }
            Ok(())
        })
    }

    fn thread_by_id(&self, id: &str) -> StoreResult<Option<CodexThreadRecord>> {
        self.with_current(|s| s.store.thread_by_id(id))
    }

    fn list_interactive_in_cwd(
        &self,
        cwd: &str,
        limit: usize,
    ) -> StoreResult<Vec<CodexThreadRecord>> {
        self.with_current(|s| s.store.list_interactive_in_cwd(cwd, limit))
    }

    fn list_newer_interactive_in_cwd(
        &self,
        cwd: &str,
        since_secs: i64,
        except_id: Option<&str>,
    ) -> StoreResult<Vec<CodexThreadRecord>> {
        self.with_current(|s| s.store.list_newer_interactive_in_cwd(cwd, since_secs, except_id))
    }

    fn has_begun_interactive_since(&self, cwds: &[String], since_secs: i64) -> StoreResult<bool> {
        self.with_current(|s| s.store.has_begun_interactive_since(cwds, since_secs))
    }

    fn find_unarchived_by_id_prefix(
        &self,
        prefix: &str,
        limit: usize,
    ) -> StoreResult<Vec<CodexThreadRecord>> {
        self.with_current(|s| s.store.find_unarchived_by_id_prefix(prefix, limit))
    }

    fn any_thread_text_shows_id(&self, id: &str) -> StoreResult<bool> {
        self.with_current(|s| s.store.any_thread_text_shows_id(id))
    }

    fn list_by_ids_case_insensitive(&self, ids: &[String]) -> StoreResult<Vec<CodexThreadRecord>> {
        self.with_current(|s| s.store.list_by_ids_case_insensitive(ids))
    }
}

fn read_threads_from_sqlite(db: &Path) -> Option<(CodexStoreSchema, Vec<CodexThreadRecord>)> {
    let out = Command::new("python3")
        .arg("-c")
        .arg(
            "import json, sqlite3, sys
con = sqlite3.connect(f'file:{sys.argv[1]}?mode=ro', uri=True)
cols = {r[1] for r in con.execute(\"PRAGMA table_info('threads')\").fetchall()}
if not cols:
    sys.exit(1)
schema = {
    'has_source': 'source' in cols,
    'has_first_user_message': 'first_user_message' in cols,
    'has_created_at_ms': 'created_at_ms' in cols,
    'has_name': 'name' in cols,
    'has_title': 'title' in cols,
}
sel = ['id', 'rollout_path', 'cwd',
       'archived' if 'archived' in cols else '0',
       'agent_role' if 'agent_role' in cols else 'NULL',
       'created_at' if 'created_at' in cols else '0',
       'created_at_ms' if 'created_at_ms' in cols else 'NULL',
       'updated_at' if 'updated_at' in cols else '0',
       'source' if 'source' in cols else 'NULL',
       'first_user_message' if 'first_user_message' in cols else 'NULL',
       'name' if 'name' in cols else 'NULL',
       'title' if 'title' in cols else 'NULL']
rows = con.execute('SELECT ' + ', '.join(sel) + ' FROM threads').fetchall()
records = []
for r in rows:
    records.append({
        'id': r[0] or '',
        'rollout_path': r[1] or '',
        'cwd': r[2] or '',
        'archived': bool(r[3]),
        'agent_role': r[4],
        'created_at': int(r[5] or 0),
        'created_at_ms': int(r[6]) if r[6] is not None else None,
        'updated_at': int(r[7] or 0),
        'source': r[8],
        'first_user_message': r[9],
        'name': r[10],
        'title': r[11],
    })
print(json.dumps({'schema': schema, 'records': records}))
",
        )
        .arg(db)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: Value = serde_json::from_slice(&out.stdout).ok()?;
    let schema: CodexStoreSchema = serde_json::from_value(val.get("schema")?.clone()).ok()?;
    let records: Vec<CodexThreadRecord> =
        serde_json::from_value(val.get("records")?.clone()).ok()?;
    Some((schema, records))
}

fn scan_session_rollouts(root: &Path) -> Vec<CodexThreadRecord> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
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
            if let Some(rec) = parse_rollout_header(&path) {
                out.push(rec);
            }
        }
    }
    out
}

fn parse_rollout_header(path: &Path) -> Option<CodexThreadRecord> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut first_line = String::new();
    reader.read_line(&mut first_line).ok()?;
    let val: Value = serde_json::from_str(first_line.trim()).ok()?;
    if val.get("type").and_then(Value::as_str) != Some("session_meta") {
        return None;
    }
    let payload = val.get("payload")?;
    let id = payload.get("id").and_then(Value::as_str)?.to_string();
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let source = payload
        .get("source")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let mtime = fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Some(CodexThreadRecord {
        id,
        rollout_path: path.to_string_lossy().into_owned(),
        cwd,
        archived: false,
        agent_role: None,
        created_at: mtime,
        created_at_ms: Some(mtime.saturating_mul(1000)),
        updated_at: mtime,
        source,
        first_user_message: None,
        name: None,
        title: None,
    })
}
