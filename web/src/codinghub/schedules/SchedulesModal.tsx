import { useCallback, useEffect, useState } from "react";
import "./schedules.css";

import { CodingHubModal } from "../ui/index.ts";

import { useT } from "../../lib/i18n.ts";
import {
  deleteSchedule,
  fetchSchedules,
  runScheduleNow,
  saveSchedule,
  toggleSchedule,
  type ScheduleTask,
  type ScheduleTaskInput,
  type ScheduleTrigger,
  type ScheduleTriggerKind,
} from "./api.ts";

export interface WorkspaceEntry {
  id: string;
  dir: string;
  name: string;
  kind: "chat" | "project";
}

export interface SchedulesModalProps {
  workspace: WorkspaceEntry;
  onClose(): void;
  watching?: boolean;
}

type TranslateFn = ReturnType<typeof useT>;

const TRIGGER_KINDS: ScheduleTriggerKind[] = ["once_at", "once_delay", "daily", "weekly", "monthly"];

function pad2(value: unknown): string {
  return String(Math.max(0, Math.floor(Number(value) || 0))).padStart(2, "0");
}

function formatLocalDate(d: Date): string {
  return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`;
}

function formatLocalHM(d: Date): string {
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

function formatLocalDateTime(value: unknown): string {
  if (!value) return "—";
  const raw = String(value).trim();
  const naive = /^(\d{4}-\d{2}-\d{2})[ T](\d{2}:\d{2})$/.exec(raw);
  if (naive) return `${naive[1]} ${naive[2]}`;
  const d = new Date(raw);
  if (Number.isNaN(d.getTime())) return raw;
  return `${formatLocalDate(d)} ${formatLocalHM(d)}`;
}

function weekdayLabel(t: TranslateFn, day: number): string {
  return t(`schedules.weekday${day}`);
}

function formatScheduleTrigger(t: TranslateFn, trigger: ScheduleTrigger | undefined): string {
  if (!trigger || typeof trigger !== "object") return "—";
  const kind = String(trigger.kind || "");
  if (kind === "once_at") {
    return t("schedules.summaryOnceAt", { time: formatLocalDateTime(trigger.runAt) });
  }
  if (kind === "once_delay") {
    const total = Math.max(0, Math.round(Number(trigger.delayMinutes) || 0));
    return t("schedules.summaryOnceDelay", { minutes: total });
  }
  const hm = `${pad2(trigger.hour)}:${pad2(trigger.minute)}`;
  if (kind === "daily") return t("schedules.summaryDaily", { time: hm });
  if (kind === "weekly") {
    const days = (Array.isArray(trigger.weekdays) ? trigger.weekdays : [])
      .map((d) => weekdayLabel(t, Number(d)))
      .filter(Boolean)
      .join(", ");
    return t("schedules.summaryWeekly", { days: days || "—", time: hm });
  }
  if (kind === "monthly") {
    return t("schedules.summaryMonthly", { day: trigger.dayOfMonth ?? "?", time: hm });
  }
  return kind || "—";
}

function errorTextOf(body: { error?: unknown }, status: number): string {
  return typeof body.error === "string" && body.error !== "" ? body.error : `HTTP ${status}`;
}

export function SchedulesModal({ workspace, onClose, watching = false }: SchedulesModalProps) {
  const t = useT();
  const dir = workspace.dir;
  const [tasks, setTasks] = useState<ScheduleTask[]>([]);
  const [recipients, setRecipients] = useState<string[]>([]);
  const [loading, setLoading] = useState(true);
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busyIds, setBusyIds] = useState<Set<string>>(new Set());
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const [formOpen, setFormOpen] = useState(false);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  // 表单字段
  const [name, setName] = useState("");
  const [recipient, setRecipient] = useState("");
  const [messageText, setMessageText] = useState("");
  const [enabled, setEnabled] = useState(true);
  const [triggerKind, setTriggerKind] = useState<ScheduleTriggerKind>("once_at");
  const [dateValue, setDateValue] = useState("");
  const [timeValue, setTimeValue] = useState("");
  const [delayHours, setDelayHours] = useState("0");
  const [delayMinutes, setDelayMinutes] = useState("30");
  const [weekdays, setWeekdays] = useState<number[]>([]);
  const [dayOfMonth, setDayOfMonth] = useState("1");

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const result = await fetchSchedules(dir);
      if (result.ok) {
        setTasks(Array.isArray(result.body.tasks) ? result.body.tasks : []);
        setRecipients(Array.isArray(result.body.recipients) ? result.body.recipients : []);
      } else {
        setError(t("schedules.loadFailed", { err: errorTextOf(result.body, result.status) }));
      }
    } catch (err) {
      setError(t("schedules.loadFailed", { err: err instanceof Error ? err.message : String(err) }));
    } finally {
      setLoading(false);
    }
  }, [dir, t]);

  useEffect(() => {
    void load();
  }, [load]);

  const withBusy = (id: string, fn: () => Promise<void>) => async () => {
    if (busyIds.has(id)) return;
    setBusyIds((prev) => new Set(prev).add(id));
    try {
      await fn();
    } finally {
      setBusyIds((prev) => {
        const next = new Set(prev);
        next.delete(id);
        return next;
      });
    }
  };

  const applyTaskUpdate = (id: string, body: { tasks?: ScheduleTask[]; task?: ScheduleTask }) => {
    if (Array.isArray(body.tasks)) {
      setTasks(body.tasks);
    } else if (body.task) {
      const updated = body.task;
      setTasks((prev) => prev.map((x) => (x.id === id ? updated : x)));
    }
  };

  const onToggle = (task: ScheduleTask, nextEnabled: boolean) => {
    if (watching) return;
    const id = String(task.id || "");
    if (!id) return;
    void withBusy(id, async () => {
      try {
        const result = await toggleSchedule(dir, id, nextEnabled);
        if (result.ok) {
          applyTaskUpdate(id, result.body);
          setError(null);
          setMessage(nextEnabled ? t("schedules.toggledEnabled") : t("schedules.toggledDisabled"));
        } else {
          setMessage(null);
          setError(t("schedules.toggleFailed", { err: errorTextOf(result.body, result.status) }));
        }
      } catch (err) {
        setMessage(null);
        setError(t("schedules.toggleFailed", { err: err instanceof Error ? err.message : String(err) }));
      }
    })();
  };

  const onRunNow = (task: ScheduleTask) => {
    if (watching) return;
    const id = String(task.id || "");
    if (!id) return;
    void withBusy(id, async () => {
      try {
        const result = await runScheduleNow(dir, id);
        if (result.body.task) {
          const updated = result.body.task;
          setTasks((prev) => prev.map((x) => (x.id === id ? updated : x)));
        }
        if (result.ok && !result.body.error) {
          setError(null);
          setMessage(
            typeof result.body.mailId === "string" && result.body.mailId !== ""
              ? t("schedules.runDelivered", { mailId: result.body.mailId })
              : t("schedules.runOk"),
          );
        } else {
          setMessage(null);
          setError(t("schedules.runFailed", { err: errorTextOf(result.body, result.status) }));
        }
      } catch (err) {
        setMessage(null);
        setError(t("schedules.runFailed", { err: err instanceof Error ? err.message : String(err) }));
      }
    })();
  };

  const onDeleteConfirmed = (task: ScheduleTask) => {
    if (watching) return;
    const id = String(task.id || "");
    if (!id) return;
    void withBusy(id, async () => {
      try {
        const result = await deleteSchedule(dir, id);
        if (result.ok) {
          if (Array.isArray(result.body.tasks)) {
            setTasks(result.body.tasks);
          } else {
            setTasks((prev) => prev.filter((x) => x.id !== id));
          }
          if (editingId === id) {
            setFormOpen(false);
            setEditingId(null);
          }
          setConfirmDeleteId(null);
          setError(null);
          setMessage(t("schedules.deleted", { name: task.name || id }));
        } else {
          setMessage(null);
          setError(t("schedules.deleteFailed", { err: errorTextOf(result.body, result.status) }));
        }
      } catch (err) {
        setMessage(null);
        setError(t("schedules.deleteFailed", { err: err instanceof Error ? err.message : String(err) }));
      }
    })();
  };

  const openForm = (task: ScheduleTask | null) => {
    if (watching) return;
    setError(null);
    const def = new Date(Date.now() + 10 * 60 * 1000);
    setName(task?.name ? String(task.name) : "");
    setMessageText(task?.message ? String(task.message) : "");
    setEnabled(task ? task.enabled !== false : true);
    setRecipient(task?.to ? String(task.to) : (recipients.find((r) => r && r !== "human") ?? ""));
    setDateValue(formatLocalDate(def));
    setTimeValue(formatLocalHM(def));
    setDelayHours("0");
    setDelayMinutes("30");
    setDayOfMonth(String(def.getDate()));
    setWeekdays([]);

    const tr = task?.trigger && typeof task.trigger === "object" ? task.trigger : null;
    const kind = (tr?.kind as ScheduleTriggerKind) || "once_at";
    setTriggerKind(TRIGGER_KINDS.includes(kind) ? kind : "once_at");
    if (tr) {
      if (kind === "once_at") {
        const raw = String(tr.runAt || "").trim();
        const naive = /^(\d{4}-\d{2}-\d{2})[ T](\d{2}:\d{2})$/.exec(raw);
        if (naive) {
          setDateValue(naive[1]!);
          setTimeValue(naive[2]!);
        }
      } else if (kind === "once_delay") {
        const mins = Math.max(1, Math.round(Number(tr.delayMinutes) || 1));
        setDelayHours(String(Math.floor(mins / 60)));
        setDelayMinutes(String(mins % 60));
      } else if (kind === "daily") {
        setTimeValue(`${pad2(tr.hour)}:${pad2(tr.minute)}`);
      } else if (kind === "weekly") {
        setTimeValue(`${pad2(tr.hour)}:${pad2(tr.minute)}`);
        setWeekdays((Array.isArray(tr.weekdays) ? tr.weekdays : []).map(Number).filter((n) => Number.isInteger(n) && n >= 0 && n <= 6));
      } else if (kind === "monthly") {
        setDayOfMonth(String(tr.dayOfMonth || 1));
        setTimeValue(`${pad2(tr.hour)}:${pad2(tr.minute)}`);
      }
    }
    setEditingId(task && task.id ? String(task.id) : null);
    setFormOpen(true);
  };

  const closeForm = () => {
    setFormOpen(false);
    setEditingId(null);
  };

  const collectTask = (): ScheduleTaskInput => {
    const trimmedName = name.trim();
    if (!trimmedName) throw new Error(t("schedules.errorName"));
    const to = recipient.trim();
    if (!to) throw new Error(t("schedules.errorRecipient"));
    const message = messageText.trim();
    if (!message) throw new Error(t("schedules.errorMessage"));

    const parseHM = (): { hour: number; minute: number; text: string } => {
      const m = /^(\d{1,2}):(\d{2})$/.exec(timeValue.trim());
      if (!m) throw new Error(t("schedules.errorTime"));
      const hour = Number(m[1]);
      const minute = Number(m[2]);
      if (!Number.isInteger(hour) || hour < 0 || hour > 23 || !Number.isInteger(minute) || minute < 0 || minute > 59) {
        throw new Error(t("schedules.errorTime"));
      }
      return { hour, minute, text: `${pad2(hour)}:${pad2(minute)}` };
    };

    let trigger: ScheduleTrigger;
    if (triggerKind === "once_at") {
      if (!/^\d{4}-\d{2}-\d{2}$/.test(dateValue.trim())) throw new Error(t("schedules.errorDateTime"));
      const hm = parseHM();
      trigger = { kind: "once_at", runAt: `${dateValue.trim()} ${hm.text}` };
    } else if (triggerKind === "once_delay") {
      const h = delayHours.trim() === "" ? 0 : Number(delayHours);
      const m = delayMinutes.trim() === "" ? 0 : Number(delayMinutes);
      if (!Number.isInteger(h) || h < 0 || h > 8760 || !Number.isInteger(m) || m < 0 || m > 59) {
        throw new Error(t("schedules.errorDelay"));
      }
      const total = h * 60 + m;
      if (total < 1 || total > 525600) throw new Error(t("schedules.errorDelay"));
      trigger = { kind: "once_delay", delayMinutes: total };
    } else if (triggerKind === "daily") {
      const hm = parseHM();
      trigger = { kind: "daily", hour: hm.hour, minute: hm.minute };
    } else if (triggerKind === "weekly") {
      const hm = parseHM();
      const days = [...new Set(weekdays.filter((n) => Number.isInteger(n) && n >= 0 && n <= 6))].sort((a, b) => a - b);
      if (days.length === 0) throw new Error(t("schedules.errorWeekday"));
      trigger = { kind: "weekly", weekdays: days, hour: hm.hour, minute: hm.minute };
    } else {
      const hm = parseHM();
      const day = Number(dayOfMonth.trim());
      if (!Number.isInteger(day) || day < 1 || day > 31) throw new Error(t("schedules.errorDayOfMonth"));
      trigger = { kind: "monthly", dayOfMonth: day, hour: hm.hour, minute: hm.minute };
    }

    return {
      ...(editingId ? { id: editingId } : {}),
      name: trimmedName,
      to,
      message,
      trigger,
      enabled,
    };
  };

  const onSave = async () => {
    if (watching || saving) return;
    let task: ScheduleTaskInput;
    try {
      task = collectTask();
    } catch (err) {
      setMessage(null);
      setError(err instanceof Error ? err.message : String(err));
      return;
    }
    setSaving(true);
    try {
      const result = await saveSchedule(dir, task);
      if (result.ok) {
        if (Array.isArray(result.body.tasks)) setTasks(result.body.tasks);
        setFormOpen(false);
        setEditingId(null);
        setError(null);
        setMessage(t("schedules.saved", { name: String(result.body.task?.name || task.name || "") }));
        if (!Array.isArray(result.body.tasks)) await load();
      } else {
        setMessage(null);
        setError(t("schedules.saveFailed", { err: errorTextOf(result.body, result.status) }));
      }
    } catch (err) {
      setMessage(null);
      setError(t("schedules.saveFailed", { err: err instanceof Error ? err.message : String(err) }));
    } finally {
      setSaving(false);
    }
  };

  const recipientOptions = (() => {
    const base = recipients.filter((r) => r && r !== "human");
    const list = [...new Set(base)];
    if (recipient && !list.includes(recipient)) list.push(recipient);
    return list;
  })();

  const kindLabelKey = (kind: ScheduleTriggerKind): string => {
    switch (kind) {
      case "once_at": return "schedules.kindOnceAt";
      case "once_delay": return "schedules.kindOnceDelay";
      case "daily": return "schedules.kindDaily";
      case "weekly": return "schedules.kindWeekly";
      case "monthly": return "schedules.kindMonthly";
    }
  };

  return (
    <CodingHubModal
      onClose={onClose}
      busy={saving}
      ariaLabel={t("schedules.title")}
      desktopMaxWidth="720px"
      backdropProps={{ "data-ch-schedules-backdrop": "1" }}
      dialogProps={{
        "data-ch-schedules-dialog": "1",
        style: { borderRadius: 10, padding: 18 },
      }}
    >
        <header style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
          <h2 style={{ margin: 0 }}>{t("schedules.title")}</h2>
          <div style={{ display: "flex", gap: 6 }}>
            <button type="button" data-sched-action="refresh" disabled={loading} onClick={() => void load()}>
              {t("schedules.refresh")}
            </button>
            {!watching && (
              <button type="button" data-sched-action="new" onClick={() => openForm(null)}>
                {t("schedules.new")}
              </button>
            )}
            <button type="button" data-sched-action="close" onClick={onClose}>
              {t("schedules.close")}
            </button>
          </div>
        </header>

        {message !== null && <p role="status">{message}</p>}
        {error !== null && <p role="alert">{error}</p>}

        {formOpen && !watching && (
          <form
            data-sched-form="1"
            onSubmit={(event) => {
              event.preventDefault();
              void onSave();
            }}
          >
            <h3>{editingId ? t("schedules.formEdit") : t("schedules.formNew")}</h3>
            <label>
              <span>{t("schedules.fieldName")}</span>
              <input
                type="text"
                data-sched-field="name"
                placeholder={t("schedules.fieldNamePlaceholder")}
                maxLength={80}
                value={name}
                onChange={(event) => setName(event.target.value)}
              />
            </label>
            <label>
              <span>{t("schedules.fieldRecipient")}</span>
              <select
                data-sched-field="recipient"
                value={recipient}
                onChange={(event) => setRecipient(event.target.value)}
              >
                {recipientOptions.length === 0 ? (
                  <option value="">{t("schedules.noRecipients")}</option>
                ) : (
                  recipientOptions.map((r) => (
                    <option key={r} value={r}>
                      {r}
                    </option>
                  ))
                )}
              </select>
            </label>
            <label>
              <span>{t("schedules.fieldMessage")}</span>
              <textarea
                data-sched-field="message"
                maxLength={4000}
                placeholder={t("schedules.fieldMessagePlaceholder")}
                value={messageText}
                onChange={(event) => setMessageText(event.target.value)}
              />
            </label>
            <label>
              <span>{t("schedules.fieldTrigger")}</span>
              <select
                data-sched-field="triggerKind"
                value={triggerKind}
                onChange={(event) => setTriggerKind(event.target.value as ScheduleTriggerKind)}
              >
                {TRIGGER_KINDS.map((kind) => (
                  <option key={kind} value={kind}>
                    {t(kindLabelKey(kind))}
                  </option>
                ))}
              </select>
            </label>

            {triggerKind === "weekly" && (
              <div>
                <span>{t("schedules.fieldWeekdays")}</span>
                {[0, 1, 2, 3, 4, 5, 6].map((day) => (
                  <label key={day}>
                    <input
                      type="checkbox"
                      data-sched-weekday={String(day)}
                      checked={weekdays.includes(day)}
                      onChange={(event) =>
                        setWeekdays((prev) =>
                          event.target.checked ? [...prev, day] : prev.filter((d) => d !== day),
                        )
                      }
                    />{" "}
                    {weekdayLabel(t, day)}
                  </label>
                ))}
              </div>
            )}

            {triggerKind === "monthly" && (
              <label>
                <span>{t("schedules.fieldDayOfMonth")}</span>
                <input
                  type="number"
                  data-sched-field="dayOfMonth"
                  min={1}
                  max={31}
                  step={1}
                  value={dayOfMonth}
                  onChange={(event) => setDayOfMonth(event.target.value)}
                />
                <span>{t("schedules.dayOfMonthHint")}</span>
              </label>
            )}

            {triggerKind === "once_at" && (
              <label>
                <span>{t("schedules.fieldDate")}</span>
                <input
                  type="date"
                  data-sched-field="date"
                  value={dateValue}
                  onChange={(event) => setDateValue(event.target.value)}
                />
              </label>
            )}

            {triggerKind !== "once_delay" && (
              <label>
                <span>{t("schedules.fieldTime")}</span>
                <input
                  type="time"
                  data-sched-field="time"
                  value={timeValue}
                  onChange={(event) => setTimeValue(event.target.value)}
                />
              </label>
            )}

            {triggerKind === "once_delay" && (
              <div>
                <label>
                  <span>{t("schedules.fieldDelayHours")}</span>
                  <input
                    type="number"
                    data-sched-field="delayHours"
                    min={0}
                    max={8760}
                    step={1}
                    value={delayHours}
                    onChange={(event) => setDelayHours(event.target.value)}
                  />
                </label>
                <label>
                  <span>{t("schedules.fieldDelayMinutes")}</span>
                  <input
                    type="number"
                    data-sched-field="delayMinutes"
                    min={0}
                    max={59}
                    step={1}
                    value={delayMinutes}
                    onChange={(event) => setDelayMinutes(event.target.value)}
                  />
                </label>
              </div>
            )}

            <label>
              <input
                type="checkbox"
                data-sched-field="enabled"
                checked={enabled}
                onChange={(event) => setEnabled(event.target.checked)}
              />{" "}
              {t("schedules.enabledNow")}
            </label>
            <div style={{ display: "flex", gap: 6 }}>
              <button type="submit" data-sched-action="save" disabled={saving}>
                {saving ? t("schedules.saving") : t("schedules.save")}
              </button>
              <button type="button" data-sched-action="cancel-form" onClick={closeForm}>
                {t("schedules.cancel")}
              </button>
            </div>
          </form>
        )}

        <div data-sched-list="1">
          {loading && tasks.length === 0 ? (
            <p>{t("schedules.loading")}</p>
          ) : tasks.length === 0 ? (
            <p>{t("schedules.empty")}</p>
          ) : (
            tasks.map((task) => {
              const id = String(task.id || "");
              const busy = busyIds.has(id);
              const enabledNow = task.enabled !== false;
              const confirming = confirmDeleteId === id;
              return (
                <article key={id} data-sched-id={id}>
                  <div style={{ display: "flex", justifyContent: "space-between", gap: 8, flexWrap: "wrap" }}>
                    <div>
                      <span>{task.name || id}</span>{" "}
                      <span>{t("schedules.toBadge", { to: task.to || "—" })}</span>{" "}
                      {task.completedAt && !enabledNow ? (
                        <span>{t("schedules.stateDone")}</span>
                      ) : !enabledNow ? (
                        <span>{t("schedules.stateDisabled")}</span>
                      ) : (
                        <span>{t("schedules.stateEnabled")}</span>
                      )}{" "}
                      {task.lastStatus === "ok" ? (
                        <span data-sched-status="ok">{t("schedules.stateOk")}</span>
                      ) : task.lastStatus === "error" ? (
                        <span data-sched-status="error">{t("schedules.stateFailed")}</span>
                      ) : (
                        <span data-sched-status="never">{t("schedules.stateNever")}</span>
                      )}
                    </div>
                  </div>
                  <p>⏰ {formatScheduleTrigger(t, task.trigger)}</p>
                  {task.message ? <p>{task.message}</p> : null}
                  <p>
                    <span>
                      {t("schedules.nextRun")} {enabledNow && task.nextRunAt ? formatLocalDateTime(task.nextRunAt) : t("schedules.notPlanned")}
                    </span>{" "}
                    <span>
                      {t("schedules.lastRun")} {task.lastRunAt ? formatLocalDateTime(task.lastRunAt) : t("schedules.notRun")}
                    </span>
                    {Number(task.runCount) > 0 ? (
                      <span> {t("schedules.runCount", { n: Number(task.runCount) })}</span>
                    ) : null}
                  </p>
                  {task.lastError ? <p role="alert">{t("schedules.lastError", { err: String(task.lastError) })}</p> : null}

                  {!watching && (
                    <div style={{ display: "flex", gap: 6, flexWrap: "wrap", alignItems: "center" }}>
                      <label>
                        <input
                          type="checkbox"
                          data-sched-toggle={id}
                          checked={enabledNow}
                          disabled={busy}
                          onChange={(event) => onToggle(task, event.target.checked)}
                        />{" "}
                        {enabledNow ? t("schedules.stateEnabled") : t("schedules.stateDisabled")}
                      </label>
                      <button
                        type="button"
                        data-sched-action="run-now"
                        data-sched-id={id}
                        disabled={busy}
                        onClick={() => onRunNow(task)}
                      >
                        {t("schedules.runNow")}
                      </button>
                      <button
                        type="button"
                        data-sched-action="edit"
                        data-sched-id={id}
                        disabled={busy}
                        onClick={() => openForm(task)}
                      >
                        {t("schedules.edit")}
                      </button>
                      <button
                        type="button"
                        data-sched-action="delete"
                        data-sched-id={id}
                        disabled={busy}
                        onClick={() => setConfirmDeleteId(id)}
                      >
                        {t("schedules.delete")}
                      </button>
                    </div>
                  )}
                  {watching && (
                    <label>
                      <input type="checkbox" data-sched-toggle={id} checked={enabledNow} disabled readOnly />{" "}
                      {enabledNow ? t("schedules.stateEnabled") : t("schedules.stateDisabled")}
                    </label>
                  )}

                  {confirming && !watching && (
                    <div data-sched-delete-confirm={id} role="alert">
                      <span>{t("schedules.deleteConfirm")}</span>
                      <button
                        type="button"
                        data-sched-action="delete-confirm"
                        data-sched-id={id}
                        disabled={busy}
                        onClick={() => onDeleteConfirmed(task)}
                      >
                        {t("schedules.confirmDelete")}
                      </button>
                      <button
                        type="button"
                        data-sched-action="delete-cancel"
                        data-sched-id={id}
                        disabled={busy}
                        onClick={() => setConfirmDeleteId(null)}
                      >
                        {t("schedules.cancel")}
                      </button>
                    </div>
                  )}
                </article>
              );
            })
          )}
        </div>
    </CodingHubModal>
  );
}
