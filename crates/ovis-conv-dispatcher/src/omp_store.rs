//! OMP session store validation and descriptor-pinned transcript authorization.
//!
//! Mirrors `ompSessionStore`, `ompAuthorizedTranscript`, and `ompTranscriptPath`
//! in `ovis/server/conversation.ts:1786-1881`.

use std::path::{Component, Path, PathBuf};

use ovis_conv_normalize::ConversationSource;
use ovis_conversation_and_ledgers::held_open::{
    Held, HeldKind, held_open_platform, open_held_directory,
};
use ovis_conversation_and_ledgers::transcript_store::{
    AuthorizedTranscript, authorized_transcript, unwritten_session,
};
use ovis_pi_omp_stores::common::HeldTranscriptProbe;
use ovis_pi_omp_stores::omp::{OmpRoute, omp_route_owns, omp_route_store, omp_route_transcript};

use crate::error::{ConvDispatcherError, Result};

/// Result of authorizing an OMP transcript along with its descriptor-pinned blob store identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmpAuthorizedTranscript {
    pub path: String,
    pub blobs: Option<String>,
}

/// Resolved OMP transcript path, blob store identity, and exact file identity (`dev:ino`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmpResolvedTranscript {
    pub path: String,
    pub blobs: Option<String>,
    pub identity: Option<String>,
}

fn is_windows_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    path.starts_with(r"\\") || path.starts_with("//")
}

fn is_posix_absolute(path: &str) -> bool {
    path.starts_with('/')
}

fn normalize_path_segments(path: &str, windows_style: bool) -> (String, Vec<String>) {
    let normalized = if windows_style {
        path.replace('/', "\\")
    } else {
        path.to_string()
    };

    let (prefix, rest) = if windows_style {
        let bytes = normalized.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = format!("{}:\\", (bytes[0] as char).to_ascii_uppercase());
            let tail = normalized[2..].trim_start_matches('\\');
            (drive, tail)
        } else if let Some(tail) = normalized.strip_prefix(r"\\") {
            (r"\\".to_string(), tail)
        } else {
            (String::new(), normalized.as_str())
        }
    } else if let Some(tail) = normalized.strip_prefix('/') {
        ("/".to_string(), tail)
    } else {
        (String::new(), normalized.as_str())
    };

    let sep = if windows_style { '\\' } else { '/' };
    let mut stack: Vec<String> = Vec::new();
    for part in rest.split(sep) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if stack.pop().is_none() && prefix.is_empty() {
                stack.push("..".to_string());
            }
        } else {
            stack.push(part.to_string());
        }
    }
    (prefix, stack)
}

fn join_normalized(prefix: &str, segments: &[String], windows_style: bool) -> String {
    let sep = if windows_style { "\\" } else { "/" };
    if segments.is_empty() {
        return prefix.to_string();
    }
    format!("{prefix}{}", segments.join(sep))
}

fn store_relative_parts(root: &str, file: &str, windows_style: bool) -> Option<Vec<String>> {
    let (root_prefix, root_segs) = normalize_path_segments(root, windows_style);
    let (file_prefix, file_segs) = normalize_path_segments(file, windows_style);

    if windows_style {
        if !root_prefix.eq_ignore_ascii_case(&file_prefix) {
            return None;
        }
    } else if root_prefix != file_prefix {
        return None;
    }

    if file_segs.len() <= root_segs.len() {
        return None;
    }

    for (r, f) in root_segs.iter().zip(file_segs.iter()) {
        let same = if windows_style {
            r.eq_ignore_ascii_case(f)
        } else {
            r == f
        };
        if !same {
            return None;
        }
    }

    let rel: Vec<String> = file_segs[root_segs.len()..].to_vec();
    if rel.is_empty() || rel.iter().any(|s| s == ".." || s.is_empty()) {
        return None;
    }
    Some(rel)
}

/// Returns the OMP session store holding `value`, or `None` unless `value` is a `.jsonl`
/// transcript inside `<home>/.omp/agent/sessions` or `<home>/.omp/profiles/<name>/agent/sessions`.
///
/// Mirrors `ompSessionStore` in `ovis/server/conversation.ts:1786-1794`.
#[must_use]
pub fn omp_session_store(value: &str, home: &str, windows_style: bool) -> Option<String> {
    if !value.ends_with(".jsonl") {
        return None;
    }
    let abs_ok = if windows_style {
        is_windows_absolute(value) && is_windows_absolute(home)
    } else {
        is_posix_absolute(value) && is_posix_absolute(home)
    };
    if !abs_ok {
        return None;
    }

    let (home_prefix, mut store_segs) = normalize_path_segments(home, windows_style);
    let mut profiles_segs = store_segs.clone();

    store_segs.extend([".omp".into(), "agent".into(), "sessions".into()]);
    let store = join_normalized(&home_prefix, &store_segs, windows_style);
    if store_relative_parts(&store, value, windows_style).is_some() {
        return Some(store);
    }

    profiles_segs.extend([".omp".into(), "profiles".into()]);
    let profiles = join_normalized(&home_prefix, &profiles_segs, windows_style);
    let parts = store_relative_parts(&profiles, value, windows_style)?;
    if parts.len() < 4 || parts[1] != "agent" || parts[2] != "sessions" {
        return None;
    }
    let mut profile_store_segs = profiles_segs;
    profile_store_segs.push(parts[0].clone());
    profile_store_segs.push("agent".to_string());
    profile_store_segs.push("sessions".to_string());
    Some(join_normalized(
        &home_prefix,
        &profile_store_segs,
        windows_style,
    ))
}

/// Authorizes an OMP transcript and extracts its blob store identity through held directory
/// descriptors without following symlinks.
///
/// Mirrors `ompAuthorizedTranscript` in `ovis/server/conversation.ts:1813-1839`.
#[must_use]
pub fn omp_authorized_transcript(authorized: &AuthorizedTranscript) -> OmpAuthorizedTranscript {
    let platform = if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "other"
    };
    let blobs = if held_open_platform(platform) {
        omp_blob_identity(authorized)
    } else {
        None
    };
    OmpAuthorizedTranscript {
        path: authorized.path.to_string_lossy().into_owned(),
        blobs,
    }
}

fn omp_blob_identity(authorized: &AuthorizedTranscript) -> Option<String> {
    let root = &authorized.root;
    let path = &authorized.path;
    if root.file_name().and_then(|n| n.to_str()) != Some("sessions") {
        return None;
    }
    let rel = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => os.to_str().map(String::from),
            _ => None,
        })
        .collect();
    // omp's managed store: <data>/sessions/<cwd>/<id>.jsonl, or a subagent's file a level below it
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }

    let data_dir = root.parent()?;
    let data = open_held_directory(data_dir).ok()?;
    if !data.is_at(data_dir) {
        return None;
    }
    let mut at = data.open("sessions", HeldKind::Directory).ok()?;
    for (index, name) in parts.iter().enumerate() {
        let kind = if index + 1 == parts.len() {
            HeldKind::File
        } else {
            HeldKind::Directory
        };
        at = at.open(name, kind).ok()?;
    }
    let file_stat = at.stat().ok()?;
    if file_stat.identity != authorized.identity {
        return None;
    }
    let blobs = data.open("blobs", HeldKind::Directory).ok()?;
    let blobs_stat = blobs.stat().ok()?;
    Some(blobs_stat.identity)
}

/// Route resolution result for an OMP pane (mirrors `OmpPaneRouteResult`).
#[derive(Debug, Clone)]
pub enum OmpRouteResolution {
    /// No OMP process was found in the pane; fall back to default/profile stores.
    None,
    /// An OMP process exists but its store could not be proved; fail closed.
    Unproved,
    /// Proved OMP route for the pane.
    Route(Box<OmpRoute>),
}

struct NoopHeldProbe;

impl HeldTranscriptProbe for NoopHeldProbe {
    fn proc_fd_targets(&self, _pid: u64) -> Vec<String> {
        Vec::new()
    }
}

/// Resolves an OMP transcript path given a reported session path, pane cwd, user home,
/// optional proved OMP route, and optional held-transcript probe.
///
/// Mirrors `ompTranscriptPath` in `ovis/server/conversation.ts:1849-1881`.
pub fn resolve_omp_transcript(
    reported_path: Option<&str>,
    cwd: &str,
    home: &str,
    route: OmpRouteResolution,
    probe: Option<&dyn HeldTranscriptProbe>,
) -> Result<OmpResolvedTranscript> {
    let route = match route {
        OmpRouteResolution::Unproved => {
            return Err(ConvDispatcherError::unavailable("no_session_path"));
        }
        OmpRouteResolution::None => None,
        OmpRouteResolution::Route(r) => Some(r),
    };

    let store: Option<String> = match (&route, reported_path) {
        (None, Some(path)) => omp_session_store(path, home, false),
        (Some(r), Some(path)) => omp_route_store(r, path),
        (_, None) => None,
    };

    if let (Some(path), Some(store_dir)) = (reported_path, store.as_deref()) {
        if let Some(unwritten) = unwritten_session(Path::new(path), Path::new(store_dir)) {
            return Err(ConvDispatcherError::not_started(
                unwritten.id,
                ConversationSource::OmpTranscript,
                Some(unwritten.path.to_string_lossy().into_owned()),
            ));
        }
        if let Some(in_store) = authorized_transcript(Path::new(path), Path::new(store_dir)) {
            let owned = match &route {
                None => true,
                Some(r) => omp_route_owns(r, &in_store.path.to_string_lossy(), cwd),
            };
            if owned {
                let auth = omp_authorized_transcript(&in_store);
                return Ok(OmpResolvedTranscript {
                    path: auth.path,
                    blobs: auth.blobs,
                    identity: Some(in_store.identity),
                });
            }
        }
        if route.is_none() {
            return Err(ConvDispatcherError::unavailable("no_session_path"));
        }
    }

    let Some(r) = route else {
        return Err(ConvDispatcherError::unavailable("no_session_path"));
    };

    let noop = NoopHeldProbe;
    let probe_ref: &dyn HeldTranscriptProbe = probe.unwrap_or(&noop);
    let Some(held) = omp_route_transcript(&r, cwd, probe_ref) else {
        return Err(ConvDispatcherError::unavailable("no_session_path"));
    };
    let held_path = PathBuf::from(&held);
    let sessions_root = PathBuf::from(&r.layout.sessions);
    if let Some(auth_t) = authorized_transcript(&held_path, &sessions_root) {
        let auth = omp_authorized_transcript(&auth_t);
        Ok(OmpResolvedTranscript {
            path: auth.path,
            blobs: auth.blobs,
            identity: Some(auth_t.identity),
        })
    } else {
        Ok(OmpResolvedTranscript {
            path: held,
            blobs: None,
            identity: None,
        })
    }
}
