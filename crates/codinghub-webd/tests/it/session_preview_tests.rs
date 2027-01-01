use codinghub_webd::session_preview::{
    MAX_PREVIEW_CHARS, SessionStorageCache, SessionStoragePayload, handle_session_preview_request,
    handle_session_storage_request,
};
use http::{Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

async fn read_json(resp: http::Response<codinghub_webd::static_dist::RespBody>) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = resp.into_body().collect().await.expect("collect body").to_bytes();
    let val: Value = serde_json::from_slice(&bytes).expect("parse json");
    (status, val)
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, content).expect("write file");
}

#[tokio::test]
async fn preview_extracts_all_six_engines_and_aliases() {
    let tmp = TempDir::new().unwrap();
    let h = tmp.path();

    write_file(
        &h.join(".claude/projects/proj-a/cl-1.jsonl"),
        concat!(
            "not-json\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"thinking","text":"secret"},{"type":"text","text":"  claude   first  "}]}}"#, "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"ls"},{"type":"text","text":"claude last"}]}}"#, "\n",
        ),
    );
    write_file(
        &h.join(".codex/sessions/2026/01/rollout-cx-1.jsonl"),
        concat!(
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"codex first"}}"#, "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"text","text":"codex last"}]}}"#, "\n",
        ),
    );
    write_file(
        &h.join(".gemini/antigravity-cli/brain/ag-1/.system_generated/logs/transcript_full.jsonl"),
        concat!(
            r#"{"type":"USER_INPUT","content":"<USER_REQUEST>\nagy first\n</USER_REQUEST>"}"#, "\n",
            r#"{"type":"GENERIC","content":"ignored"}"#, "\n",
            r#"{"type":"PLANNER_RESPONSE","content":"agy last"}"#, "\n",
        ),
    );
    write_file(
        &h.join(".pi/agent/sessions/s-pi-1.jsonl"),
        r#"{"role":"user","content":"pi single"}"#,
    );
    write_file(
        &h.join(".omp/agent/sessions/s-omp-1.jsonl"),
        concat!(
            r#"{"type":"message","role":"user","content":"omp first"}"#, "\n",
            r#"{"type":"message","role":"assistant","content":"omp last"}"#, "\n",
        ),
    );
    write_file(
        &h.join(".kimi-code/sessions/ws/wire-km-1.jsonl"),
        concat!(
            r#"{"type":"context.append_message","message":{"role":"user","content":"kimi first"}}"#, "\n",
            r#"{"type":"context.append_message","message":{"role":"assistant","content":"kimi last"}}"#, "\n",
        ),
    );

    let uri = "/_portal/api/sessions/preview?ids=claude-code:cl-1,codex::cx-1&ids=antigravity-cli:ag-1,pi:pi-1,omp:omp-1,kimi-code:km-1";
    let (status, body) = read_json(handle_session_preview_request(&Method::GET, uri, h)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    let p = &body["previews"];
    assert_eq!(p["claude-code:cl-1"]["firstLine"], "claude first");
    assert_eq!(p["claude-code:cl-1"]["lastLine"], "claude last");
    assert_eq!(p["cl-1"]["lastLine"], "claude last");
    assert_eq!(p["codex::cx-1"]["firstLine"], "codex first");
    assert_eq!(p["cx-1"]["lastLine"], "codex last");
    assert_eq!(p["antigravity-cli:ag-1"]["firstLine"], "agy first");
    assert_eq!(p["ag-1"]["lastLine"], "agy last");
    assert_eq!(p["pi:pi-1"]["firstLine"], "pi single");
    assert_eq!(p["pi:pi-1"]["lastLine"], "");
    assert_eq!(p["omp:omp-1"]["firstLine"], "omp first");
    assert_eq!(p["omp:omp-1"]["lastLine"], "omp last");
    assert_eq!(p["kimi-code:km-1"]["firstLine"], "kimi first");
    assert_eq!(p["kimi-code:km-1"]["lastLine"], "kimi last");
}

#[tokio::test]
async fn preview_truncates_long_text_and_handles_empty_and_method() {
    let tmp = TempDir::new().unwrap();
    let h = tmp.path();
    let long_msg = "a".repeat(MAX_PREVIEW_CHARS + 30);
    write_file(
        &h.join(".claude/projects/p/long1.jsonl"),
        &format!(r#"{{"role":"user","content":"{long_msg}"}}"#),
    );

    let (st_empty, b_empty) = read_json(handle_session_preview_request(&Method::GET, "/_portal/api/sessions/preview", h)).await;
    assert_eq!(st_empty, StatusCode::OK);
    assert_eq!(b_empty["previews"], serde_json::json!({}));

    let (st_post, b_post) = read_json(handle_session_preview_request(&Method::POST, "/_portal/api/sessions/preview", h)).await;
    assert_eq!(st_post, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(b_post["code"], "method_not_allowed");

    let (st, b) = read_json(handle_session_preview_request(&Method::GET, "/_portal/api/sessions/preview?ids=claude:long1", h)).await;
    assert_eq!(st, StatusCode::OK);
    let first = b["previews"]["claude:long1"]["firstLine"].as_str().unwrap();
    assert_eq!(first.chars().count(), MAX_PREVIEW_CHARS);
    assert!(first.ends_with('…'));
    assert_eq!(b["previews"]["claude:long1"]["lastLine"], "");
}

#[tokio::test]
async fn preview_rejects_invalid_ids_and_over_limit() {
    let tmp = TempDir::new().unwrap();
    let h = tmp.path();
    for bad in ["..", ".", "a..b", "a/b", "a%2Fb", "a%5Cb", "bad!agent:ok1", "claude:bad$id"] {
        let uri = format!("/_portal/api/sessions/preview?ids={bad}");
        let (st, b) = read_json(handle_session_preview_request(&Method::GET, &uri, h)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400 for {bad}");
        assert_eq!(b["code"], "invalid_session_id", "bad code for {bad}");
    }
    let many = (0..51).map(|i| format!("s{i}")).collect::<Vec<_>>().join(",");
    let uri = format!("/_portal/api/sessions/preview?ids={many}");
    let (st, b) = read_json(handle_session_preview_request(&Method::GET, &uri, h)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(b["code"], "invalid_session_id");
}

#[cfg(unix)]
#[tokio::test]
async fn preview_blocks_symlink_escape_with_403() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let h = tmp.path();
    let secret = h.join("outside.jsonl");
    write_file(&secret, r#"{"role":"user","content":"MUST NOT READ"}"#);

    let proj = h.join(".claude/projects/p1");
    fs::create_dir_all(&proj).unwrap();
    symlink(&secret, proj.join("sym1.jsonl")).unwrap();

    let (st, b) = read_json(handle_session_preview_request(&Method::GET, "/_portal/api/sessions/preview?ids=claude:sym1", h)).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(b["code"], "forbidden_path");

    let outside_dir = h.join("outside_dir");
    write_file(&outside_dir.join("dirsym.jsonl"), r#"{"role":"user","content":"MUST NOT READ"}"#);
    symlink(&outside_dir, h.join(".claude/projects/linkdir")).unwrap();

    let (st2, b2) = read_json(handle_session_preview_request(&Method::GET, "/_portal/api/sessions/preview?ids=claude:dirsym", h)).await;
    assert_eq!(st2, StatusCode::FORBIDDEN);
    assert_eq!(b2["code"], "forbidden_path");
}

#[tokio::test]
async fn storage_measures_caches_and_never_leaks_paths() {
    let tmp = TempDir::new().unwrap();
    let h = tmp.path();
    let proc_root = h.join("proc");
    let home_str = h.to_string_lossy().into_owned();
    let mut cache = SessionStorageCache::new();

    write_file(&h.join(".gemini/antigravity-cli/conversations/ag-s1.db"), "1234567890");
    write_file(&h.join(".gemini/antigravity-cli/conversations/ag-s1.db-wal"), "12345");
    write_file(&h.join(".gemini/antigravity-cli/brain/ag-s1/.system_generated/logs/transcript_full.jsonl"), "abc");
    write_file(&proc_root.join("42/status"), "State:\tS (sleeping)\nVmRSS:\t   20480 kB\n");
    write_file(&proc_root.join("99/status"), "State:\tZ (zombie)\nVmRSS:\t   10240 kB\n");

    let (st_m, b_m) = read_json(handle_session_storage_request(&Method::POST, "/_portal/api/sessions/storage", h, &proc_root, &mut cache)).await;
    assert_eq!(st_m, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(b_m["code"], "method_not_allowed");

    let (st_e, b_e) = read_json(handle_session_storage_request(&Method::GET, "/_portal/api/sessions/storage?engine=bad!&nativeId=a", h, &proc_root, &mut cache)).await;
    assert_eq!(st_e, StatusCode::BAD_REQUEST);
    assert_eq!(b_e["code"], "invalid_engine");

    let (st_n, b_n) = read_json(handle_session_storage_request(&Method::GET, "/_portal/api/sessions/storage?engine=agy&nativeId=../x", h, &proc_root, &mut cache)).await;
    assert_eq!(st_n, StatusCode::BAD_REQUEST);
    assert_eq!(b_n["code"], "invalid_native_id");

    let (st_p, b_p) = read_json(handle_session_storage_request(&Method::GET, "/_portal/api/sessions/storage?engine=zcode&nativeId=z1&fgPid=0", h, &proc_root, &mut cache)).await;
    assert_eq!(st_p, StatusCode::BAD_REQUEST);
    assert_eq!(b_p["code"], "invalid_fg_pid");

    let uri = "/_portal/api/sessions/storage?engine=agy&nativeId=ag-s1";
    let (st1, b1) = read_json(handle_session_storage_request(&Method::GET, uri, h, &proc_root, &mut cache)).await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(b1["cached"], false);
    assert_eq!(b1["dbBytes"], 15);
    assert_eq!(b1["jsonlBytes"], 3);
    assert_eq!(b1["bytes"], 18);
    let dumped = serde_json::to_string(&b1).unwrap();
    assert!(!dumped.contains(&home_str));
    assert!(!dumped.contains("jsonlPath"));
    assert!(!dumped.contains("dbPath"));

    let (st2, b2) = read_json(handle_session_storage_request(&Method::GET, uri, h, &proc_root, &mut cache)).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(b2["cached"], true);
    assert_eq!(b2["bytes"], 18);

    let (st_z, b_z) = read_json(handle_session_storage_request(&Method::GET, "/_portal/api/sessions/storage?engine=zcode&nativeId=z1&fgPid=42", h, &proc_root, &mut cache)).await;
    assert_eq!(st_z, StatusCode::OK);
    assert_eq!(b_z["rssMb"], 20);
    assert_eq!(b_z["displayLabel"], "RSS 20 MB");

    let (_, b_zz) = read_json(handle_session_storage_request(&Method::GET, "/_portal/api/sessions/storage?engine=zcode&nativeId=z2&fgPid=99", h, &proc_root, &mut cache)).await;
    assert!(b_zz["rssMb"].is_null());
}

#[test]
fn storage_cache_evicts_fifo() {
    let mut cache = SessionStorageCache::with_limits(15_000, 2);
    cache.insert("k1".into(), SessionStoragePayload { bytes: Some(1), ..Default::default() }, 100);
    cache.insert("k2".into(), SessionStoragePayload { bytes: Some(2), ..Default::default() }, 100);
    cache.insert("k3".into(), SessionStoragePayload { bytes: Some(3), ..Default::default() }, 100);
    assert!(cache.get("k1", 200).is_none());
    assert_eq!(cache.get("k2", 200).unwrap().bytes, Some(2));
    assert_eq!(cache.get("k3", 200).unwrap().bytes, Some(3));
    assert!(cache.get("k2", 15_101).is_none());
}
