// CodingHub subcli 能力与目录访问策略（单源真身）：解析 config/subcli-policy.toml 并按席位/角色/适配器翻译为生效策略。
// 只依赖 node:fs、node:path、node:url 与 ../config/toml.mjs（零同步子进程，位于 engines 静态闭包内安全）。

import { readFileSync, statSync } from 'node:fs';
import { dirname, isAbsolute, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseToml } from '../config/toml.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));

export const DEFAULT_SUBCLI_POLICY_PATH = resolve(HERE, '..', '..', 'config', 'subcli-policy.toml');

// 按 absPath + mtimeMs + size 缓存解析结果；文件变更后自动重解析。
const policyCache = new Map();

function isPlainTable(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

function isValidSingleSegmentDirName(value) {
  if (typeof value !== 'string' || value === '') return false;
  if (value === '.' || value === '..') return false;
  if (value.includes('/') || value.includes('\\')) return false;
  if (value.includes('\0')) return false;
  return true;
}

function validateSubcliPolicy(policy, absPath) {
  const fail = (reason) => {
    throw new Error(`codinghub subcli 策略文件不合法（${absPath}）：${reason}`);
  };

  if (!isPlainTable(policy)) fail('策略根必须为表');
  if (policy.schema_version !== 1) {
    fail(`schema_version 必须为 1，收到: ${JSON.stringify(policy.schema_version)}`);
  }

  const defaults = policy.defaults;
  if (!isPlainTable(defaults)) fail('缺少 [defaults] 表');

  const allowed = defaults.allowed_read_dirs;
  if (!Array.isArray(allowed) || allowed.length === 0) {
    fail('defaults.allowed_read_dirs 必须为非空字符串数组');
  }
  for (const item of allowed) {
    if (!isValidSingleSegmentDirName(item)) {
      fail(`defaults.allowed_read_dirs 每项必须为合法单段相对目录名（不含 ..、/、\\ 与空串），收到: ${JSON.stringify(item)}`);
    }
  }

  const forbidden = defaults.forbidden_dirs;
  if (!Array.isArray(forbidden)) {
    fail('defaults.forbidden_dirs 必须为字符串数组');
  }
  for (const item of forbidden) {
    if (typeof item !== 'string' || item === '') {
      fail(`defaults.forbidden_dirs 每项必须为非空字符串，收到: ${JSON.stringify(item)}`);
    }
  }

  const forbiddenSet = new Set(forbidden);
  for (const item of allowed) {
    if (forbiddenSet.has(item)) {
      fail(`allowed_read_dirs 与 forbidden_dirs 不得交叠，冲突项: "${item}"`);
    }
  }

  const defaultProfiles = isPlainTable(policy.profiles) ? policy.profiles.default : null;
  if (!isPlainTable(defaultProfiles)) fail('缺少 [profiles.default] 表');
  for (const roleKey of ['read', 'write']) {
    const profile = defaultProfiles[roleKey];
    if (!isPlainTable(profile)) fail(`缺少 profiles.default.${roleKey} 表`);
    if (typeof profile.network !== 'boolean') {
      fail(`profiles.default.${roleKey}.network 必须为布尔值，收到: ${JSON.stringify(profile.network)}`);
    }
    if (typeof profile.allow_task_network_override !== 'boolean') {
      fail(`profiles.default.${roleKey}.allow_task_network_override 必须为布尔值，收到: ${JSON.stringify(profile.allow_task_network_override)}`);
    }
  }

  if (isPlainTable(policy.adapters)) {
    for (const [adapterName, adapterCfg] of Object.entries(policy.adapters)) {
      if (!isPlainTable(adapterCfg)) continue;
      if (adapterCfg.network_extension_package !== undefined) {
        const pkg = adapterCfg.network_extension_package;
        if (typeof pkg !== 'string') {
          fail(`adapters.${adapterName}.network_extension_package 必须为字符串，收到: ${JSON.stringify(pkg)}`);
        }
        if (pkg !== '' && (pkg.includes('..') || pkg.includes('/') || pkg.includes('\\') || pkg.includes('\0'))) {
          fail(`adapters.${adapterName}.network_extension_package 不得含 ..、/、\\ 与空字符，收到: ${JSON.stringify(pkg)}`);
        }
      }
      if (adapterCfg.network_extension_entries !== undefined) {
        const entries = adapterCfg.network_extension_entries;
        if (!Array.isArray(entries)) {
          fail(`adapters.${adapterName}.network_extension_entries 必须为字符串数组，收到: ${JSON.stringify(entries)}`);
        }
        for (const item of entries) {
          if (typeof item !== 'string' || item === '' || item.includes('..') || item.includes('\0') || isAbsolute(item)) {
            fail(`adapters.${adapterName}.network_extension_entries 每项必须为非空相对路径（不含 .. 与空字符），收到: ${JSON.stringify(item)}`);
          }
        }
      }
      if (adapterCfg.network_retrieval_only !== undefined && typeof adapterCfg.network_retrieval_only !== 'boolean') {
        fail(`adapters.${adapterName}.network_retrieval_only 必须为布尔值，收到: ${JSON.stringify(adapterCfg.network_retrieval_only)}`);
      }
    }
  }
}

export function loadSubcliPolicy(policyPath = DEFAULT_SUBCLI_POLICY_PATH) {
  const absPath = resolve(String(policyPath ?? ''));
  let stat;
  try {
    stat = statSync(absPath);
  } catch (err) {
    throw new Error(`codinghub subcli 策略文件不存在或不可读：${absPath}（${err?.message || String(err)}）`);
  }

  const cacheKey = absPath;
  const cached = policyCache.get(cacheKey);
  if (cached && cached.mtimeMs === stat.mtimeMs && cached.size === stat.size) {
    return cached.policy;
  }

  let text;
  try {
    text = readFileSync(absPath, 'utf8');
  } catch (err) {
    throw new Error(`codinghub subcli 策略文件读取失败：${absPath}（${err?.message || String(err)}）`);
  }

  const policy = parseToml(text, { file: absPath });
  validateSubcliPolicy(policy, absPath);
  policyCache.set(cacheKey, { mtimeMs: stat.mtimeMs, size: stat.size, policy });
  return policy;
}

export function resolveSubcliPolicy({
  parentPosition = '',
  role = 'read',
  adapter = '',
  taskNetwork = null,
  projectRoot = '',
  worktreeDir = '',
  policyPath = DEFAULT_SUBCLI_POLICY_PATH,
} = {}) {
  const policy = loadSubcliPolicy(policyPath);

  const pos = String(parentPosition || '').trim().toLowerCase() || 'default';
  const r = role === 'write' ? 'write' : 'read';
  const adapterKey = String(adapter || '').trim().toLowerCase();

  const profile = policy.profiles?.[pos]?.[r] ?? policy.profiles?.default?.[r];
  if (!isPlainTable(profile)) {
    return {
      ok: false,
      code: 'INVALID_POLICY_PROFILE',
      error: `codinghub subcli 策略缺少 profiles.default.${r} 表，无法解析席位 "${pos}" 的 ${r} 能力`,
    };
  }

  if (taskNetwork !== null && taskNetwork !== undefined && typeof taskNetwork !== 'boolean') {
    return {
      ok: false,
      code: 'INVALID_NETWORK_OPTION',
      error: `任务单 network 必须为 true 或 false，收到: ${JSON.stringify(taskNetwork)}`,
    };
  }

  if (taskNetwork === true && !profile.allow_task_network_override) {
    return {
      ok: false,
      code: 'NETWORK_OVERRIDE_FORBIDDEN',
      error: `策略禁止在当前席位/角色（${pos}/${r}）开启联网（network: true）`,
    };
  }

  let network = (taskNetwork === null || taskNetwork === undefined)
    ? Boolean(profile.network)
    : Boolean(taskNetwork);
  // 双重保险：write 角色强制断网，无论任务单如何声明。
  if (r === 'write') network = false;

  const allowedReadAbsDirs = [];
  if (String(projectRoot || '').trim()) {
    const rootAbs = resolve(String(projectRoot));
    const seen = new Set();
    const forbiddenSet = new Set(
      (Array.isArray(policy.defaults.forbidden_dirs) ? policy.defaults.forbidden_dirs : [])
        .map((d) => String(d)),
    );
    for (const dirName of policy.defaults.allowed_read_dirs) {
      const abs = resolve(rootAbs, dirName);
      const rel = relative(rootAbs, abs);
      if (!rel || rel === '..' || rel.startsWith(`..${'/'}`) || rel.startsWith('..\\') || isAbsolute(rel)) {
        continue;
      }
      const firstSegment = rel.split('/')[0].split('\\')[0];
      if (forbiddenSet.has(firstSegment)) continue;
      if (seen.has(abs)) continue;
      seen.add(abs);
      allowedReadAbsDirs.push(abs);
    }
  }

  const worktreeAbsDir = (r === 'write' && String(worktreeDir || '').trim())
    ? resolve(String(worktreeDir))
    : '';

  const adapterCfg = policy.adapters?.[adapterKey] || null;

  return {
    ok: true,
    parentPosition: pos,
    role: r,
    adapter: adapterKey,
    network,
    allowTaskNetworkOverride: Boolean(profile.allow_task_network_override),
    writeScope: profile.write_scope || null,
    allowedReadDirs: policy.defaults.allowed_read_dirs.slice(),
    forbiddenDirs: policy.defaults.forbidden_dirs.slice(),
    allowedReadAbsDirs,
    worktreeAbsDir,
    networkTools: Array.isArray(adapterCfg?.network_tools) ? adapterCfg.network_tools.slice() : [],
    deniedTools: Array.isArray(adapterCfg?.denied_tools) ? adapterCfg.denied_tools.slice() : [],
    externalDirMode: adapterCfg?.external_dir_mode === 'permission_map' ? 'permission_map' : 'none',
    networkExtensionPackage: typeof adapterCfg?.network_extension_package === 'string' ? adapterCfg.network_extension_package : '',
    networkExtensionEntries: Array.isArray(adapterCfg?.network_extension_entries) ? adapterCfg.network_extension_entries.slice() : [],
    networkRetrievalOnly: adapterCfg?.network_retrieval_only !== false,
  };
}

/**
 * codinghub `pi` 只读联网扩展定位（纯函数）：在隔离的 `pi` 代理目录内探查
 * `pi-web-access` 扩展落盘文件；目标机器未安装时返回 null，由调用方优雅降级。
 * 仅使用 statSync 与 path 纯计算，零同步子进程。
 */
export function resolvePiNetworkExtension({
  home = '',
  piAgentDir = '',
  extensionPackage = 'pi-web-access',
  extensionEntries = ['dist/index.js', 'index.ts'],
  overridePath = '',
} = {}) {
  const overrideRaw = String(overridePath || '').trim();
  if (overrideRaw) {
    const absOverride = resolve(overrideRaw);
    try {
      return statSync(absOverride).isFile() ? absOverride : null;
    } catch {
      return null;
    }
  }

  let agentDir = '';
  const piAgentDirRaw = String(piAgentDir || '').trim();
  const homeRaw = String(home || '').trim();
  if (piAgentDirRaw) {
    agentDir = resolve(piAgentDirRaw);
  } else if (homeRaw) {
    agentDir = join(resolve(homeRaw), '.pi', 'agent');
  } else {
    return null;
  }

  const pkg = String(extensionPackage || '').trim();
  if (!isValidSingleSegmentDirName(pkg)) return null;

  const rawEntries = Array.isArray(extensionEntries) ? extensionEntries : [];
  const entries = [];
  for (const item of rawEntries) {
    if (typeof item !== 'string' || item === '') continue;
    if (item.includes('\0')) continue;
    if (isAbsolute(item)) continue;
    const segments = item.split(/[\\/]+/);
    if (segments.some((seg) => seg === '..')) continue;
    entries.push(item);
  }
  if (entries.length === 0) return null;

  const baseRoots = [
    join(agentDir, 'npm', 'node_modules', pkg),
    join(agentDir, 'extensions', pkg),
  ];
  for (const baseRoot of baseRoots) {
    for (const entry of entries) {
      const candidate = join(baseRoot, entry);
      const rel = relative(baseRoot, candidate);
      if (!rel || rel === '..' || rel.startsWith(`..${'/'}`) || rel.startsWith('..\\') || isAbsolute(rel)) continue;
      try {
        if (statSync(candidate).isFile()) return candidate;
      } catch { /* 继续探查下一候选路径 */ }
    }
  }
  return null;
}
