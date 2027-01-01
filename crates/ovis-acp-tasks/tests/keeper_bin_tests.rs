//! 1:1 port of `ovis/server/acp/keeper-bin.test.ts` plus `keeper-process.ts` unit tests.
//! Zero host processes are spawned: all binary usage probes and PID liveness checks are injected.

use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use ovis_acp_tasks::{
    BinaryProbe, KeeperBinPaths, OVIS_ACP_KEEPER_BIN_ENV, ProbeOutcome, ProbeRunOutput,
    StaticProcessProbe, keeper_running, read_keeper_pid, resolve_acp_keeper_bin,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const KEEPER_CONTENT: &str = "#!/bin/sh\nprintf 'Usage: ovis-acp-keeper ROOT [--cwd DIR] -- AGENT [ARGS...]\\n' >&2\nexit 2\n";
const PTY_HOST_CONTENT: &str = "#!/bin/sh\nprintf 'pty-sidecar: usage: fixture\\n' >&2\nexit 2\n";

struct FakeBinaryProbe;

impl BinaryProbe for FakeBinaryProbe {
    fn run_usage_probe(
        &self,
        binary: &Path,
        _env: &IndexMap<String, String>,
        _timeout_ms: u64,
    ) -> ProbeOutcome {
        match fs::read_to_string(binary) {
            Err(_) => ProbeOutcome::Failed {
                reason: "ENOENT".to_owned(),
            },
            Ok(body) if body == KEEPER_CONTENT => ProbeOutcome::Exited(ProbeRunOutput {
                exit_code: 2,
                first_stderr_line: "Usage: ovis-acp-keeper ROOT [--cwd DIR] -- AGENT [ARGS...]"
                    .to_owned(),
            }),
            Ok(body) if body == PTY_HOST_CONTENT => ProbeOutcome::Exited(ProbeRunOutput {
                exit_code: 2,
                first_stderr_line: "pty-sidecar: usage: fixture".to_owned(),
            }),
            Ok(_) => ProbeOutcome::Exited(ProbeRunOutput {
                exit_code: 1,
                first_stderr_line: "unknown binary".to_owned(),
            }),
        }
    }
}

fn sha256_hex(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn make_layout(
    base: &Path,
    name: &str,
    installed: Option<&str>,
    record: Option<&str>,
    build: Option<&str>,
) -> KeeperBinPaths {
    let dir = base.join(name);
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::write(
        dir.join("package.json"),
        json!({ "version": "9.9.9" }).to_string(),
    )
    .unwrap();
    let installed_path = dir.join("bin").join("ovis-acp-keeper");
    let build_path = dir.join("build").join("ovis-acp-keeper");

    if let Some(body) = installed {
        fs::write(&installed_path, body).unwrap();
        if let Some(rec) = record {
            let ver = if rec == "vouches" { "9.9.9" } else { "0.0.1" };
            let record_path = PathBuf::from(format!("{}.json", installed_path.display()));
            fs::write(
                record_path,
                json!({ "sha256": sha256_hex(body), "version": ver }).to_string(),
            )
            .unwrap();
        }
    }
    if let Some(body) = build {
        fs::create_dir_all(dir.join("build")).unwrap();
        fs::write(&build_path, body).unwrap();
    }
    KeeperBinPaths {
        installed: installed_path,
        build: build_path,
    }
}

// Original test: "takes OVIS_ACP_KEEPER_BIN when it runs as the keeper, and nothing else when it does not"
#[test]
fn takes_env_override_when_it_runs_as_keeper_and_nothing_else_when_it_does_not() {
    let tmp = TempDir::new().unwrap();
    let paths = make_layout(
        tmp.path(),
        "env-test",
        Some(KEEPER_CONTENT),
        Some("vouches"),
        Some(KEEPER_CONTENT),
    );

    let chosen = tmp.path().join("chosen-keeper");
    fs::write(&chosen, KEEPER_CONTENT).unwrap();
    let mut env = IndexMap::new();
    env.insert(
        OVIS_ACP_KEEPER_BIN_ENV.to_owned(),
        chosen.to_string_lossy().into_owned(),
    );
    assert_eq!(
        resolve_acp_keeper_bin(&env, &paths, None, None, &FakeBinaryProbe),
        Ok(chosen)
    );

    let host = tmp.path().join("pty-host");
    fs::write(&host, PTY_HOST_CONTENT).unwrap();
    env.insert(
        OVIS_ACP_KEEPER_BIN_ENV.to_owned(),
        host.to_string_lossy().into_owned(),
    );
    let err_host = resolve_acp_keeper_bin(&env, &paths, None, None, &FakeBinaryProbe).unwrap_err();
    assert!(
        err_host
            .to_string()
            .contains("not the ACP keeper (exit 2: pty-sidecar: usage: fixture)")
    );

    env.insert(
        OVIS_ACP_KEEPER_BIN_ENV.to_owned(),
        tmp.path().join("missing").to_string_lossy().into_owned(),
    );
    let err_missing =
        resolve_acp_keeper_bin(&env, &paths, None, None, &FakeBinaryProbe).unwrap_err();
    assert!(err_missing.to_string().contains("ENOENT"));

    env.insert(
        OVIS_ACP_KEEPER_BIN_ENV.to_owned(),
        "ovis-acp-keeper".to_owned(),
    );
    let err_rel = resolve_acp_keeper_bin(&env, &paths, None, None, &FakeBinaryProbe).unwrap_err();
    assert!(err_rel.to_string().contains("not an absolute path"));
}

// Original test: "prefers the installed keeper to a local build only while its record vouches for it"
#[test]
fn prefers_installed_keeper_to_local_build_only_while_record_vouches_for_it() {
    let tmp = TempDir::new().unwrap();
    let empty = IndexMap::new();

    let vouched = make_layout(
        tmp.path(),
        "vouched",
        Some(KEEPER_CONTENT),
        Some("vouches"),
        Some(KEEPER_CONTENT),
    );
    assert_eq!(
        resolve_acp_keeper_bin(&empty, &vouched, None, None, &FakeBinaryProbe),
        Ok(vouched.installed)
    );

    let stale = make_layout(
        tmp.path(),
        "stale",
        Some(KEEPER_CONTENT),
        Some("stale"),
        Some(KEEPER_CONTENT),
    );
    assert_eq!(
        resolve_acp_keeper_bin(&empty, &stale, None, None, &FakeBinaryProbe),
        Ok(stale.build)
    );

    let unrecorded = make_layout(
        tmp.path(),
        "unrecorded",
        Some(KEEPER_CONTENT),
        None,
        Some(KEEPER_CONTENT),
    );
    assert_eq!(
        resolve_acp_keeper_bin(&empty, &unrecorded, None, None, &FakeBinaryProbe),
        Ok(unrecorded.build)
    );
}

// Original test: "passes over a vouched binary or a build that does not run as the keeper"
#[test]
fn passes_over_vouched_binary_or_build_that_does_not_run_as_keeper() {
    let tmp = TempDir::new().unwrap();
    let empty = IndexMap::new();

    let not_keeper = make_layout(
        tmp.path(),
        "not-keeper",
        Some(PTY_HOST_CONTENT),
        Some("vouches"),
        Some(KEEPER_CONTENT),
    );
    assert_eq!(
        resolve_acp_keeper_bin(&empty, &not_keeper, None, None, &FakeBinaryProbe),
        Ok(not_keeper.build)
    );

    let bad_build = make_layout(tmp.path(), "bad-build", None, None, Some(PTY_HOST_CONTENT));
    assert!(resolve_acp_keeper_bin(&empty, &bad_build, None, None, &FakeBinaryProbe).is_err());

    let none = make_layout(tmp.path(), "none", None, None, None);
    assert!(resolve_acp_keeper_bin(&empty, &none, None, None, &FakeBinaryProbe).is_err());
}

// Original test: "explains why an installed keeper cannot be used when there is no fallback"
#[test]
fn explains_why_installed_keeper_cannot_be_used_when_no_fallback() {
    let tmp = TempDir::new().unwrap();
    let empty = IndexMap::new();

    let cases = [
        ("c1", None, None, "not installed"),
        ("c2", Some(KEEPER_CONTENT), Some("stale"), "record"),
        (
            "c3",
            Some(PTY_HOST_CONTENT),
            Some("vouches"),
            "not the ACP keeper",
        ),
    ];

    for (name, installed, record, expected_reason) in cases {
        let paths = make_layout(tmp.path(), name, installed, record, None);
        let err = resolve_acp_keeper_bin(&empty, &paths, None, None, &FakeBinaryProbe).unwrap_err();
        assert!(
            err.to_string().contains(expected_reason),
            "expected `{expected_reason}` in `{err}`"
        );
    }
}

// Original test: "passes the keeper cargo builds"
#[test]
fn passes_the_keeper_cargo_builds() {
    let tmp = TempDir::new().unwrap();
    let paths = KeeperBinPaths::under_root(tmp.path(), false);
    fs::create_dir_all(paths.build.parent().unwrap()).unwrap();
    fs::write(&paths.build, KEEPER_CONTENT).unwrap();

    let mut env = IndexMap::new();
    env.insert(
        OVIS_ACP_KEEPER_BIN_ENV.to_owned(),
        paths.build.to_string_lossy().into_owned(),
    );
    assert_eq!(
        resolve_acp_keeper_bin(&env, &paths, None, None, &FakeBinaryProbe),
        Ok(paths.build)
    );
}

#[test]
fn keeper_process_reads_pid_and_delegates_to_process_probe() {
    let tmp = TempDir::new().unwrap();
    let probe = StaticProcessProbe::from_pids([4242]);

    assert!(!keeper_running(tmp.path(), &probe));
    assert!(read_keeper_pid(tmp.path()).is_err());

    fs::write(tmp.path().join("process.json"), r#"{"keeper": 4242}"#).unwrap();
    assert_eq!(read_keeper_pid(tmp.path()).unwrap(), Some(4242));
    assert!(keeper_running(tmp.path(), &probe));

    fs::write(tmp.path().join("process.json"), r#"{"keeper": 9999}"#).unwrap();
    assert_eq!(read_keeper_pid(tmp.path()).unwrap(), Some(9999));
    assert!(!keeper_running(tmp.path(), &probe));

    fs::write(tmp.path().join("process.json"), r#"{"keeper": "bad"}"#).unwrap();
    assert_eq!(read_keeper_pid(tmp.path()).unwrap(), None);
    assert!(!keeper_running(tmp.path(), &probe));
}
