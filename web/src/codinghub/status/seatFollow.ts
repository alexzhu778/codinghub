import { useEffect, useRef } from "react";
import { normalizeDirPath } from "../sidebar/logic.ts";
import type { ActiveRotateEntry } from "./types.ts";

export interface SeatFollowPaneLike {
  pane_id?: string;
  id?: string;
  terminal_id?: string;
  term?: string;
  hcTerm?: string;
  state?: string | null;
  status?: string | null;
  exited?: boolean;
  offline?: boolean;
  alive?: boolean;
  agent_status?: string | null;
}

export interface SeatFollowMachineLike {
  id?: string;
  snapshot?: { panes?: readonly SeatFollowPaneLike[] | null } | null;
  panes?: readonly SeatFollowPaneLike[];
}

export interface SeatMemory {
  projectDir: string;
  seatName: string;
  boundPaneId: string;
}

interface WorkspaceLike {
  dir?: string | null;
  members?: readonly { name?: string; hcTerm?: string | null; terminal?: string | null }[] | null;
}

export const SEAT_FOLLOW_POLL_MS = 1_500;
export const SEAT_FOLLOW_MAX_MS = 15_000;

const paneIdOf = (p: SeatFollowPaneLike) => p.pane_id || p.id || p.terminal_id || p.term || null;
const paneIds = (p: SeatFollowPaneLike) =>
  [p.pane_id, p.id, p.terminal_id, p.term, p.hcTerm].filter((v): v is string => Boolean(v));

function localPanesOf(machines?: readonly SeatFollowMachineLike[]): SeatFollowPaneLike[] {
  if (!machines?.length) return [];
  const local = machines.find((m) => m.id === "local");
  return (local ? [local] : machines).flatMap((m) => m.snapshot?.panes ?? m.panes ?? []);
}

function isPaneDead(p: SeatFollowPaneLike): boolean {
  if (p.exited === true || p.offline === true || p.alive === false) return true;
  const st = (p.state ?? p.status ?? p.agent_status ?? "").toLowerCase();
  return st === "exited" || st === "offline" || st === "closed" || st === "dead";
}

function findLivePaneId(panes: readonly SeatFollowPaneLike[], identifier: string): string | null {
  const hit = panes.find((pane) => paneIds(pane).includes(identifier) && !isPaneDead(pane));
  return hit ? paneIdOf(hit) : null;
}

export function matchSeatForPane(
  workspaces: readonly WorkspaceLike[],
  paneId: string,
  panes: readonly SeatFollowPaneLike[],
): SeatMemory | null {
  const pane = panes.find((p) => paneIds(p).includes(paneId));
  const candidates = new Set<string>([paneId, ...(pane ? paneIds(pane) : [])]);
  for (const ws of workspaces) {
    const projectDir = normalizeDirPath(ws.dir);
    if (!projectDir) continue;
    for (const member of ws.members ?? []) {
      const seatName = (member.name ?? "").trim();
      if (!seatName) continue;
      if ([member.hcTerm, member.terminal].some((r) => Boolean(r) && candidates.has(r!))) {
        return { projectDir, seatName, boundPaneId: paneId };
      }
    }
  }
  return null;
}

export function findFollowPaneId(
  workspaces: readonly WorkspaceLike[],
  memory: SeatMemory,
  panes: readonly SeatFollowPaneLike[],
): string | null {
  const targetDir = normalizeDirPath(memory.projectDir);
  if (!targetDir || !memory.seatName) return null;
  for (const ws of workspaces) {
    if (normalizeDirPath(ws.dir) !== targetDir) continue;
    for (const member of ws.members ?? []) {
      if ((member.name ?? "").trim() !== memory.seatName) continue;
      for (const ref of [member.hcTerm, member.terminal]) {
        const candidate = ref ? findLivePaneId(panes, ref) : null;
        if (candidate && candidate !== memory.boundPaneId) return candidate;
      }
    }
  }
  return null;
}

async function fetchWorkspaces(): Promise<WorkspaceLike[] | null> {
  try {
    const res = await fetch("/_portal/api/workspaces");
    if (!res.ok) return null;
    const data = (await res.json()) as { workspaces?: WorkspaceLike[] } | WorkspaceLike[];
    return Array.isArray(data) ? data : Array.isArray(data?.workspaces) ? data.workspaces : null;
  } catch {
    return null;
  }
}

function rotateKeyFor(activeRotates: readonly ActiveRotateEntry[], mem: SeatMemory | null): string {
  if (!mem) return "";
  return activeRotates
    .filter((r) => normalizeDirPath(r.dir) === mem.projectDir && (r.role ?? "").trim() === mem.seatName)
    .map((r) => `${r.address ?? ""}|${r.hcTerm ?? ""}|${r.lifecycle ?? ""}|${r.phase ?? ""}`)
    .join(";");
}

export interface UseSeatAutoFollowArgs {
  machines?: readonly SeatFollowMachineLike[];
  activeRotates: readonly ActiveRotateEntry[];
  selectedMachineId?: string;
  selectedPaneId?: string | null;
  autoSelected?: boolean;
  onFocusRotateTarget?: (paneId: string) => void;
}

export function useSeatAutoFollow(args: UseSeatAutoFollowArgs): void {
  const { machines, activeRotates, selectedMachineId, selectedPaneId, autoSelected, onFocusRotateTarget } = args;
  const memoryRef = useRef<SeatMemory | null>(null);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const machinesRef = useRef(machines);
  const onFocusRef = useRef(onFocusRotateTarget);
  const prevRotateKeyRef = useRef("");
  const lastManualPaneRef = useRef<string | null>(null);
  const rotateTimedOutRef = useRef(false);
  machinesRef.current = machines;
  onFocusRef.current = onFocusRotateTarget;

  const stopTimer = () => {
    if (timerRef.current !== null) {
      clearTimeout(timerRef.current);
      timerRef.current = null;
    }
  };

  useEffect(() => () => stopTimer(), []);

  useEffect(() => {
    if (selectedMachineId !== "local" || !selectedPaneId || autoSelected) return;
    if (lastManualPaneRef.current === selectedPaneId) return;
    lastManualPaneRef.current = selectedPaneId;
    if (memoryRef.current && memoryRef.current.boundPaneId !== selectedPaneId) {
      stopTimer();
      memoryRef.current = null;
      rotateTimedOutRef.current = false;
    }
    let cancelled = false;
    void fetchWorkspaces().then((ws) => {
      if (cancelled || !ws || lastManualPaneRef.current !== selectedPaneId) return;
      memoryRef.current = matchSeatForPane(ws, selectedPaneId, localPanesOf(machinesRef.current));
      rotateTimedOutRef.current = false;
      prevRotateKeyRef.current = rotateKeyFor(activeRotates, memoryRef.current);
    });
    return () => { cancelled = true; };
  }, [selectedMachineId, selectedPaneId, autoSelected]);

  useEffect(() => {
    const mem = memoryRef.current;
    if (!mem || !onFocusRef.current) return;
    const boundPane = localPanesOf(machines).find((p) => paneIds(p).includes(mem.boundPaneId));
    const boundMissingOrDead = !boundPane || isPaneDead(boundPane);
    const rotKey = rotateKeyFor(activeRotates, mem);
    const rotateChanged = rotKey !== prevRotateKeyRef.current;
    prevRotateKeyRef.current = rotKey;
    const canStartRotate = rotateChanged && !rotateTimedOutRef.current;
    if ((!boundMissingOrDead && !canStartRotate) || timerRef.current !== null) return;

    const triggerReason: "missing" | "rotate" = boundMissingOrDead ? "missing" : "rotate";
    const startedAt = Date.now();
    const captured = { ...mem };
    const tick = async () => {
      timerRef.current = null;
      const cur = memoryRef.current;
      if (!cur || cur.boundPaneId !== captured.boundPaneId || cur.projectDir !== captured.projectDir || cur.seatName !== captured.seatName) return;
      const ws = await fetchWorkspaces();
      const latest = memoryRef.current;
      if (!latest || latest.boundPaneId !== captured.boundPaneId) return;
      if (ws) {
        const nextPaneId = findFollowPaneId(ws, latest, localPanesOf(machinesRef.current));
        if (nextPaneId && onFocusRef.current) {
          memoryRef.current = { ...latest, boundPaneId: nextPaneId };
          lastManualPaneRef.current = nextPaneId;
          rotateTimedOutRef.current = false;
          onFocusRef.current(nextPaneId);
          return;
        }
      }
      if (Date.now() - startedAt + SEAT_FOLLOW_POLL_MS <= SEAT_FOLLOW_MAX_MS) {
        timerRef.current = setTimeout(() => void tick(), SEAT_FOLLOW_POLL_MS);
      } else if (triggerReason === "missing") {
        memoryRef.current = null;
      } else {
        rotateTimedOutRef.current = true;
      }
    };
    timerRef.current = setTimeout(() => void tick(), SEAT_FOLLOW_POLL_MS);
  }, [machines, activeRotates, selectedMachineId, selectedPaneId, autoSelected]);
}
