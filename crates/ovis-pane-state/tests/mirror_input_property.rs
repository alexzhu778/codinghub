use ovis_pane_state::mirror_input::mirror_input;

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

    fn next_range(&mut self, min: usize, max_inclusive: usize) -> usize {
        min + (self.next_u64() as usize % (max_inclusive - min + 1))
    }
}

#[test]
// Original: "a multilined mirror paste gets exactly one enclosing frame only when an agent is present (#290)"
fn multilined_mirror_paste_gets_exactly_one_enclosing_frame_only_when_agent_present() {
    let units = ["a", "x", "한", "😀", " ", "\t"];
    let seps = ["\r", "\n", "\r\n"];
    let mut rng = XorShift64(0x9e37_79b9_7f4a_7c15);

    for _ in 0..500 {
        let line_count = rng.next_range(2, 8);
        let mut lines = Vec::with_capacity(line_count);
        for _ in 0..line_count {
            let len = rng.next_range(1, 15);
            let mut s = String::new();
            for _ in 0..len {
                let idx = rng.next_range(0, units.len() - 1);
                s.push_str(units[idx]);
            }
            lines.push(s);
        }
        let sep = seps[rng.next_range(0, seps.len() - 1)];
        let has_agent = (rng.next_u64() & 1) == 1;
        let raw = lines.join(sep);

        let encode = |text: &str| {
            mirror_input(text, || -> Result<Option<String>, ()> {
                Ok(if has_agent {
                    Some("gjc".to_string())
                } else {
                    None
                })
            })
        };

        let framed = encode(&raw);
        let expected = if has_agent {
            format!("\x1b[200~{raw}\x1b[201~")
        } else {
            raw.clone()
        };
        assert_eq!(framed, expected);
        assert_eq!(encode(&framed), framed);
    }
}
