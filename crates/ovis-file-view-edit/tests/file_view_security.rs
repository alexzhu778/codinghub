//! 1:1 port of Ovis `server/file-view.test.ts` —
//! `describe("page files read through the descriptor that was validated")` and `over HTTP` (31 tests).

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use regex::Regex;

use ovis_file_view_edit::file_view::{
    FileRequest, FileStatSnapshot, MediaOwnerKey, PageFileHooks, PageMedia, PageMediaStore,
    ResponseBody, current_uid, file_info, file_response_with_hooks, now_ms,
};

const BIG: usize = 9 * 1024 * 1024;
const SOURCE: &str = "http://127.0.0.1:1/api/fs/page-media/";

struct Layout {
    root: PathBuf,
    site: PathBuf,
    sub: PathBuf,
    outside: PathBuf,
    page: String,
}

impl Drop for Layout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn png(text: &str) -> Vec<u8> {
    let mut out = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    out.extend_from_slice(text.as_bytes());
    out
}

fn marked(path: &Path, mark: &str, bytes: usize) {
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .unwrap();
    f.write_all(mark.as_bytes()).unwrap();
    f.set_len(bytes as u64).unwrap();
}

fn layout() -> Layout {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let raw_root = std::env::temp_dir().join(format!("herdr-page-fd-{pid}-{n}"));
    let _ = fs::remove_dir_all(&raw_root);
    fs::create_dir_all(&raw_root).unwrap();
    let root = fs::canonicalize(&raw_root).unwrap();
    let site = root.join("site");
    let sub = site.join("sub");
    let outside = root.join("outside");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&outside).unwrap();
    for folder in [&site, &sub, &outside] {
        fs::set_permissions(folder, Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(sub.join("f.png"), png("INSIDE")).unwrap();
    fs::write(outside.join("f.png"), png("OUTSIDE-SECRET")).unwrap();
    marked(&sub.join("clip.mp4"), "INSIDE", BIG);
    marked(&outside.join("clip.mp4"), "OUTSIDE-SECRET", BIG);
    let page_path = site.join("page.html");
    fs::write(
        &page_path,
        r#"<img id="pic" src="sub/f.png"><video id="clip" src="sub/clip.mp4"></video>"#,
    )
    .unwrap();
    Layout {
        root,
        site,
        sub,
        outside,
        page: page_path.to_string_lossy().into_owned(),
    }
}

fn owner(device: Option<&str>) -> PageMedia {
    PageMedia {
        source: SOURCE.to_owned(),
        client: None,
        device: device.map(str::to_owned),
    }
}

fn tokens_of(html: &str) -> Vec<String> {
    let re = Regex::new(r"page-media/([A-Za-z0-9_-]{32})").unwrap();
    re.captures_iter(html).map(|c| c[1].to_owned()).collect()
}

#[derive(Debug, PartialEq, Eq)]
struct Drawn {
    picture: bool,
    tokens: Vec<String>,
    outside_bytes: bool,
}

fn drawn(html: &str) -> Drawn {
    let secret_b64 = BASE64_STANDARD.encode(png("OUTSIDE-SECRET"));
    Drawn {
        picture: html.contains(r#"id="pic" src="data:image/png;base64,"#),
        tokens: tokens_of(html),
        outside_bytes: html.contains(&secret_b64),
    }
}

fn render_with(
    page: &str,
    media: Option<&PageMedia>,
    store: &PageMediaStore,
    hooks: &PageFileHooks,
) -> String {
    file_response_with_hooks(
        &file_info(page).unwrap(),
        false,
        true,
        media,
        None,
        None,
        None,
        false,
        store,
        hooks,
    )
    .body
    .into_text()
    .unwrap()
}

#[derive(Default)]
struct ThreeSwapCounters {
    schedules: AtomicUsize,
    samples_agreed: AtomicUsize,
    authorized: AtomicUsize,
}

fn make_three_swap(
    sub: &Path,
    outside: &Path,
    platform: Option<&str>,
) -> (PageFileHooks, Arc<ThreeSwapCounters>) {
    let parked = PathBuf::from(format!("{}.real", sub.to_string_lossy()));
    let counters = Arc::new(ThreeSwapCounters::default());
    let sub_str = sub.to_string_lossy().into_owned();
    let to_outside = {
        let sub = sub.to_path_buf();
        let parked = parked.clone();
        let outside = outside.to_path_buf();
        Arc::new(move || {
            if !fs::symlink_metadata(&sub).unwrap().file_type().is_symlink() {
                fs::rename(&sub, &parked).unwrap();
                symlink(&outside, &sub).unwrap();
            }
        })
    };
    let to_inside = {
        let sub = sub.to_path_buf();
        let parked = parked.clone();
        Arc::new(move || {
            if let Ok(meta) = fs::symlink_metadata(&sub)
                && meta.file_type().is_symlink()
            {
                fs::remove_file(&sub).unwrap();
                fs::rename(&parked, &sub).unwrap();
            }
        })
    };

    let c_before = Arc::clone(&counters);
    let c_auth = Arc::clone(&counters);
    let to_out_resolve = Arc::clone(&to_outside);
    let to_in_open = Arc::clone(&to_inside);
    let to_out_ident = Arc::clone(&to_outside);
    let to_in_close = Arc::clone(&to_inside);

    let hooks = PageFileHooks {
        platform: platform.map(str::to_owned),
        after_resolve: Some(Arc::new(move |_| to_out_resolve())),
        after_open: Some(Arc::new(move |_| to_in_open())),
        before_identity: Some(Arc::new(move |file| {
            to_out_ident();
            c_before.schedules.fetch_add(1, Ordering::SeqCst);
            if file.starts_with(&format!("{sub_str}/")) && fs::metadata(file).is_ok() {
                c_before.samples_agreed.fetch_add(1, Ordering::SeqCst);
            }
        })),
        after_authorize: Some(Arc::new(move |_| {
            c_auth.authorized.fetch_add(1, Ordering::SeqCst);
        })),
        closed: Some(Arc::new(move |_| to_in_close())),
        ..PageFileHooks::default()
    };
    (hooks, counters)
}

// 1. Original: "rejects three-swap outside embed using Linux descriptor path"
#[test]
fn rejects_three_swap_outside_embed_using_linux_descriptor_path() {
    let l = layout();
    let store = PageMediaStore::new();
    let (hooks, seen) = make_three_swap(&l.sub, &l.outside, None);
    let html = render_with(&l.page, None, &store, &hooks);
    assert!(seen.schedules.load(Ordering::SeqCst) > 0);
    assert_eq!(
        seen.samples_agreed.load(Ordering::SeqCst),
        seen.schedules.load(Ordering::SeqCst)
    );
    assert_eq!(seen.authorized.load(Ordering::SeqCst), 0);
    assert_eq!(
        drawn(&html),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );
    assert!(html.contains(r#"<img id="pic" src="sub/f.png">"#));
}

// 2. Original: "does not mint a grant under three-swap path replacement"
#[test]
fn does_not_mint_a_grant_under_three_swap_path_replacement() {
    let l = layout();
    let store = PageMediaStore::new();
    let (hooks, seen) = make_three_swap(&l.sub, &l.outside, None);
    let html = render_with(&l.page, Some(&owner(None)), &store, &hooks);
    assert_eq!(
        seen.samples_agreed.load(Ordering::SeqCst),
        seen.schedules.load(Ordering::SeqCst)
    );
    assert_eq!(seen.schedules.load(Ordering::SeqCst), 3);
    assert_eq!(seen.authorized.load(Ordering::SeqCst), 0);
    assert_eq!(
        drawn(&html),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );
    assert!(html.contains(r#"<video id="clip" src="sub/clip.mp4">"#));
}

// 3. Original: "rejects three-swap media reopen"
#[test]
fn rejects_three_swap_media_reopen() {
    let l = layout();
    let store = PageMediaStore::new();
    let plain = PageFileHooks::default();
    let token = drawn(&render_with(&l.page, Some(&owner(None)), &store, &plain)).tokens[0].clone();
    let (swap_hooks, seen) = make_three_swap(&l.sub, &l.outside, None);
    assert!(
        store
            .response(&token, None, None, now_ms(), &swap_hooks)
            .is_none()
    );
    assert_eq!(seen.schedules.load(Ordering::SeqCst), 1);
    assert_eq!(seen.samples_agreed.load(Ordering::SeqCst), 1);
    assert_eq!(seen.authorized.load(Ordering::SeqCst), 0);

    let req = FileRequest::get().with_range("bytes=0-5");
    let served = store
        .response(&token, None, Some(&req), now_ms(), &plain)
        .unwrap();
    assert_eq!(served.body.into_text().unwrap(), "INSIDE");
}

// 4. Original: "reports the Windows single-user residual under three-swap"
#[test]
fn reports_windows_single_user_residual_under_three_swap() {
    let l = layout();
    let store = PageMediaStore::new();
    let (hooks, seen) = make_three_swap(&l.sub, &l.outside, Some("win32"));
    let html = render_with(&l.page, None, &store, &hooks);
    assert_eq!(
        seen.samples_agreed.load(Ordering::SeqCst),
        seen.schedules.load(Ordering::SeqCst)
    );
    assert_eq!(
        seen.authorized.load(Ordering::SeqCst),
        seen.schedules.load(Ordering::SeqCst)
    );
    assert!(drawn(&html).outside_bytes);
}

// 5. Original: "fails closed on unreadable or deleted descriptor path"
#[test]
fn fails_closed_on_unreadable_or_deleted_descriptor_path() {
    let l = layout();
    let store = PageMediaStore::new();
    let looks = Arc::new(AtomicUsize::new(0));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let looks_c = Arc::clone(&looks);
    let asked_c = Arc::clone(&asked);
    let page_c = l.page.clone();
    let hooks = PageFileHooks {
        platform: Some("linux".to_owned()),
        readlink: Some(Arc::new(move |p| {
            let n = looks_c.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                return Ok(page_c.clone());
            }
            asked_c.lock().unwrap().push(p.to_owned());
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no procfs",
            ))
        })),
        ..PageFileHooks::default()
    };
    let html = render_with(&l.page, Some(&owner(None)), &store, &hooks);
    assert!(html.contains(r#"<img id="pic" src="sub/f.png">"#));
    assert_eq!(
        drawn(&html),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );
    let asked_list = asked.lock().unwrap();
    assert!(!asked_list.is_empty());
    let fd_re = Regex::new(r"^/proc/self/fd/\d+$").unwrap();
    assert!(asked_list.iter().all(|p| fd_re.is_match(p)));
    drop(asked_list);

    // Deleted descriptor path
    let deleted_path = Arc::new(Mutex::new(String::new()));
    let authorized = Arc::new(AtomicUsize::new(0));
    let looks2 = Arc::new(AtomicUsize::new(0));
    let dp_set = Arc::clone(&deleted_path);
    let dp_get = Arc::clone(&deleted_path);
    let auth_c = Arc::clone(&authorized);
    let page_c2 = l.page.clone();
    let hooks2 = PageFileHooks {
        platform: Some("linux".to_owned()),
        before_identity: Some(Arc::new(move |file| {
            *dp_set.lock().unwrap() = format!("{file} (deleted)");
        })),
        after_authorize: Some(Arc::new(move |_| {
            auth_c.fetch_add(1, Ordering::SeqCst);
        })),
        readlink: Some(Arc::new(move |_| {
            let n = looks2.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                Ok(page_c2.clone())
            } else {
                Ok(dp_get.lock().unwrap().clone())
            }
        })),
        ..PageFileHooks::default()
    };
    let html2 = render_with(&l.page, Some(&owner(None)), &store, &hooks2);
    assert_eq!(
        drawn(&html2),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );
    assert_eq!(authorized.load(Ordering::SeqCst), 0);
    assert!(
        drawn(&render_with(
            &l.page,
            Some(&owner(None)),
            &store,
            &PageFileHooks::default()
        ))
        .picture
    );
}

// 6. Original: "rejects macOS group-writable chain directory"
#[test]
fn rejects_macos_group_writable_chain_directory() {
    let l = layout();
    let store = PageMediaStore::new();
    let hooks = PageFileHooks {
        platform: Some("darwin".to_owned()),
        ..PageFileHooks::default()
    };
    assert!(drawn(&render_with(&l.page, Some(&owner(None)), &store, &hooks)).picture);
    for mode in [0o775, 0o757, 0o777] {
        fs::set_permissions(&l.sub, Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            drawn(&render_with(&l.page, Some(&owner(None)), &store, &hooks)),
            Drawn {
                picture: false,
                tokens: vec![],
                outside_bytes: false
            }
        );
        fs::set_permissions(&l.sub, Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&l.site, Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            drawn(&render_with(&l.page, Some(&owner(None)), &store, &hooks)),
            Drawn {
                picture: false,
                tokens: vec![],
                outside_bytes: false
            }
        );
        fs::set_permissions(&l.site, Permissions::from_mode(0o755)).unwrap();
    }
    fs::set_permissions(&l.sub, Permissions::from_mode(0o775)).unwrap();
    let (swap_hooks, seen) = make_three_swap(&l.sub, &l.outside, Some("darwin"));
    assert_eq!(
        drawn(&render_with(
            &l.page,
            Some(&owner(None)),
            &store,
            &swap_hooks
        )),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );
    assert_eq!(seen.authorized.load(Ordering::SeqCst), 0);
}

// 7. Original: "rejects macOS nonowner directory"
#[test]
fn rejects_macos_nonowner_directory() {
    let l = layout();
    let store = PageMediaStore::new();
    fs::set_permissions(&l.site, Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&l.sub, Permissions::from_mode(0o700)).unwrap();
    let hooks = PageFileHooks {
        platform: Some("darwin".to_owned()),
        ..PageFileHooks::default()
    };
    assert!(drawn(&render_with(&l.page, Some(&owner(None)), &store, &hooks)).picture);
    assert_eq!(
        drawn(&render_with(&l.page, Some(&owner(None)), &store, &hooks))
            .tokens
            .len(),
        1
    );

    let uid = current_uid().unwrap();
    let hooks_wrong_uid = PageFileHooks {
        platform: Some("darwin".to_owned()),
        uid: Some(Some(uid + 1)),
        ..PageFileHooks::default()
    };
    assert_eq!(
        drawn(&render_with(
            &l.page,
            Some(&owner(None)),
            &store,
            &hooks_wrong_uid
        )),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );

    let hooks_no_uid = PageFileHooks {
        platform: Some("darwin".to_owned()),
        uid: Some(None),
        ..PageFileHooks::default()
    };
    assert_eq!(
        drawn(&render_with(
            &l.page,
            Some(&owner(None)),
            &store,
            &hooks_no_uid
        )),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );
}

// 8. Original: "follows symlinks into permitted folders under the macOS folder rule"
#[test]
fn follows_symlinks_into_permitted_folders_under_macos_folder_rule() {
    let l = layout();
    let store = PageMediaStore::new();
    let share = l.root.join("share");
    fs::create_dir_all(&share).unwrap();
    fs::set_permissions(&share, Permissions::from_mode(0o755)).unwrap();
    marked(&share.join("take.mp4"), "SHARED", BIG);
    symlink(&l.sub, l.site.join("alias")).unwrap();
    symlink(share.join("take.mp4"), l.site.join("take.mp4")).unwrap();
    fs::write(
        &l.page,
        r#"<img id="pic" src="alias/f.png"><video id="clip" src="take.mp4"></video>"#,
    )
    .unwrap();

    let hooks = PageFileHooks {
        platform: Some("darwin".to_owned()),
        ..PageFileHooks::default()
    };
    assert_eq!(
        drawn(&render_with(&l.page, Some(&owner(None)), &store, &hooks)),
        Drawn {
            picture: true,
            tokens: vec![],
            outside_bytes: false
        }
    );

    let hooks_share = PageFileHooks {
        platform: Some("darwin".to_owned()),
        media_roots_env: Some(share.to_string_lossy().into_owned()),
        ..PageFileHooks::default()
    };
    let token = drawn(&render_with(
        &l.page,
        Some(&owner(None)),
        &store,
        &hooks_share,
    ))
    .tokens[0]
        .clone();
    let req = FileRequest::get().with_range("bytes=0-5");
    let served = store
        .response(&token, None, Some(&req), now_ms(), &hooks_share)
        .unwrap();
    assert_eq!(served.body.into_text().unwrap(), "SHARED");

    fs::set_permissions(&share, Permissions::from_mode(0o775)).unwrap();
    assert!(
        store
            .response(&token, None, None, now_ms(), &hooks_share)
            .is_none()
    );
}

// 9. Original: "retains Windows post-open identity rejection"
#[test]
fn retains_windows_post_open_identity_rejection() {
    let l = layout();
    let store = PageMediaStore::new();
    let hooks = PageFileHooks {
        platform: Some("win32".to_owned()),
        ..PageFileHooks::default()
    };
    assert!(drawn(&render_with(&l.page, Some(&owner(None)), &store, &hooks)).picture);

    let sub = l.sub.clone();
    let hooks_replace = PageFileHooks {
        platform: Some("win32".to_owned()),
        after_open: Some(Arc::new(move |file| {
            if !file.ends_with("f.png") {
                return;
            }
            fs::rename(file, sub.join("old.png")).unwrap();
            fs::write(file, png("REPLACED")).unwrap();
        })),
        ..PageFileHooks::default()
    };
    assert!(
        !drawn(&render_with(
            &l.page,
            Some(&owner(None)),
            &store,
            &hooks_replace
        ))
        .picture
    );
}

// 10. Original: "answers 404 for a page gone or written over since it was found"
#[test]
fn answers_404_for_page_gone_since_found() {
    let l = layout();
    let found = file_info(&l.page).unwrap();
    fs::remove_file(&l.page).unwrap();
    let store = PageMediaStore::new();
    let gone = file_response_with_hooks(
        &found,
        false,
        true,
        None,
        None,
        None,
        None,
        false,
        &store,
        &PageFileHooks::default(),
    );
    assert_eq!(gone.status, 404);
    let json: serde_json::Value = serde_json::from_str(&gone.body.into_text().unwrap()).unwrap();
    assert_eq!(json["error"]["code"], "not_found");
    assert_eq!(json["error"]["message"], "no readable file at that path");
}

// 11. Original: "refuses a descriptor whose inode is 0"
#[test]
fn refuses_descriptor_whose_inode_is_zero() {
    let l = layout();
    let store = PageMediaStore::new();
    let looks = Arc::new(AtomicUsize::new(0));
    let hooks = PageFileHooks {
        fstat: Some(Arc::new(move |f| {
            let n = looks.fetch_add(1, Ordering::SeqCst) + 1;
            let meta = f.metadata()?;
            let mtime_sec = meta.mtime();
            let mtime_nsec = meta.mtime_nsec();
            Ok(FileStatSnapshot {
                is_file: meta.is_file(),
                dev: meta.dev(),
                // First fstat is for the HTML page itself; subsequent fstats are for embedded assets
                ino: if n <= 2 { meta.ino() } else { 0 },
                size: meta.size(),
                mtime_ns: i128::from(mtime_sec) * 1_000_000_000 + i128::from(mtime_nsec),
                mtime_ms: mtime_sec * 1000 + mtime_nsec / 1_000_000,
            })
        })),
        ..PageFileHooks::default()
    };
    assert_eq!(
        drawn(&render_with(&l.page, Some(&owner(None)), &store, &hooks)),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );
}

// 12. Original: "refuses a failing fstat or stat"
#[test]
fn refuses_failing_fstat_or_stat() {
    let l = layout();
    let store = PageMediaStore::new();
    let looks = Arc::new(AtomicUsize::new(0));
    let looks_c = Arc::clone(&looks);
    let hooks = PageFileHooks {
        fstat: Some(Arc::new(move |f| {
            let n = looks_c.fetch_add(1, Ordering::SeqCst) + 1;
            if n <= 2 {
                let meta = f.metadata()?;
                let mtime_sec = meta.mtime();
                let mtime_nsec = meta.mtime_nsec();
                return Ok(FileStatSnapshot {
                    is_file: meta.is_file(),
                    dev: meta.dev(),
                    ino: meta.ino(),
                    size: meta.size(),
                    mtime_ns: i128::from(mtime_sec) * 1_000_000_000 + i128::from(mtime_nsec),
                    mtime_ms: mtime_sec * 1000 + mtime_nsec / 1_000_000,
                });
            }
            Err(std::io::Error::other("EIO"))
        })),
        ..PageFileHooks::default()
    };
    let html = render_with(&l.page, Some(&owner(None)), &store, &hooks);
    assert!(looks.load(Ordering::SeqCst) > 2);
    assert!(html.contains(r#"<img id="pic" src="sub/f.png">"#));
    assert_eq!(
        drawn(&html),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );

    let hooks_rm = PageFileHooks {
        before_identity: Some(Arc::new(|file| {
            let _ = fs::remove_file(file);
        })),
        ..PageFileHooks::default()
    };
    let html2 = render_with(&l.page, Some(&owner(None)), &store, &hooks_rm);
    assert_eq!(
        drawn(&html2),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );
}

// 13. Original: "sends an empty file whole, whatever range is asked"
#[test]
fn sends_empty_file_whole_whatever_range_is_asked() {
    let l = layout();
    let store = PageMediaStore::new();
    let share = l.root.join("share");
    fs::create_dir_all(&share).unwrap();
    fs::set_permissions(&share, Permissions::from_mode(0o755)).unwrap();
    fs::write(share.join("take.mp4"), b"").unwrap();
    symlink(share.join("take.mp4"), l.site.join("take.mp4")).unwrap();
    fs::write(&l.page, r#"<video id="clip" src="take.mp4"></video>"#).unwrap();

    let hooks = PageFileHooks {
        media_roots_env: Some(share.to_string_lossy().into_owned()),
        ..PageFileHooks::default()
    };
    let token = drawn(&render_with(&l.page, Some(&owner(None)), &store, &hooks)).tokens[0].clone();
    for range in ["bytes=-1", "bytes=0-"] {
        let req = FileRequest::get().with_range(range);
        let resp = store
            .response(&token, None, Some(&req), now_ms(), &hooks)
            .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("content-length"), Some("0"));
        assert!(resp.body.into_bytes().unwrap().is_empty());
    }
}

// 14. Original: "refuses a leaf swapped for a link before the open, or after it"
#[test]
fn refuses_leaf_swapped_for_link_before_or_after_open() {
    let l = layout();
    let store = PageMediaStore::new();
    let out_png = l.outside.join("f.png");
    let hooks1 = PageFileHooks {
        after_resolve: Some(Arc::new(move |file| {
            let _ = fs::remove_file(file);
            let _ = symlink(&out_png, file);
        })),
        ..PageFileHooks::default()
    };
    assert!(!drawn(&render_with(&l.page, None, &store, &hooks1)).picture);

    fs::remove_file(l.sub.join("f.png")).unwrap();
    fs::write(l.sub.join("f.png"), png("INSIDE")).unwrap();
    let out_png2 = l.outside.join("f.png");
    let hooks2 = PageFileHooks {
        after_open: Some(Arc::new(move |file| {
            if fs::symlink_metadata(file).is_ok_and(|m| m.is_file()) {
                let _ = fs::remove_file(file);
                let _ = symlink(&out_png2, file);
            }
        })),
        ..PageFileHooks::default()
    };
    assert_eq!(
        drawn(&render_with(&l.page, None, &store, &hooks2)),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );
}

// 15. Original: "refuses a FIFO put in place of the file"
#[test]
fn refuses_fifo_put_in_place_of_file() {
    let l = layout();
    let store = PageMediaStore::new();
    let hooks = PageFileHooks {
        after_resolve: Some(Arc::new(|file| {
            if !file.ends_with("f.png") {
                return;
            }
            fs::remove_file(file).unwrap();
            let st = Command::new("mkfifo").arg(file).status().unwrap();
            assert!(st.success());
        })),
        ..PageFileHooks::default()
    };
    assert!(!drawn(&render_with(&l.page, None, &store, &hooks)).picture);
}

// 16. Original: "keeps the page's folder as it was before the page was opened"
#[test]
fn keeps_pages_folder_as_it_was_before_page_was_opened() {
    let l = layout();
    let store = PageMediaStore::new();
    let hidden = l.root.join(".private");
    fs::create_dir_all(hidden.join("sub")).unwrap();
    fs::write(hidden.join("sub/f.png"), png("OUTSIDE-SECRET")).unwrap();
    marked(&hidden.join("sub/clip.mp4"), "OUTSIDE-SECRET", BIG);

    let swapped = Arc::new(AtomicUsize::new(0));
    let sw_c = Arc::clone(&swapped);
    let site = l.site.clone();
    let parked = l.root.join("parked");
    let hidden_c = hidden.clone();
    let hooks = PageFileHooks {
        fstat: Some(Arc::new(move |f| {
            if sw_c.fetch_add(1, Ordering::SeqCst) == 0 {
                fs::rename(&site, &parked).unwrap();
                symlink(&hidden_c, &site).unwrap();
            }
            let meta = f.metadata()?;
            let mtime_sec = meta.mtime();
            let mtime_nsec = meta.mtime_nsec();
            Ok(FileStatSnapshot {
                is_file: meta.is_file(),
                dev: meta.dev(),
                ino: meta.ino(),
                size: meta.size(),
                mtime_ns: i128::from(mtime_sec) * 1_000_000_000 + i128::from(mtime_nsec),
                mtime_ms: mtime_sec * 1000 + mtime_nsec / 1_000_000,
            })
        })),
        ..PageFileHooks::default()
    };
    let html = render_with(&l.page, Some(&owner(None)), &store, &hooks);
    assert!(swapped.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        drawn(&html),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );
}

// 17. Original: "refuses a page whose folder becomes a link to another folder once it is resolved"
#[test]
fn refuses_page_whose_folder_becomes_link_once_resolved() {
    for plat in [None, Some("darwin")] {
        let l = layout();
        fs::write(l.outside.join("page.html"), "<p>OUTSIDE-PAGE-SECRET</p>").unwrap();
        let found = file_info(&l.page).unwrap();
        let site = l.site.clone();
        let parked = l.root.join("parked");
        let outside = l.outside.clone();
        let hooks = PageFileHooks {
            platform: plat.map(str::to_owned),
            page_folder: Some(Arc::new(move |_| {
                fs::rename(&site, &parked).unwrap();
                symlink(&outside, &site).unwrap();
            })),
            ..PageFileHooks::default()
        };
        let store = PageMediaStore::new();
        let resp = file_response_with_hooks(
            &found,
            false,
            true,
            Some(&owner(None)),
            None,
            None,
            None,
            false,
            &store,
            &hooks,
        );
        assert_eq!(resp.status, 404);
        assert!(
            !resp
                .body
                .into_text()
                .unwrap()
                .contains("OUTSIDE-PAGE-SECRET")
        );
    }
}

// 18. Original: "draws a page that is itself a link, taking its files from the folder it leads to"
#[test]
fn draws_page_that_is_itself_a_link_taking_files_from_target_folder() {
    let l = layout();
    fs::create_dir_all(l.root.join("pages/sub")).unwrap();
    fs::write(
        l.root.join("pages/real.html"),
        r#"<img id="pic" src="sub/f.png">"#,
    )
    .unwrap();
    fs::write(l.root.join("pages/sub/f.png"), png("BESIDE-THE-TARGET")).unwrap();
    let linked = l.site.join("linked.html");
    symlink(l.root.join("pages/real.html"), &linked).unwrap();
    let store = PageMediaStore::new();
    let resp = file_response_with_hooks(
        &file_info(linked.to_str().unwrap()).unwrap(),
        false,
        true,
        None,
        None,
        None,
        None,
        false,
        &store,
        &PageFileHooks::default(),
    );
    assert_eq!(resp.status, 200);
    assert!(resp.body.into_text().unwrap().contains(&format!(
        r#"src="data:image/png;base64,{}""#,
        BASE64_STANDARD.encode(png("BESIDE-THE-TARGET"))
    )));
}

// 19. Original: "refuses a page opened through a folder that was a link only while it was opened"
#[test]
fn refuses_page_opened_through_folder_that_was_link_only_while_opened() {
    for plat in [None, Some("darwin")] {
        let l = layout();
        fs::write(l.outside.join("page.html"), "<p>OUTSIDE-PAGE-SECRET</p>").unwrap();
        let found = file_info(&l.page).unwrap();
        let site1 = l.site.clone();
        let parked1 = l.root.join("parked");
        let outside1 = l.outside.clone();
        let site2 = l.site.clone();
        let parked2 = l.root.join("parked");
        let hooks = PageFileHooks {
            platform: plat.map(str::to_owned),
            page_folder: Some(Arc::new(move |_| {
                fs::rename(&site1, &parked1).unwrap();
                symlink(&outside1, &site1).unwrap();
            })),
            page_opened: Some(Arc::new(move |_| {
                fs::remove_file(&site2).unwrap();
                fs::rename(&parked2, &site2).unwrap();
            })),
            ..PageFileHooks::default()
        };
        let store = PageMediaStore::new();
        let resp = file_response_with_hooks(
            &found,
            false,
            true,
            Some(&owner(None)),
            None,
            None,
            None,
            false,
            &store,
            &hooks,
        );
        assert_eq!(resp.status, 404);
        assert!(
            !resp
                .body
                .into_text()
                .unwrap()
                .contains("OUTSIDE-PAGE-SECRET")
        );
    }
}

// 20. Original: "refuses a page whose folder was a link only while its path was looked up"
#[test]
fn refuses_page_whose_folder_was_link_only_while_path_looked_up() {
    let l = layout();
    let hidden = l.root.join(".private");
    fs::create_dir_all(hidden.join("sub")).unwrap();
    fs::write(hidden.join("sub/f.png"), png("OUTSIDE-SECRET")).unwrap();
    marked(&hidden.join("sub/clip.mp4"), "OUTSIDE-SECRET", BIG);
    fs::write(hidden.join("page.html"), "<p>another page</p>").unwrap();
    let found = file_info(&l.page).unwrap();
    let parked = l.root.join("parked");
    fs::rename(&l.site, &parked).unwrap();
    symlink(&hidden, &l.site).unwrap();

    let resolved_to = Arc::new(Mutex::new(String::new()));
    let res_c = Arc::clone(&resolved_to);
    let site_c = l.site.clone();
    let parked_c = parked.clone();
    let hooks = PageFileHooks {
        page_folder: Some(Arc::new(move |folder| {
            *res_c.lock().unwrap() = folder.to_owned();
            fs::remove_file(&site_c).unwrap();
            fs::rename(&parked_c, &site_c).unwrap();
        })),
        ..PageFileHooks::default()
    };
    let store = PageMediaStore::new();
    let resp = file_response_with_hooks(
        &found,
        false,
        true,
        Some(&owner(None)),
        None,
        None,
        None,
        false,
        &store,
        &hooks,
    );
    assert_eq!(*resolved_to.lock().unwrap(), hidden.to_string_lossy());
    assert_eq!(resp.status, 404);
    let text = resp.body.into_text().unwrap();
    assert!(!text.contains("another page"));
    assert!(!text.contains(r#"id="clip""#));
    assert_eq!(
        drawn(&text),
        Drawn {
            picture: false,
            tokens: vec![],
            outside_bytes: false
        }
    );
}

// 21. Original: "reads a page's file and plays its video from the authorized descriptor after its path is swapped"
#[test]
fn reads_pages_file_and_plays_video_from_authorized_descriptor_after_swap() {
    let l = layout();
    let store = PageMediaStore::new();
    let swapped = Arc::new(AtomicUsize::new(0));
    let sw_c = Arc::clone(&swapped);
    let sub_c = l.sub.clone();
    let parked = l.root.join("parked");
    let out_c = l.outside.clone();
    let hooks = PageFileHooks {
        after_authorize: Some(Arc::new(move |requested| {
            if !requested.ends_with("f.png") || sw_c.fetch_add(1, Ordering::SeqCst) > 0 {
                return;
            }
            fs::rename(&sub_c, &parked).unwrap();
            symlink(&out_c, &sub_c).unwrap();
        })),
        ..PageFileHooks::default()
    };
    let html = render_with(&l.page, None, &store, &hooks);
    assert_eq!(swapped.load(Ordering::SeqCst), 1);
    assert!(html.contains(&format!(
        r#"id="pic" src="data:image/png;base64,{}""#,
        BASE64_STANDARD.encode(png("INSIDE"))
    )));
    assert!(!drawn(&html).outside_bytes);

    fs::remove_file(&l.sub).unwrap();
    fs::rename(l.root.join("parked"), &l.sub).unwrap();
    let plain = PageFileHooks::default();
    let token = drawn(&render_with(&l.page, Some(&owner(None)), &store, &plain)).tokens[0].clone();
    let resp = store
        .response(&token, None, None, now_ms(), &plain)
        .unwrap();
    fs::rename(&l.sub, l.root.join("parked")).unwrap();
    symlink(&l.outside, &l.sub).unwrap();
    let body = resp.body.into_bytes().unwrap();
    assert_eq!(body.len(), BIG);
    assert_eq!(&body[..6], b"INSIDE");
    assert!(
        store
            .response(&token, None, None, now_ms(), &plain)
            .is_none()
    );
}

// 22. Original: "refuses a file written over after its authorization, before minting an address or answering HEAD"
#[test]
fn refuses_file_written_over_after_authorization_before_minting_or_head() {
    let l = layout();
    let store = PageMediaStore::new();
    let clip = l.sub.join("clip.mp4");
    let clip_str = clip.to_string_lossy().into_owned();
    let changes = Arc::new(AtomicUsize::new(0));

    let make_hook = |changes: Arc<AtomicUsize>, clip_str: String| PageFileHooks {
        after_authorize: Some(Arc::new(move |req| {
            if req == clip_str {
                changes.fetch_add(1, Ordering::SeqCst);
                let mut f = OpenOptions::new().append(true).open(&clip_str).unwrap();
                f.write_all(b"more").unwrap();
            }
        })),
        ..PageFileHooks::default()
    };

    let h1 = make_hook(Arc::clone(&changes), clip_str.clone());
    assert!(
        drawn(&render_with(&l.page, Some(&owner(None)), &store, &h1))
            .tokens
            .is_empty()
    );
    let minted = changes.load(Ordering::SeqCst);
    assert!(minted > 0);

    let plain = PageFileHooks::default();
    let token = drawn(&render_with(&l.page, Some(&owner(None)), &store, &plain)).tokens[0].clone();
    let h2 = make_hook(Arc::clone(&changes), clip_str);
    let head = FileRequest::head();
    assert!(
        store
            .response(&token, None, Some(&head), now_ms(), &h2)
            .is_none()
    );
    assert_eq!(changes.load(Ordering::SeqCst), minted + 1);
}

// 23. Original: "ends a stream once its file is written over in place"
#[test]
fn ends_stream_once_file_is_written_over_in_place() {
    let l = layout();
    let store = PageMediaStore::new();
    let plain = PageFileHooks::default();
    let clip = l.sub.join("clip.mp4");

    for mode in [0, 1] {
        let token =
            drawn(&render_with(&l.page, Some(&owner(None)), &store, &plain)).tokens[0].clone();
        let resp = store
            .response(&token, None, None, now_ms(), &plain)
            .unwrap();
        let ResponseBody::Stream(mut stream) = resp.body else {
            panic!("expected stream");
        };
        assert!(!stream.next_chunk().unwrap().unwrap().is_empty());
        if mode == 0 {
            let mut f = OpenOptions::new().append(true).open(&clip).unwrap();
            f.write_all(b"more").unwrap();
        } else {
            let future = UNIX_EPOCH
                + Duration::from_secs(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs()
                        + 30,
                );
            File::options()
                .write(true)
                .open(&clip)
                .unwrap()
                .set_modified(future)
                .unwrap();
        }
        let err = stream.next_chunk().unwrap_err();
        assert!(
            err.to_string()
                .contains("the file changed while it was read")
        );
    }
}

// 24. Original: "ends a stream whose read fails, and closes its descriptor once"
#[test]
fn ends_stream_whose_read_fails_and_closes_descriptor_once() {
    let l = layout();
    let store = PageMediaStore::new();
    let plain = PageFileHooks::default();
    let token = drawn(&render_with(&l.page, Some(&owner(None)), &store, &plain)).tokens[0].clone();

    let live = Arc::new(Mutex::new(HashSet::new()));
    let reads = Arc::new(AtomicUsize::new(0));
    let l_open = Arc::clone(&live);
    let l_close = Arc::clone(&live);
    let reads_c = Arc::clone(&reads);
    let hooks = PageFileHooks {
        opened: Some(Arc::new(move |fd| {
            l_open.lock().unwrap().insert(fd);
        })),
        closed: Some(Arc::new(move |fd| {
            l_close.lock().unwrap().remove(&fd);
        })),
        read_at: Some(Arc::new(move |_, _, _| {
            reads_c.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::other("EIO"))
        })),
        ..PageFileHooks::default()
    };
    let resp = store
        .response(&token, None, None, now_ms(), &hooks)
        .unwrap();
    let ResponseBody::Stream(mut stream) = resp.body else {
        panic!("expected stream");
    };
    let err = stream.next_chunk().unwrap_err();
    assert!(err.to_string().contains("EIO"));
    assert!(live.lock().unwrap().is_empty());
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

// Helper for "over HTTP" tests (25..29)
fn make_clip_fixture() -> (Layout, Vec<u8>, PageMediaStore, String) {
    let l = layout();
    let bytes: Vec<u8> = (0..BIG).map(|i| (i % 251) as u8).collect();
    fs::write(l.sub.join("clip.mp4"), &bytes).unwrap();
    let store = PageMediaStore::new();
    let html = render_with(
        &l.page,
        Some(&owner(Some("phone"))),
        &store,
        &PageFileHooks::default(),
    );
    let token = drawn(&html).tokens[0].clone();
    (l, bytes, store, token)
}

// 25. Original: "answers 200, HEAD and closed, open and suffix ranges with exact bytes"
#[test]
fn over_http_answers_200_head_and_closed_open_suffix_ranges() {
    let (_l, bytes, store, token) = make_clip_fixture();
    let hooks = PageFileHooks::default();

    let full = store
        .response(&token, None, None, now_ms(), &hooks)
        .unwrap();
    assert_eq!(full.status, 200);
    assert_eq!(full.header("accept-ranges"), Some("bytes"));
    assert_eq!(full.header("content-type"), Some("video/mp4"));
    assert_eq!(
        full.header("content-security-policy"),
        Some("sandbox; default-src 'none'")
    );
    assert_eq!(full.body.into_bytes().unwrap(), bytes);

    let head = store
        .response(&token, None, Some(&FileRequest::head()), now_ms(), &hooks)
        .unwrap();
    assert_eq!(head.status, 200);
    assert_eq!(
        head.header("content-length"),
        Some(BIG.to_string().as_str())
    );
    assert!(head.body.into_bytes().unwrap().is_empty());

    let huge_nines = "9".repeat(30);
    let cases = [
        ("bytes=100-109".to_owned(), 100usize, 109usize),
        ("bytes=9437000-".to_owned(), 9_437_000, BIG - 1),
        ("bytes=-10".to_owned(), BIG - 10, BIG - 1),
        ("bytes=0-99999999".to_owned(), 0, BIG - 1),
        ("bytes=-99999999".to_owned(), 0, BIG - 1),
        (format!("bytes=0-{huge_nines}"), 0, BIG - 1),
        (format!("bytes=-{huge_nines}"), 0, BIG - 1),
        ("BYTES=0-9".to_owned(), 0, 9),
        ("bytes=262140-262150".to_owned(), 262_140, 262_150),
    ];
    for (range, start, end) in cases {
        let req = FileRequest::get().with_range(range);
        let part = store
            .response(&token, None, Some(&req), now_ms(), &hooks)
            .unwrap();
        assert_eq!(part.status, 206);
        assert_eq!(
            part.header("content-range"),
            Some(format!("bytes {start}-{end}/{BIG}").as_str())
        );
        assert_eq!(
            part.header("content-length"),
            Some((end - start + 1).to_string().as_str())
        );
        assert_eq!(part.body.into_bytes().unwrap(), bytes[start..=end]);
    }

    let head_range = FileRequest::head().with_range("bytes=0-9");
    let hr = store
        .response(&token, None, Some(&head_range), now_ms(), &hooks)
        .unwrap();
    assert_eq!(hr.status, 200);
    assert_eq!(hr.header("content-length"), Some(BIG.to_string().as_str()));
    assert_eq!(hr.header("content-range"), None);
}

// 26. Original: "answers 416 to a range that starts past the end, and closes at once"
#[test]
fn over_http_answers_416_to_unsatisfiable_range_and_closes_at_once() {
    let (_l, _bytes, store, token) = make_clip_fixture();
    let live = Arc::new(Mutex::new(HashSet::new()));
    let opened = Arc::new(AtomicUsize::new(0));
    let l_o = Arc::clone(&live);
    let l_c = Arc::clone(&live);
    let o_c = Arc::clone(&opened);
    let hooks = PageFileHooks {
        opened: Some(Arc::new(move |fd| {
            o_c.fetch_add(1, Ordering::SeqCst);
            l_o.lock().unwrap().insert(fd);
        })),
        closed: Some(Arc::new(move |fd| {
            l_c.lock().unwrap().remove(&fd);
        })),
        ..PageFileHooks::default()
    };
    let huge = format!("bytes={}-", "9".repeat(30));
    for range in [format!("bytes={BIG}-"), "bytes=-0".to_owned(), huge] {
        let req = FileRequest::get().with_range(range);
        let resp = store
            .response(&token, None, Some(&req), now_ms(), &hooks)
            .unwrap();
        assert_eq!(resp.status, 416);
        assert_eq!(
            resp.header("content-range"),
            Some(format!("bytes */{BIG}").as_str())
        );
        assert!(resp.body.into_bytes().unwrap().is_empty());
        assert!(live.lock().unwrap().is_empty());
    }
    assert_eq!(opened.load(Ordering::SeqCst), 3);
}

// 27. Original: "sends the whole file for a Range it does not serve, or one with an If-Range it cannot match"
#[test]
fn over_http_sends_whole_file_for_unsupported_range_or_if_range() {
    let (_l, bytes, store, token) = make_clip_fixture();
    let hooks = PageFileHooks::default();
    let cases = [
        FileRequest::get().with_range("items=0-1"),
        FileRequest::get().with_range("bytes=0-1,4-5"),
        FileRequest::get().with_range("bytes=5-1"),
        FileRequest::get().with_range("bytes=x-1"),
        FileRequest::get().with_range("bytes=-"),
        FileRequest::get()
            .with_range("bytes=0-9")
            .with_if_range(true),
    ];
    for req in cases {
        let whole = store
            .response(&token, None, Some(&req), now_ms(), &hooks)
            .unwrap();
        assert_eq!(whole.status, 200);
        assert_eq!(whole.header("content-range"), None);
        assert_eq!(whole.body.into_bytes().unwrap(), bytes);
    }
}

// 28. Original: "closes once when the client goes away during a read, after that read returns"
#[test]
fn over_http_closes_once_when_client_cancels_stream() {
    let (_l, _bytes, store, token) = make_clip_fixture();
    let live = Arc::new(Mutex::new(HashSet::new()));
    let closed_twice = Arc::new(Mutex::new(Vec::new()));
    let l_o = Arc::clone(&live);
    let l_c = Arc::clone(&live);
    let ct_c = Arc::clone(&closed_twice);
    let hooks = PageFileHooks {
        opened: Some(Arc::new(move |fd| {
            l_o.lock().unwrap().insert(fd);
        })),
        closed: Some(Arc::new(move |fd| {
            if !l_c.lock().unwrap().remove(&fd) {
                ct_c.lock().unwrap().push(fd);
            }
        })),
        ..PageFileHooks::default()
    };
    let resp = store
        .response(&token, None, Some(&FileRequest::get()), now_ms(), &hooks)
        .unwrap();
    let ResponseBody::Stream(mut stream) = resp.body else {
        panic!("expected stream");
    };
    assert!(stream.next_chunk().unwrap().is_some());
    assert_eq!(live.lock().unwrap().len(), 1);
    stream.cancel();
    assert!(live.lock().unwrap().is_empty());
    assert!(closed_twice.lock().unwrap().is_empty());
}

// 29. Original: "plays nothing, and opens nothing, once its device is revoked"
#[test]
fn over_http_plays_nothing_and_opens_nothing_once_device_revoked() {
    let (_l, _bytes, store, token) = make_clip_fixture();
    let opened = Arc::new(AtomicUsize::new(0));
    let o_c = Arc::clone(&opened);
    let hooks = PageFileHooks {
        opened: Some(Arc::new(move |_| {
            o_c.fetch_add(1, Ordering::SeqCst);
        })),
        ..PageFileHooks::default()
    };
    let req = FileRequest::get().with_range("bytes=0-0");
    let before = store
        .response(&token, None, Some(&req), now_ms(), &hooks)
        .unwrap();
    assert_eq!(before.status, 206);
    assert_eq!(before.body.into_bytes().unwrap().len(), 1);
    let count = opened.load(Ordering::SeqCst);
    store.forget(MediaOwnerKey::Device("phone".to_owned()));
    assert!(
        store
            .response(&token, None, Some(&FileRequest::get()), now_ms(), &hooks)
            .is_none()
    );
    assert_eq!(opened.load(Ordering::SeqCst), count);
}
