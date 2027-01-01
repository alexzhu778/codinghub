use ovis_terminal_flow::attach_output::AttachReverseVideo;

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

// 1. "resolved default reverse video is restored across arbitrary attach reads without touching program colors (#5140)"
#[test]
fn resolved_default_reverse_video_restored_across_arbitrary_attach_reads_5140() {
    let style_choices = [0, 1, 3, 22, 24, 39, 49];
    let mut rng = Rng::new(0x5140_0001);
    for _ in 0..400 {
        let sgr_len = rng.range(0, 4);
        let mut sgr = Vec::with_capacity(sgr_len);
        for _ in 0..sgr_len {
            sgr.push(style_choices[rng.range(0, style_choices.len() - 1)].to_string());
        }
        let cut_count = rng.range(1, 8);
        let mut sizes = Vec::with_capacity(cut_count);
        for _ in 0..cut_count {
            sizes.push(rng.range(1, 12));
        }
        let red = rng.range(1, 255);

        let sgr_prefix = if sgr.is_empty() {
            String::new()
        } else {
            format!("{};", sgr.join(";"))
        };
        let custom = format!("\x1b[38;2;{red};0;0;48;2;255;255;255m");
        let reverse = "38;2;0;0;0;48;2;255;255;255";
        let original = format!("a{custom}b\x1b[{sgr_prefix}{reverse}mc\x1b[");
        let expected = format!("a{custom}b\x1b[{sgr_prefix}7mc\x1b[");

        let mut output = AttachReverseVideo::new();
        let mut visible = String::new();
        let mut at = 0usize;
        while at < original.len() {
            for &size in &sizes {
                let end = (at + size).min(original.len());
                visible.push_str(&output.push(&original[at..end]));
                at = end;
                if at >= original.len() {
                    break;
                }
            }
        }
        visible.push_str(&output.flush());
        assert_eq!(visible, expected);
    }
}
