import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";

import {
  launchAgent,
  launchArgs,
  launchDefaults,
  savedPermission,
  type LaunchDefaultSettings,
  type LaunchModes,
} from "../../lib/agentLaunchMode.ts";
import {
  ENGINE_FULL_ACCESS_FLAGS,
  codingHubPermissionArgs,
  getCodingHubLaunchDefaults,
  refreshCodingHubLaunchDefaults,
  resetCodingHubLaunchDefaultsForTest,
  setCodingHubLaunchDefaultsForTest,
} from "./ovisLaunchDefaults.ts";

/** Ovis-stored launch settings, as the three Ovis-path entrances would hand them over:
 *  App.tsx top-bar NewSessionDialog, CodingHubSidebar's unregistered-account fallback
 *  (which renders NewSessionDialog) and WorktreeDialog's agent launch. All three funnel
 *  through launchDefaults + launchAgent/launchArgs in lib/agentLaunchMode.ts (CH-25). */
const ovisModes: LaunchModes = {
  claudeLaunchMode: "bypassPermissions",
  codexLaunchMode: "fullAccess",
  agentPermissions: { copilot: "on", omp: "yolo", agy: "on", kiro: "on" },
};

const ovisSettings: LaunchDefaultSettings = {
  claudeLaunchModel: "opus",
  claudeLaunchEffort: "high",
  codexLaunchModel: "gpt-5-codex",
  codexLaunchEffort: "high",
  agentModels: {
    copilot: { model: "gpt-5", effort: "low" },
    agy: { model: "gemini-3-pro", effort: "xhigh" },
  },
};

function expectNoOvisTokens(args: readonly string[] | undefined): void {
  const joined = (args ?? []).join(" ");
  for (const token of ["--permission-mode", "--sandbox", "--ask-for-approval", "model_reasoning_effort="]) {
    expect(joined).not.toContain(token);
  }
}

beforeEach(() => {
  resetCodingHubLaunchDefaultsForTest();
});

afterEach(() => {
  resetCodingHubLaunchDefaultsForTest();
});

describe("CH-25 Ovis stored launch defaults are neutralized", () => {
  it("dialogs default to empty model/effort and no stored permission, for every entrance kind", () => {
    setCodingHubLaunchDefaultsForTest({ agents: {} });
    for (const kind of ["claude", "codex", "agy", "copilot", "omp", "kiro"]) {
      expect(launchDefaults(kind, ovisSettings)).toEqual({ model: "", effort: "" });
      expect(savedPermission(ovisModes, kind)).toBe("");
      // The exact composition the dialogs use: launchAgent(kind, modes, launchDefaults(...))
      expect(launchAgent(kind, ovisModes, launchDefaults(kind, ovisSettings))).toEqual({ kind });
      expect(launchArgs(kind, ovisModes)).toBeUndefined();
      expectNoOvisTokens(launchArgs(kind, ovisModes));
    }
  });

  it("a model/effort picked in the dialog still applies for that one launch", () => {
    setCodingHubLaunchDefaultsForTest({ agents: {} });
    expect(launchArgs("claude", ovisModes, { model: "sonnet", effort: "low" }))
      .toEqual(["--model", "sonnet", "--effort", "low"]);
    expect(launchArgs("codex", ovisModes, { model: "gpt-5-codex", effort: "low" }))
      .toEqual(["--model", "gpt-5-codex", "-c", "model_reasoning_effort=low"]);
    expect(launchAgent("codex", ovisModes, { model: "gpt-5-codex", effort: "low" }))
      .toEqual({ kind: "codex", args: ["--model", "gpt-5-codex", "-c", "model_reasoning_effort=low"] });
    expect(launchArgs("copilot", ovisModes, { effort: "low" })).toEqual(["--reasoning-effort", "low"]);
    // ultracode and the positional prompt keep their existing command-line splicing
    expect(launchArgs("claude", ovisModes, { effort: "medium", ultracode: true }))
      .toEqual(["--effort", "medium", "--settings", "{\"ultracode\":true}"]);
    expect(launchArgs("codex", ovisModes, { prompt: "Review the branch" })).toEqual(["--", "Review the branch"]);
  });

  it("permission arguments come from CodingHub launch-defaults, not from Ovis modes", () => {
    setCodingHubLaunchDefaultsForTest({
      agents: {
        claude: { fullAccess: true, extraArgs: "--verbose" },
        codex: { fullAccess: true, extraArgs: "--foo bar" },
        antigravity: { fullAccess: true, extraArgs: "" },
        copilot: { fullAccess: false, extraArgs: "--bar" },
      },
    });
    expect(launchArgs("claude", ovisModes)).toEqual(["--dangerously-skip-permissions", "--verbose"]);
    expect(launchArgs("codex", ovisModes)).toEqual(["--dangerously-bypass-approvals-and-sandbox", "--foo", "bar"]);
    // agy (Ovis kind) resolves the antigravity entry, and vice versa
    expect(launchArgs("agy", ovisModes)).toEqual(["--dangerously-skip-permissions"]);
    expect(codingHubPermissionArgs("antigravity")).toEqual(["--dangerously-skip-permissions"]);
    // fullAccess off: only the default extra args, never Ovis's stored "--allow-all"
    expect(launchArgs("copilot", ovisModes)).toEqual(["--bar"]);
    // no entry at all: nothing (omp's stored "yolo" must not leak through)
    expect(launchArgs("omp", ovisModes)).toBeUndefined();
    expect(codingHubPermissionArgs("no-such-agent")).toEqual([]);
    // CodingHub permission args come first, then the dialog's one-off choices
    expect(launchArgs("claude", ovisModes, { model: "sonnet", effort: "low", ultracode: true }))
      .toEqual(["--dangerously-skip-permissions", "--verbose", "--model", "sonnet", "--effort", "low", "--settings", "{\"ultracode\":true}"]);
    expectNoOvisTokens(launchArgs("codex", ovisModes));
  });

  it("resolves the alias in the other direction too (agy entry serves antigravity)", () => {
    setCodingHubLaunchDefaultsForTest({ agents: { agy: { fullAccess: true, extraArgs: "--zap" } } });
    expect(codingHubPermissionArgs("antigravity")).toEqual(["--dangerously-skip-permissions", "--zap"]);
    expect(codingHubPermissionArgs("agy")).toEqual(["--dangerously-skip-permissions", "--zap"]);
  });

  it("refreshCodingHubLaunchDefaults loads GET /_portal/api/launch-defaults into the cache", async () => {
    const calls: Array<{ url: string; method: string }> = [];
    const spyFetch = (async (url: unknown, init?: RequestInit) => {
      calls.push({ url: String(url), method: init?.method ?? "GET" });
      return {
        ok: true,
        status: 200,
        json: async () => ({
          agents: {
            claude: { fullAccess: true, extraArgs: "--verbose" },
            codex: { fullAccess: false, extraArgs: "--derp" },
          },
        }),
      } as Response;
    }) as typeof fetch;

    const defaults = await refreshCodingHubLaunchDefaults(spyFetch);
    expect(defaults.agents.claude).toEqual({ fullAccess: true, extraArgs: "--verbose" });
    expect(getCodingHubLaunchDefaults().agents.codex).toEqual({ fullAccess: false, extraArgs: "--derp" });
    expect(codingHubPermissionArgs("claude")).toEqual(["--dangerously-skip-permissions", "--verbose"]);
    expect(codingHubPermissionArgs("codex")).toEqual(["--derp"]);
    expect(calls).toEqual([{ url: "/_portal/api/launch-defaults", method: "GET" }]);
  });

  it("ENGINE_FULL_ACCESS_FLAGS mirrors scripts/engines.json fullAccessFlags (incl. aliases)", () => {
    const enginesPath = join(import.meta.dir, "..", "..", "..", "..", "scripts", "engines.json");
    const parsed = JSON.parse(readFileSync(enginesPath, "utf8")) as {
      engines: Record<string, { fullAccessFlags?: string[]; aliases?: string[] }>;
    };
    const known = new Set<string>();
    for (const [name, engine] of Object.entries(parsed.engines)) {
      const flags = engine.fullAccessFlags ?? [];
      expect(ENGINE_FULL_ACCESS_FLAGS[name]).toEqual(flags);
      for (const alias of engine.aliases ?? []) {
        expect(ENGINE_FULL_ACCESS_FLAGS[alias]).toEqual(flags);
        known.add(alias);
      }
      known.add(name);
    }
    for (const kind of Object.keys(ENGINE_FULL_ACCESS_FLAGS)) {
      expect(known.has(kind)).toBe(true);
    }
  });

  it("never writes Ovis stored settings (no write API call, no storage writes in the seam)", async () => {
    const calls: Array<{ url: string; method: string }> = [];
    const spyFetch = (async (url: unknown, init?: RequestInit) => {
      calls.push({ url: String(url), method: init?.method ?? "GET" });
      return {
        ok: true,
        status: 200,
        json: async () => ({ agents: { claude: { fullAccess: true, extraArgs: "" } } }),
      } as Response;
    }) as typeof fetch;

    await refreshCodingHubLaunchDefaults(spyFetch);
    const callsAfterLoad = calls.length;

    // Exercise every CH-25 surface; none of them may write anywhere.
    launchDefaults("claude", ovisSettings);
    savedPermission(ovisModes, "codex");
    launchArgs("claude", ovisModes, { model: "sonnet" });
    launchAgent("codex", ovisModes, { effort: "low" });
    codingHubPermissionArgs("agy");

    expect(calls.length).toBe(callsAfterLoad);
    for (const call of calls) {
      expect(call.method).toBe("GET");
      expect(call.url).toBe("/_portal/api/launch-defaults");
      expect(call.url).not.toContain("preferences");
    }

    const seamSources = [
      readFileSync(join(import.meta.dir, "..", "..", "lib", "agentLaunchMode.ts"), "utf8"),
      readFileSync(join(import.meta.dir, "ovisLaunchDefaults.ts"), "utf8"),
    ];
    for (const source of seamSources) {
      expect(source).not.toContain("preferences.json");
      expect(source).not.toContain("localStorage");
      expect(source).not.toContain("setItem");
    }
  });

  it("manual model/effort/ultracode/prompt keep agent-specific syntax and order (C575-2)", () => {
    setCodingHubLaunchDefaultsForTest({
      agents: {
        claude: { fullAccess: true, extraArgs: "--verbose" },
        codex: { fullAccess: true, extraArgs: "" },
      },
    });
    // Claude: fullAccess + extraArgs, then --model, --effort, --settings ultracode (off omits --settings), no positional prompt
    expect(launchArgs("claude", ovisModes, { model: "opus", effort: "high", ultracode: true, prompt: "hi" })).toEqual([
      "--dangerously-skip-permissions",
      "--verbose",
      "--model",
      "opus",
      "--effort",
      "high",
      "--settings",
      '{"ultracode":true}',
    ]);
    expect(launchArgs("claude", ovisModes, { model: "sonnet", effort: "low", ultracode: false })).toEqual([
      "--dangerously-skip-permissions",
      "--verbose",
      "--model",
      "sonnet",
      "--effort",
      "low",
    ]);
    // Codex: fullAccess, then --model, -c model_reasoning_effort=<level>, then `-- <prompt>` last
    expect(launchArgs("codex", ovisModes, { model: "gpt-6-luna", effort: "medium", prompt: "fix bug" })).toEqual([
      "--dangerously-bypass-approvals-and-sandbox",
      "--model",
      "gpt-6-luna",
      "-c",
      "model_reasoning_effort=medium",
      "--",
      "fix bug",
    ]);
  });

  it("launch-defaults fullAccess flags produce server-accepted launch payloads for every engine (C575-3)", () => {
    const engines = Object.keys(ENGINE_FULL_ACCESS_FLAGS);
    expect(engines.length).toBeGreaterThan(0);
    for (const kind of engines) {
      setCodingHubLaunchDefaultsForTest({
        agents: { [kind]: { fullAccess: true, extraArgs: "" } },
      });
      const launched = launchAgent(kind, ovisModes, {});
      expect(launched).not.toBeNull();
      expect(launched!.kind).toBe(kind);
      const expectedFlags = ENGINE_FULL_ACCESS_FLAGS[kind] ?? [];
      if (expectedFlags.length === 0) {
        expect(launched!.args).toBeUndefined();
      } else {
        expect(launched!.args).toEqual([...expectedFlags]);
        for (const flag of launched!.args ?? []) {
          expect(typeof flag).toBe("string");
          expect(flag.length).toBeGreaterThan(0);
          expect(/[\r\n\0]/.test(flag)).toBe(false);
        }
      }
    }
  });
});
