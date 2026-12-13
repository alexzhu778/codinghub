import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { SettingsProvider } from "../../lib/settings.ts";
import { postPortalPaneKey, QUICK_KEY_ITEMS } from "./api.ts";
import { QuickKeysBar } from "./QuickKeysBar.tsx";

describe("QuickKeysBar & postPortalPaneKey", () => {
  test("QUICK_KEY_ITEMS exposes exact 6 terminal shortcuts", () => {
    expect(QUICK_KEY_ITEMS.map((i) => i.key)).toEqual([
      "alt+m",
      "esc",
      "ctrl+c",
      "ctrl+o",
      "shift+tab",
      "ctrl+u",
    ]);
  });

  test("renders ONLY in terminal view and returns empty markup in chat view", () => {
    const prevNav = globalThis.navigator;
    if (!prevNav?.languages) {
      Object.defineProperty(globalThis, "navigator", {
        value: { language: "en-US", languages: ["en-US"] },
        configurable: true,
      });
    }
    try {
      const chatHtml = renderToStaticMarkup(
        <SettingsProvider>
          <QuickKeysBar paneId="t42" view="chat" locked={false} />
        </SettingsProvider>,
      );
      expect(chatHtml).toBe("");

      const termHtml = renderToStaticMarkup(
        <SettingsProvider>
          <QuickKeysBar paneId="t42" view="terminal" locked={false} />
        </SettingsProvider>,
      );
      expect(termHtml).toContain('data-ch-quick-keys="1"');
      expect(termHtml).toContain('data-pane-id="t42"');
      expect(termHtml).not.toContain('aria-disabled="true"');

      const lockedHtml = renderToStaticMarkup(
        <SettingsProvider>
          <QuickKeysBar paneId="t42" view="terminal" locked={true} />
        </SettingsProvider>,
      );
      expect(lockedHtml).toContain('aria-disabled="true"');
    } finally {
      if (!prevNav?.languages) {
        Object.defineProperty(globalThis, "navigator", {
          value: prevNav,
          configurable: true,
        });
      }
    }
  });

  test("postPortalPaneKey handles ok, skipped, HTTP error, and network error", async () => {
    let lastBody = "";
    const okFetch = (async (_url: string | URL | Request, init?: RequestInit) => {
      lastBody = String(init?.body ?? "");
      return new Response(JSON.stringify({ key: "esc", engine: "codex" }), { status: 200 });
    }) as unknown as typeof fetch;
    const rOk = await postPortalPaneKey("t9", { action: "steer" }, okFetch);
    expect(JSON.parse(lastBody)).toEqual({ pane_id: "t9", action: "steer" });
    expect(rOk).toEqual({ kind: "ok", paneId: "t9", key: "esc", engine: "codex" });

    const skipFetch = (async () =>
      new Response(JSON.stringify({ skipped: true, message: "already idle" }), { status: 200 })) as unknown as typeof fetch;
    const rSkip = await postPortalPaneKey("t9", { action: "key", key: "ctrl+c" }, skipFetch);
    expect(rSkip).toEqual({ kind: "skipped", paneId: "t9", message: "already idle" });

    const errFetch = (async () =>
      new Response(JSON.stringify({ error: "pane not found" }), { status: 404 })) as unknown as typeof fetch;
    const rErr = await postPortalPaneKey("t9", { action: "steer" }, errFetch);
    expect(rErr).toEqual({ kind: "error", paneId: "t9", error: "pane not found" });

    const netFetch = (async () => {
      throw new Error("connection reset");
    }) as unknown as typeof fetch;
    const rNet = await postPortalPaneKey("t9", { action: "steer" }, netFetch);
    expect(rNet).toEqual({ kind: "error", paneId: "t9", error: "connection reset", network: true });
  });
});
