import "../../components/ChatView.css";

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ChangeEvent as ReactChangeEvent,
  type ClipboardEvent as ReactClipboardEvent,
  type KeyboardEvent as ReactKeyboardEvent,
  type MouseEvent as ReactMouseEvent,
} from "react";
import { Cpu, ImagePlus, Lock, RefreshCw, Send } from "lucide-react";

import type { ConversationTurn } from "../../../shared/protocol.ts";
import { Turn } from "../../components/ChatTurn.tsx";
import { useT } from "../../lib/i18n.ts";
import {
  fetchPluginChatFeeds,
  fetchPluginChatMessages,
  isSeatNotConnectedSignal,
  pluginChatActionErrorDetail,
  triggerPluginChatAction,
} from "./api.ts";
import { PluginResourceModal } from "./PluginResourceModal.tsx";
import { isSafeInlineSvg } from "./svgGuard.ts";
import type {
  PluginChatAttachmentMimeType,
  PluginChatFeedSnapshot,
  PluginChatMessage,
  PluginChatMessageImage,
  PluginChatModelControl,
  PluginChatModelOption,
  PluginChatPendingAction,
  SelectedPluginSeat,
} from "./types.ts";

export interface PluginChatSelectionContextValue {
  selectedSeat: SelectedPluginSeat | null;
  selectSeat: (next: SelectedPluginSeat | null) => void;
}

export const PluginChatSelectionContext = createContext<PluginChatSelectionContextValue>({
  selectedSeat: null,
  selectSeat: () => {},
});

export function usePluginChatSelection(): PluginChatSelectionContextValue {
  return useContext(PluginChatSelectionContext);
}

/**
 * 给内联 SVG 中的 id / url(#id) / href="#id" / xlink:href="#id" 统一加上实例唯一前缀，
 * 避免多个外置席位行同时渲染时梯度、遮罩等 id 碰撞。
 */
export function prefixSvgIds(svg: string, prefix: string): string {
  if (!prefix) return svg;
  return svg.replace(
    /(\bid\s*=\s*["']|url\(\s*["']?#|(?:xlink:)?href\s*=\s*["']#)([\w-]+)/g,
    (_match, head: string, id: string) => `${head}${prefix}-${id}`,
  );
}

export function toConversationTurn(msg: PluginChatMessage): ConversationTurn {
  const turn: ConversationTurn = {
    role: msg.role,
    ts: msg.ts,
    parts: [{ kind: "text", text: msg.text }],
  };
  if (typeof msg.end_ts === "string" && msg.end_ts.trim().length > 0) turn.end_ts = msg.end_ts.trim();
  if (msg.ts_approx === true) turn.ts_approx = true;
  return turn;
}

export interface PluginChatViewProps {
  selection: SelectedPluginSeat;
  onSelectionChange?: (next: SelectedPluginSeat) => void;
  watching?: boolean;
  fetchImpl?: typeof fetch;
  pollMs?: number;
}

interface ComposerImageAttachment {
  id: string;
  name: string;
  mimeType: PluginChatAttachmentMimeType;
  dataBase64: string;
  sizeBytes: number;
  objectUrl: string;
}

interface SeatDraftState {
  text: string;
  attachments: ComposerImageAttachment[];
}

interface OptimisticMessage {
  clientId: string;
  text: string;
  attachmentCount: number;
  sentAt: number;
  baselineCount: number;
  status: "sending" | "sent";
}

const DEFAULT_POLL_MS = 800;
const HIDDEN_POLL_MS = 3_000;
const LOAD_OLDER_COOLDOWN_MS = 1_500;
const INITIAL_PAGE_LIMIT = 50;
const OLDER_PAGE_LIMIT = 50;
const STICK_BOTTOM_THRESHOLD_PX = 80;
const OPTIMISTIC_TTL_MS = 15_000;
const MAX_IMAGE_ATTACHMENTS = 4;
const MAX_SINGLE_IMAGE_BYTES = 5 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES = 10 * 1024 * 1024;
const ALLOWED_IMAGE_MIME_TYPES = new Set<PluginChatAttachmentMimeType>([
  "image/png",
  "image/jpeg",
  "image/webp",
  "image/gif",
]);
const DRAFT_STORAGE_PREFIX = "ch:pchat:draft:";

const seatDraftStore = new Map<string, SeatDraftState>();
let localIdCounter = 0;

function nextLocalId(prefix: string): string {
  localIdCounter += 1;
  return `${prefix}-${Date.now()}-${localIdCounter}`;
}

function hasStableMessageSeq(msg: PluginChatMessage): boolean {
  return typeof msg.seq === "number" && Number.isSafeInteger(msg.seq) && msg.seq >= 0;
}

function mergePolledSnapshotPreservingHistory(
  current: PluginChatFeedSnapshot,
  next: PluginChatFeedSnapshot,
): PluginChatFeedSnapshot {
  if (current.messages.length === 0 || next.messages.length === 0) return next;
  if (!current.messages.every(hasStableMessageSeq) || !next.messages.every(hasStableMessageSeq)) return next;
  const minNextSeq = Math.min(...next.messages.map((msg) => msg.seq as number));
  const retained = current.messages.filter((msg) => (msg.seq as number) < minNextSeq);
  if (retained.length === 0) return next;
  return {
    ...current,
    ...next,
    messages: [...retained, ...next.messages],
    hasMore: current.hasMore,
    nextBefore: current.nextBefore,
    unchanged: false,
  };
}

export function resetPluginChatDraftStoreForTests(): void {
  for (const state of seatDraftStore.values()) {
    for (const att of state.attachments) {
      revokeAttachmentUrl(att.objectUrl);
    }
  }
  seatDraftStore.clear();
}

function revokeAttachmentUrl(url: string): void {
  if (!url || !url.startsWith("blob:")) return;
  try {
    if (typeof URL !== "undefined" && typeof URL.revokeObjectURL === "function") {
      URL.revokeObjectURL(url);
    }
  } catch {
    // ignore
  }
}

function readDraftTextFromSessionStorage(seatKey: string): string {
  try {
    if (typeof sessionStorage === "undefined") return "";
    return sessionStorage.getItem(`${DRAFT_STORAGE_PREFIX}${seatKey}`) ?? "";
  } catch {
    return "";
  }
}

function writeDraftTextToSessionStorage(seatKey: string, text: string): void {
  try {
    if (typeof sessionStorage === "undefined") return;
    const key = `${DRAFT_STORAGE_PREFIX}${seatKey}`;
    if (text === "") {
      sessionStorage.removeItem(key);
    } else {
      sessionStorage.setItem(key, text);
    }
  } catch {
    // ignore storage quota / privacy mode errors
  }
}

function loadSeatDraft(seatKey: string): SeatDraftState {
  const existing = seatDraftStore.get(seatKey);
  if (existing) {
    return {
      text: existing.text,
      attachments: existing.attachments.slice(),
    };
  }
  const persistedText = readDraftTextFromSessionStorage(seatKey);
  const loaded: SeatDraftState = { text: persistedText, attachments: [] };
  if (persistedText !== "") {
    seatDraftStore.set(seatKey, loaded);
  }
  return loaded;
}

function saveSeatDraft(seatKey: string, next: SeatDraftState): void {
  if (next.text === "" && next.attachments.length === 0) {
    seatDraftStore.delete(seatKey);
  } else {
    seatDraftStore.set(seatKey, {
      text: next.text,
      attachments: next.attachments.slice(),
    });
  }
  writeDraftTextToSessionStorage(seatKey, next.text);
}

function normalizeMatchText(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

function reconcileOptimisticList(
  list: OptimisticMessage[],
  snap: PluginChatFeedSnapshot,
  now: number,
): OptimisticMessage[] {
  if (list.length === 0) return list;
  const messages = snap.messages;
  return list.filter((item) => {
    if (now - item.sentAt >= OPTIMISTIC_TTL_MS) return false;
    const tail = messages.slice(Math.max(0, item.baselineCount));
    const recentTail = messages.slice(-Math.max(4, tail.length));
    const normalizedItem = normalizeMatchText(item.text);
    if (normalizedItem !== "") {
      const matched = recentTail.some(
        (msg) => msg.role === "user" && normalizeMatchText(msg.text) === normalizedItem,
      );
      if (matched) return false;
    } else if (item.attachmentCount > 0) {
      if (messages.length > item.baselineCount && tail.some((msg) => msg.role === "user")) {
        return false;
      }
    }
    return true;
  });
}

function bytesToBase64(bytes: Uint8Array): string {
  let binary = "";
  const chunkSize = 0x8000;
  for (let i = 0; i < bytes.length; i += chunkSize) {
    const slice = bytes.subarray(i, i + chunkSize);
    binary += String.fromCharCode(...slice);
  }
  return btoa(binary);
}

async function fileToBase64(file: File): Promise<string> {
  if (typeof file.arrayBuffer === "function") {
    const buf = await file.arrayBuffer();
    return bytesToBase64(new Uint8Array(buf));
  }
  return await new Promise<string>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const raw = typeof reader.result === "string" ? reader.result : "";
      const commaIdx = raw.indexOf(",");
      resolve(commaIdx >= 0 ? raw.slice(commaIdx + 1) : raw);
    };
    reader.onerror = () => reject(reader.error ?? new Error("File read failed"));
    reader.readAsDataURL(file);
  });
}

const SAFE_RENDER_IMAGE_DATA_RE = /^data:image\/(?:png|jpeg|jpg|webp|gif);base64,[A-Za-z0-9+/=\s]+$/i;

function isSafeRenderImageSrc(src: string): boolean {
  const s = String(src || "").trim();
  if (!s) return false;
  if (SAFE_RENDER_IMAGE_DATA_RE.test(s)) return true;
  if (/^https:\/\//i.test(s)) {
    try {
      return new URL(s).protocol === "https:";
    } catch {
      return false;
    }
  }
  return false;
}

function extractSafeImagesFromRaw(rawImages: unknown): PluginChatMessageImage[] {
  if (!Array.isArray(rawImages)) return [];
  const out: PluginChatMessageImage[] = [];
  for (const item of rawImages) {
    if (out.length >= 8) break;
    if (!item || typeof item !== "object") continue;
    const rec = item as Record<string, unknown>;
    if (typeof rec.src !== "string") continue;
    const src = rec.src.trim();
    if (!isSafeRenderImageSrc(src)) continue;
    const alt = typeof rec.alt === "string" && rec.alt.trim() ? rec.alt.trim().slice(0, 200) : undefined;
    out.push(alt ? { src, alt } : { src });
  }
  return out;
}

export function normalizeModelControl(raw: unknown): PluginChatModelControl | undefined {
  if (!raw || typeof raw !== "object") return undefined;
  const rec = raw as Record<string, unknown>;
  const out: PluginChatModelControl = {};
  if (typeof rec.currentModel === "string") {
    const trimmed = rec.currentModel.trim();
    out.currentModel = trimmed || null;
  } else if (rec.currentModel === null) {
    out.currentModel = null;
  }
  if (Array.isArray(rec.models)) {
    const models: PluginChatModelOption[] = [];
    for (const item of rec.models) {
      if (!item || typeof item !== "object") continue;
      const mRec = item as Record<string, unknown>;
      const id = typeof mRec.id === "string" ? mRec.id.trim() : "";
      if (!id) continue;
      const opt: PluginChatModelOption = { id };
      if (typeof mRec.label === "string" && mRec.label.trim()) opt.label = mRec.label.trim();
      if (typeof mRec.locked === "boolean") opt.locked = mRec.locked;
      models.push(opt);
    }
    out.models = models;
  }
  if (typeof rec.menuCapturedAt === "string" && rec.menuCapturedAt.trim()) {
    out.menuCapturedAt = rec.menuCapturedAt.trim();
  } else if (rec.menuCapturedAt === null) {
    out.menuCapturedAt = null;
  }
  if (typeof rec.canSwitchModel === "boolean") out.canSwitchModel = rec.canSwitchModel;
  if (typeof rec.canRefreshModels === "boolean") out.canRefreshModels = rec.canRefreshModels;
  return out;
}

function attachCapturedImagesToSnapshot(
  snapshot: PluginChatFeedSnapshot,
  capturedById: Map<string, PluginChatMessageImage[]>,
  capturedByIndex: Map<number, PluginChatMessageImage[]>,
  capturedModelControl?: PluginChatModelControl,
): PluginChatFeedSnapshot {
  const withImages = (capturedById.size === 0 && capturedByIndex.size === 0)
    ? snapshot
    : {
        ...snapshot,
        messages: snapshot.messages.map((msg, idx) => {
          if (msg.images && msg.images.length > 0) return msg;
          const imgs = capturedById.get(msg.id) ?? capturedByIndex.get(idx);
          return imgs && imgs.length > 0 ? { ...msg, images: imgs } : msg;
        }),
      };
  if (capturedModelControl !== undefined) {
    return { ...withImages, modelControl: capturedModelControl };
  }
  return withImages;
}

function createImageCapturingFetch(baseFetch: typeof fetch): {
  fetchImpl: typeof fetch;
  applyTo: (snapshot: PluginChatFeedSnapshot) => PluginChatFeedSnapshot;
} {
  const byId = new Map<string, PluginChatMessageImage[]>();
  const byIndex = new Map<number, PluginChatMessageImage[]>();
  let capturedModelControl: PluginChatModelControl | undefined;
  const wrapped = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const res = await baseFetch(input, init);
    if (!res || !res.ok || typeof res.json !== "function") return res;
    let body: unknown;
    try {
      body = await res.json();
    } catch {
      return res;
    }
    const rec = body && typeof body === "object" ? (body as Record<string, unknown>) : null;
    const rawFeed = rec && rec.feed && typeof rec.feed === "object"
      ? (rec.feed as Record<string, unknown>)
      : rec && rec.result && typeof rec.result === "object" && (rec.result as Record<string, unknown>).feed
        ? ((rec.result as Record<string, unknown>).feed as Record<string, unknown>)
        : rec;
    if (rawFeed && Array.isArray(rawFeed.messages)) {
      rawFeed.messages.forEach((rawMsg, idx) => {
        if (!rawMsg || typeof rawMsg !== "object") return;
        const mRec = rawMsg as Record<string, unknown>;
        const imgs = extractSafeImagesFromRaw(mRec.images);
        if (imgs.length === 0) return;
        const id = typeof mRec.id === "string" && mRec.id.trim() ? mRec.id.trim() : `msg-${idx}`;
        byId.set(id, imgs);
        byIndex.set(idx, imgs);
      });
    }
    if (rawFeed && rawFeed.modelControl !== undefined) {
      capturedModelControl = normalizeModelControl(rawFeed.modelControl);
    }
    return {
      ok: res.ok,
      status: res.status,
      statusText: res.statusText,
      headers: res.headers,
      json: async () => body,
      text: async () => JSON.stringify(body),
    } as Response;
  }) as typeof fetch;
  return {
    fetchImpl: wrapped,
    applyTo: (snapshot) => attachCapturedImagesToSnapshot(snapshot, byId, byIndex, capturedModelControl),
  };
}


function createAttachmentPreviewUrl(file: File, mimeType: string, dataBase64: string): string {
  try {
    if (typeof URL !== "undefined" && typeof URL.createObjectURL === "function") {
      return URL.createObjectURL(file);
    }
  } catch {
    // fall back to data URI
  }
  return `data:${mimeType};base64,${dataBase64}`;
}

export function PluginChatView({
  selection,
  onSelectionChange,
  watching = false,
  fetchImpl = fetch,
  pollMs = DEFAULT_POLL_MS,
}: PluginChatViewProps) {
  const t = useT();
  const iconPrefix = useId().replace(/[^\w-]/g, "");
  const { pluginName, seat, dir } = selection;
  const seatId = seat.id;
  const seatKey = `${pluginName}:${seatId}`;

  const [snapshot, setSnapshot] = useState<PluginChatFeedSnapshot | null>(null);
  const [loading, setLoading] = useState(true);
  const [busyAction, setBusyAction] = useState<"refresh" | "load_older" | "start" | "send" | null>(null);
  const [busyPendingActionId, setBusyPendingActionId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [draft, setDraft] = useState<string>(() => loadSeatDraft(seatKey).text);
  const [attachments, setAttachments] = useState<ComposerImageAttachment[]>(() => loadSeatDraft(seatKey).attachments);
  const [optimisticBySeat, setOptimisticBySeat] = useState<Record<string, OptimisticMessage[]>>({});
  const [previewUrl, setPreviewUrl] = useState<string | null>(null);
  const [zoomedImage, setZoomedImage] = useState<PluginChatMessageImage | null>(null);
  const [showScrollBottom, setShowScrollBottom] = useState(false);
  const [modelMenuOpen, setModelMenuOpen] = useState(false);
  const [modelActionBusy, setModelActionBusy] = useState<"select_model" | "refresh_models" | null>(null);
  const [localModelControl, setLocalModelControl] = useState<PluginChatModelControl | undefined>(undefined);

  const scrollRef = useRef<HTMLDivElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const modelWrapRef = useRef<HTMLDivElement | null>(null);
  const snapshotRef = useRef<PluginChatFeedSnapshot | null>(null);
  const activeSeatKeyRef = useRef(seatKey);
  activeSeatKeyRef.current = seatKey;
  const lastLoadOlderAtRef = useRef(0);
  const reqSeqRef = useRef(0);
  const hasInitialScrolledRef = useRef(false);
  const stickToBottomRef = useRef(true);
  const pendingAnchorRef = useRef<{ scrollHeight: number; scrollTop: number } | null>(null);

  const canSend = seat.capabilities.canSend === true;
  const canLoadOlder = seat.capabilities.canLoadOlder === true;
  const showComposer = canSend && !watching;
  const currentOptimistic = optimisticBySeat[seatKey] ?? [];

  const applySnapshot = useCallback((targetSeatKey: string, next: PluginChatFeedSnapshot) => {
    if (targetSeatKey === activeSeatKeyRef.current) snapshotRef.current = next;
    setSnapshot(next);
    setOptimisticBySeat((prev) => {
      const list = prev[targetSeatKey];
      if (!list || list.length === 0) return prev;
      const filtered = reconcileOptimisticList(list, next, Date.now());
      if (filtered.length === list.length) return prev;
      const copy = { ...prev };
      if (filtered.length === 0) {
        delete copy[targetSeatKey];
      } else {
        copy[targetSeatKey] = filtered;
      }
      return copy;
    });
  }, []);

  const loadMessages = useCallback(
    async (opts?: { silent?: boolean; poll?: boolean }) => {
      const seq = ++reqSeqRef.current;
      const targetKey = `${pluginName}:${seatId}`;
      if (!opts?.silent) setLoading(true);
      try {
        const cap = createImageCapturingFetch(fetchImpl);
        const current = snapshotRef.current;
        const requestOptions: { limit: number; sinceRev?: number } = { limit: INITIAL_PAGE_LIMIT };
        if (opts?.poll && current && current.seatId === seatId && typeof current.rev === "number") {
          requestOptions.sinceRev = current.rev;
        }
        const fetched = await fetchPluginChatMessages(pluginName, seatId, dir, cap.fetchImpl, requestOptions);
        if (seq !== reqSeqRef.current) return;
        if (opts?.poll && fetched.unchanged === true) {
          const currentSnap = snapshotRef.current;
          if (currentSnap && currentSnap.seatId === seatId) {
            const lite = cap.applyTo(fetched);
            let changed = false;
            const merged: PluginChatFeedSnapshot = { ...currentSnap };
            if (lite.connected !== currentSnap.connected) {
              merged.connected = lite.connected;
              changed = true;
            }
            if (lite.bridgeRunning !== undefined && lite.bridgeRunning !== currentSnap.bridgeRunning) {
              merged.bridgeRunning = lite.bridgeRunning;
              changed = true;
            }
            if (lite.extensionConnected !== undefined && lite.extensionConnected !== currentSnap.extensionConnected) {
              merged.extensionConnected = lite.extensionConnected;
              changed = true;
            }
            if (
              lite.modelControl !== undefined
              && JSON.stringify(lite.modelControl) !== JSON.stringify(currentSnap.modelControl)
            ) {
              merged.modelControl = lite.modelControl;
              changed = true;
            }
            if (changed) {
              merged.unchanged = false;
              applySnapshot(targetKey, merged);
            }
          }
          return;
        }
        let next = cap.applyTo(fetched);
        if (opts?.poll) {
          const latestCurrent = snapshotRef.current;
          if (latestCurrent && latestCurrent.seatId === seatId) {
            next = mergePolledSnapshotPreservingHistory(latestCurrent, next);
          }
        }
        applySnapshot(targetKey, next);
        setError(null);
      } catch (err) {
        if (seq !== reqSeqRef.current) return;
        setError(
          t("pluginChat.actionFailed", {
            error: err instanceof Error ? err.message : String(err),
          }),
        );
      } finally {
        if (seq === reqSeqRef.current && !opts?.silent) {
          setLoading(false);
        }
      }
    },
    [pluginName, seatId, dir, fetchImpl, t, applySnapshot],
  );

  useEffect(() => {
    const loaded = loadSeatDraft(seatKey);
    snapshotRef.current = null;
    setSnapshot(null);
    setError(null);
    setDraft(loaded.text);
    setAttachments(loaded.attachments);
    setBusyPendingActionId(null);
    setPreviewUrl(null);
    setZoomedImage(null);
    setShowScrollBottom(false);
    setModelMenuOpen(false);
    setModelActionBusy(null);
    setLocalModelControl(undefined);
    lastLoadOlderAtRef.current = 0;
    hasInitialScrolledRef.current = false;
    stickToBottomRef.current = true;
    pendingAnchorRef.current = null;
    void loadMessages();
  }, [seatKey, loadMessages]);

  useEffect(() => {
    if (currentOptimistic.length === 0) return;
    const now = Date.now();
    const earliestExpiry = Math.min(...currentOptimistic.map((m) => m.sentAt + OPTIMISTIC_TTL_MS));
    const waitMs = Math.max(0, earliestExpiry - now);
    const timer = setTimeout(() => {
      const cutoff = Date.now();
      setOptimisticBySeat((prev) => {
        const list = prev[seatKey];
        if (!list || list.length === 0) return prev;
        const kept = list.filter((item) => cutoff - item.sentAt < OPTIMISTIC_TTL_MS);
        if (kept.length === list.length) return prev;
        const copy = { ...prev };
        if (kept.length === 0) delete copy[seatKey];
        else copy[seatKey] = kept;
        return copy;
      });
    }, waitMs);
    return () => clearTimeout(timer);
  }, [seatKey, currentOptimistic]);

  const updateCurrentDraft = useCallback(
    (nextText: string) => {
      setDraft(nextText);
      const existing = seatDraftStore.get(seatKey);
      saveSeatDraft(seatKey, {
        text: nextText,
        attachments: existing ? existing.attachments : attachments,
      });
    },
    [seatKey, attachments],
  );

  const addImageFiles = useCallback(
    async (files: File[]) => {
      if (files.length === 0) return;
      const current = loadSeatDraft(seatKey);
      const nextAttachments = current.attachments.slice();
      let totalBytes = nextAttachments.reduce((sum, item) => sum + item.sizeBytes, 0);
      let firstError: string | null = null;

      for (const file of files) {
        const mimeType = String(file.type || "").trim().toLowerCase() as PluginChatAttachmentMimeType;
        if (!ALLOWED_IMAGE_MIME_TYPES.has(mimeType)) {
          if (!firstError) firstError = t("pluginChat.composer.invalidImageType");
          continue;
        }
        if (nextAttachments.length >= MAX_IMAGE_ATTACHMENTS) {
          if (!firstError) firstError = t("pluginChat.composer.tooManyImages");
          break;
        }
        if (file.size > MAX_SINGLE_IMAGE_BYTES) {
          if (!firstError) firstError = t("pluginChat.composer.imageTooLarge");
          continue;
        }
        if (totalBytes + file.size > MAX_TOTAL_IMAGE_BYTES) {
          if (!firstError) firstError = t("pluginChat.composer.totalImagesTooLarge");
          continue;
        }
        try {
          const dataBase64 = await fileToBase64(file);
          const ext = mimeType === "image/jpeg" ? "jpg" : mimeType.slice("image/".length);
          const name = (file.name && file.name.trim()) ? file.name.trim().slice(0, 128) : `image.${ext}`;
          const objectUrl = createAttachmentPreviewUrl(file, mimeType, dataBase64);
          nextAttachments.push({
            id: nextLocalId("att"),
            name,
            mimeType,
            dataBase64,
            sizeBytes: file.size,
            objectUrl,
          });
          totalBytes += file.size;
        } catch (err) {
          if (!firstError) {
            firstError = t("pluginChat.actionFailed", {
              error: err instanceof Error ? err.message : String(err),
            });
          }
        }
      }

      const latest = loadSeatDraft(seatKey);
      saveSeatDraft(seatKey, { text: latest.text, attachments: nextAttachments });
      if (activeSeatKeyRef.current === seatKey) {
        setAttachments(nextAttachments);
        if (firstError) {
          setError(firstError);
        } else {
          setError(null);
        }
      }
    },
    [seatKey, t],
  );

  const handleRemoveAttachment = useCallback(
    (attId: string) => {
      const current = loadSeatDraft(seatKey);
      const removed = current.attachments.find((item) => item.id === attId);
      const nextAttachments = current.attachments.filter((item) => item.id !== attId);
      if (removed) revokeAttachmentUrl(removed.objectUrl);
      saveSeatDraft(seatKey, { text: current.text, attachments: nextAttachments });
      setAttachments(nextAttachments);
    },
    [seatKey],
  );

  const handleComposerPaste = useCallback(
    (event: ReactClipboardEvent<HTMLTextAreaElement>) => {
      const items = event.clipboardData?.items;
      const imageFiles: File[] = [];
      if (items && items.length > 0) {
        for (let i = 0; i < items.length; i += 1) {
          const item = items[i];
          if (!item || !item.type || !item.type.toLowerCase().startsWith("image/")) continue;
          const file = item.getAsFile();
          if (file) imageFiles.push(file);
        }
      } else if (event.clipboardData?.files && event.clipboardData.files.length > 0) {
        for (let i = 0; i < event.clipboardData.files.length; i += 1) {
          const file = event.clipboardData.files[i];
          if (file && file.type.toLowerCase().startsWith("image/")) {
            imageFiles.push(file);
          }
        }
      }
      if (imageFiles.length === 0) return;
      event.preventDefault();
      void addImageFiles(imageFiles);
    },
    [addImageFiles],
  );

  const handleFileInputChange = useCallback(
    (event: ReactChangeEvent<HTMLInputElement>) => {
      const fileList = event.target.files;
      const picked = fileList ? Array.from(fileList) : [];
      event.target.value = "";
      if (picked.length > 0) {
        void addImageFiles(picked);
      }
    },
    [addImageFiles],
  );

  const seatStatusForConnection = selection.seat?.status;
  const isConnected = snapshot && snapshot.seatId === seatId
    ? snapshot.connected
    : seatStatusForConnection === "online" || seatStatusForConnection === "running"
      ? true
      : typeof seatStatusForConnection === "string"
        ? false
        : selection.feedConnected;
  const bridgeRunning = snapshot?.bridgeRunning ?? selection.bridgeRunning;
  const extensionConnected = snapshot?.extensionConnected ?? selection.extensionConnected;
  const isExtensionDisconnected = bridgeRunning === true && extensionConnected === false;
  const messages = snapshot?.messages ?? [];
  const pendingActions: PluginChatPendingAction[] = snapshot?.pendingActions ?? [];
  const hasMore = snapshot?.hasMore ?? false;
  const loadingOlder = busyAction === "load_older" || Boolean(snapshot?.loadingOlder);
  const totalRenderedCount = messages.length + currentOptimistic.length;

  const messageSyncKey = useMemo(() => {
    const snapPart = messages.length === 0
      ? "empty"
      : `${messages.length}|${messages[0]!.id}|${messages[messages.length - 1]!.id}|${messages[messages.length - 1]!.text.length}`;
    const optPart = currentOptimistic.map((m) => m.clientId).join(",");
    return `${snapPart}#${optPart}`;
  }, [messages, currentOptimistic]);

  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (!el || totalRenderedCount === 0) return;

    if (pendingAnchorRef.current) {
      const { scrollHeight: prevHeight, scrollTop: prevTop } = pendingAnchorRef.current;
      pendingAnchorRef.current = null;
      const delta = el.scrollHeight - prevHeight;
      el.scrollTop = Math.max(0, prevTop + delta);
      return;
    }

    if (!hasInitialScrolledRef.current) {
      hasInitialScrolledRef.current = true;
      el.scrollTop = el.scrollHeight;
      if (typeof requestAnimationFrame === "function") {
        requestAnimationFrame(() => {
          const cur = scrollRef.current;
          if (cur && stickToBottomRef.current) {
            cur.scrollTop = cur.scrollHeight;
          }
        });
      }
      return;
    }

    if (stickToBottomRef.current) {
      el.scrollTop = el.scrollHeight;
    }
  }, [pluginName, seatId, messageSyncKey, totalRenderedCount]);

  useEffect(() => {
    if (pollMs <= 0) return;
    let timer: ReturnType<typeof setInterval> | null = null;
    const getIntervalMs = () => {
      if (typeof document !== "undefined" && document.visibilityState === "hidden") {
        return Math.max(pollMs, HIDDEN_POLL_MS);
      }
      return pollMs;
    };
    const tick = () => {
      void loadMessages({ silent: true, poll: true });
    };
    const stopTimer = () => {
      if (timer === null) return;
      clearInterval(timer);
      timer = null;
    };
    const restartTimer = () => {
      stopTimer();
      timer = setInterval(tick, getIntervalMs());
    };
    const onVisibility = () => {
      if (typeof document !== "undefined" && document.visibilityState !== "hidden") {
        tick();
      }
      restartTimer();
    };
    restartTimer();
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", onVisibility);
    }
    return () => {
      stopTimer();
      if (typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", onVisibility);
      }
    };
  }, [isConnected, pollMs, loadMessages]);

  const handleRefresh = useCallback(async () => {
    if (busyAction !== null) return;
    setBusyAction("refresh");
    setError(null);
    try {
      const actionRes = await triggerPluginChatAction(
        pluginName,
        { action: "refresh", seatId, ...(dir ? { dir } : {}) },
        fetchImpl,
      );
      if (actionRes.feed) {
        applySnapshot(seatKey, actionRes.feed);
      } else {
        await loadMessages({ silent: true });
      }
    } catch (err) {
      setError(
        t("pluginChat.actionFailed", {
          error: err instanceof Error ? err.message : String(err),
        }),
      );
    } finally {
      setBusyAction(null);
    }
  }, [busyAction, pluginName, seatId, seatKey, dir, fetchImpl, loadMessages, applySnapshot, t]);

  const handleLoadOlder = useCallback(async () => {
    if (!canLoadOlder || !hasMore || busyAction !== null || loadingOlder) return;
    const now = Date.now();
    if (now - lastLoadOlderAtRef.current < LOAD_OLDER_COOLDOWN_MS) return;
    lastLoadOlderAtRef.current = now;
    const el = scrollRef.current;
    if (el) {
      pendingAnchorRef.current = {
        scrollHeight: el.scrollHeight,
        scrollTop: el.scrollTop,
      };
    }
    setBusyAction("load_older");
    setError(null);
    try {
      const current = snapshotRef.current;
      const nextBefore = current?.nextBefore;
      const hasBeforeCursor = nextBefore !== undefined && nextBefore !== null;
      if (hasBeforeCursor) {
        // New pagination path: fetch older cached page via before cursor; never calls load_older action.
        const cap = createImageCapturingFetch(fetchImpl);
        const older = cap.applyTo(await fetchPluginChatMessages(pluginName, seatId, dir, cap.fetchImpl, {
          limit: OLDER_PAGE_LIMIT,
          before: nextBefore,
        }));
        const base = snapshotRef.current;
        if (!base) {
          pendingAnchorRef.current = null;
          applySnapshot(seatKey, older);
        } else {
          const existingIds = new Set(base.messages.map((msg) => msg.id));
          const prepended = older.messages.filter((msg) => !existingIds.has(msg.id));
          if (prepended.length === 0) pendingAnchorRef.current = null;
          const merged: PluginChatFeedSnapshot = {
            ...base,
            ...older,
            seatId: base.seatId,
            connected: older.connected ?? base.connected,
            bridgeRunning: older.bridgeRunning ?? base.bridgeRunning,
            extensionConnected: older.extensionConnected ?? base.extensionConnected,
            hasMore: older.hasMore,
            nextBefore: older.nextBefore,
            updatedAt: base.updatedAt ?? older.updatedAt,
            pendingActions: older.pendingActions && older.pendingActions.length > 0
              ? older.pendingActions
              : (base.pendingActions ?? []),
            messages: [...prepended, ...base.messages],
            unchanged: false,
          };
          applySnapshot(seatKey, merged);
        }
      } else {
        // Legacy plugin fallback (no pagination cursor): keep load_older action full snapshot behavior.
        const actionRes = await triggerPluginChatAction(
          pluginName,
          { action: "load_older", seatId, ...(dir ? { dir } : {}) },
          fetchImpl,
        );
        if (actionRes.feed) {
          applySnapshot(seatKey, actionRes.feed);
        } else {
          await loadMessages({ silent: true });
        }
      }
    } catch (err) {
      pendingAnchorRef.current = null;
      setError(
        t("pluginChat.actionFailed", {
          error: err instanceof Error ? err.message : String(err),
        }),
      );
    } finally {
      setBusyAction(null);
    }
  }, [canLoadOlder, hasMore, busyAction, loadingOlder, pluginName, seatId, seatKey, dir, fetchImpl, loadMessages, applySnapshot, t]);

  const handleStartBridge = useCallback(async () => {
    if (busyAction !== null) return;
    setBusyAction("start");
    setError(null);
    try {
      await triggerPluginChatAction(
        pluginName,
        { action: "start", ...(dir ? { dir } : {}) },
        fetchImpl,
      );
      const feeds = await fetchPluginChatFeeds(dir, fetchImpl);
      const updatedFeed = feeds.find((item) => item.name === pluginName);
      if (updatedFeed && onSelectionChange) {
        const updatedSeat = updatedFeed.seats.find((item) => item.id === seatId) ?? seat;
        onSelectionChange({
          pluginName: updatedFeed.name,
          feedTitle: updatedFeed.title,
          feedReady: updatedFeed.ready,
          feedConnected: updatedFeed.connected,
          feedHint: updatedFeed.hint,
          seat: updatedSeat,
          ...(dir ? { dir } : {}),
        });
      }
      await loadMessages({ silent: true });
    } catch (err) {
      setError(
        t("pluginChat.actionFailed", {
          error: err instanceof Error ? err.message : String(err),
        }),
      );
    } finally {
      setBusyAction(null);
    }
  }, [busyAction, pluginName, dir, fetchImpl, onSelectionChange, seatId, seat, loadMessages, t]);

  const deliveryLock = snapshot?.deliveryLock ?? seat.deliveryLock ?? null;
  const isDeliveryLocked = deliveryLock?.phase === "delivering_locked";
  const isDeliveryCountdown = deliveryLock?.phase === "delivering_countdown";

  const handleSend = useCallback(async () => {
    if (!showComposer || busyAction !== null || isDeliveryLocked) return;
    const text = draft.trim();
    const pendingAtts = attachments.slice();
    if (!text && pendingAtts.length === 0) return;

    const targetSeatKey = seatKey;
    const rollbackDraft: SeatDraftState = { text: draft, attachments: pendingAtts };
    const clientId = nextLocalId("opt");
    const optimisticItem: OptimisticMessage = {
      clientId,
      text,
      attachmentCount: pendingAtts.length,
      sentAt: Date.now(),
      baselineCount: snapshot?.messages.length ?? 0,
      status: "sending",
    };

    setBusyAction("send");
    setError(null);
    stickToBottomRef.current = true;

    saveSeatDraft(targetSeatKey, { text: "", attachments: [] });
    setDraft("");
    setAttachments([]);
    setOptimisticBySeat((prev) => ({
      ...prev,
      [targetSeatKey]: [...(prev[targetSeatKey] ?? []), optimisticItem],
    }));

    try {
      const payloadAttachments = pendingAtts.map(({ name, mimeType, dataBase64 }) => ({
        name,
        mimeType,
        dataBase64,
      }));
      const actionRes = await triggerPluginChatAction(
        pluginName,
        {
          action: "send_message",
          seatId,
          text,
          ...(payloadAttachments.length > 0 ? { attachments: payloadAttachments } : {}),
          ...(dir ? { dir } : {}),
        },
        fetchImpl,
      );
      if (!actionRes.ok || actionRes.sent === false) {
        const failDetail = actionRes.message || actionRes.error || actionRes.code || t("pluginChat.composer.sendFailed");
        const failErr = new Error(failDetail) as Error & { code?: string; error?: string };
        if (actionRes.code) failErr.code = actionRes.code;
        if (actionRes.error) failErr.error = actionRes.error;
        throw failErr;
      }
      for (const att of pendingAtts) {
        revokeAttachmentUrl(att.objectUrl);
      }
      setOptimisticBySeat((prev) => {
        const list = prev[targetSeatKey];
        if (!list || list.length === 0) return prev;
        const marked = list.map((item) =>
          item.clientId === clientId ? { ...item, status: "sent" as const } : item,
        );
        return { ...prev, [targetSeatKey]: marked };
      });
      if (actionRes.feed && activeSeatKeyRef.current === targetSeatKey) {
        applySnapshot(targetSeatKey, actionRes.feed);
      }
      if (activeSeatKeyRef.current === targetSeatKey) {
        void loadMessages({ silent: true });
      }
    } catch (err) {
      setOptimisticBySeat((prev) => {
        const list = prev[targetSeatKey];
        if (!list) return prev;
        const filtered = list.filter((item) => item.clientId !== clientId);
        const copy = { ...prev };
        if (filtered.length === 0) delete copy[targetSeatKey];
        else copy[targetSeatKey] = filtered;
        return copy;
      });
      const currentStored = loadSeatDraft(targetSeatKey);
      if (currentStored.text === "" && currentStored.attachments.length === 0) {
        saveSeatDraft(targetSeatKey, rollbackDraft);
        if (activeSeatKeyRef.current === targetSeatKey) {
          setDraft(rollbackDraft.text);
          setAttachments(rollbackDraft.attachments);
        }
      }
      if (activeSeatKeyRef.current === targetSeatKey) {
        const errWithMeta = err as { status?: number; code?: string | null };
        const isLockedErr = errWithMeta?.status === 423
          || errWithMeta?.code === "delivery_locked"
          || errWithMeta?.code === "DELIVERY_LOCKED";
        if (isLockedErr) {
          setError(t("pluginChat.delivery.lockedError"));
        } else if (isSeatNotConnectedSignal(err)) {
          const mapped = t("pluginChat.seatNotConnected");
          const detail = pluginChatActionErrorDetail(err);
          const detailIsCodeOnly = detail.toUpperCase() === "SEAT_NOT_CONNECTED";
          setError(
            detail && !detailIsCodeOnly && !mapped.includes(detail)
              ? `${mapped} (${detail})`
              : mapped,
          );
        } else {
          setError(
            t("pluginChat.actionFailed", {
              error: err instanceof Error ? err.message : String(err),
            }),
          );
        }
      }
    } finally {
      setBusyAction(null);
    }
  }, [showComposer, busyAction, isDeliveryLocked, draft, attachments, seatKey, snapshot, pluginName, seatId, dir, fetchImpl, applySnapshot, loadMessages, t]);

  const handleTriggerPendingAction = useCallback(
    async (actionId: string, buttonId: string) => {
      if (watching || !canSend || busyPendingActionId !== null) return;
      setBusyPendingActionId(actionId);
      setError(null);
      try {
        const actionRes = await triggerPluginChatAction(
          pluginName,
          {
            action: "trigger_action",
            seatId,
            actionId,
            buttonId,
            ...(dir ? { dir } : {}),
          },
          fetchImpl,
        );
        if (!actionRes.ok) {
          throw new Error(actionRes.message || t("pluginChat.pendingActions.triggerFailed"));
        }
        if (actionRes.feed) {
          applySnapshot(seatKey, actionRes.feed);
        } else {
          await loadMessages({ silent: true });
        }
      } catch (err) {
        setError(
          t("pluginChat.actionFailed", {
            error: err instanceof Error ? err.message : String(err),
          }),
        );
      } finally {
        setBusyPendingActionId(null);
      }
    },
    [watching, canSend, busyPendingActionId, pluginName, seatId, seatKey, dir, fetchImpl, applySnapshot, loadMessages, t],
  );

  const handleComposerKeyDown = useCallback(
    (event: ReactKeyboardEvent<HTMLTextAreaElement>) => {
      if (event.key !== "Enter" || event.shiftKey) return;
      if (event.nativeEvent?.isComposing) return;
      event.preventDefault();
      void handleSend();
    },
    [handleSend],
  );

  useEffect(() => {
    if (zoomedImage === null) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setZoomedImage(null);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [zoomedImage]);

  const handleTimelineClick = useCallback((event: ReactMouseEvent<HTMLDivElement>) => {
    const target = event.target as HTMLElement | null;
    const anchor = target?.closest?.("a[href]") as HTMLAnchorElement | null;
    if (!anchor) return;
    const rawHref = (anchor.getAttribute("href") || "").trim();
    if (!/^https?:\/\//i.test(rawHref)) return;
    event.preventDefault();
    event.stopPropagation();
    setPreviewUrl(rawHref);
  }, []);

  const handleScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    if (distanceFromBottom > 96) {
      stickToBottomRef.current = false;
      setShowScrollBottom(true);
    } else if (distanceFromBottom < 24) {
      stickToBottomRef.current = true;
      setShowScrollBottom(false);
    } else {
      stickToBottomRef.current = distanceFromBottom <= STICK_BOTTOM_THRESHOLD_PX;
    }
    if (el.scrollTop <= 24 && hasMore && canLoadOlder && !loadingOlder) {
      void handleLoadOlder();
    }
  }, [hasMore, canLoadOlder, loadingOlder, handleLoadOlder]);

  const handleScrollToBottom = useCallback(() => {
    const el = scrollRef.current;
    if (el) {
      if (typeof el.scrollTo === "function") {
        el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
      }
      el.scrollTop = el.scrollHeight;
    }
    stickToBottomRef.current = true;
    setShowScrollBottom(false);
  }, []);

  const snapshotModelControlSignature = snapshot?.modelControl
    ? JSON.stringify(snapshot.modelControl)
    : null;
  useEffect(() => {
    if (snapshotModelControlSignature !== null) {
      setLocalModelControl(undefined);
    }
  }, [snapshotModelControlSignature]);

  const modelControl = localModelControl ?? snapshot?.modelControl ?? seat.modelControl;
  const liveCurrentModel =
    typeof modelControl?.currentModel === "string" && modelControl.currentModel.trim() !== ""
      ? modelControl.currentModel.trim()
      : null;
  const modelOptions = Array.isArray(modelControl?.models) ? modelControl.models : [];
  const canSwitchModel = modelControl?.canSwitchModel === true;
  const canRefreshModels = modelControl?.canRefreshModels !== false;
  const modelPillLabel = liveCurrentModel ?? t("pluginChat.model.unfetched");

  useEffect(() => {
    if (!modelMenuOpen) return;
    const onDocDown = (event: MouseEvent) => {
      if (modelWrapRef.current && !modelWrapRef.current.contains(event.target as Node)) {
        setModelMenuOpen(false);
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setModelMenuOpen(false);
    };
    document.addEventListener("mousedown", onDocDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onDocDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [modelMenuOpen]);

  const dispatchModelAction = useCallback(
    async (action: "select_model" | "refresh_models", model?: string) => {
      if (modelActionBusy !== null) return;
      setModelActionBusy(action);
      setError(null);
      try {
        const body: Record<string, unknown> = {
          action,
          seatId,
          ...(dir ? { dir } : {}),
        };
        if (action === "select_model" && model) {
          body.model = model;
        }
        const res = await fetchImpl(
          `/_portal/api/plugins/chat-feeds/${encodeURIComponent(pluginName)}/action`,
          {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(body),
          },
        );
        let parsed: Record<string, unknown> | null = null;
        try {
          parsed = (await res.json()) as Record<string, unknown>;
        } catch {
          parsed = null;
        }
        if (!res.ok || parsed?.ok === false) {
          const msg =
            (typeof parsed?.error === "string" && parsed.error.trim())
            || (typeof parsed?.message === "string" && parsed.message.trim())
            || `HTTP ${res.status}`;
          throw new Error(msg);
        }
        const rawResult = (parsed?.result && typeof parsed.result === "object"
          ? parsed.result
          : parsed) as Record<string, unknown> | null;
        const rawFeed = rawResult?.feed && typeof rawResult.feed === "object"
          ? (rawResult.feed as Record<string, unknown>)
          : null;
        const nextMc = normalizeModelControl(rawResult?.modelControl ?? rawFeed?.modelControl);
        if (nextMc !== undefined) {
          if (rawResult?.queued === true && action === "select_model" && model && nextMc.currentModel === model) {
            const confirmedCurrent = typeof modelControl?.currentModel === "string" && modelControl.currentModel.trim() !== ""
              ? modelControl.currentModel.trim()
              : null;
            setLocalModelControl({ ...nextMc, currentModel: confirmedCurrent });
          } else {
            setLocalModelControl(nextMc);
          }
        }
        if (action === "select_model") {
          setModelMenuOpen(false);
        }
      } catch (err) {
        setError(
          t("pluginChat.actionFailed", {
            error: err instanceof Error ? err.message : String(err),
          }),
        );
      } finally {
        setModelActionBusy(null);
      }
    },
    [modelActionBusy, seatId, dir, fetchImpl, pluginName, modelControl, t],
  );

  const handleSelectModel = useCallback(
    (opt: PluginChatModelOption) => {
      if (opt.locked === true || !canSwitchModel) return;
      void dispatchModelAction("select_model", opt.id);
    },
    [canSwitchModel, dispatchModelAction],
  );

  const handleRefreshModels = useCallback(() => {
    void dispatchModelAction("refresh_models");
  }, [dispatchModelAction]);

  const iconHtml = useMemo(() => {
    const raw = seat.iconSvg?.trim() ?? "";
    return raw !== "" && isSafeInlineSvg(raw) ? prefixSvgIds(raw, iconPrefix) : null;
  }, [seat.iconSvg, iconPrefix]);

  const paneKey = `plugin:${pluginName}:${seatId}`;

  return (
    <section
      className="ch-pchat-root"
      data-plugin-chat-view={pluginName}
      data-plugin-chat-seat={seatId}
      aria-label={seat.label}
    >
      <div className="ch-pchat-header">
        <div className="ch-pchat-title-group">
          {iconHtml !== null ? (
            <span
              className="ch-pchat-icon"
              data-plugin-chat-icon="1"
              aria-hidden="true"
              dangerouslySetInnerHTML={{ __html: iconHtml }}
            />
          ) : (
            <span className="ch-pchat-icon" data-plugin-chat-icon="fallback" aria-hidden="true">
              <svg viewBox="0 0 24 24" width={18} height={18} fill="none" stroke="currentColor" strokeWidth={1.8} strokeLinecap="round" strokeLinejoin="round">
                <rect x="3" y="4" width="18" height="16" rx="2" />
                <path d="M3 9h18" />
              </svg>
            </span>
          )}
          <h2 className="ch-pchat-title">{seat.label}</h2>
          <span
            className="ch-pchat-status"
            data-plugin-chat-status={isConnected ? "connected" : "disconnected"}
          >
            <span className={`ch-pchat-status-dot ${isConnected ? "is-connected" : "is-disconnected"}`} aria-hidden="true" />
            <span>
              {isConnected ? t("pluginChat.status.connected") : t("pluginChat.status.disconnected")}
            </span>
          </span>
          {!canSend && (
            <span className="ch-pchat-readonly-badge" data-plugin-chat-readonly="1">
              {t("pluginChat.readOnlyBadge")}
            </span>
          )}
        </div>
        <div className="ch-pchat-actions">
          <button
            type="button"
            className="btn ch-pchat-btn"
            data-plugin-chat-refresh="1"
            disabled={busyAction !== null}
            onClick={() => void handleRefresh()}
          >
            <RefreshCw size={13} aria-hidden="true" />
            <span>{t("pluginChat.refresh")}</span>
          </button>
        </div>
      </div>

      {error && (
        <p className="ch-pchat-error" role="alert" data-plugin-chat-error="1">
          {error}
        </p>
      )}

      {!isConnected && !loading && (
        <div
          className="ch-pchat-disconnected"
          data-plugin-chat-disconnected="1"
          data-plugin-chat-disconnect-state={isExtensionDisconnected ? "extension_disconnected" : "bridge_stopped"}
        >
          <p className="ch-pchat-disconnected-title">
            {isExtensionDisconnected
              ? t("pluginChat.extensionDisconnectedTitle")
              : t("pluginChat.disconnectedTitle")}
          </p>
          {selection.feedHint.trim() !== "" && (
            <pre className="ch-pchat-hint" data-plugin-chat-hint="1">{selection.feedHint}</pre>
          )}
          <div className="ch-pchat-disconnected-actions">
            {!isExtensionDisconnected && (
              <button
                type="button"
                className="btn"
                data-plugin-chat-start="1"
                disabled={busyAction !== null}
                onClick={() => void handleStartBridge()}
              >
                {t("pluginChat.startBridge")}
              </button>
            )}
            <button
              type="button"
              className="btn btn-ghost"
              data-plugin-chat-retry="1"
              disabled={busyAction !== null}
              onClick={() => void loadMessages()}
            >
              {t("pluginChat.retry")}
            </button>
          </div>
        </div>
      )}

      <div
        ref={scrollRef}
        className="ch-pchat-scroll"
        data-plugin-chat-scroll="1"
        onScroll={handleScroll}
      >
        {canLoadOlder && hasMore && (
          <div className="ch-pchat-load-older">
            <button
              type="button"
              className="btn btn-ghost ch-pchat-load-older-btn"
              data-plugin-chat-load-older="1"
              disabled={loadingOlder || busyAction !== null}
              onClick={() => void handleLoadOlder()}
            >
              {loadingOlder ? t("pluginChat.loadingOlder") : t("pluginChat.loadOlder")}
            </button>
          </div>
        )}

        {loading && totalRenderedCount === 0 ? (
          <div className="ch-pchat-empty" data-plugin-chat-loading="1">
            {t("pluginChat.loading")}
          </div>
        ) : totalRenderedCount === 0 ? (
          isConnected ? (
            <div className="ch-pchat-empty" data-plugin-chat-empty="1">
              {t("pluginChat.empty")}
            </div>
          ) : null
        ) : (
          <div
            className="chat-timeline ch-pchat-timeline"
            data-plugin-chat-timeline="1"
            onClick={handleTimelineClick}
          >
            {messages.map((msg) => {
              const safeImages = (msg.images ?? []).filter((img) => isSafeRenderImageSrc(img.src));
              if (safeImages.length === 0) {
                return (
                  <Turn
                    key={msg.id}
                    paneId={paneKey}
                    agent={seat.engine ?? null}
                    turn={toConversationTurn(msg)}
                    rowKey={msg.id}
                    live={false}
                    waiting={false}
                    showThinking={false}
                  />
                );
              }
              return (
                <div
                  key={msg.id}
                  className={`ch-pchat-msg-group is-${msg.role}`}
                  data-plugin-chat-msg={msg.id}
                >
                  {msg.text.trim() !== "" && (
                    <Turn
                      paneId={paneKey}
                      agent={seat.engine ?? null}
                      turn={toConversationTurn(msg)}
                      rowKey={msg.id}
                      live={false}
                      waiting={false}
                      showThinking={false}
                    />
                  )}
                  <div
                    className={`ch-pchat-msg-images is-${msg.role}`}
                    data-plugin-chat-msg-images={msg.id}
                  >
                    {safeImages.map((img, idx) => (
                      <button
                        key={`${msg.id}-img-${idx}`}
                        type="button"
                        className="ch-pchat-msg-img-btn"
                        data-plugin-chat-msg-img-btn="1"
                        onClick={() => setZoomedImage(img)}
                      >
                        <img
                          src={img.src}
                          alt={img.alt || ""}
                          className="ch-pchat-msg-img"
                          data-plugin-chat-msg-img="1"
                          loading="lazy"
                        />
                      </button>
                    ))}
                  </div>
                </div>
              );
            })}
            {currentOptimistic.map((opt) => {
              const imgBadge = opt.attachmentCount > 0
                ? t("pluginChat.composer.imagePlaceholder", { count: String(opt.attachmentCount) })
                : "";
              const displayText = opt.text && imgBadge
                ? `${opt.text}\n${imgBadge}`
                : (opt.text || imgBadge);
              return (
                <div
                  key={opt.clientId}
                  className="ch-pchat-optimistic-wrap"
                  data-plugin-chat-optimistic={opt.clientId}
                >
                  <Turn
                    paneId={paneKey}
                    agent={seat.engine ?? null}
                    turn={{
                      role: "user",
                      ts: null,
                      parts: [{ kind: "text", text: displayText }],
                    }}
                    rowKey={opt.clientId}
                    live={false}
                    waiting={false}
                    showThinking={false}
                  />
                </div>
              );
            })}
          </div>
        )}
      </div>

      {pendingActions.length > 0 && (
        <div
          className="ch-pchat-pending-actions"
          data-plugin-chat-pending-actions="1"
          aria-label={t("pluginChat.pendingActions.heading")}
        >
          {pendingActions.map((card) => {
            const cardReadOnly = watching || !canSend;
            const cardDisabled = cardReadOnly || busyPendingActionId === card.id;
            return (
              <div
                key={card.id}
                className="ch-pchat-pending-card"
                data-plugin-chat-pending-card={card.id}
              >
                <p className="ch-pchat-pending-card-title">{card.title}</p>
                {card.summary && (
                  <p className="ch-pchat-pending-card-summary">{card.summary}</p>
                )}
                <div className="ch-pchat-pending-card-buttons">
                  {card.buttons.map((btn) => (
                    <button
                      key={btn.id}
                      type="button"
                      className={`btn ch-pchat-pending-btn is-${btn.variant ?? "secondary"}`}
                      data-plugin-chat-pending-btn={`${card.id}:${btn.id}`}
                      disabled={cardDisabled}
                      onClick={() => void handleTriggerPendingAction(card.id, btn.id)}
                    >
                      {btn.label}
                    </button>
                  ))}
                </div>
                {cardReadOnly && (
                  <p className="ch-pchat-pending-readonly-hint" data-plugin-chat-pending-readonly="1">
                    {t("pluginChat.pendingActions.readOnlyHint")}
                  </p>
                )}
              </div>
            );
          })}
        </div>
      )}

      {showScrollBottom && (
        <div className="ch-pc-scroll-bottom-wrap">
          <button
            type="button"
            className="ch-pc-scroll-bottom-btn"
            data-plugin-chat-scroll-bottom="1"
            title={t("pluginChat.scrollToBottom")}
            aria-label={t("pluginChat.scrollToBottom")}
            onClick={handleScrollToBottom}
          >
            <svg viewBox="0 0 24 24" width={16} height={16} fill="none" stroke="currentColor" strokeWidth={2.2} strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <line x1="12" y1="5" x2="12" y2="19" />
              <polyline points="19 12 12 19 5 12" />
            </svg>
          </button>
        </div>
      )}

      {showComposer && (
        <div className="ch-pchat-composer" data-plugin-chat-composer="1">
          {isDeliveryCountdown && deliveryLock && (
            <div
              className="ch-pchat-delivery-banner"
              role="status"
              data-plugin-chat-delivery-countdown="1"
            >
              {t("pluginChat.delivery.countdownBanner", {
                seconds: String(deliveryLock.countdownSec),
              })}
            </div>
          )}
          <div className={`ch-pchat-composer-surface${isDeliveryLocked ? " is-delivery-locked" : ""}`}>
            {isDeliveryLocked && (
              <div
                className="ch-pchat-composer-lock-overlay"
                role="status"
                data-plugin-chat-delivery-overlay="1"
              >
                <span>{t("pluginChat.delivery.lockedOverlay")}</span>
              </div>
            )}
            {attachments.length > 0 && (
              <div
                className="ch-pchat-composer-attachments"
                data-plugin-chat-attachments="1"
              >
                {attachments.map((att) => (
                  <div
                    key={att.id}
                    className="ch-pchat-composer-thumb"
                    data-plugin-chat-attachment-item={att.id}
                  >
                    <img
                      src={att.objectUrl}
                      alt={att.name}
                      className="ch-pchat-composer-thumb-img"
                    />
                    <button
                      type="button"
                      className="ch-pchat-composer-thumb-remove"
                      data-plugin-chat-remove-attachment={att.id}
                      aria-label={t("pluginChat.composer.removeAttachment")}
                      onClick={() => handleRemoveAttachment(att.id)}
                    >
                      ×
                    </button>
                  </div>
                ))}
              </div>
            )}
            <textarea
              className="ch-pchat-composer-input"
              data-plugin-chat-input="1"
              rows={2}
              value={draft}
              disabled={busyAction === "send" || isDeliveryLocked}
              placeholder={t("pluginChat.composer.placeholder")}
              aria-label={t("pluginChat.composer.placeholder")}
              onChange={(e) => updateCurrentDraft(e.target.value)}
              onPaste={handleComposerPaste}
              onKeyDown={handleComposerKeyDown}
            />
            <div className="ch-pchat-composer-actions">
              <input
                ref={fileInputRef}
                type="file"
                accept="image/png,image/jpeg,image/webp,image/gif"
                multiple
                hidden
                data-plugin-chat-file-input="1"
                onChange={handleFileInputChange}
              />
              <button
                type="button"
                className="btn btn-ghost ch-pchat-composer-attach"
                data-plugin-chat-attach="1"
                disabled={busyAction === "send" || isDeliveryLocked || attachments.length >= MAX_IMAGE_ATTACHMENTS}
                title={t("pluginChat.composer.attachImage")}
                aria-label={t("pluginChat.composer.attachImage")}
                onClick={() => fileInputRef.current?.click()}
              >
                <ImagePlus size={15} aria-hidden="true" />
              </button>
              <div className="ch-pchat-composer-right">
                <div className="ch-pchat-model-wrap" ref={modelWrapRef}>
                  <button
                    type="button"
                    className="ch-pchat-model-pill"
                    data-plugin-chat-model-pill="1"
                    data-plugin-chat-model-current={liveCurrentModel ?? ""}
                    aria-haspopup="menu"
                    aria-expanded={modelMenuOpen}
                    aria-label={t("pluginChat.model.ariaLabel")}
                    title={modelPillLabel}
                    onClick={() => setModelMenuOpen((v) => !v)}
                  >
                    <Cpu size={13} aria-hidden="true" />
                    <span className="ch-pchat-model-pill-label" data-plugin-chat-model-label="1">
                      {modelPillLabel}
                    </span>
                  </button>
                  {modelMenuOpen && (
                    <div
                      className="ch-pchat-model-menu"
                      role="menu"
                      aria-label={t("pluginChat.model.menuLabel")}
                      data-plugin-chat-model-menu="1"
                    >
                      {!canSwitchModel && (
                        <div className="ch-pchat-model-hint" data-plugin-chat-model-readonly-hint="1">
                          {t("pluginChat.model.readOnlyHint")}
                        </div>
                      )}
                      {modelOptions.length === 0 ? (
                        <div className="ch-pchat-model-empty" data-plugin-chat-model-empty="1">
                          {t("pluginChat.model.emptyList")}
                        </div>
                      ) : (
                        modelOptions.map((opt) => {
                          const isLocked = opt.locked === true;
                          const displayLabel = opt.label || opt.id;
                          const isCurrent =
                            liveCurrentModel !== null &&
                            (liveCurrentModel === opt.id || liveCurrentModel === displayLabel);
                          return (
                            <button
                              key={opt.id}
                              type="button"
                              role="menuitem"
                              className={`ch-pchat-model-item${isCurrent ? " is-current" : ""}${isLocked ? " is-locked" : ""}`}
                              data-plugin-chat-model-option={opt.id}
                              data-plugin-chat-model-locked={isLocked ? "1" : "0"}
                              data-plugin-chat-model-selected={isCurrent ? "1" : "0"}
                              disabled={isLocked || !canSwitchModel || modelActionBusy !== null}
                              onClick={() => handleSelectModel(opt)}
                            >
                              <span className="ch-pchat-model-item-main">
                                {isLocked && <Lock size={12} aria-hidden="true" />}
                                <span>{displayLabel}</span>
                              </span>
                              {isLocked && (
                                <span className="ch-pchat-model-locked-tag">
                                  {t("pluginChat.model.locked")}
                                </span>
                              )}
                            </button>
                          );
                        })
                      )}
                      <div className="ch-pchat-model-sep" role="separator" />
                      <button
                        type="button"
                        role="menuitem"
                        className="ch-pchat-model-refresh"
                        data-plugin-chat-model-refresh="1"
                        disabled={!canRefreshModels || modelActionBusy !== null}
                        onClick={handleRefreshModels}
                      >
                        {modelActionBusy === "refresh_models"
                          ? t("pluginChat.model.refreshing")
                          : t("pluginChat.model.refreshList")}
                      </button>
                    </div>
                  )}
                </div>
                <button
                  type="button"
                  className="btn ch-pchat-composer-send"
                  data-plugin-chat-send="1"
                  disabled={busyAction === "send" || isDeliveryLocked || (draft.trim() === "" && attachments.length === 0)}
                  onClick={() => void handleSend()}
                >
                  <Send size={14} aria-hidden="true" />
                  <span>
                    {busyAction === "send"
                      ? t("pluginChat.composer.sending")
                      : t("pluginChat.composer.send")}
                  </span>
                </button>
              </div>
            </div>
          </div>
        </div>
      )}

      {zoomedImage !== null && (
        <div
          className="ch-pchat-lightbox ch-pc-lightbox-backdrop"
          role="dialog"
          aria-modal="true"
          data-plugin-chat-lightbox="1"
          onClick={() => setZoomedImage(null)}
        >
          <div
            className="ch-pc-lightbox-dialog"
            data-plugin-chat-lightbox-dialog="1"
            onClick={(e) => e.stopPropagation()}
          >
            <button
              type="button"
              className="ch-pc-lightbox-close"
              data-plugin-chat-lightbox-close="1"
              aria-label={t("pluginChat.lightboxClose")}
              onClick={() => setZoomedImage(null)}
            >
              ✕
            </button>
            <img
              src={zoomedImage.src}
              alt={zoomedImage.alt || ""}
              className="ch-pchat-lightbox-img"
              data-plugin-chat-lightbox-img="1"
            />
          </div>
        </div>
      )}

      {previewUrl !== null && (
        <PluginResourceModal
          pluginName={pluginName}
          url={previewUrl}
          dir={dir}
          fetchImpl={fetchImpl}
          onClose={() => setPreviewUrl(null)}
        />
      )}
    </section>
  );
}
