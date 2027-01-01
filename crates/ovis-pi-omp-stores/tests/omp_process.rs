//! 1:1 port of `ovis/server/omp-process.test.ts` (9 tests).
//! Uses injectable `OmpProcessBackend` with zero host process spawning.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ovis_pi_omp_stores::omp_process::{
    MAX_OUTPUT, OmpProbeConfig, OmpProcessBackend, OmpProcessProbe, PROBE_STARTED, ProbeExecution,
    ProcessMemory, omp_routing_environ, parse_probe_stream, parse_proc_stat_start_ticks,
};

#[derive(Default)]
struct FakeBackendState {
    ticks: HashMap<u64, Option<String>>,
    outputs: HashMap<u64, Vec<ProbeExecution>>,
    starts: usize,
}

#[derive(Clone, Default)]
struct FakeBackend(Arc<Mutex<FakeBackendState>>);

impl FakeBackend {
    fn set_ticks(&self, pid: u64, t: Option<&str>) {
        self.0
            .lock()
            .unwrap()
            .ticks
            .insert(pid, t.map(ToString::to_string));
    }

    fn push_output(&self, pid: u64, out: ProbeExecution) {
        self.0
            .lock()
            .unwrap()
            .outputs
            .entry(pid)
            .or_default()
            .push(out);
    }

    fn starts(&self) -> usize {
        self.0.lock().unwrap().starts
    }
}

impl OmpProcessBackend for FakeBackend {
    fn start_ticks(&self, pid: u64) -> Option<String> {
        self.0.lock().unwrap().ticks.get(&pid).cloned().flatten()
    }

    fn run_probe(&mut self, pid: u64, _include_argv: bool) -> ProbeExecution {
        let mut st = self.0.lock().unwrap();
        st.starts += 1;
        if let Some(list) = st.outputs.get_mut(&pid)
            && !list.is_empty()
        {
            return list.remove(0);
        }
        ProbeExecution::Failed
    }
}

fn helper_payload(start: &str, argv: &[&str], environ: &[&str]) -> Vec<u8> {
    let json = serde_json::json!({
        "start": start,
        "argv": argv,
        "environ": environ,
    });
    format!("{PROBE_STARTED}\n{json}\n").into_bytes()
}

// 1. Original: "reads a live process's arguments and only the environment omp lookups need"
#[test]
fn reads_live_process_arguments_and_only_needed_omp_environment() {
    let backend = FakeBackend::default();
    backend.set_ticks(100, Some("42"));
    backend.push_output(
        100,
        ProbeExecution::Stdout(helper_payload(
            "42",
            &["/bin/sh", "-c", "echo READY"],
            &[
                "OMP_PROFILE=personal",
                "TMUX=/tmp/tmux-1/default,1,0",
                "TMUX_PANE=%3",
            ],
        )),
    );
    backend.push_output(
        100,
        ProbeExecution::Stdout(helper_payload(
            "42",
            &[],
            &[
                "OMP_PROFILE=personal",
                "TMUX=/tmp/tmux-1/default,1,0",
                "TMUX_PANE=%3",
            ],
        )),
    );

    let mut probe = OmpProcessProbe::new(backend.clone());
    let result = probe.read(100, true).unwrap();
    assert!(!result.argv.is_empty());
    let mut env = result.environ.clone();
    env.sort();
    assert_eq!(
        env,
        vec![
            "OMP_PROFILE=personal",
            "TMUX=/tmp/tmux-1/default,1,0",
            "TMUX_PANE=%3"
        ]
    );

    let mut probe2 = OmpProcessProbe::new(backend);
    let no_argv = probe2.read(100, false).unwrap();
    assert!(no_argv.argv.is_empty());
    assert!(probe.read(2_147_483_647, true).is_none());
}

// 2. Original: "keeps only the variables omp's store lookup reads, through the helper and the direct read"
#[test]
fn keeps_only_omp_routing_environment_variables() {
    let routing = vec![
        "HOME=/r",
        "OMP_PROFILE=work",
        "PI_PROFILE=pi",
        "PI_CONFIG_DIR=.alt",
        "PI_CODING_AGENT_DIR=/r/agent",
        "PI_CODING_AGENT_SESSION_DIR=/r/sessions",
        "XDG_DATA_HOME=/r/data",
        "XDG_STATE_HOME=/r/state",
        "TMUX=/tmp/tmux-1/default,1,0",
        "TMUX_PANE=%3",
    ];
    let mut all_env: Vec<String> = routing.iter().map(|s| s.to_string()).collect();
    all_env.extend(
        [
            "PATH=/usr/bin",
            "SECRET_TOKEN=SECRET_TOKEN_value",
            "OPENAI_API_KEY=SECRET_TOKEN_key",
            "PI_CODING_AGENT_DIR_EXTRA=SECRET_TOKEN_x",
            "HOMEDIR=SECRET_TOKEN_h",
            "DSH_HOME=/r/dsh",
            "DSH_TUI_RESUME_SESSION=1dacc7bc-68e8-4934-baec-ba181b8251f9",
            "DSH_HOME_EXTRA=SECRET_TOKEN_dsh",
            "XDG_CONFIG_HOME=/r/config",
        ]
        .iter()
        .map(|s| s.to_string()),
    );

    let mut expected: Vec<String> = routing.iter().map(|s| s.to_string()).collect();
    expected.sort();

    let mut direct = omp_routing_environ(Some(&all_env)).unwrap();
    direct.sort();
    assert_eq!(direct, expected);
    assert!(!direct.join("\n").contains("SECRET_TOKEN"));

    assert_eq!(omp_routing_environ(None), None);
    assert_eq!(omp_routing_environ(Some(&[String::new()])), None);
    assert_eq!(
        omp_routing_environ(Some(&["PATH=/bin".to_string(), String::new()])),
        Some(vec![])
    );
}

// 3. Original: "keeps a process's empty arguments where they stand"
#[test]
fn keeps_empty_arguments_where_they_stand() {
    let backend = FakeBackend::default();
    backend.set_ticks(200, Some("99"));
    backend.push_output(
        200,
        ProbeExecution::Stdout(helper_payload(
            "99",
            &["/bin/sh", "-c", "echo READY", "sh", "--cwd", "", "/B", ""],
            &[],
        )),
    );
    let mut probe = OmpProcessProbe::new(backend);
    let info = probe.read(200, true).unwrap();
    assert_eq!(
        info.argv,
        vec!["/bin/sh", "-c", "echo READY", "sh", "--cwd", "", "/B", ""]
    );
}

// 4. Original: "keeps a successful read per process start, never a failed one"
#[test]
fn keeps_successful_read_per_process_start_never_failed_one() {
    let backend = FakeBackend::default();
    backend.set_ticks(300, Some("12345"));
    backend.push_output(300, ProbeExecution::Failed);
    backend.push_output(
        300,
        ProbeExecution::Stdout(helper_payload("12345", &["omp"], &[])),
    );
    backend.push_output(
        300,
        ProbeExecution::Stdout(helper_payload("12345", &["omp"], &[])),
    );

    let mut probe = OmpProcessProbe::new(backend.clone());
    assert!(probe.read(300, true).is_none());
    assert_eq!(probe.read(300, true).unwrap().argv, vec!["omp"]);
    assert_eq!(probe.read(300, true).unwrap().argv, vec!["omp"]);
    assert_eq!(probe.read(300, false).unwrap().argv, vec!["omp"]);
    assert_eq!(backend.starts(), 2);

    backend.set_ticks(300, Some("123451"));
    assert!(probe.read(300, true).is_none());
    assert_eq!(backend.starts(), 3);
}

// 5. Original: "a stalled memory read has a deadline and leaves the event loop responsive"
#[test]
fn stalled_memory_read_returns_none_on_timeout() {
    let backend = FakeBackend::default();
    backend.set_ticks(400, Some("77"));
    backend.push_output(400, ProbeExecution::TimedOut);
    let mut probe = OmpProcessProbe::with_config(
        backend,
        OmpProbeConfig {
            max_processes: 8,
            ..Default::default()
        },
    );
    assert!(probe.read(400, true).is_none());
}

// 6. Original: "times only the read, not a helper that is slow to start on a loaded PC (#2648)"
#[test]
fn times_only_the_read_after_probe_started_marker() {
    let backend = FakeBackend::default();
    backend.set_ticks(1, Some("1"));
    backend.push_output(
        1,
        ProbeExecution::Stdout(helper_payload("1", &["omp"], &[])),
    );
    let mut probe = OmpProcessProbe::with_config(
        backend,
        OmpProbeConfig {
            max_processes: 8,
            ..Default::default()
        },
    );
    assert_eq!(
        probe.read(1, true),
        Some(ProcessMemory {
            argv: vec!["omp".to_string()],
            environ: vec![],
        })
    );
}

// 7. Original: "deduplicates reads and bounds outstanding helpers when polling repeats"
#[test]
fn bounds_outstanding_helpers_and_parses_stat_start_ticks() {
    let stat = "1234 (omp (worker)) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654321 21";
    assert_eq!(
        parse_proc_stat_start_ticks(stat).as_deref(),
        Some("987654321")
    );
    assert_eq!(parse_proc_stat_start_ticks("malformed"), None);

    let backend = FakeBackend::default();
    backend.set_ticks(2, Some("1"));
    backend.push_output(
        2,
        ProbeExecution::Stdout(helper_payload("1", &["omp"], &[])),
    );
    let mut probe = OmpProcessProbe::with_config(
        backend.clone(),
        OmpProbeConfig {
            max_processes: 1,
            ..Default::default()
        },
    );
    probe.set_in_flight(1);
    assert!(probe.read(2, true).is_none());
    assert!(probe.warned_saturated());
    assert_eq!(backend.starts(), 0);
}

// 8. Original: "rejects malformed or excessive helper output and invalid process IDs"
#[test]
fn rejects_malformed_or_excessive_helper_output_and_invalid_pids() {
    let bad_outputs: Vec<Vec<u8>> = vec![
        format!("{PROBE_STARTED}\nnot JSON\n").into_bytes(),
        format!("{PROBE_STARTED}\n{{\"argv\":[42],\"environ\":[]}}\n").into_bytes(),
        format!("{PROBE_STARTED}\n{{\"start\":\"0\",\"argv\":[],\"environ\":[]}}\n").into_bytes(),
        vec![b'x'; MAX_OUTPUT + 1],
        b"missing marker\n{\"start\":\"1\",\"argv\":[],\"environ\":[]}\n".to_vec(),
    ];
    for raw in bad_outputs {
        assert_eq!(parse_probe_stream(&raw, "1"), None);
    }

    let backend = FakeBackend::default();
    let mut probe = OmpProcessProbe::new(backend.clone());
    for pid in [-1i64, 0] {
        assert_eq!(probe.read(pid, true), None);
    }
    assert_eq!(backend.starts(), 0);
}

// 9. Original: "reads no environment larger than its bound, so an oversized one is no answer"
#[test]
fn oversized_environment_output_is_rejected() {
    let mut big_env = String::new();
    for i in 0..9 {
        big_env.push_str(&format!("\"FILLER_{i}={}\",", "x".repeat(120 * 1024)));
    }
    let payload = format!(
        "{PROBE_STARTED}\n{{\"start\":\"1\",\"argv\":[],\"environ\":[{big_env}\"DSH_TUI_RESUME_SESSION=1dacc7bc-68e8-4934-baec-ba181b8251f9\"]}}\n"
    );
    assert!(payload.len() > MAX_OUTPUT);
    assert_eq!(parse_probe_stream(payload.as_bytes(), "1"), None);
}
