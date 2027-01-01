import { afterEach, describe, expect, it } from "bun:test";
import { Window } from "happy-dom";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";

const win = new Window({ url: "http://127.0.0.1:7320/" });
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

import { TurnTime } from "../../components/TurnTime.tsx";
import { formatChatTimestamp } from "../../lib/chatTimestamp.ts";
import { translate } from "../../lib/i18n.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { normalizePluginChatMessage } from "./api.ts";
import { PluginSeatRow } from "./CodingHubSidebar.tsx";
import { toConversationTurn } from "./PluginChatView.tsx";
import type { PluginChatFeedInfo, PluginChatSeat } from "./types.ts";

let root: Root | null = null;
let container: HTMLDivElement | null = null;

afterEach(async () => {
  if (root) {
    await act(async () => { root!.unmount(); });
    root = null;
  }
  container?.remove();
  container = null;
});

function renderNode(node: React.ReactNode) {
  container = win.document.createElement("div") as unknown as HTMLDivElement;
  win.document.body.appendChild(container as unknown as Parameters<typeof win.document.body.appendChild>[0]);
  root = createRoot(container);
  return act(async () => { root!.render(node); });
}

describe("Stage 209 S3: approx timestamps & plugin seat metadata", () => {
  const ts = "2026-12-28T14:23:45.000Z";
  const nowMs = new Date("2026-12-28T15:00:00.000Z").getTime();
  const zhT = (key: string, params?: Record<string, string | number>) => translate("zh-CN", key, params);
  const enT = (key: string, params?: Record<string, string | number>) => translate("en", key, params);

  it("formats approx timestamps without seconds and with locale prefix", () => {
    const zh = formatChatTimestamp(ts, nowMs, "zh-CN", zhT, { withSeconds: true, approx: true });
    expect(zh).not.toBeNull();
    expect(zh!.label.startsWith("约 ")).toBe(true);
    expect(zh!.full.startsWith("约 ")).toBe(true);
    expect(zh!.label).not.toMatch(/:\d{2}:\d{2}/);
    expect(zh!.full).not.toMatch(/:\d{2}:\d{2}/);

    const en = formatChatTimestamp(ts, nowMs, "en-US", enT, { withSeconds: true, approx: true });
    expect(en).not.toBeNull();
    expect(en!.label.startsWith("~")).toBe(true);
    expect(en!.full.startsWith("~")).toBe(true);
    expect(en!.label).not.toMatch(/:\d{2}:\d{2}/);
    expect(en!.full).not.toMatch(/:\d{2}:\d{2}/);

    const ja = formatChatTimestamp(ts, nowMs, "ja-JP", enT, { approx: true });
    expect(ja!.label.startsWith("約 ")).toBe(true);
    const ko = formatChatTimestamp(ts, nowMs, "ko-KR", enT, { approx: true });
    expect(ko!.label.startsWith("약 ")).toBe(true);
  });

  it("keeps exact timestamp format unchanged when approx is absent or false", () => {
    const exactDefault = formatChatTimestamp(ts, nowMs, "en-US", enT, { withSeconds: true });
    const exactFalse = formatChatTimestamp(ts, nowMs, "en-US", enT, { withSeconds: true, approx: false });
    expect(exactDefault).toEqual(exactFalse);
    expect(exactDefault!.label).toMatch(/:\d{2}:\d{2}/);
    expect(exactDefault!.label.startsWith("~")).toBe(false);
    expect(exactDefault!.full).toMatch(/:\d{2}:\d{2}/);
  });

  it("TurnTime preserves full ISO dateTime when approx=true", async () => {
    await renderNode(
      <SettingsProvider>
        <TurnTime ts={ts} withSeconds approx />
      </SettingsProvider>,
    );
    const el = container!.querySelector("time.chat-time");
    expect(el).not.toBeNull();
    expect(el!.getAttribute("dateTime")).toBe(ts);
    expect(el!.textContent).not.toMatch(/:\d{2}:\d{2}/);
  });

  it("passes ts_approx through normalizePluginChatMessage and toConversationTurn", () => {
    const msgApprox = normalizePluginChatMessage({ id: "m1", role: "assistant", ts, text: "hi", ts_approx: true }, 0);
    expect(msgApprox?.ts_approx).toBe(true);
    expect(toConversationTurn(msgApprox!).ts_approx).toBe(true);

    const msgExact = normalizePluginChatMessage({ id: "m2", role: "assistant", ts, text: "hi", ts_approx: false }, 1);
    expect(msgExact?.ts_approx).toBeUndefined();
    expect(toConversationTurn(msgExact!).ts_approx).toBeUndefined();

    const msgMissing = normalizePluginChatMessage({ id: "m3", role: "user", ts, text: "yo" }, 2);
    expect(msgMissing?.ts_approx).toBeUndefined();
    expect(toConversationTurn(msgMissing!).ts_approx).toBeUndefined();
  });

  it("resolves agent icon and [position] from explicit plugin fields or roster fallback (no name-prefix guess)", async () => {
    const seat: PluginChatSeat = {
      id: "tab-42",
      label: "ext-supervisor 1",
      engine: "gemini",
      position: "supervisor",
      status: "online",
      capabilities: { canSend: true, canLoadOlder: false },
    };
    const feed: PluginChatFeedInfo = { name: "ext-plugin", title: "Plugin", hint: "", ready: true, connected: true, seats: [seat] };
    await renderNode(
      <SettingsProvider>
        <PluginSeatRow feed={feed} seat={seat} selected={false} onOpen={() => {}} />
      </SettingsProvider>,
    );
    expect(container!.querySelector(".ch-sb-plugin-seat-label")?.textContent).toBe("[supervisor] ext-supervisor 1");
    expect(container!.querySelector(".ch-sb-plugin-seat-icon")?.getAttribute("data-plugin-seat-icon")).toBe("agent");
    expect(container!.querySelector(".ch-sb-plugin-seat-icon")?.getAttribute("data-plugin-seat-agent")).toBe("gemini");
  });
});
