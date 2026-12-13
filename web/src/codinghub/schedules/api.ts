/**
 * 计划任务（定时发信）API 薄封装，与 /_init/api/schedules* 契约一一对应：
 * GET  /_init/api/schedules?dir=
 * POST /_init/api/schedules        { dir, task }
 * POST /_init/api/schedules/toggle { dir, id, enabled }
 * POST /_init/api/schedules/delete { dir, id }
 * POST /_init/api/schedules/run-now { dir, id }
 */

export type ScheduleTriggerKind = "once_at" | "once_delay" | "daily" | "weekly" | "monthly";

export interface ScheduleTrigger {
  kind: ScheduleTriggerKind | string;
  runAt?: string;
  delayMinutes?: number;
  hour?: number;
  minute?: number;
  weekdays?: number[];
  dayOfMonth?: number;
  [key: string]: unknown;
}

export interface ScheduleTask {
  id: string;
  name?: string;
  to?: string;
  message?: string;
  trigger?: ScheduleTrigger;
  enabled?: boolean;
  nextRunAt?: string | null;
  lastRunAt?: string | null;
  runCount?: number;
  lastError?: string | null;
  lastStatus?: string;
  lastMailId?: string | null;
  completedAt?: string | null;
  [key: string]: unknown;
}

/** 保存入参：新建不带 id，编辑带原 id。 */
export interface ScheduleTaskInput extends Omit<ScheduleTask, "id"> {
  id?: string;
}

export interface SchedulesResponse {
  ok?: boolean;
  projectRoot?: string;
  recipients?: string[];
  tasks?: ScheduleTask[];
  task?: ScheduleTask;
  mailId?: string;
  error?: string;
  [key: string]: unknown;
}

export interface SchedulesApiResult {
  status: number;
  ok: boolean;
  body: SchedulesResponse;
}

async function parseBody(res: Response): Promise<SchedulesResponse> {
  try {
    const body: unknown = await res.json();
    return body && typeof body === "object" && !Array.isArray(body)
      ? (body as SchedulesResponse)
      : {};
  } catch {
    return {};
  }
}

function toResult(status: number, resOk: boolean, body: SchedulesResponse): SchedulesApiResult {
  return { status, ok: resOk && body.ok !== false, body };
}

export async function fetchSchedules(
  dir: string,
  fetchImpl: typeof fetch = fetch,
): Promise<SchedulesApiResult> {
  const res = await fetchImpl(`/_init/api/schedules?dir=${encodeURIComponent(dir)}`);
  return toResult(res.status, res.ok, await parseBody(res));
}

async function postSchedule(
  path: string,
  payload: Record<string, unknown>,
  fetchImpl: typeof fetch,
): Promise<SchedulesApiResult> {
  const res = await fetchImpl(path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  return toResult(res.status, res.ok, await parseBody(res));
}

export function saveSchedule(
  dir: string,
  task: ScheduleTaskInput,
  fetchImpl: typeof fetch = fetch,
) {
  return postSchedule("/_init/api/schedules", { dir, task }, fetchImpl);
}

export function toggleSchedule(
  dir: string,
  id: string,
  enabled: boolean,
  fetchImpl: typeof fetch = fetch,
) {
  return postSchedule("/_init/api/schedules/toggle", { dir, id, enabled: Boolean(enabled) }, fetchImpl);
}

export function deleteSchedule(
  dir: string,
  id: string,
  fetchImpl: typeof fetch = fetch,
) {
  return postSchedule("/_init/api/schedules/delete", { dir, id }, fetchImpl);
}

export function runScheduleNow(
  dir: string,
  id: string,
  fetchImpl: typeof fetch = fetch,
) {
  return postSchedule("/_init/api/schedules/run-now", { dir, id }, fetchImpl);
}
