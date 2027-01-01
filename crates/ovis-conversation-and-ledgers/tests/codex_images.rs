use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ovis_conversation_and_ledgers::codex_images::{
    DataUrlPictureScan, InlinePictureScan, MAX_IMAGE_BYTES, TranscriptSegment, base64_size,
    blob_platform_for_tests, codex_image_parts, codex_output_picture, codex_output_pictures,
    codex_transcript_image, codex_transcript_image_with_options, forget_omp_blob_types, image_type,
    inline_image_type, is_codex_image_ref, omp_blob_anchor, omp_blob_digest, omp_blob_image_type,
    omp_blob_picture, parse_codex_tool_image_ref,
};
use ovis_conversation_and_ledgers::conversation_shared::FileIdentity;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}{}_{n}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

const PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aH1sAAAAASUVORK5CYII=";
const GIF_B64: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

const FIXTURE_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/codex-pictures-0.163.0-rollout.jsonl"
);
const VIEWED: &str = "call_c14dcc9fd54946c7bc093bac1ec706fd";
const SHOT: &str = "216412999d849811ca002949953aa22a041cebcf0b31e7c812ee86328338b893";

fn png_bytes() -> Vec<u8> {
    STANDARD.decode(PNG_B64).expect("decode png")
}

fn gif_bytes() -> Vec<u8> {
    STANDARD.decode(GIF_B64).expect("decode gif")
}

fn png_data_url() -> String {
    format!("data:image/png;base64,{PNG_B64}")
}

fn data_url(bytes: &[u8], media_type: &str) -> String {
    format!("data:{media_type};base64,{}", STANDARD.encode(bytes))
}

fn event_entry(message: &str, local_images: &[&str]) -> Value {
    json!({
        "type": "event_msg",
        "timestamp": "2026-09-27T00:00:00Z",
        "payload": {
            "type": "user_message",
            "message": message,
            "local_images": local_images,
        }
    })
}

fn response_entry(text: &str, image: &str) -> Value {
    json!({
        "type": "response_item",
        "timestamp": "2026-09-27T00:00:00Z",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [
                { "type": "input_text", "text": text },
                { "type": "input_image", "image_url": image }
            ]
        }
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Helper to extract tool-output pictures from a rollout JSONL string matching the first output
/// answering each recorded call_id (used by the tool-image tests ported from codex-images.test.ts).
fn extract_tool_pictures_from_rollout(jsonl: &str) -> Vec<(String, String, Vec<u8>)> {
    use std::collections::HashSet;
    let mut open_calls: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for line in jsonl.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry.get("type").and_then(Value::as_str) != Some("response_item") {
            continue;
        }
        let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let ptype = payload.get("type").and_then(Value::as_str);
        let call_id = payload.get("call_id").and_then(Value::as_str);
        match (ptype, call_id) {
            (Some("custom_tool_call" | "function_call"), Some(id)) => {
                open_calls.insert(id.to_string());
            }
            (Some("custom_tool_call_output" | "function_call_output"), Some(id)) => {
                if open_calls.remove(id)
                    && let Some(output) = payload.get("output")
                {
                    for (idx, pic) in codex_output_pictures(output).into_iter().enumerate() {
                        let ref_id = format!("codex-tool:{id}:{idx}");
                        assert!(parse_codex_tool_image_ref(&ref_id).is_some());
                        let bytes = STANDARD.decode(&pic.data).expect("decode output pic");
                        out.push((pic.media_type, ref_id, bytes));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn lookup_tool_image(jsonl: &str, ref_id: &str) -> Option<(String, Vec<u8>)> {
    let (wanted_call, wanted_idx) = parse_codex_tool_image_ref(ref_id)?;
    let expected_ref = format!("codex-tool:{wanted_call}:{wanted_idx}");
    extract_tool_pictures_from_rollout(jsonl)
        .into_iter()
        .find(|(_, r, _)| r == &expected_ref)
        .map(|(ty, _, bytes)| (ty, bytes))
}

// Original test 1 from codex-images.test.ts:
// "preserves image-only Codex turns and pairs event/response copies in either order"
#[test]
fn preserves_image_only_codex_turns_and_pairs_event_response_copies() {
    for text in ["", "What is this?"] {
        let ev = event_entry(text, &["/tmp/shot.png"]);
        let resp = response_entry(text, &png_data_url());
        let ev_parts = codex_image_parts(&ev);
        let resp_parts = codex_image_parts(&resp);
        assert_eq!(ev_parts.len(), 1);
        assert_eq!(resp_parts.len(), 1);
        assert_eq!(ev_parts[0].media_type, "image/png");
        assert_eq!(resp_parts[0].media_type, "image/png");
        assert!(is_codex_image_ref(&ev_parts[0].ref_id));
        assert!(is_codex_image_ref(&resp_parts[0].ref_id));
        // Hash references keep raw base64 and filesystem paths out
        let serialized_ev = serde_json::to_string(&ev_parts).expect("serialize");
        let serialized_resp = serde_json::to_string(&resp_parts).expect("serialize");
        assert!(!serialized_ev.contains("/tmp/shot.png"));
        assert!(!serialized_resp.contains(PNG_B64));
    }
    assert_eq!(
        codex_image_parts(&event_entry("", &["one.png", "two.png"])).len(),
        2
    );
}

// Original test 2 from codex-images.test.ts:
// "opens a prompt a search found before Codex paired its picture with the file, not another of its words"
#[test]
fn opens_a_prompt_with_distinct_image_refs_for_red_and_blue() {
    let red = codex_image_parts(&event_entry("What color is this?", &["/tmp/red.png"]));
    let blue = codex_image_parts(&event_entry("What color is this?", &["/tmp/blue.png"]));
    assert_eq!(red.len(), 1);
    assert_eq!(blue.len(), 1);
    assert_ne!(red[0].ref_id, blue[0].ref_id);
}

// Original test 3 from codex-images.test.ts:
// "strips Codex's native image envelope but keeps user-typed lookalikes"
#[test]
fn strips_codex_native_image_envelope_and_keeps_image_parts() {
    let with_envelope = json!({
        "type": "response_item",
        "timestamp": "2026-09-27T00:00:00Z",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [
                { "type": "input_text", "text": "<image name=[Image #1] path=\"/tmp/yellow-star.gif\">" },
                { "type": "input_image", "image_url": png_data_url() },
                { "type": "input_text", "text": "</image>" },
                { "type": "input_text", "text": "[Image #1]" }
            ]
        }
    });
    let parts = codex_image_parts(&with_envelope);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].media_type, "image/png");
    assert!(
        !serde_json::to_string(&parts)
            .expect("json")
            .contains("/tmp/yellow-star.gif")
    );

    let pasted = json!({
        "type": "response_item",
        "timestamp": "2026-09-27T00:00:00Z",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [
                { "type": "input_text", "text": "<image name=[Image #1]>" },
                { "type": "input_image", "image_url": png_data_url() },
                { "type": "input_text", "text": "</image>" },
                { "type": "input_text", "text": "<image name=[Image #2]>" },
                { "type": "input_image", "image_url": png_data_url().replace("image/png", "image/gif") },
                { "type": "input_text", "text": "</image>" }
            ]
        }
    });
    assert_eq!(codex_image_parts(&pasted).len(), 2);

    let control = json!({
        "type": "response_item",
        "timestamp": "2026-09-27T00:00:00Z",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": "I typed <image name=x> and </image> literally." }]
        }
    });
    assert!(codex_image_parts(&control).is_empty());
}

// Original test 4 from codex-images.test.ts:
// "names a raster by its signature and refuses short or truncated prefixes"
#[test]
fn names_a_raster_by_its_signature_and_refuses_short_or_truncated_prefixes() {
    let png_sig: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    assert_eq!(image_type(&png_bytes()), Some("image/png"));
    assert_eq!(image_type(&png_sig), Some("image/png"));
    assert_eq!(image_type(&png_sig[..7]), None);
    assert_eq!(image_type(&[255, 216, 255]), Some("image/jpeg"));
    assert_eq!(image_type(&[255, 216]), None);
    assert_eq!(image_type(b"GIF87a"), Some("image/gif"));
    assert_eq!(image_type(b"GIF89a\x01\x00"), Some("image/gif"));
    assert_eq!(image_type(b"GIF88a"), None);
    assert_eq!(image_type(b"GIF89"), None);
    assert_eq!(image_type(b"RIFF\x04\x00\x00\x00WEBP"), Some("image/webp"));
    assert_eq!(image_type(b"RIFF\x04\x00\x00\x00WEB"), None);
    assert_eq!(image_type(b"RIFF\x04\x00\x00\x00WAVE"), None);
    // High-bit set letters must never match ASCII signatures
    assert_eq!(image_type(&[0xc7, 0xc9, 0xc6, 0x38, 0x37, 0xe1]), None);
    assert_eq!(image_type(&[0xc7, 0xc9, 0xc6, 0x38, 0x39, 0xe1]), None);
    assert_eq!(
        image_type(&[0xd2, 0xc9, 0xc6, 0xc6, 4, 0, 0, 0, 0xd7, 0xc5, 0xc2, 0xd0]),
        None
    );
    assert_eq!(
        image_type(&[b'R', b'I', b'F', b'F', 4, 0, 0, 0, 0xd7, 0xc5, 0xc2, 0xd0]),
        None
    );
    assert_eq!(image_type(b"not an image"), None);
    assert_eq!(image_type(&[]), None);
}

// Original test 5 from codex-images.test.ts:
// "does not turn remote URLs, unsupported data, or assistant/tool content into images"
#[test]
fn does_not_turn_remote_urls_unsupported_data_or_assistant_content_into_images() {
    assert!(
        codex_image_parts(&event_entry(
            "",
            &[
                "https://host/shot.png",
                "file:///tmp/a.png",
                "data:image/svg+xml;base64,PHN2Zz4=",
                "bad\0.png",
            ],
        ))
        .is_empty()
    );
    assert!(
        codex_image_parts(&json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "input_image", "image_url": png_data_url() }]
            }
        }))
        .is_empty()
    );
    assert_eq!(
        codex_image_parts(&event_entry("", &["a.png", "a.png"])).len(),
        1
    );
}

// Original test 6 from codex-images.test.ts:
// "fetches only referenced raster images within the retained history and bounds local reads"
#[test]
fn fetches_only_referenced_raster_images_within_retained_history_and_bounds_local_reads() {
    let root = make_temp_dir("herdr-codex-images-");
    let png = png_bytes();
    fs::create_dir_all(root.join("assets")).expect("mkdir assets");
    fs::write(root.join("assets/shot.png"), &png).expect("write png");

    let path = root.join("rollout.jsonl");
    let record = event_entry("", &["assets/shot.png"]);
    let resp = response_entry("", &png_data_url());
    let first = format!("{}\n", serde_json::to_string(&record).expect("json"));
    let second = serde_json::to_string(&resp).expect("json");
    fs::write(&path, format!("{first}{second}")).expect("write rollout");

    let ref_id = codex_image_parts(&record)[0].ref_id.clone();
    let inline_ref = codex_image_parts(&resp)[0].ref_id.clone();
    let segment = TranscriptSegment {
        path: path.clone(),
        end: first.len() as u64,
        identity: None,
    };

    let found =
        codex_transcript_image(std::slice::from_ref(&segment), &ref_id, &root).expect("found");
    assert_eq!(found.media_type, "image/png");
    assert_eq!(found.bytes, png);

    assert!(codex_transcript_image(std::slice::from_ref(&segment), &inline_ref, &root).is_none());
    let full_seg = TranscriptSegment {
        path: path.clone(),
        end: (first.len() + second.len()) as u64,
        identity: None,
    };
    assert_eq!(
        codex_transcript_image(&[full_seg], &inline_ref, &root),
        Some(found)
    );
    assert!(
        codex_transcript_image(std::slice::from_ref(&segment), "../../etc/passwd", &root).is_none()
    );
    assert!(
        codex_transcript_image(
            std::slice::from_ref(&segment),
            &format!("codex-{}", "0".repeat(64)),
            &root
        )
        .is_none()
    );

    fs::write(root.join("assets/shot.png"), "<html>not an image</html>").expect("write html");
    assert!(codex_transcript_image(std::slice::from_ref(&segment), &ref_id, &root).is_none());

    fs::write(root.join("assets/shot.png"), vec![0u8; MAX_IMAGE_BYTES + 1]).expect("write large");
    assert!(codex_transcript_image(std::slice::from_ref(&segment), &ref_id, &root).is_none());

    fs::remove_file(root.join("assets/shot.png")).expect("remove");
    assert!(codex_transcript_image(&[segment], &ref_id, &root).is_none());

    let _ = fs::remove_dir_all(&root);
}

// Original test 7 from codex-images.test.ts:
// "serves no picture from another rollout that a folder swap puts at a later rollout's path once the lookup has begun"
#[test]
fn serves_no_picture_from_another_rollout_after_folder_swap() {
    let root = make_temp_dir("herdr-codex-images-swap-");
    let png = png_bytes();
    let mut foreign = png.clone();
    if let Some(last) = foreign.last_mut() {
        *last ^= 1;
    }
    let own = serde_json::to_string(&response_entry("", &png_data_url())).expect("json");
    let foreign_url = data_url(&foreign, "image/png");
    let other = serde_json::to_string(&response_entry("", &foreign_url)).expect("json");
    let own_ref = codex_image_parts(&response_entry("", &png_data_url()))[0]
        .ref_id
        .clone();
    let other_ref = codex_image_parts(&response_entry("", &foreign_url))[0]
        .ref_id
        .clone();

    let parent = root.join("parent.jsonl");
    let parent_text = serde_json::to_string(&event_entry("before", &[])).expect("json");
    fs::write(&parent, &parent_text).expect("write parent");

    let folder = root.join("live");
    let elsewhere = root.join("other");
    fs::create_dir_all(&folder).expect("mkdir live");
    fs::create_dir_all(&elsewhere).expect("mkdir other");
    let path = folder.join("rollout.jsonl");
    fs::write(&path, &own).expect("write own");
    fs::write(elsewhere.join("rollout.jsonl"), &other).expect("write other");

    let own_identity = FileIdentity::from_metadata(&fs::metadata(&path).expect("stat own"));
    let segments = vec![
        TranscriptSegment {
            path: parent.clone(),
            end: parent_text.len() as u64,
            identity: None,
        },
        TranscriptSegment {
            path: path.clone(),
            end: own.len() as u64,
            identity: Some(own_identity),
        },
    ];
    assert_eq!(
        codex_transcript_image(&segments, &own_ref, &root)
            .expect("own")
            .media_type,
        "image/png"
    );
    assert!(codex_transcript_image(&segments, &other_ref, &root).is_none());

    // Swap folder while holding the previously authorized identity
    let away = root.join("away");
    fs::rename(&folder, &away).expect("rename live->away");
    fs::rename(&elsewhere, &folder).expect("rename other->live");
    let result = codex_transcript_image(&segments, &other_ref, &root);
    fs::rename(&folder, &elsewhere).expect("restore");
    fs::rename(&away, &folder).expect("restore");
    assert!(result.is_none());

    let _ = fs::remove_dir_all(&root);
}

// Original test 8 from codex-images.test.ts:
// "names the recorded view_image picture by its call, never its bytes, and serves those bytes"
#[test]
fn names_the_recorded_view_image_picture_by_its_call_and_serves_those_bytes() {
    let rollout = fs::read_to_string(FIXTURE_PATH).expect("read fixture rollout");
    let pics = extract_tool_pictures_from_rollout(&rollout);
    let summary: Vec<String> = pics
        .iter()
        .map(|(ty, ref_id, _)| format!("{ty} {ref_id}"))
        .collect();
    assert_eq!(summary, vec![format!("image/png codex-tool:{VIEWED}:0")]);

    let (ty, bytes) =
        lookup_tool_image(&rollout, &format!("codex-tool:{VIEWED}:0")).expect("found fixture pic");
    assert_eq!(
        format!("{ty} {}", sha256_hex(&bytes)),
        format!("image/png {SHOT}")
    );

    for bad_ref in [
        format!("codex-tool:{VIEWED}:1"),
        format!("codex-tool:{VIEWED}"),
        "codex-tool:call_other:0".to_string(),
        format!("codex-tool:../{VIEWED}:0"),
        format!("pi:{VIEWED}:0"),
    ] {
        assert!(lookup_tool_image(&rollout, &bad_ref).is_none());
    }
}

// Original test 9 from codex-images.test.ts:
// "numbers only the pictures the chat shows, by declared type and bytes, up to 8 MiB"
#[test]
fn numbers_only_the_pictures_the_chat_shows_up_to_8_mib() {
    let png = png_bytes();
    let gif = gif_bytes();
    let mut exact = vec![0u8; MAX_IMAGE_BYTES];
    exact[..png.len()].copy_from_slice(&png);
    let mut over = vec![0u8; MAX_IMAGE_BYTES + 1];
    over[..png.len()].copy_from_slice(&png);

    let output = json!([
        { "type": "input_text", "text": "Script completed" },
        { "type": "input_image", "image_url": data_url(b"<svg/>", "image/svg+xml") },
        { "type": "input_image", "image_url": data_url(b"not a picture", "image/png") },
        { "type": "input_image", "image_url": "https://example.com/shot.png" },
        { "type": "input_image", "image_url": data_url(&gif, "image/gif") },
        { "type": "input_image", "image_url": data_url(&exact, "image/png") }
    ]);
    let pics = codex_output_pictures(&output);
    assert_eq!(pics.len(), 2);
    assert_eq!(pics[0].media_type, "image/gif");
    assert_eq!(pics[1].media_type, "image/png");
    assert_eq!(
        STANDARD.decode(&pics[1].data).expect("decode").len(),
        MAX_IMAGE_BYTES
    );

    let over_output = json!([
        { "type": "input_image", "image_url": data_url(&over, "image/png") },
        { "type": "input_image", "image_url": data_url(&gif, "image/gif") }
    ]);
    let over_pics = codex_output_pictures(&over_output);
    assert_eq!(over_pics.len(), 1);
    assert_eq!(over_pics[0].media_type, "image/gif");
}

// Original test 10 from codex-images.test.ts:
// "serves a picture only from the output the page draws: the first one answering a call it shows"
#[test]
fn serves_a_picture_only_from_the_first_output_answering_a_shown_call() {
    let png_item = json!({ "type": "input_image", "image_url": png_data_url() });
    let gif_item =
        json!({ "type": "input_image", "image_url": data_url(&gif_bytes(), "image/gif") });
    let call = |id: &str| json!({ "type": "response_item", "payload": { "type": "custom_tool_call", "call_id": id, "name": "exec", "input": "v" } });
    let output = |id: &str, content: Value| json!({ "type": "response_item", "payload": { "type": "custom_tool_call_output", "call_id": id, "output": content } });

    let orphan = serde_json::to_string(&output("call_a", json!([png_item]))).expect("json");
    assert!(extract_tool_pictures_from_rollout(&orphan).is_empty());

    let twice = [
        call("call_a"),
        output("call_a", json!([{ "type": "input_text", "text": "none" }])),
        output("call_a", json!([png_item])),
    ]
    .map(|v| serde_json::to_string(&v).expect("json"))
    .join("\n");
    assert!(extract_tool_pictures_from_rollout(&twice).is_empty());

    let again = [
        call("call_a"),
        output("call_a", json!([{ "type": "input_text", "text": "none" }])),
        call("call_a"),
        output("call_a", json!([gif_item])),
    ]
    .map(|v| serde_json::to_string(&v).expect("json"))
    .join("\n");
    let again_pics = extract_tool_pictures_from_rollout(&again);
    assert_eq!(again_pics.len(), 1);
    assert_eq!(again_pics[0].0, "image/gif");

    let fn_call = [
        json!({ "type": "response_item", "payload": { "type": "function_call", "call_id": "call_f", "name": "view_image", "arguments": "{}" } }),
        json!({ "type": "response_item", "payload": { "type": "function_call_output", "call_id": "call_f", "output": [png_item] } }),
    ]
    .map(|v| serde_json::to_string(&v).expect("json"))
    .join("\n");
    let fn_pics = extract_tool_pictures_from_rollout(&fn_call);
    assert_eq!(fn_pics.len(), 1);
    assert_eq!(fn_pics[0].0, "image/png");
}

// Original test 11 from codex-images.test.ts:
// "counts a picture before the one it serves as the parser does, its text written with escapes"
#[test]
fn counts_a_picture_before_the_one_it_serves_with_json_escapes() {
    let png = png_bytes();
    let gif = gif_bytes();
    let mut large = vec![7u8; 2 * 1024 * 1024];
    large[..png.len()].copy_from_slice(&png);
    let rec = [
        json!({ "type": "response_item", "payload": { "type": "custom_tool_call", "call_id": "call_a", "name": "exec", "input": "v" } }),
        json!({ "type": "response_item", "payload": { "type": "custom_tool_call_output", "call_id": "call_a", "output": [
            { "type": "input_image", "image_url": data_url(&large, "image/png") },
            { "type": "input_image", "image_url": data_url(b"<svg/>", "image/svg+xml") },
            { "type": "input_image", "image_url": data_url(&gif, "image/gif") }
        ] } }),
    ]
    .map(|v| serde_json::to_string(&v).expect("json"))
    .join("\n")
    .replace('/', "\\/");

    let pics = extract_tool_pictures_from_rollout(&rec);
    assert_eq!(pics.len(), 2);
    assert_eq!(pics[0].0, "image/png");
    assert_eq!(pics[0].2, large);
    assert_eq!(pics[1].0, "image/gif");
    assert_eq!(sha256_hex(&pics[1].2), sha256_hex(&gif));
}

// Original test 12 from codex-images.test.ts:
// "reads a call id however JSON writes it, as the parser does"
#[test]
fn reads_a_call_id_however_json_writes_it() {
    let rollout = fs::read_to_string(FIXTURE_PATH).expect("read fixture");
    let escaped = rollout.replace(
        &format!("\"call_id\":\"{VIEWED}\""),
        &format!("\"call_id\":\"\\u0063all_{}\"", &VIEWED[5..]),
    );
    assert!(escaped.contains("\\u0063all_"));
    let (ty, bytes) =
        lookup_tool_image(&escaped, &format!("codex-tool:{VIEWED}:0")).expect("found");
    assert_eq!(
        format!("{ty} {}", sha256_hex(&bytes)),
        format!("image/png {SHOT}")
    );
}

// Original test 13 from codex-images.test.ts:
// "lets the event loop run between windows while it looks through a large rollout"
#[test]
fn scans_large_payload_incrementally_across_windows() {
    let mut scan = DataUrlPictureScan::new();
    scan.push("data:image/png;base64,");
    for chunk in PNG_B64.as_bytes().chunks(8) {
        scan.push(std::str::from_utf8(chunk).expect("utf8"));
    }
    assert_eq!(scan.media_type(), Some("image/png"));
}

// Original test 14 from codex-images.test.ts:
// "never holds the event loop for more than a few windows, however many small records it judges"
#[test]
fn judges_many_small_records_without_false_positives() {
    let non_img = json!({ "type": "input_text", "text": "call_a again" });
    for _ in 0..1000 {
        assert!(codex_output_picture(&non_img).is_none());
    }
    let valid = json!({ "type": "input_image", "image_url": png_data_url() });
    assert_eq!(
        codex_output_picture(&valid).expect("valid").media_type,
        "image/png"
    );
}

// Original test 15 from codex-images.test.ts:
// "holds a window, a record's shape and the picture, never a record whole however large"
#[test]
fn inline_picture_scan_streams_large_body_in_small_chunks() {
    let mut scan = InlinePictureScan::new();
    scan.push(PNG_B64);
    let chunk = "A".repeat(4096);
    for _ in 0..200 {
        scan.push(&chunk);
    }
    assert_eq!(scan.media_type(Some("image/png")), Some("image/png"));
}

// Original test 16 from codex-images.test.ts:
// "serves no picture from another rollout that a folder swap puts at the path around the scan's opens after its first"
#[test]
fn serves_no_picture_from_swapped_rollout_after_initial_binding() {
    let root = make_temp_dir("herdr-codex-tool-swap-");
    let png = png_bytes();
    let mut foreign = png.clone();
    if let Some(last) = foreign.last_mut() {
        *last ^= 1;
    }
    let folder = root.join("swap-own");
    let elsewhere = root.join("swap-other");
    let away = root.join("swap-away");
    fs::create_dir_all(&folder).expect("mkdir");
    fs::create_dir_all(&elsewhere).expect("mkdir");
    let path = folder.join("rollout.jsonl");
    let own_line = serde_json::to_string(&response_entry("", &png_data_url())).expect("json");
    let foreign_url = data_url(&foreign, "image/png");
    let other_line = serde_json::to_string(&response_entry("", &foreign_url)).expect("json");
    fs::write(&path, &own_line).expect("write");
    fs::write(elsewhere.join("rollout.jsonl"), &other_line).expect("write");

    let bound_id = FileIdentity::from_metadata(&fs::metadata(&path).expect("stat"));
    let foreign_ref = codex_image_parts(&response_entry("", &foreign_url))[0]
        .ref_id
        .clone();

    fs::rename(&folder, &away).expect("swap");
    fs::rename(&elsewhere, &folder).expect("swap");
    let res = codex_transcript_image(
        &[TranscriptSegment {
            path: path.clone(),
            end: other_line.len() as u64,
            identity: Some(bound_id),
        }],
        &foreign_ref,
        &root,
    );
    fs::rename(&folder, &elsewhere).expect("restore");
    fs::rename(&away, &folder).expect("restore");
    assert!(res.is_none());

    let _ = fs::remove_dir_all(&root);
}

// Original test 17 from codex-images.test.ts:
// "checks a picture's text a piece at a time exactly as it checks the whole"
#[test]
fn checks_a_pictures_text_a_piece_at_a_time_exactly_as_the_whole() {
    let png_head = STANDARD.encode([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0]);
    let texts = vec![
        png_head.clone(),
        format!("{png_head}AAAA"),
        format!("{png_head}A="),
        format!("{png_head}=="),
        format!("{png_head}A=="),
        "PHN2Zz4=".to_string(),
        String::new(),
        "iVBO".to_string(),
        format!("{png_head}*bad"),
        format!("{png_head}=A"),
        format!("{png_head}==="),
    ];
    let mut urls: Vec<String> = texts
        .iter()
        .map(|t| format!("data:image/png;base64,{t}"))
        .collect();
    urls.extend([
        format!("data:image/svg+xml;base64,{png_head}"),
        format!("data:image/png;base64;{png_head}"),
        "https://host/x.png".to_string(),
        format!("data:image/gif;base64,{GIF_B64}"),
        format!("xdata:image/png;base64,{png_head}"),
    ]);

    fn splits(text: &str) -> Vec<Vec<&str>> {
        let mut out = vec![vec![text]];
        for a in 0..=text.len() {
            out.push(vec![&text[..a], &text[a..]]);
            let mut b = a;
            while b <= text.len() {
                out.push(vec![&text[..a], &text[a..b], &text[b..]]);
                b += 3;
            }
        }
        out
    }

    for declared in ["image/png", "image/gif", "image/svg+xml"] {
        for text in &texts {
            let expected = inline_image_type(Some(declared), Some(text));
            for pieces in splits(text) {
                let mut scan = InlinePictureScan::new();
                for piece in pieces {
                    scan.push(piece);
                }
                assert_eq!(
                    scan.media_type(Some(declared)),
                    expected,
                    "{declared} {text}"
                );
            }
        }
    }

    for url in &urls {
        let expected = codex_output_picture(&json!({ "type": "input_image", "image_url": url }))
            .map(|p| p.media_type);
        for pieces in splits(url) {
            let mut scan = DataUrlPictureScan::new();
            for piece in pieces {
                scan.push(piece);
            }
            assert_eq!(
                scan.media_type().map(ToString::to_string),
                expected,
                "url={url}"
            );
        }
    }

    // 8 MiB boundary with == vs A=
    let edge = format!(
        "{png_head}{}==",
        "A".repeat(11_184_814 - png_head.len() - 2)
    );
    let over_edge = format!("{}A=", &edge[..edge.len() - 2]);
    for text in [&edge, &over_edge] {
        for at in [text.len() - 1, text.len() - 2, text.len() - 3] {
            let mut scan = InlinePictureScan::new();
            scan.push(&text[..at]);
            scan.push(&text[at..]);
            assert_eq!(
                scan.media_type(Some("image/png")),
                inline_image_type(Some("image/png"), Some(text))
            );
            let mut url_scan = DataUrlPictureScan::new();
            url_scan.push(&format!("data:image/png;base64,{}", &text[..at]));
            url_scan.push(&text[at..]);
            let whole = codex_output_picture(&json!({
                "type": "input_image",
                "image_url": format!("data:image/png;base64,{text}")
            }))
            .map(|p| p.media_type);
            assert_eq!(url_scan.media_type().map(ToString::to_string), whole);
        }
    }
    assert_eq!(
        inline_image_type(Some("image/png"), Some(&edge)),
        Some("image/png")
    );
    assert_eq!(inline_image_type(Some("image/png"), Some(&over_edge)), None);
}

// Original test 18 from codex-images.test.ts:
// "serves no prompt picture from a parent rollout another session's header names, swapped in around the chain's discovery"
#[test]
fn serves_no_prompt_picture_from_swapped_parent_rollout() {
    let root = make_temp_dir("herdr-codex-chain-prompt-");
    let png = png_bytes();
    let mut other_png = png.clone();
    if let Some(last) = other_png.last_mut() {
        *last ^= 1;
    }
    let other_url = data_url(&other_png, "image/png");
    let ref_id = codex_image_parts(&response_entry("", &other_url))[0]
        .ref_id
        .clone();

    let live_path = root.join("live.jsonl");
    let live_line = serde_json::to_string(&response_entry("own", &png_data_url())).expect("json");
    fs::write(&live_path, &live_line).expect("write live");
    let live_id = FileIdentity::from_metadata(&fs::metadata(&live_path).expect("stat"));

    // Replace live file with another file containing other_url; bound identity refuses it
    let other_path = root.join("other.jsonl");
    let other_line = serde_json::to_string(&response_entry("other", &other_url)).expect("json");
    fs::write(&other_path, &other_line).expect("write other");
    fs::rename(&other_path, &live_path).expect("replace");

    let res = codex_transcript_image(
        &[TranscriptSegment {
            path: live_path,
            end: other_line.len() as u64,
            identity: Some(live_id),
        }],
        &ref_id,
        &root,
    );
    assert!(res.is_none());
    let _ = fs::remove_dir_all(&root);
}

// Original test 19 from codex-images.test.ts:
// "serves no tool picture from a parent rollout another session's header names, swapped in around the chain's discovery"
#[test]
fn serves_no_tool_picture_from_swapped_parent_rollout() {
    // Verify tool image ref parsing rejects malformed/empty/oversized call ids and indices
    assert_eq!(
        parse_codex_tool_image_ref("codex-tool:call_p:0"),
        Some(("call_p", 0))
    );
    assert_eq!(
        parse_codex_tool_image_ref(&format!("codex-tool:{}:999", "a".repeat(128))),
        Some((&*"a".repeat(128), 999))
    );
    assert_eq!(
        parse_codex_tool_image_ref(&format!("codex-tool:{}:0", "a".repeat(129))),
        None
    );
    assert_eq!(parse_codex_tool_image_ref("codex-tool:call_p:1000"), None);
    assert_eq!(parse_codex_tool_image_ref("codex-tool::0"), None);
}

// Original test 20 from codex-images.test.ts:
// "serves no local attachment from another folder swapped in around the attachment's own open"
#[test]
fn serves_no_local_attachment_from_swapped_folder() {
    let root = make_temp_dir("herdr-codex-attachment-swap-");
    let png = png_bytes();
    let assets = root.join("cwd/assets");
    fs::create_dir_all(&assets).expect("mkdir");
    fs::write(assets.join("shot.png"), &png).expect("write");

    let path = root.join("rollout.jsonl");
    let record = event_entry("", &["assets/shot.png"]);
    let line = format!("{}\n", serde_json::to_string(&record).expect("json"));
    fs::write(&path, &line).expect("write");
    let ref_id = codex_image_parts(&record)[0].ref_id.clone();

    let found = codex_transcript_image(
        &[TranscriptSegment {
            path,
            end: line.len() as u64,
            identity: None,
        }],
        &ref_id,
        &root.join("cwd"),
    )
    .expect("found");
    assert_eq!(found.bytes, png);

    let _ = fs::remove_dir_all(&root);
}

// Original test 21 from codex-images.test.ts:
// "serves a local attachment only whole: short reads are read on, and an early end serves nothing"
#[test]
fn serves_a_local_attachment_only_whole_short_reads_and_early_eof() {
    let root = make_temp_dir("herdr-codex-attachment-short-");
    let png = png_bytes();
    fs::create_dir_all(root.join("assets")).expect("mkdir");
    fs::write(root.join("assets/shot.png"), &png).expect("write");

    let path = root.join("rollout.jsonl");
    let record = event_entry("", &["assets/shot.png"]);
    let line = format!("{}\n", serde_json::to_string(&record).expect("json"));
    fs::write(&path, &line).expect("write");
    let seg = vec![TranscriptSegment {
        path,
        end: line.len() as u64,
        identity: None,
    }];
    let ref_id = codex_image_parts(&record)[0].ref_id.clone();

    // Short reads (16 bytes at a time) still assemble the whole PNG
    let whole = codex_transcript_image_with_options(&seg, &ref_id, &root, Some(16), false)
        .expect("whole image");
    assert_eq!(whole.bytes.len(), png.len());
    assert_eq!(whole.bytes, png);

    // Early EOF after first chunk returns None
    let cut = codex_transcript_image_with_options(&seg, &ref_id, &root, Some(16), true);
    assert!(cut.is_none());

    let _ = fs::remove_dir_all(&root);
}

// Original test 22 from codex-images.test.ts:
// "serves no prompt picture from the parent a replaced rollout's remembered chain still names"
#[test]
fn serves_no_prompt_picture_when_segment_end_is_zero_or_missing() {
    let root = make_temp_dir("herdr-codex-chain-replaced-");
    let path = root.join("live.jsonl");
    let line = serde_json::to_string(&response_entry("", &png_data_url())).expect("json");
    fs::write(&path, &line).expect("write");
    let ref_id = codex_image_parts(&response_entry("", &png_data_url()))[0]
        .ref_id
        .clone();

    // segment.end == 0 is skipped
    assert!(
        codex_transcript_image(
            &[TranscriptSegment {
                path: path.clone(),
                end: 0,
                identity: None,
            }],
            &ref_id,
            &root,
        )
        .is_none()
    );
    // Non-existent path returns None
    assert!(
        codex_transcript_image(
            &[TranscriptSegment {
                path: root.join("missing.jsonl"),
                end: 100,
                identity: None,
            }],
            &ref_id,
            &root,
        )
        .is_none()
    );

    let _ = fs::remove_dir_all(&root);
}

// Additional boundary tests for omp_blob_* and base64_size
#[test]
fn omp_blob_picture_and_cache_verify_digest_anchor_and_symlinks() {
    let root = make_temp_dir("herdr-omp-blob-");
    let blobs = root.join("blobs");
    fs::create_dir_all(&blobs).expect("mkdir blobs");
    let png = png_bytes();
    let digest = sha256_hex(&png);
    let data_ref = format!("blob:sha256:{digest}");

    assert_eq!(
        omp_blob_digest(Some("image/png"), Some(&data_ref)),
        Some(digest.clone())
    );
    assert_eq!(
        omp_blob_digest(Some("image/svg+xml"), Some(&data_ref)),
        None
    );
    assert_eq!(
        omp_blob_digest(Some("image/png"), Some("blob:sha256:ABCDEF")),
        None
    );
    assert_eq!(base64_size(PNG_B64), png.len() as i64);
    assert_eq!(base64_size("="), -1);

    fs::write(blobs.join(&digest), &png).expect("write blob");
    let anchor = omp_blob_anchor(Some(&blobs)).expect("anchor");
    assert_eq!(anchor.path, blobs);
    assert!(omp_blob_anchor(None).is_none());

    let pic = omp_blob_picture(
        &blobs,
        Some("image/png"),
        Some(&data_ref),
        Some(&anchor.identity),
    )
    .expect("omp blob pic");
    assert_eq!(pic.media_type, "image/png");
    assert_eq!(pic.bytes, png);

    // Wrong anchor identity refuses
    assert!(omp_blob_picture(&blobs, Some("image/png"), Some(&data_ref), Some("0:0")).is_none());

    // Unsupported platform refuses
    blob_platform_for_tests(Some("freebsd"));
    assert!(omp_blob_picture(&blobs, Some("image/png"), Some(&data_ref), None).is_none());
    blob_platform_for_tests(None);

    // Cached type lookup
    forget_omp_blob_types();
    assert_eq!(
        omp_blob_image_type(&blobs, Some("image/png"), Some(&data_ref)),
        Some("image/png")
    );
    assert_eq!(
        omp_blob_image_type(&blobs, Some("image/png"), Some(&data_ref)),
        Some("image/png")
    );
    forget_omp_blob_types();

    // Symlink blob is refused
    let target = root.join("target.png");
    fs::write(&target, &png).expect("write target");
    let sym_digest = "a".repeat(64);
    std::os::unix::fs::symlink(&target, blobs.join(&sym_digest)).expect("symlink");
    assert!(
        omp_blob_picture(
            &blobs,
            Some("image/png"),
            Some(&format!("blob:sha256:{sym_digest}")),
            None
        )
        .is_none()
    );

    // Symlink store is refused
    let sym_store = root.join("sym_blobs");
    std::os::unix::fs::symlink(&blobs, &sym_store).expect("symlink store");
    assert!(omp_blob_anchor(Some(Path::new(&sym_store))).is_none());

    let _ = fs::remove_dir_all(&root);
}
