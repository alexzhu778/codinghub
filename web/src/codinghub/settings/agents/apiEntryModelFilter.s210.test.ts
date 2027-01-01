import { describe, expect, it } from "bun:test";

import { filterModelsWithDefaultFallback } from "./apiEntryModelFilter.ts";

describe("filterModelsWithDefaultFallback (s210-s4)", () => {
  it("returns filtered results as-is when non-empty without mixing in defaultModel", () => {
    const models = ["gpt-5", "claude-sonnet-4"];
    const endpoints = {
      "gpt-5": ["/v1/responses"],
      "claude-sonnet-4": ["/v1/messages"],
    };

    const result = filterModelsWithDefaultFallback(
      models,
      "openai",
      "codex",
      endpoints,
      "claude-sonnet-4",
    );

    expect(result).toEqual(["gpt-5"]);
  });

  it("returns [] for commandcode + claude defaultModel even when present in models, and returns [matched] for other vendors", () => {
    const models = ["claude-sonnet-4", "claude-opus-4"];
    const endpoints = {
      "claude-sonnet-4": ["/v1/chat/completions"],
      "claude-opus-4": ["/v1/chat/completions"],
    };

    expect(
      filterModelsWithDefaultFallback(
        models,
        "commandcode",
        "claude",
        endpoints,
        "  claude-sonnet-4  ",
      ),
    ).toEqual([]);

    expect(
      filterModelsWithDefaultFallback(
        models,
        "openai",
        "claude",
        endpoints,
        "  claude-sonnet-4  ",
      ),
    ).toEqual(["claude-sonnet-4"]);
  });

  it("returns single-element fallback when filtered result is empty and defaultModel is absent from models", () => {
    const models = ["claude-sonnet-4"];

    const result = filterModelsWithDefaultFallback(
      models,
      "commandcode",
      "claude",
      undefined,
      "  gpt-5-fallback  ",
    );

    expect(result).toEqual(["gpt-5-fallback"]);
  });

  it("returns [] when filtered result is empty and defaultModel is empty, whitespace, undefined, or null", () => {
    const models = ["claude-sonnet-4"];

    expect(filterModelsWithDefaultFallback(models, "commandcode", "claude", undefined, "")).toEqual([]);
    expect(filterModelsWithDefaultFallback(models, "commandcode", "claude", undefined, "   ")).toEqual([]);
    expect(filterModelsWithDefaultFallback(models, "commandcode", "claude", undefined, undefined)).toEqual([]);
    expect(filterModelsWithDefaultFallback(models, "commandcode", "claude", undefined, null)).toEqual([]);
  });

  it("returns [] when models list is empty even with valid defaultModel (I-675)", () => {
    expect(filterModelsWithDefaultFallback([], "openai", "claude", undefined, "gpt-5")).toEqual([]);
  });
});
