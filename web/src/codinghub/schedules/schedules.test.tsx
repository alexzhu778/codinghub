import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import { openPage, reactProps, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { SchedulesModal, type WorkspaceEntry } from "./SchedulesModal.tsx";
import type { ScheduleTask } from "./api.ts";

const WORKSPACE: WorkspaceEntry = {
  id: "ws-1",
  dir: "/tmp/proj",
  name: "Proj",
  kind: "project",
};

const TASK1: ScheduleTask = {
  id: "s1",
  name: "Daily standup",
  to: "leader",
  message: "Standup now",
  enabled: true,
  trigger: { kind: "daily", hour: 9, minute: 30 },
  nextRunAt: "2026-12-12 09:30",
  lastRunAt: "2026-12-11 09:30",
  lastStatus: "ok",
  runCount: 3,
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

describe("SchedulesModal (AT3)", () => {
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
      if (method === "GET" && url.startsWith("/_init/api/schedules?")) {
        return jsonResponse({
          ok: true,
          projectRoot: "/tmp/proj",
          recipients: ["leader", "supervisor"],
          tasks: [TASK1],
        });
      }
      if (method === "POST" && url === "/_init/api/schedules") {
        const task = body?.task as ScheduleTask;
        return jsonResponse({ ok: true, task: { ...task, id: "s2" }, tasks: [TASK1, { ...task, id: "s2" }] });
      }
      if (method === "POST" && url === "/_init/api/schedules/toggle") {
        return jsonResponse({ ok: true, tasks: [{ ...TASK1, enabled: body?.enabled }] });
      }
      if (method === "POST" && url === "/_init/api/schedules/run-now") {
        return jsonResponse({ ok: true, mailId: "mail-9", task: { ...TASK1, lastStatus: "ok" } });
      }
      if (method === "POST" && url === "/_init/api/schedules/delete") {
        return jsonResponse({ ok: true, tasks: [] });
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
        children: createElement(SchedulesModal, {
          workspace: WORKSPACE,
          onClose: () => {},
          watching,
        }),
      }),
    );
    await flush();
  };

  const buttonByAction = (action: string): HTMLButtonElement =>
    document.querySelector<HTMLButtonElement>(`[data-sched-action="${action}"]`)!;

  // 根目录运行（无 web/bunfig.toml 预加载）时 DOM input/change 事件不触发 React onChange，
  // 故设置 DOM 值后直接调 onChange 处理器（page.fixture 的 reactProps 既定用法），与在 web/ 下运行等价。
  const setFieldValue = async (el: HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement, value: string) => {
    const win = page.window as unknown as {
      HTMLInputElement: { prototype: HTMLInputElement };
      HTMLTextAreaElement: { prototype: HTMLTextAreaElement };
      HTMLSelectElement: { prototype: HTMLSelectElement };
    };
    const proto =
      el.tagName === "TEXTAREA" ? win.HTMLTextAreaElement.prototype
      : el.tagName === "SELECT" ? win.HTMLSelectElement.prototype
      : win.HTMLInputElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(el, value);
      (reactProps(el).onChange as ((event: { target: typeof el }) => void) | undefined)?.({ target: el });
    });
    await flush();
  };

  const setSelect = async (selector: string, value: string) => {
    // <select> 元素上无 __reactProps$ 键可用，改用原型设值 + change 事件驱动（委托路径与 input 不同）。
    const sel = document.querySelector<HTMLSelectElement>(selector)!;
    const proto = (page.window as unknown as { HTMLSelectElement: { prototype: HTMLSelectElement } }).HTMLSelectElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(sel, value);
      sel.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();
  };

  it("loads the list from GET /_init/api/schedules?dir=", async () => {
    await renderModal();
    expect(calls[0]?.method).toBe("GET");
    expect(calls[0]?.url).toBe("/_init/api/schedules?dir=%2Ftmp%2Fproj");
    const text = document.body!.textContent ?? "";
    expect(text).toContain("Daily standup");
    expect(text).toContain("Standup now");
    expect(text).toContain("Daily 09:30");
  });

  it("saves a new schedule via POST /_init/api/schedules with { dir, task }", async () => {
    await renderModal();
    await act(async () => { buttonByAction("new").click(); });
    await flush();

    const nameInput = document.querySelector<HTMLInputElement>('[data-sched-field="name"]')!;
    await setFieldValue(nameInput, "Nightly review");
    const messageInput = document.querySelector<HTMLTextAreaElement>('[data-sched-field="message"]')!;
    await setFieldValue(messageInput, "Please review the diff");
    await setSelect('[data-sched-field="recipient"]', "supervisor");
    await setSelect('[data-sched-field="triggerKind"]', "daily");
    const timeInput = document.querySelector<HTMLInputElement>('[data-sched-field="time"]')!;
    await setFieldValue(timeInput, "08:15");

    await act(async () => { buttonByAction("save").click(); });
    await flush();

    const saveCall = calls.find((c) => c.method === "POST" && c.url === "/_init/api/schedules");
    expect(saveCall).toBeDefined();
    expect(saveCall!.body?.dir).toBe("/tmp/proj");
    expect(saveCall!.body?.task).toEqual({
      name: "Nightly review",
      to: "supervisor",
      message: "Please review the diff",
      trigger: { kind: "daily", hour: 8, minute: 15 },
      enabled: true,
    });
    expect(document.body!.textContent ?? "").toContain("Nightly review");
  });

  it("toggles enabled via POST /_init/api/schedules/toggle", async () => {
    await renderModal();
    const toggle = document.querySelector<HTMLInputElement>('[data-sched-toggle="s1"]')!;
    expect(toggle.checked).toBe(true);
    await act(async () => { toggle.click(); });
    await flush();

    const toggleCall = calls.find((c) => c.url === "/_init/api/schedules/toggle");
    expect(toggleCall?.method).toBe("POST");
    expect(toggleCall?.body).toEqual({ dir: "/tmp/proj", id: "s1", enabled: false });
  });

  it("runs now via POST /_init/api/schedules/run-now", async () => {
    await renderModal();
    await act(async () => { buttonByAction("run-now").click(); });
    await flush();

    const runCall = calls.find((c) => c.url === "/_init/api/schedules/run-now");
    expect(runCall?.method).toBe("POST");
    expect(runCall?.body).toEqual({ dir: "/tmp/proj", id: "s1" });
    expect(document.body!.textContent ?? "").toContain("mail-9");
  });

  it("deletes via POST /_init/api/schedules/delete only after inline confirm", async () => {
    await renderModal();
    await act(async () => { buttonByAction("delete").click(); });
    await flush();
    expect(calls.some((c) => c.url === "/_init/api/schedules/delete")).toBe(false);
    expect(document.querySelector('[data-sched-delete-confirm="s1"]')).not.toBeNull();

    await act(async () => { buttonByAction("delete-confirm").click(); });
    await flush();
    const deleteCall = calls.find((c) => c.url === "/_init/api/schedules/delete");
    expect(deleteCall?.method).toBe("POST");
    expect(deleteCall?.body).toEqual({ dir: "/tmp/proj", id: "s1" });
    expect(document.body!.textContent ?? "").toContain("Daily standup");
  });

  it("hides write actions in watching mode", async () => {
    await renderModal(true);
    expect(document.querySelector('[data-sched-action="new"]')).toBeNull();
    expect(document.querySelector('[data-sched-action="run-now"]')).toBeNull();
    expect(document.querySelector('[data-sched-action="edit"]')).toBeNull();
    expect(document.querySelector('[data-sched-action="delete"]')).toBeNull();
    expect(document.querySelector<HTMLInputElement>('[data-sched-toggle="s1"]')!.disabled).toBe(true);
    expect(document.body!.textContent ?? "").toContain("Daily standup");
  });

  it("S2: 经 Portal 挂到 document.body（data-ch-modal=1）且 visualViewport 键盘收缩时聚焦输入框滚入可视区", async () => {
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
    expect(dialog.getAttribute("data-ch-schedules-dialog")).toBe("1");
    const scrim = doc.querySelector<HTMLElement>('[data-ch-modal-scrim="1"]')!;
    expect(scrim.getAttribute("data-ch-schedules-backdrop")).toBe("1");

    // 打开新建表单，聚焦名称输入框
    await act(async () => { buttonByAction("new").click(); });
    await flush();
    const input = doc.querySelector<HTMLInputElement>('[data-sched-field="name"]')!;
    expect(input).not.toBeNull();

    dialog.getBoundingClientRect = () =>
      ({ top: 12, bottom: 408, left: 12, right: 378, width: 366, height: 396, x: 12, y: 12, toJSON() {} }) as DOMRect;
    let scrolledIntoViewCount = 0;
    input.scrollIntoView = () => { scrolledIntoViewCount += 1; };
    input.getBoundingClientRect = () => {
      const top = 520 - dialog.scrollTop;
      return { top, bottom: top + 40, left: 24, right: 354, width: 330, height: 40, x: 24, y: top, toJSON() {} } as DOMRect;
    };

    await act(async () => {
      input.focus();
      input.dispatchEvent(new page.window.FocusEvent("focusin", { bubbles: true }) as unknown as Event);
    });
    dialog.scrollTop = 0;
    scrolledIntoViewCount = 0;

    await act(async () => {
      document.documentElement.setAttribute("data-keyboard", "");
      document.documentElement.style.setProperty("--app-height", "420px");
      await new Promise((r) => setTimeout(r, 0));
    });
    await flush();

    expect(scrim.getAttribute("data-keyboard-open")).toBe("1");
    expect(scrolledIntoViewCount).toBeGreaterThan(0);
    const rectAfter = input.getBoundingClientRect();
    expect(rectAfter.bottom).toBeLessThanOrEqual(408);
    expect(rectAfter.top).toBeGreaterThanOrEqual(12);
  });
});
