use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

use ovis_store_primitives::{
    AgentSessionInfo, BudgetNode, EncodedOutputFrame, FAVICON_CANDIDATES, FileKind,
    InMemoryAttributeBackend, LINUX_ACCESS_LIST, MAX_RETENTION_DEPTH, OutputZstd,
    PureRustZstdCompressor, ResumeLockRegistry, STORED_SESSION_ARG, SUPPORTED_ENGINES,
    StorePrimitivesError, TERMINAL_ZSTD, TERMINAL_ZSTD_MIN_BYTES, UnsupportedAttributeBackend,
    ZstdCompressor, check_private_state, check_retention_budget, check_retention_budget_graph,
    copy_file_attributes, copy_file_attributes_bool, find_project_favicon,
    find_project_favicon_checked, is_harmless_group, is_supported_engine, is_unsupported_errno,
    is_valid_session_id, is_valid_stored_session_id, offers_zstd, opens_zstd_stream,
    prepare_private_state, private_group, private_state_refusal_with_group, publish_private_state,
    resume_session_id, stored_session_of_launch, sync_directory, within_retention_budget,
    write_private_state,
};
use serde_json::json;
use tempfile::tempdir;

// ============================================================================
// 1. private_state boundary tests (>= 5)
// ============================================================================

#[test]
fn private_state_write_and_mode_enforcement() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("nested").join("devices.json");
    let res =
        write_private_state(&target, &json!({"paired": ["phone-1"]}), "linux", false).unwrap();
    assert!(res.directory_synced);
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "{\n  \"paired\": [\n    \"phone-1\"\n  ]\n}\n"
    );
    #[cfg(unix)]
    assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o600);
}

#[test]
fn private_state_preserves_narrower_0400_mode_never_widens() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("vapid.json");
    fs::write(&target, "{}").unwrap();
    #[cfg(unix)]
    fs::set_permissions(&target, fs::Permissions::from_mode(0o400)).unwrap();

    write_private_state(&target, &json!({"key": "v2"}), "linux", false).unwrap();
    #[cfg(unix)]
    assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o400);
}

#[test]
fn private_state_refusal_repairs_group_world_write_when_enabled_and_refuses_when_disabled() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("secret.json");
    fs::write(&target, "{}").unwrap();
    #[cfg(unix)]
    {
        fs::set_permissions(&target, fs::Permissions::from_mode(0o666)).unwrap();
        let uid = fs::metadata(&target).unwrap().uid();

        let refused = private_state_refusal_with_group(&target, "linux", Some(uid), false, None);
        assert!(
            refused
                .unwrap()
                .contains("can be written by another account")
        );

        let repaired = private_state_refusal_with_group(&target, "linux", Some(uid), true, None);
        assert!(repaired.is_none());
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o022, 0);
    }
}

#[test]
fn private_state_refusal_skips_win32_and_rejects_wrong_uid_or_dangling_symlink() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("record.json");
    fs::write(&target, "{}").unwrap();

    assert!(private_state_refusal_with_group(&target, "win32", Some(99999), false, None).is_none());

    #[cfg(unix)]
    {
        let wrong_uid = fs::metadata(&target).unwrap().uid().wrapping_add(1);
        let refused =
            private_state_refusal_with_group(&target, "linux", Some(wrong_uid), true, None);
        assert!(refused.unwrap().contains("is owned by uid"));

        let dangling = dir.path().join("dangling.json");
        symlink(dir.path().join("does-not-exist"), &dangling).unwrap();
        let uid = fs::symlink_metadata(&dangling).unwrap().uid();
        let sym_err = private_state_refusal_with_group(&dangling, "linux", Some(uid), true, None);
        assert!(sym_err.unwrap().contains("could not be followed"));
    }
}

#[test]
fn private_state_private_group_and_harmless_group_rules() {
    let nss_local = "passwd: files systemd\ngroup: files\n";
    let groups = "alice:x:1000:alice\nstaff:x:20:alice,bob\n";
    let passwd = "alice:x:1000:1000::/home/alice:/bin/bash\nbob:x:1001:1001::/home/bob:/bin/bash\n";
    assert_eq!(
        private_group("alice", 1000, groups, passwd, nss_local),
        Some(1000)
    );
    assert_eq!(private_group("alice", 20, groups, passwd, nss_local), None);

    // Non-local NSS source (ldap) must return None
    let nss_ldap = "passwd: files ldap\ngroup: files\n";
    assert_eq!(private_group("alice", 1000, groups, passwd, nss_ldap), None);

    // macOS admin group (80) is harmless only under Homebrew prefixes
    assert!(is_harmless_group(
        "darwin",
        80,
        "/opt/homebrew/bin/hc",
        None
    ));
    assert!(!is_harmless_group("darwin", 80, "/tmp/hc", None));
    assert!(is_harmless_group("linux", 1000, "/tmp/x", Some(1000)));
}

#[test]
fn private_state_prepare_publish_sync_and_empty_path_error() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("state.json");
    let temp = prepare_private_state(&target, &json!({"ok": true}), "linux", false).unwrap();
    assert!(temp.exists());
    let pub_res = publish_private_state(&temp, &target, "linux").unwrap();
    assert!(pub_res.directory_synced);
    assert!(!temp.exists());
    assert!(target.exists());

    assert!(!sync_directory(dir.path(), "win32").directory_synced);
    assert!(matches!(
        prepare_private_state(std::path::Path::new(""), &json!({}), "linux", false),
        Err(StorePrimitivesError::InvalidArgument(_))
    ));
    assert!(check_private_state(&target, "win32", None, true).is_ok());
}

// ============================================================================
// 2. retention_budget boundary tests (>= 5)
// ============================================================================

#[test]
fn retention_budget_primitives_and_empty_string_exact_boundary() {
    assert!(within_retention_budget(&json!(""), 0));
    assert!(!within_retention_budget(&json!(null), 0));
    assert!(!within_retention_budget(&json!(null), 7));
    assert!(within_retention_budget(&json!(null), 8));
    assert!(within_retention_budget(&json!(true), 8));
    assert!(within_retention_budget(&json!(42), 8));
}

#[test]
fn retention_budget_utf16_surrogate_pair_length() {
    // 😀 is 2 UTF-16 code units => 2 * 2 = 4 bytes in JS
    assert_eq!(check_retention_budget(&json!("😀"), 4).unwrap(), 4);
    assert!(matches!(
        check_retention_budget(&json!("😀"), 3),
        Err(StorePrimitivesError::BudgetExceeded {
            limit: 3,
            estimated: 4
        })
    ));
}

#[test]
fn retention_budget_array_counts_object_entries_index_keys() {
    // Array overhead = 64; element 0 => key "0" (2 bytes) + value 1 (8 bytes) => total 74
    assert_eq!(check_retention_budget(&json!([1]), 74).unwrap(), 74);
    assert!(!within_retention_budget(&json!([1]), 73));
}

#[test]
fn retention_budget_depth_limit_100_passes_and_101_fails() {
    // Build nested object of depth 100 (leaf at depth 100)
    let mut deep_ok = json!(1);
    for _ in 0..MAX_RETENTION_DEPTH {
        deep_ok = json!({ "a": deep_ok });
    }
    assert!(within_retention_budget(&deep_ok, 1_000_000));

    // One more level puts leaf at depth 101 -> must fail
    let deep_fail = json!({ "a": deep_ok });
    assert!(!within_retention_budget(&deep_fail, 1_000_000));
}

#[test]
fn retention_budget_graph_deduplicates_shared_object_ids() {
    let shared_child = BudgetNode::Object {
        id: 42,
        entries: vec![(
            BudgetNode::String("k".to_string()),
            BudgetNode::String("12345".to_string()),
        )],
    };
    let root = BudgetNode::Object {
        id: 1,
        entries: vec![
            (BudgetNode::String("a".to_string()), shared_child.clone()),
            (BudgetNode::String("b".to_string()), shared_child),
        ],
    };
    // root(64) + "a"(2) + child(64 + "k"(2) + "12345"(10)) + "b"(2) + child_seen(0) = 144
    assert_eq!(check_retention_budget_graph(&root, 200).unwrap(), 144);
    assert!(check_retention_budget_graph(&root, 143).is_err());
}

// ============================================================================
// 3. output_zstd boundary tests (>= 5)
// ============================================================================

#[test]
fn output_zstd_streaming_roundtrip_and_magic_header_detection() {
    let mut encoder = OutputZstd::new();
    let mut decoder = OutputZstd::new();

    let first_plain = format!("hello {}", "X".repeat(300));
    let first_b64 = encoder.compress_base64(&first_plain).unwrap();
    assert!(opens_zstd_stream(&first_b64));
    assert_eq!(
        decoder
            .decompress_base64(&first_b64, first_plain.len())
            .unwrap(),
        first_plain
    );

    let second_plain = "next flushed chunk \u{feff}with BOM and unicode 🚀";
    let second_b64 = encoder.compress_base64(second_plain).unwrap();
    assert!(!opens_zstd_stream(&second_b64));
    assert_eq!(
        decoder
            .decompress_base64(&second_b64, second_plain.len())
            .unwrap(),
        second_plain
    );
}

#[test]
fn output_zstd_threshold_gating_keeps_short_frames_plain() {
    let mut encoder = OutputZstd::new();
    let short = "A".repeat(TERMINAL_ZSTD_MIN_BYTES - 1);
    let frame = encoder.encode_frame(&short, TERMINAL_ZSTD_MIN_BYTES);
    assert_eq!(frame, EncodedOutputFrame::Plain { data: short });
    assert!(offers_zstd(Some(TERMINAL_ZSTD)));
    assert!(!offers_zstd(Some("gzip")));
    assert!(!offers_zstd(None));
}

#[test]
fn output_zstd_benefit_check_degrades_incompressible_payload_to_plain() {
    let mut encoder = OutputZstd::new();
    // 300 distinct-pattern bytes without runs >= 6 won't shrink after base64 expansion
    let incompressible: String = (0..300)
        .map(|i| char::from(b'a' + ((i * 7 + (i / 26)) % 26) as u8))
        .collect();
    let frame = encoder.encode_frame(&incompressible, TERMINAL_ZSTD_MIN_BYTES);
    assert_eq!(
        frame,
        EncodedOutputFrame::Plain {
            data: incompressible
        }
    );
}

#[test]
fn output_zstd_close_rejects_further_compress_and_encode_frame_degrades() {
    let mut encoder = OutputZstd::new();
    encoder.close();
    assert!(encoder.is_closed());
    assert!(matches!(
        encoder.compress_base64("hello"),
        Err(StorePrimitivesError::CompressionError(_))
    ));
    let payload = "Z".repeat(512);
    assert_eq!(
        encoder.encode_frame(&payload, TERMINAL_ZSTD_MIN_BYTES),
        EncodedOutputFrame::Plain { data: payload }
    );
}

struct FailingCompressor;
impl ZstdCompressor for FailingCompressor {
    fn compress_flush(&mut self, _input: &[u8]) -> Result<Vec<u8>, StorePrimitivesError> {
        Err(StorePrimitivesError::CompressionError(
            "codec fault".to_string(),
        ))
    }
    fn decompress(&mut self, _input: &[u8]) -> Result<Vec<u8>, StorePrimitivesError> {
        Err(StorePrimitivesError::CompressionError(
            "codec fault".to_string(),
        ))
    }
}

#[test]
fn output_zstd_injectable_compressor_error_degrades_cleanly_and_validates_decoded_length() {
    let mut faulty = OutputZstd::with_compressor(FailingCompressor);
    assert!(faulty.compress_base64("abc").is_err());
    let big = "A".repeat(400);
    assert_eq!(
        faulty.encode_frame(&big, TERMINAL_ZSTD_MIN_BYTES),
        EncodedOutputFrame::Plain { data: big }
    );

    let mut codec = OutputZstd::new();
    let encoded = codec.compress_base64("hello").unwrap();
    let mut dec = OutputZstd::with_compressor(PureRustZstdCompressor::new());
    let err = dec.decompress_base64(&encoded, 999).unwrap_err();
    assert!(err.to_string().contains("decoded to 5 bytes, not 999"));
}

// ============================================================================
// 4. file_attributes boundary tests (>= 5)
// ============================================================================

#[test]
fn file_attributes_copies_xattrs_and_removes_stale_inherited_attrs() {
    let mut backend = InMemoryAttributeBackend::new();
    backend.insert_attr(1, "user.tag", b"v1".to_vec());
    backend.insert_attr(1, LINUX_ACCESS_LIST, vec![1, 2, 3]);
    backend.insert_attr(2, "user.inherited", b"old".to_vec());
    backend.insert_attr(2, "user.other_stale", b"drop".to_vec());

    copy_file_attributes(&mut backend, 1, 2, "linux").unwrap();
    let dst = backend.attrs_of(2);
    assert_eq!(dst.get("user.tag"), Some(&b"v1".to_vec()));
    assert_eq!(dst.get(LINUX_ACCESS_LIST), Some(&vec![1, 2, 3]));
    assert!(!dst.contains_key("user.inherited"));
    assert!(!dst.contains_key("user.other_stale"));
}

#[test]
fn file_attributes_linux_acl_failure_aborts_while_non_acl_failure_continues() {
    let mut backend = InMemoryAttributeBackend::new();
    backend.insert_attr(1, "user.label", b"ok".to_vec());
    backend.insert_attr(1, "user.broken", b"skip".to_vec());
    backend
        .set_errors
        .insert((2, "user.broken".to_string()), 13);
    // Non-ACL set failure is ignored
    assert!(copy_file_attributes_bool(&mut backend, 1, 2, "linux"));
    assert_eq!(backend.attrs_of(2).get("user.label"), Some(&b"ok".to_vec()));

    // ACL set failure MUST fail
    backend.insert_attr(1, LINUX_ACCESS_LIST, vec![9, 9]);
    backend
        .set_errors
        .insert((2, LINUX_ACCESS_LIST.to_string()), 13);
    let err = copy_file_attributes(&mut backend, 1, 2, "linux").unwrap_err();
    assert!(matches!(err, StorePrimitivesError::AttributeError(_)));
}

#[test]
fn file_attributes_enotsup_treated_as_empty_while_other_list_errors_abort() {
    assert!(is_unsupported_errno("linux", 95));
    assert!(is_unsupported_errno("darwin", 45));
    assert!(is_unsupported_errno("darwin", 102));
    assert!(!is_unsupported_errno("linux", 45));

    let mut backend = InMemoryAttributeBackend::new();
    backend.list_errors.insert(1, 95); // ENOTSUP on linux
    backend.list_errors.insert(2, 95);
    assert!(copy_file_attributes(&mut backend, 1, 2, "linux").is_ok());

    backend.list_errors.insert(1, 5); // EIO -> must abort
    assert!(matches!(
        copy_file_attributes(&mut backend, 1, 2, "linux"),
        Err(StorePrimitivesError::AttributeError(_))
    ));
}

#[test]
fn file_attributes_darwin_acl_copy_success_and_failure() {
    let mut backend = InMemoryAttributeBackend::new();
    backend.darwin_acl_mode = true;
    backend.acls.insert(1, Some(vec![0xaa, 0xbb]));
    copy_file_attributes(&mut backend, 1, 2, "darwin").unwrap();
    assert_eq!(backend.acls.get(&2), Some(&Some(vec![0xaa, 0xbb])));

    backend.acl_copy_error = Some(13);
    assert!(matches!(
        copy_file_attributes(&mut backend, 1, 2, "darwin"),
        Err(StorePrimitivesError::AttributeError(_))
    ));
}

#[test]
fn file_attributes_unavailable_backend_or_unsupported_platform_returns_error() {
    let mut unsupported = UnsupportedAttributeBackend;
    assert!(!copy_file_attributes_bool(&mut unsupported, 1, 2, "linux"));
    let mut mem = InMemoryAttributeBackend::new();
    assert!(matches!(
        copy_file_attributes(&mut mem, 1, 2, "win32"),
        Err(StorePrimitivesError::AttributeError(_))
    ));
}

// ============================================================================
// 5. project_favicon boundary tests (>= 5)
// ============================================================================

#[test]
fn project_favicon_candidates_count_and_priority_order() {
    assert_eq!(FAVICON_CANDIDATES.len(), 33);
    assert_eq!(FAVICON_CANDIDATES[0], "favicon.svg");
    assert_eq!(FAVICON_CANDIDATES[32], ".github/logo.png");
}

#[test]
fn project_favicon_prefers_higher_priority_candidate() {
    let dir = tempdir().unwrap();
    fs::create_dir_all(dir.path().join("public")).unwrap();
    fs::write(dir.path().join("public/favicon.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    fs::write(dir.path().join("favicon.svg"), b"<svg></svg>").unwrap();

    let found = find_project_favicon(dir.path().to_str().unwrap()).unwrap();
    assert_eq!(found.name, "favicon.svg");
    assert_eq!(found.kind, FileKind::Image);
}

#[test]
fn project_favicon_falls_back_to_nested_framework_icon() {
    let dir = tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src/app")).unwrap();
    fs::write(dir.path().join("src/app/icon.png"), b"\x89PNG\r\n\x1a\n").unwrap();

    let found = find_project_favicon(dir.path().to_str().unwrap()).unwrap();
    assert_eq!(found.name, "icon.png");
    assert!(found.path.ends_with("src/app/icon.png"));
    assert_eq!(found.kind, FileKind::Image);
}

#[test]
fn project_favicon_returns_none_when_empty_or_relative_root() {
    let dir = tempdir().unwrap();
    assert!(find_project_favicon(dir.path().to_str().unwrap()).is_none());
    // Relative path with no pane cwd returns None
    assert!(find_project_favicon("relative/project/root").is_none());
}

#[test]
fn project_favicon_checked_rejects_blank_root_using_js_blank() {
    assert!(matches!(
        find_project_favicon_checked("   \u{00a0}\u{feff} "),
        Err(StorePrimitivesError::InvalidArgument(_))
    ));
    let dir = tempdir().unwrap();
    assert_eq!(
        find_project_favicon_checked(dir.path().to_str().unwrap()).unwrap(),
        None
    );
}

// ============================================================================
// 6. session_resume boundary tests (>= 5, including 9-engine pruning)
// ============================================================================

#[test]
fn session_resume_enforces_retained_engine_allowlist_and_prunes_removed_engines() {
    assert_eq!(SUPPORTED_ENGINES.len(), 13);
    for engine in SUPPORTED_ENGINES {
        assert!(is_supported_engine(engine));
    }
    assert!(is_supported_engine("copilot"));
    assert!(is_supported_engine("devin"));
    assert!(is_supported_engine("muse"));
    assert!(is_supported_engine("gemini"));
    assert_eq!(
        stored_session_of_launch(
            "devin",
            &["--resume".to_string(), "devin_sess_12345".to_string()]
        )
        .as_deref(),
        Some("devin_sess_12345")
    );
    for pruned in ["gjc", "cmd", "omo", "hermes", "kiro", "letta"] {
        assert!(!is_supported_engine(pruned));
        assert!(STORED_SESSION_ARG.iter().all(|(e, _)| *e != pruned));
        let args = vec!["--resume".to_string(), "sess_12345678".to_string()];
        assert_eq!(stored_session_of_launch(pruned, &args), None);
    }
}

#[test]
fn session_resume_stored_session_of_launch_parses_flags_equals_short_r_and_double_dash() {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

    assert_eq!(
        stored_session_of_launch("claude", &s(&["-r", "abc12345"])).as_deref(),
        Some("abc12345")
    );
    assert_eq!(
        stored_session_of_launch("omp", &s(&["-r=omp_sess:1"])).as_deref(),
        Some("omp_sess:1")
    );
    assert_eq!(
        stored_session_of_launch("codex", &s(&["resume", "codex-99"])).as_deref(),
        Some("codex-99")
    );
    assert_eq!(
        stored_session_of_launch("agy", &s(&["--conversation=conv_1"])).as_deref(),
        Some("conv_1")
    );
    // Everything after `--` is ignored
    assert_eq!(
        stored_session_of_launch("claude", &s(&["--", "--resume", "abc12345"])),
        None
    );
    // `-r` is NOT accepted for opencode or grok
    assert_eq!(
        stored_session_of_launch("grok", &s(&["-r", "abc12345"])),
        None
    );
    // kimi and zcode have no stored session CLI flag
    assert_eq!(
        stored_session_of_launch("kimi", &s(&["--resume", "abc12345"])),
        None
    );
}

#[test]
fn session_resume_id_from_id_and_jsonl_path_across_posix_and_windows() {
    let uuid = "12345678-1234-5678-9abc-def012345678";
    let id_info = AgentSessionInfo {
        agent: "claude".to_string(),
        source: "cli".to_string(),
        kind: "id".to_string(),
        value: "session_abc123".to_string(),
    };
    assert_eq!(
        resume_session_id("claude", Some(&id_info)).as_deref(),
        Some("session_abc123")
    );
    // Agent mismatch returns None
    assert_eq!(resume_session_id("codex", Some(&id_info)), None);

    let path_info = AgentSessionInfo {
        agent: "codex".to_string(),
        source: "disk".to_string(),
        kind: "path".to_string(),
        value: format!(r"C:\Users\dev\.codex\rollout-{uuid}.jsonl"),
    };
    assert_eq!(
        resume_session_id("codex", Some(&path_info)).as_deref(),
        Some(uuid)
    );

    // Pruned engine returns None even with valid AgentSessionInfo
    let pruned_info = AgentSessionInfo {
        agent: "omo".to_string(),
        source: "cli".to_string(),
        kind: "id".to_string(),
        value: "session_abc123".to_string(),
    };
    assert_eq!(resume_session_id("omo", Some(&pruned_info)), None);
}

#[test]
fn session_resume_id_regex_boundaries() {
    assert!(!is_valid_session_id("short77")); // 7 chars (< 8)
    assert!(is_valid_session_id("eight888")); // 8 chars
    assert!(!is_valid_session_id("-starts-with-dash"));
    assert!(is_valid_stored_session_id("a"));
    assert!(is_valid_stored_session_id("a:b.c-d_e"));
    assert!(!is_valid_stored_session_id(".leading-dot"));
}

#[test]
fn session_resume_lock_raii_exclusion_matches_and_checked_errors() {
    let registry = ResumeLockRegistry::new();
    {
        let lock = registry.lock_checked("claude", "sess_12345678").unwrap();
        assert!(lock.matches("claude", "sess_12345678"));
        assert!(!lock.matches("claude", "other"));
        assert!(!lock.matches("codex", "sess_12345678"));
        assert!(matches!(
            registry.lock_checked("claude", "sess_12345678"),
            Err(StorePrimitivesError::ResumeLockHeld { .. })
        ));
    }
    // Automatically released on Drop
    let mut lock2 = registry.lock_checked("claude", "sess_12345678").unwrap();
    lock2.release();
    assert!(!lock2.matches("claude", "sess_12345678"));
    assert!(registry.lock("claude", "sess_12345678").is_some());

    // Retained devin engine succeeds; unsupported engine and blank session id fail with InvalidArgument
    let devin_lock = registry.lock_checked("devin", "sess_12345678").unwrap();
    assert!(devin_lock.matches("devin", "sess_12345678"));
    drop(devin_lock);
    assert!(matches!(
        registry.lock_checked("gjc", "sess_12345678"),
        Err(StorePrimitivesError::InvalidArgument(_))
    ));
    assert!(matches!(
        registry.lock_checked("kimi", "   \u{2000} "),
        Err(StorePrimitivesError::InvalidArgument(_))
    ));
}
