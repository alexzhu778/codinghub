// 铺设引擎 + CLI —— 按 D-002 统一路径契约铺设目标项目（initializer v3）
//
// 干跑（默认）只出计划；--apply 才落盘。保护门：目标已有 ledger/ ⇒ 拒绝。
// 退出码：0 成功/计划 ｜ 2 用法错误 ｜ 3 目标不安全（已初始化/不存在）｜ 4 绑定解析失败

import { cpSync, existsSync, mkdirSync, readFileSync, readdirSync, realpathSync, renameSync, rmSync, writeFileSync, copyFileSync, unlinkSync } from 'node:fs';
import { join, dirname, basename } from 'node:path';
import { createHash } from 'node:crypto';
import { homedir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { hcLs, hcGet, resolveNativeId } from './sessions.mjs';
import { deriveAgentsMd } from './agents-md.mjs';
import { rosterMd, parseRosterText } from './render.mjs';
import { hasEngine } from '../../scripts/engines.mjs';
import {
  getRegistryPath,
  readRegistry,
  registerProject,
  unregisterProject,
} from '../../scripts/registry.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));
const TPL = join(HERE, '..', 'templates');
const TOOLBOX = join(HERE, '..', '..');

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
export function resolveMemberFromHc(role, hcTerm, byName, existing = null, statusOverride = null) {
  const t = byName.get(hcTerm);
  const existingValidId =
    existing?.nativeId && existing.nativeId !== '?' && existing.nativeId !== '—' ? existing.nativeId : null;
  const sameTerm = !existing?.hcTerm || existing.hcTerm === hcTerm;
  const preservedStatus = statusOverride || existing?.status || '🟢';

  if (t) {
    // 同终端换引擎（I-055）：旧 nativeId 属旧引擎，绑定漂移时严禁沿用 existingValidId，必须以新引擎反查为准。
    const sameEngine = !existing?.engine || existing.engine === t.engine;
    const sameBinding = sameTerm && sameEngine;
    const nid = resolveNativeId(t.engine, t.hcTerm, t.cwd);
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
    const space = hcGet(t.hcTerm)?.labels?.['herdr.space'] || existing?.space || ''; // space=标签持久真身（复活不掉桶）
    return {
      role,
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
      role,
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
    `hc 无终端 "${hcTerm}"（职位 ${role}）——用 env -i HOME="$HOME" PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin" hc ls 核对；先在 Ovis/hc 里于目标目录拉起会话`
  );
}

export function resolveMembersFromList(mode, wanted, existingMembers = []) {
  const hc = hcLs();
  if (hc.error) throw new Error(`hc 会话发现失败：${hc.error}`);
  const byName = new Map(hc.terminals.map((t) => [t.hcTerm, t]));
  const existingByRole = new Map(existingMembers.map((m) => [m.role, m]));
  const existingByTerm = new Map(existingMembers.map((m) => [m.hcTerm, m]));
  const seenTerms = new Map();
  const members = [];
  for (const w of wanted) {
    if (!w.id || w.id === '—') throw new Error(`缺少 ${w.key} 的 hc 终端名`);
    if (seenTerms.has(w.id)) {
      throw new Error(`角色 ${seenTerms.get(w.id)} 与 ${w.key} 不能绑定同一 hc 终端 "${w.id}"`);
    }
    seenTerms.set(w.id, w.key);
    const prev = existingByTerm.get(w.id) ?? existingByRole.get(w.key) ?? null;
    members.push(resolveMemberFromHc(w.key, w.id, byName, prev, w.status ?? null));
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

function resolveMembers(opts) {
  const wanted =
    opts.mode === 'S'
      ? [{ key: 'agent', id: opts.agent }]
      : [
          { key: 'leader', id: opts.leader },
          { key: 'supervisor', id: opts.supervisor },
          ...(opts.verifier ? [{ key: 'verifier', id: opts.verifier }] : []),
        ];
  return resolveMembersFromList(opts.mode, wanted);
}

export const TOOLBOX_SCRIPT_FILES = [
  'send.mjs',
  'protocol.mjs',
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
  '/release/',
];

export const GITIGNORE_ENTRIES = [
  ...GITIGNORE_ENTRIES_BASE,
  '/scripts/',
];

function hasForeignScripts(targetDir) {
  const sdir = join(targetDir, 'scripts');
  if (!existsSync(sdir)) return false;
  const known = new Set(TOOLBOX_SCRIPT_FILES);
  try {
    return readdirSync(sdir).some((f) => !known.has(f) && !/\.bak(-|$)/.test(f));
  } catch {
    return false;
  }
}

function appendIgnoreEntriesToFile(filePath, entries) {
  const existingText = existsSync(filePath) ? readFileSync(filePath, 'utf8') : '';
  const existingLines = new Set(
    existingText.split(/\r?\n/).map((l) => l.trim()).filter(Boolean)
  );
  const missing = entries.filter((entry) => {
    const bare = entry.replace(/^\//, '');
    const noSlash = bare.replace(/\/$/, '');
    return !existingLines.has(entry) && !existingLines.has(bare) && !existingLines.has(`/${noSlash}`) && !existingLines.has(noSlash);
  });
  if (missing.length === 0) return { updated: false, added: [], path: filePath };
  const sep = existingText && !existingText.endsWith('\n') ? '\n' : '';
  const hasHeader =
    existingLines.has('# codinghub local collaboration workbench (do not commit to business branches)') ||
    existingLines.has('# multi_cli local collaboration workbench (do not commit to business branches)');
  const blockHeader = hasHeader
    ? ''
    : `${existingText.trim() ? '\n' : ''}# codinghub local collaboration workbench (do not commit to business branches)\n`;
  writeFileSync(filePath, `${existingText}${sep}${blockHeader}${missing.join('\n')}\n`);
  return { updated: true, added: missing, path: filePath };
}

function detectProjectMode(targetDir) {
  const rp = join(targetDir, 'ledger', 'roster.md');
  if (!existsSync(rp)) return 'S';
  try {
    return parseRosterText(readFileSync(rp, 'utf8')).mode || 'S';
  } catch {
    return 'S';
  }
}

/** 幂等向目标仓 .gitignore（及 .git/info/exclude）追加工作台与辅助隔离条目；S 模式不写 /scripts/，M 模式若已有业务 scripts/ 则精准忽略工具箱脚本名。 */
export function ensureTargetGitignore(targetDir, opts = {}) {
  const mode = opts.mode || detectProjectMode(targetDir);
  let entries;
  if (mode === 'M') {
    entries = hasForeignScripts(targetDir)
      ? [...GITIGNORE_ENTRIES_BASE, ...TOOLBOX_SCRIPT_FILES.map((f) => `/scripts/${f}`)]
      : GITIGNORE_ENTRIES;
  } else {
    entries = GITIGNORE_ENTRIES_BASE;
  }
  const res = appendIgnoreEntriesToFile(join(targetDir, '.gitignore'), entries);
  const gitInfoExclude = join(targetDir, '.git', 'info', 'exclude');
  if (existsSync(dirname(gitInfoExclude))) {
    try { appendIgnoreEntriesToFile(gitInfoExclude, entries); } catch { /* ignore */ }
  }
  return res;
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

export function buildPlan(opts) {
  const target = opts.targetDir;
  if (!target) throw new Error('缺少 --dir');
  if (existsSync(join(target, 'ledger'))) {
    return { unsafe: true, reason: `目标已有 ledger/（已初始化项目）——拒绝覆盖。人工处理后再来。` };
  }
  const members = resolveMembers(opts);
  const files = [];
  const push = (path, source, note) => files.push({ path, source, note });

  push('AGENTS.md', 'generate:agents-md', '由工具箱契约裁剪生成');
  push('CLAUDE.md', join(TPL, 'CLAUDE.md'), '入口指针');
  for (const f of Object.keys(LEDGER_HEADERS)) push(`ledger/${f}`, `text:${f}`, '账本头');
  push('ledger/archive/.keep', 'text:', '归档目录');
  push('ledger/roster.md', 'generate:roster', `mode:${opts.mode} + ${members.length} 成员锁定`);
  const cp = (src, dst, note) => push(dst, src, note);
  cp(join(TPL, 'work', 'stages', '_template', 'contract.md'), 'work/stages/_template/contract.md', '阶段契约模板');
  cp(join(TPL, 'work', 'stages', '_template', 'execution.md'), 'work/stages/_template/execution.md', '阶段执行模板');
  if (opts.mode === 'M') {
    cp(join(TPL, 'work', 'stages', '_template', 'submission.md'), 'work/stages/_template/submission.md', 'M 阶段提交模板');
  }
  cp(join(TPL, 'skills', 'codinghub-discipline'), '.agents/skills/codinghub-discipline', '工作纪律 skill（目录复制）');
  push('repo', 'mkdir:repo', '纯净业务本体目录（对外发布所需全部文件与 .git 统一落此）');
  // D-014：会话新生交接区初始占位（S=agent；M=leader/supervisor/verifier）。validateTree 不检查该目录，旧项目零波及。
  for (const r of opts.mode === 'M' ? ['leader', 'supervisor', 'verifier'] : ['agent'])
    push(`work/handoffs/${r}/archive/.keep`, 'text:', `会话新生交接区（${r}）归档目录占位`);

  if (opts.mode === 'M') {
    cp(join(TOOLBOX, 'scripts'), 'scripts', '协作脚本副本（send/protocol/revive/read/who + watchdog 三件——源头=工具箱 live scripts/）');
    for (const r of ['leader', 'supervisor', 'verifier'])
      cp(join(TPL, 'm', 'skills', `codinghub-${r}`), `.agents/skills/codinghub-${r}`, `M 角色 skill：${r}（D-009 强Leader契约版）`);
    cp(join(TPL, 'm', 'work', 'coordination-README.md'), 'work/coordination/README.md', 'M 共享面说明');
    cp(join(TPL, 'm', 'work', 'status-README.md'), 'work/status/README.md', 'M 共享面说明');
    cp(join(TPL, 'm', 'work', 'verification-README.md'), 'work/verification/README.md', 'M 共享面说明（verifier 报告）');
  }
  push('.gitignore', 'gitignore:guard', '幂等写入工作台与辅助隔离层 .gitignore 守卫（D-010）');
  return { unsafe: false, mode: opts.mode, fullAccess: opts.fullAccess !== false, members, files };
}

const TOOLBOX_ONLY_SCRIPT_FILES = new Set(['auth-cli.mjs', 'agy-shim.sh', 'agent-shim.sh', 'claude-statusline-hook.sh']); // C053 裁 A：宿主级 shim/hook（agy-shim→<deploy-root>/shims/agy、agent-shim→<deploy-root>/shims/、claude-statusline-hook→宿主 Claude statusLine），toolbox-only，不进 M 项目

function copyScriptsClean(src, dst) {
  cpSync(src, dst, {
    recursive: true,
    filter: (p) => {
      const name = basename(p);
      return !TOOLBOX_ONLY_SCRIPT_FILES.has(name) && !/\.bak(-|$)/.test(name);
    },
  });
  // T019：工具箱的 .bak 备份不进新项目
  for (const e of readdirSync(dst)) if (/\.bak(-|$)/.test(e)) rmSync(join(dst, e));
}

/** 同步工具箱最新 AGENTS.md、阶段模板、.gitignore 防线、scripts/（仅 M）与 .agents/skills/ 到既有项目，不碰 ledger/ 与已立阶段/运行目录。 */
export function buildSyncPlan(targetDir) {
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
  const mode = parsed.mode || 'S';
  const items = [
    { path: 'AGENTS.md', kind: 'agents-md' },
    { path: 'work/stages/_template/contract.md', source: join(TPL, 'work', 'stages', '_template', 'contract.md'), kind: 'file' },
    { path: 'work/stages/_template/execution.md', source: join(TPL, 'work', 'stages', '_template', 'execution.md'), kind: 'file' },
    { path: '.agents/skills/codinghub-discipline', source: join(TPL, 'skills', 'codinghub-discipline'), kind: 'dir' },
  ];
  if (mode === 'M') {
    items.push({ path: 'work/stages/_template/submission.md', source: join(TPL, 'work', 'stages', '_template', 'submission.md'), kind: 'file' });
    items.push({ path: 'scripts', source: join(TOOLBOX, 'scripts'), kind: 'scripts' });
    for (const r of ['leader', 'supervisor', 'verifier']) {
      items.push({ path: `.agents/skills/codinghub-${r}`, source: join(TPL, 'm', 'skills', `codinghub-${r}`), kind: 'dir' });
    }
    items.push({ path: 'work/coordination/README.md', source: join(TPL, 'm', 'work', 'coordination-README.md'), kind: 'file_if_missing' });
    items.push({ path: 'work/status/README.md', source: join(TPL, 'm', 'work', 'status-README.md'), kind: 'file_if_missing' });
    items.push({ path: 'work/verification/README.md', source: join(TPL, 'm', 'work', 'verification-README.md'), kind: 'file_if_missing' });
  }
  items.push({ path: '.gitignore', kind: 'gitignore' });
  return { missing: false, mode, items };
}

export function applySyncPlan(plan, targetDir) {
  const updated = [];
  for (const it of plan.items) {
    const dst = join(targetDir, it.path);
    mkdirSync(dirname(dst), { recursive: true });
    if (it.kind === 'agents-md') {
      backupPreExistingDocIfNeeded(targetDir, it.path);
      writeFileSync(dst, deriveAgentsMd());
      updated.push(it.path);
    } else if (it.kind === 'gitignore') {
      const res = ensureTargetGitignore(targetDir, { mode: plan.mode });
      updated.push(res.updated ? `.gitignore(+${res.added.length})` : '.gitignore(已齐)');
    } else if (it.kind === 'scripts') {
      copyScriptsClean(it.source, dst);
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

export function applyPlan(plan, targetDir) {
  const made = [];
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
    } else if (f.source === 'generate:roster') writeFileSync(dst, rosterMd(plan.mode, plan.members, [], { fullAccess: plan.fullAccess }));
    else if (f.source === 'gitignore:guard') ensureTargetGitignore(targetDir, { mode: plan.mode });
    else if (f.source.startsWith('text:')) writeFileSync(dst, LEDGER_HEADERS[basename(dst)] ?? '');
    else if (f.path === 'scripts') copyScriptsClean(f.source, dst);
    else cpSync(f.source, dst, { recursive: true });
    made.push(f.path);
  }
  // S 与 M 模式项目统一登记至总台注册表（S 模式由总台直调工具箱 watchdog，不复制 scripts/）
  registerWatchdogProject(targetDir, { mode: plan.mode });
  return made;
}

export function validateTree(targetDir, mode) {
  const expect = ['AGENTS.md', 'CLAUDE.md', '.gitignore', 'repo', 'ledger/roster.md', 'ledger/tasks.md', 'ledger/log.md',
    'ledger/decisions.md', 'ledger/gotchas.md', 'ledger/issues.md', 'ledger/params.md',
    'ledger/experiments.md', 'ledger/research.md', 'ledger/archive/.keep',
    'work/stages/_template/contract.md', 'work/stages/_template/execution.md',
    '.agents/skills/codinghub-discipline/SKILL.md'];
  if (mode === 'M') expect.push('work/stages/_template/submission.md', 'scripts/send.mjs', 'scripts/protocol.mjs', 'scripts/revive.mjs', 'scripts/hc.mjs', 'scripts/engines.json', 'scripts/engines.mjs', 'scripts/registry.mjs', 'scripts/watchdog.mjs', 'scripts/watchdog-start.mjs', 'scripts/watchdog-stop.mjs', '.agents/skills/codinghub-leader/SKILL.md', '.agents/skills/codinghub-supervisor/SKILL.md', 'work/coordination/README.md', 'work/status/README.md', 'work/verification/README.md');
  const missing = expect.filter((p) => !existsSync(join(targetDir, p)));
  const roster = readFileSync(join(targetDir, 'ledger/roster.md'), 'utf8');
  const modeOk = roster.includes(`mode: ${mode}`);
  return { ok: missing.length === 0 && modeOk, missing, modeOk };
}

// ---------- CLI ----------
if (process.argv[1] && process.argv[1].endsWith('scaffold.mjs')) {
  const opts = { mode: 'S' };
  for (let i = 2; i < process.argv.length; i++) {
    const a = process.argv[i];
    if (a === '--apply' || a === '--sync') opts[a.slice(2)] = true;
    else if (a.startsWith('--')) {
      const key = a.replace(/^--/, '').replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      opts[key] = process.argv[++i];
    }
  }
  opts.targetDir = opts.dir;
  if (opts.fullAccess !== undefined) opts.fullAccess = opts.fullAccess !== 'false';
  if (opts.sync) {
    if (!opts.targetDir) { console.error('✗ 缺少 --dir'); process.exit(2); }
    const sp = buildSyncPlan(opts.targetDir);
    if (sp.missing) { console.error(`✗ ${sp.reason}`); process.exit(3); }
    console.log(`同步计划（mode ${sp.mode}，${sp.items.length} 项，不动 ledger/ 与 work/）：`);
    for (const it of sp.items) console.log(`  ${it.path}`);
    if (!opts.apply) { console.log('\n（干跑——加 --apply 覆盖同步）'); process.exit(0); }
    const updated = applySyncPlan(sp, opts.targetDir);
    console.log(`\n✓ 已同步 ${updated.length} 项`);
    process.exit(0);
  }
  opts.mode = (opts.mode ?? 'S').toUpperCase();
  let plan;
  try {
    plan = buildPlan(opts);
  } catch (e) {
    console.error(`✗ ${e.message}`);
    process.exit(/缺少|--/.test(e.message) ? 2 : 4);
  }
  if (plan.unsafe) {
    console.error(`✗ 保护门：${plan.reason}`);
    process.exit(3);
  }
  console.log(`计划（mode ${plan.mode}，${plan.files.length} 项）：`);
  for (const f of plan.files) console.log(`  ${f.path}${f.note ? '  # ' + f.note : ''}`);
  if (!opts.apply) {
    console.log('\n（干跑——加 --apply 落盘）');
    process.exit(0);
  }
  mkdirSync(opts.targetDir, { recursive: true });
  const made = applyPlan(plan, opts.targetDir);
  const v = validateTree(opts.targetDir, opts.mode);
  console.log(`\n已落盘 ${made.length} 项；回读校验：${v.ok ? '✓ 全过' : '✗ ' + JSON.stringify({ missing: v.missing, modeOk: v.modeOk })}`);
  process.exit(v.ok ? 0 : 4);
}
