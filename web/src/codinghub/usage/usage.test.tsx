import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { act, Profiler, useState } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { SETTINGS_STORAGE_KEY } from "../../lib/themeBoot.ts";
import { fetchApiPool, fetchProfiles, getUsageRefreshStatus, refreshProfileQuota, triggerUsageRefresh } from "./api.ts";
import { CodingHubComposerUsage } from "./CodingHubComposerUsage.tsx";
import { CodingHubUsageBar } from "./CodingHubUsageBar.tsx";
import { CodingHubUsagePage } from "./CodingHubUsagePage.tsx";
import { useCodingHubUsage } from "./useCodingHubUsage.ts";
import { translate } from "../../lib/i18n.ts";
import {
  buildUsageRows,
  countBadge,
  displayPercentValue,
  foldBlocks,
  formatLocalTime,
  formatResetCountdown,
  formatWindowCell,
  groupApiPoolByProvider,
  groupAuthProfiles,
  homeWindowPair,
  isManagedApiPoolProfile,
  isWindowResetPassed,
  normalizeApiPoolEntry,
  normalizeProfile,
  normalizeQuotaSnapshot,
  pickRepresentativeAuthProfile,
  resolveActiveHighlight,
  resolveComposerUsage,
  resolvePinnedRows,
  resolveSessionProfileId,
  swapPinnedKeys,
  type UsageApiPoolEntry,
  type UsageProfile,
} from "./model.ts";
import { normalizeInstance } from "./model.ts";

/* ------------------------------------------------------------ fixtures */

const iso = (offsetMs: number) => new Date(Date.now() + offsetMs).toISOString();
const HOUR = 3_600_000;
const MIN = 60_000;

function snap(fiveRemaining: number | null, weeklyRemaining: number | null, extra: Record<string, unknown> = {}) {
  const windows: unknown[] = [];
  if (fiveRemaining !== null) windows.push({ id: "five_hour", label: "5 小时窗口", remainingPercent: fiveRemaining, resetAt: iso(2 * HOUR) });
  if (weeklyRemaining !== null) windows.push({ id: "seven_day", label: "7 天窗口", remainingPercent: weeklyRemaining, resetAt: iso(72 * HOUR) });
  return {
    supported: true,
    planTier: "Pro",
    accountEmail: "user@example.com",
    windows,
    isForbidden: false,
    updatedAt: "2026-12-12T00:00:00.000Z",
    ...extra,
  };
}

function monthlySnap(fiveRemaining: number | null, monthlyRemaining: number | null) {
  const windows: unknown[] = [];
  if (fiveRemaining !== null) windows.push({ id: "five_hour", label: "5 小时窗口", remainingPercent: fiveRemaining, resetAt: iso(2 * HOUR) });
  if (monthlyRemaining !== null) windows.push({ id: "monthly", label: "月度额度", remainingPercent: monthlyRemaining, resetAt: iso(300 * HOUR) });
  return { supported: true, windows, isForbidden: false, updatedAt: "2026-12-12T00:00:00.000Z" };
}

function agySnap() {
  return {
    supported: true,
    planTier: "Pro",
    updatedAt: "2026-12-12T00:00:00.000Z",
    windows: [
      { id: "five_hour", label: "5 小时", group: "gemini", remainingPercent: 83, resetAt: iso(38 * MIN) },
      { id: "seven_day", label: "7 天", group: "gemini", remainingPercent: 57, resetAt: iso(96 * HOUR) },
      { id: "five_hour", label: "5 小时", group: "claude_gpt", remainingPercent: 70, resetAt: iso(150 * MIN) },
      { id: "monthly", label: "月度", group: "claude_gpt", remainingPercent: 33, resetAt: iso(400 * HOUR) },
    ],
  };
}

function defaultProfiles() {
  return [
    { id: "claude-new", agent: "claude", name: "Claude New", authKind: "oauth", createdAt: "2026-01-04T00:00:00.000Z", quota: snap(70, 60) },
    { id: "claude-old", agent: "claude", name: "Claude Old", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: snap(20, 40) },
    { id: "codex-1", agent: "codex", name: "Codex One", authKind: "oauth", createdAt: "2026-01-03T00:00:00.000Z", quota: snap(55, 65) },
    { id: "pi-late", agent: "pi", name: "Pi Late", authKind: "oauth", createdAt: "2026-01-05T00:00:00.000Z", quota: snap(95, 95) },
    { id: "pi-early", agent: "pi", name: "Pi Early", authKind: "oauth", createdAt: "2026-01-02T00:00:00.000Z", quota: snap(10, 90) },
    { id: "omp-1", agent: "omp", name: "Omp One", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: snap(99, 99) },
    { id: "api-managed-codex", agent: "codex", name: "Codex API Card", authKind: "api_key", notes: "managed-by: api-pool:pool-openai-1", createdAt: "2026-01-06T00:00:00.000Z", quota: snap(1, 1) },
    { id: "api-managed-pi", agent: "pi", name: "Pi API Card", authKind: "api_key", notes: "managed-by: api-pool:pool-anthropic-1", createdAt: "2026-01-07T00:00:00.000Z", quota: snap(2, 2) },
  ];
}

function defaultApiPool() {
  return [
    { id: "pool-openai-2", name: "OpenAI Second", provider: "openai", baseUrl: "https://api.openai.example", keyMasked: "sk-••22", models: ["gpt-x"], createdAt: "2026-02-03T00:00:00.000Z", updatedAt: "2026-02-03T00:00:00.000Z", boundAgents: ["codex"], quota: snap(85, 85) },
    { id: "pool-anthropic-1", name: "Anthropic First", provider: "anthropic", baseUrl: "https://api.anthropic.example", keyMasked: "sk-••11", models: ["claude-x"], createdAt: "2026-02-02T00:00:00.000Z", updatedAt: "2026-02-02T00:00:00.000Z", boundAgents: ["claude", "pi"], quota: snap(45, 55) },
    { id: "pool-openai-1", name: "OpenAI First", provider: "openai", baseUrl: "https://api.openai.example", keyMasked: "sk-••01", models: ["gpt-x"], createdAt: "2026-02-01T00:00:00.000Z", updatedAt: "2026-02-01T00:00:00.000Z", boundAgents: ["codex"], quota: snap(25, 75) },
  ];
}

function defaultInstances() {
  return [
    { name: "claude-7", address: "%7", agent: "claude", profileId: "claude-old", accountProfileId: "claude-new" },
    { name: "codex-8", address: "%8", agent: "codex", profileId: "api-managed-codex" },
    { name: "pi-10", address: "%10", agent: "pi", profileId: "api-managed-pi" },
    { name: "composer-21", address: "%21", paneId: "t21", agent: "claude", profileId: "claude-new" },
  ];
}

interface MockConfig {
  profiles?: unknown[];
  apiPool?: unknown[];
  instances?: unknown[];
  profileQuotas?: Record<string, unknown>;
  poolQuotas?: Record<string, unknown>;
  apiPoolStatus?: number;
  /** /system/engines payload；未给则 404（页面按未知已安装处理）。 */
  engines?: unknown;
  /** POST /usage/refresh 返回体（默认 idle）。 */
  usageRefreshPost?: unknown;
  /** GET /usage/refresh 依次返回体；耗尽后 idle。 */
  usageRefreshGetSequence?: unknown[];
  /** 每次 GET profiles 依次返回；耗尽后用最后一个。 */
  profilesSequence?: unknown[][];
  /** 单项 quota POST 前要等待的闸门（测「仅本行禁用」）。 */
  profileQuotaGate?: Promise<void>;
  /** profiles GET 返回前要等待的闸门（测刷新完成后强制重读 #4）。 */
  profilesGate?: Promise<void>;
  /** 首个 profiles GET 成功后，后续 profiles GET 返回该状态码（测列表失败保留整表 #2）。 */
  profilesStatusAfterFirst?: number;
  /** POST /usage/refresh 返回状态码（测手动刷新失败提示 #5）。 */
  usageRefreshPostStatus?: number;
}

function makeFetch(cfg: MockConfig = {}) {
  const calls: Array<{ url: string; method: string; body?: string }> = [];
  const profiles = cfg.profiles ?? defaultProfiles();
  const apiPool = cfg.apiPool ?? defaultApiPool();
  const instances = cfg.instances ?? defaultInstances();
  const idleRefresh = { running: false, total: 0, done: 0 };
  const getSequence = [...(cfg.usageRefreshGetSequence ?? [])];
  let profilesSeqIndex = 0;
  let profilesGetCount = 0;
  const json = (payload: unknown, status = 200) => new Response(JSON.stringify(payload), { status, headers: { "Content-Type": "application/json" } });
  const fetchImpl = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = init?.method ?? "GET";
    calls.push({ url, method, body: typeof init?.body === "string" ? init.body : undefined });
    if (url.startsWith("/_panel/api/v1/usage/refresh")) {
      if (method === "POST") return json(cfg.usageRefreshPost ?? idleRefresh, cfg.usageRefreshPostStatus ?? 202);
      return json(getSequence.length > 0 ? getSequence.shift() : idleRefresh);
    }
    if (url.startsWith("/_panel/api/v1/system/engines")) {
      return cfg.engines === undefined ? json({ error: "not found" }, 404) : json(cfg.engines);
    }
    if (url.includes("/profiles/refresh-quotas")) return json([]);
    const quotaMatch = /\/profiles\/([^/]+)\/quota/.exec(url);
    if (quotaMatch) {
      if (method === "POST" && cfg.profileQuotaGate) await cfg.profileQuotaGate;
      const id = decodeURIComponent(quotaMatch[1]!);
      const q = cfg.profileQuotas?.[id];
      return q === undefined ? json({ error: "not found" }, 404) : json(q);
    }
    if (url.startsWith("/_panel/api/v1/profiles")) {
      profilesGetCount += 1;
      let payload: unknown = profiles;
      if (cfg.profilesSequence && cfg.profilesSequence.length > 0) {
        payload = cfg.profilesSequence[Math.min(profilesSeqIndex, cfg.profilesSequence.length - 1)]!;
        profilesSeqIndex += 1;
      }
      if (cfg.profilesGate) await cfg.profilesGate;
      if (cfg.profilesStatusAfterFirst !== undefined && profilesGetCount > 1) {
        return json({ error: "profiles boom" }, cfg.profilesStatusAfterFirst);
      }
      return json(payload);
    }
    const poolQuotaMatch = /\/api-pool\/([^/]+)\/quota/.exec(url);
    if (poolQuotaMatch) {
      const id = decodeURIComponent(poolQuotaMatch[1]!);
      const q = cfg.poolQuotas?.[id];
      return q === undefined ? json({ error: "not found" }, 404) : json(q);
    }
    if (url.startsWith("/_panel/api/v1/api-pool")) {
      return cfg.apiPoolStatus ? json({ error: "gone" }, cfg.apiPoolStatus) : json(apiPool);
    }
    if (url.startsWith("/_panel/api/v1/instances")) return json(instances);
    return json({ error: `unexpected ${method} ${url}` }, 404);
  }) as unknown as typeof fetch;
  return { fetchImpl, calls };
}

const postCalls = (calls: Array<{ url: string; method: string; body?: string }>, sub: string) =>
  calls.filter((c) => c.method === "POST" && c.url.includes(sub));

/* ------------------------------------------------------- pure model AT */

describe("usage model (pure)", () => {
  test("normalizes real agent-panel QuotaSnapshot windows and keeps monthly (S7)", () => {
    const q = normalizeQuotaSnapshot({
      supported: true,
      planTier: "Max",
      accountEmail: "a@b.c",
      isForbidden: false,
      updatedAt: "2026-12-12T01:00:00.000Z",
      windows: [
        { id: "five_hour", label: "5 小时窗口", remainingPercent: 30, resetAt: iso(2 * HOUR) },
        { id: "seven_day", label: "7 天窗口", remainingPercent: 55, resetAt: iso(70 * HOUR) },
        { id: "opencode_go_monthly", label: "月度额度", remainingPercent: 5, resetAt: iso(700 * HOUR) },
        { id: "opencode_go_weekly", label: "7 天额度", remainingPercent: 66, resetAt: iso(70 * HOUR) },
      ],
    });
    expect(q.fiveHour?.remainingPercent).toBe(30);
    expect(q.fiveHour?.usedPercent).toBe(70);
    expect(q.weekly?.remainingPercent).toBe(55); // 主 seven_day 优先于 opencode_go_weekly
    expect(q.monthly?.remainingPercent).toBe(5); // S7：月窗保留
    expect(q.updatedAt).toBe("2026-12-12T01:00:00.000Z");
    expect(q.status).toBe("ok");
    // 全部窗口按 5h → 7d → 30d 排序保留（两个 7d 都在）
    expect(q.windows.map((w) => w.bucket)).toEqual(["5h", "7d", "7d", "30d"]);
    expect(q.monthly?.isLow).toBe(true);
    expect(q.fiveHour?.isLow).toBe(false);
  });

  test("accepts fiveHour/weekly + usedPercent aliases", () => {
    const q = normalizeQuotaSnapshot({
      supported: true,
      updatedAt: "2026-12-12T01:00:00.000Z",
      fiveHour: { usedPercent: 30, resetsAt: iso(HOUR) },
      weekly: { remainingPercent: 44, resetsAt: iso(50 * HOUR) },
    });
    expect(q.fiveHour?.usedPercent).toBe(30);
    expect(q.fiveHour?.remainingPercent).toBe(70);
    expect(q.weekly?.remainingPercent).toBe(44);
  });

  test("reset / failed / expired / no-data status derivation + countdown", () => {
    const now = Date.now();
    const reset = normalizeQuotaSnapshot(
      { supported: true, windows: [{ id: "five_hour", label: "5 小时", remainingPercent: 30, resetAt: iso(-HOUR) }], updatedAt: iso(-HOUR) },
      now,
    );
    expect(reset.fiveHour?.resetPassed).toBe(true);
    expect(reset.fiveHour?.remainingPercent).toBe(100);
    expect(reset.status).toBe("reset");

    expect(normalizeQuotaSnapshot({ supported: true, error: "network timeout", windows: [], updatedAt: iso(-HOUR) }).status).toBe("failed");
    expect(normalizeQuotaSnapshot({ supported: true, status: "expired", windows: [], updatedAt: iso(-HOUR) }).status).toBe("expired");
    expect(normalizeQuotaSnapshot({ supported: true, isForbidden: true, windows: [], error: "403", updatedAt: iso(-HOUR) }).status).toBe("expired");
    expect(normalizeQuotaSnapshot(null).status).toBe("no-data");
    expect(normalizeQuotaSnapshot({ supported: false, windows: [], updatedAt: iso(-HOUR) }).status).toBe("no-data");

    expect(formatResetCountdown(iso(90 * 60_000), now)).toContain("1 小时");
    expect(formatResetCountdown(iso(-60_000), now)).toBe("已重置");
    expect(formatResetCountdown(null, now)).toBeNull();
  });

  test("representative: session account first (accountProfileId wins), otherwise earliest createdAt", () => {
    const profiles = defaultProfiles().map((p) => normalizeProfile(p));
    const groups = groupAuthProfiles(profiles);
    const claude = groups.find((g) => g.agent === "claude")!;
    expect(claude.representative.id).toBe("claude-old");
    expect(pickRepresentativeAuthProfile(claude.profiles, "claude-new")?.id).toBe("claude-new");
    expect(pickRepresentativeAuthProfile(claude.profiles, null)?.id).toBe("claude-old");
    expect(pickRepresentativeAuthProfile(claude.profiles, "missing")?.id).toBe("claude-old");

    const instances = defaultInstances().map((i) => normalizeInstance(i));
    expect(resolveSessionProfileId(instances, { herdrAddress: "%7" })).toBe("claude-new"); // accountProfileId ?? profileId
    expect(resolveSessionProfileId(instances, { paneId: "t21" })).toBe("claude-new");
    expect(resolveSessionProfileId(instances, { paneId: "nope" })).toBeNull();
  });

  test("highlight: auth highlights auth block; claude/codex API highlights provider; pi API does not", () => {
    const profiles = defaultProfiles().map((p) => normalizeProfile(p));
    const apiPool = defaultApiPool().map((e) => normalizeApiPoolEntry(e));
    expect(resolveActiveHighlight({ sessionProfileId: "claude-new", sessionAgent: "claude", profiles, apiPool }))
      .toEqual(expect.objectContaining({ kind: "auth", agent: "claude" }));
    expect(resolveActiveHighlight({ sessionProfileId: "api-managed-codex", sessionAgent: "codex", profiles, apiPool }))
      .toEqual(expect.objectContaining({ kind: "api", provider: "openai", entryId: "pool-openai-1" }));
    expect(resolveActiveHighlight({ sessionProfileId: "api-managed-pi", sessionAgent: "pi", profiles, apiPool })).toBeNull();
    expect(resolveActiveHighlight({ sessionProfileId: "pool-anthropic-1", sessionAgent: "claude", profiles, apiPool }))
      .toEqual(expect.objectContaining({ kind: "api", provider: "anthropic" }));
    expect(resolveActiveHighlight({ sessionProfileId: null, sessionAgent: "claude", profiles, apiPool })).toBeNull();
  });

  test("API grouping by provider sorted by createdAt; omp/managed filtering; badges; folding helpers", () => {
    const profiles = defaultProfiles().map((p) => normalizeProfile(p)) as UsageProfile[];
    const apiPool = defaultApiPool().map((e) => normalizeApiPoolEntry(e)) as UsageApiPoolEntry[];
    const apiGroups = groupApiPoolByProvider(apiPool);
    expect(apiGroups.map((g) => g.provider)).toEqual(["openai", "anthropic"]);
    expect(apiGroups[0]!.entries.map((e) => e.id)).toEqual(["pool-openai-1", "pool-openai-2"]);
    expect(apiGroups[0]!.representative.id).toBe("pool-openai-1");

    const authIds = groupAuthProfiles(profiles).flatMap((g) => g.profiles.map((p) => p.id));
    expect(authIds).not.toContain("omp-1");
    expect(authIds).not.toContain("api-managed-codex");
    expect(isManagedApiPoolProfile(profiles.find((p) => p.id === "api-managed-codex")!)).toBe(true);

    // buildUsageRows：按 AGENT_ORDER（claude < codex < pi），组内原生（最早）先行，API 池全量在后
    const rows = buildUsageRows(profiles, apiPool);
    expect(rows.map((r) => r.key)).toEqual([
      "auth:claude-old", "auth:claude-new", "auth:codex-1", "auth:pi-early", "auth:pi-late",
      "api:pool-openai-1", "api:pool-openai-2", "api:pool-anthropic-1",
    ]);

    expect(countBadge(1)).toBe("");
    expect(countBadge(3)).toBe("×3");
    expect(foldBlocks(["a", "b", "c"], 1)).toEqual({ visible: ["a"], hidden: ["b", "c"], foldedCount: 2 });
    expect(foldBlocks(["a"], 5).foldedCount).toBe(0);
  });

  test("fetchProfiles/fetchApiPool read lists only: zero quota补查 even when embedded quota missing (S7)", async () => {
    const { fetchImpl, calls } = makeFetch({
      profiles: [{ id: "claude-q", agent: "claude", name: "Claude Q", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z" }],
      apiPool: [{ id: "pool-x", name: "Pool X", provider: "kimi", createdAt: "2026-02-01T00:00:00.000Z" }],
      instances: [],
      profileQuotas: { "claude-q": snap(33, 44) },
      poolQuotas: { "pool-x": snap(55, 66) },
    });
    const profilesRes = await fetchProfiles(fetchImpl);
    const poolRes = await fetchApiPool(fetchImpl);
    expect(profilesRes.ok).toBe(true);
    expect(poolRes.ok).toBe(true);
    expect(profilesRes.items[0]?.quota).toBeNull();
    expect(poolRes.items[0]?.quota).toBeNull();
    expect(calls.filter((c) => c.url.includes("/quota"))).toHaveLength(0);
    expect(calls.every((c) => c.method === "GET")).toBe(true);
  });

  test("single refresh + contract 5 wrappers hit the right endpoints", async () => {
    const { fetchImpl, calls } = makeFetch({
      profileQuotas: { "claude-q": snap(33, 44) },
      poolQuotas: { "pool-x": snap(55, 66) },
      usageRefreshPost: { running: true, total: 4, done: 1 },
      usageRefreshGetSequence: [{ running: false, total: 4, done: 4 }],
    });
    const one = await refreshProfileQuota("claude-q", fetchImpl);
    expect(one.ok).toBe(true);
    expect(one.quota?.fiveHour?.remainingPercent).toBe(33);
    expect(calls.some((c) => c.method === "POST" && c.url === "/_panel/api/v1/profiles/claude-q/quota")).toBe(true);

    const st = await triggerUsageRefresh(600, fetchImpl);
    expect(st).toEqual({ running: true, total: 4, done: 1, ok: true });
    const post = calls.find((c) => c.method === "POST" && c.url === "/_panel/api/v1/usage/refresh")!;
    expect(JSON.parse(post.body ?? "{}")).toEqual({ maxAgeSeconds: 600 });
    const polled = await getUsageRefreshStatus(fetchImpl);
    expect(polled).toEqual({ running: false, total: 4, done: 4 });
  });

  test("S7 format: local time, home cells, pinned resolve/swap, staleError from backend retention", () => {
    const now = Date.now();
    const at = (ms: number) => new Date(now + ms).toISOString();
    expect(formatLocalTime("2026-12-12T00:00:00.000Z")).toBe(new Date("2026-12-12T00:00:00.000Z").toLocaleString());
    expect(formatLocalTime(null)).toBe("—");

    const q = normalizeQuotaSnapshot({
      supported: true,
      windows: [
        { id: "five_hour", label: "5 小时", remainingPercent: 70, resetAt: at(150 * MIN) },
        { id: "seven_day", label: "7 天", remainingPercent: 22, resetAt: at((5 * 1440 + 7 * 60) * MIN) },
        { id: "monthly", label: "月度", remainingPercent: 10, resetAt: at((12 * 1440 + 9 * 60) * MIN) },
      ],
    }, now);
    const five = q.windows[0]!;
    const seven = q.windows[1]!;
    const monthly = q.windows[2]!;
    expect(formatWindowCell(five, "left", now)).toBe("70% 2h•30m/5h");
    expect(formatWindowCell(five, "used", now)).toBe("30% 2h•30m/5h");
    expect(formatWindowCell(seven, "left", now)).toBe("22% 5d•7h/7d");
    expect(formatWindowCell(monthly, "left", now)).toBe("10% 12d•9h/30d");
    expect(monthly.isLow).toBe(true);

    const soon = normalizeQuotaSnapshot({ supported: true, windows: [{ id: "five_hour", remainingPercent: 38, resetAt: at(38 * MIN) }] }, now);
    expect(formatWindowCell(soon.fiveHour, "left", now)).toBe("38% 38m/5h");
    const exactDays = normalizeQuotaSnapshot({ supported: true, windows: [{ id: "seven_day", remainingPercent: 50, resetAt: at(4 * 1440 * MIN) }] }, now);
    expect(formatWindowCell(exactDays.weekly, "left", now)).toBe("50% 4d/7d");
    const past = normalizeQuotaSnapshot({ supported: true, windows: [{ id: "five_hour", remainingPercent: 30, resetAt: at(-HOUR) }] }, now);
    expect(formatWindowCell(past.fiveHour, "left", now)).toBe("已重置");
    expect(formatWindowCell(null, "left", now)).toBe("—");

    // 无 7d 窗口时第二格回落月度
    const [c1, c2] = homeWindowPair(q.windows.filter((w) => w.bucket !== "7d"));
    expect(c1?.bucket).toBe("5h");
    expect(c2?.bucket).toBe("30d");

    // pinned：默认前三 / 已选保持顺序 / 删除补位 / 不足三条有几条显示几条；换条互换与替换
    const profs = defaultProfiles().map((p) => normalizeProfile(p));
    const pool = defaultApiPool().map((e) => normalizeApiPoolEntry(e));
    const rows = buildUsageRows(profs, pool);
    expect(resolvePinnedRows(rows, []).map((r) => r.key)).toEqual(["auth:claude-old", "auth:claude-new", "auth:codex-1"]);
    expect(resolvePinnedRows(rows, ["auth:codex-1", "auth:gone", "auth:claude-old"]).map((r) => r.key)).toEqual(["auth:codex-1", "auth:claude-old", "auth:claude-new"]);
    expect(swapPinnedKeys(["a", "b", "c"], 0, "b")).toEqual(["b", "a", "c"]);
    expect(swapPinnedKeys(["a", "b", "c"], 2, "z")).toEqual(["a", "b", "z"]);
    expect(resolvePinnedRows(rows.slice(0, 2), []).map((r) => r.key)).toEqual(["auth:claude-old", "auth:claude-new"]);

    // 前端不再合并旧值：后端保留旧窗口 + error 时 staleError 成立；空 windows 无 error（退出登录）直接清空、不残留。
    const retainedByBackend = normalizeQuotaSnapshot(
      { supported: true, error: "boom", windows: [{ id: "five_hour", remainingPercent: 42, resetAt: at(2 * HOUR) }], updatedAt: "2026-12-12T00:00:00.000Z" },
      now,
    );
    expect(retainedByBackend.windows).toHaveLength(1);
    expect(retainedByBackend.fiveHour?.remainingPercent).toBe(42);
    expect(retainedByBackend.error).toBe("boom");
    expect(retainedByBackend.staleError).toBe(true);
    const emptyWithError = normalizeQuotaSnapshot({ supported: true, error: "boom", windows: [], updatedAt: at(-MIN) }, now);
    expect(emptyWithError.windows).toHaveLength(0);
    expect(emptyWithError.staleError).toBe(false);
    const clearedAfterLogout = normalizeQuotaSnapshot({ supported: true, windows: [], updatedAt: at(-MIN) }, now);
    expect(clearedAfterLogout.windows).toHaveLength(0);
    expect(clearedAfterLogout.error).toBeNull();
    expect(clearedAfterLogout.staleError).toBe(false);
  });

  test("buildUsageRows splits agy by group with suffixed keys", () => {
    const profile = normalizeProfile({ id: "agy-1", agent: "antigravity", name: "Agy Acc", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: agySnap() });
    const rows = buildUsageRows([profile], []);
    expect(rows.map((r) => r.key)).toEqual(["auth:agy-1:gemini", "auth:agy-1:claude_gpt"]);
    expect(rows[0]?.windows.map((w) => w.bucket)).toEqual(["5h", "7d"]);
    expect(rows[1]?.windows.map((w) => w.bucket)).toEqual(["5h", "30d"]);
    expect(rows[0] && rows[0].kind === "auth" ? rows[0].groupLabel : null).toBe("Gemini");
    expect(rows[1] && rows[1].kind === "auth" ? rows[1].groupLabel : null).toBe("Claude/GPT");
  });

  test("#2/C599: list 500 and network failure are ok:false (never masquerade as empty list); api-pool 404 degrades", async () => {
    const failing500 = makeFetch({ profilesStatusAfterFirst: 500 });
    // 首读成功、第二读起 profiles 500（经 fetchProfiles 的结果形状守护）
    const first = await fetchProfiles(failing500.fetchImpl);
    expect(first.ok).toBe(true);
    const second = await fetchProfiles(failing500.fetchImpl);
    expect(second.ok).toBe(false);
    expect(second.items).toEqual([]);
    expect(second.error).toContain("500");

    const throwing = (async () => { throw new Error("network down"); }) as unknown as typeof fetch;
    const netProfiles = await fetchProfiles(throwing);
    expect(netProfiles.ok).toBe(false);
    expect(netProfiles.items).toEqual([]);
    const netPool = await fetchApiPool(throwing);
    expect(netPool.ok).toBe(false);
    const netTrigger = await triggerUsageRefresh(0, throwing);
    expect(netTrigger.ok).toBe(false);
    expect(netTrigger.error).toBeTruthy();

    const gone = makeFetch({ apiPoolStatus: 404 });
    const pool404 = await fetchApiPool(gone.fetchImpl);
    expect(pool404).toEqual(expect.objectContaining({ ok: true, notFound: true, items: [] }));
  });

  test("#3/C599: vendorId wins over provider for preset name and grouping (glm/unknown -> 智谱 GLM)", () => {
    const entry = normalizeApiPoolEntry({
      id: "pool-glm-1", name: "GLM Pool", vendorId: "glm", provider: "unknown",
      createdAt: "2026-02-01T00:00:00.000Z", quota: snap(66, 77),
    });
    expect(entry.vendorId).toBe("glm");
    const groups = groupApiPoolByProvider([entry]);
    expect(groups).toHaveLength(1);
    expect(groups[0]?.vendorId).toBe("glm");
    expect(groups[0]?.provider).toBe("智谱 GLM");
    const rows = buildUsageRows([], [entry]);
    expect(rows[0]).toEqual(expect.objectContaining({ kind: "api", vendorId: "glm", provider: "智谱 GLM" }));
    // 无 vendorId 时回落 provider（旧数据兼容）
    const legacy = normalizeApiPoolEntry({ id: "pool-kimi-1", name: "Kimi Pool", provider: "kimi", createdAt: "2026-02-01T00:00:00.000Z" });
    expect(legacy.vendorId).toBe("kimi");
    expect(groupApiPoolByProvider([legacy])[0]?.provider).toBe("月之暗面 Kimi");
  });

  test("S7: auth rows follow AGENT_DISPLAY_ORDER (claude < grok < pi < copilot < devin)", () => {
    const mk = (agent: string) =>
      normalizeProfile({ id: `${agent}-1`, agent, name: `${agent} acct`, authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z" });
    const rows = buildUsageRows([mk("devin"), mk("copilot"), mk("pi"), mk("grok"), mk("claude")], []);
    expect(rows.map((r) => (r.kind === "auth" ? r.agent : "api"))).toEqual([
      "claude", "grok", "pi", "copilot", "devin",
    ]);
  });

  test("S7: user vendor (user-*) resolves display name from vendorLabels/vendorLabel, not as custom", () => {
    const entry = normalizeApiPoolEntry({
      id: "pool-user-1", name: "My Relay", vendorId: "user-ab12cd34", provider: "user-ab12cd34",
      createdAt: "2026-02-01T00:00:00.000Z",
    });
    expect(entry.vendorId).toBe("user-ab12cd34");
    const byMap = groupApiPoolByProvider([entry], { "user-ab12cd34": "我的中转" });
    expect(byMap[0]?.provider).toBe("我的中转");
    expect(byMap[0]?.vendorId).toBe("user-ab12cd34");

    const labelled = normalizeApiPoolEntry({
      id: "pool-user-2", name: "Second", vendorId: "user-creator99", provider: "user-creator99",
      vendorLabel: "Creator Vendor",
      createdAt: "2026-02-02T00:00:00.000Z",
    });
    expect(groupApiPoolByProvider([labelled])[0]?.provider).toBe("Creator Vendor");

    const rows = buildUsageRows([], [entry], { vendorLabels: { "user-ab12cd34": "我的中转" } });
    expect(rows[0]).toEqual(expect.objectContaining({ kind: "api", vendorId: "user-ab12cd34", provider: "我的中转" }));
  });

  test("#1/#10/C599 pure: resetPassed recomputed from now; used mode resets to 0%, left mode to 100%", () => {
    const before = Date.now();
    const q = normalizeQuotaSnapshot(
      { supported: true, windows: [{ id: "five_hour", remainingPercent: 18, resetAt: new Date(before + 60_000).toISOString() }] },
      before,
    );
    const win = q.fiveHour!;
    expect(win.resetPassed).toBe(false);
    expect(isWindowResetPassed(win, before)).toBe(false);
    expect(formatWindowCell(win, "used", before)).not.toBe("已重置");
    const after = before + 120_000;
    expect(isWindowResetPassed(win, after)).toBe(true);
    expect(displayPercentValue(win, "used", after)).toBe(0);
    expect(displayPercentValue(win, "left", after)).toBe(100);
    expect(formatWindowCell(win, "used", after)).toBe("已重置");
    expect(formatWindowCell(win, "used", after, (k, v) => translate("en", k, v))).toBe("Reset");
    expect(formatResetCountdown(win.resetsAt, after, (k, v) => translate("en", k, v))).toBe("Reset");
  });
});

/* ------------------------------------------------------- component AT */

describe("CodingHub usage components (AT4)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;

  beforeEach(() => {
    page = openPage("https://codinghub.example/");
    for (const [key, value] of Object.entries({
      HTMLElement: page.window.HTMLElement,
      Event: page.window.Event,
      MouseEvent: (page.window as unknown as { MouseEvent: unknown }).MouseEvent,
      localStorage: page.window.localStorage,
      sessionStorage: page.window.sessionStorage,
      matchMedia: page.window.matchMedia.bind(page.window),
    })) {
      descriptors.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
      Object.defineProperty(globalThis, key, { configurable: true, value });
    }
    Object.assign(page.window, { setTimeout, clearTimeout });
  });

  afterEach(async () => {
    await page.close();
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    descriptors.clear();
  });

  const flush = async () => {
    for (let i = 0; i < 4; i += 1) {
      await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    }
  };

  const waitFor = async (pred: () => boolean, timeoutMs = 2000) => {
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      if (pred()) return;
      await act(async () => { await new Promise((r) => setTimeout(r, 10)); });
    }
    expect(pred()).toBe(true);
  };

  const seed = (patch: Record<string, unknown> = {}) => {
    // 默认中文（既有用量文案断言均为中文）；英文用例显式传 language:"en" 覆盖。
    page.window.localStorage.setItem(SETTINGS_STORAGE_KEY, JSON.stringify({ showUsage: true, usageCount: "left", usageGlance: "session", language: "zh", ...patch }));
  };

  const renderUsed = async (node: React.ReactNode, patch: Record<string, unknown> = {}) => {
    seed(patch);
    await page.render(<SettingsProvider>{node}</SettingsProvider>);
    await flush();
  };

  const click = async (el: Element) => {
    await act(async () => { (el as HTMLElement).click(); });
    await flush();
  };

  const bar = (extra: Partial<React.ComponentProps<typeof CodingHubUsageBar>> = {}, fetchImpl?: typeof fetch) => (
    <CodingHubUsageBar
      selectedMachineId="local"
      selectedPaneId={null}
      selectedPaneAgent={null}
      selectedPaneHerdrAddress={null}
      fetchImpl={fetchImpl}
      {...extra}
    />
  );

  const pinnedKeys = () => [...page.container.querySelectorAll("[data-usage-pinned-row]")].map((el) => el.getAttribute("data-usage-pinned-row"));

  /* ---------------------------------------------- settings page (S7 §四) */

  test("Page: three blocks, no glance option, auth AGENT_ORDER groups, API rows exactly pool entries, omp/managed excluded", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    const text = page.container.textContent ?? "";
    expect(text).toContain("显示设置");
    expect(text).toContain("鉴权账户");
    expect(text).toContain("第三方 API");
    expect(page.container.querySelector("[data-usage-glance-option]")).toBeNull();
    expect(text).not.toContain("Omp One");
    expect(text).not.toContain("Codex API Card");

    const groups = [...page.container.querySelectorAll("[data-usage-agent-group]")].map((el) => el.getAttribute("data-usage-agent-group"));
    expect(groups).toEqual(["claude", "codex", "pi"]);
    const claudeRows = [...page.container.querySelectorAll('[data-usage-agent-group="claude"] [data-usage-row]')].map((el) => el.getAttribute("data-usage-row"));
    expect(claudeRows).toEqual(["auth:claude-old", "auth:claude-new"]); // 原生在前、副本在后

    const apiCount = page.container.querySelectorAll('[data-ch-usage-api] [data-usage-row]').length;
    expect(apiCount).toBe(3); // 池 3 条恰 3 条
    const providers = [...page.container.querySelectorAll("[data-usage-provider-group]")].map((el) => el.getAttribute("data-usage-provider-group"));
    expect(providers).toEqual(["openai", "anthropic"]);
  });

  test("Page: uninstalled agent with no data is hidden; with data it stays", async () => {
    const profiles = [
      { id: "kimi-1", agent: "kimi", name: "Kimi NoData", authKind: "oauth", createdAt: "2026-01-02T00:00:00.000Z" },
      { id: "codex-x", agent: "codex", name: "Codex HasData", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: snap(40, 50) },
    ];
    const { fetchImpl } = makeFetch({
      profiles,
      apiPool: [],
      instances: [],
      engines: { engines: { kimi: { installed: false }, codex: { installed: false } } },
    });
    await renderUsed(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    await flush();
    expect(page.container.querySelector('[data-usage-agent-group="kimi"]')).toBeNull();
    expect(page.container.textContent).not.toContain("Kimi NoData");
    expect(page.container.querySelector('[data-usage-agent-group="codex"]')).not.toBeNull();
  });

  test("Page: agy two group rows, monthly window shown, kimi monthly 10% highlighted low", async () => {
    const profiles = [
      { id: "agy-1", agent: "antigravity", name: "Agy Acc", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: agySnap() },
    ];
    const apiPool = [
      { id: "pool-kimi-1", name: "kimi", provider: "kimi", createdAt: "2026-02-01T00:00:00.000Z", updatedAt: "2026-02-01T00:00:00.000Z", quota: monthlySnap(100, 10) },
    ];
    const { fetchImpl } = makeFetch({ profiles, apiPool, instances: [] });
    await renderUsed(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    const agyRows = [...page.container.querySelectorAll('[data-usage-agent-group="antigravity"] [data-usage-row]')].map((el) => el.getAttribute("data-usage-row"));
    expect(agyRows).toEqual(["auth:agy-1:gemini", "auth:agy-1:claude_gpt"]);
    const cptRow = page.container.querySelector('[data-usage-row="auth:agy-1:claude_gpt"]')!;
    expect(cptRow.textContent).toContain("33%"); // 月度窗口在
    expect(cptRow.textContent).toContain("30d");
    const kimiRow = page.container.querySelector('[data-usage-row="api:pool-kimi-1"]')!;
    expect(kimiRow.getAttribute("data-low")).toBe("true");
    expect(kimiRow.querySelector(".is-low")).not.toBeNull();
    expect(kimiRow.textContent).toContain("10%");
  });

  test("Page: count toggle switches percent, local times only (no raw ISO), watching disables refreshes", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    expect(page.container.querySelector('[data-usage-count-option="left"]')?.getAttribute("aria-pressed")).toBe("true");
    await click(page.container.querySelector('[data-usage-count-option="used"]')!);
    // claude-old 五小时：剩余 20% → 已用 80%
    expect(page.container.querySelector('[data-usage-row="auth:claude-old"]')?.textContent).toContain("80%");
    // 页面无原始 ISO 字符串；更新时间是本地格式
    expect(page.container.textContent ?? "").not.toMatch(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/);
    const updated = page.container.querySelector("[data-usage-updated-at]")?.textContent ?? "";
    expect(updated.length).toBeGreaterThan(0);
    expect(updated).not.toContain("T");

    const second = makeFetch();
    await page.render(<SettingsProvider><CodingHubUsagePage watching fetchImpl={second.fetchImpl} /></SettingsProvider>);
    await flush();
    expect((page.container.querySelector<HTMLButtonElement>('[data-usage-action="refresh-all"]'))?.disabled).toBe(true);
    expect((page.container.querySelector<HTMLButtonElement>('[data-usage-refresh="auth:claude-old"]'))?.disabled).toBe(true);
  });

  test("Page: single-row refresh posts only that row and disables only that row (gate)", async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => { release = resolve; });
    const updatedProfiles = defaultProfiles().map((p) => (p.id === "claude-old" ? { ...p, quota: snap(11, 22) } : p));
    const { fetchImpl, calls } = makeFetch({
      profilesSequence: [defaultProfiles(), updatedProfiles],
      profileQuotas: { "claude-old": snap(11, 22) },
      profileQuotaGate: gate,
    });
    await renderUsed(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    const btnOld = page.container.querySelector<HTMLButtonElement>('[data-usage-refresh="auth:claude-old"]')!;
    await act(async () => { btnOld.click(); });
    // 闸门未放行：仅本行禁用并忙碌，其余行与全部刷新不受影响（全部刷新按钮此时可用）
    const btnOldNow = page.container.querySelector<HTMLButtonElement>('[data-usage-refresh="auth:claude-old"]')!;
    const btnNew = page.container.querySelector<HTMLButtonElement>('[data-usage-refresh="auth:claude-new"]')!;
    expect(btnOldNow.disabled).toBe(true);
    expect(btnNew.disabled).toBe(false);
    expect(postCalls(calls, "/profiles/claude-old/quota")).toHaveLength(1);
    expect(postCalls(calls, "/profiles/claude-new/quota")).toHaveLength(0);
    expect(postCalls(calls, "/usage/refresh")).toHaveLength(0);
    release();
    await flush();
    await waitFor(() => (page.container.querySelector('[data-usage-row="auth:claude-old"]')?.textContent ?? "").includes("11%"));
    expect((page.container.querySelector<HTMLButtonElement>('[data-usage-refresh="auth:claude-old"]'))?.disabled).toBe(false);
  });

  test("Page: backend retains old windows with error on refresh failure, marks only that row stale", async () => {
    const first = defaultProfiles();
    // 后端契约 5：刷新失败时返回旧窗口 + error，前端直接信任该返回值（不再前端合并）。
    const second = [
      {
        id: "claude-old", agent: "claude", name: "Claude Old", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z",
        quota: {
          supported: true, error: "boom-network", updatedAt: "2026-12-12T00:00:00.000Z",
          windows: [
            { id: "five_hour", label: "5 小时窗口", remainingPercent: 20, resetAt: iso(2 * HOUR) },
            { id: "seven_day", label: "7 天窗口", remainingPercent: 40, resetAt: iso(72 * HOUR) },
          ],
        },
      },
      { id: "claude-new", agent: "claude", name: "Claude New", authKind: "oauth", createdAt: "2026-01-04T00:00:00.000Z", quota: snap(70, 60) },
    ];
    const { fetchImpl } = makeFetch({ profilesSequence: [first, second], profileQuotas: { "claude-old": snap(20, 40) }, apiPool: [], instances: [] });
    await renderUsed(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    expect(page.container.querySelector('[data-usage-row="auth:claude-old"]')?.textContent).toContain("20%");
    await click(page.container.querySelector<HTMLButtonElement>('[data-usage-refresh="auth:claude-old"]')!);
    const row = page.container.querySelector('[data-usage-row="auth:claude-old"]')!;
    expect(row.textContent).toContain("20%"); // 后端返回的旧窗口原样展示
    expect(row.classList.contains("is-stale")).toBe(true);
    expect(row.getAttribute("title")).toContain("boom-network");
    expect(row.getAttribute("title")).not.toContain("2026-12-12T00:00:00");
    const other = page.container.querySelector('[data-usage-row="auth:claude-new"]')!;
    expect(other.classList.contains("is-stale")).toBe(false);
  });

  test("Page: backend empty windows without error (logged out) clears old values immediately (#2)", async () => {
    const first = defaultProfiles();
    const second = [
      { id: "claude-old", agent: "claude", name: "Claude Old", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: { supported: true, windows: [], updatedAt: "2026-12-12T00:00:00.000Z" } },
      { id: "claude-new", agent: "claude", name: "Claude New", authKind: "oauth", createdAt: "2026-01-04T00:00:00.000Z", quota: snap(70, 60) },
    ];
    const { fetchImpl } = makeFetch({ profilesSequence: [first, second], profileQuotas: { "claude-old": snap(20, 40) }, apiPool: [], instances: [] });
    await renderUsed(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    expect(page.container.querySelector('[data-usage-row="auth:claude-old"]')?.textContent).toContain("20%");
    await click(page.container.querySelector<HTMLButtonElement>('[data-usage-refresh="auth:claude-old"]')!);
    const row = page.container.querySelector('[data-usage-row="auth:claude-old"]')!;
    expect(row.textContent).not.toContain("20%"); // 空窗口无错误：旧数立即清空
    expect(row.classList.contains("is-stale")).toBe(false);
  });

  test("Page renders without a SettingsProvider (fallback)", async () => {
    const { fetchImpl } = makeFetch();
    seed();
    await page.render(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    await flush();
    expect(page.container.querySelector('[data-ch-usage-page="1"]')).not.toBeNull();
    expect(page.container.querySelector('[data-usage-row="auth:claude-old"]')).not.toBeNull();
  });

  test("Statuses: expired/failed/reset/no-data render in Page without crashing", async () => {
    const profiles = [
      { id: "expired-1", agent: "claude", name: "Expired Acc", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: { supported: true, isForbidden: true, error: "403 forbidden", windows: [], updatedAt: "2026-12-12T00:00:00.000Z" } },
      { id: "failed-1", agent: "codex", name: "Failed Acc", authKind: "oauth", createdAt: "2026-01-02T00:00:00.000Z", quota: { supported: true, error: "network timeout", windows: [], updatedAt: "2026-12-12T00:00:00.000Z" } },
      {
        id: "reset-1", agent: "pi", name: "Reset Acc", authKind: "oauth", createdAt: "2026-01-03T00:00:00.000Z",
        quota: { supported: true, windows: [
          { id: "five_hour", label: "5 小时", remainingPercent: 30, resetAt: iso(-HOUR) },
          { id: "seven_day", label: "7 天", remainingPercent: 40, resetAt: iso(-HOUR) },
        ], updatedAt: "2026-12-12T00:00:00.000Z" },
      },
      { id: "nodata-1", agent: "kimi", name: "NoData Acc", authKind: "oauth", createdAt: "2026-01-04T00:00:00.000Z", quota: { supported: false, windows: [], updatedAt: "2026-12-12T00:00:00.000Z" } },
    ];
    const { fetchImpl } = makeFetch({ profiles, apiPool: [], instances: [] });
    await renderUsed(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    expect(page.container.querySelector('[data-usage-row="auth:expired-1"]')?.textContent).toContain("已过期");
    expect(page.container.querySelector('[data-usage-row="auth:failed-1"]')?.textContent).toContain("失败");
    expect(page.container.querySelector('[data-usage-row="auth:reset-1"]')?.textContent).toContain("已重置");
    expect(page.container.querySelector('[data-usage-row="auth:nodata-1"]')?.textContent).toContain("无数据");
  });

  /* ---------------------------------------------- home bar (S7 §五) */

  test("Bar: default first three rows with double-cell format, no folding/popover", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(bar({}, fetchImpl));
    expect(pinnedKeys()).toEqual(["auth:claude-old", "auth:claude-new", "auth:codex-1"]);
    const first = page.container.querySelector('[data-usage-pinned-row="auth:claude-old"]')!;
    expect(first.textContent).toContain("20%");
    expect(first.textContent).toContain("/5h");
    expect(first.textContent).toContain("40%");
    expect(first.textContent).toContain("/7d");
    expect(page.container.querySelector("[data-usage-folded]")).toBeNull();
    expect(page.container.querySelector("[data-usage-menu]")).toBeNull();
    expect(page.container.textContent).not.toContain("+2");
  });

  test("Bar: click a row, choose another entry, pinned persists across reload", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(bar({}, fetchImpl));
    await click(page.container.querySelector('[data-usage-pinned-row="auth:claude-old"]')!);
    const menu = page.container.querySelector('[role="dialog"][data-usage-menu]')!;
    expect(menu).not.toBeNull();
    expect(menu.textContent).toContain("鉴权账户");
    expect(menu.textContent).toContain("第三方 API");
    await click(menu.querySelector('[data-usage-menu-item="auth:pi-early"]')!);
    expect(pinnedKeys()).toEqual(["auth:pi-early", "auth:claude-new", "auth:codex-1"]);
    const stored = JSON.parse(page.window.localStorage.getItem(SETTINGS_STORAGE_KEY) ?? "{}") as { usagePinned?: unknown };
    expect(stored.usagePinned).toEqual(["auth:pi-early", "auth:claude-new", "auth:codex-1"]);

    // 重载（重新挂载 Provider）后保留选择
    await page.render(<SettingsProvider>{bar({}, fetchImpl)}</SettingsProvider>);
    await flush();
    expect(pinnedKeys()).toEqual(["auth:pi-early", "auth:claude-new", "auth:codex-1"]);
  });

  test("Bar: choosing an entry already shown elsewhere swaps the two rows", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(bar({}, fetchImpl));
    await click(page.container.querySelector('[data-usage-pinned-row="auth:claude-old"]')!);
    const menu = page.container.querySelector("[data-usage-menu]")!;
    const itemNew = menu.querySelector('[data-usage-menu-item="auth:claude-new"]')!;
    expect(itemNew.querySelector(".ch-usage-at")?.textContent).toBe("2");
    await click(itemNew);
    expect(pinnedKeys()).toEqual(["auth:claude-new", "auth:claude-old", "auth:codex-1"]);
    const stored = JSON.parse(page.window.localStorage.getItem(SETTINGS_STORAGE_KEY) ?? "{}") as { usagePinned?: unknown };
    expect(stored.usagePinned).toEqual(["auth:claude-new", "auth:claude-old", "auth:codex-1"]);
  });

  test("Bar: deleted pinned entry is filled by next menu-order entry; fewer than three shows fewer", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(bar({}, fetchImpl), { usagePinned: ["auth:claude-old", "auth:gone-x", "auth:codex-1"] });
    expect(pinnedKeys()).toEqual(["auth:claude-old", "auth:codex-1", "auth:claude-new"]);

    const small = makeFetch({
      profiles: [
        { id: "claude-a", agent: "claude", name: "Claude A", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: snap(50, 50) },
        { id: "claude-b", agent: "claude", name: "Claude B", authKind: "oauth", createdAt: "2026-01-02T00:00:00.000Z", quota: snap(60, 60) },
      ],
      apiPool: [],
      instances: [],
    });
    await page.render(<SettingsProvider>{bar({}, small.fetchImpl)}</SettingsProvider>);
    await flush();
    expect(pinnedKeys()).toEqual(["auth:claude-a", "auth:claude-b"]);
  });

  test("Bar: no 7d window shows /30d second cell; monthly 10% is low-highlighted", async () => {
    const { fetchImpl } = makeFetch({
      profiles: [],
      apiPool: [{ id: "pool-kimi-1", name: "kimi", provider: "kimi", createdAt: "2026-02-01T00:00:00.000Z", quota: monthlySnap(100, 10) }],
      instances: [],
    });
    await renderUsed(bar({}, fetchImpl));
    expect(pinnedKeys()).toEqual(["api:pool-kimi-1"]);
    const row = page.container.querySelector('[data-usage-pinned-row="api:pool-kimi-1"]')!;
    expect(row.textContent).toContain("/30d");
    expect(row.textContent).toContain("10%");
    expect(row.classList.contains("is-low")).toBe(true);
    // API 图标带钥匙角标
    expect(row.querySelector(".ch-usage-key-badge")).not.toBeNull();
  });

  test("Bar: refresh-these-three dedupes agy two groups of same account to one request", async () => {
    const { fetchImpl, calls } = makeFetch({
      profiles: [
        { id: "agy-1", agent: "antigravity", name: "Agy Acc", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: agySnap() },
        { id: "claude-1", agent: "claude", name: "Claude One", authKind: "oauth", createdAt: "2026-01-02T00:00:00.000Z", quota: snap(50, 50) },
      ],
      apiPool: [],
      instances: [],
      profileQuotas: { "agy-1": agySnap(), "claude-1": snap(51, 51) },
    });
    await renderUsed(bar({}, fetchImpl), { usagePinned: ["auth:agy-1:gemini", "auth:agy-1:claude_gpt", "auth:claude-1"] });
    expect(pinnedKeys()).toEqual(["auth:agy-1:gemini", "auth:agy-1:claude_gpt", "auth:claude-1"]);
    await click(page.container.querySelector('[data-usage-action="refresh-pinned"]')!);
    expect(postCalls(calls, "/profiles/agy-1/quota")).toHaveLength(1);
    expect(postCalls(calls, "/profiles/claude-1/quota")).toHaveLength(1);
    expect(postCalls(calls, "/usage/refresh")).toHaveLength(0);
  });

  test("Bar: refresh-all calls contract 5 with maxAgeSeconds 0 and polls progress", async () => {
    const { fetchImpl, calls } = makeFetch({
      usageRefreshPost: { running: true, total: 3, done: 1 },
      usageRefreshGetSequence: [
        { running: true, total: 3, done: 2 },
        { running: false, total: 3, done: 3 },
      ],
    });
    await renderUsed(bar({ refreshStatusPollMs: 5 }, fetchImpl));
    const allBtn = page.container.querySelector<HTMLButtonElement>('[data-usage-action="refresh-all"]')!;
    await act(async () => { allBtn.click(); });
    await flush();
    // 轮询完成前两个刷新按钮都禁用
    const pinBtn = page.container.querySelector<HTMLButtonElement>('[data-usage-action="refresh-pinned"]')!;
    const posts = postCalls(calls, "/usage/refresh");
    expect(posts).toHaveLength(1);
    expect(JSON.parse(posts[0]!.body ?? "{}")).toEqual({ maxAgeSeconds: 0 });
    await waitFor(() => calls.filter((c) => c.method === "GET" && c.url.includes("/usage/refresh")).length >= 2);
    await waitFor(() => !(page.container.querySelector<HTMLButtonElement>('[data-usage-action="refresh-all"]'))?.disabled);
    expect(pinBtn.disabled).toBe(false);
  });

  test("Bar: refresh-all word is literally 'all' in both zh and en, aria-label goes through i18n", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(bar({}, fetchImpl), { language: "zh" });
    let btn = page.container.querySelector<HTMLButtonElement>('[data-usage-action="refresh-all"]')!;
    expect(btn.textContent).toContain("all");
    expect(btn.getAttribute("aria-label")).not.toBe("all");
    expect((btn.getAttribute("aria-label") ?? "").length).toBeGreaterThan(2);

    await page.render(<SettingsProvider>{bar({}, fetchImpl)}</SettingsProvider>);
    await flush();
    // 切到英文：种子里写入 language=en 后以新 key 强制 Provider 重挂载（种子只在挂载时读取）
    seed({ language: "en" });
    await page.render(<SettingsProvider key="en-provider">{bar({}, fetchImpl)}</SettingsProvider>);
    await flush();
    btn = page.container.querySelector<HTMLButtonElement>('[data-usage-action="refresh-all"]')!;
    expect(btn.textContent).toContain("all");
    expect(btn.getAttribute("aria-label")).toBe("Refresh all");
  });

  test("Bar: settings gear only when onOpenSettings provided; click opens settings", async () => {
    const { fetchImpl } = makeFetch();
    let opened = 0;
    await renderUsed(bar({ onOpenSettings: () => { opened += 1; } }, fetchImpl));
    const gear = page.container.querySelector<HTMLButtonElement>('[data-usage-action="open-settings"]')!;
    expect(gear).not.toBeNull();
    await click(gear);
    expect(opened).toBe(1);

    await page.render(<SettingsProvider>{bar({}, fetchImpl)}</SettingsProvider>);
    await flush();
    expect(page.container.querySelector('[data-usage-action="open-settings"]')).toBeNull();
  });

  test("Bar: menu closes on Escape and outside click", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(bar({}, fetchImpl));
    await click(page.container.querySelector('[data-usage-pinned-row="auth:claude-old"]')!);
    expect(page.container.querySelector("[data-usage-menu]")).not.toBeNull();
    await act(async () => {
      document.dispatchEvent(new page.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(page.container.querySelector("[data-usage-menu]")).toBeNull();

    await click(page.container.querySelector('[data-usage-pinned-row="auth:claude-old"]')!);
    expect(page.container.querySelector("[data-usage-menu]")).not.toBeNull();
    await act(async () => {
      document.dispatchEvent(new page.window.Event("pointerdown", { bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(page.container.querySelector("[data-usage-menu]")).toBeNull();
  });

  test("Bar: showUsage=false renders nothing and does not fetch/poll", async () => {
    const { fetchImpl, calls } = makeFetch();
    await renderUsed(bar({}, fetchImpl), { showUsage: false });
    expect(page.container.querySelector("[data-ch-usage-bar]")).toBeNull();
    expect(calls.filter((c) => c.url.startsWith("/_panel/api/v1/"))).toHaveLength(0);
  });

  test("Bar: non-local machine renders nothing and does not fetch", async () => {
    const { fetchImpl, calls } = makeFetch();
    await renderUsed(bar({ selectedMachineId: "remote-1" }, fetchImpl));
    expect(page.container.querySelector("[data-ch-usage-bar]")).toBeNull();
    expect(calls.filter((c) => c.url.startsWith("/_panel/api/v1/"))).toHaveLength(0);
  });

  test("Bar: reading the list makes zero quota/external requests (S7)", async () => {
    const { fetchImpl, calls } = makeFetch({
      profiles: [{ id: "claude-q", agent: "claude", name: "Claude Q", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z" }],
      apiPool: [{ id: "pool-x", name: "Pool X", provider: "kimi", createdAt: "2026-02-01T00:00:00.000Z" }],
      instances: [],
      profileQuotas: { "claude-q": snap(33, 44) },
      poolQuotas: { "pool-x": snap(55, 66) },
    });
    await renderUsed(bar({}, fetchImpl));
    expect(calls.length).toBeGreaterThan(0);
    expect(calls.filter((c) => c.url.includes("/quota"))).toHaveLength(0);
    expect(calls.filter((c) => c.method === "POST")).toHaveLength(0);
    expect(calls.every((c) => c.method === "GET")).toBe(true);
  });

  test("Bar auto-refresh: 60s tick posts maxAgeSeconds 600; hidden page skips; visible resumes", async () => {
    const { fetchImpl, calls } = makeFetch();
    await renderUsed(bar({ pollMs: 30 }, fetchImpl));
    const autoPosts = () => calls.filter((c) => c.method === "POST" && c.url.includes("/usage/refresh") && (c.body ?? "").includes('"maxAgeSeconds":600'));
    await waitFor(() => autoPosts().length >= 1);

    let hidden = false;
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => (hidden ? "hidden" : "visible") });
    hidden = true;
    const beforeHidden = calls.length;
    await act(async () => { await new Promise((r) => setTimeout(r, 120)); });
    await flush();
    expect(calls.length).toBe(beforeHidden); // 隐藏期间整 tick 跳过：不查列表也不触发

    hidden = false;
    const beforeVisible = autoPosts().length;
    await act(async () => {
      document.dispatchEvent(new page.window.Event("visibilitychange") as unknown as Event);
    });
    await waitFor(() => autoPosts().length > beforeVisible);
  });

  test("Bar: narrow sidebar still shows the fixed three rows (no folding)", async () => {
    Object.defineProperty(page.window.HTMLElement.prototype, "clientWidth", {
      configurable: true,
      get(this: HTMLElement) {
        if (this.hasAttribute?.("data-ch-usage-bar")) return 90;
        return 0;
      },
    });
    const { fetchImpl } = makeFetch();
    await renderUsed(bar({}, fetchImpl));
    expect(pinnedKeys()).toEqual(["auth:claude-old", "auth:claude-new", "auth:codex-1"]);
    expect(page.container.querySelector("[data-usage-folded]")).toBeNull();
  });

  test("API pool 404 degrades gracefully to auth-only pinned rows", async () => {
    const { fetchImpl } = makeFetch({ apiPoolStatus: 404 });
    await renderUsed(bar({}, fetchImpl));
    expect(pinnedKeys().every((k) => (k ?? "").startsWith("auth:"))).toBe(true);
    await click(page.container.querySelector('[data-usage-pinned-row="auth:claude-old"]')!);
    const menu = page.container.querySelector("[data-usage-menu]")!;
    expect(menu.querySelectorAll("[data-usage-menu-item^='api:']").length).toBe(0);
  });

  /* ---------------------------------------------- C599 #1/#2/#4/#5/#8 */

  test("#1/#10 Bar: countdown advances with time; past resetAt shows reset text and 0% energy in used mode", async () => {
    const resetAt = new Date(Date.now() + 900).toISOString();
    const profiles = [
      {
        id: "claude-soon", agent: "claude", name: "Claude Soon", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z",
        quota: {
          supported: true,
          windows: [
            { id: "five_hour", label: "5 小时", remainingPercent: 18, resetAt },
            { id: "seven_day", label: "7 天", remainingPercent: 60, resetAt: iso(72 * HOUR) },
          ],
          updatedAt: "2026-12-12T00:00:00.000Z",
        },
      },
    ];
    const { fetchImpl } = makeFetch({ profiles, apiPool: [], instances: [] });
    await renderUsed(bar({ pollMs: 40 }, fetchImpl), { usageCount: "used" });
    const firstCell = () => page.container.querySelector('[data-usage-pinned-row="auth:claude-soon"] [data-usage-window="5h"]');
    await waitFor(() => (firstCell()?.textContent ?? "").includes("82%"));
    expect(firstCell()?.getAttribute("style") ?? page.container.querySelector('[data-usage-pinned-row="auth:claude-soon"] .ch-usage-energy')?.getAttribute("style") ?? "").not.toContain("--v: 0%");
    // 时间推进越过 resetAt（自动 tick 带来新数据并刷新 now）：显示已重置，已用能量条归零。
    await waitFor(() => (page.container.querySelector('[data-usage-pinned-row="auth:claude-soon"]')?.textContent ?? "").includes("已重置"), 4000);
    const energy = page.container.querySelector('[data-usage-pinned-row="auth:claude-soon"] .ch-usage-energy');
    expect(energy?.getAttribute("style") ?? "").toContain("--v: 0%");
    expect(firstCell()?.textContent).not.toContain("82%");
  });

  test("#2 Bar: list request 500 after first load keeps whole previous list (no clearing, no alert on auto tick)", async () => {
    const { fetchImpl, calls } = makeFetch({ profilesStatusAfterFirst: 500 });
    await renderUsed(bar({ pollMs: 30 }, fetchImpl));
    expect(pinnedKeys()).toEqual(["auth:claude-old", "auth:claude-new", "auth:codex-1"]);
    const profilesGets = () => calls.filter((c) => c.method === "GET" && c.url.startsWith("/_panel/api/v1/profiles")).length;
    await waitFor(() => profilesGets() >= 3);
    await flush();
    expect(pinnedKeys()).toEqual(["auth:claude-old", "auth:claude-new", "auth:codex-1"]);
    expect(page.container.querySelector('[data-usage-pinned-row="auth:claude-old"]')?.textContent).toContain("20%");
    expect(page.container.querySelector('[role="alert"]')).toBeNull();
  });

  test("#4 Page: refresh-all completion forces a fresh list read even with an earlier in-flight load", async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => { release = resolve; });
    const oldProfiles = [
      { id: "claude-old", agent: "claude", name: "Claude Old", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: snap(20, 40) },
    ];
    const newestProfiles = [
      { id: "claude-old", agent: "claude", name: "Claude Old", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: snap(33, 44) },
    ];
    const { fetchImpl, calls } = makeFetch({ profilesSequence: [oldProfiles, newestProfiles], profilesGate: gate, apiPool: [], instances: [] });
    await renderUsed(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    // 首读仍在途（闸门未放）：点「立即刷新」；其完成后的读取必须等在途结束再发新请求拿最新值。
    const refreshAllBtn = page.container.querySelector<HTMLButtonElement>('[data-usage-action="refresh-all"]')!;
    await act(async () => { refreshAllBtn.click(); });
    release();
    await waitFor(() => (page.container.querySelector('[data-usage-row="auth:claude-old"]')?.textContent ?? "").includes("33%"));
    const profilesGets = calls.filter((c) => c.method === "GET" && c.url.startsWith("/_panel/api/v1/profiles")).length;
    expect(profilesGets).toBeGreaterThanOrEqual(2);
  });

  test("#5 Page/Bar: manual refresh failures show role=alert (all / single / these-three)", async () => {
    // 全部刷新失败（trigger 500）
    const failing = makeFetch({ usageRefreshPostStatus: 500 });
    await renderUsed(<CodingHubUsagePage fetchImpl={failing.fetchImpl} />);
    await click(page.container.querySelector<HTMLButtonElement>('[data-usage-action="refresh-all"]')!);
    await waitFor(() => page.container.querySelector('[role="alert"]') !== null);
    expect(page.container.querySelector('[role="alert"]')?.textContent).toContain("刷新失败");

    // 单项刷新失败（quota POST 无映射 → 404）
    const single = makeFetch();
    await page.render(<SettingsProvider><CodingHubUsagePage fetchImpl={single.fetchImpl} /></SettingsProvider>);
    await flush();
    await click(page.container.querySelector<HTMLButtonElement>('[data-usage-refresh="auth:claude-old"]')!);
    await waitFor(() => (page.container.querySelector('[role="alert"]')?.textContent ?? "").includes("刷新失败"));
  });

  test("#5 Bar: refresh-these-three manual failure shows alert; auto tick failure stays silent", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(bar({}, fetchImpl));
    await click(page.container.querySelector<HTMLButtonElement>('[data-usage-action="refresh-pinned"]')!);
    await waitFor(() => (page.container.querySelector('[role="alert"]')?.textContent ?? "").includes("刷新失败"));

    const auto = makeFetch({ usageRefreshPostStatus: 500 });
    await page.render(<SettingsProvider>{bar({ pollMs: 30 }, auto.fetchImpl)}</SettingsProvider>);
    await flush();
    await waitFor(() => auto.calls.filter((c) => c.method === "POST" && c.url.includes("/usage/refresh") && (c.body ?? "").includes('"maxAgeSeconds":600')).length >= 2);
    await flush();
    expect(page.container.querySelector('[role="alert"]')).toBeNull();
  });

  test("#3 Page: vendorId glm with provider unknown renders 智谱 GLM badge ZP grouped by vendorId", async () => {
    const { fetchImpl } = makeFetch({
      profiles: [],
      apiPool: [
        { id: "pool-glm-1", name: "GLM Pool", vendorId: "glm", provider: "unknown", createdAt: "2026-02-01T00:00:00.000Z", quota: snap(66, 77) },
      ],
      instances: [],
      engines: {},
    });
    await renderUsed(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    const group = page.container.querySelector('[data-usage-provider-group="glm"]')!;
    expect(group).not.toBeNull();
    expect(group.textContent).toContain("智谱 GLM");
    expect(group.textContent).not.toContain("unknown");
    const badge = group.querySelector('[data-vendor-badge="glm"]')!;
    expect(badge.textContent).toContain("ZP");
    expect(page.container.querySelector('[data-usage-row="api:pool-glm-1"]')).not.toBeNull();
  });

  test("#8 Bar i18n: zh/en toolbar + menu labels localize, internal 'all' word stays literal", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(bar({ onOpenSettings: () => {} }, fetchImpl), { language: "zh" });
    let allBtn = page.container.querySelector<HTMLButtonElement>('[data-usage-action="refresh-all"]')!;
    expect(allBtn.getAttribute("aria-label")).toBe("刷新全部账户和 API");
    expect(allBtn.getAttribute("title")).toBe("刷新全部账户和 API");
    expect(page.container.querySelector('[data-usage-action="refresh-pinned"]')?.getAttribute("aria-label")).toBe("刷新这三条");
    expect(page.container.querySelector('[data-usage-action="open-settings"]')?.getAttribute("aria-label")).toBe("设置");
    expect(allBtn.querySelector(".ch-usage-rf-word")?.textContent).toBe("all");
    await click(page.container.querySelector('[data-usage-pinned-row="auth:claude-old"]')!);
    const menu = page.container.querySelector('[role="dialog"][data-usage-menu]')!;
    expect(menu.getAttribute("aria-label")).toBe("选择显示的条目");
    expect(menu.textContent).toContain("鉴权账户");
    expect(menu.textContent).toContain("第三方 API");
    expect(menu.querySelector('[data-usage-menu-item="auth:claude-new"] .ch-usage-at')?.getAttribute("title")).toBe("正显示在第 2 条");

    seed({ language: "en" });
    await page.render(<SettingsProvider key="en-provider">{bar({ onOpenSettings: () => {} }, fetchImpl)}</SettingsProvider>);
    await flush();
    allBtn = page.container.querySelector<HTMLButtonElement>('[data-usage-action="refresh-all"]')!;
    expect(allBtn.getAttribute("aria-label")).toBe("Refresh all");
    expect(allBtn.getAttribute("title")).toBe("Refresh all");
    expect(allBtn.querySelector(".ch-usage-rf-word")?.textContent).toBe("all");
    expect(page.container.querySelector('[data-usage-action="refresh-pinned"]')?.getAttribute("aria-label")).toBe("Refresh these three");
    expect(page.container.querySelector('[data-usage-action="open-settings"]')?.getAttribute("aria-label")).toBe("Settings");
    await click(page.container.querySelector('[data-usage-pinned-row="auth:claude-old"]')!);
    const menuEn = page.container.querySelector('[role="dialog"][data-usage-menu]')!;
    expect(menuEn.getAttribute("aria-label")).toBe("Choose which entry to show");
    expect(menuEn.textContent).toContain("Auth accounts");
    expect(menuEn.textContent).toContain("Third-party API");
  });

  /* ---------------------------------------------- composer (unchanged) */

  test("ComposerUsage: shows actual session account 5h normally, full detail in title; enabled=false hides", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(<CodingHubComposerUsage paneId="t21" agent="claude" enabled={true} fetchImpl={fetchImpl} />);
    const chip = page.container.querySelector(".composer-usage")!;
    expect(chip.textContent).toContain("70%"); // claude-new 五小时剩余（left）
    expect(chip.textContent).not.toContain("60%"); // 平时不显示 7 天数字（60% 是其 7 天剩余）
    const title = chip.getAttribute("title") ?? "";
    expect(title).toContain("Claude New");
    expect(title).toContain("5 小时");
    expect(title).toContain("7 天");
    expect(title).toContain("60%");
    expect(title).toContain("2026-"); // 重置原始时间在悬停提示里

    // 回落到该 agent 最先生成账户
    await page.render(
      <SettingsProvider><CodingHubComposerUsage paneId="unknown-pane" agent="codex" enabled={true} fetchImpl={fetchImpl} /></SettingsProvider>,
    );
    await flush();
    const chip2 = page.container.querySelector(".composer-usage")!;
    expect(chip2.textContent).toContain("55%"); // codex-1 五小时剩余

    await page.render(
      <SettingsProvider><CodingHubComposerUsage paneId="t21" agent="claude" enabled={false} fetchImpl={fetchImpl} /></SettingsProvider>,
    );
    await flush();
    expect(page.container.querySelector(".composer-usage")).toBeNull();
  });

  test("ComposerUsage: clears expired usage across resetAt boundary while data stays unchanged (C570)", async () => {
    const soonResetAt = new Date(Date.now() + 80).toISOString();
    const profiles = [
      {
        id: "claude-reset-boundary",
        agent: "claude",
        name: "Claude Boundary",
        authKind: "oauth",
        createdAt: "2026-01-01T00:00:00.000Z",
        quota: {
          ...snap(18, 60),
          windows: [
            { label: "5h", remainingPercent: 18, resetAt: soonResetAt },
            { label: "7d", remainingPercent: 60, resetAt: soonResetAt },
          ],
        },
      },
    ];
    const instances = [{ name: "claude-b", address: "%55", paneId: "t55", agent: "claude", profileId: "claude-reset-boundary" }];
    const { fetchImpl } = makeFetch({ profiles, apiPool: [], instances });
    await page.render(
      <SettingsProvider>
        <CodingHubComposerUsage paneId="t55" agent="claude" enabled={true} fetchImpl={fetchImpl} />
      </SettingsProvider>,
    );
    await flush();
    const before = page.container.querySelector(".composer-usage")!;
    expect(before).not.toBeNull();
    expect(before.textContent).toContain("18%");

    // 同一份额度数据对象不变，等待真实时钟跨过 resetAt（80ms）后应自动清除旧数字并显示「已重置」
    await new Promise((resolve) => setTimeout(resolve, 140));
    await flush();
    const after = page.container.querySelector(".composer-usage")!;
    expect(after).not.toBeNull();
    expect(after.textContent).not.toContain("18%");
    expect(after.textContent).toContain("Reset");
    expect(after.getAttribute("data-usage-status")).toBe("reset");
  });

  test("ComposerUsage: does not re-render kept-alive sibling or re-format across keystrokes (C577)", async () => {
    const modelModule = await import("./model.ts");
    const { spyOn } = await import("bun:test");
    const formatSpy = spyOn(modelModule, "formatUsagePercent");
    const profiles = [
      { id: "claude-a", agent: "claude", name: "Claude A", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: snap(62, 80) },
      { id: "claude-b", agent: "claude", name: "Claude B", authKind: "oauth", createdAt: "2026-01-02T00:00:00.000Z", quota: snap(41, 70) },
    ];
    const instances = [
      { name: "pane-a", address: "%61", paneId: "t61", agent: "claude", profileId: "claude-a" },
      { name: "pane-b", address: "%62", paneId: "t62", agent: "claude", profileId: "claude-b" },
    ];
    const { fetchImpl } = makeFetch({ profiles, apiPool: [], instances });

    let rendersPaneA = 0;
    let rendersPaneB = 0;

    function PaneA() {
      const [draft, setDraft] = useState("");
      rendersPaneA += 1;
      return (
        <div>
          <input aria-label="pane-a-input" value={draft} onChange={(e) => setDraft(e.target.value)} />
          <CodingHubComposerUsage paneId="t61" agent="claude" enabled={true} fetchImpl={fetchImpl} />
        </div>
      );
    }

    function PaneB() {
      rendersPaneB += 1;
      return <CodingHubComposerUsage paneId="t62" agent="claude" enabled={true} fetchImpl={fetchImpl} />;
    }

    try {
      await page.render(
        <SettingsProvider>
          <Profiler id="pane-a" onRender={() => {}}>
            <PaneA />
          </Profiler>
          <Profiler id="pane-b" onRender={() => {}}>
            <PaneB />
          </Profiler>
        </SettingsProvider>,
      );
      await flush();

      const initialA = rendersPaneA;
      const initialB = rendersPaneB;
      const formatCallsAfterMount = formatSpy.mock.calls.length;
      expect(formatCallsAfterMount).toBeGreaterThan(0);

      const input = page.container.querySelector<HTMLInputElement>('input[aria-label="pane-a-input"]')!;
      for (const text of ["h", "he", "hel", "hello"]) {
        await page.type(input, text);
      }
      await flush();

      // PaneA 随按键重渲染；kept-alive 兄弟 PaneB 零重绘，且 memo 化后的 CodingHubComposerUsage 不再重复格式化
      expect(rendersPaneA).toBeGreaterThan(initialA);
      expect(rendersPaneB).toBe(initialB);
      expect(formatSpy.mock.calls.length).toBe(formatCallsAfterMount);
    } finally {
      formatSpy.mockRestore();
    }
  });

  test("classifyWindow recognizes standalone 7d / weekly labels without id (C583)", () => {
    const q1 = normalizeQuotaSnapshot({
      updatedAt: "2026-12-11T00:00:00Z",
      windows: [
        { label: "5h", remainingPercent: 72, resetAt: "2099-01-01T00:00:00Z" },
        { label: "7d", remainingPercent: 84, resetAt: "2099-01-07T00:00:00Z" },
      ],
    }, Date.parse("2026-12-11T00:00:00Z"));
    expect(q1.fiveHour?.remainingPercent).toBe(72);
    expect(q1.weekly?.remainingPercent).toBe(84);

    const q2 = normalizeQuotaSnapshot({
      updatedAt: "2026-12-11T00:00:00Z",
      windows: [
        { label: "weekly", remainingPercent: 61, resetAt: "2099-01-07T00:00:00Z" },
      ],
    }, Date.parse("2026-12-11T00:00:00Z"));
    expect(q2.weekly?.remainingPercent).toBe(61);
  });

  test("home bar wraps tools+rows in .ch-usage-home-main and splits countdown/bucket spans for container queries (C604)", async () => {
    const { fetchImpl } = makeFetch();
    await renderUsed(bar({}, fetchImpl));
    const main = page.container.querySelector(".ch-usage-home-main");
    expect(main).not.toBeNull();
    expect(main?.querySelector(".ch-usage-tools")).not.toBeNull();
    expect(main?.querySelector(".ch-usage-rows")).not.toBeNull();
    const firstWin = page.container.querySelector('.ch-usage-win[data-usage-window="5h"]');
    expect(firstWin).not.toBeNull();
    expect(firstWin?.querySelector(".ch-usage-win-cd")?.textContent).toMatch(/\/$/);
    expect(firstWin?.querySelector(".ch-usage-win-bucket")?.textContent).toBe("5h");
  });

  test("C615: replica created earlier than native still orders native first with no copy badge; replica gets badge 1", async () => {
    const rawProfiles = [
      { id: "copy-early", agent: "claude", name: "副本早", authKind: "oauth", createdAt: "2026-11-01T00:00:00.000Z", quota: snap(30, 40) },
      { id: "native-late", agent: "claude", name: "原生晚", authKind: "oauth", isHostDefault: true, createdAt: "2026-12-01T00:00:00.000Z", quota: snap(80, 90) },
    ];
    const normalized = rawProfiles.map((p) => normalizeProfile(p));
    const rows = buildUsageRows(normalized, []);
    expect(rows.map((r) => r.key)).toEqual(["auth:native-late", "auth:copy-early"]);

    const { fetchImpl } = makeFetch({ profiles: rawProfiles, apiPool: [], instances: [] });
    await renderUsed(bar({}, fetchImpl));
    expect(pinnedKeys()).toEqual(["auth:native-late", "auth:copy-early"]);
    const nativeRow = page.container.querySelector('[data-usage-pinned-row="auth:native-late"]')!;
    const copyRow = page.container.querySelector('[data-usage-pinned-row="auth:copy-early"]')!;
    expect(nativeRow.querySelector(".ch-usage-copy-badge")).toBeNull();
    expect(copyRow.querySelector(".ch-usage-copy-badge")?.textContent?.trim()).toBe("1");

    // ComposerUsage fallback (no session profileId) also prefers native over earlier replica
    const comp = resolveComposerUsage(
      { profiles: normalized, apiPool: [], instances: [] },
      { paneId: "unmatched", agent: "claude" },
    );
    expect(comp.sourceProfileId).toBe("native-late");
  });

  test("C615: multiple out-of-order replicas sort native first (no badge) and number replicas 1..N by createdAt", async () => {
    const rawProfiles = [
      { id: "copy-c", agent: "claude", name: "副本 C", authKind: "oauth", createdAt: "2026-11-15T00:00:00.000Z", quota: snap(40, 40) },
      { id: "native-late", agent: "claude", name: "原生", authKind: "oauth", isHostDefault: true, createdAt: "2026-12-01T00:00:00.000Z", quota: snap(90, 90) },
      { id: "copy-a", agent: "claude", name: "副本 A", authKind: "oauth", createdAt: "2026-11-01T00:00:00.000Z", quota: snap(50, 50) },
      { id: "copy-b", agent: "claude", name: "副本 B", authKind: "oauth", createdAt: "2026-11-10T00:00:00.000Z", quota: snap(60, 60) },
    ];
    const normalized = rawProfiles.map((p) => normalizeProfile(p));
    const rows = buildUsageRows(normalized, []);
    expect(rows.map((r) => r.key)).toEqual([
      "auth:native-late",
      "auth:copy-a",
      "auth:copy-b",
      "auth:copy-c",
    ]);

    const { fetchImpl } = makeFetch({ profiles: rawProfiles, apiPool: [], instances: [] });
    await renderUsed(bar({}, fetchImpl), { usagePinned: ["auth:copy-c", "auth:native-late", "auth:copy-b"] });
    expect(page.container.querySelector('[data-usage-pinned-row="auth:native-late"] .ch-usage-copy-badge')).toBeNull();
    expect(page.container.querySelector('[data-usage-pinned-row="auth:copy-b"] .ch-usage-copy-badge')?.textContent?.trim()).toBe("2");
    expect(page.container.querySelector('[data-usage-pinned-row="auth:copy-c"] .ch-usage-copy-badge')?.textContent?.trim()).toBe("3");
  });

  test("C615: legacy profile without isHostDefault marker is recognized by builtin-host- id prefix", async () => {
    const rawProfiles = [
      { id: "copy-early", agent: "codex", name: "旧副本", authKind: "oauth", createdAt: "2026-11-01T00:00:00.000Z", quota: snap(50, 50) },
      { id: "builtin-host-codex", agent: "codex", name: "旧原生", authKind: "oauth", createdAt: "2026-12-01T00:00:00.000Z", quota: snap(75, 75) },
    ];
    const normalized = rawProfiles.map((p) => normalizeProfile(p));
    const rows = buildUsageRows(normalized, []);
    expect(rows.map((r) => r.key)).toEqual(["auth:builtin-host-codex", "auth:copy-early"]);

    const { fetchImpl } = makeFetch({ profiles: rawProfiles, apiPool: [], instances: [] });
    await renderUsed(bar({}, fetchImpl));
    expect(page.container.querySelector('[data-usage-pinned-row="auth:builtin-host-codex"] .ch-usage-copy-badge')).toBeNull();
    expect(page.container.querySelector('[data-usage-pinned-row="auth:copy-early"] .ch-usage-copy-badge')?.textContent?.trim()).toBe("1");
  });

  test("C750: shows explicit load-error + Retry button instead of blank rows when initial fetch fails, and recovers on retry", async () => {
    let fail = true;
    const okProfiles = [
      { id: "claude-ok", agent: "claude", name: "Claude 恢复", authKind: "oauth", createdAt: "2026-12-01T00:00:00.000Z", quota: snap(88, 66) },
    ];
    const fetchImpl = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/usage/refresh")) {
        return new Response(JSON.stringify({ running: false, total: 0, done: 0 }), { status: 200, headers: { "Content-Type": "application/json" } });
      }
      if (url.includes("/vendor-presets")) {
        return new Response(JSON.stringify([]), { status: 200, headers: { "Content-Type": "application/json" } });
      }
      if (fail) {
        return new Response(JSON.stringify({ error: "panel socket unreachable" }), { status: 502, headers: { "Content-Type": "application/json" } });
      }
      if (url.includes("/profiles")) {
        return new Response(JSON.stringify(okProfiles), { status: 200, headers: { "Content-Type": "application/json" } });
      }
      return new Response(JSON.stringify([]), { status: 200, headers: { "Content-Type": "application/json" } });
    }) as unknown as typeof fetch;

    await renderUsed(bar({}, fetchImpl));
    const errEl = page.container.querySelector('[data-usage-load-error="1"]');
    expect(errEl).not.toBeNull();
    const retryBtn = page.container.querySelector<HTMLButtonElement>('[data-usage-action="retry-load"]');
    expect(retryBtn).not.toBeNull();

    fail = false;
    retryBtn!.click();
    await new Promise((r) => setTimeout(r, 80));
    expect(page.container.querySelector('[data-usage-load-error="1"]')).toBeNull();
    expect(page.container.querySelector('[data-usage-pinned-row="auth:claude-ok"]')).not.toBeNull();
  });

  test("I-499: autoTick polls getUsageRefreshStatus until !running before reloading list", async () => {
    const events: string[] = [];
    let statusIdx = 0;
    const statusSeq = [
      { running: true, total: 2, done: 1 },
      { running: false, total: 2, done: 2 },
    ];
    let profilesCalls = 0;
    const fetchImpl = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      const method = (init?.method ?? "GET").toUpperCase();
      if (url.includes("/usage/refresh") && method === "POST") {
        events.push("POST:/usage/refresh");
        return new Response(JSON.stringify({ running: true, total: 2, done: 0 }), {
          status: 202,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.includes("/usage/refresh") && method === "GET") {
        const st = statusSeq[Math.min(statusIdx, statusSeq.length - 1)]!;
        statusIdx += 1;
        events.push(`GET:/usage/refresh:${st.running ? "running" : "done"}`);
        return new Response(JSON.stringify(st), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.includes("/vendor-presets")) {
        return new Response(JSON.stringify([]), { status: 200, headers: { "Content-Type": "application/json" } });
      }
      if (url.includes("/profiles")) {
        profilesCalls += 1;
        events.push(`GET:/profiles:${profilesCalls}`);
        const pct = profilesCalls >= 2 ? 91 : 42;
        return new Response(
          JSON.stringify([
            { id: "agy-1", agent: "antigravity", name: "AGY 1", authKind: "oauth", createdAt: "2026-12-01T00:00:00.000Z", quota: snap(pct, pct) },
          ]),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      return new Response(JSON.stringify([]), { status: 200, headers: { "Content-Type": "application/json" } });
    }) as unknown as typeof fetch;

    function PollProbe() {
      const u = useCodingHubUsage({ fetchImpl, pollMs: 60_000, refreshStatusPollMs: 15 });
      return <div data-pct={u.profiles[0]?.quota?.fiveHour?.remainingPercent ?? ""} />;
    }
    await renderUsed(<PollProbe />);
    await new Promise((r) => setTimeout(r, 40));
    events.length = 0;

    // Trigger autoTick via visibilitychange.
    document.dispatchEvent(new Event("visibilitychange"));
    await new Promise((r) => setTimeout(r, 150));

    const postIdx = events.indexOf("POST:/usage/refresh");
    const doneIdx = events.indexOf("GET:/usage/refresh:done");
    const reloadIdx = events.findIndex((e) => e.startsWith("GET:/profiles:"));
    expect(postIdx).toBeGreaterThanOrEqual(0);
    expect(doneIdx).toBeGreaterThan(postIdx);
    expect(reloadIdx).toBeGreaterThan(doneIdx);
  });
});
