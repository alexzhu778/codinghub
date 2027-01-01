//! Top-level transcript page readers: [`transcript_page`] and [`agy_transcript_page`].
//!
//! Mirrors `transcriptPage`, `agyTranscriptPage`, and `transcriptPageRead` in
//! `ovis/server/conversation.ts:2803-2928`.

use std::fs;
use std::path::Path;

use ovis_conv_normalize::{
    AbandonedBranches, ConversationPage, ParseTurnsOptions, RecognizedConversation, RevisionStat,
    StreamSource, answer_version, page_prompts, parse_conversation_metadata, parse_turns,
};
use ovis_conversation_and_ledgers::conversation_shared::{
    FileIdValue, FileIdentity, bind_file, read_bound,
};
use serde_json::Value;

use crate::error::ConvPaginationError;
use crate::state::{
    CachedPage, PAGE_CACHE_LIMIT, TranscriptState, lock_for_path, remember_cached_page,
    remember_settled_page, with_global_state,
};
use crate::stream::{AgyProjection, build_transcript_stream};
use crate::window::{format_stream_cursor, parse_stream_cursor};

/// Optional authorized `(dev, ino)` file identity for [`agy_transcript_page`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthorizedIdentity {
    pub dev: u64,
    pub ino: u64,
}

impl TranscriptState {
    /// Reads a paginated transcript page for any supported non-Agy [`StreamSource`].
    ///
    /// Mirrors `transcriptPage` in `ovis/server/conversation.ts:2803-2818`.
    pub fn transcript_page(
        &mut self,
        source: StreamSource,
        path: &Path,
        page: &ConversationPage,
        codex_home: Option<&Path>,
        pi_agent_dir: Option<Option<&Path>>,
    ) -> Result<RecognizedConversation, ConvPaginationError> {
        if source == StreamSource::AgyTranscript {
            return Err(ConvPaginationError::UnsupportedEngine(
                "use agy_transcript_page for agy-transcript".to_string(),
            ));
        }
        read_bound(&[], || {
            self.transcript_page_read(source, path, page, codex_home, None, pi_agent_dir)
        })
    }

    /// Reads a paginated Agy transcript page using a precomputed [`AgyProjection`],
    /// overlaying Agy's model, reasoning effort, activity, and folded version.
    ///
    /// Mirrors `agyTranscriptPage` in `ovis/server/conversation.ts:2820-2842`.
    pub fn agy_transcript_page(
        &mut self,
        path: &Path,
        projection: &AgyProjection,
        page: &ConversationPage,
        codex_home: Option<&Path>,
        authorized: Option<AuthorizedIdentity>,
    ) -> Result<RecognizedConversation, ConvPaginationError> {
        let stat = RevisionStat::from_path(path)
            .map_err(|_| ConvPaginationError::unavailable("transcript_missing"))?;
        if let Some(auth) = authorized {
            if stat.dev != auth.dev || stat.ino != auth.ino {
                return Err(ConvPaginationError::ConversationReadPending);
            }
            let real =
                fs::canonicalize(path).map_err(|_| ConvPaginationError::ConversationReadPending)?;
            if real != path {
                return Err(ConvPaginationError::ConversationReadPending);
            }
        }

        let mut read = read_bound(&[], || {
            self.transcript_page_read(
                StreamSource::AgyTranscript,
                path,
                page,
                codex_home,
                Some(projection),
                None,
            )
        })?;

        let model = projection
            .model
            .clone()
            .or_else(|| read.metadata.model.clone());
        let reasoning_effort = if projection.model.is_some() {
            projection.reasoning_effort.clone()
        } else {
            projection
                .reasoning_effort
                .clone()
                .or_else(|| read.metadata.reasoning_effort.clone())
        };
        read.metadata.model = model.clone();
        read.metadata.reasoning_effort = reasoning_effort.clone();
        read.activity = Some(projection.activity.as_str().to_string());
        let model_sig = model.as_deref().unwrap_or("null");
        let effort_sig = reasoning_effort.as_deref().unwrap_or("null");
        read.version = answer_version(
            &read.version,
            &format!(
                "{model_sig}\0{effort_sig}\0{}",
                projection.activity.as_str()
            ),
        );
        Ok(read)
    }

    /// Core transcript page reader shared by [`Self::transcript_page`] and
    /// [`Self::agy_transcript_page`].
    ///
    /// Mirrors `transcriptPageRead` in `ovis/server/conversation.ts:2844-2928`.
    pub(crate) fn transcript_page_read(
        &mut self,
        source: StreamSource,
        path: &Path,
        page: &ConversationPage,
        codex_home: Option<&Path>,
        agy: Option<&AgyProjection>,
        pi_agent_dir: Option<Option<&Path>>,
    ) -> Result<RecognizedConversation, ConvPaginationError> {
        let stat = RevisionStat::from_path(path)
            .map_err(|_| ConvPaginationError::unavailable("transcript_missing"))?;
        bind_file(
            path,
            FileIdentity::new(
                FileIdValue::from_u64(stat.dev),
                FileIdValue::from_u64(stat.ino),
            ),
        );

        let mut stream = build_transcript_stream(
            source,
            path,
            stat,
            codex_home,
            agy,
            &mut self.revisions,
            &mut self.pi_tree,
        )?;
        let path_str = path.to_string_lossy().to_string();
        let prompts = page_prompts(page);
        let key = if let Some(ref before) = page.before {
            format!(
                "{path_str}\0{}\0before:{before}:{}:{prompts}",
                source.as_str(),
                page.since.as_deref().unwrap_or("")
            )
        } else {
            format!(
                "{path_str}\0{}\0from:{}:{prompts}",
                source.as_str(),
                page.from.as_deref().unwrap_or("")
            )
        };
        let catalogs_sig = match pi_agent_dir {
            None => String::new(),
            Some(None) => ":null".to_string(),
            Some(Some(p)) => format!(":{}", p.to_string_lossy()),
        };
        let fast_signature = if page.before.is_none() {
            Some(format!(
                "{}:{}:{}:{}:{}{catalogs_sig}",
                stream.id, stream.length, stat.size, stat.mtime_ns, stat.ctime_ns
            ))
        } else {
            None
        };
        let header_prefix = if page.before.is_none() {
            use std::io::Read as _;
            let take = usize::try_from(stat.size.min(4096)).unwrap_or(4096);
            let mut buf = vec![0u8; take];
            if take > 0 {
                if let Ok(mut f) = std::fs::File::open(path) {
                    let n = f.read(&mut buf).unwrap_or(0);
                    buf.truncate(n);
                } else {
                    buf.clear();
                }
            }
            buf
        } else {
            Vec::new()
        };
        if let Some(ref fsig) = fast_signature
            && let Some(cached) = self.page_cache.get(&key)
            && cached.signature == *fsig
        {
            if cached.header_hash == header_prefix {
                let version = answer_version(&key, fsig);
                return Ok(RecognizedConversation {
                    activity: None,
                    source: source.as_str().to_string(),
                    turns: cached.turns.clone(),
                    metadata: cached.metadata.clone(),
                    screen: None,
                    cursor: cached.cursor.clone(),
                    abandoned: cached.abandoned.clone(),
                    transcript_bytes: Some(stat.size),
                    history_id: stream.id,
                    version,
                });
            }
            self.page_cache.retain(|k, _| !k.starts_with(&path_str));
            self.tail_windows.shift_remove(&path_str);
            self.clear_scans.retain(|k, _| !k.starts_with(&path_str));
            self.live_scans.retain(|k, _| !k.starts_with(&path_str));
            self.settled_turns.retain(|k, _| !k.starts_with(&path_str));
            self.live_turns.retain(|k, _| !k.starts_with(&path_str));
        }

        self.apply_history_boundary(&path_str, &mut stream, source)?;

        let signature = if page.before.is_some() {
            format!("{}{catalogs_sig}", stream.id)
        } else {
            format!(
                "{}:{}:{}:{}:{}{catalogs_sig}",
                stream.id, stream.length, stat.size, stat.mtime_ns, stat.ctime_ns
            )
        };
        let version = answer_version(&key, &signature);
        let transcript_bytes = if page.before.is_none() {
            Some(stat.size)
        } else {
            None
        };

        if let Some(cached) = self.page_cache.get(&key)
            && cached.signature == signature
        {
            return Ok(RecognizedConversation {
                activity: None,
                source: source.as_str().to_string(),
                turns: cached.turns.clone(),
                metadata: cached.metadata.clone(),
                screen: None,
                cursor: cached.cursor.clone(),
                abandoned: cached.abandoned.clone(),
                transcript_bytes,
                history_id: stream.id,
                version,
            });
        }

        let start: usize;
        let mut text = String::new();
        let mut head = String::new();
        let mut live: Option<(
            Vec<ovis_conv_normalize::ConversationTurn>,
            ovis_conv_normalize::ConversationMetadata,
        )> = None;

        if let Some(ref before_cursor) = page.before {
            let before = parse_stream_cursor(&stream, before_cursor)?;
            let floor = match page.since.as_deref() {
                None => stream.floor,
                Some(since_cursor) => parse_stream_cursor(&stream, since_cursor)?,
            };
            if floor > before {
                return Err(ConvPaginationError::HistoryChanged);
            }
            if before == floor {
                start = floor;
            } else {
                let older =
                    self.page_before_cached(&path_str, &stream, source, before, floor, prompts)?;
                start = older.start;
                text = String::from_utf8_lossy(&older.bytes).into_owned();
            }
        } else {
            let held = match page.from.as_deref() {
                None => None,
                Some(from_cursor) => Some(parse_stream_cursor(&stream, from_cursor)?),
            };
            if let Some((newest_start, starts)) =
                self.newest_page(&path_str, &stream, source, prompts)?
            {
                start = match held {
                    Some(h) if h >= newest_start => h,
                    _ => newest_start,
                };
                live =
                    Some(self.live_turns(path, &stream, source, start, &starts, pi_agent_dir)?);
            } else {
                let whole = self.page_before_cached(
                    &path_str,
                    &stream,
                    source,
                    stream.length,
                    stream.floor,
                    prompts,
                )?;
                start = match held {
                    Some(h) if h >= whole.start => h,
                    _ => whole.start,
                };
                let rel = start.saturating_sub(whole.start).min(whole.bytes.len());
                text = String::from_utf8_lossy(&whole.bytes[rel..]).into_owned();
            }
        }

        if live.is_none() && page.before.is_none() && start > stream.floor {
            head = self.metadata_head(path, &stream, source, start)?;
        }
        let cursor = format_stream_cursor(&stream, start);

        let (parsed, live_metadata) = match live {
            Some((turns, meta)) => (turns, Some(meta)),
            None => {
                let mut opts = ParseTurnsOptions::unbounded();
                let turns = parse_turns(source, Some(path), &text, &mut opts)?;
                (turns, None)
            }
        };

        let is_before = page.before.is_some();
        let last_idx = parsed.len().saturating_sub(1);
        let needs_goal_wait_filter = parsed
            .iter()
            .enumerate()
            .any(|(idx, turn)| is_goal_wait_turn(turn) && (is_before || idx < last_idx));
        let turns = if needs_goal_wait_filter {
            parsed
                .into_iter()
                .enumerate()
                .filter(|(idx, turn)| !is_goal_wait_turn(turn) || (!is_before && *idx == last_idx))
                .map(|(_, turn)| turn)
                .collect()
        } else {
            parsed
        };

        let metadata = match live_metadata {
            Some(meta) => meta,
            None => parse_conversation_metadata(
                &format!("{head}\n{text}"),
                source.into(),
                None,
                pi_agent_dir.flatten(),
                None,
            ),
        };

        let abandoned = if source == StreamSource::PiTranscript {
            self.pi_tree
                .abandoned_turns(path, stat.size, None)
                .ok()
                .flatten()
                .map(|ab| AbandonedBranches {
                    count: ab.count,
                    branches: ab.branches,
                    summary: ab.summary,
                })
        } else {
            None
        };

        self.page_cache.shift_remove(&key);
        remember_cached_page(
            &mut self.page_cache,
            key,
            CachedPage {
                source,
                signature,
                header_hash: header_prefix,
                byte_size: 0,
                turns: turns.clone(),
                metadata: metadata.clone(),
                cursor: cursor.clone(),
                abandoned: abandoned.clone(),
            },
            PAGE_CACHE_LIMIT,
        );

        Ok(RecognizedConversation {
            activity: None,
            source: source.as_str().to_string(),
            turns,
            metadata,
            screen: None,
            cursor,
            abandoned,
            transcript_bytes,
            history_id: stream.id,
            version,
        })
    }
}

fn is_goal_wait_turn(turn: &ovis_conv_normalize::ConversationTurn) -> bool {
    turn.parts
        .first()
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("kind"))
        .and_then(Value::as_str)
        == Some("goal_wait")
}

fn run_per_path<R>(
    path: &Path,
    f: impl FnOnce(&mut TranscriptState) -> Result<R, ConvPaginationError>,
) -> Result<R, ConvPaginationError> {
    let file_lock = lock_for_path(path);
    let _file_guard = file_lock.lock().unwrap_or_else(|e| e.into_inner());
    let path_str = path.to_string_lossy().to_string();
    let prefix = format!("{path_str}\0");
    let mut local = TranscriptState::new();
    let mut initial_sigs: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let (start_forgets, start_floor) = with_global_state(|global| {
        if let Some(v) = global.file_revisions.remove(&path_str) {
            local.revisions = v;
        }
        if let Some(v) = global.file_pi_trees.remove(&path_str) {
            local.pi_tree = v;
        }
        if let Some(v) = global.clear_scans.get(&path_str) {
            local.clear_scans.insert(path_str.clone(), v.clone());
        }
        if let Some(v) = global.live_scans.get(&path_str) {
            local.live_scans.insert(path_str.clone(), v.clone());
        }
        if let Some(v) = global.tail_windows.get(&path_str) {
            local.tail_windows.insert(path_str.clone(), v.clone());
        }
        let settled_keys: Vec<String> = global
            .settled_turns
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in settled_keys {
            if let Some(v) = global.settled_turns.shift_remove(&k) {
                local.settled_turns.insert(k, v);
            }
        }
        if let Some(v) = global.live_turns.shift_remove(&path_str) {
            local.live_turns.insert(path_str.clone(), v);
        }
        for (k, v) in &global.page_cache {
            if k.starts_with(&prefix) {
                initial_sigs.insert(k.clone(), v.signature.clone());
                local.page_cache.insert(k.clone(), v.clone());
            }
        }
        (global.forgets, global.forgotten_floor)
    });
    let result = f(&mut local);
    with_global_state(|global| {
        let was_forgotten = global.forgotten_floor > start_floor
            || global.forgotten_paths.get(&path_str).copied().unwrap_or(0) > start_forgets;
        if was_forgotten {
            return;
        }
        global.file_revisions.insert(path_str.clone(), local.revisions);
        global.file_pi_trees.insert(path_str.clone(), local.pi_tree);
        if result.is_ok() {
            if let Some(v) = local.clear_scans.shift_remove(&path_str) {
                global.clear_scans.shift_remove(&path_str);
                global.clear_scans.insert(path_str.clone(), v);
            }
            if let Some(v) = local.live_scans.shift_remove(&path_str) {
                global.live_scans.shift_remove(&path_str);
                global.live_scans.insert(path_str.clone(), v);
            }
            if let Some(v) = local.tail_windows.shift_remove(&path_str) {
                global.tail_windows.shift_remove(&path_str);
                global.tail_windows.insert(path_str.clone(), v);
            }
            for (k, v) in local.settled_turns {
                if k.starts_with(&prefix) {
                    remember_settled_page(&mut global.settled_turns, k, v, 8);
                }
            }
            if let Some(v) = local.live_turns.shift_remove(&path_str) {
                global.live_turns.shift_remove(&path_str);
                global.live_turns.insert(path_str.clone(), v);
            }
            for (k, v) in local.page_cache {
                if k.starts_with(&prefix)
                    && initial_sigs.get(&k).map(String::as_str) != Some(v.signature.as_str())
                {
                    remember_cached_page(&mut global.page_cache, k, v, PAGE_CACHE_LIMIT);
                }
            }
        }
    });
    result
}

/// Reads a paginated transcript page using per-file locking and the global [`TranscriptState`].
///
/// Mirrors `transcriptPage` in `ovis/server/conversation.ts:2803-2818`.
pub fn transcript_page(
    source: StreamSource,
    path: &Path,
    page: &ConversationPage,
    codex_home: Option<&Path>,
    pi_agent_dir: Option<Option<&Path>>,
) -> Result<RecognizedConversation, ConvPaginationError> {
    run_per_path(path, |state| {
        state.transcript_page(source, path, page, codex_home, pi_agent_dir)
    })
}

/// Reads a paginated Agy transcript page using per-file locking and the global [`TranscriptState`].
///
/// Mirrors `agyTranscriptPage` in `ovis/server/conversation.ts:2820-2842`.
pub fn agy_transcript_page(
    path: &Path,
    projection: &AgyProjection,
    page: &ConversationPage,
    codex_home: Option<&Path>,
    authorized: Option<AuthorizedIdentity>,
) -> Result<RecognizedConversation, ConvPaginationError> {
    run_per_path(path, |state| {
        state.agy_transcript_page(path, projection, page, codex_home, authorized)
    })
}

#[cfg(test)]
mod c1584_c1594_tests {
    use super::*;
    use crate::state::{
        MAX_PAGE_CACHE_BYTES, cached_page_bytes, forget_pane_transcript_state,
    };
    use crate::window::TAIL_WINDOW_BYTES;
    use ovis_conv_normalize::{ConversationMetadata, ConversationTurn, TurnRole};
    use std::io::Write;
    use std::sync::{Arc, Barrier};
    use std::time::Instant;

    fn make_claude_line(i: usize, pad_len: usize) -> String {
        let pad = "x".repeat(pad_len);
        let u = serde_json::json!({
            "type": "user", "uuid": format!("u{i}"), "timestamp": "2026-12-25T00:00:00Z",
            "message": { "role": "user", "content": format!("prompt {i} {pad}") }
        });
        let a = serde_json::json!({
            "type": "assistant", "uuid": format!("a{i}"), "parentUuid": format!("u{i}"),
            "timestamp": "2026-12-25T00:00:01Z",
            "message": { "role": "assistant", "content": [{ "type": "text", "text": format!("reply {i}") }] }
        });
        format!("{u}\n{a}\n")
    }

    #[test]
    fn c1594_slow_cold_read_does_not_block_other_file_cache_hit() {
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("slow_a.jsonl");
        let path_b = dir.path().join("fast_b.jsonl");
        fs::write(&path_a, make_claude_line(1, 32)).unwrap();
        fs::write(&path_b, make_claude_line(2, 32)).unwrap();
        let page = ConversationPage::default();
        // Warm file B in GLOBAL_STATE.
        transcript_page(StreamSource::ClaudeTranscript, &path_b, &page, None, None).unwrap();

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (e2, r2, a2) = (Arc::clone(&entered), Arc::clone(&release), path_a.clone());
        let handle = std::thread::spawn(move || {
            let lock_a = lock_for_path(&a2);
            let _g = lock_a.lock().unwrap();
            e2.wait();
            // Simulate slow cold read of file A without holding GLOBAL_STATE.
            std::thread::sleep(std::time::Duration::from_millis(120));
            r2.wait();
        });
        entered.wait();
        let t0 = Instant::now();
        let _ = transcript_page(StreamSource::ClaudeTranscript, &path_b, &page, None, None).unwrap();
        let elapsed_b = t0.elapsed();
        release.wait();
        handle.join().unwrap();
        assert!(elapsed_b.as_millis() < 50, "file B blocked by file A: {elapsed_b:?}");
    }

    #[test]
    fn c1594_forget_pane_during_cold_read_does_not_block_session_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("cold_forget.jsonl");
        fs::write(&path_a, make_claude_line(1, 32)).unwrap();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (e2, r2, a2) = (Arc::clone(&entered), Arc::clone(&release), path_a.clone());
        let handle = std::thread::spawn(move || {
            let lock_a = lock_for_path(&a2);
            let _g = lock_a.lock().unwrap();
            e2.wait();
            std::thread::sleep(std::time::Duration::from_millis(120));
            r2.wait();
        });
        entered.wait();
        let t0 = Instant::now();
        forget_pane_transcript_state("pane-cold-test");
        let elapsed = t0.elapsed();
        release.wait();
        handle.join().unwrap();
        assert!(elapsed.as_millis() < 20, "forget_pane blocked: {elapsed:?}");
    }

    #[test]
    fn c1594_page_cache_real_byte_budget_under_32mb() {
        let mut cache = indexmap::IndexMap::new();
        let big = "a".repeat(9 * 1024 * 1024); // 9 MB per page
        for i in 0..5 {
            let page = CachedPage {
                source: StreamSource::ClaudeTranscript,
                signature: format!("sig-{i}"),
                header_hash: vec![0u8; 64],
                byte_size: 0,
                turns: vec![ConversationTurn {
                    role: TurnRole::User,
                    parts: vec![serde_json::json!({ "kind": "text", "text": big })],
                    ts: None,
                    end_ts: None,
                    text_rows: None,
                }],
                metadata: ConversationMetadata::default(),
                cursor: None,
                abandoned: None,
            };
            remember_cached_page(&mut cache, format!("k{i}\0claude"), page, PAGE_CACHE_LIMIT);
        }
        let total = cached_page_bytes(&cache);
        assert!(total <= MAX_PAGE_CACHE_BYTES, "cache exceeded 32MB: {total}");
        assert!(cache.len() <= 3, "expected LRU eviction, got len={}", cache.len());
    }

    #[test]
    fn c1584_tail_window_5mb_and_scroll_up_cache_extension() {
        assert_eq!(TAIL_WINDOW_BYTES, 5 * 1024 * 1024);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunked.jsonl");
        let mut f = fs::File::create(&path).unwrap();
        // Write ~7 MB across 14 turns (~500 KB each) so scrolling crosses the 5 MB boundary.
        for i in 0..14 {
            f.write_all(make_claude_line(i, 500 * 1024).as_bytes()).unwrap();
        }
        f.flush().unwrap();
        drop(f);
        let mut state = TranscriptState::new();
        let p1 = state
            .transcript_page(
                StreamSource::ClaudeTranscript,
                &path,
                &ConversationPage { prompts: Some(3.0), ..Default::default() },
                None,
                None,
            )
            .unwrap();
        assert_eq!(p1.turns.len(), 6);
        let c1 = p1.cursor.expect("expected cursor for earlier turns");
        let p2 = state
            .transcript_page(
                StreamSource::ClaudeTranscript,
                &path,
                &ConversationPage { before: Some(c1), prompts: Some(10.0), ..Default::default() },
                None,
                None,
            )
            .unwrap();
        assert!(p2.turns.len() >= 20, "expected >=20 turns (10 prompt pairs) after extending past 5MB, got {}", p2.turns.len());
    }
}
