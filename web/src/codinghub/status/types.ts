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

export interface CodingHubStatusSnapshot {
  activeRotates: ActiveRotateEntry[];
  activePtyLocks: ActivePtyLockEntry[];
  activeMailState: Record<string, MailPaneState>;
  alerts: WatchdogAlertItem[];
  lockedTerms: Map<string, LockedTermInfo>;
}
