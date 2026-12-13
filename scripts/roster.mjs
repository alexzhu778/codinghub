// roster 解析 v3.5 —— 按章节与表头解析 + subcli 章节 + 统一原子回写 + v3.5 升级
//
// 契约：
//   - 成员只从 `## 成员` 下的表格取（无 `## 成员` 标题的老文件按旧逻辑），绝不把 `## subcli` 行当作成员；
//   - 成员对象新增 `name`（名字列）与 `position`（职位列），`role` 字段保持 = 名字（向后兼容）；
//   - v3.4 及更早格式（表头首列为「职位」）逐分支兼容，name = position = 职位列值；
//   - 导出统一原子回写 `updateRosterMember`（改 hcTerm 时同步更新 `## subcli` 父级终端）、
//     校验函数 `isValidSubcliName` / `validateSubcliRows`、升级函数 `upgradeRosterText` 与 CLI `upgrade`。

import { existsSync, mkdirSync, readdirSync, readFileSync, realpathSync, renameSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { getEngineSpec, hasEngine } from './engines.mjs';
import { readRegistry } from './registry.mjs';
import { assertWritableRoot, isRealRegisteredRoot, isTestMode } from './test-guard.mjs';

export const SUBCLI_NAME_RE = /^[a-z][a-z0-9_-]{0,31}$/;
export const SUBCLI_RESERVED_NAMES = new Set(['human', 'watchdog', 'rotate', 'courier', 'system', 'unknown', 'subcli']);

// fallback-only：engines.json 不可读 / 引擎未带 [engine.subcli] 时的最后兜底；正常路径一律优先 getEngineSpec()。
const DEFAULT_CAN_SPAWN_ENGINES = new Set(['claude', 'codex', 'agy']); // fallback-only
const DEFAULT_CAN_BE_SUBCLI_ENGINES = new Set(['pi', 'omp', 'opencode']); // fallback-only
const DEFAULT_SUBCLI_EFFORTS = Object.freeze({
  pi: ['off', 'minimal', 'low', 'medium', 'high', 'xhigh'],
  omp: ['off', 'minimal', 'low', 'medium', 'high', 'xhigh'],
  opencode: ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'],
});

export const SUBCLI_TABLE_HEADER = '| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |';
export const SUBCLI_TABLE_SEP = '|---|---|---|---|---|---|---|---|';

export const SEAT_ENV_HEADING = '## 席位环境';
export const SEAT_ENV_TABLE_HEADER = '| 名字 | 引擎 | 原生会话id | 账号目录 | 实例目录 |';
export const SEAT_ENV_TABLE_SEP = '|---|---|---|---|---|';

export function defaultSubcliConfig() {
  return {
    maxRunning: 4,
    timeoutMinutes: 60,
    stallMinutes: 10,
    maxAttempts: 3,
    rateLimitWaitSeconds: 180,
    maxWrite: 3,
    gcDays: 3,
    worktreeSeed: [],
  };
}

const ROSTER_SCRIPT_DIR = resolve(dirname(fileURLToPath(import.meta.url)));

/** realpath 尽力而为：路径不存在（如已删除的注册项）时回落 resolve 结果。 */
function safeRealpath(p) {
  try {
    return realpathSync(resolve(p));
  } catch {
    return resolve(p);
  }
}

/** 空占位（`—` / `-` / 空串）归一为 null；其余保留原值。 */
function emptyPlaceholderToNull(raw) {
  const s = String(raw ?? '').trim();
  if (!s || s === '—' || s === '-') return null;
  return s;
}

/** 读取时把 `~` / `~/...` 展开为 homeDir（默认 os.homedir）；空占位返回 null。 */
export function expandTilde(raw, homeDir = homedir()) {
  const s = emptyPlaceholderToNull(raw);
  if (!s) return null;
  const home = String(homeDir ?? '').replace(/\/+$/, '');
  if (s === '~') return home || s;
  if (s.startsWith('~/')) return home ? join(home, s.slice(2)) : s;
  return s;
}

/** 写出时把 homeDir 下的绝对路径缩为 `~` / `~/...`；空值写成 `—`（防跨调用写法分叉）。 */
export function formatSeatEnvPath(p, homeDir = homedir()) {
  const s = emptyPlaceholderToNull(p);
  if (!s) return '—';
  const home = String(homeDir ?? '').replace(/\/+$/, '');
  if (!home) return s;
  if (s === home) return '~';
  if (s.startsWith(`${home}/`)) return `~/${s.slice(home.length + 1)}`;
  return s;
}

function hasRoster(dir) {
  return existsSync(join(dir, 'ledger', 'roster.md'));
}

function isRegisteredDir(dir, registryPath) {
  const real = safeRealpath(dir);
  try {
    return readRegistry(registryPath).projects.some((entry) => (
      typeof entry?.dir === 'string' && safeRealpath(entry.dir) === real
    ));
  } catch {
    return false;
  }
}

/**
 * 定位项目根（T423）：只认配置，绝不逐级向上搜索 `ledger/roster.md`。
 *
 * 解析顺序：
 *   ① 显式 `--project-root`（或 `CODINGHUB_PROJECT_ROOT`）：目录本身必须有 ledger/roster.md；
 *   ② 部署脚本所在 `scripts/` 的上一级，且该目录 realpath 后与注册表某条 `dir` 完全相等；
 *   ③ 仅当 opts.allowCwdMatchRegistry === true（mail.mjs）：cwd 本身与注册表某条 `dir` 完全相等。
 * 均不满足返回 null。注册表路径可用 CODINGHUB_PROJECTS_FILE / MULTI_CLI_PROJECTS_FILE 覆盖。
 */
export function findProjectRoot(explicitDir, opts = {}) {
  const explicit = typeof explicitDir === 'string' && explicitDir.trim() !== ''
    ? resolve(explicitDir)
    : null;

  // ①-a 显式根。排除遗留脚本传自身 scripts/ 目录的旧用法（视为未显式指定）。
  if (explicit && explicit !== ROSTER_SCRIPT_DIR) {
    return hasRoster(explicit) ? explicit : null;
  }

  // ①-b CODINGHUB_PROJECT_ROOT（显式调用时忽略；同样不向上爬）。
  if (!explicit) {
    const env = opts.env ?? process.env;
    const envRoot = String(env?.CODINGHUB_PROJECT_ROOT ?? '').trim();
    if (envRoot) {
      const envAbs = resolve(envRoot);
      // 测试态：subcli 写任务不得意外继承宿主 CODINGHUB_PROJECT_ROOT 命中真实项目；
      // 忽略后继续按注册表/显式参数解析，隔离注册表的测试行为保持不变。
      if (!(isTestMode(env) && isRealRegisteredRoot(envAbs, env))) {
        return hasRoster(envAbs) ? envAbs : null;
      }
    }
  }

  const registryPath = opts.registryPath;

  // ② 部署脚本所在 scripts/ 的上一级必须与注册表 dir（realpath 后）完全相等。
  const scriptDir = opts.scriptDir ? resolve(opts.scriptDir) : ROSTER_SCRIPT_DIR;
  if (basename(scriptDir) === 'scripts') {
    const parent = dirname(scriptDir);
    if (hasRoster(parent) && isRegisteredDir(parent, registryPath)) return parent;
  }

  // ③ 仅 mail.mjs：cwd 本身（不 startsWith、不上溯）与注册表 dir 完全相等。
  if (opts.allowCwdMatchRegistry === true) {
    const cwdDir = resolve(opts.cwd || process.cwd());
    if (hasRoster(cwdDir) && isRegisteredDir(cwdDir, registryPath)) return cwdDir;
  }

  return null;
}

/** 逐行剥离 HTML 注释（<!-- ... -->，支持单行与多行），保留行数与非注释片段。 */
function stripHtmlCommentsByLine(text) {
  const rawLines = String(text ?? '').split(/\r?\n/);
  const effectiveLines = [];
  let inComment = false;
  for (const line of rawLines) {
    let idx = 0;
    let eff = '';
    while (idx < line.length) {
      if (inComment) {
        const end = line.indexOf('-->', idx);
        if (end === -1) {
          idx = line.length;
          break;
        }
        inComment = false;
        idx = end + 3;
      } else {
        const start = line.indexOf('<!--', idx);
        if (start === -1) {
          eff += line.slice(idx);
          break;
        }
        eff += line.slice(idx, start);
        inComment = true;
        idx = start + 4;
      }
    }
    effectiveLines.push(eff);
  }
  return { rawLines, effectiveLines };
}

/** 章节标题归一（`## 席位环境` ⇒ 'seat_env'；其余保持既有分类）。 */
export function detectHeadingSection(headingText) {
  const h = String(headingText ?? '').trim();
  if (/^成员(?:\s|$|（|\()/.test(h)) return 'members';
  if (/^subcli(?:\s|$|（|\()/i.test(h)) return 'subcli';
  if (/^席位环境(?:\s|$|（|\()/.test(h)) return 'seat_env';
  if (/角色定义/.test(h)) return 'roleDefs';
  if (/^模式(?:\s|$|（|\()/.test(h)) return 'mode';
  return 'other';
}

function classifySection(headingText) {
  return detectHeadingSection(headingText);
}

function splitPipeCells(trimmedLine) {
  return trimmedLine.replace(/^\|/, '').replace(/\|$/, '').split('|').map((c) => c.trim());
}

function isSeparatorRow(cells) {
  return cells.length > 0 && cells.some((c) => /^-+$/.test(c)) && cells.every((c) => /^-+$/.test(c) || c === '');
}

function buildMemberColMap(headerCells) {
  const find = (...names) => headerCells.findIndex((c) => names.includes(c));
  const map = {
    name: find('名字'),
    position: find('职位'),
    engine: find('引擎'),
    hcTerm: find('hc终端', 'hc 终端'),
    nativeId: find('原生会话id', '原生会话 id', '会话地址'),
    home: find('主目录'),
    space: find('space'),
    status: find('状态'),
    note: find('备注'),
  };
  map.noteIsLast = map.note >= 0 && map.note === headerCells.length - 1;
  return map;
}

function buildSeatEnvColMap(headerCells) {
  const find = (...names) => headerCells.findIndex((c) => names.includes(c));
  return {
    name: find('名字'),
    engine: find('引擎'),
    nativeId: find('原生会话id', '原生会话 id'),
    accountHome: find('账号目录', '账号主目录'),
    instanceDir: find('实例目录'),
  };
}

function buildSubcliColMap(headerCells) {
  const lower = headerCells.map((c) => c.toLowerCase());
  const find = (...names) => headerCells.findIndex((c) => names.includes(c));
  const map = {
    name: find('名字'),
    parentName: find('父级名字'),
    parentTerm: find('父级终端'),
    cli: lower.indexOf('cli'),
    model: find('模型'),
    effort: find('思考'),
    status: find('状态'),
    note: find('备注'),
  };
  map.noteIsLast = map.note >= 0 && map.note === headerCells.length - 1;
  return map;
}

export function parseWorktreeSeedText(raw) {
  const s = String(raw ?? '').trim();
  if (!s || s === '—' || s === '-') return [];
  const seeds = [];
  for (const part of s.split('·')) {
    const item = part.trim();
    if (!item) continue;
    const m = /^(link|copy)\s+(.+)$/i.exec(item);
    if (m) {
      const path = m[2].trim();
      if (path) seeds.push({ mode: m[1].toLowerCase(), path });
    }
  }
  return seeds;
}

/** 辅助函数：自动扫描 repoDir 下深度 ≤ maxDepth 的 node_modules（不含嵌套），返回 [{ mode: 'link', path }]。 */
export function scanDefaultWorktreeSeeds(repoDir, maxDepth = 3) {
  const out = [];
  if (!repoDir || !existsSync(repoDir)) return out;
  const visit = (absDir, relPrefix, depth) => {
    if (depth >= maxDepth) return;
    let entries;
    try {
      entries = readdirSync(absDir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const ent of entries) {
      if (!ent.isDirectory() || ent.isSymbolicLink()) continue;
      if (ent.name === '.git') continue;
      const rel = relPrefix ? `${relPrefix}/${ent.name}` : ent.name;
      if (ent.name === 'node_modules') {
        out.push({ mode: 'link', path: rel });
        continue; // 不含嵌套 node_modules
      }
      if (depth + 1 < maxDepth) {
        visit(join(absDir, ent.name), rel, depth + 1);
      }
    }
  };
  visit(repoDir, '', 0);
  return out.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
}

function parseLegacyMemberRow(rawLine, rawCells, opts) {
  // 维持与原 roster.mjs / render.mjs 逐分支兼容的行为
  const { includeHuman, requireEngine, stripParens } = opts;
  const cellsWithEdge = rawLine.split('|').map((c) => c.trim());
  if (stripParens) {
    if (rawCells.length < 5) return null;
    const [role, engine, c3, c4, c5, c6, c7, ...rest] = rawCells;
    if (role === '职位' || /^-+$/.test(role) || !role || role === 'human') return null;
    if (requireEngine && !hasEngine(engine)) return null;
    let hcTerm, nativeId, home, space, status, note;
    if (rawCells.length >= 8) {
      [hcTerm, nativeId, home, space, status] = [c3, c4, c5, c6, c7];
      note = rest.join(' | ');
    } else if (rawCells.length >= 7) {
      [hcTerm, nativeId, home, status] = [c3, c4, c5, c6];
      note = rest.join(' | ') || c7 || '';
      space = null;
    } else if (rawCells.length >= 6) {
      [hcTerm, nativeId, status] = [c3, c4, c5];
      note = rest.join(' | ') || c6 || '';
      home = null;
      space = null;
    } else {
      [nativeId, status] = [c3, c4];
      note = rest.join(' | ') || c5 || '';
      hcTerm = '—';
      home = null;
      space = null;
    }
    return {
      role,
      name: role,
      position: role,
      engine,
      hcTerm: String(hcTerm).replace(/（.*）/, '').trim() || '—',
      nativeId: String(nativeId).replace(/（.*）/, '').trim() || '—',
      home: String(home || '').replace(/（.*）/, '').trim() || null,
      space: String(space || '').replace(/（.*）/, '').trim() || null,
      status,
      note,
    };
  }

  if (cellsWithEdge.length < 6) return null;
  let [role, engine, hcTerm, nativeId, c5, c6, c7, ...rest] = cellsWithEdge.slice(1, -1);
  if (!role || role === '职位' || /^-+$/.test(role) || role === 'human') {
    if (role === 'human' && includeHuman) {
      return {
        role,
        name: 'human',
        position: 'human',
        engine: null,
        hcTerm: null,
        nativeId: null,
        home: null,
        space: null,
        status: null,
        note: rest.join(' | '),
      };
    }
    return null;
  }
  if (requireEngine && !hasEngine(engine)) return null;
  let home, space, status, note;
  if (cellsWithEdge.length >= 10) {
    [home, space, status] = [c5, c6, c7];
    note = rest.join(' | ');
  } else if (cellsWithEdge.length >= 9) {
    [home, status] = [c5, c6];
    note = rest.join(' | ') || c7 || '';
    space = null;
  } else if (cellsWithEdge.length >= 8) {
    [status] = [c5];
    note = rest.join(' | ') || c6 || '';
    home = null;
    space = null;
  } else {
    [nativeId, status, note] = [hcTerm, nativeId, c5 || ''];
    hcTerm = '—';
    home = null;
    space = null;
  }
  return { role, name: role, position: role, engine, hcTerm, nativeId, home, space, status, note };
}

/**
 * 共享纯解析内核（供 roster.mjs::parseRoster 与 render.mjs::parseRosterText 共用）。
 * 按章节（`## 成员` / `## subcli` / `## 角色定义`）与表头列名解析；
 * 无 `## 成员` 标题的老文件保持向后兼容。
 */
export function parseRosterContent(text, opts = {}) {
  const {
    includeHuman = true,
    requireEngine = false,
    defaultMode = 'S',
    stripParens = false,
    includeRoleDefs = false,
  } = opts;
  const homeDir = opts.homeDir || homedir();
  const src = String(text ?? '');
  const { effectiveLines } = stripHtmlCommentsByLine(src);
  const nonCommentText = effectiveLines.join('\n');

  const mode = /^mode:\s*([SM])\s*$/m.exec(nonCommentText)?.[1] ?? defaultMode;
  const faRaw = /^full_access:\s*(true|false)\s*$/m.exec(nonCommentText)?.[1];
  const fullAccess = faRaw ? faRaw === 'true' : true;

  const hasMembersHeading = effectiveLines.some((l) => /^##\s+成员(?:\s|$|（|\()/.test(l.trim()));

  const members = [];
  const roleDefs = [];
  const subclis = [];
  const seatEnvs = [];
  const subcliConfig = defaultSubcliConfig();
  let rateLimitWaitConfigured = false;

  let section = 'top';
  let curDef = null;
  let memberHeader = null; // { isLegacyPosHeader, colMap }
  let subcliColMap = null;
  let seatEnvColMap = null;

  for (const eff of effectiveLines) {
    const trimmed = eff.trim();
    if (!trimmed) continue;

    const h2 = /^##\s+(.+?)\s*$/.exec(trimmed);
    if (h2) {
      section = classifySection(h2[1]);
      if (section === 'members') memberHeader = null;
      if (section === 'subcli') subcliColMap = null;
      if (section === 'seat_env') seatEnvColMap = null;
      continue;
    }

    if (section === 'seat_env') {
      if (!trimmed.startsWith('|')) continue;
      const cells = splitPipeCells(trimmed);
      if (isSeparatorRow(cells)) continue;
      if (!seatEnvColMap) {
        if (cells.includes('名字') || cells.includes('引擎')) seatEnvColMap = buildSeatEnvColMap(cells);
        continue;
      }
      const pick = (idx) => (idx >= 0 ? String(cells[idx] ?? '').trim() : '');
      const name = pick(seatEnvColMap.name);
      if (!name || name === '名字' || /^-+$/.test(name)) continue;
      const engine = pick(seatEnvColMap.engine) || '—';
      const nativeId = pick(seatEnvColMap.nativeId) || '—';
      seatEnvs.push({
        name,
        engine,
        nativeId,
        accountHome: expandTilde(pick(seatEnvColMap.accountHome), homeDir),
        instanceDir: expandTilde(pick(seatEnvColMap.instanceDir), homeDir),
      });
      continue;
    }

    if (section === 'roleDefs') {
      if (!includeRoleDefs) continue;
      const h3 = /^###\s+(.+?)\s*$/.exec(trimmed);
      if (h3) {
        if (curDef) roleDefs.push(curDef);
        curDef = { role: h3[1].trim(), model: '', write: [] };
        continue;
      }
      const mm = /^-\s+model:\s*(.*)$/.exec(trimmed);
      if (mm && curDef) curDef.model = mm[1].trim();
      const ww = /^-\s+write:\s*(.*)$/.exec(trimmed);
      if (ww && curDef) curDef.write = ww[1].split('·').map((s) => s.trim()).filter(Boolean);
      continue;
    }

    if (section === 'subcli') {
      const mRun = /^max_running:\s*(\d+)\s*$/i.exec(trimmed);
      if (mRun) {
        const v = Number(mRun[1]);
        if (Number.isInteger(v) && v > 0) subcliConfig.maxRunning = v;
        continue;
      }
      const mTime = /^timeout_minutes:\s*(\d+)\s*$/i.exec(trimmed);
      if (mTime) {
        const v = Number(mTime[1]);
        if (Number.isInteger(v) && v > 0) subcliConfig.timeoutMinutes = v;
        continue;
      }
      const mStall = /^stall_minutes:\s*(\d+)\s*$/i.exec(trimmed);
      if (mStall) {
        const v = Number(mStall[1]);
        if (Number.isInteger(v) && v > 0) subcliConfig.stallMinutes = v;
        continue;
      }
      const mAtt = /^max_attempts:\s*(\d+)\s*$/i.exec(trimmed);
      if (mAtt) {
        const v = Number(mAtt[1]);
        if (Number.isInteger(v) && v > 0) subcliConfig.maxAttempts = v;
        continue;
      }
      const mRateLimitWait = /^rate_limit_wait_seconds:\s*(\d+)\s*$/i.exec(trimmed);
      if (mRateLimitWait) {
        const v = Number(mRateLimitWait[1]);
        if (Number.isInteger(v) && v > 0) {
          subcliConfig.rateLimitWaitSeconds = v;
          rateLimitWaitConfigured = true;
        }
        continue;
      }
      const mWrite = /^max_write:\s*(\d+)\s*$/i.exec(trimmed);
      if (mWrite) {
        const v = Number(mWrite[1]);
        if (Number.isInteger(v) && v > 0) subcliConfig.maxWrite = v;
        continue;
      }
      const mGc = /^gc_days:\s*(\d+)\s*$/i.exec(trimmed);
      if (mGc) {
        const v = Number(mGc[1]);
        if (Number.isInteger(v) && v > 0) subcliConfig.gcDays = v;
        continue;
      }
      const mSeed = /^worktree_seed:\s*(.*)$/i.exec(trimmed);
      if (mSeed) {
        subcliConfig.worktreeSeed = parseWorktreeSeedText(mSeed[1]);
        continue;
      }
      const mSetup = /^worktree_setup:\s*(.*)$/i.exec(trimmed);
      if (mSetup) {
        const val = mSetup[1].trim();
        if (val && val !== '—' && val !== '-') subcliConfig.worktreeSetup = val;
        continue;
      }
      const mTeardown = /^worktree_teardown:\s*(.*)$/i.exec(trimmed);
      if (mTeardown) {
        const val = mTeardown[1].trim();
        if (val && val !== '—' && val !== '-') subcliConfig.worktreeTeardown = val;
        continue;
      }
      // Stage 134 S1a（C535）：仅显式写了合法 `backend:` 才挂载 subcliConfig.backend
      // （沿用 rateLimitWaitConfigured 模式，不污染未配置时的对象键形状）；非法值忽略。
      const mBackend = /^backend:\s*(\S+)\s*$/i.exec(trimmed);
      if (mBackend) {
        const v = mBackend[1].trim().toLowerCase();
        if (v === 'herdr' || v === 'tmux') subcliConfig.backend = v;
        continue;
      }

      if (!trimmed.startsWith('|')) continue;
      const cells = splitPipeCells(trimmed);
      if (isSeparatorRow(cells)) continue;
      if (!subcliColMap) {
        if (cells.includes('名字') || cells.includes('父级名字') || cells.some((c) => c.toLowerCase() === 'cli')) {
          subcliColMap = buildSubcliColMap(cells);
          continue;
        }
        continue;
      }
      const name = subcliColMap.name >= 0 ? (cells[subcliColMap.name] ?? '') : '';
      if (!name || name === '名字' || /^-+$/.test(name)) continue;
      const parentName = subcliColMap.parentName >= 0 ? (cells[subcliColMap.parentName] ?? '') : '';
      const parentTerm = subcliColMap.parentTerm >= 0 ? (cells[subcliColMap.parentTerm] ?? '') : '';
      const cli = subcliColMap.cli >= 0 ? (cells[subcliColMap.cli] ?? '') : '';
      const model = subcliColMap.model >= 0 ? (cells[subcliColMap.model] ?? '') : '';
      const rawEffort = subcliColMap.effort >= 0 ? (cells[subcliColMap.effort] ?? '') : '';
      const effort = rawEffort === '—' ? '' : rawEffort;
      const status = subcliColMap.status >= 0 ? (cells[subcliColMap.status] ?? '') : '';
      const note = subcliColMap.note >= 0
        ? (subcliColMap.noteIsLast ? cells.slice(subcliColMap.note).join(' | ') : (cells[subcliColMap.note] ?? ''))
        : '';
      subclis.push({ name, parentName, parentTerm, cli, model, effort, status, note });
      continue;
    }

    // 成员表：若文档存在 `## 成员`，仅读取该章节；老文档无 `## 成员` 时允许顶层/## 模式区域内读取
    const allowMemberTable = hasMembersHeading ? section === 'members' : (section === 'top' || section === 'mode');
    if (!allowMemberTable) continue;
    if (!trimmed.startsWith('|')) continue;

    const rawCells = splitPipeCells(trimmed);
    if (isSeparatorRow(rawCells)) continue;

    if (!memberHeader) {
      const isHeader =
        rawCells[0] === '名字' ||
        rawCells[0] === '职位' ||
        (rawCells.includes('名字') && rawCells.includes('引擎')) ||
        (rawCells.includes('职位') && rawCells.includes('引擎'));
      if (isHeader) {
        const isLegacyPosHeader = rawCells[0] === '职位' && !rawCells.includes('名字') && rawCells[1] === '引擎';
        memberHeader = { isLegacyPosHeader, colMap: buildMemberColMap(rawCells) };
        continue;
      }
    }

    if (!memberHeader || memberHeader.isLegacyPosHeader) {
      const parsed = parseLegacyMemberRow(trimmed, rawCells, { includeHuman, requireEngine, stripParens });
      if (parsed) members.push(parsed);
      continue;
    }

    const colMap = memberHeader.colMap;
    const name = colMap.name >= 0
      ? (rawCells[colMap.name] ?? '')
      : (colMap.position >= 0 ? (rawCells[colMap.position] ?? '') : '');
    const position = colMap.position >= 0 ? (rawCells[colMap.position] ?? name) : name;
    if (!name || name === '名字' || name === '职位' || /^-+$/.test(name)) continue;

    if (name === 'human') {
      if (includeHuman) {
        const note = colMap.note >= 0
          ? (colMap.noteIsLast ? rawCells.slice(colMap.note).join(' | ') : (rawCells[colMap.note] ?? ''))
          : '';
        members.push({
          role: 'human',
          name: 'human',
          position: position || 'human',
          engine: null,
          hcTerm: null,
          nativeId: null,
          home: null,
          space: null,
          status: null,
          note,
        });
      }
      continue;
    }

    const engine = colMap.engine >= 0 ? (rawCells[colMap.engine] ?? '') : '';
    if (requireEngine && !hasEngine(engine)) continue;

    let hcTerm = colMap.hcTerm >= 0 ? (rawCells[colMap.hcTerm] ?? '—') : '—';
    let nativeId = colMap.nativeId >= 0 ? (rawCells[colMap.nativeId] ?? '—') : '—';
    let home = colMap.home >= 0 ? (rawCells[colMap.home] ?? null) : null;
    let space = colMap.space >= 0 ? (rawCells[colMap.space] ?? null) : null;
    const status = colMap.status >= 0 ? (rawCells[colMap.status] ?? '') : '';
    const note = colMap.note >= 0
      ? (colMap.noteIsLast ? rawCells.slice(colMap.note).join(' | ') : (rawCells[colMap.note] ?? ''))
      : '';

    if (stripParens) {
      hcTerm = String(hcTerm).replace(/（.*）/, '').trim() || '—';
      nativeId = String(nativeId).replace(/（.*）/, '').trim() || '—';
      home = String(home || '').replace(/（.*）/, '').trim() || null;
      space = String(space || '').replace(/（.*）/, '').trim() || null;
    }

    members.push({
      role: name,
      name,
      position,
      engine,
      hcTerm,
      nativeId,
      home,
      space,
      status,
      note,
    });
  }

  if (curDef) roleDefs.push(curDef);

  // 未配置该可选行的旧 roster：解析结果保持旧字段形状（运行期缺省由
  // defaultSubcliConfig()/resolveRateLimitWaitMs 回退到 180 秒）。
  if (!rateLimitWaitConfigured) delete subcliConfig.rateLimitWaitSeconds;

  return {
    mode,
    fullAccess,
    members,
    ...(includeRoleDefs ? { roleDefs } : {}),
    subcliConfig,
    subclis,
    seatEnvs,
  };
}

export function parseRoster(root, opts = {}) {
  const defaultMode = opts?.defaultMode === 'M' ? 'M' : 'S';
  const text = readFileSync(join(root, 'ledger', 'roster.md'), 'utf8');
  return parseRosterContent(text, {
    includeHuman: true,
    requireEngine: false,
    defaultMode,
    stripParens: false,
    includeRoleDefs: false,
  });
}

/** 检查成员是否被标记为暂停监控（roster 状态列含 ⏸/pause/hold，或存在 work/status/<role>.hold / work/runtime/<role>.hold）。 */
export function isMemberPaused(root, member) {
  if (!member) return false;
  if (/⏸|pause|hold/i.test(String(member.status ?? ''))) return true;
  if (root && member.role) {
    if (existsSync(join(root, 'work', 'status', `${member.role}.hold`))) return true;
    if (existsSync(join(root, 'work', 'runtime', `${member.role}.hold`))) return true;
  }
  return false;
}

// ---------- I-235：契约结案与多 supervisor 归属判定（watchdog 与 server.mjs 同源） ----------
/** 剥离 HTML 注释与 contract 模板头注（模板 blockquote 中的「supervisor 只读」提示），避免泛指词误判席位。 */
function stripContractNoise(text) {
  return String(text ?? '')
    .replace(/<!--[\s\S]*?-->/g, '')
    .replace(/^[ \t]*>[ \t]*S=agent[^\n]*$/gm, '')
    // 新版统一合同头注「> 仅 `leader` 写（…）」：同样整行剔除，防止「`supervisor` 只读」误触发 I-235 单轨判别。
    .replace(/^[ \t]*>[ \t]*(?:仅\s*)?`?leader`?\s*写[^\n]*$/gm, '');
}

/** 纯待办占位行（（待）/待验收。/（待阶段 NNN 交付后由 leader 填写）/TBD/N/A/— 等）——不算终验定稿。 */
const CONTRACT_PLACEHOLDER_LINE_RE = /^(?:[-*+>]\s*)?[（(]?\s*(?:待(?:填|填写|补|补充|定|验收|结论|完成|确认)?|待[^\n。]*?(?:填写|补充|验收|确认)|todo|tbd|n\/a|暂无|无|—+|–|-+|\.{3,}|\/)\s*[）)]?\s*[。.]?$/i;
/** 行尾内联占位值（`- **终验结果**：待验收`）——剥掉后只剩标签同样不算定稿。 */
const CONTRACT_PLACEHOLDER_VALUE_SRC = '(?:待验收|待填写|待补充|待确认|待结论|待完成|待填|待补|待定|待|tbd|todo|n\\/a|暂无|—+|–|-+)\\s*[。.]?\\s*$';
const CONTRACT_TRAILING_PLACEHOLDER_RE = new RegExp(`(?:[:：|]\\s*)?${CONTRACT_PLACEHOLDER_VALUE_SRC}`, 'i');
const CONTRACT_LABEL_PLACEHOLDER_RE = new RegExp(`[:：]\\s*${CONTRACT_PLACEHOLDER_VALUE_SRC}`, 'i');

function acceptanceSectionBody(text) {
  const m = /^(#{2,6})[ \t]*[^\n]*验收结论[^\n]*$/m.exec(text);
  if (!m) return null;
  const level = m[1].length;
  const out = [];
  for (const line of text.slice(m.index + m[0].length).split('\n')) {
    const h = /^(#{1,6})[ \t]+\S/.exec(line);
    if (h && h[1].length <= level) break;
    out.push(line);
  }
  return out.join('\n');
}

/**
 * I-235：contract.md 是否已给出实质终验结论（看门狗与 server.mjs 消警共用同一口径）。
 * 无「## 验收结论」（含「## 四、验收结论」/`## .*验收结论`）节、正文为空或仅剩待办占位 ⇒ false；
 * 存在非占位正文（通过/放行/结案/打回/已归档/✅ 等）⇒ true。
 */
export function isContractClosed(conPath) {
  let raw = '';
  try { raw = readFileSync(conPath, 'utf8'); } catch { return false; }
  const body = acceptanceSectionBody(stripContractNoise(raw));
  if (body == null) return false;
  const lines = body.split('\n').map((l) => l.trim()).filter((l) => l && !CONTRACT_PLACEHOLDER_LINE_RE.test(l));
  const kept = [];
  for (const line of lines) {
    if (CONTRACT_LABEL_PLACEHOLDER_RE.test(line)) continue; // 标签 + 占位值（`- **终验结果**：待验收`）不算定稿
    const stripped = line.replace(CONTRACT_TRAILING_PLACEHOLDER_RE, '').trim();
    if (!stripped) continue;
    if (CONTRACT_PLACEHOLDER_LINE_RE.test(stripped)) continue;
    if (/[:：]\s*$/.test(stripped)) continue; // 只剩标签（占位值已被剥掉）
    kept.push(stripped);
  }
  return kept.join('\n').replace(/[*_`>#|~\[\]()（）【】「」]/g, '').replace(/[\s:：,，。；;、.!！?？=+…·-]/g, '').length > 0;
}

const SUPERVISOR_GENERIC_PREFIX_RE = /(?:多|各|每|所有|全部|多个|两位|两个|若干|任意|任一|众|双)\s*$/;
const SUPERVISOR_GENERIC_SUFFIX_RE = /^\s*(?:测试|模式|并行|角色|职位|个数|数量|名单|列表|汇总|总览|协作)/;

function escapeRegExp(s) {
  return String(s).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

/** 全文是否显式指名某 supervisor 席位：`execution-<name>.md`/`submission-<name>.md`、词边界名字；
 *  首位 supervisor 另认 `execution.md`/`submission.md`。泛指词（「多 supervisor 测试」）不算指名。 */
function mentionsSupervisorSeat(text, name, primary) {
  const esc = escapeRegExp(name);
  if (new RegExp(`(?:execution|submission)-${esc}\\.md(?![A-Za-z0-9_-])`, 'i').test(text)) return true;
  if (primary && /(?:^|[^A-Za-z0-9_-])(?:execution|submission)\.md(?![A-Za-z0-9_-])/i.test(text)) return true;
  const wordRe = new RegExp(`(?<![A-Za-z0-9_-])${esc}(?![A-Za-z0-9_-])`, 'gi');
  for (const m of text.matchAll(wordRe)) {
    const before = text.slice(Math.max(0, m.index - 8), m.index);
    const after = text.slice(m.index + m[0].length, m.index + m[0].length + 8);
    if (name === 'supervisor' && SUPERVISOR_GENERIC_PREFIX_RE.test(before)) continue;
    if (name === 'supervisor' && SUPERVISOR_GENERIC_SUFFIX_RE.test(after)) continue;
    return true;
  }
  return false;
}

/**
 * I-235：契约是否分配给了本席 supervisor。
 * 单 supervisor 项目（supervisorNames.length <= 1）恒 true（零变化）；多 supervisor 时：
 * 本席被显式提及 ⇒ true；本席未提及但仅其他席位被显式提及（单轨阶段）⇒ false；
 * 全文未指名任何具体 supervisor（通用契约）⇒ true。读文件失败保守 true（不跳过提醒）。
 */
export function isContractAssignedToSupervisor(conPath, role, supervisorNames = []) {
  const names = (Array.isArray(supervisorNames) ? supervisorNames : [])
    .map((n) => String(n ?? '').trim())
    .filter(Boolean);
  if (names.length <= 1) return true;
  let text = '';
  try { text = readFileSync(conPath, 'utf8'); } catch { return true; }
  const body = stripContractNoise(text);
  const primary = names[0];
  if (mentionsSupervisorSeat(body, role, role === primary)) return true;
  const otherMentioned = names.some((n) => n !== role && mentionsSupervisorSeat(body, n, n === primary));
  return !otherMentioned;
}

// ---------- subcli 校验（S1 / S5 / S6 共用） ----------

function resolveEngineSubcliCap(engineId, opts = {}) {
  const id = String(engineId ?? '').trim();
  if (!id) return null;
  const custom = opts.engines?.[id] ?? null;
  const spec = custom ?? getEngineSpec(id);
  if (spec && spec.subcli && typeof spec.subcli === 'object') {
    return spec.subcli;
  }
  if (!spec && !custom) return null;
  // fallback-only：注册表条目缺 [engine.subcli] 时的最后兜底（正常路径不会走到这里）。
  return {
    canSpawn: DEFAULT_CAN_SPAWN_ENGINES.has(id),
    canBeSubcli: DEFAULT_CAN_BE_SUBCLI_ENGINES.has(id),
    efforts: DEFAULT_SUBCLI_EFFORTS[id] ?? null,
  };
}

function resolveAllowedEfforts(cli, model, cap, capabilities) {
  if (capabilities) {
    let agentEntry = null;
    if (Array.isArray(capabilities.agents)) {
      agentEntry = capabilities.agents.find((a) => a && (a.id === cli || a.engine === cli)) ?? null;
    } else if (capabilities[cli] && typeof capabilities[cli] === 'object') {
      agentEntry = capabilities[cli];
    }
    if (agentEntry) {
      if (Array.isArray(agentEntry.models)) {
        const modEntry = agentEntry.models.find((m) => m && m.id === model);
        if (modEntry && Array.isArray(modEntry.efforts)) return modEntry.efforts;
      }
      if (Array.isArray(agentEntry.efforts)) return agentEntry.efforts;
    }
  }
  return Array.isArray(cap?.efforts) ? cap.efforts : null;
}

export function isValidSubcliName(name) {
  if (typeof name !== 'string') return false;
  if (!SUBCLI_NAME_RE.test(name)) return false;
  return !SUBCLI_RESERVED_NAMES.has(name);
}

/**
 * 校验 `## subcli` 行数组（供面板保存与 subcli 运行期共用）。
 * 返回 `{ ok: true, errors: [] }` 或 `{ ok: false, error, errors }`；
 * 088 S13（D7 / C159(d)）：额外返回 `rows: [{ index, row, ok, errors }]` 供调用方只取被选中行的结果
 * （I-194：表内一行不合法不应挡住其它行派发）。`ok` / `error` / `errors` 三字段语义保持不变。
 */
export function validateSubcliRows(members, subclis, opts = {}) {
  const errors = [];
  if (!Array.isArray(subclis)) {
    return { ok: false, error: 'subcli 列表必须为数组', errors: ['subcli 列表必须为数组'], rows: [] };
  }
  const memberByName = new Map();
  for (const m of members || []) {
    const mName = String(m?.name || m?.role || '').trim();
    if (mName) memberByName.set(mName, m);
  }

  const seenNames = new Set();
  const rows = [];
  const pushRow = (index, row, rowErrors) => {
    rows.push({ index, row: row ?? null, ok: rowErrors.length === 0, errors: rowErrors });
    if (rowErrors.length > 0) errors.push(...rowErrors);
  };
  for (let i = 0; i < subclis.length; i++) {
    const row = subclis[i];
    const label = `subcli[${i}]`;
    const rowErrors = [];
    if (!row || typeof row !== 'object') {
      rowErrors.push(`${label}: 条目必须为对象`);
      pushRow(i, row, rowErrors);
      continue;
    }
    for (const k of ['name', 'parentName', 'parentTerm', 'cli', 'model', 'effort', 'status', 'note']) {
      if (row[k] === undefined || row[k] === null) continue;
      const v = String(row[k]);
      if (/[|\r\n]/.test(v)) {
        rowErrors.push(`${label}.${k}: 禁止包含 | 或换行符`);
      }
    }

    const name = typeof row.name === 'string' ? row.name.trim() : '';
    if (!SUBCLI_NAME_RE.test(name)) {
      rowErrors.push(`${label}: 名字 "${name}" 不符合 ^[a-z][a-z0-9_-]{0,31}$`);
    } else if (SUBCLI_RESERVED_NAMES.has(name)) {
      rowErrors.push(`${label}: 名字 "${name}" 为保留名`);
    } else if (memberByName.has(name)) {
      rowErrors.push(`${label}: 名字 "${name}" 与成员重名`);
    } else if (seenNames.has(name)) {
      rowErrors.push(`${label}: 名字 "${name}" 在 subcli 表内重复`);
    } else {
      seenNames.add(name);
    }

    const parentName = typeof row.parentName === 'string' ? row.parentName.trim() : '';
    const parent = memberByName.get(parentName);
    if (!parent || parentName === 'human') {
      rowErrors.push(`${label}: 父级名字 "${parentName}" 不在成员表中`);
    } else {
      const parentCap = resolveEngineSubcliCap(parent.engine, opts);
      if (!parentCap?.canSpawn) {
        rowErrors.push(`${label}: 父级 "${parentName}" 的引擎 "${parent.engine}" 不允许派发 subcli（canSpawn=false）`);
      }
    }

    const cli = typeof row.cli === 'string' ? row.cli.trim() : '';
    const cliCap = resolveEngineSubcliCap(cli, opts);
    if (!cliCap?.canBeSubcli) {
      rowErrors.push(`${label}: CLI "${cli}" 不支持作为 subcli（canBeSubcli=false）`);
    }

    const model = typeof row.model === 'string' ? row.model.trim() : '';
    if (!model || /\s/.test(model) || model.includes('|')) {
      rowErrors.push(`${label}: 模型 "${model}" 非空且不得含空白或 |`);
    }

    const effort = row.effort === undefined || row.effort === null ? '' : String(row.effort).trim();
    if (effort !== '') {
      const allowedEfforts = resolveAllowedEfforts(cli, model, cliCap, opts.capabilities);
      if (Array.isArray(allowedEfforts) && !allowedEfforts.includes(effort)) {
        rowErrors.push(`${label}: 思考档位 "${effort}" 不在 ${cli} 允许档位内（${allowedEfforts.join(', ') || '无'}）`);
      }
    }

    pushRow(i, row, rowErrors);
  }

  return errors.length > 0
    ? { ok: false, error: errors[0], errors, rows }
    : { ok: true, errors: [], rows };
}

// ---------- 统一原子回写 ----------

const ENGINE_SAFE_RE = /^[A-Za-z][A-Za-z0-9._-]*$/;
const NATIVE_ID_SAFE_RE = /^[A-Za-z0-9._-]+$/;

/**
 * 统一原子回写 roster.md 指定成员字段，按表头定位（兼容 v3.4 8列与 v3.5 9列；严格跳过 HTML 注释块）。
 * 修改 hcTerm 时，同一次原子写入同步更新 `## subcli` 中 `父级名字 === name` 行的 `父级终端`。
 * 返回 `{ ok, matched, updatedSubcliRows, error? }`。
 */
export function updateRosterMember(root, name, patch, onLog = () => {}) {
  assertWritableRoot(root, 'roster.update');
  try {
    const targetName = String(name ?? '').trim();
    if (!targetName || targetName === 'human') {
      return { ok: false, matched: false, updatedSubcliRows: 0, error: `非法成员名: ${name}` };
    }
    if (!patch || typeof patch !== 'object') {
      return { ok: false, matched: false, updatedSubcliRows: 0, error: 'patch 必须为对象' };
    }

    const cleanPatch = {};
    for (const field of ['engine', 'hcTerm', 'nativeId', 'home', 'space', 'status', 'note']) {
      if (patch[field] === undefined) continue;
      const val = patch[field] === null ? '' : String(patch[field]);
      if (/[|\r\n]/.test(val)) {
        const msg = `字段 ${field} 禁止包含 | 或换行符（防列注入）`;
        onLog(`${targetName} roster 回写失败`, msg);
        return { ok: false, matched: false, updatedSubcliRows: 0, error: msg };
      }
      if (field === 'engine' && !ENGINE_SAFE_RE.test(val)) {
        const msg = `非法引擎（防列注入）：engine=${val}`;
        onLog(`${targetName} roster 回写失败`, msg);
        return { ok: false, matched: false, updatedSubcliRows: 0, error: msg };
      }
      if (field === 'nativeId' && !NATIVE_ID_SAFE_RE.test(val)) {
        const msg = `非法会话 id（防列注入）：id=${val.slice(0, 12)}`;
        onLog(`${targetName} roster 回写失败`, msg);
        return { ok: false, matched: false, updatedSubcliRows: 0, error: msg };
      }
      cleanPatch[field] = val;
    }

    const rp = join(root, 'ledger', 'roster.md');
    const rs = readFileSync(rp, 'utf8');
    const eol = rs.includes('\r\n') ? '\r\n' : '\n';
    const { rawLines, effectiveLines } = stripHtmlCommentsByLine(rs);
    const hasMembersHeading = effectiveLines.some((l) => /^##\s+成员(?:\s|$|（|\()/.test(l.trim()));

    let section = 'top';
    let memberColMap = null;
    let subcliColMap = null;
    let matched = false;
    let updatedSubcliRows = 0;

    const outLines = rawLines.map((line, idx) => {
      const eff = effectiveLines[idx];
      const trimmed = eff.trim();
      if (!trimmed) return line;

      const h2 = /^##\s+(.+?)\s*$/.exec(trimmed);
      if (h2) {
        section = classifySection(h2[1]);
        if (section === 'members') memberColMap = null;
        if (section === 'subcli') subcliColMap = null;
        return line;
      }

      if (section === 'subcli') {
        if (cleanPatch.hcTerm === undefined) return line;
        if (!trimmed.startsWith('|')) return line;
        const cells = splitPipeCells(trimmed);
        if (isSeparatorRow(cells)) return line;
        if (!subcliColMap) {
          if (cells.includes('名字') || cells.includes('父级名字')) {
            subcliColMap = buildSubcliColMap(cells);
          }
          return line;
        }
        if (subcliColMap.parentName < 0 || subcliColMap.parentTerm < 0) return line;
        if (cells[subcliColMap.parentName] !== targetName) return line;
        const parts = line.split('|');
        const partIdx = 1 + subcliColMap.parentTerm;
        if (partIdx < parts.length - 1) {
          parts[partIdx] = ` ${cleanPatch.hcTerm} `;
          updatedSubcliRows++;
          return parts.join('|');
        }
        return line;
      }

      const allowMemberTable = hasMembersHeading ? section === 'members' : (section === 'top' || section === 'mode');
      if (!allowMemberTable || !trimmed.startsWith('|')) return line;

      const cells = splitPipeCells(trimmed);
      if (isSeparatorRow(cells)) return line;
      if (!memberColMap) {
        if (
          cells[0] === '名字' ||
          cells[0] === '职位' ||
          (cells.includes('名字') && cells.includes('引擎')) ||
          (cells.includes('职位') && cells.includes('引擎'))
        ) {
          memberColMap = buildMemberColMap(cells);
        }
        return line;
      }

      if (matched) return line;
      const keyIdx = memberColMap.name >= 0 ? memberColMap.name : memberColMap.position;
      if (keyIdx < 0 || cells[keyIdx] !== targetName) return line;

      const parts = line.split('|');
      let touched = false;
      for (const [field, val] of Object.entries(cleanPatch)) {
        const colIdx = memberColMap[field];
        if (colIdx === undefined || colIdx < 0) continue;
        const partIdx = 1 + colIdx;
        if (partIdx < parts.length - 1) {
          parts[partIdx] = ` ${val} `;
          touched = true;
        }
      }
      if (!touched) return line;
      matched = true;
      return parts.join('|');
    });

    if (!matched) {
      onLog(`${targetName} roster 回写未命中`, `未找到非注释 ${targetName} 行`);
      return { ok: false, matched: false, updatedSubcliRows: 0, error: `未找到非注释 ${targetName} 行` };
    }

    const tmp = join(dirname(rp), `.roster.md.tmp-${process.pid}-${Date.now()}`);
    writeFileSync(tmp, outLines.join(eol), 'utf8');
    renameSync(tmp, rp);
    onLog(`${targetName} roster 回写`, Object.entries(cleanPatch).map(([k, v]) => `${k} → ${v}`).join('、'));
    return { ok: true, matched: true, updatedSubcliRows };
  } catch (e) {
    onLog(`${name} roster 回写失败`, e.message);
    return { ok: false, matched: false, updatedSubcliRows: 0, error: e.message };
  }
}

// ---------- `## 席位环境` 渲染与原子回写 ----------

function seatEnvCell(raw, fallback = '—') {
  const s = emptyPlaceholderToNull(raw);
  if (!s) return fallback;
  return s.replace(/[|\r\n]+/g, ' ').trim() || fallback;
}

/**
 * 渲染 `## 席位环境` 章节（5 列 Markdown 表格；空列表返回 ''）。
 * 路径列按 homeDir 缩写为 `~` 形式；空值写 `—`。`opts.eol` 可指定行尾（默认 \n）。
 */
export function renderSeatEnvSection(seatEnvs, opts = {}) {
  const list = Array.isArray(seatEnvs) ? seatEnvs.filter((s) => s && typeof s === 'object' && emptyPlaceholderToNull(s.name)) : [];
  if (list.length === 0) return '';
  const homeDir = opts.homeDir || homedir();
  const eol = opts.eol || '\n';
  const lines = [SEAT_ENV_HEADING, '', SEAT_ENV_TABLE_HEADER, SEAT_ENV_TABLE_SEP];
  for (const s of list) {
    lines.push(`| ${seatEnvCell(s.name)} | ${seatEnvCell(s.engine)} | ${seatEnvCell(s.nativeId)} | ${seatEnvCell(formatSeatEnvPath(s.accountHome, homeDir))} | ${seatEnvCell(formatSeatEnvPath(s.instanceDir, homeDir))} |`);
  }
  return `${lines.join(eol)}${eol}`;
}

/** 替换/追加/移除 `## 席位环境` 章节（HTML 注释内的同名标题不参与定位）。 */
function replaceSeatEnvSection(text, rendered, eol) {
  const { rawLines, effectiveLines } = stripHtmlCommentsByLine(text);
  const isHeading = (i) => /^##\s+席位环境(?:\s|$|（|\()/.test(String(effectiveLines[i] ?? '').trim());
  const isAnyH2 = (i) => /^##\s+/.test(String(effectiveLines[i] ?? '').trim());
  const start = rawLines.findIndex((_, i) => isHeading(i));
  let out;
  if (start >= 0) {
    let end = start + 1;
    while (end < rawLines.length && !isAnyH2(end)) end++;
    const before = rawLines.slice(0, start);
    const after = rawLines.slice(end);
    while (before.length && before[before.length - 1].trim() === '') before.pop();
    while (after.length && after[0].trim() === '') after.shift();
    const block = rendered ? rendered.replace(/\r?\n$/, '').split(/\r?\n/) : [];
    out = [...before];
    if (block.length > 0) {
      if (out.length > 0) out.push('');
      out.push(...block);
    }
    if (after.length > 0) {
      if (out.length > 0) out.push('');
      out.push(...after);
    }
  } else if (rendered) {
    out = rawLines.slice();
    while (out.length && out[out.length - 1].trim() === '') out.pop();
    if (out.length > 0) out.push('');
    out.push(...rendered.replace(/\r?\n$/, '').split(/\r?\n/));
  } else {
    return text;
  }
  while (out.length && out[out.length - 1].trim() === '') out.pop();
  return out.length > 0 ? `${out.join(eol)}${eol}` : '';
}

/**
 * 原子回写 `ledger/roster.md` 的 `## 席位环境` 章节。
 *
 * 记录边界：
 *   · 只保留仍在 `## 成员` 中的非 human 席位（成员被移出后残留行自动清理）；
 *   · 未出现在本次 `entries` 中的在职席位保留既有记录（死壳/关机不抹除）；
 *   · `entries` 显式提供新记录时覆盖：accountHome/instanceDir 均为空 ⇒ 删除该席位旧行（清跨引擎过时记录）；
 *   · 新文本与磁盘逐字节一致时零写盘。
 *
 * 返回 `{ ok, changed, count }`（count = 写后章节行数）。守卫命中时直接抛错（与 updateRosterMember 一致）。
 */
export function upsertRosterSeatEnv(root, entries, opts = {}) {
  assertWritableRoot(root, 'upsertRosterSeatEnv');
  try {
    const homeDir = opts.homeDir || homedir();
    const rp = join(root, 'ledger', 'roster.md');
    const before = readFileSync(rp, 'utf8');
    const eol = before.includes('\r\n') ? '\r\n' : '\n';
    const parsed = parseRosterContent(before, { includeHuman: true, homeDir });

    const active = new Map();
    for (const m of parsed.members) {
      const n = emptyPlaceholderToNull(m?.name ?? m?.role);
      if (!n || n === 'human' || active.has(n)) continue;
      active.set(n, m);
    }

    const existing = new Map();
    for (const s of parsed.seatEnvs) {
      const n = emptyPlaceholderToNull(s?.name);
      if (!n || !active.has(n) || existing.has(n)) continue;
      existing.set(n, {
        name: n,
        engine: emptyPlaceholderToNull(s.engine) ?? '—',
        nativeId: emptyPlaceholderToNull(s.nativeId) ?? '—',
        accountHome: emptyPlaceholderToNull(s.accountHome),
        instanceDir: emptyPlaceholderToNull(s.instanceDir),
      });
    }

    const incoming = new Map();
    for (const e of Array.isArray(entries) ? entries : []) {
      const n = emptyPlaceholderToNull(e?.name ?? e?.role);
      if (!n || !active.has(n)) continue;
      incoming.set(n, e);
    }

    const next = [];
    for (const [name, member] of active) {
      const prev = existing.get(name) ?? null;
      if (!incoming.has(name)) {
        if (prev) next.push(prev);
        continue;
      }
      const e = incoming.get(name) || {};
      const accountHome = expandTilde(e.accountHome, homeDir);
      const instanceDir = expandTilde(e.instanceDir, homeDir);
      if (!accountHome && !instanceDir) continue; // 显式清空：不写空行，旧记录一并移除
      next.push({
        name,
        engine: emptyPlaceholderToNull(e.engine) ?? emptyPlaceholderToNull(member.engine) ?? '—',
        nativeId: emptyPlaceholderToNull(e.nativeId) ?? emptyPlaceholderToNull(member.nativeId) ?? '—',
        accountHome,
        instanceDir,
      });
    }

    const rendered = renderSeatEnvSection(next, { homeDir, eol });
    const after = replaceSeatEnvSection(before, rendered, eol);
    const count = next.length;
    if (after === before) return { ok: true, changed: false, count };
    const tmp = join(dirname(rp), `.roster.md.tmp-${process.pid}-${Date.now()}`);
    writeFileSync(tmp, after, 'utf8');
    renameSync(tmp, rp);
    return { ok: true, changed: true, count };
  } catch (e) {
    return { ok: false, changed: false, count: 0, error: e?.message ?? String(e) };
  }
}

// ---------- 升级到 v3.5 ----------

/**
 * 将 v2 / v3.2 / v3.3 / v3.4 格式转换为 v3.5：
 *   - 成员表首列前插入 `名字` 列（`human` 填 `human`，其余填原职位值；HTML 注释内不改）；
 *   - 缺少 `## subcli` 章节时在文末补全参数行与空表头；
 *   - 已是 v3.5 且已有 `## subcli` 的文本完全幂等（逐字节不变）。
 */
export function upgradeRosterText(text) {
  const src = String(text ?? '');
  const eol = src.includes('\r\n') ? '\r\n' : '\n';
  const { rawLines, effectiveLines } = stripHtmlCommentsByLine(src);
  const hasMembersHeading = effectiveLines.some((l) => /^##\s+成员(?:\s|$|（|\()/.test(l.trim()));
  const hasSubcliHeading = effectiveLines.some((l) => /^##\s+subcli(?:\s|$|（|\()/i.test(l.trim()));

  let section = 'top';
  let tableMode = null; // null | 'already_v35' | 'upgrade_insert_name'
  let memberChanged = false;

  const outLines = rawLines.map((line, idx) => {
    const eff = effectiveLines[idx];
    const trimmed = eff.trim();
    if (!trimmed) return line;

    const h2 = /^##\s+(.+?)\s*$/.exec(trimmed);
    if (h2) {
      section = classifySection(h2[1]);
      if (section === 'members') tableMode = null;
      return line;
    }

    const allowMemberTable = hasMembersHeading ? section === 'members' : (section === 'top' || section === 'mode');
    if (!allowMemberTable || !trimmed.startsWith('|')) return line;

    const cells = splitPipeCells(trimmed);
    if (!tableMode) {
      if (cells.includes('名字')) {
        tableMode = 'already_v35';
        return line;
      }
      if (cells[0] === '职位' || (cells.includes('职位') && cells.includes('引擎'))) {
        tableMode = 'upgrade_insert_name';
        memberChanged = true;
        return line.replace(/^(\s*)\|/, '$1| 名字 |');
      }
      return line;
    }

    if (tableMode === 'already_v35') return line;

    if (isSeparatorRow(cells)) {
      memberChanged = true;
      return line.replace(/^(\s*)\|/, '$1|---|');
    }

    const posVal = cells[0] || '';
    if (!posVal) return line;
    const nameVal = posVal === 'human' ? 'human' : posVal;
    memberChanged = true;
    return line.replace(/^(\s*)\|/, `$1| ${nameVal} |`);
  });

  if (!memberChanged && hasSubcliHeading) {
    return src;
  }

  let body = outLines.join(eol);
  if (!hasSubcliHeading) {
    const subcliBlock = [
      '## subcli',
      '',
      'max_running: 4',
      'timeout_minutes: 60',
      'stall_minutes: 10',
      'max_attempts: 3',
      'max_write: 3',
      'gc_days: 3',
      'worktree_seed:',
      '',
      SUBCLI_TABLE_HEADER,
      SUBCLI_TABLE_SEP,
      '',
    ].join(eol);
    const trimmedBody = body.replace(/(?:\r?\n)+$/, '');
    body = trimmedBody ? `${trimmedBody}${eol}${eol}${subcliBlock}` : subcliBlock;
  }
  return body;
}

function nextArchiveBackupPath(archiveDir, dateStr) {
  const base = `${dateStr}-roster-before-v3.5`;
  const first = join(archiveDir, `${base}.md`);
  if (!existsSync(first)) return first;
  for (let seq = 2; ; seq++) {
    const cand = join(archiveDir, `${base}-${seq}.md`);
    if (!existsSync(cand)) return cand;
  }
}

function isCliEntry() {
  if (!process.argv[1]) return false;
  try {
    return realpathSync(process.argv[1]) === fileURLToPath(import.meta.url);
  } catch {
    return false;
  }
}

if (isCliEntry()) {
  const args = process.argv.slice(2);
  const cmd = args[0];
  if (cmd !== 'upgrade') {
    console.error('用法：node scripts/roster.mjs upgrade [--project-root <dir>] [--dry-run]');
    process.exit(2);
  }
  let root = null;
  let dryRun = false;
  for (let i = 1; i < args.length; i++) {
    if (args[i] === '--project-root') {
      if (i + 1 >= args.length) { console.error('--project-root 缺少路径'); process.exit(2); }
      root = args[++i];
    } else if (args[i] === '--dry-run') {
      dryRun = true;
    } else {
      console.error(`未知选项: ${args[i]}`);
      process.exit(2);
    }
  }
  root = findProjectRoot(root);
  if (!root || !existsSync(join(root, 'ledger', 'roster.md'))) {
    console.error('未找到项目根（ledger/roster.md）——请传 --project-root <dir>');
    process.exit(3);
  }
  assertWritableRoot(root, 'roster.upgrade');
  const rp = join(root, 'ledger', 'roster.md');
  const before = readFileSync(rp, 'utf8');
  const after = upgradeRosterText(before);
  if (before === after) {
    console.log('roster.md 已是 v3.5 格式且包含 ## subcli，无需升级。');
    process.exit(0);
  }
  if (dryRun) {
    console.log(`[dry-run] 计划升级 ${rp}（写入前将备份至 ledger/archive/YYYY-MM-DD-roster-before-v3.5.md）`);
    console.log('--- before');
    console.log('+++ after');
    const bLines = before.split(/\r?\n/);
    const aLines = after.split(/\r?\n/);
    const maxLen = Math.max(bLines.length, aLines.length);
    for (let i = 0; i < maxLen; i++) {
      if (bLines[i] !== aLines[i]) {
        if (bLines[i] !== undefined) console.log(`- ${bLines[i]}`);
        if (aLines[i] !== undefined) console.log(`+ ${aLines[i]}`);
      }
    }
    process.exit(0);
  }
  const archiveDir = join(root, 'ledger', 'archive');
  mkdirSync(archiveDir, { recursive: true });
  const dateStr = new Date().toISOString().slice(0, 10);
  const backupPath = nextArchiveBackupPath(archiveDir, dateStr);
  writeFileSync(backupPath, before, 'utf8');
  const tmp = join(dirname(rp), `.roster.md.tmp-${process.pid}-${Date.now()}`);
  writeFileSync(tmp, after, 'utf8');
  renameSync(tmp, rp);
  console.log(`✓ 已备份至 ${backupPath}，并升级 ${rp} 到 v3.5`);
  process.exit(0);
}
