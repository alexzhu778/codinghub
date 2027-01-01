//! Deterministic session binding state, peer disambiguation, and fresh-session resolution.
//!
//! Port of the pure/store-backed binding state from `ovis/server/codex.ts` (lines 2209–2249,
//! 2730–2778, 2861–2906, 3019–3046, 3463–3479) so Layer 3 (`ovis-codex-live-reader`) can
//! compose live process/pane discovery cleanly on top of this crate.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use ovis_codex_rollout_parser::codex_rollout_path;
use ovis_pane_state::start_screen::codex_start_screen_unused;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::matching::{
    Candidate, FirstExchangeCandidate, binding_screen, match_codex_first_exchange,
    match_codex_transcript, matching_codex_exchanges, normalize_display,
};
use crate::store::{CodexThreadStore, titled_candidate};

const MAX_BOUND_ROLLOUTS: usize = 64;

/// A remembered pane-to-rollout binding (`boundRollouts` entry in `ovis/server/codex.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundRollout {
    /// Process identity key (e.g. comma-joined sorted PIDs or `kiro:<id>`).
    pub processes: String,
    /// Canonical rollout path bound to the pane.
    pub path: String,
    /// Timestamp in milliseconds when the binding was recorded.
    pub at_ms: i64,
    /// Whether the binding came from a terminal-title candidate outside the folder.
    #[serde(default)]
    pub titled: bool,
    /// SHA-256 hex digest of `shown_screen(screen, false)` at bind time.
    #[serde(default)]
    pub screen_hash: Option<String>,
}

/// Deterministic LRU state tracking pane-to-rollout bindings (`boundRollouts` in `codex.ts`).
#[derive(Debug, Clone, Default)]
pub struct SessionBindingState {
    bound: IndexMap<String, BoundRollout>,
}

impl SessionBindingState {
    /// Creates an empty binding table.
    #[must_use]
    pub fn new() -> Self {
        Self {
            bound: IndexMap::new(),
        }
    }

    /// Returns the binding for `pane_id`, if any.
    #[must_use]
    pub fn get(&self, pane_id: &str) -> Option<&BoundRollout> {
        self.bound.get(pane_id)
    }

    /// Returns the number of currently bound panes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bound.len()
    }

    /// Returns `true` if no panes are currently bound.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bound.is_empty()
    }

    /// Inserts or refreshes a pane binding, enforcing the 64-entry LRU cap.
    pub fn bind(&mut self, pane_id: impl Into<String>, entry: BoundRollout) {
        let key = pane_id.into();
        self.bound.shift_remove(&key);
        self.bound.insert(key, entry);
        while self.bound.len() > MAX_BOUND_ROLLOUTS {
            self.bound.shift_remove_index(0);
        }
    }

    /// Convenience helper to bind a pane from a raw screen string, hashing it with [`binding_screen`].
    pub fn bind_screen(
        &mut self,
        pane_id: impl Into<String>,
        processes: impl Into<String>,
        path: impl Into<String>,
        at_ms: i64,
        screen: &str,
        titled: bool,
    ) {
        self.bind(
            pane_id,
            BoundRollout {
                processes: processes.into(),
                path: path.into(),
                at_ms,
                titled,
                screen_hash: Some(binding_screen(screen)),
            },
        );
    }

    /// Removes the binding for `pane_id`.
    pub fn unbind(&mut self, pane_id: &str) -> Option<BoundRollout> {
        self.bound.shift_remove(pane_id)
    }

    /// Drops bindings for any pane not in `open_pane_ids`.
    pub fn prune_closed(&mut self, open_pane_ids: &HashSet<String>) {
        self.bound
            .retain(|pane_id, _| open_pane_ids.contains(pane_id));
    }

    /// Clears all bindings.
    pub fn clear(&mut self) {
        self.bound.clear();
    }

    /// Filters out rollouts bound to other panes or present in `claimed` (`theirs` in `codex.ts`).
    #[must_use]
    pub fn theirs(
        &self,
        rollouts: &[String],
        pane_id: &str,
        claimed: &HashSet<String>,
    ) -> Vec<String> {
        let elsewhere: HashSet<&str> = self
            .bound
            .iter()
            .filter(|(pane, _)| pane.as_str() != pane_id)
            .map(|(_, b)| b.path.as_str())
            .collect();
        rollouts
            .iter()
            .filter(|r| !elsewhere.contains(r.as_str()) && !claimed.contains(r.as_str()))
            .cloned()
            .collect()
    }

    /// Lists interactive threads in `cwd` created at or after `since_secs` that are not
    /// excluded by `except_id` and not already bound to another pane (`newerThreads` in `codex.ts`).
    #[allow(clippy::too_many_arguments)]
    pub fn newer_threads(
        &self,
        store: &dyn CodexThreadStore,
        cwd: &str,
        since_secs: i64,
        except_id: Option<&str>,
        pane_id: &str,
        home: &Path,
        mut firsts: Option<&mut HashMap<String, String>>,
    ) -> Result<Vec<String>> {
        let rows = store.list_newer_interactive_in_cwd(cwd, since_secs, except_id)?;
        let mut paths = Vec::with_capacity(rows.len());
        for row in rows {
            let resolved = codex_rollout_path(Path::new(&row.rollout_path), home)
                .ok()
                .flatten()
                .map_or_else(
                    || row.rollout_path.clone(),
                    |p| p.to_string_lossy().into_owned(),
                );
            if let (Some(map), Some(msg)) = (firsts.as_deref_mut(), row.first_user_message) {
                map.insert(resolved.clone(), msg);
            }
            paths.push(resolved);
        }
        Ok(self.theirs(&paths, pane_id, &HashSet::new()))
    }

    /// Validates an existing binding for `pane_id` against the store (`codexOpenRollout` tail).
    ///
    /// Returns `Ok(Some(bound_path))` if the binding still matches `processes`, resolves inside
    /// `home`, has not been titled away, and has no newer unclaimed interactive thread in `cwd`.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_binding(
        &self,
        store: &dyn CodexThreadStore,
        pane_id: &str,
        processes: &str,
        cwd: &str,
        home: &Path,
        title: Option<&str>,
        agent_cwds: &[Option<&str>],
        has_codex_processes: bool,
    ) -> Result<Option<String>> {
        let Some(bound) = self.bound.get(pane_id) else {
            return Ok(None);
        };
        if bound.processes != processes || processes.is_empty() || cwd.is_empty() {
            return Ok(None);
        }
        if codex_rollout_path(Path::new(&bound.path), home)?.is_none() {
            return Ok(None);
        }
        let titled_away = if bound.titled {
            let cand = titled_candidate(store, title, agent_cwds, has_codex_processes, home)?;
            cand.as_deref() != Some(Path::new(&bound.path))
        } else {
            false
        };
        if titled_away {
            store.settled()?;
            return Ok(None);
        }
        let newer = self.newer_threads(
            store,
            cwd,
            bound.at_ms.div_euclid(1000),
            None,
            pane_id,
            home,
            None,
        )?;
        store.settled()?;
        Ok(if newer.is_empty() {
            Some(bound.path.clone())
        } else {
            None
        })
    }

    /// Deterministic peer claimer mirroring `claimedByOtherPanes` in `ovis/server/codex.ts`.
    ///
    /// For each peer pane observation, attempts to match `peer.screen` against `thread_candidates`
    /// plus `own_candidates` (and the peer's existing bound rollout if distinct). If a thread in
    /// `threads` uniquely matches and its `first_user_message` (when present in `firsts`) is at
    /// least 8 normalized characters and appears on the peer's screen, that thread is claimed and
    /// bound to the peer pane.
    pub fn claim_from_peer_screens(
        &mut self,
        threads: &[String],
        thread_candidates: &[Candidate],
        own_candidates: &[Candidate],
        firsts: &HashMap<String, String>,
        peers: &[PeerScreenObservation],
        now_ms: i64,
    ) -> HashSet<String> {
        let mut claimed = HashSet::new();
        if thread_candidates.is_empty() || peers.is_empty() {
            return claimed;
        }
        let thread_set: HashSet<&str> = threads.iter().map(String::as_str).collect();
        let empty_set = HashSet::new();
        let empty_said = HashMap::new();

        for peer in peers.iter().take(8) {
            let mut possible_map: IndexMap<String, Candidate> = IndexMap::new();
            for c in thread_candidates {
                possible_map.insert(c.path.clone(), c.clone());
            }
            for c in own_candidates {
                possible_map.insert(c.path.clone(), c.clone());
            }
            if let Some(ref existing) = peer.bound_candidate {
                possible_map.insert(existing.path.clone(), existing.clone());
            }
            let possible: Vec<Candidate> = possible_map.into_values().collect();
            let Some(shown) = match_codex_transcript(
                &peer.screen,
                &possible,
                &empty_set,
                &empty_said,
                false,
                None,
            ) else {
                continue;
            };
            if !thread_set.contains(shown.as_str()) {
                continue;
            }
            if let Some(first_msg) = firsts.get(&shown) {
                let norm_first = normalize_display(first_msg);
                let prefix: String = norm_first.chars().take(48).collect();
                if prefix.chars().count() < 8 || !normalize_display(&peer.screen).contains(&prefix)
                {
                    continue;
                }
            }
            claimed.insert(shown.clone());
            if !peer.process_key.is_empty() {
                self.bind(
                    peer.pane_id.clone(),
                    BoundRollout {
                        processes: peer.process_key.clone(),
                        path: shown,
                        at_ms: now_ms,
                        titled: false,
                        screen_hash: None,
                    },
                );
            }
        }
        claimed
    }
}

/// Snapshot of a peer pane's screen and process state for [`SessionBindingState::claim_from_peer_screens`].
#[derive(Debug, Clone)]
pub struct PeerScreenObservation {
    pub pane_id: String,
    pub process_key: String,
    pub screen: String,
    pub bound_candidate: Option<Candidate>,
}

/// Process metadata required by [`codex_fresh_session`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshSessionProcess {
    pub pid: u32,
    pub argv: Vec<String>,
    /// Resolved `CODEX_HOME` for this process when known for certain (`certainProcessCodexHome`).
    pub codex_home: Option<PathBuf>,
    /// Lower bound on the process start timestamp in Unix milliseconds (`processStartLowerBound`).
    pub start_lower_bound_ms: Option<i64>,
}

/// Determines whether a Codex pane is an unused fresh session (`codexFreshSession` in `codex.ts`).
///
/// Returns `Ok(Some("unwritten:codex:<pane_id>:<process_key>"))` only when:
/// 1. `codex_start_screen_unused(screen)` is `true`;
/// 2. `process_key` does not start with `"tmux:"`, `processes` is non-empty, and no process
///    was launched with `resume` or `fork`;
/// 3. The Codex home is configured explicitly or known for certain on every process;
/// 4. Every process has a known `start_lower_bound_ms`;
/// 5. If `store` is present (i.e. `state_5.sqlite` exists), `cwds` is non-empty and the store
///    contains no interactive thread in `cwds` with a first message begun/updated since
///    `floor(min_start_ms / 1000) - 1`, and `store.settled()` succeeds.
pub fn codex_fresh_session(
    pane_id: &str,
    process_key: &str,
    processes: &[FreshSessionProcess],
    cwds: &[String],
    configured_home: Option<&Path>,
    screen: &str,
    store: Option<&dyn CodexThreadStore>,
) -> Result<Option<String>> {
    if !codex_start_screen_unused(screen) {
        return Ok(None);
    }
    if process_key.starts_with("tmux:")
        || processes.is_empty()
        || processes
            .iter()
            .any(|p| p.argv.iter().any(|w| w == "resume" || w == "fork"))
    {
        return Ok(None);
    }
    if configured_home.is_none() && processes.iter().any(|p| p.codex_home.is_none()) {
        return Ok(None);
    }
    let mut min_start: Option<i64> = None;
    for proc_info in processes {
        let Some(started) = proc_info.start_lower_bound_ms else {
            return Ok(None);
        };
        min_start = Some(match min_start {
            Some(cur) => cur.min(started),
            None => started,
        });
    }
    let Some(min_start_ms) = min_start else {
        return Ok(None);
    };
    let since_secs = min_start_ms.div_euclid(1000) - 1;

    if let Some(store) = store {
        let named: Vec<String> = cwds.iter().filter(|c| !c.is_empty()).cloned().collect();
        if named.is_empty() {
            return Ok(None);
        }
        let begun = store.has_begun_interactive_since(&named, since_secs)?;
        store.settled()?;
        if begun {
            return Ok(None);
        }
    }

    Ok(Some(format!("unwritten:codex:{pane_id}:{process_key}")))
}

/// Peer pane data for [`peers_first_exchanges`].
#[derive(Debug, Clone)]
pub struct PeerFirstExchange {
    pub pane_id: String,
    pub screen: String,
    pub start_lower_bound_ms: Option<f64>,
}

/// Iteratively assigns newly-created first-exchange threads to peer panes so the current pane
/// can exclude them (`peersFirstExchanges` in `ovis/server/codex.ts`).
///
/// Returns `None` if two peers' screens both match the same assigned thread.
#[must_use]
pub fn peers_first_exchanges(
    own_screen: &str,
    candidates: &[FirstExchangeCandidate],
    peers: &[PeerFirstExchange],
    excluded: &HashSet<String>,
) -> Option<HashSet<String>> {
    let mut owners: IndexMap<String, usize> = IndexMap::new();
    let mut found = true;
    while found {
        found = false;
        for (index, peer) in peers.iter().enumerate() {
            let Some(start) = peer.start_lower_bound_ms else {
                continue;
            };
            if owners.values().any(|&owner_idx| owner_idx == index) {
                continue;
            }
            let mut ex = excluded.clone();
            ex.extend(owners.keys().cloned());
            let Some(path) = match_codex_first_exchange(&peer.screen, candidates, start, &ex)
            else {
                continue;
            };
            let single: Vec<FirstExchangeCandidate> = candidates
                .iter()
                .filter(|c| c.path == path)
                .cloned()
                .collect();
            if !matching_codex_exchanges(own_screen, &single, 1).is_empty() {
                continue;
            }
            owners.insert(path, index);
            found = true;
        }
    }
    for (path, &owner) in &owners {
        let thread: Vec<FirstExchangeCandidate> = candidates
            .iter()
            .filter(|c| c.path == *path)
            .cloned()
            .collect();
        if peers.iter().enumerate().any(|(index, peer)| {
            index != owner && !matching_codex_exchanges(&peer.screen, &thread, 1).is_empty()
        }) {
            return None;
        }
    }
    Some(owners.into_keys().collect())
}
