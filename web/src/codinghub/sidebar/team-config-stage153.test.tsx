import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import type { HerdrPane } from "../../../shared/protocol.ts";
import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { en } from "../i18n/en.ts";
import { zh } from "../i18n/zh.ts";
import { NewWorkspaceModal } from "./NewWorkspaceModal.tsx";
import { TeamConfigModal, isPluginFieldDisabled } from "./TeamConfigModal.tsx";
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
  id: "ws-153",
  dir: "/tmp/demo/stage153",
  name: "Stage153",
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
      return { ok: true, status: 200, json: async () => ({ ok: true, rosterHash: "hash-154" }) };
    }
    return { ok: true, status: 200, json: async () => ({}) };
  }) as unknown as typeof fetch;
}

describe("Stage 153.1: TeamConfigModal / NewWorkspaceModal unified seat interactions", () => {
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

  it("i18n dictionaries include all Stage 153.1 verifier mode, shared, external and codename keys in zh and en", () => {
    for (const key of [
      "team.verifierMode.label",
      "team.verifierMode.standalone",
      "team.verifierMode.leader",
      "team.verifierMode.architect",
      "team.verifierMode.architectDisabledHint",
      "team.codename.label",
      "team.error.invalidCodename",
      "team.error.reservedCodename",
      "team.error.duplicateCodename",
      "team.sharedWithHost",
      "team.external.runInExternal",
      "team.external.coVerifier",
      "team.external.runtimeExternal",
      "workspace.new.teamSectionTitle",
      "workspace.new.enableArchitect",
    ]) {
      expect(typeof (zh as Record<string, string>)[key]).toBe("string");
      expect(typeof (en as Record<string, string>)[key]).toBe("string");
    }
  });

  it("NewWorkspaceModal defaults to standalone verifier with architect disabled and supports the 3-state selector", async () => {
    let createdPayload: Record<string, unknown> | null = null;
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/_init/api/browse")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({ path: "/tmp/demo", parent: "/tmp", dirs: ["stage153"] }),
        };
      }
      if (url.includes("/_portal/api/workspaces/preflight")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            normalizedDir: "/tmp/demo/stage153",
            exists: true,
            empty: true,
            entries: [],
            entryCount: 0,
            registered: null,
            conflict: null,
            hasProjectStructure: false,
          }),
        };
      }
      if (url.includes("/_portal/api/workspaces") && init?.method === "POST") {
        createdPayload = JSON.parse(String(init.body || "{}")) as Record<string, unknown>;
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(NewWorkspaceModal, {
          open: true,
          existingWorkspaces: [],
          onClose: () => {},
          onCreated: () => {},
        }),
      }),
    );
    await flush();

    const projectBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === en["workspace.kind.project"],
    )!;
    await act(async () => { projectBtn.click(); });
    await flush();

    const verifierBox = bodyEl().querySelector<HTMLElement>("[data-team-verifier-mode]")!;
    expect(verifierBox).not.toBeNull();
    expect(verifierBox.getAttribute("data-team-verifier-mode")).toBe("standalone");

    const archToggle = bodyEl().querySelector<HTMLInputElement>('[data-new-toggle-architect="1"]')!;
    expect(archToggle.checked).toBe(false);
    const optArch = bodyEl().querySelector<HTMLButtonElement>('[data-team-verifier-option="architect"]')!;
    expect(optArch.disabled).toBe(true);
    const verInput = bodyEl().querySelector<HTMLInputElement>('[data-new-verifier-codename="1"]')!;
    expect(verInput.value).toBe("verifier");

    // Enable architect → "architect" option unlocks
    await act(async () => { archToggle.click(); });
    await flush();
    expect(optArch.disabled).toBe(false);
    const archInput = bodyEl().querySelector<HTMLInputElement>('[data-new-architect-codename="1"]')!;
    await act(async () => { setInputValue(archInput, "arch1"); });

    // Select architect verifier mode, then disable architect → auto-fallback to leader
    await act(async () => { optArch.click(); });
    await flush();
    expect(verifierBox.getAttribute("data-team-verifier-mode")).toBe("architect");
    expect(bodyEl().querySelector<HTMLInputElement>('[data-new-verifier-codename="1"]')).toBeNull();

    await act(async () => { archToggle.click(); });
    await flush();
    expect(verifierBox.getAttribute("data-team-verifier-mode")).toBe("leader");
    expect(optArch.disabled).toBe(true);

    // Re-enable architect, switch back to standalone with custom codename, then submit
    await act(async () => { archToggle.click(); });
    await flush();
    const optStandalone = bodyEl().querySelector<HTMLButtonElement>('[data-team-verifier-option="standalone"]')!;
    await act(async () => { optStandalone.click(); });
    await flush();
    const verInputAgain = bodyEl().querySelector<HTMLInputElement>('[data-new-verifier-codename="1"]')!;
    await act(async () => { setInputValue(verInputAgain, "ver1"); });

    const nextBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === en["workspace.new.next"],
    )!;
    await act(async () => { nextBtn.click(); });
    await flush();

    expect(createdPayload).not.toBeNull();
    expect(createdPayload!.verifierMode).toBe("standalone");
    expect(createdPayload!.architect).toEqual({ enabled: true, name: "arch1" });
    expect(createdPayload!.verifierName).toBe("ver1");
  });

  it("TeamConfigModal keeps verifier card visible without remove button and renders it greyed read-only when shared", async () => {
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-153",
        verifierMode: "standalone",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
    });
    await renderTeam();

    const verifierCard = () => bodyEl().querySelector<HTMLElement>('[data-seat-row="verifier"]');
    expect(verifierCard()).not.toBeNull();
    expect(bodyEl().querySelector('[data-seat-row="verifier"] .ch-team-seat-remove')).toBeNull();
    expect(verifierCard()!.getAttribute("data-seat-shared-verifier")).toBeNull();
    expect(bodyEl().querySelector('[data-seat-codename-input="verifier"]')).not.toBeNull();

    const verifierBox = bodyEl().querySelector<HTMLElement>("[data-team-verifier-mode]")!;
    const optLeader = bodyEl().querySelector<HTMLButtonElement>('[data-team-verifier-option="leader"]')!;
    await act(async () => { optLeader.click(); });
    await flush();
    expect(verifierBox.getAttribute("data-team-verifier-mode")).toBe("leader");

    const sharedCard = verifierCard()!;
    expect(sharedCard).not.toBeNull();
    expect(sharedCard.getAttribute("data-seat-shared-verifier")).toBe("1");
    expect(sharedCard.className).toContain("is-readonly-shared");
    expect(sharedCard.querySelector('[data-seat-codename-input="verifier"]')).toBeNull();
    expect(sharedCard.querySelectorAll("input:not([disabled])").length).toBe(0);
    expect(sharedCard.textContent ?? "").toContain(
      en["team.sharedWithHost"]!.replace("{name}", "leader"),
    );

    // Enable architect + switch to architect mode → shared verifier mirrors architect
    const toggleArch = bodyEl().querySelector<HTMLButtonElement>('[data-team-toggle-architect="1"]')!;
    await act(async () => { toggleArch.click(); });
    await flush();
    const optArch = bodyEl().querySelector<HTMLButtonElement>('[data-team-verifier-option="architect"]')!;
    await act(async () => { optArch.click(); });
    await flush();
    expect(verifierBox.getAttribute("data-team-verifier-mode")).toBe("architect");
    expect(verifierCard()!.getAttribute("data-seat-shared-verifier")).toBe("1");
    expect(verifierCard()!.textContent ?? "").toContain(
      en["team.sharedWithHost"]!.replace("{name}", "architect"),
    );

    // Closing architect auto-falls back to leader and keeps the shared card visible
    await act(async () => { toggleArch.click(); });
    await flush();
    expect(verifierBox.getAttribute("data-team-verifier-mode")).toBe("leader");
    expect(optArch.disabled).toBe(true);
    expect(verifierCard()!.getAttribute("data-seat-shared-verifier")).toBe("1");
    expect(verifierCard()!.textContent ?? "").toContain(
      en["team.sharedWithHost"]!.replace("{name}", "leader"),
    );
  });

  it("TeamConfigModal links architect and standalone verifier external running with synced read-only rows and save routing", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    const plugin = makeSeatPlugin({
      initialState: { enabled: false, config: {}, seats: [] },
    });
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-153",
        verifierMode: "standalone",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
      onSave: (payload) => { savedPayload = payload; },
    });
    await renderTeam();

    // Enable architect
    const toggleArch = bodyEl().querySelector<HTMLButtonElement>('[data-team-toggle-architect="1"]')!;
    await act(async () => { toggleArch.click(); });
    await flush();

    const pluginToggle = bodyEl().querySelector<HTMLInputElement>('[data-external-plugin-toggle="ext-seat"]')!;
    expect(pluginToggle.checked).toBe(false);

    // Check standalone verifier external running → auto enables plugin + synced row
    const verifierExternal = bodyEl().querySelector<HTMLInputElement>('[data-seat-external-toggle="verifier"]')!;
    expect(verifierExternal.checked).toBe(false);
    expect(bodyEl().querySelector('[data-seat-select-box="verifier"]')).not.toBeNull();
    await act(async () => { verifierExternal.click(); });
    await flush();
    expect(verifierExternal.checked).toBe(true);
    expect(pluginToggle.checked).toBe(true);
    expect(bodyEl().querySelector('[data-seat-select-box="verifier"]')).toBeNull();
    expect(
      bodyEl().querySelector<HTMLInputElement>('[data-seat-external-toggle="verifier"]')?.parentElement?.textContent ?? "",
    ).toContain("Ext Seat Plugin");

    const verRowIdx = syncedRowIndex("verifier");
    expect(verRowIdx).not.toBeNull();
    const verRow = bodyEl().querySelector<HTMLElement>(`[data-external-seat-row="${verRowIdx}"]`)!;
    expect(verRow.getAttribute("data-external-seat-synced")).toBe("verifier");
    const verNameCell = bodyEl().querySelector<HTMLInputElement>(
      `[data-external-seat-cell="ext-seat:${verRowIdx}:name"]`,
    )!;
    expect(verNameCell.value).toBe("verifier");
    expect(verNameCell.readOnly).toBe(false);
    const verPosCell = bodyEl().querySelector<HTMLSelectElement>(
      `[data-external-seat-cell="ext-seat:${verRowIdx}:position"]`,
    )!;
    expect(verPosCell.value).toBe("verifier");
    expect(verPosCell.disabled).toBe(true);

    // Rename verifier codename → row syncs in real time
    const verCodename = bodyEl().querySelector<HTMLInputElement>('[data-seat-codename-input="verifier"]')!;
    await act(async () => { setInputValue(verCodename, "ver1"); });
    await flush();
    expect(
      bodyEl().querySelector<HTMLInputElement>(`[data-external-seat-cell="ext-seat:${verRowIdx}:name"]`)?.value,
    ).toBe("ver1");

    // Check architect external running → hides local session select + synced row
    const archExternal = bodyEl().querySelector<HTMLInputElement>('[data-seat-external-toggle="architect"]')!;
    await act(async () => { archExternal.click(); });
    await flush();
    expect(archExternal.checked).toBe(true);
    expect(bodyEl().querySelector('[data-seat-select-box="architect"]')).toBeNull();
    const archRowIdx = syncedRowIndex("architect");
    expect(archRowIdx).not.toBeNull();
    const archCodename = bodyEl().querySelector<HTMLInputElement>('[data-seat-codename-input="architect"]')!;
    await act(async () => { setInputValue(archCodename, "arch1"); });
    await flush();
    expect(
      bodyEl().querySelector<HTMLInputElement>(`[data-external-seat-cell="ext-seat:${archRowIdx}:name"]`)?.value,
    ).toBe("arch1");

    // Manual add only allows supervisor; position options exclude architect / verifier
    const addBtn = bodyEl().querySelector<HTMLButtonElement>('[data-external-seat-add="ext-seat"]')!;
    await act(async () => { addBtn.click(); });
    await flush();
    const allRows = [...bodyEl().querySelectorAll<HTMLElement>("[data-external-seat-row]")];
    const manualIdx = String(allRows.length - 1);
    const manualRow = bodyEl().querySelector<HTMLElement>(`[data-external-seat-row="${manualIdx}"]`)!;
    expect(manualRow.getAttribute("data-external-seat-synced")).toBeNull();
    const manualPos = bodyEl().querySelector<HTMLSelectElement>(
      `[data-external-seat-cell="ext-seat:${manualIdx}:position"]`,
    )!;
    expect(manualPos.value).toBe("supervisor");
    const optionValues = [...manualPos.querySelectorAll("option")].map((opt) => opt.value);
    expect(optionValues).not.toContain("architect");
    expect(optionValues).not.toContain("verifier");
    expect(optionValues).toContain("supervisor");
    const manualName = bodyEl().querySelector<HTMLInputElement>(
      `[data-external-seat-cell="ext-seat:${manualIdx}:name"]`,
    )!;
    await act(async () => { setInputValue(manualName, "ops1"); });
    await flush();

    // Switch verifier to architect-shared while architect is external → reuse same row, no duplicate verifier row
    const optArch = bodyEl().querySelector<HTMLButtonElement>('[data-team-verifier-option="architect"]')!;
    await act(async () => { optArch.click(); });
    await flush();
    expect(bodyEl().querySelector<HTMLElement>("[data-team-verifier-mode]")!.getAttribute("data-team-verifier-mode"))
      .toBe("architect");
    expect(syncedRowIndex("verifier")).toBeNull();
    expect(syncedRowIndex("architect")).not.toBeNull();
    const coBadge = bodyEl().querySelector<HTMLElement>('[data-external-seat-co-verifier="1"]');
    expect(coBadge).not.toBeNull();
    expect(coBadge!.textContent ?? "").toContain("verifier");
    expect(bodyEl().querySelector('[data-seat-row="verifier"]')!.getAttribute("data-seat-shared-verifier")).toBe("1");

    // Save: local members stay pure local; external seats receive architect + manual supervisor, no verifier row
    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === en["team.action.save"],
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    expect(savedPayload!.verifierMode).toBe("architect");
    const members = savedPayload!.members as Array<Record<string, unknown>>;
    expect(members.map((m) => m.name)).toEqual(["leader"]);
    const extPlugins = savedPayload!.externalPlugins as Array<{
      pluginName: string;
      externalSeats: Array<Record<string, unknown>>;
    }>;
    expect(extPlugins).toHaveLength(1);
    const seatsOut = extPlugins[0]!.externalSeats;
    expect(seatsOut.some((s) => s.position === "verifier")).toBe(false);
    expect(seatsOut).toContainEqual(expect.objectContaining({ name: "arch1", position: "architect" }));
    expect(seatsOut).toContainEqual(expect.objectContaining({ name: "ops1", position: "supervisor" }));
  });

  it("TeamConfigModal cancels external running and falls back to local when the external plugin master toggle is unchecked", async () => {
    const plugin = makeSeatPlugin({
      initialState: {
        enabled: true,
        config: {},
        seats: [
          { name: "architect", position: "architect", engine: "claude-code", sessionId: "s-arch" },
          { name: "verifier", position: "verifier", engine: "claude-code", sessionId: "s-ver" },
        ],
      },
    });
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-153",
        verifierMode: "standalone",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
    });
    await renderTeam();

    expect(bodyEl().querySelector<HTMLInputElement>('[data-seat-external-toggle="architect"]')?.checked).toBe(true);
    expect(bodyEl().querySelector<HTMLInputElement>('[data-seat-external-toggle="verifier"]')?.checked).toBe(true);
    expect(bodyEl().querySelector('[data-seat-select-box="architect"]')).toBeNull();
    expect(bodyEl().querySelector('[data-seat-select-box="verifier"]')).toBeNull();

    const pluginToggle = bodyEl().querySelector<HTMLInputElement>('[data-external-plugin-toggle="ext-seat"]')!;
    await act(async () => { pluginToggle.click(); });
    await flush();

    expect(pluginToggle.checked).toBe(false);
    expect(bodyEl().querySelector<HTMLInputElement>('[data-seat-external-toggle="architect"]')?.checked).toBe(false);
    expect(bodyEl().querySelector<HTMLInputElement>('[data-seat-external-toggle="verifier"]')?.checked).toBe(false);
    expect(bodyEl().querySelector('[data-seat-select-box="architect"]')).not.toBeNull();
    expect(bodyEl().querySelector('[data-seat-select-box="verifier"]')).not.toBeNull();
    expect(bodyEl().querySelector('[data-external-seat-row]')).toBeNull();
  });

  it("TeamConfigModal legacy echo: external architect auto-checks external running and syncs read-only row", async () => {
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
        rosterHash: "hash-153",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
      onSave: (payload) => { savedPayload = payload; },
    });
    await renderTeam();

    const toggleArch = bodyEl().querySelector<HTMLButtonElement>('[data-team-toggle-architect="1"]')!;
    expect(toggleArch.textContent).toBe(en["team.removeArchitect"]!);
    const archExternal = bodyEl().querySelector<HTMLInputElement>('[data-seat-external-toggle="architect"]')!;
    expect(archExternal.checked).toBe(true);
    expect(bodyEl().querySelector('[data-seat-select-box="architect"]')).toBeNull();

    const rowIdx = syncedRowIndex("architect");
    expect(rowIdx).not.toBeNull();
    const row = bodyEl().querySelector<HTMLElement>(`[data-external-seat-row="${rowIdx}"]`)!;
    expect(row.getAttribute("data-external-seat-synced")).toBe("architect");
    const nameCell = bodyEl().querySelector<HTMLInputElement>(
      `[data-external-seat-cell="ext-seat:${rowIdx}:name"]`,
    )!;
    expect(nameCell.value).toBe("arch1");
    expect(nameCell.readOnly).toBe(false);
    const posCell = bodyEl().querySelector<HTMLSelectElement>(
      `[data-external-seat-cell="ext-seat:${rowIdx}:position"]`,
    )!;
    expect(posCell.value).toBe("architect");
    expect(posCell.disabled).toBe(true);

    // Editing upper codename updates synced row
    const codenameInput = bodyEl().querySelector<HTMLInputElement>('[data-seat-codename-input="architect"]')!;
    await act(async () => { setInputValue(codenameInput, "arch2"); });
    await flush();
    expect(
      bodyEl().querySelector<HTMLInputElement>(`[data-external-seat-cell="ext-seat:${rowIdx}:name"]`)?.value,
    ).toBe("arch2");

    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === en["team.action.save"],
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    expect((savedPayload!.members as Array<Record<string, unknown>>).map((m) => m.name)).toEqual(["leader"]);
    const ext = (savedPayload!.externalPlugins as Array<{ externalSeats: Array<Record<string, unknown>> }>)[0]!;
    expect(ext.externalSeats).toEqual([
      { name: "arch2", position: "architect", engine: "claude-code", sessionId: "s-1" },
    ]);
  });

  it("TeamConfigModal legacy echo: same-session external architect + verifier converge to verifierMode=architect and drop the duplicate verifier row", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    const plugin = makeSeatPlugin({
      initialState: {
        enabled: true,
        config: {},
        seats: [
          { name: "arch1", position: "architect", engine: "claude-code", sessionId: "sess-9" },
          { name: "ver1", position: "verifier", engine: "claude-code", sessionId: "sess-9" },
        ],
      },
    });
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-153",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
      onSave: (payload) => { savedPayload = payload; },
    });
    await renderTeam();

    expect(
      bodyEl().querySelector<HTMLElement>("[data-team-verifier-mode]")!.getAttribute("data-team-verifier-mode"),
    ).toBe("architect");
    expect(bodyEl().querySelector('[data-seat-row="verifier"]')!.getAttribute("data-seat-shared-verifier")).toBe("1");
    expect(bodyEl().querySelectorAll("[data-external-seat-row]").length).toBe(1);
    expect(syncedRowIndex("verifier")).toBeNull();
    const coBadge = bodyEl().querySelector<HTMLElement>('[data-external-seat-co-verifier="1"]');
    expect(coBadge).not.toBeNull();
    expect(bodyEl().querySelector('[data-seat-external-toggle="verifier"]')).toBeNull();

    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === en["team.action.save"],
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    expect(savedPayload!.verifierMode).toBe("architect");
    expect((savedPayload!.members as Array<Record<string, unknown>>).map((m) => m.name)).toEqual(["leader"]);
    const ext = (savedPayload!.externalPlugins as Array<{ externalSeats: Array<Record<string, unknown>> }>)[0]!;
    expect(ext.externalSeats).toEqual([
      { name: "arch1", position: "architect", engine: "claude-code", sessionId: "sess-9" },
    ]);
  });

  it("TeamConfigModal legacy echo: standalone external verifier with different session echoes as standalone external", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    const plugin = makeSeatPlugin({
      initialState: {
        enabled: true,
        config: {},
        seats: [
          { name: "arch1", position: "architect", engine: "claude-code", sessionId: "sess-a" },
          { name: "ver1", position: "verifier", engine: "claude-code", sessionId: "sess-v" },
        ],
      },
    });
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-153",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
      onSave: (payload) => { savedPayload = payload; },
    });
    await renderTeam();

    expect(
      bodyEl().querySelector<HTMLElement>("[data-team-verifier-mode]")!.getAttribute("data-team-verifier-mode"),
    ).toBe("standalone");
    const verifierExternal = bodyEl().querySelector<HTMLInputElement>('[data-seat-external-toggle="verifier"]')!;
    expect(verifierExternal.checked).toBe(true);
    expect(bodyEl().querySelector('[data-seat-select-box="verifier"]')).toBeNull();
    expect(syncedRowIndex("verifier")).not.toBeNull();

    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === en["team.action.save"],
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    expect(savedPayload!.verifierMode).toBe("standalone");
    expect((savedPayload!.members as Array<Record<string, unknown>>).map((m) => m.name)).toEqual(["leader"]);
    const ext = (savedPayload!.externalPlugins as Array<{ externalSeats: Array<Record<string, unknown>> }>)[0]!;
    expect(ext.externalSeats).toEqual([
      { name: "arch1", position: "architect", engine: "claude-code", sessionId: "sess-a" },
      { name: "ver1", position: "verifier", engine: "claude-code", sessionId: "sess-v" },
    ]);
  });

  it("TeamConfigModal pane dropdown excludes empty shell/bash panes and keeps only agent sessions plus unbound", async () => {
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-153",
        verifierMode: "leader",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
    });
    await renderTeam([
      fakePane("t1", WS_DEMO.dir, { agent: "claude", display_agent: "claude" }),
      fakePane("t2", WS_DEMO.dir, { agent: "bash", display_agent: "bash" }),
      fakePane("t3", WS_DEMO.dir, { agent: "", display_agent: "" }),
      fakePane("t4", WS_DEMO.dir, { agent: "zsh", display_agent: "zsh" }),
    ]);

    const combo = bodyEl().querySelector<HTMLButtonElement>('button[role="combobox"][aria-label="leader"]')!;
    await act(async () => { combo.click(); });
    await flush();

    const options = [...bodyEl().querySelectorAll<HTMLElement>('[role="listbox"] [role="option"]')]
      .map((el) => el.textContent ?? "");
    expect(options).toContain(en["team.unboundOption"]!);
    expect(options.some((text) => text.includes("t1"))).toBe(true);
    expect(options.some((text) => text.includes("t2"))).toBe(false);
    expect(options.some((text) => text.includes("t3"))).toBe(false);
    expect(options.some((text) => text.includes("t4"))).toBe(false);
    expect(options.length).toBe(2);
  });

  it("isPluginFieldDisabled matches any key against the seat row and ignores malformed rules", () => {
    const col = (extra: Record<string, unknown>) =>
      ({ key: "sessionId", title: "Session", type: "string", ...extra }) as unknown as Parameters<
        typeof isPluginFieldDisabled
      >[0];
    const hit = col({ disabledWhen: { engine: ["engine-x"] } });
    expect(isPluginFieldDisabled(hit, { engine: "engine-x" })).toBe(true);
    expect(isPluginFieldDisabled(hit, { engine: "engine-y" })).toBe(false);
    expect(isPluginFieldDisabled(hit, {})).toBe(false);
    expect(isPluginFieldDisabled(col({}), { engine: "engine-x" })).toBe(false);
    expect(
      isPluginFieldDisabled(
        col({ disabledWhen: { engine: ["engine-x"], mode: ["strict"] } }),
        { engine: "engine-y", mode: "strict" },
      ),
    ).toBe(true);
    // 畸形规则（数组冒充纯对象 / 值非数组）应被忽略而非误禁用
    expect(isPluginFieldDisabled(col({ disabledWhen: ["engine-x"] }), { engine: "engine-x" })).toBe(false);
    expect(isPluginFieldDisabled(col({ disabledWhen: { engine: "engine-x" } }), { engine: "engine-x" })).toBe(false);
  });

  it("TeamConfigModal renders boolean seat columns as checkboxes and preserves false on save", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    const plugin = makeSeatPlugin({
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
        { key: "engine", title: "Engine", type: "string", default: "engine-y" },
        { key: "flag", title: "Flag", type: "boolean", default: false },
        { key: "flagOn", title: "Flag On", type: "boolean", default: true },
      ],
      initialState: {
        enabled: true,
        config: {},
        seats: [
          { name: "ops1", position: "supervisor", engine: "engine-x", flag: false },
          { name: "ops2", position: "supervisor", engine: "engine-y", flag: true, flagOn: false },
        ],
      },
    });
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-153",
        verifierMode: "leader",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
      onSave: (payload) => { savedPayload = payload; },
    });
    await renderTeam();

    const cell = (row: number, key: string) =>
      bodyEl().querySelector<HTMLInputElement>(`[data-external-seat-cell="ext-seat:${row}:${key}"]`)!;

    // 布尔列渲染为复选框：显式 false 不勾选；缺失值回落字段 default（flagOn 默认 true）
    expect(cell(0, "flag").type).toBe("checkbox");
    expect(cell(0, "flag").checked).toBe(false);
    expect(cell(0, "flagOn").checked).toBe(true);
    expect(cell(1, "flag").checked).toBe(true);
    expect(cell(1, "flagOn").checked).toBe(false);

    // 切换写入真实布尔值（false -> true -> false）
    await act(async () => { cell(0, "flag").click(); });
    await flush();
    expect(cell(0, "flag").checked).toBe(true);
    await act(async () => { cell(0, "flag").click(); });
    await flush();
    expect(cell(0, "flag").checked).toBe(false);

    // 保存 payload：布尔 false 完整保留（键存在且类型为 boolean，不被过滤/转字符串）
    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === en["team.action.save"],
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    const extPlugins = savedPayload!.externalPlugins as Array<Record<string, unknown>>;
    expect(extPlugins).toHaveLength(1);
    const seatsOut = extPlugins[0]!.externalSeats as Array<Record<string, unknown>>;
    expect(seatsOut).toHaveLength(2);
    expect(Object.prototype.hasOwnProperty.call(seatsOut[0], "flag")).toBe(true);
    expect(seatsOut[0]!.flag).toBe(false);
    expect(typeof seatsOut[0]!.flag).toBe("boolean");
    expect(seatsOut[0]!.flagOn).toBe(true);
    expect(seatsOut[1]!.flag).toBe(true);
    expect(seatsOut[1]!.flagOn).toBe(false);
  });

  it("TeamConfigModal greys plugin seat cells matched by disabledWhen through the api normalize chain", async () => {
    const plugin = makeSeatPlugin({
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
        { key: "engine", title: "Engine", type: "string", default: "engine-y" },
        {
          key: "sessionId",
          title: "Session",
          type: "string",
          default: "",
          disabledWhen: { engine: ["engine-x"] },
        },
      ],
      initialState: {
        enabled: true,
        config: {},
        seats: [
          { name: "ops1", position: "supervisor", engine: "engine-x", sessionId: "sess-1" },
          { name: "ops2", position: "supervisor", engine: "engine-y", sessionId: "sess-2" },
        ],
      },
    });
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-153",
        verifierMode: "leader",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
    });
    await renderTeam();

    const cell = (row: number, key: string) =>
      bodyEl().querySelector<HTMLInputElement>(`[data-external-seat-cell="ext-seat:${row}:${key}"]`)!;

    // 经真实 fetch -> normalizePluginSeatColumn -> 渲染：命中行置灰 disabled，不命中行可编辑
    expect(cell(0, "sessionId").disabled).toBe(true);
    expect(cell(0, "sessionId").getAttribute("data-external-seat-cell-disabled")).toBe("1");
    expect(cell(1, "sessionId").disabled).toBe(false);
    expect(cell(1, "sessionId").getAttribute("data-external-seat-cell-disabled")).toBeNull();

    // 实时联动：把第 2 行 engine 改为命中值后，其 sessionId 立即置灰
    await act(async () => { setInputValue(cell(1, "engine"), "engine-x"); });
    await flush();
    expect(cell(1, "sessionId").disabled).toBe(true);
    expect(cell(1, "sessionId").getAttribute("data-external-seat-cell-disabled")).toBe("1");
  });

  it("I-463 greys boolean/select/text cells by disabledWhen while email without disabledWhen stays editable and saves", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    const plugin = makeSeatPlugin({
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
        { key: "engine", title: "Engine", type: "string", default: "engine-y" },
        { key: "account", title: "Email", type: "string", default: "" },
        {
          key: "sessionId",
          title: "Session",
          type: "string",
          default: "",
          disabledWhen: { engine: ["engine-x"] },
        },
        {
          key: "flag",
          title: "Flag",
          type: "boolean",
          default: true,
          disabledWhen: { engine: ["engine-x"] },
        },
        {
          key: "mode",
          title: "Mode",
          type: "string",
          enum: ["mode-a", "mode-b"],
          default: "mode-a",
          disabledWhen: { engine: ["engine-x"] },
        },
      ],
      initialState: {
        enabled: true,
        config: {},
        seats: [
          { name: "ops1", position: "supervisor", engine: "engine-x", account: "ops1@example.com", sessionId: "sess-1", flag: true, mode: "mode-a" },
          { name: "ops2", position: "supervisor", engine: "engine-y", account: "ops2@example.com", sessionId: "sess-2", flag: false, mode: "mode-b" },
        ],
      },
    });
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-153",
        verifierMode: "leader",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
      onSave: (payload) => { savedPayload = payload; },
    });
    await renderTeam();

    const inputCell = (row: number, key: string) =>
      bodyEl().querySelector<HTMLInputElement>(`[data-external-seat-cell="ext-seat:${row}:${key}"]`)!;
    const selectCell = (row: number, key: string) =>
      bodyEl().querySelector<HTMLSelectElement>(`[data-external-seat-cell="ext-seat:${row}:${key}"]`)!;

    // 命中行：字符串/布尔/下拉三类控件均置灰不可编辑
    expect(inputCell(0, "sessionId").disabled).toBe(true);
    expect(inputCell(0, "sessionId").getAttribute("data-external-seat-cell-disabled")).toBe("1");
    expect(inputCell(0, "flag").type).toBe("checkbox");
    expect(inputCell(0, "flag").disabled).toBe(true);
    expect(inputCell(0, "flag").getAttribute("data-external-seat-cell-disabled")).toBe("1");
    expect(selectCell(0, "mode").disabled).toBe(true);
    expect(selectCell(0, "mode").getAttribute("data-external-seat-cell-disabled")).toBe("1");

    // 未命中行三类控件均可编辑
    expect(inputCell(1, "sessionId").disabled).toBe(false);
    expect(inputCell(1, "flag").disabled).toBe(false);
    expect(selectCell(1, "mode").disabled).toBe(false);

    // 邮箱列未配置 disabledWhen：两行均可编辑、不置灰
    expect(inputCell(0, "account").disabled).toBe(false);
    expect(inputCell(0, "account").readOnly).toBe(false);
    expect(inputCell(0, "account").getAttribute("data-external-seat-cell-disabled")).toBeNull();
    expect(inputCell(1, "account").disabled).toBe(false);
    await act(async () => { setInputValue(inputCell(1, "account"), "new2@example.com"); });
    await flush();
    expect(inputCell(1, "account").value).toBe("new2@example.com");

    // 实时联动：engine 改为命中值后三类控件置灰，邮箱列仍可编辑
    await act(async () => { setInputValue(inputCell(1, "engine"), "engine-x"); });
    await flush();
    expect(inputCell(1, "sessionId").disabled).toBe(true);
    expect(inputCell(1, "flag").disabled).toBe(true);
    expect(selectCell(1, "mode").disabled).toBe(true);
    expect(inputCell(1, "account").disabled).toBe(false);
    expect(inputCell(1, "account").value).toBe("new2@example.com");

    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === en["team.action.save"],
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    const extPlugins = savedPayload!.externalPlugins as Array<Record<string, unknown>>;
    const seatsOut = extPlugins[0]!.externalSeats as Array<Record<string, unknown>>;
    expect(seatsOut[0]!.account).toBe("ops1@example.com");
    expect(seatsOut[1]!.account).toBe("new2@example.com");
  });

  it("TeamConfigModal synced external rows lock only identity columns and leave other columns editable", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    const plugin = makeSeatPlugin({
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
        { key: "engine", title: "Engine", type: "string", default: "engine-y" },
        { key: "sessionId", title: "Session", type: "string", default: "" },
        { key: "defaultTrueFlag", title: "Default True Flag", type: "boolean", default: true },
        { key: "mode", title: "Mode", type: "string", enum: ["mode-a", "mode-b"], default: "mode-a" },
      ],
      initialState: {
        enabled: true,
        config: {},
        seats: [
          { name: "arch1", position: "architect", engine: "engine-y", sessionId: "sess-a", defaultTrueFlag: true, mode: "mode-a" },
          { name: "ver1", position: "verifier", engine: "engine-y", sessionId: "sess-v", defaultTrueFlag: true, mode: "mode-a" },
        ],
      },
    });
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-153",
        verifierMode: "standalone",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
      onSave: (payload) => { savedPayload = payload; },
    });
    await renderTeam();

    const inputCell = (row: string, key: string) =>
      bodyEl().querySelector<HTMLInputElement>(`[data-external-seat-cell="ext-seat:${row}:${key}"]`)!;
    const selectCell = (row: string, key: string) =>
      bodyEl().querySelector<HTMLSelectElement>(`[data-external-seat-cell="ext-seat:${row}:${key}"]`)!;

    const archIdx = syncedRowIndex("architect");
    const verIdx = syncedRowIndex("verifier");
    expect(archIdx).not.toBeNull();
    expect(verIdx).not.toBeNull();

    // 两行同步行仅锁定职位列：职位 disabled，代号列保持可编辑（stage176）
    expect(inputCell(archIdx!, "name").value).toBe("arch1");
    expect(inputCell(archIdx!, "name").readOnly).toBe(false);
    expect(selectCell(archIdx!, "position").value).toBe("architect");
    expect(selectCell(archIdx!, "position").disabled).toBe(true);
    expect(inputCell(verIdx!, "name").value).toBe("ver1");
    expect(inputCell(verIdx!, "name").readOnly).toBe(false);
    expect(selectCell(verIdx!, "position").value).toBe("verifier");
    expect(selectCell(verIdx!, "position").disabled).toBe(true);

    // 其余插件声明列不再因整行同步被禁用：布尔开关、下拉框、文本框均可编辑
    expect(inputCell(archIdx!, "defaultTrueFlag").type).toBe("checkbox");
    expect(inputCell(archIdx!, "defaultTrueFlag").disabled).toBe(false);
    expect(inputCell(archIdx!, "defaultTrueFlag").checked).toBe(true);
    expect(inputCell(verIdx!, "defaultTrueFlag").disabled).toBe(false);
    expect(inputCell(verIdx!, "defaultTrueFlag").checked).toBe(true);
    expect(selectCell(archIdx!, "mode").disabled).toBe(false);
    expect(selectCell(verIdx!, "mode").disabled).toBe(false);
    expect(inputCell(archIdx!, "engine").readOnly).toBe(false);
    expect(inputCell(archIdx!, "engine").disabled).toBe(false);
    expect(inputCell(verIdx!, "engine").readOnly).toBe(false);
    expect(inputCell(verIdx!, "engine").disabled).toBe(false);

    // 点击两行布尔开关均可从 true 切换为 false
    await act(async () => { inputCell(archIdx!, "defaultTrueFlag").click(); });
    await flush();
    await act(async () => { inputCell(verIdx!, "defaultTrueFlag").click(); });
    await flush();
    expect(inputCell(archIdx!, "defaultTrueFlag").checked).toBe(false);
    expect(inputCell(verIdx!, "defaultTrueFlag").checked).toBe(false);

    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === en["team.action.save"],
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    const extPlugins = savedPayload!.externalPlugins as Array<{
      externalSeats: Array<Record<string, unknown>>;
    }>;
    expect(extPlugins).toHaveLength(1);
    const seatsOut = extPlugins[0]!.externalSeats;
    const archOut = seatsOut.find((s) => s.position === "architect")!;
    const verOut = seatsOut.find((s) => s.position === "verifier")!;
    expect(archOut).toBeDefined();
    expect(verOut).toBeDefined();
    expect(archOut.defaultTrueFlag).toBe(false);
    expect(typeof archOut.defaultTrueFlag).toBe("boolean");
    expect(verOut.defaultTrueFlag).toBe(false);
    expect(typeof verOut.defaultTrueFlag).toBe("boolean");
  });

  it("TeamConfigModal applies generic readOnly to boolean, enum and text seat columns while controls stay editable", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    const plugin = makeSeatPlugin({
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
        { key: "engine", title: "Engine", type: "string", default: "engine-y" },
        { key: "lockedFlag", title: "Locked Flag", type: "boolean", default: true, readOnly: true },
        { key: "freeFlag", title: "Free Flag", type: "boolean", default: true },
        {
          key: "lockedMode",
          title: "Locked Mode",
          type: "string",
          enum: ["mode-a", "mode-b"],
          default: "mode-a",
          readOnly: true,
        },
        {
          key: "freeMode",
          title: "Free Mode",
          type: "string",
          enum: ["mode-a", "mode-b"],
          default: "mode-a",
        },
        { key: "lockedText", title: "Locked Text", type: "string", default: "locked-val", readOnly: true },
        { key: "freeText", title: "Free Text", type: "string", default: "free-val" },
      ],
      initialState: {
        enabled: true,
        config: {},
        seats: [
          {
            name: "ops1",
            position: "supervisor",
            engine: "engine-y",
            lockedFlag: true,
            freeFlag: true,
            lockedMode: "mode-a",
            freeMode: "mode-a",
            lockedText: "locked-val",
            freeText: "free-val",
          },
        ],
      },
    });
    installTeamFetch({
      detail: () => ({
        initialized: true,
        rosterHash: "hash-153",
        verifierMode: "leader",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: {},
        subclis: [],
      }),
      plugins: () => [plugin],
      onSave: (payload) => { savedPayload = payload; },
    });
    await renderTeam();

    const inputCell = (key: string) =>
      bodyEl().querySelector<HTMLInputElement>(`[data-external-seat-cell="ext-seat:0:${key}"]`)!;
    const selectCell = (key: string) =>
      bodyEl().querySelector<HTMLSelectElement>(`[data-external-seat-cell="ext-seat:0:${key}"]`)!;

    // readOnly:true 复选框 disabled，点击值不变；对照组可正常切换
    expect(inputCell("lockedFlag").type).toBe("checkbox");
    expect(inputCell("lockedFlag").disabled).toBe(true);
    expect(inputCell("lockedFlag").checked).toBe(true);
    await act(async () => { inputCell("lockedFlag").click(); });
    await flush();
    expect(inputCell("lockedFlag").checked).toBe(true);

    expect(inputCell("freeFlag").disabled).toBe(false);
    expect(inputCell("freeFlag").checked).toBe(true);
    await act(async () => { inputCell("freeFlag").click(); });
    await flush();
    expect(inputCell("freeFlag").checked).toBe(false);

    // readOnly:true 下拉框 disabled；对照组可改选
    expect(selectCell("lockedMode").disabled).toBe(true);
    expect(selectCell("lockedMode").value).toBe("mode-a");
    expect(selectCell("freeMode").disabled).toBe(false);
    expect(selectCell("freeMode").value).toBe("mode-a");
    await act(async () => {
      const freeMode = selectCell("freeMode");
      const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(freeMode), "value")?.set;
      setter?.call(freeMode, "mode-b");
      freeMode.dispatchEvent(new Event("input", { bubbles: true }));
      freeMode.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await flush();
    expect(selectCell("freeMode").value).toBe("mode-b");
    expect(selectCell("lockedMode").value).toBe("mode-a");

    // readOnly:true 文本框 readOnly；对照组可正常编辑
    expect(inputCell("lockedText").readOnly).toBe(true);
    expect(inputCell("lockedText").value).toBe("locked-val");
    expect(inputCell("freeText").readOnly).toBe(false);
    expect(inputCell("freeText").disabled).toBe(false);
    await act(async () => { setInputValue(inputCell("freeText"), "changed-val"); });
    await flush();
    expect(inputCell("freeText").value).toBe("changed-val");
    expect(inputCell("lockedText").value).toBe("locked-val");

    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === en["team.action.save"],
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    const extPlugins = savedPayload!.externalPlugins as Array<{
      externalSeats: Array<Record<string, unknown>>;
    }>;
    const seatsOut = extPlugins[0]!.externalSeats;
    const rowOut = seatsOut.find((s) => s.name === "ops1")!;
    expect(rowOut).toBeDefined();
    expect(rowOut.lockedFlag).toBe(true);
    expect(rowOut.freeFlag).toBe(false);
    expect(rowOut.lockedMode).toBe("mode-a");
    expect(rowOut.freeMode).toBe("mode-b");
    expect(rowOut.lockedText).toBe("locked-val");
    expect(rowOut.freeText).toBe("changed-val");
  });
});
