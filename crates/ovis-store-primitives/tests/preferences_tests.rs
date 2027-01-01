use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use indexmap::IndexMap;
use ovis_store_primitives::{
    DefaultStateDocumentOps, MAX_MUTED_PANES, MAX_PINS, MAX_TAB_LABEL_LENGTH, MAX_TAB_LABELS,
    PreferenceStore, PreferencesChange, PreferencesHttpRequest, PreferencesHttpResponse,
    SharedPreferences, StateDocumentOps, StorePrimitivesError, handle_preferences_request,
    harness_tool_default,
};
use serde_json::{Value, json};
use tempfile::tempdir;

fn put(store: &mut PreferenceStore, body: Value) -> PreferencesHttpResponse {
    handle_preferences_request(&PreferencesHttpRequest::put(body.to_string()), store)
}

fn put_raw(store: &mut PreferenceStore, body: &str) -> PreferencesHttpResponse {
    handle_preferences_request(&PreferencesHttpRequest::put(body), store)
}

fn get(store: &mut PreferenceStore) -> Value {
    handle_preferences_request(&PreferencesHttpRequest::get(), store).body
}

fn is_hex_32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sorted_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn settings_from(val: Value) -> IndexMap<String, Value> {
    val.as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn change_settings(val: Value) -> PreferencesChange {
    PreferencesChange {
        settings: settings_from(val),
        ..Default::default()
    }
}

fn labels_from(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

fn expect_private(path: &Path) {
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[derive(Default)]
struct ControllableOps {
    blocked_tmp_prefixes: Mutex<HashSet<PathBuf>>,
    fail_rename_suffix: Mutex<Option<String>>,
}

impl ControllableOps {
    fn block(&self, dir: &Path, name: &str) -> PathBuf {
        let prefix = dir.join(format!("{name}."));
        self.blocked_tmp_prefixes
            .lock()
            .unwrap()
            .insert(prefix.clone());
        prefix
    }

    fn unblock(&self, prefix: &Path) {
        self.blocked_tmp_prefixes.lock().unwrap().remove(prefix);
    }

    fn fail_rename_ending(&self, suffix: Option<&str>) {
        *self.fail_rename_suffix.lock().unwrap() = suffix.map(str::to_string);
    }
}

impl StateDocumentOps for ControllableOps {
    fn write_exclusive_temp(&self, temp_path: &Path, text: &str) -> io::Result<()> {
        let path_str = temp_path.to_string_lossy();
        if path_str.ends_with(".tmp") {
            let blocked = self.blocked_tmp_prefixes.lock().unwrap();
            if blocked
                .iter()
                .any(|p| path_str.starts_with(p.to_string_lossy().as_ref()))
            {
                return Err(io::Error::from_raw_os_error(13)); // EACCES
            }
        }
        DefaultStateDocumentOps.write_exclusive_temp(temp_path, text)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if let Some(ref suffix) = *self.fail_rename_suffix.lock().unwrap()
            && to.to_string_lossy().ends_with(suffix)
        {
            return Err(io::Error::from_raw_os_error(5)); // EIO
        }
        DefaultStateDocumentOps.rename(from, to)
    }
}

// 1. Original: "rejects a stale whole-list write without saving, but still accepts a legacy PUT (#3261)"
#[test]
fn rejects_stale_whole_list_write_without_saving_but_accepts_legacy_put() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    store
        .set(
            PreferencesChange {
                pins: Some(vec!["pane-a".into(), "pane-b".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let first = get(&mut store);
    let second = get(&mut store);
    assert_eq!(first["revision"], second["revision"]);

    let ok = put(
        &mut store,
        json!({ "settings": {}, "pins": ["pane-a"], "expected_revision": first["revision"] }),
    );
    assert_eq!(ok.status, 200);
    let current = get(&mut store);
    assert_eq!(current["revision"], 2);
    assert_eq!(current["pins"], json!(["pane-a"]));

    let stale = json!({ "settings": {}, "pins": ["pane-a", "pane-b", "pane-c"] });
    let conflict = put(
        &mut store,
        json!({ "settings": {}, "pins": ["pane-a", "pane-b", "pane-c"], "expected_revision": second["revision"] }),
    );
    assert_eq!(conflict.status, 409);
    assert_eq!(conflict.body["error"]["code"], "revision_conflict");
    assert_eq!(conflict.body["current"], current);
    assert_eq!(get(&mut store), current);
    let reloaded = PreferenceStore::new(dir.path()).get();
    assert_eq!(reloaded.revision, 2);
    assert_eq!(reloaded.pins, Some(vec!["pane-a".into()]));

    let legacy = put(&mut store, stale);
    assert_eq!(legacy.status, 200);
    let after = get(&mut store);
    assert_eq!(after["revision"], 3);
    assert_eq!(after["pins"], json!(["pane-a", "pane-b", "pane-c"]));
}

// 2. Original: "keeps explicit Off through a legacy save and refuses a malformed replacement"
#[test]
fn keeps_explicit_off_through_legacy_save_and_refuses_malformed_replacement() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let off = json!({ "level": "off", "depth": 1, "harnesses": [] });
    assert_eq!(
        put(
            &mut store,
            json!({ "settings": { "agentHarnessTool": off } })
        )
        .status,
        200
    );
    fs::write(
        dir.path().join("preferences.json"),
        json!({ "revision": 3, "settings": { "language": "ko" } }).to_string(),
    )
    .unwrap();
    let mut restored = PreferenceStore::new(dir.path());
    assert_eq!(restored.get().settings.get("agentHarnessTool"), Some(&off));
    assert_eq!(
        put(
            &mut restored,
            json!({ "settings": { "agentHarnessTool": { "level": "start", "depth": 9, "harnesses": [] } } })
        )
        .status,
        400
    );
    restored
        .set(change_settings(json!({ "theme": "dark" })), None)
        .unwrap();
    assert_eq!(
        PreferenceStore::new(dir.path())
            .get()
            .settings
            .get("agentHarnessTool"),
        Some(&off)
    );
}

// 3. Original: "sends no id while its file is damaged, and leaves that file as it is"
#[test]
fn sends_no_id_while_its_file_is_damaged_and_leaves_it_as_is() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("preferences-id.json"), "{damaged").unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let saved = put(&mut store, json!({ "settings": {}, "pins": ["local:t1"] })).body;
    assert_eq!(saved["revision"], 1);
    assert!(saved.get("state_id").is_none());
    assert_eq!(
        fs::read_to_string(dir.path().join("preferences-id.json")).unwrap(),
        "{damaged"
    );
    assert!(PreferenceStore::new(dir.path()).get().state_id.is_none());
}

// 4. Original: "refuses a first save whose id cannot be kept, and names the folder with the next"
#[test]
fn refuses_first_save_whose_id_cannot_be_kept_and_names_folder_with_next() {
    let dir = tempdir().unwrap();
    let ops = Arc::new(ControllableOps::default());
    ops.fail_rename_ending(Some("preferences-id.json"));
    let mut store = PreferenceStore::with_ops(dir.path(), ops.clone());
    assert_eq!(
        put(&mut store, json!({ "settings": {}, "pins": ["local:t1"] })).status,
        500
    );
    ops.fail_rename_ending(None);

    let snap = store.get();
    assert_eq!(snap.revision, 0);
    assert!(snap.settings.is_empty());
    assert_eq!(snap.muted_panes, Some(vec![]));
    let non_tmp: Vec<String> = sorted_files(dir.path())
        .into_iter()
        .filter(|n| !n.ends_with(".tmp"))
        .collect();
    assert!(non_tmp.is_empty());

    let next = put(&mut store, json!({ "settings": {}, "pins": ["local:t1"] })).body;
    assert_eq!(next["revision"], 1);
    assert!(is_hex_32(next["state_id"].as_str().unwrap()));
    assert_eq!(
        next["settings"]["agentHarnessTool"],
        serde_json::to_value(harness_tool_default()).unwrap()
    );
    assert_eq!(next["pins"], json!(["local:t1"]));
}

// 5. Original: "fails a save whose listener fails, after every other listener has heard of it (#3428)"
#[test]
fn fails_save_whose_listener_fails_after_every_other_listener_heard() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let heard = Arc::new(Mutex::new(Vec::<u64>::new()));
    let heard_clone = Arc::clone(&heard);

    store.subscribe(Box::new(|_| {
        Err(StorePrimitivesError::ListenerFailed(
            "Could not save which Hub accounts are hidden".to_string(),
        ))
    }));
    store.subscribe(Box::new(move |prefs| {
        heard_clone.lock().unwrap().push(prefs.revision);
        Ok(())
    }));

    let resp = put(
        &mut store,
        json!({ "settings": { "usageHidden": ["claude:cliproxy:a.json"] } }),
    );
    assert_eq!(resp.status, 500);
    assert_eq!(*heard.lock().unwrap(), vec![1]);
}

// 6. Original: "takes the id another server on its folder wrote since it started, rather than writing over it"
#[test]
fn takes_id_another_server_wrote_since_start() {
    let dir = tempdir().unwrap();
    let mut first = PreferenceStore::new(dir.path());
    let mut second = PreferenceStore::new(dir.path());
    first
        .set(
            PreferencesChange {
                pins: Some(vec!["local:t1".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let id = first.get().state_id.unwrap();
    assert!(is_hex_32(&id));
    let second_saved = second
        .set(
            PreferencesChange {
                pins: Some(vec!["local:t2".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(second_saved.state_id.as_deref(), Some(id.as_str()));
    assert_eq!(
        PreferenceStore::new(dir.path()).get().state_id.as_deref(),
        Some(id.as_str())
    );
}

// 7. Original: "names its state folder from the first save on, across restarts, and a fresh folder anew"
#[test]
fn names_state_folder_from_first_save_across_restarts_and_fresh_folder_anew() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    assert!(store.get().state_id.is_none());
    let first = put(&mut store, json!({ "settings": {}, "pins": ["local:t1"] })).body;
    let first_id = first["state_id"].as_str().unwrap().to_string();
    assert!(is_hex_32(&first_id));

    // A browser cannot override state_id
    let second = put(
        &mut store,
        json!({ "settings": {}, "state_id": "0".repeat(32) }),
    )
    .body;
    assert_eq!(second["state_id"].as_str(), Some(first_id.as_str()));

    let mut again = PreferenceStore::new(dir.path());
    assert_eq!(again.get().state_id.as_deref(), Some(first_id.as_str()));
    assert_eq!(
        get(&mut again)["state_id"].as_str(),
        Some(first_id.as_str())
    );

    fs::write(
        dir.path().join("preferences.json"),
        json!({ "revision": 9, "settings": {}, "pins": [] }).to_string(),
    )
    .unwrap();
    assert_eq!(
        PreferenceStore::new(dir.path()).get().state_id.as_deref(),
        Some(first_id.as_str())
    );

    let fresh_dir = tempdir().unwrap();
    let mut fresh = PreferenceStore::new(fresh_dir.path());
    fresh
        .set(
            PreferencesChange {
                pins: Some(vec!["local:t2".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let fresh_id = fresh.get().state_id.unwrap();
    assert!(is_hex_32(&fresh_id));
    assert_ne!(fresh_id, first_id);
}

// 8-14. Original: it.each 7 cases "%s normalizes only at the store writer"
fn assert_theme_normalization(changes: &[Value], expected: Value) {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    store
        .set(
            change_settings(json!({
                "theme": "dark",
                "palette": "tokyo-night",
                "darkTheme": "tokyo-night",
                "lightTheme": "tokyo-night-day",
            })),
            None,
        )
        .unwrap();
    let revisions = Arc::new(Mutex::new(Vec::<u64>::new()));
    let rev_clone = Arc::clone(&revisions);
    store.subscribe(Box::new(move |doc| {
        rev_clone.lock().unwrap().push(doc.revision);
        Ok(())
    }));

    for ch in changes {
        store.set(change_settings(ch.clone()), None).unwrap();
    }
    let current = store.get();
    for (k, v) in expected.as_object().unwrap() {
        assert_eq!(current.settings.get(k), Some(v), "key {k}");
    }
    let expected_revs: Vec<u64> = (0..changes.len()).map(|i| (i + 2) as u64).collect();
    assert_eq!(*revisions.lock().unwrap(), expected_revs);
    assert_eq!(PreferenceStore::new(dir.path()).get(), current);
}

#[test]
fn theme_normalization_h() {
    assert_theme_normalization(
        &[json!({ "palette": "catppuccin" })],
        json!({ "darkTheme": "catppuccin", "lightTheme": "tokyo-night-day", "palette": "catppuccin" }),
    );
}

#[test]
fn theme_normalization_h2() {
    assert_theme_normalization(
        &[
            json!({ "theme": "light" }),
            json!({ "palette": "charcoal" }),
        ],
        json!({ "darkTheme": "tokyo-night", "lightTheme": "charcoal", "palette": "charcoal" }),
    );
}

#[test]
fn theme_normalization_h4() {
    assert_theme_normalization(
        &[json!({ "theme": "light" })],
        json!({ "darkTheme": "tokyo-night", "lightTheme": "tokyo-night-day", "palette": "tokyo-night-day" }),
    );
}

#[test]
fn theme_normalization_h4b() {
    assert_theme_normalization(
        &[
            json!({ "theme": "light" }),
            json!({ "palette": "charcoal" }),
        ],
        json!({ "darkTheme": "tokyo-night", "lightTheme": "charcoal", "palette": "charcoal" }),
    );
}

#[test]
fn theme_normalization_h4c() {
    assert_theme_normalization(
        &[
            json!({ "theme": "system" }),
            json!({ "palette": "charcoal" }),
        ],
        json!({ "darkTheme": "tokyo-night", "lightTheme": "tokyo-night-day", "palette": "tokyo-night" }),
    );
}

#[test]
fn theme_normalization_new_format_takes_precedence() {
    assert_theme_normalization(
        &[json!({ "darkTheme": "gruvbox", "palette": "charcoal" })],
        json!({ "darkTheme": "gruvbox", "lightTheme": "tokyo-night-day", "palette": "gruvbox" }),
    );
}

#[test]
fn theme_normalization_unknown_ids_stay_on_server() {
    assert_theme_normalization(
        &[json!({ "darkTheme": "future-theme" })],
        json!({ "darkTheme": "future-theme", "lightTheme": "tokyo-night-day", "palette": "future-theme" }),
    );
}

// 15. Original: "does not invent a side for a legacy System or mode-only document"
#[test]
fn does_not_invent_side_for_legacy_system_or_mode_only_document() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    store
        .set(
            change_settings(json!({ "theme": "system", "palette": "amber" })),
            None,
        )
        .unwrap();
    assert_eq!(
        store.get().settings,
        settings_from(json!({ "theme": "system", "palette": "amber" }))
    );
    store
        .set(change_settings(json!({ "theme": "light" })), None)
        .unwrap();
    assert_eq!(
        store.get().settings,
        settings_from(json!({ "theme": "light", "palette": "amber" }))
    );
}

// 16-18. Original: it.each(["dark", "light", "system"]) "keeps a legacy %s document's palette on its side when a new client picks the other side"
fn assert_legacy_palette_side(theme: &str, change: Value, expected: Value) {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("preferences.json"),
        json!({ "revision": 3, "settings": { "theme": theme, "palette": "charcoal" } }).to_string(),
    )
    .unwrap();
    let mut store = PreferenceStore::new(dir.path());
    store.set(change_settings(change), None).unwrap();
    assert_eq!(store.get().settings, settings_from(expected));
}

#[test]
fn legacy_dark_keeps_palette_on_dark_side() {
    assert_legacy_palette_side(
        "dark",
        json!({ "lightTheme": "one-light" }),
        json!({ "theme": "dark", "palette": "charcoal", "darkTheme": "charcoal", "lightTheme": "one-light" }),
    );
}

#[test]
fn legacy_light_keeps_palette_on_light_side() {
    assert_legacy_palette_side(
        "light",
        json!({ "darkTheme": "gruvbox" }),
        json!({ "theme": "light", "palette": "charcoal", "darkTheme": "gruvbox", "lightTheme": "charcoal" }),
    );
}

#[test]
fn legacy_system_keeps_palette_on_dark_side() {
    assert_legacy_palette_side(
        "system",
        json!({ "lightTheme": "one-light" }),
        json!({ "theme": "system", "palette": "charcoal", "darkTheme": "charcoal", "lightTheme": "one-light" }),
    );
}

// 19. Original: "tells its listeners of the settings another server on its folder saved, which a stale save takes"
#[test]
fn tells_listeners_of_settings_another_server_saved_on_stale_save() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let heard = Arc::new(Mutex::new(Vec::<Option<Value>>::new()));
    let heard_clone = Arc::clone(&heard);
    store.subscribe(Box::new(move |prefs| {
        heard_clone
            .lock()
            .unwrap()
            .push(prefs.settings.get("builtInBrowser").cloned());
        Ok(())
    }));

    PreferenceStore::new(dir.path())
        .set(change_settings(json!({ "builtInBrowser": true })), None)
        .unwrap();
    assert!(
        store
            .set(change_settings(json!({ "showThinking": false })), Some(0))
            .is_err()
    );
    assert_eq!(
        store.get().settings.get("builtInBrowser"),
        Some(&json!(true))
    );
    assert_eq!(*heard.lock().unwrap(), vec![Some(json!(true))]);
}

// 20. Original: "serves the default policy without storing it, keeps only shared names, and survives a restart"
#[test]
fn serves_default_policy_without_storing_keeps_only_shared_names_and_survives_restart() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let default_policy = serde_json::to_value(harness_tool_default()).unwrap();
    assert_eq!(
        get(&mut store),
        json!({ "revision": 0, "settings": { "agentHarnessTool": default_policy }, "muted_panes": [] })
    );

    let heard = Arc::new(Mutex::new(Vec::<u64>::new()));
    let heard_clone = Arc::clone(&heard);
    store.subscribe(Box::new(move |prefs| {
        heard_clone.lock().unwrap().push(prefs.revision);
        Ok(())
    }));

    let s1 = put(&mut store, json!({ "settings": { "showThinking": false } })).body;
    assert_eq!(s1["revision"], 1);
    assert!(is_hex_32(s1["state_id"].as_str().unwrap()));
    assert_eq!(s1["settings"]["showThinking"], false);
    assert_eq!(s1["settings"]["agentHarnessTool"], default_policy);

    let first = put(
        &mut store,
        json!({
            "settings": { "theme": "light", "terminalFontSize": 22, "alertsOn": false, "nonsense": 1 },
            "pins": ["local:w1:p1", "local:w1:p1", "pc:w2:p3"],
        }),
    );
    assert_eq!(first.status, 200);
    assert_eq!(first.body["revision"], 2);
    assert_eq!(first.body["pins"], json!(["local:w1:p1", "pc:w2:p3"]));
    assert!(first.body["settings"].get("nonsense").is_none());

    put(
        &mut store,
        json!({ "settings": { "agentOrder": "activity" } }),
    );
    let snap = store.get();
    assert_eq!(snap.revision, 3);
    assert_eq!(snap.settings.get("agentOrder"), Some(&json!("activity")));
    assert!(!snap.settings.contains_key("agentHarnessTool"));

    put(
        &mut store,
        json!({ "settings": { "theme": "dark" }, "pins": [] }),
    );
    assert_eq!(*heard.lock().unwrap(), vec![1, 2, 3, 4]);
    assert!(!dir.path().join("agent-harness-policy.json").exists());

    let on_disk: Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("preferences.json")).unwrap())
            .unwrap();
    assert_eq!(on_disk["revision"], 4);
    assert_eq!(on_disk["settings"]["theme"], "dark");
    assert_eq!(on_disk["pins"], json!([]));

    let reloaded = PreferenceStore::new(dir.path()).get();
    assert_eq!(reloaded.revision, 4);
    assert_eq!(reloaded.pins, Some(vec![]));
}

// 21. Original: "refuses what is not a preferences document"
#[test]
fn refuses_what_is_not_a_preferences_document() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    assert_eq!(put_raw(&mut store, "{").status, 400);
    assert_eq!(
        put(&mut store, json!({ "settings": [], "pins": [] })).status,
        400
    );
    assert_eq!(
        put(&mut store, json!({ "settings": {}, "pins": [1] })).status,
        400
    );
    let too_many_pins: Vec<String> = (0..=MAX_PINS).map(|i| format!("pc:{i}")).collect();
    assert_eq!(
        put(&mut store, json!({ "settings": {}, "pins": too_many_pins })).status,
        400
    );
    assert_eq!(
        put(
            &mut store,
            json!({ "settings": { "quickReplies": ["x".repeat(70_000)] }, "pins": [] })
        )
        .status,
        413
    );
    let req_cl = PreferencesHttpRequest::put("{}").with_header("content-length", "70000");
    assert_eq!(handle_preferences_request(&req_cl, &mut store).status, 413);
    let req_post = PreferencesHttpRequest {
        method: "POST".to_string(),
        body: "{}".to_string(),
        headers: Default::default(),
    };
    assert_eq!(
        handle_preferences_request(&req_post, &mut store).status,
        405
    );
    assert_eq!(store.get().revision, 0);
}

// 22. Original: "keeps the whole document under the limit, not only each change"
#[test]
fn keeps_whole_document_under_limit_not_only_each_change() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    assert_eq!(
        put(
            &mut store,
            json!({ "settings": { "quickReplies": ["x".repeat(40_000)] } })
        )
        .status,
        200
    );
    let over = put(
        &mut store,
        json!({ "settings": { "usageOrder": ["y".repeat(40_000)] } }),
    );
    assert_eq!(over.status, 413);
    assert_eq!(store.get().revision, 1);
    assert!(!store.get().settings.contains_key("usageOrder"));
}

// 23. Original: "holds and tells a change only once it is on disk"
#[test]
fn holds_and_tells_change_only_once_on_disk() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("state");
    fs::write(&file, "a file where the state directory should be").unwrap();
    let mut store = PreferenceStore::new(&file);
    let heard = Arc::new(Mutex::new(Vec::<u64>::new()));
    let heard_clone = Arc::clone(&heard);
    store.subscribe(Box::new(move |prefs| {
        heard_clone.lock().unwrap().push(prefs.revision);
        Ok(())
    }));

    let failed = put(&mut store, json!({ "settings": { "theme": "light" } }));
    assert_eq!(failed.status, 500);
    let default_policy = serde_json::to_value(harness_tool_default()).unwrap();
    assert_eq!(
        get(&mut store),
        json!({ "revision": 0, "settings": { "agentHarnessTool": default_policy }, "muted_panes": [] })
    );
    assert!(heard.lock().unwrap().is_empty());
}

// 24. Original: "fresh store advertises empty mutes and accepts first mute"
#[test]
fn fresh_store_advertises_empty_mutes_and_accepts_first_mute() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let heard = Arc::new(Mutex::new(Vec::<u64>::new()));
    let heard_clone = Arc::clone(&heard);
    store.subscribe(Box::new(move |prefs| {
        heard_clone.lock().unwrap().push(prefs.revision);
        Ok(())
    }));

    let first = put(
        &mut store,
        json!({ "settings": {}, "muted_panes": ["w1:p1", "w1:p1", "remote:pc-2:w1%3Ap1"] }),
    )
    .body;
    assert_eq!(
        first["muted_panes"],
        json!(["w1:p1", "remote:pc-2:w1%3Ap1"])
    );
    assert_eq!(*heard.lock().unwrap(), vec![1]);
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(dir.path().join("muted-panes.json")).unwrap()
        )
        .unwrap(),
        json!({ "muted_panes": ["w1:p1", "remote:pc-2:w1%3Ap1"] })
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(dir.path().join("preferences.json")).unwrap()
        )
        .unwrap(),
        json!({ "revision": 1, "settings": {} })
    );
    assert_eq!(
        PreferenceStore::new(dir.path()).get().muted_panes,
        Some(vec!["w1:p1".into(), "remote:pc-2:w1%3Ap1".into()])
    );
    let cleared = put(&mut store, json!({ "settings": {}, "muted_panes": [] })).body;
    assert_eq!(cleared["revision"], 2);
    assert_eq!(cleared["muted_panes"], json!([]));
}

// 25. Original: "pre-feature stored document advertises empty mutes and accepts first mute"
#[test]
fn pre_feature_stored_document_advertises_empty_mutes_and_accepts_first_mute() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("preferences.json"),
        json!({ "revision": 7, "settings": { "theme": "light" }, "pins": ["local:w1:p1"] })
            .to_string(),
    )
    .unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let heard = Arc::new(Mutex::new(Vec::<u64>::new()));
    let heard_clone = Arc::clone(&heard);
    store.subscribe(Box::new(move |prefs| {
        heard_clone.lock().unwrap().push(prefs.revision);
        Ok(())
    }));
    assert_eq!(store.get().muted_panes, Some(vec![]));
    assert!(heard.lock().unwrap().is_empty());

    let res = put(
        &mut store,
        json!({ "settings": {}, "muted_panes": ["w1:p1"] }),
    )
    .body;
    assert_eq!(res["revision"], 8);
    assert_eq!(res["muted_panes"], json!(["w1:p1"]));
    assert_eq!(*heard.lock().unwrap(), vec![8]);
    assert_eq!(
        PreferenceStore::new(dir.path()).get().muted_panes,
        Some(vec!["w1:p1".into()])
    );
}

// 26. Original: "an older release's save after a mute erases nothing, and the mutes are back after it"
#[test]
fn older_release_save_after_mute_erases_nothing() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    put(
        &mut store,
        json!({ "settings": { "theme": "light" }, "pins": ["local:w1:p1"] }),
    );
    put(
        &mut store,
        json!({ "settings": {}, "muted_panes": ["w1:p1"] }),
    );

    let held: Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("preferences.json")).unwrap())
            .unwrap();
    assert_eq!(
        held,
        json!({ "revision": 2, "settings": { "theme": "light" }, "pins": ["local:w1:p1"] })
    );
    fs::write(
        dir.path().join("preferences.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(
                &json!({ "revision": 3, "settings": { "theme": "dark" }, "pins": [] })
            )
            .unwrap()
        ),
    )
    .unwrap();

    let mut back = PreferenceStore::new(dir.path());
    assert_eq!(back.get().revision, 3);
    assert_eq!(back.get().muted_panes, Some(vec!["w1:p1".into()]));
    assert_eq!(
        sorted_files(dir.path()),
        vec![
            "muted-panes.json",
            "preferences-id.json",
            "preferences.json"
        ]
    );
    let next = put(&mut back, json!({ "settings": { "theme": "light" } })).body;
    assert_eq!(next["revision"], 4);
    assert_eq!(next["muted_panes"], json!(["w1:p1"]));
}

// 27. Original: "adds and drops tab labels key by key, in a document of its own, and sends none while none is kept"
#[test]
fn adds_and_drops_tab_labels_key_by_key_in_own_document() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let first = put(
        &mut store,
        json!({ "settings": {}, "tab_labels": { "w1:p1|term_a": "Fix the login…" } }),
    )
    .body;
    assert_eq!(
        first["tab_labels"],
        json!({ "w1:p1|term_a": "Fix the login…" })
    );

    let second = put(
        &mut store,
        json!({ "settings": {}, "tab_labels": { "w1:p1|term_a": "Later", "remote:pc-2:w1%3Ap1|term_b": "Write the docs" } }),
    )
    .body;
    assert_eq!(
        second["tab_labels"],
        json!({ "w1:p1|term_a": "Fix the login…", "remote:pc-2:w1%3Ap1|term_b": "Write the docs" })
    );

    let third = put(
        &mut store,
        json!({ "settings": {}, "tab_labels_removed": ["w1:p1|term_a"] }),
    )
    .body;
    assert_eq!(
        third["tab_labels"],
        json!({ "remote:pc-2:w1%3Ap1|term_b": "Write the docs" })
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(dir.path().join("tab-labels.json")).unwrap()
        )
        .unwrap(),
        json!({ "tab_labels": { "remote:pc-2:w1%3Ap1|term_b": "Write the docs" } })
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(dir.path().join("preferences.json")).unwrap()
        )
        .unwrap(),
        json!({ "revision": 3, "settings": {} })
    );

    let before = fs::read_to_string(dir.path().join("tab-labels.json")).unwrap();
    let fourth = put(&mut store, json!({ "settings": { "theme": "dark" } })).body;
    assert_eq!(
        fourth["tab_labels"],
        json!({ "remote:pc-2:w1%3Ap1|term_b": "Write the docs" })
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("tab-labels.json")).unwrap(),
        before
    );
    let fifth = put(
        &mut store,
        json!({ "settings": {}, "tab_labels_removed": ["remote:pc-2:w1%3Ap1|term_b"] }),
    )
    .body;
    assert!(fifth.get("tab_labels").is_none());
}

// 28. Original: "keeps both browsers' labels when they save at once, neither having heard the other"
#[test]
fn keeps_both_browsers_labels_when_saving_at_once() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    store
        .set(
            PreferencesChange {
                tab_labels: Some(labels_from(&[("w1:p1|term_a", "From A")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    store
        .set(
            PreferencesChange {
                tab_labels: Some(labels_from(&[("w1:p2|term_b", "From B")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(
        store.get().tab_labels,
        Some(labels_from(&[
            ("w1:p1|term_a", "From A"),
            ("w1:p2|term_b", "From B"),
        ]))
    );
}

// 29. Original: "purges every stored tab label when the setting is turned off, and keeps none while it is"
#[test]
fn purges_every_stored_tab_label_when_auto_tab_names_off() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    store
        .set(
            PreferencesChange {
                tab_labels: Some(labels_from(&[
                    ("w1:p1|term_a", "Fix it"),
                    ("w1:p2|term_b", "Ship it"),
                ])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert!(
        store
            .set(change_settings(json!({ "autoTabNames": false })), None)
            .unwrap()
            .tab_labels
            .is_none()
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(dir.path().join("tab-labels.json")).unwrap()
        )
        .unwrap(),
        json!({ "tab_labels": {} })
    );
    assert!(
        store
            .set(
                PreferencesChange {
                    tab_labels: Some(labels_from(&[("w1:p1|term_a", "Fix it")])),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
            .tab_labels
            .is_none()
    );
    assert!(PreferenceStore::new(dir.path()).get().tab_labels.is_none());

    store
        .set(
            PreferencesChange {
                settings: settings_from(json!({ "autoTabNames": true })),
                tab_labels: Some(labels_from(&[("w1:p3|term_c", "Again")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(
        PreferenceStore::new(dir.path()).get().tab_labels,
        Some(labels_from(&[("w1:p3|term_c", "Again")]))
    );
}

// 30. Original: "keeps the newest MAX_TAB_LABELS labels and refuses a label or key that is not one"
#[test]
fn keeps_newest_max_tab_labels_and_refuses_invalid_labels_or_keys() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let mut many = IndexMap::new();
    for n in 0..MAX_TAB_LABELS {
        many.insert(format!("w1:p{n}|term_{n}"), format!("task {n}"));
    }
    let saved = store
        .set(
            PreferencesChange {
                tab_labels: Some(many.clone()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(saved.tab_labels.unwrap().len(), MAX_TAB_LABELS);

    let mut too_many = serde_json::Map::new();
    for (k, v) in &many {
        too_many.insert(k.clone(), json!(v));
    }
    too_many.insert("w1:pX|term_x".into(), json!("one too many"));

    let bad_labels = vec![
        json!({ "w1:p1|term_a": "two\nlines" }),
        json!({ "w1:p1|term_a": "two\rlines" }),
        json!({ "w1:p1|term_a": "two\u{2028}lines" }),
        json!({ "w1:p1|term_a": " " }),
        json!({ "w1:p1|term_a": "x".repeat(MAX_TAB_LABEL_LENGTH + 1) }),
        json!({ "w1:p1|term_a": 3 }),
        json!(["w1:p1"]),
        json!({ "w1:p1": "no terminal" }),
        json!({ format!("{}|term_a", "x".repeat(250)): "long" }),
        json!({ "w1 p1|term_a": "space" }),
        Value::Object(too_many),
    ];
    for tab_labels in bad_labels {
        assert_eq!(
            put(
                &mut store,
                json!({ "settings": {}, "tab_labels": tab_labels })
            )
            .status,
            400
        );
    }
    for removed in [
        json!(["w1:p1"]),
        json!(["w1:p1|term_a", 3]),
        json!("w1:p1|term_a"),
    ] {
        assert_eq!(
            put(
                &mut store,
                json!({ "settings": {}, "tab_labels_removed": removed })
            )
            .status,
            400
        );
    }
}

// 31. Original: "a labels file it cannot read drops only the labels from a change, never the settings, pins or mutes"
#[test]
fn unreadable_labels_file_drops_only_labels() {
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join("tab-labels.json")).unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let first = store
        .set(
            PreferencesChange {
                settings: settings_from(json!({ "theme": "dark" })),
                pins: Some(vec!["local:w1:p1".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(first.revision, 1);

    let saved = store
        .set(
            PreferencesChange {
                settings: settings_from(json!({ "theme": "light" })),
                muted_panes: Some(vec!["w1:p1".into()]),
                tab_labels: Some(labels_from(&[("w1:p1|term_a", "Fix it")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(saved.revision, 2);
    assert!(saved.tab_labels.is_none());
    assert_eq!(saved.muted_panes, Some(vec!["w1:p1".into()]));

    let off = store
        .set(
            PreferencesChange {
                settings: settings_from(json!({ "autoTabNames": false })),
                tab_labels: Some(labels_from(&[("w1:p1|term_a", "Fix it")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(off.settings.get("autoTabNames"), Some(&json!(false)));
}

// 32. Original: "a labels file read at start that cannot be read later blocks no save, the setting turned off included"
#[test]
fn labels_file_read_at_start_unreadable_later_blocks_no_save() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("tab-labels.json"),
        json!({ "tab_labels": { "w1:p1|term_a": "Fix it" } }).to_string(),
    )
    .unwrap();
    let mut store = PreferenceStore::new(dir.path());
    assert_eq!(
        store.get().tab_labels,
        Some(labels_from(&[("w1:p1|term_a", "Fix it")]))
    );
    fs::remove_file(dir.path().join("tab-labels.json")).unwrap();
    fs::create_dir(dir.path().join("tab-labels.json")).unwrap();

    let saved = store
        .set(
            PreferencesChange {
                settings: settings_from(json!({ "autoTabNames": false, "theme": "dark" })),
                tab_labels: Some(labels_from(&[("w1:p2|term_b", "Next")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(saved.settings.get("autoTabNames"), Some(&json!(false)));
    assert_eq!(saved.settings.get("theme"), Some(&json!("dark")));
}

// 33. Original: "after the setting is turned off over an unreadable labels file, every later save of a setting, pin or mute goes through"
#[test]
fn after_auto_tab_names_off_over_unreadable_labels_every_later_save_succeeds() {
    for start_loaded in [true, false] {
        let dir = tempdir().unwrap();
        if start_loaded {
            fs::write(
                dir.path().join("tab-labels.json"),
                json!({ "tab_labels": { "w1:p1|term_a": "Fix it" } }).to_string(),
            )
            .unwrap();
        } else {
            fs::create_dir(dir.path().join("tab-labels.json")).unwrap();
        }
        let mut store = PreferenceStore::new(dir.path());
        if start_loaded {
            fs::remove_file(dir.path().join("tab-labels.json")).unwrap();
            fs::create_dir(dir.path().join("tab-labels.json")).unwrap();
        }
        store
            .set(change_settings(json!({ "autoTabNames": false })), None)
            .unwrap();
        assert!(store.get().tab_labels.is_none());
        store
            .set(
                PreferencesChange {
                    pins: Some(vec!["local:w1:p1".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        store
            .set(
                PreferencesChange {
                    muted_panes: Some(vec!["w1:p1".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        store
            .set(change_settings(json!({ "theme": "dark" })), None)
            .unwrap();
        let reloaded = PreferenceStore::new(dir.path()).get();
        assert_eq!(reloaded.revision, 4);
        assert_eq!(reloaded.pins, Some(vec!["local:w1:p1".into()]));
        assert_eq!(reloaded.muted_panes, Some(vec!["w1:p1".into()]));
    }
}

// 34. Original: "labels never make a save of the settings, pins or mutes too large: the labels that do not fit are left out"
#[test]
fn labels_never_make_save_too_large_omits_labels_that_do_not_fit() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    store
        .set(
            PreferencesChange {
                tab_labels: Some(labels_from(&[("w1:p1|term_a", "Fix it")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pins: Vec<String> = (0..220)
        .map(|n| format!("local:w1:p{n}:{}", "x".repeat(270)))
        .collect();
    let mut big_labels = IndexMap::new();
    for n in 0..60 {
        big_labels.insert(format!("w1:p{}|term_{n}", n + 10), "a".repeat(60));
    }
    let saved = store
        .set(
            PreferencesChange {
                pins: Some(pins),
                tab_labels: Some(big_labels),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(saved.pins.as_ref().unwrap().len(), 220);
    assert!(saved.tab_labels.is_none());
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(dir.path().join("tab-labels.json")).unwrap()
        )
        .unwrap(),
        json!({ "tab_labels": { "w1:p1|term_a": "Fix it" } })
    );
    store
        .set(
            PreferencesChange {
                pins: Some(vec![]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let next = store
        .set(
            PreferencesChange {
                tab_labels: Some(labels_from(&[("w1:p2|term_b", "Next")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(
        next.tab_labels,
        Some(labels_from(&[
            ("w1:p1|term_a", "Fix it"),
            ("w1:p2|term_b", "Next"),
        ]))
    );
}

// 35. Original: "turning the setting off deletes labels left out of the document for their size"
#[test]
fn turning_setting_off_deletes_labels_omitted_for_size() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    store
        .set(
            PreferencesChange {
                tab_labels: Some(labels_from(&[("w1:p1|term_a", "Fix it")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pins: Vec<String> = (0..220)
        .map(|n| format!("local:w1:p{n}:{}", "x".repeat(270)))
        .collect();
    let mut big_labels = IndexMap::new();
    for n in 0..60 {
        big_labels.insert(format!("w1:p{}|term_{n}", n + 10), "a".repeat(60));
    }
    store
        .set(
            PreferencesChange {
                pins: Some(pins),
                tab_labels: Some(big_labels),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    store
        .set(change_settings(json!({ "autoTabNames": false })), None)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(dir.path().join("tab-labels.json")).unwrap()
        )
        .unwrap(),
        json!({ "tab_labels": {} })
    );
}

// 36. Original: "labels a failed delete left while the setting was off are never loaded, and go with the next save"
#[test]
fn labels_left_by_failed_delete_while_off_never_loaded_and_go_next_save() {
    let dir = tempdir().unwrap();
    let ops = Arc::new(ControllableOps::default());
    let mut store = PreferenceStore::with_ops(dir.path(), ops.clone());
    store
        .set(
            PreferencesChange {
                tab_labels: Some(labels_from(&[("w1:p1|term_a", "Private")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let token = ops.block(dir.path(), "tab-labels.json");
    assert!(
        store
            .set(change_settings(json!({ "autoTabNames": false })), None)
            .unwrap()
            .tab_labels
            .is_none()
    );
    ops.unblock(&token);
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(dir.path().join("tab-labels.json")).unwrap()
        )
        .unwrap(),
        json!({ "tab_labels": { "w1:p1|term_a": "Private" } })
    );

    let mut restarted = PreferenceStore::new(dir.path());
    assert!(restarted.get().tab_labels.is_none());
    restarted
        .set(change_settings(json!({ "autoTabNames": true })), None)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(dir.path().join("tab-labels.json")).unwrap()
        )
        .unwrap(),
        json!({ "tab_labels": {} })
    );
    assert_eq!(
        restarted
            .set(
                PreferencesChange {
                    tab_labels: Some(labels_from(&[("w1:p2|term_b", "New")])),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
            .tab_labels,
        Some(labels_from(&[("w1:p2|term_b", "New")]))
    );
}

// 37. Original: "labels a save could not write leave memory even when its mutes then fail"
#[test]
fn labels_failed_to_write_leave_memory_even_when_mutes_fail() {
    let dir = tempdir().unwrap();
    let ops = Arc::new(ControllableOps::default());
    let mut store = PreferenceStore::with_ops(dir.path(), ops.clone());
    store
        .set(
            PreferencesChange {
                tab_labels: Some(labels_from(&[("w1:p1|term_a", "Held")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    ops.block(dir.path(), "tab-labels.json");
    ops.block(dir.path(), "muted-panes.json");
    assert!(
        store
            .set(
                PreferencesChange {
                    muted_panes: Some(vec!["w1:p1".into()]),
                    tab_labels: Some(labels_from(&[("w1:p2|term_b", "Next")])),
                    ..Default::default()
                },
                None,
            )
            .is_err()
    );
    assert!(store.get().tab_labels.is_none());
}

// 38. Original: "turning the setting off deletes a labels file repaired after a damaged start, unread till then"
#[test]
fn turning_off_deletes_labels_file_repaired_after_damaged_start() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("tab-labels.json"), "{ not json").unwrap();
    let mut store = PreferenceStore::new(dir.path());
    fs::write(
        dir.path().join("tab-labels.json"),
        json!({ "tab_labels": { "w1:p1|term_a": "Repaired" } }).to_string(),
    )
    .unwrap();
    store
        .set(change_settings(json!({ "autoTabNames": false })), None)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(
            &fs::read_to_string(dir.path().join("tab-labels.json")).unwrap()
        )
        .unwrap(),
        json!({ "tab_labels": {} })
    );
    assert!(PreferenceStore::new(dir.path()).get().tab_labels.is_none());
}

// 39. Original: "a label save that failed is not held and fails nothing else, so its retry writes it"
#[test]
fn failed_label_save_is_not_held_and_retry_writes_it() {
    let dir = tempdir().unwrap();
    let ops = Arc::new(ControllableOps::default());
    let mut store = PreferenceStore::with_ops(dir.path(), ops.clone());
    store
        .set(
            PreferencesChange {
                tab_labels: Some(labels_from(&[("w1:p1|term_a", "First")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let token = ops.block(dir.path(), "tab-labels.json");
    let res = store
        .set(
            PreferencesChange {
                settings: settings_from(json!({ "theme": "dark" })),
                tab_labels: Some(labels_from(&[("w1:p2|term_b", "Second")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(res.revision, 2);
    assert!(res.tab_labels.is_none());
    ops.unblock(&token);

    store
        .set(
            PreferencesChange {
                tab_labels: Some(labels_from(&[("w1:p2|term_b", "Second")])),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(
        PreferenceStore::new(dir.path()).get().tab_labels,
        Some(labels_from(&[
            ("w1:p1|term_a", "First"),
            ("w1:p2|term_b", "Second"),
        ]))
    );
}

// 40. Original: "an older release's save erases no tab label, and a damaged labels file is kept aside by the next label"
#[test]
fn older_release_save_erases_no_tab_label_and_damaged_labels_kept_aside() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    put(
        &mut store,
        json!({ "settings": { "theme": "light" }, "tab_labels": { "w1:p1|term_a": "Fix it" } }),
    );
    fs::write(
        dir.path().join("preferences.json"),
        json!({ "revision": 2, "settings": { "theme": "dark" } }).to_string(),
    )
    .unwrap();
    assert_eq!(
        PreferenceStore::new(dir.path()).get().tab_labels,
        Some(labels_from(&[("w1:p1|term_a", "Fix it")]))
    );
    fs::write(dir.path().join("tab-labels.json"), "{ not json").unwrap();
    let mut damaged = PreferenceStore::new(dir.path());
    assert!(damaged.get().tab_labels.is_none());
    put(
        &mut damaged,
        json!({ "settings": {}, "tab_labels": { "w1:p2|term_b": "Next" } }),
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("tab-labels.json.bad")).unwrap(),
        "{ not json"
    );
    assert_eq!(
        PreferenceStore::new(dir.path()).get().tab_labels,
        Some(labels_from(&[("w1:p2|term_b", "Next")]))
    );
}

// 41. Original: "starts from a labels file repaired after a damaged start, and keeps labels saved before a failed mute save"
#[test]
fn starts_from_repaired_labels_file_and_keeps_labels_before_failed_mute_save() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("tab-labels.json"), "{ not json").unwrap();
    let ops = Arc::new(ControllableOps::default());
    let mut store = PreferenceStore::with_ops(dir.path(), ops.clone());
    fs::write(
        dir.path().join("tab-labels.json"),
        json!({ "tab_labels": { "w1:p1|term_a": "Repaired" } }).to_string(),
    )
    .unwrap();
    assert!(
        store
            .set(change_settings(json!({ "theme": "dark" })), None)
            .unwrap()
            .tab_labels
            .is_none()
    );
    assert_eq!(
        store
            .set(
                PreferencesChange {
                    tab_labels: Some(labels_from(&[("w1:p2|term_b", "Next")])),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
            .tab_labels,
        Some(labels_from(&[
            ("w1:p1|term_a", "Repaired"),
            ("w1:p2|term_b", "Next"),
        ]))
    );
    let token = ops.block(dir.path(), "muted-panes.json");
    assert!(
        store
            .set(
                PreferencesChange {
                    muted_panes: Some(vec!["w1:p1".into()]),
                    tab_labels: Some(labels_from(&[("w1:p3|term_c", "Kept")])),
                    ..Default::default()
                },
                None,
            )
            .is_err()
    );
    ops.unblock(&token);
    assert_eq!(
        store.get().tab_labels,
        Some(labels_from(&[
            ("w1:p1|term_a", "Repaired"),
            ("w1:p2|term_b", "Next"),
            ("w1:p3|term_c", "Kept"),
        ]))
    );
    store
        .set(change_settings(json!({ "theme": "light" })), None)
        .unwrap();
    assert_eq!(
        PreferenceStore::new(dir.path()).get().tab_labels,
        Some(labels_from(&[
            ("w1:p1|term_a", "Repaired"),
            ("w1:p2|term_b", "Next"),
            ("w1:p3|term_c", "Kept"),
        ]))
    );
}

// 42. Original: "a damaged mute list mutes nothing, leaves the settings, and is kept aside by the next mute"
#[test]
fn damaged_mute_list_mutes_nothing_and_is_kept_aside_by_next_mute() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("preferences.json"),
        json!({ "revision": 2, "settings": { "theme": "light" } }).to_string(),
    )
    .unwrap();
    fs::write(dir.path().join("muted-panes.json"), "{ not json").unwrap();
    let mut store = PreferenceStore::new(dir.path());
    assert_eq!(store.get().muted_panes, Some(vec![]));
    put(&mut store, json!({ "settings": { "theme": "dark" } }));
    assert_eq!(
        fs::read_to_string(dir.path().join("muted-panes.json")).unwrap(),
        "{ not json"
    );
    put(
        &mut store,
        json!({ "settings": {}, "muted_panes": ["w1:p1"] }),
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("muted-panes.json.bad")).unwrap(),
        "{ not json"
    );
    let reloaded = PreferenceStore::new(dir.path()).get();
    assert_eq!(reloaded.revision, 4);
    assert_eq!(reloaded.muted_panes, Some(vec!["w1:p1".into()]));
}

// 43. Original: "a mute whose save fails is not left on disk for a later revision to bring back"
#[test]
fn mute_whose_save_fails_not_left_on_disk() {
    let dir = tempdir().unwrap();
    let ops = Arc::new(ControllableOps::default());
    let mut store = PreferenceStore::with_ops(dir.path(), ops.clone());
    put(&mut store, json!({ "settings": { "theme": "light" } }));
    let token = ops.block(dir.path(), "preferences.json");
    assert_eq!(
        put(
            &mut store,
            json!({ "settings": {}, "muted_panes": ["w1:p1"] })
        )
        .status,
        500
    );
    assert_eq!(store.get().muted_panes, Some(vec![]));
    ops.unblock(&token);
    let next = put(&mut store, json!({ "settings": { "theme": "dark" } })).body;
    assert_eq!(next["revision"], 2);
    assert_eq!(next["muted_panes"], json!([]));
    assert_eq!(
        PreferenceStore::new(dir.path()).get().muted_panes,
        Some(vec![])
    );
}

// 44. Original: "a save that fails at the mute list keeps none of its settings or pins on disk"
#[test]
fn save_failing_at_mute_list_restores_preferences_file() {
    let dir = tempdir().unwrap();
    let ops = Arc::new(ControllableOps::default());
    let mut store = PreferenceStore::with_ops(dir.path(), ops.clone());
    put(
        &mut store,
        json!({ "settings": { "theme": "light" }, "muted_panes": ["w1:p0"] }),
    );
    let before_prefs = fs::read(dir.path().join("preferences.json")).unwrap();
    let before_mutes = fs::read(dir.path().join("muted-panes.json")).unwrap();
    let token = ops.block(dir.path(), "muted-panes.json");
    assert_eq!(
        put(
            &mut store,
            json!({ "settings": { "theme": "dark" }, "pins": ["local:w1:p1"], "muted_panes": ["w1:p1"] })
        )
        .status,
        500
    );
    assert_eq!(store.get().revision, 1);
    assert_eq!(
        fs::read(dir.path().join("preferences.json")).unwrap(),
        before_prefs
    );
    assert_eq!(
        fs::read(dir.path().join("muted-panes.json")).unwrap(),
        before_mutes
    );
    ops.unblock(&token);
    assert_eq!(
        PreferenceStore::new(dir.path()).get().muted_panes,
        Some(vec!["w1:p0".into()])
    );
}

// 45. Original: "a failed save before the file was ever replaced keeps a manual repair for the next one"
#[test]
fn failed_save_before_file_replaced_keeps_manual_repair() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("preferences.json"), "{ not json").unwrap();
    let ops = Arc::new(ControllableOps::default());
    let mut store = PreferenceStore::with_ops(dir.path(), ops.clone());
    fs::write(
        dir.path().join("preferences.json"),
        json!({ "revision": 5, "settings": { "theme": "light" }, "pins": ["local:w1:p1"] })
            .to_string(),
    )
    .unwrap();
    let token = ops.block(dir.path(), "muted-panes.json");
    assert_eq!(
        put(
            &mut store,
            json!({ "settings": { "showThinking": false }, "muted_panes": ["w1:p1"] })
        )
        .status,
        500
    );
    ops.unblock(&token);
    let next = put(
        &mut store,
        json!({ "settings": { "agentOrder": "activity" } }),
    )
    .body;
    assert_eq!(next["revision"], 6);
    assert_eq!(next["settings"]["theme"], "light");
    assert_eq!(next["settings"]["agentOrder"], "activity");
    assert_eq!(next["pins"], json!(["local:w1:p1"]));
}

// 46. Original: "absent field does not clear mutes"
#[test]
fn absent_field_does_not_clear_mutes() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    put(
        &mut store,
        json!({ "settings": {}, "muted_panes": ["w1:p1"] }),
    );
    let r2 = put(&mut store, json!({ "settings": { "theme": "dark" } })).body;
    assert_eq!(r2["revision"], 2);
    assert_eq!(r2["muted_panes"], json!(["w1:p1"]));
    let r3 = put(
        &mut store,
        json!({ "settings": {}, "pins": ["local:w1:p1"] }),
    )
    .body;
    assert_eq!(r3["revision"], 3);
    assert_eq!(r3["muted_panes"], json!(["w1:p1"]));
}

// 47. Original: "refuses a mute list that is not one, and keeps the revision"
#[test]
fn refuses_invalid_mute_list_and_keeps_revision() {
    let dir = tempdir().unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let over_max: Vec<String> = (0..=MAX_MUTED_PANES).map(|i| format!("p{i}")).collect();
    for bad in [
        json!(null),
        json!("w1:p1"),
        json!([1]),
        json!([""]),
        json!(["x".repeat(301)]),
        json!(over_max),
    ] {
        assert_eq!(
            put(&mut store, json!({ "settings": {}, "muted_panes": bad })).status,
            400
        );
    }
    assert_eq!(store.get().revision, 0);
    let mut max_valid = vec!["x".repeat(300)];
    for i in 0..(MAX_MUTED_PANES - 1) {
        max_valid.push(format!("p{i}"));
    }
    assert_eq!(
        put(
            &mut store,
            json!({ "settings": {}, "muted_panes": max_valid })
        )
        .status,
        200
    );
    assert_eq!(store.get().muted_panes.unwrap().len(), MAX_MUTED_PANES);
}

// ============================================================================
// describe("a damaged preferences file")
// ============================================================================

// Original: "preserves malformed bytes only on first effective write"
#[test]
fn damaged_preserves_malformed_bytes_only_on_first_effective_write() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("preferences.json");
    let bad = dir.path().join("preferences.json.bad");
    let first = br#"{"revision": 7, "settings": {"theme": "dark""#;
    fs::write(&file, first).unwrap();

    let mut store = PreferenceStore::new(dir.path());
    let default_policy = serde_json::to_value(harness_tool_default()).unwrap();
    assert_eq!(
        get(&mut store),
        json!({ "revision": 0, "settings": { "agentHarnessTool": default_policy }, "muted_panes": [] })
    );
    assert_eq!(fs::read(&file).unwrap(), first);
    assert_eq!(sorted_files(dir.path()), vec!["preferences.json"]);

    let current = b"{still not json";
    fs::write(&file, current).unwrap();
    assert_eq!(
        put(&mut store, json!({ "settings": { "theme": "light" } })).status,
        200
    );
    assert_eq!(fs::read(&bad).unwrap(), current);
    expect_private(&bad);

    store
        .set(change_settings(json!({ "agentOrder": "activity" })), None)
        .unwrap();
    assert_eq!(fs::read(&bad).unwrap(), current);
    assert_eq!(
        sorted_files(dir.path()),
        vec![
            "preferences-id.json",
            "preferences.json",
            "preferences.json.bad"
        ]
    );

    let again = b"\x00\x01 not json either";
    fs::write(&file, again).unwrap();
    PreferenceStore::new(dir.path())
        .set(change_settings(json!({ "theme": "dark" })), None)
        .unwrap();
    assert_eq!(fs::read(&bad).unwrap(), again);
}

// Original: it.each 4 cases "preserves wrong-shaped documents privately: %s"
fn assert_preserves_wrong_shape(text: &str) {
    let dir = tempdir().unwrap();
    let file = dir.path().join("preferences.json");
    let bad = dir.path().join("preferences.json.bad");
    fs::write(&file, text.as_bytes()).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();

    let mut store = PreferenceStore::new(dir.path());
    assert_eq!(store.get().revision, 0);
    assert_eq!(fs::read(&file).unwrap(), text.as_bytes());
    store
        .set(change_settings(json!({ "theme": "light" })), None)
        .unwrap();
    assert_eq!(fs::read(&bad).unwrap(), text.as_bytes());
    expect_private(&bad);
    assert_eq!(
        sorted_files(dir.path()),
        vec![
            "preferences-id.json",
            "preferences.json",
            "preferences.json.bad"
        ]
    );
    assert_eq!(PreferenceStore::new(dir.path()).get().revision, 1);
}

#[test]
fn damaged_preserves_wrong_shape_settings_as_list() {
    assert_preserves_wrong_shape(r#"{"revision":2,"settings":[],"pins":[]}"#);
}

#[test]
fn damaged_preserves_wrong_shape_pin_not_string() {
    assert_preserves_wrong_shape(r#"{"revision":2,"settings":{"theme":"dark"},"pins":[1]}"#);
}

#[test]
fn damaged_preserves_wrong_shape_list() {
    assert_preserves_wrong_shape("[]");
}

#[test]
fn damaged_preserves_wrong_shape_string() {
    assert_preserves_wrong_shape(r#""preferences""#);
}

// Original: "keeps a manual repair rather than quarantining it"
#[test]
fn damaged_keeps_manual_repair_rather_than_quarantining() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("preferences.json");
    fs::write(&file, "not json").unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let heard = Arc::new(Mutex::new(Vec::<SharedPreferences>::new()));
    let heard_clone = Arc::clone(&heard);
    store.subscribe(Box::new(move |prefs| {
        heard_clone.lock().unwrap().push(prefs.clone());
        Ok(())
    }));

    fs::write(
        &file,
        json!({ "revision": 5, "settings": { "theme": "dark", "agentOrder": "activity" }, "pins": ["pc:w1:p1"] }).to_string(),
    )
    .unwrap();
    let saved = store
        .set(change_settings(json!({ "theme": "light" })), None)
        .unwrap();
    assert_eq!(saved.revision, 6);
    assert_eq!(saved.settings.get("theme"), Some(&json!("light")));
    assert_eq!(saved.settings.get("agentOrder"), Some(&json!("activity")));
    assert_eq!(saved.pins, Some(vec!["pc:w1:p1".into()]));
    assert_eq!(*heard.lock().unwrap(), vec![saved.clone()]);
    assert_eq!(
        sorted_files(dir.path()),
        vec!["preferences-id.json", "preferences.json"]
    );
    assert_eq!(PreferenceStore::new(dir.path()).get(), saved);
}

// Original: "refuses to write over a file it cannot read"
#[test]
fn damaged_refuses_to_write_over_unreadable_file() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("preferences.json");
    fs::create_dir(&file).unwrap();
    fs::write(file.join("keep"), "kept").unwrap();
    let mut store = PreferenceStore::new(dir.path());
    let heard = Arc::new(Mutex::new(Vec::<u64>::new()));
    let heard_clone = Arc::clone(&heard);
    store.subscribe(Box::new(move |prefs| {
        heard_clone.lock().unwrap().push(prefs.revision);
        Ok(())
    }));

    let failed = put(&mut store, json!({ "settings": { "theme": "light" } }));
    assert_eq!(failed.status, 500);
    assert_eq!(failed.body["error"]["code"], "preferences_unwritable");
    assert_eq!(fs::read_to_string(file.join("keep")).unwrap(), "kept");
    assert_eq!(sorted_files(dir.path()), vec!["preferences.json"]);
    assert!(heard.lock().unwrap().is_empty());
}

// Original: "refuses overwrite when preservation fails"
#[test]
fn damaged_refuses_overwrite_when_preservation_fails() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("preferences.json");
    let bad = dir.path().join("preferences.json.bad");
    let bytes = br#"{"settings": [1, 2, 3]}"#;
    fs::write(&file, bytes).unwrap();
    fs::create_dir(&bad).unwrap();
    fs::write(bad.join("older"), "older").unwrap();

    let mut store = PreferenceStore::new(dir.path());
    let heard = Arc::new(Mutex::new(Vec::<u64>::new()));
    let heard_clone = Arc::clone(&heard);
    store.subscribe(Box::new(move |prefs| {
        heard_clone.lock().unwrap().push(prefs.revision);
        Ok(())
    }));

    let failed = put(&mut store, json!({ "settings": { "theme": "light" } }));
    assert_eq!(failed.status, 500);
    assert_eq!(failed.body["error"]["code"], "preferences_unwritable");
    assert!(
        failed.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("preferences.json.bad")
    );
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert_eq!(fs::read_to_string(bad.join("older")).unwrap(), "older");
    assert!(heard.lock().unwrap().is_empty());

    fs::remove_dir_all(&bad).unwrap();
    assert_eq!(
        put(&mut store, json!({ "settings": { "theme": "light" } })).status,
        200
    );
    assert_eq!(fs::read(&bad).unwrap(), bytes);
    assert_eq!(*heard.lock().unwrap(), vec![1]);
}

// Original: "retains one bad generation across replacement failure"
#[test]
fn damaged_retains_one_bad_generation_across_replacement_failure() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("preferences.json");
    let bad = dir.path().join("preferences.json.bad");
    let bytes = b"{damaged";
    fs::write(&file, bytes).unwrap();
    fs::write(&bad, "an older damaged generation").unwrap();

    let ops = Arc::new(ControllableOps::default());
    let mut store = PreferenceStore::with_ops(dir.path(), ops.clone());
    let heard = Arc::new(Mutex::new(Vec::<u64>::new()));
    let heard_clone = Arc::clone(&heard);
    store.subscribe(Box::new(move |prefs| {
        heard_clone.lock().unwrap().push(prefs.revision);
        Ok(())
    }));

    ops.fail_rename_ending(Some("preferences.json"));
    assert_eq!(
        put(&mut store, json!({ "settings": { "theme": "light" } })).status,
        500
    );
    ops.fail_rename_ending(None);

    assert_eq!(fs::read(&bad).unwrap(), bytes);
    assert_eq!(store.get().revision, 0);
    assert!(heard.lock().unwrap().is_empty());

    assert_eq!(
        put(&mut store, json!({ "settings": { "theme": "light" } })).status,
        200
    );
    assert_eq!(fs::read(&bad).unwrap(), bytes);
    assert_eq!(*heard.lock().unwrap(), vec![1]);
    assert_eq!(PreferenceStore::new(dir.path()).get().revision, 1);
}

// Original: "preserves a file damaged after a valid start on the first write"
#[test]
fn damaged_preserves_file_damaged_after_valid_start_on_first_write() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("preferences.json");
    let bad = dir.path().join("preferences.json.bad");
    fs::write(
        &file,
        json!({ "revision": 3, "settings": { "theme": "dark" } }).to_string(),
    )
    .unwrap();
    let mut store = PreferenceStore::new(dir.path());
    assert_eq!(store.get().revision, 3);

    let bytes = b"{damaged after the start";
    fs::write(&file, bytes).unwrap();
    store
        .set(change_settings(json!({ "theme": "light" })), None)
        .unwrap();
    assert_eq!(fs::read(&bad).unwrap(), bytes);
    expect_private(&bad);
    assert_eq!(PreferenceStore::new(dir.path()).get().revision, 4);
}
