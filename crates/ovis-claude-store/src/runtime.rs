use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use ovis_file_reader::user_home::{EnvLookup, ProcessEnv, current_platform, user_home};

use crate::paths::default_claude_temp_roots;
use crate::types::{FileId, JobProcess, ProcessRow};

/// File metadata snapshot used by ownership and identity checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMeta {
    pub is_file: bool,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub uid: Option<u32>,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
}

impl FileMeta {
    pub fn file_id(&self) -> FileId {
        FileId {
            dev: self.dev,
            ino: self.ino,
        }
    }
}

/// Injectable OS, process, clock, environment, and filesystem-inspection abstraction.
///
/// All process probes, clocks, environment lookups, and sensitive filesystem metadata hooks
/// route through this trait so tests and differential tests run 100% deterministically with
/// zero external processes and zero network access.
pub trait ClaudeStoreRuntime: Send + Sync {
    /// Current wall-clock time in milliseconds since the Unix epoch.
    fn now_ms(&self) -> i64;

    /// Node.js-compatible platform string (`"linux"`, `"darwin"`, `"win32"`, etc.).
    fn platform(&self) -> &str;

    /// Current user's real UID on POSIX platforms, or `None` on Windows.
    fn current_uid(&self) -> Option<u32>;

    /// Looks up a server-level environment variable (e.g. `CLAUDE_CONFIG_DIR`, `HOME`, `USERPROFILE`).
    fn env_var(&self, key: &str) -> Option<String>;

    /// Default home directory resolved from server environment and platform.
    fn default_home(&self) -> String {
        let env = RuntimeEnvAdapter(self);
        user_home(&env, self.platform())
    }

    /// Temp directory roots for `claude_session_temp_dir` / `claude_temp_bases`.
    fn temp_roots(&self) -> Vec<String> {
        default_claude_temp_roots()
    }

    /// Root of the Linux `/proc` filesystem (overridable for tests).
    fn proc_root(&self) -> &str {
        "/proc"
    }

    /// Reads `/proc/<pid>/environ` on Linux.
    fn read_proc_environ(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        fs::read_to_string(Path::new(proc_dir).join(pid.to_string()).join("environ"))
    }

    /// Reads `/proc/<pid>/cwd` symlink target on Linux.
    fn read_proc_cwd(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        let target = fs::read_link(Path::new(proc_dir).join(pid.to_string()).join("cwd"))?;
        Ok(target.to_string_lossy().into_owned())
    }

    /// Reads `/proc/<pid>/stat` on Linux.
    fn read_proc_stat(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        fs::read_to_string(Path::new(proc_dir).join(pid.to_string()).join("stat"))
    }

    /// Reads `/proc/<pid>/status` on Linux.
    fn read_proc_status(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        fs::read_to_string(Path::new(proc_dir).join(pid.to_string()).join("status"))
    }

    /// Reads `/proc/<pid>/exe` symlink target on Linux.
    fn read_proc_exe(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        let target = fs::read_link(Path::new(proc_dir).join(pid.to_string()).join("exe"))?;
        Ok(target.to_string_lossy().into_owned())
    }

    /// Reads `/proc/<pid>/cmdline` on Linux.
    fn read_proc_cmdline(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        fs::read_to_string(Path::new(proc_dir).join(pid.to_string()).join("cmdline"))
    }

    /// Returns a macOS process's NUL-separated environment string (via `KERN_PROCARGS2`).
    fn darwin_environment(&self, _pid: i64) -> Option<String> {
        None
    }

    /// Returns a macOS process's `ps -E -o command=` line.
    fn darwin_ps_env_line(&self, _pid: i64) -> Option<String> {
        None
    }

    /// Returns a macOS process's `ps -o lstart=` string in UTC / C locale.
    fn darwin_process_start(&self, _pid: i64) -> Option<String> {
        None
    }

    /// Returns `true` if `pid` appears to be alive.
    fn process_alive(&self, pid: i64) -> bool {
        if pid <= 0 {
            return false;
        }
        if self.platform() == "linux" {
            Path::new(self.proc_root()).join(pid.to_string()).exists()
        } else {
            false
        }
    }

    /// Returns an upper bound on when `pid` started (ms since Unix epoch), or `None` if unknown.
    fn process_start_upper_bound(&self, _pid: i64) -> Option<i64> {
        None
    }

    /// Returns the Windows process table snapshot.
    fn process_table(&self) -> Vec<ProcessRow> {
        Vec::new()
    }

    /// Returns foreground job processes below `pid`, or `None` if unavailable.
    fn job_processes_below(&self, _pid: i64) -> Option<Vec<JobProcess>> {
        None
    }

    /// `lstat` (does not follow symlinks) returning `FileMeta`.
    fn lstat_meta(&self, path: &Path) -> io::Result<FileMeta> {
        let m = fs::symlink_metadata(path)?;
        Ok(metadata_to_file_meta(&m))
    }

    /// `stat` (follows symlinks) returning `FileMeta`.
    fn stat_meta(&self, path: &Path) -> io::Result<FileMeta> {
        let m = fs::metadata(path)?;
        Ok(metadata_to_file_meta(&m))
    }

    /// Opens a file non-blocking without following symlinks (`O_RDONLY | O_NONBLOCK | O_NOFOLLOW` on Unix).
    fn open_no_follow_nonblock(&self, path: &Path) -> io::Result<File> {
        open_regular_no_follow(path)
    }
}

struct RuntimeEnvAdapter<'a, R: ClaudeStoreRuntime + ?Sized>(&'a R);

impl<R: ClaudeStoreRuntime + ?Sized> EnvLookup for RuntimeEnvAdapter<'_, R> {
    fn get_var(&self, key: &str) -> Option<String> {
        self.0.env_var(key)
    }
}

fn metadata_to_file_meta(m: &fs::Metadata) -> FileMeta {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileMeta {
            is_file: m.file_type().is_file(),
            is_dir: m.file_type().is_dir(),
            is_symlink: m.file_type().is_symlink(),
            uid: Some(m.uid()),
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
        }
    }
    #[cfg(not(unix))]
    {
        FileMeta {
            is_file: m.file_type().is_file(),
            is_dir: m.file_type().is_dir(),
            is_symlink: m.file_type().is_symlink(),
            uid: None,
            dev: 0,
            ino: 0,
            size: m.len(),
        }
    }
}

pub(crate) fn open_regular_no_follow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    opts.open(path)
}

/// Reads the current process's real UID from `/proc/self/status` on Linux without `unsafe`.
pub fn current_process_uid() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                let first = rest.split('\t').find(|s| !s.is_empty())?;
                return first.trim_matches([' ', '\t']).parse::<u32>().ok();
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Default local-host implementation of [`ClaudeStoreRuntime`].
#[derive(Debug, Default, Clone)]
pub struct LocalRuntime {
    platform: String,
    proc_root: String,
    env_overrides: Option<HashMap<String, Option<String>>>,
}

impl LocalRuntime {
    /// Creates a `LocalRuntime` using the host platform, `/proc`, and process environment.
    pub fn new() -> Self {
        Self {
            platform: current_platform().to_string(),
            proc_root: "/proc".to_string(),
            env_overrides: None,
        }
    }

    /// Overrides the platform string (e.g. `"linux"`, `"darwin"`, `"win32"`).
    pub fn with_platform(mut self, platform: impl Into<String>) -> Self {
        self.platform = platform.into();
        self
    }

    /// Overrides the `/proc` root directory.
    pub fn with_proc_root(mut self, proc_root: impl Into<String>) -> Self {
        self.proc_root = proc_root.into();
        self
    }

    /// Replaces process environment lookups with an explicit map.
    pub fn with_env(mut self, env: HashMap<String, Option<String>>) -> Self {
        self.env_overrides = Some(env);
        self
    }
}

impl ClaudeStoreRuntime for LocalRuntime {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    fn platform(&self) -> &str {
        &self.platform
    }

    fn current_uid(&self) -> Option<u32> {
        if self.platform == "win32" {
            None
        } else {
            current_process_uid()
        }
    }

    fn env_var(&self, key: &str) -> Option<String> {
        if let Some(ref map) = self.env_overrides {
            map.get(key).and_then(|v| v.clone())
        } else {
            ProcessEnv.get_var(key)
        }
    }

    fn proc_root(&self) -> &str {
        &self.proc_root
    }
}
