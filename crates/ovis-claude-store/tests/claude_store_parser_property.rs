//! 1:1 port of `server/claude-store.parser.property.test.ts`.

use ovis_claude_store::claude_attach_args;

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
}

/// Original test: "Claude attach reads a complete job id after its root options and their values (#1897)"
#[test]
fn claude_attach_reads_complete_job_id_after_root_options_and_values_1897() {
    let mut rng = XorShift64(0x9e37_79b9_7f4a_7c15);
    let models = ["opus", "sonnet", "haiku"];
    for _ in 0..200 {
        let value = (rng.next_u64() & 0xffff_ffff) as u32;
        let model = models[(rng.next_u64() as usize) % models.len()];
        let inline = (rng.next_u64() & 1) == 1;
        let job = format!("{value:08x}");
        let mut argv = vec!["claude".to_string()];
        if inline {
            argv.push(format!("--model={model}"));
        } else {
            argv.push("--model".to_string());
            argv.push(model.to_string());
        }
        argv.push("attach".to_string());
        argv.push(job.clone());
        let parsed = claude_attach_args(Some(&argv));
        assert_eq!(
            parsed.as_ref().map(|a| a.r#ref.as_str()),
            Some(job.as_str())
        );
        assert_eq!(parsed.as_ref().map(|a| a.behind_options), Some(true));
        assert_eq!(parsed.as_ref().map(|a| a.by_name), Some(false));
    }
}
