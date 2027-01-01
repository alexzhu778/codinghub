//! Real OS process probing and [`ProcessOwnerHost`] implementation for `codinghub-ovisd`.
//!
//! Bridges `ovis-launch-process-utils` (`ProcessOwnerHost`, `foreground_job::job_processes_below`,
//! `agent_process::agent_process_in_front`, `unix_peer::descriptor_targets`) to live Linux `/proc`
//! and POSIX `kill(pid, 0)` without shelling out on the hot path.

use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_herdr_env::env_traits::{CommandOutput, CommandRequest, Platform};
use ovis_launch_process_utils::agent_process::agent_process_in_front;
use ovis_launch_process_utils::error::LaunchProcessError;
use ovis_launch_process_utils::foreground_job::{job_processes_below, RealProcFs};
use ovis_launch_process_utils::process_owner::{ProcessOwnerHost, ProcessProbe};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Returns the current host [`Platform`].
#[must_use]
pub fn current_platform() -> Platform {
    if cfg!(target_os = "linux") {
        Platform::Linux
    } else if cfg!(target_os = "macos") {
        Platform::Darwin
    } else if cfg!(target_os = "windows") {
        Platform::Win32
    } else {
        Platform::Other
    }
}

/// Real OS implementation of [`ProcessOwnerHost`] backed by POSIX `kill(pid, 0)` and `/proc`.
#[derive(Debug, Clone)]
pub struct RealProcessOwnerHost {
    proc_root: PathBuf,
}

impl Default for RealProcessOwnerHost {
    fn default() -> Self {
        Self::new()
    }
}

impl RealProcessOwnerHost {
    #[must_use]
    pub fn new() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
        }
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn with_proc_root(proc_root: impl Into<PathBuf>) -> Self {
        Self {
            proc_root: proc_root.into(),
        }
    }
}

impl ProcessOwnerHost for RealProcessOwnerHost {
    fn platform(&self) -> Platform {
        current_platform()
    }

    fn probe_process(&self, pid: u64) -> ProcessProbe {
        if pid == 0 || pid > i32::MAX as u64 {
            return ProcessProbe::Absent;
        }
        #[cfg(unix)]
        {
            let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
            if rc == 0 {
                return ProcessProbe::Running;
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EPERM) => ProcessProbe::Denied,
                Some(libc::ESRCH) => ProcessProbe::Absent,
                _ => ProcessProbe::Absent,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            ProcessProbe::Absent
        }
    }

    fn read_proc_stat(&self, pid: u64) -> Result<String, LaunchProcessError> {
        let path = self.proc_root.join(pid.to_string()).join("stat");
        fs::read_to_string(&path).map_err(|source| LaunchProcessError::Io {
            path: Some(path.to_string_lossy().into_owned()),
            source,
        })
    }

    fn read_boot_id(&self) -> Result<String, LaunchProcessError> {
        let path = self
            .proc_root
            .join("sys")
            .join("kernel")
            .join("random")
            .join("boot_id");
        fs::read_to_string(&path).map_err(|source| LaunchProcessError::Io {
            path: Some(path.to_string_lossy().into_owned()),
            source,
        })
    }

    fn run_command(&self, req: &CommandRequest) -> Result<CommandOutput, LaunchProcessError> {
        let mut cmd = Command::new(&req.program);
        cmd.args(&req.args);
        if let Some(ref cwd) = req.cwd {
            cmd.current_dir(cwd);
        }
        if let Some(ref env) = req.env {
            for (k, v) in env {
                cmd.env(k, v);
            }
        }
        let out = cmd.output().map_err(|source| LaunchProcessError::Io {
            path: Some(req.program.clone()),
            source,
        })?;
        Ok(CommandOutput {
            code: out.status.code(),
            stdout: out.stdout,
            stderr: out.stderr,
            timed_out: false,
            truncated: false,
        })
    }
}

/// Real OS process probe for walking foreground jobs, cmdlines, env vars, and open fds.
#[derive(Debug, Clone)]
pub struct RealOsProcessProbe {
    proc_root: PathBuf,
}

impl Default for RealOsProcessProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl RealOsProcessProbe {
    #[must_use]
    pub fn new() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
        }
    }

    /// Reads `/proc/<pid>/cmdline` split on NUL bytes.
    #[must_use]
    pub fn read_cmdline(&self, pid: u64) -> Option<Vec<String>> {
        if pid == 0 {
            return None;
        }
        let bytes = fs::read(self.proc_root.join(pid.to_string()).join("cmdline")).ok()?;
        let args: Vec<String> = bytes
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        (!args.is_empty()).then_some(args)
    }

    /// Reads `/proc/<pid>/cwd` symlink target.
    #[must_use]
    pub fn read_cwd(&self, pid: u64) -> Option<String> {
        if pid == 0 {
            return None;
        }
        fs::read_link(self.proc_root.join(pid.to_string()).join("cwd"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    }

    /// Reads `/proc/<pid>/environ` split on NUL bytes.
    #[must_use]
    pub fn read_environ(&self, pid: u64) -> Option<Vec<String>> {
        if pid == 0 {
            return None;
        }
        let bytes = fs::read(self.proc_root.join(pid.to_string()).join("environ")).ok()?;
        let entries: Vec<String> = bytes
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        Some(entries)
    }

    /// Walks the real `/proc` process tree below `shell_pid` in its foreground job
    /// via [`ovis_launch_process_utils::foreground_job::job_processes_below`].
    #[must_use]
    pub fn foreground_job_processes(&self, shell_pid: u64) -> Vec<PaneProcessInfoProcess> {
        if shell_pid == 0 || shell_pid > i64::MAX as u64 {
            return Vec::new();
        }
        let proc_fs = RealProcFs::new(self.proc_root.clone());
        let Some(jobs) =
            job_processes_below(shell_pid as i64, current_platform(), &proc_fs, None)
        else {
            return Vec::new();
        };
        jobs.into_iter()
            .map(|job| {
                let pid = job.pid as u64;
                let argv = if job.argv.is_empty() {
                    self.read_cmdline(pid).unwrap_or_default()
                } else {
                    job.argv
                };
                let name = argv
                    .first()
                    .and_then(|s| Path::new(s).file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                PaneProcessInfoProcess {
                    pid,
                    name,
                    argv0: argv.first().cloned(),
                    argv: (!argv.is_empty()).then_some(argv),
                    cmdline: None,
                    cwd: self.read_cwd(pid),
                }
            })
            .collect()
    }

    /// Walks `/proc/<pid>/task/*/children` via BFS to catch nested wrapper descendants
    /// (`bash -c "bash '.../run-session.sh'"` -> shim -> node -> native binary) even across pgrps.
    fn descendant_pids(&self, roots: &[u64]) -> Vec<u64> {
        let mut visited: Vec<u64> = Vec::new();
        let mut queue: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
        for &r in roots {
            if r > 0 && !visited.contains(&r) {
                visited.push(r);
                queue.push_back(r);
            }
        }
        let mut out = Vec::new();
        while let Some(pid) = queue.pop_front() {
            let task_dir = self.proc_root.join(pid.to_string()).join("task");
            let Ok(tasks) = fs::read_dir(task_dir) else {
                continue;
            };
            for t in tasks.flatten() {
                let Ok(children_txt) = fs::read_to_string(t.path().join("children")) else {
                    continue;
                };
                for tok in children_txt.split_whitespace() {
                    if let Ok(cpid) = tok.parse::<u64>() {
                        if cpid > 0 && !visited.contains(&cpid) && visited.len() < 128 {
                            visited.push(cpid);
                            out.push(cpid);
                            queue.push_back(cpid);
                        }
                    }
                }
            }
        }
        out
    }

    /// Enriches a [`PaneProcessInfo`] by appending any live foreground job descendants
    /// under `shell_pid` (and BFS `/proc/<pid>/task/*/children` descendants) that are not yet listed.
    pub fn enrich_pane_process_info(&self, info: &mut PaneProcessInfo) {
        if let Some(shell_pid) = info.shell_pid {
            let discovered = self.foreground_job_processes(shell_pid);
            for proc_entry in discovered {
                if !info
                    .foreground_processes
                    .iter()
                    .any(|existing| existing.pid == proc_entry.pid)
                {
                    info.foreground_processes.push(proc_entry);
                }
            }
        }
        let mut roots = Vec::new();
        if let Some(sp) = info.shell_pid {
            roots.push(sp);
        }
        if let Some(fg) = info.foreground_process_group_id {
            roots.push(fg);
        }
        for fp in &info.foreground_processes {
            roots.push(fp.pid);
        }
        for cpid in self.descendant_pids(&roots) {
            if info.foreground_processes.iter().any(|e| e.pid == cpid) {
                continue;
            }
            let argv = self.read_cmdline(cpid).unwrap_or_default();
            if argv.is_empty() {
                continue;
            }
            let name = argv
                .first()
                .and_then(|s| Path::new(s).file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            info.foreground_processes.push(PaneProcessInfoProcess {
                pid: cpid,
                name,
                argv0: argv.first().cloned(),
                argv: Some(argv),
                cmdline: None,
                cwd: self.read_cwd(cpid),
            });
        }
    }

    /// Selects the foreground agent process for a pane using
    /// [`ovis_launch_process_utils::agent_process::agent_process_in_front`].
    #[allow(dead_code)]
    #[must_use]
    pub fn foreground_agent<'a>(
        &self,
        info: Option<&'a PaneProcessInfo>,
        agent: Option<&str>,
        bound: Option<u64>,
        held: Option<u64>,
    ) -> Option<&'a PaneProcessInfoProcess> {
        agent_process_in_front(info, agent, bound, held)
    }

    /// Finds an open file descriptor of `pid` whose canonical target resides under `root`
    /// and has extension `ext`, tolerating transient fd closes in multithreaded processes.
    #[must_use]
    pub fn find_open_fd_under(&self, pid: u64, root: &Path, ext: &str) -> Option<PathBuf> {
        if pid == 0 || !root.is_dir() {
            return None;
        }
        let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let fd_dir = self.proc_root.join(pid.to_string()).join("fd");
        let entries = fs::read_dir(fd_dir).ok()?;
        for entry in entries.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if target.extension().and_then(|e| e.to_str()) != Some(ext) {
                continue;
            }
            let canon_target = fs::canonicalize(&target).unwrap_or(target);
            if canon_target.starts_with(&canon_root) && canon_target.is_file() {
                return Some(canon_target);
            }
        }
        None
    }

    /// Enumerates every distinct open file descriptor of `pid` whose canonical target resides
    /// under `root` and has extension `ext`, sorted for deterministic callers.
    #[must_use]
    pub fn find_open_fds_under(&self, pid: u64, root: &Path, ext: &str) -> Vec<PathBuf> {
        if pid == 0 || !root.is_dir() {
            return Vec::new();
        }
        let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let fd_dir = self.proc_root.join(pid.to_string()).join("fd");
        let Ok(entries) = fs::read_dir(fd_dir) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if target.extension().and_then(|e| e.to_str()) != Some(ext) {
                continue;
            }
            let canon_target = fs::canonicalize(&target).unwrap_or(target);
            if canon_target.starts_with(&canon_root)
                && canon_target.is_file()
                && !found.contains(&canon_target)
            {
                found.push(canon_target);
            }
        }
        found.sort();
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovis_launch_process_utils::process_owner::{owner_gone, read_process_birth, BirthReading};
    use std::fs::File;

    #[test]
    fn real_process_owner_host_probes_self_and_absent_pid() {
        let host = RealProcessOwnerHost::new();
        let my_pid = u64::from(std::process::id());
        assert_eq!(host.probe_process(my_pid), ProcessProbe::Running);

        let birth = read_process_birth(my_pid, &host);
        assert!(
            matches!(birth, BirthReading::Identified { .. }),
            "expected Identified birth for self pid, got {birth:?}"
        );
        assert!(!owner_gone(my_pid, None, &host));

        // PID 0 is invalid/absent.
        assert_eq!(host.probe_process(0), ProcessProbe::Absent);
        assert!(owner_gone(0, None, &host));
    }

    #[test]
    fn real_os_process_probe_reads_self_cmdline_cwd_and_open_fd() {
        let probe = RealOsProcessProbe::new();
        let my_pid = u64::from(std::process::id());
        let cmdline = probe.read_cmdline(my_pid).expect("self cmdline");
        assert!(!cmdline.is_empty());
        assert!(probe.read_cwd(my_pid).is_some());

        let tmp = tempfile::tempdir().expect("tempdir");
        let file_path = tmp.path().join("sample.jsonl");
        fs::write(&file_path, "{}\n").expect("write");
        let _keep_open = File::open(&file_path).expect("open");

        let found = probe.find_open_fd_under(my_pid, tmp.path(), "jsonl");
        assert_eq!(
            found.as_deref(),
            fs::canonicalize(&file_path).ok().as_deref()
        );
    }

    #[test]
    fn real_os_process_probe_enriches_foreground_child_processes() {
        let probe = RealOsProcessProbe::new();
        let mut child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let child_pid = u64::from(child.id());

        // Give the child a moment to exec `sleep`.
        std::thread::sleep(std::time::Duration::from_millis(40));

        let mut info = PaneProcessInfo {
            pane_id: "p1".to_string(),
            shell_pid: Some(u64::from(std::process::id())),
            foreground_process_group_id: None,
            tty: None,
            foreground_processes: Vec::new(),
        };
        probe.enrich_pane_process_info(&mut info);
        let _ = child.kill();
        let _ = child.wait();

        assert!(
            info.foreground_processes.iter().any(|p| p.pid == child_pid),
            "expected child pid {child_pid} in enriched foreground_processes: {:?}",
            info.foreground_processes
        );
    }
}
