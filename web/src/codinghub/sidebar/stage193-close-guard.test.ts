import { afterEach, describe, expect, it } from "bun:test";
import { ApiError, closePane, closeTab, closeWorkspace } from "../../lib/api.ts";

const origFetch = globalThis.fetch;

afterEach(() => {
  globalThis.fetch = origFetch;
});

describe("stage193 I-548 close-guard 409 error shape", () => {
  it("parses nested error.code and error.message into ApiError for closePane/closeTab/closeWorkspace", async () => {
    const payload = {
      error: {
        code: "seat_active_confirm_required",
        message: "包含在职席位终端：[leader] leader（确认后将关闭）",
      },
      seats: [{ name: "leader", position: "leader", hcTerm: "t-active" }],
    };
    globalThis.fetch = (async () =>
      new Response(JSON.stringify(payload), {
        status: 409,
        headers: { "content-type": "application/json" },
      })) as unknown as typeof fetch;

    for (const fn of [
      () => closePane("t-active"),
      () => closeTab("tab-active"),
      () => closeWorkspace("w1"),
    ]) {
      let caught: unknown;
      try {
        await fn();
      } catch (err) {
        caught = err;
      }
      expect(caught).toBeInstanceOf(ApiError);
      const apiErr = caught as ApiError;
      expect(apiErr.status).toBe(409);
      expect(apiErr.code).toBe("seat_active_confirm_required");
      expect(apiErr.detail).toContain("[leader] leader");
    }
  });
});
