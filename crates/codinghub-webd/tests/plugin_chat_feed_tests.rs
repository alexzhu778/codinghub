use base64::Engine;
use codinghub_webd::plugin_chat_feed::{
    clean_decision_question, get_chat_feed_messages, is_allowed_chat_feed_action,
    is_chat_feed_plugin_name, list_chat_feed_plugins, parse_pagination_query, perform_chat_feed_action,
    resolve_plugin_hook_file, sanitize_chat_messages, sanitize_chat_resource_preview,
    sanitize_http_resource_url, sanitize_pending_actions, sanitize_send_attachments,
};
use serde_json::{Map, Value, json};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tempfile::tempdir;
use tokio::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::const_new(());

fn write_mock_plugin(root: &Path, name: &str, ext: &str, status_sh: &str, control_sh: &str) {
    let pdir = root.join(name);
    fs::create_dir_all(&pdir).unwrap();
    fs::write(
        root.join("plugins.conf"),
        format!("plugin_{name}=1\n"),
    )
    .unwrap();
    let (sh, ch) = (format!("status.{ext}"), format!("control.{ext}"));
    fs::write(
        pdir.join("plugin.json"),
        serde_json::to_string_pretty(&json!({
            "apiVersion": "plugin-api-v1",
            "name": name,
            "switchKey": format!("plugin_{name}"),
            "chatFeedExtension": {
                "title": "Mock Feed",
                "statusHook": &sh,
                "controlHook": &ch
            }
        }))
        .unwrap(),
    )
    .unwrap();
    for (file, body) in [(sh.as_str(), status_sh), (ch.as_str(), control_sh)] {
        let p = pdir.join(file);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn decision_question_redacts_all_secret_classes_and_normalizes() {
    let raw = "  line1\n\tline2\x07 [CH-ID:abc-123] CH-ID:xyz.99 https://alice:s3cr3t@example.com/a ";
    let out = clean_decision_question(raw);
    assert!(!out.contains('\n') && !out.contains('\x07'));
    assert!(!out.contains("abc-123") && !out.contains("xyz.99"));
    assert!(!out.contains("alice") && !out.contains("s3cr3t"));
    assert!(out.contains("https://[密钥已删除]@example.com/a"));

    let out2 = clean_decision_question("Bearer abcdef123456 Bearer abcd");
    assert!(out2.contains("Bearer [密钥已删除]"));
    assert!(out2.contains("Bearer abcd"));

    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.signature123==";
    assert_eq!(clean_decision_question(jwt), "[密钥已删除]");

    for tok in [
        "sk-1234abcd",
        "sk_live_abcd1234",
        "sk_test_abcd1234",
        "ghp_abcd1234",
        "gho_abcd1234",
        "ghs_abcd1234",
        "ghu_abcd1234",
        "ghr_abcd1234",
        "github_pat_abcd1234",
        "glpat-abcd1234",
        "AIzaSyAbcd1234",
        "AKIAABCD1234",
        "xoxb-abcd-1234",
    ] {
        assert_eq!(clean_decision_question(tok), "[密钥已删除]", "failed for {tok}");
    }

    let named = r#"password="my secret!" api_key='k123' token=abcd1234, 密码：hello"#;
    let out3 = clean_decision_question(named);
    assert!(out3.contains(r#"password="[密钥已删除]""#));
    assert!(out3.contains("api_key='[密钥已删除]'"));
    assert!(out3.contains("token=[密钥已删除],"));
    assert!(out3.contains("密码：hello"));
}

#[test]
fn decision_question_4000_boundary_drops_split_word_and_caps_at_160() {
    let prefix = format!("{} ", "a".repeat(3996));
    let input = format!("{prefix}sk-1234567890abcdef");
    let out = clean_decision_question(&input);
    assert!(!out.contains("sk-"));
    assert_eq!(out.chars().count(), 160);

    let with_secret_head = format!("sk-1234567890 {}", "b".repeat(300));
    let out2 = clean_decision_question(&with_secret_head);
    assert!(out2.starts_with("[密钥已删除] "));
    assert_eq!(out2.chars().count(), 160);
}

#[test]
fn validators_and_sanitizers_enforce_limits() {
    assert!(is_chat_feed_plugin_name("my-plugin.1_a"));
    assert!(!is_chat_feed_plugin_name("../evil"));
    assert!(!is_chat_feed_plugin_name(""));
    assert!(is_allowed_chat_feed_action("send_message"));
    assert!(is_allowed_chat_feed_action("select_model"));
    assert!(!is_allowed_chat_feed_action("get_messages"));

    let pag = parse_pagination_query(Some("50"), Some("msg-1:a._"), Some("0")).unwrap();
    assert_eq!(pag.get("limit"), Some(&json!(50)));
    assert_eq!(pag.get("sinceRev"), Some(&json!(0)));
    assert_eq!(parse_pagination_query(Some("0"), None, None).unwrap_err().1, "invalid_limit");
    assert_eq!(parse_pagination_query(None, Some("bad space"), None).unwrap_err().1, "invalid_before");
    assert_eq!(parse_pagination_query(None, None, Some("-1")).unwrap_err().1, "invalid_since_rev");

    assert!(sanitize_http_resource_url("https://example.com/a").is_some());
    assert!(sanitize_http_resource_url("http://example.com").is_some());
    assert!(sanitize_http_resource_url("javascript:alert(1)").is_none());
    assert!(sanitize_http_resource_url("file:///etc/passwd").is_none());
    assert!(sanitize_http_resource_url(&format!("https://a.co/{}", "x".repeat(2050))).is_none());
    assert!(sanitize_http_resource_url("https://example.com/\n").is_none());

    let big = "中".repeat(1_000_000);
    let prev = sanitize_chat_resource_preview(
        "https://example.com/doc",
        Some(&json!({ "supported": true, "kind": "markdown", "content": big })),
    );
    assert_eq!(prev["truncated"], json!(true));
    assert!(prev["content"].as_str().unwrap().len() <= 2 * 1024 * 1024);

    let msgs: Vec<Value> = (0..520)
        .map(|i| json!({ "id": format!("m{i}"), "role": "user", "text": "hi", "images": vec![json!({"src": "https://img.example/a.png"}); 10] }))
        .collect();
    let sm = sanitize_chat_messages(Some(&Value::Array(msgs)));
    assert_eq!(sm.len(), 500);
    assert_eq!(sm[0]["images"].as_array().unwrap().len(), 8);

    let cards: Vec<Value> = (0..12)
        .map(|i| json!({
            "id": format!("c{i}"),
            "title": "Confirm",
            "buttons": (0..8).map(|b| json!({"id": format!("b{b}"), "label": "OK", "variant": "primary"})).collect::<Vec<_>>()
        }))
        .collect();
    let sp = sanitize_pending_actions(Some(&Value::Array(cards)));
    assert_eq!(sp.len(), 10);
    assert_eq!(sp[0]["buttons"].as_array().unwrap().len(), 6);
}

#[test]
fn attachment_validation_enforces_count_mime_and_size_caps() {
    let tiny = base64::engine::general_purpose::STANDARD.encode(b"pngdata");
    let ok = sanitize_send_attachments(Some(&json!([
        { "name": "a/b.png", "mimeType": "image/png", "dataBase64": format!("data:image/png;base64,{tiny}") }
    ])))
    .unwrap();
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0]["name"], json!("a_b.png"));

    let five: Vec<Value> = (0..5)
        .map(|_| json!({ "mimeType": "image/png", "dataBase64": tiny }))
        .collect();
    assert_eq!(sanitize_send_attachments(Some(&Value::Array(five))).unwrap_err().1, "too_many_attachments");
    assert_eq!(
        sanitize_send_attachments(Some(&json!([{ "mimeType": "image/svg+xml", "dataBase64": tiny }]))).unwrap_err().1,
        "invalid_attachment_type"
    );

    let over_5m = base64::engine::general_purpose::STANDARD.encode(vec![1u8; 5 * 1024 * 1024 + 1]);
    assert_eq!(
        sanitize_send_attachments(Some(&json!([{ "mimeType": "image/png", "dataBase64": over_5m }]))).unwrap_err().1,
        "attachment_too_large"
    );

    let exact_4m = base64::engine::general_purpose::STANDARD.encode(vec![2u8; 4 * 1024 * 1024]);
    let over_10m = json!([
        { "mimeType": "image/png", "dataBase64": exact_4m },
        { "mimeType": "image/jpeg", "dataBase64": exact_4m },
        { "mimeType": "image/webp", "dataBase64": exact_4m },
    ]);
    assert_eq!(sanitize_send_attachments(Some(&over_10m)).unwrap_err().1, "attachments_total_too_large");
}

#[test]
fn hook_path_rejects_escape() {
    let dir = tempdir().unwrap();
    let plugin_root = dir.path().join("plug");
    fs::create_dir_all(&plugin_root).unwrap();
    fs::write(dir.path().join("outside.mjs"), "export {};").unwrap();
    fs::write(plugin_root.join("ok.mjs"), "export {};").unwrap();
    assert!(resolve_plugin_hook_file(&plugin_root, "ok.mjs").is_ok());
    assert_eq!(resolve_plugin_hook_file(&plugin_root, "../outside.mjs"), Err("escape"));
}

#[tokio::test]
async fn action_rejects_can_send_false_and_passes_through_423_delivery_locked() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempdir().unwrap();
    write_mock_plugin(
        dir.path(),
        "demo",
        "sh",
        "#!/bin/sh\nprintf '%s\\n' '{\"ready\":true,\"connected\":true,\"seats\":[{\"id\":\"ro\",\"label\":\"RO\",\"status\":\"online\",\"capabilities\":{\"canSend\":false}},{\"id\":\"rw\",\"label\":\"RW\",\"status\":\"online\",\"capabilities\":{\"canSend\":true}}]}'\n",
        "#!/bin/sh\nprintf '%s\\n' '{\"statusCode\":423,\"code\":\"DELIVERY_LOCKED\",\"message\":\"locked\",\"deliveryLock\":{\"phase\":\"delivering_locked\",\"countdownSec\":12}}'\n",
    );
    let prev = std::env::var_os("CODINGHUB_PLUGINS_DIR");
    unsafe { std::env::set_var("CODINGHUB_PLUGINS_DIR", dir.path()); }

    let bad_send: Map<String, Value> = json!({"action":"send_message","seatId":"ro","text":"hi"}).as_object().unwrap().clone();
    assert_eq!(perform_chat_feed_action("demo", &bad_send, dir.path()).await.unwrap_err().code, "send_not_supported");

    let bad_trig: Map<String, Value> = json!({"action":"trigger_action","seatId":"ro","actionId":"a1","buttonId":"b1"}).as_object().unwrap().clone();
    assert_eq!(perform_chat_feed_action("demo", &bad_trig, dir.path()).await.unwrap_err().code, "action_not_supported");

    let locked: Map<String, Value> = json!({"action":"send_message","seatId":"rw","text":"hi"}).as_object().unwrap().clone();
    let err = perform_chat_feed_action("demo", &locked, dir.path()).await.unwrap_err();
    assert_eq!(err.status, 423);
    assert_eq!(err.code, "delivery_locked");
    assert_eq!(err.extra.get("deliveryLock").and_then(|v| v.get("countdownSec")), Some(&json!(12)));

    assert_eq!(get_chat_feed_messages("demo", "bad\nid", dir.path(), None, None, None).await.unwrap_err().code, "invalid_seat_id");

    match prev {
        Some(v) => unsafe { std::env::set_var("CODINGHUB_PLUGINS_DIR", v); },
        None => unsafe { std::env::remove_var("CODINGHUB_PLUGINS_DIR"); },
    }
}

#[tokio::test]
async fn mjs_hooks_fail_closed() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempdir().unwrap();
    let status_sh = "#!/bin/sh\nprintf '%s\\n' '{\"ready\":true,\"connected\":true,\"seats\":[{\"id\":\"rw\",\"label\":\"RW\",\"status\":\"online\",\"capabilities\":{\"canSend\":true}}]}'\n";
    let control_sh = "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"messages\":[]}'\n";
    write_mock_plugin(dir.path(), "mjs-demo", "mjs", status_sh, control_sh);
    let prev = std::env::var_os("CODINGHUB_PLUGINS_DIR");
    unsafe { std::env::set_var("CODINGHUB_PLUGINS_DIR", dir.path()); }
    let feeds = list_chat_feed_plugins(dir.path()).await.unwrap();
    let refresh: Map<String, Value> = json!({"action":"refresh"}).as_object().unwrap().clone();
    let act_err = perform_chat_feed_action("mjs-demo", &refresh, dir.path()).await.unwrap_err();
    let msg_err = get_chat_feed_messages("mjs-demo", "rw", dir.path(), None, None, None).await.unwrap_err();
    unsafe { match prev { Some(v) => std::env::set_var("CODINGHUB_PLUGINS_DIR", v), None => std::env::remove_var("CODINGHUB_PLUGINS_DIR") } }
    assert_eq!((feeds.len(), &feeds[0]["ready"], &feeds[0]["seats"]), (1, &json!(false), &json!([])));
    assert_eq!((act_err.status, act_err.code, act_err.error.as_str()), (500, "control_hook_failed", "插件控制钩子执行失败"));
    assert_eq!((msg_err.status, msg_err.code, msg_err.error.as_str()), (500, "control_hook_failed", "插件消息读取钩子执行失败"));
}
