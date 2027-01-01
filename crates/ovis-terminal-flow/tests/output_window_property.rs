use ovis_terminal_flow::output_window::{wire_bytes, wire_bytes_utf16, ReplayBuffer};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 32) as u32
    }
    fn range(&mut self, min: usize, max_inclusive: usize) -> usize {
        min + (self.next_u32() as usize) % (max_inclusive - min + 1)
    }
}

// 1. "a joiner needs a repaint exactly when a UTF-8 stream has lost bytes from its beginning (#1323)"
#[test]
fn joiner_needs_repaint_exactly_when_utf8_stream_lost_bytes_from_beginning_1323() {
    let chars = ["a", "é", "한", "😀"];
    let mut rng = Rng::new(0x1323_0001);
    for _ in 0..300 {
        let num_parts = rng.range(1, 8);
        let limit = rng.range(1, 32);
        let mut replay = ReplayBuffer::new(limit);
        let mut received = String::new();
        for _ in 0..num_parts {
            let len = rng.range(1, 8);
            let mut part = String::new();
            for _ in 0..len {
                part.push_str(chars[rng.range(0, chars.len() - 1)]);
            }
            replay.append(&part);
            received.push_str(&part);
            assert_eq!(replay.truncated(), received.len() > limit);
        }
    }
}

// 2. "late joiner retains the last modifyOtherKeys level despite truncation, read boundaries and resets (#471)"
#[test]
fn late_joiner_retains_last_modify_other_keys_level_despite_truncation_471() {
    let mut rng = Rng::new(0x0471_0002);
    for _ in 0..300 {
        let cmd_count = rng.range(0, 8);
        let mut levels = Vec::with_capacity(cmd_count + 1);
        for _ in 0..cmd_count {
            levels.push(rng.range(0, 2));
        }
        let final_level = rng.range(1, 2);
        levels.push(final_level);
        let limit = rng.range(1, 24);

        let mut replay = ReplayBuffer::new(limit);
        let stream: String = levels
            .iter()
            .map(|&level| {
                if level > 0 {
                    format!("\x1b[>4;{level}m")
                } else {
                    "\x1b[>4n".to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("a");
        for ch in stream.chars() {
            let mut buf = [0u8; 4];
            replay.append(ch.encode_utf8(&mut buf));
        }
        let tail = "z".repeat(limit);
        replay.append(&tail);
        assert_eq!(replay.text(), format!("\x1b[>4;{final_level}m{tail}"));
        replay.append(&format!("\x1b[>4n{tail}"));
        assert_eq!(replay.text(), tail);
    }
}

// 3. "wireBytes matches Buffer.byteLength(JSON.stringify(text)) across ASCII, controls, escapes, Unicode, and lone surrogates"
#[test]
fn wire_bytes_matches_json_stringify_byte_length_across_ascii_controls_unicode_and_surrogates() {
    // Part A: valid UTF-8 strings compared against serde_json::to_string(text).len()
    let utf8_units = [
        "\x00", "\x08", "\t", "\n", "\x0c", "\r", "\x1f", "\"", "\\", "\u{2028}", "\u{2029}", "한",
        "😀", "a", "Z", " ", "\x1b", "é",
    ];
    let mut rng = Rng::new(0x9999_0003);
    for _ in 0..400 {
        let count = rng.range(0, 16);
        let mut text = String::new();
        for _ in 0..count {
            text.push_str(utf8_units[rng.range(0, utf8_units.len() - 1)]);
        }
        let expected = serde_json::to_string(&text).unwrap().len();
        assert_eq!(wire_bytes(&text), expected);
        let utf16: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(wire_bytes_utf16(&utf16), expected);
    }

    // Part B: UTF-16 sequences including lone surrogates (0xd800, 0xdfff)
    let u16_units: &[&[u16]] = &[
        &[0x0000],
        &[0x0008],
        &[0x0009],
        &[0x000a],
        &[0x000c],
        &[0x000d],
        &[0x001f],
        &[b'"' as u16],
        &[b'\\' as u16],
        &[0x2028],
        &[0x2029],
        &[0xd800],
        &[0xdfff],
        &[0xd55c],         // 한
        &[0xd83d, 0xde00], // 😀
    ];
    for _ in 0..300 {
        let count = rng.range(0, 16);
        let mut units = Vec::new();
        for _ in 0..count {
            units.extend_from_slice(u16_units[rng.range(0, u16_units.len() - 1)]);
        }
        // Reference JSON.stringify UTF-8 byte length calculation for UTF-16 code units:
        let mut ref_bytes = 2usize;
        let mut i = 0;
        while i < units.len() {
            let u = units[i];
            if (0xd800..=0xdbff).contains(&u)
                && i + 1 < units.len()
                && (0xdc00..=0xdfff).contains(&units[i + 1])
            {
                ref_bytes += 4;
                i += 2;
                continue;
            }
            if (0xd800..=0xdfff).contains(&u) {
                ref_bytes += 6; // \udXXX
            } else {
                let ch = char::from_u32(u as u32).unwrap();
                let mut tmp = [0u8; 4];
                let s = ch.encode_utf8(&mut tmp);
                ref_bytes += serde_json::to_string(s).unwrap().len() - 2;
            }
            i += 1;
        }
        assert_eq!(wire_bytes_utf16(&units), ref_bytes);
    }
}
