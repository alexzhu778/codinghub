use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_claude_history_artifacts::claude_plan::{ClaudePlanFile, TAIL_BYTES, claude_plan_file};
use serde_json::json;

const SESSION: &str = "0b8e6f0e-8d3f-4c1a-9a53-6c2b7a1d9e42";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn store(slugs: &[&str], plans: &[(&str, &str)]) -> (TempDir, PathBuf) {
    let root = TempDir::new("herdr-claude-plan-");
    let config = root.path();
    fs::create_dir_all(config.join("projects").join("-work")).unwrap();
    fs::create_dir_all(config.join("plans")).unwrap();
    let transcript = config
        .join("projects")
        .join("-work")
        .join(format!("{SESSION}.jsonl"));
    let mut body = String::new();
    for slug in slugs {
        body.push_str(&json!({ "type": "user", "sessionId": SESSION, "slug": slug }).to_string());
        body.push('\n');
    }
    fs::write(&transcript, body).unwrap();
    for (name, text) in plans {
        fs::write(config.join(name), text).unwrap();
    }
    (root, transcript)
}

// Original test 1: "reads the plan file the session's slug names, in the transcript's own config dir"
#[test]
fn reads_the_plan_file_the_sessions_slug_names_in_the_transcripts_own_config_dir() {
    let (root, transcript) = store(
        &["mellow-purring-pike"],
        &[("plans/mellow-purring-pike.md", "# Plan\n\n1. Step one\n")],
    );
    assert_eq!(
        claude_plan_file(&transcript),
        Some(ClaudePlanFile {
            path: root.path().join("plans").join("mellow-purring-pike.md"),
            text: "# Plan\n\n1. Step one\n".to_owned(),
        })
    );
}

// Original test 2: "takes the last slug when the session's slug changed"
#[test]
fn takes_the_last_slug_when_the_sessions_slug_changed() {
    let (_root, transcript) = store(
        &["old-slug", "new-slug"],
        &[("plans/old-slug.md", "old"), ("plans/new-slug.md", "new")],
    );
    assert_eq!(
        claude_plan_file(&transcript).map(|p| p.text),
        Some("new".to_owned())
    );
}

// Original test 3: "finds the slug behind the large lines that carry none"
#[test]
fn finds_the_slug_behind_the_large_lines_that_carry_none() {
    let (_root, transcript) = store(
        &["mellow-purring-pike"],
        &[("plans/mellow-purring-pike.md", "# Plan\n")],
    );
    let request = json!({
        "type": "api-request",
        "sessionId": SESSION,
        "body": "x".repeat(100 * 1024),
    })
    .to_string();
    let mut f = OpenOptions::new().append(true).open(&transcript).unwrap();
    writeln!(f, "{request}\n{request}\n{request}").unwrap();
    assert_eq!(
        claude_plan_file(&transcript).map(|p| p.text),
        Some("# Plan\n".to_owned())
    );
}

// Original test 4: "is null without a slug, a plan file or any text in it"
#[test]
fn is_null_without_a_slug_a_plan_file_or_any_text_in_it() {
    let (_r1, t1) = store(&[], &[]);
    assert_eq!(claude_plan_file(&t1), None);

    let (_r2, t2) = store(&["no-file"], &[]);
    assert_eq!(claude_plan_file(&t2), None);

    let (_r3, t3) = store(&["blank"], &[("plans/blank.md", "  \n")]);
    assert_eq!(claude_plan_file(&t3), None);

    let missing = std::env::temp_dir()
        .join("herdr-claude-plan-missing")
        .join(format!("{SESSION}.jsonl"));
    assert_eq!(claude_plan_file(&missing), None);
}

// Original test 5: "never reads outside the plans folder"
#[test]
fn never_reads_outside_the_plans_folder() {
    let (_root, transcript) = store(&["../secret"], &[("secret.md", "not a plan")]);
    assert_eq!(claude_plan_file(&transcript), None);
}

// Original property test: "Claude finds the current plan despite large newer records without a plan slug (#1198)"
#[test]
fn property_claude_finds_the_current_plan_despite_large_newer_records_without_a_plan_slug() {
    let root = TempDir::new("ovis-claude-plan-property-");
    let folder = root.path().join("projects").join("-work");
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir_all(root.path().join("plans")).unwrap();
    let transcript = folder.join(format!("{SESSION}.jsonl"));

    // Deterministic PRNG covering bytes in [90_000, 145_000] and count in [3, 5]
    let mut state: u64 = 0x5EED_1198;
    let mut next_u64 = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        state
    };
    for _ in 0..30 {
        let bytes = 90_000 + (next_u64() as usize % (145_000 - 90_000 + 1));
        let count = 3 + (next_u64() as usize % 3);
        let slug = format!("plan-{bytes}-{count}");
        let plan = root.path().join("plans").join(format!("{slug}.md"));
        let text = format!("# Plan {bytes}\n");
        fs::write(&plan, &text).unwrap();
        let last_prompt = json!({ "type": "user", "sessionId": SESSION, "slug": slug }).to_string();
        let request =
            json!({ "type": "api-request", "sessionId": SESSION, "body": "x".repeat(bytes) })
                .to_string();
        let mut content =
            String::with_capacity(last_prompt.len() + 1 + (request.len() + 1) * count);
        content.push_str(&last_prompt);
        content.push('\n');
        for _ in 0..count {
            content.push_str(&request);
            content.push('\n');
        }
        fs::write(&transcript, content).unwrap();
        assert_eq!(
            claude_plan_file(&transcript),
            Some(ClaudePlanFile { path: plan, text })
        );
    }
}

// Boundary tests for mutation resilience
#[test]
fn rejects_unsafe_slugs_and_respects_js_whitespace_and_tail_limit() {
    // Uppercase, leading/trailing hyphen, double hyphen, empty slug all rejected
    for bad in ["Bad-Slug", "-leading", "trailing-", "a--b", "", "a/b"] {
        let (_root, transcript) = store(&[bad], &[("plans/bad.md", "content")]);
        assert_eq!(claude_plan_file(&transcript), None, "slug={bad}");
    }

    // U+0085 NEL is NOT JS whitespace, so a plan file containing only "\u{0085}" is NOT blank!
    let (root, transcript) = store(&["nel-plan"], &[("plans/nel-plan.md", "\u{0085}")]);
    assert_eq!(
        claude_plan_file(&transcript),
        Some(ClaudePlanFile {
            path: root.path().join("plans").join("nel-plan.md"),
            text: "\u{0085}".to_owned(),
        })
    );

    // A slug pushed past TAIL_BYTES (1 MiB) is not found
    let (_root, transcript) = store(&["too-old"], &[("plans/too-old.md", "hidden")]);
    let pad = "x".repeat(TAIL_BYTES as usize + 16);
    let mut f = OpenOptions::new().append(true).open(&transcript).unwrap();
    writeln!(f, "{pad}").unwrap();
    assert_eq!(claude_plan_file(&transcript), None);
}
