#![allow(dead_code)]
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::sync::Mutex;

use ovis_claude_store::{
    ClaudeStoreRuntime, FileMeta, JobProcess, ProcessRow, current_process_uid,
};

#[derive(Debug)]
pub struct MockRuntime {
    pub platform: String,
    pub now_ms: Mutex<i64>,
    pub uid: Option<u32>,
    pub env: Mutex<HashMap<String, Option<String>>>,
    pub proc_root: String,
    pub proc_environs: Mutex<HashMap<i64, String>>,
    pub proc_cwds: Mutex<HashMap<i64, String>>,
    pub proc_stats: Mutex<HashMap<i64, String>>,
    pub proc_statuses: Mutex<HashMap<i64, String>>,
    pub proc_exes: Mutex<HashMap<i64, String>>,
    pub proc_cmdlines: Mutex<HashMap<i64, String>>,
    pub darwin_environs: Mutex<HashMap<i64, Option<String>>>,
    pub darwin_ps_lines: Mutex<HashMap<i64, String>>,
    pub darwin_starts: Mutex<HashMap<i64, String>>,
    pub alive_pids: Mutex<HashSet<i64>>,
    pub start_bounds: Mutex<HashMap<i64, Option<i64>>>,
    pub process_table: Mutex<Vec<ProcessRow>>,
    pub job_processes: Mutex<HashMap<i64, Vec<JobProcess>>>,
    pub foreign_lstat_paths: Mutex<HashSet<String>>,
    pub fifo_paths: Mutex<HashSet<String>>,
    pub fail_open_paths: Mutex<HashMap<String, i32>>,
    pub open_calls: Mutex<Vec<String>>,
}

impl MockRuntime {
    pub fn new(platform: &str) -> Self {
        let uid = if platform == "win32" {
            None
        } else {
            current_process_uid().or(Some(1000))
        };
        Self {
            platform: platform.to_string(),
            now_ms: Mutex::new(1_700_000_000_000),
            uid,
            env: Mutex::new(HashMap::new()),
            proc_root: "/nonexistent-proc".to_string(),
            proc_environs: Mutex::new(HashMap::new()),
            proc_cwds: Mutex::new(HashMap::new()),
            proc_stats: Mutex::new(HashMap::new()),
            proc_statuses: Mutex::new(HashMap::new()),
            proc_exes: Mutex::new(HashMap::new()),
            proc_cmdlines: Mutex::new(HashMap::new()),
            darwin_environs: Mutex::new(HashMap::new()),
            darwin_ps_lines: Mutex::new(HashMap::new()),
            darwin_starts: Mutex::new(HashMap::new()),
            alive_pids: Mutex::new(HashSet::new()),
            start_bounds: Mutex::new(HashMap::new()),
            process_table: Mutex::new(Vec::new()),
            job_processes: Mutex::new(HashMap::new()),
            foreign_lstat_paths: Mutex::new(HashSet::new()),
            fifo_paths: Mutex::new(HashSet::new()),
            fail_open_paths: Mutex::new(HashMap::new()),
            open_calls: Mutex::new(Vec::new()),
        }
    }

    pub fn set_env(&self, key: &str, val: Option<&str>) {
        let mut map = self.env.lock().unwrap();
        match val {
            Some(v) => {
                map.insert(key.to_string(), Some(v.to_string()));
            }
            None => {
                map.remove(key);
            }
        }
    }

    pub fn set_proc_environ(&self, pid: i64, environ: &str) {
        self.proc_environs
            .lock()
            .unwrap()
            .insert(pid, environ.to_string());
    }

    pub fn set_proc_stat(&self, pid: i64, start_ticks: &str) {
        let mut fields = vec!["0"; 25];
        fields[18] = start_ticks;
        let line = format!("{pid} (claude) S {}", fields.join(" "));
        self.proc_stats.lock().unwrap().insert(pid, line);
    }

    pub fn set_alive(&self, pid: i64, alive: bool) {
        let mut set = self.alive_pids.lock().unwrap();
        if alive {
            set.insert(pid);
        } else {
            set.remove(&pid);
        }
    }

    pub fn set_foreign_path(&self, path: &str, foreign: bool) {
        let mut set = self.foreign_lstat_paths.lock().unwrap();
        if foreign {
            set.insert(path.to_string());
        } else {
            set.remove(path);
        }
    }

    pub fn set_fifo_path(&self, path: &str, is_fifo: bool) {
        let mut set = self.fifo_paths.lock().unwrap();
        if is_fifo {
            set.insert(path.to_string());
        } else {
            set.remove(path);
        }
    }

    pub fn set_fail_open(&self, path: &str, errno: Option<i32>) {
        let mut map = self.fail_open_paths.lock().unwrap();
        match errno {
            Some(code) => {
                map.insert(path.to_string(), code);
            }
            None => {
                map.remove(path);
            }
        }
    }
}

fn meta_from_std(m: &fs::Metadata) -> FileMeta {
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

impl ClaudeStoreRuntime for MockRuntime {
    fn now_ms(&self) -> i64 {
        *self.now_ms.lock().unwrap()
    }

    fn platform(&self) -> &str {
        &self.platform
    }

    fn current_uid(&self) -> Option<u32> {
        self.uid
    }

    fn env_var(&self, key: &str) -> Option<String> {
        self.env.lock().unwrap().get(key).and_then(|v| v.clone())
    }

    fn proc_root(&self) -> &str {
        &self.proc_root
    }

    fn read_proc_environ(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        if let Some(val) = self.proc_environs.lock().unwrap().get(&pid) {
            return Ok(val.clone());
        }
        fs::read_to_string(Path::new(proc_dir).join(pid.to_string()).join("environ"))
    }

    fn read_proc_cwd(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        if let Some(val) = self.proc_cwds.lock().unwrap().get(&pid) {
            return Ok(val.clone());
        }
        let target = fs::read_link(Path::new(proc_dir).join(pid.to_string()).join("cwd"))?;
        Ok(target.to_string_lossy().into_owned())
    }

    fn read_proc_stat(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        if let Some(val) = self.proc_stats.lock().unwrap().get(&pid) {
            return Ok(val.clone());
        }
        fs::read_to_string(Path::new(proc_dir).join(pid.to_string()).join("stat"))
    }

    fn read_proc_status(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        if let Some(val) = self.proc_statuses.lock().unwrap().get(&pid) {
            return Ok(val.clone());
        }
        fs::read_to_string(Path::new(proc_dir).join(pid.to_string()).join("status"))
    }

    fn read_proc_exe(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        if let Some(val) = self.proc_exes.lock().unwrap().get(&pid) {
            return Ok(val.clone());
        }
        let target = fs::read_link(Path::new(proc_dir).join(pid.to_string()).join("exe"))?;
        Ok(target.to_string_lossy().into_owned())
    }

    fn read_proc_cmdline(&self, proc_dir: &str, pid: i64) -> io::Result<String> {
        if let Some(val) = self.proc_cmdlines.lock().unwrap().get(&pid) {
            return Ok(val.clone());
        }
        fs::read_to_string(Path::new(proc_dir).join(pid.to_string()).join("cmdline"))
    }

    fn darwin_environment(&self, pid: i64) -> Option<String> {
        self.darwin_environs
            .lock()
            .unwrap()
            .get(&pid)
            .and_then(|v| v.clone())
    }

    fn darwin_ps_env_line(&self, pid: i64) -> Option<String> {
        self.darwin_ps_lines.lock().unwrap().get(&pid).cloned()
    }

    fn darwin_process_start(&self, pid: i64) -> Option<String> {
        self.darwin_starts.lock().unwrap().get(&pid).cloned()
    }

    fn process_alive(&self, pid: i64) -> bool {
        self.alive_pids.lock().unwrap().contains(&pid)
    }

    fn process_start_upper_bound(&self, pid: i64) -> Option<i64> {
        self.start_bounds
            .lock()
            .unwrap()
            .get(&pid)
            .copied()
            .flatten()
    }

    fn process_table(&self) -> Vec<ProcessRow> {
        self.process_table.lock().unwrap().clone()
    }

    fn job_processes_below(&self, pid: i64) -> Option<Vec<JobProcess>> {
        self.job_processes.lock().unwrap().get(&pid).cloned()
    }

    fn lstat_meta(&self, path: &Path) -> io::Result<FileMeta> {
        let p = path.to_string_lossy();
        if self.fifo_paths.lock().unwrap().contains(p.as_ref()) {
            return Ok(FileMeta {
                is_file: false,
                is_dir: false,
                is_symlink: false,
                uid: self.uid,
                dev: 1,
                ino: 999_999,
                size: 0,
            });
        }
        let m = fs::symlink_metadata(path)?;
        let mut fm = meta_from_std(&m);
        if self
            .foreign_lstat_paths
            .lock()
            .unwrap()
            .contains(p.as_ref())
        {
            fm.uid = fm.uid.map(|u| u.wrapping_add(1));
        }
        Ok(fm)
    }

    fn stat_meta(&self, path: &Path) -> io::Result<FileMeta> {
        let m = fs::metadata(path)?;
        Ok(meta_from_std(&m))
    }

    fn open_no_follow_nonblock(&self, path: &Path) -> io::Result<File> {
        let p = path.to_string_lossy().into_owned();
        self.open_calls.lock().unwrap().push(p.clone());
        if let Some(&errno) = self.fail_open_paths.lock().unwrap().get(&p) {
            return Err(io::Error::from_raw_os_error(errno));
        }
        if self.fifo_paths.lock().unwrap().contains(&p) {
            return Err(io::Error::from_raw_os_error(6)); // ENXIO
        }
        fs::OpenOptions::new().read(true).open(path)
    }
}
