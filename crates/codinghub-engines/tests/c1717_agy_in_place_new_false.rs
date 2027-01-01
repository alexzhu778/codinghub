//! C1717: agy must no longer advertise in-place `/new` support.

use codinghub_engines::load_engine_capabilities;
use serde_json::Value;
use std::path::Path;

fn repo_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("resolve repo root")
}

#[test]
fn agy_in_place_new_is_false_in_capabilities_json_and_toml() {
    let catalog = load_engine_capabilities(None);
    let agy = catalog.get("agy").expect("agy in bundled capability catalog");
    assert!(
        !agy.in_place_rotate,
        "load_engine_capabilities(None)['agy'].in_place_rotate must be false"
    );

    let root = repo_root();

    let engines_json = std::fs::read_to_string(root.join("scripts/engines.json"))
        .expect("read scripts/engines.json");
    let parsed: Value = serde_json::from_str(&engines_json).expect("parse scripts/engines.json");
    let json_flag = parsed
        .pointer("/engines/agy/rotate/supportsInPlaceNew")
        .and_then(Value::as_bool);
    assert_eq!(
        json_flag,
        Some(false),
        "scripts/engines.json engines.agy.rotate.supportsInPlaceNew must be false"
    );

    let agy_toml = std::fs::read_to_string(root.join("config/agents/agy.toml"))
        .expect("read config/agents/agy.toml");
    let values: Vec<&str> = agy_toml
        .lines()
        .filter_map(|line| {
            let code = line.split('#').next().unwrap_or("").trim();
            code.strip_prefix("supportsInPlaceNew")
                .map(|rest| rest.trim().trim_start_matches('=').trim())
        })
        .collect();
    assert_eq!(
        values,
        vec!["false"],
        "config/agents/agy.toml must declare supportsInPlaceNew = false"
    );
}
