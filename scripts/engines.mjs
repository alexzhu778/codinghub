// 双分类引擎注册表读取与通用原语（T027 / R9）
// 统一由 initializer（sessions/render/scaffold）与 scripts（revive/watchdog）消费：
//   - herdrNative：由 hc 原生识别 `agent` 与 OSC 7501 状态（claude / codex / agy …）
//   - customShell：运行在 shell 终端内的 CLI，按 matchArgv / screenRules / sessionStore 通用识别

import { closeSync, existsSync, fstatSync, openSync, readFileSync, readSync, readdirSync, readlinkSync, realpathSync, statSync } from 'node:fs';
import { createRequire } from 'node:module';
import { homedir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url));
const REGISTRY_PATH = join(HERE, 'engines.json');
const require = createRequire(import.meta.url);

let _cached = null;
let _sqliteMod = null;

function getSqlite() {
  if (!_sqliteMod) _sqliteMod = require('node:sqlite'); // 懒加载：非 SQLite 引擎零 ExperimentalWarning 噪音
  return _sqliteMod;
}

export function expandTilde(p) {
  if (!p) return p;
  if (p === '~') return homedir();
  return p.startsWith('~/') ? join(homedir(), p.slice(2)) : p;
}

function safeIdent(name) {
  if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(String(name ?? ''))) {
    throw new Error(`非法 SQL 标识符: ${name}`);
  }
  return `"${name}"`;
}

export function loadEngines() {
  if (_cached) return _cached;
  const raw = JSON.parse(readFileSync(REGISTRY_PATH, 'utf8'));
  const engines = raw.engines || {};
  const byHcAgent = new Map();
  const compiled = {};
  for (const [id, spec] of Object.entries(engines)) {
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
    compiled[id] = { id, ...spec, argvRe, argvIdRe, screenRules };
    if (spec.kind === 'herdrNative' && spec.hcAgent) {
      byHcAgent.set(spec.hcAgent, id);
      for (const alias of Array.isArray(spec.hcAgentAliases) ? spec.hcAgentAliases : []) {
        if (alias && !byHcAgent.has(alias)) byHcAgent.set(alias, id); // hcAgentAliases：别名（如 kimi → kimi-code）同指一引擎
      }
    }
  }
  _cached = { engines: compiled, byHcAgent };
  return _cached;
}

export function getEngineSpec(engine) {
  if (!engine) return null;
  return loadEngines().engines[engine] ?? null;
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

export function extractIdFromArgv(engine, fgArgv) {
  const spec = getEngineSpec(engine);
  if (!spec?.argvIdRe || !fgArgv) return null;
  const m = spec.argvIdRe.exec(String(fgArgv));
  return m?.[1] ?? null;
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
function readKimiIndexRows(store) {
  const idxFile = store.indexFile ? expandTilde(store.indexFile) : join(expandTilde(store.homeDir || '~/.kimi-code'), 'session_index.jsonl');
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
      const j = readClaudeSessionJsonByPid(store.sessionsDir, ctx.pid);
      if (j?.sessionId) return { nativeId: j.sessionId, how: 'pid注册表精确' };
      return { nativeId: '?', how: 'claude 注册表未命中' };
    }

    if (store.type === 'codexRollout') {
      // 1) 优先从 /proc/<pid>/fd 反查当前打开的 rollout jsonl（零磁盘遍历）
      if (ctx.pid) {
        const fdId = findProcOpenFileMatch(
          ctx.pid,
          (t) => /rollout-.*?([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$/i.exec(t)?.[1] ?? null,
          ctx.procRoot || '/proc'
        );
        if (fdId) return { nativeId: fdId, how: 'proc fd rollout精确' };
      }
      // 2) 回退只读前 8KiB 首行匹配 cwd（避免整文件读入大 jsonl）
      const files = collectCodexRollouts(store.sessionsDir)
        .map((f) => ({ f, m: statSync(f).mtimeMs }))
        .sort((a, b) => b.m - a.m);
      for (const { f } of files.slice(0, 40)) {
        const first = readFileHeadUtf8(f, 8192).split('\n')[0];
        try {
          const meta = JSON.parse(first)?.payload;
          if (meta?.cwd === ctx.cwd) return { nativeId: meta.id ?? meta.session_id, how: 'rollout cwd 精确' };
        } catch { /* 坏行 */ }
      }
      return { nativeId: '?', how: 'rollout cwd 未命中' };
    }

    if (store.type === 'agyDb') {
      const dir = expandTilde(store.conversationsDir);
      // 1) 优先 /proc/<pid>/fd 精确反查进程当前打开的 <uuid>.db
      if (ctx.pid) {
        const fdUuid = findProcOpenFileMatch(
          ctx.pid,
          (t) => {
            if (!t.startsWith(dir + '/') || !t.endsWith('.db')) return null;
            const base = t.slice(dir.length + 1, -3);
            return /^[0-9a-f-]{8,}$/i.test(base) ? base : null;
          },
          ctx.procRoot || '/proc'
        );
        if (fdUuid) return { nativeId: fdUuid, how: 'proc fd db精确' };
      }
      // 2) 次优先只读查询 conversation_summaries.db（免扫大 db）
      if (store.summariesDb && ctx.cwd) {
        const sumId = lookupAgyIdFromSummariesDb(store.summariesDb, ctx.cwd);
        if (sumId) return { nativeId: sumId, how: 'summaries.db cwd 精确' };
      }
      // 3) 兜底：仅读最新 5 个 .db 头部 64KiB（杜绝全文件字节暴力扫）
      if (existsSync(dir) && ctx.cwd) {
        const dbs = readdirSync(dir)
          .filter((f) => f.endsWith('.db'))
          .map((f) => ({ f, m: statSync(join(dir, f)).mtimeMs }))
          .sort((a, b) => b.m - a.m);
        for (const { f } of dbs.slice(0, 5)) {
          const head = readFileHeadUtf8(join(dir, f), 65_536);
          if (head.includes(ctx.cwd)) return { nativeId: f.slice(0, -3), how: 'db 头部含 cwd（轻量启发式）' };
        }
      }
      return { nativeId: '?', how: 'agy db 未命中' };
    }

    if (store.type === 'sqlite') {
      const db = openSqliteRo(store.dbPath);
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
      const piSessEnv = ctx.pid ? readProcEnvVar(ctx.pid, 'PI_CODING_AGENT_SESSION_DIR', procRoot) : null;
      const piDirEnv = ctx.pid ? readProcEnvVar(ctx.pid, 'PI_CODING_AGENT_DIR', procRoot) : null;
      const candidateDirs = [];
      if (piSessEnv) candidateDirs.push(expandTilde(piSessEnv));
      if (piDirEnv) candidateDirs.push(join(expandTilde(piDirEnv), 'sessions'));
      candidateDirs.push(expandTilde(store.sessionsDir));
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
      return { nativeId: '?', how: 'pi sessions 未命中' };
    }
    if (store.type === 'kimiWire') {
      const homeDir = expandTilde(store.homeDir || '~/.kimi-code');
      const procRoot = ctx.procRoot || '/proc';
      const defaultLocksDir = store.locksDir ? expandTilde(store.locksDir) : join(homeDir, 'locks', 'sessions');
      // 0) PID 精确锁（I-065）：同 cwd 多个 Kimi 进程各有 <sessionId>.lock（JSON 可能仅含 pid）时按锁内 pid 唯一反查，
      //    绝不撞号。锁目录优先读 /proc/<pid>/environ 的 KIMI_CODE_HOME 隔离家，再恒带宿主默认锁目录（去重、不存在则跳过）。
      if (ctx.pid != null) {
        const isoHome = readProcEnvVar(ctx.pid, 'KIMI_CODE_HOME', procRoot);
        const candidateDirs = [];
        if (isoHome) candidateDirs.push(join(expandTilde(isoHome), 'locks', 'sessions'));
        candidateDirs.push(defaultLocksDir);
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
      // 3) 兑底：session_index.jsonl 按 workDir=cwd 过滤后按 state.json mtime 降序
      if (ctx.cwd) {
        const statMs = (p) => { try { return statSync(p).mtimeMs; } catch { return 0; } };
        const hits = readKimiIndexRows(store)
          .filter((r) => r.workDir === ctx.cwd)
          .map((r) => ({ ...r, m: statMs(join(r.sessionDir, 'state.json')) }))
          .filter((r) => r.m > 0)
          .sort((a, b) => b.m - a.m);
        if (hits.length) return { nativeId: hits[0].sessionId, how: 'index cwd 降序兑底' };
      }
      return { nativeId: '?', how: 'kimi 会话未命中' };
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
      return existsSync(join(expandTilde(store.conversationsDir), `${nativeId}.db`));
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
 */
export function listEngineSessionIds(engine, opts = {}) {
  const out = new Set();
  try {
    const store = getEngineSpec(engine)?.sessionStore;
    if (!store) return out;
    if (store.type === 'codexRollout') {
      for (const f of collectCodexRollouts(store.sessionsDir)) {
        const m = /([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$/i.exec(f);
        if (m?.[1]) out.add(m[1]);
        const first = readFileHeadUtf8(f, 8192).split('\n')[0];
        try {
          const meta = JSON.parse(first)?.payload;
          const id = meta?.id ?? meta?.session_id;
          if (typeof id === 'string' && id.trim()) out.add(id.trim());
        } catch { /* 坏行跳过 */ }
      }
    } else if (store.type === 'claudeJson') {
      const projectDirs = [];
      if (opts.claudeConfigDir) projectDirs.push(join(expandTilde(opts.claudeConfigDir), 'projects'));
      projectDirs.push(expandTilde(store.projectsDir));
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
      let files;
      try { files = readdirSync(expandTilde(store.conversationsDir)); } catch { return out; }
      for (const f of files) {
        const m = /^(.+)\.db$/.exec(f);
        if (m?.[1]) out.add(m[1]);
      }
    } else if (store.type === 'piSessions') {
      for (const f of collectPiSessions(store.sessionsDir)) {
        const sid = piSessionIdFromFile(f);
        if (sid) out.add(sid);
      }
    } else if (store.type === 'kimiWire') {
      for (const r of readKimiIndexRows(store)) {
        if (r.sessionId) out.add(r.sessionId);
      }
      const homeDir = expandTilde(store.homeDir || '~/.kimi-code');
      const locksDir = store.locksDir ? expandTilde(store.locksDir) : join(homeDir, 'locks', 'sessions');
      let entries;
      try { entries = readdirSync(locksDir); } catch { entries = []; }
      for (const f of entries) {
        const m = /^((?:session_)?[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.lock$/i.exec(f);
        if (m?.[1]) out.add(m[1]);
      }
    } else if (store.type === 'sqlite') {
      const db = openSqliteRo(store.dbPath);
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
      for (const pid of readdirSync(procRoot)) {
        if (!/^\d+$/.test(pid) || !isPidAlive(pid, procRoot)) continue;
        let cmdline = '';
        try { cmdline = readFileSync(join(procRoot, pid, 'cmdline'), 'utf8').replace(/\0/g, ' '); } catch { continue; }
        if (!/\bcodex\b/.test(cmdline)) continue;
        // I-096：Codex 0.170+ 后台 `codex app-server --managed-daemon` 守护进程常持有
        // rollout-<id>.jsonl fd，绝不误判为前台存活 survivor（否则前台崩溃后 revive/watchdog 拒复活）。
        if (/\bapp-server\b|--managed-daemon/i.test(cmdline)) continue;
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
    if (liv.type === 'procFdDb') {
      const dbPath = join(expandTilde(spec.sessionStore.conversationsDir), `${nativeId}.db`);
      for (const pid of readdirSync(procRoot)) {
        if (!/^\d+$/.test(pid) || !isPidAlive(pid, procRoot)) continue;
        try {
          for (const fd of readdirSync(join(procRoot, pid, 'fd'))) {
            try { if (readlinkSync(join(procRoot, pid, 'fd', fd)) === dbPath) return true; } catch { /* 无权 */ }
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

export function resumeArgv(engine, nativeId, fullAccess = true) {
  const spec = getEngineSpec(engine);
  if (!spec?.resumeCmd) return null;
  if (!/^[A-Za-z0-9._-]+$/.test(String(nativeId ?? ''))) return null;
  const tpl = fullAccess ? (spec.resumeCmd.fullAccess || spec.resumeCmd.standard) : spec.resumeCmd.standard;
  return tpl ? tpl.replace(/\{id\}/g, nativeId) : null;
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
  // 默认根 = conversations 目录上一级（~/.gemini/antigravity-cli）；fgPid 可用时优先从 fd 锁推导真实根（隔离实例兼容）
  const defaultRoot = dirname(expandTilde(store.conversationsDir));
  const root = (opts.fgPid ? resolveAgyRootFromProcFd(opts.fgPid, procRoot) : null) || defaultRoot;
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

/** codex：递归收集 ~/.codex/sessions 下 rollout-*.jsonl，按路径含 id 过滤取最近修改一份。 */
function findCodexRolloutPath(nativeId) {
  const store = getEngineSpec('codex').sessionStore;
  const hits = collectCodexRollouts(store.sessionsDir)
    .filter((f) => f.includes(nativeId))
    .map((f) => ({ f, m: statSync(f).mtimeMs }))
    .sort((a, b) => b.m - a.m);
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
          ? findCodexRolloutPath(nativeId)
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

// ===== 会话运行时配置提取与模型/思考参数原语（阶段 042 · I-029 双模式会话重生） =====

const AGY_MODEL_SLUG_RE = /^[A-Za-z0-9][A-Za-z0-9._:-]*$/; // 合法 slug：不含空格/括号（红线：设置里的显示名 "Gemini 4 Neon (High)" 不得进命令行）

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

/** transcript 倒扫时按引擎取行内 model 字段：claude message.model；codex payload.model；pi/kimi 顶层 model。 */
function modelFromTranscriptLine(engine, obj) {
  if (!obj || typeof obj !== 'object') return null;
  if (engine === 'claude') {
    if (typeof obj.message?.model === 'string' && obj.message.model) return obj.message.model;
    return typeof obj.model === 'string' && obj.model ? obj.model : null;
  }
  if (engine === 'codex') {
    return typeof obj.payload?.model === 'string' && obj.payload.model ? obj.payload.model : null;
  }
  return typeof obj.model === 'string' && obj.model ? obj.model : null; // pi / kimi 顶层 model 键
}

/** transcript 倒扫时按引擎取行内 effort 字段（目前仅 codex turn_context.payload.effort / model_reasoning_effort）。 */
function effortFromTranscriptLine(engine, obj) {
  if (engine !== 'codex' || !obj || typeof obj !== 'object') return null;
  const p = obj.payload;
  if (!p || typeof p !== 'object') return null;
  if (typeof p.effort === 'string' && p.effort) return p.effort;
  if (typeof p.model_reasoning_effort === 'string' && p.model_reasoning_effort) return p.model_reasoning_effort;
  return null;
}

/**
 * 纯只读提取某引擎当前会话的运行时配置 { model, effort }（阶段 042 · 按原 Agent 重生自动继承原模型/思考等级）。
 * 覆盖 claude/codex/pi/kimi：先解析 ctx.fgArgv（--model/--effort 等），缺失字段再倒扫 transcript（尾部 ≤256 KiB、≤400 行）补齐；
 * agy：先查 fgArgv，若无则读 /proc/<fgPid>/environ 的 HOME/.gemini/antigravity-cli/settings.json，
 * 红线：settings 的 model 仅当为合法 slug ID（不含空格/括号）才输出（防显示名 "Gemini 4 Neon (High)" 拼进命令行）；
 * fgArgv 直取的 model 视为「明确来自命令行」原样输出。任何异常降级为 null 字段，绝不抛错。
 * ctx: { fgArgv, fgPid, jsonlPath（旧会话 transcript 路径，可选）, procRoot }
 */
export function extractSessionRuntimeConfig(engine, ctx = {}) {
  const out = { model: null, effort: null };
  try {
    const spec = getEngineSpec(engine);
    if (!spec) return out;
    const toks = String(ctx.fgArgv ?? '').trim().split(/\s+/).filter(Boolean);
    const { valueFlags, prefixRules } = modelEffortFlags(engine);
    // —— fgArgv 直取 ——
    const modelFlags = valueFlags.filter((f) => spec.modelFlag && (f === String(spec.modelFlag).trim() || engine === 'codex'));
    const effortSwitches = prefixRules.map((r) => r.switch);
    const effortValueFlags = spec.effortFlag && !effortSwitches.length ? [String(spec.effortFlag).trim()] : [];
    if (!out.model) out.model = extractFlagValues(toks, modelFlags)[0] ?? null;
    if (!out.effort) {
      out.effort = extractFlagValues(toks, effortValueFlags)[0] ?? null;
      if (!out.effort) {
        for (let i = 0; i < toks.length; i++) {
          if (toks[i] !== '-c' && toks[i] !== '--config') continue;
          const nxt = toks[i + 1];
          if (typeof nxt === 'string' && prefixRules.some((r) => nxt.startsWith(r.prefix))) {
            out.effort = nxt.slice(prefixRules.find((r) => nxt.startsWith(r.prefix)).prefix.length);
            break;
          }
        }
      }
    }
    // —— agy 专属：settings.json 兑底（HOME 来自 /proc environ，兼容隔离实例；slug 红线过滤）——
    if (engine === 'agy' && !out.model) {
      const home = ctx.fgPid ? readProcEnvVar(ctx.fgPid, 'HOME', ctx.procRoot || '/proc') : null;
      const cfgPath = join(home ? home : expandTilde('~'), '.gemini', 'antigravity-cli', 'settings.json');
      try {
        const j = JSON.parse(readFileSync(cfgPath, 'utf8'));
        if (typeof j?.model === 'string' && AGY_MODEL_SLUG_RE.test(j.model)) out.model = j.model;
      } catch { /* 无 settings / 坏 JSON */ }
      return out;
    }
    // —— 其余引擎：transcript 倒扫补齐缺失字段 ——
    if ((!out.model || !out.effort) && ctx.jsonlPath) {
      const lines = readFileTailLinesUtf8(ctx.jsonlPath);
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
    }
  } catch {
    /* 全量降级 */
  }
  return out;
}

/**
 * 从 argv 词符中剥离旧模型/思考参数（与 buildModelEffortArgs 对称；覆盖 --flag value、--flag=value、
 * codex "-c key=value" 前缀=形三形状；codex 的 -c 仅在值为 model_reasoning_effort=* 时剥离，其余配置键原样保留）。
 */
export function stripModelEffortArgs(engine, tokens) {
  const toks = (tokens ?? []).map(String);
  const { valueFlags, prefixRules } = modelEffortFlags(engine);
  if (!valueFlags.length && !prefixRules.length) return toks;
  const out = [];
  for (let i = 0; i < toks.length; i++) {
    const tok = toks[i];
    if (valueFlags.includes(tok)) { i++; continue; } // --flag value：连值剥除
    const eqHit = valueFlags.find((f) => tok.startsWith(`${f}=`));
    if (eqHit) continue; // --flag=value
    const rule = prefixRules.find((r) => tok === r.switch);
    if (rule && i + 1 < toks.length && toks[i + 1].startsWith(rule.prefix)) { i++; continue; } // -c model_reasoning_effort=…（i++ + 循环自增 = 连值共剥 2 词符）
    out.push(tok);
  }
  return out;
}

/**
 * 构造新模型/思考参数词符（engines.json modelFlag/effortFlag 权威；effortFlag == null（如 kimi）自动跳过 effort；
 * codex 前缀=形拆为两词符：开关 '-c' + 'model_reasoning_effort=<lvl>' 单词符，与 stripModelEffortArgs 严格对称）。
 */
export function buildModelEffortArgs(engine, { model, effort } = {}) {
  const spec = getEngineSpec(engine);
  const out = [];
  if (!spec) return out;
  const mf = spec.modelFlag ? String(spec.modelFlag).trim() : '';
  const efRaw = spec.effortFlag != null ? String(spec.effortFlag).trim() : '';
  if (mf && model && !/\s/.test(String(model))) out.push(mf, String(model));
  if (efRaw && effort != null && effort !== '' && !/\s/.test(String(effort))) {
    const parts = efRaw.split(/\s+/);
    const prefix = parts.slice(1).join(' ');
    if (prefix) out.push(parts[0], `${prefix}${String(effort)}`);
    else out.push(efRaw, String(effort));
  }
  return out;
}
