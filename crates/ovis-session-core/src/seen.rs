//! Faithful port of `shared/seen.ts` + `server/seen.ts` (`SeenStore` and `/api/seen`).
//!
//! Preserves exact validation (`MAX_SEEN`, `MAX_SEEN_BYTES`, `MAX_NAME_LENGTH`, `MAX_ANSWER_LENGTH`),
//! merge semantics (`merge_seen`), corrupted-file backup (`*.damaged`), coalesced atomic persistence
//! via [`SessionFs`], `moved()` pane migration with renumbering, and read-only HTTP refusal.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use crate::traits::{HttpReply, SessionFs};

/// Maximum number of retained seen records (`shared/seen.ts:26`).
pub const MAX_SEEN: usize = 500;
/// Maximum byte length of a `POST /api/seen` request body (`shared/seen.ts:29`).
pub const MAX_SEEN_BYTES: usize = 8 * 1024;
const MAX_NAME_LENGTH: usize = 300;
const MAX_ANSWER_LENGTH: usize = 2048;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// One acknowledged finish record (`shared/seen.ts:8`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenFinish {
    pub pc: String,
    pub epoch: String,
    pub pane: String,
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
}

/// Presentation hint accompanying `POST /api/seen` (`shared/seen.ts:18`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SeenPresentation {
    New,
    Held,
}

/// Errors emitted by [`SeenStore`].
#[derive(Debug, Error)]
pub enum SeenError {
    #[error("Seen store is closed")]
    Closed,
    #[error("Seen writer queue is full; retry the acknowledgement")]
    Busy,
    #[error("Seen store persistence failed: {0}")]
    Persist(String),
}

fn valid_name(val: Option<&Value>) -> Option<String> {
    let s = val?.as_str()?;
    if s.is_empty() || s.len() > MAX_NAME_LENGTH {
        return None;
    }
    Some(s.to_owned())
}

/// Parses and validates a raw JSON value into a [`SeenFinish`] (`shared/seen.ts:33`).
#[must_use]
pub fn seen_finish_body(raw: &Value) -> Option<SeenFinish> {
    let obj = raw.as_object()?;
    let pc = valid_name(obj.get("pc"))?;
    let epoch = valid_name(obj.get("epoch"))?;
    let pane = valid_name(obj.get("pane"))?;
    let id_val = obj.get("id")?;
    let id_i64 = id_val.as_i64()?;
    if id_i64 <= 0 || id_i64 > MAX_SAFE_INTEGER {
        return None;
    }
    let id = u64::try_from(id_i64).ok()?;
    let answer = match obj.get("answer") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v.as_str()?;
            if s.len() > MAX_ANSWER_LENGTH {
                return None;
            }
            Some(s.to_owned())
        }
    };
    Some(SeenFinish {
        pc,
        epoch,
        pane,
        id,
        answer,
    })
}

/// Extracts optional `presented` (`"new"` | `"held"`) from raw JSON (`shared/seen.ts:20`).
#[must_use]
pub fn seen_presentation_of(raw: &Value) -> Option<SeenPresentation> {
    match raw.as_object()?.get("presented")?.as_str()? {
        "new" => Some(SeenPresentation::New),
        "held" => Some(SeenPresentation::Held),
        _ => None,
    }
}

/// Canonical `(pc, epoch, pane)` key matching `JSON.stringify([pc, epoch, pane])` (`shared/seen.ts:47`).
#[must_use]
pub fn seen_finish_key(finish: &SeenFinish) -> String {
    serde_json::to_string(&(&finish.pc, &finish.epoch, &finish.pane)).unwrap_or_default()
}

/// Merges an incoming finish over an existing one (`shared/seen.ts:41`).
/// Greatest `id` wins; equal `id` only fills a missing `answer`.
#[must_use]
pub fn merge_seen(held: Option<&SeenFinish>, incoming: &SeenFinish) -> Option<SeenFinish> {
    match held {
        None => Some(incoming.clone()),
        Some(prev) if incoming.id > prev.id => Some(incoming.clone()),
        Some(prev)
            if incoming.id == prev.id && prev.answer.is_none() && incoming.answer.is_some() =>
        {
            Some(SeenFinish {
                answer: incoming.answer.clone(),
                ..prev.clone()
            })
        }
        Some(_) => None,
    }
}

type EndedFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

struct SeenState {
    finishes: IndexMap<String, SeenFinish>,
    unsettled: bool,
    pending_records: usize,
    closed: bool,
}

/// Persistent store of acknowledged finishes (`server/seen.ts:20`).
///
/// Lock discipline: `state` (`std::sync::Mutex`) is NEVER held across `.await`; `write_gate`
/// (`tokio::sync::Mutex`) serializes disk flushes without blocking Tokio workers.
pub struct SeenStore {
    path: PathBuf,
    fs: Arc<dyn SessionFs>,
    ended: EndedFn,
    state: Mutex<SeenState>,
    write_gate: AsyncMutex<()>,
}

impl SeenStore {
    /// Creates a new [`SeenStore`] backed by `<state_dir>/seen.json`.
    #[must_use]
    pub fn new(state_dir: PathBuf, fs: Arc<dyn SessionFs>, ended: Option<EndedFn>) -> Self {
        let path = state_dir.join("seen.json");
        let ended = ended.unwrap_or_else(|| Arc::new(|_, _| false));
        let mut finishes = IndexMap::new();
        if let Ok(Some((loaded, _damaged))) = Self::read_disk(&path, fs.as_ref()) {
            finishes = loaded;
        }
        Self {
            path,
            fs,
            ended,
            state: Mutex::new(SeenState {
                finishes,
                unsettled: true,
                pending_records: 0,
                closed: false,
            }),
            write_gate: AsyncMutex::new(()),
        }
    }

    fn read_disk(
        path: &Path,
        fs: &dyn SessionFs,
    ) -> std::io::Result<Option<(IndexMap<String, SeenFinish>, bool)>> {
        if !fs.exists(path) {
            return Ok(None);
        }
        let text = fs.read_to_string(path)?;
        let parsed: Result<Value, _> = serde_json::from_str(&text);
        let Ok(Value::Array(rows)) = parsed else {
            return Ok(Some((IndexMap::new(), true)));
        };
        let mut finishes = IndexMap::new();
        let mut damaged = false;
        for row in &rows {
            if let Some(finish) = seen_finish_body(row) {
                finishes.insert(seen_finish_key(&finish), finish);
            } else {
                damaged = true;
            }
        }
        Ok(Some((finishes, damaged)))
    }

    /// Lists all active (non-ended) seen records (`SeenStore::list`).
    #[must_use]
    pub fn list(&self) -> Vec<SeenFinish> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .finishes
            .values()
            .filter(|f| !(self.ended)(&f.pc, &f.epoch))
            .cloned()
            .collect()
    }

    /// Records a seen finish and persists it atomically (`SeenStore::record`).
    pub async fn record(
        &self,
        finish: SeenFinish,
        _presented: Option<SeenPresentation>,
    ) -> Result<SeenFinish, SeenError> {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return Err(SeenError::Closed);
            }
            if guard.pending_records >= MAX_SEEN {
                return Err(SeenError::Busy);
            }
            guard.pending_records += 1;
        }

        let _write_lock = self.write_gate.lock().await;
        let result = self.commit_record(&finish).await;

        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.pending_records = guard.pending_records.saturating_sub(1);
        }
        result
    }

    async fn commit_record(&self, incoming: &SeenFinish) -> Result<SeenFinish, SeenError> {
        if (self.ended)(&incoming.pc, &incoming.epoch) {
            return Ok(incoming.clone());
        }

        let (mut base, keep_damaged) = self.load_base_async().await?;
        let key = seen_finish_key(incoming);
        let held = base.get(&key).cloned();
        let Some(next) = merge_seen(held.as_ref(), incoming) else {
            return Ok(held.unwrap_or_else(|| incoming.clone()));
        };

        base.shift_remove(&key);
        base.insert(key, next.clone());
        self.trim_map(&mut base);

        let serialized = format!(
            "{}\n",
            serde_json::to_string(&base.values().collect::<Vec<_>>())
                .map_err(|e| SeenError::Persist(e.to_string()))?
        );
        self.write_atomic_async(serialized, keep_damaged).await?;

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.unsettled = false;
        guard.finishes = base;
        Ok(next)
    }

    /// Migrates all seen records on `(pc, from)` to `(pc, to)` with optional ID renumbering (`SeenStore::moved`).
    pub async fn moved<F>(
        &self,
        pc: &str,
        from: &str,
        to: &str,
        renumber: F,
    ) -> Result<(), SeenError>
    where
        F: Fn(u64) -> u64,
    {
        if from == to {
            return Ok(());
        }
        {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return Err(SeenError::Closed);
            }
        }

        let _write_lock = self.write_gate.lock().await;
        let (mut base, keep_damaged) = self.load_base_async().await?;
        let snapshot: Vec<SeenFinish> = base.values().cloned().collect();
        let mut changed = false;

        for finish in snapshot {
            if (self.ended)(&finish.pc, &finish.epoch) || finish.pc != pc || finish.pane != from {
                continue;
            }
            let migrated = SeenFinish {
                pane: to.to_owned(),
                id: renumber(finish.id),
                ..finish
            };
            let key = seen_finish_key(&migrated);
            let held = base.get(&key);
            if let Some(next) = merge_seen(held, &migrated) {
                base.shift_remove(&key);
                base.insert(key, next);
                self.trim_map(&mut base);
                changed = true;
            }
        }

        if changed {
            let serialized = format!(
                "{}\n",
                serde_json::to_string(&base.values().collect::<Vec<_>>())
                    .map_err(|e| SeenError::Persist(e.to_string()))?
            );
            self.write_atomic_async(serialized, keep_damaged).await?;
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.unsettled = false;
            guard.finishes = base;
        }
        Ok(())
    }

    /// Marks the store closed and drains any in-flight write (`SeenStore::close`).
    pub async fn close(&self) {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
        }
        let _write_lock = self.write_gate.lock().await;
    }

    async fn load_base_async(&self) -> Result<(IndexMap<String, SeenFinish>, bool), SeenError> {
        let unsettled = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.unsettled
        };
        if unsettled {
            let fs = Arc::clone(&self.fs);
            let path = self.path.clone();
            let disk = tokio::task::spawn_blocking(move || Self::read_disk(&path, fs.as_ref()))
                .await
                .map_err(|e| SeenError::Persist(format!("seen read task failed: {e}")))?
                .map_err(|e| SeenError::Persist(e.to_string()))?;
            if let Some((disk_map, damaged)) = disk {
                return Ok((disk_map, damaged));
            }
        }
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok((guard.finishes.clone(), false))
    }

    async fn write_atomic_async(
        &self,
        serialized: String,
        keep_damaged: bool,
    ) -> Result<(), SeenError> {
        let fs = Arc::clone(&self.fs);
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || fs.write_atomic(&path, &serialized, keep_damaged))
            .await
            .map_err(|e| SeenError::Persist(format!("seen write task failed: {e}")))?
            .map_err(|e| SeenError::Persist(e.to_string()))
    }

    fn trim_map(&self, map: &mut IndexMap<String, SeenFinish>) {
        map.retain(|_, v| !(self.ended)(&v.pc, &v.epoch));
        while map.len() > MAX_SEEN {
            map.shift_remove_index(0);
        }
    }
}

/// Handles `GET /api/seen` (`server/seen.ts:226`).
#[must_use]
pub fn handle_seen_get(store: &SeenStore) -> HttpReply {
    HttpReply::json(StatusCode::OK, &json!({ "finishes": store.list() }))
}

/// Handles `POST /api/seen` with read-only check and size/body validation (`server/seen.ts:228-238`).
pub async fn handle_seen_post(store: &SeenStore, raw_body: &[u8], read_only: bool) -> HttpReply {
    if read_only {
        return HttpReply::api_error(
            StatusCode::FORBIDDEN,
            "read_only",
            "This device can only watch.",
        );
    }
    if raw_body.len() > MAX_SEEN_BYTES {
        return HttpReply::api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "A read finish is at most 8 KB",
        );
    }
    let parsed: Value = match serde_json::from_slice(raw_body) {
        Ok(v) => v,
        Err(_) => {
            return HttpReply::api_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "The body is not JSON",
            );
        }
    };
    let Some(finish) = seen_finish_body(&parsed) else {
        return HttpReply::api_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "Send { pc, epoch, pane: string, id: positive integer, answer?: string }",
        );
    };
    let presented = seen_presentation_of(&parsed);
    match store.record(finish, presented).await {
        Ok(saved) => HttpReply::json(StatusCode::OK, &saved),
        Err(SeenError::Busy) => HttpReply::api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "seen_busy",
            SeenError::Busy.to_string(),
        ),
        Err(err) => HttpReply::api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "seen_unwritable",
            err.to_string(),
        ),
    }
}
