import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";
import { openPage, reactProps, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubLimitsSettings } from "./CodingHubLimitsSettings.tsx";

const DEFAULTS = { maxWrite: 2, maxRunning: 6, buildSlots: 1 };
const RANGES = { maxWrite: { min: 1, max: 6 }, maxRunning: { min: 1, max: 12 }, buildSlots: { min: 1, max: 3 } };
const jsonResp = (p: unknown, status = 200) => new Response(JSON.stringify(p), { status, headers: { "Content-Type": "application/json" } });

describe("CodingHubLimitsSettings (T857)", () => {
  const saved = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let calls: Array<{ url: string; method: string; body: Record<string, unknown> | null }>;
  beforeEach(() => {
    page = openPage("https://codinghub.example/");
    for (const [k, v] of Object.entries({ HTMLElement: page.window.HTMLElement, Event: page.window.Event, localStorage: page.window.localStorage, sessionStorage: page.window.sessionStorage, matchMedia: page.window.matchMedia.bind(page.window) })) {
      saved.set(k, Object.getOwnPropertyDescriptor(globalThis, k)); Object.defineProperty(globalThis, k, { configurable: true, value: v });
    }
    Object.assign(page.window, { setTimeout, clearTimeout });
    calls = []; saved.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      const method = init?.method ?? "GET";
      const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : null;
      calls.push({ url, method, body });
      if (url === "/_init/api/limits" && method === "GET") return jsonResp({ ok: true, limits: { maxWrite: 3, maxRunning: 8, buildSlots: 2 }, defaults: DEFAULTS, ranges: RANGES, path: "/tmp/limits.json" });
      if (url === "/_init/api/limits" && method === "POST") {
        if (body?.reset === true) return jsonResp({ ok: true, limits: DEFAULTS, defaults: DEFAULTS, ranges: RANGES, clamped: [], path: "/tmp/limits.json" });
        const clamp = (v: unknown, min: number, max: number) => Math.max(min, Math.min(max, Math.trunc(Number(v))));
        const next = { maxWrite: clamp(body?.maxWrite, 1, 6), maxRunning: clamp(body?.maxRunning, 1, 12), buildSlots: clamp(body?.buildSlots, 1, 3) };
        return jsonResp({ ok: true, limits: next, defaults: DEFAULTS, ranges: RANGES, clamped: (["maxWrite", "maxRunning", "buildSlots"] as const).filter((k) => next[k] !== Number(body?.[k])), path: "/tmp/limits.json" });
      }
      return jsonResp({ ok: false, error: `unexpected ${method} ${url}` }, 404);
    }) as unknown as typeof fetch;
  });
  afterEach(async () => {
    await page.close();
    for (const [k, d] of saved) { if (d) Object.defineProperty(globalThis, k, d); else Reflect.deleteProperty(globalThis, k); }
    saved.clear();
  });
  const flush = async () => { for (let i = 0; i < 2; i++) await act(async () => { await new Promise((r) => setTimeout(r, 0)); }); };
  const render = async (watching = false) => { await page.render(createElement(SettingsProvider, { children: createElement(CodingHubLimitsSettings, { watching }) })); await flush(); };
  const field = (k: string) => page.container.querySelector<HTMLInputElement>(`[data-limits-field="${k}"]`)!;
  const typeVal = async (el: HTMLInputElement, val: string) => {
    const proto = (page.window as unknown as { HTMLInputElement: { prototype: HTMLInputElement } }).HTMLInputElement.prototype;
    await act(async () => { Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(el, val); (reactProps(el).onChange as ((e: { target: HTMLInputElement }) => void) | undefined)?.({ target: el }); });
    await flush();
  };
  const clickBtn = async (a: string) => { await act(async () => { (reactProps(page.container.querySelector<HTMLButtonElement>(`[data-limits-action="${a}"]`)!).onClick as (() => void) | undefined)?.(); }); await flush(); };
  it("loads, clamps out-of-range with notice, resets, and blocks watching writes", async () => {
    await render();
    expect([field("maxWrite").value, field("maxRunning").value, field("buildSlots").value]).toEqual(["3", "8", "2"]);
    await typeVal(field("maxWrite"), "99"); await typeVal(field("maxRunning"), "0"); await clickBtn("save");
    expect([field("maxWrite").value, field("maxRunning").value]).toEqual(["6", "1"]);
    expect(page.container.querySelector('[role="status"]')?.textContent ?? "").toMatch(/收回|clamped/i);
    await clickBtn("reset");
    expect(calls.at(-1)?.body).toEqual({ reset: true });
    expect([field("maxWrite").value, field("maxRunning").value, field("buildSlots").value]).toEqual(["2", "6", "1"]);
    const beforePosts = calls.filter((c) => c.method === "POST").length;
    await render(true);
    expect(field("maxWrite").disabled && page.container.querySelector<HTMLButtonElement>('[data-limits-action="save"]')!.disabled).toBe(true);
    await clickBtn("save"); await clickBtn("reset");
    expect(calls.filter((c) => c.method === "POST").length).toBe(beforePosts);
  });
});
