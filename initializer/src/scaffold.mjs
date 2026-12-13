// 铺设引擎 + CLI —— 按 D-002 统一路径契约铺设目标项目（initializer v3）
//
// 干跑（默认）只出计划；--apply 才落盘。保护门：目标已有 ledger/ ⇒ 拒绝。
// 退出码：0 成功/计划 ｜ 2 用法错误 ｜ 3 目标不安全（已初始化/不存在）｜ 4 绑定解析失败

import { cpSync, existsSync, mkdirSync, readFileSync, readdirSync, realpathSync, rmdirSync, statSync, writeFileSync, copyFileSync, unlinkSync } from 'node:fs';
import { join, dirname, basename } from 'node:path';
import { createHash } from 'node:crypto';
import { homedir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { hcLsAsync, hcGetAsync, resolveNativeIdAsync } from './sessions.mjs';
import { deriveAgentsMd } from './agents-md.mjs';
import { rosterMd, parseRosterText } from './render.mjs';
import { hasEngine } from '../../scripts/engines.mjs';
import { syncProjectSeatEnv } from '../../scripts/seat-env.mjs';
import {
  getRegistryPath,
  readRegistry,
  registerProject,
  unregisterProject,
} from '../../scripts/registry.mjs';
import { assertWritableRoot, isTestMode } from '../../scripts/test-guard.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));
const TPL = join(HERE, '..', 'templates');
const TOOLBOX = join(HERE, '..', '..');

/** 统一架构合法的 supervisor 席位名（0–3 位，允许任意子集，按名字绑定终端防在跑信箱断联）。 */
export const SUPERVISOR_SLOT_NAMES = ['supervisor', 'supervisor2', 'supervisor3'];

const LEDGER_HEADERS = {
  'tasks.md': '# 任务进度（tasks）——任务总表\n\n> `T###` = 任务（承诺/验收单位），三位递增、全局唯一、**从属阶段**；一行一任务。\n> 阶段 = `work/stages/NNN-<slug>/` 文件夹（三位序号递增），任务清单与结果在该阶段 `execution.md`。\n> **当前指针**：（待第一个阶段立项）\n\n| 编号 | 任务 | 状态 | 指针 |\n|---|---|---|---|\n',
  'log.md': '# 任务结局台账（log）\n\n> **一一对应铁律**：`tasks.md` 有一行 `T###`，这里必须有一条对应结局（含回退/放弃原因与改动存放处）。\n\n| 编号 | 结局 | 验收结果 | 原因 / 存放处 |\n|---|---|---|---|\n',
  'decisions.md': '# 关键结论 / 决策（decisions）\n\n> 排查定案、方向选择、为什么这么做。**引用历史结论前先搜作废标记**（`.agents/skills/codinghub-discipline/`「引用与复核」）。\n',
  'gotchas.md': '# 坑记录（gotchas）\n\n> 踩坑 ⇒ 记这里。写清：现象、根因、解法、复发条件。\n',
  'issues.md': '# 问题台账（issues）\n\n> **发现问题只许落这里。** 状态仅四种：🔴 开·阻塞 ｜ 🟡 开·不阻塞（写明**为何不阻塞**）｜\n> ✅ 已修（提交号）｜ ❌ 不修（理由 + 复活条件）。**🔴 未清零 ⇒ 不得打包。**\n\n| 编号 | 状态 | 问题 | 影响 / 备注 |\n|---|---|---|---|\n',
  'params.md': '# 参数记录（params）\n\n> 重要设置参数：配置项、开关、环境约定。**改参数 ⇒ 记这里**（触发更新见 AGENTS.md「账本法则」）。\n\n## 关键路径速查（回填）\n',
  'experiments.md': '# 实验记录（experiments）——E# 索引\n\n> 新实验正文落所属阶段文件夹的 `execution.md`，此处只登一行索引。\n> **动测量前先答"测量三问"**（`.agents/skills/codinghub-discipline/`）。\n\n| E# | 标题 | 所属 T | 正文位置 |\n|---|---|---|---|\n',
  'research.md': '# 调研记录（research）——R# 索引\n\n> 新调研正文落所属阶段文件夹的 `execution.md`，此处一行索引。\n\n| R# | 标题 | 所属 T | 正文位置 |\n|---|---|---|---|\n',
};

// v3.2（T019）：入参 = hc 终端名；engine 由 hc ls 判定；原生 id/home/space 反查回填（喂 T020 resume 映射）。
// 共用单成员解析：scaffold 与 server /api/save 共用，避免重复逻辑；existingMembers 用于离线保留原记录与防同 cwd 启发式覆盖。
// 084 S2（I-158）：本函数被 server.mjs 进程内导入 ⇒ 一律 async（await 异步 hc，零同步外部命令）。
export async function resolveMemberFromHc(role, hcTerm, byName, existing = null, statusOverride = null, extra = {}) {
  const name = extra?.name || existing?.name || role;
  const position = extra?.position || existing?.position || role;
  const t = byName.get(hcTerm);
  const existingValidId =
    existing?.nativeId && existing.nativeId !== '?' && existing.nativeId !== '—' ? existing.nativeId : null;
  const sameTerm = !existing?.hcTerm || existing.hcTerm === hcTerm;
  const preservedStatus = statusOverride || existing?.status || '🟢';

  if (t) {
    // 同终端换引擎（I-055）：旧 nativeId 属旧引擎，绑定漂移时严禁沿用 existingValidId，必须以新引擎反查为准。
    const sameEngine = !existing?.engine || existing.engine === t.engine;
    const sameBinding = sameTerm && sameEngine;
    const nid = await resolveNativeIdAsync(t.engine, t.hcTerm, t.cwd);
    const isExact = /直提|pid.*精确/i.test(nid.how || '') && !/启发式|最近|cwd/i.test(nid.how || '');
    let nativeId;
    let note;
    let isHeuristic = false;
    if (nid.nativeId !== '?' && (isExact || !existingValidId || !sameBinding)) {
      nativeId = nid.nativeId;
      note = `id 反查：${nid.how}`;
      isHeuristic = !isExact;
    } else if (existingValidId && sameBinding) {
      nativeId = existingValidId;
      note = existing?.note || '保留既有原生会话 id';
    } else {
      nativeId = nid.nativeId !== '?' ? nid.nativeId : '?';
      note = `id 反查：${nid.how}`;
      isHeuristic = !isExact;
    }
    const space = (await hcGetAsync(t.hcTerm))?.labels?.['herdr.space'] || existing?.space || ''; // space=标签持久真身（复活不掉桶）
    return {
      role: name,
      name,
      position,
      engine: t.engine,
      hcTerm: t.hcTerm,
      nativeId,
      home: t.cwd || existing?.home || '', // 主目录=复活落位依据（watchdog 用）
      space,
      status: preservedStatus,
      note,
      _heuristic: isHeuristic,
    };
  }
  if (existing && hasEngine(existing.engine)) {
    return {
      role: name,
      name,
      position,
      engine: existing.engine,
      hcTerm,
      nativeId: existing.nativeId || '—',
      home: existing.home || '',
      space: existing.space || '',
      status: preservedStatus,
      note: existing.note || '离线保留原映射',
      _heuristic: false,
    };
  }
  throw new Error(
    `hc 无终端 "${hcTerm}"（职位 ${position}）——用 env -i HOME="$HOME" PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin" hc ls 核对；先在 Ovis/hc 里于目标目录拉起会话`
  );
}

export async function resolveMembersFromList(mode, wanted, existingMembers = []) {
  const hc = await hcLsAsync();
  if (hc.error) throw new Error(`hc 会话发现失败：${hc.error}`);
  const byName = new Map(hc.terminals.map((t) => [t.hcTerm, t]));
  const existingByRole = new Map(existingMembers.map((m) => [m.name || m.role, m]));
  const existingByTerm = new Map(existingMembers.map((m) => [m.hcTerm, m]));
  const seenTerms = new Map();
  const members = [];
  for (const w of wanted) {
    const wName = w.name || w.key;
    const wPos = w.position || w.key;
    if (!w.id || w.id === '—') throw new Error(`缺少 ${wName} 的 hc 终端名`);
    if (seenTerms.has(w.id)) {
      throw new Error(`角色 ${seenTerms.get(w.id)} 与 ${wName} 不能绑定同一 hc 终端 "${w.id}"`);
    }
    seenTerms.set(w.id, wName);
    const prev = existingByTerm.get(w.id) ?? existingByRole.get(wName) ?? null;
    members.push(await resolveMemberFromHc(wName, w.id, byName, prev, w.status ?? null, { name: wName, position: wPos }));
  }

  // 跨角色 nativeId 去重防串号（同 cwd 下启发式反查撞号时降级为 '?' 提示确认）
  const seenNative = new Map();
  for (const m of members) {
    if (!m.nativeId || m.nativeId === '?' || m.nativeId === '—') continue;
    const prev = seenNative.get(m.nativeId);
    if (!prev) {
      seenNative.set(m.nativeId, m);
      continue;
    }
    if (m._heuristic && !prev._heuristic) {
      m.nativeId = '?';
      m.note = `id 冲突待确认（与 ${prev.role} 撞号）`;
    } else if (!m._heuristic && prev._heuristic) {
      prev.nativeId = '?';
      prev.note = `id 冲突待确认（与 ${m.role} 撞号）`;
      seenNative.set(m.nativeId, m);
    } else {
      m.nativeId = '?';
      m.note = `id 冲突待确认（与 ${prev.role} 同 cwd 撞号）`;
    }
  }
  for (const m of members) delete m._heuristic;
  return members;
}

function memberPosition(m) {
  return String(m?.position || m?.role || '').trim();
}

function memberName(m) {
  return String(m?.name || m?.role || '').trim();
}

function memberHcTerm(m) {
  return String(m?.hcTerm ?? m?.id ?? '').trim();
}

/** 显式遗留编程态：仅 `mode: 'S'` + 平铺 agent，且未混入统一架构字段时走薄兼容分支。 */
function isLegacySMode(opts) {
  return String(opts?.mode || '').toUpperCase() === 'S'
    && Boolean(opts.agent)
    && !opts.leader
    && !Array.isArray(opts.members);
}

/** 统一架构成员校验：恰 1 位 leader、0–3 位 supervisor（固定名字集合）、0–1 位 verifier。 */
function validateUnifiedMemberList(list) {
  if (!Array.isArray(list) || list.length === 0) throw new Error('members 不能为空');
  const allowed = ['leader', 'supervisor', 'verifier'];
  const rows = list.map((m) => ({
    name: memberName(m),
    position: memberPosition(m),
    id: memberHcTerm(m),
  }));
  for (const r of rows) {
    if (!allowed.includes(r.position)) throw new Error(`统一项目不支持角色 ${r.position || '(空)'}`);
    if (!r.id || r.id === '—') throw new Error(`缺少 ${r.name || r.position} 的 hc 终端名`);
  }
  const leaders = rows.filter((r) => r.position === 'leader');
  if (leaders.length !== 1) throw new Error('统一项目必须包含恰 1 位 leader');
  if (leaders[0].name !== 'leader') throw new Error('leader 席位的名字必须为 leader');
  const supervisors = rows.filter((r) => r.position === 'supervisor');
  if (supervisors.length > SUPERVISOR_SLOT_NAMES.length) {
    throw new Error('supervisor 最多 3 位（超过 3 位建议引入独立架构师角色）');
  }
  const seenSupervisorNames = new Set();
  for (const r of supervisors) {
    if (!SUPERVISOR_SLOT_NAMES.includes(r.name)) {
      throw new Error(`supervisor 席位名必须为 ${SUPERVISOR_SLOT_NAMES.join(' / ')} 之一`);
    }
    if (seenSupervisorNames.has(r.name)) throw new Error(`supervisor 席位名不能重复：${r.name}`);
    seenSupervisorNames.add(r.name);
  }
  const verifiers = rows.filter((r) => r.position === 'verifier');
  if (verifiers.length > 1) throw new Error('verifier 最多 1 位');
  for (const r of verifiers) {
    if (r.name !== 'verifier') throw new Error('verifier 席位的名字必须为 verifier');
  }
  const seenTerms = new Map();
  for (const r of rows) {
    const prev = seenTerms.get(r.id);
    if (prev) throw new Error(`角色 ${prev} 与 ${r.name} 不能绑定同一 hc 终端 "${r.id}"`);
    seenTerms.set(r.id, r.name);
  }
  return rows.map((r) => ({ key: r.name, name: r.name, position: r.position, id: r.id }));
}

/** 解析统一架构成员（或显式遗留 S 的 agent 单席）；供 buildPlan / server /api/preview 共用。 */
export async function resolveMembers(opts) {
  if (isLegacySMode(opts)) {
    return resolveMembersFromList('S', [{ key: 'agent', id: opts.agent }]);
  }
  let wanted;
  if (Array.isArray(opts.members)) {
    wanted = validateUnifiedMemberList(opts.members);
  } else {
    wanted = [{ key: 'leader', name: 'leader', position: 'leader', id: opts.leader }];
    for (const slot of SUPERVISOR_SLOT_NAMES) {
      if (opts[slot]) wanted.push({ key: slot, name: slot, position: 'supervisor', id: opts[slot] });
    }
    if (opts.verifier) wanted.push({ key: 'verifier', name: 'verifier', position: 'verifier', id: opts.verifier });
    wanted = validateUnifiedMemberList(wanted);
  }
  return resolveMembersFromList('M', wanted);
}

export const TOOLBOX_SCRIPT_FILES = [
  'send.mjs',
  'protocol.mjs',
  'mail.mjs',
  'mail-admin.mjs',
  'courier.mjs',
  'input-row.mjs',
  'revive.mjs',
  'hc.mjs',
  'pty-lock.mjs',
  'engines.json',
  'engines.mjs',
  'registry.mjs',
  'roster.mjs',
  'read.mjs',
  'who.mjs',
  'watchdog.mjs',
  'watchdog-start.mjs',
  'watchdog-stop.mjs',
  'rotate-config.mjs',
  'rotate.mjs',
  'seat-env.mjs',
  'README.md',
];

export const GITIGNORE_ENTRIES_BASE = [
  '/AGENTS.md',
  '/CLAUDE.md',
  '/ledger/',
  '/work/',
  '/.agents/',
  '/.ovis/',
  '/ref/',
  '/download/',
  '/tmp/',
  '/release/',
];

export const GITIGNORE_ENTRIES = [
  ...GITIGNORE_ENTRIES_BASE,
  '/scripts/',
];

const TOOLBOX_ONLY_SCRIPT_FILES = new Set(['auth-cli.mjs', 'agy-shim.sh', 'agent-shim.sh', 'claude-statusline-hook.sh', 'health-probe.mjs']); // C053 裁 A：宿主级 shim/hook（agy-shim→<deploy-root>/shims/agy、agent-shim→<deploy-root>/shims/、claude-statusline-hook→宿主 Claude statusLine），toolbox-only，不进 M 项目；084 D3：health-probe 由 systemd 用户定时器从部署根执行，同样不进目标项目

function isExcludedToolboxScriptName(name) {
  return TOOLBOX_ONLY_SCRIPT_FILES.has(name) || /\.bak([.-]|$)/.test(name);
}

function normalizeRelScriptPath(entry) {
  const s = String(entry || '').trim().replace(/\\/g, '/');
  if (!s || s === '/scripts' || s === 'scripts' || s === '/scripts/' || s === 'scripts/') return '';
  return s.replace(/^\/?scripts\//, '').replace(/^\/+|\/+$/g, '');
}

function isDirectoryDirent(dirPath, entry) {
  if (entry.isDirectory()) return true;
  if (entry.isSymbolicLink()) {
    try {
      return statSync(join(dirPath, entry.name)).isDirectory();
    } catch {
      return false;
    }
  }
  return false;
}

function isFileDirent(dirPath, entry) {
  if (entry.isFile()) return true;
  if (entry.isSymbolicLink()) {
    try {
      return statSync(join(dirPath, entry.name)).isFile();
    } catch {
      return false;
    }
  }
  return false;
}

function walkToolboxScriptFiles(scriptsSrc, prefix = '', out = []) {
  if (!existsSync(scriptsSrc)) return out;
  for (const entry of readdirSync(scriptsSrc, { withFileTypes: true })) {
    if (isExcludedToolboxScriptName(entry.name)) continue;
    const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
    const full = join(scriptsSrc, entry.name);
    if (isDirectoryDirent(scriptsSrc, entry)) {
      walkToolboxScriptFiles(full, rel, out);
    } else if (isFileDirent(scriptsSrc, entry)) {
      out.push(rel);
    }
  }
  return out;
}

/** 递归扫描工具箱 scripts/（排除宿主机专用与 *.bak*），生成精确逐文件条目 /scripts/<relFile>。 */
export function listToolboxScriptEntries(scriptsSrc = join(TOOLBOX, 'scripts')) {
  if (!existsSync(scriptsSrc)) return [];
  try {
    return walkToolboxScriptFiles(scriptsSrc)
      .map((rel) => `/scripts/${rel}`)
      .sort();
  } catch {
    return [];
  }
}

export function hasForeignScripts(targetDir, knownRelFiles = []) {
  const sdir = join(targetDir, 'scripts');
  if (!existsSync(sdir)) return false;
  const knownFiles = new Set(
    [
      ...TOOLBOX_SCRIPT_FILES,
      ...listToolboxScriptEntries().map(normalizeRelScriptPath),
      ...Array.from(knownRelFiles || [], normalizeRelScriptPath),
    ].filter(Boolean)
  );
  const knownDirs = new Set();
  for (const rel of knownFiles) {
    const parts = rel.split('/');
    for (let i = 1; i < parts.length; i++) {
      knownDirs.add(parts.slice(0, i).join('/'));
    }
  }
  const walk = (dir, prefix = '') => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
      const full = join(dir, entry.name);
      if (isDirectoryDirent(dir, entry)) {
        if (!knownDirs.has(rel)) return true;
        if (walk(full, rel)) return true;
      } else {
        if (!knownFiles.has(rel)) return true;
      }
    }
    return false;
  };
  try {
    return walk(sdir);
  } catch {
    return false;
  }
}

/** 工具箱已知脚本集合（相对 scripts/ 的正斜杠路径）：TOOLBOX_SCRIPT_FILES ∪ 工具箱 live scripts/ 递归清单。 */
function collectKnownToolboxScripts(scriptsSrc = join(TOOLBOX, 'scripts')) {
  const files = new Set();
  for (const rel of [...TOOLBOX_SCRIPT_FILES, ...walkToolboxScriptFiles(scriptsSrc)]) {
    const normalized = normalizeRelScriptPath(rel);
    if (normalized) files.add(normalized);
  }
  const dirs = new Set();
  for (const rel of files) {
    const parts = rel.split('/');
    for (let i = 1; i < parts.length; i++) dirs.add(parts.slice(0, i).join('/'));
  }
  return { files, dirs };
}

/** rel（相对 scripts/）是否命中已知工具箱脚本——含对应 .bak / .bak-* / .bak.* 备份。 */
function isKnownToolboxScriptRel(rel, knownToolboxFiles) {
  const target = normalizeRelScriptPath(rel);
  if (!target) return false;
  if (knownToolboxFiles.has(target)) return true;
  const targetDir = dirname(target) === '.' ? '' : dirname(target);
  const targetBase = basename(target);
  for (const known of knownToolboxFiles) {
    const knownDir = dirname(known) === '.' ? '' : dirname(known);
    if (knownDir !== targetDir) continue;
    if (isToolboxBackupForBase(targetBase, basename(known))) return true;
  }
  return false;
}

/** targetDir/scripts/ 内是否还存在任一已知工具箱脚本（空目录 / 纯业务目录均返回 false）。 */
function hasKnownToolboxScripts(targetDir, scriptsSrc = join(TOOLBOX, 'scripts')) {
  const sdir = join(targetDir, 'scripts');
  if (!existsSync(sdir)) return false;
  const { files: knownToolboxFiles } = collectKnownToolboxScripts(scriptsSrc);
  const walk = (dir, prefix = '') => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
      const full = join(dir, entry.name);
      if (entry.isDirectory()) {
        if (walk(full, rel)) return true;
      } else if (isKnownToolboxScriptRel(rel, knownToolboxFiles)) {
        return true;
      }
    }
    return false;
  };
  try {
    return walk(sdir);
  } catch {
    return false;
  }
}

/** 清退后需要从 .gitignore / .git/info/exclude 删除的旧工具箱规则（绝不包含业务脚本规则）。 */
function buildToolboxScriptStaleRules(knownToolboxFiles, knownToolboxDirs) {
  const rules = new Set(['/scripts/', 'scripts/', '/scripts', 'scripts']);
  for (const rel of knownToolboxFiles) {
    rules.add(`/scripts/${rel}`);
    rules.add(`scripts/${rel}`);
  }
  for (const dir of knownToolboxDirs) {
    rules.add(`/scripts/${dir}/`);
    rules.add(`scripts/${dir}/`);
    rules.add(`/scripts/${dir}`);
    rules.add(`scripts/${dir}`);
  }
  return rules;
}

function syncIgnoreFile(filePath, entries, staleDirRules = new Set()) {
  const existingText = existsSync(filePath) ? readFileSync(filePath, 'utf8') : '';
  const removed = [];
  let prunedText = existingText;
  if (staleDirRules.size > 0 && existingText) {
    const normalized = existingText.replace(/\r\n/g, '\n');
    const endsWithNewline = normalized.endsWith('\n');
    const rawLines = normalized.split('\n');
    if (endsWithNewline) rawLines.pop();
    const keptLines = [];
    for (const line of rawLines) {
      if (staleDirRules.has(line.trim())) {
        removed.push(line.trim());
      } else {
        keptLines.push(line);
      }
    }
    if (removed.length > 0) {
      prunedText = keptLines.length > 0 ? `${keptLines.join('\n')}\n` : '';
    }
  }

  const existingLines = new Set(
    prunedText.split(/\r?\n/).map((l) => l.trim()).filter(Boolean)
  );
  const missing = entries.filter((entry) => {
    const bare = entry.replace(/^\//, '');
    const noSlash = bare.replace(/\/$/, '');
    return !existingLines.has(entry) && !existingLines.has(bare) && !existingLines.has(`/${noSlash}`) && !existingLines.has(noSlash);
  });
  if (removed.length === 0 && missing.length === 0) {
    return { updated: false, added: [], removed: [], path: filePath };
  }
  if (missing.length === 0) {
    writeFileSync(filePath, prunedText);
    return { updated: true, added: [], removed, path: filePath };
  }
  const sep = prunedText && !prunedText.endsWith('\n') ? '\n' : '';
  const hasHeader =
    existingLines.has('# codinghub local collaboration workbench (do not commit to business branches)') ||
    existingLines.has('# multi_cli local collaboration workbench (do not commit to business branches)');
  const blockHeader = hasHeader
    ? ''
    : `${prunedText.trim() ? '\n' : ''}# codinghub local collaboration workbench (do not commit to business branches)\n`;
  writeFileSync(filePath, `${prunedText}${sep}${blockHeader}${missing.join('\n')}\n`);
  return { updated: true, added: missing, removed, path: filePath };
}

export function detectProjectMode(targetDir) {
  const rp = join(targetDir, 'ledger', 'roster.md');
  if (!existsSync(rp)) return 'M';
  try {
    return parseRosterText(readFileSync(rp, 'utf8')).mode || 'M';
  } catch {
    return 'M';
  }
}

/**
 * 幂等向目标仓 .gitignore（及 .git/info/exclude）维护工作台与辅助隔离条目。
 * S 模式：只维护 GITIGNORE_ENTRIES_BASE。M 模式：仅当显式传入脚本条目或目标 scripts/ 实际存在已知工具箱脚本时才写
 * /scripts/ 或逐文件 /scripts/<rel>；1C 新项目（无 scripts/）、纯业务脚本目录与显式清退（prunedScripts）只写 BASE，
 * 并清理旧的 /scripts/ 与 /scripts/<knownToolbox> 规则，绝不动业务脚本规则。
 */
export function ensureTargetGitignore(targetDir, opts = {}) {
  const mode = opts.mode || detectProjectMode(targetDir);
  const scriptsSrc = opts.scriptsSrc || join(TOOLBOX, 'scripts');
  const { files: knownToolboxFiles, dirs: knownToolboxDirs } = collectKnownToolboxScripts(scriptsSrc);
  let entries;
  let staleDirRules = new Set();
  if (mode === 'M') {
    const explicitEntries = Array.isArray(opts.scriptIgnoreEntries)
      ? opts.scriptIgnoreEntries.map((e) => String(e || '').trim()).filter(Boolean)
      : [];
    const prunedScripts = opts.prunedScripts === true;
    const hasToolboxScripts = !prunedScripts && hasKnownToolboxScripts(targetDir, scriptsSrc);
    if (!prunedScripts && (explicitEntries.length > 0 || hasToolboxScripts)) {
      const rawEntries = explicitEntries.length > 0
        ? explicitEntries
        : [...TOOLBOX_SCRIPT_FILES, ...listToolboxScriptEntries(scriptsSrc)];
      const perFileScriptEntries = [...new Set(
        rawEntries
          .map((e) => String(e || '').trim().replace(/\\/g, '/'))
          .filter((e) => e && !e.endsWith('/'))
          .map(normalizeRelScriptPath)
          .filter(Boolean)
          .map((rel) => `/scripts/${rel}`)
      )].sort();
      if (hasForeignScripts(targetDir, perFileScriptEntries)) {
        entries = [...new Set([...GITIGNORE_ENTRIES_BASE, ...perFileScriptEntries])];
        staleDirRules = new Set(['/scripts/', 'scripts/', '/scripts', 'scripts']);
        for (const entry of perFileScriptEntries) {
          const rel = normalizeRelScriptPath(entry);
          const parts = rel.split('/');
          for (let i = 1; i < parts.length; i++) {
            const subDir = parts.slice(0, i).join('/');
            staleDirRules.add(`/scripts/${subDir}/`);
            staleDirRules.add(`scripts/${subDir}/`);
            staleDirRules.add(`/scripts/${subDir}`);
            staleDirRules.add(`scripts/${subDir}`);
          }
        }
      } else {
        entries = GITIGNORE_ENTRIES;
      }
    } else {
      entries = GITIGNORE_ENTRIES_BASE;
      staleDirRules = buildToolboxScriptStaleRules(knownToolboxFiles, knownToolboxDirs);
    }
  } else {
    entries = GITIGNORE_ENTRIES_BASE;
  }
  const res = syncIgnoreFile(join(targetDir, '.gitignore'), entries, staleDirRules);
  const gitInfoExclude = join(targetDir, '.git', 'info', 'exclude');
  let excludeRes = null;
  if (existsSync(dirname(gitInfoExclude))) {
    try {
      excludeRes = syncIgnoreFile(gitInfoExclude, entries, staleDirRules);
    } catch { /* ignore */ }
  }
  return {
    updated: res.updated || Boolean(excludeRes?.updated),
    added: res.added,
    removed: res.removed,
    path: res.path,
  };
}

/**
 * 阶段 106（D-054 1C）：安全清退目标项目 scripts/ 内的 CodingHub 工具箱脚本。
 * 铁律：仅删除已知工具箱集合（TOOLBOX_SCRIPT_FILES ∪ walkToolboxScriptFiles(scriptsSrc)，含 .bak* 备份），
 * 绝不删除任何第三方/业务自建脚本；仅当 scripts/ 彻底为空时才移除空目录及其已知工具箱子目录。
 * 返回 { existed, removedFiles, keptForeignFiles, removedDir }（元素为相对 scripts/ 的路径、已排序）。
 */
export function pruneLegacyScripts(targetDir, { scriptsSrc = join(TOOLBOX, 'scripts') } = {}) {
  assertWritableRoot(targetDir, 'scaffold');
  const sdir = join(targetDir, 'scripts');
  const removedFiles = [];
  const keptForeignFiles = [];
  if (!existsSync(sdir)) {
    ensureTargetGitignore(targetDir, { mode: 'M', prunedScripts: true });
    return { existed: false, removedFiles, keptForeignFiles, removedDir: false };
  }
  const { files: knownToolboxFiles, dirs: knownToolboxDirs } = collectKnownToolboxScripts(scriptsSrc);
  const subDirs = [];
  const walk = (dir, prefix = '') => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
      const full = join(dir, entry.name);
      if (entry.isDirectory()) {
        walk(full, rel);
        subDirs.push({ abs: full, rel });
      } else if (isKnownToolboxScriptRel(rel, knownToolboxFiles)) {
        unlinkSync(full);
        removedFiles.push(rel);
      } else {
        keptForeignFiles.push(rel);
      }
    }
  };
  walk(sdir);
  for (const { abs, rel } of subDirs) {
    if (!knownToolboxDirs.has(rel)) continue;
    try {
      if (readdirSync(abs).length === 0) rmdirSync(abs);
    } catch { /* 已删 / 不可读：保留 */ }
  }
  let removedDir = false;
  if (readdirSync(sdir).length === 0) {
    rmdirSync(sdir);
    removedDir = true;
  }
  ensureTargetGitignore(targetDir, { mode: 'M', prunedScripts: true });
  removedFiles.sort();
  keptForeignFiles.sort();
  return { existed: true, removedFiles, keptForeignFiles, removedDir };
}

function backupPreExistingDocIfNeeded(targetDir, relPath) {
  const full = join(targetDir, relPath);
  if (!existsSync(full)) return null;
  try {
    const txt = readFileSync(full, 'utf8');
    if (/codinghub|multi_cli|@AGENTS\.md/.test(txt)) return null;
    const slug = (basename(targetDir).replace(/[^A-Za-z0-9._-]/g, '_') || 'project').slice(0, 40);
    const hash8 = createHash('sha1').update(targetDir).digest('hex').slice(0, 8);
    const backupBase = process.env.CODINGHUB_BACKUP_DIR || process.env.MULTI_CLI_BACKUP_DIR || join(homedir(), '.cache', 'codinghub', 'backups');
    const backupDir = join(backupBase, `${slug}-${hash8}`);
    mkdirSync(backupDir, { recursive: true });
    const ts = new Date().toISOString().replace(/[:.]/g, '-');
    const prefix = `${basename(relPath)}.pre-init.bak-`;
    const dst = join(backupDir, `${prefix}${ts}`);
    copyFileSync(full, dst);
    const olds = readdirSync(backupDir).filter((f) => f.startsWith(prefix)).sort().reverse();
    for (const f of olds.slice(10)) unlinkSync(join(backupDir, f));
    return dst;
  } catch {
    return null;
  }
}

export async function buildPlan(opts) {
  const target = opts.targetDir;
  if (!target) throw new Error('缺少 --dir');
  if (existsSync(join(target, 'ledger'))) {
    return { unsafe: true, reason: `目标已有 ledger/（已初始化项目）——拒绝覆盖。人工处理后再来。` };
  }
  const isLegacyS = isLegacySMode(opts);
  const effectiveMode = isLegacyS ? 'S' : 'M';
  const members = await resolveMembers(opts);
  const files = [];
  const push = (path, source, note) => files.push({ path, source, note });

  push('AGENTS.md', 'generate:agents-md', '由工具箱契约裁剪生成');
  push('CLAUDE.md', join(TPL, 'CLAUDE.md'), '入口指针');
  for (const f of Object.keys(LEDGER_HEADERS)) push(`ledger/${f}`, `text:${f}`, '账本头');
  push('ledger/archive/.keep', 'text:', '归档目录');
  push('ledger/roster.md', 'generate:roster', `mode:${effectiveMode} + ${members.length} 成员锁定`);
  const cp = (src, dst, note) => push(dst, src, note);
  cp(join(TPL, 'work', 'stages', '_template', 'contract.md'), 'work/stages/_template/contract.md', '阶段契约模板');
  cp(join(TPL, 'work', 'stages', '_template', 'execution.md'), 'work/stages/_template/execution.md', '阶段执行模板');
  if (!isLegacyS) {
    cp(join(TPL, 'work', 'stages', '_template', 'submission.md'), 'work/stages/_template/submission.md', '统一架构阶段提交模板');
  }
  cp(join(TPL, 'skills', 'codinghub-discipline'), '.agents/skills/codinghub-discipline', '工作纪律 skill（目录复制）');
  push('repo', 'mkdir:repo', '纯净业务本体目录（对外发布所需全部文件与 .git 统一落此）');
  // D-014：会话新生交接区初始占位（S=agent；统一架构=所有在职席位）。validateTree 不检查该目录，旧项目零波及。
  // 088 S18（D6 / C159）：改为按已解析的 members 生成——第二位 supervisor（supervisor2）等成员自动获得交接区；
  // 对既有 leader/supervisor/verifier 三席位产物逐字节不变（resolveMembers 的顺序与名称未变）。
  for (const m of members) {
    const r = m?.name || m?.role;
    if (!r || r === 'human') continue;
    push(`work/handoffs/${r}/archive/.keep`, 'text:', `会话新生交接区（${r}）归档目录占位`);
  }

  if (!isLegacyS) {
    // 阶段 106（D-054 1C）：新项目不再复制 <project>/scripts/，协作命令一律走全局 codinghub CLI。
    for (const r of ['leader', 'supervisor', 'verifier'])
      cp(join(TPL, 'm', 'skills', `codinghub-${r}`), `.agents/skills/codinghub-${r}`, `协作角色 skill：${r}（D-009 强Leader契约版）`);
    cp(join(TPL, 'm', 'work', 'coordination-README.md'), 'work/coordination/README.md', '协作共享面说明');
    cp(join(TPL, 'm', 'work', 'status-README.md'), 'work/status/README.md', '协作共享面说明');
    cp(join(TPL, 'm', 'work', 'verification-README.md'), 'work/verification/README.md', '协作共享面说明（verifier 报告）');
  }
  push('.gitignore', 'gitignore:guard', '幂等写入工作台与辅助隔离层 .gitignore 守卫（D-010）');
  return { unsafe: false, mode: effectiveMode, fullAccess: opts.fullAccess !== false, members, files };
}

function isToolboxBackupForBase(name, base) {
  return name === `${base}.bak` || name.startsWith(`${base}.bak-`) || name.startsWith(`${base}.bak.`);
}

function cleanupToolboxBackupsForFiles(dst, relFiles) {
  const basesByDir = new Map();
  for (const rel of relFiles) {
    const dstFile = join(dst, rel);
    const dir = dirname(dstFile);
    const base = basename(rel);
    if (!basesByDir.has(dir)) basesByDir.set(dir, new Set());
    basesByDir.get(dir).add(base);
  }
  for (const [dir, bases] of basesByDir) {
    if (!existsSync(dir)) continue;
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      // G1：绝不递归删除非本次工具箱写入的东西，只删对应写入文件的非目录 .bak* 备份
      if (isDirectoryDirent(dir, entry)) continue;
      for (const base of bases) {
        if (isToolboxBackupForBase(entry.name, base)) {
          unlinkSync(join(dir, entry.name));
          break;
        }
      }
    }
  }
}

function copyScriptsClean(src, dst) {
  mkdirSync(dst, { recursive: true });
  const relFiles = walkToolboxScriptFiles(src).sort();
  for (const rel of relFiles) {
    const srcFile = join(src, rel);
    const dstFile = join(dst, rel);
    mkdirSync(dirname(dstFile), { recursive: true });
    cpSync(srcFile, dstFile);
  }
  cleanupToolboxBackupsForFiles(dst, relFiles);
  const entries = relFiles.map((rel) => `/scripts/${rel}`);
  return { entries, relFiles };
}

/**
 * 同步工具箱最新 AGENTS.md、阶段模板、.gitignore 防线、.agents/skills/ 到既有项目，不碰 ledger/ 与已立阶段/运行目录。
 * scripts/ 仅在老项目已存在 scripts/send.mjs 时默认平滑刷新；显式传入 { pruneScripts: true } 时改为安全清退工具箱脚本。
 */
export function buildSyncPlan(targetDir, opts = {}) {
  const pruneScripts = opts.pruneScripts === true;
  if (
    existsSync(join(targetDir, 'initializer', 'src', 'scaffold.mjs')) ||
    existsSync(join(targetDir, 'repo', 'initializer', 'src', 'scaffold.mjs'))
  ) {
    return {
      missing: true,
      unsafeToolbox: true,
      reason: '目标目录为 CodingHub/multi_cli 工具箱自身源码仓库（检测到 initializer/src/scaffold.mjs），禁止执行 --sync 以防覆盖工具箱自身的 AGENTS.md 或 .gitignore',
    };
  }
  const rosterPath = join(targetDir, 'ledger', 'roster.md');
  if (!existsSync(rosterPath)) return { missing: true, reason: '目标未初始化（无 ledger/roster.md）' };
  const parsed = parseRosterText(readFileSync(rosterPath, 'utf8'));
  const mode = parsed.mode || 'M';
  const items = [
    { path: 'AGENTS.md', kind: 'agents-md' },
    { path: 'work/stages/_template/contract.md', source: join(TPL, 'work', 'stages', '_template', 'contract.md'), kind: 'file' },
    { path: 'work/stages/_template/execution.md', source: join(TPL, 'work', 'stages', '_template', 'execution.md'), kind: 'file' },
    { path: '.agents/skills/codinghub-discipline', source: join(TPL, 'skills', 'codinghub-discipline'), kind: 'dir' },
  ];
  if (mode === 'M') {
    items.push({ path: 'work/stages/_template/submission.md', source: join(TPL, 'work', 'stages', '_template', 'submission.md'), kind: 'file' });
    // 默认平滑兼容未迁移老项目（已存在 scripts/send.mjs）；1C 新项目不建 scripts/。
    if (!pruneScripts && existsSync(join(targetDir, 'scripts', 'send.mjs'))) {
      items.push({ path: 'scripts', source: join(TOOLBOX, 'scripts'), kind: 'scripts' });
    }
    for (const r of ['leader', 'supervisor', 'verifier']) {
      items.push({ path: `.agents/skills/codinghub-${r}`, source: join(TPL, 'm', 'skills', `codinghub-${r}`), kind: 'dir' });
    }
    items.push({ path: 'work/coordination/README.md', source: join(TPL, 'm', 'work', 'coordination-README.md'), kind: 'file_if_missing' });
    items.push({ path: 'work/status/README.md', source: join(TPL, 'm', 'work', 'status-README.md'), kind: 'file_if_missing' });
    items.push({ path: 'work/verification/README.md', source: join(TPL, 'm', 'work', 'verification-README.md'), kind: 'file_if_missing' });
  }
  // 显式一键清退：仅当目标仍有 scripts/ 时加入，由 applySyncPlan 调用 pruneLegacyScripts。
  if (pruneScripts && existsSync(join(targetDir, 'scripts'))) {
    items.push({ path: 'scripts', source: join(TOOLBOX, 'scripts'), kind: 'prune-scripts' });
  }
  items.push({ path: '.gitignore', kind: 'gitignore' });
  return { missing: false, mode, items };
}

export function applySyncPlan(plan, targetDir) {
  assertWritableRoot(targetDir, 'scaffold');
  const updated = [];
  let copiedScriptEntries = null;
  let prunedScripts = false;
  for (const it of plan.items) {
    const dst = join(targetDir, it.path);
    mkdirSync(dirname(dst), { recursive: true });
    if (it.kind === 'agents-md') {
      backupPreExistingDocIfNeeded(targetDir, it.path);
      writeFileSync(dst, deriveAgentsMd());
      updated.push(it.path);
    } else if (it.kind === 'gitignore') {
      const scriptEntries = prunedScripts
        ? undefined
        : copiedScriptEntries ??
          (() => {
            const scriptsItem = plan.items.find((x) => x.kind === 'scripts');
            return scriptsItem?.source ? listToolboxScriptEntries(scriptsItem.source) : undefined;
          })();
      const res = ensureTargetGitignore(targetDir, {
        mode: plan.mode,
        ...(scriptEntries ? { scriptIgnoreEntries: scriptEntries } : {}),
        ...(prunedScripts ? { prunedScripts: true } : {}),
      });
      updated.push(res.updated ? `.gitignore(+${res.added.length}${res.removed?.length ? `,-${res.removed.length}` : ''})` : '.gitignore(已齐)');
    } else if (it.kind === 'prune-scripts') {
      const pruned = pruneLegacyScripts(targetDir, it.source ? { scriptsSrc: it.source } : {});
      plan.pruned = pruned;
      prunedScripts = true;
      updated.push(`${it.path}(pruned:${pruned.removedFiles.length})`);
    } else if (it.kind === 'scripts') {
      const copied = copyScriptsClean(it.source, dst);
      copiedScriptEntries = copied.entries;
      updated.push(it.path);
    } else if (it.kind === 'file_if_missing') {
      if (!existsSync(dst)) {
        cpSync(it.source, dst);
        updated.push(it.path);
      }
    } else if (it.kind === 'file') {
      cpSync(it.source, dst);
      updated.push(it.path);
    } else {
      cpSync(it.source, dst, { recursive: true });
      updated.push(it.path);
    }
  }
  return updated;
}

/**
 * 088 S18（D6 / C159）：按成员补齐运行时目录——会话新生交接区与状态文件首行。
 * 保存 roster 后调用（/api/save），供面板新增的第二位 supervisor 等成员直接可用。
 * 幂等：已存在的文件一律不覆盖（状态文件里的人工记录绝不丢失）；跳过 human。
 * 返回本次新建的相对路径列表（测试与响应可据）。
 */
export function ensureMemberRuntimeDirs(targetDir, members) {
  assertWritableRoot(targetDir, 'scaffold');
  const created = [];
  for (const m of members || []) {
    const name = String((m && (m.name || m.role)) || '').trim();
    if (!name || name === 'human') continue;
    const keepRel = `work/handoffs/${name}/archive/.keep`;
    const keepAbs = join(targetDir, keepRel);
    if (!existsSync(keepAbs)) {
      mkdirSync(dirname(keepAbs), { recursive: true });
      writeFileSync(keepAbs, ''); // 与 buildPlan 的 text: 占位（applyPlan 对 .keep 写空串）保持一致
      created.push(keepRel);
    }
    const statusRel = `work/status/${name}.md`;
    const statusAbs = join(targetDir, statusRel);
    if (!existsSync(statusAbs)) {
      mkdirSync(dirname(statusAbs), { recursive: true });
      writeFileSync(statusAbs, '🟢闲：待派单\n');
      created.push(statusRel);
    }
  }
  return created;
}

export function getWatchdogRegistryFile() {
  return getRegistryPath();
}

export function readWatchdogRegistry() {
  return readRegistry().projects;
}

/**
 * 向总台在管项目表写入/更新条目 { dir, mode, time }（带原子锁，支持 S/M 双模式）。
 * 返回 { added, entry, projects }。
 */
export function registerWatchdogProject(targetDir, opts = {}) {
  const realDir = existsSync(targetDir) ? realpathSync(targetDir) : targetDir;
  const before = readRegistry().projects;
  const existed = before.some((p) => p.dir === realDir);
  const mode = opts.mode || detectProjectMode(realDir);
  const entry = registerProject(realDir, { mode });
  return { added: !existed, entry, projects: readRegistry().projects };
}

/**
 * 从总台在管项目表中原子删除指定项目绝对路径条目。
 * 返回 { removed, projects }。
 */
export function unregisterWatchdogProject(targetDir) {
  const realDir = existsSync(targetDir) ? realpathSync(targetDir) : targetDir;
  const res = unregisterProject(realDir);
  return { removed: res.removed, projects: readRegistry().projects };
}

export function applyPlan(plan, targetDir, opts = {}) {
  assertWritableRoot(targetDir, 'scaffold');
  const made = [];
  let copiedScriptEntries = null;
  let wroteRoster = false;
  for (const f of plan.files) {
    const dst = join(targetDir, f.path);
    if (f.source === 'mkdir:repo') {
      mkdirSync(dst, { recursive: true });
      made.push(f.path);
      continue;
    }
    mkdirSync(dirname(dst), { recursive: true });
    if (f.source === 'generate:agents-md') {
      backupPreExistingDocIfNeeded(targetDir, 'AGENTS.md');
      writeFileSync(dst, deriveAgentsMd());
    } else if (f.path === 'CLAUDE.md') {
      backupPreExistingDocIfNeeded(targetDir, 'CLAUDE.md');
      cpSync(f.source, dst, { recursive: true });
    } else if (f.source === 'generate:roster') {
      writeFileSync(dst, rosterMd(plan.mode, plan.members, [], {
        fullAccess: plan.fullAccess,
        ...(Array.isArray(plan.seatEnvs) && plan.seatEnvs.length > 0 ? { seatEnvs: plan.seatEnvs } : {}),
      }));
      wroteRoster = true;
    } else if (f.source === 'gitignore:guard') {
      const scriptEntries =
        copiedScriptEntries ??
        (() => {
          const scriptsItem = plan.files.find((x) => x.path === 'scripts');
          return scriptsItem?.source ? listToolboxScriptEntries(scriptsItem.source) : undefined;
        })();
      ensureTargetGitignore(targetDir, {
        mode: plan.mode,
        ...(scriptEntries ? { scriptIgnoreEntries: scriptEntries } : {}),
      });
    } else if (f.source.startsWith('text:')) writeFileSync(dst, LEDGER_HEADERS[basename(dst)] ?? '');
    else if (f.path === 'scripts') {
      const copied = copyScriptsClean(f.source, dst);
      copiedScriptEntries = copied.entries;
    } else cpSync(f.source, dst, { recursive: true });
    made.push(f.path);
  }
  // 阶段 098（T449）：初始化落盘 roster.md 后尽力同步 `## 席位环境`。
  // 仅真实宿主（非测试态、非 HC_BIN 伪终端）且成员已绑定终端时尝试；任何异常都不得阻断铺设。
  if (wroteRoster && shouldSyncSeatEnvAfterInit(plan)) {
    try { syncProjectSeatEnv(targetDir); } catch { /* 探测/回写失败不阻断初始化 */ }
  }
  // 统一架构：落盘后幂等补齐在职席位的状态文件与交接区（显式遗留 S 保持旧行为）。
  if (plan.mode !== 'S') ensureMemberRuntimeDirs(targetDir, plan.members);
  // 统一架构项目与显式遗留 S 项目均登记至总台注册表（遗留 S 由总台直调工具箱 watchdog，不复制 scripts/）
  // skipRegistry=true 时由异步调用方随后 await registerProjectAsync 完成登记（避免服务端事件循环同步等锁）。
  if (!(opts?.skipRegistry === true)) {
    registerWatchdogProject(targetDir, { mode: plan.mode });
  }
  return made;
}

/** 初始化后是否尝试席位环境同步（真实宿主 + 至少一个已绑定终端的非 human 成员）。 */
function shouldSyncSeatEnvAfterInit(plan) {
  if (isTestMode() || process.env.HC_BIN) return false;
  return Array.isArray(plan?.members) && plan.members.some((m) => {
    const name = String(m?.name || m?.role || '').trim();
    return name && name !== 'human' && String(m?.hcTerm || '').trim();
  });
}

export function validateTree(targetDir, mode = 'M') {
  const expect = ['AGENTS.md', 'CLAUDE.md', '.gitignore', 'repo', 'ledger/roster.md', 'ledger/tasks.md', 'ledger/log.md',
    'ledger/decisions.md', 'ledger/gotchas.md', 'ledger/issues.md', 'ledger/params.md',
    'ledger/experiments.md', 'ledger/research.md', 'ledger/archive/.keep',
    'work/stages/_template/contract.md', 'work/stages/_template/execution.md',
    '.agents/skills/codinghub-discipline/SKILL.md'];
  if (mode === 'M') expect.push('work/stages/_template/submission.md', '.agents/skills/codinghub-leader/SKILL.md', '.agents/skills/codinghub-supervisor/SKILL.md', '.agents/skills/codinghub-verifier/SKILL.md', 'work/coordination/README.md', 'work/status/README.md', 'work/verification/README.md');
  const missing = expect.filter((p) => !existsSync(join(targetDir, p)));
  const roster = readFileSync(join(targetDir, 'ledger/roster.md'), 'utf8');
  const modeOk = roster.includes(`mode: ${mode}`);
  return { ok: missing.length === 0 && modeOk, missing, modeOk };
}

// ---------- CLI ----------
if (process.argv[1] && process.argv[1].endsWith('scaffold.mjs')) {
  const opts = { mode: 'M' };
  for (let i = 2; i < process.argv.length; i++) {
    const a = process.argv[i];
    if (a === '--apply' || a === '--sync') opts[a.slice(2)] = true;
    else if (a === '--prune-scripts') opts.pruneScripts = true;
    else if (a.startsWith('--')) {
      const key = a.replace(/^--/, '').replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      opts[key] = process.argv[++i];
    }
  }
  opts.targetDir = opts.dir;
  if (opts.fullAccess !== undefined) opts.fullAccess = opts.fullAccess !== 'false';
  if (opts.sync) {
    if (!opts.targetDir) { console.error('✗ 缺少 --dir'); process.exit(2); }
    const sp = buildSyncPlan(opts.targetDir, { pruneScripts: Boolean(opts.pruneScripts) });
    if (sp.missing) { console.error(`✗ ${sp.reason}`); process.exit(3); }
    console.log(`同步计划（mode ${sp.mode}，${sp.items.length} 项，不动 ledger/ 与 work/）：`);
    for (const it of sp.items) console.log(`  ${it.path}${it.kind === 'prune-scripts' ? '  # 清退工具箱脚本（保留业务脚本）' : ''}`);
    if (!opts.apply) { console.log('\n（干跑——加 --apply 覆盖同步）'); process.exit(0); }
    const updated = applySyncPlan(sp, opts.targetDir);
    if (sp.pruned) {
      console.log(`清退 scripts/：删除工具箱脚本 ${sp.pruned.removedFiles.length} 个，保留业务脚本 ${sp.pruned.keptForeignFiles.length} 个${sp.pruned.removedDir ? '，目录已移除' : ''}`);
    }
    console.log(`\n✓ 已同步 ${updated.length} 项`);
    process.exit(0);
  }
  opts.mode = (opts.mode ?? 'M').toUpperCase();
  let plan;
  try {
    plan = await buildPlan(opts);
  } catch (e) {
    console.error(`✗ ${e.message}`);
    process.exit(/缺少|--/.test(e.message) ? 2 : 4);
  }
  if (plan.unsafe) {
    console.error(`✗ 保护门：${plan.reason}`);
    process.exit(3);
  }
  console.log(`计划（mode ${plan.mode}，${plan.files.length} 项）：`);
  const lineup = plan.members
    .filter((m) => m && (m.name || m.role) && (m.name || m.role) !== 'human')
    .map((m) => `${m.name || m.role}(${m.position || m.role})@${m.hcTerm || '—'}`)
    .join(' · ');
  console.log(`席位阵容：${lineup || '（无）'}`);
  for (const f of plan.files) console.log(`  ${f.path}${f.note ? '  # ' + f.note : ''}`);
  if (!opts.apply) {
    console.log('\n（干跑——加 --apply 落盘）');
    process.exit(0);
  }
  mkdirSync(opts.targetDir, { recursive: true });
  const made = applyPlan(plan, opts.targetDir);
  const v = validateTree(opts.targetDir, plan.mode);
  console.log(`\n已落盘 ${made.length} 项；回读校验：${v.ok ? '✓ 全过' : '✗ ' + JSON.stringify({ missing: v.missing, modeOk: v.modeOk })}`);
  process.exit(v.ok ? 0 : 4);
}
