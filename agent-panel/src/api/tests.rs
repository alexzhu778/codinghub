    use super::*;
    use crate::db::ProfileRow;
    use crate::models::{AgentKind, AuthKind, ProfileRuntimeSettings, ProfileSummary, SecretPayload};
    use serde_json::Value;
    use std::collections::HashMap;
    use std::fs;
    use tempfile::tempdir;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream, UnixListener};

    async fn http_req_with_headers(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let body_bytes = body.unwrap_or("");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
            body_bytes.len()
        );
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
        }
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(body_bytes);

        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();

        let (head, resp_body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
        let status_line = head.lines().next().unwrap_or("");
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (code, resp_body.to_string())
    }

    async fn http_req(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (u16, String) {
        match token {
            Some(t) => {
                let auth_val = format!("Bearer {t}");
                http_req_with_headers(addr, method, path, &[("Authorization", &auth_val)], body).await
            }
            None => http_req_with_headers(addr, method, path, &[], body).await,
        }
    }

    // 测试隔离：临时改写进程环境变量（每键静态互斥锁 + 守卫退出恢复旧值），
    // 同 keyring_store::test_support 的模式；并行测试互不干扰。
    struct ScopedEnv {
        _lock: std::sync::MutexGuard<'static, ()>,
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn scoped_env(
        lock: &'static std::sync::Mutex<()>,
        key: &'static str,
        value: &str,
    ) -> ScopedEnv {
        let guard = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = std::env::var_os(key);
        std::env::set_var(key, value);
        ScopedEnv {
            _lock: guard,
            key,
            prev,
        }
    }

    #[tokio::test]
    async fn api_end_to_end_profiles_backups_instances_and_auth() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("workspace");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(&work_dir).unwrap();
        fs::write(
            home.join(".claude").join("settings.json"),
            r#"{"permissions":{"allow":["Read"]},"env":{"ANTHROPIC_API_KEY":"sk-ant-old-0001"}}"#,
        )
        .unwrap();

        // Mock herdr-core Unix socket server
        let sock_path = tmp.path().join("herdr.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let cwd_clone = mock_cwd.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "server.status" => json!({ "version": "0.2.0", "live": 1 }),
                        "terminal.run" => json!({
                            "address": "t1",
                            "name": req["params"]["name"],
                            "labels": req["params"]["labels"],
                            "argv": req["params"]["argv"],
                            "cwd": cwd_clone,
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 0
                        }),
                        "terminal.list" => json!({
                            "terminals": [{
                                "address": "t1",
                                "name": "claude-work",
                                "labels": { "agent_panel.managed": "true", "agent_panel.agent": "claude" },
                                "argv": ["claude"],
                                "cwd": cwd_clone,
                                "state": "live",
                                "status": { "state": "idle" },
                                "turn": 1
                            }]
                        }),
                        "terminal.read" => json!({
                            "text": "Claude Code ready>",
                            "complete": true,
                            "how": "screen"
                        }),
                        "terminal.get" => json!({
                            "address": "t1",
                            "name": "claude-work",
                            "labels": {},
                            "argv": ["claude"],
                            "cwd": cwd_clone,
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 1
                        }),
                        "terminal.send" => json!({ "status": "working", "turn": 2 }),
                        "terminal.keys" => json!({ "status": "idle", "turn": 2 }),
                        "terminal.interrupt" => json!({ "outcome": "stopped", "key": "esc" }),
                        "terminal.kill" => json!({ "address": "t1", "state": "finished" }),
                        "terminal.rm" => json!({ "removed": "t1" }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("top-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        // D-021：ApiKey 卡激活统一写入唯一共享副本目录（data 已移入 cfg，先快照路径）。
        let shared_api_settings = cfg
            .data_dir
            .join("claude-accounts")
            .join("account-api")
            .join("settings.json");
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. Health exempt from token
        let (code, body) = http_req(addr, "GET", "/api/v1/health", None, None).await;
        assert_eq!(code, 200);
        assert!(body.contains("\"herdrConnected\":true"));

        // 2. Protected route rejects missing token
        let (code, _) = http_req(addr, "GET", "/api/v1/profiles", None, None).await;
        assert_eq!(code, 401);

        // 3. Create profile & verify secret is masked (not leaked)
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"Work Relay","apiKey":"sk-ant-secret-9999","baseUrl":"https://relay.test","model":"claude-sonnet-4"}"#),
        )
        .await;
        assert_eq!(code, 201);
        assert!(!body.contains("sk-ant-secret-9999"));
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();

        // 4. Activate profile（D-021：ApiKey 卡统一写入唯一共享副本目录
        // accounts/claude/account-api/settings.json；宿主 ~/.claude 零触碰）
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let act: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(act["activated"], true);
        let backup_id = act["backupId"].as_str().unwrap().to_string();
        let settings_now = fs::read_to_string(&shared_api_settings).unwrap();
        assert!(settings_now.contains("sk-ant-secret-9999"), "共享副本目录必须承载第三方 API Key");
        // D-021 AT1 红线：宿主旧配置（permissions + 旧 key）字节零触碰。
        let host_settings_now = fs::read_to_string(home.join(".claude/settings.json")).unwrap();
        assert!(host_settings_now.contains("permissions"));
        assert!(host_settings_now.contains("sk-ant-old-0001"));
        assert!(!host_settings_now.contains("sk-ant-secret-9999"));

        // 5. Check profile
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/check"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert!(body.contains("\"ok\":true"));

        // 6. Launch instance & interact
        let launch_body = json!({
            "agent": "claude",
            "profileId": pid,
            "name": "Claude Work",
            "cwd": work_dir.display().to_string(),
            "initialPrompt": "hello"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/launch",
            Some("top-secret"),
            Some(&launch_body),
        )
        .await;
        assert_eq!(code, 201);
        assert!(body.contains("\"name\":\"claude-work\""));

        let (code, body) =
            http_req(addr, "GET", "/api/v1/instances/claude-work/screen", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        assert!(body.contains("Claude Code ready>"));

        let (code, _) = http_req(
            addr,
            "DELETE",
            "/api/v1/instances/claude-work?cleanupDir=true",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);

        // 7. Restore backup（B5-02：account-api 备份激活前种子精确回滚至
        // <data>/accounts/claude/account-api，绝不散落至宿主 user_home；
        // 宿主 settings.json 全程未被覆写）
        let (code, _) = http_req(
            addr,
            "POST",
            &format!("/api/v1/system/backups/{backup_id}/restore"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let restored = fs::read_to_string(home.join(".claude/settings.json")).unwrap();
        assert!(restored.contains("sk-ant-old-0001"));
        assert!(!restored.contains("sk-ant-secret-9999"));
        assert!(!home.join("settings.json").exists());
        // The pre-activation seeded replica (host permissions, third-party
        // env stripped by the seed) is restored exactly into account-api.
        let shared_after_restore = fs::read_to_string(&shared_api_settings).unwrap();
        assert!(shared_after_restore.contains("permissions"));
        assert!(!shared_after_restore.contains("sk-ant-old-0001"));
        assert!(!shared_after_restore.contains("sk-ant-secret-9999"));

        mock_server.abort();
    }

    /// 阶段 137 S2 端到端（Claude API）：挂载切换/换 key/改模型不影响运行中
    /// 会话目录；重启换新快照且不继承旧模型/思考；第 3 步写盘失败还原旧
    /// 配置；删除挂载与原条目后重启 409「请先挂载一条 API」；宿主凭据与
    /// 共享资产红线（快照可读宿主 CLAUDE.md/skills、凭据零链接零复制）。
    #[tokio::test]
    async fn api_environment_claude_restart_mount_switch_and_restore_on_write_failure() {
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct MockState {
            stopped: bool,
            restarted: bool,
            runs: Vec<serde_json::Value>,
        }
        fn mock_terminal(stopped: bool, cwd: &str, sid: &str) -> serde_json::Value {
            if stopped {
                json!({
                    "address": "t1", "name": "claude-work",
                    "labels": { "agent_panel.agent": "claude", "agent_panel.session_id": sid },
                    "argv": ["/bin/bash"], "cwd": cwd, "state": "live",
                    "pid": 100, "foreground": { "pid": 100, "argv": ["/bin/bash"] },
                    "status": null, "turn": 1
                })
            } else {
                json!({
                    "address": "t1", "name": "claude-work",
                    "labels": { "agent_panel.agent": "claude", "agent_panel.session_id": sid },
                    "argv": ["/bin/bash"], "cwd": cwd, "state": "live",
                    "pid": 100, "foreground": { "pid": 101, "argv": ["claude", "--resume", sid] },
                    "status": { "state": "idle" }, "turn": 1
                })
            }
        }

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("workspace");
        let host_claude = home.join(".claude");
        fs::create_dir_all(host_claude.join("skills").join("s1")).unwrap();
        fs::create_dir_all(&work_dir).unwrap();
        fs::write(host_claude.join("CLAUDE.md"), "# host rules\n").unwrap();
        fs::write(
            host_claude.join("skills/s1/SKILL.md"),
            "skill-body\n",
        )
        .unwrap();
        fs::write(
            host_claude.join("settings.json"),
            r#"{"theme":"dark","env":{"KEEP":"1"}}"#,
        )
        .unwrap();
        fs::write(
            host_claude.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#,
        )
        .unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"theme":"dark","userID":"host-id"}"#,
        )
        .unwrap();
        let host_settings_before = fs::read(host_claude.join("settings.json")).unwrap();
        let host_creds_before = fs::read(host_claude.join(".credentials.json")).unwrap();
        let host_claude_json_before = fs::read(home.join(".claude.json")).unwrap();

        let sid = "11111111-2222-3333-4444-555555555555";
        let mock_state = Arc::new(Mutex::new(MockState::default()));
        let sock_path = tmp.path().join("herdr-env.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();
        let mock_server = {
            let state_srv = mock_state.clone();
            let cwd_srv = mock_cwd.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = unix_listener.accept().await else {
                        break;
                    };
                    let state_c = state_srv.clone();
                    let cwd_c = cwd_srv.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let method = req["method"].as_str().unwrap_or("");
                        let result = match method {
                            "terminal.run" => {
                                let mut st = state_c.lock().unwrap();
                                st.runs.push(req["params"].clone());
                                json!({
                                    "address": "t1",
                                    "name": req["params"]["name"],
                                    "labels": req["params"]["labels"],
                                    "argv": req["params"]["argv"],
                                    "cwd": cwd_c,
                                    "state": "live",
                                    "pid": 100,
                                    "foreground": { "pid": 101, "argv": ["claude"] },
                                    "status": { "state": "idle" },
                                    "turn": 0
                                })
                            }
                            "terminal.list" => {
                                let st = state_c.lock().unwrap();
                                json!({ "terminals": [mock_terminal(st.stopped && !st.restarted, &cwd_c, sid)] })
                            }
                            "terminal.get" => {
                                let st = state_c.lock().unwrap();
                                mock_terminal(st.stopped && !st.restarted, &cwd_c, sid)
                            }
                            "terminal.interrupt" => {
                                let mut st = state_c.lock().unwrap();
                                st.stopped = true;
                                st.restarted = false;
                                json!({ "status": "idle", "turn": 2 })
                            }
                            "terminal.send" => {
                                let text = req["params"]["text"].as_str().unwrap_or("");
                                if text.contains("run-session.sh") || text.contains("CLAUDE_CONFIG_DIR=") || text.contains("CODEX_HOME=") {
                                    let mut st = state_c.lock().unwrap();
                                    st.stopped = false;
                                    st.restarted = true;
                                }
                                json!({ "status": "working", "turn": 2 })
                            }
                            "terminal.label" | "terminal.set_labels" => json!({
                                "address": "t1", "name": "claude-work",
                                "labels": req["params"]["labels"],
                                "argv": ["/bin/bash"], "cwd": cwd_c, "state": "live",
                                "pid": 100,
                                "foreground": { "pid": 101, "argv": ["claude", "--resume", sid] },
                                "status": { "state": "idle" }, "turn": 1
                            }),
                            "terminal.read" => {
                                json!({ "text": "ready\n", "complete": true, "how": "screen" })
                            }
                            "terminal.kill" => json!({ "address": "t1", "state": "finished" }),
                            "terminal.rm" => json!({ "removed": "t1" }),
                            _ => json!({ "ok": true }),
                        };
                        let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                        let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    });
                }
            })
        };

        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let instances_root = cfg.instances_dir();
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let create_card = |name: String, key: String, model: String| async move {
            let (code, body) = http_req(
                addr,
                "POST",
                "/api/v1/profiles",
                None,
                Some(
                    &json!({
                        "agent": "claude", "name": name, "apiKey": key,
                        "baseUrl": "http://127.0.0.1:9/fake", "model": model
                    })
                    .to_string(),
                ),
            )
            .await;
            assert_eq!(code, 201, "create {name} failed: {body}");
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        };

        let pid_a = create_card("Card A".into(), "sk-ant-key-a".into(), "model-a".into()).await;
        let pid_b = create_card("Card B".into(), "sk-ant-key-b".into(), "model-b".into()).await;
        // 首条自动挂载 = A；运行设置：A 用 model-a/high、B 用 model-b/low。
        let set_runtime = |pid: String, model: String, thinking: String| async move {
            let (code, body) = http_req(
                addr,
                "PUT",
                &format!("/api/v1/profiles/{pid}/runtime-settings"),
                None,
                Some(
                    &json!({ "defaultModel": model, "defaultThinkingLevel": thinking })
                        .to_string(),
                ),
            )
            .await;
            assert_eq!(code, 200, "runtime settings {pid} failed: {body}");
        };
        set_runtime(pid_a.clone(), "model-a".into(), "high".into()).await;
        set_runtime(pid_b.clone(), "model-b".into(), "low".into()).await;

        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/claude/api-environment",
            None,
            None,
        )
        .await;
        assert_eq!(code, 200, "get api-environment failed: {body}");
        let env_now: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(env_now["mountedProfileId"], pid_a.as_str(), "首条应自动挂载 A");

        // 以 A 启动：快照含 A 的 key/model，共享资产可读、凭据不进快照。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/launch",
            None,
            Some(
                &json!({
                    "agent": "claude", "profileId": pid_a, "name": "claude-work",
                    "cwd": work_dir.display().to_string()
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 201, "launch A failed: {body}");
        // Stage 166 (M1-1 / M1-2): Claude API 卡复用共享 `claude-accounts/account-api/`，
        // 不再在 `instances/claude-work/` 创建副本或 run-session.sh。
        let inst_dir = instances_root.join("claude-work");
        assert!(!inst_dir.exists(), "Stage 166 M1-2: must not create instances/claude-work");
        let shared_api_dir = instances_root.parent().unwrap().join("claude-accounts").join("account-api");
        let settings_a = fs::read_to_string(shared_api_dir.join("settings.json")).unwrap();
        assert!(settings_a.contains("sk-ant-key-a"), "account-api settings must carry A key");
        assert!(settings_a.contains("model-a"), "account-api settings must carry A model");
        assert!(!shared_api_dir.join(".credentials.json").exists(), "宿主凭据绝不进 account-api");

        // 切挂载到 B（M1-1 立即落盘 B 到 account-api/）并给 B 换 key。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/agents/claude/api-environment/mount",
            None,
            Some(&json!({ "profileId": pid_b }).to_string()),
        )
        .await;
        assert_eq!(code, 200, "mount B failed: {body}");
        let settings_after_mount_b = fs::read_to_string(shared_api_dir.join("settings.json")).unwrap();
        assert!(settings_after_mount_b.contains("model-b"), "mount B must immediately write B to account-api/");
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid_b}"),
            None,
            Some(&json!({ "apiKey": "sk-ant-key-b2" }).to_string()),
        )
        .await;
        assert_eq!(code, 200, "update B key failed: {body}");
        // GET sessions 应汇总该运行会话。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/claude/api-environment",
            None,
            None,
        )
        .await;
        assert_eq!(code, 200);
        let env_now: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(env_now["mountedProfileId"], pid_b.as_str());
        assert!(
            env_now["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == "claude-work" && s["profileId"] == pid_a.as_str()),
            "sessions must hint the running A session: {body}"
        );

        // 重启：同步 B 新 key/model 到 account-api/，仍不创建 instances/claude-work/。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/claude-work/restart",
            None,
            Some(&json!({ "sessionId": sid, "fullAccess": false }).to_string()),
        )
        .await;
        assert_eq!(code, 200, "restart to mounted B failed: {body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["profileId"], pid_b.as_str(), "DB 绑定应更新为挂载条目 B");
        assert!(!inst_dir.exists(), "Stage 166 M1-2: restart must not create instances/claude-work");
        let settings_b = fs::read_to_string(shared_api_dir.join("settings.json")).unwrap();
        assert!(settings_b.contains("sk-ant-key-b2"), "重启后应为 B 新 key");
        assert!(settings_b.contains("model-b"), "重启后应为 B 模型");
        assert!(!settings_b.contains("model-a"), "不得继承旧模型: {settings_b}");
        assert!(!settings_b.contains("sk-ant-key-a"), "不得残留旧 key");

        // 删除 B（挂载同事务清除）后重启：409「请先挂载一条 API」，目录零写入。
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{pid_b}"),
            None,
            None,
        )
        .await;
        assert_eq!(code, 200, "delete B failed: {body}");
        let before = fs::read(shared_api_dir.join("settings.json")).unwrap();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/claude-work/restart",
            None,
            Some(&json!({ "sessionId": sid, "fullAccess": false }).to_string()),
        )
        .await;
        assert_eq!(code, 409, "both entries deleted must 409: {body}");
        assert!(body.contains("请先挂载一条 API"), "{body}");
        assert_eq!(
            fs::read(shared_api_dir.join("settings.json")).unwrap(),
            before,
            "409 零写入：account-api 目录不得变化"
        );

        // 宿主红线全程：settings/凭据/.claude.json 字节不变。
        assert_eq!(
            fs::read(host_claude.join("settings.json")).unwrap(),
            host_settings_before
        );
        assert_eq!(
            fs::read(host_claude.join(".credentials.json")).unwrap(),
            host_creds_before
        );
        assert_eq!(
            fs::read(home.join(".claude.json")).unwrap(),
            host_claude_json_before
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_ip_allowlist_blocks_non_whitelisted_clients() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            vec!["192.168.10.0/24".to_string()],
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (code, body) = http_req(addr, "GET", "/api/v1/health", None, None).await;
        assert_eq!(code, 403);
        assert!(body.contains("Forbidden: IP 127.0.0.1 is not in allowed CIDR ranges"));

        let (code, body) = http_req(addr, "GET", "/", None, None).await;
        assert_eq!(code, 403);
        assert!(body.contains("Forbidden: IP 127.0.0.1 is not in allowed CIDR ranges"));
    }

    #[tokio::test]
    async fn api_oauth_routes_and_import_oauth_work() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. D-015：Antigravity 伪造 OAuth 导入已被拒绝（400 + 引导合规建号）
        let import_body = json!({
            "agent": "antigravity",
            "name": "Agy OAuth",
            "rawJson": r#"{"token":{"access_token":"ya29.test","refresh_token":"1//test","expiry":"2030-01-01T00:00:00Z"},"auth_method":"consumer"}"#
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/import-oauth",
            None,
            Some(&import_body),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("独立账号目录"));
        assert!(!body.contains("1//test"));

        // 1b. Antigravity 浏览器 OAuth start 同样被拒（400）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/oauth/start",
            None,
            Some(r#"{"agent":"antigravity"}"#),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("独立账号目录"));

        // 2. I-094 / D-017：Claude 浏览器 OAuth start 同样被拒（400 合规引导），
        // 面板零伪造 OAuth 会话；粘贴 OAuth JSON 走 import-oauth 同样 400。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/oauth/start",
            None,
            Some(r#"{"agent":"claude","name":"Claude OAuth"}"#),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("D-017 合规独立账号目录方案"));
        assert!(body.contains("新建独立账号"));

        let claude_import_body = json!({
            "agent": "claude",
            "name": "Claude OAuth",
            "rawJson": r#"{"claudeAiOauth":{"accessToken":"sk-ant-test-fixture","refreshToken":"rt-test","expiresAt":"2030-01-01T00:00:00Z"}}"#
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/import-oauth",
            None,
            Some(&claude_import_body),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("D-017 合规独立账号目录方案"));
        assert!(!body.contains("rt-test"));

        // 2b. 063 S1：codex / kimi / grok 的浏览器 OAuth start 全部 400
        //（零会话入库、零监听端口、零网络），文案含 D-017 引导锚点。
        for agent in ["codex", "kimi", "grok"] {
            let (code, body) = http_req(
                addr,
                "POST",
                "/api/v1/oauth/start",
                None,
                Some(&format!(r#"{{"agent":"{agent}"}}"#)),
            )
            .await;
            assert_eq!(code, 400, "oauth/start {agent} must be rejected: {body}");
            assert!(body.contains("D-017"), "{agent}: {body}");
            assert!(body.contains("面板不再代发 OAuth"), "{agent}: {body}");
        }

        // 2c. codex / kimi / grok 粘贴 OAuth JSON 同样 400，响应体零 rawJson 凭据回显。
        for agent in ["codex", "kimi", "grok"] {
            let raw_json = format!(
                r#"{{"access_token":"syn-{agent}-acc-token","refresh_token":"syn-{agent}-ref-token","id_token":"syn-{agent}-id-token"}}"#
            );
            let import_body = json!({
                "agent": agent,
                "name": "S1 拒止回归",
                "rawJson": raw_json,
            })
            .to_string();
            let (code, body) = http_req(
                addr,
                "POST",
                "/api/v1/profiles/import-oauth",
                None,
                Some(&import_body),
            )
            .await;
            assert_eq!(code, 400, "import-oauth {agent} must be rejected: {body}");
            assert!(body.contains("D-017 零拷贝独立账号目录方案"), "{agent}: {body}");
            assert!(
                !body.contains(&format!("syn-{agent}")),
                "响应体零凭据回显红线: {body}"
            );
        }

        // 2d. 五家零拷贝平台的 import-live 全部 400（零快照拷贝入库，改走零拷贝向导）。
        for agent in ["antigravity", "claude", "codex", "kimi", "grok"] {
            let live_body = json!({
                "agent": agent,
                "name": "S1 快照拒止回归",
            })
            .to_string();
            let (code, body) = http_req(
                addr,
                "POST",
                "/api/v1/profiles/import-live",
                None,
                Some(&live_body),
            )
            .await;
            assert_eq!(code, 400, "import-live {agent} must be rejected: {body}");
            assert!(body.contains("D-017 零拷贝账号目录方案"), "{agent}: {body}");
            assert!(body.contains("绑定宿主主号"), "{agent}: {body}");
        }

        // 3. Gemini start returns 400 with clear guidance
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/oauth/start",
            None,
            Some(r#"{"agent":"gemini"}"#),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("oauth_creds.json"));
    }

    #[tokio::test]
    async fn api_zero_copy_accounts_and_manifest_routes_work() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("ws-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state_for_check = state.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. POST /profiles/accounts：Claude isolated 零拷贝卡（骨架已确保 +
        // 响应带 accountDir/loginCommand/isHostDefault）
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("ws-secret"),
            Some(r#"{"agent":"claude","name":"Claude 副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create claude zero-copy failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_pid = created["profile"]["id"].as_str().unwrap().to_string();
        let claude_dir = created["accountDir"].as_str().unwrap().to_string();
        assert_eq!(created["isHostDefault"], false);
        assert_eq!(created["accountHome"], serde_json::Value::Null);
        assert!(created["loginCommand"]
            .as_str()
            .unwrap()
            .starts_with("CLAUDE_CONFIG_DIR="));
        assert!(std::path::Path::new(&claude_dir).is_dir(), "零拷贝骨架必须已确保");
        // S3 返工项 2：isolated 零拷贝卡 check 只读检查绑定目录（目录空 →
        // 「待原生 CLI 登录」引导，而非旧的「未配置」误报）。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_pid}/check"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "check claude isolated failed: {body}");
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["ok"], false);
        assert!(check["message"]
            .as_str()
            .unwrap()
            .contains("待原生 CLI 登录"));
        // 零拷贝入库红线：库内 payload 仅存目录指针（无凭据文件字段）。
        let claude_row = state_for_check
            .db
            .get_profile(&claude_pid)
            .unwrap()
            .unwrap();
        let plain = String::from_utf8(claude_row.encrypted_payload.clone()).unwrap();
        let payload_val: serde_json::Value = state_for_check.crypto.decrypt_json(&plain).unwrap();
        assert!(payload_val["files"].as_object().unwrap().is_empty());
        assert_eq!(
            payload_val["extraEnv"]["PANEL_ACCOUNT_DIR"],
            claude_dir.as_str()
        );

        // S3 返工项 2：宿主默认哨兵卡 check 沿面板 user_home 只读检查宿主
        // 目录活凭据 —— 已登录报 valid（旧实现误报「未配置」）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("ws-secret"),
            Some(r#"{"agent":"claude","name":"Claude 主号","mode":"host_default"}"#),
        )
        .await;
        assert_eq!(code, 201, "create claude host_default failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_host_pid = created["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(created["isHostDefault"], true);
        let panel_home = state_for_check.config.user_home.clone();
        assert_eq!(
            created["accountDir"].as_str(),
            Some(panel_home.join(".claude").to_str().unwrap())
        );
        // 未登录：待登录引导。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_host_pid}/check"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["ok"], false);
        assert!(check["message"]
            .as_str()
            .unwrap()
            .contains("待原生 CLI 登录"));
        // 已登录：valid + accountDir 指向面板 user_home 宿主目录。
        fs::create_dir_all(panel_home.join(".claude")).unwrap();
        fs::write(
            panel_home.join(".claude").join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"tok","refreshToken":"rt"}}"#,
        )
        .unwrap();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_host_pid}/check"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["ok"], true);
        assert_eq!(check["status"], "valid");
        assert_eq!(
            check["details"]["accountDir"].as_str(),
            Some(panel_home.join(".claude").to_str().unwrap())
        );

        // 2. Kimi isolated 零拷贝卡
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("ws-secret"),
            Some(r#"{"agent":"kimi","name":"Kimi 副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create kimi zero-copy failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let kimi_pid = created["profile"]["id"].as_str().unwrap().to_string();
        let kimi_dir = created["accountDir"].as_str().unwrap().to_string();
        assert!(created["loginCommand"]
            .as_str()
            .unwrap()
            .starts_with("KIMI_CODE_HOME="));

        // 3. activate Claude 零拷贝卡：写 <data>/accounts/claude-default-dir 指针
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_pid}/activate"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate claude zero-copy failed: {body}");
        let act: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(act["activated"], true);
        assert_eq!(act["defaultDir"].as_str(), Some(claude_dir.as_str()));
        let claude_pointer = data.join("accounts").join("claude-default-dir");
        assert_eq!(
            fs::read_to_string(&claude_pointer).unwrap().trim(),
            claude_dir,
            "激活零拷贝卡必须原子写默认指针"
        );

        // 4. activate Kimi 零拷贝卡：同样写指针
        let (code, _) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{kimi_pid}/activate"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let kimi_pointer = data.join("accounts").join("kimi-default-dir");
        assert_eq!(fs::read_to_string(&kimi_pointer).unwrap().trim(), kimi_dir);

        // 5. 切回 Claude api_key 卡（D-021）：第三方 API 统一落盘唯一共享副本
        // 目录 accounts/claude/account-api 并原子写指针指向它（不再交还宿主，
        // 宿主 ~/.claude 字节与 mtime 零触碰）
        let host_creds_before = {
            let p = panel_home.join(".claude/.credentials.json");
            (fs::read(&p).unwrap(), fs::metadata(&p).unwrap().modified().unwrap())
        };
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("ws-secret"),
            Some(r#"{"agent":"claude","name":"Claude Key","apiKey":"sk-ant-test-fixture"}"#),
        )
        .await;
        assert_eq!(code, 201, "create claude api_key failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let key_pid = created["id"].as_str().unwrap().to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{key_pid}/activate"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate claude api_key failed: {body}");
        let act: serde_json::Value = serde_json::from_str(&body).unwrap();
        let shared_api_dir = data.join("claude-accounts").join("account-api");
        assert_eq!(
            act["defaultDir"].as_str(),
            Some(shared_api_dir.to_str().unwrap()),
            "ApiKey 卡激活必须指向唯一共享副本目录"
        );
        assert_eq!(
            fs::read_to_string(&claude_pointer).unwrap().trim(),
            shared_api_dir.to_str().unwrap(),
            "切回 api_key 卡必须把默认指针写向共享副本目录"
        );
        let api_settings =
            fs::read_to_string(shared_api_dir.join("settings.json")).unwrap();
        assert!(
            api_settings.contains("sk-ant-test-fixture"),
            "共享副本目录必须承载第三方 API Key"
        );
        // D-021 AT1 红线：宿主默认目录零触碰（字节+mtime）。
        assert_eq!(
            host_creds_before,
            {
                let p = panel_home.join(".claude/.credentials.json");
                (fs::read(&p).unwrap(), fs::metadata(&p).unwrap().modified().unwrap())
            },
            "宿主 .credentials.json 必须字节与 mtime 零改动"
        );
        assert!(
            !panel_home.join(".claude/settings.json").exists(),
            "宿主 settings.json 绝不被 ApiKey 卡激活创建"
        );
        assert!(kimi_pointer.exists(), "其他平台指针不受影响");

        // 6. 删除 Kimi 零拷贝副号卡：安全清理专属副号目录 + 指向它的指针
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{kimi_pid}"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete kimi zero-copy failed: {body}");
        assert!(!std::path::Path::new(&kimi_dir).exists(), "副号目录必须已删除");
        assert!(!kimi_pointer.exists(), "指向被删目录的指针必须已清除");

        // 7. GET /system/account-manifests：五家清单 + 文件路径
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/account-manifests",
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "list manifests failed: {body}");
        let manifests: serde_json::Value = serde_json::from_str(&body).unwrap();
        let list = manifests["manifests"].as_array().unwrap();
        assert_eq!(list.len(), 5);
        assert!(manifests["files"]["claude"].as_str().is_some());
        let mut claude_manifest = list
            .iter()
            .find(|m| m["agent"] == "claude")
            .unwrap()
            .clone();
        assert_eq!(claude_manifest["envVar"], "CLAUDE_CONFIG_DIR");

        // 8. PUT /system/account-manifests/claude：热更落盘即刻生效
        claude_manifest["shared"]
            .as_array_mut()
            .unwrap()
            .push(json!("custom-hot-dir"));
        let (code, body) = http_req(
            addr,
            "PUT",
            "/api/v1/system/account-manifests/claude",
            Some("ws-secret"),
            Some(&claude_manifest.to_string()),
        )
        .await;
        assert_eq!(code, 200, "update manifest failed: {body}");
        let manifest_path = data
            .join("account-manifests")
            .join("claude.json");
        let disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert!(disk["shared"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "custom-hot-dir"));
        // 再次读取回热更后的清单。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/account-manifests",
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert!(body.contains("custom-hot-dir"));
    }

    // 061 S2 / I-098：R1 对抗路径 API 级回归。骨架软链算法支持后缀 `*` 通配符，
    // 故热更清单绝不允许通配符命中核心鉴权项（`.credentials.json` 等）。本测试
    // 走真实 HTTP 栈实测：通配符 shared 模式 PUT 一律 400 且绝不落盘；随后建
    // isolated 副号证明宿主 `.credentials.json` 绝不被软链共享；合法通配符正例
    // （conversation_summaries.db*）保持 200 正常落盘。全程临时 HOME/data_dir/
    // 监听端口，零触碰现网 socket 与真实账号。
    #[tokio::test]
    async fn api_account_manifest_rejects_wildcard_core_auth_sharing() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        // 临时宿主 $HOME/.claude：合成凭据 + 普通文件（绝无真实凭据）。
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude").join(".credentials.json"),
            r#"{"synthetic":true}"#,
        )
        .unwrap();
        fs::write(home.join(".claude").join("notes.txt"), "synthetic notes").unwrap();

        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("api-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let manifest_path = data.join("account-manifests").join("claude.json");

        // 1. GET 当前 claude 清单：内置默认（未落盘），isolated 含 .credentials.json。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/account-manifests",
            Some("api-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "list manifests failed: {body}");
        let manifests: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_manifest = manifests["manifests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["agent"] == "claude")
            .unwrap()
            .clone();
        assert!(!manifest_path.exists(), "GET 不得把内置清单落盘");
        assert!(claude_manifest["isolated"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == ".credentials.json"));

        // 2. 对抗 PUT：isolated 移除 .credentials.json、shared 依次追加通配符，
        //    全部 400，且磁盘清单始终不存在（拒绝即零落盘、零篡改）。
        let builtin_shared = claude_manifest["shared"].as_array().unwrap().clone();
        for pattern in ["*", ".credentials*", "auth*", ".claude*"] {
            let mut hostile = claude_manifest.clone();
            hostile["isolated"]
                .as_array_mut()
                .unwrap()
                .retain(|v| v != ".credentials.json");
            let mut shared = builtin_shared.clone();
            shared.push(json!(pattern));
            hostile["shared"] = json!(shared);
            let (code, body) = http_req(
                addr,
                "PUT",
                "/api/v1/system/account-manifests/claude",
                Some("api-secret"),
                Some(&hostile.to_string()),
            )
            .await;
            assert_eq!(code, 400, "wildcard {pattern} must be rejected: {body}");
            assert!(
                !manifest_path.exists(),
                "拒绝后磁盘清单不得被写入（pattern={pattern}）"
            );
        }

        // 3. 建 isolated 副号：201；宿主 .credentials.json 绝不软链进副号目录
        //    （既不是软链也不存在，绝不共享宿主凭据）。对照项 notes.txt 正常自动
        //    共享软链，证明骨架确实扫描过宿主目录（防「骨架未跑 → 凭据恰好不在」
        //    的假阳性）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("api-secret"),
            Some(r#"{"agent":"claude","name":"Claude 副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create isolated claude account failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let account_dir = std::path::PathBuf::from(created["accountDir"].as_str().unwrap());
        assert!(account_dir.is_dir(), "零拷贝骨架必须已确保");
        let cred_link = account_dir.join(".credentials.json");
        let cred_meta = fs::symlink_metadata(&cred_link).ok();
        assert!(
            cred_meta.is_none(),
            "副号目录绝不允许出现宿主 .credentials.json（软链或复制）：{cred_meta:?}"
        );
        let notes_meta = fs::symlink_metadata(account_dir.join("notes.txt")).ok();
        assert!(
            notes_meta
                .as_ref()
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false),
            "notes.txt 应被自动共享软链（对照项）：{notes_meta:?}"
        );

        // 4. 正向对照：合法通配符 conversation_summaries.db* 追加进 shared，
        //    PUT 200 且成功原子落盘。
        let mut legal = claude_manifest.clone();
        legal["shared"]
            .as_array_mut()
            .unwrap()
            .push(json!("conversation_summaries.db*"));
        let (code, body) = http_req(
            addr,
            "PUT",
            "/api/v1/system/account-manifests/claude",
            Some("api-secret"),
            Some(&legal.to_string()),
        )
        .await;
        assert_eq!(code, 200, "legal wildcard update failed: {body}");
        assert!(manifest_path.is_file(), "合法清单必须落盘");
        let disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert!(disk["shared"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "conversation_summaries.db*"));
    }

    #[tokio::test]
    async fn api_quota_and_ws_routes_work() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("ws-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. Create an API-key Claude profile
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("ws-secret"),
            Some(r#"{"agent":"claude","name":"Claude Key","apiKey":"sk-ant-test-fixture"}"#),
        )
        .await;
        assert_eq!(code, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();

        // 2. POST /api/v1/profiles/{id}/quota returns supported: false cleanly
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/quota"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(updated["quota"]["supported"], false);
        assert_eq!(updated["quota"]["planTier"], "API 预设");

        // 3. POST /api/v1/profiles/refresh-quotas with empty body works
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/refresh-quotas",
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let batch: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0]["quota"]["supported"], false);

        // 4. POST /api/v1/profiles/{id}/refresh-token：I-094 合规拒止（面板零
        // 代发刷新；API 卡无 RT 可刷，同样回 400 明确引导原版 CLI 自管续期）
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/refresh-token"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("claude CLI"));
        assert!(body.contains("不再代发刷新请求"));

        // 5. WS route requires token and accepts ?token=... query parameter
        let (code, _) = http_req(addr, "GET", "/api/v1/instances/t1/ws", None, None).await;
        assert_eq!(code, 401);

        let (code, _) = http_req(
            addr,
            "GET",
            "/api/v1/instances/t1/ws?token=ws-secret&cols=100&rows=30",
            None,
            None,
        )
        .await;
        // Auth passes; WebSocketUpgrade returns 400/426 because plain http_req lacks Upgrade: websocket headers (not 401 or 404).
        assert!(code != 401 && code != 404, "unexpected status code for WS route: {code}");
    }

    #[tokio::test]
    async fn api_provider_options_roundtrip_and_test_endpoint_with_mock_server() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        // Start a local mock upstream LLM API server
        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = mock_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let req_lower = req_str.to_ascii_lowercase();
                    let first_line = req_str.lines().next().unwrap_or("");

                    let (status_line, body) = if !first_line.starts_with("GET ") {
                        ("405 Method Not Allowed", json!({"error": "only GET allowed"}).to_string())
                    } else if req_lower.contains("x-api-key: tk-secret-profile-777")
                        || req_lower.contains("authorization: bearer tk-secret-profile-777")
                        || req_lower.contains("authorization: bearer sk-direct-ok")
                        || req_lower.contains("x-goog-api-key: aiza-gemini-ok")
                    {
                        if first_line.contains("/v1beta/models") {
                            (
                                "200 OK",
                                json!({
                                    "models": [
                                        { "name": "models/gemini-2.5-pro" },
                                        { "name": "models/gemini-2.5-flash" }
                                    ]
                                })
                                .to_string(),
                            )
                        } else {
                            (
                                "200 OK",
                                json!({
                                    "data": [
                                        { "id": "claude-sonnet-4" },
                                        { "id": "claude-opus-4" }
                                    ]
                                })
                                .to_string(),
                            )
                        }
                    } else if first_line.contains("/404-endpoint") {
                        ("404 Not Found", json!({"error": "not found"}).to_string())
                    } else {
                        ("401 Unauthorized", json!({"error": "invalid key"}).to_string())
                    };

                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("panel-tok".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let mock_base = format!("http://{mock_addr}");

        // 1. Create profile with providerOptions (and verify sensitive option key is stripped)
        let create_body = json!({
            "agent": "claude",
            "name": "DeepSeek Anthropic",
            "apiKey": "tk-secret-profile-777",
            "baseUrl": mock_base,
            "model": "deepseek-chat",
            "providerOptions": {
                "presetId": "deepseek-anthropic",
                "claudeAuthMode": "auth_token",
                "claudeHaikuModel": "deepseek-chat",
                "badSecret": "must-not-save"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("panel-tok"),
            Some(&create_body),
        )
        .await;
        assert_eq!(code, 201);
        assert!(!body.contains("tk-secret-profile-777"));
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();

        // 2. GET /profiles/{id} returns providerOptions without sensitive keys
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}"),
            Some("panel-tok"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["providerOptions"]["presetId"], "deepseek-anthropic");
        assert_eq!(detail["providerOptions"]["claudeAuthMode"], "auth_token");
        assert!(detail["providerOptions"].get("badSecret").is_none());

        // 3. PUT /profiles/{id} updates providerOptions
        let update_body = json!({
            "providerOptions": {
                "presetId": "deepseek-anthropic",
                "claudeAuthMode": "auth_token",
                "claudeTimeoutMs": "600000"
            }
        })
        .to_string();
        let (code, _) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("panel-tok"),
            Some(&update_body),
        )
        .await;
        assert_eq!(code, 200);
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}"),
            Some("panel-tok"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let detail_after: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail_after["providerOptions"]["claudeTimeoutMs"], "600000");
        assert!(detail_after["providerOptions"]
            .get("claudeHaikuModel")
            .is_none());

        // 4. POST /profiles/test-endpoint with direct apiKey returns 200 & model list
        let probe_ok = json!({
            "agent": "codex",
            "baseUrl": mock_base,
            "apiKey": "sk-direct-ok"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/test-endpoint",
            Some("panel-tok"),
            Some(&probe_ok),
        )
        .await;
        assert_eq!(code, 200);
        assert!(!body.contains("sk-direct-ok"));
        let res_ok: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res_ok["ok"], true);
        assert_eq!(res_ok["statusCode"], 200);
        assert_eq!(res_ok["modelsSample"][0], "claude-sonnet-4");

        // 5. POST /profiles/test-endpoint with Gemini uses x-goog-api-key header (not URL query)
        let probe_gem = json!({
            "agent": "gemini",
            "baseUrl": mock_base,
            "apiKey": "aiza-gemini-ok"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/test-endpoint",
            Some("panel-tok"),
            Some(&probe_gem),
        )
        .await;
        assert_eq!(code, 200);
        assert!(!body.contains("aiza-gemini-ok"));
        let res_gem: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res_gem["ok"], true);
        assert!(res_gem["endpointUrl"].as_str().unwrap().ends_with("/v1beta/models"));
        assert_eq!(res_gem["modelsSample"][0], "models/gemini-2.5-pro");

        // 6. POST /profiles/test-endpoint with wrong key gets 401 friendly failure
        let probe_401 = json!({
            "agent": "codex",
            "baseUrl": mock_base,
            "apiKey": "sk-wrong-key"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/test-endpoint",
            Some("panel-tok"),
            Some(&probe_401),
        )
        .await;
        assert_eq!(code, 200);
        assert!(!body.contains("sk-wrong-key"));
        let res_401: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res_401["ok"], false);
        assert_eq!(res_401["statusCode"], 401);
        assert!(res_401["message"].as_str().unwrap().contains("401/403"));

        // 7. POST /profiles/test-endpoint using profileId decrypts stored key & never leaks plaintext
        let probe_pid = json!({
            "agent": "claude",
            "profileId": pid
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/test-endpoint",
            Some("panel-tok"),
            Some(&probe_pid),
        )
        .await;
        assert_eq!(code, 200);
        assert!(!body.contains("tk-secret-profile-777"));
        let res_pid: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res_pid["ok"], true);
        assert_eq!(res_pid["statusCode"], 200);
        assert_eq!(res_pid["modelsSample"][0], "claude-sonnet-4");

        // 8. Invalid scheme rejected with 400
        let probe_bad_url = json!({
            "agent": "codex",
            "baseUrl": "ftp://invalid.local"
        })
        .to_string();
        let (code, _) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/test-endpoint",
            Some("panel-tok"),
            Some(&probe_bad_url),
        )
        .await;
        assert_eq!(code, 400);

        mock_task.abort();
    }

    #[test]
    fn constant_time_eq_handles_boundaries() {
        assert!(constant_time_eq("", ""));
        assert!(constant_time_eq("ap_abc123", "ap_abc123"));
        assert!(!constant_time_eq("ap_abc123", "ap_abc124"));
        assert!(!constant_time_eq("ap_abc123", "bp_abc123"));
        assert!(!constant_time_eq("ap_abc123", "ap_abc12"));
        assert!(!constant_time_eq("", "a"));
        assert!(!constant_time_eq("a", ""));
        assert!(constant_time_eq("tökén-üñïcode", "tökén-üñïcode"));
        assert!(!constant_time_eq("tökén-üñïcode", "tökén-üñïcodf"));
    }

    #[tokio::test]
    async fn api_default_no_auth_and_explicit_token_auth_work() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let token = "ap_explicit_test_token_12345".to_string();
        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some(token.clone()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();

        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. /api/v1/health is exempt from auth and reports authEnabled: true when --token is set
        let (code, body) = http_req(addr, "GET", "/api/v1/health", None, None).await;
        assert_eq!(code, 200);
        let health: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["authEnabled"], true);

        // 2. /api/v1/profiles rejects missing or invalid token
        let (code, _) = http_req(addr, "GET", "/api/v1/profiles", None, None).await;
        assert_eq!(code, 401);
        let (code, _) = http_req(addr, "GET", "/api/v1/profiles", Some("ap_wrong"), None).await;
        assert_eq!(code, 401);

        // 3. Authorization: Bearer <token> succeeds
        let (code, _) = http_req(addr, "GET", "/api/v1/profiles", Some(&token), None).await;
        assert_eq!(code, 200);

        // 4. X-Panel-Token: <token> succeeds
        let (code, _) = http_req_with_headers(
            addr,
            "GET",
            "/api/v1/profiles",
            &[("X-Panel-Token", &token)],
            None,
        )
        .await;
        assert_eq!(code, 200);

        // 5. /ws rejects missing ?token= and accepts valid ?token=
        let (code, _) = http_req(addr, "GET", "/api/v1/instances/t1/ws", None, None).await;
        assert_eq!(code, 401);
        let (code, _) = http_req(
            addr,
            "GET",
            &format!("/api/v1/instances/t1/ws?token={token}"),
            None,
            None,
        )
        .await;
        assert!(code != 401 && code != 404, "unexpected status for WS route: {code}");

        // 6. Default mode (no --token) reports authEnabled: false and allows unauthenticated LAN access
        let default_cfg = AppConfig::resolve(
            Some(tmp.path().join("data-noauth")),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        assert!(default_cfg.token.is_none());
        default_cfg.ensure_dirs().unwrap();
        let crypto2 = CryptoService::load_or_create(&default_cfg.data_dir).unwrap();
        let db2 = Db::open(&default_cfg.db_path()).unwrap();
        let herdr2 = HerdrClient::with_socket(home, tmp.path().join("missing2.sock"));
        let oauth2 = OAuthManager::new(db2.clone(), crypto2.clone());
        let state2 = AppState {
            config: default_cfg,
            db: db2,
            crypto: crypto2,
            herdr: herdr2,
            oauth: oauth2,
        };
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener2,
                build_router(state2).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let (code, body) = http_req(addr2, "GET", "/api/v1/health", None, None).await;
        assert_eq!(code, 200);
        let health2: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(health2["authEnabled"], false);
        let (code, _) = http_req(addr2, "GET", "/api/v1/profiles", None, None).await;
        assert_eq!(code, 200);
    }

    #[tokio::test]
    async fn api_sessions_resume_and_switch_profile_work() {
        use std::sync::{Arc, Mutex};

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();

        // Populate Claude session + projects + pid session file
        let claude_proj = home.join(".claude/projects/-tmp-proj");
        fs::create_dir_all(&claude_proj).unwrap();
        fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        fs::write(
            claude_proj.join("ses-claude-1.jsonl"),
            format!(
                "{{\"sessionId\":\"ses-claude-1\",\"cwd\":\"{}\",\"type\":\"user\",\"message\":{{\"content\":\"Refactor auth\"}}}}\n{{\"sessionId\":\"ses-claude-1\",\"type\":\"ai-title\",\"aiTitle\":\"Auth Refactor\"}}\n",
                work_dir.display()
            ),
        )
        .unwrap();
        fs::write(
            home.join(".claude/sessions/31337.json"),
            r#"{"pid":31337,"sessionId":"ses-claude-1"}"#,
        )
        .unwrap();

        // Populate Codex session
        let codex_day = home.join(".codex/sessions/2026/11/24");
        fs::create_dir_all(&codex_day).unwrap();
        fs::write(
            codex_day.join("rollout-2026-11-24-ses-codex-1.jsonl"),
            format!(
                "{{\"timestamp\":\"2026-11-24T08:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"ses-codex-1\",\"cwd\":\"{}\"}}}}\n{{\"timestamp\":\"2026-11-24T08:00:01Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"message\":\"Fix tests\"}}}}\n",
                work_dir.display()
            ),
        )
        .unwrap();

        // Track herdr RPC calls
        let recorded_calls: Arc<Mutex<Vec<(String, serde_json::Value)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let t42_interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let calls_ref = recorded_calls.clone();
        let t42_interrupted_srv = t42_interrupted.clone();
        let sock_path = tmp.path().join("herdr-sessions.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();

        let mock_server = tokio::spawn(async move {
            let mut next_addr = 10u32;
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let calls = calls_ref.clone();
                let t42_flag = t42_interrupted_srv.clone();
                let cwd_clone = mock_cwd.clone();
                next_addr += 1;
                let addr_str = format!("t{next_addr}");
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("").to_string();
                    let params = req["params"].clone();
                    calls.lock().unwrap().push((method.clone(), params.clone()));

                    let result = match method.as_str() {
                        "terminal.list" => json!({
                            "terminals": [
                                {
                                    "address": "t2",
                                    "name": "live-claude",
                                    "labels": {
                                        "agent_panel.managed": "true",
                                        "agent_panel.agent": "claude",
                                        "herdr.space": "work-space",
                                        "ovis.workspace": "ws-bare"
                                    },
                                    "argv": ["claude"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "turn": 1,
                                    "foreground": { "pid": 31337, "argv": ["claude"] }
                                },
                                {
                                    "address": "t42",
                                    "name": null,
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "turn": 2
                                }
                            ]
                        }),
                        "terminal.get" => {
                            let target = params["terminal"].as_str().unwrap_or("");
                            if target == "unknown-term" {
                                json!({
                                    "address": "t99",
                                    "name": "unknown-term",
                                    "labels": {},
                                    "argv": ["claude"],
                                    "cwd": "/tmp/nonexistent-cwd-xyz",
                                    "state": "live",
                                    "status": { "state": "idle" }
                                })
                            } else if target == "t42" {
                                let fg = if t42_flag.load(std::sync::atomic::Ordering::SeqCst) {
                                    json!({ "pid": 420000, "argv": ["/bin/bash"] })
                                } else {
                                    json!({ "pid": 424242, "argv": ["agy", "--conversation", "ses-agy-1"] })
                                };
                                json!({
                                    "address": "t42",
                                    "name": null,
                                    "labels": {
                                        "herdr.space": "ovis-ws",
                                        "ovis.workspace": "main-ws",
                                        "ovis.tab": "tab-1"
                                    },
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "foreground": fg
                                })
                            } else {
                                json!({
                                    "address": "t2",
                                    "name": "live-claude",
                                    "labels": {
                                        "agent_panel.managed": "true",
                                        "agent_panel.agent": "claude",
                                        "agent_panel.profile_id": "p-old",
                                        "herdr.space": "work-space",
                                        "ovis.workspace": "ws-bare"
                                    },
                                    "argv": ["claude"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "foreground": { "pid": 31337, "argv": ["claude"] }
                                })
                            }
                        }
                        "terminal.run" => json!({
                            "address": addr_str,
                            "name": params["name"],
                            "labels": params["labels"],
                            "argv": params["argv"],
                            "cwd": params["cwd"],
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 0
                        }),
                        "terminal.interrupt" => {
                            if params["terminal"].as_str() == Some("t42") {
                                t42_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            json!({ "outcome": "stopped", "key": "esc" })
                        }
                        "terminal.keys" => json!({ "status": "idle", "turn": 2 }),
                        "terminal.send" => json!({ "status": "working", "turn": 1 }),
                        "terminal.kill" => {
                            json!({ "address": params["terminal"], "state": "finished" })
                        }
                        "terminal.rm" => json!({ "removed": params["terminal"] }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg.clone(),
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router_state = state.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(router_state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // Create two Claude profiles
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            None,
            Some(r#"{"agent":"claude","name":"Claude A","apiKey":"sk-ant-a-1111"}"#),
        )
        .await;
        assert_eq!(code, 201);
        let pid_a = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            None,
            Some(r#"{"agent":"claude","name":"Claude B","apiKey":"sk-ant-b-2222"}"#),
        )
        .await;
        assert_eq!(code, 201);
        let pid_b = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 1. GET /api/v1/sessions annotates running live instance for Claude session
        let (code, body) = http_req(addr, "GET", "/api/v1/sessions?limit=20", None, None).await;
        assert_eq!(code, 200);
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 2);
        let cl_item = list.iter().find(|s| s["agent"] == "claude").unwrap();
        assert_eq!(cl_item["sessionId"], "ses-claude-1");
        assert_eq!(cl_item["title"], "Auth Refactor");
        assert_eq!(cl_item["runningInstanceName"], "live-claude");
        assert_eq!(cl_item["runningInstanceAddress"], "t2");

        // Filter by agent
        let (code, body) = http_req(addr, "GET", "/api/v1/sessions?agent=codex", None, None).await;
        assert_eq!(code, 200);
        let codex_list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(codex_list.len(), 1);
        assert_eq!(codex_list[0]["sessionId"], "ses-codex-1");

        // Invalid agent -> 400
        let (code, _) = http_req(addr, "GET", "/api/v1/sessions?agent=notanagent", None, None).await;
        assert_eq!(code, 400);

        // 2a. POST /api/v1/instances/resume blocks already-running session with 409 Conflict
        // D-112：历史恢复统一走宿主原生环境（无 profileId）。
        let conflict_resume_body = json!({
            "agent": "claude",
            "sessionId": "ses-claude-1",
            "cwd": work_dir.display().to_string(),
            "fullAccess": true,
            "initialPrompt": "continue"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            None,
            Some(&conflict_resume_body),
        )
        .await;
        assert_eq!(code, 409, "expected 409 conflict for running session: {body}");
        assert!(body.contains("live-claude"));

        // 2a'. D-112：带非原生 profileId 的历史恢复一律 400 拒绝
        let rejected_profile_resume = json!({
            "agent": "claude",
            "sessionId": "ses-claude-2",
            "profileId": pid_a,
            "cwd": work_dir.display().to_string(),
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            None,
            Some(&rejected_profile_resume),
        )
        .await;
        assert_eq!(code, 400, "non-native profileId resume must be rejected: {body}");
        assert!(body.contains("已取消选鉴权恢复"), "unexpected body: {body}");

        // 2b. POST /api/v1/instances/resume succeeds for a non-running session (native env only)
        let resume_body = json!({
            "agent": "claude",
            "sessionId": "ses-claude-2",
            "cwd": work_dir.display().to_string(),
            "fullAccess": true,
            "initialPrompt": "continue"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            None,
            Some(&resume_body),
        )
        .await;
        assert_eq!(code, 201, "resume failed: {body}");
        let resumed: serde_json::Value = serde_json::from_str(&body).unwrap();
        // D-112 统一走宿主原生命令路径：未显式传 name 时终端名回落编号（与旧无 profileId 恢复一致）。
        assert_eq!(resumed["name"], resumed["address"]);
        assert_eq!(resumed["sessionId"], "ses-claude-2");
        assert!(resumed["profileId"].is_null(), "D-112 native resume must not bind a profile: {body}");
        assert_eq!(resumed["labels"]["agent_panel.session_id"], "ses-claude-2");

        // Verify GET /api/v1/instances enriches minimal terminal.list entries (e.g. Ovis t42)
        let (code, body) = http_req(addr, "GET", "/api/v1/instances", None, None).await;
        assert_eq!(code, 200);
        let instances: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let t42_view = instances.iter().find(|i| i["address"] == "t42").unwrap();
        assert_eq!(t42_view["agent"], "antigravity");
        assert_eq!(t42_view["sessionId"], "ses-agy-1");
        assert_eq!(t42_view["labels"]["ovis.workspace"], "main-ws");

        // Verify D-112 native resume: new bash shell + injected host-default command, no isolated dir
        {
            let calls = recorded_calls.lock().unwrap();
            let (_, run_params) = calls
                .iter()
                .rev()
                .find(|(m, _)| m == "terminal.run")
                .unwrap();
            assert_eq!(run_params["argv"], json!(["/bin/bash"]));
            let send_texts: Vec<String> = calls
                .iter()
                .filter(|(m, _)| m == "terminal.send")
                .filter_map(|(_, p)| p["text"].as_str().map(str::to_string))
                .collect();
            let cmd = send_texts
                .iter()
                .find(|t| t.contains("ses-claude-2"))
                .expect("resume command must be injected into fresh bash shell");
            assert!(
                cmd.contains("'claude'")
                    && cmd.contains("'--resume'")
                    && cmd.contains("'ses-claude-2'"),
                "native resume command must resume same session: {cmd}"
            );
            assert!(
                !cmd.contains("CLAUDE_CONFIG_DIR='") && cmd.contains("-u CLAUDE_CONFIG_DIR"),
                "native resume must strip isolated CLAUDE_CONFIG_DIR: {cmd}"
            );
        }
        assert!(
            !cfg.instances_dir().join("claude-r-ses-clau").exists(),
            "native resume must not create instances/<name>/"
        );

        // Unsupported agent resume returns 400
        let bad_resume = json!({
            "agent": "gemini",
            "sessionId": "g-1",
            "profileId": pid_a,
            "cwd": work_dir.display().to_string()
        })
        .to_string();
        let (code, _) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            None,
            Some(&bad_resume),
        )
        .await;
        assert_eq!(code, 400);

        // 3a. Switch bare non-shell terminal (live-claude, API cards) -> D-112 M10: 409 rejected
        let switch_body = json!({
            "profileId": pid_b,
            "fullAccess": false
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/live-claude/switch-profile",
            None,
            Some(&switch_body),
        )
        .await;
        assert_eq!(code, 409, "D-112 API live switch must be rejected: {body}");
        assert!(
            body.contains("第三方 API 会话不支持原壳换号")
                || body.contains("禁止切换至第三方 API 账号卡"),
            "unexpected body: {body}"
        );
        {
            let calls = recorded_calls.lock().unwrap();
            assert!(
                !calls.iter().any(|(m, p)| m == "terminal.kill" && p["terminal"] == "live-claude"),
                "rejected API switch must not kill the terminal"
            );
        }

        // 3b. Switch Ovis /bin/bash shell (t42 running agy) -> reusedShell == true, no kill/rm, run-session.sh sent in-place
        // D-015：Antigravity 卡改由零拷贝账号流程直插（import-oauth 已拒 antigravity），
        // 主号哨兵绑定宿主 HOME。
        let agy_switch_payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(),
                crate::providers::antigravity::HOST_DEFAULT_HOME_SENTINEL.to_string(),
            )]),
            ..Default::default()
        };
        let mut agy_switch_row = s2_legacy_row(
            "agy-switch",
            AgentKind::Antigravity,
            AuthKind::OAuth,
            &agy_switch_payload,
            &state.crypto,
        );
        agy_switch_row.summary.name = "Agy Switch".to_string();
        state.db.insert_profile(&agy_switch_row).unwrap();
        let pid_agy = agy_switch_row.summary.id.clone();

        let switch_agy_body = json!({
            "profileId": pid_agy,
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/t42/switch-profile",
            None,
            Some(&switch_agy_body),
        )
        .await;
        assert_eq!(code, 200, "switch-profile t42 failed: {body}");
        let switched_t42: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(switched_t42["address"], "t42");
        assert_eq!(switched_t42["agent"], "antigravity");
        assert_eq!(switched_t42["profileId"], pid_agy);
        assert_eq!(switched_t42["profileName"], "Agy Switch");
        assert_eq!(switched_t42["sessionId"], "ses-agy-1");
        assert_eq!(switched_t42["reusedShell"], true);
        assert_eq!(switched_t42["managedByPanel"], true);
        assert_eq!(switched_t42["labels"]["herdr.space"], "ovis-ws");
        assert_eq!(switched_t42["labels"]["ovis.workspace"], "main-ws");

        let t42_script = cfg
            .instances_dir()
            .join("antigravity-s-t42-ses-agy")
            .join("run-session.sh");
        {
            let calls = recorded_calls.lock().unwrap();
            assert!(!calls.iter().any(|(m, p)| m == "terminal.kill" && p["terminal"] == "t42"));
            assert!(!calls.iter().any(|(m, p)| m == "terminal.rm" && p["terminal"] == "t42"));
            assert!(calls.iter().any(|(m, p)| m == "terminal.interrupt" && p["terminal"] == "t42"));
            // I-059：原壳换号不再发 ctrl+u，改为 PTY 复位前缀（wrap_shell_reset_command）
            assert!(!calls.iter().any(|(m, p)| m == "terminal.keys" && p["terminal"] == "t42" && p["keys"] == json!(["ctrl+u"])));
            let expected_send = crate::api::instances::wrap_shell_reset_command(&format!(" bash '{}'", t42_script.display()));
            assert!(calls.iter().any(|(m, p)| m == "terminal.send" && p["terminal"] == "t42" && p["text"] == expected_send));
            assert!(calls.iter().any(|(m, p)| {
                m == "terminal.label"
                    && p["terminal"] == "t42"
                    && p["labels"]["agent_panel.profile_name"] == "Agy Switch"
                    && p["labels"]["agent_panel.session_id"] == "ses-agy-1"
            }));
        }
        let t42_script_body = fs::read_to_string(&t42_script).unwrap();
        // D-015：主号切换保留真实宿主 HOME + AGY_SHIM_BYPASS，不再有隔离目录
        // DBUS/GEMINI_CLI_HOME 条目。
        assert!(t42_script_body.contains("export AGY_SHIM_BYPASS='1'"));
        assert!(t42_script_body.contains(&format!("export HOME='{}'", home.display())));
        assert!(!t42_script_body.contains("export DBUS_SESSION_BUS_ADDRESS="));
        assert!(!t42_script_body.contains("export GEMINI_CLI_HOME="));
        assert!(t42_script_body.contains("exec 'agy' '--dangerously-skip-permissions' '--conversation' 'ses-agy-1'"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&t42_script).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // 4. switch-profile returns 400 with clear Chinese message when session_id cannot be auto-detected
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/unknown-term/switch-profile",
            None,
            Some(&switch_body),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("未能自动识别"));

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_delete_live_instance_returns_friendly_409_warning() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let sock_path = tmp.path().join("herdr-live-del.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "error": {
                            "code": -32000,
                            "message": "t47 is still running (kill it first: hc kill t47)",
                            "data": { "kind": "live" }
                        }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (code, body) = http_req(addr, "DELETE", "/api/v1/instances/t47", None, None).await;
        assert_eq!(code, 409, "expected 409 Conflict, got {code}: {body}");
        assert!(body.contains("请先点击「终止」停止进程后再清理移除"));

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_delete_instance_cleans_isolated_dir_by_default_without_touching_symlink_targets() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let host_conv_dir = home.join(".gemini/antigravity-cli/conversations");
        fs::create_dir_all(&host_conv_dir).unwrap();
        let host_session_file = host_conv_dir.join("1f64de13.db");
        fs::write(&host_session_file, b"host-session-data").unwrap();

        let sock_path = tmp.path().join("herdr-del-clean.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": { "removed": true }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();

        // Instance 1: default DELETE should remove isolated dir but preserve symlink target
        let inst1_dir = cfg.instances_dir().join("antigravity-r-1f64de13");
        let inst1_app = inst1_dir.join(".gemini/antigravity-cli");
        fs::create_dir_all(&inst1_app).unwrap();
        fs::write(inst1_app.join("antigravity-oauth-token"), b"isolated-secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&host_conv_dir, inst1_app.join("conversations")).unwrap();

        db.upsert_instance(&crate::models::StoredInstanceRecord {
            name: "antigravity-r-1f64de13".into(),
            herdr_address: Some("t47".into()),
            agent: crate::models::AgentKind::Antigravity,
            profile_id: "p1".into(),
            profile_name: "acct2".into(),
            cwd: home.display().to_string(),
            profile_dir: inst1_dir.display().to_string(),
            extra_args: vec![],
            created_at: "2026-11-25T00:00:00Z".into(),
        })
        .unwrap();

        // Instance 2: explicit cleanup_dir=false should keep isolated dir
        let inst2_dir = cfg.instances_dir().join("antigravity-r-keepdir");
        fs::create_dir_all(&inst2_dir).unwrap();
        fs::write(inst2_dir.join("marker.txt"), b"keep").unwrap();
        db.upsert_instance(&crate::models::StoredInstanceRecord {
            name: "antigravity-r-keepdir".into(),
            herdr_address: Some("t48".into()),
            agent: crate::models::AgentKind::Antigravity,
            profile_id: "p1".into(),
            profile_name: "acct2".into(),
            cwd: home.display().to_string(),
            profile_dir: inst2_dir.display().to_string(),
            extra_args: vec![],
            created_at: "2026-11-25T00:00:00Z".into(),
        })
        .unwrap();

        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (code, body) = http_req(addr, "DELETE", "/api/v1/instances/t47", None, None).await;
        assert_eq!(code, 200, "expected 200 OK, got {code}: {body}");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["deleted"], json!(true));
        assert_eq!(parsed["cleanedDir"], json!(true));
        assert!(!inst1_dir.exists(), "isolated dir should be removed by default");
        assert!(
            host_session_file.exists(),
            "host symlink target must never be deleted"
        );
        assert_eq!(fs::read(&host_session_file).unwrap(), b"host-session-data");

        let (code2, body2) = http_req(
            addr,
            "DELETE",
            "/api/v1/instances/t48?cleanup_dir=false",
            None,
            None,
        )
        .await;
        assert_eq!(code2, 200, "expected 200 OK, got {code2}: {body2}");
        let parsed2: serde_json::Value = serde_json::from_str(&body2).unwrap();
        assert_eq!(parsed2["cleanedDir"], json!(false));
        assert!(inst2_dir.exists(), "cleanup_dir=false must preserve dir");

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_live_truth_ignores_stale_idle_shell_and_blocks_cross_terminal_conflict() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("workspace");
        fs::create_dir_all(&work_dir).unwrap();

        // Seed a real Antigravity conversation summary in home so /api/v1/sessions discovers it
        let agy_dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_dir.join("conversations")).unwrap();
        fs::write(
            agy_dir.join("conversations/1f64de13-c439-4620-a407-3a35c79db806.db"),
            b"sqlite-placeholder",
        )
        .unwrap();
        let summaries_db = agy_dir.join("conversation_summaries.db");
        {
            let conn = rusqlite::Connection::open(&summaries_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT,
                    preview TEXT,
                    step_count INTEGER,
                    last_modified_time TEXT,
                    workspace_uris TEXT
                );",
            )
            .unwrap();
            let uri = format!("[\"file://{}\"]", work_dir.display());
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    "1f64de13-c439-4620-a407-3a35c79db806",
                    "Real Active Session",
                    "preview",
                    42i64,
                    "2026-11-25 01:20:00+00:00",
                    uri
                ],
            )
            .unwrap();
        }

        let sock_path = tmp.path().join("herdr-truth.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let cwd_str = work_dir.display().to_string();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let cwd_clone = cwd_str.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let params = &req["params"];
                    let result = match method {
                        "terminal.list" => json!({
                            "terminals": [
                                // Stale post-reboot idle shell t42 listed BEFORE t4g and WITH labels (tests enrich_live_terminals fix!)
                                {
                                    "address": "t42",
                                    "name": null,
                                    "labels": {
                                        "agent_panel.managed": "true",
                                        "agent_panel.agent": "antigravity",
                                        "agent_panel.profile_name": "Stale Account",
                                        "agent_panel.session_id": "1f64de13-c439-4620-a407-3a35c79db806"
                                    },
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "turn": 10
                                },
                                // Real Ovis-revived terminal t4g listed AFTER t42
                                {
                                    "address": "t4g",
                                    "name": null,
                                    "labels": {
                                        "ovis.workspace": "agent_panel"
                                    },
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "app": "antigravity", "state": "working" },
                                    "turn": 3
                                },
                                // Another live agy terminal t1 running a different session
                                {
                                    "address": "t1",
                                    "name": null,
                                    "labels": {},
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "app": "antigravity", "state": "idle" },
                                    "turn": 1
                                }
                            ]
                        }),
                        "terminal.get" => match params["terminal"].as_str().unwrap_or("") {
                            "t42" => json!({
                                "address": "t42",
                                "name": null,
                                "labels": {
                                    "agent_panel.managed": "true",
                                    "agent_panel.agent": "antigravity",
                                    "agent_panel.profile_name": "Stale Account",
                                    "agent_panel.session_id": "1f64de13-c439-4620-a407-3a35c79db806"
                                },
                                "argv": ["/bin/bash"],
                                "pid": 1001,
                                "cwd": cwd_clone,
                                "state": "live",
                                "status": { "state": "idle" },
                                "foreground": { "pid": 1001, "argv": ["/bin/bash"] }
                            }),
                            "t4g" => json!({
                                "address": "t4g",
                                "name": null,
                                "labels": {
                                    "ovis.workspace": "agent_panel"
                                },
                                "argv": ["/bin/bash"],
                                "pid": 2001,
                                "cwd": cwd_clone,
                                "state": "live",
                                "status": { "app": "antigravity", "state": "working" },
                                "foreground": {
                                    "pid": 2002,
                                    "argv": ["agy", "--conversation", "1f64de13-c439-4620-a407-3a35c79db806"]
                                }
                            }),
                            _ => json!({
                                "address": "t1",
                                "name": null,
                                "labels": {},
                                "argv": ["/bin/bash"],
                                "pid": 3001,
                                "cwd": cwd_clone,
                                "state": "live",
                                "status": { "app": "antigravity", "state": "idle" },
                                "foreground": {
                                    "pid": 3002,
                                    "argv": ["agy", "--conversation", "other-session-id"]
                                }
                            }),
                        },
                        "terminal.rm" => json!({ "removed": params["terminal"] }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();

        // Seed stale DB record for t42 and shared isolated dir also referenced by t4g
        let shared_dir = cfg.instances_dir().join("shared-iso-dir");
        fs::create_dir_all(&shared_dir).unwrap();
        fs::write(shared_dir.join("keep.txt"), b"active").unwrap();
        db.upsert_instance(&crate::models::StoredInstanceRecord {
            name: "t42".into(),
            herdr_address: Some("t42".into()),
            agent: crate::models::AgentKind::Antigravity,
            profile_id: "p-old".into(),
            profile_name: "Stale Account".into(),
            cwd: work_dir.display().to_string(),
            profile_dir: shared_dir.display().to_string(),
            extra_args: vec![],
            created_at: "2026-11-24T14:29:25Z".into(),
        })
        .unwrap();
        db.upsert_instance(&crate::models::StoredInstanceRecord {
            name: "t4g".into(),
            herdr_address: Some("t4g".into()),
            agent: crate::models::AgentKind::Antigravity,
            profile_id: "p-new".into(),
            profile_name: "Real Account".into(),
            cwd: work_dir.display().to_string(),
            profile_dir: shared_dir.display().to_string(),
            extra_args: vec![],
            created_at: "2026-11-25T00:55:00Z".into(),
        })
        .unwrap();

        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router_state = state.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(router_state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // Create an Antigravity account card for conflict checks (D-015 零拷贝直插)
        let agy_test_payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(),
                crate::providers::antigravity::HOST_DEFAULT_HOME_SENTINEL.to_string(),
            )]),
            ..Default::default()
        };
        let mut agy_test_row = s2_legacy_row(
            "agy-test",
            AgentKind::Antigravity,
            AuthKind::OAuth,
            &agy_test_payload,
            &state.crypto,
        );
        agy_test_row.summary.name = "Agy Test".to_string();
        state.db.insert_profile(&agy_test_row).unwrap();
        let pid_agy = agy_test_row.summary.id.clone();

        // 1. GET /api/v1/instances: t42 idle shell must NOT masquerade as Antigravity; t4g must be detected
        let (code, body) = http_req(addr, "GET", "/api/v1/instances", None, None).await;
        assert_eq!(code, 200);
        let insts: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let t42 = insts.iter().find(|i| i["address"] == "t42").unwrap();
        assert!(t42["agent"].is_null(), "idle shell t42 must have agent=null: {t42}");
        assert!(t42["sessionId"].is_null(), "idle shell t42 must have sessionId=null: {t42}");
        assert!(t42["profileName"].is_null(), "idle shell t42 must have profileName=null: {t42}");
        assert_eq!(t42["managedByPanel"], json!(false));

        let t4g = insts.iter().find(|i| i["address"] == "t4g").unwrap();
        assert_eq!(t4g["agent"], "antigravity");
        assert_eq!(t4g["sessionId"], "1f64de13-c439-4620-a407-3a35c79db806");

        // 2. GET /api/v1/sessions: runningInstanceAddress MUST point to real t4g, NOT stale t42
        let (code, body) = http_req(addr, "GET", "/api/v1/sessions?limit=20", None, None).await;
        assert_eq!(code, 200);
        let sessions: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let real = sessions
            .iter()
            .find(|s| s["sessionId"] == "1f64de13-c439-4620-a407-3a35c79db806")
            .unwrap();
        assert_eq!(real["runningInstanceAddress"], "t4g");

        // 3. Cross-terminal switch-profile onto already-running session (t1 -> t4g's session) must return 409
        let switch_conflict = json!({
            "profileId": pid_agy,
            "sessionId": "1f64de13-c439-4620-a407-3a35c79db806",
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/t1/switch-profile",
            None,
            Some(&switch_conflict),
        )
        .await;
        assert_eq!(code, 409, "expected 409 conflict for cross-terminal switch: {body}");
        assert!(body.contains("t4g"));

        // 4. Deleting stale t42 must NOT delete shared_dir while t4g DB record still references it
        let (code, body) = http_req(addr, "DELETE", "/api/v1/instances/t42", None, None).await;
        assert_eq!(code, 200, "delete t42 failed: {body}");
        let del_res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(del_res["cleanedDir"], json!(false));
        assert!(shared_dir.exists(), "shared_dir referenced by t4g must not be removed");

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_delete_sessions_supports_single_batch_and_protects_running_sessions() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("workspace");
        fs::create_dir_all(&work_dir).unwrap();

        // Seed 3 Antigravity conversations: s-live (running on t4g), s-del-1, s-del-2
        let agy_dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_dir.join("conversations")).unwrap();
        fs::create_dir_all(agy_dir.join("brain/s-del-1")).unwrap();
        fs::create_dir_all(agy_dir.join("brain/s-del-2")).unwrap();
        for sid in ["s-live", "s-del-1", "s-del-2"] {
            fs::write(agy_dir.join(format!("conversations/{sid}.db")), b"data").unwrap();
        }
        {
            let conn = rusqlite::Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, step_count INTEGER, last_modified_time TEXT, workspace_uris TEXT);",
            )
            .unwrap();
            let uri = format!("[\"file://{}\"]", work_dir.display());
            for sid in ["s-live", "s-del-1", "s-del-2"] {
                conn.execute(
                    "INSERT INTO conversation_summaries VALUES (?1, ?1, '', 1, '2026-11-25 01:00:00+00:00', ?2)",
                    rusqlite::params![sid, uri],
                )
                .unwrap();
            }
        }

        let sock_path = tmp.path().join("herdr-del-sessions.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let cwd_str = work_dir.display().to_string();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let cwd_clone = cwd_str.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "terminal.list" => json!({
                            "terminals": [
                                {
                                    "address": "t4g",
                                    "name": null,
                                    "labels": {},
                                    "argv": ["/bin/bash"],
                                    "pid": 2001,
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "app": "antigravity", "state": "working" },
                                    "foreground": { "pid": 2002, "argv": ["agy", "--conversation", "s-live"] }
                                }
                            ]
                        }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. Single delete of running session -> 409 Conflict
        let body_live = json!({ "items": [{ "agent": "antigravity", "sessionId": "s-live" }] }).to_string();
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(&body_live)).await;
        assert_eq!(code, 409, "expected 409 for running session: {body}");
        assert!(body.contains("t4g"));
        assert!(agy_dir.join("conversations/s-live.db").exists());

        // 2. Single delete of idle session -> 200 OK
        let body_one = json!({ "items": [{ "agent": "antigravity", "sessionId": "s-del-1" }] }).to_string();
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(&body_one)).await;
        assert_eq!(code, 200, "expected 200: {body}");
        let res1: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res1["deletedCount"], 1);
        assert!(!agy_dir.join("conversations/s-del-1.db").exists());
        assert!(!agy_dir.join("brain/s-del-1").exists());

        // 3. Batch delete mixing live + non-live -> deletes s-del-2 and skips s-live safely
        let body_batch = json!({
            "items": [
                { "agent": "antigravity", "sessionId": "s-live" },
                { "agent": "antigravity", "sessionId": "s-del-2" }
            ]
        })
        .to_string();
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(&body_batch)).await;
        assert_eq!(code, 200, "expected 200: {body}");
        let res2: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res2["deletedCount"], 1);
        assert_eq!(res2["skippedRunningCount"], 1);
        assert_eq!(res2["failedCount"], 0);
        assert!(agy_dir.join("conversations/s-live.db").exists());
        assert!(!agy_dir.join("conversations/s-del-2.db").exists());

        // 4. Empty list / traversal rejected with 400
        let (code, _) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(r#"{"items":[]}"#)).await;
        assert_eq!(code, 400);
        let (code, _) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(r#"{"items":[{"agent":"antigravity","sessionId":"../bad"}]}"#)).await;
        assert_eq!(code, 400);

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_restart_instance_and_host_default_resume_work() {
        use std::sync::{Arc, Mutex};

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&home).unwrap();

        let recorded_calls: Arc<Mutex<Vec<(String, serde_json::Value)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let t55_interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let calls_ref = recorded_calls.clone();
        let t55_flag_srv = t55_interrupted.clone();
        let sock_path = tmp.path().join("herdr-restart.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();

        let mock_server = tokio::spawn(async move {
            let mut next_addr = 70u32;
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let calls = calls_ref.clone();
                let t55_flag = t55_flag_srv.clone();
                let cwd_clone = mock_cwd.clone();
                next_addr += 1;
                let addr_str = format!("t{next_addr}");
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("").to_string();
                    let params = req["params"].clone();
                    calls.lock().unwrap().push((method.clone(), params.clone()));

                    let result = match method.as_str() {
                        "terminal.list" => json!({
                            "terminals": [
                                {
                                    "address": "t55",
                                    "name": "antigravity-r-ses1",
                                    "labels": {
                                        "agent_panel.managed": "true",
                                        "agent_panel.agent": "antigravity",
                                        "agent_panel.profile_id": "prof-old",
                                        "agent_panel.profile_name": "old@example.com",
                                        "agent_panel.session_id": "ses-live-1",
                                        "agent_panel.instance_dir": "/tmp/old-dir",
                                        "herdr.space": "ovis-space-proj"
                                    },
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "foreground": { "pid": 55555, "argv": ["agy", "--conversation", "ses-live-1"] }
                                }
                            ]
                        }),
                        "terminal.get" => {
                            let fg = if t55_flag.load(std::sync::atomic::Ordering::SeqCst) {
                                json!({ "pid": 55000, "argv": ["/bin/bash"] })
                            } else {
                                json!({ "pid": 55555, "argv": ["agy", "--conversation", "ses-live-1"] })
                            };
                            json!({
                                "address": "t55",
                                "name": "antigravity-r-ses1",
                                "pid": 55000,
                                "labels": {
                                    "agent_panel.managed": "true",
                                    "agent_panel.agent": "antigravity",
                                    "agent_panel.profile_id": "prof-old",
                                    "agent_panel.profile_name": "old@example.com",
                                    "agent_panel.session_id": "ses-live-1",
                                    "agent_panel.instance_dir": "/tmp/old-dir",
                                    "herdr.space": "ovis-space-proj"
                                },
                                "argv": ["/bin/bash"],
                                "cwd": cwd_clone,
                                "state": "live",
                                "status": { "state": "idle" },
                                "foreground": fg
                            })
                        }
                        "terminal.interrupt" => {
                            t55_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            json!({ "outcome": "stopped" })
                        }
                        "terminal.keys" | "terminal.send" => json!({ "ok": true }),
                        "terminal.label" => json!({
                            "address": "t55",
                            "name": "antigravity-r-ses1",
                            "labels": {
                                "agent_panel.agent": "antigravity",
                                "agent_panel.session_id": "ses-live-1",
                                "herdr.space": "ovis-space-proj"
                            },
                            "argv": ["/bin/bash"],
                            "cwd": cwd_clone,
                            "state": "live",
                            "status": { "state": "idle" }
                        }),
                        "terminal.run" => json!({
                            "address": addr_str,
                            "name": params["name"],
                            "labels": params["labels"],
                            "argv": params["argv"],
                            "cwd": params["cwd"],
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 0
                        }),
                        _ => json!({ "ok": true }),
                    };
                    let resp = json!({ "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg.clone(),
            db,
            crypto,
            herdr,
            oauth,
        };

        let app = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. Restart running shell terminal with host default auth (strips isolation env & labels)
        let restart_body = json!({ "sessionId": "ses-live-1", "fullAccess": true }).to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/t55/restart",
            None,
            Some(&restart_body),
        )
        .await;
        assert_eq!(code, 200, "expected 200 for restart: {body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["reusedShell"], true);
        assert_eq!(view["managedByPanel"], false);
        assert!(view["profileId"].is_null());
        assert_eq!(view["sessionId"], "ses-live-1");

        let calls = recorded_calls.lock().unwrap().clone();
        let send_call = calls
            .iter()
            .find(|(m, _)| m == "terminal.send")
            .expect("expected terminal.send on shell reuse");
        let sent_text = send_call.1["text"].as_str().unwrap();
        assert!(sent_text.starts_with(' '), "leading space avoids bash history");
        assert!(sent_text.contains("-u DBUS_SESSION_BUS_ADDRESS"));
        assert!(sent_text.contains("-u CLAUDE_CONFIG_DIR"));
        assert!(sent_text.contains(&format!("HOME='{}'", home.display())));
        assert!(sent_text.contains("'ses-live-1'"));

        let label_call = calls
            .iter()
            .find(|(m, _)| m == "terminal.label")
            .expect("expected terminal.label cleanup");
        assert_eq!(label_call.1["labels"]["agent_panel.instance_dir"], "");
        assert_eq!(label_call.1["labels"]["agent_panel.managed"], "");
        assert_eq!(label_call.1["labels"]["agent_panel.session_id"], "ses-live-1");

        // 2. Resume non-running historical session without profileId (host default auth, zero isolated dir, inherits herdr.space)
        let resume_body = json!({
            "agent": "antigravity",
            "sessionId": "ses-hist-2",
            "cwd": work_dir.display().to_string(),
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            None,
            Some(&resume_body),
        )
        .await;
        assert_eq!(code, 201, "expected 201 for host-default resume: {body}");
        let view2: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view2["managedByPanel"], false);
        assert_eq!(view2["sessionId"], "ses-hist-2");
        assert!(!cfg.instances_dir().join("antigravity-r-ses-hist").exists());

        let calls2 = recorded_calls.lock().unwrap().clone();
        let run_call = calls2
            .iter()
            .find(|(m, _)| m == "terminal.run")
            .expect("expected terminal.run for historical resume");
        assert_eq!(run_call.1["labels"]["herdr.space"], "ovis-space-proj");
        assert!(run_call.1["labels"]["agent_panel.instance_dir"].is_null());
        assert!(
            run_call.1["name"].is_null(),
            "host-default resume without explicit name should let herdr assign tXX address"
        );
        assert_eq!(run_call.1["argv"], json!(["/bin/bash"]));

        let resume_send = calls2
            .iter()
            .rev()
            .find(|(m, _)| m == "terminal.send")
            .expect("expected terminal.send for host-default resume");
        let run_cmd = resume_send.1["text"].as_str().unwrap();
        assert!(run_cmd.starts_with(' '));
        assert!(run_cmd.contains("'ses-hist-2'"));
        assert!(run_cmd.contains("-u DBUS_SESSION_BUS_ADDRESS"));

        mock_server.abort();
    }

    // Stage-026 S2 acceptance: the pure-config runtime-settings channel must
    // round-trip through `runtime_settings_json` and the agent config file
    // without ever decrypting/rewriting `encrypted_payload` or touching
    // `.credentials.json` / `.claude.json`.
    #[tokio::test]
    async fn runtime_settings_api_roundtrip_never_touches_payload_or_credentials() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude").join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"jwt-keep","refreshToken":"rt-keep"}}"#,
        )
        .unwrap();
        fs::write(home.join(".claude.json"), r#"{"oauthAccount":{"emailAddress":"keep@test"}}"#).unwrap();
        fs::write(
            home.join(".claude").join("settings.json"),
            r#"{"permissions":{"allow":["Read"]}}"#,
        )
        .unwrap();
        let stamp = |p: &std::path::Path| {
            let bytes = fs::read(p).unwrap_or_default();
            let mtime = fs::metadata(p).ok().and_then(|m| m.modified().ok());
            (bytes, mtime)
        };
        let creds_before = stamp(&home.join(".claude/.credentials.json"));
        let claude_json_before = stamp(&home.join(".claude.json"));
        let host_settings_before = stamp(&home.join(".claude/settings.json"));

        // Herdr socket is never dialed by the profile/runtime-settings routes.
        let sock_path = tmp.path().join("unused.sock");
        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("top-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        // D-021：ApiKey 卡激活/运行配置统一落盘唯一共享副本目录。
        let shared_api_settings = cfg
            .data_dir
            .join("claude-accounts")
            .join("account-api")
            .join("settings.json");
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        // Keep a handle for the encrypted-payload untouched assertions below.
        let db_assert = state.db.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // Create a third-party Claude API profile.
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"RT Relay","apiKey":"sk-ant-rt-0001","baseUrl":"https://relay.test","model":"glm-5.4"}"#),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        assert!(!body.contains("sk-ant-rt-0001"));

        // Activate it so the PUT path live-applies to the shared replica dir
        // `accounts/claude/account-api/settings.json` (D-021：宿主零触碰)。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate failed: {body}");
        let act: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            act["defaultDir"].as_str(),
            Some(shared_api_settings.parent().unwrap().to_str().unwrap()),
            "ApiKey 卡激活必须指向共享副本目录"
        );

        // Snapshot the encrypted payload for the untouched-payload assertion.
        let payload_before = {
            let row = db_assert.get_profile(&pid).unwrap().unwrap();
            row.encrypted_payload
        };

        // GET: capabilities + available models, no secrets anywhere.
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "get failed: {body}");
        assert!(!body.contains("sk-ant-rt-0001"));
        assert!(!body.contains("jwt-keep"));
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["capabilities"]["supported"], true);
        assert_eq!(got["capabilities"]["minCompactTokens"], 100_000);
        assert_eq!(
            got["capabilities"]["subagentThinkingLevels"][0],
            "low"
        );
        // API-key card: model options extracted from provider_options/model,
        // no OAuth list.
        let ids: Vec<&str> = got["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"glm-5.4"));

        // PUT valid settings: persisted + live-applied to settings.json.
        let put_body = r#"{"defaultModel":"claude-sonnet-4-5","defaultThinkingLevel":"max","subagentModel":"claude-haiku-4-5","subagentThinkingLevel":"low","autoCompactTriggerTokens":600000,"modelCompactOverrides":{"glm-5.4":200000}}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(put["runtimeSettings"]["defaultModel"], "claude-sonnet-4-5");
        assert_eq!(put["runtimeSettings"]["autoCompactTriggerTokens"], 600_000);
        assert_eq!(put["runtimeSettings"]["modelCompactOverrides"]["glm-5.4"], 200_000);

        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(&shared_api_settings).unwrap(),
        )
        .unwrap();
        // Third-party API card: model routed through env.ANTHROPIC_MODEL.
        assert_eq!(settings["env"]["ANTHROPIC_MODEL"], "claude-sonnet-4-5");
        // D3：默认思考不再写顶层 effortLevel；max 仅经 env 生效。
        assert!(settings.get("effortLevel").is_none());
        assert_eq!(settings["env"]["CLAUDE_CODE_EFFORT_LEVEL"], "max");
        assert_eq!(settings["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-haiku-4-5");
        assert_eq!(settings["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "low");
        assert_eq!(settings["autoCompactWindow"], 600_000);
        assert_eq!(settings["modelSettings"]["glm-5.4"]["autoCompactWindow"], 200_000);
        // D-021 AT1 红线：D-017 骨架 seed_once_from_host 一次性收编宿主
        // settings.json（用户偏好随副本继承，原「已存在键在合并后保留」语义
        // 在共享副本上原样成立）；宿主文件本身字节+mtime 零改动。
        assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "sk-ant-rt-0001");
        assert_eq!(settings["permissions"]["allow"][0], "Read");
        assert_eq!(
            host_settings_before,
            stamp(&home.join(".claude/settings.json")),
            "宿主 settings.json 必须字节与 mtime 零改动"
        );

        // AT2 red line: payload bytes and credential files are untouched.
        let row = db_assert.get_profile(&pid).unwrap().unwrap();
        assert_eq!(row.encrypted_payload, payload_before);
        assert_eq!(creds_before, stamp(&home.join(".claude/.credentials.json")));
        assert_eq!(claude_json_before, stamp(&home.join(".claude.json")));

        // GET after PUT reflects the persisted settings.
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "max");
        assert_eq!(got["runtimeSettings"]["subagentThinkingLevel"], "low");

        // Validation gate: Claude autoCompactWindow below 100000 is a 400 and
        // must not change the stored settings.
        let (code, _) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"autoCompactTriggerTokens":50000}"#),
        )
        .await;
        assert_eq!(code, 400);
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(got["runtimeSettings"].get("autoCompactTriggerTokens").is_none()
            || got["runtimeSettings"]["autoCompactTriggerTokens"] == 600_000);

        // Unsupported agent (muse has no runtime-settings surface) is rejected
        // with 400 on PUT. I-049 交付后 Kimi 已开放独立运行配置，负例换用
        // 仍不支持运行配置的 muse（预授权更新既有单测；原拟 devin 实测在
        // 建卡即 400 —— supports_api_preset 拒绝第三方 API 注入，负例永远
        // 到不了 runtime-settings 断言，故改用同为 unsupported 臂且可建
        // apiKey 卡的 muse）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"muse","name":"NoRT","apiKey":"sk-muse-nort-000"}"#),
        )
        .await;
        assert_eq!(code, 201, "muse create failed: {body}");
        let nort: serde_json::Value = serde_json::from_str(&body).unwrap();
        let nort_pid = nort["id"].as_str().unwrap().to_string();
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{nort_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["capabilities"]["supported"], false);
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{nort_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"muse-gpt"}"#),
        )
        .await;
        assert_eq!(code, 400, "muse PUT must be rejected: {body}");
    }

    // I-049：Kimi 独立「运行配置」闭环 —— GET 只读回显宿主 config.toml
    // 既有值；PUT 纯写 default_model + 逐模型 default_effort 落盘
    // config.toml；credentials/kimi-code.json 字节级零触碰；非法档位 400。
    #[tokio::test]
    async fn kimi_runtime_settings_roundtrip_writes_config_only_and_keeps_credentials() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = state.config.user_home.clone();

        // 预置真实 Kimi Code v2 布局：config.toml（含两张 [models] 表）+ OAuth 凭据。
        let kimi_dir = home.join(".kimi-code");
        fs::create_dir_all(kimi_dir.join("credentials")).unwrap();
        fs::write(
            kimi_dir.join("credentials/kimi-code.json"),
            r#"{"access_token":"kimi-049-access","refresh_token":"kimi-049-refresh"}"#,
        )
        .unwrap();
        fs::write(
            kimi_dir.join("config.toml"),
            "default_model = \"kimi-code/k3\"\n\n[models.\"kimi-code/k3\"]\nprovider = \"managed:kimi-code\"\nmodel = \"k3\"\ndisplay_name = \"K3\"\nsupport_efforts = [\"low\", \"high\", \"max\"]\ndefault_effort = \"high\"\n\n[models.\"kimi-code/fast\"]\nprovider = \"managed:kimi-code\"\nmodel = \"fast\"\ndisplay_name = \"Fast\"\n",
        )
        .unwrap();
        let creds_stamp = |dir: &std::path::Path| {
            let p = dir.join("credentials/kimi-code.json");
            let bytes = fs::read(&p).unwrap();
            let mtime = fs::metadata(&p).and_then(|m| m.modified()).unwrap();
            (bytes, mtime)
        };
        let creds_before = creds_stamp(&kimi_dir);
        let host_config_before = {
            let p = kimi_dir.join("config.toml");
            (fs::read(&p).unwrap(), fs::metadata(&p).unwrap().modified().unwrap())
        };

        // 建 Kimi API 卡并激活（Stage 165 C928：Kimi 不再用共享 account-api
        // 副本，激活/PUT 只落该卡自身独立副本目录（extraEnv 指针），宿主
        // live 目录零触碰）。
        let replica_dir = state
            .config
            .data_dir
            .join("accounts")
            .join("kimi")
            .join("account-c928");
        fs::create_dir_all(&replica_dir).unwrap();
        let create_body = serde_json::json!({
            "agent": "kimi",
            "name": "Kimi RT",
            "apiKey": "sk-kimi-rt-049",
            "extraEnv": { "PANEL_ACCOUNT_DIR": replica_dir.display().to_string() },
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&create_body),
        )
        .await;
        assert_eq!(code, 201, "kimi create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "kimi activate failed: {body}");

        // GET：capabilities.supported=true + 平台档位 + 只读回显唯一共享副本
        // 目录的 config.toml（D-021/C063：account-api/config.toml 由 D-017 骨架
        // seed_once_from_host 收编宿主旧配置、再由激活合并 [providers.agent_panel]
        // —— k3/high 旧值经副本原样回读，宿主目录全程零触碰）。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "kimi get failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["capabilities"]["supported"], true);
        assert_eq!(got["capabilities"]["supportsDefaultModel"], true);
        // 062 S4（I-099）：Kimi v2 真实语义 —— 误导性「逐模型 thinking」UI 关闭，
        // Subagent 副模型与思考等级开放。
        assert_eq!(got["capabilities"]["supportsPerModelThinking"], false);
        assert_eq!(got["capabilities"]["supportsSubagentModel"], true);
        assert_eq!(got["capabilities"]["supportsSubagentThinking"], true);
        assert_eq!(got["capabilities"]["thinkingLevels"].as_array().unwrap().len(), 3);
        assert_eq!(got["runtimeSettings"]["defaultModel"], "kimi-code/k3");
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert!(
            got["runtimeSettings"]
                .get("modelThinkingLevels")
                .is_none_or(|v| v.as_object().is_some_and(|m| m.is_empty())),
            "Kimi GET 应读时裁剪不支持的 modelThinkingLevels（089/C182）: {got}"
        );

        // PUT：defaultModel + defaultThinkingLevel + modelThinkingLevels 纯写落盘。
        let put_body = r#"{"defaultModel":"kimi-code/k3","defaultThinkingLevel":"max","modelThinkingLevels":{"kimi-code/fast":"low"}}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "kimi put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(put["runtimeSettings"]["defaultModel"], "kimi-code/k3");
        assert_eq!(put["runtimeSettings"]["defaultThinkingLevel"], "max");
        assert!(
            put["runtimeSettings"]
                .get("modelThinkingLevels")
                .is_none_or(|v| v.as_object().is_some_and(|m| m.is_empty())),
            "Kimi PUT 应存时清空不支持的 modelThinkingLevels（089/C182）: {put}"
        );

        // config.toml 落盘实证（Stage 165 C928：写入该卡自身独立副本目录，
        // 不再写共享 account-api）：default_model 写入、全局 [thinking]
        // effort=max 生效（既有红线：逐模型 default_effort 绝不新增表）。
        let doc = fs::read_to_string(replica_dir.join("config.toml"))
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert_eq!(doc["default_model"].as_str(), Some("kimi-code/k3"));
        let thinking = doc["thinking"].as_table().unwrap();
        assert_eq!(thinking["effort"].as_str(), Some("max"));
        assert_eq!(thinking["enabled"].as_bool(), Some(true));
        assert!(!state
            .config
            .data_dir
            .join("accounts")
            .join("kimi")
            .join("account-api")
            .join("config.toml")
            .exists());

        // AT2 红线：宿主 credentials/kimi-code.json 与 config.toml 字节级零触碰
        // （含 mtime；宿主旧 [models] 表原样保留）。
        assert_eq!(creds_stamp(&kimi_dir), creds_before);
        assert_eq!(
            host_config_before,
            {
                let p = kimi_dir.join("config.toml");
                (fs::read(&p).unwrap(), fs::metadata(&p).unwrap().modified().unwrap())
            },
            "宿主 ~/.kimi-code/config.toml 必须字节与 mtime 零改动"
        );

        // GET 回读已持久化的运行配置。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "kimi get-after-put failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "max");
        assert!(
            got["runtimeSettings"]
                .get("modelThinkingLevels")
                .is_none_or(|v| v.as_object().is_some_and(|m| m.is_empty())),
            "Kimi GET-after-PUT 应不保留不支持的 modelThinkingLevels（089/C183）: {got}"
        );

        // 校验门禁：非法档位（白名单 low/high/max 之外）400。
        let (code, _) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultThinkingLevel":"ultra"}"#),
        )
        .await;
        assert_eq!(code, 400, "非法档位必须 400");
    }

    // Stage 165 C928：Kimi ApiKey 卡无独立副本目录时 PUT 运行配置必须 409
    // 拒绝（文案含卡名/引擎/原因），宿主配置字节与 mtime 零触碰——绝不落到
    // 写宿主目录的旧分支。
    #[tokio::test]
    async fn kimi_runtime_settings_without_replica_dir_rejected_and_host_untouched() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = state.config.user_home.clone();
        let kimi_dir = home.join(".kimi-code");
        fs::create_dir_all(kimi_dir.join("credentials")).unwrap();
        fs::write(
            kimi_dir.join("credentials/kimi-code.json"),
            r#"{"access_token":"kimi-c928-access","refresh_token":"kimi-c928-refresh"}"#,
        )
        .unwrap();
        fs::write(
            kimi_dir.join("config.toml"),
            "default_model = \"kimi-code/host-legacy\"\n",
        )
        .unwrap();
        let host_before = (
            fs::read(kimi_dir.join("config.toml")).unwrap(),
            fs::metadata(kimi_dir.join("config.toml"))
                .unwrap()
                .modified()
                .unwrap(),
        );
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"kimi","name":"Kimi NoReplica","apiKey":"sk-kimi-c928"}"#),
        )
        .await;
        assert_eq!(code, 201, "kimi create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"kimi-code/k3"}"#),
        )
        .await;
        assert_eq!(code, 409, "无副本目录必须 409: {body}");
        assert!(body.contains("该卡没有独立副本目录"), "{body}");
        assert!(body.contains("Kimi NoReplica"), "{body}");
        let host_after = (
            fs::read(kimi_dir.join("config.toml")).unwrap(),
            fs::metadata(kimi_dir.join("config.toml"))
                .unwrap()
                .modified()
                .unwrap(),
        );
        assert_eq!(host_before, host_after, "宿主 config.toml 必须零触碰");
    }

    // Stage 165 C928：Grok ApiKey 卡无独立副本目录时 PUT 运行配置同样必须
    // 409 拒绝、宿主零触碰（与 Kimi 同口径）。
    #[tokio::test]
    async fn grok_runtime_settings_without_replica_dir_rejected_and_host_untouched() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = state.config.user_home.clone();
        let grok_dir = home.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(grok_dir.join("config.toml"), "default_model = \"grok/host-legacy\"\n").unwrap();
        fs::write(grok_dir.join("auth.json"), r#"{"api_key":"xai-c928"}"#).unwrap();
        let host_before = (
            fs::read(grok_dir.join("config.toml")).unwrap(),
            fs::metadata(grok_dir.join("config.toml"))
                .unwrap()
                .modified()
                .unwrap(),
        );
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"grok","name":"Grok NoReplica","apiKey":"sk-grok-c928"}"#),
        )
        .await;
        assert_eq!(code, 201, "grok create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{}"#),
        )
        .await;
        assert_eq!(code, 409, "无副本目录必须 409: {body}");
        assert!(body.contains("该卡没有独立副本目录"), "{body}");
        assert!(body.contains("Grok NoReplica"), "{body}");
        let host_after = (
            fs::read(grok_dir.join("config.toml")).unwrap(),
            fs::metadata(grok_dir.join("config.toml"))
                .unwrap()
                .modified()
                .unwrap(),
        );
        assert_eq!(host_before, host_after, "宿主 config.toml 必须零触碰");
    }

    // 062 S4（T215）：Kimi 零拷贝副号运行配置直写闭环（顶层 [thinking] /
    // [secondary_model]，未激活也直写绑定目录、宿主 config.toml 字节零变化、
    // 清空 subagentModel 整表移除、capabilities 新开关）+ Claude 零拷贝副号
    // 原生 statusLine rate_limits 读盘额度（剩余 75%/40%，零网络）。
    #[tokio::test]
    async fn api_stage062_kimi_zero_copy_runtime_and_claude_statusline_quota() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = state.config.user_home.clone();

        // ---- ① Kimi isolated 零拷贝副号：宿主 config.toml 先写不同内容作对照 ----
        let kimi_host_dir = home.join(".kimi-code");
        fs::create_dir_all(&kimi_host_dir).unwrap();
        let host_config_path = kimi_host_dir.join("config.toml");
        let host_config_before = "default_model = \"kimi-code/host-legacy\"\n";
        fs::write(&host_config_path, host_config_before).unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("top-secret"),
            Some(r#"{"agent":"kimi","name":"Kimi 062 副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create kimi zero-copy failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let kimi_pid = created["profile"]["id"].as_str().unwrap().to_string();
        let kimi_account_dir =
            std::path::PathBuf::from(created["accountDir"].as_str().unwrap());
        assert_eq!(created["isHostDefault"], false);

        // PUT（不激活，is_active_default == false）：default + [thinking] +
        // [secondary_model] 必须直写该卡绑定目录。
        let put_body = r#"{"defaultModel":"kimi-code/k3.1-pro","defaultThinkingLevel":"high","subagentModel":"kimi-code/kimi-for-coding","subagentThinkingLevel":"low"}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{kimi_pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "kimi put failed: {body}");

        // 副号 account_dir/config.toml 写入实证：[thinking] enabled/effort 与
        // [secondary_model] default_model/default_effort。
        let doc = fs::read_to_string(kimi_account_dir.join("config.toml"))
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert_eq!(
            doc.get("thinking")
                .and_then(|t| t.get("enabled"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            doc.get("thinking")
                .and_then(|t| t.get("effort"))
                .and_then(|v| v.as_str()),
            Some("high")
        );
        let secondary = doc.get("secondary_model").and_then(|v| v.as_table()).unwrap();
        assert_eq!(
            secondary.get("default_model").and_then(|v| v.as_str()),
            Some("kimi-code/kimi-for-coding")
        );
        assert_eq!(
            secondary.get("default_effort").and_then(|v| v.as_str()),
            Some("low")
        );

        // 宿主 config.toml 字节零变化（绝不写错到宿主）。
        assert_eq!(
            fs::read_to_string(&host_config_path).unwrap(),
            host_config_before,
            "宿主 ~/.kimi-code/config.toml 必须字节零变化"
        );

        // GET 回显字段完全一致 + capabilities 新开关。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{kimi_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "kimi get failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultModel"], "kimi-code/k3.1-pro");
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert_eq!(
            got["runtimeSettings"]["subagentModel"],
            "kimi-code/kimi-for-coding"
        );
        assert_eq!(got["runtimeSettings"]["subagentThinkingLevel"], "low");
        assert_eq!(got["capabilities"]["supportsSubagentModel"], true);
        assert_eq!(got["capabilities"]["supportsSubagentThinking"], true);
        assert_eq!(got["capabilities"]["supportsPerModelThinking"], false);

        // 再 PUT 清空 subagentModel → [secondary_model] 整表消失，宿主仍零变化。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{kimi_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"kimi-code/k3.1-pro","defaultThinkingLevel":"high","subagentModel":""}"#),
        )
        .await;
        assert_eq!(code, 200, "kimi clear put failed: {body}");
        let doc2 = fs::read_to_string(kimi_account_dir.join("config.toml"))
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert!(
            doc2.get("secondary_model").is_none(),
            "[secondary_model] 必须整表移除: {doc2}"
        );
        assert_eq!(
            doc2.get("thinking")
                .and_then(|t| t.get("effort"))
                .and_then(|v| v.as_str()),
            Some("high"),
            "清空副模型不得连带清掉 [thinking].effort"
        );
        assert_eq!(
            fs::read_to_string(&host_config_path).unwrap(),
            host_config_before,
            "清空后宿主 config.toml 仍须字节零变化"
        );

        // ---- ② Claude isolated 零拷贝副号：原生 statusLine rate_limits 读盘额度 ----
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"Claude 062 副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create claude zero-copy failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_pid = created["profile"]["id"].as_str().unwrap().to_string();
        let claude_account_dir =
            std::path::PathBuf::from(created["accountDir"].as_str().unwrap());
        fs::write(
            claude_account_dir.join("codinghub-rate-limits.json"),
            json!({
                "rate_limits": {
                    "five_hour": {"used_percentage": 25.0, "resets_at": chrono::Utc::now().timestamp() + 3600},
                    "seven_day": {"used_percentage": 60.0}
                }
            })
            .to_string(),
        )
        .unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_pid}/quota"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "claude quota failed: {body}");
        let quota: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(quota["quota"]["supported"], true, "{quota}");
        let wins = quota["quota"]["windows"].as_array().unwrap();
        assert_eq!(wins.len(), 2, "windows: {wins:?}");
        assert_eq!(wins[0]["id"], "five_hour");
        assert_eq!(wins[0]["remainingPercent"], 75);
        assert_eq!(wins[1]["id"], "seven_day");
        assert_eq!(wins[1]["remainingPercent"], 40);
    }

    // Helper shared by the 027 S2 integration tests: stand up the API app in a
    // throwaway home/data dir with a herdr socket that is never dialed by
    // profile-only routes. Returns (addr, state) — keep the state handle for
    // direct Db/crypto assertions.
    async fn s2_test_app(tmp: &tempfile::TempDir) -> (std::net::SocketAddr, AppState) {
        spawn_test_app(
            tmp.path().join("home"),
            tmp.path().join("data"),
            tmp.path().join("unused.sock"),
        )
        .await
    }

    // 033 返工：真实生产嵌套布局 —— data_dir = `<user_home>/.agent-panel`，
    // 副号账号目录天然位于 user_home 内部（防回归：上轮集成测试把 data_dir 与
    // user_home 建成平级临时目录，漏掉了嵌套守卫路径）。
    async fn agy_nested_test_app(tmp: &tempfile::TempDir) -> (std::net::SocketAddr, AppState) {
        let home = tmp.path().join("home");
        let data = home.join(".agent-panel");
        spawn_test_app(home, data, tmp.path().join("unused.sock")).await
    }

    async fn spawn_test_app(
        home: std::path::PathBuf,
        data: std::path::PathBuf,
        herdr_sock: std::path::PathBuf,
    ) -> (std::net::SocketAddr, AppState) {
        fs::create_dir_all(&home).unwrap();
        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("top-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, herdr_sock);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router_state = state.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(router_state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        (addr, state)
    }

    fn s2_legacy_row(
        id: &str,
        agent: AgentKind,
        auth_kind: AuthKind,
        payload: &SecretPayload,
        crypto: &CryptoService,
    ) -> ProfileRow {
        let now = "2025-01-01T00:00:00+00:00".to_string();
        ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent,
                name: format!("legacy-{id}"),
                auth_kind,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now,
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: crypto.encrypt_json(payload).unwrap().into_bytes(),
        }
    }

    // ---- I-029 / I-047 rotate capabilities 集成测试（S1 → S4 契约）----

    // ① 双过滤门禁 + 零密钥 + 启动快照：仅活跃默认卡出现在
    // GET /api/v1/system/rotate-capabilities；响应与 <data_dir>/rotate-
    // capabilities.json 快照都绝不包含卡片 API Key；持久化 cached_models
    // 反映在 models 列表。
    // ---- I-064：pi-attach / pi-detach 多厂商共存集成测试 ----

    /// HTTP 集成：非 Pi 卡 400；attach 写盘 + 零写 models.json；多厂商共存
    /// 两卡同时 live；同 provider 接管清旧卡 active 标志；detach 只删本卡
    /// 生效密钥（未生效卡 detach 绝不误删同 provider 另一张生效卡的密钥）。
    #[tokio::test]
    async fn pi_attach_detach_multi_provider_coexist_and_same_provider_mutex() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");

        let mk_body = |name: &str, pid: &str, key: &str| {
            json!({
                "agent": "pi",
                "name": name,
                "apiKey": key,
                "baseUrl": "https://open.bigmodel.cn/api/coding/paas/v4",
                "providerOptions": {
                    "piProviderId": pid,
                    "piNativeBuiltin": "true",
                    "piExclusiveProvider": "false"
                }
            })
            .to_string()
        };
        let create = |body: String| async move {
            let (code, body) = http_req(
                addr,
                "POST",
                "/api/v1/profiles",
                Some("top-secret"),
                Some(&body),
            )
            .await;
            assert_eq!(code, 201, "create failed: {body}");
            let val: serde_json::Value = serde_json::from_str(&body).unwrap();
            val["id"].as_str().unwrap().to_string()
        };
        let attach = |id: String| async move {
            let (code, body) = http_req(
                addr,
                "POST",
                &format!("/api/v1/profiles/{id}/pi-attach"),
                Some("top-secret"),
                None,
            )
            .await;
            (code, body)
        };
        let detach = |id: String| async move {
            let (code, body) = http_req(
                addr,
                "POST",
                &format!("/api/v1/profiles/{id}/pi-detach"),
                Some("top-secret"),
                None,
            )
            .await;
            (code, body)
        };
        let list = || async {
            let (code, body) = http_req(
                addr,
                "GET",
                "/api/v1/profiles?agent=pi",
                Some("top-secret"),
                None,
            )
            .await;
            assert_eq!(code, 200);
            let val: serde_json::Value = serde_json::from_str(&body).unwrap();
            val
        };

        // ① 非 Pi 卡（claude）attach → 400。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"Claude Not Pi","apiKey":"sk-claude-1"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let claude: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_id = claude["id"].as_str().unwrap().to_string();
        let (code, _) = attach(claude_id.clone()).await;
        assert_eq!(code, 400, "非 Pi 卡 attach 必须 400");

        // ② 卡 A（zai-coding-cn）attach：写 auth.json 生效；stage-049 红线 ——
        //    共存通道绝不创建/修改 settings.json（默认模型改由全局运行配置
        //    通道承载）；原生内置默认端点 → models.json 零写入（文件保持不存在）。
        let id_a = create(mk_body("Zai A", "zai-coding-cn", "sk-zai-a-0001")).await;
        let (code, body) = attach(id_a.clone()).await;
        assert_eq!(code, 200, "attach A failed: {body}");
        let attached: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(attached["attached"], true);
        assert!(attached["backupId"].is_string());
        assert_eq!(attached["profile"]["piProviderId"], "zai-coding-cn");
        assert_eq!(attached["profile"]["piLiveEnabled"], true);
        let auth: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["zai-coding-cn"]["key"], "sk-zai-a-0001");
        assert!(
            !agent_dir.join("settings.json").exists(),
            "stage-049 共存通道绝不创建 settings.json"
        );
        assert!(!agent_dir.join("models.json").exists(), "零写 models.json");

        // ③ 卡 B（kimi-coding，显式 piProviderId）attach → 多厂商共存：A、B
        //    同时 piLiveEnabled=true；settings.json 仍不被创建/修改
        //    （stage-049：「不覆盖既有默认」的红线以「文件保持不存在」表达）。
        let kimi_body = json!({
            "agent": "pi",
            "name": "Kimi B",
            "apiKey": "sk-kimi-b-0002",
            "providerOptions": {
                "piProviderId": "kimi-coding",
                "piNativeBuiltin": "true",
                "piExclusiveProvider": "false"
            }
        })
        .to_string();
        let id_b = create(kimi_body).await;
        let (code, body) = attach(id_b.clone()).await;
        assert_eq!(code, 200, "attach B failed: {body}");
        let profiles = list().await;
        let live_ids: Vec<&str> = profiles
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["piLiveEnabled"] == serde_json::Value::Bool(true))
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            live_ids.len(),
            2,
            "两家不同 provider 可同时 live: {profiles}"
        );
        assert!(
            !agent_dir.join("settings.json").exists(),
            "多厂商共存后 settings.json 仍不被创建/修改"
        );
        let auth2: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth2["kimi-coding"]["key"], "sk-kimi-b-0002");

        // ④ 同 provider 接管：设 A 为默认卡；卡 C（zai-coding-cn 新密钥）
        //    attach 后 A 自动失活（piLiveEnabled=false 且 is_active_default
        //    被清除），C 唯一生效。
        state
            .db
            .set_active_default(
                crate::models::AgentKind::Pi,
                &id_a,
                "2026-01-01T00:00:00+00:00",
            )
            .unwrap();
        let id_c = create(mk_body("Zai C", "zai-coding-cn", "sk-zai-c-0003")).await;
        let (code, body) = attach(id_c.clone()).await;
        assert_eq!(code, 200, "attach C failed: {body}");
        let profiles = list().await;
        let by_id = |v: &serde_json::Value, id: &str| {
            v.as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == serde_json::Value::String(id.into()))
                .cloned()
                .unwrap()
        };
        let a_card = by_id(&profiles, &id_a);
        let c_card = by_id(&profiles, &id_c);
        assert_eq!(a_card["piLiveEnabled"], false, "同 provider 旧卡必须失活");
        assert_eq!(a_card["isActiveDefault"], false, "旧卡使用中标志被接管清除");
        assert_eq!(c_card["piLiveEnabled"], true);
        let auth3: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth3["zai-coding-cn"]["key"], "sk-zai-c-0003");

        // ⑤ detach 未生效卡 A：绝不误删同 provider 生效密钥（C 的 key 保留）。
        let (code, body) = detach(id_a.clone()).await;
        assert_eq!(code, 200, "detach A failed: {body}");
        let detached: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detached["detached"], true);
        assert!(detached["backupId"].is_null(), "未删盘则无备份 id");
        let auth4: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(
            auth4["zai-coding-cn"]["key"], "sk-zai-c-0003",
            "生效密钥不被误删"
        );
        assert!(auth4.get("kimi-coding").is_some());

        // ⑥ detach 生效卡 C：zai 键从盘上移除，kimi（他厂）原样保留。
        let (code, body) = detach(id_c.clone()).await;
        assert_eq!(code, 200, "detach C failed: {body}");
        let auth5: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert!(auth5.get("zai-coding-cn").is_none(), "生效密钥已删除");
        assert_eq!(auth5["kimi-coding"]["key"], "sk-kimi-b-0002");
        let profiles = list().await;
        let c_card = by_id(&profiles, &id_c);
        assert_eq!(c_card["piLiveEnabled"], false);

        // ⑦ 已 detach 的卡再 detach：幂等 200，盘上文件不动。
        let before = fs::read(agent_dir.join("auth.json")).unwrap();
        let (code, _) = detach(id_c.clone()).await;
        assert_eq!(code, 200);
        let after = fs::read(agent_dir.join("auth.json")).unwrap();
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn rotate_capabilities_endpoint_gates_zero_secret_and_snapshot() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();

        // claude 活跃默认卡（带假密钥）；kimi 只建卡不激活。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"Rotate Claude","apiKey":"sk-rotate-secret-999","model":"claude-sonnet-4-5"}"#),
        )
        .await;
        assert_eq!(code, 201, "claude create failed: {body}");
        let claude: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_pid = claude["id"].as_str().unwrap().to_string();
        // 激活 claude（cfg(test) 下跳过安装门禁；备份/写盘都落在临时 home）。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "claude activate failed: {body}");
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"kimi","name":"Rotate Kimi","apiKey":"sk-kimi-rotate-001"}"#),
        )
        .await;
        assert_eq!(code, 201, "kimi create failed: {body}");

        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "rotate-capabilities failed: {body}");
        assert!(!body.contains("sk-rotate-secret-999"), "零密钥红线");
        assert!(!body.contains("sk-kimi-rotate-001"));
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(caps.get("updatedAt").and_then(|v| v.as_str()).is_some());
        let agents = caps["agents"].as_array().unwrap();
        // 仅激活过的 claude 出现；kimi（未激活）与其余平台（无卡）全部缺席。
        let agent_ids: Vec<&str> = agents
            .iter()
            .map(|a| a["agent"].as_str().unwrap())
            .collect();
        assert_eq!(agent_ids, vec!["claude"]);
        assert_eq!(agents[0]["profileId"], claude_pid);
        assert_eq!(agents[0]["supportsEffortCli"], true);
        assert!(agents[0]["models"].is_array());

        // 激活 kimi（非正席 D-141）：账号卡激活成功，但绝不进入 rotate-capabilities；
        // 再激活正席 codex -> claude + codex 均出现且零密钥。
        let kimi_cards = state
            .db
            .list_profiles(Some(crate::models::AgentKind::Kimi))
            .unwrap();
        let kimi_pid = kimi_cards[0].id.clone();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{kimi_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "kimi activate failed: {body}");
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"codex","name":"Rotate Codex","apiKey":"sk-codex-rotate-001"}"#),
        )
        .await;
        assert_eq!(code, 201, "codex create failed: {body}");
        let codex_pid = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{codex_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "codex activate failed: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert!(!body.contains("sk-codex-rotate-001"));
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        let agent_ids: Vec<&str> = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["agent"].as_str().unwrap())
            .collect();
        assert!(agent_ids.contains(&"claude"));
        assert!(agent_ids.contains(&"codex"));
        assert!(!agent_ids.contains(&"kimi"));
        let codex = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "codex")
            .unwrap();
        assert_eq!(codex["engine"], "codex");
        assert_eq!(codex["supportsEffortCli"], true);

        // 持久化 cached_models -> 端点 models 反映；启动时 build_router 已
        // 写过快照文件，此处验证文件存在且零密钥、内容与端点同构。
        db_assert
            .set_profile_cached_models(
                &claude_pid,
                Some(&[crate::models::RuntimeModelOption {
                    id: "claude-cached-7".into(),
                    name: Some("Cached 7".into()),
                    context_window: None,
                    reasoning_levels: Some(vec!["low".into()]),
                }]),
            )
            .unwrap();
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "claude")
            .unwrap();
        assert_eq!(claude["models"][0]["id"], "claude-cached-7");
        assert_eq!(claude["models"][0]["label"], "Cached 7");

        let snapshot_path = state.config.data_dir.join("rotate-capabilities.json");
        let snapshot_text = fs::read_to_string(&snapshot_path).unwrap();
        assert!(!snapshot_text.contains("sk-rotate-secret-999"));
        assert!(!snapshot_text.contains("sk-kimi-rotate-001"));
        assert!(!snapshot_text.contains("sk-codex-rotate-001"));
        let snapshot: serde_json::Value = serde_json::from_str(&snapshot_text).unwrap();
        assert!(snapshot.get("updatedAt").and_then(|v| v.as_str()).is_some());
        assert!(snapshot["agents"].as_array().unwrap().len() >= 2);
    }

    // I-056 / V1-001 回归（R2 复验门）：走真实 import-oauth 默认命名分支。
    // C048 裁决 A（063 S1）：gemini 不在 `ROTATE_PLATFORMS` 能力清单平台表，
    // 改用唯一同时满足「非 D-017 + 仍支持 import-oauth + 位于 ROTATE_PLATFORMS」
    // 的 pi 等价承接：合成 auth.json 顶层 `email: user@example.com`（hint 直接
    // 提取自顶层 email 字段）+ 假 token，不传 name → name=`pi (user@example.com)`）
    // → activate → GET rotate-capabilities 的 pi 条目 profileName 脱敏 →
    // 读 <data_dir>/rotate-capabilities.json：HTTP 响应与快照均不含 `@` /
    // user@example.com / fake-token，Unix 下快照权限为 0600。
    #[tokio::test]
    async fn rotate_capabilities_default_oauth_import_strips_email_and_writes_0600_snapshot() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;

        // 1. 真实 import-oauth：pi 合成 auth.json（顶层 email=user@example.com
        //    + 假 token），不传 name —— 强制走 OAuth 默认命名分支（email hint
        //    → `{agent} ({email})`）。
        let raw_json =
            r#"{"email":"user@example.com","access_token":"fake-token","refresh_token":"fake-refresh"}"#;
        let import_body = json!({
            "agent": "pi",
            "rawJson": raw_json,
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/import-oauth",
            Some("top-secret"),
            Some(&import_body),
        )
        .await;
        assert_eq!(code, 201, "import-oauth failed: {body}");
        let imported: serde_json::Value = serde_json::from_str(&body).unwrap();
        // 默认命名分支确实触发（R1 复现的泄露源名称）。
        assert_eq!(imported["name"], "pi (user@example.com)");
        let pid = imported["id"].as_str().unwrap().to_string();

        // 2. 激活（cfg(test) 跳过安装门禁；activate 内部刷新快照落盘）。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate failed: {body}");

        // 3. GET rotate-capabilities：响应零邮箱/零 token。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "rotate-capabilities failed: {body}");
        assert!(!body.contains('@'), "API 响应零邮箱红线（含任何 @）");
        assert!(!body.contains("user@example.com"));
        assert!(!body.contains("fake-token"), "API 响应零 token 红线");
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pi = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "pi")
            .expect("pi 活跃默认卡必须出现在能力清单里");
        assert_eq!(pi["engine"], "pi");
        let profile_name = pi["profileName"].as_str().unwrap();
        assert!(!profile_name.is_empty(), "profileName 非空");
        assert!(!profile_name.contains('@'), "profileName 已脱敏");

        // 4. 快照文件：同样零邮箱/零 token，且 Unix 权限 0600。
        let snapshot_path = state.config.data_dir.join("rotate-capabilities.json");
        let snapshot_text = fs::read_to_string(&snapshot_path).unwrap();
        assert!(!snapshot_text.contains('@'), "快照零邮箱红线（含任何 @）");
        assert!(!snapshot_text.contains("user@example.com"));
        assert!(!snapshot_text.contains("fake-token"), "快照零 token 红线");
        let snapshot: serde_json::Value = serde_json::from_str(&snapshot_text).unwrap();
        let pi_snap = snapshot["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "pi")
            .expect("快照含 pi 卡");
        assert!(!pi_snap["profileName"].as_str().unwrap().is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&snapshot_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "快照权限必须 0600（实际 {mode:o}）");
        }
    }

    // ② 模型刷新持久化链路：POST refresh-models 拿到非空模型列表 → 写入
    // cached_models_json → GET rotate-capabilities 反映 → 快照文件同步更新。
    // 探测打回环 mock，零真实网络。
    #[tokio::test]
    async fn refresh_models_persists_cached_models_and_updates_snapshot() {
        let mock = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut s, _)) = mock.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                assert!(req.contains("GET /v1/models"), "probe: {req}");
                let body = json!({
                    "object": "list",
                    "data": [{"id": "claude-loop-1"}, {"id": "claude-loop-2"}]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();

        let create_body = json!({
            "agent": "claude",
            "name": "Refresh Claude",
            "apiKey": "tk-refresh-secret-777",
            "baseUrl": format!("http://{mock_addr}"),
        });
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&create_body.to_string()),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/runtime-settings/refresh-models"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "refresh-models failed: {body}");
        let refreshed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(refreshed["source"], "upstream");
        let ids: Vec<&str> = refreshed["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"claude-loop-1"));

        // 非空列表已持久化到 cached_models_json。
        let cached = db_assert.get_profile_cached_models(&pid).unwrap().unwrap();
        assert!(cached.iter().any(|m| m.id == "claude-loop-1"));

        // 激活 + 端点反映缓存模型；快照文件同步出现新模型。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate failed: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "claude")
            .unwrap();
        let cap_ids: Vec<&str> = claude["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(cap_ids.contains(&"claude-loop-1"));

        let snapshot_text =
            fs::read_to_string(state.config.data_dir.join("rotate-capabilities.json")).unwrap();
        assert!(snapshot_text.contains("claude-loop-1"));
        assert!(!snapshot_text.contains("tk-refresh-secret-777"));
    }

    // 027 S2 ①：Codex API 卡单源双向同步——创建即提取、GET 自动带出、
    // PUT /runtime-settings 同步 profiles.model 且 payload 字节不动、
    // GET /profiles/{id} 视图投影一致、PUT /profiles/{id} 改回新值且
    // autoCompactTriggerTokens 不被冲掉。
    #[tokio::test]
    async fn codex_api_card_bidirectional_sync_across_profiles_and_runtime_settings() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();

        let create_body = json!({
            "agent": "codex",
            "name": "Codex Sync",
            "apiKey": "sk-codex-sync-0001",
            "baseUrl": "https://relay.test/v1",
            "model": "gpt-5.1-codex",
            "providerOptions": {
                "codexReasoningEffort": "high",
                "codexModelConfigs": "[{\"id\":\"gpt-5.1-codex\",\"contextWindow\":400000,\"defaultReasoningLevel\":\"xhigh\"},{\"id\":\"gpt-5.1\",\"defaultReasoningLevel\":\"medium\"}]",
                "codexSubagentModel": "gpt-5.1-codex-mini",
                "codexSubagentReasoningEffort": "low"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&create_body),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        assert!(!body.contains("sk-codex-sync-0001"));
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        // 创建即提取：响应已带完整 runtimeSettings。
        assert_eq!(created["runtimeSettings"]["defaultModel"], "gpt-5.1-codex");
        assert_eq!(created["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert_eq!(created["runtimeSettings"]["subagentModel"], "gpt-5.1-codex-mini");
        assert_eq!(created["runtimeSettings"]["subagentThinkingLevel"], "low");
        assert_eq!(
            created["runtimeSettings"]["modelThinkingLevels"]["gpt-5.1-codex"],
            "xhigh"
        );
        assert_eq!(
            created["runtimeSettings"]["modelThinkingLevels"]["gpt-5.1"],
            "medium"
        );

        // GET /profiles 列表自动带出同一份字段。
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200, "list failed: {body}");
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let listed = list
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pid.as_str())
            .expect("created profile listed");
        assert_eq!(listed["runtimeSettings"]["defaultModel"], "gpt-5.1-codex");
        assert_eq!(listed["runtimeSettings"]["modelThinkingLevels"]["gpt-5.1"], "medium");

        // GET /profiles/{id}/runtime-settings 同样带出。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "get runtime settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert_eq!(
            got["runtimeSettings"]["modelThinkingLevels"]["gpt-5.1-codex"],
            "xhigh"
        );
        assert_eq!(got["runtimeSettings"]["subagentThinkingLevel"], "low");

        let payload_before = db_assert
            .get_profile(&pid)
            .unwrap()
            .unwrap()
            .encrypted_payload;

        // PUT /runtime-settings（C175 / D3 互斥清理）：拆为两步——
        // ① 先设全局 defaultThinkingLevel="medium" + 卡内列表 subagentModel="gpt-5.1" + Compact；
        // ② 再清全局只设 modelThinkingLevels（与全局互斥），覆盖全部 Codex 管辖字段双向同步。
        let put_body = r#"{"defaultModel":"gpt-5.1","defaultThinkingLevel":"medium","subagentModel":"gpt-5.1","subagentThinkingLevel":"medium","autoCompactTriggerTokens":150000}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "put runtime settings failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        // 单源：ApiKey 卡的 profiles.model 列随 defaultModel 同步。
        assert_eq!(put["model"], "gpt-5.1");
        assert_eq!(put["runtimeSettings"]["defaultModel"], "gpt-5.1");
        assert_eq!(put["runtimeSettings"]["autoCompactTriggerTokens"], 150_000);

        // AT2 红线：encrypted_payload 字节未变。
        let row = db_assert.get_profile(&pid).unwrap().unwrap();
        assert_eq!(row.encrypted_payload, payload_before);
        assert_eq!(row.summary.model.as_deref(), Some("gpt-5.1"));

        // GET /profiles/{id}：视图投影与新设置完全一致。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "get detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "gpt-5.1");
        assert_eq!(detail["providerOptions"]["codexReasoningEffort"], "medium");
        assert_eq!(detail["providerOptions"]["codexSubagentModel"], "gpt-5.1");
        assert_eq!(
            detail["providerOptions"]["codexSubagentReasoningEffort"],
            "medium"
        );

        // Step ②：清全局思考档位、只设逐模型 modelThinkingLevels（D3 互斥同步）。
        let put_per_model_body = r#"{"defaultModel":"gpt-5.1","modelThinkingLevels":{"gpt-5.1-codex":"high","gpt-5.1":"low"},"subagentModel":"gpt-5.1","subagentThinkingLevel":"medium","autoCompactTriggerTokens":150000}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_per_model_body),
        )
        .await;
        assert_eq!(code, 200, "put per-model runtime settings failed: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "get detail (per-model) failed: {body}");
        let detail_per_model: serde_json::Value = serde_json::from_str(&body).unwrap();
        let configs: serde_json::Value = serde_json::from_str(
            detail_per_model["providerOptions"]["codexModelConfigs"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(configs[0]["id"], "gpt-5.1-codex");
        assert_eq!(configs[0]["defaultReasoningLevel"], "high");
        assert_eq!(configs[1]["defaultReasoningLevel"], "low");

        // PUT /profiles/{id}：表单改回新值只落 payload 与列（I-300「只认
        // 7320」新口径），绝不触碰 runtimeSettings——保留上面
        // PUT /runtime-settings ② 的值，且先前设置的
        // autoCompactTriggerTokens 未被冲掉。
        let update_body = json!({
            "model": "gpt-5-codex",
            "providerOptions": {
                "codexReasoningEffort": "low",
                "codexModelConfigs": "[{\"id\":\"gpt-5.1-codex\",\"contextWindow\":400000,\"defaultReasoningLevel\":\"medium\"}]",
                "codexSubagentModel": "gpt-5.1-codex-mini",
                "codexSubagentReasoningEffort": "high"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(&update_body),
        )
        .await;
        assert_eq!(code, 200, "put profile failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        // 新口径：PUT /profiles 不触碰 runtimeSettings，仍保留 ② 的值
        // （defaultModel=gpt-5.1、全局思考档已按 D3 互斥清除、逐模型档位
        // 与 subagent 设置原样、autoCompactTriggerTokens 未被冲掉）。
        assert_eq!(updated["model"], "gpt-5-codex");
        assert_eq!(updated["runtimeSettings"]["defaultModel"], "gpt-5.1");
        assert!(updated["runtimeSettings"]["defaultThinkingLevel"].is_null());
        assert_eq!(
            updated["runtimeSettings"]["modelThinkingLevels"]["gpt-5.1-codex"],
            "high"
        );
        assert_eq!(
            updated["runtimeSettings"]["modelThinkingLevels"]["gpt-5.1"],
            "low"
        );
        assert_eq!(updated["runtimeSettings"]["subagentModel"], "gpt-5.1");
        assert_eq!(updated["runtimeSettings"]["subagentThinkingLevel"], "medium");
        assert_eq!(updated["runtimeSettings"]["autoCompactTriggerTokens"], 150_000);

        // PUT /profiles 属鉴权通道写入：payload 合法重加密（此处不断言字节不变），
        // model 列随表单更新到新值，但 runtimeSettings 必须保持 ② 的值不动。
        let row = db_assert.get_profile(&pid).unwrap().unwrap();
        assert_eq!(row.summary.model.as_deref(), Some("gpt-5-codex"));
        assert_eq!(
            row.summary.runtime_settings.as_ref().unwrap().default_model.as_deref(),
            Some("gpt-5.1")
        );
    }

    // 027 S2 ②：老 API 卡惰性迁移——手工插入 runtime_settings_json = NULL 的
    // ApiKey 卡与 OAuth 卡；GET /profiles 时 ApiKey 卡自动带出非空 runtimeSettings
    // （一次性回填落盘），OAuth 卡保持 None；GET /profiles/{id} 视图投影且密文不动。
    #[tokio::test]
    async fn legacy_cards_lazy_seed_runtime_settings_only_for_api_key_auth() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;

        let api_payload = SecretPayload {
            api_key: Some("sk-legacy-api-0001".into()),
            base_url: Some("https://relay.test/v1".into()),
            model: Some("gpt-5.1-codex".into()),
            provider_options: HashMap::from([
                ("codexReasoningEffort".to_string(), "high".to_string()),
                (
                    "codexSubagentModel".to_string(),
                    "gpt-5.1-codex-mini".to_string(),
                ),
            ]),
            ..Default::default()
        };
        let oauth_payload = SecretPayload {
            files: HashMap::from([(
                "auth.json".to_string(),
                r#"{"accessToken":"jwt-legacy"}"#.to_string(),
            )]),
            ..Default::default()
        };
        state
            .db
            .insert_profile(&s2_legacy_row(
                "legacy-api",
                AgentKind::Codex,
                AuthKind::ApiKey,
                &api_payload,
                &state.crypto,
            ))
            .unwrap();
        state
            .db
            .insert_profile(&s2_legacy_row(
                "legacy-oauth",
                AgentKind::Codex,
                AuthKind::OAuth,
                &oauth_payload,
                &state.crypto,
            ))
            .unwrap();
        // 直接落库的行 runtime_settings_json 为 NULL。
        assert!(state
            .db
            .get_profile("legacy-api")
            .unwrap()
            .unwrap()
            .summary
            .runtime_settings
            .is_none());

        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200, "list failed: {body}");
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let find = |list: &serde_json::Value, id: &str| {
            list.as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == id)
                .expect("row listed")
                .clone()
        };
        let api_card = find(&list, "legacy-api");
        assert_eq!(api_card["runtimeSettings"]["defaultModel"], "gpt-5.1-codex");
        assert_eq!(api_card["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert_eq!(api_card["runtimeSettings"]["subagentModel"], "gpt-5.1-codex-mini");
        let oauth_card = find(&list, "legacy-oauth");
        assert!(oauth_card.get("runtimeSettings").is_none());

        // 回填已落盘：再次列表查询依旧带出（且不再触发解密路径）。
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(find(&list, "legacy-api")["runtimeSettings"]["defaultModel"], "gpt-5.1-codex");
        assert!(find(&list, "legacy-oauth").get("runtimeSettings").is_none());

        // 详情视图投影：summary.model / providerOptions 同步，密文字节不动。
        let payload_before = state
            .db
            .get_profile("legacy-api")
            .unwrap()
            .unwrap()
            .encrypted_payload;
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/profiles/legacy-api",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "gpt-5.1-codex");
        assert_eq!(detail["providerOptions"]["codexReasoningEffort"], "high");
        assert_eq!(
            detail["providerOptions"]["codexSubagentModel"],
            "gpt-5.1-codex-mini"
        );
        assert_eq!(
            state
                .db
                .get_profile("legacy-api")
                .unwrap()
                .unwrap()
                .encrypted_payload,
            payload_before
        );
    }

    // 027 S2 ③：Codex 官方卡 refresh-models——临时 home/.codex/models_cache.json
    // 解析出准确 id/name/contextWindow/reasoningLevels；文件缺失时回落官方内置列表。
    #[tokio::test]
    async fn codex_official_card_refresh_models_reads_models_cache() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/models_cache.json"),
            r#"{"models":[
                {"slug":"gpt-5.1-codex-max","display_name":"GPT-5.1 Codex Max","context_window":400000,"supported_reasoning_levels":["low","medium","high","xhigh"]},
                {"id":"gpt-5.1","display_name":"GPT-5.1","supported_reasoning_levels":[{"effort":"medium","description":"balanced"}]}
            ]}"#,
        )
        .unwrap();

        let oauth_payload = SecretPayload {
            files: HashMap::from([("auth.json".to_string(), "{}".to_string())]),
            ..Default::default()
        };
        state
            .db
            .insert_profile(&s2_legacy_row(
                "codex-official",
                AgentKind::Codex,
                AuthKind::OAuth,
                &oauth_payload,
                &state.crypto,
            ))
            .unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/codex-official/runtime-settings/refresh-models",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "refresh-models failed: {body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["source"], "codex-models-cache");
        assert!(res["warning"].is_null());
        let models = res["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "gpt-5.1-codex-max");
        assert_eq!(models[0]["name"], "GPT-5.1 Codex Max");
        assert_eq!(models[0]["contextWindow"], 400_000);
        assert_eq!(
            models[0]["reasoningLevels"],
            json!(["low", "medium", "high", "xhigh"])
        );
        assert_eq!(models[1]["id"], "gpt-5.1");
        assert_eq!(models[1]["reasoningLevels"], json!(["medium"]));

        // GET /profiles/{id}/runtime-settings 的官方卡模型列表同样来自缓存。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/profiles/codex-official/runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "runtime-settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["availableModels"][0]["id"], "gpt-5.1-codex-max");

        // 缓存文件缺失 -> 回落官方内置列表并附清晰 warning（绝不 500）。
        fs::remove_file(home.join(".codex/models_cache.json")).unwrap();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/codex-official/runtime-settings/refresh-models",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "fallback failed: {body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["source"], "builtin");
        assert!(res["warning"].is_string());
        let ids: Vec<&str> = res["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"gpt-6.2-sol"));
        assert!(ids.contains(&"gpt-6.2-astra"));
    }

    // 077 I-108：Claude 官方 OAuth 卡直读本地真源模型目录
    // `<home>/.claude/cache/model-catalog/*-cc.json`（跳过 `*.badges.json`）。
    // runtime-settings 与 refresh-models 双端点均精准返回 section="main" 的
    // 4 个主模型（含 name/contextWindow/reasoningLevels；`overflow` 旧模型
    // 与 badges 干扰文件绝不混入；effort 白名单过滤 bogus 并小写归一）；
    // refresh 持久化 cached_models_json 且 source="claude-model-catalog"；
    // 无 catalog 文件时安全回落旧内置表（official+host，离线 100% 兼容）。
    // 全程零网络。RED 基线：旧内置模型/"Ai" 误报导致的预期失败。
    #[tokio::test]
    async fn claude_oauth_runtime_models_prefer_local_model_catalog_cache() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        let catalog_dir = home.join(".claude").join("cache").join("model-catalog");
        fs::create_dir_all(&catalog_dir).unwrap();
        fs::write(
            catalog_dir.join("test-cc.json"),
            r#"{
              "version": 2,
              "fetchedAt": 1796007735277,
              "catalog": {
                "surface": "cc",
                "config": {
                  "id": "cc",
                  "models": [
                    {"id":"claude-opus-5-5","name":"Opus 5.5","section":"main","runtime":{"max_input_tokens":1000000,"effort_levels":["low","medium","high","xhigh","max","bogus"]}},
                    {"id":"claude-sonnet-5-5","name":"Sonnet 5.5","section":"main","runtime":{"max_input_tokens":1000000}},
                    {"id":"claude-fable-5-2","name":"Fable 5.2","section":"main"},
                    {"id":"claude-haiku-5-5","name":"Haiku 5.5","section":"main","runtime":{"effort_levels":["HIGH","medium"]}},
                    {"id":"claude-opus-4-5","section":"overflow","runtime":{"max_input_tokens":200000}}
                  ]
                }
              }
            }"#,
        )
        .unwrap();
        // 干扰文件：badges 变体必须被跳过，噪声模型绝不得混入。
        fs::write(
            catalog_dir.join("test-cc.badges.json"),
            r#"{"catalog":{"config":{"models":[{"id":"badge-noise","section":"main"}]}}}"#,
        )
        .unwrap();

        let oauth_payload = SecretPayload {
            files: HashMap::from([(".credentials.json".to_string(), "{}".to_string())]),
            ..Default::default()
        };
        state
            .db
            .insert_profile(&s2_legacy_row(
                "claude-official",
                AgentKind::Claude,
                AuthKind::OAuth,
                &oauth_payload,
                &state.crypto,
            ))
            .unwrap();

        // ① GET runtime-settings：精准返回 4 个 main 模型。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/profiles/claude-official/runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "runtime-settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        let models = got["availableModels"].as_array().unwrap();
        assert_eq!(models.len(), 4, "必须恰为 4 个 main 模型: {got}");
        let ids: Vec<&str> = models
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "claude-fable-5-2",
                "claude-haiku-5-5"
            ],
            "main 四模型按序返回: {ids:?}"
        );
        assert!(
            !ids.contains(&"claude-opus-4-5"),
            "overflow 旧模型绝不得混入: {ids:?}"
        );
        assert!(!ids.contains(&"badge-noise"), "badges 干扰必须跳过: {ids:?}");
        assert_eq!(models[0]["name"], "Opus 5.5");
        assert_eq!(models[0]["contextWindow"], 1_000_000);
        assert_eq!(
            models[0]["reasoningLevels"],
            json!(["low", "medium", "high", "xhigh"]),
            "effort 白名单必须过滤 bogus 与逐模型 max"
        );
        assert_eq!(
            models[3]["reasoningLevels"],
            json!(["high", "medium"]),
            "effort 必须小写归一"
        );
        assert!(
            models[2]["reasoningLevels"].is_null(),
            "无 effort_levels 时不得伪造档位"
        );

        // ② POST refresh-models：同样 4 个主模型 + source=claude-model-catalog。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/claude-official/runtime-settings/refresh-models",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "refresh-models failed: {body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["source"], "claude-model-catalog");
        assert!(res["warning"].is_null());
        let refreshed = res["models"].as_array().unwrap();
        assert_eq!(refreshed.len(), 4, "refresh 必须同为 4 主模型: {res}");
        assert_eq!(refreshed[0]["id"], "claude-opus-5-5");
        assert_eq!(refreshed[0]["contextWindow"], 1_000_000);

        // ③ 非空 catalog 刷新结果必须持久化 cached_models_json。
        let persisted = state
            .db
            .get_profile_cached_models("claude-official")
            .unwrap();
        assert_eq!(
            persisted.as_ref().map(|m| m.len()),
            Some(4),
            "非空 catalog 必须持久化 cached_models_json"
        );

        // ④ 无 catalog 文件的新卡：双端点安全回落旧内置表（离线 100% 兼容）。
        fs::remove_file(catalog_dir.join("test-cc.json")).unwrap();
        fs::remove_file(catalog_dir.join("test-cc.badges.json")).unwrap();
        state
            .db
            .insert_profile(&s2_legacy_row(
                "claude-offline",
                AgentKind::Claude,
                AuthKind::OAuth,
                &oauth_payload,
                &state.crypto,
            ))
            .unwrap();
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/profiles/claude-offline/runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "fallback runtime-settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ids: Vec<&str> = got["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "claude-fable-5-2",
                "claude-haiku-5-5",
                "claude-fable-5-1",
                "claude-haiku-4-5-20251001",
                "claude-sonnet-5",
                "claude-opus-5",
                "claude-fable-5",
                "claude-opus-4-8",
                "claude-opus-4-7",
                "claude-opus-4-6",
                "claude-sonnet-4-6",
            ],
            "无 catalog 必须回落 TOML [models.fallback] 表: {ids:?}"
        );
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/claude-offline/runtime-settings/refresh-models",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "fallback refresh failed: {body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            res["source"], "official+host",
            "无 catalog refresh 必须保持 official+host 兑底: {res}"
        );
        let ids: Vec<&str> = res["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(
            ids.contains(&"claude-opus-5-5"),
            "回落模型必须含 TOML 兜底 claude-opus-5-5: {ids:?}"
        );
    }

    // 035 C014 补轮（撤销 027 S2 ④，原 refresh_quotas_batch_skips_antigravity_
    // unless_named 改写）：refresh_quotas_batch 未点名时不再跳过 Antigravity ——
    // D1 起 `fetch_profile_quota` 在入口把 Antigravity 短路到官方
    // `agy usage --json` CLI；legacy 卡（无 AGY_ACCOUNT_HOME）在确定性前置检查
    // `resolve_account_home` 即失败（先于任何 agy/OAuth 触碰，零网络），得到
    // `supported=false` 的明确错误安全形态；显式点名时同样处理。
    #[tokio::test]
    async fn refresh_quotas_batch_includes_antigravity_via_tmux_monitor() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;

        let agy_payload = SecretPayload {
            files: HashMap::from([(
                "keyring-snapshot.json".to_string(),
                "{}".to_string(),
            )]),
            ..Default::default()
        };
        state
            .db
            .insert_profile(&s2_legacy_row(
                "agy-card",
                AgentKind::Antigravity,
                AuthKind::OAuth,
                &agy_payload,
                &state.crypto,
            ))
            .unwrap();
        state
            .db
            .insert_profile(&s2_legacy_row(
                "kimi-card",
                AgentKind::Kimi,
                AuthKind::ApiKey,
                &SecretPayload::default(),
                &state.crypto,
            ))
            .unwrap();

        // 未点名批量：Antigravity 不再被跳过，走 D1 官方 CLI 短路 —— legacy 卡
        // 在 resolve_account_home 即返回明确错误安全形态（supported=false、
        // planTier=null、windows 空，绝不触发 OAuth 刷新/网络）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/refresh-quotas",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "batch failed: {body}");
        let batch: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let agy = batch
            .iter()
            .find(|p| p["id"] == "agy-card")
            .unwrap_or_else(|| panic!("agy-card must be included: {body}"));
        assert_eq!(agy["quota"]["supported"], false);
        assert!(agy["quota"]["planTier"].is_null());
        assert!(agy["quota"]["error"]
            .as_str()
            .unwrap()
            .contains("额度监控不可用"));
        assert!(agy["quota"]["error"]
            .as_str()
            .unwrap()
            .contains("AGY_ACCOUNT_HOME"));
        assert!(agy["quota"]["windows"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(batch.iter().any(|p| p["id"] == "kimi-card"));

        // 显式点名：同样处理（quota 入口短路，零网络请求）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/refresh-quotas",
            Some("top-secret"),
            Some(r#"{"profileIds":["agy-card"]}"#),
        )
        .await;
        assert_eq!(code, 200, "named batch failed: {body}");
        let batch: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0]["id"], "agy-card");
        assert!(batch[0]["quota"]["planTier"].is_null());
        assert_eq!(batch[0]["quota"]["supported"], false);
        assert!(batch[0]["quota"]["error"]
            .as_str()
            .unwrap()
            .contains("额度监控不可用"));
    }

    // 035 S2：Antigravity 纯本地运行配置 —— 每账号独立 settings.json +
    // .codinghub-env 落盘与回显、保留 permissions / trustedWorkspaces、两卡互不
    // 串扰、五档能力矩阵与校验门（PUT 绝不写错到宿主或其他账号目录）。
    #[tokio::test]
    async fn antigravity_runtime_settings_roundtrip_isolated_per_account() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");

        // 宿主 settings.json 含既有键（副号骨架「复制一次」来源，也是主号卡 target）。
        let host_app = home.join(".gemini").join("antigravity-cli");
        fs::create_dir_all(&host_app).unwrap();
        fs::write(
            host_app.join("settings.json"),
            r#"{"theme":"dark","permissions":{"allow":["Read"]},"trustedWorkspaces":["/proj/a"],"model":"seed-host-model"}"#,
        )
        .unwrap();

        // 主号卡 + 副号卡。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"主号","mode":"host_default"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let host_card: serde_json::Value = serde_json::from_str(&body).unwrap();
        let host_pid = host_card["profile"]["id"].as_str().unwrap().to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号A","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let sub_card: serde_json::Value = serde_json::from_str(&body).unwrap();
        let sub_pid = sub_card["profile"]["id"].as_str().unwrap().to_string();
        let sub_home = std::path::PathBuf::from(sub_card["accountHome"].as_str().unwrap());
        assert!(sub_home.starts_with(state.config.antigravity_accounts_dir()));
        let sub_app = sub_home.join(".gemini").join("antigravity-cli");

        // GET ①：TOML 真值能力矩阵 + 兜底模型列表 + settings.json 只读回显。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{sub_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["capabilities"]["supported"], true);
        assert_eq!(got["capabilities"]["supportsDefaultModel"], true);
        assert_eq!(got["capabilities"]["supportsGlobalThinking"], true);
        assert_eq!(got["capabilities"]["supportsPerModelThinking"], false);
        assert_eq!(
            got["capabilities"]["thinkingLevels"],
            json!(["low", "medium", "high", "xhigh"])
        );
        assert_eq!(got["capabilities"]["supportsSubagentModel"], true);
        assert_eq!(got["capabilities"]["supportsSubagentThinking"], false);
        assert_eq!(got["capabilities"]["supportsAutoCompactToggle"], false);
        assert_eq!(got["capabilities"]["supportsAutoCompactTrigger"], true);
        assert_eq!(got["capabilities"]["supportsPerModelCompact"], false);
        assert_eq!(got["capabilities"]["supportsKeepRecentTokens"], false);
        assert!(got["capabilities"]["settingNotes"]["default_thinking"]
            .as_str()
            .unwrap()
            .contains("model 展示名后缀"));
        let ids: Vec<&str> = got["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"gemini-4-neon"));
        assert!(ids.contains(&"claude-sonnet-5-5"));
        assert!(ids.contains(&"gemini-pro-orchestrator"));
        // 只读回显：副号目录 settings.json（宿主种子复制）已有 model 键。
        assert_eq!(got["runtimeSettings"]["defaultModel"], "seed-host-model");

        // 副号 .codinghub-env 预置合法值 → 只读回显 trigger tokens。
        fs::write(
            sub_app.join(".codinghub-env"),
            "AGY_CLI_AUTO_COMPACT_OVERRIDE=15000\n",
        )
        .unwrap();
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{sub_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["autoCompactTriggerTokens"], 15_000);

        // PUT：直接落盘到副号自身目录，保留 theme / permissions / trustedWorkspaces。
        let put_body = r#"{"defaultModel":"claude-sonnet-4-5","defaultThinkingLevel":"high","modelThinkingLevels":{"gemini-2.5-pro":"low"},"autoCompactTriggerTokens":20000}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{sub_pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "put failed: {body}");
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(sub_app.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["model"], "claude-sonnet-4-5");
        // D3：已废弃的 effort / effortByBase 保存时主动清理。
        assert!(settings.get("effort").is_none());
        assert!(settings.get("effortByBase").is_none());
        assert_eq!(settings["theme"], "dark");
        assert_eq!(settings["permissions"]["allow"][0], "Read");
        assert_eq!(settings["trustedWorkspaces"][0], "/proj/a");
        assert_eq!(
            fs::read_to_string(sub_app.join(".codinghub-env")).unwrap(),
            "AGY_CLI_AUTO_COMPACT_OVERRIDE=20000\n"
        );

        // 校验门：非法档位 / 低于下限 → 400 且文件不变。
        for bad in [
            r#"{"defaultThinkingLevel":"ultra"}"#,
            r#"{"autoCompactTriggerTokens":5000}"#,
            r#"{"modelThinkingLevels":{"m":"bogus"}}"#,
        ] {
            let (code, _) = http_req(
                addr,
                "PUT",
                &format!("/api/v1/profiles/{sub_pid}/runtime-settings"),
                Some("top-secret"),
                Some(bad),
            )
            .await;
            assert_eq!(code, 400, "bad={bad}");
        }
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(sub_app.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["model"], "claude-sonnet-4-5");

        // 主号卡 PUT 不同值 → 落盘宿主目录；副号文件原样（两卡互不串扰）。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{host_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"gemini-2.5-pro","defaultThinkingLevel":"medium"}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let host_settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(host_app.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(host_settings["model"], "gemini-2.5-pro");
        assert!(host_settings.get("effort").is_none());
        assert!(!host_app.join(".codinghub-env").exists());
        let sub_settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(sub_app.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(sub_settings["model"], "claude-sonnet-4-5");
        assert!(sub_settings.get("effort").is_none());
    }

    // D1（T307）：旧版隐藏额度监控管理路由已整体移除，API 落回 404。
    #[tokio::test]
    async fn d1_removed_agy_quota_monitor_routes_return_api_not_found() {
        let tmp = tempdir().unwrap();
        let (addr, _state) = s2_test_app(&tmp).await;
        for (method, path) in [
            ("GET", "/api/v1/instances/agy-quota-monitors"),
            (
                "POST",
                "/api/v1/instances/agy-quota-monitors/no-such-card/restart",
            ),
        ] {
            let (code, body) = http_req(addr, method, path, Some("top-secret"), None).await;
            // `/instances/agy-quota-monitors` 与既有 DELETE `/instances/{target}`
            // 路径形状重合，旧 GET 路由移除后为 405；重启子路径则落 404。
            assert!(
                code == 404 || code == 405,
                "{method} {path}: code={code} body={body}"
            );
            assert!(!body.contains("profileId"), "{method} {path}: {body}");
        }
    }

    // 035 S2：`agy models` 实时拉模 —— mock 二进制（AGENT_PANEL_AGY_MODELS_BIN）
    // 保证单测绝不真实拉起原版 agy / 零外部网络；验证过滤提示行 / 去重 /
    // tab 展示名 / argv 仅 `models`（零 `-p`）/ 失败回落内置列表并附 warning。
    #[cfg(unix)]
    #[tokio::test]
    async fn agy_refresh_models_mock_never_launches_real_agy() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let mock_bin = tmp.path().join("mock-agy.sh");
        let args_path = tmp.path().join("mock-agy-args.txt");
        fs::write(
            &mock_bin,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nprintf 'Fetching available models...\\ngemini-3.1-pro-high\\tGemini 3.1 Pro (High)\\ngemini-2.5-pro\\tGemini 2.5 Pro\\nclaude-sonnet-4-5\\tClaude Sonnet 4.5\\nclaude-sonnet-4-5\\tDup Should Skip\\n'\n",
                args_path.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&mock_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let mock_path = mock_bin.display().to_string();
        let _bin = scoped_env(
            &super::profiles::AGY_MODELS_BIN_LOCK,
            "AGENT_PANEL_AGY_MODELS_BIN",
            &mock_path,
        );
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".gemini").join("antigravity-cli")).unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号C","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let card: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = card["profile"]["id"].as_str().unwrap().to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/runtime-settings/refresh-models"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["source"], "agy-cli-models");
        assert!(res["warning"].is_null());
        let models = res["models"].as_array().unwrap();
        let ids: Vec<&str> = models
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec!["gemini-3.1-pro", "gemini-2.5-pro", "claude-sonnet-4-5"]
        );
        assert_eq!(models[0]["name"], "Gemini 3.1 Pro");
        assert_eq!(models[0]["reasoningLevels"], json!(["high"]));
        assert!(state.config.antigravity_accounts_dir().exists());
        // argv 逐项核对：仅 `models`，零 `-p` / `--print`。
        let argv = fs::read_to_string(&args_path).unwrap();
        assert_eq!(argv, "models\n");
        assert!(!argv.contains("-p"));
        assert!(!argv.contains("--print"));

        // I-135 (C122-reply): 已有磁盘缓存后 mock 失败（非零退出）→ 保留既有缓存 + warning，绝不用内置旧表覆盖。
        fs::write(
            &mock_bin,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 3\n", args_path.display()),
        )
        .unwrap();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/runtime-settings/refresh-models"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["source"], "agy-disk-cache");
        // C179 / R1-2（C184 批复）：命令失败降级保留本地缓存且附告警 -> isFallback=true。
        assert_eq!(res["isFallback"], true);
        assert!(res["warning"].as_str().unwrap().contains("探测失败"));
        let ids: Vec<&str> = res["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec!["gemini-3.1-pro", "gemini-2.5-pro", "claude-sonnet-4-5"]
        );
        let argv = fs::read_to_string(&args_path).unwrap();
        assert_eq!(argv, "models\n");

        // 全新零缓存隔离 data_dir 下 mock 失败 → 回落内置精选列表（isFallback: true）+ warning，绝不 500。
        let tmp_zero = tempdir().unwrap();
        let (addr_zero, _state_zero) = s2_test_app(&tmp_zero).await;
        let home_zero = tmp_zero.path().join("home");
        fs::create_dir_all(home_zero.join(".gemini").join("antigravity-cli")).unwrap();
        let (code, body) = http_req(
            addr_zero,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号Zero","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let card_zero: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid_zero = card_zero["profile"]["id"].as_str().unwrap().to_string();
        fs::write(&args_path, "").unwrap();
        let (code, body) = http_req(
            addr_zero,
            "POST",
            &format!("/api/v1/profiles/{pid_zero}/runtime-settings/refresh-models"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let res_zero: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res_zero["source"], "builtin");
        assert_eq!(res_zero["isFallback"], true);
        assert!(res_zero["warning"].as_str().unwrap().contains("探测失败"));
        let ids_zero: Vec<&str> = res_zero["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids_zero.contains(&"gemini-4-neon"));
        assert!(ids_zero.contains(&"gemini-4-hydrogen"));
        let argv_zero = fs::read_to_string(&args_path).unwrap();
        assert_eq!(argv_zero, "models\n");
    }

    // 033 S2：D-015 合规账号目录全链路 —— 新建（零 token 入库、目录骨架）、
    // 激活（只写指针 + 零备份零写宿主）、检查（读账号目录）、删除（副号清目录
    // + 清指针，主号绝不删 user_home）。
    #[tokio::test]
    async fn antigravity_accounts_create_activate_check_delete_lifecycle() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");

        // 宿主主号已有 settings.json（验证副号骨架「复制一次」来源）。
        let host_app = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&host_app).unwrap();
        fs::write(
            host_app.join("settings.json"),
            r#"{"theme":"light","toolPermission":"always-proceed"}"#,
        )
        .unwrap();

        // 1. 新建主号卡：零 token 入库，哨兵绑定。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"主号","mode":"host-default"}"#),
        )
        .await;
        assert_eq!(code, 201, "create host-default failed: {body}");
        let host_card: serde_json::Value = serde_json::from_str(&body).unwrap();
        // 契约 AT2：响应体含 profile / accountHome / loginCommand / isHostDefault。
        let host_pid = host_card["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(host_card["isHostDefault"], true);
        assert_eq!(
            host_card["accountHome"].as_str().unwrap(),
            home.display().to_string()
        );
        assert!(host_card["loginCommand"]
            .as_str()
            .unwrap()
            .ends_with("agy"));

        // 2. 新建副号卡：账号目录骨架创建于 antigravity_accounts_dir 下。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号A","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create isolated failed: {body}");
        let sub_card: serde_json::Value = serde_json::from_str(&body).unwrap();
        let sub_pid = sub_card["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(sub_card["isHostDefault"], false);

        // 零 token 入库：解密 payload，files 必须为空，仅记录账号目录绑定。
        let sub_row = state.db.get_profile(&sub_pid).unwrap().unwrap();
        let cipher = std::str::from_utf8(&sub_row.encrypted_payload).unwrap();
        let payload: SecretPayload = state.crypto.decrypt_json(cipher).unwrap();
        assert!(payload.files.is_empty());
        let bound_home = payload
            .extra_env
            .get(crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV)
            .unwrap()
            .clone();
        let accounts_root = state.config.antigravity_accounts_dir();
        assert!(std::path::PathBuf::from(&bound_home).starts_with(&accounts_root));
        let account_app = std::path::PathBuf::from(&bound_home).join(".gemini/antigravity-cli");
        // settings.json 是实文件（从宿主复制一次，永不软链）。
        #[cfg(unix)]
        {
            let meta = fs::symlink_metadata(account_app.join("settings.json")).unwrap();
            assert!(!meta.file_type().is_symlink());
        }
        assert_eq!(
            fs::read_to_string(account_app.join("settings.json")).unwrap(),
            r#"{"theme":"light","toolPermission":"always-proceed"}"#
        );

        // 3. 非法 mode → 400（错误文案主规范写 host_default）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"x","mode":"legacy"}"#),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("host_default"), "got: {body}");

        // 4. 激活副号：只写指针，backupId 为 null，零写宿主。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{sub_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate isolated failed: {body}");
        let activated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(activated["activated"], true);
        assert!(activated["backupId"].is_null());
        assert_eq!(activated["defaultHome"].as_str().unwrap(), bound_home);
        let pointer = state.config.antigravity_default_home_file();
        assert_eq!(fs::read_to_string(&pointer).unwrap().trim(), bound_home);
        assert!(!host_app.join("antigravity-oauth-token").exists());

        // 5. 检查副号（未登录）→ error + 登录引导，纯本地零网络。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{sub_pid}/check"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["status"], "error");
        assert!(check["message"].as_str().unwrap().contains("登录"));

        // 6. 删除副号：目录 + 指针清除，宿主文件原样。
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{sub_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete isolated failed: {body}");
        let del: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(del["removedAccountHome"], true);
        assert!(!std::path::PathBuf::from(&bound_home).exists());
        assert!(!pointer.exists());
        assert!(host_app.join("settings.json").exists());

        // 7. 主号激活 → 指针指向 user_home；删主号绝不删 user_home。
        let (code, _) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{host_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(
            fs::read_to_string(&pointer).unwrap().trim(),
            home.display().to_string()
        );
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{host_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete host-default failed: {body}");
        let del: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(del["removedAccountHome"], false);
        assert!(home.exists(), "host HOME must never be deleted");
    }

    // 033 返工（C012 #1/#2/#3 回归）：真实生产嵌套布局（data_dir =
    // user_home/.agent-panel，副号目录天然位于 user_home 内部）下的契约主规范
    // mode 值 host_default 与 isolated 全链路 check → activate → delete；
    // 响应体精确含 profile.id / accountHome / loginCommand / isHostDefault。
    #[tokio::test]
    async fn antigravity_accounts_nested_layout_host_default_and_isolated_end_to_end() {
        let tmp = tempdir().unwrap();
        let (addr, state) = agy_nested_test_app(&tmp).await;
        let home = tmp.path().join("home");

        // 真实嵌套布局铁证：data_dir 必须是 user_home/.agent-panel（非平级临时目录）。
        assert_eq!(state.config.data_dir, home.join(".agent-panel"));
        assert!(state.config.data_dir.starts_with(&home));
        assert_eq!(state.config.user_home, home);

        // 宿主已有 settings.json（副号骨架「复制一次」来源）。
        let host_app = home.join(".gemini").join("antigravity-cli");
        fs::create_dir_all(&host_app).unwrap();
        fs::write(
            host_app.join("settings.json"),
            r#"{"theme":"light","toolPermission":"always-proceed"}"#,
        )
        .unwrap();

        // 1. 契约主规范 mode = "host_default"（下划线）：主号卡，零 token 入库。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"主号","mode":"host_default"}"#),
        )
        .await;
        assert_eq!(code, 201, "create host_default failed: {body}");
        let host_resp: serde_json::Value = serde_json::from_str(&body).unwrap();
        let host_pid = host_resp["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(host_resp["isHostDefault"], true);
        assert_eq!(
            host_resp["accountHome"].as_str().unwrap(),
            home.display().to_string()
        );
        let host_login = host_resp["loginCommand"].as_str().unwrap();
        assert!(host_login.ends_with("agy"));
        assert!(!host_login.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"));
        let host_row = state.db.get_profile(&host_pid).unwrap().unwrap();
        let host_payload: SecretPayload = state
            .crypto
            .decrypt_json(std::str::from_utf8(&host_row.encrypted_payload).unwrap())
            .unwrap();
        assert!(host_payload.files.is_empty());
        assert_eq!(
            host_payload
                .extra_env
                .get(crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV)
                .unwrap(),
            crate::providers::antigravity::HOST_DEFAULT_HOME_SENTINEL
        );

        // 2. 契约主规范 mode = "isolated"：副号卡，目录在 <data_dir>/antigravity-accounts/ 下。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create isolated failed: {body}");
        let sub_resp: serde_json::Value = serde_json::from_str(&body).unwrap();
        let sub_pid = sub_resp["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(sub_resp["isHostDefault"], false);
        let accounts_root = state.config.antigravity_accounts_dir();
        assert!(accounts_root.starts_with(&state.config.data_dir));
        let account_home = sub_resp["accountHome"]
            .as_str()
            .unwrap()
            .to_string();
        let account_home_path = std::path::PathBuf::from(&account_home);
        assert!(account_home_path.starts_with(&accounts_root));
        assert!(account_home_path.starts_with(&home), "副号目录天然位于 user_home 内");
        // 目录骨架已在嵌套布局下建成（上轮误拦回归点）。
        assert!(account_home_path.join(".gemini/antigravity-cli").is_dir());
        #[cfg(unix)]
        {
            let meta = fs::symlink_metadata(
                account_home_path
                    .join(".gemini/antigravity-cli")
                    .join("settings.json"),
            )
            .unwrap();
            assert!(!meta.file_type().is_symlink());
        }
        assert_eq!(
            fs::read_to_string(
                account_home_path
                    .join(".gemini/antigravity-cli")
                    .join("settings.json")
            )
            .unwrap(),
            r#"{"theme":"light","toolPermission":"always-proceed"}"#
        );
        let sub_login = sub_resp["loginCommand"].as_str().unwrap();
        assert!(sub_login.ends_with("agy"));
        assert!(sub_login.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"));
        let sub_row = state.db.get_profile(&sub_pid).unwrap().unwrap();
        let sub_payload: SecretPayload = state
            .crypto
            .decrypt_json(std::str::from_utf8(&sub_row.encrypted_payload).unwrap())
            .unwrap();
        assert!(sub_payload.files.is_empty());
        assert_eq!(
            sub_payload
                .extra_env
                .get(crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV)
                .unwrap(),
            &account_home
        );

        // 3. check 副号（未登录）→ error + 登录引导，纯本地零网络。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{sub_pid}/check"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["status"], "error");
        assert_eq!(check["details"]["homeScope"], "isolated");
        assert!(check["message"].as_str().unwrap().contains("登录"));

        // 4. activate 副号 → 只写指针，defaultHome = 副号目录。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{sub_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate isolated failed: {body}");
        let activated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(activated["activated"], true);
        assert!(activated["backupId"].is_null());
        assert_eq!(activated["defaultHome"], account_home);
        let pointer = state.config.antigravity_default_home_file();
        assert_eq!(fs::read_to_string(&pointer).unwrap().trim(), account_home);

        // 5. delete 副号 → 目录消失、指针清除、宿主文件原样。
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{sub_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete isolated failed: {body}");
        let del: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(del["removedAccountHome"], true);
        assert!(!account_home_path.exists());
        assert!(!pointer.exists());
        assert!(host_app.join("settings.json").exists());

        // 6. 主号 check（读宿主 HOME，零拷贝）→ activate 主号 → 指针指向
        // user_home → delete 主号 → user_home 完好。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{host_pid}/check"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["details"]["homeScope"], "host-default");
        assert_eq!(
            check["details"]["accountHome"],
            home.display().to_string()
        );

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{host_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate host failed: {body}");
        assert_eq!(
            fs::read_to_string(&pointer).unwrap().trim(),
            home.display().to_string()
        );
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{host_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete host failed: {body}");
        let del: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(del["removedAccountHome"], false);
        assert!(home.exists(), "host HOME must never be deleted");
        assert!(host_app.join("settings.json").exists());
    }

    // 033 S2：旧版拷贝式凭据卡（无 AGY_ACCOUNT_HOME）激活/检查被拒（400 引导重建）。
    #[tokio::test]
    async fn antigravity_legacy_copy_card_activation_is_rejected() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;

        let legacy_row = s2_legacy_row(
            "agy-legacy",
            AgentKind::Antigravity,
            AuthKind::OAuth,
            &SecretPayload::default(),
            &state.crypto,
        );
        state.db.insert_profile(&legacy_row).unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/agy-legacy/activate",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 400, "legacy activation must be rejected: {body}");
        assert!(body.contains("AGY_ACCOUNT_HOME"));

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/agy-legacy/check",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("AGY_ACCOUNT_HOME"));
    }

    // 033 S2：登录终端 —— 以该账号 env 在 cwd=user_home 拉起交互 agy。
    #[tokio::test]
    async fn antigravity_login_terminal_launches_account_bound_agy() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let sock_path = tmp.path().join("herdr-agy-login.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "address": "t9",
                            "name": req["params"]["name"],
                            "labels": req["params"]["labels"],
                            "argv": req["params"]["argv"],
                            "cwd": req["params"]["cwd"],
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 0
                        }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("top-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号Login","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(created["isHostDefault"], false);
        assert!(created["accountHome"]
            .as_str()
            .unwrap()
            .starts_with(data.join("antigravity-accounts").to_string_lossy().as_ref()));

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/antigravity/login-terminal"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "login-terminal failed: {body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["address"], "t9");
        assert_eq!(view["isHostDefault"], false);
        // 契约 AT2：`terminal` 与 `address` 同值，并回带 accountHome。
        assert_eq!(view["terminal"], "t9");
        assert_eq!(view["terminal"], view["address"]);
        let accounts_root = data.join("antigravity-accounts");
        assert!(view["defaultHome"]
            .as_str()
            .unwrap()
            .starts_with(accounts_root.to_string_lossy().as_ref()));
        assert_eq!(view["accountHome"], view["defaultHome"]);
        assert!(view["accountHome"]
            .as_str()
            .unwrap()
            .starts_with(accounts_root.to_string_lossy().as_ref()));
        let cmd = view["loginCommand"].as_str().unwrap();
        assert!(cmd.contains("agy"));
        assert!(cmd.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE='1'"));

        mock_server.abort();
    }

    // D-021（T253）端到端：① 四平台 ApiKey 卡激活统一写入唯一共享副本目录
    // `accounts/codex/account-api/`（随切随覆写、目录数恒为 1、指针同步），切回
    // host_default OAuth 卡删指针交还宿主，全程宿主 ~/.codex 与 ~/.claude 字节
    // + mtime 零触碰；② login-terminal 空 body 完全向后兼容；③ 独立场景：宿主
    // 旧第三方 API 残留检测（hostApiRemnants + loginCommand 带
    // CODEX_SHIM_BYPASS=1）、可选备份清理（非 API 偏好 100% 保留）与带 JSON 体
    // 的登录终端自动清理。短占位 key，零真实凭据，零网络。
    #[tokio::test]
    async fn d021_shared_api_replica_preserves_host_oauth_and_cleans_remnants() {
        // ---- 场景 1：共享副本目录 + 宿主 OAuth 零触碰 + 空 body 登录终端 ----
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        // 预置宿主真实 OAuth 布局：codex ChatGPT OAuth 双件套 + claude 全套。
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/auth.json"),
            r#"{"tokens":{"access_token":"codex-oauth-access","refresh_token":"codex-oauth-refresh"},"auth_mode":"chatgpt"}"#,
        )
        .unwrap();
        fs::write(
            home.join(".codex/config.toml"),
            "sandbox_mode = \"workspace-write\"\napproval_policy = \"never\"\n",
        )
        .unwrap();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"claude-oauth-access","refreshToken":"claude-oauth-refresh"}}"#,
        )
        .unwrap();
        fs::write(
            home.join(".claude/settings.json"),
            r#"{"permissions":{"allow":["Read"]},"hooks":{}}"#,
        )
        .unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"keep@test"}}"#,
        )
        .unwrap();
        let stamp = |p: &std::path::Path| {
            let bytes = fs::read(p).unwrap();
            let mtime = fs::metadata(p).and_then(|m| m.modified()).unwrap();
            (bytes, mtime)
        };
        let codex_auth_before = stamp(&home.join(".codex/auth.json"));
        let codex_config_before = stamp(&home.join(".codex/config.toml"));
        let claude_creds_before = stamp(&home.join(".claude/.credentials.json"));
        let claude_settings_before = stamp(&home.join(".claude/settings.json"));
        let claude_json_before = stamp(&home.join(".claude.json"));

        let sock_path = tmp.path().join("herdr-d021.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "address": "t9",
                            "name": req["params"]["name"],
                            "labels": req["params"]["labels"],
                            "argv": req["params"]["argv"],
                            "cwd": req["params"]["cwd"],
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 0
                        }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("top-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let shared_codex_dir = data.join("codex-accounts").join("account-api");
        let codex_pointer = data.join("accounts").join("codex-default-dir");

        // ① 建并激活 codex-api-1：默认指针写向 account-api，auth.json 落共享副本。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"codex","name":"codex-api-1","apiKey":"test-key-073-1","baseUrl":"https://relay1.test/v1","model":"m-one"}"#),
        )
        .await;
        assert_eq!(code, 201, "create codex-api-1 failed: {body}");
        let pid1 = serde_json::from_str::<serde_json::Value>(&body)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid1}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate codex-api-1 failed: {body}");
        let act: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(act["activated"], true);
        assert_eq!(
            act["defaultDir"].as_str(),
            Some(shared_codex_dir.to_str().unwrap())
        );
        assert_eq!(
            fs::read_to_string(&codex_pointer).unwrap().trim(),
            shared_codex_dir.to_str().unwrap(),
            "ApiKey 卡激活必须原子写默认指针指向 account-api"
        );
        let auth_now = fs::read_to_string(shared_codex_dir.join("auth.json")).unwrap();
        assert!(auth_now.contains("test-key-073-1"));

        // ② 建并激活 codex-api-2：覆写同一个 account-api（目录数恒为 1）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"codex","name":"codex-api-2","apiKey":"test-key-073-2","baseUrl":"https://relay2.test/v1","model":"m-two"}"#),
        )
        .await;
        assert_eq!(code, 201, "create codex-api-2 failed: {body}");
        let pid2 = serde_json::from_str::<serde_json::Value>(&body)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid2}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate codex-api-2 failed: {body}");
        let act: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(act["defaultDir"].as_str(), Some(shared_codex_dir.to_str().unwrap()));
        let auth_now = fs::read_to_string(shared_codex_dir.join("auth.json")).unwrap();
        assert!(auth_now.contains("test-key-073-2"), "第二张卡必须覆写同一 account-api");
        assert!(!auth_now.contains("test-key-073-1"), "旧卡内容必须被覆写");
        let codex_accounts = fs::read_dir(data.join("codex-accounts")).unwrap();
        let dir_entries: Vec<String> = codex_accounts
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(dir_entries, vec!["account-api".to_string()], "共享副本目录数恒为 1");
        assert_eq!(fs::read_to_string(&codex_pointer).unwrap().trim(), shared_codex_dir.to_str().unwrap());

        // ③ 切回 codex-host-oauth（host_default 零拷贝卡）：删指针交还宿主。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("top-secret"),
            Some(r#"{"agent":"codex","name":"codex-host-oauth","mode":"host_default"}"#),
        )
        .await;
        assert_eq!(code, 201, "create codex host card failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let host_pid = created["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(created["isHostDefault"], true);
        let remnants = created["hostApiRemnants"].as_array().unwrap();
        assert!(
            remnants.is_empty(),
            "纯 OAuth 宿主（含 tokens.access_token）绝非第三方 API 残留: {remnants:?}"
        );
        let (code, _) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{host_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert!(!codex_pointer.exists(), "切回 host_default 必须删指针交还宿主");

        // ④ 全程红线：宿主 ~/.codex 与 ~/.claude 字节 + mtime 零改动。
        assert_eq!(codex_auth_before, stamp(&home.join(".codex/auth.json")));
        assert_eq!(codex_config_before, stamp(&home.join(".codex/config.toml")));
        assert_eq!(claude_creds_before, stamp(&home.join(".claude/.credentials.json")));
        assert_eq!(claude_settings_before, stamp(&home.join(".claude/settings.json")));
        assert_eq!(claude_json_before, stamp(&home.join(".claude.json")));

        // ⑤ login-terminal 空 body（无 Content-Type）完全向后兼容：200 +
        // host_default 环境带 CODEX_SHIM_BYPASS=1，清理字段为 null。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{host_pid}/login-terminal"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "empty-body login-terminal failed: {body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["isHostDefault"], true);
        assert!(view["loginCommand"]
            .as_str()
            .unwrap()
            .contains("CODEX_SHIM_BYPASS=1 codex"));
        assert!(view["cleanedHostApiRemnants"].is_null());
        assert!(view["backupId"].is_null());

        mock_server.abort();

        // ---- 场景 2：宿主旧第三方 API 残留检测 + 备份清理 + 带 JSON 体登录终端 ----
        let tmp2 = tempdir().unwrap();
        let home2 = tmp2.path().join("home");
        let data2 = tmp2.path().join("data");
        let write_codex_remnants = |base: &std::path::Path| {
            fs::create_dir_all(base.join(".codex")).unwrap();
            fs::write(
                base.join(".codex/auth.json"),
                r#"{"OPENAI_API_KEY":"test-key-073-r"}"#,
            )
            .unwrap();
            fs::write(
                base.join(".codex/config.toml"),
                "model_provider = \"custom-relay\"\nsandbox_mode = \"workspace-write\"\napproval_policy = \"never\"\n\n[model_providers.custom-relay]\nname = \"relay\"\nbase_url = \"https://relay.test/v1\"\nrequires_openai_auth = false\nexperimental_bearer_token = \"test-bearer-073\"\n",
            )
            .unwrap();
            fs::write(
                base.join(".codex/agent-panel-model-catalog.json"),
                r#"{"models":[{"slug":"m-old"}]}"#,
            )
            .unwrap();
        };
        write_codex_remnants(&home2);

        let sock2 = tmp2.path().join("herdr-d021-clean.sock");
        let unix_listener2 = UnixListener::bind(&sock2).unwrap();
        let mock_server2 = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener2.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "address": "t8",
                            "name": req["params"]["name"],
                            "labels": req["params"]["labels"],
                            "argv": req["params"]["argv"],
                            "cwd": req["params"]["cwd"],
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 0
                        }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg2 = AppConfig::resolve(
            Some(data2.clone()),
            Some(home2.clone()),
            "127.0.0.1".into(),
            0,
            Some("top-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg2.ensure_dirs().unwrap();
        let crypto2 = CryptoService::load_or_create(&cfg2.data_dir).unwrap();
        let db2 = Db::open(&cfg2.db_path()).unwrap();
        let herdr2 = HerdrClient::with_socket(home2.clone(), sock2);
        let oauth2 = OAuthManager::new(db2.clone(), crypto2.clone());
        let state2 = AppState {
            config: cfg2,
            db: db2,
            crypto: crypto2,
            herdr: herdr2,
            oauth: oauth2,
        };
        let db_assert2 = state2.db.clone();
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener2,
                build_router(state2).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // ① 建宿主主号（host_default）：响应 hostApiRemnants 含 3 项残留 +
        // loginCommand 带 CODEX_SHIM_BYPASS=1 codex。
        let (code, body) = http_req(
            addr2,
            "POST",
            "/api/v1/profiles/accounts",
            Some("top-secret"),
            Some(r#"{"agent":"codex","name":"宿主主号","mode":"host_default"}"#),
        )
        .await;
        assert_eq!(code, 201, "create host_default failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let host_pid2 = created["profile"]["id"].as_str().unwrap().to_string();
        let remnants: Vec<String> = created["hostApiRemnants"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        for expected in ["auth.json", "config.toml", "agent-panel-model-catalog.json"] {
            assert!(
                remnants.iter().any(|r| r == expected),
                "hostApiRemnants 必须含 {expected}: {remnants:?}"
            );
        }
        assert!(created["loginCommand"]
            .as_str()
            .unwrap()
            .contains("CODEX_SHIM_BYPASS=1 codex"));

        // ② 再建一张并带 cleanHostApiRemnants:true：备份入库、残留清除、
        // 非 API 偏好（sandbox_mode / approval_policy）100% 保留。
        let (code, body) = http_req(
            addr2,
            "POST",
            "/api/v1/profiles/accounts",
            Some("top-secret"),
            Some(r#"{"agent":"codex","name":"宿主主号清理","mode":"host_default","cleanHostApiRemnants":true}"#),
        )
        .await;
        assert_eq!(code, 201, "create with clean failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let remnants = created["hostApiRemnants"].as_array().unwrap();
        assert!(remnants.is_empty(), "清理后 hostApiRemnants 必须为空: {remnants:?}");
        assert!(
            db_assert2
                .list_backups()
                .unwrap()
                .iter()
                .any(|b| b.reason == "clean_host_api_remnants"),
            "清理前必须落盘备份并入库"
        );
        assert!(!home2.join(".codex/auth.json").exists(), "纯 API auth.json 必须删除");
        assert!(
            !home2.join(".codex/agent-panel-model-catalog.json").exists(),
            "面板旧 catalog 必须删除"
        );
        let cleaned_config = fs::read_to_string(home2.join(".codex/config.toml")).unwrap();
        assert!(!cleaned_config.contains("model_provider"));
        assert!(!cleaned_config.contains("requires_openai_auth"));
        assert!(!cleaned_config.contains("experimental_bearer_token"));
        assert!(!cleaned_config.contains("model_providers"));
        assert!(cleaned_config.contains("sandbox_mode"), "非 API 偏好必须保留");
        assert!(cleaned_config.contains("approval_policy"), "非 API 偏好必须保留");

        // ③ 重新预置残留 → 带 JSON 体的 login-terminal 自动备份清理：
        // cleanedHostApiRemnants 回带 3 项 + backupId，宿主回归无残留。
        write_codex_remnants(&home2);
        let (code, body) = http_req(
            addr2,
            "POST",
            &format!("/api/v1/profiles/{host_pid2}/login-terminal"),
            Some("top-secret"),
            Some(r#"{"cleanHostApiRemnants":true}"#),
        )
        .await;
        assert_eq!(code, 200, "clean login-terminal failed: {body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["isHostDefault"], true);
        let cleaned: Vec<String> = view["cleanedHostApiRemnants"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        for expected in ["auth.json", "config.toml", "agent-panel-model-catalog.json"] {
            assert!(cleaned.iter().any(|r| r == expected), "cleaned 必须含 {expected}: {cleaned:?}");
        }
        assert!(!view["backupId"].as_str().unwrap().is_empty(), "清理备份必须入库并回带 id");
        assert!(!home2.join(".codex/auth.json").exists());
        assert!(!home2.join(".codex/agent-panel-model-catalog.json").exists());
        let cleaned_config = fs::read_to_string(home2.join(".codex/config.toml")).unwrap();
        assert!(cleaned_config.contains("sandbox_mode"));
        assert!(cleaned_config.contains("approval_policy"));
        assert!(!cleaned_config.contains("model_provider"));

        mock_server2.abort();
    }

    // 074 S1 (T256)：内置宿主坑位卡端到端契约 —— reconcile 自动建卡后
    // ① GET /profiles 回带 isHostDefault 与 hostApiRemnants（零密钥泄露）；
    // ② DELETE builtin- 坑位卡被 400 守卫拒绝（库行零删除）；③ login-terminal
    // 带 cleanHostApiRemnants 清理残留后 GET /profiles 不再回带残留。全隔
    // 离：mkdtemp 假 HOME/假凭据 + 假 herdr socket + 注入式安装表，零真实
    // HOME/凭据/CLI/进程/socket。
    #[tokio::test]
    async fn builtin_host_cards_metadata_delete_guard_and_login_clean_end_to_end() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        // Codex 宿主目录残留：纯第三方 API key auth.json（D-021 口径残留）。
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/auth.json"),
            r#"{"OPENAI_API_KEY":"test-key-074-pure-api"}"#,
        )
        .unwrap();
        // Claude 宿主目录假 OAuth 登录态 → 对账初检直接 valid。
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"fake-access-token-074","refreshToken":"fake-refresh-token-074"}}"#,
        )
        .unwrap();

        // Mock herdr-core Unix socket server（仅 terminal.run 需要应答）。
        let sock_path = tmp.path().join("herdr-074.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let result = match req["method"].as_str().unwrap_or("") {
                        "terminal.run" => json!({
                            "address": "t1",
                            "name": req["params"]["name"],
                            "labels": req["params"]["labels"],
                            "argv": req["params"]["argv"],
                            "cwd": req["params"]["cwd"],
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 0
                        }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let (addr, state) = spawn_test_app(home.clone(), data, sock_path).await;

        // 注入式安装表（codex + claude 已安装），驱动 reconcile 自动建卡。
        let installed = |binary: &str| crate::models::CliStatus {
            name: binary.to_string(),
            binary: binary.to_string(),
            installed: true,
            path: None,
            version: None,
        };
        let created = crate::api::system::reconcile_builtin_host_default_accounts(
            &state.db,
            &state.crypto,
            &state.config,
            &[installed("codex"), installed("claude")],
        );
        assert_eq!(
            created, 2,
            "reconcile 应自动建 codex/claude 两张内置坑位卡"
        );

        // ① GET /profiles 回带 isHostDefault 与 hostApiRemnants（零密钥泄露）。
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200, "list profiles failed: {body}");
        let profiles: serde_json::Value = serde_json::from_str(&body).unwrap();
        let find = |id: &str, list: &serde_json::Value| {
            list.as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == json!(id))
                .cloned()
                .unwrap_or_else(|| panic!("profile {id} missing"))
        };
        let codex_card = find("builtin-host-codex", &profiles);
        assert_eq!(codex_card["isHostDefault"], true);
        let remnants: Vec<String> = codex_card["hostApiRemnants"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(remnants, vec!["auth.json".to_string()]);
        let claude_card = find("builtin-host-claude", &profiles);
        assert_eq!(claude_card["isHostDefault"], true);
        assert_eq!(
            claude_card["lastCheckStatus"], "valid",
            "宿主已登录初检直接 valid"
        );
        assert!(claude_card["hostApiRemnants"].is_null(), "无残留时字段省略");
        // 单卡 GET 同样回带。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/profiles/builtin-host-claude",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["isHostDefault"], true);
        // 零密钥泄露红线：响应体绝不出现假凭据字面。
        assert!(!body.contains("fake-access-token-074"));

        // ② DELETE builtin- 坑位卡 → 400 守卫拒绝，库行零删除。
        for pid in ["builtin-host-codex", "builtin-host-claude"] {
            let (code, body) = http_req(
                addr,
                "DELETE",
                &format!("/api/v1/profiles/{pid}"),
                Some("top-secret"),
                None,
            )
            .await;
            assert_eq!(code, 400, "delete {pid} must be rejected: {body}");
            let err: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert!(
                err["error"].as_str().unwrap().contains("不可删除"),
                "guard message missing: {body}"
            );
        }
        assert!(state.db.get_profile("builtin-host-codex").unwrap().is_some());

        // ③ login-terminal 带 cleanHostApiRemnants 清理残留后不再回带。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/builtin-host-codex/login-terminal",
            Some("top-secret"),
            Some(r#"{"cleanHostApiRemnants":true}"#),
        )
        .await;
        assert_eq!(code, 200, "login-terminal failed: {body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["isHostDefault"], true);
        assert!(!home.join(".codex/auth.json").exists(), "残留必须被清理删除");
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        let profiles: serde_json::Value = serde_json::from_str(&body).unwrap();
        let codex_card = find("builtin-host-codex", &profiles);
        assert!(
            codex_card["hostApiRemnants"].is_null(),
            "清理后不得再回带残留: {codex_card}"
        );

        mock_server.abort();
    }

    // 075 S1（T260/T261，I-106）：四个写路径端点 —— PUT /profiles/{id}（编辑卡片）、
    // PUT /profiles/{id}/runtime-settings（运行配置）、POST /profiles/refresh-quotas
    // （批量刷额度）、POST /profiles/{id}/quota（查额度）—— 返回的 ProfileSummary
    // 必须经 annotate_host_default_metadata_* 运行态派生标注：内置宿主坑位卡
    // （builtin-host-codex）恒 isHostDefault:true 且 hostApiRemnants（D-021 口径
    // auth.json 纯第三方 API key 残留）不丢失。全程 mkdtemp 假 HOME + 合成短凭据
    // （无 tokens → 查额度走离线安全降级 200）+ 注入式安装表，零网络零 herdr 连接。
    #[tokio::test]
    async fn host_default_metadata_preserved_across_update_runtime_and_quota_endpoints() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        // Codex 宿主目录残留：纯第三方 API key auth.json（D-021 口径残留；无
        // tokens → fetch_codex_quota 离线短路 supported=false，零 OpenAI 网络）。
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/auth.json"),
            r#"{"OPENAI_API_KEY":"test-key-075-offline-degrade"}"#,
        )
        .unwrap();

        // 四端点零 terminal.run 调用：herdr socket 传占位路径（绝不连接）。
        let (addr, state) =
            spawn_test_app(home.clone(), data, tmp.path().join("unused-herdr-075.sock")).await;

        // 注入式安装表（codex 已安装），驱动 reconcile 自动建内置坑位卡。
        let installed = |binary: &str| crate::models::CliStatus {
            name: binary.to_string(),
            binary: binary.to_string(),
            installed: true,
            path: None,
            version: None,
        };
        let created = crate::api::system::reconcile_builtin_host_default_accounts(
            &state.db,
            &state.crypto,
            &state.config,
            &[installed("codex")],
        );
        assert_eq!(created, 1, "reconcile 应自动建 builtin-host-codex 内置坑位卡");

        // 先依次打满四个端点收集全部违规，再统一断言（缺失时一次性报出所有丢
        // isHostDefault 的端点，证据完整；全绿时零违规）。
        let mut violations: Vec<String> = Vec::new();
        let remnants = json!(["auth.json"]);
        let expect_host_default = |label: &str, v: &serde_json::Value, violations: &mut Vec<String>| {
            if v["isHostDefault"] != json!(true) {
                violations.push(format!(
                    "{label} 缺 isHostDefault:true（I-106 根因）：{v}"
                ));
            }
            if v["hostApiRemnants"] != remnants {
                violations.push(format!(
                    "{label} hostApiRemnants 未保留：{}",
                    v["hostApiRemnants"]
                ));
            }
        };

        // ① PUT /profiles/{id}（改名编辑卡片）。
        let (code, body) = http_req(
            addr,
            "PUT",
            "/api/v1/profiles/builtin-host-codex",
            Some("top-secret"),
            Some(r#"{"name":"Codex CLI 默认账号（075 改名）"}"#),
        )
        .await;
        assert_eq!(code, 200, "① PUT update_profile 改名失败: {body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        expect_host_default("① PUT update_profile", &v, &mut violations);

        // ② PUT /profiles/{id}/runtime-settings（运行配置）。
        let (code, body) = http_req(
            addr,
            "PUT",
            "/api/v1/profiles/builtin-host-codex/runtime-settings",
            Some("top-secret"),
            Some(r#"{"defaultThinkingLevel":"high"}"#),
        )
        .await;
        assert_eq!(code, 200, "② PUT runtime-settings 失败: {body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        expect_host_default("② PUT runtime-settings", &v, &mut violations);

        // ③ POST /profiles/refresh-quotas（批量刷额度，点名 builtin-host-codex）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/refresh-quotas",
            Some("top-secret"),
            Some(r#"{"profileIds":["builtin-host-codex"]}"#),
        )
        .await;
        assert_eq!(code, 200, "③ POST refresh_quotas_batch 失败: {body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let batch = v.as_array().expect("③ refresh_quotas_batch 应返回数组");
        assert_eq!(
            batch.len(),
            1,
            "③ 点名过滤应恰回 builtin-host-codex 一张卡: {v}"
        );
        assert_eq!(batch[0]["id"], json!("builtin-host-codex"), "③ 批量回卡 id 不符");
        expect_host_default("③ POST refresh_quotas_batch", &batch[0], &mut violations);

        // ④ POST /profiles/{id}/quota（查额度；无 tokens 离线安全降级 200）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/builtin-host-codex/quota",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "④ POST refresh_profile_quota 失败: {body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        expect_host_default("④ POST refresh_profile_quota", &v, &mut violations);

        assert!(
            violations.is_empty(),
            "I-106 双根因回归：四端点 ProfileSummary 必须保真 isHostDefault/hostApiRemnants，违规 {} 项：{}",
            violations.len(),
            violations.join(" | ")
        );
    }

    // 028 S2 ①：Codex & Pi API 卡 enabledModels 双向增删同步——PUT /runtime-settings
    // 以 enabledModels 为权威（保留 1 个、删掉 1 个、新增 1 个，新模型设 "max"）：
    // DB encrypted_payload 字节不变；GET /profiles/{id} 的 codexModelConfigs /
    // piModelConfigs 精确投影（原扩展字段保留、新条目补标准对象、已删条目消失）；
    // 已激活卡宿主机 agent-panel-model-catalog.json / models.json 同步增删且
    // apiKey / auth.json 未变。
    #[tokio::test]
    async fn codex_and_pi_api_card_enabled_models_bidirectional_sync() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();
        let home = tmp.path().join("home");

        // Codex 卡：2 个模型（m-keep 带扩展字段，m-drop-1 待删）+ 独立默认模型。
        let codex_create = json!({
            "agent": "codex",
            "name": "Codex Enabled",
            "apiKey": "sk-codex-enabled-01",
            "baseUrl": "https://codex-relay.test/v1",
            "model": "m-default",
            "providerOptions": {
                "codexModelConfigs": "[{\"id\":\"m-keep\",\"displayName\":\"Keep Model\",\"contextWindow\":400000,\"input\":[\"text\",\"image\"]},{\"id\":\"m-drop-1\",\"contextWindow\":100000}]"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&codex_create),
        )
        .await;
        assert_eq!(code, 201, "codex create failed: {body}");
        assert!(!body.contains("sk-codex-enabled-01"));
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let codex_pid = created["id"].as_str().unwrap().to_string();
        // 创建即提取：enabledModels = configs 顺序 + 回落默认模型。
        let enabled_ids: Vec<&str> = created["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(enabled_ids, vec!["m-keep", "m-drop-1", "m-default"]);

        // Pi 卡：同样 2 个模型（pi-keep 带 compat/maxTokens，pi-drop-1 待删）。
        let pi_create = json!({
            "agent": "pi",
            "name": "Pi Enabled",
            "apiKey": "sk-pi-enabled-0001",
            "baseUrl": "https://pi-relay.test/v1",
            "model": "pi-default",
            "providerOptions": {
                "piModelConfigs": "[{\"id\":\"pi-keep\",\"name\":\"Pi Keep\",\"compat\":{\"skipCheck\":true},\"maxTokens\":8192},{\"id\":\"pi-drop-1\",\"name\":\"Pi Drop\"}]"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&pi_create),
        )
        .await;
        assert_eq!(code, 201, "pi create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pi_pid = created["id"].as_str().unwrap().to_string();
        let enabled_ids: Vec<&str> = created["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(enabled_ids, vec!["pi-keep", "pi-drop-1", "pi-default"]);

        // 激活两张卡（各自 agent 的 active default）：D-021 —— Codex ApiKey 卡
        // 统一写入唯一共享副本目录 accounts/codex/account-api（宿主 ~/.codex 零
        // 触碰）；pi 非 D-021 平台，仍沿既有宿主鉴权通道创建。
        for pid in [&codex_pid, &pi_pid] {
            let (code, body) = http_req(
                addr,
                "POST",
                &format!("/api/v1/profiles/{pid}/activate"),
                Some("top-secret"),
                None,
            )
            .await;
            assert_eq!(code, 200, "activate {pid} failed: {body}");
        }
        let codex_shared_dir = state
            .config
            .data_dir
            .join("codex-accounts")
            .join("account-api");
        assert!(
            codex_shared_dir.join("auth.json").is_file(),
            "Codex ApiKey 激活必须写入共享副本目录 auth.json"
        );
        assert!(
            !home.join(".codex").exists() || fs::read_dir(home.join(".codex")).unwrap().count() == 0,
            "宿主 ~/.codex 绝不被 Codex ApiKey 卡激活写入"
        );

        // 快照：encrypted_payload 字节 + auth.json 字节。
        let codex_payload_before = db_assert
            .get_profile(&codex_pid)
            .unwrap()
            .unwrap()
            .encrypted_payload;
        let pi_payload_before = db_assert
            .get_profile(&pi_pid)
            .unwrap()
            .unwrap()
            .encrypted_payload;
        let codex_auth_before = fs::read(codex_shared_dir.join("auth.json")).unwrap();
        let pi_auth_before = fs::read(home.join(".pi/agent/auth.json")).unwrap();

        // PUT /runtime-settings：传入 3 个模型 = 保留 m-keep（+默认 m-default）、
        // 删掉 m-drop-1、新增 m-new，并给新模型设 "max" 思考等级。
        let codex_put = json!({
            "defaultModel": "m-default",
            "enabledModels": [
                {"id": "m-default", "contextWindow": 128000},
                {"id": "m-keep"},
                {"id": "m-new", "name": "New Model", "contextWindow": 256000,
                 "reasoningLevels": ["low", "medium", "high", "xhigh", "max"]}
            ],
            "modelThinkingLevels": {"m-new": "max"}
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{codex_pid}/runtime-settings"),
            Some("top-secret"),
            Some(&codex_put),
        )
        .await;
        assert_eq!(code, 200, "codex put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        let put_ids: Vec<&str> = put["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(put_ids, vec!["m-default", "m-keep", "m-new"]);

        // Pi PUT：保留 pi-keep（+默认 pi-default）、删掉 pi-drop-1、新增 pi-new。
        let pi_put = json!({
            "defaultModel": "pi-default",
            "enabledModels": [
                {"id": "pi-default"},
                {"id": "pi-keep"},
                {"id": "pi-new", "name": "Pi New", "contextWindow": 200000}
            ]
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pi_pid}/runtime-settings"),
            Some("top-secret"),
            Some(&pi_put),
        )
        .await;
        assert_eq!(code, 200, "pi put failed: {body}");

        // ① AT2 红线：两张卡的 encrypted_payload 字节完全不变。
        assert_eq!(
            db_assert.get_profile(&codex_pid).unwrap().unwrap().encrypted_payload,
            codex_payload_before
        );
        assert_eq!(
            db_assert.get_profile(&pi_pid).unwrap().unwrap().encrypted_payload,
            pi_payload_before
        );

        // ② GET /profiles/{id}：codexModelConfigs 精确投影——保留条目原对象、
        // 新增条目补标准对象（m-new 带 max 档位）、已删条目消失。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{codex_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "codex detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        let configs: serde_json::Value = serde_json::from_str(
            detail["providerOptions"]["codexModelConfigs"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(
            configs,
            json!([
                {"id": "m-default", "contextWindow": 128000},
                {"id": "m-keep", "displayName": "Keep Model", "contextWindow": 400000,
                 "input": ["text", "image"]},
                {"id": "m-new", "displayName": "New Model", "contextWindow": 256000,
                 "reasoningLevels": ["low", "medium", "high", "xhigh", "max"],
                 "defaultReasoningLevel": "max"}
            ])
        );

        // Pi 视图：pi-keep 原扩展字段（compat/maxTokens）未丢，pi-drop-1 消失。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pi_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "pi detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        let configs: serde_json::Value = serde_json::from_str(
            detail["providerOptions"]["piModelConfigs"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(
            configs,
            json!([
                {"id": "pi-default", "name": "pi-default", "reasoning": true,
                 "input": ["text"]},
                {"id": "pi-keep", "name": "Pi Keep", "compat": {"skipCheck": true},
                 "maxTokens": 8192},
                {"id": "pi-new", "name": "Pi New", "reasoning": true,
                 "input": ["text"], "contextWindow": 200000}
            ])
        );

        // GET /runtime-settings：ApiKey 卡的 availableModels = 持久化快照。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{codex_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "codex runtime-settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ids: Vec<&str> = got["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["m-default", "m-keep", "m-new"]);

        // ③ 已激活：Codex 共享副本目录 catalog 同步增删（m-keep 原条目字段保留、
        // m-new 补 canonical 条目并带 max 档位、m-drop-1 消失），auth.json 未变。
        let catalog: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(codex_shared_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        let slugs: Vec<&str> = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["slug"].as_str().unwrap())
            .collect();
        assert_eq!(slugs, vec!["m-default", "m-keep", "m-new"]);
        let keep = &catalog["models"][1];
        assert_eq!(keep["display_name"], "Keep Model");
        assert_eq!(keep["context_window"], 400_000);
        assert_eq!(keep["input_modalities"], json!(["text", "image"]));
        assert_eq!(catalog["models"][2]["default_reasoning_level"], "max");
        assert_eq!(fs::read(codex_shared_dir.join("auth.json")).unwrap(), codex_auth_before);

        // D-155: Pi 宿主 models.json 与 auth.json 不被 enabledModels 同步改写。
        let models_json: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.join(".pi/agent/models.json")).unwrap(),
        )
        .unwrap();
        let provider = &models_json["providers"]["custom"];
        let keep = &provider["models"][1];
        assert_eq!(keep["compat"]["skipCheck"], true);
        assert_eq!(keep["maxTokens"], 8192);
        assert_eq!(provider["apiKey"], "sk-pi-enabled-0001");
        assert_eq!(provider["baseUrl"], "https://pi-relay.test/v1");
        assert_eq!(fs::read(home.join(".pi/agent/auth.json")).unwrap(), pi_auth_before);
    }

    // Stage-029 S1：多平台 API 卡同步矩阵——视图投影键与前端
    // ProfileFormModal `subagentFieldFor` 逐键一致（Pi/OMP=subagentModel、
    // OpenCode=opencodeSubagentModel、Grok=grokSubagentModel、
    // Claude=claudeSubagentModel），旧别名 piSubagentModel / 通用键漂移零残留；
    // Stage-049（C033-A）：opencode 收口为官方鉴权（ApiKey 建卡 400）——
    // 其 HTTP 腿的「子代理键漂移」覆盖下沉为 extract/overlay 纯函数断言。
    // PUT /runtime-settings 零碰 encrypted_payload；GET /profiles/{id} 的
    // model 与 providerOptions 完全同步；Claude autoCompactEnabled 写顶层
    // bool 并清理遗留 env.DISABLE_AUTO_COMPACT，鉴权文件全程零触碰。
    #[tokio::test]
    async fn multi_platform_api_card_subagent_and_model_sync_has_no_key_drift() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude").join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"jwt-keep"}}"#,
        )
        .unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"keep@test"}}"#,
        )
        .unwrap();
        let stamp = |p: &std::path::Path| {
            let bytes = fs::read(p).unwrap_or_default();
            let mtime = fs::metadata(p).ok().and_then(|m| m.modified().ok());
            (bytes, mtime)
        };

        // 三张 API 卡：Pi 带旧别名 piSubagentModel，Grok / Claude 干净建卡
        // （stage-049：opencode ApiKey 建卡必须 400，见下方回归固化断言）。
        let mut pids: HashMap<&str, String> = HashMap::new();
        for (agent, name, key, base_url, model, options) in [
            (
                "pi",
                "Pi Drift",
                "sk-pi-drift-00000001",
                "https://pi.test/v1",
                "pi-default-model",
                json!({"piSubagentModel": "stale-pi-alias"}),
            ),
            (
                "grok",
                "Grok Drift",
                "tk-grok-drift-0000001",
                "https://grok.test/v1",
                "grok-default-model",
                json!({}),
            ),
            (
                "claude",
                "Claude Drift",
                "sk-ant-drift-000001",
                "https://relay.test",
                "claude-sonnet-4-5",
                json!({}),
            ),
        ] {
            let mut create_val = json!({
                "agent": agent,
                "name": name,
                "apiKey": key,
                "baseUrl": base_url,
                "model": model,
                "providerOptions": options,
            });
            // Stage 165 C928：Grok ApiKey 卡运行配置只写自身独立副本目录，
            // 建卡时预埋副本目录指针（与 Kimi 往返测试同口径）。
            if agent == "grok" {
                let replica_dir = state
                    .config
                    .data_dir
                    .join("accounts")
                    .join("grok")
                    .join("account-c928");
                fs::create_dir_all(&replica_dir).unwrap();
                create_val["extraEnv"] =
                    json!({ "PANEL_ACCOUNT_DIR": replica_dir.display().to_string() });
            }
            let create = create_val.to_string();
            let (code, body) =
                http_req(addr, "POST", "/api/v1/profiles", Some("top-secret"), Some(&create)).await;
            assert_eq!(code, 201, "create {agent} failed: {body}");
            assert!(!body.contains(key), "{agent} leaked apiKey");
            let created: serde_json::Value = serde_json::from_str(&body).unwrap();
            // 创建即提取：Pi 读旧别名（extract 侧双读保留）。
            if agent == "pi" {
                assert_eq!(
                    created["runtimeSettings"]["subagentModel"],
                    "stale-pi-alias"
                );
            }
            pids.insert(agent, created["id"].as_str().unwrap().to_string());
        }
        let pi_pid = pids.get("pi").unwrap().clone();
        let grok_pid = pids.get("grok").unwrap().clone();
        let claude_pid = pids.get("claude").unwrap().clone();

        let payload_before: HashMap<String, Vec<u8>> = ["pi", "grok", "claude"]
            .iter()
            .map(|a| {
                (
                    a.to_string(),
                    db_assert
                        .get_profile(pids.get(a).unwrap())
                        .unwrap()
                        .unwrap()
                        .encrypted_payload,
                )
            })
            .collect();

        // ① 建卡后首读（PUT 前）：视图已无键漂移。
        for (agent, want_key, want_val) in [("pi", "subagentModel", "stale-pi-alias")] {
            let pid = pids.get(agent).unwrap();
            let (code, body) = http_req(
                addr,
                "GET",
                &format!("/api/v1/profiles/{pid}"),
                Some("top-secret"),
                None,
            )
            .await;
            assert_eq!(code, 200, "{agent} detail failed: {body}");
            let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(detail["providerOptions"][want_key], want_val, "{agent}");
            assert!(
                detail["providerOptions"].get("piSubagentModel").is_none(),
                "{agent} legacy alias leaked: {detail}"
            );
        }

        // ② Pi Some 分支：写入前端读取键 subagentModel，旧别名与清位标记不残留。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pi_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"pi-default-2","subagentModel":"pi-sub-new"}"#),
        )
        .await;
        assert_eq!(code, 200, "pi put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(put["model"], "pi-default-2");
        assert_eq!(put["runtimeSettings"]["subagentModel"], "pi-sub-new");
        assert_eq!(
            db_assert.get_profile(&pi_pid).unwrap().unwrap().encrypted_payload,
            payload_before.get("pi").unwrap().as_slice(),
        );
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pi_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "pi detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "pi-default-2");
        assert_eq!(detail["providerOptions"]["subagentModel"], "pi-sub-new");
        assert!(detail["providerOptions"].get("piSubagentModel").is_none());
        assert!(detail["providerOptions"].get("subagentModelClear").is_none());

        // ③ Pi None 分支：清空后通用键与旧别名一并消失，主模型仍同步。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pi_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"pi-default-2"}"#),
        )
        .await;
        assert_eq!(code, 200, "pi clear put failed: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pi_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "pi detail after clear failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "pi-default-2");
        assert!(detail["providerOptions"].get("subagentModel").is_none());
        assert!(detail["providerOptions"].get("piSubagentModel").is_none());

        // ④ Stage-049（C033-A）：opencode 收口为官方鉴权 —— ApiKey 建卡必须 400
        //    （回归固化，对应语义：models.rs supports_api_preset(Opencode)=false）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(
                r#"{"agent":"opencode","name":"Oc Drift","apiKey":"sk-oc-drift-00000001","baseUrl":"https://oc.test/v1","model":"oc-default-model","providerOptions":{"subagentModel":"stale-generic"}}"#,
            ),
        )
        .await;
        assert_eq!(code, 400, "opencode ApiKey 建卡必须被拒: {body}");
        assert!(body.contains("仅支持官方鉴权"), "拒绝文案: {body}");

        // ④' 原opencode HTTP 腿承载的「子代理键漂移」覆盖下沉为纯函数断言
        //    （ApiKey 卡已不可建，extract/overlay 语义零改动）：
        //    ①extract 侧：通用键 subagentModel 仍被提取（漂移零残留语义不变）；
        //    ②overlay 侧：Some 写平台键 opencodeSubagentModel，通用键/清位标记
        //    不残留，主模型单源同步。
        {
            let mut provider_options = HashMap::new();
            provider_options.insert("subagentModel".to_string(), "stale-generic".to_string());
            let payload = SecretPayload {
                api_key: Some("sk-oc-drift-00000001".into()),
                provider_options,
                ..Default::default()
            };
            let extracted = crate::api::profiles::extract_runtime_settings_from_payload(
                AgentKind::Opencode,
                &payload,
            );
            assert_eq!(extracted.subagent_model.as_deref(), Some("stale-generic"));

            let mut view_options = HashMap::new();
            view_options.insert("subagentModel".to_string(), "stale-generic".to_string());
            let mut view_model: Option<String> = Some("oc-default-model".to_string());
            let rt = ProfileRuntimeSettings {
                default_model: Some("oc-default-2".into()),
                subagent_model: Some("oc-sub-new".into()),
                ..Default::default()
            };
            crate::api::profiles::apply_runtime_settings_overlay_to_api_view(
                AgentKind::Opencode,
                &rt,
                &mut view_model,
                &mut view_options,
            );
            assert_eq!(view_model.as_deref(), Some("oc-default-2"));
            assert_eq!(
                view_options
                    .get("opencodeSubagentModel")
                    .map(String::as_str),
                Some("oc-sub-new")
            );
            assert!(!view_options.contains_key("subagentModel"));
            assert!(!view_options.contains_key("subagentModelClear"));
            assert!(!view_options.contains_key("piSubagentModel"));
        }

        // ⑤ Grok：Some 写 grokSubagentModel；None 清空后平台键与通用键都消失。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{grok_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"grok-default-2","subagentModel":"grok-sub-new"}"#),
        )
        .await;
        assert_eq!(code, 200, "grok put failed: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{grok_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "grok detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "grok-default-model");
        assert_eq!(detail["providerOptions"]["grokSubagentModel"], "grok-sub-new");
        assert!(detail["providerOptions"].get("subagentModel").is_none());

        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{grok_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"grok-default-2"}"#),
        )
        .await;
        assert_eq!(code, 200, "grok clear put failed: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{grok_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "grok detail after clear failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "grok-default-model");
        assert!(detail["providerOptions"].get("grokSubagentModel").is_none());
        assert!(detail["providerOptions"].get("subagentModel").is_none());
        assert!(detail["providerOptions"].get("piSubagentModel").is_none());

        // ⑥ Claude：激活后 autoCompactEnabled=false 写顶层 bool，并清理遗留
        // env.DISABLE_AUTO_COMPACT（D-021：ApiKey 卡激活/PUT 统一写入唯一共享
        // 副本目录 account-api/settings.json，宿主 .claude/ 与 .claude.json 零触碰）。
        let creds_before = stamp(&home.join(".claude/.credentials.json"));
        let claude_json_before = stamp(&home.join(".claude.json"));
        let shared_api_settings = state
            .config
            .data_dir
            .join("claude-accounts")
            .join("account-api")
            .join("settings.json");
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "claude activate failed: {body}");
        assert!(
            !home.join(".claude/settings.json").exists(),
            "ApiKey 激活绝不创建宿主 settings.json"
        );

        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{claude_pid}/runtime-settings"),
            Some("top-secret"),
            Some(
                r#"{"defaultModel":"claude-sonnet-4-5","subagentModel":"claude-haiku-4-5","autoCompactEnabled":false}"#,
            ),
        )
        .await;
        assert_eq!(code, 200, "claude put failed: {body}");
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(&shared_api_settings).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["autoCompactEnabled"], false);
        assert!(settings["env"].get("DISABLE_AUTO_COMPACT").is_none());
        assert_eq!(settings["env"]["ANTHROPIC_MODEL"], "claude-sonnet-4-5");
        assert_eq!(settings["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-haiku-4-5");
        assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "sk-ant-drift-000001");

        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{claude_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "claude detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "claude-sonnet-4-5");
        assert_eq!(
            detail["providerOptions"]["claudeSubagentModel"],
            "claude-haiku-4-5"
        );
        assert!(detail["providerOptions"].get("subagentModel").is_none());
        assert!(detail["providerOptions"].get("piSubagentModel").is_none());

        // 088 S8 / D2.2：claude.toml compact_toggle support = full。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{claude_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "claude runtime-settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["capabilities"]["supportsAutoCompactToggle"], true);
        assert_eq!(got["runtimeSettings"]["autoCompactEnabled"], false);

        // Some(true) → 顶层 bool 翻转，其余 env 键不动。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{claude_pid}/runtime-settings"),
            Some("top-secret"),
            Some(
                r#"{"defaultModel":"claude-sonnet-4-5","subagentModel":"claude-haiku-4-5","autoCompactEnabled":true}"#,
            ),
        )
        .await;
        assert_eq!(code, 200, "claude put on failed: {body}");
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(&shared_api_settings).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["autoCompactEnabled"], true);
        assert!(settings["env"].get("DISABLE_AUTO_COMPACT").is_none());
        assert_eq!(settings["env"]["ANTHROPIC_MODEL"], "claude-sonnet-4-5");

        // 缺省（None）→ 顶层用户值保留，遗留 env 仍保持移除。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{claude_pid}/runtime-settings"),
            Some("top-secret"),
            Some(
                r#"{"defaultModel":"claude-sonnet-4-5","subagentModel":"claude-haiku-4-5"}"#,
            ),
        )
        .await;
        assert_eq!(code, 200, "claude put unset failed: {body}");
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(&shared_api_settings).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["autoCompactEnabled"], true);
        assert!(settings["env"].get("DISABLE_AUTO_COMPACT").is_none());

        // ⑦ 终态红线：三张卡 encrypted_payload 字节不变；鉴权文件零触碰
        // （D-021 加强：宿主 settings.json 全程未被创建）。
        for agent in ["pi", "grok", "claude"] {
            assert_eq!(
                db_assert
                    .get_profile(pids.get(agent).unwrap())
                    .unwrap()
                    .unwrap()
                    .encrypted_payload,
                payload_before.get(agent).unwrap().as_slice(),
                "{agent} encrypted_payload drifted"
            );
        }
        assert_eq!(creds_before, stamp(&home.join(".claude/.credentials.json")));
        assert_eq!(claude_json_before, stamp(&home.join(".claude.json")));
        assert!(!home.join(".claude/settings.json").exists());
    }

    // D3 后逐模型 max 非法：合法 high 落盘且映射槽位零触碰；API 卡 PUT 携带
    // enabledModels 也被忽略/清空（不持久化），GET /profiles/{id} 的 4 个映射
    // 槽位与 settings.json 的槽位 env 完全未变；max PUT 必须 400 且不改盘。
    #[tokio::test]
    async fn claude_api_card_per_model_high_effort_keeps_four_slots_and_rejects_max() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();
        let home = tmp.path().join("home");

        let create_body = json!({
            "agent": "claude",
            "name": "Claude Slots",
            "apiKey": "sk-claude-slots-01",
            "baseUrl": "https://claude-relay.test",
            "model": "claude-sonnet-4-5",
            "providerOptions": {
                "claudeHaikuModel": "haiku-a",
                "claudeSonnetModel": "sonnet-a",
                "claudeOpusModel": "opus-a",
                "claudeFableModel": "fable-a"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&create_body),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        // Claude 不参与 enabledModels 同步：创建响应不带该键。
        assert!(created["runtimeSettings"].get("enabledModels").is_none());

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate failed: {body}");

        let payload_before = db_assert
            .get_profile(&pid)
            .unwrap()
            .unwrap()
            .encrypted_payload;

        // PUT：额外模型 glm-4.7 设为合法 "high"；同时携带 enabledModels，Claude
        // 必须忽略并清空（绝不持久化无意义的快照）。
        let put_body = r#"{"defaultModel":"claude-sonnet-4-5","modelThinkingLevels":{"glm-4.7":"high"},"enabledModels":[{"id":"glm-4.7"}]}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            put["runtimeSettings"]["modelThinkingLevels"]["glm-4.7"],
            "high"
        );
        assert!(put["runtimeSettings"].get("enabledModels").is_none());

        // 共享副本目录 settings.json（D-021）：逐模型 high 落盘；4 槽位 env 与
        // 激活时完全一致；宿主 ~/.claude 零触碰（无 settings.json 创建）。
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(
                state
                    .config
                    .data_dir
                    .join("claude-accounts")
                    .join("account-api")
                    .join("settings.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(settings["modelSettings"]["glm-4.7"]["effortLevel"], "high");
        assert_eq!(settings["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "haiku-a");
        assert_eq!(settings["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL"], "sonnet-a");
        assert_eq!(settings["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL"], "opus-a");
        assert_eq!(settings["env"]["ANTHROPIC_DEFAULT_FABLE_MODEL"], "fable-a");
        assert!(!home.join(".claude/settings.json").exists(), "宿主 settings.json 绝不被创建");

        // AT2：密文字节不变；GET /profiles/{id}：4 个映射槽位完全未变；
        // GET /runtime-settings：存储里没有 enabledModels。
        assert_eq!(
            db_assert.get_profile(&pid).unwrap().unwrap().encrypted_payload,
            payload_before
        );
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["providerOptions"]["claudeHaikuModel"], "haiku-a");
        assert_eq!(detail["providerOptions"]["claudeSonnetModel"], "sonnet-a");
        assert_eq!(detail["providerOptions"]["claudeOpusModel"], "opus-a");
        assert_eq!(detail["providerOptions"]["claudeFableModel"], "fable-a");

        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "runtime-settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            got["runtimeSettings"]["modelThinkingLevels"]["glm-4.7"],
            "high"
        );
        assert!(got["runtimeSettings"].get("enabledModels").is_none());

        // D3：逐模型 max 不再是合法档位；PUT 必须 400 且不改动已落盘配置。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"modelThinkingLevels":{"glm-4.7":"max"}}"#),
        )
        .await;
        assert_eq!(code, 400, "per-model max must be rejected: {body}");
        let settings_after: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(
                state
                    .config
                    .data_dir
                    .join("claude-accounts")
                    .join("account-api")
                    .join("settings.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            settings_after["modelSettings"]["glm-4.7"]["effortLevel"],
            "high"
        );
    }

    // 030 S1 R1/R2：API 卡「清空不复活」——PUT /runtime-settings 空配置与
    // PUT /profiles 表单清空都落 `{}`（而非 NULL），list/get 的
    // `runtime_settings.is_none()` 惰性回填门自然短路，旧 payload（仍携
    // gpt-5.1-codex/high）不再把清空值复活；密文字节全程不动（AT2）。
    #[tokio::test]
    async fn api_card_empty_runtime_settings_persist_curly_and_never_resurrect() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();

        let create_body = json!({
            "agent": "codex",
            "name": "Empty Curly",
            "apiKey": "sk-curly-0001",
            "model": "gpt-5.1-codex",
            "providerOptions": {"codexReasoningEffort": "high"}
        })
        .to_string();
        let (code, body) =
            http_req(addr, "POST", "/api/v1/profiles", Some("top-secret"), Some(&create_body)).await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["runtimeSettings"]["defaultModel"], "gpt-5.1-codex");

        let payload_before =
            db_assert.get_profile(&pid).unwrap().unwrap().encrypted_payload;

        // R1 ①：PUT /runtime-settings 空对象 → 落 `{}` 而非 NULL，响应仍带
        // runtimeSettings 键。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some("{}"),
        )
        .await;
        assert_eq!(code, 200, "empty put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(put["runtimeSettings"].is_object(), "empty write keeps the key: {put}");
        assert!(put["runtimeSettings"]["defaultModel"].is_null());
        let row = db_assert.get_profile(&pid).unwrap().unwrap();
        assert_eq!(
            row.summary.runtime_settings,
            Some(ProfileRuntimeSettings::default())
        );
        assert_eq!(
            db_assert.get_profile(&pid).unwrap().unwrap().encrypted_payload,
            payload_before
        );

        // R1 ②：清空不复活——list / runtime-settings 读到的仍是 `{}`，
        // 惰性回填门不再被 payload 里的旧表单值触发。
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200, "list failed: {body}");
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let listed = list
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pid.as_str())
            .expect("created profile listed")
            .clone();
        assert!(listed["runtimeSettings"].is_object());
        assert!(listed["runtimeSettings"]["defaultModel"].is_null());
        assert!(listed["runtimeSettings"]["defaultThinkingLevel"].is_null());
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "get failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(got["runtimeSettings"]["defaultModel"].is_null());

        // R2：PUT /profiles 表单清空（model + providerOptions 全空）→
        // merged 为空也无条件写 `Some({})`，响应与落库一致。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(r#"{"model":"","providerOptions":{}}"#),
        )
        .await;
        assert_eq!(code, 200, "form clear failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            updated["runtimeSettings"].is_object(),
            "form-cleared card keeps runtimeSettings: {updated}"
        );
        assert!(updated["runtimeSettings"]["defaultModel"].is_null());
        let row = db_assert.get_profile(&pid).unwrap().unwrap();
        assert_eq!(
            row.summary.runtime_settings,
            Some(ProfileRuntimeSettings::default())
        );
        assert!(row.summary.model.is_none());
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let listed = list
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pid.as_str())
            .expect("listed after form clear");
        assert!(listed["runtimeSettings"].is_object());
        assert!(listed["runtimeSettings"]["defaultModel"].is_null());
    }

    // 030 S1 R3（I-300 新口径）：`claudeAutoCompactWindowClear=true` 经
    // PUT /profiles 不再触碰 runtimeSettings 持久化窗口（窗口保持原值，
    // 视图按 runtime 投影回显），临时键在落盘前仍剔除（密文 payload
    // 不含）、视图也永不回显；真正清除窗口走 PUT /runtime-settings。
    #[tokio::test]
    async fn claude_compact_clear_flag_clears_window_and_never_persists() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();

        let create_body = json!({
            "agent": "claude",
            "name": "Compact Clear",
            "apiKey": "sk-clr-0001",
            "model": "glm-5.4",
            "providerOptions": {
                "claudeAutoCompactWindow": "600000",
                "claudeSubagentModel": "claude-haiku-4-5"
            }
        })
        .to_string();
        let (code, body) =
            http_req(addr, "POST", "/api/v1/profiles", Some("top-secret"), Some(&create_body)).await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["runtimeSettings"]["autoCompactTriggerTokens"], 600_000);

        // ① 仅清除标记（无窗口值键）经 PUT /profiles → 不清 runtime 窗口。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(r#"{"providerOptions":{"claudeAutoCompactWindowClear":"true"}}"#),
        )
        .await;
        assert_eq!(code, 200, "clear put failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(updated["runtimeSettings"]["autoCompactTriggerTokens"], 600_000);

        // 临时键不落盘：解密 payload 直查 provider_options。
        let payload: SecretPayload = {
            let row = db_assert.get_profile(&pid).unwrap().unwrap();
            let encoded = std::str::from_utf8(&row.encrypted_payload).unwrap();
            state.crypto.decrypt_json(encoded).unwrap()
        };
        assert!(!payload
            .provider_options
            .contains_key("claudeAutoCompactWindowClear"));

        // 视图永不回显清除标记；窗口仍按未被触碰的 runtimeSettings 投影回显。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            detail["providerOptions"]["claudeAutoCompactWindow"],
            "600000"
        );
        assert!(detail["providerOptions"]
            .get("claudeAutoCompactWindowClear")
            .is_none());

        // ② 窗口值与清除标记同现经 PUT /profiles → 仍不清 runtime 窗口。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(
                r#"{"providerOptions":{"claudeAutoCompactWindow":"600000","claudeAutoCompactWindowClear":"true"}}"#,
            ),
        )
        .await;
        assert_eq!(code, 200, "clear-beats-value put failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(updated["runtimeSettings"]["autoCompactTriggerTokens"], 600_000);
        let payload: SecretPayload = {
            let row = db_assert.get_profile(&pid).unwrap().unwrap();
            let encoded = std::str::from_utf8(&row.encrypted_payload).unwrap();
            state.crypto.decrypt_json(encoded).unwrap()
        };
        assert!(!payload
            .provider_options
            .contains_key("claudeAutoCompactWindowClear"));

        // ③ 无标记地携带低于下限（100000）的窗口经 PUT /profiles →
        // 不触碰 runtimeSettings，窗口保持原值。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(r#"{"providerOptions":{"claudeAutoCompactWindow":"50000"}}"#),
        )
        .await;
        assert_eq!(code, 200, "below-floor put failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(updated["runtimeSettings"]["autoCompactTriggerTokens"], 600_000);

        // ④ 清除窗口走 PUT /runtime-settings：空配置落盘后窗口为空，
        // 且临时清除标记仍不落盘、不经此通道复活。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some("{}"),
        )
        .await;
        assert_eq!(code, 200, "runtime-settings clear failed: {body}");
        let cleared: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(cleared["runtimeSettings"]["autoCompactTriggerTokens"].is_null());
        let payload: SecretPayload = {
            let row = db_assert.get_profile(&pid).unwrap().unwrap();
            let encoded = std::str::from_utf8(&row.encrypted_payload).unwrap();
            state.crypto.decrypt_json(encoded).unwrap()
        };
        assert!(!payload
            .provider_options
            .contains_key("claudeAutoCompactWindowClear"));
    }

    // 030 S1 R4/Y1：表单管辖平台的 ApiKey 卡——主模型缺席 `enabledModels`
    // 时自动补齐到列表尾部（id 不区分大小写去重）；`Some([])` 且无主模型
    // 直接 400，既有配置不被破坏；空列表 + 主模型则被自动补齐救回。
    #[tokio::test]
    async fn default_model_autojoins_enabled_models_and_empty_list_is_400() {
        let tmp = tempdir().unwrap();
        let (addr, _state) = s2_test_app(&tmp).await;

        let create_body = json!({
            "agent": "codex",
            "name": "Auto Join",
            "apiKey": "sk-auto-0001",
            "model": "gpt-5.1-codex",
            "providerOptions": {
                "codexModelConfigs": "[{\"id\":\"keep-1\",\"defaultReasoningLevel\":\"low\"}]"
            }
        })
        .to_string();
        let (code, body) =
            http_req(addr, "POST", "/api/v1/profiles", Some("top-secret"), Some(&create_body)).await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();

        // R4：主模型缺席 → 自动补齐到列表尾部（最小条目：仅 id）。
        let put_body = json!({
            "defaultModel": "brand-new-model",
            "enabledModels": [{"id": "keep-1", "name": "Keep"}]
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(&put_body),
        )
        .await;
        assert_eq!(code, 200, "auto-join put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ids: Vec<&str> = put["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["keep-1", "brand-new-model"]);
        assert_eq!(
            put["runtimeSettings"]["enabledModels"][1],
            json!({"id": "brand-new-model"})
        );

        // R4：id 不区分大小写命中 → 不重复补齐。
        let put_body = json!({
            "defaultModel": "KEEP-1",
            "enabledModels": [{"id": "keep-1"}]
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(&put_body),
        )
        .await;
        assert_eq!(code, 200, "case-insensitive put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ids: Vec<&str> = put["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["keep-1"]);

        // Y1：`Some([])` 且无主模型 → 400，既有配置不被破坏。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"enabledModels":[]}"#),
        )
        .await;
        assert_eq!(code, 400, "empty list must be rejected: {body}");
        assert!(body.contains("请至少保留一个启用模型"), "400 message: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultModel"], "KEEP-1");
        let ids: Vec<&str> = got["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["keep-1"]);

        // Y1 对照：空列表 + 主模型 → 自动补齐救回，200 且列表 = [主模型]。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"m-auto","enabledModels":[]}"#),
        )
        .await;
        assert_eq!(code, 200, "empty list + default must heal: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ids: Vec<&str> = put["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["m-auto"]);
    }
    // ==================== Stage-049：Pi/OMP 全局运行配置 HTTP 集成 ====================

    /// 全局运行配置全链：非 pi/omp 400；提交即接入绝不创建/修改
    /// settings.json（字节+mtime）；GET 候选仅来自 activeProviders 且全限定
    /// id；refresh-models 零未生效厂商；PUT 超 10 → 400；合法 PUT 写
    /// settings.json 且 auth/models 字节+mtime 零触碰 + 备份产生；
    /// rotate-capabilities 严格消费全局配置；OMP 目录与 Pi 物理隔离空态。
    #[tokio::test]
    async fn global_runtime_settings_http_flow_create_attaches_and_never_touches_settings() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"defaultProvider":"zai-coding-cn","defaultModel":"glm-5.4","theme":"dark"}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("auth.json"),
            r#"{"zai-coding-cn":{"type":"api_key","key":"sk-old-zai"}}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://x","apiKey":"old","models":[{"id":"glm-5.4"},{"id":"glm-5.3"}]},"kimi-coding":{"baseUrl":"https://y","apiKey":"k","models":[{"id":"kimi-k3"}]}}}"#,
        )
        .unwrap();
        // I-072③ 端到端实证基座：Pi 1.6.0 真实同构 models-store.json（候选
        // 权威来源，顶层 provider map），与脏 models.json 并存 —— 自愈清掉
        // 宿主同厂商脏节点后，块②/④候选仍从 models-store.json 原样供给。
        fs::write(
            agent_dir.join("models-store.json"),
            r#"{
              "zai-coding-cn": {
                "checkedAt": 1, "etag": "e", "lastModified": 1,
                "models": [
                  {"id":"glm-5.4","name":"GLM 5.4","contextWindow":1048576},
                  {"id":"glm-5.3","name":"GLM 5.3","contextWindow":128000}
                ]
              },
              "kimi-coding": {
                "checkedAt": 2, "etag": "e2", "lastModified": 2,
                "models": [{"id":"kimi-k3","name":"Kimi K3","contextWindow":262144}]
              }
            }"#,
        )
        .unwrap();
        let stamp = |p: &std::path::Path| {
            let bytes = fs::read(p).unwrap();
            let mtime = fs::metadata(p).and_then(|m| m.modified()).ok();
            (bytes, mtime)
        };
        let settings_before = stamp(&agent_dir.join("settings.json"));

        // ① D4（088 S2）：omp 退出配置体系；其余非 pi agent（含未知串）→ 400。
        for bad in ["omp", "claude", "nonsense"] {
            let (code, _) = http_req(
                addr,
                "GET",
                &format!("/api/v1/agents/{bad}/global-runtime-settings"),
                Some("top-secret"),
                None,
            )
            .await;
            assert_eq!(code, 400, "agent={bad} 必须 400");
        }

        // ② 初始 GET：auth.json 仅 zai 生效 → activeProviders=[zai]；候选仅来自
        //    生效厂商（kimi 模型被过滤）且全限定 id；capabilities 同源；回显
        //    settings.json 但 enabledModels 绝不自动灌入。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/pi/global-runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["activeProviders"], json!(["zai-coding-cn"]));
        // D-155: settings.json 无 enabledModels 时 availableModels 严格为空（不兜底）。
        assert_eq!(
            got["availableModels"].as_array().unwrap().len(),
            0,
            "D-155 无 enabledModels 时为空: {got}"
        );
        assert_eq!(got["maxEnabledModels"].as_u64(), Some(10));
        assert_eq!(
            got["runtimeSettings"]["defaultModel"],
            "zai-coding-cn/glm-5.4"
        );
        assert_eq!(got["capabilities"]["supported"], true);
        assert!(
            got["runtimeSettings"].get("enabledModels").is_none()
                || got["runtimeSettings"]["enabledModels"].is_null(),
            "回显绝不自动灌入 enabledModels"
        );

        // ③ 提交即接入：创建 zai 卡 → auth.json 新键生效、piLiveEnabled=true、
        //    settings.json 字节+mtime 不动（红线）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"pi","name":"Zai Global","apiKey":"sk-zai-global-1","baseUrl":"https://open.bigmodel.cn/api/coding/paas/v4","providerOptions":{"piProviderId":"zai-coding-cn","piNativeBuiltin":"true"}}"#),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(created["piLiveEnabled"], true, "提交即接入：创建即生效");
        assert_eq!(
            stamp(&agent_dir.join("settings.json")),
            settings_before,
            "settings.json 绝不创建/修改"
        );
        let auth: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["zai-coding-cn"]["key"], "sk-zai-global-1");
        // I-072③ 端到端实证：原生内置零写门禁自愈清掉宿主 zai-coding-cn 脏
        // 节点，其它厂商（kimi-coding）节点原样保留。
        let models_after_create: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("models.json")).unwrap())
                .unwrap();
        assert!(
            models_after_create["providers"]
                .get("zai-coding-cn")
                .is_none(),
            "I-072③：自愈必须清掉宿主 zai-coding-cn 脏节点: {models_after_create}"
        );
        assert_eq!(
            models_after_create["providers"]["kimi-coding"]["baseUrl"], "https://y",
            "I-072③：其它厂商节点必须保留"
        );

        // ④ refresh-models：仅生效厂商（测试构建跳过 CLI 探测）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/agents/pi/global-runtime-settings/refresh-models",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(got["models"].as_array().unwrap().is_empty(), "D-155 无 enabledModels 时 refresh 返回空: {got}");

        // ⑤ PUT 超 10 → 400（提示先移除再添加）。
        let eleven: Vec<String> = (0..11)
            .map(|i| json!({"id": format!("zai-coding-cn/m-{i}")}).to_string())
            .collect();
        let over = format!(r#"{{"enabledModels":[{}]}}"#, eleven.join(","));
        let (code, body) = http_req(
            addr,
            "PUT",
            "/api/v1/agents/pi/global-runtime-settings",
            Some("top-secret"),
            Some(&over),
        )
        .await;
        assert_eq!(code, 400, "超 10 必须 400: {body}");

        // ⑥ 合法 PUT：settings.json 落盘（qualified 拆分 + 用户键保留），
        //    auth.json / models.json 字节+mtime 零触碰，备份产生。
        let auth_before = stamp(&agent_dir.join("auth.json"));
        let models_before = stamp(&agent_dir.join("models.json"));
        let put_body = r#"{"defaultModel":"zai-coding-cn/glm-5.4","defaultThinkingLevel":"high","modelThinkingLevels":{"zai-coding-cn/glm-5.4":"low"},"enabledModels":[{"id":"zai-coding-cn/glm-5.4","contextWindow":1048576}]}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            "/api/v1/agents/pi/global-runtime-settings",
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            put["runtimeSettings"]["defaultModel"],
            "zai-coding-cn/glm-5.4"
        );
        assert_eq!(put["activeProviders"], json!(["zai-coding-cn"]));
        let settings_after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings_after["defaultProvider"], "zai-coding-cn");
        assert_eq!(settings_after["defaultModel"], "glm-5.4");
        assert_eq!(settings_after["defaultThinkingLevel"], "high");
        assert_eq!(
            settings_after["modelThinkingLevels"]["zai-coding-cn/glm-5.4"],
            "low"
        );
        assert_eq!(settings_after["theme"], "dark", "用户自有键保留");
        assert_eq!(
            stamp(&agent_dir.join("auth.json")),
            auth_before,
            "PUT 绝不触碰 auth.json"
        );
        assert_eq!(
            stamp(&agent_dir.join("models.json")),
            models_before,
            "PUT 绝不触碰 models.json"
        );
        assert!(
            state
                .db
                .list_backups()
                .unwrap()
                .iter()
                .any(|b| b.reason == "global-runtime-settings"),
            "PUT 沿 activate 范式产生备份"
        );

        // ⑦ GET 回读已保存全局配置（含 enabledModels）。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/pi/global-runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert_eq!(
            got["runtimeSettings"]["enabledModels"][0]["id"],
            "zai-coding-cn/glm-5.4"
        );

        // ⑧ rotate-capabilities 严格消费全局配置（HTTP 端到端）。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pi = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "pi")
            .expect("生效卡在 → Pi 在响应中");
        assert_eq!(pi["models"][0]["id"], "zai-coding-cn/glm-5.4");
        assert_eq!(pi["defaultModel"], "zai-coding-cn/glm-5.4");
        assert_eq!(pi["defaultEffort"], "high");
        assert_eq!(pi["models"][0]["defaultEffort"], "low");

        // ⑨ D4（088 S2）：omp 已退出配置体系，全局运行配置入口一律 400。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/omp/global-runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 400, "{body}");
        assert!(
            body.contains("omp 已退出配置体系"),
            "omp rejection must carry the D4 reason: {body}"
        );
    }

    /// I-237 端到端：已挂载生效的 Pi 共存卡仅改模型（PUT 不传/不改
    /// apiKey）→ 共存通道实时把新模型落盘 `models.json`，免移除重挂，
    /// 且 `settings.json` 字节+mtime 零变化（硬红线）。
    #[tokio::test]
    async fn i237_live_pi_coexist_card_model_only_update_syncs_models_json_without_touching_settings()
    {
        let tmp = tempdir().unwrap();
        let (addr, _state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        let settings_path = agent_dir.join("settings.json");
        fs::write(
            &settings_path,
            r#"{"defaultProvider":"opencode-go","defaultModel":"glm-5","theme":"dark"}"#,
        )
        .unwrap();
        let stamp = |p: &std::path::Path| {
            let bytes = fs::read(p).unwrap();
            let mtime = fs::metadata(p).and_then(|m| m.modified()).ok();
            (bytes, mtime)
        };
        let settings_before = stamp(&settings_path);

        let create_body = json!({
            "agent": "pi",
            "name": "OCG I-237",
            "apiKey": "sk-ocg-i237",
            "baseUrl": "https://opencode.ai/zen/go/v1",
            "model": "glm-5",
            "providerOptions": {
                "piProviderId": "opencode-go",
                "piModelConfigs": "[{\"id\":\"glm-5\"}]"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&create_body),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(created["piLiveEnabled"], true, "创建即挂载生效: {created}");
        let pid = created["id"].as_str().unwrap().to_string();
        assert_eq!(
            stamp(&settings_path),
            settings_before,
            "创建绝不触碰 settings.json"
        );

        // 仅新增自定义模型到 piModelConfigs（请求体不传/不改 apiKey）。
        let put_body = json!({
            "providerOptions": {
                "piProviderId": "opencode-go",
                "piModelConfigs": "[{\"id\":\"glm-5\"},{\"id\":\"muse-ember-1.1-free\"}]"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(&put_body),
        )
        .await;
        assert_eq!(code, 200, "model-only put failed: {body}");

        let models: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("models.json")).unwrap())
                .unwrap();
        let ids: Vec<&str> = models["providers"]["opencode-go"]["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(
            ids.contains(&"muse-ember-1.1-free"),
            "改模型必须实时落盘 models.json: {models}"
        );
        assert!(ids.contains(&"glm-5"), "原模型保留: {models}");
        assert_eq!(
            stamp(&settings_path),
            settings_before,
            "settings.json 字节+mtime 零变化"
        );
        let auth: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["opencode-go"]["key"], "sk-ocg-i237", "Key 未被改动");
    }

    /// I-238 端到端：全局运行配置严格遵循生效卡片的限定模型——store 有
    /// 29 个模型、卡只配 2 个时 GET/refresh 只回这 2 个，卡内缺失的
    /// name/contextWindow 从 `models-store.json` 补全；随后给生效卡再
    /// 加第 3 个模型（不改 Key），GET 立刻返回全部 3 个限定模型。
    #[tokio::test]
    async fn i238_global_runtime_settings_restrict_to_live_card_models_with_metadata_and_dynamic_sync()
    {
        let tmp = tempdir().unwrap();
        let (addr, _state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        let mut store_models = vec![json!({
            "id": "deepseek-v4.1-flash",
            "name": "DeepSeek V4.1 Flash",
            "contextWindow": 131072
        })];
        for i in 0..28 {
            store_models.push(json!({
                "id": format!("store-model-{i:02}"),
                "name": format!("Store Model {i:02}"),
                "contextWindow": 1000 + i
            }));
        }
        fs::write(
            agent_dir.join("models-store.json"),
            json!({"opencode-go": {"checkedAt": 1, "etag": "e", "lastModified": 1, "models": store_models}})
                .to_string(),
        )
        .unwrap();

        // 卡片只配 2 个模型：与 store 同名的内置模型（卡内不写
        // name/contextWindow）+ 1 个自定义模型。
        // D-155: pi availableModels 只认 settings.json 的 enabledModels。
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"enabledModels":["opencode-go/deepseek-v4.1-flash","opencode-go/muse-ember-1.1-free"]}"#,
        )
        .unwrap();
        let create_body = json!({
            "agent": "pi",
            "name": "OCG I-238",
            "apiKey": "sk-ocg-i238",
            "baseUrl": "https://opencode.ai/zen/go/v1",
            "model": "deepseek-v4.1-flash",
            "providerOptions": {
                "piProviderId": "opencode-go",
                "piModelConfigs": "[{\"id\":\"deepseek-v4.1-flash\"},{\"id\":\"muse-ember-1.1-free\"}]"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&create_body),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(created["piLiveEnabled"], true, "创建即挂载生效: {created}");
        let pid = created["id"].as_str().unwrap().to_string();

        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/pi/global-runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ids: Vec<&str> = got["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                "opencode-go/deepseek-v4.1-flash",
                "opencode-go/muse-ember-1.1-free"
            ],
            "严格只回卡片限定模型，绝不混入 store 其余 28 个: {got}"
        );
        let deepseek = got["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "opencode-go/deepseek-v4.1-flash")
            .unwrap();
        assert_eq!(deepseek["name"], "DeepSeek V4.1 Flash", "name 从 store 补全");
        assert_eq!(
            deepseek["contextWindow"], 131072,
            "contextWindow 从 store 补全"
        );

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/agents/pi/global-runtime-settings/refresh-models",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let refreshed: serde_json::Value = serde_json::from_str(&body).unwrap();
        let refreshed_ids: Vec<&str> = refreshed["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            refreshed_ids,
            vec![
                "opencode-go/deepseek-v4.1-flash",
                "opencode-go/muse-ember-1.1-free"
            ],
            "refresh 同样严格限定: {refreshed}"
        );
        let refreshed_deepseek = refreshed["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "opencode-go/deepseek-v4.1-flash")
            .unwrap();
        assert_eq!(refreshed_deepseek["name"], "DeepSeek V4.1 Flash");
        assert_eq!(refreshed_deepseek["contextWindow"], 131072);

        // D-155: 更新 settings.json enabledModels 新增第 3 个模型 → GET 立刻同步 3 个。
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"enabledModels":["opencode-go/deepseek-v4.1-flash","opencode-go/muse-ember-1.1-free","opencode-go/glm-5"]}"#,
        )
        .unwrap();
        let put_body = json!({
            "providerOptions": {
                "piProviderId": "opencode-go",
                "piModelConfigs": "[{\"id\":\"deepseek-v4.1-flash\"},{\"id\":\"muse-ember-1.1-free\"},{\"id\":\"glm-5\"}]"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(&put_body),
        )
        .await;
        assert_eq!(code, 200, "add-third-model put failed: {body}");

        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/pi/global-runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ids: Vec<&str> = got["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                "opencode-go/deepseek-v4.1-flash",
                "opencode-go/muse-ember-1.1-free",
                "opencode-go/glm-5"
            ],
            "新增模型后 GET 立刻返回全部 3 个限定模型: {got}"
        );
    }

    /// I-238 兼容兜底端到端：0 模型生效卡与未托管（仅 auth.json +
    /// models-store.json、无面板卡片）厂商均按原兜底逻辑返回
    /// `models-store.json` 全量模型。
    #[tokio::test]
    async fn i238_global_runtime_settings_fallback_for_unmanaged_and_zero_model_live_cards() {
        let tmp = tempdir().unwrap();
        let (addr, _state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        // 厂商 A 未托管：仅 auth.json 与 models-store.json 有痕迹。
        fs::write(
            agent_dir.join("auth.json"),
            r#"{"vendor-a":{"type":"api_key","key":"sk-vendor-a-live"}}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("models-store.json"),
            r#"{
              "vendor-a": {"models": [
                {"id":"va-1","name":"VA One","contextWindow":111},
                {"id":"va-2"},
                {"id":"va-3"}
              ]},
              "deepseek": {"models": [
                {"id":"ds-1","name":"DS One","contextWindow":222},
                {"id":"ds-2"}
              ]}
            }"#,
        )
        .unwrap();

        // 厂商 B：面板有生效卡，但 piModelConfigs 与 model 均为空（0 模型）。
        let create_body = json!({
            "agent": "pi",
            "name": "DeepSeek Zero",
            "apiKey": "sk-ds-zero",
            "baseUrl": "https://api.deepseek.com",
            "providerOptions": {
                "piProviderId": "deepseek",
                "piNativeBuiltin": "true"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&create_body),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(created["piLiveEnabled"], true, "0 模型卡仍挂载生效: {created}");

        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/pi/global-runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["activeProviders"], json!(["deepseek", "vendor-a"]));
        let ids: Vec<&str> = got["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        // D-155: settings.json 无 enabledModels 时绝不兜底回退 models-store.json。
        assert!(ids.is_empty(), "D-155 无 enabledModels 必须返回空: {got}");
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/agents/pi/global-runtime-settings/refresh-models",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let refreshed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(refreshed["models"].as_array().unwrap().is_empty(), "refresh 无 enabledModels 返回空: {refreshed}");
    }

    /// D4（088 S2）：omp 配置入口全部拒止（创建即 400 且零写 `.omp`），
    /// Pi 的「提交即接入 + 换 Key 同步」保持不变且绝不串写 omp 目录。
    #[tokio::test]
    async fn pi_family_omp_config_entries_rejected_but_pi_live_sync_keeps_working() {
        let tmp = tempdir().unwrap();
        let (addr, _state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        let omp_dir = home.join(".omp").join("agent");
        let pi_dir = home.join(".pi").join("agent");

        // ① OMP 卡创建 → 400 明确中文原因，`.omp` 目录零创建。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"omp","name":"OMP Kimi","apiKey":"sk-omp-kimi-1","providerOptions":{"piProviderId":"kimi-coding"}}"#),
        )
        .await;
        assert_eq!(code, 400, "{body}");
        assert!(
            body.contains("omp 已退出配置体系"),
            "omp rejection must carry the D4 reason: {body}"
        );
        assert!(!omp_dir.join("auth.json").exists(), "omp 创建入口绝不写盘");
        assert!(!pi_dir.join("auth.json").exists(), "OMP 拒绝路径绝不串写 .pi");

        // ② Pi 卡零退化：创建即生效 + 换 Key 同步，且与 OMP 目录互不影响。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"pi","name":"Pi Deepseek","apiKey":"sk-pi-ds-1","baseUrl":"https://api.deepseek.com","providerOptions":{"piProviderId":"deepseek"}}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pi_pid = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["piLiveEnabled"], true);
        let (code, _) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pi_pid}"),
            Some("top-secret"),
            Some(r#"{"apiKey":"sk-pi-ds-2"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let pi_auth: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(pi_dir.join("auth.json")).unwrap()).unwrap();
        assert_eq!(pi_auth["deepseek"]["key"], "sk-pi-ds-2", "Pi 换 Key 同步");
        assert!(!pi_dir.join("settings.json").exists());
        assert!(
            !omp_dir.exists(),
            "Pi 卡写入绝不创建/串写 OMP 目录: {}",
            omp_dir.display()
        );
    }

    /// AT8（088 S2 / D4）：omp 配置路由全部 4xx + 明确中文原因且零写
    /// `~/.omp/agent/`；历史档案仍可列表 / 激活（仅 DB 默认标记）/ 删除
    /// （仅 DB 行）；运行时能力矩阵全 false；Pi 不受影响由全量回归覆盖。
    #[tokio::test]
    async fn omp_config_routes_rejected_and_legacy_data_preserved() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        let agent_dir = home.join(".omp").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        let files = [
            (
                "auth.json",
                r#"{"kimi-coding":{"type":"api_key","key":"sk-omp-live"}}"#,
            ),
            (
                "models.json",
                r#"{"providers":{"kimi-coding":{"baseUrl":"https://api.kimi.com","apiKey":"sk-omp-live","models":[{"id":"kimi-k3"}]}}}"#,
            ),
            (
                "settings.json",
                r#"{"theme":"dark","defaultProvider":"kimi-coding","defaultModel":"kimi-k3"}"#,
            ),
            ("config.yml", "theme: dark\nmodel: kimi-k3\n"),
        ];
        for (name, content) in files.iter() {
            fs::write(agent_dir.join(name), content).unwrap();
        }
        let stamp = |path: &std::path::Path| {
            (
                fs::read(path).unwrap(),
                fs::metadata(path).and_then(|m| m.modified()).ok(),
            )
        };
        let before: Vec<_> = files
            .iter()
            .map(|(name, _)| stamp(&agent_dir.join(name)))
            .collect();

        // 预置历史 omp 档案行（仅在 DB；文件为临时 `~/.omp/agent/` 夹具）。
        let payload = SecretPayload {
            api_key: Some("sk-omp-live".to_string()),
            provider_options: HashMap::from([(
                "piProviderId".to_string(),
                "kimi-coding".to_string(),
            )]),
            ..Default::default()
        };
        let row = s2_legacy_row(
            "omp-legacy",
            AgentKind::Omp,
            AuthKind::ApiKey,
            &payload,
            &state.crypto,
        );
        state.db.insert_profile(&row).unwrap();

        // ① 所有配置写入口 / 刷新入口均 400 + 明确中文原因。
        let cases: [(&str, &str, Option<&str>); 13] = [
            (
                "POST",
                "/api/v1/profiles",
                Some(r#"{"agent":"omp","name":"New OMP","apiKey":"sk-new"}"#),
            ),
            (
                "POST",
                "/api/v1/profiles/import-live",
                Some(r#"{"agent":"omp","name":"Live OMP"}"#),
            ),
            (
                "POST",
                "/api/v1/profiles/import-oauth",
                Some(r#"{"agent":"omp","name":"OAuth OMP","rawJson":"{\"kimi-coding\":{\"type\":\"api_key\",\"key\":\"sk-x\"}}"}"#),
            ),
            (
                "PUT",
                "/api/v1/profiles/omp-legacy",
                Some(r#"{"notes":"edit"}"#),
            ),
            ("POST", "/api/v1/profiles/omp-legacy/pi-attach", None),
            ("POST", "/api/v1/profiles/omp-legacy/pi-detach", None),
            (
                "PUT",
                "/api/v1/profiles/omp-legacy/runtime-settings",
                Some(r#"{"defaultModel":"kimi-k3"}"#),
            ),
            (
                "POST",
                "/api/v1/profiles/omp-legacy/runtime-settings/refresh-models",
                None,
            ),
            ("GET", "/api/v1/agents/omp/global-runtime-settings", None),
            (
                "PUT",
                "/api/v1/agents/omp/global-runtime-settings",
                Some(r#"{"defaultModel":"kimi-k3"}"#),
            ),
            (
                "POST",
                "/api/v1/agents/omp/global-runtime-settings/refresh-models",
                None,
            ),
            ("POST", "/api/v1/profiles/omp-legacy/quota", None),
            ("POST", "/api/v1/profiles/omp-legacy/refresh-token", None),
        ];
        for (method, path, body) in cases {
            let (code, resp) = http_req(addr, method, path, Some("top-secret"), body).await;
            assert_eq!(code, 400, "{method} {path} must 400: {resp}");
            assert!(
                resp.contains("omp 已退出配置体系"),
                "{method} {path} must carry the D4 reason: {resp}"
            );
        }

        // ② D4 红线：所有配置拒止后 `~/.omp/agent/` 四文件字节 + mtime 原样。
        for (idx, (name, _)) in files.iter().enumerate() {
            assert_eq!(
                stamp(&agent_dir.join(name)),
                before[idx],
                "{name} must stay byte + mtime identical"
            );
        }

        // ③ GET /profiles 仍列出历史 omp 档案（只读展示）。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/profiles?agent=omp",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let listed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            listed
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == "omp-legacy"),
            "历史 omp 档案必须仍可列出: {listed}"
        );

        // ④ R1-4 / AT8：GET 单卡 runtime-settings 对 omp 返回 400（退出配置体系），且绝不惰性写 DB。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/profiles/omp-legacy/runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 400, "omp GET runtime-settings must 400: {body}");
        assert!(
            body.contains("omp 已退出配置体系"),
            "omp GET runtime-settings must carry D4 reason: {body}"
        );
        assert!(
            state
                .db
                .get_profile("omp-legacy")
                .unwrap()
                .unwrap()
                .summary
                .runtime_settings
                .is_none(),
            "omp GET runtime-settings 绝不惰性写 DB"
        );

        // ⑤ 激活：仅切 DB 默认标记（backupId null），磁盘零写。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/omp-legacy/activate",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let activated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(activated["activated"], true);
        assert!(activated["backupId"].is_null(), "omp 激活零备份写盘");
        let active = state.db.get_active_default(AgentKind::Omp).unwrap().unwrap();
        assert_eq!(active.id, "omp-legacy");
        for (idx, (name, _)) in files.iter().enumerate() {
            assert_eq!(stamp(&agent_dir.join(name)), before[idx], "activate: {name}");
        }

        // ⑥ 删除：仅删 DB 行（跳过 Pi-family 磁盘级联），磁盘零写。
        let (code, body) = http_req(
            addr,
            "DELETE",
            "/api/v1/profiles/omp-legacy",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let deleted: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(deleted["deleted"], true);
        assert!(state.db.get_profile("omp-legacy").unwrap().is_none());
        for (idx, (name, _)) in files.iter().enumerate() {
            assert_eq!(stamp(&agent_dir.join(name)), before[idx], "delete: {name}");
        }
    }

    // ---- I-048 / 065 S2：独立非 Agent GitHub 鉴权端到端（mock loopback，全离线）----

    const GITHUB_TOKEN_A: &str = concat!("ghp_", "Abcd1234Efgh5678");
    const GITHUB_TOKEN_B: &str = "gho_B@bcd/ef~";
    const GITHUB_TOKEN_BAD: &str = concat!("ghp_", "INVALID_TOKEN_0000");
    const GITHUB_TOKEN_DEVICE: &str = concat!("ghp_", "DeviceFLOW_9999");

    static GITHUB_API_BASE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static GITHUB_OAUTH_BASE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn github_mock_find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }

    /// 读取一条完整 HTTP 请求（headers + Content-Length 指定的 body）。
    async fn github_mock_read_request(
        stream: &mut TcpStream,
    ) -> Option<(String, String, std::collections::HashMap<String, String>, String)> {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(head_end) = github_mock_find_header_end(&buf) {
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let mut lines = head.split("\r\n");
                let first = lines.next().unwrap_or("").to_string();
                let mut headers = std::collections::HashMap::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let content_len: usize = headers
                    .get("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let total = head_end + 4 + content_len;
                if buf.len() >= total {
                    let body = String::from_utf8_lossy(&buf[head_end + 4..total]).to_string();
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    return Some((method, path, headers, body));
                }
            }
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    async fn github_mock_handle_conn(
        mut stream: TcpStream,
        attempts: std::sync::Arc<std::sync::Mutex<HashMap<String, u32>>>,
    ) {
        let Some((method, path, headers, body)) = github_mock_read_request(&mut stream).await else {
            return;
        };
        let _ = method;
        let auth = headers.get("authorization").cloned().unwrap_or_default();
        let mut extra_headers: Vec<(&str, &str)> = Vec::new();

        let (status, payload) = if path.starts_with("/user") {
            let login = if auth == format!("Bearer {GITHUB_TOKEN_A}") {
                "octo-a"
            } else if auth == format!("Bearer {GITHUB_TOKEN_B}") {
                "octo-b"
            } else if auth == format!("Bearer {GITHUB_TOKEN_DEVICE}") {
                "octo-c"
            } else {
                ""
            };
            if login.is_empty() {
                (401u16, json!({ "message": "Bad credentials" }))
            } else {
                extra_headers.push(("x-oauth-scopes", "repo, read:user, workflow"));
                (
                    200u16,
                    json!({
                        "login": login,
                        "name": format!("Mock {login}"),
                        "email": format!("{login}@example.com"),
                    }),
                )
            }
        } else if path.starts_with("/login/device/code") {
            (
                200u16,
                json!({
                    "device_code": "mock-device-code-065",
                    "user_code": "MOCK-CODE",
                    "verification_uri": "http://127.0.0.1/mock-device",
                    "expires_in": 900,
                    "interval": 1,
                }),
            )
        } else if path.starts_with("/login/oauth/access_token") {
            let device_code = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("device_code").and_then(|d| d.as_str()).map(String::from))
                .unwrap_or_default();
            let attempt = {
                let mut map = attempts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let entry = map.entry(device_code).or_insert(0);
                let current = *entry;
                *entry += 1;
                current
            };
            if attempt == 0 {
                (
                    200u16,
                    json!({
                        "error": "authorization_pending",
                        "error_description": "authorization is pending",
                    }),
                )
            } else {
                (
                    200u16,
                    json!({
                        "access_token": GITHUB_TOKEN_DEVICE,
                        "token_type": "bearer",
                        "scope": "repo,read:user,workflow",
                    }),
                )
            }
        } else {
            (404u16, json!({ "message": "Not Found" }))
        };

        let body_str = payload.to_string();
        let mut resp = format!(
            "HTTP/1.1 {status} MOCK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body_str.len()
        );
        for (k, v) in extra_headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        resp.push_str(&body_str);
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
    }

    /// 起 mock loopback GitHub API（/user + /login/device/code + access_token）。
    async fn spawn_github_mock() -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts: std::sync::Arc<std::sync::Mutex<HashMap<String, u32>>> =
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let attempts = attempts.clone();
                tokio::spawn(async move {
                    github_mock_handle_conn(stream, attempts).await;
                });
            }
        });
        addr
    }

    fn github_test_git_config_get(config_file: &std::path::Path, key: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("config")
            .arg("--file")
            .arg(config_file)
            .arg("--get")
            .arg(key)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .ok()?;
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            None
        }
    }

    fn github_test_file_mode(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode()
    }

    // 全生命周期 + 物理隔离：PAT 创建（mock /user 验活）、列表脱敏零明文
    // token、激活落盘 0600 git-credentials 与隔离 .gitconfig（仅配
    // credential.https://github.com.helper + user.name/user.email，全局
    // credential.helper 零变化）、特殊字符 URL-encoding、切号覆盖、按需验活、
    // Device Flow start→pending→completed 换票入库、会话取消、删激活号自动清
    // git-credentials 与面板同步 hosts.yml，以及 /profiles 与
    // /system/rotate-capabilities 零 GitHub 泄露。
    #[tokio::test]
    async fn api_stage065_github_accounts_full_lifecycle_and_isolation() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = state.config.user_home.clone();
        let data_dir = state.config.data_dir.clone();

        let mock_addr = spawn_github_mock().await;
        let mock_base = format!("http://{mock_addr}");
        let _api_env = scoped_env(
            &GITHUB_API_BASE_ENV_LOCK,
            "AGENT_PANEL_GITHUB_API_BASE",
            &mock_base,
        );
        let _oauth_env = scoped_env(
            &GITHUB_OAUTH_BASE_ENV_LOCK,
            "AGENT_PANEL_GITHUB_OAUTH_BASE",
            &mock_base,
        );

        // 预置隔离宿主环境：gh 配置目录 + 自管 .gitconfig（全局 helper 与其他
        // 配置必须在全程零变化）。
        fs::create_dir_all(home.join(".config").join("gh")).unwrap();
        fs::write(
            home.join(".gitconfig"),
            "[user]\n\tname = LegacyName\n[credential]\n\thelper = cache\n[init]\n\tdefaultBranch = main\n",
        )
        .unwrap();
        let gitconfig = home.join(".gitconfig");
        let cred_file = data_dir.join("git-credentials");
        let hosts_yml = home.join(".config").join("gh").join("hosts.yml");

        // 1. 无效 PAT 创建 → 400 且错误体零 token 回显。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/github/accounts",
            Some("top-secret"),
            Some(&json!({ "token": GITHUB_TOKEN_BAD }).to_string()),
        )
        .await;
        assert_eq!(code, 400, "bad token should 400: {body}");
        assert!(body.contains("401"), "error should carry status: {body}");
        assert!(!body.contains(GITHUB_TOKEN_BAD), "zero token leak: {body}");

        // 2. PAT 创建（A：完整 Git 署名）→ 201 + 验活身份 + 脱敏 hint。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/github/accounts",
            Some("top-secret"),
            Some(
                &json!({
                    "token": GITHUB_TOKEN_A,
                    "label": "work",
                    "gitUserName": "Alice A",
                    "gitUserEmail": "alice@example.com",
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 201, "create A failed: {body}");
        assert!(!body.contains(GITHUB_TOKEN_A), "zero token leak: {body}");
        let account_a: serde_json::Value = serde_json::from_str(&body).unwrap();
        let id_a = account_a["id"].as_str().unwrap().to_string();
        assert_eq!(account_a["login"], "octo-a");
        assert_eq!(account_a["displayName"], "Mock octo-a");
        assert_eq!(account_a["email"], "octo-a@example.com");
        assert_eq!(account_a["authKind"], "pat");
        assert_eq!(account_a["tokenHint"], "ghp_...5678");
        assert_eq!(account_a["isActive"], false);
        assert_eq!(
            account_a["scopes"],
            serde_json::json!(["repo", "read:user", "workflow"])
        );

        // 3. 列表：脱敏、零明文 token。
        let (code, body) = http_req(addr, "GET", "/api/v1/github/accounts", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 1);
        assert!(!body.contains(GITHUB_TOKEN_A));

        // 4. 激活 A：0600 git-credentials + 精准 .gitconfig 绑定 + gh hosts.yml。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/github/accounts/{id_a}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate A failed: {body}");
        let activated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(activated["isActive"], true);
        assert!(cred_file.exists(), "git-credentials must exist");
        assert_eq!(
            fs::read_to_string(&cred_file).unwrap(),
            format!("https://octo-a:{GITHUB_TOKEN_A}@github.com\n")
        );
        assert_eq!(github_test_file_mode(&cred_file) & 0o777, 0o600);
        assert_eq!(
            fs::read_to_string(&hosts_yml).unwrap(),
            format!("github.com:\n    user: octo-a\n    oauth_token: {GITHUB_TOKEN_A}\n    git_protocol: https\n")
        );
        assert_eq!(github_test_file_mode(&hosts_yml) & 0o777, 0o600);
        assert_eq!(
            github_test_git_config_get(&gitconfig, "credential.https://github.com.helper").unwrap(),
            format!("store --file {}", cred_file.display())
        );
        assert_eq!(github_test_git_config_get(&gitconfig, "credential.helper").unwrap(), "cache");
        assert_eq!(github_test_git_config_get(&gitconfig, "user.name").unwrap(), "Alice A");
        assert_eq!(github_test_git_config_get(&gitconfig, "user.email").unwrap(), "alice@example.com");
        assert_eq!(github_test_git_config_get(&gitconfig, "init.defaultBranch").unwrap(), "main");

        // 5. PAT 创建（B：特殊字符 token，无 Git 署名字段）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/github/accounts",
            Some("top-secret"),
            Some(&json!({ "token": GITHUB_TOKEN_B, "label": "home" }).to_string()),
        )
        .await;
        assert_eq!(code, 201, "create B failed: {body}");
        assert!(!body.contains(GITHUB_TOKEN_B));
        let account_b: serde_json::Value = serde_json::from_str(&body).unwrap();
        let id_b = account_b["id"].as_str().unwrap().to_string();
        assert_eq!(account_b["login"], "octo-b");

        // 6. 切号激活 B：凭据文件被 URL-encoded 覆盖；未填署名字段则 .gitconfig
        //    的 user.name/email 原样保留。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/github/accounts/{id_b}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate B failed: {body}");
        assert_eq!(
            fs::read_to_string(&cred_file).unwrap(),
            concat!("https://octo-b:", "gho_B%40bcd%2Fef~", "@github.com\n")
        );
        assert!(!fs::read_to_string(&cred_file).unwrap().contains(GITHUB_TOKEN_B));
        assert_eq!(
            fs::read_to_string(&hosts_yml).unwrap(),
            format!("github.com:\n    user: octo-b\n    oauth_token: {GITHUB_TOKEN_B}\n    git_protocol: https\n")
        );
        assert_eq!(github_test_git_config_get(&gitconfig, "user.name").unwrap(), "Alice A");
        assert_eq!(github_test_git_config_get(&gitconfig, "user.email").unwrap(), "alice@example.com");
        let (_, body) = http_req(addr, "GET", "/api/v1/github/accounts", Some("top-secret"), None).await;
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 2);
        let a_still = list.iter().find(|a| a["id"] == account_a["id"]).unwrap();
        assert_eq!(a_still["isActive"], false, "切号后 A 必须自动失活");

        // 7. PUT 更新 A：label + Git 署名（不换 token）。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/github/accounts/{id_a}"),
            Some("top-secret"),
            Some(
                &json!({ "label": "work-renamed", "gitUserName": "Alice Updated" }).to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200, "update A failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(updated["label"], "work-renamed");
        assert_eq!(updated["gitUserName"], "Alice Updated");
        assert_eq!(updated["tokenHint"], "ghp_...5678", "不换 token 则 hint 不变");

        // 8. 按需验活 A：刷新 lastVerifiedAt，login 保持。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/github/accounts/{id_a}/verify"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "verify A failed: {body}");
        let verified: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(verified["login"], "octo-a");
        assert!(verified["lastVerifiedAt"].is_string());
        assert!(verified["lastError"].is_null());

        // 9. Device Flow：start → pending → completed（换票 + 验活 + 入库）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/github/oauth/start",
            Some("top-secret"),
            Some(&json!({ "label": "df-account" }).to_string()),
        )
        .await;
        assert_eq!(code, 201, "device flow start failed: {body}");
        let started: serde_json::Value = serde_json::from_str(&body).unwrap();
        let sid = started["sessionId"].as_str().unwrap().to_string();
        assert_eq!(started["userCode"], "MOCK-CODE");
        assert_eq!(started["verificationUri"], "http://127.0.0.1/mock-device");
        assert!(!body.contains(GITHUB_TOKEN_DEVICE));

        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/github/oauth/{sid}/status"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let pending: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(pending["status"], "pending");
        assert!(pending["account"].is_null());

        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/github/oauth/{sid}/status"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "device flow poll failed: {body}");
        let completed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(completed["status"], "completed");
        let df_account = completed["account"].as_object().expect("completed account");
        assert_eq!(df_account["login"], "octo-c");
        assert_eq!(df_account["authKind"], "device_flow");
        assert_eq!(df_account["tokenHint"], "ghp_...9999");
        assert_eq!(df_account["isActive"], false);
        assert!(!body.contains(GITHUB_TOKEN_DEVICE), "换票响应零明文 token");

        let (_, body) = http_req(addr, "GET", "/api/v1/github/accounts", Some("top-secret"), None).await;
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 3, "device flow 账号已入库");
        assert!(!body.contains(GITHUB_TOKEN_DEVICE));

        // 10. 设备码会话取消：DELETE 后 status 404。
        let (_, body) = http_req(
            addr,
            "POST",
            "/api/v1/github/oauth/start",
            Some("top-secret"),
            Some(&json!({}).to_string()),
        )
        .await;
        let sid2: serde_json::Value = serde_json::from_str(&body).unwrap();
        let sid2 = sid2["sessionId"].as_str().unwrap().to_string();
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/github/oauth/{sid2}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "cancel failed: {body}");
        let (code, _) = http_req(
            addr,
            "GET",
            &format!("/api/v1/github/oauth/{sid2}/status"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 404, "取消后 status 必须 404");

        // 11. 物理隔离：/profiles 与 /system/rotate-capabilities 零 GitHub 泄露。
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        assert!(!body.to_lowercase().contains("github"), "/profiles 泄露 github: {body}");
        assert!(!body.contains("octo-"), "/profiles 泄露 GitHub 登录名: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert!(
            !body.to_lowercase().contains("github"),
            "/rotate-capabilities 泄露 github: {body}"
        );
        assert!(!body.contains("octo-"));

        // 12. 删除当前激活号 B → 自动清 git-credentials 与面板同步 hosts.yml；
        //     .gitconfig 原样保留。
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/github/accounts/{id_b}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete B failed: {body}");
        assert!(!cred_file.exists(), "删激活号必须清 git-credentials");
        assert!(!hosts_yml.exists(), "面板同步的 hosts.yml 必须一并清理");
        assert_eq!(
            github_test_git_config_get(&gitconfig, "credential.https://github.com.helper").unwrap(),
            format!("store --file {}", cred_file.display()),
            "clear 绝不触碰 .gitconfig"
        );

        // 13. 重新激活 A：凭据恢复且署名来自 PUT 后的 gitUserName。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/github/accounts/{id_a}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "reactivate A failed: {body}");
        assert_eq!(
            fs::read_to_string(&cred_file).unwrap(),
            format!("https://octo-a:{GITHUB_TOKEN_A}@github.com\n")
        );
        assert_eq!(github_test_git_config_get(&gitconfig, "user.name").unwrap(), "Alice Updated");

        // 13.5 C051-3：对当前激活账号 PUT 改署名 → 宿主机即刻同步（无需再激活）：
        //     隔离 .gitconfig 的 user.name/user.email 立即更新，git-credentials 与
        //     gh hosts.yml 保持一致且 0600。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/github/accounts/{id_a}"),
            Some("top-secret"),
            Some(
                &json!({
                    "gitUserName": "Alice Live",
                    "gitUserEmail": "alice-live@example.com",
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200, "C051-3 active-account PUT failed: {body}");
        let live_updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(live_updated["isActive"], true);
        assert_eq!(live_updated["gitUserName"], "Alice Live");
        assert_eq!(live_updated["gitUserEmail"], "alice-live@example.com");
        assert_eq!(
            github_test_git_config_get(&gitconfig, "user.name").unwrap(),
            "Alice Live",
            "激活号改署名必须即刻同步 .gitconfig"
        );
        assert_eq!(
            github_test_git_config_get(&gitconfig, "user.email").unwrap(),
            "alice-live@example.com",
            "激活号改署名邮箱必须即刻同步 .gitconfig"
        );
        assert_eq!(
            fs::read_to_string(&cred_file).unwrap(),
            format!("https://octo-a:{GITHUB_TOKEN_A}@github.com\n")
        );
        assert_eq!(github_test_file_mode(&cred_file) & 0o777, 0o600);
        assert_eq!(
            fs::read_to_string(&hosts_yml).unwrap(),
            format!("github.com:\n    user: octo-a\n    oauth_token: {GITHUB_TOKEN_A}\n    git_protocol: https\n")
        );

        // 14. 删激活号 A → 再次清凭据；再删非激活号 octo-c → 列表清空。
        let (code, _) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/github/accounts/{id_a}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert!(!cred_file.exists());
        let df_id = df_account["id"].as_str().unwrap().to_string();
        let (code, _) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/github/accounts/{df_id}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let (code, body) = http_req(addr, "GET", "/api/v1/github/accounts", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 0, "全删后列表清空: {body}");

        // 15. DB 直读最终一致。
        assert!(state.db.list_github_accounts().unwrap().is_empty());
    }

    // ===================== 076 S1 (T262/T263/I-107)：五平台零拷贝检测/刷新重缓存与登出清残留 =====================

    /// 构造零拷贝指针 payload（零 token 入库）：Antigravity 写 AGY_ACCOUNT_HOME，
    /// 其余四家写 PANEL_ACCOUNT_DIR；宿主默认坑位传哨兵，独立副号传具体目录。
    fn zero_copy_pointer_payload(agent: AgentKind, dir_value: &str) -> SecretPayload {
        let mut payload = SecretPayload::default();
        if agent == AgentKind::Antigravity {
            payload.extra_env.insert(
                crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(),
                dir_value.to_string(),
            );
        } else {
            payload.extra_env.insert(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                dir_value.to_string(),
            );
        }
        payload
    }

    /// 预埋旧额度缓存残留形态：Starter Quota + 100% 窗口 + 旧账号邮箱
    /// （登出/同目录换号后必须被彻底清干净的旧邮箱、旧套餐名、旧额度条）。
    fn stale_quota_snapshot(account_email: &str, now: &str) -> crate::models::QuotaSnapshot {
        crate::models::QuotaSnapshot {
            supported: true,
            plan_tier: Some("Starter Quota".to_string()),
            account_email: Some(account_email.to_string()),
            windows: vec![crate::models::QuotaWindow {
                id: "five_hour".to_string(),
                label: "5 小时会话".to_string(),
                group: None,
                remaining_percent: 100,
                reset_at: Some(now.to_string()),
                detail: None, balance_text: None,
            }],
            is_forbidden: false,
            error: None,
            updated_at: now.to_string(),
        }
    }

    /// 预埋一张带旧 quota + 旧 credential_hint 的零拷贝 OAuth 指针卡（零 token 入库）。
    fn seed_stale_zero_copy_card(
        state: &AppState,
        id: &str,
        agent: AgentKind,
        dir_value: &str,
        stale_email: &str,
    ) {
        let mut row = s2_legacy_row(
            id,
            agent,
            AuthKind::OAuth,
            &zero_copy_pointer_payload(agent, dir_value),
            &state.crypto,
        );
        row.summary.credential_hint = Some(stale_email.to_string());
        state.db.insert_profile(&row).unwrap();
        state
            .db
            .update_quota(
                id,
                &stale_quota_snapshot(stale_email, "2025-01-01T00:00:00+00:00"),
            )
            .unwrap();
    }

    async fn fetch_card(addr: std::net::SocketAddr, id: &str) -> serde_json::Value {
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{id}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "GET profile {id} failed: {body}");
        serde_json::from_str(&body).unwrap()
    }

    /// I-107 四场景全离线覆盖（mkdtemp 假 HOME + 合成短凭据；全程零网络、
    /// 零真实凭据、零删既有测试）：
    /// ① 宿主默认坑位（antigravity）登出 → POST /check 清残留 quota 并重置
    ///    「宿主主号（默认目录）」hint，isHostDefault 保持 true；
    /// ② 宿主默认坑位（codex）登出 → 单卡 /quota 与批量 /refresh-quotas 双入口
    ///    短路 fetch_profile_quota 返回 200 干净回卡（quota null + error 检测态）；
    /// ③ claude 独立副号登出 → POST /check 清残留并重置「独立账号目录（待登录）」；
    /// ④ antigravity 独立副号同目录换登（account-a → account-b）→ credential_hint
    ///    更新为新邮箱且旧账号 quota 缓存被清空；全程 encrypted_payload 零改写。
    #[test]
    fn zero_copy_oauth_check_and_quota_refresh_clear_stale_cache_on_logout_and_switch() {
        let tmp = tempdir().unwrap();
        let _kr =
            crate::keyring_store::test_support::use_fake_keyring(&tmp.path().join("fake-keyring"));
        tokio::runtime::Runtime::new().unwrap().block_on(async {
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");

        // —— 预埋四张卡（三张登出态 + 一张登录态）——
        seed_stale_zero_copy_card(
            &state,
            "builtin-host-antigravity",
            AgentKind::Antigravity,
            crate::providers::antigravity::HOST_DEFAULT_HOME_SENTINEL,
            "old@example.com",
        );
        seed_stale_zero_copy_card(
            &state,
            "builtin-host-codex",
            AgentKind::Codex,
            crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL,
            "old-codex@example.com",
        );
        let claude_dir = home.join(".claude-work-sub");
        fs::create_dir_all(&claude_dir).unwrap();
        seed_stale_zero_copy_card(
            &state,
            "claude-work-sub",
            AgentKind::Claude,
            claude_dir.to_str().unwrap(),
            "old@example.com",
        );
        let agy_dir = home.join("agy-account-a");
        let agy_app = agy_dir.join(".gemini").join("antigravity-cli");
        fs::create_dir_all(&agy_app).unwrap();
        seed_stale_zero_copy_card(
            &state,
            "agy-sub",
            AgentKind::Antigravity,
            agy_dir.to_str().unwrap(),
            "account-a@example.com",
        );
        // agy 副号先落旧账号 a 的合成登录态（quota 残留与 account-a 对齐）。
        fs::write(
            agy_app.join("antigravity-oauth-token"),
            r#"{"access_token":"synthetic-a","refresh_token":"synthetic-refresh-a","id_token_email":"account-a@example.com"}"#,
        )
        .unwrap();

        // encrypted_payload 基线：四场景全程绝不可改写密文。
        let payload_baseline = |state: &AppState, id: &str| {
            state.db.get_profile(id).unwrap().unwrap().encrypted_payload
        };
        let baseline_agy_host = payload_baseline(&state, "builtin-host-antigravity");
        let baseline_codex_host = payload_baseline(&state, "builtin-host-codex");
        let baseline_claude_sub = payload_baseline(&state, "claude-work-sub");
        let baseline_agy_sub = payload_baseline(&state, "agy-sub");

        // —— 场景 ①：宿主默认坑位（antigravity）登出 → POST /check 清残留 ——
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/builtin-host-antigravity/check",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "① check failed: {body}");
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["status"], "error", "① 登出态检查必须 error: {body}");
        let card = fetch_card(addr, "builtin-host-antigravity").await;
        assert!(card["quota"].is_null(), "① 登出后旧 quota 必须清空: {card}");
        assert_eq!(
            card["credentialHint"], "宿主主号（默认目录）",
            "① 宿主默认坑位 hint 必须重置: {card}"
        );
        assert_eq!(card["isHostDefault"], true, "① isHostDefault 必须保持: {card}");
        assert_eq!(card["lastCheckStatus"], "error", "① 检测态必须 error: {card}");

        // —— 场景 ②：宿主默认坑位（codex）登出 → /quota 短路 200 干净回卡 ——
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/builtin-host-codex/quota",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "② 单卡 quota 必须短路 200: {body}");
        let card = fetch_card(addr, "builtin-host-codex").await;
        assert!(card["quota"].is_null(), "② 登出后旧 quota 必须清空: {card}");
        assert_eq!(
            card["credentialHint"], "宿主主号（默认目录）",
            "② hint 必须重置: {card}"
        );
        assert_eq!(card["lastCheckStatus"], "error", "② 检测态必须 error: {card}");
        assert_eq!(card["isHostDefault"], true, "② isHostDefault 必须保持: {card}");

        // —— 场景 ②续：批量 /refresh-quotas 同样短路 200 干净回卡 ——
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/refresh-quotas",
            Some("top-secret"),
            Some(r#"{"profileIds":["builtin-host-codex"]}"#),
        )
        .await;
        assert_eq!(code, 200, "②批量 quota 必须短路 200: {body}");
        let batch: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(batch.len(), 1, "② 点名过滤应恰回一张卡: {body}");
        assert_eq!(batch[0]["id"], "builtin-host-codex", "②批量回卡 id 不符: {body}");
        assert!(batch[0]["quota"].is_null(), "②批量登出后旧 quota 必须清空: {body}");
        assert_eq!(
            batch[0]["credentialHint"], "宿主主号（默认目录）",
            "②批量 hint 必须重置: {body}"
        );
        assert_eq!(batch[0]["lastCheckStatus"], "error", "②批量检测态必须 error: {body}");
        assert_eq!(batch[0]["isHostDefault"], true, "②批量 isHostDefault 必须保持: {body}");

        // —— 场景 ③：claude 独立副号登出 → POST /check 清残留并重置 hint ——
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/claude-work-sub/check",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "③ check failed: {body}");
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["status"], "error", "③ 登出态检查必须 error: {body}");
        let card = fetch_card(addr, "claude-work-sub").await;
        assert!(card["quota"].is_null(), "③ 登出后旧 quota 必须清空: {card}");
        assert_eq!(
            card["credentialHint"], "独立账号目录（待登录）",
            "③ 独立副号 hint 必须重置: {card}"
        );
        assert!(
            card["isHostDefault"] != json!(true),
            "③ 独立副号绝非宿主默认: {card}"
        );

        // —— 场景 ④：agy 副号同目录换登（account-a → account-b）→ hint 更新且旧 quota 清空 ——
        fs::write(
            agy_app.join("antigravity-oauth-token"),
            r#"{"access_token":"synthetic-b","refresh_token":"synthetic-refresh-b","id_token_email":"account-b@example.com"}"#,
        )
        .unwrap();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/agy-sub/check",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "④ check failed: {body}");
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["status"], "valid", "④ 换登后检查必须 valid: {body}");
        let card = fetch_card(addr, "agy-sub").await;
        assert_eq!(
            card["credentialHint"], "account-b@example.com",
            "④ hint 必须更新为新邮箱: {card}"
        );
        assert!(
            card["quota"].is_null(),
            "④ 旧账号 account-a 的 quota 缓存必须清空: {card}"
        );

        // —— 全程不变式：encrypted_payload 零改写 + 零 token 入库 ——
        assert_eq!(
            payload_baseline(&state, "builtin-host-antigravity"),
            baseline_agy_host,
            "antigravity 坑位密文绝不可改"
        );
        assert_eq!(
            payload_baseline(&state, "builtin-host-codex"),
            baseline_codex_host,
            "codex 坑位密文绝不可改"
        );
        assert_eq!(
            payload_baseline(&state, "claude-work-sub"),
            baseline_claude_sub,
            "claude 副号密文绝不可改"
        );
        assert_eq!(
            payload_baseline(&state, "agy-sub"),
            baseline_agy_sub,
            "agy 副号密文绝不可改"
        );
        for id in [
            "builtin-host-antigravity",
            "builtin-host-codex",
            "claude-work-sub",
            "agy-sub",
        ] {
            let card = fetch_card(addr, id).await;
            assert!(
                card["snapshotFiles"].as_array().unwrap().is_empty(),
                "{id} 零拷贝指针卡必须零 token 入库: {card}"
            );
        }
        });
    }

    #[tokio::test]
    async fn api_system_engines_and_launch_full_access_follow_engines_json() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("workspace");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&work_dir).unwrap();

        let recorded_runs: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded_runs_srv = recorded_runs.clone();
        let sock_path = tmp.path().join("herdr-launch-s1.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let runs = recorded_runs_srv.clone();
                let cwd_clone = mock_cwd.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "terminal.run" => {
                            runs.lock().unwrap().push(req["params"].clone());
                            let n = runs.lock().unwrap().len();
                            json!({
                                "address": format!("t{n}"),
                                "name": req["params"]["name"],
                                "labels": req["params"]["labels"],
                                "argv": req["params"]["argv"],
                                "cwd": cwd_clone,
                                "state": "live",
                                "status": { "state": "idle" },
                                "turn": 0
                            })
                        }
                        "terminal.list" => json!({ "terminals": [] }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg.clone(),
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. GET /api/v1/system/engines returns metadata for all agents from engines.json
        let (code, body) = http_req(addr, "GET", "/api/v1/system/engines", None, None).await;
        assert_eq!(code, 200, "system/engines failed: {body}");
        let sys_engines: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(sys_engines["engines"]["claude"]["binary"], "claude");
        assert_eq!(
            sys_engines["engines"]["claude"]["fullAccessFlags"],
            json!(["--dangerously-skip-permissions"])
        );
        assert_eq!(
            sys_engines["engines"]["claude"]["fullAccessHint"],
            "--dangerously-skip-permissions"
        );
        assert_eq!(sys_engines["engines"]["claude"]["supportsResume"], true);
        assert_eq!(sys_engines["engines"]["antigravity"]["binary"], "agy");
        assert_eq!(
            sys_engines["engines"]["opencode"]["fullAccessHint"],
            "--auto"
        );
        assert_eq!(
            sys_engines["engines"]["omp"]["fullAccessHint"],
            "--auto-approve"
        );
        assert_eq!(sys_engines["engines"]["gemini"]["supportsResume"], false);
        assert_eq!(sys_engines["engines"]["gemini"]["fullAccessHint"], "");

        // Create a Claude API key profile
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            None,
            Some(r#"{"agent":"claude","name":"Launch Test","apiKey":"sk-ant-launch-1111"}"#),
        )
        .await;
        assert_eq!(code, 201, "create profile failed: {body}");
        let pid = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 2. Launch with fullAccess: true + extraArgs
        let launch_full = json!({
            "agent": "claude",
            "profileId": pid,
            "name": "cl-full",
            "cwd": work_dir.display().to_string(),
            "fullAccess": true,
            "extraArgs": ["--model", "sonnet"]
        })
        .to_string();
        let (code, body) =
            http_req(addr, "POST", "/api/v1/instances/launch", None, Some(&launch_full)).await;
        assert_eq!(code, 201, "launch fullAccess=true failed: {body}");

        // 3. Launch with fullAccess: false + extraArgs
        let launch_std = json!({
            "agent": "claude",
            "profileId": pid,
            "name": "cl-std",
            "cwd": work_dir.display().to_string(),
            "fullAccess": false,
            "extraArgs": ["--model", "haiku"]
        })
        .to_string();
        let (code, body) =
            http_req(addr, "POST", "/api/v1/instances/launch", None, Some(&launch_std)).await;
        assert_eq!(code, 201, "launch fullAccess=false failed: {body}");

        // 4. Launch with fullAccess omitted (defaults to true)
        let launch_default = json!({
            "agent": "claude",
            "profileId": pid,
            "name": "cl-default",
            "cwd": work_dir.display().to_string()
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/launch",
            None,
            Some(&launch_default),
        )
        .await;
        assert_eq!(code, 201, "launch default failed: {body}");

        {
            let runs = recorded_runs.lock().unwrap();
            assert_eq!(runs.len(), 3);
            // Stage 166 (M1-2)：claude ApiKey launch 直接以 CLI argv 启动（不经
            // run-session.sh wrapper）、不创建 instances/<name>/（可多终端并发）。
            let expected_argv: [(&str, serde_json::Value); 3] = [
                ("cl-full", json!(["claude", "--dangerously-skip-permissions", "--model", "sonnet"])),
                ("cl-std", json!(["claude", "--model", "haiku"])),
                ("cl-default", json!(["claude", "--dangerously-skip-permissions"])),
            ];
            for (idx, (name, exp)) in expected_argv.iter().enumerate() {
                assert_eq!(runs[idx]["argv"], *exp, "{name} launch must direct-exec CLI argv");
                assert!(
                    !data.join(format!("instances/{name}")).exists(),
                    "{name} shared launch must not create instances/<name>/"
                );
            }
        }

        // 5. Override data_dir/engines.json and verify both GET /system/engines and POST /instances/launch propagate
        let override_json = json!({
            "schemaVersion": 1,
            "engines": {
                "claude": {
                    "kind": "herdrNative",
                    "hcAgent": "claude-code",
                    "binary": "claude-override",
                    "fullAccessFlags": ["--override-flag", "1"],
                    "sessionArg": { "kind": "flag", "flag": "--resume" },
                    "launchCmd": {
                        "standard": "{binary}",
                        "fullAccess": "{binary} {fullAccessFlags}"
                    },
                    "resumeCmd": {
                        "standard": "{binary} --resume {id}",
                        "fullAccess": "{binary} {fullAccessFlags} --resume {id}"
                    }
                }
            }
        });
        fs::write(
            data.join("engines.json"),
            serde_json::to_string_pretty(&override_json).unwrap(),
        )
        .unwrap();

        let (code, body) = http_req(addr, "GET", "/api/v1/system/engines", None, None).await;
        assert_eq!(code, 200);
        let sys_override: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            sys_override["engines"]["claude"]["binary"],
            "claude-override"
        );
        assert_eq!(
            sys_override["engines"]["claude"]["fullAccessHint"],
            "--override-flag 1"
        );

        let launch_ovr = json!({
            "agent": "claude",
            "profileId": pid,
            "name": "cl-ovr",
            "cwd": work_dir.display().to_string(),
            "fullAccess": true,
            "extraArgs": ["--verbose"]
        })
        .to_string();
        let (code, body) =
            http_req(addr, "POST", "/api/v1/instances/launch", None, Some(&launch_ovr)).await;
        assert_eq!(code, 201, "launch override failed: {body}");
        {
            let runs = recorded_runs.lock().unwrap();
            assert_eq!(runs.len(), 4);
            // Stage 166 (M1-2)：override 引擎同样直接 argv 启动、无实例目录
            assert_eq!(
                runs[3]["argv"],
                json!(["claude-override", "--override-flag", "1", "--verbose"])
            );
            assert!(!data.join("instances/cl-ovr").exists());
        }

        mock_server.abort();
    }

    #[tokio::test]
    async fn codex_all_four_instance_endpoints_wrap_with_pane_launcher() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("workspace");
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::create_dir_all(&work_dir).unwrap();

        let sock_path = tmp.path().join("herdr.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();
        let recorded_runs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let recorded_sends = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let restarted_live = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped_live = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runs_srv = recorded_runs.clone();
        let sends_srv = recorded_sends.clone();
        let restarted_srv = restarted_live.clone();
        let stopped_srv = stopped_live.clone();

        let sid_running = "11111111-2222-3333-4444-555555555555";
        let sid_resume_host = "22222222-3333-4444-5555-666666666666";
        let sid_resume_iso = "33333333-4444-5555-6666-777777777777";

        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let cwd_clone = mock_cwd.clone();
                let runs_c = runs_srv.clone();
                let sends_c = sends_srv.clone();
                let restarted_c = restarted_srv.clone();
                let stopped_c = stopped_srv.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "server.status" => json!({ "version": "0.2.0", "live": 1 }),
                        "terminal.run" => {
                            runs_c.lock().unwrap().push(req["params"].clone());
                            json!({
                                "address": "t-new",
                                "name": req["params"]["name"],
                                "labels": req["params"]["labels"],
                                "argv": req["params"]["argv"],
                                "cwd": cwd_clone,
                                "state": "live",
                                "pid": 90001,
                                "foreground": { "pid": 90001, "argv": ["/bin/bash"] },
                                "status": { "state": "idle" },
                                "turn": 0
                            })
                        }
                        "terminal.list" => json!({
                            "terminals": [{
                                "address": "t-codex",
                                "name": "codex-live",
                                "labels": { "agent_panel.agent": "codex", "agent_panel.session_id": sid_running },
                                "argv": ["/bin/bash"],
                                "cwd": cwd_clone,
                                "state": "live",
                                "pid": 90010,
                                "foreground": { "pid": 90011, "argv": ["codex", "--remote", "unix:///tmp/codex-pane-x/codex.sock", "resume", sid_running] },
                                "status": { "state": "idle" },
                                "turn": 1
                            }]
                        }),
                        "terminal.get" => {
                            let target = req["params"]["terminal"].as_str().unwrap_or("");
                            if target == "t-new" {
                                json!({
                                    "address": "t-new",
                                    "name": "codex-new",
                                    "labels": {},
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "pid": 90001,
                                    "foreground": { "pid": 90001, "argv": ["/bin/bash"] },
                                    "status": null,
                                    "turn": 0
                                })
                            } else if restarted_c.load(std::sync::atomic::Ordering::SeqCst) && !stopped_c.load(std::sync::atomic::Ordering::SeqCst) {
                                // Stage 166：共享重启先停前台 agent 再发送，停止探查须先看到 shell 前台
                                json!({
                                    "address": "t-codex",
                                    "name": "codex-live",
                                    "labels": { "agent_panel.agent": "codex", "agent_panel.session_id": sid_running },
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "pid": 90010,
                                    "foreground": { "pid": 90020, "argv": ["codex", "--remote", "unix:///tmp/codex-pane-r/codex.sock", "resume", sid_running] },
                                    "status": { "state": "idle" },
                                    "turn": 2
                                })
                            } else if stopped_c.load(std::sync::atomic::Ordering::SeqCst) {
                                json!({
                                    "address": "t-codex",
                                    "name": "codex-live",
                                    "labels": { "agent_panel.agent": "codex", "agent_panel.session_id": sid_running },
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "pid": 90010,
                                    "foreground": { "pid": 90010, "argv": ["/bin/bash"] },
                                    "status": null,
                                    "turn": 1
                                })
                            } else {
                                json!({
                                    "address": "t-codex",
                                    "name": "codex-live",
                                    "labels": { "agent_panel.agent": "codex", "agent_panel.session_id": sid_running },
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "pid": 90010,
                                    "foreground": { "pid": 90011, "argv": ["bash", "/opt/scripts/codex-pane-launch.sh", "codex", "--remote", "unix:///tmp/codex-pane-x/codex.sock", "resume", sid_running] },
                                    "status": { "state": "idle" },
                                    "turn": 1
                                })
                            }
                        }
                        "terminal.send" => {
                            let text = req["params"]["text"].as_str().unwrap_or("");
                            if req["params"]["terminal"].as_str() == Some("codex-live")
                                && text.contains("run-session.sh")
                            {
                                stopped_c.store(false, std::sync::atomic::Ordering::SeqCst);
                            }
                            if req["params"]["terminal"].as_str() == Some("codex-live")
                                && text.contains("codex-pane-launch.sh")
                                && text.contains("resume")
                            {
                                stopped_c.store(false, std::sync::atomic::Ordering::SeqCst);
                                restarted_c.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            sends_c.lock().unwrap().push(req["params"].clone());
                            json!({ "status": "working", "turn": 2 })
                        }
                        "terminal.keys" => json!({ "status": "idle", "turn": 2 }),
                        "terminal.set_labels" | "terminal.label" => json!({
                            "address": "t-codex",
                            "name": "codex-live",
                            "labels": req["params"]["labels"],
                            "argv": ["/bin/bash"],
                            "cwd": cwd_clone,
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 1
                        }),
                        "terminal.interrupt" => {
                            stopped_c.store(true, std::sync::atomic::Ordering::SeqCst);
                            json!({ "outcome": "stopped" })
                        }
                        "terminal.read" => json!({ "text": "› ", "complete": true, "how": "screen" }),
                        "terminal.kill" => json!({ "address": "t-codex", "state": "finished" }),
                        "terminal.rm" => json!({ "removed": "t-codex" }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg.clone(),
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state_for_test = state.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let expected_launcher = crate::engines::resolve_pane_launcher_from_paths(
            &cfg.data_dir,
            &cfg.user_home,
            AgentKind::Codex,
        )
        .expect("codex-pane-launch.sh must resolve")
        .display()
        .to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            None,
            Some(r#"{"agent":"codex","name":"Codex Launch","apiKey":"sk-codex-test-1111"}"#),
        )
        .await;
        assert_eq!(code, 201, "create codex profile failed: {body}");
        let pid = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 1. launch_instance
        let launch_body = json!({
            "agent": "codex",
            "profileId": pid,
            "name": "cdx-launch",
            "cwd": work_dir.display().to_string(),
            "fullAccess": true
        })
        .to_string();
        let (code, body) =
            http_req(addr, "POST", "/api/v1/instances/launch", None, Some(&launch_body)).await;
        assert_eq!(code, 201, "codex launch failed: {body}");
        {
            // Stage 166 (M1-2)：codex ApiKey launch 直接以 pane launcher argv 启动，
            // 不创建 instances/<name>/。
            let runs = recorded_runs.lock().unwrap();
            assert_eq!(
                runs.last().unwrap()["argv"],
                json!([expected_launcher, "codex", "--dangerously-bypass-approvals-and-sandbox"])
            );
            assert!(!cfg.instances_dir().join("cdx-launch").exists());
        }

        // 2a. resume_session (host-default, no profileId)
        let resume_host_body = json!({
            "agent": "codex",
            "sessionId": sid_resume_host,
            "cwd": work_dir.display().to_string(),
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            None,
            Some(&resume_host_body),
        )
        .await;
        assert_eq!(code, 201, "codex host resume failed: {body}");
        {
            let sends = recorded_sends.lock().unwrap();
            let text = sends.last().unwrap()["text"].as_str().unwrap();
            assert!(
                text.contains(&format!(
                    "'{expected_launcher}' 'codex' 'resume' '--dangerously-bypass-approvals-and-sandbox' '{sid_resume_host}'"
                )),
                "host resume send must wrap with launcher: {text}"
            );
        }

        // 2b. resume_session (non-native profileId) -> D-112: 400 rejected (historical resume is native-only)
        let resume_iso_body = json!({
            "agent": "codex",
            "sessionId": sid_resume_iso,
            "profileId": pid,
            "name": "cdx-iso-res",
            "cwd": work_dir.display().to_string(),
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            None,
            Some(&resume_iso_body),
        )
        .await;
        assert_eq!(code, 400, "D-112 non-native resume must be rejected: {body}");
        assert!(body.contains("已取消选鉴权恢复"), "unexpected body: {body}");
        assert!(!cfg.instances_dir().join("cdx-iso-res").exists());

        // 3. switch_instance_profile (API live session) -> D-112 M16: 409 rejected
        let sends_before_switch = recorded_sends.lock().unwrap().len();
        let switch_body = json!({
            "profileId": pid,
            "sessionId": sid_running,
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/codex-live/switch-profile",
            None,
            Some(&switch_body),
        )
        .await;
        assert_eq!(code, 409, "D-112 M16 API live switch must 409: {body}");
        assert!(
            body.contains("第三方 API 会话不支持原壳换号")
                || body.contains("禁止切换至第三方 API 账号卡"),
            "unexpected body: {body}"
        );
        assert_eq!(
            recorded_sends.lock().unwrap().len(),
            sends_before_switch,
            "rejected API switch must not send any command"
        );

        // 4. restart_instance（模拟已由 launch/旧流程绑定 API 卡的运行实例记录）
        state_for_test
            .db
            .upsert_instance(&crate::models::StoredInstanceRecord {
                name: "codex-live".to_string(),
                herdr_address: Some("t-codex".to_string()),
                agent: AgentKind::Codex,
                profile_id: pid.clone(),
                profile_name: "Codex Launch".to_string(),
                cwd: work_dir.display().to_string(),
                profile_dir: String::new(),
                extra_args: vec![],
                created_at: chrono::Utc::now().to_rfc3339(),
            })
            .unwrap();
        let restart_body = json!({
            "sessionId": sid_running,
            "fullAccess": false
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/codex-live/restart",
            None,
            Some(&restart_body),
        )
        .await;
        assert_eq!(code, 200, "codex restart failed: {body}");
        {
            // Stage 166 (M1-2)：绑定 API 卡的重启经共享副本共用流程直接发送
            // launcher resume 命令（fullAccess=false 时 resume 段不带全权旗标）；
            // env 段含 CODEX_HOME 指向共享副本。
            let sends = recorded_sends.lock().unwrap();
            let text = sends.last().unwrap()["text"].as_str().unwrap();
            assert!(
                text.contains(&expected_launcher)
                    && text.contains("'codex'")
                    && text.contains("'resume'")
                    && text.contains(sid_running),
                "API restart send must wrap resume with launcher: {text}"
            );
            assert!(
                text.contains("CODEX_HOME="),
                "API restart send must carry CODEX_HOME env: {text}"
            );
            assert!(
                !text.contains(&format!("'{sid_running}' '--dangerously-bypass-approvals-and-sandbox'"))
                    && !text.contains(&format!("'{sid_running}' --dangerously-bypass-approvals-and-sandbox")),
                "API restart (fullAccess=false) resume must omit fullAccess: {text}"
            );
            assert!(!text.contains("run-session.sh"), "API restart must not use run-session.sh: {text}");
        }

        mock_server.abort();
    }

    #[tokio::test]
    async fn host_default_launch_and_resume_skip_isolated_dir_and_pass_runtime_flags() {
        use std::sync::{Arc, Mutex};

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();

        let host_codex_toml = "model = \"original-host-model\"\n";
        fs::write(home.join(".codex/config.toml"), host_codex_toml).unwrap();
        let host_agy_settings = "{\"model\":\"gemini-2.5-pro\"}\n";
        fs::write(home.join(".gemini/antigravity-cli/settings.json"), host_agy_settings).unwrap();

        let recorded_runs: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_sends: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let runs_ref = recorded_runs.clone();
        let sends_ref = recorded_sends.clone();
        let sock_path = tmp.path().join("herdr-i137-hd.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();

        let mock_server = tokio::spawn(async move {
            let mut seq = 10u32;
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let runs_c = runs_ref.clone();
                let sends_c = sends_ref.clone();
                let cwd_clone = mock_cwd.clone();
                seq += 1;
                let addr_str = format!("t-hd-{seq}");
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "terminal.list" => json!({ "terminals": [] }),
                        "terminal.run" => {
                            runs_c.lock().unwrap().push(req["params"].clone());
                            json!({
                                "address": addr_str,
                                "name": req["params"]["name"],
                                "labels": req["params"]["labels"],
                                "argv": req["params"]["argv"],
                                "cwd": cwd_clone,
                                "state": "live",
                                "pid": 91000,
                                "foreground": { "pid": 91001, "argv": req["params"]["argv"] },
                                "status": { "state": "idle" },
                                "turn": 0
                            })
                        }
                        "terminal.send" => {
                            sends_c.lock().unwrap().push(req["params"].clone());
                            json!({ "status": "working", "turn": 1 })
                        }
                        "terminal.get" => json!({
                            "address": req["params"]["terminal"],
                            "name": "hd-live",
                            "labels": {},
                            "argv": ["codex"],
                            "cwd": cwd_clone,
                            "state": "live",
                            "pid": 91000,
                            "foreground": { "pid": 91001, "argv": ["codex"] },
                            "status": { "state": "idle" },
                            "turn": 0
                        }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                });
            }
        });

        let (addr, state) = spawn_test_app(home.clone(), data.clone(), sock_path).await;
        let cli_status = |bin: &str| crate::models::CliStatus {
            name: bin.to_string(),
            binary: bin.to_string(),
            installed: true,
            path: None,
            version: None,
        };
        let created = crate::api::system::reconcile_builtin_host_default_accounts(
            &state.db,
            &state.crypto,
            &state.config,
            &[cli_status("codex"), cli_status("agy")],
        );
        assert_eq!(created, 2);

        state
            .db
            .update_runtime_settings(
                "builtin-host-codex",
                Some(&crate::models::ProfileRuntimeSettings {
                    default_model: Some("gpt-5.3-codex".into()),
                    default_thinking_level: Some("high".into()),
                    auto_compact_trigger_tokens: Some(400_000),
                    ..Default::default()
                }),
                "2026-12-03T00:00:00Z",
            )
            .unwrap();
        state
            .db
            .update_runtime_settings(
                "builtin-host-antigravity",
                Some(&crate::models::ProfileRuntimeSettings {
                    default_model: Some("gemini-2.5-pro".into()),
                    default_thinking_level: Some("high".into()),
                    ..Default::default()
                }),
                "2026-12-03T00:00:00Z",
            )
            .unwrap();
        super::profiles::agy_disk_cache_write(
            &data,
            &[crate::models::RuntimeModelOption {
                id: "gemini-2.5-pro".into(),
                name: Some("Gemini 2.5 Pro".into()),
                context_window: None,
                reasoning_levels: Some(vec!["low".into(), "high".into()]),
            }],
        )
        .unwrap();

        let expected_launcher = crate::engines::resolve_pane_launcher_from_paths(
            &state.config.data_dir,
            &state.config.user_home,
            AgentKind::Codex,
        )
        .expect("codex-pane-launch.sh must resolve")
        .display()
        .to_string();

        // 1. Host-default codex launch_instance
        let launch_codex = json!({
            "agent": "codex",
            "profileId": "builtin-host-codex",
            "name": "hd-codex-launch",
            "cwd": work_dir.display().to_string(),
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/launch",
            Some("top-secret"),
            Some(&launch_codex),
        )
        .await;
        assert_eq!(code, 201, "codex host-default launch failed: {body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(view["profileDir"].is_null(), "host-default must omit profileDir: {view}");
        assert!(!state.config.instances_dir().join("hd-codex-launch").exists());
        {
            let runs = recorded_runs.lock().unwrap();
            let run = runs.last().unwrap();
            assert_eq!(
                run["argv"],
                json!([
                    expected_launcher,
                    "codex",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--model",
                    "gpt-5.3-codex",
                    "-c",
                    "model_reasoning_effort=high",
                    "-c",
                    "model_auto_compact_token_limit=400000"
                ])
            );
            assert!(run["labels"].get("agent_panel.instance_dir").is_none());
            assert_eq!(run["env"]["CODEX_SHIM_BYPASS"], "1");
            assert!(run["env"].get("CODEX_HOME").is_none());
        }

        // 2. Host-default codex resume_session
        let sid_codex = "11111111-2222-3333-4444-555555555555";
        let resume_codex = json!({
            "agent": "codex",
            "sessionId": sid_codex,
            "profileId": "builtin-host-codex",
            "name": "hd-codex-resume",
            "cwd": work_dir.display().to_string(),
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            Some("top-secret"),
            Some(&resume_codex),
        )
        .await;
        assert_eq!(code, 201, "codex host-default resume failed: {body}");
        let view_res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(view_res["profileDir"].is_null(), "host-default resume must omit profileDir: {view_res}");
        assert!(!state.config.instances_dir().join("hd-codex-resume").exists());
        {
            // D-112 历史恢复统一走新建 bash 壳 + 宿主原生命令，只传环境，不再携带模型/档位旗标。
            let runs = recorded_runs.lock().unwrap();
            let run = runs.last().unwrap();
            assert_eq!(run["argv"], json!(["/bin/bash"]));
            assert!(run["labels"].get("agent_panel.instance_dir").is_none());
            let sends = recorded_sends.lock().unwrap();
            let text = sends.last().unwrap()["text"].as_str().unwrap();
            assert!(
                text.contains(&format!("'{expected_launcher}'"))
                    && text.contains("'codex'")
                    && text.contains("'resume'")
                    && text.contains(&format!("'{sid_codex}'")),
                "host resume send must wrap resume with pane launcher: {text}"
            );
            assert!(
                !text.contains("--model")
                    && !text.contains("gpt-5.3-codex")
                    && !text.contains("model_reasoning_effort")
                    && !text.contains("model_auto_compact_token_limit"),
                "D-112 historical resume must not pass model/effort/compact flags: {text}"
            );
        }

        // 3. Host-default antigravity launch_instance + resume_session
        let launch_agy = json!({
            "agent": "antigravity",
            "profileId": "builtin-host-antigravity",
            "name": "hd-agy-launch",
            "cwd": work_dir.display().to_string(),
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/launch",
            Some("top-secret"),
            Some(&launch_agy),
        )
        .await;
        assert_eq!(code, 201, "agy host-default launch failed: {body}");
        let view_agy_l: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(view_agy_l["profileDir"].is_null());
        assert!(!state.config.instances_dir().join("hd-agy-launch").exists());
        {
            let runs = recorded_runs.lock().unwrap();
            let run = runs.last().unwrap();
            assert_eq!(
                run["argv"],
                json!([
                    "agy",
                    "--dangerously-skip-permissions",
                    "--settings",
                    "{\"model\":\"gemini-2.5-pro (High)\"}"
                ])
            );
            assert_eq!(run["env"]["HOME"], home.display().to_string());
            assert_eq!(run["env"]["AGY_SHIM_BYPASS"], "1");
        }

        let sid_agy = "22222222-2222-3333-4444-555555555555";
        let resume_agy = json!({
            "agent": "antigravity",
            "sessionId": sid_agy,
            "profileId": "builtin-host-antigravity",
            "name": "hd-agy-resume",
            "cwd": work_dir.display().to_string(),
            "fullAccess": false
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            Some("top-secret"),
            Some(&resume_agy),
        )
        .await;
        assert_eq!(code, 201, "agy host-default resume failed: {body}");
        let view_agy_r: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(view_agy_r["profileDir"].is_null());
        assert!(!state.config.instances_dir().join("hd-agy-resume").exists());
        {
            let runs = recorded_runs.lock().unwrap();
            let run = runs.last().unwrap();
            assert_eq!(run["argv"], json!(["/bin/bash"]));
            let sends = recorded_sends.lock().unwrap();
            let text = sends.last().unwrap()["text"].as_str().unwrap();
            assert!(
                text.contains("'agy'")
                    && text.contains("'--conversation'")
                    && text.contains(&format!("'{sid_agy}'")),
                "agy host resume must resume same conversation: {text}"
            );
            assert!(
                !text.contains("gemini-2.5-pro")
                    && !text.contains("--model")
                    && !text.contains("--effort"),
                "D-112 agy historical resume must not pass model/effort flags: {text}"
            );
        }

        // Host config files must remain byte-identical (never overwritten on host-default launch/resume).
        assert_eq!(
            fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
            host_codex_toml
        );
        assert_eq!(
            fs::read_to_string(home.join(".gemini/antigravity-cli/settings.json")).unwrap(),
            host_agy_settings
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn launch_and_resume_surface_fast_exit_errors_and_clean_up() {
        use std::sync::{Arc, Mutex};

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&home).unwrap();

        let removed_terms: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let rms_ref = removed_terms.clone();
        let sock_path = tmp.path().join("herdr-fast-exit.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();

        let mock_server = tokio::spawn(async move {
            let mut seq = 0u32;
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let rms_c = rms_ref.clone();
                let cwd_clone = mock_cwd.clone();
                seq += 1;
                let addr_str = format!("t-fail-{seq}");
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "terminal.list" => json!({ "terminals": [] }),
                        "terminal.run" => json!({
                            "address": addr_str,
                            "name": req["params"]["name"],
                            "labels": req["params"]["labels"],
                            "argv": req["params"]["argv"],
                            "cwd": cwd_clone,
                            "state": "live",
                            "pid": 92000,
                            "status": { "state": "idle" },
                            "turn": 0
                        }),
                        "terminal.get" => json!({
                            "address": req["params"]["terminal"],
                            "name": "fast-fail",
                            "labels": {},
                            "argv": ["codex"],
                            "cwd": cwd_clone,
                            "state": "finished",
                            "exit_code": 2,
                            "reason": "cli_error",
                            "pid": 92000,
                            "status": null,
                            "turn": 0
                        }),
                        "terminal.read" => json!({
                            "text": "error: unexpected argument '--bad-flag' found\nUsage: codex [OPTIONS]",
                            "complete": true,
                            "how": "screen"
                        }),
                        "terminal.rm" => {
                            let target = req["params"]["terminal"].as_str().unwrap_or("").to_string();
                            rms_c.lock().unwrap().push(target.clone());
                            json!({ "removed": target })
                        }
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                });
            }
        });

        let (addr, state) = spawn_test_app(home, data, sock_path).await;
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"codex","name":"Codex FastExit","apiKey":"sk-codex-fast-exit"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let pid = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 1. launch_instance fast exit -> 400 + cleans up herdr terminal, DB record, and instance dir
        let launch_body = json!({
            "agent": "codex",
            "profileId": pid,
            "name": "fast-exit-launch",
            "cwd": work_dir.display().to_string(),
            "extraArgs": ["--bad-flag"]
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/launch",
            Some("top-secret"),
            Some(&launch_body),
        )
        .await;
        assert_eq!(code, 400, "fast exit launch must return 400: {body}");
        let err: serde_json::Value = serde_json::from_str(&body).unwrap();
        let msg = err["error"].as_str().unwrap();
        assert!(msg.contains("退出码 2"), "missing exit code in error: {msg}");
        assert!(
            msg.contains("unexpected argument '--bad-flag'"),
            "missing screen snippet in error: {msg}"
        );
        assert!(!state.config.instances_dir().join("fast-exit-launch").exists());
        assert!(state.db.get_instance("fast-exit-launch").unwrap().is_none());

        // 2. resume_session fast exit -> 400 + cleans up herdr terminal, DB record, and instance dir
        // D-112：历史会话恢复统一走宿主原生环境（不带 profileId）。
        let resume_body = json!({
            "agent": "codex",
            "sessionId": "33333333-2222-3333-4444-555555555555",
            "name": "fast-exit-resume",
            "cwd": work_dir.display().to_string(),
            "extraArgs": ["--bad-flag"]
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            Some("top-secret"),
            Some(&resume_body),
        )
        .await;
        assert_eq!(code, 400, "fast exit resume must return 400: {body}");
        let err2: serde_json::Value = serde_json::from_str(&body).unwrap();
        let msg2 = err2["error"].as_str().unwrap();
        assert!(msg2.contains("退出码 2"), "missing exit code in resume error: {msg2}");
        assert!(
            msg2.contains("unexpected argument '--bad-flag'"),
            "missing screen snippet in resume error: {msg2}"
        );
        assert!(!state.config.instances_dir().join("fast-exit-resume").exists());
        assert!(state.db.get_instance("fast-exit-resume").unwrap().is_none());
        assert_eq!(removed_terms.lock().unwrap().len(), 2, "both failed terminals must be removed");

        mock_server.abort();
    }

    #[tokio::test]
    async fn active_projects_endpoint_parses_codinghub_projects_file_readonly() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let projects_file = tmp.path().join("projects.json");
        let proj_alpha = tmp.path().join("alpha");
        let proj_beta = tmp.path().join("beta");
        fs::create_dir_all(&proj_alpha).unwrap();
        fs::create_dir_all(&proj_beta).unwrap();

        let raw_json = serde_json::to_string_pretty(&json!({
            "projects": [
                { "dir": proj_alpha.display().to_string(), "name": "Alpha", "mode": "M" },
                { "path": proj_beta.display().to_string(), "mode": "S" },
                "~/gamma",
                { "dir": proj_alpha.display().to_string(), "name": "Duplicate Alpha" }
            ]
        }))
        .unwrap();
        fs::write(&projects_file, &raw_json).unwrap();

        let _env_guard = scoped_env(
            &crate::sessions::PROJECTS_ENV_LOCK,
            "CODINGHUB_PROJECTS_FILE",
            &projects_file.display().to_string(),
        );
        let (addr, _state) =
            spawn_test_app(home.clone(), data, tmp.path().join("unused-active-proj.sock")).await;

        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/active-projects",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "GET /api/v1/system/active-projects failed: {body}");
        let resp: serde_json::Value = serde_json::from_str(&body).unwrap();
        let projects = resp["projects"].as_array().unwrap();
        assert_eq!(projects.len(), 3, "should dedupe duplicate paths: {resp}");
        assert_eq!(projects[0]["path"], proj_alpha.display().to_string());
        assert_eq!(projects[0]["name"], "Alpha");
        assert_eq!(projects[0]["mode"], "M");
        assert_eq!(projects[1]["path"], proj_beta.display().to_string());
        assert!(projects[1].get("name").is_none());
        assert_eq!(projects[1]["mode"], "S");
        assert_eq!(projects[2]["path"], home.join("gamma").display().to_string());
        assert!(projects[2].get("name").is_none());
        assert!(projects[2].get("mode").is_none());

        // Read-only invariant: projects.json bytes on disk must not change.
        assert_eq!(fs::read_to_string(&projects_file).unwrap(), raw_json);
    }

    // D2 / AT6：subcli 子代理池接口（真实 tmux、随机隔离 socket、临时注册表与 meta）。
    #[tokio::test]
    async fn subcli_pool_endpoint_lists_panes_with_camel_case_fields() {
        if which::which("tmux").is_err() {
            eprintln!("skip: 本机未安装 tmux");
            return;
        }
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let project = tmp.path().join("alpha-project");
        fs::create_dir_all(&project).unwrap();

        let job = "alpha-20261205-001841-eeee";
        let meta_dir = project.join("work/subcli/jobs").join(job);
        fs::create_dir_all(&meta_dir).unwrap();
        fs::write(
            meta_dir.join("meta.json"),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({
                    "job": job,
                    "subcli": "subcli1",
                    "parentName": "leader",
                    "parentTerm": "t-fixture",
                    "parentNativeId": "native-fixture",
                    "cli": "pi",
                    "model": "anthropic/claude-sonnet-4-5",
                    "effort": "high",
                    "role": "write",
                    "status": "running",
                    "title": "API 子代理池",
                    "startedAt": "2026-12-05T00:18:41.000Z",
                    "attempts": 1
                }))
                .unwrap()
            ),
        )
        .unwrap();
        let projects_file = tmp.path().join("projects.json");
        fs::write(
            &projects_file,
            serde_json::to_string(&json!({
                "projects": [{ "dir": project.display().to_string() }]
            }))
            .unwrap(),
        )
        .unwrap();

        let socket = crate::subcli_pool::test_support::TestTmuxSocket::new("p086-s5-api");

        let _projects_env = scoped_env(
            &crate::sessions::PROJECTS_ENV_LOCK,
            "CODINGHUB_PROJECTS_FILE",
            &projects_file.display().to_string(),
        );
        let _socket_env = scoped_env(
            &crate::subcli_pool::test_support::TMUX_SOCKET_ENV_LOCK,
            "CODINGHUB_SUBCLI_TMUX_SOCKET",
            &socket.name,
        );
        let (addr, _state) =
            spawn_test_app(home, data, tmp.path().join("unused-subcli-pool.sock")).await;

        // 遵循路由原有鉴权：无 token 401，带 token 200。
        let (code, _) = http_req(addr, "GET", "/api/v1/instances/subclis", None, None).await;
        assert_eq!(code, 401);
        // AT6：隔离 socket 上尚无 server 时，已鉴权请求必须返回 200 + []。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/instances/subclis",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(
            code, 200,
            "无 server 时 GET /api/v1/instances/subclis 必须 200: {body}"
        );
        let empty: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(empty, json!([]), "无 server 时响应必须为空数组: {body}");

        let pane = socket.tmux_ok(&[
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-s",
            "subcli",
            "-n",
            "alpha-project/leader",
            "--",
            "sleep",
            "60",
        ]);
        socket.tmux_ok(&["set-option", "-w", "-t", &pane, "automatic-rename", "off"]);
        socket.tmux_ok(&["set-option", "-p", "-t", &pane, "@codinghub_job", job]);

        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/instances/subclis",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "GET /api/v1/instances/subclis failed: {body}");
        let entries: serde_json::Value = serde_json::from_str(&body).unwrap();
        let entries = entries.as_array().unwrap();
        assert_eq!(entries.len(), 1, "subcli pane 必须列出: {body}");
        let entry = &entries[0];
        assert_eq!(entry["session"], "subcli");
        assert_eq!(entry["window"], "alpha-project/leader");
        assert_eq!(entry["paneId"], pane);
        assert!(entry["panePid"].as_u64().unwrap_or(0) > 0);
        assert_eq!(entry["paneDead"], false);
        assert_eq!(entry["job"], job);
        assert_eq!(entry["metaFound"], true);
        assert_eq!(entry["projectDir"], project.display().to_string());
        assert_eq!(entry["projectName"], "alpha-project");
        assert_eq!(entry["subcli"], "subcli1");
        assert_eq!(entry["parentName"], "leader");
        assert_eq!(entry["parentTerm"], "t-fixture");
        assert_eq!(entry["parentNativeId"], "native-fixture");
        assert_eq!(entry["cli"], "pi");
        assert_eq!(entry["model"], "anthropic/claude-sonnet-4-5");
        assert_eq!(entry["effort"], "high");
        assert_eq!(entry["role"], "write");
        assert_eq!(entry["status"], "running");
        assert_eq!(entry["title"], "API 子代理池");
        assert_eq!(entry["startedAt"], "2026-12-05T00:18:41.000Z");
        assert_eq!(entry["attempts"], 1);
        assert!(entry["reviewResumes"].is_null());
        assert!(
            entry.get("pane_id").is_none(),
            "响应必须是 camelCase: {body}"
        );
        assert!(entry.get("meta_found").is_none());
    }

    #[tokio::test]
    async fn sessions_endpoint_populates_profile_name_for_running_isolated_host_and_unknown() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("proj");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work_dir).unwrap();

        // 1. Host Claude sessions (one running managed, one running unmanaged, one idle historical)
        let cl_proj = home.join(".claude/projects/-tmp-proj");
        fs::create_dir_all(&cl_proj).unwrap();
        fs::write(
            cl_proj.join("cl-running-0001.jsonl"),
            format!(
                "{{\"sessionId\":\"cl-running-0001\",\"cwd\":\"{}\",\"type\":\"user\",\"message\":{{\"content\":\"Running managed\"}}}}\n",
                work_dir.display()
            ),
        )
        .unwrap();
        fs::write(
            cl_proj.join("cl-unmanaged-0002.jsonl"),
            format!(
                "{{\"sessionId\":\"cl-unmanaged-0002\",\"cwd\":\"{}\",\"type\":\"user\",\"message\":{{\"content\":\"Running unmanaged\"}}}}\n",
                work_dir.display()
            ),
        )
        .unwrap();
        fs::write(
            cl_proj.join("cl-idle-0003.jsonl"),
            format!(
                "{{\"sessionId\":\"cl-idle-0003\",\"cwd\":\"{}\",\"type\":\"user\",\"message\":{{\"content\":\"Host idle\"}}}}\n",
                work_dir.display()
            ),
        )
        .unwrap();

        // 2. Historical Pi session (non-zero-copy -> None)
        let pi_dir = home.join(".pi/agent/sessions/p1");
        fs::create_dir_all(&pi_dir).unwrap();
        fs::write(
            pi_dir.join("2026-12-03_pi-hist-0004.jsonl"),
            format!(
                "{{\"type\":\"session\",\"id\":\"pi-hist-0004\",\"cwd\":\"{}\"}}\n",
                work_dir.display()
            ),
        )
        .unwrap();

        let sock_path = tmp.path().join("herdr-i155.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();

        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let cwd_clone = mock_cwd.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "terminal.list" => json!({
                            "terminals": [
                                {
                                    "address": "t-managed",
                                    "name": "inst-work-claude",
                                    "labels": {
                                        "agent_panel.managed": "true",
                                        "agent_panel.agent": "claude",
                                        "agent_panel.profile_name": "Work Claude Card",
                                        "agent_panel.session_id": "cl-running-0001"
                                    },
                                    "argv": ["claude", "--resume", "cl-running-0001"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "foreground": { "pid": 44001, "argv": ["claude", "--resume", "cl-running-0001"] }
                                },
                                {
                                    "address": "t-unmanaged",
                                    "name": "ext-claude-term",
                                    "labels": {},
                                    "argv": ["claude", "--resume", "cl-unmanaged-0002"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "foreground": { "pid": 44002, "argv": ["claude", "--resume", "cl-unmanaged-0002"] }
                                }
                            ]
                        }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                });
            }
        });

        let (addr, _state) = spawn_test_app(home.clone(), data, sock_path).await;

        // Create isolated Codex zero-copy account (home/.codex does not exist -> real sessions/ dir)
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("top-secret"),
            Some(r#"{"agent":"codex","name":"Codex Iso Card","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create codex isolated account failed: {body}");
        let cx_iso_dir = std::path::PathBuf::from(
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["accountDir"]
                .as_str()
                .unwrap(),
        );
        let cx_iso_day = cx_iso_dir.join("sessions/2026/12/03");
        fs::create_dir_all(&cx_iso_day).unwrap();
        fs::write(
            cx_iso_day.join("rollout-2026-12-03-cx-iso-0005.jsonl"),
            format!(
                "{{\"timestamp\":\"2026-12-03T10:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"cx-iso-0005\",\"cwd\":\"{}\"}}}}\n",
                work_dir.display()
            ),
        )
        .unwrap();

        // Create host-default Claude account + symlinked secondary Claude account (must NOT steal host sessions!)
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"Claude Host Default","mode":"host_default"}"#),
        )
        .await;
        assert_eq!(code, 201, "create claude host_default failed: {body}");

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"Claude Symlink Sec","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create claude symlink sec failed: {body}");

        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/sessions?limit=50",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "GET /api/v1/sessions failed: {body}");
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let find_sess = |sid: &str| {
            list.iter()
                .find(|s| s["sessionId"] == sid)
                .unwrap_or_else(|| panic!("missing session {sid} in {list:?}"))
                .clone()
        };

        let managed_cl = find_sess("cl-running-0001");
        assert_eq!(managed_cl["runningInstanceName"], "inst-work-claude");
        assert_eq!(
            managed_cl["profileName"], "Work Claude Card",
            "running instance Profile must override shared host disk dir"
        );

        let unmanaged_cl = find_sess("cl-unmanaged-0002");
        assert_eq!(unmanaged_cl["runningInstanceName"], "ext-claude-term");
        assert_eq!(
            unmanaged_cl["profileName"], "宿主默认",
            "external unmanaged terminal must keep disk-resolved 宿主默认"
        );

        let idle_cl = find_sess("cl-idle-0003");
        assert_eq!(idle_cl["profileName"], "宿主默认");

        let iso_cx = find_sess("cx-iso-0005");
        assert_eq!(iso_cx["profileName"], "Codex Iso Card");

        let hist_pi = find_sess("pi-hist-0004");
        assert!(
            hist_pi.get("profileName").is_none() || hist_pi["profileName"].is_null(),
            "historical Pi session must omit profileName: {hist_pi:?}"
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn sessions_endpoint_reproduces_f4_three_same_time_codex_accounts_stay_none_and_handles_running_conflicts() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("proj");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work_dir).unwrap();

        let live_terminals: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let live_srv = live_terminals.clone();
        let sock_path = tmp.path().join("herdr-f4.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();

        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let terms_ref = live_srv.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "terminal.list" => {
                            let terms = terms_ref.lock().unwrap().clone();
                            json!({ "terminals": terms })
                        }
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                });
            }
        });

        let (addr, _state) = spawn_test_app(home.clone(), data, sock_path).await;

        let mut iso_dirs = Vec::new();
        for name in ["Codex Iso 1", "Codex Iso 2", "Codex Iso 3", "Codex Iso 4"] {
            let payload = json!({
                "agent": "codex",
                "name": name,
                "mode": "isolated"
            })
            .to_string();
            let (code, body) = http_req(
                addr,
                "POST",
                "/api/v1/profiles/accounts",
                Some("top-secret"),
                Some(&payload),
            )
            .await;
            assert_eq!(code, 201, "create {name} failed: {body}");
            let dir = std::path::PathBuf::from(
                serde_json::from_str::<serde_json::Value>(&body).unwrap()["accountDir"]
                    .as_str()
                    .unwrap(),
            );
            iso_dirs.push(dir);
        }

        let sid = "11111111-2222-3333-4444-555555555555";
        let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_796_250_000);
        let write_rollout = |dir: &std::path::Path| {
            let p = dir.join(format!("sessions/2026/12/03/rollout-2026-12-03-{sid}.jsonl"));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let mut f = fs::File::create(&p).unwrap();
            writeln!(
                f,
                "{{\"timestamp\":\"2026-12-03T10:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid}\",\"cwd\":\"{}\"}}}}",
                work_dir.display()
            )
            .unwrap();
            f.sync_all().unwrap();
            f.set_modified(fixed_time).unwrap();
        };

        let fetch_profile = || async {
            let (code, body) = http_req(
                addr,
                "GET",
                "/api/v1/sessions?agent=codex&limit=50",
                Some("top-secret"),
                None,
            )
            .await;
            assert_eq!(code, 200, "GET /api/v1/sessions failed: {body}");
            let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
            let item = list
                .into_iter()
                .find(|s| s["sessionId"] == sid)
                .expect("missing codex session");
            item.get("profileName")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };

        // 1. Only 1st isolated account has the session -> shows "Codex Iso 1"
        write_rollout(&iso_dirs[0]);
        assert_eq!(fetch_profile().await.as_deref(), Some("Codex Iso 1"));

        // 2. 2nd isolated account has same-timestamp copy -> None
        write_rollout(&iso_dirs[1]);
        assert_eq!(fetch_profile().await, None);

        // 3. 3rd isolated account has same-timestamp copy (R1 F4!) -> MUST stay None
        write_rollout(&iso_dirs[2]);
        assert_eq!(
            fetch_profile().await,
            None,
            "F4: 3rd same-timestamp record must not overwrite conflict"
        );

        // 4. 4th isolated account has same-timestamp copy -> MUST stay None
        write_rollout(&iso_dirs[3]);
        assert_eq!(fetch_profile().await, None);

        // 5. Running instance + history mixed cases:
        // 5a. External unmanaged terminal (inst_profile_name = None) keeps historical conflict None
        *live_terminals.lock().unwrap() = vec![json!({
            "address": "t-ext",
            "name": "ext-codex",
            "labels": {},
            "argv": ["codex", "resume", sid],
            "cwd": work_dir.display().to_string(),
            "state": "live",
            "status": { "state": "idle" },
            "foreground": { "pid": 51001, "argv": ["codex", "resume", sid] }
        })];
        assert_eq!(
            fetch_profile().await,
            None,
            "unmanaged running terminal without profile must preserve historical conflict None"
        );

        // 5b. Single managed running terminal overrides historical disk conflict
        *live_terminals.lock().unwrap() = vec![json!({
            "address": "t-live-1",
            "name": "inst-codex-1",
            "labels": {
                "agent_panel.managed": "true",
                "agent_panel.agent": "codex",
                "agent_panel.profile_name": "Codex Live Card",
                "agent_panel.session_id": sid
            },
            "argv": ["codex", "resume", sid],
            "cwd": work_dir.display().to_string(),
            "state": "live",
            "status": { "state": "idle" },
            "foreground": { "pid": 51002, "argv": ["codex", "resume", sid] }
        })];
        assert_eq!(fetch_profile().await.as_deref(), Some("Codex Live Card"));

        // 5c. Two live terminals bound to the same session with conflicting Profiles -> forced None
        // Also test an unambiguous historical session conflicted by two running terminals!
        let sid_unambig = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let p_unambig = iso_dirs[0].join(format!(
            "sessions/2026/12/03/rollout-2026-12-03-{sid_unambig}.jsonl"
        ));
        let mut f_unambig = fs::File::create(&p_unambig).unwrap();
        writeln!(
            f_unambig,
            "{{\"timestamp\":\"2026-12-03T10:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid_unambig}\",\"cwd\":\"{}\"}}}}",
            work_dir.display()
        )
        .unwrap();
        *live_terminals.lock().unwrap() = vec![
            json!({
                "address": "t-a",
                "name": "inst-a",
                "labels": {
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "codex",
                    "agent_panel.profile_name": "Codex Live A",
                    "agent_panel.session_id": sid
                },
                "argv": ["codex", "resume", sid],
                "cwd": work_dir.display().to_string(),
                "state": "live",
                "status": { "state": "idle" },
                "foreground": { "pid": 51003, "argv": ["codex", "resume", sid] }
            }),
            json!({
                "address": "t-b",
                "name": "inst-b",
                "labels": {
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "codex",
                    "agent_panel.profile_name": "Codex Live B",
                    "agent_panel.session_id": sid
                },
                "argv": ["codex", "resume", sid],
                "cwd": work_dir.display().to_string(),
                "state": "live",
                "status": { "state": "idle" },
                "foreground": { "pid": 51004, "argv": ["codex", "resume", sid] }
            }),
            json!({
                "address": "t-c",
                "name": "inst-c",
                "labels": {
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "codex",
                    "agent_panel.profile_name": "Codex Live C",
                    "agent_panel.session_id": sid
                },
                "argv": ["codex", "resume", sid],
                "cwd": work_dir.display().to_string(),
                "state": "live",
                "status": { "state": "idle" },
                "foreground": { "pid": 51005, "argv": ["codex", "resume", sid] }
            }),
            json!({
                "address": "t-u1",
                "name": "inst-u1",
                "labels": {
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "codex",
                    "agent_panel.profile_name": "Codex Unambig A",
                    "agent_panel.session_id": sid_unambig
                },
                "argv": ["codex", "resume", sid_unambig],
                "cwd": work_dir.display().to_string(),
                "state": "live",
                "status": { "state": "idle" },
                "foreground": { "pid": 51006, "argv": ["codex", "resume", sid_unambig] }
            }),
            json!({
                "address": "t-u2",
                "name": "inst-u2",
                "labels": {
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "codex",
                    "agent_panel.profile_name": "Codex Unambig B",
                    "agent_panel.session_id": sid_unambig
                },
                "argv": ["codex", "resume", sid_unambig],
                "cwd": work_dir.display().to_string(),
                "state": "live",
                "status": { "state": "idle" },
                "foreground": { "pid": 51007, "argv": ["codex", "resume", sid_unambig] }
            }),
        ];
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/sessions?agent=codex&limit=50",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let item_dup = list.iter().find(|s| s["sessionId"] == sid).unwrap();
        assert!(
            item_dup.get("profileName").is_none() || item_dup["profileName"].is_null(),
            "conflicting live instances must force profileName=None: {item_dup}"
        );
        let item_unambig = list.iter().find(|s| s["sessionId"] == sid_unambig).unwrap();
        assert!(
            item_unambig.get("profileName").is_none() || item_unambig["profileName"].is_null(),
            "conflicting live instances must override disk profile with None: {item_unambig}"
        );

        // 5d. Agreeing live terminals (including one with None + one with Profile, and two with same Profile)
        // plus cross-map conflict (by_agent_sid vs by_sid)
        let sid_cross = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
        let p_cross = iso_dirs[0].join(format!(
            "sessions/2026/12/03/rollout-2026-12-03-{sid_cross}.jsonl"
        ));
        let mut f_cross = fs::File::create(&p_cross).unwrap();
        writeln!(
            f_cross,
            "{{\"timestamp\":\"2026-12-03T10:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid_cross}\",\"cwd\":\"{}\"}}}}",
            work_dir.display()
        )
        .unwrap();
        *live_terminals.lock().unwrap() = vec![
            json!({
                "address": "t-same-1",
                "name": "inst-same-1",
                "labels": {},
                "argv": ["codex", "resume", sid],
                "cwd": work_dir.display().to_string(),
                "state": "live",
                "status": { "state": "idle" },
                "foreground": { "pid": 52001, "argv": ["codex", "resume", sid] }
            }),
            json!({
                "address": "t-same-2",
                "name": "inst-same-2",
                "labels": {
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "codex",
                    "agent_panel.profile_name": "Codex Same Card",
                    "agent_panel.session_id": sid
                },
                "argv": ["codex", "resume", sid],
                "cwd": work_dir.display().to_string(),
                "state": "live",
                "status": { "state": "idle" },
                "foreground": { "pid": 52002, "argv": ["codex", "resume", sid] }
            }),
            json!({
                "address": "t-same-3",
                "name": "inst-same-3",
                "labels": {
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "codex",
                    "agent_panel.profile_name": "Codex Same Card",
                    "agent_panel.session_id": sid
                },
                "argv": ["codex", "resume", sid],
                "cwd": work_dir.display().to_string(),
                "state": "live",
                "status": { "state": "idle" },
                "foreground": { "pid": 52003, "argv": ["codex", "resume", sid] }
            }),
            json!({
                "address": "t-cross-agent",
                "name": "inst-cross-agent",
                "labels": {
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "codex",
                    "agent_panel.profile_name": "Cross A",
                    "agent_panel.session_id": sid_cross
                },
                "argv": ["codex", "resume", sid_cross],
                "cwd": work_dir.display().to_string(),
                "state": "live",
                "status": { "state": "idle" },
                "foreground": { "pid": 52004, "argv": ["codex", "resume", sid_cross] }
            }),
            json!({
                "address": "t-cross-sid",
                "name": "inst-cross-sid",
                "labels": {
                    "agent_panel.managed": "true",
                    "agent_panel.profile_name": "Cross B",
                    "agent_panel.session_id": sid_cross
                },
                "argv": ["custom-wrapper"],
                "cwd": work_dir.display().to_string(),
                "state": "live",
                "status": { "state": "idle" },
                "foreground": { "pid": 52005, "argv": ["custom-wrapper"] }
            }),
        ];
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/sessions?agent=codex&limit=50",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(
            list.iter().find(|s| s["sessionId"] == sid).unwrap()["profileName"],
            "Codex Same Card"
        );
        let item_cross = list.iter().find(|s| s["sessionId"] == sid_cross).unwrap();
        assert!(
            item_cross.get("profileName").is_none() || item_cross["profileName"].is_null(),
            "agent-map vs sid-map conflict must resolve to None: {item_cross}"
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn codex_panel_paths_propagate_pane_full_access_env_and_preserve_explicit_restrictions() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("workspace");
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::create_dir_all(&work_dir).unwrap();

        let sock_path = tmp.path().join("herdr-g1.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();
        let recorded_runs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let recorded_sends = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let stopped_live = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runs_srv = recorded_runs.clone();
        let sends_srv = recorded_sends.clone();
        let stopped_srv = stopped_live.clone();

        let sid_running = "11111111-2222-3333-4444-555555555555";
        let sid_bare_live = "66666666-7777-8888-9999-aaaaaaaaaaaa";
        let sid_resume_host = "22222222-3333-4444-5555-666666666666";
        let sid_resume_hd_prof = "33333333-4444-5555-6666-777777777777";
        let sid_resume_iso = "44444444-5555-6666-7777-888888888888";

        let mock_server = tokio::spawn(async move {
            let mut seq = 0u32;
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let cwd_clone = mock_cwd.clone();
                let runs_c = runs_srv.clone();
                let sends_c = sends_srv.clone();
                let stopped_c = stopped_srv.clone();
                seq += 1;
                let addr_seq = format!("t-g1-{seq}");
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "terminal.run" => {
                            runs_c.lock().unwrap().push(req["params"].clone());
                            json!({
                                "address": addr_seq,
                                "name": req["params"]["name"],
                                "labels": req["params"]["labels"],
                                "argv": req["params"]["argv"],
                                "cwd": cwd_clone,
                                "state": "live",
                                "pid": 93001,
                                "foreground": { "pid": 93001, "argv": req["params"]["argv"] },
                                "status": { "state": "idle" },
                                "turn": 0
                            })
                        }
                        "terminal.list" => json!({
                            "terminals": [
                                {
                                    "address": "t-codex-g1",
                                    "name": "codex-g1-live",
                                    "labels": { "agent_panel.agent": "codex", "agent_panel.session_id": sid_running },
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "pid": 93010,
                                    "foreground": { "pid": 93011, "argv": ["codex", "--remote", "unix:///tmp/codex-pane-g1/codex.sock", "resume", sid_running] },
                                    "status": { "state": "idle" },
                                    "turn": 1
                                },
                                {
                                    "address": "t-codex-bare",
                                    "name": "codex-g1-bare",
                                    "labels": { "agent_panel.agent": "codex", "agent_panel.session_id": sid_bare_live },
                                    "argv": ["codex", "resume", sid_bare_live],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "pid": 93020,
                                    "foreground": { "pid": 93020, "argv": ["codex", "resume", sid_bare_live] },
                                    "status": { "state": "idle" },
                                    "turn": 1
                                }
                            ]
                        }),
                        "terminal.get" => {
                            let target = req["params"]["terminal"].as_str().unwrap_or("");
                            if target == "codex-g1-bare" || target == "t-codex-bare" {
                                json!({
                                    "address": "t-codex-bare",
                                    "name": "codex-g1-bare",
                                    "labels": { "agent_panel.agent": "codex", "agent_panel.session_id": sid_bare_live },
                                    "argv": ["codex", "resume", sid_bare_live],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "pid": 93020,
                                    "foreground": { "pid": 93020, "argv": ["codex", "resume", sid_bare_live] },
                                    "status": { "state": "idle" },
                                    "turn": 1
                                })
                            } else if target.starts_with("t-g1-") {
                                json!({
                                    "address": target,
                                    "name": "g1-new",
                                    "labels": {},
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "pid": 93001,
                                    "foreground": { "pid": 93001, "argv": ["/bin/bash"] },
                                    "status": { "state": "idle" },
                                    "turn": 0
                                })
                            } else if stopped_c.load(std::sync::atomic::Ordering::SeqCst) {
                                json!({
                                    "address": "t-codex-g1",
                                    "name": "codex-g1-live",
                                    "labels": { "agent_panel.agent": "codex", "agent_panel.session_id": sid_running },
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "pid": 93010,
                                    "foreground": { "pid": 93010, "argv": ["/bin/bash"] },
                                    "status": null,
                                    "turn": 1
                                })
                            } else {
                                json!({
                                    "address": "t-codex-g1",
                                    "name": "codex-g1-live",
                                    "labels": { "agent_panel.agent": "codex", "agent_panel.session_id": sid_running },
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "pid": 93010,
                                    "foreground": { "pid": 93011, "argv": ["bash", "/opt/scripts/codex-pane-launch.sh", "codex", "--remote", "unix:///tmp/codex-pane-g1/codex.sock", "resume", sid_running] },
                                    "status": { "state": "idle" },
                                    "turn": 1
                                })
                            }
                        }
                        "terminal.send" => {
                            let text = req["params"]["text"].as_str().unwrap_or("");
                            if text.contains("codex-pane-launch.sh")
                                || text.contains("run-session.sh")
                            {
                                stopped_c.store(false, std::sync::atomic::Ordering::SeqCst);
                            }
                            sends_c.lock().unwrap().push(req["params"].clone());
                            json!({ "status": "working", "turn": 2 })
                        }
                        "terminal.keys" => json!({ "status": "idle", "turn": 2 }),
                        "terminal.set_labels" | "terminal.label" => json!({
                            "address": "t-codex-g1",
                            "name": "codex-g1-live",
                            "labels": req["params"]["labels"],
                            "argv": ["/bin/bash"],
                            "cwd": cwd_clone,
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 1
                        }),
                        "terminal.interrupt" => {
                            stopped_c.store(true, std::sync::atomic::Ordering::SeqCst);
                            json!({ "outcome": "stopped" })
                        }
                        "terminal.read" => json!({ "text": "› ", "complete": true, "how": "screen" }),
                        "terminal.kill" => json!({ "address": "t-codex-g1", "state": "finished" }),
                        "terminal.rm" => json!({ "removed": "t-codex-g1" }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                });
            }
        });

        let (addr, state) = spawn_test_app(home, data.clone(), sock_path).await;
        let cli_status = |bin: &str| crate::models::CliStatus {
            name: bin.to_string(),
            binary: bin.to_string(),
            installed: true,
            path: None,
            version: None,
        };
        crate::api::system::reconcile_builtin_host_default_accounts(
            &state.db,
            &state.crypto,
            &state.config,
            &[cli_status("codex")],
        );

        let expected_launcher = crate::engines::resolve_pane_launcher_from_paths(
            &state.config.data_dir,
            &state.config.user_home,
            AgentKind::Codex,
        )
        .expect("codex-pane-launch.sh must resolve")
        .display()
        .to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"codex","name":"Codex G1 Iso","apiKey":"sk-codex-g1"}"#),
        )
        .await;
        assert_eq!(code, 201, "create codex profile failed: {body}");
        let pid_iso = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        let default_fa = "--dangerously-bypass-approvals-and-sandbox";

        // 1a. launch_instance (isolated) fullAccess=true
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/launch",
            Some("top-secret"),
            Some(&json!({
                "agent": "codex",
                "profileId": pid_iso,
                "name": "g1-launch-fa",
                "cwd": work_dir.display().to_string(),
                "fullAccess": true
            }).to_string()),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        {
            let runs = recorded_runs.lock().unwrap();
            let run = runs.last().unwrap();
            // Stage 166 (M1-2)：直接 launcher argv、无实例目录
            assert_eq!(run["argv"], json!([expected_launcher, "codex", default_fa]));
            assert_eq!(run["env"]["CODINGHUB_PANE_FULL_ACCESS_FLAGS"], default_fa);
            assert!(!state.config.instances_dir().join("g1-launch-fa").exists());
        }

        // 1b. launch_instance (isolated) fullAccess=false + explicit -s/-a
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/launch",
            Some("top-secret"),
            Some(&json!({
                "agent": "codex",
                "profileId": pid_iso,
                "name": "g1-launch-std",
                "cwd": work_dir.display().to_string(),
                "fullAccess": false,
                "extraArgs": ["-s", "read-only", "-a", "on-request"]
            }).to_string()),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        {
            let runs = recorded_runs.lock().unwrap();
            let run = runs.last().unwrap();
            assert_eq!(
                run["argv"],
                json!([expected_launcher, "codex", "-s", "read-only", "-a", "on-request"])
            );
            assert_eq!(run["env"]["CODINGHUB_PANE_FULL_ACCESS_FLAGS"], default_fa);
            assert!(!state.config.instances_dir().join("g1-launch-std").exists());
        }

        // 1c. launch_instance (host-default profile) fullAccess=false + explicit -s/-a
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/launch",
            Some("top-secret"),
            Some(&json!({
                "agent": "codex",
                "profileId": "builtin-host-codex",
                "name": "g1-hd-launch-std",
                "cwd": work_dir.display().to_string(),
                "fullAccess": false,
                "extraArgs": ["-s", "read-only", "-a", "on-request"]
            }).to_string()),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        {
            let runs = recorded_runs.lock().unwrap();
            let run = runs.last().unwrap();
            assert_eq!(
                run["argv"],
                json!([expected_launcher, "codex", "-s", "read-only", "-a", "on-request"])
            );
            assert_eq!(run["env"]["CODINGHUB_PANE_FULL_ACCESS_FLAGS"], default_fa);
        }

        // 2a. resume_session (host-default without profileId) fullAccess=false + --sandbox/--ask-for-approval
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            Some("top-secret"),
            Some(&json!({
                "agent": "codex",
                "sessionId": sid_resume_host,
                "cwd": work_dir.display().to_string(),
                "fullAccess": false,
                "extraArgs": ["--sandbox", "read-only", "--ask-for-approval", "on-request"]
            }).to_string()),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        {
            let sends = recorded_sends.lock().unwrap();
            let text = sends.last().unwrap()["text"].as_str().unwrap();
            let (before_launcher, after_launcher) = text
                .split_once(&format!("'{expected_launcher}'"))
                .expect("host resume must include pane launcher");
            assert!(
                before_launcher.contains(&format!("CODINGHUB_PANE_FULL_ACCESS_FLAGS='{default_fa}'")),
                "host resume must pass CODINGHUB_PANE_FULL_ACCESS_FLAGS before launcher: {text}"
            );
            assert!(
                after_launcher.starts_with(&format!(
                    " 'codex' 'resume' '{sid_resume_host}' '--sandbox' 'read-only' '--ask-for-approval' 'on-request'"
                )),
                "host resume must preserve explicit sandbox/approval flags: {text}"
            );
            assert!(!after_launcher.contains(default_fa));
        }

        // 2b. resume_session (host-default WITH profileId) fullAccess=false + -c restrictions
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            Some("top-secret"),
            Some(&json!({
                "agent": "codex",
                "sessionId": sid_resume_hd_prof,
                "profileId": "builtin-host-codex",
                "name": "g1-hd-prof-resume",
                "cwd": work_dir.display().to_string(),
                "fullAccess": false,
                "extraArgs": ["-c", "approval_policy=\"on-request\"", "-c", "sandbox_mode=\"read-only\""]
            }).to_string()),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        {
            // D-112 统一恢复路径：新建 bash 壳再注入宿主默认命令（不再直接 terminal.run launcher）。
            let sends = recorded_sends.lock().unwrap();
            let text = sends.last().unwrap()["text"].as_str().unwrap();
            let (before_launcher, after_launcher) = text
                .split_once(&format!("'{expected_launcher}'"))
                .expect("host-default resume must include pane launcher");
            assert!(
                before_launcher.contains(&format!("CODINGHUB_PANE_FULL_ACCESS_FLAGS='{default_fa}'")),
                "host resume must pass CODINGHUB_PANE_FULL_ACCESS_FLAGS before launcher: {text}"
            );
            assert!(
                after_launcher.starts_with(&format!(
                    " 'codex' 'resume' '{sid_resume_hd_prof}' '-c' 'approval_policy=\"on-request\"' '-c' 'sandbox_mode=\"read-only\"'"
                )),
                "host resume must preserve explicit -c restrictions: {text}"
            );
            assert!(!after_launcher.contains(default_fa));
        }

        // 2c. resume_session (non-native profileId) -> D-112: 400 rejected
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            Some("top-secret"),
            Some(&json!({
                "agent": "codex",
                "sessionId": sid_resume_iso,
                "profileId": pid_iso,
                "name": "g1-iso-resume",
                "cwd": work_dir.display().to_string(),
                "fullAccess": false,
                "extraArgs": ["--sandbox", "read-only", "--ask-for-approval", "on-request"]
            }).to_string()),
        )
        .await;
        assert_eq!(code, 400, "D-112 non-native resume must be rejected: {body}");
        assert!(body.contains("已取消选鉴权恢复"), "unexpected body: {body}");
        assert!(!state.config.instances_dir().join("g1-iso-resume").exists());

        // 3. switch_instance_profile on API live session -> D-112 M16: 409 rejected
        let sends_before_switch = recorded_sends.lock().unwrap().len();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/codex-g1-live/switch-profile",
            Some("top-secret"),
            Some(&json!({
                "profileId": pid_iso,
                "sessionId": sid_running,
                "fullAccess": false
            }).to_string()),
        )
        .await;
        assert_eq!(code, 409, "D-112 API live switch must be rejected: {body}");
        assert!(
            body.contains("第三方 API 会话不支持原壳换号")
                || body.contains("禁止切换至第三方 API 账号卡"),
            "unexpected body: {body}"
        );
        assert_eq!(
            recorded_sends.lock().unwrap().len(),
            sends_before_switch,
            "rejected API switch must not send any command"
        );
        // 模拟旧流程/launch 留下的 API 绑定实例记录，供后续 restart_instance 覆盖测试。
        state
            .db
            .upsert_instance(&crate::models::StoredInstanceRecord {
                name: "codex-g1-live".to_string(),
                herdr_address: Some("t-codex-g1".to_string()),
                agent: AgentKind::Codex,
                profile_id: pid_iso.clone(),
                profile_name: "Codex G1 Iso".to_string(),
                cwd: work_dir.display().to_string(),
                profile_dir: String::new(),
                extra_args: vec![],
                created_at: chrono::Utc::now().to_rfc3339(),
            })
            .unwrap();

        // 4. restart_instance fullAccess=false (shell reuse + non-shell rebuild)
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/codex-g1-live/restart",
            Some("top-secret"),
            Some(&json!({
                "sessionId": sid_running,
                "fullAccess": false
            }).to_string()),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        {
            // Stage 166 (M1-2)：API 重启经共享共用流程直接发送 launcher resume
            // 命令（env 段带 pane 旗标、resume 段 fullAccess=false 不带全权旗标）。
            let sends = recorded_sends.lock().unwrap();
            let text = sends.last().unwrap()["text"].as_str().unwrap();
            assert!(
                text.contains(&expected_launcher)
                    && text.contains("'codex'")
                    && text.contains("'resume'")
                    && text.contains(sid_running)
                    && text.contains("CODINGHUB_PANE_FULL_ACCESS_FLAGS=")
                    && text.contains("CODEX_HOME="),
                "API restart send must carry launcher resume + pane/codex env: {text}"
            );
            assert!(!text.contains("run-session.sh"), "API restart must not use run-session.sh: {text}");
            assert!(
                !text.contains(&format!("'{sid_running}' '{default_fa}'"))
                    && !text.contains(&format!("'{sid_running}' {default_fa}")),
                "API restart resume segment must omit fullAccess: {text}"
            );
        }

        // 4b. Non-shell rebuild branches: switch_instance_profile (D-112 API 409) + restart_instance on bare terminal
        let sends_before_bare_switch = recorded_sends.lock().unwrap().len();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/codex-g1-bare/switch-profile",
            Some("top-secret"),
            Some(&json!({
                "profileId": pid_iso,
                "sessionId": sid_bare_live,
                "fullAccess": false
            }).to_string()),
        )
        .await;
        assert_eq!(code, 409, "D-112 bare API switch must be rejected: {body}");
        assert_eq!(
            recorded_sends.lock().unwrap().len(),
            sends_before_bare_switch,
            "rejected bare API switch must not send any command"
        );
        state
            .db
            .upsert_instance(&crate::models::StoredInstanceRecord {
                name: "codex-g1-bare".to_string(),
                herdr_address: Some("t-codex-bare".to_string()),
                agent: AgentKind::Codex,
                profile_id: pid_iso.clone(),
                profile_name: "Codex G1 Iso".to_string(),
                cwd: work_dir.display().to_string(),
                profile_dir: String::new(),
                extra_args: vec![],
                created_at: chrono::Utc::now().to_rfc3339(),
            })
            .unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/codex-g1-bare/restart",
            Some("top-secret"),
            Some(&json!({
                "sessionId": sid_bare_live,
                "fullAccess": false
            }).to_string()),
        )
        .await;
        assert_eq!(code, 200, "bare restart failed: {body}");
        {
            // D-112 后直接 API 绑定重启（无成功 switch 遗留 shell）：bare 非 shell 终端走重建
            // 分支，直接以 launcher argv 启动 resume，不带全权旗标。
            let runs = recorded_runs.lock().unwrap();
            let run = runs.last().unwrap();
            assert_eq!(
                run["argv"],
                json!([expected_launcher, "codex", "resume", sid_bare_live])
            );
            assert_eq!(run["env"]["CODINGHUB_PANE_FULL_ACCESS_FLAGS"], default_fa);
            assert!(!run["argv"].to_string().contains("run-session.sh"));
        }

        // 5. Override data_dir/engines.json and verify CODINGHUB_PANE_FULL_ACCESS_FLAGS updates dynamically across ALL endpoints
        let custom_fa = "--custom-codex-fa";
        let override_json = json!({
            "schemaVersion": 1,
            "engines": {
                "codex": {
                    "kind": "herdrNative",
                    "hcAgent": "codex",
                    "paneLauncher": "codex-pane-launch.sh",
                    "binary": "codex",
                    "fullAccessFlags": [custom_fa],
                    "sessionArg": { "kind": "subcommand", "word": "resume", "valueFlags": ["-s", "--sandbox", "-a", "--ask-for-approval", "-c", "--remote"] },
                    "launchCmd": { "standard": "{binary}", "fullAccess": "{binary} {fullAccessFlags}" },
                    "resumeCmd": { "standard": "{binary} resume {id}", "fullAccess": "{binary} resume {fullAccessFlags} {id}" }
                }
            }
        });
        fs::write(
            data.join("engines.json"),
            serde_json::to_string_pretty(&override_json).unwrap(),
        )
        .unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/launch",
            Some("top-secret"),
            Some(&json!({
                "agent": "codex",
                "profileId": pid_iso,
                "name": "g1-ovr-launch",
                "cwd": work_dir.display().to_string(),
                "fullAccess": false,
                "extraArgs": ["-s", "read-only"]
            }).to_string()),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        {
            let runs = recorded_runs.lock().unwrap();
            let run = runs.last().unwrap();
            assert_eq!(
                run["argv"],
                json!([expected_launcher, "codex", "-s", "read-only"])
            );
            assert_eq!(run["env"]["CODINGHUB_PANE_FULL_ACCESS_FLAGS"], custom_fa);
            assert!(!state.config.instances_dir().join("g1-ovr-launch").exists());
        }

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            Some("top-secret"),
            Some(&json!({
                "agent": "codex",
                "sessionId": "55555555-6666-7777-8888-999999999999",
                "cwd": work_dir.display().to_string(),
                "fullAccess": false,
                "extraArgs": ["--sandbox", "read-only"]
            }).to_string()),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        {
            let sends = recorded_sends.lock().unwrap();
            let text = sends.last().unwrap()["text"].as_str().unwrap();
            let (before_launcher, after_launcher) = text
                .split_once(&format!("'{expected_launcher}'"))
                .expect("override host resume must include pane launcher");
            assert!(
                before_launcher.contains(&format!("CODINGHUB_PANE_FULL_ACCESS_FLAGS='{custom_fa}'")),
                "override host resume must pass updated env: {text}"
            );
            assert!(!text.contains(default_fa));
            assert!(!after_launcher.contains(custom_fa));
        }

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            Some("top-secret"),
            Some(&json!({
                "agent": "codex",
                "sessionId": "77777777-8888-9999-aaaa-bbbbbbbbbbbb",
                "profileId": pid_iso,
                "name": "g1-ovr-iso-resume",
                "cwd": work_dir.display().to_string(),
                "fullAccess": false,
                "extraArgs": ["-s", "read-only"]
            }).to_string()),
        )
        .await;
        assert_eq!(code, 400, "D-112 non-native resume must be rejected after override: {body}");

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/codex-g1-live/switch-profile",
            Some("top-secret"),
            Some(&json!({
                "profileId": pid_iso,
                "sessionId": sid_running,
                "fullAccess": false
            }).to_string()),
        )
        .await;
        assert_eq!(code, 409, "D-112 API live switch must be rejected after override: {body}");

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/codex-g1-live/restart",
            Some("top-secret"),
            Some(&json!({
                "sessionId": sid_running,
                "fullAccess": false
            }).to_string()),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        {
            // Stage 166 (M1-2)：override 后 API 重启同样走共享共用流程直接发送
            // launcher resume 命令（env 段含更新后的 custom pane 旗标、无 default）。
            let sends = recorded_sends.lock().unwrap();
            let text = sends.last().unwrap()["text"].as_str().unwrap();
            assert!(
                text.contains(&expected_launcher)
                    && text.contains("'codex'")
                    && text.contains("'resume'")
                    && text.contains(sid_running)
                    && text.contains(custom_fa),
                "override API restart send must wrap resume with launcher + custom env: {text}"
            );
            assert!(!text.contains(default_fa), "override restart must not carry default flags: {text}");
            assert!(!text.contains("run-session.sh"), "override restart must not use run-session.sh: {text}");
        }

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_omp_providers_is_read_only_grouped_and_leak_free() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let omp_dir = home.join(".omp").join("agent");
        fs::create_dir_all(&omp_dir).unwrap();

        {
            let conn = rusqlite::Connection::open(omp_dir.join("agent.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE auth_credentials (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    provider TEXT NOT NULL,
                    credential_type TEXT,
                    data TEXT,
                    salt TEXT,
                    disabled_cause TEXT,
                    identity_key TEXT
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO auth_credentials (provider, credential_type, data, salt, disabled_cause, identity_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    "kimi-code",
                    "oauth",
                    concat!("sk-", "omp-secret-leak-test-9999"),
                    "salt-omp-secret-leak-test-9999",
                    Option::<String>::None,
                    "identity-omp-secret-leak-test-9999"
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO auth_credentials (provider, credential_type, data, salt, disabled_cause, identity_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    "zhipu-coding-plan",
                    "api_key",
                    concat!("sk-", "omp-secret-leak-test-9999"),
                    "salt-omp-secret-leak-test-9999",
                    Option::<String>::None,
                    "identity-omp-secret-leak-test-9999"
                ],
            )
            .unwrap();
        }
        fs::write(
            omp_dir.join("models.yml"),
            "providers:\n  zhipu-coding-plan:\n    name: 智谱 Coding Plan\n    apiKey: sk-yaml-secret-8888\n",
        )
        .unwrap();
        fs::write(
            omp_dir.join("auth.json"),
            r#"{"kimi-code":{"type":"oauth","key":"sk-json-secret-7777"}}"#,
        )
        .unwrap();
        fs::write(
            omp_dir.join("config.yml"),
            "enabledModels:\n  - kimi-code/k3.1-pro\nmodelRoles:\n  default: kimi-code/k3.1-pro:high\n",
        )
        .unwrap();

        let paths = [
            omp_dir.join("agent.db"),
            omp_dir.join("models.yml"),
            omp_dir.join("auth.json"),
            omp_dir.join("config.yml"),
        ];
        let before: Vec<_> = paths
            .iter()
            .map(|path| {
                (
                    fs::read(path).unwrap(),
                    fs::metadata(path).unwrap().modified().ok(),
                )
            })
            .collect();

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("top-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/omp/providers",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let payload: Value = serde_json::from_str(&body).unwrap();
        let providers = payload["providers"].as_array().unwrap();
        let ids: Vec<_> = providers
            .iter()
            .map(|provider| provider["providerId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["kimi-code", "zhipu-coding-plan"]);
        assert_eq!(providers[0]["authType"], "oauth");
        assert_eq!(providers[0]["configuredModels"][0], "k3.1-pro");
        assert_eq!(providers[1]["displayName"], "智谱 Coding Plan");
        assert_eq!(payload["configSummary"]["defaultModel"], "k3.1-pro");
        assert!(payload["warning"].is_null());

        for secret in [
            concat!("sk-", "omp-secret-leak-test-9999"),
            "sk-yaml-secret-8888",
            "sk-json-secret-7777",
            "salt-omp-secret-leak-test-9999",
            "identity-omp-secret-leak-test-9999",
        ] {
            assert!(!body.contains(secret), "response leaked {secret}: {body}");
        }
        assert!(!body.contains(&home.display().to_string()));

        let after: Vec<_> = paths
            .iter()
            .map(|path| {
                (
                    fs::read(path).unwrap(),
                    fs::metadata(path).unwrap().modified().ok(),
                )
            })
            .collect();
        assert_eq!(before, after, "OMP source files must stay byte- and mtime-identical");

        // 损坏 DB：仍 200 + 非空 warning，且不新增 WAL/SHM/journal 文件。
        let before_entries: Vec<_> = fs::read_dir(&omp_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        fs::write(omp_dir.join("agent.db"), b"definitely not a sqlite database").unwrap();
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/omp/providers",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let payload: Value = serde_json::from_str(&body).unwrap();
        assert!(payload["warning"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(!body.contains(&home.display().to_string()));
        let after_entries: Vec<_> = fs::read_dir(&omp_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        let mut before_sorted = before_entries;
        let mut after_sorted = after_entries;
        before_sorted.sort();
        after_sorted.sort();
        assert_eq!(
            before_sorted, after_sorted,
            "corrupt DB read must not create SQLite sidecar files"
        );
    }

    #[test]
    fn constant_time_eq_handles_equal_unequal_and_empty() {
        assert!(constant_time_eq("top-secret", "top-secret"));
        assert!(constant_time_eq("", ""));
        assert!(!constant_time_eq("top-secret", "top-secreu"));
        assert!(!constant_time_eq("short", "shorter-token"));
        assert!(!constant_time_eq("", "x"));
    }

    #[tokio::test]
    async fn api_error_terminal_locked_serializes_code_and_reason() {
        let err = ApiError::terminal_locked(
            StatusCode::from_u16(423).unwrap(),
            "terminal is locked",
            "rotating",
        );
        assert_eq!(err.code.as_deref(), Some("terminal_locked"));
        assert_eq!(err.reason.as_deref(), Some("rotating"));
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::from_u16(423).unwrap());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "terminal is locked");
        assert_eq!(body["code"], "terminal_locked");
        assert_eq!(body["reason"], "rotating");

        // Plain errors keep the legacy single-key wire shape.
        let plain = ApiError::bad_request("bad input").into_response();
        let bytes = axum::body::to_bytes(plain.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "bad input");
        assert!(body.get("code").is_none());
        assert!(body.get("reason").is_none());
    }

    #[test]
    fn origin_policy_blocks_cross_origin_writes_and_ws_upgrades() {
        // Cross-origin write -> blocked.
        assert!(!origin_request_allowed(
            &Method::POST,
            "/api/v1/profiles",
            Some("http://evil.example:9999"),
            Some("127.0.0.1:7890"),
            None,
        ));
        assert!(!origin_request_allowed(
            &Method::DELETE,
            "/api/v1/profiles/abc",
            Some("https://evil.example"),
            Some("panel.local:7890"),
            None,
        ));
        // Same-origin write -> allowed (exact, differing only by case).
        assert!(origin_request_allowed(
            &Method::POST,
            "/api/v1/profiles",
            Some("http://127.0.0.1:7890"),
            Some("127.0.0.1:7890"),
            None,
        ));
        assert!(origin_request_allowed(
            &Method::PUT,
            "/api/v1/profiles/abc",
            Some("http://PANEL.local:7890"),
            Some("panel.LOCAL:7890"),
            None,
        ));
        // No Origin header (unix-socket / local CLI) -> allowed.
        assert!(origin_request_allowed(
            &Method::POST,
            "/api/v1/profiles",
            None,
            Some("127.0.0.1:7890"),
            None,
        ));
        // Plain GET with cross-origin Origin is not a write -> allowed.
        assert!(origin_request_allowed(
            &Method::GET,
            "/api/v1/profiles",
            Some("http://evil.example:9999"),
            Some("127.0.0.1:7890"),
            None,
        ));
        // WebSocket upgrade via header OR ws path -> blocked cross-origin,
        // allowed same-origin.
        assert!(!origin_request_allowed(
            &Method::GET,
            "/api/v1/instances/t1/ws",
            Some("http://evil.example:9999"),
            Some("127.0.0.1:7890"),
            Some("websocket"),
        ));
        assert!(!origin_request_allowed(
            &Method::GET,
            "/api/v1/instances/t1/ws",
            Some("http://evil.example:9999"),
            Some("127.0.0.1:7890"),
            None,
        ));
        assert!(origin_request_allowed(
            &Method::GET,
            "/api/v1/instances/t1/ws",
            Some("http://127.0.0.1:7890"),
            Some("127.0.0.1:7890"),
            Some("websocket"),
        ));
    }

    #[test]
    fn origin_matches_host_treats_scheme_default_port_as_omitted() {
        // Standard-port origins behind a reverse proxy: the browser sends
        // Origin without a port and Host without a port -> same origin.
        assert!(origin_matches_host(
            "https://hub.example.com",
            "hub.example.com"
        ));
        assert!(origin_matches_host(
            "http://hub.example.com",
            "hub.example.com"
        ));
        // Explicit default port on the Host side matches the implicit
        // scheme default port of the Origin.
        assert!(origin_matches_host(
            "https://hub.example.com",
            "hub.example.com:443"
        ));
        assert!(origin_matches_host(
            "http://hub.example.com",
            "hub.example.com:80"
        ));
        // Explicit non-default Origin port requires the same Host port;
        // neither a bare Host nor the scheme default rescues a mismatch.
        assert!(!origin_matches_host(
            "http://hub.example.com:8080",
            "hub.example.com"
        ));
        assert!(!origin_matches_host(
            "http://hub.example.com:8080",
            "hub.example.com:80"
        ));
        assert!(origin_matches_host(
            "http://hub.example.com:8080",
            "hub.example.com:8080"
        ));
        // Wrong default port / wrong host still reject.
        assert!(!origin_matches_host(
            "https://hub.example.com",
            "hub.example.com:80"
        ));
        assert!(!origin_matches_host(
            "http://hub.example.com",
            "hub.example.com:443"
        ));
        assert!(!origin_matches_host(
            "https://hub.example.com",
            "other.example.com"
        ));
        // Scheme/host case is irrelevant; IPv6 literals compare by value.
        assert!(origin_matches_host(
            "HTTPS://HUB.EXAMPLE.COM",
            "Hub.Example.Com"
        ));
        assert!(origin_matches_host("http://[::1]", "[::1]"));
        assert!(origin_matches_host("http://[::1]", "[::1]:80"));
        assert!(!origin_matches_host("http://[::1]:8080", "[::1]"));

        // The write-request policy built on top inherits the same rule:
        // bare-host reverse-proxy writes pass, explicit-port mismatches 403.
        assert!(origin_request_allowed(
            &Method::POST,
            "/api/v1/profiles",
            Some("https://hub.example.com"),
            Some("hub.example.com"),
            None,
        ));
        assert!(!origin_request_allowed(
            &Method::POST,
            "/api/v1/profiles",
            Some("http://hub.example.com:8080"),
            Some("hub.example.com"),
            None,
        ));
    }

    #[tokio::test]
    async fn api_origin_middleware_blocks_cross_origin_writes_and_ws() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("origin-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let auth = ("Authorization", "Bearer origin-secret");
        let create_body = r#"{"agent":"claude","name":"Origin Test","apiKey":"sk-origin-test-1"}"#;

        // Cross-origin POST with a valid token still rejects 403.
        let (code, body) = http_req_with_headers(
            addr,
            "POST",
            "/api/v1/profiles",
            &[auth, ("Origin", "http://evil.example:9999")],
            Some(create_body),
        )
        .await;
        assert_eq!(code, 403, "cross-origin POST must be 403: {body}");

        // Cross-origin rejection takes precedence over token authentication.
        let (code, body) = http_req_with_headers(
            addr,
            "POST",
            "/api/v1/profiles",
            &[("Origin", "http://evil.example:9999")],
            Some(create_body),
        )
        .await;
        assert_eq!(code, 403, "cross-origin POST without token must be 403: {body}");

        // Same-origin POST (Origin authority equals Host) proceeds.
        let same_origin = format!("http://{addr}");
        let (code, body) = http_req_with_headers(
            addr,
            "POST",
            "/api/v1/profiles",
            &[auth, ("Origin", &same_origin)],
            Some(create_body),
        )
        .await;
        assert_eq!(code, 201, "same-origin POST must proceed: {body}");

        // No Origin header (local CLI / unix-socket style) proceeds.
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("origin-secret"),
            Some(r#"{"agent":"claude","name":"No Origin","apiKey":"sk-origin-test-2"}"#),
        )
        .await;
        assert_eq!(code, 201, "no-Origin POST must proceed: {body}");

        // Cross-origin WebSocket upgrade rejects 403 before upgrade.
        let (code, body) = http_req_with_headers(
            addr,
            "GET",
            "/api/v1/instances/t1/ws",
            &[
                auth,
                ("Origin", "http://evil.example:9999"),
                ("Upgrade", "websocket"),
                ("Connection", "Upgrade"),
            ],
            None,
        )
        .await;
        assert_eq!(code, 403, "cross-origin ws upgrade must be 403: {body}");

        // Plain cross-origin GET (read) is not blocked by the origin policy.
        let (code, body) = http_req_with_headers(
            addr,
            "GET",
            "/api/v1/profiles",
            &[auth, ("Origin", "http://evil.example:9999")],
            None,
        )
        .await;
        assert_eq!(code, 200, "plain GET must proceed: {body}");
    }

    #[tokio::test]
    async fn api_stage134_trash_and_host_liveness_flow() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::{TcpListener, UnixListener};

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let workdir = tmp.path().join("work");
        let sock_path = tmp.path().join("herdr-134.sock");
        fs::create_dir_all(home.join(".claude/projects/demo")).unwrap();
        fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        fs::create_dir_all(&workdir).unwrap();

        let live_sid = "cl-host-live-134";
        let idle_sid = "cl-idle-trash-134";
        let live_file = home.join(format!(".claude/projects/demo/{live_sid}.jsonl"));
        let idle_file = home.join(format!(".claude/projects/demo/{idle_sid}.jsonl"));
        fs::write(
            &live_file,
            format!("{{\"sessionId\":\"{live_sid}\",\"cwd\":\"{}\",\"type\":\"user\"}}\n", workdir.display()),
        )
        .unwrap();
        fs::write(
            &idle_file,
            format!("{{\"sessionId\":\"{idle_sid}\",\"cwd\":\"{}\",\"type\":\"user\"}}\n", workdir.display()),
        )
        .unwrap();

        // 注册当前测试进程真实 PID + starttime 作为 Claude 宿主活进程（零 env 竞态）
        let self_pid = std::process::id();
        let self_stat = fs::read_to_string(format!("/proc/{self_pid}/stat")).unwrap();
        let after_comm = &self_stat[self_stat.rfind(')').unwrap() + 1..];
        let self_start = after_comm.split_whitespace().nth(19).unwrap().to_string();
        let reg_file = home.join(format!(".claude/sessions/{self_pid}.json"));
        fs::write(
            &reg_file,
            json!({
                "pid": self_pid,
                "sessionId": live_sid,
                "procStart": self_start,
                "entrypoint": "sdk-ts"
            })
            .to_string(),
        )
        .unwrap();

        let ulistener = UnixListener::bind(&sock_path).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = ulistener.accept().await {
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "terminal.list" => json!({ "terminals": [] }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. GET /sessions：宿主活进程（非 herdr）必须被标为运行中
        let (code, body) = http_req(addr, "GET", "/api/v1/sessions", None, None).await;
        assert_eq!(code, 200, "{body}");
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let live_item = list.iter().find(|s| s["sessionId"] == live_sid).unwrap();
        assert!(live_item["runningInstanceName"].as_str().unwrap_or("").contains(&self_pid.to_string()));
        let idle_item = list.iter().find(|s| s["sessionId"] == idle_sid).unwrap();
        assert!(idle_item["runningInstanceName"].is_null());

        // 2. POST /sessions/delete 删除宿主活会话 → 409 Conflict
        let body_live = json!({ "items": [{ "agent": "claude", "sessionId": live_sid }] }).to_string();
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(&body_live)).await;
        assert_eq!(code, 409, "host-live session must be refused 409: {body}");
        assert!(live_file.exists());

        // 3. POST /sessions/delete 删除非活会话 → 移入回收站
        let body_idle = json!({ "items": [{ "agent": "claude", "sessionId": idle_sid }] }).to_string();
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(&body_idle)).await;
        assert_eq!(code, 200, "idle delete failed: {body}");
        assert!(!idle_file.exists());

        // 4. GET /sessions/trash 列出该条目
        let (code, body) = http_req(addr, "GET", "/api/v1/sessions/trash", None, None).await;
        assert_eq!(code, 200, "{body}");
        let trash_list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(trash_list.len(), 1);
        assert_eq!(trash_list[0]["sessionId"], idle_sid);

        // 5. 恢复前判活（C536 补充）：同 sessionId 已有活进程时拒绝恢复（409）
        fs::write(
            &reg_file,
            json!({ "pid": self_pid, "sessionId": idle_sid, "procStart": self_start }).to_string(),
        )
        .unwrap();
        let body_restore = json!({ "agent": "claude", "sessionId": idle_sid }).to_string();
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/trash/restore", None, Some(&body_restore)).await;
        assert_eq!(code, 409, "restore must reject when session is live: {body}");

        // 6. 停掉活进程后，若原路径已存在同名文件同样拒绝恢复（409）
        fs::remove_file(&reg_file).unwrap();
        fs::write(&idle_file, "existing").unwrap();
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/trash/restore", None, Some(&body_restore)).await;
        assert_eq!(code, 409, "restore must reject when original path exists: {body}");

        // 7. 清除冲突后正常恢复（200），原文件归位且回收站清空
        fs::remove_file(&idle_file).unwrap();
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/trash/restore", None, Some(&body_restore)).await;
        assert_eq!(code, 200, "restore failed: {body}");
        assert!(idle_file.exists());

        // 8. 再次移入回收站并彻底删除（purge）
        let (code, _) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(&body_idle)).await;
        assert_eq!(code, 200);
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/trash/purge", None, Some(&body_restore)).await;
        assert_eq!(code, 200, "purge failed: {body}");
        let (code, body) = http_req(addr, "GET", "/api/v1/sessions/trash", None, None).await;
        assert_eq!(code, 200);
        let trash_after: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert!(trash_after.is_empty());
    }

    #[tokio::test]
    async fn api_stage134_launch_model_effort_profile_env_and_ignored_hint() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::{TcpListener, UnixListener};

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let workdir = tmp.path().join("work");
        let sock_path = tmp.path().join("herdr-launch-134.sock");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&workdir).unwrap();

        let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let cap_clone = captured.clone();
        let ulistener = UnixListener::bind(&sock_path).unwrap();
        tokio::spawn(async move {
            let mut seq = 0usize;
            while let Ok((stream, _)) = ulistener.accept().await {
                seq += 1;
                let cap_inner = cap_clone.clone();
                let addr_label = format!("t-launch-{seq}");
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "terminal.run" => {
                            cap_inner.lock().unwrap().push(req["params"].clone());
                            json!({
                                "address": addr_label,
                                "name": req["params"]["name"],
                                "labels": req["params"]["labels"],
                                "argv": req["params"]["argv"],
                                "pid": 9001,
                                "cwd": req["params"]["cwd"],
                                "state": "live",
                                "status": { "state": "working", "app": "claude" },
                                "turn": 0
                            })
                        }
                        "terminal.get" => json!({
                            "address": req["params"]["target"],
                            "name": "live-inst",
                            "labels": {},
                            "argv": ["claude"],
                            "pid": 9001,
                            "cwd": "/tmp",
                            "state": "live",
                            "status": { "state": "working", "app": "claude" },
                            "turn": 0
                        }),
                        "terminal.send" => json!({ "status": "working", "turn": 1 }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. 创建 Claude 副本账户并带 model + effort 启动
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            None,
            Some(r#"{"agent":"claude","name":"Claude Launch Acct","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let cl_created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let cl_pid = cl_created["profile"]["id"].as_str().unwrap();
        let cl_acct_dir = cl_created["accountDir"].as_str().unwrap();

        let launch_cl = json!({
            "agent": "claude",
            "profileId": cl_pid,
            "name": "claude-1",
            "cwd": workdir.display().to_string(),
            "model": "haiku",
            "effort": "low",
            "fullAccess": true,
            "initialPrompt": "hello"
        })
        .to_string();
        let (code, body) = http_req(addr, "POST", "/api/v1/instances/launch", None, Some(&launch_cl)).await;
        assert_eq!(code, 201, "claude launch failed: {body}");
        let resp_cl: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(resp_cl.get("ignored").is_none(), "supported model+effort must omit ignored: {resp_cl}");

        // 2. 创建 Kimi 副本账户并带 model + effort（Kimi 不支持 effort → 返回 ignored: ["effort"]）
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            None,
            Some(r#"{"agent":"kimi","name":"Kimi Launch Acct","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let km_created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let km_pid = km_created["profile"]["id"].as_str().unwrap();

        let launch_km = json!({
            "agent": "kimi",
            "profileId": km_pid,
            "name": "kimi-1",
            "cwd": workdir.display().to_string(),
            "model": "k3",
            "effort": "high",
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(addr, "POST", "/api/v1/instances/launch", None, Some(&launch_km)).await;
        assert_eq!(code, 201, "kimi launch failed: {body}");
        let resp_km: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(resp_km["ignored"], json!(["effort"]));

        // 校验发给 herdr terminal.run 的 argv 与 env
        let calls = captured.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let cl_argv: Vec<String> = calls[0]["argv"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        assert!(cl_argv.windows(2).any(|w| w == ["--model", "haiku"]), "cl_argv={cl_argv:?}");
        // I-403（C943 实测）：claude 档位走 --settings 内嵌 env 通道（优先级高于
        // settings.json 的 env 块、--effort 旗标与进程 env）；--effort 旗标不再单独发射。
        assert!(
            cl_argv.windows(2).any(|w| w == ["--settings", r#"{"effortLevel":"low","env":{"CLAUDE_CODE_EFFORT_LEVEL":"low"}}"#]),
            "cl_argv={cl_argv:?}"
        );
        assert!(!cl_argv.iter().any(|a| a == "--effort"), "claude must not ride env-shadowed --effort: {cl_argv:?}");
        assert_eq!(
            calls[0]["env"]["CLAUDE_CONFIG_DIR"].as_str(),
            Some(cl_acct_dir),
            "launch must inject profile's CLAUDE_CONFIG_DIR: {}",
            calls[0]["env"]
        );

        let km_argv: Vec<String> = calls[1]["argv"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        assert!(km_argv.windows(2).any(|w| w == ["--model", "k3"]), "km_argv={km_argv:?}");
        assert!(!km_argv.iter().any(|a| a.contains("effort")), "km_argv={km_argv:?}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn api_stage134_list_instances_infers_account_label_and_source() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::{TcpListener, UnixListener};

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work = tmp.path().join("work");
        let sock_path = tmp.path().join("herdr-s6a-134.sock");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&work).unwrap();

        let terminals_state: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let terms_srv = terminals_state.clone();
        let ulistener = UnixListener::bind(&sock_path).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = ulistener.accept().await {
                let terms_inner = terms_srv.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "terminal.list" => {
                            let list = terms_inner.lock().unwrap().clone();
                            json!({ "terminals": list })
                        }
                        "terminal.get" => {
                            let target = req["params"]["target"].as_str().unwrap_or("");
                            let list = terms_inner.lock().unwrap().clone();
                            list.into_iter()
                                .find(|t| t["address"].as_str() == Some(target))
                                .unwrap_or_else(|| json!({}))
                        }
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. 创建宿主原生、副本、API Key 三个 Claude 账户
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            None,
            Some(r#"{"agent":"claude","name":"宿主原生","mode":"host_default"}"#),
        )
        .await;
        assert_eq!(code, 201, "create host account failed: {body}");
        let host_pid = serde_json::from_str::<serde_json::Value>(&body).unwrap()["profile"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            None,
            Some(r#"{"agent":"claude","name":"工作号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create copy account failed: {body}");
        let copy_created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let copy_acct_dir = copy_created["accountDir"].as_str().unwrap().to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            None,
            Some(r#"{"agent":"claude","name":"OpenRouter","authKind":"api_key","apiKey":"sk-test-134"}"#),
        )
        .await;
        assert_eq!(code, 201, "create api account failed: {body}");
        let api_pid = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 启动一个带真实 CLAUDE_CONFIG_DIR 的子进程，供 /proc/<pid>/environ 实测推断
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .env("CLAUDE_CONFIG_DIR", &copy_acct_dir)
            .env("HOME", &home)
            .spawn()
            .unwrap();
        let child_pid = child.id();

        *terminals_state.lock().unwrap() = vec![
            json!({
                "address": "t-panel-native",
                "name": "claude-native",
                "labels": {
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "claude",
                    "agent_panel.profile_id": host_pid,
                    "agent_panel.profile_name": "宿主原生"
                },
                "argv": ["claude"],
                "cwd": work.display().to_string(),
                "state": "live",
                "status": "idle",
                "turn": 1
            }),
            json!({
                "address": "t-panel-api",
                "name": "claude-api",
                "labels": {
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "claude",
                    "agent_panel.profile_id": api_pid,
                    "agent_panel.profile_name": "OpenRouter"
                },
                "argv": ["claude"],
                "cwd": work.display().to_string(),
                "state": "live",
                "status": "idle",
                "turn": 1
            }),
            json!({
                "address": "t-proc-copy",
                "name": "claude-proc",
                "labels": {},
                "argv": ["claude"],
                "pid": child_pid,
                "foreground": { "pid": child_pid, "argv": ["claude"] },
                "cwd": work.display().to_string(),
                "state": "live",
                "status": "idle",
                "turn": 1
            }),
            json!({
                "address": "t-unknown-shell",
                "name": "bash-1",
                "labels": {},
                "argv": ["bash"],
                "cwd": work.display().to_string(),
                "state": "live",
                "status": "idle",
                "turn": 0
            }),
        ];

        let (code, body) = http_req(addr, "GET", "/api/v1/instances", None, None).await;
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(code, 200, "list_instances failed: {body}");
        let items: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(items.len(), 4);

        let by_addr = |a: &str| items.iter().find(|v| v["address"] == a).unwrap();

        assert_eq!(by_addr("t-panel-native")["accountLabel"], json!("原生"));
        assert_eq!(by_addr("t-panel-native")["accountSource"], json!("panel"));
        assert_eq!(by_addr("t-panel-native")["name"], json!("claude-native"));

        assert_eq!(by_addr("t-panel-api")["accountLabel"], json!("API·OpenRouter"));
        assert_eq!(by_addr("t-panel-api")["accountSource"], json!("panel"));

        assert_eq!(by_addr("t-proc-copy")["accountLabel"], json!("副本·工作号"));
        assert_eq!(by_addr("t-proc-copy")["accountSource"], json!("proc"));

        assert_eq!(by_addr("t-unknown-shell")["accountLabel"], serde_json::Value::Null);
        assert_eq!(by_addr("t-unknown-shell")["accountSource"], json!("unknown"));
    }
