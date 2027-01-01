//! Repeatable read-only round-trip check over real on-disk records.
//!
//! Set `CODINGHUB_ROUNDTRIP_PROJECTS` to a colon-separated list of project
//! roots to enforce the strict contract: every scanned file must parse
//! into its typed DTO and re-serialize to a `serde_json::Value` deeply
//! equal to the original (0 parse errors, 0 diffs, 0 lost fields).
//!
//! When the variable is unset the test prints a hint and passes without
//! scanning, so plain `cargo test` stays hermetic. Optionally point
//! `CODINGHUB_ROUNDTRIP_PROJECTS_FILE` at a projects registry file to also
//! check it as [`ProjectsFile`].
//!
//! Privacy rule: failures report only the relative file category, the
//! field path, and the JSON type classes involved — never field values,
//! letter bodies, summaries, or credentials. Files are only ever read.

use codinghub_rpc_types::{
    CoreIdempotencyFile, LetterStateFile, MailLogIndexFile, MailRecord, MailStashMeta,
    MailStuckLedger, ProjectsFile, RotateLock, RotateOverlimitFile, ScheduleFile,
    SeatRuntimeFile, SubcliJobMeta, SubcliKickoffFile,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Per-category statistics gathered while scanning.
#[derive(Debug, Default)]
struct Stats {
    scanned: usize,
    passed: usize,
    parse_failures: usize,
    diff_failures: usize,
    fields: BTreeSet<String>,
}

impl Stats {
    fn failed(&self) -> usize {
        self.parse_failures + self.diff_failures
    }
}

/// JSON type class label (type only, never the value).
fn type_class(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_f64() {
                "number(float)"
            } else {
                "number(int)"
            }
        }
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Collects object key names under `value` (names only). Map-entry keys
/// that embed coordination ids (they contain a NUL separator) are skipped
/// so the printed field-name set stays free of record identifiers.
fn collect_keys(value: &Value, into: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if !key.contains('\0') && key.len() <= 64 {
                    into.insert(key.clone());
                }
                collect_keys(child, into);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_keys(item, into);
            }
        }
        _ => {}
    }
}

/// Returns the first deep difference between `orig` and `rt` as
/// `"<path>: orig=<type> rt=<type>"` (types only), or `None` when equal.
fn first_diff(orig: &Value, rt: &Value, path: &str) -> Option<String> {
    match (orig, rt) {
        (Value::Object(a), Value::Object(b)) => {
            for (key, a_child) in a {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match b.get(key) {
                    None => {
                        return Some(format!(
                            "{child_path}: orig={} rt=missing",
                            type_class(a_child)
                        ));
                    }
                    Some(b_child) => {
                        if let Some(diff) = first_diff(a_child, b_child, &child_path) {
                            return Some(diff);
                        }
                    }
                }
            }
            for key in b.keys() {
                if !a.contains_key(key) {
                    let child_path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    return Some(format!(
                        "{child_path}: orig=missing rt={}",
                        type_class(&b[key])
                    ));
                }
            }
            None
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                return Some(format!("{path}[]: orig=array(len) rt=array(len)"));
            }
            for (i, (a_child, b_child)) in a.iter().zip(b.iter()).enumerate() {
                let child_path = format!("{path}[{i}]");
                if let Some(diff) = first_diff(a_child, b_child, &child_path) {
                    return Some(diff);
                }
            }
            None
        }
        _ => {
            if orig == rt {
                None
            } else {
                Some(format!(
                    "{}: orig={} rt={}",
                    if path.is_empty() { "<root>" } else { path },
                    type_class(orig),
                    type_class(rt)
                ))
            }
        }
    }
}

/// Checks one file's text against type `T`, updating `stats`.
/// Error reporting is deliberately value-free: parse failures report only
/// the serde error class (`data`/`syntax`), diffs report field path and
/// JSON type classes.
fn check_text<T>(category: &str, rel_label: &str, text: &str, stats: &mut Stats)
where
    T: DeserializeOwned + Serialize,
{
    stats.scanned += 1;
    let orig: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            stats.parse_failures += 1;
            eprintln!(
                "FAIL[{category}] {rel_label}: json_parse_error({})",
                if e.is_syntax() {
                    "syntax"
                } else if e.is_data() {
                    "data"
                } else {
                    "other"
                }
            );
            return;
        }
    };
    collect_keys(&orig, &mut stats.fields);
    let typed: T = match serde_json::from_value(orig.clone()) {
        Ok(v) => v,
        Err(e) => {
            stats.parse_failures += 1;
            eprintln!(
                "FAIL[{category}] {rel_label}: typed_parse_error({})",
                if e.is_syntax() {
                    "syntax"
                } else if e.is_data() {
                    "data"
                } else {
                    "other"
                }
            );
            return;
        }
    };
    let rt = match serde_json::to_value(&typed) {
        Ok(v) => v,
        Err(_) => {
            stats.diff_failures += 1;
            eprintln!("FAIL[{category}] {rel_label}: serialize_error");
            return;
        }
    };
    if rt == orig {
        stats.passed += 1;
    } else {
        stats.diff_failures += 1;
        let detail = first_diff(&orig, &rt, "").unwrap_or_else(|| "<root>: mismatch".to_string());
        eprintln!("FAIL[{category}] {rel_label}: {detail}");
    }
}

/// Checks one file on disk (read-only) against type `T`.
fn check_file<T>(category: &str, root: &Path, file: &Path, stats: &mut Stats)
where
    T: DeserializeOwned + Serialize,
{
    let rel_label = file
        .strip_prefix(root)
        .unwrap_or(file)
        .display()
        .to_string();
    match std::fs::read_to_string(file) {
        Ok(text) => check_text::<T>(category, &rel_label, &text, stats),
        Err(_) => {
            stats.scanned += 1;
            stats.parse_failures += 1;
            eprintln!("FAIL[{category}] {rel_label}: read_error");
        }
    }
}

/// Lists `*.json` files directly inside `dir`, sorted (empty when absent).
fn json_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map(|e| e == "json").unwrap_or(false) && path.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Checks mail log state JSON files (`.letter-state.json`, `.mail-log-index.json`,
/// and any other `*.json` under a `log/` directory).
fn check_mail_log_dir(log_dir: &Path, root: &Path, all: &mut BTreeMap<&'static str, Stats>) {
    for file in json_files(log_dir) {
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.contains("letter-state") {
            check_file::<LetterStateFile>(
                "mail-log-letter-state",
                root,
                &file,
                all.entry("mail-log-letter-state").or_default(),
            );
        } else if name.contains("mail-log-index") {
            check_file::<MailLogIndexFile>(
                "mail-log-index",
                root,
                &file,
                all.entry("mail-log-index").or_default(),
            );
        } else {
            check_file::<Value>(
                "mail-log-other",
                root,
                &file,
                all.entry("mail-log-other").or_default(),
            );
        }
    }
}

/// Lists immediate subdirectories of `dir`, sorted (empty when absent).
fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn roundtrip_real_data() {
    let Some(raw_projects) = std::env::var_os("CODINGHUB_ROUNDTRIP_PROJECTS") else {
        if Path::new("/home/user/project/codinghub").exists() {
            eprintln!(
                "hint: set CODINGHUB_ROUNDTRIP_PROJECTS=<project>[:<project>...] \
                 to run the strict real-data round trip"
            );
        }
        return;
    };
    let projects: Vec<PathBuf> = std::env::split_paths(&raw_projects).collect();
    assert!(
        !projects.is_empty(),
        "CODINGHUB_ROUNDTRIP_PROJECTS is set but contains no project path"
    );

    let mut all: BTreeMap<&'static str, Stats> = BTreeMap::new();

    for root in &projects {
        // work/mail/<role>/{queue,delivered,dead}/*.json -> MailRecord
        for role_dir in subdirs(&root.join("work/mail")) {
            let role_name = role_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if role_name.starts_with('.') {
                continue;
            }
            for bucket in ["queue", "delivered", "dead"] {
                for file in json_files(&role_dir.join(bucket)) {
                    check_file::<MailRecord>("mail", root, &file, all.entry("mail").or_default());
                }
            }
            // work/mail/<role>/.stash/*.json -> MailStashMeta
            for file in json_files(&role_dir.join(".stash")) {
                check_file::<MailStashMeta>(
                    "mail-stash",
                    root,
                    &file,
                    all.entry("mail-stash").or_default(),
                );
            }
            // work/mail/<role>/log/*.json -> LetterStateFile / MailLogIndexFile
            check_mail_log_dir(&role_dir.join("log"), root, &mut all);
        }
        // work/mail/log/*.json (if present directly under work/mail/log/)
        check_mail_log_dir(&root.join("work/mail/log"), root, &mut all);

        // Single-file runtime/status records.
        let singles: &[(&'static str, &str)] = &[
            ("schedules", "work/runtime/schedules.json"),
            ("core-idempotency", "work/runtime/core-idempotency.json"),
            ("seat-runtime", "work/runtime/seat-runtime.json"),
            ("subcli-kickoff", "work/runtime/subcli-kickoff.json"),
            ("rotate-overlimit", "work/runtime/rotate-overlimit.json"),
            ("mail-stuck", "work/status/mail-stuck.json"),
        ];
        for (category, rel) in singles {
            let file = root.join(rel);
            if !file.is_file() {
                continue;
            }
            let stats = all.entry(category).or_default();
            match *category {
                "schedules" => check_file::<ScheduleFile>(category, root, &file, stats),
                "core-idempotency" => {
                    check_file::<CoreIdempotencyFile>(category, root, &file, stats)
                }
                "seat-runtime" => check_file::<SeatRuntimeFile>(category, root, &file, stats),
                "subcli-kickoff" => check_file::<SubcliKickoffFile>(category, root, &file, stats),
                "rotate-overlimit" => {
                    check_file::<RotateOverlimitFile>(category, root, &file, stats)
                }
                "mail-stuck" => check_file::<MailStuckLedger>(category, root, &file, stats),
                _ => unreachable!("closed category list"),
            }
        }

        // work/subcli/jobs/*/meta.json -> SubcliJobMeta
        for job_dir in subdirs(&root.join("work/subcli/jobs")) {
            let file = job_dir.join("meta.json");
            if file.is_file() {
                check_file::<SubcliJobMeta>(
                    "subcli-meta",
                    root,
                    &file,
                    all.entry("subcli-meta").or_default(),
                );
            }
        }

        // work/handoffs/*/.rotate.lock -> RotateLock (when present)
        for role_dir in subdirs(&root.join("work/handoffs")) {
            let file = role_dir.join(".rotate.lock");
            if file.is_file() {
                check_file::<RotateLock>(
                    "rotate-lock",
                    root,
                    &file,
                    all.entry("rotate-lock").or_default(),
                );
            }
        }
    }

    // Optional standalone projects registry file.
    if let Some(projects_file) = std::env::var_os("CODINGHUB_ROUNDTRIP_PROJECTS_FILE") {
        let path = PathBuf::from(projects_file);
        if path.is_file() {
            let stats = all.entry("projects-file").or_default();
            // Anchor-relative label is the file name only (no host paths leak
            // beyond what the operator themselves configured).
            let label = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "projects-file".to_string());
            match std::fs::read_to_string(&path) {
                Ok(text) => check_text::<ProjectsFile>("projects-file", &label, &text, stats),
                Err(_) => {
                    stats.scanned += 1;
                    stats.parse_failures += 1;
                    eprintln!("FAIL[projects-file] {label}: read_error");
                }
            }
        }
    }

    // Summary (counts and field-name sets only; zero values printed).
    let mut total_scanned = 0usize;
    let mut total_failed = 0usize;
    for (category, stats) in &all {
        total_scanned += stats.scanned;
        total_failed += stats.failed();
        eprintln!(
            "SUMMARY[{category}] scanned={} passed={} parse_failures={} diff_failures={} fields={}",
            stats.scanned,
            stats.passed,
            stats.parse_failures,
            stats.diff_failures,
            stats.fields.len()
        );
        let names: Vec<&str> = stats.fields.iter().map(String::as_str).collect();
        eprintln!("SUMMARY[{category}] field_names={}", names.join(","));
    }
    eprintln!(
        "SUMMARY[total] files={} failed={}",
        total_scanned, total_failed
    );

    assert!(
        total_scanned > 0,
        "no files were scanned; check project paths"
    );
    let parse_failures: usize = all.values().map(|s| s.parse_failures).sum();
    assert_eq!(
        parse_failures, 0,
        "real-data round trip had parse failures (see FAIL lines above)"
    );
    assert_eq!(total_failed, 0, "real-data round trip had diff failures");
}
