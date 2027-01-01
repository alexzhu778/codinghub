import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { act, createElement } from "react";

import type { HerdrPane } from "../../../shared/protocol.ts";
import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { en } from "../i18n/en.ts";
import { TeamConfigModal } from "./TeamConfigModal.tsx";
import type { CodingHubWorkspace } from "./types.ts";

function fakePane(id: string, cwd: string, extra: Partial<HerdrPane> = {}): HerdrPane {
  return {
    pane_id: id,
    tab_id: `tab-${id}`,
    terminal_id: id,
    workspace_id: "hw-1",
    focused: false,
    revision: 1,
    agent_status: "idle",
    cwd,
    foreground_cwd: cwd,
    agent: "claude",
    display_agent: "claude",
    title: `Title ${id}`,
    label: id,
    ...extra,
  } as HerdrPane;
}

const WS_DEMO: CodingHubWorkspace = {
  id: "ws-176",
  dir: "/tmp/demo/stage176",
  name: "Stage176",
  kind: "project",
  pinned: false,
  order: 1,
};

function makeSeatPlugin(overrides: Record<string, unknown> = {}) {
  return {
    pluginName: "ext-seat",
    title: "Ext Seat Plugin",
    description: "External seat provider",
    fields: [],
    seats: [],
    seatColumns: [
      { key: "name", title: "Name", type: "string", required: true },
      {
        key: "position",
        title: "Position",
        type: "string",
        enum: ["architect", "verifier", "supervisor"],
        default: "architect",
        required: true,
      },
      { key: "engine", title: "Engine", type: "string", default: "claude-code" },
      { key: "sessionId", title: "Session", type: "string", default: "" },
    ],
    ...overrides,
  };
}

async function flush(): Promise<void> {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 10));
  });
}

function setInputValue(input: HTMLInputElement, value: string): void {
  const proto = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value");
  proto?.set?.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
  input.dispatchEvent(new Event("change", { bubbles: true }));
}

function installTeamFetch(handlers: {
  detail: () => Record<string, unknown>;
  plugins?: () => unknown[];
  onSave?: (payload: Record<string, unknown>) => void;
}): void {
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    if (url.includes("/_init/api/project")) {
      return { ok: true, status: 200, json: async () => handlers.detail() };
    }
    if (url.includes("/_init/api/plugins")) {
      return { ok: true, status: 200, json: async () => ({ plugins: handlers.plugins ? handlers.plugins() : [] }) };
    }
    if (url.includes("/_init/api/save") && init?.method === "POST") {
      const payload = JSON.parse(String(init.body || "{}")) as Record<string, unknown>;
      handlers.onSave?.(payload);
      return { ok: true, status: 200, json: async () => ({ ok: true, rosterHash: "hash-176" }) };
    }
    return { ok: true, status: 200, json: async () => ({}) };
  }) as unknown as typeof fetch;
}

describe("Stage 176 S1: two-way external seat codename sync & cross-table validation", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let origFetch: typeof fetch;

  beforeEach(() => {
    page = openPage("https://codinghub.example/");
    const win = page.window as unknown as Record<string, unknown>;
    const values: Record<string, unknown> = {
      window: page.window,
      document: page.window.document,
      HTMLElement: win["HTMLElement"],
      HTMLInputElement: win["HTMLInputElement"],
      Element: win["Element"],
      Event: win["Event"],
      Node: win["Node"],
      localStorage: page.window.localStorage,
      sessionStorage: page.window.sessionStorage,
      matchMedia: page.window.matchMedia.bind(page.window),
      ResizeObserver: win["ResizeObserver"],
      MutationObserver: win["MutationObserver"],
      CSS: win["CSS"],
    };
    for (const [key, value] of Object.entries(values)) {
      descriptors.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
      Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
    }
    origFetch = globalThis.fetch;
  });

  afterEach(async () => {
    globalThis.fetch = origFetch;
    await page.close();
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    descriptors.clear();
  });

  const bodyEl = () => page.window.document.body as unknown as HTMLElement;

  const renderTeam = async (livePanes?: HerdrPane[]) => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_DEMO,
          livePanes: livePanes ?? [
            fakePane("t1", WS_DEMO.dir),
            fakePane("t2", WS_DEMO.dir),
            fakePane("t3", WS_DEMO.dir),
          ],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();
  };

  const syncedRowIndex = (position: string): string | null => {
    const row = bodyEl().querySelector<HTMLElement>(`[data-external-seat-synced="${position}"]`);
    return row?.getAttribute("data-external-seat-row") ?? null;
  };

  const findSaveButton = (): HTMLButtonElement =>
    [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === en["team.action.save"],
    )!;

  it("allows editing standalone verifier codename in external seat table while locking position and syncing save payload", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-176-v",
        verifierMode: "standalone",
        subcliClis: ["opencode"],
        members: [
          { name: "leader", position: "leader", hcTerm: "t1" },
          { name: "verifier", position: "verifier", hcTerm: "t2" },
        ],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [makeSeatPlugin()],
      onSave: (payload) => { savedPayload = payload; },
    });
    await renderTeam();

    const verifierToggle = bodyEl().querySelector<HTMLInputElement>('[data-seat-external-toggle="verifier"]')!;
    await act(async () => { verifierToggle.click(); });
    await flush();

    const rowIdx = syncedRowIndex("verifier");
    expect(rowIdx).not.toBeNull();
    const nameCell = bodyEl().querySelector<HTMLInputElement>(
      `[data-external-seat-cell="ext-seat:${rowIdx}:name"]`,
    )!;
    const posCell = bodyEl().querySelector<HTMLSelectElement>(
      `[data-external-seat-cell="ext-seat:${rowIdx}:position"]`,
    )!;
    expect(nameCell.value).toBe("verifier");
    expect(nameCell.readOnly).toBe(false);
    expect(posCell.value).toBe("verifier");
    expect(posCell.disabled).toBe(true);

    await act(async () => { setInputValue(nameCell, "ext-verifier"); });
    await flush();
    expect(
      bodyEl().querySelector<HTMLInputElement>('[data-seat-codename-input="verifier"]')?.value,
    ).toBe("ext-verifier");

    await act(async () => { findSaveButton().click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    const ext = (savedPayload!.externalPlugins as Array<{ externalSeats: Array<Record<string, unknown>> }>)[0]!;
    expect(ext.externalSeats).toContainEqual(
      expect.objectContaining({ name: "ext-verifier", position: "verifier" }),
    );
  });

  it("syncs architect codename from external seat table back to upper input and preserves it when switching back to local", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    const plugin = makeSeatPlugin({
      initialState: {
        enabled: true,
        config: {},
        seats: [
          { name: "arch1", position: "architect", engine: "claude-code", sessionId: "s-1" },
        ],
      },
    });
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-176-a",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
      onSave: (payload) => { savedPayload = payload; },
    });
    await renderTeam();

    const rowIdx = syncedRowIndex("architect");
    expect(rowIdx).not.toBeNull();
    const nameCell = bodyEl().querySelector<HTMLInputElement>(
      `[data-external-seat-cell="ext-seat:${rowIdx}:name"]`,
    )!;
    expect(nameCell.readOnly).toBe(false);
    expect(nameCell.value).toBe("arch1");

    await act(async () => { setInputValue(nameCell, "ext-arch"); });
    await flush();
    expect(
      bodyEl().querySelector<HTMLInputElement>('[data-seat-codename-input="architect"]')?.value,
    ).toBe("ext-arch");

    await act(async () => { findSaveButton().click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    const ext = (savedPayload!.externalPlugins as Array<{ externalSeats: Array<Record<string, unknown>> }>)[0]!;
    expect(ext.externalSeats).toEqual([
      { name: "ext-arch", position: "architect", engine: "claude-code", sessionId: "s-1" },
    ]);

    const archToggle = bodyEl().querySelector<HTMLInputElement>('[data-seat-external-toggle="architect"]')!;
    await act(async () => { archToggle.click(); });
    await flush();

    expect(archToggle.checked).toBe(false);
    expect(
      bodyEl().querySelector<HTMLInputElement>('[data-seat-codename-input="architect"]')?.value,
    ).toBe("ext-arch");
  });

  it("blocks save on empty, invalid, reserved, or duplicate external seat codenames and recovers once fixed", async () => {
    const plugin = makeSeatPlugin({
      initialState: {
        enabled: true,
        config: {},
        seats: [
          { name: "sup1", position: "supervisor", engine: "claude-code", sessionId: "s-1" },
          { name: "sup2", position: "supervisor", engine: "claude-code", sessionId: "s-2" },
        ],
      },
    });
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-176-val",
        verifierMode: "leader",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
    });
    await renderTeam();

    const firstName = bodyEl().querySelector<HTMLInputElement>('[data-external-seat-cell="ext-seat:0:name"]')!;
    const secondName = bodyEl().querySelector<HTMLInputElement>('[data-external-seat-cell="ext-seat:1:name"]')!;
    expect(findSaveButton().disabled).toBe(false);
    expect(bodyEl().querySelector('[data-team-codename-error="1"]')).toBeNull();

    const invalidCases = [
      { target: firstName, value: "" },
      { target: firstName, value: "Bad Name" },
      { target: firstName, value: "human" },
      { target: firstName, value: "system" },
      { target: firstName, value: "leader" },
      { target: secondName, value: "sup1" },
    ];
    for (const tc of invalidCases) {
      await act(async () => { setInputValue(tc.target, tc.value); });
      await flush();
      expect(findSaveButton().disabled).toBe(true);
      expect(bodyEl().querySelector('[data-team-codename-error="1"]')).not.toBeNull();
      // Reset modified cell to a valid unique codename before next case
      await act(async () => {
        setInputValue(firstName, "sup1");
        setInputValue(secondName, "sup2");
      });
      await flush();
      expect(findSaveButton().disabled).toBe(false);
    }

    await act(async () => { setInputValue(secondName, "ext-sup-ok"); });
    await flush();
    expect(findSaveButton().disabled).toBe(false);
    expect(bodyEl().querySelector('[data-team-codename-error="1"]')).toBeNull();
  });

  it("satisfies D-115 zero forbidden term scan across TeamConfigModal and this test file", () => {
    const terms = [
      ["cl", "oud"].join(""),
      ["\u4e91", "\u7aef"].join(""),
      ["gem", "ini"].join(""),
      ["sp", "ark"].join(""),
      ["dr", "ive"].join(""),
      ["m", "cp"].join(""),
      ["trigger", "Inbox"].join(""),
      ["autoSync", "Sandbox"].join(""),
      ["xf", "er"].join(""),
      ["out", "box"].join(""),
    ];
    const re = new RegExp(terms.join("|"), "i");
    const files = [
      join(import.meta.dir, "TeamConfigModal.tsx"),
      join(import.meta.dir, "team-config-stage176.test.tsx"),
    ];
    for (const file of files) {
      const content = readFileSync(file, "utf8");
      expect(re.test(content)).toBe(false);
    }
  });
});
