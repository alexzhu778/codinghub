// 阶段 120（I-240）：全局 CLI 与协作脚本四层优先级双语只读解析模块。
// 零外部依赖（仅 node:*），零同步子进程，与 cli/chub.mjs 保持 100% 同口径：
//   1. 单次命令行参数 --lang / --language
//   2. 环境变量 CODINGHUB_LANG（非空且非 auto）
//   3. 用户持久化配置 ${XDG_CONFIG_HOME:-$HOME/.config}/codinghub/cli.json（非 auto）
//   4. 系统 POSIX Locale（LC_ALL → LC_MESSAGES → LANG → LANGUAGE，zh* → zh，其余/空回退 en）

import { existsSync, readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';

/** 将任意语言标识归一化为 'zh' | 'en' | null。 */
export function normalizeCliLang(raw) {
  if (typeof raw !== 'string') return null;
  const s = raw.trim().toLowerCase();
  if (!s) return null;
  if (/^zh(?:[-_.]|$)/.test(s)) return 'zh';
  if (/^(?:en|c|posix)(?:[-_.]|$)/.test(s)) return 'en';
  return null;
}

/** 归一化持久化偏好：'auto' | 'zh' | 'en' | null。 */
export function normalizeCliLangPreference(raw) {
  if (typeof raw !== 'string') return null;
  const s = raw.trim().toLowerCase();
  if (s === 'auto') return 'auto';
  return normalizeCliLang(s);
}

/** 计算 CLI 语言配置文件路径：${XDG_CONFIG_HOME:-$HOME/.config}/codinghub/cli.json。 */
export function resolveCliConfigPath(env = process.env) {
  const xdg = typeof env?.XDG_CONFIG_HOME === 'string' && env.XDG_CONFIG_HOME.trim()
    ? env.XDG_CONFIG_HOME.trim()
    : join(
        typeof env?.HOME === 'string' && env.HOME.trim() ? env.HOME.trim() : homedir(),
        '.config',
      );
  return join(xdg, 'codinghub', 'cli.json');
}

/** 只读读取持久化语言配置（缺失或 JSON 损坏一律安全回退 'auto'）。 */
export function readCliLangConfig(env = process.env) {
  const cfgPath = resolveCliConfigPath(env);
  if (!existsSync(cfgPath)) return 'auto';
  try {
    const parsed = JSON.parse(readFileSync(cfgPath, 'utf8'));
    return normalizeCliLangPreference(parsed?.lang) || 'auto';
  } catch {
    return 'auto';
  }
}

function resolvePosixLocale(env) {
  if (!env || typeof env !== 'object') return null;
  for (const key of ['LC_ALL', 'LC_MESSAGES', 'LANG', 'LANGUAGE']) {
    const raw = typeof env[key] === 'string' ? env[key].trim() : '';
    if (!raw) continue;
    if (key === 'LANGUAGE') {
      for (const part of raw.split(':')) {
        const lang = normalizeCliLang(part);
        if (lang) return lang;
      }
      continue;
    }
    const lang = normalizeCliLang(raw);
    if (lang) return lang;
  }
  return null;
}

/**
 * 四层优先级解析当前生效语言：
 * 返回 `{ lang: 'zh' | 'en', source: 'flag' | 'env_codinghub' | 'config' | 'env_locale' | 'default', configured: 'zh' | 'en' | 'auto' }`。
 */
export function resolveCliLang({ flagLang = null, env = process.env, configLang = undefined } = {}) {
  const configured = configLang !== undefined
    ? (normalizeCliLangPreference(configLang) || 'auto')
    : readCliLangConfig(env);

  // Layer 1: --lang / --language
  const fromFlag = normalizeCliLang(flagLang);
  if (fromFlag) {
    return { lang: fromFlag, source: 'flag', configured };
  }

  // Layer 2: CODINGHUB_LANG（设为 auto 时落入下层）
  const envRaw = typeof env?.CODINGHUB_LANG === 'string' ? env.CODINGHUB_LANG.trim() : '';
  if (envRaw && envRaw.toLowerCase() !== 'auto') {
    const fromEnv = normalizeCliLang(envRaw);
    if (fromEnv) {
      return { lang: fromEnv, source: 'env_codinghub', configured };
    }
  }

  // Layer 3: cli.json（显式 zh / en 优先于系统通用 LANG）
  if (configured === 'zh' || configured === 'en') {
    return { lang: configured, source: 'config', configured };
  }

  // Layer 4: POSIX Locale（LC_ALL → LC_MESSAGES → LANG → LANGUAGE）
  const fromLocale = resolvePosixLocale(env);
  if (fromLocale) {
    return { lang: fromLocale, source: 'env_locale', configured };
  }

  // Default fallback: English
  return { lang: 'en', source: 'default', configured };
}

/** 轻量双语直选：lang === 'en' 返回英文，其余返回中文。 */
export function pickLang(lang, zhText, enText) {
  return lang === 'en' ? String(enText ?? '') : String(zhText ?? '');
}

/** 轻量双语模板插值：替换 `{var}` 占位符。 */
export function formatLang(lang, zhTpl, enTpl, vars = {}) {
  const tpl = pickLang(lang, zhTpl, enTpl);
  if (!vars || typeof vars !== 'object') return tpl;
  return tpl.replace(/\{(\w+)\}/g, (match, name) => (
    Object.prototype.hasOwnProperty.call(vars, name) ? String(vars[name]) : match
  ));
}
