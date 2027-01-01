import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import {
  CodingHubSidebarStatus,
  type SidebarStatusMachineLike,
  type SidebarStatusPaneLike,
} from "../slots/sidebar-status.tsx";
import { CodingHubStatusProvider } from "./context.tsx";
import {
  findFollowPaneId,
  matchSeatForPane,
  SEAT_FOLLOW_MAX_MS,
  SEAT_FOLLOW_POLL_MS,
} from "./seatFollow.ts";

function machineWithPanes(
  panes: readonly SidebarStatusPaneLike[],
): SidebarStatusMachineLike[] {
  return [{ id: "local", snapshot: { panes: [...panes] } }];
}

describe("Stage 209 S2 seatAutoFollow (C1998 / T899 / I-626)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  const originalFetch = globalThis.fetch;
  let page: Page;
  let workspacesPayload: unknown[] = [];

  const fakeResponse = (payload: unknown, status = 200) =>
    ({
      ok: status >= 200 && status < 300,
      status,
      json: async () => payload,
    }) as unknown as Response;

  beforeEach(() => {
    workspacesPayload = [];
    page = openPage("https://codinghub.example/");
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    for (const [key, value] of Object.entries({
      HTMLElement: page.window.HTMLElement,
      Event: page.window.Event,
      localStorage: page.window.localStorage,
      sessionStorage: page.window.sessionStorage,
      matchMedia: page.window.matchMedia.bind(page.window),
    })) {
      descriptors.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
      Object.defineProperty(globalThis, key, { configurable: true, value });
    }
    Object.assign(page.window, { setTimeout, clearTimeout });
    globalThis.fetch = (async (input: unknown) => {
      const url = String(
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.href
            : (input as { url?: string })?.url ?? "",
      );
      if (url.includes("/_portal/api/workspaces")) {
        return fakeResponse({ workspaces: workspacesPayload });
      }
      if (url.includes("/_portal/api/rotate/active")) {
        return fakeResponse({ active: [], locks: [] });
      }
      if (url.includes("/_portal/api/mail/state")) {
        return fakeResponse({ panes: {} });
      }
      if (url.includes("/_init/api/alerts")) {
        return fakeResponse({ alerts: [] });
      }
      return fakeResponse({}, 404);
    }) as unknown as typeof fetch;
  });

  afterEach(async () => {
    globalThis.fetch = originalFetch;
    await page.close();
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    descriptors.clear();
  });

  const renderProps = async (
    machines: SidebarStatusMachineLike[],
    selectedPaneId: string | null,
    autoSelected: boolean,
    onFocusRotateTarget: (paneId: string) => void,
  ) => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubStatusProvider, {
          children: createElement(CodingHubSidebarStatus, {
            machines,
            selectedMachineId: "local",
            selectedPaneId,
            autoSelected,
            onFocusRotateTarget,
          }),
        }),
      }),
    );
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30));
    });
  };

  it("(a) auto-follows new terminal after old terminal closes even with autoSelected=true fallback", async () => {
    const focused: string[] = [];
    workspacesPayload = [
      { dir: "/work/proj-a", members: [{ name: "leader", hcTerm: "old-a" }] },
    ];
    await renderProps(
      machineWithPanes([{ pane_id: "old-a", state: "live" }]),
      "old-a",
      false,
      (paneId) => focused.push(paneId),
    );
    // Simulate old terminal disappearing and App auto-selecting a fallback pane.
    workspacesPayload = [
      { dir: "/work/proj-a", members: [{ name: "leader", hcTerm: "new-a" }] },
    ];
    await renderProps(
      machineWithPanes([
        { pane_id: "fallback", state: "live" },
        { pane_id: "new-a", state: "live" },
      ]),
      "fallback",
      true,
      (paneId) => focused.push(paneId),
    );
    await act(async () => {
      await new Promise((r) => setTimeout(r, SEAT_FOLLOW_POLL_MS + 150));
    });
    expect(focused).toEqual(["new-a"]);
  });

  it("(b) manual user click cancels follow and never steals focus back", async () => {
    const focused: string[] = [];
    workspacesPayload = [
      { dir: "/work/proj-a", members: [{ name: "leader", hcTerm: "old-a" }] },
    ];
    await renderProps(
      machineWithPanes([
        { pane_id: "old-a", state: "live" },
        { pane_id: "shell-1", state: "live" },
      ]),
      "old-a",
      false,
      (paneId) => focused.push(paneId),
    );
    // Old pane disappears and user manually clicks another non-seat pane.
    workspacesPayload = [
      { dir: "/work/proj-a", members: [{ name: "leader", hcTerm: "new-a" }] },
    ];
    await renderProps(
      machineWithPanes([
        { pane_id: "shell-1", state: "live" },
        { pane_id: "new-a", state: "live" },
      ]),
      "shell-1",
      false,
      (paneId) => focused.push(paneId),
    );
    await act(async () => {
      await new Promise((r) => setTimeout(r, SEAT_FOLLOW_POLL_MS + 150));
    });
    expect(focused).toEqual([]);
  });

  it("(c) cross-project same seat name leader never jumps across projects", () => {
    const workspaces = [
      { dir: "/work/proj-a/", members: [{ name: "leader", hcTerm: "old-a" }] },
      { dir: "/work/proj-b", members: [{ name: "leader", hcTerm: "live-b" }] },
    ];
    const panes = [{ pane_id: "live-b", state: "live" }];
    const mem = matchSeatForPane(workspaces, "old-a", [{ pane_id: "old-a", state: "live" }]);
    expect(mem).toEqual({
      projectDir: "/work/proj-a",
      seatName: "leader",
      boundPaneId: "old-a",
    });
    expect(findFollowPaneId(workspaces, mem!, panes)).toBeNull();
  });

  it("(d) after missing poll expires past SEAT_FOLLOW_MAX_MS, late new terminal never hijacks focus", async () => {
    const origNow = Date.now;
    let fakeNow = origNow();
    Date.now = () => fakeNow;
    try {
      const focused: string[] = [];
      workspacesPayload = [
        { dir: "/work/proj-a", members: [{ name: "leader", hcTerm: "old-a" }] },
      ];
      await renderProps(
        machineWithPanes([{ pane_id: "old-a", state: "live" }]),
        "old-a",
        false,
        (paneId) => focused.push(paneId),
      );
      // Old terminal disappears with no replacement yet.
      await renderProps(
        machineWithPanes([{ pane_id: "fallback", state: "live" }]),
        "fallback",
        true,
        (paneId) => focused.push(paneId),
      );
      // Advance clock past SEAT_FOLLOW_MAX_MS before the first poll tick checks timeout.
      fakeNow += SEAT_FOLLOW_MAX_MS + SEAT_FOLLOW_POLL_MS;
      await act(async () => {
        await new Promise((r) => setTimeout(r, SEAT_FOLLOW_POLL_MS + 150));
      });
      expect(focused).toEqual([]);

      // Pane list refreshes and new terminal appears late — must NOT hijack focus.
      workspacesPayload = [
        { dir: "/work/proj-a", members: [{ name: "leader", hcTerm: "new-a" }] },
      ];
      await renderProps(
        machineWithPanes([
          { pane_id: "fallback", state: "live" },
          { pane_id: "new-a", state: "live" },
        ]),
        "fallback",
        true,
        (paneId) => focused.push(paneId),
      );
      await act(async () => {
        await new Promise((r) => setTimeout(r, SEAT_FOLLOW_POLL_MS + 150));
      });
      expect(focused).toEqual([]);
    } finally {
      Date.now = origNow;
    }
  });
});
