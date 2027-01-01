use super::{sanitize_chat_messages, sanitize_chat_seats, sanitize_inline_svg};
use serde_json::json;

const BADGE_PATH: &str =
    "M3.2 9h8.2a2.6 2.6 0 00.35-5.17A3.8 3.8 0 004.5 2.75a3.2 3.2 0 00-1.3 6.25z";
const STAR_PATH: &str = "M12 2l2.9 6.26L22 9.27l-5 4.87 1.18 6.88L12 17.77l-6.18 3.25L7 14.14 2 9.27l7.1-1.01L12 2z";
const FALLBACK_EXT_ICON_SVG: &str = "<svg viewBox=\"0 0 24 24\" fill=\"none\"><path d=\"M6.5 18.5h11.2a4.3 4.3 0 00.55-8.56A6 6 0 006.7 8.15 5.2 5.2 0 006.5 18.5z\" fill=\"currentColor\"/></svg>";

fn sample_ext_icon_svg() -> String {
    let badge_tx = "translate(23.6 23.2) scale(0.765) translate(-14 -9)";
    format!(
        "<svg viewBox=\"0 0 24 24\" fill=\"none\"><defs><clipPath id=\"star-clip\"><path d=\"{STAR_PATH}\"/></clipPath><radialGradient id=\"grad-a\" cx=\"0\" cy=\"0\" r=\"1\" gradientUnits=\"userSpaceOnUse\" gradientTransform=\"translate(12 2.5) rotate(90) scale(11.5 11.5)\"><stop offset=\"0%\" stop-color=\"#EA4335\"/><stop offset=\"100%\" stop-color=\"#EA4335\" stop-opacity=\"0\"/></radialGradient><mask id=\"badge-cutout\" maskUnits=\"userSpaceOnUse\"><rect x=\"0\" y=\"0\" width=\"24\" height=\"24\" fill=\"#FFFFFF\"/><g transform=\"{badge_tx}\"><path d=\"{BADGE_PATH}\" fill=\"#000000\" stroke=\"#000000\" stroke-width=\"2.6\" stroke-linejoin=\"round\" stroke-linecap=\"round\"/></g></mask></defs><g mask=\"url(#badge-cutout)\"><g clip-path=\"url(#star-clip)\"><rect x=\"0\" y=\"0\" width=\"24\" height=\"24\" fill=\"#4285F4\"/><rect x=\"0\" y=\"0\" width=\"24\" height=\"24\" fill=\"url(#grad-a)\"/></g></g><g transform=\"{badge_tx}\"><path d=\"{BADGE_PATH}\" fill=\"#FFFFFF\"/></g></svg>"
    )
}

#[test]
fn svg_allowlist_accepts_safe_inline_icons() {
    assert_eq!(sanitize_inline_svg(FALLBACK_EXT_ICON_SVG).as_deref(), Some(FALLBACK_EXT_ICON_SVG));
    let sample = sample_ext_icon_svg();
    assert_eq!(sanitize_inline_svg(&sample).as_deref(), Some(sample.as_str()));
    let padded = format!("  {FALLBACK_EXT_ICON_SVG}\n");
    assert_eq!(sanitize_inline_svg(&padded).as_deref(), Some(FALLBACK_EXT_ICON_SVG));
}

#[test]
fn svg_allowlist_rejects_dangerous_or_unknown_markup() {
    let cases = [
        "",
        "<div></div>",
        "<svg><script>alert(1)</script></svg>",
        "<svg><foreignObject width=\"10\" height=\"10\"></foreignObject></svg>",
        "<svg onload=\"alert(1)\"></svg>",
        "<svg viewBox=\"0 0 24 24\" style=\"background:url(https://x)\"></svg>",
        "<svg><rect fill=\"url(https://evil.example/x.svg#a)\"/></svg>",
        "<svg><rect fill=\"url(data:image/svg+xml;base64,AAA)\"/></svg>",
        "<svg><rect fill=\"javascript:alert(1)\"/></svg>",
        "<svg><use href=\"https://evil.example/x.svg#a\"/></svg>",
        "<svg><iframe src=\"https://evil.example\"></iframe></svg>",
        "<svg><animate attributeName=\"x\" values=\"0;1\"/></svg>",
        "<svg data-foo=\"bar\"></svg>",
        "<svg><!-- comment --></svg>",
        "<?xml version=\"1.0\"?><svg></svg>",
        "<!DOCTYPE svg><svg></svg>",
        "<svg><![CDATA[x]]></svg>",
        "<svg width=24></svg>",
        "<svg>\x07</svg>",
        "<svg><path d=\"M0 0\" fill=\"#fff\"/></svg>tail",
        "<svg><path d=\"a<b\"/></svg>",
        "<svg><rect fill=\"url(#bad id)\"/></svg>",
    ];
    for c in cases {
        assert_eq!(sanitize_inline_svg(c), None, "expected reject for: {c}");
    }
    let huge = format!("<svg>{}</svg>", " ".repeat(16385));
    assert_eq!(sanitize_inline_svg(&huge), None);
}

#[test]
fn svg_allowlist_rejects_entity_encoded_attr_values() {
    let cases = [
        "<svg><rect fill=\"url(&#35;a)\"/></svg>",
        "<svg><rect fill=\"&#104;ttps://evil.example\"/></svg>",
        "<svg><path d=\"M0 0\" class=\"a&amp;b\"/></svg>",
        "<svg><path d=\"M0 0\" id=\"x&#32;y\"/></svg>",
        "<svg><a href=\"&#104;ttps://evil.example\"></a></svg>",
    ];
    for c in cases {
        assert_eq!(sanitize_inline_svg(c), None, "expected reject for: {c}");
    }
}

#[test]
fn sanitize_chat_seats_passes_external_metadata_safely() {
    let icon = sample_ext_icon_svg();
    let raw = json!([
        {
            "id": "s1",
            "label": "Lead",
            "position": "leader",
            "role": "fallback-role",
            "engine": "ext-web",
            "engineLabel": "External App",
            "profileId": 42,
            "account": "alice@example.com\n",
            "tabOpen": true,
            "authWarning": "login_required",
            "iconSvg": icon,
        },
        {
            "id": "s2",
            "label": "Sup",
            "role": "supervisor",
            "tabOpen": false,
            "authWarning": "bogus_warning",
            "iconSvg": "<svg><script>x</script></svg>",
        }
    ]);
    let seats = sanitize_chat_seats(Some(&raw));
    assert_eq!(seats.len(), 2);
    assert_eq!(seats[0]["position"], "leader");
    assert_eq!(seats[0]["engine"], "ext-web");
    assert_eq!(seats[0]["engineLabel"], "External App");
    assert_eq!(seats[0]["profileId"], 42);
    assert_eq!(seats[0]["account"], "alice@example.com");
    assert_eq!(seats[0]["tabOpen"], true);
    assert_eq!(seats[0]["authWarning"], "login_required");
    assert_eq!(seats[0]["iconSvg"].as_str(), Some(icon.as_str()));

    assert_eq!(seats[1]["position"], "supervisor");
    assert_eq!(seats[1]["tabOpen"], false);
    assert!(seats[1].get("authWarning").is_none());
    assert!(seats[1].get("iconSvg").is_none());
}

#[test]
fn sanitize_chat_messages_handles_ts_approx() {
    let raw = json!([
        { "id": "m1", "role": "assistant", "ts": "2026-12-28T10:00:00Z", "text": "a", "ts_approx": true },
        { "id": "m2", "role": "assistant", "ts": "2026-12-28T10:01:00Z", "text": "b", "tsApprox": true },
        { "id": "m3", "role": "assistant", "ts": "2026-12-28T10:02:00Z", "text": "c", "ts_approx": false },
        { "id": "m4", "role": "user", "ts": "2026-12-28T10:03:00Z", "text": "d" }
    ]);
    let msgs = sanitize_chat_messages(Some(&raw));
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[0].get("ts_approx"), Some(&json!(true)));
    assert_eq!(msgs[1].get("ts_approx"), Some(&json!(true)));
    assert!(msgs[2].get("ts_approx").is_none());
    assert!(msgs[3].get("ts_approx").is_none());
}

#[test]
fn sanitize_chat_messages_handles_end_ts() {
    let raw = json!([
        { "id": "e1", "role": "assistant", "ts": "2026-12-28T10:00:00Z", "end_ts": " 2026-12-28T10:05:00Z ", "text": "done" },
        { "id": "e2", "role": "assistant", "ts": "2026-12-28T10:00:00Z", "end_ts": "   ", "text": "blank" },
        { "id": "e3", "role": "assistant", "ts": "2026-12-28T10:00:00Z", "end_ts": null, "text": "null" },
        { "id": "e4", "role": "assistant", "ts": "2026-12-28T10:00:00Z", "text": "missing" }
    ]);
    let msgs = sanitize_chat_messages(Some(&raw));
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[0].get("end_ts"), Some(&json!("2026-12-28T10:05:00Z")));
    assert!(msgs[1].get("end_ts").is_none());
    assert!(msgs[2].get("end_ts").is_none());
    assert!(msgs[3].get("end_ts").is_none());
}
