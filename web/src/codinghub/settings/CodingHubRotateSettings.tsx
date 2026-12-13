import { useCallback, useEffect, useState } from "react";
import "./settings.css";

import { useT } from "../../lib/i18n.ts";
import {
  fetchRotateSettings,
  resetRotateSettings,
  saveRotateSettings,
  type RotateSettingsValues,
} from "./rotateApi.ts";

export interface CodingHubRotateSettingsProps {
  watching?: boolean;
}

/** 数值字段定义：键名、文案键、合法范围与默认值均与 scripts/rotate-config.mjs 一致。 */
export const ROTATE_NUMERIC_FIELDS: Array<{
  key: Exclude<keyof RotateSettingsValues, "warnEnabled">;
  labelKey: string;
  min: number;
  max: number;
  defaultValue: number;
}> = [
  { key: "agyDbMb", labelKey: "rotateSettings.agyDbMb", min: 1, max: 4096, defaultValue: 50 },
  { key: "agyJsonlMb", labelKey: "rotateSettings.agyJsonlMb", min: 1, max: 4096, defaultValue: 8 },
  { key: "jsonlMb", labelKey: "rotateSettings.jsonlMb", min: 1, max: 4096, defaultValue: 16 },
  { key: "zcodeRssMb", labelKey: "rotateSettings.zcodeRssMb", min: 128, max: 65536, defaultValue: 2000 },
  { key: "warnCooldownMin", labelKey: "rotateSettings.warnCooldownMin", min: 1, max: 1440, defaultValue: 60 },
  { key: "prepareTimeoutMin", labelKey: "rotateSettings.prepareTimeoutMin", min: 1, max: 60, defaultValue: 3 },
  { key: "maxPrepareRetries", labelKey: "rotateSettings.maxPrepareRetries", min: 0, max: 10, defaultValue: 2 },
  { key: "switchDeadlockMin", labelKey: "rotateSettings.switchDeadlockMin", min: 1, max: 120, defaultValue: 5 },
];

const DEFAULT_VALUES: RotateSettingsValues = {
  warnEnabled: true,
  agyDbMb: 50,
  agyJsonlMb: 8,
  jsonlMb: 16,
  zcodeRssMb: 2000,
  warnCooldownMin: 60,
  prepareTimeoutMin: 3,
  maxPrepareRetries: 2,
  switchDeadlockMin: 5,
};

type Draft = Record<Exclude<keyof RotateSettingsValues, "warnEnabled">, string>;

function draftFrom(values: Partial<RotateSettingsValues> | undefined): Draft {
  const out = {} as Draft;
  for (const field of ROTATE_NUMERIC_FIELDS) {
    const value = values?.[field.key];
    out[field.key] = typeof value === "number" && Number.isFinite(value) ? String(value) : String(field.defaultValue);
  }
  return out;
}

function errorTextOf(body: { error?: unknown }, status: number): string {
  return typeof body.error === "string" && body.error !== "" ? body.error : `HTTP ${status}`;
}

export function CodingHubRotateSettings({ watching = false }: CodingHubRotateSettingsProps) {
  const t = useT();
  const [warnEnabled, setWarnEnabled] = useState<boolean>(DEFAULT_VALUES.warnEnabled);
  const [draft, setDraft] = useState<Draft>(() => draftFrom(DEFAULT_VALUES));
  const [path, setPath] = useState<string>("");
  const [loaded, setLoaded] = useState(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);

  const applyValues = useCallback((values: Partial<RotateSettingsValues> | undefined) => {
    if (!values) return;
    if (typeof values.warnEnabled === "boolean") setWarnEnabled(values.warnEnabled);
    setDraft(draftFrom(values));
  }, []);

  const load = useCallback(async () => {
    try {
      const result = await fetchRotateSettings();
      if (!result.ok) {
        setErrorMessage(t("rotateSettings.loadFailed", { err: errorTextOf(result.body, result.status) }));
        return;
      }
      applyValues(result.body.settings);
      if (typeof result.body.path === "string") setPath(result.body.path);
      setLoaded(true);
    } catch (err) {
      setErrorMessage(t("rotateSettings.loadFailed", { err: err instanceof Error ? err.message : String(err) }));
    }
  }, [applyValues, t]);

  useEffect(() => {
    void load();
  }, [load]);

  const disabled = watching || busy || !loaded;

  const collectPayload = (): RotateSettingsValues => {
    const payload = { warnEnabled } as RotateSettingsValues;
    for (const field of ROTATE_NUMERIC_FIELDS) {
      const label = t(field.labelKey);
      const raw = String(draft[field.key] ?? "").trim();
      if (raw === "") throw new Error(t("rotateSettings.fieldEmpty", { label }));
      const value = Number(raw);
      if (!Number.isFinite(value)) {
        throw new Error(t("rotateSettings.fieldInvalid", { label, raw }));
      }
      payload[field.key] = value;
    }
    return payload;
  };

  const onSave = async () => {
    if (watching || busy) return;
    let payload: RotateSettingsValues;
    try {
      payload = collectPayload();
    } catch (err) {
      setMessage(null);
      setErrorMessage(err instanceof Error ? err.message : String(err));
      return;
    }
    setBusy(true);
    setMessage(null);
    setErrorMessage(null);
    try {
      const result = await saveRotateSettings(payload);
      if (result.ok) {
        applyValues(result.body.settings ?? payload);
        if (typeof result.body.path === "string") setPath(result.body.path);
        setMessage(t("rotateSettings.saved"));
      } else {
        // 后端报错文案原样展示，不加前缀改写。
        setErrorMessage(errorTextOf(result.body, result.status));
      }
    } catch (err) {
      setErrorMessage(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  const onReset = async () => {
    if (watching || busy) return;
    setBusy(true);
    setMessage(null);
    setErrorMessage(null);
    try {
      const result = await resetRotateSettings();
      if (result.ok) {
        applyValues(result.body.settings ?? result.body.defaults ?? DEFAULT_VALUES);
        if (typeof result.body.path === "string") setPath(result.body.path);
        setMessage(t("rotateSettings.resetDone"));
      } else {
        setErrorMessage(errorTextOf(result.body, result.status));
      }
    } catch (err) {
      setErrorMessage(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section data-ch-rotate-settings="1" aria-label={t("rotateSettings.title")}>
      <h3>{t("rotateSettings.title")}</h3>
      {path !== "" && <p>{t("rotateSettings.pathLabel", { path })}</p>}
      {message !== null && <p role="status">{message}</p>}
      {errorMessage !== null && <p role="alert">{errorMessage}</p>}
      <label>
        <input
          type="checkbox"
          data-rotate-field="warnEnabled"
          checked={warnEnabled}
          disabled={disabled}
          onChange={(event) => setWarnEnabled(event.target.checked)}
        />{" "}
        {t("rotateSettings.warnEnabled")}
      </label>
      <div>
        {ROTATE_NUMERIC_FIELDS.map((field) => (
          <label key={field.key}>
            <span>{t(field.labelKey)}</span>
            <input
              type="number"
              data-rotate-field={field.key}
              min={field.min}
              max={field.max}
              step="any"
              value={draft[field.key]}
              disabled={disabled}
              onChange={(event) =>
                setDraft((prev) => ({ ...prev, [field.key]: event.target.value }))
              }
            />
          </label>
        ))}
      </div>
      <div>
        <button type="button" data-rotate-action="save" disabled={disabled} onClick={() => void onSave()}>
          {busy ? t("rotateSettings.saving") : t("rotateSettings.save")}
        </button>
        <button type="button" data-rotate-action="reset" disabled={disabled} onClick={() => void onReset()}>
          {t("rotateSettings.reset")}
        </button>
      </div>
    </section>
  );
}
