import { describe, expect, test } from "bun:test";
import {
  buildEditablePoolModels,
  deselectAllPoolModels,
  mergeFetchedPoolModels,
  selectAllPoolModels,
  togglePoolModelSelection,
} from "./poolModelSelection.ts";
import {
  collectSupportedEndpoints,
  COMMANDCODE_CLAUDE_FORBIDDEN_MSG,
  filterModelsForApiEntry,
  findCommandCodeClaudeViolation,
} from "../agents/apiEntryModelFilter.ts";
import { VENDOR_PRESETS } from "./vendorRegistry.ts";
import { zh } from "../../i18n/zh.ts";
import { en } from "../../i18n/en.ts";

describe("Stage 207-S1 poolModelSelection & Erratum 7", () => {
  test("buildEditablePoolModels unions modelDetails with savedModels preserving order", () => {
    const out = buildEditablePoolModels(
      ["deepseek/deepseek-v4.1-flash"],
      [{ id: "deepseek/deepseek-v4.1-flash" }, { id: "z-ai/glm-5.3-flash" }],
    );
    expect(out).toEqual(["deepseek/deepseek-v4.1-flash", "z-ai/glm-5.3-flash"]);
  });

  test("select all / deselect all / toggle helpers", () => {
    const all = ["a", "b", "c"];
    expect(selectAllPoolModels(all)).toEqual(["a", "b", "c"]);
    expect(deselectAllPoolModels()).toEqual([]);
    expect(togglePoolModelSelection(["a"], "b", true)).toEqual(["a", "b"]);
    expect(togglePoolModelSelection(["a", "b"], "a", false)).toEqual(["b"]);
  });

  test("mergeFetchedPoolModels keeps missing selected models marked stale", () => {
    expect(mergeFetchedPoolModels(["m2", "m3"], ["m1", "m2"])).toEqual({
      availableModels: ["m2", "m3", "m1"],
      staleModels: ["m1"],
    });
  });
});

describe("Stage 207-S1 Command Code anti-burn & endpoint filter", () => {
  test("placeholder is user_... in vendorRegistry", () => {
    const cc = VENDOR_PRESETS.find((v) => v.id === "commandcode");
    expect(cc?.apiKeyPlaceholder).toBe("user_...");
  });

  test("filterModelsForApiEntry excludes claude-* and anthropic/claude-* on Command Code and filters endpoints", () => {
    const models = ["deepseek/deepseek-v4.1-flash", "claude-sonnet-4-5", "anthropic/claude-opus-4", "z-ai/glm-5.3-flash"];
    const eps = {
      "deepseek/deepseek-v4.1-flash": ["/v1/messages", "/v1/responses"],
      "z-ai/glm-5.3-flash": ["/v1/messages"],
    };
    expect(filterModelsForApiEntry(models, "commandcode", "claude", eps)).toEqual([
      "deepseek/deepseek-v4.1-flash",
      "z-ai/glm-5.3-flash",
    ]);
    expect(filterModelsForApiEntry(models, "commandcode", "codex", eps)).toEqual([
      "deepseek/deepseek-v4.1-flash",
    ]);
  });

  test("findCommandCodeClaudeViolation returns exact Chinese message", () => {
    expect(findCommandCodeClaudeViolation("commandcode", ["deepseek/deepseek-v4.1-flash"])).toBeNull();
    expect(findCommandCodeClaudeViolation("commandcode", ["claude-sonnet-4-5"])).toBe(COMMANDCODE_CLAUDE_FORBIDDEN_MSG);
    expect(findCommandCodeClaudeViolation("commandcode", ["anthropic/claude-opus-4"])).toBe(COMMANDCODE_CLAUDE_FORBIDDEN_MSG);
    expect(findCommandCodeClaudeViolation("custom", ["claude-sonnet-4-5"])).toBeNull();
  });

  test("i18n titles match Erratum 8 scope exactly", () => {
    expect(zh["apiPool.models"]).toBe("可用模型（只影响 claude、codex）");
    expect(en["apiPool.models"]).toBe("Available models (claude and codex only)");
    expect(zh["apiEntryDialog.availableModels"]).toBe("可用模型");
    expect(en["apiEntryDialog.availableModels"]).toBe("Available models");
  });

  test("collectSupportedEndpoints -> filterModelsForApiEntry on load and refresh", () => {
    const loadEntry = {
      models: ["m-msg", "m-resp", "m-both", "m-empty", "claude-sonnet-4-5", "anthropic/claude-opus-4"],
      modelDetails: [
        { id: "m-msg", supportedEndpoints: ["/v1/messages"] },
        { id: "m-resp", supported_endpoints: ["/v1/responses"] },
        { id: "m-both[1M]", supportedEndpoints: ["/v1/messages", "/v1/responses"] },
      ],
    };
    const loadEndpoints = collectSupportedEndpoints(loadEntry);
    expect(filterModelsForApiEntry(loadEntry.models, "commandcode", "claude", loadEndpoints)).toEqual([
      "m-msg",
      "m-both",
      "m-empty",
    ]);
    expect(filterModelsForApiEntry(loadEntry.models, "commandcode", "codex", loadEndpoints)).toEqual([
      "m-resp",
      "m-both",
      "m-empty",
    ]);

    const refreshBody = {
      entry: {
        models: ["m-msg", "m-resp", "m-new-resp", "m-new-msg", "claude-3-7-sonnet"],
        model_details: [
          { id: "m-new-resp", supportedEndpoints: ["/v1/responses"] },
          { id: "m-new-msg", supported_endpoints: ["/v1/messages"] },
        ],
      },
    };
    const nextEndpoints = { ...loadEndpoints, ...collectSupportedEndpoints(refreshBody) };
    expect(filterModelsForApiEntry(refreshBody.entry.models, "commandcode", "claude", nextEndpoints)).toEqual([
      "m-msg",
      "m-new-msg",
    ]);
    expect(filterModelsForApiEntry(refreshBody.entry.models, "commandcode", "codex", nextEndpoints)).toEqual([
      "m-resp",
      "m-new-resp",
    ]);
  });
});
