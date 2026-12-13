/**
 * CH-25 support: the CodingHub launch-defaults cache behind the neutralization
 * seam in `web/src/lib/agentLaunchMode.ts`.
 *
 * The Ovis launch path used to replay model / effort / permission values that
 * Ovis itself had stored. Those stored values must not override CodingHub's
 * own "launch defaults" (GET /_portal/api/launch-defaults, the same source the
 * permissions settings page edits). This module therefore resolves permission
 * arguments purely from CodingHub's defaults:
 *
 *   - `fullAccess === true`  -> the engine's full-access flags below, which
 *     mirror `scripts/engines.json` (`fullAccessFlags`, the same table panel
 *     launches use);
 *   - a non-empty `extraArgs` -> parsed with `parseExtraArgsInput` and appended.
 *
 * Nothing here reads Ovis's stored launch modes and nothing writes any Ovis
 * setting or browser storage: Ovis's own stored values stay untouched so the
 * upstream interface remains usable if it is ever restored.
 *
 * The cache is module-level and lazy: the first lookup kicks off a single
 * fire-and-forget fetch (deduplicated while in flight) and returns [] until it
 * lands; later lookups reuse the cache. `refreshCodingHubLaunchDefaults` lets
 * a caller (e.g. the permissions settings page after a save) force a reload.
 */
import {
  fetchLaunchDefaults,
  normalizeLaunchDefaults,
  type LaunchDefaultEntry,
  type LaunchDefaults,
} from "../settings/permissions/api.ts";
import { parseExtraArgsInput } from "./api.ts";

/**
 * Full-access flags per engine kind, aligned with `scripts/engines.json`.
 * `agy` is the engine key there and `antigravity` its declared alias, so both
 * spellings map to the same flags.
 */
export const ENGINE_FULL_ACCESS_FLAGS: Readonly<Record<string, readonly string[]>> = {
  claude: ["--dangerously-skip-permissions"],
  codex: ["--dangerously-bypass-approvals-and-sandbox"],
  agy: ["--dangerously-skip-permissions"],
  antigravity: ["--dangerously-skip-permissions"],
  zcode: ["--mode", "yolo"],
  pi: ["--approve"],
  kimi: ["--auto"],
  opencode: ["--auto"],
  omp: ["--auto-approve"],
};

/** agy <-> antigravity, in both directions (engines.json declares the alias). */
const KIND_ALIASES: Readonly<Record<string, string>> = {
  agy: "antigravity",
  antigravity: "agy",
};

let cache: LaunchDefaults = { agents: {} };
let loaded = false;
/** Bumped by the test setters so a late fetch cannot overwrite their state. */
let generation = 0;
let inflight: Promise<LaunchDefaults> | null = null;

/** A snapshot of the current cache (empty agents until the first load lands). */
export function getCodingHubLaunchDefaults(): LaunchDefaults {
  const agents: Record<string, LaunchDefaultEntry> = {};
  for (const [agent, entry] of Object.entries(cache.agents)) {
    agents[agent] = { fullAccess: entry.fullAccess === true, extraArgs: entry.extraArgs ?? "" };
  }
  return { agents };
}

/** Seed the cache synchronously (tests only); cancels any in-flight load. */
export function setCodingHubLaunchDefaultsForTest(defaults: LaunchDefaults): void {
  generation += 1;
  cache = normalizeLaunchDefaults(defaults);
  loaded = true;
  inflight = null;
}

/** Drop the cache and allow the next lookup to lazy-load again (tests only). */
export function resetCodingHubLaunchDefaultsForTest(): void {
  generation += 1;
  cache = { agents: {} };
  loaded = false;
  inflight = null;
}

/**
 * (Re)load CodingHub's launch defaults from GET /_portal/api/launch-defaults
 * and store them in the module cache. Fetch failures resolve to empty agents
 * (see `fetchLaunchDefaults`), never to a throw.
 */
export async function refreshCodingHubLaunchDefaults(
  fetchImpl: typeof fetch = fetch,
): Promise<LaunchDefaults> {
  const gen = generation;
  const run = (async (): Promise<LaunchDefaults> => {
    const defaults = await fetchLaunchDefaults(fetchImpl);
    if (gen === generation) {
      cache = defaults;
      loaded = true;
    }
    return cache;
  })();
  inflight = run;
  try {
    return await run;
  } finally {
    if (inflight === run) inflight = null;
  }
}

function ensureLoaded(): void {
  if (loaded || inflight !== null) return;
  void refreshCodingHubLaunchDefaults().catch(() => undefined);
}

function entryFor(kind: string): LaunchDefaultEntry | undefined {
  const direct = cache.agents[kind];
  if (direct !== undefined) return direct;
  const alias = KIND_ALIASES[kind];
  return alias !== undefined ? cache.agents[alias] : undefined;
}

function flagsFor(kind: string): readonly string[] {
  const direct = ENGINE_FULL_ACCESS_FLAGS[kind];
  if (direct !== undefined) return direct;
  const alias = KIND_ALIASES[kind];
  return alias !== undefined ? (ENGINE_FULL_ACCESS_FLAGS[alias] ?? []) : [];
}

/**
 * Permission arguments for an Ovis-path launch of `kind`, from CodingHub's
 * launch defaults only: the engine's full-access flags when that agent's
 * default is full access, followed by its default extra args. Returns []
 * when no entry exists (yet). Never consults Ovis's stored launch modes.
 */
export function codingHubPermissionArgs(kind: string): string[] {
  ensureLoaded();
  const entry = entryFor(kind);
  if (entry === undefined) return [];
  const args: string[] = [];
  if (entry.fullAccess === true) args.push(...flagsFor(kind));
  const extraArgs = typeof entry.extraArgs === "string" ? entry.extraArgs : "";
  if (extraArgs.trim() !== "") args.push(...parseExtraArgsInput(extraArgs));
  return args;
}
