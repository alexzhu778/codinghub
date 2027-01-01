    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    fn payload_with_account_dir(value: &str) -> SecretPayload {
        let mut payload = SecretPayload::default();
        payload
            .extra_env
            .insert(ACCOUNT_DIR_ENV.to_string(), value.to_string());
        payload
    }

    #[test]
    fn builtin_manifests_cover_five_platforms() {
        let expected = [
            (AgentKind::Antigravity, "agy", "HOME", "AGY_SHIM_BYPASS", ".gemini/antigravity-cli", true),
            (AgentKind::Claude, "claude", "CLAUDE_CONFIG_DIR", "CLAUDE_SHIM_BYPASS", ".claude", false),
            (AgentKind::Codex, "codex", "CODEX_HOME", "CODEX_SHIM_BYPASS", ".codex", false),
            (AgentKind::Kimi, "kimi", "KIMI_CODE_HOME", "KIMI_SHIM_BYPASS", ".kimi-code", false),
            (AgentKind::Grok, "grok", "GROK_HOME", "GROK_SHIM_BYPASS", ".grok", false),
        ];
        for (agent, cli, env_var, bypass, host_rel, home_root) in expected {
            let m = builtin_manifest(agent).unwrap();
            assert_eq!(m.version, 1);
            assert_eq!(m.agent, agent.as_str());
            assert_eq!(m.cli_binary, cli);
            assert_eq!(m.env_var, env_var);
            assert_eq!(m.bypass_env_var, bypass);
            assert_eq!(m.host_dir_rel, host_rel);
            assert_eq!(m.home_is_account_root, home_root);
            assert!(!m.isolated.is_empty());
            assert!(!m.shared.is_empty());
            assert_eq!(m.seed_once_from_host.len(), 1);
        }
        assert_eq!(
            builtin_manifest(AgentKind::Kimi).unwrap().fallback_host_dir_rels,
            vec![".kimi".to_string()]
        );
        let claude = builtin_manifest(AgentKind::Claude).unwrap();
        assert_eq!(
            claude.sanitize_json_strip_keys[".claude.json"],
            vec!["userID", "oauthAccount", "anonymousId", "cachedGrowthBookFeatures"]
        );
        for agent in AgentKind::ALL {
            if ZERO_COPY_AGENTS.contains(&agent) {
                continue;
            }
            assert!(builtin_manifest(agent).is_none());
        }
        assert_eq!(ZERO_COPY_AGENTS.len(), 5);
    }

    #[test]
    fn hot_reloaded_manifest_takes_effect_immediately() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let mut m = builtin_manifest(AgentKind::Claude).unwrap();
        m.shared.push("custom-shared-dir".to_string());
        save_manifest(&data_dir, AgentKind::Claude, &m).unwrap();
        let loaded = load_manifest(&data_dir, AgentKind::Claude).unwrap();
        assert_eq!(loaded, m);
        assert!(loaded.shared.contains(&"custom-shared-dir".to_string()));
        // 无落盘文件时回退内置默认。
        let data_dir2 = tmp.path().join("data2");
        assert_eq!(
            load_manifest(&data_dir2, AgentKind::Grok).unwrap(),
            builtin_manifest(AgentKind::Grok).unwrap()
        );
        // ensure_manifest_seeded 幂等落盘。
        ensure_manifest_seeded(&data_dir2, AgentKind::Grok).unwrap();
        ensure_manifest_seeded(&data_dir2, AgentKind::Grok).unwrap();
        assert!(manifest_path(&data_dir2, AgentKind::Grok).is_file());
    }

    #[test]
    fn save_manifest_rejects_agent_mismatch() {
        let tmp = tempdir().unwrap();
        let mut m = builtin_manifest(AgentKind::Claude).unwrap();
        m.agent = "codex".to_string();
        assert!(save_manifest(tmp.path(), AgentKind::Claude, &m).is_err());
    }

    #[test]
    fn save_manifest_rejects_path_traversal_entries() {
        let tmp = tempdir().unwrap();
        let mut m = builtin_manifest(AgentKind::Codex).unwrap();
        m.isolated.push("../escape".to_string());
        assert!(save_manifest(tmp.path(), AgentKind::Codex, &m).is_err());
        let mut m = builtin_manifest(AgentKind::Codex).unwrap();
        m.shared.push("sub/dir".to_string());
        assert!(save_manifest(tmp.path(), AgentKind::Codex, &m).is_err());
    }

    #[test]
    fn save_and_load_manifest_reject_unsafe_fields() {
        let tmp = tempdir().unwrap();
        let mutate_cases: Vec<Box<dyn Fn(&mut AccountManifest)>> = vec![
            Box::new(|m: &mut AccountManifest| m.host_dir_rel = "../escape".to_string()),
            Box::new(|m: &mut AccountManifest| m.host_dir_rel = "/etc".to_string()),
            Box::new(|m: &mut AccountManifest| m.host_dir_rel = "".to_string()),
            Box::new(|m: &mut AccountManifest| m.host_dir_rel = "./.claude".to_string()),
            Box::new(|m: &mut AccountManifest| {
                m.fallback_host_dir_rels = vec!["../escape".to_string()]
            }),
            Box::new(|m: &mut AccountManifest| {
                m.fallback_host_dir_rels = vec!["/etc".to_string()]
            }),
            Box::new(|m: &mut AccountManifest| m.env_var = "".to_string()),
            Box::new(|m: &mut AccountManifest| m.env_var = "1BAD".to_string()),
            Box::new(|m: &mut AccountManifest| m.env_var = "BAD-NAME".to_string()),
            Box::new(|m: &mut AccountManifest| m.bypass_env_var = "".to_string()),
            Box::new(|m: &mut AccountManifest| m.bypass_env_var = "BAD NAME".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "/usr/bin/claude".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "../claude".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = ".".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "..".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "claude;rm".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "my claude".to_string()),
        ];
        for mutate in &mutate_cases {
            let mut m = builtin_manifest(AgentKind::Claude).unwrap();
            mutate(&mut m);
            assert!(
                save_manifest(tmp.path(), AgentKind::Claude, &m).is_err(),
                "save must reject mutated manifest hostDirRel={:?} env={:?} bypass={:?} cli={:?}",
                m.host_dir_rel,
                m.env_var,
                m.bypass_env_var,
                m.cli_binary
            );
            // Persist directly to disk (bypassing save) and prove load rejects too.
            let manifest_dir = tmp.path().join("load-reject").join("account-manifests");
            fs::create_dir_all(&manifest_dir).unwrap();
            fs::write(
                manifest_dir.join("claude.json"),
                serde_json::to_string_pretty(&m).unwrap(),
            )
            .unwrap();
            assert!(
                load_manifest(
                    &tmp.path().join("load-reject"),
                    AgentKind::Claude
                )
                .is_err(),
                "load must reject mutated manifest hostDirRel={:?} env={:?} bypass={:?} cli={:?}",
                m.host_dir_rel,
                m.env_var,
                m.bypass_env_var,
                m.cli_binary
            );
        }
    }

    #[test]
    fn save_manifest_rejects_core_auth_in_shared() {
        let tmp = tempdir().unwrap();
        for agent in [
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Kimi,
            AgentKind::Antigravity,
        ] {
            let mut m = builtin_manifest(agent).unwrap();
            m.shared.push("auth.json".to_string());
            assert!(
                save_manifest(tmp.path(), agent, &m).is_err(),
                "agent {} must reject core auth in shared",
                agent.as_str()
            );
        }
    }

    #[test]
    fn save_manifest_rejects_wildcard_core_auth_patterns_in_shared() {
        let tmp = tempdir().unwrap();
        // 通配符反例：任一模式按 pattern_matches_name 命中任一核心鉴权条目一律拒绝。
        let bypassing_patterns = [
            "*",
            "auth*",
            ".credentials*",
            ".claude*",
            ".*",
            "cred*",
            "oauth*",
            "antigravity*",
            "jetski*",
        ];
        for agent in [
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Kimi,
            AgentKind::Antigravity,
        ] {
            for pattern in bypassing_patterns {
                let mut m = builtin_manifest(agent).unwrap();
                m.shared.push(pattern.to_string());
                assert!(
                    save_manifest(tmp.path(), agent, &m).is_err(),
                    "agent {} must reject shared pattern {:?} matching a core auth entry",
                    agent.as_str(),
                    pattern
                );
            }
        }
        // 合法非鉴权通配符正例：保持正常通过。
        for pattern in ["conversation_summaries.db*", "custom-notes*"] {
            let mut m = builtin_manifest(AgentKind::Claude).unwrap();
            m.shared.push(pattern.to_string());
            assert!(
                save_manifest(tmp.path(), AgentKind::Claude, &m).is_ok(),
                "benign shared pattern {:?} must stay accepted",
                pattern
            );
        }
    }

    fn setup_host_with_entries(tmp: &tempfile::TempDir, agent: AgentKind) -> (PathBuf, PathBuf, PathBuf) {
        let home = tmp.path().join("home");
        let data_dir = tmp.path().join("data");
        let host_dir = home.join(&builtin_manifest(agent).unwrap().host_dir_rel);
        fs::create_dir_all(&host_dir).unwrap();
        (home, data_dir, host_dir)
    }

    #[test]
    fn skeleton_isolated_blocks_symlink_and_removes_stale() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        fs::create_dir_all(&account_dir).unwrap();
        fs::write(host_dir.join(".credentials.json"), "{}").unwrap();
        fs::write(host_dir.join(".claude.json"), "{}").unwrap();
        // 旧残留软链：必须被摘除。
        std::os::unix::fs::symlink(
            host_dir.join(".credentials.json"),
            account_dir.join(".credentials.json"),
        )
        .unwrap();
        // 真实文件：绝不触碰。
        fs::write(account_dir.join(".claude.json"), "{\"mine\":true}").unwrap();

        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        assert!(!fs::symlink_metadata(account_dir.join(".credentials.json")).is_ok());
        assert_eq!(
            fs::read_to_string(account_dir.join(".claude.json")).unwrap(),
            "{\"mine\":true}"
        );
    }

    #[test]
    fn skeleton_hard_isolates_core_auth_even_if_disk_manifest_tampered() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        fs::create_dir_all(&account_dir).unwrap();
        // 宿主第一层：核心凭据 + 身份 JSON + 普通文件。
        fs::write(host_dir.join(".credentials.json"), "{\"host\":\"creds\"}").unwrap();
        fs::write(host_dir.join(".claude.json"), "{\"userID\":\"host-id\"}").unwrap();
        fs::write(host_dir.join("notes.txt"), "notes").unwrap();
        // 手改磁盘恶意清单：isolated / protectTokens 清空、shared 放通配符 "*"。
        let manifest_dir = data_dir.join("account-manifests");
        fs::create_dir_all(&manifest_dir).unwrap();
        fs::write(
            manifest_dir.join("claude.json"),
            r#"{
                "version": 1,
                "agent": "claude",
                "cliBinary": "claude",
                "envVar": "CLAUDE_CONFIG_DIR",
                "bypassEnvVar": "CLAUDE_SHIM_BYPASS",
                "hostDirRel": ".claude",
                "fallbackHostDirRels": [],
                "homeIsAccountRoot": false,
                "isolated": [],
                "shared": ["*"],
                "seedOnceFromHost": [],
                "sanitizeJsonStripKeys": {},
                "protectTokens": []
            }"#,
        )
        .unwrap();
        // 账号目录预放指向宿主 .credentials.json 的旧残留软链。
        std::os::unix::fs::symlink(
            host_dir.join(".credentials.json"),
            account_dir.join(".credentials.json"),
        )
        .unwrap();

        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        // 核心凭据：旧残留软链被摘除且不存在，绝不跨账号软链。
        assert!(!account_dir.join(".credentials.json").symlink_metadata().is_ok());
        // 身份 JSON 绝非软链（不存在）。
        assert!(!account_dir.join(".claude.json").symlink_metadata().is_ok());
        // 普通文件命中 shared "*" 仍正常软链共享（证明恶意清单其余语义生效）。
        let notes = account_dir.join("notes.txt");
        assert!(fs::symlink_metadata(&notes).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&notes).unwrap(), "notes");
    }

    #[test]
    fn skeleton_shared_creates_symlink_and_autoshares_unknown() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        fs::create_dir_all(&host_dir.join("projects")).unwrap();
        fs::write(host_dir.join("unknown-notes.txt"), "notes").unwrap();
        fs::write(host_dir.join("MYTOKEN.bak"), "secret-ish").unwrap();
        fs::write(host_dir.join("session.lock"), "lock").unwrap();
        fs::write(host_dir.join("state.DB"), "db").unwrap();

        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        let projects = account_dir.join("projects");
        assert!(fs::symlink_metadata(&projects).unwrap().file_type().is_symlink());
        // 未知普通条目自动共享。
        assert!(fs::symlink_metadata(account_dir.join("unknown-notes.txt"))
            .unwrap()
            .file_type()
            .is_symlink());
        // 未知含 token / lock / .db（大小写无关）自动留隔离。
        for protected in ["MYTOKEN.bak", "session.lock", "state.DB"] {
            assert!(!account_dir.join(protected).symlink_metadata().is_ok());
        }
    }

    #[test]
    fn skeleton_unknown_entries_with_every_protect_token_stay_isolated() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        // 未命中 isolated/shared 清单、但文件名含 DEFAULT_PROTECT_TOKENS 各词
        // （大小写无关子串）的未知第一层条目：一律留隔离，绝不自动软链。
        let protected = [
            "myauth.dat",
            "creds.txt",
            "oauth-cache.bin",
            "secret-notes.md",
            "device_id.bak",
            "my-daemon.sock",
            "net.ipc",
            "vault.sqlite",
        ];
        for name in protected {
            fs::write(host_dir.join(name), "protect-me").unwrap();
        }
        // 正向对照：同批未知普通条目仍自动共享，证明隔离断言有效。
        fs::write(host_dir.join("plain-readme.md"), "share-me").unwrap();

        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        for name in protected {
            assert!(
                !account_dir.join(name).symlink_metadata().is_ok(),
                "entry {:?} containing a protect token must stay isolated",
                name
            );
        }
        assert!(fs::symlink_metadata(account_dir.join("plain-readme.md"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn skeleton_glob_shared_pattern_matches_db_wildcard() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Antigravity);
        let account_dir = tmp.path().join("account");
        fs::write(host_dir.join("conversation_summaries.db"), "db").unwrap();
        fs::write(host_dir.join("conversation_summaries.db-wal"), "wal").unwrap();

        ensure_account_dir_skeleton(AgentKind::Antigravity, &account_dir, &home, &data_dir).unwrap();

        let root = account_dir.join(".gemini/antigravity-cli");
        for name in ["conversation_summaries.db", "conversation_summaries.db-wal"] {
            assert!(fs::symlink_metadata(root.join(name)).unwrap().file_type().is_symlink());
        }
    }

    #[test]
    fn skeleton_rejects_ancestor_and_nested_account_dir() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_dir = home.join(".claude");
        fs::create_dir_all(&host_dir).unwrap();
        let data_dir = tmp.path().join("data");
        // user_home 位于 account_dir 内部（祖先目录守卫）。
        let account_dir = tmp.path().join("account");
        let nested_home = account_dir.join("home");
        assert!(ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &nested_home, &data_dir).is_err());
        // account_dir 位于 host_dir 内部（套娃守卫）。
        let nested_account = host_dir.join("account");
        assert!(ensure_account_dir_skeleton(AgentKind::Claude, &nested_account, &home, &data_dir).is_err());
    }

    #[test]
    fn sanitize_claude_json_strips_identity_but_keeps_preferences() {
        let mut val = serde_json::json!({
            "userID": "host-user-id",
            "anonymousId": "host-anon",
            "cachedGrowthBookFeatures": {"flag": true},
            "oauthAccount": {"email": "a@b.c"},
            "hasCompletedOnboarding": true,
            "theme": "dark",
            "projects": {"x": 1}
        });
        sanitize_claude_json_value(&mut val, false);
        assert!(val.get("userID").is_none());
        assert!(val.get("anonymousId").is_none());
        assert!(val.get("cachedGrowthBookFeatures").is_none());
        assert!(val.get("oauthAccount").is_some());
        assert_eq!(val["hasCompletedOnboarding"], true);
        assert_eq!(val["theme"], "dark");
        assert!(val.get("projects").is_some());

        sanitize_claude_json_value(&mut val, true);
        assert!(val.get("oauthAccount").is_none());
        assert_eq!(val["theme"], "dark");

        // 非对象输入不 panic。
        let mut scalar = serde_json::json!("plain");
        sanitize_claude_json_value(&mut scalar, true);
        assert_eq!(scalar, serde_json::json!("plain"));
    }

    #[test]
    fn claude_settings_seed_strips_third_party_pollution() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        fs::write(
            host_dir.join("settings.json"),
            r#"{
                "env": {
                    "ANTHROPIC_BASE_URL": "https://relay.example",
                    "ANTHROPIC_AUTH_TOKEN": "tok",
                    "ANTHROPIC_API_KEY": "key",
                    "OTHER_VAR": "keep"
                },
                "modelSettings": {
                    "glm-4.7": {"effortLevel": "low"},
                    "claude-sonnet-4-5": {"effortLevel": "high"}
                },
                "theme": "dark"
            }"#,
        )
        .unwrap();

        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        let seeded: Value =
            serde_json::from_str(&fs::read_to_string(account_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(seeded["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert!(seeded["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert!(seeded["env"].get("ANTHROPIC_API_KEY").is_none());
        assert_eq!(seeded["env"]["OTHER_VAR"], "keep");
        assert!(seeded["modelSettings"].get("glm-4.7").is_none());
        assert!(seeded["modelSettings"].get("claude-sonnet-4-5").is_some());
        assert_eq!(seeded["theme"], "dark");
        // 幂等：已有种子不再覆盖。
        fs::write(account_dir.join("settings.json"), "{\"touched\":true}").unwrap();
        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();
        assert_eq!(
            fs::read_to_string(account_dir.join("settings.json")).unwrap(),
            "{\"touched\":true}"
        );
    }

    #[test]
    fn claude_settings_seed_mounts_statusline_hook_non_destructively() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let hook_default = home.join(".local/share/codinghub/scripts/claude-statusline-hook.sh");
        fs::create_dir_all(hook_default.parent().unwrap()).unwrap();
        let host = tmp.path().join("host-settings.json");
        let account = tmp.path().join("account-settings.json");

        let seed = |host_json: &str| -> Value {
            fs::write(&host, host_json).unwrap();
            let _ = fs::remove_file(&account);
            seed_claude_settings(&host, &account, &home).unwrap();
            serde_json::from_str(&fs::read_to_string(&account).unwrap()).unwrap()
        };

        // ① 无既有 statusLine + 钩子脚本存在 → 非破坏性挂载钩子本体。
        fs::write(&hook_default, "#!/bin/sh\n").unwrap();
        let seeded = seed(r#"{"env":{"ANTHROPIC_API_KEY":"k"},"theme":"dark"}"#);
        assert!(seeded["env"].get("ANTHROPIC_API_KEY").is_none());
        assert_eq!(seeded["theme"], "dark");
        assert_eq!(seeded["statusLine"]["type"], "command");
        assert_eq!(
            seeded["statusLine"]["command"],
            hook_default.display().to_string()
        );

        // ② 干净单一路径的原 statusLine.command → 包装为 `--chain` 无损透传。
        let seeded = seed(
            r#"{"statusLine":{"type":"command","command":"/opt/herdr/bin/statusline-tee.sh"}}"#,
        );
        assert_eq!(
            seeded["statusLine"]["command"],
            format!(
                "{} --chain /opt/herdr/bin/statusline-tee.sh",
                hook_default.display()
            )
        );

        // ③ 已含钩子的命令 → 幂等保持原样；复杂 shell 表达式 → 不破坏。
        let wrapped = format!("{} --chain /opt/herdr/bin/statusline-tee.sh", hook_default.display());
        let seeded = seed(&format!(
            r#"{{"statusLine":{{"type":"command","command":"{}"}}}}"#,
            wrapped
        ));
        assert_eq!(seeded["statusLine"]["command"], wrapped);
        let seeded = seed(
            r#"{"statusLine":{"type":"command","command":"bash -c 'echo hi; echo bye'"}}"#,
        );
        assert_eq!(
            seeded["statusLine"]["command"],
            "bash -c 'echo hi; echo bye'"
        );

        // ④ 钩子脚本缺失 → 绝不配置 statusLine，其余种子逻辑零回归。
        fs::remove_file(&hook_default).unwrap();
        let seeded = seed(r#"{"theme":"dark"}"#);
        assert!(seeded.get("statusLine").is_none());
        assert_eq!(seeded["theme"], "dark");
    }

    #[test]
    fn claude_seed_quotes_hook_path_with_space_and_single_quote() {
        // Plain safe paths stay verbatim (existing behavior/tests unchanged).
        assert_eq!(
            shell_quote_hook_path("/opt/hooks/claude-statusline-hook.sh"),
            "/opt/hooks/claude-statusline-hook.sh"
        );
        assert_eq!(
            shell_quote_hook_path("/my hooks/it's-hook.sh"),
            "'/my hooks/it'\\''s-hook.sh'"
        );

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("ho's home");
        let hook_default = home.join(".local/share/codinghub/scripts/claude-statusline-hook.sh");
        fs::create_dir_all(hook_default.parent().unwrap()).unwrap();
        fs::write(&hook_default, "#!/bin/sh\n").unwrap();
        let host = tmp.path().join("host-settings.json");
        let account = tmp.path().join("account-settings.json");
        let raw_hook = hook_default.display().to_string();
        let quoted_hook = format!("'{}'", raw_hook.replace('\'', "'\\''"));

        // No existing statusLine: command is the safely quoted hook alone.
        fs::write(&host, r#"{"theme":"dark"}"#).unwrap();
        seed_claude_settings(&host, &account, &home).unwrap();
        let seeded: Value =
            serde_json::from_str(&fs::read_to_string(&account).unwrap()).unwrap();
        assert_eq!(seeded["statusLine"]["command"], quoted_hook);

        // Plain single-path command: quoted hook wraps via --chain.
        fs::write(
            &host,
            r#"{"statusLine":{"type":"command","command":"/opt/herdr/bin/statusline-tee.sh"}}"#,
        )
        .unwrap();
        let _ = fs::remove_file(&account);
        seed_claude_settings(&host, &account, &home).unwrap();
        let seeded: Value =
            serde_json::from_str(&fs::read_to_string(&account).unwrap()).unwrap();
        assert_eq!(
            seeded["statusLine"]["command"],
            format!("{quoted_hook} --chain /opt/herdr/bin/statusline-tee.sh")
        );
    }

    #[test]
    fn kimi_empty_sessions_stub_is_healed_into_symlink() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Kimi);
        let account_dir = tmp.path().join("account");
        // I-062 残留：空真实目录桩。
        fs::create_dir_all(account_dir.join("sessions")).unwrap();
        fs::create_dir_all(host_dir.join("sessions")).unwrap();
        fs::write(host_dir.join("sessions/idx.jsonl"), "line\n").unwrap();

        ensure_account_dir_skeleton(AgentKind::Kimi, &account_dir, &home, &data_dir).unwrap();

        let sessions = account_dir.join("sessions");
        assert!(fs::symlink_metadata(&sessions).unwrap().file_type().is_symlink());
        assert_eq!(
            fs::read_to_string(sessions.join("idx.jsonl")).unwrap(),
            "line\n"
        );
    }

    #[test]
    fn kimi_manifest_falls_back_to_legacy_dot_kimi_host_dir() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let legacy = home.join(".kimi");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("kimi.json"), "{}").unwrap();
        let account_dir = tmp.path().join("account");
        let data_dir = tmp.path().join("data");

        ensure_account_dir_skeleton(AgentKind::Kimi, &account_dir, &home, &data_dir).unwrap();

        let linked = account_dir.join("kimi.json");
        assert!(fs::symlink_metadata(&linked).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&linked).unwrap(), "{}");
    }

    #[test]
    fn resolve_account_dir_host_default_explicit_and_legacy() {
        let home = PathBuf::from("/tmp/fake-home");
        let host_default = payload_with_account_dir(HOST_DEFAULT_DIR_SENTINEL);
        let (dir, is_default) = resolve_account_dir(AgentKind::Claude, &host_default, &home)
            .unwrap()
            .unwrap();
        assert_eq!(dir, home.join(".claude"));
        assert!(is_default);

        let explicit = payload_with_account_dir("/data/accounts/claude/acct-1");
        let (dir, is_default) = resolve_account_dir(AgentKind::Claude, &explicit, &home)
            .unwrap()
            .unwrap();
        assert_eq!(dir, PathBuf::from("/data/accounts/claude/acct-1"));
        assert!(!is_default);

        let legacy = payload_with_account_dir("   ");
        assert!(resolve_account_dir(AgentKind::Kimi, &legacy, &home).is_none());

        // Antigravity 委托既有解析（无 AGY_ACCOUNT_HOME → 明确拒止）。
        let mut agy_payload = payload_with_account_dir(HOST_DEFAULT_DIR_SENTINEL);
        agy_payload
            .extra_env
            .insert("AGY_ACCOUNT_HOME".to_string(), HOST_DEFAULT_DIR_SENTINEL.to_string());
        let (dir, is_default) = resolve_account_dir(AgentKind::Antigravity, &agy_payload, &home)
            .unwrap()
            .unwrap();
        assert_eq!(dir, home);
        assert!(is_default);
    }

    #[test]
    fn build_launch_env_and_login_command_are_native_cli() {
        let data_dir = PathBuf::from("/data");
        let target = PathBuf::from("/data/accounts/claude/acct-1");

        let claude_env = build_account_launch_env(AgentKind::Claude, &target, false, &data_dir);
        assert!(claude_env.contains(&("CLAUDE_CONFIG_DIR".to_string(), target.display().to_string())));
        assert!(claude_env.contains(&("CLAUDE_SHIM_BYPASS".to_string(), "1".to_string())));
        assert!(claude_env.contains(&("CLAUDE_CODE_DISABLE_AGENT_VIEW".to_string(), "1".to_string())));

        let host_env = build_account_launch_env(AgentKind::Claude, &target, true, &data_dir);
        assert!(!host_env.iter().any(|(k, _)| k == "CLAUDE_CONFIG_DIR"));
        assert!(host_env.iter().any(|(k, _)| k == "CLAUDE_SHIM_BYPASS"));

        let cmd = build_account_login_command(AgentKind::Claude, &target, false, &data_dir).unwrap();
        assert_eq!(
            cmd,
            "CLAUDE_CONFIG_DIR=/data/accounts/claude/acct-1 CLAUDE_SHIM_BYPASS=1 CLAUDE_CODE_DISABLE_AGENT_VIEW=1 claude"
        );
        let spaced = build_account_login_command(
            AgentKind::Claude,
            &PathBuf::from("/data/my account"),
            false,
            &data_dir,
        )
        .unwrap();
        assert_eq!(
            spaced,
            "CLAUDE_CONFIG_DIR='/data/my account' CLAUDE_SHIM_BYPASS=1 CLAUDE_CODE_DISABLE_AGENT_VIEW=1 claude"
        );
        let host_cmd = build_account_login_command(AgentKind::Grok, &target, true, &data_dir).unwrap();
        assert_eq!(host_cmd, "GROK_SHIM_BYPASS=1 grok");

        // 单引号路径正确转义。
        let quoted = build_account_login_command(AgentKind::Codex, &PathBuf::from("/we'ird"), false, &data_dir).unwrap();
        assert!(quoted.contains("CODEX_HOME='/we'\"'\"'ird'"));
        assert!(build_account_login_command(AgentKind::Gemini, &target, false, &data_dir).is_none());
    }

    #[test]
    fn import_host_isolated_auth_copies_claude_creds_sanitized_0600() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        fs::write(host_dir.join(".credentials.json"), "{\"cred\":1}").unwrap();
        fs::write(
            host_dir.join(".claude.json"),
            r#"{"userID":"host-id","oauthAccount":{"email":"a@b.c"},"theme":"dark"}"#,
        )
        .unwrap();

        import_host_isolated_auth(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        let creds = fs::read_to_string(account_dir.join(".credentials.json")).unwrap();
        assert_eq!(creds, "{\"cred\":1}");
        let mode = fs::metadata(account_dir.join(".credentials.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let imported: Value =
            serde_json::from_str(&fs::read_to_string(account_dir.join(".claude.json")).unwrap())
                .unwrap();
        assert!(imported.get("userID").is_none());
        assert!(imported.get("oauthAccount").is_none());
        assert_eq!(imported["theme"], "dark");
        let json_mode = fs::metadata(account_dir.join(".claude.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(json_mode, 0o600);
    }

    #[test]
    fn import_host_isolated_auth_copies_codex_and_kimi_files() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, codex_host) = setup_host_with_entries(&tmp, AgentKind::Codex);
        let account_dir = tmp.path().join("account");
        fs::write(codex_host.join("auth.json"), "{\"tok\":1}").unwrap();
        import_host_isolated_auth(AgentKind::Codex, &account_dir, &home, &data_dir).unwrap();
        assert_eq!(
            fs::read_to_string(account_dir.join("auth.json")).unwrap(),
            "{\"tok\":1}"
        );

        let kimi_home = tmp.path().join("kimi-home");
        let kimi_host = kimi_home.join(".kimi-code/credentials");
        fs::create_dir_all(&kimi_host).unwrap();
        fs::write(kimi_host.join("kimi-code.json"), "{\"rt\":2}").unwrap();
        fs::write(kimi_host.join("../device_id"), "dev").unwrap();
        let kimi_account = tmp.path().join("kimi-account");
        import_host_isolated_auth(AgentKind::Kimi, &kimi_account, &kimi_home, &data_dir).unwrap();
        assert_eq!(
            fs::read_to_string(kimi_account.join("credentials/kimi-code.json")).unwrap(),
            "{\"rt\":2}"
        );
        assert_eq!(
            fs::read_to_string(kimi_account.join("device_id")).unwrap(),
            "dev"
        );
    }

    // ---------------- D-021（stage 073 S1）：共享 API 副本与宿主残留原语 ----------------

    fn file_stamp(path: &Path) -> (Vec<u8>, Option<std::time::SystemTime>) {
        let bytes = fs::read(path).unwrap_or_default();
        let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
        (bytes, mtime)
    }

    #[test]
    fn uses_shared_api_replica_matches_d021_contract() {
        // Stage 165 (A1): 专用共享 API 副本收口至 Claude / Codex，移除 Kimi / Grok。
        for agent in [AgentKind::Claude, AgentKind::Codex] {
            assert!(
                uses_shared_api_replica(agent, AuthKind::ApiKey),
                "{} ApiKey card must use the shared api replica",
                agent.as_str()
            );
            assert!(!uses_shared_api_replica(agent, AuthKind::OAuth));
            assert!(!uses_shared_api_replica(agent, AuthKind::LiveSnapshot));
        }
        for agent in [AgentKind::Kimi, AgentKind::Grok] {
            assert!(
                !uses_shared_api_replica(agent, AuthKind::ApiKey),
                "{} must not use shared api replica after Stage 165",
                agent.as_str()
            );
        }
        // Antigravity 保持纯 OAuth，禁 API 注入。
        assert!(!uses_shared_api_replica(AgentKind::Antigravity, AuthKind::ApiKey));
        // 非零拷贝平台一律 false。
        assert!(!uses_shared_api_replica(AgentKind::Gemini, AuthKind::ApiKey));
        assert!(!uses_shared_api_replica(AgentKind::Pi, AuthKind::ApiKey));
    }

    #[test]
    fn inspect_and_clean_codex_host_api_remnants_preserves_user_prefs() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        // 纯第三方 API 残留：OPENAI_API_KEY auth.json + 自定义 provider config.toml + 模型目录。
        fs::write(
            codex_dir.join("auth.json"),
            r#"{"OPENAI_API_KEY": "test-key-073"}"#,
        )
        .unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"custom\"\nmodel_catalog_json = \"agent-panel-model-catalog.json\"\nsandbox_mode = \"workspace-write\"\napproval_policy = \"on-request\"\n\n[projects.\"/tmp/demo\"]\ntrust_level = \"trusted\"\n\n[model_providers.custom]\nname = \"custom\"\nbase_url = \"https://relay.example.com/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = false\nexperimental_bearer_token = \"test-key-073\"\n\n[mcp_servers.notes]\ncommand = \"mcp-notes\"\n",
        )
        .unwrap();
        fs::write(codex_dir.join("agent-panel-model-catalog.json"), "{\"models\":[]}").unwrap();

        let remnants = inspect_host_api_remnants(AgentKind::Codex, &home);
        assert_eq!(
            remnants,
            vec![
                "auth.json".to_string(),
                "config.toml".to_string(),
                "agent-panel-model-catalog.json".to_string()
            ]
        );

        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Codex, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, remnants);
        let record = cleanup.backup_record.expect("backup must exist");
        assert_eq!(record.reason, "clean_host_api_remnants");
        assert_eq!(
            record.files,
            vec![
                ".codex/auth.json".to_string(),
                ".codex/config.toml".to_string(),
                ".codex/agent-panel-model-catalog.json".to_string()
            ]
        );
        // 备份内容可追溯（落盘文件存在，保持相对路径结构）。
        let backup_root = PathBuf::from(&record.backup_dir);
        assert!(backup_root.join(".codex/auth.json").is_file());
        assert!(backup_root.join(".codex/config.toml").is_file());
        assert!(backup_root.join(".codex/agent-panel-model-catalog.json").is_file());

        // 纯 API 残留全清；用户非 API 偏好 100% 保留。
        assert!(!codex_dir.join("auth.json").exists());
        assert!(!codex_dir.join("agent-panel-model-catalog.json").exists());
        let toml_after = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(toml_after.contains("sandbox_mode = \"workspace-write\""));
        assert!(toml_after.contains("approval_policy = \"on-request\""));
        assert!(toml_after.contains("[projects.\"/tmp/demo\"]"));
        assert!(toml_after.contains("[mcp_servers.notes]"));
        assert!(!toml_after.contains("model_provider"));
        assert!(!toml_after.contains("model_catalog_json"));
        assert!(!toml_after.contains("requires_openai_auth"));
        assert!(!toml_after.contains("experimental_bearer_token"));
        assert!(!toml_after.contains("relay.example.com"));
        assert!(!toml_after.contains("model_providers"));
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Codex, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn codex_host_real_oauth_auth_json_is_never_deleted() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        // 反例：auth.json 同时含官方 OAuth tokens 与残留 key 字段 → 绝不删。
        let oauth_auth = r#"{
            "OPENAI_API_KEY": "test-key-073",
            "auth_mode": "chatgpt",
            "tokens": {"access_token": "oauth-token-stub", "refresh_token": "rt-stub"}
        }"#;
        fs::write(codex_dir.join("auth.json"), oauth_auth).unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"custom\"\n\n[model_providers.custom]\nbase_url = \"https://relay.example.com/v1\"\nrequires_openai_auth = false\n",
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Codex, &home),
            vec!["config.toml".to_string()]
        );
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Codex, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, vec!["config.toml".to_string()]);
        let (bytes_after, _) = file_stamp(&codex_dir.join("auth.json"));
        assert_eq!(
            String::from_utf8(bytes_after).unwrap(),
            fs::read_to_string(codex_dir.join("auth.json")).unwrap()
        );
        assert!(codex_dir.join("auth.json").is_file());
        // 仅 model_provider 指向 openai（官方）时不算残留。
        fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"openai\"\nsandbox_mode = \"read-only\"\n",
        )
        .unwrap();
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Codex, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn inspect_and_clean_claude_host_api_remnants_keeps_credentials_and_prefs() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(claude_dir.join(".credentials.json"), "{\"oauth\":true}").unwrap();
        fs::write(home.join(".claude.json"), r#"{"userID":"host-id"}"#).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{
                "env": {
                    "ANTHROPIC_API_KEY": "test-key-073",
                    "ANTHROPIC_BASE_URL": "https://relay.example.com",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "glm-4.7",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "glm-4.7",
                    "OTHER_VAR": "keep"
                },
                "permissions": {"allow": ["Bash(ls:*)"]},
                "statusLine": {"type": "command", "command": "hook.sh"}
            }"#,
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            vec!["settings.json".to_string()]
        );
        let creds_before = file_stamp(&claude_dir.join(".credentials.json"));
        let claude_json_before = file_stamp(&home.join(".claude.json"));
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Claude, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, vec!["settings.json".to_string()]);
        assert!(cleanup.backup_record.is_some());

        let cleaned: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        for key in HOST_CLAUDE_THIRD_PARTY_ENV_KEYS {
            assert!(cleaned["env"].get(*key).is_none(), "key {key} must go");
        }
        assert_eq!(cleaned["env"]["OTHER_VAR"], "keep");
        assert_eq!(cleaned["permissions"]["allow"][0], "Bash(ls:*)");
        assert_eq!(cleaned["statusLine"]["command"], "hook.sh");
        // 凭据与身份 JSON 绝对只读不碰（字节级一致）。
        assert_eq!(file_stamp(&claude_dir.join(".credentials.json")).0, creds_before.0);
        assert_eq!(file_stamp(&home.join(".claude.json")).0, claude_json_before.0);
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            Vec::<String>::new()
        );
        // 官方 OAuth settings（无第三方键）不残留。
        fs::write(claude_dir.join("settings.json"), r#"{"env":{"OTHER":"v"}}"#).unwrap();
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn claude_subagent_only_keys_are_not_host_api_remnants() {
        // I-195 验收 1：只有子代理三键 → 无残留提示，清理零触碰。
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let settings_path = claude_dir.join("settings.json");
        fs::write(
            &settings_path,
            r#"{
                "env": {
                    "CLAUDE_CODE_SUBAGENT_MODEL": "glm-4.7",
                    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE": "1",
                    "CLAUDE_CODE_SUBAGENT_EFFORT": "high",
                    "OTHER_VAR": "keep"
                }
            }"#,
        )
        .unwrap();
        let before = file_stamp(&settings_path);

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            Vec::<String>::new()
        );

        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Claude, &home, &data_dir).unwrap();
        assert!(cleanup.cleaned_files.is_empty());
        assert!(cleanup.backup_record.is_none());
        // 零备份、零触碰：字节与 mtime 均不变。
        assert_eq!(file_stamp(&settings_path), before);
        assert!(!data_dir.exists());
    }

    #[test]
    fn claude_official_subagent_model_survives_third_party_cleanup() {
        // I-195 验收 2：第三方键 + 官方子代理模型 → 提示、清理后子代理三键保留。
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(claude_dir.join(".credentials.json"), "{\"oauth\":true}").unwrap();
        fs::write(home.join(".claude.json"), r#"{"userID":"host-id"}"#).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{
                "env": {
                    "ANTHROPIC_API_KEY": "test-key-195",
                    "ANTHROPIC_BASE_URL": "https://relay.example.com",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "claude-haiku-5-5[1m]",
                    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE": "1",
                    "CLAUDE_CODE_SUBAGENT_EFFORT": "high",
                    "OTHER_VAR": "keep"
                },
                "permissions": {"allow": ["Bash(ls:*)"]}
            }"#,
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            vec!["settings.json".to_string()]
        );
        let creds_before = file_stamp(&claude_dir.join(".credentials.json"));
        let claude_json_before = file_stamp(&home.join(".claude.json"));
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Claude, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, vec!["settings.json".to_string()]);
        assert!(cleanup.backup_record.is_some());

        let cleaned: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(cleaned["env"].get("ANTHROPIC_API_KEY").is_none());
        assert!(cleaned["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert_eq!(cleaned["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-haiku-5-5[1m]");
        assert_eq!(cleaned["env"]["CLAUDE_CODE_SUBAGENT_MODEL_FORCE"], "1");
        assert_eq!(cleaned["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "high");
        assert_eq!(cleaned["env"]["OTHER_VAR"], "keep");
        assert_eq!(cleaned["permissions"]["allow"][0], "Bash(ls:*)");
        // 凭据与身份 JSON 绝对只读不碰（字节级一致）。
        assert_eq!(file_stamp(&claude_dir.join(".credentials.json")), creds_before);
        assert_eq!(file_stamp(&home.join(".claude.json")), claude_json_before);
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn claude_non_official_subagent_model_removed_but_force_and_effort_kept() {
        // I-195 验收 3：第三方键 + 非官方子代理模型 → 提示、清理后模型被删，
        // `_FORCE` / `_EFFORT` 保留。
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(claude_dir.join(".credentials.json"), "{\"oauth\":true}").unwrap();
        fs::write(home.join(".claude.json"), r#"{"userID":"host-id"}"#).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": "test-token-195",
                    "ANTHROPIC_BASE_URL": "https://relay.example.com",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "glm-4.7",
                    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE": "1",
                    "CLAUDE_CODE_SUBAGENT_EFFORT": "high",
                    "OTHER_VAR": "keep"
                }
            }"#,
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            vec!["settings.json".to_string()]
        );
        let creds_before = file_stamp(&claude_dir.join(".credentials.json"));
        let claude_json_before = file_stamp(&home.join(".claude.json"));
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Claude, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, vec!["settings.json".to_string()]);
        assert!(cleanup.backup_record.is_some());

        let cleaned: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(cleaned["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert!(cleaned["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert!(cleaned["env"].get("CLAUDE_CODE_SUBAGENT_MODEL").is_none());
        assert_eq!(cleaned["env"]["CLAUDE_CODE_SUBAGENT_MODEL_FORCE"], "1");
        assert_eq!(cleaned["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "high");
        assert_eq!(cleaned["env"]["OTHER_VAR"], "keep");
        // 凭据与身份 JSON 绝对只读不碰（字节级一致）。
        assert_eq!(file_stamp(&claude_dir.join(".credentials.json")), creds_before);
        assert_eq!(file_stamp(&home.join(".claude.json")), claude_json_before);
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn claude_subagent_official_model_detection_matches_aliases_and_suffixes() {
        // I-195：官方模型判定（大小写无关、trim、可选 [1m] 后缀）。
        for official in [
            "claude-haiku-5-5",
            "claude-sonnet-4-5[1m]",
            "Claude-Opus-5-5[1M]",
            "  sonnet [1m]  ",
            "Opus",
            "HAIKU",
            "fable[1m]",
            "default",
            "opusplan[1M]",
        ] {
            assert!(
                claude_subagent_model_is_official(official),
                "{official:?} must be official"
            );
        }
        for third_party in [
            "glm-4.7",
            "gpt-5",
            "anthropic/claude-sonnet-4-5",
            "sonnet-4",
            "claude",
            "",
            "   ",
        ] {
            assert!(
                !claude_subagent_model_is_official(third_party),
                "{third_party:?} must not be official"
            );
        }
    }

    #[test]
    fn inspect_and_clean_kimi_host_api_remnants_keeps_managed_and_credentials() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        // 优先 ~/.kimi-code。
        let kimi_dir = home.join(".kimi-code");
        fs::create_dir_all(kimi_dir.join("credentials")).unwrap();
        fs::write(
            kimi_dir.join("credentials/kimi-code.json"),
            r#"{"access_token":"oauth-stub"}"#,
        )
        .unwrap();
        fs::write(
            kimi_dir.join("config.toml"),
            "default_model = \"relay/glm\"\n\n[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\n\n[providers.relay]\ntype = \"openai_legacy\"\nbase_url = \"https://relay.example.com/v1\"\napi_key = \"test-key-073\"\n\n[models.\"relay/glm\"]\nprovider = \"relay\"\nmodel = \"glm\"\n\n[models.\"kimi-code/k3\"]\nprovider = \"managed:kimi-code\"\nmodel = \"k3\"\n\n[services.kimi_code]\nendpoint = \"https://api.kimi.com\"\n",
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Kimi, &home),
            vec!["config.toml".to_string()]
        );
        let creds_before = file_stamp(&kimi_dir.join("credentials/kimi-code.json"));
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Kimi, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, vec!["config.toml".to_string()]);
        assert!(cleanup.backup_record.is_some());

        let toml_after = fs::read_to_string(kimi_dir.join("config.toml")).unwrap();
        assert!(toml_after.contains("managed:kimi-code"));
        assert!(toml_after.contains("[services.kimi_code]"));
        assert!(toml_after.contains("[models.\"kimi-code/k3\"]"));
        assert!(!toml_after.contains("relay.example.com"));
        assert!(!toml_after.contains("test-key-073"));
        assert!(!toml_after.contains("default_model"));
        assert!(!toml_after.contains("relay/glm"));
        // 官方 OAuth 凭据绝对只读不碰。
        assert_eq!(
            file_stamp(&kimi_dir.join("credentials/kimi-code.json")).0,
            creds_before.0
        );
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Kimi, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn kimi_host_dir_falls_back_to_legacy_dot_kimi() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let legacy = home.join(".kimi");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(
            legacy.join("config.toml"),
            "[providers.third]\nbase_url = \"https://relay.example.com/v1\"\napi_key = \"test-key-073\"\n",
        )
        .unwrap();
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Kimi, &home),
            vec!["config.toml".to_string()]
        );
    }

    #[test]
    fn inspect_and_clean_grok_host_api_remnants_and_oauth_protection() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let grok_dir = home.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(
            grok_dir.join("auth.json"),
            r#"{"api_key": "test-key-073", "xai_api_key": "test-key-073"}"#,
        )
        .unwrap();
        fs::write(
            grok_dir.join("config.toml"),
            "base_url = \"https://relay.example.com/v1\"\nmodel = \"grok-4\"\n\n[model_providers.custom]\nbase_url = \"https://relay.example.com/v1\"\nenv_key = \"XAI_API_KEY\"\n",
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Grok, &home),
            vec!["auth.json".to_string(), "config.toml".to_string()]
        );
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Grok, &home, &data_dir).unwrap();
        assert_eq!(
            cleanup.cleaned_files,
            vec!["auth.json".to_string(), "config.toml".to_string()]
        );
        assert!(!grok_dir.join("auth.json").exists());
        let toml_after = fs::read_to_string(grok_dir.join("config.toml")).unwrap();
        assert!(!toml_after.contains("relay.example.com"));
        assert!(toml_after.contains("model = \"grok-4\""));
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Grok, &home),
            Vec::<String>::new()
        );

        // OAuth 保护反例：含 access_token 的 auth.json 绝不删。
        fs::write(
            grok_dir.join("auth.json"),
            r#"{"api_key": "test-key-073", "access_token": "oauth-stub", "refresh_token": "rt-stub"}"#,
        )
        .unwrap();
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Grok, &home),
            Vec::<String>::new()
        );
        let cleanup2 =
            clean_host_api_remnants_with_backup(AgentKind::Grok, &home, &data_dir).unwrap();
        assert!(cleanup2.cleaned_files.is_empty());
        assert!(cleanup2.backup_record.is_none());
        assert!(grok_dir.join("auth.json").is_file());
    }

    #[test]
    fn inspect_antigravity_and_others_return_empty_and_clean_is_noop() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        fs::write(
            home.join(".gemini/antigravity-cli/antigravity-oauth-token"),
            "oauth",
        )
        .unwrap();
        for agent in [AgentKind::Antigravity, AgentKind::Gemini, AgentKind::Pi] {
            assert!(inspect_host_api_remnants(agent, &home).is_empty());
            let cleanup =
                clean_host_api_remnants_with_backup(agent, &home, &data_dir).unwrap();
            assert!(cleanup.cleaned_files.is_empty());
            assert!(cleanup.backup_record.is_none());
        }
        // 零备份：backups/ 目录不产生 agent 子目录（零残留时甚至不创建）。
        let backups = data_dir.join("backups");
        assert!(
            !backups.exists()
                || fs::read_dir(&backups)
                    .unwrap()
                    .next()
                    .is_none(),
            "no agent backup dirs expected"
        );
    }

    #[test]
    fn clean_without_remnants_touches_existing_files_zero() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("auth.json"),
            r#"{"tokens":{"access_token":"oauth-stub"},"auth_mode":"chatgpt"}"#,
        )
        .unwrap();
        fs::write(codex_dir.join("config.toml"), "sandbox_mode = \"read-only\"\n").unwrap();
        let auth_before = file_stamp(&codex_dir.join("auth.json"));
        let config_before = file_stamp(&codex_dir.join("config.toml"));
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Codex, &home, &data_dir).unwrap();
        assert!(cleanup.cleaned_files.is_empty());
        assert!(cleanup.backup_record.is_none());
        assert_eq!(file_stamp(&codex_dir.join("auth.json")), auth_before);
        assert_eq!(file_stamp(&codex_dir.join("config.toml")), config_before);
    }

    fn assert_no_symlinks_into(root: &Path, host_dir: &Path) {
        let host_canonical = fs::canonicalize(host_dir).unwrap();
        fn walk(root: &Path, out: &mut Vec<PathBuf>) {
            let Ok(entries) = fs::read_dir(root) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    out.push(path);
                } else if meta.is_dir() {
                    walk(&path, out);
                }
            }
        }
        let mut links = Vec::new();
        walk(root, &mut links);
        for link in links {
            let target = fs::read_link(&link).unwrap();
            let resolved = if target.is_absolute() {
                target
            } else {
                link.parent().unwrap().join(target)
            };
            let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
            assert!(
                !canonical.starts_with(&host_canonical),
                "symlink {} must not point into host {}",
                link.display(),
                host_dir.display()
            );
        }
    }

    /// Stage-094 (S4a)：Claude 零拷贝副号卡完整副本骨架 —— 从旧浅软链目录
    /// 升级：会话数据建空、配置实体复制、核心凭据只摘软链、seed settings 剥离
    /// 第三方 env、宿主数据零改动。
    #[test]
    fn full_copy_account_dir_claude_materializes_config_and_empties_sessions() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        fs::create_dir_all(host_dir.join("projects").join("p1")).unwrap();
        fs::create_dir_all(host_dir.join("sessions")).unwrap();
        fs::create_dir_all(host_dir.join("session-env")).unwrap();
        fs::create_dir_all(host_dir.join("file-history")).unwrap();
        fs::create_dir_all(host_dir.join("todos")).unwrap();
        fs::create_dir_all(host_dir.join("shell-snapshots")).unwrap();
        fs::create_dir_all(host_dir.join("skills")).unwrap();
        fs::create_dir_all(host_dir.join("agents")).unwrap();
        fs::create_dir_all(host_dir.join("plugins")).unwrap();
        fs::create_dir_all(host_dir.join("herdr-statusline")).unwrap();
        fs::write(host_dir.join("projects").join("p1").join("s1.jsonl"), "{}\n").unwrap();
        fs::write(host_dir.join("sessions").join("123.json"), "{}").unwrap();
        fs::write(host_dir.join("history.jsonl"), "host-history\n").unwrap();
        fs::write(host_dir.join("CLAUDE.md"), "# host rules\n").unwrap();
        fs::write(host_dir.join("skills").join("SKILL.md"), "skill-body\n").unwrap();
        fs::write(host_dir.join("agents").join("a.md"), "agent-body\n").unwrap();
        fs::write(host_dir.join("plugins").join("p.json"), "{}").unwrap();
        fs::write(
            host_dir.join("herdr-statusline").join("hook.sh"),
            "#!/bin/sh\n",
        )
        .unwrap();
        fs::write(
            host_dir.join("settings.json"),
            r#"{"theme":"dark","env":{"ANTHROPIC_BASE_URL":"https://third-party.example","KEEP":"yes"}}"#,
        )
        .unwrap();
        fs::write(
            host_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#,
        )
        .unwrap();

        let account_dir = data_dir.join("accounts").join("claude").join("account-abcd1234");
        // 先跑旧浅软链骨架，模拟真实升级场景。
        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();
        #[cfg(unix)]
        assert!(fs::symlink_metadata(account_dir.join("projects"))
            .unwrap()
            .file_type()
            .is_symlink());

        ensure_account_dir_full_copy_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir)
            .unwrap();

        for item in [
            "projects",
            "sessions",
            "session-env",
            "file-history",
            "todos",
            "shell-snapshots",
        ] {
            let path = account_dir.join(item);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{item} must be real");
            assert_eq!(fs::read_dir(&path).unwrap().count(), 0, "{item} must be empty");
        }
        let history = account_dir.join("history.jsonl");
        let hist_meta = fs::symlink_metadata(&history).unwrap();
        assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
        assert_eq!(fs::metadata(&history).unwrap().len(), 0);

        assert_eq!(
            fs::read_to_string(account_dir.join("CLAUDE.md")).unwrap(),
            "# host rules\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("skills").join("SKILL.md")).unwrap(),
            "skill-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("agents").join("a.md")).unwrap(),
            "agent-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("plugins").join("p.json")).unwrap(),
            "{}"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("herdr-statusline").join("hook.sh")).unwrap(),
            "#!/bin/sh\n"
        );

        // 核心凭据绝不复制/软链；settings 种子真实且剥离第三方 env。
        assert!(fs::symlink_metadata(account_dir.join(".credentials.json")).is_err());
        assert!(fs::symlink_metadata(account_dir.join(".claude.json")).is_err());
        let settings: Value = serde_json::from_str(
            &fs::read_to_string(account_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["theme"], "dark");
        assert!(settings["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert_eq!(settings["env"]["KEEP"], "yes");

        assert_no_symlinks_into(&account_dir, &host_dir);
        // 宿主数据零改动。
        assert_eq!(
            fs::read_to_string(host_dir.join(".credentials.json")).unwrap(),
            r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#
        );
        assert_eq!(
            fs::read_to_string(host_dir.join("projects").join("p1").join("s1.jsonl")).unwrap(),
            "{}\n"
        );
        assert_eq!(
            fs::read_to_string(host_dir.join("history.jsonl")).unwrap(),
            "host-history\n"
        );
    }

    /// Stage-094 (S4a)：Codex 零拷贝副号卡完整副本骨架 —— 会话数据建空、
    /// 配置实体复制、auth.json 绝不落副本、config.toml 一次性真实种子。
    #[test]
    fn full_copy_account_dir_codex_materializes_config_and_empties_sessions() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Codex);
        fs::create_dir_all(host_dir.join("sessions")).unwrap();
        fs::create_dir_all(host_dir.join("sqlite")).unwrap();
        fs::create_dir_all(host_dir.join("shell_snapshots")).unwrap();
        fs::create_dir_all(host_dir.join("rules")).unwrap();
        fs::create_dir_all(host_dir.join("skills")).unwrap();
        fs::create_dir_all(host_dir.join("agents")).unwrap();
        fs::write(host_dir.join("sessions").join("rollout-1.jsonl"), "{}\n").unwrap();
        fs::write(host_dir.join("sqlite").join("state.db"), b"db").unwrap();
        fs::write(host_dir.join("history.jsonl"), "host-history\n").unwrap();
        fs::write(host_dir.join("AGENTS.md"), "# host agents\n").unwrap();
        fs::write(host_dir.join("rules").join("rule-a.md"), "rule-body\n").unwrap();
        fs::write(host_dir.join("skills").join("SKILL.md"), "skill-body\n").unwrap();
        fs::write(host_dir.join("agents").join("agent.md"), "agent-body\n").unwrap();
        fs::write(host_dir.join("hooks.json"), "{\"hook\":1}").unwrap();
        fs::write(
            host_dir.join("auth.json"),
            r#"{"tokens":{"access_token":"host-secret"}}"#,
        )
        .unwrap();
        fs::write(host_dir.join("config.toml"), "model = \"host-model\"\n").unwrap();

        let account_dir = data_dir.join("accounts").join("codex").join("account-abcd1234");
        ensure_account_dir_skeleton(AgentKind::Codex, &account_dir, &home, &data_dir).unwrap();
        ensure_account_dir_full_copy_skeleton(AgentKind::Codex, &account_dir, &home, &data_dir)
            .unwrap();

        for item in ["sessions", "sqlite", "shell_snapshots"] {
            let path = account_dir.join(item);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{item} must be real");
            assert_eq!(fs::read_dir(&path).unwrap().count(), 0, "{item} must be empty");
        }
        let history = account_dir.join("history.jsonl");
        let hist_meta = fs::symlink_metadata(&history).unwrap();
        assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
        assert_eq!(fs::metadata(&history).unwrap().len(), 0);

        assert_eq!(
            fs::read_to_string(account_dir.join("AGENTS.md")).unwrap(),
            "# host agents\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("rules").join("rule-a.md")).unwrap(),
            "rule-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("skills").join("SKILL.md")).unwrap(),
            "skill-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("agents").join("agent.md")).unwrap(),
            "agent-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("hooks.json")).unwrap(),
            "{\"hook\":1}"
        );
        assert!(fs::symlink_metadata(account_dir.join("auth.json")).is_err());
        let config = account_dir.join("config.toml");
        let config_meta = fs::symlink_metadata(&config).unwrap();
        assert!(config_meta.is_file() && !config_meta.file_type().is_symlink());
        assert_eq!(fs::read_to_string(&config).unwrap(), "model = \"host-model\"\n");

        assert_no_symlinks_into(&account_dir, &host_dir);
        assert_eq!(
            fs::read_to_string(host_dir.join("auth.json")).unwrap(),
            r#"{"tokens":{"access_token":"host-secret"}}"#
        );
        assert_eq!(
            fs::read_to_string(host_dir.join("sessions").join("rollout-1.jsonl")).unwrap(),
            "{}\n"
        );
    }

    /// Stage-094 (S4a)：非 Claude/Codex 平台退回原浅软链骨架（零变化），且
    /// 祖先/嵌套安全守卫与旧骨架一致。
    #[test]
    fn full_copy_account_dir_falls_back_for_other_agents_and_keeps_guards() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Kimi);
        fs::create_dir_all(host_dir.join("sessions")).unwrap();
        fs::write(host_dir.join("sessions").join("s.json"), "{}").unwrap();
        let account_dir = data_dir.join("accounts").join("kimi").join("account-abcd1234");
        ensure_account_dir_full_copy_skeleton(AgentKind::Kimi, &account_dir, &home, &data_dir)
            .unwrap();
        #[cfg(unix)]
        assert!(fs::symlink_metadata(account_dir.join("sessions"))
            .unwrap()
            .file_type()
            .is_symlink());

        // 祖先目录与宿主目录内部嵌套仍被拒绝。
        let err = ensure_account_dir_full_copy_skeleton(
            AgentKind::Claude,
            tmp.path(),
            &home,
            &data_dir,
        )
        .expect_err("ancestor of user home must be rejected");
        assert!(err.to_string().contains("ancestor"), "got: {err}");
        let nested = home.join(".claude").join("nested-account");
        let err = ensure_account_dir_full_copy_skeleton(
            AgentKind::Claude,
            &nested,
            &home,
            &data_dir,
        )
        .expect_err("account dir inside host dir must be rejected");
        assert!(err.to_string().contains("nested"), "got: {err}");
    }
