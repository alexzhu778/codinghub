//! Lossless parity tests.
//!
//! Always-on: synthetic full/minimal meta fixtures round-trip
//! byte-for-byte at the JSON-value level (unknown fields, explicit
//! nulls, absent optionals, float costs preserved).
//!
//! Environment-gated real-data parity (run by the host/verifier,
//! never by default in this crate's test suite):
//! - `CODINGHUB_SUBCLI_PARITY_JOBS_DIR`: directory containing real
//!   `work/subcli/jobs/<job>/meta.json` records; every record must
//!   deserialize into `SubcliJobMeta` and re-serialize to a
//!   canonically-equal JSON value.
//! - `CODINGHUB_SUBCLI_NODE_STATUS_JSON`: a file containing captured
//!   legacy `node scripts/subcli.mjs status --json --all` output;
//!   the Rust `handle_status` output is compared field-by-field
//!   against it (C1408 #6): every top-level and per-job key on
//!   either side must match, except the explicit whitelist below
//!   (live pane/pid probes, probe-enriched tmux coords, enrich
//!   defaults, DTO default fill-ins, corrupt-only listings), each
//!   printed with its reason.
//!   (Capturing is done host-side with an isolated projects file;
//!   this crate must not shell out to the legacy script itself.)

use codinghub_rpc_types::subcli::SubcliJobMeta;
use codinghub_subcli::jobs::{VerifiedCaller, handle_status, parse_roster_content};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> =
                map.iter().map(|(k, v)| (k.clone(), canonical(v))).collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(
                entries
                    .into_iter()
                    .collect::<serde_json::Map<String, Value>>(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Every key present in the original record must survive with an
/// identical value after DTO round-trip (the DTO may add its
/// default-valued fields for keys the record omitted — that is
/// normalization, not data loss).
fn assert_original_fields_preserved(original: &Value, reserialized: &Value, label: &str) {
    let original_obj = original.as_object().expect("meta object");
    let reserialized_obj = reserialized.as_object().expect("meta object");
    for (key, value) in original_obj {
        match reserialized_obj.get(key) {
            Some(got) if canonical(got) == canonical(value) => {}
            Some(got) => panic!("{label}: field {key} changed: {value} -> {got}"),
            None => panic!("{label}: field {key} dropped"),
        }
    }
}

#[test]
fn synthetic_meta_fixtures_roundtrip_lossless() {
    // The full fixture carries every DTO field: exact equality holds.
    let text = std::fs::read_to_string(fixture("meta-sample-full.json")).unwrap();
    let original: Value = serde_json::from_str(&text).unwrap();
    let meta: SubcliJobMeta = serde_json::from_str(&text).unwrap();
    let reserialized = serde_json::to_value(&meta).unwrap();
    assert_eq!(
        canonical(&original),
        canonical(&reserialized),
        "full fixture must round-trip exactly"
    );
    // The minimal fixture omits optional keys: originals are preserved.
    let text = std::fs::read_to_string(fixture("meta-sample-minimal.json")).unwrap();
    let original: Value = serde_json::from_str(&text).unwrap();
    let meta: SubcliJobMeta = serde_json::from_str(&text).unwrap();
    let reserialized = serde_json::to_value(&meta).unwrap();
    assert_original_fields_preserved(&original, &reserialized, "minimal fixture");
    // Unknown fields survive explicitly.
    let text = std::fs::read_to_string(fixture("meta-sample-full.json")).unwrap();
    let meta: SubcliJobMeta = serde_json::from_str(&text).unwrap();
    assert!(meta.extra.contains_key("futureUnknownField"));
    assert_eq!(meta.usage.cost.as_f64(), Some(0.75));
    assert_eq!(
        meta.checkpoint.as_ref().unwrap().as_ref().unwrap().branch,
        "main"
    );
}

#[test]
fn real_meta_parity_when_env_provided() {
    let Some(jobs_dir) = std::env::var_os("CODINGHUB_SUBCLI_PARITY_JOBS_DIR") else {
        eprintln!(
            "SKIP real parity: CODINGHUB_SUBCLI_PARITY_JOBS_DIR unset \
             (host/verifier runs this with the real jobs dir)"
        );
        return;
    };
    let jobs_dir = PathBuf::from(jobs_dir);
    let mut count = 0usize;
    let mut failures: Vec<String> = Vec::new();
    collect_meta_files(&jobs_dir, &mut |path| {
        count += 1;
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(err) => {
                failures.push(format!("{}: read {err}", path.display()));
                return;
            }
        };
        let original: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(err) => {
                failures.push(format!("{}: parse {err}", path.display()));
                return;
            }
        };
        match serde_json::from_str::<SubcliJobMeta>(&text) {
            Ok(meta) => {
                let reserialized = serde_json::to_value(&meta).unwrap();
                // Losslessness = every original field preserved
                // verbatim; DTO defaults may fill omitted keys.
                let preserved = original.as_object().is_some_and(|obj| {
                    obj.iter().all(|(key, value)| {
                        reserialized
                            .get(key)
                            .is_some_and(|got| canonical(got) == canonical(value))
                    })
                });
                if !preserved {
                    failures.push(format!("{}: roundtrip field mismatch", path.display()));
                }
            }
            Err(err) => failures.push(format!("{}: deserialize {err}", path.display())),
        }
    });
    assert!(count > 0, "parity jobs dir contained no meta.json");
    assert!(
        failures.is_empty(),
        "{count} records checked, {} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
    eprintln!("real parity: {count} meta.json records round-tripped losslessly");

    // Optional node-status comparison against a captured legacy dump.
    if let Ok(node_json_path) = std::env::var("CODINGHUB_SUBCLI_NODE_STATUS_JSON") {
        compare_with_node_status(&jobs_dir, Path::new(&node_json_path));
    }
}

fn collect_meta_files(dir: &Path, visit: &mut impl FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let meta = path.join("meta.json");
            if meta.exists() {
                visit(&meta);
            }
        }
    }
}

/// Fields allowed to differ between the captured Node dump and
/// the Rust re-run, each with its reason (C1408 #6). Everything
/// not listed here (and not a DTO default fill-in / absent≡null)
/// must match exactly, key set included.
const FIELD_WHITELIST: &[(&str, &str)] = &[
    (
        "tmuxPaneAlive",
        "live pane probe: capture-time vs compare-time liveness (no real herdr/tmux needed to run this test)",
    ),
    (
        "paneAlive",
        "live pane probe: capture-time vs compare-time liveness",
    ),
    (
        "windowAlive",
        "live pane probe: capture-time vs compare-time liveness",
    ),
    (
        "tmuxPaneMatched",
        "live pane probe: locator match depends on panes alive at compare time",
    ),
    (
        "runnerAlive",
        "live probe: runner pid liveness at compare time",
    ),
    (
        "orphaned",
        "derived from live runner/pane probes at compare time",
    ),
    (
        "displayStatus",
        "derived from live probes (orphaned) / corrupt display design",
    ),
    (
        "tmuxSocket",
        "probe-enriched tmux coords resolved from the live listing at compare time vs capture time",
    ),
    (
        "tmuxSession",
        "probe-enriched tmux coords resolved from the live listing at compare time vs capture time",
    ),
    (
        "tmuxWindow",
        "probe-enriched tmux coords resolved from the live listing at compare time vs capture time",
    ),
    (
        "tmuxPaneId",
        "probe-enriched tmux coords resolved from the live listing at compare time vs capture time",
    ),
    (
        "backend",
        "enrich defaulting: old metas without backend enrich to tmux",
    ),
    (
        "backendReason",
        "enrich defaulting of backendReason alongside backend",
    ),
    (
        "jobDir",
        "absolute jobDir path follows the root used at capture vs compare time",
    ),
    (
        "updatedAt",
        "Node-side enrichment/meta update-time field with no DTO-modelled counterpart (preserved via extra when present in meta)",
    ),
    (
        "cargoTargetBytes",
        "top-level live directory size: the cargo-target tree may change between capture and compare",
    ),
];

fn whitelist_reason(field: &str) -> Option<&'static str> {
    FIELD_WHITELIST
        .iter()
        .find(|(name, _)| *name == field)
        .map(|(_, reason)| *reason)
}

/// One field comparison: strict equality, with printed exemptions
/// only for whitelisted fields and DTO default fill-ins.
#[allow(clippy::too_many_arguments)]
fn compare_field(
    label: &str,
    field: &str,
    node: Option<&Value>,
    rust: Option<&Value>,
    meta_defaults: &serde_json::Map<String, Value>,
    mismatches: &mut Vec<String>,
    exemptions: &mut Vec<String>,
) {
    match (node, rust) {
        (Some(n), Some(r)) => {
            if canonical(n) == canonical(r) {
                return;
            }
            if let Some(reason) = whitelist_reason(field) {
                exemptions.push(format!(
                    "{label}.{field}: node={n} rust={r} [whitelist: {reason}]"
                ));
            } else {
                mismatches.push(format!("{label}.{field}: node={n} rust={r}"));
            }
        }
        (Some(n), None) | (None, Some(n)) => {
            // Absent on one side ≡ explicit null on the other
            // (legacy optional-field serialisation) — not a diff.
            if n.is_null() {
                return;
            }
            let shown = if node.is_some() {
                format!("node={n} rust=<absent>")
            } else {
                format!("node=<absent> rust={n}")
            };
            if let Some(reason) = whitelist_reason(field) {
                exemptions.push(format!("{label}.{field}: {shown} [whitelist: {reason}]"));
            } else if meta_defaults
                .get(field)
                .is_some_and(|default| canonical(default) == canonical(n))
            {
                exemptions.push(format!(
                    "{label}.{field}: {shown} [DTO default fill-in: key absent in the raw meta, Rust emits the DTO default]"
                ));
            } else {
                mismatches.push(format!("{label}.{field}: {shown}"));
            }
        }
        (None, None) => {}
    }
}

fn compare_job_objects(
    label: &str,
    node_job: &Value,
    rust_job: &Value,
    meta_defaults: &serde_json::Map<String, Value>,
    mismatches: &mut Vec<String>,
    exemptions: &mut Vec<String>,
) {
    let node_obj = node_job.as_object().cloned().unwrap_or_default();
    let rust_obj = rust_job.as_object().cloned().unwrap_or_default();
    let keys: BTreeSet<String> = node_obj
        .keys()
        .chain(rust_obj.keys())
        .cloned()
        .collect();
    for field in &keys {
        compare_field(
            label,
            field,
            node_obj.get(field),
            rust_obj.get(field),
            meta_defaults,
            mismatches,
            exemptions,
        );
    }
}

fn compare_with_node_status(jobs_dir: &Path, node_json_path: &Path) {
    // jobs_dir = <root>/work/subcli/jobs
    let root = jobs_dir
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("jobs dir must be <root>/work/subcli/jobs")
        .to_path_buf();
    let node_text = std::fs::read_to_string(node_json_path).unwrap();
    let node_value: Value = serde_json::from_str(&node_text).unwrap();
    let node_jobs = node_value
        .get("jobs")
        .and_then(Value::as_array)
        .expect("node status dump must contain jobs[]");
    let roster = parse_roster_content("mode: M\n");
    let caller = VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: true,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: PathBuf::new(),
        project_root: None,
        is_external: false,
        source: "test".to_string(),
        pid: None,
        lang: None,
    };
    let env: BTreeMap<String, String> = BTreeMap::new();
    let rust_status = handle_status(&root, &roster, Some(&caller), &env, None, true).unwrap();
    let rust_value = serde_json::to_value(&rust_status).unwrap();
    let rust_jobs = rust_value["jobs"].as_array().expect("rust jobs[]");
    let meta_defaults = serde_json::to_value(SubcliJobMeta::default())
        .unwrap()
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut mismatches: Vec<String> = Vec::new();
    let mut exemptions: Vec<String> = Vec::new();

    // Top level: every key on either side (jobs[] compared per-job
    // below; cargoTargetBytes is whitelisted as a live fs size).
    let node_top = node_value.as_object().cloned().unwrap_or_default();
    let rust_top = rust_value.as_object().cloned().unwrap_or_default();
    let top_keys: BTreeSet<&String> = node_top
        .keys()
        .chain(rust_top.keys())
        .filter(|k| k.as_str() != "jobs")
        .collect();
    for field in top_keys {
        compare_field(
            "<top>",
            field,
            node_top.get(field),
            rust_top.get(field),
            &meta_defaults,
            &mut mismatches,
            &mut exemptions,
        );
    }

    // Per job: every top-level task field (union of keys) strictly.
    let mut node_ids: BTreeSet<String> = BTreeSet::new();
    for node_job in node_jobs {
        let job_id = node_job["job"].as_str().unwrap_or("").to_string();
        node_ids.insert(job_id.clone());
        let Some(rust_job) = rust_jobs.iter().find(|j| j["job"].as_str() == Some(job_id.as_str()))
        else {
            mismatches.push(format!("{job_id}: missing in rust status"));
            continue;
        };
        compare_job_objects(
            &job_id,
            node_job,
            rust_job,
            &meta_defaults,
            &mut mismatches,
            &mut exemptions,
        );
    }
    // Rust-only jobs: corrupt-meta listings are intentional
    // (C1408 #2 — Node's legacy dump silently dropped them);
    // anything else extra is a real mismatch.
    for rust_job in rust_jobs {
        let job_id = rust_job["job"].as_str().unwrap_or("");
        if node_ids.contains(job_id) {
            continue;
        }
        if rust_job["status"].as_str() == Some("corrupt") {
            exemptions.push(format!(
                "{job_id}: rust-only corrupt listing [corrupt meta design: status lists meta-unreadable jobs that the legacy dump dropped]"
            ));
        } else {
            mismatches.push(format!("{job_id}: present in rust status only"));
        }
    }
    for exemption in &exemptions {
        eprintln!("node-status parity exemption: {exemption}");
    }
    assert!(
        mismatches.is_empty(),
        "{} full-field mismatches ({} whitelisted exemptions printed above):\n{}",
        mismatches.len(),
        exemptions.len(),
        mismatches.join("\n")
    );
    eprintln!(
        "node-status parity: {} jobs compared full-field, {} whitelisted exemptions, all other fields identical",
        node_jobs.len(),
        exemptions.len()
    );
}

#[test]
fn real_roster_spawn_selection_when_env_provided() {
    let Ok(dir) = std::env::var("CODINGHUB_REAL_ROSTER_DIR") else {
        return;
    };
    let make_seat = |seat: &str, pos: &str, hc: &str| VerifiedCaller {
        seat: Some(seat.to_string()),
        position: Some(pos.to_string()),
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: Some(hc.to_string()),
        cwd: PathBuf::from("/tmp"),
        project_root: None,
        is_external: false,
        source: "test".to_string(),
        pid: None,
        lang: None,
    };
    let make_human = || VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: true,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: PathBuf::from("/tmp"),
        project_root: None,
        is_external: false,
        source: "test".to_string(),
        pid: None,
        lang: None,
    };
    let dir = PathBuf::from(dir);
    let mut out = serde_json::Map::new();
    let mut roster_files: Vec<String> = std::fs::read_dir(&dir)
        .expect("read real roster dir")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("roster-") && n.ends_with(".md"))
        .collect();
    roster_files.sort();
    assert!(!roster_files.is_empty(), "expected at least one roster-*.md in {}", dir.display());
    for file in roster_files {
        let text = std::fs::read_to_string(dir.join(&file)).expect("read real roster copy");
        let roster = parse_roster_content(&text);
        let mut results = serde_json::Map::new();
        let cases: Vec<(&str, VerifiedCaller, codinghub_subcli::jobs::SelectRowOpts)> = vec![
            (
                "leader_auto",
                make_seat("leader", "leader", "leader"),
                Default::default(),
            ),
            (
                "supervisor_auto",
                make_seat("supervisor", "supervisor", "codex-1"),
                Default::default(),
            ),
            (
                "supervisor2_auto",
                make_seat("supervisor2", "supervisor", "supervisor2"),
                Default::default(),
            ),
            (
                "human_parent_supervisor",
                make_human(),
                codinghub_subcli::jobs::SelectRowOpts {
                    parent: Some("supervisor".into()),
                    subcli: None,
                },
            ),
            (
                "human_parent_leader_subcli3",
                make_human(),
                codinghub_subcli::jobs::SelectRowOpts {
                    parent: Some("leader".into()),
                    subcli: Some("subcli3".into()),
                },
            ),
        ];
        for (label, caller, opts) in cases {
            let val = match codinghub_subcli::jobs::select_subcli_row_for_spawn(
                &roster,
                Some(&caller),
                &opts,
            ) {
                Ok(sel) => serde_json::json!({
                    "ok": true,
                    "subcli": sel.row.name,
                    "parentName": sel.row.parent_name,
                    "parentTerm": sel.row.parent_term,
                }),
                Err(e) => serde_json::json!({
                    "ok": false,
                    "exitCode": e.exit_code,
                }),
            };
            results.insert(label.to_string(), val);
        }
        out.insert(file.to_string(), Value::Object(results));
    }
    eprintln!(
        "RUST_ROSTER_SELECT={}",
        serde_json::to_string(&Value::Object(out)).unwrap()
    );
}
