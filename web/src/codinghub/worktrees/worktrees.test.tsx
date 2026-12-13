import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { WorktreeCleanupModal, type WorkspaceEntry } from "./WorktreeCleanupModal.tsx";

const WORKSPACE: WorkspaceEntry = {
  id: "ws-1",
  dir: "/tmp/proj",
  name: "Proj",
  kind: "project",
};

const MiB = 1024 * 1024;

const SNAPSHOT = {
  ok: true,
  projectRoot: "/tmp/proj",
  summary: {
    totalJobs: 2,
    runningCount: 1,
    activeWorktreeCount: 2,
    orphanWorktreeCount: 1,
    protectedCount: 1,
  },
  storage: {
    worktreesBytes: 5 * MiB,
    cargoTargetBytes: 2 * MiB,
    totalBytes: 7 * MiB,
  },
  jobs: [
    {
      job: "subcli1-aaa",
      title: "Fix thing",
      role: "write",
      subcli: "worker",
      parentName: "leader",
      status: "running",
      branch: "subcli/subcli1-aaa",
      worktreePort: 7319,
      worktreeExists: true,
      worktreeBytes: 3 * MiB,
      changedFiles: ["src/a.ts", "src/b.ts"],
      diffStat: " src/a.ts | 2 ++\n src/b.ts | 1 +\n 2 files changed",
      protected: true,
      createdAt: "2026-12-11T10:00:00.000Z",
    },
    {
      job: "subcli1-bbb",
      title: "Merged job",
      role: "write",
      status: "merged",
      branch: "subcli/subcli1-bbb",
      worktreeExists: false,
      worktreeBytes: 0,
      changedFiles: [],
      diffStat: "",
      protected: false,
      createdAt: "2026-12-10T10:00:00.000Z",
    },
  ],
  orphanWorktrees: [
    { name: "orphan-1", path: "/tmp/proj/work/subcli/worktrees/orphan-1", bytes: 1 * MiB, mtime: "2026-12-01T10:00:00.000Z" },
  ],
};

interface RecordedCall {
  url: string;
  method: string;
  body: Record<string, unknown> | null;
}

function jsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

describe("WorktreeCleanupModal (AT4)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let calls: RecordedCall[];

  beforeEach(() => {
    page = openPage("https://codinghub.example/");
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
    calls = [];
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      const method = init?.method ?? "GET";
      const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : null;
      calls.push({ url, method, body });
      if (method === "GET" && url.startsWith("/_init/api/subcli/worktrees?")) {
        return jsonResponse(SNAPSHOT);
      }
      if (method === "POST" && url === "/_init/api/subcli/gc") {
        return jsonResponse({ ok: true, days: 7, stdout: "gc done", snapshot: SNAPSHOT });
      }
      return jsonResponse({ ok: false, error: `unexpected ${method} ${url}` }, 404);
    }) as unknown as typeof fetch;
  });

  afterEach(async () => {
    await page.close();
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    descriptors.clear();
  });

  const flush = async () => {
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
  };

  const renderModal = async (watching = false) => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(WorktreeCleanupModal, {
          workspace: WORKSPACE,
          onClose: () => {},
          watching,
        }),
      }),
    );
    await flush();
  };

  it("shows summary metrics and job/orphan cards from GET /_init/api/subcli/worktrees", async () => {
    await renderModal();
    expect(calls[0]?.method).toBe("GET");
    expect(calls[0]?.url).toBe("/_init/api/subcli/worktrees?dir=%2Ftmp%2Fproj");

    const text = document.body!.textContent ?? "";
    // 汇总：活跃 / 孤儿 / 受保护 / 体积 / cargo-target / 总体积
    expect(text).toContain("Active worktrees");
    expect(text).toContain("Orphan folders");
    expect(text).toContain("Protected");
    expect(text).toContain("Worktrees size");
    expect(text).toContain("5.00 MiB");
    expect(text).toContain("cargo-target size");
    expect(text).toContain("2.00 MiB");
    expect(text).toContain("Total size");
    expect(text).toContain("7.00 MiB");

    // 卡片：分支 / 状态 / 体积 / 改动摘要
    const card = document.querySelector('[data-wt-job="subcli1-aaa"]')!;
    expect(card).not.toBeNull();
    const cardText = card.textContent ?? "";
    expect(cardText).toContain("subcli/subcli1-aaa");
    expect(cardText).toContain("running");
    expect(cardText).toContain("3.00 MiB");
    expect(cardText).toContain("2 changed file(s)");

    expect(document.querySelector('[data-orphan-worktree="orphan-1"]')).not.toBeNull();
    expect(text).toContain("orphan-1");
  });

  it("expands diff details on demand", async () => {
    await renderModal();
    expect(document.body!.textContent ?? "").not.toContain("2 files changed");

    const toggle = document.querySelector<HTMLButtonElement>('[data-wt-action="toggle-details"]')!;
    await act(async () => { toggle.click(); });
    await flush();

    const text = document.body!.textContent ?? "";
    expect(text).toContain("2 files changed");
    expect(text).toContain("src/a.ts");
    expect(text).toContain("src/b.ts");
  });

  it("requires a second confirmation before POST /_init/api/subcli/gc", async () => {
    await renderModal();
    const gcButton = document.querySelector<HTMLButtonElement>('[data-wt-action="gc"]')!;
    await act(async () => { gcButton.click(); });
    await flush();

    // 点一次只出现确认条，绝不发请求
    expect(calls.some((c) => c.url === "/_init/api/subcli/gc")).toBe(false);
    expect(document.querySelector('[data-wt-gc-confirm="1"]')).not.toBeNull();

    const confirmButton = document.querySelector<HTMLButtonElement>('[data-wt-action="gc-confirm"]')!;
    await act(async () => { confirmButton.click(); });
    await flush();

    const gcCall = calls.find((c) => c.url === "/_init/api/subcli/gc");
    expect(gcCall?.method).toBe("POST");
    expect(gcCall?.body).toEqual({ dir: "/tmp/proj" });
    expect(document.body!.textContent ?? "").toContain("Safe cleanup done");
  });

  it("hides the cleanup button in watching mode", async () => {
    await renderModal(true);
    expect(document.querySelector('[data-wt-action="gc"]')).toBeNull();
    expect(document.querySelector('[data-wt-gc-confirm="1"]')).toBeNull();
    expect(document.body!.textContent ?? "").toContain("subcli1-aaa");
  });

  it("S2: 经 Portal 挂到 document.body（data-ch-modal=1）且 visualViewport 收缩时退到键盘上方", async () => {
    // 本弹窗无文本输入框：键盘场景适配为断言遮罩随 visualViewport 收缩、聚焦控件仍在弹窗内。
    const vvListeners = new Map<string, Set<() => void>>();
    const vv = {
      width: 390, height: 844, offsetTop: 0, offsetLeft: 0, pageTop: 0, pageLeft: 0, scale: 1,
      addEventListener(type: string, cb: () => void) {
        if (!vvListeners.has(type)) vvListeners.set(type, new Set());
        vvListeners.get(type)!.add(cb);
      },
      removeEventListener(type: string, cb: () => void) { vvListeners.get(type)?.delete(cb); },
      dispatch(type: string) { vvListeners.get(type)?.forEach((cb) => cb()); },
    };
    Object.defineProperty(page.window, "innerHeight", { configurable: true, value: 844 });
    Object.defineProperty(page.window, "visualViewport", { configurable: true, value: vv });

    await renderModal();

    const doc = document;
    const dialog = doc.querySelector<HTMLElement>('[data-ch-modal="1"]')!;
    expect(dialog).not.toBeNull();
    expect(doc.body.contains(dialog)).toBe(true);
    expect(page.container.contains(dialog)).toBe(false);
    expect(dialog.getAttribute("role")).toBe("dialog");
    expect(dialog.getAttribute("data-ch-worktrees-dialog")).toBe("1");
    const scrim = doc.querySelector<HTMLElement>('[data-ch-modal-scrim="1"]')!;
    expect(scrim.getAttribute("data-ch-worktrees-backdrop")).toBe("1");
    expect(doc.querySelector("input")).toBeNull();

    const refresh = doc.querySelector<HTMLButtonElement>('[data-wt-action="refresh"]')!;
    expect(refresh).not.toBeNull();
    await act(async () => { refresh.focus(); });
    expect(doc.activeElement).toBe(refresh);

    await act(async () => {
      doc.documentElement.setAttribute("data-keyboard", "");
      doc.documentElement.style.setProperty("--app-height", "420px");
      await new Promise((r) => setTimeout(r, 0));
    });
    await flush();

    expect(scrim.getAttribute("data-keyboard-open")).toBe("1");
    expect(dialog.contains(doc.activeElement)).toBe(true);
  });
});
