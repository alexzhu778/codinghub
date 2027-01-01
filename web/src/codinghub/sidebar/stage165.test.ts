import { describe, expect, it } from "bun:test";
import {
  fetchPanelProfiles,
  fetchRotateCapabilities,
  isRetiredLiveSnapshotProfile,
} from "./api.ts";
import { ROTATE_API_UNMOUNTED_VALUE, resolveRotateEfforts, resolveRotateModelsForProfile, resolveRotateProfileOptions } from "./SessionRow.tsx";
import { fetchLaunchProfiles } from "../session/api.ts";
import { refreshAgentEnv, startAgentLoginTerminal } from "../settings/agents/api.ts";
import type { RotateCapabilityAgent } from "./types.ts";

function jsonResp(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

describe("Stage 165 W1-C: per-profile rotate models, OpenCode-live retirement, TUI login & refresh-env", () => {
  it("B3: parses per-profile models in fetchRotateCapabilities and switches dynamically via resolveRotateModelsForProfile", async () => {
    const fakeFetch = async () =>
      jsonResp({
        ok: true,
        agents: [
          {
            engine: "claude",
            label: "Claude Code",
            models: [{ id: "claude-default", label: "Default", efforts: ["medium"] }],
            profiles: [
              {
                profileId: "builtin-host-claude",
                kind: "native",
                isHostDefault: true,
                models: [{ id: "claude-host-model", label: "Host Model", efforts: ["high"] }],
              },
              {
                profileId: "prof-claude-work",
                kind: "account",
                models: [
                  { id: "claude-opus-4-6", label: "Opus 4.6", efforts: ["low", "max"] },
                  { id: "claude-sonnet-4-6", label: "Sonnet 4.6", efforts: ["medium"] },
                ],
              },
              {
                profileId: "OpenCode-live",
                name: "OpenCode-live",
                authKind: "live_snapshot",
                models: [{ id: "ghost-model" }],
              },
            ],
          },
        ],
      });

    const res = await fetchRotateCapabilities(fakeFetch as unknown as typeof fetch);
    expect(res.ok).toBe(true);
    const agent = res.data?.agents?.[0] as RotateCapabilityAgent;
    expect(agent.profiles?.map((p) => p.profileId)).toEqual([
      "builtin-host-claude",
      "prof-claude-work",
    ]);

    expect(resolveRotateModelsForProfile(agent, "prof-claude-work").map((m) => m.id)).toEqual([
      "claude-opus-4-6",
      "claude-sonnet-4-6",
    ]);
    expect(resolveRotateModelsForProfile(agent, "native").map((m) => m.id)).toEqual([
      "claude-host-model",
    ]);
    expect(resolveRotateModelsForProfile(agent, "").map((m) => m.id)).toEqual([
      "claude-default",
    ]);
    expect(resolveRotateEfforts(agent, "claude-opus-4-6", "prof-claude-work")).toEqual([
      "low",
      "max",
    ]);
  });

  it("C2 (I-378): strips live_snapshot and OpenCode-live from fetchPanelProfiles and fetchLaunchProfiles", async () => {
    const raw = [
      { id: "builtin-host-opencode", agent: "opencode", name: "本机 OpenCode", authKind: "host" },
      { id: "OpenCode-live", agent: "opencode", name: "OpenCode-live", authKind: "live_snapshot" },
      { id: "legacy-snap", agent: "opencode", name: "Legacy", authKind: "live_snapshot" },
    ];
    const fakeFetch = async () => jsonResp(raw);

    expect(isRetiredLiveSnapshotProfile(raw[1])).toBe(true);
    expect(isRetiredLiveSnapshotProfile(raw[0])).toBe(false);

    const panelRes = await fetchPanelProfiles("opencode", fakeFetch as unknown as typeof fetch);
    expect(panelRes.ok).toBe(true);
    expect(panelRes.data?.map((p) => p.id)).toEqual(["builtin-host-opencode"]);

    const launchRes = await fetchLaunchProfiles("opencode", fakeFetch as unknown as typeof fetch);
    expect(launchRes.map((p) => p.id)).toEqual(["builtin-host-opencode"]);
  });

  it("C1 & C3: calls generalized /agents/{agent}/login-terminal and /agents/{agent}/refresh-env", async () => {
    const calls: Array<{ url: string; method?: string; body?: string }> = [];
    const fakeFetch = async (input: string | URL | Request, init?: RequestInit) => {
      calls.push({
        url: String(input),
        method: init?.method,
        body: typeof init?.body === "string" ? init.body : undefined,
      });
      return jsonResp({ ok: true, paneId: "hc-term-42", reused: false });
    };

    const loginRes = await startAgentLoginTerminal("gemini", undefined, fakeFetch as unknown as typeof fetch);
    expect(loginRes.ok).toBe(true);
    expect(loginRes.paneId).toBe("hc-term-42");

    const refreshRes = await refreshAgentEnv("kimi", "kimi-sub-1", fakeFetch as unknown as typeof fetch);
    expect(refreshRes.ok).toBe(true);

    expect(calls).toEqual([
      { url: "/_panel/api/v1/agents/gemini/login-terminal", method: "POST", body: undefined },
      {
        url: "/_panel/api/v1/agents/kimi/refresh-env",
        method: "POST",
        body: JSON.stringify({ profileId: "kimi-sub-1" }),
      },
    ]);
  });

  it("C930+C932 (I-375): claude/codex rotate modal shows single fixed API environment (mounted id/name, disabled when unmounted) plus non-API profiles; other engines keep per-card api_key listing; models link by mounted id", async () => {
    const fakeFetch = async () =>
      jsonResp({
        ok: true,
        agents: [
          {
            engine: "codex",
            label: "Codex",
            models: [{ id: "codex-default", label: "Default" }],
            profiles: [
              {
                profileId: "builtin-host-codex",
                profileName: "本机 Codex",
                authKind: "host",
                isHostDefault: true,
                authed: true,
                models: [{ id: "codex-host-model" }],
              },
              {
                profileId: "opencode-go",
                profileName: "opencode-go",
                authKind: "api_key",
                isHostDefault: false,
                authed: true,
                models: [
                  { id: "gpt-api-1", label: "API One" },
                  { id: "gpt-api-2", label: "API Two" },
                ],
              },
              {
                profileId: "kimi-card",
                profileName: "kimi",
                authKind: "api_key",
                isHostDefault: false,
                authed: true,
                models: [{ id: "kimi-model-1", label: "Kimi" }],
              },
              {
                profileId: "prof-codex-sub",
                profileName: "订阅副本",
                authKind: "subscription",
                isHostDefault: false,
                authed: true,
                models: [{ id: "codex-sub-model" }],
              },
              {
                profileId: "prof-codex-unauthed",
                profileName: "未登录订阅",
                authKind: "subscription",
                isHostDefault: false,
                authed: false,
                models: [{ id: "codex-sub-model" }],
              },
              {
                profileId: "OpenCode-live",
                profileName: "OpenCode-live",
                authKind: "live_snapshot",
                isHostDefault: false,
                authed: true,
                models: [{ id: "ghost-model" }],
              },
            ],
          },
        ],
      });

    const res = await fetchRotateCapabilities(fakeFetch as unknown as typeof fetch);
    expect(res.ok).toBe(true);
    const agent = res.data?.agents?.[0] as RotateCapabilityAgent;
    // 后端 profileName 字段被前端正确读取为 name；退役快照在解析层即被剔除
    expect(agent.profiles?.map((p) => [p.profileId, p.name])).toEqual([
      ["builtin-host-codex", "本机 Codex"],
      ["opencode-go", "opencode-go"],
      ["kimi-card", "kimi"],
      ["prof-codex-sub", "订阅副本"],
      ["prof-codex-unauthed", "未登录订阅"],
    ]);
    // C932：codex 的 API 部分只出现固定一项（值=mountedProfileId，名称随挂载变），
    // kimi-card 等其余 api_key 卡不再逐张列出；订阅副本（非 API 环境）仍列出，
    // 未 authed 与宿主默认被剔除。选中固定项提交的即 mountedProfileId。
    const mountedGo = resolveRotateProfileOptions(agent, [], {
      mountedProfileId: "opencode-go",
      mountedName: "opencode-go",
    });
    expect(mountedGo[0]).toEqual({ id: "opencode-go", name: "opencode-go", apiEnvironment: true });
    expect(mountedGo.map((o) => o.id)).toEqual(["opencode-go", "prof-codex-sub"]);
    // 改挂 kimi：固定项名称随挂载变化，值随之变为 kimi 卡 id（模型按该卡联动）
    const mountedKimi = resolveRotateProfileOptions(agent, [], {
      mountedProfileId: "kimi-card",
      mountedName: "kimi",
    });
    expect(mountedKimi[0]).toEqual({ id: "kimi-card", name: "kimi", apiEnvironment: true });
    expect(mountedKimi.map((o) => o.id)).toEqual(["kimi-card", "prof-codex-sub"]);
    expect(resolveRotateModelsForProfile(agent, "kimi-card").map((m) => m.id)).toEqual(["kimi-model-1"]);
    // 未挂载：固定项禁用（哨兵值不提交），订阅副本仍可选
    const unmounted = resolveRotateProfileOptions(agent, [], {
      mountedProfileId: null,
      mountedName: null,
    });
    expect(unmounted[0]).toEqual({
      id: ROTATE_API_UNMOUNTED_VALUE,
      name: "",
      apiEnvironment: true,
      disabled: true,
    });
    expect(unmounted.map((o) => o.id)).toEqual([ROTATE_API_UNMOUNTED_VALUE, "prof-codex-sub"]);
    // 选中 API 专用环境后模型下拉按挂载卡 models 联动（B3）
    expect(resolveRotateModelsForProfile(agent, "opencode-go").map((m) => m.id)).toEqual([
      "gpt-api-1",
      "gpt-api-2",
    ]);

    // 其他引擎维持 C930：逐张列出 authed api_key 卡
    const kimiAgent: RotateCapabilityAgent = {
      engine: "kimi",
      profiles: [
        { profileId: "kimi-api", name: "kimi", authKind: "api_key", authed: true, models: [{ id: "k1" }] },
      ],
    };
    expect(resolveRotateProfileOptions(kimiAgent, [])).toEqual([{ id: "kimi-api", name: "kimi" }]);

    // 回退：能力接口没有返回 profiles 时用面板列表——非 claude/codex 不排除 api_key，
    // claude/codex 则排除逐卡 api_key 只留固定项；宿主默认与退役快照始终剔除
    const panelProfiles = [
      { id: "builtin-host-codex", agent: "codex", name: "本机 Codex", authKind: "host", isHostDefault: true },
      { id: "opencode-go", agent: "codex", name: "opencode-go", authKind: "api_key" },
      { id: "prof-codex-sub", agent: "codex", name: "订阅副本", authKind: "subscription" },
      { id: "OpenCode-live", agent: "codex", name: "OpenCode-live", authKind: "live_snapshot" },
    ] as Parameters<typeof resolveRotateProfileOptions>[1];
    const idsOf = (opts: ReturnType<typeof resolveRotateProfileOptions>) =>
      opts.map((o) => o.id).sort();
    expect(idsOf(resolveRotateProfileOptions({ engine: "kimi" }, panelProfiles))).toEqual([
      "opencode-go",
      "prof-codex-sub",
    ]);
    expect(idsOf(resolveRotateProfileOptions(null, panelProfiles))).toEqual([
      "opencode-go",
      "prof-codex-sub",
    ]);
    const ccFallback = resolveRotateProfileOptions({ engine: "codex" }, panelProfiles, {
      mountedProfileId: "opencode-go",
      mountedName: "opencode-go",
    });
    expect(ccFallback[0]).toEqual({ id: "opencode-go", name: "opencode-go", apiEnvironment: true });
    expect(idsOf(ccFallback)).toEqual(["opencode-go", "prof-codex-sub"]);
  });
});
