//! Port of all 5 original Codex property tests from `work/ovis/server/`:
//! - `codex.parser.property.test.ts`
//! - `codex.paths.property.test.ts`
//! - `codex.rollout-source.property.test.ts`
//! - `codex.stored-drive.property.test.ts`
//! - `codex.stored-prefix.property.test.ts`

use std::fs;

use ovis_codex_rollout_parser::{
    CodexTurnEnd, ConversationPart, PathStyle, TextPhase, TurnRole, codex_rollout_path,
    codex_turn_end, last_finished_answer, parse_codex_transcript, rollout_inside_store_with_style,
    stored_cwd_condition, stored_cwds,
};
use serde_json::json;
use tempfile::TempDir;

/// Simple deterministic xorshift64* PRNG for reproducible property tests (zero external deps).
struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    fn next_range(&mut self, min: usize, max_inclusive: usize) -> usize {
        let span = max_inclusive - min + 1;
        min + (self.next_u64() as usize % span)
    }

    fn folder_name(&mut self) -> String {
        const UNITS: &[char] = &['a', 'Z', '7', '-', '한', 'é'];
        let len = self.next_range(1, 10);
        (0..len)
            .map(|_| UNITS[self.next_range(0, UNITS.len() - 1)])
            .collect()
    }

    fn hex12(&mut self) -> String {
        const HEX: &[char] = &['0', '1', '2', '3', 'a', 'b', 'c', 'd', 'e', 'f'];
        (0..12)
            .map(|_| HEX[self.next_range(0, HEX.len() - 1)])
            .collect()
    }
}

/// Port of `codex.parser.property.test.ts`:
/// Verifies parsing of multi-turn Codex rollouts with `item_completed` UserMessage,
/// `response_item` assistant `final_answer`, and `task_complete` (`last_agent_message`),
/// including distinguishing the active turn's final answer from a competing superseded history.
#[test]
fn property_parser_multiturn_final_answer_and_turn_end() {
    let mut rng = Rng::new(0x2699);
    for _ in 0..100 {
        let task = rng.next_range(1, 999);
        let reverse = rng.next_bool();
        let prompt = "Start the local development server.";
        let address = format!("http://127.0.0.1:{}", 4000 + task);
        let answer = format!(
            "The local server is ready. [{address}]({address}) is the address.\n\nUse a development account to sign in."
        );

        let make_turn = |id: &str, asked: &str, said: &str| -> String {
            let l1 = json!({
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "turn_id": id,
                    "item": { "type": "UserMessage", "content": [{ "text": asked }] }
                }
            });
            let l2 = json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": [{ "type": "output_text", "text": said }]
                }
            });
            let l3 = json!({
                "type": "event_msg",
                "payload": {
                    "type": "task_complete",
                    "turn_id": id,
                    "last_agent_message": said
                }
            });
            format!("{l1}\n{l2}\n{l3}")
        };

        let owner_text = make_turn("own-1", prompt, &answer);
        let old_turn = make_turn(
            "other-1",
            prompt,
            "The lockfile tracks several libraries that were not changed by the parser update.",
        );
        let newer_other = make_turn(
            "other-2",
            "Summarize the release notes.",
            "The release contains fixes for desktop reconnects and for reviewing generated patches on a phone.",
        );
        let other_text = format!("{old_turn}\n{newer_other}");

        let candidates = if reverse {
            [("other", other_text.as_str()), ("own", owner_text.as_str())]
        } else {
            [("own", owner_text.as_str()), ("other", other_text.as_str())]
        };

        for (name, text) in candidates {
            let turns = parse_codex_transcript(text, 100);
            assert_eq!(codex_turn_end(text), Some(CodexTurnEnd::Answered));
            if name == "own" {
                assert_eq!(turns.len(), 1);
                assert_eq!(turns[0].role, TurnRole::Assistant);
                assert_eq!(
                    turns[0].parts,
                    vec![ConversationPart::Text {
                        text: answer.clone(),
                        phase: Some(TextPhase::FinalAnswer),
                        failed: None,
                    }]
                );
                assert_eq!(last_finished_answer(text).as_deref(), Some(answer.as_str()));
            } else {
                // Both assistant turns merge into 1 assistant turn with 2 final_answer parts
                // because there is no user_message event between them.
                assert_eq!(turns.len(), 1);
                assert_eq!(turns[0].parts.len(), 2);
                assert_ne!(last_finished_answer(text).as_deref(), Some(answer.as_str()));
            }
        }
    }
}

/// Port of `codex.paths.property.test.ts`:
/// Verifies rollout parsing of agent messages containing local markdown links with spaced/Unicode
/// paths (both bracketed `<...>` and plain) and store-boundary containment on POSIX/Windows styles.
#[test]
fn property_paths_local_links_and_store_boundaries() {
    let mut rng = Rng::new(0x2417);
    for _ in 0..100 {
        let parent = rng.folder_name();
        let child = rng.folder_name();
        let bracketed = rng.next_bool();

        let answer = "I verified the exported report against the baseline and documented the measurements and expected variation";
        let filename = format!("{child} notes/report.md");
        let path = format!("/work/{parent} project/{filename}");
        let target = if bracketed {
            format!("<{path}>")
        } else {
            path.clone()
        };
        let message = format!("{answer} [Daily report]({target})");
        let line = json!({
            "type": "event_msg",
            "payload": {
                "type": "agent_message",
                "message": message
            }
        })
        .to_string();

        let turns = parse_codex_transcript(&line, 100);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].role, TurnRole::Assistant);
        assert_eq!(
            turns[0].parts,
            vec![ConversationPart::Text {
                text: message,
                phase: None,
                failed: None,
            }]
        );

        // Also verify POSIX & Windows store boundary invariance for Unicode/spaced folder names.
        let posix_root = format!("/work/{parent} project/sessions");
        let posix_file = format!("{posix_root}/{child} notes/rollout.jsonl");
        assert!(rollout_inside_store_with_style(
            &posix_root,
            &posix_file,
            PathStyle::Posix
        ));
        assert!(!rollout_inside_store_with_style(
            &posix_root,
            &format!("/work/{parent} project/sessions-other/{child}.jsonl"),
            PathStyle::Posix
        ));

        let win_root = format!(r"\\?\d:\work\{parent} project\sessions");
        let win_file = format!(r"D:\work\{parent} project\sessions\{child} notes\rollout.jsonl");
        assert!(rollout_inside_store_with_style(
            &win_root,
            &win_file,
            PathStyle::Windows
        ));
    }
}

/// Port of `codex.rollout-source.property.test.ts`:
/// A Codex rollout opens for interactive sources (`cli`, `vscode`), not non-interactive `exec`.
#[test]
fn property_rollout_source_interactive_vs_exec() {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    let sessions = root.join("sessions");
    fs::create_dir_all(&sessions).expect("create sessions dir");

    let mut rng = Rng::new(0x1592);
    for _ in 0..100 {
        let tail = rng.hex12();
        let source = if rng.next_bool() { "cli" } else { "vscode" };
        let id = format!("79daef08-fe95-4436-a212-{tail}");
        let path = sessions.join(format!("rollout-2026-11-04T10-15-00-{id}.jsonl"));

        let write_rollout = |origin: &str| {
            let line = format!(
                "{}\n",
                json!({ "type": "session_meta", "payload": { "id": id, "source": origin } })
            );
            fs::write(&path, line).expect("write rollout");
        };

        write_rollout(source);
        let expected = fs::canonicalize(&path).expect("canonicalize");
        assert_eq!(
            codex_rollout_path(&path, root).expect("codex_rollout_path"),
            Some(expected)
        );

        write_rollout("exec");
        assert_eq!(
            codex_rollout_path(&path, root).expect("codex_rollout_path"),
            None
        );
    }
}

/// Port of `codex.stored-drive.property.test.ts`:
/// Codex's stored cwd lookup covers both drive letter cases without changing folder case.
#[test]
fn property_stored_drive_letter_cases() {
    let mut rng = Rng::new(0x0714);
    for _ in 0..100 {
        let parent = rng.folder_name();
        let child = rng.folder_name();
        let prefixed = rng.next_bool();

        let suffix = format!(r":\Site-{parent}\{child}");
        let lower = format!("d{suffix}");
        let upper = format!("D{suffix}");
        let windows_prefix = r"\\?\";
        let cwd = if prefixed {
            format!("{windows_prefix}{lower}")
        } else {
            lower.clone()
        };

        let mut actual = stored_cwd_condition(&cwd).params;
        actual.sort();
        let mut expected = vec![
            lower.clone(),
            upper.clone(),
            format!("{windows_prefix}{lower}"),
            format!("{windows_prefix}{upper}"),
        ];
        expected.sort();
        assert_eq!(actual, expected);
    }
}

/// Port of `codex.stored-prefix.property.test.ts`:
/// Prefixed and plain Windows directory spellings find the same stored Codex cwd variants.
#[test]
fn property_stored_prefix_variants() {
    let mut rng = Rng::new(0x0582);
    for _ in 0..100 {
        let parent = rng.folder_name();
        let child = rng.folder_name();
        let unc = rng.next_bool();

        let tail = format!(r"{parent}\{child}");
        let plain = if unc {
            format!(r"\\host\{tail}")
        } else {
            format!(r"d:\{tail}")
        };
        let prefixed = if unc {
            format!(r"\\?\UNC\host\{tail}")
        } else {
            format!(r"\\?\{plain}")
        };

        assert_eq!(stored_cwds(&prefixed), [plain.clone(), prefixed.clone()]);
        assert_eq!(stored_cwds(&plain), [plain, prefixed]);
    }
}
