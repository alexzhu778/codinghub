    use super::*;
    use chrono::Utc;
    use tempfile::tempdir;

    #[test]
    fn crud_profiles_backups_instances_works() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let p1 = ProfileRow {
            summary: ProfileSummary {
                id: "p1".into(),
                agent: AgentKind::Claude,
                name: "Work".into(),
                auth_kind: AuthKind::ApiKey,
                base_url: Some("https://api.anthropic.com".into()),
                model: Some("claude-sonnet-4".into()),
                credential_hint: Some("sk-ant...1234".into()),
                tags: vec!["work".into()],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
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
            encrypted_payload: b"encrypted".to_vec(),
        };
        db.insert_profile(&p1).unwrap();
        db.set_active_default(AgentKind::Claude, "p1", &now).unwrap();

        let active = db.get_active_default(AgentKind::Claude).unwrap().unwrap();
        assert_eq!(active.id, "p1");
        assert!(active.is_active_default);

        let (total, by_agent) = db.count_profiles_by_agent().unwrap();
        assert_eq!(total, 1);
        assert_eq!(by_agent.get(&AgentKind::Claude).copied(), Some(1));
    }

    // I-043：`clear_active_default_for_agent` 只翻标志位——返回受影响行数、
    // 幂等（第二次调用 0 行）、其他 agent 不受影响、profile 行永不删除。
    #[test]
    fn clear_active_default_for_agent_flips_flag_only_and_is_idempotent() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let row = ProfileRow {
            summary: ProfileSummary {
                id: "flag-1".into(),
                agent: AgentKind::Omp,
                name: "Omp Flag".into(),
                auth_kind: AuthKind::ApiKey,
                base_url: None,
                model: None,
                credential_hint: Some("om...p".into()),
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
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
            encrypted_payload: b"encrypted".to_vec(),
        };
        db.insert_profile(&row).unwrap();
        db.set_active_default(AgentKind::Omp, "flag-1", &now).unwrap();

        assert_eq!(db.clear_active_default_for_agent(AgentKind::Omp).unwrap(), 1);
        // 幂等：标志已为 0，第二次调用 0 行。
        assert_eq!(db.clear_active_default_for_agent(AgentKind::Omp).unwrap(), 0);
        // 其他 agent：0 行。
        assert_eq!(db.clear_active_default_for_agent(AgentKind::Claude).unwrap(), 0);
        // 行仍在（只翻标志，不删行）。
        let kept = db.get_profile("flag-1").unwrap().expect("row must survive");
        assert!(!kept.summary.is_active_default);
    }

    #[test]
    fn legacy_profiles_table_migrates_without_losing_rows() {
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("legacy.db");
        let now = Utc::now().to_rfc3339();

        // Create legacy schema WITHOUT quota_json / quota_updated_at
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE profiles (
                    id TEXT PRIMARY KEY,
                    agent TEXT NOT NULL,
                    name TEXT NOT NULL,
                    auth_kind TEXT NOT NULL,
                    base_url TEXT,
                    model TEXT,
                    credential_hint TEXT,
                    tags_json TEXT NOT NULL,
                    notes TEXT,
                    encrypted_payload BLOB NOT NULL,
                    is_active_default INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    last_checked_at TEXT,
                    last_check_status TEXT,
                    last_check_message TEXT
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO profiles (
                    id, agent, name, auth_kind, tags_json, encrypted_payload, is_active_default, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)",
                params!["legacy-1", "claude", "Legacy Claude", "oauth", "[]", b"old-blob".to_vec(), now],
            )
            .unwrap();
        }

        let db = Db::open(&db_path).unwrap();
        let row = db.get_profile("legacy-1").unwrap().expect("legacy row preserved");
        assert_eq!(row.summary.name, "Legacy Claude");
        assert!(row.summary.quota.is_none());

        let snap = QuotaSnapshot {
            supported: true,
            plan_tier: Some("Pro".into()),
            account_email: Some("dev@example.com".into()),
            windows: vec![crate::models::QuotaWindow {
                id: "five_hour".into(),
                label: "5 小时会话".into(),
                group: None,
                remaining_percent: 80,
                reset_at: Some(now.clone()),
                detail: None, balance_text: None,
            }],
            is_forbidden: false,
            error: None,
            updated_at: now.clone(),
        };
        db.update_quota("legacy-1", &snap).unwrap();
        db.update_payload("legacy-1", b"new-blob", Some("dev@example.com"), &now)
            .unwrap();

        let updated = db.get_profile("legacy-1").unwrap().unwrap();
        assert_eq!(updated.encrypted_payload, b"new-blob");
        assert_eq!(updated.summary.credential_hint.as_deref(), Some("dev@example.com"));
        let q = updated.summary.quota.expect("quota persisted");
        assert_eq!(q.plan_tier.as_deref(), Some("Pro"));
        assert_eq!(q.windows[0].remaining_percent, 80);
    }

    // 076 S1 (I-107)：`clear_quota` 只清 `quota_json`/`quota_updated_at` 两列，
    // `credential_hint` / `name` / `encrypted_payload` 及其他字段零触碰；幂等。
    #[test]
    fn clear_quota_nulls_quota_columns_only_and_is_idempotent() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let row = ProfileRow {
            summary: ProfileSummary {
                id: "stale-1".into(),
                agent: AgentKind::Claude,
                name: "Stale Quota".into(),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: None,
                credential_hint: Some("old@example.com".into()),
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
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
            encrypted_payload: b"encrypted-stale-blob".to_vec(),
        };
        db.insert_profile(&row).unwrap();
        let snap = QuotaSnapshot {
            supported: true,
            plan_tier: Some("Starter Quota".into()),
            account_email: Some("old@example.com".into()),
            windows: vec![crate::models::QuotaWindow {
                id: "five_hour".into(),
                label: "5 小时会话".into(),
                group: None,
                remaining_percent: 100,
                reset_at: Some(now.clone()),
                detail: None, balance_text: None,
            }],
            is_forbidden: false,
            error: None,
            updated_at: now.clone(),
        };
        db.update_quota("stale-1", &snap).unwrap();
        assert!(db.get_profile("stale-1").unwrap().unwrap().summary.quota.is_some());

        db.clear_quota("stale-1").unwrap();
        let cleared = db.get_profile("stale-1").unwrap().unwrap();
        assert!(cleared.summary.quota.is_none(), "quota_json 必须清为 NULL");
        assert_eq!(
            cleared.summary.last_checked_at, None,
            "检测列不得被触碰"
        );
        assert_eq!(
            cleared.summary.credential_hint.as_deref(),
            Some("old@example.com"),
            "credential_hint 不得被触碰"
        );
        assert_eq!(cleared.summary.name, "Stale Quota", "name 不得被触碰");
        assert_eq!(
            cleared.encrypted_payload,
            b"encrypted-stale-blob",
            "encrypted_payload 绝不可改"
        );

        // 幂等：二次清零仍成功。
        db.clear_quota("stale-1").unwrap();
        assert!(db.get_profile("stale-1").unwrap().unwrap().summary.quota.is_none());
    }

    #[test]
    fn update_runtime_settings_preserves_payload_and_roundtrips() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let payload_bytes = b"encrypted-secret-blob-0123456789".to_vec();
        let p1 = ProfileRow {
            summary: ProfileSummary {
                id: "rt-1".into(),
                agent: AgentKind::Claude,
                name: "Runtime".into(),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: None,
                credential_hint: Some("ab...cd".into()),
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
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
            encrypted_payload: payload_bytes.clone(),
        };
        db.insert_profile(&p1).unwrap();

        let settings = ProfileRuntimeSettings {
            default_model: Some("claude-sonnet-4".into()),
            default_thinking_level: Some("high".into()),
            model_thinking_levels: HashMap::from([("gpt-5".to_string(), "medium".to_string())]),
            subagent_model: Some("explore".into()),
            subagent_thinking_level: None,
            auto_compact_enabled: Some(true),
            auto_compact_trigger_tokens: Some(600_000),
            auto_compact_keep_recent_tokens: Some(20_000),
            model_compact_overrides: HashMap::from([("gpt-5".to_string(), 120_000)]),
            ..Default::default()
        };
        assert!(!settings.is_empty());
        let updated_at = Utc::now().to_rfc3339();
        assert!(db
            .update_runtime_settings("rt-1", Some(&settings), &updated_at)
            .unwrap());

        let row = db.get_profile("rt-1").unwrap().expect("row exists");
        // encrypted_payload must stay byte-for-byte identical.
        assert_eq!(row.encrypted_payload, payload_bytes);
        assert_eq!(row.summary.updated_at, updated_at);
        assert_eq!(row.summary.runtime_settings.as_ref(), Some(&settings));

        // Clearing settings also must not touch the encrypted payload.
        let cleared_at = Utc::now().to_rfc3339();
        assert!(db.update_runtime_settings("rt-1", None, &cleared_at).unwrap());
        let cleared = db.get_profile("rt-1").unwrap().unwrap();
        assert!(cleared.summary.runtime_settings.is_none());
        assert_eq!(cleared.encrypted_payload, payload_bytes);
        assert_eq!(cleared.summary.updated_at, cleared_at);
        assert!(!db
            .update_runtime_settings("missing-id", None, &cleared_at)
            .unwrap());
    }

    #[test]
    fn update_runtime_settings_and_model_syncs_model_column_and_preserves_payload() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let payload_bytes = b"encrypted-secret-blob-model-sync-0123456789".to_vec();
        let p1 = ProfileRow {
            summary: ProfileSummary {
                id: "rt-model-1".into(),
                agent: AgentKind::Codex,
                name: "Runtime Model".into(),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: Some("old-plain-model".into()),
                credential_hint: None,
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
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
            encrypted_payload: payload_bytes.clone(),
        };
        db.insert_profile(&p1).unwrap();

        let settings = ProfileRuntimeSettings {
            default_model: Some("gpt-5.1-codex".into()),
            ..Default::default()
        };
        assert!(!settings.is_empty());

        // Syncing a model writes both the plain `model` column and the
        // runtime settings JSON; the encrypted payload stays byte-identical.
        let synced_at = Utc::now().to_rfc3339();
        assert!(db
            .update_runtime_settings_and_model(
                "rt-model-1",
                Some(&settings),
                Some(Some("gpt-5.1-codex")),
                &synced_at
            )
            .unwrap());
        let row = db.get_profile("rt-model-1").unwrap().expect("row exists");
        assert_eq!(row.summary.model.as_deref(), Some("gpt-5.1-codex"));
        assert_eq!(row.summary.runtime_settings.as_ref(), Some(&settings));
        assert_eq!(row.summary.updated_at, synced_at);
        assert_eq!(row.encrypted_payload, payload_bytes);

        // `Some(None)` clears the plain `model` column, still without
        // touching the encrypted payload.
        let cleared_at = Utc::now().to_rfc3339();
        assert!(db
            .update_runtime_settings_and_model("rt-model-1", None, Some(None), &cleared_at)
            .unwrap());
        let row = db.get_profile("rt-model-1").unwrap().unwrap();
        assert_eq!(row.summary.model, None);
        assert!(row.summary.runtime_settings.is_none());
        assert_eq!(row.encrypted_payload, payload_bytes);

        // `sync_model = None` must behave exactly like
        // `update_runtime_settings`: the plain `model` column is untouched.
        let keep_at = Utc::now().to_rfc3339();
        assert!(db
            .update_runtime_settings_and_model(
                "rt-model-1",
                Some(&settings),
                None,
                &keep_at
            )
            .unwrap());
        let row = db.get_profile("rt-model-1").unwrap().unwrap();
        assert_eq!(row.summary.model, None);
        assert_eq!(row.summary.runtime_settings.as_ref(), Some(&settings));
        assert_eq!(row.summary.updated_at, keep_at);
        assert_eq!(row.encrypted_payload, payload_bytes);

        assert!(!db
            .update_runtime_settings_and_model(
                "missing-id",
                Some(&settings),
                Some(Some("x")),
                &keep_at
            )
            .unwrap());
    }

    #[test]
    fn legacy_table_migrates_runtime_settings_json_column() {
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("legacy-rt.db");
        let now = Utc::now().to_rfc3339();

        // Legacy schema predating the quota and runtime-settings columns.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE profiles (
                    id TEXT PRIMARY KEY,
                    agent TEXT NOT NULL,
                    name TEXT NOT NULL,
                    auth_kind TEXT NOT NULL,
                    base_url TEXT,
                    model TEXT,
                    credential_hint TEXT,
                    tags_json TEXT NOT NULL,
                    notes TEXT,
                    encrypted_payload BLOB NOT NULL,
                    is_active_default INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    last_checked_at TEXT,
                    last_check_status TEXT,
                    last_check_message TEXT
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO profiles (
                    id, agent, name, auth_kind, tags_json, encrypted_payload, is_active_default, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)",
                params!["legacy-rt", "claude", "Legacy RT", "oauth", "[]", b"legacy-blob".to_vec(), now],
            )
            .unwrap();
        }

        let db = Db::open(&db_path).unwrap();
        let row = db
            .get_profile("legacy-rt")
            .unwrap()
            .expect("legacy row preserved");
        assert_eq!(row.encrypted_payload, b"legacy-blob");
        assert!(row.summary.runtime_settings.is_none());

        let settings = ProfileRuntimeSettings {
            default_model: Some("sonnet".into()),
            ..Default::default()
        };
        let updated_at = Utc::now().to_rfc3339();
        assert!(db
            .update_runtime_settings("legacy-rt", Some(&settings), &updated_at)
            .unwrap());
        let updated = db.get_profile("legacy-rt").unwrap().unwrap();
        assert_eq!(updated.encrypted_payload, b"legacy-blob");
        assert_eq!(updated.summary.runtime_settings.as_ref(), Some(&settings));
        assert_eq!(updated.summary.updated_at, updated_at);
    }

    // I-029：cached_models_json 持久化模型缓存 set/get 往返（含显式空列表
    // 与清空），且 payload / runtime-settings 更新绝不冲掉该列。
    #[test]
    fn cached_models_json_roundtrip_and_survives_other_updates() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("cached-models.db")).unwrap();
        let now = Utc::now().to_rfc3339();
        let row = ProfileRow {
            summary: ProfileSummary {
                id: "cache-1".into(),
                agent: AgentKind::Claude,
                name: "Cache".into(),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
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
            encrypted_payload: b"payload-blob".to_vec(),
        };
        db.insert_profile(&row).unwrap();
        assert_eq!(db.get_profile_cached_models("cache-1").unwrap(), None);

        let models = vec![RuntimeModelOption {
            id: "claude-fake-9".into(),
            name: Some("Fake 9".into()),
            context_window: Some(200_000),
            reasoning_levels: Some(vec!["low".into(), "high".into()]),
        }];
        db.set_profile_cached_models("cache-1", Some(&models)).unwrap();
        assert_eq!(db.get_profile_cached_models("cache-1").unwrap(), Some(models.clone()));
        // 行映射同步带出（get_profile 路径）。
        let fetched = db.get_profile("cache-1").unwrap().unwrap();
        assert_eq!(fetched.summary.cached_models.as_deref(), Some(models.as_slice()));

        // payload 回写（update_payload）与 runtime-settings 写入都不冲掉该列。
        db.update_payload("cache-1", b"new-blob", None, &now).unwrap();
        assert_eq!(
            db.get_profile_cached_models("cache-1").unwrap().as_deref(),
            Some(models.as_slice())
        );
        let settings = ProfileRuntimeSettings {
            default_model: Some("sonnet".into()),
            ..Default::default()
        };
        db.update_runtime_settings("cache-1", Some(&settings), &now)
            .unwrap();
        assert_eq!(
            db.get_profile_cached_models("cache-1").unwrap().as_deref(),
            Some(models.as_slice())
        );

        // 显式空列表与清空语义：Some(&[]) 保留为空列表，None 清列为 NULL。
        db.set_profile_cached_models("cache-1", Some(&[])).unwrap();
        assert_eq!(db.get_profile_cached_models("cache-1").unwrap(), Some(Vec::new()));
        db.set_profile_cached_models("cache-1", None).unwrap();
        assert_eq!(db.get_profile_cached_models("cache-1").unwrap(), None);
    }

    // I-029：老库（无 cached_models_json 列）经幂等 ALTER TABLE 迁移后即可
    // 读写，且既有行零丢失。
    // I-048：独立 github_accounts 表 CRUD / 激活切换（全清再置一）/
    // 验活刷新（成功刷新身份并清错、失败只记 last_error）与删除往返。
    #[test]
    fn github_accounts_crud_and_activation_work() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("github.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let make_row = |id: &str, label: &str, login: &str| GitHubAccountRow {
            id: id.into(),
            label: label.into(),
            login: login.into(),
            display_name: Some(format!("Mock {login}")),
            email: Some(format!("{login}@example.com")),
            auth_kind: "pat".into(),
            scopes: "repo read:user workflow".into(),
            token_hint: "ghp_...5678".into(),
            encrypted_token: format!("encrypted-{id}"),
            git_user_name: Some("Alice A".into()),
            git_user_email: Some("alice@example.com".into()),
            is_active: false,
            created_at: now.clone(),
            updated_at: now.clone(),
            last_verified_at: Some(now.clone()),
            last_error: None,
        };
        db.insert_github_account(&make_row("gh-1", "work", "octo-a")).unwrap();
        db.insert_github_account(&make_row("gh-2", "home", "octo-b")).unwrap();

        assert_eq!(db.list_github_accounts().unwrap().len(), 2);
        assert!(db.get_github_account("gh-1").unwrap().is_some());
        assert!(db.get_github_account("missing").unwrap().is_none());

        db.set_active_github_account("gh-1", &now).unwrap();
        assert!(db.get_github_account("gh-1").unwrap().unwrap().is_active);
        assert!(!db.get_github_account("gh-2").unwrap().unwrap().is_active);
        // 切号：先全清再置一。
        db.set_active_github_account("gh-2", &now).unwrap();
        assert!(!db.get_github_account("gh-1").unwrap().unwrap().is_active);
        assert!(db.get_github_account("gh-2").unwrap().unwrap().is_active);
        assert!(db.set_active_github_account("missing", &now).is_err());

        let mut renamed = db.get_github_account("gh-1").unwrap().unwrap();
        renamed.label = "renamed".into();
        renamed.git_user_name = None;
        assert!(db.update_github_account(&renamed).unwrap());
        let reread = db.get_github_account("gh-1").unwrap().unwrap();
        assert_eq!(reread.label, "renamed");
        assert_eq!(reread.git_user_name, None);
        assert!(!db.update_github_account(&make_row("missing", "x", "y")).unwrap());

        // 验活刷新：成功路径刷新身份并清空 last_error。
        db.update_github_account_verification(
            "gh-1",
            Some(&now),
            Some("octo-a2"),
            Some("Renamed"),
            Some("octo-a2@example.com"),
            Some("repo"),
            Some("ghp_...aaaa"),
            None,
        )
        .unwrap();
        let verified = db.get_github_account("gh-1").unwrap().unwrap();
        assert_eq!(verified.login, "octo-a2");
        assert_eq!(verified.last_error, None);
        // 失败路径：身份与验活时间原样保留，只记 last_error。
        db.update_github_account_verification(
            "gh-1",
            None,
            None,
            None,
            None,
            None,
            None,
            Some("GitHub token 验活失败（HTTP 401）"),
        )
        .unwrap();
        let failed = db.get_github_account("gh-1").unwrap().unwrap();
        assert_eq!(failed.login, "octo-a2");
        assert_eq!(failed.last_verified_at.as_deref(), Some(now.as_str()));
        assert_eq!(
            failed.last_error.as_deref(),
            Some("GitHub token 验活失败（HTTP 401）")
        );

        assert!(db.delete_github_account("gh-1").unwrap());
        assert!(!db.delete_github_account("gh-1").unwrap());
        assert_eq!(db.list_github_accounts().unwrap().len(), 1);
    }

    #[test]
    fn legacy_table_migrates_cached_models_json_column() {
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("legacy-cached.db");
        let now = Utc::now().to_rfc3339();

        // 老表：有 runtime_settings_json、缺 cached_models_json。
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE profiles (
                    id TEXT PRIMARY KEY,
                    agent TEXT NOT NULL,
                    name TEXT NOT NULL,
                    auth_kind TEXT NOT NULL,
                    base_url TEXT,
                    model TEXT,
                    credential_hint TEXT,
                    tags_json TEXT NOT NULL,
                    notes TEXT,
                    encrypted_payload BLOB NOT NULL,
                    is_active_default INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    last_checked_at TEXT,
                    last_check_status TEXT,
                    last_check_message TEXT,
                    quota_json TEXT,
                    quota_updated_at TEXT,
                    runtime_settings_json TEXT
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO profiles (
                    id, agent, name, auth_kind, tags_json, encrypted_payload, is_active_default, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)",
                params!["legacy-cached", "claude", "Legacy Cached", "oauth", "[]", b"legacy-blob".to_vec(), now],
            )
            .unwrap();
        }

        let db = Db::open(&db_path).unwrap();
        let row = db
            .get_profile("legacy-cached")
            .unwrap()
            .expect("legacy row preserved");
        assert_eq!(row.encrypted_payload, b"legacy-blob");
        assert!(row.summary.cached_models.is_none());

        let models = vec![RuntimeModelOption {
            id: "legacy-model".into(),
            name: None,
            context_window: None,
            reasoning_levels: None,
        }];
        db.set_profile_cached_models("legacy-cached", Some(&models)).unwrap();
        assert_eq!(
            db.get_profile_cached_models("legacy-cached").unwrap(),
            Some(models)
        );
    }

    #[test]
    fn backup_restore_base_dir_roundtrip_and_legacy_migration() {
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("legacy-backups.db");
        let now = Utc::now().to_rfc3339();

        // Legacy backups table without restore_base_dir + one old row.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE backups (
                    id TEXT PRIMARY KEY,
                    agent TEXT NOT NULL,
                    reason TEXT NOT NULL,
                    backup_dir TEXT NOT NULL,
                    files_json TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO backups (id, agent, reason, backup_dir, files_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    "legacy-backup",
                    "claude",
                    "activate:old",
                    "/data/backups/claude/old",
                    r#"["settings.json"]"#,
                    now
                ],
            )
            .unwrap();
        }

        let db = Db::open(&db_path).unwrap();
        let legacy = db.get_backup("legacy-backup").unwrap().expect("legacy row");
        assert!(legacy.restore_base_dir.is_none());

        let with_root = BackupRecord {
            id: "new-backup".into(),
            agent: AgentKind::Claude,
            reason: "activate:new".into(),
            backup_dir: "/data/backups/claude/new".into(),
            files: vec!["settings.json".into()],
            created_at: now.clone(),
            restore_base_dir: Some("/data/claude-accounts/account-api".into()),
        };
        db.insert_backup(&with_root).unwrap();
        let fetched = db.get_backup("new-backup").unwrap().expect("new row");
        assert_eq!(
            fetched.restore_base_dir.as_deref(),
            Some("/data/claude-accounts/account-api")
        );
        assert_eq!(fetched.files, vec!["settings.json".to_string()]);

        let listed = db.list_backups().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|b| b.id == "legacy-backup" && b.restore_base_dir.is_none()));
        assert!(listed
            .iter()
            .any(|b| b.id == "new-backup" && b.restore_base_dir.as_deref() == Some("/data/claude-accounts/account-api")));

        // Reopening an already-migrated database stays idempotent.
        let reopened = Db::open(&db_path).unwrap();
        assert_eq!(
            reopened.get_backup("new-backup").unwrap().unwrap().restore_base_dir.as_deref(),
            Some("/data/claude-accounts/account-api")
        );
    }

    // 阶段 136 S1a：老库 api_pool（无 models_updated_at / models_stale 两列）
    // 经幂等 ALTER TABLE 迁移后既有行零丢失，新行可正常读写两列。
    #[test]
    fn legacy_api_pool_table_migrates_models_freshness_columns() {
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("legacy-pool.db");
        let now = Utc::now().to_rfc3339();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE api_pool (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    vendor_id TEXT NOT NULL,
                    endpoint_id TEXT NOT NULL DEFAULT '',
                    provider TEXT NOT NULL,
                    base_url TEXT NOT NULL DEFAULT '',
                    custom_urls_json TEXT NOT NULL DEFAULT '{}',
                    encrypted_api_key TEXT NOT NULL,
                    models_json TEXT NOT NULL DEFAULT '[]',
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    quota_json TEXT
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO api_pool (
                    id, name, vendor_id, endpoint_id, provider, base_url,
                    custom_urls_json, encrypted_api_key, models_json,
                    created_at, updated_at, quota_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, NULL)",
                params![
                    "legacy-pool-1",
                    "Legacy Pool",
                    "custom",
                    "manual",
                    "custom",
                    "https://relay.example.test/v1",
                    "{}",
                    "ciphertext-legacy",
                    r#"["legacy-model"]"#,
                    now,
                ],
            )
            .unwrap();
        }

        let db = Db::open(&db_path).unwrap();
        let legacy = db
            .get_api_pool_entry("legacy-pool-1")
            .unwrap()
            .expect("legacy pool row preserved");
        assert_eq!(legacy.models_json, r#"["legacy-model"]"#);
        assert_eq!(legacy.models_updated_at, None);
        assert!(!legacy.models_stale);
        // 阶段 137 S1：老库无 model_details_json 列时迁移后为 None（读取方兜底构造）。
        assert_eq!(legacy.model_details_json, None);

        // 迁移后新列可写、单事务刷新把陈旧标记清零并记录时刻。
        let mut stale_now = legacy.clone();
        stale_now.models_stale = true;
        assert!(db.update_api_pool_entry(&stale_now).unwrap());
        assert!(db.get_api_pool_entry("legacy-pool-1").unwrap().unwrap().models_stale);
        assert_eq!(
            db.refresh_api_pool_models_tx(
                "legacy-pool-1",
                &stale_now.vendor_id,
                &stale_now.endpoint_id,
                &stale_now.custom_urls_json,
                &stale_now.updated_at,
                r#"["fresh-model"]"#,
                &now,
                &now,
                &[],
            )
            .unwrap(),
            RefreshPoolModelsOutcome::Updated
        );
        let refreshed = db.get_api_pool_entry("legacy-pool-1").unwrap().unwrap();
        assert_eq!(refreshed.models_json, r#"["fresh-model"]"#);
        assert_eq!(refreshed.models_updated_at.as_deref(), Some(now.as_str()));
        assert!(!refreshed.models_stale);

        // 重开已迁移库幂等。
        let reopened = Db::open(&db_path).unwrap();
        assert_eq!(
            reopened.get_api_pool_entry("legacy-pool-1").unwrap().unwrap().models_json,
            r#"["fresh-model"]"#
        );

        // 带明细的刷新事务把 model_details_json 与 models_json 一同落盘，
        // models_json 仍是纯 Vec<String> 格式（旧版可读）。
        let before = reopened.get_api_pool_entry("legacy-pool-1").unwrap().unwrap();
        assert_eq!(
            reopened
                .refresh_api_pool_models_with_details_tx(
                    "legacy-pool-1",
                    &before.vendor_id,
                    &before.endpoint_id,
                    &before.custom_urls_json,
                    &before.updated_at,
                    r#"["fresh-model"]"#,
                    Some(r#"[{"id":"fresh-model","reasoningLevels":["low","high"]}]"#),
                    &now,
                    &now,
                    &[],
                )
                .unwrap(),
            RefreshPoolModelsOutcome::Updated
        );
        let with_details = reopened.get_api_pool_entry("legacy-pool-1").unwrap().unwrap();
        assert_eq!(
            with_details.model_details_json.as_deref(),
            Some(r#"[{"id":"fresh-model","reasoningLevels":["low","high"]}]"#)
        );
        assert_eq!(with_details.models_json, r#"["fresh-model"]"#);
        // 旧签名刷新保留既有明细列不清除。
        let before2 = with_details.clone();
        assert_eq!(
            reopened
                .refresh_api_pool_models_tx(
                    "legacy-pool-1",
                    &before2.vendor_id,
                    &before2.endpoint_id,
                    &before2.custom_urls_json,
                    &before2.updated_at,
                    r#"["fresh-model-2"]"#,
                    &now,
                    &now,
                    &[],
                )
                .unwrap(),
            RefreshPoolModelsOutcome::Updated
        );
        assert_eq!(
            reopened.get_api_pool_entry("legacy-pool-1").unwrap().unwrap().model_details_json,
            with_details.model_details_json
        );
    }

    // ---- Stage 139 S1（I-310 / I-309）TDD ----

    fn minimal_profile_row(id: &str) -> ProfileRow {
        ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent: AgentKind::Claude,
                name: "OrigName".to_string(),
                auth_kind: AuthKind::ApiKey,
                base_url: Some("https://api.example.com".to_string()),
                model: Some("m-orig".to_string()),
                credential_hint: Some("old-hint".to_string()),
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: "2026-12-13T00:00:00Z".to_string(),
                updated_at: "2026-12-13T00:00:00Z".to_string(),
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
            encrypted_payload: vec![1, 2, 3],
        }
    }

    #[test]
    fn i310_legacy_instances_table_migrates_launch_columns_and_preserves_on_upsert() {
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("legacy.db");
        // 老库：instances 无 launch_model / launch_effort 两列（旧版 schema）。
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE instances (
                    name TEXT PRIMARY KEY,
                    herdr_address TEXT,
                    agent TEXT NOT NULL,
                    profile_id TEXT NOT NULL,
                    profile_name TEXT NOT NULL,
                    cwd TEXT NOT NULL,
                    profile_dir TEXT NOT NULL,
                    extra_args_json TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO instances VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    "legacy-inst",
                    "t-old",
                    "claude",
                    "card-a",
                    "CardA",
                    "/tmp",
                    "/tmp/inst",
                    "[]",
                    "2026-12-13T00:00:00Z",
                ],
            )
            .unwrap();
        }

        let db = Db::open(&db_path).unwrap();
        // 老记录两列为 NULL，行为不变；旧 SELECT 列顺序仍可读。
        assert_eq!(
            db.get_instance_launch_override("legacy-inst").unwrap(),
            Some((None, None))
        );
        assert_eq!(db.get_instance("legacy-inst").unwrap().unwrap().profile_id, "card-a");

        // 写入新建时明确选择的模型/等级并回读。
        assert!(db
            .set_instance_launch_override("legacy-inst", Some("launch-m1"), Some("high"))
            .unwrap());
        assert_eq!(
            db.get_instance_launch_override("legacy-inst").unwrap(),
            Some((Some("launch-m1".to_string()), Some("high".to_string())))
        );

        // upsert_instance（重启写回记录）不得清掉两列。
        db.upsert_instance(&StoredInstanceRecord {
            name: "legacy-inst".to_string(),
            herdr_address: Some("t-new".to_string()),
            agent: AgentKind::Claude,
            profile_id: "card-a".to_string(),
            profile_name: "CardA".to_string(),
            cwd: "/tmp".to_string(),
            profile_dir: "/tmp/inst".to_string(),
            extra_args: vec![],
            created_at: "2026-12-13T01:00:00Z".to_string(),
        })
        .unwrap();
        assert_eq!(
            db.get_instance_launch_override("legacy-inst").unwrap(),
            Some((Some("launch-m1".to_string()), Some("high".to_string())))
        );

        // 清空两列（换号/目标变更语义）。
        assert!(db
            .set_instance_launch_override("legacy-inst", None, None)
            .unwrap());
        assert_eq!(
            db.get_instance_launch_override("legacy-inst").unwrap(),
            Some((None, None))
        );
        // 不存在的实例返回 None。
        assert_eq!(db.get_instance_launch_override("nope").unwrap(), None);

        // 重开幂等。
        let reopened = Db::open(&db_path).unwrap();
        assert_eq!(
            reopened.get_instance_launch_override("legacy-inst").unwrap(),
            Some((None, None))
        );
        assert_eq!(reopened.list_instances().unwrap().len(), 1);
    }

    #[test]
    fn i309_credential_hint_narrow_update_skips_row_trigger_and_preserves_rename() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        db.insert_profile(&minimal_profile_row("p-hint")).unwrap();

        // AFTER UPDATE OF 敏感整行列计数触发器：窄更新绝不触发。
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "CREATE TABLE update_counter (n INTEGER NOT NULL);
                 INSERT INTO update_counter VALUES (0);
                 CREATE TRIGGER trg_i309 AFTER UPDATE OF name, tags_json, notes, encrypted_payload, base_url, model
                 ON profiles BEGIN UPDATE update_counter SET n = n + 1; END;",
            )
            .unwrap();
        }
        let trigger_count = |db: &Db| -> i64 {
            let conn = db.conn.lock().unwrap();
            conn.query_row("SELECT n FROM update_counter", [], |r| r.get(0))
                .unwrap()
        };

        // 交错：先改名（触发器 +1 并生效），再做凭据提示窄更新——改名绝不丢失。
        assert!(db
            .update_profile_metadata("p-hint", Some("Renamed-139"), None, None)
            .unwrap());
        assert_eq!(trigger_count(&db), 1);
        let before = trigger_count(&db);
        assert!(db
            .update_profile_credential_hint(
                "p-hint",
                Some("new-hint@example.com"),
                "2026-12-13T02:00:00Z",
            )
            .unwrap());
        assert_eq!(
            trigger_count(&db),
            before,
            "credential_hint 窄更新绝不触发整行列 UPDATE 触发器"
        );

        let row = db.get_profile("p-hint").unwrap().unwrap();
        assert_eq!(row.summary.name, "Renamed-139", "交错改名绝不丢失");
        assert_eq!(
            row.summary.credential_hint.as_deref(),
            Some("new-hint@example.com")
        );
        assert_eq!(row.summary.updated_at, "2026-12-13T02:00:00Z");
        assert_eq!(row.summary.model.as_deref(), Some("m-orig"));

        // 再次窄更新计数仍不变。
        assert!(db
            .update_profile_credential_hint("p-hint", Some("third-hint"), "2026-12-13T03:00:00Z")
            .unwrap());
        assert_eq!(trigger_count(&db), before);
    }
