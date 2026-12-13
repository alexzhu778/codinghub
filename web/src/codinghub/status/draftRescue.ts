import { paneStorageId } from "../../../shared/machines.ts";
import { composerDraftKey, composerDrafts } from "../../lib/composerDraft.ts";
import { readTerminalDraft, writeTerminalDraft } from "../../lib/terminalDraft.ts";

const rescuedDraftSigByTerm = new Map<string, string>();

export interface DraftRescueDeps {
  machineId?: string;
  readTerminal?: (owner: string) => string;
  writeTerminal?: (owner: string, text: string) => void;
  readComposer?: (key: string) => string;
  appendComposer?: (key: string, nextText: string) => void;
  sendCtrlU?: (paneId: string) => void;
}

export function hasRescuedDraft(paneId: string): boolean {
  return rescuedDraftSigByTerm.has(paneId);
}

export function clearRescuedDraft(paneId: string): void {
  rescuedDraftSigByTerm.delete(paneId);
}

export function clearAllRescuedDrafts(): void {
  rescuedDraftSigByTerm.clear();
}

/**
 * Rescue unsent terminal draft into the chat composer using upstream draft APIs
 * (terminalDraft.ts + composerDraft.ts, zero raw localStorage key scraping).
 * Equivalent to portal.html rescueTerminalDraftToComposer (L1400-1464):
 * - Deduplicates per paneId until unlocked
 * - Appends with \n\n without overwriting existing composer draft
 * - Clears terminal draft and fires a single ctrl+u to /_portal/api/pane/keys
 */
export function rescueTerminalDraftToComposer(
  paneId: string,
  deps: DraftRescueDeps = {},
): boolean {
  if (!paneId) return false;
  try {
    const owner = paneStorageId(deps.machineId ?? "local", paneId);
    const readTerm = deps.readTerminal ?? readTerminalDraft;
    const writeTerm = deps.writeTerminal ?? writeTerminalDraft;
    const raw = readTerm(owner);
    const draftText = typeof raw === "string" ? raw.trim() : "";
    if (!draftText) return false;

    if (rescuedDraftSigByTerm.get(paneId) === draftText) return false;
    rescuedDraftSigByTerm.set(paneId, draftText);

    const compKey = composerDraftKey(owner);
    const existing = deps.readComposer
      ? deps.readComposer(compKey)
      : composerDrafts.read(compKey).text;
    const merged = existing
      ? existing.includes(draftText)
        ? existing
        : `${existing}\n\n${draftText}`
      : draftText;

    if (deps.appendComposer) {
      deps.appendComposer(compKey, merged);
    } else {
      composerDrafts.set(compKey, merged, "append");
    }

    writeTerm(owner, "");

    if (deps.sendCtrlU) {
      deps.sendCtrlU(paneId);
    } else if (typeof fetch === "function") {
      fetch("/_portal/api/pane/keys", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ pane_id: paneId, action: "key", key: "ctrl+u" }),
      }).catch(() => {});
    }
    return true;
  } catch {
    return false;
  }
}
