export interface QuickKeyItem {
  key: string;
  label: string;
}

export const QUICK_KEY_ITEMS: readonly QuickKeyItem[] = [
  { key: "alt+m", label: "Alt+M" },
  { key: "esc", label: "Esc" },
  { key: "ctrl+c", label: "Ctrl+C" },
  { key: "ctrl+o", label: "Ctrl+O" },
  { key: "shift+tab", label: "Shift+Tab" },
  { key: "ctrl+u", label: "Ctrl+U" },
] as const;

export type PaneKeyPayload =
  | { action: "steer" }
  | { action: "key"; key: string };

export type PaneKeyResult =
  | { kind: "ok"; paneId: string; key: string; engine?: string }
  | { kind: "skipped"; paneId: string; message?: string }
  | { kind: "error"; paneId: string; error: string; network?: boolean };

export async function postPortalPaneKey(
  paneId: string,
  payload: PaneKeyPayload,
  fetchImpl: typeof fetch = fetch,
): Promise<PaneKeyResult> {
  try {
    const r = await fetchImpl("/_portal/api/pane/keys", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ pane_id: paneId, ...payload }),
    });
    const j = (await r.json().catch(() => ({}))) as {
      error?: string;
      skipped?: boolean;
      message?: string;
      engine?: string;
      key?: string;
    };
    if (!r.ok) {
      return {
        kind: "error",
        paneId,
        error: j.error || "",
      };
    }
    if (j.skipped) {
      return {
        kind: "skipped",
        paneId,
        message: j.message,
      };
    }
    return {
      kind: "ok",
      paneId,
      key: j.key || (payload.action === "key" ? payload.key : "steer"),
      engine: j.engine,
    };
  } catch (err) {
    return {
      kind: "error",
      paneId,
      error: err instanceof Error ? err.message : String(err),
      network: true,
    };
  }
}
