export const COMMANDCODE_CLAUDE_FORBIDDEN_MSG = "Command Code 上不能用 Claude 模型，会耗尽额度";

export function isCommandCodeVendor(vendorId: string): boolean {
  return vendorId.trim().toLowerCase() === "commandcode";
}

export function isCommandCodeClaudeModel(modelId: string): boolean {
  const lower = modelId.trim().toLowerCase();
  return lower.startsWith("claude-") || lower.startsWith("anthropic/claude-");
}

export function modelSupportsAgentEndpoints(
  agent: string,
  supportedEndpoints?: string[] | null,
): boolean {
  if (!supportedEndpoints || supportedEndpoints.length === 0) return true;
  if (agent === "claude") return supportedEndpoints.some((e) => e.includes("/messages"));
  if (agent === "codex") return supportedEndpoints.some((e) => e.includes("/responses"));
  return true;
}

export function collectSupportedEndpoints(value: unknown, depth = 0): Record<string, string[]> {
  if (depth > 4 || !value || typeof value !== "object") return {};
  const out: Record<string, string[]> = {};
  if (Array.isArray(value)) {
    for (const item of value) {
      const r = item && typeof item === "object" ? (item as Record<string, unknown>) : null;
      const id = String(r?.id ?? r?.name ?? r?.model ?? "").split("[1M]").join("").trim();
      const ep = r?.supportedEndpoints ?? r?.supported_endpoints;
      const list = Array.isArray(ep) ? ep.filter((x): x is string => typeof x === "string" && x.trim() !== "") : [];
      if (id && list.length > 0) out[id] = list;
    }
    return out;
  }
  const r = value as Record<string, unknown>;
  for (const k of ["modelDetails", "model_details", "availableModels", "available_models", "models", "runtimeSettings", "entry", "poolEntry", "pool", "data", "result"])
    if (r[k] && typeof r[k] === "object") Object.assign(out, collectSupportedEndpoints(r[k], depth + 1));
  return out;
}

export function filterModelsForApiEntry(
  models: string[],
  vendorId: string,
  agent: string,
  endpointsByModel?: Record<string, string[] | undefined>,
): string[] {
  const isCc = isCommandCodeVendor(vendorId);
  return models.filter((id) => {
    if (isCc && isCommandCodeClaudeModel(id)) return false;
    return modelSupportsAgentEndpoints(agent, endpointsByModel?.[id] ?? endpointsByModel?.[id.split("[1M]").join("").trim()]);
  });
}

export function filterModelsWithDefaultFallback(
  models: string[],
  vendorId: string,
  agent: string,
  endpointsByModel?: Record<string, string[] | undefined>,
  defaultModel?: string | null,
): string[] {
  const filtered = filterModelsForApiEntry(models, vendorId, agent, endpointsByModel);
  if (filtered.length > 0) return filtered;
  const trimmedDefault = defaultModel?.trim() ?? "";
  if (models.length === 0 || trimmedDefault === "") return [];
  if (isCommandCodeVendor(vendorId) && isCommandCodeClaudeModel(trimmedDefault)) return [];
  const matched = models.find((id) => id === trimmedDefault);
  return [matched ?? trimmedDefault];
}

export function findCommandCodeClaudeViolation(
  vendorId: string,
  modelIds: Array<string | null | undefined>,
): string | null {
  if (!isCommandCodeVendor(vendorId)) return null;
  for (const id of modelIds) {
    if (id && isCommandCodeClaudeModel(id)) return COMMANDCODE_CLAUDE_FORBIDDEN_MSG;
  }
  return null;
}

export function formatEntryTimestamp(raw: string): string {
  const trimmed = raw.trim();
  if (trimmed === "") return "";
  const date = new Date(trimmed);
  if (Number.isNaN(date.getTime())) return trimmed;
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}
