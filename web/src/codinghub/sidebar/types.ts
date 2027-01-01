import type { HerdrPane } from "../../../shared/protocol.ts";

export type WorkspaceKind = "chat" | "project";
export type VerifierMode = "standalone" | "leader" | "architect";

export interface SeatAccountInfo {
  accountHome?: string | null;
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
  runtime?: string | null;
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
  verifierMode?: VerifierMode;
  rosterHash?: string | null;
  members?: Array<{
    name?: string;
    role?: string;
    position?: string;
    engine?: string;
    hcTerm?: string;
    nativeId?: string;
    runtime?: string;
    status?: string;
  }>;
  subcliConfig?: SubcliConfig;
  subclis?: SubcliRow[];
  subcliClis?: string[];
  subcliCapabilities?: Record<string, unknown>;
  [key: string]: unknown;
}

export interface RotateCapabilityModel {
  id: string;
  label?: string;
  efforts?: string[];
  defaultEffort?: string | null;
}

export interface RotateCapabilityProfile {
  profileId: string;
  name?: string;
  kind?: string;
  authKind?: string;
  isHostDefault?: boolean;
  authed?: boolean;
  models: RotateCapabilityModel[];
  defaultModel?: string | null;
}

export interface RotateCapabilityAgent {
  engine: string;
  label?: string;
  models?: RotateCapabilityModel[];
  profiles?: RotateCapabilityProfile[];
  efforts?: string[];
  defaultModel?: string | null;
  defaultEffort?: string | null;
}

export interface PanelProfile {
  id: string;
  agent: string;
  name: string;
  authKind?: string;
  model?: string | null;
  isActiveDefault?: boolean;
  createdAt?: string | null;
  isHostDefault?: boolean;
  is_host_default?: boolean;
  isBuiltinHost?: boolean;
  is_builtin_host?: boolean;
  configDirMode?: string | null;
  config_dir_mode?: string | null;
  accountMode?: string | null;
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
  resumable?: boolean;
  unresumableReason?: string | null;
  resumeUsesNativeAccount?: boolean;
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

export interface SwitchOptionItem {
  profileId: string; // "builtin-host-<agent>" for native, or official profile.id
  name: string;
  isNative: boolean;
  isCurrent: boolean;
  selectable: boolean;
  deleted?: boolean;
  disabledReason?: string | null;
}

export interface SwitchOptionsResponse {
  agent: string;
  allowed: boolean;
  reason?: string | null;
  currentProfileId?: string | null;
  currentProfileName?: string | null;
  isApiSession?: boolean;
  lifecycle?: string | null;
  options: SwitchOptionItem[];
}

export interface SessionMenuState {
  canClose: boolean;
  closeDisabledReason: "seat_active" | null;
  showRotateActions: boolean;
  rotateActionsDisabled: boolean;
  showCancelRotate: boolean;
}

export interface TeamSeatDraft {
  name: string;
  position: "leader" | "architect" | "supervisor" | "verifier";
  hcTerm: string;
  runtime?: string;
  status?: string;
}

export type TeamSeatPosition = TeamSeatDraft["position"];

export interface TeamValidationResult {
  valid: boolean;
  error: "missing_leader" | "duplicate_session" | null;
  duplicateTerm?: string;
}

/** 外部席位插件（通用扩展口）字段定义。 */
export interface InitializerPluginField {
  key: string;
  label: string;
  type: string;
  placeholder?: string;
  default?: string | number | boolean;
  required?: boolean;
  options?: Array<string | { value: string; label?: string; title?: string; id?: string }>;
}

/** 外部席位插件动态席位表格列定义。 */
export interface InitializerPluginSeatColumn {
  key: string;
  title: string;
  type: string;
  enum?: string[];
  default?: string | number | boolean;
  required?: boolean;
  placeholder?: string;
  readOnly?: boolean;
  deprecated?: boolean;
  disabledWhen?: Record<string, string[]>;
}

/** 外部席位插件静态勾选席位项。 */
export interface InitializerPluginStaticSeat {
  id?: string;
  name?: string;
  key?: string;
  label?: string;
  title?: string;
  description?: string;
  position?: string;
  engine?: string;
  defaultEnabled?: boolean;
}

export interface InitializerPluginCopyBlock {
  id: string;
  group?: string;
  title: string;
  subtitle?: string;
  badge?: string;
  content: string;
}

export interface InitializerPluginPrerequisites {
  ready: boolean;
  missing: string[];
  guide?: string;
}

export interface InitializerPluginInitialState {
  enabled: boolean;
  config: Record<string, unknown>;
  seats: unknown[];
  copyBlocks?: InitializerPluginCopyBlock[];
  prerequisites?: InitializerPluginPrerequisites;
}

export interface InitializerPluginExtension {
  pluginName: string;
  title: string;
  description?: string;
  fields: InitializerPluginField[];
  seats: InitializerPluginStaticSeat[];
  seatColumns: InitializerPluginSeatColumn[];
  initialState?: InitializerPluginInitialState;
}

export interface ExternalPluginSubmission {
  pluginName: string;
  enabled: boolean;
  config: Record<string, unknown>;
  externalSeats: unknown[];
}

/** 通用外部对话流插件：席位能力声明。 */
export interface PluginChatSeatCapabilities {
  canSend: boolean;
  canLoadOlder: boolean;
}

/** 通用外部对话流插件：单个外置席位。 */
export interface PluginChatSeatLiveRoute {
  profileId: number;
  account: string | null;
}

export interface PluginChatSeatCopyAction {
  id: string;
  label: string;
  text: string;
  mode?: "copy" | "send";
}

/** 通用外部对话流插件：自动投递倒计时与输入锁状态。 */
export interface PluginChatDeliveryLock {
  phase: "delivering_countdown" | "delivering_locked";
  countdownSec: number;
  unlockAt?: string | null;
  reason?: string;
  queueLength?: number;
}

/** 通用外部对话流插件：实时模型列表与切换控制。 */
export interface PluginChatModelOption {
  id: string;
  label?: string;
  locked?: boolean;
}

export interface PluginChatModelControl {
  currentModel?: string | null;
  models?: PluginChatModelOption[];
  menuCapturedAt?: string | null;
  canSwitchModel?: boolean;
  canRefreshModels?: boolean;
}

/** 本地席位状态条目（/_portal/api/seat-states byTerminal 条目）中本栏读取的字段视图；其余字段经索引签名透传。 */
export interface CoreSeatState {
  state?: string;
  needsDecision?: boolean;
  decisionQuestion?: string | null;
  [key: string]: unknown;
}

export interface PluginChatSeat {
  id: string;
  label: string;
  position?: string;
  engine?: string;
  engineLabel?: string;
  iconSvg?: string;
  status: "online" | "running" | "idle" | "offline";
  capabilities: PluginChatSeatCapabilities;
  updatedAt?: string;
  messageCount?: number;
  needsAttention?: boolean;
  needsDecision?: boolean;
  decisionQuestion?: string | null;
  pendingActionsCount?: number;
  accountBound?: boolean;
  authWarning?: "login_required" | "account_mismatch" | null;
  profileId?: number | null;
  account?: string | null;
  tabOpen?: boolean;
  liveRoutes?: PluginChatSeatLiveRoute[];
  deliveryLock?: PluginChatDeliveryLock | null;
  copyActions?: PluginChatSeatCopyAction[];
  modelControl?: PluginChatModelControl;
}

/** 通用外部对话流插件状态描述。 */
export interface PluginChatFeedInfo {
  name: string;
  title: string;
  ready: boolean;
  connected: boolean;
  bridgeRunning?: boolean;
  extensionConnected?: boolean;
  hint: string;
  seats: PluginChatSeat[];
}

export type PluginChatFeedStatus = PluginChatFeedInfo;

/** 通用外部对话流消息内联图片条目。 */
export interface PluginChatMessageImage {
  src: string;
  alt?: string;
}

/** 通用外部对话流消息条目。 */
export interface PluginChatMessage {
  id: string;
  role: "user" | "assistant";
  ts: string | null;
  /** Optional turn end timestamp for finished messages. */
  end_ts?: string | null;
  ts_approx?: boolean;
  text: string;
  images?: PluginChatMessageImage[];
  /** 稳定逻辑序号（新插件返回；旧插件缺省时按全量兼容）。 */
  seq?: number;
}

/** 通用外部对话流：远端待确认卡片按钮。 */
export interface PluginChatPendingActionButton {
  id: string;
  label: string;
  variant?: "primary" | "danger" | "secondary";
}

/** 通用外部对话流：远端待确认操作卡片。 */
export interface PluginChatPendingAction {
  id: string;
  title: string;
  summary?: string;
  buttons: PluginChatPendingActionButton[];
}

/** 通用外部对话流：发送图片附件载荷。 */
export type PluginChatAttachmentMimeType =
  | "image/png"
  | "image/jpeg"
  | "image/webp"
  | "image/gif";

export interface PluginChatImageAttachment {
  name: string;
  mimeType: PluginChatAttachmentMimeType;
  dataBase64: string;
}

/** 通用外部对话流消息快照。 */
export interface PluginChatFeedSnapshot {
  seatId: string;
  connected: boolean;
  bridgeRunning?: boolean;
  extensionConnected?: boolean;
  hasMore: boolean;
  loadingOlder: boolean;
  updatedAt: string | null;
  messages: PluginChatMessage[];
  pendingActions?: PluginChatPendingAction[];
  /** 以下分页/增量字段均为可选，旧版插件不返回时按全量模式兼容。 */
  unchanged?: boolean;
  rev?: number;
  totalCount?: number;
  nextBefore?: number | string | null;
  deliveryLock?: PluginChatDeliveryLock | null;
  modelControl?: PluginChatModelControl;
}

/** 通用外部对话流操作类型。 */
export type PluginChatAction =
  | "start"
  | "stop"
  | "start_bridge"
  | "stop_bridge"
  | "refresh"
  | "load_older"
  | "send_message"
  | "trigger_action"
  | "wake_seat"
  | "reload_tab"
  | "reopen_tab"
  | "close_tab"
  | "switch_route"
  | "select_model"
  | "refresh_models";

/** 通用外部对话流操作返回体。 */
export interface PluginChatActionResult {
  ok: boolean;
  action: PluginChatAction;
  seatId?: string;
  sent?: boolean;
  triggered?: boolean;
  running?: boolean;
  connected?: boolean;
  bridgeRunning?: boolean;
  extensionConnected?: boolean;
  profileId?: number;
  loadedMore?: boolean;
  totalCount?: number;
  message?: string;
  code?: string;
  error?: string;
  feed?: PluginChatFeedSnapshot;
}

/** 通用外部对话流：本页只读资源预览返回体。 */
export type PluginChatResourceKind = "markdown" | "text" | "code" | "unsupported";

export interface PluginChatResourcePreview {
  supported: boolean;
  title: string;
  mimeType: string;
  kind: PluginChatResourceKind;
  content: string;
  truncated: boolean;
  url: string;
  reason?: string;
}

/** 主工作区当前选中的外置对话席位上下文。 */
export interface SelectedPluginSeat {
  pluginName: string;
  feedTitle: string;
  feedReady: boolean;
  feedConnected: boolean;
  bridgeRunning?: boolean;
  extensionConnected?: boolean;
  feedHint: string;
  seat: PluginChatSeat;
  dir?: string;
}

export interface InstalledPluginPrerequisites {
  ready: boolean;
  missing: string[];
  guide: string;
}

export interface InstalledPluginItem {
  name: string;
  displayName: string;
  description: string;
  switchKey: string;
  enabled: boolean;
  prerequisites: InstalledPluginPrerequisites;
}
