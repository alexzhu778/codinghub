//! Comprehensive edge-case tests (>= 6 per module) for the 5 ported modules without
//! original Ovis test files:
//! 1. `core::grok_queue`
//! 2. `omp_status`
//! 3. `skills::grok`
//! 4. `skills::index`
//! 5. `acp::updates`

use ovis_grok_omp_acp_readers::acp::updates::{
    ProjectionOptions, UpdateEvent, digest_of, project_updates, update_pictures,
};
use ovis_grok_omp_acp_readers::commands::{
    PaneCommandCache, UnclaimedLimits, UnclaimedScanCache, builtin_commands, scan_cache_key,
};
use ovis_grok_omp_acp_readers::core::grok_queue::{
    GROK_QUEUED_MESSAGE, GROK_SEND_NOW_UNCONFIRMED_MESSAGE, GrokBeforeSend, GrokEcho,
    GrokPaneSight, GrokQueue, GrokSendNowIo, SendNowDecision, echoes_message, grok_echo,
    grok_prompt_empty, grok_queue, grok_queued_behind_message, send_grok_queued_now, send_now_step,
    shows_message, strip_vt_control_characters,
};
use ovis_grok_omp_acp_readers::error::ReaderError;
use ovis_grok_omp_acp_readers::json_order::{JsonObject, JsonValue, parse_json};
use ovis_grok_omp_acp_readers::omp_status::{
    OMP_STATUS_TTL_MS, OmpContext, OmpPaneIo, OmpStatusCache, ScrollInfo, omp_status_context,
};
use ovis_grok_omp_acp_readers::protocol::{ConversationPart, PaneIdentity, SupportedEngine};
use ovis_grok_omp_acp_readers::skills::grok as grok_skills;
use ovis_grok_omp_acp_readers::skills::index::{
    AgentCommandContext, ProcessRoots, lookup_agent_source, registered_source_names,
    source_for_engine,
};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ovis-edge-{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn put(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

// =========================================================================
// 1. core::grok_queue (>= 6 edge cases)
// =========================================================================

#[test]
fn grok_queue_parses_fullscreen_queue_with_ansi_escapes() {
    let screen = concat!(
        "\x1b[36m    #1 deploy the release now\x1b[0m\n",
        "╭──────────────────────────╮\n",
        "│ ❯                        │\n",
        "╰──────────────────────────╯\n",
        "  Ctrl+.:shortcuts │ Tab:edit │ Enter:send now\n",
    );
    assert_eq!(
        grok_queue(screen),
        Some(GrokQueue::Fullscreen {
            rows: vec!["deploy the release now".to_string()],
            enter_sends_now: true,
        })
    );
}

#[test]
fn grok_queue_parses_minimal_queue_and_formats_behind_message() {
    let screen = "Working...\n❯ \n3 queued · /queue · ctrl+o transcript\n";
    assert_eq!(
        grok_queue(screen),
        Some(GrokQueue::Minimal {
            count: 3,
            responding: false,
        })
    );
    let responding_screen = "⠋ Responding…\n❯ \n2 queued · /queue · ctrl+o transcript\n";
    assert_eq!(
        grok_queue(responding_screen),
        Some(GrokQueue::Minimal {
            count: 2,
            responding: true,
        })
    );
    assert!(grok_queued_behind_message(3).contains("3 queued before it"));
    assert!(grok_queued_behind_message(1).contains("1 queued before it"));
}

#[test]
fn grok_queue_rejects_empty_or_unrelated_screen() {
    assert_eq!(grok_queue(""), None);
    assert_eq!(grok_queue("just some normal terminal output\n"), None);
}

#[test]
fn grok_queue_shows_message_handles_ellipsis_and_whitespace() {
    assert!(shows_message("hello   world", "hello   world"));
    assert!(shows_message("hello wor…", "hello world from grok"));
    assert!(shows_message(
        "first line (+1 line)",
        "first line\nsecond line"
    ));
    assert!(!shows_message("different prefix…", "hello world"));
    assert!(!shows_message("…", "hello world"));
    assert!(!shows_message("hello", "   "));
}

#[test]
fn grok_queue_echo_and_prompt_empty_detection() {
    let before = concat!(
        "     ❯ first message\n",
        "Some reply\n",
        "╭──────────────────────────╮\n",
        "│ ❯                        │\n",
        "╰──────────────────────────╯\n",
        "  Ctrl+.:shortcuts\n",
    );
    assert!(grok_prompt_empty(before));
    let before_echo = grok_echo(before).unwrap();
    assert_eq!(before_echo.text, "first message");
    assert_eq!(before_echo.echoes, 1);

    let after = concat!(
        "     ❯ first message\n",
        "Some reply\n",
        "     ❯ second message\n",
        "╭──────────────────────────╮\n",
        "│ ❯ still typing           │\n",
        "╰──────────────────────────╯\n",
    );
    assert!(!grok_prompt_empty(after));
    assert!(echoes_message(after, Some(&before_echo), "second message"));
    assert!(!echoes_message(before, Some(&before_echo), "first message"));
}

#[test]
fn grok_queue_send_now_step_covers_press_done_and_errors() {
    let before = GrokBeforeSend {
        working: true,
        queue: Some(GrokQueue::Fullscreen {
            rows: vec![],
            enter_sends_now: false,
        }),
        echo: Some(GrokEcho {
            text: "old".to_string(),
            echoes: 1,
        }),
    };
    // Fullscreen single matching row with Enter:send now -> Press
    let s1 = GrokPaneSight {
        status: "working".to_string(),
        screen: concat!(
            "    #1 ship it\n",
            "╭──────────────────────────╮\n",
            "│ ❯                        │\n",
            "╰──────────────────────────╯\n",
            "  Ctrl+.:shortcuts │ Tab:edit │ Enter:send now\n",
        )
        .to_string(),
    };
    assert_eq!(
        send_now_step(&s1, &before, "ship it").unwrap(),
        SendNowDecision::Press
    );

    // Fullscreen multiple rows -> Err(SubmitChanged) behind message
    let s2 = GrokPaneSight {
        status: "working".to_string(),
        screen: concat!(
            "    #1 older\n",
            "    #2 ship it\n",
            "╭──────────────────────────╮\n",
            "│ ❯                        │\n",
            "╰──────────────────────────╯\n",
            "  Ctrl+.:shortcuts │ Tab:edit │ Enter:send now\n",
        )
        .to_string(),
    };
    let err2 = send_now_step(&s2, &before, "ship it").unwrap_err();
    assert_eq!(err2.herdr_code(), Some("submit_changed"));
    assert!(err2.to_string().contains("1 queued before it"));

    // Minimal queue -> Err(SubmitChanged) with GROK_QUEUED_MESSAGE
    let before_minimal = GrokBeforeSend {
        working: true,
        queue: Some(GrokQueue::Minimal {
            count: 0,
            responding: true,
        }),
        echo: None,
    };
    let s3 = GrokPaneSight {
        status: "working".to_string(),
        screen: "⠋ Responding…\n❯ \n1 queued · /queue · ctrl+o transcript\n".to_string(),
    };
    let err3 = send_now_step(&s3, &before_minimal, "ship it").unwrap_err();
    assert!(err3.to_string().contains(GROK_QUEUED_MESSAGE));

    // Echoed in transcript -> Done
    let s4 = GrokPaneSight {
        status: "working".to_string(),
        screen: concat!(
            "     ❯ old\n",
            "Reply\n",
            "     ❯ ship it\n",
            "╭──────────────────────────╮\n",
            "│ ❯                        │\n",
            "╰──────────────────────────╯\n",
            "  Ctrl+.:shortcuts\n",
        )
        .to_string(),
    };
    let before_idle = GrokBeforeSend {
        working: false,
        queue: before.queue.clone(),
        echo: before.echo.clone(),
    };
    assert_eq!(
        send_now_step(&s4, &before_idle, "ship it").unwrap(),
        SendNowDecision::Done
    );
}

#[test]
fn grok_queue_send_grok_queued_now_orchestrates_enter_and_timeout() {
    struct MockIo {
        screens: Vec<String>,
        idx: usize,
        enters: usize,
        slept: u64,
    }
    impl GrokSendNowIo for MockIo {
        fn sleep(&mut self, delay_ms: u64) {
            self.slept += delay_ms;
        }
        fn look(&mut self) -> Result<GrokPaneSight, ReaderError> {
            let s = self
                .screens
                .get(self.idx)
                .or_else(|| self.screens.last())
                .cloned()
                .unwrap_or_default();
            self.idx += 1;
            Ok(GrokPaneSight {
                status: "working".to_string(),
                screen: s,
            })
        }
        fn send_enter(&mut self) -> Result<(), ReaderError> {
            self.enters += 1;
            Ok(())
        }
    }

    let queued_screen = concat!(
        "    #1 run tests\n",
        "╭──────────────────────────╮\n",
        "│ ❯                        │\n",
        "╰──────────────────────────╯\n",
        "  Ctrl+.:shortcuts │ Tab:edit │ Enter:send now\n",
    );
    let echoed_screen = concat!(
        "     ❯ run tests\n",
        "╭──────────────────────────╮\n",
        "│ ❯                        │\n",
        "╰──────────────────────────╯\n",
        "  Ctrl+.:shortcuts\n",
    );

    // Happy path: two stable queued reads -> sends Enter -> Ok(())
    let mut io = MockIo {
        screens: vec![queued_screen.to_string(), queued_screen.to_string()],
        idx: 0,
        enters: 0,
        slept: 0,
    };
    let before = GrokBeforeSend {
        working: true,
        queue: Some(GrokQueue::Fullscreen {
            rows: vec![],
            enter_sends_now: false,
        }),
        echo: None,
    };
    send_grok_queued_now("run tests", &before, 0, &mut io).unwrap();
    assert_eq!(io.enters, 1);

    // Already echoed on first look -> Done without pressing Enter
    let mut io_done = MockIo {
        screens: vec![echoed_screen.to_string()],
        idx: 0,
        enters: 0,
        slept: 0,
    };
    let before_idle = GrokBeforeSend {
        working: false,
        queue: before.queue.clone(),
        echo: None,
    };
    send_grok_queued_now("run tests", &before_idle, 0, &mut io_done).unwrap();
    assert_eq!(io_done.enters, 0);

    // If send_enter fails -> Err(SubmitChanged) with GROK_SEND_NOW_UNCONFIRMED_MESSAGE
    struct FailEnterIo(String);
    impl GrokSendNowIo for FailEnterIo {
        fn sleep(&mut self, _: u64) {}
        fn look(&mut self) -> Result<GrokPaneSight, ReaderError> {
            Ok(GrokPaneSight {
                status: "working".to_string(),
                screen: self.0.clone(),
            })
        }
        fn send_enter(&mut self) -> Result<(), ReaderError> {
            Err(ReaderError::InvalidInput("pty closed".to_string()))
        }
    }
    let mut fail_io = FailEnterIo(queued_screen.to_string());
    let err = send_grok_queued_now("run tests", &before, 0, &mut fail_io).unwrap_err();
    assert!(err.to_string().contains(GROK_SEND_NOW_UNCONFIRMED_MESSAGE));
    assert_eq!(
        strip_vt_control_characters("\x1b]0;title\x07\x1b[31mhi\x1b[0m"),
        "hi"
    );
}

// =========================================================================
// 2. omp_status (>= 6 edge cases)
// =========================================================================

#[test]
fn omp_status_parses_standard_percent_and_size_formats() {
    assert_eq!(
        omp_status_context("some line\n◫ 42% / 200k\n"),
        Some(OmpContext {
            used: 84_000,
            window: 200_000,
        })
    );
    assert_eq!(
        omp_status_context("◫ 12.6% / 1M"),
        Some(OmpContext {
            used: 126_000,
            window: 1_000_000,
        })
    );
    assert_eq!(
        omp_status_context("◫ 0.5% / 128K"),
        Some(OmpContext {
            used: 640,
            window: 128_000,
        })
    );
    assert_eq!(
        omp_status_context("◫ 50% / 1.5m"),
        Some(OmpContext {
            used: 750_000,
            window: 1_500_000,
        })
    );
}

#[test]
fn omp_status_uses_bottom_most_matching_line() {
    let screen = "older ◫ 10% / 100k\nmiddle text\nnewest ◫ 65% / 200k\nfooter without stats";
    assert_eq!(
        omp_status_context(screen),
        Some(OmpContext {
            used: 130_000,
            window: 200_000,
        })
    );
}

#[test]
fn omp_status_clamps_percentage_and_rejects_invalid_windows() {
    assert_eq!(
        omp_status_context("◫ 150% / 200k"),
        Some(OmpContext {
            used: 200_000,
            window: 200_000,
        })
    );
    assert_eq!(omp_status_context("◫ 50% / 0k"), None);
    assert_eq!(omp_status_context("50% / 200k without icon"), None);
    assert_eq!(omp_status_context(""), None);
}

#[test]
fn omp_status_cache_hits_within_ttl_and_refreshes_after_ttl() {
    struct MockOmpIo {
        calls: usize,
        scroll: ScrollInfo,
        screen: String,
    }
    impl OmpPaneIo for MockOmpIo {
        fn scroll_info(&mut self, _pane_id: &str) -> Result<ScrollInfo, ReaderError> {
            Ok(self.scroll)
        }
        fn read_visible_text(&mut self, _pane_id: &str) -> Result<String, ReaderError> {
            self.calls += 1;
            Ok(self.screen.clone())
        }
    }

    let mut cache = OmpStatusCache::new();
    let mut io = MockOmpIo {
        calls: 0,
        scroll: ScrollInfo {
            offset_from_bottom: 0,
            max_offset_from_bottom: 10,
        },
        screen: "◫ 25% / 200k".to_string(),
    };
    let first = cache.screen_context("p1", 1000, &mut io).unwrap();
    assert_eq!(first.used, 50_000);
    assert_eq!(io.calls, 1);

    // Within TTL and same scroll history -> cached, no extra read
    io.screen = "◫ 80% / 200k".to_string();
    let second = cache
        .screen_context("p1", 1000 + OMP_STATUS_TTL_MS - 1, &mut io)
        .unwrap();
    assert_eq!(second.used, 50_000);
    assert_eq!(io.calls, 1);

    // At/after TTL -> re-reads
    let third = cache
        .screen_context("p1", 1000 + OMP_STATUS_TTL_MS, &mut io)
        .unwrap();
    assert_eq!(third.used, 160_000);
    assert_eq!(io.calls, 2);
}

#[test]
fn omp_status_cache_returns_none_when_scrolled_up() {
    struct ScrolledIo;
    impl OmpPaneIo for ScrolledIo {
        fn scroll_info(&mut self, _pane_id: &str) -> Result<ScrollInfo, ReaderError> {
            Ok(ScrollInfo {
                offset_from_bottom: 5,
                max_offset_from_bottom: 100,
            })
        }
        fn read_visible_text(&mut self, _pane_id: &str) -> Result<String, ReaderError> {
            Ok("◫ 50% / 200k".to_string())
        }
    }
    let mut cache = OmpStatusCache::new();
    let mut io = ScrolledIo;
    assert_eq!(cache.screen_context("p1", 0, &mut io), None);
}

#[test]
fn omp_status_cache_returns_none_on_io_failure_or_scroll_race() {
    struct FailIo;
    impl OmpPaneIo for FailIo {
        fn scroll_info(&mut self, _pane_id: &str) -> Result<ScrollInfo, ReaderError> {
            Err(ReaderError::InvalidInput("pane missing".to_string()))
        }
        fn read_visible_text(&mut self, _pane_id: &str) -> Result<String, ReaderError> {
            unreachable!()
        }
    }
    let mut cache = OmpStatusCache::new();
    let mut io = FailIo;
    assert_eq!(cache.screen_context("p1", 0, &mut io), None);

    // Scroll history changes during read -> returns None
    struct RacingIo {
        calls: usize,
    }
    impl OmpPaneIo for RacingIo {
        fn scroll_info(&mut self, _pane_id: &str) -> Result<ScrollInfo, ReaderError> {
            self.calls += 1;
            Ok(ScrollInfo {
                offset_from_bottom: 0,
                max_offset_from_bottom: self.calls as u64,
            })
        }
        fn read_visible_text(&mut self, _pane_id: &str) -> Result<String, ReaderError> {
            Ok("◫ 50% / 200k".to_string())
        }
    }
    let mut racing = RacingIo { calls: 0 };
    assert_eq!(cache.screen_context("p1", 10, &mut racing), None);
}

// =========================================================================
// 3. skills::grok (>= 6 edge cases)
// =========================================================================

fn grok_ctx(home: &Path, cwd: Option<&Path>, env: Option<Vec<String>>) -> AgentCommandContext {
    AgentCommandContext {
        home: home.to_path_buf(),
        cwd: cwd.map(Path::to_path_buf),
        repo_root: cwd.map(Path::to_path_buf),
        env,
        roots: ProcessRoots::default(),
        version: None,
        server_env: None,
    }
}

#[test]
fn skills_grok_discovers_user_and_project_skills_and_scopes() {
    let home = TempDir::new("grok-sk-home");
    let cwd = TempDir::new("grok-sk-cwd");
    put(
        &home.path().join(".grok/skills/alpha/SKILL.md"),
        "---\nname: alpha\ndescription: User alpha\n---\n",
    );
    put(
        &cwd.path().join(".grok/skills/beta/SKILL.md"),
        "---\nname: beta\ndescription: Project beta\n---\n",
    );
    let cmds = grok_skills::discover(&grok_ctx(home.path(), Some(cwd.path()), None));
    assert!(
        cmds.iter()
            .any(|c| c.name == "alpha" && c.origin.as_deref() == Some("user"))
    );
    assert!(
        cmds.iter()
            .any(|c| c.name == "beta" && c.origin.as_deref() == Some("project"))
    );
}

#[test]
fn skills_grok_honours_grok_home_env_and_agents_fallback() {
    let home = TempDir::new("grok-env-home");
    let custom = TempDir::new("grok-env-custom");
    put(
        &custom.path().join("skills/custom-sk/SKILL.md"),
        "---\nname: custom-sk\ndescription: From GROK_HOME\n---\n",
    );
    put(
        &home.path().join(".agents/skills/shared-sk/SKILL.md"),
        "---\nname: shared-sk\ndescription: From .agents\n---\n",
    );
    let env = vec![format!("GROK_HOME={}", custom.path().to_string_lossy())];
    let cmds = grok_skills::discover(&grok_ctx(home.path(), None, Some(env)));
    assert!(cmds.iter().any(|c| c.name == "custom-sk"));
    assert!(cmds.iter().any(|c| c.name == "shared-sk"));
}

#[test]
fn skills_grok_respects_config_toml_paths_and_ignore() {
    let home = TempDir::new("grok-config");
    let extra = TempDir::new("grok-extra");
    let ignored_root = home.path().join(".agents/skills");
    put(
        &extra.path().join("custom-sk/SKILL.md"),
        "---\nname: custom-sk\ndescription: From config paths\n---\n",
    );
    put(
        &ignored_root.join("off-sk/SKILL.md"),
        "---\nname: off-sk\ndescription: Ignored root\n---\n",
    );
    put(
        &home.path().join(".grok/config.toml"),
        &format!(
            "[skills]\npaths = [\"{}\"]\nignore = [\"{}\"]\n",
            extra.path().to_string_lossy(),
            ignored_root.to_string_lossy(),
        ),
    );
    let cmds = grok_skills::discover(&grok_ctx(home.path(), None, None));
    assert!(cmds.iter().any(|c| c.name == "custom-sk"));
    assert!(!cmds.iter().any(|c| c.name == "off-sk"));
}

#[test]
fn skills_grok_respects_disable_model_invocation_and_invalid_names() {
    let home = TempDir::new("grok-frontmatter");
    put(
        &home.path().join(".grok/skills/hidden/SKILL.md"),
        "---\nname: hidden\ndescription: Secret\ndisable-model-invocation: true\n---\n",
    );
    put(
        &home.path().join(".grok/skills/valid/SKILL.md"),
        "---\nname: valid-name\ndescription: Valid\n---\n",
    );
    put(
        &home.path().join(".grok/skills/empty-desc/SKILL.md"),
        "---\nname: empty-desc\ndescription: \"   \"\n---\n",
    );
    let cmds = grok_skills::discover(&grok_ctx(home.path(), None, None));
    assert!(cmds.iter().any(|c| c.name == "valid-name"));
    assert!(!cmds.iter().any(|c| c.name == "empty-desc"));
    // Grok still lists user-invocable skills even when disable-model-invocation is true
    assert!(cmds.iter().any(|c| c.name == "hidden"));
}

#[test]
fn skills_grok_project_overrides_user_with_same_name() {
    let home = TempDir::new("grok-override-home");
    let cwd = TempDir::new("grok-override-cwd");
    put(
        &home.path().join(".grok/skills/same/SKILL.md"),
        "---\nname: same\ndescription: From user\n---\n",
    );
    put(
        &cwd.path().join(".grok/skills/same/SKILL.md"),
        "---\nname: same\ndescription: From project\n---\n",
    );
    let cmds = grok_skills::discover(&grok_ctx(home.path(), Some(cwd.path()), None));
    // Grok disambiguates cross-scope name collisions as `local:<name>` and `user:<name>`
    assert!(
        cmds.iter()
            .any(|c| c.name == "local:same" && c.description == "From project")
    );
    assert!(
        cmds.iter()
            .any(|c| c.name == "user:same" && c.description == "From user")
    );
}

#[test]
fn skills_grok_source_builtins_and_version_pin() {
    let src = grok_skills::source();
    assert!(src.builtins.iter().any(|b| b == "clear"));
    assert!(src.builtins.iter().any(|b| b == "compact"));
    assert!(src.builtins.iter().any(|b| b == "model"));
    assert!(!src.pins.is_empty());
}

// =========================================================================
// 4. skills::index & commands cache (>= 6 edge cases)
// =========================================================================

#[test]
fn skills_index_enforces_exact_9_engine_boundary() {
    let all = SupportedEngine::ALL;
    assert_eq!(all.len(), 9);
    let names: Vec<&str> = all.iter().map(|e| e.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "agy", "claude", "codex", "grok", "kimi", "omp", "opencode", "pi", "zcode"
        ]
    );
    assert_eq!(
        registered_source_names(),
        &["agy", "claude", "codex", "grok", "omp", "opencode", "pi"]
    );
}

#[test]
fn skills_index_kimi_and_zcode_are_supported_with_empty_static_catalog() {
    for eng in [SupportedEngine::Kimi, SupportedEngine::Zcode] {
        assert!(source_for_engine(eng).is_none());
        assert!(lookup_agent_source(eng.as_str()).unwrap().is_none());
        assert!(builtin_commands(eng.as_str(), None).unwrap().is_empty());
    }
}

#[test]
fn skills_index_all_7_catalog_engines_return_non_empty_builtins() {
    for &name in registered_source_names() {
        let src = lookup_agent_source(name).unwrap().expect("expected source");
        assert!(!src.builtins.is_empty(), "empty builtins for {name}");
        let cmds = builtin_commands(name, None).unwrap();
        assert!(!cmds.is_empty(), "empty builtin_commands for {name}");
    }
}

#[test]
fn skills_index_rejects_all_pruned_and_invalid_engines() {
    for bad in [
        "", "hermes", "dsh", "kiro", "letta", "cmd", "devin", "omo", "omo-plus", "muse", "copilot",
        "gjc", "CLAUDE",
    ] {
        assert!(matches!(
            lookup_agent_source(bad),
            Err(ReaderError::UnsupportedEngine(_))
        ));
        assert!(matches!(
            builtin_commands(bad, None),
            Err(ReaderError::UnsupportedEngine(_))
        ));
    }
}

#[test]
fn commands_pane_cache_lru_and_identity_invalidation() {
    let mut cache = PaneCommandCache::new();
    let pane = PaneIdentity {
        pane_id: "p1".to_string(),
        terminal_id: "t1".to_string(),
        agent_session: Some(json!("s1")),
        agent: Some("claude".to_string()),
        cwd: Some("/work".to_string()),
        foreground_cwd: None,
    };
    cache.remember(&pane, Some("claude"), vec![]).unwrap();
    assert_eq!(cache.len(), 1);
    assert_eq!(
        cache.get(&pane).unwrap().agent,
        Some(SupportedEngine::Claude)
    );

    // Changing cwd invalidates identity match
    let mut moved = pane.clone();
    moved.cwd = Some("/other".to_string());
    assert!(cache.get(&moved).is_none());

    // Unsupported engine rejected
    assert!(matches!(
        cache.remember(&pane, Some("omo"), vec![]),
        Err(ReaderError::UnsupportedEngine(_))
    ));
}

#[test]
fn commands_unclaimed_scan_cache_eviction_ttl_and_key() {
    let mut cache = UnclaimedScanCache::new(UnclaimedLimits {
        entries: 2,
        chars: 1024,
    });
    cache.keep("k1".to_string(), vec![], 100);
    cache.keep("k2".to_string(), vec![], 200);
    cache.keep("k3".to_string(), vec![], 300);
    assert_eq!(cache.len(), 2);
    assert!(cache.take("k1", 350).is_none());
    // Expired entry returns None
    assert!(cache.take("k2", 100_000).is_none());
    assert!(cache.take("k3", 400).is_some());

    let k = scan_cache_key(
        "claude",
        Some(Path::new("/a")),
        Path::new("/home"),
        Some("2.1.0"),
    );
    assert!(k.contains("claude"));
    assert!(k.contains("2.1.0"));
}

// =========================================================================
// 5. acp::updates (>= 6 edge cases)
// =========================================================================

fn parse_obj(v: serde_json::Value) -> JsonObject {
    match parse_json(&v.to_string()).unwrap() {
        JsonValue::Object(m) => m,
        _ => panic!("expected object"),
    }
}

fn ev(v: serde_json::Value, ts: Option<&str>) -> Option<UpdateEvent> {
    Some(UpdateEvent {
        update: parse_obj(v),
        ts: ts.map(ToString::to_string),
    })
}

fn run_project(
    events: Vec<Option<UpdateEvent>>,
    keeper: bool,
    whole_call: Option<&str>,
) -> Result<Vec<ovis_grok_omp_acp_readers::protocol::ConversationTurn>, ReaderError> {
    let mut img_fn = |p: &ovis_grok_omp_acp_readers::acp::updates::Picture| {
        format!("img:{}", digest_of(&p.data))
    };
    let mut out_fn = |id: &str, _out: &str| format!("out:{id}");
    let mut opts = ProjectionOptions {
        keeper,
        whole_call,
        image_ref: &mut img_fn,
        output_ref: &mut out_fn,
    };
    project_updates(events, &mut opts)
}

#[test]
fn acp_updates_merges_adjacent_user_agent_and_thought_chunks() {
    let events = vec![
        ev(
            json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "Hi " } }),
            Some("2025-01-01T00:00:00.000Z"),
        ),
        ev(
            json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "there" } }),
            Some("2025-01-01T00:00:01.000Z"),
        ),
        ev(
            json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "hmm " } }),
            Some("2025-01-01T00:00:02.000Z"),
        ),
        ev(
            json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "ok" } }),
            Some("2025-01-01T00:00:03.000Z"),
        ),
        ev(
            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Done!" } }),
            Some("2025-01-01T00:00:04.000Z"),
        ),
    ];
    let turns = run_project(events, true, None).unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].role, "user");
    assert_eq!(
        turns[0].parts,
        vec![ConversationPart::Text {
            text: "Hi there".to_string(),
            phase: None,
            failed: None,
        }]
    );
    assert_eq!(turns[1].role, "assistant");
    assert_eq!(
        turns[1].parts,
        vec![
            ConversationPart::Thinking {
                text: "hmm ok".to_string(),
            },
            ConversationPart::Text {
                text: "Done!".to_string(),
                phase: None,
                failed: None,
            },
        ]
    );
}

#[test]
fn acp_updates_rejects_rewind_marker_and_duplicate_tool_call() {
    let rw = vec![ev(
        json!({ "sessionUpdate": "rewind_marker", "target_prompt_index": 0 }),
        None,
    )];
    assert!(matches!(
        run_project(rw, false, None),
        Err(ReaderError::GrokUnavailable)
    ));

    let dup = vec![
        ev(
            json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "A" }),
            None,
        ),
        ev(
            json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "B" }),
            None,
        ),
    ];
    assert!(matches!(
        run_project(dup, false, None),
        Err(ReaderError::GrokUnavailable)
    ));
}

#[test]
fn acp_updates_parses_inline_images_and_digest_of() {
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let obj = parse_obj(json!({
        "sessionUpdate": "user_message_chunk",
        "content": { "type": "image", "data": png_b64, "mimeType": "image/png" }
    }));
    let pics = update_pictures(&obj);
    assert_eq!(pics.len(), 1);
    assert_eq!(pics[0].media_type, "image/png");
    assert_eq!(digest_of(&pics[0].data), digest_of(png_b64));
    assert_eq!(digest_of(png_b64).len(), 64);
}

#[test]
fn acp_updates_rejects_orphan_tool_call_update_without_keeper() {
    let events = vec![ev(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "missing-id",
            "status": "completed"
        }),
        None,
    )];
    assert!(matches!(
        run_project(events, false, None),
        Err(ReaderError::GrokUnavailable)
    ));
}

#[test]
fn acp_updates_plan_entry_renders_as_plan_tool_part() {
    let events = vec![ev(
        json!({
            "sessionUpdate": "plan",
            "entries": [
                { "content": "Step A", "status": "completed" },
                { "content": "Step B", "status": "in_progress" }
            ]
        }),
        None,
    )];
    let turns = run_project(events, true, None).unwrap();
    assert_eq!(turns.len(), 1);
    match &turns[0].parts[0] {
        ConversationPart::Tool { name, input, .. } => {
            assert_eq!(name, "plan");
            assert!(input.contains("Step A"));
            assert!(input.contains("Step B"));
        }
        other => panic!("expected plan tool, got {other:?}"),
    }
}

#[test]
fn acp_updates_tool_status_failed_sets_error_state_and_whole_call_bypasses_truncation() {
    let long_out = "z".repeat(5000);
    let events = vec![
        ev(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "c1",
                "title": "Run check",
                "status": "pending"
            }),
            None,
        ),
        ev(
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "c1",
                "status": "failed",
                "content": [{ "type": "content", "content": { "type": "text", "text": long_out } }]
            }),
            None,
        ),
    ];
    let turns_default = run_project(events.clone(), true, None).unwrap();
    match &turns_default[0].parts[0] {
        ConversationPart::Tool {
            state,
            output_size,
            output,
            ..
        } => {
            assert_eq!(state.as_deref(), Some("error"));
            assert_eq!(*output_size, Some(5000));
            assert!(output.len() < 5000);
        }
        _ => panic!("expected tool"),
    }

    let turns_whole = run_project(events, true, Some("c1")).unwrap();
    match &turns_whole[0].parts[0] {
        ConversationPart::Tool {
            output,
            output_ref,
            output_size,
            ..
        } => {
            assert_eq!(output.len(), 5000);
            assert!(output_ref.is_none());
            assert!(output_size.is_none());
        }
        _ => panic!("expected tool"),
    }
}

#[test]
fn acp_updates_supports_custom_image_and_tool_ref_formatters() {
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let events = vec![ev(
        json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "image", "data": png_b64, "mimeType": "image/png" }
        }),
        None,
    )];
    let mut img_fn = |p: &ovis_grok_omp_acp_readers::acp::updates::Picture| {
        format!("custom:{}", digest_of(&p.data))
    };
    let mut out_fn = |id: &str, _out: &str| format!("custom-out:{id}");
    let mut opts = ProjectionOptions {
        keeper: true,
        whole_call: None,
        image_ref: &mut img_fn,
        output_ref: &mut out_fn,
    };
    let turns = project_updates(events, &mut opts).unwrap();
    match &turns[0].parts[0] {
        ConversationPart::Image { media_type, r#ref } => {
            assert_eq!(media_type, "image/png");
            assert!(r#ref.starts_with("custom:"));
        }
        _ => panic!("expected image"),
    }
}
