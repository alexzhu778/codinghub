//! Port of `server/acp/keeper-bin.ts` (and the binary-vouching/usage contract from
//! `server/native-binary.ts`) with injectable [`BinaryProbe`] and paths.
//!
//! Zero external host processes are spawned by this module; binary execution probes are injected
//! via [`BinaryProbe`].

use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::KeeperBinError;

/// Expected first-line stderr prefix when `ovis-acp-keeper` is run with no arguments.
pub const KEEPER_USAGE_PREFIX: &str = "Usage: ovis-acp-keeper ";

/// Human-readable binary identity used in diagnostic messages.
pub const KEEPER_WHAT: &str = "the ACP keeper";

/// Usage-probe timeout in milliseconds (matches `keeper-bin.ts`).
pub const KEEPER_PROBE_TIMEOUT_MS: u64 = 3_000;

/// Environment variable overriding keeper binary resolution.
pub const OVIS_ACP_KEEPER_BIN_ENV: &str = "OVIS_ACP_KEEPER_BIN";

/// Candidate paths for the installed and cargo-built keeper binaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeeperBinPaths {
    pub installed: PathBuf,
    pub build: PathBuf,
}

impl KeeperBinPaths {
    /// Builds the default `bin/ovis-acp-keeper` and `crates/acp-keeper/target/release/ovis-acp-keeper`
    /// paths under `root`.
    #[must_use]
    pub fn under_root(root: &Path, is_windows: bool) -> Self {
        let exe = if is_windows { ".exe" } else { "" };
        let name = format!("ovis-acp-keeper{exe}");
        Self {
            installed: root.join("bin").join(&name),
            build: root
                .join("crates")
                .join("acp-keeper")
                .join("target")
                .join("release")
                .join(name),
        }
    }
}

/// Verdict of checking whether a binary is usable (`BinaryVerdict` in TS).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BinaryVerdict {
    Ok,
    Rejected { reason: String },
}

impl BinaryVerdict {
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }

    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Ok => None,
            Self::Rejected { reason } => Some(reason.as_str()),
        }
    }
}

/// Output captured from running a binary with no arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeRunOutput {
    pub exit_code: i32,
    pub first_stderr_line: String,
}

/// Result of attempting to run a usage probe on a candidate binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    Exited(ProbeRunOutput),
    Failed { reason: String },
}

/// Injectable binary-execution probe (replaces `runBounded` / `Bun.spawnSync` in `native-binary.ts`).
pub trait BinaryProbe {
    /// Runs `binary` with no arguments using `env` (already stripped of `OVIS_TOKEN`) and returns
    /// its exit code + first stderr line, or a failure reason.
    fn run_usage_probe(
        &self,
        binary: &Path,
        env: &IndexMap<String, String>,
        timeout_ms: u64,
    ) -> ProbeOutcome;
}

/// Formats an exit code and optional first stderr line (`exitText` in `native-binary.ts`).
#[must_use]
pub fn exit_text(run: &ProbeRunOutput) -> String {
    if run.first_stderr_line.is_empty() {
        format!("exit {}", run.exit_code)
    } else {
        format!("exit {}: {}", run.exit_code, run.first_stderr_line)
    }
}

/// Checks whether `binary`, run without arguments via `probe`, answers with exit code `2` and a
/// first stderr line starting with `usage_prefix` (`answersUsage` in `native-binary.ts`).
#[must_use]
pub fn answers_usage(
    binary: &Path,
    usage_prefix: &str,
    what: &str,
    env: &IndexMap<String, String>,
    timeout_ms: u64,
    probe: &dyn BinaryProbe,
) -> BinaryVerdict {
    let mut clean = env.clone();
    clean.shift_remove("OVIS_TOKEN");
    match probe.run_usage_probe(binary, &clean, timeout_ms) {
        ProbeOutcome::Failed { reason } => BinaryVerdict::Rejected { reason },
        ProbeOutcome::Exited(run) => {
            if run.exit_code == 2 && run.first_stderr_line.starts_with(usage_prefix) {
                BinaryVerdict::Ok
            } else {
                BinaryVerdict::Rejected {
                    reason: format!("not {what} ({})", exit_text(&run)),
                }
            }
        }
    }
}

fn sha256_file_hex(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let digest = Sha256::digest(&bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Some(out)
}

/// Verifies `<installed>.json` against `package.json` (or `built_version`) and the SHA-256 of
/// `installed` (`installedBinaryDigest` in `native-binary.ts`).
#[must_use]
pub fn installed_binary_digest(
    installed: &Path,
    package_json: Option<&Path>,
    built_version: Option<&str>,
) -> Option<String> {
    let mut record_os = installed.as_os_str().to_os_string();
    record_os.push(".json");
    let record_path = PathBuf::from(record_os);
    let record_raw = fs::read_to_string(record_path).ok()?;
    let record: Value = serde_json::from_str(&record_raw).ok()?;
    let record_obj = record.as_object()?;
    let record_sha = record_obj.get("sha256")?.as_str()?;
    let record_ver = record_obj.get("version")?.as_str()?;

    let expected_version: String = match package_json {
        Some(pkg_path) => {
            let pkg_raw = fs::read_to_string(pkg_path).ok()?;
            let pkg_val: Value = serde_json::from_str(&pkg_raw).ok()?;
            pkg_val.get("version")?.as_str()?.to_owned()
        }
        None => built_version?.to_owned(),
    };

    if record_ver != expected_version {
        return None;
    }
    let actual_sha = sha256_file_hex(installed)?;
    if actual_sha == record_sha {
        Some(record_sha.to_owned())
    } else {
        None
    }
}

/// Returns `true` if `installed` has a valid installation record matching its SHA-256 and version
/// (`installedBinaryVouched` in `native-binary.ts`).
#[must_use]
pub fn installed_binary_vouched(
    installed: &Path,
    package_json: Option<&Path>,
    built_version: Option<&str>,
) -> bool {
    installed_binary_digest(installed, package_json, built_version).is_some()
}

fn default_package_json(installed: &Path) -> Option<PathBuf> {
    installed
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("package.json"))
}

fn runs_as_keeper(
    binary: &Path,
    env: &IndexMap<String, String>,
    probe: &dyn BinaryProbe,
) -> BinaryVerdict {
    answers_usage(
        binary,
        KEEPER_USAGE_PREFIX,
        KEEPER_WHAT,
        env,
        KEEPER_PROBE_TIMEOUT_MS,
        probe,
    )
}

/// Resolves which `ovis-acp-keeper` binary to run (`acpKeeperBin` in `server/acp/keeper-bin.ts`).
///
/// Precedence:
/// 1. `OVIS_ACP_KEEPER_BIN` when non-empty (must be absolute and pass usage probe; if it fails, no
///    fallback is tried).
/// 2. `paths.installed` when it exists, its `<installed>.json` record vouches for it, and it passes
///    the usage probe.
/// 3. `paths.build` when it exists and passes the usage probe.
///
/// # Errors
/// Returns [`KeeperBinError::EnvOverrideRejected`] or [`KeeperBinError::NotFound`] explaining why
/// no keeper binary was selected.
pub fn resolve_acp_keeper_bin(
    env: &IndexMap<String, String>,
    paths: &KeeperBinPaths,
    package_json: Option<&Path>,
    built_version: Option<&str>,
    probe: &dyn BinaryProbe,
) -> Result<PathBuf, KeeperBinError> {
    if let Some(chosen) = env.get(OVIS_ACP_KEEPER_BIN_ENV).filter(|v| !v.is_empty()) {
        let chosen_path = PathBuf::from(chosen);
        let verdict = if chosen_path.is_absolute() {
            runs_as_keeper(&chosen_path, env, probe)
        } else {
            BinaryVerdict::Rejected {
                reason: "not an absolute path".to_owned(),
            }
        };
        return match verdict {
            BinaryVerdict::Ok => Ok(chosen_path),
            BinaryVerdict::Rejected { reason } => Err(KeeperBinError::EnvOverrideRejected {
                path: chosen.clone(),
                reason,
            }),
        };
    }

    let inferred_pkg = default_package_json(&paths.installed);
    let pkg_ref = package_json.or(inferred_pkg.as_deref());

    let installed_verdict = if !paths.installed.exists() {
        BinaryVerdict::Rejected {
            reason: "not installed".to_owned(),
        }
    } else if installed_binary_vouched(&paths.installed, pkg_ref, built_version) {
        runs_as_keeper(&paths.installed, env, probe)
    } else {
        BinaryVerdict::Rejected {
            reason: "no matching installation record".to_owned(),
        }
    };
    if installed_verdict.is_ok() {
        return Ok(paths.installed.clone());
    }

    let build_verdict = if paths.build.exists() {
        runs_as_keeper(&paths.build, env, probe)
    } else {
        BinaryVerdict::Rejected {
            reason: "not built".to_owned(),
        }
    };
    if build_verdict.is_ok() {
        return Ok(paths.build.clone());
    }

    Err(KeeperBinError::NotFound {
        installed_path: paths.installed.display().to_string(),
        installed_reason: installed_verdict.reason().unwrap_or("unknown").to_owned(),
        build_path: paths.build.display().to_string(),
        build_reason: build_verdict.reason().unwrap_or("unknown").to_owned(),
    })
}
