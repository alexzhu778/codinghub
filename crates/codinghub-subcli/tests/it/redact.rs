//! Redaction + merge-gate tests (mirrors
//! `tests/subcli-redact-and-merge-secret-gate.test.mjs` core cases).
//! Fake credentials are built by concatenation, never literal.

use codinghub_subcli::redact::{
    REDACTED_SECRET, redact_secrets, scan_diff_for_secrets, scan_diff_for_secrets_detailed,
    scan_secrets_for_merge_gate, scan_secrets_in_text,
};

fn j(parts: &[&str]) -> String {
    parts.concat()
}

fn sk_secret() -> String {
    j(&[
        "sk-", "Xk9mP2qR", "7sT4vW8y", "Z3aB5cD6", "eF9gH2jK", "4mN7pQ3r", "S6tU8vW5",
    ])
}
fn anthropic_secret() -> String {
    j(&[
        "sk-", "ant-", "Mv3nB7xK", "9pQ2wR5t", "Y6zA8cD4", "fG1hJ3kL", "5mN9pS2r", "tU8vW5xQ",
    ])
}
fn stripe_secret() -> String {
    j(&[
        "sk_", "live_", "Mv3nB7xK", "9pQ2wR5t", "Y6zA8cD4", "fG1hJ3kL", "5mN9pS2r",
    ])
}
fn gh_secret() -> String {
    j(&[
        "gh", "p_", "Xk9mP2qR", "7sT4vW8y", "Z3aB5cD6", "eF9gH2jK", "4mN7pQ3r",
    ])
}
fn gh_pat_secret() -> String {
    j(&[
        "github", "_pat_", "11Xk9mP2", "qR7sT4vW", "8yZ3aB5c", "D6eF9gH2", "jK4mN7pQ", "3rS6tU8v",
    ])
}
fn google_secret() -> String {
    j(&[
        "AI", "za", "Xk9mP2qR", "7sT4vW8y", "Z3aB5cD6", "eF9gH2jK", "4mN7pQ3r",
    ])
}
fn jwt_secret() -> String {
    j(&[
        "eyJhbGci", "OiJIUzI1", "NiIsInR5", "cCI6IkpX", "VCJ9", ".", "eyJzdWIi", "OiIxMjM0",
        "NTY3ODkw", "IiwibmFt", "ZSI6Ikpv", "aG4gRG9l", "IiwiaWF0", "IjoxNTE2", "MjM5MDIy", "fQ",
        ".", "Xk9mP2qR", "7sT4vW8y", "Z3aB5cD6", "eF9gH2jK",
    ])
}
fn bearer_val() -> String {
    j(&["Qw8eR5tY", "2uI9oP4a", "S7dF3gH6", "jK1lZ9xC", "8vB4nM7q"])
}
fn long_named() -> String {
    j(&[
        "Mv3nB7xK", "9pQ2wR5t", "Y6zA8cD4", "fG1hJ3kL", "5mN9pS2r", "tU8vW5xQ",
    ])
}
fn hex64() -> String {
    j(&[
        "9f3a", "c81d", "4e72", "b95f", "0a6d", "3c48", "e17b", "295a", "d604", "8f3c", "71e9",
        "b52d", "406a", "c93f", "87d1", "5e20",
    ])
}
fn pk_body_1() -> String {
    j(&[
        "MIIEvgIB", "ADANBgkq", "hkiG9w0B", "A4l3Kx9m", "P2qR7sT4", "vW8yZ3aB", "5cD6eF9g",
        "H2jK4mN7",
    ])
}
fn pk_body_2() -> String {
    j(&[
        "pQ3rS6tU", "8vW5xY2z", "A9bC4dE7", "fG1hJ3kL", "3mN6pQ9r", "S2tU5vW8", "xY4zA7bC",
        "1dE6fG9h",
    ])
}
fn allow_marker() -> String {
    j(&["secret", "-scan", ":allow"])
}

#[test]
fn redact_named_and_standalone_shapes() {
    let sk = sk_secret();
    assert_eq!(
        redact_secrets(&format!("export OPENAI_API_KEY='{sk}'")),
        format!("export OPENAI_API_KEY='{REDACTED_SECRET}'")
    );
    let long = long_named();
    assert_eq!(
        redact_secrets(&format!("MCP_TOKEN_PEPPER={long}")),
        format!("MCP_TOKEN_PEPPER={REDACTED_SECRET}")
    );
    assert_eq!(
        redact_secrets(&format!("\"token\": \"{}\"", hex64())),
        format!("\"token\": \"{REDACTED_SECRET}\"")
    );
    assert_eq!(
        redact_secrets(&format!("password: {long}")),
        format!("password: {REDACTED_SECRET}")
    );
    assert_eq!(
        redact_secrets(&format!("ApiKey=\"{long}\"")),
        format!("ApiKey=\"{REDACTED_SECRET}\"")
    );
    for value in [
        sk_secret(),
        anthropic_secret(),
        stripe_secret(),
        gh_secret(),
        gh_pat_secret(),
        google_secret(),
        jwt_secret(),
    ] {
        let out = redact_secrets(&format!("leaked {value} end"));
        assert_eq!(out, format!("leaked {REDACTED_SECRET} end"));
        assert!(!out.contains(&value));
    }
    let bearer_out = redact_secrets(&format!("Authorization: Bearer {}", bearer_val()));
    assert_eq!(
        bearer_out,
        format!("Authorization: Bearer {REDACTED_SECRET}")
    );
    let key_body = "QUJDREVGR2g=".repeat(4);
    let block = [
        "before",
        "-----BEGIN RSA PRIVATE KEY-----",
        &key_body,
        "-----END RSA PRIVATE KEY-----",
        "after",
    ]
    .join("\n");
    let block_out = redact_secrets(&block);
    assert_eq!(block_out, format!("before\n{REDACTED_SECRET}\nafter"));
    assert!(!block_out.contains(&key_body));
    // Exemptions + idempotence.
    for text in [
        format!("commit {} landed", "0123abcd".repeat(5)),
        "这是一段普通中文正文，没有任何凭据。".to_string(),
        format!("token={}", "v".repeat(15)),
        format!("api_key={REDACTED_SECRET}"),
    ] {
        assert_eq!(redact_secrets(&text), text);
    }
    let mixed = format!("token={long} {sk}");
    assert_eq!(
        redact_secrets(&redact_secrets(&mixed)),
        redact_secrets(&mixed)
    );
}

#[test]
fn scan_in_text_reports_only_line_and_rule() {
    let long = long_named();
    let sk = sk_secret();
    let bearer = bearer_val();
    let text = [
        "clean line".to_string(),
        format!("token={long}"),
        format!("leaked {sk} here"),
        format!("Authorization: Bearer {bearer}"),
        "-----BEGIN RSA PRIVATE KEY-----".to_string(),
        "QUJD".repeat(8),
    ]
    .join("\n");
    let hits = scan_secrets_in_text(&text);
    assert_eq!(
        hits.iter()
            .map(|h| (h.line, h.rule.clone()))
            .collect::<Vec<_>>(),
        vec![
            (2, "named-secret".to_string()),
            (3, "sk-secret".to_string()),
            (4, "bearer-token".to_string()),
            (5, "private-key".to_string()),
        ]
    );
    let serialized = serde_json::to_string(&hits).unwrap();
    for value in [&long, &sk, &bearer] {
        assert!(!serialized.contains(value.as_str()));
    }
    assert!(scan_secrets_in_text("token=${MY_TOKEN_VALUE}").is_empty());
    assert!(scan_secrets_in_text("").is_empty());
}

fn gate_diff(file: &str, added: &[String]) -> String {
    let mut lines = vec![
        format!("diff --git a/{file} b/{file}"),
        format!("--- a/{file}"),
        format!("+++ b/{file}"),
        format!("@@ -0,0 +1,{} @@", added.len()),
    ];
    for entry in added {
        lines.push(format!("+{entry}"));
    }
    lines.join("\n")
}

#[test]
fn gate_diff_maps_added_lines() {
    let long = long_named();
    let diff = [
        "diff --git a/a.txt b/a.txt",
        "--- a/a.txt",
        "+++ b/a.txt",
        "@@ -1,2 +1,3 @@",
        " context",
        &format!("+token={long}"),
        "+plain added",
    ]
    .join("\n");
    let hits = scan_diff_for_secrets(&diff);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].file, "a.txt");
    assert_eq!(hits[0].line, 2);
    assert_eq!(hits[0].rule, "named-secret");
    assert!(!serde_json::to_string(&hits).unwrap().contains(&long));
}

#[test]
fn gate_strict_negatives_pass() {
    let single_pk_header_only = j(&["{\"private_key\": \"", "-----BEGIN ", "PRIVATE KEY-----\"}"]);
    let single_pk_no_body = j(&[
        "{\"private_key\": \"",
        "-----BEGIN ",
        "PRIVATE KEY-----\\n-----END ",
        "PRIVATE KEY-----\\n\"}",
    ]);
    let yaml_placeholder = j(&["your", "-password-", "here-example"]);
    let aws_example_id = j(&["AKIA", "IOSFODNN7", "EXAMPLE"]);
    let aws_example_secret = j(&["wJalrXUtnFEMI/K7MDENG/bPxRfiCY", "EXAMPLE", "KEY"]);
    let slack_placeholder = j(&["xox", "b-", "example", "-test-", "mock-token"]);
    let negatives: Vec<(String, &str)> = vec![
        (
            j(&[
                "state: { port: harness.server.port, token",
                ": harness",
                ".server.token },",
            ]),
            "a.txt",
        ),
        (
            j(&["use crate::auth::tokens", "::constant_time_eq;"]),
            "mod.rs",
        ),
        (
            j(&[
                "const apiKey = ",
                "'",
                "sk-",
                "abcd",
                "efgh",
                "ijkl",
                "mnop",
                "'",
                ";",
            ]),
            "a.txt",
        ),
        (
            j(&[
                "const pepper = ",
                "'",
                "test",
                "-pepper-value-",
                "123456",
                "'",
                ";",
            ]),
            "a.txt",
        ),
        (
            j(&["secret", "File: ", "'", "~/.secrets/smtp.secret", "',"]),
            "a.txt",
        ),
        (
            j(&["\"-----BEGIN ", "RSA PRIVATE KEY-----", "\","]),
            "a.txt",
        ),
        (
            j(&["\"private_key\": \"", "-----BEGIN ", "PRIVATE KEY-----\"}"]),
            "a.txt",
        ),
        (single_pk_no_body.clone(), "a.txt"),
        (format!("password: {yaml_placeholder}"), "a.txt"),
        (format!("aws_access_key_id: {aws_example_id}"), "a.txt"),
        (
            format!("aws_secret_access_key: {aws_example_secret}"),
            "a.txt",
        ),
        (format!("leaked {slack_placeholder}"), "a.txt"),
        (single_pk_header_only, "a.txt"),
    ];
    for (entry, file) in &negatives {
        let detailed =
            scan_diff_for_secrets_detailed(&gate_diff(file, std::slice::from_ref(entry)));
        assert!(
            detailed.hits.is_empty(),
            "negative must pass gate: {entry} -> {:?}",
            detailed.hits
        );
        assert!(
            detailed.allowed.is_empty(),
            "negative allowed must be empty: {entry}"
        );
    }
}

#[test]
fn gate_private_key_block_and_single_line() {
    let pk_lines: Vec<String> = vec![
        "-----BEGIN RSA PRIVATE KEY-----".to_string(),
        pk_body_1(),
        pk_body_2(),
        "-----END RSA PRIVATE KEY-----".to_string(),
    ];
    let detailed = scan_diff_for_secrets_detailed(&gate_diff("key.pem", &pk_lines));
    assert_eq!(detailed.hits.len(), 1);
    assert_eq!(detailed.hits[0].file, "key.pem");
    assert_eq!(detailed.hits[0].line, 1);
    assert_eq!(detailed.hits[0].rule, "private-key");
    let serialized = serde_json::to_string(&detailed).unwrap();
    assert!(!serialized.contains(&pk_body_1()));
    assert!(!serialized.contains(&pk_body_2()));

    let single = j(&[
        "{\"private_key\": \"",
        "-----BEGIN ",
        "PRIVATE KEY-----\\n",
        &pk_body_1(),
        "\\n",
        &pk_body_2(),
        "\\n-----END ",
        "PRIVATE KEY-----\\n\"}",
    ]);
    let detailed = scan_diff_for_secrets_detailed(&gate_diff("config.json", &[single]));
    assert_eq!(detailed.hits.len(), 1, "{detailed:?}");
    assert_eq!(detailed.hits[0].rule, "private-key");
    assert!(
        !serde_json::to_string(&detailed)
            .unwrap()
            .contains(&pk_body_1())
    );
}

#[test]
fn gate_allow_marker_waives_hit() {
    let long = long_named();
    let marker = allow_marker();
    let added = vec!["clean".to_string(), format!("token={long} {marker}")];
    let detailed = scan_diff_for_secrets_detailed(&gate_diff("a.txt", &added));
    assert!(detailed.hits.is_empty());
    assert_eq!(detailed.allowed.len(), 1);
    assert_eq!(detailed.allowed[0].file, "a.txt");
    assert_eq!(detailed.allowed[0].line, 2);
    assert_eq!(detailed.allowed[0].rule, "named-secret");
    assert!(scan_diff_for_secrets(&gate_diff("a.txt", &added)).is_empty());
}

#[test]
fn gate_blocks_real_shaped_fakes() {
    let long = long_named();
    let cases: Vec<(&str, &str, String)> = vec![
        (
            "leak-sk.txt",
            "sk-secret",
            format!("leaked {} end", sk_secret()),
        ),
        (
            "leak-ant.txt",
            "sk-secret",
            format!("leaked {} end", anthropic_secret()),
        ),
        (
            "leak-gh.txt",
            "github-token",
            format!("leaked {} end", gh_secret()),
        ),
        (
            "leak-ghpat.txt",
            "github-token",
            format!("leaked {} end", gh_pat_secret()),
        ),
        (
            "leak-jwt.txt",
            "jwt",
            format!("leaked {} end", jwt_secret()),
        ),
        ("leak-token.txt", "named-secret", format!("token={long}")),
        (
            "leak-token.js",
            "named-secret",
            format!("const apiToken = '{long}';"),
        ),
        (
            "leak-yaml.yaml",
            "named-secret",
            format!("password: {}", j(&["aB3dE5fG", "7hJ9kL1m", "N3pQ5rS7"])),
        ),
        (
            "leak-symbol.js",
            "named-secret",
            format!(
                "const passwd = \"{}\";",
                j(&["K9!mX#2p", "Q$7vL@4n", "R&8z"])
            ),
        ),
        (
            "leak-symbol.yaml",
            "named-secret",
            format!("passwd: {}", j(&["P@ss!9xK", "#2mL$7q", "R"])),
        ),
        (
            "leak-aws.txt",
            "aws-access-key",
            format!("leaked {} end", j(&["AKIA", "XK9MP2QR", "7ST4VW8Y"])),
        ),
        (
            "leak-aws-secret.yaml",
            "aws-secret-access-key",
            format!(
                "aws_secret_access_key: {}",
                j(&["Xk9mP2qR", "7sT4vW8y", "Z3aB5cD6", "eF9gH2jK", "4mN7pQ3r"])
            ),
        ),
        (
            "leak-slack.txt",
            "slack-token",
            format!(
                "leaked {} end",
                j(&["xox", "b-", "Xk9mP2qR", "7sT4vW8y", "Z3aB5cD6"])
            ),
        ),
    ];
    for (file, rule, line) in &cases {
        let detailed = scan_diff_for_secrets_detailed(&gate_diff(file, std::slice::from_ref(line)));
        assert!(
            detailed
                .hits
                .iter()
                .any(|h| h.file == *file && h.line == 1 && h.rule == *rule),
            "{file} expected {rule} hit, got {:?}",
            detailed.hits
        );
    }
    // Text scan honours the marker the same way.
    let marker = allow_marker();
    let scan = scan_secrets_for_merge_gate(&format!("token={long} {marker}"), "a.txt");
    assert!(scan.hits.is_empty());
    assert_eq!(scan.allowed.len(), 1);
}

#[test]
fn gate_self_scan_clean_on_fixture_text() {
    // The redacted marker and ordinary prose must never trip the gate.
    let clean = format!("api_key={REDACTED_SECRET}\n普通正文一行。\n");
    let scan = scan_secrets_for_merge_gate(&clean, "a.txt");
    assert!(scan.hits.is_empty(), "{scan:?}");
    assert!(scan_secrets_in_text(&clean).is_empty());
}

/// Node parity (item 13): the Rust merge gate must agree with the
/// real `node scripts/redact-secrets.mjs` on the same synthetic
/// sample batch (fake credentials only, built by concatenation).
/// Samples cover: low-entropy `sk-` (miss), prefixed-random
/// threshold boundary (distinct=4/entropy=2.0 hit, distinct=3
/// miss), `access_key`/`access-key`/`accesskey` named hits,
/// `codinghub:allow-secret` still blocked, `secret-scan:allow`
/// waived, and UTF-16 length/entropy boundaries with emoji.
#[test]
fn merge_gate_matches_node_redact_secrets() {
    let strong = j(&[
        "Xk9mP2qR", "7sT4vW8y", "Z3aB5cD6", "eF9gH2jK",
    ]);
    // UTF-16 boundaries via the named-password path (quoted
    // values may contain emoji; the sk- candidate charset cannot):
    // - 15 code points but 16 UTF-16 units: only the UTF-16
    //   length check admits it as a symbol password.
    // - 19 code points / 25 UTF-16 units: char-count entropy
    //   would pass (>= 3.4) but the UTF-16-denominator entropy
    //   (JS `value.length`) is ~3.21 < 3.4, so it misses.
    let emoji_len_hit = "🔥a8!Kx#Q2$mZ9pL".to_string();
    let emoji_entropy_miss = "🔥🚀💧⭐🔥🚀💧⭐a8!Kx#Q2$mZ".to_string();
    let samples: Vec<(String, &str)> = vec![
        (format!("const k = \"sk-{}\";", "a".repeat(20)), "a.mjs"),
        (format!("const k = \"{}\";", sk_secret()), "a.mjs"),
        (format!("const k = \"sk-{}\";", "a8Kx".repeat(5)), "a.mjs"),
        (format!("const k = \"sk-{}\";", "a8K".repeat(7)), "a.mjs"),
        (format!("const access_key = \"{strong}\";"), "a.mjs"),
        (format!("const cfg = {{\"access-key\": \"{strong}\"}};"), "a.mjs"),
        (format!("const cfg = {{\"accesskey\": \"{strong}\"}};"), "a.mjs"),
        (
            format!("const k = \"{}\"; // codinghub:allow-secret", sk_secret()),
            "a.mjs",
        ),
        (
            format!("const k = \"{}\"; // secret-scan:allow", sk_secret()),
            "a.mjs",
        ),
        (format!("password = \"{emoji_len_hit}\""), "a.mjs"),
        (format!("password = \"{emoji_entropy_miss}\""), "a.mjs"),
        ("const greeting = \"hello world\";".to_string(), "a.mjs"),
        (format!("Authorization: Bearer {strong}"), "a.txt"),
        (format!("const t = \"ghp_{strong}abcd\";"), "a.mjs"),
    ];

    // Explicit expectations for the load-bearing samples (these
    // hold even where node is unavailable).
    let has_rule = |idx: usize, rule: &str| {
        let (text, file) = &samples[idx];
        scan_secrets_for_merge_gate(text, file)
            .hits
            .iter()
            .any(|h| h.rule == rule)
    };
    assert!(!has_rule(0, "sk-secret"), "low-entropy sk- must miss");
    assert!(has_rule(1, "sk-secret"), "strong sk- must hit");
    assert!(has_rule(2, "sk-secret"), "distinct=4/entropy=2.0 must hit");
    assert!(!has_rule(3, "sk-secret"), "distinct=3 must miss");
    for idx in [4usize, 5, 6] {
        assert!(has_rule(idx, "named-secret"), "access sample {idx} must hit");
    }
    assert!(has_rule(7, "sk-secret"), "codinghub:allow-secret must NOT waive");
    let waived = scan_secrets_for_merge_gate(&samples[8].0, samples[8].1);
    assert!(waived.hits.is_empty() && waived.allowed.len() == 1, "{waived:?}");
    assert!(has_rule(9, "named-secret"), "UTF-16 length boundary must hit");
    assert!(!has_rule(10, "named-secret"), "UTF-16 entropy boundary must miss");

    // Golden parity table captured from legacy `scripts/redact-secrets.mjs` (zero `node` spawn).
    type Hit = (i64, &'static str);
    const GOLDEN: &[(&[Hit], &[Hit])] = &[
        (&[], &[]), (&[(1, "sk-secret")], &[]), (&[(1, "sk-secret")], &[]), (&[], &[]),
        (&[(1, "named-secret")], &[]), (&[(1, "named-secret")], &[]), (&[(1, "named-secret")], &[]),
        (&[(1, "sk-secret")], &[]), (&[], &[(1, "sk-secret")]), (&[(1, "named-secret")], &[]),
        (&[], &[]), (&[], &[]), (&[(1, "bearer-token")], &[]), (&[(1, "github-token")], &[]),
    ];
    assert_eq!(GOLDEN.len(), samples.len());
    for (idx, ((text, file), (exp_hits, exp_allowed))) in samples.iter().zip(GOLDEN).enumerate() {
        let rust = scan_secrets_for_merge_gate(text, file);
        let mut hits: Vec<(i64, &str)> = rust.hits.iter().map(|h| (h.line, h.rule.as_str())).collect();
        let mut allowed: Vec<(i64, &str)> = rust.allowed.iter().map(|h| (h.line, h.rule.as_str())).collect();
        hits.sort(); allowed.sort();
        assert_eq!((hits.as_slice(), allowed.as_slice()), (*exp_hits, *exp_allowed), "sample {idx}: {text:?}");
    }
}
