//! Injectable SQLite-compatible store abstraction for OpenCode v2 and v1 stores.
//!
//! Zero C dependencies, zero disk SQLite driver requirements, and 100% injectable
//! for deterministic unit and differential testing.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

/// How OpenCode row byte sizes are measured (`octet_length(data)` vs `length(CAST(data AS BLOB))`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OpencodeRowSize {
    /// `octet_length(data)` (SQLite 3.43+).
    #[serde(rename = "octet_length(data)")]
    Octets,
    /// `length(CAST(data AS BLOB))` fallback for older SQLite builds.
    #[serde(rename = "length(CAST(data AS BLOB))")]
    Bytes,
}

impl OpencodeRowSize {
    /// Returns the exact SQL expression string from Ovis `OPENCODE_ROW_SIZE`.
    #[must_use]
    pub const fn as_sql(self) -> &'static str {
        match self {
            Self::Octets => "octet_length(data)",
            Self::Bytes => "length(CAST(data AS BLOB))",
        }
    }
}

/// Detected schema flavor of an OpenCode store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreFlavor {
    /// OpenCode 2.x (`session_v2` / `session_message`, optional `session_part`).
    V2,
    /// OpenCode 1.x (`session` / `message` / `part`).
    V1,
    /// Missing or unrecognized schema.
    Unknown,
}

/// Low-level error returned by an [`OpenCodeStore`] implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// Store file is missing or cannot be opened.
    Missing(String),
    /// Store is not a valid database or lacks required tables/columns.
    Unusable(String),
    /// Store is busy or locked (`SQLITE_BUSY*` / `SQLITE_LOCKED*`).
    Busy(String),
    /// Unexpected query or backend error.
    Other(String),
}

/// Metadata for a single `session_message` row (or adapted v1 message row).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowMeta {
    pub id: String,
    pub seq: i64,
    #[serde(rename = "type")]
    pub row_type: String,
    pub updated: i64,
    pub size: usize,
    #[serde(rename = "partsUpdated", skip_serializing_if = "Option::is_none")]
    pub parts_updated: Option<String>,
    #[serde(rename = "partsMaxUpdated", skip_serializing_if = "Option::is_none")]
    pub parts_max_updated: Option<i64>,
}

/// Aggregate stats for `session_message` rows in a v2 session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMessageStats {
    pub count: i64,
    pub last: Option<i64>,
    pub updated: Option<i64>,
}

/// Aggregate stats for `session_part` rows of a v2 session (overflow-safe).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartAggregateStats {
    pub count: i64,
    pub max_updated: Option<i64>,
    pub mod_updated: Option<i64>,
    pub size: usize,
}

/// Minimal row info used for metadata scanning (`assistant`, `model-switched`, `compaction`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataRowHeader {
    pub id: String,
    pub row_type: String,
    pub updated: i64,
}

/// Full v2 `session_message` row (`id`, `seq`, `type`, `data`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMessageRow {
    pub id: String,
    pub seq: i64,
    pub row_type: String,
    pub data: String,
}

/// Stored binary blob row from `blob` joined with `blob_ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredBlob {
    pub mime: Option<String>,
    pub data: Vec<u8>,
}

/// Minimal session header (`id`, `title`, `parent_id`, `version`, `revert`, `directory`, `time_created`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHeader {
    pub id: String,
    pub parent_id: Option<String>,
    pub directory: String,
    pub title: Option<String>,
    pub version: String,
    pub revert: Option<String>,
    pub time_created: i64,
}

/// V1 session aggregate stats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V1SessionStats {
    pub count: i64,
    pub updated: Option<i64>,
    pub parts: i64,
    pub part_updated: Option<i64>,
}

/// V1 raw `message` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V1MessageRow {
    pub id: String,
    pub time_created: i64,
    pub time_updated: i64,
    pub data: String,
}

/// V1 raw `part` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V1PartRow {
    pub id: String,
    pub message_id: String,
    pub time_created: i64,
    pub time_updated: i64,
    pub data: String,
}

/// Read-only abstraction over an OpenCode SQLite database (v2 and/or v1).
pub trait OpenCodeStore {
    /// Detects the schema flavor (`v2`, `v1`, or `unknown`).
    fn flavor(&self) -> Result<StoreFlavor, StoreError>;

    /// Whether the given table exists in the store.
    fn has_table(&self, name: &str) -> Result<bool, StoreError>;

    /// Whether the store supports `octet_length` (defaults to `Octets`).
    fn supported_row_size(&self) -> OpencodeRowSize {
        OpencodeRowSize::Octets
    }

    // ---- v2 queries ----

    /// `SELECT revert FROM session_v2 WHERE id = ?` (returns `Ok(None)` if session not found).
    fn v2_session_revert(&self, session_id: &str) -> Result<Option<Option<String>>, StoreError>;

    /// `SELECT version FROM session_v2 WHERE id = ?` (or `session` for v1).
    fn session_version(
        &self,
        flavor: StoreFlavor,
        session_id: &str,
    ) -> Result<Option<String>, StoreError>;

    /// `SELECT count(*), max(seq), max(time_updated) FROM session_message WHERE session_id = ?`.
    fn v2_message_stats(&self, session_id: &str) -> Result<SessionMessageStats, StoreError>;

    /// `SELECT seq FROM session_message WHERE session_id = ? AND id = ?`.
    fn v2_message_seq(&self, session_id: &str, message_id: &str)
    -> Result<Option<i64>, StoreError>;

    /// `SELECT seq FROM session_message WHERE session_id = ? AND seq = ?`.
    fn v2_has_seq(&self, session_id: &str, seq: i64) -> Result<bool, StoreError>;

    /// `SELECT seq FROM event_sequence WHERE aggregate_id = ?`.
    fn v2_event_sequence(&self, session_id: &str) -> Result<Option<i64>, StoreError>;

    /// Aggregate `session_part` stats for a whole session.
    fn v2_session_part_stats(
        &self,
        session_id: &str,
        measure: OpencodeRowSize,
    ) -> Result<PartAggregateStats, StoreError>;

    /// Aggregate `session_part` stats for a single message.
    fn v2_message_part_stats(
        &self,
        session_id: &str,
        message_id: &str,
        measure: OpencodeRowSize,
    ) -> Result<PartAggregateStats, StoreError>;

    /// `SELECT id, seq, type, time_updated, <size> FROM session_message WHERE session_id = ? AND seq >= ? AND seq < ? ORDER BY seq [DESC]`.
    fn v2_page_meta(
        &self,
        session_id: &str,
        from_seq: i64,
        to_seq: i64,
        descending: bool,
        measure: OpencodeRowSize,
    ) -> Result<Vec<RowMeta>, StoreError>;

    /// `SELECT id, type, data FROM session_message WHERE session_id = ? AND seq >= ? AND seq < ? ORDER BY seq`.
    fn v2_page_rows(
        &self,
        session_id: &str,
        from_seq: i64,
        to_seq: i64,
    ) -> Result<Vec<SessionMessageRow>, StoreError>;

    /// `SELECT seq, type, data FROM session_message WHERE id = ? AND session_id = ?`.
    fn v2_message_row(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<SessionMessageRow>, StoreError>;

    /// `SELECT data FROM session_message WHERE id = ? AND session_id = ?`.
    fn v2_message_data(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<String>, StoreError>;

    /// `SELECT <size> FROM session_message WHERE id = ? AND session_id = ?`.
    fn v2_message_size(
        &self,
        session_id: &str,
        message_id: &str,
        measure: OpencodeRowSize,
    ) -> Result<Option<usize>, StoreError>;

    /// `SELECT id, type, time_updated FROM session_message WHERE session_id = ? AND type IN ('assistant', 'model-switched', 'compaction') AND seq < ? ORDER BY seq DESC`.
    fn v2_metadata_rows(
        &self,
        session_id: &str,
        end_seq: i64,
    ) -> Result<Vec<MetadataRowHeader>, StoreError>;

    /// `SELECT data FROM session_part WHERE session_id = ? AND message_id = ? ORDER BY ordinal`.
    fn v2_message_parts(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Vec<String>, StoreError>;

    /// `SELECT 1 FROM blob_ref WHERE session_id = ? AND message_id = ? AND hash = ?`.
    fn v2_has_blob_ref(
        &self,
        session_id: &str,
        message_id: &str,
        hash: &str,
    ) -> Result<bool, StoreError>;

    /// `SELECT b.mime, b.data FROM blob_ref r JOIN blob b ON b.hash = r.hash WHERE ...`.
    fn v2_get_blob(
        &self,
        session_id: &str,
        message_id: &str,
        hash: &str,
    ) -> Result<Option<StoredBlob>, StoreError>;

    /// `SELECT 1 FROM session_v2 WHERE directory IN (...) AND time_created >= ? LIMIT 1`.
    fn v2_has_session_since(
        &self,
        directories: &[String],
        min_time_created: i64,
    ) -> Result<bool, StoreError>;

    // ---- Shared v1/v2 session listing queries ----

    /// `SELECT id, title FROM <table(flavor)> WHERE substr(title, 1, length(?)) = ?`.
    fn sessions_with_title_prefix(
        &self,
        flavor: StoreFlavor,
        prefix: &str,
    ) -> Result<Vec<(String, Option<String>)>, StoreError>;

    /// `SELECT id, title FROM <table(flavor)> WHERE parent_id IS NULL AND id IN (...)`.
    fn root_sessions_by_ids(
        &self,
        flavor: StoreFlavor,
        ids: &[String],
    ) -> Result<Vec<(String, Option<String>)>, StoreError>;

    // ---- v1 queries ----

    /// `SELECT revert FROM session WHERE id = ?` (`Ok(None)` if session not found).
    fn v1_session_revert(&self, session_id: &str) -> Result<Option<Option<String>>, StoreError>;

    /// Aggregate stats for a v1 session.
    fn v1_session_stats(&self, session_id: &str) -> Result<V1SessionStats, StoreError>;

    /// `SELECT time_created FROM message WHERE id = ? AND session_id = ?`.
    fn v1_message_time_created(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<i64>, StoreError>;

    /// Count of v1 messages strictly before `(time_created, id)`.
    fn v1_count_messages_before(
        &self,
        session_id: &str,
        time_created: i64,
        message_id: &str,
    ) -> Result<i64, StoreError>;

    /// Total UTF-8 bytes of all `message.data` and `part.data` for a v1 session.
    fn v1_session_bytes(&self, session_id: &str) -> Result<usize, StoreError>;

    /// Load all v1 messages for a session ordered by `(time_created, id)`.
    fn v1_messages(&self, session_id: &str) -> Result<Vec<V1MessageRow>, StoreError>;

    /// Load all v1 parts for a session ordered by `(time_created, id)`.
    fn v1_parts(&self, session_id: &str) -> Result<Vec<V1PartRow>, StoreError>;

    /// Load a single v1 message row (`id`, `time_created`, `time_updated`, `data`).
    fn v1_message_row(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<V1MessageRow>, StoreError>;

    /// Load all v1 parts for a single message ordered by `(time_created, id)`.
    fn v1_message_parts(&self, message_id: &str) -> Result<Vec<String>, StoreError>;
}

/// Factory/provider for opening an [`OpenCodeStore`] by path and busy timeout.
pub trait OpenCodeStoreProvider {
    /// Opens a store at `path` with the given `busy_ms` timeout.
    fn open(&self, path: &str, busy_ms: u64) -> Result<Box<dyn OpenCodeStore + '_>, StoreError>;

    /// Checks whether a store exists at `path` (used by `opencode_fresh_session`).
    fn exists(&self, path: &str) -> bool;
}

// ---------------------------------------------------------------------------
// In-memory OpenCodeStore implementation (for tests, diff-driver & offline use)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct MemV2Message {
    id: String,
    session_id: String,
    row_type: String,
    seq: i64,
    time_updated: i64,
    data: String,
}

#[derive(Debug, Clone)]
struct MemV2Part {
    message_id: String,
    session_id: String,
    ordinal: i64,
    time_updated: i64,
    data: String,
}

#[derive(Debug, Clone)]
struct MemBlob {
    mime: Option<String>,
    data: Vec<u8>,
}

/// In-memory database state replicating OpenCode 1.x and 2.x SQLite tables.
#[derive(Debug, Clone)]
pub struct MemoryStoreState {
    pub flavor: StoreFlavor,
    pub has_session_part: bool,
    pub has_event_sequence: bool,
    pub has_blobs: bool,
    pub locked: bool,
    pub corrupt: bool,
    pub row_size_support: OpencodeRowSize,
    pub v2_sessions: HashMap<String, SessionHeader>,
    v2_messages: Vec<MemV2Message>,
    v2_parts: Vec<MemV2Part>,
    pub v2_event_sequences: HashMap<String, i64>,
    blobs: HashMap<String, MemBlob>,
    blob_refs: HashMap<(String, String, String), i64>,
    pub v1_sessions: HashMap<String, SessionHeader>,
    v1_messages: HashMap<String, Vec<V1MessageRow>>,
    v1_parts: HashMap<String, Vec<V1PartRow>>,
}

impl Default for MemoryStoreState {
    fn default() -> Self {
        Self::new_v2()
    }
}

impl MemoryStoreState {
    /// Creates an empty OpenCode v2 store (without `session_part` / `event_sequence` / `blob`).
    #[must_use]
    pub fn new_v2() -> Self {
        Self {
            flavor: StoreFlavor::V2,
            has_session_part: false,
            has_event_sequence: false,
            has_blobs: false,
            locked: false,
            corrupt: false,
            row_size_support: OpencodeRowSize::Octets,
            v2_sessions: HashMap::new(),
            v2_messages: Vec::new(),
            v2_parts: Vec::new(),
            v2_event_sequences: HashMap::new(),
            blobs: HashMap::new(),
            blob_refs: HashMap::new(),
            v1_sessions: HashMap::new(),
            v1_messages: HashMap::new(),
            v1_parts: HashMap::new(),
        }
    }

    /// Creates an empty OpenCode 2.4+ store with `session_part` enabled.
    #[must_use]
    pub fn new_v24() -> Self {
        let mut s = Self::new_v2();
        s.has_session_part = true;
        s
    }

    /// Creates an empty OpenCode 1.x store (`session` / `message` / `part`).
    #[must_use]
    pub fn new_v1() -> Self {
        let mut s = Self::new_v2();
        s.flavor = StoreFlavor::V1;
        s
    }

    /// Creates a store with unknown/incomplete tables.
    #[must_use]
    pub fn new_unknown() -> Self {
        let mut s = Self::new_v2();
        s.flavor = StoreFlavor::Unknown;
        s
    }

    /// Inserts or replaces a v2 session row.
    pub fn insert_v2_session(&mut self, header: SessionHeader) {
        self.v2_sessions.insert(header.id.clone(), header);
    }

    /// Updates `session_v2.revert` for `session_id`.
    pub fn set_v2_revert(&mut self, session_id: &str, revert: Option<String>) {
        if let Some(s) = self.v2_sessions.get_mut(session_id) {
            s.revert = revert;
        }
    }

    /// Inserts a v2 `session_message` row.
    pub fn insert_v2_message(
        &mut self,
        id: impl Into<String>,
        session_id: impl Into<String>,
        row_type: impl Into<String>,
        seq: i64,
        time_updated: i64,
        data: impl Into<String>,
    ) {
        let id = id.into();
        let session_id = session_id.into();
        self.v2_messages
            .retain(|m| !(m.id == id && m.session_id == session_id));
        self.v2_messages.push(MemV2Message {
            id,
            session_id,
            row_type: row_type.into(),
            seq,
            time_updated,
            data: data.into(),
        });
    }

    /// Updates a v2 `session_message`'s `data` and optionally `time_updated`.
    pub fn update_v2_message(
        &mut self,
        id: &str,
        data: impl Into<String>,
        new_updated: Option<i64>,
    ) {
        let data = data.into();
        if let Some(m) = self.v2_messages.iter_mut().find(|m| m.id == id) {
            m.data = data;
            if let Some(u) = new_updated {
                m.time_updated = u;
            }
        }
    }

    /// Deletes v2 `session_message` rows for `session_id` with `seq >= min_seq`.
    pub fn delete_v2_messages_from(&mut self, session_id: &str, min_seq: i64) {
        self.v2_messages
            .retain(|m| !(m.session_id == session_id && m.seq >= min_seq));
    }

    /// Inserts or replaces a v2 `session_part` row.
    pub fn upsert_v2_part(
        &mut self,
        message_id: impl Into<String>,
        session_id: impl Into<String>,
        ordinal: i64,
        time_updated: i64,
        data: impl Into<String>,
    ) {
        self.has_session_part = true;
        let message_id = message_id.into();
        let session_id = session_id.into();
        self.v2_parts
            .retain(|p| !(p.message_id == message_id && p.ordinal == ordinal));
        self.v2_parts.push(MemV2Part {
            message_id,
            session_id,
            ordinal,
            time_updated,
            data: data.into(),
        });
    }

    /// Sets `event_sequence.seq` for `session_id` and enables the `event_sequence` table.
    pub fn set_event_sequence(&mut self, session_id: impl Into<String>, seq: i64) {
        self.has_event_sequence = true;
        self.v2_event_sequences.insert(session_id.into(), seq);
    }

    /// Inserts a blob and enables the `blob`/`blob_ref` tables.
    pub fn insert_blob(&mut self, hash: impl Into<String>, mime: Option<String>, data: Vec<u8>) {
        self.has_blobs = true;
        self.blobs.insert(hash.into(), MemBlob { mime, data });
    }

    /// Inserts a `blob_ref` entry scoping `hash` to `(session_id, message_id)`.
    pub fn insert_blob_ref(
        &mut self,
        session_id: impl Into<String>,
        message_id: impl Into<String>,
        hash: impl Into<String>,
        seq: i64,
    ) {
        self.has_blobs = true;
        self.blob_refs
            .insert((session_id.into(), message_id.into(), hash.into()), seq);
    }

    /// Inserts or replaces a v1 session row.
    pub fn insert_v1_session(&mut self, header: SessionHeader) {
        self.v1_sessions.insert(header.id.clone(), header);
    }

    /// Updates `session.revert` for a v1 session.
    pub fn set_v1_revert(&mut self, session_id: &str, revert: Option<String>) {
        if let Some(s) = self.v1_sessions.get_mut(session_id) {
            s.revert = revert;
        }
    }

    /// Inserts a v1 `message` row.
    pub fn insert_v1_message(&mut self, session_id: impl Into<String>, row: V1MessageRow) {
        self.v1_messages
            .entry(session_id.into())
            .or_default()
            .push(row);
    }

    /// Inserts a v1 `part` row.
    pub fn insert_v1_part(&mut self, session_id: impl Into<String>, row: V1PartRow) {
        self.v1_parts
            .entry(session_id.into())
            .or_default()
            .push(row);
    }

    fn check_ready(&self) -> Result<(), StoreError> {
        if self.locked {
            return Err(StoreError::Busy("SQLITE_BUSY: database is locked".into()));
        }
        if self.corrupt {
            return Err(StoreError::Unusable("SQLITE_NOTADB".into()));
        }
        Ok(())
    }
}

/// Thread-safe handle to an in-memory OpenCode store.
#[derive(Debug, Clone, Default)]
pub struct MemoryOpenCodeStore {
    inner: Arc<RwLock<MemoryStoreState>>,
}

impl MemoryOpenCodeStore {
    /// Wraps a [`MemoryStoreState`].
    #[must_use]
    pub fn new(state: MemoryStoreState) -> Self {
        Self {
            inner: Arc::new(RwLock::new(state)),
        }
    }

    /// Mutates the underlying store state.
    pub fn with_mut<R>(&self, f: impl FnOnce(&mut MemoryStoreState) -> R) -> Option<R> {
        self.inner.write().ok().map(|mut guard| f(&mut guard))
    }

    /// Reads the underlying store state.
    pub fn with_ref<R>(&self, f: impl FnOnce(&MemoryStoreState) -> R) -> Option<R> {
        self.inner.read().ok().map(|guard| f(&guard))
    }
}

impl OpenCodeStore for MemoryOpenCodeStore {
    fn flavor(&self) -> Result<StoreFlavor, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        Ok(g.flavor)
    }

    fn has_table(&self, name: &str) -> Result<bool, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        Ok(match name {
            "session_v2" | "session_message" => g.flavor == StoreFlavor::V2,
            "session_part" => g.flavor == StoreFlavor::V2 && g.has_session_part,
            "event_sequence" => g.flavor == StoreFlavor::V2 && g.has_event_sequence,
            "blob" | "blob_ref" => g.flavor == StoreFlavor::V2 && g.has_blobs,
            "session" | "message" | "part" => g.flavor == StoreFlavor::V1,
            _ => false,
        })
    }

    fn supported_row_size(&self) -> OpencodeRowSize {
        self.inner
            .read()
            .map(|g| g.row_size_support)
            .unwrap_or(OpencodeRowSize::Octets)
    }

    fn v2_session_revert(&self, session_id: &str) -> Result<Option<Option<String>>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        if g.flavor != StoreFlavor::V2 {
            return Err(StoreError::Unusable("no such table: session_v2".into()));
        }
        Ok(g.v2_sessions.get(session_id).map(|s| s.revert.clone()))
    }

    fn session_version(
        &self,
        flavor: StoreFlavor,
        session_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let map = match flavor {
            StoreFlavor::V2 => &g.v2_sessions,
            StoreFlavor::V1 => &g.v1_sessions,
            StoreFlavor::Unknown => return Ok(None),
        };
        Ok(map
            .get(session_id)
            .map(|s| s.version.clone())
            .filter(|v| !v.is_empty()))
    }

    fn v2_message_stats(&self, session_id: &str) -> Result<SessionMessageStats, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let mut count = 0i64;
        let mut last: Option<i64> = None;
        let mut updated: Option<i64> = None;
        for m in g.v2_messages.iter().filter(|m| m.session_id == session_id) {
            count += 1;
            last = Some(last.map_or(m.seq, |cur| cur.max(m.seq)));
            updated = Some(updated.map_or(m.time_updated, |cur| cur.max(m.time_updated)));
        }
        Ok(SessionMessageStats {
            count,
            last,
            updated,
        })
    }

    fn v2_message_seq(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<i64>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        Ok(g.v2_messages
            .iter()
            .find(|m| m.session_id == session_id && m.id == message_id)
            .map(|m| m.seq))
    }

    fn v2_has_seq(&self, session_id: &str, seq: i64) -> Result<bool, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        Ok(g.v2_messages
            .iter()
            .any(|m| m.session_id == session_id && m.seq == seq))
    }

    fn v2_event_sequence(&self, session_id: &str) -> Result<Option<i64>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        if !g.has_event_sequence {
            return Ok(None);
        }
        Ok(g.v2_event_sequences.get(session_id).copied())
    }

    fn v2_session_part_stats(
        &self,
        session_id: &str,
        _measure: OpencodeRowSize,
    ) -> Result<PartAggregateStats, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let mut count = 0i64;
        let mut max_updated: Option<i64> = None;
        let mut mod_sum: Option<i64> = None;
        let mut size = 0usize;
        for p in g.v2_parts.iter().filter(|p| p.session_id == session_id) {
            count += 1;
            max_updated = Some(max_updated.map_or(p.time_updated, |c| c.max(p.time_updated)));
            let rem = p.time_updated % 1_000_000_000;
            mod_sum = Some(mod_sum.map_or(rem, |c| c.saturating_add(rem)));
            size = size.saturating_add(p.data.len());
        }
        Ok(PartAggregateStats {
            count,
            max_updated,
            mod_updated: mod_sum,
            size,
        })
    }

    fn v2_message_part_stats(
        &self,
        session_id: &str,
        message_id: &str,
        _measure: OpencodeRowSize,
    ) -> Result<PartAggregateStats, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let mut count = 0i64;
        let mut max_updated: Option<i64> = None;
        let mut mod_sum: Option<i64> = None;
        let mut size = 0usize;
        for p in g
            .v2_parts
            .iter()
            .filter(|p| p.session_id == session_id && p.message_id == message_id)
        {
            count += 1;
            max_updated = Some(max_updated.map_or(p.time_updated, |c| c.max(p.time_updated)));
            let rem = p.time_updated % 1_000_000_000;
            mod_sum = Some(mod_sum.map_or(rem, |c| c.saturating_add(rem)));
            size = size.saturating_add(p.data.len());
        }
        Ok(PartAggregateStats {
            count,
            max_updated,
            mod_updated: mod_sum,
            size,
        })
    }

    fn v2_page_meta(
        &self,
        session_id: &str,
        from_seq: i64,
        to_seq: i64,
        descending: bool,
        _measure: OpencodeRowSize,
    ) -> Result<Vec<RowMeta>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let mut rows: Vec<RowMeta> = g
            .v2_messages
            .iter()
            .filter(|m| m.session_id == session_id && m.seq >= from_seq && m.seq < to_seq)
            .map(|m| RowMeta {
                id: m.id.clone(),
                seq: m.seq,
                row_type: m.row_type.clone(),
                updated: m.time_updated,
                size: m.data.len(),
                parts_updated: None,
                parts_max_updated: None,
            })
            .collect();
        if descending {
            rows.sort_by(|a, b| b.seq.cmp(&a.seq));
        } else {
            rows.sort_by(|a, b| a.seq.cmp(&b.seq));
        }
        Ok(rows)
    }

    fn v2_page_rows(
        &self,
        session_id: &str,
        from_seq: i64,
        to_seq: i64,
    ) -> Result<Vec<SessionMessageRow>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let mut rows: Vec<SessionMessageRow> = g
            .v2_messages
            .iter()
            .filter(|m| m.session_id == session_id && m.seq >= from_seq && m.seq < to_seq)
            .map(|m| SessionMessageRow {
                id: m.id.clone(),
                seq: m.seq,
                row_type: m.row_type.clone(),
                data: m.data.clone(),
            })
            .collect();
        rows.sort_by(|a, b| a.seq.cmp(&b.seq));
        Ok(rows)
    }

    fn v2_message_row(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<SessionMessageRow>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        Ok(g.v2_messages
            .iter()
            .find(|m| m.session_id == session_id && m.id == message_id)
            .map(|m| SessionMessageRow {
                id: m.id.clone(),
                seq: m.seq,
                row_type: m.row_type.clone(),
                data: m.data.clone(),
            }))
    }

    fn v2_message_data(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        Ok(g.v2_messages
            .iter()
            .find(|m| m.session_id == session_id && m.id == message_id)
            .map(|m| m.data.clone()))
    }

    fn v2_message_size(
        &self,
        session_id: &str,
        message_id: &str,
        _measure: OpencodeRowSize,
    ) -> Result<Option<usize>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        Ok(g.v2_messages
            .iter()
            .find(|m| m.session_id == session_id && m.id == message_id)
            .map(|m| m.data.len()))
    }

    fn v2_metadata_rows(
        &self,
        session_id: &str,
        end_seq: i64,
    ) -> Result<Vec<MetadataRowHeader>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let mut rows: Vec<(i64, MetadataRowHeader)> = g
            .v2_messages
            .iter()
            .filter(|m| {
                m.session_id == session_id
                    && m.seq < end_seq
                    && matches!(
                        m.row_type.as_str(),
                        "assistant" | "model-switched" | "compaction"
                    )
            })
            .map(|m| {
                (
                    m.seq,
                    MetadataRowHeader {
                        id: m.id.clone(),
                        row_type: m.row_type.clone(),
                        updated: m.time_updated,
                    },
                )
            })
            .collect();
        rows.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(rows.into_iter().map(|(_, r)| r).collect())
    }

    fn v2_message_parts(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let mut parts: Vec<(i64, String)> = g
            .v2_parts
            .iter()
            .filter(|p| p.session_id == session_id && p.message_id == message_id)
            .map(|p| (p.ordinal, p.data.clone()))
            .collect();
        parts.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(parts.into_iter().map(|(_, d)| d).collect())
    }

    fn v2_has_blob_ref(
        &self,
        session_id: &str,
        message_id: &str,
        hash: &str,
    ) -> Result<bool, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        Ok(g.blob_refs.contains_key(&(
            session_id.to_owned(),
            message_id.to_owned(),
            hash.to_owned(),
        )))
    }

    fn v2_get_blob(
        &self,
        session_id: &str,
        message_id: &str,
        hash: &str,
    ) -> Result<Option<StoredBlob>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        if !g.blob_refs.contains_key(&(
            session_id.to_owned(),
            message_id.to_owned(),
            hash.to_owned(),
        )) {
            return Ok(None);
        }
        Ok(g.blobs.get(hash).map(|b| StoredBlob {
            mime: b.mime.clone(),
            data: b.data.clone(),
        }))
    }

    fn v2_has_session_since(
        &self,
        directories: &[String],
        min_time_created: i64,
    ) -> Result<bool, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        if g.flavor != StoreFlavor::V2 {
            return Err(StoreError::Unusable("no such table: session_v2".into()));
        }
        Ok(g.v2_sessions.values().any(|s| {
            s.time_created >= min_time_created && directories.iter().any(|d| d == &s.directory)
        }))
    }

    fn sessions_with_title_prefix(
        &self,
        flavor: StoreFlavor,
        prefix: &str,
    ) -> Result<Vec<(String, Option<String>)>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let map = match flavor {
            StoreFlavor::V2 => &g.v2_sessions,
            StoreFlavor::V1 => &g.v1_sessions,
            StoreFlavor::Unknown => return Ok(Vec::new()),
        };
        let mut out = Vec::new();
        for s in map.values() {
            if let Some(title) = &s.title
                && title.starts_with(prefix)
            {
                out.push((s.id.clone(), Some(title.clone())));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn root_sessions_by_ids(
        &self,
        flavor: StoreFlavor,
        ids: &[String],
    ) -> Result<Vec<(String, Option<String>)>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let map = match flavor {
            StoreFlavor::V2 => &g.v2_sessions,
            StoreFlavor::V1 => &g.v1_sessions,
            StoreFlavor::Unknown => return Ok(Vec::new()),
        };
        let mut out = Vec::new();
        for id in ids {
            if let Some(s) = map.get(id)
                && s.parent_id.is_none()
            {
                out.push((s.id.clone(), s.title.clone()));
            }
        }
        Ok(out)
    }

    fn v1_session_revert(&self, session_id: &str) -> Result<Option<Option<String>>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        Ok(g.v1_sessions.get(session_id).map(|s| s.revert.clone()))
    }

    fn v1_session_stats(&self, session_id: &str) -> Result<V1SessionStats, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let msgs = g
            .v1_messages
            .get(session_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let parts = g.v1_parts.get(session_id).map(Vec::as_slice).unwrap_or(&[]);
        Ok(V1SessionStats {
            count: msgs.len() as i64,
            updated: msgs.iter().map(|m| m.time_updated).max(),
            parts: parts.len() as i64,
            part_updated: parts.iter().map(|p| p.time_updated).max(),
        })
    }

    fn v1_message_time_created(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<i64>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        Ok(g.v1_messages
            .get(session_id)
            .and_then(|msgs| msgs.iter().find(|m| m.id == message_id))
            .map(|m| m.time_created))
    }

    fn v1_count_messages_before(
        &self,
        session_id: &str,
        time_created: i64,
        message_id: &str,
    ) -> Result<i64, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let count = g
            .v1_messages
            .get(session_id)
            .map(|msgs| {
                msgs.iter()
                    .filter(|m| {
                        m.time_created < time_created
                            || (m.time_created == time_created && m.id.as_str() < message_id)
                    })
                    .count() as i64
            })
            .unwrap_or(0);
        Ok(count)
    }

    fn v1_session_bytes(&self, session_id: &str) -> Result<usize, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let msg_bytes: usize = g
            .v1_messages
            .get(session_id)
            .map(|msgs| msgs.iter().map(|m| m.data.len()).sum())
            .unwrap_or(0);
        let part_bytes: usize = g
            .v1_parts
            .get(session_id)
            .map(|parts| parts.iter().map(|p| p.data.len()).sum())
            .unwrap_or(0);
        Ok(msg_bytes.saturating_add(part_bytes))
    }

    fn v1_messages(&self, session_id: &str) -> Result<Vec<V1MessageRow>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let mut msgs = g.v1_messages.get(session_id).cloned().unwrap_or_default();
        msgs.sort_by(|a, b| a.time_created.cmp(&b.time_created).then(a.id.cmp(&b.id)));
        Ok(msgs)
    }

    fn v1_parts(&self, session_id: &str) -> Result<Vec<V1PartRow>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let mut parts = g.v1_parts.get(session_id).cloned().unwrap_or_default();
        parts.sort_by(|a, b| a.time_created.cmp(&b.time_created).then(a.id.cmp(&b.id)));
        Ok(parts)
    }

    fn v1_message_row(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<V1MessageRow>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        Ok(g.v1_messages
            .get(session_id)
            .and_then(|msgs| msgs.iter().find(|m| m.id == message_id))
            .cloned())
    }

    fn v1_message_parts(&self, message_id: &str) -> Result<Vec<String>, StoreError> {
        let g = self
            .inner
            .read()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        g.check_ready()?;
        let mut parts: Vec<V1PartRow> = g
            .v1_parts
            .values()
            .flat_map(|v| v.iter())
            .filter(|p| p.message_id == message_id)
            .cloned()
            .collect();
        parts.sort_by(|a, b| a.time_created.cmp(&b.time_created).then(a.id.cmp(&b.id)));
        Ok(parts.into_iter().map(|p| p.data).collect())
    }
}

/// Registry mapping store paths to [`MemoryOpenCodeStore`] instances.
#[derive(Debug, Default, Clone)]
pub struct MemoryStoreRegistry {
    stores: BTreeMap<String, MemoryOpenCodeStore>,
}

impl MemoryStoreRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a store under `path`.
    pub fn register(&mut self, path: impl Into<String>, store: MemoryOpenCodeStore) {
        self.stores.insert(path.into(), store);
    }

    /// Removes a store from the registry.
    pub fn remove(&mut self, path: &str) -> Option<MemoryOpenCodeStore> {
        self.stores.remove(path)
    }

    /// Returns a handle to a registered store.
    #[must_use]
    pub fn get(&self, path: &str) -> Option<&MemoryOpenCodeStore> {
        self.stores.get(path)
    }
}

impl OpenCodeStoreProvider for MemoryStoreRegistry {
    fn open(&self, path: &str, _busy_ms: u64) -> Result<Box<dyn OpenCodeStore + '_>, StoreError> {
        let store = self
            .stores
            .get(path)
            .ok_or_else(|| StoreError::Missing(format!("store not found: {path}")))?;
        Ok(Box::new(store.clone()))
    }

    fn exists(&self, path: &str) -> bool {
        self.stores.contains_key(path)
    }
}
