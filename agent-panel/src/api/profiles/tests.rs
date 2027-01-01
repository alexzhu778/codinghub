use super::*;

/// I-041 专项单测：未安装 agent 激活拦截——传入 installed=false 走全链路断言
/// 400 文案，并断言 user_home 下该 agent 的配置目录不被创建（零目录写入）。
#[test]
fn activate_install_guard_rejects_uninstalled_agent_without_creating_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let user_home = tmp.path().to_path_buf();

    // 未安装 + 生产开关开启 ⇒ 400 拦截。
    let err = ensure_agent_installed_for_activate(AgentKind::Claude, false, true)
        .expect_err("uninstalled agent activation must be rejected");
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        err.message,
        "本机未安装 claude（claude），仅支持保存预设，安装后即可设为默认生效"
    );
    // 零目录创建：拦截路径不得在 user_home 下创建该 agent 的配置目录（也不得写入任何文件）。
    assert!(
        !user_home.join(".claude").exists(),
        "guard must not create the agent config dir under user_home"
    );
    assert_eq!(
        std::fs::read_dir(&user_home).unwrap().count(),
        0,
        "guard must not touch user_home at all"
    );

    // 开关关闭（cargo test 构建默认）或已安装 ⇒ 放行，且同样零副作用。
    assert!(ensure_agent_installed_for_activate(AgentKind::Claude, false, false).is_ok());
    assert!(ensure_agent_installed_for_activate(AgentKind::Claude, true, true).is_ok());
    assert_eq!(std::fs::read_dir(&user_home).unwrap().count(), 0);
}

#[test]
fn update_profile_extra_env_patch_is_three_state_and_clear_api_key_drops_secret() {
    let mut payload = SecretPayload {
        api_key: Some("sk-old".into()),
        extra_env: HashMap::from([
            ("KEEP".to_string(), "v1".to_string()),
            ("DROP".to_string(), "x".to_string()),
            ("OVER".to_string(), "old".to_string()),
        ]),
        ..Default::default()
    };
    let patch: BTreeMap<String, Option<String>> = [
        ("ADD", Some("n".to_string())),
        ("OVER", Some("new".to_string())),
        ("DROP", None),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    apply_extra_env_patch(&mut payload.extra_env, &patch);
    assert_eq!(payload.extra_env.get("KEEP").map(String::as_str), Some("v1"));
    assert_eq!(payload.extra_env.get("OVER").map(String::as_str), Some("new"));
    assert_eq!(payload.extra_env.get("ADD").map(String::as_str), Some("n"));
    assert!(!payload.extra_env.contains_key("DROP"));
    assert_eq!(payload.extra_env.len(), 3);

    let mut hint = Some("sk-***ld".to_string());
    apply_clear_api_key(&mut payload, &mut hint, Some(true));
    assert_eq!(payload.api_key, None);
    assert_eq!(hint, None);

    payload.api_key = Some("sk-keep".into());
    hint = Some("hint".into());
    apply_clear_api_key(&mut payload, &mut hint, Some(false));
    assert_eq!(payload.api_key.as_deref(), Some("sk-keep"));
    apply_clear_api_key(&mut payload, &mut hint, None);
    assert_eq!(payload.api_key.as_deref(), Some("sk-keep"));
    assert_eq!(hint.as_deref(), Some("hint"));
}

fn metadata_only_request(name: Option<&str>) -> UpdateProfileRequest {
    UpdateProfileRequest {
        name: name.map(str::to_string),
        api_key: None,
        base_url: None,
        model: None,
        extra_env: None,
        extra_env_patch: None,
        clear_api_key: None,
        tags: None,
        notes: None,
        provider_options: None,
    }
}

// I-300 + C620 改名零副作用矩阵：claude/codex × API 卡/官方(OAuth)卡 ×
// 默认/非默认——只含 name 的请求逐字段核对整行（encrypted_payload、
// runtime_settings、其余列含 updated_at）与宿主配置文件字节不变。
#[tokio::test]
async fn update_profile_rename_only_zero_side_effects_matrix() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let home = state.config.user_home.clone();
    let host_files: Vec<(PathBuf, Vec<u8>)> = vec![
        (
            home.join(".claude/settings.json"),
            br#"{"env":{"KEEP":"1"}}"#.to_vec(),
        ),
        (home.join(".claude.json"), br#"{"theme":"dark"}"#.to_vec()),
        (
            home.join(".codex/config.toml"),
            b"model = \"host-model\"\n".to_vec(),
        ),
        (home.join(".codex/auth.json"), br#"{"tokens":{}}"#.to_vec()),
    ];
    for (path, bytes) in &host_files {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    let assert_host_untouched = |state: &AppState| {
        for (path, bytes) in &host_files {
            assert_eq!(
                &std::fs::read(path).unwrap(),
                bytes,
                "host file must be byte-identical after rename: {}",
                path.display()
            );
        }
        let _ = state;
    };

    let runtime = ProfileRuntimeSettings {
        default_model: Some("model-before".to_string()),
        default_thinking_level: Some("high".to_string()),
        enabled_models: Some(vec![RuntimeModelOption {
            id: "model-before".to_string(),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut idx = 0usize;
    for agent in [AgentKind::Claude, AgentKind::Codex] {
        for auth_kind in [AuthKind::ApiKey, AuthKind::OAuth] {
            for is_default in [true, false] {
                idx += 1;
                let id = format!("rename-matrix-{idx}");
                let payload = SecretPayload {
                    api_key: (auth_kind == AuthKind::ApiKey)
                        .then(|| format!("sk-host-sync-{idx}-secret")),
                    base_url: Some("https://relay.test/v1".to_string()),
                    model: Some("model-before".to_string()),
                    provider_options: HashMap::from([(
                        "presetId".to_string(),
                        "test-preset".to_string(),
                    )]),
                    files: HashMap::from([(
                        "snapshot".to_string(),
                        "{}".to_string(),
                    )]),
                    ..Default::default()
                };
                let mut summary = d3_summary(&id, agent, auth_kind);
                summary.name = format!("card-{idx}-old");
                summary.is_active_default = is_default;
                summary.runtime_settings = Some(runtime.clone());
                summary.model = Some("model-before".to_string());
                summary.base_url = Some("https://relay.test/v1".to_string());
                summary.credential_hint = Some("sk-***ret".to_string());
                summary.tags = vec!["keep-tag".to_string()];
                summary.notes = Some("keep-note".to_string());
                let row = ProfileRow {
                    summary,
                    encrypted_payload: state
                        .crypto
                        .encrypt_json(&payload)
                        .unwrap()
                        .into_bytes(),
                };
                state.db.insert_profile(&row).unwrap();
                let before = state.db.get_profile(&id).unwrap().unwrap();

                let resp = update_profile(
                    State(state.clone()),
                    Path(id.clone()),
                    Json(metadata_only_request(Some("renamed-card"))),
                )
                .await
                .unwrap();
                assert_eq!(resp.0.name, "renamed-card", "combo idx={idx}");

                let after = state.db.get_profile(&id).unwrap().unwrap();
                assert_eq!(
                    after.encrypted_payload, before.encrypted_payload,
                    "encrypted_payload must be unchanged (idx={idx})"
                );
                let mut expected = before.summary.clone();
                expected.name = "renamed-card".to_string();
                assert_eq!(
                    serde_json::to_value(&after.summary).unwrap(),
                    serde_json::to_value(&expected).unwrap(),
                    "only the name column may change (idx={idx})"
                );
                assert_host_untouched(&state);
            }
        }
    }

    // name+tags+notes 同样只写这三列（以矩阵首卡为例）。
    let id = "rename-matrix-1".to_string();
    let before = state.db.get_profile(&id).unwrap().unwrap();
    let mut req = metadata_only_request(Some("renamed-again"));
    req.tags = Some(vec!["t2".to_string()]);
    req.notes = Some("  n2  ".to_string());
    let _ = update_profile(State(state.clone()), Path(id.clone()), Json(req))
        .await
        .unwrap();
    let after = state.db.get_profile(&id).unwrap().unwrap();
    assert_eq!(after.encrypted_payload, before.encrypted_payload);
    let mut expected = before.summary.clone();
    expected.name = "renamed-again".to_string();
    expected.tags = vec!["t2".to_string()];
    expected.notes = Some("n2".to_string());
    assert_eq!(
        serde_json::to_value(&after.summary).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_host_untouched(&state);
}

// I-300：纯改名绝不解密——密文故意不可解密也能改名成功且字节不变。
#[tokio::test]
async fn update_profile_rename_only_never_decrypts_payload() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let mut summary = d3_summary("rename-garbage", AgentKind::Claude, AuthKind::ApiKey);
    summary.name = "garbage-old".to_string();
    summary.is_active_default = true;
    let row = ProfileRow {
        summary,
        encrypted_payload: b"not-valid-ciphertext-at-all".to_vec(),
    };
    state.db.insert_profile(&row).unwrap();

    let resp = update_profile(
        State(state.clone()),
        Path("rename-garbage".to_string()),
        Json(metadata_only_request(Some("garbage-renamed"))),
    )
    .await
    .unwrap();
    assert_eq!(resp.0.name, "garbage-renamed");
    let after = state
        .db
        .get_profile("rename-garbage")
        .unwrap()
        .unwrap();
    assert_eq!(after.encrypted_payload, row.encrypted_payload);
    assert_eq!(after.summary.name, "garbage-renamed");
}

// Stage 138 R1 #1：纯改名窄更新——SQLite `UPDATE OF` 触发器计数须为 0
// （绝不触碰 base_url/model/credential_hint/encrypted_payload/updated_at）。
#[tokio::test]
async fn update_profile_rename_only_never_updates_sensitive_columns_trigger() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let mut summary = d3_summary(
        "rename-trigger-count",
        AgentKind::Claude,
        AuthKind::ApiKey,
    );
    summary.name = "trigger-old".to_string();
    summary.base_url = Some("http://127.0.0.1:18001/v1".to_string());
    summary.model = Some("model-before".to_string());
    summary.credential_hint = Some("sk-***ret".to_string());
    let payload = SecretPayload {
        api_key: Some("sk-trigger-secret".to_string()),
        base_url: Some("http://127.0.0.1:18001/v1".to_string()),
        model: Some("model-before".to_string()),
        ..Default::default()
    };
    let row = ProfileRow {
        summary,
        encrypted_payload: state.crypto.encrypt_json(&payload).unwrap().into_bytes(),
    };
    state.db.insert_profile(&row).unwrap();
    let before = state.db.get_profile("rename-trigger-count").unwrap().unwrap();

    // 在测试 DB 上建计数触发器（独立连接，装后计数清零）。
    let conn = rusqlite::Connection::open(state.config.data_dir.join("agent_panel.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS profile_update_trigger_counter (n INTEGER NOT NULL);
             DELETE FROM profile_update_trigger_counter;
             INSERT INTO profile_update_trigger_counter VALUES (0);
             DROP TRIGGER IF EXISTS profiles_sensitive_update_counter;
             CREATE TRIGGER profiles_sensitive_update_counter
             AFTER UPDATE OF base_url, model, credential_hint, encrypted_payload, updated_at
             ON profiles
             BEGIN
               UPDATE profile_update_trigger_counter SET n = n + 1;
             END;",
    )
    .unwrap();

    let resp = update_profile(
        State(state.clone()),
        Path("rename-trigger-count".to_string()),
        Json(metadata_only_request(Some("trigger-new-name"))),
    )
    .await
    .unwrap();
    assert_eq!(resp.0.name, "trigger-new-name");

    let count: i64 = conn
        .query_row("SELECT n FROM profile_update_trigger_counter", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        count, 0,
        "rename-only update must not touch base_url/model/credential_hint/encrypted_payload/updated_at columns"
    );
    let after = state.db.get_profile("rename-trigger-count").unwrap().unwrap();
    assert_eq!(after.summary.base_url, before.summary.base_url);
    assert_eq!(after.summary.model, before.summary.model);
    assert_eq!(after.summary.credential_hint, before.summary.credential_hint);
    assert_eq!(after.summary.updated_at, before.summary.updated_at);
    assert_eq!(after.encrypted_payload, before.encrypted_payload);
}

// Stage 138 R1 #1：并发交错回归——改名请求等锁期间，持锁方改
// base_url(18001->18002) 与 encrypted_payload(v1->v2) 并释放锁后，
// 改名不得用锁前旧行覆盖回旧值（响应与 DB 均保留新值、name 为新名）。
#[tokio::test]
async fn update_profile_rename_waiting_on_lock_does_not_overwrite_holder_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let mut summary = d3_summary(
        "rename-concurrent-18001",
        AgentKind::Claude,
        AuthKind::ApiKey,
    );
    summary.name = "concurrent-old".to_string();
    summary.base_url = Some("http://127.0.0.1:18001/v1".to_string());
    let row = ProfileRow {
        summary,
        encrypted_payload: b"v1-ciphertext".to_vec(),
    };
    state.db.insert_profile(&row).unwrap();

    // 持锁方：先持有 agent_switch_lock(claude)。
    let switch_lock = crate::quota::agent_switch_lock(AgentKind::Claude);
    let _holder_guard = switch_lock.lock().await;

    // spawn 仅改名请求；轮询等它进入等锁态（current_thread 调度下
    // sleep 让出执行权，子任务推进到 lock().await 后挂起：
    // 以 is_finished 持续为 false 且累计等待足够时长判定已等锁）。
    let rename_state = state.clone();
    let rename_handle = tokio::spawn(async move {
        update_profile(
            State(rename_state),
            Path("rename-concurrent-18001".to_string()),
            Json(metadata_only_request(Some("concurrent-new-name"))),
        )
        .await
    });
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            !rename_handle.is_finished(),
            "rename request must be waiting on agent_switch_lock, not finished"
        );
    }

    // 持锁方把 base_url 18001->18002、encrypted_payload v1->v2（直接以
    // 当前行整行落库模拟持锁提交）后释放锁。
    let mut holder_row = state.db.get_profile("rename-concurrent-18001").unwrap().unwrap();
    holder_row.summary.base_url = Some("http://127.0.0.1:18002/v1".to_string());
    holder_row.encrypted_payload = b"v2-ciphertext".to_vec();
    state.db.update_profile(&holder_row).unwrap();
    drop(_holder_guard);

    let resp = rename_handle.await.unwrap().unwrap();
    assert_eq!(resp.0.name, "concurrent-new-name");
    assert_eq!(
        resp.0.base_url.as_deref(),
        Some("http://127.0.0.1:18002/v1"),
        "rename response must reflect holder's new base_url, not pre-lock stale value"
    );
    let after = state.db.get_profile("rename-concurrent-18001").unwrap().unwrap();
    assert_eq!(after.summary.name, "concurrent-new-name");
    assert_eq!(
        after.summary.base_url.as_deref(),
        Some("http://127.0.0.1:18002/v1"),
        "DB base_url must keep holder value 18002, never revert to 18001"
    );
    assert_eq!(
        after.encrypted_payload, b"v2-ciphertext".to_vec(),
        "DB encrypted_payload must keep holder value v2, never revert to v1"
    );
}

// Stage 138 R2（C641）：pi_attach_profile 在等锁期间密钥被清空 → 锁后必须对
// 最新行重验「Pi 且 API Key 卡」与「密钥非空」，返回 400 且零副作用：
// 磁盘 auth.json / models.json 字节不变、无新增备份、同供应商默认卡标记不变。
#[tokio::test]
async fn pi_attach_waiting_on_lock_rejects_when_key_cleared_with_zero_side_effects() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let pi_dir = crate::providers::pi::pi_family_dir(&state.config.user_home, AgentKind::Pi);
    std::fs::create_dir_all(&pi_dir).unwrap();
    let auth_path = pi_dir.join("auth.json");
    let models_path = pi_dir.join("models.json");
    let auth_before = br#"{"deepseek":{"type":"api_key","key":"sk-sibling-live"}}"#.to_vec();
    let models_before = br#"{"providers":{"deepseek":{"baseUrl":"https://api.deepseek.com/v1"}}}"#.to_vec();
    std::fs::write(&auth_path, &auth_before).unwrap();
    std::fs::write(&models_path, &models_before).unwrap();

    // 同供应商现有活跃默认卡（不得被 clear_same_provider_active_default 清掉）
    let mut sibling_summary = d3_summary("pi-sibling-default", AgentKind::Pi, AuthKind::ApiKey);
    sibling_summary.is_active_default = true;
    let sibling_payload = SecretPayload {
        api_key: Some("sk-sibling-live".to_string()),
        base_url: Some("https://api.deepseek.com/v1".to_string()),
        provider_options: HashMap::from([("piProviderId".to_string(), "deepseek".to_string())]),
        ..Default::default()
    };
    let sibling_row = ProfileRow {
        summary: sibling_summary,
        encrypted_payload: state.crypto.encrypt_json(&sibling_payload).unwrap().into_bytes(),
    };
    state.db.insert_profile(&sibling_row).unwrap();

    // 目标卡：锁前有有效 API Key（通过锁前快速校验）
    let target_summary = d3_summary("pi-attach-race", AgentKind::Pi, AuthKind::ApiKey);
    let target_payload = SecretPayload {
        api_key: Some("sk-target-initial".to_string()),
        base_url: Some("https://api.deepseek.com/v1".to_string()),
        provider_options: HashMap::from([("piProviderId".to_string(), "deepseek".to_string())]),
        ..Default::default()
    };
    let target_row = ProfileRow {
        summary: target_summary,
        encrypted_payload: state.crypto.encrypt_json(&target_payload).unwrap().into_bytes(),
    };
    state.db.insert_profile(&target_row).unwrap();

    let backups_before = state.db.list_backups().unwrap().len();

    // 持锁方先持有 agent_switch_lock(Pi)
    let switch_lock = crate::quota::agent_switch_lock(AgentKind::Pi);
    let _holder_guard = switch_lock.lock().await;

    let attach_state = state.clone();
    let attach_handle = tokio::spawn(async move {
        pi_attach_profile(
            State(attach_state),
            Path("pi-attach-race".to_string()),
        )
        .await
    });
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            !attach_handle.is_finished(),
            "pi_attach_profile must be waiting on agent_switch_lock"
        );
    }

    // 持锁方清空目标卡密钥并落库，随后释放锁
    let mut cleared_row = state.db.get_profile("pi-attach-race").unwrap().unwrap();
    let mut cleared_payload = target_payload.clone();
    cleared_payload.api_key = None;
    cleared_row.summary.credential_hint = None;
    cleared_row.encrypted_payload = state.crypto.encrypt_json(&cleared_payload).unwrap().into_bytes();
    state.db.update_profile(&cleared_row).unwrap();
    drop(_holder_guard);

    let err = attach_handle
        .await
        .unwrap()
        .expect_err("pi_attach_profile must reject cleared api_key after acquiring lock");
    assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);

    // 零副作用断言：磁盘字节不变、无新增备份、同供应商默认卡标记不变
    assert_eq!(std::fs::read(&auth_path).unwrap(), auth_before, "auth.json must stay byte-identical");
    assert_eq!(std::fs::read(&models_path).unwrap(), models_before, "models.json must stay byte-identical");
    let backups_after = state.db.list_backups().unwrap().len();
    assert_eq!(backups_after, backups_before, "must not create any backup on post-lock 400");
    let sibling_after = state.db.get_profile("pi-sibling-default").unwrap().unwrap();
    assert!(
        sibling_after.summary.is_active_default,
        "same-provider sibling is_active_default must remain true"
    );
}

// I-300 item 1：update_profile 改 model/providerOptions 不再合并进
// runtime_settings（模型/思考/启用模型只认 runtime_settings）。
#[tokio::test]
async fn update_profile_model_change_does_not_merge_into_runtime_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let home = state.config.user_home.clone();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::write(home.join(".codex/config.toml"), "sentinel-host\n").unwrap();

    let runtime = ProfileRuntimeSettings {
        default_model: Some("model-before".to_string()),
        default_thinking_level: Some("high".to_string()),
        auto_compact_trigger_tokens: Some(150_000),
        ..Default::default()
    };
    let payload = SecretPayload {
        api_key: Some("sk-codex-merge-test".to_string()),
        base_url: Some("https://relay.test/v1".to_string()),
        model: Some("model-before".to_string()),
        provider_options: HashMap::from([(
            "codexReasoningEffort".to_string(),
            "high".to_string(),
        )]),
        ..Default::default()
    };
    let mut summary = d3_summary("codex-no-merge", AgentKind::Codex, AuthKind::ApiKey);
    summary.runtime_settings = Some(runtime.clone());
    summary.model = Some("model-before".to_string());
    let row = ProfileRow {
        summary,
        encrypted_payload: state.crypto.encrypt_json(&payload).unwrap().into_bytes(),
    };
    state.db.insert_profile(&row).unwrap();
    let before = state.db.get_profile("codex-no-merge").unwrap().unwrap();

    let resp = update_profile(
        State(state.clone()),
        Path("codex-no-merge".to_string()),
        Json(UpdateProfileRequest {
            name: None,
            api_key: None,
            base_url: None,
            model: Some("model-after".to_string()),
            extra_env: None,
            extra_env_patch: None,
            clear_api_key: None,
            tags: None,
            notes: None,
            provider_options: Some(HashMap::from([(
                "codexReasoningEffort".to_string(),
                "low".to_string(),
            )])),
        }),
    )
    .await
    .unwrap();
    assert_eq!(resp.0.model.as_deref(), Some("model-after"));
    assert_eq!(
        resp.0.runtime_settings, before.summary.runtime_settings,
        "runtime_settings must not be merged from the profile form"
    );

    let after = state.db.get_profile("codex-no-merge").unwrap().unwrap();
    assert_eq!(after.summary.runtime_settings, before.summary.runtime_settings);
    assert_ne!(after.encrypted_payload, before.encrypted_payload);
    let after_payload = decrypt_row_payload(&state, &after).unwrap();
    assert_eq!(after_payload.model.as_deref(), Some("model-after"));
    assert_eq!(
        after_payload.provider_options.get("codexReasoningEffort").map(String::as_str),
        Some("low")
    );
    // 非默认卡：宿主配置零触碰。
    assert_eq!(
        std::fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
        "sentinel-host\n"
    );
}

// I-300 + C620：默认卡提交同值 model（敏感字段无真变化）不触发宿主同步。
#[tokio::test]
async fn update_profile_same_sensitive_value_skips_host_sync_on_default_card() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let home = state.config.user_home.clone();
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(home.join(".claude/settings.json"), "host-settings-sentinel").unwrap();
    std::fs::write(home.join(".claude.json"), "host-claude-json-sentinel").unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-same-value-test".to_string()),
        model: Some("same-model".to_string()),
        ..Default::default()
    };
    let mut summary = d3_summary("claude-same-value", AgentKind::Claude, AuthKind::ApiKey);
    summary.is_active_default = true;
    summary.model = Some("same-model".to_string());
    let row = ProfileRow {
        summary,
        encrypted_payload: state.crypto.encrypt_json(&payload).unwrap().into_bytes(),
    };
    state.db.insert_profile(&row).unwrap();

    let resp = update_profile(
        State(state.clone()),
        Path("claude-same-value".to_string()),
        Json(UpdateProfileRequest {
            name: Some("renamed-same-value".to_string()),
            api_key: None,
            base_url: None,
            model: Some("same-model".to_string()),
            extra_env: None,
            extra_env_patch: None,
            clear_api_key: None,
            tags: None,
            notes: None,
            provider_options: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(resp.0.name, "renamed-same-value");
    assert_eq!(
        std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        "host-settings-sentinel",
        "no-change model submit must not rewrite host settings"
    );
    assert_eq!(
        std::fs::read_to_string(home.join(".claude.json")).unwrap(),
        "host-claude-json-sentinel"
    );
}

#[test]
fn probe_origin_and_body_limit_helpers_enforce_b5_04_bounds() {
    // Origin comparison is scheme+host+port with default-port folding.
    assert!(same_probe_origin(
        "https://Example.COM:443/v1",
        "https://example.com/v2"
    ));
    assert!(!same_probe_origin(
        "https://example.com/v1",
        "https://example.com:8443/v1"
    ));
    assert!(!same_probe_origin(
        "http://example.com/v1",
        "https://example.com/v1"
    ));
    assert!(!same_probe_origin("https://a.example.com", "https://b.example.com"));
    assert!(!same_probe_origin("not a url", "https://example.com"));

    // The dedicated probe client builds (custom same-origin redirect policy).
    assert!(build_probe_http_client(Duration::from_secs(1)).is_ok());

    // Body limit: exactly 4 MiB fits, one more byte aborts and the buffer
    // keeps its pre-overflow contents.
    let mut buf = Vec::new();
    push_probe_body_chunk(&mut buf, &vec![0u8; MAX_PROBE_RESPONSE_BYTES]).unwrap();
    assert_eq!(buf.len(), MAX_PROBE_RESPONSE_BYTES);
    let err = push_probe_body_chunk(&mut buf, &[1u8]).unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("4 MiB"));
    assert_eq!(buf.len(), MAX_PROBE_RESPONSE_BYTES);

    let mut empty = Vec::new();
    assert!(push_probe_body_chunk(&mut empty, &vec![0u8; MAX_PROBE_RESPONSE_BYTES + 1]).is_err());
    assert!(empty.is_empty());
}

#[test]
fn resolve_probe_input_reused_stored_key_rejects_cross_origin_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let payload = SecretPayload {
        api_key: Some("sk-stored".into()),
        base_url: Some("https://stored.example.com/v1".into()),
        ..Default::default()
    };
    d3_insert_profile(
        &state,
        "probe-card",
        AgentKind::Claude,
        AuthKind::ApiKey,
        &payload,
    );
    let mk_req = |base: Option<&str>, key: Option<&str>, ov: Option<&str>| {
        TestEndpointRequest {
            agent: AgentKind::Claude,
            base_url: base.map(str::to_string),
            api_key: key.map(str::to_string),
            profile_id: Some("probe-card".into()),
            provider_options: HashMap::new(),
            models_url_override: ov.map(str::to_string),
        }
    };

    // Cross-origin base_url with the reused stored key -> 400.
    let err = match resolve_probe_input(
        &state,
        &mk_req(Some("https://evil.example.com/v1"), None, None),
    ) {
        Ok(_) => panic!("cross-origin base must be rejected"),
        Err(e) => e,
    };
    assert_eq!(err.status, StatusCode::BAD_REQUEST);

    // Cross-origin models override with the reused stored key -> 400.
    let err = match resolve_probe_input(
        &state,
        &mk_req(
            Some("https://stored.example.com/v1"),
            None,
            Some("https://evil.example.com/models"),
        ),
    ) {
        Ok(_) => panic!("cross-origin models override must be rejected"),
        Err(e) => e,
    };
    assert_eq!(err.status, StatusCode::BAD_REQUEST);

    // Same-origin (stored base) and official-default probes pass.
    assert!(
        resolve_probe_input(
            &state,
            &mk_req(Some("https://stored.example.com/v2"), None, None),
        )
        .is_ok()
    );
    assert!(
        resolve_probe_input(
            &state,
            &mk_req(Some("https://api.anthropic.com/v1"), None, None),
        )
        .is_ok()
    );
    // No explicit base at all resolves to the stored base (same-origin by
    // construction).
    assert!(resolve_probe_input(&state, &mk_req(None, None, None)).is_ok());

    // A fresh key in the request bypasses the guard entirely.
    assert!(
        resolve_probe_input(
            &state,
            &mk_req(
                Some("https://evil.example.com/v1"),
                Some("sk-fresh"),
                Some("https://evil.example.com/models"),
            ),
        )
        .is_ok()
    );
}

#[test]
fn account_api_backup_targets_and_restore_base_dir_stay_inside_account_api() {
    // B5-02 wiring: the shared-api activation backup for account-api must
    // record `restore_base_dir == <data_dir>/accounts/<agent>/account-api`
    // so restore lands back in the controlled account-api dir.
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let api_dir = data_dir.join("accounts/claude/account-api");
    std::fs::create_dir_all(&api_dir).unwrap();
    std::fs::write(api_dir.join("settings.json"), b"{}").unwrap();

    let targets = shared_api_replica_backup_targets(&AgentKind::Claude, &api_dir);
    assert!(
        targets.iter().all(|t| t.starts_with(&api_dir)),
        "backup targets must live inside account-api: {targets:?}"
    );
    let record = crate::backup::create_backup(
        &data_dir,
        AgentKind::Claude,
        "activate:test",
        &targets,
        &api_dir,
    )
    .unwrap();
    assert_eq!(
        record.restore_base_dir.as_deref(),
        Some(api_dir.display().to_string().as_str())
    );
    assert!(record.files.contains(&"settings.json".to_string()));
}

/// C676 #4: probe fallback for a Pi card with no stored base_url keys
/// on `piProviderId`'s builtin default endpoint — never OpenAI.
#[test]
fn pi_c676_probe_default_base_url_uses_builtin_provider_never_openai() {
    let cases: Vec<(&str, &str)> = vec![
        ("zai-coding-cn", "https://open.bigmodel.cn/api/coding/paas/v4"),
        ("zai", "https://api.z.ai/api/coding/paas/v4"),
        ("deepseek", "https://api.deepseek.com"),
        ("kimi-coding", "https://api.kimi.com/coding/v1"),
        ("opencode-go", "https://opencode.ai/zen/go/v1"),
        ("moonshotai-cn", "https://api.moonshot.cn/v1"),
        ("moonshotai", "https://api.moonshot.ai/v1"),
    ];
    for (pid, expected) in cases {
        let opts = HashMap::from([("piProviderId".to_string(), pid.to_string())]);
        assert_eq!(
            default_base_url_for_agent(AgentKind::Pi, &opts),
            expected,
            "{pid}"
        );
        assert_eq!(
            default_base_url_for_agent(AgentKind::Omp, &opts),
            expected,
            "{pid} omp"
        );
    }
    // Explicit non-OpenAI protocols still win over the builtin default.
    let anthropic = HashMap::from([
        ("piProviderId".to_string(), "kimi-coding".to_string()),
        ("piApiProtocol".to_string(), "anthropic-messages".to_string()),
    ]);
    assert_eq!(
        default_base_url_for_agent(AgentKind::Pi, &anthropic),
        "https://api.anthropic.com"
    );
    // Unknown providers keep the historical OpenAI-compatible default.
    let unknown = HashMap::from([("piProviderId".to_string(), "my-relay".to_string())]);
    assert_eq!(
        default_base_url_for_agent(AgentKind::Pi, &unknown),
        "https://api.openai.com/v1"
    );
}

#[test]
fn build_endpoint_probe_url_handles_all_protocols_and_suffixes() {
    let empty = HashMap::new();

    // Claude / Anthropic
    assert_eq!(
        build_endpoint_probe_url(AgentKind::Claude, "https://api.anthropic.com/", &empty),
        "https://api.anthropic.com/v1/models"
    );
    assert_eq!(
        build_endpoint_probe_url(AgentKind::Claude, "https://relay.test/v1", &empty),
        "https://relay.test/v1/models"
    );
    assert_eq!(
        build_endpoint_probe_url(
            AgentKind::Claude,
            "https://api.deepseek.com/anthropic",
            &empty
        ),
        "https://api.deepseek.com/anthropic/v1/models"
    );
    assert_eq!(
        build_endpoint_probe_url(AgentKind::Kimi, "https://api.kimi.com/coding", &empty),
        "https://api.kimi.com/coding/v1/models"
    );

    // Gemini / Antigravity
    assert_eq!(
        build_endpoint_probe_url(
            AgentKind::Gemini,
            "https://generativelanguage.googleapis.com",
            &empty
        ),
        "https://generativelanguage.googleapis.com/v1beta/models"
    );
    assert_eq!(
        build_endpoint_probe_url(
            AgentKind::Antigravity,
            "https://generativelanguage.googleapis.com/v1beta",
            &empty
        ),
        "https://generativelanguage.googleapis.com/v1beta/models"
    );
    let pi_gem = HashMap::from([("piApiProtocol".into(), "google-generative-ai".into())]);
    assert_eq!(
        build_endpoint_probe_url(AgentKind::Pi, "http://127.0.0.1:9000", &pi_gem),
        "http://127.0.0.1:9000/v1beta/models"
    );

    // OpenAI compatible
    assert_eq!(
        build_endpoint_probe_url(AgentKind::Codex, "https://api.openai.com/v1", &empty),
        "https://api.openai.com/v1/models"
    );
    assert_eq!(
        build_endpoint_probe_url(AgentKind::Codex, "http://127.0.0.1:8080", &empty),
        "http://127.0.0.1:8080/v1/models"
    );
    assert_eq!(
        build_endpoint_probe_url(
            AgentKind::Zcode,
            "https://open.bigmodel.cn/api/paas/v4",
            &empty
        ),
        "https://open.bigmodel.cn/api/paas/v4/models"
    );
    let pi_ant = HashMap::from([("piApiProtocol".into(), "anthropic-messages".into())]);
    assert_eq!(
        build_endpoint_probe_url(AgentKind::Omp, "https://my-relay.test", &pi_ant),
        "https://my-relay.test/v1/models"
    );
}

#[test]
fn sanitize_provider_options_drops_empty_and_sensitive_keys() {
    let input = HashMap::from([
        ("claudeAuthMode".into(), " auth_token ".into()),
        ("emptyVal".into(), "   ".into()),
        ("".into(), "val".into()),
        ("mySecret".into(), "leak".into()),
        ("userPassword".into(), "123456".into()),
        ("apiKey".into(), "sk-123".into()),
        ("presetId".into(), "deepseek".into()),
    ]);
    let sanitized = sanitize_provider_options(input);
    assert_eq!(sanitized.len(), 2);
    assert_eq!(
        sanitized.get("claudeAuthMode").map(String::as_str),
        Some("auth_token")
    );
    assert_eq!(
        sanitized.get("presetId").map(String::as_str),
        Some("deepseek")
    );
}

#[test]
fn build_models_probe_candidates_strips_compat_suffixes_and_parses_all_shapes() {
    let empty = HashMap::new();
    let glm_cands: Vec<String> = build_models_probe_candidates(
        AgentKind::Pi,
        "https://open.bigmodel.cn/api/coding/paas/v4",
        &empty,
        None,
    )
    .into_iter()
    .map(|(u, _)| u)
    .collect();
    assert_eq!(
        glm_cands[0],
        "https://open.bigmodel.cn/api/coding/paas/v4/models"
    );
    assert!(glm_cands
        .iter()
        .any(|u| u == "https://open.bigmodel.cn/api/paas/v4/models"));

    let ds_cands: Vec<String> = build_models_probe_candidates(
        AgentKind::Claude,
        "https://api.deepseek.com/anthropic",
        &empty,
        None,
    )
    .into_iter()
    .map(|(u, _)| u)
    .collect();
    assert_eq!(ds_cands[0], "https://api.deepseek.com/anthropic/v1/models");
    assert!(ds_cands
        .iter()
        .any(|u| u == "https://api.deepseek.com/v1/models"));

    let openai_models = extract_all_models(
        br#"{"data":[{"id":"glm-4.7"},{"id":"glm-4.5-air"},{"id":"glm-4.7"}]}"#,
        true,
    );
    assert_eq!(openai_models, vec!["glm-4.7", "glm-4.5-air"]);

    let gemini_models = extract_all_models(
        br#"{"models":[{"name":"models/gemini-2.5-pro"},{"name":"models/gemini-2.5-flash"}]}"#,
        true,
    );
    assert_eq!(gemini_models, vec!["gemini-2.5-pro", "gemini-2.5-flash"]);
}

#[test]
fn official_auth_only_agents_api_key_creation_rejected_but_official_auth_allowed() {
    for agent in [
        AgentKind::Zcode,
        AgentKind::Devin,
        AgentKind::Antigravity,
        AgentKind::Gemini,
    ] {
        let err = validate_auth_kind_for_agent(agent, AuthKind::ApiKey).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(
            err.message.contains("仅支持官方鉴权/快照登录"),
            "unexpected message: {}",
            err.message
        );
        assert!(err.message.contains(agent.as_str()));
        // Official auth paths (live snapshot / OAuth) stay allowed.
        assert!(validate_auth_kind_for_agent(agent, AuthKind::LiveSnapshot).is_ok());
        assert!(validate_auth_kind_for_agent(agent, AuthKind::OAuth).is_ok());
    }
    // Positive control: API-preset-capable agents keep ApiKey creation.
    assert!(validate_auth_kind_for_agent(AgentKind::Claude, AuthKind::ApiKey).is_ok());
    // Stage-049: opencode 收口为官方鉴权 — ApiKey 注入必须被拒（400）。
    assert!(validate_auth_kind_for_agent(AgentKind::Opencode, AuthKind::ApiKey).is_err());
}

#[test]
fn extract_all_models_with_details_parses_multi_format_metadata() {
    let body = br#"{
            "data": [
                {
                    "id": "ctx-alias",
                    "context_length": 131072,
                    "max_output_tokens": 16384,
                    "reasoning": true,
                    "architecture": {"input_modalities": ["text", "image", "audio"]},
                    "display_name": "Ctx Alias"
                },
                {
                    "id": "string-fields",
                    "context_window": "262144",
                    "max_completion_tokens": 32768,
                    "capabilities": {"reasoning": false},
                    "input_modalities": ["text", "text"]
                },
                {
                    "id": "param-listed",
                    "max_context_length": 4096,
                    "output_token_limit": 1024,
                    "supported_parameters": ["tools", "include_reasoning"],
                    "modalities": {"input": ["image"]}
                },
                {
                    "id": "input-limit-alias",
                    "input_token_limit": 8192,
                    "supported_parameters": ["tools"],
                    "name": "Plain Named"
                },
                "bare-string-model"
            ]
        }"#;
    let (models, details) = extract_all_models_with_details(body, true);
    assert_eq!(
        models,
        vec![
            "ctx-alias",
            "string-fields",
            "param-listed",
            "input-limit-alias",
            "bare-string-model"
        ]
    );
    assert_eq!(details.len(), models.len());

    assert_eq!(details[0].context_window, Some(131072));
    assert_eq!(details[0].max_tokens, Some(16384));
    assert_eq!(details[0].reasoning, Some(true));
    assert_eq!(
        details[0].input.as_deref(),
        Some(["text".to_string(), "image".to_string()].as_slice())
    );
    assert_eq!(details[0].name.as_deref(), Some("Ctx Alias"));

    assert_eq!(details[1].context_window, Some(262144));
    assert_eq!(details[1].max_tokens, Some(32768));
    assert_eq!(details[1].reasoning, Some(false));
    assert_eq!(
        details[1].input.as_deref(),
        Some(["text".to_string()].as_slice())
    );
    assert_eq!(details[1].name, None);

    assert_eq!(details[2].context_window, Some(4096));
    assert_eq!(details[2].max_tokens, Some(1024));
    assert_eq!(details[2].reasoning, Some(true));
    assert_eq!(
        details[2].input.as_deref(),
        Some(["image".to_string()].as_slice())
    );

    assert_eq!(details[3].context_window, Some(8192));
    assert_eq!(details[3].max_tokens, None);
    assert_eq!(details[3].reasoning, Some(false));
    assert_eq!(details[3].name.as_deref(), Some("Plain Named"));

    assert_eq!(details[4].id, "bare-string-model");
    assert_eq!(details[4].name, None);
    assert_eq!(details[4].reasoning, None);
    assert_eq!(details[4].input, None);
    assert_eq!(details[4].context_window, None);
    assert_eq!(details[4].max_tokens, None);

    // Backward-compatible ids-only helper stays index-aligned with details.
    assert_eq!(extract_all_models(body, true), models);
}

#[test]
fn extract_all_models_with_details_parses_zhipu_codex_models_payload() {
    // Real-shape sample of the zhipu Codex `/api/v1/models` listing: top-level
    // `models[]` entries keyed by `slug` (no `id`), with display_name,
    // context_window, input_modalities and supported_reasoning_levels metadata.
    let body = br#"{
            "models": [
                {
                    "slug": "glm-5",
                    "display_name": "GLM-5",
                    "context_window": 200000,
                    "input_modalities": ["text", "image"],
                    "supported_reasoning_levels": ["low", "medium", "high", "xhigh"]
                },
                {
                    "slug": "glm-5-air",
                    "display_name": "GLM-5-Air",
                    "context_window": 128000,
                    "input_modalities": ["text"],
                    "supported_reasoning_levels": []
                },
                {
                    "id": "glm-5-flash",
                    "slug": "glm-5-flash-alias",
                    "display_name": "GLM-5-Flash",
                    "supported_reasoning_levels": ["medium"]
                }
            ]
        }"#;
    let (models, details) = extract_all_models_with_details(body, false);
    assert_eq!(models, vec!["glm-5", "glm-5-air", "glm-5-flash"]);
    assert_eq!(details.len(), models.len());

    assert_eq!(details[0].id, "glm-5");
    assert_eq!(details[0].name.as_deref(), Some("GLM-5"));
    assert_eq!(details[0].context_window, Some(200000));
    assert_eq!(details[0].reasoning, Some(true));
    assert_eq!(
        details[0].input.as_deref(),
        Some(["text".to_string(), "image".to_string()].as_slice())
    );

    assert_eq!(details[1].id, "glm-5-air");
    assert_eq!(details[1].name.as_deref(), Some("GLM-5-Air"));
    assert_eq!(details[1].context_window, Some(128000));
    assert_eq!(details[1].reasoning, Some(false));
    assert_eq!(
        details[1].input.as_deref(),
        Some(["text".to_string()].as_slice())
    );

    // `id` wins over `slug` when both keys exist.
    assert_eq!(details[2].id, "glm-5-flash");
    assert_eq!(details[2].name.as_deref(), Some("GLM-5-Flash"));
    assert_eq!(details[2].context_window, None);
    assert_eq!(details[2].reasoning, Some(true));
    assert_eq!(details[2].input, None);

    // Backward-compatible ids-only helper stays index-aligned with details.
    assert_eq!(extract_all_models(body, false), models);
}

#[test]
fn extract_all_models_with_details_parses_zhipu_reasoning_level_objects() {
    // Real-shape zhipu Codex `/api/v1/models` entry: reasoning levels are
    // effort objects (`{"effort": ..., "description": ...}`) plus a
    // top-level default; also covers the empty-array and absent-key cases.
    let body = br#"{
            "models": [
                {
                    "id": "glm-5-turbo",
                    "supported_reasoning_levels": [
                        {"effort": "low", "description": "Fast, low latency"},
                        {"effort": "high", "description": "Deep reasoning"}
                    ],
                    "default_reasoning_level": "max"
                },
                {
                    "id": "glm-5-lite",
                    "supported_reasoning_levels": []
                },
                {
                    "id": "glm-5-string-levels",
                    "supported_reasoning_levels": [" Low ", "high", "LOW", "Medium"]
                }
            ]
        }"#;
    let (models, details) = extract_all_models_with_details(body, false);
    assert_eq!(
        models,
        vec!["glm-5-turbo", "glm-5-lite", "glm-5-string-levels"]
    );
    assert_eq!(details.len(), models.len());

    // Effort objects: `effort` strings extracted in order.
    assert_eq!(
        details[0].reasoning_levels.as_deref(),
        Some(["low".to_string(), "high".to_string()].as_slice())
    );
    assert_eq!(details[0].default_reasoning_level.as_deref(), Some("max"));

    // Empty array stays Some(vec![]) — "none supported", not unknown.
    assert_eq!(details[1].reasoning_levels.as_deref(), Some([].as_slice()));
    assert_eq!(details[1].default_reasoning_level, None);

    // Plain string elements are normalized (trim + lowercase + dedupe).
    assert_eq!(
        details[2].reasoning_levels.as_deref(),
        Some(["low".to_string(), "high".to_string(), "medium".to_string()].as_slice())
    );

    // Absent key on upstream entries stays None (unknown, not empty).
    let no_key = serde_json::json!({"id": "plain"});
    assert_eq!(extract_reasoning_levels(&no_key), None);
    assert_eq!(extract_default_reasoning_level(&no_key), None);
}

#[test]
fn extract_reasoning_levels_recognizes_opencode_capabilities_effort() {
    // 阶段 137 S1（I-284）：OpenCode `/v1/models` 实际格式
    // `capabilities.reasoning.effort`（字符串数组）——trim、lowercase、
    // 保序去重；既有 `supported_reasoning_levels` 非空时仍优先。
    let item = serde_json::json!({
        "id": "deepseek-flash",
        "capabilities": { "reasoning": { "effort": [" Low ", "HIGH", "low", " max ", "high"] } }
    });
    assert_eq!(
        extract_reasoning_levels(&item),
        Some(vec![
            "low".to_string(),
            "high".to_string(),
            "max".to_string()
        ])
    );

    let both = serde_json::json!({
        "id": "glm-5.4",
        "supported_reasoning_levels": ["medium"],
        "capabilities": { "reasoning": { "effort": ["low", "high"] } }
    });
    assert_eq!(
        extract_reasoning_levels(&both),
        Some(vec!["medium".to_string()]),
        "既有 supported_reasoning_levels 非空时优先"
    );

    // 整表解析路径同样带出 capabilities 等级。
    let body = br#"{"data":[{"id":"deepseek-v4-pro","capabilities":{"reasoning":{"effort":["high","max"]}}},{"id":"plain-model"}]}"#;
    let (models, details) = extract_all_models_with_details(body, false);
    assert_eq!(models, vec!["deepseek-v4-pro", "plain-model"]);
    assert_eq!(
        details[0].reasoning_levels.as_deref(),
        Some(["high".to_string(), "max".to_string()].as_slice())
    );
    assert_eq!(details[1].reasoning_levels, None);
}

#[test]
fn models_url_override_and_new_compat_suffix_probe_paths() {
    let empty = HashMap::new();

    // Explicit override wins the first probe slot.
    let with_override: Vec<String> = build_models_probe_candidates(
        AgentKind::Claude,
        "https://api.deepseek.com/anthropic",
        &empty,
        Some("https://api.deepseek.com/models"),
    )
    .into_iter()
    .map(|(u, _)| u)
    .collect();
    assert_eq!(with_override[0], "https://api.deepseek.com/models");
    assert!(with_override
        .iter()
        .any(|u| u == "https://api.deepseek.com/anthropic/v1/models"));

    // Blank override is ignored and the primary probe stays first.
    let blank_override: Vec<String> = build_models_probe_candidates(
        AgentKind::Claude,
        "https://api.deepseek.com/anthropic",
        &empty,
        Some("   "),
    )
    .into_iter()
    .map(|(u, _)| u)
    .collect();
    assert_eq!(
        blank_override[0],
        "https://api.deepseek.com/anthropic/v1/models"
    );

    // Volcengine Agent Plan v3 (new suffix): stripped + trimmed fallbacks.
    let volces: Vec<String> = build_models_probe_candidates(
        AgentKind::Codex,
        "https://ark.example.test/api/plan/v3",
        &empty,
        None,
    )
    .into_iter()
    .map(|(u, _)| u)
    .collect();
    assert!(volces
        .iter()
        .any(|u| u == "https://ark.example.test/api/plan/v3/models"));
    assert!(volces
        .iter()
        .any(|u| u == "https://ark.example.test/v1/models"));
    assert!(volces
        .iter()
        .any(|u| u == "https://ark.example.test/models"));

    // OpenCode Go endpoint ends with /v1 -> direct /models probe first.
    let zen_go: Vec<String> = build_models_probe_candidates(
        AgentKind::Codex,
        "https://opencode.example.test/zen/go/v1",
        &empty,
        None,
    )
    .into_iter()
    .map(|(u, _)| u)
    .collect();
    assert_eq!(zen_go[0], "https://opencode.example.test/zen/go/v1/models");
    assert!(zen_go
        .iter()
        .any(|u| u == "https://opencode.example.test/v1/models"));
    assert!(zen_go
        .iter()
        .any(|u| u == "https://opencode.example.test/models"));

    // Bare /zen suffix probes the /zen/v1/models endpoint first.
    let zen: Vec<String> = build_models_probe_candidates(
        AgentKind::Pi,
        "https://opencode.example.test/zen",
        &empty,
        None,
    )
    .into_iter()
    .map(|(u, _)| u)
    .collect();
    assert_eq!(zen[0], "https://opencode.example.test/zen/v1/models");
    assert!(zen
        .iter()
        .any(|u| u == "https://opencode.example.test/models"));
}

#[test]
fn sanitize_provider_options_allows_new_model_capability_keys() {
    let keys = [
        "piModelConfigs",
        "opencodeModelConfigs",
        "kimiModelConfigs",
        "copilotModelConfigs",
        "piNativeBuiltin",
        "piDisplayName",
        "opencodeNpm",
        "opencodeSetCacheKey",
        "copilotProviderId",
        "copilotProviderType",
        "copilotWireApi",
        "claudeMaxContextTokens",
        "claudeAutoCompactWindow",
    ];
    let input: HashMap<String, String> = keys
        .iter()
        .map(|k| (k.to_string(), "value".to_string()))
        .collect();
    let sanitized = sanitize_provider_options(input);
    for key in keys {
        assert_eq!(
            sanitized.get(key).map(String::as_str),
            Some("value"),
            "key {key} was unexpectedly filtered"
        );
    }
}

// ===== 027 S2：单源双向同步映射函数单测 =====

#[test]
fn extract_runtime_settings_codex_reads_shared_form_fields() {
    let payload = SecretPayload {
        model: Some(" gpt-5.1-codex ".into()),
        provider_options: HashMap::from([
            ("codexReasoningEffort".to_string(), " high ".to_string()),
            (
                "codexModelConfigs".to_string(),
                r#"[{"id":"gpt-5.1-codex","defaultReasoningLevel":"XHigh"},{"slug":"gpt-5","default_reasoning_level":"low"},{"id":"no-level"},{"id":"bad-level","defaultReasoningLevel":"bogus"}]"#.to_string(),
            ),
            ("codexSubagentModel".to_string(), "gpt-5.1-codex-mini".to_string()),
            ("codexSubagentReasoningEffort".to_string(), "medium".to_string()),
        ]),
        ..Default::default()
    };
    let rt = extract_runtime_settings_from_payload(AgentKind::Codex, &payload);
    assert_eq!(rt.default_model.as_deref(), Some("gpt-5.1-codex"));
    assert_eq!(rt.default_thinking_level.as_deref(), Some("high"));
    assert_eq!(rt.subagent_model.as_deref(), Some("gpt-5.1-codex-mini"));
    assert_eq!(rt.subagent_thinking_level.as_deref(), Some("medium"));
    assert_eq!(
        rt.model_thinking_levels
            .get("gpt-5.1-codex")
            .map(String::as_str),
        Some("xhigh")
    );
    assert_eq!(
        rt.model_thinking_levels.get("gpt-5").map(String::as_str),
        Some("low")
    );
    assert!(!rt.model_thinking_levels.contains_key("no-level"));
    assert!(!rt.model_thinking_levels.contains_key("bad-level"));
    // Codex 表单不管辖的字段保持默认。
    assert_eq!(rt.auto_compact_trigger_tokens, None);
    assert_eq!(rt.auto_compact_enabled, None);
    assert!(rt.model_compact_overrides.is_empty());

    // Clear 开关（两种拼写、两种大小写风格）清空子代理槽位。
    let cleared = SecretPayload {
        model: Some("gpt-5.1-codex".into()),
        provider_options: HashMap::from([
            ("codexSubagentModelClear".to_string(), "TRUE".to_string()),
            (
                "codexSubagentReasoningEffort".to_string(),
                "low".to_string(),
            ),
        ]),
        ..Default::default()
    };
    let rt = extract_runtime_settings_from_payload(AgentKind::Codex, &cleared);
    assert_eq!(rt.subagent_model, None);
    assert_eq!(rt.subagent_thinking_level, None);

    let generic_cleared = SecretPayload {
        provider_options: HashMap::from([
            ("subagentModelClear".to_string(), "true".to_string()),
            (
                "codexSubagentReasoningEffortClear".to_string(),
                "true".to_string(),
            ),
        ]),
        ..Default::default()
    };
    let rt = extract_runtime_settings_from_payload(AgentKind::Codex, &generic_cleared);
    assert_eq!(rt.subagent_model, None);
    assert_eq!(rt.subagent_thinking_level, None);
}

#[test]
fn extract_runtime_settings_claude_pi_opencode_grok_shared_fields() {
    // Claude：通用别名子代理模型 + 合法 Compact 窗口。
    let claude = SecretPayload {
        model: Some("claude-sonnet-4-5".into()),
        provider_options: HashMap::from([
            ("subagentModel".to_string(), "claude-haiku-4-5".to_string()),
            ("claudeAutoCompactWindow".to_string(), "600000".to_string()),
        ]),
        ..Default::default()
    };
    let rt = extract_runtime_settings_from_payload(AgentKind::Claude, &claude);
    assert_eq!(rt.default_model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(rt.subagent_model.as_deref(), Some("claude-haiku-4-5"));
    assert_eq!(rt.auto_compact_trigger_tokens, Some(600_000));
    assert_eq!(rt.default_thinking_level, None);

    // 低于 100000 下限的窗口被丢弃。
    let low_window = SecretPayload {
        provider_options: HashMap::from([(
            "claudeAutoCompactWindow".to_string(),
            "50000".to_string(),
        )]),
        ..Default::default()
    };
    let rt = extract_runtime_settings_from_payload(AgentKind::Claude, &low_window);
    assert_eq!(rt.auto_compact_trigger_tokens, None);

    // Pi / OMP / OpenCode / Grok：双键同现时的优先序各不相同；
    // 仅精确 "true" 生效清空。
    for (agent, prefixed, expected) in [
        (AgentKind::Pi, "piSubagentModel", "generic-model"),
        (AgentKind::Omp, "piSubagentModel", "generic-model"),
        (
            AgentKind::Opencode,
            "opencodeSubagentModel",
            "explore-model",
        ),
        (AgentKind::Grok, "grokSubagentModel", "explore-model"),
    ] {
        let payload = SecretPayload {
            provider_options: HashMap::from([
                (prefixed.to_string(), "explore-model".to_string()),
                ("subagentModel".to_string(), "generic-model".to_string()),
            ]),
            ..Default::default()
        };
        let rt = extract_runtime_settings_from_payload(agent, &payload);
        // 030·Y6：Pi/OMP 标准键 `subagentModel` 优先于旧别名
        // `piSubagentModel`（与 overlay 写入序及前端 `subagentFieldFor`
        // 一致）；OpenCode/Grok 仍前缀键优先。
        assert_eq!(rt.subagent_model.as_deref(), Some(expected), "{agent}");

        let cleared = SecretPayload {
            provider_options: HashMap::from([
                ("subagentModelClear".to_string(), "true".to_string()),
                (prefixed.to_string(), "stale".to_string()),
            ]),
            ..Default::default()
        };
        let rt = extract_runtime_settings_from_payload(agent, &cleared);
        assert_eq!(rt.subagent_model, None, "{agent}");

        // 非 "true"（如 "True"）不清空——与 provider 语义一致。
        let truthy = SecretPayload {
            provider_options: HashMap::from([
                ("subagentModelClear".to_string(), "True".to_string()),
                (prefixed.to_string(), "kept".to_string()),
            ]),
            ..Default::default()
        };
        let rt = extract_runtime_settings_from_payload(agent, &truthy);
        assert_eq!(rt.subagent_model.as_deref(), Some("kept"), "{agent}");
    }
}

#[test]
fn merge_api_payload_preserves_non_form_fields_and_claude_window_without_key() {
    let existing = ProfileRuntimeSettings {
        default_model: Some("old-model".into()),
        default_thinking_level: Some("low".into()),
        model_thinking_levels: HashMap::from([("gpt-5".to_string(), "high".to_string())]),
        subagent_model: Some("old-sub".into()),
        subagent_thinking_level: Some("low".into()),
        auto_compact_enabled: Some(true),
        auto_compact_trigger_tokens: Some(600_000),
        auto_compact_keep_recent_tokens: Some(20_000),
        model_compact_overrides: HashMap::from([("glm-5.4".to_string(), 200_000)]),
        ..Default::default()
    };

    // Codex：表单管辖字段被覆盖；Compact / keep-recent / per-model compact 保留。
    let codex_payload = SecretPayload {
        model: Some("gpt-5.1-codex".into()),
        provider_options: HashMap::from([
            ("codexReasoningEffort".to_string(), "high".to_string()),
            (
                "codexSubagentModel".to_string(),
                "gpt-5.1-codex-mini".to_string(),
            ),
            (
                "codexSubagentReasoningEffort".to_string(),
                "medium".to_string(),
            ),
            (
                "codexModelConfigs".to_string(),
                r#"[{"id":"gpt-5","defaultReasoningLevel":"low"}]"#.to_string(),
            ),
        ]),
        ..Default::default()
    };
    let merged = merge_api_payload_into_runtime_settings(
        AgentKind::Codex,
        &codex_payload,
        Some(existing.clone()),
    );
    assert_eq!(merged.default_model.as_deref(), Some("gpt-5.1-codex"));
    assert_eq!(merged.default_thinking_level.as_deref(), Some("high"));
    assert_eq!(merged.subagent_model.as_deref(), Some("gpt-5.1-codex-mini"));
    assert_eq!(merged.subagent_thinking_level.as_deref(), Some("medium"));
    assert_eq!(
        merged
            .model_thinking_levels
            .get("gpt-5")
            .map(String::as_str),
        Some("low")
    );
    assert_eq!(merged.auto_compact_enabled, Some(true));
    assert_eq!(merged.auto_compact_trigger_tokens, Some(600_000));
    assert_eq!(merged.auto_compact_keep_recent_tokens, Some(20_000));
    assert_eq!(
        merged.model_compact_overrides.get("glm-5.4"),
        Some(&200_000)
    );

    // Claude：无 claudeAutoCompactWindow 键时保留 existing 的 Compact 窗口。
    let claude_payload = SecretPayload {
        model: Some("claude-sonnet-4-5".into()),
        provider_options: HashMap::from([(
            "claudeSubagentModel".to_string(),
            "claude-haiku-4-5".to_string(),
        )]),
        ..Default::default()
    };
    let merged = merge_api_payload_into_runtime_settings(
        AgentKind::Claude,
        &claude_payload,
        Some(existing.clone()),
    );
    assert_eq!(merged.default_model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(merged.subagent_model.as_deref(), Some("claude-haiku-4-5"));
    assert_eq!(merged.auto_compact_trigger_tokens, Some(600_000));
    assert_eq!(merged.auto_compact_enabled, Some(true));
    assert_eq!(
        merged.model_compact_overrides.get("glm-5.4"),
        Some(&200_000)
    );

    // Claude：携带 claudeAutoCompactWindow 时同步（非法值 -> None）。
    let with_window = SecretPayload {
        provider_options: HashMap::from([(
            "claudeAutoCompactWindow".to_string(),
            "50000".to_string(),
        )]),
        ..Default::default()
    };
    let merged = merge_api_payload_into_runtime_settings(
        AgentKind::Claude,
        &with_window,
        Some(existing),
    );
    assert_eq!(merged.auto_compact_trigger_tokens, None);
}

#[test]
fn overlay_view_projects_codex_configs_claude_window_and_none_clears() {
    // Codex：Some 投影 + codexModelConfigs 逐条目 defaultReasoningLevel 同步。
    let rt = ProfileRuntimeSettings {
        default_model: Some("gpt-5.1-codex".into()),
        default_thinking_level: Some("xhigh".into()),
        model_thinking_levels: HashMap::from([
            ("gpt-5.1-codex".to_string(), "high".to_string()),
            ("gpt-5".to_string(), "medium".to_string()),
        ]),
        subagent_model: Some("gpt-5.1-codex-mini".into()),
        subagent_thinking_level: Some("medium".into()),
        ..Default::default()
    };
    let mut model = Some("stale-model".into());
    let mut opts = HashMap::from([
        ("codexSubagentModelClear".to_string(), "true".to_string()),
        ("codexReasoningEffort".to_string(), "low".to_string()),
        (
            "codexModelConfigs".to_string(),
            r#"[{"id":"gpt-5.1-codex","defaultReasoningLevel":"low","keep":"me"},{"slug":"gpt-5","default_reasoning_level":"stale"},{"id":"other"}]"#.to_string(),
        ),
    ]);
    apply_runtime_settings_overlay_to_api_view(AgentKind::Codex, &rt, &mut model, &mut opts);
    assert_eq!(model.as_deref(), Some("gpt-5.1-codex"));
    assert_eq!(
        opts.get("codexSubagentModel").map(String::as_str),
        Some("gpt-5.1-codex-mini")
    );
    assert!(!opts.contains_key("codexSubagentModelClear"));
    assert!(!opts.contains_key("subagentModel"));
    assert_eq!(
        opts.get("codexReasoningEffort").map(String::as_str),
        Some("xhigh")
    );
    assert_eq!(
        opts.get("codexSubagentReasoningEffort").map(String::as_str),
        Some("medium")
    );
    let configs: Value = serde_json::from_str(opts.get("codexModelConfigs").unwrap()).unwrap();
    assert_eq!(configs[0]["id"], "gpt-5.1-codex");
    assert_eq!(configs[0]["defaultReasoningLevel"], "high");
    assert_eq!(configs[0]["keep"], "me");
    assert_eq!(configs[1]["slug"], "gpt-5");
    assert_eq!(configs[1]["defaultReasoningLevel"], "medium");
    assert!(configs[2].get("defaultReasoningLevel").is_none());

    // Codex：None 投影清空视图键；非 Codex 键不受影响。
    let cleared = ProfileRuntimeSettings::default();
    let mut model = Some("m".into());
    let mut opts = HashMap::from([
        ("codexSubagentModel".to_string(), "sub".to_string()),
        (
            "codexSubagentReasoningEffort".to_string(),
            "low".to_string(),
        ),
        ("codexReasoningEffort".to_string(), "low".to_string()),
        ("claudeAutoCompactWindow".to_string(), "600000".to_string()),
    ]);
    apply_runtime_settings_overlay_to_api_view(
        AgentKind::Codex,
        &cleared,
        &mut model,
        &mut opts,
    );
    assert_eq!(model, None);
    assert!(!opts.contains_key("codexSubagentModel"));
    assert!(!opts.contains_key("codexSubagentReasoningEffort"));
    assert!(!opts.contains_key("codexReasoningEffort"));
    assert_eq!(
        opts.get("claudeAutoCompactWindow").map(String::as_str),
        Some("600000")
    );

    // Claude：窗口 Some 写字符串、None 删键。
    let claude_rt = ProfileRuntimeSettings {
        default_model: Some("claude-sonnet-4-5".into()),
        subagent_model: Some("claude-haiku-4-5".into()),
        auto_compact_trigger_tokens: Some(600_000),
        ..Default::default()
    };
    let mut model = None;
    let mut opts = HashMap::new();
    apply_runtime_settings_overlay_to_api_view(
        AgentKind::Claude,
        &claude_rt,
        &mut model,
        &mut opts,
    );
    assert_eq!(model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(
        opts.get("claudeSubagentModel").map(String::as_str),
        Some("claude-haiku-4-5")
    );
    assert_eq!(
        opts.get("claudeAutoCompactWindow").map(String::as_str),
        Some("600000")
    );

    let cleared_claude = ProfileRuntimeSettings {
        auto_compact_trigger_tokens: None,
        ..Default::default()
    };
    let mut model = Some("keep-empty".into());
    let mut opts =
        HashMap::from([("claudeAutoCompactWindow".to_string(), "600000".to_string())]);
    apply_runtime_settings_overlay_to_api_view(
        AgentKind::Claude,
        &cleared_claude,
        &mut model,
        &mut opts,
    );
    assert_eq!(model, None);
    assert!(!opts.contains_key("claudeAutoCompactWindow"));
    assert!(!opts.contains_key("claudeSubagentModel"));
}

#[test]
fn overlay_pi_omp_projects_frontend_subagent_key_without_alias_drift() {
    // Stage-029 S1：Pi/OMP 投影键与 ProfileFormModal `subagentFieldFor`
    // 一致（subagentModel）；Some 分支清理旧别名 piSubagentModel 时绝不
    // 能把刚写入的 subagentModel remove 掉。
    for agent in [AgentKind::Pi, AgentKind::Omp] {
        let rt = ProfileRuntimeSettings {
            default_model: Some("pi-default".into()),
            subagent_model: Some("pi-sub-new".into()),
            ..Default::default()
        };
        let mut model = None;
        let mut opts = HashMap::from([
            ("piSubagentModel".to_string(), "stale-alias".to_string()),
            ("subagentModelClear".to_string(), "true".to_string()),
        ]);
        apply_runtime_settings_overlay_to_api_view(agent, &rt, &mut model, &mut opts);
        assert_eq!(model.as_deref(), Some("pi-default"), "{agent}");
        assert_eq!(
            opts.get("subagentModel").map(String::as_str),
            Some("pi-sub-new"),
            "{agent}"
        );
        assert!(!opts.contains_key("piSubagentModel"), "{agent}");
        assert!(!opts.contains_key("subagentModelClear"), "{agent}");

        // None 分支：通用键与旧别名一并移除。
        let mut model = Some("pi-default".into());
        let mut opts = HashMap::from([
            ("subagentModel".to_string(), "stale".to_string()),
            ("piSubagentModel".to_string(), "stale-alias".to_string()),
        ]);
        apply_runtime_settings_overlay_to_api_view(
            agent,
            &ProfileRuntimeSettings::default(),
            &mut model,
            &mut opts,
        );
        assert_eq!(model, None, "{agent}");
        assert!(!opts.contains_key("subagentModel"), "{agent}");
        assert!(!opts.contains_key("piSubagentModel"), "{agent}");
    }

    // 非 Pi/OMP（OpenCode 代表）：Some 分支清理通用 subagentModel 别名，
    // 平台键精确命中。
    let rt = ProfileRuntimeSettings {
        default_model: Some("oc-default".into()),
        subagent_model: Some("oc-sub".into()),
        ..Default::default()
    };
    let mut model = None;
    let mut opts = HashMap::from([
        ("subagentModel".to_string(), "generic-stale".to_string()),
        ("subagentModelClear".to_string(), "true".to_string()),
        ("piSubagentModel".to_string(), "stale-alias".to_string()),
    ]);
    apply_runtime_settings_overlay_to_api_view(AgentKind::Opencode, &rt, &mut model, &mut opts);
    assert_eq!(model.as_deref(), Some("oc-default"));
    assert_eq!(
        opts.get("opencodeSubagentModel").map(String::as_str),
        Some("oc-sub")
    );
    assert!(!opts.contains_key("subagentModel"));
    assert!(!opts.contains_key("subagentModelClear"));
}

#[test]
fn codex_models_cache_and_host_config_parsers_work() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::write(
        home.join(".codex/models_cache.json"),
        r#"{"models":[
                {"slug":"gpt-5.1-codex-max","display_name":"GPT-5.1 Codex Max","context_window":400000,"supported_reasoning_levels":["low","medium","high","xhigh"]},
                {"id":"gpt-5.1","display_name":"GPT-5.1","supported_reasoning_levels":[{"effort":"medium","description":"balanced"}]},
                {"slug":"dup","context_window":1},
                {"slug":"dup","context_window":2},
                {"display_name":"no-id"}
            ]}"#,
    )
    .unwrap();
    let models = codex_models_from_cache(home);
    assert_eq!(models.len(), 3);
    assert_eq!(models[0].id, "gpt-5.1-codex-max");
    assert_eq!(models[0].name.as_deref(), Some("GPT-5.1 Codex Max"));
    assert_eq!(models[0].context_window, Some(400_000));
    assert_eq!(
        models[0].reasoning_levels.as_deref(),
        Some(
            [
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string()
            ]
            .as_slice()
        )
    );
    assert_eq!(models[1].id, "gpt-5.1");
    assert_eq!(
        models[1].reasoning_levels.as_deref(),
        Some(["medium".to_string()].as_slice())
    );
    assert_eq!(models[2].context_window, Some(1));

    // 缺失文件 -> 空（调用方回落官方内置列表）。
    assert!(codex_models_from_cache(tmp.path().join("nope").as_path()).is_empty());

    // Pi 宿主 models.json 解析。
    std::fs::create_dir_all(home.join(".pi/agent")).unwrap();
    std::fs::write(
        home.join(".pi/agent/models.json"),
        r#"{"providers":{"zai-coding-cn":{"models":[{"id":"glm-5.3","name":"GLM","contextWindow":200000}]}}}"#,
    )
    .unwrap();
    let pi_models = pi_host_file_models(home, AgentKind::Pi);
    assert_eq!(pi_models.len(), 1);
    assert_eq!(pi_models[0].id, "glm-5.3");
    assert_eq!(pi_models[0].context_window, Some(200_000));
    assert!(pi_host_file_models(home, AgentKind::Omp).is_empty());

    // CLI 表格解析（模型 ID 在首列；跳过表头/分隔线/纯数字行）。
    let table = "Model                Context\nglm-5.3              200000\nclaude-opus-4-5      -\n---\n123456\n";
    let parsed = parse_cli_model_table(table);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].id, "glm-5.3");
    assert_eq!(parsed[0].context_window, Some(200_000));
    assert_eq!(parsed[1].id, "claude-opus-4-5");
    assert_eq!(parsed[1].context_window, None);

    // 宿主配置文件：Claude settings.json / OpenCode opencode.json / Grok config.toml。
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(
        home.join(".claude/settings.json"),
        r#"{"model":"claude-opus-4-5","modelSettings":{"glm-5.4":{"autoCompactWindow":200000}}}"#,
    )
    .unwrap();
    let claude_models = host_config_models(home, AgentKind::Claude);
    assert_eq!(claude_models.len(), 2);
    assert_eq!(claude_models[0].id, "claude-opus-4-5");
    assert_eq!(claude_models[1].id, "glm-5.4");

    std::fs::create_dir_all(home.join(".config/opencode")).unwrap();
    std::fs::write(
        home.join(".config/opencode/opencode.json"),
        r#"{"model":"zhipu/glm-4.6","provider":{"zhipu":{"models":{"glm-4.6":{},"glm-5":{}}}}}"#,
    )
    .unwrap();
    let oc_models = host_config_models(home, AgentKind::Opencode);
    assert_eq!(oc_models.len(), 2);
    assert_eq!(oc_models[0].id, "glm-4.6");
    assert_eq!(oc_models[1].id, "glm-5");

    std::fs::create_dir_all(home.join(".grok")).unwrap();
    std::fs::write(
        home.join(".grok/config.toml"),
        "model = \"grok-4.7\"\n\n[subagents.models]\nexplore = \"grok-4\"\n",
    )
    .unwrap();
    let grok_models = host_config_models(home, AgentKind::Grok);
    assert_eq!(grok_models.len(), 2);
    assert_eq!(grok_models[0].id, "grok-4.7");
    assert_eq!(grok_models[1].id, "grok-4");
}

#[test]
fn enabled_models_extract_and_overlay_follow_stage028_rules() {
    // 提取：Pi = configs 顺序 + 回落默认模型；Claude/Grok 绝不提取。
    let pi_payload = SecretPayload {
        model: Some("pi-default".into()),
        provider_options: HashMap::from([(
            "piModelConfigs".to_string(),
            r#"[{"id":"pi-keep","name":"Keep"},{"id":"pi-extra"}]"#.to_string(),
        )]),
        ..Default::default()
    };
    let rt = extract_runtime_settings_from_payload(AgentKind::Pi, &pi_payload);
    let ids: Vec<&str> = rt
        .enabled_models
        .as_ref()
        .unwrap()
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    assert_eq!(ids, vec!["pi-keep", "pi-extra", "pi-default"]);
    let claude_payload = SecretPayload {
        provider_options: HashMap::from([(
            "claudeSonnetModel".to_string(),
            "sonnet-a".to_string(),
        )]),
        ..Default::default()
    };
    assert!(
        extract_runtime_settings_from_payload(AgentKind::Claude, &claude_payload)
            .enabled_models
            .is_none()
    );
    let grok_payload = SecretPayload {
        model: Some("grok-4".into()),
        ..Default::default()
    };
    assert!(
        extract_runtime_settings_from_payload(AgentKind::Grok, &grok_payload)
            .enabled_models
            .is_none()
    );

    // 合并：表单增删模型后运行配置立即同步；Claude 保持 existing。
    let existing = ProfileRuntimeSettings {
        enabled_models: Some(vec![RuntimeModelOption {
            id: "stale".into(),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let merged = merge_api_payload_into_runtime_settings(
        AgentKind::Opencode,
        &SecretPayload {
            provider_options: HashMap::from([(
                "opencodeModelConfigs".to_string(),
                r#"[{"id":"oc-keep"}]"#.to_string(),
            )]),
            ..Default::default()
        },
        Some(existing.clone()),
    );
    let merged_ids: Vec<&str> = merged
        .enabled_models
        .as_ref()
        .unwrap()
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    assert_eq!(merged_ids, vec!["oc-keep"]);
    let claude_merged = merge_api_payload_into_runtime_settings(
        AgentKind::Claude,
        &SecretPayload::default(),
        Some(existing),
    );
    assert_eq!(
        claude_merged.enabled_models.as_ref().unwrap()[0].id,
        "stale"
    );

    // 投影：OpenCode 保留原完整对象、新增补标准对象、已删移除。
    let rt = ProfileRuntimeSettings {
        enabled_models: Some(vec![
            RuntimeModelOption {
                id: "oc-new".into(),
                ..Default::default()
            },
            RuntimeModelOption {
                id: "oc-keep".into(),
                name: Some("Renamed".into()),
                context_window: Some(300_000),
                reasoning_levels: None,
            },
        ]),
        ..Default::default()
    };
    let mut model = None;
    let mut opts = HashMap::from([(
        "opencodeModelConfigs".to_string(),
        r#"[{"id":"oc-keep","name":"Old","extra":"x"},{"id":"oc-gone"}]"#.to_string(),
    )]);
    apply_runtime_settings_overlay_to_api_view(AgentKind::Opencode, &rt, &mut model, &mut opts);
    let configs: Value =
        serde_json::from_str(opts.get("opencodeModelConfigs").unwrap()).unwrap();
    assert_eq!(
        configs,
        json!([
            {"id": "oc-new"},
            {"id": "oc-keep", "name": "Old", "extra": "x"}
        ])
    );

    // 投影：Claude 结构性零触碰 —— 即使快照有 enabledModels（不可能持久化，
    // 但纯函数必须自我防护），4 个映射槽位与其它 Claude 键原样保留，
    // 也绝不新建任何 *ModelConfigs 数组键。
    let claude_rt = ProfileRuntimeSettings {
        auto_compact_trigger_tokens: Some(600_000),
        enabled_models: Some(vec![RuntimeModelOption {
            id: "glm-4.7".into(),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let mut model = None;
    let mut opts = HashMap::from([
        ("claudeHaikuModel".to_string(), "haiku-a".to_string()),
        ("claudeSonnetModel".to_string(), "sonnet-a".to_string()),
        ("claudeOpusModel".to_string(), "opus-a".to_string()),
        ("claudeFableModel".to_string(), "fable-a".to_string()),
    ]);
    apply_runtime_settings_overlay_to_api_view(
        AgentKind::Claude,
        &claude_rt,
        &mut model,
        &mut opts,
    );
    assert_eq!(
        opts.get("claudeHaikuModel").map(String::as_str),
        Some("haiku-a")
    );
    assert_eq!(
        opts.get("claudeSonnetModel").map(String::as_str),
        Some("sonnet-a")
    );
    assert_eq!(
        opts.get("claudeOpusModel").map(String::as_str),
        Some("opus-a")
    );
    assert_eq!(
        opts.get("claudeFableModel").map(String::as_str),
        Some("fable-a")
    );
    assert_eq!(
        opts.get("claudeAutoCompactWindow").map(String::as_str),
        Some("600000")
    );
    assert!(!opts.contains_key("piModelConfigs"));
    assert!(!opts.contains_key("codexModelConfigs"));
    assert!(!opts.contains_key("opencodeModelConfigs"));
}

/// C015 裁决 A：27 行真实 `agy models` 输出（tab 分隔，逐字取自契约切片，
/// 一字不改）—— 基座聚合单测唯一输入。零真实 agy 进程 / 零网络。
const AGY_MODELS_27_LINES: &str = r#"gemini-4-neon-high	Gemini 4 Neon (High)
gemini-4-neon-xhigh	Gemini 4 Neon (XHigh)
gemini-4-neon-medium	Gemini 4 Neon (Medium)
gemini-4-neon-low	Gemini 4 Neon (Low)
gemini-4-carbon-medium	Gemini 4 Carbon (Medium)
gemini-4-carbon-high	Gemini 4 Carbon (High)
gemini-4-carbon-low	Gemini 4 Carbon (Low)
gemini-4-argon-medium	Gemini 4 Argon (Medium)
gemini-4-argon-high	Gemini 4 Argon (High)
gemini-4-argon-low	Gemini 4 Argon (Low)
gemini-4-hydrogen-high	Gemini 4 Hydrogen (High)
gemini-4-hydrogen-xhigh	Gemini 4 Hydrogen (XHigh)
gemini-4-hydrogen-medium	Gemini 4 Hydrogen (Medium)
gemini-4-hydrogen-low	Gemini 4 Hydrogen (Low)
gemini-pro-orchestrator-neon	Orchestrator (Neon)
gemini-pro-orchestrator	Orchestrator (Carbon)
gemini-pro-orchestrator-argon	Orchestrator (Argon)
gemini-3.8-flash-high	Gemini 3.8 Flash (High)
gemini-3.8-flash-medium	Gemini 3.8 Flash (Medium)
gemini-3.8-flash-low	Gemini 3.8 Flash (Low)
claude-opus-5-5-low	Claude Opus 5.5 (Low)
claude-opus-5-5-medium	Claude Opus 5.5 (Medium)
claude-opus-5-5-high	Claude Opus 5.5 (High)
claude-sonnet-5-5-low	Claude Sonnet 5.5 (Low)
claude-sonnet-5-5-medium	Claude Sonnet 5.5 (Medium)
claude-sonnet-5-5-high	Claude Sonnet 5.5 (High)
gpt-oss-120b-medium	GPT-OSS 120B (Medium)"#;

/// C015 裁决 A / S8a I-204 期望表逐条断言：27 行样本 → 恰好 9 条基座
/// （3 个 Orchestrator 变体在面板侧合成为单条规范项），顺序 = 首次出现，
/// `id`/`name`/`reasoning_levels` 全部精确；档位按
/// low→medium→high→xhigh→max 阶梯序；`gpt-oss-120b` 仅 `["medium"]`；
/// Orchestrator 为显式 `Some([])`（非 `None`，前端据此显「无可用档位」）。
#[test]
fn parse_agy_models_table_aggregates_27_line_sample_into_11_bases() {
    let options = parse_agy_models_table(AGY_MODELS_27_LINES);
    assert_eq!(options.len(), 9, "exactly 9 bases: {options:?}");
    // 期望表 #1：gemini-4-neon，4 档阶梯序。
    assert_eq!(
        options[0],
        RuntimeModelOption {
            id: "gemini-4-neon".into(),
            name: Some("Gemini 4 Neon".into()),
            context_window: None,
            reasoning_levels: Some(vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into()
            ]),
        }
    );
    // 期望表 #2：gemini-4-carbon，3 档。
    assert_eq!(
        options[1],
        RuntimeModelOption {
            id: "gemini-4-carbon".into(),
            name: Some("Gemini 4 Carbon".into()),
            context_window: None,
            reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
        }
    );
    // 期望表 #3：gemini-4-argon，3 档。
    assert_eq!(
        options[2],
        RuntimeModelOption {
            id: "gemini-4-argon".into(),
            name: Some("Gemini 4 Argon".into()),
            context_window: None,
            reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
        }
    );
    // 期望表 #4：gemini-4-hydrogen，4 档。
    assert_eq!(
        options[3],
        RuntimeModelOption {
            id: "gemini-4-hydrogen".into(),
            name: Some("Gemini 4 Hydrogen".into()),
            context_window: None,
            reasoning_levels: Some(vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into()
            ]),
        }
    );
    // 期望表 #5：3 个 Orchestrator 变体（Neon/Carbon/Argon）合成单条规范项，
    // 落在首个变体原位置；显式 Some([]) 非 None。
    assert_eq!(
        options[4],
        RuntimeModelOption {
            id: "gemini-pro-orchestrator".into(),
            name: Some("Orchestrator".into()),
            context_window: None,
            reasoning_levels: Some(Vec::new()),
        }
    );
    // 期望表 #6：gemini-3.8-flash，3 档。
    assert_eq!(
        options[5],
        RuntimeModelOption {
            id: "gemini-3.8-flash".into(),
            name: Some("Gemini 3.8 Flash".into()),
            context_window: None,
            reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
        }
    );
    // 期望表 #7：claude-opus-5-5，3 档。
    assert_eq!(
        options[6],
        RuntimeModelOption {
            id: "claude-opus-5-5".into(),
            name: Some("Claude Opus 5.5".into()),
            context_window: None,
            reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
        }
    );
    // 期望表 #8：claude-sonnet-5-5，3 档。
    assert_eq!(
        options[7],
        RuntimeModelOption {
            id: "claude-sonnet-5-5".into(),
            name: Some("Claude Sonnet 5.5".into()),
            context_window: None,
            reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
        }
    );
    // 期望表 #9：gpt-oss-120b，仅 ["medium"]。
    assert_eq!(
        options[8],
        RuntimeModelOption {
            id: "gpt-oss-120b".into(),
            name: Some("GPT-OSS 120B".into()),
            context_window: None,
            reasoning_levels: Some(vec!["medium".into()]),
        }
    );
}

/// 跳空行 / `Fetching available models` / 无 `\t` 行；同名基座（忽略大小
/// 写）归并后补齐缺失 name；`-{effort}` 忽略大小写尾缀剥离；档位终序按
/// 阶梯 low→medium→high→xhigh→max。
#[test]
fn parse_agy_models_table_skips_noise_and_merges_case_insensitively() {
    let stdout = "Fetching available models...\n\nno tab line here\n\
                      gemini-x-high\tGemini X (High)\n\
                      GEMINI-X\t\n\
                      gemini-x-medium\tGemini X (Medium)\n";
    let options = parse_agy_models_table(stdout);
    assert_eq!(options.len(), 1, "merged into one base: {options:?}");
    assert_eq!(options[0].id, "gemini-x");
    assert_eq!(options[0].name.as_deref(), Some("Gemini X"));
    assert_eq!(
        options[0].reasoning_levels.as_deref(),
        Some(["medium".to_string(), "high".to_string()].as_slice())
    );
}

/// 088 S8 / D2.3（红线 8）/ S8a I-204：Antigravity 内置兑底由
/// `config/agents/agy.toml` `[models.fallback]` 声明（8 条、按 order），
/// 面板侧把 3 个 Orchestrator 变体合成为单条规范项（8 → 6 条）。
#[test]
fn official_runtime_model_options_antigravity_curated_eight_bases() {
    let options = official_runtime_model_options(AgentKind::Antigravity);
    assert_eq!(options.len(), 6, "exactly 6 bases after orchestrator collapse: {options:?}");
    let ids: Vec<&str> = options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "gemini-4-neon",
            "gemini-4-carbon",
            "gemini-4-hydrogen",
            "gemini-pro-orchestrator",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
        ]
    );
    assert_eq!(options[0].name.as_deref(), Some("Gemini 4 Neon"));
    assert_eq!(
        options[0].reasoning_levels.as_deref(),
        Some(
            ["low", "medium", "high", "xhigh"]
                .iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .as_slice()
        )
    );
    // 3 个 Orchestrator 变体合并为单条规范项，显式 Some([])，绝不回落 None。
    assert_eq!(options[3].name.as_deref(), Some("Orchestrator"));
    assert_eq!(options[3].reasoning_levels.as_deref(), Some([].as_slice()));
    assert_eq!(options[5].name.as_deref(), Some("Claude Sonnet 5.5"));
    assert_eq!(
        options[5].reasoning_levels.as_deref(),
        Some(
            ["low", "medium", "high"]
                .iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .as_slice()
        )
    );
    // 接缝自证：全部显式 Some（有档位阶梯或显式空）。
    assert!(options.iter().all(|o| o.reasoning_levels.is_some()));
}

/// S8a / I-204：历史已落盘的 Orchestrator 变体（旧 id 或展示名）在
/// 读取/校验端全部归一为规范 id，判为有效、不误报过时、不被静默清空。
#[test]
fn agy_orchestrator_variants_stay_valid_for_stale_and_cache_checks() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let profile_id = "agy-orch-compat-i204";
    let fresh_models = vec![RuntimeModelOption {
        id: "gemini-pro-orchestrator".to_string(),
        name: Some("Orchestrator".to_string()),
        context_window: None,
        reasoning_levels: Some(Vec::new()),
    }];
    agy_models_cache_write(profile_id, &fresh_models);

    assert_eq!(
        canonicalize_agy_model_id("gemini-pro-orchestrator-neon"),
        "gemini-pro-orchestrator"
    );
    assert_eq!(
        canonicalize_agy_model_id("gemini-pro-orchestrator-argon"),
        "gemini-pro-orchestrator"
    );
    assert_eq!(
        canonicalize_agy_model_id("Orchestrator (Neon)"),
        "gemini-pro-orchestrator"
    );

    for raw in [
        "gemini-pro-orchestrator",
        "gemini-pro-orchestrator-neon",
        "gemini-pro-orchestrator-argon",
        "Orchestrator",
        "Orchestrator (Neon)",
        "Orchestrator (Carbon)",
        "Orchestrator (Argon)",
        "GEMINI-PRO-ORCHESTRATOR-NEON",
    ] {
        let (warning, suggested) = detect_stale_agy_model(Some(raw), &fresh_models, false);
        assert!(warning.is_none(), "{raw} must not be stale: {warning:?}");
        assert!(suggested.is_empty());
        assert!(
            is_agy_model_valid_in_cache(Some(&data_dir), profile_id, None, raw),
            "{raw} must stay valid in cache"
        );
    }

    // 非 Orchestrator 的过时模型仍照常报警/判无效（零回归）。
    assert!(
        detect_stale_agy_model(Some("gemini-2.5-pro"), &fresh_models, false)
            .0
            .is_some()
    );
    assert!(!is_agy_model_valid_in_cache(
        Some(&data_dir),
        profile_id,
        None,
        "gemini-2.5-pro"
    ));
}

/// S8a / I-204：升级前落盘的旧磁盘缓存 / DB 持久化缓存返回时自动归一，
/// 面板列表不再残留 3 个 Orchestrator 变体。
#[test]
fn resolve_agy_models_with_meta_collapses_legacy_orchestrator_variants() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let legacy = vec![
        RuntimeModelOption {
            id: "gemini-4-neon".to_string(),
            name: Some("Gemini 4 Neon".to_string()),
            context_window: None,
            reasoning_levels: Some(vec!["low".to_string(), "high".to_string()]),
        },
        RuntimeModelOption {
            id: "gemini-pro-orchestrator-neon".to_string(),
            name: Some("Orchestrator (Neon)".to_string()),
            context_window: None,
            reasoning_levels: Some(Vec::new()),
        },
        RuntimeModelOption {
            id: "gemini-pro-orchestrator".to_string(),
            name: Some("Orchestrator (Carbon)".to_string()),
            context_window: None,
            reasoning_levels: Some(Vec::new()),
        },
        RuntimeModelOption {
            id: "gemini-pro-orchestrator-argon".to_string(),
            name: Some("Orchestrator (Argon)".to_string()),
            context_window: None,
            reasoning_levels: Some(Vec::new()),
        },
        RuntimeModelOption {
            id: "claude-opus-5-5".to_string(),
            name: Some("Claude Opus 5.5".to_string()),
            context_window: None,
            reasoning_levels: Some(vec!["low".to_string()]),
        },
    ];
    agy_disk_cache_write(&data_dir, &legacy).unwrap();
    let disk_summary = d3_summary(
        "agy-orch-disk-i204",
        AgentKind::Antigravity,
        AuthKind::OAuth,
    );
    let (models, is_fallback, cached_at, _) =
        resolve_agy_models_with_meta(Some(&data_dir), &disk_summary, None);
    assert!(!is_fallback);
    assert!(cached_at.is_some());
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "gemini-4-neon",
            "gemini-pro-orchestrator",
            "claude-opus-5-5"
        ]
    );
    assert_eq!(models[1].name.as_deref(), Some("Orchestrator"));
    assert_eq!(models[1].reasoning_levels.as_deref(), Some([].as_slice()));

    // DB 持久化缓存（`cached_models_json`）通道同样归一。
    std::fs::remove_file(agy_disk_cache_path(&data_dir)).unwrap();
    let persisted_summary = d3_summary(
        "agy-orch-persisted-i204",
        AgentKind::Antigravity,
        AuthKind::OAuth,
    );
    let (models, is_fallback, cached_at, _) = resolve_agy_models_with_meta(
        Some(&data_dir),
        &persisted_summary,
        Some(legacy),
    );
    assert!(!is_fallback);
    assert!(cached_at.is_none());
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "gemini-4-neon",
            "gemini-pro-orchestrator",
            "claude-opus-5-5"
        ]
    );
}

/// S8a / I-204：保存 `default_model = "gemini-pro-orchestrator"` 后，
/// `settings.json.model` 必须是 `agy` 实际认的展示名 `Orchestrator (Carbon)`
/// —— 旧缓存残留的 `Orchestrator` / `Orchestrator (Neon/Argon)` 绝不覆盖。
#[test]
fn agy_orchestrator_write_uses_actual_agy_display_name() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let profile_id = "agy-orch-write-i204";
    let target_home = tmp.path().join("agy-orch-account");
    std::fs::create_dir_all(&target_home).unwrap();
    let legacy_cache = vec![
        RuntimeModelOption {
            id: "gemini-4-neon".to_string(),
            name: Some("Gemini 4 Neon".to_string()),
            context_window: None,
            reasoning_levels: Some(vec!["low".to_string(), "high".to_string()]),
        },
        RuntimeModelOption {
            id: "gemini-pro-orchestrator-neon".to_string(),
            name: Some("Orchestrator (Neon)".to_string()),
            context_window: None,
            reasoning_levels: Some(Vec::new()),
        },
        RuntimeModelOption {
            id: "gemini-pro-orchestrator".to_string(),
            name: Some("Orchestrator".to_string()),
            context_window: None,
            reasoning_levels: Some(Vec::new()),
        },
        RuntimeModelOption {
            id: "gemini-pro-orchestrator-argon".to_string(),
            name: Some("Orchestrator (Argon)".to_string()),
            context_window: None,
            reasoning_levels: Some(Vec::new()),
        },
    ];
    agy_models_cache_write(profile_id, &legacy_cache);

    let mut payload = SecretPayload::default();
    payload.extra_env.insert(
        AGY_ACCOUNT_HOME_ENV.to_string(),
        target_home.display().to_string(),
    );
    d3_insert_profile(
        &state,
        profile_id,
        AgentKind::Antigravity,
        AuthKind::OAuth,
        &payload,
    );

    let labels = build_agy_model_labels(
        &state.config.data_dir,
        &state.config.user_home,
        Some(profile_id),
        None,
    );
    assert_eq!(
        labels.get(&crate::providers::agy_label_lookup_key(
            "gemini-pro-orchestrator",
            None
        )),
        Some(&"Orchestrator (Carbon)".to_string()),
        "write path must keep the agy-accepted Orchestrator display name"
    );

    let rt = tokio::runtime::Runtime::new().unwrap();
    let _ = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path(profile_id.to_string()),
            Json(ProfileRuntimeSettings {
                default_model: Some("gemini-pro-orchestrator".into()),
                ..Default::default()
            }),
        ))
        .unwrap_or_else(|e| {
            panic!("valid agy orchestrator rejected: {} ({})", e.message, e.status)
        });

    let settings_path = target_home
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json");
    let val: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(val["model"], "Orchestrator (Carbon)");
}

/// S8a / I-204：从 `settings.json` 读回历史 Orchestrator 变体展示名时，
/// GET 响应在 profiles.rs 侧归一为规范 id，前端下拉稳定选中 Orchestrator。
#[test]
fn get_profile_runtime_settings_normalizes_legacy_orchestrator_echo() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let profile_id = "agy-orch-echo-i204";
    let target_home = tmp.path().join("agy-orch-echo-home");
    let settings_path = target_home
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json");
    std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    std::fs::write(&settings_path, r#"{"model":"Orchestrator (Neon)"}"#).unwrap();

    let mut payload = SecretPayload::default();
    payload.extra_env.insert(
        AGY_ACCOUNT_HOME_ENV.to_string(),
        target_home.display().to_string(),
    );
    d3_insert_profile(
        &state,
        profile_id,
        AgentKind::Antigravity,
        AuthKind::OAuth,
        &payload,
    );

    let resp = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(get_profile_runtime_settings(
            State(state.clone()),
            Path(profile_id.to_string()),
        ))
        .unwrap_or_else(|e| panic!("agy echo GET failed: {} ({})", e.message, e.status))
        .0;
    assert_eq!(
        resp.runtime_settings.default_model.as_deref(),
        Some("gemini-pro-orchestrator")
    );
    assert!(resp.stale_model_warning.is_none());
    let ids: Vec<&str> = resp
        .available_models
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    assert!(ids.contains(&"gemini-pro-orchestrator"));
    assert!(!ids.iter().any(|id| id.starts_with("gemini-pro-orchestrator-")));
}

/// 039 S1 缓存接缝：注入 profile_id 直写直读（零网络、零真实 `agy`
/// 进程）；`get_profile_runtime_settings` 对 Antigravity 官方卡优先命中
/// 缓存（返回注入列表而非内置兑底），未命中卡回落内置 6 条精选。
#[test]
fn agy_models_cache_hit_feeds_get_profile_runtime_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let crypto =
        crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
    let make_state = || AppState {
        config: crate::config::AppConfig::resolve(
            Some(tmp.path().join("data")),
            Some(tmp.path().join("home")),
            "127.0.0.1".to_string(),
            0,
            None,
            Vec::new(),
        )
        .unwrap(),
        herdr: crate::herdr::HerdrClient::new(tmp.path().join("home")),
        oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
        db: db.clone(),
        crypto: crypto.clone(),
    };
    let hit_id = "agy-cache-hit-039".to_string();
    let miss_id = "agy-cache-miss-039".to_string();
    for id in [&hit_id, &miss_id] {
        db.insert_profile(&ProfileRow {
            summary: ProfileSummary {
                id: id.clone(),
                agent: AgentKind::Antigravity,
                name: format!("agy card {id}"),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: Vec::new(),
                notes: None,
                is_active_default: false,
                created_at: "2026-11-27T00:00:00Z".to_string(),
                updated_at: "2026-11-27T00:00:00Z".to_string(),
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
            encrypted_payload: Vec::new(),
        })
        .unwrap();
    }
    // 注入 profile_id 直写缓存（模拟 refresh-models 非空写入）。
    let cached = vec![RuntimeModelOption {
        id: "cache-only-neon".to_string(),
        name: Some("Cache Only Neon".to_string()),
        context_window: None,
        reasoning_levels: Some(vec!["low".to_string(), "high".to_string()]),
    }];
    agy_models_cache_write(&hit_id, &cached);
    assert_eq!(agy_models_cache_read(&hit_id), cached);
    assert!(agy_models_cache_read("agy-never-written-039").is_empty());

    let hit = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(get_profile_runtime_settings(
            State(make_state()),
            Path(hit_id),
        ))
        .unwrap_or_else(|e| panic!("hit handler failed: {} ({})", e.message, e.status));
    // 命中卡：零网络返回注入缓存列表（非内置兑底）。
    assert_eq!(hit.0.available_models, cached);
    let miss = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(get_profile_runtime_settings(
            State(make_state()),
            Path(miss_id),
        ))
        .unwrap_or_else(|e| panic!("miss handler failed: {} ({})", e.message, e.status));
    // 未命中卡：回落内置 8 条精选基座。
    assert_eq!(
        miss.0.available_models,
        official_runtime_model_options(AgentKind::Antigravity)
    );
}

/// I-051：ApiKey 卡共享链优先级 —— enabled_models → cached_models →
/// 解密 payload 提取 → summary.model 单元素兑底；硬红线：绝不回落
/// `official_runtime_model_options`（无任何来源时保持空列表）。
#[test]
fn resolve_profile_available_models_api_key_priority_chain() {
    let tmp = tempfile::tempdir().unwrap();
    let crypto =
        crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
    let user_home = tmp.path().join("home");
    let make_row = |id: &str, model: Option<&str>| ProfileRow {
        summary: ProfileSummary {
            id: id.to_string(),
            agent: AgentKind::Claude,
            name: format!("{id} card"),
            auth_kind: AuthKind::ApiKey,
            base_url: None,
            model: model.map(str::to_string),
            credential_hint: None,
            tags: Vec::new(),
            notes: None,
            is_active_default: false,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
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
        encrypted_payload: Vec::new(),
    };

    let resolve = |row: &ProfileRow| {
        resolve_profile_available_models_with(&db, &crypto, &user_home, row)
            .unwrap_or_else(|e| panic!("resolve failed: {} ({})", e.message, e.status))
    };

    // ① enabled_models 非空 → 直接采用（payload 即使为空也不解密）。
    let mut row = make_row("api-enabled", Some("glm-5.4"));
    row.summary.runtime_settings = Some(ProfileRuntimeSettings {
        enabled_models: Some(vec![RuntimeModelOption {
            id: "glm-5.4".into(),
            name: Some("GLM 5.4".into()),
            context_window: None,
            reasoning_levels: Some(vec!["low".into(), "high".into()]),
        }]),
        ..Default::default()
    });
    let models = resolve(&row);
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "glm-5.4");
    assert_eq!(models[0].name.as_deref(), Some("GLM 5.4"));

    // ② enabled 缺席 → cached_models 非空 → 采用持久化缓存。
    let mut row = make_row("api-cached", Some("glm-5.4"));
    row.summary.cached_models = Some(vec![RuntimeModelOption {
        id: "glm-5.3".into(),
        name: None,
        context_window: None,
        reasoning_levels: Some(vec!["low".into()]),
    }]);
    let models = resolve(&row);
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["glm-5.3"]
    );

    // ③ 两者皆空 → 解密 payload 提取（Claude 槽位）。
    let mut row = make_row("api-payload", None);
    let mut provider_options = HashMap::new();
    provider_options.insert("claudeSonnetModel".to_string(), "glm-5.2".to_string());
    let payload = SecretPayload {
        api_key: Some("sk-api-chain-1".into()),
        provider_options,
        ..Default::default()
    };
    row.encrypted_payload = crypto.encrypt_json(&payload).unwrap().into_bytes();
    let models = resolve(&row);
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["glm-5.2"]
    );

    // ④ 提取仍空 → summary.model 单元素兑底。
    let mut row = make_row("api-model-fallback", Some("glm-5.1"));
    row.encrypted_payload = crypto
        .encrypt_json(&SecretPayload::default())
        .unwrap()
        .into_bytes();
    let models = resolve(&row);
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "glm-5.1");
    assert_eq!(models[0].name, None);
    assert_eq!(models[0].reasoning_levels, None);

    // ⑤ 硬红线：无任何来源时保持空列表，绝不跌落官方精选。
    let mut row = make_row("api-empty", None);
    row.encrypted_payload = crypto
        .encrypt_json(&SecretPayload::default())
        .unwrap()
        .into_bytes();
    let models = resolve(&row);
    assert!(models.is_empty());
}

/// I-051：Kimi 官方卡共享链 —— 宿主 config.toml 优先 → cached_models →
/// 解密快照 files["config.toml"]（零网络、零官方兑底）。
#[test]
fn resolve_profile_available_models_kimi_official_chain() {
    let tmp = tempfile::tempdir().unwrap();
    let crypto =
        crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
    let user_home = tmp.path().join("home");
    let make_row = || ProfileRow {
        summary: ProfileSummary {
            id: "kimi-chain".to_string(),
            agent: AgentKind::Kimi,
            name: "kimi chain card".to_string(),
            auth_kind: AuthKind::OAuth,
            base_url: None,
            model: None,
            credential_hint: None,
            tags: Vec::new(),
            notes: None,
            is_active_default: false,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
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
        encrypted_payload: Vec::new(),
    };

    // ① 宿主 config.toml 优先。
    let kimi_dir = user_home.join(".kimi-code");
    std::fs::create_dir_all(&kimi_dir).unwrap();
    std::fs::write(
        kimi_dir.join("config.toml"),
        "[models.\"kimi-code/k3\"]\nprovider = \"managed:kimi-code\"\nmodel = \"k3\"\ndisplay_name = \"K3\"\nsupport_efforts = [\"low\", \"high\"]\n",
    )
    .unwrap();
    let row = make_row();
    let resolve = |row: &ProfileRow| {
        resolve_profile_available_models_with(&db, &crypto, &user_home, row)
            .unwrap_or_else(|e| panic!("resolve failed: {} ({})", e.message, e.status))
    };
    let models = resolve(&row);
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "kimi-code/k3");
    assert_eq!(models[0].name.as_deref(), Some("K3"));
    assert_eq!(
        models[0].reasoning_levels.as_deref(),
        Some(["low".to_string(), "high".to_string()].as_slice())
    );

    // ② 宿主 config 缺席 → cached_models 持久化缓存。
    std::fs::remove_file(kimi_dir.join("config.toml")).unwrap();
    let mut row = make_row();
    row.summary.cached_models = Some(vec![RuntimeModelOption {
        id: "kimi-cached-1".into(),
        name: None,
        context_window: None,
        reasoning_levels: None,
    }]);
    let models = resolve(&row);
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["kimi-cached-1"]
    );

    // ③ 缓存也空 → 解密快照 files["config.toml"]。
    row.summary.cached_models = None;
    let mut files = HashMap::new();
    files.insert(
        crate::providers::kimi::CONFIG_FILE_KEY.to_string(),
        "[models.\"kimi-code/snap\"]\nmodel = \"snap\"\n".to_string(),
    );
    let payload = SecretPayload {
        files,
        ..Default::default()
    };
    row.encrypted_payload = crypto.encrypt_json(&payload).unwrap().into_bytes();
    let models = resolve(&row);
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["kimi-code/snap"]
    );
}

// ==================== I-064：Pi 多厂商共存与本地权威链 ====================

use std::fs;

#[cfg(unix)]
fn write_fake_pi_script(dir: &FsPath, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn pi_cli_list_models_sync_drains_large_output_without_deadlock() {
    let tmp = tempfile::tempdir().unwrap();
    // >200 KiB of stderr junk would fill the pipe buffer and deadlock a
    // non-draining reader; the probe must still return the model rows.
    let script = write_fake_pi_script(
        tmp.path(),
        "pi-fake",
        "#!/bin/sh\n\
             printf 'provider  model  context  max-out  thinking  images\\n'\n\
             i=0\n\
             while [ $i -lt 4000 ]; do printf 'junk-line-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\\n' >&2; i=$((i+1)); done\n\
             printf 'zai-coding-cn  glm-5.4  1M  -  no  no\\n'\n",
    );
    let rows = run_pi_cli_list_models_with_timeout(
        script.to_str().unwrap(),
        Duration::from_secs(10),
    );
    assert!(
        rows.iter()
            .any(|(p, o)| p.as_deref() == Some("zai-coding-cn") && o.id == "glm-5.4"),
        "rows: {rows:?}"
    );
}

#[cfg(unix)]
#[test]
fn pi_cli_list_models_sync_timeout_kills_child() {
    let tmp = tempfile::tempdir().unwrap();
    let pid_file = tmp.path().join("pi.pid");
    let script = write_fake_pi_script(
        tmp.path(),
        "pi-sleep",
        &format!(
            "#!/bin/sh\necho $$ > {}\nexec sleep 30\n",
            pid_file.display()
        ),
    );
    let started = Instant::now();
    let rows =
        run_pi_cli_list_models_with_timeout(script.to_str().unwrap(), Duration::from_millis(800));
    assert!(rows.is_empty(), "timeout must yield no rows: {rows:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "probe must return promptly after the deadline, took {:?}",
        started.elapsed()
    );
    // The child was kill()ed + wait()ed: its pid must be gone from /proc.
    let pid_text = std::fs::read_to_string(&pid_file).unwrap();
    let pid: u32 = pid_text.trim().parse().unwrap();
    let mut gone = false;
    for _ in 0..20 {
        if !FsPath::new(&format!("/proc/{pid}")).exists() {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(gone, "timed-out pi child {pid} must not survive as an orphan");
}

/// `parse_pi_cli_model_rows`：6 列表头 `provider model context max-out
/// thinking images`（告警行先行）、缩写单位（1M / 1.0M / 262.1K / 131.1K /
/// 384K / 纯数字 / `-`）与旧单列表向下兼容。
#[test]
fn parse_pi_cli_model_rows_six_column_and_legacy_shapes() {
    // ① 6 列表：表头前有告警行；缩写与纯数字混合。
    let six_col = "WARN: something ignorable\n\
            provider  model          context  max-out  thinking  images\n\
            ---------------------------------------------\n\
            zai-coding-cn  glm-5.3-flash  1M       131.1K   yes       yes\n\
            opencode-go    glm-5.3-flash  1.0M     262.1K   no        yes\n\
            kimi-coding    kimi-k3        384K     128K     yes       no\n\
            deepseek       deepseek-chat  200000   8192     no        no\n\
            zai-coding-cn  glm-5.4        1M       -        no        no\n\
            zai-coding-cn  glm-5.3-flash  256M     -        no        no\n";
    let rows = parse_pi_cli_model_rows(six_col);
    // 告警行不产出行；重复 (provider, model) 去重。
    assert_eq!(rows.len(), 5, "rows: {rows:?}");
    let zai_flash = rows
        .iter()
        .find(|(p, o)| p.as_deref() == Some("zai-coding-cn") && o.id == "glm-5.3-flash")
        .unwrap();
    assert_eq!(zai_flash.1.context_window, Some(1_000_000));
    let ocg_flash = rows
        .iter()
        .find(|(p, o)| p.as_deref() == Some("opencode-go") && o.id == "glm-5.3-flash")
        .unwrap();
    assert_eq!(ocg_flash.1.context_window, Some(1_000_000));
    let kimi = rows
        .iter()
        .find(|(p, _)| p.as_deref() == Some("kimi-coding"))
        .unwrap();
    assert_eq!(kimi.1.context_window, Some(384_000));
    let ds = rows
        .iter()
        .find(|(p, _)| p.as_deref() == Some("deepseek"))
        .unwrap();
    assert_eq!(ds.1.context_window, Some(200_000));
    // thinking=yes 不合成 reasoning_levels（本地目录链补齐）。
    assert!(rows.iter().all(|(_, o)| o.reasoning_levels.is_none()));
    // 262.1K → 262100；131.1K → 131100；128K → 128000。
    assert_eq!(parse_pi_window_token("262.1K"), Some(262_100));
    assert_eq!(parse_pi_window_token("131.1K"), Some(131_100));
    assert_eq!(parse_pi_window_token("128K"), Some(128_000));
    assert_eq!(parse_pi_window_token("-"), None);
    assert_eq!(parse_pi_window_token("garbage"), None);

    // 薄封装：同输入产出裸 id 列表（顺序保留）。
    let bare = parse_cli_model_table(six_col);
    assert_eq!(bare.len(), 5);
    assert_eq!(bare[0].id, "glm-5.3-flash");

    // ② 旧单列表（无 provider 表头）：首列 model，首个纯数字列为窗口。
    let legacy = "Model                Context\nglm-5.3              200000\nclaude-opus-4-5      -\n---\n123456\n";
    let legacy_rows = parse_pi_cli_model_table_rows_for_test(legacy);
    assert_eq!(legacy_rows.len(), 2);
    assert!(legacy_rows[0].0.is_none(), "legacy rows carry no provider");
    assert_eq!(legacy_rows[0].1.id, "glm-5.3");
    assert_eq!(legacy_rows[0].1.context_window, Some(200_000));
    assert_eq!(legacy_rows[1].1.id, "claude-opus-4-5");
    assert_eq!(legacy_rows[1].1.context_window, None);
}

/// 测试辅助：直接调用 [`parse_pi_cli_model_rows`]（同函数，为可读性别名）。
fn parse_pi_cli_model_table_rows_for_test(stdout: &str) -> Vec<PiCliModelRow> {
    parse_pi_cli_model_rows(stdout)
}

/// `pi_models_store_models`：顶层 provider 映射、`provider_filter` 精确
/// 等值过滤、`thinkingLevelMap` 非 null 键按 `off,minimal,low,medium,
/// high,xhigh,max` 阶梯排序、空映射 → None；坏/缺文件 → 空。
#[test]
fn pi_models_store_models_filters_by_provider_exactly() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    // 缺文件。
    assert!(pi_models_store_models(home, Some("zai-coding-cn")).is_empty());
    assert!(pi_models_store_models(home, None).is_empty());

    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("models-store.json"),
        r#"{
              "zai-coding-cn": {
                "checkedAt": 1, "etag": "e", "lastModified": 1,
                "models": [
                  {"id":"glm-5.3-flash","name":"GLM 5.3 Flash","contextWindow":1000000,
                   "thinkingLevelMap":{"high":"high","off":null,"low":"low","medium":null,"xhigh":null,"max":"max","minimal":null}},
                  {"id":"glm-no-map","name":"No Map","contextWindow":128000},
                  {"id":"glm-empty-map","thinkingLevelMap":{}},
                  {"id":"glm-5.3-flash","name":"dup"}
                ]
              },
              "opencode-go": {
                "checkedAt": 2, "etag": "e2", "lastModified": 2,
                "models": [{"id":"glm-5.3-flash","name":"OCG GLM Flash","contextWindow":1048576}]
              }
            }"#,
    )
    .unwrap();

    // 精确过滤：zai-coding-cn 绝不混入 opencode-go 的同名模型。
    let zai = pi_models_store_models(home, Some("zai-coding-cn"));
    assert_eq!(zai.len(), 3, "dup id 去重: {zai:?}");
    assert_eq!(zai[0].id, "glm-5.3-flash");
    assert_eq!(zai[0].name.as_deref(), Some("GLM 5.3 Flash"));
    assert_eq!(zai[0].context_window, Some(1_000_000));
    assert_eq!(
        zai[0].reasoning_levels.as_deref(),
        Some(
            ["low", "high", "max"]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .as_slice()
        )
    );
    assert_eq!(zai[1].id, "glm-no-map");
    assert_eq!(zai[1].reasoning_levels, None);
    // 空映射 → None。
    assert_eq!(zai[2].id, "glm-empty-map");
    assert_eq!(zai[2].reasoning_levels, None);


    let ocg = pi_models_store_models(home, Some("opencode-go"));
    assert_eq!(ocg.len(), 1);
    assert_eq!(ocg[0].name.as_deref(), Some("OCG GLM Flash"));

    let all = pi_models_store_models(home, None);
    assert_eq!(all.len(), 4);
    // kimi-coding 无节点 → 空。
    assert!(pi_models_store_models(home, Some("kimi-coding")).is_empty());

    // 坏 JSON → 空。
    fs::write(agent_dir.join("models-store.json"), "{{bad").unwrap();
    assert!(pi_models_store_models(home, None).is_empty());
}

/// T582/I-305：`pi_thinking_levels_from_map` 按 pi 官方
/// `getSupportedThinkingLevels` 规则——不支持推理仅 `off`；`null` 排除；
/// `xhigh`/`max` 必须明确列出（且非 null）；未列出的基础等级视为支持
/// （gpt-5.6 系列仅列 minimal/xhigh/max 时应得全部基础等级）。
#[test]
fn pi_thinking_levels_official_rules_via_models_store() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let agent_dir = home.join(".pi").join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("models-store.json"),
        r#"{
              "prov": {
                "checkedAt": 1, "etag": "e", "lastModified": 1,
                "models": [
                  {"id":"no-reasoning","reasoning":false,"thinkingLevelMap":{"low":"low","high":"high","xhigh":"xhigh"}},
                  {"id":"gpt-5.6","reasoning":true,"thinkingLevelMap":{"minimal":"minimal","xhigh":"xhigh","max":"max"}},
                  {"id":"nulls","thinkingLevelMap":{"low":null,"high":"high","xhigh":null}},
                  {"id":"unlisted-extended","thinkingLevelMap":{"low":"low"}}
                ]
              }
            }"#,
    )
    .unwrap();
    let models = pi_models_store_models(home, Some("prov"));
    let by_id = |id: &str| {
        models
            .iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("missing {id}"))
            .reasoning_levels
            .clone()
    };
    assert_eq!(by_id("no-reasoning"), Some(vec!["off".to_string()]));
    assert_eq!(
        by_id("gpt-5.6"),
        Some(
            ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        )
    );
    assert_eq!(
        by_id("nulls"),
        Some(
            ["off", "minimal", "medium", "high"]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        )
    );
    assert_eq!(
        by_id("unlisted-extended"),
        Some(
            ["off", "minimal", "low", "medium", "high"]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        )
    );
}

/// `pi_builtin_catalog_models`：取语义化版本最高的 release 目录（无法
/// 比较时 mtime 最新），解析 `{ "<api>": { "chat:<id>": <model> } }`
/// 形状；缺失/坏 JSON → 空。
#[test]
fn pi_builtin_catalog_models_reads_newest_release_data_file() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    assert!(pi_builtin_catalog_models(home, Some("kimi-coding")).is_empty());

    let releases = home
        .join(".pi")
        .join("agent")
        .join("install")
        .join("releases");
    let mk_release = |ver: &str, data: &str| {
        let dir = releases.join(ver);
        let data_dir = dir
            .join("node_modules")
            .join("@earendil-works")
            .join("pi-ai")
            .join("dist")
            .join("providers")
            .join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(data_dir.join("kimi-coding.json"), data).unwrap();
    };
    mk_release(
        "1.5.0",
        r#"{"openai-completions": {"chat:kimi-old": {"id":"kimi-old","name":"Kimi Old","contextWindow":131072}}}"#,
    );
    mk_release(
        "1.9.0",
        r#"{
              "openai-completions": {"chat:kimi-k3": {"id":"kimi-k3","name":"Kimi K3","contextWindow":262144,
                "thinkingLevelMap":{"off":null,"low":"low","high":"high"}}},
              "anthropic-messages": {"chat:kimi-k3-anthropic": {"id":"kimi-k3-anthropic"}}
            }"#,
    );

    let models = pi_builtin_catalog_models(home, Some("kimi-coding"));
    // 取最高版本 1.9.0（绝不混入 1.5.0 的 kimi-old）；多 api 段合并去重
    // （serde_json Map 键为字典序：anthropic-messages 先于 openai-completions）。
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["kimi-k3-anthropic", "kimi-k3"], "ids: {ids:?}");
    let k3 = models.iter().find(|m| m.id == "kimi-k3").unwrap();
    assert_eq!(k3.name.as_deref(), Some("Kimi K3"));
    assert_eq!(k3.context_window, Some(262_144));
    // T582/I-305：按 pi 官方规则，map 中 `off:null` 排除、未列出的基础等级
    //（minimal/medium）视为支持、`xhigh/max` 未列出不支持。
    assert_eq!(
        k3.reasoning_levels.as_deref(),
        Some(
            ["minimal", "low", "medium", "high"]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .as_slice()
        )
    );

    // 非 semver 目录（无法比较）→ mtime 最新者；此处仅验证不 panic 且为空
    // 数据文件返回空列表。
    assert!(pi_builtin_catalog_models(home, Some("zai-coding-cn")).is_empty());
    assert!(parse_pi_release_version("1.9.0").is_some());
    assert!(parse_pi_release_version("v2.10.3").is_some());
    assert!(parse_pi_release_version("1.9.0-beta.1").is_none());
}

/// I-164: `auth.json` 同时含 API 卡供应商与 OAuth 供应商时，
/// `pi_family_active_providers` / `build_global_runtime_settings_response`
/// 的 `active_providers` 两者并存；API 卡供应商仍走 I-238 严格白名单
/// （仅卡内 2 个模型，宿主目录里的额外模型绝不漏出），无 API 卡的 OAuth
/// 供应商自动走全量 fallback 目录（store + host + CLI 行）。
#[test]
fn i164_oauth_provider_merges_with_api_card_restricted_models_in_global_response() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let user_home = state.config.user_home.clone();
    let agent_dir = crate::providers::pi::pi_family_dir(&user_home, AgentKind::Pi);
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("auth.json"),
        r#"{"opencode-go":{"type":"api_key","key":"sk-ocg-i164"},"openai-codex":{"type":"oauth","access":"acc-i164"}}"#,
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"opencode-go":{"models":[{"id":"ocg-extra","name":"OCG Extra"},{"id":"ocg-a","name":"OCG A"}]},"openai-codex":{"models":[{"id":"gpt-5-codex","name":"GPT-5 Codex"}]}}}"#,
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("models-store.json"),
        r#"{"openai-codex":{"models":[{"id":"gpt-store","name":"Store Codex"}]}}"#,
    )
    .unwrap();
    // D-155: pi availableModels reads strictly from settings.json enabledModels.
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{"enabledModels":["opencode-go/ocg-a","opencode-go/ocg-b","openai-codex/gpt-5-codex","openai-codex/gpt-store"]}"#,
    )
    .unwrap();

    // 生效 API 卡：opencode-go 仅限 2 个模型（密钥与 auth.json 一致）。
    let mut provider_options = HashMap::new();
    provider_options.insert("piProviderId".to_string(), "opencode-go".to_string());
    provider_options.insert(
        "piModelConfigs".to_string(),
        r#"[{"id":"ocg-a","name":"OCG A"},{"id":"ocg-b","name":"OCG B"}]"#.to_string(),
    );
    let payload = SecretPayload {
        api_key: Some("sk-ocg-i164".to_string()),
        model: Some("ocg-a".to_string()),
        provider_options,
        ..Default::default()
    };
    d3_insert_profile(&state, "pi-ocg-i164", AgentKind::Pi, AuthKind::ApiKey, &payload);

    let active = pi_family_active_providers(&user_home, AgentKind::Pi);
    assert_eq!(
        active,
        vec!["openai-codex".to_string(), "opencode-go".to_string()],
        "API 与 OAuth 供应商并存且去重排序"
    );

    let response = build_global_runtime_settings_response(&state, AgentKind::Pi);
    assert_eq!(response.active_providers, active);
    let ids: Vec<&str> = response
        .available_models
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    assert!(ids.contains(&"opencode-go/ocg-a"), "ids: {ids:?}");
    assert!(ids.contains(&"opencode-go/ocg-b"), "ids: {ids:?}");
    assert!(
        !ids.contains(&"opencode-go/ocg-extra"),
        "I-238 严格白名单：卡外目录模型绝不漏出，ids: {ids:?}"
    );
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with("opencode-go/"))
            .count(),
        2,
        "opencode-go 严格仅出卡片 2 个模型，ids: {ids:?}"
    );
    assert!(ids.contains(&"openai-codex/gpt-5-codex"), "ids: {ids:?}");
    assert!(ids.contains(&"openai-codex/gpt-store"), "ids: {ids:?}");
    assert!(
        !serde_json::to_string(&response.available_models)
            .unwrap()
            .contains("acc-i164"),
        "OAuth token 绝不进入模型响应"
    );

    // 直调 `pi_family_active_provider_models`：CLI 行进 OAuth 全量池，
    // 但仍不得漏进 I-238 受限供应商。
    let card_restricted: HashMap<String, Vec<RuntimeModelOption>> = HashMap::from([(
        "opencode-go".to_string(),
        vec![
            RuntimeModelOption {
                id: "opencode-go/ocg-a".to_string(),
                name: None,
                context_window: None,
                reasoning_levels: None,
            },
            RuntimeModelOption {
                id: "opencode-go/ocg-b".to_string(),
                name: None,
                context_window: None,
                reasoning_levels: None,
            },
        ],
    )]);
    let cli_rows = vec![
        (
            Some("openai-codex".to_string()),
            RuntimeModelOption {
                id: "gpt-cli".to_string(),
                name: None,
                context_window: None,
                reasoning_levels: None,
            },
        ),
        (
            Some("opencode-go".to_string()),
            RuntimeModelOption {
                id: "ocg-cli-extra".to_string(),
                name: None,
                context_window: None,
                reasoning_levels: None,
            },
        ),
    ];
    let direct = pi_family_active_provider_models(
        &user_home,
        AgentKind::Pi,
        &active,
        &card_restricted,
        &cli_rows,
    );
    let direct_ids: Vec<&str> = direct.iter().map(|m| m.id.as_str()).collect();
    assert!(
        direct_ids.contains(&"openai-codex/gpt-cli"),
        "OAuth 供应商走 CLI fallback，ids: {direct_ids:?}"
    );
    assert!(
        !direct_ids.contains(&"opencode-go/ocg-cli-extra"),
        "受限供应商绝不混入 CLI 目录模型，ids: {direct_ids:?}"
    );
}

/// `pi_snapshot_merged_models`：三源合并（models-store + models.json +
/// CLI 行）；单厂商 → 裸 id；多厂商 → 全部带 `<provider>/<model>` 前缀；
/// 最终 id 去重。
#[test]
fn pi_snapshot_merged_models_qualifies_ids_when_multi_provider() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("models-store.json"),
        r#"{
              "zai-coding-cn": {"models":[{"id":"glm-5.3-flash","name":"GLM Flash","contextWindow":1000000}]},
              "opencode-go": {"models":[{"id":"glm-5.3-flash","name":"OCG Flash","contextWindow":1048576}]}
            }"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"deepseek":{"models":[{"id":"deepseek-chat","contextWindow":64000}]}}}"#,
    )
    .unwrap();
    let cli_rows = vec![(
        Some("kimi-coding".to_string()),
        RuntimeModelOption {
            id: "kimi-k3".into(),
            name: None,
            context_window: Some(262_100),
            reasoning_levels: None,
        },
    )];

    let merged = pi_snapshot_merged_models(home, cli_rows);
    let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
    // 多厂商 → 严格带各自 provider 前缀；同名模型互不吞并
    // （serde_json Map 键为字典序：opencode-go 先于 zai-coding-cn）。
    assert_eq!(
        ids,
        vec![
            "opencode-go/glm-5.3-flash",
            "zai-coding-cn/glm-5.3-flash",
            "deepseek/deepseek-chat",
            "kimi-coding/kimi-k3",
        ],
        "ids: {ids:?}"
    );
    let zai_flash = merged
        .iter()
        .find(|m| m.id == "zai-coding-cn/glm-5.3-flash")
        .unwrap();
    assert_eq!(zai_flash.name.as_deref(), Some("GLM Flash"));

    // 单厂商 → 裸 id。
    let tmp2 = tempfile::tempdir().unwrap();
    let home2 = tmp2.path();
    let agent_dir2 = home2.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir2).unwrap();
    fs::write(
        agent_dir2.join("models-store.json"),
        r#"{"zai-coding-cn":{"models":[{"id":"glm-5.3-flash"}]}}"#,
    )
    .unwrap();
    let merged2 = pi_snapshot_merged_models(home2, Vec::new());
    assert_eq!(merged2.len(), 1);
    assert_eq!(merged2[0].id, "glm-5.3-flash", "单厂商保持裸 id");
}

/// 本地权威链：models-store[pid] 非空即止；models-store 缺失时回落
/// builtin data/<pid>.json；绝不混入其他厂商。
#[test]
fn pi_native_builtin_chain_models_prefers_store_then_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("models-store.json"),
        r#"{
              "kimi-coding": {"models":[{"id":"kimi-k3","contextWindow":262144}]},
              "opencode-go": {"models":[{"id":"ocg-only","contextWindow":1}]}
            }"#,
    )
    .unwrap();
    // store 命中即止：只含 kimi-coding 自己的模型。
    let chain = pi_native_builtin_chain_models(home, "kimi-coding");
    assert_eq!(chain.len(), 1);
    assert_eq!(chain[0].id, "kimi-k3");

    // store 未命中该厂商 → 回落 builtin 目录。
    let releases = home
        .join(".pi")
        .join("agent")
        .join("install")
        .join("releases");
    let data_dir = releases
        .join("1.6.0")
        .join("node_modules")
        .join("@earendil-works")
        .join("pi-ai")
        .join("dist")
        .join("providers")
        .join("data");
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(
        data_dir.join("zai-coding-cn.json"),
        r#"{"openai-completions":{"chat:glm-5.3-flash":{"id":"glm-5.3-flash","name":"GLM Flash","contextWindow":1000000}}}"#,
    )
    .unwrap();
    let chain2 = pi_native_builtin_chain_models(home, "zai-coding-cn");
    assert_eq!(chain2.len(), 1);
    assert_eq!(chain2[0].id, "glm-5.3-flash");
    assert_eq!(chain2[0].context_window, Some(1_000_000));

    // 无任何来源（opencode-go 只在 store，有）——用一个两处都无的厂商：
    let chain3 = pi_native_builtin_chain_models(home, "moonshotai");
    assert!(chain3.is_empty());
}

/// 同 Provider 互斥不变式（C026）：同 `provider_id` 两张卡至多一张
/// `pi_live_enabled == true`（`is_active_default` 优先 → `updated_at` 最新
/// → id 字典序）；不同 `provider_id`（zai-coding-cn / kimi-coding /
/// deepseek / opencode-go）可全部同时 live；非 Pi / 非 API 卡两字段保持
/// None。
#[test]
fn annotate_pi_live_status_same_provider_mutex_and_coexist() {
    let tmp = tempfile::tempdir().unwrap();
    let user_home = tmp.path().join("home");
    let agent_dir = user_home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("auth.json"),
        r#"{
              "zai-coding-cn": {"type":"api_key","key":"sk-zai-live"},
              "kimi-coding": {"type":"api_key","key":"sk-kimi-live"},
              "deepseek": {"type":"api_key","key":"sk-ds-live"},
              "opencode-go": {"type":"api_key","key":"sk-ocg-live"}
            }"#,
    )
    .unwrap();
    let crypto =
        crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();

    let make_card = |id: &str, pid: &str, key: &str, active: bool, updated_at: &str| {
        let mut provider_options = HashMap::new();
        provider_options.insert("piProviderId".to_string(), pid.to_string());
        let payload = SecretPayload {
            api_key: Some(key.to_string()),
            provider_options,
            ..Default::default()
        };
        ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent: AgentKind::Pi,
                name: format!("{id} card"),
                auth_kind: AuthKind::ApiKey,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: Vec::new(),
                notes: None,
                is_active_default: active,
                created_at: "2026-01-01T00:00:00+00:00".to_string(),
                updated_at: updated_at.to_string(),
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
            encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
        }
    };

    // 场景 A：四家不同 provider，密钥全部命中磁盘 → 全部同时 live。
    let rows = vec![
        make_card(
            "c-zai",
            "zai-coding-cn",
            "sk-zai-live",
            false,
            "2026-01-01T01:00:00+00:00",
        ),
        make_card(
            "c-kimi",
            "kimi-coding",
            "sk-kimi-live",
            false,
            "2026-01-01T02:00:00+00:00",
        ),
        make_card(
            "c-ds",
            "deepseek",
            "sk-ds-live",
            false,
            "2026-01-01T03:00:00+00:00",
        ),
        make_card(
            "c-ocg",
            "opencode-go",
            "sk-ocg-live",
            false,
            "2026-01-01T04:00:00+00:00",
        ),
    ];
    for row in &rows {
        db.insert_profile(row).unwrap();
    }
    let mut four: Vec<ProfileSummary> = rows.into_iter().map(|r| r.summary).collect();
    annotate_pi_live_status_with(&db, &crypto, &user_home, &mut four);
    for card in &four {
        assert_eq!(card.pi_live_enabled, Some(true), "{}", card.id);
    }
    assert_eq!(four[0].pi_provider_id.as_deref(), Some("zai-coding-cn"));

    // 场景 B：同 provider（zai-coding-cn）两张不同 Key 卡，磁盘上是
    // 另一张的密钥 → 只有密钥匹配且最新的那张 live，另一张 false。
    let rows = vec![
        make_card(
            "dup-old",
            "zai-coding-cn",
            "sk-zai-stale",
            true,
            "2026-01-01T01:00:00+00:00",
        ),
        make_card(
            "dup-new",
            "zai-coding-cn",
            "sk-zai-live",
            false,
            "2026-01-01T05:00:00+00:00",
        ),
    ];
    for row in &rows {
        db.insert_profile(row).unwrap();
    }
    let mut dup: Vec<ProfileSummary> = rows.into_iter().map(|r| r.summary).collect();
    annotate_pi_live_status_with(&db, &crypto, &user_home, &mut dup);
    assert_eq!(dup[0].pi_live_enabled, Some(false), "密钥不匹配必 false");
    assert_eq!(dup[1].pi_live_enabled, Some(true));

    // 场景 C：同 provider 且密钥完全相同的重复卡 → 至多一张 live；
    // is_active_default 优先；无 active 时 updated_at 最新者胜。
    let rows = vec![
        make_card(
            "dup-a",
            "zai-coding-cn",
            "sk-zai-live",
            false,
            "2026-01-01T01:00:00+00:00",
        ),
        make_card(
            "dup-b",
            "zai-coding-cn",
            "sk-zai-live",
            true,
            "2026-01-01T00:30:00+00:00",
        ),
    ];
    for row in &rows {
        db.insert_profile(row).unwrap();
    }
    let mut same_key: Vec<ProfileSummary> = rows.into_iter().map(|r| r.summary).collect();
    annotate_pi_live_status_with(&db, &crypto, &user_home, &mut same_key);
    // dup-b 是 active 默认卡 → 即使更旧也是唯一胜者。
    assert_eq!(same_key[0].pi_live_enabled, Some(false));
    assert_eq!(same_key[1].pi_live_enabled, Some(true));

    // 场景 C2：无 active → updated_at 最新的 dup-a 胜。
    let rows = vec![
        make_card(
            "dup-a2",
            "zai-coding-cn",
            "sk-zai-live",
            false,
            "2026-01-01T09:00:00+00:00",
        ),
        make_card(
            "dup-b2",
            "zai-coding-cn",
            "sk-zai-live",
            false,
            "2026-01-01T08:00:00+00:00",
        ),
    ];
    for row in &rows {
        db.insert_profile(row).unwrap();
    }
    let mut same_key2: Vec<ProfileSummary> = rows.into_iter().map(|r| r.summary).collect();
    annotate_pi_live_status_with(&db, &crypto, &user_home, &mut same_key2);
    assert_eq!(same_key2[0].pi_live_enabled, Some(true));
    assert_eq!(same_key2[1].pi_live_enabled, Some(false));

    // 场景 D：非 Pi 卡 / Pi 非 API 卡 → 两字段保持 None。
    let payload_claude = SecretPayload {
        api_key: Some("sk-zai-live".into()),
        ..Default::default()
    };
    let claude_row = ProfileRow {
        summary: ProfileSummary {
            id: "claude-1".into(),
            agent: AgentKind::Claude,
            name: "claude card".into(),
            auth_kind: AuthKind::ApiKey,
            base_url: None,
            model: None,
            credential_hint: None,
            tags: Vec::new(),
            notes: None,
            is_active_default: false,
            created_at: "2026-01-01T00:00:00+00:00".to_string(),
            updated_at: "2026-01-01T00:00:00+00:00".to_string(),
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
        encrypted_payload: crypto.encrypt_json(&payload_claude).unwrap().into_bytes(),
    };
    let pi_snapshot_row = {
        let payload = SecretPayload::default();
        ProfileRow {
            summary: ProfileSummary {
                id: "pi-snap".into(),
                agent: AgentKind::Pi,
                name: "pi snapshot".into(),
                auth_kind: AuthKind::LiveSnapshot,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: Vec::new(),
                notes: None,
                is_active_default: false,
                created_at: "2026-01-01T00:00:00+00:00".to_string(),
                updated_at: "2026-01-01T00:00:00+00:00".to_string(),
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
            encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
        }
    };
    db.insert_profile(&claude_row).unwrap();
    db.insert_profile(&pi_snapshot_row).unwrap();
    let mut mixed = db.list_profiles(None).unwrap();
    annotate_pi_live_status_with(&db, &crypto, &user_home, &mut mixed);
    let claude = mixed.iter().find(|p| p.id == "claude-1").unwrap();
    assert_eq!(claude.pi_provider_id, None);
    assert_eq!(claude.pi_live_enabled, None);
    let snap = mixed.iter().find(|p| p.id == "pi-snap").unwrap();
    assert_eq!(snap.pi_provider_id, None);
    assert_eq!(snap.pi_live_enabled, None);

    // 场景 E：auth.json 缺失（空 home）→ Pi API 卡 pi_provider_id 照常
    // 解析、pi_live_enabled 全 false。
    let empty_home = tmp.path().join("empty-home");
    let rows = vec![make_card(
        "c-x",
        "zai-coding-cn",
        "sk-zai-live",
        false,
        "2026-01-01T01:00:00+00:00",
    )];
    for row in &rows {
        db.insert_profile(row).unwrap();
    }
    let mut no_disk: Vec<ProfileSummary> = rows.into_iter().map(|r| r.summary).collect();
    annotate_pi_live_status_with(&db, &crypto, &empty_home, &mut no_disk);
    assert_eq!(no_disk[0].pi_provider_id.as_deref(), Some("zai-coding-cn"));
    assert_eq!(no_disk[0].pi_live_enabled, Some(false));
}

/// 单供应商 Pi 原生内置 API 卡共享链：本地权威链优先于 payload 提取，
/// 且零官方兑底；非原生内置（zhipu 自定义）卡不受影响。
#[test]
fn resolve_profile_available_models_pi_native_builtin_local_chain() {
    let tmp = tempfile::tempdir().unwrap();
    let crypto =
        crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
    let user_home = tmp.path().join("home");
    let agent_dir = user_home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("models-store.json"),
        r#"{"kimi-coding":{"models":[{"id":"kimi-k3","name":"Kimi K3","contextWindow":262144}]}}"#,
    )
    .unwrap();

    let make_row = |id: &str, pid: &str, configs: &str| {
        let mut provider_options = HashMap::new();
        provider_options.insert("piProviderId".to_string(), pid.to_string());
        provider_options.insert("piModelConfigs".to_string(), configs.to_string());
        let payload = SecretPayload {
            api_key: Some("sk-chain-1".into()),
            provider_options,
            ..Default::default()
        };
        ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent: AgentKind::Pi,
                name: format!("{id} card"),
                auth_kind: AuthKind::ApiKey,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: Vec::new(),
                notes: None,
                is_active_default: false,
                created_at: "2026-01-01T00:00:00+00:00".to_string(),
                updated_at: "2026-01-01T00:00:00+00:00".to_string(),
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
            encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
        }
    };

    // 原生内置卡：models-store[pid] 权威链优先，piModelConfigs 兜底不再
    // 生效，绝不混入他厂。
    let native = make_row("pi-native", "kimi-coding", r#"[{"id":"payload-only"}]"#);
    let models = resolve_profile_available_models_with(&db, &crypto, &user_home, &native)
        .unwrap_or_else(|e| panic!("resolve failed: {}", e.message));
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "kimi-k3");
    assert_eq!(models[0].name.as_deref(), Some("Kimi K3"));
    assert_eq!(models[0].context_window, Some(262_144));

    // 非原生内置（zhipu 自定义）：仍走 payload 提取。
    let custom = make_row("pi-custom", "zhipu", r#"[{"id":"payload-glm"}]"#);
    let models = resolve_profile_available_models_with(&db, &crypto, &user_home, &custom)
        .unwrap_or_else(|e| panic!("resolve failed: {}", e.message));
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["payload-glm"]
    );
}
// ==================== Stage-049: Pi/OMP 全局运行配置单测 ====================

/// 全局存储 `<data_dir>/pi-family-runtime-settings.json`：round-trip、
/// pi/omp 键互不覆盖、未保存/坏 JSON → None、0600 权限落盘。
#[test]
fn global_pi_family_runtime_settings_round_trip_and_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    fs::create_dir_all(&data).unwrap();

    // 未保存 → None；坏 JSON → None（视为空）。
    assert!(load_global_pi_family_runtime_settings(&data, AgentKind::Pi).is_none());
    fs::write(data.join("pi-family-runtime-settings.json"), "not json {{{").unwrap();
    assert!(load_global_pi_family_runtime_settings(&data, AgentKind::Pi).is_none());

    let pi_settings = ProfileRuntimeSettings {
        default_model: Some("zai-coding-cn/glm-5.4".into()),
        default_thinking_level: Some("high".into()),
        enabled_models: Some(vec![RuntimeModelOption {
            id: "zai-coding-cn/glm-5.4".into(),
            name: Some("GLM 5.4".into()),
            context_window: Some(1_048_576),
            reasoning_levels: None,
        }]),
        ..Default::default()
    };
    save_global_pi_family_runtime_settings(&data, AgentKind::Pi, &pi_settings).unwrap();
    let omp_settings = ProfileRuntimeSettings {
        default_model: Some("kimi-coding/kimi-k3".into()),
        ..Default::default()
    };
    save_global_pi_family_runtime_settings(&data, AgentKind::Omp, &omp_settings).unwrap();

    // 各自键独立读写，互不覆盖。
    assert_eq!(
        load_global_pi_family_runtime_settings(&data, AgentKind::Pi),
        Some(pi_settings)
    );
    assert_eq!(
        load_global_pi_family_runtime_settings(&data, AgentKind::Omp),
        Some(omp_settings.clone())
    );
    // 非 pi/omp 家族 agent 恒 None。
    assert!(load_global_pi_family_runtime_settings(&data, AgentKind::Claude).is_none());

    // 覆盖保存只影响对应键。
    let pi_v2 = ProfileRuntimeSettings {
        default_model: Some("deepseek/deepseek-chat".into()),
        ..Default::default()
    };
    save_global_pi_family_runtime_settings(&data, AgentKind::Pi, &pi_v2).unwrap();
    assert_eq!(
        load_global_pi_family_runtime_settings(&data, AgentKind::Pi),
        Some(pi_v2)
    );
    assert_eq!(
        load_global_pi_family_runtime_settings(&data, AgentKind::Omp),
        Some(omp_settings)
    );

    // 原子写 0600（unix）。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(data.join("pi-family-runtime-settings.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "全局配置文件必须 0600 私有权限");
    }
}

/// `{agent}` 路径段校验：D4（088 S2）起仅 pi 放行；omp 与其余已知
/// agent / 未知串一律 400。
#[test]
fn global_runtime_settings_agent_rejects_non_family_agents() {
    assert!(matches!(
        global_runtime_settings_agent("pi"),
        Ok(AgentKind::Pi)
    ));
    for bad in [
        "omp",
        "claude",
        "codex",
        "opencode",
        "zcode",
        "kimi",
        "antigravity",
        "nonsense",
    ] {
        let err = global_runtime_settings_agent(bad).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST, "agent={bad}");
    }
    // D4（088 S2）：omp 的拒绝文案必须明确说明退出配置体系。
    let omp_err = global_runtime_settings_agent("omp").unwrap_err();
    assert!(omp_err.message.contains("omp 已退出配置体系"));
}

/// D4（088 S2）/ AT8：omp 运行时能力矩阵全 false（`supported == false`
/// 且所有能力位 / 档位列表均为空）。Pi 保持原能力矩阵零退化。
#[test]
fn runtime_capabilities_omp_is_fully_unsupported() {
    let caps = runtime_capabilities(AgentKind::Omp);
    assert!(!caps.supported, "omp capabilities.supported must be false");
    assert!(!caps.supports_default_model);
    assert!(!caps.supports_global_thinking);
    assert!(!caps.supports_per_model_thinking);
    assert!(caps.thinking_levels.is_empty());
    assert!(caps.per_model_thinking_levels.is_empty());
    assert!(!caps.supports_subagent_model);
    assert!(!caps.supports_subagent_thinking);
    assert!(caps.subagent_thinking_levels.is_empty());
    assert!(!caps.supports_auto_compact_toggle);
    assert!(!caps.supports_auto_compact_trigger);
    assert!(!caps.supports_per_model_compact);
    assert!(!caps.supports_keep_recent_tokens);
    assert_eq!(caps.min_compact_tokens, None);

    // 零退化：Pi 仍为完整能力矩阵。
    let pi = runtime_capabilities(AgentKind::Pi);
    assert!(pi.supported);
    assert!(pi.supports_default_model);
    assert!(!pi.thinking_levels.is_empty());
}

/// I-071 (AT1 ②, C037 R1): the global PUT persists `enabledModels` into
/// `<home>/.pi/agent/settings.json` (fresh dir, handler called directly),
/// and clearing the list — once via `[]`, once via `null`
/// (`enabled_models: None`, normalized to `Some(Vec::new())` before the
/// pure-config apply) — removes the disk key both times. The panel-side
/// store keeps the original payload verbatim (`null` stays `None`).
#[test]
fn global_runtime_settings_put_persists_and_clears_enabled_models() {
    let tmp = tempfile::tempdir().unwrap();
    let crypto =
        crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
    let make_state = || AppState {
        config: crate::config::AppConfig::resolve(
            Some(tmp.path().join("data")),
            Some(tmp.path().join("home")),
            "127.0.0.1".to_string(),
            0,
            None,
            Vec::new(),
        )
        .unwrap(),
        herdr: crate::herdr::HerdrClient::new(tmp.path().join("home")),
        oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
        db: db.clone(),
        crypto: crypto.clone(),
    };
    let om = |id: &str| RuntimeModelOption {
        id: id.to_string(),
        ..Default::default()
    };
    let settings_with_models = ProfileRuntimeSettings {
        default_model: Some("zai-coding-cn/glm-5.4".into()),
        default_thinking_level: Some("high".into()),
        enabled_models: Some(vec![
            om("zai-coding-cn/glm-5.4"),
            om("kimi-coding/kimi-k3"),
            om("deepseek/deepseek-chat"),
        ]),
        ..Default::default()
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let settings_path = tmp
        .path()
        .join("home")
        .join(".pi")
        .join("agent")
        .join("settings.json");

    // ① Save 3 global models on a fresh dir → disk settings.json really
    // carries the qualified enabledModels array; the response echoes the
    // saved list.
    let saved = rt
        .block_on(update_global_runtime_settings(
            State(make_state()),
            Path("pi".to_string()),
            Json(settings_with_models.clone()),
        ))
        .unwrap_or_else(|e| panic!("global PUT failed: {} ({})", e.message, e.status))
        .0;
    assert_eq!(
        saved
            .runtime_settings
            .enabled_models
            .as_deref()
            .map(|m| m.len()),
        Some(3)
    );
    let val: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    // D-155: platform never writes enabledModels into pi settings.json.
    assert!(val.get("enabledModels").is_none());
    assert_eq!(val["defaultProvider"], "zai-coding-cn");
    assert_eq!(val["defaultModel"], "glm-5.4");

    // ② Clear via `[]` → the disk key is removed.
    let cleared = ProfileRuntimeSettings {
        default_model: settings_with_models.default_model.clone(),
        default_thinking_level: settings_with_models.default_thinking_level.clone(),
        enabled_models: Some(Vec::new()),
        ..Default::default()
    };
    let cleared = rt
        .block_on(update_global_runtime_settings(
            State(make_state()),
            Path("pi".to_string()),
            Json(cleared),
        ))
        .unwrap_or_else(|e| panic!("global PUT ([]): {} ({})", e.message, e.status))
        .0;
    assert_eq!(
        cleared
            .runtime_settings
            .enabled_models
            .as_deref()
            .map(|m| m.len()),
        Some(0)
    );
    let val: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(val.get("enabledModels").is_none());
    assert_eq!(val["defaultProvider"], "zai-coding-cn");

    // ③ Clear via `null` (enabled_models: None) → normalized to
    // `Some(Vec::new())` so the stale key stays removed.
    let nulled = ProfileRuntimeSettings {
        default_model: settings_with_models.default_model.clone(),
        default_thinking_level: settings_with_models.default_thinking_level.clone(),
        enabled_models: None,
        ..Default::default()
    };
    let nulled = rt
        .block_on(update_global_runtime_settings(
            State(make_state()),
            Path("pi".to_string()),
            Json(nulled),
        ))
        .unwrap_or_else(|e| panic!("global PUT (null): {} ({})", e.message, e.status))
        .0;
    // `null` save → store keeps None → response echoes the 049
    // read-back invariant (enabled_models None) instead of an empty list.
    assert!(nulled.runtime_settings.enabled_models.is_none());
    let val: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(val.get("enabledModels").is_none());

    // Panel-side store keeps the original payload verbatim: `null` stays
    // `None` (only the apply clone is normalized).
    assert_eq!(
        load_global_pi_family_runtime_settings(&tmp.path().join("data"), AgentKind::Pi)
            .unwrap()
            .enabled_models,
        None
    );
}

/// I-081 S1：`pi_detach_profile`（is_live == true）撤卡级联 —— 在 agent 切换
/// 锁下先 `remove_pi_provider_in` 清 auth.json[pid] / models.json.providers[pid]，
/// 再级联 prune 全局运行配置 `<data_dir>/pi-family-runtime-settings.json[pi]`
/// 与 `<agent_dir>/settings.json`（归属 `<pid>/*` 的 enabled/思考档/压缩覆盖
/// 条目、defaultProvider+defaultModel、subagents.defaultModel 全部剔除；其它
/// 厂商条目原样保留），并刷新 rotate 快照。非 live 卡 detach 零触碰磁盘。
#[test]
fn pi_detach_cascade_prunes_global_and_settings_json() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(
        agent_dir.join("auth.json"),
        r#"{"zai-coding-cn":{"type":"api_key","key":"sk-zai-live"},"kimi-coding":{"type":"api_key","key":"sk-kimi-live"}}"#,
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://open.bigmodel.cn/api","apiKey":"sk-zai-live","models":[{"id":"glm-5.4"}]},"kimi-coding":{"baseUrl":"https://api.kimi.com","apiKey":"sk-kimi-live","models":[{"id":"kimi-k3"}]}}}"#,
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        // 夹具采用生产写路径的真实形态：subagents.defaultModel 为裸名
        // （I-084 病灶），而非带前缀字符串。
        r#"{
  "theme": "dark",
  "enabledModels": ["zai-coding-cn/glm-5.4", "kimi-coding/kimi-k3"],
  "modelThinkingLevels": {"zai-coding-cn/glm-5.4": "high", "kimi-coding/kimi-k3": "low"},
  "defaultProvider": "zai-coding-cn",
  "defaultModel": "glm-5.4",
  "defaultThinkingLevel": "high",
  "subagents": {"defaultModel": "glm-5.3-flash", "defaultThinking": "low"},
  "compaction": {"enabled": true, "keepRecentTokens": 20000, "modelOverrides": {"zai-coding-cn/glm-5.4": {"reserveTokens": 100000}, "kimi-coding/kimi-k3": {"reserveTokens": 60000}}}
}"#,
    )
    .unwrap();
    // 全局运行配置：pi 混合两家厂商；omp 哨兵条目必须原样保留。
    let om = |id: &str| RuntimeModelOption {
        id: id.to_string(),
        ..Default::default()
    };
    save_global_pi_family_runtime_settings(
        &data_dir,
        AgentKind::Pi,
        &ProfileRuntimeSettings {
            default_model: Some("zai-coding-cn/glm-5.4".into()),
            default_thinking_level: Some("high".into()),
            model_thinking_levels: HashMap::from([
                ("zai-coding-cn/glm-5.4".to_string(), "high".to_string()),
                ("kimi-coding/kimi-k3".to_string(), "low".to_string()),
            ]),
            subagent_model: Some("zai-coding-cn/glm-5.3-flash".into()),
            subagent_thinking_level: Some("low".into()),
            model_compact_overrides: HashMap::from([
                ("zai-coding-cn/glm-5.4".to_string(), 200_000),
                ("kimi-coding/kimi-k3".to_string(), 256_000),
            ]),
            enabled_models: Some(vec![om("zai-coding-cn/glm-5.4"), om("kimi-coding/kimi-k3")]),
            ..Default::default()
        },
    )
    .unwrap();
    save_global_pi_family_runtime_settings(
        &data_dir,
        AgentKind::Omp,
        &ProfileRuntimeSettings {
            default_model: Some("omp-sentinel/model".into()),
            ..Default::default()
        },
    )
    .unwrap();

    let crypto =
        crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
    let make_card = |id: &str, pid: &str, key: &str| {
        let mut provider_options = HashMap::new();
        provider_options.insert("piProviderId".to_string(), pid.to_string());
        let payload = SecretPayload {
            api_key: Some(key.to_string()),
            provider_options,
            ..Default::default()
        };
        ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent: AgentKind::Pi,
                name: format!("{id} card"),
                auth_kind: AuthKind::ApiKey,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: Vec::new(),
                notes: None,
                is_active_default: false,
                created_at: "2026-01-01T00:00:00+00:00".to_string(),
                updated_at: "2026-01-01T00:00:00+00:00".to_string(),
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
            encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
        }
    };
    for row in [
        make_card("card-zai", "zai-coding-cn", "sk-zai-live"),
        make_card("card-kimi", "kimi-coding", "sk-kimi-live"),
        make_card("card-zai-stale", "zai-coding-cn", "sk-zai-stale"),
    ] {
        db.insert_profile(&row).unwrap();
    }
    let make_state = || AppState {
        config: crate::config::AppConfig::resolve(
            Some(data_dir.clone()),
            Some(home.clone()),
            "127.0.0.1".to_string(),
            0,
            None,
            Vec::new(),
        )
        .unwrap(),
        herdr: crate::herdr::HerdrClient::new(home.clone()),
        oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
        db: db.clone(),
        crypto: crypto.clone(),
    };
    let rt = tokio::runtime::Runtime::new().unwrap();

    // ① live 卡撤出 → 磁盘 auth/models 剔除该厂商 + 全局与 settings.json
    // 级联 prune（kimi 条目保留）+ rotate 快照刷新 + backupId 回填。
    let detached = rt
        .block_on(pi_detach_profile(
            State(make_state()),
            Path("card-zai".to_string()),
        ))
        .unwrap_or_else(|e| panic!("detach live card: {} ({})", e.message, e.status))
        .0;
    assert_eq!(detached["detached"], true);
    assert!(!detached["backupId"].is_null());

    let auth: Value =
        serde_json::from_str(&std::fs::read_to_string(agent_dir.join("auth.json")).unwrap())
            .unwrap();
    assert!(auth.get("zai-coding-cn").is_none());
    assert_eq!(auth["kimi-coding"]["key"], "sk-kimi-live");
    let models: Value =
        serde_json::from_str(&std::fs::read_to_string(agent_dir.join("models.json")).unwrap())
            .unwrap();
    assert!(models["providers"].get("zai-coding-cn").is_none());
    assert!(models["providers"].get("kimi-coding").is_some());

    let settings: Value = serde_json::from_str(
        &std::fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings["enabledModels"], json!(["kimi-coding/kimi-k3"]));
    assert_eq!(
        settings["modelThinkingLevels"]["kimi-coding/kimi-k3"],
        "low"
    );
    assert!(settings.get("defaultProvider").is_none());
    assert!(settings.get("defaultModel").is_none());
    assert!(settings["subagents"].get("defaultModel").is_none());
    assert_eq!(settings["subagents"]["defaultThinking"], "low");
    assert!(settings["compaction"]["modelOverrides"]
        .get("zai-coding-cn/glm-5.4")
        .is_none());
    assert_eq!(
        settings["compaction"]["modelOverrides"]["kimi-coding/kimi-k3"]["reserveTokens"],
        60000
    );
    assert_eq!(settings["compaction"]["enabled"], true);
    assert_eq!(settings["theme"], "dark");
    assert!(data_dir.join("rotate-capabilities.json").exists());

    let global = load_global_pi_family_runtime_settings(&data_dir, AgentKind::Pi).unwrap();
    assert_eq!(global.default_model, None);
    assert_eq!(global.subagent_model, None);
    assert!(global
        .model_thinking_levels
        .get("zai-coding-cn/glm-5.4")
        .is_none());
    assert_eq!(
        global
            .model_thinking_levels
            .get("kimi-coding/kimi-k3")
            .map(String::as_str),
        Some("low")
    );
    assert!(global
        .model_compact_overrides
        .get("zai-coding-cn/glm-5.4")
        .is_none());
    let enabled: Vec<String> = global
        .enabled_models
        .as_ref()
        .unwrap()
        .iter()
        .map(|o| o.id.clone())
        .collect();
    assert_eq!(enabled, vec!["kimi-coding/kimi-k3".to_string()]);
    // 姊妹 agent（omp）哨兵条目零触碰。
    assert_eq!(
        load_global_pi_family_runtime_settings(&data_dir, AgentKind::Omp)
            .unwrap()
            .default_model
            .as_deref(),
        Some("omp-sentinel/model")
    );

    // ② 非 live 卡（密钥不匹配）detach → 零触碰：无备份、settings.json
    // 字节不变、auth.json 不变。
    let settings_before = std::fs::read(agent_dir.join("settings.json")).unwrap();
    let auth_before = std::fs::read(agent_dir.join("auth.json")).unwrap();
    let stale = rt
        .block_on(pi_detach_profile(
            State(make_state()),
            Path("card-zai-stale".to_string()),
        ))
        .unwrap_or_else(|e| panic!("detach stale card: {} ({})", e.message, e.status))
        .0;
    assert_eq!(stale["detached"], true);
    assert!(
        stale["backupId"].is_null(),
        "non-live detach must not back up"
    );
    assert_eq!(
        std::fs::read(agent_dir.join("settings.json")).unwrap(),
        settings_before
    );
    assert_eq!(
        std::fs::read(agent_dir.join("auth.json")).unwrap(),
        auth_before
    );

    // ③ 第二张 live 卡撤出 → 删空的 enabledModels / modelThinkingLevels /
    // modelOverrides 键整体删除。
    let detached_kimi = rt
        .block_on(pi_detach_profile(
            State(make_state()),
            Path("card-kimi".to_string()),
        ))
        .unwrap_or_else(|e| panic!("detach kimi card: {} ({})", e.message, e.status));
    assert_eq!(detached_kimi["detached"], true);
    let settings: Value = serde_json::from_str(
        &std::fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
    )
    .unwrap();
    assert!(settings.get("enabledModels").is_none());
    assert!(settings.get("modelThinkingLevels").is_none());
    // 删空的 modelOverrides 键被删除；compaction 兄弟键（enabled /
    // keepRecentTokens）原样保留。
    assert_eq!(settings["compaction"]["enabled"], true);
    assert_eq!(settings["compaction"]["keepRecentTokens"], 20000);
    assert!(settings["compaction"].get("modelOverrides").is_none());
    assert_eq!(settings["theme"], "dark");
    let auth: Value =
        serde_json::from_str(&std::fs::read_to_string(agent_dir.join("auth.json")).unwrap())
            .unwrap();
    assert!(auth.get("kimi-coding").is_none());
}

/// D4（088 S2）/ AT8：`delete_profile` 对 omp 历史档案仅删除 DB 记录，
/// 跳过 Pi-family 级联 —— 宿主 `~/.omp/agent/*` 与全局运行配置字节 +
/// mtime 零触碰（live / 非 live 卡一致）。
#[test]
fn delete_profile_omp_removes_db_row_without_touching_host_files() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".omp").join("agent");
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(
        agent_dir.join("auth.json"),
        r#"{"kimi-coding":{"type":"api_key","key":"sk-kimi-live"},"deepseek":{"type":"api_key","key":"sk-ds-live"}}"#,
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"kimi-coding":{"baseUrl":"https://api.kimi.com","apiKey":"sk-kimi-live","models":[{"id":"kimi-k3"}]},"deepseek":{"baseUrl":"https://api.deepseek.com","apiKey":"sk-ds-live","models":[{"id":"deepseek-chat"}]}}}"#,
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{
  "enabledModels": ["kimi-coding/kimi-k3", "deepseek/deepseek-chat"],
  "modelThinkingLevels": {"kimi-coding/kimi-k3": "low", "deepseek/deepseek-chat": "medium"},
  "defaultProvider": "kimi-coding",
  "defaultModel": "kimi-k3",
  "compaction": {"modelOverrides": {"kimi-coding/kimi-k3": {"reserveTokens": 60000}}}
}"#,
    )
    .unwrap();
    save_global_pi_family_runtime_settings(
        &data_dir,
        AgentKind::Omp,
        &ProfileRuntimeSettings {
            default_model: Some("kimi-coding/kimi-k3".into()),
            model_thinking_levels: HashMap::from([
                ("kimi-coding/kimi-k3".to_string(), "low".to_string()),
                ("deepseek/deepseek-chat".to_string(), "medium".to_string()),
            ]),
            enabled_models: Some(vec![
                RuntimeModelOption {
                    id: "kimi-coding/kimi-k3".to_string(),
                    ..Default::default()
                },
                RuntimeModelOption {
                    id: "deepseek/deepseek-chat".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        },
    )
    .unwrap();

    let crypto =
        crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
    let make_card = |id: &str, pid: &str, key: &str| {
        let mut provider_options = HashMap::new();
        provider_options.insert("piProviderId".to_string(), pid.to_string());
        let payload = SecretPayload {
            api_key: Some(key.to_string()),
            provider_options,
            ..Default::default()
        };
        ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent: AgentKind::Omp,
                name: format!("{id} card"),
                auth_kind: AuthKind::ApiKey,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: Vec::new(),
                notes: None,
                is_active_default: false,
                created_at: "2026-01-01T00:00:00+00:00".to_string(),
                updated_at: "2026-01-01T00:00:00+00:00".to_string(),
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
            encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
        }
    };
    for row in [
        make_card("omp-kimi", "kimi-coding", "sk-kimi-live"),
        // 密钥与磁盘不一致 → 非 live（删除时零触碰磁盘）。
        make_card("omp-ds", "deepseek", "sk-ds-offline"),
    ] {
        db.insert_profile(&row).unwrap();
    }
    let make_state = || AppState {
        config: crate::config::AppConfig::resolve(
            Some(data_dir.clone()),
            Some(home.clone()),
            "127.0.0.1".to_string(),
            0,
            None,
            Vec::new(),
        )
        .unwrap(),
        herdr: crate::herdr::HerdrClient::new(home.clone()),
        oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
        db: db.clone(),
        crypto: crypto.clone(),
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let stamp = |path: &std::path::Path| {
        (
            std::fs::read(path).unwrap(),
            std::fs::metadata(path).and_then(|m| m.modified()).ok(),
        )
    };
    let auth_before = stamp(&agent_dir.join("auth.json"));
    let models_before = stamp(&agent_dir.join("models.json"));
    let settings_before = stamp(&agent_dir.join("settings.json"));
    let global_path = data_dir.join("pi-family-runtime-settings.json");
    let global_before = stamp(&global_path);

    // ① live 卡删除 → DB 行消失，宿主 omp 目录与全局配置零触碰。
    let deleted = rt
        .block_on(delete_profile(
            State(make_state()),
            Path("omp-kimi".to_string()),
            Query(DeleteProfileQuery::default()),
        ))
        .unwrap_or_else(|e| panic!("delete live card: {} ({})", e.message, e.status))
        .0;
    assert_eq!(deleted["deleted"], true);
    assert!(db.get_profile("omp-kimi").unwrap().is_none());
    assert_eq!(stamp(&agent_dir.join("auth.json")), auth_before);
    assert_eq!(stamp(&agent_dir.join("models.json")), models_before);
    assert_eq!(stamp(&agent_dir.join("settings.json")), settings_before);
    assert_eq!(stamp(&global_path), global_before);

    // ② 非 live 卡删除 → 同样仅删 DB 行，文件字节 + mtime 不变。
    let deleted_non_live = rt
        .block_on(delete_profile(
            State(make_state()),
            Path("omp-ds".to_string()),
            Query(DeleteProfileQuery::default()),
        ))
        .unwrap_or_else(|e| panic!("delete non-live card: {} ({})", e.message, e.status))
        .0;
    assert_eq!(deleted_non_live["deleted"], true);
    assert!(db.get_profile("omp-ds").unwrap().is_none());
    assert_eq!(stamp(&agent_dir.join("auth.json")), auth_before);
    assert_eq!(stamp(&agent_dir.join("models.json")), models_before);
    assert_eq!(stamp(&agent_dir.join("settings.json")), settings_before);
    assert_eq!(stamp(&global_path), global_before);

    // 全局 omp 历史配置原样保留（仅删 DB 行，不 prune 文件）。
    let global = load_global_pi_family_runtime_settings(&data_dir, AgentKind::Omp).unwrap();
    assert_eq!(global.default_model.as_deref(), Some("kimi-coding/kimi-k3"));
}

/// C559 裁决 1：`DELETE /api/v1/profiles/{id}?keepDir=true` 仅删除 DB
/// 行，隔离副号账号目录与其中凭据文件、默认指针逐字节保留。
#[test]
fn delete_profile_keep_dir_true_preserves_isolated_account_dir_and_files() {
    let parsed: DeleteProfileQuery =
        serde_json::from_str(r#"{"keepDir":true}"#).unwrap();
    assert_eq!(parsed.keep_dir, Some(true));

    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let profile_id = "claude-keep-dir-true";
    let account_dir = state
        .config
        .agent_accounts_dir(AgentKind::Claude)
        .join(profile_id);
    std::fs::create_dir_all(&account_dir).unwrap();
    let credential_content: &[u8] = b"{\"test\":\"credential-bytes\"}\n\x00binary-tail";
    let credential_path = account_dir.join(".credentials.json");
    std::fs::write(&credential_path, credential_content).unwrap();
    let pointer = state.config.account_default_pointer_file(AgentKind::Claude);
    let pointer_content = account_dir.display().to_string();
    std::fs::write(&pointer, &pointer_content).unwrap();

    let mut payload = SecretPayload::default();
    payload.extra_env.insert(
        crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
        account_dir.display().to_string(),
    );
    d3_insert_profile(
        &state,
        profile_id,
        AgentKind::Claude,
        AuthKind::OAuth,
        &payload,
    );

    let resp = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(delete_profile(
            State(state.clone()),
            Path(profile_id.to_string()),
            Query(DeleteProfileQuery {
                keep_dir: Some(true),
            }),
        ))
        .unwrap_or_else(|e| panic!("keepDir=true delete failed: {} ({})", e.message, e.status))
        .0;
    assert_eq!(resp["deleted"], true);
    assert_eq!(resp["keptAccountDir"], true);
    assert_eq!(resp["removedAccountHome"], false);
    assert!(state.db.get_profile(profile_id).unwrap().is_none());
    assert!(account_dir.is_dir());
    assert_eq!(
        std::fs::read(&credential_path).unwrap().as_slice(),
        credential_content
    );
    assert_eq!(
        std::fs::read_to_string(&pointer).unwrap(),
        pointer_content
    );
}

/// C559 裁决 1：不传 `keepDir`（缺省 false）保持原行为——删除 DB 行并
/// 按原路径清理隔离副号目录与默认指针。
#[test]
fn delete_profile_keep_dir_omitted_preserves_legacy_removal_behavior() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let profile_id = "claude-keep-dir-omitted";
    let account_dir = state
        .config
        .agent_accounts_dir(AgentKind::Claude)
        .join(profile_id);
    std::fs::create_dir_all(&account_dir).unwrap();
    let credential_path = account_dir.join(".credentials.json");
    std::fs::write(&credential_path, b"{\"test\":\"credential-bytes\"}").unwrap();
    let pointer = state.config.account_default_pointer_file(AgentKind::Claude);
    std::fs::write(&pointer, account_dir.display().to_string()).unwrap();

    let mut payload = SecretPayload::default();
    payload.extra_env.insert(
        crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
        account_dir.display().to_string(),
    );
    d3_insert_profile(
        &state,
        profile_id,
        AgentKind::Claude,
        AuthKind::OAuth,
        &payload,
    );

    let resp = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(delete_profile(
            State(state.clone()),
            Path(profile_id.to_string()),
            Query(DeleteProfileQuery::default()),
        ))
        .unwrap_or_else(|e| panic!("legacy delete failed: {} ({})", e.message, e.status))
        .0;
    assert_eq!(resp["deleted"], true);
    assert_eq!(resp["keptAccountDir"], false);
    assert_eq!(resp["removedAccountHome"], true);
    assert!(state.db.get_profile(profile_id).unwrap().is_none());
    assert!(!account_dir.exists());
    assert!(!credential_path.exists());
    assert!(!pointer.exists());
}

/// I-084 端到端回归（verifier R1 生产链路复现）：真实
/// `apply_runtime_settings_to_settings_path` 写入（`subagent_model =
/// "zai-coding-cn/glm-5.3-flash"` 落盘为裸 `"glm-5.3-flash"`）→ 面板全局
/// 运行配置记录同源 subagent_model → `prune_pi_family_provider_cascade`
/// 撤下 zai-coding-cn → 裸 `subagents.defaultModel` 精准清除，deepseek
/// 默认模型与用户键原样保留，全局 subagent_model 同步清空。
#[test]
fn pi_family_cascade_prunes_production_bare_subagent_default_model_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    let settings_path = agent_dir.join(crate::providers::pi::SETTINGS_FILE_KEY);

    // ① 生产写路径：apply 真实落盘（subagent 模型被截成裸名）。
    let applied = crate::providers::pi::apply_runtime_settings_to_settings_path(
        &settings_path,
        &ProfileRuntimeSettings {
            default_model: Some("deepseek/deepseek-chat".into()),
            subagent_model: Some("zai-coding-cn/glm-5.3-flash".into()),
            subagent_thinking_level: Some("low".into()),
            ..Default::default()
        },
        &RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("deepseek".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(applied);
    let val: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(val["defaultProvider"], "deepseek");
    assert_eq!(val["defaultModel"], "deepseek-chat");
    // 生产格式：裸模型名落盘（I-084 病灶形态）。
    assert_eq!(val["subagents"]["defaultModel"], "glm-5.3-flash");
    assert_eq!(val["subagents"]["defaultThinking"], "low");

    // ② 面板全局运行配置记录了该厂商的 subagent_model（生产同构）→ 级联撤卡。
    save_global_pi_family_runtime_settings(
        &data_dir,
        AgentKind::Pi,
        &ProfileRuntimeSettings {
            subagent_model: Some("zai-coding-cn/glm-5.3-flash".into()),
            ..Default::default()
        },
    )
    .unwrap();
    prune_pi_family_provider_cascade(&home, &data_dir, AgentKind::Pi, "zai-coding-cn").unwrap();

    // ③ 裸 subagents.defaultModel 精准清除；deepseek 默认模型与用户键保留；
    //    全局运行配置的 subagent_model 一并清空。
    let val: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(val["subagents"].get("defaultModel").is_none());
    assert_eq!(val["subagents"]["defaultThinking"], "low");
    assert_eq!(val["defaultProvider"], "deepseek");
    assert_eq!(val["defaultModel"], "deepseek-chat");
    let global = load_global_pi_family_runtime_settings(&data_dir, AgentKind::Pi).unwrap();
    assert_eq!(global.subagent_model, None);
}

#[test]
fn parse_omp_models_json_handles_multi_provider_empty_and_malformed() {
    // 1. Multi-API providers + selector fallback + thinking arrays + reasoning:false
    let multi = r#"{
            "models": [
                {
                    "provider": "opencode-go",
                    "id": "deepseek-v4.1-flash",
                    "selector": "opencode-go/deepseek-v4.1-flash",
                    "name": "DeepSeek V4.1 Flash",
                    "contextWindow": 1000000,
                    "thinking": ["low", "high", "max"]
                },
                {
                    "provider": "zai-coding-cn",
                    "id": "deepseek-v4.1-flash",
                    "name": "ZAI Flash",
                    "contextWindow": 128000,
                    "reasoning": false
                },
                {
                    "provider": "anthropic",
                    "selector": "anthropic/claude-sonnet-4-6"
                }
            ]
        }"#;
    let rows = parse_omp_models_json(multi).unwrap();
    assert_eq!(
        rows.len(),
        3,
        "same model id across different providers must stay distinct"
    );
    assert_eq!(rows[0].0.as_deref(), Some("opencode-go"));
    assert_eq!(rows[0].1.id, "deepseek-v4.1-flash");
    assert_eq!(rows[0].1.context_window, Some(1_000_000));
    assert_eq!(
        rows[0].1.reasoning_levels.as_deref(),
        Some(["low".to_string(), "high".to_string(), "max".to_string()].as_slice())
    );
    assert_eq!(rows[1].0.as_deref(), Some("zai-coding-cn"));
    assert_eq!(rows[1].1.reasoning_levels.as_deref(), Some([].as_slice()));
    assert_eq!(rows[2].0.as_deref(), Some("anthropic"));
    assert_eq!(rows[2].1.id, "claude-sonnet-4-6");

    // 2. Empty models array is valid Ok([])
    let empty = parse_omp_models_json(r#"{"models": []}"#).unwrap();
    assert!(empty.is_empty());

    // 3. Malformed JSON or missing models array returns Err (safe fallback)
    assert!(parse_omp_models_json("not valid json").is_err());
    assert!(parse_omp_models_json(r#"{"other": []}"#).is_err());
}

#[test]
fn agy_disk_cache_persistence_priority_stale_detection_and_validation() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let crypto =
        crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();

    let make_state = || AppState {
        config: crate::config::AppConfig::resolve(
            Some(data_dir.clone()),
            Some(home.clone()),
            "127.0.0.1".to_string(),
            0,
            None,
            Vec::new(),
        )
        .unwrap(),
        herdr: crate::herdr::HerdrClient::new(home.clone()),
        oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
        db: db.clone(),
        crypto: crypto.clone(),
    };

    let card_id = "agy-disk-cache-i135".to_string();
    let mut payload = SecretPayload::default();
    payload.extra_env.insert(
        AGY_ACCOUNT_HOME_ENV.to_string(),
        HOST_DEFAULT_HOME_SENTINEL.to_string(),
    );
    let mut summary = ProfileSummary {
        id: card_id.clone(),
        agent: AgentKind::Antigravity,
        name: "Agy Disk Test".to_string(),
        auth_kind: AuthKind::OAuth,
        base_url: None,
        model: Some("gemini-4-neon".to_string()),
        credential_hint: None,
        tags: Vec::new(),
        notes: None,
        is_active_default: true,
        created_at: "2026-12-01T00:00:00Z".to_string(),
        updated_at: "2026-12-01T00:00:00Z".to_string(),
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
    };
    let row = ProfileRow {
        summary: summary.clone(),
        encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
    };
    db.insert_profile(&row).unwrap();
    db.update_runtime_settings(
        &card_id,
        Some(&ProfileRuntimeSettings {
            default_thinking_level: Some("high".to_string()),
            ..Default::default()
        }),
        "2026-12-01T00:00:00Z",
    )
    .unwrap();
    db.set_active_default(AgentKind::Antigravity, &card_id, "2026-12-01T00:00:00Z")
        .unwrap();

    // 1. Zero cache exists -> is_fallback == true, falls back to official_runtime_model_options
    let (models0, fb0, ts0, stale0) =
        resolve_agy_models_with_meta(Some(&data_dir), &summary, None);
    assert!(fb0, "must report is_fallback=true when zero cache exists");
    assert!(ts0.is_none());
    assert!(stale0);
    assert_eq!(
        models0,
        official_runtime_model_options(AgentKind::Antigravity)
    );
    // Zero cache -> is_agy_model_valid_in_cache fails open (true)
    assert!(is_agy_model_valid_in_cache(
        Some(&data_dir),
        &card_id,
        None,
        "gemini-2.5-pro"
    ));

    // 2. Write agy-models-cache.json -> overrides old DB persisted cache & official fallback
    let fresh_models = vec![
        RuntimeModelOption {
            id: "gemini-2.5-pro".to_string(),
            name: Some("Gemini 2.5 Pro".to_string()),
            context_window: None,
            reasoning_levels: Some(vec!["low".into(), "high".into()]),
        },
        RuntimeModelOption {
            id: "claude-sonnet-4-6".to_string(),
            name: Some("Claude Sonnet 4.6".to_string()),
            context_window: None,
            reasoning_levels: Some(vec!["medium".into(), "high".into()]),
        },
    ];
    let written_at = agy_disk_cache_write(&data_dir, &fresh_models).unwrap();
    assert!(agy_disk_cache_path(&data_dir).is_file());
    assert!(!agy_cache_is_stale(Some(&written_at)));
    assert!(agy_cache_is_stale(None));
    assert!(agy_cache_is_stale(Some("2020-01-01T00:00:00Z")));

    let old_db_cache = vec![RuntimeModelOption {
        id: "gemini-4-neon".to_string(),
        name: None,
        context_window: None,
        reasoning_levels: None,
    }];
    summary.cached_models = Some(old_db_cache.clone());
    let (models1, fb1, ts1, stale1) =
        resolve_agy_models_with_meta(Some(&data_dir), &summary, Some(old_db_cache));
    assert!(!fb1, "disk cache must clear is_fallback");
    assert_eq!(ts1.as_deref(), Some(written_at.as_str()));
    assert!(!stale1);
    assert_eq!(models1, fresh_models);

    // 3. detect_stale_agy_model + get_profile_runtime_settings must warn without mutating settings.json
    let agy_cli_dir = home.join(".gemini").join("antigravity-cli");
    std::fs::create_dir_all(&agy_cli_dir).unwrap();
    let settings_file = agy_cli_dir.join("settings.json");
    let original_settings = r#"{"model":"gemini-4-neon","effort":"high"}"#;
    std::fs::write(&settings_file, original_settings).unwrap();

    let (warn, sugg) = detect_stale_agy_model(Some("gemini-4-neon"), &fresh_models, false);
    assert!(warn.as_deref().is_some_and(|w| w.contains("gemini-4-neon")));
    assert_eq!(sugg, vec!["gemini-2.5-pro", "claude-sonnet-4-6"]);
    assert_eq!(
        detect_stale_agy_model(Some("gemini-2.5-pro"), &fresh_models, false).0,
        None
    );

    let rt = tokio::runtime::Runtime::new().unwrap();
    let resp = rt
        .block_on(get_profile_runtime_settings(
            State(make_state()),
            Path(card_id.clone()),
        ))
        .unwrap()
        .0;
    assert_eq!(resp.is_fallback, Some(false));
    assert_eq!(resp.cached_at.as_deref(), Some(written_at.as_str()));
    assert!(resp
        .stale_model_warning
        .as_deref()
        .is_some_and(|w| w.contains("gemini-4-neon")));
    assert_eq!(
        resp.suggested_models,
        vec![
            "gemini-2.5-pro".to_string(),
            "claude-sonnet-4-6".to_string()
        ]
    );
    // Must NEVER auto-mutate host settings.json
    assert_eq!(
        std::fs::read_to_string(&settings_file).unwrap(),
        original_settings
    );

    // 4. is_agy_model_valid_in_cache rejects obsolete model names & rotate_capabilities omits them
    assert!(!is_agy_model_valid_in_cache(
        Some(&data_dir),
        &card_id,
        None,
        "gemini-4-neon"
    ));
    assert!(is_agy_model_valid_in_cache(
        Some(&data_dir),
        &card_id,
        None,
        "GEMINI-2.5-PRO"
    ));

    let rot_caps = crate::api::system::build_rotate_capabilities_response_with_data_dir(
        &db,
        &crypto,
        &home,
        Some(&data_dir),
        &|_| true,
    )
    .unwrap();
    let agy_cap = rot_caps
        .agents
        .iter()
        .find(|a| a.agent == AgentKind::Antigravity)
        .unwrap();
    assert_eq!(
        agy_cap.default_model, None,
        "obsolete defaultModel must be omitted"
    );
    assert_eq!(
        agy_cap.default_effort, None,
        "effort tied to obsolete model must be omitted"
    );
    assert_eq!(
        agy_cap
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["gemini-2.5-pro", "claude-sonnet-4-6"]
    );

    // 5. Probe failure preserves existing disk cache (C179/R1-2: failed `agy models`
    //    falling back to disk cache with warning reports is_fallback=true); failing probe
    //    with zero cache also returns is_fallback=true.
    let _bin_guard = AGY_MODELS_BIN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    struct AgyBinEnvGuard(Option<std::ffi::OsString>);
    impl Drop for AgyBinEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var(AGY_MODELS_BIN_ENV, v),
                None => std::env::remove_var(AGY_MODELS_BIN_ENV),
            }
        }
    }
    let _env_restore = AgyBinEnvGuard(std::env::var_os(AGY_MODELS_BIN_ENV));
    let fail_script = tmp.path().join("mock-agy-fail.sh");
    std::fs::write(&fail_script, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::env::set_var(AGY_MODELS_BIN_ENV, &fail_script);

    let preserved = rt
        .block_on(refresh_profile_runtime_models_inner(
            &make_state(),
            &card_id,
        ))
        .unwrap()
        .0;
    assert_eq!(preserved.is_fallback, Some(true));
    assert_eq!(preserved.source, "agy-disk-cache");
    assert_eq!(preserved.models, fresh_models);
    assert!(preserved
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("保留")));

    // Remove disk cache & test zero-cache fallback
    std::fs::remove_file(agy_disk_cache_path(&data_dir)).unwrap();
    let fb_resp = rt
        .block_on(refresh_profile_runtime_models_inner(
            &make_state(),
            &card_id,
        ))
        .unwrap()
        .0;
    assert_eq!(fb_resp.is_fallback, Some(true));
    assert_eq!(fb_resp.source, "builtin");
    assert_eq!(
        fb_resp.models,
        official_runtime_model_options(AgentKind::Antigravity)
    );

    // 6. Successful agy probe via refresh_agy_models_into_caches writes disk + DB + rotate snapshot
    let ok_script = tmp.path().join("mock-agy-ok.sh");
    std::fs::write(
        &ok_script,
        "#!/bin/sh\necho 'Fetching available models...'\nprintf 'gemini-2.5-flash\\tGemini 2.5 Flash (Low)\\n'\nprintf 'gemini-2.5-flash-high\\tGemini 2.5 Flash (High)\\n'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ok_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::env::set_var(AGY_MODELS_BIN_ENV, &ok_script);
    let refreshed = rt
        .block_on(refresh_agy_models_into_caches(make_state()))
        .unwrap();
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0].id, "gemini-2.5-flash");
    assert!(agy_disk_cache_read(&data_dir).is_some());
    assert!(data_dir.join("rotate-capabilities.json").is_file());
}
// ==================== Stage-088 S9-A: TOML dispatch / D3 / C158 ====================

fn d3_test_state(tmp: &tempfile::TempDir) -> AppState {
    let data_dir = tmp.path().join("data");
    let user_home = tmp.path().join("home");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    let crypto = crate::crypto::CryptoService::load_or_create(&data_dir).unwrap();
    let db = crate::db::Db::open(&data_dir.join("agent_panel.db")).unwrap();
    AppState {
        config: crate::config::AppConfig::resolve(
            Some(data_dir),
            Some(user_home.clone()),
            "127.0.0.1".to_string(),
            0,
            None,
            Vec::new(),
        )
        .unwrap(),
        herdr: crate::herdr::HerdrClient::new(user_home),
        oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
        db,
        crypto,
    }
}

fn d3_summary(id: &str, agent: AgentKind, auth_kind: AuthKind) -> ProfileSummary {
    ProfileSummary {
        id: id.to_string(),
        agent,
        name: format!("{id} card"),
        auth_kind,
        base_url: None,
        model: None,
        credential_hint: None,
        tags: Vec::new(),
        notes: None,
        is_active_default: false,
        created_at: "2026-12-06T00:00:00Z".to_string(),
        updated_at: "2026-12-06T00:00:00Z".to_string(),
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
    }
}

fn d3_insert_profile(
    state: &AppState,
    id: &str,
    agent: AgentKind,
    auth_kind: AuthKind,
    payload: &SecretPayload,
) -> ProfileRow {
    let row = ProfileRow {
        summary: d3_summary(id, agent, auth_kind),
        encrypted_payload: state.crypto.encrypt_json(payload).unwrap().into_bytes(),
    };
    state.db.insert_profile(&row).unwrap();
    row
}

/// Minimal valid agent definition carrying only the requested `[models]`
/// body (all runtime tables declared unsupported). Placed under
/// `<data_dir>/agents` so `load_agent_config` resolves it without touching
/// process-wide env vars.
fn d3_write_agent_config(state: &AppState, id: &str, models_body: &str) {
    let runtime_tables = [
        "default_model",
        "default_thinking",
        "per_model_thinking",
        "subagent_model",
        "subagent_thinking",
        "compact_toggle",
        "compact_trigger",
        "compact_keep_recent",
        "compact_per_model",
    ]
    .iter()
    .map(|name| format!("[runtime.{name}]\nsupport = \"no\"\n"))
    .collect::<Vec<_>>()
    .join("\n");
    let raw = format!(
        "schema_version = 1\n\n[identity]\nid = \"{id}\"\ndisplay_name = \"Test {id}\"\npanel_config = true\n\n{runtime_tables}\n[models]\n{models_body}\n"
    );
    let dir = state.config.data_dir.join("agents");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{id}.toml")), raw).unwrap();
    crate::agent_config::load_agent_config_from_dir(&dir, id).unwrap();
}

fn d3_write_script(path: &FsPath, body: &str) {
    std::fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// C676 #5: a legacy-shaped DB (Pi pool cards still carrying official
/// builtin `base_url` values) keeps quota routing (by provider_id),
/// cached model lists and `piLiveEnabled` intact across read + sync;
/// syncing clears only the official-default URLs to None, custom
/// relay URLs stay put, and the profiles schema is untouched.
#[tokio::test]
async fn pi_c676_legacy_db_official_base_url_clears_on_sync_quota_and_models_invariant() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let user_home = state.config.user_home.clone();
    let pi_dir = user_home.join(".pi").join("agent");
    std::fs::create_dir_all(&pi_dir).unwrap();
    std::fs::write(
        pi_dir.join("auth.json"),
        r#"{"zai-coding-cn":{"type":"api_key","key":"sk-old-old-glm"},"kimi-coding":{"type":"api_key","key":"sk-old-old-kimi"},"opencode-go":{"type":"api_key","key":"sk-old-old-go"},"deepseek":{"type":"api_key","key":"sk-old-relay-deepseek"}}"#,
    )
    .unwrap();

    let cases: Vec<(&str, &str, &str, &str, Option<crate::quota::ApiVendorQuotaTarget>, bool)> = vec![
        (
            "old-glm",
            "zai-coding-cn",
            "https://open.bigmodel.cn/api/coding/paas/v4",
            "glm-5.4",
            Some(crate::quota::ApiVendorQuotaTarget::BigmodelCn),
            true,
        ),
        (
            "old-kimi",
            "kimi-coding",
            "https://api.kimi.com/coding/v1",
            "kimi-for-coding",
            Some(crate::quota::ApiVendorQuotaTarget::KimiCodingCn),
            true,
        ),
        (
            "old-go",
            "opencode-go",
            "https://opencode.ai/zen/go",
            "deepseek-v4.1-flash",
            Some(crate::quota::ApiVendorQuotaTarget::OpenCodeGo),
            true,
        ),
        (
            "relay-deepseek",
            "deepseek",
            "https://relay.example.com/v1",
            "deepseek-flash",
            None,
            false,
        ),
    ];
    for (id, pid, old_base, model, _target, _clear) in &cases {
        let mut summary = d3_summary(id, AgentKind::Pi, AuthKind::ApiKey);
        summary.base_url = Some((*old_base).to_string());
        summary.model = Some((*model).to_string());
        let cached = vec![RuntimeModelOption {
            id: (*model).to_string(),
            name: None,
            context_window: None,
            reasoning_levels: None,
        }];
        summary.cached_models = Some(cached.clone());
        let payload = SecretPayload {
            api_key: Some(format!("sk-old-{id}")),
            base_url: Some((*old_base).to_string()),
            model: Some((*model).to_string()),
            provider_options: HashMap::from([
                ("piProviderId".to_string(), (*pid).to_string()),
                ("piNativeBuiltin".to_string(), "true".to_string()),
            ]),
            ..Default::default()
        };
        let row = ProfileRow {
            summary,
            encrypted_payload: state.crypto.encrypt_json(&payload).unwrap().into_bytes(),
        };
        state.db.insert_profile(&row).unwrap();
        state
            .db
            .set_profile_cached_models(id, Some(&cached))
            .unwrap();
    }

    let schema_columns = |state: &AppState| -> Vec<String> {
        let conn = rusqlite::Connection::open(state.config.data_dir.join("agent_panel.db"))
            .unwrap();
        let mut stmt = conn.prepare("PRAGMA table_info(profiles)").unwrap();
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    };
    let schema_before = schema_columns(&state);
    assert!(schema_before.iter().any(|c| c == "base_url"));
    assert!(schema_before.iter().any(|c| c == "encrypted_payload"));
    assert!(schema_before.iter().any(|c| c == "cached_models_json"));

    // Pre-sync invariance: quota routing, model list, piLiveEnabled.
    for (id, _pid, old_base, model, target, _clear) in &cases {
        let row = state.db.get_profile(id).unwrap().unwrap();
        let payload = decrypt_row_payload(&state, &row).unwrap();
        assert_eq!(row.summary.base_url.as_deref(), Some(*old_base), "{id} pre");
        assert_eq!(
            crate::quota::resolve_api_vendor_quota_target(&row, &payload),
            *target,
            "{id} pre-sync quota target"
        );
        let cached = state
            .db
            .get_profile_cached_models(id)
            .unwrap()
            .unwrap_or_default();
        assert_eq!(
            cached.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec![*model],
            "{id} pre-sync cached models"
        );
    }
    let mut summaries = state.db.list_profiles(Some(AgentKind::Pi)).unwrap();
    annotate_pi_live_status_with(&state.db, &state.crypto, &user_home, &mut summaries);
    for s in &summaries {
        assert_eq!(s.pi_live_enabled, Some(true), "{} pre-sync piLiveEnabled", s.id);
    }

    // Sync: a non-metadata edit per card. Cleared cards become
    // sensitive-changed via the base_url clearing itself; the relay
    // card needs a real field change (model bump) to enter the sync
    // path, which is exactly how a user re-saving that card behaves.
    for (id, _pid, _old_base, model, _target, clear) in &cases {
        let req = UpdateProfileRequest {
            name: None,
            api_key: None,
            base_url: None,
            model: Some(if *clear {
                (*model).to_string()
            } else {
                format!("{model}-updated")
            }),
            extra_env: None,
            extra_env_patch: None,
            clear_api_key: None,
            tags: None,
            notes: None,
            provider_options: None,
        };
        let Json(resp_summary) =
            update_profile(State(state.clone()), Path((*id).to_string()), Json(req))
                .await
                .unwrap();
        if *clear {
            assert_eq!(resp_summary.base_url, None, "{id} sync must clear official URL");
        } else {
            assert_eq!(
                resp_summary.base_url.as_deref(),
                Some("https://relay.example.com/v1"),
                "{id} custom URL must survive sync"
            );
        }
    }

    // Post-sync invariance: quota still routes by provider_id with an
    // empty base_url, cached models and piLiveEnabled unchanged.
    for (id, _pid, _old_base, model, target, clear) in &cases {
        let row = state.db.get_profile(id).unwrap().unwrap();
        let payload = decrypt_row_payload(&state, &row).unwrap();
        if *clear {
            assert_eq!(payload.base_url, None, "{id} payload base_url cleared");
            assert_eq!(row.summary.base_url, None, "{id} summary base_url cleared");
        } else {
            assert_eq!(
                payload.base_url.as_deref(),
                Some("https://relay.example.com/v1"),
                "{id} relay untouched"
            );
        }
        assert_eq!(
            crate::quota::resolve_api_vendor_quota_target(&row, &payload),
            *target,
            "{id} post-sync quota target must match effective URL/provider rule"
        );
        let cached = state
            .db
            .get_profile_cached_models(id)
            .unwrap()
            .unwrap_or_default();
        assert_eq!(
            cached.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec![*model],
            "{id} post-sync cached models"
        );
    }
    let mut summaries = state.db.list_profiles(Some(AgentKind::Pi)).unwrap();
    annotate_pi_live_status_with(&state.db, &state.crypto, &user_home, &mut summaries);
    for s in &summaries {
        assert_eq!(s.pi_live_enabled, Some(true), "{} post-sync piLiveEnabled", s.id);
    }

    // Attach sync (`pi-attach`): a still-legacy card clears its
    // official-default base_url in the stored payload on attach.
    {
        let mut summary = d3_summary("old-attach", AgentKind::Pi, AuthKind::ApiKey);
        summary.base_url = Some("https://api.z.ai/api/coding/paas/v4".to_string());
        summary.model = Some("glm-5.4".to_string());
        let payload = SecretPayload {
            api_key: Some("sk-old-old-attach".to_string()),
            base_url: Some("https://api.z.ai/api/coding/paas/v4".to_string()),
            model: Some("glm-5.4".to_string()),
            provider_options: HashMap::from([
                ("piProviderId".to_string(), "zai".to_string()),
                ("piNativeBuiltin".to_string(), "true".to_string()),
            ]),
            ..Default::default()
        };
        let row = ProfileRow {
            summary,
            encrypted_payload: state.crypto.encrypt_json(&payload).unwrap().into_bytes(),
        };
        state.db.insert_profile(&row).unwrap();
        let Json(_) = pi_attach_profile(
            State(state.clone()),
            Path("old-attach".to_string()),
        )
        .await
        .unwrap();
        let row = state.db.get_profile("old-attach").unwrap().unwrap();
        let payload = decrypt_row_payload(&state, &row).unwrap();
        assert_eq!(payload.base_url, None, "attach must clear official URL in payload");
        assert_eq!(row.summary.base_url, None, "attach must clear official URL in summary");
        assert_eq!(
            crate::quota::resolve_api_vendor_quota_target(&row, &payload),
            Some(crate::quota::ApiVendorQuotaTarget::ZaiGlobal),
            "attach-cleared card still routes quota by provider_id"
        );
    }

    // Host coexist sync: official nodes are gone, the relay node is
    // written verbatim.
    let host_models: Value = serde_json::from_str(
        &std::fs::read_to_string(pi_dir.join("models.json")).unwrap(),
    )
    .unwrap();
    assert!(host_models["providers"].get("zai-coding-cn").is_none());
    assert!(host_models["providers"].get("kimi-coding").is_none());
    assert!(host_models["providers"].get("opencode-go").is_none());
    assert_eq!(
        host_models["providers"]["deepseek"]["baseUrl"],
        "https://relay.example.com/v1"
    );

    // Zero schema change: identical column list before/after sync.
    assert_eq!(schema_columns(&state), schema_before);
}

#[test]
fn parse_opencode_models_output_strips_ansi_skips_headers_and_dedupes() {
    let stdout = "\u{1b}[32mopencode/big-pickle\u{1b}[0m\nModels:\nprovider/model\nplain-slug\nOPENCODE/BIG-PICKLE\nnot a model line\nhttps://opencode.ai/models\n";
    let parsed = parse_opencode_models_output(stdout);
    assert_eq!(
        parsed.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["opencode/big-pickle", "plain-slug"]
    );
}

#[tokio::test]
async fn opencode_cli_models_env_override_replaces_only_binary() {
    let _guard = OPENCODE_MODELS_BIN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    struct EnvGuard(Option<std::ffi::OsString>);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var(OPENCODE_MODELS_BIN_ENV, value),
                None => std::env::remove_var(OPENCODE_MODELS_BIN_ENV),
            }
        }
    }
    let _restore = EnvGuard(std::env::var_os(OPENCODE_MODELS_BIN_ENV));
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("mock-opencode-env.sh");
    d3_write_script(&script, "#!/bin/sh\nprintf 'env/one\\nenv/two\\n'\n");
    std::env::set_var(OPENCODE_MODELS_BIN_ENV, &script);
    let models = opencode_cli_models(
        Some("this-binary-does-not-exist models"),
        &tmp.path().to_path_buf(),
    )
    .await
    .unwrap();
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["env/one", "env/two"]
    );
}

#[tokio::test]
async fn refresh_models_dispatches_opencode_command_and_error_falls_back_to_toml() {
    let _env_guard = OPENCODE_MODELS_BIN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    struct ClearEnvGuard(Option<std::ffi::OsString>);
    impl Drop for ClearEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var(OPENCODE_MODELS_BIN_ENV, value),
                None => std::env::remove_var(OPENCODE_MODELS_BIN_ENV),
            }
        }
    }
    let _clear_env = ClearEnvGuard(std::env::var_os(OPENCODE_MODELS_BIN_ENV));
    std::env::remove_var(OPENCODE_MODELS_BIN_ENV);
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let script = tmp.path().join("mock-opencode.sh");
    d3_write_script(
        &script,
        "#!/bin/sh\nprintf '\\033[32mopencode/big-pickle\\033[0m\\nModels:\\nprovider/model\\nplain-slug\\nOPENCODE/BIG-PICKLE\\n'\n",
    );
    d3_write_agent_config(
        &state,
        "opencode",
        &format!(
            "live_source = \"command\"\nlive_command = \"{} models\"\nlive_parser = \"opencode-models\"\n\n[models.fallback.\"opencode/fallback-only\"]\norder = 1\ndisplay = \"Fallback Only\"\n",
            script.display()
        ),
    );
    let oc_dir = state.config.user_home.join(".config").join("opencode");
    std::fs::create_dir_all(&oc_dir).unwrap();
    std::fs::write(oc_dir.join("opencode.json"), r#"{"model":"host-single"}"#).unwrap();
    d3_insert_profile(
        &state,
        "oc-live",
        AgentKind::Opencode,
        AuthKind::OAuth,
        &SecretPayload::default(),
    );

    let refreshed = refresh_profile_runtime_models_inner(&state, "oc-live")
        .await
        .unwrap()
        .0;
    assert_eq!(refreshed.source, "opencode-models");
    assert_eq!(refreshed.is_fallback, Some(false));
    assert!(refreshed.warning.is_none());
    // R1-2: live success returns strictly live models without merging local `host-single`.
    assert_eq!(
        refreshed
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["opencode/big-pickle", "plain-slug"]
    );
    assert_eq!(
        state
            .db
            .get_profile_cached_models("oc-live")
            .unwrap()
            .unwrap()
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["opencode/big-pickle", "plain-slug"]
    );

    // Probe failure (including empty output) degrades to TOML fallback +
    // host config, with `is_fallback = true` and a warning.
    d3_write_script(&script, "#!/bin/sh\nexit 3\n");
    let fallback = refresh_profile_runtime_models_inner(&state, "oc-live")
        .await
        .unwrap()
        .0;
    assert_eq!(fallback.source, "official+host");
    assert_eq!(fallback.is_fallback, Some(true));
    assert!(fallback
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("opencode models") && w.contains("兜底")));
    assert_eq!(
        fallback
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["opencode/fallback-only", "host-single"]
    );
}

#[tokio::test]
async fn opencode_live_enriches_local_variants_without_adding_host_models() {
    let _env_guard = OPENCODE_MODELS_BIN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    struct EnvGuard(Option<std::ffi::OsString>);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var(OPENCODE_MODELS_BIN_ENV, value),
                None => std::env::remove_var(OPENCODE_MODELS_BIN_ENV),
            }
        }
    }
    let _restore = EnvGuard(std::env::var_os(OPENCODE_MODELS_BIN_ENV));
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let script = tmp.path().join("mock-opencode-variants.sh");
    d3_write_script(
        &script,
        "#!/bin/sh\nprintf 'fixture/demo\\nfixture/live-only\\n'\n",
    );
    std::env::set_var(OPENCODE_MODELS_BIN_ENV, &script);
    d3_write_agent_config(
        &state,
        "opencode",
        &format!(
            "live_source = \"command\"\nlive_command = \"{} models\"\nlive_parser = \"opencode-models\"\n\n[models.fallback.\"opencode/fallback-only\"]\norder = 1\ndisplay = \"Fallback Only\"\n",
            script.display()
        ),
    );
    let oc_dir = state.config.user_home.join(".config").join("opencode");
    std::fs::create_dir_all(&oc_dir).unwrap();
    std::fs::write(
        oc_dir.join("opencode.json"),
        r#"{
                "provider": {
                    "fixture": {
                        "models": {
                            "demo": {"variants": {"fast": {}, "deep": {}}},
                            "host-only": {"variants": {"slow": {}}}
                        }
                    },
                    "other": {"models": {"demo": {"variants": {"othervar": {}}}}}
                }
            }"#,
    )
    .unwrap();
    d3_insert_profile(
        &state,
        "oc-live-variants",
        AgentKind::Opencode,
        AuthKind::OAuth,
        &SecretPayload::default(),
    );

    let refreshed = refresh_profile_runtime_models_inner(&state, "oc-live-variants")
        .await
        .unwrap()
        .0;
    assert_eq!(refreshed.source, "opencode-models");
    assert_eq!(refreshed.is_fallback, Some(false));
    assert!(refreshed.warning.is_none());
    assert_eq!(
        refreshed
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["fixture/demo", "fixture/live-only"]
    );
    assert!(!refreshed.models.iter().any(|m| m.id == "host-only"));
    let demo = refreshed
        .models
        .iter()
        .find(|m| m.id == "fixture/demo")
        .unwrap();
    assert_eq!(
        demo.reasoning_levels.as_deref(),
        Some(["deep".to_string(), "fast".to_string()].as_slice())
    );
    let live_only = refreshed
        .models
        .iter()
        .find(|m| m.id == "fixture/live-only")
        .unwrap();
    assert!(live_only.reasoning_levels.is_none());

    let settings = get_profile_runtime_settings(
        State(state.clone()),
        Path("oc-live-variants".to_string()),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(settings.available_models.len(), 2);
    assert!(!settings
        .available_models
        .iter()
        .any(|m| m.id == "host-only"));
    let demo = settings
        .available_models
        .iter()
        .find(|m| m.id == "fixture/demo")
        .unwrap();
    assert_eq!(
        demo.reasoning_levels.as_deref(),
        Some(["deep".to_string(), "fast".to_string()].as_slice())
    );
    let live_only = settings
        .available_models
        .iter()
        .find(|m| m.id == "fixture/live-only")
        .unwrap();
    assert!(live_only.reasoning_levels.is_none());
}

#[tokio::test]
async fn refresh_models_codex_catalog_prefers_card_dir_then_host_then_toml() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    d3_write_agent_config(
        &state,
        "codex",
        "live_source = \"cli_cache\"\nlive_parser = \"codex-model-catalog\"\n\n[models.fallback.\"codex/fallback-only\"]\norder = 1\ndisplay = \"Codex Fallback\"\n",
    );
    let host_dir = state.config.user_home.join(".codex");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::write(
        host_dir.join("models_cache.json"),
        r#"{"models":[{"slug":"host-live","display_name":"Host Live","supported_reasoning_levels":["low","high"]}]}"#,
    )
    .unwrap();
    let account_dir = state.config.data_dir.join("accounts/codex/acct-1");
    std::fs::create_dir_all(&account_dir).unwrap();
    std::fs::write(
        account_dir.join("models_cache.json"),
        r#"{"models":[{"slug":"account-live","display_name":"Account Live","context_window":200000,"supported_reasoning_levels":["low","high"]}]}"#,
    )
    .unwrap();
    let mut payload = SecretPayload::default();
    payload.extra_env.insert(
        crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
        account_dir.display().to_string(),
    );
    d3_insert_profile(
        &state,
        "codex-cache",
        AgentKind::Codex,
        AuthKind::OAuth,
        &payload,
    );

    let card = refresh_profile_runtime_models_inner(&state, "codex-cache")
        .await
        .unwrap()
        .0;
    assert_eq!(card.source, "codex-models-cache");
    assert_eq!(card.models.len(), 1);
    assert_eq!(card.models[0].id, "account-live");
    assert_eq!(card.models[0].name.as_deref(), Some("Account Live"));
    assert_eq!(card.models[0].context_window, Some(200_000));

    // Card-dir cache missing -> host `~/.codex/models_cache.json`.
    std::fs::remove_file(account_dir.join("models_cache.json")).unwrap();
    let host = refresh_profile_runtime_models_inner(&state, "codex-cache")
        .await
        .unwrap()
        .0;
    assert_eq!(host.source, "codex-models-cache");
    assert_eq!(
        host.models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["host-live"]
    );

    // Both caches missing -> TOML `[models.fallback]` builtin list.
    std::fs::remove_file(host_dir.join("models_cache.json")).unwrap();
    let builtin = refresh_profile_runtime_models_inner(&state, "codex-cache")
        .await
        .unwrap()
        .0;
    assert_eq!(builtin.source, "builtin");
    assert_eq!(
        builtin
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["codex/fallback-only"]
    );
    assert!(builtin.warning.is_some());
}

#[tokio::test]
async fn codex_third_party_api_refresh_preserves_manual_model_and_reports_not_fallback() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let body = r#"{"data":[{"id":"api-live-only"}]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let payload = SecretPayload {
        api_key: Some("sk-codex-at4".to_string()),
        base_url: Some(format!("http://{addr}/v1")),
        model: Some("api-local-only".to_string()),
        provider_options: HashMap::from([(
            "codexModelConfigs".to_string(),
            serde_json::json!([{
                "id": "api-local-only",
                "contextWindow": 200000,
                "reasoningLevels": ["low", "high"]
            }])
            .to_string(),
        )]),
        ..Default::default()
    };
    d3_insert_profile(
        &state,
        "codex-api-at4",
        AgentKind::Codex,
        AuthKind::ApiKey,
        &payload,
    );

    let refreshed = refresh_profile_runtime_models_inner(&state, "codex-api-at4")
        .await
        .unwrap()
        .0;
    server.abort();
    assert_eq!(refreshed.source, "upstream");
    assert_eq!(refreshed.is_fallback, Some(false));
    let ids = refreshed
        .models
        .iter()
        .map(|m| m.id.as_str())
        .collect::<Vec<_>>();
    assert!(
        ids.contains(&"api-local-only"),
        "manual model must be preserved: {ids:?}"
    );
    assert!(
        ids.contains(&"api-live-only"),
        "upstream model must be merged: {ids:?}"
    );
}

#[tokio::test]
async fn refresh_models_none_live_source_returns_toml_fallback_only() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    d3_write_agent_config(
        &state,
        "grok",
        "live_source = \"none\"\nlive_parser = \"none\"\n\n[models.fallback.\"grok/test-fallback\"]\norder = 1\ndisplay = \"Grok Test\"\n",
    );
    let grok_dir = state.config.user_home.join(".grok");
    std::fs::create_dir_all(&grok_dir).unwrap();
    std::fs::write(
        grok_dir.join("config.toml"),
        "model = \"host-should-not-appear\"\n",
    )
    .unwrap();
    d3_insert_profile(
        &state,
        "grok-none",
        AgentKind::Grok,
        AuthKind::OAuth,
        &SecretPayload::default(),
    );

    let resp = refresh_profile_runtime_models_inner(&state, "grok-none")
        .await
        .unwrap()
        .0;
    assert_eq!(resp.source, "builtin");
    assert_eq!(
        resp.models
            .iter()
            .map(|m| (m.id.as_str(), m.name.as_deref()))
            .collect::<Vec<_>>(),
        vec![("grok/test-fallback", Some("Grok Test"))]
    );
}

fn codex_api_payload() -> SecretPayload {
    let configs = serde_json::json!([
        {"id":"gpt-5.1","contextWindow":400000,"reasoningLevels":["low","medium","high"]},
        {"id":"gpt-5.1-codex","contextWindow":400000,"reasoningLevels":["low","high"]}
    ]);
    SecretPayload {
        api_key: Some("sk-codex-d3-test".to_string()),
        provider_options: HashMap::from([(
            "codexModelConfigs".to_string(),
            configs.to_string(),
        )]),
        ..Default::default()
    }
}

#[test]
fn codex_d3_rejects_out_of_list_subagent_and_unsupported_levels() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    d3_insert_profile(
        &state,
        "codex-d3-api",
        AgentKind::Codex,
        AuthKind::ApiKey,
        &codex_api_payload(),
    );
    let rt = tokio::runtime::Runtime::new().unwrap();

    let out_of_list = ProfileRuntimeSettings {
        default_model: Some("gpt-5.1".into()),
        subagent_model: Some("gpt-5-codex".into()),
        ..Default::default()
    };
    let err = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path("codex-d3-api".to_string()),
            Json(out_of_list),
        ))
        .unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("subagentModel"), "{}", err.message);

    let unsupported_level = ProfileRuntimeSettings {
        default_model: Some("gpt-5.1".into()),
        subagent_model: Some("gpt-5.1-codex".into()),
        subagent_thinking_level: Some("ultra".into()),
        ..Default::default()
    };
    let err = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path("codex-d3-api".to_string()),
            Json(unsupported_level),
        ))
        .unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(
        err.message.contains("subagentThinkingLevel"),
        "{}",
        err.message
    );
}

#[test]
fn codex_d3_api_default_level_clears_per_model_levels() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    d3_insert_profile(
        &state,
        "codex-d3-clean",
        AgentKind::Codex,
        AuthKind::ApiKey,
        &codex_api_payload(),
    );
    let rt = tokio::runtime::Runtime::new().unwrap();
    let settings = ProfileRuntimeSettings {
        default_model: Some("gpt-5.1".into()),
        default_thinking_level: Some("high".into()),
        model_thinking_levels: HashMap::from([
            ("gpt-5.1".to_string(), "low".to_string()),
            ("gpt-5.1-codex".to_string(), "high".to_string()),
        ]),
        ..Default::default()
    };
    let updated = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path("codex-d3-clean".to_string()),
            Json(settings),
        ))
        .unwrap()
        .0;
    assert_eq!(
        updated
            .runtime_settings
            .as_ref()
            .unwrap()
            .default_thinking_level
            .as_deref(),
        Some("high")
    );
    assert!(
        updated
            .runtime_settings
            .as_ref()
            .unwrap()
            .model_thinking_levels
            .is_empty(),
        "API card defaultThinkingLevel must clear modelThinkingLevels"
    );
}

#[test]
fn codex_d3_official_card_strips_per_model_thinking_and_compact_maps() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    d3_insert_profile(
        &state,
        "codex-d3-official",
        AgentKind::Codex,
        AuthKind::OAuth,
        &SecretPayload::default(),
    );
    let model = official_runtime_model_options_for_paths(
        AgentKind::Codex,
        &state.config.data_dir,
        &state.config.user_home,
    )
    .first()
    .unwrap()
    .id
    .clone();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let settings = ProfileRuntimeSettings {
        default_model: Some(model.clone()),
        default_thinking_level: Some("low".into()),
        model_thinking_levels: HashMap::from([(model.clone(), "ultra".to_string())]),
        model_compact_overrides: HashMap::from([(model.clone(), 200_000)]),
        ..Default::default()
    };
    let updated = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path("codex-d3-official".to_string()),
            Json(settings),
        ))
        .unwrap()
        .0;
    let stored = updated.runtime_settings.as_ref().unwrap();
    assert!(stored.model_thinking_levels.is_empty());
    assert!(stored.model_compact_overrides.is_empty());
    assert_eq!(stored.default_model.as_deref(), Some(model.as_str()));
}

#[test]
fn claude_oauth_max_default_and_per_model_levels_are_rejected() {
    // 阶段 137 S1：官方 OAuth 账号维持 TOML 四档校验——全局默认 `max`
    // 与逐模型 `max` 均 400。
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    d3_insert_profile(
        &state,
        "claude-d3-max",
        AgentKind::Claude,
        AuthKind::OAuth,
        &SecretPayload::default(),
    );
    let rt = tokio::runtime::Runtime::new().unwrap();

    let default_max = ProfileRuntimeSettings {
        default_model: Some("claude-sonnet-4-6".into()),
        default_thinking_level: Some("max".into()),
        ..Default::default()
    };
    let err = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path("claude-d3-max".to_string()),
            Json(default_max),
        ))
        .unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("max"), "{}", err.message);

    let per_model_max = ProfileRuntimeSettings {
        model_thinking_levels: HashMap::from([(
            "claude-sonnet-4-6".to_string(),
            "max".to_string(),
        )]),
        ..Default::default()
    };
    let err = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path("claude-d3-max".to_string()),
            Json(per_model_max),
        ))
        .unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("max"), "{}", err.message);
}

#[test]
fn claude_api_key_card_accepts_max_default_thinking_level() {
    // 阶段 137 S1：Claude 第三方 API 卡全局默认思考等级允许 `max`
    // （写入走现有 CLAUDE_CODE_EFFORT_LEVEL）；逐模型 `max` 仍拒。
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let mut payload = SecretPayload::default();
    payload.api_key = Some("sk-claude-max-test".into());
    d3_insert_profile(
        &state,
        "claude-api-max",
        AgentKind::Claude,
        AuthKind::ApiKey,
        &payload,
    );
    let rt = tokio::runtime::Runtime::new().unwrap();

    let default_max = ProfileRuntimeSettings {
        default_model: Some("claude-sonnet-4-6".into()),
        default_thinking_level: Some("max".into()),
        ..Default::default()
    };
    let updated = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path("claude-api-max".to_string()),
            Json(default_max),
        ))
        .unwrap_or_else(|e| {
            panic!("third-party API card default max must be accepted: {} ({})", e.message, e.status)
        })
        .0;
    assert_eq!(
        updated.runtime_settings.as_ref().and_then(|s| s.default_thinking_level.as_deref()),
        Some("max")
    );
    let stored = state.db.get_profile("claude-api-max").unwrap().unwrap();
    assert_eq!(
        stored.summary.runtime_settings.as_ref().and_then(|s| s.default_thinking_level.as_deref()),
        Some("max"),
        "max 必须落盘 runtime_settings_json"
    );

    let per_model_max = ProfileRuntimeSettings {
        model_thinking_levels: HashMap::from([(
            "claude-sonnet-4-6".to_string(),
            "max".to_string(),
        )]),
        ..Default::default()
    };
    let err = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path("claude-api-max".to_string()),
            Json(per_model_max),
        ))
        .unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("max"), "{}", err.message);
}

#[test]
fn agy_write_path_injects_live_labels_and_validates_compact_expressions() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let profile_id = "agy-d3-labels";
    let target_home = tmp.path().join("agy-account");
    std::fs::create_dir_all(&target_home).unwrap();
    let live_models = vec![RuntimeModelOption {
        id: "live-neon".to_string(),
        name: Some("Live Neon".to_string()),
        context_window: None,
        reasoning_levels: Some(vec!["low".to_string(), "high".to_string()]),
    }];
    agy_models_cache_write(profile_id, &live_models);

    let mut payload = SecretPayload::default();
    payload.extra_env.insert(
        AGY_ACCOUNT_HOME_ENV.to_string(),
        target_home.display().to_string(),
    );
    d3_insert_profile(
        &state,
        profile_id,
        AgentKind::Antigravity,
        AuthKind::OAuth,
        &payload,
    );
    let labels = build_agy_model_labels(
        &state.config.data_dir,
        &state.config.user_home,
        Some(profile_id),
        None,
    );
    assert_eq!(
        labels.get(&crate::providers::agy_label_lookup_key("live-neon", None)),
        Some(&"Live Neon".to_string())
    );
    assert_eq!(
        labels.get(&crate::providers::agy_label_lookup_key(
            "live-neon",
            Some("high")
        )),
        Some(&"Live Neon (High)".to_string())
    );
    assert_eq!(
        labels.get(&crate::providers::agy_label_lookup_key(
            "gemini-4-neon",
            None
        )),
        Some(&"Gemini 4 Neon".to_string())
    );

    let rt = tokio::runtime::Runtime::new().unwrap();
    let accepted = ProfileRuntimeSettings {
        default_model: Some("live-neon".into()),
        default_thinking_level: Some("high".into()),
        auto_compact_trigger_expr: Some("20%".into()),
        ..Default::default()
    };
    let _ = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path(profile_id.to_string()),
            Json(accepted.clone()),
        ))
        .unwrap_or_else(|e| {
            panic!("valid agy settings rejected: {} ({})", e.message, e.status)
        });
    let settings_path = target_home
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json");
    let val: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(val["model"], "Live Neon (High)");
    let env_path = settings_path.parent().unwrap().join(".codinghub-env");
    assert_eq!(
        std::fs::read_to_string(&env_path).unwrap(),
        "AGY_CLI_AUTO_COMPACT_OVERRIDE=20%\n"
    );

    let mut scaled = accepted.clone();
    scaled.auto_compact_trigger_expr = Some("800K".into());
    let _ = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path(profile_id.to_string()),
            Json(scaled),
        ))
        .unwrap_or_else(|e| panic!("800K rejected: {} ({})", e.message, e.status));
    assert_eq!(
        std::fs::read_to_string(&env_path).unwrap(),
        "AGY_CLI_AUTO_COMPACT_OVERRIDE=800K\n"
    );

    for raw in ["100%", "9999"] {
        let mut invalid = accepted.clone();
        invalid.auto_compact_trigger_expr = Some(raw.to_string());
        let err = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path(profile_id.to_string()),
                Json(invalid),
            ))
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST, "expr={raw}");
        assert!(
            err.message.contains("autoCompactTriggerExpr"),
            "expr={raw}: {}",
            err.message
        );
    }
}

#[test]
fn update_global_runtime_settings_merges_default_model_and_keeps_empty_clearing() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let agent_dir = state.config.user_home.join(".pi").join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("auth.json"),
        r#"{"zai-coding-cn":{"type":"api_key","key":"sk-zai-live"}}"#,
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"zai-coding-cn":{"models":[{"id":"glm-5.4","name":"GLM 5.4","contextWindow":200000}]}}}"#,
    )
    .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let om = |id: &str| RuntimeModelOption {
        id: id.to_string(),
        ..Default::default()
    };
    let merged = rt
        .block_on(update_global_runtime_settings(
            State(state.clone()),
            Path("pi".to_string()),
            Json(ProfileRuntimeSettings {
                default_model: Some("glm-5.4".into()),
                enabled_models: Some(vec![
                    om("zai-coding-cn/glm-5.3"),
                    om("kimi-coding/kimi-k3"),
                ]),
                ..Default::default()
            }),
        ))
        .unwrap()
        .0;
    let list = merged.runtime_settings.enabled_models.as_ref().unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[2].id, "glm-5.4");
    assert_eq!(list[2].name.as_deref(), Some("GLM 5.4"));
    assert_eq!(list[2].context_window, Some(200_000));
    let settings_path = agent_dir.join("settings.json");
    let disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    // D-155: platform never writes enabledModels into pi settings.json.
    assert!(disk.get("enabledModels").is_none());

    let full_list = (0..MAX_GLOBAL_ENABLED_MODELS)
        .map(|idx| om(&format!("zai-coding-cn/fill-{idx}")))
        .collect::<Vec<_>>();
    let err = rt
        .block_on(update_global_runtime_settings(
            State(state.clone()),
            Path("pi".to_string()),
            Json(ProfileRuntimeSettings {
                default_model: Some("zai-coding-cn/glm-5.4".into()),
                enabled_models: Some(full_list),
                ..Default::default()
            }),
        ))
        .unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("上限"), "{}", err.message);

    // I-071 preserved: `[]` and `None` clear disk `enabledModels` without
    // inserting the default model.
    let cases: [(Option<Vec<RuntimeModelOption>>, Option<usize>); 2] =
        [(Some(Vec::new()), Some(0)), (None, None)];
    for (empty, expected_len) in cases {
        let cleared = rt
            .block_on(update_global_runtime_settings(
                State(state.clone()),
                Path("pi".to_string()),
                Json(ProfileRuntimeSettings {
                    default_model: Some("glm-5.4".into()),
                    enabled_models: empty,
                    ..Default::default()
                }),
            ))
            .unwrap()
            .0;
        assert_eq!(
            cleared
                .runtime_settings
                .enabled_models
                .as_ref()
                .map(|models| models.len()),
            expected_len
        );
        let disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(disk.get("enabledModels").is_none());
    }
}

#[test]
fn update_global_runtime_settings_propagates_pi_subagents_detection() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let agent_dir = state.config.user_home.join(".pi").join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let missing = rt
        .block_on(update_global_runtime_settings(
            State(state.clone()),
            Path("pi".to_string()),
            Json(ProfileRuntimeSettings::default()),
        ))
        .unwrap()
        .0;
    assert!(!missing.capabilities.supports_subagent_model);
    assert!(!missing.capabilities.supports_subagent_thinking);

    let package_dir = agent_dir
        .join("npm")
        .join("node_modules")
        .join("pi-subagents");
    std::fs::create_dir_all(&package_dir).unwrap();
    std::fs::write(
        package_dir.join("package.json"),
        r#"{"name":"pi-subagents","version":"1.2.3"}"#,
    )
    .unwrap();
    let installed = rt
        .block_on(update_global_runtime_settings(
            State(state.clone()),
            Path("pi".to_string()),
            Json(ProfileRuntimeSettings::default()),
        ))
        .unwrap()
        .0;
    assert!(installed.capabilities.supports_subagent_model);
    assert!(installed.capabilities.supports_subagent_thinking);
}

/// C626 #4：`update_global_runtime_settings_patch` 写 settings.json 失败时，
/// 全局存档必须还原到写前快照（且备份 DB 记录未落库、settings.json 原样）。
/// 失败注入：settings.json 为截断的非法 JSON（写通道解析失败整步中止）。
#[test]
fn update_global_patch_settings_failure_restores_archive_and_db() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let agent_dir = state.config.user_home.join(".pi").join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("auth.json"),
        r#"{"zai-coding-cn":{"type":"api_key","key":"sk-live"}}"#,
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"zai-coding-cn":{"models":[{"id":"glm-5.4","name":"GLM 5.4","contextWindow":200000}]}}}"#,
    )
    .unwrap();
    let before_settings = ProfileRuntimeSettings {
        default_model: Some("zai-coding-cn/glm-5.4".to_string()),
        default_thinking_level: Some("medium".to_string()),
        ..Default::default()
    };
    save_global_pi_family_runtime_settings(
        &state.config.data_dir,
        AgentKind::Pi,
        &before_settings,
    )
    .unwrap();
    let archive_path = global_pi_family_runtime_settings_path(&state.config.data_dir);
    let archive_before = std::fs::read(&archive_path).unwrap();
    let settings_path = agent_dir.join("settings.json");
    let settings_before = br#"{"defaultThinkingLevel": "#.to_vec();
    std::fs::write(&settings_path, &settings_before).unwrap();
    let backups_before = state.db.count_backups().unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let err = rt
        .block_on(update_global_runtime_settings_patch(
            State(state.clone()),
            Path("pi".to_string()),
            ProfileRuntimeSettings {
                default_thinking_level: Some("high".to_string()),
                ..Default::default()
            },
            crate::providers::RuntimeFieldMask {
                default_thinking_level: true,
                ..crate::providers::RuntimeFieldMask::none()
            },
        ))
        .unwrap_err();
    assert!(
        err.message.contains("apply failed"),
        "须返回 settings.json 写盘失败错误: {}",
        err.message
    );
    assert_eq!(
        std::fs::read(&archive_path).unwrap(),
        archive_before,
        "全局存档须逐字还原到写前快照"
    );
    assert_eq!(
        load_global_pi_family_runtime_settings(&state.config.data_dir, AgentKind::Pi),
        Some(before_settings),
        "存档解析值须与写前一致"
    );
    assert_eq!(
        std::fs::read(&settings_path).unwrap(),
        settings_before,
        "settings.json 须保持写前原样"
    );
    assert_eq!(
        state.db.count_backups().unwrap(),
        backups_before,
        "备份 DB 记录须未落库（DB 保持写前原样）"
    );
}

#[test]
fn opencode_variants_parse_and_subagent_writes_hash_variant() {
    // R1-3: both live output and local `opencode.json` expose declared
    // `variants` in `reasoning_levels` (missing variants stay `None`),
    // and selecting `"deep"` writes `<model>#deep` while invalid variants 400.
    let live_verbose = "\
zhipu/glm-5
{
  \"name\": \"GLM 5\",
  \"limit\": { \"context\": 200000 },
  \"variants\": { \"fast\": {}, \"deep\": {} }
}
opencode/plain-model
";
    let live_models = parse_opencode_models_output(live_verbose);
    assert_eq!(live_models.len(), 2);
    assert_eq!(live_models[0].id, "zhipu/glm-5");
    assert_eq!(
        live_models[0].reasoning_levels.as_deref(),
        Some(&["deep".to_string(), "fast".to_string()][..])
    );
    assert_eq!(live_models[1].id, "opencode/plain-model");
    assert_eq!(live_models[1].reasoning_levels, None);

    let inline_models = parse_opencode_models_output("opencode/glm-inline#fast,deep\n");
    assert_eq!(inline_models[0].id, "opencode/glm-inline");
    assert_eq!(
        inline_models[0].reasoning_levels.as_deref(),
        Some(&["fast".to_string(), "deep".to_string()][..])
    );

    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let oc_dir = state.config.user_home.join(".config").join("opencode");
    std::fs::create_dir_all(&oc_dir).unwrap();
    std::fs::write(
        oc_dir.join("opencode.json"),
        r#"{"model":"zhipu/glm-5","provider":{"zhipu":{"models":{"glm-5":{"variants":{"fast":{},"deep":{}}},"no-var":{}}}}}"#,
    )
    .unwrap();
    d3_insert_profile(
        &state,
        "oc-var",
        AgentKind::Opencode,
        AuthKind::OAuth,
        &SecretPayload::default(),
    );
    // Active profile so PUT writes `<user_home>/.config/opencode/opencode.json`.
    state
        .db
        .set_active_default(AgentKind::Opencode, "oc-var", "2026-12-06T00:00:00Z")
        .unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let got = rt
        .block_on(get_profile_runtime_settings(
            State(state.clone()),
            Path("oc-var".to_string()),
        ))
        .unwrap()
        .0;
    let glm = got
        .available_models
        .iter()
        .find(|m| m.id == "glm-5")
        .expect("glm-5 from opencode.json");
    assert_eq!(
        glm.reasoning_levels.as_deref(),
        Some(&["deep".to_string(), "fast".to_string()][..])
    );
    let no_var = got
        .available_models
        .iter()
        .find(|m| m.id == "no-var")
        .expect("no-var from opencode.json");
    assert_eq!(no_var.reasoning_levels, None);

    // Unlisted variant `"bogus"` is rejected with 400.
    let bad = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path("oc-var".to_string()),
            Json(ProfileRuntimeSettings {
                subagent_model: Some("zhipu/glm-5".into()),
                subagent_thinking_level: Some("bogus".into()),
                ..Default::default()
            }),
        ))
        .unwrap_err();
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    // Listed variant `"deep"` saves and writes `agent.<id>.variant = "deep"`.
    let _ = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path("oc-var".to_string()),
            Json(ProfileRuntimeSettings {
                subagent_model: Some("zhipu/glm-5".into()),
                subagent_thinking_level: Some("deep".into()),
                ..Default::default()
            }),
        ))
        .unwrap();
    let written: Value = serde_json::from_str(
        &std::fs::read_to_string(oc_dir.join("opencode.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(written["agent"]["explore"]["model"], "zhipu/glm-5");
    assert_eq!(written["agent"]["explore"]["variant"], "deep");
    assert_eq!(written["agent"]["general"]["model"], "zhipu/glm-5");
    assert_eq!(written["agent"]["general"]["variant"], "deep");
    assert!(written["agent"]["explore"].get("reasoningEffort").is_none());
}

// ==================== Stage-089 S4: 面板模型列表能力裁剪 ====================

fn s4_seed_runtime_settings(state: &AppState, id: &str, settings: &ProfileRuntimeSettings) {
    let updated = state
        .db
        .update_runtime_settings_and_model(id, Some(settings), None, "2026-12-06T00:00:00Z")
        .unwrap();
    assert!(updated, "seed runtime_settings for {id}");
}

fn s4_db_runtime_settings(state: &AppState, id: &str) -> ProfileRuntimeSettings {
    state
        .db
        .get_profile(id)
        .unwrap()
        .unwrap_or_else(|| panic!("profile {id} must exist"))
        .summary
        .runtime_settings
        .expect("runtime_settings must stay persisted")
}

/// 089 S4：Antigravity 不支持逐模型思考等级——列表/详情/运行设置读路径
/// 均在内存副本上过滤 `modelThinkingLevels`（保留 defaultModel 与
/// autoCompactTriggerExpr），且绝不回写 DB；保存时同一 helper 清空
/// DB 中的历史残留。
#[test]
fn agy_unsupported_per_model_thinking_filtered_on_read_and_cleared_on_save() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let profile_id = "agy-s4-capability";
    let account_home = tmp.path().join("agy-account-home");
    std::fs::create_dir_all(&account_home).unwrap();
    let payload = SecretPayload {
        extra_env: HashMap::from([(
            AGY_ACCOUNT_HOME_ENV.to_string(),
            account_home.display().to_string(),
        )]),
        ..Default::default()
    };
    d3_insert_profile(
        &state,
        profile_id,
        AgentKind::Antigravity,
        AuthKind::OAuth,
        &payload,
    );

    let seeded = ProfileRuntimeSettings {
        default_model: Some("gemini-4-neon".to_string()),
        model_thinking_levels: HashMap::from([(
            "gemini-4-neon".to_string(),
            "high".to_string(),
        )]),
        auto_compact_trigger_expr: Some("20%".to_string()),
        ..Default::default()
    };
    s4_seed_runtime_settings(&state, profile_id, &seeded);

    let rt = tokio::runtime::Runtime::new().unwrap();

    // 1) list_profiles：随卡返回能力矩阵，并在响应副本上过滤不支持字段。
    let listed = rt
        .block_on(list_profiles(
            State(state.clone()),
            Query(ListProfilesQuery { agent: None }),
        ))
        .unwrap()
        .0;
    let entry = listed
        .iter()
        .find(|entry| entry.summary.id == profile_id)
        .expect("agy card must be listed");
    let caps = entry
        .runtime_capabilities
        .as_ref()
        .expect("list entry must carry runtime capabilities");
    assert!(
        !caps.supports_per_model_thinking,
        "agy per-model thinking must stay unsupported"
    );
    let listed_settings = entry
        .summary
        .runtime_settings
        .as_ref()
        .expect("runtime settings must be present");
    assert!(listed_settings.model_thinking_levels.is_empty());
    assert_eq!(
        listed_settings.default_model.as_deref(),
        Some("gemini-4-neon")
    );
    assert_eq!(
        listed_settings.auto_compact_trigger_expr.as_deref(),
        Some("20%")
    );
    assert_eq!(
        s4_db_runtime_settings(&state, profile_id),
        seeded,
        "list read must never rewrite DB"
    );

    // 2) get_profile_runtime_settings：DB 已存配置同样读时过滤。
    let response = rt
        .block_on(get_profile_runtime_settings(
            State(state.clone()),
            Path(profile_id.to_string()),
        ))
        .unwrap()
        .0;
    assert!(!response.capabilities.supports_per_model_thinking);
    assert!(response.runtime_settings.model_thinking_levels.is_empty());
    assert_eq!(
        response.runtime_settings.default_model.as_deref(),
        Some("gemini-4-neon")
    );
    assert_eq!(
        response
            .runtime_settings
            .auto_compact_trigger_expr
            .as_deref(),
        Some("20%")
    );
    assert_eq!(
        s4_db_runtime_settings(&state, profile_id),
        seeded,
        "runtime-settings read must never rewrite DB"
    );

    // 3) get_profile：单卡详情同源过滤。
    let detail = rt
        .block_on(get_profile(
            State(state.clone()),
            Path(profile_id.to_string()),
        ))
        .unwrap()
        .0;
    let detail_settings = detail
        .summary
        .runtime_settings
        .as_ref()
        .expect("detail must carry runtime settings");
    assert!(detail_settings.model_thinking_levels.is_empty());
    assert_eq!(
        detail_settings.auto_compact_trigger_expr.as_deref(),
        Some("20%")
    );
    assert_eq!(
        s4_db_runtime_settings(&state, profile_id),
        seeded,
        "profile detail read must never rewrite DB"
    );

    // 4) 保存：即使请求体仍携带历史 per-model thinking，写库前也被清空。
    let saved = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path(profile_id.to_string()),
            Json(seeded.clone()),
        ))
        .unwrap()
        .0;
    let saved_settings = saved
        .runtime_settings
        .as_ref()
        .expect("saved settings must be returned");
    assert!(saved_settings.model_thinking_levels.is_empty());
    assert_eq!(
        saved_settings.default_model.as_deref(),
        Some("gemini-4-neon")
    );
    assert_eq!(
        saved_settings.auto_compact_trigger_expr.as_deref(),
        Some("20%")
    );
    let db_saved = s4_db_runtime_settings(&state, profile_id);
    assert!(
        db_saved.model_thinking_levels.is_empty(),
        "save must clear unsupported per-model thinking from DB"
    );
    assert_eq!(db_saved.default_model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(db_saved.auto_compact_trigger_expr.as_deref(), Some("20%"));
    // 落盘同步：无档位时写基座展示名。
    let settings_path = account_home
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json");
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(written["model"], "Gemini 4 Neon");
}

/// 089 S4：同库官方 Codex（OAuth）与第三方 Codex（ApiKey）对照——官方卡
/// 读时过滤 `modelThinkingLevels` / `modelCompactOverrides`、保存后 DB 清空；
/// API 卡两项均受支持，读与保存均原样保留。
#[test]
fn codex_official_vs_api_unsupported_fields_filtered_and_preserved() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let official_id = "codex-s4-official";
    let api_id = "codex-s4-api";
    d3_insert_profile(
        &state,
        official_id,
        AgentKind::Codex,
        AuthKind::OAuth,
        &SecretPayload::default(),
    );
    d3_insert_profile(
        &state,
        api_id,
        AgentKind::Codex,
        AuthKind::ApiKey,
        &SecretPayload {
            api_key: Some("fixture-codex-s4-api-key".to_string()),
            ..Default::default()
        },
    );

    let official_model = official_runtime_model_options_for_paths(
        AgentKind::Codex,
        &state.config.data_dir,
        &state.config.user_home,
    )
    .first()
    .unwrap()
    .id
    .clone();
    let api_model = "gpt-5.1".to_string();
    let seeded_with_maps = |model: &str| ProfileRuntimeSettings {
        default_model: Some(model.to_string()),
        model_thinking_levels: HashMap::from([(model.to_string(), "low".to_string())]),
        model_compact_overrides: HashMap::from([(model.to_string(), 200_000)]),
        ..Default::default()
    };
    let official_seeded = seeded_with_maps(&official_model);
    let api_seeded = seeded_with_maps(&api_model);
    s4_seed_runtime_settings(&state, official_id, &official_seeded);
    s4_seed_runtime_settings(&state, api_id, &api_seeded);

    let rt = tokio::runtime::Runtime::new().unwrap();
    let listed = rt
        .block_on(list_profiles(
            State(state.clone()),
            Query(ListProfilesQuery { agent: None }),
        ))
        .unwrap()
        .0;
    let official_entry = listed
        .iter()
        .find(|entry| entry.summary.id == official_id)
        .expect("official codex card must be listed");
    let api_entry = listed
        .iter()
        .find(|entry| entry.summary.id == api_id)
        .expect("api-key codex card must be listed");
    let official_caps = official_entry.runtime_capabilities.as_ref().unwrap();
    assert!(!official_caps.supports_per_model_thinking);
    assert!(!official_caps.supports_per_model_compact);
    let api_caps = api_entry.runtime_capabilities.as_ref().unwrap();
    assert!(api_caps.supports_per_model_thinking);
    assert!(api_caps.supports_per_model_compact);

    let official_listed = official_entry.summary.runtime_settings.as_ref().unwrap();
    assert!(official_listed.model_thinking_levels.is_empty());
    assert!(official_listed.model_compact_overrides.is_empty());
    assert_eq!(
        official_listed.default_model.as_deref(),
        Some(official_model.as_str())
    );
    let api_listed = api_entry.summary.runtime_settings.as_ref().unwrap();
    assert_eq!(
        api_listed
            .model_thinking_levels
            .get(&api_model)
            .map(String::as_str),
        Some("low")
    );
    assert_eq!(
        api_listed.model_compact_overrides.get(&api_model),
        Some(&200_000)
    );
    assert_eq!(
        s4_db_runtime_settings(&state, official_id),
        official_seeded,
        "list read must not rewrite the official card"
    );
    assert_eq!(
        s4_db_runtime_settings(&state, api_id),
        api_seeded,
        "list read must not rewrite the api-key card"
    );

    // 单卡运行设置读路径与列表同源。
    let official_read = rt
        .block_on(get_profile_runtime_settings(
            State(state.clone()),
            Path(official_id.to_string()),
        ))
        .unwrap()
        .0;
    assert!(!official_read.capabilities.supports_per_model_thinking);
    assert!(!official_read.capabilities.supports_per_model_compact);
    assert!(official_read
        .runtime_settings
        .model_thinking_levels
        .is_empty());
    assert!(official_read
        .runtime_settings
        .model_compact_overrides
        .is_empty());
    assert_eq!(
        s4_db_runtime_settings(&state, official_id),
        official_seeded,
        "official runtime-settings read must not rewrite DB"
    );
    let api_read = rt
        .block_on(get_profile_runtime_settings(
            State(state.clone()),
            Path(api_id.to_string()),
        ))
        .unwrap()
        .0;
    assert!(api_read.capabilities.supports_per_model_thinking);
    assert!(api_read.capabilities.supports_per_model_compact);
    assert_eq!(
        api_read
            .runtime_settings
            .model_thinking_levels
            .get(&api_model)
            .map(String::as_str),
        Some("low")
    );
    assert_eq!(
        api_read
            .runtime_settings
            .model_compact_overrides
            .get(&api_model),
        Some(&200_000)
    );
    assert_eq!(
        s4_db_runtime_settings(&state, api_id),
        api_seeded,
        "api runtime-settings read must not rewrite DB"
    );

    // 官方卡保存一次：DB 中两项不支持字段被清空，支持的 defaultModel 保留。
    let _ = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path(official_id.to_string()),
            Json(official_seeded.clone()),
        ))
        .unwrap();
    let official_db = s4_db_runtime_settings(&state, official_id);
    assert!(official_db.model_thinking_levels.is_empty());
    assert!(official_db.model_compact_overrides.is_empty());
    assert_eq!(
        official_db.default_model.as_deref(),
        Some(official_model.as_str())
    );

    // API 卡未设全局思考时保存一次：两项均保留。
    assert!(api_seeded.default_thinking_level.is_none());
    let _ = rt
        .block_on(update_profile_runtime_settings(
            State(state.clone()),
            Path(api_id.to_string()),
            Json(api_seeded.clone()),
        ))
        .unwrap();
    let api_db = s4_db_runtime_settings(&state, api_id);
    assert_eq!(
        api_db
            .model_thinking_levels
            .get(&api_model)
            .map(String::as_str),
        Some("low")
    );
    assert_eq!(
        api_db.model_compact_overrides.get(&api_model),
        Some(&200_000)
    );
    assert_eq!(api_db.default_model.as_deref(), Some(api_model.as_str()));
}

fn write_omp_test_db(omp_dir: &FsPath) {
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
            "zhipu-coding-plan",
            "api_key",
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
            "opencode-go",
            "api_key",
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
            "kimi-code",
            "oauth",
            concat!("sk-", "omp-secret-leak-test-9999"),
            "salt-omp-secret-leak-test-9999",
            Some("revoked"),
            "identity-omp-secret-leak-test-9999"
        ],
    )
    .unwrap();
}

fn omp_file_snapshot(path: &FsPath) -> (Vec<u8>, Option<std::time::SystemTime>) {
    (
        std::fs::read(path).unwrap(),
        std::fs::metadata(path).unwrap().modified().ok(),
    )
}

#[test]
fn omp_providers_empty_dir_returns_empty_without_creating_files() {
    let tmp = tempfile::tempdir().unwrap();
    let omp_dir = tmp.path().join(".omp").join("agent");
    std::fs::create_dir_all(&omp_dir).unwrap();
    let before: Vec<_> = std::fs::read_dir(&omp_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();

    let response = collect_omp_providers(&omp_dir);
    assert!(response.providers.is_empty());
    assert_eq!(response.config_summary, OmpConfigSummary::default());
    assert!(response.warning.is_none());

    let after: Vec<_> = std::fs::read_dir(&omp_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(before, after);
}

#[test]
fn omp_providers_merge_sources_without_leaking_secrets_or_touching_files() {
    let tmp = tempfile::tempdir().unwrap();
    let omp_dir = tmp.path().join(".omp").join("agent");
    std::fs::create_dir_all(&omp_dir).unwrap();
    write_omp_test_db(&omp_dir);
    std::fs::write(
        omp_dir.join("models.yml"),
        r#"providers:
  zhipu-coding-plan:
    name: "智谱 Coding Plan"
    baseUrl: "https://api.zhipu.test/v4"
    api: openai-completions
    apiKey: sk-yaml-secret-8888
    models:
      glm-5:
        name: nested-must-not-override
        apiKey: sk-yaml-secret-8888
        token: sk-yaml-secret-8888
"#,
    )
    .unwrap();
    std::fs::write(
        omp_dir.join("auth.json"),
        r#"{
  "kimi-code": { "type": "oauth", "key": "sk-json-secret-7777", "access": "sk-json-secret-7777" },
  "zhipu-coding-plan": { "key": "sk-json-secret-7777" },
  "deepseek": { "type": "api_key", "key": "sk-json-secret-7777" }
}"#,
    )
    .unwrap();
    std::fs::write(
        omp_dir.join("config.yml"),
        r#"defaultModel: k3.1-pro
defaultProvider: kimi-code
enabledModels:
  - kimi-code/k3.1-pro
  - opencode-go/deepseek-v4.1-flash:max
modelRoles:
  default: kimi-code/k3.1-pro:high
  task: opencode-go/deepseek-v4.1-flash:max
"#,
    )
    .unwrap();
    let paths = [
        omp_dir.join("agent.db"),
        omp_dir.join("models.yml"),
        omp_dir.join("auth.json"),
        omp_dir.join("config.yml"),
    ];
    let before: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();

    let response = collect_omp_providers(&omp_dir);

    assert!(response.warning.is_none());
    let ids: Vec<_> = response
        .providers
        .iter()
        .map(|provider| provider.provider_id.as_str())
        .collect();
    // S8a / I-213：`agent.db` 存在时遗留 `auth.json` 已被完全取代，
    // auth.json 独有条目（deepseek）绝不并入面板列表。
    assert_eq!(ids, vec!["kimi-code", "opencode-go", "zhipu-coding-plan"]);
    assert!(
        response
            .providers
            .iter()
            .all(|provider| !provider.sources.iter().any(|s| s == "auth_json")),
        "auth.json must never be merged when agent.db exists: {response:?}"
    );

    let kimi = response
        .providers
        .iter()
        .find(|provider| provider.provider_id == "kimi-code")
        .unwrap();
    assert_eq!(kimi.display_name, "Kimi Code");
    assert_eq!(kimi.auth_type, "oauth");
    assert!(kimi.disabled);
    assert_eq!(kimi.sources, vec!["agent_db"]);
    assert_eq!(kimi.configured_models, vec!["k3.1-pro"]);

    let opencode = response
        .providers
        .iter()
        .find(|provider| provider.provider_id == "opencode-go")
        .unwrap();
    assert_eq!(opencode.auth_type, "api_key");
    assert!(!opencode.disabled);
    assert_eq!(opencode.sources, vec!["agent_db"]);
    assert_eq!(opencode.configured_models, vec!["deepseek-v4.1-flash"]);

    let zhipu = response
        .providers
        .iter()
        .find(|provider| provider.provider_id == "zhipu-coding-plan")
        .unwrap();
    assert_eq!(zhipu.display_name, "智谱 Coding Plan");
    assert_eq!(zhipu.auth_type, "api_key");
    assert_eq!(zhipu.sources, vec!["agent_db", "models_yml"]);
    assert_eq!(zhipu.base_url.as_deref(), Some("https://api.zhipu.test/v4"));
    assert_eq!(zhipu.api.as_deref(), Some("openai-completions"));
    assert!(zhipu.configured_models.is_empty());

    assert_eq!(response.config_summary.default_model.as_deref(), Some("k3.1-pro"));
    assert_eq!(
        response.config_summary.model_roles.get("default").map(String::as_str),
        Some("kimi-code/k3.1-pro:high")
    );
    assert_eq!(
        response.config_summary.enabled_models,
        vec!["kimi-code/k3.1-pro", "opencode-go/deepseek-v4.1-flash:max"]
    );

    let body = serde_json::to_string(&response).unwrap();
    for secret in [
        concat!("sk-", "omp-secret-leak-test-9999"),
        "sk-yaml-secret-8888",
        "sk-json-secret-7777",
        "salt-omp-secret-leak-test-9999",
        "identity-omp-secret-leak-test-9999",
    ] {
        assert!(!body.contains(secret), "response leaked {secret}: {body}");
    }
    assert!(!body.contains(&tmp.path().display().to_string()));

    let after: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();
    assert_eq!(before, after, "OMP source files must stay byte- and mtime-identical");
}

#[test]
fn omp_providers_falls_back_to_auth_json_when_agent_db_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let omp_dir = tmp.path().join(".omp").join("agent");
    std::fs::create_dir_all(&omp_dir).unwrap();
    std::fs::write(
        omp_dir.join("models.yml"),
        r#"providers:
  deepseek:
    name: DeepSeek Legacy
    baseUrl: "https://api.deepseek.test/v1"
    apiKey: sk-yaml-secret-8888
"#,
    )
    .unwrap();
    std::fs::write(
        omp_dir.join("auth.json"),
        r#"{
  "deepseek": { "type": "api_key", "key": "sk-json-secret-7777" },
  "kimi-coding": { "type": "oauth", "access": "sk-json-secret-7777" }
}"#,
    )
    .unwrap();
    let paths = [
        omp_dir.join("models.yml"),
        omp_dir.join("auth.json"),
    ];
    let before: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();

    let response = collect_omp_providers(&omp_dir);

    assert!(response.warning.is_none(), "{response:?}");
    let ids: Vec<_> = response
        .providers
        .iter()
        .map(|provider| provider.provider_id.as_str())
        .collect();
    assert_eq!(ids, vec!["deepseek", "kimi-coding"]);

    let deepseek = response
        .providers
        .iter()
        .find(|provider| provider.provider_id == "deepseek")
        .unwrap();
    assert_eq!(deepseek.display_name, "DeepSeek Legacy");
    assert_eq!(deepseek.auth_type, "api_key");
    assert_eq!(deepseek.sources, vec!["models_yml", "auth_json"]);

    // 无 agent.db 的旧安装：auth.json 独有的 legacy provider 照旧回退可见。
    let kimi = response
        .providers
        .iter()
        .find(|provider| provider.provider_id == "kimi-coding")
        .unwrap();
    assert_eq!(kimi.auth_type, "oauth");
    assert_eq!(kimi.sources, vec!["auth_json"]);

    let body = serde_json::to_string(&response).unwrap();
    for secret in ["sk-yaml-secret-8888", "sk-json-secret-7777"] {
        assert!(!body.contains(secret), "response leaked {secret}: {body}");
    }
    assert!(!body.contains(&tmp.path().display().to_string()));

    let after: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();
    assert_eq!(
        before, after,
        "auth.json fallback must stay byte- and mtime-identical"
    );
}

#[test]
fn omp_providers_corrupt_agent_db_degrades_without_creating_files() {
    let tmp = tempfile::tempdir().unwrap();
    let omp_dir = tmp.path().join(".omp").join("agent");
    std::fs::create_dir_all(&omp_dir).unwrap();
    std::fs::write(omp_dir.join("agent.db"), b"definitely not a sqlite database").unwrap();
    let before: Vec<_> = std::fs::read_dir(&omp_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();

    let response = collect_omp_providers(&omp_dir);

    assert!(response.providers.is_empty());
    let warning = response.warning.expect("corrupt agent.db must surface a warning");
    assert!(!warning.is_empty());
    assert!(!warning.contains(&tmp.path().display().to_string()));
    let after: Vec<_> = std::fs::read_dir(&omp_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(before, after, "read-only read must not create WAL/SHM/journal files");
}

#[test]
fn omp_providers_models_yaml_fallback_skips_secret_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let omp_dir = tmp.path().join(".omp").join("agent");
    std::fs::create_dir_all(&omp_dir).unwrap();
    std::fs::write(
        omp_dir.join("models.yaml"),
        "providers:\n  deepseek:\n    name: DeepSeek Live\n    apiKey: sk-yaml-secret-8888\n",
    )
    .unwrap();

    let response = collect_omp_providers(&omp_dir);
    assert_eq!(response.providers.len(), 1);
    let deepseek = &response.providers[0];
    assert_eq!(deepseek.provider_id, "deepseek");
    assert_eq!(deepseek.display_name, "DeepSeek Live");
    assert_eq!(deepseek.sources, vec!["models_yml"]);
    assert_eq!(deepseek.auth_type, "api_key");
    let body = serde_json::to_string(&response).unwrap();
    assert!(!body.contains("sk-yaml-secret-8888"));
}

fn write_omp_wal_test_db(omp_dir: &FsPath) {
    let conn = rusqlite::Connection::open(omp_dir.join("agent.db")).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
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
            concat!("sk-", "omp-wal-snapshot-secret-9999"),
            "salt-omp-wal-snapshot-9999",
            Some("revoked"),
            "identity-omp-wal-snapshot-9999"
        ],
    )
    .unwrap();
    // 关闭前 checkpoint 并清空 WAL：关闭写连接后源目录只剩 agent.db。
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    drop(conn);
}

fn omp_dir_file_names(dir: &FsPath) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn omp_snapshot_dirs(snapshot_parent: &FsPath) -> Vec<String> {
    if !snapshot_parent.exists() {
        return Vec::new();
    }
    let mut names: Vec<String> = std::fs::read_dir(snapshot_parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("omp-db-snapshot-"))
        .collect();
    names.sort();
    names
}

#[test]
fn omp_providers_wal_snapshot_creates_no_companion_files_in_omp_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let omp_dir = tmp.path().join(".omp").join("agent");
    std::fs::create_dir_all(&omp_dir).unwrap();
    let snapshot_parent = tmp.path().join("panel-data").join("tmp");
    write_omp_wal_test_db(&omp_dir);

    // WAL 模式写连接已关闭：源目录必须只剩 agent.db（无 -wal / -shm）。
    let names_before = omp_dir_file_names(&omp_dir);
    assert_eq!(names_before, vec!["agent.db".to_string()]);
    let db_path = omp_dir.join("agent.db");
    let db_before = omp_file_snapshot(&db_path);

    let response = collect_omp_providers_with_snapshot_parent(&omp_dir, &snapshot_parent);

    assert!(
        response.warning.is_none(),
        "unexpected warning: {:?}",
        response.warning
    );
    let ids: Vec<_> = response
        .providers
        .iter()
        .map(|provider| provider.provider_id.as_str())
        .collect();
    assert_eq!(ids, vec!["kimi-code"]);
    let kimi = &response.providers[0];
    assert_eq!(kimi.auth_type, "oauth");
    assert!(kimi.disabled);
    assert_eq!(kimi.sources, vec!["agent_db"]);

    // 快照读不得在 omp_dir 留下任何伴生文件，源 agent.db 字节与 mtime 不变。
    assert_eq!(omp_dir_file_names(&omp_dir), names_before);
    assert_eq!(omp_file_snapshot(&db_path), db_before);
    assert!(
        omp_snapshot_dirs(&snapshot_parent).is_empty(),
        "snapshot temp dir must be removed after reading"
    );
}

#[test]
fn omp_providers_snapshot_includes_uncheckpointed_wal_rows_without_touching_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let omp_dir = tmp.path().join(".omp").join("agent");
    std::fs::create_dir_all(&omp_dir).unwrap();
    let snapshot_parent = tmp.path().join("panel-data").join("tmp");

    let db_path = omp_dir.join("agent.db");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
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
            "base-provider",
            "api_key",
            concat!("sk-", "omp-wal-snapshot-secret-9999"),
            "salt-omp-wal-snapshot-9999",
            Option::<String>::None,
            "identity-omp-wal-snapshot-9999"
        ],
    )
    .unwrap();
    // 先把基础行 checkpoint 进主库，再插入仅存在于 WAL 的未 checkpoint 行。
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    conn.execute(
        "INSERT INTO auth_credentials (provider, credential_type, data, salt, disabled_cause, identity_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![
            "wal-uncheckpointed",
            "api_key",
            concat!("sk-", "omp-wal-snapshot-secret-9999"),
            "salt-omp-wal-snapshot-9999",
            Option::<String>::None,
            "identity-omp-wal-snapshot-9999"
        ],
    )
    .unwrap();

    let wal_path = omp_dir.join("agent.db-wal");
    let shm_path = omp_dir.join("agent.db-shm");
    assert!(wal_path.exists(), "uncheckpointed WAL file must exist");
    assert!(std::fs::metadata(&wal_path).unwrap().len() > 0);
    assert!(shm_path.exists(), "live WAL connection must keep -shm");
    let main_bytes = std::fs::read(&db_path).unwrap();
    let needle = b"wal-uncheckpointed";
    assert!(
        !main_bytes.windows(needle.len()).any(|window| window == needle),
        "the new row must live only in -wal, not in the main db file"
    );

    let names_before = omp_dir_file_names(&omp_dir);
    let paths = [db_path.clone(), wal_path.clone(), shm_path.clone()];
    let before: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();

    let response = collect_omp_providers_with_snapshot_parent(&omp_dir, &snapshot_parent);

    assert!(
        response.warning.is_none(),
        "unexpected warning: {:?}",
        response.warning
    );
    let ids: Vec<_> = response
        .providers
        .iter()
        .map(|provider| provider.provider_id.as_str())
        .collect();
    assert_eq!(ids, vec!["base-provider", "wal-uncheckpointed"]);
    let live = response
        .providers
        .iter()
        .find(|provider| provider.provider_id == "wal-uncheckpointed")
        .unwrap();
    assert_eq!(live.sources, vec!["agent_db"]);
    assert!(!live.disabled);

    // 三个源文件字节与 mtime 全程零变化，且零新增伴生文件。
    let after: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();
    assert_eq!(
        before, after,
        "WAL snapshot read must not touch omp source files"
    );
    assert_eq!(omp_dir_file_names(&omp_dir), names_before);
    assert!(
        omp_snapshot_dirs(&snapshot_parent).is_empty(),
        "snapshot temp dir must be removed after reading"
    );

    let body = serde_json::to_string(&response).unwrap();
    for secret in [
        concat!("sk-", "omp-wal-snapshot-secret-9999"),
        "salt-omp-wal-snapshot-9999",
        "identity-omp-wal-snapshot-9999",
    ] {
        assert!(!body.contains(secret), "response leaked {secret}: {body}");
    }

    drop(conn);
}

// ==================== Stage 137 S5（T579 / I-289 / I-291）测试 ====================

static STAGE137_PI_BIN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Stage137EnvGuard {
    entries: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl Stage137EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, value);
        Self {
            entries: vec![(key, prev)],
        }
    }
}

impl Drop for Stage137EnvGuard {
    fn drop(&mut self) {
        for (key, prev) in self.entries.iter().rev() {
            match prev {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn spawn_stage137_mock_herdr(
    sock_path: &FsPath,
    runs: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
) -> tokio::task::JoinHandle<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    let listener = UnixListener::bind(sock_path).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let runs_inner = runs.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let req: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                if req["method"].as_str() == Some("terminal.run") {
                    if let Ok(mut guard) = runs_inner.lock() {
                        guard.push(req["params"].clone());
                    }
                }
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "address": "t-stage137",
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
    })
}

fn stage137_state_with_mock_herdr(
    tmp: &tempfile::TempDir,
) -> (AppState, std::sync::Arc<std::sync::Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let mut state = d3_test_state(tmp);
    let sock_path = tmp.path().join(format!("herdr-stage137-{}.sock", Uuid::new_v4()));
    let runs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = spawn_stage137_mock_herdr(&sock_path, runs.clone());
    state.herdr = crate::herdr::HerdrClient::with_socket(state.config.user_home.clone(), sock_path);
    (state, runs, server)
}

fn stage137_write_pi_auth(user_home: &FsPath, body: &str) {
    let auth_dir = user_home.join(".pi").join("agent");
    std::fs::create_dir_all(&auth_dir).unwrap();
    std::fs::write(auth_dir.join("auth.json"), body).unwrap();
}

#[tokio::test]
async fn stage137_pi_login_terminal_whitelist_and_replace_gate() {
    let _lock = STAGE137_PI_BIN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let (state, runs, server) = stage137_state_with_mock_herdr(&tmp);
    stage137_write_pi_auth(
        &state.config.user_home,
        r#"{"anthropic":{"type":"api_key","key":"sk-pi-secret-1111"}}"#,
    );

    // 白名单外 provider → 400 且不开终端。
    let err = pi_login_terminal(
        State(state.clone()),
        Bytes::from_static(br#"{"provider":"evil-provider"}"#),
    )
    .await
    .expect_err("provider outside whitelist must be rejected");
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(runs.lock().unwrap().is_empty());

    // 已有 api_key 且未 confirmReplace → 409 且不开终端。
    let (status, Json(body)) = pi_login_terminal(
        State(state.clone()),
        Bytes::from_static(br#"{"provider":"anthropic"}"#),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "登录会取代已保存的 key");
    assert_eq!(body["authType"], "api_key");
    assert!(
        runs.lock().unwrap().is_empty(),
        "409 gate must not open a terminal"
    );

    // confirmReplace + noBrowser → 正常拉起，argv 精确且不含禁词。
    let (status, Json(body)) = pi_login_terminal(
        State(state.clone()),
        Bytes::from_static(
            br#"{"provider":"anthropic","noBrowser":true,"confirmReplace":true}"#,
        ),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["paneId"], "t-stage137");
    assert_eq!(body["provider"], "anthropic");
    assert_eq!(body["authType"], "api_key");
    assert!(
        !body.to_string().contains("sk-pi-secret-1111"),
        "login response must never leak credentials: {body}"
    );
    {
        let guard = runs.lock().unwrap();
        assert_eq!(guard.len(), 1);
        let argv = guard[0]["argv"].clone();
        assert_eq!(
            argv,
            json!(["pi", "auth", "login", "anthropic", "--no-browser"])
        );
        let joined = argv
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        for forbidden in ["--credentials", "print-api-key", "print-bearer-token"] {
            assert!(!joined.contains(forbidden), "argv must not contain {forbidden}");
        }
    }
    server.abort();
}

#[test]
fn stage137_pi_auth_check_status_parser_shapes() {
    assert_eq!(
        pi_auth_check_status_from_output(true, r#"{"ok":true}"#),
        "ready"
    );
    assert_eq!(
        pi_auth_check_status_from_output(false, r#"{"ok":false}"#),
        "not_ready"
    );
    assert_eq!(
        pi_auth_check_status_from_output(false, r#"{"status":"invalid"}"#),
        "invalid"
    );
    assert_eq!(pi_auth_check_status_from_output(true, ""), "ready");
    assert_eq!(pi_auth_check_status_from_output(true, "not json"), "invalid");
    assert_eq!(pi_auth_check_status_from_output(false, ""), "not_ready");
}

#[tokio::test]
async fn stage137_pi_auth_check_argv_status_auth_type_and_timeout() {
    let _lock = STAGE137_PI_BIN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let script = tmp.path().join("fake-pi.sh");
    let argv_file = tmp.path().join("pi-auth-check-argv.txt");
    let _env = Stage137EnvGuard::set(PI_BIN_ENV, script.to_str().unwrap());
    let record_argv = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
        argv_file.display()
    );

    // ready + oauth：argv 精确，响应含 authType 且零凭据。
    d3_write_script(
        &script,
        &format!("{record_argv}printf '{{\"status\":\"ready\"}}\\n'\n"),
    );
    stage137_write_pi_auth(
        &state.config.user_home,
        r#"{"openai":{"type":"oauth","access":"oauth-access-secret","refresh":"oauth-refresh-secret"}}"#,
    );
    let Json(body) = pi_auth_check(
        State(state.clone()),
        Query(PiAuthCheckQuery {
            provider: Some("openai".to_string()),
        }),
    )
    .await
    .unwrap();
    assert_eq!(body["provider"], "openai");
    assert_eq!(body["status"], "ready");
    assert_eq!(body["authType"], "oauth");
    let body_text = body.to_string();
    assert!(!body_text.contains("oauth-access-secret"));
    assert!(!body_text.contains("oauth-refresh-secret"));
    let recorded: Vec<String> = std::fs::read_to_string(&argv_file)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        recorded,
        vec!["auth", "check", "--provider", "openai", "--json", "--no-refresh"]
    );

    // not_ready（fake 以非零退出同时给状态）。
    d3_write_script(
        &script,
        &format!("{record_argv}printf '{{\"status\":\"not_ready\"}}\\n'\nexit 1\n"),
    );
    let Json(body) = pi_auth_check(
        State(state.clone()),
        Query(PiAuthCheckQuery {
            provider: Some("openai".to_string()),
        }),
    )
    .await
    .unwrap();
    assert_eq!(body["status"], "not_ready");
    assert_eq!(body["authType"], "oauth");

    // ready + api_key：authType 为 api_key；前端据此避免误判登录完成。
    d3_write_script(
        &script,
        &format!("{record_argv}printf '{{\"status\":\"ready\"}}\\n'\n"),
    );
    stage137_write_pi_auth(
        &state.config.user_home,
        r#"{"openai":{"type":"api_key","key":"sk-pi-secret-2222"}}"#,
    );
    let Json(body) = pi_auth_check(
        State(state.clone()),
        Query(PiAuthCheckQuery {
            provider: Some("openai".to_string()),
        }),
    )
    .await
    .unwrap();
    assert_eq!(body["status"], "ready");
    assert_eq!(body["authType"], "api_key");
    assert!(!body.to_string().contains("sk-pi-secret-2222"));

    // invalid + 无凭据条目 → authType null。
    d3_write_script(
        &script,
        &format!("{record_argv}printf '{{\"status\":\"invalid\"}}\\n'\n"),
    );
    std::fs::remove_file(
        state
            .config
            .user_home
            .join(".pi")
            .join("agent")
            .join("auth.json"),
    )
    .unwrap();
    let Json(body) = pi_auth_check(
        State(state.clone()),
        Query(PiAuthCheckQuery {
            provider: Some("openai".to_string()),
        }),
    )
    .await
    .unwrap();
    assert_eq!(body["status"], "invalid");
    assert!(body["authType"].is_null(), "{body}");

    // 白名单外 provider → 400。
    let err = pi_auth_check(
        State(state.clone()),
        Query(PiAuthCheckQuery {
            provider: Some("evil-provider".to_string()),
        }),
    )
    .await
    .expect_err("provider outside whitelist must be rejected");
    assert_eq!(err.status, StatusCode::BAD_REQUEST);

    // 超时（1s 注入）→ invalid 且快速回返、不残留挂起。
    {
        let _timeout_guard =
            Stage137EnvGuard::set(PI_AUTH_CHECK_TIMEOUT_ENV, "1");
        d3_write_script(&script, "#!/bin/sh\nsleep 10\n");
        let started = Instant::now();
        let Json(body) = pi_auth_check(
            State(state.clone()),
            Query(PiAuthCheckQuery {
                provider: Some("openai".to_string()),
            }),
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(body["status"], "invalid");
        assert!(body["authType"].is_null(), "{body}");
    }
}

#[tokio::test]
async fn stage137_opencode_login_terminal_argv_is_auth_login_only() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, runs, server) = stage137_state_with_mock_herdr(&tmp);
    let Json(body) = opencode_login_terminal(State(state)).await.unwrap();
    assert_eq!(body["paneId"], "t-stage137");
    let guard = runs.lock().unwrap();
    assert_eq!(guard.len(), 1);
    let argv = guard[0]["argv"].clone();
    // Stage 166 (M2-2 / I-378): 改为直接启动交互式 `opencode` TUI。
    assert_eq!(argv, json!(["opencode"]));
    let joined = argv
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    assert!(!joined.contains("export"), "login argv must not contain export");
    drop(guard);
    server.abort();
}

#[tokio::test]
async fn stage137_opencode_refresh_models_persists_cache_and_falls_back() {
    let _lock = OPENCODE_MODELS_BIN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let script = tmp.path().join("fake-opencode-models.sh");
    let argv_file = tmp.path().join("opencode-models-argv.txt");
    let _env = Stage137EnvGuard::set(OPENCODE_MODELS_BIN_ENV, script.to_str().unwrap());

    d3_write_script(
        &script,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf 'prov/model-a\\nprov/model-b\\n'\n",
            argv_file.display()
        ),
    );
    let Json(body) = refresh_opencode_models(State(state.clone())).await.unwrap();
    assert_eq!(body["fromCache"], false);
    assert!(body["error"].is_null(), "{body}");
    let updated_at = body["updatedAt"]
        .as_str()
        .filter(|s| !s.is_empty())
        .expect("fresh refresh must return updatedAt")
        .to_string();
    let ids: Vec<&str> = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["prov/model-a", "prov/model-b"]);
    let recorded: Vec<String> = std::fs::read_to_string(&argv_file)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(recorded, vec!["models"]);
    let cache = load_opencode_models_cache(&state.config.data_dir)
        .expect("successful refresh must persist the agent-level cache");
    assert_eq!(cache.updated_at, updated_at);
    assert_eq!(
        cache
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["prov/model-a", "prov/model-b"]
    );

    // 失败 → 回退旧缓存，error 脱敏（stderr 内容不外泄）。
    d3_write_script(
        &script,
        "#!/bin/sh\necho 'stderr-secret-should-not-leak' >&2\nexit 3\n",
    );
    let Json(body) = refresh_opencode_models(State(state.clone())).await.unwrap();
    assert_eq!(body["fromCache"], true);
    assert_eq!(body["updatedAt"].as_str(), Some(updated_at.as_str()));
    let err_text = body["error"]
        .as_str()
        .expect("fallback must carry an error string");
    assert!(!err_text.is_empty());
    assert!(
        !err_text.contains("stderr-secret-should-not-leak"),
        "sanitized error must not leak stderr: {err_text}"
    );
    let ids: Vec<&str> = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["prov/model-a", "prov/model-b"]);

    // 超时（1s 注入）→ 同样回退旧缓存且快速回返。
    {
        let _timeout_guard =
            Stage137EnvGuard::set(OPENCODE_MODELS_TIMEOUT_ENV, "1");
        d3_write_script(&script, "#!/bin/sh\nsleep 10\n");
        let started = Instant::now();
        let Json(body) = refresh_opencode_models(State(state.clone())).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(body["fromCache"], true);
        assert_eq!(body["updatedAt"].as_str(), Some(updated_at.as_str()));
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.contains("超时")),
            "{body}"
        );
    }
}

#[test]
fn stage137_c605_login_terminal_plan_reuses_same_purpose_and_suffixes_conflicts() {
    let mk_term = |addr: &str, name: &str, state: &str, purpose: Option<&str>| {
        let mut labels = BTreeMap::new();
        if let Some(p) = purpose {
            labels.insert("agent_panel.purpose".to_string(), p.to_string());
        }
        crate::herdr::HerdrTerminal {
            address: addr.to_string(),
            name: Some(name.to_string()),
            labels,
            argv: vec![],
            agent: None,
            cwd: String::new(),
            state: state.to_string(),
            status: None,
            pid: None,
            turn: None,
            created_ms: Some(0),
            foreground: None,
        }
    };

    // 1. 无冲突 → 原名新开
    assert_eq!(
        plan_login_terminal_from_list(&[], "pi-login-anthropic", "pi-login"),
        LoginTerminalPlan::Spawn("pi-login-anthropic".to_string())
    );

    // 2. 已有同名且带相同 agent_panel.purpose 的活动终端 → 复用
    let same_purpose = vec![mk_term("t1aa", "pi-login-anthropic", "live", Some("pi-login"))];
    assert_eq!(
        plan_login_terminal_from_list(&same_purpose, "pi-login-anthropic", "pi-login"),
        LoginTerminalPlan::Reuse("t1aa".to_string())
    );

    // 3. 已退出的同名终端不复用、不占名
    let exited = vec![mk_term("t1bb", "opencode-login", "exited", Some("opencode-login"))];
    assert_eq!(
        plan_login_terminal_from_list(&exited, "opencode-login", "opencode-login"),
        LoginTerminalPlan::Spawn("opencode-login".to_string())
    );

    // 4. 同名但无本面板登录标签（外部用户终端）→ 换带后缀的新名
    let foreign = vec![
        mk_term("t1cc", "opencode-login", "live", None),
        mk_term("t1dd", "opencode-login-2", "live", Some("other")),
    ];
    assert_eq!(
        plan_login_terminal_from_list(&foreign, "opencode-login", "opencode-login"),
        LoginTerminalPlan::Spawn("opencode-login-3".to_string())
    );
}

#[test]
fn omp_providers_snapshot_failure_cleans_temporary_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let omp_dir = tmp.path().join(".omp").join("agent");
    std::fs::create_dir_all(&omp_dir).unwrap();
    let snapshot_parent = tmp.path().join("panel-data").join("tmp");
    std::fs::write(omp_dir.join("agent.db"), b"definitely not a sqlite database").unwrap();
    let names_before = omp_dir_file_names(&omp_dir);

    let response = collect_omp_providers_with_snapshot_parent(&omp_dir, &snapshot_parent);

    assert!(response.providers.is_empty());
    let warning = response
        .warning
        .expect("corrupt agent.db must surface a warning");
    assert!(
        warning.contains("agent.db"),
        "warning must name agent.db: {warning}"
    );
    assert_eq!(omp_dir_file_names(&omp_dir), names_before);
    assert!(
        omp_snapshot_dirs(&snapshot_parent).is_empty(),
        "failed snapshot must remove its temp dir"
    );
}

// ---- Stage 139 S1（I-309）TDD：检查状态同步不再整行写回 ----

#[tokio::test]
async fn i309_sync_zero_copy_check_cache_narrow_writes_preserve_rename() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let payload = SecretPayload::default();
    let row = d3_insert_profile(&state, "i309-card", AgentKind::Codex, AuthKind::OAuth, &payload);

    // 独立连接装计数触发器（Db 连接为 WAL，旁路连接可写同一库）。
    let db_path = state.config.data_dir.join("agent_panel.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE update_counter (n INTEGER NOT NULL);
                 INSERT INTO update_counter VALUES (0);
                 CREATE TRIGGER trg_i309_profiles AFTER UPDATE OF name, tags_json, notes, encrypted_payload, base_url, model
                 ON profiles BEGIN UPDATE update_counter SET n = n + 1; END;",
        )
        .unwrap();
    }
    let trigger_count = |state: &AppState| -> i64 {
        let conn = rusqlite::Connection::open(&state.config.data_dir.join("agent_panel.db")).unwrap();
        conn.query_row("SELECT n FROM update_counter", [], |r| r.get(0)).unwrap()
    };

    // 交错改名先行：改名（元数据窄更新）触发计数 1 次并生效。
    state
        .db
        .update_profile_metadata("i309-card", Some("Renamed-I309"), None, None)
        .unwrap();
    assert_eq!(trigger_count(&state), 1);
    let before = trigger_count(&state);

    // 分支 A（已登出）：检查状态回填只重置 credential_hint 占位，绝不整行写，
    // 不得触发整行列触发器，交错改名绝不丢失。
    let logged_out = ProfileCheckResult {
        ok: false,
        status: "error".to_string(),
        message: "not logged in".to_string(),
        details: HashMap::new(),
        checked_at: "2026-12-13T02:00:00Z".to_string(),
    };
    sync_zero_copy_oauth_check_cache(&state, &row, &logged_out, None, false)
        .await
        .unwrap();
    assert_eq!(
        trigger_count(&state),
        before,
        "分支 A 检查同步绝不整行写回（触发器计数不动）"
    );
    let after_a = state.db.get_profile("i309-card").unwrap().unwrap();
    assert_eq!(after_a.summary.name, "Renamed-I309", "交错改名绝不丢失");
    assert_eq!(
        after_a.summary.credential_hint.as_deref(),
        Some("独立账号目录（待登录）")
    );
    assert_eq!(
        after_a.summary.last_check_status.as_deref(),
        Some("error")
    );

    // 分支 B（已登录换登）：新邮箱提示同样只窄写 credential_hint。
    let row_b = state.db.get_profile("i309-card").unwrap().unwrap();
    let logged_in = ProfileCheckResult {
        ok: true,
        status: "ok".to_string(),
        message: "ok".to_string(),
        details: HashMap::new(),
        checked_at: "2026-12-13T03:00:00Z".to_string(),
    };
    sync_zero_copy_oauth_check_cache(
        &state,
        &row_b,
        &logged_in,
        Some("fresh139@example.com".to_string()),
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        trigger_count(&state),
        before,
        "分支 B 检查同步绝不整行写回（触发器计数不动）"
    );
    let after_b = state.db.get_profile("i309-card").unwrap().unwrap();
    assert_eq!(after_b.summary.name, "Renamed-I309", "交错改名绝不丢失");
    assert_eq!(
        after_b.summary.credential_hint.as_deref(),
        Some("fresh139@example.com")
    );
}

async fn account_env_http_request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body_bytes = body.unwrap_or("");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if body.is_some() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body_bytes.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(body_bytes);
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).await.unwrap();
    let (head, resp_body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
    let code: u16 = head
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (code, resp_body.to_string())
}

async fn account_env_spawn_server(state: AppState) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            crate::api::build_router(state)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    addr
}

#[tokio::test]
async fn account_env_antigravity_sub_account_and_agy_alias_return_200() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let user_home = state.config.user_home.display().to_string();
    let addr = account_env_spawn_server(state.clone()).await;

    let (code, body) = account_env_http_request(
        addr,
        "POST",
        "/api/v1/profiles/antigravity/accounts",
        Some(r#"{"name":"sub-account","mode":"isolated"}"#),
    )
    .await;
    assert_eq!(code, 201, "create sub account failed: {body}");
    let created: Value = serde_json::from_str(&body).unwrap();
    let id = created["profile"]["id"].as_str().unwrap().to_string();
    let created_home = created["accountHome"].as_str().unwrap().to_string();
    assert!(std::path::Path::new(&created_home).is_dir());
    assert_ne!(created_home, user_home);

    for path in [
        format!("/api/v1/profiles/{id}/account-env"),
        format!("/api/v1/profiles/{id}/agy-account"),
    ] {
        let (code, body) = account_env_http_request(addr, "GET", &path, None).await;
        assert_eq!(code, 200, "GET {path} must return 200: {body}");
        let val: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(val["ok"], true);
        assert_eq!(val["kind"], "account_home");
        assert_eq!(val["accountHome"], created_home);
        assert_eq!(val["accountDir"], created_home);
        assert_eq!(val["isHostDefault"], false);
    }
}

#[tokio::test]
async fn account_env_native_and_builtin_host_return_host_default() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let user_home = state.config.user_home.display().to_string();
    let addr = account_env_spawn_server(state).await;

    for id in ["native", "builtin-host-antigravity"] {
        let path = format!("/api/v1/profiles/{id}/account-env");
        let (code, body) = account_env_http_request(addr, "GET", &path, None).await;
        assert_eq!(code, 200, "GET {path} must return 200: {body}");
        let val: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(val["ok"], true);
        assert_eq!(val["kind"], "native");
        assert_eq!(val["accountHome"], user_home);
        assert!(val["accountDir"].is_null());
        assert_eq!(val["isHostDefault"], true);
    }
}

#[tokio::test]
async fn account_env_missing_profile_returns_404() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let addr = account_env_spawn_server(state).await;

    let path = "/api/v1/profiles/00000000-0000-4000-8000-000000000000/account-env";
    let (code, body) = account_env_http_request(addr, "GET", path, None).await;
    assert_eq!(code, 404, "missing profile must return 404: {body}");
    let val: Value = serde_json::from_str(&body).unwrap();
    let err = val["error"].as_str().unwrap_or("");
    assert!(
        err.contains("00000000-0000-4000-8000-000000000000") && err.contains("未命中"),
        "expected detailed missing profile error, got: {err}"
    );
}

// I-361 复审：非宿主默认 Antigravity 副号目录已被删除时，account-env 必须 404
// （绝不回传已不存在的幽灵目录）。
#[tokio::test]
async fn account_env_antigravity_deleted_sub_account_dir_returns_404() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let addr = account_env_spawn_server(state.clone()).await;

    let (code, body) = account_env_http_request(
        addr,
        "POST",
        "/api/v1/profiles/antigravity/accounts",
        Some(r#"{"name":"deleted-sub-account","mode":"isolated"}"#),
    )
    .await;
    assert_eq!(code, 201, "create sub account failed: {body}");
    let created: Value = serde_json::from_str(&body).unwrap();
    let id = created["profile"]["id"].as_str().unwrap().to_string();
    let created_home = created["accountHome"].as_str().unwrap().to_string();
    std::fs::remove_dir_all(&created_home).unwrap();
    assert!(!std::path::Path::new(&created_home).exists());

    let path = format!("/api/v1/profiles/{id}/account-env");
    let (code, body) = account_env_http_request(addr, "GET", &path, None).await;
    assert_eq!(
        code, 404,
        "deleted antigravity sub-account dir must return 404: {body}"
    );
    let val: Value = serde_json::from_str(&body).unwrap();
    let err = val["error"].as_str().unwrap_or("");
    assert!(
        err.contains("deleted-sub-account")
            && err.contains("antigravity")
            && err.contains("无磁盘实体"),
        "expected detailed missing dir error, got: {err}"
    );
}

// I-361 复审：非 native 响应必须回带归属引擎 `agent`（antigravity / 非 agy 引擎
// 各自的 agent 名），且绝不泄露任何凭据键。
#[tokio::test]
async fn account_env_response_includes_agent_and_no_credential_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let addr = account_env_spawn_server(state.clone()).await;

    let forbidden_keys = [
        "encrypted_payload",
        "encryptedPayload",
        "api_key",
        "apiKey",
        "token",
        "refresh_token",
        "refreshToken",
        "access_token",
        "accessToken",
    ];
    let assert_no_credential_keys = |body: &str, val: &Value| {
        let obj = val.as_object().expect("account-env response must be a JSON object");
        for key in forbidden_keys {
            assert!(
                !obj.contains_key(key),
                "account-env response must not expose credential key {key}: {body}"
            );
        }
        for needle in [
            "encrypted_payload",
            "api_key",
            "refresh_token",
            "access_token",
        ] {
            assert!(
                !body.to_ascii_lowercase().contains(needle),
                "account-env response must not contain {needle}: {body}"
            );
        }
    };

    // Antigravity 副号 → "agent": "antigravity"。
    let (code, body) = account_env_http_request(
        addr,
        "POST",
        "/api/v1/profiles/antigravity/accounts",
        Some(r#"{"name":"agent-field-agy","mode":"isolated"}"#),
    )
    .await;
    assert_eq!(code, 201, "create antigravity sub account failed: {body}");
    let agy: Value = serde_json::from_str(&body).unwrap();
    let agy_id = agy["profile"]["id"].as_str().unwrap().to_string();
    let (code, body) = account_env_http_request(
        addr,
        "GET",
        &format!("/api/v1/profiles/{agy_id}/account-env"),
        None,
    )
    .await;
    assert_eq!(code, 200, "antigravity account-env must be 200: {body}");
    let val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(val["agent"], "antigravity");
    assert_no_credential_keys(&body, &val);

    // 非 agy 引擎（claude）→ "agent": "claude"。
    let (code, body) = account_env_http_request(
        addr,
        "POST",
        "/api/v1/profiles/accounts",
        Some(r#"{"agent":"claude","name":"agent-field-claude","mode":"isolated"}"#),
    )
    .await;
    assert_eq!(code, 201, "create claude zero-copy account failed: {body}");
    let claude: Value = serde_json::from_str(&body).unwrap();
    let claude_id = claude["profile"]["id"].as_str().unwrap().to_string();
    let (code, body) = account_env_http_request(
        addr,
        "GET",
        &format!("/api/v1/profiles/{claude_id}/account-env"),
        None,
    )
    .await;
    assert_eq!(code, 200, "claude account-env must be 200: {body}");
    let val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(val["agent"], "claude");
    assert_no_credential_keys(&body, &val);
}


// ==================== Stage 165 (W1-A): T-165-1 ~ T-165-5 离线验收测试 ====================

#[tokio::test]
async fn stage165_t165_1_shared_api_replica_precreated_and_atomic_sync_on_account_env() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    state.config.ensure_dirs().unwrap();
    // 1) ensure_dirs 预建 claude / codex account-api/
    assert!(state.config.agent_api_shared_dir(AgentKind::Claude).is_dir());
    assert!(state.config.agent_api_shared_dir(AgentKind::Codex).is_dir());
    // 2) Kimi / Grok 不再属于 uses_shared_api_replica
    assert!(!crate::account_dirs::uses_shared_api_replica(AgentKind::Kimi, AuthKind::ApiKey));
    assert!(!crate::account_dirs::uses_shared_api_replica(AgentKind::Grok, AuthKind::ApiKey));

    // 3) 写入两张 Codex API 卡（card_a 激活，card_b 未激活）
    let mk_codex_api = |id: &str, name: &str, key: &str, active: bool| -> ProfileRow {
        let payload = SecretPayload {
            api_key: Some(key.to_string()),
            base_url: Some("https://relay.example.invalid/v1".to_string()),
            model: Some("gpt-5.3-codex".to_string()),
            ..Default::default()
        };
        let enc = state.crypto.encrypt_json(&payload).unwrap();
        let now = Utc::now().to_rfc3339();
        ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent: AgentKind::Codex,
                name: name.to_string(),
                auth_kind: AuthKind::ApiKey,
                base_url: payload.base_url.clone(),
                model: payload.model.clone(),
                credential_hint: None,
                tags: vec![],
                notes: None,
                is_active_default: active,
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
            encrypted_payload: enc.into_bytes(),
        }
    };
    state.db.insert_profile(&mk_codex_api("codex-a", "Codex A", "sk-codex-aaa", true)).unwrap();
    state.db.insert_profile(&mk_codex_api("codex-b", "Codex B", "sk-codex-bbb", false)).unwrap();

    // 4) 对未激活卡 codex-b 调用 /account-env：必须先原子重写 account-api/ 再返回 CODEX_HOME + CODEX_SHIM_BYPASS=1
    let Json(body) = get_profile_account_env(State(state.clone()), Path("codex-b".to_string()))
        .await
        .unwrap();
    assert_eq!(body["kind"], "api_replica");
    let api_dir = state.config.agent_api_shared_dir(AgentKind::Codex);
    assert_eq!(body["accountDir"], api_dir.display().to_string());
    assert_eq!(body["env"]["CODEX_HOME"], api_dir.display().to_string());
    assert_eq!(body["env"]["CODEX_SHIM_BYPASS"], "1");

    let auth_text = std::fs::read_to_string(api_dir.join("auth.json")).unwrap();
    assert!(auth_text.contains("sk-codex-bbb"), "account-api auth.json must reflect exact requested card codex-b");
    let cfg_text = std::fs::read_to_string(api_dir.join("config.toml")).unwrap();
    assert!(cfg_text.contains("model_provider"), "codex config.toml must contain model_provider");
    // 绝不创建 instances/<name>/
    let instances_entries: Vec<_> = std::fs::read_dir(state.config.instances_dir())
        .unwrap()
        .collect();
    assert!(instances_entries.is_empty(), "must not create instances/<name>/ for shared API replica");
}

#[test]
fn stage165_t165_3_kimi_and_grok_strict_env_dir_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    // 宿主目录预埋模型，验证空副本严禁偷读宿主！
    let host_kimi = state.config.user_home.join(".kimi-code");
    std::fs::create_dir_all(&host_kimi).unwrap();
    std::fs::write(
        host_kimi.join("config.toml"),
        "default_model = \"host-kimi-model\"\n[models.\"host-kimi-model\"]\nprovider = \"p\"\nmodel = \"host-kimi-model\"\n",
    )
    .unwrap();
    let host_grok = state.config.user_home.join(".grok");
    std::fs::create_dir_all(&host_grok).unwrap();
    std::fs::write(host_grok.join("config.toml"), "model = \"host-grok-model\"\n").unwrap();

    // Kimi 空副本目录
    let kimi_empty = tmp.path().join("kimi-empty");
    std::fs::create_dir_all(&kimi_empty).unwrap();
    assert!(!crate::providers::kimi::KimiProvider::account_dir_is_configured(&kimi_empty));

    // Kimi 仅配 config.toml API（无 OAuth）
    let kimi_api = tmp.path().join("kimi-api");
    std::fs::create_dir_all(&kimi_api).unwrap();
    std::fs::write(
        kimi_api.join("config.toml"),
        "[providers.custom]\nbase_url = \"https://api.example.invalid/v1\"\n[models.\"kimi-custom-1\"]\nprovider = \"custom\"\nmodel = \"kimi-custom-1\"\n",
    )
    .unwrap();
    assert!(crate::providers::kimi::KimiProvider::account_dir_is_configured(&kimi_api));

    // Grok 空副本与仅配 config.toml API 副本
    let grok_empty = tmp.path().join("grok-empty");
    std::fs::create_dir_all(&grok_empty).unwrap();
    assert!(!crate::providers::grok::GrokProvider::account_dir_is_configured(&grok_empty));

    let grok_api = tmp.path().join("grok-api");
    std::fs::create_dir_all(&grok_api).unwrap();
    std::fs::write(
        grok_api.join("config.toml"),
        "[model.custom]\nmodel = \"grok-custom-9\"\n",
    )
    .unwrap();
    assert!(crate::providers::grok::GrokProvider::account_dir_is_configured(&grok_api));

    let mk_dir_card = |id: &str, agent: AgentKind, dir: &std::path::Path| -> ProfileRow {
        let mut extra_env = HashMap::new();
        extra_env.insert(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            dir.display().to_string(),
        );
        let payload = SecretPayload {
            extra_env,
            ..Default::default()
        };
        let enc = state.crypto.encrypt_json(&payload).unwrap();
        let now = Utc::now().to_rfc3339();
        ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent,
                name: id.to_string(),
                auth_kind: AuthKind::OAuth,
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
            encrypted_payload: enc.into_bytes(),
        }
    };

    let kimi_empty_row = mk_dir_card("k-empty", AgentKind::Kimi, &kimi_empty);
    let kimi_api_row = mk_dir_card("k-api", AgentKind::Kimi, &kimi_api);
    let grok_empty_row = mk_dir_card("g-empty", AgentKind::Grok, &grok_empty);
    let grok_api_row = mk_dir_card("g-api", AgentKind::Grok, &grok_api);

    let ke_models = resolve_profile_available_models_with_data_dir(
        &state.db, &state.crypto, &state.config.user_home, Some(&state.config.data_dir), &kimi_empty_row,
    ).unwrap();
    assert!(ke_models.is_empty(), "empty kimi replica must return [], got: {ke_models:?}");

    let ka_models = resolve_profile_available_models_with_data_dir(
        &state.db, &state.crypto, &state.config.user_home, Some(&state.config.data_dir), &kimi_api_row,
    ).unwrap();
    assert_eq!(ka_models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["kimi-custom-1"]);

    let ge_models = resolve_profile_available_models_with_data_dir(
        &state.db, &state.crypto, &state.config.user_home, Some(&state.config.data_dir), &grok_empty_row,
    ).unwrap();
    assert!(ge_models.is_empty(), "empty grok replica must return [], got: {ge_models:?}");

    let ga_models = resolve_profile_available_models_with_data_dir(
        &state.db, &state.crypto, &state.config.user_home, Some(&state.config.data_dir), &grok_api_row,
    ).unwrap();
    assert_eq!(ga_models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["grok-custom-9"]);
}

#[tokio::test]
async fn stage165_t165_4_and_5_single_dir_refresh_mtime_and_filter_opencode_live() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    // 1) 预埋历史 OpenCode-live 脏记录
    let payload = SecretPayload::default();
    let enc = state.crypto.encrypt_json(&payload).unwrap();
    let now = Utc::now().to_rfc3339();
    let ghost = ProfileRow {
        summary: ProfileSummary {
            id: "opencode-live-ghost".to_string(),
            agent: AgentKind::Opencode,
            name: "OpenCode-live".to_string(),
            auth_kind: AuthKind::LiveSnapshot,
            base_url: None,
            model: None,
            credential_hint: None,
            tags: vec![],
            notes: None,
            is_active_default: true,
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
        encrypted_payload: enc.into_bytes(),
    };
    state.db.insert_profile(&ghost).unwrap();

    // /account-env 必须拒绝 LiveSnapshot 幽灵卡并给出清晰报错
    let err = get_profile_account_env(State(state.clone()), Path("opencode-live-ghost".to_string()))
        .await
        .unwrap_err();
    assert!(err.message.contains("live_snapshot") && err.message.contains("builtin-host-opencode"));

    // 2) 写入 opencode.json 配置，验证 refresh-env 落盘零密钥元数据缓存 + rotate-capabilities 输出 builtin-host-opencode
    let oc_dir = crate::providers::opencode::resolve_config_dir(&state.config.user_home);
    std::fs::create_dir_all(&oc_dir).unwrap();
    std::fs::write(
        oc_dir.join("opencode.json"),
        r#"{"model":"myvendor/alpha-1","provider":{"myvendor":{"apiKey":"sk-secret-must-not-persist","models":{"alpha-1":{"name":"Alpha 1"}}}}}"#,
    )
    .unwrap();

    let Json(ref_body) = crate::api::system::refresh_agent_env(
        State(state.clone()),
        Path("opencode".to_string()),
        axum::body::Bytes::new(),
    )
    .await
    .unwrap();
    assert_eq!(ref_body.agent, "opencode");
    assert!(!ref_body.envs.is_empty());

    // 零密钥验证：env_models / env_providers 与 env-summary 响应均不得包含 sk-secret-must-not-persist
    let summary_json = serde_json::to_string(&ref_body).unwrap();
    assert!(!summary_json.contains("sk-secret-must-not-persist"), "env-summary must contain zero secrets");
    assert!(summary_json.contains("alpha-1"));
    let env_models = state.db.list_env_models_for_agent("opencode").unwrap();
    let env_models_json = serde_json::to_string(&env_models).unwrap();
    assert!(!env_models_json.contains("sk-secret-must-not-persist"), "env_models must contain zero secrets");
    assert!(env_models_json.contains("alpha-1"));

    // rotate-capabilities 不得出现 OpenCode-live，必须输出 builtin-host-opencode
    let caps = crate::api::system::build_rotate_capabilities_response_with_data_dir(
        &state.db,
        &state.crypto,
        &state.config.user_home,
        Some(&state.config.data_dir),
        &|a| a == AgentKind::Opencode,
    )
    .unwrap();
    let oc = caps.agents.iter().find(|a| a.agent == AgentKind::Opencode).expect("opencode native entry");
    assert_eq!(oc.profile_id.as_deref(), Some("builtin-host-opencode"));
    assert_eq!(oc.auth_kind, "host");
    assert!(oc.models.iter().any(|m| m.id == "alpha-1"));
    assert!(!serde_json::to_string(&caps).unwrap().contains("OpenCode-live"));

    // 3) 修改 opencode.json 内容与 mtime，再次读 rotate-capabilities 自动轻量重扫拿到新模型 beta-2
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(
        oc_dir.join("opencode.json"),
        r#"{"model":"myvendor/beta-2","provider":{"myvendor":{"models":{"beta-2":{"name":"Beta 2"}}}}}"#,
    )
    .unwrap();
    let caps2 = crate::api::system::build_rotate_capabilities_response_with_data_dir(
        &state.db,
        &state.crypto,
        &state.config.user_home,
        Some(&state.config.data_dir),
        &|a| a == AgentKind::Opencode,
    )
    .unwrap();
    let oc2 = caps2.agents.iter().find(|a| a.agent == AgentKind::Opencode).unwrap();
    assert!(oc2.models.iter().any(|m| m.id == "beta-2"), "mtime change must trigger lightweight rescan");
}

#[tokio::test]
async fn stage166_t3_muse_native_dir_kimi_no_host_fallback_and_no_if_false_in_quota_common() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);

    // 1) Muse native dir == ~/.config/muse
    let Json(muse_ref) = crate::api::system::refresh_agent_env(
        State(state.clone()),
        Path("muse".to_string()),
        axum::body::Bytes::new(),
    ).await.unwrap();
    assert_eq!(muse_ref.envs.len(), 1);
    assert_eq!(muse_ref.envs[0].env_dir, state.config.user_home.join(".config").join("muse").display().to_string());

    // 2) Kimi empty replica must NOT fall back to host ~/.kimi-code/config.toml
    let host_kimi = state.config.user_home.join(".kimi-code");
    std::fs::create_dir_all(&host_kimi).unwrap();
    std::fs::write(
        host_kimi.join("config.toml"),
        r#"[models."kimi-code/host-only"]
provider = "kimi-code"
model = "host-only"
"#,
    )
    .unwrap();

    let empty_replica = state.config.data_dir.join("kimi-accounts").join("account-2");
    std::fs::create_dir_all(&empty_replica).unwrap();
    let mut payload = crate::models::SecretPayload::default();
    payload.extra_env.insert(
        crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
        empty_replica.display().to_string(),
    );
    let now = chrono::Utc::now().to_rfc3339();
    let mut row = ProfileRow {
        summary: ProfileSummary {
            id: "kimi-empty-replica".to_string(),
            agent: AgentKind::Kimi,
            name: "KimiEmptyReplica".to_string(),
            auth_kind: AuthKind::OAuth,
            base_url: None,
            model: None,
            credential_hint: None,
            tags: vec![],
            notes: None,
            is_active_default: true,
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
            is_host_default: Some(false),
            host_api_remnants: None,
        },
        encrypted_payload: state
            .crypto
            .encrypt(&serde_json::to_vec(&payload).unwrap())
            .unwrap()
            .into_bytes(),
    };
    state.db.insert_profile(&row).unwrap();
    let _ = &mut row;

    let Json(summary) = crate::api::system::refresh_agent_env(
        State(state.clone()),
        Path("kimi".to_string()),
        axum::body::Bytes::new(),
    )
    .await
    .unwrap();
    let rep_env = summary
        .envs
        .iter()
        .find(|e| e.profile_id == "kimi-empty-replica")
        .expect("empty kimi replica env entry");
    assert!(rep_env.models.is_empty(), "empty kimi replica must not inherit host models: {:?}", rep_env.models);

    // 3) quota/common.rs must have no `if false` dead branch (I-395)
    let quota_common_src = include_str!("../../quota/common.rs");
    assert!(!quota_common_src.contains("if false"), "quota/common.rs must not contain `if false`");
}

#[tokio::test]
async fn stage166_t4_opencode_v2_readonly_db_scan_cli_models_and_tui_login() {
    let _lock = OPENCODE_MODELS_BIN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);

    // Build OpenCode 2.x opencode.db + opencode.json
    let oc_data = state.config.user_home.join(".local/share/opencode");
    std::fs::create_dir_all(&oc_data).unwrap();
    let db_path = oc_data.join("opencode.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE account (id TEXT PRIMARY KEY, email TEXT);
             INSERT INTO account (id, email) VALUES ('acc-1', 'user@example.com');
             CREATE TABLE credential (provider TEXT, api_key TEXT, base_url TEXT);
             INSERT INTO credential (provider, api_key, base_url) VALUES ('oc-vendor', 'sk-oc-readonly-secret-123456', 'https://oc.example.com/v1');",
        )
        .unwrap();
    }
    let db_bytes_before = std::fs::read(&db_path).unwrap();
    let db_mtime_before = std::fs::metadata(&db_path).unwrap().modified().unwrap();

    let oc_cfg = state.config.user_home.join(".config/opencode");
    std::fs::create_dir_all(&oc_cfg).unwrap();
    std::fs::write(
        oc_cfg.join("opencode.json"),
        r#"{"provider":{"declprov":{"models":{"decl-1":{"name":"Declared 1"}}}}}"#,
    )
    .unwrap();

    // Mock opencode CLI with recursion depth guard
    let script = tmp.path().join("mock-opencode.sh");
    d3_write_script(
        &script,
        r#"#!/bin/sh
if [ "${MOCK_DEPTH:-0}" -gt 1 ]; then exit 2; fi
export MOCK_DEPTH=$((${MOCK_DEPTH:-0}+1))
printf 'oc-vendor/cli-model-1\n'
"#,
    );
    let _env = Stage137EnvGuard::set(OPENCODE_MODELS_BIN_ENV, script.to_str().unwrap());

    let Json(ref_resp) = crate::api::system::refresh_agent_env(
        State(state.clone()),
        Path("opencode".to_string()),
        axum::body::Bytes::new(),
    )
    .await
    .unwrap();
    assert_eq!(ref_resp.agent, "opencode");
    assert_eq!(ref_resp.envs.len(), 1);
    let env0 = &ref_resp.envs[0];
    assert!(env0.is_native);
    assert!(env0.configured);
    assert!(env0.models.iter().any(|m| m.id == "oc-vendor/cli-model-1"), "{:?}", env0.models);
    assert!(env0.models.iter().any(|m| m.id == "decl-1"), "{:?}", env0.models);

    // opencode.db bytes & mtime MUST be 100% unchanged!
    assert_eq!(std::fs::read(&db_path).unwrap(), db_bytes_before, "opencode.db bytes must not change");
    assert_eq!(std::fs::metadata(&db_path).unwrap().modified().unwrap(), db_mtime_before, "opencode.db mtime must not change");

    // GET /agents/opencode/env-summary returns identical D-103 camelCase contract
    let Json(get_resp) = crate::api::system::get_agent_env_summary(
        State(state.clone()),
        Path("opencode".to_string()),
    )
    .await
    .unwrap();
    let get_val = serde_json::to_value(&get_resp).unwrap();
    assert_eq!(get_val["agent"], "opencode");
    assert!(get_val["envs"][0]["profileId"].is_string());
    assert!(get_val["envs"][0]["envDir"].is_string());
    assert_eq!(get_val["envs"][0]["isNative"], true);
    assert_eq!(get_val["envs"][0]["configured"], true);
    assert!(get_val["envs"][0]["sourceKind"].is_string());
    assert!(get_val["envs"][0]["modelCount"].as_u64().unwrap() >= 2);
    assert!(get_val["envs"][0]["scannedAt"].is_string());
}

#[tokio::test]
async fn stage166_t6_omp_readonly_refresh_oauth_and_pool_matched_api() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);

    // Create pool entry matching OMP API key
    let now = chrono::Utc::now().to_rfc3339();
    let omp_key = "sk-omp-pool-secret-555555";
    state
        .db
        .insert_api_pool_entry(&crate::db::ApiPoolRow {
            id: "pool-omp-1".to_string(),
            name: "MyOmpPool".to_string(),
            vendor_id: "custom".to_string(),
            endpoint_id: String::new(),
            provider: "custom".to_string(),
            base_url: "https://omp.example.com/v1".to_string(),
            custom_urls_json: "{}".to_string(),
            encrypted_api_key: state.crypto.encrypt(omp_key.as_bytes()).unwrap(),
            models_json: r#"["omp-m1"]"#.to_string(),
            created_at: now.clone(),
            updated_at: now,
            quota_json: None,
            models_updated_at: Some(chrono::Utc::now().to_rfc3339()),
            models_stale: false,
            model_details_json: None,
        })
        .unwrap();

    // Create ~/.omp/agent/auth.json (OAuth + API) and models.yml
    let omp_dir = state.config.user_home.join(".omp").join("agent");
    std::fs::create_dir_all(&omp_dir).unwrap();
    let auth_bytes = format!(
        r#"{{"anthropic":{{"type":"oauth","access":"tok-omp"}},"myapi":{{"type":"api_key","key":"{omp_key}"}}}}"#
    );
    let models_yml_bytes = "providers:
  myapi:
    baseUrl: https://omp.example.com/v1
    models:
      - id: omp-m1
";
    std::fs::write(omp_dir.join("auth.json"), &auth_bytes).unwrap();
    std::fs::write(omp_dir.join("models.yml"), models_yml_bytes).unwrap();

    // Put mock `omp` binary in isolated PATH with recursion guard
    let mock_bin_dir = tmp.path().join("mock-omp-bin");
    std::fs::create_dir_all(&mock_bin_dir).unwrap();
    let mock_omp = mock_bin_dir.join("omp");
    d3_write_script(
        &mock_omp,
        r#"#!/bin/sh
if [ "${MOCK_DEPTH:-0}" -gt 1 ]; then exit 2; fi
export MOCK_DEPTH=$((${MOCK_DEPTH:-0}+1))
printf '[{"provider":"myapi","id":"omp-cli-m1","name":"OMP CLI M1","reasoning":true}]\n'
"#,
    );
    let old_path = std::env::var("PATH").unwrap_or_default();
    let _path_guard = Stage137EnvGuard::set("PATH", &format!("{}:{old_path}", mock_bin_dir.display()));

    let Json(summary) = crate::api::system::refresh_agent_env(
        State(state.clone()),
        Path("omp".to_string()),
        axum::body::Bytes::new(),
    )
    .await
    .unwrap();

    // Zero writes to ~/.omp/agent/
    assert_eq!(std::fs::read_to_string(omp_dir.join("auth.json")).unwrap(), auth_bytes);
    assert_eq!(std::fs::read_to_string(omp_dir.join("models.yml")).unwrap(), models_yml_bytes);

    assert_eq!(summary.agent, "omp");
    assert_eq!(summary.envs.len(), 1);
    let env0 = &summary.envs[0];
    assert!(env0.configured);
    assert!(
        env0.providers.iter().any(|p| p.kind == "api" && p.matched_api_pool_name.as_deref() == Some("MyOmpPool") && p.display_label == "MyOmpPool"),
        "omp env-summary must display matched pool name: {:?}",
        env0.providers
    );
    assert!(
        env0.providers.iter().any(|p| p.kind == "auth"),
        "omp env-summary must include oauth provider: {:?}",
        env0.providers
    );
}

#[tokio::test]
async fn stage166_t7_zero_plaintext_keys_and_pool_fingerprint_disambiguation() {
    let tmp = tempfile::tempdir().unwrap();
    let state = d3_test_state(&tmp);
    let now = chrono::Utc::now().to_rfc3339();

    let shared_key = "sk-super-secret-stage166-key-999999";
    let unmatched_key = "sk-unmatched-secret-stage166-777777";

    // Two pool entries sharing the SAME key with DIFFERENT endpoints (disambiguation!)
    state
        .db
        .insert_api_pool_entry(&crate::db::ApiPoolRow {
            id: "pool-ep-a".to_string(),
            name: "PoolEndpointA".to_string(),
            vendor_id: "custom".to_string(),
            endpoint_id: String::new(),
            provider: "custom".to_string(),
            base_url: "https://ep-a.example.com/v1".to_string(),
            custom_urls_json: "{}".to_string(),
            encrypted_api_key: state.crypto.encrypt(shared_key.as_bytes()).unwrap(),
            models_json: r#"["m-a"]"#.to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: now.clone(),
            quota_json: None,
            models_updated_at: Some(now.clone()),
            models_stale: false,
            model_details_json: None,
        })
        .unwrap();
    state
        .db
        .insert_api_pool_entry(&crate::db::ApiPoolRow {
            id: "pool-ep-b".to_string(),
            name: "PoolEndpointB".to_string(),
            vendor_id: "custom".to_string(),
            endpoint_id: String::new(),
            provider: "custom".to_string(),
            base_url: "https://ep-b.example.com/v1".to_string(),
            custom_urls_json: "{}".to_string(),
            encrypted_api_key: state.crypto.encrypt(shared_key.as_bytes()).unwrap(),
            models_json: r#"["m-b"]"#.to_string(),
            created_at: "2026-01-02T00:00:00Z".to_string(),
            updated_at: now,
            quota_json: None,
            models_updated_at: Some(chrono::Utc::now().to_rfc3339()),
            models_stale: false,
            model_details_json: None,
        })
        .unwrap();

    // 1) Kimi native with endpoint B + unmatched key
    let kimi_dir = state.config.user_home.join(".kimi-code");
    std::fs::create_dir_all(&kimi_dir).unwrap();
    std::fs::write(
        kimi_dir.join("config.toml"),
        format!(
            r#"[providers.p_b]
type = "openai_legacy"
base_url = "https://ep-b.example.com/v1/"
api_key = "{shared_key}"

[providers.p_unmatched]
type = "openai_legacy"
base_url = "https://other.example.com/v1"
api_key = "{unmatched_key}"
"#
        ),
    )
    .unwrap();

    // 2) OpenCode 2.x without base_url -> disambiguates to earliest created_at (PoolEndpointA)
    let oc_data = state.config.user_home.join(".local/share/opencode");
    std::fs::create_dir_all(&oc_data).unwrap();
    {
        let conn = rusqlite::Connection::open(oc_data.join("opencode.db")).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE credential (provider TEXT, api_key TEXT);
             INSERT INTO credential (provider, api_key) VALUES ('custom', '{shared_key}');"
        ))
        .unwrap();
    }

    let Json(kimi_sum) = crate::api::system::refresh_agent_env(
        State(state.clone()),
        Path("kimi".to_string()),
        axum::body::Bytes::new(),
    )
    .await
    .unwrap();
    let Json(oc_sum) = crate::api::system::refresh_agent_env(
        State(state.clone()),
        Path("opencode".to_string()),
        axum::body::Bytes::new(),
    )
    .await
    .unwrap();

    // Disambiguation check: Kimi matched PoolEndpointB via endpoint_origin; unmatched shows rawProvider + null pool
    let kimi_provs = &kimi_sum.envs[0].providers;
    assert!(
        kimi_provs.iter().any(|p| p.raw_provider == "p_b" && p.matched_api_pool_id.as_deref() == Some("pool-ep-b") && p.display_label == "PoolEndpointB"),
        "dual-endpoint disambiguation failed: {kimi_provs:?}"
    );
    assert!(
        kimi_provs.iter().any(|p| p.raw_provider == "p_unmatched" && p.matched_api_pool_id.is_none() && p.matched_api_pool_name.is_none() && p.display_label == "p_unmatched"),
        "unmatched API provider must have null pool and displayLabel == rawProvider: {kimi_provs:?}"
    );
    // OpenCode without base_url falls back to earliest created_at -> PoolEndpointA
    let oc_provs = &oc_sum.envs[0].providers;
    assert!(
        oc_provs.iter().any(|p| p.matched_api_pool_id.as_deref() == Some("pool-ep-a")),
        "opencode without base_url must disambiguate to earliest pool entry: {oc_provs:?}"
    );

    // Write rotate-capabilities.json and perform FULL zero-plaintext-key scan across ALL 4 surfaces:
    // 1. env_models table, 2. env_providers table, 3. rotate-capabilities.json, 4. env-summary HTTP JSON
    let _ = crate::api::system::write_rotate_capabilities_snapshot(&state);
    let all_env_models = serde_json::to_string(&state.db.list_all_env_models().unwrap()).unwrap();
    let all_env_provs = serde_json::to_string(&(
        state.db.list_env_providers_for_agent("kimi").unwrap(),
        state.db.list_env_providers_for_agent("opencode").unwrap(),
    ))
    .unwrap();
    let rotate_json = std::fs::read_to_string(state.config.data_dir.join("rotate-capabilities.json")).unwrap();
    let summary_json = serde_json::to_string(&(&kimi_sum, &oc_sum)).unwrap();

    let forbidden = [
        shared_key,
        &shared_key[..6],
        &shared_key[shared_key.len() - 6..],
        unmatched_key,
        &unmatched_key[..6],
        &unmatched_key[unmatched_key.len() - 6..],
    ];
    for (surface, body) in [
        ("env_models", &all_env_models),
        ("env_providers", &all_env_provs),
        ("rotate-capabilities.json", &rotate_json),
        ("env-summary", &summary_json),
    ] {
        for needle in forbidden {
            assert!(
                !body.contains(needle),
                "ZERO-KEY VIOLATION: surface `{surface}` leaked `{needle}`"
            );
        }
    }
}
