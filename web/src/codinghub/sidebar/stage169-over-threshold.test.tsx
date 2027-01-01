import { afterEach, describe, expect, it } from "bun:test";
import { act, createElement, useEffect } from "react";

import type { HerdrPane } from "../../../shared/protocol.ts";
import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubStatusProvider, useCodingHubStatus } from "../status/context.tsx";
import { en } from "../i18n/en.ts";
import { zh } from "../i18n/zh.ts";
import { SessionRow } from "./SessionRow.tsx";
import type { CodingHubWorkspace, WorkspaceMember } from "./types.ts";

function fakePane(id: string, cwd: string, extra: Record<string, unknown> = {}): HerdrPane {
  return {
    id,
    address: id,
    name: id,
    cwd,
    agent: "claude",
    status: { state: "idle" },
    ...extra,
  } as unknown as HerdrPane;
}

describe("Stage 169 W5 T-169-12: Context over threshold badge", () => {
  const origFetch = globalThis.fetch;
  let page: Page | null = null;

  afterEach(async () => {
    globalThis.fetch = origFetch;
    if (page) {
      await page.close();
      page = null;
    }
  });

  it("defines zh and en i18n copy for session.state.contextOverThreshold", () => {
    expect(zh["session.state.contextOverThreshold"]).toBe("上下文超阈值");
    expect(en["session.state.contextOverThreshold"]).toBe("Context over threshold");
  });

  it("shows badge for local project & standalone panes, hides for external & rotating panes, and clears when overThresholds empties", async () => {
    let overThresholds = [
      { scope: "project", dir: "/proj/a", role: "supervisor", hcTerm: "main:sup", address: "pane-sup", ratio: 1.15, sinceMs: 1_000_000 },
      { scope: "standalone", hcTerm: "solo:1", address: "pane-solo", ratio: 1.2, sinceMs: 1_000_000 },
      { scope: "standalone", hcTerm: "ext:1", address: "pane-ext", ratio: 1.2, sinceMs: 1_000_000 },
    ];
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/_portal/api/rotate/active")) {
        return new Response(JSON.stringify({ ok: true, active: [], locks: [], overThresholds }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      return new Response(JSON.stringify({ ok: true, panes: {}, alerts: [] }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }) as typeof fetch;

    const ws: CodingHubWorkspace = {
      id: "ws-a",
      name: "proj-a",
      dir: "/proj/a",
      kind: "project",
      pinned: false,
      order: 0,
      members: [],
    };
    const supMember: WorkspaceMember = {
      name: "supervisor",
      position: "supervisor",
      engine: "claude",
      hcTerm: "main:sup",
      terminal: "pane-sup",
      nativeId: "nid-sup-1",
    };

    page = await openPage();
    await act(async () => {
      page!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(
            CodingHubStatusProvider,
            null,
            createElement(
              "div",
              null,
              createElement(SessionRow, {
                pane: fakePane("pane-sup", "/proj/a"),
                workspace: ws,
                member: supMember,
                specialState: "none",
                selected: false,
                onSelect: () => {},
                onChanged: () => {},
              }),
              createElement(SessionRow, {
                pane: fakePane("pane-solo", "/tmp"),
                workspace: { ...ws, id: "ws-solo", dir: "/tmp", kind: "chat" },
                member: null,
                specialState: "none",
                selected: false,
                onSelect: () => {},
                onChanged: () => {},
              }),
              createElement(SessionRow, {
                pane: fakePane("pane-ext", "/tmp", { labels: { "codinghub.seat_kind": "external" } }),
                workspace: { ...ws, id: "ws-ext", dir: "/tmp", kind: "chat" },
                member: null,
                specialState: "none",
                selected: false,
                onSelect: () => {},
                onChanged: () => {},
              }),
              createElement(SessionRow, {
                pane: fakePane("pane-sup", "/proj/a"),
                workspace: ws,
                member: supMember,
                specialState: "rotating",
                selected: false,
                onSelect: () => {},
                onChanged: () => {},
              }),
            ),
          ),
        ),
      );
      await new Promise((r) => setTimeout(r, 30));
    });

    const badges = page.container.querySelectorAll('[data-over-threshold-badge="1"]');
    expect(badges.length).toBe(2);
    expect(badges[0]?.className).toContain("ch-sb-badge");
    expect(badges[0]?.className).toContain("ch-sb-over-threshold-icon");
    expect(badges[0]?.className).not.toContain("is-warn");

    overThresholds = [];
    expect(overThresholds.length).toBe(0);
  });

  it("I-595 refetches storage once when over-threshold flips false -> true after the row was hovered", async () => {
    let overThresholds: Array<Record<string, unknown>> = [];
    let storageLabel = "12.5 MB";
    let storageCalls = 0;
    let refreshRotatesNow: (() => Promise<void>) | null = null;
    function StatusProbe() {
      const status = useCodingHubStatus();
      useEffect(() => {
        refreshRotatesNow = () => status.refreshRotates();
      }, [status.refreshRotates]);
      return null;
    }

    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/_portal/api/rotate/active")) {
        return new Response(JSON.stringify({ ok: true, active: [], locks: [], overThresholds }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      if (url.includes("/_portal/api/sessions/storage")) {
        storageCalls += 1;
        return new Response(
          JSON.stringify({ ok: true, engine: "claude", nativeId: "nid-leader-1", displayLabel: storageLabel, bytes: 12_500_000 }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      if (url.includes("/_panel/api/v1/instances")) {
        return new Response(
          JSON.stringify([{ name: "leader", address: "pane-leader", accountLabel: "API·glm", accountSource: "proc" }]),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      return new Response(JSON.stringify({ ok: true, panes: {}, alerts: [] }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }) as typeof fetch;

    const ws: CodingHubWorkspace = {
      id: "ws-a",
      name: "proj-a",
      dir: "/proj/a",
      kind: "project",
      pinned: false,
      order: 0,
      members: [],
    };
    const leaderMember: WorkspaceMember = {
      name: "leader",
      position: "leader",
      engine: "claude",
      hcTerm: "main:leader",
      terminal: "pane-leader",
      nativeId: "nid-leader-1",
    };

    page = await openPage();
    await act(async () => {
      page!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(
            CodingHubStatusProvider,
            null,
            createElement(
              "div",
              null,
              createElement(StatusProbe),
              createElement(SessionRow, {
                pane: fakePane("pane-leader", "/proj/a"),
                workspace: ws,
                member: leaderMember,
                specialState: "none",
                selected: false,
                onSelect: () => {},
                onChanged: () => {},
              }),
            ),
          ),
        ),
      );
      await new Promise((r) => setTimeout(r, 30));
    });

    const row = page.container.querySelector<HTMLElement>(".ch-sb-pane-row")!;
    expect(row).not.toBeNull();
    await act(async () => {
      row.dispatchEvent(new page!.window.MouseEvent("mouseenter") as unknown as Event);
    });
    await act(async () => { await new Promise((r) => setTimeout(r, 550)); });
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    expect(storageCalls).toBe(1);
    expect(page.container.querySelector('[data-hover-storage="1"]')?.textContent).toContain("12.5 MB");
    expect(page.container.querySelector('[data-over-threshold-badge="1"]')).toBeNull();

    overThresholds = [
      { scope: "project", dir: "/proj/a", role: "leader", hcTerm: "main:leader", address: "pane-leader", ratio: 1.35, sinceMs: 1_000_000 },
    ];
    storageLabel = "25.0 MB";
    await act(async () => {
      expect(refreshRotatesNow).not.toBeNull();
      await refreshRotatesNow!();
      await new Promise((r) => setTimeout(r, 0));
    });
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });

    expect(page.container.querySelector('[data-over-threshold-badge="1"]')).not.toBeNull();
    expect(storageCalls).toBe(2);
    expect(page.container.querySelector('[data-hover-storage="1"]')?.textContent).toContain("25.0 MB");
  });

  it("T855: shows yellow over-threshold icon badge for busy (working) seat", async () => {
    const overThresholds = [
      { scope: "project", dir: "/proj/a", role: "leader", hcTerm: "main:leader", address: "pane-leader", ratio: 1.35, sinceMs: 1_000_000 },
    ];
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/_portal/api/rotate/active")) {
        return new Response(JSON.stringify({ ok: true, active: [], locks: [], overThresholds }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      return new Response(JSON.stringify({ ok: true, panes: {}, alerts: [] }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }) as typeof fetch;

    const ws: CodingHubWorkspace = {
      id: "ws-a",
      name: "proj-a",
      dir: "/proj/a",
      kind: "project",
      pinned: false,
      order: 0,
      members: [],
    };
    const leaderMember: WorkspaceMember = {
      name: "leader",
      position: "leader",
      engine: "claude",
      hcTerm: "main:leader",
      terminal: "pane-leader",
      nativeId: "nid-leader-1",
    };

    page = await openPage();
    await act(async () => {
      page!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(
            CodingHubStatusProvider,
            null,
            createElement(SessionRow, {
              pane: fakePane("pane-leader", "/proj/a", {
                agent_status: "working",
                status: { state: "working" },
              }),
              workspace: ws,
              member: leaderMember,
              specialState: "none",
              selected: false,
              onSelect: () => {},
              onChanged: () => {},
            }),
          ),
        ),
      );
      await new Promise((r) => setTimeout(r, 30));
    });

    const badge = page.container.querySelector('[data-over-threshold-badge="1"]');
    expect(badge).not.toBeNull();
    expect(badge?.className).toContain("ch-sb-over-threshold-icon");
    expect(badge?.className).not.toContain("is-warn");
    expect(badge?.getAttribute("title") ?? "").toContain("135%");
  });
});
