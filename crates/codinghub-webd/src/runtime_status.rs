use crate::auth::{AuthEngine, json_resp};
use crate::core_rpc::call_core_rpc;
use crate::static_dist::RespBody;
use http::{Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

/// `GET /_portal/api/runtime-status`: live `codinghub-core` health via UDS `core.health`.
pub async fn handle_runtime_status(
    req: Request<Incoming>,
    auth: &AuthEngine,
    core_sock: &Path,
) -> Response<RespBody> {
    if *req.method() != Method::GET {
        return json_resp(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "ok": false, "code": "method_not_allowed", "error": "use GET" }),
            &[],
        );
    }
    let auth_res = auth.verify_portal_auth(req.headers()).await;
    if !auth_res.authenticated {
        return json_resp(
            StatusCode::UNAUTHORIZED,
            json!({ "code": "unauthorized", "error": "未鉴权：请先完成门户设备白名单认证" }),
            &[],
        );
    }

    let sock_str = core_sock.to_string_lossy().into_owned();
    let core = match call_core_rpc(core_sock, "core.health", json!({}), Duration::from_secs(2)).await
    {
        Some(res) => json!({
            "ok": res.get("ok").and_then(Value::as_bool).unwrap_or(true),
            "pid": res.get("pid").cloned().unwrap_or(Value::Null),
            "version": res.get("version").cloned().unwrap_or(Value::Null),
            "socketPath": res.get("socketPath").cloned().unwrap_or_else(|| json!(sock_str)),
            "herdrConnected": res.pointer("/herdr/connected").cloned().unwrap_or(Value::Null),
            "terminalCount": res.pointer("/herdr/terminalCount").cloned().unwrap_or(Value::Null),
            "error": Value::Null,
        }),
        None => json!({
            "ok": false,
            "pid": Value::Null,
            "version": Value::Null,
            "socketPath": sock_str,
            "herdrConnected": false,
            "terminalCount": Value::Null,
            "error": "core_unavailable",
        }),
    };

    json_resp(
        StatusCode::OK,
        json!({ "ok": true, "codinghubCore": core }),
        &[],
    )
}
