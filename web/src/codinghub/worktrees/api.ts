/**
 * Subcli / Worktree 巡检 API 薄封装，与服务端真实契约对齐
 * （initializer/src/subcli-status.mjs 的 inspectSubcliWorktrees 快照）：
 * GET  /_init/api/subcli/worktrees?dir=  → { ok, projectRoot, jobs, orphanWorktrees, summary, storage }
 * POST /_init/api/subcli/gc              { dir, days? } → { ok, days, snapshot, ... }
 *
 * 字段兼容：任务列表也接受 `items`、孤儿列表也接受 `orphans` 别名（见 WorktreeCleanupModal 的归一化）。
 */

export interface WorktreeJob {
  job: string;
  title?: string;
  role?: string;
  subcli?: string;
  parentName?: string;
  status?: string;
  branch?: string;
  worktreePort?: number | null;
  worktreeExists?: boolean;
  worktreeBytes?: number;
  changedFiles?: string[];
  diffStat?: string;
  protected?: boolean;
  [key: string]: unknown;
}

export interface OrphanWorktree {
  name: string;
  path?: string;
  bytes?: number;
  mtime?: string;
  [key: string]: unknown;
}

export interface WorktreesSummary {
  totalJobs?: number;
  runningCount?: number;
  activeWorktreeCount?: number;
  orphanWorktreeCount?: number;
  protectedCount?: number;
  [key: string]: unknown;
}

export interface WorktreesStorage {
  worktreesBytes?: number;
  cargoTargetBytes?: number;
  totalBytes?: number;
  [key: string]: unknown;
}

export interface WorktreesSnapshot {
  ok?: boolean;
  projectRoot?: string;
  jobs?: WorktreeJob[];
  items?: WorktreeJob[];
  orphanWorktrees?: OrphanWorktree[];
  orphans?: OrphanWorktree[];
  summary?: WorktreesSummary;
  storage?: WorktreesStorage;
  error?: string;
  [key: string]: unknown;
}

export interface WorktreesGcResponse extends WorktreesSnapshot {
  exitCode?: number;
  stdout?: string;
  stderr?: string;
  days?: number;
  snapshot?: WorktreesSnapshot;
}

export interface WorktreesApiResult<T> {
  status: number;
  ok: boolean;
  body: T;
}

async function parseBody<T>(res: Response): Promise<T> {
  try {
    const body: unknown = await res.json();
    return body && typeof body === "object" && !Array.isArray(body) ? (body as T) : ({} as T);
  } catch {
    return {} as T;
  }
}

export async function fetchWorktrees(
  dir: string,
  fetchImpl: typeof fetch = fetch,
): Promise<WorktreesApiResult<WorktreesSnapshot>> {
  const res = await fetchImpl(`/_init/api/subcli/worktrees?dir=${encodeURIComponent(dir)}`);
  const body = await parseBody<WorktreesSnapshot>(res);
  return { status: res.status, ok: res.ok && body.ok !== false, body };
}

export async function runSubcliGc(
  dir: string,
  days?: number,
  fetchImpl: typeof fetch = fetch,
): Promise<WorktreesApiResult<WorktreesGcResponse>> {
  const payload: Record<string, unknown> = { dir };
  if (days !== undefined) payload.days = days;
  const res = await fetchImpl("/_init/api/subcli/gc", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  const body = await parseBody<WorktreesGcResponse>(res);
  return { status: res.status, ok: res.ok && body.ok !== false, body };
}
