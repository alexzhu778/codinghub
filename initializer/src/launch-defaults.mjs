// 全局启动默认配置（阶段 135 S3a）：launch-defaults.json 读写。
// 路径跟随 CODINGHUB_PROJECTS_FILE（兼容 MULTI_CLI_PROJECTS_FILE）所在目录（G-037 同族规则），
// 回落 ~/.config/codinghub/launch-defaults.json；与 workspaces.mjs 的 getWorkspacesFilePath 同口径。
// 数据结构：{ version: 1, agents: { <name>: { fullAccess: boolean, extraArgs: string } } }
// 读取 fail-safe（缺失/损坏回落默认、绝不自动落盘）；写入严格校验 + 同目录临时文件原子替换（0600）。

import {
  chmodSync,
  existsSync,
  mkdirSync,
  readFileSync,
  renameSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { randomBytes } from 'node:crypto';
import { homedir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';

export const LAUNCH_DEFAULTS_FILENAME = 'launch-defaults.json';
export const DEFAULT_LAUNCH_DEFAULTS = Object.freeze({ version: 1, agents: Object.freeze({}) });

const AGENT_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/;
const BLOCKED_AGENT_NAMES = new Set(['__proto__', 'constructor', 'prototype']);
const CONTROL_CHARS_RE = /[\0-\x08\x0B\x0C\x0E-\x1F\x7F]/;
const ENVELOPE_KEYS = new Set(['ok', 'path', 'config', 'launchDefaults', 'settings', 'launch_defaults']);

function defaultConfig() {
  return { version: 1, agents: {} };
}

function cloneConfig(config) {
  return {
    version: 1,
    agents: Object.fromEntries(
      Object.entries(config?.agents ?? {}).map(([name, entry]) => [
        name,
        { fullAccess: entry.fullAccess, extraArgs: entry.extraArgs },
      ]),
    ),
  };
}

function isPlainObject(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

function pickHome(env) {
  const src = env && typeof env === 'object' ? env : process.env;
  const home = typeof src?.HOME === 'string' && src.HOME.trim() !== '' ? src.HOME.trim() : homedir();
  return home;
}

function expandHome(raw, env) {
  const text = String(raw).trim();
  if (text === '~') return pickHome(env);
  if (text.startsWith('~/')) return join(pickHome(env), text.slice(2));
  return text;
}

/**
 * 解析 launch-defaults.json 绝对路径：
 * - env 为字符串时：launch-defaults.json 直用，否则按 projects 文件路径同目录推导；
 * - env 为对象时：CODINGHUB_PROJECTS_FILE（兼容 MULTI_CLI_PROJECTS_FILE）所在目录，
 *   最后回落 HOME/.config/codinghub/。
 */
export function resolveLaunchDefaultsPath(env = process.env) {
  if (typeof env === 'string' && env.trim() !== '') {
    const raw = env.trim();
    const expanded = raw.startsWith('~') ? expandHome(raw, process.env) : raw;
    if (basename(expanded) === LAUNCH_DEFAULTS_FILENAME) return resolve(expanded);
    // 无 .json 后缀按「目录」处理，其余按 projects 文件路径同目录推导
    if (!basename(expanded).includes('.')) return join(resolve(expanded), LAUNCH_DEFAULTS_FILENAME);
    return join(dirname(resolve(expanded)), LAUNCH_DEFAULTS_FILENAME);
  }

  const src = env && typeof env === 'object' ? env : process.env;

  const projectsFile = [src?.CODINGHUB_PROJECTS_FILE, src?.MULTI_CLI_PROJECTS_FILE]
    .find((v) => typeof v === 'string' && v.trim() !== '');
  if (projectsFile) {
    const expanded = expandHome(projectsFile, src);
    return join(dirname(resolve(expanded)), LAUNCH_DEFAULTS_FILENAME);
  }

  return join(pickHome(src), '.config', 'codinghub', LAUNCH_DEFAULTS_FILENAME);
}

/** 去除多余换行：按换行切段、逐段去首尾空白、空段丢弃后以单个空格连接；制表符保留。 */
export function normalizeLaunchExtraArgs(value) {
  return String(value ?? '')
    .split(/[\r\n]+/)
    .map((part) => part.trim())
    .filter((part) => part !== '')
    .join(' ');
}

function invalidResult(error) {
  return { ok: false, code: 'invalid_launch_defaults', error, errors: [error] };
}

/**
 * 严格校验 payload 并归一为 { version: 1, agents }：
 * - 顶层须为普通对象，仅容忍 version/agents（已知的响应信封键 ok/path/config 等会被剥离，
 *   以便 GET 响应可直接回 PUT；其余未知键拒绝）；
 * - version 缺省为 1，出现时必须严格等于 1；
 * - agents 缺省为空对象，出现时须为普通对象；agent 名仅允许 [A-Za-z0-9._-]（且禁原型污染名）；
 * - 每条目须为普通对象且仅含 fullAccess:boolean 与 extraArgs:string 两键（缺一或多余键拒绝、类型错拒绝）；
 * - extraArgs 去除多余换行并去除首尾空白，含其他控制字符拒绝。
 * 返回 { ok: true, value }（value 即归一后配置）或 { ok: false, code, error, errors }。
 */
export function validateLaunchDefaultsPayload(body) {
  let effective = body;

  // 兼容信封形态：{ config: {...} } / { launchDefaults: {...} } / { settings: {...} }
  if (isPlainObject(effective) && !('agents' in effective) && !('version' in effective)) {
    for (const wrapperKey of ['config', 'launchDefaults', 'settings', 'launch_defaults']) {
      if (isPlainObject(effective[wrapperKey])) {
        effective = effective[wrapperKey];
        break;
      }
    }
  }

  if (!isPlainObject(effective)) {
    return invalidResult('launch-defaults 配置必须是普通对象');
  }

  const unknownTop = Object.keys(effective).filter(
    (key) => key !== 'version' && key !== 'agents' && !ENVELOPE_KEYS.has(key),
  );
  if (unknownTop.length > 0) {
    return invalidResult(`launch-defaults 配置含未知键：${unknownTop.join('、')}`);
  }

  if ('version' in effective && effective.version !== undefined && effective.version !== 1) {
    return invalidResult('launch-defaults 配置 version 必须为 1');
  }

  const rawAgents = effective.agents === undefined ? {} : effective.agents;
  if (!isPlainObject(rawAgents)) {
    return invalidResult('launch-defaults 配置 agents 必须是普通对象');
  }

  const agents = {};
  for (const [name, entry] of Object.entries(rawAgents)) {
    if (!AGENT_NAME_RE.test(name) || BLOCKED_AGENT_NAMES.has(name)) {
      return invalidResult(`agent 名非法：${JSON.stringify(name)}（仅允许字母数字与 ._-，且不得为保留名）`);
    }
    if (!isPlainObject(entry)) {
      return invalidResult(`agents.${name} 必须是普通对象`);
    }
    const unknownEntryKeys = Object.keys(entry).filter((key) => key !== 'fullAccess' && key !== 'extraArgs');
    if (unknownEntryKeys.length > 0) {
      return invalidResult(`agents.${name} 含未知键：${unknownEntryKeys.join('、')}`);
    }
    if (!Object.prototype.hasOwnProperty.call(entry, 'fullAccess') || typeof entry.fullAccess !== 'boolean') {
      return invalidResult(`agents.${name}.fullAccess 必须是布尔值`);
    }
    if (!Object.prototype.hasOwnProperty.call(entry, 'extraArgs') || typeof entry.extraArgs !== 'string') {
      return invalidResult(`agents.${name}.extraArgs 必须是字符串`);
    }
    if (CONTROL_CHARS_RE.test(entry.extraArgs)) {
      return invalidResult(`agents.${name}.extraArgs 含非法控制字符`);
    }
    // name 已过白名单且禁保留名，普通赋值绝不触发原型污染
    agents[name] = {
      fullAccess: entry.fullAccess,
      extraArgs: normalizeLaunchExtraArgs(entry.extraArgs),
    };
  }

  return { ok: true, value: { version: 1, agents } };
}

function sanitizeStoredConfig(parsed) {
  let source = parsed;
  if (isPlainObject(source) && !isPlainObject(source.agents)) {
    for (const wrapperKey of ['config', 'launchDefaults', 'settings', 'launch_defaults']) {
      if (isPlainObject(source[wrapperKey])) {
        source = source[wrapperKey];
        break;
      }
    }
  }
  if (!isPlainObject(source)) return defaultConfig();
  if (source.version !== undefined && source.version !== 1) return defaultConfig();
  if (!isPlainObject(source.agents)) return { version: 1, agents: {} };
  const agents = {};
  for (const [name, entry] of Object.entries(source.agents)) {
    if (!AGENT_NAME_RE.test(name) || BLOCKED_AGENT_NAMES.has(name)) continue;
    if (!isPlainObject(entry)) continue;
    if (typeof entry.fullAccess !== 'boolean' || typeof entry.extraArgs !== 'string') continue;
    if (CONTROL_CHARS_RE.test(entry.extraArgs)) continue;
    agents[name] = {
      fullAccess: entry.fullAccess,
      extraArgs: normalizeLaunchExtraArgs(entry.extraArgs),
    };
  }
  return { version: 1, agents };
}

/**
 * 读取全局启动默认配置：接收 env 对象（或路径字符串）；
 * 文件缺失、空白或损坏时返回 { version: 1, agents: {} }，绝不自动落盘。
 */
export function readLaunchDefaults(env = process.env) {
  const file = resolveLaunchDefaultsPath(env);
  if (!existsSync(file)) return defaultConfig();
  try {
    const text = readFileSync(file, 'utf8');
    if (!String(text).trim()) return defaultConfig();
    return sanitizeStoredConfig(JSON.parse(text));
  } catch {
    return defaultConfig();
  }
}

/**
 * 写入全局启动默认配置：严格校验后原子落盘（同目录临时文件 + rename，0600，自动建父目录）。
 * 校验失败抛带 statusCode=400 / code=invalid_launch_defaults 的错误且绝不动盘。
 * 支持 writeLaunchDefaults(payload, env) 规范签名，亦容忍 (env, payload) 互换以便调用方纠错。
 */
export function writeLaunchDefaults(payload, env = process.env) {
  let effectivePayload = payload;
  let effectiveEnv = env;
  const looksLikeEnv = (v) => isPlainObject(v)
    && !('agents' in v) && !('version' in v) && !('config' in v)
    && ('CODINGHUB_PROJECTS_FILE' in v || 'MULTI_CLI_PROJECTS_FILE' in v || 'HOME' in v);
  if (looksLikeEnv(effectivePayload) && isPlainObject(effectiveEnv)
    && ('agents' in effectiveEnv || 'config' in effectiveEnv || 'version' in effectiveEnv)) {
    const tmp = effectivePayload;
    effectivePayload = effectiveEnv;
    effectiveEnv = tmp;
  }

  const validated = validateLaunchDefaultsPayload(effectivePayload);
  if (!validated.ok) {
    const err = new Error(validated.error);
    err.code = validated.code;
    err.statusCode = 400;
    throw err;
  }

  const normalized = cloneConfig(validated.value);
  const file = resolveLaunchDefaultsPath(effectiveEnv);
  const parent = dirname(file);
  mkdirSync(parent, { recursive: true, mode: 0o700 });

  const tmp = `${file}.tmp-${process.pid}-${Date.now()}-${randomBytes(3).toString('hex')}`;
  try {
    writeFileSync(tmp, `${JSON.stringify(normalized, null, 2)}\n`, { mode: 0o600 });
    try { chmodSync(tmp, 0o600); } catch { /* ignore */ }
    renameSync(tmp, file);
  } catch (err) {
    try { unlinkSync(tmp); } catch { /* ignore */ }
    throw err;
  }
  try { chmodSync(file, 0o600); } catch { /* ignore */ }
  return cloneConfig(normalized);
}
