//! Group 1 System, UI, Session (501 until Track B), and Preferences endpoints.
//! - `GET /api/health`
//! - `GET /api/system` (1:1 port of `system-stats.ts`, on-demand sampler)
//! - `GET /api/herdr-ui` (1:1 port of `herdr-ui.ts` + `herdr-keys.ts`)
//! - `GET /api/session` (`501 not_implemented` until `supervisor2` lands `session_hub.rs`)
//! - `GET /api/preferences` (`ovis_store_primitives::preferences::handle_preferences_request`)

use crate::herdr_ui::read_herdr_ui;
use crate::routes::{api_error, blocking_error_response, json_utf8_with_headers};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use ovis_store_primitives::preferences::{
    handle_preferences_request, preferences_for_client, PreferenceStore, PreferencesHttpRequest,
};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};

/// `GET /api/health`
pub async fn get_health(headers: HeaderMap, State(state): State<AppState>) -> Response {
    let ping = state.herdr.call("hello", json!({})).await;
    let herdr = match ping {
        Ok(val) => {
            let core_name = val
                .get("core")
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("herdr-core");
            let version = val
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("0.1.21");
            json!({
                "ok": true,
                "version": version,
                "core": core_name,
                "attachable": true,
            })
        }
        Err(err) => json!({
            "ok": false,
            "version": Value::Null,
            "core": Value::Null,
            "attachable": false,
            "error": err.to_string(),
        }),
    };

    let role = crate::routes::ws::resolved_role_name(&headers);
    let approvals = state.session_hub.approvals_health();

    let body = json!({
        "ok": true,
        "herdr": herdr,
        "approvals": approvals,
        "auth": {
            "required": false,
            "authenticated": true,
            "via": "header",
            "role": role,
        },
        "version": state.config.version,
        "security": {
            "token_configured": false,
            "pairing_gate": "open",
            "bind_scope": "loopback",
            "observed_ingress": "loopback",
            "public_exposure": "unknown",
        },
        "web_ui": {
            "boot_id": state.config.boot_id,
            "revision": std::env::var("OVIS_REVISION").ok(),
        },
        "capabilities": {
            "session_history": false,
            "side_question": false,
            "omp_btw": false,
            "omo_tasks": false,
        },
    });

    json_utf8_with_headers(
        StatusCode::OK,
        &[(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        &body,
    )
}

/// `GET /api/system` — on-demand sampler (`system_stats.rs`, 1:1 port of `system-stats.ts`).
pub async fn get_system(State(state): State<AppState>) -> Response {
    let report = state.system_sampler.read().await;
    json_utf8_with_headers(
        StatusCode::OK,
        &[(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        &report,
    )
}

/// `GET /api/herdr-ui` — 1:1 port of `herdr-ui.ts` + `herdr-keys.ts`.
pub async fn get_herdr_ui(State(state): State<AppState>) -> Response {
    let path = state.config.herdr_config_path.clone();
    match state
        .blocking
        .run(move || read_herdr_ui(path.as_deref()))
        .await
    {
        Ok(cfg) => json_utf8_with_headers(
            StatusCode::OK,
            &[(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            &cfg,
        ),
        Err(err) => blocking_error_response(err),
    }
}

/// `GET /api/session` — serves authoritative browser snapshot wrapped in `{ "snapshot": ... }` (matches upstream Ovis).
pub async fn get_session(State(state): State<AppState>) -> Response {
    match state.session_hub.client_snapshot(true).await {
        Ok(snapshot) => json_utf8_with_headers(
            StatusCode::OK,
            &[(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            &json!({ "snapshot": snapshot }),
        ),
        Err(err) => api_error(
            StatusCode::BAD_GATEWAY,
            "snapshot_failed",
            err.to_string(),
        ),
    }
}

fn local_machine_name() -> String {
    if let Ok(raw) = std::fs::read_to_string("/etc/hostname") {
        let name = raw.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    if let Ok(raw) = std::env::var("HOSTNAME") {
        let name = raw.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    "This PC".to_string()
}

async fn local_machine_roster_json(state: &AppState) -> Value {
    let snap_res = state.session_hub.client_snapshot(false).await;
    let (state_str, snapshot, error_msg) = match snap_res {
        Ok(snap) => ("connected", snap, None),
        Err(err) => ("reconnecting", Value::Null, Some(err.to_string())),
    };
    let mut machine = serde_json::Map::new();
    machine.insert("id".to_string(), json!("local"));
    machine.insert("name".to_string(), json!(local_machine_name()));
    machine.insert("kind".to_string(), json!("local"));
    machine.insert("state".to_string(), json!(state_str));
    machine.insert("runtime".to_string(), json!("herdr-core"));
    // Always emit explicit `"snapshot": null` when unavailable so frontend `=== null` checks never see `undefined`.
    machine.insert("snapshot".to_string(), snapshot);
    if let Some(err) = error_msg {
        machine.insert("error".to_string(), json!(err));
    }
    json!({ "machines": [Value::Object(machine)] })
}

/// `GET /api/machines` — local-only machine roster matching `useMachineRoster.ts` (`?compact_agents=1`).
pub async fn get_machines(State(state): State<AppState>) -> Response {
    let roster = local_machine_roster_json(&state).await;
    json_utf8_with_headers(
        StatusCode::OK,
        &[(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        &roster,
    )
}

struct MpscBytesStream {
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, Infallible>>,
}

impl futures_core::Stream for MpscBytesStream {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

async fn read_preferences_for_client_readonly(state: &AppState) -> Option<Value> {
    let state_dir = state.config.state_dir.clone();
    state
        .blocking
        .run(move || {
            let store = PreferenceStore::new(&state_dir);
            let doc = store.get();
            let client_doc = preferences_for_client(&doc);
            serde_json::to_value(client_doc).ok()
        })
        .await
        .ok()
        .flatten()
}

fn format_machines_sse_frame(roster: &Value) -> Bytes {
    let machines = roster
        .get("machines")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let payload = json!({ "type": "machines", "machines": machines });
    Bytes::from(format!("data: {payload}\n\n"))
}

fn format_preferences_sse_frame(prefs: &Value) -> Bytes {
    let payload = json!({ "type": "preferences", "preferences": prefs });
    Bytes::from(format!("data: {payload}\n\n"))
}

/// `GET /api/machines/events` — long-lived SSE roster + preferences stream for `rosterFeed.ts`.
pub async fn get_machines_events(State(state): State<AppState>) -> Response {
    // Subscribe BEFORE reading initial state so concurrent PUT /api/preferences updates are never missed.
    let mut broadcast_rx = state.machine_events_tx.subscribe();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(64);
    let task_state = state.clone();

    tokio::spawn(async move {
        if tx.send(Ok(Bytes::from_static(b"retry: 5000\n\n"))).await.is_err() {
            return;
        }
        let roster = local_machine_roster_json(&task_state).await;
        if tx.send(Ok(format_machines_sse_frame(&roster))).await.is_err() {
            return;
        }
        if let Some(prefs) = read_preferences_for_client_readonly(&task_state).await {
            if tx.send(Ok(format_preferences_sse_frame(&prefs))).await.is_err() {
                return;
            }
        }

        let interval_dur = task_state.sse_heartbeat_interval;
        let mut heartbeat =
            tokio::time::interval_at(tokio::time::Instant::now() + interval_dur, interval_dur);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    if tx.send(Ok(Bytes::from_static(b"event: heartbeat\ndata: {}\n\n"))).await.is_err() {
                        break;
                    }
                }
                recv = broadcast_rx.recv() => {
                    match recv {
                        Ok(frame) => {
                            if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let roster = local_machine_roster_json(&task_state).await;
                            if tx.send(Ok(format_machines_sse_frame(&roster))).await.is_err() {
                                break;
                            }
                            if let Some(prefs) = read_preferences_for_client_readonly(&task_state).await {
                                if tx.send(Ok(format_preferences_sse_frame(&prefs))).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    let mut resp = Response::new(axum::body::Body::from_stream(MpscBytesStream { rx }));
    *resp.status_mut() = StatusCode::OK;
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}

/// `GET /api/preferences` — directly delegates to `ovis_store_primitives::preferences::handle_preferences_request`.
pub async fn get_preferences(State(state): State<AppState>) -> Response {
    let state_dir = state.config.state_dir.clone();
    match state
        .blocking
        .run(move || {
            let mut store = PreferenceStore::new(&state_dir);
            let req = PreferencesHttpRequest::get();
            handle_preferences_request(&req, &mut store)
        })
        .await
    {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::OK);
            let cc = HeaderValue::from_str(&resp.cache_control)
                .unwrap_or_else(|_| HeaderValue::from_static("no-store"));
            json_utf8_with_headers(status, &[(header::CACHE_CONTROL, cc)], &resp.body)
        }
        Err(err) => blocking_error_response(err),
    }
}

/// `PUT /api/preferences` — directly delegates to `ovis_store_primitives::preferences::handle_preferences_request`.
pub async fn put_preferences(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body_str = match std::str::from_utf8(&body) {
        Ok(s) => s.to_string(),
        Err(_) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "request body must be UTF-8 JSON",
            );
        }
    };
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let state_dir = state.config.state_dir.clone();

    let result = {
        let _guard = state.preferences_lock.lock().await;
        state
            .blocking
            .run(move || {
                let mut store = PreferenceStore::new(&state_dir);
                let mut req = PreferencesHttpRequest::put(body_str);
                if let Some(c) = ct {
                    req = req.with_header("content-type", c);
                }
                handle_preferences_request(&req, &mut store)
            })
            .await
    };

    match result {
        Ok(resp) => {
            if resp.status == 200 {
                let frame = format!(
                    "data: {}\n\n",
                    json!({ "type": "preferences", "preferences": resp.body })
                );
                let _ = state.machine_events_tx.send(frame);
            }
            let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::OK);
            let cc = HeaderValue::from_str(&resp.cache_control)
                .unwrap_or_else(|_| HeaderValue::from_static("no-store"));
            json_utf8_with_headers(status, &[(header::CACHE_CONTROL, cc)], &resp.body)
        }
        Err(err) => blocking_error_response(err),
    }
}

/// `GET /api/telemetry` — standalone `codinghub-ovisd` does not ship telemetry; return benign 200.
pub async fn get_telemetry() -> Response {
    crate::routes::json_utf8(StatusCode::OK, &json!({ "ok": true, "enabled": false }))
}

/// `POST /api/telemetry` — accept and discard client telemetry beacons cleanly (no 404 console noise).
pub async fn post_telemetry() -> Response {
    crate::routes::json_utf8(StatusCode::OK, &json!({ "ok": true }))
}

#[cfg(test)]
mod c795_sse_tests {
    use super::*;
    use crate::state::{BackendConfig, BoxFuture, HerdrEventStream, HerdrTransport, PtyAttachOpts, PtyStreamHandle};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    struct FakeSseHerdr;

    impl HerdrTransport for FakeSseHerdr {
        fn call(&self, method: &str, _params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
            let res = match method {
                "hello" => Ok(json!({ "version": "0.1.21", "core": { "name": "test-core" } })),
                "terminal.list" => Ok(json!({ "terminals": [] })),
                _ => Ok(json!({})),
            };
            Box::pin(async move { res })
        }

        fn socket_path(&self) -> Option<PathBuf> {
            None
        }

        fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
            let (_tx, rx) = tokio::sync::mpsc::channel(4);
            Box::pin(async move { Ok(HerdrEventStream { rx }) })
        }

        fn attach_pane(
            &self,
            _pane_id: &str,
            _opts: PtyAttachOpts,
        ) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
            Box::pin(async move { anyhow::bail!("unused in SSE tests") })
        }
    }

    fn test_sse_state(dir: &std::path::Path, heartbeat: Duration) -> AppState {
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let cfg = BackendConfig {
            version: "0.1.0-test".into(),
            boot_id: "boot-c795".into(),
            unix_socket: dir.join("ovisd.sock"),
            runtime_dir: dir.join("rt"),
            state_dir,
            approvals_dir: dir.join("approvals"),
            ovis_seed_dir: None,
            herdr_socket: None,
            herdr_config_path: None,
        };
        let mut st = AppState::new(cfg, Arc::new(FakeSseHerdr));
        st.sse_heartbeat_interval = heartbeat;
        st
    }

    async fn next_sse_chunk(
        stream: &mut axum::body::BodyDataStream,
        timeout: Duration,
    ) -> String {
        let chunk = tokio::time::timeout(
            timeout,
            std::future::poll_fn(|cx| {
                futures_core::Stream::poll_next(std::pin::Pin::new(&mut *stream), cx)
            }),
        )
        .await
        .expect("timed out waiting for SSE chunk")
        .expect("SSE stream unexpectedly closed (EOF)")
        .expect("SSE chunk read error");
        String::from_utf8(chunk.to_vec()).expect("valid UTF-8 SSE chunk")
    }

    #[tokio::test]
    async fn c795_machines_events_stays_open_emits_initial_machines_and_preferences_and_heartbeat() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_sse_state(tmp.path(), Duration::from_millis(60));

        let resp = get_machines_events(State(state.clone())).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream; charset=utf-8")
        );
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            resp.headers()
                .get("x-accel-buffering")
                .and_then(|v| v.to_str().ok()),
            Some("no")
        );

        let mut stream = resp.into_body().into_data_stream();
        let c1 = next_sse_chunk(&mut stream, Duration::from_secs(2)).await;
        let c2 = next_sse_chunk(&mut stream, Duration::from_secs(2)).await;
        let c3 = next_sse_chunk(&mut stream, Duration::from_secs(2)).await;
        assert_eq!(c1, "retry: 5000\n\n");
        assert!(
            c2.contains("\"type\":\"machines\"") && c2.contains("\"machines\":["),
            "expected machines opening frame, got: {c2}"
        );
        assert!(
            c3.contains("\"type\":\"preferences\"") && c3.contains("\"preferences\":{"),
            "expected preferences opening frame, got: {c3}"
        );

        // Stream MUST remain open and emit heartbeat without closing.
        let hb = next_sse_chunk(&mut stream, Duration::from_secs(2)).await;
        assert_eq!(hb, "event: heartbeat\ndata: {}\n\n");

        // Initial readonly preferences read must NOT proactively create preferences.json on disk.
        assert!(
            !state.config.state_dir.join("preferences.json").exists(),
            "GET /api/machines/events must be strictly read-only"
        );
    }

    #[tokio::test]
    async fn c795_put_preferences_persists_named_agent_groups_and_broadcasts_sse() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_sse_state(tmp.path(), Duration::from_secs(30));

        // 1. Open SSE stream and drain initial 3 frames (retry, machines, preferences).
        let sse_resp = get_machines_events(State(state.clone())).await;
        assert_eq!(sse_resp.status(), StatusCode::OK);
        let mut stream = sse_resp.into_body().into_data_stream();
        let _retry = next_sse_chunk(&mut stream, Duration::from_secs(2)).await;
        let _machines = next_sse_chunk(&mut stream, Duration::from_secs(2)).await;
        let init_prefs_raw = next_sse_chunk(&mut stream, Duration::from_secs(2)).await;
        let init_json: Value = serde_json::from_str(
            init_prefs_raw
                .trim()
                .strip_prefix("data: ")
                .expect("data: prefix"),
        )
        .unwrap();
        let initial_rev = init_json["preferences"]["revision"].as_u64().unwrap_or(0);

        // 2. PUT /api/preferences (with X-CodingHub-Role: drive + expected_revision).
        let mut req_headers = HeaderMap::new();
        req_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        req_headers.insert(
            HeaderName::from_static("x-codinghub-role"),
            HeaderValue::from_static("drive"),
        );
        let payload = json!({
            "expected_revision": initial_rev,
            "settings": {
                "agentNamedGroups": false,
                "agentGroupNames": ["CodingHub"],
                "agentGroupOf": { "local:t1xm": "CodingHub" },
            },
        });
        let put_resp = put_preferences(
            State(state.clone()),
            req_headers,
            Bytes::from(payload.to_string()),
        )
        .await;
        assert_eq!(put_resp.status(), StatusCode::OK);
        let put_bytes = axum::body::to_bytes(put_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let put_json: Value = serde_json::from_slice(&put_bytes).unwrap();
        let next_rev = put_json["revision"].as_u64().unwrap();
        assert!(
            next_rev > initial_rev,
            "revision must increment: {initial_rev} -> {next_rev}"
        );
        assert_eq!(put_json["settings"]["agentNamedGroups"], false);
        assert_eq!(put_json["settings"]["agentGroupNames"], json!(["CodingHub"]));

        // 3. Open SSE stream must immediately receive the broadcast preferences frame.
        let pushed_raw = next_sse_chunk(&mut stream, Duration::from_secs(2)).await;
        let pushed_json: Value = serde_json::from_str(
            pushed_raw
                .trim()
                .strip_prefix("data: ")
                .expect("data: prefix on broadcast"),
        )
        .unwrap();
        assert_eq!(pushed_json["type"], "preferences");
        assert_eq!(pushed_json["preferences"]["revision"], next_rev);
        assert_eq!(pushed_json["preferences"]["settings"]["agentNamedGroups"], false);
        assert_eq!(
            pushed_json["preferences"]["settings"]["agentGroupNames"],
            json!(["CodingHub"])
        );
        assert_eq!(
            pushed_json["preferences"]["settings"]["agentGroupOf"]["local:t1xm"],
            "CodingHub"
        );

        // 4. Subsequent GET /api/preferences (simulating page reload) reads back persisted values + disk file exists.
        let get_resp = get_preferences(State(state.clone())).await;
        assert_eq!(get_resp.status(), StatusCode::OK);
        let get_bytes = axum::body::to_bytes(get_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let get_json: Value = serde_json::from_slice(&get_bytes).unwrap();
        assert_eq!(get_json["revision"], next_rev);
        assert_eq!(get_json["settings"]["agentNamedGroups"], false);
        assert_eq!(get_json["settings"]["agentGroupNames"], json!(["CodingHub"]));
        assert_eq!(get_json["settings"]["agentGroupOf"]["local:t1xm"], "CodingHub");

        let disk_path = state.config.state_dir.join("preferences.json");
        assert!(disk_path.is_file(), "preferences.json must be written to disk");
        let disk_text = std::fs::read_to_string(&disk_path).unwrap();
        assert!(disk_text.contains("CodingHub"));

        // 5. Dropping the SSE stream must let the background task exit cleanly without blocking.
        drop(stream);
        let _ = state
            .machine_events_tx
            .send("data: {\"type\":\"noop\"}\n\n".to_string());
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(state.machine_events_tx.receiver_count(), 0);
    }
}
