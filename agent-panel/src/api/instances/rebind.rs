//! Stage 209 S2 (C1998 / T899 / I-626): rotated-instance address rebinding
//! and shared DB-record matching helpers moved out of `matching.rs`.
use super::*;

pub(super) fn instance_record_belongs_to_terminal(rec: &StoredInstanceRecord, term: &HerdrTerminal) -> bool {
    if let Some(addr) = rec.herdr_address.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return addr == term.address;
    }
    let label_pid = term.labels.get("agent_panel.profile_id").map(|s| s.trim()).filter(|s| !s.is_empty());
    if !rec.profile_id.trim().is_empty() && label_pid == Some(rec.profile_id.trim()) {
        return true;
    }
    let label_dir = term.labels.get("agent_panel.instance_dir").map(|s| s.trim().trim_end_matches('/')).filter(|s| !s.is_empty());
    let rec_dir = rec.profile_dir.trim().trim_end_matches('/');
    !rec_dir.is_empty() && label_dir == Some(rec_dir)
}

pub(super) fn lookup_instance_for_terminal(db: &crate::db::Db, term: &HerdrTerminal) -> anyhow::Result<Option<StoredInstanceRecord>> {
    if let Some(rec) = db.get_instance(&term.address)? {
        if instance_record_belongs_to_terminal(&rec, term) {
            return Ok(Some(rec));
        }
    }
    if let Some(name) = term.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(rec) = db.get_instance(name)? {
            if instance_record_belongs_to_terminal(&rec, term) {
                return Ok(Some(rec));
            }
        }
    }
    Ok(None)
}

pub(super) fn match_indexed_instance_for_terminal<'a>(
    term: &HerdrTerminal,
    by_addr: &'a HashMap<String, StoredInstanceRecord>,
    by_name: &'a HashMap<String, StoredInstanceRecord>,
) -> Option<&'a StoredInstanceRecord> {
    if let Some(rec) = by_addr.get(&term.address) {
        if instance_record_belongs_to_terminal(rec, term) {
            return Some(rec);
        }
    }
    if let Some(name) = term.name.as_deref() {
        if let Some(rec) = by_name.get(name) {
            if instance_record_belongs_to_terminal(rec, term) {
                return Some(rec);
            }
        }
    }
    None
}

fn normalize_dir(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() && raw.trim() == "/" { "/".to_string() } else { trimmed.to_string() }
}

fn terminal_project_dir(term: &HerdrTerminal) -> String {
    let cwd = normalize_dir(&term.cwd);
    if !cwd.is_empty() { return cwd; }
    term.labels.get("agent_panel.cwd").map(|s| normalize_dir(s)).unwrap_or_default()
}

fn explicit_seat_label<'a>(term: &'a HerdrTerminal) -> Option<&'a str> {
    ["agent_panel.seat", "codinghub.seat", "seat"]
        .into_iter()
        .find_map(|k| term.labels.get(k).map(|s| s.trim()).filter(|s| !s.is_empty()))
}

fn terminal_seat<'a>(term: &'a HerdrTerminal) -> Option<&'a str> {
    explicit_seat_label(term)
        .or_else(|| term.name.as_deref().map(str::trim).filter(|s| !s.is_empty()))
}

fn agent_label_compatible(rec: &StoredInstanceRecord, term: &HerdrTerminal) -> bool {
    match term.labels.get("agent_panel.agent").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(raw) => parse_terminal_agent_name(raw) == Some(rec.agent),
        None => true,
    }
}

fn has_no_instance_dir(term: &HerdrTerminal) -> bool {
    term.labels
        .get("agent_panel.instance_dir")
        .map(|s| normalize_dir(s))
        .map_or(true, |d| d.is_empty())
}

fn is_official_fallback_candidate(rec: &StoredInstanceRecord) -> bool {
    normalize_dir(&rec.profile_dir).is_empty()
        && !normalize_dir(&rec.cwd).is_empty()
        && !rec.profile_id.trim().is_empty()
}

fn find_unique_rebind_target<'a>(
    rec: &StoredInstanceRecord,
    live_terms: &'a [&HerdrTerminal],
    claimed_addrs: &HashSet<String>,
) -> Option<&'a HerdrTerminal> {
    let rec_cwd = normalize_dir(&rec.cwd);
    if rec_cwd.is_empty() { return None; }
    let rec_dir = normalize_dir(&rec.profile_dir);
    let (rec_pid, rec_seat) = (rec.profile_id.trim(), rec.name.trim());
    let matches: Vec<&HerdrTerminal> = live_terms.iter().copied().filter(|term| {
        if claimed_addrs.contains(&term.address) { return false; }
        let term_cwd = terminal_project_dir(term);
        if term_cwd.is_empty() || term_cwd != rec_cwd || !agent_label_compatible(rec, term) {
            return false;
        }
        if !rec_dir.is_empty() {
            term.labels.get("agent_panel.instance_dir").map(|s| normalize_dir(s)).is_some_and(|d| !d.is_empty() && d == rec_dir)
        } else {
            !rec_pid.is_empty()
                && !rec_seat.is_empty()
                && term.labels.get("agent_panel.profile_id").map(|s| s.trim()) == Some(rec_pid)
                && terminal_seat(term) == Some(rec_seat)
        }
    }).collect();
    if matches.len() == 1 { Some(matches[0]) } else { None }
}

fn find_unique_official_fallback<'a>(
    rec: &StoredInstanceRecord,
    remaining_dead: &[&StoredInstanceRecord],
    live_terms: &'a [&HerdrTerminal],
    claimed_addrs: &HashSet<String>,
) -> Option<&'a HerdrTerminal> {
    if !is_official_fallback_candidate(rec) { return None; }
    let (rec_cwd, rec_pid, rec_name) = (normalize_dir(&rec.cwd), rec.profile_id.trim(), rec.name.trim());
    let is_auto_name = rec_name.strip_prefix(&format!("{}-", rec.agent.as_str()))
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    let need_seat = !rec_name.is_empty() && !is_auto_name;
    let eligible_dead = remaining_dead.iter().filter(|r| {
        is_official_fallback_candidate(r)
            && normalize_dir(&r.cwd) == rec_cwd
            && r.profile_id.trim() == rec_pid
            && r.agent == rec.agent
    }).count();
    if eligible_dead != 1 { return None; }
    let matches: Vec<&HerdrTerminal> = live_terms.iter().copied().filter(|term| {
        !claimed_addrs.contains(&term.address)
            && terminal_project_dir(term) == rec_cwd
            && term.labels.get("agent_panel.profile_id").map(|s| s.trim()) == Some(rec_pid)
            && agent_label_compatible(rec, term)
            && if need_seat { explicit_seat_label(term).is_some_and(|s| s.eq_ignore_ascii_case(rec_name)) } else { explicit_seat_label(term).is_some() }
            && has_no_instance_dir(term)
    }).collect();
    if matches.len() == 1 { Some(matches[0]) } else { None }
}

/// Rebind stored instance records whose old `herdr_address` is no longer live
/// to a single unambiguous live terminal in the same project directory.
/// Updates only `herdr_address` via `db.upsert_instance` (preserving `launch_model`/`launch_effort`).
pub(crate) fn reconcile_rotated_instances(db: &crate::db::Db, terminals: &[HerdrTerminal]) -> usize {
    let live_terms: Vec<&HerdrTerminal> = terminals
        .iter()
        .filter(|t| t.state.eq_ignore_ascii_case("live") && !t.address.trim().is_empty())
        .collect();
    if live_terms.is_empty() { return 0; }
    let live_addrs: HashSet<&str> = live_terms.iter().map(|t| t.address.as_str()).collect();
    let Ok(records) = db.list_instances() else { return 0; };
    let mut claimed_addrs: HashSet<String> = records
        .iter()
        .filter_map(|r| r.herdr_address.as_deref().map(str::trim))
        .filter(|a| !a.is_empty() && live_addrs.contains(*a))
        .map(str::to_string)
        .collect();
    let mut rebound = 0usize;
    let mut remaining_dead: Vec<StoredInstanceRecord> = Vec::new();
    for rec in records {
        let old_live = rec.herdr_address.as_deref().map(str::trim).is_some_and(|a| !a.is_empty() && live_addrs.contains(a));
        if old_live { continue; }
        let Some(target) = find_unique_rebind_target(&rec, &live_terms, &claimed_addrs) else {
            remaining_dead.push(rec);
            continue;
        };
        let mut updated = rec;
        updated.herdr_address = Some(target.address.clone());
        if db.upsert_instance(&updated).is_ok() {
            claimed_addrs.insert(target.address.clone());
            rebound += 1;
        }
    }
    let dead_refs: Vec<&StoredInstanceRecord> = remaining_dead.iter().collect();
    for rec in &remaining_dead {
        let Some(target) = find_unique_official_fallback(rec, &dead_refs, &live_terms, &claimed_addrs) else { continue; };
        let mut updated = rec.clone();
        updated.herdr_address = Some(target.address.clone());
        if db.upsert_instance(&updated).is_ok() {
            claimed_addrs.insert(target.address.clone());
            rebound += 1;
        }
    }
    rebound
}
