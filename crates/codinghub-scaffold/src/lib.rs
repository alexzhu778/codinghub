//! CodingHub project scaffold library (`crates/codinghub-scaffold`).
//!
//! Rust port of the initializer scaffold stack. Each module names the JS
//! source it mirrors:
//!
//! - [`allowlist`] — `initializer/src/allowlist.mjs` (133 lines):
//!   allowed roots plus browse/target/save checks with symlink-escape
//!   pre-checks.
//! - [`agents_md`] — `initializer/src/agents-md.mjs` (60 lines):
//!   toolbox `AGENTS.md` -> target-project derivation.
//! - [`project`] — `initializer/src/project.mjs` (28 lines): opening an
//!   existing project (`readProject`).
//! - [`render`] — `initializer/src/render.mjs` (175 lines): `rosterMd`
//!   rendering, `parseRosterText`, cell sanitisation, `DEFAULT_WRITE`.
//! - [`roster`] — `scripts/roster.mjs` (1414 lines) core: roster
//!   parse/serialise helpers, project-root discovery, subcli validation,
//!   atomic member/seat-env write-back, and the v3.5 upgrade.
//!   `selectSubcliRowForSpawn` comes from `scripts/subcli.mjs` (I-194).
//!   The implementation now lives in `codinghub-project::roster` and is
//!   re-exported here; the test-guard entry points delegate to
//!   `codinghub_project::test_guard`.
//! - [`scaffold`] — `initializer/src/scaffold.mjs` (1164 lines):
//!   new-project plan/apply, `--sync`, `--prune-scripts`, `.gitignore`
//!   guard, member runtime dirs, tree validation, watchdog registry
//!   wrappers. Template and toolbox-scripts locations are explicit
//!   parameters — never derived from the host home directory.
//!
//! Intentional boundaries (documented, not guessed):
//! - Live `hc` terminal discovery (`sessions.mjs`
//!   `hcLsAsync`/`resolveNativeIdAsync`) and live seat probing
//!   (`scripts/seat-env.mjs`) are not ported: scaffold inputs take
//!   already-resolved members and seat-env rows. The post-init live
//!   seat-env sync in JS `applyPlan` is therefore skipped here.
//! - Engine capabilities come from a baked-in baseline snapshot of
//!   `scripts/engines.json` `[engine.subcli]` blocks
//!   ([`roster::default_engine_specs`]) with per-call overrides, instead
//!   of reading the live registry file.
//! - The registry legacy-seed copy on read (`registry.mjs`) is not
//!   reproduced; reads never write.
//! - `mode` defaults follow the JS entry points (`parseRosterContent`
//!   -> `S`, `parseRosterText` -> absent, renderer/detect -> `M`).
//!
//! `src/decision.rs` is owned by the parallel M3a-B task and is
//! deliberately not declared here yet (the integrator wires it up
//! when merging A+B).

pub mod agents_md;
pub mod allowlist;
pub mod decision;
pub mod project;
pub mod render;
pub mod scaffold;

/// Roster core moved to the shared `codinghub-project` crate (Stage 185
/// C1427); re-exported here so `crate::roster::…` call sites and every
/// public name below are unchanged. `is_test_mode` / `assert_writable_root`
/// are provided by `codinghub_project::test_guard` behind the roster
/// compatibility signatures.
pub use codinghub_project::roster;

// --- agents_md re-exports -------------------------------------------------
pub use agents_md::{
    derive_agents_md, derive_agents_md_for_templates, derive_agents_md_from_toolbox,
    derive_agents_md_text, resolve_agents_source_path,
};

// --- allowlist re-exports -------------------------------------------------
pub use allowlist::{
    AllowResult, allowed_roots, for_browse, for_browse_with_roots, for_save_file,
    for_save_file_with_roots, for_target, for_target_with_roots, homedir as allowlist_homedir,
    parse_allowed_roots_env,
};

// --- project re-exports ---------------------------------------------------
pub use project::{ProjectFiles, ProjectInfo, read_project, roster_path};

// --- render re-exports ----------------------------------------------------
pub use render::{
    RosterRenderOptions, default_write, parse_roster_text, roster_md, sanitize_single_line,
    sanitize_table_cell,
};

// --- roster re-exports ----------------------------------------------------
pub use roster::{
    DetectedCaller, EngineSpec, EngineSubcliCap, FindProjectRootOptions, ParseRosterOptions,
    RoleDef, Roster, RosterMember, RosterMemberPatch, SeatEnv, SeatEnvRenderOptions, SeatEnvRow,
    SectionKind, SelectSubcliOptions, SelectSubcliResult, SubcliConfig, SubcliRow,
    SubcliRowValidation, UpdateRosterMemberResult, UpgradeRosterResult, UpsertSeatEnvOptions,
    UpsertSeatEnvResult, ValidateSubcliOptions, ValidateSubcliResult, WorktreeSeed,
    assert_writable_root, default_engine_specs, default_subcli_config, derive_verifier_mode,
    detect_heading_section, empty_placeholder_to_null, expand_tilde, find_project_root,
    format_seat_env_path, get_registry_path, has_engine, has_roster,
    is_contract_assigned_to_supervisor, is_contract_closed, is_host_human, is_local_runtime,
    is_local_seat, is_member_paused, is_test_mode, is_valid_subcli_name,
    is_valid_subcli_name_pattern, is_valid_verifier_mode, member_name, member_position,
    normalize_seat_runtime, parse_roster, parse_roster_content, parse_roster_with_options,
    parse_worktree_seed_text, read_registry_project_dirs, render_seat_env_section,
    resolve_engine_subcli_cap, scan_default_worktree_seeds, select_subcli_row_for_spawn,
    update_roster_member, upgrade_roster, upgrade_roster_text, upsert_roster_seat_env,
    validate_subcli_rows, KNOWN_ENGINE_IDS, SEAT_ENV_HEADING, SEAT_ENV_TABLE_HEADER,
    SEAT_ENV_TABLE_SEP, SUBCLI_NAME_PATTERN, SUBCLI_RESERVED_NAMES, SUBCLI_TABLE_HEADER,
    SUBCLI_TABLE_SEP, VALID_VERIFIER_MODES,
};

// --- scaffold re-exports --------------------------------------------------
pub use scaffold::{
    EnsureGitignoreOptions, ExternalPositionCounts, GitignoreResult, NormalizedExternalSeat,
    PlanFile, PruneResult, RegisterProjectResult, RegisterWatchdogResult, RegistryFileData,
    RegistryProjectEntry, ScaffoldOptions, ScaffoldPlan, ScaffoldResult, SyncItem, SyncItemKind,
    SyncOptions, SyncPlan, SyncResult, UnregisterProjectResult, UnregisterWatchdogResult,
    ValidateTreeResult, apply_plan, apply_sync_plan, build_plan, build_sync_plan,
    collect_normalized_external_seats, count_external_positions, detect_project_mode,
    ensure_member_runtime_dirs, ensure_target_gitignore, get_watchdog_registry_file,
    has_foreign_scripts, list_toolbox_script_entries, prune_legacy_scripts, read_registry,
    read_watchdog_registry, register_project, register_watchdog_project,
    resolve_and_validate_verifier_mode, scaffold_project, sha1_hex, sync_project,
    unregister_project, unregister_watchdog_project, validate_tree, validate_unified_members,
    GITIGNORE_ENTRIES, GITIGNORE_ENTRIES_BASE, LEDGER_HEADERS, SUPERVISOR_SLOT_NAMES,
    TOOLBOX_SCRIPT_FILES,
};

// --- decision re-exports --------------------------------------------------
pub use decision::{
    AMEND_PREFIXES, DecisionAmendOpts, DecisionAppendOpts, DecisionArgs, DecisionCaller,
    DecisionError, DecisionLock, DecisionMode, DecisionNextIdOutcome, acquire_decision_lock,
    allocate_next_id, amend_decision, append_decision, authorize_caller,
    authorize_caller_from_roster, authorize_from_roster, decision_help_text, format_decision_id,
    has_on_duty_architect, list_existing_decision_ids, next_id, parse_decision_args,
    parse_decision_number, parse_roster_members, read_decision_seq, read_roster_text,
    scan_max_decision_id, validate_amend_body, with_decision_lock,
};

/// Re-exported core protocol version from `codinghub-rpc-types`.
pub use codinghub_rpc_types::CORE_PROTOCOL_VERSION;

/// Returns this crate's name (retained from the M0a shell).
pub fn crate_name() -> &'static str {
    "codinghub-scaffold"
}
