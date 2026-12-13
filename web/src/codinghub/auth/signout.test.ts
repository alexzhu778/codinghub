import { afterEach, beforeEach, describe, expect, it } from "bun:test";

import { codinghubSignOut } from "../slots/signout.ts";

describe("codinghubSignOut", () => {
  let originalFetch: typeof fetch;
  const calls: Array<{ url: string; init: RequestInit | undefined }> = [];

  beforeEach(() => {
    calls.length = 0;
    originalFetch = globalThis.fetch;
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      calls.push({ url, init });
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, loggedOut: true }),
      } as unknown as Response;
    }) as typeof fetch;
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  it("posts an empty JSON body to the logout endpoint", async () => {
    await codinghubSignOut();
    expect(calls).toEqual([
      {
        url: "/_portal/api/auth/logout",
        init: {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: "{}",
        },
      },
    ]);
  });
});
