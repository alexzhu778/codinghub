import { afterEach, describe, expect, it } from "bun:test";
import { Window } from "happy-dom";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";

const win = new Window({ url: "http://127.0.0.1:7320/" });
const origGlobals = {
  window: globalThis.window,
  document: globalThis.document,
  navigator: globalThis.navigator,
  HTMLElement: globalThis.HTMLElement,
  SVGElement: globalThis.SVGElement,
  Node: globalThis.Node,
};
Object.assign(globalThis, {
  window: win,
  document: win.document,
  navigator: win.navigator,
  HTMLElement: win.HTMLElement,
  SVGElement: win.SVGElement,
  Node: win.Node,
  getComputedStyle: win.getComputedStyle.bind(win),
});
(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

import { SettingsProvider } from "../../lib/settings.ts";
import { PluginSeatRow } from "./CodingHubSidebar.tsx";
import type { PluginChatFeedInfo, PluginChatSeat } from "./types.ts";

let root: Root | null = null;
let container: HTMLDivElement | null = null;

afterEach(async () => {
  if (root) {
    await act(async () => {
      root!.unmount();
    });
    root = null;
  }
  container?.remove();
  container = null;
});

function renderRow(seat: PluginChatSeat, position?: string) {
  container = win.document.createElement("div") as unknown as HTMLDivElement;
  win.document.body.appendChild(container as unknown as Parameters<typeof win.document.body.appendChild>[0]);
  root = createRoot(container);
  const feed: PluginChatFeedInfo = { name: "ext-plugin", title: "Plugin", hint: "", ready: true, connected: true, seats: [seat] };
  return act(async () => {
    root!.render(
      <SettingsProvider>
        <PluginSeatRow
          feed={feed}
          seat={seat}
          selected={false}
          position={position}
          onOpen={() => {}}
        />
      </SettingsProvider>
    );
  });
}

describe("I-554 plugin seat icon and [position] prefix", () => {
  it("renders AgentMark and [position] tag from plugin-reported engine and position without iconSvg", async () => {
    for (const [id, expectedPos] of [
      ["ext-supervisor", "supervisor"],
      ["ext-architect", "architect"],
      ["ext-verifier", "verifier"],
    ] as const) {
      await renderRow({
        id,
        label: id,
        engine: "gemini",
        position: expectedPos,
        status: "online",
        capabilities: { canSend: true, canLoadOlder: false },
      });
      const label = container!.querySelector(".ch-sb-plugin-seat-label")?.textContent;
      expect(label).toBe(`[${expectedPos}] ${id}`);
      const iconWrap = container!.querySelector(".ch-sb-plugin-seat-icon");
      expect(iconWrap?.getAttribute("data-plugin-seat-icon")).toBe("agent");
      expect(iconWrap?.getAttribute("data-plugin-seat-agent")).toBe("gemini");
      await act(async () => { root!.unmount(); });
      root = null;
      container!.remove();
      container = null;
    }
  });

  it("prefers explicit seat.engine (e.g. claude) and explicit member position", async () => {
    await renderRow(
      {
        id: "helper-1",
        label: "helper-1",
        engine: "claude",
        status: "online",
        capabilities: { canSend: true, canLoadOlder: false },
      },
      "supervisor"
    );
    expect(container!.querySelector(".ch-sb-plugin-seat-label")?.textContent).toBe("[supervisor] helper-1");
    expect(container!.querySelector(".ch-sb-plugin-seat-icon")?.getAttribute("data-plugin-seat-agent")).toBe("claude");
  });

  it("keeps fallback window icon when no iconSvg or engine is reported", async () => {
    await renderRow({
      id: "custom-seat",
      label: "Custom",
      status: "idle",
      capabilities: { canSend: false, canLoadOlder: false },
    });
    expect(container!.querySelector(".ch-sb-plugin-seat-label")?.textContent).toBe("Custom");
    expect(container!.querySelector(".ch-sb-plugin-seat-icon")?.getAttribute("data-plugin-seat-icon")).toBe("fallback");
  });
});

// silence unused
void origGlobals;
