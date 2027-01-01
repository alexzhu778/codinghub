//! 1:1 port of `server/claude-store.paths.property.test.ts`.

use std::fs;

use ovis_claude_store::{ClaudeStore, LocalRuntime};
use tempfile::TempDir;

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_folder(&mut self) -> String {
        const UNITS: &[char] = &['a', 'Z', '7', '-', '한', 'é'];
        let len = 1 + (self.next_u64() as usize % 10);
        let mut out = String::new();
        for _ in 0..len {
            out.push(UNITS[(self.next_u64() as usize) % UNITS.len()]);
        }
        out
    }
}

/// Original test: "Claude finds the reported session even when its project folder has a different spelling (#146)"
#[test]
fn claude_finds_reported_session_when_project_folder_has_different_spelling_146() {
    let root = TempDir::new().unwrap();
    let store = ClaudeStore::new(LocalRuntime::new());
    let mut rng = XorShift64(0x1234_5678_9abc_def0);
    let session = "79daef08-fe95-4436-a212-13dabc9aa20f";

    for i in 0..50 {
        let project = rng.gen_folder();
        let cwd = rng.gen_folder();
        let home = root.path().join(format!("sample-{i}"));
        let project_dir = home
            .join(".claude")
            .join("projects")
            .join(format!("renamed-{project}"));
        let transcript = project_dir.join(format!("{session}.jsonl"));
        fs::create_dir_all(&project_dir).unwrap();
        let line = serde_json::json!({
            "type": "user",
            "sessionId": session,
            "message": { "role": "user", "content": "hello" }
        });
        fs::write(&transcript, format!("{line}\n")).unwrap();

        let cwd_path = format!("/work/{cwd}");
        let found = store
            .claude_transcript_file(
                home.to_str().unwrap(),
                session,
                &[Some(cwd_path.as_str())],
                None,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(found.as_deref(), Some(transcript.to_str().unwrap()));

        fs::remove_dir_all(&home).unwrap();
        store.forget_claude_sessions();
    }
}
