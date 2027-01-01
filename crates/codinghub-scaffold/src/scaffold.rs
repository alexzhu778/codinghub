//! Project scaffolding engine (port of `initializer/src/scaffold.mjs`,
//! 1164 lines): new-project plan/apply, `--sync` plan/apply, legacy
//! `scripts/` pruning, `.gitignore` guard maintenance, member runtime
//! dirs, tree validation, and the watchdog registry wrappers.
//!
//! Template/toolbox locations are explicit parameters (`templates_dir`,
//! `scripts_src`) — nothing is derived from the host home directory.
//! Member lists arrive already resolved: the JS resolves members from
//! live `hc` terminals (`sessions.mjs` `hcLsAsync` / native-id reverse
//! lookup) and probes live seats for `## 席位环境` sync (`seat-env.mjs`).
//! That live probing is **not** ported in this wave (see lib docs);
//! callers pass the resolved members the JS functions would have
//! returned, and any seat-env rows they want rendered.

use crate::agents_md::{derive_agents_md, derive_agents_md_for_templates};
use crate::allowlist::{homedir, lexical_resolve};
use crate::render::{RosterRenderOptions, parse_roster_text, roster_md};
use crate::roster::{
    RosterMember, SeatEnv, SubcliConfig, SubcliRow, assert_writable_root,
    is_local_runtime, is_valid_subcli_name_pattern, normalize_seat_runtime,
};
use anyhow::Context;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// JS `SUPERVISOR_SLOT_NAMES`.
pub const SUPERVISOR_SLOT_NAMES: &[&str] = &["supervisor", "supervisor2", "supervisor3"];

/// JS `LEDGER_HEADERS` (insertion order preserved): filename -> header text.
pub const LEDGER_HEADERS: &[(&str, &str)] = &[
    ("tasks.md", "# 任务进度（tasks）——任务总表\n\n> `T###` = 任务（承诺/验收单位），三位递增、全局唯一、**从属阶段**；一行一任务。\n> 阶段 = `work/stages/NNN-<slug>/` 文件夹（三位序号递增），任务清单与结果在该阶段 `execution.md`。\n> **当前指针**：（待第一个阶段立项）\n\n| 编号 | 任务 | 状态 | 指针 |\n|---|---|---|---|\n"),
    ("log.md", "# 任务结局台账（log）\n\n> **一一对应铁律**：`tasks.md` 有一行 `T###`，这里必须有一条对应结局（含回退/放弃原因与改动存放处）。\n\n| 编号 | 结局 | 验收结果 | 原因 / 存放处 |\n|---|---|---|---|\n"),
    ("decisions.md", "# 关键结论 / 决策（decisions）\n\n> 排查定案、方向选择、为什么这么做。**引用历史结论前先搜作废标记**（`.agents/skills/codinghub-discipline/`「引用与复核」）。\n"),
    ("gotchas.md", "# 坑记录（gotchas）\n\n> 踩坑 ⇒ 记这里。写清：现象、根因、解法、复发条件。\n"),
    ("issues.md", "# 问题台账（issues）\n\n> **发现问题只许落这里。** 状态仅四种：🔴 开·阻塞 ｜ 🟡 开·不阻塞（写明**为何不阻塞**）｜\n> ✅ 已修（提交号）｜ ❌ 不修（理由 + 复活条件）。**🔴 未清零 ⇒ 不得打包。**\n\n| 编号 | 状态 | 问题 | 影响 / 备注 |\n|---|---|---|---|\n"),
    ("params.md", "# 参数记录（params）\n\n> 重要设置参数：配置项、开关、环境约定。**改参数 ⇒ 记这里**（触发更新见 AGENTS.md「账本法则」）。\n\n## 关键路径速查（回填）\n"),
    ("experiments.md", "# 实验记录（experiments）——E# 索引\n\n> 新实验正文落所属阶段文件夹的 `execution.md`，此处只登一行索引。\n> **动测量前先答\"测量三问\"**（`.agents/skills/codinghub-discipline/`）。\n\n| E# | 标题 | 所属 T | 正文位置 |\n|---|---|---|---|\n"),
    ("research.md", "# 调研记录（research）——R# 索引\n\n> 新调研正文落所属阶段文件夹的 `execution.md`，此处一行索引。\n\n| R# | 标题 | 所属 T | 正文位置 |\n|---|---|---|---|\n"),
];

/// JS `TOOLBOX_SCRIPT_FILES` (known toolbox scripts relative to `scripts/`).
///
/// C1473 / C1507: retired names (`read.mjs`, `who.mjs`,
/// `watchdog-start.mjs`, `watchdog-stop.mjs`, and the 4A cluster
/// `send.mjs`, `mail-admin.mjs`, `courier.mjs`, `revive.mjs`,
/// `watchdog.mjs`, `rotate-config.mjs`, `rotate.mjs`) deliberately
/// stay listed here — this constant is the known-toolbox registry
/// (unioned with a live walk of the toolbox `scripts/` dir) used to
/// recognise and prune legacy copies in existing projects and to
/// clean stale per-file `.gitignore` entries. Actual copying walks
/// the live toolbox dir, so deleted files are never copied; removing
/// a name here would instead strand its legacy copies in old
/// projects. Keep in sync with `initializer/src/scaffold.mjs`.
pub const TOOLBOX_SCRIPT_FILES: &[&str] = &[
    "send.mjs",
    "protocol.mjs",
    "mail.mjs",
    "mail-admin.mjs",
    "courier.mjs",
    "input-row.mjs",
    "revive.mjs",
    "hc.mjs",
    "pty-lock.mjs",
    "engines.json",
    "engines.mjs",
    "registry.mjs",
    "roster.mjs",
    "read.mjs",
    "who.mjs",
    "watchdog.mjs",
    "watchdog-start.mjs",
    "watchdog-stop.mjs",
    "rotate-config.mjs",
    "rotate.mjs",
    "seat-env.mjs",
    "README.md",
];

/// JS `GITIGNORE_ENTRIES_BASE`.
pub const GITIGNORE_ENTRIES_BASE: &[&str] = &[
    "/AGENTS.md",
    "/CLAUDE.md",
    "/ledger/",
    "/work/",
    "/.agents/",
    "/.ovis/",
    "/ref/",
    "/download/",
    "/tmp/",
    "/release/",
];

/// JS `GITIGNORE_ENTRIES` (base plus `/scripts/`).
pub const GITIGNORE_ENTRIES: &[&str] = &[
    "/AGENTS.md",
    "/CLAUDE.md",
    "/ledger/",
    "/work/",
    "/.agents/",
    "/.ovis/",
    "/ref/",
    "/download/",
    "/tmp/",
    "/release/",
    "/scripts/",
];

// JS `TOOLBOX_ONLY_SCRIPT_FILES`: host-level shims/hooks that never
// enter M-mode projects. C1473 retired `auth-cli.mjs` /
// `health-probe.mjs` (replaced by Rust `codinghub auth` /
// `codinghub health-probe`); keep this list in sync with
// `initializer/src/scaffold.mjs`.
const TOOLBOX_ONLY_SCRIPT_FILES: &[&str] = &["agy-shim.sh", "agent-shim.sh", "claude-statusline-hook.sh"];

// ---------------------------------------------------------------------------
// External seats (JS lines 191-252)

/// One normalised external seat (JS `collectNormalizedExternalSeats` row).
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedExternalSeat {
    /// Owning plugin source (`__top__` for top-level rows).
    pub source: String,
    /// Seat name (trimmed, may be empty for anonymous rows).
    pub name: String,
    /// Lower-cased position.
    pub position: String,
    /// Original row JSON value.
    pub raw: Value,
}

/// JS `countExternalPositions` return value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExternalPositionCounts {
    /// External `architect` seats.
    pub architect: usize,
    /// External `verifier` seats.
    pub verifier: usize,
}

fn js_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| if v.is_null() { String::new() } else { js_string(Some(v)) })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

fn first_non_null_string(obj: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(v) = obj.get(*k)
            && !v.is_null() {
                return js_string(Some(v));
            }
    }
    String::new()
}

/// JS `collectNormalizedExternalSeats(input)`. `input` is the JSON-like
/// `{externalPlugins, externalSeats}` object (or a bare plugins array);
/// `None`/null/other yields no seats.
pub fn collect_normalized_external_seats(input: Option<&Value>) -> Vec<NormalizedExternalSeat> {
    let Some(input) = input else {
        return Vec::new();
    };
    let mut plugins: Vec<Value> = Vec::new();
    let mut top_seats: Vec<Value> = Vec::new();
    if let Some(arr) = input.as_array() {
        plugins = arr.clone();
    } else if input.is_object() {
        if let Some(arr) = input.get("externalPlugins").and_then(Value::as_array) {
            plugins = arr.clone();
        }
        if let Some(arr) = input.get("externalSeats").and_then(Value::as_array) {
            top_seats = arr.clone();
        }
    } else {
        return Vec::new();
    }

    let mut out: Vec<NormalizedExternalSeat> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut anon_seq = 0usize;
    let add_row = |source: &str, row: &Value, out: &mut Vec<NormalizedExternalSeat>, seen: &mut HashSet<String>, anon_seq: &mut usize| {
        if !row.is_object() {
            return;
        }
        if row.get("enabled") == Some(&Value::Bool(false)) {
            return;
        }
        let name = first_non_null_string(row, &["name", "id"]).trim().to_string();
        let position = first_non_null_string(row, &["position", "role"])
            .trim()
            .to_lowercase();
        let key = if !name.is_empty() {
            format!("{source}\0{name}\0{position}")
        } else {
            *anon_seq += 1;
            format!("{source}\0\0{position}\0#{}", *anon_seq)
        };
        if seen.contains(&key) {
            return;
        }
        seen.insert(key);
        out.push(NormalizedExternalSeat {
            source: source.to_string(),
            name,
            position,
            raw: row.clone(),
        });
    };

    let mut disabled_plugins: HashSet<String> = HashSet::new();
    for item in &plugins {
        if !item.is_object() {
            continue;
        }
        if item.get("enabled") == Some(&Value::Bool(false)) {
            let disabled_name =
                first_non_null_string(item, &["pluginName", "name", "plugin"])
                    .trim()
                    .to_string();
            if !disabled_name.is_empty() {
                disabled_plugins.insert(disabled_name);
            }
            continue;
        }
        let source_raw =
            first_non_null_string(item, &["pluginName", "name", "plugin"]);
        let source_trim = source_raw.trim();
        let source = if source_trim.is_empty() {
            "__top__"
        } else {
            source_trim
        };
        if let Some(seats) = item.get("seats").and_then(Value::as_array) {
            for row in seats {
                add_row(source, row, &mut out, &mut seen, &mut anon_seq);
            }
        }
        if let Some(seats) = item.get("externalSeats").and_then(Value::as_array) {
            for row in seats {
                add_row(source, row, &mut out, &mut seen, &mut anon_seq);
            }
        }
    }
    for row in &top_seats {
        if !row.is_object() {
            continue;
        }
        if row.get("enabled") == Some(&Value::Bool(false)) {
            continue;
        }
        let plugin_name = first_non_null_string(row, &["pluginName", "plugin"])
            .trim()
            .to_string();
        if !plugin_name.is_empty() && disabled_plugins.contains(&plugin_name) {
            continue;
        }
        let source = if plugin_name.is_empty() {
            "__top__"
        } else {
            plugin_name.as_str()
        };
        add_row(source, row, &mut out, &mut seen, &mut anon_seq);
    }
    out
}

/// JS `countExternalPositions(externalInput)`.
pub fn count_external_positions(input: Option<&Value>) -> ExternalPositionCounts {
    let mut counts = ExternalPositionCounts::default();
    for seat in collect_normalized_external_seats(input) {
        if seat.position == "architect" {
            counts.architect += 1;
        } else if seat.position == "verifier" {
            counts.verifier += 1;
        }
    }
    counts
}

/// JS `resolveAndValidateVerifierMode(rows, rawVerifierMode, externalInput)`.
pub fn resolve_and_validate_verifier_mode(
    members: &[RosterMember],
    raw_verifier_mode: Option<&str>,
    external_input: Option<&Value>,
) -> anyhow::Result<String> {
    let count_pos = |members: &[RosterMember], pos: &str| -> usize {
        members
            .iter()
            .filter(|r| {
                let p = crate::roster::member_position(r);
                p.trim().to_lowercase() == pos
            })
            .count()
    };
    let local_architects = count_pos(members, "architect");
    let local_verifiers = count_pos(members, "verifier");
    let ext = count_external_positions(external_input);
    let total_architects = local_architects + ext.architect;
    let total_verifiers = local_verifiers + ext.verifier;
    let has_explicit = raw_verifier_mode
        .is_some_and(|v| !v.trim().is_empty());
    let vm: String = if has_explicit {
        let raw = raw_verifier_mode.unwrap_or_default();
        let norm = raw.trim().to_lowercase();
        if !crate::roster::VALID_VERIFIER_MODES.contains(&norm.as_str()) {
            anyhow::bail!(
                "非法 verifier_mode: {raw}（仅支持 standalone / leader / architect）"
            );
        }
        norm
    } else if total_verifiers > 0 {
        "standalone".to_string()
    } else {
        "leader".to_string()
    };
    if total_architects > 1 {
        anyhow::bail!("全局团队内 architect 最多 1 位（本地与外部插件不能重复配置）");
    }
    if total_verifiers > 1 {
        anyhow::bail!("全局团队内 verifier 最多 1 位（本地与外部插件不能重复配置）");
    }
    if vm == "standalone" && total_verifiers != 1 {
        anyhow::bail!(
            "verifier_mode 为 standalone 时，全局成员（含外部插件）必须恰包含 1 位 verifier 席位"
        );
    }
    if vm == "leader" && total_verifiers > 0 {
        anyhow::bail!(
            "verifier_mode 为 leader 时，本地与外部插件均不得包含独立 verifier 席位"
        );
    }
    if vm == "architect" {
        if total_verifiers > 0 {
            anyhow::bail!(
                "verifier_mode 为 architect 时，本地与外部插件均不得包含独立 verifier 席位"
            );
        }
        if total_architects != 1 {
            anyhow::bail!(
                "verifier_mode 为 architect 时，全局成员（含外部插件）必须包含 1 位独立 architect 席位"
            );
        }
    }
    Ok(vm)
}

/// JS `validateUnifiedMemberList` (returns the resolved verifier mode;
/// the validated member list itself is the caller's input).
pub fn validate_unified_members(
    members: &[RosterMember],
    verifier_mode: Option<&str>,
    external_input: Option<&Value>,
) -> anyhow::Result<String> {
    if members.is_empty() {
        anyhow::bail!("members 不能为空");
    }
    let allowed = ["leader", "architect", "supervisor", "verifier"];
    struct Row {
        name: String,
        position: String,
        id: String,
        runtime: String,
    }
    let rows: Vec<Row> = members
        .iter()
        .map(|m| Row {
            name: crate::roster::member_name(m).trim().to_string(),
            position: crate::roster::member_position(m).trim().to_string(),
            id: m.hc_term.clone().unwrap_or_default().trim().to_string(),
            runtime: normalize_seat_runtime(&m.runtime),
        })
        .collect();
    let mut seen_names: HashSet<String> = HashSet::new();
    for r in &rows {
        if !allowed.contains(&r.position.as_str()) {
            let shown = if r.position.is_empty() {
                "(空)".to_string()
            } else {
                r.position.clone()
            };
            anyhow::bail!("统一项目不支持角色 {shown}");
        }
        if r.name.is_empty() || !is_valid_subcli_name_pattern(&r.name) {
            let shown = if r.name.is_empty() {
                "(空)".to_string()
            } else {
                r.name.clone()
            };
            anyhow::bail!(
                "席位代号不合法：{shown}（须以小写字母开头，仅含小写字母/数字/_/-，最长 32 位）"
            );
        }
        if crate::roster::SUBCLI_RESERVED_NAMES.contains(&r.name.as_str()) {
            anyhow::bail!("席位代号 \"{}\" 为系统保留词", r.name);
        }
        if seen_names.contains(&r.name) {
            anyhow::bail!("席位代号不能重复：{}", r.name);
        }
        seen_names.insert(r.name.clone());
        if is_local_runtime(&r.runtime) && (r.id.is_empty() || r.id == "—") {
            let shown = if !r.name.is_empty() { &r.name } else { &r.position };
            anyhow::bail!("缺少 {shown} 的 hc 终端名");
        }
    }
    if rows.iter().filter(|r| r.position == "leader").count() != 1 {
        anyhow::bail!("统一项目必须包含恰 1 位 leader");
    }
    if rows.iter().filter(|r| r.position == "architect").count() > 1 {
        anyhow::bail!("architect 最多 1 位");
    }
    if rows
        .iter()
        .filter(|r| r.position == "supervisor")
        .count()
        > SUPERVISOR_SLOT_NAMES.len()
    {
        anyhow::bail!("supervisor 最多 3 位（超过 3 位建议引入独立架构师角色）");
    }
    if rows.iter().filter(|r| r.position == "verifier").count() > 1 {
        anyhow::bail!("verifier 最多 1 位");
    }
    let vm = resolve_and_validate_verifier_mode(members, verifier_mode, external_input)?;
    let mut seen_terms: IndexMap<String, String> = IndexMap::new();
    for r in &rows {
        if !is_local_runtime(&r.runtime) && (r.id.is_empty() || r.id == "—") {
            continue;
        }
        if let Some(prev) = seen_terms.get(&r.id) {
            anyhow::bail!(
                "角色 {prev} 与 {} 不能绑定同一 hc 终端 \"{}\"",
                r.name,
                r.id
            );
        }
        seen_terms.insert(r.id.clone(), r.name.clone());
    }
    Ok(vm)
}

// ---------------------------------------------------------------------------
// Toolbox script inventory / .gitignore guard (JS lines 360-749)

fn is_excluded_toolbox_script_name(name: &str) -> bool {
    if TOOLBOX_ONLY_SCRIPT_FILES.contains(&name) {
        return true;
    }
    // /\.bak([.-]|$)/
    let mut from = 0usize;
    while let Some(rel) = name[from..].find(".bak") {
        let at = from + rel;
        let after = at + 4;
        if after >= name.len()
            || matches!(name.as_bytes().get(after), Some(b'.') | Some(b'-'))
        {
            return true;
        }
        from = at + 1;
    }
    false
}

fn normalize_rel_script_path(entry: &str) -> String {
    let s = entry.trim().replace('\\', "/");
    if s.is_empty() || s == "/scripts" || s == "scripts" || s == "/scripts/" || s == "scripts/" {
        return String::new();
    }
    let s = if let Some(rest) = s.strip_prefix("/scripts/") {
        rest.to_string()
    } else if let Some(rest) = s.strip_prefix("scripts/") {
        rest.to_string()
    } else {
        s
    };
    s.trim_matches('/').to_string()
}

fn entry_file_type(ent: &std::fs::DirEntry) -> Option<std::fs::FileType> {
    ent.file_type().ok()
}

fn is_directory_entry(full: &Path, ent: &std::fs::DirEntry) -> bool {
    match entry_file_type(ent) {
        Some(ft) if ft.is_dir() => true,
        Some(ft) if ft.is_symlink() => {
            std::fs::metadata(full).map(|m| m.is_dir()).unwrap_or(false)
        }
        _ => false,
    }
}

fn is_file_entry(full: &Path, ent: &std::fs::DirEntry) -> bool {
    match entry_file_type(ent) {
        Some(ft) if ft.is_file() => true,
        Some(ft) if ft.is_symlink() => {
            std::fs::metadata(full).map(|m| m.is_file()).unwrap_or(false)
        }
        _ => false,
    }
}

fn walk_toolbox_script_files(scripts_src: &Path, prefix: &str, out: &mut Vec<String>) {
    if !scripts_src.exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(scripts_src) else {
        return;
    };
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        if is_excluded_toolbox_script_name(&name) {
            continue;
        }
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let full = ent.path();
        if is_directory_entry(&full, &ent) {
            walk_toolbox_script_files(&full, &rel, out);
        } else if is_file_entry(&full, &ent) {
            out.push(rel);
        }
    }
}

/// JS `listToolboxScriptEntries(scriptsSrc)`: recursive `/scripts/<rel>`
/// entries, sorted. Unreadable/missing trees yield `[]` (JS catches).
pub fn list_toolbox_script_entries(scripts_src: &Path) -> Vec<String> {
    if !scripts_src.exists() {
        return Vec::new();
    }
    let mut rels = Vec::new();
    walk_toolbox_script_files(scripts_src, "", &mut rels);
    let mut entries: Vec<String> = rels.iter().map(|r| format!("/scripts/{r}")).collect();
    entries.sort();
    entries
}

fn collect_known_dirs(files: &HashSet<String>) -> HashSet<String> {
    let mut dirs = HashSet::new();
    for rel in files {
        let parts: Vec<&str> = rel.split('/').collect();
        for i in 1..parts.len() {
            dirs.insert(parts[..i].join("/"));
        }
    }
    dirs
}

fn collect_known_toolbox_scripts(scripts_src: &Path) -> (HashSet<String>, HashSet<String>) {
    let mut files: HashSet<String> = HashSet::new();
    let mut walked = Vec::new();
    walk_toolbox_script_files(scripts_src, "", &mut walked);
    for rel in TOOLBOX_SCRIPT_FILES.iter().copied().chain(walked.iter().map(String::as_str)) {
        let normalized = normalize_rel_script_path(rel);
        if !normalized.is_empty() {
            files.insert(normalized);
        }
    }
    let dirs = collect_known_dirs(&files);
    (files, dirs)
}

fn posix_dirname(p: &str) -> String {
    match p.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(i) => p[..i].to_string(),
    }
}

fn posix_basename(p: &str) -> String {
    match p.rfind('/') {
        None => p.to_string(),
        Some(i) => p[i + 1..].to_string(),
    }
}

fn is_toolbox_backup_for_base(name: &str, base: &str) -> bool {
    name == format!("{base}.bak")
        || name.starts_with(&format!("{base}.bak-"))
        || name.starts_with(&format!("{base}.bak."))
}

fn is_known_toolbox_script_rel(rel: &str, known: &HashSet<String>) -> bool {
    let target = normalize_rel_script_path(rel);
    if target.is_empty() {
        return false;
    }
    if known.contains(&target) {
        return true;
    }
    let target_dir_raw = posix_dirname(&target);
    let target_dir = if target_dir_raw == "." { "" } else { &target_dir_raw };
    let target_base = posix_basename(&target);
    for known_rel in known {
        let known_dir_raw = posix_dirname(known_rel);
        let known_dir = if known_dir_raw == "." {
            ""
        } else {
            &known_dir_raw
        };
        if known_dir != target_dir {
            continue;
        }
        if is_toolbox_backup_for_base(&target_base, &posix_basename(known_rel)) {
            return true;
        }
    }
    false
}

fn build_toolbox_script_stale_rules(
    known_files: &HashSet<String>,
    known_dirs: &HashSet<String>,
) -> HashSet<String> {
    let mut rules: HashSet<String> = ["/scripts/", "scripts/", "/scripts", "scripts"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for rel in known_files {
        rules.insert(format!("/scripts/{rel}"));
        rules.insert(format!("scripts/{rel}"));
    }
    for dir in known_dirs {
        rules.insert(format!("/scripts/{dir}/"));
        rules.insert(format!("scripts/{dir}/"));
        rules.insert(format!("/scripts/{dir}"));
        rules.insert(format!("scripts/{dir}"));
    }
    rules
}

/// JS `hasForeignScripts(targetDir, knownRelFiles)`. `scripts_src` is the
/// toolbox `scripts/` dir used for the live inventory (JS default);
/// pass an empty/missing path to use only the baked-in list.
pub fn has_foreign_scripts(
    target_dir: &Path,
    known_rel_files: &[String],
    scripts_src: &Path,
) -> bool {
    let sdir = target_dir.join("scripts");
    if !sdir.exists() {
        return false;
    }
    let mut known_files: HashSet<String> = HashSet::new();
    for rel in TOOLBOX_SCRIPT_FILES {
        let n = normalize_rel_script_path(rel);
        if !n.is_empty() {
            known_files.insert(n);
        }
    }
    for entry in list_toolbox_script_entries(scripts_src) {
        let n = normalize_rel_script_path(&entry);
        if !n.is_empty() {
            known_files.insert(n);
        }
    }
    for rel in known_rel_files {
        let n = normalize_rel_script_path(rel);
        if !n.is_empty() {
            known_files.insert(n);
        }
    }
    let known_dirs = collect_known_dirs(&known_files);
    fn walk(dir: &Path, prefix: &str, known_files: &HashSet<String>, known_dirs: &HashSet<String>) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let full = ent.path();
            if is_directory_entry(&full, &ent) {
                if !known_dirs.contains(&rel) {
                    return true;
                }
                if walk(&full, &rel, known_files, known_dirs) {
                    return true;
                }
            } else if !known_files.contains(&rel) {
                return true;
            }
        }
        false
    }
    walk(&sdir, "", &known_files, &known_dirs)
}

fn has_known_toolbox_scripts(target_dir: &Path, scripts_src: &Path) -> bool {
    let sdir = target_dir.join("scripts");
    if !sdir.exists() {
        return false;
    }
    let (known_files, _) = collect_known_toolbox_scripts(scripts_src);
    fn walk(dir: &Path, prefix: &str, known: &HashSet<String>) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let ft_is_dir = ent
                .file_type()
                .map(|ft| ft.is_dir())
                .unwrap_or(false);
            if ft_is_dir {
                if walk(&ent.path(), &rel, known) {
                    return true;
                }
            } else if is_known_toolbox_script_rel(&rel, known) {
                return true;
            }
        }
        false
    }
    walk(&sdir, "", &known_files)
}

/// Result of [`ensure_target_gitignore`] (JS `syncIgnoreFile` + exclude).
#[derive(Debug, Clone, PartialEq)]
pub struct GitignoreResult {
    /// Whether `.gitignore` or `.git/info/exclude` changed.
    pub updated: bool,
    /// Entries added to `.gitignore`.
    pub added: Vec<String>,
    /// Stale entries removed from `.gitignore`.
    pub removed: Vec<String>,
    /// `.gitignore` path.
    pub path: PathBuf,
}

fn sync_ignore_file(
    file_path: &Path,
    entries: &[String],
    stale_dir_rules: &HashSet<String>,
) -> anyhow::Result<GitignoreResult> {
    let existing_text = match std::fs::read_to_string(file_path) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let mut removed: Vec<String> = Vec::new();
    let mut pruned_text = existing_text.clone();
    if !stale_dir_rules.is_empty() && !existing_text.is_empty() {
        let normalized = existing_text.replace("\r\n", "\n");
        let ends_with_newline = normalized.ends_with('\n');
        let mut raw_lines: Vec<String> =
            normalized.split('\n').map(|s| s.to_string()).collect();
        if ends_with_newline {
            raw_lines.pop();
        }
        let mut kept: Vec<String> = Vec::new();
        for line in raw_lines {
            let trimmed = line.trim().to_string();
            if stale_dir_rules.contains(&trimmed) {
                removed.push(trimmed);
            } else {
                kept.push(line);
            }
        }
        if !removed.is_empty() {
            pruned_text = if kept.is_empty() {
                String::new()
            } else {
                format!("{}\n", kept.join("\n"))
            };
        }
    }
    let existing_lines: HashSet<String> = pruned_text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let missing: Vec<String> = entries
        .iter()
        .filter(|entry| {
            let bare = entry.strip_prefix('/').unwrap_or(entry.as_str());
            let no_slash = bare.strip_suffix('/').unwrap_or(bare);
            !existing_lines.contains(entry.as_str())
                && !existing_lines.contains(bare)
                && !existing_lines.contains(&format!("/{no_slash}"))
                && !existing_lines.contains(no_slash)
        })
        .cloned()
        .collect();
    if removed.is_empty() && missing.is_empty() {
        return Ok(GitignoreResult {
            updated: false,
            added: Vec::new(),
            removed,
            path: file_path.to_path_buf(),
        });
    }
    if missing.is_empty() {
        std::fs::write(file_path, &pruned_text)?;
        return Ok(GitignoreResult {
            updated: true,
            added: Vec::new(),
            removed,
            path: file_path.to_path_buf(),
        });
    }
    let sep = if !pruned_text.is_empty() && !pruned_text.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    let has_header = existing_lines
        .contains("# codinghub local collaboration workbench (do not commit to business branches)")
        || existing_lines
            .contains("# multi_cli local collaboration workbench (do not commit to business branches)");
    let block_header = if has_header {
        String::new()
    } else {
        format!(
            "{}# codinghub local collaboration workbench (do not commit to business branches)\n",
            if pruned_text.trim().is_empty() { "" } else { "\n" }
        )
    };
    std::fs::write(
        file_path,
        format!("{pruned_text}{sep}{block_header}{}\n", missing.join("\n")),
    )?;
    Ok(GitignoreResult {
        updated: true,
        added: missing,
        removed,
        path: file_path.to_path_buf(),
    })
}

/// JS `detectProjectMode(targetDir)` (`M` when no/invalid roster mode).
pub fn detect_project_mode(target_dir: &Path) -> String {
    let rp = target_dir.join("ledger").join("roster.md");
    if !rp.exists() {
        return "M".to_string();
    }
    match std::fs::read_to_string(&rp) {
        Ok(text) => {
            let m = parse_roster_text(&text).mode;
            match m {
                Some(v) if !v.is_empty() => v,
                _ => "M".to_string(),
            }
        }
        Err(_) => "M".to_string(),
    }
}

/// Options for [`ensure_target_gitignore`] (JS `opts`).
#[derive(Debug, Clone, Default)]
pub struct EnsureGitignoreOptions {
    /// Project mode (`S`/`M`); detected when absent/empty.
    pub mode: Option<String>,
    /// Toolbox `scripts/` dir for the live known-file inventory.
    pub scripts_src: Option<PathBuf>,
    /// Explicit per-file script ignore entries (JS `scriptIgnoreEntries`).
    pub script_ignore_entries: Option<Vec<String>>,
    /// JS `prunedScripts`: never (re)add script ignores, clean stale ones.
    pub pruned_scripts: bool,
}

/// JS `ensureTargetGitignore(targetDir, opts)`.
pub fn ensure_target_gitignore(
    target_dir: &Path,
    opts: &EnsureGitignoreOptions,
) -> anyhow::Result<GitignoreResult> {
    let mode = match &opts.mode {
        Some(m) if !m.is_empty() => m.clone(),
        _ => detect_project_mode(target_dir),
    };
    let scripts_src = opts
        .scripts_src
        .clone()
        .unwrap_or_default();
    let (known_files, known_dirs) = collect_known_toolbox_scripts(&scripts_src);
    let entries: Vec<String>;
    let mut stale_dir_rules: HashSet<String> = HashSet::new();
    if mode == "M" {
        let explicit_entries: Vec<String> = opts
            .script_ignore_entries
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty())
            .collect();
        let pruned = opts.pruned_scripts;
        let has_toolbox_scripts =
            !pruned && has_known_toolbox_scripts(target_dir, &scripts_src);
        if !pruned && (!explicit_entries.is_empty() || has_toolbox_scripts) {
            let raw_entries: Vec<String> = if !explicit_entries.is_empty() {
                explicit_entries.clone()
            } else {
                let mut v: Vec<String> =
                    TOOLBOX_SCRIPT_FILES.iter().map(|s| s.to_string()).collect();
                v.extend(list_toolbox_script_entries(&scripts_src));
                v
            };
            let mut per_file: Vec<String> = Vec::new();
            for e in &raw_entries {
                let cleaned = e.trim().replace('\\', "/");
                if cleaned.is_empty() || cleaned.ends_with('/') {
                    continue;
                }
                let rel = normalize_rel_script_path(&cleaned);
                if !rel.is_empty() {
                    per_file.push(format!("/scripts/{rel}"));
                }
            }
            per_file.sort();
            per_file.dedup();
            if has_foreign_scripts(target_dir, &per_file, &scripts_src) {
                let mut all: Vec<String> = GITIGNORE_ENTRIES_BASE
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                for e in &per_file {
                    if !all.contains(e) {
                        all.push(e.clone());
                    }
                }
                entries = all;
                stale_dir_rules
                    .extend(["/scripts/", "scripts/", "/scripts", "scripts"].iter().map(|s| s.to_string()));
                for entry in &per_file {
                    let rel = normalize_rel_script_path(entry);
                    let parts: Vec<&str> = rel.split('/').collect();
                    for i in 1..parts.len() {
                        let sub = parts[..i].join("/");
                        stale_dir_rules.insert(format!("/scripts/{sub}/"));
                        stale_dir_rules.insert(format!("scripts/{sub}/"));
                        stale_dir_rules.insert(format!("/scripts/{sub}"));
                        stale_dir_rules.insert(format!("scripts/{sub}"));
                    }
                }
            } else {
                entries = GITIGNORE_ENTRIES.iter().map(|s| s.to_string()).collect();
            }
        } else {
            entries = GITIGNORE_ENTRIES_BASE.iter().map(|s| s.to_string()).collect();
            stale_dir_rules = build_toolbox_script_stale_rules(&known_files, &known_dirs);
        }
    } else {
        entries = GITIGNORE_ENTRIES_BASE.iter().map(|s| s.to_string()).collect();
    }
    let res = sync_ignore_file(&target_dir.join(".gitignore"), &entries, &stale_dir_rules)?;
    let git_info_exclude = target_dir.join(".git").join("info").join("exclude");
    let mut exclude_updated = false;
    if git_info_exclude
        .parent()
        .is_some_and(|p| p.exists())
        && let Ok(ex) = sync_ignore_file(&git_info_exclude, &entries, &stale_dir_rules) {
            exclude_updated = ex.updated;
        }
    Ok(GitignoreResult {
        updated: res.updated || exclude_updated,
        added: res.added,
        removed: res.removed,
        path: res.path,
    })
}

/// JS `pruneLegacyScripts` result.
#[derive(Debug, Clone, PartialEq)]
pub struct PruneResult {
    /// Whether a root `scripts/` dir existed.
    pub existed: bool,
    /// Removed known-toolbox rel paths (sorted).
    pub removed_files: Vec<String>,
    /// Kept foreign rel paths (sorted).
    pub kept_foreign_files: Vec<String>,
    /// Whether the now-empty `scripts/` dir itself was removed.
    pub removed_dir: bool,
}

/// JS `pruneLegacyScripts(targetDir, {scriptsSrc})`: delete only known
/// toolbox scripts (incl. `.bak*` backups) under `<target>/scripts/`;
/// foreign/business files are always kept, and the directory is removed
/// only when completely empty. `scripts_src=None` uses only the baked-in
/// known list (scaffold entry points pass the real toolbox dir).
pub fn prune_legacy_scripts(
    target_dir: &Path,
    scripts_src: Option<&Path>,
) -> anyhow::Result<PruneResult> {
    assert_writable_root(target_dir, "scaffold", None, None)
        .map_err(anyhow::Error::msg)?;
    let empty_src = PathBuf::new();
    let scripts_src_path = scripts_src.unwrap_or(&empty_src);
    let sdir = target_dir.join("scripts");
    if !sdir.exists() {
        ensure_target_gitignore(
            target_dir,
            &EnsureGitignoreOptions {
                mode: Some("M".to_string()),
                scripts_src: Some(scripts_src_path.to_path_buf()),
                script_ignore_entries: None,
                pruned_scripts: true,
            },
        )?;
        return Ok(PruneResult {
            existed: false,
            removed_files: Vec::new(),
            kept_foreign_files: Vec::new(),
            removed_dir: false,
        });
    }
    let (known_files, known_dirs) = collect_known_toolbox_scripts(scripts_src_path);
    let mut removed_files: Vec<String> = Vec::new();
    let mut kept_foreign_files: Vec<String> = Vec::new();
    let mut sub_dirs: Vec<(PathBuf, String)> = Vec::new();
    fn walk(
        dir: &Path,
        prefix: &str,
        known_files: &HashSet<String>,
        removed: &mut Vec<String>,
        kept: &mut Vec<String>,
        sub_dirs: &mut Vec<(PathBuf, String)>,
    ) -> anyhow::Result<()> {
        let entries = std::fs::read_dir(dir)?;
        for ent in entries {
            let ent = ent?;
            let name = ent.file_name().to_string_lossy().to_string();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let full = ent.path();
            let is_dir = ent.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
            if is_dir {
                walk(&full, &rel, known_files, removed, kept, sub_dirs)?;
                sub_dirs.push((full, rel));
            } else if is_known_toolbox_script_rel(&rel, known_files) {
                std::fs::remove_file(&full)?;
                removed.push(rel);
            } else {
                kept.push(rel);
            }
        }
        Ok(())
    }
    walk(
        &sdir,
        "",
        &known_files,
        &mut removed_files,
        &mut kept_foreign_files,
        &mut sub_dirs,
    )?;
    for (abs, rel) in &sub_dirs {
        if !known_dirs.contains(rel) {
            continue;
        }
        if let Ok(mut rd) = std::fs::read_dir(abs)
            && rd.next().is_none() {
                let _ = std::fs::remove_dir(abs);
            }
    }
    let mut removed_dir = false;
    let mut rd = std::fs::read_dir(&sdir)?;
    if rd.next().is_none() {
        std::fs::remove_dir(&sdir)?;
        removed_dir = true;
    }
    ensure_target_gitignore(
        target_dir,
        &EnsureGitignoreOptions {
            mode: Some("M".to_string()),
            scripts_src: Some(scripts_src_path.to_path_buf()),
            script_ignore_entries: None,
            pruned_scripts: true,
        },
    )?;
    removed_files.sort();
    kept_foreign_files.sort();
    Ok(PruneResult {
        existed: true,
        removed_files,
        kept_foreign_files,
        removed_dir,
    })
}

// ---------------------------------------------------------------------------
// SHA-1 (JS backupPreExistingDocIfNeeded uses crypto.createHash('sha1'))
// and pre-existing document backup

/// Hex SHA-1 of `input` (pure implementation; the allowed dependency set
/// has `sha2` but the JS backup directory name is the first 8 hex chars
/// of a SHA-1 over the target path string, so byte parity needs SHA-1).
pub fn sha1_hex(input: &str) -> String {
    let mut msg: Vec<u8> = input.as_bytes().to_vec();
    let bit_len = (msg.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    for chunk in msg.chunks_exact(64) {
        let mut w: [u32; 80] = [0; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k): (u32, u32) = if i < 20 {
                ((b & c) | ((!b) & d), 0x5A82_7999)
            } else if i < 40 {
                (b ^ c ^ d, 0x6ED9_EBA1)
            } else if i < 60 {
                ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC)
            } else {
                (b ^ c ^ d, 0xCA62_C1D6)
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = String::with_capacity(40);
    for v in h {
        out.push_str(&format!("{v:08x}"));
    }
    out
}

fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn now_time_str() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn now_backup_ts() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
        .chars()
        .map(|c| if c == ':' || c == '.' { '-' } else { c })
        .collect()
}

fn backup_pre_existing_doc_if_needed(
    target_dir: &Path,
    rel_path: &str,
    backup_dir_override: Option<&Path>,
) -> Option<PathBuf> {
    let full = target_dir.join(rel_path);
    if !full.exists() {
        return None;
    }
    let raw = std::fs::read(&full).ok()?;
    let txt = String::from_utf8_lossy(&raw);
    if txt.contains("codinghub") || txt.contains("multi_cli") || txt.contains("@AGENTS.md") {
        return None;
    }
    let base_raw = target_dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let slug_full: String = base_raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let slug: String = if slug_full.is_empty() {
        "project".to_string()
    } else {
        slug_full.chars().take(40).collect()
    };
    let hash8: String = sha1_hex(&target_dir.display().to_string())
        .chars()
        .take(8)
        .collect();
    let backup_base: PathBuf = match backup_dir_override
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
    {
        Some(p) => p,
        None => {
            let env_dir = std::env::var("CODINGHUB_BACKUP_DIR")
                .ok()
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    std::env::var("MULTI_CLI_BACKUP_DIR")
                        .ok()
                        .filter(|v| !v.is_empty())
                });
            match env_dir {
                Some(v) => PathBuf::from(v),
                None => homedir()
                    .join(".cache")
                    .join("codinghub")
                    .join("backups"),
            }
        }
    };
    let backup_dir = backup_base.join(format!("{slug}-{hash8}"));
    let ts = now_backup_ts();
    let prefix = format!("{}.pre-init.bak-", posix_basename(rel_path));
    let dst = backup_dir.join(format!("{prefix}{ts}"));
    std::fs::create_dir_all(&backup_dir).ok()?;
    std::fs::copy(&full, &dst).ok()?;
    if let Ok(entries) = std::fs::read_dir(&backup_dir) {
        let mut olds: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|f| f.starts_with(&prefix))
            .collect();
        olds.sort();
        olds.reverse();
        for old in olds.iter().skip(10) {
            let _ = std::fs::remove_file(backup_dir.join(old));
        }
    }
    Some(dst)
}

// ---------------------------------------------------------------------------
// Copy helpers (JS cpSync / copyScriptsClean / cleanupToolboxBackups)

fn copy_recursive(src: &Path, dst: &Path) -> anyhow::Result<()> {
    let meta = src.symlink_metadata()?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if dst.symlink_metadata().is_ok() {
            let dst_meta = dst.symlink_metadata()?;
            if !dst_meta.file_type().is_symlink() && dst_meta.is_dir() {
                // Never recursively delete a pre-existing real directory when copying a symlink (`C1414` #5).
                anyhow::bail!(
                    "refusing to replace existing directory {} with symlink from {}",
                    dst.display(),
                    src.display()
                );
            }
            std::fs::remove_file(dst)?;
        }
        std::os::unix::fs::symlink(&target, dst)?;
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        for ent in std::fs::read_dir(src)? {
            let ent = ent?;
            copy_recursive(&ent.path(), &dst.join(ent.file_name()))?;
        }
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(src, dst)?;
    Ok(())
}

fn cleanup_toolbox_backups_for_files(dst: &Path, rel_files: &[String]) {
    let mut bases_by_dir: IndexMap<PathBuf, HashSet<String>> = IndexMap::new();
    for rel in rel_files {
        let dst_file = dst.join(rel);
        let dir = dst_file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| dst.to_path_buf());
        bases_by_dir
            .entry(dir)
            .or_default()
            .insert(posix_basename(rel));
    }
    for (dir, bases) in &bases_by_dir {
        if !dir.exists() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for ent in entries.flatten() {
            if is_directory_entry(&ent.path(), &ent) {
                continue;
            }
            let name = ent.file_name().to_string_lossy().to_string();
            for base in bases {
                if is_toolbox_backup_for_base(&name, base) {
                    let _ = std::fs::remove_file(ent.path());
                    break;
                }
            }
        }
    }
}

fn copy_scripts_clean(src: &Path, dst: &Path) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    std::fs::create_dir_all(dst)?;
    let mut rel_files = Vec::new();
    walk_toolbox_script_files(src, "", &mut rel_files);
    rel_files.sort();
    for rel in &rel_files {
        let src_file = src.join(rel);
        let dst_file = dst.join(rel);
        if let Some(parent) = dst_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&src_file, &dst_file)
            .with_context(|| format!("copy script {} -> {}", src_file.display(), dst_file.display()))?;
    }
    cleanup_toolbox_backups_for_files(dst, &rel_files);
    let entries: Vec<String> = rel_files.iter().map(|r| format!("/scripts/{r}")).collect();
    Ok((entries, rel_files))
}

fn default_scripts_src(templates_dir: &Path) -> PathBuf {
    templates_dir
        .parent()
        .and_then(|p| p.parent())
        .map(|root| root.join("scripts"))
        .unwrap_or_else(|| templates_dir.join("scripts"))
}

// ---------------------------------------------------------------------------
// New-project plan (JS buildPlan lines 774-824) + apply (1027-1084)

/// Inputs for [`build_plan`] / [`scaffold_project`] (JS `buildPlan` opts
/// with members pre-resolved; no hc probing). `templates_dir` is the
/// `initializer/templates` directory.
#[derive(Debug, Clone)]
pub struct ScaffoldOptions {
    /// Target project directory (`--dir`).
    pub target_dir: PathBuf,
    /// Templates directory (`initializer/templates`).
    pub templates_dir: PathBuf,
    /// Toolbox `scripts/` dir for ignore-inventory; derived from
    /// `templates_dir` (`../../scripts`) when `None`.
    pub scripts_src: Option<PathBuf>,
    /// `mode` (`""`/`"M"` -> M unless legacy S; `S` needs
    /// `legacy_single_agent` for the JS legacy branch shape).
    pub mode: String,
    /// Explicit legacy-S single-agent shape (JS `opts.agent` without
    /// leader/members).
    pub legacy_single_agent: bool,
    /// Resolved members (JS `resolveMembers` output).
    pub members: Vec<RosterMember>,
    /// `fullAccess` (default via [`ScaffoldOptions::new`] is `true`).
    pub full_access: bool,
    /// Explicit `verifierMode`.
    pub verifier_mode: Option<String>,
    /// `## subcli` parameters for the generated roster.
    pub subcli_config: Option<SubcliConfig>,
    /// `## subcli` rows for the generated roster.
    pub subclis: Vec<SubcliRow>,
    /// `## 席位环境` rows for the generated roster.
    pub seat_envs: Vec<SeatEnv>,
    /// External plugins/seats JSON for verifier-mode validation.
    pub external_input: Option<Value>,
    /// Skip watchdog registry registration (JS `skipRegistry`).
    pub skip_registry: bool,
    /// Registry file override (tests must isolate this under a temp dir;
    /// `None` = env/default registry path).
    pub registry_path: Option<PathBuf>,
    /// Pre-init document backup base override (tests isolate under temp).
    pub backup_dir: Option<PathBuf>,
    /// Explicit AGENTS.md source override for derivation.
    pub agents_source: Option<PathBuf>,
}

impl ScaffoldOptions {
    /// Minimal M-mode options (full access on, registry on).
    pub fn new(target_dir: PathBuf, templates_dir: PathBuf) -> Self {
        Self {
            target_dir,
            templates_dir,
            scripts_src: None,
            mode: "M".to_string(),
            legacy_single_agent: false,
            members: Vec::new(),
            full_access: true,
            verifier_mode: None,
            subcli_config: None,
            subclis: Vec::new(),
            seat_envs: Vec::new(),
            external_input: None,
            skip_registry: false,
            registry_path: None,
            backup_dir: None,
            agents_source: None,
        }
    }
    fn scripts_src_effective(&self) -> PathBuf {
        self.scripts_src
            .clone()
            .unwrap_or_else(|| default_scripts_src(&self.templates_dir))
    }
}

/// One planned file (JS `plan.files[]` entries).
#[derive(Debug, Clone, PartialEq)]
pub struct PlanFile {
    /// Destination relative path.
    pub path: String,
    /// Source spec (`generate:*`, `text:*`, `mkdir:repo`,
    /// `gitignore:guard`, or a template filesystem path).
    pub source: String,
    /// Human note (JS `note`).
    pub note: String,
}

/// JS `buildPlan` return value.
#[derive(Debug, Clone)]
pub struct ScaffoldPlan {
    /// Protection gate hit (target already has `ledger/`); JS `unsafe`.
    pub is_unsafe: bool,
    /// Unsafe reason when `is_unsafe`.
    pub reason: Option<String>,
    /// Effective mode (`S`/`M`).
    pub mode: String,
    /// `fullAccess` carried into roster rendering.
    pub full_access: bool,
    /// Resolved verifier mode.
    pub verifier_mode: String,
    /// Resolved members.
    pub members: Vec<RosterMember>,
    /// Planned files in JS order.
    pub files: Vec<PlanFile>,
    /// Templates dir carried for `apply_plan`.
    pub templates_dir: PathBuf,
    /// Effective toolbox scripts dir.
    pub scripts_src: Option<PathBuf>,
    /// Subcli config carried into roster rendering.
    pub subcli_config: Option<SubcliConfig>,
    /// Subcli rows carried into roster rendering.
    pub subclis: Vec<SubcliRow>,
    /// Seat-env rows carried into roster rendering.
    pub seat_envs: Vec<SeatEnv>,
    /// Skip registry registration in `apply_plan`.
    pub skip_registry: bool,
    /// Registry file override.
    pub registry_path: Option<PathBuf>,
    /// Backup base override.
    pub backup_dir: Option<PathBuf>,
    /// Explicit AGENTS.md source override.
    pub agents_source: Option<PathBuf>,
}

/// JS `buildPlan(opts)`. Members arrive resolved; unified validation
/// (JS `validateUnifiedMemberList` + verifier-mode resolution) runs here
/// exactly as in `resolveMembers` for the non-legacy path.
pub fn build_plan(opts: &ScaffoldOptions) -> anyhow::Result<ScaffoldPlan> {
    let target = &opts.target_dir;
    if target.as_os_str().is_empty() {
        anyhow::bail!("缺少 --dir");
    }
    let scripts_src = opts.scripts_src_effective();
    let mut plan = ScaffoldPlan {
        is_unsafe: false,
        reason: None,
        mode: "M".to_string(),
        full_access: opts.full_access,
        verifier_mode: "leader".to_string(),
        members: opts.members.clone(),
        files: Vec::new(),
        templates_dir: opts.templates_dir.clone(),
        scripts_src: Some(scripts_src),
        subcli_config: opts.subcli_config.clone(),
        subclis: opts.subclis.clone(),
        seat_envs: opts.seat_envs.clone(),
        skip_registry: opts.skip_registry,
        registry_path: opts.registry_path.clone(),
        backup_dir: opts.backup_dir.clone(),
        agents_source: opts.agents_source.clone(),
    };
    if target.join("ledger").exists() {
        plan.is_unsafe = true;
        plan.reason = Some(
            "目标已有 ledger/（已初始化项目）——拒绝覆盖。人工处理后再来。".to_string(),
        );
        return Ok(plan);
    }
    let is_legacy_s = opts.mode.eq_ignore_ascii_case("S") && opts.legacy_single_agent;
    let effective_mode = if is_legacy_s { "S" } else { "M" }.to_string();
    let verifier_mode = if is_legacy_s {
        "leader".to_string()
    } else {
        validate_unified_members(
            &opts.members,
            opts.verifier_mode.as_deref(),
            opts.external_input.as_ref(),
        )?
    };

    let tpl = &opts.templates_dir;
    let tpl_str = |rel: &str| tpl.join(rel).display().to_string();
    let mut files: Vec<PlanFile> = Vec::new();
    let mut push = |path: &str, source: &str, note: &str| {
        files.push(PlanFile {
            path: path.to_string(),
            source: source.to_string(),
            note: note.to_string(),
        });
    };
    push("AGENTS.md", "generate:agents-md", "由工具箱契约裁剪生成");
    push("CLAUDE.md", &tpl_str("CLAUDE.md"), "入口指针");
    for (f, _) in LEDGER_HEADERS {
        push(&format!("ledger/{f}"), &format!("text:{f}"), "账本头");
    }
    push("ledger/archive/.keep", "text:", "归档目录");
    push(
        "ledger/roster.md",
        "generate:roster",
        &format!("mode:{effective_mode} + {} 成员锁定", opts.members.len()),
    );
    push(
        "work/stages/_template/contract.md",
        &tpl_str("work/stages/_template/contract.md"),
        "阶段契约模板",
    );
    push(
        "work/stages/_template/execution.md",
        &tpl_str("work/stages/_template/execution.md"),
        "阶段执行模板",
    );
    if !is_legacy_s {
        push(
            "work/stages/_template/submission.md",
            &tpl_str("work/stages/_template/submission.md"),
            "统一架构阶段提交模板",
        );
    }
    push(
        ".agents/skills/codinghub-discipline",
        &tpl_str("skills/codinghub-discipline"),
        "工作纪律 skill（目录复制）",
    );
    push(
        "repo",
        "mkdir:repo",
        "纯净业务本体目录（对外发布所需全部文件与 .git 统一落此）",
    );
    for m in &opts.members {
        let r = if !m.name.is_empty() { &m.name } else { &m.role };
        if r.is_empty() || r == "human" {
            continue;
        }
        push(
            &format!("work/handoffs/{r}/archive/.keep"),
            "text:",
            &format!("会话新生交接区（{r}）归档目录占位"),
        );
    }
    if !is_legacy_s {
        for role in ["leader", "architect", "supervisor", "verifier"] {
            push(
                &format!(".agents/skills/codinghub-{role}"),
                &tpl_str(&format!("m/skills/codinghub-{role}")),
                &format!("协作角色 skill：{role}（D-009 强Leader契约版）"),
            );
        }
        for (dst, src, note) in [
            ("work/coordination/README.md", "m/work/coordination-README.md", "协作共享面说明"),
            ("work/status/README.md", "m/work/status-README.md", "协作共享面说明"),
            ("work/verification/README.md", "m/work/verification-README.md", "协作共享面说明（verifier 报告）"),
            ("work/runtime/gate.py", "m/work/runtime/gate.py", "派单与提交门禁脚本"),
        ] {
            push(dst, &tpl_str(src), note);
        }
    }
    push(
        ".gitignore",
        "gitignore:guard",
        "幂等写入工作台与辅助隔离层 .gitignore 守卫（D-010）",
    );

    plan.mode = effective_mode;
    plan.verifier_mode = verifier_mode;
    plan.files = files;
    Ok(plan)
}

fn ledger_header_for(dst: &Path) -> &'static str {
    let base = dst.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    for &(name, text) in LEDGER_HEADERS {
        if name == base {
            return text;
        }
    }
    ""
}

/// JS `applyPlan(plan, targetDir, opts)`. Returns the `made` path list.
/// The JS seat-env live sync after roster write is intentionally absent
/// (no live probing in this port; supplied seat-env rows are rendered
/// into the roster by `plan.seat_envs`).
pub fn apply_plan(plan: &ScaffoldPlan, target_dir: &Path) -> anyhow::Result<Vec<String>> {
    assert_writable_root(target_dir, "scaffold", None, None)
        .map_err(anyhow::Error::msg)?;
    let mut made: Vec<String> = Vec::new();
    let mut copied_script_entries: Option<Vec<String>> = None;
    let scripts_src = plan
        .scripts_src
        .clone()
        .unwrap_or_else(|| default_scripts_src(&plan.templates_dir));
    for f in &plan.files {
        let dst = target_dir.join(&f.path);
        if f.source == "mkdir:repo" {
            std::fs::create_dir_all(&dst)?;
            made.push(f.path.clone());
            continue;
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if f.source == "generate:agents-md" {
            let _ = backup_pre_existing_doc_if_needed(
                target_dir,
                "AGENTS.md",
                plan.backup_dir.as_deref(),
            );
            let text = match &plan.agents_source {
                Some(src) => derive_agents_md(src)?,
                None => derive_agents_md_for_templates(&plan.templates_dir)?,
            };
            std::fs::write(&dst, text)?;
        } else if f.path == "CLAUDE.md" {
            let _ = backup_pre_existing_doc_if_needed(
                target_dir,
                "CLAUDE.md",
                plan.backup_dir.as_deref(),
            );
            copy_recursive(Path::new(&f.source), &dst)?;
        } else if f.source == "generate:roster" {
            let render_opts = RosterRenderOptions {
                full_access: plan.full_access,
                verifier_mode: Some(plan.verifier_mode.clone()),
                include_runtime_column: false,
                subcli_config: plan.subcli_config.clone(),
                subclis: plan.subclis.clone(),
                seat_envs: plan.seat_envs.clone(),
                home_dir: None,
            };
            let text = roster_md(
                Some(&plan.mode),
                &plan.members,
                &[],
                &render_opts,
            );
            std::fs::write(&dst, text)?;
        } else if f.source == "gitignore:guard" {
            let script_entries = copied_script_entries.clone().or_else(|| {
                plan.files
                    .iter()
                    .find(|x| x.path == "scripts")
                    .map(|x| list_toolbox_script_entries(Path::new(&x.source)))
            });
            ensure_target_gitignore(
                target_dir,
                &EnsureGitignoreOptions {
                    mode: Some(plan.mode.clone()),
                    scripts_src: Some(scripts_src.clone()),
                    script_ignore_entries: script_entries,
                    pruned_scripts: false,
                },
            )?;
        } else if let Some(_rest) = f.source.strip_prefix("text:") {
            std::fs::write(&dst, ledger_header_for(&dst))?;
        } else if f.path == "scripts" {
            let (entries, _) = copy_scripts_clean(Path::new(&f.source), &dst)?;
            copied_script_entries = Some(entries);
        } else {
            copy_recursive(Path::new(&f.source), &dst)?;
            #[cfg(unix)]
            if f.path == "work/runtime/gate.py" {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755))?;
            }
        }
        made.push(f.path.clone());
    }
    if plan.mode != "S" {
        ensure_member_runtime_dirs(target_dir, &plan.members)?;
    }
    if !plan.skip_registry {
        let registry_path = plan
            .registry_path
            .clone()
            .unwrap_or_else(get_watchdog_registry_file);
        register_watchdog_project(target_dir, Some(&plan.mode), &registry_path)?;
    }
    Ok(made)
}

/// JS `ensureMemberRuntimeDirs(targetDir, members)`: idempotently create
/// each non-human member's handoff `.keep` and status file; never
/// overwrites existing files. Returns created relative paths.
pub fn ensure_member_runtime_dirs(
    target_dir: &Path,
    members: &[RosterMember],
) -> anyhow::Result<Vec<String>> {
    assert_writable_root(target_dir, "scaffold", None, None)
        .map_err(anyhow::Error::msg)?;
    let mut created = Vec::new();
    for m in members {
        let name_raw = if !m.name.is_empty() { &m.name } else { &m.role };
        let name = name_raw.trim();
        if name.is_empty() || name == "human" {
            continue;
        }
        let keep_rel = format!("work/handoffs/{name}/archive/.keep");
        let keep_abs = target_dir.join(&keep_rel);
        if !keep_abs.exists() {
            if let Some(parent) = keep_abs.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&keep_abs, "")?;
            created.push(keep_rel);
        }
        let status_rel = format!("work/status/{name}.md");
        let status_abs = target_dir.join(&status_rel);
        if !status_abs.exists() {
            if let Some(parent) = status_abs.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&status_abs, "🟢闲：待派单\n")?;
            created.push(status_rel);
        }
    }
    Ok(created)
}

/// JS `validateTree(targetDir, mode)`.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidateTreeResult {
    /// All expected paths exist and the roster mode matches.
    pub ok: bool,
    /// Missing expected relative paths.
    pub missing: Vec<String>,
    /// `ledger/roster.md` contains `mode: <mode>`.
    pub mode_ok: bool,
}

/// Expected tree for `validateTree` (JS list order).
pub fn validate_tree(target_dir: &Path, mode: &str) -> anyhow::Result<ValidateTreeResult> {
    let mut expect: Vec<String> = [
        "AGENTS.md",
        "CLAUDE.md",
        ".gitignore",
        "repo",
        "ledger/roster.md",
        "ledger/tasks.md",
        "ledger/log.md",
        "ledger/decisions.md",
        "ledger/gotchas.md",
        "ledger/issues.md",
        "ledger/params.md",
        "ledger/experiments.md",
        "ledger/research.md",
        "ledger/archive/.keep",
        "work/stages/_template/contract.md",
        "work/stages/_template/execution.md",
        ".agents/skills/codinghub-discipline/SKILL.md",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if mode == "M" {
        expect.extend(
            [
                "work/stages/_template/submission.md",
                ".agents/skills/codinghub-leader/SKILL.md",
                ".agents/skills/codinghub-architect/SKILL.md",
                ".agents/skills/codinghub-supervisor/SKILL.md",
                ".agents/skills/codinghub-verifier/SKILL.md",
                "work/coordination/README.md",
                "work/status/README.md",
                "work/verification/README.md",
                "work/runtime/gate.py",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
    }
    let missing: Vec<String> = expect
        .iter()
        .filter(|p| !target_dir.join(p).exists())
        .cloned()
        .collect();
    let roster = std::fs::read_to_string(target_dir.join("ledger/roster.md"))?;
    let mode_ok = roster.contains(&format!("mode: {mode}"));
    Ok(ValidateTreeResult {
        ok: missing.is_empty() && mode_ok,
        missing,
        mode_ok,
    })
}

/// Result of [`scaffold_project`] (JS CLI apply + validate summary).
#[derive(Debug, Clone)]
pub struct ScaffoldResult {
    /// Files made by `applyPlan` (empty when unsafe).
    pub made: Vec<String>,
    /// Effective mode.
    pub mode: String,
    /// Resolved verifier mode.
    pub verifier_mode: String,
    /// Post-apply tree validation (`None` when unsafe).
    pub validation: Option<ValidateTreeResult>,
    /// Protection gate hit.
    pub is_unsafe: bool,
    /// Unsafe reason when `is_unsafe`.
    pub reason: Option<String>,
}

/// Convenience: build + apply + validate a new project (JS CLI flow).
pub fn scaffold_project(opts: &ScaffoldOptions) -> anyhow::Result<ScaffoldResult> {
    let plan = build_plan(opts)?;
    if plan.is_unsafe {
        return Ok(ScaffoldResult {
            made: Vec::new(),
            mode: plan.mode.clone(),
            verifier_mode: plan.verifier_mode.clone(),
            validation: None,
            is_unsafe: true,
            reason: plan.reason.clone(),
        });
    }
    std::fs::create_dir_all(&opts.target_dir)?;
    let made = apply_plan(&plan, &opts.target_dir)?;
    let validation = Some(validate_tree(&opts.target_dir, &plan.mode)?);
    Ok(ScaffoldResult {
        made,
        mode: plan.mode.clone(),
        verifier_mode: plan.verifier_mode.clone(),
        validation,
        is_unsafe: false,
        reason: None,
    })
}

// ---------------------------------------------------------------------------
// Sync (JS buildSyncPlan / applySyncPlan lines 872-964)

/// One sync item kind (JS `kind` strings).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncItemKind {
    /// `agents-md`
    AgentsMd,
    /// `file`
    File,
    /// `dir`
    Dir,
    /// `scripts`
    Scripts,
    /// `prune-scripts`
    PruneScripts,
    /// `file_if_missing`
    FileIfMissing,
    /// `gitignore`
    Gitignore,
}

impl SyncItemKind {
    /// JS `kind` string.
    pub fn as_str(self) -> &'static str {
        match self {
            SyncItemKind::AgentsMd => "agents-md",
            SyncItemKind::File => "file",
            SyncItemKind::Dir => "dir",
            SyncItemKind::Scripts => "scripts",
            SyncItemKind::PruneScripts => "prune-scripts",
            SyncItemKind::FileIfMissing => "file_if_missing",
            SyncItemKind::Gitignore => "gitignore",
        }
    }
}

/// One sync plan item (JS `items[]`).
#[derive(Debug, Clone, PartialEq)]
pub struct SyncItem {
    /// Destination relative path.
    pub path: String,
    /// Item kind.
    pub kind: SyncItemKind,
    /// Template/toolbox source path when applicable.
    pub source: Option<PathBuf>,
}

/// JS `buildSyncPlan` return value (plus the filled `pruned` after apply).
#[derive(Debug, Clone)]
pub struct SyncPlan {
    /// Target missing / unsafe-toolbox (JS `missing`).
    pub missing: bool,
    /// Target is the toolbox repo itself.
    pub unsafe_toolbox: bool,
    /// Why missing/unsafe.
    pub reason: Option<String>,
    /// Roster mode (`M` fallback like JS).
    pub mode: String,
    /// Planned items.
    pub items: Vec<SyncItem>,
    /// Prune outcome after `apply_sync_plan` (JS `plan.pruned`).
    pub pruned: Option<PruneResult>,
    /// Templates dir carried for application.
    pub templates_dir: PathBuf,
    /// Effective toolbox scripts dir.
    pub scripts_src: Option<PathBuf>,
    /// Backup base override.
    pub backup_dir: Option<PathBuf>,
    /// Explicit AGENTS.md source override.
    pub agents_source: Option<PathBuf>,
}

/// JS `buildSyncPlan(targetDir, {pruneScripts})` with explicit templates.
pub fn build_sync_plan(
    target_dir: &Path,
    templates_dir: &Path,
    scripts_src: Option<&Path>,
    prune_scripts: bool,
) -> anyhow::Result<SyncPlan> {
    let scripts_src_path = scripts_src
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_scripts_src(templates_dir));
    let tpl = templates_dir;
    let base = |missing: bool, unsafe_toolbox: bool, reason: Option<String>, mode: String| SyncPlan {
        missing,
        unsafe_toolbox,
        reason,
        mode,
        items: Vec::new(),
        pruned: None,
        templates_dir: templates_dir.to_path_buf(),
        scripts_src: Some(scripts_src_path.clone()),
        backup_dir: None,
        agents_source: None,
    };
    if target_dir.join("initializer/templates").exists()
        || target_dir.join("repo/initializer/templates").exists()
    {
        return Ok(base(
            true,
            true,
            Some(
                "目标目录为 CodingHub/multi_cli 工具箱自身源码仓库（检测到 initializer/templates），禁止执行 --sync 以防覆盖工具箱自身的 AGENTS.md 或 .gitignore"
                    .to_string(),
            ),
            String::new(),
        ));
    }
    let roster_path = target_dir.join("ledger/roster.md");
    if !roster_path.exists() {
        return Ok(base(
            true,
            false,
            Some("目标未初始化（无 ledger/roster.md）".to_string()),
            String::new(),
        ));
    }
    let text = std::fs::read_to_string(&roster_path)?;
    let parsed = parse_roster_text(&text);
    let mode = match &parsed.mode {
        Some(m) if !m.is_empty() => m.clone(),
        _ => "M".to_string(),
    };
    let mut items: Vec<SyncItem> = Vec::new();
    let mut push_item = |path: &str, kind: SyncItemKind, source: Option<PathBuf>| {
        items.push(SyncItem {
            path: path.to_string(),
            kind,
            source,
        });
    };
    push_item("AGENTS.md", SyncItemKind::AgentsMd, None);
    push_item(
        "work/stages/_template/contract.md",
        SyncItemKind::File,
        Some(tpl.join("work/stages/_template/contract.md")),
    );
    push_item(
        "work/stages/_template/execution.md",
        SyncItemKind::File,
        Some(tpl.join("work/stages/_template/execution.md")),
    );
    push_item(
        ".agents/skills/codinghub-discipline",
        SyncItemKind::Dir,
        Some(tpl.join("skills/codinghub-discipline")),
    );
    if mode == "M" {
        push_item(
            "work/stages/_template/submission.md",
            SyncItemKind::File,
            Some(tpl.join("work/stages/_template/submission.md")),
        );
        if !prune_scripts && target_dir.join("scripts/send.mjs").exists() {
            push_item(
                "scripts",
                SyncItemKind::Scripts,
                Some(scripts_src_path.clone()),
            );
        }
        for role in ["leader", "architect", "supervisor", "verifier"] {
            push_item(
                &format!(".agents/skills/codinghub-{role}"),
                SyncItemKind::Dir,
                Some(tpl.join(format!("m/skills/codinghub-{role}"))),
            );
        }
        for (dst, src) in [
            ("work/coordination/README.md", "m/work/coordination-README.md"),
            ("work/status/README.md", "m/work/status-README.md"),
            ("work/verification/README.md", "m/work/verification-README.md"),
            ("work/runtime/gate.py", "m/work/runtime/gate.py"),
        ] {
            push_item(dst, SyncItemKind::FileIfMissing, Some(tpl.join(src)));
        }
    }
    if prune_scripts && target_dir.join("scripts").exists() {
        push_item(
            "scripts",
            SyncItemKind::PruneScripts,
            Some(scripts_src_path.clone()),
        );
    }
    push_item(".gitignore", SyncItemKind::Gitignore, None);
    let mut plan = base(false, false, None, mode);
    plan.items = items;
    Ok(plan)
}

/// JS `applySyncPlan(plan, targetDir)`. Returns the `updated` labels in
/// JS format (e.g. `.gitignore(+N,-M)` / `.gitignore(已齐)`).
pub fn apply_sync_plan(plan: &mut SyncPlan, target_dir: &Path) -> anyhow::Result<Vec<String>> {
    assert_writable_root(target_dir, "scaffold", None, None)
        .map_err(anyhow::Error::msg)?;
    let items = plan.items.clone();
    let scripts_src = plan
        .scripts_src
        .clone()
        .unwrap_or_else(|| default_scripts_src(&plan.templates_dir));
    let mut updated: Vec<String> = Vec::new();
    let mut copied_script_entries: Option<Vec<String>> = None;
    let mut pruned_scripts = false;
    for it in &items {
        let dst = target_dir.join(&it.path);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match it.kind {
            SyncItemKind::AgentsMd => {
                let _ = backup_pre_existing_doc_if_needed(
                    target_dir,
                    &it.path,
                    plan.backup_dir.as_deref(),
                );
                let text = match &plan.agents_source {
                    Some(src) => derive_agents_md(src)?,
                    None => derive_agents_md_for_templates(&plan.templates_dir)?,
                };
                std::fs::write(&dst, text)?;
                updated.push(it.path.clone());
            }
            SyncItemKind::Gitignore => {
                let script_entries: Option<Vec<String>> = if pruned_scripts {
                    None
                } else {
                    copied_script_entries.clone().or_else(|| {
                        items
                            .iter()
                            .find(|x| x.kind == SyncItemKind::Scripts)
                            .and_then(|x| x.source.clone())
                            .map(|src| list_toolbox_script_entries(&src))
                    })
                };
                let res = ensure_target_gitignore(
                    target_dir,
                    &EnsureGitignoreOptions {
                        mode: Some(plan.mode.clone()),
                        scripts_src: Some(scripts_src.clone()),
                        script_ignore_entries: script_entries,
                        pruned_scripts,
                    },
                )?;
                if res.updated {
                    let removed_part = if res.removed.is_empty() {
                        String::new()
                    } else {
                        format!(",-{}", res.removed.len())
                    };
                    updated.push(format!(".gitignore(+{}{removed_part})", res.added.len()));
                } else {
                    updated.push(".gitignore(已齐)".to_string());
                }
            }
            SyncItemKind::PruneScripts => {
                let pruned = prune_legacy_scripts(target_dir, it.source.as_deref())?;
                updated.push(format!("{}(pruned:{})", it.path, pruned.removed_files.len()));
                plan.pruned = Some(pruned);
                pruned_scripts = true;
            }
            SyncItemKind::Scripts => {
                let src = it.source.clone().unwrap_or_else(|| scripts_src.clone());
                let (entries, _) = copy_scripts_clean(&src, &dst)?;
                copied_script_entries = Some(entries);
                updated.push(it.path.clone());
            }
            SyncItemKind::FileIfMissing => {
                if !dst.exists() {
                    if let Some(src) = &it.source {
                        copy_recursive(src, &dst)?;
                        #[cfg(unix)]
                        if it.path == "work/runtime/gate.py" {
                            use std::os::unix::fs::PermissionsExt;
                            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755))?;
                        }
                    }
                    updated.push(it.path.clone());
                }
            }
            SyncItemKind::File => {
                if let Some(src) = &it.source {
                    copy_recursive(src, &dst)?;
                }
                updated.push(it.path.clone());
            }
            SyncItemKind::Dir => {
                if let Some(src) = &it.source {
                    copy_recursive(src, &dst)?;
                }
                updated.push(it.path.clone());
            }
        }
    }
    Ok(updated)
}

/// Options for [`sync_project`] (JS `--sync` CLI options).
#[derive(Debug, Clone)]
pub struct SyncOptions {
    /// Target project directory.
    pub target_dir: PathBuf,
    /// Templates directory.
    pub templates_dir: PathBuf,
    /// Toolbox scripts dir override.
    pub scripts_src: Option<PathBuf>,
    /// Prune legacy toolbox scripts instead of refreshing them.
    pub prune_scripts: bool,
    /// Backup base override for pre-existing AGENTS.md.
    pub backup_dir: Option<PathBuf>,
    /// Explicit AGENTS.md source override.
    pub agents_source: Option<PathBuf>,
}

impl SyncOptions {
    /// Minimal sync options.
    pub fn new(target_dir: PathBuf, templates_dir: PathBuf) -> Self {
        Self {
            target_dir,
            templates_dir,
            scripts_src: None,
            prune_scripts: false,
            backup_dir: None,
            agents_source: None,
        }
    }
}

/// Result of [`sync_project`].
#[derive(Debug, Clone)]
pub struct SyncResult {
    /// Updated labels from `applySyncPlan`.
    pub updated: Vec<String>,
    /// Roster mode.
    pub mode: String,
    /// Prune outcome when pruning ran.
    pub pruned: Option<PruneResult>,
    /// Target missing/unsafe (no items applied).
    pub missing: bool,
    /// Target is the toolbox repo itself.
    pub unsafe_toolbox: bool,
    /// Missing/unsafe reason.
    pub reason: Option<String>,
}

/// Convenience: build + apply a sync plan (JS `--sync` CLI flow).
/// Ledger/user files are never touched by the sync items.
pub fn sync_project(opts: &SyncOptions) -> anyhow::Result<SyncResult> {
    let mut plan = build_sync_plan(
        &opts.target_dir,
        &opts.templates_dir,
        opts.scripts_src.as_deref(),
        opts.prune_scripts,
    )?;
    plan.backup_dir = opts.backup_dir.clone();
    plan.agents_source = opts.agents_source.clone();
    if plan.missing {
        return Ok(SyncResult {
            updated: Vec::new(),
            mode: plan.mode.clone(),
            pruned: None,
            missing: true,
            unsafe_toolbox: plan.unsafe_toolbox,
            reason: plan.reason.clone(),
        });
    }
    let mode = plan.mode.clone();
    let updated = apply_sync_plan(&mut plan, &opts.target_dir)?;
    Ok(SyncResult {
        updated,
        mode,
        pruned: plan.pruned.clone(),
        missing: false,
        unsafe_toolbox: false,
        reason: None,
    })
}

// ---------------------------------------------------------------------------
// Watchdog registry (JS scaffold.mjs wrappers over scripts/registry.mjs)

/// One normalised registry entry (`{dir, mode, time, registeredAt,
/// updatedAt}` — JS `normalizeEntry`; unknown keys are dropped on write,
/// exactly like the JS).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegistryProjectEntry {
    /// Project root (absolute, resolved).
    pub dir: String,
    /// `S`/`M` or `null`.
    pub mode: Option<String>,
    /// Display time (`YYYY-MM-DD HH:MM:SS`, UTC).
    pub time: String,
    /// First registration ISO time.
    #[serde(rename = "registeredAt")]
    pub registered_at: String,
    /// Last update ISO time.
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
}

/// Registry file shape (`{version: 2, projects: [...]}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegistryFileData {
    /// Schema version (always 2 on write).
    pub version: u32,
    /// Normalised project entries.
    pub projects: Vec<RegistryProjectEntry>,
}

/// JS `registerProject` return (`{...entry, count, registryPath}`).
#[derive(Debug, Clone, PartialEq)]
pub struct RegisterProjectResult {
    /// Stored entry.
    pub entry: RegistryProjectEntry,
    /// Project count after the write.
    pub count: usize,
    /// Registry path written.
    pub registry_path: PathBuf,
}

/// JS `registerWatchdogProject` return (`{added, entry, projects}` plus
/// the register result fields).
#[derive(Debug, Clone, PartialEq)]
pub struct RegisterWatchdogResult {
    /// Whether the project was newly added.
    pub added: bool,
    /// Stored entry.
    pub entry: RegistryProjectEntry,
    /// Project count after the write.
    pub count: usize,
    /// Registry path written.
    pub registry_path: PathBuf,
    /// Full project list after the write.
    pub projects: Vec<RegistryProjectEntry>,
}

/// JS `unregisterProject` return (`{dir, removed, count, registryPath}`).
#[derive(Debug, Clone, PartialEq)]
pub struct UnregisterProjectResult {
    /// Resolved project dir removed.
    pub dir: String,
    /// Whether an entry was removed.
    pub removed: bool,
    /// Project count after the operation.
    pub count: usize,
    /// Registry path used.
    pub registry_path: PathBuf,
}

/// JS `unregisterWatchdogProject` return.
#[derive(Debug, Clone, PartialEq)]
pub struct UnregisterWatchdogResult {
    /// Whether an entry was removed.
    pub removed: bool,
    /// Full project list after the operation.
    pub projects: Vec<RegistryProjectEntry>,
}

fn assert_writable_registry(registry_path: &Path, op: &str) -> anyhow::Result<()> {
    codinghub_project::test_guard::assert_writable_registry(registry_path, op, None)
        .map_err(|e| anyhow::anyhow!("{}", e.message))
}

fn assert_valid_project_dir(dir: &str, op: &str) -> anyhow::Result<()> {
    if dir.trim().is_empty() {
        anyhow::bail!("{op}: 项目目录不得为空");
    }
    if dir.contains('\0') || dir.contains("[object ") {
        let short: String = dir.chars().take(80).collect();
        anyhow::bail!("{op}: 项目目录含非法片段: {short}");
    }
    if !Path::new(dir.trim()).is_absolute() {
        let short: String = dir.chars().take(80).collect();
        anyhow::bail!("{op}: 项目目录必须是绝对路径（收到 {short}）");
    }
    Ok(())
}

fn normalize_registry_entry(raw: &Value) -> Option<RegistryProjectEntry> {
    if !raw.is_object() {
        return None;
    }
    let dir_raw = raw.get("dir")?.as_str()?;
    let dir_trim = dir_raw.trim();
    if dir_trim.is_empty()
        || dir_trim.contains('\0')
        || dir_trim.contains("[object ")
        || !Path::new(dir_trim).is_absolute()
    {
        return None;
    }
    let dir = lexical_resolve(Path::new(dir_trim)).display().to_string();
    let mode = match raw.get("mode").and_then(Value::as_str) {
        Some("S") => Some("S".to_string()),
        Some("M") => Some("M".to_string()),
        _ => None,
    };
    let time = raw
        .get("time")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(now_time_str);
    let registered_at = raw
        .get("registeredAt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(now_iso);
    let updated_at = raw
        .get("updatedAt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| registered_at.clone());
    Some(RegistryProjectEntry {
        dir,
        mode,
        time,
        registered_at,
        updated_at,
    })
}

/// JS `readRegistry(registryPath)`: missing/corrupt files degrade to an
/// empty v2 registry; entries are normalised and deduped by dir.
pub fn read_registry(registry_path: &Path) -> RegistryFileData {
    let empty = || RegistryFileData {
        version: 2,
        projects: Vec::new(),
    };
    let Ok(text) = std::fs::read_to_string(registry_path) else {
        return empty();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return empty();
    };
    let mut by_dir: IndexMap<String, RegistryProjectEntry> = IndexMap::new();
    if let Some(list) = value.get("projects").and_then(Value::as_array) {
        for item in list {
            if let Some(entry) = normalize_registry_entry(item) {
                by_dir.insert(entry.dir.clone(), entry);
            }
        }
    }
    RegistryFileData {
        version: 2,
        projects: by_dir.into_values().collect(),
    }
}

/// JS `getWatchdogRegistryFile()`.
pub fn get_watchdog_registry_file() -> PathBuf {
    codinghub_project::test_guard::effective_registry_path(None)
}

/// JS `readWatchdogRegistry()` (default registry path).
pub fn read_watchdog_registry() -> Vec<RegistryProjectEntry> {
    read_registry(&get_watchdog_registry_file()).projects
}

fn write_registry_atomic(
    registry_path: &Path,
    projects: &[RegistryProjectEntry],
) -> anyhow::Result<()> {
    assert_writable_registry(registry_path, "registry.writeRegistryAtomic")?;
    if let Some(parent) = registry_path.parent()
        && !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    let payload = RegistryFileData {
        version: 2,
        projects: projects.to_vec(),
    };
    let text = format!("{}\n", serde_json::to_string_pretty(&payload)?);
    let millis = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let tmp = PathBuf::from(format!(
        "{}.tmp-{}-{millis}",
        registry_path.display(),
        std::process::id()
    ));
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
    }
    std::fs::rename(&tmp, registry_path)?;
    Ok(())
}

struct RegistryLockGuard {
    path: PathBuf,
}

impl Drop for RegistryLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    unsafe {
        if libc::kill(pid as libc::pid_t, 0) == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

fn acquire_registry_lock(registry_path: &Path) -> anyhow::Result<RegistryLockGuard> {
    if let Some(parent) = registry_path.parent()
        && !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    let lock_path = PathBuf::from(format!("{}.lock", registry_path.display()));
    let deadline = Instant::now() + Duration::from_millis(5_000);
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut f) => {
                let millis = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let _ = write!(f, "{}\n{millis}\n", std::process::id());
                return Ok(RegistryLockGuard { path: lock_path });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let mut stale = false;
                if let Ok(meta) = std::fs::metadata(&lock_path) {
                    let age_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    let holder_pid: i64 = std::fs::read_to_string(&lock_path)
                        .ok()
                        .and_then(|c| {
                            c.lines()
                                .next()
                                .and_then(|l| l.trim().parse::<i64>().ok())
                        })
                        .unwrap_or(0);
                    if (holder_pid != 0 && !pid_alive(holder_pid)) || age_ms > 15_000 {
                        stale = true;
                    }
                }
                if stale {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                if Instant::now() >= deadline {
                    anyhow::bail!(
                        "获取注册表锁超时: {}",
                        lock_path.display()
                    );
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn with_registry_lock<F, T>(registry_path: &Path, f: F) -> anyhow::Result<T>
where
    F: FnOnce(&Path) -> anyhow::Result<T>,
{
    assert_writable_registry(registry_path, "registry.withRegistryLock")?;
    let _guard = acquire_registry_lock(registry_path)?;
    f(registry_path)
}

/// JS `registerProject(dir, {mode}, registryPath)` (sync lock form).
pub fn register_project(
    dir: &str,
    mode: Option<&str>,
    registry_path: &Path,
) -> anyhow::Result<RegisterProjectResult> {
    assert_valid_project_dir(dir, "registerProject")?;
    assert_writable_registry(registry_path, "registry.registerProject")?;
    let abs_dir = lexical_resolve(Path::new(dir.trim()));
    let abs_string = abs_dir.display().to_string();
    let mode_sanitized: Option<String> = match mode {
        Some("S") => Some("S".to_string()),
        Some("M") => Some("M".to_string()),
        _ => None,
    };
    let now_iso_value = now_iso();
    let time_value = now_time_str();
    with_registry_lock(registry_path, |p| {
        let mut data = read_registry(p);
        let idx = data
            .projects
            .iter()
            .position(|x| lexical_resolve(Path::new(&x.dir)) == abs_dir);
        let existing = idx.map(|i| data.projects[i].clone());
        let entry = RegistryProjectEntry {
            dir: abs_string.clone(),
            mode: mode_sanitized
                .clone()
                .or_else(|| existing.as_ref().and_then(|e| e.mode.clone())),
            time: time_value.clone(),
            registered_at: existing
                .as_ref()
                .map(|e| e.registered_at.clone())
                .unwrap_or_else(|| now_iso_value.clone()),
            updated_at: now_iso_value.clone(),
        };
        match idx {
            Some(i) => data.projects[i] = entry.clone(),
            None => data.projects.push(entry.clone()),
        }
        let count = data.projects.len();
        write_registry_atomic(p, &data.projects)?;
        Ok(RegisterProjectResult {
            entry,
            count,
            registry_path: p.to_path_buf(),
        })
    })
}

/// JS `unregisterProject(dir, registryPath)` (sync lock form).
pub fn unregister_project(
    dir: &str,
    registry_path: &Path,
) -> anyhow::Result<UnregisterProjectResult> {
    assert_valid_project_dir(dir, "unregisterProject")?;
    assert_writable_registry(registry_path, "registry.unregisterProject")?;
    let abs_dir = lexical_resolve(Path::new(dir.trim()));
    let abs_string = abs_dir.display().to_string();
    with_registry_lock(registry_path, |p| {
        let mut data = read_registry(p);
        let before = data.projects.len();
        data.projects
            .retain(|x| lexical_resolve(Path::new(&x.dir)) != abs_dir);
        let removed = data.projects.len() != before;
        let count = data.projects.len();
        if removed || p.exists() {
            write_registry_atomic(p, &data.projects)?;
        }
        Ok(UnregisterProjectResult {
            dir: abs_string,
            removed,
            count,
            registry_path: p.to_path_buf(),
        })
    })
}

fn watchdog_real_dir(target_dir: &Path) -> PathBuf {
    if target_dir.exists() {
        std::fs::canonicalize(target_dir)
            .unwrap_or_else(|_| lexical_resolve(target_dir))
    } else {
        target_dir.to_path_buf()
    }
}

/// JS `registerWatchdogProject(targetDir, {mode})` with an explicit
/// registry path. Returns `{added, entry, projects}` (+ count/path).
pub fn register_watchdog_project(
    target_dir: &Path,
    mode: Option<&str>,
    registry_path: &Path,
) -> anyhow::Result<RegisterWatchdogResult> {
    let real_dir = watchdog_real_dir(target_dir);
    let real_string = real_dir.display().to_string();
    let before = read_registry(registry_path).projects;
    let existed = before.iter().any(|p| p.dir == real_string);
    let effective_mode: String = match mode {
        Some(m) if !m.is_empty() => m.to_string(),
        _ => detect_project_mode(&real_dir),
    };
    let res = register_project(&real_string, Some(&effective_mode), registry_path)?;
    let projects = read_registry(registry_path).projects;
    Ok(RegisterWatchdogResult {
        added: !existed,
        entry: res.entry,
        count: res.count,
        registry_path: res.registry_path,
        projects,
    })
}

/// JS `unregisterWatchdogProject(targetDir)` with an explicit registry path.
pub fn unregister_watchdog_project(
    target_dir: &Path,
    registry_path: &Path,
) -> anyhow::Result<UnregisterWatchdogResult> {
    let real_dir = watchdog_real_dir(target_dir);
    let real_string = real_dir.display().to_string();
    let res = unregister_project(&real_string, registry_path)?;
    let projects = read_registry(registry_path).projects;
    Ok(UnregisterWatchdogResult {
        removed: res.removed,
        projects,
    })
}

