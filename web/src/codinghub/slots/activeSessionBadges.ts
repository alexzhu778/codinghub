import { createElement, useEffect, useSyncExternalStore } from "react";
import { fetchPluginChatFeeds, fetchWorkspaces } from "../sidebar/api.ts";
import { formatDecisionBadgeLabel } from "../sidebar/logic.ts";
import { makeDecisionBadge, makeOverThresholdBadge, makePermissionBadge, type SeatBadgeDescriptor } from "../sidebar/SeatBadgeGroup.tsx";
import type { CodingHubWorkspace, PluginChatFeedInfo, SpecialSeatState } from "../sidebar/types.ts";

export const SHARED_POLL_MS = 10_000;
const notify = (set: Set<() => void>) => { for (const fn of set) fn(); };
const dismissedBySeat = new Map<string, string>();
const listeners = new Set<() => void>();
const subscribe = (fn: () => void) => { listeners.add(fn); return () => { listeners.delete(fn); }; };
export const makeSeatDismissKey = (kind: "local" | "plugin", projectRoot: string | null | undefined, seatId: string | null | undefined): string => `${kind}:${(projectRoot ?? "").trim()}:${(seatId ?? "").trim()}`;
export function setDismissedDecision(seatKey: string, decisionKey: string | null): void {
  if (!seatKey || (dismissedBySeat.get(seatKey) ?? null) === decisionKey) return;
  if (decisionKey === null) dismissedBySeat.delete(seatKey); else dismissedBySeat.set(seatKey, decisionKey);
  notify(listeners);
}
export const useDismissedDecision = (seatKey: string): string | null => useSyncExternalStore(subscribe, () => dismissedBySeat.get(seatKey) ?? null, () => null);
export const useSyncDecisionClear = (seatKey: string, rawNeedsDecision: boolean): void => { useEffect(() => { if (!rawNeedsDecision) setDismissedDecision(seatKey, null); }, [seatKey, rawNeedsDecision]); };
export async function postDismissDecision(opts: { seatKey: string; decisionKey: string; projectRoot: string; seat: string }): Promise<void> {
  setDismissedDecision(opts.seatKey, opts.decisionKey);
  await fetch("/_portal/api/decision/dismiss", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ projectRoot: opts.projectRoot, seat: opts.seat }) }).catch(() => {});
}
export function buildSeatDecisionState(opts: { rawNeedsDecision: boolean; decisionCount: unknown; decisionQuestion?: string | null; dismissedKey: string | null }) {
  const decisionCount = typeof opts.decisionCount === "number" && Number.isFinite(opts.decisionCount) && opts.decisionCount > 0 ? Math.floor(opts.decisionCount) : 1;
  const q = typeof opts.decisionQuestion === "string" && opts.decisionQuestion.trim() !== "" ? opts.decisionQuestion : null;
  const currentDecisionKey = opts.rawNeedsDecision ? `${decisionCount}:${opts.decisionQuestion ?? ""}` : null;
  const needsDecision = opts.rawNeedsDecision && currentDecisionKey !== opts.dismissedKey;
  return { decisionCount, currentDecisionKey, needsDecision, decisionQuestion: needsDecision ? q : null };
}
export function buildSharedSeatBadges(opts: {
  t: (k: string, p?: Record<string, string | number>) => string; specialState?: SpecialSeatState; needsPermission: boolean; needsDecision: boolean;
  decisionCount: number; decisionQuestion: string | null; dismissDisabled: boolean; onDismissDecision: () => void; overThresholdTitle?: string | null;
}): SeatBadgeDescriptor[] {
  const { t, specialState = "none" } = opts, items: SeatBadgeDescriptor[] = [];
  if (specialState === "revive_failed" || specialState === "rotating_blocked") {
    const label = t(specialState === "revive_failed" ? "session.state.reviveFailed" : "session.state.rotatingBlocked");
    items.push({ key: `special:${specialState}`, tone: "red", tooltipText: label, render: () => createElement("span", { className: "ch-sb-badge is-err", ...(specialState === "rotating_blocked" ? { "data-rotate-icon": "rotating_blocked", title: label } : {}) }, label), renderMeasure: () => createElement("div", { className: "ch-sb-measure-pill" }, label) });
  } else if (specialState === "reviving") {
    const label = t("session.state.reviving");
    items.push({ key: "special:reviving", tone: "yellow", tooltipText: label, render: () => createElement("span", { className: "ch-sb-badge is-warn" }, label), renderMeasure: () => createElement("div", { className: "ch-sb-measure-pill" }, label) });
  } else if (specialState === "rotating") {
    const label = t("session.state.rotating");
    items.push({ key: "special:rotating", tooltipText: label, render: () => createElement("span", { className: "ch-sb-badge is-project", "data-rotate-icon": "rotating", title: label }, "⟳"), renderMeasure: () => createElement("div", { className: "ch-sb-measure-pill" }, "⟳") });
  }
  if (opts.needsPermission) items.push(makePermissionBadge(t("sidebar.badge.permission"), t("sidebar.needsPermission")));
  if (opts.needsDecision) {
    const base = opts.decisionQuestion ?? t("sidebar.needsDecision");
    items.push(makeDecisionBadge({ label: formatDecisionBadgeLabel(t("sidebar.badge.decision"), opts.decisionCount), title: opts.decisionCount > 1 ? `${base} (${opts.decisionCount})` : base, dismissTitle: t("sidebar.needsDecision"), disabled: opts.dismissDisabled, onDismiss: opts.onDismissDecision }));
  }
  if (opts.overThresholdTitle && specialState !== "rotating" && specialState !== "rotating_blocked") items.push(makeOverThresholdBadge(opts.overThresholdTitle));
  return items;
}
type WsSnap = { workspaces: CodingHubWorkspace[]; loading: boolean };
let wsSnap: WsSnap = { workspaces: [], loading: true }, wsTimer: ReturnType<typeof setInterval> | null = null, wsInFlight = false;
let feedsByDir: Record<string, PluginChatFeedInfo[]> = {}, feedTimer: ReturnType<typeof setInterval> | null = null;
const wsListeners = new Set<() => void>(), feedListeners = new Set<() => void>();
const feedWatches = new Map<symbol, string[]>(), feedLast = new Map<string, number>(), feedSeq = new Map<string, number>();
export async function refreshSharedWorkspaces(): Promise<void> {
  if (wsInFlight) return;
  wsInFlight = true;
  try { const r = await fetchWorkspaces(); wsSnap = r.ok && Array.isArray(r.data?.workspaces) ? { workspaces: r.data.workspaces, loading: false } : { ...wsSnap, loading: false }; notify(wsListeners); }
  catch { wsSnap = { ...wsSnap, loading: false }; notify(wsListeners); } finally { wsInFlight = false; }
}
const subWs = (fn: () => void) => {
  wsListeners.add(fn);
  if (wsListeners.size === 1) { wsSnap = { workspaces: [], loading: true }; void refreshSharedWorkspaces(); wsTimer = setInterval(() => void refreshSharedWorkspaces(), SHARED_POLL_MS); }
  return () => { wsListeners.delete(fn); if (wsListeners.size === 0 && wsTimer) { clearInterval(wsTimer); wsTimer = null; } };
};
export const useSharedWorkspaces = (): WsSnap => useSyncExternalStore(subWs, () => wsSnap, () => wsSnap);
export async function refreshSharedPluginFeeds(force = true): Promise<void> {
  const now = Date.now(), dirs = new Set<string>();
  for (const list of feedWatches.values()) for (const d of list) if (d.trim()) dirs.add(d);
  await Promise.all([...dirs].map(async (dir) => {
    if (!force && now - (feedLast.get(dir) ?? 0) < SHARED_POLL_MS - 500) return;
    feedLast.set(dir, now); const seq = (feedSeq.get(dir) ?? 0) + 1; feedSeq.set(dir, seq);
    const list = await fetchPluginChatFeeds(dir); if (feedSeq.get(dir) !== seq) return;
    feedsByDir = { ...feedsByDir, [dir]: list }; notify(feedListeners);
  }));
}
const subFeeds = (fn: () => void) => {
  feedListeners.add(fn);
  if (feedListeners.size === 1) { feedsByDir = {}; feedLast.clear(); feedSeq.clear(); feedTimer = setInterval(() => void refreshSharedPluginFeeds(false), SHARED_POLL_MS); }
  return () => { feedListeners.delete(fn); if (feedListeners.size === 0) { if (feedTimer) { clearInterval(feedTimer); feedTimer = null; } feedsByDir = {}; feedLast.clear(); feedSeq.clear(); } };
};
export function useLivePluginFeeds(dirs: readonly string[]): Record<string, PluginChatFeedInfo[]> {
  const key = dirs.filter((d) => d.trim()).join("\0");
  useEffect(() => { const id = Symbol(), list = key ? key.split("\0") : []; feedWatches.set(id, list); if (list.length > 0) void refreshSharedPluginFeeds(false); return () => { feedWatches.delete(id); }; }, [key]);
  return useSyncExternalStore(subFeeds, () => feedsByDir, () => feedsByDir);
}
export function resetSharedStoresForTest(): void {
  wsSnap = { workspaces: [], loading: true }; feedsByDir = {}; feedLast.clear(); feedSeq.clear(); feedWatches.clear();
  if (wsTimer) { clearInterval(wsTimer); wsTimer = null; } if (feedTimer) { clearInterval(feedTimer); feedTimer = null; }
}
