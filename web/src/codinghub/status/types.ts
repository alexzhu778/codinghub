export interface ActiveRotateEntry {
  hcTerm?: string;
  address?: string;
  lifecycle?: string;
  project?: string;
  dir?: string;
  role?: string;
  engine?: string;
  phase?: string;
}

export interface ActivePtyLockEntry {
  hcTerm?: string;
  address?: string;
  reason?: string;
  message?: string;
}

export interface MailCopyCard {
  stashId: string;
  text: string;
}

export interface MailStuckCard {
  id: string;
  reason?: string;
}

export interface MailPaneState {
  phase?: string;
  until?: number;
  manualClear?: boolean;
  manualClearStashIds?: string[];
  cards?: MailCopyCard[];
  stuckCards?: MailStuckCard[];
}

export interface WatchdogAlertItem {
  project?: string;
  dir?: string;
  role?: string;
  event?: string;
  detail?: string;
  time?: string;
  message?: string;
  severity?: string;
}

export interface LockedTermInfo {
  reason: string;
  message: string;
  project: string;
  role: string;
  engine: string;
  phase: string;
}

export interface OverThresholdEntry {
  scope?: "project" | "standalone";
  hcTerm?: string;
  address?: string | null;
  project?: string | null;
  dir?: string | null;
  role?: string | null;
  engine?: string | null;
  ratio?: number | null;
  sinceMs?: number | null;
}

export interface CoreSeatStateEntry {
  state?: string;
  unknownReason?: string | null;
  errorDetail?: string | null;
  /** D-133 黄标：与 codinghub-core SeatStateRecord 扁平字段对齐（needsDecision/decisionQuestion）。 */
  needsDecision?: boolean;
  decisionQuestion?: string | null;
  [key: string]: unknown;
}

export interface CoreSeatStatesSnapshot {
  ok: boolean;
  baselineReady: boolean;
  seq: number;
  byTerminal: Record<string, CoreSeatStateEntry>;
}

export interface CodingHubStatusSnapshot {
  activeRotates: ActiveRotateEntry[];
  activePtyLocks: ActivePtyLockEntry[];
  overThresholds: OverThresholdEntry[];
  activeMailState: Record<string, MailPaneState>;
  alerts: WatchdogAlertItem[];
  lockedTerms: Map<string, LockedTermInfo>;
  coreSeatStates: CoreSeatStatesSnapshot | null;
}
