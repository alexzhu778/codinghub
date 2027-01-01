/** @jsxImportSource react */
import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { Window } from "happy-dom";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";

import { t } from "../../../lib/i18n.ts";
import { SettingsProvider } from "../../../lib/settings.ts";
import { CodingHubAgentsPage, statusBadgeFor } from "./CodingHubAgentsPage.tsx";
import { pollPiAuthCheck } from "./api.ts";
import { CodingHubApiPoolPage } from "../apipool/CodingHubApiPoolPage.tsx";
import { loginPoller, startAccountLogin } from "../../login/loginPoller.ts";
import { LoginToast } from "../../login/LoginToast.tsx";
import { SessionRow, type SessionRowProps } from "../../sidebar/SessionRow.tsx";
import type { CodingHubWorkspace, WorkspaceMember } from "../../sidebar/types.ts";

function jsonResp(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

let happyWindow: Window | null = null;
let container: Element | null = null;
let root: Root | null = null;
const origFetch = globalThis.fetch;
const origNavigator = (globalThis as Record<string, unknown>).navigator;

function setupDom() {
  (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
  happyWindow = new Window({ url: "http://localhost/" });
  (globalThis as Record<string, unknown>).window = happyWindow;
  (globalThis as Record<string, unknown>).document = happyWindow.document;
  (globalThis as Record<string, unknown>).navigator = {
    languages: ["zh-CN"],
    language: "zh-CN",
  };
  (globalThis as Record<string, unknown>).HTMLElement = happyWindow.HTMLElement;
  (globalThis as Record<string, unknown>).HTMLInputElement = happyWindow.HTMLInputElement;
  (globalThis as Record<string, unknown>).HTMLSelectElement = happyWindow.HTMLSelectElement;
  (globalThis as Record<string, unknown>).HTMLButtonElement = happyWindow.HTMLButtonElement;
  (globalThis as Record<string, unknown>).Node = happyWindow.Node;
  (globalThis as Record<string, unknown>).Event = happyWindow.Event;
  (globalThis as Record<string, unknown>).MouseEvent = happyWindow.MouseEvent;
  (globalThis as Record<string, unknown>).localStorage = happyWindow.localStorage;
  (globalThis as Record<string, unknown>).getComputedStyle = happyWindow.getComputedStyle.bind(happyWindow);
  (globalThis as Record<string, unknown>).matchMedia = happyWindow.matchMedia.bind(happyWindow);
  const div = happyWindow.document.createElement("div");
  happyWindow.document.body.appendChild(div);
  container = div as unknown as Element;
  root = createRoot(div as unknown as HTMLElement);
}

async function teardownDom() {
  if (root) {
    await act(async () => {
      root?.unmount();
    });
    root = null;
  }
  container?.remove();
  container = null;
  happyWindow?.close();
  happyWindow = null;
  globalThis.fetch = origFetch;
  (globalThis as Record<string, unknown>).navigator = origNavigator;
  loginPoller.resetForTests();
}

async function flush(ms = 40) {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms));
  });
}

function clickEl(el: unknown) {
  (el as { click?: () => void } | null | undefined)?.click?.();
}

describe("Stage 165.1 W1-D: Panel display & code consistency fixes (I-384 ~ I-390)", () => {
  beforeEach(() => {
    loginPoller.resetForTests();
    setupDom();
  });

  afterEach(async () => {
    await teardownDom();
  });

  it("I-384: statusBadgeFor classifies strictly by normalized status enum, never detail text", () => {
    const valid = statusBadgeFor("valid", "p1", t);
    expect(valid?.tone).toBe("success");

    const invalid = statusBadgeFor("invalid", "p2", t);
    expect(invalid?.tone).toBe("danger");

    // "missing token" contains substring "ok" — MUST still classify as danger
    const errWithToken = statusBadgeFor("error missing token", "p3", t);
    expect(errWithToken?.tone).toBe("danger");
    expect(errWithToken?.label).toContain("missing token");

    const errExplicit = statusBadgeFor("error", "p3b", t, "missing token");
    expect(errExplicit?.tone).toBe("danger");
    expect(errExplicit?.label).toContain("missing token");

    const errOnly = statusBadgeFor("error", "p4", t);
    expect(errOnly?.tone).toBe("danger");

    const expired = statusBadgeFor("expired", "p5", t);
    expect(expired?.tone).toBe("danger");
  });

  it("I-385: startAccountLogin fails cleanly on 400-no-address & 503 without closing settings/polling, and ignores stale valid status on relogin", async () => {
    let closed = 0;
    let opened = 0;
    let checkCalls = 0;

    // 1. 400 without terminal address
    const fetch400 = async (input: string | URL | Request) => {
      if (String(input).includes("/check")) checkCalls += 1;
      return jsonResp({ error: "bad request" }, 400);
    };
    const p400 = await startAccountLogin({
      profileId: "claude-1",
      label: "Claude 1",
      onCloseSettings: () => { closed += 1; },
      onOpenPane: () => { opened += 1; },
      fetchImpl: fetch400 as typeof fetch,
      intervalMs: 10,
      timeoutMs: 100,
    });
    expect(p400).toBe("");
    expect(closed).toBe(0);
    expect(opened).toBe(0);
    expect(loginPoller.getSnapshot().status).toBe("failed");

    await act(async () => {
      root!.render(
        <SettingsProvider>
          <LoginToast />
        </SettingsProvider>,
      );
    });
    expect(container!.querySelector('[data-login-toast="failed"]')?.textContent ?? "").toContain("bad request");

    // 2. 503 service unavailable
    const fetch503 = async (input: string | URL | Request) => {
      if (String(input).includes("/check")) checkCalls += 1;
      return jsonResp({ error: "service unavailable" }, 503);
    };
    const p503 = await startAccountLogin({
      profileId: "claude-1",
      label: "Claude 1",
      onCloseSettings: () => { closed += 1; },
      onOpenPane: () => { opened += 1; },
      fetchImpl: fetch503 as typeof fetch,
      intervalMs: 10,
      timeoutMs: 100,
    });
    expect(p503).toBe("");
    expect(closed).toBe(0);
    expect(opened).toBe(0);
    expect(checkCalls).toBe(0);
    expect(loginPoller.getSnapshot().status).toBe("failed");

    // 3. Re-login when previousStatus is already "valid"
    let reloginChecks = 0;
    const oldCheckedAt = "2020-01-01T00:00:00Z";
    const fetchRelogin = async (input: string | URL | Request) => {
      const url = String(input);
      if (url.includes("/login-terminal")) {
        return jsonResp({ paneId: "pane-relogin-1" }, 200);
      }
      reloginChecks += 1;
      if (reloginChecks <= 2) {
        return jsonResp({ status: "valid", checkedAt: oldCheckedAt }, 200);
      }
      return jsonResp({ status: "valid", checkedAt: new Date(Date.now() + 5000).toISOString() }, 200);
    };

    const paneId = await startAccountLogin({
      profileId: "claude-1",
      label: "Claude 1",
      previousStatus: "valid",
      previousCheckedAt: oldCheckedAt,
      onCloseSettings: () => { closed += 1; },
      onOpenPane: () => { opened += 1; },
      fetchImpl: fetchRelogin as typeof fetch,
      intervalMs: 15,
      timeoutMs: 500,
    });
    expect(paneId).toBe("pane-relogin-1");
    expect(closed).toBe(1);
    expect(opened).toBe(1);
    await new Promise((r) => setTimeout(r, 22));
    expect(loginPoller.getSnapshot().status).toBe("polling");
    await new Promise((r) => setTimeout(r, 60));
    expect(loginPoller.getSnapshot().status).toBe("succeeded");
  });

  it("I-386 & I-387: API env / API pool / OMP read failures show error + Retry; OMP title & split summary & OpenCode title", async () => {
    let ompFail = true;
    let apiEnvFail = true;
    let poolFail = true;

    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = String(input);
      if (url.includes("/_panel/api/v1/engines")) {
        return jsonResp({
          engines: {
            claude: { installed: true },
            pi: { installed: true },
            omp: { installed: true },
            opencode: { installed: true },
          },
        });
      }
      if (url.includes("/_panel/api/v1/profiles")) {
        return jsonResp({ profiles: [] });
      }
      if (url.includes("/_panel/api/v1/api-pool")) {
        if (poolFail) return jsonResp({ error: "pool db offline" }, 500);
        return jsonResp({ entries: [{ id: "pool-1", name: "Pool 1", vendorId: "custom", provider: "openai", models: ["m1"] }], bindings: {} });
      }
      if (url.includes("/_panel/api/v1/agents/omp/providers")) {
        if (ompFail) return jsonResp({ error: "omp read err" }, 503);
        return jsonResp({
          providers: [
            { providerId: "anthropic", displayName: "Anthropic", authType: "oauth" },
            { providerId: "openai", displayName: "OpenAI", authType: "api_key" },
            { providerId: "deepseek", displayName: "DeepSeek", authType: "api_key" },
          ],
        });
      }
      if (url.includes("/api-environment")) {
        if (apiEnvFail) return jsonResp({ error: "env read err" }, 500);
        return jsonResp({ agent: "claude", mountedProfileId: null, mountedName: null, sessions: [] });
      }
      if (url.includes("/vendor-presets")) {
        return jsonResp({ presets: [] });
      }
      return jsonResp({});
    }) as typeof fetch;

    await act(async () => {
      root!.render(
        <SettingsProvider>
          <CodingHubAgentsPage watching={false} onOpenPane={() => {}} onCloseSettings={() => {}} />
        </SettingsProvider>,
      );
    });
    await flush(60);

    for (const id of ["claude", "pi", "omp", "opencode"]) {
      const toggle = container!.querySelector(`[data-agent-card="${id}"] button`);
      await act(async () => { clickEl(toggle); });
    }
    await flush(30);

    const claudeEnvErr = container!.querySelector('[data-api-env-error="claude"]');
    expect(claudeEnvErr?.textContent ?? "").toContain("读取失败");
    expect(container!.querySelector('[data-api-environment="claude"]')?.textContent ?? "").not.toContain("未挂载");

    const piPoolErr = container!.querySelector('[data-api-pool-error="pi"]');
    // Stage 207-S1 (D-157): pi detached from API pool, so no API-pool error surface.
    expect(piPoolErr).toBeNull();

    const ompErr = container!.querySelector('[data-omp-providers-error="1"]');
    expect(ompErr?.textContent ?? "").toContain("读取失败");

    const ompSection = container!.querySelector('[data-agent-card="omp"] [data-agent-section="official-auth"]');
    expect(ompSection?.textContent ?? "").toContain("供应商");
    expect(ompSection?.textContent ?? "").not.toContain("官方鉴权");

    const opencodeSection = container!.querySelector('[data-agent-card="opencode"] [data-agent-section="official-auth"]');
    expect(opencodeSection?.textContent ?? "").toContain("原生环境");
    expect(opencodeSection?.textContent ?? "").not.toContain("官方鉴权");

    ompFail = false;
    apiEnvFail = false;
    poolFail = false;
    await act(async () => {
      clickEl(container!.querySelector('[data-action="omp-retry"]'));
      clickEl(container!.querySelector('[data-action="retry-api-env"]'));
      clickEl(container!.querySelector('[data-action="retry-api-pool"]'));
    });
    await flush(60);

    const ompCardText = container!.querySelector('[data-agent-card="omp"]')?.textContent ?? "";
    expect(ompCardText).toContain("登录 1 · API 2");
    expect(ompCardText).toContain("oauth");
    expect(ompCardText).toContain("api_key");
    expect(container!.querySelector('[data-api-env-error="claude"]')).toBeNull();
    expect(container!.querySelector('[data-api-pool-error="pi"]')).toBeNull();
  });

  it("I-388: pollPiAuthCheck returns completed=false on timeout", async () => {
    const pollRes = await pollPiAuthCheck("anthropic", {
      intervalMs: 5,
      timeoutMs: 12,
      fetchImpl: (async () => jsonResp({ status: "pending", authType: "" })) as unknown as typeof fetch,
    });
    expect(pollRes.completed).toBe(false);
  });

  it("I-389: CodingHubApiPoolPage marks historical selected models not returned by /models as stale", async () => {
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = String(input);
      if (url.includes("fetch-models")) {
        return jsonResp({ models: ["new-model-a", "kept-model"] });
      }
      if (url.includes("/vendor-presets")) {
        return jsonResp({ presets: [] });
      }
      if (url.includes("/api-pool")) {
        return jsonResp({
          entries: [
            {
              id: "entry-1",
              name: "My Pool",
              vendorId: "custom",
              provider: "openai",
              endpointId: "",
              baseUrl: "https://api.example.com/v1",
              models: ["kept-model", "old-removed-model"],
              hasKey: true,
            },
          ],
          bindings: {},
        });
      }
      return jsonResp({});
    }) as typeof fetch;

    await act(async () => {
      root!.render(
        <SettingsProvider>
          <CodingHubApiPoolPage watching={false} onOpenPane={() => {}} onCloseSettings={() => {}} />
        </SettingsProvider>,
      );
    });
    await flush(60);

    const editBtn = container!.querySelector('[data-apipool-action="edit"]');
    await act(async () => { clickEl(editBtn); });
    await flush(30);

    const fetchBtn = document.body.querySelector('[data-apipool-action="fetch-models"]');
    await act(async () => { clickEl(fetchBtn); });
    await flush(60);

    const oldCheckbox = document.body.querySelector<HTMLInputElement>(
      'input[data-apipool-model-option="old-removed-model"]',
    );
    expect(oldCheckbox?.checked).toBe(true);
    const staleTag = document.body.querySelector('[data-apipool-model-stale="old-removed-model"]');
    expect(staleTag?.textContent ?? "").toContain("本次未返回");
    expect(document.body.querySelector('[data-apipool-model-stale="kept-model"]')).toBeNull();
  });

  it("I-390: SessionRow rotate modal shows explicit load error and Retry button on capabilities/profiles failure", async () => {
    let capFail = true;
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = String(input);
      if (url.includes("/_init/api/rotate/capabilities")) {
        if (capFail) return jsonResp({ error: "cap service down" }, 503);
        return jsonResp({
          agents: [{ engine: "claude", label: "Claude", models: [{ id: "sonnet", label: "Sonnet" }] }],
        });
      }
      if (url.includes("/_panel/api/v1/profiles")) {
        return jsonResp({ profiles: [{ id: "p-1", name: "Work", agent: "claude", authKind: "oauth" }] });
      }
      return jsonResp({});
    }) as typeof fetch;

    const member: WorkspaceMember = {
      name: "leader",
      position: "leader",
      hcTerm: "leader",
      terminal: "w-1-leader",
      nativeId: "nat-leader",
    };
    const workspace: CodingHubWorkspace = {
      id: "w-1",
      name: "Demo",
      dir: "/tmp/demo",
      kind: "project",
      pinned: true,
      order: 1,
      rosterHash: "hash-1",
      members: [member],
    };
    const rowProps: SessionRowProps = {
      pane: {
        pane_id: "w-1-leader",
        id: "w-1-leader",
        name: "w-1-leader",
        address: "w-1-leader",
        agent_status: "idle",
        alive: true,
        cwd: "/tmp/demo",
      } as unknown as SessionRowProps["pane"],
      workspace,
      member,
      specialState: "none",
      selected: false,
      watching: false,
      onSelect: () => {},
      onChanged: () => {},
    };

    await act(async () => {
      root!.render(
        <SettingsProvider>
          <SessionRow {...rowProps} />
        </SettingsProvider>,
      );
    });
    await flush(30);

    const menuBtn = container!.querySelector('button.ch-sb-icon-btn');
    await act(async () => { clickEl(menuBtn); });
    await flush(20);
    const switchBtn = Array.from(container!.querySelectorAll('button[role="menuitem"]')).find(
      (b) => (b.textContent ?? "").includes(t("session.menu.rotateSwitchAgent")),
    );
    await act(async () => { clickEl(switchBtn); });
    await flush(50);

    const errBox = document.body.querySelector('[data-rotate-load-error="1"]');
    expect(errBox?.textContent ?? "").toContain("加载失败");
    const retryBtn = document.body.querySelector('[data-rotate-retry="1"]');
    expect(retryBtn).not.toBeNull();

    capFail = false;
    await act(async () => { clickEl(retryBtn); });
    await flush(60);

    expect(document.body.querySelector('[data-rotate-load-error="1"]')).toBeNull();
    expect(document.body.querySelector('[data-rotate-engine="1"]')?.textContent ?? "").toContain("Claude");
  });
});
