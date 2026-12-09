// L2 引擎能力目录：只读解析 scripts/engines.json，供 L3 与 CLI 复用。
//
// 本模块只依赖 node:fs / node:path / node:url，不导入上层模块、不创建子进程、
// 不终止宿主进程；任何读取或解析异常都降级为空目录，绝不影响调用方主流程。

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export const CORE_PROTOCOL_VERSION = 1;

export const CORE_CAPABILITIES = Object.freeze([
  'mcp',
  'bridge-events',
  'idempotency',
  'engine-capabilities',
  'protocol-handshake',
]);

export const DEFAULT_ENGINES_JSON_PATH = fileURLToPath(new URL('../../scripts/engines.json', import.meta.url));

const DEFAULT_ENGINES_JSON_RESOLVED = resolve(DEFAULT_ENGINES_JSON_PATH);

let defaultCatalogCache = null;

// 记录每条能力对象对应的 hcAgentAliases（不进入可枚举字段）。
const extraAliasesMap = new WeakMap();

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function normalizedStringArray(value) {
  if (!Array.isArray(value)) return Object.freeze([]);
  return Object.freeze(value.map((item) => String(item)));
}

function deriveCapability(id, spec) {
  const aliases = Array.isArray(spec.aliases)
    ? Object.freeze(spec.aliases.map((item) => String(item)))
    : Object.freeze([]);
  const channels = Array.isArray(spec.mail?.channels) ? spec.mail.channels : null;
  const capability = Object.freeze({
    id,
    kind: typeof spec.kind === 'string' && spec.kind.trim() ? spec.kind.trim() : 'unknown',
    seat: Boolean(spec.seat),
    hcAgent: typeof spec.hcAgent === 'string' && spec.hcAgent.trim() ? spec.hcAgent.trim() : null,
    aliases,
    nativeIdle: spec.input?.status?.source === 'herdr-7501',
    mailChannels: Object.freeze(channels ? channels.map((item) => String(item)) : []),
    hardMail: Array.isArray(channels) && channels.some((channel) => channel !== 'pty'),
    watchIdleCorrection: Array.isArray(channels) && channels.includes('watch'),
    canSpawnSubcli: Boolean(spec.subcli?.canSpawn),
    canBeSubcli: Boolean(spec.subcli?.canBeSubcli),
    inPlaceRotate: Boolean(spec.rotate?.supportsInPlaceNew),
    sessionResume: Boolean(spec.resumeCmd),
  });
  extraAliasesMap.set(capability, normalizedStringArray(spec.hcAgentAliases));
  return capability;
}

function buildCatalog(parsed) {
  if (!isPlainObject(parsed)) return Object.freeze({});
  const source = isPlainObject(parsed.engines) ? parsed.engines : parsed;
  const catalog = {};
  for (const [rawId, spec] of Object.entries(source)) {
    if (!isPlainObject(spec)) continue;
    const id = String(rawId);
    catalog[id] = deriveCapability(id, spec);
  }
  return Object.freeze(catalog);
}

function readCatalog(targetPath) {
  try {
    const parsed = JSON.parse(readFileSync(targetPath, 'utf8'));
    return buildCatalog(parsed);
  } catch {
    return Object.freeze({});
  }
}

/** 清空默认路径缓存（测试隔离用）。 */
export function resetEngineCapabilitiesCache() {
  defaultCatalogCache = null;
}

/**
 * 读取引擎能力目录。
 * 默认路径维护模块级缓存；显式传入其他路径时直接读盘且不污染默认缓存。
 */
export function loadEngineCapabilities({ enginesJsonPath = DEFAULT_ENGINES_JSON_PATH } = {}) {
  const targetPath = resolve(String(enginesJsonPath));
  if (targetPath === DEFAULT_ENGINES_JSON_RESOLVED) {
    if (defaultCatalogCache === null) defaultCatalogCache = readCatalog(targetPath);
    return defaultCatalogCache;
  }
  return readCatalog(targetPath);
}

/** 按引擎 id / hcAgent / 别名大小写无关查找能力对象。 */
export function findEngineCapability(nameOrApp, catalog = loadEngineCapabilities()) {
  const wanted = String(nameOrApp ?? '').trim().toLowerCase();
  if (!wanted) return null;
  for (const capability of Object.values(isPlainObject(catalog) ? catalog : {})) {
    if (!isPlainObject(capability)) continue;
    const names = [
      capability.id,
      capability.hcAgent,
      ...(Array.isArray(capability.aliases) ? capability.aliases : []),
      ...(extraAliasesMap.get(capability) ?? []),
    ];
    if (names.some((name) => String(name ?? '').trim().toLowerCase() === wanted)) return capability;
  }
  return null;
}

/** 该引擎是否依赖 watch 通道做 working → idle_watching 纠偏。 */
export function engineUsesWatchIdleCorrection(nameOrApp, catalog = loadEngineCapabilities()) {
  return Boolean(findEngineCapability(nameOrApp, catalog)?.watchIdleCorrection);
}

/** core.health 使用的紧凑能力摘要（仅 8 个布尔键）。 */
export function buildEngineCapabilitiesSummary(catalog = loadEngineCapabilities()) {
  const summary = {};
  for (const [id, capability] of Object.entries(isPlainObject(catalog) ? catalog : {})) {
    if (!isPlainObject(capability)) continue;
    summary[id] = {
      seat: Boolean(capability.seat),
      nativeIdle: Boolean(capability.nativeIdle),
      hardMail: Boolean(capability.hardMail),
      watchIdleCorrection: Boolean(capability.watchIdleCorrection),
      canSpawnSubcli: Boolean(capability.canSpawnSubcli),
      canBeSubcli: Boolean(capability.canBeSubcli),
      inPlaceRotate: Boolean(capability.inPlaceRotate),
      sessionResume: Boolean(capability.sessionResume),
    };
  }
  return summary;
}
