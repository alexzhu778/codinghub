import { afterEach, beforeEach, describe, expect, it, jest } from "bun:test";
import { Window } from "happy-dom";

import type { HerdrPane } from "../../../shared/protocol.ts";
import type { Page } from "../../lib/page.fixture.ts";
import { extractHerdrPaneId, formatShortLocalTime } from "./logic.ts";
import type { CodingHubWorkspace, WorkspaceMember } from "./types.ts";

// react-dom decides at load time whether a DOM exists (web/bunfig.toml 的 test-dom 预载
// 会在加载期垫一个 happy-dom 文档）；从仓库根以 `bun test web/src/...` 运行时该预载不生效，
// react-dom 在无 window 时加载会导致文本框 onChange 不跟随 input 事件（sidebar.test 既有两例失败）。
// 本文件总是先于 sidebar 在同一进程加载：此处先垫文档再动态加载 react-dom 链路，加载完成后移除，
// 与 test-dom 预载语义一致，且不影响 web/ 目录下带预载的正常运行方式。
const bootWindow = new Window();
Object.assign(globalThis, { window: bootWindow, document: bootWindow.document });
const { act, createElement } = await import("react");
const { openPage } = await import("../../lib/page.fixture.ts");
const { SettingsProvider } = await import("../../lib/settings.ts");
const { SessionRow } = await import("./SessionRow.tsx");
Reflect.deleteProperty(globalThis, "window");
Reflect.deleteProperty(globalThis, "document");
void bootWindow.happyDOM.close();

const LONG_NATIVE_ID = "1234567890abcdef-extra-long-native-id";
const TRUNCATED_NATIVE_ID = "1234567890ab…";

const WS: CodingHubWorkspace = {
  id: "ws-child",
  dir: "/tmp/demo/project/codinghub",
  name: "CodingHub",
  kind: "project",
  pinned: false,
  order: 1,
};

function fakePane(extra: Record<string, unknown> = {}): HerdrPane {
  return {
    pane_id: "p-leader-1",
    tab_id: "tab-p-leader-1",
    terminal_id: "term-xyz-9",
    workspace_id: "hw-1",
    focused: false,
    revision: 1,
    agent_status: "idle",
    cwd: WS.dir,
    foreground_cwd: WS.dir,
    agent: "claude",
    display_agent: "claude",
    title: "Leader title",
    label: "leader-term",
    agent_session: { agent: "claude", kind: "id", source: "test", value: LONG_NATIVE_ID },
    labels: ["codinghub.seat=leader", "agent_panel.managed=true"],
    fgPid: 4242,
    ...extra,
  } as unknown as HerdrPane;
}

const MEMBER = {
  name: "leader",
  position: "leader",
  hcTerm: "leader",
  terminal: "p-leader-1",
  nativeId: LONG_NATIVE_ID,
  seatAccount: { accountHome: "/tmp/demo/.claude-work", instanceDir: "/tmp/a" },
} as unknown as WorkspaceMember;

describe("CodingHub SessionRow session info (S6b / T564)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let instanceCalls = 0;
  let storageCalls = 0;
  let storageUrls: string[] = [];
  let storageMode: "ok" | "network" | "http" | "empty" = "ok";
  let storageLabel = "12.5 MB";
  let account: { label: string | null; source: string | null };

  const saveDescriptor = (key: string) => {
    if (!descriptors.has(key)) descriptors.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
  };

  const installFetchMock = () => {
    saveDescriptor("fetch");
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_panel/api/v1/instances")) {
        instanceCalls += 1;
        return {
          ok: true,
          status: 200,
          json: async () => [
            { name: "other", address: "p-other", accountLabel: "原生", accountSource: "proc" },
            {
              name: "leader",
              address: "p-leader-1",
              accountLabel: account.label,
              accountSource: account.source,
            },
          ],
        };
      }
      if (url.startsWith("/_portal/api/sessions/storage")) {
        storageCalls += 1;
        storageUrls.push(url);
        if (storageMode === "network") throw new Error("storage network failure");
        if (storageMode === "http") return { ok: false, status: 500, json: async () => ({ ok: false }) };
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            engine: "claude",
            nativeId: LONG_NATIVE_ID,
            displayLabel: storageMode === "empty" ? "" : storageLabel,
            bytes: 12_500_000,
            cached: false,
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;
  };

  beforeEach(() => {
    instanceCalls = 0;
    storageCalls = 0;
    storageUrls = [];
    storageMode = "ok";
    storageLabel = "12.5 MB";
    account = { label: "副本·work", source: "panel" };
    page = openPage("https://codinghub.example/");
    for (const [key, value] of Object.entries({
      HTMLElement: page.window.HTMLElement,
      Event: page.window.Event,
      localStorage: page.window.localStorage,
      sessionStorage: page.window.sessionStorage,
      matchMedia: page.window.matchMedia.bind(page.window),
    })) {
      saveDescriptor(key);
      Object.defineProperty(globalThis, key, { configurable: true, value });
    }
    Object.assign(page.window, { setTimeout, clearTimeout });
    installFetchMock();
  });

  afterEach(async () => {
    await page.close();
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    descriptors.clear();
  });

  const flush = async (rounds = 5) => {
    for (let i = 0; i < rounds; i += 1) {
      await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    }
  };

  const settle = async (rounds = 20) => {
    for (let i = 0; i < rounds; i += 1) {
      await act(async () => { await Promise.resolve(); });
    }
  };

  // 阶段 140 S2：SessionRow 弹窗经 CodingHubModal Portal 挂到 document.body，统一从 body 查询
  //（cast 回 lib.dom HTMLElement 以保留 querySelector 泛型返回类型）。
  const bodyEl = () => page.window.document.body as unknown as HTMLElement;

  const renderRow = async (pane: HerdrPane = fakePane(), member: WorkspaceMember | null = MEMBER) => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane,
          workspace: WS,
          member,
          specialState: "none",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();
  };

  const openInfoModal = async () => {
    const trigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { trigger.click(); });
    await flush();
    const infoBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')]
      .find((b) => b.textContent === "Session info")!;
    expect(infoBtn).not.toBeUndefined();
    await act(async () => { infoBtn.click(); });
    await flush();
  };

  it("info modal prefers S6a accountLabel (副本·work) and shows accountHome only as auxiliary row", async () => {
    await renderRow();
    await openInfoModal();

    const accountEl = bodyEl().querySelector('[data-session-account-label="1"]')!;
    expect(accountEl).not.toBeNull();
    expect(accountEl.textContent).toBe("副本·work");
    expect(accountEl.textContent).not.toContain("/tmp/demo/.claude-work");
    expect(bodyEl().querySelector('[data-session-account-source="panel"]')).not.toBeNull();

    const accountHomeEl = bodyEl().querySelector('[data-account-home="1"]')!;
    expect(accountHomeEl.textContent).toContain("Account home");
    expect(accountHomeEl.textContent).toContain("/tmp/demo/.claude-work");
  });

  it("info modal shows herdr terminal id with copy button, herdr labels and storage size", async () => {
    await renderRow();
    await openInfoModal();

    expect(bodyEl().querySelector('[data-herdr-pane-id="1"]')?.textContent).toBe("p-leader-1");
    expect(bodyEl().querySelector('[data-herdr-terminal-id="1"]')?.textContent).toBe("term-xyz-9");
    expect(bodyEl().querySelector('[data-herdr-term-name="1"]')?.textContent).toContain("leader-term");

    const labelsEl = bodyEl().querySelector('[data-herdr-labels="1"]')!;
    expect(labelsEl.textContent).toContain("codinghub.seat=leader");
    expect(labelsEl.textContent).toContain("agent_panel.managed=true");

    const storageEl = bodyEl().querySelector('[data-session-storage="1"]')!;
    expect(storageEl.textContent).toContain("12.5 MB");
    expect(storageUrls.length).toBe(1);
    expect(storageUrls[0]).toContain("/_portal/api/sessions/storage?");
    expect(storageUrls[0]).toContain(`engine=claude`);
    expect(storageUrls[0]).toContain(`nativeId=${LONG_NATIVE_ID}`);
    expect(storageUrls[0]).toContain("fgPid=4242");

    const copyBtn = bodyEl().querySelector<HTMLButtonElement>('[data-copy-herdr-term="1"]')!;
    expect(copyBtn).not.toBeNull();
    await act(async () => { copyBtn.click(); });
    await flush();
    expect(copyBtn.textContent).toBe("Copied");
  });

  it("hovering ~500ms shows summary card (engine/account/truncated id/storage/seat), mouseout hides it, and modal reuses the same fetch", async () => {
    account = { label: "API·glm", source: "proc" };
    await renderRow();

    const row = bodyEl().querySelector<HTMLElement>('[data-session-row="p-leader-1"]')!;
    expect(row).not.toBeNull();
    await act(async () => {
      row.dispatchEvent(new page.window.MouseEvent("mouseover", { bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(bodyEl().querySelector('[data-session-hover-card="1"]')).toBeNull();

    await act(async () => { await new Promise((r) => setTimeout(r, 550)); });
    await flush();

    const card = bodyEl().querySelector('[data-session-hover-card="1"]')!;
    expect(card).not.toBeNull();
    const cardText = card.textContent ?? "";
    expect(cardText).toContain("claude");
    expect(cardText).toContain("API·glm");
    expect(bodyEl().querySelector('[data-hover-native-id="1"]')?.textContent).toBe(TRUNCATED_NATIVE_ID);
    expect(cardText).not.toContain(LONG_NATIVE_ID);
    expect(bodyEl().querySelector('[data-hover-storage="1"]')?.textContent).toContain("12.5 MB");
    expect(cardText).toContain("leader · leader");
    expect(instanceCalls).toBe(1);
    expect(storageCalls).toBe(1);

    // Opening the info modal reuses the hover-lazy-fetched data instead of refetching.
    await openInfoModal();
    expect(instanceCalls).toBe(1);
    expect(storageCalls).toBe(1);
    expect(bodyEl().querySelector('[data-session-account-label="1"]')?.textContent).toBe("API·glm");
    expect(bodyEl().querySelector('[data-session-storage="1"]')?.textContent).toContain("12.5 MB");

    // Mouse leaving the row hides the card immediately.
    await act(async () => {
      row.dispatchEvent(new page.window.MouseEvent("mouseout", { bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(bodyEl().querySelector('[data-session-hover-card="1"]')).toBeNull();

    // Native mouseenter path shows the card again after ~500ms; mouseleave hides it.
    await act(async () => {
      row.dispatchEvent(new page.window.MouseEvent("mouseenter") as unknown as Event);
    });
    await act(async () => { await new Promise((r) => setTimeout(r, 550)); });
    await flush();
    expect(bodyEl().querySelector('[data-session-hover-card="1"]')).not.toBeNull();
    await act(async () => {
      row.dispatchEvent(new page.window.MouseEvent("mouseleave") as unknown as Event);
    });
    await flush();
    expect(bodyEl().querySelector('[data-session-hover-card="1"]')).toBeNull();
  });

  it("falls back to unknown account and dash labels when accountLabel is null and labels are empty", async () => {
    account = { label: null, source: "unknown" };
    const pane = fakePane({ labels: undefined, agent_session: undefined });
    await renderRow(pane);
    await openInfoModal();

    expect(bodyEl().querySelector('[data-session-account-label="1"]')?.textContent).toBe("Unknown account");
    expect(bodyEl().querySelector('[data-herdr-labels="1"]')?.textContent).toContain("—");
  });

  it("renders [subcli] <jobId> instead of non-member label for kind=subcli panes (I-278)", async () => {
    const subPane = fakePane({
      pane_id: "subcli1-20261211-abc",
      label: "subcli1-20261211-abc",
      parent_pane_id: "leader",
      labels: { kind: "subcli", job: "subcli1-20261211-abc", project: "codinghub" },
    });
    await renderRow(subPane, null);
    const titleEl = bodyEl().querySelector(".ch-sb-pane-title");
    expect(titleEl?.textContent).toBe("[subcli] subcli1-20261211-abc");
    expect(titleEl?.textContent).not.toContain("Non-member");
    expect(titleEl?.textContent).not.toContain("非团队成员");

    const subPaneArr = fakePane({
      pane_id: "subcli2-term",
      label: "subcli2-term",
      parent_pane_id: "leader",
      labels: ["kind=subcli", "job=subcli2-20261211-xyz"],
    });
    await renderRow(subPaneArr, null);
    expect(bodyEl().querySelector(".ch-sb-pane-title")?.textContent).toBe("[subcli] subcli2-20261211-xyz");
  });

  it("pane-id badge shows real t number, copies with feedback, and menu item mirrors it (I-318)", async () => {
    await renderRow(fakePane({ pane_id: "t209", terminal_id: "t209", tab_id: "tab-t209" }));
    const badge = bodyEl().querySelector<HTMLButtonElement>('[data-session-pane-id="t209"]')!;
    expect(badge).not.toBeNull();
    expect(badge.textContent).toBe("t209");
    expect(badge.disabled).toBe(false);
    await act(async () => { badge.click(); });
    await flush();
    expect(badge.textContent).toContain("t209");
    expect(badge.textContent).toMatch(/Copied|已复制/);

    const trigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { trigger.click(); });
    await flush();
    const menuItem = bodyEl().querySelector<HTMLButtonElement>('[data-session-pane-id-menu="1"]')!;
    expect(menuItem.textContent).toContain("Session ID");
    expect(menuItem.textContent).toContain("t209");
    expect(menuItem.disabled).toBe(false);
  });

  it("pane-id badge shows Unknown (never name/label) when pane_id is not a t number (I-318 / D-064)", async () => {
    // 默认 fakePane：pane_id=p-leader-1、label=leader-term、member.name=leader
    await renderRow();
    const badge = bodyEl().querySelector<HTMLButtonElement>(".ch-sb-pane-id-badge")!;
    expect(badge).not.toBeNull();
    expect(badge.textContent).toBe("Unknown");
    expect(badge.textContent).not.toContain("leader");
    expect(badge.textContent).not.toContain("p-leader-1");
    expect(badge.disabled).toBe(true);
    expect(badge.getAttribute("data-session-pane-id")).toBe("");

    const trigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { trigger.click(); });
    await flush();
    const menuItem = bodyEl().querySelector<HTMLButtonElement>('[data-session-pane-id-menu="1"]')!;
    expect(menuItem.textContent).toContain("Unknown");
    expect(menuItem.textContent).not.toContain("leader");
    expect(menuItem.disabled).toBe(true);

    expect(extractHerdrPaneId({ pane_id: "leader", label: "leader" })).toBeNull();
  });

  it("I-595 refetches storage every 300000 ms only after first hover and reuses cached result on re-hover", async () => {
    await renderRow();
    const row = bodyEl().querySelector<HTMLElement>('[data-session-row="p-leader-1"]')!;
    jest.useFakeTimers();
    try {
      // Unhovered row must not start the 5-minute refresh timer.
      await act(async () => { jest.advanceTimersByTime(300_000); });
      await settle();
      expect(storageCalls).toBe(0);

      await act(async () => {
        row.dispatchEvent(new page.window.MouseEvent("mouseover", { bubbles: true }) as unknown as Event);
      });
      await act(async () => { jest.advanceTimersByTime(550); });
      await settle();
      expect(storageCalls).toBe(1);
      expect(bodyEl().querySelector('[data-hover-storage="1"]')?.textContent).toContain("12.5 MB");

      storageLabel = "25.0 MB";
      await act(async () => { jest.advanceTimersByTime(300_000); });
      await settle();
      expect(storageCalls).toBe(2);
      expect(bodyEl().querySelector('[data-hover-storage="1"]')?.textContent).toContain("25.0 MB");

      // Re-hovering after leaving reuses the cached info instead of requesting again.
      await act(async () => {
        row.dispatchEvent(new page.window.MouseEvent("mouseout", { bubbles: true }) as unknown as Event);
      });
      await settle();
      expect(bodyEl().querySelector('[data-session-hover-card="1"]')).toBeNull();
      await act(async () => {
        row.dispatchEvent(new page.window.MouseEvent("mouseover", { bubbles: true }) as unknown as Event);
      });
      await act(async () => { jest.advanceTimersByTime(550); });
      await settle();
      expect(storageCalls).toBe(2);
      expect(bodyEl().querySelector('[data-hover-storage="1"]')?.textContent).toContain("25.0 MB");
    } finally {
      jest.useRealTimers();
    }
  });

  it("I-595 keeps the previous storage label when the 5-minute refresh fails", async () => {
    await renderRow();
    const row = bodyEl().querySelector<HTMLElement>('[data-session-row="p-leader-1"]')!;
    jest.useFakeTimers();
    try {
      await act(async () => {
        row.dispatchEvent(new page.window.MouseEvent("mouseover", { bubbles: true }) as unknown as Event);
      });
      await act(async () => { jest.advanceTimersByTime(550); });
      await settle();
      expect(storageCalls).toBe(1);
      expect(bodyEl().querySelector('[data-hover-storage="1"]')?.textContent).toContain("12.5 MB");

      for (const mode of ["network", "http", "empty"] as const) {
        storageMode = mode;
        await act(async () => { jest.advanceTimersByTime(300_000); });
        await settle();
        const storageEl = bodyEl().querySelector('[data-hover-storage="1"]');
        expect(storageEl?.textContent).toContain("12.5 MB");
        expect(storageEl?.textContent).not.toContain("—");
      }
      expect(storageCalls).toBe(4);
    } finally {
      jest.useRealTimers();
    }
  });

  it("short local time format is shared by history/trash (I-319)", () => {
    const now = new Date(2026, 11, 13, 12, 0, 0);
    expect(formatShortLocalTime(new Date(2026, 11, 8, 9, 14).toISOString(), now)).toBe("12-08 09:14");
    expect(formatShortLocalTime(new Date(2025, 11, 8, 9, 14).toISOString(), now)).toBe("2025-12-08 09:14");
    expect(formatShortLocalTime("bogus", now)).toBe("bogus");
  });
});
