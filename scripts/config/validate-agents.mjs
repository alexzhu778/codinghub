#!/usr/bin/env node
// agent 定义校验器（阶段 088 · 轨道 2 · S16 / D1.4）
//
// 校验 `config/agents/` 下的 `_sample.toml` 与 9 份 agent 定义文件：
//  1. 文件集合：`_sample.toml` + 恰好 claude / codex / agy / zcode / pi / kimi / opencode / omp / grok；
//  2. 键集合：每份文件只用 `_sample.toml` 出现过的键（`[engine]` 节除外——它 1:1 映射 engines.json，
//     结构随各家而异，由 gen-engines.mjs 的往返等价测试兜底）；
//  3. 枚举取值合法（support / scope / levels_source / value_format / write_format / live_source / 解析器名 / 档位名）；
//  4. D1.2 必填关系（9 个 [runtime.*] 节齐全、各节 evidence、support≠no 的 scope 与 write_*、
//     partial 的 partial_note、思考类的 levels_source 与 fixed 时的 levels、数值类的 value_format 等）；
//  5. `identity.id` 等于文件名，有 `[engine]` 必须有唯一的正整数 `registry_order`；
//  6. `[models.fallback.*]` 的 order 唯一正整数、default_level 必须落在 levels 内、labels 的档位须在 levels 内；
//  7. `_sample.toml` 自身：可解析，且每个 `键 = 值` 行都有行尾 `#` 注释（AT4「每个键都有注释」）。
//
// 额外一致性规则（不属 D1.2 必填表，但写进文件就是自相矛盾）：`support = "no"` 的节不得再写
// scope / levels_source / levels / value_format / min_tokens / write_file / write_key / write_format。
//
// 用法：node scripts/config/validate-agents.mjs [--agents-dir <dir>] [--help]
// 退出码：0 = 全部通过；1 = 存在问题（一次性列出全部问题，格式 `<文件>: <问题>`）。

import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { parseToml } from './toml.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));
// scripts/config/ → scripts/ → 仓库根
const REPO_ROOT = resolve(HERE, '..', '..');
const SAMPLE_NAME = '_sample.toml';
const AGENT_IDS = ['claude', 'codex', 'agy', 'zcode', 'pi', 'kimi', 'opencode', 'omp', 'grok'];
// 通道插件目录（默认仓库内 scripts/mail/channels；单测可经 channelsDir 注入夹具通道）。
const DEFAULT_CHANNELS_DIR = join(REPO_ROOT, 'scripts', 'mail', 'channels');
const CHANNEL_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9_-]*$/;

const RUNTIME_NAMES = [
  'default_model',
  'default_thinking',
  'per_model_thinking',
  'subagent_model',
  'subagent_thinking',
  'compact_toggle',
  'compact_trigger',
  'compact_keep_recent',
  'compact_per_model',
];
const THINKING_SECTIONS = new Set(['default_thinking', 'per_model_thinking', 'subagent_thinking']);
const NUMERIC_SECTIONS = new Set(['compact_trigger', 'compact_keep_recent', 'compact_per_model']);
const AUTH_KINDS = new Set(['official', 'api_key']);

const TOP_KEYS = new Set(['schema_version', 'identity', 'engine', 'runtime', 'models']);
const IDENTITY_KEYS = new Set([
  'id',
  'display_name',
  'panel_kind',
  'herdr_names',
  'registry_order',
  'panel_config',
]);
const RUNTIME_KEYS = new Set([
  'support',
  'partial_note',
  'scope',
  'levels_source',
  'levels',
  'value_format',
  'min_tokens',
  'write_file',
  'write_key',
  'write_format',
  'precedence',
  'evidence',
]);
const MODELS_KEYS = new Set(['live_source', 'live_command', 'live_parser', 'fallback_note']);
const MODELS_AUTH_KEYS = new Set(['live_source', 'live_command', 'live_parser']);
const FALLBACK_KEYS = new Set(['order', 'display', 'levels', 'default_level', 'labels']);

// [engine.mail] 键集合（阶段 092 S2 起）：旧 4 键（adapter / clear / foldChars / foldMarkers）保留兼容，
// 新增通用活参数与每道配置表。
const MAIL_KEYS = new Set([
  'adapter',
  'clear',
  'foldChars',
  'foldMarkers',
  'channels',
  'retryWaitMs',
  'maxFailRounds',
  'unreadAlertMs',
  'slashProbe',
  'channel',
]);
// 通道模块自带的控制键（各通道 validateParams 白名单的并集）：不属于 meta.params，但写在 TOML 里合法。
const MAIL_CHANNEL_CONTROL_KEYS = new Set([
  'support',
  'assetPath',
  'seatKey',
  'projectRoot',
  'endpoint',
  'appServerUrl',
  'threadId',
]);
// 尚未落盘的通道（当前无模块文件）只校验通用结构键。
const MAIL_CHANNEL_GENERIC_KEYS = new Set(['enabled', 'ackTimeoutMs', 'visibleTimeoutMs']);

// [engine.rotate] 键集合（阶段 092 S5）：会话内重生的活参数。
const ROTATE_KEYS = new Set([
  'supportsInPlaceNew',
  'newSessionCommand',
  'postNewCommandTemplate',
  'newIdSource',
  'newIdScreenRegex',
  'allowedEfforts',
  'preserveConfigYml',
  'supportsCliModelFlag',
  'effortObservable',
  'effortDisplayLabels',
  'modelDisplayNames',
  'rawCommandChannels',
]);
// 可承载 raw-command 的键入类步骤名（`meta.needs` 至少含一项；非键入通道如 claude-socket / watch 拒绝）。
const RAW_COMMAND_TYPING_STEPS = new Set(['screen', 'keys', 'paste', 'typing']);
const ROTATE_NEW_ID_SOURCES = new Set([
  'transcript_latest',
  'rollout_or_status',
  'conversations_latest',
  'session_jsonl_latest',
  'screen_regex',
  'relaunch',
]);

const SUPPORT_VALUES = new Set(['full', 'partial', 'no']);
const SCOPE_VALUES = new Set(['global', 'default_model_only', 'per_model', 'subagent_only']);
const LEVELS_SOURCE_VALUES = new Set(['fixed', 'per_model']);
const VALUE_FORMAT_VALUES = new Set(['tokens', 'percent', 'tokens_or_percent', 'tokens_kmp']);
const WRITE_FORMAT_VALUES = new Set(['json', 'toml', 'yaml', 'env', 'argv']);
const LIVE_SOURCE_VALUES = new Set(['command', 'api', 'cli_cache', 'none']);
const LIVE_PARSER_NAMES = new Set([
  'agy-models-text',
  'omp-models-json',
  'openai-models-api',
  'anthropic-models-api',
  'codex-model-catalog',
  'opencode-models',
  'pi-provider-models',
  'claude-catalog-cache',
  'kimi-config-toml',
  'none',
]);
// 档位名全集（模型表与 labels 的键都只许用这些；各家按模型实际能力取子集）。
// 088 S16 补（C173 ③）：R27 §5.1 Codex 官方默认思考档位枚举含 none / persistent（API 上即关闭推理）。
const LEVEL_NAMES = new Set(['off', 'none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra', 'persistent', 'auto']);
const NO_SUPPORT_FORBIDDEN_KEYS = [
  'scope',
  'levels_source',
  'levels',
  'value_format',
  'min_tokens',
  'write_file',
  'write_key',
  'write_format',
];

function usage() {
  return [
    '用法：node scripts/config/validate-agents.mjs [--agents-dir <dir>] [--channels-dir <dir>]',
    '',
    '  --agents-dir <dir>     agent 定义目录（默认 <repo>/config/agents）',
    '  --channels-dir <dir>   通道插件目录（默认 <repo>/scripts/mail/channels；单测夹具用）',
    '  --help                 打印本帮助',
    '',
    '退出码：0 = 全部通过（`agents 定义校验通过（9 份 + 样板）`）；1 = 有问题（逐行列出）。',
  ].join('\n');
}

function parseArgs(argv) {
  const opts = { agentsDir: null, channelsDir: null, help: false };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--agents-dir') {
      opts.agentsDir = argv[i + 1];
      i += 1;
      if (!opts.agentsDir) throw new Error('--agents-dir 缺少目录');
    } else if (a === '--channels-dir') {
      opts.channelsDir = argv[i + 1];
      i += 1;
      if (!opts.channelsDir) throw new Error('--channels-dir 缺少目录');
    } else if (a === '--help' || a === '-h') {
      opts.help = true;
    } else {
      throw new Error(`未知选项 ${a}`);
    }
  }
  return opts;
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function isNonEmptyString(value) {
  return typeof value === 'string' && value.trim() !== '';
}

function isPositiveInteger(value) {
  return Number.isInteger(value) && value > 0;
}

function isPositiveNumber(value) {
  return typeof value === 'number' && Number.isFinite(value) && value > 0;
}

function hasOwn(obj, key) {
  return Object.prototype.hasOwnProperty.call(obj, key);
}

function describe(value) {
  return JSON.stringify(value);
}

/** 校验 levels 数组：非空、元素为已知档位名、无重复。返回错误文本或 null。 */
function checkLevels(raw, label) {
  if (!Array.isArray(raw)) return `${label} 必须是数组（收到 ${describe(raw)}）`;
  if (raw.length === 0) return `${label} 不得为空数组`;
  const seen = new Set();
  for (const item of raw) {
    if (typeof item !== 'string' || !LEVEL_NAMES.has(item)) {
      return `${label} 含非法档位名 ${describe(item)}（合法：${[...LEVEL_NAMES].join(' / ')}）`;
    }
    if (seen.has(item)) return `${label} 含重复档位 ${describe(item)}`;
    seen.add(item);
  }
  return null;
}

function checkWriteFormat(value, label, problems) {
  if (!WRITE_FORMAT_VALUES.has(value)) {
    problems.push(`${label}.write_format 非法 ${describe(value)}（合法：${[...WRITE_FORMAT_VALUES].join(' / ')}）`);
  }
}

function checkRuntimeSection(sectionName, section, problems) {
  const label = `[runtime.${sectionName}]`;
  if (!isPlainObject(section)) {
    problems.push(`${label} 必须是表`);
    return;
  }
  for (const key of Object.keys(section)) {
    if (key !== 'auth' && !RUNTIME_KEYS.has(key)) {
      problems.push(`${label}.${key} 不在样板键集合内（_sample.toml 无此键）`);
    }
  }

  const support = section.support;
  if (!SUPPORT_VALUES.has(support)) {
    problems.push(`${label}.support 缺失或非法 ${describe(support)}（合法：full / partial / no）`);
  }
  if (!isNonEmptyString(section.evidence)) {
    problems.push(`${label}.evidence 必填（证据出处）`);
  }
  if (support === 'partial' && !isNonEmptyString(section.partial_note)) {
    problems.push(`${label}.partial_note 在 support="partial" 时必填`);
  }

  if (support === 'no') {
    for (const key of NO_SUPPORT_FORBIDDEN_KEYS) {
      if (Object.prototype.hasOwnProperty.call(section, key)) {
        problems.push(`${label}.${key} 在 support="no" 时不得出现（灰锁项只写 support 与 evidence）`);
      }
    }
  } else if (support === 'full' || support === 'partial') {
    if (!SCOPE_VALUES.has(section.scope)) {
      problems.push(`${label}.scope 缺失或非法 ${describe(section.scope)}（合法：${[...SCOPE_VALUES].join(' / ')}）`);
    }
    for (const key of ['write_file', 'write_key']) {
      if (!isNonEmptyString(section[key])) problems.push(`${label}.${key} 在 support≠no 时必填`);
    }
    checkWriteFormat(section.write_format, label, problems);

    if (THINKING_SECTIONS.has(sectionName)) {
      if (!LEVELS_SOURCE_VALUES.has(section.levels_source)) {
        problems.push(
          `${label}.levels_source 缺失或非法 ${describe(section.levels_source)}（合法：fixed / per_model）`,
        );
      } else if (section.levels_source === 'fixed') {
        const err = checkLevels(section.levels, `${label}.levels`);
        if (err) problems.push(err);
      }
    }
    if (NUMERIC_SECTIONS.has(sectionName) && !VALUE_FORMAT_VALUES.has(section.value_format)) {
      problems.push(
        `${label}.value_format 缺失或非法 ${describe(section.value_format)}（合法：${[...VALUE_FORMAT_VALUES].join(' / ')}）`,
      );
    }
  }

  if (Object.prototype.hasOwnProperty.call(section, 'min_tokens') && !isPositiveInteger(section.min_tokens)) {
    problems.push(`${label}.min_tokens 必须是正整数（收到 ${describe(section.min_tokens)}）`);
  }

  if (section.auth !== undefined) {
    if (!isPlainObject(section.auth)) {
      problems.push(`${label}.auth 必须是表`);
      return;
    }
    for (const [kind, override] of Object.entries(section.auth)) {
      const authLabel = `${label}.auth.${kind}`;
      if (!AUTH_KINDS.has(kind)) {
        problems.push(`${authLabel} 子表名只许 official / api_key`);
        continue;
      }
      if (!isPlainObject(override)) {
        problems.push(`${authLabel} 必须是表`);
        continue;
      }
      for (const key of Object.keys(override)) {
        if (!RUNTIME_KEYS.has(key)) {
          problems.push(`${authLabel}.${key} 不是该节可覆盖的字段`);
        }
      }
      if (override.support !== undefined && !SUPPORT_VALUES.has(override.support)) {
        problems.push(`${authLabel}.support 非法 ${describe(override.support)}（合法：full / partial / no）`);
      }
      if (override.support === 'partial' && override.partial_note === undefined && !section.partial_note) {
        problems.push(`${authLabel}: support="partial" 时必须有 partial_note（本节或本覆盖）`);
      }
    }
  }
}

/** 通道参数的单字段校验：类型 / 上下限 / 枚举 / 数组元素，全部 fail-closed（绝不静默用默认值）。 */
function checkChannelParamValue(spec, value, label, problems) {
  const type = spec?.type;
  if (type === 'boolean') {
    if (typeof value !== 'boolean') problems.push(`${label} 类型不符：期望 boolean（收到 ${describe(value)}）`);
    return;
  }
  if (type === 'number') {
    if (typeof value !== 'number' || !Number.isFinite(value)) {
      problems.push(`${label} 类型不符：期望 number（收到 ${describe(value)}）`);
      return;
    }
    if (spec.min !== undefined && value < spec.min) {
      problems.push(`${label} 低于下限 ${spec.min}（收到 ${describe(value)}）`);
      return;
    }
    if (spec.max !== undefined && value > spec.max) {
      problems.push(`${label} 高于上限 ${spec.max}（收到 ${describe(value)}）`);
      return;
    }
    return;
  }
  if (type === 'string') {
    if (typeof value !== 'string') {
      problems.push(`${label} 类型不符：期望 string（收到 ${describe(value)}）`);
      return;
    }
    if (Array.isArray(spec.enum) && !spec.enum.includes(value)) {
      problems.push(`${label} 枚举不合法（收到 ${describe(value)}；合法：${spec.enum.map((item) => describe(item)).join(' / ')}）`);
    }
    return;
  }
  if (type === 'array') {
    if (!Array.isArray(value)) {
      problems.push(`${label} 类型不符：期望 array（收到 ${describe(value)}）`);
      return;
    }
    if (spec.items === 'string' && value.some((item) => typeof item !== 'string')) {
      problems.push(`${label} 元素类型不符：期望 string[]（收到 ${describe(value)}）`);
    }
    return;
  }
  problems.push(`${label} 的 meta.params.type 不受支持：${describe(type)}`);
}

/**
 * 加载通道模块的 meta.params（异步）。
 * 返回值 Map<通道名, { exists, params, needs, error, path }>：
 *  - exists=false ⇒ 通道尚未落盘，只校验通用结构键；
 *  - exists=true 且 params 为空 ⇒ 模块不合约 / 加载失败，直接报错；
 *  - needs 为通道 meta.needs 副本（供 [engine.rotate].rawCommandChannels 校验键入能力）。
 */
export async function loadChannelParamSchemas(channelNames, { channelsDir = null } = {}) {
  const dir = channelsDir ? resolve(channelsDir) : DEFAULT_CHANNELS_DIR;
  const schemas = new Map();
  for (const rawName of channelNames ?? []) {
    const name = String(rawName ?? '').trim();
    if (!name || schemas.has(name)) continue;
    if (!CHANNEL_NAME_RE.test(name)) {
      schemas.set(name, { exists: false, params: null, needs: null, error: null, path: null });
      continue;
    }
    const modulePath = join(dir, `${name}.mjs`);
    if (!existsSync(modulePath)) {
      schemas.set(name, { exists: false, params: null, needs: null, error: null, path: modulePath });
      continue;
    }
    try {
      const mod = await import(pathToFileURL(modulePath).href);
      const params = mod?.meta?.params;
      const needs = Array.isArray(mod?.meta?.needs) ? mod.meta.needs.slice() : null;
      if (!isPlainObject(params)) {
        schemas.set(name, { exists: true, params: null, needs, error: 'meta.params 缺失或不是对象', path: modulePath });
        continue;
      }
      schemas.set(name, { exists: true, params, needs, error: null, path: modulePath });
    } catch (err) {
      schemas.set(name, { exists: true, params: null, needs: null, error: String(err?.message ?? err), path: modulePath });
    }
  }
  return schemas;
}

/** 单道通道配置校验：support="no" 只允许与 enabled 共存；否则按 meta.params 逐字段校验。 */
function checkMailChannel(file, channelName, raw, schema, problems) {
  const label = `[engine.mail.channel.${channelName}]`;
  if (!CHANNEL_NAME_RE.test(channelName)) {
    problems.push(`${file}: ${label} 通道名非法（只许 [A-Za-z0-9_-]，且不得以符号开头）`);
    return;
  }
  if (!isPlainObject(raw)) {
    problems.push(`${file}: ${label} 必须是表`);
    return;
  }
  if (hasOwn(raw, 'support') && raw.support !== 'no') {
    problems.push(`${file}: ${label}.support 只允许 "no"（收到 ${describe(raw.support)}）`);
    return;
  }
  if (raw.support === 'no') {
    if (raw.enabled === true) problems.push(`${file}: ${label} 标了 support = "no" 就不得再写 enabled = true`);
    return;
  }
  if (schema && schema.exists === true && schema.error) {
    problems.push(`${file}: ${label} 通道模块加载失败：${schema.error}`);
    return;
  }
  const params = schema && schema.exists === true ? schema.params : null;
  if (params) {
    for (const [key, value] of Object.entries(raw)) {
      if (key === 'support') continue;
      const spec = params[key];
      if (!spec) {
        if (MAIL_CHANNEL_CONTROL_KEYS.has(key)) {
          if (typeof value !== 'string') {
            problems.push(`${file}: ${label}.${key} 类型不符：期望 string（收到 ${describe(value)}）`);
          }
          continue;
        }
        problems.push(`${file}: ${label}.${key} 未知参数（通道 ${describe(channelName)} 的 meta.params 无此键）`);
        continue;
      }
      checkChannelParamValue(spec, value, `${file}: ${label}.${key}`, problems);
    }
    return;
  }
  // 通道尚未落盘：只校验通用结构键（enabled / ackTimeoutMs / visibleTimeoutMs / support），其余一律报错。
  for (const [key, value] of Object.entries(raw)) {
    if (key === 'support') continue;
    if (!MAIL_CHANNEL_GENERIC_KEYS.has(key)) {
      problems.push(
        `${file}: ${label}.${key} 未知参数（通道 ${describe(channelName)} 尚未落盘，只认 enabled / ackTimeoutMs / visibleTimeoutMs / support）`,
      );
      continue;
    }
    if (key === 'enabled') {
      if (typeof value !== 'boolean') problems.push(`${file}: ${label}.${key} 类型不符：期望 boolean（收到 ${describe(value)}）`);
    } else if (!isPositiveNumber(value)) {
      problems.push(`${file}: ${label}.${key} 必须是正数（毫秒，收到 ${describe(value)}）`);
    }
  }
}

/** [engine.mail] 段校验：旧字段保留兼容，新通用活参数 + channels 引用 + 每道参数表。 */
function checkEngineMail(engine, file, ctx, problems) {
  if (!hasOwn(engine, 'mail')) return;
  const mail = engine.mail;
  if (!isPlainObject(mail)) {
    problems.push(`${file}: [engine.mail] 必须是表`);
    return;
  }
  for (const key of Object.keys(mail)) {
    if (!MAIL_KEYS.has(key)) {
      problems.push(`${file}: [engine.mail].${key} 不在 [engine.mail] 键集合内（允许：${[...MAIL_KEYS].join(' / ')}）`);
    }
  }
  if (mail.adapter !== undefined && !isNonEmptyString(mail.adapter)) {
    problems.push(`${file}: [engine.mail].adapter 必须是非空字符串`);
  }
  if (mail.clear !== undefined) {
    if (!Array.isArray(mail.clear) || mail.clear.length === 0 || mail.clear.some((key) => !isNonEmptyString(key))) {
      problems.push(`${file}: [engine.mail].clear 必须是非空字符串数组`);
    }
  }
  if (mail.foldChars !== undefined && !isPositiveInteger(mail.foldChars)) {
    problems.push(`${file}: [engine.mail].foldChars 必须是正整数（收到 ${describe(mail.foldChars)}）`);
  }
  if (mail.foldMarkers !== undefined) {
    if (!Array.isArray(mail.foldMarkers) || mail.foldMarkers.some((marker) => typeof marker !== 'string' || marker === '')) {
      problems.push(`${file}: [engine.mail].foldMarkers 必须是非空字符串数组`);
    }
  }
  for (const key of ['retryWaitMs', 'maxFailRounds', 'unreadAlertMs']) {
    if (mail[key] !== undefined && !isPositiveInteger(mail[key])) {
      problems.push(`${file}: [engine.mail].${key} 必须是正整数（收到 ${describe(mail[key])}）`);
    }
  }
  if (mail.slashProbe !== undefined && typeof mail.slashProbe !== 'boolean') {
    problems.push(`${file}: [engine.mail].slashProbe 必须是布尔值（收到 ${describe(mail.slashProbe)}）`);
  }

  const channelConfigs = mail.channel;
  if (channelConfigs !== undefined && !isPlainObject(channelConfigs)) {
    problems.push(`${file}: [engine.mail].channel 必须是表`);
  }
  if (mail.channels !== undefined) {
    if (!Array.isArray(mail.channels)) {
      problems.push(`${file}: [engine.mail].channels 必须是字符串数组（收到 ${describe(mail.channels)}）`);
    } else {
      const seen = new Set();
      for (const item of mail.channels) {
        if (!isNonEmptyString(item)) {
          problems.push(`${file}: [engine.mail].channels 元素必须是非空字符串（收到 ${describe(item)}）`);
          continue;
        }
        if (seen.has(item)) {
          problems.push(`${file}: [engine.mail].channels 含重复通道 ${describe(item)}`);
          continue;
        }
        seen.add(item);
        const cfg = isPlainObject(channelConfigs) ? channelConfigs[item] : undefined;
        if (isPlainObject(cfg) && cfg.support === 'no') {
          problems.push(`${file}: [engine.mail].channels 不得引用 support = "no" 的通道 ${describe(item)}`);
        }
      }
    }
  }
  if (isPlainObject(channelConfigs)) {
    const schemas = ctx?.channelSchemas instanceof Map ? ctx.channelSchemas : new Map();
    for (const [channelName, raw] of Object.entries(channelConfigs)) {
      checkMailChannel(file, channelName, raw, schemas.get(channelName), problems);
    }
  }
}

/** [engine.rotate] 段校验（阶段 092 S5）：类型 / 枚举 / 允许档位集合 / 屏显正则全部 fail-closed。 */
function checkEngineRotate(engine, file, problems, ctx) {
  if (!hasOwn(engine, 'rotate')) return;
  const rotate = engine.rotate;
  if (!isPlainObject(rotate)) {
    problems.push(`${file}: [engine.rotate] 必须是表`);
    return;
  }
  for (const key of Object.keys(rotate)) {
    if (!ROTATE_KEYS.has(key)) {
      problems.push(`${file}: [engine.rotate].${key} 不在 [engine.rotate] 键集合内（允许：${[...ROTATE_KEYS].join(' / ')}）`);
    }
  }
  if (typeof rotate.supportsInPlaceNew !== 'boolean') {
    problems.push(`${file}: [engine.rotate].supportsInPlaceNew 必须是布尔值（收到 ${describe(rotate.supportsInPlaceNew)}）`);
  }
  if (typeof rotate.newSessionCommand !== 'string') {
    problems.push(`${file}: [engine.rotate].newSessionCommand 必须是字符串（收到 ${describe(rotate.newSessionCommand)}）`);
  } else if (rotate.supportsInPlaceNew === true && rotate.newSessionCommand.trim() === '') {
    problems.push(`${file}: [engine.rotate].supportsInPlaceNew=true 时 newSessionCommand 不得为空`);
  } else if (rotate.supportsInPlaceNew === false && rotate.newSessionCommand.trim() !== '') {
    problems.push(`${file}: [engine.rotate].supportsInPlaceNew=false 时 newSessionCommand 必须为空字符串`);
  }
  if (typeof rotate.postNewCommandTemplate !== 'string') {
    problems.push(`${file}: [engine.rotate].postNewCommandTemplate 必须是字符串（收到 ${describe(rotate.postNewCommandTemplate)}）`);
  }
  if (!ROTATE_NEW_ID_SOURCES.has(rotate.newIdSource)) {
    problems.push(
      `${file}: [engine.rotate].newIdSource 缺失或非法 ${describe(rotate.newIdSource)}（合法：${[...ROTATE_NEW_ID_SOURCES].join(' / ')}）`,
    );
  }
  if (rotate.newIdScreenRegex !== undefined) {
    if (typeof rotate.newIdScreenRegex !== 'string') {
      problems.push(`${file}: [engine.rotate].newIdScreenRegex 必须是字符串（收到 ${describe(rotate.newIdScreenRegex)}）`);
    } else if (rotate.newIdScreenRegex.trim() !== '') {
      try {
        new RegExp(rotate.newIdScreenRegex);
      } catch (err) {
        problems.push(`${file}: [engine.rotate].newIdScreenRegex 不是合法正则（${err.message}）`);
      }
    }
  }
  if (!Array.isArray(rotate.allowedEfforts) || rotate.allowedEfforts.length === 0) {
    problems.push(`${file}: [engine.rotate].allowedEfforts 必须是非空字符串数组（收到 ${describe(rotate.allowedEfforts)}）`);
  } else {
    const seen = new Set();
    for (const item of rotate.allowedEfforts) {
      if (typeof item !== 'string' || !LEVEL_NAMES.has(item)) {
        problems.push(`${file}: [engine.rotate].allowedEfforts 含非法档位名 ${describe(item)}（合法：${[...LEVEL_NAMES].join(' / ')}）`);
        continue;
      }
      if (seen.has(item)) problems.push(`${file}: [engine.rotate].allowedEfforts 含重复档位 ${describe(item)}`);
      seen.add(item);
    }
  }
  if (rotate.rawCommandChannels !== undefined) {
    if (!Array.isArray(rotate.rawCommandChannels) || rotate.rawCommandChannels.length === 0) {
      problems.push(`${file}: [engine.rotate].rawCommandChannels 必须是非空字符串数组（收到 ${describe(rotate.rawCommandChannels)}）`);
    } else {
      const schemas = ctx?.channelSchemas instanceof Map ? ctx.channelSchemas : new Map();
      const seenRaw = new Set();
      for (const item of rotate.rawCommandChannels) {
        if (!isNonEmptyString(item)) {
          problems.push(`${file}: [engine.rotate].rawCommandChannels 元素必须是非空字符串（收到 ${describe(item)}）`);
          continue;
        }
        const name = item.trim();
        if (seenRaw.has(name)) {
          problems.push(`${file}: [engine.rotate].rawCommandChannels 含重复通道 ${describe(name)}`);
          continue;
        }
        seenRaw.add(name);
        const schema = schemas.get(name);
        if (!schema || schema.exists !== true) {
          problems.push(
            `${file}: [engine.rotate].rawCommandChannels 引用了未知通道 ${describe(name)}（scripts/mail/channels/${name}.mjs 不存在）`,
          );
          continue;
        }
        const needs = Array.isArray(schema.needs) ? schema.needs : [];
        if (!needs.some((step) => RAW_COMMAND_TYPING_STEPS.has(step))) {
          // 显式允许该通道在 [engine.mail.channel.<名>] 标 support = "no"（只供 raw-command 兜底）。
          problems.push(
            `${file}: [engine.rotate].rawCommandChannels 通道 ${describe(name)} 不是键入类（meta.needs 须含 screen / keys / paste / typing，实际 ${describe(needs)}）`,
          );
        }
      }
    }
  }
  for (const key of ['preserveConfigYml', 'supportsCliModelFlag', 'effortObservable']) {
    if (rotate[key] !== undefined && typeof rotate[key] !== 'boolean') {
      problems.push(`${file}: [engine.rotate].${key} 必须是布尔值（收到 ${describe(rotate[key])}）`);
    }
  }
  for (const key of ['effortDisplayLabels', 'modelDisplayNames']) {
    if (rotate[key] === undefined) continue;
    if (!isPlainObject(rotate[key])) {
      problems.push(`${file}: [engine.rotate].${key} 必须是表`);
      continue;
    }
    for (const [entryKey, entryValue] of Object.entries(rotate[key])) {
      if (key === 'effortDisplayLabels' && !LEVEL_NAMES.has(entryKey)) {
        problems.push(`${file}: [engine.rotate].${key}.${entryKey} 不是合法档位名`);
      }
      if (!isNonEmptyString(entryValue)) {
        problems.push(`${file}: [engine.rotate].${key}.${entryKey} 必须是非空字符串（收到 ${describe(entryValue)}）`);
      }
    }
  }
}

function checkModels(models, problems) {
  if (!isPlainObject(models)) {
    problems.push('[models] 节缺失或不是表');
    return;
  }
  for (const key of Object.keys(models)) {
    if (key !== 'auth' && key !== 'fallback' && !MODELS_KEYS.has(key)) {
      problems.push(`[models].${key} 不在样板键集合内（_sample.toml 无此键）`);
    }
  }
  if (!LIVE_SOURCE_VALUES.has(models.live_source)) {
    problems.push(`[models].live_source 缺失或非法 ${describe(models.live_source)}（合法：${[...LIVE_SOURCE_VALUES].join(' / ')}）`);
  } else {
    if (models.live_source === 'command' && !isNonEmptyString(models.live_command)) {
      problems.push('[models].live_command 在 live_source="command" 时必填');
    }
    if (models.live_source !== 'none' && !LIVE_PARSER_NAMES.has(models.live_parser)) {
      problems.push(
        `[models].live_parser 缺失或非法 ${describe(models.live_parser)}（live_source≠none 时必填；合法：${[...LIVE_PARSER_NAMES].join(' / ')}）`,
      );
    }
  }

  if (models.auth !== undefined) {
    if (!isPlainObject(models.auth)) {
      problems.push('[models].auth 必须是表');
    } else {
      for (const [kind, override] of Object.entries(models.auth)) {
        const label = `[models.auth.${kind}]`;
        if (!AUTH_KINDS.has(kind)) {
          problems.push(`${label} 子表名只许 official / api_key`);
          continue;
        }
        if (!isPlainObject(override)) {
          problems.push(`${label} 必须是表`);
          continue;
        }
        for (const key of Object.keys(override)) {
          if (!MODELS_AUTH_KEYS.has(key)) {
            problems.push(`${label}.${key} 只许覆盖 live_source / live_command / live_parser`);
          }
        }
        if (!LIVE_SOURCE_VALUES.has(override.live_source)) {
          problems.push(`${label}.live_source 必填且须合法（收到 ${describe(override.live_source)}）`);
        } else {
          if (override.live_source === 'command' && !isNonEmptyString(override.live_command)) {
            problems.push(`${label}.live_command 在 live_source="command" 时必填`);
          }
          if (override.live_source !== 'none' && !LIVE_PARSER_NAMES.has(override.live_parser)) {
            problems.push(`${label}.live_parser 缺失或非法 ${describe(override.live_parser)}`);
          }
        }
      }
    }
  }

  if (models.fallback !== undefined) {
    if (!isPlainObject(models.fallback)) {
      problems.push('[models].fallback 必须是表');
      return;
    }
    const seenOrders = new Map();
    for (const [modelId, entry] of Object.entries(models.fallback)) {
      const label = `[models.fallback.${JSON.stringify(modelId)}]`;
      if (!modelId.trim()) {
        problems.push('[models].fallback 含空模型 id');
        continue;
      }
      if (!isPlainObject(entry)) {
        problems.push(`${label} 必须是表`);
        continue;
      }
      for (const key of Object.keys(entry)) {
        if (!FALLBACK_KEYS.has(key)) {
          problems.push(`${label}.${key} 不在样板键集合内（_sample.toml 无此键）`);
        }
      }
      if (!isPositiveInteger(entry.order)) {
        problems.push(`${label}.order 必填且为正整数（收到 ${describe(entry.order)}）`);
      } else if (seenOrders.has(entry.order)) {
        problems.push(`${label}.order ${entry.order} 与 ${seenOrders.get(entry.order)} 重复`);
      } else {
        seenOrders.set(entry.order, modelId);
      }
      if (!isNonEmptyString(entry.display)) {
        problems.push(`${label}.display 必填`);
      }
      let levels = null;
      if (entry.levels !== undefined) {
        const err = checkLevels(entry.levels, `${label}.levels`);
        if (err) problems.push(err);
        else levels = entry.levels;
      }
      if (entry.default_level !== undefined) {
        if (typeof entry.default_level !== 'string' || !LEVEL_NAMES.has(entry.default_level)) {
          problems.push(`${label}.default_level 非法 ${describe(entry.default_level)}`);
        } else if (!levels) {
          problems.push(`${label}.default_level 需要同表 levels 才能判断范围`);
        } else if (!levels.includes(entry.default_level)) {
          problems.push(`${label}.default_level ${describe(entry.default_level)} 不在 levels 内`);
        }
      }
      if (entry.labels !== undefined) {
        if (!isPlainObject(entry.labels)) {
          problems.push(`${label}.labels 必须是表`);
        } else {
          for (const [level, shown] of Object.entries(entry.labels)) {
            if (!LEVEL_NAMES.has(level)) {
              problems.push(`${label}.labels.${level} 不是合法档位名`);
            } else if (levels && !levels.includes(level)) {
              problems.push(`${label}.labels.${level} 不在该模型 levels 内`);
            }
            if (!isNonEmptyString(shown)) {
              problems.push(`${label}.labels.${level} 必须是非空字符串（官方展示名）`);
            }
          }
          if (!levels) {
            problems.push(`${label}.labels 需要同表 levels（按档位给展示名）`);
          }
        }
      }
    }
  }
}

export function validateAgent(doc, id, problems, ctx = {}) {
  const file = `${id}.toml`;
  for (const key of Object.keys(doc)) {
    if (!TOP_KEYS.has(key)) problems.push(`${file}: 顶层键 ${key} 不在样板键集合内`);
  }
  if (doc.schema_version !== 1) {
    problems.push(`${file}: schema_version 必须为 1（收到 ${describe(doc.schema_version)}）`);
  }

  const identity = doc.identity;
  if (!isPlainObject(identity)) {
    problems.push(`${file}: [identity] 节缺失或不是表`);
  } else {
    for (const key of Object.keys(identity)) {
      if (!IDENTITY_KEYS.has(key)) problems.push(`${file}: [identity].${key} 不在样板键集合内`);
    }
    if (identity.id !== id) {
      problems.push(`${file}: [identity].id 必须等于文件名（收到 ${describe(identity.id)}）`);
    }
    if (!isNonEmptyString(identity.display_name)) problems.push(`${file}: [identity].display_name 必填`);
    if (typeof identity.panel_config !== 'boolean') problems.push(`${file}: [identity].panel_config 必填且为布尔`);
    if (identity.herdr_names !== undefined) {
      if (!Array.isArray(identity.herdr_names) || identity.herdr_names.some((n) => !isNonEmptyString(n))) {
        problems.push(`${file}: [identity].herdr_names 必须是非空字符串数组`);
      }
    }
    if (identity.panel_kind !== undefined && !isNonEmptyString(identity.panel_kind)) {
      problems.push(`${file}: [identity].panel_kind 必须是非空字符串`);
    }
    const hasEngine = Object.prototype.hasOwnProperty.call(doc, 'engine');
    if (hasEngine) {
      if (!isPositiveInteger(identity.registry_order)) {
        problems.push(`${file}: 有 [engine] 就必须写正整数 [identity].registry_order（收到 ${describe(identity.registry_order)}）`);
      }
    } else if (identity.registry_order !== undefined) {
      problems.push(`${file}: 没有 [engine] 却写了 registry_order`);
    }
  }

  if (doc.engine !== undefined && !isPlainObject(doc.engine)) {
    problems.push(`${file}: [engine] 必须是表`);
  } else if (doc.engine !== undefined) {
    checkEngineMail(doc.engine, file, ctx, problems);
    checkEngineRotate(doc.engine, file, problems, ctx);
  }

  const runtime = doc.runtime;
  if (!isPlainObject(runtime)) {
    problems.push(`${file}: [runtime.*] 节缺失或不是表`);
  } else {
    for (const name of Object.keys(runtime)) {
      if (!RUNTIME_NAMES.includes(name)) {
        problems.push(`${file}: [runtime.${name}] 不是 9 个固定设置名之一`);
      }
    }
    for (const name of RUNTIME_NAMES) {
      if (!Object.prototype.hasOwnProperty.call(runtime, name)) {
        problems.push(`${file}: 缺少 [runtime.${name}] 节`);
        continue;
      }
      const before = problems.length;
      checkRuntimeSection(name, runtime[name], problems);
      for (let i = before; i < problems.length; i += 1) problems[i] = `${file}: ${problems[i]}`;
    }
  }

  const before = problems.length;
  checkModels(doc.models, problems);
  for (let i = before; i < problems.length; i += 1) problems[i] = `${file}: ${problems[i]}`;
}

/** 展平对象为叶子路径（数组算叶子；空对象也记一条）。 */
function flattenPaths(value, prefix, out) {
  for (const [key, child] of Object.entries(value)) {
    const path = prefix ? `${prefix}.${key}` : key;
    if (isPlainObject(child) && Object.keys(child).length > 0) flattenPaths(child, path, out);
    else out.push(path);
  }
  return out;
}

/** 把动态段归一化：runtime.<设置名> / runtime.<设置名>.auth.<鉴权> / models.auth.<鉴权> / models.fallback.<模型>[.labels.<档位>]。 */
function normalizePath(path) {
  const segs = path.split('.');
  if (segs[0] === 'engine') return null;
  if (segs[0] === 'runtime' && segs.length >= 2) {
    segs[1] = '<设置名>';
    if (segs[2] === 'auth' && segs[3]) segs[3] = '<鉴权>';
  }
  if (segs[0] === 'models' && segs[1] === 'auth' && segs[2]) segs[2] = '<鉴权>';
  if (segs[0] === 'models' && segs[1] === 'fallback' && segs[2]) {
    segs[2] = '<模型>';
    if (segs[3] === 'labels' && segs[4]) segs[4] = '<档位>';
  }
  return segs.join('.');
}

/**
 * `_sample.toml` 必须覆盖校验器认识的每个键（AT4「覆盖全部键」），且不得出现校验器不认识的键。
 * 这样「样板 = 变量字典」与校验器的键集合不会漂移。
 */
function checkSampleCoverage(sample, problems) {
  if (!isPlainObject(sample)) {
    problems.push(`${SAMPLE_NAME}: 顶层不是表`);
    return;
  }
  const present = new Set(
    flattenPaths(sample, '', [])
      .map(normalizePath)
      .filter((p) => p !== null),
  );
  const expected = new Set();
  for (const key of IDENTITY_KEYS) expected.add(`identity.${key}`);
  for (const key of RUNTIME_KEYS) expected.add(`runtime.<设置名>.${key}`);
  for (const key of MODELS_KEYS) expected.add(`models.${key}`);
  for (const kind of AUTH_KINDS) {
    for (const key of MODELS_AUTH_KEYS) expected.add(`models.auth.<鉴权>.${key}`);
    void kind;
  }
  for (const key of FALLBACK_KEYS) {
    if (key !== 'labels') expected.add(`models.fallback.<模型>.${key}`);
  }
  // labels 是中间节点，叶子是「档位 → 官方展示名」。
  expected.add('models.fallback.<模型>.labels.<档位>');
  expected.add('schema_version');

  // 样板必须示范 runtime 的 auth 覆盖两种典型写法（support 分流与 write_key 改写）；其余 auth 键按需，不强制齐备。
  expected.add('runtime.<设置名>.auth.<鉴权>.write_key');
  expected.add('runtime.<设置名>.auth.<鉴权>.support');

  for (const path of [...expected].sort()) {
    if (!present.has(path)) problems.push(`${SAMPLE_NAME}: 样板缺少键 ${path}（变量字典须覆盖全部键）`);
  }
  for (const path of [...present].sort()) {
    if (!expected.has(path)) problems.push(`${SAMPLE_NAME}: 样板含校验器不认识的键 ${path}`);
  }
}

/**
 * `_sample.toml` 的「每个键都有注释」检查：找 `键 = 值` 行，并判断值部分（字符串外）是否有 `#`。
 * 表头、空行、整行注释不算。
 */
function checkSampleComments(text, problems) {
  const lines = text.split('\n');
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith('#') || trimmed.startsWith('[')) continue;
    const eq = findTopLevelEquals(line);
    if (eq < 0) continue;
    if (!hasCommentOutsideStrings(line, eq + 1)) {
      problems.push(`${SAMPLE_NAME}:${i + 1}: 键值行缺少行尾 # 注释`);
    }
  }
}

function findTopLevelEquals(line) {
  let quote = null;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (quote) {
      if (ch === '\\' && quote === '"') {
        i += 1;
      } else if (ch === quote) {
        quote = null;
      }
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      continue;
    }
    if (ch === '=') return i;
  }
  return -1;
}

function hasCommentOutsideStrings(line, from) {
  let quote = null;
  for (let i = from; i < line.length; i += 1) {
    const ch = line[i];
    if (quote) {
      if (ch === '\\' && quote === '"') i += 1;
      else if (ch === quote) quote = null;
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      continue;
    }
    if (ch === '#') return true;
  }
  return false;
}

/**
 * 校验整份 agents 目录（导出给单测 / 面板复用）。返回 { ok, problems }。
 * channelsDir：通道插件目录覆盖（夹具通道用）。
 */
export async function validateAgents({ agentsDir, channelsDir = null } = {}) {
  const dir = agentsDir ? resolve(agentsDir) : join(REPO_ROOT, 'config', 'agents');
  const problems = [];
  if (!existsSync(dir)) {
    return { ok: false, problems: [`agents 目录不存在：${dir}`], agentsDir: dir };
  }

  const samplePath = join(dir, SAMPLE_NAME);
  if (!existsSync(samplePath)) {
    problems.push(`${SAMPLE_NAME}: 缺少样板文件（键字典的基准）`);
  } else {
    const sampleText = readFileSync(samplePath, 'utf8');
    let sampleDoc = null;
    try {
      sampleDoc = parseToml(sampleText, { file: SAMPLE_NAME });
    } catch (err) {
      problems.push(err.message);
    }
    checkSampleComments(sampleText, problems);
    if (sampleDoc) checkSampleCoverage(sampleDoc, problems);
  }

  const files = readdirSync(dir).filter((f) => f.endsWith('.toml'));
  const agentFiles = files.filter((f) => f !== SAMPLE_NAME).sort();
  const present = new Set(agentFiles.map((f) => f.slice(0, -'.toml'.length)));
  for (const id of AGENT_IDS) {
    if (!present.has(id)) problems.push(`${id}.toml: 缺少该 agent 定义文件`);
  }
  for (const id of present) {
    if (!AGENT_IDS.includes(id)) problems.push(`${id}.toml: 不在 9 个 agent id 名单内`);
  }

  // 先解析全部文件并收集 [engine.mail] 引用的通道名，一次加载 meta.params（异步），再逐份校验。
  const docs = new Map();
  for (const id of AGENT_IDS) {
    if (!present.has(id)) continue;
    const file = `${id}.toml`;
    try {
      docs.set(id, parseToml(readFileSync(join(dir, file), 'utf8'), { file }));
    } catch (err) {
      problems.push(err.message);
    }
  }
  const channelNames = new Set();
  for (const doc of docs.values()) {
    const mail = doc?.engine?.mail;
    const rotate = doc?.engine?.rotate;
    if (isPlainObject(rotate) && Array.isArray(rotate.rawCommandChannels)) {
      for (const name of rotate.rawCommandChannels) if (isNonEmptyString(name)) channelNames.add(name.trim());
    }
    if (!isPlainObject(mail)) continue;
    if (Array.isArray(mail.channels)) {
      for (const name of mail.channels) if (isNonEmptyString(name)) channelNames.add(name.trim());
    }
    if (isPlainObject(mail.channel)) {
      for (const name of Object.keys(mail.channel)) if (name.trim()) channelNames.add(name);
    }
  }
  const channelSchemas = await loadChannelParamSchemas(channelNames, { channelsDir });
  const ctx = { channelSchemas };

  const orders = new Map();
  for (const id of AGENT_IDS) {
    const doc = docs.get(id);
    if (!doc) continue;
    const file = `${id}.toml`;
    validateAgent(doc, id, problems, ctx);
    if (isPlainObject(doc.identity) && isPositiveInteger(doc.identity.registry_order)) {
      const order = doc.identity.registry_order;
      if (orders.has(order)) {
        problems.push(`${file}: [identity].registry_order ${order} 与 ${orders.get(order)}.toml 重复`);
      } else {
        orders.set(order, id);
      }
    }
  }

  return { ok: problems.length === 0, problems, agentsDir: dir, channelSchemas };
}

export async function main(argv = process.argv.slice(2)) {
  let opts;
  try {
    opts = parseArgs(argv);
  } catch (err) {
    process.stderr.write(`validate-agents: ${err.message}\n${usage()}\n`);
    return 1;
  }
  if (opts.help) {
    process.stdout.write(`${usage()}\n`);
    return 0;
  }

  const agentsDir = opts.agentsDir ? resolve(opts.agentsDir) : join(REPO_ROOT, 'config', 'agents');
  if (!existsSync(agentsDir)) {
    process.stderr.write(`validate-agents: agents 目录不存在：${agentsDir}\n`);
    return 1;
  }

  const result = await validateAgents({ agentsDir, channelsDir: opts.channelsDir ?? null });
  if (!result.ok) {
    process.stderr.write(`agents 定义校验失败（${result.problems.length} 项）：\n`);
    for (const problem of result.problems) process.stderr.write(`  - ${problem}\n`);
    return 1;
  }
  process.stdout.write(`agents 定义校验通过（${AGENT_IDS.length} 份 + 样板）\n`);
  return 0;
}

// 只在直接执行时跑 CLI（供单测 import 时零副作用）。
function invokedDirectly() {
  const entry = process.argv[1];
  if (!entry) return false;
  try {
    return resolve(entry) === resolve(fileURLToPath(import.meta.url));
  } catch {
    return false;
  }
}

if (invokedDirectly()) {
  main().then((code) => {
    process.exitCode = code;
  }).catch((err) => {
    process.stderr.write(`validate-agents: ${err?.stack || err?.message || String(err)}\n`);
    process.exitCode = 1;
  });
}
