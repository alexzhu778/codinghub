import { describe, expect, it } from "bun:test";
import { createOvisdRecoveryController } from "./ovisdUnavailableState";
import { readFileSync } from "node:fs";
import { join } from "node:path";

describe("OvisdUnavailableOverlay (C1619)", () => {
  it("contains no :7318 fallback link or helper in overlay source", () => {
    const src = readFileSync(join(import.meta.dir, "OvisdUnavailableOverlay.tsx"), "utf8");
    expect(src).not.toContain("7318");
    expect(src).not.toContain("getFallbackPortUrl");
    expect(src).not.toContain("fallbackUrl");
    expect(src).not.toContain("/api/codinghub/ovis-route");
    expect(src).not.toContain("新后端（codinghub-ovisd）暂不可用");
    expect(src).toContain("/api/health");
    expect(src).toContain("data?.ok === true");
    expect(src).toContain("终端服务暂不可用");
    expect(src).toContain("立即重试");
  });

  it("shows unavailable state on 503 ovisd_unavailable and clears on recovery", async () => {
    const ctrl = createOvisdRecoveryController({
      fetch: (async () =>
        new Response(JSON.stringify({ error: { code: "ovisd_unavailable", message: "backend down" } }), {
          status: 503,
          headers: { "content-type": "application/json" },
        })) as unknown as typeof fetch,
    });
    expect(ctrl.getState().visible).toBe(false);
    const res = await ctrl.wrappedFetch("/api/panes");
    expect(res.status).toBe(503);
    expect(ctrl.getState().visible).toBe(true);
    ctrl.clearUnavailable();
    expect(ctrl.getState().visible).toBe(false);
  });

  it("probes /api/health and checks ok === true for WS failure banner", async () => {
    const requested: string[] = [];
    const ctrl = createOvisdRecoveryController({
      fetch: (async (input: string | URL | Request) => {
        requested.push(String(input));
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }) as unknown as typeof fetch,
      isOnline: () => true,
      wsFailThresholdMs: 0,
    });
    ctrl.onWsFailure();
    await ctrl.evaluateWsFailureBanner();
    expect(requested).toEqual(["/api/health"]);
    expect(ctrl.getState().wsBannerVisible).toBe(true);
    expect(ctrl.getState().wsBannerReason).toBe("连不上终端服务，正在重试");
    ctrl.dispose();
  });
});
