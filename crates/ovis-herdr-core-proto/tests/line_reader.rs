use ovis_herdr_core_proto::line_reader::{LineItem, LineReader};

#[test]
fn line_reader_sticky_and_partial_and_utf8_boundaries() {
    let mut reader = LineReader::new(64);

    // Sticky packet: 3 lines (one blank) + partial tail of a 4-byte emoji 🚀 (F0 9F 9A 80)
    let mut chunk1 = b"  alpha  \n   \t\r  \nbeta\nhello ".to_vec();
    chunk1.extend_from_slice(&[0xF0, 0x9F]); // first 2 bytes of 🚀
    let res1 = reader.feed(&chunk1);
    assert!(res1.oversize.is_none());
    assert_eq!(
        res1.lines,
        vec![
            LineItem {
                line: "alpha".to_owned(),
                bytes: 9,
            },
            LineItem {
                line: "beta".to_owned(),
                bytes: 4,
            },
        ]
    );
    assert_eq!(reader.held_bytes(), 8);

    // Complete the 4-byte emoji + 3-byte CJK 中 (E4 B8 AD) split across chunks
    let res2 = reader.feed(&[0x9A, 0x80, b' ', 0xE4]);
    assert!(res2.lines.is_empty());
    assert!(res2.oversize.is_none());

    let res3 = reader.feed(&[0xB8, 0xAD, b'\n']);
    assert!(res3.oversize.is_none());
    assert_eq!(
        res3.lines,
        vec![LineItem {
            line: "hello 🚀 中".to_owned(),
            bytes: 14,
        }]
    );
    assert_eq!(reader.held_bytes(), 0);
}

#[test]
fn line_reader_js_whitespace_excludes_nel_u0085() {
    let mut reader = LineReader::new(128);
    // U+0085 (NEL) is UTF-8 [0xC2, 0x85] — Rust char::is_whitespace() is true, JS \s is FALSE!
    let mut input = Vec::new();
    input.extend_from_slice("\u{FEFF}\u{00A0}\u{2000}\u{3000}ok\u{2028}\u{2029}\n".as_bytes());
    input.extend_from_slice("\u{0085}\n".as_bytes());
    input.extend_from_slice("\u{0085}keep\u{0085}\n".as_bytes());

    let res = reader.feed(&input);
    assert!(res.oversize.is_none());
    assert_eq!(res.lines.len(), 3);
    assert_eq!(res.lines[0].line, "ok");
    assert_eq!(res.lines[1].line, "\u{0085}");
    assert_eq!(res.lines[1].bytes, 2);
    assert_eq!(res.lines[2].line, "\u{0085}keep\u{0085}");
}

#[test]
fn line_reader_exact_limit_and_oversize_latching() {
    let mut reader = LineReader::new(5);
    // Exact limit (5 bytes before \n) succeeds
    let ok = reader.feed(b"12345\n");
    assert!(ok.oversize.is_none());
    assert_eq!(
        ok.lines,
        vec![LineItem {
            line: "12345".to_owned(),
            bytes: 5,
        }]
    );
    assert!(!reader.is_failed());

    // Partial 3 bytes + 3 more bytes = 6 > 5 -> oversize(6), after delivering earlier line in same chunk
    let r1 = reader.feed(b"ab\n123");
    assert_eq!(r1.lines.len(), 1);
    assert!(r1.oversize.is_none());
    assert_eq!(reader.held_bytes(), 3);

    let r2 = reader.feed(b"456\nnever\n");
    assert!(r2.lines.is_empty());
    assert_eq!(r2.oversize, Some(6));
    assert!(reader.is_failed());
    assert_eq!(reader.held_bytes(), 0);

    // Subsequent chunks are completely ignored
    let r3 = reader.feed(b"ignored\n");
    assert!(r3.lines.is_empty());
    assert!(r3.oversize.is_none());
}

#[test]
fn line_reader_feed_with_result_delivers_all_lines_and_returns_first_error() {
    let mut reader = LineReader::new(4);
    let mut seen = Vec::new();
    let mut oversize_seen = None;
    let err = reader.feed_with_result(
        b"one\ntwo\n12345\n",
        |line, bytes| {
            seen.push((line.to_owned(), bytes));
            Err(format!("err:{line}"))
        },
        |bytes| {
            oversize_seen = Some(bytes);
            Err(format!("oversize:{bytes}"))
        },
    );
    assert_eq!(seen, vec![("one".to_owned(), 3), ("two".to_owned(), 3)]);
    assert_eq!(oversize_seen, Some(5));
    assert_eq!(err, Err("err:one".to_owned()));
}
