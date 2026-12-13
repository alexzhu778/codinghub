import { useCallback, useEffect, useState } from "react";

import type { HerdrPane } from "../../../shared/protocol.ts";
import { useT } from "../../lib/i18n.ts";
import { fetchProjectDetail, saveProjectTeam } from "./api.ts";
import { IconSelect, type IconSelectOption } from "./IconSelect.tsx";
import { isShellSession, validateTeamSeats } from "./logic.ts";
import { CodingHubModal } from "../ui/index.ts";
import type {
  CodingHubWorkspace,
  SubcliConfig,
  SubcliRow,
  TeamSeatDraft,
} from "./types.ts";

export interface TeamConfigModalProps {
  open: boolean;
  workspace: CodingHubWorkspace | null;
  livePanes: readonly HerdrPane[];
  onClose: () => void;
  onSaved: () => void;
}

interface SeatSubcliDraft {
  enabled: boolean;
  name: string;
  cli: string;
  model: string;
  effort: string;
  status: string;
  note: string;
}

const DEFAULT_SUBCLI_CLIS = ["opencode", "codex", "claude", "pi", "omp"];
const EFFORT_OPTIONS = ["", "low", "medium", "high", "xhigh"];
const STRIPPED_WORKTREE_KEYS = new Set([
  "worktreeSeed",
  "worktree_seed",
  "worktreeSetup",
  "worktree_setup",
  "worktreeTeardown",
  "worktree_teardown",
]);

function stripWorktreeSeedFields(cfg: SubcliConfig): SubcliConfig {
  const out: SubcliConfig = {};
  for (const [k, v] of Object.entries(cfg)) {
    if (STRIPPED_WORKTREE_KEYS.has(k)) continue;
    out[k] = v;
  }
  return out;
}

function buildInitialSeats(
  members: Array<{ name?: string; role?: string; position?: string; hcTerm?: string; status?: string }>,
): TeamSeatDraft[] {
  const out: TeamSeatDraft[] = [];
  for (const m of members) {
    const pos = (m.position || m.role || "").toLowerCase();
    if (pos === "human") continue;
    if (pos === "leader" || pos === "supervisor" || pos === "verifier") {
      const name = m.name || m.role || pos;
      const term = m.hcTerm && m.hcTerm !== "—" ? m.hcTerm : "";
      out.push({ name, position: pos, hcTerm: term, status: m.status });
    }
  }
  if (!out.some((s) => s.position === "leader")) {
    out.unshift({ name: "leader", position: "leader", hcTerm: "" });
  }
  return out;
}

function buildInitialSubcliDrafts(
  seats: readonly TeamSeatDraft[],
  rows: readonly SubcliRow[],
  defaultCli: string,
): Record<string, SeatSubcliDraft> {
  const map: Record<string, SeatSubcliDraft> = {};
  for (const seat of seats) {
    const hit = rows.find((r) => r && r.parentName === seat.name);
    if (hit) {
      const note = hit.note ?? "";
      map[seat.name] = {
        enabled: hit.status !== "⏸",
        name: hit.name || "",
        cli: hit.cli || defaultCli,
        model: hit.model || "",
        effort: hit.effort || "",
        status: hit.status || "🟢",
        note,
      };
    } else {
      map[seat.name] = {
        enabled: false,
        name: "",
        cli: defaultCli,
        model: "",
        effort: "",
        status: "🟢",
        note: "",
      };
    }
  }
  return map;
}

export function TeamConfigModal({
  open,
  workspace,
  livePanes,
  onClose,
  onSaved,
}: TeamConfigModalProps) {
  const t = useT();
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [rosterHash, setRosterHash] = useState<string | null>(null);
  const [fullAccess, setFullAccess] = useState(true);
  const [seats, setSeats] = useState<TeamSeatDraft[]>([]);
  const [subcliConfig, setSubcliConfig] = useState<SubcliConfig>({});
  const [subcliClis, setSubcliClis] = useState<string[]>(DEFAULT_SUBCLI_CLIS);
  const [subcliDrafts, setSubcliDrafts] = useState<Record<string, SeatSubcliDraft>>({});
  const [error, setError] = useState<string | null>(null);
  const [staleConflict, setStaleConflict] = useState(false);

  const loadProject = useCallback(async () => {
    if (!workspace) return;
    setLoading(true);
    setError(null);
    setStaleConflict(false);
    const res = await fetchProjectDetail(workspace.dir);
    setLoading(false);
    if (!res.ok || !res.data) {
      setError(res.error || t("team.error.loadFailed"));
      return;
    }
    const nextSeats = buildInitialSeats(res.data.members ?? []);
    const clis = Array.isArray(res.data.subcliClis) && res.data.subcliClis.length > 0
      ? res.data.subcliClis
      : DEFAULT_SUBCLI_CLIS;
    const existingRows = Array.isArray(res.data.subclis) ? res.data.subclis : [];
    setRosterHash(res.data.rosterHash ?? workspace.rosterHash ?? null);
    setFullAccess(res.data.fullAccess !== false);
    setSeats(nextSeats);
    setSubcliConfig(stripWorktreeSeedFields(res.data.subcliConfig ?? {}));
    setSubcliClis(clis);
    setSubcliDrafts(buildInitialSubcliDrafts(nextSeats, existingRows, clis[0] ?? "opencode"));
  }, [workspace, t]);

  useEffect(() => {
    if (!open || !workspace) return;
    void loadProject();
  }, [open, workspace, loadProject]);

  if (!open || !workspace) return null;

  const validation = validateTeamSeats(seats);
  const supervisors = seats.filter((s) => s.position === "supervisor");
  const hasVerifier = seats.some((s) => s.position === "verifier");

  const getDraft = (seatName: string): SeatSubcliDraft =>
    subcliDrafts[seatName] ?? {
      enabled: false,
      name: "",
      cli: subcliClis[0] ?? "opencode",
      model: "",
      effort: "",
      status: "🟢",
      note: "",
    };

  const patchDraft = (seatName: string, patch: Partial<SeatSubcliDraft>) => {
    setSubcliDrafts((prev) => ({
      ...prev,
      [seatName]: { ...getDraft(seatName), ...patch },
    }));
  };

  const updateSeatTerm = (index: number, nextTerm: string) => {
    setSeats((prev) => prev.map((seat, idx) => (idx === index ? { ...seat, hcTerm: nextTerm } : seat)));
  };

  const addSupervisor = () => {
    if (supervisors.length >= 3) return;
    const used = new Set(supervisors.map((s) => s.name));
    const candidates = ["supervisor", "supervisor2", "supervisor3"];
    const nextName = candidates.find((n) => !used.has(n)) ?? `supervisor${supervisors.length + 1}`;
    setSeats((prev) => [...prev, { name: nextName, position: "supervisor", hcTerm: "" }]);
  };

  const removeSeat = (index: number) => {
    setSeats((prev) => prev.filter((_, idx) => idx !== index));
  };

  const toggleVerifier = () => {
    if (hasVerifier) {
      setSeats((prev) => prev.filter((s) => s.position !== "verifier"));
    } else {
      setSeats((prev) => [...prev, { name: "verifier", position: "verifier", hcTerm: "" }]);
    }
  };

  const buildSubclisPayload = (): SubcliRow[] => {
    const out: SubcliRow[] = [];
    for (const seat of seats) {
      const d = getDraft(seat.name);
      if (!d.enabled) continue;
      const cleanNote = d.note.replace(/\bno-worktree\b/g, "").replace(/\s{2,}/g, " ").trim();
      out.push({
        name: d.name.trim(),
        parentName: seat.name,
        parentTerm: seat.hcTerm.trim() || "—",
        cli: d.cli.trim() || (subcliClis[0] ?? "opencode"),
        model: d.model.trim(),
        effort: d.effort.trim(),
        status: "🟢",
        note: cleanNote,
      });
    }
    return out;
  };

  const handleSave = async () => {
    if (!validation.valid) return;
    setSaving(true);
    setError(null);
    setStaleConflict(false);
    // ⑧ 7320 保存时绝不发送 worktreeSeed 及其别名字段
    const cleanSubcliConfig = stripWorktreeSeedFields(subcliConfig);
    const res = await saveProjectTeam({
      dir: workspace.dir,
      mode: "M",
      fullAccess,
      ifMatch: rosterHash,
      members: seats.map((s) => ({
        name: s.name,
        role: s.name,
        position: s.position,
        hcTerm: s.hcTerm.trim() || "—",
        status: s.status,
      })),
      subcliConfig: cleanSubcliConfig,
      subclis: buildSubclisPayload(),
    });
    setSaving(false);
    if (res.status === 409 && res.code === "roster_changed") {
      setStaleConflict(true);
      setError(t("team.error.rosterChanged"));
      return;
    }
    if (!res.ok) {
      setError(res.error || t("team.error.saveFailed"));
      return;
    }
    onSaved();
    onClose();
  };

  const paneOptions: IconSelectOption[] = livePanes.map((pane) => {
    const id = pane.label || pane.pane_id;
    const title = pane.title || pane.terminal_title_stripped || pane.pane_id;
    const icon = isShellSession(pane) ? "shell" : (pane.display_agent || pane.agent || "shell");
    return { value: id, label: `${id} · ${title}`, icon };
  });

  return (
    <CodingHubModal
      busy={saving}
      onClose={onClose}
      className="ch-modal"
      desktopMaxWidth="560px"
      ariaLabel={t("team.title", { name: workspace.name })}
    >
        <div className="ch-modal-head">
          <h2 className="ch-modal-title">{t("team.title", { name: workspace.name })}</h2>
          <button type="button" className="btn btn-ghost" disabled={saving} onClick={onClose}>✕</button>
        </div>

        {loading ? (
          <div className="ch-sb-empty">{t("workspace.loading")}</div>
        ) : (
          <>
            <div className="ch-modal-field">
              <div className="ch-modal-row">
                <strong>{t("team.seatsTitle")}</strong>
                <button
                  type="button"
                  className="btn"
                  disabled={supervisors.length >= 3}
                  onClick={addSupervisor}
                >
                  + {t("team.addSupervisor")}
                </button>
                <button type="button" className="btn" onClick={toggleVerifier}>
                  {hasVerifier ? t("team.removeVerifier") : t("team.addVerifier")}
                </button>
              </div>

              <div className="ch-team-seats-list">
                {seats.map((seat, idx) => {
                  const knownValue = paneOptions.some((opt) => opt.value === seat.hcTerm);
                  const draft = getDraft(seat.name);
                  const cliOptions: IconSelectOption[] = (
                    subcliClis.includes(draft.cli) || !draft.cli
                      ? subcliClis
                      : [draft.cli, ...subcliClis]
                  ).map((c) => ({ value: c, label: c, icon: c }));
                  const seatSelectOptions: IconSelectOption[] = [
                    { value: "", label: t("team.unboundOption"), icon: null },
                    ...(seat.hcTerm && !knownValue
                      ? [{ value: seat.hcTerm, label: seat.hcTerm, icon: null }]
                      : []),
                    ...paneOptions,
                  ];
                  return (
                    <div className="ch-team-seat-card" key={`${seat.position}-${seat.name}-${idx}`} data-seat-row={seat.name}>
                      {seat.position !== "leader" && (
                        <button
                          type="button"
                          className="btn btn-ghost ch-team-seat-remove"
                          aria-label={`Remove ${seat.name}`}
                          onClick={() => removeSeat(idx)}
                        >
                          ✕
                        </button>
                      )}
                      <div className="ch-team-seat-top">
                        <div className="ch-team-seat-meta" data-seat-meta={seat.name}>
                          <span className="ch-team-seat-pos" data-seat-position={seat.position}>[{seat.position}]</span>
                          <span className="ch-team-seat-name" data-seat-codename={seat.name}>{seat.name}</span>
                        </div>
                        <div className="ch-team-session-select" data-seat-select-box={seat.name}>
                          <IconSelect
                            ariaLabel={seat.name}
                            value={seat.hcTerm}
                            options={seatSelectOptions}
                            onChange={(val) => updateSeatTerm(idx, val)}
                          />
                        </div>
                      </div>

                      <div className="ch-team-subcli-box" data-seat-subcli={seat.name}>
                        <label className="ch-modal-row">
                          <input
                            type="checkbox"
                            data-seat-subcli-toggle={seat.name}
                            checked={draft.enabled}
                            onChange={(e) => patchDraft(seat.name, { enabled: e.target.checked })}
                          />
                          <span>{t("team.subcli.enable")}</span>
                        </label>

                        {draft.enabled && (
                          <div className="ch-team-subcli-grid">
                            <div className="ch-modal-field">
                              <span>{t("team.subcli.cli")}</span>
                              <IconSelect
                                ariaLabel={`${seat.name} CLI`}
                                value={draft.cli}
                                options={cliOptions}
                                onChange={(val) => patchDraft(seat.name, { cli: val })}
                              />
                            </div>
                            <label className="ch-modal-field">
                              <span>{t("team.subcli.model")}</span>
                              <input
                                className="input"
                                aria-label={`${seat.name} model`}
                                value={draft.model}
                                placeholder="provider/model"
                                onChange={(e) => patchDraft(seat.name, { model: e.target.value })}
                              />
                            </label>
                            <label className="ch-modal-field">
                              <span>{t("team.subcli.effort")}</span>
                              <select
                                className="select"
                                aria-label={`${seat.name} effort`}
                                value={draft.effort}
                                onChange={(e) => patchDraft(seat.name, { effort: e.target.value })}
                              >
                                {EFFORT_OPTIONS.map((ef) => (
                                  <option key={ef || "default"} value={ef}>
                                    {ef || t("team.subcli.effortDefault")}
                                  </option>
                                ))}
                              </select>
                            </label>
                          </div>
                        )}
                      </div>
                    </div>
                  );
                })}
              </div>
            </div>

            <div className="ch-modal-field">
              <strong>{t("team.subcliTitle")}</strong>
              <div className="ch-modal-row">
                <label className="ch-modal-field">
                  <span>{t("team.subcli.maxRunning")}</span>
                  <input
                    className="input"
                    type="number"
                    min={1}
                    max={20}
                    value={subcliConfig.maxRunning ?? 6}
                    onChange={(e) => setSubcliConfig((prev) => ({ ...prev, maxRunning: Number(e.target.value) || 1 }))}
                  />
                </label>
                <label className="ch-modal-field">
                  <span>{t("team.subcli.timeoutMinutes")}</span>
                  <input
                    className="input"
                    type="number"
                    min={1}
                    max={240}
                    value={subcliConfig.timeoutMinutes ?? 60}
                    onChange={(e) => setSubcliConfig((prev) => ({ ...prev, timeoutMinutes: Number(e.target.value) || 1 }))}
                  />
                </label>
                <label className="ch-modal-field">
                  <span>{t("team.subcli.maxWrite")}</span>
                  <input
                    className="input"
                    type="number"
                    min={1}
                    max={20}
                    value={subcliConfig.maxWrite ?? 5}
                    onChange={(e) => setSubcliConfig((prev) => ({ ...prev, maxWrite: Number(e.target.value) || 1 }))}
                  />
                </label>
              </div>
            </div>

            {!validation.valid && (
              <p className="ch-modal-err" role="alert">
                {validation.error === "missing_leader"
                  ? t("team.error.missingLeader")
                  : t("team.error.duplicateSession", { term: validation.duplicateTerm ?? "" })}
              </p>
            )}

            {error && (
              <div className="ch-modal-warn" role="alert">
                <span>{error}</span>{" "}
                {staleConflict && (
                  <button type="button" className="btn" onClick={() => void loadProject()}>
                    {t("team.action.reload")}
                  </button>
                )}
              </div>
            )}

            <div className="ch-modal-foot">
              <button type="button" className="btn" disabled={saving} onClick={onClose}>
                {t("workspace.action.cancel")}
              </button>
              <button
                type="button"
                className="btn btn-primary"
                disabled={saving || !validation.valid}
                onClick={() => void handleSave()}
              >
                {t("team.action.save")}
              </button>
            </div>
          </>
        )}
    </CodingHubModal>
  );
}
