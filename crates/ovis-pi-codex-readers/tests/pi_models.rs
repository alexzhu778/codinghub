//! Edge-case integration tests for `pi_models` (>= 6 cases).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_pi_codex_readers::Error;
use ovis_pi_codex_readers::pi_models::{
    PiModelsCache, catalog_version, parse_jsonc, pi_agent_dir, pi_catalog_version,
    read_regular_text,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("ovis-{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn parse_jsonc_handles_bom_line_comments_trailing_commas_and_preserves_strings() {
    let raw = "\u{FEFF}{\n  // leading comment\n  \"url\": \"https://example.com//not-a-comment, }\",\n  \"items\": [1, 2, ],\n}\n";
    let val = parse_jsonc(raw).unwrap();
    assert_eq!(val["url"], "https://example.com//not-a-comment, }");
    assert_eq!(val["items"][0], 1);
    assert_eq!(val["items"][1], 2);

    assert!(matches!(
        parse_jsonc("{ broken").unwrap_err(),
        Error::InvalidFormat(_)
    ));
}

#[test]
fn models_json_applies_model_overrides_and_does_not_inherit_provider_context_window() {
    let dir = TempDir::new("pi-models-overrides");
    fs::write(
        dir.join("models.json"),
        r#"{
            "providers": {
                "acme": {
                    "contextWindow": 32000,
                    "models": [
                        null,
                        "bad-entry",
                        { "id": "m-plain", "contextWindow": 128000 },
                        { "id": "m-overridden", "contextWindow": 128000 },
                        { "id": "m-no-window" }
                    ],
                    "modelOverrides": {
                        "m-overridden": { "contextWindow": 256000 },
                        "m-override-only": { "contextWindow": 512000 },
                        "m-rename-only": { "name": "Renamed" }
                    }
                }
            }
        }"#,
    )
    .unwrap();

    let mut cache = PiModelsCache::new();
    assert_eq!(
        cache.context_window("m-plain", Some("acme"), dir.path()),
        Some(128000.0)
    );
    assert_eq!(
        cache.context_window("m-overridden", Some("acme"), dir.path()),
        Some(256000.0)
    );
    assert_eq!(
        cache.context_window("m-no-window", Some("acme"), dir.path()),
        None
    );
    assert_eq!(
        cache.context_window("m-override-only", Some("acme"), dir.path()),
        Some(512000.0)
    );
    assert_eq!(
        cache.context_window("m-rename-only", Some("acme"), dir.path()),
        None
    );
    assert_eq!(cache.context_window("m-plain", None, dir.path()), None);
}

#[test]
fn models_json_null_window_shadows_later_catalogs_while_fallback_resolves_other_models() {
    let dir = TempDir::new("pi-models-shadow");
    fs::write(
        dir.join("models.json"),
        r#"{
            "providers": {
                "commandcode": {
                    "models": [
                        { "id": "shadowed-model" }
                    ]
                }
            }
        }"#,
    )
    .unwrap();
    fs::write(
        dir.join("commandcode-models.json"),
        r#"{
            "models": [
                { "id": "shadowed-model", "contextWindow": 200000 },
                { "id": "cc-model", "contextWindow": 160000 }
            ]
        }"#,
    )
    .unwrap();
    fs::write(
        dir.join("models-store.json"),
        r#"{
            "openai": {
                "models": [
                    { "id": "gpt-5", "contextWindow": 400000 },
                    { "id": "zero-win", "contextWindow": 0 }
                ]
            }
        }"#,
    )
    .unwrap();

    let mut cache = PiModelsCache::new();
    // Defined in models.json without window -> stays None, does not fall back to commandcode-models.json
    assert_eq!(
        cache.context_window("shadowed-model", Some("commandcode"), dir.path()),
        None
    );
    // Not in models.json -> resolves from commandcode-models.json
    assert_eq!(
        cache.context_window("cc-model", Some("commandcode"), dir.path()),
        Some(160000.0)
    );
    // Resolves from models-store.json for exact provider only
    assert_eq!(
        cache.context_window("gpt-5", Some("openai"), dir.path()),
        Some(400000.0)
    );
    assert_eq!(
        cache.context_window("gpt-5", Some("other"), dir.path()),
        None
    );
    assert_eq!(
        cache.context_window("zero-win", Some("openai"), dir.path()),
        None
    );
}

#[test]
fn pi_agent_dir_expands_tilde_and_defaults_to_dot_pi_agent() {
    let home = Path::new("/home/tester");
    assert_eq!(
        pi_agent_dir(None, home),
        PathBuf::from("/home/tester/.pi/agent")
    );
    assert_eq!(
        pi_agent_dir(Some(""), home),
        PathBuf::from("/home/tester/.pi/agent")
    );
    assert_eq!(pi_agent_dir(Some("~"), home), PathBuf::from("/home/tester"));
    assert_eq!(
        pi_agent_dir(Some("~/custom/pi"), home),
        PathBuf::from("/home/tester/custom/pi")
    );
    assert_eq!(
        pi_agent_dir(Some("/opt/pi"), home),
        PathBuf::from("/opt/pi")
    );
}

#[test]
fn catalog_version_and_cache_invalidation_track_file_edits() {
    let dir = TempDir::new("pi-models-version");
    assert_eq!(pi_catalog_version(dir.path()), "-|-|-");

    let models_path = dir.join("models.json");
    fs::write(
        &models_path,
        r#"{ "providers": { "p": { "models": [{ "id": "m", "contextWindow": 1000 }] } } }"#,
    )
    .unwrap();
    let v1 = catalog_version(&models_path);
    assert_ne!(v1, "-");

    let mut cache = PiModelsCache::new();
    assert_eq!(
        cache.context_window("m", Some("p"), dir.path()),
        Some(1000.0)
    );

    // Edit file with different size so signature changes immediately
    fs::write(
        &models_path,
        r#"{ "providers": { "p": { "models": [{ "id": "m", "contextWindow": 200000 }] } } }"#,
    )
    .unwrap();
    let v2 = catalog_version(&models_path);
    assert_ne!(v1, v2);
    assert_eq!(
        cache.context_window("m", Some("p"), dir.path()),
        Some(200000.0)
    );

    cache.forget_all();
    assert_eq!(
        cache.context_window("m", Some("p"), dir.path()),
        Some(200000.0)
    );
}

#[test]
fn read_regular_text_rejects_empty_path_directory_missing_file_and_oversized_file() {
    let dir = TempDir::new("pi-models-read");
    assert!(matches!(
        read_regular_text(Path::new("")).unwrap_err(),
        Error::InvalidArgument(_)
    ));
    assert!(matches!(
        read_regular_text(dir.path()).unwrap_err(),
        Error::InvalidFormat(_)
    ));
    assert!(matches!(
        read_regular_text(&dir.join("absent.json")).unwrap_err(),
        Error::Io { .. }
    ));

    let huge = dir.join("huge.json");
    fs::write(&huge, vec![b' '; 4 * 1024 * 1024 + 1]).unwrap();
    assert!(matches!(
        read_regular_text(&huge).unwrap_err(),
        Error::BudgetExceeded(_)
    ));
}
