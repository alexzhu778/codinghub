//! Embeds `initializer/package.json`'s `version` into `codinghub-cli` at
//! compile time so `codinghub version` never falls back to crate `0.1.0`.

use std::fs;
use std::path::PathBuf;

fn extract_version(json_text: &str) -> Option<String> {
    // Minimal dependency-free parser for top-level `"version": "..."` in
    // `initializer/package.json` (build scripts don't pull serde_json).
    let idx = json_text.find("\"version\"")?;
    let rest = json_text.get(idx + "\"version\"".len()..)?;
    let colon = rest.find(':')?;
    let after_colon = rest.get(colon + 1..)?.trim_start();
    let quoted = after_colon.strip_prefix('"')?;
    let end = quoted.find('"')?;
    let version = quoted.get(..end)?.trim();
    if version.is_empty() {
        None
    } else {
        Some(version.to_string())
    }
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let pkg_path = manifest_dir.join("../../initializer/package.json");
    println!("cargo:rerun-if-changed={}", pkg_path.display());

    let text = fs::read_to_string(&pkg_path).unwrap_or_else(|e| {
        panic!("failed to read {}: {e}", pkg_path.display());
    });
    let version = extract_version(&text).unwrap_or_else(|| {
        panic!("missing or invalid \"version\" field in {}", pkg_path.display());
    });
    println!("cargo:rustc-env=CODINGHUB_CLI_VERSION={version}");
}
