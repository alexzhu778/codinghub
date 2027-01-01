//! Command dispatch and stateful core synchronization (`createAnswers` from `adapter.ts` Part 1).
//!
//! All 31 herdr RPC methods (`ping`, `session.snapshot`, `pane.*`, `tab.*`, `workspace.*`,
//! `layout.*`, `agent.*`, `server.agent_manifests`, `worktree.*`) are implemented synchronously
//! over injectable traits so they run 100% deterministically offline.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use base64::Engine as _;
use indexmap::IndexMap;
use js_blank::js_trim;
use ovis_herdr_core_proto::restore_screen::restore_screen_supported;
use ovis_herdr_env::env_traits::{CommandOutput, CommandRequest, CommandRunner};
use ovis_herdr_env::error::CommandError;
use ovis_herdr_env::worktrees::{
    checkout_holding, default_checkout_path, facts_of, git, labeled_worktree, repository_of,
    worktree_folder, worktree_label_with_id, Checkout, HerdrWorkspaceWorktree, Repository,
    WorkspaceWorktreeInfo, WORKTREE_LABEL,
};
use ovis_herdr_layout::agent::core_host;
use ovis_herdr_layout::layout_doc::{foreign_layout, SplitDirection, OVIS_LAYOUT_DOC};
use ovis_herdr_layout::layout_ops::{
    layout_calls, logout_warning_of, move_beside_edit, owns_layout, ratio_edit, resize_edit,
    swap_edit, zoom_edit, CloseTarget, Edited, LayoutStore, NewShell, RenameTarget, ZoomMode,
    RESIZE_STEP,
};
use ovis_herdr_layout::snapshot::{
    agent_info_of, agy_plan_review, build_snapshot, hc_key_name, key_bytes, process_info_of,
    runs_command_string, status_time_supported, SnapshotOptions, HERDR_PROTOCOL, LAYOUT_DOC,
    OTHER_WORKSPACE_ID, SPACE_LABEL, TAB_LABEL, WORKSPACE_NAME_LABEL,
};
use ovis_herdr_layout::types::{
    AcpHold, CoreHost, HcAcp, HcTerminal, HerdrPane, PaneProcessInfo, SessionSnapshot,
};
use ovis_workspace_readers::shell_agent::descendant_processes;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::constants::{
    catalog_agent_name, AGENT_INPUT_DRAFT_MESSAGE, AGENT_START_MS, BROWSER_CDP_ENV_TOKEN_FILE,
    BROWSER_CDP_ENV_URL, CHECKOUT_FACTS_MS, CONSOLE_HOSTS, DRAFT_HOLD_MS, PAINT_CLEAR, PAINT_MS,
    REMOTE_CHECKOUT_FACTS_MS, REMOTE_PANE_READ_SNAPSHOT_MS, SUPPORTED_ENGINES,
};
use crate::error::{herdr_code, AdapterCoreError, AdapterError};
use crate::protocol::{
    acp_child_of, alternate_screen_at, cwd_of, env_of, move_label, painted_screen, pane_direction,
    pane_id_of, shell_name, start_line, start_shell_of, windows_program, Reply, Request,
};
use crate::sync::{OpenCodeSessionTracker, PanePlaces};
use crate::traits::{AdapterDeps, AdapterHcClient, AdapterOptions, LayoutHcBridge};

#[derive(Debug, Clone, PartialEq, Eq)]
struct GitAnswer {
    facts: WorkspaceWorktreeInfo,
    git_id: Option<String>,
}

#[derive(Debug, Clone)]
struct GitCacheEntry {
    until: u64,
    answer: Option<GitAnswer>,
    used: u64,
}

#[derive(Debug, Clone)]
struct PinnedCheckout {
    folder: String,
    git_id: Option<String>,
    at: u64,
}

struct ReadResult {
    shown: SessionSnapshot,
    own: bool,
    git_ids: HashMap<String, Option<String>>,
    started: HashMap<String, String>,
    homes: HashMap<String, String>,
}

/// Command runner that executes `git` on a remote machine via `hc.machine_exec`.
struct RemoteGitRunner<'a, H: AdapterHcClient + ?Sized> {
    hc: &'a H,
}

impl<H: AdapterHcClient + ?Sized> CommandRunner for RemoteGitRunner<'_, H> {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, CommandError> {
        let mut argv: Vec<String> = vec![
            "/usr/bin/env".to_owned(),
            "-u".to_owned(),
            "GIT_DIR".to_owned(),
            "-u".to_owned(),
            "GIT_WORK_TREE".to_owned(),
            "-u".to_owned(),
            "GIT_INDEX_FILE".to_owned(),
            "-u".to_owned(),
            "GIT_COMMON_DIR".to_owned(),
            "/usr/bin/git".to_owned(),
        ];
        argv.extend(req.args.iter().cloned());
        let mut env = IndexMap::new();
        env.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
        env.insert("LC_ALL".to_owned(), "C".to_owned());
        let ran =
            self.hc
                .machine_exec(&argv, &env, 8)
                .map_err(|err| CommandError::SpawnFailed {
                    program: "git".to_owned(),
                    message: err.message,
                })?;
        let stdout = base64::engine::general_purpose::STANDARD
            .decode(&ran.stdout)
            .unwrap_or_default();
        let stderr = base64::engine::general_purpose::STANDARD
            .decode(&ran.stderr)
            .unwrap_or_default();
        Ok(CommandOutput {
            code: if ran.timed_out || ran.truncated {
                None
            } else {
                Some(ran.code)
            },
            stdout,
            stderr,
            timed_out: ran.timed_out,
            truncated: ran.truncated,
        })
    }
}

/// Stateful command dispatcher porting `createAnswers` from `server/herdr-core/adapter.ts`.
pub struct AdapterCore {
    options: AdapterOptions,
    places: PanePlaces,
    tracker: OpenCodeSessionTracker,
    checkout_facts: HashMap<String, GitCacheEntry>,
    pinned: HashMap<String, PinnedCheckout>,
    layout_change_count: u64,
}

impl AdapterCore {
    /// Creates a new [`AdapterCore`] with the given [`AdapterOptions`].
    #[must_use]
    pub fn new(options: AdapterOptions) -> Self {
        let recent_ms = if options.other_machine {
            Some(REMOTE_PANE_READ_SNAPSHOT_MS)
        } else {
            None
        };
        Self {
            options,
            places: PanePlaces::new(recent_ms),
            tracker: OpenCodeSessionTracker::new(),
            checkout_facts: HashMap::new(),
            pinned: HashMap::new(),
            layout_change_count: 0,
        }
    }

    /// Returns the adapter's options.
    #[must_use]
    pub const fn options(&self) -> &AdapterOptions {
        &self.options
    }

    /// Returns a reference to [`PanePlaces`] (used by Crate 2 event subscriptions).
    #[must_use]
    pub const fn places(&self) -> &PanePlaces {
        &self.places
    }

    /// Returns a mutable reference to [`PanePlaces`] (used by Crate 2 event subscriptions).
    pub fn places_mut(&mut self) -> &mut PanePlaces {
        &mut self.places
    }

    /// Returns a reference to [`OpenCodeSessionTracker`] (shared with Crate 2).
    #[must_use]
    pub const fn tracker(&self) -> &OpenCodeSessionTracker {
        &self.tracker
    }

    /// Returns a mutable reference to [`OpenCodeSessionTracker`] (shared with Crate 2).
    pub fn tracker_mut(&mut self) -> &mut OpenCodeSessionTracker {
        &mut self.tracker
    }

    /// Number of times a late or changed git checkout answer signalled a layout refresh.
    #[must_use]
    pub const fn layout_change_count(&self) -> u64 {
        self.layout_change_count
    }

    /// Dispatches a single herdr [`Request`] and returns a [`Reply`].
    pub fn answer<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        request: &Request,
    ) -> Reply {
        if self.options.other_machine && request.method.starts_with("worktree.") {
            return Reply::err(
                "unsupported",
                "worktrees open only on the PC that runs Ovis",
            );
        }
        let outcome = match request.method.as_str() {
            "ping" => self.handle_ping(hc),
            "session.snapshot" => self.handle_session_snapshot(hc, deps),
            "pane.get" => self.handle_pane_get(hc, deps, &request.params),
            "agent.get" => self.handle_agent_get(hc, deps, &request.params),
            "pane.process_info" => self.handle_pane_process_info(hc, deps, &request.params),
            "pane.read" => self.handle_pane_read(hc, deps, &request.params),
            "server.agent_manifests" => Ok(self.handle_agent_manifests()),
            "agent.start" => self.handle_agent_start(hc, deps, &request.params),
            "pane.send_text" => self.handle_pane_send_text(hc, &request.params),
            "pane.send_keys" => self.handle_pane_send_keys(hc, &request.params),
            "agent.prompt" => self.handle_agent_prompt(hc, deps, &request.params),
            "workspace.create" => self.handle_workspace_create(hc, deps, &request.params),
            "tab.create" => self.handle_tab_create(hc, deps, &request.params),
            "pane.close" => self.handle_pane_close(hc, deps, &request.params),
            "tab.close" => self.handle_tab_close(hc, deps, &request.params),
            "workspace.close" => self.handle_workspace_close(hc, deps, &request.params),
            "workspace.rename" => self.handle_workspace_rename(hc, deps, &request.params),
            "tab.rename" => self.handle_tab_rename(hc, deps, &request.params),
            "pane.rename" => self.handle_pane_rename(hc, deps, &request.params),
            "pane.split" => self.handle_pane_split(hc, deps, &request.params),
            "layout.set_split_ratio" => self.handle_set_split_ratio(hc, deps, &request.params),
            "pane.resize" => self.handle_pane_resize(hc, deps, &request.params),
            "pane.swap" => self.handle_pane_swap(hc, deps, &request.params),
            "pane.zoom" => self.handle_pane_zoom(hc, deps, &request.params),
            "tab.move" => self.handle_tab_move(hc, deps, &request.params),
            "workspace.move" => self.handle_workspace_move(hc, deps, &request.params),
            "pane.move" => self.handle_pane_move(hc, deps, &request.params),
            "worktree.list" => self.handle_worktree_list(hc, deps, &request.params),
            "worktree.create" | "worktree.create_checked" => {
                self.handle_worktree_create(hc, deps, &request.params)
            }
            "worktree.open" => self.handle_worktree_open(hc, deps, &request.params),
            "worktree.remove" | "worktree.remove_checked" => {
                self.handle_worktree_remove(hc, deps, &request.params)
            }
            other => {
                return Reply::err(
                    "unsupported",
                    format!("{other} is not available on herdr-core"),
                );
            }
        };
        match outcome {
            Ok(value) => Reply::ok(value),
            Err(err) => {
                let (code, message) = err.to_wire("pane_not_found");
                Reply::err(code, message)
            }
        }
    }

    fn programs_unseen(&self) -> bool {
        self.options.platform == "win32" && self.options.other_machine
    }

    fn host(&self) -> CoreHost {
        core_host(self.options.other_machine, &self.options.platform)
    }

    fn start_folder(&self, deps: &AdapterDeps<'_>, folder: Option<&str>) -> Option<String> {
        if self.options.other_machine {
            return folder.map(ToOwned::to_owned);
        }
        match folder {
            Some(f) if !f.is_empty() && deps.fs.exists(f) => Some(f.to_owned()),
            _ => Some(deps.fs.home_dir()),
        }
    }

    fn live_terminal<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        address: &str,
        missing: &str,
    ) -> Result<HcTerminal, AdapterCoreError> {
        let found = hc
            .terminal_get(address)
            .map_err(|err| AdapterError::new(herdr_code(&err, missing), err.message))?;
        if found.state != "live" {
            return Err(
                AdapterError::new(missing, format!("terminal {address} has finished")).into(),
            );
        }
        Ok(found)
    }

    fn make_layout_store<'a, H: AdapterHcClient + ?Sized>(
        &self,
        bridge: &'a LayoutHcBridge<'a, H>,
        deps: &'a AdapterDeps<'a>,
    ) -> LayoutStore<'a, LayoutHcBridge<'a, H>> {
        let mut store =
            LayoutStore::new(bridge, self.host()).with_id_generator(move || deps.id_gen.next_id());
        if let Some(ref env) = self.options.terminal_env {
            store = store.with_terminal_env(env.clone());
        }
        store
    }

    fn ask_git<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        folder: &str,
    ) -> Option<GitAnswer> {
        let now = deps.clock.now_ms();
        let ttl = if self.options.other_machine {
            REMOTE_CHECKOUT_FACTS_MS
        } else {
            CHECKOUT_FACTS_MS
        };
        if let Some(entry) = self.checkout_facts.get_mut(folder) {
            entry.used = now;
            if entry.until > now {
                return entry.answer.clone();
            }
        }
        let repo_result = if self.options.other_machine {
            let remote = RemoteGitRunner { hc };
            repository_of(folder, &remote, &self.options.base_git_env, &|p| {
                p.to_owned()
            })
        } else {
            repository_of(folder, deps.git_runner, &self.options.base_git_env, &|p| {
                deps.fs.real_path(p)
            })
        };
        let answer = repo_result.ok().map(|repo| {
            let facts = facts_of(&repo, &repo.checkout);
            let git_id = if self.options.other_machine {
                None
            } else {
                deps.fs.git_dir_identity(&repo.git_dir)
            };
            GitAnswer { facts, git_id }
        });

        let prev = self.checkout_facts.get(folder);
        let changed = prev.is_some_and(|p| p.until != 0 && p.answer != answer);
        self.checkout_facts.insert(
            folder.to_owned(),
            GitCacheEntry {
                until: deps.clock.now_ms().saturating_add(ttl),
                answer: answer.clone(),
                used: now,
            },
        );
        if changed {
            self.layout_change_count = self.layout_change_count.saturating_add(1);
        }
        answer
    }

    fn read_once<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
    ) -> Result<ReadResult, AdapterCoreError> {
        let began = deps.clock.now_ms();
        let stamp = self.places.begin();
        let hello = hc.hello()?;
        let listed = hc.terminal_list(false)?;
        let app = hc.doc_get(LAYOUT_DOC)?;
        let ovis = hc.doc_get(OVIS_LAYOUT_DOC)?;

        let host = self.host();
        let warning = if host == CoreHost::Elsewhere || !semver_at_least(&hello.version, 0, 1, 21) {
            None
        } else if !hello.methods.iter().any(|m| m == "server.status") {
            hello.logout_warning.clone()
        } else {
            match hc.server_status() {
                Ok(status) => logout_warning_of(&status),
                Err(_) => hello.logout_warning.clone(),
            }
        };

        let live_set: HashSet<String> = listed.iter().map(|t| t.address.clone()).collect();
        self.tracker.forget_turns(&live_set);

        let timed = status_time_supported(&hello.version);
        let mut enriched: Vec<HcTerminal> = Vec::with_capacity(listed.len());
        let mut first_turn_map: HashMap<String, u64> = HashMap::with_capacity(listed.len());
        let mut session_map = HashMap::with_capacity(listed.len());

        for term in &listed {
            let mut t = term.clone();
            if !timed {
                t.status_ms = None;
            }
            if let Some(child) = acp_child_of(&t, deps.acp) {
                let keep_name = t
                    .name
                    .as_deref()
                    .filter(|n| !n.is_empty() && *n != t.address.as_str());
                let name = match keep_name {
                    Some(n) => n.to_owned(),
                    None => catalog_agent_name(&child.harness)
                        .unwrap_or(&child.harness)
                        .to_owned(),
                };
                t.name = Some(name);
                t.acp = Some(HcAcp {
                    agent: if child.agent_gone {
                        None
                    } else {
                        Some(child.harness.clone())
                    },
                    status: child.status.clone(),
                    plan: child.plan.clone(),
                    hold: child.hold_generation.map(|generation| AcpHold {
                        child_id: child.id.clone(),
                        generation,
                    }),
                });
            }
            let ft = self.tracker.first_turn(&t.address, t.turn);
            first_turn_map.insert(t.address.clone(), ft);
            let sess = self.tracker.session_of(hc, &t, deps.opencode);
            session_map.insert(t.address.clone(), sess);
            enriched.push(t);
        }

        let ft_fn = |term: &HcTerminal| -> u64 {
            first_turn_map
                .get(&term.address)
                .copied()
                .unwrap_or_else(|| term.turn.unwrap_or(0))
        };
        let sess_fn = |term: &HcTerminal| session_map.get(&term.address).cloned().flatten();

        let mut shown = build_snapshot(
            &enriched,
            app.value.as_ref(),
            &hello.version,
            SnapshotOptions {
                first_turn: Some(&ft_fn),
                ovis_doc: ovis.value.as_ref(),
                session_of: Some(&sess_fn),
                host: Some(host),
            },
        );
        shown.logout_warning = warning;
        let own = owns_layout(app.value.as_ref());

        let started: HashMap<String, String> = listed
            .iter()
            .map(|t| (t.address.clone(), t.cwd.clone()))
            .collect();
        let mut homes: HashMap<String, String> = HashMap::new();
        let mut asked: Vec<(usize, String, String)> = Vec::new();

        for (idx, workspace) in shown.workspaces.iter().enumerate() {
            if workspace.worktree.is_some() || workspace.workspace_id == OTHER_WORKSPACE_ID {
                continue;
            }
            let folders: Vec<&str> = shown
                .panes
                .iter()
                .filter(|p| p.workspace_id == workspace.workspace_id)
                .filter_map(|p| started.get(&p.pane_id).map(String::as_str))
                .collect();
            let kept = self
                .pinned
                .get(&workspace.workspace_id)
                .map(|p| p.folder.as_str());
            let folder = match kept {
                Some(k) if folders.contains(&k) => Some(k),
                _ => folders.first().copied(),
            };
            if let Some(f) = folder.filter(|f| !f.is_empty()) {
                homes.insert(workspace.workspace_id.clone(), f.to_owned());
                asked.push((idx, workspace.workspace_id.clone(), f.to_owned()));
            }
        }

        let active_folders: HashSet<&str> = asked.iter().map(|(_, _, f)| f.as_str()).collect();
        self.checkout_facts.retain(|folder, entry| {
            active_folders.contains(folder.as_str()) || entry.used >= began
        });
        let ws_ids: HashSet<&str> = shown
            .workspaces
            .iter()
            .map(|w| w.workspace_id.as_str())
            .collect();
        self.pinned
            .retain(|id, pin| ws_ids.contains(id.as_str()) || pin.at >= began);

        let mut git_ids: HashMap<String, Option<String>> = HashMap::new();
        for (idx, ws_id, folder) in asked {
            let Some(answer) = self.ask_git(hc, deps, &folder) else {
                continue;
            };
            let now = deps.clock.now_ms();
            let need_new_pin = match self.pinned.get(&ws_id) {
                None => true,
                Some(pin) => pin.folder != folder && pin.at < began,
            };
            if need_new_pin {
                self.pinned.insert(
                    ws_id.clone(),
                    PinnedCheckout {
                        folder: folder.clone(),
                        git_id: None,
                        at: now,
                    },
                );
            }
            let fresh_cache = self
                .checkout_facts
                .get(&folder)
                .is_some_and(|entry| entry.until > now);
            let git_id = if let Some(pin) = self.pinned.get_mut(&ws_id) {
                if pin.folder == folder && pin.git_id.is_none() && fresh_cache {
                    pin.git_id = answer.git_id.clone();
                }
                if pin.folder == folder {
                    pin.git_id.clone().or(answer.git_id)
                } else {
                    answer.git_id
                }
            } else {
                answer.git_id
            };
            git_ids.insert(ws_id, git_id.clone());
            if let Some(ws) = shown.workspaces.get_mut(idx) {
                ws.worktree = Some(HerdrWorkspaceWorktree {
                    repo_key: answer.facts.repo_key,
                    repo_name: answer.facts.repo_name,
                    repo_root: answer.facts.repo_root,
                    checkout_path: answer.facts.checkout_path,
                    is_linked_worktree: answer.facts.is_linked_worktree,
                    git_id: git_id.filter(|s| !s.is_empty()),
                });
            }
        }

        self.places.keep(stamp, deps.clock.now_ms(), &shown.panes);
        Ok(ReadResult {
            shown,
            own,
            git_ids,
            started,
            homes,
        })
    }

    fn own_read<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
    ) -> Result<ReadResult, AdapterCoreError> {
        let found = self.read_once(hc, deps)?;
        if !found.own {
            return Err(AdapterError::new(
                "unsupported",
                "the Herdr app arranges this core's workspaces, tabs and panes",
            )
            .into());
        }
        Ok(found)
    }

    fn pane_of<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        pane_id: &str,
        missing: &str,
    ) -> Result<HerdrPane, AdapterCoreError> {
        let shown = self.read_once(hc, deps)?.shown;
        shown
            .panes
            .into_iter()
            .find(|p| p.pane_id == pane_id)
            .ok_or_else(|| AdapterError::new(missing, format!("pane {pane_id} not found")).into())
    }

    fn read_pane_place<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        pane_id: &str,
    ) -> Result<HerdrPane, AdapterCoreError> {
        if let Some(cached) = self.places.pane(pane_id, deps.clock.now_ms()) {
            return Ok(cached.clone());
        }
        self.pane_of(hc, deps, pane_id, "pane_not_found")
    }

    fn type_bytes<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        pane_id: &str,
        bytes: &str,
        automatic: bool,
    ) -> Result<(), AdapterCoreError> {
        let record = self.live_terminal(hc, pane_id, "pane_not_found")?;
        hc.terminal_attach_write(pane_id, record.cols, record.rows, bytes, automatic)?;
        Ok(())
    }

    fn colored_screen<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        pane_id: &str,
    ) -> Result<String, AdapterCoreError> {
        let record = self.live_terminal(hc, pane_id, "pane_not_found")?;
        let watched =
            hc.terminal_attach_paint(pane_id, record.cols, record.rows, record.rows, PAINT_MS)?;
        let screen = watched
            .paint
            .as_deref()
            .and_then(|p| painted_screen(p, watched.rows as usize));
        match screen {
            Some(s) => Ok(s),
            None => Ok(hc.terminal_read(pane_id, 0)?.text),
        }
    }

    fn on_alternate_screen<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        pane_id: &str,
    ) -> Result<bool, AdapterCoreError> {
        let record = self.live_terminal(hc, pane_id, "pane_not_found")?;
        let paint = match hc.terminal_attach_paint(pane_id, record.cols, record.rows, 0, PAINT_MS) {
            Ok(w) => w.paint,
            Err(_) => None,
        };
        Ok(match paint {
            None => true,
            Some(ref p) => !p.contains(PAINT_CLEAR) || alternate_screen_at(p).is_some(),
        })
    }

    fn running(
        &self,
        deps: &AdapterDeps<'_>,
        record: &HcTerminal,
        timeout_ms: u64,
    ) -> Option<Vec<Vec<String>>> {
        if self.options.platform != "win32" {
            return match record.foreground.as_ref() {
                Some(front) if Some(front.pid) != record.pid => {
                    let mut words: Vec<&str> = vec![front.name.as_str()];
                    if let Some(ref argv) = front.argv {
                        for arg in argv.iter().take(2) {
                            words.push(arg.as_str());
                        }
                    }
                    let parts: Vec<String> = words
                        .into_iter()
                        .flat_map(|w| w.split('/'))
                        .map(ToOwned::to_owned)
                        .collect();
                    Some(vec![parts])
                }
                _ => Some(Vec::new()),
            };
        }
        let pid = record.pid?;
        if pid < 0 {
            return None;
        }
        let rows = deps.processes.windows_process_table(timeout_ms);
        if rows.is_empty() {
            return None;
        }
        let descendants = descendant_processes(&rows, pid as u64);
        let filtered: Vec<Vec<String>> = descendants
            .into_iter()
            .filter(|entry| {
                let first = entry.argv.first().map_or("", String::as_str);
                !CONSOLE_HOSTS.contains(&windows_program(first).as_str())
            })
            .map(|entry| {
                entry
                    .argv
                    .iter()
                    .take(2)
                    .flat_map(|w| {
                        w.to_lowercase()
                            .split(['\\', '/'])
                            .map(ToOwned::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .collect()
            })
            .collect();
        Some(filtered)
    }

    fn outcome<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        pane_id: &str,
        changed: bool,
        reason: Option<String>,
    ) -> Result<Value, AdapterCoreError> {
        let shown = self.read_once(hc, deps)?.shown;
        let tab_id = shown
            .panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .map(|p| p.tab_id.as_str());
        let layout = tab_id
            .and_then(|tid| shown.layouts.iter().find(|l| l.tab_id == tid))
            .ok_or_else(|| {
                AdapterError::new("pane_not_found", format!("pane {pane_id} not found"))
            })?;
        Ok(json!({
            "changed": changed,
            "reason": if changed { None } else { reason },
            "focused_pane_id": layout.focused_pane_id,
            "layout": layout,
        }))
    }

    fn handle_ping<H: AdapterHcClient + ?Sized>(&self, hc: &H) -> Result<Value, AdapterCoreError> {
        let hello = hc.hello()?;
        let doc = hc.doc_get(LAYOUT_DOC)?;
        let ovis = hc.doc_get(OVIS_LAYOUT_DOC)?;
        let own = owns_layout(doc.value.as_ref());
        let arrange =
            own && layout_calls(&hello.to_layout_hello()) && !foreign_layout(ovis.value.as_ref());
        let restore_screen = !self.options.other_machine
            && (self.options.platform == "linux" || self.options.platform == "darwin")
            && restore_screen_supported(&hello.version);
        let mut caps = Map::new();
        caps.insert("direct_terminal_attach".to_owned(), Value::Bool(true));
        caps.insert("runtime".to_owned(), Value::String("herdr-core".to_owned()));
        caps.insert(
            "layout".to_owned(),
            json!({
                "rename": own,
                "split": arrange,
                "move": own,
                "arrange": arrange,
                "worktrees": own && !self.options.other_machine,
            }),
        );
        if restore_screen {
            caps.insert("restore_screen".to_owned(), Value::Bool(true));
        }
        Ok(json!({
            "version": hello.version,
            "protocol": HERDR_PROTOCOL,
            "capabilities": Value::Object(caps),
        }))
    }

    fn handle_session_snapshot<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
    ) -> Result<Value, AdapterCoreError> {
        let shown = self.read_once(hc, deps)?.shown;
        Ok(json!({ "snapshot": shown }))
    }

    fn handle_pane_get<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "pane_id", "pane_not_found")?;
        let pane = self.pane_of(hc, deps, &pane_id, "pane_not_found")?;
        Ok(json!({ "pane": pane }))
    }

    fn handle_agent_get<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "target", "agent_not_found")?;
        let pane = self.pane_of(hc, deps, &pane_id, "agent_not_found")?;
        if pane.agent.is_none() {
            return Err(AdapterError::new(
                "agent_not_found",
                format!("no agent in pane {}", pane.pane_id),
            )
            .into());
        }
        Ok(json!({
            "type": "agent_info",
            "agent": agent_info_of(&pane),
        }))
    }

    fn handle_pane_process_info<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "pane_id", "pane_not_found")?;
        if self.options.other_machine {
            let empty = PaneProcessInfo {
                pane_id,
                shell_pid: None,
                foreground_process_group_id: None,
                foreground_processes: Vec::new(),
            };
            return Ok(json!({
                "type": "pane_process_info",
                "process_info": empty,
            }));
        }
        let found = self.live_terminal(hc, &pane_id, "pane_not_found")?;
        let job = if runs_command_string(found.foreground.as_ref()) {
            found
                .foreground
                .as_ref()
                .and_then(|fg| deps.processes.job_processes_below(fg.pid))
        } else {
            None
        };
        let info = process_info_of(&found, job.as_deref());
        Ok(json!({
            "type": "pane_process_info",
            "process_info": info,
        }))
    }

    fn handle_pane_read<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "pane_id", "pane_not_found")?;
        let pane = self.read_pane_place(hc, deps, &pane_id)?;
        let source = params
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("visible");
        let format = params
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("text");
        let recent = source == "recent" || source == "recent_unwrapped";
        let wanted = params
            .get("lines")
            .and_then(Value::as_f64)
            .filter(|&n| n.is_finite() && n > 0.0)
            .map(|n| n.floor() as u64);
        let strip_ansi = params.get("strip_ansi").and_then(Value::as_bool) == Some(true);

        if format == "ansi" && source == "visible" && !strip_ansi {
            let text = self.colored_screen(hc, &pane_id)?;
            return Ok(json!({
                "read": {
                    "pane_id": pane_id,
                    "workspace_id": pane.workspace_id,
                    "tab_id": pane.tab_id,
                    "source": source,
                    "format": format,
                    "text": text,
                    "revision": pane.revision,
                    "truncated": false,
                }
            }));
        }

        let history = recent && !self.on_alternate_screen(hc, &pane_id)?;
        let lines_arg = if history { wanted.unwrap_or(1000) } else { 0 };
        let read = hc.terminal_read(&pane_id, lines_arg)?;
        let mut text = read.text;
        if recent {
            if let Some(w) = wanted {
                let rows: Vec<&str> = text.split('\n').collect();
                let w_usize = usize::try_from(w).unwrap_or(usize::MAX);
                if rows.len() > w_usize {
                    text = rows[rows.len() - w_usize..].join("\n");
                }
            }
        }
        Ok(json!({
            "read": {
                "pane_id": pane_id,
                "workspace_id": pane.workspace_id,
                "tab_id": pane.tab_id,
                "source": source,
                "format": format,
                "text": text,
                "revision": pane.revision,
                "truncated": !read.complete || (recent && !history),
            }
        }))
    }

    fn handle_agent_manifests(&self) -> Value {
        if self.programs_unseen() {
            return json!({ "manifests": [] });
        }
        let manifests: Vec<Value> = SUPPORTED_ENGINES
            .iter()
            .map(|agent| {
                json!({
                    "agent": agent,
                    "source": "herdr-core",
                    "source_kind": "herdr-core",
                    "local_override_shadowing_remote": false,
                })
            })
            .collect();
        json!({ "manifests": manifests })
    }

    fn handle_agent_start<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "pane_id", "pane_not_found")?;
        let kind = params
            .get("kind")
            .and_then(Value::as_str)
            .filter(|k| kind_re().is_some_and(|re| re.is_match(k)))
            .ok_or_else(|| AdapterError::new("invalid_params", "kind is required"))?;
        let args: Vec<String> = params
            .get("args")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if args.iter().any(|arg| has_control_char(arg)) {
            return Err(AdapterError::new(
                "invalid_params",
                "an argument holds a control character",
            )
            .into());
        }
        // All 9 supported engines use their own id as command name.
        let command = kind;
        let program = match params.get("program") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if is_abs_path(s) && !has_control_char(s) => Some(s.as_str()),
            _ => {
                return Err(AdapterError::new(
                    "invalid_params",
                    "program must be an absolute path",
                )
                .into());
            }
        };
        let agent_program = match params.get("agent_program") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if is_abs_path(s) && !has_control_char(s) => Some(s.as_str()),
            _ => {
                return Err(AdapterError::new(
                    "invalid_params",
                    "agent_program must be an absolute path",
                )
                .into());
            }
        };
        let run = program.or(agent_program).unwrap_or(command);

        // Phase 1: validate pane shell & type command line.
        {
            let ready = self.live_terminal(hc, &pane_id, "pane_not_found")?;
            if self.programs_unseen() {
                return Err(AdapterError::new(
                    "agent_pane_unsupported",
                    format!(
                        "pane {pane_id} is on another machine, whose programs this PC cannot see"
                    ),
                )
                .into());
            }
            let own = ready.argv.as_deref().unwrap_or(&[]);
            let Some(shell) = start_shell_of(own, &self.options.platform) else {
                return Err(AdapterError::new(
                    "agent_pane_unsupported",
                    format!("pane {pane_id} runs no shell of its own to start an agent in"),
                )
                .into());
            };
            let front = ready.foreground.as_ref();
            let front_argv: Vec<String> = match front {
                Some(fg) => fg.argv.clone().unwrap_or_else(|| vec![fg.name.clone()]),
                None => Vec::new(),
            };
            let is_fish = [
                own.first().map(String::as_str).unwrap_or(""),
                front_argv.first().map(String::as_str).unwrap_or(""),
            ]
            .iter()
            .any(|p| fish_re().is_some_and(|re| re.is_match(p)));
            if is_fish && args.iter().any(|a| a.contains('\\')) {
                return Err(AdapterError::new(
                    "invalid_params",
                    "fish would read a backslash in an argument differently",
                )
                .into());
            }

            let agent_args: &[String] = if program.is_none() { &args } else { &[] };

            let socket = params.get("ovis_agent_socket");
            let token_file = params.get("ovis_agent_token_file");
            let door = socket.is_some() || token_file.is_some();
            let mut env_pairs: Vec<String> = Vec::new();
            if door {
                let valid = self.options.platform != "win32"
                    && matches!(
                        (socket.and_then(Value::as_str), token_file.and_then(Value::as_str)),
                        (Some(s), Some(t))
                            if is_abs_path(s)
                                && is_abs_path(t)
                                && !has_control_or_backslash(s)
                                && !has_control_or_backslash(t)
                    );
                if !valid {
                    return Err(
                        AdapterError::new("invalid_params", "invalid agent tool paths").into(),
                    );
                }
                if let (Some(s), Some(t)) = (
                    socket.and_then(Value::as_str),
                    token_file.and_then(Value::as_str),
                ) {
                    env_pairs.push(format!("OVIS_AGENT_SOCKET={s}"));
                    env_pairs.push(format!("OVIS_AGENT_TOKEN_FILE={t}"));
                }
            }

            let browser_url = params.get("ovis_browser_url");
            let browser_token_file = params.get("ovis_browser_token_file");
            let browser = browser_url.is_some() || browser_token_file.is_some();
            if browser {
                let valid = self.options.platform != "win32"
                    && matches!(
                        (
                            browser_url.and_then(Value::as_str),
                            browser_token_file.and_then(Value::as_str),
                        ),
                        (Some(u), Some(tf))
                            if loopback_http_re().is_some_and(|re| re.is_match(u))
                                && is_abs_path(tf)
                                && !has_control_or_backslash(tf)
                    );
                if !valid {
                    return Err(AdapterError::new(
                        "invalid_params",
                        "invalid built-in browser endpoint",
                    )
                    .into());
                }
                if let (Some(u), Some(tf)) = (
                    browser_url.and_then(Value::as_str),
                    browser_token_file.and_then(Value::as_str),
                ) {
                    env_pairs.push(format!("{BROWSER_CDP_ENV_URL}={u}"));
                    env_pairs.push(format!("{BROWSER_CDP_ENV_TOKEN_FILE}={tf}"));
                }
            }

            let line = if !env_pairs.is_empty() {
                let mut full_args: Vec<&str> = env_pairs.iter().map(String::as_str).collect();
                full_args.push(run);
                full_args.extend(agent_args.iter().map(String::as_str));
                start_line(shell, "/usr/bin/env", &full_args)?
            } else {
                let refs: Vec<&str> = agent_args.iter().map(String::as_str).collect();
                start_line(shell, run, &refs)?
            };

            let idle_front = ready.pid.is_some()
                && front.map(|f| f.pid) == ready.pid
                && start_shell_of(&front_argv, &self.options.platform).is_some();
            if !idle_front {
                return Err(AdapterError::new(
                    "agent_pane_busy",
                    format!("pane {pane_id} has no idle shell in front"),
                )
                .into());
            }
            if self.options.platform == "win32" {
                match self.running(deps, &ready, AGENT_START_MS) {
                    None => {
                        return Err(AdapterError::new(
                            "agent_pane_busy",
                            format!("what runs in pane {pane_id} could not be read"),
                        )
                        .into());
                    }
                    Some(progs) if !progs.is_empty() => {
                        return Err(AdapterError::new(
                            "agent_pane_busy",
                            format!("pane {pane_id} has no idle shell in front"),
                        )
                        .into());
                    }
                    Some(_) => {}
                }
            }
            self.type_bytes(hc, &pane_id, &line, false)?;
        }

        // Phase 2: poll until the agent appears in front of the shell.
        let deadline = deps.clock.now_ms().saturating_add(AGENT_START_MS);
        let run_name = posix_or_win_basename(run);
        let dash_prefix = format!("{command}-");
        let dot_prefix = format!("{command}.");
        let mut left = false;

        loop {
            let record = self.live_terminal(hc, &pane_id, "pane_not_found")?;
            let remaining = deadline.saturating_sub(deps.clock.now_ms()).max(500);
            let programs = self.running(deps, &record, remaining);
            if let Some(ref progs) = programs {
                if !progs.is_empty() {
                    let started = progs.iter().flatten().any(|part| {
                        part == command
                            || part.starts_with(&dash_prefix)
                            || part.starts_with(&dot_prefix)
                    });
                    if started {
                        return Ok(json!({
                            "type": "agent_started",
                            "pane_id": pane_id,
                        }));
                    }
                    if !left {
                        if self.options.platform == "win32" {
                            left = true;
                        } else if let Some(ref front) = record.foreground {
                            let mut words: Vec<&str> = vec![front.name.as_str()];
                            if let Some(ref argv) = front.argv {
                                words.extend(argv.iter().map(String::as_str));
                            }
                            left = words.iter().any(|&word| {
                                word == run
                                    || split_word_parts(word).any(|part| {
                                        part == run_name
                                            || part.to_lowercase() == command
                                            || part.to_lowercase().starts_with(&dot_prefix)
                                    })
                            });
                        }
                    }
                } else if left {
                    return Err(AdapterError::new(
                        "agent_start_failed",
                        format!("{kind} did not start in pane {pane_id}"),
                    )
                    .into());
                }
            }
            if deps.clock.now_ms() > deadline {
                return Err(AdapterError::new(
                    "agent_start_failed",
                    format!("{kind} did not come up in pane {pane_id}"),
                )
                .into());
            }
            deps.clock.sleep_ms(100);
        }
    }

    fn handle_pane_send_text<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| AdapterError::new("invalid_params", "text is required"))?;
        let pane_id = pane_id_of(params, "pane_id", "pane_not_found")?;
        let automatic = params.get("automatic").and_then(Value::as_bool) == Some(true);
        self.type_bytes(hc, &pane_id, text, automatic)?;
        Ok(json!({ "type": "ok" }))
    }

    fn handle_pane_send_keys<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "pane_id", "pane_not_found")?;
        let automatic = params.get("automatic").and_then(Value::as_bool) == Some(true);
        let keys: Vec<&str> = params
            .get("keys")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let mut typed = String::new();
        let mut named: Vec<String> = Vec::new();
        for key in keys {
            match key_bytes(key) {
                Some(bytes) => {
                    if !named.is_empty() {
                        hc.terminal_keys(&pane_id, &named)?;
                        named.clear();
                    }
                    typed.push_str(&bytes);
                }
                None => {
                    if !typed.is_empty() {
                        self.type_bytes(hc, &pane_id, &typed, automatic)?;
                        typed.clear();
                    }
                    named.push(hc_key_name(key));
                }
            }
        }
        if !typed.is_empty() {
            self.type_bytes(hc, &pane_id, &typed, automatic)?;
        }
        if !named.is_empty() {
            hc.terminal_keys(&pane_id, &named)?;
        }
        Ok(json!({ "type": "ok" }))
    }

    fn handle_agent_prompt<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "target", "pane_not_found")?;
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| AdapterError::new("invalid_params", "text is required"))?;
        let pane = self.pane_of(hc, deps, &pane_id, "agent_not_found")?;
        let current = self.live_terminal(hc, &pane_id, "agent_not_found")?;
        let has_acp_label = current
            .labels
            .as_ref()
            .and_then(|l| l.get("ovis.acp"))
            .is_some_and(|v| !v.is_empty());
        if has_acp_label && !acp_child_of(&current, deps.acp).is_some_and(|c| c.terminal_ready) {
            return Err(AdapterError::new(
                "acp_prompt_required",
                "This pane takes prompts through the ACP chat, not terminal input.",
            )
            .into());
        }
        if pane.agent.is_none() {
            return Err(AdapterError::new(
                "agent_not_found",
                format!("no agent in pane {pane_id}"),
            )
            .into());
        }
        let force = agy_plan_review(current.status.as_ref());
        match hc.terminal_send(&pane_id, text, force, DRAFT_HOLD_MS) {
            Ok(()) => Ok(json!({ "type": "ok" })),
            Err(err) if err.is_reply && err.kind == "cancelled" => {
                Err(AdapterError::new("input_draft", AGENT_INPUT_DRAFT_MESSAGE).into())
            }
            Err(err) => Err(err.into()),
        }
    }

    fn handle_workspace_create<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        let cwd = cwd_of(params).or_else(|| self.start_folder(deps, None));
        let labels = move_label(params);
        let started = store.create_workspace(
            shell_name(params),
            NewShell {
                cwd,
                env: env_of(params),
                labels: if labels.is_empty() {
                    None
                } else {
                    Some(labels)
                },
            },
        )?;
        Ok(json!({
            "type": "workspace_created",
            "workspace": started.workspace,
            "tab": started.tab,
            "root_pane": started.root_pane,
        }))
    }

    fn handle_tab_create<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let workspace_id = pane_id_of(params, "workspace_id", "pane_not_found")?;
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        let labels = move_label(params);
        let started = store.create_tab(
            &workspace_id,
            shell_name(params),
            NewShell {
                cwd: cwd_of(params),
                env: env_of(params),
                labels: if labels.is_empty() {
                    None
                } else {
                    Some(labels)
                },
            },
        )?;
        Ok(json!({
            "type": "tab_created",
            "tab": started.tab,
            "root_pane": started.root_pane,
        }))
    }

    fn handle_pane_close<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "pane_id", "pane_not_found")?;
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        store.close(&CloseTarget::Pane { pane: pane_id })?;
        Ok(json!({ "type": "ok" }))
    }

    fn handle_tab_close<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let tab_id = pane_id_of(params, "tab_id", "pane_not_found")?;
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        store.close(&CloseTarget::Tab { tab: tab_id })?;
        Ok(json!({ "type": "ok" }))
    }

    fn handle_workspace_close<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let workspace_id = pane_id_of(params, "workspace_id", "pane_not_found")?;
        let group = params.get("close_group").and_then(Value::as_bool) == Some(true);
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        store.close(&CloseTarget::Workspace {
            workspace: workspace_id,
            group,
        })?;
        Ok(json!({ "type": "ok" }))
    }

    fn handle_workspace_rename<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let workspace_id = pane_id_of(params, "workspace_id", "pane_not_found")?;
        let name = required_label(params)?;
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        store.rename(&RenameTarget::Workspace {
            workspace: workspace_id,
            name,
        })?;
        Ok(json!({ "type": "ok" }))
    }

    fn handle_tab_rename<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let tab_id = pane_id_of(params, "tab_id", "pane_not_found")?;
        let name = required_label(params)?;
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        store.rename(&RenameTarget::Tab { tab: tab_id, name })?;
        Ok(json!({ "type": "ok" }))
    }

    fn handle_pane_rename<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "pane_id", "pane_not_found")?;
        let name = match params.get("label") {
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            _ => {
                return Err(
                    AdapterError::new("invalid_params", "label must be a string or null").into(),
                );
            }
        };
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        store.rename(&RenameTarget::Pane {
            pane: pane_id,
            name,
        })?;
        Ok(json!({ "type": "ok" }))
    }

    fn handle_pane_split<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "target_pane_id", "pane_not_found")?;
        let direction = match params.get("direction").and_then(Value::as_str) {
            Some("right") => SplitDirection::Right,
            Some("down") => SplitDirection::Down,
            _ => {
                return Err(
                    AdapterError::new("invalid_params", "direction must be right or down").into(),
                );
            }
        };
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let labels = move_label(params);
        let made = {
            let bridge = LayoutHcBridge::new(hc);
            let store = self.make_layout_store(&bridge, deps);
            store.split(
                &pane_id,
                direction,
                cwd,
                if labels.is_empty() {
                    None
                } else {
                    Some(labels)
                },
            )?
        };
        let shown = self.read_once(hc, deps)?.shown;
        let pane = shown
            .panes
            .into_iter()
            .find(|p| p.pane_id == made.pane_id)
            .unwrap_or(made);
        Ok(json!({ "pane": pane }))
    }

    fn handle_set_split_ratio<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let tab_id = pane_id_of(params, "tab_id", "pane_not_found")?;
        let path_val = params
            .get("path")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                AdapterError::new("invalid_params", "path must be a list of booleans")
            })?;
        let mut path = Vec::with_capacity(path_val.len());
        for step in path_val {
            let Some(b) = step.as_bool() else {
                return Err(
                    AdapterError::new("invalid_params", "path must be a list of booleans").into(),
                );
            };
            path.push(b);
        }
        let ratio = params
            .get("ratio")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .ok_or_else(|| AdapterError::new("invalid_params", "ratio must be a number"))?;
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        let outcome = store.edit(|layout| Ok(ratio_edit(layout, &tab_id, &path, ratio)))?;
        if !outcome.changed {
            return Err(AdapterError::new(
                "split_not_found",
                format!("tab {tab_id} has no split at that path"),
            )
            .into());
        }
        Ok(json!({ "type": "ok" }))
    }

    fn handle_pane_resize<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "pane_id", "pane_not_found")?;
        let direction = pane_direction(params.get("direction"))?;
        let amount = params
            .get("amount")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .unwrap_or(RESIZE_STEP);
        let edit_outcome = {
            let bridge = LayoutHcBridge::new(hc);
            let store = self.make_layout_store(&bridge, deps);
            store.edit(|layout| resize_edit(layout, &pane_id, direction, amount))?
        };
        let resize = self.outcome(
            hc,
            deps,
            &pane_id,
            edit_outcome.changed,
            edit_outcome.reason,
        )?;
        Ok(json!({ "resize": resize }))
    }

    fn handle_pane_swap<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let source = match params.get("source_pane_id").and_then(Value::as_str) {
            Some(s) => s.to_owned(),
            None => pane_id_of(params, "pane_id", "pane_not_found")?,
        };
        let explicit = params.get("target_pane_id").and_then(Value::as_str);
        let direction = if explicit.is_none() {
            Some(pane_direction(params.get("direction"))?)
        } else {
            None
        };
        let mut target: Option<String> = None;
        let edit_outcome = {
            let bridge = LayoutHcBridge::new(hc);
            let store = self.make_layout_store(&bridge, deps);
            store.edit(|layout| {
                let res = swap_edit(layout, &source, explicit, direction)?;
                target = res.target;
                Ok(Edited {
                    layout: res.layout,
                    reason: res.reason,
                })
            })?
        };
        let mut swap =
            self.outcome(hc, deps, &source, edit_outcome.changed, edit_outcome.reason)?;
        if let Some(obj) = swap.as_object_mut() {
            obj.insert(
                "target_pane_id".to_owned(),
                target.map_or(Value::Null, Value::String),
            );
        }
        Ok(json!({ "swap": swap }))
    }

    fn handle_pane_zoom<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "pane_id", "pane_not_found")?;
        let mode = match params.get("mode") {
            None | Some(Value::Null) => ZoomMode::Toggle,
            Some(Value::String(s)) if s == "toggle" => ZoomMode::Toggle,
            Some(Value::String(s)) if s == "on" => ZoomMode::On,
            Some(Value::String(s)) if s == "off" => ZoomMode::Off,
            _ => {
                return Err(
                    AdapterError::new("invalid_params", "mode must be toggle, on or off").into(),
                );
            }
        };
        let edit_outcome = {
            let bridge = LayoutHcBridge::new(hc);
            let store = self.make_layout_store(&bridge, deps);
            store.edit(|layout| zoom_edit(layout, &pane_id, mode))?
        };
        let mut after = self.outcome(
            hc,
            deps,
            &pane_id,
            edit_outcome.changed,
            edit_outcome.reason,
        )?;
        let zoomed = after
            .get("layout")
            .and_then(|l| l.get("zoomed"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(obj) = after.as_object_mut() {
            obj.insert("zoomed".to_owned(), Value::Bool(zoomed));
        }
        Ok(json!({ "zoom": after }))
    }

    fn handle_tab_move<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let tab_id = pane_id_of(params, "tab_id", "pane_not_found")?;
        let insert_index = parse_insert_index(params.get("insert_index"))?;
        let workspace = {
            let bridge = LayoutHcBridge::new(hc);
            let store = self.make_layout_store(&bridge, deps);
            let (_, ws) = store.move_tab(&tab_id, insert_index)?;
            ws
        };
        let shown = self.read_once(hc, deps)?.shown;
        let tabs: Vec<_> = shown
            .tabs
            .into_iter()
            .filter(|t| t.workspace_id == workspace)
            .collect();
        Ok(json!({ "type": "tab_list", "tabs": tabs }))
    }

    fn handle_workspace_move<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let workspace_id = pane_id_of(params, "workspace_id", "pane_not_found")?;
        let insert_index = parse_insert_index(params.get("insert_index"))?;
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        store.move_workspace(&workspace_id, insert_index)?;
        Ok(json!({ "type": "ok" }))
    }

    fn handle_pane_move<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let pane_id = pane_id_of(params, "pane_id", "pane_not_found")?;
        let Some(dest) = params.get("destination").and_then(Value::as_object) else {
            return Err(AdapterError::new(
                "unsupported",
                "herdr-core moves a pane only to a new tab or beside another pane",
            )
            .into());
        };
        let dest_type = dest.get("type").and_then(Value::as_str);
        if dest_type == Some("tab") {
            let target_id = pane_id_of(dest, "target_pane_id", "pane_not_found")?;
            let split = match dest.get("split").and_then(Value::as_str) {
                Some("right") => SplitDirection::Right,
                Some("down") => SplitDirection::Down,
                _ => {
                    return Err(
                        AdapterError::new("invalid_params", "split must be right or down").into(),
                    );
                }
            };
            let tab_id = pane_id_of(dest, "tab_id", "pane_not_found")?;
            let (within, left) = {
                let bridge = LayoutHcBridge::new(hc);
                let store = self.make_layout_store(&bridge, deps);
                let within = store.edit(|layout| {
                    move_beside_edit(layout, &pane_id, &tab_id, &target_id, split)
                })?;
                let left = if within.reason.as_deref() == Some("cross_tab") {
                    Some(store.move_into_tab(&pane_id, &tab_id, &target_id, split)?)
                } else {
                    None
                };
                (within, left)
            };
            let after = self.read_once(hc, deps)?.shown;
            let moved = after
                .panes
                .iter()
                .find(|p| p.pane_id == pane_id)
                .cloned()
                .ok_or_else(|| {
                    AdapterError::new("pane_not_found", format!("pane {pane_id} not found"))
                })?;
            let changed = within.changed || left.is_some();
            let (closed_tab_id, closed_workspace_id) = closed_after(&after, left.as_ref());
            return Ok(json!({
                "move_result": {
                    "changed": changed,
                    "reason": if changed { None } else { within.reason },
                    "pane": moved,
                    "closed_tab_id": closed_tab_id,
                    "closed_workspace_id": closed_workspace_id,
                }
            }));
        }
        if dest_type != Some("new_tab") {
            return Err(AdapterError::new(
                "unsupported",
                "herdr-core moves a pane only to a new tab or beside another pane",
            )
            .into());
        }
        let workspace_id = pane_id_of(dest, "workspace_id", "pane_not_found")?;
        let tab_name = dest.get("label").and_then(Value::as_str).unwrap_or("");
        let pane = {
            let bridge = LayoutHcBridge::new(hc);
            let store = self.make_layout_store(&bridge, deps);
            store.move_to_new_tab(&pane_id, &workspace_id, tab_name)?
        };
        let after = self.read_once(hc, deps)?.shown;
        let moved = after
            .panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .cloned()
            .ok_or_else(|| {
                AdapterError::new(
                    "internal",
                    format!("hc relabeled {pane_id}, but it is not in the snapshot"),
                )
            })?;
        let (closed_tab_id, closed_workspace_id) = closed_after(&after, Some(&pane));
        Ok(json!({
            "move_result": {
                "pane": moved,
                "closed_tab_id": closed_tab_id,
                "closed_workspace_id": closed_workspace_id,
            }
        }))
    }

    fn in_repository<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        workspace_id: &str,
    ) -> Result<(ReadResult, Repository), AdapterCoreError> {
        let read = self.own_read(hc, deps)?;
        let workspace = read
            .shown
            .workspaces
            .iter()
            .find(|w| w.workspace_id == workspace_id)
            .ok_or_else(|| {
                AdapterError::new(
                    "workspace_not_found",
                    format!("workspace {workspace_id} not found"),
                )
            })?;
        let home = workspace
            .worktree
            .as_ref()
            .map(|w| w.checkout_path.as_str())
            .or_else(|| read.homes.get(workspace_id).map(String::as_str));
        let now = read
            .shown
            .panes
            .iter()
            .find(|p| p.workspace_id == workspace_id)
            .and_then(|p| p.cwd.as_deref());
        let folder = home.or(now).ok_or_else(|| {
            AdapterError::new(
                "not_git_worktree",
                format!("workspace {workspace_id} has no folder"),
            )
        })?;
        let repo = match repository_of(folder, deps.git_runner, &self.options.base_git_env, &|p| {
            deps.fs.real_path(p)
        }) {
            Ok(r) => r,
            Err(err) => {
                if workspace.worktree.is_some() || now.is_none() || now == Some(folder) {
                    return Err(err.into());
                }
                let fallback = now.unwrap_or(folder);
                repository_of(
                    fallback,
                    deps.git_runner,
                    &self.options.base_git_env,
                    &|p| deps.fs.real_path(p),
                )?
            }
        };
        Ok((read, repo))
    }

    fn open_workspaces(
        &self,
        deps: &AdapterDeps<'_>,
        read: &ReadResult,
        repository: &Repository,
    ) -> Result<HashMap<String, String>, AdapterCoreError> {
        let mut open = HashMap::new();
        for workspace in &read.shown.workspaces {
            if workspace.workspace_id == OTHER_WORKSPACE_ID {
                continue;
            }
            let folder = match workspace.worktree.as_ref() {
                Some(facts) => {
                    if facts.repo_key == repository.repo_key {
                        Some(facts.checkout_path.as_str())
                    } else {
                        None
                    }
                }
                None => read
                    .homes
                    .get(&workspace.workspace_id)
                    .map(String::as_str)
                    .or_else(|| {
                        read.shown
                            .panes
                            .iter()
                            .find(|p| p.workspace_id == workspace.workspace_id)
                            .and_then(|p| p.cwd.as_deref())
                    }),
            };
            let Some(folder) = folder else {
                continue;
            };
            let real = deps.fs.real_path(folder);
            let Some(checkout) = checkout_holding(&repository.checkouts, &real) else {
                continue;
            };
            if open.contains_key(&checkout) {
                continue;
            }
            if checkout != real {
                let top = git(
                    &real,
                    &["rev-parse", "--show-toplevel"],
                    &self.options.base_git_env,
                    deps.git_runner,
                )?;
                if !top.ok || deps.fs.real_path(js_trim(&top.stdout)) != checkout {
                    continue;
                }
            }
            open.insert(checkout, workspace.workspace_id.clone());
        }
        Ok(open)
    }

    fn open_checkout<H: AdapterHcClient + ?Sized>(
        &self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        read: &ReadResult,
        repository: &Repository,
        checkout: &str,
        name: &str,
    ) -> Result<ovis_herdr_layout::layout_ops::StartedShell, AdapterCoreError> {
        let open = self.open_workspaces(deps, read, repository)?;
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        if let Some(head) = open.get(&repository.repo_root) {
            if !store
                .worktree_label_of(&read.shown, head)?
                .contains_key(WORKTREE_LABEL)
            {
                let head_panes: Vec<String> = read
                    .shown
                    .panes
                    .iter()
                    .filter(|p| p.workspace_id == *head)
                    .map(|p| p.pane_id.clone())
                    .collect();
                let head_git_id = deps.fs.git_dir_identity(&repository.repo_key);
                let mut wt_labels = IndexMap::new();
                wt_labels.insert(
                    WORKTREE_LABEL.to_owned(),
                    worktree_label_with_id(
                        &facts_of(repository, &repository.repo_root),
                        head_git_id.as_deref(),
                    ),
                );
                store.label(&head_panes, &wt_labels)?;
            }
        }
        let own_git_dir = if checkout == repository.repo_root {
            repository.repo_key.clone()
        } else {
            repository_of(
                checkout,
                deps.git_runner,
                &self.options.base_git_env,
                &|p| deps.fs.real_path(p),
            )?
            .git_dir
        };
        let own_git_id = deps.fs.git_dir_identity(&own_git_dir);
        let mut labels = IndexMap::new();
        labels.insert(SPACE_LABEL.to_owned(), deps.id_gen.next_id());
        labels.insert(TAB_LABEL.to_owned(), deps.id_gen.next_id());
        labels.insert(WORKSPACE_NAME_LABEL.to_owned(), name.to_owned());
        labels.insert(
            WORKTREE_LABEL.to_owned(),
            worktree_label_with_id(&facts_of(repository, checkout), own_git_id.as_deref()),
        );
        Ok(store.start_shell(labels, Some(checkout.to_owned()), None)?)
    }

    fn handle_worktree_list<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let workspace_id = pane_id_of(params, "workspace_id", "pane_not_found")?;
        let (read, repository) = self.in_repository(hc, deps, &workspace_id)?;
        let open = self.open_workspaces(deps, &read, &repository)?;
        let worktrees: Vec<Value> = repository
            .checkouts
            .iter()
            .map(|c| worktree_info_json(&repository, c, &open))
            .collect();
        Ok(json!({
            "source": {
                "repo_key": repository.repo_key,
                "repo_name": repository.repo_name,
                "repo_root": repository.repo_root,
                "source_checkout_path": repository.checkout,
                "source_workspace_id": open.get(&repository.repo_root).cloned(),
            },
            "worktrees": worktrees,
        }))
    }

    fn handle_worktree_create<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        if let Some(expected_core) = params.get("expected_core") {
            if expected_core.as_str() != Some(hc.hello()?.core.id.as_str()) {
                return Err(AdapterError::new(
                    "worktree_other_core",
                    "The Ovis server serves another core",
                )
                .into());
            }
        }
        let workspace_id = pane_id_of(params, "workspace_id", "pane_not_found")?;
        let branch = text_of(params, "branch")
            .ok_or_else(|| AdapterError::new("invalid_params", "branch is required"))?;
        let base = text_of(params, "base");
        let (read, repository) = self.in_repository(hc, deps, &workspace_id)?;
        if let Some(expected_repo) = params.get("expected_repo") {
            if expected_repo.as_str() != Some(repository.repo_key.as_str()) {
                return Err(AdapterError::new(
                    "worktree_target_changed",
                    "The workspace no longer names the selected repository",
                )
                .into());
            }
        }
        if repository.checkout != repository.repo_root {
            return Err(AdapterError::new(
                "linked_worktree_source",
                format!(
                    "workspace {workspace_id} is on a linked checkout of {}",
                    repository.repo_name
                ),
            )
            .into());
        }
        let path = match params.get("path").and_then(Value::as_str) {
            Some(p) if !p.is_empty() => p.to_owned(),
            _ => default_checkout_path(&deps.fs.home_dir(), &repository.repo_name, &branch),
        };
        if base.is_none()
            && !git(
                &repository.repo_root,
                &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
                &self.options.base_git_env,
                deps.git_runner,
            )?
            .ok
        {
            return Err(AdapterError::new(
                "worktree_create_failed",
                "fatal: invalid reference: HEAD",
            )
            .into());
        }
        let ref_name = format!("refs/heads/{branch}");
        let existing = git(
            &repository.repo_root,
            &["show-ref", "--verify", "--quiet", &ref_name],
            &self.options.base_git_env,
            deps.git_runner,
        )?
        .ok;
        let mut add_args: Vec<&str> = if existing {
            vec!["worktree", "add", "--", &path, &branch]
        } else {
            vec!["worktree", "add", "-b", &branch, "--", &path]
        };
        if !existing {
            if let Some(ref b) = base {
                add_args.push(b);
            }
        }
        let added = git(
            &repository.repo_root,
            &add_args,
            &self.options.base_git_env,
            deps.git_runner,
        )?;
        if !added.ok {
            let msg = if added.stderr.is_empty() {
                format!("git could not add a worktree at {path}")
            } else {
                added.stderr
            };
            return Err(AdapterError::new("worktree_create_failed", msg).into());
        }
        let checkout = deps.fs.real_path(&path);
        let label = text_of(params, "label").unwrap_or_else(|| worktree_folder(&branch));
        let opened = match self.open_checkout(hc, deps, &read, &repository, &checkout, &label) {
            Ok(started) => started,
            Err(err) => {
                let _ = git(
                    &repository.repo_root,
                    &["worktree", "remove", "--force", "--", &checkout],
                    &self.options.base_git_env,
                    deps.git_runner,
                );
                if !existing {
                    let _ = git(
                        &repository.repo_root,
                        &["branch", "-D", "--", &branch],
                        &self.options.base_git_env,
                        deps.git_runner,
                    );
                }
                return Err(err);
            }
        };
        let made = Checkout {
            path: checkout.clone(),
            branch: Some(branch),
            is_bare: false,
            is_detached: false,
            is_prunable: false,
        };
        let mut open_map = HashMap::new();
        open_map.insert(checkout, opened.workspace.workspace_id.clone());
        Ok(json!({
            "type": "worktree_created",
            "workspace": opened.workspace,
            "tab": opened.tab,
            "root_pane": opened.root_pane,
            "worktree": worktree_info_json(&repository, &made, &open_map),
        }))
    }

    fn handle_worktree_open<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        let workspace_id = pane_id_of(params, "workspace_id", "pane_not_found")?;
        let path = params
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty());
        let branch = text_of(params, "branch");
        if path.is_none() && branch.is_none() {
            return Err(AdapterError::new("invalid_params", "path or branch is required").into());
        }
        let (read, repository) = self.in_repository(hc, deps, &workspace_id)?;
        let wanted = path.map(|p| deps.fs.real_path(p));
        let matches: Vec<&Checkout> = repository
            .checkouts
            .iter()
            .filter(|c| match wanted.as_deref() {
                Some(w) => c.path == w,
                None => c.branch.as_deref() == branch.as_deref(),
            })
            .collect();
        if matches.is_empty() {
            let target = path.or(branch.as_deref()).unwrap_or("");
            return Err(AdapterError::new(
                "worktree_not_found",
                format!("no checkout of {} at {target}", repository.repo_name),
            )
            .into());
        }
        if matches.len() > 1 {
            let b = branch.as_deref().unwrap_or("");
            return Err(AdapterError::new(
                "ambiguous_worktree_branch",
                format!("more than one checkout of {} has {b}", repository.repo_name),
            )
            .into());
        }
        let checkout = matches[0];
        let open = self.open_workspaces(deps, &read, &repository)?;
        if let Some(already) = open.get(&checkout.path) {
            let workspace = read
                .shown
                .workspaces
                .iter()
                .find(|w| w.workspace_id == *already)
                .ok_or_else(|| AdapterError::new("internal", "open workspace missing"))?;
            let tab = read
                .shown
                .tabs
                .iter()
                .find(|t| t.tab_id == workspace.active_tab_id)
                .ok_or_else(|| AdapterError::new("internal", "active tab missing"))?;
            let root_pane = read
                .shown
                .panes
                .iter()
                .find(|p| p.tab_id == tab.tab_id)
                .ok_or_else(|| AdapterError::new("internal", "root pane missing"))?;
            return Ok(json!({
                "type": "worktree_opened",
                "workspace": workspace,
                "tab": tab,
                "root_pane": root_pane,
                "worktree": worktree_info_json(&repository, checkout, &open),
                "already_open": true,
            }));
        }
        let label = text_of(params, "label").unwrap_or_else(|| {
            checkout
                .branch
                .as_deref()
                .map(worktree_folder)
                .unwrap_or_else(|| posix_or_win_basename(&checkout.path).to_owned())
        });
        let opened = self.open_checkout(hc, deps, &read, &repository, &checkout.path, &label)?;
        let mut open_map = HashMap::new();
        open_map.insert(checkout.path.clone(), opened.workspace.workspace_id.clone());
        Ok(json!({
            "type": "worktree_opened",
            "workspace": opened.workspace,
            "tab": opened.tab,
            "root_pane": opened.root_pane,
            "worktree": worktree_info_json(&repository, checkout, &open_map),
            "already_open": false,
        }))
    }

    fn handle_worktree_remove<H: AdapterHcClient + ?Sized>(
        &mut self,
        hc: &H,
        deps: &AdapterDeps<'_>,
        params: &Map<String, Value>,
    ) -> Result<Value, AdapterCoreError> {
        if let Some(expected_core) = params.get("expected_core") {
            if expected_core.as_str() != Some(hc.hello()?.core.id.as_str()) {
                return Err(AdapterError::new(
                    "worktree_other_core",
                    "The Ovis server serves another core",
                )
                .into());
            }
        }
        let workspace_id = pane_id_of(params, "workspace_id", "pane_not_found")?;
        let read = self.own_read(hc, deps)?;
        let workspace = read
            .shown
            .workspaces
            .iter()
            .find(|w| w.workspace_id == workspace_id)
            .ok_or_else(|| {
                AdapterError::new(
                    "workspace_not_found",
                    format!("workspace {workspace_id} not found"),
                )
            })?;
        let facts = workspace
            .worktree
            .as_ref()
            .filter(|f| f.is_linked_worktree)
            .ok_or_else(|| {
                AdapterError::new(
                    "not_linked_worktree",
                    format!("workspace {workspace_id} is not a linked worktree"),
                )
            })?;
        if (params.get("expected_checkout").is_some()
            && params.get("expected_checkout").and_then(Value::as_str)
                != Some(facts.checkout_path.as_str()))
            || (params.get("expected_repo").is_some()
                && params.get("expected_repo").and_then(Value::as_str)
                    != Some(facts.repo_key.as_str()))
        {
            return Err(AdapterError::new(
                "worktree_target_changed",
                "The workspace no longer names the confirmed checkout",
            )
            .into());
        }

        let in_checkout = |folder: Option<&str>| -> bool {
            let Some(f) = folder else { return false };
            if f.is_empty() {
                return false;
            }
            let real = deps.fs.real_path(f);
            path_is_inside(&facts.checkout_path, &real)
        };
        let sharing: Vec<&str> = read
            .shown
            .workspaces
            .iter()
            .filter(|candidate| {
                candidate.workspace_id != workspace_id
                    && (candidate
                        .worktree
                        .as_ref()
                        .is_some_and(|w| w.checkout_path == facts.checkout_path)
                        || read.shown.panes.iter().any(|pane| {
                            pane.workspace_id == candidate.workspace_id
                                && (in_checkout(pane.cwd.as_deref())
                                    || in_checkout(
                                        read.started.get(&pane.pane_id).map(String::as_str),
                                    ))
                        }))
            })
            .map(|w| w.label.as_str())
            .collect();
        if !sharing.is_empty() {
            let names: Vec<String> = sharing
                .iter()
                .map(|s| serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\"")))
                .collect();
            let noun = if sharing.len() == 1 {
                "that workspace"
            } else {
                "those workspaces"
            };
            return Err(AdapterError::new(
                "worktree_in_use",
                format!(
                    "{} is also open in {}: close {noun} first",
                    facts.checkout_path,
                    names.join(", ")
                ),
            )
            .into());
        }

        let now_repo = repository_of(
            &facts.checkout_path,
            deps.git_runner,
            &self.options.base_git_env,
            &|p| deps.fs.real_path(p),
        )
        .ok();
        let mut git_id: Option<String> = None;
        for pane in read
            .shown
            .panes
            .iter()
            .filter(|p| p.workspace_id == workspace_id)
        {
            let term = self.live_terminal(hc, &pane.pane_id, "pane_not_found")?;
            let btree = term.labels.as_ref().map(index_to_btree);
            git_id = labeled_worktree(btree.as_ref()).and_then(|lw| lw.git_id);
            if git_id.is_some() {
                break;
            }
        }
        if git_id.is_none() {
            git_id = read.git_ids.get(&workspace_id).cloned().flatten();
        }
        let now_git_id = now_repo
            .as_ref()
            .and_then(|r| deps.fs.git_dir_identity(&r.git_dir));
        if let Some(expected_git_id) = params.get("expected_git_id") {
            if now_repo.is_none() || expected_git_id.as_str() != now_git_id.as_deref() {
                return Err(AdapterError::new(
                    "worktree_target_changed",
                    "The confirmed checkout was replaced",
                )
                .into());
            }
        }
        let still_valid = now_repo.as_ref().is_some_and(|r| {
            r.repo_key == facts.repo_key
                && r.checkout == facts.checkout_path
                && r.checkout != r.repo_root
                && (git_id.is_none() || now_git_id == git_id)
        });
        if !still_valid {
            return Err(AdapterError::new(
                "worktree_not_found",
                format!(
                    "{} is no longer a worktree of {}",
                    facts.checkout_path, facts.repo_name
                ),
            )
            .into());
        }

        let force = params.get("force").and_then(Value::as_bool) == Some(true);
        let mut rm_args = vec!["worktree", "remove"];
        if force {
            rm_args.push("--force");
        }
        rm_args.push("--");
        rm_args.push(&facts.checkout_path);
        let removed = git(
            &facts.repo_root,
            &rm_args,
            &self.options.base_git_env,
            deps.git_runner,
        )?;
        if !removed.ok {
            let code = if removed
                .stderr
                .contains("contains modified or untracked files")
            {
                "dirty_worktree_requires_force"
            } else {
                "worktree_remove_failed"
            };
            let msg = if removed.stderr.is_empty() {
                format!("git could not remove {}", facts.checkout_path)
            } else {
                removed.stderr
            };
            return Err(AdapterError::new(code, msg).into());
        }
        let pane_ids: Vec<String> = read
            .shown
            .panes
            .iter()
            .filter(|p| p.workspace_id == workspace_id)
            .map(|p| p.pane_id.clone())
            .collect();
        let bridge = LayoutHcBridge::new(hc);
        let store = self.make_layout_store(&bridge, deps);
        store.end(&pane_ids, &HashSet::new())?;
        Ok(json!({
            "type": "worktree_removed",
            "workspace_id": workspace_id,
            "path": facts.checkout_path,
            "forced": force,
        }))
    }
}

fn required_label(params: &Map<String, Value>) -> Result<String, AdapterError> {
    params
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| AdapterError::new("invalid_params", "label is required"))
}

fn text_of(params: &Map<String, Value>, field: &str) -> Option<String> {
    let raw = params.get(field).and_then(Value::as_str)?;
    let trimmed = js_trim(raw);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn parse_insert_index(value: Option<&Value>) -> Result<i64, AdapterError> {
    match value.and_then(Value::as_i64) {
        Some(i) if i >= 0 => Ok(i),
        _ => match value.and_then(Value::as_f64) {
            Some(f) if f.is_finite() && f >= 0.0 && f.fract() == 0.0 => Ok(f as i64),
            _ => Err(AdapterError::new(
                "invalid_params",
                "insert_index must be a non-negative integer",
            )),
        },
    }
}

fn closed_after(
    after: &SessionSnapshot,
    left: Option<&HerdrPane>,
) -> (Option<String>, Option<String>) {
    let Some(pane) = left else {
        return (None, None);
    };
    let closed_tab = if !after.tabs.iter().any(|t| t.tab_id == pane.tab_id) {
        Some(pane.tab_id.clone())
    } else {
        None
    };
    let closed_ws = if !after
        .workspaces
        .iter()
        .any(|w| w.workspace_id == pane.workspace_id)
    {
        Some(pane.workspace_id.clone())
    } else {
        None
    };
    (closed_tab, closed_ws)
}

fn worktree_info_json(
    repository: &Repository,
    checkout: &Checkout,
    open: &HashMap<String, String>,
) -> Value {
    let label = checkout
        .branch
        .as_deref()
        .map(worktree_folder)
        .unwrap_or_else(|| posix_or_win_basename(&checkout.path).to_owned());
    json!({
        "path": checkout.path,
        "branch": checkout.branch,
        "is_bare": checkout.is_bare,
        "is_detached": checkout.is_detached,
        "is_prunable": checkout.is_prunable,
        "label": label,
        "is_linked_worktree": checkout.path != repository.repo_root,
        "open_workspace_id": open.get(&checkout.path).cloned(),
    })
}

fn index_to_btree(map: &IndexMap<String, String>) -> BTreeMap<String, String> {
    map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

fn path_is_inside(base: &str, candidate: &str) -> bool {
    let base_path = Path::new(base);
    let cand_path = Path::new(candidate);
    cand_path == base_path || cand_path.starts_with(base_path)
}

fn posix_or_win_basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return "";
    }
    trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed)
}

fn is_abs_path(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    path.starts_with("\\\\")
}

fn has_control_char(s: &str) -> bool {
    s.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

fn has_control_or_backslash(s: &str) -> bool {
    s.bytes().any(|b| b <= 0x1f || b == 0x7f || b == b'\\')
}

fn split_word_parts(word: &str) -> impl Iterator<Item = &str> {
    word.split(|c: char| c == '\\' || c == '/' || c == ':' || js_blank::is_js_whitespace(c))
}

fn kind_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9-]*$").ok())
        .as_ref()
}

fn fish_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|/)-?fish$").ok())
        .as_ref()
}

fn loopback_http_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^http://127\.0\.0\.1:\d{1,5}$").ok())
        .as_ref()
}

fn semver_at_least(version: &str, major: u64, minor: u64, patch: u64) -> bool {
    let core = version.split('-').next().unwrap_or(version);
    let mut parts = core.split('.');
    let Some(ma) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
        return false;
    };
    let Some(mi) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
        return false;
    };
    let Some(pa) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
        return false;
    };
    (ma, mi, pa) >= (major, minor, patch)
}
