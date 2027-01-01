import { useCallback, useEffect, useRef, useState } from "react";

import type { HerdrPane } from "../../../shared/protocol.ts";
import { useT } from "../../lib/i18n.ts";
import { fetchInitializerPlugins, fetchProjectDetail, saveProjectTeam } from "./api.ts";
import { IconSelect, type IconSelectOption } from "./IconSelect.tsx";
import { isShellSession, validateTeamSeats } from "./logic.ts";
import { CodingHubModal } from "../ui/index.ts";
import type {
  CodingHubWorkspace,
  ExternalPluginSubmission,
  InitializerPluginCopyBlock,
  InitializerPluginExtension,
  InitializerPluginField,
  InitializerPluginSeatColumn,
  InitializerPluginStaticSeat,
  SubcliConfig,
  SubcliRow,
  TeamSeatDraft,
  VerifierMode,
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
const SEAT_NAME_RE = /^[a-z][a-z0-9_-]{0,31}$/;
const RESERVED_SEAT_NAMES = new Set(["human", "watchdog", "rotate", "courier", "system", "unknown", "subcli"]);

function validateSeatCodenames(seats: readonly TeamSeatDraft[]): {
  valid: boolean;
  error: "invalid_codename" | "reserved_codename" | "duplicate_codename" | null;
  offendingName?: string;
} {
  const seen = new Set<string>();
  for (const seat of seats) {
    const trimmed = seat.name.trim();
    if (!trimmed || !SEAT_NAME_RE.test(trimmed)) {
      return { valid: false, error: "invalid_codename", offendingName: trimmed || seat.position };
    }
    if (RESERVED_SEAT_NAMES.has(trimmed)) {
      return { valid: false, error: "reserved_codename", offendingName: trimmed };
    }
    if (seen.has(trimmed)) {
      return { valid: false, error: "duplicate_codename", offendingName: trimmed };
    }
    seen.add(trimmed);
  }
  return { valid: true, error: null };
}

function collectActiveExternalSeatDrafts(
  plugins: readonly InitializerPluginExtension[],
  getState: (name: string) => ExternalPluginFormState,
): TeamSeatDraft[] {
  const out: TeamSeatDraft[] = [];
  for (const plugin of plugins) {
    if ((plugin.seatColumns?.length ?? 0) === 0) continue;
    const state = getState(plugin.pluginName);
    if (!state.enabled) continue;
    const { nameKey, posKey } = externalSeatColumnKeys(plugin);
    if (!nameKey) continue;
    const rows = Array.isArray(state.seats) ? state.seats : [];
    for (const row of rows) {
      const rec = isPlainRecord(row) ? row : {};
      const rawName = rec[nameKey];
      const name = typeof rawName === "string" ? rawName : String(rawName ?? "");
      const posRaw = externalRowPosition(rec, posKey);
      const position: TeamSeatDraft["position"] =
        posRaw === "leader" || posRaw === "architect" || posRaw === "verifier" || posRaw === "supervisor"
          ? posRaw
          : "supervisor";
      out.push({ name, position, hcTerm: "" });
    }
  }
  return out;
}

function normalizeVerifierMode(raw: unknown, seats: readonly TeamSeatDraft[]): VerifierMode {
  if (raw === "standalone" || raw === "leader" || raw === "architect") {
    if (raw === "architect" && !seats.some((s) => s.position === "architect")) {
      return "leader";
    }
    return raw;
  }
  return seats.some((s) => s.position === "verifier") ? "standalone" : "leader";
}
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

interface CopyBlockSection {
  group?: string;
  items: InitializerPluginCopyBlock[];
}

function groupCopyBlocks(blocks: readonly InitializerPluginCopyBlock[]): CopyBlockSection[] {
  const sections: CopyBlockSection[] = [];
  const byGroup = new Map<string, CopyBlockSection>();
  for (const block of blocks) {
    if (block.group) {
      let section = byGroup.get(block.group);
      if (!section) {
        section = { group: block.group, items: [] };
        byGroup.set(block.group, section);
        sections.push(section);
      }
      section.items.push(block);
    } else {
      sections.push({ items: [block] });
    }
  }
  return sections;
}

async function copyTextToClipboard(text: string): Promise<boolean> {
  try {
    if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // fall through to the DOM copy command below
  }
  try {
    const textarea = document.createElement("textarea");
    textarea.value = text;
    textarea.setAttribute("readonly", "");
    textarea.style.position = "fixed";
    textarea.style.opacity = "0";
    document.body.appendChild(textarea);
    try {
      textarea.select();
      return typeof document.execCommand === "function" && document.execCommand("copy");
    } finally {
      textarea.remove();
    }
  } catch {
    return false;
  }
}

function buildInitialSeats(
  members: Array<{ name?: string; role?: string; position?: string; hcTerm?: string; runtime?: string; status?: string }>,
): TeamSeatDraft[] {
  const out: TeamSeatDraft[] = [];
  for (const m of members) {
    const pos = (m.position || m.role || "").toLowerCase();
    if (pos === "human") continue;
    if (pos === "leader" || pos === "architect" || pos === "supervisor" || pos === "verifier") {
      const name = m.name || m.role || pos;
      const term = m.hcTerm && m.hcTerm !== "—" ? m.hcTerm : "";
      out.push({ name, position: pos, hcTerm: term, runtime: m.runtime, status: m.status });
    }
  }
  if (!out.some((s) => s.position === "leader")) {
    out.unshift({ name: "leader", position: "leader", hcTerm: "" });
  }
  return out;
}

interface ExternalPluginFormState {
  enabled: boolean;
  config: Record<string, unknown>;
  seats: unknown[];
}

const EMPTY_EXTERNAL_PLUGIN_STATE: ExternalPluginFormState = {
  enabled: false,
  config: {},
  seats: [],
};

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

function fieldDefaultValue(field: InitializerPluginField): unknown {
  if (field.default !== undefined) return field.default;
  if (field.type === "checkbox") return false;
  if (field.type === "select") {
    const first = normalizeFieldOption(field.options?.[0]);
    return first ? first.value : "";
  }
  return "";
}

function normalizeFieldOption(
  option: string | { value: string; label?: string; title?: string; id?: string } | undefined,
): { value: string; label: string } | null {
  if (typeof option === "string") return { value: option, label: option };
  if (isPlainRecord(option)) {
    const value = typeof option.value === "string"
      ? option.value
      : (typeof option.id === "string" ? option.id : "");
    if (!value) return null;
    const label = typeof option.label === "string" && option.label
      ? option.label
      : (typeof option.title === "string" && option.title ? option.title : value);
    return { value, label };
  }
  return null;
}

function fieldSelectOptions(field: InitializerPluginField): Array<{ value: string; label: string }> {
  return (field.options ?? [])
    .map((opt) => normalizeFieldOption(opt))
    .filter((opt): opt is { value: string; label: string } => opt !== null);
}

/**
 * 通用置灰判定：field.disabledWhen 中任意键的取值数组命中当前行对应字段值时返回 true。
 * disabledWhen 非纯对象、其值为非数组或当前行缺失该键时忽略对应规则。
 */
export function isPluginFieldDisabled(
  field: InitializerPluginSeatColumn,
  seatRow: Record<string, unknown>,
): boolean {
  const rules = field?.disabledWhen;
  if (!isPlainRecord(rules)) return false;
  for (const [key, values] of Object.entries(rules)) {
    if (!Array.isArray(values)) continue;
    const current = seatRow?.[key];
    if (typeof current === "string" && values.includes(current)) return true;
    if (
      (typeof current === "number" || typeof current === "boolean")
      && values.includes(String(current))
    ) {
      return true;
    }
  }
  return false;
}

function columnDefaultValue(col: InitializerPluginSeatColumn): unknown {
  if (col.default !== undefined) return col.default;
  if (col.type === "boolean") return false;
  if (Array.isArray(col.enum) && col.enum.length > 0) return col.enum[0];
  return "";
}

function staticSeatId(seat: InitializerPluginStaticSeat): string {
  return (seat.id ?? seat.name ?? seat.key ?? "").trim();
}

function staticSeatLabel(seat: InitializerPluginStaticSeat): string {
  return seat.label ?? seat.title ?? seat.name ?? seat.id ?? seat.key ?? "";
}

function externalSeatId(raw: unknown): string {
  if (typeof raw === "string") return raw.trim();
  if (!isPlainRecord(raw)) return "";
  for (const key of ["id", "name", "key"]) {
    if (typeof raw[key] === "string" && raw[key].trim()) return raw[key].trim();
  }
  return "";
}

interface ExternalSeatColumnKeys {
  posKey: string | null;
  nameKey: string | null;
}

function externalSeatColumnKeys(plugin: InitializerPluginExtension): ExternalSeatColumnKeys {
  const cols = plugin.seatColumns ?? [];
  const posCol = cols.find((c) => c.key === "position" || c.key === "role")
    ?? cols.find((c) => Array.isArray(c.enum) && c.enum.some((v) => v === "architect" || v === "verifier" || v === "supervisor"));
  const nameCol = cols.find((c) => c.key === "name" || c.key === "id")
    ?? cols.find((c) => c.key !== posCol?.key && !(Array.isArray(c.enum) && c.enum.length > 0))
    ?? cols.find((c) => c.key !== posCol?.key);
  return { posKey: posCol?.key ?? null, nameKey: nameCol?.key ?? null };
}

/**
 * Stage 166 M5-2: 前端双保险中性过滤——仅渲染声明了项目级配置字段、动态/静态席位或复制块的插件，
 * 排除纯全局开关型插件（零插件名硬编码）。
 */
export function isRenderableExternalPlugin(plugin: InitializerPluginExtension): boolean {
  return (
    (plugin.fields?.length ?? 0) > 0 ||
    (plugin.seatColumns?.length ?? 0) > 0 ||
    (plugin.seats?.length ?? 0) > 0 ||
    (plugin.initialState?.copyBlocks?.length ?? 0) > 0
  );
}

function pickExternalSeatPlugin(plugins: readonly InitializerPluginExtension[]): InitializerPluginExtension | null {
  for (const plugin of plugins) {
    if ((plugin.seatColumns?.length ?? 0) === 0) continue;
    const { posKey } = externalSeatColumnKeys(plugin);
    if (posKey) return plugin;
  }
  return null;
}

function externalRowPosition(row: unknown, posKey: string | null): string {
  if (!isPlainRecord(row)) return "";
  if (posKey && typeof row[posKey] === "string") return row[posKey].trim().toLowerCase();
  for (const key of ["position", "role"]) {
    if (typeof row[key] === "string") return row[key].trim().toLowerCase();
  }
  return "";
}

function buildSyncedExternalSeatRow(
  plugin: InitializerPluginExtension,
  position: string,
  seatName: string,
): Record<string, unknown> {
  const row: Record<string, unknown> = {};
  for (const col of plugin.seatColumns) row[col.key] = columnDefaultValue(col);
  const { posKey, nameKey } = externalSeatColumnKeys(plugin);
  if (posKey) row[posKey] = position;
  if (nameKey) row[nameKey] = seatName;
  return row;
}

function syncExternalSeatRowState(
  prev: ExternalPluginFormState,
  plugin: InitializerPluginExtension,
  position: string,
  seatName: string,
): ExternalPluginFormState {
  const { posKey, nameKey } = externalSeatColumnKeys(plugin);
  const rows = Array.isArray(prev.seats) ? prev.seats.map((r) => (isPlainRecord(r) ? { ...r } : {})) : [];
  let found = false;
  const next = rows.map((row) => {
    if (externalRowPosition(row, posKey) === position) {
      found = true;
      if (nameKey) row[nameKey] = seatName;
    }
    return row;
  });
  if (!found) next.push(buildSyncedExternalSeatRow(plugin, position, seatName));
  return { ...prev, enabled: true, seats: next };
}

function removeExternalRowsByPositionState(
  prev: ExternalPluginFormState,
  plugin: InitializerPluginExtension,
  position: string,
): ExternalPluginFormState {
  const { posKey } = externalSeatColumnKeys(plugin);
  return {
    ...prev,
    seats: (Array.isArray(prev.seats) ? prev.seats : []).filter(
      (row) => externalRowPosition(row, posKey) !== position,
    ),
  };
}

function externalRowSessionToken(row: unknown): string {
  if (!isPlainRecord(row)) return "";
  for (const key of ["sessionId", "session_id", "chatId", "chat_id"]) {
    const value = row[key];
    if (typeof value === "string" && value.trim()) return value.trim();
    if (typeof value === "number" && Number.isFinite(value)) return String(value);
  }
  return "";
}

function buildInitialExternalState(
  plugins: readonly InitializerPluginExtension[],
): Record<string, ExternalPluginFormState> {
  const out: Record<string, ExternalPluginFormState> = {};
  for (const plugin of plugins) {
    const init = plugin.initialState;
    const enabled = init?.enabled === true;
    const config: Record<string, unknown> = init && isPlainRecord(init.config) ? { ...init.config } : {};
    let selectedSeats: unknown[];
    if (plugin.seatColumns.length > 0) {
      const rawRows = init && Array.isArray(init.seats) ? init.seats : [];
      selectedSeats = rawRows.map((row) => (isPlainRecord(row) ? { ...row } : {}));
    } else if (init && Array.isArray(init.seats) && init.seats.length > 0) {
      selectedSeats = init.seats.map(externalSeatId).filter(Boolean);
    } else {
      selectedSeats = plugin.seats
        .filter((seat) => seat.defaultEnabled === true)
        .map(staticSeatId)
        .filter(Boolean);
    }
    out[plugin.pluginName] = { enabled, config, seats: selectedSeats };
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
  const [verifierMode, setVerifierMode] = useState<VerifierMode>("leader");
  const [seats, setSeats] = useState<TeamSeatDraft[]>([]);
  const [subcliConfig, setSubcliConfig] = useState<SubcliConfig>({});
  const [subcliClis, setSubcliClis] = useState<string[]>(DEFAULT_SUBCLI_CLIS);
  const [subcliDrafts, setSubcliDrafts] = useState<Record<string, SeatSubcliDraft>>({});
  const [plugins, setPlugins] = useState<InitializerPluginExtension[]>([]);
  const [externalState, setExternalState] = useState<Record<string, ExternalPluginFormState>>({});
  const [externalRun, setExternalRun] = useState<{ architect: boolean; verifier: boolean }>({
    architect: false,
    verifier: false,
  });
  const [error, setError] = useState<string | null>(null);
  const [staleConflict, setStaleConflict] = useState(false);
  const [copiedCopyKey, setCopiedCopyKey] = useState<string | null>(null);
  const [prereqAlertPlugins, setPrereqAlertPlugins] = useState<Record<string, boolean>>({});
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => () => {
    if (copyTimerRef.current !== null) clearTimeout(copyTimerRef.current);
  }, []);

  const handleCopyBlock = (copyKey: string, content: string) => {
    void copyTextToClipboard(content).then((ok) => {
      if (!ok) return;
      setCopiedCopyKey(copyKey);
      if (copyTimerRef.current !== null) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => {
        copyTimerRef.current = null;
        setCopiedCopyKey((prev) => (prev === copyKey ? null : prev));
      }, 2000);
    });
  };

  const loadProject = useCallback(async () => {
    if (!workspace) return;
    setLoading(true);
    setError(null);
    setStaleConflict(false);
    const [res, pluginList] = await Promise.all([
      fetchProjectDetail(workspace.dir),
      fetchInitializerPlugins(workspace.dir),
    ]);
    setLoading(false);
    setPlugins(pluginList);
    const initialExternal = buildInitialExternalState(pluginList);
    if (!res.ok || !res.data) {
      setExternalState(initialExternal);
      setError(res.error || t("team.error.loadFailed"));
      return;
    }
    const nextSeats = buildInitialSeats(res.data.members ?? []);
    const clis = Array.isArray(res.data.subcliClis) && res.data.subcliClis.length > 0
      ? res.data.subcliClis
      : DEFAULT_SUBCLI_CLIS;
    const existingRows = Array.isArray(res.data.subclis) ? res.data.subclis : [];
    let nextVerifierMode = normalizeVerifierMode(res.data.verifierMode, nextSeats);
    let nextExternalState = initialExternal;
    const nextExternalRun = { architect: false, verifier: false };
    const extPlugin = pickExternalSeatPlugin(pluginList);
    if (extPlugin) {
      const state = initialExternal[extPlugin.pluginName];
      if (state) {
        const { posKey, nameKey } = externalSeatColumnKeys(extPlugin);
        const rows = Array.isArray(state.seats)
          ? state.seats.map((raw) => (isPlainRecord(raw) ? { ...raw } : {}))
          : [];
        const archIdx = rows.findIndex((row) => externalRowPosition(row, posKey) === "architect");
        const verIdx = rows.findIndex((row) => externalRowPosition(row, posKey) === "verifier");
        let changed = false;
        if (archIdx >= 0 && !nextSeats.some((seat) => seat.position === "architect")) {
          const row = rows[archIdx]!;
          const rowName = nameKey ? String(row[nameKey] ?? "").trim() : "";
          nextSeats.push({ name: rowName || "architect", position: "architect", hcTerm: "" });
          nextExternalRun.architect = true;
          changed = true;
        }
        if (verIdx >= 0 && !nextSeats.some((seat) => seat.position === "verifier")) {
          const verRow = rows[verIdx]!;
          const archRow = archIdx >= 0 ? rows[archIdx]! : null;
          const archSession = externalRowSessionToken(archRow);
          const verSession = externalRowSessionToken(verRow);
          const sameSession = Boolean(archSession && verSession && archSession === verSession);
          const hasArchitect = nextSeats.some((seat) => seat.position === "architect");
          if (hasArchitect && sameSession) {
            nextVerifierMode = "architect";
            rows.splice(verIdx, 1);
            changed = true;
          } else {
            const rowName = nameKey ? String(verRow[nameKey] ?? "").trim() : "";
            nextSeats.push({ name: rowName || "verifier", position: "verifier", hcTerm: "" });
            nextVerifierMode = "standalone";
            nextExternalRun.verifier = true;
            changed = true;
          }
        }
        if (res.data.verifierMode === "architect" && nextSeats.some((seat) => seat.position === "architect")) {
          nextVerifierMode = "architect";
        }
        if (changed) {
          nextExternalState = {
            ...initialExternal,
            [extPlugin.pluginName]: { ...state, enabled: true, seats: rows },
          };
        }
      }
    }
    if (nextVerifierMode === "architect" && !nextSeats.some((seat) => seat.position === "architect")) {
      nextVerifierMode = "leader";
    }
    if (!nextSeats.some((seat) => seat.position === "verifier")) {
      nextSeats.push({ name: "verifier", position: "verifier", hcTerm: "" });
    }
    setExternalState(nextExternalState);
    setExternalRun(nextExternalRun);
    setRosterHash(res.data.rosterHash ?? workspace.rosterHash ?? null);
    setFullAccess(res.data.fullAccess !== false);
    setVerifierMode(nextVerifierMode);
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

  const externalSeatPlugin = pickExternalSeatPlugin(plugins);
  const externalPluginTitle = externalSeatPlugin ? (externalSeatPlugin.title || externalSeatPlugin.pluginName) : "";
  const externalPluginBlocked = externalSeatPlugin?.initialState?.prerequisites?.ready === false;
  const sharedVerifier = verifierMode !== "standalone";
  const isSeatExternal = (seat: TeamSeatDraft): boolean => {
    if (seat.position === "architect") return externalRun.architect;
    if (seat.position === "verifier") return verifierMode === "standalone" && externalRun.verifier;
    return false;
  };
  const isLocalMemberSeat = (seat: TeamSeatDraft): boolean => {
    if (seat.position === "verifier" && sharedVerifier) return false;
    if (isSeatExternal(seat)) return false;
    return true;
  };
  const localSeats = seats.filter(isLocalMemberSeat);
  const activeExternalSeatDrafts = collectActiveExternalSeatDrafts(
    plugins,
    (name) => externalState[name] ?? EMPTY_EXTERNAL_PLUGIN_STATE,
  );
  const validation = validateTeamSeats(localSeats);
  const codenameValidation = validateSeatCodenames([...localSeats, ...activeExternalSeatDrafts]);
  const canSave = validation.valid && codenameValidation.valid;
  const supervisors = seats.filter((s) => s.position === "supervisor");
  const hasArchitect = seats.some((s) => s.position === "architect");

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

  const getExternalState = (name: string): ExternalPluginFormState =>
    externalState[name] ?? EMPTY_EXTERNAL_PLUGIN_STATE;

  const updateExternalState = (
    name: string,
    updater: (prev: ExternalPluginFormState) => ExternalPluginFormState,
  ) => {
    setExternalState((prev) => ({
      ...prev,
      [name]: updater(prev[name] ?? EMPTY_EXTERNAL_PLUGIN_STATE),
    }));
  };

  const setExternalEnabled = (name: string, enabled: boolean) => {
    updateExternalState(name, (prev) => ({ ...prev, enabled }));
  };

  const setExternalField = (name: string, key: string, value: unknown) => {
    updateExternalState(name, (prev) => ({ ...prev, config: { ...prev.config, [key]: value } }));
  };

  const syncExternalSeatName = (position: "architect" | "verifier", name: string) => {
    if (!externalSeatPlugin) return;
    updateExternalState(externalSeatPlugin.pluginName, (prev) =>
      syncExternalSeatRowState(prev, externalSeatPlugin, position, name),
    );
  };

  const handleToggleSeatExternal = (position: "architect" | "verifier", checked: boolean) => {
    const plugin = externalSeatPlugin;
    if (!plugin) return;
    if (checked) {
      if (externalPluginBlocked) return;
      const seatName = seats.find((seat) => seat.position === position)?.name ?? position;
      setExternalRun((prev) => ({ ...prev, [position]: true }));
      updateExternalState(plugin.pluginName, (prev) =>
        syncExternalSeatRowState(prev, plugin, position, seatName),
      );
    } else {
      setExternalRun((prev) => ({ ...prev, [position]: false }));
      updateExternalState(plugin.pluginName, (prev) =>
        removeExternalRowsByPositionState(prev, plugin, position),
      );
    }
    setSeats((prev) => prev.map((seat) => (
      seat.position === position ? { ...seat, hcTerm: "" } : seat
    )));
  };

  const handleExternalPluginToggle = (
    plugin: InitializerPluginExtension,
    checked: boolean,
    prereqBlocked: boolean,
  ) => {
    if (prereqBlocked && checked) {
      setPrereqAlertPlugins((prev) => ({ ...prev, [plugin.pluginName]: true }));
      return;
    }
    if (checked) {
      setExternalEnabled(plugin.pluginName, true);
      return;
    }
    if (externalSeatPlugin && plugin.pluginName === externalSeatPlugin.pluginName) {
      setExternalRun((prev) => ({ ...prev, architect: false, verifier: false }));
      updateExternalState(plugin.pluginName, (prev) => {
        const { posKey } = externalSeatColumnKeys(plugin);
        const rows = (Array.isArray(prev.seats) ? prev.seats : []).filter((row) => {
          const pos = externalRowPosition(row, posKey);
          return pos !== "architect" && pos !== "verifier";
        });
        return { ...prev, enabled: false, seats: rows };
      });
      setSeats((prev) => prev.map((seat) => (
        seat.position === "architect" || seat.position === "verifier" ? { ...seat, hcTerm: "" } : seat
      )));
    } else {
      setExternalEnabled(plugin.pluginName, false);
    }
  };

  const updateSeatTerm = (index: number, nextTerm: string) => {
    setSeats((prev) => prev.map((seat, idx) => (idx === index ? { ...seat, hcTerm: nextTerm } : seat)));
  };

  const updateSeatName = (index: number, nextNameRaw: string) => {
    const nextName = nextNameRaw.trimStart();
    const target = seats[index];
    const prevName = target?.name;
    setSeats((prev) => prev.map((seat, idx) => (idx === index ? { ...seat, name: nextName } : seat)));
    if (target?.position === "architect" && externalRun.architect) {
      syncExternalSeatName("architect", nextName);
    } else if (target?.position === "verifier" && verifierMode === "standalone" && externalRun.verifier) {
      syncExternalSeatName("verifier", nextName);
    }
    if (prevName && nextName && prevName !== nextName) {
      setSubcliDrafts((prev) => {
        const existing = prev[prevName];
        if (!existing || prev[nextName]) return prev;
        const copy = { ...prev };
        copy[nextName] = existing;
        delete copy[prevName];
        return copy;
      });
    }
  };

  const addSupervisor = () => {
    if (supervisors.length >= 3) return;
    const used = new Set(seats.map((s) => s.name));
    const candidates = ["supervisor", "supervisor2", "supervisor3"];
    const nextName = candidates.find((n) => !used.has(n)) ?? `supervisor${supervisors.length + 1}`;
    setSeats((prev) => [...prev, { name: nextName, position: "supervisor", hcTerm: "" }]);
  };

  const removeSeat = (index: number) => {
    const target = seats[index];
    if (target?.position === "verifier") return;
    setSeats((prev) => prev.filter((_, idx) => idx !== index));
    if (target?.position === "architect") {
      if (externalSeatPlugin && externalRun.architect) {
        updateExternalState(externalSeatPlugin.pluginName, (prev) =>
          removeExternalRowsByPositionState(prev, externalSeatPlugin, "architect"),
        );
      }
      setExternalRun((prev) => ({ ...prev, architect: false }));
      if (verifierMode === "architect") setVerifierMode("leader");
    }
  };

  const selectVerifierMode = (nextMode: VerifierMode) => {
    if (nextMode === "architect" && !hasArchitect) return;
    setVerifierMode(nextMode);
    if (nextMode === "standalone") {
      setSeats((prev) => (
        prev.some((s) => s.position === "verifier")
          ? prev
          : [...prev, { name: "verifier", position: "verifier", hcTerm: "" }]
      ));
    } else {
      if (externalSeatPlugin && externalRun.verifier) {
        updateExternalState(externalSeatPlugin.pluginName, (prev) =>
          removeExternalRowsByPositionState(prev, externalSeatPlugin, "verifier"),
        );
      }
      setExternalRun((prev) => ({ ...prev, verifier: false }));
    }
  };

  const toggleArchitect = () => {
    if (hasArchitect) {
      setSeats((prev) => prev.filter((s) => s.position !== "architect"));
      if (externalSeatPlugin && externalRun.architect) {
        updateExternalState(externalSeatPlugin.pluginName, (prev) =>
          removeExternalRowsByPositionState(prev, externalSeatPlugin, "architect"),
        );
      }
      setExternalRun((prev) => ({ ...prev, architect: false }));
      if (verifierMode === "architect") setVerifierMode("leader");
    } else {
      setSeats((prev) => (
        prev.some((s) => s.position === "architect")
          ? prev
          : [...prev, { name: "architect", position: "architect", hcTerm: "" }]
      ));
    }
  };

  const addExternalSeatRow = (plugin: InitializerPluginExtension) => {
    const row: Record<string, unknown> = {};
    for (const col of plugin.seatColumns) row[col.key] = columnDefaultValue(col);
    const { posKey } = externalSeatColumnKeys(plugin);
    if (posKey) row[posKey] = "supervisor";
    updateExternalState(plugin.pluginName, (prev) => ({ ...prev, seats: [...prev.seats, row] }));
  };

  const removeExternalSeatRow = (name: string, index: number) => {
    updateExternalState(name, (prev) => ({
      ...prev,
      seats: prev.seats.filter((_, idx) => idx !== index),
    }));
  };

  const setExternalSeatCell = (name: string, index: number, key: string, value: unknown) => {
    const isSeatPluginEdit = Boolean(externalSeatPlugin && name === externalSeatPlugin.pluginName);
    const pluginSeatKeys = isSeatPluginEdit && externalSeatPlugin
      ? externalSeatColumnKeys(externalSeatPlugin)
      : null;
    const isNameEdit = Boolean(pluginSeatKeys?.nameKey && key === pluginSeatKeys.nameKey);
    const nextValue = isNameEdit
      ? (typeof value === "string" ? value.trimStart() : String(value ?? ""))
      : value;
    const currentRow = externalState[name]?.seats[index];
    updateExternalState(name, (prev) => ({
      ...prev,
      seats: prev.seats.map((row, idx) => {
        if (idx !== index) return row;
        const rec = isPlainRecord(row) ? row : {};
        return { ...rec, [key]: nextValue };
      }),
    }));
    if (!isNameEdit || !pluginSeatKeys) return;
    const nextName = String(nextValue);
    const rowPos = externalRowPosition(currentRow, pluginSeatKeys.posKey);
    const isSyncedArchitect = rowPos === "architect" && externalRun.architect;
    const isSyncedVerifier = rowPos === "verifier" && verifierMode === "standalone" && externalRun.verifier;
    if (!isSyncedArchitect && !isSyncedVerifier) return;
    const prevName = seats.find((seat) => seat.position === rowPos)?.name;
    setSeats((prev) => prev.map((seat) => (seat.position === rowPos ? { ...seat, name: nextName } : seat)));
    if (prevName && nextName && prevName !== nextName) {
      setSubcliDrafts((prev) => {
        const existing = prev[prevName];
        if (!existing || prev[nextName]) return prev;
        const copy = { ...prev };
        copy[nextName] = existing;
        delete copy[prevName];
        return copy;
      });
    }
  };

  const toggleStaticExternalSeat = (name: string, seatId: string, checked: boolean) => {
    updateExternalState(name, (prev) => {
      const cur = new Set(prev.seats.map(externalSeatId).filter(Boolean));
      if (checked) cur.add(seatId);
      else cur.delete(seatId);
      return { ...prev, seats: [...cur] };
    });
  };

  const renderablePlugins = plugins.filter(isRenderableExternalPlugin);

  const buildExternalPluginsPayload = (): ExternalPluginSubmission[] => {
    const out: ExternalPluginSubmission[] = [];
    for (const plugin of renderablePlugins) {
      const state = externalState[plugin.pluginName];
      if (!state || !state.enabled) continue;
      const config: Record<string, unknown> = { ...state.config };
      for (const field of plugin.fields) {
        if (!Object.prototype.hasOwnProperty.call(config, field.key)) {
          config[field.key] = fieldDefaultValue(field);
        }
      }
      let externalSeats: unknown[];
      if (plugin.seatColumns.length > 0) {
        const { posKey } = externalSeatColumnKeys(plugin);
        const isSeatPlugin = externalSeatPlugin?.pluginName === plugin.pluginName;
        const rows = (Array.isArray(state.seats) ? state.seats : []).filter((rawRow) => {
          const pos = externalRowPosition(rawRow, posKey);
          if (pos === "architect") return isSeatPlugin && externalRun.architect;
          if (pos === "verifier") {
            return isSeatPlugin && verifierMode === "standalone" && externalRun.verifier;
          }
          return true;
        });
        externalSeats = rows.map((rawRow) => {
          const row = isPlainRecord(rawRow) ? rawRow : {};
          const outRow: Record<string, unknown> = {};
          for (const col of plugin.seatColumns) {
            outRow[col.key] = Object.prototype.hasOwnProperty.call(row, col.key)
              ? row[col.key]
              : columnDefaultValue(col);
          }
          return outRow;
        });
      } else {
        externalSeats = (Array.isArray(state.seats) ? state.seats : [])
          .map(externalSeatId)
          .filter(Boolean);
      }
      out.push({ pluginName: plugin.pluginName, enabled: true, config, externalSeats });
    }
    return out;
  };

  const buildSubclisPayload = (): SubcliRow[] => {
    const out: SubcliRow[] = [];
    for (const seat of localSeats) {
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
    if (!canSave) return;
    setSaving(true);
    setError(null);
    setStaleConflict(false);
    try {
      // ⑧ 7320 保存时绝不发送 worktreeSeed 及其别名字段
      const cleanSubcliConfig = stripWorktreeSeedFields(subcliConfig);
      const externalPlugins = buildExternalPluginsPayload();
      const res = await saveProjectTeam({
        dir: workspace.dir,
        mode: "M",
        fullAccess,
        verifierMode,
        ifMatch: rosterHash,
        members: localSeats.map((s) => ({
          name: s.name.trim(),
          role: s.name.trim(),
          position: s.position,
          hcTerm: s.hcTerm.trim() || "—",
          ...(s.runtime ? { runtime: s.runtime } : {}),
          status: s.status,
        })),
        subcliConfig: cleanSubcliConfig,
        subclis: buildSubclisPayload(),
        ...(externalPlugins.length > 0 ? { externalPlugins } : {}),
      });
      if (res.status === 409 && res.code === "roster_changed") {
        setStaleConflict(true);
        setError(t("team.error.rosterChanged"));
        return;
      }
      if (!res.ok) {
        const hookErr = res.data?.externalHookError;
        if (res.status === 502 || hookErr) {
          const details = hookErr
            ? [hookErr.pluginName?.trim(), hookErr.stderr?.trim()].filter(Boolean).join(": ")
            : "";
          const explicit = res.error && res.error !== `HTTP ${res.status}` ? res.error : "";
          const base = explicit || t("team.error.externalHookFailed");
          const message = details && !base.includes(details)
            ? `${base} (${details})`
            : base;
          setError(message);
          return;
        }
        setError(res.error || t("team.error.saveFailed"));
        return;
      }
      onSaved();
      onClose();
    } catch (err) {
      setError(err instanceof Error ? err.message : t("team.error.saveFailed"));
    } finally {
      setSaving(false);
    }
  };

  const paneOptions: IconSelectOption[] = livePanes
    .filter((pane) => !isShellSession(pane))
    .map((pane) => {
      const id = pane.label || pane.pane_id;
      const title = pane.title || pane.terminal_title_stripped || pane.pane_id;
      const icon = pane.display_agent || pane.agent || "shell";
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
                <button
                  type="button"
                  className="btn"
                  data-team-toggle-architect="1"
                  onClick={toggleArchitect}
                >
                  {hasArchitect ? t("team.removeArchitect") : t("team.addArchitect")}
                </button>
              </div>

              <div className="ch-team-verifier-group" data-team-verifier-mode={verifierMode}>
                <span>{t("team.verifierMode.label")}</span>
                <div className="ch-team-verifier-seg" role="radiogroup" aria-label={t("team.verifierMode.label")}>
                  {(["leader", "architect", "standalone"] as const).map((opt) => {
                    const isArchDisabled = opt === "architect" && !hasArchitect;
                    const active = verifierMode === opt;
                    return (
                      <button
                        key={opt}
                        type="button"
                        role="radio"
                        aria-checked={active}
                        disabled={isArchDisabled}
                        title={isArchDisabled ? t("team.verifierMode.architectDisabledHint") : undefined}
                        className={`btn${active ? " btn-primary" : ""}`}
                        data-team-verifier-option={opt}
                        onClick={() => selectVerifierMode(opt)}
                      >
                        {t(`team.verifierMode.${opt}`)}
                      </button>
                    );
                  })}
                </div>
                {!hasArchitect && (
                  <span className="ch-team-verifier-hint" data-team-verifier-arch-hint="1">
                    {t("team.verifierMode.architectDisabledHint")}
                  </span>
                )}
              </div>

              <div className="ch-team-seats-list">
                {seats.map((seat, idx) => {
                  const isSharedVerifier = seat.position === "verifier" && sharedVerifier;
                  const external = isSeatExternal(seat);
                  const hostSeat = isSharedVerifier
                    ? seats.find((s) => s.position === (verifierMode === "architect" ? "architect" : "leader"))
                    : null;
                  const hostName = hostSeat?.name ?? (verifierMode === "architect" ? "architect" : "leader");
                  const hostExternal = hostSeat ? isSeatExternal(hostSeat) : false;
                  const hostRuntime = hostExternal
                    ? t("team.external.runtimeExternal")
                    : (hostSeat?.hcTerm || t("team.unboundOption"));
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
                  const canRemove = seat.position === "architect" || seat.position === "supervisor";
                  const showExternalToggle = !isSharedVerifier
                    && (seat.position === "architect" || (seat.position === "verifier" && verifierMode === "standalone"))
                    && Boolean(externalSeatPlugin);
                  const externalChecked = seat.position === "architect"
                    ? externalRun.architect
                    : externalRun.verifier;
                  const displayMetaName = isSharedVerifier ? hostName : seat.name;
                  const rowKeyName = isSharedVerifier ? "verifier" : seat.name;
                  return (
                    <div
                      className={`ch-team-seat-card${isSharedVerifier ? " is-readonly-shared" : ""}`}
                      key={`${seat.position}-${idx}`}
                      data-seat-row={rowKeyName}
                      data-seat-shared-verifier={isSharedVerifier ? "1" : undefined}
                    >
                      {canRemove && (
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
                        <div className="ch-team-seat-meta" data-seat-meta={rowKeyName}>
                          <span className="ch-team-seat-pos" data-seat-position={seat.position}>[{seat.position}]</span>
                          <span className="ch-team-seat-name" data-seat-codename={displayMetaName}>{displayMetaName}</span>
                        </div>
                        {isSharedVerifier ? (
                          <div className="ch-team-session-select ch-team-shared-meta" data-seat-select-box={rowKeyName}>
                            <span className="ch-team-shared-hint" data-seat-shared-host={hostName}>
                              {t("team.sharedWithHost", { name: hostName })}
                            </span>
                            <span className="ch-team-shared-runtime">{hostRuntime}</span>
                          </div>
                        ) : external ? null : (
                          <div className="ch-team-session-select" data-seat-select-box={seat.name}>
                            <IconSelect
                              ariaLabel={seat.name}
                              value={seat.hcTerm}
                              options={seatSelectOptions}
                              onChange={(val) => updateSeatTerm(idx, val)}
                            />
                          </div>
                        )}
                      </div>

                      {isSharedVerifier ? (
                        <div className="ch-team-subcli-box" data-seat-subcli={rowKeyName}>
                          <label className="ch-modal-row">
                            <input
                              type="checkbox"
                              data-seat-subcli-toggle={rowKeyName}
                              checked={false}
                              disabled
                              readOnly
                            />
                            <span>{t("team.subcli.enable")}</span>
                          </label>
                        </div>
                      ) : (
                        <>
                          {seat.position !== "leader" && (
                            <label className="ch-team-codename-row">
                              <span>{t("team.codename.label")}</span>
                              <input
                                className="input ch-team-codename-input"
                                data-seat-codename-input={seat.position}
                                data-seat-codename-idx={String(idx)}
                                aria-label={`${seat.position} ${t("team.codename.label")}`}
                                value={seat.name}
                                placeholder={t("team.codename.placeholder")}
                                onChange={(e) => updateSeatName(idx, e.target.value)}
                              />
                            </label>
                          )}

                          {showExternalToggle && (
                            <label className="ch-modal-row ch-team-external-toggle">
                              <input
                                type="checkbox"
                                data-seat-external-toggle={seat.position}
                                checked={externalChecked}
                                disabled={externalPluginBlocked}
                                onChange={(e) => handleToggleSeatExternal(
                                  seat.position === "architect" ? "architect" : "verifier",
                                  e.target.checked,
                                )}
                              />
                              <span>{t("team.external.runInExternal", { plugin: externalPluginTitle })}</span>
                            </label>
                          )}

                          {!external && (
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
                          )}
                        </>
                      )}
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

            {renderablePlugins.length > 0 && (
              <div className="ch-modal-field ch-external-section" data-external-plugins-section="1">
                <strong>{t("team.external.title")}</strong>
                <p className="ch-external-desc">{t("team.external.description")}</p>
                <div className="ch-external-plugin-list">
                  {renderablePlugins.map((plugin) => {
                    const ext = getExternalState(plugin.pluginName);
                    const enabled = ext.enabled;
                    const config = ext.config;
                    const seatColumns = plugin.seatColumns ?? [];
                    const staticSeats = plugin.seats ?? [];
                    const rows = Array.isArray(ext.seats)
                      ? ext.seats.map((raw) => (isPlainRecord(raw) ? raw : {}))
                      : [];
                    const pluginSeatKeys = externalSeatColumnKeys(plugin);
                    const isSeatPlugin = externalSeatPlugin?.pluginName === plugin.pluginName;
                    const selectedStatic = new Set(
                      Array.isArray(ext.seats) ? ext.seats.map(externalSeatId).filter(Boolean) : [],
                    );
                    const prerequisites = plugin.initialState?.prerequisites;
                    const prereqBlocked = prerequisites?.ready === false;
                    const prereqMissing = prerequisites?.missing ?? [];
                    const prereqGuide = prerequisites?.guide ?? "";
                    return (
                      <div className="ch-external-plugin-card" data-external-plugin={plugin.pluginName} key={plugin.pluginName}>
                        <label className="ch-modal-row ch-external-plugin-head">
                          <input
                            type="checkbox"
                            data-external-plugin-toggle={plugin.pluginName}
                            checked={enabled}
                            onChange={(e) => handleExternalPluginToggle(plugin, e.target.checked, prereqBlocked)}
                          />
                          <span className="ch-external-enable-label">{t("team.external.enable")}</span>
                          <strong>{plugin.title || plugin.pluginName}</strong>
                          <span className="ch-external-plugin-name">{plugin.pluginName}</span>
                        </label>
                        {prereqBlocked && prereqAlertPlugins[plugin.pluginName] && (
                          <div
                            className="ch-external-prereq-alert"
                            role="alert"
                            data-external-prereq-alert={plugin.pluginName}
                          >
                            <strong>{t("team.external.prereqBlockedTitle")}</strong>
                            <div className="ch-external-prereq-missing">
                              <span>{t("team.external.prereqMissingLabel")}</span>
                              <ul>
                                {prereqMissing.map((item, idx) => (
                                  <li key={`${plugin.pluginName}:${idx}`}>{item}</li>
                                ))}
                              </ul>
                            </div>
                            {prereqGuide && (
                              <div className="ch-external-prereq-guide">
                                <span>{t("team.external.prereqGuideLabel")}</span>
                                <p>{prereqGuide}</p>
                              </div>
                            )}
                          </div>
                        )}
                        {plugin.description && (
                          <p className="ch-external-desc" data-external-plugin-description={plugin.pluginName}>
                            {plugin.description}
                          </p>
                        )}
                        {enabled && (
                          <>
                            {plugin.fields.length > 0 && (
                              <div className="ch-external-fields" data-external-fields={plugin.pluginName}>
                                {plugin.fields.map((field) => {
                                  const rawVal = Object.prototype.hasOwnProperty.call(config, field.key)
                                    ? config[field.key]
                                    : fieldDefaultValue(field);
                                  const fieldKey = `${plugin.pluginName}:${field.key}`;
                                  const labelText = `${field.label || field.key}${field.required ? " *" : ""}`;
                                  if (field.type === "checkbox") {
                                    return (
                                      <label className="ch-modal-row ch-external-field-check" key={field.key}>
                                        <input
                                          type="checkbox"
                                          data-external-field={fieldKey}
                                          checked={rawVal === true || rawVal === "true"}
                                          onChange={(e) => setExternalField(plugin.pluginName, field.key, e.target.checked)}
                                        />
                                        <span>{labelText}</span>
                                      </label>
                                    );
                                  }
                                  if (field.type === "select") {
                                    return (
                                      <label className="ch-modal-field" key={field.key}>
                                        <span>{labelText}</span>
                                        <select
                                          className="select"
                                          data-external-field={fieldKey}
                                          value={String(rawVal ?? "")}
                                          onChange={(e) => setExternalField(plugin.pluginName, field.key, e.target.value)}
                                        >
                                          {fieldSelectOptions(field).map((opt) => (
                                            <option key={opt.value} value={opt.value}>{opt.label}</option>
                                          ))}
                                        </select>
                                      </label>
                                    );
                                  }
                                  if (field.type === "textarea") {
                                    return (
                                      <label className="ch-modal-field" key={field.key}>
                                        <span>{labelText}</span>
                                        <textarea
                                          className="input"
                                          data-external-field={fieldKey}
                                          value={String(rawVal ?? "")}
                                          placeholder={field.placeholder}
                                          onChange={(e) => setExternalField(plugin.pluginName, field.key, e.target.value)}
                                        />
                                      </label>
                                    );
                                  }
                                  const inputType = field.type === "number"
                                    ? "number"
                                    : (field.type === "password" ? "password" : "text");
                                  return (
                                    <label className="ch-modal-field" key={field.key}>
                                      <span>{labelText}</span>
                                      <input
                                        className="input"
                                        type={inputType}
                                        data-external-field={fieldKey}
                                        value={String(rawVal ?? "")}
                                        placeholder={field.placeholder}
                                        onChange={(e) => setExternalField(plugin.pluginName, field.key, e.target.value)}
                                      />
                                    </label>
                                  );
                                })}
                              </div>
                            )}
                            {seatColumns.length > 0 && (
                              <div className="ch-external-seats" data-external-seats={plugin.pluginName} data-external-seat-mode="dynamic">
                                <div className="ch-external-seats-head">{t("team.external.seatsTitle")}</div>
                                <div className="ch-external-seat-table-wrap" data-external-seat-table={plugin.pluginName}>
                                  <table className="ch-external-seat-table">
                                    <thead>
                                      <tr>
                                        {seatColumns.map((col) => (
                                          <th key={col.key}>{`${col.title || col.key}${col.required ? " *" : ""}`}</th>
                                        ))}
                                        <th />
                                      </tr>
                                    </thead>
                                    <tbody>
                                      {rows.length === 0 ? (
                                        <tr>
                                          <td colSpan={seatColumns.length + 1} className="ch-external-seat-empty" data-external-seat-empty="1">
                                            {t("team.external.empty")}
                                          </td>
                                        </tr>
                                      ) : rows.map((row, idx) => {
                                        const rowPos = externalRowPosition(row, pluginSeatKeys.posKey);
                                        const syncedPosition = isSeatPlugin
                                          ? (rowPos === "architect" && externalRun.architect
                                            ? "architect"
                                            : (rowPos === "verifier" && verifierMode === "standalone" && externalRun.verifier
                                              ? "verifier"
                                              : null))
                                          : null;
                                        const isCoVerifier = syncedPosition === "architect" && verifierMode === "architect";
                                        return (
                                          <tr
                                            key={idx}
                                            data-external-seat-row={idx}
                                            data-external-seat-synced={syncedPosition ?? undefined}
                                          >
                                            {seatColumns.map((col) => {
                                              const hasVal = Object.prototype.hasOwnProperty.call(row, col.key);
                                              const val = hasVal ? row[col.key] : columnDefaultValue(col);
                                              const cellKey = `${plugin.pluginName}:${idx}:${col.key}`;
                                              const isPosCell = col.key === pluginSeatKeys.posKey;
                                              const isSyncedCell = Boolean(syncedPosition) && isPosCell;
                                              const coBadge = isCoVerifier && isPosCell
                                                ? (
                                                  <span className="ch-external-seat-co-verifier" data-external-seat-co-verifier="1">
                                                    {t("team.external.coVerifier")}
                                                  </span>
                                                )
                                                : null;
                                              const cellDisabled = isPluginFieldDisabled(col, row);
                                              // 通用只读（col.readOnly）与 disabledWhen（cellDisabled）统一经 disabled 生效；
                                              // 同步行仅锁定职位列（isSyncedCell：职位），代号列与其余参数列保持可编辑。
                                              const controlGreyed = Boolean(col.readOnly) || cellDisabled;
                                              if (col.type === "boolean") {
                                                return (
                                                  <td key={col.key}>
                                                    <input
                                                      type="checkbox"
                                                      className={controlGreyed ? "ch-external-seat-cell-disabled" : undefined}
                                                      style={controlGreyed ? { opacity: 0.5 } : undefined}
                                                      data-external-seat-cell={cellKey}
                                                      data-external-seat-cell-disabled={controlGreyed ? "1" : undefined}
                                                      aria-label={`${col.title || col.key} ${idx + 1}`}
                                                      checked={val === true || val === "true"}
                                                      disabled={Boolean(col.readOnly) || cellDisabled || isSyncedCell}
                                                      onChange={(e) => setExternalSeatCell(plugin.pluginName, idx, col.key, e.target.checked)}
                                                    />
                                                    {coBadge}
                                                  </td>
                                                );
                                              }
                                              if (Array.isArray(col.enum) && col.enum.length > 0) {
                                                let enumOptions = col.enum;
                                                if (!syncedPosition && isPosCell) {
                                                  enumOptions = col.enum.filter((opt) => opt !== "architect" && opt !== "verifier");
                                                  const curVal = String(val ?? "");
                                                  if (curVal && !enumOptions.includes(curVal)) {
                                                    enumOptions = [curVal, ...enumOptions];
                                                  }
                                                  if (enumOptions.length === 0) enumOptions = ["supervisor"];
                                                }
                                                return (
                                                  <td key={col.key}>
                                                    <select
                                                      className={controlGreyed ? "select ch-external-seat-cell-disabled" : "select"}
                                                      style={controlGreyed ? { opacity: 0.5 } : undefined}
                                                      data-external-seat-cell={cellKey}
                                                      data-external-seat-cell-disabled={controlGreyed ? "1" : undefined}
                                                      aria-label={`${col.title || col.key} ${idx + 1}`}
                                                      value={String(val ?? "")}
                                                      disabled={Boolean(col.readOnly) || cellDisabled || isSyncedCell}
                                                      onChange={(e) => setExternalSeatCell(plugin.pluginName, idx, col.key, e.target.value)}
                                                    >
                                                      {enumOptions.map((opt) => (
                                                        <option key={opt} value={opt}>{opt}</option>
                                                      ))}
                                                    </select>
                                                    {coBadge}
                                                  </td>
                                                );
                                              }
                                              const cellType = col.type === "number" || col.type === "integer" ? "number" : "text";
                                              return (
                                                <td key={col.key}>
                                                  <input
                                                    className={controlGreyed ? "input ch-external-seat-cell-disabled" : "input"}
                                                    style={controlGreyed ? { opacity: 0.5 } : undefined}
                                                    type={cellType}
                                                    data-external-seat-cell={cellKey}
                                                    data-external-seat-cell-disabled={controlGreyed ? "1" : undefined}
                                                    aria-label={`${col.title || col.key} ${idx + 1}`}
                                                    value={String(val ?? "")}
                                                    placeholder={col.placeholder}
                                                    disabled={cellDisabled}
                                                    readOnly={isSyncedCell || isPosCell || Boolean(col.readOnly)}
                                                    onChange={(e) => setExternalSeatCell(plugin.pluginName, idx, col.key, e.target.value)}
                                                  />
                                                  {coBadge}
                                                </td>
                                              );
                                            })}
                                            <td>
                                              {!syncedPosition && (
                                                <button
                                                  type="button"
                                                  className="btn btn-ghost ch-external-seat-remove"
                                                  data-external-seat-remove={`${plugin.pluginName}:${idx}`}
                                                  aria-label={t("team.external.removeSeatAria", { n: String(idx + 1) })}
                                                  onClick={() => removeExternalSeatRow(plugin.pluginName, idx)}
                                                >
                                                  {t("team.external.removeSeat")}
                                                </button>
                                              )}
                                            </td>
                                          </tr>
                                        );
                                      })}
                                    </tbody>
                                  </table>
                                </div>
                                <button
                                  type="button"
                                  className="btn"
                                  data-external-seat-add={plugin.pluginName}
                                  onClick={() => addExternalSeatRow(plugin)}
                                >
                                  {t("team.external.addSeat")}
                                </button>
                              </div>
                            )}
                            {seatColumns.length === 0 && staticSeats.length > 0 && (
                              <div className="ch-external-seats" data-external-seats={plugin.pluginName} data-external-seat-mode="static">
                                <div className="ch-external-seats-head">{t("team.external.seatsTitle")}</div>
                                <div className="ch-external-static-seats">
                                  {staticSeats.map((seat, idx) => {
                                    const id = staticSeatId(seat);
                                    if (!id) return null;
                                    return (
                                      <label className="ch-modal-row" key={`${id}-${idx}`}>
                                        <input
                                          type="checkbox"
                                          data-external-static-seat={`${plugin.pluginName}:${id}`}
                                          checked={selectedStatic.has(id)}
                                          onChange={(e) => toggleStaticExternalSeat(plugin.pluginName, id, e.target.checked)}
                                        />
                                        <span>{staticSeatLabel(seat)}</span>
                                        {seat.description && <span className="ch-external-seat-desc">{seat.description}</span>}
                                      </label>
                                    );
                                  })}
                                </div>
                              </div>
                            )}
                            {(plugin.initialState?.copyBlocks?.length ?? 0) > 0 && (
                              <div className="ch-external-copy-blocks" data-external-copy-blocks={plugin.pluginName}>
                                <div className="ch-external-seats-head">{t("team.external.copyBlocksTitle")}</div>
                                <p className="ch-external-desc">{t("team.external.copyHint")}</p>
                                {groupCopyBlocks(plugin.initialState?.copyBlocks ?? []).map((section, sIdx) => (
                                  <div
                                    className="ch-external-copy-group"
                                    data-external-copy-group={section.group ?? ""}
                                    key={section.group ? `group-${section.group}` : `row-${sIdx}`}
                                  >
                                    {section.group && (
                                      <div className="ch-external-copy-group-title">{section.group}</div>
                                    )}
                                    {section.items.map((block, bIdx) => {
                                      const copyKey = `${plugin.pluginName}:${block.id}`;
                                      const copied = copiedCopyKey === copyKey;
                                      return (
                                        <div
                                          className="ch-external-copy-block"
                                          data-external-copy-block={copyKey}
                                          key={`${block.id}-${bIdx}`}
                                        >
                                          <div className="ch-external-copy-head">
                                            <strong className="ch-external-copy-title">{block.title}</strong>
                                            {block.badge && <span className="ch-external-copy-badge">{block.badge}</span>}
                                          </div>
                                          {block.subtitle && <p className="ch-external-desc">{block.subtitle}</p>}
                                          <details className="ch-external-copy-details">
                                            <summary>{t("team.external.copyPreview")}</summary>
                                            <pre className="ch-external-copy-pre">{block.content}</pre>
                                          </details>
                                          <button
                                            type="button"
                                            className="btn ch-external-copy-btn"
                                            data-external-copy-btn={copyKey}
                                            onClick={() => handleCopyBlock(copyKey, block.content)}
                                          >
                                            {copied
                                              ? t("team.external.copiedAction")
                                              : t("team.external.copyAction")}
                                          </button>
                                        </div>
                                      );
                                    })}
                                  </div>
                                ))}
                              </div>
                            )}
                          </>
                        )}
                      </div>
                    );
                  })}
                </div>
              </div>
            )}

            {!validation.valid && (
              <p className="ch-modal-err" role="alert">
                {validation.error === "missing_leader"
                  ? t("team.error.missingLeader")
                  : t("team.error.duplicateSession", { term: validation.duplicateTerm ?? "" })}
              </p>
            )}

            {!codenameValidation.valid && (
              <p className="ch-modal-err" role="alert" data-team-codename-error="1">
                {codenameValidation.error === "reserved_codename"
                  ? t("team.error.reservedCodename", { name: codenameValidation.offendingName ?? "" })
                  : codenameValidation.error === "duplicate_codename"
                    ? t("team.error.duplicateCodename", { name: codenameValidation.offendingName ?? "" })
                    : t("team.error.invalidCodename", { name: codenameValidation.offendingName ?? "" })}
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
                disabled={saving || !canSave}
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
