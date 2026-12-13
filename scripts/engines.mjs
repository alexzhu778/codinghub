// 双分类引擎注册表读取与通用原语（T027 / R9）
// 统一由 initializer（sessions/render/scaffold）与 scripts（revive/watchdog）消费：
//   - herdrNative：由 hc 原生识别 `agent` 与 OSC 7501 状态（claude / codex / agy …）
//   - customShell：运行在 shell 终端内的 CLI，按 matchArgv / screenRules / sessionStore 通用识别

import { createHash } from 'node:crypto';
import { chmodSync, closeSync, existsSync, fstatSync, lstatSync, mkdirSync, openSync, readFileSync, readSync, readdirSync, readlinkSync, realpathSync, renameSync, rmSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { homedir, userInfo } from 'node:os';
import { basename, dirname, join, resolve, sep } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { stripAnsi } from './hc.mjs';
import { resolvePiNetworkExtension, resolveSubcliPolicy } from './subcli/policy.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));
const REGISTRY_PATH = join(HERE, 'engines.json');
const require = createRequire(import.meta.url);
const FALLBACK_SESSION_FLAGS = ['--conversation', '--resume', '--session', '--session-id', '-S', '-r', '-s'];

let _cached = null;
let _cachedPath = null;
let _cachedStamp = null;
let _sqliteMod = null;

export function resetEnginesCache() {
  _cached = null;
  _cachedPath = null;
  _cachedStamp = null;
}

function resolveRegistryPath() {
  const c1 = typeof process.env.CODINGHUB_ENGINES_JSON === 'string' ? process.env.CODINGHUB_ENGINES_JSON.trim() : '';
  if (c1) return c1;
  const c2 = typeof process.env.AGENT_PANEL_ENGINES_JSON === 'string' ? process.env.AGENT_PANEL_ENGINES_JSON.trim() : '';
  if (c2) return c2;
  return REGISTRY_PATH;
}

function getSqlite() {
  if (!_sqliteMod) _sqliteMod = require('node:sqlite'); // 懒加载：非 SQLite 引擎零 ExperimentalWarning 噪音
  return _sqliteMod;
}

export function expandTilde(p) {
  if (!p) return p;
  if (p === '~') return homedir();
  return p.startsWith('~/') ? join(homedir(), p.slice(2)) : p;
}

/** I-111 候选去重小助手：保持首现顺序去重（接受任意可迭代表）。 */
function dedupePaths(list) {
  const seen = new Set();
  const out = [];
  for (const p of list) {
    if (typeof p !== 'string' || !p || seen.has(p)) continue;
    seen.add(p);
    out.push(p);
  }
  return out;
}

/**
 * I-111（G-020）：解析候选 HOME 目录列表——按序去重返回
 * [readProcEnvVar(pid,'HOME',procRoot), home, os.userInfo().homedir, os.homedir()] 中非空的绝对路径；
 * 永不抛错。根因：会话新生手术进程继承旧会话的隔离账号 HOME，而新引擎会话写在真实用户 HOME 的注册表；
 * 各 sessionStore 反查必须把注册表路径在全部候选 HOME 下展开（/proc environ HOME 最优先，
 * passwd homedir 与 os.homedir 兑底）。
 */
export function resolveHomeCandidates({ pid = null, procRoot = '/proc', home = null } = {}) {
  const out = [];
  const push = (p) => {
    if (typeof p !== 'string') return;
    const t = p.trim();
    if (!t || !t.startsWith('/')) return; // 只收非空绝对路径
    out.push(t);
  };
  push(readProcEnvVar(pid, 'HOME', procRoot || '/proc'));
  push(home);
  try { push(userInfo().homedir); } catch { /* 无 passwd 条目等 */ }
  try { push(homedir()); } catch { /* ignore */ }
  return dedupePaths(out);
}

/**
 * I-111（G-020）：路径 p 在每个候选 HOME 下展开——`~`/`~/…` 逐候选替换，非 `~` 路径原样；
 * 再对每个已存在的路径追加其 realpathSync 规范形（隔离 HOME 的软链目录场景，/proc fd readlink
 * 是真实路径，前缀匹配必须同时含软链形与真实形）；按序去重；永不抛错。
 */
export function expandTildeCandidates(p, homes) {
  const s = String(p ?? '');
  const list = Array.isArray(homes) ? homes.filter((h) => typeof h === 'string' && h) : [];
  const expansions = [];
  if (s === '~') expansions.push(...list);
  else if (s.startsWith('~/')) expansions.push(...list.map((h) => join(h, s.slice(2))));
  else if (s) expansions.push(s);
  const withReal = [...expansions];
  for (const x of expansions) {
    try { withReal.push(realpathSync(x)); } catch { /* 不存在/无权：跳过 realpath 形 */ }
  }
  return dedupePaths(withReal);
}

/** I-111 诊断：反查未命中 how 附「已尝试：<目录列表>」（整体 ≤ 400 字符；只列目录路径，绝不含文件内容）。 */
function appendTriedDirs(how, dirs) {
  const list = dedupePaths((Array.isArray(dirs) ? dirs : []).map((d) => String(d ?? '')).filter(Boolean));
  if (!list.length) return String(how ?? '');
  const prefix = `${how}（已尝试：`;
  let joined = '';
  for (let i = 0; i < list.length; i++) {
    const piece = `${joined ? '、' : ''}${list[i]}`;
    if (prefix.length + joined.length + piece.length + 1 > 400) {
      joined += '…';
      break;
    }
    joined += piece;
  }
  return `${prefix}${joined}）`;
}

function safeIdent(name) {
  if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(String(name ?? ''))) {
    throw new Error(`非法 SQL 标识符: ${name}`);
  }
  return `"${name}"`;
}

function expandCmdTemplateTokens(tpl, binary, faFlags) {
  if (typeof tpl !== 'string' || !tpl.trim()) return null;
  const out = [];
  for (const tok of tpl.trim().split(/\s+/).filter(Boolean)) {
    if (tok === '{binary}') {
      out.push(binary);
    } else if (tok === '{fullAccessFlags}') {
      out.push(...faFlags);
    } else if (tok.includes('{binary}') || tok.includes('{fullAccessFlags}')) {
      const replaced = tok
        .replace(/\{binary\}/g, binary)
        .replace(/\{fullAccessFlags\}/g, faFlags.join(' '));
      for (const part of replaced.split(/\s+/).filter(Boolean)) out.push(part);
    } else {
      out.push(tok);
    }
  }
  return out;
}

function normalizeSessionArgSpec(rawSpec, resumeStdToks) {
  if (rawSpec && typeof rawSpec === 'object') {
    if (rawSpec.kind === 'subcommand') {
      return {
        kind: 'subcommand',
        word: typeof rawSpec.word === 'string' && rawSpec.word.trim() ? rawSpec.word.trim() : 'resume',
        valueFlags: Array.isArray(rawSpec.valueFlags)
          ? rawSpec.valueFlags.filter((f) => typeof f === 'string' && f.trim()).map((f) => f.trim())
          : [],
      };
    }
    if (rawSpec.kind === 'flag' || typeof rawSpec.flag === 'string') {
      const flag = typeof rawSpec.flag === 'string' && rawSpec.flag.trim() ? rawSpec.flag.trim() : null;
      if (!flag) return null;
      const aliases = Array.isArray(rawSpec.aliases)
        ? rawSpec.aliases.filter((a) => typeof a === 'string' && a.trim()).map((a) => a.trim())
        : [];
      return { kind: 'flag', flag, aliases };
    }
  }
  if (Array.isArray(resumeStdToks)) {
    const idIdx = resumeStdToks.findIndex((t) => t.includes('{id}'));
    if (idIdx >= 1) {
      const prev = resumeStdToks[idIdx - 1];
      if (prev.startsWith('-')) return { kind: 'flag', flag: prev, aliases: [] };
      return { kind: 'subcommand', word: prev, valueFlags: [] };
    }
  }
  return null;
}

function stripPlaceholderSessionTokens(toks, sessionArgSpec) {
  const flags = sessionArgSpec?.kind === 'flag'
    ? [sessionArgSpec.flag, ...(sessionArgSpec.aliases || [])].filter(Boolean)
    : [];
  const subWord = sessionArgSpec?.kind === 'subcommand' ? (sessionArgSpec.word || 'resume') : null;
  const out = [];
  for (let i = 0; i < toks.length; i++) {
    const tok = toks[i];
    if (tok.includes('{id}')) continue;
    if (subWord && tok === subWord) continue;
    const hit = flags.find((f) => tok === f || tok.startsWith(`${f}=`));
    if (hit) {
      if (tok === hit && i + 1 < toks.length && toks[i + 1].includes('{id}')) i++;
      continue;
    }
    out.push(tok);
  }
  return out;
}

function diffFlagTokens(stdToks, faToks) {
  const counts = new Map();
  for (const t of stdToks) counts.set(t, (counts.get(t) || 0) + 1);
  const diff = [];
  for (const t of faToks) {
    const c = counts.get(t) || 0;
    if (c > 0) counts.set(t, c - 1);
    else diff.push(t);
  }
  return diff;
}

function inferBinary(id, spec) {
  if (typeof spec.binary === 'string' && spec.binary.trim()) return spec.binary.trim();
  for (const cand of [spec.launchCmd?.standard, spec.resumeCmd?.standard, spec.launchCmd?.fullAccess, spec.resumeCmd?.fullAccess]) {
    if (typeof cand === 'string' && cand.trim()) {
      const first = cand.trim().split(/\s+/)[0];
      if (first && !first.startsWith('{')) return first;
    }
  }
  return id;
}

export function loadEngines() {
  const regPath = resolveRegistryPath();
  let stamp = null;
  try {
    const st = statSync(regPath);
    stamp = `${st.mtimeMs}:${st.size}`;
  } catch {
    stamp = null;
  }
  if (_cached && _cachedPath === regPath && _cachedStamp === stamp) return _cached;
  const raw = JSON.parse(readFileSync(regPath, 'utf8'));
  const engines = raw.engines || {};
  const byHcAgent = new Map();
  const compiled = {};
  for (const [id, spec] of Object.entries(engines)) {
    const binary = inferBinary(id, spec);
    const hasExplicitFa = Array.isArray(spec.fullAccessFlags);
    let faFlags = hasExplicitFa
      ? spec.fullAccessFlags.filter((x) => typeof x === 'string' && x.trim()).map((x) => x.trim())
      : [];
    const resumeStdToks = expandCmdTemplateTokens(spec.resumeCmd?.standard, binary, faFlags);
    const resumeFaToks = expandCmdTemplateTokens(spec.resumeCmd?.fullAccess, binary, faFlags);
    const sessionArg = normalizeSessionArgSpec(spec.sessionArg, resumeStdToks);
    const rawLaunchStdToks = expandCmdTemplateTokens(spec.launchCmd?.standard, binary, faFlags);
    const rawLaunchFaToks = expandCmdTemplateTokens(spec.launchCmd?.fullAccess, binary, faFlags);
    const launchStdToks = rawLaunchStdToks ?? (resumeStdToks ? stripPlaceholderSessionTokens(resumeStdToks, sessionArg) : [binary]);
    const launchFaToks = rawLaunchFaToks ?? (resumeFaToks ? stripPlaceholderSessionTokens(resumeFaToks, sessionArg) : [binary, ...faFlags]);
    if (!hasExplicitFa) {
      faFlags = diffFlagTokens(launchStdToks, launchFaToks);
    }
    const launchCmd = {
      standard: (launchStdToks.length ? launchStdToks : [binary]).join(' '),
      fullAccess: (launchFaToks.length ? launchFaToks : (faFlags.length ? [binary, ...faFlags] : [binary])).join(' '),
    };
    const resumeCmd = (resumeStdToks || resumeFaToks)
      ? {
          ...(resumeStdToks ? { standard: resumeStdToks.join(' ') } : {}),
          ...(resumeFaToks ? { fullAccess: resumeFaToks.join(' ') } : {}),
        }
      : null;

    const argvRe = spec.matchArgv ? new RegExp(spec.matchArgv) : null;
    const argvIdRe = spec.argvIdRegex ? new RegExp(spec.argvIdRegex) : null;
    const screenRules = spec.screenRules
      ? {
          tailLines: Number(spec.screenRules.tailLines) || 35,
          blocked: (spec.screenRules.blocked || []).map((p) => new RegExp(p, 'i')),
          working: (spec.screenRules.working || []).map((p) => new RegExp(p, 'i')),
          idle: (spec.screenRules.idle || []).map((p) => new RegExp(p)),
        }
      : null;
    // 084 D4（I-158 查）：半死屏幕规则。tailLines 默认 30；patterns 统一按不区分大小写编译，
    // rawPatterns 保留配置原文供账本摘要与去重键使用。未配置的引擎编译为空规则（零额外开销）。
    const rawHalfDead = spec.halfDeadRules ?? null;
    const rawHalfDeadPatterns = Array.isArray(rawHalfDead?.patterns)
      ? rawHalfDead.patterns.filter((p) => typeof p === 'string' && p.trim())
      : [];
    const halfDeadRules = {
      tailLines: Number(rawHalfDead?.tailLines) || 30,
      patterns: rawHalfDeadPatterns.map((p) => new RegExp(p, 'i')),
      rawPatterns: [...rawHalfDeadPatterns],
    };
    compiled[id] = {
      id,
      ...spec,
      paneLauncher: typeof spec.paneLauncher === 'string' && spec.paneLauncher.trim() ? spec.paneLauncher.trim() : null,
      binary,
      fullAccessFlags: faFlags,
      sessionArg,
      launchCmd,
      resumeCmd,
      argvRe,
      argvIdRe,
      screenRules,
      halfDeadRules,
    };
    if (spec.kind === 'herdrNative' && spec.hcAgent) {
      byHcAgent.set(spec.hcAgent, id);
      for (const alias of Array.isArray(spec.hcAgentAliases) ? spec.hcAgentAliases : []) {
        if (alias && !byHcAgent.has(alias)) byHcAgent.set(alias, id); // hcAgentAliases：别名（如 kimi → kimi-code）同指一引擎
      }
    }
  }
  _cached = { engines: compiled, byHcAgent };
  _cachedPath = regPath;
  _cachedStamp = stamp;
  return _cached;
}

export function getEngineSpec(engine) {
  if (!engine) return null;
  return loadEngines().engines[engine] ?? null;
}

/**
 * 阶段 092 S5：读取某引擎的 `[engine.rotate]` 活参数（由 TOML → engines.json 1:1 搬入）。
 * 未配置返回 null；调用方据此决定 /new 路径、新 id 读取方式与合法档位集合。
 */
export function getRotateSpec(engine) {
  return getEngineSpec(engine)?.rotate ?? null;
}

/**
 * 阶段 092 S5：校验档位是否在该引擎 `rotate.allowedEfforts` 允许集合内（大小写归一为小写）。
 * 合法返回归一档位；非法/空/无 rotate.allowedEfforts 一律返回 null
 * （绝不向 CLI 传非法档位引发静默回落）。
 */
export function validateEngineEffort(engine, effort) {
  const raw = typeof effort === 'string' ? effort.trim().toLowerCase() : '';
  if (!raw) return null;
  const allowed = getRotateSpec(engine)?.allowedEfforts;
  if (!Array.isArray(allowed) || allowed.length === 0) return null;
  const hit = allowed.some((item) => typeof item === 'string' && item.trim().toLowerCase() === raw);
  return hit ? raw : null;
}

const EMPTY_HALF_DEAD_RULES = Object.freeze({ tailLines: 30, patterns: [], rawPatterns: [] });

/**
 * 084 D4（I-158 查）：返回引擎的半死屏幕规则只读快照 { tailLines, patterns, rawPatterns }。
 * 未配置或未知引擎一律返回空规则（tailLines=30、空数组），调用方可据此零开销跳过读屏。
 * 返回新数组，调用方修改不影响注册表缓存。
 */
export function getHalfDeadRules(engineId) {
  const rules = getEngineSpec(engineId)?.halfDeadRules;
  if (!rules) return { ...EMPTY_HALF_DEAD_RULES, patterns: [], rawPatterns: [] };
  return {
    tailLines: rules.tailLines,
    patterns: rules.patterns.slice(),
    rawPatterns: rules.rawPatterns.slice(),
  };
}

/**
 * 084 D4（I-158 查）：在原始屏面文本中匹配半死屏幕规则。
 * 先剥离 ANSI、取末尾 tailLines 个非空行；依次测试 patterns（不区分大小写）。命中返回
 * { matched:true, pattern:<配置原文>, line:<命中行前 120 字>, tailHash:<sha1(尾文本)前 16 位> }；
 * 未命中返回 { matched:false, pattern:null, line:'', tailHash:null }。永不自动处置。
 */
export function matchHalfDeadScreen(engineId, rawScreenText) {
  const rules = getHalfDeadRules(engineId);
  const clean = stripAnsi(rawScreenText ?? '').trimEnd();
  const lines = clean.split('\n').map((l) => l.trimEnd()).filter((l) => l.length > 0).slice(-rules.tailLines);
  const tailText = lines.join('\n');
  for (let i = 0; i < rules.patterns.length; i++) {
    const re = rules.patterns[i];
    re.lastIndex = 0;
    const m = re.exec(tailText);
    if (!m) continue;
    re.lastIndex = 0;
    const matchedLine = lines.find((l) => re.test(l)) ?? m[0];
    return {
      matched: true,
      pattern: rules.rawPatterns[i],
      line: String(matchedLine ?? '').trim().slice(0, 120),
      tailHash: createHash('sha1').update(tailText).digest('hex').slice(0, 16),
    };
  }
  return { matched: false, pattern: null, line: '', tailHash: null };
}

/**
 * 079 S2（D5）：返回引擎的邮局投递规格 mail {adapter, clear, foldChars, foldMarkers}。
 * engines.json 有 mail 对象时按其值（adapter 仅 claude 为 "claude-socket"，其余 "pty"；clear/foldChars/
 * foldMarkers 取 S1 校准值），并做防御性归一（非法值回落默认）；无 mail 对象的引擎（含 zcode 与未来
 * 引擎）走 PTY 默认：clear=ctrl+u×5、foldChars=2000、foldMarkers=[]、adapter="pty"，保证无「无投递路径」。
 * 返回副本（修改返回值不影响注册表）。永不抛错。
 */
export function getMailSpec(engine) {
  const mail = getEngineSpec(engine)?.mail ?? null;
  const clear = Array.isArray(mail?.clear) && mail.clear.length > 0 && mail.clear.every((k) => typeof k === 'string' && k)
    ? mail.clear.slice()
    : ['ctrl+u', 'ctrl+u', 'ctrl+u', 'ctrl+u', 'ctrl+u'];
  const foldCharsNum = Number(mail?.foldChars);
  return {
    adapter: mail?.adapter === 'claude-socket' ? 'claude-socket' : 'pty',
    clear,
    foldChars: Number.isFinite(foldCharsNum) && foldCharsNum > 0 ? Math.floor(foldCharsNum) : 2000,
    foldMarkers: Array.isArray(mail?.foldMarkers) ? mail.foldMarkers.filter((m) => typeof m === 'string' && m) : [],
  };
}

// ===== 092 S8：邮局通道启动注入统一组装（panel / revive / rotate 三路共用同一真源）=====
//
// 每条邮局通道脚本（scripts/mail/channels/<name>.mjs）导出 inject(engine, launchPath, params)
// 与可选 idle(ctx, member, params)。本段负责：
//   1) 按 engines.json mail.channels 顺序加载通道并合并参数，收集 { argv, env, files }；
//   2) 合并规则（保序、去重、防冲突）：--settings JSON 深度合并、paneLauncher 引擎避免重复 --remote、
//      env 前道优先、files 按 path 去重、注入 -e 扩展时登记禁旗标 -ne / --no-extensions；
//   3) 注入文件原子落盘（严格路径穿越守卫）；
//   4) 把 argv/env 融合进单行 shell 启动命令（revive / rotate 共用纯函数）；
//   5) 同步桥（createRequire 直接加载通道插件，零子进程）与 CLI 入口（Rust agent-panel 与同步调用方共用同一真源）；
//   6) 空闲自报（queryChannelIdle）：只认通道 idle()，绝不看 herdr working。

const MAIL_LAUNCH_PATHS = new Set(['panel', 'revive', 'rotate']);
const ENGINES_MJS_PATH = fileURLToPath(import.meta.url);

function isPlainObject(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

function cloneParamDefault(value) {
  return Array.isArray(value) ? value.slice() : value;
}

/** 合并通道参数：meta.params 默认值 ← engines.json mail.channel[name] ← 运行时上下文（seatKey/projectRoot）。 */
function buildMailChannelParams(meta, channelCfg, opts = {}) {
  const params = {};
  const specs = isPlainObject(meta?.params) ? meta.params : {};
  for (const [key, spec] of Object.entries(specs)) params[key] = cloneParamDefault(spec?.default);
  if (isPlainObject(channelCfg)) {
    for (const [key, value] of Object.entries(channelCfg)) {
      if (value === undefined) continue;
      params[key] = Array.isArray(value) ? value.slice() : value;
    }
  }
  if (typeof opts.seatKey === 'string' && opts.seatKey.trim()) params.seatKey = opts.seatKey.trim();
  if (typeof opts.projectRoot === 'string' && opts.projectRoot.trim()) params.projectRoot = opts.projectRoot.trim();
  return params;
}

/** 按名字加载通道模块：文件不存在（如未落盘的 claude-socket / pty）一律安全跳过。 */
async function loadMailChannelModule(name, channelsDir, loader) {
  if (typeof loader === 'function') {
    const mod = await loader(name, channelsDir);
    return isPlainObject(mod) ? mod : null;
  }
  const file = join(channelsDir, `${name}.mjs`);
  if (!existsSync(file)) return null;
  const mod = await import(pathToFileURL(file).href);
  return isPlainObject(mod) ? mod : null;
}

function resolveMailChannelsDir(opts = {}) {
  return typeof opts.channelsDir === 'string' && opts.channelsDir.trim()
    ? resolve(opts.channelsDir.trim())
    : join(HERE, 'mail', 'channels');
}

// ===== AT2：mail-inject 上下文纯同步补齐（cwd 上溯项目根 + hcTerm → 成员名）=====
//
// agent-panel 只传 `--seat <终端名> --cwd <cwd>`，不带 --project-root：缺 projectRoot 时
// ext-inbox / watch / editor / claude-stop-hook / opencode-plugin 会落到
// $XDG_RUNTIME_DIR/codinghub-*，而 courier（ctx.root = projectRoot）探测
// <projectRoot>/work/runtime/...，两侧路径不对齐（实机 ext-inbox 报 ext_not_loaded）。
// 本段只做两件纯同步只读的事：
//   1) 从 cwd 逐级上溯 `ledger/roster.md` 找项目根（未命中保持 undefined，非 CodingHub 目录不受影响）；
//   2) 若 seatKey 命中成员表 hcTerm 列（如 t1 → supervisor、t2 → leader），规范化为成员名。
// 严禁引入 spawnSync，也严禁反向 import roster.mjs（roster.mjs 已 import 本模块，会形成循环）。

const MAIL_ROSTER_MEMBERS_HEADING_RE = /^##\s+成员(?:\s|$|（|\()/;
const MAIL_ROSTER_STOP_HEADING_RE = /^##\s+(?:角色定义|subcli)(?:\s|$|（|\()/i;
const MAIL_ROSTER_ANY_H2_RE = /^##\s+\S/;

/** 从 startDir 逐级上溯找含 `ledger/roster.md` 的项目根；到文件系统根仍未命中返回 null。 */
function findMailInjectProjectRoot(startDir) {
  let dir = resolve(startDir);
  for (;;) {
    if (existsSync(join(dir, 'ledger', 'roster.md'))) return dir;
    const up = dirname(dir);
    if (up === dir) return null;
    dir = up;
  }
}

function splitMailRosterCells(line) {
  return line.replace(/^\|/, '').replace(/\|$/, '').split('|').map((cell) => cell.trim());
}

function isMailRosterSeparatorRow(cells) {
  return cells.length > 0 && cells.every((cell) => cell === '' || /^:?-+:?$/.test(cell));
}

function isMailRosterMemberHeader(cells) {
  return cells[0] === '名字'
    || cells[0] === '职位'
    || (cells.includes('名字') && cells.includes('引擎'))
    || (cells.includes('职位') && cells.includes('引擎'));
}

/** 单元格归一：去首尾空白并剥掉 `（备注）` / `(备注)` 后缀（与 roster.mjs 的 hcTerm 口径一致）。 */
function normalizeMailRosterCell(cell) {
  return String(cell ?? '').replace(/[（(].*$/, '').trim();
}

/**
 * 只读解析 roster 成员表段 → [{ name, hcTerm }]。
 * 有 `## 成员` 时只读该段；老格式（无该标题）从文件头读到 `## 角色定义` / `## subcli` 前。
 * 跳过表头/分隔行；列位置优先按表头（名字/职位、hc终端），无表头时回退第 1 / 第 4 列。
 * 任何读取/解析失败均返回 []（静默，绝不影响启动）。
 */
function readMailRosterMemberRows(projectRoot) {
  let text;
  try {
    text = readFileSync(join(projectRoot, 'ledger', 'roster.md'), 'utf8');
  } catch {
    return [];
  }
  const lines = String(text).split(/\r?\n/);
  const hasMembersHeading = lines.some((line) => MAIL_ROSTER_MEMBERS_HEADING_RE.test(line.trim()));
  const rows = [];
  let inMembers = !hasMembersHeading;
  let nameCol = 0;
  let hcTermCol = 3;
  let headerSeen = false;
  for (const rawLine of lines) {
    const line = rawLine.trim();
    if (!line) continue;
    if (MAIL_ROSTER_STOP_HEADING_RE.test(line)) break;
    if (MAIL_ROSTER_MEMBERS_HEADING_RE.test(line)) {
      inMembers = true;
      continue;
    }
    if (MAIL_ROSTER_ANY_H2_RE.test(line)) {
      if (hasMembersHeading && inMembers) break; // 成员段在下一个二级标题处结束
      continue;
    }
    if (!inMembers || !line.startsWith('|')) continue;
    const cells = splitMailRosterCells(line);
    if (isMailRosterSeparatorRow(cells)) continue;
    if (!headerSeen && isMailRosterMemberHeader(cells)) {
      headerSeen = true;
      const nameIdx = cells.findIndex((cell) => cell === '名字' || cell === '职位');
      const termIdx = cells.findIndex((cell) => cell === 'hc终端' || cell === 'hc 终端');
      if (nameIdx >= 0) nameCol = nameIdx;
      if (termIdx >= 0) hcTermCol = termIdx;
      continue;
    }
    const name = normalizeMailRosterCell(cells[nameCol]);
    const hcTerm = normalizeMailRosterCell(cells[hcTermCol]);
    if (!name && !hcTerm) continue;
    rows.push({ name, hcTerm });
  }
  return rows;
}

/** seatKey 已是成员名则原样保留；命中 hcTerm（非 `—`）则映射为该行成员名；未命中返回空串。 */
function mapMailRosterSeatName(projectRoot, seatKey) {
  const key = typeof seatKey === 'string' ? seatKey.trim() : '';
  if (!projectRoot || !key) return '';
  const rows = readMailRosterMemberRows(projectRoot);
  const direct = rows.find((row) => row.name && row.name === key);
  if (direct) return direct.name;
  const byTerm = rows.find((row) => row.name && row.hcTerm && row.hcTerm !== '—' && row.hcTerm === key);
  return byTerm?.name ?? '';
}

/**
 * 统一补齐 mail-inject 上下文（纯同步只读）：
 *  - projectRoot：显式 opts.projectRoot 优先；否则从 opts.cwd 上溯 `ledger/roster.md`；
 *  - seatKey：命中成员表 hcTerm 时映射为成员名（未命中 / 读取失败保持原值）。
 */
export function resolveMailInjectContext(opts = {}) {
  const out = { projectRoot: undefined, seatKey: undefined };
  if (typeof opts.projectRoot === 'string' && opts.projectRoot.trim()) {
    out.projectRoot = resolve(opts.projectRoot.trim());
  } else if (typeof opts.cwd === 'string' && opts.cwd.trim()) {
    out.projectRoot = findMailInjectProjectRoot(opts.cwd.trim()) ?? undefined;
  }
  if (typeof opts.seatKey === 'string' && opts.seatKey.trim()) {
    const seatKey = opts.seatKey.trim();
    out.seatKey = (out.projectRoot && mapMailRosterSeatName(out.projectRoot, seatKey)) || seatKey;
  }
  return out;
}

/** 枚举引擎邮局通道（名称 / 配置 / 目录 / onWarn）：异步与同步加载共用同一套筛选规则。 */
function collectMailChannelCandidates(engine, opts = {}) {
  const mail = opts.mailSpec ?? getEngineSpec(engine)?.mail ?? null;
  const channelNames = Array.isArray(mail?.channels) ? mail.channels : [];
  const channelCfg = isPlainObject(mail?.channel) ? mail.channel : {};
  const candidates = [];
  for (const rawName of channelNames) {
    const name = typeof rawName === 'string' ? rawName.trim() : '';
    if (!name) continue;
    const cfg = isPlainObject(channelCfg[name]) ? channelCfg[name] : {};
    if (cfg.support === 'no' || cfg.enabled === false) continue;
    candidates.push({ name, cfg });
  }
  return {
    candidates,
    channelsDir: resolveMailChannelsDir(opts),
    warn: typeof opts.onWarn === 'function' ? opts.onWarn : () => {},
  };
}

/** 同步加载通道模块：优先同步调用注入的 loader，否则用 createRequire() 直接 require 已落盘的 .mjs（零子进程）。 */
function loadMailChannelModuleSync(name, channelsDir, loader) {
  if (typeof loader === 'function') {
    const mod = loader(name, channelsDir);
    return isPlainObject(mod) ? mod : null;
  }
  const file = join(channelsDir, `${name}.mjs`);
  if (!existsSync(file)) return null;
  const mod = require(file);
  return isPlainObject(mod) ? mod : null;
}

/** 合并已执行 inject 的通道结果（argv / env / files / --settings / paneLauncher / stripFlags）：异步与同步共用。 */
function mergeMailChannelInjectResults(engine, launchPath, injected, opts = {}) {
  const channels = [];
  const rawArgv = [];
  const env = {};
  const files = [];
  const fileSeen = new Set();

  for (const entry of Array.isArray(injected) ? injected : []) {
    const name = typeof entry?.name === 'string' ? entry.name : '';
    const res = entry?.res;
    if (!name || !isPlainObject(res)) continue;
    if (Array.isArray(res.argv)) {
      for (const token of res.argv) {
        if (token === undefined || token === null) continue;
        rawArgv.push(String(token));
      }
    }
    if (isPlainObject(res.env)) {
      for (const [key, value] of Object.entries(res.env)) {
        if (value === undefined || value === null) continue;
        if (Object.prototype.hasOwnProperty.call(env, key)) continue; // 后道不覆盖前道
        env[key] = String(value);
      }
    }
    if (Array.isArray(res.files)) {
      for (const file of res.files) {
        if (!isPlainObject(file)) continue;
        if (typeof file.path !== 'string' || !file.path.trim()) continue;
        if (typeof file.content !== 'string') continue;
        if (fileSeen.has(file.path)) continue; // 按 path 去重，保留首份有效内容
        fileSeen.add(file.path);
        files.push({ path: file.path, content: file.content, mode: Number.isInteger(file.mode) ? file.mode : 0o644 });
      }
    }
    channels.push(name);
  }

  // paneLauncher 引擎（如 codex-pane-launch.sh）自带私有 app-server 与 --remote；pane 包装时避免重复追加
  // 冲突的 --remote，但保留 env 中的端点（CODINGHUB_CODEX_APP_SERVER_URL）及其他参数（EDITOR/VISUAL 等）。
  const mergedArgv = mergeDuplicateMailSettings(rawArgv);
  let argv = mergedArgv;
  if (getEngineSpec(engine)?.paneLauncher && opts.paneWrapped !== false) {
    argv = [];
    for (let i = 0; i < mergedArgv.length; i += 1) {
      const token = mergedArgv[i];
      if (token === '--remote') {
        i += 1; // 连同端点值一并丢弃
        continue;
      }
      if (token.startsWith('--remote=')) continue;
      argv.push(token);
    }
  }

  // 注入扩展（-e）时，同步登记启动命令侧必须剥除的禁扩展旗标（pi/omp 会在 -ne 下静默禁用扩展），
  // 并过滤掉通道自身误注入的禁旗标（防止先剥后又被追加回来）。
  const stripFlags = [];
  const hasExtensionFlag = argv.some((token) => token === '-e' || token === '--extension' || token.startsWith('--extension='));
  if (hasExtensionFlag) {
    stripFlags.push('-ne', '--no-extensions');
    argv = argv.filter((token) => token !== '-ne' && token !== '--no-extensions' && !token.startsWith('--no-extensions='));
  }

  return { engine, launchPath, channels, argv, env, files, stripFlags };
}

/**
 * 统一注入组装器：遍历引擎 mail.channels（跳过 support=no / enabled=false），逐个调用通道 inject，
 * 按契约合并 argv / env / files / stripFlags。失败通道降级跳过（onWarn 记录），绝不崩主流程。
 * opts: { mailSpec, channelsDir, loader, seatKey, projectRoot, cwd, paneWrapped, onWarn }
 */
export async function assembleMailChannelInject(engine, launchPath, opts = {}) {
  if (!MAIL_LAUNCH_PATHS.has(launchPath)) {
    throw new Error(`invalid_launch_path:${launchPath}`);
  }
  const mailCtx = resolveMailInjectContext(opts);
  const injectOpts = { ...opts, projectRoot: mailCtx.projectRoot, seatKey: mailCtx.seatKey };
  const { candidates, channelsDir, warn } = collectMailChannelCandidates(engine, injectOpts);
  const injected = [];
  for (const { name, cfg } of candidates) {
    let mod;
    try {
      mod = await loadMailChannelModule(name, channelsDir, injectOpts.loader);
    } catch (err) {
      warn(`邮局通道 ${name} 加载失败，已跳过`, String(err?.message ?? err).slice(0, 200));
      continue;
    }
    if (!mod || typeof mod.inject !== 'function') continue;
    let res;
    try {
      res = mod.inject(engine, launchPath, buildMailChannelParams(mod.meta, cfg, injectOpts));
    } catch (err) {
      warn(`邮局通道 ${name} 注入失败，已跳过`, String(err?.message ?? err).slice(0, 200));
      continue;
    }
    if (!isPlainObject(res)) continue;
    injected.push({ name, res });
  }
  return mergeMailChannelInjectResults(engine, launchPath, injected, injectOpts);
}

let _mailFileSeq = 0;

/**
 * 把 inject 返回的 files 原子落盘到 cwd 子树（严格路径穿越守卫：目标必须严格落在 resolve(cwd) 内）。
 * 自动创建父目录，按 mode（默认 0644）设权限；返回已写绝对路径数组。
 */
export function materializeMailInjectFiles(files, cwd) {
  const rootDir = resolve(cwd ?? process.cwd());
  const rootPrefix = rootDir.endsWith(sep) ? rootDir : `${rootDir}${sep}`;
  const written = [];
  const seen = new Set();
  for (const file of Array.isArray(files) ? files : []) {
    if (!isPlainObject(file)) continue;
    const relPath = typeof file.path === 'string' ? file.path : '';
    if (!relPath.trim()) continue;
    if (typeof file.content !== 'string') continue;
    const target = resolve(rootDir, relPath);
    if (target === rootDir || !target.startsWith(rootPrefix)) {
      throw new Error(`mail_inject_path_escape:${relPath}`);
    }
    if (seen.has(target)) continue;
    seen.add(target);
    const mode = Number.isInteger(file.mode) && file.mode > 0 ? file.mode : 0o644;
    mkdirSync(dirname(target), { recursive: true });
    _mailFileSeq += 1;
    const tmpPath = join(dirname(target), `.${basename(target)}.${process.pid}.${_mailFileSeq}.tmp`);
    writeFileSync(tmpPath, file.content, { mode });
    try { chmodSync(tmpPath, mode); } catch { /* 非 POSIX 环境忽略 */ }
    renameSync(tmpPath, target);
    try { chmodSync(target, mode); } catch { /* 非 POSIX 环境忽略 */ }
    written.push(target);
  }
  return written;
}

/** POSIX shell 单引号安全引用（与 rotate/revive 的 shellSingleQuote 完全一致）。 */
function mailShellQuote(value) {
  return `'${String(value ?? '').replace(/'/g, `'\\''`)}'`;
}

/** shell 单词匹配（支持单/双引号、反斜杠转义与 `'\\''` 拼接形态）。 */
const MAIL_SHELL_WORD_RE_SRC = String.raw`(?:[^\s'"\\]|\\.|'(?:[^']*)'|"(?:[^"\\]|\\.)*")+`;

function unquoteMailShellWord(word) {
  let out = '';
  let i = 0;
  while (i < word.length) {
    const ch = word[i];
    if (ch === "'") {
      i += 1;
      while (i < word.length && word[i] !== "'") { out += word[i]; i += 1; }
      i += 1;
      continue;
    }
    if (ch === '"') {
      i += 1;
      while (i < word.length && word[i] !== '"') {
        if (word[i] === '\\' && i + 1 < word.length) {
          i += 1;
          out += word[i];
          i += 1;
          continue;
        }
        out += word[i];
        i += 1;
      }
      i += 1;
      continue;
    }
    if (ch === '\\' && i + 1 < word.length) {
      out += word[i + 1];
      i += 2;
      continue;
    }
    out += ch;
    i += 1;
  }
  return out;
}

/** 找出命令串中全部 `--settings <word>` / `--settings=<word>` 位置（start 指向 --settings 本身）。 */
function findMailSettingsTokens(cmd) {
  const hits = [];
  const spaceRe = new RegExp(String.raw`(^|\s)--settings(\s+)(${MAIL_SHELL_WORD_RE_SRC})`, 'g');
  let match;
  while ((match = spaceRe.exec(cmd)) !== null) {
    const lead = match[1] ?? '';
    hits.push({ start: match.index + lead.length, end: match.index + match[0].length, word: match[3] });
    if (spaceRe.lastIndex <= match.index) spaceRe.lastIndex = match.index + 1;
  }
  const equalsRe = new RegExp(String.raw`(^|\s)--settings=(${MAIL_SHELL_WORD_RE_SRC})`, 'g');
  while ((match = equalsRe.exec(cmd)) !== null) {
    const lead = match[1] ?? '';
    hits.push({ start: match.index + lead.length, end: match.index + match[0].length, word: match[2] });
    if (equalsRe.lastIndex <= match.index) equalsRe.lastIndex = match.index + 1;
  }
  hits.sort((a, b) => a.start - b.start);
  return hits;
}

/** 深度合并两份 JSON 值：对象递归合并、数组去重拼接、标量以后者覆盖（缺省保留前者）。 */
function mergeMailJsonValue(base, overlay) {
  if (Array.isArray(base) && Array.isArray(overlay)) {
    const out = base.slice();
    for (const item of overlay) {
      const key = JSON.stringify(item);
      if (!out.some((existing) => JSON.stringify(existing) === key)) out.push(item);
    }
    return out;
  }
  if (isPlainObject(base) && isPlainObject(overlay)) {
    const out = { ...base };
    for (const [key, value] of Object.entries(overlay)) {
      out[key] = Object.prototype.hasOwnProperty.call(out, key) ? mergeMailJsonValue(out[key], value) : value;
    }
    return out;
  }
  return overlay === undefined ? base : overlay;
}

function parseMailSettingsWord(word) {
  const direct = (() => {
    try {
      const parsed = JSON.parse(word);
      return isPlainObject(parsed) ? parsed : null;
    } catch {
      return null;
    }
  })();
  if (direct) return direct;
  try {
    const parsed = JSON.parse(unquoteMailShellWord(word));
    return isPlainObject(parsed) ? parsed : null;
  } catch {
    return null;
  }
}

/** 组装期把多条通道注入的多个 `--settings <json>` 深度合并为单个（非 JSON 值原样保留，绝不丢参数）。 */
function mergeDuplicateMailSettings(argv) {
  const hits = [];
  for (let i = 0; i < argv.length; i += 1) {
    if (argv[i] === '--settings' && i + 1 < argv.length) {
      hits.push({ index: i, value: argv[i + 1], inline: false });
    } else if (argv[i].startsWith('--settings=')) {
      hits.push({ index: i, value: argv[i].slice('--settings='.length), inline: true });
    }
  }
  if (hits.length < 2) return argv;
  const objects = hits.map((hit) => parseMailSettingsWord(hit.value));
  if (objects.some((obj) => !obj)) return argv;
  const merged = objects.reduce((acc, cur) => mergeMailJsonValue(acc, cur), {});
  const out = [];
  const hitByIndex = new Map(hits.map((hit) => [hit.index, hit]));
  for (let i = 0; i < argv.length; i += 1) {
    const hit = hitByIndex.get(i);
    if (!hit) {
      out.push(argv[i]);
      continue;
    }
    if (hit === hits[0]) out.push('--settings', JSON.stringify(merged));
    if (!hit.inline) i += 1; // 跳过原值
  }
  return out;
}

/** 从命令串中剥除禁扩展旗标（`-ne` / `--no-extensions[=…]`；裸词与引号词均剥，绝不误伤引号内其它文本）。 */
function stripMailForbiddenFlags(cmd, flags) {
  const escapeRe = (text) => text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  let out = cmd;
  for (const rawFlag of Array.isArray(flags) ? flags : []) {
    const flag = typeof rawFlag === 'string' ? rawFlag.trim() : '';
    if (!flag) continue;
    const forms = [escapeRe(flag), escapeRe(`'${flag}'`), escapeRe(`"${flag}"`)];
    out = out.replace(new RegExp(String.raw`(^|\s)(?:${forms.join('|')})(?=\s|$)`, 'g'), '$1');
    if (flag === '--no-extensions') {
      out = out.replace(/(^|\s)(?:'--no-extensions=[^']*'|"--no-extensions=[^"]*"|--no-extensions=[^\s]*)(?=\s|$)/g, '$1');
    }
  }
  return out;
}

/**
 * 纯函数：把 assembleMailChannelInject 结果融合进单行 shell 启动命令（revive / rotate 共用）。
 *  - stripFlags 非空 → 从命令尾部安全剥除禁扩展旗标；
 *  - argv 中的 --settings 与命令既有 --settings 深度合并（保留 promptSuggestionEnabled:false 与 hooks.Stop 两边内容）；
 *  - 其余 argv 经单引号安全引用追加到命令末尾；
 *  - env 以 `KEY='val' …` 赋值前缀前置（合法 POSIX：不破坏既有 `env …` / `PATH=…` 前缀顺序）。
 * mailInject 为空或 argv/env/stripFlags 全空 → 原样返回 cmd（逐字节不变）。
 */
export function applyMailInjectToCommand(cmd, mailInject, { shellQuote } = {}) {
  const rawCmd = typeof cmd === 'string' ? cmd : String(cmd ?? '');
  if (!mailInject || typeof mailInject !== 'object') return cmd;
  const quote = typeof shellQuote === 'function' ? shellQuote : mailShellQuote;
  const argv = Array.isArray(mailInject.argv) ? mailInject.argv.filter((t) => t !== undefined && t !== null).map(String) : [];
  const env = isPlainObject(mailInject.env) ? mailInject.env : {};
  const stripFlags = Array.isArray(mailInject.stripFlags)
    ? mailInject.stripFlags.filter((flag) => typeof flag === 'string' && flag)
    : [];
  const envEntries = Object.entries(env).filter(([, value]) => value !== undefined && value !== null);
  if (argv.length === 0 && envEntries.length === 0 && stripFlags.length === 0) return cmd;
  if (!rawCmd.trim()) return cmd;

  let out = stripFlags.length > 0 ? stripMailForbiddenFlags(rawCmd, stripFlags) : rawCmd;

  // 拆分注入 argv：--settings 单独合并，其余保序追加
  const appendTokens = [];
  const injectSettings = [];
  for (let i = 0; i < argv.length; i += 1) {
    const token = argv[i];
    if (token === '--settings') {
      if (i + 1 < argv.length) {
        injectSettings.push(argv[i + 1]);
        i += 1;
      }
      continue;
    }
    if (token.startsWith('--settings=')) {
      injectSettings.push(token.slice('--settings='.length));
      continue;
    }
    appendTokens.push(token);
  }

  if (injectSettings.length > 0) {
    const injectObjects = injectSettings.map(parseMailSettingsWord).filter(Boolean);
    const injectMerged = injectObjects.length > 0
      ? injectObjects.reduce((acc, cur) => mergeMailJsonValue(acc, cur), {})
      : null;
    const hits = findMailSettingsTokens(out);
    const baseObjects = hits.map((hit) => parseMailSettingsWord(hit.word)).filter(Boolean);
    if (injectMerged && hits.length > 0 && baseObjects.length > 0) {
      // 既有 --settings 与注入 --settings 深度合并为单个 --settings（两侧内容全保留）
      let merged = baseObjects.reduce((acc, cur) => mergeMailJsonValue(acc, cur), {});
      merged = mergeMailJsonValue(merged, injectMerged);
      const settingsToken = `--settings ${quote(JSON.stringify(merged))}`;
      for (let i = hits.length - 1; i >= 0; i -= 1) {
        const hit = hits[i];
        out = out.slice(0, hit.start) + (i === 0 ? settingsToken : '') + out.slice(hit.end);
      }
    } else if (injectMerged) {
      out = `${out} --settings ${quote(JSON.stringify(injectMerged))}`;
    } else {
      // 非 JSON settings（防御性兜底）：原样追加，绝不静默丢弃
      for (const setting of injectSettings) out = `${out} --settings ${quote(setting)}`;
    }
  }

  if (appendTokens.length > 0) {
    out = `${out} ${appendTokens.map((token) => quote(token)).join(' ')}`;
  }
  if (envEntries.length > 0) {
    const prefix = envEntries.map(([key, value]) => `${key}=${quote(String(value))}`).join(' ');
    out = `${prefix} ${out}`;
  }
  return out;
}

/**
 * 同步组装器：createRequire() 直接加载通道插件并复用同一套合并规则（与异步版逐字段等价）。
 * 非法 launchPath 或任何异常返回空结构（不向外抛错），绝不崩主流程。
 */
export function assembleMailChannelInjectSync(engine, launchPath, opts = {}) {
  const empty = { engine, launchPath, channels: [], argv: [], env: {}, files: [], stripFlags: [] };
  try {
    if (!MAIL_LAUNCH_PATHS.has(launchPath)) return empty;
    const mailCtx = resolveMailInjectContext(opts);
    const injectOpts = { ...opts, projectRoot: mailCtx.projectRoot, seatKey: mailCtx.seatKey };
    const { candidates, channelsDir, warn } = collectMailChannelCandidates(engine, injectOpts);
    const injected = [];
    for (const { name, cfg } of candidates) {
      let mod;
      try {
        mod = loadMailChannelModuleSync(name, channelsDir, injectOpts.loader);
      } catch (err) {
        warn(`邮局通道 ${name} 加载失败，已跳过`, String(err?.message ?? err).slice(0, 200));
        continue;
      }
      if (!mod || typeof mod.inject !== 'function') continue;
      let res;
      try {
        res = mod.inject(engine, launchPath, buildMailChannelParams(mod.meta, cfg, injectOpts));
      } catch (err) {
        warn(`邮局通道 ${name} 注入失败，已跳过`, String(err?.message ?? err).slice(0, 200));
        continue;
      }
      if (!isPlainObject(res)) continue;
      injected.push({ name, res });
    }
    return mergeMailChannelInjectResults(engine, launchPath, injected, injectOpts);
  } catch {
    return empty;
  }
}

/**
 * 空闲自报查询：按引擎 mail.channels 顺序调用导出 idle() 的通道，首个有效自报立即返回。
 * 跳过 support=no / enabled=false / 无 idle() 的通道；source 含 not_loaded / no_self_report 视为无数据。
 * 全部无自报数据返回 { idle: null, source: 'channel:none', channel: null }，由调用方决定退路。
 * 绝不读取 herdr working（omp / agy 守望期间恒 working，不可用）。
 */
export async function queryChannelIdle(ctx, member, opts = {}) {
  const engine = typeof opts.engine === 'string'
    ? opts.engine
    : (typeof member?.engine === 'string' ? member.engine : null);
  if (!engine) return { idle: null, source: 'channel:none', channel: null };
  const mail = opts.mailSpec ?? getEngineSpec(engine)?.mail ?? null;
  const channelNames = Array.isArray(mail?.channels) ? mail.channels : [];
  const channelCfg = isPlainObject(mail?.channel) ? mail.channel : {};
  const channelsDir = resolveMailChannelsDir(opts);
  const warn = typeof opts.onWarn === 'function' ? opts.onWarn : () => {};
  for (const rawName of channelNames) {
    const name = typeof rawName === 'string' ? rawName.trim() : '';
    if (!name) continue;
    const cfg = isPlainObject(channelCfg[name]) ? channelCfg[name] : {};
    if (cfg.support === 'no' || cfg.enabled === false) continue;
    let mod;
    try {
      mod = await loadMailChannelModule(name, channelsDir, opts.loader);
    } catch (err) {
      warn(`邮局通道 ${name} 加载失败，已跳过`, String(err?.message ?? err).slice(0, 200));
      continue;
    }
    if (!mod || typeof mod.idle !== 'function') continue;
    let res;
    try {
      res = await mod.idle(ctx, member, buildMailChannelParams(mod.meta, cfg, opts));
    } catch (err) {
      warn(`邮局通道 ${name} 空闲自报失败，已跳过`, String(err?.message ?? err).slice(0, 200));
      continue;
    }
    if (!isPlainObject(res) || typeof res.idle !== 'boolean' || typeof res.source !== 'string') continue;
    if (/not_loaded|no_self_report/.test(res.source)) continue;
    return { idle: res.idle, source: res.source, channel: name };
  }
  return { idle: null, source: 'channel:none', channel: null };
}

function isEnginesMainModule() {
  const entry = process.argv[1];
  if (!entry) return false;
  try {
    return pathToFileURL(resolve(entry)).href === import.meta.url;
  } catch {
    return false;
  }
}

function parseMailInjectCliArgs(tokens) {
  const parsed = { engine: null, launchPath: null, seatKey: null, projectRoot: null, cwd: null };
  const positional = [];
  for (let i = 0; i < tokens.length; i += 1) {
    const token = tokens[i];
    if (token === '--seat') { parsed.seatKey = tokens[i + 1] ?? null; i += 1; continue; }
    if (token === '--project-root') { parsed.projectRoot = tokens[i + 1] ?? null; i += 1; continue; }
    if (token === '--cwd') { parsed.cwd = tokens[i + 1] ?? null; i += 1; continue; }
    positional.push(token);
  }
  parsed.engine = positional[0] ?? null;
  parsed.launchPath = positional[1] ?? null;
  return parsed;
}

async function runMailInjectCli(tokens, io = process) {
  const parsed = parseMailInjectCliArgs(tokens);
  if (!parsed.engine || !parsed.launchPath) {
    io.stderr.write('用法：node scripts/engines.mjs --mail-inject <engine> <launchPath> [--seat <seatKey>] [--project-root <dir>] [--cwd <dir>]\n');
    return 1;
  }
  try {
    const opts = {};
    if (parsed.seatKey) opts.seatKey = parsed.seatKey;
    if (parsed.projectRoot) opts.projectRoot = parsed.projectRoot;
    if (parsed.cwd) opts.cwd = parsed.cwd;
    const out = await assembleMailChannelInject(parsed.engine, parsed.launchPath, opts);
    const restartArgv = out.engine === 'agy' ? buildAgyWatchRestartArgs(out) : [];
    io.stdout.write(`${JSON.stringify({
      ok: true,
      engine: out.engine,
      launchPath: out.launchPath,
      channels: out.channels,
      argv: out.argv,
      env: out.env,
      files: out.files,
      stripFlags: out.stripFlags,
      restartArgv,
    })}\n`);
    return 0;
  } catch (err) {
    io.stderr.write(`${String(err?.message ?? err)}\n`);
    return 1;
  }
}

if (isEnginesMainModule() && process.argv[2] === '--mail-inject') {
  runMailInjectCli(process.argv.slice(3))
    .then((code) => { process.exitCode = code; })
    .catch((err) => {
      process.stderr.write(`${String(err?.stack ?? err)}\n`);
      process.exitCode = 1;
    });
}

function parseResumeRuntimeCliArgs(tokens) {
  const parsed = {
    engine: null,
    sessionId: null,
    cwd: null,
    fgPid: null,
    termPid: null,
    fgArgvJson: null,
    screenFile: null,
    home: null,
    configDir: null,
  };
  const positional = [];
  for (let i = 0; i < tokens.length; i += 1) {
    const token = tokens[i];
    const value = () => {
      const v = tokens[i + 1] ?? null;
      i += 1;
      return v;
    };
    if (token === '--session-id') { parsed.sessionId = value(); continue; }
    if (token === '--cwd') { parsed.cwd = value(); continue; }
    if (token === '--fg-pid') { parsed.fgPid = value(); continue; }
    if (token === '--term-pid') { parsed.termPid = value(); continue; }
    if (token === '--fg-argv-json') { parsed.fgArgvJson = value(); continue; }
    if (token === '--screen-file') { parsed.screenFile = value(); continue; }
    if (token === '--home') { parsed.home = value(); continue; }
    if (token === '--config-dir') { parsed.configDir = value(); continue; }
    positional.push(token);
  }
  parsed.engine = positional[0] ?? null;
  return parsed;
}

function parseOptionalPid(raw) {
  if (raw == null || raw === '') return null;
  const n = Number(raw);
  return Number.isInteger(n) && n > 0 ? n : null;
}

/** 阶段 092 R1-1：供 agent-panel 调用的唯一真源 CLI（输出单行 JSON；任何探测异常降级为空参数）。 */
function runResumeRuntimeCli(tokens, io = process) {
  const parsed = parseResumeRuntimeCliArgs(tokens);
  if (!parsed.engine) {
    io.stderr.write('用法：node scripts/engines.mjs --resume-runtime <engine> [--session-id <id>] [--cwd <dir>] [--fg-pid <pid>] [--term-pid <pid>] [--fg-argv-json <json>] [--screen-file <path>] [--home <dir>] [--config-dir <dir>]\n');
    return 1;
  }
  let fgArgv;
  if (parsed.fgArgvJson != null) {
    try { fgArgv = JSON.parse(parsed.fgArgvJson); } catch { fgArgv = null; }
  }
  let screenText = '';
  if (parsed.screenFile) {
    try { screenText = readFileSync(parsed.screenFile, 'utf8'); } catch { screenText = ''; }
  }
  const result = resolveResumeRuntimeConfig(parsed.engine, {
    nativeId: parsed.sessionId,
    cwd: parsed.cwd,
    fgPid: parseOptionalPid(parsed.fgPid),
    termPid: parseOptionalPid(parsed.termPid),
    fgArgv,
    screenText,
    home: parsed.home,
    configDir: parsed.configDir,
  });
  io.stdout.write(`${JSON.stringify(result)}\n`);
  return 0;
}

if (isEnginesMainModule() && process.argv[2] === '--resume-runtime') {
  // 延后到模块求值完成后再执行：解析器依赖后置的顶层 const（TDZ），同步调用会静默 fallback。
  Promise.resolve()
    .then(() => runResumeRuntimeCli(process.argv.slice(3)))
    .then((code) => { process.exitCode = code; })
    .catch((err) => {
      process.stderr.write(`${String(err?.stack ?? err)}\n`);
      process.exitCode = 1;
    });
}

export function hasEngine(engine) {
  return Boolean(getEngineSpec(engine));
}

export function engineFromHcAgent(hcAgent) {
  if (!hcAgent) return null;
  return loadEngines().byHcAgent.get(hcAgent) ?? null;
}

export function matchCustomShellEngine(fgArgv, fgName = '') {
  const haystack = `${fgArgv || ''} ${fgName || ''}`.trim();
  if (!haystack) return null;
  for (const spec of Object.values(loadEngines().engines)) {
    if (spec.kind !== 'customShell' || !spec.argvRe) continue;
    if (spec.argvRe.test(fgArgv || '') || spec.argvRe.test(haystack)) return spec.id;
  }
  return null;
}

export function isEngineArgv(fgArgv) {
  const s = String(fgArgv || '');
  if (!s) return false;
  for (const spec of Object.values(loadEngines().engines)) {
    if (spec.argvRe && spec.argvRe.test(s)) return true;
  }
  return false;
}

function tokenizeArgv(fgArgv) {
  if (Array.isArray(fgArgv)) return fgArgv.map(String).filter(Boolean);
  const s = String(fgArgv ?? '').trim();
  if (!s) return [];
  const out = [];
  let cur = '';
  let q = null;
  let esc = false;
  let has = false;
  for (const ch of s) {
    if (esc) { cur += ch; esc = false; has = true; continue; }
    if (q === "'") { if (ch === "'") q = null; else cur += ch; continue; }
    if (q === '"') { if (ch === '"') q = null; else if (ch === '\\') esc = true; else cur += ch; continue; }
    if (ch === "'" || ch === '"') { q = ch; has = true; continue; }
    if (ch === '\\') { esc = true; has = true; continue; }
    if (/\s/.test(ch)) { if (cur || has) { out.push(cur); cur = ''; has = false; } continue; }
    cur += ch;
    has = true;
  }
  if (cur || has) out.push(cur);
  return out;
}

function shellSingleQuoteLocal(s) {
  return `'${String(s ?? '').replace(/'/g, `'\\''`)}'`;
}

function isLauncherTokenMatch(tok, launcherName, launcherPath) {
  if (!tok || !launcherName) return false;
  const base = basename(launcherName);
  return tok === launcherPath || tok === launcherName || basename(tok) === base || tok.endsWith(`/${base}`) || tok.endsWith(launcherName);
}

/** 解析引擎配置的 paneLauncher（优先 active engines.json 同级目录，回退本 scripts 目录；不存在返回 null）。 */
export function resolvePaneLauncher(engine) {
  const spec = getEngineSpec(engine);
  const launcher = typeof spec?.paneLauncher === 'string' ? spec.paneLauncher.trim() : '';
  if (!launcher) return null;
  if (launcher.includes('..') || launcher.startsWith('/')) {
    return !launcher.includes('..') && existsSync(launcher) ? launcher : null;
  }
  const primary = join(dirname(resolveRegistryPath()), launcher);
  if (existsSync(primary)) return primary;
  const fallback = join(HERE, launcher);
  if (existsSync(fallback)) return fallback;
  return null;
}

/** 幂等将 paneLauncher 路径前置到 argv token 数组（未配置 launcher 时原样返回）。 */
export function wrapPaneLaunchArgv(engine, tokens) {
  const arr = Array.isArray(tokens) ? tokens.map(String).filter(Boolean) : [];
  if (!arr.length) return arr;
  const spec = getEngineSpec(engine);
  const launcherName = spec?.paneLauncher;
  if (!launcherName) return arr;
  const launcherPath = resolvePaneLauncher(engine);
  if (!launcherPath) return arr;
  if (isLauncherTokenMatch(arr[0], launcherName, launcherPath)) return arr;
  return [launcherPath, ...arr];
}

/** 幂等将 paneLauncher 路径前置到 shell 命令字符串（单引号安全引用；未配置 launcher 时原样返回）。 */
export function wrapPaneLaunchCommand(engine, cmdStr) {
  const raw = String(cmdStr ?? '');
  const trimmed = raw.trimStart();
  if (!trimmed) return raw;
  const spec = getEngineSpec(engine);
  const launcherName = spec?.paneLauncher;
  if (!launcherName) return raw;
  const launcherPath = resolvePaneLauncher(engine);
  if (!launcherPath) return raw;
  const firstTok = tokenizeArgv(trimmed)[0] ?? '';
  if (isLauncherTokenMatch(firstTok, launcherName, launcherPath)) return raw;
  return `${shellSingleQuoteLocal(launcherPath)} ${trimmed}`;
}

/** 返回引擎对 paneLauncher 所需的完全权限判定环境变量字典（无 paneLauncher 时返回 {}；空数组传空串）。 */
export function paneFullAccessFlagsEnv(engine) {
  const spec = getEngineSpec(engine);
  if (!spec?.paneLauncher) return {};
  return {
    CODINGHUB_PANE_FULL_ACCESS_FLAGS: fullAccessFlags(engine).join(' '),
  };
}

/** 将 paneFullAccessFlagsEnv 格式化为可直接前置到 shell 命令前的赋值片段（无则返回 ''）。 */
export function paneEnvPrefix(engine) {
  const env = paneFullAccessFlagsEnv(engine);
  const parts = Object.entries(env).map(([k, v]) => `${k}=${shellSingleQuoteLocal(v)}`);
  return parts.join(' ');
}

function isValidSubcommandSessionToken(tok, subWord, argvIdRe) {
  if (!/^[A-Za-z0-9._-]+$/.test(tok)) return false;
  if (argvIdRe) return argvIdRe.test(`${subWord} ${tok}`);
  return true;
}

export function extractIdFromArgv(engine, fgArgv) {
  const spec = getEngineSpec(engine);
  if (!spec || !fgArgv) return null;
  if (spec.sessionArg?.kind === 'subcommand') {
    const toks = tokenizeArgv(fgArgv);
    if (toks.length) {
      const subWord = spec.sessionArg.word || 'resume';
      const valueFlags = new Set(spec.sessionArg.valueFlags || []);
      let subIdx = -1;
      for (let i = 0; i < toks.length; i++) {
        const tok = toks[i];
        if (tok === '--') {
          if (i + 1 < toks.length && toks[i + 1] === subWord) subIdx = i + 1;
          break;
        }
        if (tok.startsWith('-')) {
          if (!tok.includes('=') && valueFlags.has(tok)) i++;
          continue;
        }
        if (tok === subWord) {
          subIdx = i;
          break;
        }
      }
      if (subIdx >= 0) {
        let sawSkipPositionalFlag = false;
        for (let i = subIdx + 1; i < toks.length; i++) {
          const tok = toks[i];
          if (tok === '--') {
            const next = toks[i + 1];
            if (next && isValidSubcommandSessionToken(next, subWord, spec.argvIdRe)) return next;
            break;
          }
          if (tok.startsWith('-')) {
            if (tok === '--last' || tok === '--all') sawSkipPositionalFlag = true;
            if (!tok.includes('=') && valueFlags.has(tok)) i++;
            continue;
          }
          if (sawSkipPositionalFlag) break;
          if (isValidSubcommandSessionToken(tok, subWord, spec.argvIdRe)) return tok;
          break;
        }
      }
    }
  }
  if (!spec.argvIdRe) return null;
  const joined = Array.isArray(fgArgv) ? fgArgv.join(' ') : String(fgArgv);
  const m = spec.argvIdRe.exec(joined);
  return m?.[1] ?? null;
}

function normalizeUnixSocketUri(raw) {
  if (typeof raw !== 'string') return null;
  const s = raw.trim();
  if (!s.startsWith('unix://')) return null;
  const sockPath = s.slice('unix://'.length);
  return sockPath ? `unix://${sockPath}` : null;
}

function extractFlagSocketUri(argvOrTokens, flagName) {
  const toks = tokenizeArgv(argvOrTokens);
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i];
    if (t === flagName && i + 1 < toks.length) {
      const uri = normalizeUnixSocketUri(toks[i + 1]);
      if (uri) return uri;
    } else if (t.startsWith(`${flagName}=`)) {
      const uri = normalizeUnixSocketUri(t.slice(flagName.length + 1));
      if (uri) return uri;
    }
  }
  return null;
}

export function extractRemoteSocketUri(fgArgv) {
  return extractFlagSocketUri(fgArgv, '--remote');
}

function isCodexBinaryToken(tok) {
  const b = basename(String(tok || ''));
  if (!b || b.startsWith('codex-pane-launch')) return false;
  return b === 'codex' || b.startsWith('codex-');
}

function isCodexManagedDaemonTokens(tokens) {
  if (!Array.isArray(tokens) || !tokens.length) return false;
  return tokens.some((t) => isCodexBinaryToken(t)) && tokens.includes('app-server') && tokens.includes('--managed-daemon');
}

function isCodexAppServerTokens(tokens) {
  if (!Array.isArray(tokens) || !tokens.length) return false;
  return isCodexBinaryToken(tokens[0]) && tokens.slice(1).includes('app-server') && !tokens.includes('--managed-daemon');
}

function isShellOrLauncherParent(tokens, comm = '') {
  const c = String(comm || '').trim();
  if (/^(?:sh|bash|zsh|dash|fish)$/.test(c) || c.startsWith('codex-pane-laun')) return true;
  if (!Array.isArray(tokens) || !tokens.length) return false;
  const b0 = basename(tokens[0]).replace(/^-+/, '').toLowerCase();
  if (['sh', 'bash', 'zsh', 'dash', 'fish'].includes(b0) || b0.startsWith('codex-pane-launch')) return true;
  if (tokens.length > 1) {
    const b1 = basename(tokens[1]).toLowerCase();
    if (b1.startsWith('codex-pane-launch')) return true;
  }
  return false;
}

function readProcCmdlineTokens(pid, procRoot = '/proc') {
  const n = Number(pid);
  if (!Number.isInteger(n) || n <= 0) return [];
  try {
    return readFileSync(join(procRoot, String(n), 'cmdline'), 'utf8').split('\0').filter(Boolean);
  } catch {
    return [];
  }
}

function readProcStatInfo(pid, procRoot = '/proc') {
  const n = Number(pid);
  if (!Number.isInteger(n) || n <= 0) return null;
  try {
    const stat = readFileSync(join(procRoot, String(n), 'stat'), 'utf8');
    const lp = stat.indexOf('(');
    const rp = stat.lastIndexOf(')');
    if (rp < 0) return null;
    const comm = lp >= 0 && rp > lp ? stat.slice(lp + 1, rp) : '';
    const fields = stat.slice(rp + 2).trimStart().split(/\s+/);
    const state = fields[0] || '';
    const ppidRaw = Number(fields[1]);
    return {
      comm,
      state,
      alive: Boolean(state && state !== 'Z' && state !== 'X' && state !== 'x'),
      ppid: Number.isInteger(ppidRaw) && ppidRaw > 0 ? ppidRaw : null,
    };
  } catch {
    return null;
  }
}

function snapshotProcTree(procRoot = '/proc') {
  const procMap = new Map();
  const childrenByPpid = new Map();
  let entries = [];
  try { entries = readdirSync(procRoot); } catch { return { procMap, childrenByPpid }; }
  for (const name of entries) {
    if (!/^\d+$/.test(name)) continue;
    const p = Number(name);
    if (!Number.isInteger(p) || p <= 1) continue;
    if (!isPidAlive(p, procRoot)) continue;
    const statInfo = readProcStatInfo(p, procRoot);
    const tokens = readProcCmdlineTokens(p, procRoot);
    const info = {
      pid: p,
      ppid: statInfo?.ppid ?? null,
      comm: statInfo?.comm ?? '',
      tokens,
    };
    procMap.set(p, info);
    if (info.ppid && info.ppid > 1) {
      if (!childrenByPpid.has(info.ppid)) childrenByPpid.set(info.ppid, []);
      childrenByPpid.get(info.ppid).push(p);
    }
  }
  return { procMap, childrenByPpid };
}

/**
 * 阶段 082 S2（D-028 / AT5）：收集同终端 Codex 会话树的合法宿主 PID 列表（含 fgPid、termPid、
 * termPid 后代、shell/codex-pane-launch 父进程的同父兄弟、以及 `--remote <uri>` 匹配的私有
 * non-daemon `codex app-server --listen <uri>`）；严格跳过 `pid <= 1` 与 `--managed-daemon`。
 */
export function collectCodexSessionPids({ pid = null, fgPid = null, termPid = null, fgArgv = null } = {}, procRoot = '/proc') {
  const { procMap, childrenByPpid } = snapshotProcTree(procRoot);
  const out = [];
  const seen = new Set();
  const pushPid = (raw) => {
    const p = Number(raw);
    if (!Number.isInteger(p) || p <= 1 || seen.has(p)) return;
    if (!isPidAlive(p, procRoot)) return;
    const tokens = procMap.get(p)?.tokens ?? readProcCmdlineTokens(p, procRoot);
    if (isCodexManagedDaemonTokens(tokens)) return;
    seen.add(p);
    out.push(p);
  };

  pushPid(pid ?? fgPid);
  pushPid(fgPid);
  pushPid(termPid);

  const tNum = Number(termPid);
  if (Number.isInteger(tNum) && tNum > 1) {
    const queue = [tNum];
    const visited = new Set([tNum]);
    while (queue.length > 0) {
      const cur = queue.shift();
      for (const kid of childrenByPpid.get(cur) || []) {
        if (kid <= 1 || visited.has(kid)) continue;
        visited.add(kid);
        const info = procMap.get(kid);
        if (info && isCodexManagedDaemonTokens(info.tokens)) continue;
        pushPid(kid);
        queue.push(kid);
      }
    }
  }

  for (const cand of [pid, fgPid]) {
    const p = Number(cand);
    if (!Number.isInteger(p) || p <= 1) continue;
    const ppid = procMap.get(p)?.ppid ?? readProcStatInfo(p, procRoot)?.ppid ?? null;
    if (!ppid || ppid <= 1) continue;
    const parent = procMap.get(ppid) ?? { tokens: readProcCmdlineTokens(ppid, procRoot), comm: readProcStatInfo(ppid, procRoot)?.comm ?? '' };
    if (!isShellOrLauncherParent(parent.tokens, parent.comm)) continue;
    for (const sib of childrenByPpid.get(ppid) || []) {
      if (sib <= 1) continue;
      const info = procMap.get(sib);
      if (info && isCodexManagedDaemonTokens(info.tokens)) continue;
      pushPid(sib);
    }
  }

  const remoteUris = new Set();
  const fgRemote = extractRemoteSocketUri(fgArgv);
  if (fgRemote) remoteUris.add(fgRemote);
  for (const p of out) {
    const tokens = procMap.get(p)?.tokens ?? readProcCmdlineTokens(p, procRoot);
    const u = extractRemoteSocketUri(tokens);
    if (u) remoteUris.add(u);
  }
  if (remoteUris.size > 0) {
    for (const [candPid, info] of procMap) {
      if (!isCodexAppServerTokens(info.tokens)) continue;
      const listenUri = extractFlagSocketUri(info.tokens, '--listen');
      if (listenUri && remoteUris.has(listenUri)) pushPid(candPid);
    }
  }

  return out;
}

function readClaudeSessionJsonByPid(sessionsDir, pid) {
  if (!pid) return null;
  const p = join(expandTilde(sessionsDir), `${pid}.json`);
  if (!existsSync(p)) return null;
  return JSON.parse(readFileSync(p, 'utf8'));
}

function findClaudeSessionJsonById(sessionsDir, nativeId) {
  const sdir = expandTilde(sessionsDir);
  if (!existsSync(sdir)) return null;
  for (const f of readdirSync(sdir)) {
    if (!f.endsWith('.json')) continue;
    try {
      const j = JSON.parse(readFileSync(join(sdir, f), 'utf8'));
      if (j.sessionId === nativeId) return j;
    } catch { /* 坏条目 */ }
  }
  return null;
}

function collectCodexRollouts(sessionsDir) {
  const root = expandTilde(sessionsDir);
  const files = [];
  const visit = (d) => {
    let es;
    try { es = readdirSync(d, { withFileTypes: true }); } catch { return; }
    for (const e of es) {
      const full = join(d, e.name);
      if (e.isDirectory()) visit(full);
      else if (e.name.startsWith('rollout-') && e.name.endsWith('.jsonl')) files.push(full);
    }
  };
  visit(root);
  return files;
}

function piCwdSlug(cwd) {
  if (!cwd) return '';
  return `--${String(cwd).replace(/^[/\\]/, '').replace(/[/\\:]/g, '-')}--`;
}

function piSessionIdFromFile(filePath) {
  const m = /_([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$/i.exec(filePath);
  if (m?.[1]) return m[1];
  const first = readFileHeadUtf8(filePath, 4096).split('\n')[0];
  try {
    const j = JSON.parse(first);
    if (j?.type === 'session' && typeof j.id === 'string' && j.id.trim()) return j.id.trim();
  } catch { /* ignore */ }
  return null;
}

function collectPiSessions(sessionsDir) {
  const root = expandTilde(sessionsDir);
  const files = [];
  if (!existsSync(root)) return files;
  let dirs;
  try { dirs = readdirSync(root, { withFileTypes: true }); } catch { return files; }
  for (const d of dirs) {
    const full = join(root, d.name);
    if (d.isDirectory()) {
      let entries;
      try { entries = readdirSync(full, { withFileTypes: true }); } catch { continue; }
      for (const e of entries) {
        if (e.isFile() && e.name.endsWith('.jsonl')) files.push(join(full, e.name));
      }
    } else if (d.isFile() && d.name.endsWith('.jsonl')) {
      files.push(full);
    }
  }
  return files;
}

// ===== kimi（Kimi Code CLI v2 · wire.jsonl 会话库）=====
// 盘上布局：~/.kimi-code/sessions/wd_<hash>/session_<uuid>/agents/main/wire.jsonl；
// session_index.jsonl 每行 { sessionDir, sessionId, workDir }；会话目录另有 state.json（含 cwd/id/title）。

/** 收集 sessionsDir 下路径含 nativeId 的会话目录（wd_<hash> 与 session_<uuid> 两层；nativeId 兼容 session_<uuid> 与裸 uuid）。 */
function findKimiSessionDirs(store, nativeId) {
  const sroot = expandTilde(store.sessionsDir);
  if (!existsSync(sroot) || !nativeId || nativeId === '?' || nativeId === '—') return [];
  const hits = [];
  let wds;
  try { wds = readdirSync(sroot, { withFileTypes: true }); } catch { return hits; }
  for (const wd of wds) {
    if (!wd.isDirectory()) continue;
    const wdir = join(sroot, wd.name);
    let sess;
    try { sess = readdirSync(wdir, { withFileTypes: true }); } catch { continue; }
    for (const sd of sess) {
      if (sd.isDirectory() && sd.name.includes(nativeId)) hits.push(join(wdir, sd.name));
    }
  }
  return hits;
}

/** 只读解析 session_index.jsonl（坏行跳过；返回 [{ sessionId, sessionDir, workDir }]）。 */
function readKimiIndexRows(store, homeCandidates = null) {
  // I-111：indexFile 候选取首个存在者；原有优先级保持在最前（原单路径展开置首；
  // homeCandidates 缺省时仅原展开，语义零回归）
  const idxDefault = store.indexFile || join(store.homeDir || '~/.kimi-code', 'session_index.jsonl');
  const idxFileCandidates = dedupePaths([expandTilde(idxDefault), ...expandTildeCandidates(idxDefault, homeCandidates)]);
  const idxFile = idxFileCandidates.find((p) => existsSync(p)) ?? idxFileCandidates[0] ?? idxDefault;
  const rows = [];
  let raw;
  try { raw = readFileSync(idxFile, 'utf8'); } catch { return rows; }
  for (const line of raw.split('\n')) {
    const t = line.trim();
    if (!t) continue;
    try {
      const j = JSON.parse(t);
      if (j && typeof j === 'object' && typeof j.sessionDir === 'string' && typeof j.sessionId === 'string') {
        rows.push({ sessionId: j.sessionId, sessionDir: j.sessionDir, workDir: typeof j.workDir === 'string' ? j.workDir : null });
      }
    } catch { /* 坏行 */ }
  }
  return rows;
}

function openSqliteRo(dbPath) {
  const resolved = expandTilde(dbPath);
  if (!existsSync(resolved)) return null;
  const { DatabaseSync } = getSqlite();
  return new DatabaseSync(resolved, { readOnly: true });
}

/** 从 /proc/<pid>/environ 读取指定环境变量（支持 agent_panel 隔离实例的 CLAUDE_CONFIG_DIR 等）。 */
export function readProcEnvVar(pid, varName, procRoot = '/proc') {
  const n = Number(pid);
  if (!Number.isInteger(n) || n <= 0 || !varName) return null;
  try {
    const raw = readFileSync(join(procRoot, String(n), 'environ'), 'utf8');
    const prefix = `${varName}=`;
    for (const part of raw.split('\0')) {
      if (part.startsWith(prefix)) {
        const val = part.slice(prefix.length).trim();
        return val || null;
      }
    }
  } catch { /* 无权或进程已退出 */ }
  return null;
}

function readFileHeadUtf8(filePath, maxBytes = 8192) {
  let fd;
  try {
    fd = openSync(filePath, 'r');
    const buf = Buffer.allocUnsafe(maxBytes);
    const n = readSync(fd, buf, 0, maxBytes, 0);
    return buf.subarray(0, n).toString('utf8');
  } catch {
    return '';
  } finally {
    if (fd !== undefined) {
      try { closeSync(fd); } catch { /* ignore */ }
    }
  }
}

/** 收集 /proc/<pid>/fd 下全部符号链接命中 matcher 的目标（只读扫 fd 元数据；进程不存在或无权时返回空表）。 */
function collectProcOpenFileMatches(pid, matcher, procRoot = '/proc') {
  const hits = [];
  const n = Number(pid);
  if (!Number.isInteger(n) || n <= 0 || !isPidAlive(n, procRoot)) return hits;
  try {
    for (const fd of readdirSync(join(procRoot, String(n), 'fd'))) {
      try {
        const target = readlinkSync(join(procRoot, String(n), 'fd', fd));
        const hit = matcher(target);
        if (hit) hits.push(hit);
      } catch { /* ignore */ }
    }
  } catch { /* ignore */ }
  return hits;
}

function findProcOpenFileMatch(pid, matcher, procRoot = '/proc') {
  return collectProcOpenFileMatches(pid, matcher, procRoot)[0] ?? null;
}

function strictCtxPid(ctx = {}) {
  const n = Number(ctx?.pid);
  return Number.isInteger(n) && n > 0 ? n : null;
}

function strictPidList(ctx, pid) {
  const out = [];
  const seen = new Set();
  for (const raw of [ctx?.pid, ctx?.fgPid, ctx?.termPid]) {
    const n = Number(raw);
    if (!Number.isInteger(n) || n <= 0 || seen.has(n)) continue;
    seen.add(n);
    out.push(n);
  }
  if (!seen.has(pid)) out.unshift(pid);
  return out;
}

function strictUniqueResult(set, howUnique, howZero, howMulti = 'proc fd 多会话不写') {
  if (set.size === 1) return { nativeId: [...set][0], how: howUnique };
  if (set.size > 1) return { nativeId: '?', how: howMulti };
  return { nativeId: '?', how: howZero };
}

/**
 * 142 C-S3（I-339，方案 A）：strictProcUnique 严格反查——只认进程实际打开的会话文件
 * 或精确 PID 注册表/锁/presence 记录，去重后恰好 1 个才返回；跳过 argv 直提及全部
 * 按目录/cwd/mtime/summaries.db/db 头部/宽松锁文件的猜测兜底。
 */
function lookupNativeIdStrictProcUnique(engine, spec, store, ctx) {
  const pid = strictCtxPid(ctx);
  if (!pid) return { nativeId: '?', how: '缺少进程 pid' };
  const procRoot = ctx.procRoot || '/proc';

  if (store.type === 'claudeJson') {
    const set = new Set();
    const cfgDir = ctx.claudeConfigDir || readProcEnvVar(pid, 'CLAUDE_CONFIG_DIR', procRoot);
    const cfgSessionsDir = cfgDir ? join(cfgDir, 'sessions') : null;
    const dirs = [];
    if (cfgSessionsDir) dirs.push(cfgSessionsDir);
    const homeCandidates = resolveHomeCandidates({ ...ctx, pid, procRoot });
    dirs.push(...dedupePaths([expandTilde(store.sessionsDir), ...expandTildeCandidates(store.sessionsDir, homeCandidates)]));
    let cfgHit = null;
    for (const sdir of dedupePaths(dirs)) {
      let j = null;
      try { j = readClaudeSessionJsonByPid(sdir, pid); } catch { continue; }
      if (j?.sessionId != null && String(j.sessionId).trim()) {
        set.add(String(j.sessionId));
        if (sdir === cfgSessionsDir) cfgHit = String(j.sessionId);
      }
    }
    if (set.size === 1 && cfgHit !== null && [...set][0] === cfgHit) {
      return { nativeId: cfgHit, how: 'CLAUDE_CONFIG_DIR pid精确' };
    }
    return strictUniqueResult(set, 'pid注册表精确', 'claude 注册表未命中', 'pid精确 多会话不写');
  }

  if (store.type === 'codexRollout') {
    const sessionPids = collectCodexSessionPids(ctx, procRoot);
    const rolloutRe = /rollout-.*?([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$/i;
    const lockRe = /thread-writer-locks\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.lock$/i;
    const set = new Set();
    let sawRollout = false;
    let sawLock = false;
    for (const spid of sessionPids) {
      for (const id of collectProcOpenFileMatches(spid, (t) => rolloutRe.exec(t)?.[1] ?? null, procRoot)) {
        set.add(id);
        sawRollout = true;
      }
      for (const id of collectProcOpenFileMatches(spid, (t) => lockRe.exec(t)?.[1] ?? null, procRoot)) {
        set.add(id);
        sawLock = true;
      }
    }
    if (set.size > 1) return { nativeId: '?', how: 'proc fd 多会话不写' };
    if (set.size === 1) {
      return { nativeId: [...set][0], how: sawRollout ? 'proc fd rollout精确' : 'proc fd lock精确' };
    }
    return { nativeId: '?', how: 'proc fd 未命中' };
  }

  if (store.type === 'agyDb') {
    const homeCandidates = resolveHomeCandidates({ ...ctx, pid, procRoot });
    const candidateDirs = dedupePaths([expandTilde(store.conversationsDir), ...expandTildeCandidates(store.conversationsDir, homeCandidates)]);
    const roots = dedupePaths(candidateDirs.map((d) => dirname(d)));
    const set = new Set();
    let sawDb = false;
    let sawBrain = false;
    const matcher = (t) => {
      for (const dir of candidateDirs) {
        if (!t.startsWith(`${dir}/`) || !t.endsWith('.db')) continue;
        const base = t.slice(dir.length + 1, -3);
        if (/^[0-9a-f-]{8,}$/i.test(base)) {
          sawDb = true;
          return base;
        }
      }
      for (const rootDir of roots) {
        const prefix = `${rootDir}/brain/`;
        if (!t.startsWith(prefix)) continue;
        const segment = t.slice(prefix.length).split('/')[0];
        if (/^[0-9a-f-]{8,}$/i.test(segment)) {
          sawBrain = true;
          return segment;
        }
      }
      return null;
    };
    for (const checkPid of strictPidList(ctx, pid)) {
      for (const id of collectProcOpenFileMatches(checkPid, matcher, procRoot)) set.add(id);
    }
    if (set.size > 1) return { nativeId: '?', how: 'proc fd 多会话不写' };
    if (set.size === 1) return { nativeId: [...set][0], how: sawDb ? 'proc fd db精确' : 'proc fd brain精确' };
    return { nativeId: '?', how: 'agy db 未命中' };
  }

  if (store.type === 'sqlite') {
    const liv = spec.liveness;
    if (liv?.type !== 'sqlitePresence') return { nativeId: '?', how: `${engine} sqlite 未命中` };
    const homeCandidates = resolveHomeCandidates({ ...ctx, pid, procRoot });
    const rawDbPath = liv.dbPath || store.dbPath;
    const dbPath = dedupePaths([expandTilde(rawDbPath), ...expandTildeCandidates(rawDbPath, homeCandidates)])
      .find((p) => existsSync(p)) ?? null;
    const db = dbPath ? openSqliteRo(dbPath) : null;
    if (!db) return { nativeId: '?', how: `sqlite 文件不存在: ${store.dbPath}` };
    try {
      const pTbl = safeIdent(liv.table);
      const pSess = safeIdent(liv.sessionCol);
      const pPid = safeIdent(liv.pidCol);
      const rows = db.prepare(`SELECT ${pSess} AS sid FROM ${pTbl} WHERE ${pPid} = ?`).all(pid);
      const set = new Set();
      for (const row of rows) {
        if (row?.sid != null && String(row.sid).trim()) set.add(String(row.sid));
      }
      return strictUniqueResult(set, 'sqlite runtime_presence pid 精确', `${engine} sqlite 未命中`, 'sqlite pid精确 多会话不写');
    } finally {
      try { db.close(); } catch { /* ignore */ }
    }
  }

  if (store.type === 'piSessions') {
    const set = new Set();
    for (const checkPid of strictPidList(ctx, pid)) {
      for (const id of collectProcOpenFileMatches(
        checkPid,
        (t) => /_([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$/i.exec(t)?.[1] ?? null,
        procRoot,
      )) {
        set.add(id);
      }
    }
    return strictUniqueResult(set, 'proc fd pi session精确', 'pi sessions 未命中');
  }

  if (store.type === 'kimiWire') {
    const set = new Set();
    let sawLock = false;
    let sawFd = false;
    const homeCandidates = resolveHomeCandidates({ ...ctx, pid, procRoot });
    const homeDir = expandTilde(store.homeDir || '~/.kimi-code');
    const homeDirCandidates = dedupePaths([homeDir, ...expandTildeCandidates(store.homeDir || '~/.kimi-code', homeCandidates)]);
    const defaultLocksDir = store.locksDir ? expandTilde(store.locksDir) : join(homeDir, 'locks', 'sessions');
    const locksDirCandidates = store.locksDir
      ? dedupePaths([defaultLocksDir, ...expandTildeCandidates(store.locksDir, homeCandidates)])
      : dedupePaths([defaultLocksDir, ...homeDirCandidates.map((h) => join(h, 'locks', 'sessions'))]);
    const isoHome = readProcEnvVar(pid, 'KIMI_CODE_HOME', procRoot);
    const candidateDirs = dedupePaths([
      ...(isoHome ? expandTildeCandidates(join(isoHome, 'locks', 'sessions'), homeCandidates) : []),
      ...locksDirCandidates,
    ]);
    const seenDirs = new Set();
    for (const dir of candidateDirs) {
      if (seenDirs.has(dir) || !existsSync(dir)) continue;
      seenDirs.add(dir);
      let entries;
      try { entries = readdirSync(dir); } catch { continue; }
      for (const f of entries) {
        if (!f.endsWith('.lock')) continue;
        const fileSid = /^((?:session_)?[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.lock$/i.exec(f)?.[1] ?? null;
        let j;
        try { j = JSON.parse(readFileHeadUtf8(join(dir, f), 4096)); } catch { continue; }
        if (!j || typeof j !== 'object') continue;
        if (j.pid == null || Number(j.pid) !== pid || !isPidAlive(j.pid, procRoot)) continue;
        const jsonSid = typeof j.sessionId === 'string' && j.sessionId ? j.sessionId : null;
        const sid = fileSid || jsonSid;
        if (!sid) continue;
        set.add(sid);
        sawLock = true;
      }
    }
    for (const checkPid of strictPidList(ctx, pid)) {
      for (const id of collectProcOpenFileMatches(
        checkPid,
        (t) => /\/sessions\/[^/]+\/(session_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/agents\/[^/]+\/wire\.jsonl$/i.exec(t)?.[1] ?? null,
        procRoot,
      )) {
        set.add(id);
        sawFd = true;
      }
    }
    if (set.size > 1) return { nativeId: '?', how: 'proc fd 多会话不写' };
    if (set.size === 1) {
      return { nativeId: [...set][0], how: sawFd ? 'proc fd wire.jsonl 精确' : 'kimi 锁文件 pid精确' };
    }
    return { nativeId: '?', how: 'kimi 会话未命中' };
  }

  return { nativeId: '?', how: `不支持的 store 类型: ${store.type}` };
}

function lookupAgyIdFromSummariesDb(dbPath, cwd) {
  if (!dbPath || !cwd) return null;
  const db = openSqliteRo(dbPath);
  if (!db) return null;
  try {
    const tables = db.prepare("SELECT name FROM sqlite_master WHERE type='table'").all().map((r) => r.name);
    for (const tbl of tables) {
      if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(tbl)) continue;
      const cols = db.prepare(`PRAGMA table_info(${safeIdent(tbl)})`).all().map((c) => c.name);
      const idCol = cols.find((c) => /^(?:id|conversation_id|session_id)$/i.test(c));
      const cwdCol = cols.find((c) => /^(?:cwd|workspace|workspace_path|directory|project_dir|working_dir)$/i.test(c));
      if (!idCol || !cwdCol) continue;
      const timeCol = cols.find((c) => /^(?:updated_at|last_updated|mtime|modified_at|timestamp|created_at)$/i.test(c));
      const orderSql = timeCol ? ` ORDER BY ${safeIdent(timeCol)} DESC` : '';
      const row = db
        .prepare(`SELECT ${safeIdent(idCol)} AS sid FROM ${safeIdent(tbl)} WHERE ${safeIdent(cwdCol)} = ?${orderSql} LIMIT 1`)
        .get(cwd);
      if (row?.sid) return String(row.sid);
    }
  } catch {
    return null;
  } finally {
    db.close();
  }
  return null;
}

/** 按引擎注册表反查原生会话 ID（argv 直提优先，其次按 store 精确/启发式策略）。 */
export function lookupNativeIdByEngine(engine, ctx = {}) {
  const spec = getEngineSpec(engine);
  if (!spec) return { nativeId: '?', how: `未知引擎: ${engine}` };

  if (ctx?.strictProcUnique === true) {
    const strictStore = spec.sessionStore;
    if (!strictStore) return { nativeId: '?', how: '无 sessionStore 配置' };
    try {
      return lookupNativeIdStrictProcUnique(engine, spec, strictStore, ctx);
    } catch (e) {
      return { nativeId: '?', how: `反查异常: ${e.message}` };
    }
  }

  const argvId = extractIdFromArgv(engine, ctx.fgArgv);
  if (argvId) return { nativeId: argvId, how: 'argv直提' };

  const store = spec.sessionStore;
  if (!store) return { nativeId: '?', how: '无 sessionStore 配置' };

  try {
    if (store.type === 'claudeJson') {
      const cfgDir = ctx.claudeConfigDir || (ctx.pid ? readProcEnvVar(ctx.pid, 'CLAUDE_CONFIG_DIR', ctx.procRoot || '/proc') : null);
      if (cfgDir) {
        const jIso = readClaudeSessionJsonByPid(join(cfgDir, 'sessions'), ctx.pid);
        if (jIso?.sessionId) return { nativeId: jIso.sessionId, how: 'CLAUDE_CONFIG_DIR pid精确' };
      }
      // I-111：sessionsDir 在全部候选 HOME（/proc environ HOME → ctx.home → passwd → os.homedir）下展开；
      // 手术进程继承隔离 HOME 时仍能在目标进程 environ 指向的真实用户 HOME 命中注册表。
      const homeCandidates = resolveHomeCandidates(ctx);
      const tried = [];
      // 原有优先级保持在最前：原注册表展开（os.homedir）置于候选目录首位
      for (const sdir of dedupePaths([expandTilde(store.sessionsDir), ...expandTildeCandidates(store.sessionsDir, homeCandidates)])) {
        tried.push(sdir);
        const j = readClaudeSessionJsonByPid(sdir, ctx.pid);
        if (j?.sessionId) return { nativeId: j.sessionId, how: 'pid注册表精确' };
      }
      return { nativeId: '?', how: appendTriedDirs('claude 注册表未命中', tried) };
    }

    if (store.type === 'codexRollout') {
      const procRoot = ctx.procRoot || '/proc';
      const sessionPids = collectCodexSessionPids(ctx, procRoot);
      const rolloutRe = /rollout-.*?([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$/i;
      const lockRe = /thread-writer-locks\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.lock$/i;
      // 1) 优先从会话树 /proc/<p>/fd 反查当前打开的 rollout jsonl（零磁盘遍历）
      for (const spid of sessionPids) {
        const fdId = findProcOpenFileMatch(spid, (t) => rolloutRe.exec(t)?.[1] ?? null, procRoot);
        if (fdId) return { nativeId: fdId, how: 'proc fd rollout精确' };
      }
      // 2) 次优先反查私有 app-server 刚连接即持有的 thread-writer-locks/<uuid>.lock（空新会话零延迟识别）
      for (const spid of sessionPids) {
        const lockId = findProcOpenFileMatch(spid, (t) => lockRe.exec(t)?.[1] ?? null, procRoot);
        if (lockId) return { nativeId: lockId, how: 'proc fd lock精确' };
      }
      // 3) 回退只读前 8KiB 首行匹配 cwd（避免整文件读入大 jsonl）；I-111/AT5：跨全部会话树 PID 查
      //    /proc environ 的 CODEX_HOME/sessions 与 HOME（原 ctx.pid 优先，保历史顺序），再查 sessionsDir
      const envPids = dedupePaths([ctx.pid, ctx.fgPid, ctx.termPid, ...sessionPids].filter((v) => v != null).map(String)).map(Number);
      const envHomes = envPids.map((p) => readProcEnvVar(p, 'HOME', procRoot)).filter(Boolean);
      const homeCandidates = dedupePaths([...envHomes, ...resolveHomeCandidates({ ...ctx, procRoot })]);
      const codexHomeSessions = [];
      for (const p of envPids) {
        const ch = readProcEnvVar(p, 'CODEX_HOME', procRoot);
        if (ch) codexHomeSessions.push(...expandTildeCandidates(join(ch, 'sessions'), homeCandidates));
      }
      const dirCandidates = dedupePaths([
        expandTilde(store.sessionsDir), // 原有优先级保持在最前：原注册表展开（os.homedir）置首
        ...codexHomeSessions,
        ...expandTildeCandidates(store.sessionsDir, homeCandidates),
      ]);
      const tried = [];
      const seenReal = new Set();
      const files = [];
      for (const d of dirCandidates) {
        tried.push(d);
        const rp = (() => { try { return realpathSync(d); } catch { return d; } })();
        if (seenReal.has(rp)) continue;
        seenReal.add(rp);
        for (const f of collectCodexRollouts(d)) {
          try { files.push({ f, m: statSync(f).mtimeMs }); } catch { /* 文件刚消失 */ }
        }
      }
      files.sort((a, b) => b.m - a.m);
      for (const { f } of files.slice(0, 40)) {
        const first = readFileHeadUtf8(f, 8192).split('\n')[0];
        try {
          const meta = JSON.parse(first)?.payload;
          if (meta?.cwd === ctx.cwd) return { nativeId: meta.id ?? meta.session_id, how: 'rollout cwd 精确' };
        } catch { /* 坏行 */ }
      }
      return { nativeId: '?', how: appendTriedDirs('rollout cwd 未命中', tried) };
    }

    if (store.type === 'agyDb') {
      const homeCandidates = resolveHomeCandidates(ctx);
      // I-111（G-020）：fd 前缀匹配对每个候选 conversations 目录（含 realpathSync 规范形）判断——
      // 隔离 HOME 的 conversations 软链回真实目录时，/proc fd readlink 是真实路径，仅按软链展开
      // 前缀会漏配。
      const candidateDirs = dedupePaths([expandTilde(store.conversationsDir), ...expandTildeCandidates(store.conversationsDir, homeCandidates)]);
      const tried = [...candidateDirs];
      // 1) 优先 /proc/<pid>/fd 精确反查进程当前打开的 <uuid>.db
      if (ctx.pid) {
        const fdUuid = findProcOpenFileMatch(
          ctx.pid,
          (t) => {
            for (const dir of candidateDirs) {
              if (!t.startsWith(dir + '/') || !t.endsWith('.db')) continue;
              const base = t.slice(dir.length + 1, -3);
              if (/^[0-9a-f-]{8,}$/i.test(base)) return base;
            }
            return null;
          },
          ctx.procRoot || '/proc'
        );
        if (fdUuid) return { nativeId: fdUuid, how: 'proc fd db精确' };
      }
      // 2) 次优先只读查询 conversation_summaries.db（免扫大 db；候选取首个存在者）
      const summariesPath = store.summariesDb
        ? dedupePaths([expandTilde(store.summariesDb), ...expandTildeCandidates(store.summariesDb, homeCandidates)])
            .find((p) => existsSync(p)) ?? null
        : null;
      if (summariesPath && ctx.cwd) {
        tried.push(summariesPath);
        const sumId = lookupAgyIdFromSummariesDb(summariesPath, ctx.cwd);
        if (sumId) return { nativeId: sumId, how: 'summaries.db cwd 精确' };
      }
      // 3) 兜底：仅读最新 5 个 .db 头部 64KiB（杜绝全文件字节暴力扫；候选 conversations 取首个存在者）
      const headDir = candidateDirs.find((d) => existsSync(d)) ?? null;
      if (headDir && ctx.cwd) {
        const dbs = readdirSync(headDir)
          .filter((f) => f.endsWith('.db'))
          .map((f) => ({ f, m: statSync(join(headDir, f)).mtimeMs }))
          .sort((a, b) => b.m - a.m);
        for (const { f } of dbs.slice(0, 5)) {
          const head = readFileHeadUtf8(join(headDir, f), 65_536);
          if (head.includes(ctx.cwd)) return { nativeId: f.slice(0, -3), how: 'db 头部含 cwd（轻量启发式）' };
        }
      }
      return { nativeId: '?', how: appendTriedDirs('agy db 未命中', tried) };
    }

    if (store.type === 'sqlite') {
      // I-111：dbPath 取首个存在的候选（隔离实例从 /proc environ HOME 命中真实库；原展开保持在候选序内）
      const homeCandidates = resolveHomeCandidates(ctx);
      const dbPath = dedupePaths([expandTilde(store.dbPath), ...expandTildeCandidates(store.dbPath, homeCandidates)])
        .find((p) => existsSync(p)) ?? null;
      const db = dbPath ? openSqliteRo(dbPath) : null;
      if (!db) return { nativeId: '?', how: `sqlite 文件不存在: ${store.dbPath}` };
      try {
        // 1) 若配了 sqlitePresence 且拿到了 pid，先做精确 PID 反查
        const liv = spec.liveness;
        if (ctx.pid && liv?.type === 'sqlitePresence' && (!liv.dbPath || liv.dbPath === store.dbPath)) {
          const pTbl = safeIdent(liv.table);
          const pSess = safeIdent(liv.sessionCol);
          const pPid = safeIdent(liv.pidCol);
          const hit = db.prepare(`SELECT ${pSess} AS sid FROM ${pTbl} WHERE ${pPid} = ? LIMIT 1`).get(Number(ctx.pid));
          if (hit?.sid) return { nativeId: String(hit.sid), how: 'sqlite runtime_presence pid 精确' };
        }
        // 2) 回退按 cwd 查最近会话
        if (ctx.cwd) {
          const tbl = safeIdent(store.table);
          const idC = safeIdent(store.idCol);
          const cwdC = safeIdent(store.cwdCol);
          const tmC = safeIdent(store.timeCol);
          const extra = store.whereSql ? ` AND (${store.whereSql})` : '';
          const row = db
            .prepare(`SELECT ${idC} AS sid FROM ${tbl} WHERE ${cwdC} = ?${extra} ORDER BY ${tmC} DESC LIMIT 1`)
            .get(ctx.cwd);
          if (row?.sid) return { nativeId: String(row.sid), how: 'sqlite cwd 最近匹配' };
        }
        return { nativeId: '?', how: `${engine} sqlite 未命中` };
      } finally {
        db.close();
      }
    }

    if (store.type === 'piSessions') {
      const procRoot = ctx.procRoot || '/proc';
      const homeCandidates = resolveHomeCandidates(ctx);
      const piSessEnv = ctx.pid ? readProcEnvVar(ctx.pid, 'PI_CODING_AGENT_SESSION_DIR', procRoot) : null;
      const piDirEnv = ctx.pid ? readProcEnvVar(ctx.pid, 'PI_CODING_AGENT_DIR', procRoot) : null;
      // I-111：env 推导目录在前（原有优先级保持最前），其后 sessionsDir 全部候选 HOME
      const candidateDirs = dedupePaths([
        ...(piSessEnv ? expandTildeCandidates(piSessEnv, homeCandidates) : []),
        ...(piDirEnv ? expandTildeCandidates(join(piDirEnv, 'sessions'), homeCandidates) : []),
        expandTilde(store.sessionsDir), // 原有优先级保持在最前：原注册表展开（os.homedir）紧跟 env 推导目录
        ...expandTildeCandidates(store.sessionsDir, homeCandidates),
      ]);
      // 1) 优先从 /proc/<pid>/fd 反查当前打开的 pi session jsonl
      if (ctx.pid) {
        const fdId = findProcOpenFileMatch(
          ctx.pid,
          (t) => /_([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$/i.exec(t)?.[1] ?? null,
          procRoot
        );
        if (fdId) return { nativeId: fdId, how: 'proc fd pi session精确' };
      }
      // 2) 回退按 cwd slug 目录找最近修改的 session jsonl
      if (ctx.cwd) {
        const slug = piCwdSlug(ctx.cwd);
        for (const baseDir of candidateDirs) {
          const slugDir = join(baseDir, slug);
          if (!existsSync(slugDir)) continue;
          const files = readdirSync(slugDir)
            .filter((f) => f.endsWith('.jsonl'))
            .map((f) => ({ f: join(slugDir, f), m: statSync(join(slugDir, f)).mtimeMs }))
            .sort((a, b) => b.m - a.m);
          for (const { f } of files.slice(0, 10)) {
            const sid = piSessionIdFromFile(f);
            if (sid) return { nativeId: sid, how: 'pi sessions cwd slug 精确' };
          }
        }
      }
      return { nativeId: '?', how: appendTriedDirs('pi sessions 未命中', candidateDirs) };
    }
    if (store.type === 'kimiWire') {
      const procRoot = ctx.procRoot || '/proc';
      // I-111：homeDir/locksDir 在全部候选 HOME 下展开（原注册表展开保持在最前）
      const homeCandidates = resolveHomeCandidates(ctx);
      const homeDir = expandTilde(store.homeDir || '~/.kimi-code'); // 原有优先级保持在最前：原展开置首
      const homeDirCandidates = dedupePaths([homeDir, ...expandTildeCandidates(store.homeDir || '~/.kimi-code', homeCandidates)]);
      const defaultLocksDir = store.locksDir ? expandTilde(store.locksDir) : join(homeDir, 'locks', 'sessions');
      const locksDirCandidates = store.locksDir
        ? dedupePaths([defaultLocksDir, ...expandTildeCandidates(store.locksDir, homeCandidates)])
        : dedupePaths([defaultLocksDir, ...homeDirCandidates.map((h) => join(h, 'locks', 'sessions'))]);
      const tried = [...locksDirCandidates, ...homeDirCandidates];
      // 0) PID 精确锁（I-065）：同 cwd 多个 Kimi 进程各有 <sessionId>.lock（JSON 可能仅含 pid）时按锁内 pid 唯一反查，
      //    绝不撞号。锁目录优先读 /proc/<pid>/environ 的 KIMI_CODE_HOME 隔离家，再恒带宿主默认锁目录（去重、不存在则跳过）；
      //    I-111：各锁目录再按候选 HOME 展开（含 realpath 规范形）。
      if (ctx.pid != null) {
        const isoHome = readProcEnvVar(ctx.pid, 'KIMI_CODE_HOME', procRoot);
        const candidateDirs = dedupePaths([
          ...(isoHome ? expandTildeCandidates(join(isoHome, 'locks', 'sessions'), homeCandidates) : []),
          ...locksDirCandidates,
        ]);
        const seenDirs = new Set();
        for (const dir of candidateDirs) {
          if (seenDirs.has(dir)) continue;
          seenDirs.add(dir);
          if (!existsSync(dir)) continue;
          let entries;
          try { entries = readdirSync(dir); } catch { continue; }
          for (const f of entries) {
            if (!f.endsWith('.lock')) continue;
            const fileSid = /^((?:session_)?[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.lock$/i.exec(f)?.[1] ?? null;
            let j;
            try { j = JSON.parse(readFileHeadUtf8(join(dir, f), 4096)); } catch { continue; }
            if (!j || typeof j !== 'object') continue;
            if (ctx.pid == null || j.pid == null) continue;
            if (Number(j.pid) !== Number(ctx.pid) || !isPidAlive(j.pid, procRoot)) continue;
            const jsonSid = typeof j.sessionId === 'string' && j.sessionId ? j.sessionId : null;
            if (!fileSid && !jsonSid) continue; // 两者皆空：无法定位会话，继续扫其它锁
            return { nativeId: fileSid || jsonSid, how: 'kimi 锁文件 pid精确' };
          }
        }
      }
      // 1) 锁文件宽松解析（锁文件格式未固化：JSON 且含 sessionId/workDir 任一即采用，否则跳过；cwd 可比对时仅收同项目）
      const locksDir = defaultLocksDir;
      const lockHits = [];
      try {
        if (existsSync(locksDir)) {
          for (const f of readdirSync(locksDir)) {
            const full = join(locksDir, f);
            let st;
            try { st = statSync(full); } catch { continue; }
            if (!st.isFile()) continue;
            let j;
            try { j = JSON.parse(readFileHeadUtf8(full, 4096)); } catch { continue; }
            if (!j || typeof j !== 'object') continue;
            const sid = typeof j.sessionId === 'string' ? j.sessionId : (typeof j.session_id === 'string' ? j.session_id : null);
            const wd = typeof j.workDir === 'string' ? j.workDir : (typeof j.cwd === 'string' ? j.cwd : null);
            if (!sid && !wd) continue;
            if (ctx.cwd && wd && wd !== ctx.cwd) continue;
            if (sid) lockHits.push({ sid, m: st.mtimeMs });
          }
        }
      } catch { /* 锁目录不可读 */ }
      if (lockHits.length) {
        lockHits.sort((a, b) => b.m - a.m);
        return { nativeId: lockHits[0].sid, how: 'kimi 锁文件' };
      }
      // 2) /proc/<pid>/fd 精确反查进程当前打开的 wire.jsonl（主路径）
      if (ctx.pid) {
        const fdId = findProcOpenFileMatch(
          ctx.pid,
          (t) => /\/sessions\/[^/]+\/(session_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/agents\/[^/]+\/wire\.jsonl$/i.exec(t)?.[1] ?? null,
          ctx.procRoot || '/proc'
        );
        if (fdId) return { nativeId: fdId, how: 'proc fd wire.jsonl 精确' };
      }
      // 3) 兑底：session_index.jsonl 按 workDir=cwd 过滤后按 state.json mtime 降序（I-111：候选取首个存在者）
      if (ctx.cwd) {
        const statMs = (p) => { try { return statSync(p).mtimeMs; } catch { return 0; } };
        const hits = readKimiIndexRows(store, homeCandidates)
          .filter((r) => r.workDir === ctx.cwd)
          .map((r) => ({ ...r, m: statMs(join(r.sessionDir, 'state.json')) }))
          .filter((r) => r.m > 0)
          .sort((a, b) => b.m - a.m);
        if (hits.length) return { nativeId: hits[0].sessionId, how: 'index cwd 降序兑底' };
      }
      return { nativeId: '?', how: appendTriedDirs('kimi 会话未命中', tried) };
    }
  } catch (e) {
    return { nativeId: '?', how: `反查异常: ${e.message}` };
  }
  return { nativeId: '?', how: `不支持的 store 类型: ${store.type}` };
}

export function nativeFileExists(engine, nativeId, opts = {}) {
  if (!nativeId || nativeId === '?' || nativeId === '—') return false;
  const spec = getEngineSpec(engine);
  const store = spec?.sessionStore;
  if (!store) return false;
  try {
    if (store.type === 'claudeJson') {
      const candidateDirs = [];
      if (opts.claudeConfigDir) candidateDirs.push(join(expandTilde(opts.claudeConfigDir), 'projects'));
      candidateDirs.push(expandTilde(store.projectsDir));
      for (const pdir of candidateDirs) {
        if (!existsSync(pdir)) continue;
        for (const proj of readdirSync(pdir)) {
          if (existsSync(join(pdir, proj, `${nativeId}.jsonl`))) return true;
        }
      }
      return false;
    }
    if (store.type === 'codexRollout') {
      return collectCodexRollouts(store.sessionsDir).some((f) => f.includes(nativeId));
    }
    if (store.type === 'agyDb') {
      // A7（I-114）：原生文件存在性在全部候选 HOME（/proc environ → opts.home → codinghub.agy_home 标签
      // → 宿主）下展开——隔离实例软链 conversations 或调用方继承隔离 HOME 时不再漏检。
      const homes = resolveHomeCandidates({ pid: opts.pid ?? opts.fgPid ?? null, procRoot: opts.procRoot || '/proc', home: opts.home ?? null });
      if (typeof opts.agyHome === 'string' && opts.agyHome) homes.unshift(opts.agyHome);
      for (const cdir of expandTildeCandidates(store.conversationsDir, dedupePaths(homes))) {
        if (existsSync(join(cdir, `${nativeId}.db`))) return true;
      }
      return false;
    }
    if (store.type === 'sqlite') {
      const db = openSqliteRo(store.dbPath);
      if (!db) return false;
      try {
        const tbl = safeIdent(store.table);
        const idC = safeIdent(store.idCol);
        const extra = store.whereSql ? ` AND (${store.whereSql})` : '';
        const row = db.prepare(`SELECT 1 AS ok FROM ${tbl} WHERE ${idC} = ?${extra} LIMIT 1`).get(nativeId);
        return Boolean(row?.ok);
      } finally {
        db.close();
      }
    }
    if (store.type === 'piSessions') {
      return collectPiSessions(store.sessionsDir).some((f) => f.includes(nativeId) || piSessionIdFromFile(f) === nativeId);
    }
    if (store.type === 'kimiWire') {
      return findKimiSessionDirs(store, nativeId).some((d) => existsSync(join(d, 'agents', 'main', 'wire.jsonl')));
    }
  } catch {
    return false;
  }
  return false;
}

/**
 * I-086 只读枚举目标引擎全部既有原生会话 ID（返回 Set<string>；永不抛错，任何异常返回已收集子集）：
 * 覆盖全部 6 类 sessionStore——codexRollout 扫 rollout 文件名末尾 UUID + 首行 session_meta.payload.id；
 * claudeJson 扫 projectsDir（及 opts.claudeConfigDir）下所有 <id>.jsonl 去后缀；agyDb 扫
 * conversationsDir 下所有 <uuid>.db 去后缀；piSessions 扫 collectPiSessions 提取 session UUID；
 * kimiWire 扫 session_index.jsonl + locks/sessions/*.lock 提取 session_* ID；sqlite 只读查 idCol 全表。
 * rotate.mjs::execSurgery 跨引擎拉新前据此快照 preExistingIds，captureNewNativeId 只接受全新诞生的 ID。
 * I-111：接受 opts.pid / opts.procRoot / opts.home，全部注册表目录在候选 HOME（resolveHomeCandidates）
 * 下展开后取并集（手术进程继承隔离 HOME 时仍能快照到真实用户 HOME 的既有会话）。
 */
export function listEngineSessionIds(engine, opts = {}) {
  const out = new Set();
  try {
    const store = getEngineSpec(engine)?.sessionStore;
    if (!store) return out;
    // I-111：快照候选 HOME = [/proc environ HOME（终端 shell pid，生产覆盖宿主真实注册表）, opts.home,
    //   os.homedir()]——刻意不含 passwd 兑底（历史套件夹具复用宿主真实会话 id，passwd 全量并入会把
    //   无关真实会话计入排除集；生产宿主真实 HOME 已由 shell pid environ 覆盖）。
    const homeCandidates = dedupePaths([
      opts.pid != null ? readProcEnvVar(opts.pid, 'HOME', opts.procRoot || '/proc') : null,
      typeof opts.home === 'string' ? opts.home.trim() : null,
      (() => { try { return homedir(); } catch { return null; } })(),
    ].filter((p) => typeof p === 'string' && p && p.startsWith('/')));
    if (store.type === 'codexRollout') {
      const procRoot = opts.procRoot || '/proc';
      const sessionPids = (opts.pid != null || opts.fgPid != null || opts.termPid != null)
        ? collectCodexSessionPids({ pid: opts.pid ?? opts.fgPid, fgPid: opts.fgPid, termPid: opts.termPid ?? opts.pid, fgArgv: opts.fgArgv }, procRoot)
        : [];
      const envPids = dedupePaths([opts.pid, opts.fgPid, opts.termPid, ...sessionPids].filter((v) => v != null).map(String)).map(Number);
      const codexHomeSessions = [];
      const allHomeCandidates = dedupePaths([
        ...envPids.map((p) => readProcEnvVar(p, 'HOME', procRoot)),
        ...homeCandidates,
      ].filter((p) => typeof p === 'string' && p && p.startsWith('/')));
      for (const p of envPids) {
        const ch = readProcEnvVar(p, 'CODEX_HOME', procRoot);
        if (ch) codexHomeSessions.push(...expandTildeCandidates(join(ch, 'sessions'), allHomeCandidates));
      }
      const dirCandidates = dedupePaths([
        ...codexHomeSessions,
        ...expandTildeCandidates(store.sessionsDir, allHomeCandidates),
      ]);
      const seenReal = new Set();
      for (const d of dirCandidates) {
        const rp = (() => { try { return realpathSync(d); } catch { return d; } })();
        if (seenReal.has(rp)) continue;
        seenReal.add(rp);
        for (const f of collectCodexRollouts(d)) {
          const m = /([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$/i.exec(f);
          if (m?.[1]) out.add(m[1]);
          const first = readFileHeadUtf8(f, 8192).split('\n')[0];
          try {
            const meta = JSON.parse(first)?.payload;
            const id = meta?.id ?? meta?.session_id;
            if (typeof id === 'string' && id.trim()) out.add(id.trim());
          } catch { /* 坏行跳过 */ }
        }
      }
    } else if (store.type === 'claudeJson') {
      const projectDirs = dedupePaths([
        ...(opts.claudeConfigDir ? [join(expandTilde(opts.claudeConfigDir), 'projects')] : []),
        ...expandTildeCandidates(store.projectsDir, homeCandidates),
      ]);
      for (const pdir of projectDirs) {
        let projects;
        try { projects = readdirSync(pdir); } catch { continue; }
        for (const proj of projects) {
          let files;
          try { files = readdirSync(join(pdir, proj)); } catch { continue; }
          for (const f of files) {
            const m = /^(.+)\.jsonl$/.exec(f);
            if (m?.[1]) out.add(m[1]);
          }
        }
      }
    } else if (store.type === 'agyDb') {
      for (const cdir of expandTildeCandidates(store.conversationsDir, homeCandidates)) {
        let files;
        try { files = readdirSync(cdir); } catch { continue; }
        for (const f of files) {
          const m = /^(.+)\.db$/.exec(f);
          if (m?.[1]) out.add(m[1]);
        }
      }
    } else if (store.type === 'piSessions') {
      const seenReal = new Set();
      for (const cdir of expandTildeCandidates(store.sessionsDir, homeCandidates)) {
        const rp = (() => { try { return realpathSync(cdir); } catch { return cdir; } })();
        if (seenReal.has(rp)) continue;
        seenReal.add(rp);
        for (const f of collectPiSessions(cdir)) {
          const sid = piSessionIdFromFile(f);
          if (sid) out.add(sid);
        }
      }
    } else if (store.type === 'kimiWire') {
      for (const r of readKimiIndexRows(store, homeCandidates)) {
        if (r.sessionId) out.add(r.sessionId);
      }
      const homeDirCandidates = expandTildeCandidates(store.homeDir || '~/.kimi-code', homeCandidates);
      const locksCandidates = store.locksDir
        ? dedupePaths([...expandTildeCandidates(store.locksDir, homeCandidates)])
        : dedupePaths(homeDirCandidates.map((h) => join(h, 'locks', 'sessions')));
      for (const locksDir of locksCandidates) {
        let entries;
        try { entries = readdirSync(locksDir); } catch { continue; }
        for (const f of entries) {
          const m = /^((?:session_)?[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.lock$/i.exec(f);
          if (m?.[1]) out.add(m[1]);
        }
      }
    } else if (store.type === 'sqlite') {
      const dbPath = expandTildeCandidates(store.dbPath, homeCandidates).find((p) => existsSync(p)) ?? null;
      const db = dbPath ? openSqliteRo(dbPath) : null;
      if (!db) return out;
      try {
        const rows = db.prepare(`SELECT ${safeIdent(store.idCol)} AS sid FROM ${safeIdent(store.table)}`).all();
        for (const r of rows) {
          if (r?.sid !== null && r?.sid !== undefined) out.add(String(r.sid));
        }
      } finally {
        db.close();
      }
    }
  } catch { /* 永不抛错：返回已收集子集 */ }
  return out;
}

/** 判断 Linux PID 是否真实存活（读 /proc/<pid>/stat 排除 Zombie 'Z' 与 Dead 'X'；G-012 / I-017）。 */
export function isPidAlive(pid, procRoot = '/proc') {
  const n = Number(pid);
  if (!Number.isInteger(n) || n <= 0) return false;
  const pdir = join(procRoot, String(n));
  try {
    const stat = readFileSync(join(pdir, 'stat'), 'utf8');
    const rp = stat.lastIndexOf(')');
    if (rp < 0) return false;
    const ch = stat.slice(rp + 2, rp + 3);
    return Boolean(ch && ch !== 'Z' && ch !== 'X' && ch !== 'x');
  } catch (e) {
    if (e?.code === 'ENOENT' || e?.code === 'ESRCH' || e?.code === 'ENOTDIR') return false;
    return existsSync(pdir);
  }
}

/** 读取进程 VmRSS（MiB）；不可达或僵尸态返回 null。 */
export function readPidRssMb(pid, procRoot = '/proc') {
  if (!isPidAlive(pid, procRoot)) return null;
  try {
    const status = readFileSync(join(procRoot, String(Number(pid)), 'status'), 'utf8');
    const m = /^VmRSS:\s+(\d+)\s+kB/m.exec(status);
    return m ? Math.round(Number(m[1]) / 1024) : null;
  } catch {
    return null;
  }
}

export function nativeProcessAlive(engine, nativeId, opts = {}) {
  const spec = getEngineSpec(engine);
  const liv = spec?.liveness;
  if (!liv || liv.type === 'none') return false;
  const procRoot = opts.procRoot || '/proc';
  try {
    if (liv.type === 'claudeSocket') {
      const dirs = [];
      if (opts.claudeConfigDir) dirs.push(join(expandTilde(opts.claudeConfigDir), 'sessions'));
      dirs.push(spec.sessionStore.sessionsDir);
      for (const sdir of dirs) {
        const j = findClaudeSessionJsonById(sdir, nativeId);
        if (!j) continue;
        const pidAlive = Number.isInteger(j.pid) && isPidAlive(j.pid, procRoot);
        const sockAlive = Boolean(j.messagingSocketPath) && existsSync(j.messagingSocketPath);
        if (pidAlive && sockAlive) return true;
      }
      return false;
    }
    if (liv.type === 'codexProc') {
      if (!nativeId || nativeId === '?' || nativeId === '—') return false;
      const { procMap } = snapshotProcTree(procRoot);
      const liveRemoteUris = new Set();
      const liveCodexClientPpids = new Set();
      const privateAppServerMatches = [];
      const lockSuffix = `thread-writer-locks/${nativeId}.lock`;

      for (const [pid, info] of procMap) {
        const tokens = info.tokens;
        const cmdline = tokens.join(' ');
        if (!tokens.some((t) => isCodexBinaryToken(t)) && !/\bcodex\b/.test(cmdline)) continue;
        // I-096：Codex 0.170+ 后台 `codex app-server --managed-daemon` 守护进程绝不误判为前台存活 survivor
        if (isCodexManagedDaemonTokens(tokens) || /--managed-daemon/i.test(cmdline)) continue;

        if (isCodexAppServerTokens(tokens) || /\bapp-server\b/i.test(cmdline)) {
          // 跳过无 --listen / stdio / 空 path unix:// 的 app-server
          const listenUri = extractFlagSocketUri(tokens, '--listen');
          if (!listenUri) continue;
          let holdsSessionFd = false;
          try {
            for (const fd of readdirSync(join(procRoot, String(pid), 'fd'))) {
              try {
                const target = readlinkSync(join(procRoot, String(pid), 'fd', fd));
                if ((target.includes(nativeId) && target.endsWith('.jsonl'))
                  || target.endsWith(`/${lockSuffix}`) || target === lockSuffix) {
                  holdsSessionFd = true;
                  break;
                }
              } catch { /* ignore */ }
            }
          } catch { /* ignore */ }
          if (holdsSessionFd) privateAppServerMatches.push({ pid, ppid: info.ppid, listenUri });
          continue;
        }

        // 跳过启动包装器自身（仅认真实 codex 客户端进程，防客户端已死而包装器瞬时残留误判）
        const isLauncherWrapper = tokens.some((t) => basename(t).startsWith('codex-pane-launch'));
        if (isLauncherWrapper) continue;

        if (cmdline.includes(nativeId)) return true;
        try {
          for (const fd of readdirSync(join(procRoot, String(pid), 'fd'))) {
            try {
              const target = readlinkSync(join(procRoot, String(pid), 'fd', fd));
              if ((target.includes(nativeId) && target.endsWith('.jsonl'))
                || target.endsWith(`/${lockSuffix}`) || target === lockSuffix) {
                return true;
              }
            } catch { /* ignore */ }
          }
        } catch { /* ignore */ }

        const remoteUri = extractFlagSocketUri(tokens, '--remote');
        if (remoteUri) liveRemoteUris.add(remoteUri);
        if (info.ppid && info.ppid > 1) liveCodexClientPpids.add(info.ppid);
      }

      for (const m of privateAppServerMatches) {
        if (liveRemoteUris.has(m.listenUri)) return true;
        if (m.ppid && m.ppid > 1 && liveCodexClientPpids.has(m.ppid)) {
          const parent = procMap.get(m.ppid) ?? { tokens: readProcCmdlineTokens(m.ppid, procRoot), comm: readProcStatInfo(m.ppid, procRoot)?.comm ?? '' };
          if (isShellOrLauncherParent(parent.tokens, parent.comm)) return true;
        }
      }
      return false;
    }
    if (liv.type === 'procFdDb') {
      // A7（I-114）：dbPath 在全部候选 HOME（/proc environ → opts.home → codinghub.agy_home 标签 → 宿主）下
      // 展开，且两侧均取 realpath 后比较——隔离目录软链（副号 conversations → 宿主）场景，fd 目标是真实
      // 路径而调用方展开是软链形，直比字符串会漏判活进程（防双拉失效）。保留 pid/fd 归属约束不变。
      const homes = resolveHomeCandidates({ pid: opts.pid ?? opts.fgPid ?? null, procRoot, home: opts.home ?? null });
      if (typeof opts.agyHome === 'string' && opts.agyHome) homes.unshift(opts.agyHome);
      const dbRawCandidates = dedupePaths([
        ...expandTildeCandidates(spec.sessionStore.conversationsDir, dedupePaths(homes)).map((c) => join(c, `${nativeId}.db`)),
        join(expandTilde(spec.sessionStore.conversationsDir), `${nativeId}.db`),
      ]);
      const dbReals = dedupePaths(dbRawCandidates.map((p) => { try { return realpathSync(p); } catch { return p; } }));
      for (const pid of readdirSync(procRoot)) {
        if (!/^\d+$/.test(pid) || !isPidAlive(pid, procRoot)) continue;
        try {
          for (const fd of readdirSync(join(procRoot, pid, 'fd'))) {
            try {
              const target = readlinkSync(join(procRoot, pid, 'fd', fd));
              const targetReal = realpathSync(target); // 断链/已删 target realpath 失败 → 视为非命中
              if (dbReals.includes(targetReal)) return true;
            } catch { /* 无权 */ }
          }
        } catch { /* 无权/已退 */ }
      }
      return false;
    }
    if (liv.type === 'sqlitePresence') {
      const db = openSqliteRo(liv.dbPath || spec.sessionStore.dbPath);
      if (!db) return false;
      try {
        const tbl = safeIdent(liv.table);
        const sCol = safeIdent(liv.sessionCol);
        const pCol = safeIdent(liv.pidCol);
        const rows = db.prepare(`SELECT ${pCol} AS pid FROM ${tbl} WHERE ${sCol} = ?`).all(nativeId);
        for (const r of rows) {
          if (r?.pid && isPidAlive(r.pid)) return true;
        }
        return false;
      } finally {
        db.close();
      }
    }
    if (liv.type === 'piProc') {
      for (const pid of readdirSync(procRoot)) {
        if (!/^\d+$/.test(pid) || !isPidAlive(pid, procRoot)) continue;
        let cmdline = '';
        try { cmdline = readFileSync(join(procRoot, pid, 'cmdline'), 'utf8').replace(/\0/g, ' '); } catch { continue; }
        if (!/(?:^|[\s/])pi(?:\s|$)|pi-coding-agent/.test(cmdline)) continue;
        if (cmdline.includes(nativeId)) return true;
        try {
          for (const fd of readdirSync(join(procRoot, pid, 'fd'))) {
            try {
              const target = readlinkSync(join(procRoot, pid, 'fd', fd));
              if (target.includes(nativeId) && target.endsWith('.jsonl')) return true;
            } catch { /* ignore */ }
          }
        } catch { /* ignore */ }
      }
      return false;
    }
    if (liv.type === 'kimiProc') {
      for (const pid of readdirSync(procRoot)) {
        if (!/^\d+$/.test(pid) || !isPidAlive(pid, procRoot)) continue;
        let cmdline = '';
        try { cmdline = readFileSync(join(procRoot, pid, 'cmdline'), 'utf8').replace(/\0/g, ' '); } catch { continue; }
        if (!/(?:^|[\s/])kimi(?:\s|$)/.test(cmdline)) continue;
        if (cmdline.includes(nativeId)) return true;
        try {
          for (const fd of readdirSync(join(procRoot, pid, 'fd'))) {
            try {
              const target = readlinkSync(join(procRoot, pid, 'fd', fd));
              if (target.includes(nativeId) && target.endsWith('.jsonl')) return true;
            } catch { /* ignore */ }
          }
        } catch { /* ignore */ }
      }
      return false;
    }
  } catch {
    return false;
  }
  return false;
}

export function nativeCwd(engine, nativeId) {
  const spec = getEngineSpec(engine);
  const store = spec?.sessionStore;
  if (!store || !nativeId || nativeId === '?' || nativeId === '—') return null;
  try {
    if (store.type === 'claudeJson') {
      return findClaudeSessionJsonById(store.sessionsDir, nativeId)?.cwd ?? null;
    }
    if (store.type === 'codexRollout') {
      for (const f of collectCodexRollouts(store.sessionsDir)) {
        if (!f.includes(nativeId)) continue;
        const first = readFileSync(f, 'utf8').split('\n')[0];
        try {
          const cwd = JSON.parse(first)?.payload?.cwd;
          if (cwd) return cwd;
        } catch { /* 坏行 */ }
      }
      return null;
    }
    if (store.type === 'sqlite') {
      const db = openSqliteRo(store.dbPath);
      if (!db) return null;
      try {
        const tbl = safeIdent(store.table);
        const idC = safeIdent(store.idCol);
        const cwdC = safeIdent(store.cwdCol);
        const row = db.prepare(`SELECT ${cwdC} AS cwd FROM ${tbl} WHERE ${idC} = ? LIMIT 1`).get(nativeId);
        return row?.cwd ?? null;
      } finally {
        db.close();
      }
    }
    if (store.type === 'piSessions') {
      for (const f of collectPiSessions(store.sessionsDir)) {
        if (!f.includes(nativeId) && piSessionIdFromFile(f) !== nativeId) continue;
        const first = readFileHeadUtf8(f, 4096).split('\n')[0];
        try {
          const cwd = JSON.parse(first)?.cwd;
          if (cwd) return cwd;
        } catch { /* ignore */ }
      }
      return null;
    }
    if (store.type === 'kimiWire') {
      // 优先 state.json 的 cwd；兑底 session_index.jsonl 的 workDir
      for (const d of findKimiSessionDirs(store, nativeId)) {
        try {
          const j = JSON.parse(readFileSync(join(d, 'state.json'), 'utf8'));
          if (typeof j?.cwd === 'string' && j.cwd) return j.cwd;
        } catch { /* 坏 state.json */ }
      }
      for (const r of readKimiIndexRows(store)) {
        if (r.sessionId === nativeId || r.sessionDir.includes(nativeId)) {
          if (r.workDir) return r.workDir;
        }
      }
      return null;
    }
  } catch {
    return null;
  }
  return null;
}

export function fullAccessFlags(engine) {
  const spec = getEngineSpec(engine);
  return Array.isArray(spec?.fullAccessFlags) ? spec.fullAccessFlags.slice() : [];
}

export function getSessionArgSpec(engine) {
  const sa = getEngineSpec(engine)?.sessionArg ?? null;
  if (!sa) return null;
  if (sa.kind === 'subcommand') {
    return {
      kind: 'subcommand',
      word: sa.word,
      valueFlags: Array.isArray(sa.valueFlags) ? sa.valueFlags.slice() : [],
    };
  }
  return {
    kind: 'flag',
    flag: sa.flag,
    aliases: Array.isArray(sa.aliases) ? sa.aliases.slice() : [],
  };
}

export function getAllSessionFlags() {
  const out = [];
  const seen = new Set();
  const push = (f) => {
    if (typeof f !== 'string' || !f || seen.has(f)) return;
    seen.add(f);
    out.push(f);
  };
  for (const spec of Object.values(loadEngines().engines)) {
    const sa = spec?.sessionArg;
    if (sa?.kind === 'flag' || sa?.flag) {
      push(sa.flag);
      for (const a of sa.aliases || []) push(a);
    }
  }
  for (const f of FALLBACK_SESSION_FLAGS) push(f);
  return out;
}

export function launchArgvTokens(engine, fullAccess = true, opts = {}) {
  const spec = getEngineSpec(engine);
  if (!spec?.launchCmd) return null;
  const tpl = fullAccess ? (spec.launchCmd.fullAccess || spec.launchCmd.standard) : spec.launchCmd.standard;
  if (!tpl) return null;
  const toks = tpl.trim().split(/\s+/).filter(Boolean);
  return opts?.disableNativeSubagents
    ? appendDisableNativeSubagentFlags(engine, toks, true)
    : toks;
}

export function launchArgv(engine, fullAccess = true, opts = {}) {
  const toks = launchArgvTokens(engine, fullAccess, opts);
  if (!toks || !toks.length) return null;
  return opts?.disableNativeSubagents
    ? toks.map(formatDisableFlagShellToken).join(' ')
    : toks.join(' ');
}

export function resumeArgvTokens(engine, nativeId, fullAccess = true, opts = {}) {
  const spec = getEngineSpec(engine);
  if (!spec?.resumeCmd) return null;
  if (!/^[A-Za-z0-9._-]+$/.test(String(nativeId ?? ''))) return null;
  const tpl = fullAccess ? (spec.resumeCmd.fullAccess || spec.resumeCmd.standard) : spec.resumeCmd.standard;
  if (!tpl) return null;
  const sid = String(nativeId);
  const toks = tpl.trim().split(/\s+/).filter(Boolean).map((tok) => tok.replace(/\{id\}/g, sid));
  return opts?.disableNativeSubagents
    ? appendDisableNativeSubagentFlags(engine, toks, true)
    : toks;
}

export function resumeArgv(engine, nativeId, fullAccess = true, opts = {}) {
  const toks = resumeArgvTokens(engine, nativeId, fullAccess, opts);
  if (!toks || !toks.length) return null;
  return opts?.disableNativeSubagents
    ? toks.map(formatDisableFlagShellToken).join(' ')
    : toks.join(' ');
}

// ===== 会话存储体积探测（阶段 021 / D-014：watchdog 分引擎体积警示与 rotate 新生清洗共用只读取数） =====

// agy presence 锁命名严格对齐 Ovis agy-store.ts 的 LOCK 正则（~/.gemini/antigravity-cli/presence/<uuid>.lock）
const AGY_PRESENCE_LOCK_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.lock$/i;
const NULL_STORAGE = { dbBytes: null, jsonlBytes: null, jsonlPath: null, dbPath: null, rssMb: null, displayLabel: null };

function statSizeOrNull(p) {
  try { return statSync(p).size; } catch { return null; }
}

function formatMbLabel(bytes) {
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

/**
 * 从进程当前持有的 presence/<uuid>.lock（/proc/<pid>/fd 符号链接）推导 agy 真实数据根目录。
 * 严格对齐 Ovis agyStoreFromLocks：收集全部命中锁并 realpathSync 规范化，仅当唯一锁可信才返回
 * root = dirname(dirname(lock))，兼容 agent_panel 隔离实例的软链布局（conversations/brain/presence
 * 软链回宿主时推导出宿主真实根）；多锁/零锁/锁失效一律返回 null（调用方回退默认根）。
 */
function resolveAgyRootFromProcFd(pid, procRoot = '/proc') {
  const locks = new Set();
  for (const target of collectProcOpenFileMatches(
    pid,
    (t) => (AGY_PRESENCE_LOCK_RE.test(basename(t)) && basename(dirname(t)) === 'presence' ? t : null),
    procRoot
  )) {
    try {
      const canonical = realpathSync(target);
      if (basename(dirname(canonical)) !== 'presence' || !AGY_PRESENCE_LOCK_RE.test(basename(canonical)) || !statSync(canonical).isFile()) continue;
      locks.add(canonical);
    } catch { /* 锁文件已消失或软链断裂 */ }
  }
  if (locks.size !== 1) return null;
  return dirname(dirname([...locks][0]));
}

/** agy：定位 <root>/conversations/<id>.db（含 -wal 累计）与 <root>/brain/<id>/.system_generated/logs/transcript_full.jsonl。 */
function measureAgyStorage(nativeId, opts) {
  if (!nativeId || nativeId === '?' || nativeId === '—') {
    return { dbBytes: null, jsonlBytes: null, jsonlPath: null, dbPath: null, displayLabel: null };
  }
  const procRoot = opts.procRoot || '/proc';
  const store = getEngineSpec('agy').sessionStore;
  // A7（I-114）：根候选 = fd 锁推导真实根（最高优先，021 B1/B2 语义不变）→ resolveHomeCandidates 全候选
  // HOME（/proc environ → opts.home → codinghub.agy_home 标签 → 宿主）的 .gemini/antigravity-cli → 默认根；
  // 取第一个真实存有 conversations/<id>.db 的根，全未命中回退 fd 根/默认根（返回 null 字段，行为不变）。
  const defaultRoot = dirname(expandTilde(store.conversationsDir));
  const fdRoot = opts.fgPid ? resolveAgyRootFromProcFd(opts.fgPid, procRoot) : null;
  const homes = resolveHomeCandidates({ pid: opts.fgPid ?? null, procRoot, home: opts.home ?? null });
  if (typeof opts.agyHome === 'string' && opts.agyHome) homes.unshift(opts.agyHome);
  const roots = dedupePaths([
    fdRoot,
    ...expandTildeCandidates(store.conversationsDir, dedupePaths(homes)).map((c) => dirname(c)),
    defaultRoot,
  ]);
  const root = roots.find((r) => statSizeOrNull(join(r, 'conversations', `${nativeId}.db`)) !== null)
    ?? fdRoot ?? roots[roots.length - 1] ?? defaultRoot;
  const dbPath = join(root, 'conversations', `${nativeId}.db`);
  const dbSize = statSizeOrNull(dbPath);
  const dbBytes = dbSize === null ? null : dbSize + (statSizeOrNull(`${dbPath}-wal`) || 0);
  const jsonlPath = join(root, 'brain', nativeId, '.system_generated', 'logs', 'transcript_full.jsonl');
  const jsonlBytes = statSizeOrNull(jsonlPath);
  const parts = [];
  if (jsonlBytes !== null) parts.push(formatMbLabel(jsonlBytes));
  if (dbBytes !== null) parts.push(`DB ${formatMbLabel(dbBytes)}`);
  return {
    dbBytes,
    jsonlBytes,
    jsonlPath: jsonlBytes === null ? null : jsonlPath,
    dbPath: dbBytes === null ? null : dbPath,
    displayLabel: parts.length ? parts.join(' / ') : null,
  };
}

/** claude：优先经 /proc environ 的 CLAUDE_CONFIG_DIR 兼容隔离实例，再回退宿主 projects 目录扫描 <proj>/<id>.jsonl。 */
function findClaudeTranscriptPath(nativeId, opts, procRoot) {
  const store = getEngineSpec('claude').sessionStore;
  const cfgDir = opts.fgPid ? readProcEnvVar(opts.fgPid, 'CLAUDE_CONFIG_DIR', procRoot) : null;
  const candidateDirs = cfgDir ? [join(expandTilde(cfgDir), 'projects'), expandTilde(store.projectsDir)] : [expandTilde(store.projectsDir)];
  const seen = new Set();
  for (const pdir of candidateDirs) {
    if (seen.has(pdir) || !existsSync(pdir)) continue;
    seen.add(pdir);
    for (const proj of readdirSync(pdir)) {
      const f = join(pdir, proj, `${nativeId}.jsonl`);
      if (existsSync(f)) return f;
    }
  }
  return null;
}

/** codex：递归收集 ~/.codex/sessions 及会话树 CODEX_HOME/sessions 下 rollout-*.jsonl，按路径含 id 过滤取最近修改一份。 */
function findCodexRolloutPath(nativeId, opts = {}, procRoot = '/proc') {
  const store = getEngineSpec('codex').sessionStore;
  const sessionPids = (opts.fgPid != null || opts.termPid != null || opts.pid != null)
    ? collectCodexSessionPids({ pid: opts.pid ?? opts.fgPid, fgPid: opts.fgPid, termPid: opts.termPid, fgArgv: opts.fgArgv }, procRoot)
    : [];
  for (const spid of sessionPids) {
    const fdHit = findProcOpenFileMatch(
      spid,
      (t) => (t.includes(nativeId) && /rollout-.*?\.jsonl$/i.test(t) ? t : null),
      procRoot,
    );
    if (fdHit && existsSync(fdHit)) return fdHit;
  }
  const envPids = dedupePaths([opts.fgPid, opts.pid, opts.termPid, ...sessionPids].filter((v) => v != null).map(String)).map(Number);
  const homes = dedupePaths([
    ...envPids.map((p) => readProcEnvVar(p, 'HOME', procRoot)).filter(Boolean),
    ...resolveHomeCandidates({ pid: opts.fgPid ?? opts.pid ?? null, procRoot, home: opts.home ?? null }),
  ]);
  const dirCandidates = [];
  for (const p of envPids) {
    const ch = readProcEnvVar(p, 'CODEX_HOME', procRoot);
    if (ch) dirCandidates.push(...expandTildeCandidates(join(ch, 'sessions'), homes));
  }
  dirCandidates.push(expandTilde(store.sessionsDir));
  dirCandidates.push(...expandTildeCandidates(store.sessionsDir, homes));
  const seenReal = new Set();
  const hits = [];
  for (const d of dedupePaths(dirCandidates)) {
    const rp = (() => { try { return realpathSync(d); } catch { return d; } })();
    if (seenReal.has(rp)) continue;
    seenReal.add(rp);
    for (const f of collectCodexRollouts(d)) {
      if (!f.includes(nativeId)) continue;
      try { hits.push({ f, m: statSync(f).mtimeMs }); } catch { /* ignore */ }
    }
  }
  hits.sort((a, b) => b.m - a.m);
  return hits[0]?.f ?? null;
}

/** pi：收集 ~/.pi/agent/sessions 下 *.jsonl，按路径含 id 或首行 session.id 命中取最近一份。 */
function findPiSessionPath(nativeId) {
  const store = getEngineSpec('pi').sessionStore;
  const hits = collectPiSessions(store.sessionsDir)
    .filter((f) => f.includes(nativeId) || piSessionIdFromFile(f) === nativeId)
    .map((f) => ({ f, m: statSync(f).mtimeMs }))
    .sort((a, b) => b.m - a.m);
  return hits[0]?.f ?? null;
}

/** kimi：定位 sessions/<wd>/<session>/agents/main/wire.jsonl（路径含 id 命中取最近一份）。 */
function findKimiWirePath(nativeId) {
  const store = getEngineSpec('kimi').sessionStore;
  const hits = findKimiSessionDirs(store, nativeId)
    .map((d) => join(d, 'agents', 'main', 'wire.jsonl'))
    .filter((f) => existsSync(f))
    .map((f) => ({ f, m: statSync(f).mtimeMs }))
    .sort((a, b) => b.m - a.m);
  return hits[0]?.f ?? null;
}

/**
 * 只读探测某引擎当前会话的存储体积（零副作用：仅 stat 文件与读 /proc 元数据，绝不打开 .db、绝不写盘）。
 * 返回形状（字段找不到时为 null，绝不抛错——watchdog 会对全部在线席批量调用）：
 *   - agy:               { dbBytes, jsonlBytes, jsonlPath, dbPath, displayLabel }
 *   - claude/codex/pi/kimi: { jsonlBytes, jsonlPath, displayLabel }
 *   - zcode:             { rssMb, displayLabel }
 *   - 其他引擎:          全 null 字段
 * opts: { nativeId, cwd（统一接口形状预留，本函数按 nativeId 定位）, fgPid, procRoot }
 */
export function measureSessionStorage(engine, opts = {}) {
  try {
    const procRoot = opts.procRoot || '/proc';
    const nativeId = opts.nativeId;
    const idOk = nativeId && nativeId !== '?' && nativeId !== '—';
    if (engine === 'agy') return measureAgyStorage(nativeId, opts);
    if (engine === 'claude' || engine === 'codex' || engine === 'pi' || engine === 'kimi') {
      if (!idOk) return { jsonlBytes: null, jsonlPath: null, displayLabel: null };
      const f = engine === 'claude'
        ? findClaudeTranscriptPath(nativeId, opts, procRoot)
        : engine === 'codex'
          ? findCodexRolloutPath(nativeId, opts, procRoot)
          : engine === 'kimi'
            ? findKimiWirePath(nativeId)
            : findPiSessionPath(nativeId);
      const bytes = f ? statSizeOrNull(f) : null;
      return {
        jsonlBytes: bytes,
        jsonlPath: bytes === null ? null : f,
        displayLabel: bytes === null ? null : formatMbLabel(bytes),
      };
    }
    if (engine === 'zcode') {
      const rssMb = opts.fgPid ? readPidRssMb(opts.fgPid, procRoot) : null;
      return { rssMb, displayLabel: rssMb === null ? null : `RSS ${rssMb} MB` };
    }
    return { ...NULL_STORAGE };
  } catch {
    return { ...NULL_STORAGE };
  }
}

/**
 * 阶段 092 R1-1：按 engines.json sessionStore 约定只读定位某原生会话的 transcript/rollout 文件。
 * `home` / `configDir` 显式优先覆盖 `~`（隔离实例 / 复活时进程已死但 HOME 已知的场景）；
 * 未命中或只读扫描失败一律返回 null（绝不抛错）。
 *   - agy:    <home>/.gemini/antigravity-cli/brain/<nativeId>/.system_generated/logs/transcript_full.jsonl
 *   - claude: <configDir 或 home/.claude>/projects/<project>/<nativeId>.jsonl
 *   - codex/pi/omp/kimi: <home>/... 下 sessions 目录扫描（路径含 nativeId，取最近修改一份）
 */
export function resolveSessionTranscriptPath(engine, nativeId, { home = null, configDir = null } = {}) {
  if (!nativeId || nativeId === '?' || nativeId === '—') return null;
  const store = getEngineSpec(engine)?.sessionStore;
  if (!store) return null;
  const h = typeof home === 'string' && home.trim() ? expandTilde(home.trim()) : null;
  const cfg = typeof configDir === 'string' && configDir.trim() ? expandTilde(configDir.trim()) : null;
  // 把配置里的 `~/…` 按显式 home 展开（home 缺省时保持原 expandTilde 行为）。
  const withHome = (p) => {
    const s = String(p ?? '');
    if (!h) return expandTilde(s);
    if (s === '~') return h;
    if (s.startsWith('~/')) return join(h, s.slice(2));
    return expandTilde(s);
  };
  const latestByMtime = (files) => files
    .map((f) => ({ f, m: statSync(f).mtimeMs }))
    .sort((a, b) => b.m - a.m)[0]?.f ?? null;
  try {
    if (engine === 'agy') {
      const root = dirname(withHome(store.conversationsDir));
      const f = join(root, 'brain', nativeId, '.system_generated', 'logs', 'transcript_full.jsonl');
      return existsSync(f) ? f : null;
    }
    if (store.type === 'claudeJson') {
      const pdir = cfg ? join(cfg, 'projects') : (h ? join(h, '.claude', 'projects') : expandTilde(store.projectsDir));
      if (!existsSync(pdir)) return null;
      for (const proj of readdirSync(pdir)) {
        const f = join(pdir, proj, `${nativeId}.jsonl`);
        if (existsSync(f)) return f;
      }
      return null;
    }
    if (store.type === 'codexRollout' || store.type === 'piSessions') {
      const sessionsDir = withHome(store.sessionsDir);
      const collect = (d, out) => {
        let es;
        try { es = readdirSync(d, { withFileTypes: true }); } catch { return; }
        for (const e of es) {
          const full = join(d, e.name);
          if (e.isDirectory()) collect(full, out);
          else if (e.name.endsWith('.jsonl')) out.push(full);
        }
      };
      const files = [];
      collect(sessionsDir, files);
      return latestByMtime(files.filter((f) => f.includes(nativeId)));
    }
    if (store.type === 'kimiWire') {
      // sessions/<wd_*>/<session>/agents/main/wire.jsonl：路径含 nativeId（兼容 session_<uuid> 与裸 uuid）取最近一份
      const sroot = withHome(store.sessionsDir);
      if (!existsSync(sroot)) return null;
      const files = [];
      const collect = (d, depth) => {
        let es;
        try { es = readdirSync(d, { withFileTypes: true }); } catch { return; }
        for (const e of es) {
          const full = join(d, e.name);
          if (e.isDirectory() && depth < 4) collect(full, depth + 1);
          else if (e.isFile() && e.name === 'wire.jsonl' && full.includes(nativeId)) files.push(full);
        }
      };
      collect(sroot, 0);
      return latestByMtime(files);
    }
  } catch { /* 只读兜底失败不阻塞 */ }
  return null;
}

// ===== 会话运行时配置提取与模型/思考参数原语（阶段 042 · I-029 双模式会话重生） =====

const AGY_MODEL_SLUG_RE = /^[A-Za-z0-9][A-Za-z0-9._:-]*$/; // 合法 slug：不含空格/括号

const EFFORT_NAME_SET = new Set(['off', 'none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra', 'persistent', 'auto']);

/** agy 档位后缀（A12/C074 ③）：具体 ID 以 -low|-medium|-high|-xhigh|-max 结尾时拆基础 ID + 档位。 */
const AGY_EFFORT_SUFFIX_RE = /-(low|medium|high|xhigh|max)$/;

/**
 * agy 具体模型 ID 档位后缀拆分（A12 ③）：`gemini-4-neon-high` → { base: 'gemini-4-neon', effort: 'high' }；
 * 非档位后缀（如 -preview）或含空格值返回 null。buildModelEffortArgs 与 extractSessionRuntimeConfig 共用。
 */
function agySplitModelEffort(value) {
  const s = String(value ?? '').trim();
  if (!s || /\s/.test(s)) return null;
  const m = AGY_EFFORT_SUFFIX_RE.exec(s);
  if (!m) return null;
  const base = s.slice(0, s.length - m[0].length);
  if (!base || !AGY_MODEL_SLUG_RE.test(base)) return null;
  return { base, effort: m[1] };
}

/** agy 显示名活参数（C240）：基础 slug → 官方显示名前缀；绝不写死在代码里。 */
function agyDisplayPrefixMap() {
  const map = getRotateSpec('agy')?.modelDisplayNames;
  return map && typeof map === 'object' && !Array.isArray(map) ? map : {};
}

/** agy 档位 → 官方显示名后缀（如 high → High），同样来自 TOML 活参数。 */
function agyEffortLabelMap() {
  const map = getRotateSpec('agy')?.effortDisplayLabels;
  return map && typeof map === 'object' && !Array.isArray(map) ? map : {};
}

function agyEffortLabel(effort) {
  const key = typeof effort === 'string' ? effort.trim().toLowerCase() : '';
  if (!key) return null;
  for (const [k, v] of Object.entries(agyEffortLabelMap())) {
    if (String(k).trim().toLowerCase() === key && typeof v === 'string' && v.trim()) return v.trim();
  }
  return null;
}

function agyModelDisplayPrefix(base) {
  const key = typeof base === 'string' ? base.trim().toLowerCase() : '';
  if (!key) return null;
  for (const [k, v] of Object.entries(agyDisplayPrefixMap())) {
    if (String(k).trim().toLowerCase() === key && typeof v === 'string' && v.trim()) return v.trim();
  }
  return null;
}

function agyIsKnownDisplayPrefix(prefix) {
  const needle = typeof prefix === 'string' ? prefix.trim().toLowerCase() : '';
  if (!needle) return false;
  return Object.values(agyDisplayPrefixMap()).some((v) => typeof v === 'string' && v.trim().toLowerCase() === needle);
}

/**
 * agy 设置 model 反解析（A12 ① / C240）：显示名（如 `Gemini 4 Neon (High)`）→ 基础 ID + 档位提示。
 * 优先精确匹配 `[engine.rotate.modelDisplayNames]`（含 `Claude Opus 4.6` 这类带点显示名），
 * 再做括号档位剥离；slug 形原样校验；具体 ID 带档位后缀时就地拆分（③）。
 * 无法反解析（slug 校验不过）返回 null——绝不把未知显示名拼进命令行。
 */
function agyReverseDisplayModel(raw) {
  const s = String(raw ?? '').trim();
  if (!s) return null;
  const map = agyDisplayPrefixMap();
  const entries = Object.entries(map)
    .filter(([, v]) => typeof v === 'string' && v.trim())
    .map(([k, v]) => [k, v.trim()]);
  const exact = (text) => {
    const needle = text.toLowerCase();
    const hit = entries.find(([, v]) => v.toLowerCase() === needle);
    return hit ? hit[0] : null;
  };
  // ① 整个值就是一个官方显示名（含 `Orchestrator (Neon)` 这种括号在中间的名字）
  const exactSlug = exact(s);
  if (exactSlug) {
    const split = agySplitModelEffort(exactSlug);
    return { base: split ? split.base : exactSlug, effort: split ? split.effort : null };
  }
  // ② 尾部括号 = 档位后缀（Gemini 4 Neon (High) / Claude Opus 4.6 (High)）
  let effort = null;
  let base = s;
  const paren = /\(([^()]*)\)\s*$/.exec(s);
  if (paren) {
    const hint = paren[1].trim().toLowerCase();
    if (hint && EFFORT_NAME_SET.has(hint)) effort = hint;
    base = s.slice(0, paren.index).trim();
  }
  if (!base) return null;
  const mapped = exact(base);
  if (mapped) {
    const split = agySplitModelEffort(mapped);
    return { base: split ? split.base : mapped, effort: effort ?? split?.effort ?? null };
  }
  const slug = base.toLowerCase().replace(/\s+/g, '-');
  if (!AGY_MODEL_SLUG_RE.test(slug)) return null;
  const split = agySplitModelEffort(slug);
  if (split) return { base: split.base, effort: split.effort };
  return { base: slug, effort };
}

/** 引擎 model/effort 旗标声明 → 传值旗标集与前缀形规则（codex effortFlag 为 "-c model_reasoning_effort=" 前缀=形）。 */
function modelEffortFlags(engine) {
  const spec = getEngineSpec(engine);
  if (!spec) return { valueFlags: [], prefixRules: [] };
  const valueFlags = [];
  const prefixRules = [];
  const add = (flagStr) => {
    const parts = String(flagStr ?? '').trim().split(/\s+/).filter(Boolean);
    if (!parts.length) return;
    if (parts.length === 1) valueFlags.push(parts[0]);
    else prefixRules.push({ switch: parts[0], prefix: parts.slice(1).join(' ') });
  };
  add(spec.modelFlag);
  add(spec.effortFlag);
  if (engine === 'codex') {
    // codex 实际短旗标：-m = --model；-c 的长形 --config 同样携带 model_reasoning_effort=
    if (!valueFlags.includes('-m')) valueFlags.push('-m');
    if (!prefixRules.some((r) => r.switch === '--config')) prefixRules.push({ switch: '--config', prefix: 'model_reasoning_effort=' });
  }
  return { valueFlags, prefixRules };
}

/** 从 argv 词符提取旗标值（覆盖 --flag value 与 --flag=value 两形状；后继词符以 - 开头视为另一旗标不误吞）。 */
function extractFlagValues(tokens, flags) {
  const found = [];
  for (let i = 0; i < tokens.length; i++) {
    const tok = tokens[i];
    const hit = flags.find((f) => tok === f || tok.startsWith(`${f}=`));
    if (!hit) continue;
    if (tok.startsWith(`${hit}=`)) {
      found.push(tok.slice(hit.length + 1));
    } else if (i + 1 < tokens.length && !tokens[i + 1].startsWith('-')) {
      found.push(tokens[i + 1]);
      i++;
    }
  }
  return found;
}

/** 读取文件尾部若干行（倒扫 transcript 用；只读，最多 maxBytes，避免大 jsonl 全量入内存）。 */
function readFileTailLinesUtf8(filePath, maxBytes = 262_144) {
  let fd;
  try {
    fd = openSync(filePath, 'r');
    const size = Number(fstatSync(fd).size) || 0;
    if (size <= 0) return [];
    const start = Math.max(0, size - maxBytes);
    const len = size - start;
    const buf = Buffer.allocUnsafe(len);
    const n = readSync(fd, buf, 0, len, start);
    const lines = buf.subarray(0, n).toString('utf8').split('\n');
    if (start > 0) lines.shift(); // 尾部窗口首行可能是被截断的半行
    return lines;
  } catch {
    return [];
  } finally {
    if (fd !== undefined) {
      try { closeSync(fd); } catch { /* ignore */ }
    }
  }
}

/** transcript 倒扫时按引擎取行内 model 字段：claude message.model / requestedModel；codex payload.model；pi/kimi 顶层 model。 */
function modelFromTranscriptLine(engine, obj) {
  if (!obj || typeof obj !== 'object') return null;
  const str = (v) => (typeof v === 'string' && v.trim() ? v.trim() : null);
  if (engine === 'claude') {
    return str(obj.message?.model) || str(obj.requestedModel) || str(obj.message?.requestedModel) || str(obj.model);
  }
  if (engine === 'codex') {
    return str(obj.payload?.model)
      || str(obj.payload?.collaboration_mode?.settings?.model)
      || str(obj.model);
  }
  return str(obj.model) || str(obj.message?.model) || str(obj.modelId) || str(obj.model_id) || str(obj.usage?.record?.model);
}

/** transcript 倒扫时按引擎取行内 effort 字段（codex turn_context / claude 每轮档位 / pi 思考等级）。 */
function effortFromTranscriptLine(engine, obj) {
  if (!obj || typeof obj !== 'object') return null;
  const str = (v) => (typeof v === 'string' && v.trim() ? v.trim() : null);
  if (engine === 'claude') {
    return str(obj.message?.effort) || str(obj.message?.perTurnEffort) || str(obj.effort) || str(obj.perTurnEffort);
  }
  if (engine === 'codex') {
    const p = obj.payload;
    if (!p || typeof p !== 'object') return str(obj.effort) || str(obj.model_reasoning_effort) || str(obj.reasoning_effort);
    return str(p.effort)
      || str(p.model_reasoning_effort)
      || str(p.reasoning_effort)
      || str(p.collaboration_mode?.settings?.reasoning_effort);
  }
  return str(obj.effort) || str(obj.thinkingLevel) || str(obj.thinking) || str(obj.message?.effort) || str(obj.message?.thinkingLevel);
}

// ===== 阶段 092 R1-2：模型名规范化 / 实屏状态行解析（纯函数，零 I/O） =====

/** 模型名归一小写 kebab（去空白与装饰括号；保留 . _ / -）：`GPT-5.6-Luna` → `gpt-5.6-luna`。 */
function normalizeScreenModelId(raw) {
  const s = typeof raw === 'string' ? raw.trim() : '';
  if (!s) return null;
  const compact = s
    .replace(/[（(][^()（）]*[)）]/g, ' ')
    .replace(/\s+/g, '-')
    .replace(/[^A-Za-z0-9._/-]/g, '')
    .replace(/-+/g, '-')
    .replace(/^[-./]+|[-./]+$/g, '');
  return compact ? compact.toLowerCase() : null;
}

/** 模型名比对键（重生前后对比用）：去空白、小写化、空白转连字符；非字符串/空返回空串。 */
export function normalizeModelCompareKey(model) {
  if (typeof model !== 'string') return '';
  return model.trim().toLowerCase().replace(/\s+/g, '-');
}

const SCREEN_EFFORT_WORDS = 'none|minimal|low|medium|high|xhigh|max|ultra|persistent';

/** 取文本中最后一处匹配的指定捕获组（状态行/头部通常在屏幕底部，后出现者优先）。 */
function lastScreenMatch(pattern, text, group = 1) {
  let hit = null;
  pattern.lastIndex = 0;
  for (let m = pattern.exec(text); m; m = pattern.exec(text)) {
    if (typeof m[group] === 'string' && m[group].trim()) hit = m[group].trim();
    if (m[0] === '') pattern.lastIndex += 1;
  }
  return hit;
}

/** 正则字面量转义（agy 显示名前缀来自活动配置，绝不能把 `(` 等当分组）。 */
function escapeRegExpLiteral(s) {
  return String(s ?? '').replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

const SCREEN_DECOR_RE = /[\u2500-\u259f|]/;
const SCREEN_LINE_DECOR_CLASS = '[\\s\\u2500-\\u259f|]*';

/**
 * 阶段 092 R1-1：agy 头部/状态栏显示名识别（保守，零误报优先）。
 * 仅在一行以已知显示前缀（`[engine.rotate.modelDisplayNames]`）结尾（可带官方档位括号）时命中：
 *   `▀▀▀▀▀▀▀▀      Gemini 4 Hydrogen (Low)`
 * 阶段 094 S5-C（I-223）：追加识别 agy 1.5.25 屏底状态栏中点分隔格式（顶部横幅滚出屏幕或 /model
 * 切换后仍常驻屏底）：
 *   `? for shortcuts                     auto · Gemini 4 Hydrogen · low`
 *   `esc to cancel       auto · Gemini 4 Neon · high · 1 task(s) · /tasks`
 * 只检查屏幕顶部/底部附近的状态行；未知自由词（非官方档位括号或中点后的非官方档位）一律不猜、不命中。
 * 返回 `{ model: <slug>, effort: <level|null> }`（与 agyReverseDisplayModel 一致）。
 */
function extractAgyScreenModelEffort(text) {
  const out = { model: null, effort: null };
  const entries = Object.entries(agyDisplayPrefixMap())
    .filter(([, v]) => typeof v === 'string' && v.trim())
    .map(([k, v]) => [k, v.trim()])
    .sort((a, b) => b[1].length - a[1].length);
  if (!entries.length) return out;
  const lines = String(text ?? '').split('\n');
  if (!lines.length) return out;
  // 状态栏在屏底、头部横幅在屏顶；只看首尾各 4 个非空行，避免把聊天正文当状态。
  const nonEmpty = [];
  for (let i = 0; i < lines.length; i++) {
    if (lines[i].trim()) nonEmpty.push(i);
  }
  if (!nonEmpty.length) return out;
  const candidateIdx = new Set([...nonEmpty.slice(0, 4), ...nonEmpty.slice(-4)]);
  const bottomIdx = new Set(nonEmpty.slice(-4));
  // 底部状态栏：`<mode> · <官方显示名> [· <官方档位>] [· <N> task(s) | · /tasks]…` 直到行尾。
  // 前缀来自活参数且长前缀优先；中点后的档位必须经 agyReverseDisplayModel + validateEngineEffort 双重校验。
  const statusSep = '\\s*\\u00b7\\s*'; // U+00B7 middle dot
  const statusTail = '(?:\\d+\\s*task(?:\\(s\\)|s)?|\\/tasks)';
  const footerRe = new RegExp(
    `(?:^|[\\s\\u2500-\\u259f|])([A-Za-z0-9_-]+)${statusSep}(${entries.map(([, v]) => escapeRegExpLiteral(v)).join('|')})`
    + `(?:${statusSep}([A-Za-z0-9_-]+))?(?:${statusSep}${statusTail})*\\s*$`,
  );
  let hit = null;
  for (const idx of candidateIdx) {
    const line = lines[idx];
    const hasDecoration = SCREEN_DECOR_RE.test(line);
    for (const [, prefix] of entries) {
      const re = new RegExp(`${SCREEN_LINE_DECOR_CLASS}${escapeRegExpLiteral(prefix)}(?:[ \\t]*\\(([^()]+)\\))?${SCREEN_LINE_DECOR_CLASS}$`);
      const m = re.exec(line);
      if (!m) continue;
      const before = line.slice(0, m.index).trim();
      // 聊天行即使是已知模型名，也必须在无装饰时整行只有模型/档位，否则不当状态。
      if (before && !hasDecoration) continue;
      const effortRaw = typeof m[1] === 'string' ? m[1].trim() : '';
      const parsed = agyReverseDisplayModel(effortRaw ? `${prefix} (${effortRaw})` : prefix);
      if (!parsed || !parsed.base) continue;
      // 括号内不是官方档位（未知自由词如 `(Turbo)`）→ 整条放弃，绝不猜。
      if (effortRaw && !parsed.effort) continue;
      if (!hit || idx >= hit.idx) hit = { idx, model: parsed.base, effort: parsed.effort };
    }
    // 底部状态栏只从最后 4 个非空行识别；行号取最大，底部新状态始终压过顶部旧横幅。
    if (!bottomIdx.has(idx)) continue;
    const footer = footerRe.exec(line);
    if (!footer) continue;
    const prefix = footer[2];
    const footerEffort = typeof footer[3] === 'string' ? footer[3].trim() : '';
    const parsed = agyReverseDisplayModel(footerEffort ? `${prefix} (${footerEffort})` : prefix);
    if (!parsed || !parsed.base) continue;
    const parsedEffort = validateEngineEffort('agy', parsed.effort);
    // 中点后的档位不是官方档位（如 `· turbo`）→ 整条放弃，绝不猜。
    if (footerEffort && !parsedEffort) continue;
    if (!hit || idx >= hit.idx) hit = { idx, model: parsed.base, effort: parsedEffort };
  }
  if (hit) {
    out.model = hit.model;
    out.effort = validateEngineEffort('agy', hit.effort);
  }
  return out;
}

/**
 * 从实屏文本解析引擎状态行/头部里的模型与档位（纯函数，零 I/O）。
 * 通用格式：`model: <id>` + `reasoning effort: <level>` / `effort: <level>`；档位一律经 validateEngineEffort 校验。
 * 只认明确标签（model:/effort:），不在正文里猜模型名，避免把聊天内容误当状态。
 * 阶段 092 R1-1 追加：agy 已知显示名前缀（带官方档位括号）与 claude `Opus 4.6 with high effort` 横幅；
 * 两者均只在常规标签未命中时补齐，未知自由词一律不猜。
 */
export function extractScreenModelEffort(engine, screenText) {
  const out = { model: null, effort: null };
  try {
    if (typeof screenText !== 'string' || screenText.trim() === '') return out;
    if (engine === 'codex') return extractCodexScreenModelEffort(screenText);
    const text = stripAnsi(screenText);
    const modelRaw = lastScreenMatch(/(?:^|[\s|])model\s*[:：]\s*([A-Za-z0-9][A-Za-z0-9._/-]*)/gi, text);
    const effortRaw = lastScreenMatch(
      /(?:^|[\s|])(?:reasoning[\s_-]*effort|effort|thinking|thought)\s*[:：]\s*([A-Za-z]+)/gi,
      text,
    );
    out.model = normalizeScreenModelId(modelRaw);
    out.effort = validateEngineEffort(engine, effortRaw);
    if (engine === 'agy' && (!out.model || !out.effort)) {
      const agy = extractAgyScreenModelEffort(text);
      if (!out.model && agy.model) out.model = agy.model;
      if (!out.effort && agy.effort) out.effort = agy.effort;
    }
    if (engine === 'claude' && !out.effort) {
      const bannerEffort = lastScreenMatch(
        /(?:^|[\s|])(?:Opus|Sonnet|Haiku)\s+\d+(?:\.\d+)?\s+with\s+(low|medium|high|max)\s+effort\b/gi,
        text,
      );
      out.effort = validateEngineEffort(engine, bannerEffort);
    }
  } catch {
    /* 解析失败：降级为 null 字段 */
  }
  return out;
}

/**
 * 解析 Codex TUI 状态行/头部（`/status` 与底部状态条）:模型与推理档位（纯函数，零 I/O）。
 * 支持：`GPT-5.6-Luna low · 100% left`、`gpt-5.6-luna medium · ...`、`model: gpt-5.6-luna`、
 * `reasoning effort: low`、`GPT-5.6-Luna (low)` 等；模型名归一小写 kebab，档位经 validateEngineEffort('codex', …) 校验。
 */
export function extractCodexScreenModelEffort(screenText) {
  const out = { model: null, effort: null };
  try {
    if (typeof screenText !== 'string' || screenText.trim() === '') return out;
    const text = stripAnsi(screenText);
    const labelledModel = lastScreenMatch(
      /(?:^|[\s|])model\s*[:：]\s*([A-Za-z0-9][A-Za-z0-9._/-]*)/gi,
      text,
    );
    const statusLine = new RegExp(
      `(?:^|[\\s|])((?:gpt|codex|o\\d)[A-Za-z0-9._-]*)\\s+(${SCREEN_EFFORT_WORDS})\\b`,
      'gi',
    );
    const parenLine = new RegExp(`(?:^|[\\s|])((?:gpt|codex|o\\d)[A-Za-z0-9._-]*)\\s*[（(]\\s*(${SCREEN_EFFORT_WORDS})\\s*[)）]`, 'gi');
    const statusModel = lastScreenMatch(statusLine, text);
    const statusEffort = lastScreenMatch(statusLine, text, 2);
    const parenModel = lastScreenMatch(parenLine, text);
    const parenEffort = lastScreenMatch(parenLine, text, 2);
    const labelledEffort = lastScreenMatch(
      /(?:^|[\s|])(?:reasoning[\s_-]*effort|effort|thinking|thought)\s*[:：]\s*([A-Za-z]+)/gi,
      text,
    );
    out.model = normalizeScreenModelId(labelledModel || statusModel || parenModel);
    out.effort = validateEngineEffort(
      'codex',
      labelledEffort || statusEffort || parenEffort,
    );
  } catch {
    /* 解析失败：降级为 null 字段 */
  }
  return out;
}

// ===== 阶段 092 S5：设置文件 / 会话记录只读真值读取器 =====

function readTextFileSafe(filePath) {
  if (!filePath) return null;
  try {
    return readFileSync(filePath, 'utf8');
  } catch {
    return null;
  }
}

function readJsonFileSafe(filePath) {
  const text = readTextFileSafe(filePath);
  if (text == null) return null;
  try {
    const parsed = JSON.parse(text);
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null;
  } catch {
    return null;
  }
}

/** 去掉行内注释（引号内的 # 不算）；支持基本字符串 / 字面字符串的简单扫描。 */
function stripInlineComment(line) {
  const s = String(line ?? '');
  let quote = null;
  for (let i = 0; i < s.length; i++) {
    const ch = s[i];
    if (quote) {
      if (ch === '\\' && quote === '"') { i++; continue; }
      if (ch === quote) quote = null;
      continue;
    }
    if (ch === '"' || ch === "'") { quote = ch; continue; }
    if (ch === '#' && (i === 0 || /\s/.test(s[i - 1]))) return s.slice(0, i);
  }
  return s;
}

function parseScalarToken(raw) {
  const s = String(raw ?? '').trim();
  if (!s) return null;
  if (s.startsWith('"') && s.endsWith('"') && s.length >= 2) {
    try { return JSON.parse(s); } catch { return s.slice(1, -1); }
  }
  if (s.startsWith("'") && s.endsWith("'") && s.length >= 2) return s.slice(1, -1);
  return s;
}

/** 读取顶层 TOML 标量（第一个表头之前；避免误取 [profiles.x] 里的同名键）。 */
function parseTopLevelTomlScalar(text, key) {
  if (!text) return null;
  const needle = String(key);
  for (const rawLine of String(text).split(/\r?\n/)) {
    const line = stripInlineComment(rawLine).trim();
    if (!line) continue;
    if (line.startsWith('[')) break; // 进入表后不再取顶层键
    const eq = line.indexOf('=');
    if (eq < 0) continue;
    const k = line.slice(0, eq).trim();
    if (k !== needle) continue;
    return parseScalarToken(line.slice(eq + 1).trim());
  }
  return null;
}

/** ctx 隔离环境变量：显式 ctx.env 优先；否则 /proc/<fgPid>/environ；最后进程环境。 */
function ctxEnvValue(ctx, name) {
  if (ctx.env && typeof ctx.env === 'object') {
    const v = ctx.env[name];
    return typeof v === 'string' && v.trim() ? v.trim() : null;
  }
  if (ctx.fgPid) {
    const v = readProcEnvVar(ctx.fgPid, name, ctx.procRoot || '/proc');
    if (v) return v;
  }
  const v = process.env[name];
  return typeof v === 'string' && v.trim() ? v.trim() : null;
}

function ctxHomeDir(ctx) {
  if (typeof ctx.home === 'string' && ctx.home.trim()) return expandTilde(ctx.home.trim());
  const envHome = ctxEnvValue(ctx, 'HOME');
  if (envHome) return expandTilde(envHome);
  return expandTilde('~');
}

function resolveEngineConfigFile(ctx, { envNames = [], defaultRel = '', fileName }) {
  const explicit = typeof ctx.configDir === 'string' && ctx.configDir.trim() ? expandTilde(ctx.configDir.trim()) : '';
  if (explicit) return basename(explicit) === fileName ? explicit : join(explicit, fileName);
  for (const name of envNames) {
    const v = ctxEnvValue(ctx, name);
    if (!v) continue;
    const dir = expandTilde(v);
    return basename(dir) === fileName ? dir : join(dir, fileName);
  }
  return defaultRel ? join(ctxHomeDir(ctx), defaultRel, fileName) : join(ctxHomeDir(ctx), fileName);
}

function isPathUnder(p, root) {
  try {
    const a = resolve(String(p));
    const b = resolve(String(root));
    return a === b || a.startsWith(b.endsWith(sep) ? b : `${b}${sep}`);
  } catch {
    return false;
  }
}

/** 是否落在宿主真实家目录（userInfo().homedir，不受 process.env.HOME 测试隔离影响）。 */
function isUnderRealHostHome(p) {
  if (!p) return false;
  let realHome = null;
  try { realHome = userInfo().homedir; } catch { realHome = null; }
  return Boolean(realHome) && isPathUnder(p, realHome);
}

/** opencode 用户配置路径（与有 sessionId 时的 sqlite 路径区分）。 */
function opencodeConfigFilePath(ctx) {
  if (typeof ctx.configDir === 'string' && ctx.configDir.trim()) {
    const d = expandTilde(ctx.configDir.trim());
    return basename(d) === 'opencode.json' ? d : join(d, 'opencode.json');
  }
  const configHome = ctxEnvValue(ctx, 'XDG_CONFIG_HOME');
  return configHome
    ? join(expandTilde(configHome), 'opencode', 'opencode.json')
    : join(ctxHomeDir(ctx), '.config', 'opencode', 'opencode.json');
}

/** 某引擎的设置文件路径（opencode 在有 sessionId 时以只读 sqlite 为会话记录真值）。 */
function engineSettingsFilePath(engine, ctx) {
  switch (engine) {
    case 'claude':
      return resolveEngineConfigFile(ctx, { envNames: ['CLAUDE_CONFIG_DIR'], defaultRel: '.claude', fileName: 'settings.json' });
    case 'codex':
      return resolveEngineConfigFile(ctx, { envNames: ['CODEX_HOME'], defaultRel: '.codex', fileName: 'config.toml' });
    case 'agy':
      return resolveEngineConfigFile(ctx, { defaultRel: join('.gemini', 'antigravity-cli'), fileName: 'settings.json' });
    case 'pi':
      return resolveEngineConfigFile(ctx, { envNames: ['PI_CODING_AGENT_DIR'], defaultRel: join('.pi', 'agent'), fileName: 'settings.json' });
    case 'omp':
      return resolveEngineConfigFile(ctx, { envNames: ['PI_CODING_AGENT_DIR'], defaultRel: join('.omp', 'agent'), fileName: 'config.yml' });
    case 'kimi':
      return resolveEngineConfigFile(ctx, { envNames: ['KIMI_CODE_HOME'], defaultRel: '.kimi-code', fileName: 'config.toml' });
    case 'opencode': {
      if (ctx.opencodeDbPath && String(ctx.opencodeDbPath).trim()) return expandTilde(String(ctx.opencodeDbPath).trim());
      if (ctx.sessionId) {
        const dataHome = ctxEnvValue(ctx, 'XDG_DATA_HOME');
        return dataHome
          ? join(expandTilde(dataHome), 'opencode', 'opencode.db')
          : join(ctxHomeDir(ctx), '.local', 'share', 'opencode', 'opencode.db');
      }
      return opencodeConfigFilePath(ctx);
    }
    default:
      return null;
  }
}

/** legacy 守卫：只传 { fgArgv } 时，绝不读宿主真实 ~ 下的全局设置（测试隔离 HOME 下仍可读）。 */
function legacyShouldSkipSettings(ctx, legacyOnly, filePath) {
  if (!legacyOnly) return false;
  return isUnderRealHostHome(filePath);
}

function claudeSettingsRuntime(ctx) {
  const file = engineSettingsFilePath('claude', ctx);
  const settings = readJsonFileSafe(file);
  if (!settings) return { model: null, effort: null, file };
  const model = typeof settings.model === 'string' && settings.model.trim() ? settings.model.trim() : null;
  let effort = null;
  const modelSettings = settings.modelSettings && typeof settings.modelSettings === 'object' && !Array.isArray(settings.modelSettings)
    ? settings.modelSettings
    : null;
  if (modelSettings) {
    for (const key of [model, settings.model]) {
      if (typeof key !== 'string' || !key.trim()) continue;
      const entry = modelSettings[key] ?? modelSettings[key.trim()];
      if (entry && typeof entry.effortLevel === 'string' && entry.effortLevel.trim()) {
        effort = entry.effortLevel.trim();
        break;
      }
    }
  }
  if (!effort && typeof settings.effortLevel === 'string' && settings.effortLevel.trim()) effort = settings.effortLevel.trim();
  return { model, effort, file };
}

function codexSettingsRuntime(ctx) {
  const file = engineSettingsFilePath('codex', ctx);
  const text = readTextFileSafe(file);
  if (!text) return { model: null, effort: null, file };
  return {
    model: parseTopLevelTomlScalar(text, 'model'),
    effort: parseTopLevelTomlScalar(text, 'model_reasoning_effort'),
    file,
  };
}

function agySettingsRuntime(ctx) {
  const file = engineSettingsFilePath('agy', ctx);
  const settings = readJsonFileSafe(file);
  if (!settings) return { model: null, effortHint: null, effort: null, effortByBase: null, file };
  const parsed = typeof settings.model === 'string' && settings.model.trim() ? agyReverseDisplayModel(settings.model) : null;
  return {
    model: parsed?.base ?? null,
    effortHint: parsed?.effort ?? null,
    effort: typeof settings.effort === 'string' && settings.effort.trim() ? settings.effort.trim() : null,
    effortByBase: settings.effortByBase && typeof settings.effortByBase === 'object' ? settings.effortByBase : null,
    file,
  };
}

function piSettingsRuntime(ctx) {
  const file = engineSettingsFilePath('pi', ctx);
  const settings = readJsonFileSafe(file);
  if (!settings) return { model: null, effort: null, file };
  const rawModel = typeof settings.defaultModel === 'string' && settings.defaultModel.trim() ? settings.defaultModel.trim() : null;
  const provider = typeof settings.defaultProvider === 'string' && settings.defaultProvider.trim() ? settings.defaultProvider.trim() : null;
  const model = rawModel && !rawModel.includes('/') && provider ? `${provider}/${rawModel}` : rawModel;
  let effort = null;
  const levels = settings.modelThinkingLevels && typeof settings.modelThinkingLevels === 'object' && !Array.isArray(settings.modelThinkingLevels)
    ? settings.modelThinkingLevels
    : null;
  if (levels) {
    for (const key of [model, rawModel]) {
      if (typeof key !== 'string' || !key.trim()) continue;
      const val = levels[key] ?? levels[key.trim()];
      if (typeof val === 'string' && val.trim()) { effort = val.trim(); break; }
    }
  }
  if (!effort && typeof settings.defaultThinkingLevel === 'string' && settings.defaultThinkingLevel.trim()) {
    effort = settings.defaultThinkingLevel.trim();
  }
  return { model, effort, file };
}

function splitModelEffortValue(value) {
  const s = typeof value === 'string' ? value.trim() : '';
  if (!s) return { model: null, effort: null };
  const m = /^(.+):([A-Za-z][A-Za-z0-9_-]*)$/.exec(s);
  if (m && EFFORT_NAME_SET.has(m[2].toLowerCase())) return { model: m[1].trim(), effort: m[2].toLowerCase() };
  return { model: s, effort: null };
}

function parseOmpConfigText(text) {
  const result = { defaultModel: null, thinkingLevels: {} };
  let section = null;
  for (const rawLine of String(text ?? '').split(/\r?\n/)) {
    const line = stripInlineComment(rawLine);
    if (!line.trim()) continue;
    const top = /^([A-Za-z0-9_.-]+)\s*:\s*(.*)$/.exec(line);
    if (top) {
      section = top[1];
      if (section === 'modelRoles') {
        const v = parseScalarToken(top[2]);
        if (typeof v === 'string' && v.trim()) result.defaultModel = v.trim();
      }
      continue;
    }
    const m = /^\s+("(?:[^"]+)"|'(?:[^']+)'|[^:]+?)\s*:\s*(.+?)\s*$/.exec(line);
    if (!m) continue;
    const key = parseScalarToken(m[1]);
    const value = parseScalarToken(m[2]);
    if (typeof key !== 'string' || !key.trim() || typeof value !== 'string' || !value.trim()) continue;
    if (section === 'modelRoles' && key.trim() === 'default') result.defaultModel = value.trim();
    else if (section === 'modelThinkingLevels') result.thinkingLevels[key.trim()] = value.trim();
  }
  return result;
}

function ompSettingsRuntime(ctx) {
  const file = engineSettingsFilePath('omp', ctx);
  const text = readTextFileSafe(file);
  let model = null;
  let effort = null;
  if (text) {
    const parsed = parseOmpConfigText(text);
    if (parsed.defaultModel) {
      const split = splitModelEffortValue(parsed.defaultModel);
      model = split.model;
      effort = split.effort;
    }
    if (model) {
      const perModel = parsed.thinkingLevels[model];
      if (!effort && typeof perModel === 'string' && perModel.trim()) effort = perModel.trim();
    }
  }
  if (!effort) {
    const settings = readJsonFileSafe(join(dirname(file), 'settings.json'));
    if (settings && typeof settings.defaultThinkingLevel === 'string' && settings.defaultThinkingLevel.trim()) {
      effort = settings.defaultThinkingLevel.trim();
    }
  }
  return { model, effort, file };
}

function kimiSettingsRuntime(ctx) {
  const file = engineSettingsFilePath('kimi', ctx);
  const text = readTextFileSafe(file);
  if (!text) return { model: null, effort: null, file };
  const model = parseTopLevelTomlScalar(text, 'default_model') ?? parseTopLevelTomlScalar(text, 'model');
  const effort = parseTopLevelTomlScalar(text, 'effort') ?? parseTopLevelTomlScalar(text, 'default_effort');
  return { model, effort, file };
}

function opencodeConfigRuntime(ctx) {
  const file = opencodeConfigFilePath(ctx);
  const settings = readJsonFileSafe(file);
  if (!settings) return { model: null, effort: null, file };
  return { ...parseOpenCodeModelValue(settings.model), file };
}

function parseOpenCodeModelValue(raw) {
  let value = raw;
  if (typeof value === 'string') {
    const s = value.trim();
    if (!s) return { model: null, effort: null };
    if (s.startsWith('{') || s.startsWith('[')) {
      try { value = JSON.parse(s); } catch { value = s; }
    } else {
      let model = s;
      let effort = null;
      const hash = model.indexOf('#');
      if (hash > 0) { effort = model.slice(hash + 1); model = model.slice(0, hash); }
      const split = splitModelEffortValue(model);
      return { model: split.model, effort: split.effort ?? (effort ? effort.trim().toLowerCase() : null) };
    }
  }
  if (value && typeof value === 'object' && !Array.isArray(value)) {
    const provider = value.providerID ?? value.providerId ?? value.provider;
    const id = value.id ?? value.modelID ?? value.modelId ?? value.model;
    const variant = value.variant ?? value.effort ?? value.thinkingLevel;
    const effort = typeof variant === 'string' && variant.trim() ? variant.trim().toLowerCase() : null;
    if (typeof provider === 'string' && provider.trim() && typeof id === 'string' && id.trim()) {
      return { model: `${provider.trim()}/${id.trim()}`, effort };
    }
    if (typeof id === 'string' && id.trim()) return { model: id.trim(), effort };
  }
  return { model: null, effort: null };
}

function opencodeSessionRuntime(ctx) {
  if (!ctx.sessionId) return { model: null, effort: null };
  const dbPath = engineSettingsFilePath('opencode', ctx);
  let db = null;
  try { db = openSqliteRo(dbPath); } catch { db = null; }
  if (!db) return { model: null, effort: null };
  try {
    const cols = db.prepare('PRAGMA table_info(session_v2)').all().map((r) => String(r.name));
    if (!cols.includes('id')) return { model: null, effort: null };
    const modelCol = cols.find((c) => /^model$/i.test(c)) ?? cols.find((c) => /model/i.test(c));
    if (!modelCol) return { model: null, effort: null };
    const row = db.prepare(`SELECT ${safeIdent(modelCol)} AS m FROM session_v2 WHERE id = ? LIMIT 1`).get(String(ctx.sessionId));
    return parseOpenCodeModelValue(row?.m);
  } catch {
    return { model: null, effort: null };
  } finally {
    try { db.close(); } catch { /* ignore */ }
  }
}

function opencodeSettingsRuntime(ctx) {
  const fromDb = opencodeSessionRuntime(ctx);
  const fromConfig = opencodeConfigRuntime(ctx);
  return {
    model: fromDb.model ?? fromConfig.model,
    effort: fromDb.effort ?? fromConfig.effort,
    file: engineSettingsFilePath('opencode', ctx),
  };
}

function readSettingsRuntime(engine, ctx) {
  if (engine === 'claude') return claudeSettingsRuntime(ctx);
  if (engine === 'codex') return codexSettingsRuntime(ctx);
  if (engine === 'agy') return agySettingsRuntime(ctx);
  if (engine === 'pi') return piSettingsRuntime(ctx);
  if (engine === 'omp') return ompSettingsRuntime(ctx);
  if (engine === 'kimi') return kimiSettingsRuntime(ctx);
  if (engine === 'opencode') return opencodeSettingsRuntime(ctx);
  return { model: null, effort: null, file: null };
}

/**
 * I-223 / C297：agy `--settings <json>` 内 `model` 值提取。
 * 只认 JSON 对象中的非空字符串 model；文件路径 / 非法 JSON / 无 model 键一律返回 null（不猜、不改写）。
 */
function agySettingsJsonModel(raw) {
  if (typeof raw !== 'string' || !raw.trim()) return null;
  let obj;
  try { obj = JSON.parse(raw); } catch { return null; }
  if (!obj || typeof obj !== 'object' || Array.isArray(obj)) return null;
  return typeof obj.model === 'string' && obj.model.trim() ? obj.model : null;
}

/**
 * I-223 / C297：剥除 agy `--settings` JSON 中的 model 键（与 buildModelEffortArgs 对称）。
 * 返回 undefined = 不触碰（非 JSON 对象 / 无 model 键，如文件路径）；
 * 返回 null = 移除 model 后无剩余键 → 整项剥除；返回字符串 = 保留其余键后的新 JSON。
 */
function agySettingsJsonWithoutModel(raw) {
  if (typeof raw !== 'string' || !raw.trim()) return undefined;
  let obj;
  try { obj = JSON.parse(raw); } catch { return undefined; }
  if (!obj || typeof obj !== 'object' || Array.isArray(obj)) return undefined;
  if (!Object.prototype.hasOwnProperty.call(obj, 'model')) return undefined;
  const rest = { ...obj };
  delete rest.model;
  return Object.keys(rest).length ? JSON.stringify(rest) : null;
}

/** fgArgv 直取（旧行为原样保留）：--flag value / --flag=value / codex -c 前缀=形。 */
function fgArgvRuntime(engine, toks) {
  const out = { model: null, effort: null };
  const spec = getEngineSpec(engine);
  if (!spec) return out;
  const { valueFlags, prefixRules } = modelEffortFlags(engine);
  const modelFlags = valueFlags.filter((f) => spec.modelFlag && (f === String(spec.modelFlag).trim() || engine === 'codex'));
  const effortSwitches = prefixRules.map((r) => r.switch);
  const effortValueFlags = spec.effortFlag && !effortSwitches.length ? [String(spec.effortFlag).trim()] : [];
  out.model = extractFlagValues(toks, modelFlags)[0] ?? null;
  out.effort = extractFlagValues(toks, effortValueFlags)[0] ?? null;
  if (!out.effort) {
    for (let i = 0; i < toks.length; i++) {
      if (toks[i] !== '-c' && toks[i] !== '--config') continue;
      const nxt = toks[i + 1];
      if (typeof nxt !== 'string') continue;
      const rule = prefixRules.find((r) => nxt.startsWith(r.prefix));
      if (rule) { out.effort = nxt.slice(rule.prefix.length); break; }
    }
  }
  // I-223 / C297：agy 新启动形状 `--settings '{"model":"..."}'`（含 `--settings=...`）同样可读出 model；
  // 显示名随后由 extractSessionRuntimeConfig 的 agy 分支安全反解析为 slug + 档位。
  if (engine === 'agy' && !out.model) {
    for (let i = 0; i < toks.length; i++) {
      const tok = toks[i];
      const raw = tok === '--settings'
        ? toks[i + 1]
        : (tok.startsWith('--settings=') ? tok.slice('--settings='.length) : null);
      const model = agySettingsJsonModel(raw);
      if (model) { out.model = model; break; }
    }
  }
  return out;
}

/** transcript 尾部倒扫（≤256 KiB、≤400 行）：按引擎取 model / effort。 */
function transcriptRuntime(engine, jsonlPath) {
  const out = { model: null, effort: null };
  if (!jsonlPath) return out;
  const lines = readFileTailLinesUtf8(jsonlPath);
  const scanCap = Math.min(lines.length, 400);
  for (let k = 1; k <= scanCap; k++) {
    const line = lines[lines.length - k];
    const t = String(line ?? '').trim();
    if (!t) continue;
    let obj;
    try { obj = JSON.parse(t); } catch { continue; }
    if (!out.model) out.model = modelFromTranscriptLine(engine, obj);
    if (!out.effort) out.effort = effortFromTranscriptLine(engine, obj);
    if (out.model && out.effort) break;
  }
  return out;
}

function isLegacyFgArgvOnly(ctx, toks) {
  if (!toks.length) return false;
  return ctx.home == null
    && ctx.configDir == null
    && ctx.fgPid == null
    && ctx.env == null
    && ctx.sessionId == null
    && ctx.readSettings !== true;
}

function firstNonEmpty(...values) {
  for (const v of values) {
    if (typeof v === 'string' && v.trim()) return v.trim();
  }
  return null;
}

/**
 * 阶段 092 R1-1：fgArgv 词符解析——数组直接采用；字符串且 fgPid 存活时优先 /proc/<pid>/cmdline；
 * 否则用支持单双引号的 shell tokenization（tokenizeArgv，与 hc 侧一致）。
 */
function sessionRuntimeFgTokens(ctx, procRoot = '/proc') {
  if (Array.isArray(ctx.fgArgv)) return ctx.fgArgv.map(String).filter((s) => s.length > 0);
  if (ctx.fgPid != null && isPidAlive(Number(ctx.fgPid), procRoot)) {
    const toks = readProcCmdlineTokens(ctx.fgPid, procRoot);
    if (toks.length) return toks;
  }
  return tokenizeArgv(ctx.fgArgv);
}

/**
 * 纯只读提取某引擎当前会话的运行时配置 { model, effort }（阶段 042 → 阶段 092 S5 → R1-2）。
 * 优先级严格为：显式指定（ctx.explicitModel / ctx.explicitEffort） > 实屏（ctx.screenText）
 *   > 会话记录（jsonlPath / opencode sqlite） > 设置文件（settings.json / config.toml / config.yml） > 启动命令行（fgArgv）。
 * 不传 ctx.screenText 时完全保持既有优先级与行为不变（旧单测全绿）。
 * 向后兼容：调用方**只**传 { fgArgv }（无 home/configDir/fgPid/env/sessionId/readSettings）时保持旧顺序
 *   fgArgv > transcript > settings，且设置文件若落在宿主真实 ~ 下则不读（测试隔离 HOME 不受影响）；
 *   agy 旧的 settings.json 显示名反解析与 effortByBase 语义保持不变。
 * 解析出的 effort 一律经 validateEngineEffort 校验，非法档位丢弃为 null。任何异常降级为 null 字段，绝不抛错。
 * ctx: { fgArgv（string | string[]）, fgPid, jsonlPath, home, configDir, env, sessionId, opencodeDbPath, explicitModel, explicitEffort,
 *        screenText, readSettings, procRoot }
 */
export function extractSessionRuntimeConfig(engine, ctx = {}) {
  const out = { model: null, effort: null };
  try {
    const spec = getEngineSpec(engine);
    if (!spec) return out;
    const procRoot = ctx.procRoot || '/proc';
    const toks = sessionRuntimeFgTokens(ctx, procRoot);
    const legacyOnly = isLegacyFgArgvOnly(ctx, toks);
    const explicitModel = typeof ctx.explicitModel === 'string' && ctx.explicitModel.trim() ? ctx.explicitModel.trim() : null;
    const explicitEffort = typeof ctx.explicitEffort === 'string' && ctx.explicitEffort.trim() ? ctx.explicitEffort.trim() : null;
    // R1-2：实屏（TUI `/model` + `s` 后未发新轮次）优先于会话记录；未传时零行为变化。
    const screen = typeof ctx.screenText === 'string' && ctx.screenText.trim()
      ? extractScreenModelEffort(engine, ctx.screenText)
      : { model: null, effort: null };
    const hasScreen = Boolean(screen.model || screen.effort);

    if (engine === 'agy') {
      const fg = fgArgvRuntime('agy', toks);
      let fgModel = null;
      let fgEffort = fg.effort;
      if (typeof fg.model === 'string' && fg.model.trim()) {
        const parsed = agyReverseDisplayModel(fg.model);
        if (parsed) {
          fgModel = parsed.base;
          if (!fgEffort) fgEffort = parsed.effort;
        }
      }
      const settingsFile = engineSettingsFilePath('agy', ctx);
      const settings = legacyShouldSkipSettings(ctx, legacyOnly, settingsFile)
        ? { model: null, effortHint: null, effort: null, effortByBase: null }
        : agySettingsRuntime(ctx);
      const settingsFirst = !legacyOnly;
      // R1-1：agy transcript 只读继承（优先级：显式 > 实屏 > transcript > settings/旧 fgArgv）；
      // 显示名（如 `Gemini 4 Hydrogen (Low)`）先安全反解析为 slug + 档位，未知值不猜。
      const transcriptRaw = transcriptRuntime('agy', ctx.jsonlPath);
      let transcriptModel = transcriptRaw.model;
      let transcriptEffort = transcriptRaw.effort;
      if (transcriptModel) {
        const parsed = agyReverseDisplayModel(transcriptModel);
        if (parsed) {
          transcriptModel = parsed.base;
          if (!transcriptEffort) transcriptEffort = parsed.effort;
        }
      }
      let model = explicitModel
        || (screen.model ?? null)
        || transcriptModel
        || (settingsFirst ? (settings.model ?? fgModel) : (fgModel ?? settings.model));
      let suffixEffort = null;
      if (model) {
        const split = agySplitModelEffort(model);
        if (split) { model = split.base; suffixEffort = split.effort; }
      }
      let effort = explicitEffort;
      if (!effort && screen.effort) effort = screen.effort;
      if (!effort && transcriptEffort) effort = validateEngineEffort('agy', transcriptEffort);
      if (!effort) {
        const byBase = model && settings.effortByBase && typeof settings.effortByBase === 'object'
          ? settings.effortByBase[model]
          : null;
        effort = settingsFirst
          ? firstNonEmpty(settings.effortHint, byBase, settings.effort, suffixEffort, fgEffort)
          : firstNonEmpty(fgEffort, suffixEffort, byBase, settings.effort, settings.effortHint);
      }
      out.model = model || null;
      out.effort = validateEngineEffort('agy', effort);
      return out;
    }

    const fg = fgArgvRuntime(engine, toks);
    const transcript = transcriptRuntime(engine, ctx.jsonlPath);
    const settingsFile = engineSettingsFilePath(engine, ctx);
    const settings = legacyShouldSkipSettings(ctx, legacyOnly, settingsFile)
      ? { model: null, effort: null }
      : readSettingsRuntime(engine, ctx);
    const ordered = legacyOnly ? [fg, transcript, settings] : [transcript, settings, fg];
    const withScreen = hasScreen ? [screen, ...ordered] : ordered;
    out.model = explicitModel || firstNonEmpty(...withScreen.map((x) => x.model));
    out.effort = explicitEffort || firstNonEmpty(...withScreen.map((x) => x.effort));
    out.effort = validateEngineEffort(engine, out.effort);
  } catch {
    /* 全量降级 */
  }
  return out;
}

/**
 * 从 argv 词符中剥离旧模型/思考参数（与 buildModelEffortArgs 对称；覆盖 --flag value、--flag=value、
 * codex "-c key=value" 前缀=形三形状；codex 的 -c 仅在值为 model_reasoning_effort=* 时剥离，其余配置键原样保留）。
 */
/**
 * agy 构建 `--model` 传值（C240 方案 A）：有映射的模型 + 合法档位 → 带档位显示名（绝不出 `--effort`）；
 * 无映射 / 只有 model → 回落基础 ID；只有档位无 model / 含空格未知值 → null（零输出）。
 */
function agyBuildModelValue(model, effort) {
  const raw = typeof model === 'string' ? model.trim() : '';
  if (!raw) return null;
  let base = null;
  let effortHint = null;
  let displayPrefix = null;
  const paren = /^(.+?)\s*\(([^()]+)\)\s*$/.exec(raw);
  if (paren) {
    const prefix = paren[1].trim();
    if (!agyIsKnownDisplayPrefix(prefix)) return null;
    const reversed = agyReverseDisplayModel(raw);
    if (!reversed) return null;
    displayPrefix = prefix;
    base = reversed.base;
    effortHint = reversed.effort;
  } else {
    if (/\s/.test(raw)) return null; // 未知含空格值（含无档位括号的裸显示名）一律拒绝
    const split = agySplitModelEffort(raw);
    base = split ? split.base : raw;
    effortHint = split ? split.effort : null;
  }
  if (!base) return null;
  const explicit = effort != null && String(effort).trim() && !/\s/.test(String(effort).trim())
    ? validateEngineEffort('agy', String(effort).trim())
    : null;
  const eff = explicit || (effortHint ? validateEngineEffort('agy', effortHint) : null);
  if (!eff) return { base, display: base };
  const prefix = displayPrefix || agyModelDisplayPrefix(base);
  const label = agyEffortLabel(eff);
  if (!prefix || !label) return { base, display: base };
  return { base, display: `${prefix} (${label})` };
}

export function stripModelEffortArgs(engine, tokens) {
  const toks = (tokens ?? []).map(String);
  const { valueFlags, prefixRules } = modelEffortFlags(engine);
  if (!valueFlags.length && !prefixRules.length) return toks;
  const out = [];
  const agySettings = engine === 'agy';
  for (let i = 0; i < toks.length; i++) {
    const tok = toks[i];
    if (valueFlags.includes(tok)) { i++; continue; } // --flag value：连值剥除（agy 带空格显示名同样只占一个词符）
    const eqHit = valueFlags.find((f) => tok.startsWith(`${f}=`));
    if (eqHit) continue; // --flag=value
    // I-223 / C297：agy 的 `--settings <json>` / `--settings=<json>` 仅剥除 model 键，其余设置原样保留。
    if (agySettings) {
      if (tok === '--settings') {
        const stripped = agySettingsJsonWithoutModel(toks[i + 1]);
        if (stripped === null) { i++; continue; } // 仅 model：连旗标带值整项剥除
        out.push(tok);
        if (stripped !== undefined) { out.push(stripped); i++; } // 含其他键：保留新 JSON，跳过原值
        continue; // 非 JSON 对象 / 无 model：旗标原样保留，值留待下一轮自然保留
      }
      if (tok.startsWith('--settings=')) {
        const stripped = agySettingsJsonWithoutModel(tok.slice('--settings='.length));
        if (stripped === null) continue;
        out.push(stripped === undefined ? tok : `--settings=${stripped}`);
        continue;
      }
    }
    const rule = prefixRules.find((r) => tok === r.switch);
    if (rule && i + 1 < toks.length && toks[i + 1].startsWith(rule.prefix)) { i++; continue; } // -c model_reasoning_effort=…（i++ + 循环自增 = 连值共剥 2 词符）
    out.push(tok);
  }
  return out;
}

/**
 * 构造新模型/思考参数词符（engines.json modelFlag/effortFlag 权威；effortFlag == null（如 kimi）自动跳过 effort；
 * codex 前缀=形拆为两词符：开关 '-c' + 'model_reasoning_effort=<lvl>' 单词符，与 stripModelEffortArgs 严格对称）。
 * 阶段 092 S5：档位先过 validateEngineEffort（非法档位直接跳过）；agy 输出带档位显示名（C240）；
 * opencode 由 rotate.supportsCliModelFlag=false 强制零 CLI 参数（等轨道 B 撤 modelFlag）。
 */
export function buildModelEffortArgs(engine, { model, effort } = {}) {
  const spec = getEngineSpec(engine);
  const out = [];
  if (!spec) return out;
  const rotate = getRotateSpec(engine);
  if (rotate?.supportsCliModelFlag === false) return out;
  const mf = spec.modelFlag ? String(spec.modelFlag).trim() : '';
  const efRaw = spec.effortFlag != null ? String(spec.effortFlag).trim() : '';
  if (engine === 'agy') {
    if (!mf) return out;
    const built = agyBuildModelValue(model, effort);
    if (!built) return out;
    // I-223 / C297：带档位展示名走 `--settings '{"model":"..."}'`（agy 新版已不认 `--model`）；
    // 无映射的裸 slug 仍走 `--model <slug>`，避免把 slug 塞进 --settings 触发 no longer available 警告。
    if (built.display && built.display !== built.base) {
      out.push('--settings', JSON.stringify({ model: built.display }));
    } else {
      out.push(mf, built.base);
    }
    return out;
  }
  const m = typeof model === 'string' && model.trim() && !/\s/.test(model.trim()) ? model.trim() : '';
  const eff = effort != null && String(effort).trim() && !/\s/.test(String(effort).trim())
    ? validateEngineEffort(engine, String(effort).trim())
    : null;
  if (mf && m) out.push(mf, m);
  if (efRaw && eff) {
    const parts = efRaw.split(/\s+/);
    const prefix = parts.slice(1).join(' ');
    if (prefix) out.push(parts[0], `${prefix}${eff}`);
    else out.push(efRaw, eff);
  }
  return out;
}

/**
 * 阶段 092 R1-1：统一的续接/重启运行时解析器（revive.mjs 与 agent-panel 的唯一真源）。
 * 用与重生相同的只读读取器（extractSessionRuntimeConfig：读屏 / rollout / 配置）取当前模型与档位，
 * 再经 buildModelEffortArgs 生成续接命令所需的额外参数；任何异常 fail-closed 降级为空参数，绝不阻断续接。
 * opts: { nativeId, fgArgv, fgPid, termPid, cwd, screenText, home, configDir, jsonlPath,
 *         explicitModel, explicitEffort, procRoot='/proc' }
 * 返回：{ ok: true, engine, model, effort, extraArgs, preserveConfigYml, ompConfigPath, reason }
 */
export function resolveResumeRuntimeConfig(engine, opts = {}) {
  try {
    const procRoot = opts.procRoot || '/proc';
    const effectiveHome = readProcEnvVar(opts.fgPid, 'HOME', procRoot)
      || (typeof opts.home === 'string' && opts.home.trim() ? expandTilde(opts.home.trim()) : null)
      || homedir();
    const nativeId = opts.nativeId != null ? String(opts.nativeId) : null;
    let resolvedJsonl = typeof opts.jsonlPath === 'string' && opts.jsonlPath.trim()
      ? expandTilde(opts.jsonlPath.trim())
      : null;
    if (!resolvedJsonl && nativeId) {
      try {
        const measured = measureSessionStorage(engine, {
          nativeId,
          cwd: opts.cwd,
          fgPid: opts.fgPid,
          termPid: opts.termPid,
          fgArgv: opts.fgArgv,
          home: effectiveHome,
          procRoot,
        });
        resolvedJsonl = measured?.jsonlPath ?? null;
      } catch { /* 体积探测失败：回退路径兜底 */ }
      if (!resolvedJsonl) {
        resolvedJsonl = resolveSessionTranscriptPath(engine, nativeId, {
          home: effectiveHome,
          configDir: opts.configDir,
        });
      }
    }
    const runtime = extractSessionRuntimeConfig(engine, {
      fgArgv: opts.fgArgv,
      fgPid: opts.fgPid,
      jsonlPath: resolvedJsonl,
      sessionId: nativeId,
      home: effectiveHome,
      configDir: opts.configDir,
      screenText: opts.screenText,
      explicitModel: opts.explicitModel ?? null,
      explicitEffort: opts.explicitEffort ?? null,
      readSettings: true,
      procRoot,
    });
    const extraArgs = buildModelEffortArgs(engine, { model: runtime.model, effort: runtime.effort });
    const spec = getEngineSpec(engine);
    const rotateSpec = getRotateSpec(engine);
    const modelFlag = spec?.modelFlag ? String(spec.modelFlag).trim() : '';
    const hasModelArg = Boolean(modelFlag && extraArgs.some((a) => a === modelFlag || a.startsWith(`${modelFlag}=`)));
    const preserveConfigYml = Boolean(rotateSpec?.preserveConfigYml === true && hasModelArg);
    const ompConfigPath = preserveConfigYml
      ? resolveOmpConfigPath({ home: effectiveHome, agentDir: opts.configDir })
      : null;
    const reason = extraArgs.length > 0
      ? null
      : (rotateSpec?.supportsCliModelFlag === false
        ? 'supports_cli_model_flag_false'
        : (!runtime.model ? 'runtime_model_not_found' : 'model_args_empty'));
    return { ok: true, engine, model: runtime.model, effort: runtime.effort, extraArgs, preserveConfigYml, ompConfigPath, reason };
  } catch {
    return {
      ok: true,
      engine,
      model: null,
      effort: null,
      extraArgs: [],
      preserveConfigYml: false,
      ompConfigPath: null,
      reason: 'probe_error',
    };
  }
}

/**
 * 阶段 092 R1-1：把运行时参数合并进续接命令词符（先剥离旧模型/思考参数，再追加 extraArgs）。
 * extraArgs 为空时原样返回（保持续接命令零变化）；tokens 非数组时返回空数组。
 */
export function applyResumeRuntimeToTokens(engine, tokens, runtime) {
  const base = Array.isArray(tokens) ? tokens.map(String) : [];
  const extraArgs = Array.isArray(runtime?.extraArgs)
    ? runtime.extraArgs.filter((a) => typeof a === 'string' && a.length > 0)
    : [];
  if (!extraArgs.length) return base;
  return [...stripModelEffortArgs(engine, base), ...extraArgs];
}

/**
 * 阶段 094 S5（I-224）：agy 重启/复活时随 `-i`（--prompt-interactive）下发的自动布防提示。
 * 只引用邮局注入的环境变量，不携带任何隐私路径；要求 agy 立刻后台拉起一次性守望并结束本回合待命。
 */
export const AGY_WATCH_RESTART_PROMPT = '立即使用后台运行工具 run_command（必须设 IsDaemon=true、WaitMsBeforeAsync=500，异步、不等待）执行一次：node "$CODINGHUB_WATCH_SCRIPT"。该守望幂等，已在运行会自动退出，绝不重复堆积；启动后立刻结束本回合待命，不执行其他操作。';

/**
 * 阶段 094 S5（I-224）：判断守望目录是否位于 CodingHub 项目内的 work/runtime/mail-watch/<seat>。
 * 纯函数：路径分隔符归一化为 `/` 后做子串判断；非项目目录（XDG / tmp 回退）一律 false。
 */
export function isProjectScopedWatchDir(watchDir) {
  if (typeof watchDir !== 'string' || !watchDir.trim()) return false;
  const normalized = watchDir.trim().replace(/\\/g, '/');
  return normalized.includes('/work/runtime/mail-watch/');
}

/**
 * 阶段 094 S5（I-224）：仅当邮局注入携带有效的守望脚本路径且守望目录属于项目内席位时，
 * 返回追加到 agy 重启/续接命令的 `['-i', <布防提示>]`；其余情况返回空数组（零命令变化）。
 */
export function buildAgyWatchRestartArgs(mailInject) {
  const env = isPlainObject(mailInject?.env) ? mailInject.env : null;
  const script = typeof env?.CODINGHUB_WATCH_SCRIPT === 'string' ? env.CODINGHUB_WATCH_SCRIPT.trim() : '';
  if (!script) return [];
  if (!isProjectScopedWatchDir(env?.CODINGHUB_WATCH_DIR)) return [];
  return ['-i', AGY_WATCH_RESTART_PROMPT];
}

// ===== omp config.yml 防改写保护原语（阶段 092 S5 · AT8 / C239） =====
// 本机 `omp --help`（v19.4.5）未提供只改本次运行、不落盘默认模型的旗标（`--model` 会回写
// config.yml 的 modelRoles.default；`--config` 只是 overlay）；故采用「启动前快照 → 结束后原子还原」的保守方案。

function sha256Hex(buf) {
  try { return createHash('sha256').update(buf).digest('hex'); } catch { return null; }
}

/** 解析 omp 用户配置文件路径（优先级：configPath > agentDir > $PI_CODING_AGENT_DIR > <home>/.omp/agent）。 */
export function resolveOmpConfigPath({ agentDir, home, configPath } = {}) {
  const pick = (raw, allowFile) => {
    const s = typeof raw === 'string' ? raw.trim() : '';
    if (!s) return null;
    const p = expandTilde(s);
    if (allowFile && /\.ya?ml$/i.test(basename(p))) return p;
    return join(p, 'config.yml');
  };
  const direct = typeof configPath === 'string' && configPath.trim() ? expandTilde(configPath.trim()) : null;
  if (direct) return direct;
  const fromAgentDir = pick(agentDir, true);
  if (fromAgentDir) return fromAgentDir;
  const envDir = typeof process.env.PI_CODING_AGENT_DIR === 'string' ? process.env.PI_CODING_AGENT_DIR.trim() : '';
  if (envDir) return join(expandTilde(envDir), 'config.yml');
  const h = typeof home === 'string' && home.trim() ? expandTilde(home.trim()) : expandTilde('~');
  return join(h, '.omp', 'agent', 'config.yml');
}

/**
 * 启动前只读快照：config.yml 原文（base64，逐字节保真）+ SHA-256 + 权限位；文件不存在记 existed=false。
 * 永不抛错；读失败记 error 并由 restore 拒绝猜测。
 */
export function captureOmpConfigSnapshot({ agentDir, home, configPath } = {}) {
  const resolvedPath = resolveOmpConfigPath({ agentDir, home, configPath });
  const snapshot = {
    version: 1,
    configPath: resolvedPath,
    existed: false,
    contentBase64: null,
    sha256: null,
    mode: null,
    capturedAt: Date.now(),
  };
  try {
    const st = statSync(resolvedPath);
    if (!st.isFile()) return { ...snapshot, error: 'config.yml 不是普通文件' };
    const buf = readFileSync(resolvedPath);
    return {
      ...snapshot,
      existed: true,
      contentBase64: buf.toString('base64'),
      sha256: sha256Hex(buf),
      mode: st.mode & 0o777,
    };
  } catch (err) {
    if (err?.code === 'ENOENT') return snapshot;
    return { ...snapshot, error: err?.message || String(err) };
  }
}

/**
 * 比对当前 config.yml 与快照：被改写则 tmp + renameSync 原子写回原字节并恢复原权限；
 * 原文件不存在而启动后新建 → 删除新建文件。返回对比结果，永不抛错。
 */
export function restoreOmpConfigSnapshot(snapshot) {
  const result = {
    ok: false,
    configPath: snapshot?.configPath ?? null,
    existed: Boolean(snapshot?.existed),
    changed: false,
    sha256Before: snapshot?.sha256 ?? null,
    sha256After: null,
  };
  if (!snapshot || typeof snapshot.configPath !== 'string' || !snapshot.configPath) {
    return { ...result, error: '无效的 omp 配置快照' };
  }
  if (snapshot.error) return { ...result, error: snapshot.error };
  try {
    let current = null;
    try { current = readFileSync(snapshot.configPath); } catch (err) { if (err?.code !== 'ENOENT') throw err; }
    result.sha256After = current ? sha256Hex(current) : null;
    if (!snapshot.existed) {
      if (current) {
        unlinkSync(snapshot.configPath);
        result.changed = true;
      }
      return { ...result, ok: true, sha256After: null };
    }
    if (typeof snapshot.sha256 !== 'string' || !snapshot.sha256) {
      return { ...result, error: '快照缺少原文件 SHA-256' };
    }
    if (typeof snapshot.contentBase64 !== 'string') {
      return { ...result, error: '快照缺少原文件内容' };
    }
    if (!current || result.sha256After !== snapshot.sha256) {
      const bytes = Buffer.from(String(snapshot.contentBase64 ?? ''), 'base64');
      const dir = dirname(snapshot.configPath);
      mkdirSync(dir, { recursive: true });
      const tmp = join(dir, `.${basename(snapshot.configPath)}.restore-${process.pid}-${Date.now()}`);
      try {
        writeFileSync(tmp, bytes, { mode: typeof snapshot.mode === 'number' ? snapshot.mode : 0o600 });
        if (typeof snapshot.mode === 'number') {
          try { chmodSync(tmp, snapshot.mode); } catch { /* 权限恢复失败不阻断内容还原 */ }
        }
        renameSync(tmp, snapshot.configPath);
      } catch (err) {
        try { unlinkSync(tmp); } catch { /* ignore */ }
        throw err;
      }
      result.changed = true;
    }
    const after = readFileSync(snapshot.configPath);
    result.sha256After = sha256Hex(after);
    result.ok = result.sha256After === snapshot.sha256;
    if (typeof snapshot.mode === 'number') {
      try {
        const currentMode = statSync(snapshot.configPath).mode & 0o777;
        if (currentMode !== snapshot.mode) {
          chmodSync(snapshot.configPath, snapshot.mode);
          result.modeRestored = true;
        }
      } catch { /* 权限恢复失败不阻断内容还原 */ }
    }
    return result;
  } catch (err) {
    return { ...result, ok: false, error: err?.message || String(err) };
  }
}

/**
 * 包住一次可能改写 config.yml 的 omp 启动/等待过程：先快照，无论成败 finally 还原。
 * 启动失败时仍还原，再抛原错误（绝不掩盖业务错误）。
 */
export async function withOmpConfigGuard(opts, asyncFn) {
  if (typeof opts === 'function' && asyncFn === undefined) {
    asyncFn = opts;
    opts = {};
  }
  const snapshot = captureOmpConfigSnapshot(opts && typeof opts === 'object' ? opts : {});
  try {
    return await asyncFn(snapshot);
  } finally {
    restoreOmpConfigSnapshot(snapshot);
  }
}

/**
 * 生成 shell 包装：执行 cmd 后把 config.yml 还原为 backupPath 的字节；
 * existed=false（原本无文件）时删除启动期间新建的 config.yml。没备份且 existed 未声明时不动文件。
 */
export function buildOmpConfigRestoreWrapper(cmdStr, { configPath, backupPath, existed } = {}) {
  const cmd = String(cmdStr ?? '');
  if (!cmd) return '';
  if (!configPath || !backupPath) return cmd;
  const cfg = shellSingleQuoteLocal(expandTilde(String(configPath)));
  const bak = shellSingleQuoteLocal(expandTilde(String(backupPath)));
  const removeWhenAbsent = existed === false ? '1' : '0';
  const script = [
    '__ch_omp_rc=0',
    `{ ${cmd}; } || __ch_omp_rc=$?`,
    `if [ -f ${bak} ]; then`,
    `  __ch_omp_tmp=${cfg}.ch-restore.$$`,
    `  cp -p ${bak} "$__ch_omp_tmp" && mv -f "$__ch_omp_tmp" ${cfg}`,
    `elif [ '${removeWhenAbsent}' = '1' ]; then`,
    `  rm -f ${cfg}`,
    'fi',
    'exit $__ch_omp_rc',
  ].join('\n');
  return `bash -c ${shellSingleQuoteLocal(script)}`;
}

// ===== pi 会话残留清理（阶段 082 S4 · I-146）=====

const PI_ARTIFACT_SIBLING_SUFFIXES = ['_meta.json', '_input.md', '_output.md', '.jsonl', '_transcript.jsonl'];

function isSafePiSessionId(sessionId) {
  if (typeof sessionId !== 'string') return false;
  const sid = sessionId.trim();
  if (!sid || sid === '?' || sid === '—' || sid === '.' || sid === '..') return false;
  if (sid.includes('..') || /[\\/\0]/.test(sid)) return false;
  return /^[A-Za-z0-9._-]+$/.test(sid);
}

function isSafePiEntryName(name) {
  return typeof name === 'string' && Boolean(name) && name !== '.' && name !== '..'
    && !name.includes('..') && !/[\\/\0]/.test(name);
}

function readPiHeaderSessionId(filePath) {
  const first = readFileHeadUtf8(filePath, 4096).split('\n')[0];
  if (!first || !first.trim()) return null;
  try {
    const j = JSON.parse(first);
    if (!j || typeof j !== 'object' || Array.isArray(j)) return null;
    if ((j.type === 'session' || !('type' in j)) && typeof j.id === 'string' && j.id.trim()) {
      return j.id.trim();
    }
  } catch { /* 损坏首行安全跳过 */ }
  return null;
}

function joinWithCandidateHomes(rawPath, homeCandidates) {
  const s = String(rawPath ?? '').trim();
  if (!s) return [];
  if (s === '~') return [...homeCandidates];
  if (s.startsWith('~/')) return homeCandidates.map((h) => join(h, s.slice(2)));
  return [s];
}

function resolvePiSessionsCandidateDirs(opts = {}) {
  if (opts.sessionsDir !== undefined && opts.sessionsDir !== null) {
    const rawList = Array.isArray(opts.sessionsDir) ? opts.sessionsDir : [opts.sessionsDir];
    const homes = resolveHomeCandidates({ pid: opts.pid ?? null, procRoot: opts.procRoot || '/proc', home: opts.home ?? null });
    const out = [];
    for (const item of rawList) {
      if (typeof item !== 'string' || !item.trim()) continue;
      out.push(expandTilde(item.trim()));
      out.push(...joinWithCandidateHomes(item.trim(), homes));
    }
    return dedupePaths(out);
  }
  const procRoot = opts.procRoot || '/proc';
  const store = getEngineSpec('pi')?.sessionStore;
  const defaultRel = store?.sessionsDir || '~/.pi/agent/sessions';
  const homeCandidates = resolveHomeCandidates({ pid: opts.pid ?? null, procRoot, home: opts.home ?? null });
  const piSessEnv = opts.pid ? readProcEnvVar(opts.pid, 'PI_CODING_AGENT_SESSION_DIR', procRoot) : null;
  const piDirEnv = opts.pid ? readProcEnvVar(opts.pid, 'PI_CODING_AGENT_DIR', procRoot) : null;
  const envSess = typeof process.env.PI_CODING_AGENT_SESSION_DIR === 'string' ? process.env.PI_CODING_AGENT_SESSION_DIR.trim() : '';
  const envDir = typeof process.env.PI_CODING_AGENT_DIR === 'string' ? process.env.PI_CODING_AGENT_DIR.trim() : '';
  return dedupePaths([
    ...(piSessEnv ? [expandTilde(piSessEnv), ...joinWithCandidateHomes(piSessEnv, homeCandidates)] : []),
    ...(piDirEnv ? [expandTilde(join(piDirEnv, 'sessions')), ...joinWithCandidateHomes(join(piDirEnv, 'sessions'), homeCandidates)] : []),
    ...(envSess ? [expandTilde(envSess), ...joinWithCandidateHomes(envSess, homeCandidates)] : []),
    ...(envDir ? [expandTilde(join(envDir, 'sessions')), ...joinWithCandidateHomes(join(envDir, 'sessions'), homeCandidates)] : []),
    expandTilde(defaultRel),
    ...joinWithCandidateHomes(defaultRel, homeCandidates),
  ]);
}

function lstatSafe(targetPath) {
  try { return lstatSync(targetPath); } catch { return null; }
}

function collectMatchingStemsInProjectDir(projDir, sid) {
  const stems = new Set();
  let entries = [];
  try { entries = readdirSync(projDir); } catch { return stems; }
  for (const name of entries) {
    if (!isSafePiEntryName(name)) continue;
    const full = join(projDir, name);
    const st = lstatSafe(full);
    if (!st || st.isSymbolicLink()) continue;
    if (st.isFile() && name.endsWith('.jsonl')) {
      const stem = name.slice(0, -'.jsonl'.length);
      if (!isSafePiEntryName(stem) || stem === 'subagent-artifacts') continue;
      if (stem === sid || stem.includes(`_${sid}`) || readPiHeaderSessionId(full) === sid) {
        stems.add(stem);
      }
    } else if (st.isDirectory() && name !== 'subagent-artifacts') {
      if (name === sid || name.endsWith(`_${sid}`)) {
        stems.add(name);
      }
    }
  }
  return stems;
}

/**
 * I-146 只读探测：收集当前 pi sessionsDir 下归属 sessionId 的项目目录与会话文件 stem。
 * 供 cmdComplete 在调用 agent-panel 删除 .jsonl 前记录匹配 stem，防止 panel 删掉非标准命名
 * .jsonl 后失去伴随目录对照线索。绝不跟随任何软链，永不抛错。
 */
export function findPiMatchingSessionStems(sessionId, opts = {}) {
  if (!isSafePiSessionId(sessionId)) return [];
  const sid = sessionId.trim();
  const out = [];
  const seenReal = new Set();
  for (const sdir of resolvePiSessionsCandidateDirs(opts)) {
    const stRoot = lstatSafe(sdir);
    if (!stRoot || stRoot.isSymbolicLink() || !stRoot.isDirectory()) continue;
    let rp;
    try { rp = realpathSync(sdir); } catch { continue; }
    if (seenReal.has(rp)) continue;
    seenReal.add(rp);
    let projNames = [];
    try { projNames = readdirSync(sdir); } catch { continue; }
    for (const projName of projNames) {
      if (!isSafePiEntryName(projName)) continue;
      const projDir = join(sdir, projName);
      const stProj = lstatSafe(projDir);
      if (!stProj || stProj.isSymbolicLink() || !stProj.isDirectory()) continue;
      for (const stem of collectMatchingStemsInProjectDir(projDir, sid)) {
        out.push({ projDir, stem });
      }
    }
  }
  return out;
}

/**
 * I-146：清理 pi 老会话遗留的同名伴随目录（`<proj>/<stem>/`，如含 `forks/`）及归属该会话的
 * `<proj>/subagent-artifacts/` 产物组（仅当 `*_meta.json` 解析出 `parentSessionId === sessionId`）。
 * 安全红线：校验 sessionId 无路径穿越；全链路 lstatSync 跳过任何软链；绝不误删其它会话目录、
 * 缺失/损坏/他人 parentSessionId 的子代理产物。返回 { ok, removedDirs, removedFiles, errors }，永不抛错。
 */
export function cleanupPiSessionArtifacts(sessionId, opts = {}) {
  const removedDirs = [];
  const removedFiles = [];
  const errors = [];
  if (!isSafePiSessionId(sessionId)) {
    return { ok: false, reason: 'invalid_session_id', removedDirs, removedFiles, errors };
  }
  const sid = sessionId.trim();
  const knownByProj = new Map();
  if (Array.isArray(opts.knownStems)) {
    for (const item of opts.knownStems) {
      if (!item || typeof item.projDir !== 'string' || !isSafePiEntryName(item.stem) || item.stem === 'subagent-artifacts') continue;
      let key;
      try { key = realpathSync(item.projDir); } catch { key = item.projDir; }
      if (!knownByProj.has(key)) knownByProj.set(key, new Set());
      knownByProj.get(key).add(item.stem);
    }
  }

  const seenReal = new Set();
  for (const sdir of resolvePiSessionsCandidateDirs(opts)) {
    const stRoot = lstatSafe(sdir);
    if (!stRoot || stRoot.isSymbolicLink() || !stRoot.isDirectory()) continue;
    let rp;
    try { rp = realpathSync(sdir); } catch { continue; }
    if (seenReal.has(rp)) continue;
    seenReal.add(rp);

    let projNames = [];
    try { projNames = readdirSync(sdir); } catch (e) { errors.push(`${sdir}: ${e?.message ?? e}`); continue; }
    for (const projName of projNames) {
      if (!isSafePiEntryName(projName)) continue;
      const projDir = join(sdir, projName);
      const stProj = lstatSafe(projDir);
      if (!stProj || stProj.isSymbolicLink() || !stProj.isDirectory()) continue;

      let projReal = projDir;
      try { projReal = realpathSync(projDir); } catch { /* ignore */ }
      const targetStems = collectMatchingStemsInProjectDir(projDir, sid);
      for (const known of knownByProj.get(projReal) || knownByProj.get(projDir) || []) {
        targetStems.add(known);
      }

      for (const stem of targetStems) {
        if (!isSafePiEntryName(stem) || stem === 'subagent-artifacts') continue;
        const compDir = join(projDir, stem);
        const stComp = lstatSafe(compDir);
        if (!stComp || stComp.isSymbolicLink() || !stComp.isDirectory()) continue;
        try {
          rmSync(compDir, { recursive: true, force: true });
          removedDirs.push(compDir);
        } catch (e) {
          errors.push(`${compDir}: ${e?.message ?? e}`);
        }
      }

      const artifactsDir = join(projDir, 'subagent-artifacts');
      const stArt = lstatSafe(artifactsDir);
      if (!stArt || stArt.isSymbolicLink() || !stArt.isDirectory()) continue;
      let artEntries = [];
      try { artEntries = readdirSync(artifactsDir); } catch (e) { errors.push(`${artifactsDir}: ${e?.message ?? e}`); continue; }
      for (const entry of artEntries) {
        if (!entry.endsWith('_meta.json') || !isSafePiEntryName(entry)) continue;
        const metaPath = join(artifactsDir, entry);
        const stMeta = lstatSafe(metaPath);
        if (!stMeta || stMeta.isSymbolicLink() || !stMeta.isFile()) continue;
        let meta = null;
        try { meta = JSON.parse(readFileSync(metaPath, 'utf8')); } catch { continue; }
        if (!meta || typeof meta !== 'object' || Array.isArray(meta) || meta.parentSessionId !== sid) continue;

        const base = entry.slice(0, -'_meta.json'.length);
        if (!isSafePiEntryName(base)) continue;
        for (const suffix of PI_ARTIFACT_SIBLING_SUFFIXES) {
          const sibPath = join(artifactsDir, `${base}${suffix}`);
          const stSib = lstatSafe(sibPath);
          if (!stSib || stSib.isSymbolicLink() || !stSib.isFile()) continue;
          try {
            unlinkSync(sibPath);
            removedFiles.push(sibPath);
          } catch (e) {
            errors.push(`${sibPath}: ${e?.message ?? e}`);
          }
        }
      }
    }
  }
  return { ok: true, removedDirs, removedFiles, errors };
}

// ============================================================================
// Stage 083 S3: subcli 能力查询与洁净 argv/env 构建原语（engines.json 单一来源）
// ============================================================================

const SUBCLI_STRIP_KEY_RE = /^(?:HC_|HERDR_|TMUX|CODINGHUB_PANE_|CLAUDE)/;
const SUBCLI_BASE_WHITELIST = [
  'USER',
  'LOGNAME',
  'SHELL',
  'LANG',
  'LC_ALL',
  'PATH',
  'XDG_RUNTIME_DIR',
  'TMPDIR',
  'CODINGHUB_SUBCLI_JOB',
  'CODINGHUB_PROJECT_ROOT',
];

function cloneSubcliSpec(sc) {
  if (!sc || typeof sc !== 'object') return null;
  return JSON.parse(JSON.stringify(sc));
}

export function getSubcliSpec(engine) {
  const spec = getEngineSpec(engine);
  return cloneSubcliSpec(spec?.subcli ?? null);
}

export function listSubcliClis() {
  const engines = loadEngines().engines || {};
  return Object.values(engines)
    .filter((spec) => spec?.subcli?.canBeSubcli === true)
    .map((spec) => spec.id);
}

export function canSpawnSubcli(engine) {
  return getEngineSpec(engine)?.subcli?.canSpawn === true;
}

export function canBeSubcli(engine) {
  return getEngineSpec(engine)?.subcli?.canBeSubcli === true;
}

// ============================================================================
// Stage 083 S7: 启用 subcli 席位硬关原生子代理参数工具
// ============================================================================

function formatDisableFlagShellToken(tok) {
  const s = String(tok ?? '');
  if (!s) return "''";
  return /^[A-Za-z0-9_.,=:/@-]+$/.test(s) ? s : shellSingleQuoteLocal(s);
}

function groupFlagUnits(flags) {
  const units = [];
  let i = 0;
  while (i < flags.length) {
    const tok = flags[i];
    if (tok.startsWith('-') && !tok.includes('=')) {
      const unit = [tok];
      let j = i + 1;
      while (j < flags.length && !flags[j].startsWith('-')) {
        unit.push(flags[j]);
        j++;
      }
      units.push(unit);
      i = j;
    } else {
      units.push([tok]);
      i++;
    }
  }
  return units;
}

function matchUnitAt(tokens, idx, unit) {
  if (idx + unit.length <= tokens.length) {
    let exact = true;
    for (let k = 0; k < unit.length; k++) {
      if (tokens[idx + k] !== unit[k]) { exact = false; break; }
    }
    if (exact) return unit.length;
  }
  if (unit.length === 1 && unit[0].includes('=')) {
    const eq = unit[0].indexOf('=');
    const f = unit[0].slice(0, eq);
    const v = unit[0].slice(eq + 1);
    if (idx + 1 < tokens.length && tokens[idx] === f && tokens[idx + 1] === v) {
      return 2;
    }
    if (f === '--disallowedTools' && idx + 2 < tokens.length && tokens[idx] === f && tokens[idx + 1] === 'Agent' && tokens[idx + 2] === 'Task') {
      return 3;
    }
  }
  if (unit.length === 2 && unit[0].startsWith('-') && !unit[0].includes('=')) {
    if (tokens[idx] === `${unit[0]}=${unit[1]}`) return 1;
  }
  return 0;
}

function hasFlagUnit(tokens, unit) {
  for (let i = 0; i < tokens.length; i++) {
    if (matchUnitAt(tokens, i, unit) > 0) return true;
  }
  return false;
}

export function disableNativeSubagentFlags(engine) {
  const raw = getEngineSpec(engine)?.subcli?.disableNativeSubagentFlags;
  if (!Array.isArray(raw)) return [];
  return raw.filter((x) => typeof x === 'string' && x.trim()).map((x) => x.trim());
}

export function hasEnabledSubcliForMember(roster, memberName) {
  if (!roster || typeof roster !== 'object' || !Array.isArray(roster.subclis)) return false;
  const target = String(memberName ?? '').trim();
  if (!target) return false;
  return roster.subclis.some((row) => {
    if (!row || typeof row !== 'object') return false;
    if (String(row.parentName ?? '').trim() !== target) return false;
    const status = String(row.status ?? '').trim();
    if (status === '⏸' || /⏸|pause|hold/i.test(status)) return false;
    const cli = typeof row.cli === 'string' ? row.cli.trim() : '';
    if (!cli || cli === '—' || cli === '-') return false;
    return canBeSubcli(cli);
  });
}

export function stripDisableNativeSubagentFlags(engine, tokensOrCmd) {
  const enginesToStrip = engine && engine !== '*'
    ? [engine]
    : Object.keys(loadEngines().engines || {});
  const units = [];
  for (const eng of enginesToStrip) {
    units.push(...groupFlagUnits(disableNativeSubagentFlags(eng)));
  }
  if (!units.length) {
    return Array.isArray(tokensOrCmd) ? tokensOrCmd.slice() : tokensOrCmd;
  }
  const isArr = Array.isArray(tokensOrCmd);
  const toks = isArr ? tokensOrCmd.map(String) : tokenizeArgv(tokensOrCmd);
  if (!toks.length) return isArr ? [] : tokensOrCmd;
  const out = [];
  let changed = false;
  for (let i = 0; i < toks.length; ) {
    let matchedLen = 0;
    for (const unit of units) {
      const m = matchUnitAt(toks, i, unit);
      if (m > matchedLen) matchedLen = m;
    }
    if (matchedLen > 0) {
      changed = true;
      i += matchedLen;
    } else {
      out.push(toks[i]);
      i += 1;
    }
  }
  if (isArr) return out;
  if (!changed) return tokensOrCmd;
  return out.map(formatDisableFlagShellToken).join(' ');
}

export function appendDisableNativeSubagentFlags(engine, tokensOrCmd, enabled = true) {
  if (!enabled) {
    return Array.isArray(tokensOrCmd) ? tokensOrCmd.slice() : tokensOrCmd;
  }
  const flags = disableNativeSubagentFlags(engine);
  if (!flags.length) {
    return Array.isArray(tokensOrCmd) ? tokensOrCmd.slice() : tokensOrCmd;
  }
  const units = groupFlagUnits(flags);
  if (Array.isArray(tokensOrCmd)) {
    const out = tokensOrCmd.map(String);
    for (const unit of units) {
      if (!hasFlagUnit(out, unit)) out.push(...unit);
    }
    return out;
  }
  if (typeof tokensOrCmd !== 'string') return tokensOrCmd;
  const curToks = tokenizeArgv(tokensOrCmd);
  const toAdd = [];
  for (const unit of units) {
    if (!hasFlagUnit(curToks, unit) && !hasFlagUnit(toAdd, unit)) {
      toAdd.push(...unit);
    }
  }
  if (!toAdd.length) return tokensOrCmd;
  const suffix = toAdd.map(formatDisableFlagShellToken).join(' ');
  const trimmed = tokensOrCmd.trimEnd();
  return trimmed ? `${trimmed} ${suffix}` : suffix;
}

function resolveHostHomedir(baseEnv) {
  try {
    const h = userInfo().homedir;
    if (typeof h === 'string' && h.trim()) return h;
  } catch { /* fallback */ }
  if (typeof baseEnv?.HOME === 'string' && baseEnv.HOME.trim()) return baseEnv.HOME;
  return homedir();
}

export function buildSubcliEnv(engine, opts = {}) {
  const sc = getSubcliSpec(engine);
  const role = opts.role === 'write' ? 'write' : 'read';
  const baseEnv = opts.baseEnv && typeof opts.baseEnv === 'object' ? opts.baseEnv : process.env;
  const env = {};

  env.HOME = (typeof opts.home === 'string' && opts.home.trim())
    ? opts.home.trim()
    : resolveHostHomedir(baseEnv);

  for (const key of SUBCLI_BASE_WHITELIST) {
    if (typeof baseEnv[key] === 'string' && baseEnv[key] !== '') {
      env[key] = baseEnv[key];
    }
  }
  env.TERM = 'xterm-256color';

  if (typeof opts.jobId === 'string' && opts.jobId.trim()) {
    env.CODINGHUB_SUBCLI_JOB = opts.jobId.trim();
  }
  if (typeof opts.projectRoot === 'string' && opts.projectRoot.trim()) {
    env.CODINGHUB_PROJECT_ROOT = opts.projectRoot.trim();
  }

  if (role === 'write') {
    const targetDir = (typeof opts.cargoTargetDir === 'string' && opts.cargoTargetDir.trim())
      ? opts.cargoTargetDir.trim()
      : (typeof baseEnv.CARGO_TARGET_DIR === 'string' && baseEnv.CARGO_TARGET_DIR.trim() ? baseEnv.CARGO_TARGET_DIR.trim() : '');
    if (targetDir) env.CARGO_TARGET_DIR = targetDir;
  }

  if (sc?.env && typeof sc.env === 'object') {
    for (const [k, v] of Object.entries(sc.env)) {
      if (v !== undefined && v !== null) env[k] = String(v);
    }
  }

  if (Array.isArray(sc?.envPassthrough)) {
    for (const k of sc.envPassthrough) {
      if (typeof k !== 'string' || !k || SUBCLI_STRIP_KEY_RE.test(k)) continue;
      if (typeof baseEnv[k] === 'string' && baseEnv[k] !== '') {
        env[k] = baseEnv[k];
      }
    }
  }

  if (opts.extraEnv && typeof opts.extraEnv === 'object') {
    for (const [k, v] of Object.entries(opts.extraEnv)) {
      if (v !== undefined && v !== null) env[k] = String(v);
    }
  }

  // 094 S2（T424）：write 子进程显式进入测试态，复用 scripts/test-guard.mjs 拒写真实已登记项目；
  // read 子进程不设。父席位（_pane）不经本函数，subcli_done 投信与父状态写入不受影响。
  if (role === 'write') env.CODINGHUB_TEST = '1';

  for (const k of Object.keys(env)) {
    if (SUBCLI_STRIP_KEY_RE.test(k)) delete env[k];
  }
  return env;
}

function readRolePromptText(rolePromptFile, role) {
  const candidates = [];
  if (typeof rolePromptFile === 'string' && rolePromptFile.trim()) {
    candidates.push(rolePromptFile.trim());
  }
  candidates.push(join(HERE, 'subcli', 'roles', `${role}.md`));
  for (const p of candidates) {
    try {
      if (!existsSync(p)) continue;
      const raw = readFileSync(p, 'utf8');
      const stripped = raw.replace(/^---\r?\n[\s\S]*?\r?\n---\r?\n*/, '').trim();
      if (stripped) return stripped;
    } catch { /* fallback */ }
  }
  return role === 'write'
    ? 'CodingHub subcli-write bounded worker. Only implement the requested changes.'
    : 'CodingHub subcli-read read-only investigator. Never modify files or run shell commands.';
}

function buildOpencodeConfigContent({ role, rolePromptFile, agentName, policy = null }) {
  const readPrompt = readRolePromptText(role === 'read' ? rolePromptFile : '', 'read');
  const writePrompt = readRolePromptText(role === 'write' ? rolePromptFile : '', 'write');
  const readPerm = {
    '*': 'deny',
    read: 'allow',
    grep: 'allow',
    glob: 'allow',
    list: 'allow',
    bash: 'deny',
    shell: 'deny',
    edit: 'deny',
    write: 'deny',
    patch: 'deny',
    task: 'deny',
    subagent: 'deny',
    webfetch: 'deny',
    websearch: 'deny',
    browser: 'deny',
    question: 'deny',
    skill: 'deny',
  };
  const writePerm = {
    '*': 'allow',
    task: 'deny',
    subagent: 'deny',
    webfetch: 'deny',
    websearch: 'deny',
    browser: 'deny',
    question: 'deny',
  };
  // codinghub subcli 单源能力策略翻译（policy 为空时保持既有基础权限逐字节不变）：
  // 联网工具仅 read + network=true 时 allow，write 恒 deny；denied 工具双角色恒 deny；
  // external_directory 采用 permission_map 时只放行策略给定的允许目录（resolve 已剔除禁用目录）。
  if (policy && typeof policy === 'object') {
    const readNetValue = (policy.network === true && role === 'read') ? 'allow' : 'deny';
    for (const tool of policy.networkTools || []) {
      if (typeof tool !== 'string' || !tool) continue;
      readPerm[tool] = readNetValue;
      writePerm[tool] = 'deny';
    }
    for (const tool of policy.deniedTools || []) {
      if (typeof tool !== 'string' || !tool) continue;
      readPerm[tool] = 'deny';
      writePerm[tool] = 'deny';
    }
    if (
      policy.externalDirMode === 'permission_map'
      && Array.isArray(policy.allowedReadAbsDirs)
      && policy.allowedReadAbsDirs.length > 0
    ) {
      const forbiddenSet = new Set(
        Array.isArray(policy.forbiddenDirs) ? policy.forbiddenDirs.map((d) => String(d)) : [],
      );
      const readExtDir = { '*': 'deny' };
      for (const rawDir of policy.allowedReadAbsDirs) {
        const dir = String(rawDir || '');
        if (!dir || dir === '/') continue;
        if (forbiddenSet.size > 0 && forbiddenSet.has(basename(dir))) continue;
        readExtDir[dir] = 'allow';
        readExtDir[`${dir}/**`] = 'allow';
      }
      readPerm.external_directory = readExtDir;
      const worktreeDir = String(policy.worktreeAbsDir || '');
      const hasValidWorktree = Boolean(
        worktreeDir
        && worktreeDir !== '/'
        && !(forbiddenSet.size > 0 && forbiddenSet.has(basename(worktreeDir))),
      );
      let writeExtDir;
      if (hasValidWorktree) {
        writeExtDir = { '*': 'deny' };
        for (const rawDir of policy.allowedReadAbsDirs) {
          const dir = String(rawDir || '');
          if (!dir || dir === '/') continue;
          const base = basename(dir);
          if (forbiddenSet.size > 0 && forbiddenSet.has(base)) continue;
          // P2-9：写任务有独立 worktree 时，剥离主仓 repo 与只读 ref，杜绝误写主树或只读参考
          if (base === 'repo' || base === 'ref') continue;
          writeExtDir[dir] = 'allow';
          writeExtDir[`${dir}/**`] = 'allow';
        }
        writeExtDir[worktreeDir] = 'allow';
        writeExtDir[`${worktreeDir}/**`] = 'allow';
      } else {
        writeExtDir = { ...readExtDir };
      }
      writePerm.external_directory = writeExtDir;
    }
  }
  const agents = {
    'subcli-read': {
      description: 'CodingHub subcli read-only agent',
      mode: 'primary',
      prompt: readPrompt,
      permission: readPerm,
    },
    'subcli-write': {
      description: 'CodingHub subcli bounded write worker',
      mode: 'primary',
      prompt: writePrompt,
      permission: writePerm,
    },
  };
  if (agentName && agentName !== 'subcli-read' && agentName !== 'subcli-write') {
    agents[agentName] = {
      description: `CodingHub subcli ${role} agent`,
      mode: 'primary',
      prompt: role === 'write' ? writePrompt : readPrompt,
      permission: role === 'write' ? writePerm : readPerm,
    };
  }
  return JSON.stringify({ agent: agents });
}

export function buildSubcliArgv(engine, opts = {}) {
  const spec = getEngineSpec(engine);
  const sc = getSubcliSpec(engine);
  if (!spec || !sc || sc.canBeSubcli !== true) {
    throw new Error(`Engine '${engine}' cannot run as subcli`);
  }

  const role = opts.role ?? 'read';
  if (role !== 'read' && role !== 'write') {
    throw new Error(`Invalid subcli role '${role}': expected 'read' or 'write'`);
  }

  const mode = opts.mode ?? 'run';
  if (mode !== 'run' && mode !== 'resume') {
    throw new Error(`Invalid subcli mode '${mode}': expected 'run' or 'resume'`);
  }

  const sessionId = typeof opts.sessionId === 'string' ? opts.sessionId.trim() : '';
  if (mode === 'resume' && !sessionId) {
    throw new Error(`sessionId is required for subcli resume (${engine})`);
  }

  const model = typeof opts.model === 'string' ? opts.model.trim() : '';
  const effort = typeof opts.effort === 'string' ? opts.effort.trim() : '';
  if (effort && Array.isArray(sc.efforts) && sc.efforts.length > 0 && !sc.efforts.includes(effort)) {
    throw new Error(`Invalid effort '${effort}' for engine '${engine}'; allowed: ${sc.efforts.join(', ')}`);
  }

  // codinghub subcli 单源能力策略解析：显式 policy 优先；否则仅当调用方显式传入
  // parentPosition/network/projectRoot/worktreeDir 时才解析（既有不传这些字段的调用保持
  // effectivePolicy=null，100% 向后兼容）。
  let effectivePolicy = null;
  if (opts.policy && typeof opts.policy === 'object') {
    if (opts.policy.ok === false) {
      const policyErr = new Error(opts.policy.error || 'codinghub subcli 策略拒绝派发');
      policyErr.code = opts.policy.code || 'POLICY_REJECTED';
      throw policyErr;
    }
    effectivePolicy = opts.policy;
  } else if (
    opts.parentPosition !== undefined
    || opts.network !== undefined
    || opts.projectRoot
    || opts.worktreeDir
  ) {
    const resolvedForArgv = resolveSubcliPolicy({
      parentPosition: opts.parentPosition ?? '',
      role,
      adapter: sc.adapter || engine,
      taskNetwork: opts.network ?? null,
      projectRoot: opts.projectRoot || '',
      worktreeDir: opts.worktreeDir || '',
    });
    if (!resolvedForArgv.ok) {
      const policyErr = new Error(resolvedForArgv.error || 'codinghub subcli 策略拒绝派发');
      policyErr.code = resolvedForArgv.code || 'POLICY_REJECTED';
      throw policyErr;
    }
    effectivePolicy = resolvedForArgv;
  }

  const sessionDir = typeof opts.sessionDir === 'string' ? opts.sessionDir.trim() : '';
  const rolePromptFile = typeof opts.rolePromptFile === 'string' ? opts.rolePromptFile.trim() : '';
  const prompt = typeof opts.prompt === 'string' ? opts.prompt : '';
  const customAgent = typeof opts.agent === 'string' ? opts.agent.trim() : '';

  const bin = spec.binary || engine;
  const template = Array.isArray(sc[mode]) ? sc[mode] : [];
  const argv = template.map((tok) => (tok === '{sessionId}' ? sessionId : String(tok)));

  const env = buildSubcliEnv(engine, {
    role,
    baseEnv: opts.baseEnv,
    extraEnv: opts.extraEnv,
    home: opts.home,
    jobId: opts.jobId,
    projectRoot: opts.projectRoot,
    cargoTargetDir: opts.cargoTargetDir,
  });

  // codinghub `pi` 只读联网扩展：仅只读且策略开启联网时探查隔离代理目录内的扩展落盘；
  // 未安装时优雅降级为纯本地只读（不追加 -e、不追加联网工具、不设检索only环境变量）。
  let piExtPath = null;
  if (
    sc.adapter === 'pi'
    && role === 'read'
    && effectivePolicy?.network === true
    && Array.isArray(effectivePolicy.networkTools)
    && effectivePolicy.networkTools.length > 0
  ) {
    piExtPath = resolvePiNetworkExtension({
      home: env.HOME,
      piAgentDir: env.PI_CODING_AGENT_DIR || '',
      extensionPackage: effectivePolicy.networkExtensionPackage || 'pi-web-access',
      extensionEntries: effectivePolicy.networkExtensionEntries?.length > 0
        ? effectivePolicy.networkExtensionEntries
        : ['dist/index.js', 'index.ts'],
      overridePath: opts.piWebExtensionPath || opts.baseEnv?.CODINGHUB_PI_WEB_EXTENSION || '',
    });
    if (piExtPath) {
      argv.push('-e', piExtPath);
      if (effectivePolicy.networkRetrievalOnly !== false) {
        env.PI_WEB_ACCESS_RETRIEVAL_ONLY = '1';
      }
    }
  }

  if (sc.toolsFlag && sc.tools?.[role]) {
    let toolsValue = sc.tools[role];
    if (
      sc.adapter === 'omp'
      && role === 'read'
      && effectivePolicy?.network === true
      && Array.isArray(effectivePolicy.networkTools)
      && effectivePolicy.networkTools.length > 0
    ) {
      const mergedTools = [];
      const seenTools = new Set();
      for (const tool of [...String(toolsValue).split(','), ...effectivePolicy.networkTools]) {
        const trimmed = String(tool).trim();
        if (!trimmed || seenTools.has(trimmed)) continue;
        seenTools.add(trimmed);
        mergedTools.push(trimmed);
      }
      toolsValue = mergedTools.join(',');
    }
    if (
      sc.adapter === 'pi'
      && role === 'read'
      && piExtPath
      && Array.isArray(effectivePolicy?.networkTools)
      && effectivePolicy.networkTools.length > 0
    ) {
      const mergedTools = [];
      const seenTools = new Set();
      for (const tool of [...String(toolsValue).split(','), ...effectivePolicy.networkTools]) {
        const trimmed = String(tool).trim();
        if (!trimmed || seenTools.has(trimmed)) continue;
        if (trimmed === 'bash' || trimmed === 'edit' || trimmed === 'write' || trimmed === 'patch') continue;
        seenTools.add(trimmed);
        mergedTools.push(trimmed);
      }
      toolsValue = mergedTools.join(',');
    }
    argv.push(sc.toolsFlag, toolsValue);
  }

  const targetAgent = customAgent || sc.agents?.[role] || '';
  if (sc.agentFlag && targetAgent) {
    argv.push(sc.agentFlag, targetAgent);
  }

  if (sessionDir && sc.sessionDirFlag) {
    argv.push(sc.sessionDirFlag, sessionDir);
  }

  if (sc.effortFormat === 'hashVariant') {
    if (model) {
      const mVal = effort && !model.includes('#') ? `${model}#${effort}` : model;
      argv.push(sc.modelFlag || '--model', mVal);
    }
  } else {
    if (model) argv.push(sc.modelFlag || '--model', model);
    if (effort) argv.push(sc.effortFlag || '--thinking', effort);
  }

  if (rolePromptFile && sc.rolePromptFlag) {
    argv.push(sc.rolePromptFlag, rolePromptFile);
  }

  if (sc.adapter === 'opencode') {
    env.OPENCODE_CONFIG_CONTENT = buildOpencodeConfigContent({
      role,
      rolePromptFile,
      agentName: targetAgent,
      policy: effectivePolicy,
    });
  }

  if (prompt.length > 0) {
    argv.push('--', prompt);
  }

  return { bin, argv, env };
}
