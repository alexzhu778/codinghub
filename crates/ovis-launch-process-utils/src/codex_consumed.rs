//! Consumed Codex message ID replay ledger (1:1 port of `server/codex-consumed.ts`).
//!
//! Uses SHA-256 fingerprinting over `JSON.stringify([pane, text])` and an atomic capacity-bounded
//! on-disk ledger (`CONSUMED_LIMIT = 4096`) with zero unsafe code or native FFI dependencies.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::LaunchProcessError;

/// Maximum number of consumed message IDs retained before rejecting new inserts.
pub const CONSUMED_LIMIT: usize = 4096;

/// Replay check outcome returned by [`codex_consumed_replay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConsumedReplay {
    Unknown,
    Same,
    Different,
}

fn ledger_path(state_dir: &Path) -> PathBuf {
    state_dir.join("codex-consumed.json")
}

/// Computes the canonical SHA-256 hex fingerprint of `JSON.stringify([pane, text])`.
#[must_use]
pub fn codex_consumed_fingerprint(pane: &str, text: &str) -> String {
    let serialized = serde_json::to_string(&[pane, text]).unwrap_or_default();
    let digest = Sha256::digest(serialized.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn load_ledger(path: &Path) -> Result<BTreeMap<String, String>, LaunchProcessError> {
    let raw = fs::read_to_string(path).map_err(|e| LaunchProcessError::Database {
        message: format!("failed to read consumed ledger {}: {e}", path.display()),
    })?;
    serde_json::from_str::<BTreeMap<String, String>>(&raw).map_err(|e| {
        LaunchProcessError::Database {
            message: format!("corrupt consumed ledger {}: {e}", path.display()),
        }
    })
}

fn save_ledger_atomic(
    path: &Path,
    map: &BTreeMap<String, String>,
) -> Result<(), LaunchProcessError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| LaunchProcessError::Database {
            message: format!(
                "failed to create ledger directory {}: {e}",
                parent.display()
            ),
        })?;
    }
    let body = serde_json::to_string(map)?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&tmp, body).map_err(|e| LaunchProcessError::Database {
        message: format!("failed to write staged ledger {}: {e}", tmp.display()),
    })?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(LaunchProcessError::Database {
            message: format!("failed to commit ledger {}: {err}", path.display()),
        });
    }
    Ok(())
}

/// Records `(id, fingerprint(pane, text))` in `state_dir` if fewer than [`CONSUMED_LIMIT`] entries
/// are stored.
///
/// Matches SQLite `INSERT INTO consumed SELECT ?, ? WHERE (SELECT count(*) FROM consumed) < 4096`:
/// - Returns `Ok(false)` when already at [`CONSUMED_LIMIT`] (no eviction).
/// - Returns `Err(LaunchProcessError::Database)` when below capacity and `id` already exists
///   (primary-key conflict).
/// - Returns `Ok(true)` when newly inserted.
pub fn remember_codex_consumed(
    state_dir: &Path,
    id: &str,
    pane: &str,
    text: &str,
) -> Result<bool, LaunchProcessError> {
    let path = ledger_path(state_dir);
    let mut map = if path.exists() {
        load_ledger(&path)?
    } else {
        BTreeMap::new()
    };

    if map.len() >= CONSUMED_LIMIT {
        return Ok(false);
    }
    if map.contains_key(id) {
        return Err(LaunchProcessError::Database {
            message: format!("UNIQUE constraint failed: consumed.id ({id})"),
        });
    }

    map.insert(id.to_string(), codex_consumed_fingerprint(pane, text));
    save_ledger_atomic(&path, &map)?;
    Ok(true)
}

/// Checks whether `id` was previously consumed for the same or different `(pane, text)`.
///
/// - Missing ledger file -> `Ok(ConsumedReplay::Unknown)`.
/// - Unreadable or corrupt ledger file -> `Err(LaunchProcessError::Database)`.
pub fn codex_consumed_replay(
    state_dir: &Path,
    id: &str,
    pane: &str,
    text: &str,
) -> Result<ConsumedReplay, LaunchProcessError> {
    let path = ledger_path(state_dir);
    match fs::metadata(&path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ConsumedReplay::Unknown);
        }
        Err(err) => {
            return Err(LaunchProcessError::Database {
                message: format!("failed to stat consumed ledger {}: {err}", path.display()),
            });
        }
    }

    let map = load_ledger(&path)?;
    let Some(stored) = map.get(id) else {
        return Ok(ConsumedReplay::Unknown);
    };
    if *stored == codex_consumed_fingerprint(pane, text) {
        Ok(ConsumedReplay::Same)
    } else {
        Ok(ConsumedReplay::Different)
    }
}
