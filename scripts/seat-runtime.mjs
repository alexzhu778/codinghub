#!/usr/bin/env node
// 席位模型/档位只读轮询（阶段 138 · S4 / T585 / I-297）——探测活席位当前会话的运行时配置，
// 结果原子落盘 `<项目>/work/runtime/seat-runtime.json`，供 `codinghub who` 展示（绝不回写 roster.md）。
//
// 契约：
//   · 只读画面（hc read）与会话记录（transcript/settings/fgArgv）；复用 engines.mjs 的
//     `resolveResumeRuntimeConfig`（其内走 `extractSessionRuntimeConfig`），不写新解析；
//     绝不向终端发送任何字符、绝不调用模型；
//   · 读不到时保留上次 model/effort 与原 readAt；nativeId 已变则旧值作废
//     （新会话当前读不到时 model/effort 置空、readAt 置空，不沿用旧会话数据）；
//   · 单个项目失败不影响其他项目（pollAll 逐项目隔离失败）；
//   · import 零副作用，CLI 走 IS_MAIN 守卫；原子写（临时文件 + renameSync）。
//
// 用法：
//   node scripts/seat-runtime.mjs --project-root <dir>
//   node scripts/seat-runtime.mjs --all [--registry-file <path>]

import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { resolveResumeRuntimeConfig } from './engines.mjs';
import { hc, hcGet } from './hc.mjs';
import { readRegistry } from './registry.mjs';
import { parseRosterContent } from './roster.mjs';
import { assertWritableRoot } from './test-guard.mjs';

const PLACEHOLDER_TOKENS = new Set(['—', '-', '–', '']);

function cleanText(raw) {
  if (typeof raw !== 'string') return null;
  const text = raw.trim();
  if (!text || PLACEHOLDER_TOKENS.has(text)) return null;
  return text;
}

function cleanScalar(raw) {
  if (typeof raw === 'string') return cleanText(raw);
  if (typeof raw === 'number' && Number.isFinite(raw)) return String(raw);
  return null;
}

/** seat-runtime.json 落盘路径（项目维度，固定形态）。 */
export function getSeatRuntimePath(projectRoot) {
  return join(resolve(String(projectRoot ?? '')), 'work', 'runtime', 'seat-runtime.json');
}

function sanitizeRuntimeEntry(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  return {
    model: cleanScalar(raw.model),
    effort: cleanScalar(raw.effort),
    readAt: cleanScalar(raw.readAt),
    nativeId: cleanScalar(raw.nativeId),
  };
}

/** 读取既有 seat-runtime.json 的 members 映射；文件缺失/损坏一律回落空映射（不抛错）。 */
export function readSeatRuntimeMembers(projectRoot) {
  try {
    const parsed = JSON.parse(readFileSync(getSeatRuntimePath(projectRoot), 'utf8'));
    const out = {};
    const members = parsed?.members && typeof parsed.members === 'object' && !Array.isArray(parsed.members)
      ? parsed.members
      : {};
    for (const [name, raw] of Object.entries(members)) {
      const entry = sanitizeRuntimeEntry(raw);
      if (entry) out[name] = entry;
    }
    return out;
  } catch {
    return {};
  }
}

/**
 * 纯函数：合并「本轮读数」与「上次落盘值」，产出新的成员运行时条目。
 * - 本轮任一项读到（model/effort 非空）→ readAt 刷新为 nowIso，缺项在同 nativeId 时保留上次值；
 * - 本轮全空且 nativeId 未变（prev 与 current 同）→ 保留上次 model/effort/readAt 原样；
 * - nativeId 已变（或无上次值）且全空 → model/effort/readAt 置空，nativeId 记当前值（旧值作废）。
 */
export function mergeMemberRuntime({ prev = null, currentNativeId = null, fresh = null, nowIso = null } = {}) {
  const currentNative = cleanScalar(currentNativeId);
  const prevEntry = sanitizeRuntimeEntry(prev);
  const freshModel = cleanScalar(fresh?.model);
  const freshEffort = cleanScalar(fresh?.effort);
  const readAtNow = cleanScalar(nowIso);
  const sameNative = Boolean(prevEntry) && prevEntry.nativeId === currentNative;

  if (freshModel || freshEffort) {
    return {
      model: freshModel ?? (sameNative ? prevEntry.model : null),
      effort: freshEffort ?? (sameNative ? prevEntry.effort : null),
      readAt: readAtNow,
      nativeId: currentNative,
    };
  }
  if (prevEntry && sameNative) {
    return { ...prevEntry };
  }
  return { model: null, effort: null, readAt: null, nativeId: currentNative };
}

/** 只读当前终端屏幕文本（hc read --json；失败静默为空）。绝不发送任何字符到终端。 */
export function readTerminalScreenText(term, opts = {}) {
  if (!term) return '';
  try {
    const hcImpl = typeof opts.hcImpl === 'function' ? opts.hcImpl : hc;
    const rd = hcImpl(['read', '--json', term], 5_000);
    if (!rd || rd.status !== 0) return '';
    let screen = rd.out || '';
    try {
      const j = JSON.parse(screen);
      if (j && typeof j.text === 'string') screen = j.text;
    } catch { /* plain text */ }
    return typeof screen === 'string' ? screen : '';
  } catch {
    return '';
  }
}

function resolveProbeForMember(member, roster, opts, hcGetImpl, readScreenImpl) {
  const name = cleanText(member?.name ?? member?.role);
  const engine = cleanText(member?.engine);
  const nativeId = cleanScalar(member?.nativeId);
  const hcTerm = cleanText(member?.hcTerm);
  const probe = {
    name,
    engine,
    nativeId,
    hcTerm,
    live: false,
    fgArgv: undefined,
    fgPid: null,
    termPid: null,
    cwd: undefined,
    home: undefined,
    configDir: undefined,
    jsonlPath: undefined,
    screenText: '',
  };
  try {
    let info = null;
    if (hcTerm && typeof hcGetImpl === 'function') {
      try { info = hcGetImpl(hcTerm); } catch { info = null; }
    }
    const live = Boolean(info && !info.error && info.state === 'live');
    probe.live = live;
    const labels = live && info.labels && typeof info.labels === 'object' ? info.labels : {};
    const seatEnv = (Array.isArray(roster?.seatEnvs) ? roster.seatEnvs : []).find((s) => {
      if (cleanText(s?.name) !== name) return false;
      // 与 seat-env.findPersistedSeatEnv 同口径：engine/nativeId 给定则严格比对
      if (engine && cleanText(s?.engine) && cleanText(s.engine) !== engine) return false;
      if (nativeId && cleanScalar(s?.nativeId) && cleanScalar(s.nativeId) !== nativeId) return false;
      return true;
    }) ?? null;

    if (live) {
      probe.fgArgv = info.fgArgv ?? undefined;
      probe.fgPid = Number.isInteger(Number(info.fgPid)) && Number(info.fgPid) > 0 ? Number(info.fgPid) : null;
      probe.termPid = Number.isInteger(Number(info.pid)) && Number(info.pid) > 0 ? Number(info.pid) : null;
      probe.cwd = cleanText(info.cwd) ?? undefined;
      probe.screenText = '';
      try {
        probe.screenText = typeof readScreenImpl === 'function' ? String(readScreenImpl(hcTerm) ?? '') : '';
      } catch { probe.screenText = ''; }
    }

    const agyHomeLabel = engine === 'agy'
      ? (cleanText(labels['codinghub.agy_home']) ?? null)
      : null;
    probe.home = agyHomeLabel
      || cleanText(seatEnv?.accountHome)
      || cleanText(member?.home)
      || undefined;

    const instanceDir = cleanText(labels['agent_panel.instance_dir']) || cleanText(seatEnv?.instanceDir);
    if (instanceDir && engine === 'claude') {
      const claudeDir = join(instanceDir, 'claude');
      if (existsSync(claudeDir)) probe.configDir = claudeDir;
    }
  } catch { /* 探测异常按空探针收口，由解析器降级 */ }

  // 测试夹具/调用方注入 seam：probeMember 返回值逐字段覆盖探针（画面/会话记录夹具走此路）。
  if (typeof opts.probeMember === 'function') {
    try {
      const extra = opts.probeMember(member, { ...probe }) ?? {};
      for (const key of ['fgArgv', 'fgPid', 'termPid', 'cwd', 'home', 'configDir', 'jsonlPath', 'screenText', 'procRoot']) {
        if (extra[key] !== undefined) probe[key] = extra[key];
      }
    } catch { /* 注入探针异常不阻断轮询 */ }
  }
  return probe;
}

function writeSeatRuntimeAtomic(projectRoot, payload) {
  const target = getSeatRuntimePath(projectRoot);
  mkdirSync(dirname(target), { recursive: true });
  const tmp = join(
    dirname(target),
    `.${basename(target)}.tmp-${process.pid}-${Date.now()}`,
  );
  writeFileSync(tmp, `${JSON.stringify(payload, null, 2)}\n`);
  renameSync(tmp, target);
  return target;
}

/**
 * 轮询单个项目的全部在职席位运行时配置并原子落盘。
 * opts: { now, hcGetImpl, readScreenImpl, resolveRuntimeImpl, probeMember, parseRosterImpl, homeDir, procRoot }
 * 恒不抛错：返回 { ok, projectRoot, updatedAt, count, changed, members, error? }。
 */
export function pollProjectSeatRuntime(projectRoot, opts = {}) {
  const result = { ok: false, projectRoot: null, updatedAt: null, count: 0, changed: false, members: {} };
  try {
    const root = resolve(String(projectRoot ?? ''));
    result.projectRoot = root;
    assertWritableRoot(root, 'pollProjectSeatRuntime', opts.env ?? process.env);
    const rosterPath = join(root, 'ledger', 'roster.md');
    const rosterText = readFileSync(rosterPath, 'utf8');
    const homeDir = opts.homeDir || homedir();
    const roster = typeof opts.parseRosterImpl === 'function'
      ? opts.parseRosterImpl(rosterText, root)
      : parseRosterContent(rosterText, { includeHuman: true, requireEngine: false, homeDir });
    const nowFn = typeof opts.now === 'function' ? opts.now : () => new Date();
    const nowValue = nowFn();
    const nowIso = nowValue instanceof Date
      ? nowValue.toISOString()
      : (typeof nowValue === 'number' ? new Date(nowValue).toISOString() : String(nowValue));
    result.updatedAt = nowIso;

    const hcGetImpl = opts.hcGetImpl ?? opts.hcGet ?? hcGet;
    const readScreenImpl = opts.readScreenImpl
      ?? ((term) => readTerminalScreenText(term, { hcImpl: opts.hcImpl }));
    const resolveImpl = typeof opts.resolveRuntimeImpl === 'function'
      ? opts.resolveRuntimeImpl
      : resolveResumeRuntimeConfig;
    const procRoot = opts.procRoot || '/proc';

    const prevMembers = readSeatRuntimeMembers(root);
    const nextMembers = {};
    const seen = new Set();
    for (const member of Array.isArray(roster?.members) ? roster.members : []) {
      const name = cleanText(member?.name ?? member?.role);
      if (!name || name === 'human' || seen.has(name)) continue;
      seen.add(name);
      const engine = cleanText(member?.engine);
      const currentNativeId = cleanScalar(member?.nativeId);
      let fresh = { model: null, effort: null };
      if (engine) {
        try {
          const probe = resolveProbeForMember(member, roster, opts, hcGetImpl, readScreenImpl);
          // C626 #5：终端不在线一律按读不到处理（绝不退到设置文件误刷新 readAt），保留上次值与原时间。
          if (probe.live) {
            const runtime = resolveImpl(engine, {
              nativeId: probe.nativeId,
              fgArgv: probe.fgArgv,
              fgPid: probe.fgPid,
              termPid: probe.termPid,
              cwd: probe.cwd,
              home: probe.home,
              configDir: probe.configDir,
              jsonlPath: probe.jsonlPath,
              screenText: probe.screenText,
              procRoot: probe.procRoot || procRoot,
            });
            fresh = {
              model: cleanScalar(runtime?.model),
              effort: cleanScalar(runtime?.effort),
            };
          }
        } catch {
          fresh = { model: null, effort: null };
        }
      }
      nextMembers[name] = mergeMemberRuntime({
        prev: prevMembers[name] ?? null,
        currentNativeId,
        fresh,
        nowIso,
      });
    }

    const payload = { updatedAt: nowIso, members: nextMembers };
    const changed = JSON.stringify(payload.members) !== JSON.stringify(prevMembers);
    writeSeatRuntimeAtomic(root, payload);
    result.ok = true;
    result.changed = changed;
    result.count = Object.keys(nextMembers).length;
    result.members = nextMembers;
    return result;
  } catch (e) {
    result.error = e?.message ?? String(e);
    return result;
  }
}

/**
 * 遍历总台注册表内所有存在且含 ledger/roster.md 的项目逐个轮询；
 * 单项目失败只记录不阻断其余项目。opts 同 pollProjectSeatRuntime，另支持 registryFile。
 */
export function pollAllProjectsSeatRuntime(opts = {}) {
  const projectResults = [];
  try {
    const registry = readRegistry(opts.registryFile || opts.registryPath || undefined);
    for (const project of registry.projects || []) {
      const dir = typeof project?.dir === 'string' ? project.dir.trim() : '';
      if (!dir || !existsSync(dir) || !existsSync(join(dir, 'ledger', 'roster.md'))) continue;
      let r;
      try {
        r = pollProjectSeatRuntime(dir, opts);
      } catch (e) {
        r = { ok: false, projectRoot: dir, count: 0, changed: false, members: {}, error: e?.message ?? String(e) };
      }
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

// ---------- CLI ----------

const IS_MAIN = (() => {
  try {
    return Boolean(process.argv[1]) && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
  } catch {
    return false;
  }
})();

if (IS_MAIN) {
  const usageText = '用法：node scripts/seat-runtime.mjs --project-root <dir> ｜ node scripts/seat-runtime.mjs --all [--registry-file <path>]';
  const args = process.argv.slice(2);
  let projectRoot = null;
  let all = false;
  let registryFile = undefined;
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--project-root') {
      if (i + 1 >= args.length) { console.error('--project-root 缺少路径'); process.exit(2); }
      projectRoot = args[++i];
    } else if (args[i] === '--all') {
      all = true;
    } else if (args[i] === '--registry-file') {
      if (i + 1 >= args.length) { console.error('--registry-file 缺少路径'); process.exit(2); }
      registryFile = args[++i];
    } else if (args[i] === '--help' || args[i] === '-h') {
      console.log(usageText);
      process.exit(0);
    } else {
      console.error(`未知选项: ${args[i]}`);
      process.exit(2);
    }
  }

  if (all) {
    const res = pollAllProjectsSeatRuntime(registryFile ? { registryFile } : {});
    for (const p of res.projects) {
      const detail = p.changed ? `已更新 ${p.count} 条` : `无变动（${p.count} 条）`;
      console.log(`${p.ok ? '✓' : '✗'} ${p.root}：${detail}${p.error ? ` | ${p.error}` : ''}`);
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
    console.error(`未找到项目根（ledger/roster.md）: ${root}`);
    process.exit(3);
  }
  const res = pollProjectSeatRuntime(root);
  const detail = res.changed ? `已更新 ${res.count} 条` : `无变动（${res.count} 条）`;
  console.log(`${res.ok ? '✓' : '✗'} ${root}：${detail}${res.error ? ` | ${res.error}` : ''}`);
  process.exit(res.ok ? 0 : 1);
}
