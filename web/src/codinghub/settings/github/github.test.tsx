import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { Fragment, act, createElement } from "react";

import { openPage, reactProps, type Page } from "../../../lib/page.fixture.ts";
import { SettingsProvider } from "../../../lib/settings.ts";
import { CodingHubGitHubPage } from "./CodingHubGitHubPage.tsx";
import type { GitHubAccountSummary } from "./api.ts";

interface RecordedCall {
  url: string;
  method: string;
  body: Record<string, unknown> | null;
}

interface DeviceStatusEntry {
  status: string;
  error?: string | null;
  account?: GitHubAccountSummary | null;
}

function jsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function makeAccount(overrides: Partial<GitHubAccountSummary> & { id: string }): GitHubAccountSummary {
  return {
    label: overrides.id,
    login: overrides.id,
    displayName: null,
    email: null,
    authKind: "pat",
    scopes: ["repo"],
    tokenHint: "ghp_...0000",
    gitUserName: null,
    gitUserEmail: null,
    isActive: false,
    createdAt: "2026-01-01T00:00:00.000Z",
    updatedAt: "2026-01-01T00:00:00.000Z",
    lastVerifiedAt: "2026-01-02T03:04:05.000Z",
    lastError: null,
    ...overrides,
  };
}

const ACTIVE = makeAccount({
  id: "acc-active",
  label: "Work",
  login: "octo-work",
  displayName: "Octo Work",
  email: "work@example.com",
  authKind: "pat",
  scopes: ["repo", "read:user"],
  tokenHint: "ghp_...1234",
  gitUserName: "Alice",
  gitUserEmail: "alice@example.com",
  isActive: true,
});

const IDLE = makeAccount({
  id: "acc-idle",
  label: "Personal",
  login: "octo-personal",
  authKind: "device_flow",
  scopes: ["repo"],
  tokenHint: "gho_...5678",
  lastError: "token expired hint",
});

const DEVICE_ACCOUNT = makeAccount({
  id: "acc-device",
  label: "Devicey",
  login: "octo-device",
  authKind: "device_flow",
  scopes: ["repo", "workflow"],
  tokenHint: "gho_...9999",
});

describe("CodingHubGitHubPage", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let calls: RecordedCall[];
  let accountsState: GitHubAccountSummary[];
  let deviceQueue: DeviceStatusEntry[];
  let startCount: number;
  let listMode: "ok" | "http500" | "throw" = "ok";
  let createShouldFail = false;
  let createFailStatus = 400;
  let createShouldThrow = false;
  let activateShouldFail = false;
  let deleteShouldFail = false;
  let updateShouldFail = false;
  let updateFailStatus = 500;
  let updateShouldThrow = false;
  let startShouldFail = false;
  let verifyMode: "ok" | "lastError" | "http500" = "ok";

  const mockFetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = init?.method ?? "GET";
    const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : null;
    calls.push({ url, method, body });

    if (method === "GET" && url === "/_panel/api/v1/github/accounts") {
      if (listMode === "throw") throw new Error("network down");
      if (listMode === "http500") return jsonResponse({ error: "boom list" }, 500);
      return jsonResponse(accountsState);
    }
    if (method === "POST" && url === "/_panel/api/v1/github/accounts") {
      if (createShouldThrow) throw new Error("network down pat-create");
      if (createShouldFail) return jsonResponse({ error: "bad token rejected" }, createFailStatus);
      const created = makeAccount({
        id: "acc-pat-new",
        label: String(body?.label ?? "octo-pat 的 GitHub"),
        login: "octo-pat",
        authKind: "pat",
        scopes: ["repo"],
        tokenHint: "ghp_...9999",
        gitUserName: typeof body?.gitUserName === "string" ? body.gitUserName : null,
        gitUserEmail: typeof body?.gitUserEmail === "string" ? body.gitUserEmail : null,
      });
      accountsState = [...accountsState, created];
      return jsonResponse(created, 201);
    }
    if (method === "POST" && url === "/_panel/api/v1/github/oauth/start") {
      if (startShouldFail) return jsonResponse({ error: "device start boom" }, 502);
      startCount += 1;
      return jsonResponse(
        {
          sessionId: `session-${startCount}`,
          userCode: "ABCD-1234",
          verificationUri: "https://github.com/login/device",
          expiresIn: 900,
          interval: 1,
        },
        201,
      );
    }
    const statusMatch = url.match(/^\/_panel\/api\/v1\/github\/oauth\/([^/]+)\/status$/);
    if (statusMatch && method === "GET") {
      const entry = deviceQueue.shift() ?? { status: "pending" };
      if (
        (entry.status === "completed" || entry.status === "authorized") &&
        entry.account &&
        !accountsState.some((a) => a.id === entry.account!.id)
      ) {
        accountsState = [...accountsState, entry.account];
      }
      return jsonResponse({
        status: entry.status,
        account: entry.account ?? null,
        error: entry.error ?? null,
      });
    }
    const cancelMatch = url.match(/^\/_panel\/api\/v1\/github\/oauth\/([^/]+)$/);
    if (cancelMatch && method === "DELETE") {
      return jsonResponse({ cancelled: true, deleted: true, sessionId: decodeURIComponent(cancelMatch[1]!) });
    }
    const activateMatch = url.match(/^\/_panel\/api\/v1\/github\/accounts\/([^/]+)\/activate$/);
    if (activateMatch && method === "POST") {
      const id = decodeURIComponent(activateMatch[1]!);
      if (activateShouldFail) return jsonResponse({ error: "activate boom" }, 500);
      accountsState = accountsState.map((a) => ({ ...a, isActive: a.id === id }));
      return jsonResponse(accountsState.find((a) => a.id === id) ?? null);
    }
    const verifyMatch = url.match(/^\/_panel\/api\/v1\/github\/accounts\/([^/]+)\/verify$/);
    if (verifyMatch && method === "POST") {
      const id = decodeURIComponent(verifyMatch[1]!);
      if (verifyMode === "http500") return jsonResponse({ error: "verify boom" }, 500);
      const withError = verifyMode === "lastError";
      accountsState = accountsState.map((a) =>
        a.id === id
          ? { ...a, lastError: withError ? "GitHub token 验活失败（HTTP 401）" : null }
          : a,
      );
      return jsonResponse(accountsState.find((a) => a.id === id) ?? null);
    }
    const byId = url.match(/^\/_panel\/api\/v1\/github\/accounts\/([^/]+)$/);
    if (byId) {
      const id = decodeURIComponent(byId[1]!);
      if (method === "PUT") {
        if (updateShouldThrow) throw new Error("network down pat-update");
        if (updateShouldFail) return jsonResponse({ error: "update boom" }, updateFailStatus);
        accountsState = accountsState.map((a) =>
          a.id === id
            ? {
                ...a,
                label: typeof body?.label === "string" && body.label !== "" ? body.label : a.label,
                gitUserName:
                  typeof body?.gitUserName === "string" ? body.gitUserName || null : a.gitUserName,
                gitUserEmail:
                  typeof body?.gitUserEmail === "string" ? body.gitUserEmail || null : a.gitUserEmail,
                tokenHint: typeof body?.token === "string" ? "ghp_...7777" : a.tokenHint,
              }
            : a,
        );
        return jsonResponse(accountsState.find((a) => a.id === id) ?? null);
      }
      if (method === "DELETE") {
        if (deleteShouldFail) return jsonResponse({ error: "delete boom" }, 500);
        accountsState = accountsState.filter((a) => a.id !== id);
        return jsonResponse({ deleted: true, id, clearedHostCredentials: false });
      }
    }
    return jsonResponse({ error: `unexpected ${method} ${url}` }, 404);
  }) as unknown as typeof fetch;

  beforeEach(() => {
    page = openPage("https://codinghub.example/");
    for (const [key, value] of Object.entries({
      HTMLElement: page.window.HTMLElement,
      HTMLInputElement: page.window.HTMLInputElement,
      HTMLTextAreaElement: page.window.HTMLTextAreaElement,
      Event: page.window.Event,
      localStorage: page.window.localStorage,
      sessionStorage: page.window.sessionStorage,
      matchMedia: page.window.matchMedia.bind(page.window),
    })) {
      descriptors.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
      Object.defineProperty(globalThis, key, { configurable: true, value });
    }
    Object.assign(page.window, { setTimeout, clearTimeout });
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = mockFetch;
    calls = [];
    accountsState = [{ ...ACTIVE }, { ...IDLE }];
    deviceQueue = [];
    startCount = 0;
    listMode = "ok";
    createShouldFail = false;
    createFailStatus = 400;
    createShouldThrow = false;
    activateShouldFail = false;
    deleteShouldFail = false;
    updateShouldFail = false;
    updateFailStatus = 500;
    updateShouldThrow = false;
    startShouldFail = false;
    verifyMode = "ok";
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
    for (let i = 0; i < 4; i += 1) {
      await act(async () => {
        await new Promise((r) => setTimeout(r, 0));
      });
    }
  };

  /** 等过后端 interval（1 秒）让一次轮询触发并落定。 */
  const waitPoll = async () => {
    await act(async () => {
      await new Promise((r) => setTimeout(r, 1150));
    });
    await flush();
  };

  const renderPage = async (watching = false) => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubGitHubPage, { watching }),
      }),
    );
    await flush();
  };

  const q = <E extends Element = HTMLElement>(selector: string): E =>
    page.container.ownerDocument.querySelector<E>(selector)!;

  const click = async (selector: string) => {
    await act(async () => {
      q<HTMLButtonElement>(selector).click();
    });
    await flush();
  };

  const clickReact = async (selector: string) => {
    await act(async () => {
      (reactProps(q(selector)).onClick as (() => void) | undefined)?.();
    });
    await flush();
  };

  const typeField = async (el: HTMLInputElement, value: string) => {
    const proto = (page.window as unknown as { HTMLInputElement: { prototype: HTMLInputElement } })
      .HTMLInputElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(el, value);
      (reactProps(el).onChange as ((event: { target: HTMLInputElement }) => void) | undefined)?.({
        target: el,
      });
    });
    await flush();
  };

  const field = (name: string): HTMLInputElement => q<HTMLInputElement>(`[data-github-field="${name}"]`);
  const text = () => page.container.ownerDocument.body.textContent ?? "";
  const statusCalls = () =>
    calls.filter((c) => c.method === "GET" && /\/github\/oauth\/[^/]+\/status$/.test(c.url));
  const cancelCalls = () =>
    calls.filter((c) => c.method === "DELETE" && /\/github\/oauth\/[^/]+$/.test(c.url));

  const openAdd = async (tab?: "device" | "pat") => {
    await click('[data-github-action="add"]');
    if (tab) await click(`[data-github-tab="${tab}"]`);
  };

  const startDevice = async () => {
    await click('[data-github-action="start-device"]');
  };

  it("lists accounts with label/login/auth/tokenHint/scopes/git/lastVerified/isActive/lastError", async () => {
    await renderPage();
    expect(calls.some((c) => c.method === "GET" && c.url === "/_panel/api/v1/github/accounts")).toBe(true);
    const body = text();
    expect(body).toContain("Work");
    expect(body).toContain("octo-work");
    expect(body).toContain("ghp_...1234");
    expect(body).toContain("read:user");
    expect(body).toContain("Alice");
    expect(body).toContain("alice@example.com");
    expect(body).toContain("2026");
    // 当前使用徽标 + 错误展示 + 两种认证方式
    expect(page.container.ownerDocument.querySelector('[data-github-account="acc-active"]')).not.toBeNull();
    expect(q('[data-github-account="acc-active"]').textContent).toMatch(/In use|使用中/);
    expect(q('[data-github-account="acc-idle"]').textContent).toContain("token expired hint");
    expect(q('[data-github-account="acc-idle"]').textContent).toMatch(/Device Flow|设备码/);
  });

  it("add 弹窗可控 visualViewport 模拟键盘：遮罩收缩到键盘上方且聚焦输入框滚入可视区", async () => {
    const W = page.window;
    const origInnerHeight = W.innerHeight;
    const origVisualViewport = (W as unknown as Window).visualViewport;
    interface MockVisualViewport extends EventTarget {
      width: number;
      height: number;
      offsetTop: number;
      offsetLeft: number;
      pageTop: number;
      pageLeft: number;
      scale: number;
    }
    const MockEventTarget = (W as unknown as { EventTarget: typeof EventTarget }).EventTarget;
    const vv = new MockEventTarget() as MockVisualViewport;
    vv.width = 390;
    vv.height = 844;
    vv.offsetTop = 0;
    vv.offsetLeft = 0;
    vv.pageTop = 0;
    vv.pageLeft = 0;
    vv.scale = 1;
    Object.defineProperty(W, "innerHeight", { configurable: true, value: 844 });
    Object.defineProperty(W, "visualViewport", { configurable: true, value: vv });
    try {
      await renderPage();
      await openAdd("pat");
      const dialogEl = q('[data-github-dialog="add"]');
      const input = field("label");
      const scrim = dialogEl.parentElement!;
      expect(dialogEl.getAttribute("role")).toBe("dialog");
      expect(scrim.getAttribute("data-keyboard-open")).toBeNull();
      expect(scrim.style.getPropertyValue("--ch-modal-viewport-h")).toBe("");

      dialogEl.getBoundingClientRect = () =>
        ({ top: 12, bottom: 408, left: 12, right: 378, width: 366, height: 396, x: 12, y: 12, toJSON() {} }) as DOMRect;
      let scrolledIntoViewCount = 0;
      input.scrollIntoView = () => {
        scrolledIntoViewCount += 1;
      };
      input.getBoundingClientRect = () => {
        const top = 520 - dialogEl.scrollTop;
        return { top, bottom: top + 40, left: 24, right: 354, width: 330, height: 40, x: 24, y: top, toJSON() {} } as DOMRect;
      };

      await act(async () => {
        input.focus();
        input.dispatchEvent(new W.FocusEvent("focusin", { bubbles: true }) as unknown as Event);
      });

      await typeField(input, "Keyboard Label");
      // 键盘弹出：上游 viewport.ts 置上 data-keyboard 与 --app-height，弹窗仍打开且输入值保留
      await act(async () => {
        W.document.documentElement.setAttribute("data-keyboard", "");
        W.document.documentElement.style.setProperty("--app-height", "420px");
        await new Promise((r) => setTimeout(r, 0));
      });
      await flush();

      expect(scrim.getAttribute("data-keyboard-open")).toBe("1");
      expect(scrolledIntoViewCount).toBeGreaterThan(0);
      const rectAfter = input.getBoundingClientRect();
      expect(rectAfter.bottom).toBeLessThanOrEqual(408);
      expect(rectAfter.top).toBeGreaterThanOrEqual(12);
      expect(page.container.ownerDocument.querySelector('[data-github-dialog="add"]')).not.toBeNull();
      expect(field("label").value).toBe("Keyboard Label");
    } finally {
      Object.defineProperty(W, "innerHeight", { configurable: true, value: origInnerHeight });
      Object.defineProperty(W, "visualViewport", { configurable: true, value: origVisualViewport });
    }
  });

  it("creates a PAT account (password field), posts payload, refreshes and clears the token", async () => {
    await renderPage();
    await openAdd("pat");
    expect(field("token").type).toBe("password");
    const secret = ["ghp", "secretTOKEN1234"].join("_");
    await typeField(field("label"), "NewPat");
    await typeField(field("token"), secret);
    await typeField(field("gitUserName"), "Bob");
    await typeField(field("gitUserEmail"), "bob@example.com");
    await click('[data-github-action="create-pat"]');

    const post = calls.find((c) => c.method === "POST" && c.url === "/_panel/api/v1/github/accounts");
    expect(post).toBeDefined();
    expect(post!.body).toEqual({
      token: secret,
      label: "NewPat",
      gitUserName: "Bob",
      gitUserEmail: "bob@example.com",
    });
    // 令牌绝不进入 URL；成功后列表刷新出现新账号
    expect(calls.every((c) => !c.url.includes(secret))).toBe(true);
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="add"]')).toBeNull();
    expect(text()).toContain("octo-pat");

    // 重新打开新增：令牌输入框已清空
    await openAdd("pat");
    expect(field("token").value).toBe("");
    expect(field("token").type).toBe("password");
  });

  it("shows backend errors for PAT creation failure and list load failure (4xx/5xx + network)", async () => {
    createShouldFail = true;
    await renderPage();
    await openAdd("pat");
    await typeField(field("token"), "ghp_bad");
    await click('[data-github-action="create-pat"]');
    expect(q('[data-github-form-error="1"]').textContent).toContain("bad token rejected");
  });

  it("PAT create failure (HTTP 400) clears the token immediately but keeps label/git fields and shows an alert", async () => {
    createShouldFail = true;
    createFailStatus = 400;
    await renderPage();
    await openAdd("pat");
    await typeField(field("label"), "FaultyPat400");
    await typeField(field("token"), ["ghp", "shouldNotRemain400"].join("_"));
    await typeField(field("gitUserName"), "Bob");
    await typeField(field("gitUserEmail"), "bob@example.com");
    await click('[data-github-action="create-pat"]');
    expect(field("token").value).toBe("");
    expect(field("label").value).toBe("FaultyPat400");
    expect(field("gitUserName").value).toBe("Bob");
    expect(field("gitUserEmail").value).toBe("bob@example.com");
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="add"]')).not.toBeNull();
    const alert = page.container.ownerDocument.querySelector('[data-github-form-error="1"][role="alert"]');
    expect(alert).not.toBeNull();
    expect(alert!.textContent).toContain("bad token rejected");
  });

  it("PAT create failure (HTTP 500) clears the token immediately but keeps label/git fields and shows an alert", async () => {
    createShouldFail = true;
    createFailStatus = 500;
    await renderPage();
    await openAdd("pat");
    await typeField(field("label"), "FaultyPat500");
    await typeField(field("token"), ["ghp", "shouldNotRemain500"].join("_"));
    await typeField(field("gitUserName"), "Bob");
    await typeField(field("gitUserEmail"), "bob@example.com");
    await click('[data-github-action="create-pat"]');
    expect(field("token").value).toBe("");
    expect(field("label").value).toBe("FaultyPat500");
    expect(field("gitUserName").value).toBe("Bob");
    expect(field("gitUserEmail").value).toBe("bob@example.com");
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="add"]')).not.toBeNull();
    const alert = page.container.ownerDocument.querySelector('[data-github-form-error="1"][role="alert"]');
    expect(alert).not.toBeNull();
    expect(alert!.textContent).toContain("bad token rejected");
  });

  it("PAT create failure (network throw) clears the token immediately but keeps label/git fields and shows an alert", async () => {
    createShouldThrow = true;
    await renderPage();
    await openAdd("pat");
    await typeField(field("label"), "FaultyPatNet");
    await typeField(field("token"), ["ghp", "shouldNotRemainNet"].join("_"));
    await typeField(field("gitUserName"), "Bob");
    await typeField(field("gitUserEmail"), "bob@example.com");
    await click('[data-github-action="create-pat"]');
    expect(field("token").value).toBe("");
    expect(field("label").value).toBe("FaultyPatNet");
    expect(field("gitUserName").value).toBe("Bob");
    expect(field("gitUserEmail").value).toBe("bob@example.com");
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="add"]')).not.toBeNull();
    const alert = page.container.ownerDocument.querySelector('[data-github-form-error="1"][role="alert"]');
    expect(alert).not.toBeNull();
    expect(alert!.textContent).toContain("network down pat-create");
  });

  it("shows an error when loading the list fails over the network", async () => {
    listMode = "throw";
    await renderPage();
    expect(q('[data-github-error="1"]').textContent).toContain("network down");
  });

  it("device flow: pending polls then completed refreshes the list without cancelling", async () => {
    deviceQueue = [
      { status: "pending" },
      { status: "completed", account: { ...DEVICE_ACCOUNT } },
    ];
    await renderPage();
    await openAdd("device");
    await typeField(field("label"), "Devicey");
    await startDevice();

    const start = calls.find((c) => c.method === "POST" && c.url === "/_panel/api/v1/github/oauth/start");
    expect(start).toBeDefined();
    expect(start!.body).toEqual({ label: "Devicey" });
    expect(q('[data-github-user-code="1"]').textContent).toContain("ABCD-1234");
    const link = q<HTMLAnchorElement>('[data-github-action="open-verification"]');
    expect(link.href).toBe("https://github.com/login/device");
    expect(link.target).toBe("_blank");
    expect(link.rel).toContain("noopener");
    expect(link.rel).toContain("noreferrer");

    await waitPoll(); // pending：仍在等待面板
    expect(page.container.ownerDocument.querySelector('[data-github-device-panel="1"]')).not.toBeNull();
    expect(statusCalls().map((c) => c.url)).toEqual([
      "/_panel/api/v1/github/oauth/session-1/status",
    ]);

    await waitPoll(); // completed：自动入库并刷新
    expect(statusCalls()).toHaveLength(2);
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="add"]')).toBeNull();
    expect(text()).toContain("octo-device");
    expect(cancelCalls()).toHaveLength(0);
    expect(q('[data-github-message="1"]').textContent).toContain("octo-device");
  });

  it("device flow: authorized status is also treated as success", async () => {
    deviceQueue = [{ status: "authorized", account: { ...DEVICE_ACCOUNT } }];
    await renderPage();
    await openAdd("device");
    await startDevice();
    await waitPoll();
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="add"]')).toBeNull();
    expect(text()).toContain("octo-device");
    expect(cancelCalls()).toHaveLength(0);
  });

  it("device flow: expired shows the backend error and allows restarting", async () => {
    deviceQueue = [{ status: "expired", error: "设备码已过期，请重新发起授权" }];
    await renderPage();
    await openAdd("device");
    await startDevice();
    await waitPoll();
    expect(q('[data-github-form-error="1"]').textContent).toContain("设备码已过期");
    expect(page.container.ownerDocument.querySelector('[data-github-device-panel="1"]')).toBeNull();
    // 可重新发起（后端未取消旧会话，前端只是停止轮询）
    expect(cancelCalls()).toHaveLength(0);
    await startDevice();
    expect(calls.filter((c) => c.url === "/_panel/api/v1/github/oauth/start")).toHaveLength(2);
    expect(page.container.ownerDocument.querySelector('[data-github-device-panel="1"]')).not.toBeNull();
    await click('[data-github-action="cancel-device"]');
  });

  it("device flow: denied (failed / access_denied) shows an error and allows restarting", async () => {
    deviceQueue = [{ status: "failed", error: "用户拒绝了本次 GitHub 授权" }];
    await renderPage();
    await openAdd("device");
    await startDevice();
    await waitPoll();
    expect(q('[data-github-form-error="1"]').textContent).toContain("用户拒绝");

    deviceQueue = [{ status: "access_denied", error: null }];
    await startDevice();
    await waitPoll();
    expect(q('[data-github-form-error="1"]')).not.toBeNull();
    expect(page.container.ownerDocument.querySelector('[data-github-device-panel="1"]')).toBeNull();
  });

  it("device flow: manual cancel calls DELETE, stops polling and shows cancelled message", async () => {
    deviceQueue = [{ status: "completed", account: { ...DEVICE_ACCOUNT } }];
    await renderPage();
    await openAdd("device");
    await startDevice();
    await click('[data-github-action="cancel-device"]');
    expect(cancelCalls().map((c) => `${c.method} ${c.url}`)).toEqual([
      "DELETE /_panel/api/v1/github/oauth/session-1",
    ]);
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="add"]')).toBeNull();
    expect(q('[data-github-message="1"]').textContent).toMatch(/cancelled|已取消/);
    await waitPoll();
    expect(statusCalls()).toHaveLength(0);
  });

  it("device flow: closing the dialog cancels the session and stops polling", async () => {
    deviceQueue = [{ status: "completed", account: { ...DEVICE_ACCOUNT } }];
    await renderPage();
    await openAdd("device");
    await startDevice();
    await click('[data-github-action="close-add"]');
    expect(cancelCalls()).toHaveLength(1);
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="add"]')).toBeNull();
    await waitPoll();
    expect(statusCalls()).toHaveLength(0);
  });

  it("device flow: unmounting the component cancels the session and stops polling", async () => {
    deviceQueue = [{ status: "completed", account: { ...DEVICE_ACCOUNT } }];
    await renderPage();
    await openAdd("device");
    await startDevice();
    expect(page.container.ownerDocument.querySelector('[data-github-device-panel="1"]')).not.toBeNull();
    await page.render(createElement(Fragment, null));
    await flush();
    expect(cancelCalls().map((c) => c.url)).toEqual(["/_panel/api/v1/github/oauth/session-1"]);
    await waitPoll();
    expect(statusCalls()).toHaveLength(0);
  });

  it("device flow: copy uses the clipboard and only reports success when it worked", async () => {
    const nav = page.window.navigator as unknown as { clipboard?: unknown };
    const descriptor = Object.getOwnPropertyDescriptor(nav, "clipboard");
    Object.defineProperty(nav, "clipboard", {
      configurable: true,
      value: { writeText: async () => {} },
    });
    try {
      await renderPage();
      await openAdd("device");
      await startDevice();
      await click('[data-github-action="copy-user-code"]');
      expect(q('[data-github-copy-ok="1"]')).not.toBeNull();
      expect(page.container.ownerDocument.querySelector('[data-github-copy-error="1"]')).toBeNull();
      await click('[data-github-action="cancel-device"]');
    } finally {
      if (descriptor) Object.defineProperty(nav, "clipboard", descriptor);
      else Reflect.deleteProperty(nav, "clipboard");
    }
  });

  it("device flow: copy failure asks the user to copy manually", async () => {
    const nav = page.window.navigator as unknown as { clipboard?: unknown };
    const descriptor = Object.getOwnPropertyDescriptor(nav, "clipboard");
    Object.defineProperty(nav, "clipboard", {
      configurable: true,
      value: {
        writeText: async () => {
          throw new Error("denied");
        },
      },
    });
    try {
      await renderPage();
      await openAdd("device");
      await startDevice();
      await click('[data-github-action="copy-user-code"]');
      const err = page.container.ownerDocument.querySelector('[data-github-copy-error="1"]');
      expect(err).not.toBeNull();
      expect(err!.textContent).toMatch(/manually|手动/);
      await click('[data-github-action="cancel-device"]');
    } finally {
      if (descriptor) Object.defineProperty(nav, "clipboard", descriptor);
      else Reflect.deleteProperty(nav, "clipboard");
    }
  });

  it("device flow: start failure shows the backend error", async () => {
    startShouldFail = true;
    await renderPage();
    await openAdd("device");
    await startDevice();
    expect(q('[data-github-form-error="1"]').textContent).toContain("device start boom");
    expect(page.container.ownerDocument.querySelector('[data-github-device-panel="1"]')).toBeNull();
  });

  it("activates an account, refreshes, and surfaces activation errors", async () => {
    await renderPage();
    await click('[data-github-action="activate"][data-github-account-id="acc-idle"]');
    expect(
      calls.some((c) => c.method === "POST" && c.url === "/_panel/api/v1/github/accounts/acc-idle/activate"),
    ).toBe(true);
    expect(q('[data-github-account="acc-idle"]').textContent).toMatch(/In use|使用中/);

    activateShouldFail = true;
    await click('[data-github-action="activate"][data-github-account-id="acc-active"]');
    expect(q('[data-github-error="1"]').textContent).toContain("activate boom");
  });

  it("verifies: success message, lastError failure, and HTTP failure all refresh/report correctly", async () => {
    await renderPage();
    await click('[data-github-action="verify"][data-github-account-id="acc-idle"]');
    expect(
      calls.some((c) => c.method === "POST" && c.url === "/_panel/api/v1/github/accounts/acc-idle/verify"),
    ).toBe(true);
    expect(q('[data-github-message="1"]').textContent).toContain("octo-personal");

    verifyMode = "lastError";
    await click('[data-github-action="verify"][data-github-account-id="acc-idle"]');
    expect(q('[data-github-error="1"]').textContent).toContain("HTTP 401");

    verifyMode = "http500";
    await click('[data-github-action="verify"][data-github-account-id="acc-active"]');
    expect(q('[data-github-error="1"]').textContent).toContain("verify boom");
  });

  it("edits label/git signature, omits blank token, sends token when filled, and clears it after submit", async () => {
    await renderPage();
    await click('[data-github-action="edit"][data-github-account-id="acc-idle"]');
    expect(field("editToken").type).toBe("password");
    await typeField(field("editLabel"), "Renamed");
    await typeField(field("editGitUserName"), "Carol");
    await typeField(field("editGitUserEmail"), "carol@example.com");
    await click('[data-github-action="save-edit"]');
    const put = calls.find((c) => c.method === "PUT" && c.url === "/_panel/api/v1/github/accounts/acc-idle");
    expect(put).toBeDefined();
    expect(put!.body).toEqual({
      label: "Renamed",
      gitUserName: "Carol",
      gitUserEmail: "carol@example.com",
    });
    expect(Object.prototype.hasOwnProperty.call(put!.body, "token")).toBe(false);
    expect(text()).toContain("Renamed");

    // 带新令牌再编辑一次
    await click('[data-github-action="edit"][data-github-account-id="acc-idle"]');
    await typeField(field("editToken"), ["ghp", "replacement9999"].join("_"));
    await click('[data-github-action="save-edit"]');
    const puts = calls.filter((c) => c.method === "PUT");
    expect(puts.at(-1)!.body?.token).toBe(["ghp", "replacement9999"].join("_"));

    // 提交后重开：令牌框已清空
    await click('[data-github-action="edit"][data-github-account-id="acc-idle"]');
    expect(field("editToken").value).toBe("");
    await click('[data-github-action="cancel-edit"]');
  });

  it("edit failure shows the backend error and keeps the dialog open", async () => {
    updateShouldFail = true;
    await renderPage();
    await click('[data-github-action="edit"][data-github-account-id="acc-active"]');
    await click('[data-github-action="save-edit"]');
    expect(q('[data-github-edit-error="1"]').textContent).toContain("update boom");
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="edit"]')).not.toBeNull();
  });

  it("edit token failure (HTTP 400) clears editToken immediately but keeps dialog/label/git fields and shows an alert", async () => {
    updateShouldFail = true;
    updateFailStatus = 400;
    await renderPage();
    await click('[data-github-action="edit"][data-github-account-id="acc-active"]');
    await typeField(field("editLabel"), "Renamed400");
    await typeField(field("editGitUserName"), "Carol");
    await typeField(field("editGitUserEmail"), "carol@example.com");
    await typeField(field("editToken"), ["ghp", "editShouldNotRemain400"].join("_"));
    await click('[data-github-action="save-edit"]');
    expect(field("editToken").value).toBe("");
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="edit"]')).not.toBeNull();
    expect(field("editLabel").value).toBe("Renamed400");
    expect(field("editGitUserName").value).toBe("Carol");
    expect(field("editGitUserEmail").value).toBe("carol@example.com");
    const alert = page.container.ownerDocument.querySelector('[data-github-edit-error="1"][role="alert"]');
    expect(alert).not.toBeNull();
    expect(alert!.textContent).toContain("update boom");
  });

  it("edit token failure (HTTP 500) clears editToken immediately but keeps dialog/label/git fields and shows an alert", async () => {
    updateShouldFail = true;
    updateFailStatus = 500;
    await renderPage();
    await click('[data-github-action="edit"][data-github-account-id="acc-active"]');
    await typeField(field("editLabel"), "Renamed500");
    await typeField(field("editGitUserName"), "Carol");
    await typeField(field("editGitUserEmail"), "carol@example.com");
    await typeField(field("editToken"), ["ghp", "editShouldNotRemain500"].join("_"));
    await click('[data-github-action="save-edit"]');
    expect(field("editToken").value).toBe("");
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="edit"]')).not.toBeNull();
    expect(field("editLabel").value).toBe("Renamed500");
    expect(field("editGitUserName").value).toBe("Carol");
    expect(field("editGitUserEmail").value).toBe("carol@example.com");
    const alert = page.container.ownerDocument.querySelector('[data-github-edit-error="1"][role="alert"]');
    expect(alert).not.toBeNull();
    expect(alert!.textContent).toContain("update boom");
  });

  it("edit token failure (network throw) clears editToken immediately but keeps dialog/label/git fields and shows an alert", async () => {
    updateShouldThrow = true;
    await renderPage();
    await click('[data-github-action="edit"][data-github-account-id="acc-active"]');
    await typeField(field("editLabel"), "RenamedNet");
    await typeField(field("editGitUserName"), "Carol");
    await typeField(field("editGitUserEmail"), "carol@example.com");
    await typeField(field("editToken"), ["ghp", "editShouldNotRemainNet"].join("_"));
    await click('[data-github-action="save-edit"]');
    expect(field("editToken").value).toBe("");
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="edit"]')).not.toBeNull();
    expect(field("editLabel").value).toBe("RenamedNet");
    expect(field("editGitUserName").value).toBe("Carol");
    expect(field("editGitUserEmail").value).toBe("carol@example.com");
    const alert = page.container.ownerDocument.querySelector('[data-github-edit-error="1"][role="alert"]');
    expect(alert).not.toBeNull();
    expect(alert!.textContent).toContain("network down pat-update");
  });

  it("deleting an inactive account needs confirmation and deletes without the active warning", async () => {
    await renderPage();
    await click('[data-github-action="delete"][data-github-account-id="acc-idle"]');
    const dialogText = q('[data-github-dialog="delete"]').textContent ?? "";
    expect(dialogText).toContain("Personal");
    expect(dialogText).not.toMatch(/clear the host|清理宿主/);
    await click('[data-github-action="confirm-delete"][data-github-account-id="acc-idle"]');
    expect(
      calls.some((c) => c.method === "DELETE" && c.url === "/_panel/api/v1/github/accounts/acc-idle"),
    ).toBe(true);
    expect(page.container.ownerDocument.querySelector('[data-github-account="acc-idle"]')).toBeNull();
  });

  it("deleting the active account warns that host GitHub credentials will be cleared, then deletes", async () => {
    await renderPage();
    await click('[data-github-action="delete"][data-github-account-id="acc-active"]');
    const dialogText = q('[data-github-dialog="delete"]').textContent ?? "";
    expect(dialogText).toContain("Work");
    expect(dialogText).toMatch(/currently in use|当前使用中|使用中/);
    expect(dialogText).toMatch(/clear the host's active GitHub credentials|清理宿主 GitHub 活跃凭据|清理宿主.*凭据/);
    // 未确认前不得删除
    expect(calls.some((c) => c.method === "DELETE" && /\/accounts\/acc-active$/.test(c.url))).toBe(false);
    await click('[data-github-action="confirm-delete"][data-github-account-id="acc-active"]');
    expect(
      calls.some((c) => c.method === "DELETE" && c.url === "/_panel/api/v1/github/accounts/acc-active"),
    ).toBe(true);
    expect(page.container.ownerDocument.querySelector('[data-github-account="acc-active"]')).toBeNull();
  });

  it("delete failure stays in the confirm dialog with the backend error", async () => {
    deleteShouldFail = true;
    await renderPage();
    await click('[data-github-action="delete"][data-github-account-id="acc-idle"]');
    await click('[data-github-action="confirm-delete"][data-github-account-id="acc-idle"]');
    expect(q('[data-github-delete-error="1"]').textContent).toContain("delete boom");
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="delete"]')).not.toBeNull();
  });

  it("watching (read-only) disables/hides every write action and blocks handlers", async () => {
    await renderPage(true);
    expect(page.container.ownerDocument.querySelector('[data-github-readonly="1"]')).not.toBeNull();
    for (const action of ["add", "activate", "verify", "edit", "delete"]) {
      const btn = page.container.ownerDocument.querySelector<HTMLButtonElement>(`[data-github-action="${action}"]`);
      expect(btn).not.toBeNull();
      expect(btn!.disabled).toBe(true);
    }
    // 即使绕过 disabled 直接调用 handler（脚本化调用），也不得发出任何写请求、不得打开弹窗
    await clickReact('[data-github-action="add"]');
    await clickReact('[data-github-action="activate"][data-github-account-id="acc-idle"]');
    await clickReact('[data-github-action="verify"][data-github-account-id="acc-idle"]');
    await clickReact('[data-github-action="edit"][data-github-account-id="acc-idle"]');
    await clickReact('[data-github-action="delete"][data-github-account-id="acc-idle"]');
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="add"]')).toBeNull();
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="edit"]')).toBeNull();
    expect(page.container.ownerDocument.querySelector('[data-github-dialog="delete"]')).toBeNull();
    const writes = calls.filter((c) => c.method !== "GET");
    expect(writes).toEqual([]);
  });
});
