import type { HerdrPane } from "../../../shared/protocol.ts";

export type WorkspaceKind = "chat" | "project";

export interface SeatAccountInfo {
  profileName?: string | null;
  instanceDir?: string | null;
}

export interface WorkspaceMember {
  name: string;
  position: string;
  hcTerm: string;
  terminal: string | null;
  nativeId?: string | null;
  seatAccount?: SeatAccountInfo | null;
  paused?: boolean;
  engine?: string | null;
  status?: string | null;
}

export interface CodingHubWorkspace {
  id: string;
  dir: string;
  name: string;
  kind: WorkspaceKind;
  pinned: boolean;
  order: number;
  createdAt?: string | null;
  kindChangedAt?: string | null;
  baks?: string[];
  health?: "ok" | "missing";
  members?: WorkspaceMember[];
  rosterHash?: string | null;
}

export interface WorkspacesResponse {
  workspaces: CodingHubWorkspace[];
}

export interface WorkspacePreflightResponse {
  ok: boolean;
  normalizedDir: string;
  exists: boolean;
  empty: boolean;
  entries: string[];
  entryCount: number;
  registered: string | null;
  conflict: "self" | "parent" | "child" | null;
  hasProjectStructure: boolean;
  agentsMdSigned?: boolean;
  swapOnly?: boolean;
  error?: string;
}

export interface BrowseResponse {
  path: string;
  parent: string | null;
  dirs: string[];
  error?: string;
}

export interface SubcliRow {
  name: string;
  parentName: string;
  parentTerm?: string;
  cli: string;
  model?: string;
  effort?: string;
  status?: string;
  note?: string;
}

export interface SubcliConfig {
  maxRunning?: number;
  timeoutMinutes?: number;
  stallMinutes?: number;
  maxAttempts?: number;
  maxWrite?: number;
  gcDays?: number;
  worktreeSeed?: string;
  [key: string]: unknown;
}

export interface ProjectDetailResponse {
  initialized?: boolean;
  mode?: string;
  fullAccess?: boolean;
  rosterHash?: string | null;
  members?: Array<{
    name?: string;
    role?: string;
    position?: string;
    engine?: string;
    hcTerm?: string;
    nativeId?: string;
    status?: string;
  }>;
  subcliConfig?: SubcliConfig;
  subclis?: SubcliRow[];
  subcliClis?: string[];
  subcliCapabilities?: Record<string, unknown>;
  [key: string]: unknown;
}

export interface RotateCapabilityAgent {
  engine: string;
  label?: string;
  models?: string[];
  efforts?: string[];
}

export interface PanelProfile {
  id: string;
  agent: string;
  name: string;
  authKind?: string;
  model?: string | null;
  isActiveDefault?: boolean;
}

export interface PanelDiscoveredSession {
  agent: string;
  sessionId: string;
  title: string;
  cwd: string;
  updatedAt: string;
  stepCount?: number | null;
  runningInstanceName?: string | null;
  runningInstanceAddress?: string | null;
  projectActive?: boolean;
  lifecycle?: string | null;
  profileId?: string | null;
  profileName?: string | null;
  firstLine?: string | null;
  lastLine?: string | null;
}

export interface DeleteSessionTarget {
  agent: string;
  sessionId: string;
}

export interface TrashedSessionEntry {
  trashId: string;
  agent: string;
  sessionId: string;
  title: string;
  cwd: string;
  deletedAt: string;
  expiresAt: string;
  retentionTier?: string;
  livenessBasis?: string;
  status?: string;
  errorDetail?: string;
}

export type SessionGroupDotState = "attention" | "working" | "idle";

export type SpecialSeatState =
  | "none"
  | "rotating"
  | "rotating_blocked"
  | "reviving"
  | "revive_failed";

export interface WorkspacePaneEntry {
  pane: HerdrPane;
  workspace: CodingHubWorkspace;
  member: WorkspaceMember | null;
  specialState: SpecialSeatState;
}

export interface SessionMenuState {
  canClose: boolean;
  closeDisabledReason: "seat_active" | null;
  showRotateActions: boolean;
  rotateActionsDisabled: boolean;
  showCancelRotate: boolean;
  restartAccountMismatch: { current: string; seat: string } | null;
}

export interface TeamSeatDraft {
  name: string;
  position: "leader" | "supervisor" | "verifier";
  hcTerm: string;
  status?: string;
}

export interface TeamValidationResult {
  valid: boolean;
  error: "missing_leader" | "duplicate_session" | null;
  duplicateTerm?: string;
}
