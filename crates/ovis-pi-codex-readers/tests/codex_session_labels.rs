//! Edge-case integration tests for `codex_session_labels` (>= 6 cases).

use std::collections::HashSet;

use indexmap::IndexMap;
use ovis_pi_codex_readers::codex_session_labels::{
    CodexLabelLimits, CodexStoredLabel, CodexThreadsStore, InMemoryThreadsStore, RawThreadLabelRow,
    build_stored_labels_sql, codex_indexed_names, codex_stored_labels,
};
use ovis_pi_codex_readers::{Error, Result};
use serde_json::{Value, json};

fn row(pairs: &[(&str, Value)]) -> IndexMap<String, Value> {
    let mut map = IndexMap::new();
    for (k, v) in pairs {
        map.insert((*k).to_string(), v.clone());
    }
    map
}

#[test]
fn codex_indexed_names_last_entry_wins_lowercases_id_and_skips_malformed_lines() {
    let lines = [
        r#"{"id":"AbC-1","thread_name":"Initial"}"#,
        "not json at all",
        r#"{"id":123,"thread_name":"ignored"}"#,
        r#"{"id":"abc-1","thread_name":"Renamed"}"#,
        r#"{"id":"DEF-2","thread_name":"Second"}"#,
        r#"{"id":"def-2","thread_name":""}"#,
    ];
    let names = codex_indexed_names(&lines);
    assert_eq!(names.len(), 2);
    assert_eq!(names.get("abc-1").map(String::as_str), Some("Renamed"));
    assert_eq!(names.get("def-2").map(String::as_str), Some(""));
}

#[test]
fn codex_stored_labels_returns_empty_for_empty_ids_or_missing_id_column() {
    let store = InMemoryThreadsStore::new(
        vec!["name".to_string(), "first_user_message".to_string()],
        vec![row(&[("name", json!("A"))])],
    );
    let limits = CodexLabelLimits {
        title: 20,
        message: 40,
    };
    assert!(codex_stored_labels(&store, &[], limits).unwrap().is_empty());
    assert!(
        codex_stored_labels(&store, &["t1".to_string()], limits)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn codex_stored_labels_prefers_name_over_title_when_name_column_exists() {
    let store = InMemoryThreadsStore::new(
        vec![
            "id".to_string(),
            "name".to_string(),
            "title".to_string(),
            "first_user_message".to_string(),
        ],
        vec![row(&[
            ("id", json!("ThReAd-1")),
            ("name", json!("My Saved Name")),
            ("title", json!("Prompt preview title")),
            ("first_user_message", json!("Hello world message")),
        ])],
    );
    let labels = codex_stored_labels(
        &store,
        &["thread-1".to_string()],
        CodexLabelLimits {
            title: 8,
            message: 11,
        },
    )
    .unwrap();
    assert_eq!(
        labels.get("thread-1"),
        Some(&CodexStoredLabel {
            name: Some("My Saved".to_string()),
            legacy_title: None,
            first_message: Some("Hello world".to_string()),
        })
    );
}

#[test]
fn codex_stored_labels_uses_legacy_title_when_name_column_absent() {
    let store = InMemoryThreadsStore::new(
        vec!["id".to_string(), "title".to_string()],
        vec![row(&[
            ("id", json!("OLD-1")),
            ("title", json!("Legacy Title Here")),
        ])],
    );
    let labels = codex_stored_labels(
        &store,
        &["old-1".to_string()],
        CodexLabelLimits {
            title: 6,
            message: 10,
        },
    )
    .unwrap();
    assert_eq!(
        labels.get("old-1"),
        Some(&CodexStoredLabel {
            name: None,
            legacy_title: Some("Legacy".to_string()),
            first_message: None,
        })
    );
}

#[test]
fn codex_stored_labels_ignores_non_text_values_and_enforces_limit() {
    let store = InMemoryThreadsStore::new(
        vec![
            "id".to_string(),
            "name".to_string(),
            "first_user_message".to_string(),
        ],
        vec![
            row(&[
                ("id", json!("t1")),
                ("name", json!(42)),
                ("first_user_message", json!(true)),
            ]),
            row(&[
                ("id", json!("t1")),
                ("name", json!("second-row-ignored-by-limit")),
                ("first_user_message", json!("msg")),
            ]),
        ],
    );
    let labels = codex_stored_labels(
        &store,
        &["t1".to_string()],
        CodexLabelLimits {
            title: 50,
            message: 50,
        },
    )
    .unwrap();
    assert_eq!(
        labels.get("t1"),
        Some(&CodexStoredLabel {
            name: None,
            legacy_title: None,
            first_message: None,
        })
    );
}

#[test]
fn build_stored_labels_sql_and_upstream_error_propagation() {
    let cols: HashSet<String> = ["id", "title", "first_user_message"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let sql = build_stored_labels_sql(
        &cols,
        2,
        CodexLabelLimits {
            title: 32,
            message: 64,
        },
    )
    .unwrap();
    assert!(sql.contains("NULL AS name"));
    assert!(
        sql.contains(
            "CASE WHEN typeof(title) = 'text' THEN substr(title, 1, 32) END AS legacyTitle"
        )
    );
    assert!(sql.contains("CASE WHEN typeof(first_user_message) = 'text' THEN substr(first_user_message, 1, 64) END AS firstMessage"));
    assert!(sql.contains("IN (?, ?) LIMIT 2"));

    struct FailingStore;
    impl CodexThreadsStore for FailingStore {
        fn table_columns(&self) -> Result<Vec<String>> {
            Err(Error::Upstream("sqlite busy".to_string()))
        }
        fn query_threads(&self, _sql: &str, _ids: &[String]) -> Result<Vec<RawThreadLabelRow>> {
            Ok(Vec::new())
        }
    }
    let err = codex_stored_labels(
        &FailingStore,
        &["t1".to_string()],
        CodexLabelLimits {
            title: 10,
            message: 10,
        },
    )
    .unwrap_err();
    assert!(matches!(err, Error::Upstream(_)));
}
