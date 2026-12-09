#!/usr/bin/env node
// 席位账户环境持久化（阶段 098 S1）——探测活席位实况、同步 `ledger/roster.md` 的 `## 席位环境`。
//
// 契约：
//   · 单一纯模块，供 rotate / revive / watchdog / initializer 共用；import 零副作用，CLI 走 IS_MAIN 守卫；
//   · 只记录总台注册表登记且目录存在、含 ledger/roster.md 的项目内 `## 成员` 中的在职非 human 席位；
//   · 死壳/关机/探测失败一律返回 null 且绝不抹除既有有效持久化记录；
//   · 任何写 roster.md 均经 upsertRosterSeatEnv（内部 assertWritableRoot 守卫），测试态不写穿真实项目；
//   · 路径以宿主机家目录缩写为 `~` 写出，读取时统一展开；零硬编码个人绝对家目录。
//
// 用法：
//   node scripts/seat-env.mjs --project-root <dir>
//   node scripts/seat-env.mjs --all

import { existsSync, readFileSync, realpathSync, statSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, isAbsolute, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { readProcEnvVar } from './engines.mjs';
import { hc, hcGet } from './hc.mjs';
import { readRegistry } from './registry.mjs';
import { expandTilde, parseRosterContent, upsertRosterSeatEnv } from './roster.mjs';
import { assertWritableRoot } from './test-guard.mjs';
import { formatLang, pickLang, resolveCliLang } from './cli-i18n.mjs';

const DEFAULT_PROC_ROOT = '/proc';

function cleanText(raw) {
  const s = typeof raw === 'string' ? raw.trim() : '';
  if (!s || s === '—' || s === '-') return null;
  return s;
}

function toArgvText(raw) {
  if (Array.isArray(raw)) return raw.map((x) => String(x ?? '')).join(' ');
  return String(raw ?? '');
}

function readLiveProcHome(pid, opts = {}) {
  const n = Number(pid);
  if (!Number.isInteger(n) || n <= 0) return null;
  const procRoot = opts.procRoot || DEFAULT_PROC_ROOT;
  let value = null;
  try {
    value = typeof opts.readProcEnvVar === 'function'
      ? opts.readProcEnvVar(n, 'HOME', procRoot)
      : readProcEnvVar(n, 'HOME', procRoot);
  } catch {
    value = null;
  }
  const home = typeof value === 'string' ? value.trim() : '';
  return home && isAbsolute(home) ? home : null;
}

/** 从 labels / argv / fgArgv 解析隔离实例目录（必须真实存在 run-session.sh）。 */
function resolveInstanceDir(info, opts = {}) {
  const labels = info?.labels && typeof info.labels === 'object' ? info.labels : {};
  const homeDir = opts.homeDir || homedir();
  const labelled = cleanText(labels['agent_panel.instance_dir']);
  if (labelled) {
    const dir = expandTilde(labelled, homeDir);
    if (dir && existsSync(join(dir, 'run-session.sh'))) return dir;
  }
  const haystack = `${toArgvText(info?.argv)} ${toArgvText(info?.fgArgv)}`;
  const re = /(\/[^\s'"`]+run-session\.sh)\b/g;
  for (;;) {
    const m = re.exec(haystack);
    if (!m) break;
    if (existsSync(m[1])) return dirname(m[1]);
  }
  return null;
}

/**
 * 探测某活席位的真实环境。
 * `hcTermInfo` 缺失 / error / 非 live ⇒ null（调用方必须保留既有持久化记录）。
 * 返回 `{ name, engine, nativeId, accountHome, instanceDir }`；无对应目录记 null。
 */
export function probeLiveSeatEnv(member, hcTermInfo, opts = {}) {
  try {
    if (!member || typeof member !== 'object') return null;
    if (!hcTermInfo || hcTermInfo.error || hcTermInfo.state !== 'live') return null;
    const name = cleanText(member.name ?? member.role);
    if (!name || name === 'human') return null;

    const engine = cleanText(member.engine);
    const nativeId = cleanText(member.nativeId);
    const homeDir = opts.homeDir || homedir();
    const labels = hcTermInfo.labels && typeof hcTermInfo.labels === 'object' ? hcTermInfo.labels : {};
    const instanceDir = resolveInstanceDir(hcTermInfo, { homeDir });

    let accountHome = null;
    if (!instanceDir) {
      const agyLabel = cleanText(labels['codinghub.agy_home']);
      const accountLabel = cleanText(labels['agent_panel.account_home']);
      if (engine === 'agy') {
        // 优先存活前台进程 /proc/<fgPid>/environ 的 HOME，其次 codinghub.agy_home 标签。
        accountHome = readLiveProcHome(hcTermInfo.fgPid, opts) || agyLabel;
      } else {
        accountHome = agyLabel || accountLabel;
      }
    }

    return { name, engine: engine ?? '—', nativeId: nativeId ?? '—', accountHome, instanceDir };
  } catch {
    return null;
  }
}

function invokeLabelSetter(fn, term, key, value) {
  try {
    let ret;
    if (fn.length <= 1) ret = fn(['label', term, `${key}=${value}`]);
    else if (fn.length === 2) ret = fn(term, `${key}=${value}`);
    else ret = fn(term, key, value);
    if (ret === false) return { ok: false, error: 'label setter returned false' };
    if (ret && typeof ret === 'object') {
      if (ret.ok === false || (ret.status !== undefined && ret.status !== 0)) {
        return { ok: false, error: ret.error || ret.reason || 'label setter failed' };
      }
    }
    return { ok: true };
  } catch (e) {
    return { ok: false, error: e?.message ?? String(e) };
  }
}

function setSeatLabel(term, key, value, opts = {}) {
  if (typeof opts.setLabel === 'function') return invokeLabelSetter(opts.setLabel, term, key, value);
  if (typeof opts.hcLabel === 'function') return invokeLabelSetter(opts.hcLabel, term, key, value);
  try {
    const r = hc(['label', term, `${key}=${value}`], 15_000);
    if (!r || r.status !== 0) return { ok: false, error: String(r?.err || r?.out || r?.error || 'hc label failed').slice(0, 160) };
    return { ok: true };
  } catch (e) {
    return { ok: false, error: e?.message ?? String(e) };
  }
}

function readRosterForSync(projectRoot, homeDir) {
  const rp = join(projectRoot, 'ledger', 'roster.md');
  const text = readFileSync(rp, 'utf8');
  return parseRosterContent(text, { includeHuman: true, homeDir });
}

/**
 * 探测并同步单个项目的 `## 席位环境`。
 * 仅当与现行章节存在真实差异（或存在离职残留行需清）时原子回写；无变动零写盘。
 * 顺带把活 agy 席位 /proc HOME 与 `codinghub.agy_home` 标签不符处校准（opts.setLabel / opts.hcLabel / hc label）。
 */
export function syncProjectSeatEnv(projectRoot, opts = {}) {
  const result = { ok: false, changed: false, count: 0, seats: [], labelsUpdated: [] };
  try {
    const root = resolve(String(projectRoot ?? ''));
    assertWritableRoot(root, 'syncProjectSeatEnv');
    const homeDir = opts.homeDir || homedir();
    const procRoot = opts.procRoot || DEFAULT_PROC_ROOT;
    const getFn = typeof opts.hcGet === 'function' ? opts.hcGet : hcGet;
    const roster = readRosterForSync(root, homeDir);
    const persistedByName = new Map();
    for (const s of roster.seatEnvs || []) {
      const n = cleanText(s?.name);
      if (n) persistedByName.set(n, s);
    }

    const entries = [];
    const seen = new Set();
    for (const member of roster.members) {
      const name = cleanText(member?.name ?? member?.role);
      if (!name || name === 'human' || seen.has(name)) continue;
      const term = cleanText(member.hcTerm);
      if (!term) continue; // 未分配终端：不探测、不清既有记录
      seen.add(name);

      let info = null;
      try {
        info = getFn(term);
      } catch {
        info = null;
      }
      if (!info || info.error || info.state !== 'live') continue; // 死壳/关机：保留既有记录

      if (member.engine === 'agy') {
        const labels = info.labels && typeof info.labels === 'object' ? info.labels : {};
        const envHome = readLiveProcHome(info.fgPid, { ...opts, procRoot });
        const cur = cleanText(labels['codinghub.agy_home']);
        if (envHome && envHome !== cur) {
          const set = setSeatLabel(term, 'codinghub.agy_home', envHome, opts);
          if (set.ok) result.labelsUpdated.push({ term, from: cur, to: envHome });
          else result.labelError = set.error;
        }
      }

      const probed = probeLiveSeatEnv(member, info, { homeDir, procRoot, readProcEnvVar: opts.readProcEnvVar });
      if (!probed) continue;
      if (!probed.accountHome && !probed.instanceDir) {
        // 活席但实测不到目录：同引擎保留既有目录、仅同步 nativeId；异引擎显式清掉过时行。
        const prev = persistedByName.get(name);
        if (!prev) continue;
        const liveEngine = cleanText(member.engine);
        const liveNativeId = cleanText(member.nativeId);
        if (liveEngine && cleanText(prev.engine) !== liveEngine) {
          entries.push({ ...probed, engine: liveEngine, nativeId: liveNativeId ?? probed.nativeId });
        } else {
          entries.push({
            name,
            engine: liveEngine ?? cleanText(prev.engine) ?? probed.engine,
            nativeId: liveNativeId ?? cleanText(prev.nativeId) ?? probed.nativeId,
            accountHome: prev.accountHome ?? null,
            instanceDir: prev.instanceDir ?? null,
          });
        }
        continue;
      }
      entries.push(probed);
    }

    const written = upsertRosterSeatEnv(root, entries, { homeDir });
    result.ok = written.ok === true;
    result.changed = written.changed === true;
    result.count = Number.isInteger(written.count) ? written.count : 0;
    result.seats = entries;
    if (written.error) result.error = written.error;
    return result;
  } catch (e) {
    result.error = e?.message ?? String(e);
    return result;
  }
}

/**
 * 遍历总台注册表内所有存在且含 ledger/roster.md 的项目，逐个同步席位环境。
 * 单项目失败不阻断其余项目；`opts.registryFile` 可注入隔离注册表。
 */
export function syncAllActiveProjectsSeatEnv(opts = {}) {
  const projectResults = [];
  try {
    const registryFile = opts.registryFile || opts.registryPath || undefined;
    const registry = readRegistry(registryFile);
    for (const project of registry.projects || []) {
      const dir = typeof project?.dir === 'string' ? project.dir.trim() : '';
      if (!dir || !existsSync(dir) || !existsSync(join(dir, 'ledger', 'roster.md'))) continue;
      const r = syncProjectSeatEnv(dir, opts);
      projectResults.push({ root: dir, ...r });
    }
    return {
      ok: projectResults.every((r) => r.ok),
      changed: projectResults.some((r) => r.changed),
      count: projectResults.reduce((sum, r) => sum + (Number(r.count) || 0), 0),
      projects: projectResults,
    };
  } catch (e) {
    return { ok: false, changed: false, count: 0, projects: projectResults, error: e?.message ?? String(e) };
  }
}

function seatEnvSource(rosterOrRoot, homeDir) {
  if (typeof rosterOrRoot === 'string') {
    const raw = rosterOrRoot.trim();
    if (!raw) return null;
    const rosterPath = join(raw, 'ledger', 'roster.md');
    if (existsSync(rosterPath)) {
      return parseRosterContent(readFileSync(rosterPath, 'utf8'), { includeHuman: true, homeDir }).seatEnvs;
    }
    if (existsSync(raw)) {
      try {
        if (statSync(raw).isFile()) {
          return parseRosterContent(readFileSync(raw, 'utf8'), { includeHuman: true, homeDir }).seatEnvs;
        }
      } catch { /* 继续按文本解析 */ }
    }
    if (raw.includes('\n') || raw.includes('## ')) {
      return parseRosterContent(raw, { includeHuman: true, homeDir }).seatEnvs;
    }
    return [];
  }
  if (rosterOrRoot && typeof rosterOrRoot === 'object') {
    if (Array.isArray(rosterOrRoot.seatEnvs)) return rosterOrRoot.seatEnvs;
    if (Array.isArray(rosterOrRoot.seat_envs)) return rosterOrRoot.seat_envs;
  }
  return null;
}

/**
 * 按名字查找持久化席位环境；调用方传入 engine / nativeId 时严格比对相等（不匹配返回 null 防旧账串号）。
 * `rosterOrRoot` 可为项目根、roster.md 路径、roster 内容文本或含 seatEnvs 的 roster 对象。
 */
export function findPersistedSeatEnv(rosterOrRoot, role, { engine, nativeId, homeDir } = {}) {
  const name = cleanText(role);
  if (!name || name === 'human') return null;
  let seatEnvs = null;
  try {
    seatEnvs = seatEnvSource(rosterOrRoot, homeDir || homedir());
  } catch {
    return null;
  }
  if (!Array.isArray(seatEnvs)) return null;
  const hit = seatEnvs.find((s) => cleanText(s?.name) === name);
  if (!hit) return null;
  if (engine != null && String(hit.engine ?? '') !== String(engine)) return null;
  if (nativeId != null && String(hit.nativeId ?? '') !== String(nativeId)) return null;
  return hit;
}

// ---------- CLI ----------

const IS_MAIN = (() => {
  try {
    return Boolean(process.argv[1]) && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url);
  } catch {
    return false;
  }
})();

if (IS_MAIN) {
  const { lang } = resolveCliLang({ env: process.env });
  const usageText = pickLang(
    lang,
    '用法：node scripts/seat-env.mjs --project-root <dir> ｜ node scripts/seat-env.mjs --all',
    'Usage: codinghub seat-env --project-root <dir> | codinghub seat-env --all',
  );
  const args = process.argv.slice(2);
  let projectRoot = null;
  let all = false;
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--project-root') {
      if (i + 1 >= args.length) {
        console.error(pickLang(lang, '--project-root 缺少路径', '--project-root requires a path'));
        process.exit(2);
      }
      projectRoot = args[++i];
    } else if (args[i] === '--all') {
      all = true;
    } else if (args[i] === '--help' || args[i] === '-h') {
      console.log(usageText);
      process.exit(0);
    } else {
      console.error(formatLang(lang, '未知选项: {opt}', 'Unknown option: {opt}', { opt: args[i] }));
      process.exit(2);
    }
  }

  if (all) {
    const res = syncAllActiveProjectsSeatEnv();
    for (const p of res.projects) {
      const detail = p.changed
        ? formatLang(lang, '已更新 {n} 条', 'updated {n} entries', { n: p.count })
        : formatLang(lang, '无变动（{n} 条）', 'unchanged ({n} entries)', { n: p.count });
      console.log(`${p.ok ? '✓' : '✗'} ${p.root}${pickLang(lang, '：', ': ')}${detail}${p.error ? ` | ${p.error}` : ''}`);
    }
    if (res.error) console.error(`✗ ${res.error}`);
    process.exit(res.ok ? 0 : 1);
  }

  if (!projectRoot) {
    console.error(usageText);
    process.exit(2);
  }
  const root = resolve(projectRoot);
  if (!existsSync(join(root, 'ledger', 'roster.md'))) {
    console.error(formatLang(lang, '未找到项目根（ledger/roster.md）: {root}', 'Project root (ledger/roster.md) not found: {root}', { root }));
    process.exit(3);
  }
  const res = syncProjectSeatEnv(root);
  const detail = res.changed
    ? formatLang(lang, '已更新 {n} 条', 'updated {n} entries', { n: res.count })
    : formatLang(lang, '无变动（{n} 条）', 'unchanged ({n} entries)', { n: res.count });
  const labelExtra = res.labelsUpdated.length
    ? formatLang(lang, '；校准标签 {n} 个', '; calibrated {n} labels', { n: res.labelsUpdated.length })
    : '';
  console.log(`${res.ok ? '✓' : '✗'} ${root}${pickLang(lang, '：', ': ')}${detail}${labelExtra}${res.error ? ` | ${res.error}` : ''}`);
  process.exit(res.ok ? 0 : 1);
}
