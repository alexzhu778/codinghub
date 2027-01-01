//! Linux Unix-domain socket peer and file-descriptor inspection
//! (1:1 port of `server/unix-peer.ts`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use ovis_herdr_env::env_traits::{CommandRequest, CommandRunner};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::LaunchProcessError;

/// Maximum open file descriptors inspected for a single process.
pub const MAX_DESCRIPTOR_COUNT: usize = 512;

fn socket_inode_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^socket:\[(\d+)\]$").expect("static socket inode regex")
    })
}

fn proc_net_unix_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^\S+:\s+\S+\s+\S+\s+\S+\s+0001\s+\S+\s+(\d+)\s+(/.*)$")
            .expect("static proc net unix regex")
    })
}

fn ss_pair_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^u_str\s+.*\s(-?\d+)\s+\*\s+(-?\d+)\s*$").expect("static ss pair regex")
    })
}

/// Normalizes a socket inode printed by `ss` (which iproute2 6.1 prints as signed 32-bit)
/// into its unsigned 32-bit decimal string (`BigInt(printed) & 0xffffffffn`).
pub fn ss_inode(printed: &str) -> Result<String, LaunchProcessError> {
    let trimmed = js_blank::js_trim(printed);
    let parsed = trimmed
        .parse::<i128>()
        .map_err(|_| LaunchProcessError::InvalidInode {
            value: printed.to_string(),
        })?;
    let masked = (parsed as u128) & 0xffff_ffff_u128;
    Ok(masked.to_string())
}

/// Lists the open file descriptor symlink targets under `<proc_root>/<pid>/fd`.
///
/// Returns `Ok(None)` when the directory cannot be listed, contains more than
/// [`MAX_DESCRIPTOR_COUNT`] descriptors, or any symlink cannot be read.
pub fn descriptor_targets(
    pid: u32,
    proc_root: &Path,
) -> Result<Option<BTreeMap<String, String>>, LaunchProcessError> {
    let fd_dir = proc_root.join(pid.to_string()).join("fd");
    let entries = match std::fs::read_dir(&fd_dir) {
        Ok(dir) => dir,
        Err(_) => return Ok(None),
    };

    let mut descriptors = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return Ok(None);
        };
        if let Some(name) = entry.file_name().to_str() {
            descriptors.push(name.to_string());
        }
    }
    if descriptors.len() > MAX_DESCRIPTOR_COUNT {
        return Ok(None);
    }

    let mut targets = BTreeMap::new();
    for descriptor in descriptors {
        let link = fd_dir.join(&descriptor);
        let Ok(target) = std::fs::read_link(&link) else {
            return Ok(None);
        };
        targets.insert(descriptor, target.to_string_lossy().into_owned());
    }
    Ok(Some(targets))
}

/// Extracts all socket inode strings from a descriptor target map (`socket:[<inode>]`).
#[must_use]
pub fn socket_inodes(targets: &BTreeMap<String, String>) -> BTreeSet<String> {
    let re = socket_inode_re();
    targets
        .values()
        .filter_map(|target| re.captures(target).and_then(|c| c.get(1)))
        .map(|m| m.as_str().to_string())
        .collect()
}

/// Returns `true` if `after` is `Some` and contains the exact same descriptor-to-target mapping
/// as `before`.
#[must_use]
pub fn same_descriptors(
    before: &BTreeMap<String, String>,
    after: Option<&BTreeMap<String, String>>,
) -> bool {
    let Some(after_map) = after else {
        return false;
    };
    after_map.len() == before.len()
        && before
            .iter()
            .all(|(desc, target)| after_map.get(desc) == Some(target))
}

/// Parsed Linux Unix stream socket peer and bound-path tables.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnixSocketTable {
    pub peers: BTreeMap<String, String>,
    pub names: BTreeMap<String, String>,
}

/// Pure parser combining `/proc/net/unix` content and `ss -xHn state established` stdout.
#[must_use]
pub fn parse_unix_socket_table(proc_net_unix: &str, ss_stdout: &str) -> UnixSocketTable {
    let mut names = BTreeMap::new();
    let name_re = proc_net_unix_name_re();
    for line in proc_net_unix.split('\n') {
        if let Some(hit) = name_re.captures(line)
            && let (Some(inode), Some(path)) = (hit.get(1), hit.get(2))
        {
            names.insert(inode.as_str().to_string(), path.as_str().to_string());
        }
    }

    let mut peers = BTreeMap::new();
    let pair_re = ss_pair_re();
    for line in ss_stdout.split('\n') {
        if let Some(pair) = pair_re.captures(line)
            && let (Some(left), Some(right)) = (pair.get(1), pair.get(2))
            && let (Ok(left_norm), Ok(right_norm)) =
                (ss_inode(left.as_str()), ss_inode(right.as_str()))
        {
            peers.insert(left_norm, right_norm);
        }
    }

    UnixSocketTable { peers, names }
}

/// Reads `/proc/net/unix` (at `proc_net_unix_path`) and executes `ss -xHn state established`
/// through the injectable [`CommandRunner`].
pub fn unix_socket_table(
    proc_net_unix_path: &Path,
    runner: &dyn CommandRunner,
) -> Result<Option<UnixSocketTable>, LaunchProcessError> {
    let Ok(sockets) = std::fs::read_to_string(proc_net_unix_path) else {
        return Ok(None);
    };
    let mut req = CommandRequest::new(
        "ss",
        vec![
            "-xHn".to_string(),
            "state".to_string(),
            "established".to_string(),
        ],
    );
    req.timeout_ms = Some(1_000);
    req.max_stdout_bytes = Some(2 * 1024 * 1024);
    let Ok(output) = runner.run(&req) else {
        return Ok(None);
    };
    if output.timed_out || output.code != Some(0) {
        return Ok(None);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(Some(parse_unix_socket_table(&sockets, &stdout)))
}
