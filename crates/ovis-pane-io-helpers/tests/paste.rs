//! 1:1 port of `work/ovis/server/paste.test.ts` (all 16 tests) plus boundary tests
//! for `read_image_body`, `stored_name`, `paste_directory_for_all`, and JS whitespace.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use ovis_pane_io_helpers::paste::{
    ENVELOPE_ALLOWANCE, MAX_IMAGE_BODY_BYTES, MAX_IMAGE_BYTES, PasteEnv, PasteImageError,
    PastedImageOptions, SavePaneImageError, encoded_bytes, image_type, paste_directory,
    paste_directory_for_all, pasted_image_with_id, prepare_paste_directory, read_image_body,
    save_pane_image, stored_name,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn default_env() -> PasteEnv {
    PasteEnv {
        ovis_paste_dir: None,
        home_dir: PathBuf::from("/home/tester"),
        tmp_dir: PathBuf::from("/tmp/ovis-test-tmp"),
        current_dir: PathBuf::from("/work/current"),
    }
}

fn raster_png() -> Vec<u8> {
    STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
        .unwrap()
}

fn raster_jpg() -> Vec<u8> {
    let mut b = vec![255, 216, 255, 224, 0, 16];
    b.extend_from_slice(b"JFIF");
    b
}

fn raster_gif87() -> Vec<u8> {
    let mut b = b"GIF87a".to_vec();
    b.extend_from_slice(&[1, 0, 1, 0]);
    b
}

fn raster_gif89() -> Vec<u8> {
    let mut b = b"GIF89a".to_vec();
    b.extend_from_slice(&[1, 0, 1, 0]);
    b
}

fn raster_webp() -> Vec<u8> {
    let mut b = b"RIFF".to_vec();
    b.extend_from_slice(&[4, 0, 0, 0]);
    b.extend_from_slice(b"WEBP");
    b
}

fn fake_rasters() -> Vec<Vec<u8>> {
    vec![
        b"SECRET-UPLOAD-TEXT not an image".to_vec(),
        vec![137, 80, 78, 71, 13, 10, 26],
        vec![255, 216],
        b"GIF8".to_vec(),
        b"GIF88a".to_vec(),
        [&b"RIFF"[..], &[4, 0, 0, 0], &b"WEB"[..]].concat(),
        [&b"RIFF"[..], &[4, 0, 0, 0], &b"WAVE"[..]].concat(),
        // High-bit set variants of GIF87a, GIF89a, RIFF....WEBP
        vec![0xc7, 0xc9, 0xc6, 0x38, 0x37, 0xe1],
        vec![0xc7, 0xc9, 0xc6, 0x38, 0x39, 0xe1],
        vec![0xd2, 0xc9, 0xc6, 0xc6, 4, 0, 0, 0, 0xd7, 0xc5, 0xc2, 0xd0],
    ]
}

fn is_valid_paste_filename(name: &str, prefix: &str, ext: &str) -> bool {
    let Some(rest) = name.strip_prefix(&format!("{prefix}-")) else {
        return false;
    };
    let Some(mid) = rest.strip_suffix(&format!(".{ext}")) else {
        return false;
    };
    // YYYYMMDD-HHMMSS-xxxxxxxx => 8 + 1 + 6 + 1 + 8 = 24 chars
    let bytes = mid.as_bytes();
    bytes.len() == 24
        && bytes[0..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'-'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[15] == b'-'
        && bytes[16..24]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

// --- pasteDirectory (6 original tests) ---

// Original: "keeps attachments next to the pane, or in the temp dir without a cwd"
#[test]
fn paste_directory_keeps_attachments_next_to_pane_or_temp_dir() {
    let env = default_env();
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/work/repo/.ovis")
    );
    assert_eq!(
        paste_directory(None, &env),
        PathBuf::from("/tmp/ovis-test-tmp/ovis/.ovis")
    );
    assert_eq!(paste_directory_for_all(&env), None);
}

// Original: "uses OVIS_PASTE_DIR for every pane when set, as an absolute path"
#[test]
fn paste_directory_uses_ovis_paste_dir_as_absolute_path() {
    let mut env = default_env();
    env.ovis_paste_dir = Some("/var/tmp/pastes".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/var/tmp/pastes")
    );
    assert_eq!(
        paste_directory(None, &env),
        PathBuf::from("/var/tmp/pastes")
    );
    assert_eq!(
        paste_directory_for_all(&env),
        Some(PathBuf::from("/var/tmp/pastes"))
    );

    env.ovis_paste_dir = Some("pastes".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/work/current/pastes")
    );
}

// Original: "expands a leading ~ to the home directory"
#[test]
fn paste_directory_expands_leading_tilde_to_home() {
    let mut env = default_env();
    env.ovis_paste_dir = Some("~/pastes".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/home/tester/pastes")
    );
    env.ovis_paste_dir = Some("~".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/home/tester")
    );
    env.ovis_paste_dir = Some("~/".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/home/tester")
    );
}

// Original: "stays under the home directory with a doubled or a Windows separator after ~"
#[test]
fn paste_directory_stays_under_home_with_doubled_or_windows_sep() {
    let mut env = default_env();
    env.ovis_paste_dir = Some("~//pastes".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/home/tester/pastes")
    );
    env.ovis_paste_dir = Some("~\\pastes".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/home/tester/pastes")
    );
    env.ovis_paste_dir = Some("~pastes".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/work/current/~pastes")
    );
}

// Original: "ignores spaces around the value, and a value of only spaces"
#[test]
fn paste_directory_ignores_spaces_around_value_and_blank_only() {
    let mut env = default_env();
    env.ovis_paste_dir = Some("  /var/tmp/pastes  ".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/var/tmp/pastes")
    );
    env.ovis_paste_dir = Some("   ".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/work/repo/.ovis")
    );
    // JS whitespace rule: U+0085 NEL is NOT whitespace in JS, whereas U+FEFF/U+3000 are
    env.ovis_paste_dir = Some("\u{3000}\u{FEFF}".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/work/repo/.ovis")
    );
    env.ovis_paste_dir = Some("\u{0085}".to_string());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/work/current/\u{0085}")
    );
}

// Original: "treats an empty OVIS_PASTE_DIR as unset"
#[test]
fn paste_directory_treats_empty_override_as_unset() {
    let mut env = default_env();
    env.ovis_paste_dir = Some(String::new());
    assert_eq!(
        paste_directory(Some("/work/repo"), &env),
        PathBuf::from("/work/repo/.ovis")
    );
}

// --- savePaneImage (4 original tests) ---

// Original: "uses sniffed extension for every supported raster claim"
#[test]
fn save_pane_image_uses_sniffed_extension_for_every_supported_raster_claim() {
    let tmp = TempDirGuard::new("ovis-paste-raster");
    let env = default_env();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let rasters = [
        ("png", raster_png()),
        ("jpg", raster_jpg()),
        ("gif", raster_gif87()),
        ("webp", raster_webp()),
        ("gif", raster_gif89()),
    ];
    let claims = ["image/png", "image/jpeg", "image/gif", "image/webp"];

    for (ext, data) in &rasters {
        for claim in &claims {
            let opts = PastedImageOptions {
                content_type: (*claim).to_string(),
                data_base64: STANDARD.encode(data),
                name: Some("shot.png".to_string()),
            };
            let path = save_pane_image("w1:p1", &opts, &env, |_| Ok(Some(cwd.clone()))).unwrap();
            assert_eq!(path.parent().unwrap(), tmp.path().join(".ovis"));
            let fname = path.file_name().unwrap().to_str().unwrap();
            assert!(
                is_valid_paste_filename(fname, "paste", ext),
                "unexpected filename {fname} for ext {ext}"
            );
            assert_eq!(fs::read(&path).unwrap(), *data);
            #[cfg(unix)]
            {
                let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
        }
    }
}

// Original: "refuses a fake raster before pane lookup or filesystem writes"
#[test]
fn save_pane_image_refuses_fake_raster_before_pane_lookup_or_writes() {
    let tmp = TempDirGuard::new("ovis-paste-fake");
    let env = default_env();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let claims = ["image/png", "image/jpeg", "image/gif", "image/webp"];
    let mut lookup_calls = 0usize;

    for fake in fake_rasters() {
        for claim in &claims {
            let opts = PastedImageOptions {
                content_type: (*claim).to_string(),
                data_base64: STANDARD.encode(&fake),
                name: Some("shot.png".to_string()),
            };
            let err = save_pane_image("w1:p1", &opts, &env, |_| {
                lookup_calls += 1;
                Ok(Some(cwd.clone()))
            })
            .unwrap_err();
            match err {
                SavePaneImageError::Validation(pe) => {
                    assert_eq!(pe.code, "invalid_image");
                    assert_eq!(pe.status, 400);
                    assert_eq!(pe.message, "file does not contain a supported raster image");
                }
                other => panic!("expected validation error, got {other:?}"),
            }
        }
    }
    assert_eq!(lookup_calls, 0);
    assert!(!tmp.path().join(".ovis").exists());

    // Empty image
    let empty_err = save_pane_image(
        "w1:p1",
        &PastedImageOptions {
            content_type: "image/png".to_string(),
            data_base64: String::new(),
            name: None,
        },
        &env,
        |_| {
            lookup_calls += 1;
            Ok(Some(cwd.clone()))
        },
    )
    .unwrap_err();
    match empty_err {
        SavePaneImageError::Validation(pe) => assert_eq!(pe.code, "empty_image"),
        other => panic!("expected empty_image, got {other:?}"),
    }

    // Oversized base64
    let oversized = "A".repeat(MAX_IMAGE_BYTES.div_ceil(3) * 4 + 8);
    let big_err = save_pane_image(
        "w1:p1",
        &PastedImageOptions {
            content_type: "image/png".to_string(),
            data_base64: oversized,
            name: None,
        },
        &env,
        |_| {
            lookup_calls += 1;
            Ok(Some(cwd.clone()))
        },
    )
    .unwrap_err();
    match big_err {
        SavePaneImageError::Validation(pe) => {
            assert_eq!(pe.code, "image_too_large");
            assert_eq!(pe.status, 413);
        }
        other => panic!("expected image_too_large, got {other:?}"),
    }

    assert_eq!(lookup_calls, 0);
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
}

// Original: "does not echo upload bytes in errors"
#[test]
fn save_pane_image_does_not_echo_upload_bytes_in_errors() {
    let tmp = TempDirGuard::new("ovis-paste-no-echo");
    let env = default_env();
    let text = "SECRET-UPLOAD-TEXT ".repeat(64);
    let b64 = STANDARD.encode(text.as_bytes());
    let err = save_pane_image(
        "w1:p1",
        &PastedImageOptions {
            content_type: "image/jpeg".to_string(),
            data_base64: b64.clone(),
            name: Some("secret-name.jpg".to_string()),
        },
        &env,
        |_| Ok(Some(tmp.path().to_string_lossy().into_owned())),
    )
    .unwrap_err();
    let msg = err.to_string();
    for leaked in ["SECRET", "secret-name", &b64[..16]] {
        assert!(!msg.contains(leaked), "error leaked {leaked}: {msg}");
    }
    assert!(msg.len() < 80);
}

// Original: "preserves generic named uploads"
#[test]
fn save_pane_image_preserves_generic_named_uploads() {
    let tmp = TempDirGuard::new("ovis-paste-generic");
    let env = default_env();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let cases = [
        (
            "image/svg+xml",
            Some("../omo icon.SVG"),
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec(),
            "omo_icon",
            "svg",
        ),
        (
            "application/json",
            Some("report.json"),
            b"{\"month\":\"2026-09\"}".to_vec(),
            "report",
            "json",
        ),
        (
            "application/zip",
            Some("bundle.zip"),
            raster_png(),
            "bundle",
            "zip",
        ),
        ("", None, raster_gif87(), "file", "bin"),
        (
            "text/plain",
            Some("notes.txt"),
            b"SECRET-UPLOAD-TEXT not an image".to_vec(),
            "notes",
            "txt",
        ),
    ];

    let mut calls = 0usize;
    for (ct, name, data, expected_base, expected_ext) in cases {
        let opts = PastedImageOptions {
            content_type: ct.to_string(),
            data_base64: STANDARD.encode(&data),
            name: name.map(String::from),
        };
        let path = save_pane_image("w1:p1", &opts, &env, |_| {
            calls += 1;
            Ok(Some(cwd.clone()))
        })
        .unwrap();
        let fname = path.file_name().unwrap().to_str().unwrap();
        assert!(
            is_valid_paste_filename(fname, expected_base, expected_ext),
            "got {fname}, expected {expected_base}-*.{expected_ext}"
        );
        assert_eq!(fs::read(&path).unwrap(), data);
    }
    assert_eq!(calls, 5);
}

// --- preparePasteDirectory (6 original tests) ---

// Original: "creates a self-ignoring default paste directory"
#[test]
fn prepare_paste_directory_creates_self_ignoring_default_dir() {
    for override_val in [None, Some(""), Some("   ")] {
        let cwd = TempDirGuard::new("ovis-prep-default");
        let mut env = default_env();
        env.ovis_paste_dir = override_val.map(String::from);
        let cwd_str = cwd.path().to_string_lossy().into_owned();
        let directory = prepare_paste_directory(Some(&cwd_str), &env).unwrap();
        assert_eq!(directory, cwd.path().join(".ovis"));
        assert_eq!(
            fs::read_to_string(directory.join(".gitignore")).unwrap(),
            "*\n"
        );
        #[cfg(unix)]
        {
            let mode = fs::metadata(directory.join(".gitignore"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert_eq!(
            prepare_paste_directory(Some(&cwd_str), &env).unwrap(),
            directory
        );
        assert_eq!(
            fs::read_to_string(directory.join(".gitignore")).unwrap(),
            "*\n"
        );
    }
}

// Original: "ignores the temp-dir fallback of a pane without a cwd too"
#[test]
fn prepare_paste_directory_ignores_temp_dir_fallback() {
    let tmp = TempDirGuard::new("ovis-prep-tmp");
    let mut env = default_env();
    env.tmp_dir = tmp.path().to_path_buf();
    let directory = prepare_paste_directory(None, &env).unwrap();
    assert_eq!(directory, tmp.path().join("ovis").join(".ovis"));
    assert_eq!(
        fs::read_to_string(directory.join(".gitignore")).unwrap(),
        "*\n"
    );
}

// Original: "keeps an ignore file that is already there, a link included, byte for byte"
#[test]
fn prepare_paste_directory_keeps_existing_gitignore_and_symlinks() {
    let env = default_env();
    let custom = TempDirGuard::new("ovis-prep-existing");
    fs::create_dir_all(custom.path().join(".ovis")).unwrap();
    fs::write(
        custom.path().join(".ovis").join(".gitignore"),
        "# mine\n*.png\n!keep.txt",
    )
    .unwrap();
    prepare_paste_directory(Some(&custom.path().to_string_lossy()), &env).unwrap();
    assert_eq!(
        fs::read_to_string(custom.path().join(".ovis").join(".gitignore")).unwrap(),
        "# mine\n*.png\n!keep.txt"
    );

    #[cfg(unix)]
    {
        let outside = TempDirGuard::new("ovis-prep-outside");
        fs::write(outside.path().join("rules"), "shared\n").unwrap();
        for target in [outside.path().join("rules"), outside.path().join("missing")] {
            let cwd = TempDirGuard::new("ovis-prep-link");
            fs::create_dir_all(cwd.path().join(".ovis")).unwrap();
            symlink(&target, cwd.path().join(".ovis").join(".gitignore")).unwrap();
            prepare_paste_directory(Some(&cwd.path().to_string_lossy()), &env).unwrap();
            assert!(
                fs::symlink_metadata(cwd.path().join(".ovis").join(".gitignore"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                fs::read_link(cwd.path().join(".ovis").join(".gitignore")).unwrap(),
                target
            );
        }
        assert_eq!(
            fs::read_to_string(outside.path().join("rules")).unwrap(),
            "shared\n"
        );
        assert!(!outside.path().join("missing").exists());
    }
}

// Original: "writes no ignore file through a .ovis that is a link to another folder"
#[cfg(unix)]
#[test]
fn prepare_paste_directory_writes_no_ignore_through_symlink_ovis_dir() {
    let env = default_env();
    let outside = TempDirGuard::new("ovis-prep-link-dir-out");
    fs::write(outside.path().join("user-file"), "theirs\n").unwrap();
    let cwd = TempDirGuard::new("ovis-prep-link-dir-cwd");
    symlink(outside.path(), cwd.path().join(".ovis")).unwrap();
    let res = prepare_paste_directory(Some(&cwd.path().to_string_lossy()), &env).unwrap();
    assert_eq!(res, cwd.path().join(".ovis"));
    let entries: Vec<String> = fs::read_dir(outside.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["user-file".to_string()]);
}

// Original: "never creates an ignore in a trimmed nonempty override"
#[test]
fn prepare_paste_directory_never_creates_ignore_in_override() {
    let cwd = TempDirGuard::new("ovis-prep-ovr-cwd");
    let ovr_parent = TempDirGuard::new("ovis-prep-ovr-parent");
    let ovr = ovr_parent.path().join("pastes");
    let mut env = default_env();
    env.ovis_paste_dir = Some(format!("  {}  ", ovr.to_string_lossy()));
    let res = prepare_paste_directory(Some(&cwd.path().to_string_lossy()), &env).unwrap();
    assert_eq!(res, ovr);
    assert!(ovr.is_dir());
    assert!(!ovr.join(".gitignore").exists());

    // Even when override points to <cwd>/.ovis
    let same = cwd.path().join(".ovis");
    env.ovis_paste_dir = Some(same.to_string_lossy().into_owned());
    let res2 = prepare_paste_directory(Some(&cwd.path().to_string_lossy()), &env).unwrap();
    assert_eq!(res2, same);
    assert!(!same.join(".gitignore").exists());

    // Home-expanded override
    let home = TempDirGuard::new("ovis-prep-home");
    env.home_dir = home.path().to_path_buf();
    env.ovis_paste_dir = Some(" ~/pastes ".to_string());
    let res3 = prepare_paste_directory(Some(&cwd.path().to_string_lossy()), &env).unwrap();
    assert_eq!(res3, home.path().join("pastes"));
    assert!(home.path().join("pastes").is_dir());
    assert!(!home.path().join("pastes").join(".gitignore").exists());
}

// Original: "reports an ignore file it could not create"
#[cfg(unix)]
#[test]
fn prepare_paste_directory_reports_ignore_file_it_could_not_create() {
    let env = default_env();
    let cwd = TempDirGuard::new("ovis-prep-eacces");
    let ovis = cwd.path().join(".ovis");
    fs::create_dir_all(&ovis).unwrap();
    fs::set_permissions(&ovis, fs::Permissions::from_mode(0o500)).unwrap();
    let res = prepare_paste_directory(Some(&cwd.path().to_string_lossy()), &env);
    fs::set_permissions(&ovis, fs::Permissions::from_mode(0o700)).unwrap();
    let err = res.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(!ovis.join(".gitignore").exists());
}

// --- Additional boundary tests for mutation resilience ---

#[test]
fn read_image_body_and_stored_name_and_size_boundaries() {
    assert_eq!(encoded_bytes(0), 4);
    assert_eq!(encoded_bytes(1), 8);
    assert_eq!(encoded_bytes(3), 8);
    assert_eq!(encoded_bytes(4), 12);
    assert_eq!(
        MAX_IMAGE_BODY_BYTES,
        encoded_bytes(MAX_IMAGE_BYTES) + ENVELOPE_ALLOWANCE
    );

    // read_image_body within limit
    let limit = encoded_bytes(16) + ENVELOPE_ALLOWANCE;
    let body = read_image_body(Some(&limit.to_string()), &[b"hello ", b"world"], 16).unwrap();
    assert_eq!(body, "hello world");

    // content-length header exceeding limit by 1
    let err = read_image_body(Some(&(limit + 1).to_string()), &[b"hi"], 16).unwrap_err();
    assert_eq!(err, PasteImageError::too_large(16));

    // non-numeric or empty content-length falls through to stream check
    assert_eq!(
        read_image_body(Some("not-a-number"), &[b"ok"], 16).unwrap(),
        "ok"
    );
    assert_eq!(read_image_body(Some(""), &[b"ok"], 16).unwrap(), "ok");
    assert_eq!(
        read_image_body(Some("Infinity"), &[b"ok"], 16).unwrap(),
        "ok"
    );

    // Stream chunks exceeding limit
    let big_chunk = vec![b'x'; limit + 1];
    let err2 = read_image_body(None, &[&big_chunk], 16).unwrap_err();
    assert_eq!(err2.code, "image_too_large");
    assert_eq!(err2.status, 413);

    // stored_name edge cases
    assert_eq!(stored_name(None), ("file".to_string(), "bin".to_string()));
    assert_eq!(
        stored_name(Some("...___")),
        ("file".to_string(), "bin".to_string())
    );
    assert_eq!(
        stored_name(Some("archive.verylongextension")),
        ("archive".to_string(), "bin".to_string())
    );
    assert_eq!(
        stored_name(Some("a.1234567890")),
        ("a".to_string(), "1234567890".to_string())
    );
    assert_eq!(
        stored_name(Some("a.12345678901")),
        ("a".to_string(), "bin".to_string())
    );
    let long_name = format!("{}.txt", "a".repeat(100));
    let (base, ext) = stored_name(Some(&long_name));
    assert_eq!(ext, "txt");
    assert_eq!(base.len(), 76); // 80 - ".txt".len()

    // Decoded size boundary check (base64 fits pre-check, decoded exceeds max_bytes)
    let raw = vec![b'a'; 10];
    let err3 = pasted_image_with_id(
        &PastedImageOptions {
            content_type: "text/plain".to_string(),
            data_base64: STANDARD.encode(&raw),
            name: Some("a.txt".to_string()),
        },
        9,
        "20260101-000000",
        "12345678",
    )
    .unwrap_err();
    assert_eq!(err3.code, "image_too_large");

    // image_type boundary checks
    assert_eq!(image_type(&raster_png()), Some("image/png"));
    assert_eq!(image_type(&raster_jpg()), Some("image/jpeg"));
    assert_eq!(image_type(&raster_gif87()), Some("image/gif"));
    assert_eq!(image_type(&raster_gif89()), Some("image/gif"));
    assert_eq!(image_type(&raster_webp()), Some("image/webp"));
    assert_eq!(image_type(b"RIFF1234WEB"), None);
}
