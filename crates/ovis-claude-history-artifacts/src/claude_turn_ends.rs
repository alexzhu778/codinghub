//! Port of `server/claude-turn-ends.ts`.
//!
//! Tracks how each Claude pane's turn ended (`failed`, `answered`, `running`, or `None`)
//! by reading the turn's slice of the session's transcript.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::stubs::{
    ClaudeTurnEnd, claude_last_turn_end, claude_transcript_start, plain, posix_basename_strip_ext,
};

/// How long before the working event that a turn began the transcript it writes may be:
/// the prompt is written first.
pub const START_SLACK_MS: i64 = 5_000;

const DEFAULT_TAIL_BYTES: u64 = 256 * 1024;
const DEFAULT_HEAD_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeSessionRef {
    pub path: PathBuf,
    pub live: bool,
}

pub trait ClaudeTurnEndsDeps {
    /// The pane's Claude session and its transcript (`ClaudeSubagentStatus.sessionOf`).
    fn session(&self, pane_id: &str) -> Option<ClaudeSessionRef>;
    fn session_id(&self, pane_id: &str) -> Option<String>;
    /// Another agent runs its Claude in the pane: that agent's record tells the turns there.
    fn wrapped(&self, pane_id: &str) -> bool;
    fn now(&self) -> i64;
}

#[derive(Debug, Clone)]
enum Mark {
    Tracked {
        path: PathBuf,
        id: String,
        from: u64,
        read: u64,
    },
    Pending {
        since: i64,
        rested: Option<i64>,
        looked: Option<String>,
    },
}

pub struct ClaudeTurnEnds<D: ClaudeTurnEndsDeps> {
    deps: D,
    looked: HashMap<String, Mark>,
    rested_at: HashMap<String, i64>,
}

impl<D: ClaudeTurnEndsDeps> ClaudeTurnEnds<D> {
    #[must_use]
    pub fn new(deps: D) -> Self {
        Self {
            deps,
            looked: HashMap::new(),
            rested_at: HashMap::new(),
        }
    }

    #[must_use]
    pub fn deps(&self) -> &D {
        &self.deps
    }

    pub fn deps_mut(&mut self) -> &mut D {
        &mut self.deps
    }

    /// Herdr reads the pane at work as a Claude: its turn's end is read from here on.
    pub fn began(&mut self, pane_id: &str) {
        let session = self.deps.session(pane_id);
        let file = session
            .as_ref()
            .filter(|s| s.live)
            .and_then(|s| plain(&s.path, None));
        let mark = match (session, file) {
            (Some(s), Some(f)) => Mark::Tracked {
                path: s.path,
                id: f.id,
                from: f.size,
                read: f.size,
            },
            _ => Mark::Pending {
                since: self.deps.now(),
                rested: self.rested_at.get(pane_id).copied(),
                looked: None,
            },
        };
        self.looked.insert(pane_id.to_owned(), mark);
    }

    /// No Claude's turn is in the pane.
    pub fn forget(&mut self, pane_id: &str) {
        self.looked.remove(pane_id);
        self.rested_at.remove(pane_id);
    }

    /// Herdr reads the pane at rest: a transcript begun no later than this is not a later turn's.
    pub fn rested(&mut self, pane_id: &str) {
        self.rested_at.insert(pane_id.to_owned(), self.deps.now());
    }

    /// A turn of the pane's is still to be read to its end.
    #[must_use]
    pub fn open(&self, pane_id: &str) -> bool {
        self.looked.contains_key(pane_id)
    }

    /// The turn answered: nothing more of it is read.
    pub fn settled(&mut self, pane_id: &str) {
        self.looked.remove(pane_id);
    }

    /// What the turn's part of the transcript says of its end, read anew each time the transcript
    /// grew; `None` when it did not.
    pub fn rest(&mut self, pane_id: &str) -> Option<ClaudeTurnEnd> {
        if !self.looked.contains_key(pane_id) || self.deps.wrapped(pane_id) {
            return None;
        }
        let session = self.deps.session(pane_id)?;
        if !session.live {
            return None;
        }

        let needs_promote = matches!(self.looked.get(pane_id), Some(Mark::Pending { .. }));
        if needs_promote {
            let expected_id = self.deps.session_id(pane_id);
            let path_str = session.path.to_string_lossy();
            let base = posix_basename_strip_ext(&path_str, ".jsonl");
            let found = if expected_id.as_deref() == Some(base) {
                plain(&session.path, None)
            } else {
                None
            };
            let found = found?;
            let looked_key = format!("{}\0{}\0{}", session.path.display(), found.id, found.size);
            if let Some(Mark::Pending {
                since,
                rested,
                looked,
            }) = self.looked.get_mut(pane_id)
            {
                if looked.as_deref() == Some(looked_key.as_str()) {
                    return None;
                }
                let began = claude_transcript_start(&session.path, &found, DEFAULT_HEAD_BYTES);
                let invalid = match began {
                    None => true,
                    Some(b) => b < (*since - START_SLACK_MS) || rested.is_some_and(|r| b <= r),
                };
                if invalid {
                    *looked = Some(looked_key);
                    return None;
                }
            }
            self.looked.insert(
                pane_id.to_owned(),
                Mark::Tracked {
                    path: session.path.clone(),
                    id: found.id,
                    from: 0,
                    read: 0,
                },
            );
        }

        let Some(Mark::Tracked {
            path,
            id,
            from,
            read,
        }) = self.looked.get_mut(pane_id)
        else {
            return None;
        };
        if session.path != *path {
            return None;
        }
        let file = plain(path, None)?;
        if file.id != *id || file.size <= *read {
            return None;
        }
        let end = claude_last_turn_end(path, &file, *from, DEFAULT_TAIL_BYTES);
        *read = file.size;
        end
    }

    /// The pane goes by another ID: what is kept of its turn goes with it.
    pub fn moved(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        if let Some(mark) = self.looked.remove(from) {
            self.looked.insert(to.to_owned(), mark);
        }
        if let Some(rest) = self.rested_at.remove(from) {
            self.rested_at.insert(to.to_owned(), rest);
        }
    }
}
