use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::Path;

use ovis_store_primitives::{
    AgentSessionInfo, InMemoryAttributeBackend, OutputZstd, PreferenceStore,
    PreferencesHttpRequest, ResumeLock, ResumeLockRegistry, copy_file_attributes_bool,
    damaged_copy, find_project_favicon, handle_preferences_request, holds_document,
    is_unsupported_errno, opens_zstd_stream, private_group, private_state_refusal,
    read_state_document, resume_session_id, set_aside_damaged, stored_session_of_launch,
    sync_directory, within_retention_budget, write_private_state, write_state_document,
};
use serde_json::{Value, json};

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    let mut pref_stores: HashMap<String, PreferenceStore> = HashMap::new();
    let mut zstd_streams: HashMap<String, OutputZstd> = HashMap::new();
    let lock_registry = ResumeLockRegistry::new();
    let mut active_locks: HashMap<String, ResumeLock> = HashMap::new();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(cmd) => dispatch(
                &cmd,
                &mut pref_stores,
                &mut zstd_streams,
                &lock_registry,
                &mut active_locks,
            ),
            Err(e) => json!({ "ok": false, "error": format!("bad json: {e}") }),
        };
        if writeln!(out, "{resp}").is_err() || out.flush().is_err() {
            break;
        }
    }
}

fn dispatch(
    cmd: &Value,
    pref_stores: &mut HashMap<String, PreferenceStore>,
    zstd_streams: &mut HashMap<String, OutputZstd>,
    lock_registry: &ResumeLockRegistry,
    active_locks: &mut HashMap<String, ResumeLock>,
) -> Value {
    let op = cmd.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        // ---- state_document ----
        "state_doc_read" => {
            let path = cmd["path"].as_str().unwrap_or("");
            match read_state_document(Path::new(path)) {
                Ok(doc) => json!({ "ok": true, "result": doc }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "state_doc_write" => {
            let path = cmd["path"].as_str().unwrap_or("");
            let text = cmd["text"].as_str().unwrap_or("");
            let keep_damaged = cmd["keepDamaged"].as_bool().unwrap_or(false);
            match write_state_document(Path::new(path), text, keep_damaged) {
                Ok(()) => json!({ "ok": true, "result": null }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "state_doc_set_aside" => {
            let path = cmd["path"].as_str().unwrap_or("");
            let iso = cmd["iso"].as_str().unwrap_or("2026-10-26T07:06:23.123Z");
            match set_aside_damaged(Path::new(path), iso) {
                Ok(aside) => json!({ "ok": true, "result": aside.to_string_lossy() }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "state_doc_holds" => {
            let path = cmd["path"].as_str().unwrap_or("");
            let text = cmd["text"].as_str().unwrap_or("");
            json!({ "ok": true, "result": holds_document(Path::new(path), text) })
        }
        "state_doc_damaged_copy" => {
            let path = cmd["path"].as_str().unwrap_or("");
            json!({ "ok": true, "result": damaged_copy(Path::new(path)).to_string_lossy() })
        }

        // ---- private_state ----
        "private_state_refusal" => {
            let path = cmd["path"].as_str().unwrap_or("");
            let platform = cmd["platform"].as_str().unwrap_or("linux");
            let uid = cmd["uid"].as_u64().map(|v| v as u32);
            let repair = cmd["repair"].as_bool().unwrap_or(true);
            json!({ "ok": true, "result": private_state_refusal(Path::new(path), platform, uid, repair) })
        }
        "private_state_write" => {
            let path = cmd["path"].as_str().unwrap_or("");
            let value = &cmd["value"];
            let platform = cmd["platform"].as_str().unwrap_or("linux");
            let preserve = cmd["preservePermissions"].as_bool().unwrap_or(false);
            match write_private_state(Path::new(path), value, platform, preserve) {
                Ok(res) => json!({ "ok": true, "result": res }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "private_state_sync_dir" => {
            let dir = cmd["dir"].as_str().unwrap_or("");
            let platform = cmd["platform"].as_str().unwrap_or("linux");
            json!({ "ok": true, "result": sync_directory(Path::new(dir), platform) })
        }
        "private_group" => {
            let user = cmd["user"].as_str().unwrap_or("");
            let gid = cmd["gid"].as_u64().unwrap_or(0) as u32;
            let groups = cmd["groups"].as_str().unwrap_or("");
            let passwd = cmd["passwd"].as_str().unwrap_or("");
            let nsswitch = cmd["nsswitch"].as_str().unwrap_or("");
            json!({ "ok": true, "result": private_group(user, gid, groups, passwd, nsswitch) })
        }

        // ---- preferences ----
        "pref_open" => {
            let id = cmd["id"].as_str().unwrap_or("default").to_string();
            let dir = cmd["dir"].as_str().unwrap_or("");
            let store = PreferenceStore::new(dir);
            let snap = store.get();
            pref_stores.insert(id, store);
            json!({ "ok": true, "result": snap })
        }
        "pref_http" => {
            let id = cmd["id"].as_str().unwrap_or("default");
            let Some(store) = pref_stores.get_mut(id) else {
                return json!({ "ok": false, "error": "unknown store id" });
            };
            let method = cmd["method"].as_str().unwrap_or("GET").to_string();
            let body = cmd["body"].as_str().unwrap_or("").to_string();
            let mut headers = HashMap::new();
            if let Some(obj) = cmd.get("headers").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Some(vs) = v.as_str() {
                        headers.insert(k.clone(), vs.to_string());
                    }
                }
            }
            let req = PreferencesHttpRequest {
                method,
                body,
                headers,
            };
            let resp = handle_preferences_request(&req, store);
            json!({
                "ok": true,
                "result": {
                    "status": resp.status,
                    "body": resp.body,
                    "cacheControl": resp.cache_control,
                }
            })
        }
        "pref_close" => {
            let id = cmd["id"].as_str().unwrap_or("default");
            pref_stores.remove(id);
            json!({ "ok": true, "result": null })
        }

        // ---- retention_budget ----
        "retention_budget" => {
            let value = &cmd["value"];
            let limit = cmd["limit"].as_u64().unwrap_or(0) as usize;
            json!({ "ok": true, "result": within_retention_budget(value, limit) })
        }

        // ---- output_zstd ----
        "zstd_open" => {
            let id = cmd["id"].as_str().unwrap_or("default").to_string();
            zstd_streams.insert(id, OutputZstd::new());
            json!({ "ok": true, "result": null })
        }
        "zstd_compress" => {
            let id = cmd["id"].as_str().unwrap_or("default");
            let text = cmd["text"].as_str().unwrap_or("");
            let Some(stream) = zstd_streams.get_mut(id) else {
                return json!({ "ok": false, "error": "unknown zstd stream" });
            };
            match stream.compress_base64(text) {
                Ok(b64) => json!({
                    "ok": true,
                    "result": {
                        "base64": b64,
                        "opens": opens_zstd_stream(&b64),
                        "bytes": text.len(),
                    }
                }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "zstd_close" => {
            let id = cmd["id"].as_str().unwrap_or("default");
            if let Some(mut stream) = zstd_streams.remove(id) {
                stream.close();
            }
            json!({ "ok": true, "result": null })
        }

        // ---- file_attributes ----
        "file_attrs_copy" => {
            let platform = cmd["platform"].as_str().unwrap_or("linux");
            let mut backend = InMemoryAttributeBackend::new();
            backend.darwin_acl_mode = cmd["darwinAclMode"].as_bool().unwrap_or(false);
            if let Some(err) = cmd["aclCopyError"].as_i64() {
                backend.acl_copy_error = Some(err as i32);
            }
            if let Some(obj) = cmd["fromAttrs"].as_object() {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        backend.insert_attr(1, k.clone(), s.as_bytes().to_vec());
                    }
                }
            }
            if let Some(obj) = cmd["toAttrs"].as_object() {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        backend.insert_attr(2, k.clone(), s.as_bytes().to_vec());
                    }
                }
            }
            if let Some(errno) = cmd["fromListErr"].as_i64() {
                backend.list_errors.insert(1, errno as i32);
            }
            if let Some(errno) = cmd["toListErr"].as_i64() {
                backend.list_errors.insert(2, errno as i32);
            }
            if let Some(arr) = cmd["setErrors"].as_array() {
                for item in arr {
                    if let Some(name) = item.as_str() {
                        backend.set_errors.insert((2, name.to_string()), 13);
                    }
                }
            }
            if let Some(arr) = cmd["removeErrors"].as_array() {
                for item in arr {
                    if let Some(name) = item.as_str() {
                        backend.remove_errors.insert((2, name.to_string()), 13);
                    }
                }
            }
            let ok = copy_file_attributes_bool(&mut backend, 1, 2, platform);
            let final_to: HashMap<String, String> = backend
                .attrs_of(2)
                .into_iter()
                .map(|(k, v)| (k, String::from_utf8_lossy(&v).into_owned()))
                .collect();
            json!({
                "ok": true,
                "result": {
                    "copied": ok,
                    "toAttrs": final_to,
                    "unsupported95": is_unsupported_errno(platform, 95),
                    "unsupported45": is_unsupported_errno(platform, 45),
                }
            })
        }

        // ---- project_favicon ----
        "project_favicon" => {
            let root = cmd["root"].as_str().unwrap_or("");
            let found = find_project_favicon(root);
            json!({ "ok": true, "result": found })
        }

        // ---- session_resume ----
        "session_stored_launch" => {
            let harness = cmd["harness"].as_str().unwrap_or("");
            let args: Vec<String> = cmd["args"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            json!({ "ok": true, "result": stored_session_of_launch(harness, &args) })
        }
        "session_resume_id" => {
            let harness = cmd["harness"].as_str().unwrap_or("");
            let info: Option<AgentSessionInfo> = cmd
                .get("info")
                .and_then(|v| if v.is_null() { None } else { Some(v) })
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            json!({ "ok": true, "result": resume_session_id(harness, info.as_ref()) })
        }
        "session_lock" => {
            let handle = cmd["handle"].as_str().unwrap_or("h").to_string();
            let harness = cmd["harness"].as_str().unwrap_or("");
            let session = cmd["session"].as_str().unwrap_or("");
            match lock_registry.lock(harness, session) {
                Some(lock) => {
                    let matched = lock.matches(harness, session);
                    active_locks.insert(handle, lock);
                    json!({ "ok": true, "result": { "acquired": true, "matches": matched } })
                }
                None => json!({ "ok": true, "result": { "acquired": false, "matches": false } }),
            }
        }
        "session_unlock" => {
            let handle = cmd["handle"].as_str().unwrap_or("h");
            let removed = active_locks.remove(handle).is_some();
            json!({ "ok": true, "result": removed })
        }

        _ => json!({ "ok": false, "error": format!("unknown op '{op}'") }),
    }
}
