//! Foreground job descendant process discovery (1:1 port of `server/foreground-job.ts`).
//!
//! Uses injectable [`ProcFs`] and [`DarwinProcessReader`] traits so no host processes or
//! hardcoded `/proc` paths are required during testing.

use std::collections::HashSet;
use std::path::PathBuf;

use ovis_herdr_env::env_traits::Platform;
use serde::{Deserialize, Serialize};

use crate::error::LaunchProcessError;

/// Maximum number of processes collected before stopping deeper BFS levels on Linux.
pub const JOB_MAX: usize = 256;

/// A process belonging to a terminal's foreground job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobProcess {
    pub pid: u32,
    pub name: String,
    pub argv: Vec<String>,
}

/// Parsed fields from `/proc/<pid>/stat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxStat {
    pub name: String,
    pub parent: i64,
    pub group: i64,
}

/// Parses Linux `/proc/<pid>/stat`, handling spaces and parentheses in the command name.
pub fn parse_linux_stat(text: &str) -> Result<LinuxStat, LaunchProcessError> {
    let open = text
        .find('(')
        .ok_or_else(|| LaunchProcessError::MalformedStat {
            message: "missing '(' in /proc/<pid>/stat".to_string(),
        })?;
    let close = text
        .rfind(") ")
        .ok_or_else(|| LaunchProcessError::MalformedStat {
            message: "missing ') ' in /proc/<pid>/stat".to_string(),
        })?;
    if close <= open {
        return Err(LaunchProcessError::MalformedStat {
            message: "malformed comm delimiters in /proc/<pid>/stat".to_string(),
        });
    }
    let name = text[open + 1..close].to_string();
    let fields: Vec<&str> = text[close + 2..].split(' ').collect();
    let parent = fields
        .get(1)
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or_else(|| LaunchProcessError::MalformedStat {
            message: "missing or invalid parent pid field".to_string(),
        })?;
    let group = fields
        .get(2)
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or_else(|| LaunchProcessError::MalformedStat {
            message: "missing or invalid pgrp field".to_string(),
        })?;
    Ok(LinuxStat {
        name,
        parent,
        group,
    })
}

/// Parses Linux NUL-delimited `/proc/<pid>/cmdline`, dropping a trailing empty element if present.
#[must_use]
pub fn parse_linux_cmdline(text: &str) -> Vec<String> {
    let mut argv: Vec<String> = text.split('\0').map(str::to_string).collect();
    if argv.last().is_some_and(String::is_empty) {
        argv.pop();
    }
    argv
}

/// Injectable Linux `/proc` filesystem reader.
pub trait ProcFs {
    /// Reads `/proc/<pid>/stat`.
    fn read_stat(&self, pid: u32) -> Result<String, LaunchProcessError>;
    /// Lists thread directory names under `/proc/<pid>/task`.
    fn list_tasks(&self, pid: u32) -> Result<Vec<String>, LaunchProcessError>;
    /// Reads `/proc/<pid>/task/<tid>/children`.
    fn read_task_children(&self, pid: u32, tid: &str) -> Result<String, LaunchProcessError>;
    /// Reads `/proc/<pid>/cmdline`.
    fn read_cmdline(&self, pid: u32) -> Result<String, LaunchProcessError>;
}

/// Local filesystem [`ProcFs`] rooted at an injectable directory (typically `/proc`).
#[derive(Debug, Clone)]
pub struct RealProcFs {
    pub root: PathBuf,
}

impl Default for RealProcFs {
    fn default() -> Self {
        Self {
            root: PathBuf::from("/proc"),
        }
    }
}

impl RealProcFs {
    /// Creates a [`RealProcFs`] backed by `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl ProcFs for RealProcFs {
    fn read_stat(&self, pid: u32) -> Result<String, LaunchProcessError> {
        let path = self.root.join(pid.to_string()).join("stat");
        std::fs::read_to_string(&path)
            .map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))
    }

    fn list_tasks(&self, pid: u32) -> Result<Vec<String>, LaunchProcessError> {
        let path = self.root.join(pid.to_string()).join("task");
        let entries = std::fs::read_dir(&path)
            .map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))?;
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }

    fn read_task_children(&self, pid: u32, tid: &str) -> Result<String, LaunchProcessError> {
        let path = self
            .root
            .join(pid.to_string())
            .join("task")
            .join(tid)
            .join("children");
        std::fs::read_to_string(&path)
            .map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))
    }

    fn read_cmdline(&self, pid: u32) -> Result<String, LaunchProcessError> {
        let path = self.root.join(pid.to_string()).join("cmdline");
        std::fs::read_to_string(&path)
            .map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))
    }
}

/// Entry returned by macOS `darwinProcessGroup`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DarwinProcEntry {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
}

/// Injectable macOS sysctl process-group reader.
pub trait DarwinProcessReader {
    /// Returns all processes in `pid`'s process group, or `None` if unavailable.
    fn process_group(&self, pid: u32) -> Option<Vec<DarwinProcEntry>>;
    /// Returns `argv` for `pid`, or `None` if unavailable.
    fn argv(&self, pid: u32) -> Option<Vec<String>>;
}

fn linux_thread_children(pid: u32, proc_fs: &dyn ProcFs) -> Result<Vec<u32>, LaunchProcessError> {
    let tasks = proc_fs.list_tasks(pid)?;
    let mut children = Vec::new();
    for task in tasks {
        let list = proc_fs.read_task_children(pid, &task)?;
        for word in list.split(' ') {
            if !word.is_empty()
                && let Ok(child_pid) = word.parse::<u32>()
            {
                children.push(child_pid);
            }
        }
    }
    Ok(children)
}

fn linux_children(pid: u32, proc_fs: &dyn ProcFs) -> Result<Vec<u32>, LaunchProcessError> {
    linux_thread_children(pid, proc_fs).or_else(|_| linux_thread_children(pid, proc_fs))
}

fn linux_below(pid: u32, proc_fs: &dyn ProcFs) -> Result<Vec<JobProcess>, LaunchProcessError> {
    let root_stat = parse_linux_stat(&proc_fs.read_stat(pid)?)?;
    let group = root_stat.group;
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    seen.insert(pid);
    let mut level = vec![pid];

    while !level.is_empty() && found.len() < JOB_MAX {
        let mut next = Vec::new();
        for parent in level {
            let children = linux_children(parent, proc_fs).unwrap_or_default();
            for child in children {
                if !seen.insert(child) {
                    continue;
                }
                let Ok(stat_text) = proc_fs.read_stat(child) else {
                    continue;
                };
                let Ok(stat) = parse_linux_stat(&stat_text) else {
                    continue;
                };
                if stat.group != group {
                    continue;
                }
                let cmdline = proc_fs.read_cmdline(child).unwrap_or_default();
                let argv = parse_linux_cmdline(&cmdline);
                found.push(JobProcess {
                    pid: child,
                    name: stat.name,
                    argv,
                });
                next.push(child);
            }
        }
        level = next;
    }

    Ok(found)
}

fn darwin_below(pid: u32, darwin: &dyn DarwinProcessReader) -> Option<Vec<JobProcess>> {
    let group = darwin.process_group(pid)?;
    let mut found = Vec::new();
    let mut level = vec![pid];
    while !level.is_empty() {
        let mut next = Vec::new();
        for entry in &group {
            if level.contains(&entry.parent) && entry.pid != pid {
                found.push(JobProcess {
                    pid: entry.pid,
                    name: entry.name.clone(),
                    argv: darwin.argv(entry.pid).unwrap_or_default(),
                });
                next.push(entry.pid);
            }
        }
        level = next;
    }
    Some(found)
}

/// Returns the processes below `pid` in its foreground job, nearest first, or `None` when
/// unreadable (invalid PID, unsupported platform, or exited process).
#[must_use]
pub fn job_processes_below(
    pid: i64,
    platform: Platform,
    proc_fs: &dyn ProcFs,
    darwin: Option<&dyn DarwinProcessReader>,
) -> Option<Vec<JobProcess>> {
    if pid <= 0 {
        return None;
    }
    let Ok(pid_u32) = u32::try_from(pid) else {
        return None;
    };
    match platform {
        Platform::Linux => linux_below(pid_u32, proc_fs).ok(),
        Platform::Darwin => darwin.and_then(|reader| darwin_below(pid_u32, reader)),
        Platform::Win32 | Platform::Other => None,
    }
}
