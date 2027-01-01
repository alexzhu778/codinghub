import { useCallback, useEffect, useState } from "react";
import "./settings.css";
import { useT } from "../../lib/i18n.ts";
import { fetchLimits, resetLimits, saveLimits, type LimitsRange, type LimitsValues } from "./limitsApi.ts";

export interface CodingHubLimitsSettingsProps { watching?: boolean; }
export const LIMITS_FIELDS: Array<{ key: keyof LimitsValues; labelKey: string }> = [
  { key: "maxWrite", labelKey: "limitsSettings.maxWrite" },
  { key: "maxRunning", labelKey: "limitsSettings.maxRunning" },
  { key: "buildSlots", labelKey: "limitsSettings.buildSlots" },
];
type Draft = Record<keyof LimitsValues, string>;
type Ranges = Partial<Record<keyof LimitsValues, LimitsRange>>;
const numStr = (n: unknown) => (typeof n === "number" && Number.isFinite(n) ? String(n) : "");
const draftFrom = (v?: Partial<LimitsValues>): Draft => ({ maxWrite: numStr(v?.maxWrite), maxRunning: numStr(v?.maxRunning), buildSlots: numStr(v?.buildSlots) });
const errText = (b: { error?: unknown }, st: number) => (typeof b.error === "string" && b.error !== "" ? b.error : `HTTP ${st}`);

export function CodingHubLimitsSettings({ watching = false }: CodingHubLimitsSettingsProps) {
  const t = useT();
  const [draft, setDraft] = useState<Draft>({ maxWrite: "", maxRunning: "", buildSlots: "" });
  const [ranges, setRanges] = useState<Ranges>({});
  const [path, setPath] = useState("");
  const [loaded, setLoaded] = useState(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const applyRes = useCallback((b: { limits?: Partial<LimitsValues>; defaults?: Partial<LimitsValues>; ranges?: Ranges; path?: string }) => {
    setDraft(draftFrom(b.limits ?? b.defaults));
    if (b.ranges) setRanges(b.ranges);
    if (typeof b.path === "string") setPath(b.path);
  }, []);
  useEffect(() => {
    void fetchLimits().then((res) => {
      if (!res.ok) { setErrorMessage(t("limitsSettings.loadFailed", { err: errText(res.body, res.status) })); return; }
      applyRes(res.body); setLoaded(true);
    }).catch((err: unknown) => setErrorMessage(t("limitsSettings.loadFailed", { err: err instanceof Error ? err.message : String(err) })));
  }, [applyRes, t]);
  const disabled = watching || busy || !loaded;
  const runWrite = async (fn: () => Promise<void>) => {
    if (watching || busy) return;
    setBusy(true); setMessage(null); setErrorMessage(null);
    try { await fn(); } catch (err) { setErrorMessage(err instanceof Error ? err.message : String(err)); } finally { setBusy(false); }
  };
  const onSave = () => runWrite(async () => {
    const payload = {} as LimitsValues;
    for (const f of LIMITS_FIELDS) {
      const label = t(f.labelKey), raw = String(draft[f.key] ?? "").trim();
      if (raw === "") throw new Error(t("rotateSettings.fieldEmpty", { label }));
      const num = Number(raw);
      if (!Number.isFinite(num)) throw new Error(t("rotateSettings.fieldInvalid", { label, raw }));
      payload[f.key] = num;
    }
    const res = await saveLimits(payload);
    if (!res.ok) { setErrorMessage(errText(res.body, res.status)); return; }
    const next = res.body.limits ?? payload;
    applyRes({ ...res.body, limits: next });
    const clamped = (res.body.clamped?.length ?? 0) > 0 || LIMITS_FIELDS.some((f) => next[f.key] !== undefined && next[f.key] !== payload[f.key]);
    setMessage(t(clamped ? "limitsSettings.savedClamped" : "limitsSettings.saved"));
  });
  const onReset = () => runWrite(async () => {
    const res = await resetLimits();
    if (!res.ok) { setErrorMessage(errText(res.body, res.status)); return; }
    applyRes(res.body); setMessage(t("limitsSettings.resetDone"));
  });
  return (
    <section data-ch-rotate-settings="1" data-ch-limits-settings="1" aria-label={t("limitsSettings.title")}>
      <h3>{t("limitsSettings.title")}</h3>
      {path !== "" && <p>{t("rotateSettings.pathLabel", { path })}</p>}
      {message !== null && <p role="status">{message}</p>}
      {errorMessage !== null && <p role="alert">{errorMessage}</p>}
      <div>{LIMITS_FIELDS.map((f) => { const r = ranges[f.key]; return (
        <label key={f.key}><span>{r ? `${t(f.labelKey)} (${r.min}–${r.max})` : t(f.labelKey)}</span>
          <input type="number" data-limits-field={f.key} min={r?.min} max={r?.max} step={1} value={draft[f.key]} disabled={disabled} onChange={(e) => setDraft((prev) => ({ ...prev, [f.key]: e.target.value }))} />
        </label>); })}</div>
      <div>
        <button type="button" data-rotate-action="save" data-limits-action="save" disabled={disabled} onClick={() => void onSave()}>{busy ? t("rotateSettings.saving") : t("limitsSettings.save")}</button>
        <button type="button" data-limits-action="reset" disabled={disabled} onClick={() => void onReset()}>{t("rotateSettings.reset")}</button>
      </div>
    </section>
  );
}
