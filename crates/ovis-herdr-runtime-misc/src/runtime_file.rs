//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/runtime-file.ts`.
//!
//! Reads, atomically saves (with `O_CREAT | O_EXCL` unguessable temporary files so pre-placed
//! symlinks are never written through), and rolls back per-port runtime selections.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::RuntimeMiscError;

/// Known Ovis runtime names (`RuntimeName` in `shared/machines.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RuntimeName {
    #[serde(rename = "herdr")]
    Herdr,
    #[serde(rename = "herdr-core")]
    HerdrCore,
    #[serde(rename = "alt-runtime")]
    AltRuntime,
}

impl RuntimeName {
    /// Returns the wire/env string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Herdr => "herdr",
            Self::HerdrCore => "herdr-core",
            Self::AltRuntime => "alt-runtime",
        }
    }

    /// Parses a known runtime name, returning `None` for unknown strings.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "herdr" => Some(Self::Herdr),
            "herdr-core" => Some(Self::HerdrCore),
            "alt-runtime" => Some(Self::AltRuntime),
            _ => None,
        }
    }
}

impl std::fmt::Display for RuntimeName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Filename storing the saved runtime choice for `port` (`runtimeFile`).
#[must_use]
pub fn runtime_file(port: u16) -> String {
    format!("runtime-{port}.json")
}

/// Persisted runtime selection (`SavedRuntime`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedRuntime {
    pub runtime: RuntimeName,
    pub previous: Option<RuntimeName>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_detected: Option<bool>,
}

/// Reads and validates `<state_dir>/runtime-<port>.json` (`readSavedRuntime`).
#[must_use]
pub fn read_saved_runtime(state_dir: &Path, port: u16) -> Option<SavedRuntime> {
    let text = std::fs::read_to_string(state_dir.join(runtime_file(port))).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let record = value.as_object()?;
    let runtime = record
        .get("runtime")
        .and_then(Value::as_str)
        .and_then(RuntimeName::parse)?;
    let previous = record
        .get("previous")
        .and_then(Value::as_str)
        .and_then(RuntimeName::parse);
    let id = record.get("id").and_then(Value::as_str).map(str::to_owned);
    let previous_detected =
        if record.get("previous_detected").and_then(Value::as_bool) == Some(true) {
            Some(true)
        } else {
            None
        };
    Some(SavedRuntime {
        runtime,
        previous,
        id,
        previous_detected,
    })
}

static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

fn random_hex_8() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        let seq = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let pid = std::process::id();
        let mut hasher = Sha256::new();
        hasher.update(pid.to_le_bytes());
        hasher.update(seq.to_le_bytes());
        hasher.update(nanos.to_le_bytes());
        let digest = hasher.finalize();
        bytes.copy_from_slice(&digest[..8]);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(16);
    for &b in &bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Atomically writes `saved` to `<state_dir>/runtime-<port>.json` using an unguessable
/// `O_CREAT | O_EXCL` temporary file (`0o600` on Unix) so pre-placed symlinks are never followed
/// (`saveRuntime`).
pub fn save_runtime(
    state_dir: &Path,
    port: u16,
    saved: &SavedRuntime,
) -> Result<(), RuntimeMiscError> {
    std::fs::create_dir_all(state_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700))?;
    }

    let path = state_dir.join(runtime_file(port));
    let payload = format!("{}\n", serde_json::to_string(saved)?);

    let mut last_err: Option<std::io::Error> = None;
    for _ in 0..8 {
        let tmp_name = format!("{}.{}.tmp", runtime_file(port), random_hex_8());
        let tmp_path = state_dir.join(tmp_name);
        let open_result = {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            opts.open(&tmp_path)
        };
        match open_result {
            Ok(mut file) => {
                if let Err(err) = file
                    .write_all(payload.as_bytes())
                    .and_then(|()| std::fs::rename(&tmp_path, &path))
                {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(RuntimeMiscError::Io(err));
                }
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(RuntimeMiscError::Io(err)),
        }
    }

    Err(RuntimeMiscError::Io(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary runtime file",
        )
    })))
}

/// Rolls back a failed runtime switch iff the saved file still carries `id` and a `previous`
/// runtime (`restoreRuntime`).
pub fn restore_runtime(state_dir: &Path, port: u16, id: &str) -> Result<bool, RuntimeMiscError> {
    let Some(saved) = read_saved_runtime(state_dir, port) else {
        return Ok(false);
    };
    if saved.id.as_deref() != Some(id) {
        return Ok(false);
    }
    let Some(previous) = saved.previous else {
        return Ok(false);
    };
    if saved.previous_detected == Some(true) {
        match std::fs::remove_file(state_dir.join(runtime_file(port))) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(RuntimeMiscError::Io(err)),
        }
    } else {
        save_runtime(
            state_dir,
            port,
            &SavedRuntime {
                runtime: previous,
                previous: None,
                id: None,
                previous_detected: None,
            },
        )?;
    }
    Ok(true)
}
