use ovis_core_composer_input::{close_backslash, close_mention, submit_framing};

/// Deterministic xorshift64* PRNG for property tests (no external rand dependency).
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn gen_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

fn gen_text(rng: &mut Rng) -> String {
    const UNITS: &[&str] = &["a", " ", "한", "😀", "\\", "\t", "\r"];
    let len = rng.gen_range(36);
    let mut out = String::new();
    for _ in 0..len {
        out.push_str(UNITS[rng.gen_range(UNITS.len())]);
    }
    out
}

#[test]
fn final_backslash_separated_from_enter_without_changing_framing_for_claude_and_pi() {
    for (agent, seed) in [("claude", 2278u64), ("pi", 4100u64)] {
        let mut rng = Rng(seed);
        for _ in 0..250 {
            let before = gen_text(&mut rng);
            let slashes = 1 + rng.gen_range(7);
            let framed = rng.gen_bool();
            let body = format!("{before}{}", "\\".repeat(slashes));
            let wrap = |value: &str| {
                if framed {
                    format!("\x1b[200~{value}\x1b[201~")
                } else {
                    value.to_owned()
                }
            };
            let closed = close_backslash(Some(agent), &wrap(&body));
            assert_eq!(closed, wrap(&format!("{body} ")));
            assert_eq!(close_backslash(Some(agent), &closed), closed);
            assert_eq!(
                close_backslash(Some(agent), &wrap(&format!("{body}x"))),
                wrap(&format!("{body}x"))
            );
        }
    }
}

#[test]
fn close_mention_idempotent_and_preserves_paste_framing() {
    let mut rng = Rng(9001);
    for _ in 0..200 {
        let framed = rng.gen_bool();
        let prefix = if rng.gen_bool() { "check " } else { "" };
        let body = format!("{prefix}@file_{}.rs", rng.gen_range(1000));
        let wrapped = if framed {
            format!("\x1b[200~{body}\x1b[201~")
        } else {
            body.clone()
        };
        let once = close_mention(&wrapped);
        let expected = if framed {
            format!("\x1b[200~{body} \x1b[201~")
        } else {
            format!("{body} ")
        };
        assert_eq!(once, expected);
        assert_eq!(close_mention(&once), once);
    }
}

#[test]
fn submit_framing_roundtrips_canonical_text_and_payload() {
    let mut rng = Rng(1337);
    const CHARS: &[&str] = &["a", "b", " ", "\t", "\n", "\r\n", "한", "🙂"];
    for _ in 0..200 {
        let len = 1 + rng.gen_range(40);
        let mut raw = String::new();
        for _ in 0..len {
            raw.push_str(CHARS[rng.gen_range(CHARS.len())]);
        }
        let expected_text = raw
            .trim_end_matches(['\r', '\n'])
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let body = expected_text.replace('\n', "\r");
        let wrapped = format!("\x1b[200~{body}\x1b[201~");
        let typed = rng.gen_bool();
        assert_eq!(
            submit_framing(&raw, &body, typed).unwrap().text,
            expected_text
        );
        assert_eq!(
            submit_framing(&raw, &wrapped, typed).unwrap().text,
            expected_text
        );
    }
}
