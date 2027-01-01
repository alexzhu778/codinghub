//! 1:1 port of `work/ovis/server/http.test.ts` plus comprehensive HTTP response,
//! Range parsing, 206/416, ETag/Cache-Control, static headers, and MIME boundary tests.

use std::rc::Rc;

use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use ovis_pane_io_helpers::http::{
    ByteRange, HttpError, RangeParseResult, RequestContext, apply_default_security_headers,
    bad_request, conflict_response, content_type_for_extension, current_request_context,
    error_response, error_response_with_id_gen, herdr_error_status, if_none_match, is_count,
    is_json_object, json_response, layout_response, parse_byte_range, range_response,
    read_json_object, request_fault, run_with_request_context, set_request_route,
    word_herdr_failures, worded_headers,
};
use ovis_pane_io_helpers::types::{Fault, FileBusyError, HerdrError, MAX_SAFE_INTEGER};

// Original test: "maps HerdrError(%s) to HTTP %i" (all 17 codes)
#[test]
fn maps_herdr_error_codes_to_http_status() {
    let cases = [
        ("invalid_params", 400),
        ("invalid_request", 400),
        ("agent_blocked", 409),
        ("cancelled", 409),
        ("stale_content", 409),
        ("connect_failed", 502),
        ("timeout", 502),
        ("closed", 502),
        ("socket_error", 502),
        ("bad_frame", 502),
        ("server_unavailable", 503),
        ("server_stopped", 503),
        ("pane_not_found", 404),
        ("workspace_not_found", 404),
        ("tab_not_found", 404),
        ("socket_missing", 404),
        ("unknown_herdr_code", 404),
    ];
    for (code, expected_status) in cases {
        assert_eq!(herdr_error_status(code), expected_status);
        let msg = format!("failed: {code}");
        let response = error_response(&HttpError::Herdr(HerdrError::new(code, &msg)));
        assert_eq!(response.status, expected_status, "code={code}");
        assert_eq!(
            response.header("content-type"),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(response.header("cache-control"), None);
        assert_eq!(
            response.json_body().unwrap(),
            json!({ "error": { "code": code, "message": msg } })
        );
    }
}

// Original test: "keeps the mapped HTTP status when a request words failed herdr calls"
#[test]
fn keeps_mapped_http_status_when_request_words_failed_herdr_calls() {
    let response =
        run_with_request_context(RequestContext::new("req-1", "/api/pane/input"), || {
            word_herdr_failures(
                Rc::new(|_| Fault {
                    code: "herdr_error".to_string(),
                    message: "worded".to_string(),
                }),
                Rc::new(|reason| reason.to_string()),
            );
            error_response(&HttpError::Herdr(HerdrError::with_flags(
                "socket_error",
                "private socket text",
                false,
                true,
                None,
            )))
        });
    assert_eq!(response.status, 502);
    assert_eq!(response.header("cache-control"), Some("no-store"));
    assert_eq!(
        response.json_body().unwrap(),
        json!({ "error": { "code": "herdr_error", "message": "worded" } })
    );
}

// Non-failedCall HerdrError should NOT be worded even when wordHerdrFailures is active.
#[test]
fn does_not_word_non_failed_call_herdr_error() {
    let response = run_with_request_context(RequestContext::new("req-2", "/api/pane"), || {
        word_herdr_failures(
            Rc::new(|_| Fault {
                code: "herdr_error".to_string(),
                message: "worded".to_string(),
            }),
            Rc::new(|r| format!("worded:{r}")),
        );
        error_response(&HttpError::Herdr(HerdrError::with_flags(
            "pane_not_found",
            "missing pane",
            true,
            false,
            None,
        )))
    });
    assert_eq!(response.status, 404);
    assert_eq!(response.header("cache-control"), None);
    assert_eq!(
        response.json_body().unwrap(),
        json!({ "error": { "code": "pane_not_found", "message": "missing pane" } })
    );
}

// Original test: "maps FileBusyError to 503 with Retry-After and unexpected errors to 500 internal_error"
#[test]
fn maps_file_busy_error_to_503_and_unexpected_errors_to_500_internal_error() {
    let busy = error_response(&HttpError::FileBusy(FileBusyError::new("busy right now")));
    assert_eq!(busy.status, 503);
    assert_eq!(busy.header("retry-after"), Some("1"));
    assert_eq!(
        busy.json_body().unwrap(),
        json!({ "error": { "code": "file_busy", "message": "busy right now" } })
    );

    let internal =
        run_with_request_context(RequestContext::new("abc123", "/api/pane/input"), || {
            error_response(&HttpError::Other("/private/path leaked".to_string()))
        });
    assert_eq!(internal.status, 500);
    assert_eq!(
        internal.json_body().unwrap(),
        json!({ "error": { "code": "internal_error", "message": "internal error (abc123)" } })
    );

    // Without active request context, uses fallback ID generator
    let fallback = error_response_with_id_gen(&HttpError::Other("secret".to_string()), || {
        "deadbeef0123".to_string()
    });
    assert_eq!(fallback.status, 500);
    assert_eq!(
        fallback.json_body().unwrap(),
        json!({ "error": { "code": "internal_error", "message": "internal error (deadbeef0123)" } })
    );
}

#[test]
fn layout_response_and_worded_headers_and_request_fault() {
    // Outside request context
    assert!(worded_headers().is_empty());
    let mut map = Map::new();
    map.insert("ok".to_string(), json!(true));
    map.insert("reason".to_string(), json!("raw_reason"));
    let plain = layout_response(map.clone());
    assert_eq!(plain.status, 200);
    assert_eq!(plain.header("cache-control"), None);
    assert_eq!(plain.json_body().unwrap()["reason"], json!("raw_reason"));

    // Inside request context with wording
    run_with_request_context(RequestContext::new("r-10", "/initial"), || {
        set_request_route("/api/layout");
        assert_eq!(
            current_request_context().unwrap().route,
            "/api/layout".to_string()
        );
        assert!(worded_headers().is_empty());

        word_herdr_failures(
            Rc::new(|e| Fault {
                code: format!("w_{}", e.code),
                message: format!("msg_{}", e.code),
            }),
            Rc::new(|r| format!("friendly:{r}")),
        );
        assert_eq!(
            worded_headers().get("cache-control").map(String::as_str),
            Some("no-store")
        );

        let worded = layout_response(map);
        assert_eq!(worded.status, 200);
        assert_eq!(worded.header("cache-control"), Some("no-store"));
        assert_eq!(
            worded.json_body().unwrap()["reason"],
            json!("friendly:raw_reason")
        );

        let mut null_reason = Map::new();
        null_reason.insert("reason".to_string(), Value::Null);
        let worded_null = layout_response(null_reason);
        assert_eq!(worded_null.header("cache-control"), Some("no-store"));
        assert_eq!(worded_null.json_body().unwrap()["reason"], Value::Null);

        let f_herdr = request_fault(
            &HttpError::Herdr(HerdrError::with_flags("timeout", "raw", false, true, None)),
            "fallback",
        );
        assert_eq!(
            f_herdr,
            Fault {
                code: "w_timeout".to_string(),
                message: "msg_timeout".to_string(),
            }
        );

        let f_other = request_fault(&HttpError::Other("boom".to_string()), "rpc_failed");
        assert_eq!(
            f_other,
            Fault {
                code: "rpc_failed".to_string(),
                message: "msg_rpc_failed".to_string(),
            }
        );
    });

    // Context popped after closure
    assert!(current_request_context().is_none());
    let f_no_ctx = request_fault(&HttpError::Other("raw boom".to_string()), "rpc_failed");
    assert_eq!(
        f_no_ctx,
        Fault {
            code: "rpc_failed".to_string(),
            message: "raw boom".to_string(),
        }
    );
}

#[test]
fn json_object_and_count_and_envelope_helpers() {
    assert!(is_json_object(&json!({})));
    assert!(is_json_object(&json!({"a": 1})));
    assert!(!is_json_object(&json!(null)));
    assert!(!is_json_object(&json!([])));
    assert!(!is_json_object(&json!("str")));
    assert!(!is_json_object(&json!(42)));
    assert!(!is_json_object(&json!(true)));

    assert!(is_count(&json!(0)));
    assert!(is_count(&json!(1)));
    assert!(is_count(&json!(MAX_SAFE_INTEGER)));
    assert!(is_count(&json!(5.0)));
    assert!(!is_count(&json!(-1)));
    assert!(!is_count(&json!(1.5)));
    assert!(!is_count(&json!(MAX_SAFE_INTEGER + 1)));
    assert!(!is_count(&json!("0")));
    assert!(!is_count(&json!(null)));

    let mut hdrs = IndexMap::new();
    hdrs.insert("x-custom".to_string(), "1".to_string());
    let c = conflict_response("stale", "stale content", &hdrs);
    assert_eq!(c.status, 409);
    assert_eq!(c.header("x-custom"), Some("1"));
    assert_eq!(
        c.json_body().unwrap(),
        json!({ "error": { "code": "stale", "message": "stale content" } })
    );

    let b = bad_request("bad", "invalid field");
    assert_eq!(b.status, 400);
    assert_eq!(
        b.json_body().unwrap(),
        json!({ "error": { "code": "bad", "message": "invalid field" } })
    );

    // Custom header overrides default content-type in json_response
    let mut override_ct = IndexMap::new();
    override_ct.insert(
        "content-type".to_string(),
        "application/problem+json".to_string(),
    );
    let custom = json_response(&json!({"k": 1}), 201, &override_ct);
    assert_eq!(custom.status, 201);
    assert_eq!(
        custom.header("content-type"),
        Some("application/problem+json")
    );

    // read_json_object
    assert_eq!(
        read_json_object(r#"{"a": 1}"#).unwrap().get("a"),
        Some(&json!(1))
    );
    let err_json = read_json_object("{bad").unwrap_err();
    assert_eq!(err_json.status, 400);
    assert_eq!(
        err_json.json_body().unwrap()["error"]["code"],
        json!("invalid_json")
    );

    for non_obj in ["[]", "null", "123", "\"hello\"", "true"] {
        let err_body = read_json_object(non_obj).unwrap_err();
        assert_eq!(err_body.status, 400);
        assert_eq!(
            err_body.json_body().unwrap()["error"]["code"],
            json!("invalid_body")
        );
    }
}

#[test]
fn range_parsing_and_206_416_boundary_tests() {
    // Normal closed range
    assert_eq!(
        parse_byte_range("bytes=0-9", 100),
        RangeParseResult::Satisfiable(ByteRange { start: 0, end: 9 })
    );
    // Clamped end beyond total_len - 1
    assert_eq!(
        parse_byte_range("bytes=90-500", 100),
        RangeParseResult::Satisfiable(ByteRange { start: 90, end: 99 })
    );
    // Exact last byte
    assert_eq!(
        parse_byte_range("bytes=99-99", 100),
        RangeParseResult::Satisfiable(ByteRange { start: 99, end: 99 })
    );
    // Open-ended range
    assert_eq!(
        parse_byte_range("bytes=50-", 100),
        RangeParseResult::Satisfiable(ByteRange { start: 50, end: 99 })
    );
    // Suffix range
    assert_eq!(
        parse_byte_range("bytes=-10", 100),
        RangeParseResult::Satisfiable(ByteRange { start: 90, end: 99 })
    );
    // Suffix larger than file clamps to 0
    assert_eq!(
        parse_byte_range("bytes=-500", 100),
        RangeParseResult::Satisfiable(ByteRange { start: 0, end: 99 })
    );
    // Unsatisfiable boundaries
    assert_eq!(
        parse_byte_range("bytes=100-100", 100),
        RangeParseResult::Unsatisfiable
    );
    assert_eq!(
        parse_byte_range("bytes=10-5", 100),
        RangeParseResult::Unsatisfiable
    );
    assert_eq!(
        parse_byte_range("bytes=-0", 100),
        RangeParseResult::Unsatisfiable
    );
    assert_eq!(
        parse_byte_range("bytes=0-0", 0),
        RangeParseResult::Unsatisfiable
    );
    assert_eq!(
        parse_byte_range("bytes=-5", 0),
        RangeParseResult::Unsatisfiable
    );
    assert_eq!(
        parse_byte_range("bytes=", 100),
        RangeParseResult::Unsatisfiable
    );
    assert_eq!(
        parse_byte_range("bytes=0-1, 2-3", 100),
        RangeParseResult::Unsatisfiable
    );
    assert_eq!(
        parse_byte_range("bytes=abc-def", 100),
        RangeParseResult::Unsatisfiable
    );
    // Unsupported unit -> Ignore (200)
    assert_eq!(parse_byte_range("items=0-5", 100), RangeParseResult::Ignore);

    // range_response 200 / 206 / 416
    let payload = b"0123456789";
    let full = range_response(payload, None, "text/plain");
    assert_eq!(full.status, 200);
    assert_eq!(full.body, b"0123456789");
    assert_eq!(full.header("accept-ranges"), Some("bytes"));
    assert_eq!(full.header("content-length"), Some("10"));

    let partial = range_response(payload, Some("bytes=2-5"), "text/plain");
    assert_eq!(partial.status, 206);
    assert_eq!(partial.body, b"2345");
    assert_eq!(partial.header("content-length"), Some("4"));
    assert_eq!(partial.header("content-range"), Some("bytes 2-5/10"));

    let oob = range_response(payload, Some("bytes=10-20"), "text/plain");
    assert_eq!(oob.status, 416);
    assert!(oob.body.is_empty());
    assert_eq!(oob.header("content-range"), Some("bytes */10"));

    // Carbon 004 #1: binary PNG header must not be corrupted by lossy UTF-8 conversion
    let png = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    let bin_full = range_response(&png, None, "image/png");
    assert_eq!(bin_full.status, 200);
    assert_eq!(bin_full.header("content-length"), Some("8"));
    assert_eq!(bin_full.body, png);
    let bin_part = range_response(&png, Some("bytes=0-3"), "image/png");
    assert_eq!(bin_part.status, 206);
    assert_eq!(bin_part.header("content-length"), Some("4"));
    assert_eq!(bin_part.body, &png[0..4]);
}

#[test]
fn etag_static_headers_and_mime_boundary_tests() {
    // ETag weak comparison
    assert!(if_none_match("*", "\"abc\""));
    assert!(if_none_match("\"abc\"", "\"abc\""));
    assert!(if_none_match("W/\"abc\"", "\"abc\""));
    assert!(if_none_match("\"abc\"", "W/\"abc\""));
    assert!(if_none_match("\"x\", W/\"abc\", \"y\"", "\"abc\""));
    assert!(!if_none_match("\"xyz\"", "\"abc\""));
    assert!(!if_none_match("", "\"abc\""));
    assert!(!if_none_match("\"abc\"", ""));

    // Static security headers (absent-only defaults)
    let mut headers = IndexMap::new();
    apply_default_security_headers(&mut headers);
    assert_eq!(
        headers.get("x-content-type-options").map(String::as_str),
        Some("nosniff")
    );
    assert_eq!(
        headers.get("referrer-policy").map(String::as_str),
        Some("no-referrer")
    );

    let mut existing = IndexMap::new();
    existing.insert("Referrer-Policy".to_string(), "strict-origin".to_string());
    apply_default_security_headers(&mut existing);
    assert_eq!(
        existing.get("Referrer-Policy").map(String::as_str),
        Some("strict-origin")
    );
    assert_eq!(
        existing.get("x-content-type-options").map(String::as_str),
        Some("nosniff")
    );

    // MIME content-type lookup
    assert_eq!(
        content_type_for_extension(".html"),
        "text/html; charset=utf-8"
    );
    assert_eq!(
        content_type_for_extension("HTM"),
        "text/html; charset=utf-8"
    );
    assert_eq!(content_type_for_extension("css"), "text/css; charset=utf-8");
    assert_eq!(
        content_type_for_extension(".js"),
        "application/javascript; charset=utf-8"
    );
    assert_eq!(
        content_type_for_extension("mjs"),
        "application/javascript; charset=utf-8"
    );
    assert_eq!(
        content_type_for_extension("json"),
        "application/json; charset=utf-8"
    );
    assert_eq!(content_type_for_extension("svg"), "image/svg+xml");
    assert_eq!(content_type_for_extension("png"), "image/png");
    assert_eq!(content_type_for_extension("jpeg"), "image/jpeg");
    assert_eq!(content_type_for_extension("gif"), "image/gif");
    assert_eq!(content_type_for_extension("webp"), "image/webp");
    assert_eq!(content_type_for_extension("wasm"), "application/wasm");
    assert_eq!(content_type_for_extension("pdf"), "application/pdf");
    assert_eq!(
        content_type_for_extension("unknown_ext"),
        "application/octet-stream"
    );
    assert_eq!(content_type_for_extension(""), "application/octet-stream");
}
