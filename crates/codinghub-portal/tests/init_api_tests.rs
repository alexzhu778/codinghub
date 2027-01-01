use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use codinghub_portal::{router, AuthInfo, CoreRpcClient, CoreRpcError, PortalAuth, PortalState};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tower::ServiceExt;

struct MockAuth {
    authenticated: bool,
    role: String,
}

impl PortalAuth for MockAuth {
    fn verify<'a>(&'a self, _headers: &'a HeaderMap) -> Pin<Box<dyn Future<Output = AuthInfo> + Send + 'a>> {
        let info = AuthInfo { authenticated: self.authenticated, role: self.role.clone() };
        Box::pin(async move { info })
    }
}

#[derive(Default)]
struct MockRpc {
    calls: Mutex<Vec<(String, Value)>>,
}

impl CoreRpcClient for MockRpc {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params: Value,
        _timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CoreRpcError>> + Send + 'a>> {
        self.calls.lock().unwrap().push((method.to_string(), params));
        Box::pin(async move { Ok(json!({ "ok": true })) })
    }
}

fn make_state(home: &Path, role: &str, authenticated: bool) -> (Arc<PortalState>, Arc<MockRpc>) {
    let rpc = Arc::new(MockRpc::default());
    let mut env = BTreeMap::new();
    env.insert("HOME".into(), home.to_string_lossy().into_owned());
    env.insert("INITIALIZER_ALLOWED_ROOTS".into(), home.to_string_lossy().into_owned());
    env.insert("CODINGHUB_BACKUP_DIR".into(), home.join(".backups").to_string_lossy().into_owned());
    env.insert("CODINGHUB_PROJECTS_FILE".into(), home.join("projects.json").to_string_lossy().into_owned());
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
    env.insert("CODINGHUB_DEPLOY_ROOT".into(), repo_root.to_string_lossy().into_owned());
    let state = Arc::new(PortalState {
        auth: Arc::new(MockAuth { authenticated, role: role.to_string() }),
        rpc: rpc.clone(),
        env,
    });
    (state, rpc)
}

async fn send_json(app: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn seed_m_project(dir: &Path) {
    std::fs::create_dir_all(dir.join("ledger")).unwrap();
    std::fs::write(
        dir.join("ledger/roster.md"),
        "## 模式\n\nmode: M\nfull_access: true\nverifier_mode: leader\n\n## 成员\n\n\
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n\
|---|---|---|---|---|---|---|---|---|\n\
| human | human | — | — | — | — | — | — | 决策者 |\n\
| leader | leader | claude | term-l | — | — | — | 🟢 | — |\n\
| sup1 | supervisor | codex | term-s | — | — | — | 🟢 | — |\n",
    )
    .unwrap();
}

#[tokio::test]
async fn browse_filters_hidden_sets_null_parent_and_caps_300() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir(tmp.path().join(".hidden")).unwrap();
    for i in 0..305 {
        std::fs::create_dir(tmp.path().join(format!("dir-{i:03}"))).unwrap();
    }
    let (state, _) = make_state(tmp.path(), "admin", true);
    let req = Request::builder().uri("/_init/api/browse?path=~").body(Body::empty()).unwrap();
    let (status, body) = send_json(router(state), req).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["parent"].is_null());
    let dirs = body["dirs"].as_array().unwrap();
    assert_eq!(dirs.len(), 300);
    assert!(!dirs.iter().any(|d| d.as_str() == Some(".hidden")));
}

#[tokio::test]
async fn project_returns_roster_hash_verifier_mode_and_legacy_mode_s() {
    let tmp = TempDir::new().unwrap();
    let proj_s = tmp.path().join("legacy-s");
    std::fs::create_dir_all(proj_s.join("ledger")).unwrap();
    std::fs::write(
        proj_s.join("ledger/roster.md"),
        "## 模式\n\nmode: S\nfull_access: true\n\n## 成员\n\n\
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n\
|---|---|---|---|---|---|---|---|---|\n\
| agent | agent | claude | term-a | — | — | — | 🟢 | — |\n",
    )
    .unwrap();
    let (state, _) = make_state(tmp.path(), "watch", true);
    let uri = format!("/_init/api/project?dir={}", proj_s.display());
    let (status, body) = send_json(router(state), Request::builder().uri(uri).body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["legacyModeS"], true);
    assert_eq!(body["verifierMode"], "leader");
    assert_eq!(body["rosterHash"].as_str().unwrap().len(), 64);
    assert_eq!(
        body["seatEngines"],
        json!(["claude", "codex", "agy", "pi", "opencode", "omp"])
    );
    assert_eq!(body["subcliClis"], json!(["pi", "opencode", "omp"]));
}

#[tokio::test]
async fn save_guards_watch_if_match_newline_and_preserves_rotate_flock() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj-m");
    seed_m_project(&proj);
    let handoff = proj.join("work/handoffs/sup1");
    std::fs::create_dir_all(&handoff).unwrap();
    let (flock, rlock) = (handoff.join(".rotate.flock"), handoff.join(".rotate.lock"));
    std::fs::write(&flock, "").unwrap();
    std::fs::write(&rlock, "{\"pid\":999999}").unwrap();

    let post_save = |state: Arc<PortalState>, payload: Value| async move {
        let req = Request::builder()
            .method("POST")
            .uri("/_init/api/save")
            .header("content-type", "application/json")
            .header("host", "127.0.0.1:7320")
            .header("origin", "http://127.0.0.1:7320")
            .body(Body::from(payload.to_string()))
            .unwrap();
        send_json(router(state), req).await
    };

    let base_members = json!([
        { "name": "leader", "position": "leader", "engine": "claude", "hcTerm": "term-l" }
    ]);
    let (st_watch, _) = make_state(tmp.path(), "watch", true);
    let (w_code, w_body) = post_save(st_watch, json!({ "dir": proj, "members": base_members })).await;
    assert_eq!(w_code, StatusCode::FORBIDDEN);
    assert_eq!(w_body["code"], "forbidden_watch");
    assert_eq!(w_body["error"], "只读角色无权执行写操作");

    let (st, rpc) = make_state(tmp.path(), "admin", true);
    let (code, body) = post_save(st.clone(), json!({ "dir": proj, "ifMatch": "deadbeef", "members": base_members })).await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(body["code"], "roster_changed");

    let (code, body) = post_save(
        st.clone(),
        json!({ "dir": proj, "members": base_members, "worktreeSetup": "echo a\necho b" }),
    ).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "invalid_worktree_hook");

    let (code, body) = post_save(st, json!({ "dir": proj, "members": base_members })).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["saved"], true);
    assert!(Path::new(body["backedUpTo"].as_str().unwrap()).exists());
    assert!(flock.exists(), ".rotate.flock must never be deleted");
    assert!(!rlock.exists(), ".rotate.lock should be cleaned for removed seat");
    assert!(rpc.calls.lock().unwrap().iter().any(|(m, _)| m == "watchdog.tick"));
}

#[tokio::test]
async fn c1573_save_preserves_roster_note_and_sections() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj-preserve");
    std::fs::create_dir_all(proj.join("ledger")).unwrap();
    std::fs::write(
        proj.join("ledger/roster.md"),
        "## 模式\n\nmode: M\nfull_access: true\nverifier_mode: leader\n\n## 成员\n\n\
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n\
|---|---|---|---|---|---|---|---|---|\n\
| human | human | — | — | — | — | — | — | 决策者 |\n\
| leader | leader | claude | term-l | sess-123 | /home/u/p | sp-1 | 🟢 | 原备注保留 |\n\
| sup1 | supervisor | codex | term-s | sess-456 | /home/u/p | sp-2 | 🟢 |  |\n\n\
## subcli\n\n\
max_running: 4\ntimeout_minutes: 30\nstall_minutes: 5\nmax_attempts: 2\nmax_write: 2\ngc_days: 7\nworktree_seed:\n\n\
| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |\n\
|---|---|---|---|---|---|---|---|\n\
| helper1 | leader | term-l | pi | gpt-5 | high | 🟢 | 保留子CLI |\n\n\
## 席位环境\n\n\
| 名字 | 引擎 | 原生会话id | 账号目录 | 实例目录 |\n\
|---|---|---|---|---|\n\
| leader | claude | sess-123 | ~/.claude-a | ~/.inst-a |\n",
    )
    .unwrap();

    let (st, _) = make_state(tmp.path(), "admin", true);
    let payload = json!({
        "dir": proj,
        "members": [
            { "name": "leader", "position": "leader", "engine": "claude", "hcTerm": "term-l", "note": "" },
            { "name": "sup1", "position": "supervisor", "engine": "codex", "hcTerm": "term-s" }
        ]
    });
    let req = Request::builder()
        .method("POST")
        .uri("/_init/api/save")
        .header("content-type", "application/json")
        .header("host", "127.0.0.1:7320")
        .header("origin", "http://127.0.0.1:7320")
        .body(Body::from(payload.to_string()))
        .unwrap();
    let (status, body) = send_json(router(st), req).await;
    assert_eq!(status, StatusCode::OK, "save failed: {body}");

    let saved = std::fs::read_to_string(proj.join("ledger/roster.md")).unwrap();
    assert!(saved.contains("原备注保留"), "existing note wiped: {saved}");
    assert!(saved.contains("离线保留原映射"), "empty/omitted note did not fall back: {saved}");
    assert!(saved.contains("sess-123"), "leader nativeId wiped: {saved}");
    assert!(saved.contains("/home/u/p"), "home wiped: {saved}");
    assert!(saved.contains("sp-1"), "space wiped: {saved}");
    assert!(saved.contains("helper1"), "## subcli row wiped: {saved}");
    assert!(saved.contains("保留子CLI"), "## subcli note wiped: {saved}");
    assert!(saved.contains("## 席位环境"), "## 席位环境 section wiped: {saved}");
    assert!(saved.contains(".claude-a"), "## 席位环境 accountDir wiped: {saved}");
    assert!(saved.contains(".inst-a"), "## 席位环境 instanceDir wiped: {saved}");
}

#[tokio::test]
async fn c1577_save_syncs_mode_template_and_watchdog() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj-sync");
    seed_m_project(&proj);

    let (st, _) = make_state(tmp.path(), "admin", true);
    let payload = json!({
        "dir": proj,
        "mode": "M",
        "members": [
            { "name": "leader", "position": "leader", "engine": "claude", "hcTerm": "term-l" },
            { "name": "sup1", "position": "supervisor", "engine": "codex", "hcTerm": "term-s" }
        ]
    });
    let req = Request::builder()
        .method("POST")
        .uri("/_init/api/save")
        .header("content-type", "application/json")
        .header("host", "127.0.0.1:7320")
        .header("origin", "http://127.0.0.1:7320")
        .body(Body::from(payload.to_string()))
        .unwrap();
    let (status, body) = send_json(router(st), req).await;
    assert_eq!(status, StatusCode::OK, "save failed: {body}");
    assert_eq!(body["saved"], true);
    assert_eq!(body["project"]["files"]["stagesTemplate"], true);
    assert_eq!(body["externalHooks"], json!([]));

    let synced = body["modeSynced"].as_array().expect("modeSynced must be array");
    assert!(synced.iter().any(|v| v.as_str() == Some("work/stages/_template/contract.md")), "missing template in modeSynced: {synced:?}");
    assert!(synced.iter().any(|v| v.as_str() == Some(".agents/skills/codinghub-leader")), "missing leader skill in modeSynced: {synced:?}");
    assert!(proj.join("work/stages/_template/contract.md").is_file());
    assert!(proj.join(".agents/skills/codinghub-leader/SKILL.md").is_file());
    assert!(proj.join(".agents/skills/codinghub-discipline/SKILL.md").is_file());

    let real_proj = std::fs::canonicalize(&proj).unwrap_or_else(|_| proj.clone());
    let reg_path = tmp.path().join("projects.json");
    let wd = body["watchdogRegistered"].as_object().expect("watchdogRegistered must be object");
    assert_eq!(wd.get("count").and_then(Value::as_u64), Some(1));
    assert_eq!(wd.get("dir").and_then(Value::as_str), Some(real_proj.to_string_lossy().as_ref()));
    assert_eq!(wd.get("mode").and_then(Value::as_str), Some("M"));
    assert_eq!(wd.get("registryPath").and_then(Value::as_str), Some(reg_path.to_string_lossy().as_ref()));
    for k in ["registeredAt", "time", "updatedAt"] {
        assert!(wd.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()), "missing watchdogRegistered.{k}");
    }

    let reg_text = std::fs::read_to_string(&reg_path).expect("projects.json must exist on disk");
    let reg_json: Value = serde_json::from_str(&reg_text).unwrap();
    let entries = reg_json["projects"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["dir"].as_str(), Some(real_proj.to_string_lossy().as_ref()));
    assert_eq!(entries[0]["mode"].as_str(), Some("M"));
}
