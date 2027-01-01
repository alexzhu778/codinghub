use ovis_agent_rules::agent_name::{free_agent_name, is_agent_name, AGENT_NAME_MAX_LENGTH};

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound
    }

    fn next_bool(&mut self) -> bool {
        (self.next() & 1) == 1
    }
}

// Original: "agent naming finds the first available suffix without exceeding the protocol's name limit (#328)"
#[test]
fn agent_naming_finds_the_first_available_suffix_without_exceeding_the_protocols_name_limit() {
    let alphabet = ['a', 'z', '-', '_', '0', '9'];
    let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);

    for _ in 0..500 {
        let tail_len = rng.next_usize(32);
        let mut name = String::with_capacity(1 + tail_len);
        name.push('a');
        for _ in 0..tail_len {
            name.push(alphabet[rng.next_usize(alphabet.len())]);
        }

        let occ_len = rng.next_usize(31);
        let occupied: Vec<bool> = (0..occ_len).map(|_| rng.next_bool()).collect();
        let available = occupied.iter().position(|&taken| !taken);
        let suffix = format!("-{}", 2 + available.unwrap_or(occupied.len()));

        let mut taken: Vec<String> = occupied
            .iter()
            .enumerate()
            .filter_map(|(index, &present)| {
                if !present {
                    return None;
                }
                let tail = format!("-{}", index + 2);
                let prefix_len = AGENT_NAME_MAX_LENGTH - tail.len();
                let prefix: String = name.chars().take(prefix_len).collect();
                Some(format!("{prefix}{tail}"))
            })
            .collect();

        let mut input: Vec<Option<&str>> = taken.iter().rev().map(|s| Some(s.as_str())).collect();
        input.push(Some(name.as_str()));
        input.push(None);

        let next = free_agent_name(&name, input);
        let expected_prefix: String = name
            .chars()
            .take(AGENT_NAME_MAX_LENGTH - suffix.len())
            .collect();
        let expected = format!("{expected_prefix}{suffix}");

        assert_eq!(next, expected);
        assert!(is_agent_name(&next));
        assert!(!taken.contains(&next));
        taken.clear();
    }
}
