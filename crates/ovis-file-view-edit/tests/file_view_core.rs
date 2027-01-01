//! 1:1 port of Ovis `server/file-view.test.ts` — `describe("file view")` (20 tests).

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use regex::Regex;

use ovis_file_view_edit::file_view::{
    FileKind, FileRequest, MediaOwnerKey, PAGE_MEDIA_LIFETIME_MS, PAGE_MEDIA_PER_RENDER,
    PageFileHooks, PageMedia, PageMediaStore, PathRules, ResponseBody, STREAM_CHUNK_BYTES,
    cross_site_file_read, file_info, file_response_with_hooks, now_ms, page_media_source,
    resolve_file_path, resolve_file_path_with,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("{prefix}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }

    fn str_path(&self) -> &str {
        self.path.to_str().expect("utf8 path")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sized_file(path: &Path, size: u64) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .unwrap();
    f.set_len(size).unwrap();
}

fn streamed_page(root: &Path, name: &str, files: usize) -> String {
    let mut tags = String::new();
    for i in 0..files {
        sized_file(&root.join(format!("clip-{i}.mp4")), 9 * 1024 * 1024);
        tags.push_str(&format!("<video id=\"v{i}\" src=\"clip-{i}.mp4\"></video>"));
    }
    let page = root.join(name);
    fs::write(&page, tags).unwrap();
    page.to_string_lossy().into_owned()
}

fn tokens_of(html: &str) -> Vec<String> {
    let re = Regex::new(r"page-media/([A-Za-z0-9_-]{32})").unwrap();
    re.captures_iter(html).map(|c| c[1].to_owned()).collect()
}

fn owner(client: Option<&str>, device: Option<&str>) -> PageMedia {
    PageMedia {
        source: "https://pc.example.ts.net/api/fs/page-media/".to_owned(),
        client: client.map(str::to_owned),
        device: device.map(str::to_owned),
    }
}

fn plays(store: &PageMediaStore, token: &str, client: Option<&str>, now: u64) -> bool {
    let resp = store.response(token, client, None, now, &PageFileHooks::default());
    let ok = resp.is_some();
    if let Some(r) = resp {
        r.body.cancel();
    }
    ok
}

type DescriptorTracker = (
    PageFileHooks,
    Arc<Mutex<HashSet<i32>>>,
    Arc<Mutex<Vec<i32>>>,
);

fn make_descriptor_tracker() -> DescriptorTracker {
    let live = Arc::new(Mutex::new(HashSet::new()));
    let closed_twice = Arc::new(Mutex::new(Vec::new()));
    let live_open = Arc::clone(&live);
    let live_close = Arc::clone(&live);
    let twice_close = Arc::clone(&closed_twice);
    let hooks = PageFileHooks {
        opened: Some(Arc::new(move |fd| {
            live_open.lock().unwrap().insert(fd);
        })),
        closed: Some(Arc::new(move |fd| {
            if !live_close.lock().unwrap().remove(&fd) {
                twice_close.lock().unwrap().push(fd);
            }
        })),
        ..PageFileHooks::default()
    };
    (hooks, live, closed_twice)
}

// 1. Original: "streams relay files with a length and bounded chunks without Bun.serve sizing the body"
#[test]
fn streams_relay_files_with_length_and_bounded_chunks() {
    let tmp = TempDir::new("herdr-file-view");
    let path = tmp.join("relay.bin");
    fs::write(&path, vec![0u8; STREAM_CHUNK_BYTES * 3 + 1]).unwrap();
    let info = file_info(path.to_str().unwrap()).expect("fixture missing");
    let store = PageMediaStore::new();
    let (hooks, live, twice) = make_descriptor_tracker();
    let resp = file_response_with_hooks(
        &info, false, false, None, None, None, None, true, &store, &hooks,
    );
    assert_eq!(
        resp.header("content-length"),
        Some(info.size.to_string().as_str())
    );
    let mut total = 0usize;
    match resp.body {
        ResponseBody::Stream(mut s) => {
            while let Some(chunk) = s.next_chunk().unwrap() {
                assert!(chunk.len() <= STREAM_CHUNK_BYTES);
                total += chunk.len();
            }
        }
        _ => panic!("expected streamed body"),
    }
    assert_eq!(total as u64, info.size);
    assert!(live.lock().unwrap().is_empty());
    assert!(twice.lock().unwrap().is_empty());
}

// 2. Original: "resolves absolute, ~ and pane-relative paths"
#[test]
fn resolves_absolute_tilde_and_pane_relative_paths() {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_owned());
    assert_eq!(
        resolve_file_path("/a/b.txt", Some("/work")),
        Some("/a/b.txt".to_owned())
    );
    assert_eq!(
        resolve_file_path("~/x.png", None),
        Some(format!("{}/x.png", home.trim_end_matches('/')))
    );
    assert_eq!(
        resolve_file_path("docs/demo.mp4", Some("/work/app")),
        Some("/work/app/docs/demo.mp4".to_owned())
    );
    assert_eq!(resolve_file_path("docs/demo.mp4", None), None);
    assert_eq!(resolve_file_path("  ", Some("/work")), None);
}

// 3. Original: "resolves no network share on a Windows PC but the pane's own, the home folder's and WSL's"
#[test]
fn resolves_no_network_share_on_windows_except_pane_home_and_wsl() {
    let empty_shares = HashSet::new();
    let windows = |input: &str, cwd: Option<&str>, home: &str| {
        resolve_file_path_with(input, cwd, PathRules::Win32, home, Some(&empty_shares))
    };
    let default_cwd = Some("C:\\work");
    let default_home = "C:\\Users\\me";

    for share in [
        "//host/share/a.md",
        "\\\\host\\share\\a.md",
        "/\\host/share/a.md",
        "~///host/share/a.md",
        "~/\\\\host\\share\\a.md",
        "\\\\?\\UNC\\host\\share\\a.md",
        "\\\\.\\pipe\\x",
        "//host/share",
        "  //host/share/a.md  ",
        "\\\\wsl$evil\\share\\a.md",
        "\\\\wsl.localhost.example.com\\share\\a.md",
        "\\\\wsl$@80\\share\\a.md",
    ] {
        assert_eq!(windows(share, default_cwd, default_home), None, "{share}");
        assert_eq!(windows(share, None, default_home), None, "{share} (no cwd)");
    }

    assert_eq!(
        windows("C:\\x\\a.md", default_cwd, default_home).as_deref(),
        Some("C:\\x\\a.md")
    );
    assert_eq!(
        windows("docs\\a.md", default_cwd, default_home).as_deref(),
        Some("C:\\work\\docs\\a.md")
    );
    assert_eq!(
        windows("~/a.md", default_cwd, default_home).as_deref(),
        Some("C:\\Users\\me\\a.md")
    );
    assert_eq!(
        windows("~//notes/a.md", default_cwd, default_home).as_deref(),
        Some("C:\\notes\\a.md")
    );
    assert_eq!(
        windows("\\\\wsl$\\Ubuntu\\home\\u\\a.md", default_cwd, default_home).as_deref(),
        Some("\\\\wsl$\\Ubuntu\\home\\u\\a.md")
    );
    assert_eq!(
        windows(
            "//wsl.localhost/Ubuntu/home/u/a.md",
            default_cwd,
            default_home
        )
        .as_deref(),
        Some("\\\\wsl.localhost\\Ubuntu\\home\\u\\a.md")
    );
    assert_eq!(
        windows("\\\\WSL$\\Ubuntu\\a.md", default_cwd, default_home).as_deref(),
        Some("\\\\WSL$\\Ubuntu\\a.md")
    );

    let on_share = |input: &str| windows(input, Some("\\\\nas\\work\\proj"), default_home);
    assert_eq!(
        on_share("a.md").as_deref(),
        Some("\\\\nas\\work\\proj\\a.md")
    );
    assert_eq!(
        on_share("\\\\NAS\\Work\\other\\a.md").as_deref(),
        Some("\\\\NAS\\Work\\other\\a.md")
    );
    assert_eq!(on_share("\\\\nas\\private\\a.md"), None);
    assert_eq!(on_share("\\\\nas2\\work\\a.md"), None);

    assert_eq!(
        windows("~/a.md", default_cwd, "\\\\files\\home\\me").as_deref(),
        Some("\\\\files\\home\\me\\a.md")
    );
    assert_eq!(
        windows("\\\\files\\other\\a.md", default_cwd, "\\\\files\\home\\me"),
        None
    );

    assert_eq!(
        resolve_file_path("//host/share/a.md", Some("/work")).as_deref(),
        Some("/host/share/a.md")
    );
}

// 4. Original: "tells media, text and binary apart, and is null for a folder or nothing"
#[test]
fn tells_media_text_and_binary_apart_and_is_none_for_folder_or_missing() {
    let tmp = TempDir::new("herdr-file-view-kind");
    fs::write(tmp.join("a.png"), [0x89u8, 0x50, 0x4e, 0x47]).unwrap();
    fs::write(tmp.join("run.log"), "line\n").unwrap();
    fs::write(tmp.join("blob"), [1u8, 0, 2]).unwrap();
    fs::write(tmp.join("notes"), "plain words").unwrap();

    assert_eq!(
        file_info(tmp.join("a.png").to_str().unwrap()).unwrap().kind,
        FileKind::Image
    );
    assert_eq!(
        file_info(tmp.join("run.log").to_str().unwrap())
            .unwrap()
            .kind,
        FileKind::Text
    );
    assert_eq!(
        file_info(tmp.join("blob").to_str().unwrap()).unwrap().kind,
        FileKind::Binary
    );
    assert_eq!(
        file_info(tmp.join("notes").to_str().unwrap()).unwrap().kind,
        FileKind::Text
    );
    assert_eq!(file_info(tmp.str_path()), None);
    assert_eq!(file_info(tmp.join("missing").to_str().unwrap()), None);
}

// 5. Original: "serves HTML as sandboxed plain text, and a download as an attachment"
#[test]
fn serves_html_as_sandboxed_plain_text_and_download_as_attachment() {
    let tmp = TempDir::new("herdr-file-view-html");
    let page_path = tmp.join("page.html");
    fs::write(&page_path, "<script>alert(1)</script>").unwrap();
    let info = file_info(page_path.to_str().unwrap()).unwrap();
    let store = PageMediaStore::new();
    let resp = file_response_with_hooks(
        &info,
        true,
        false,
        None,
        None,
        None,
        None,
        false,
        &store,
        &PageFileHooks::default(),
    );
    assert!(
        resp.header("content-type")
            .unwrap()
            .starts_with("text/plain")
    );
    assert!(
        resp.header("content-security-policy")
            .unwrap()
            .starts_with("sandbox")
    );
    assert_eq!(
        resp.header("content-disposition"),
        Some("attachment; filename*=UTF-8''page.html")
    );
    assert_eq!(resp.body.into_text().unwrap(), "<script>alert(1)</script>");
}

// 6. Original: "streams a large file from a slow disk from its descriptor, and closes it once sent"
#[test]
fn streams_large_file_from_slow_disk_and_closes_once_sent() {
    let tmp = TempDir::new("herdr-file-view-slow");
    let bytes: Vec<u8> = (0..(600 * 1024)).map(|i| (i % 253) as u8).collect();
    let clip = tmp.join("clip.bin");
    fs::write(&clip, &bytes).unwrap();
    let info = file_info(clip.to_str().unwrap()).unwrap();
    let store = PageMediaStore::new();
    let (mut hooks, live, twice) = make_descriptor_tracker();
    hooks.fast_disk_ms = Some(-1);

    let whole = file_response_with_hooks(
        &info, false, false, None, None, None, None, false, &store, &hooks,
    );
    assert_eq!(whole.status, 200);
    assert_eq!(whole.body.into_bytes().unwrap(), bytes);

    let req = FileRequest::get().with_range("bytes=1000-400000");
    let part = file_response_with_hooks(
        &info,
        false,
        false,
        None,
        Some(&req),
        None,
        None,
        false,
        &store,
        &hooks,
    );
    assert_eq!(part.status, 206);
    assert_eq!(
        part.header("content-range"),
        Some(format!("bytes 1000-400000/{}", bytes.len()).as_str())
    );
    assert_eq!(part.body.into_bytes().unwrap(), bytes[1000..=400_000]);
    assert!(live.lock().unwrap().is_empty());
    assert!(twice.lock().unwrap().is_empty());
}

// 7. Original: "draws an HTML page only when asked to render it, with no origin and no network"
#[test]
fn draws_html_page_only_when_asked_to_render_with_no_origin_and_no_network() {
    let tmp = TempDir::new("herdr-file-view-render");
    let report = tmp.join("report.html");
    let notes = tmp.join("notes.txt");
    fs::write(&report, "<p>chart</p>").unwrap();
    fs::write(&notes, "<p>not a page</p>").unwrap();
    let store = PageMediaStore::new();
    let hooks = PageFileHooks::default();

    let report_info = file_info(report.to_str().unwrap()).unwrap();
    let page = file_response_with_hooks(
        &report_info,
        false,
        true,
        None,
        None,
        None,
        None,
        false,
        &store,
        &hooks,
    );
    assert!(
        page.header("content-type")
            .unwrap()
            .starts_with("text/html")
    );
    let policy = page.header("content-security-policy").unwrap().to_owned();
    assert!(policy.starts_with("sandbox allow-scripts;"));
    assert!(!policy.contains("allow-same-origin"));
    assert!(policy.contains("default-src 'none'"));
    assert!(!policy.contains("connect-src"));
    let self_dirs: Vec<&str> = policy
        .split("; ")
        .filter(|d| d.contains("'self'"))
        .collect();
    assert_eq!(self_dirs, vec!["frame-ancestors 'self'"]);
    assert!(!policy.contains("http"));
    assert_eq!(page.body.into_text().unwrap(), "<p>chart</p>");

    let source = file_response_with_hooks(
        &report_info,
        false,
        false,
        None,
        None,
        None,
        None,
        false,
        &store,
        &hooks,
    );
    assert!(
        source
            .header("content-type")
            .unwrap()
            .starts_with("text/plain")
    );
    source.body.cancel();

    let download = file_response_with_hooks(
        &report_info,
        true,
        true,
        None,
        None,
        None,
        None,
        false,
        &store,
        &hooks,
    );
    assert!(
        download
            .header("content-type")
            .unwrap()
            .starts_with("text/plain")
    );
    download.body.cancel();

    let notes_info = file_info(notes.to_str().unwrap()).unwrap();
    let text = file_response_with_hooks(
        &notes_info,
        false,
        true,
        None,
        None,
        None,
        None,
        false,
        &store,
        &hooks,
    );
    assert!(
        text.header("content-type")
            .unwrap()
            .starts_with("text/plain")
    );
    assert!(
        text.header("content-security-policy")
            .unwrap()
            .starts_with("sandbox;")
    );
    text.body.cancel();
}

// 8. Original: "puts a page's own pictures, stylesheet and script into it, and nothing from outside its folder"
#[test]
fn puts_pages_own_assets_into_it_and_nothing_from_outside_its_folder() {
    let tmp = TempDir::new("herdr-file-view-embed");
    let site = tmp.join("site");
    fs::create_dir_all(site.join("shots")).unwrap();
    fs::create_dir_all(site.join(".ssh")).unwrap();
    let png = BASE64_STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==")
        .unwrap();
    fs::write(site.join("shots/a.png"), &png).unwrap();
    fs::write(site.join("style.css"), "h1 { color: teal }").unwrap();
    fs::write(site.join("print.css"), "body { display: none }").unwrap();
    fs::write(
        site.join("chart.js"),
        "document.title = 'drawn'; '</script>';",
    )
    .unwrap();
    fs::write(site.join("config.js"), "const token = 'secret';").unwrap();
    fs::write(site.join(".ssh/key.png"), &png).unwrap();
    fs::write(site.join(".env"), "TOKEN=secret").unwrap();
    fs::write(site.join("notes.txt"), "private notes").unwrap();
    fs::write(tmp.join("outside.png"), &png).unwrap();
    symlink(tmp.join("outside.png"), site.join("linked.png")).unwrap();

    let report_html = [
        r#"<link rel="stylesheet" href="style.css"><link rel="stylesheet" media="print" href="print.css"><script defer src="./chart.js"></script>"#,
        r#"<script type="text/plain" id="data" src="config.js"></script>"#,
        r#"<img id="shot" src="shots/a.png?v=1">"#,
        r#"<img id="up" src="../outside.png"><img id="link" src="linked.png"><img id="hidden" src=".ssh/key.png">"#,
        r#"<img id="env" src=".env"><img id="text" src="notes.txt"><script id="notjs" src="notes.txt"></script>"#,
        r#"<img id="cdn" src="https://example.com/a.png"><img id="rooted" src="/etc/hosts">"#,
        r#"<img id="unc" src="%5C%5Chost%5Cshare%5Ca.png"><img id="drive" src="C%3A%5Ca.png"><img id="slash" src="%2Fetc%2Fhosts">"#,
    ]
    .join("");
    let report = site.join("report.html");
    fs::write(&report, &report_html).unwrap();

    let store = PageMediaStore::new();
    let html = file_response_with_hooks(
        &file_info(report.to_str().unwrap()).unwrap(),
        false,
        true,
        None,
        None,
        None,
        None,
        false,
        &store,
        &PageFileHooks::default(),
    )
    .body
    .into_text()
    .unwrap();

    let data = |mime: &str, text: &str| {
        format!(
            "data:{mime};base64,{}",
            BASE64_STANDARD.encode(text.as_bytes())
        )
    };
    assert!(html.contains(&format!(
        r#"<link rel="stylesheet" href="{}">"#,
        data("text/css", "h1 { color: teal }")
    )));
    assert!(html.contains(&format!(
        r#"<link rel="stylesheet" media="print" href="{}">"#,
        data("text/css", "body { display: none }")
    )));
    assert!(html.contains(&format!(
        r#"<script defer src="{}"></script>"#,
        data("text/javascript", "document.title = 'drawn'; '</script>';")
    )));
    assert!(html.contains(&format!(
        r#"<img id="shot" src="data:image/png;base64,{}">"#,
        BASE64_STANDARD.encode(&png)
    )));
    assert!(html.contains(r#"<script type="text/plain" id="data" src="config.js"></script>"#));

    for (id, src) in [
        ("up", "../outside.png"),
        ("link", "linked.png"),
        ("hidden", ".ssh/key.png"),
        ("env", ".env"),
        ("text", "notes.txt"),
        ("cdn", "https://example.com/a.png"),
        ("rooted", "/etc/hosts"),
        ("unc", "%5C%5Chost%5Cshare%5Ca.png"),
        ("drive", "C%3A%5Ca.png"),
        ("slash", "%2Fetc%2Fhosts"),
    ] {
        assert!(
            html.contains(&format!(r#"<img id="{id}" src="{src}">"#)),
            "missing untouched {id}"
        );
    }
    assert!(html.contains(r#"<script id="notjs" src="notes.txt"></script>"#));
    assert!(!html.contains("secret"));
    assert!(!html.contains("private notes"));
}

// 9. Original: "plays a page's video too large to put into it from an address only its render gives out"
#[test]
fn plays_pages_video_too_large_to_embed_from_render_address() {
    let tmp = TempDir::new("herdr-file-view-video");
    let site = tmp.join("site");
    fs::create_dir_all(site.join("clips")).unwrap();
    fs::create_dir_all(site.join(".cache")).unwrap();
    let big: u64 = 8 * 1024 * 1024 + 1;
    sized_file(&site.join("big.mp4"), big);
    sized_file(&site.join("clips/take.webm"), big);
    sized_file(&site.join(".cache/hidden.mp4"), big);
    sized_file(&site.join("huge.png"), big);
    fs::create_dir_all(tmp.join("share/.private")).unwrap();
    sized_file(&tmp.join("share/take.m4a"), big);
    sized_file(&tmp.join("share/.private/take.mp4"), big);
    sized_file(&tmp.join("outside.mp4"), big);
    fs::write(site.join("small.mp4"), "tiny").unwrap();
    fs::write(site.join("notes.txt"), "private notes").unwrap();
    symlink(tmp.join("share/take.m4a"), site.join("linked.m4a")).unwrap();
    symlink(
        tmp.join("share/.private/take.mp4"),
        site.join("private.mp4"),
    )
    .unwrap();
    symlink(tmp.join("outside.mp4"), site.join("elsewhere.mp4")).unwrap();
    symlink(site.join("notes.txt"), site.join("notes.mp4.txt")).unwrap();

    let report = site.join("report.html");
    fs::write(
        &report,
        [
            r#"<video id="big" src="big.mp4" poster="huge.png"></video><video id="again" src="./big.mp4"></video><video id="small" src="small.mp4"></video>"#,
            r#"<video><source id="source" src="clips/take.webm" type="video/webm"></video><audio id="linked" src="linked.m4a"></audio>"#,
            r#"<video id="private" src="private.mp4"></video><video id="elsewhere" src="elsewhere.mp4"></video>"#,
            r#"<audio id="above" src="../share/take.m4a"></audio><video id="abovehidden" src="../share/.private/take.mp4"></video>"#,
            r#"<video id="hidden" src=".cache/hidden.mp4"></video><video id="up" src="../outside.mp4"></video><video id="text" src="notes.mp4.txt"></video>"#,
            r#"<img id="img" src="huge.png"><video id="rooted" src="/etc/hosts"></video>"#,
        ]
        .join(""),
    )
    .unwrap();

    let source = "http://127.0.0.1:7317/api/fs/page-media/";
    let media = PageMedia {
        source: source.to_owned(),
        client: Some("10.0.0.2".to_owned()),
        device: Some("phone".to_owned()),
    };
    let store = PageMediaStore::new();
    let hooks = PageFileHooks::default();
    let info = file_info(report.to_str().unwrap()).unwrap();

    let page = file_response_with_hooks(
        &info,
        false,
        true,
        Some(&media),
        None,
        None,
        None,
        false,
        &store,
        &hooks,
    );
    let policy = page.header("content-security-policy").unwrap().to_owned();
    assert!(policy.contains(&format!("media-src data: blob: {source}")));
    let http_dirs: Vec<&str> = policy.split("; ").filter(|d| d.contains("http")).collect();
    assert_eq!(http_dirs, vec![format!("media-src data: blob: {source}")]);

    let html = page.body.into_text().unwrap();
    let address = |id: &str, h: &str| {
        let re = Regex::new(&format!(
            r#"id="{id}" src="{}([A-Za-z0-9_-]{{32}})""#,
            regex::escape(source)
        ))
        .unwrap();
        re.captures(h).map(|c| c[1].to_owned())
    };
    let played = address("big", &html).expect("big video address");
    assert!(html.contains(&format!(r#"<video id="again" src="{source}{played}">"#)));
    let swapped = address("source", &html).expect("source address");

    for (id, src) in [
        ("linked", "linked.m4a"),
        ("private", "private.mp4"),
        ("elsewhere", "elsewhere.mp4"),
        ("above", "../share/take.m4a"),
        ("abovehidden", "../share/.private/take.mp4"),
    ] {
        assert!(html.contains(&format!(r#"id="{id}" src="{src}""#)));
    }
    assert!(html.contains(&format!(
        r#"<video id="small" src="data:video/mp4;base64,{}">"#,
        BASE64_STANDARD.encode(b"tiny")
    )));
    assert!(html.contains(r#"poster="huge.png""#));
    assert!(html.contains(r#"<img id="img" src="huge.png">"#));

    let served = store
        .response(&played, Some("10.0.0.2"), None, now_ms(), &hooks)
        .expect("served");
    assert_eq!(served.header("content-type"), Some("video/mp4"));
    assert!(
        served
            .header("content-security-policy")
            .unwrap()
            .starts_with("sandbox")
    );
    assert_eq!(served.header("access-control-allow-origin"), None);
    assert_eq!(served.body.into_bytes().unwrap().len() as u64, big);

    // New address on next render
    let again = file_response_with_hooks(
        &info,
        false,
        true,
        Some(&media),
        None,
        None,
        None,
        false,
        &store,
        &hooks,
    )
    .body
    .into_text()
    .unwrap();
    assert!(!again.contains(&played));
    assert!(
        store
            .response(&"A".repeat(32), Some("10.0.0.2"), None, now_ms(), &hooks)
            .is_none()
    );

    // Swapping clips folder invalidates the address
    assert!(plays(&store, &swapped, Some("10.0.0.2"), now_ms()));
    fs::remove_dir_all(site.join("clips")).unwrap();
    fs::create_dir_all(tmp.join("elsewhere")).unwrap();
    sized_file(&tmp.join("elsewhere/take.webm"), big);
    symlink(tmp.join("elsewhere"), site.join("clips")).unwrap();
    assert!(
        store
            .response(&swapped, Some("10.0.0.2"), None, now_ms(), &hooks)
            .is_none()
    );

    // With OVIS_MEDIA_ROOTS set via hooks
    let hooks_with_roots = PageFileHooks {
        media_roots_env: Some(format!(
            "/nonexistent-share:{}",
            tmp.join("share").to_str().unwrap()
        )),
        ..PageFileHooks::default()
    };
    let shared = file_response_with_hooks(
        &info,
        false,
        true,
        Some(&media),
        None,
        None,
        None,
        false,
        &store,
        &hooks_with_roots,
    )
    .body
    .into_text()
    .unwrap();
    assert!(address("linked", &shared).is_some());
    assert!(address("above", &shared).is_some());
    assert!(shared.contains(r#"<video id="abovehidden" src="../share/.private/take.mp4">"#));
    assert!(shared.contains(r#"<video id="up" src="../outside.mp4">"#));
    assert!(shared.contains(r#"<video id="private" src="private.mp4">"#));
    assert!(shared.contains(r#"<video id="elsewhere" src="elsewhere.mp4">"#));

    // Without media option, big.mp4 stays untouched
    let no_media = file_response_with_hooks(
        &info, false, true, None, None, None, None, false, &store, &hooks,
    )
    .body
    .into_text()
    .unwrap();
    assert!(no_media.contains(r#"<video id="big" src="big.mp4""#));
}

// 10. Original: "seeks a page's video by Range"
#[test]
fn seeks_pages_video_by_range() {
    let tmp = TempDir::new("herdr-file-view-seek");
    let size = 9 * 1024 * 1024;
    fs::write(tmp.join("clip.mp4"), vec![7u8; size]).unwrap();
    let page = tmp.join("page.html");
    fs::write(&page, r#"<video src="clip.mp4"></video>"#).unwrap();

    let store = PageMediaStore::new();
    let hooks = PageFileHooks::default();
    let media = PageMedia {
        source: "http://127.0.0.1:1/api/fs/page-media/".to_owned(),
        client: None,
        device: None,
    };
    let html = file_response_with_hooks(
        &file_info(page.to_str().unwrap()).unwrap(),
        false,
        true,
        Some(&media),
        None,
        None,
        None,
        false,
        &store,
        &hooks,
    )
    .body
    .into_text()
    .unwrap();
    let token = &tokens_of(&html)[0];
    let req = FileRequest::get().with_range("bytes=100-109");
    let resp = store
        .response(token, None, Some(&req), now_ms(), &hooks)
        .unwrap();
    assert_eq!(resp.status, 206);
    assert_eq!(
        resp.header("content-range"),
        Some(format!("bytes 100-109/{size}").as_str())
    );
    assert_eq!(resp.body.into_bytes().unwrap(), vec![7u8; 10]);
}

// 11. Original: "ends a page's media address a fixed time after its render, however often it plays"
#[test]
fn ends_pages_media_address_a_fixed_time_after_render() {
    let tmp = TempDir::new("herdr-file-view-expiry");
    let page = streamed_page(&tmp.path, "page.html", 1);
    let store = PageMediaStore::new();
    let rendered = now_ms();
    let html = file_response_with_hooks(
        &file_info(&page).unwrap(),
        false,
        true,
        Some(&owner(Some("10.0.0.2"), None)),
        None,
        None,
        None,
        false,
        &store,
        &PageFileHooks::default(),
    )
    .body
    .into_text()
    .unwrap();
    let token = &tokens_of(&html)[0];
    for at in [
        1,
        PAGE_MEDIA_LIFETIME_MS / 2,
        PAGE_MEDIA_LIFETIME_MS - 60_000,
    ] {
        assert!(plays(&store, token, Some("10.0.0.2"), rendered + at));
    }
    assert!(
        store
            .response(
                token,
                Some("10.0.0.2"),
                None,
                rendered + PAGE_MEDIA_LIFETIME_MS + 60_000,
                &PageFileHooks::default()
            )
            .is_none()
    );
    assert!(
        store
            .response(
                token,
                Some("10.0.0.2"),
                None,
                rendered,
                &PageFileHooks::default()
            )
            .is_none()
    );
}

// 12. Original: "plays a page's media only to the client that rendered it"
#[test]
fn plays_pages_media_only_to_client_that_rendered_it() {
    let tmp = TempDir::new("herdr-file-view-client");
    let page = streamed_page(&tmp.path, "page.html", 1);
    let store = PageMediaStore::new();
    let html = file_response_with_hooks(
        &file_info(&page).unwrap(),
        false,
        true,
        Some(&owner(Some("10.0.0.2"), None)),
        None,
        None,
        None,
        false,
        &store,
        &PageFileHooks::default(),
    )
    .body
    .into_text()
    .unwrap();
    let token = &tokens_of(&html)[0];
    assert!(
        store
            .response(
                token,
                Some("203.0.113.9"),
                None,
                now_ms(),
                &PageFileHooks::default()
            )
            .is_none()
    );
    assert!(
        store
            .response(
                token,
                Some("203.0.113.9 via 127.0.0.1"),
                None,
                now_ms(),
                &PageFileHooks::default()
            )
            .is_none()
    );
    assert!(
        store
            .response(token, None, None, now_ms(), &PageFileHooks::default())
            .is_none()
    );
    assert!(plays(&store, token, Some("10.0.0.2"), now_ms()));
}

// 13. Original: "drops a device's page media when it is revoked, and a client's when it signs out"
#[test]
fn drops_devices_page_media_on_revoke_and_clients_on_sign_out() {
    let tmp = TempDir::new("herdr-file-view-revoke");
    let page = file_info(&streamed_page(&tmp.path, "page.html", 1)).unwrap();
    let store = PageMediaStore::new();
    let hooks = PageFileHooks::default();

    let phone = tokens_of(
        &file_response_with_hooks(
            &page,
            false,
            true,
            Some(&owner(Some("10.0.0.2"), Some("phone"))),
            None,
            None,
            None,
            false,
            &store,
            &hooks,
        )
        .body
        .into_text()
        .unwrap(),
    )[0]
    .clone();
    let laptop = tokens_of(
        &file_response_with_hooks(
            &page,
            false,
            true,
            Some(&owner(Some("10.0.0.3"), Some("laptop"))),
            None,
            None,
            None,
            false,
            &store,
            &hooks,
        )
        .body
        .into_text()
        .unwrap(),
    )[0]
    .clone();
    let shared = tokens_of(
        &file_response_with_hooks(
            &page,
            false,
            true,
            Some(&owner(Some("10.0.0.4"), None)),
            None,
            None,
            None,
            false,
            &store,
            &hooks,
        )
        .body
        .into_text()
        .unwrap(),
    )[0]
    .clone();

    store.forget(MediaOwnerKey::Device("phone".to_owned()));
    assert!(
        store
            .response(&phone, Some("10.0.0.2"), None, now_ms(), &hooks)
            .is_none()
    );
    assert!(plays(&store, &laptop, Some("10.0.0.3"), now_ms()));

    store.forget(MediaOwnerKey::Client(Some("10.0.0.4".to_owned())));
    assert!(
        store
            .response(&shared, Some("10.0.0.4"), None, now_ms(), &hooks)
            .is_none()
    );
    assert!(plays(&store, &laptop, Some("10.0.0.3"), now_ms()));
}

// 14. Original: "keeps no page media for a device or client forgotten while its page was being drawn"
#[test]
fn keeps_no_page_media_for_device_or_client_forgotten_during_render() {
    let tmp = TempDir::new("herdr-file-view-during-render");
    let page = file_info(&streamed_page(&tmp.path, "page.html", 1)).unwrap();
    let store = PageMediaStore::new();
    let hooks = PageFileHooks::default();

    let w_phone = store.watch();
    let w_client = store.watch();
    let w_laptop = store.watch();

    store.forget(MediaOwnerKey::Device("phone".to_owned()));
    store.forget(MediaOwnerKey::Client(Some("10.0.0.4".to_owned())));

    let phone = tokens_of(
        &file_response_with_hooks(
            &page,
            false,
            true,
            Some(&owner(Some("10.0.0.2"), Some("phone"))),
            None,
            Some(&w_phone),
            None,
            false,
            &store,
            &hooks,
        )
        .body
        .into_text()
        .unwrap(),
    )[0]
    .clone();
    let shared = tokens_of(
        &file_response_with_hooks(
            &page,
            false,
            true,
            Some(&owner(Some("10.0.0.4"), None)),
            None,
            Some(&w_client),
            None,
            false,
            &store,
            &hooks,
        )
        .body
        .into_text()
        .unwrap(),
    )[0]
    .clone();
    let laptop = tokens_of(
        &file_response_with_hooks(
            &page,
            false,
            true,
            Some(&owner(Some("10.0.0.3"), Some("laptop"))),
            None,
            Some(&w_laptop),
            None,
            false,
            &store,
            &hooks,
        )
        .body
        .into_text()
        .unwrap(),
    )[0]
    .clone();

    w_phone.done();
    w_client.done();
    w_laptop.done();

    assert!(
        store
            .response(&phone, Some("10.0.0.2"), None, now_ms(), &hooks)
            .is_none()
    );
    assert!(
        store
            .response(&shared, Some("10.0.0.4"), None, now_ms(), &hooks)
            .is_none()
    );
    assert!(plays(&store, &laptop, Some("10.0.0.3"), now_ms()));
}

// 15. Original: "keeps no page media for a device revoked while its request was still finding the page"
#[test]
fn keeps_no_page_media_for_device_revoked_while_finding_page() {
    let tmp = TempDir::new("herdr-file-view-while-finding");
    let page = file_info(&streamed_page(&tmp.path, "page.html", 1)).unwrap();
    let store = PageMediaStore::new();
    let hooks = PageFileHooks::default();

    let watch = store.watch();
    store.forget(MediaOwnerKey::Device("phone".to_owned()));
    let phone = tokens_of(
        &file_response_with_hooks(
            &page,
            false,
            true,
            Some(&owner(Some("10.0.0.2"), Some("phone"))),
            None,
            Some(&watch),
            None,
            false,
            &store,
            &hooks,
        )
        .body
        .into_text()
        .unwrap(),
    )[0]
    .clone();
    assert!(
        store
            .response(&phone, Some("10.0.0.2"), None, now_ms(), &hooks)
            .is_none()
    );
    watch.done();

    let later = tokens_of(
        &file_response_with_hooks(
            &page,
            false,
            true,
            Some(&owner(Some("10.0.0.2"), Some("phone"))),
            None,
            None,
            None,
            false,
            &store,
            &hooks,
        )
        .body
        .into_text()
        .unwrap(),
    )[0]
    .clone();
    assert!(plays(&store, &later, Some("10.0.0.2"), now_ms()));
}

// 16. Original: "refuses a page's media once the file is written over in place"
#[test]
fn refuses_pages_media_once_file_is_written_over_in_place() {
    let tmp = TempDir::new("herdr-file-view-inplace");
    let page = file_info(&streamed_page(&tmp.path, "page.html", 1)).unwrap();
    let clip = tmp.join("clip-0.mp4");
    let store = PageMediaStore::new();
    let hooks = PageFileHooks::default();

    let old_time = UNIX_EPOCH
        + Duration::from_secs(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                - 60,
        );
    File::options()
        .write(true)
        .open(&clip)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    let touched = tokens_of(
        &file_response_with_hooks(
            &page,
            false,
            true,
            Some(&owner(Some("10.0.0.2"), None)),
            None,
            None,
            None,
            false,
            &store,
            &hooks,
        )
        .body
        .into_text()
        .unwrap(),
    )[0]
    .clone();
    let grown = tokens_of(
        &file_response_with_hooks(
            &page,
            false,
            true,
            Some(&owner(Some("10.0.0.2"), None)),
            None,
            None,
            None,
            false,
            &store,
            &hooks,
        )
        .body
        .into_text()
        .unwrap(),
    )[0]
    .clone();

    // Grow in place, restore mtime
    {
        use std::io::Write;
        let mut f = OpenOptions::new().append(true).open(&clip).unwrap();
        f.write_all(b"more").unwrap();
        f.set_modified(old_time).unwrap();
    }
    assert!(
        store
            .response(&grown, Some("10.0.0.2"), None, now_ms(), &hooks)
            .is_none()
    );

    // Rewritten at same size, mtime changed
    let rewritten = tokens_of(
        &file_response_with_hooks(
            &page,
            false,
            true,
            Some(&owner(Some("10.0.0.2"), None)),
            None,
            None,
            None,
            false,
            &store,
            &hooks,
        )
        .body
        .into_text()
        .unwrap(),
    )[0]
    .clone();
    assert!(plays(&store, &rewritten, Some("10.0.0.2"), now_ms()));
    let newer = old_time + Duration::from_secs(5);
    File::options()
        .write(true)
        .open(&clip)
        .unwrap()
        .set_modified(newer)
        .unwrap();
    assert!(
        store
            .response(&rewritten, Some("10.0.0.2"), None, now_ms(), &hooks)
            .is_none()
    );
    assert!(
        store
            .response(&touched, Some("10.0.0.2"), None, now_ms(), &hooks)
            .is_none()
    );
}

use std::fs::File;

// 17. Original: "streams at most so many files from one render"
#[test]
fn streams_at_most_page_media_per_render_files() {
    let tmp = TempDir::new("herdr-file-view-cap");
    let page = streamed_page(&tmp.path, "page.html", PAGE_MEDIA_PER_RENDER + 1);
    let store = PageMediaStore::new();
    let html = file_response_with_hooks(
        &file_info(&page).unwrap(),
        false,
        true,
        Some(&owner(Some("10.0.0.2"), None)),
        None,
        None,
        None,
        false,
        &store,
        &PageFileHooks::default(),
    )
    .body
    .into_text()
    .unwrap();
    assert_eq!(tokens_of(&html).len(), PAGE_MEDIA_PER_RENDER);
    assert!(html.contains(&format!(
        r#"<video id="v{PAGE_MEDIA_PER_RENDER}" src="clip-{PAGE_MEDIA_PER_RENDER}.mp4">"#
    )));
}

// 18. Original: "allows media only from the host the browser asked by"
#[test]
fn allows_media_only_from_host_browser_asked_by() {
    assert_eq!(
        page_media_source(Some("127.0.0.1:7317"), false, None).as_deref(),
        Some("http://127.0.0.1:7317/api/fs/page-media/")
    );
    assert_eq!(
        page_media_source(Some("pc.tailnet.ts.net"), true, None).as_deref(),
        Some("https://pc.tailnet.ts.net/api/fs/page-media/")
    );
    assert_eq!(
        page_media_source(Some("[::1]:7317"), false, None).as_deref(),
        Some("http://[::1]:7317/api/fs/page-media/")
    );
    for host in [
        None,
        Some(""),
        Some("a b"),
        Some("evil; script-src *"),
        Some("host/path"),
        Some("host:7317 'unsafe-inline'"),
        Some("host,other"),
    ] {
        assert_eq!(page_media_source(host, false, None), None);
    }
    assert_eq!(
        page_media_source(Some("127.0.0.1:7317"), true, Some("pc.example.ts.net")).as_deref(),
        Some("https://pc.example.ts.net/api/fs/page-media/")
    );
    assert_eq!(
        page_media_source(
            Some("127.0.0.1:7317"),
            true,
            Some("pc.example.ts.net, inner.proxy")
        )
        .as_deref(),
        Some("https://pc.example.ts.net/api/fs/page-media/")
    );
    assert_eq!(
        page_media_source(Some("127.0.0.1:7317"), true, Some("evil; script-src *")),
        None
    );
}

// 19. Original: "resolves a page's URLs once each, and only so many"
#[test]
fn resolves_pages_urls_once_each_and_only_so_many() {
    let tmp = TempDir::new("herdr-file-view-refs");
    let png = BASE64_STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==")
        .unwrap();
    fs::write(tmp.join("a.png"), &png).unwrap();
    let many: String = (0..1_000)
        .map(|i| format!(r#"<img src="missing-{i}.png">"#))
        .collect();
    let same_path = tmp.join("same.html");
    let many_path = tmp.join("many.html");
    fs::write(
        &same_path,
        format!(
            "{}{}",
            r#"<img src="missing.png">"#.repeat(5_000),
            r#"<img id="last" src="a.png">"#
        ),
    )
    .unwrap();
    fs::write(&many_path, format!(r#"{many}<img id="last" src="a.png">"#)).unwrap();

    let store = PageMediaStore::new();
    let hooks = PageFileHooks::default();
    let started = Instant::now();
    let same_html = file_response_with_hooks(
        &file_info(same_path.to_str().unwrap()).unwrap(),
        false,
        true,
        None,
        None,
        None,
        None,
        false,
        &store,
        &hooks,
    )
    .body
    .into_text()
    .unwrap();
    assert!(same_html.contains(r#"<img id="last" src="data:image/png;base64,"#));
    assert!(started.elapsed() < Duration::from_secs(2));

    let many_html = file_response_with_hooks(
        &file_info(many_path.to_str().unwrap()).unwrap(),
        false,
        true,
        None,
        None,
        None,
        None,
        false,
        &store,
        &hooks,
    )
    .body
    .into_text()
    .unwrap();
    assert!(many_html.contains(r#"<img id="last" src="a.png">"#));
}

// 20. Original: "refuses another site's page loading a file, but not a navigation or this app"
#[test]
fn refuses_another_sites_page_loading_file_but_not_navigation_or_this_app() {
    assert!(cross_site_file_read(Some("cross-site"), Some("no-cors")));
    assert!(cross_site_file_read(Some("same-site"), Some("cors")));
    assert!(!cross_site_file_read(Some("cross-site"), Some("navigate")));
    assert!(!cross_site_file_read(Some("same-origin"), Some("no-cors")));
    assert!(!cross_site_file_read(Some("none"), Some("navigate")));
    assert!(!cross_site_file_read(None, None));
}
