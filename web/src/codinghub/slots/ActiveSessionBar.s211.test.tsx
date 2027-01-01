import { afterEach, beforeEach, describe, expect, it, mock } from "bun:test";
import { act, type ReactNode } from "react";
import { readFileSync } from "node:fs";
import type { HerdrTab, PaneInfo, SessionSnapshot, WorkspaceInfo } from "../../../shared/protocol.ts";
import { AppLayoutContext, MachineContext } from "../../lib/machineContext.tsx";
import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { HIDE_UPSTREAM } from "../config.ts";
import { PluginSeatRow } from "../sidebar/CodingHubSidebar.tsx";
import { resolveManagedSessionDot } from "../sidebar/logic.ts";
import { PluginChatSelectionContext } from "../sidebar/PluginChatView.tsx";
import { SessionRow } from "../sidebar/SessionRow.tsx";
import type { CodingHubWorkspace, PluginChatFeedInfo, PluginChatSeat, SelectedPluginSeat } from "../sidebar/types.ts";
import { CodingHubStatusProvider } from "../status/context.tsx";
import {
  ActiveSessionBar,
  resolveActiveSessionStatus,
  resolveSessionDisplayName,
  stripRandomSuffix,
  TopbarTabSlot,
} from "./ActiveSessionBar.tsx";

// Fix 1: REAL WorkspaceInfo shape (no fake `dir` field, no cast to smuggle `dir`).
const ws: WorkspaceInfo = {
  workspace_id: "ws-1",
  label: "proj",
  active_tab_id: "tab-1",
  agent_status: "idle",
  focused: true,
  number: 1,
  tab_count: 2,
  pane_count: 2,
};

const makePane = (id: string, tabId: string, label: string, agent: string | null = "claude", extra: Record<string, unknown> = {}): PaneInfo =>
  ({
    pane_id: id,
    terminal_id: id,
    workspace_id: "ws-1",
    tab_id: tabId,
    label,
    title: label,
    cwd: "/repo/proj",
    agent,
    display_agent: agent,
    focused: true,
    ...extra,
  }) as unknown as PaneInfo;

const makeTab = (id: string, label: string): HerdrTab =>
  ({ tab_id: id, workspace_id: "ws-1", label, number: 1, focused: true }) as unknown as HerdrTab;

const baseSnapshot: SessionSnapshot = {
  workspaces: [ws],
  tabs: [makeTab("tab-1", "leader-ra603b4"), makeTab("tab-2", "other-tab")],
  panes: [makePane("t1", "tab-1", "leader-ra603b4"), makePane("t2", "tab-2", "worker-1", "codex")],
  layouts: [],
} as unknown as SessionSnapshot;

const singleTabSnapshot: SessionSnapshot = {
  workspaces: [{ ...ws, tab_count: 1, pane_count: 1 }],
  tabs: [makeTab("tab-1", "leader-ra603b4")],
  panes: [makePane("t1", "tab-1", "leader-ra603b4")],
  layouts: [],
} as unknown as SessionSnapshot;

const chMember = {
  name: "real-member-leader",
  position: "leader" as const,
  terminal: "t1",
  hcTerm: "t1",
  engine: "claude",
};

const chWorkspace: CodingHubWorkspace = {
  id: "ch-ws-1",
  name: "proj",
  kind: "project",
  dir: "/repo/proj",
  createdAt: 0,
  updatedAt: 0,
  members: [
    chMember,
    { name: "real-member-worker", position: "verifier", terminal: "t2", hcTerm: "t2", engine: "codex" },
  ],
} as unknown as CodingHubWorkspace;

const fakeJson = (payload: unknown, status = 200) =>
  new Response(JSON.stringify(payload), { status, headers: { "Content-Type": "application/json" } });

async function settle(): Promise<void> {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 25));
  });
}

describe("Stage 211-S3 ActiveSessionBar (I-623)", () => {
  const origFetch = globalThis.fetch;
  let pages: Page[] = [];
  let coreSeatStates: Record<string, unknown> = {};
  let overThresholds: Array<Record<string, unknown>> = [];
  let chWorkspaces: CodingHubWorkspace[] = [chWorkspace];
  let closeAttempts: Array<{ url: string; body: Record<string, unknown> }> = [];
  let dismissPosts: Array<{ projectRoot?: string; seat?: string }> = [];
  let closeStatus409First = false;
  let closeGate: (() => void) | null = null;
  let deferClose = false;

  beforeEach(() => {
    pages = [];
    coreSeatStates = {};
    overThresholds = [];
    chWorkspaces = [chWorkspace];
    closeAttempts = [];
    dismissPosts = [];
    closeStatus409First = false;
    closeGate = null;
    deferClose = false;
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_portal/api/workspaces")) {
        return fakeJson({ ok: true, workspaces: chWorkspaces });
      }
      if (url.includes("/_portal/api/seat-states")) {
        return fakeJson({ ok: true, baselineReady: true, seq: 1, byTerminal: coreSeatStates });
      }
      if (url.includes("/_init/api/alerts")) {
        return fakeJson({ overThresholds, alerts: [] });
      }
      if (url.includes("/_portal/api/rotate/active")) {
        return fakeJson({ active: [], locks: [], overThresholds });
      }
      if (url.includes("/_portal/api/mail/state")) {
        return fakeJson({ panes: {} });
      }
      if (url.includes("/_portal/api/decision/dismiss") && init?.method === "POST") {
        const body = typeof init.body === "string" ? (JSON.parse(init.body) as { projectRoot?: string; seat?: string }) : {};
        dismissPosts.push(body);
        return fakeJson({ ok: true });
      }
      if (url.includes("tab/close") && init?.method === "POST") {
        const body = typeof init.body === "string" ? (JSON.parse(init.body) as Record<string, unknown>) : {};
        closeAttempts.push({ url, body });
        if (deferClose) {
          await new Promise<void>((resolve) => { closeGate = resolve; });
        }
        if (closeStatus409First && closeAttempts.length === 1) {
          return fakeJson({ error: { code: "seat_active_confirm_required", message: "Active seat running" } }, 409);
        }
        return fakeJson({ ok: true });
      }
      return fakeJson({ ok: true });
    }) as typeof fetch;
  });

  const origHTMLElement = Object.getOwnPropertyDescriptor(globalThis, "HTMLElement");
  afterEach(async () => {
    for (let i = pages.length - 1; i >= 0; i--) await pages[i]!.close();
    pages = [];
    if (origHTMLElement) Object.defineProperty(globalThis, "HTMLElement", origHTMLElement);
    else delete (globalThis as { HTMLElement?: unknown }).HTMLElement;
    globalThis.fetch = origFetch;
  });

  async function renderBar(node: ReactNode, selectedSeat: SelectedPluginSeat | null = null): Promise<{ doc: Document; rerender: (next: ReactNode, nextSeat?: SelectedPluginSeat | null) => Promise<void> }> {
    const p = openPage("https://codinghub.example/");
    Object.defineProperty(globalThis, "HTMLElement", { value: p.window.HTMLElement, configurable: true, writable: true });
    p.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "en" }));
    pages.push(p);
    const wrap = (child: ReactNode, seat: SelectedPluginSeat | null) => (
      <SettingsProvider>
        <MachineContext.Provider value="local">
          <AppLayoutContext.Provider value={{ rename: true, split: false, move: false, arrange: false, worktrees: false }}>
            <CodingHubStatusProvider>
              <PluginChatSelectionContext.Provider value={{ selectedSeat: seat, selectSeat: () => {} }}>
                {child}
              </PluginChatSelectionContext.Provider>
            </CodingHubStatusProvider>
          </AppLayoutContext.Provider>
        </MachineContext.Provider>
      </SettingsProvider>
    );
    await p.render(wrap(node, selectedSeat));
    await settle();
    return {
      doc: p.window.document as unknown as Document,
      rerender: async (next: ReactNode, nextSeat: SelectedPluginSeat | null = selectedSeat) => {
        await p.render(wrap(next, nextSeat));
        await settle();
      },
    };
  }

  it("1. strips trailing -r<6hex> suffix and prefers seatName over fallback", () => {
    expect(stripRandomSuffix("leader-ra603b4")).toBe("leader");
    expect(stripRandomSuffix("supervisor")).toBe("supervisor");
    expect(stripRandomSuffix("claude-1")).toBe("claude-1");
    expect(resolveSessionDisplayName({ seatName: "leader-ra603b4", fallbackName: "fallback-1" })).toBe("leader");
    expect(resolveSessionDisplayName({ seatName: "", fallbackName: "worker-rA1B2c3" })).toBe("worker");
    expect(resolveSessionDisplayName({ seatName: null, fallbackName: "claude-1" })).toBe("claude-1");
  });

  it("2a. renders local seat with close button and no + button", async () => {
    const { doc } = await renderBar(<ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} seatName="leader-ra603b4" />);
    expect(doc.querySelector(".ch-topbar-chip-name")?.textContent).toBe("leader");
    expect(doc.querySelector("[data-chip-close]")).not.toBeNull();
    expect(doc.querySelector(".tab-strip-add")).toBeNull();
  });

  it("2b. renders normal terminal with gray dot and close button", async () => {
    const { doc } = await renderBar(<ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={makePane("t3", "tab-1", "bash", null)} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />);
    expect(doc.querySelector("[data-session-dot]")?.getAttribute("data-session-dot")).toBe("gray");
    expect(doc.querySelector("[data-chip-close]")).not.toBeNull();
  });

  it("2c. renders plugin seat with NO close button and full badges", async () => {
    const { doc } = await renderBar(<ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} pluginSeat={{ label: "ext-ra603b4", status: "online", needsAttention: true, needsDecision: true }} />);
    expect(doc.querySelector("[data-plugin-seat]")?.getAttribute("data-plugin-seat")).toBe("1");
    expect(doc.querySelector(".ch-topbar-chip-name")?.textContent).toBe("ext");
    expect(doc.querySelector("[data-chip-close]")).toBeNull();
    expect(doc.querySelector("[data-session-dot]")?.getAttribute("data-session-dot")).toBe("green");
    expect(doc.querySelector("[data-permission-badge]")).not.toBeNull();
    expect(doc.querySelector("[data-decision-badge]")).not.toBeNull();
  });

  it("3. matches sidebar status dot across working, blocked, idle, offline, error, unknown, and plugin seats (no checkmark)", async () => {
    for (const st of ["working", "blocked", "idle", "offline", "error", "mystery"]) {
      const entry = { state: st, errorDetail: st === "error" ? "boom" : null };
      expect(resolveActiveSessionStatus({ shellMode: false, coreEntry: entry })).toEqual(resolveManagedSessionDot(entry));
    }
    expect(resolveActiveSessionStatus({ shellMode: false, coreEntry: null, isPluginSeat: true, pluginStatus: "online" }).color).toBe("green");
    expect(resolveActiveSessionStatus({ shellMode: false, coreEntry: null, isPluginSeat: true, pluginStatus: "offline" }).color).toBe("gray");

    coreSeatStates = { t1: { state: "working" } };
    const { doc } = await renderBar(<ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />);
    const dot = doc.querySelector("[data-session-dot]");
    expect(dot?.getAttribute("data-session-dot")).toBe("green");
    expect(dot?.className).toBe("ch-sb-dot is-green");
    expect(doc.body.textContent).not.toContain("✓");
  });

  it("4. shows full red and yellow badges simultaneously with no +N collapsing and no + button", async () => {
    coreSeatStates = { t1: { state: "blocked", needsDecision: true, decisionQuestion: "Ship it?", decisionCount: 2 } };
    overThresholds = [{ address: "t1", ratio: 0.92 }];
    const { doc } = await renderBar(<ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />);
    expect(doc.querySelector("[data-permission-badge]")).not.toBeNull();
    expect(doc.querySelector("[data-decision-badge]")).not.toBeNull();
    expect(doc.querySelector("[data-over-threshold-badge]")).not.toBeNull();
    expect(doc.querySelector("[data-badge-overflow]")).toBeNull();
    expect(doc.querySelector(".tab-strip-add")).toBeNull();
  });

  it("5. split-pane renders only each half's own chip", async () => {
    const { doc } = await renderBar(
      <div>
        <div data-half="left"><ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} seatName="leader-r111aaa" /></div>
        <div data-half="right"><ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[1]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} seatName="worker-r222bbb" /></div>
      </div>,
    );
    expect(doc.querySelectorAll('[data-half="left"] [data-session-chip]').length).toBe(1);
    expect(doc.querySelector('[data-half="left"] .ch-topbar-chip-name')?.textContent).toBe("leader");
    expect(doc.querySelectorAll('[data-half="right"] [data-session-chip]').length).toBe(1);
    expect(doc.querySelector('[data-half="right"] .ch-topbar-chip-name')?.textContent).toBe("worker");
  });

  it("6. sidebar.css truncates chip name and prevents badge shrinking on narrow widths", () => {
    const css = readFileSync(new URL("../sidebar/sidebar.css", import.meta.url), "utf8");
    expect(css).toMatch(/\.ch-topbar-chip-name\s*\{[^}]*min-width:\s*0;[^}]*text-overflow:\s*ellipsis;/);
    expect(css).toMatch(/\.ch-topbar-badges\s*\{[^}]*flex-shrink:\s*0;/);
  });

  it("7a. handles rename command-palette request", async () => {
    const onRenameHandled = mock(() => {});
    const { doc } = await renderBar(
      <ActiveSessionBar
        snapshot={baseSnapshot}
        workspace={ws}
        selectedPane={baseSnapshot.panes[0]!}
        onSelectPane={() => {}}
        onNewTab={() => {}}
        onNewTerminal={async () => {}}
        renameRequest={{ machineId: "local", paneId: "t1", seq: 1 } as never}
        onRenameHandled={onRenameHandled}
      />,
    );
    expect(onRenameHandled).toHaveBeenCalled();
    expect(doc.querySelector("input.ch-topbar-rename")).not.toBeNull();
  });

  it("7b. handles close command-palette request and preserves 409 second-confirmation close flow", async () => {
    closeStatus409First = true;
    const onCloseHandled = mock(() => {});
    const { doc } = await renderBar(
      <ActiveSessionBar
        snapshot={baseSnapshot}
        workspace={ws}
        selectedPane={baseSnapshot.panes[0]!}
        onSelectPane={() => {}}
        onNewTab={() => {}}
        onNewTerminal={async () => {}}
        closeRequest={{ machineId: "local", paneId: "t1", seq: 1 } as never}
        onCloseHandled={onCloseHandled}
      />,
    );
    expect(onCloseHandled).toHaveBeenCalled();
    expect(closeAttempts.length).toBe(1);
    expect(closeAttempts[0]?.body.confirm_active_seat).toBeUndefined();
    const confirmBtn = Array.from(doc.querySelectorAll("button")).find((b) => /close anyway/i.test(b.textContent ?? ""));
    expect(confirmBtn).toBeDefined();
    await act(async () => { confirmBtn!.click(); });
    await settle();
    expect(closeAttempts.length).toBe(2);
    expect(closeAttempts[1]?.body.confirm_active_seat).toBe(true);
  });

  it("8. HIDE_UPSTREAM.tabStrip flag controls TopbarTabSlot (baseline TabStrip preserved when off)", async () => {
    expect(HIDE_UPSTREAM.tabStrip).toBe(true);
    const { doc } = await renderBar(<TopbarTabSlot snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />);
    expect(doc.querySelector("[data-active-session-bar]")).not.toBeNull();
  });

  // --- REWORK TDD TESTS (Fixes 1–8) ---

  it("Fix 1 & 3 (local): resolves real projectRoot via assignPanesToWorkspaces and sends member.name on dismiss", async () => {
    coreSeatStates = { t1: { state: "idle", needsDecision: true, decisionQuestion: "Approve PR?", decisionCount: 1 } };
    const { doc } = await renderBar(
      <ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />,
    );
    const dismissBtn = doc.querySelector("[data-decision-dismiss]") as HTMLButtonElement | null;
    expect(dismissBtn).not.toBeNull();
    await act(async () => { dismissBtn!.click(); });
    await settle();
    expect(dismissPosts.length).toBe(1);
    expect(dismissPosts[0]).toEqual({ projectRoot: "/repo/proj", seat: "real-member-leader" });
  });

  it("Fix 2 (local): sidebar SessionRow and topbar ActiveSessionBar share dismiss state and isolate identical decisions across seats", async () => {
    coreSeatStates = {
      t1: { state: "idle", needsDecision: true, decisionQuestion: "Same question", decisionCount: 1 },
      t2: { state: "idle", needsDecision: true, decisionQuestion: "Same question", decisionCount: 1 },
    };
    const { doc } = await renderBar(
      <div>
        <div data-side="1">
          <SessionRow
            pane={baseSnapshot.panes[0]!}
            workspace={chWorkspace}
            member={chMember as never}
            selected={true}
            specialState="none"
            onSelect={() => {}}
            onChanged={() => {}}
          />
        </div>
        <div data-top="1">
          <ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />
        </div>
        <div data-top-other="1">
          <ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[1]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />
        </div>
      </div>,
    );
    expect(doc.querySelector('[data-side="1"] [data-decision-badge]')).not.toBeNull();
    expect(doc.querySelector('[data-top="1"] [data-decision-badge]')).not.toBeNull();
    expect(doc.querySelector('[data-top-other="1"] [data-decision-badge]')).not.toBeNull();
    await act(async () => {
      (doc.querySelector('[data-top="1"] [data-decision-dismiss]') as HTMLButtonElement).click();
    });
    await settle();
    expect(doc.querySelector('[data-top="1"] [data-decision-badge]')).toBeNull();
    expect(doc.querySelector('[data-side="1"] [data-decision-badge]')).toBeNull();
    // Other seat with identical "1:Same question" MUST remain visible
    expect(doc.querySelector('[data-top-other="1"] [data-decision-badge]')).not.toBeNull();
  });

  it("Fix 2 & 3 (plugin): sidebar PluginSeatRow and topbar ActiveSessionBar share dismiss state and send resolvedPosition ?? seat.id", async () => {
    const pluginFeed = { name: "ext-chat", title: "Plugin", ready: true, connected: true, hint: "", seats: [] } as unknown as PluginChatFeedInfo;
    const seatObj = {
      id: "ext-architect-99",
      label: "Plugin Architect",
      position: "architect",
      status: "online",
      needsDecision: true,
      decisionQuestion: "Deploy v2?",
      decisionCount: 1,
      capabilities: { canSend: false },
    } as unknown as PluginChatSeat;
    const selectedSeat: SelectedPluginSeat = {
      pluginName: "ext-chat",
      feedTitle: "Plugin",
      feedReady: true,
      feedConnected: true,
      feedHint: "",
      seat: seatObj,
      dir: "/repo/ext-proj",
    };
    const { doc } = await renderBar(
      <div>
        <div data-side-plugin="1">
          <PluginSeatRow feed={pluginFeed} seat={seatObj} selected={true} dir="/repo/ext-proj" position="architect" onOpen={() => {}} />
        </div>
        <div data-top-plugin="1">
          <ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />
        </div>
      </div>,
      selectedSeat,
    );
    expect(doc.querySelector('[data-side-plugin="1"] [data-decision-badge]')).not.toBeNull();
    expect(doc.querySelector('[data-top-plugin="1"] [data-decision-badge]')).not.toBeNull();
    await act(async () => {
      (doc.querySelector('[data-top-plugin="1"] [data-decision-dismiss]') as HTMLButtonElement).click();
    });
    await settle();
    expect(doc.querySelector('[data-top-plugin="1"] [data-decision-badge]')).toBeNull();
    expect(doc.querySelector('[data-side-plugin="1"] [data-decision-badge]')).toBeNull();
    expect(dismissPosts[0]).toEqual({ projectRoot: "/repo/ext-proj", seat: "architect" });
  });

  it("Fix 4: opens upstream confirmation dialog before closing last tab or busy session", async () => {
    const { doc: lastDoc } = await renderBar(
      <ActiveSessionBar snapshot={singleTabSnapshot} workspace={singleTabSnapshot.workspaces[0]!} selectedPane={singleTabSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />,
    );
    await act(async () => { (lastDoc.querySelector("[data-chip-close]") as HTMLButtonElement).click(); });
    await settle();
    expect(closeAttempts.length).toBe(0);
    expect(lastDoc.body.textContent).toContain("It is the last tab of proj");

    const busySnap: SessionSnapshot = {
      ...baseSnapshot,
      panes: [makePane("t1", "tab-1", "leader-ra603b4", "claude", { agent_status: "working" }), baseSnapshot.panes[1]!],
    } as unknown as SessionSnapshot;
    const { doc: busyDoc } = await renderBar(
      <ActiveSessionBar snapshot={busySnap} workspace={ws} selectedPane={busySnap.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />,
    );
    await act(async () => { (busyDoc.querySelector("[data-chip-close]") as HTMLButtonElement).click(); });
    await settle();
    expect(closeAttempts.length).toBe(0);
    expect(busyDoc.body.textContent).toContain("An agent in it is still at work, and stops with the tab.");
  });

  it("Fix 5: guards duplicate close clicks and does not yank user away if selection changed while close is in flight", async () => {
    deferClose = true;
    const onSelectPane = mock(() => {});
    const { doc, rerender } = await renderBar(
      <ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={onSelectPane} onNewTab={() => {}} onNewTerminal={async () => {}} />,
    );
    const closeBtn = doc.querySelector("[data-chip-close]") as HTMLButtonElement;
    await act(async () => {
      closeBtn.click();
      closeBtn.click();
    });
    expect(closeAttempts.length).toBe(1);
    // User switches to pane t2 while t1 close is still in flight
    await rerender(
      <ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[1]!} onSelectPane={onSelectPane} onNewTab={() => {}} onNewTerminal={async () => {}} />,
    );
    await act(async () => { closeGate?.(); });
    await settle();
    expect(onSelectPane).not.toHaveBeenCalled();
  });

  it("Fix 6: plugin seat excludes paneActions, hides menu button when empty, and reports error on rename/close requests", async () => {
    const paneActions = mock(() => [{ id: "local-split", label: "Split", icon: (() => null) as never, run: () => {} }]);
    const { doc } = await renderBar(
      <ActiveSessionBar
        snapshot={baseSnapshot}
        workspace={ws}
        selectedPane={baseSnapshot.panes[0]!}
        onSelectPane={() => {}}
        onNewTab={() => {}}
        onNewTerminal={async () => {}}
        paneActions={paneActions}
        pluginSeat={{ label: "ext-1", status: "online" }}
        renameRequest={{ machineId: "local", paneId: "t1", seq: 1 } as never}
      />,
    );
    expect(paneActions).not.toHaveBeenCalled();
    expect(doc.querySelector("[data-chip-menu]")).toBeNull();
    expect(doc.querySelector('[role="alert"]')?.textContent).toMatch(/plugin/i);
    expect(doc.querySelector("input.ch-topbar-rename")).toBeNull();
  });

  it("Fix 7: clears editing, menuAnchor, confirm, and error when switching sessions", async () => {
    const { doc, rerender } = await renderBar(
      <ActiveSessionBar
        snapshot={baseSnapshot}
        workspace={ws}
        selectedPane={baseSnapshot.panes[0]!}
        onSelectPane={() => {}}
        onNewTab={() => {}}
        onNewTerminal={async () => {}}
        renameRequest={{ machineId: "local", paneId: "t1", seq: 1 } as never}
      />,
    );
    expect(doc.querySelector("input.ch-topbar-rename")).not.toBeNull();
    await rerender(
      <ActiveSessionBar
        snapshot={baseSnapshot}
        workspace={ws}
        selectedPane={baseSnapshot.panes[1]!}
        onSelectPane={() => {}}
        onNewTab={() => {}}
        onNewTerminal={async () => {}}
      />,
    );
    expect(doc.querySelector("input.ch-topbar-rename")).toBeNull();
  });

  it("Fix 8: App.tsx hides both mobile tab-sheet buttons when HIDE_UPSTREAM.tabStrip is true", () => {
    const appSource = readFileSync(new URL("../../App.tsx", import.meta.url), "utf8");
    expect(appSource).toContain("phoneTabRow && !HIDE_UPSTREAM.tabStrip && <button");
    expect(appSource).toContain("tabsInHeader && !HIDE_UPSTREAM.tabStrip && selectedWorkspace && !guideShown && <button");
  });

  // --- C2043 ROUND-2 TDD TESTS (5 Must-Fix Items) ---

  it("C2043-#1: both sidebar SessionRow and topbar ActiveSessionBar render original gauge SVG (2 path + 1 circle) for over-threshold", async () => {
    overThresholds = [{ address: "t1", ratio: 0.92 }];
    const { doc } = await renderBar(<div><div data-side-svg="1"><SessionRow pane={baseSnapshot.panes[0]!} workspace={chWorkspace} member={chMember as never} selected={true} specialState="none" onSelect={() => {}} onChanged={() => {}} /></div><div data-top-svg="1"><ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} /></div></div>);
    for (const sel of ['[data-side-svg="1"]', '[data-top-svg="1"]']) {
      const badge = doc.querySelector(`${sel} [data-over-threshold-badge]`), svg = badge?.querySelector("svg");
      expect(badge).not.toBeNull(); expect(badge?.textContent).not.toBe("!"); expect(svg).not.toBeNull();
      expect(svg?.querySelectorAll("path").length).toBe(2); expect(svg?.querySelectorAll("circle").length).toBe(1);
    }
  });

  it("C2043-#2: topbar renders revive_failed and reviving via resolveSpecialSeatState with alerts and matches overThreshold by member.name", async () => {
    overThresholds = [{ dir: "/repo/proj", role: "real-member-leader", ratio: 0.95 }];
    const orig = globalThis.fetch;
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      return url.includes("/_init/api/alerts") ? fakeJson({ alerts: [{ dir: "/repo/proj", role: "real-member-leader", event: "revive_failed" }] }) : orig(input, init);
    }) as typeof fetch;
    const { doc } = await renderBar(<ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />);
    expect(doc.querySelector('[data-topbar-badges] .ch-sb-badge.is-err')).not.toBeNull();
    expect(doc.querySelector('[data-topbar-badges] [data-over-threshold-badge]')).not.toBeNull();
  });

  it("C2043-#3: topbar plugin seat lamp and badges live-refresh from fresh plugin-chat-feeds", async () => {
    let feedPhase = 0; const orig = globalThis.fetch;
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_portal/api/plugins/chat-feeds")) return fakeJson({ feeds: [{ name: "ext-chat", title: "Plugin", ready: true, connected: true, hint: "", seats: [{ id: "ext-live-1", label: "Plugin Live", position: "architect", status: feedPhase === 0 ? "online" : "offline", needsAttention: feedPhase > 0, needsDecision: feedPhase > 0, decisionQuestion: feedPhase > 0 ? "New approval?" : null, decisionCount: feedPhase > 0 ? 2 : 0, capabilities: { canSend: false } }] }] });
      return orig(input, init);
    }) as typeof fetch;
    const selectedSeat: SelectedPluginSeat = { pluginName: "ext-chat", feedTitle: "Plugin", feedReady: true, feedConnected: true, feedHint: "", dir: "/repo/ext-proj", seat: { id: "ext-live-1", label: "Plugin Live", position: "architect", status: "online", needsAttention: false, needsDecision: false, capabilities: { canSend: false } } as unknown as PluginChatSeat };
    const { doc } = await renderBar(<ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />, selectedSeat);
    expect(doc.querySelector("[data-session-dot]")?.getAttribute("data-session-dot")).toBe("green");
    feedPhase = 1;
    const { refreshSharedPluginFeeds } = await import("./activeSessionBadges.ts") as { refreshSharedPluginFeeds?: () => Promise<void> };
    if (refreshSharedPluginFeeds) await act(async () => { await refreshSharedPluginFeeds(); });
    await settle();
    expect(doc.querySelector("[data-session-dot]")?.getAttribute("data-session-dot")).toBe("gray");
    expect(doc.querySelector("[data-permission-badge]")).not.toBeNull(); expect(doc.querySelector("[data-decision-badge]")).not.toBeNull();
  });

  it("C2043-#4: shared workspace store retries after initial failure and deduplicates polling loops", async () => {
    let wsCalls = 0; const orig = globalThis.fetch;
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_portal/api/workspaces")) { wsCalls++; return wsCalls === 1 ? fakeJson({ ok: false }, 500) : fakeJson({ ok: true, workspaces: [chWorkspace] }); }
      return orig(input, init);
    }) as typeof fetch;
    const mod = await import("./activeSessionBadges.ts") as { refreshSharedWorkspaces?: () => Promise<void>; resetSharedStoresForTest?: () => void };
    mod.resetSharedStoresForTest?.();
    const { doc } = await renderBar(<div><ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} /><ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[1]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} /></div>);
    expect(wsCalls).toBe(1);
    if (mod.refreshSharedWorkspaces) await act(async () => { await mod.refreshSharedWorkspaces?.(); });
    await settle();
    expect(wsCalls).toBe(2); expect(doc.querySelector(".ch-topbar-chip-name")?.textContent).toBe("real-member-leader");
  });

  it("C2043-#5: plugin dismiss uses resolvePluginSeatPosition(seat, member?.position) and local display name prioritizes member?.name", async () => {
    coreSeatStates = { t1: { state: "idle" } };
    const { doc: localDoc } = await renderBar(<ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />);
    expect(localDoc.querySelector(".ch-topbar-chip-name")?.textContent).toBe("real-member-leader");
    const selectedSeat: SelectedPluginSeat = { pluginName: "ext-chat", feedTitle: "Plugin", feedReady: true, feedConnected: true, feedHint: "", dir: "/repo/proj", seat: { id: "ext-architect-99", label: "Plugin Architect", position: "architect", status: "online", needsDecision: true, decisionQuestion: "Go?", decisionCount: 1, capabilities: { canSend: false } } as unknown as PluginChatSeat };
    const { doc: pluginDoc } = await renderBar(<ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} />, selectedSeat);
    await act(async () => { (pluginDoc.querySelector("[data-decision-dismiss]") as HTMLButtonElement).click(); });
    await settle();
    expect(dismissPosts[0]).toEqual({ projectRoot: "/repo/proj", seat: "architect" });
  });

  it("C2050-#1: sidebar.css keeps .ch-topbar-session-bar flex: 0 0 auto matching .tab-strip and only stretches inside .header-tabs", () => {
    const css = readFileSync(new URL("../sidebar/sidebar.css", import.meta.url), "utf8");
    const baseRule = css.match(/\.ch-topbar-session-bar\s*\{([^}]*)\}/), headerRule = css.match(/\.header-tabs\s+\.ch-topbar-session-bar\s*\{([^}]*)\}/);
    expect(baseRule).not.toBeNull(); expect(baseRule![1]).toMatch(/flex:\s*0\s+0\s+auto/); expect(baseRule![1]).toMatch(/border-bottom:/); expect(baseRule![1]).toMatch(/padding:/); expect(baseRule![1]).toMatch(/min-height:\s*var\(--control-h\)/);
    expect(headerRule).not.toBeNull(); expect(headerRule![1]).toMatch(/flex:\s*1\s+1\s+auto/); expect(headerRule![1]).toMatch(/border-bottom:\s*0/);
  });

  it("C2050-#2: App.tsx strips random suffix on the mobile header context name", () => {
    const appSrc = readFileSync(new URL("../../App.tsx", import.meta.url), "utf8");
    expect(appSrc).toMatch(/import\s*\{[^}]*\bstripRandomSuffix\b[^}]*\}\s*from\s*["']\.\/codinghub\/slots\/ActiveSessionBar\.tsx["']/);
    expect(appSrc).toMatch(/className="context-title-text"[^\n]*\{stripRandomSuffix\(selectedTitle(?:\s*\?\?\s*"")?\)\}<\/span>/);
  });

  it("C2050-#3: plugin seat iconSvg uses prefixSvgIds matching sidebar and invalid iconSvg falls back to agent/Cloud icon", async () => {
    const defsSvg = '<svg viewBox="0 0 16 16"><defs><linearGradient id="g1"><stop offset="0%"/></linearGradient></defs><rect width="16" height="16" fill="url(#g1)"/></svg>';
    const { doc: validDoc } = await renderBar(<ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} pluginSeat={{ id: "ext-1", label: "Plugin One", status: "online", iconSvg: defsSvg }} />);
    const iconSpan = validDoc.querySelector('.ch-topbar-chip-icon [data-plugin-seat-icon="1"]'), grad = iconSpan?.querySelector("linearGradient"), rect = iconSpan?.querySelector("rect"), prefixedId = grad?.getAttribute("id") ?? "";
    expect(iconSpan).not.toBeNull(); expect(grad).not.toBeNull(); expect(prefixedId).not.toBe("g1"); expect(prefixedId.endsWith("g1")).toBe(true); expect(rect?.getAttribute("fill")).toBe(`url(#${prefixedId})`);
    const unsafeSvg = '<svg viewBox="0 0 16 16"><script>alert(1)</script><circle cx="8" cy="8" r="6"/></svg>';
    const { doc: unsafeDoc } = await renderBar(<ActiveSessionBar snapshot={baseSnapshot} workspace={ws} selectedPane={baseSnapshot.panes[0]!} onSelectPane={() => {}} onNewTab={() => {}} onNewTerminal={async () => {}} pluginSeat={{ id: "ext-2", label: "Plugin Two", status: "online", agent: "gemini", iconSvg: unsafeSvg }} />);
    expect(unsafeDoc.querySelector('.ch-topbar-chip-icon [data-plugin-seat-icon="1"]')).toBeNull(); expect(unsafeDoc.querySelector(".ch-topbar-chip-icon script")).toBeNull(); expect(unsafeDoc.querySelector(".ch-topbar-chip-icon svg")).not.toBeNull();
  });
});
