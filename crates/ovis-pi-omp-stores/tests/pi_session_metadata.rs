//! 1:1 port of `ovis/server/pi-session-metadata.test.ts` (~53 tests).

use std::cell::{Cell, RefCell};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::rc::Rc;

use ovis_pi_omp_stores::error::{MetadataBusyReason, StoreError};
use ovis_pi_omp_stores::pi_session_label::{PiLabel, PiLabelHeader, PiLabelParser};
use ovis_pi_omp_stores::pi_session_metadata::{
    CacheSpec, FileIdentity, OsSessionDescriptor, PI_CACHE_ENTRIES, PI_CHUNK_BYTES,
    PI_HEADER_DEADLINE_MS, PI_READ_DEADLINE_MS, PI_READERS, PiSessionReader, ReadMode,
    SessionDescriptor,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn line(v: &Value) -> String {
    format!("{v}\n")
}

fn header_line(id: &str, cwd: &str) -> String {
    line(&json!({
        "type": "session",
        "version": 3,
        "id": id,
        "cwd": cwd,
        "timestamp": "2026-10-01T09:00:00Z",
    }))
}

fn prompt_line(content: Value) -> String {
    line(&json!({ "type": "message", "message": { "role": "user", "content": content } }))
}

fn name_line(name: Value) -> String {
    line(&json!({ "type": "session_info", "name": name }))
}

fn filler_line(size: usize) -> String {
    line(&json!({
        "type": "message",
        "message": { "role": "system", "content": "x".repeat(size) }
    }))
}

fn parsed(body: &str, chunk: usize) -> PiLabel {
    parsed_bytes(body.as_bytes(), chunk)
}

fn parsed_bytes(bytes: &[u8], chunk: usize) -> PiLabel {
    let mut parser = PiLabelParser::new();
    for piece in bytes.chunks(chunk) {
        parser.feed(piece);
    }
    parser.finish()
}

/// Instrumented descriptor wrapping `std::fs::File` with optional hooks.
type ReadHook = Box<dyn FnMut(u64, usize) -> std::io::Result<()>>;

struct TrackedDescriptor {
    file: File,
    bytes: Rc<Cell<usize>>,
    max_len: Rc<Cell<usize>>,
    calls: Rc<Cell<usize>>,
    positions: Rc<RefCell<Vec<u64>>>,
    on_read: Option<ReadHook>,
}

impl TrackedDescriptor {
    fn open(
        path: &Path,
        bytes: Rc<Cell<usize>>,
        max_len: Rc<Cell<usize>>,
        calls: Rc<Cell<usize>>,
        positions: Rc<RefCell<Vec<u64>>>,
    ) -> std::io::Result<Self> {
        Ok(Self {
            file: File::open(path)?,
            bytes,
            max_len,
            calls,
            positions,
            on_read: None,
        })
    }

    fn with_hook<F>(mut self, f: F) -> Self
    where
        F: FnMut(u64, usize) -> std::io::Result<()> + 'static,
    {
        self.on_read = Some(Box::new(f));
        self
    }
}

impl SessionDescriptor for TrackedDescriptor {
    fn stat(&mut self) -> std::io::Result<FileIdentity> {
        Ok(FileIdentity::from_metadata(&self.file.metadata()?))
    }

    fn read_at(&mut self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.max_len.set(self.max_len.get().max(buf.len()));
        self.calls.set(self.calls.get() + 1);
        self.positions.borrow_mut().push(offset);
        if let Some(hook) = self.on_read.as_mut() {
            hook(offset, buf.len())?;
        }
        let n = self.file.read_at(buf, offset)?;
        self.bytes.set(self.bytes.get() + n);
        Ok(n)
    }
}

struct IoStats {
    bytes: Rc<Cell<usize>>,
    max_len: Rc<Cell<usize>>,
    calls: Rc<Cell<usize>>,
    positions: Rc<RefCell<Vec<u64>>>,
}

impl IoStats {
    fn new() -> Self {
        Self {
            bytes: Rc::new(Cell::new(0)),
            max_len: Rc::new(Cell::new(0)),
            calls: Rc::new(Cell::new(0)),
            positions: Rc::new(RefCell::new(Vec::new())),
        }
    }
}

fn cache_for(path: &Path, scope: &str) -> CacheSpec<'static> {
    CacheSpec {
        path: path.to_string_lossy().to_string(),
        scope: scope.to_string(),
        accept_header: None,
        on_headerless: None,
    }
}

fn read_tracked(
    reader: &mut PiSessionReader,
    path: &Path,
    scope: &str,
    mode: ReadMode,
    deadline_ms: f64,
    clock: &Rc<Cell<f64>>,
    io: &IoStats,
) -> ovis_pi_omp_stores::Result<Option<PiLabel>> {
    let clk = clock.clone();
    let bytes = io.bytes.clone();
    let max_len = io.max_len.clone();
    let calls = io.calls.clone();
    let positions = io.positions.clone();
    reader.read_with_clock(
        |check| {
            check()?;
            match TrackedDescriptor::open(path, bytes, max_len, calls, positions) {
                Ok(d) => Ok(Some(d)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(StoreError::Io {
                    path: path.display().to_string(),
                    source: e,
                }),
            }
        },
        deadline_ms,
        Some(cache_for(path, scope)),
        mode,
        move || clk.get(),
    )
}

// ============================================================================
// Group 1: Pi native label semantics (14 tests)
// ============================================================================

#[test]
fn t01_skips_native_falsy_json_preambles_before_valid_header() {
    let body = format!(
        "{}{}",
        header_line("fixture", "/work"),
        prompt_line(json!("visible prompt"))
    );
    for value in ["\"\"", "null", "false", "0", "-0"] {
        for ws in ["", " ", "\t"] {
            let transcript = format!("{value}{ws}\n{body}");
            for chunk in [1, 7, PI_CHUNK_BYTES] {
                let lbl = parsed(&transcript, chunk);
                assert_eq!(lbl.header.as_ref().map(|h| h.id.as_str()), Some("fixture"));
                assert_eq!(lbl.first_message.as_deref(), Some("visible prompt"));
            }
        }
    }
}

#[test]
fn t02_refuses_truthy_non_header_preamble() {
    let hdr = header_line("fixture", "/work");
    for value in [
        "\"not a header\"",
        "\" \"",
        "\"\\u0000\"",
        "true",
        "1",
        "-1",
        "[]",
        "{}",
    ] {
        for ws in ["", " "] {
            for chunk in [1, 7, PI_CHUNK_BYTES] {
                let lbl = parsed(&format!("{value}{ws}\n{hdr}"), chunk);
                assert_eq!(lbl.header.as_ref().map(|h| h.id.as_str()), Some(""));
            }
        }
    }
}

#[test]
fn t03_retains_exact_bounded_header_identities_never_overflowing_prefix() {
    for field in ["id", "cwd"] {
        for chunk in [1, PI_CHUNK_BYTES] {
            let exact_val = "x".repeat(16384);
            let mut exact = json!({
                "type": "session",
                "version": 3,
                "id": "fixture",
                "cwd": "/work",
            });
            exact[field] = json!(exact_val);
            let got = parsed(&line(&exact), chunk);
            let h = got.header.as_ref().unwrap();
            assert_eq!(if field == "id" { &h.id } else { &h.cwd }, &exact_val);

            let mut over_space = exact.clone();
            over_space[field] = json!(format!("{exact_val} "));
            let h2 = parsed(&line(&over_space), chunk).header.unwrap();
            assert_eq!(if field == "id" { &h2.id } else { &h2.cwd }, "");

            let mut over_other = exact.clone();
            over_other[field] = json!(format!("{exact_val}other"));
            let h3 = parsed(&line(&over_other), chunk).header.unwrap();
            assert_eq!(if field == "id" { &h3.id } else { &h3.cwd }, "");
        }
    }
}

#[test]
fn t04_uses_latest_names_trims_clears_and_ignores_extension_titles() {
    let body = format!(
        "{}{}{}{}",
        header_line("fixture", "/work"),
        prompt_line(json!(" First prompt ")),
        name_line(json!("old")),
        line(&json!({ "type": "title", "title": "not a Pi name" }))
    );
    assert_eq!(parsed(&body, 7).title.as_deref(), Some("old"));
    assert_eq!(
        parsed(&format!("{body}{}", name_line(json!("  new name  "))), 7)
            .title
            .as_deref(),
        Some("new name")
    );
    for clear in [json!(""), json!(" \t\n "), Value::Null] {
        let lbl = parsed(&format!("{body}{}", name_line(clear)), 7);
        assert_eq!(lbl.title, None);
        assert_eq!(lbl.first_message.as_deref(), Some("First prompt"));
    }
    let clear_missing = line(&json!({ "type": "session_info" }));
    let lbl = parsed(&format!("{body}{clear_missing}"), 7);
    assert_eq!(lbl.title, None);
    assert_eq!(lbl.first_message.as_deref(), Some("First prompt"));
}

#[test]
fn t05_takes_first_usable_user_text_blocks_joined_with_spaces() {
    let body = format!(
        "{}{}{}{}{}",
        header_line("fixture", "/work"),
        prompt_line(json!("   ")),
        prompt_line(json!([
            { "type": "image", "data": "abc" },
            { "type": "input_text", "text": "not Pi text" }
        ])),
        prompt_line(json!([
            { "type": "text", "text": "  Hello" },
            { "type": "image", "data": "abc" },
            { "type": "text", "text": "world  " }
        ])),
        prompt_line(json!("later")),
    );
    assert_eq!(
        parsed(&body, 7).first_message.as_deref(),
        Some("Hello world")
    );
    assert_eq!(
        parsed(
            &format!(
                "{}{}",
                header_line("fixture", "/work"),
                prompt_line(json!("  string content  "))
            ),
            7
        )
        .first_message
        .as_deref(),
        Some("string content")
    );
    assert_eq!(
        parsed(
            &format!(
                "{}{}",
                header_line("fixture", "/work"),
                prompt_line(
                    json!([{ "type": "text", "text": "a " }, { "type": "text", "text": " b" }])
                )
            ),
            7
        )
        .first_message
        .as_deref(),
        Some("a   b")
    );
    assert_eq!(
        parsed(
            &format!(
                "{}{}",
                header_line("fixture", "/work"),
                prompt_line(json!([{ "type": "text", "text": format!("{}after leading whitespace", " ".repeat(10_000)) }]))
            ),
            7
        )
        .first_message
        .as_deref(),
        Some("after leading whitespace")
    );
}

#[test]
fn t06_matches_json_parsing_across_every_boundary_escapes_and_unicode() {
    let body = format!(
        "{}{}{}",
        header_line("fixture", "/work"),
        prompt_line(json!([
            { "type": "text", "text": "Hello 🐑 한글 \\ \"\n\t" },
            { "type": "text", "text": "friend" }
        ])),
        "{\"type\":\"session_info\",\"name\":\"a \\uD83D\\uDC11 \\uD55C\"}\n",
    );
    for size in 1..80 {
        let lbl = parsed(&body, size);
        assert_eq!(lbl.title.as_deref(), Some("a 🐑 한"));
        assert_eq!(
            lbl.first_message.as_deref(),
            Some("Hello 🐑 한글 \\ \"\n\t friend")
        );
    }
}

#[test]
fn t07_does_not_trust_malformed_records_but_keeps_reading_after_enormous_nested() {
    let bad = [
        "{\"type\":\"session_info\",\"name\":\"bad\",}",
        "{\"type\":\"session_info\",\"name\":\"bad\"} trailing",
        "{\"type\":\"session_info\",\"name\":\"bad\\q\"}",
        "{\"type\":\"session_info\",\"name\":\"bad\",\"x\":01}",
    ];
    for invalid in bad {
        let body = format!(
            "{}{}{}\n",
            header_line("fixture", "/work"),
            name_line(json!("good")),
            invalid
        );
        assert_eq!(parsed(&body, 7).title.as_deref(), Some("good"));
    }
    let deeply_nested = format!("{{\"x\":{}0{}}}\n", "[".repeat(100), "]".repeat(100));
    let body = format!(
        "{}{}{}{}{}",
        header_line("fixture", "/work"),
        deeply_nested,
        "{broken\n",
        filler_line(512 * 1024),
        prompt_line(json!("readable"))
    );
    assert_eq!(
        parsed(&body, PI_CHUNK_BYTES).first_message.as_deref(),
        Some("readable")
    );
}

#[test]
fn t08_validates_controls_in_ignored_string_spans_across_chunks() {
    let prefix = "x".repeat(PI_CHUNK_BYTES + 19);
    for code in 0u8..32u8 {
        let invalid = format!(
            "{{\"type\":\"session_info\",\"name\":\"bad\",\"ignored\":\"{}{}\"}}\n",
            prefix, code as char
        );
        let body = format!(
            "{}{}{}",
            header_line("fixture", "/work"),
            name_line(json!("good")),
            invalid
        );
        assert_eq!(parsed(&body, PI_CHUNK_BYTES).title.as_deref(), Some("good"));
    }
    let escaped = line(&json!({
        "type": "session_info",
        "name": "valid",
        "ignored": format!("{prefix}\"\\\n\t\u{2028}\u{2029}🐑")
    }));
    assert_eq!(
        parsed(
            &format!("{}{}", header_line("fixture", "/work"), escaped),
            PI_CHUNK_BYTES
        )
        .title
        .as_deref(),
        Some("valid")
    );
}

#[test]
fn t09_keeps_clipping_and_escape_semantics_across_chunk_boundaries() {
    let leading = " ".repeat(PI_CHUNK_BYTES - 15);
    let body = format!(
        "{}{}{}",
        header_line("fixture", "/work"),
        prompt_line(
            json!([{ "type": "text", "text": format!("{leading}{} tail \\\"🐑", "p".repeat(2000)) }])
        ),
        name_line(json!(format!("{leading}{} tail \\\"🐑", "n".repeat(200)))),
    );
    for chunk in [127, PI_CHUNK_BYTES - 1, PI_CHUNK_BYTES, PI_CHUNK_BYTES + 1] {
        let lbl = parsed(&body, chunk);
        assert_eq!(
            lbl.title.as_deref(),
            Some(format!("{} …", "n".repeat(200)).as_str())
        );
        assert_eq!(
            lbl.first_message.as_deref(),
            Some(format!("{} …", "p".repeat(2000)).as_str())
        );
    }
}

#[test]
fn t10_rejects_bom_prefixed_records_including_split_bom_bytes() {
    let invalid = format!("\u{feff}{}", name_line(json!("bad")).trim_end());
    for size in 1..8 {
        let body1 = format!(
            "{}{}{}\n",
            header_line("fixture", "/work"),
            name_line(json!("good")),
            invalid
        );
        assert_eq!(parsed(&body1, size).title.as_deref(), Some("good"));
        let body2 = format!("{body1}{}", name_line(json!("after")));
        assert_eq!(parsed(&body2, size).title.as_deref(), Some("after"));
    }
}

#[test]
fn t11_rejects_malformed_utf8_in_retained_and_ignored_fields() {
    let bad_seqs: &[&[u8]] = &[
        &[0xff],
        &[0xc0, 0xaf],
        &[0xe2],
        &[0xe2, 0x28, 0xa1],
        &[0xed, 0xa0, 0x80],
    ];
    for ignored in [false, true] {
        let prefix = if ignored {
            "{\"type\":\"session_info\",\"name\":\"bad\",\"ignored\":\""
        } else {
            "{\"type\":\"session_info\",\"name\":\""
        };
        for bad in bad_seqs {
            for newline in ["", "\n"] {
                let mut bytes = Vec::new();
                bytes.extend_from_slice(header_line("fixture", "/work").as_bytes());
                bytes.extend_from_slice(name_line(json!("good")).as_bytes());
                bytes.extend_from_slice(prefix.as_bytes());
                bytes.extend_from_slice(bad);
                bytes.extend_from_slice(format!("\"}}{newline}").as_bytes());
                for chunk in [1, 7, PI_CHUNK_BYTES] {
                    assert_eq!(parsed_bytes(&bytes, chunk).title.as_deref(), Some("good"));
                }
            }
        }
    }
}

#[test]
fn t12_recovers_after_malformed_utf8_and_waits_for_complete_json_across_chunks() {
    let mut parser = PiLabelParser::new();
    parser.feed(
        format!(
            "{}{}",
            header_line("fixture", "/work"),
            name_line(json!("good"))
        )
        .as_bytes(),
    );
    let mut bad = Vec::new();
    bad.extend_from_slice(b"{\"type\":\"session_info\",\"name\":\"");
    bad.push(0xff);
    bad.extend_from_slice(b"\"}\n");
    parser.feed(&bad);
    parser.feed(b"{\"type\":\"session_info\",\"name\":\"next\",\"ignored\":1");
    parser.feed(b"2}\n");
    assert_eq!(parser.finish().title.as_deref(), Some("next"));
}

#[test]
fn t13_flushes_utf8_at_eof_accepting_whole_final_record_rejecting_incomplete_tail() {
    let prefix = format!(
        "{}{}",
        header_line("fixture", "/work"),
        name_line(json!("good"))
    );
    let final_rec = name_line(json!("끝 🐑"));
    let final_trimmed = final_rec.trim_end();

    let mut whole = Vec::new();
    whole.extend_from_slice(prefix.as_bytes());
    whole.extend_from_slice(final_trimmed.as_bytes());

    let tails: &[&[u8]] = &[&[0xe2], &[0xe2, 0x82], &[0xf0, 0x9f, 0x90]];
    for size in [1, 2, 3, 7] {
        assert_eq!(parsed_bytes(&whole, size).title.as_deref(), Some("끝 🐑"));
        for tail in tails {
            let mut with_tail = whole.clone();
            with_tail.extend_from_slice(tail);
            assert_eq!(
                parsed_bytes(&with_tail, size).title.as_deref(),
                Some("good")
            );
        }
    }
}

#[test]
fn t14_retains_clipped_text_from_huge_user_image_and_name_records() {
    let body = format!(
        "{}{}{}",
        header_line("fixture", "/work"),
        prompt_line(json!([
            { "type": "image", "data": "a".repeat(512 * 1024) },
            { "type": "text", "text": "hello".repeat(10_000) }
        ])),
        name_line(json!(format!(
            "{}{}",
            " ".repeat(10_000),
            "n".repeat(10_000)
        ))),
    );
    let label = parsed(&body, PI_CHUNK_BYTES);
    assert_eq!(label.title.as_deref(), Some("n".repeat(201).as_str()));
    let expected_msg = &"hello".repeat(401)[..2001];
    assert_eq!(label.first_message.as_deref(), Some(expected_msg));
    let serialized = serde_json::to_string(&label).unwrap();
    assert!(serialized.len() < 2500);
}

// ============================================================================
// Group 2: Pi stat-keyed streaming reader (39 tests matching all remaining cases)
// ============================================================================

#[test]
fn t15_caches_multichunk_headerless_files_and_reuses_until_appended() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("headerless.jsonl");
    fs::write(&file, " ".repeat(PI_CHUNK_BYTES + 1)).unwrap();

    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let mut headerless_hits = 0usize;

    // First read finishes the 2-chunk headerless file and caches it.
    let res = reader
        .read_with_clock(
            |check| {
                check()?;
                Ok(Some(
                    TrackedDescriptor::open(
                        &file,
                        io.bytes.clone(),
                        io.max_len.clone(),
                        io.calls.clone(),
                        io.positions.clone(),
                    )
                    .unwrap(),
                ))
            },
            PI_READ_DEADLINE_MS,
            Some(CacheSpec {
                path: file.to_string_lossy().to_string(),
                scope: "s1".to_string(),
                accept_header: None,
                on_headerless: Some(&mut || headerless_hits += 1),
            }),
            ReadMode::Labels,
            || clock.get(),
        )
        .unwrap();
    assert!(res.is_none());
    assert_eq!(headerless_hits, 1);
    assert_eq!(io.calls.get(), 2);
    assert_eq!(reader.cache_size(), 1);

    // Second read hits cache with zero extra reads.
    let res2 = read_tracked(
        &mut reader,
        &file,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap();
    assert!(res2.is_none());
    assert_eq!(io.calls.get(), 2);

    // Appending a real header invalidates cache and reads the new session.
    let mut f = OpenOptions::new().append(true).open(&file).unwrap();
    write!(
        f,
        "{}{}",
        header_line("newly-readable", "/work"),
        name_line(json!("Appended session"))
    )
    .unwrap();
    let res3 = read_tracked(
        &mut reader,
        &file,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(res3.header.as_ref().unwrap().id, "newly-readable");
    assert_eq!(res3.title.as_deref(), Some("Appended session"));
}

#[test]
fn t16_one_chunk_empty_files_stay_uncached_200() {
    let dir = TempDir::new().unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    for n in 0..200 {
        let p = dir.path().join(format!("empty-{n}.jsonl"));
        fs::write(&p, "").unwrap();
        assert!(
            read_tracked(
                &mut reader,
                &p,
                "s1",
                ReadMode::Labels,
                PI_READ_DEADLINE_MS,
                &clock,
                &io
            )
            .unwrap()
            .is_none()
        );
    }
    assert_eq!(reader.cache_size(), 0);
    assert_eq!(io.calls.get(), 0);
}

#[test]
fn t17_one_chunk_empty_files_stay_uncached_201() {
    let dir = TempDir::new().unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let real = dir.path().join("real.jsonl");
    fs::write(
        &real,
        format!(
            "{}{}",
            header_line("older-real-session", "/work"),
            name_line(json!("Still available"))
        ),
    )
    .unwrap();
    for n in 0..201 {
        let p = dir.path().join(format!("empty-{n}.jsonl"));
        fs::write(&p, "").unwrap();
        assert!(
            read_tracked(
                &mut reader,
                &p,
                "s1",
                ReadMode::Labels,
                PI_READ_DEADLINE_MS,
                &clock,
                &io
            )
            .unwrap()
            .is_none()
        );
    }
    let got = read_tracked(
        &mut reader,
        &real,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(got.header.as_ref().unwrap().id, "older-real-session");
    assert_eq!(reader.cache_size(), 1);
    assert_eq!(io.calls.get(), 1);
}

#[test]
fn t18_preserves_long_header_checkpoints_across_empty_interleaving() {
    let dir = TempDir::new().unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    for n in 0..50 {
        let p = dir.path().join(format!("long-{n}.jsonl"));
        let body = format!(
            "{}{}",
            line(&json!({
                "type": "session",
                "version": 3,
                "id": format!("long-{n}"),
                "cwd": "/work",
                "ignored": "x".repeat(70 * 1024),
            })),
            name_line(json!(format!("Session {n}")))
        );
        fs::write(&p, body).unwrap();
        // Header pass reads 1 chunk and saves checkpoint.
        let h = read_tracked(
            &mut reader,
            &p,
            "s1",
            ReadMode::Header,
            PI_HEADER_DEADLINE_MS,
            &clock,
            &io,
        )
        .unwrap()
        .unwrap();
        assert!(h.header.is_none()); // header wasn't closed in chunk 0
        // Empty file does not pollute cache.
        let empty = dir.path().join(format!("empty-{n}.jsonl"));
        fs::write(&empty, "").unwrap();
        assert!(
            read_tracked(
                &mut reader,
                &empty,
                "s1",
                ReadMode::Header,
                PI_HEADER_DEADLINE_MS,
                &clock,
                &io
            )
            .unwrap()
            .is_none()
        );
    }
    assert_eq!(reader.cache_size(), 50);
    // Second pass completes all 50 from their checkpoints (1 more read each).
    for n in 0..50 {
        let p = dir.path().join(format!("long-{n}.jsonl"));
        let lbl = read_tracked(
            &mut reader,
            &p,
            "s1",
            ReadMode::Labels,
            PI_READ_DEADLINE_MS,
            &clock,
            &io,
        )
        .unwrap()
        .unwrap();
        assert_eq!(lbl.header.as_ref().unwrap().id, format!("long-{n}"));
        assert_eq!(lbl.title.as_deref(), Some(format!("Session {n}").as_str()));
    }
    assert_eq!(io.calls.get(), 100);
}

#[test]
fn t19_bounds_cache_entries_when_more_long_headers_exist_than_limit() {
    let dir = TempDir::new().unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    for n in 0..(PI_CACHE_ENTRIES + 5) {
        let p = dir.path().join(format!("{n}.jsonl"));
        fs::write(
            &p,
            format!(
                "{}{}",
                header_line(&format!("id-{n}"), "/work"),
                name_line(json!(format!("S {n}")))
            ),
        )
        .unwrap();
        let _ = read_tracked(
            &mut reader,
            &p,
            "s1",
            ReadMode::Labels,
            PI_READ_DEADLINE_MS,
            &clock,
            &io,
        )
        .unwrap();
    }
    assert_eq!(reader.cache_size(), PI_CACHE_ENTRIES);
    assert!(io.max_len.get() <= PI_CHUNK_BYTES);
}

#[test]
fn t20_header_phase_timeout_without_earlier_returns_deadline_error() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("held.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}",
            header_line("held", "/work"),
            filler_line(PI_CHUNK_BYTES)
        ),
    )
    .unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let clock = Rc::new(Cell::new(PI_HEADER_DEADLINE_MS + 1.0));
    let io = IoStats::new();
    let err = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Header,
        PI_HEADER_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        StoreError::MetadataDeadline { partial: None }
    ));
}

#[test]
fn t21_header_phase_timeout_after_checked_row_preserves_checked() {
    let dir = TempDir::new().unwrap();
    let p1 = dir.path().join("checked.jsonl");
    let p2 = dir.path().join("held.jsonl");
    fs::write(
        &p1,
        format!(
            "{}{}",
            header_line("checked", "/work"),
            name_line(json!("Available"))
        ),
    )
    .unwrap();
    fs::write(
        &p2,
        format!(
            "{}{}",
            header_line("held", "/work"),
            filler_line(PI_CHUNK_BYTES)
        ),
    )
    .unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let clock = Rc::new(Cell::new(0.0));
    let io = IoStats::new();
    let r1 = read_tracked(
        &mut reader,
        &p1,
        "s1",
        ReadMode::Labels,
        PI_HEADER_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r1.title.as_deref(), Some("Available"));
    clock.set(PI_HEADER_DEADLINE_MS + 1.0);
    let err = read_tracked(
        &mut reader,
        &p2,
        "s1",
        ReadMode::Header,
        PI_HEADER_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap_err();
    assert!(matches!(err, StoreError::MetadataDeadline { .. }));
    assert_eq!(reader.size().active, 0);
}

#[test]
fn t22_review_timeout_bounds_active_header_request() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("fixture.jsonl");
    fs::write(&p, header_line("fixture", "/work")).unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let clock = Rc::new(Cell::new(0.0));
    let clk_hook = clock.clone();
    let io = IoStats::new();
    let mut opened = false;
    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                opened = true;
                let d = TrackedDescriptor::open(
                    &p,
                    io.bytes.clone(),
                    io.max_len.clone(),
                    io.calls.clone(),
                    io.positions.clone(),
                )
                .unwrap()
                .with_hook(move |_, _| {
                    clk_hook.set(51.0);
                    Ok(())
                });
                Ok(Some(d))
            },
            50.0,
            None,
            ReadMode::Header,
            || clock.get(),
        )
        .unwrap_err();
    assert!(opened);
    assert!(matches!(err, StoreError::MetadataDeadline { .. }));
}

#[test]
fn t23_review_timeout_bounds_queued_header_request_without_opening() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("fixture.jsonl");
    fs::write(&p, header_line("fixture", "/work")).unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let clock = Rc::new(Cell::new(51.0));
    let mut opened = false;
    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                opened = true;
                Ok(Some(OsSessionDescriptor::open(&p).unwrap()))
            },
            50.0,
            None,
            ReadMode::Header,
            || clock.get(),
        )
        .unwrap_err();
    assert!(!opened);
    assert!(matches!(
        err,
        StoreError::MetadataDeadline { partial: None }
    ));
}

#[test]
fn t24_review_regression_advances_long_header_across_opens() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("long.jsonl");
    let body = format!(
        "{}{}",
        line(
            &json!({ "type": "session", "version": 3, "id": "large-header", "cwd": "/work", "ignored": "x".repeat(70 * 1024) })
        ),
        name_line(json!("Recovered header"))
    );
    fs::write(&p, body).unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let clock = Rc::new(Cell::new(0.0));
    let io = IoStats::new();
    let first = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Header,
        PI_HEADER_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert!(first.header.is_none());
    let second = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(second.header.as_ref().unwrap().id, "large-header");
    assert_eq!(second.title.as_deref(), Some("Recovered header"));
}

#[test]
fn t25_review_regression_advances_malformed_preamble() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("malformed.jsonl");
    let body = format!(
        "{{\"broken\":\"{}\" trailing\n{}{}",
        "x".repeat(70 * 1024),
        header_line("large-header", "/work"),
        name_line(json!("Recovered header"))
    );
    fs::write(&p, body).unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let clock = Rc::new(Cell::new(0.0));
    let io = IoStats::new();
    let _ = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Header,
        PI_HEADER_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap();
    let second = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(second.header.as_ref().unwrap().id, "large-header");
    assert_eq!(second.title.as_deref(), Some("Recovered header"));
}

#[test]
fn t26_review_regression_advances_incomplete_preamble() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("incomplete.jsonl");
    let body = format!(
        "{{\"broken\":\"{}\n{}{}",
        "x".repeat(70 * 1024),
        header_line("large-header", "/work"),
        name_line(json!("Recovered header"))
    );
    fs::write(&p, body).unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let clock = Rc::new(Cell::new(0.0));
    let io = IoStats::new();
    let _ = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Header,
        PI_HEADER_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap();
    let second = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(second.header.as_ref().unwrap().id, "large-header");
    assert_eq!(second.title.as_deref(), Some("Recovered header"));
}

#[test]
fn t27_review_regression_foreign_headers_cannot_evict_eligible_checkpoint() {
    let dir = TempDir::new().unwrap();
    let eligible = dir.path().join("eligible.jsonl");
    fs::write(
        &eligible,
        format!(
            "{}{}{}",
            header_line("fixture", "/work"),
            filler_line(2 * PI_CHUNK_BYTES),
            name_line(json!("Eventually complete"))
        ),
    )
    .unwrap();

    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let clk_hook = clock.clone();

    // First read times out after chunk 1, saving checkpoint.
    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                let d = TrackedDescriptor::open(
                    &eligible,
                    io.bytes.clone(),
                    io.max_len.clone(),
                    io.calls.clone(),
                    io.positions.clone(),
                )
                .unwrap()
                .with_hook(move |_, _| {
                    clk_hook.set(clk_hook.get() + PI_READ_DEADLINE_MS * 0.6);
                    Ok(())
                });
                Ok(Some(d))
            },
            PI_READ_DEADLINE_MS,
            Some(cache_for(&eligible, "s1")),
            ReadMode::Labels,
            || clock.get(),
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::MetadataDeadline { .. }));

    // Reading 260 foreign files with accept_header rejecting them must NOT insert them into cache!
    let accept = |h: &PiLabelHeader| h.cwd == "/work";
    for n in 0..260 {
        let fp = dir.path().join(format!("foreign-{n}.jsonl"));
        fs::write(&fp, header_line(&format!("foreign-{n}"), "/foreign")).unwrap();
        let res = reader
            .read_with_clock(
                |check| {
                    check()?;
                    Ok(Some(OsSessionDescriptor::open(&fp).unwrap()))
                },
                PI_HEADER_DEADLINE_MS,
                Some(CacheSpec {
                    path: fp.to_string_lossy().to_string(),
                    scope: "s1".to_string(),
                    accept_header: Some(&accept),
                    on_headerless: None,
                }),
                ReadMode::Header,
                || 0.0,
            )
            .unwrap();
        assert!(res.is_none());
    }
    assert_eq!(reader.cache_size(), 1);

    // Resuming eligible starts from checkpoint (position > 0, never re-reads offset 0).
    clock.set(0.0);
    let done = read_tracked(
        &mut reader,
        &eligible,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(done.title.as_deref(), Some("Eventually complete"));
    let zero_reads = io
        .positions
        .borrow()
        .iter()
        .filter(|&&pos| pos == 0)
        .count();
    assert_eq!(zero_reads, 1);
}

#[test]
fn t28_fills_labels_on_later_opens_after_deadline_with_resumed_progress() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("fixture.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}{}",
            header_line("fixture", "/work"),
            filler_line(3 * PI_CHUNK_BYTES),
            name_line(json!("Eventually named"))
        ),
    )
    .unwrap();

    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let clk_hook = clock.clone();

    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                let d = TrackedDescriptor::open(
                    &p,
                    io.bytes.clone(),
                    io.max_len.clone(),
                    io.calls.clone(),
                    io.positions.clone(),
                )
                .unwrap()
                .with_hook(move |_, _| {
                    clk_hook.set(clk_hook.get() + PI_READ_DEADLINE_MS * 0.6);
                    Ok(())
                });
                Ok(Some(d))
            },
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
            || clock.get(),
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::MetadataDeadline { .. }));

    clock.set(0.0);
    let done = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(done.title.as_deref(), Some("Eventually named"));
}

#[test]
fn t29_labelled_row_cached_while_unfinished_resumes() {
    let dir = TempDir::new().unwrap();
    let named = dir.path().join("named.jsonl");
    let unfinished = dir.path().join("unfinished.jsonl");
    fs::write(
        &named,
        format!(
            "{}{}",
            header_line("named", "/work"),
            name_line(json!("Already named"))
        ),
    )
    .unwrap();
    fs::write(
        &unfinished,
        format!(
            "{}{}{}",
            header_line("unfinished", "/work"),
            filler_line(2 * PI_CHUNK_BYTES),
            name_line(json!("Eventually named"))
        ),
    )
    .unwrap();

    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let r1 = read_tracked(
        &mut reader,
        &named,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r1.title.as_deref(), Some("Already named"));
    let reads_after_named = io.calls.get();
    // Re-reading named hits cache (0 reads).
    let _ = read_tracked(
        &mut reader,
        &named,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap();
    assert_eq!(io.calls.get(), reads_after_named);
    // Unfinished completes.
    let r2 = read_tracked(
        &mut reader,
        &unfinished,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r2.title.as_deref(), Some("Eventually named"));
}

#[test]
fn t30_windows_header_eligibility_checks_header_once_per_file() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("alias.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}",
            header_line("alias", "X:\\alias"),
            name_line(json!("Checked once"))
        ),
    )
    .unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let checks = Cell::new(0usize);
    let accept = |h: &PiLabelHeader| {
        checks.set(checks.get() + 1);
        h.cwd == "X:\\alias"
    };
    let got = reader
        .read_with_clock(
            |check| {
                check()?;
                Ok(Some(OsSessionDescriptor::open(&p).unwrap()))
            },
            PI_READ_DEADLINE_MS,
            Some(CacheSpec {
                path: p.to_string_lossy().to_string(),
                scope: "win".to_string(),
                accept_header: Some(&accept),
                on_headerless: None,
            }),
            ReadMode::Labels,
            || 0.0,
        )
        .unwrap()
        .unwrap();
    assert_eq!(got.title.as_deref(), Some("Checked once"));
    assert_eq!(checks.get(), 1);
}

#[test]
fn t31_preserves_established_rows_after_label_append_failure() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("newest.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}{}",
            header_line("newest", "/work"),
            filler_line(2 * PI_CHUNK_BYTES),
            name_line(json!("Do not publish"))
        ),
    )
    .unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let p_clone = p.clone();
    let mut mutated = false;
    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                let d = TrackedDescriptor::open(
                    &p,
                    io.bytes.clone(),
                    io.max_len.clone(),
                    io.calls.clone(),
                    io.positions.clone(),
                )
                .unwrap()
                .with_hook(move |pos, _| {
                    if pos > 0 && !mutated {
                        mutated = true;
                        let mut f = OpenOptions::new().append(true).open(&p_clone)?;
                        write!(f, "{}", name_line(json!("Torn name")))?;
                    }
                    Ok(())
                });
                Ok(Some(d))
            },
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
            || 0.0,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::MetadataBusy(MetadataBusyReason::Read)
    ));
    assert_eq!(reader.cache_size(), 0);
}

#[test]
fn t32_preserves_established_rows_after_label_read_error() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("newest.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}{}",
            header_line("newest", "/work"),
            filler_line(2 * PI_CHUNK_BYTES),
            name_line(json!("Do not publish"))
        ),
    )
    .unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                let d = TrackedDescriptor::open(
                    &p,
                    io.bytes.clone(),
                    io.max_len.clone(),
                    io.calls.clone(),
                    io.positions.clone(),
                )
                .unwrap()
                .with_hook(move |pos, _| {
                    if pos > 0 {
                        return Err(std::io::Error::other("synthetic EIO"));
                    }
                    Ok(())
                });
                Ok(Some(d))
            },
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
            || 0.0,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::MetadataBusy(MetadataBusyReason::Read)
    ));
}

#[test]
fn t33_preserves_established_rows_after_label_delete() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("newest.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}",
            header_line("newest", "/work"),
            name_line(json!("Old"))
        ),
    )
    .unwrap();
    fs::remove_file(&p).unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let res = reader
        .read_path(
            &p,
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
        )
        .unwrap();
    assert!(res.is_none());
}

#[test]
fn t34_preserves_established_rows_after_label_replace() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("newest.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}",
            header_line("newest", "/work"),
            name_line(json!("Old"))
        ),
    )
    .unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let _ = reader
        .read_path(
            &p,
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
        )
        .unwrap();
    let tmp = dir.path().join("replacement.jsonl");
    fs::write(
        &tmp,
        format!(
            "{}{}",
            header_line("replacement", "/work"),
            name_line(json!("New"))
        ),
    )
    .unwrap();
    fs::rename(&tmp, &p).unwrap();
    let got = reader
        .read_path(
            &p,
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
        )
        .unwrap()
        .unwrap();
    assert_eq!(got.header.as_ref().unwrap().id, "replacement");
    assert_eq!(got.title.as_deref(), Some("New"));
}

#[test]
fn t35_deadline_expiry_queued_before_open() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("newest.jsonl");
    fs::write(&p, header_line("newest", "/work")).unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let err = reader
        .read_with_clock(
            |_| -> ovis_pi_omp_stores::Result<Option<OsSessionDescriptor>> {
                panic!("should not open when already expired")
            },
            100.0,
            None,
            ReadMode::Labels,
            || 100.0,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::MetadataDeadline { partial: None }
    ));
}

#[test]
fn t36_deadline_expiry_first_chunk_saves_checkpoint() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("newest.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}{}",
            header_line("newest", "/work"),
            filler_line(2 * PI_CHUNK_BYTES),
            name_line(json!("Finished newest"))
        ),
    )
    .unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let clk_hook = clock.clone();
    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                let d = TrackedDescriptor::open(
                    &p,
                    io.bytes.clone(),
                    io.max_len.clone(),
                    io.calls.clone(),
                    io.positions.clone(),
                )
                .unwrap()
                .with_hook(move |pos, _| {
                    if pos == 0 {
                        clk_hook.set(PI_READ_DEADLINE_MS + 1.0);
                    }
                    Ok(())
                });
                Ok(Some(d))
            },
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
            || clock.get(),
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::MetadataDeadline { .. }));
    assert_eq!(reader.cache_size(), 1);
    clock.set(0.0);
    let done = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(done.title.as_deref(), Some("Finished newest"));
}

#[test]
fn t37_deadline_expiry_later_chunk_carries_partial_header() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("newest.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}{}",
            header_line("newest", "/work"),
            filler_line(2 * PI_CHUNK_BYTES),
            name_line(json!("Finished newest"))
        ),
    )
    .unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let clk_hook = clock.clone();
    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                let d = TrackedDescriptor::open(
                    &p,
                    io.bytes.clone(),
                    io.max_len.clone(),
                    io.calls.clone(),
                    io.positions.clone(),
                )
                .unwrap()
                .with_hook(move |pos, _| {
                    if pos == PI_CHUNK_BYTES as u64 {
                        clk_hook.set(PI_READ_DEADLINE_MS + 1.0);
                    }
                    Ok(())
                });
                Ok(Some(d))
            },
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
            || clock.get(),
        )
        .unwrap_err();
    match err {
        StoreError::MetadataDeadline { partial: Some(lbl) } => {
            assert_eq!(lbl.header.as_ref().unwrap().id, "newest");
            assert_eq!(lbl.title, None);
        }
        other => panic!("expected MetadataDeadline with partial header, got {other:?}"),
    }
}

#[test]
fn t38_keeps_older_cached_row_while_newest_scan_expires() {
    let dir = TempDir::new().unwrap();
    let older = dir.path().join("older.jsonl");
    let newest = dir.path().join("newest.jsonl");
    fs::write(
        &older,
        format!(
            "{}{}",
            header_line("older", "/work"),
            name_line(json!("Cached older"))
        ),
    )
    .unwrap();
    fs::write(
        &newest,
        format!(
            "{}{}{}",
            header_line("newest", "/work"),
            filler_line(2 * PI_CHUNK_BYTES),
            name_line(json!("New label"))
        ),
    )
    .unwrap();

    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let r_old = read_tracked(
        &mut reader,
        &older,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r_old.title.as_deref(), Some("Cached older"));

    let clk_hook = clock.clone();
    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                let d = TrackedDescriptor::open(
                    &newest,
                    io.bytes.clone(),
                    io.max_len.clone(),
                    io.calls.clone(),
                    io.positions.clone(),
                )
                .unwrap()
                .with_hook(move |_, _| {
                    clk_hook.set(clk_hook.get() + PI_READ_DEADLINE_MS * 0.6);
                    Ok(())
                });
                Ok(Some(d))
            },
            PI_READ_DEADLINE_MS,
            Some(cache_for(&newest, "s1")),
            ReadMode::Labels,
            || clock.get(),
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::MetadataDeadline { .. }));
    // Older row is still cached!
    clock.set(0.0);
    let calls_before = io.calls.get();
    let r_old2 = read_tracked(
        &mut reader,
        &older,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r_old2.title.as_deref(), Some("Cached older"));
    assert_eq!(io.calls.get(), calls_before);
}

#[test]
fn t39_returns_unfinished_labels_private_at_deadline_and_fills_later() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("fixture.jsonl");
    let body = format!(
        "{}{}{}{}{}",
        header_line("fixture", "/work"),
        prompt_line(json!("first prompt")),
        name_line(json!("early name")),
        filler_line(2 * PI_CHUNK_BYTES),
        name_line(json!("final name")),
    );
    fs::write(&p, body).unwrap();

    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let clk_hook = clock.clone();
    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                let d = TrackedDescriptor::open(
                    &p,
                    io.bytes.clone(),
                    io.max_len.clone(),
                    io.calls.clone(),
                    io.positions.clone(),
                )
                .unwrap()
                .with_hook(move |_, _| {
                    clk_hook.set(clk_hook.get() + PI_READ_DEADLINE_MS * 0.6);
                    Ok(())
                });
                Ok(Some(d))
            },
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
            || clock.get(),
        )
        .unwrap_err();
    match err {
        StoreError::MetadataDeadline { partial: Some(lbl) } => {
            assert_eq!(lbl.header.as_ref().unwrap().id, "fixture");
            // Private until EOF!
            assert_eq!(lbl.title, None);
            assert_eq!(lbl.first_message, None);
        }
        other => panic!("expected partial deadline, got {other:?}"),
    }
    assert_eq!(*io.positions.borrow(), vec![0, PI_CHUNK_BYTES as u64]);

    clock.set(0.0);
    let done = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(done.title.as_deref(), Some("final name"));
    assert_eq!(done.first_message.as_deref(), Some("first prompt"));
    assert_eq!(
        *io.positions.borrow(),
        vec![0, PI_CHUNK_BYTES as u64, (2 * PI_CHUNK_BYTES) as u64]
    );
}

#[test]
fn t40_resumes_from_saved_checkpoint_position_on_next_open() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("fixture.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}{}{}",
            header_line("fixture", "/work"),
            prompt_line(json!("early prompt")),
            filler_line(2 * PI_CHUNK_BYTES),
            name_line(json!("finished"))
        ),
    )
    .unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let _ = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Header,
        PI_HEADER_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap();
    assert_eq!(*io.positions.borrow(), vec![0]);
    let done = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(done.title.as_deref(), Some("finished"));
    assert_eq!(done.first_message.as_deref(), Some("early prompt"));
    assert_eq!(
        *io.positions.borrow(),
        vec![0, PI_CHUNK_BYTES as u64, (2 * PI_CHUNK_BYTES) as u64]
    );
}

#[test]
fn t41_discards_partial_progress_after_stat_changes() {
    for change in ["append", "truncate", "rewrite", "replace", "delete"] {
        let dir = TempDir::new().unwrap();
        let p = dir.path().join("fixture.jsonl");
        let body = format!(
            "{}{}{}{}",
            header_line("fixture", "/work"),
            prompt_line(json!("old prompt")),
            filler_line(2 * PI_CHUNK_BYTES),
            name_line(json!("old name")),
        );
        fs::write(&p, &body).unwrap();

        let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
        let io = IoStats::new();
        let clock = Rc::new(Cell::new(0.0));
        let _ = read_tracked(
            &mut reader,
            &p,
            "s1",
            ReadMode::Header,
            PI_HEADER_DEADLINE_MS,
            &clock,
            &io,
        )
        .unwrap();
        io.positions.borrow_mut().clear();

        match change {
            "append" => {
                let mut f = OpenOptions::new().append(true).open(&p).unwrap();
                write!(f, "{}", name_line(json!("new name"))).unwrap();
            }
            "truncate" => {
                let f = OpenOptions::new().write(true).open(&p).unwrap();
                f.set_len(header_line("fixture", "/work").len() as u64)
                    .unwrap();
            }
            "rewrite" => {
                std::thread::sleep(std::time::Duration::from_millis(15));
                let replaced = body
                    .replace("old prompt", "new prompt")
                    .replace("old name", "new name");
                fs::write(&p, replaced).unwrap();
            }
            "replace" => {
                let old = dir.path().join("fixture.jsonl.old");
                fs::rename(&p, &old).unwrap();
                fs::write(
                    &p,
                    format!(
                        "{}{}{}",
                        header_line("replacement", "/work"),
                        prompt_line(json!("new prompt")),
                        name_line(json!("new name"))
                    ),
                )
                .unwrap();
            }
            "delete" => {
                fs::remove_file(&p).unwrap();
                reader.retain("s1", &[]);
            }
            _ => unreachable!(),
        }

        let res = read_tracked(
            &mut reader,
            &p,
            "s1",
            ReadMode::Labels,
            PI_READ_DEADLINE_MS,
            &clock,
            &io,
        )
        .unwrap();
        if change == "delete" {
            assert!(res.is_none());
            assert!(io.positions.borrow().is_empty());
            assert_eq!(reader.cache_size(), 0);
        } else {
            let lbl = res.unwrap();
            assert_eq!(io.positions.borrow()[0], 0);
            assert_eq!(
                lbl.header.as_ref().unwrap().id,
                if change == "replace" {
                    "replacement"
                } else {
                    "fixture"
                }
            );
            assert_eq!(
                lbl.title.as_deref(),
                if change == "truncate" {
                    None
                } else {
                    Some("new name")
                }
            );
        }
    }
}

#[test]
fn t42_never_publishes_labels_from_resumed_scan_changed_mid_read() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("fixture.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}{}",
            header_line("fixture", "/work"),
            name_line(json!("must not escape")),
            filler_line(2 * PI_CHUNK_BYTES)
        ),
    )
    .unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let _ = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Header,
        PI_HEADER_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap();

    let p_clone = p.clone();
    let mut mutated = false;
    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                let d = TrackedDescriptor::open(
                    &p,
                    io.bytes.clone(),
                    io.max_len.clone(),
                    io.calls.clone(),
                    io.positions.clone(),
                )
                .unwrap()
                .with_hook(move |_, _| {
                    if !mutated {
                        mutated = true;
                        let mut f = OpenOptions::new().append(true).open(&p_clone)?;
                        write!(f, "{}", name_line(json!("changed during resumed read")))?;
                    }
                    Ok(())
                });
                Ok(Some(d))
            },
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
            || clock.get(),
        )
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::MetadataBusy(MetadataBusyReason::Read)
    ));
    assert_eq!(reader.cache_size(), 0);

    let done = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(done.title.as_deref(), Some("changed during resumed read"));
}

#[test]
fn t43_reuses_unchanged_labels_without_reads_and_refreshes_appends_and_clears() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("fixture.jsonl");
    let body = format!(
        "{}{}{}{}{}{}",
        header_line("fixture", "/work"),
        filler_line(128 * 1024),
        line(&json!({ "type": "custom", "data": "s".repeat(128 * 1024) })),
        prompt_line(json!("late short prompt")),
        name_line(json!("  name in the middle  ")),
        filler_line(512 * 1024),
    );
    fs::write(&p, &body).unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));

    let r1 = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r1.title.as_deref(), Some("name in the middle"));
    assert_eq!(r1.first_message.as_deref(), Some("late short prompt"));
    assert_eq!(io.bytes.get(), body.len());
    assert!(io.max_len.get() <= PI_CHUNK_BYTES);
    let first_calls = io.calls.get();

    let r2 = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r2, r1);
    assert_eq!(io.calls.get(), first_calls);

    let suffix = name_line(json!("renamed"));
    OpenOptions::new()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(suffix.as_bytes())
        .unwrap();
    let r3 = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r3.title.as_deref(), Some("renamed"));

    OpenOptions::new()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(name_line(json!("  ")).as_bytes())
        .unwrap();
    let r4 = read_tracked(
        &mut reader,
        &p,
        "s1",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r4.title, None);
    assert_eq!(r4.first_message.as_deref(), Some("late short prompt"));
}

#[test]
fn t44_reads_completed_partial_jsonl_and_multibyte_writes_on_next_listing() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("fixture.jsonl");
    let bytes = prompt_line(json!("한글 🐑")).into_bytes();
    let split = bytes
        .windows("한".len())
        .position(|w| w == "한".as_bytes())
        .unwrap()
        + 1;

    fs::write(
        &p,
        format!(
            "{}{}",
            header_line("fixture", "/work"),
            name_line(json!("named"))
        ),
    )
    .unwrap();
    OpenOptions::new()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(&bytes[..split])
        .unwrap();

    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let r1 = reader
        .read_path(
            &p,
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
        )
        .unwrap()
        .unwrap();
    assert_eq!(r1.title.as_deref(), Some("named"));
    assert_eq!(r1.first_message, None);

    OpenOptions::new()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(&bytes[split..])
        .unwrap();
    let r2 = reader
        .read_path(
            &p,
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
        )
        .unwrap()
        .unwrap();
    assert_eq!(r2.first_message.as_deref(), Some("한글 🐑"));

    OpenOptions::new()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(b"{\"type\":\"session_info\",\"name\":\"")
        .unwrap();
    let r3 = reader
        .read_path(
            &p,
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
        )
        .unwrap()
        .unwrap();
    assert_eq!(r3.title.as_deref(), Some("named"));

    OpenOptions::new()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(format!("\"}}\n{}", name_line(json!("latest"))).as_bytes())
        .unwrap();
    let r4 = reader
        .read_path(
            &p,
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
        )
        .unwrap()
        .unwrap();
    assert_eq!(r4.title.as_deref(), Some("latest"));
}

#[test]
fn t45_accepts_final_record_without_newline_and_ignores_if_later_write_invalidates() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("fixture.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}{}",
            header_line("fixture", "/work"),
            prompt_line(json!("first")),
            name_line(json!("old"))
        ),
    )
    .unwrap();
    OpenOptions::new()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(name_line(json!("preview")).trim_end().as_bytes())
        .unwrap();

    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let r1 = reader
        .read_path(
            &p,
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
        )
        .unwrap()
        .unwrap();
    assert_eq!(r1.title.as_deref(), Some("preview"));

    OpenOptions::new()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(b"garbage\n")
        .unwrap();
    let r2 = reader
        .read_path(
            &p,
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
        )
        .unwrap()
        .unwrap();
    assert_eq!(r2.title.as_deref(), Some("old"));

    OpenOptions::new()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(name_line(json!("after")).as_bytes())
        .unwrap();
    let r3 = reader
        .read_path(
            &p,
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
        )
        .unwrap()
        .unwrap();
    assert_eq!(r3.title.as_deref(), Some("after"));
}

#[test]
fn t46_keeps_same_id_files_in_different_stores_independent() {
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.jsonl");
    let b = dir.path().join("b.jsonl");
    fs::write(
        &a,
        format!(
            "{}{}",
            header_line("fixture", "/work"),
            name_line(json!("store A"))
        ),
    )
    .unwrap();
    fs::write(
        &b,
        format!(
            "{}{}",
            header_line("fixture", "/work"),
            name_line(json!("store B"))
        ),
    )
    .unwrap();

    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    assert_eq!(
        reader
            .read_path(
                &a,
                PI_READ_DEADLINE_MS,
                Some(cache_for(&a, "scopeA")),
                ReadMode::Labels
            )
            .unwrap()
            .unwrap()
            .title
            .as_deref(),
        Some("store A")
    );
    assert_eq!(
        reader
            .read_path(
                &b,
                PI_READ_DEADLINE_MS,
                Some(cache_for(&b, "scopeB")),
                ReadMode::Labels
            )
            .unwrap()
            .unwrap()
            .title
            .as_deref(),
        Some("store B")
    );
}

#[test]
fn t47_drops_deleted_entries_without_evicting_other_scope() {
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.jsonl");
    let b = dir.path().join("b.jsonl");
    fs::write(
        &a,
        format!(
            "{}{}",
            header_line("a", "/work"),
            prompt_line(json!("first A"))
        ),
    )
    .unwrap();
    fs::write(
        &b,
        format!(
            "{}{}",
            header_line("b", "/work"),
            prompt_line(json!("first B"))
        ),
    )
    .unwrap();

    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let clock = Rc::new(Cell::new(0.0));
    let _ = read_tracked(
        &mut reader,
        &a,
        "scopeA",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap();
    let _ = read_tracked(
        &mut reader,
        &b,
        "scopeB",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap();
    assert_eq!(reader.cache_size(), 2);
    let calls = io.calls.get();

    fs::remove_file(&a).unwrap();
    reader.retain("scopeA", &[]);
    assert_eq!(reader.cache_size(), 1);
    let b2 = read_tracked(
        &mut reader,
        &b,
        "scopeB",
        ReadMode::Labels,
        PI_READ_DEADLINE_MS,
        &clock,
        &io,
    )
    .unwrap()
    .unwrap();
    assert_eq!(b2.first_message.as_deref(), Some("first B"));
    assert_eq!(io.calls.get(), calls);
}

#[test]
fn t48_bounds_retained_labels_across_stores_and_clears_on_close() {
    let dir = TempDir::new().unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    for store in 0..6 {
        for n in 0..50 {
            let p = dir.path().join(format!("s-{store}-{n}.jsonl"));
            fs::write(
                &p,
                format!(
                    "{}{}",
                    header_line(&format!("s-{store}-{n}"), "/work"),
                    prompt_line(json!("small"))
                ),
            )
            .unwrap();
            let _ = reader
                .read_path(
                    &p,
                    PI_READ_DEADLINE_MS,
                    Some(cache_for(&p, &format!("store-{store}"))),
                    ReadMode::Labels,
                )
                .unwrap();
            assert!(reader.cache_size() <= PI_CACHE_ENTRIES);
        }
    }
    assert_eq!(reader.cache_size(), PI_CACHE_ENTRIES);
    reader.close();
    assert_eq!(reader.cache_size(), 0);
    let p = dir.path().join("s-0-0.jsonl");
    let err = reader
        .read_path(&p, PI_READ_DEADLINE_MS, None, ReadMode::Labels)
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::MetadataBusy(MetadataBusyReason::Stopped)
    ));
}

#[test]
fn t49_reader_constants_and_size_snapshot() {
    let reader = PiSessionReader::default();
    assert_eq!(PI_READERS, 2);
    assert_eq!(reader.listing_deadline_ms(), PI_READ_DEADLINE_MS);
    assert_eq!(reader.size().active, 0);
    assert_eq!(reader.size().waiting, 0);
}

#[test]
fn t50_recovers_from_failed_read_without_retaining_failed_metadata() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("fixture.jsonl");
    fs::write(
        &p,
        format!(
            "{}{}",
            header_line("fixture", "/work"),
            prompt_line(json!("recovered"))
        ),
    )
    .unwrap();
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let io = IoStats::new();
    let err = reader
        .read_with_clock(
            |check| {
                check()?;
                let d = TrackedDescriptor::open(
                    &p,
                    io.bytes.clone(),
                    io.max_len.clone(),
                    io.calls.clone(),
                    io.positions.clone(),
                )
                .unwrap()
                .with_hook(|_, _| Err(std::io::Error::other("fixture read error")));
                Ok(Some(d))
            },
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
            || 0.0,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::MetadataBusy(MetadataBusyReason::Read)
    ));
    assert_eq!(reader.size().active, 0);
    assert_eq!(reader.cache_size(), 0);

    let got = reader
        .read_path(
            &p,
            PI_READ_DEADLINE_MS,
            Some(cache_for(&p, "s1")),
            ReadMode::Labels,
        )
        .unwrap()
        .unwrap();
    assert_eq!(got.first_message.as_deref(), Some("recovered"));
}

#[test]
fn t51_checks_cwd_version_and_usable_ids() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("fixture.jsonl");
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let accept = |h: &PiLabelHeader| {
        h.cwd == "/work"
            && h.version.as_f64().is_some_and(|v| v <= 3.0)
            && !js_blank::is_js_blank(&h.id)
    };
    let check = |r: &mut PiSessionReader, body: &str| {
        fs::write(&p, body).unwrap();
        r.read_with_clock(
            |c| {
                c()?;
                Ok(Some(OsSessionDescriptor::open(&p).unwrap()))
            },
            PI_READ_DEADLINE_MS,
            Some(CacheSpec {
                path: p.to_string_lossy().to_string(),
                scope: "s1".to_string(),
                accept_header: Some(&accept),
                on_headerless: None,
            }),
            ReadMode::Labels,
            || 0.0,
        )
        .unwrap()
    };

    assert!(
        check(
            &mut reader,
            &format!(
                "{}{}",
                header_line("fixture", "/work"),
                prompt_line(json!("valid"))
            )
        )
        .is_some()
    );
    assert!(check(&mut reader, &header_line("foreign", "/another-folder")).is_none());
    assert!(
        check(
            &mut reader,
            &header_line("future", "/work").replace("\"version\":3", "\"version\":999")
        )
        .is_none()
    );
    assert!(check(&mut reader, &header_line("  ", "/work")).is_none());
}

#[test]
fn t52_does_not_admit_foreign_windows_cwd_through_clipped_header_prefix() {
    let cwd = "C:\\work\\project";
    let padded = format!("{cwd}{}", "\\".repeat(16384 - cwd.len()));
    let got = parsed(&header_line("windows", &padded), PI_CHUNK_BYTES);
    assert_eq!(got.header.as_ref().unwrap().cwd, padded);

    for recorded in [format!("{padded}other"), format!("{padded}\\")] {
        let body = header_line("windows", &recorded);
        assert!(body.len() < PI_CHUNK_BYTES);
        let lbl = parsed(&body, PI_CHUNK_BYTES);
        assert_eq!(lbl.header.as_ref().unwrap().cwd, "");
    }
}

#[test]
fn t53_header_mode_open_error_reports_busy_not_none() {
    let mut reader = PiSessionReader::new(PI_READ_DEADLINE_MS);
    let err = reader
        .read_with_clock::<OsSessionDescriptor, _, _>(
            |check| {
                check()?;
                Err(StoreError::Io {
                    path: "/denied".to_string(),
                    source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "EACCES"),
                })
            },
            PI_HEADER_DEADLINE_MS,
            None,
            ReadMode::Header,
            || 0.0,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::MetadataBusy(MetadataBusyReason::Read)
    ));

    // Labels mode degrades open failure to Ok(None).
    let res = reader
        .read_with_clock::<OsSessionDescriptor, _, _>(
            |check| {
                check()?;
                Err(StoreError::Io {
                    path: "/denied".to_string(),
                    source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "EACCES"),
                })
            },
            PI_READ_DEADLINE_MS,
            None,
            ReadMode::Labels,
            || 0.0,
        )
        .unwrap();
    assert!(res.is_none());
}
