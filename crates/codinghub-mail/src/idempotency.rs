//! `m1a`: 1:1 port of `core/l2/idempotency.mjs`.

use crate::protocol::{assert_writable_root, atomic_write_file, now_ms, sha256_hex};
use codinghub_rpc_types::error::{CoreRpcError, codes};
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub const BLOCK: &str = "m1a";
pub const JS_SOURCE: &str = "core/l2/idempotency.mjs";

pub const STORE_REL_DIR: &[&str] = &["work", "runtime"];
pub const STORE_FILE_NAME: &str = "core-idempotency.json";
pub const DEFAULT_TTL_MS: i64 = 86_400_000;
pub const DEFAULT_MAX_ENTRIES: usize = 500;
pub const STORE_VERSION: u32 = 1;

static WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static IN_FLIGHT: OnceLock<Mutex<HashMap<String, Arc<InFlightSlot>>>> = OnceLock::new();

fn write_lock() -> &'static Mutex<()> {
    WRITE_LOCK.get_or_init(|| Mutex::new(()))
}

type InFlightResult = Result<(bool, Value), CoreRpcError>;

struct InFlightSlot {
    payload_hash: String,
    tx: tokio::sync::watch::Sender<Option<InFlightResult>>,
}

impl InFlightSlot {
    fn new(payload_hash: String) -> Self {
        let (tx, _) = tokio::sync::watch::channel(None);
        Self { payload_hash, tx }
    }
}

struct InFlightGuard {
    key: String,
    slot: Arc<InFlightSlot>,
    completed: bool,
}

impl InFlightGuard {
    /// C1439 #4: deliver result to all waiters BEFORE removing from the in-flight map,
    /// eliminating the window where a concurrent caller could start a duplicate execution.
    fn finish(mut self, res: InFlightResult) {
        self.completed = true;
        let _ = self.slot.tx.send(Some(res));
        remove_slot(&self.key, &self.slot);
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self
                .slot
                .tx
                .send(Some(Err(CoreRpcError::internal("幂等在途任务异常中止"))));
            remove_slot(&self.key, &self.slot);
        }
    }
}

fn remove_slot(key: &str, slot: &Arc<InFlightSlot>) {
    let map = IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if guard.get(key).is_some_and(|cur| Arc::ptr_eq(cur, slot)) {
        guard.remove(key);
    }
}

fn store_path(project_root: &Path) -> PathBuf {
    let mut p = project_root.to_path_buf();
    for seg in STORE_REL_DIR {
        p.push(seg);
    }
    p.push(STORE_FILE_NAME);
    p
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdempotencyEntry {
    pub method: Option<String>,
    pub key: Option<String>,
    pub payload_hash: String,
    pub value: Value,
    pub created_at: i64,
    pub expires_at: i64,
}

/// Insertion-order-preserving map for idempotency entries (mirrors JS `Object.keys` order
/// so same-millisecond pruning is strictly FIFO by write order rather than alphabetical).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OrderedEntries {
    items: Vec<(String, IdempotencyEntry)>,
}

impl OrderedEntries {
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&IdempotencyEntry> {
        self.items.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.items.iter().any(|(k, _)| k == key)
    }

    pub fn insert(&mut self, key: String, value: IdempotencyEntry) {
        if let Some(slot) = self.items.iter_mut().find(|(k, _)| k == &key) {
            slot.1 = value;
        } else {
            self.items.push((key, value));
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<IdempotencyEntry> {
        let pos = self.items.iter().position(|(k, _)| k == key)?;
        Some(self.items.remove(pos).1)
    }

    pub fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(&str, &IdempotencyEntry) -> bool,
    {
        self.items.retain(|(k, v)| f(k, v));
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &IdempotencyEntry)> {
        self.items.iter().map(|(k, v)| (k, v))
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.items.iter().map(|(k, _)| k)
    }
}

impl Serialize for OrderedEntries {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.items.len()))?;
        for (k, v) in &self.items {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for OrderedEntries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;
        impl<'de> Visitor<'de> for EntriesVisitor {
            type Value = OrderedEntries;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object of idempotency entries")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut entries = OrderedEntries::new();
                while let Some((k, v)) = access.next_entry::<String, Value>()? {
                    if let Some(entry) = normalize_entry(&v) {
                        entries.insert(k, entry);
                    }
                }
                Ok(entries)
            }
        }
        deserializer.deserialize_map(EntriesVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdempotencyStore {
    pub version: u32,
    pub entries: OrderedEntries,
}

impl Default for IdempotencyStore {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            entries: OrderedEntries::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct IdempotencyOptions<'a> {
    pub method: &'a str,
    pub key: Option<&'a str>,
    pub payload: &'a Value,
    pub ttl_ms: i64,
    pub max_entries: usize,
}

impl<'a> IdempotencyOptions<'a> {
    pub fn new(method: &'a str, key: Option<&'a str>, payload: &'a Value) -> Self {
        Self {
            method,
            key,
            payload,
            ttl_ms: DEFAULT_TTL_MS,
            max_entries: DEFAULT_MAX_ENTRIES,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IdempotencyOutcome<T> {
    pub replayed: bool,
    pub value: T,
}

pub fn stable_stringify(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Number(n) => {
            if n.is_f64() && n.as_f64().is_none_or(|f| !f.is_finite()) {
                "null".to_string()
            } else {
                n.to_string()
            }
        }
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()),
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(stable_stringify).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let ks = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string());
                    let vs = stable_stringify(&map[k]);
                    format!("{ks}:{vs}")
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

pub fn hash_request_payload(method: &str, payload: &Value) -> String {
    let canonical = format!("{method}\n{}", stable_stringify(payload));
    sha256_hex(&canonical)
}

fn normalize_key(raw: Option<&str>) -> Option<String> {
    let t = raw?.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn normalize_entry(raw: &Value) -> Option<IdempotencyEntry> {
    let obj = raw.as_object()?;
    let payload_hash = obj
        .get("payloadHash")
        .and_then(Value::as_str)
        .or_else(|| obj.get("hash").and_then(Value::as_str))?
        .to_string();
    let expires_at = obj.get("expiresAt").and_then(Value::as_i64)?;
    let created_at = obj.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
    let method = obj.get("method").and_then(Value::as_str).map(str::to_string);
    let key = obj.get("key").and_then(Value::as_str).map(str::to_string);
    let value = obj.get("value").cloned().unwrap_or(Value::Null);
    Some(IdempotencyEntry {
        method,
        key,
        payload_hash,
        value,
        created_at,
        expires_at,
    })
}

/// Custom deserializer that preserves exact JSON key order for both `{ version, entries }`
/// and flat legacy store shapes.
struct RawStoreVisitor;

impl<'de> Visitor<'de> for RawStoreVisitor {
    type Value = IdempotencyStore;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an idempotency store JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
        let mut nested_entries: Option<OrderedEntries> = None;
        let mut flat_entries = OrderedEntries::new();
        while let Some(k) = access.next_key::<String>()? {
            if k == "entries" {
                if let Ok(e) = access.next_value::<OrderedEntries>() {
                    nested_entries = Some(e);
                }
            } else if k == "version" {
                let _ = access.next_value::<Value>()?;
            } else {
                let raw = access.next_value::<Value>()?;
                if let Some(entry) = normalize_entry(&raw) {
                    flat_entries.insert(k, entry);
                }
            }
        }
        Ok(IdempotencyStore {
            version: STORE_VERSION,
            entries: nested_entries.unwrap_or(flat_entries),
        })
    }
}

pub fn read_idempotency_store(project_root: &Path) -> IdempotencyStore {
    let file = store_path(project_root);
    let Ok(text) = fs::read_to_string(file) else {
        return IdempotencyStore::default();
    };
    let mut de = serde_json::Deserializer::from_str(&text);
    de.deserialize_map(RawStoreVisitor)
        .unwrap_or_else(|_| IdempotencyStore::default())
}

fn prune_expired(store: &mut IdempotencyStore, now: i64) {
    store.entries.retain(|_, e| e.expires_at > now);
}

fn trim_to_limit(store: &mut IdempotencyStore, max_entries: usize) {
    if store.entries.len() <= max_entries {
        return;
    }
    // `store.entries` preserves exact write/insertion order; ties on `created_at`
    // break strictly by insertion index (FIFO), never by alphabetical key name.
    let mut keys_with_ts: Vec<(String, i64, usize)> = store
        .entries
        .iter()
        .enumerate()
        .map(|(idx, (k, e))| (k.clone(), e.created_at, idx))
        .collect();
    keys_with_ts.sort_by_key(|(_, ts, idx)| (*ts, *idx));
    let remove_count = store.entries.len() - max_entries;
    for (k, _, _) in keys_with_ts.into_iter().take(remove_count) {
        store.entries.remove(&k);
    }
}

fn persist_store(project_root: &Path, store: &IdempotencyStore) -> Result<(), CoreRpcError> {
    assert_writable_root(project_root, "core.idempotency")?;
    let file = store_path(project_root);
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(store)
            .map_err(|e| CoreRpcError::new(codes::INTERNAL_ERROR, format!("序列化幂等库失败：{e}"), 1))?
    );
    atomic_write_file(&file, &body, Some(0o600))
        .map_err(|e| CoreRpcError::new(codes::INTERNAL_ERROR, format!("幂等存储写入失败：{e}"), 1))
}

fn conflict_error(
    method: &str,
    key: &str,
    expected: &str,
    actual: &str,
    in_flight: bool,
) -> CoreRpcError {
    let msg = if in_flight {
        format!("幂等键冲突：{method} / {key} 的在途请求载荷哈希不一致")
    } else {
        format!("幂等键冲突：{method} / {key} 已用于不同载荷")
    };
    CoreRpcError::new(codes::IDEMPOTENCY_CONFLICT, msg, 2).with_details(serde_json::json!({
        "method": method,
        "key": key,
        "expectedHash": expected,
        "actualHash": actual,
    }))
}

fn check_disk_cache<T>(
    project_root: &Path,
    method: &str,
    key: &str,
    entry_key: &str,
    payload_hash: &str,
) -> Result<Option<(T, Value)>, CoreRpcError>
where
    T: for<'de> Deserialize<'de>,
{
    let now = now_ms();
    let mut before = read_idempotency_store(project_root);
    prune_expired(&mut before, now);
    if let Some(cached) = before.entries.get(entry_key) {
        if cached.payload_hash == payload_hash {
            let raw_val = cached.value.clone();
            let value: T = serde_json::from_value(raw_val.clone()).map_err(|e| {
                CoreRpcError::new(
                    codes::INTERNAL_ERROR,
                    format!("幂等回执反序列化失败：{e}"),
                    1,
                )
            })?;
            return Ok(Some((value, raw_val)));
        }
        return Err(conflict_error(
            method,
            key,
            &cached.payload_hash,
            payload_hash,
            false,
        ));
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn commit_to_store(
    project_root: &Path,
    method: &str,
    ttl_ms: i64,
    max_entries: usize,
    key: &str,
    entry_key: &str,
    payload_hash: &str,
    serialized: Value,
) -> Result<bool, CoreRpcError> {
    let method = method.trim();
    let _write_guard = write_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut store = read_idempotency_store(project_root);
    let now = now_ms();
    prune_expired(&mut store, now);
    if let Some(existing) = store.entries.get(entry_key) {
        if existing.payload_hash != payload_hash {
            return Err(conflict_error(
                method,
                key,
                &existing.payload_hash,
                payload_hash,
                false,
            ));
        }
        return Ok(true);
    }
    store.entries.insert(
        entry_key.to_string(),
        IdempotencyEntry {
            method: Some(method.to_string()),
            key: Some(key.to_string()),
            payload_hash: payload_hash.to_string(),
            value: serialized,
            created_at: now,
            expires_at: now + ttl_ms,
        },
    );
    trim_to_limit(&mut store, max_entries);
    persist_store(project_root, &store)?;
    Ok(false)
}

/// Async idempotent execution with cancel-safe, single-table in-flight coalescing (`C1439` #4):
/// - Same `(projectRoot, method, key)` + same payload hash: concurrent callers wait for
///   and replay the initiator's result without re-executing `f`.
/// - Same `(projectRoot, method, key)` + different payload hash: immediately returns
///   `IDEMPOTENCY_CONFLICT` without waiting or executing `f`.
/// - Result is delivered to waiters BEFORE removing from `IN_FLIGHT`.
/// - Actual work runs in a detached `tokio::spawn` task so cancelling/dropping the initiator
///   future still finishes work, persists to disk, and delivers the real result to waiters.
pub async fn with_idempotency_async<T, Fut, F, C>(
    project_root: &Path,
    options: &IdempotencyOptions<'_>,
    should_cache: C,
    f: F,
) -> Result<IdempotencyOutcome<T>, CoreRpcError>
where
    T: Serialize + for<'de> Deserialize<'de> + Send + 'static,
    Fut: Future<Output = Result<T, CoreRpcError>> + Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    C: FnOnce(&T) -> bool + Send + 'static,
{
    if project_root.as_os_str().is_empty() {
        return Err(CoreRpcError::new(
            codes::INVALID_PARAMS,
            "withIdempotency 需要非空 projectRoot",
            2,
        ));
    }
    let Some(key) = normalize_key(options.key) else {
        let value = f().await?;
        return Ok(IdempotencyOutcome {
            replayed: false,
            value,
        });
    };
    let method = options.method.trim().to_string();
    if method.is_empty() {
        return Err(CoreRpcError::new(
            codes::INVALID_PARAMS,
            "withIdempotency 需要非空 method",
            2,
        ));
    }
    let payload_hash = hash_request_payload(&method, options.payload);
    let entry_key = format!("{method}\0{key}");
    let root_buf = project_root.to_path_buf();
    let root_norm = fs::canonicalize(&root_buf).unwrap_or_else(|_| root_buf.clone());
    let in_flight_key = format!("{}\0{entry_key}", root_norm.display());

    let (slot, is_waiter) = {
        let map = IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&in_flight_key) {
            if existing.payload_hash != payload_hash {
                return Err(conflict_error(
                    &method,
                    &key,
                    &existing.payload_hash,
                    &payload_hash,
                    true,
                ));
            }
            (existing.clone(), true)
        } else {
            let slot = Arc::new(InFlightSlot::new(payload_hash.clone()));
            guard.insert(in_flight_key.clone(), slot.clone());
            (slot, false)
        }
    };

    let mut rx = slot.tx.subscribe();

    if !is_waiter {
        let ttl_ms = options.ttl_ms;
        let max_entries = options.max_entries;
        let guard = InFlightGuard {
            key: in_flight_key,
            slot: slot.clone(),
            completed: false,
        };
        tokio::spawn(async move {
            let disk_root = root_buf.clone();
            let disk_method = method.clone();
            let disk_key = key.clone();
            let disk_entry_key = entry_key.clone();
            let disk_hash = payload_hash.clone();
            let cached = tokio::task::spawn_blocking(move || {
                check_disk_cache::<T>(&disk_root, &disk_method, &disk_key, &disk_entry_key, &disk_hash)
            })
            .await
            .map_err(|e| CoreRpcError::internal(format!("幂等缓存读取任务中止：{e}")))
            .and_then(|r| r);

            match cached {
                Ok(Some((_, raw))) => {
                    guard.finish(Ok((true, raw)));
                    return;
                }
                Ok(None) => {}
                Err(err) => {
                    guard.finish(Err(err));
                    return;
                }
            }

            let value = match f().await {
                Ok(v) => v,
                Err(err) => {
                    guard.finish(Err(err));
                    return;
                }
            };
            let serialized = match serde_json::to_value(&value).map_err(|e| {
                CoreRpcError::new(
                    codes::INTERNAL_ERROR,
                    format!("幂等回执序列化失败：{e}"),
                    1,
                )
            }) {
                Ok(v) => v,
                Err(err) => {
                    guard.finish(Err(err));
                    return;
                }
            };
            if !should_cache(&value) {
                guard.finish(Ok((false, serialized)));
                return;
            }
            let ser_for_disk = serialized.clone();
            let committed = tokio::task::spawn_blocking(move || {
                commit_to_store(
                    &root_buf,
                    &method,
                    ttl_ms,
                    max_entries,
                    &key,
                    &entry_key,
                    &payload_hash,
                    ser_for_disk,
                )
            })
            .await
            .map_err(|e| CoreRpcError::internal(format!("幂等落盘任务中止：{e}")))
            .and_then(|r| r);

            match committed {
                Ok(already_existed) => {
                    guard.finish(Ok((already_existed, serialized)));
                }
                Err(err) => {
                    guard.finish(Err(err));
                }
            }
        });
    }

    loop {
        if let Some(res) = rx.borrow().clone() {
            let (orig_replayed, val) = res?;
            let value: T = serde_json::from_value(val).map_err(|e| {
                CoreRpcError::new(
                    codes::INTERNAL_ERROR,
                    format!("幂等回执反序列化失败：{e}"),
                    1,
                )
            })?;
            return Ok(IdempotencyOutcome {
                replayed: is_waiter || orig_replayed,
                value,
            });
        }
        if rx.changed().await.is_err() {
            return Err(CoreRpcError::internal("幂等在途任务已关闭"));
        }
    }
}
