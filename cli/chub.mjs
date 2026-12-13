#!/usr/bin/env node
// CodingHub global thin CLI shell (codinghub).
// Zero business logic, imports only Node built-ins (async spawn only for
// subcli attach local TTY passthrough); validates locally first, then calls
// the unified core over UDS NDJSON.

import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { chmodSync, existsSync, mkdirSync, readFileSync, realpathSync, renameSync, unlinkSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

function loadCliLocaleDict(readDict) {
  try {
    return readDict();
  } catch {
    return {};
  }
}

const CLI_LOCALE_EN = loadCliLocaleDict(() => JSON.parse(readFileSync(new URL('./locales/en.json', import.meta.url), 'utf8')));
const CLI_LOCALE_ZH = loadCliLocaleDict(() => JSON.parse(readFileSync(new URL('./locales/zh.json', import.meta.url), 'utf8')));

export const CLI_LOCALES = Object.freeze({
  en: Object.freeze(CLI_LOCALE_EN && typeof CLI_LOCALE_EN === 'object' ? CLI_LOCALE_EN : {}),
  zh: Object.freeze(CLI_LOCALE_ZH && typeof CLI_LOCALE_ZH === 'object' ? CLI_LOCALE_ZH : {}),
});

export const DEFAULT_RETRY_DELAYS_MS = Object.freeze([150, 300, 600, 900, 1200]);
export const DEFAULT_RPC_TIMEOUT_MS = 15_000;
export const DEFAULT_OPS_TIMEOUT_MS = 120_000;
export const DEFAULT_MAIL_WAIT_RPC_TIMEOUT_MS = 660_000;

export const ERROR_EXIT_MAP = Object.freeze({
  INVALID_PARAMS: 2,
  UNKNOWN_METHOD: 2,
  SUBCLI_FORBIDDEN: 2,
  IDEMPOTENCY_CONFLICT: 2,
  PROJECT_NOT_FOUND: 3,
  ROLE_UNMAPPED: 3,
  CORE_UNAVAILABLE: 3,
  PROTOCOL_UNSUPPORTED: 3,
  MAIL_DEAD: 4,
  NO_MATCH: 4,
  OPS_FAILED: 4,
  NOT_FOUND: 1,
  INTERNAL_ERROR: 1,
});

export function normalizeCliLang(raw) {
  if (raw === null || raw === undefined) return null;
  let text = String(raw).trim().toLowerCase();
  if (!text) return null;
  text = text.split(':')[0].split('.')[0].split('@')[0].replace(/_/g, '-');
  if (!text) return null;
  if (text === 'zh' || text.startsWith('zh-')) return 'zh';
  if (text === 'en' || text.startsWith('en-') || text === 'c' || text === 'posix') return 'en';
  return null;
}

export function normalizeCliLangPreference(raw) {
  if (raw === null || raw === undefined) return null;
  const text = String(raw).trim().toLowerCase();
  if (text === 'auto') return 'auto';
  return normalizeCliLang(text);
}

export function resolveCliConfigPath(env = process.env) {
  const source = env && typeof env === 'object' ? env : {};
  const base = source.XDG_CONFIG_HOME
    ? String(source.XDG_CONFIG_HOME)
    : join(source.HOME ? String(source.HOME) : homedir(), '.config');
  return join(base, 'codinghub', 'cli.json');
}

export function readCliLangConfig(env = process.env) {
  try {
    const configPath = resolveCliConfigPath(env);
    if (!existsSync(configPath)) return 'auto';
    const parsed = JSON.parse(readFileSync(configPath, 'utf8'));
    if (!parsed || typeof parsed !== 'object') return 'auto';
    return normalizeCliLangPreference(parsed.lang) || 'auto';
  } catch {
    return 'auto';
  }
}

export function writeCliLangConfig(pref, env = process.env) {
  const normalized = normalizeCliLangPreference(pref);
  if (!normalized) {
    const fallbackLang = resolveCliLang({ env }).lang;
    const error = new Error(tCli(fallbackLang, 'error.invalidLangPreference', { value: String(pref ?? '') }));
    error.code = 'INVALID_PARAMS';
    throw error;
  }
  const configPath = resolveCliConfigPath(env);
  const dir = dirname(configPath);
  mkdirSync(dir, { recursive: true });
  const tmpPath = join(dir, `.cli.json.tmp-${process.pid}-${randomBytes(6).toString('hex')}`);
  try {
    writeFileSync(tmpPath, `${JSON.stringify({ version: 1, lang: normalized }, null, 2)}\n`, { encoding: 'utf8', mode: 0o600 });
    renameSync(tmpPath, configPath);
  } catch (error) {
    try { unlinkSync(tmpPath); } catch { /* ignore */ }
    throw error;
  }
  try { chmodSync(configPath, 0o600); } catch { /* ignore */ }
  return normalized;
}

export function resolveCliLang({ flagLang = null, env = process.env, configLang = undefined } = {}) {
  const sourceEnv = env && typeof env === 'object' ? env : {};
  const configured = normalizeCliLangPreference(
    configLang === undefined ? readCliLangConfig(sourceEnv) : configLang,
  ) || 'auto';
  if (flagLang !== null && flagLang !== undefined) {
    const fromFlag = normalizeCliLang(flagLang);
    if (fromFlag) return { lang: fromFlag, source: 'flag', configured };
  }
  const codinghubLangRaw = sourceEnv.CODINGHUB_LANG;
  if (codinghubLangRaw !== null && codinghubLangRaw !== undefined) {
    const codinghubLangText = String(codinghubLangRaw).trim();
    if (codinghubLangText && codinghubLangText.toLowerCase() !== 'auto') {
      const fromEnv = normalizeCliLang(codinghubLangText);
      if (fromEnv) return { lang: fromEnv, source: 'env_codinghub', configured };
    }
  }
  if (configured === 'zh' || configured === 'en') {
    return { lang: configured, source: 'config', configured };
  }
  for (const key of ['LC_ALL', 'LC_MESSAGES', 'LANG', 'LANGUAGE']) {
    const rawValue = sourceEnv[key];
    if (rawValue === null || rawValue === undefined) continue;
    const text = String(rawValue).trim();
    if (!text) continue;
    if (key === 'LANGUAGE') {
      for (const part of text.split(':')) {
        const matched = normalizeCliLang(part);
        if (matched) return { lang: matched, source: 'env_locale', configured };
      }
      continue;
    }
    const matched = normalizeCliLang(text);
    if (matched) return { lang: matched, source: 'env_locale', configured };
  }
  return { lang: 'en', source: 'default', configured };
}

export function tCli(lang, key, vars = {}) {
  const normalized = normalizeCliLang(lang) || 'en';
  const primary = CLI_LOCALES[normalized] || {};
  const fallback = CLI_LOCALES.en || {};
  const template = typeof primary[key] === 'string'
    ? primary[key]
    : (typeof fallback[key] === 'string' ? fallback[key] : String(key));
  const values = vars && typeof vars === 'object' ? vars : {};
  return template.replace(/\{(\w+)\}/g, (match, name) => (
    Object.prototype.hasOwnProperty.call(values, name) ? String(values[name] ?? '') : match
  ));
}

function effectiveCliLang(lang) {
  return normalizeCliLang(lang) || 'en';
}

function cliSummary(spec, lang) {
  const summaryKey = spec?.summaryKey || spec?.summary || '';
  return tCli(lang, summaryKey);
}

export function extractGlobalLangFlag(argv, opts = {}) {
  let env = process.env;
  let explicitFallback = null;
  if (opts && typeof opts === 'object' && !Array.isArray(opts)) {
    if (opts.env && typeof opts.env === 'object') {
      env = opts.env;
    } else if (
      'HOME' in opts || 'CODINGHUB_LANG' in opts || 'LANG' in opts
      || 'LC_ALL' in opts || 'LC_MESSAGES' in opts || 'LANGUAGE' in opts || 'XDG_CONFIG_HOME' in opts
    ) {
      env = opts;
    }
    if (opts.lang !== undefined && opts.lang !== null) explicitFallback = opts.lang;
  }
  const fallbackLang = normalizeCliLang(explicitFallback) || resolveCliLang({ env }).lang;
  const args = Array.isArray(argv) ? [...argv] : [];
  const stripped = [];
  let flagLang = null;
  let rawLang = null;
  let error = null;
  // P2-cli：选项元数感知 + 透传子命令（subcli / hc）边界保护，绝不误吞选项值或透传子命令后的 --lang
  const KNOWN_VALUE_FLAGS = new Set([
    ...SEND_VALUE_FLAGS,
    '--timeout-ms', '--message', '--title', '--to', '--cwd', '--repo',
    '--model', '--effort', '--engine', '--subcli', '--parent', '--task',
    '--file', '--format', '--limit', '--reason', '--output', '--out',
  ]);
  const PASSTHROUGH_HEADS = new Set(['subcli', 'hc']);
  let seenHead = null;
  for (let i = 0; i < args.length; i += 1) {
    const token = args[i];
    if (token === '--') {
      stripped.push(...args.slice(i));
      break;
    }
    if (seenHead && PASSTHROUGH_HEADS.has(seenHead)) {
      stripped.push(...args.slice(i));
      break;
    }
    let isLangFlag = false;
    let inlineValue = null;
    if (token === '--lang' || token === '--language') {
      isLangFlag = true;
    } else if (typeof token === 'string' && token.startsWith('--lang=')) {
      isLangFlag = true;
      inlineValue = token.slice('--lang='.length);
    } else if (typeof token === 'string' && token.startsWith('--language=')) {
      isLangFlag = true;
      inlineValue = token.slice('--language='.length);
    }
    if (!isLangFlag) {
      stripped.push(token);
      if (typeof token === 'string' && KNOWN_VALUE_FLAGS.has(token) && i + 1 < args.length) {
        stripped.push(args[i + 1]);
        i += 1;
      } else if (!seenHead && typeof token === 'string' && !token.startsWith('-')) {
        seenHead = token;
      }
      continue;
    }
    let rawValue = null;
    if (inlineValue !== null) {
      rawValue = inlineValue;
    } else if (i + 1 < args.length && args[i + 1] !== '--' && !String(args[i + 1]).startsWith('-')) {
      rawValue = args[i + 1];
      i += 1;
    }
    if (error) continue;
    if (rawValue === null || rawValue === undefined || !String(rawValue).trim()) {
      error = tCli(fallbackLang, 'error.missingLangFlagValue');
      rawLang = rawValue === null || rawValue === undefined ? null : String(rawValue);
    } else {
      const normalized = normalizeCliLang(rawValue);
      if (!normalized) {
        error = tCli(fallbackLang, 'error.invalidLangFlag', { value: String(rawValue) });
        rawLang = String(rawValue);
      } else {
        flagLang = normalized;
        rawLang = String(rawValue).trim();
      }
    }
  }
  return {
    argv: stripped,
    args: stripped,
    rest: stripped,
    lang: flagLang,
    flagLang,
    rawLang,
    rawValue: rawLang,
    value: rawLang,
    raw: rawLang,
    error,
    message: error,
    exitCode: error ? 2 : 0,
    ok: !error,
  };
}

export const COMMAND_SPECS = Object.freeze({
  status: Object.freeze({
    usage: 'codinghub status [--json]',
    summary: 'cmd.status.summary',
    summaryKey: 'cmd.status.summary',
    method: 'core.health',
    options: ['--json'],
  }),
  resolve: Object.freeze({
    usage: 'codinghub resolve [--json] [--project-root <dir>]',
    summary: 'cmd.resolve.summary',
    summaryKey: 'cmd.resolve.summary',
    method: 'project.resolve',
    options: ['--json', '--project-root'],
  }),
  who: Object.freeze({
    usage: 'codinghub who [--json] [--project-root <dir>]',
    summary: 'cmd.who.summary',
    summaryKey: 'cmd.who.summary',
    method: 'who.list',
    options: ['--json', '--project-root'],
  }),
  'hc ls': Object.freeze({
    usage: 'codinghub hc ls [--all] [--json] [--project-root <dir>]',
    summary: 'cmd.hcLs.summary',
    summaryKey: 'cmd.hcLs.summary',
    method: 'hc.list',
    options: ['--all', '--json', '--project-root'],
  }),
  'hc get': Object.freeze({
    usage: 'codinghub hc get <term> [--json] [--project-root <dir>]',
    summary: 'cmd.hcGet.summary',
    summaryKey: 'cmd.hcGet.summary',
    method: 'hc.get',
    options: ['--json', '--project-root'],
    positional: 'terminal',
  }),
  'mail read': Object.freeze({
    usage: 'codinghub mail read [--role <role>] [--json] [--project-root <dir>]',
    summary: 'cmd.mailRead.summary',
    summaryKey: 'cmd.mailRead.summary',
    method: 'mail.read',
    options: ['--role', '--json', '--project-root'],
  }),
  'mail list': Object.freeze({
    usage: 'codinghub mail list [--json] [--project-root <dir>]',
    summary: 'cmd.mailList.summary',
    summaryKey: 'cmd.mailList.summary',
    method: 'ops.exec',
    op: 'mail-admin',
  }),
  'mail recall': Object.freeze({
    usage: 'codinghub mail recall <id> [--project-root <dir>]',
    summary: 'cmd.mailRecall.summary',
    summaryKey: 'cmd.mailRecall.summary',
    method: 'ops.exec',
    op: 'mail-admin',
  }),
  'mail retry': Object.freeze({
    usage: 'codinghub mail retry <id> [--project-root <dir>]',
    summary: 'cmd.mailRetry.summary',
    summaryKey: 'cmd.mailRetry.summary',
    method: 'ops.exec',
    op: 'mail-admin',
  }),
  'mail requeue': Object.freeze({
    usage: 'codinghub mail requeue <id> [--project-root <dir>]',
    summary: 'cmd.mailRequeue.summary',
    summaryKey: 'cmd.mailRequeue.summary',
    method: 'ops.exec',
    op: 'mail-admin',
  }),
  send: Object.freeze({
    usage: 'codinghub send <to> --type <t> [...] | --next-id',
    summary: 'cmd.send.summary',
    summaryKey: 'cmd.send.summary',
    method: 'mail.send',
  }),
  read: Object.freeze({
    usage: 'codinghub read <category> [selector] [--latest N]',
    summary: 'cmd.read.summary',
    summaryKey: 'cmd.read.summary',
    method: 'ledger.read',
  }),
  subcli: Object.freeze({
    usage: 'codinghub subcli <subcmd> [args...]',
    summary: 'cmd.subcli.summary',
    summaryKey: 'cmd.subcli.summary',
    method: 'ops.exec',
    op: 'subcli',
  }),
  rotate: Object.freeze({
    usage: 'codinghub rotate <args...>',
    summary: 'cmd.rotate.summary',
    summaryKey: 'cmd.rotate.summary',
    method: 'ops.exec',
    op: 'rotate',
  }),
  revive: Object.freeze({
    usage: 'codinghub revive <args...>',
    summary: 'cmd.revive.summary',
    summaryKey: 'cmd.revive.summary',
    method: 'ops.exec',
    op: 'revive',
  }),
  watchdog: Object.freeze({
    usage: 'codinghub watchdog [tick|start|stop] [args...]',
    summary: 'cmd.watchdog.summary',
    summaryKey: 'cmd.watchdog.summary',
    method: 'ops.exec',
    op: 'watchdog',
  }),
  'seat-env': Object.freeze({
    usage: 'codinghub seat-env [args...]',
    summary: 'cmd.seatEnv.summary',
    summaryKey: 'cmd.seatEnv.summary',
    method: 'ops.exec',
    op: 'seat-env',
  }),
  mcp: Object.freeze({
    usage: 'codinghub mcp [config] [options]',
    summary: 'cmd.mcp.summary',
    summaryKey: 'cmd.mcp.summary',
    method: 'mcp.stdio',
  }),
  schedule: Object.freeze({
    usage: 'codinghub schedule <list|add|enable|disable|run|delete> [options]',
    summary: 'cmd.schedule.summary',
    summaryKey: 'cmd.schedule.summary',
    method: 'schedule.list',
  }),
  lang: Object.freeze({
    usage: 'codinghub lang [zh|en|auto] [--json]',
    summary: 'cmd.lang.summary',
    summaryKey: 'cmd.lang.summary',
    method: 'local.lang',
    options: ['--json'],
  }),
  version: Object.freeze({
    usage: 'codinghub version [--json]',
    summary: 'cmd.version.summary',
    summaryKey: 'cmd.version.summary',
    method: 'local.version',
    options: ['--json'],
  }),
});

const MCP_ALLOWED_ROLES = new Set(['leader', 'supervisor', 'verifier']);

const SEND_VALUE_FLAGS = new Set([
  '--from', '--type', '--stage', '--id', '--round', '--verdict',
  '--pass', '--fail', '--block', '--code', '--metric', '--role',
  '--project-root', '--bound-native-id', '--idempotency-key', '--wait-timeout-ms',
]);

const SEND_BOOL_FLAGS = new Set([
  '--wait', '--clear-draft', '--force', '--bypass-rotate-queue',
  '--next-id', '--session-scoped', '--urgent', '--json',
]);

/**
 * 与 L3 rpc-server 逐字同口径解析内核 UDS 路径。
 * 测试态（CODINGHUB_TEST=1）未显式设置 CODINGHUB_CORE_SOCK 时返回 null，绝不连宿主机真实 socket。
 */
export function resolveCoreSocketPath(env = process.env) {
  const explicit = String(env.CODINGHUB_CORE_SOCK ?? '').trim();
  if (explicit) return explicit;
  if (String(env.CODINGHUB_TEST ?? '').trim() === '1') return null;
  const uid = typeof process.getuid === 'function' ? process.getuid() : 1000;
  const runtimeDir = String(env.XDG_RUNTIME_DIR ?? '').trim() || `/run/user/${uid}`;
  return join(runtimeDir, 'codinghub-core.sock');
}

export function readCliVersion() {
  try {
    const pkgPath = resolve(dirname(fileURLToPath(import.meta.url)), '..', 'initializer', 'package.json');
    const pkg = JSON.parse(readFileSync(pkgPath, 'utf8'));
    const ver = typeof pkg?.version === 'string' ? pkg.version.trim() : '';
    return ver || 'unknown';
  } catch {
    return 'unknown';
  }
}

export function formatTopHelp(lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  const rows = Object.values(COMMAND_SPECS).map((s) => `  ${s.usage.padEnd(56)} ${cliSummary(s, effectiveLang)}`);
  return [
    tCli(effectiveLang, 'help.top.title'),
    '',
    tCli(effectiveLang, 'help.top.usage'),
    '',
    tCli(effectiveLang, 'help.top.commands'),
    ...rows,
    '',
    tCli(effectiveLang, 'help.top.globalOptions'),
    tCli(effectiveLang, 'help.top.optHelp'),
    tCli(effectiveLang, 'help.top.optVersion'),
    tCli(effectiveLang, 'help.top.optLang'),
    tCli(effectiveLang, 'help.top.optJson'),
    tCli(effectiveLang, 'help.top.optProjectRoot'),
    tCli(effectiveLang, 'help.top.optIdempotencyKey'),
    '',
    tCli(effectiveLang, 'help.top.envVars'),
    tCli(effectiveLang, 'help.top.envCoreSock'),
    tCli(effectiveLang, 'help.top.envTest'),
    tCli(effectiveLang, 'help.top.envRetries'),
    tCli(effectiveLang, 'help.top.envLang'),
    '',
  ].join('\n');
}

export function formatCommandHelp(key, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  const spec = COMMAND_SPECS[key];
  if (!spec) return formatTopHelp(effectiveLang);
  const extra = [];
  if (key === 'send') {
    extra.push(tCli(effectiveLang, 'help.send.extra'));
  } else if (key === 'read') {
    extra.push(tCli(effectiveLang, 'help.read.extra'));
  } else if (key === 'subcli') {
    extra.push(tCli(effectiveLang, 'help.subcli.extra'));
  } else if (key === 'watchdog') {
    extra.push(tCli(effectiveLang, 'help.watchdog.extra'));
  } else if (key === 'mcp') {
    extra.push(tCli(effectiveLang, 'help.mcp.extra'));
  } else if (key === 'schedule') {
    extra.push(tCli(effectiveLang, 'help.schedule.extra'));
  } else if (key === 'lang') {
    extra.push(tCli(effectiveLang, 'help.lang.extra'));
  } else if (spec.method === 'ops.exec') {
    extra.push(tCli(effectiveLang, 'help.ops.optionalOptions'));
  }
  return [
    tCli(effectiveLang, 'help.command.usage', { usage: spec.usage }),
    tCli(effectiveLang, 'help.command.description', { summary: cliSummary(spec, effectiveLang) }),
    spec.op
      ? tCli(effectiveLang, 'help.command.rpcMethodOp', { method: spec.method, op: spec.op })
      : tCli(effectiveLang, 'help.command.rpcMethod', { method: spec.method }),
    ...extra,
    '',
  ].join('\n');
}

export function formatGroupHelp(group, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  const prefix = `${group} `;
  const specs = Object.entries(COMMAND_SPECS)
    .filter(([k]) => k.startsWith(prefix))
    .map(([, s]) => `  ${s.usage.padEnd(56)} ${cliSummary(s, effectiveLang)}`);
  return [
    tCli(effectiveLang, 'help.group.usage', { group }),
    '',
    tCli(effectiveLang, 'help.group.subcommands'),
    ...specs,
    '',
  ].join('\n');
}

function splitFlagToken(token, rest, idx) {
  const eq = token.indexOf('=');
  if (eq !== -1) {
    return { flag: token.slice(0, eq), value: token.slice(eq + 1), nextIdx: idx, hasInline: true };
  }
  if (idx + 1 >= rest.length) {
    return { flag: token, value: null, nextIdx: idx, hasInline: false };
  }
  return { flag: token, value: rest[idx + 1], nextIdx: idx + 1, hasInline: false };
}

/**
 * 为 ops.exec 透传命令抽取顶层控制旗标（--project-root / --idempotency-key / --timeout-ms），
 * 其余全部参数（含目标脚本原生 --json / --all / --tick 等）原样保留。
 */
function extractOpsTopFlags(rest, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  let projectRoot = null;
  let idempotencyKey = null;
  let timeoutMs = null;
  const forwardArgs = [];

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i];
    if (token === '--project-root' || token.startsWith('--project-root=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { error: tCli(effectiveLang, 'error.projectRootMissing') };
      }
      projectRoot = resolve(value.trim());
      i = nextIdx;
      continue;
    }
    if (token === '--idempotency-key' || token.startsWith('--idempotency-key=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { error: tCli(effectiveLang, 'error.idempotencyKeyMissing') };
      }
      idempotencyKey = value.trim();
      i = nextIdx;
      continue;
    }
    if (token === '--timeout-ms' || token.startsWith('--timeout-ms=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { error: tCli(effectiveLang, 'error.timeoutMsMissing') };
      }
      const parsed = Number.parseInt(value.trim(), 10);
      if (!Number.isFinite(parsed) || parsed <= 0 || String(parsed) !== value.trim()) {
        return { error: tCli(effectiveLang, 'error.timeoutMsPositive', { value }) };
      }
      timeoutMs = parsed;
      i = nextIdx;
      continue;
    }
    forwardArgs.push(token);
  }

  return { projectRoot, idempotencyKey, timeoutMs, forwardArgs };
}

function parseSendArgs(rest, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  if (rest.length === 0 || rest.includes('-h') || rest.includes('--help')) {
    return { kind: 'help', text: formatCommandHelp('send', effectiveLang) };
  }

  const opts = {
    wait: false,
    clearDraft: false,
    force: false,
    bypassRotateQueue: false,
    sessionScoped: false,
    urgent: false,
    nextId: false,
    json: false,
  };
  const pos = [];

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i];
    if (token === '--') {
      pos.push(...rest.slice(i + 1));
      break;
    }
    if (SEND_BOOL_FLAGS.has(token)) {
      if (token === '--wait') opts.wait = true;
      else if (token === '--clear-draft') opts.clearDraft = true;
      else if (token === '--force') opts.force = true;
      else if (token === '--bypass-rotate-queue') opts.bypassRotateQueue = true;
      else if (token === '--session-scoped') opts.sessionScoped = true;
      else if (token === '--urgent') opts.urgent = true;
      else if (token === '--next-id') opts.nextId = true;
      else if (token === '--json') opts.json = true;
      continue;
    }

    const eq = token.indexOf('=');
    const flagName = eq !== -1 ? token.slice(0, eq) : token;
    if (SEND_VALUE_FLAGS.has(flagName)) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.flagMissingValue', { flag: flagName }) };
      }
      if (!value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.flagEmptyValue', { flag: flagName }) };
      }
      if (flagName !== '--project-root' && value.startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.flagStartsWithDash', { flag: flagName, value }) };
      }
      i = nextIdx;
      const camelKey = flagName.slice(2).replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      if (flagName === '--project-root') {
        opts.projectRoot = resolve(value.trim());
      } else if (flagName === '--wait-timeout-ms') {
        const ms = Number.parseInt(value.trim(), 10);
        if (!Number.isFinite(ms) || ms <= 0 || String(ms) !== value.trim()) {
          return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.waitTimeoutPositive', { value }) };
        }
        opts.waitTimeoutMs = ms;
      } else {
        opts[camelKey] = value.trim();
      }
      continue;
    }

    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.unknownOption', { token, command: 'send' }) };
    }
    pos.push(token);
  }

  if (opts.nextId) {
    if (pos.length > 0) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.nextIdExtra', { args: pos.join(' ') }) };
    }
    return {
      kind: 'run',
      cmdKey: 'send --next-id',
      method: 'coord.nextId',
      params: {
        projectRoot: opts.projectRoot ?? null,
        idempotencyKey: opts.idempotencyKey ?? null,
      },
      json: opts.json,
    };
  }

  const [to, ...freeText] = pos;
  if (!to) {
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.sendMissingTo') };
  }

  const waitTimeoutMs = opts.waitTimeoutMs ?? null;
  const rpcTimeoutMs = opts.wait
    ? Math.max(DEFAULT_MAIL_WAIT_RPC_TIMEOUT_MS, (waitTimeoutMs || 600_000) + 60_000)
    : null;

  return {
    kind: 'run',
    cmdKey: 'send',
    method: 'mail.send',
    params: {
      projectRoot: opts.projectRoot ?? null,
      to,
      type: opts.type ?? null,
      stage: opts.stage ?? null,
      id: opts.id ?? null,
      round: opts.round ?? null,
      verdict: opts.verdict ?? null,
      pass: opts.pass ?? null,
      fail: opts.fail ?? null,
      block: opts.block ?? null,
      code: opts.code ?? null,
      metric: opts.metric ?? null,
      role: opts.role ?? null,
      from: opts.from ?? null,
      freeText,
      wait: opts.wait,
      waitTimeoutMs,
      bypassRotateQueue: opts.bypassRotateQueue,
      sessionScoped: opts.sessionScoped,
      boundNativeId: opts.boundNativeId ?? null,
      urgent: opts.urgent,
      clearDraft: opts.clearDraft,
      force: opts.force,
      idempotencyKey: opts.idempotencyKey ?? null,
    },
    json: opts.json,
    rpcTimeoutMs,
  };
}

function parseReadArgs(rest, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  if (rest.length === 0 || rest.includes('-h') || rest.includes('--help')) {
    return { kind: 'help', text: formatCommandHelp('read', effectiveLang) };
  }

  let projectRoot = null;
  let latest = null;
  let json = false;
  const pos = [];

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i];
    if (token === '--json') {
      json = true;
      continue;
    }
    if (token === '--project-root' || token.startsWith('--project-root=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.projectRootMissing') };
      }
      projectRoot = resolve(value.trim());
      i = nextIdx;
      continue;
    }
    if (token === '--latest' || token.startsWith('--latest=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.latestMissing') };
      }
      const n = Number.parseInt(value.trim(), 10);
      if (!Number.isFinite(n) || n <= 0 || String(n) !== value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.latestPositive', { value }) };
      }
      latest = n;
      i = nextIdx;
      continue;
    }
    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.unknownOption', { token, command: 'read' }) };
    }
    pos.push(token);
  }

  if (pos.length === 0) {
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.readMissingCategory') };
  }
  if (pos.length > 2) {
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.extraArgs', { args: pos.slice(2).join(' ') }) };
  }
  const [category, selector = null] = pos;
  if (selector && latest !== null) {
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.selectorLatestMutex') };
  }

  return {
    kind: 'run',
    cmdKey: 'read',
    method: 'ledger.read',
    params: {
      projectRoot,
      category,
      selector,
      latest,
    },
    json,
  };
}

function buildOpsPlan(cmdKey, op, rest, { allowEmpty = false, prependArgs = [], lang = 'en' } = {}) {
  const effectiveLang = effectiveCliLang(lang);
  if ((!allowEmpty && rest.length === 0) || rest[0] === '-h' || rest[0] === '--help') {
    return { kind: 'help', text: formatCommandHelp(cmdKey, effectiveLang) };
  }
  const extracted = extractOpsTopFlags(rest, effectiveLang);
  if (extracted.error) {
    return { kind: 'error', exitCode: 2, message: extracted.error };
  }
  const effectiveTimeoutMs = extracted.timeoutMs ?? DEFAULT_OPS_TIMEOUT_MS;
  const args = [...prependArgs, ...extracted.forwardArgs];
  return {
    kind: 'run',
    cmdKey,
    method: 'ops.exec',
    params: {
      projectRoot: extracted.projectRoot,
      op,
      args,
      timeoutMs: effectiveTimeoutMs,
      idempotencyKey: extracted.idempotencyKey,
      lang: effectiveLang,
    },
    json: false,
    rpcTimeoutMs: Math.max(180_000, effectiveTimeoutMs + 15_000),
  };
}

function parseMcpArgs(rest, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  if (rest.includes('-h') || rest.includes('--help')) {
    return { kind: 'help', text: formatCommandHelp('mcp', effectiveLang) };
  }

  if (rest[0] === 'config') {
    const subRest = rest.slice(1);
    if (subRest.includes('-h') || subRest.includes('--help')) {
      return { kind: 'help', text: formatCommandHelp('mcp', effectiveLang) };
    }
    let engine = 'agy';
    let command = 'codinghub';
    let role = null;
    let json = false;

    for (let i = 0; i < subRest.length; i += 1) {
      const token = subRest[i];
      if (token === '--json') {
        json = true;
        continue;
      }
      if (token === '--engine' || token.startsWith('--engine=')) {
        const { value, nextIdx } = splitFlagToken(token, subRest, i);
        if (value === null || !value.trim()) {
          return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.mcpEngineMissing') };
        }
        if (value.startsWith('-')) {
          return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.flagStartsWithDash', { flag: '--engine', value }) };
        }
        engine = value.trim();
        i = nextIdx;
        continue;
      }
      if (token === '--command' || token.startsWith('--command=')) {
        const { value, nextIdx } = splitFlagToken(token, subRest, i);
        if (value === null || !value.trim()) {
          return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.mcpCommandMissing') };
        }
        if (value.startsWith('-')) {
          return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.flagStartsWithDash', { flag: '--command', value }) };
        }
        command = value.trim();
        i = nextIdx;
        continue;
      }
      if (token === '--role' || token.startsWith('--role=')) {
        const { value, nextIdx } = splitFlagToken(token, subRest, i);
        if (value === null || !value.trim()) {
          return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.mcpRoleMissing') };
        }
        const trimmed = value.trim();
        if (!MCP_ALLOWED_ROLES.has(trimmed)) {
          return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.mcpRoleInvalid', { value: trimmed }) };
        }
        role = trimmed;
        i = nextIdx;
        continue;
      }
      if (token.startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.unknownOption', { token, command: 'mcp' }) };
      }
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.extraTokenWithHelp', { token, command: 'mcp' }) };
    }

    return { kind: 'mcp_config', engine, command, role, json };
  }

  let role = null;
  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i];
    if (token === '--role' || token.startsWith('--role=')) {
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.mcpRoleMissing') };
      }
      const trimmed = value.trim();
      if (!MCP_ALLOWED_ROLES.has(trimmed)) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.mcpRoleInvalid', { value: trimmed }) };
      }
      role = trimmed;
      i = nextIdx;
      continue;
    }
    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.unknownOption', { token, command: 'mcp' }) };
    }
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.mcpUnknownSubOrExtra', { token }) };
  }

  return { kind: 'mcp_serve', role };
}

const SCHEDULE_WEEKDAY_MAP = Object.freeze({
  sun: 0,
  '0': 0,
  mon: 1,
  '1': 1,
  tue: 2,
  '2': 2,
  wed: 3,
  '3': 3,
  thu: 4,
  '4': 4,
  fri: 5,
  '5': 5,
  sat: 6,
  '6': 6,
});

function parseScheduleHourMinute(raw) {
  const m = /^(\d{1,2}):(\d{2})$/.exec(String(raw ?? '').trim());
  if (!m) return null;
  const hour = Number.parseInt(m[1], 10);
  const minute = Number.parseInt(m[2], 10);
  if (hour < 0 || hour > 23 || minute < 0 || minute > 59) return null;
  return { hour, minute };
}

function parseScheduleTrigger(flag, rawValue, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  const trimmed = String(rawValue ?? '').trim();
  if (!trimmed) {
    return { error: tCli(effectiveLang, 'error.flagEmptyValue', { flag }) };
  }

  if (flag === '--at') {
    const m = /^(\d{4})-(\d{2})-(\d{2})[ T](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,3}))?)?(Z|[+-](\d{2}):(\d{2}))?$/.exec(trimmed);
    if (!m) {
      return { error: tCli(effectiveLang, 'error.atInvalidFormat', { value: trimmed }) };
    }
    const year = Number.parseInt(m[1], 10);
    const month = Number.parseInt(m[2], 10);
    const day = Number.parseInt(m[3], 10);
    const hour = Number.parseInt(m[4], 10);
    const minute = Number.parseInt(m[5], 10);
    const second = m[6] !== undefined ? Number.parseInt(m[6], 10) : 0;
    if (month < 1 || month > 12 || day < 1 || day > 31 || hour > 23 || minute > 59 || second > 59) {
      return { error: tCli(effectiveLang, 'error.atInvalidDateTime', { value: trimmed }) };
    }
    if (m[9] !== undefined && m[10] !== undefined) {
      const tzHour = Number.parseInt(m[9], 10);
      const tzMinute = Number.parseInt(m[10], 10);
      if (tzHour > 23 || tzMinute > 59) {
        return { error: tCli(effectiveLang, 'error.atInvalidTzOffset', { value: trimmed }) };
      }
    }
    const checkDate = new Date(Date.UTC(year, month - 1, day));
    if (
      checkDate.getUTCFullYear() !== year
      || checkDate.getUTCMonth() + 1 !== month
      || checkDate.getUTCDate() !== day
    ) {
      return { error: tCli(effectiveLang, 'error.atInvalidCalendarDate', { value: trimmed }) };
    }
    return { trigger: { kind: 'once_at', runAt: trimmed } };
  }

  if (flag === '--after') {
    let delayMinutes = null;
    let m = /^(\d+)m$/i.exec(trimmed);
    if (m) {
      delayMinutes = Number.parseInt(m[1], 10);
    } else if ((m = /^(\d+)h$/i.exec(trimmed))) {
      delayMinutes = Number.parseInt(m[1], 10) * 60;
    } else if ((m = /^(\d+)h(\d+)m$/i.exec(trimmed))) {
      const hours = Number.parseInt(m[1], 10);
      const mins = Number.parseInt(m[2], 10);
      if (mins < 0 || mins > 59) {
        return { error: tCli(effectiveLang, 'error.afterInvalidMinutesJoin', { value: trimmed }) };
      }
      delayMinutes = hours * 60 + mins;
    } else {
      return { error: tCli(effectiveLang, 'error.afterInvalidFormat', { value: trimmed }) };
    }
    if (!Number.isSafeInteger(delayMinutes) || delayMinutes < 1 || delayMinutes > 525600) {
      return { error: tCli(effectiveLang, 'error.afterOutOfRange', { value: trimmed }) };
    }
    return { trigger: { kind: 'once_delay', delayMinutes } };
  }

  if (flag === '--daily') {
    const hm = parseScheduleHourMinute(trimmed);
    if (!hm) {
      return { error: tCli(effectiveLang, 'error.dailyInvalidFormat', { value: trimmed }) };
    }
    return { trigger: { kind: 'daily', hour: hm.hour, minute: hm.minute } };
  }

  if (flag === '--weekly') {
    const parts = trimmed.split('@');
    if (parts.length !== 2) {
      return { error: tCli(effectiveLang, 'error.weeklyInvalidFormat', { value: trimmed }) };
    }
    const [daysRaw, timeRaw] = parts;
    const hm = parseScheduleHourMinute(timeRaw);
    if (!hm) {
      return { error: tCli(effectiveLang, 'error.weeklyInvalidTime', { value: trimmed }) };
    }
    if (!daysRaw.trim()) {
      return { error: tCli(effectiveLang, 'error.weeklyEmptyDays', { value: trimmed }) };
    }
    const weekdaySet = new Set();
    for (const part of daysRaw.split(',')) {
      const tok = part.trim().toLowerCase();
      if (!tok || !Object.prototype.hasOwnProperty.call(SCHEDULE_WEEKDAY_MAP, tok)) {
        return { error: tCli(effectiveLang, 'error.weeklyInvalidWeekday', { value: part || tCli(effectiveLang, 'error.scheduleEmptyValueParen') }) };
      }
      weekdaySet.add(SCHEDULE_WEEKDAY_MAP[tok]);
    }
    const weekdays = Array.from(weekdaySet).sort((a, b) => a - b);
    return { trigger: { kind: 'weekly', weekdays, hour: hm.hour, minute: hm.minute } };
  }

  if (flag === '--monthly') {
    const parts = trimmed.split('@');
    if (parts.length !== 2) {
      return { error: tCli(effectiveLang, 'error.monthlyInvalidFormat', { value: trimmed }) };
    }
    const dayRaw = parts[0].trim();
    const hm = parseScheduleHourMinute(parts[1]);
    if (!hm) {
      return { error: tCli(effectiveLang, 'error.monthlyInvalidTime', { value: trimmed }) };
    }
    if (!/^\d{1,2}$/.test(dayRaw)) {
      return { error: tCli(effectiveLang, 'error.monthlyInvalidDay', { value: dayRaw || tCli(effectiveLang, 'error.scheduleEmptyValueParen') }) };
    }
    const dayOfMonth = Number.parseInt(dayRaw, 10);
    if (dayOfMonth < 1 || dayOfMonth > 31) {
      return { error: tCli(effectiveLang, 'error.monthlyInvalidDay', { value: dayRaw }) };
    }
    return { trigger: { kind: 'monthly', dayOfMonth, hour: hm.hour, minute: hm.minute } };
  }

  return { error: tCli(effectiveLang, 'error.unknownTriggerFlag', { flag }) };
}

function parseScheduleAddArgs(subRest, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  let projectRoot = null;
  let json = false;
  let disabled = false;
  let id = null;
  let name = null;
  let to = null;
  let message = null;
  const triggerSpecs = [];
  const triggerFlags = new Set(['--at', '--after', '--daily', '--weekly', '--monthly']);

  for (let i = 0; i < subRest.length; i += 1) {
    const token = subRest[i];
    if (token === '-h' || token === '--help') {
      return { kind: 'help', text: formatCommandHelp('schedule', effectiveLang) };
    }
    if (token === '--json') {
      json = true;
      continue;
    }
    if (token === '--disabled') {
      disabled = true;
      continue;
    }

    const eq = token.indexOf('=');
    const flagName = eq !== -1 ? token.slice(0, eq) : token;

    if (flagName === '--project-root') {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.projectRootMissing') };
      }
      projectRoot = resolve(value.trim());
      i = nextIdx;
      continue;
    }
    if (flagName === '--id') {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleIdMissing') };
      }
      if (value.startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.flagStartsWithDash', { flag: '--id', value }) };
      }
      id = value.trim();
      i = nextIdx;
      continue;
    }
    if (flagName === '--name') {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleNameMissingValue') };
      }
      const trimmed = value.trim();
      if (trimmed.length > 80) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleNameTooLong', { length: trimmed.length }) };
      }
      name = trimmed;
      i = nextIdx;
      continue;
    }
    if (flagName === '--to') {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleToMissingValue') };
      }
      if (value.startsWith('-') || value.trim().startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.flagStartsWithDash', { flag: '--to', value }) };
      }
      const trimmed = value.trim();
      if (trimmed.toLowerCase() === 'human') {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleToHuman') };
      }
      to = trimmed;
      i = nextIdx;
      continue;
    }
    if (flagName === '--message') {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleMessageMissingValue') };
      }
      const trimmed = value.trim();
      if (trimmed.length > 4000) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleMessageTooLong', { length: trimmed.length }) };
      }
      message = trimmed;
      i = nextIdx;
      continue;
    }
    if (triggerFlags.has(flagName)) {
      const { value, nextIdx } = splitFlagToken(token, subRest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleTriggerMissingValue', { flag: flagName }) };
      }
      triggerSpecs.push({ flag: flagName, rawValue: value });
      i = nextIdx;
      continue;
    }

    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.unknownOption', { token, command: 'schedule' }) };
    }
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.extraTokenWithHelp', { token, command: 'schedule' }) };
  }

  if (!name) {
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleMissingNameOption') };
  }
  if (!to) {
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleMissingToOption') };
  }
  if (!message) {
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleMissingMessageOption') };
  }
  if (triggerSpecs.length === 0) {
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleTriggerRequired') };
  }
  if (triggerSpecs.length > 1) {
    return {
      kind: 'error',
      exitCode: 2,
      message: tCli(effectiveLang, 'error.scheduleTriggerMutex', { flags: triggerSpecs.map((t) => t.flag).join(', ') }),
    };
  }

  const parsedTrigger = parseScheduleTrigger(triggerSpecs[0].flag, triggerSpecs[0].rawValue, effectiveLang);
  if (parsedTrigger.error) {
    return { kind: 'error', exitCode: 2, message: parsedTrigger.error };
  }

  const task = {
    ...(id ? { id } : {}),
    name,
    to,
    message,
    trigger: parsedTrigger.trigger,
    enabled: !disabled,
  };

  return {
    kind: 'run',
    cmdKey: 'schedule add',
    method: 'schedule.upsert',
    params: {
      projectRoot,
      task,
    },
    json,
  };
}

function parseScheduleArgs(rest, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  if (rest.length === 0 || rest[0] === '-h' || rest[0] === '--help') {
    return { kind: 'help', text: formatCommandHelp('schedule', effectiveLang) };
  }

  const sub = rest[0];
  const subRest = rest.slice(1);

  if (sub === 'add') {
    return parseScheduleAddArgs(subRest, effectiveLang);
  }

  if (sub === 'list') {
    if (subRest.includes('-h') || subRest.includes('--help')) {
      return { kind: 'help', text: formatCommandHelp('schedule', effectiveLang) };
    }
    let projectRoot = null;
    let json = false;
    for (let i = 0; i < subRest.length; i += 1) {
      const token = subRest[i];
      if (token === '--json') {
        json = true;
        continue;
      }
      if (token === '--project-root' || token.startsWith('--project-root=')) {
        const { value, nextIdx } = splitFlagToken(token, subRest, i);
        if (value === null || !value.trim()) {
          return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.projectRootMissing') };
        }
        projectRoot = resolve(value.trim());
        i = nextIdx;
        continue;
      }
      if (token.startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.unknownOption', { token, command: 'schedule' }) };
      }
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleListExtra', { token }) };
    }
    return {
      kind: 'run',
      cmdKey: 'schedule list',
      method: 'schedule.list',
      params: { projectRoot },
      json,
    };
  }

  if (sub === 'enable' || sub === 'disable' || sub === 'run' || sub === 'delete') {
    if (subRest.includes('-h') || subRest.includes('--help')) {
      return { kind: 'help', text: formatCommandHelp('schedule', effectiveLang) };
    }
    let projectRoot = null;
    let json = false;
    const positionals = [];
    for (let i = 0; i < subRest.length; i += 1) {
      const token = subRest[i];
      if (token === '--json') {
        json = true;
        continue;
      }
      if (token === '--project-root' || token.startsWith('--project-root=')) {
        const { value, nextIdx } = splitFlagToken(token, subRest, i);
        if (value === null || !value.trim()) {
          return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.projectRootMissing') };
        }
        projectRoot = resolve(value.trim());
        i = nextIdx;
        continue;
      }
      if (token.startsWith('-')) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.unknownOption', { token, command: 'schedule' }) };
      }
      positionals.push(token);
    }

    if (positionals.length === 0) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleMissingId', { sub }) };
    }
    if (positionals.length > 1) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleExtraArgs', { args: positionals.slice(1).join(' '), sub }) };
    }
    const id = positionals[0].trim();
    if (!id) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleIdEmpty') };
    }

    if (sub === 'enable' || sub === 'disable') {
      return {
        kind: 'run',
        cmdKey: `schedule ${sub}`,
        method: 'schedule.toggle',
        params: { projectRoot, id, enabled: sub === 'enable' },
        json,
      };
    }
    if (sub === 'run') {
      return {
        kind: 'run',
        cmdKey: 'schedule run',
        method: 'schedule.runNow',
        params: { projectRoot, id },
        json,
      };
    }
    return {
      kind: 'run',
      cmdKey: 'schedule delete',
      method: 'schedule.delete',
      params: { projectRoot, id },
      json,
    };
  }

  return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.scheduleUnknownSub', { sub }) };
}

function parseVersionArgs(rest, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  if (rest.includes('-h') || rest.includes('--help')) {
    return { kind: 'help', text: formatCommandHelp('version', effectiveLang) };
  }
  let json = false;
  for (const token of rest) {
    if (token === '--json') {
      json = true;
      continue;
    }
    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.unknownOption', { token, command: 'version' }) };
    }
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.extraArgsWithUsage', { args: token, usage: COMMAND_SPECS.version.usage }) };
  }
  return { kind: 'version', json };
}

function parseLangArgs(rest, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  if (rest.includes('-h') || rest.includes('--help')) {
    return { kind: 'help', text: formatCommandHelp('lang', effectiveLang) };
  }
  let json = false;
  const positionals = [];
  for (const token of rest) {
    if (token === '--json') {
      json = true;
      continue;
    }
    if (typeof token === 'string' && token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.unknownOption', { token, command: 'lang' }) };
    }
    positionals.push(token);
  }
  if (positionals.length > 1) {
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.extraArgs', { args: positionals.slice(1).join(' ') }) };
  }
  if (positionals.length === 1) {
    const pref = normalizeCliLangPreference(positionals[0]);
    if (!pref) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.invalidLangPreference', { value: positionals[0] }) };
    }
    return {
      kind: 'lang',
      cmdKey: 'lang',
      method: 'local.lang',
      action: 'set',
      updated: true,
      pref,
      preference: pref,
      value: pref,
      json,
      lang: effectiveLang,
    };
  }
  return {
    kind: 'lang',
    cmdKey: 'lang',
    method: 'local.lang',
    action: 'show',
    updated: false,
    pref: null,
    preference: null,
    value: null,
    json,
    lang: effectiveLang,
  };
}

/**
 * Pure local CLI argument parsing and validation (no network/socket).
 */
function parseCliArgsWithLang(args, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  if (args.length === 0 || args[0] === '-h' || args[0] === '--help' || args[0] === 'help') {
    if (args[0] === 'help' && args.length > 1) {
      const k2 = `${args[1]} ${args[2] || ''}`.trim();
      if (COMMAND_SPECS[k2]) return { kind: 'help', text: formatCommandHelp(k2, effectiveLang) };
      if (COMMAND_SPECS[args[1]]) return { kind: 'help', text: formatCommandHelp(args[1], effectiveLang) };
      if (args[1] === 'hc' || args[1] === 'mail') return { kind: 'help', text: formatGroupHelp(args[1], effectiveLang) };
    }
    return { kind: 'help', text: formatTopHelp(effectiveLang) };
  }

  const head = args[0];

  if (head === 'lang') return parseLangArgs(args.slice(1), effectiveLang);

  // 本地版本号查询（离线零连接）
  if (head === '-v' || head === '--version' || head === 'version') {
    return parseVersionArgs(args.slice(1), effectiveLang);
  }

  // MCP 原生协议服务与只读配置生成
  if (head === 'mcp') return parseMcpArgs(args.slice(1), effectiveLang);

  // Claude statusLine 宿主/账户目录安装器（离线本地执行，不依赖守护进程）
  if (head === 'claude-statusline') {
    return { kind: 'claude_statusline', args: args.slice(1) };
  }

  // 1B 专用与透传命令族
  if (head === 'send') return parseSendArgs(args.slice(1), effectiveLang);
  if (head === 'read') return parseReadArgs(args.slice(1), effectiveLang);
  if (head === 'schedule') return parseScheduleArgs(args.slice(1), effectiveLang);

  if (head === 'subcli') {
    const rest = args.slice(1);
    if (rest.length === 0 || rest[0] === '-h' || rest[0] === '--help') {
      return { kind: 'help', text: formatCommandHelp('subcli', effectiveLang) };
    }
    if (rest[0] === 'attach') {
      const subRest = rest.slice(1);
      if (subRest[0] === '-h' || subRest[0] === '--help') {
        return { kind: 'help', text: formatCommandHelp('subcli', effectiveLang) };
      }
      const extracted = extractOpsTopFlags(subRest, effectiveLang);
      if (extracted.error) return { kind: 'error', exitCode: 2, message: extracted.error };
      return {
        kind: 'subcli_attach',
        projectRoot: extracted.projectRoot,
        attachArgs: extracted.forwardArgs,
      };
    }
    return buildOpsPlan('subcli', 'subcli', rest, { allowEmpty: false, lang: effectiveLang });
  }

  if (head === 'rotate') return buildOpsPlan('rotate', 'rotate', args.slice(1), { allowEmpty: false, lang: effectiveLang });
  if (head === 'revive') return buildOpsPlan('revive', 'revive', args.slice(1), { allowEmpty: false, lang: effectiveLang });
  if (head === 'seat-env') return buildOpsPlan('seat-env', 'seat-env', args.slice(1), { allowEmpty: true, lang: effectiveLang });

  if (head === 'watchdog') {
    const rest = args.slice(1);
    if (rest.length === 0 || rest[0] === '-h' || rest[0] === '--help') {
      return { kind: 'help', text: formatCommandHelp('watchdog', effectiveLang) };
    }
    const sub = rest[0];
    if (sub === 'start') {
      return buildOpsPlan('watchdog', 'watchdog-start', rest.slice(1), { allowEmpty: true, lang: effectiveLang });
    }
    if (sub === 'stop') {
      return buildOpsPlan('watchdog', 'watchdog-stop', rest.slice(1), { allowEmpty: true, lang: effectiveLang });
    }
    if (sub === 'tick') {
      const subRest = rest.slice(1);
      if (subRest[0] === '-h' || subRest[0] === '--help') {
        return { kind: 'help', text: formatCommandHelp('watchdog', effectiveLang) };
      }
      const hasTickFlag = subRest.includes('--tick');
      return buildOpsPlan('watchdog', 'watchdog', subRest, {
        allowEmpty: true,
        prependArgs: hasTickFlag ? [] : ['--tick'],
        lang: effectiveLang,
      });
    }
    return buildOpsPlan('watchdog', 'watchdog', rest, { allowEmpty: false, lang: effectiveLang });
  }

  // mail 组：mail read 走原生 mail.read，mail list|recall|retry|requeue 走 ops.exec(mail-admin)
  if (head === 'mail') {
    if (args.length === 1 || args[1] === '-h' || args[1] === '--help') {
      return { kind: 'help', text: formatGroupHelp('mail', effectiveLang) };
    }
    const sub = args[1];
    if (sub === 'list' || sub === 'recall' || sub === 'retry' || sub === 'requeue') {
      const subRest = args.slice(2);
      if (subRest[0] === '-h' || subRest[0] === '--help') {
        return { kind: 'help', text: formatCommandHelp(`mail ${sub}`, effectiveLang) };
      }
      return buildOpsPlan(`mail ${sub}`, 'mail-admin', subRest, {
        allowEmpty: true,
        prependArgs: [sub],
        lang: effectiveLang,
      });
    }
    if (sub !== 'read') {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.mailUnknownSub', { sub }) };
    }
  }

  // 1A 原生命令解析（status / resolve / who / hc ls / hc get / mail read）
  let cmdKey = null;
  let rest = [];

  if (head === 'hc' || head === 'mail') {
    if (args.length === 1 || args[1] === '-h' || args[1] === '--help') {
      return { kind: 'help', text: formatGroupHelp(head, effectiveLang) };
    }
    const candidate = `${head} ${args[1]}`;
    if (!COMMAND_SPECS[candidate]) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.groupUnknownSub', { group: head, sub: args[1] }) };
    }
    cmdKey = candidate;
    rest = args.slice(2);
  } else if (COMMAND_SPECS[head]) {
    cmdKey = head;
    rest = args.slice(1);
  } else {
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.unknownCommandTop', { command: head }) };
  }

  const spec = COMMAND_SPECS[cmdKey];
  if (rest.includes('-h') || rest.includes('--help')) {
    return { kind: 'help', text: formatCommandHelp(cmdKey, effectiveLang) };
  }

  const allowed = new Set(spec.options || []);
  const params = {};
  let json = false;
  const positionals = [];

  for (let i = 0; i < rest.length; i += 1) {
    const token = rest[i];
    if (token === '--json') {
      json = true;
      continue;
    }
    if (token === '--all') {
      if (!allowed.has('--all')) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.commandUnsupportedAll', { command: cmdKey }) };
      }
      params.all = true;
      continue;
    }
    if (token === '--project-root' || token.startsWith('--project-root=')) {
      if (!allowed.has('--project-root')) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.commandUnsupportedProjectRoot', { command: cmdKey }) };
      }
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.projectRootMissing') };
      }
      params.projectRoot = resolve(value.trim());
      i = nextIdx;
      continue;
    }
    if (token === '--role' || token.startsWith('--role=')) {
      if (!allowed.has('--role')) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.commandUnsupportedRole', { command: cmdKey }) };
      }
      const { value, nextIdx } = splitFlagToken(token, rest, i);
      if (value === null || !value.trim()) {
        return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.roleMissingValue') };
      }
      params.role = value.trim();
      i = nextIdx;
      continue;
    }
    if (token === '--') {
      positionals.push(...rest.slice(i + 1));
      break;
    }
    if (token.startsWith('-')) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.unknownOption', { token, command: cmdKey }) };
    }
    positionals.push(token);
  }

  if (spec.positional) {
    if (positionals.length === 0) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.missingPositional', { name: spec.positional, usage: spec.usage }) };
    }
    if (positionals.length > 1) {
      return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.extraArgsWithUsage', { args: positionals.slice(1).join(' '), usage: spec.usage }) };
    }
    params[spec.positional] = positionals[0];
  } else if (positionals.length > 0) {
    return { kind: 'error', exitCode: 2, message: tCli(effectiveLang, 'error.extraArgsWithUsage', { args: positionals.join(' '), usage: spec.usage }) };
  }

  return { kind: 'run', cmdKey, method: spec.method, params, json };
}

export function parseCliArgs(argv, opts = {}) {
  let env = process.env;
  let optLang = null;
  if (opts && typeof opts === 'object' && !Array.isArray(opts)) {
    if (opts.env && typeof opts.env === 'object') {
      env = opts.env;
    } else if (
      !('env' in opts) && !('lang' in opts)
      && ('HOME' in opts || 'CODINGHUB_LANG' in opts || 'LANG' in opts
        || 'LC_ALL' in opts || 'LC_MESSAGES' in opts || 'LANGUAGE' in opts || 'XDG_CONFIG_HOME' in opts)
    ) {
      env = opts;
    }
    if (opts.lang !== undefined) optLang = opts.lang;
  }
  const extracted = extractGlobalLangFlag(Array.isArray(argv) ? argv : [], { env, lang: optLang });
  if (extracted.error) {
    const fallbackLang = normalizeCliLang(optLang) || resolveCliLang({ env }).lang;
    return {
      kind: 'error',
      exitCode: 2,
      message: extracted.error,
      lang: fallbackLang,
      flagLang: extracted.flagLang,
      rawLang: extracted.rawLang,
    };
  }
  let lang;
  let langSource;
  let configured;
  if (extracted.flagLang) {
    const resolved = resolveCliLang({ flagLang: extracted.flagLang, env });
    lang = resolved.lang;
    langSource = resolved.source;
    configured = resolved.configured;
  } else if (normalizeCliLang(optLang)) {
    lang = normalizeCliLang(optLang);
    const resolved = resolveCliLang({ flagLang: lang, env });
    langSource = resolved.source;
    configured = resolved.configured;
  } else {
    const resolved = resolveCliLang({ env });
    lang = resolved.lang;
    langSource = resolved.source;
    configured = resolved.configured;
  }
  const result = parseCliArgsWithLang(extracted.argv, lang);
  if (result && typeof result === 'object') {
    result.lang = lang;
    result.flagLang = extracted.flagLang;
    result.langSource = langSource;
    result.configured = configured;
  }
  return result;
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

function resolveRetryDelays(env = process.env) {
  const raw = env.CHUB_CONNECT_RETRIES;
  if (raw === undefined || raw === null || String(raw).trim() === '') {
    return [...DEFAULT_RETRY_DELAYS_MS];
  }
  const n = Number.parseInt(String(raw).trim(), 10);
  if (!Number.isFinite(n) || n <= 0) return [];
  const out = [];
  for (let i = 0; i < n; i += 1) {
    out.push(DEFAULT_RETRY_DELAYS_MS[Math.min(i, DEFAULT_RETRY_DELAYS_MS.length - 1)]);
  }
  return out;
}

function singleUdsRpc(socketPath, reqObj, timeoutMs, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  return new Promise((resolvePromise, rejectPromise) => {
    let settled = false;
    let connected = false;
    let buf = '';
    const sock = net.createConnection({ path: socketPath });

    const done = (err, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      try { sock.destroy(); } catch { /* ignore */ }
      if (err) rejectPromise(err);
      else resolvePromise(value);
    };

    const timer = setTimeout(() => {
      const err = new Error(tCli(effectiveLang, 'rpc.timeout', { timeoutMs }));
      err.code = 'ETIMEDOUT';
      err.phase = connected ? 'rpc' : 'connect';
      done(err);
    }, timeoutMs);

    sock.setEncoding('utf8');
    sock.on('connect', () => {
      connected = true;
      sock.write(`${JSON.stringify(reqObj)}\n`);
    });
    sock.on('data', (chunk) => {
      buf += chunk;
      const nl = buf.indexOf('\n');
      if (nl !== -1) {
        const line = buf.slice(0, nl).trim();
        try {
          done(null, JSON.parse(line));
        } catch (e) {
          const err = new Error(tCli(effectiveLang, 'rpc.badJson', { message: e.message }));
          err.code = 'BAD_RESPONSE';
          err.phase = 'rpc';
          done(err);
        }
      }
    });
    sock.on('end', () => {
      if (settled) return;
      const line = buf.trim();
      if (!line) {
        const err = new Error(tCli(effectiveLang, 'rpc.closedBeforeResponse'));
        err.code = 'ECONNRESET';
        err.phase = 'rpc';
        done(err);
        return;
      }
      try {
        done(null, JSON.parse(line));
      } catch (e) {
        const err = new Error(tCli(effectiveLang, 'rpc.badJson', { message: e.message }));
        err.code = 'BAD_RESPONSE';
        err.phase = 'rpc';
        done(err);
      }
    });
    sock.on('error', (err) => {
      err.phase = connected ? 'rpc' : 'connect';
      done(err);
    });
  });
}

export async function callCoreRpc(socketPath, method, params, { env = process.env, caller = null, timeoutMs = null, lang = null } = {}) {
  const envTimeout = Number.parseInt(String(env.CHUB_RPC_TIMEOUT_MS || ''), 10);
  const resolvedTimeoutMs = Number.isFinite(envTimeout) && envTimeout > 0
    ? envTimeout
    : (Number.isFinite(timeoutMs) && timeoutMs > 0 ? timeoutMs : DEFAULT_RPC_TIMEOUT_MS);
  const retryDelays = resolveRetryDelays(env);
  const effectiveLang = normalizeCliLang(lang)
    || (caller && typeof caller === 'object' ? normalizeCliLang(caller.lang) : null)
    || resolveCliLang({ env }).lang;
  const baseCaller = caller && typeof caller === 'object' && !Array.isArray(caller)
    ? { ...caller }
    : {
      pid: process.pid,
      cwd: process.cwd(),
      hcTermId: env.HC_TERMINAL_ID || null,
      subcliJob: env.CODINGHUB_SUBCLI_JOB || null,
    };
  baseCaller.lang = effectiveLang;
  const reqObj = {
    id: `req-${process.pid}-${Date.now()}`,
    v: 1,
    method,
    params: params ?? {},
    caller: baseCaller,
  };

  let lastErr = null;
  for (let attempt = 0; attempt <= retryDelays.length; attempt += 1) {
    try {
      return await singleUdsRpc(socketPath, reqObj, resolvedTimeoutMs, effectiveLang);
    } catch (err) {
      lastErr = err;
      const retryable = err?.phase === 'connect' && (err.code === 'ENOENT' || err.code === 'ECONNREFUSED');
      if (!retryable || attempt >= retryDelays.length) break;
      await sleep(retryDelays[attempt]);
    }
  }
  throw lastErr;
}

function ensureTrailingNewline(text) {
  if (!text) return '';
  return text.endsWith('\n') ? text : `${text}\n`;
}

function formatScheduleTrigger(trigger) {
  if (!trigger || typeof trigger !== 'object') return '—';
  const pad2 = (n) => String(Number.isFinite(n) ? n : 0).padStart(2, '0');
  const kind = trigger.kind;
  if (kind === 'once_at') {
    return `once_at ${trigger.runAt || '—'}`;
  }
  if (kind === 'once_delay') {
    const mins = Number(trigger.delayMinutes);
    if (Number.isFinite(mins) && mins > 0) {
      const h = Math.floor(mins / 60);
      const m = mins % 60;
      const span = h > 0 ? (m > 0 ? `${h}h${m}m` : `${h}h`) : `${m}m`;
      return `once_delay ${span}`;
    }
    return 'once_delay —';
  }
  if (kind === 'daily') {
    return `daily ${pad2(trigger.hour)}:${pad2(trigger.minute)}`;
  }
  if (kind === 'weekly') {
    const dayNames = ['sun', 'mon', 'tue', 'wed', 'thu', 'fri', 'sat'];
    const days = Array.isArray(trigger.weekdays)
      ? trigger.weekdays.map((d) => dayNames[d] ?? String(d)).join(',')
      : '—';
    return `weekly ${days}@${pad2(trigger.hour)}:${pad2(trigger.minute)}`;
  }
  if (kind === 'monthly') {
    return `monthly ${trigger.dayOfMonth ?? '—'}@${pad2(trigger.hour)}:${pad2(trigger.minute)}`;
  }
  return String(kind || '—');
}

export function formatResultText(cmdKey, result, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  if (cmdKey === 'mail read' || cmdKey === 'send' || cmdKey === 'read') {
    const out = typeof result?.output === 'string' ? result.output : '';
    return ensureTrailingNewline(out);
  }

  if (cmdKey === 'send --next-id') {
    return `${result?.coordId || ''}\n`;
  }

  if (cmdKey === 'lang') {
    const langValue = result?.lang || effectiveLang;
    const lines = [];
    if (result?.updated) {
      lines.push(tCli(effectiveLang, 'lang.updated', { lang: langValue }));
    } else {
      lines.push(tCli(effectiveLang, 'lang.current', {
        lang: langValue,
        source: result?.source || '—',
        configured: result?.configured || 'auto',
      }));
    }
    lines.push(`lang: ${langValue}`);
    lines.push(`source: ${result?.source || '—'}`);
    lines.push(`configured: ${result?.configured || 'auto'}`);
    lines.push(`configPath: ${result?.configPath || '—'}`);
    if (result?.updated) lines.push('updated: true');
    lines.push('');
    return lines.join('\n');
  }

  if (cmdKey === 'status') {
    const h = result?.herdr || {};
    const methods = Array.isArray(result?.methods) ? result.methods.join(', ') : '';
    const lines = [
      `ok: ${Boolean(result?.ok)}`,
      `pid: ${result?.pid ?? '—'}`,
      `socket: ${result?.socketPath || '—'}`,
      `herdr: connected=${Boolean(h.connected)} seq=${h.seq ?? 0} terminals=${h.terminalCount ?? 0} reconnects=${h.reconnects ?? 0}`,
      `methods: ${methods || '—'}`,
    ];
    if (result?.version) lines.push(`version: ${result.version}`);
    if (result?.scriptsDir) lines.push(`scriptsDir: ${result.scriptsDir}`);
    if (result?.protocolVersion !== undefined && result?.protocolVersion !== null) {
      lines.push(`protocolVersion: ${result.protocolVersion}`);
    }
    if (Array.isArray(result?.capabilities)) {
      lines.push(`capabilities: ${result.capabilities.join(', ') || '—'}`);
    }
    if (result?.engines && typeof result.engines === 'object') {
      const engineNames = Object.keys(result.engines);
      lines.push(`engines: ${engineNames.length}${engineNames.length ? ` (${engineNames.join(', ')})` : ''}`);
    }
    lines.push('');
    return lines.join('\n');
  }

  if (cmdKey === 'resolve') {
    const c = result?.caller || {};
    return [
      `projectRoot: ${result?.projectRoot || '—'}`,
      `via: ${result?.via || '—'}`,
      `role: ${c.role || '—'}`,
      `name: ${c.name || '—'}`,
      `position: ${c.position || '—'}`,
      `hcTerm: ${c.hcTerm || '—'}`,
      `inHc: ${Boolean(c.inHc)}`,
      `unmapped: ${Boolean(c.unmapped)}`,
      '',
    ].join('\n');
  }

  if (cmdKey === 'who') {
    const lines = [];
    lines.push(`mode: ${result?.mode ?? 'M'}`);
    lines.push(tCli(effectiveLang, 'result.who.header'));
    const live = result?.liveByTerm && typeof result.liveByTerm === 'object' ? result.liveByTerm : {};
    const cell = (v) => String(v ?? '').replace(/[\t\r\n]+/g, ' ').trim() || '—';
    for (const m of Array.isArray(result?.members) ? result.members : []) {
      const name = m.name || m.role || '—';
      const position = m.position || m.role || '—';
      const term = m.hcTerm || '—';
      const liveInfo = m.hcTerm ? live[m.hcTerm] : null;
      const eff = liveInfo?.effectiveState || '—';
      // 阶段 138（T585 / I-297）：末尾追加模型/等级/读取时间三列（原有列顺序不变；无数据显 —）。
      const runtime = m.runtime && typeof m.runtime === 'object' ? m.runtime : null;
      lines.push(`${name}\t${position}\t${m.engine || '—'}\t${term}\t${m.nativeId || '—'}\t${m.status || '—'}\t${eff}\t${cell(runtime?.model)}\t${cell(runtime?.effort)}\t${cell(runtime?.readAt)}`);
    }
    return `${lines.join('\n')}\n`;
  }

  if (cmdKey === 'hc ls') {
    const terms = Array.isArray(result?.terminals) ? result.terminals : [];
    if (terms.length === 0) return `${tCli(effectiveLang, 'result.hcLs.empty')}\n`;
    const lines = [tCli(effectiveLang, 'result.hcLs.header')];
    for (const t of terms) {
      lines.push(`${t.address || '—'}\t${t.name || '—'}\t${t.state || '—'}\t${t.effectiveState || '—'}\t${t.pid ?? '—'}\t${t.cwd || '—'}`);
    }
    return `${lines.join('\n')}\n`;
  }

  if (cmdKey === 'hc get') {
    const t = result?.terminal || {};
    return [
      `address: ${t.address || '—'}`,
      `name: ${t.name || '—'}`,
      `state: ${t.state || '—'}`,
      `effectiveState: ${t.effectiveState || '—'}`,
      `pid: ${t.pid ?? '—'}`,
      `fgPid: ${t.fgPid ?? '—'}`,
      `cwd: ${t.cwd || '—'}`,
      `status: ${t.status?.state || '—'}`,
      '',
    ].join('\n');
  }

  if (cmdKey === 'schedule list') {
    const tasks = Array.isArray(result?.tasks) ? result.tasks : (Array.isArray(result) ? result : []);
    if (tasks.length === 0) return `${tCli(effectiveLang, 'result.scheduleList.empty')}\n`;
    const lines = [tCli(effectiveLang, 'result.scheduleList.header')];
    for (const t of tasks) {
      const id = t?.id || '—';
      const status = t?.enabled === false ? tCli(effectiveLang, 'result.scheduleList.disabled') : tCli(effectiveLang, 'result.scheduleList.enabled');
      const name = String(t?.name || '—').replace(/[\t\r\n]+/g, ' ');
      const to = t?.to || '—';
      const rule = formatScheduleTrigger(t?.trigger);
      const nextRunAt = t?.nextRunAt || '—';
      const lastStatus = t?.lastStatus || (t?.lastError ? tCli(effectiveLang, 'result.scheduleList.failed', { error: t.lastError }) : '—');
      lines.push(`${id}\t${status}\t${name}\t${to}\t${rule}\t${nextRunAt}\t${lastStatus}`);
    }
    return `${lines.join('\n')}\n`;
  }

  if (cmdKey === 'schedule add') {
    const t = (result?.task && typeof result.task === 'object') ? result.task : (result || {});
    return [
      `id: ${t.id || '—'}`,
      `name: ${t.name || '—'}`,
      `to: ${t.to || '—'}`,
      `enabled: ${t.enabled === false ? 'false' : 'true'}`,
      `trigger: ${formatScheduleTrigger(t.trigger)}`,
      `nextRunAt: ${t.nextRunAt || '—'}`,
      '',
    ].join('\n');
  }

  if (cmdKey === 'schedule enable' || cmdKey === 'schedule disable') {
    const t = (result?.task && typeof result.task === 'object') ? result.task : (result || {});
    const enabled = typeof t.enabled === 'boolean' ? t.enabled : (cmdKey === 'schedule enable');
    return [
      `id: ${t.id || result?.id || '—'}`,
      `enabled: ${enabled}`,
      `nextRunAt: ${t.nextRunAt || result?.nextRunAt || '—'}`,
      '',
    ].join('\n');
  }

  if (cmdKey === 'schedule run') {
    const t = (result?.task && typeof result.task === 'object') ? result.task : {};
    const id = result?.id || t.id || '—';
    const ok = result?.ok !== undefined ? Boolean(result.ok) : !result?.error;
    const mailId = result?.mailId || result?.mail?.id || t.lastMailId || null;
    const errMsg = result?.error || t.lastError || null;
    const lines = [
      `ok: ${ok}`,
      `id: ${id}`,
    ];
    if (mailId) lines.push(`mailId: ${mailId}`);
    if (errMsg) lines.push(`error: ${errMsg}`);
    if (t.nextRunAt || result?.nextRunAt) lines.push(`nextRunAt: ${t.nextRunAt || result?.nextRunAt}`);
    lines.push('');
    return lines.join('\n');
  }

  if (cmdKey === 'schedule delete') {
    const id = result?.id || result?.deletedId || result?.task?.id || '—';
    const deleted = result?.deleted !== undefined ? Boolean(result.deleted) : true;
    return [
      `deleted: ${deleted}`,
      `id: ${id}`,
      '',
    ].join('\n');
  }

  return `${JSON.stringify(result, null, 2)}\n`;
}

export function reportRpcFailure(resp, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  const errObj = resp?.error || {};
  const errCode = typeof errObj.code === 'string' ? errObj.code : 'INTERNAL_ERROR';
  const exitCode = Number.isInteger(errObj.exitCode) ? errObj.exitCode : (ERROR_EXIT_MAP[errCode] ?? 1);
  let msg = errObj.message || tCli(effectiveLang, 'error.rpcFailureFallback', { code: errCode });
  const zhForbiddenPrefix = tCli('zh', 'error.subcliForbiddenPrefix', { message: '' }).replace(/[：:]\s*$/, '').trim();
  if (
    errCode === 'SUBCLI_FORBIDDEN'
    && !msg.includes(zhForbiddenPrefix)
    && !msg.includes('Forbidden inside a subcli job')
  ) {
    msg = tCli(effectiveLang, 'error.subcliForbiddenPrefix', { message: msg });
  }
  process.stderr.write(`codinghub: [${errCode}] ${msg}\n`);
  return exitCode;
}

function runLocalSubcliAttach(scriptsDir, projectRoot, attachArgs, env, lang = 'en') {
  const effectiveLang = effectiveCliLang(lang);
  return new Promise((resolveExit) => {
    const scriptPath = join(scriptsDir, 'subcli.mjs');
    const childArgs = [scriptPath, 'attach', ...attachArgs, '--project-root', projectRoot];
    const child = spawn(process.execPath, childArgs, {
      stdio: 'inherit',
      env: { ...env, CODINGHUB_PROJECT_ROOT: projectRoot, CODINGHUB_LANG: effectiveLang },
    });
    child.on('error', (err) => {
      process.stderr.write(`codinghub: ${tCli(effectiveLang, 'run.subcliAttachStartFailed', { message: err?.message || String(err) })}\n`);
      resolveExit(1);
    });
    child.on('close', (code, signal) => {
      if (typeof code === 'number') resolveExit(code);
      else resolveExit(signal ? 1 : 0);
    });
  });
}

export async function runCli(argv = process.argv.slice(2), env = process.env) {
  const parsed = parseCliArgs(argv, { env });
  const effectiveLang = effectiveCliLang(
    parsed.lang || parsed.flagLang || resolveCliLang({ env }).lang,
  );
  if (parsed.kind === 'help') {
    process.stdout.write(parsed.text);
    return 0;
  }
  if (parsed.kind === 'version') {
    const version = readCliVersion();
    if (parsed.json) {
      process.stdout.write(`${JSON.stringify({ name: 'codinghub', version }, null, 2)}\n`);
    } else {
      process.stdout.write(`codinghub v${version}\n`);
    }
    return 0;
  }
  if (parsed.kind === 'error') {
    process.stderr.write(`codinghub: ${parsed.message}\n`);
    return parsed.exitCode;
  }

  if (parsed.kind === 'lang') {
    const configPath = resolveCliConfigPath(env);
    if (parsed.action === 'set' || parsed.pref) {
      try {
        writeCliLangConfig(parsed.pref, env);
      } catch (err) {
        process.stderr.write(`codinghub: ${err?.message || String(err)}\n`);
        return 2;
      }
      const resolved = resolveCliLang({ flagLang: parsed.flagLang ?? null, env });
      if (parsed.json) {
        process.stdout.write(`${JSON.stringify({
          ok: true,
          updated: true,
          lang: resolved.lang,
          source: resolved.source,
          configured: resolved.configured,
          configPath,
        }, null, 2)}\n`);
      } else {
        process.stdout.write(formatResultText('lang', {
          updated: true,
          lang: resolved.lang,
          source: resolved.source,
          configured: resolved.configured,
          configPath,
        }, resolved.lang));
      }
      return 0;
    }
    const resolved = resolveCliLang({ flagLang: parsed.flagLang ?? null, env });
    if (parsed.json) {
      process.stdout.write(`${JSON.stringify({
        ok: true,
        lang: resolved.lang,
        source: resolved.source,
        configured: resolved.configured,
        configPath,
      }, null, 2)}\n`);
    } else {
      process.stdout.write(formatResultText('lang', {
        lang: resolved.lang,
        source: resolved.source,
        configured: resolved.configured,
        configPath,
      }, resolved.lang));
    }
    return 0;
  }

  if (parsed.kind === 'mcp_config') {
    const { renderMcpConfigSnippet } = await import('./mcp-server.mjs');
    let res;
    try {
      res = renderMcpConfigSnippet({
        engine: parsed.engine,
        command: parsed.command,
        role: parsed.role,
      });
    } catch (err) {
      process.stderr.write(`codinghub: ${err?.message || String(err)}\n`);
      return 2;
    }
    if (parsed.json) {
      process.stdout.write(`${JSON.stringify(res, null, 2)}\n`);
    } else {
      const body = ensureTrailingNewline(String(res?.content ?? ''));
      process.stdout.write(`${tCli(effectiveLang, 'run.mcpConfigPath', { path: res?.configPathHint || '' })}\n${body}`);
    }
    return 0;
  }

  if (parsed.kind === 'mcp_serve') {
    const { runMcpStdioServer } = await import('./mcp-server.mjs');
    return await runMcpStdioServer({
      env: { ...env, CODINGHUB_LANG: effectiveLang },
      cwd: process.cwd(),
      roleOverride: parsed.role ?? null,
    });
  }

  if (parsed.kind === 'claude_statusline') {
    const { runClaudeStatuslineCli } = await import('../core/l2/claude-statusline.mjs');
    return runClaudeStatuslineCli(parsed.args, env);
  }

  if (parsed.kind === 'subcli_attach') {
    if (String(env.CODINGHUB_SUBCLI_JOB ?? '').trim()) {
      process.stderr.write(`codinghub: ${tCli(effectiveLang, 'run.subcliAttachForbidden')}\n`);
      return 2;
    }
    const sockPath = resolveCoreSocketPath(env);
    if (!sockPath) {
      process.stderr.write(`codinghub: ${tCli(effectiveLang, 'run.testIsolation')}\n`);
      return 3;
    }
    let healthResp;
    let resolveResp;
    try {
      healthResp = await callCoreRpc(sockPath, 'core.health', {}, { env, lang: effectiveLang });
      if (!healthResp || healthResp.ok !== true) return reportRpcFailure(healthResp, effectiveLang);
      resolveResp = await callCoreRpc(sockPath, 'project.resolve', { projectRoot: parsed.projectRoot ?? null }, { env, lang: effectiveLang });
      if (!resolveResp || resolveResp.ok !== true) return reportRpcFailure(resolveResp, effectiveLang);
    } catch (err) {
      const code = err?.code || 'ERR';
      process.stderr.write(
        `codinghub: ${tCli(effectiveLang, 'run.connectCoreFailed', { socket: sockPath, code, message: err?.message || String(err) })}\n`
      );
      return 3;
    }
    const scriptsDir = String(healthResp.result?.scriptsDir ?? '').trim();
    const resolvedRoot = String(resolveResp.result?.projectRoot ?? '').trim();
    if (!scriptsDir) {
      process.stderr.write(`codinghub: ${tCli(effectiveLang, 'run.subcliAttachNoScriptsDir')}\n`);
      return 3;
    }
    if (!resolvedRoot) {
      process.stderr.write(`codinghub: ${tCli(effectiveLang, 'run.subcliAttachNoProjectRoot')}\n`);
      return 3;
    }
    return await runLocalSubcliAttach(scriptsDir, resolvedRoot, parsed.attachArgs, env, effectiveLang);
  }

  const sockPath = resolveCoreSocketPath(env);
  if (!sockPath) {
    process.stderr.write(`codinghub: ${tCli(effectiveLang, 'run.testIsolation')}\n`);
    return 3;
  }

  let resp;
  try {
    resp = await callCoreRpc(sockPath, parsed.method, parsed.params, {
      env,
      timeoutMs: parsed.rpcTimeoutMs ?? null,
      lang: effectiveLang,
    });
  } catch (err) {
    const code = err?.code || 'ERR';
    process.stderr.write(
      `codinghub: ${tCli(effectiveLang, 'run.connectCoreFailed', { socket: sockPath, code, message: err?.message || String(err) })}\n`
    );
    return 3;
  }

  if (!resp || resp.ok !== true) {
    return reportRpcFailure(resp, effectiveLang);
  }

  if (parsed.method === 'ops.exec') {
    const out = typeof resp.result?.stdout === 'string' ? resp.result.stdout : '';
    const errOut = typeof resp.result?.stderr === 'string' ? resp.result.stderr : '';
    if (out) process.stdout.write(out);
    if (errOut) process.stderr.write(errOut);
    return Number.isInteger(resp.result?.exitCode) ? resp.result.exitCode : 0;
  }

  if (parsed.json) {
    process.stdout.write(`${JSON.stringify(resp.result, null, 2)}\n`);
  } else {
    process.stdout.write(formatResultText(parsed.cmdKey, resp.result, effectiveLang));
  }
  return 0;
}

const IS_MAIN = (() => {
  if (!process.argv[1]) return false;
  const selfPath = fileURLToPath(import.meta.url);
  try {
    return realpathSync(process.argv[1]) === realpathSync(selfPath);
  } catch {
    return resolve(process.argv[1]) === selfPath;
  }
})();
if (IS_MAIN) {
  runCli(process.argv.slice(2), process.env)
    .then((code) => { process.exit(code); })
    .catch((err) => {
      let fallbackLang = 'en';
      try {
        const extracted = extractGlobalLangFlag(process.argv.slice(2), { env: process.env });
        fallbackLang = extracted.flagLang || resolveCliLang({ env: process.env }).lang;
      } catch { /* keep default */ }
      process.stderr.write(`codinghub: ${tCli(fallbackLang, 'run.uncaught', { message: err?.message || String(err) })}\n`);
      process.exit(1);
    });
}
