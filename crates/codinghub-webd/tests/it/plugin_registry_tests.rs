use codinghub_webd::auth::AuthResult;
use codinghub_webd::plugin_registry::{
    build_updated_conf_text, handle_init_plugins_api, handle_portal_plugins_registry_bytes,
    is_project_scoped_initializer_extension, is_unmatched_plugin_path, is_valid_plugin_name,
    is_valid_switch_key, list_installed_plugins, match_toggle_plugin_path, parse_plugins_conf_text,
    resolve_plugins_dir, scan_installed_plugins, toggle_plugin_switch, unmatched_plugin_not_found,
};
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn drive_auth() -> AuthResult {
    AuthResult { required: true, authenticated: true, via: Some("device".into()), role: "drive".into(), device_id: Some("d1".into()) }
}

fn watch_auth() -> AuthResult {
    AuthResult { required: true, authenticated: true, via: Some("device".into()), role: "watch".into(), device_id: Some("d2".into()) }
}

fn same_origin_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7320"));
    h.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1:7320"));
    h
}

async fn resp_json(resp: http::Response<codinghub_webd::static_dist::RespBody>) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn write_exec_script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_plugin(dir: &Path, folder: &str, manifest: Value) -> PathBuf {
    let pdir = dir.join(folder);
    fs::create_dir_all(&pdir).unwrap();
    fs::write(pdir.join("plugin.json"), serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    pdir
}

#[test]
fn name_switch_and_dir_resolution() {
    assert!(is_valid_plugin_name("my.plugin_1-a"));
    assert!(is_valid_plugin_name(&"a".repeat(64)));
    assert!(!is_valid_plugin_name(&"a".repeat(65)));
    assert!(!is_valid_plugin_name(".hidden"));
    assert!(is_valid_switch_key("plugin_foo_1-bar"));
    assert!(!is_valid_switch_key("plugin_"));
    assert!(!is_valid_switch_key("foo_bar"));
    assert_eq!(match_toggle_plugin_path("/_portal/api/plugins/demo.p/toggle"), Some("demo.p"));
    assert_eq!(match_toggle_plugin_path("/_portal/api/plugins/a/b/toggle"), None);
    assert!(is_unmatched_plugin_path("/_portal/api/plugins/unknown"));
    assert!(is_unmatched_plugin_path("/_portal/plugins"));
    assert!(is_unmatched_plugin_path("/_portal/plugins/foo"));
    let home = Path::new("/tmp/h");
    assert_eq!(resolve_plugins_dir(Some("/custom/p"), Some("/xdg"), Some(home)), PathBuf::from("/custom/p"));
    assert_eq!(resolve_plugins_dir(None, Some("/xdg"), Some(home)), PathBuf::from("/xdg/codinghub/plugins"));
    assert_eq!(resolve_plugins_dir(None, None, Some(home)), PathBuf::from("/tmp/h/.config/codinghub/plugins"));
}

#[test]
fn conf_inline_comments_and_last_wins() {
    let raw = "# top comment\nplugin_a = 1 # enable a\r\nplugin_b=0\nplugin_a=0 # override\nbad_line=1\nplugin_c=2\n";
    let map = parse_plugins_conf_text(raw);
    assert_eq!(map.get("plugin_a"), Some(&false));
    assert_eq!(map.get("plugin_b"), Some(&false));
    assert!(!map.contains_key("bad_line"));
    assert!(!map.contains_key("plugin_c"));

    let updated = build_updated_conf_text("# keep\nplugin_a=0 # old\nplugin_a=1\nplugin_b=1\n", "plugin_a", true);
    assert!(updated.contains("# keep"));
    assert_eq!(updated.matches("plugin_a=").count(), 1);
    assert!(updated.contains("plugin_a=1"));
    assert!(updated.contains("plugin_b=1"));
    assert_eq!(build_updated_conf_text("", "plugin_x", true), "plugin_x=1\n");
    assert_eq!(build_updated_conf_text("plugin_y=1", "plugin_x", false), "plugin_y=1\nplugin_x=0\n");
}

#[tokio::test]
async fn list_includes_disabled_symlink_and_hides_paths() {
    let tmp = TempDir::new().unwrap();
    let plugins_dir = tmp.path().join("plugins");
    let ext_dir = tmp.path().join("external-plugin");
    fs::create_dir_all(&plugins_dir).unwrap();
    fs::create_dir_all(&ext_dir).unwrap();
    fs::write(plugins_dir.join("plugins.conf"), "plugin_alpha=1 # on\n").unwrap();

    write_plugin(&plugins_dir, "alpha", json!({
        "apiVersion": "plugin-api-v1",
        "name": "alpha.one",
        "displayName": "Alpha",
        "switchKey": "plugin_alpha",
        "description": "first",
    }));
    fs::write(ext_dir.join("plugin.json"), json!({
        "apiVersion": "plugin-api-v1",
        "name": "beta",
        "switchKey": "plugin_beta",
    }).to_string()).unwrap();
    fs::create_dir_all(plugins_dir.join("beta-link")).unwrap();
    symlink(ext_dir.join("plugin.json"), plugins_dir.join("beta-link/plugin.json")).unwrap();

    let list = list_installed_plugins(&plugins_dir).await.unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["name"], "alpha.one");
    assert_eq!(list[0]["enabled"], true);
    assert_eq!(list[1]["name"], "beta");
    assert_eq!(list[1]["enabled"], false);
    let dumped = serde_json::to_string(&list).unwrap();
    assert!(!dumped.contains(&tmp.path().to_string_lossy().to_string()));
    assert!(!dumped.contains("pluginRoot"));

    let (st, nf) = resp_json(unmatched_plugin_not_found()).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(nf["code"], "not_found");
}

#[tokio::test]
async fn duplicate_plugin_name_fails_scan() {
    let tmp = TempDir::new().unwrap();
    write_plugin(tmp.path(), "dir-a", json!({ "apiVersion": "plugin-api-v1", "name": "dup", "switchKey": "plugin_a" }));
    write_plugin(tmp.path(), "dir-b", json!({ "apiVersion": "plugin-api-v1", "name": "dup", "switchKey": "plugin_b" }));
    assert!(scan_installed_plugins(tmp.path()).is_err());

    let (st, body) = resp_json(handle_portal_plugins_registry_bytes(
        tmp.path(), &Method::GET, &HeaderMap::new(), "/_portal/api/plugins", b"", &drive_auth(), 1024,
    ).await).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["code"], "plugin_list_failed");
}

#[tokio::test]
async fn toggle_success_412_and_rollback_on_hook_failure() {
    let tmp = TempDir::new().unwrap();
    let conf_path = tmp.path().join("plugins.conf");
    let orig = "# header\nplugin_ok=0\n";
    fs::write(&conf_path, orig).unwrap();

    let ok_dir = write_plugin(tmp.path(), "okp", json!({
        "apiVersion": "plugin-api-v1",
        "name": "okp",
        "switchKey": "plugin_ok",
        "lifecycleHooks": { "onEnable": "enable.sh" },
    }));
    write_exec_script(&ok_dir.join("enable.sh"), "#!/bin/sh\nexit 0\n");

    let (st, body) = toggle_plugin_switch(tmp.path(), "okp", true).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["plugin"]["enabled"], true);
    assert_eq!(fs::metadata(&conf_path).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(fs::read_to_string(&conf_path).unwrap().contains("plugin_ok=1"));

    let block_dir = write_plugin(tmp.path(), "blocked", json!({
        "apiVersion": "plugin-api-v1",
        "name": "blocked",
        "switchKey": "plugin_blocked",
        "initializerExtension": { "readStateHook": "prereq.sh" },
    }));
    write_exec_script(&block_dir.join("prereq.sh"), "#!/bin/sh\nprintf '{\"ready\":false,\"missing\":[\"tool\"],\"guide\":\"install\"}'\n");
    let (st, body) = toggle_plugin_switch(tmp.path(), "blocked", true).await;
    assert_eq!(st, StatusCode::PRECONDITION_FAILED);
    assert_eq!(body["code"], "prerequisites_not_met");

    let before_fail = fs::read_to_string(&conf_path).unwrap();
    let fail_dir = write_plugin(tmp.path(), "failp", json!({
        "apiVersion": "plugin-api-v1",
        "name": "failp",
        "switchKey": "plugin_fail",
        "lifecycleHooks": { "onEnable": "fail.sh" },
    }));
    write_exec_script(&fail_dir.join("fail.sh"), "#!/bin/sh\nexit 1\n");
    let (st, body) = toggle_plugin_switch(tmp.path(), "failp", true).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["code"], "lifecycle_hook_failed");
    assert_eq!(fs::read_to_string(&conf_path).unwrap(), before_fail);
}

#[tokio::test]
async fn toggle_http_guards() {
    let tmp = TempDir::new().unwrap();
    let path = "/_portal/api/plugins/demo/toggle";
    let (st, _) = resp_json(handle_portal_plugins_registry_bytes(tmp.path(), &Method::GET, &HeaderMap::new(), path, b"", &drive_auth(), 64).await).await;
    assert_eq!(st, StatusCode::METHOD_NOT_ALLOWED);
    let (st, b) = resp_json(handle_portal_plugins_registry_bytes(tmp.path(), &Method::POST, &same_origin_headers(), path, br#"{"enabled":true}"#, &watch_auth(), 64).await).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(b["code"], "forbidden_watch_role");
    let mut bad_origin = HeaderMap::new();
    bad_origin.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7320"));
    bad_origin.insert(header::ORIGIN, HeaderValue::from_static("http://evil.example"));
    let (st, b) = resp_json(handle_portal_plugins_registry_bytes(tmp.path(), &Method::POST, &bad_origin, path, br#"{"enabled":true}"#, &drive_auth(), 64).await).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(b["code"], "invalid_origin");
    let (st, b) = resp_json(handle_portal_plugins_registry_bytes(tmp.path(), &Method::POST, &same_origin_headers(), "/_portal/api/plugins/%E0%A4%A/toggle", br#"{"enabled":true}"#, &drive_auth(), 64).await).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(b["code"], "invalid_plugin_name");
    let (st, b) = resp_json(handle_portal_plugins_registry_bytes(tmp.path(), &Method::POST, &same_origin_headers(), path, br#"{"enabled":"yes"}"#, &drive_auth(), 64).await).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(b["code"], "invalid_body");
    let (st, b) = resp_json(handle_portal_plugins_registry_bytes(tmp.path(), &Method::POST, &same_origin_headers(), path, &[b'a'; 65], &drive_auth(), 64).await).await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(b["code"], "payload_too_large");
}

#[tokio::test]
async fn init_plugins_filters_project_scoped_and_enabled() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("plugins.conf"), "plugin_proj=1\nplugin_global=1\nplugin_off=0\n").unwrap();
    write_plugin(tmp.path(), "proj", json!({
        "apiVersion": "plugin-api-v1", "name": "proj", "switchKey": "plugin_proj",
        "initializerExtension": { "title": "Proj", "fields": [{ "key": "mode", "label": "Mode", "type": "string" }] },
    }));
    write_plugin(tmp.path(), "global", json!({
        "apiVersion": "plugin-api-v1", "name": "global", "switchKey": "plugin_global",
        "initializerExtension": { "readStateHook": "state.sh" },
    }));
    write_plugin(tmp.path(), "off", json!({
        "apiVersion": "plugin-api-v1", "name": "off", "switchKey": "plugin_off",
        "initializerExtension": { "postInitHook": "post.sh" },
    }));
    assert!(!is_project_scoped_initializer_extension(&json!({ "readStateHook": "state.sh" })));
    let (st, body) = resp_json(handle_init_plugins_api(tmp.path(), None).await).await;
    assert_eq!(st, StatusCode::OK);
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["pluginName"], "proj");
    assert_eq!(arr[0]["fields"][0]["type"], "text");
    assert!(arr[0].get("initialState").is_none());
}
