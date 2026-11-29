// Agy 全量纯 JSONL 聊天接口门户反代模块（D-013 方案 A+，解决 I-026）
//
// 设计原则：
// 1. 零修改 Ovis 二进制，零访问/拷贝 conversations/<uuid>.db；
// 2. 无论 .db 是否超过 64 MiB，所有已有非空 transcript_full.jsonl 的 agy 会话统一由本模块增量服务：
//    - GET /api/pane/conversation
//    - GET /api/pane/conversation/tool-output
//    - GET /api/pane/conversation/search
//    - GET /api/pane/summary（及兼容别名 /api/pane/conversation/summaries）
// 3. 取消总文件大小硬墙（对齐 Ovis Claude/Codex），采用流式分块增量扫描 + 单页 16 MiB / 最多 50 轮分页 +
//    step_index 回落自动剪枝（rewind）+ ETag/304；安全阀：单行 16 MiB、工具展开 2 MiB、步骤索引上限 500,000；
// 4. Fail-safe：非 agy 终端、空白未写会话、未鉴权请求或任意异常一律返回 false 回退透传原版 Ovis。

import { createHash, randomUUID } from 'node:crypto';
import {
  closeSync,
  fstatSync,
  opendirSync,
  openSync,
  readFileSync,
  readlinkSync,
  readSync,
  realpathSync,
  statSync,
} from 'node:fs';
import { basename, dirname, join } from 'node:path';
import { hcRunAsync } from './sessions.mjs';

export const TRANSCRIPT_WINDOW_BYTES = 16 * 1024 * 1024;
export const MAX_PAGE_PROMPTS = 50;
export const DEFAULT_PAGE_PROMPTS = 50;
export const MAX_LINE_BYTES = 16 * 1024 * 1024;
export const MAX_ENTRIES = 500_000;
export const TOOL_OUTPUT_PREVIEW_CHARS = 4000;
export const TOOL_OUTPUT_EXPAND_CHARS = 2_000_000;
export const MAX_SEARCH_QUERY = 200;
export const SEARCH_PAGES = 20;
export const SEARCH_MS = 1000;
export const SEARCH_MATCHES = 50;
export const PANE_SUMMARY_MAX_IDS = 24;
export const PANE_SUMMARY_TEXT_MAX = 280;

const CHUNK_BYTES = 64 * 1024;
const MAX_INDEX_CACHE = 16;
const MAX_PAGE_CACHE = 32;
const PANE_STORE_TTL_MS = 1200;
const PROCESS_VERSION = randomUUID();
const LOCK_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.lock$/i;
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const AGY_TOOL_REF_RE = /^agy:[A-Za-z0-9_-]{43}$/;
// T129/I-046：cli-*.log 尾扫可匹配的活跃对话行模式（契约顺序；捕获组仍须严格过 UUID_RE）
const LOG_TAIL_UUID_RES = [
  /for conversation\s+([0-9a-f-]{36})/i,
  /\bconversation\s+([0-9a-f-]{36})/i,
  /cascade_id:\s*([0-9a-f-]{36})/i,
  /Starting conversation update stream for\s+([0-9a-f-]{36})/i,
];
const LIST_CONVERSATIONS_RE = /ListConversations/i;

const indexes = new Map();
const pageCache = new Map();
const paneStoreCache = new Map();
// I-042：agy 1.5.18 无 presence/*.lock 时的粘性解析缓存（键 `${pid}:${started}`，上限 64 条 LRU）
const pidStoreCache = new Map();

export class HistoryChanged extends Error {
  constructor() {
    super("the conversation's transcript changed; reload it from its newest turns");
    this.name = 'HistoryChanged';
  }
}

export class AgyUnavailable extends Error {
  constructor(reason = 'Agy history is unavailable') {
    super(reason);
    this.name = 'AgyUnavailable';
  }
}

export function resetAgyProxyCaches() {
  indexes.clear();
  pageCache.clear();
  paneStoreCache.clear();
  pidStoreCache.clear();
}

function sha256Base64Url(value) {
  return createHash('sha256').update(value).digest('base64url');
}

function answerVersion(key, signature) {
  return createHash('sha256')
    .update(`${PROCESS_VERSION}\0${key}\0${signature}`)
    .digest('base64url')
    .slice(0, 22);
}

function isRecord(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function asRecord(value) {
  return isRecord(value) ? value : {};
}

function safeLabel(value) {
  return typeof value === 'string' && value.length > 0 && value.length <= 200 && !/[\r\n<>]/.test(value)
    ? value
    : null;
}

// ---------- 1. 进程与 presence/<uuid>.lock 解析 ----------

export function isAgyProcessName(name) {
  if (typeof name !== 'string') return false;
  return name === 'agy' || /(?:^|\/)agy$/i.test(name);
}

export function agyStoreFromLocks(paths) {
  const locks = new Set();
  for (const p of paths) {
    if (basename(dirname(p)) !== 'presence' || !LOCK_RE.test(basename(p))) continue;
    try {
      const canonical = realpathSync(p);
      if (
        basename(dirname(canonical)) !== 'presence' ||
        !LOCK_RE.test(basename(canonical)) ||
        !statSync(canonical).isFile()
      ) {
        return null;
      }
      locks.add(canonical);
    } catch {
      return null;
    }
  }
  if (locks.size !== 1) return null;
  const lock = [...locks][0];
  try {
    const root = dirname(dirname(lock));
    const session = basename(lock, '.lock');
    const path = join(root, 'brain', session, '.system_generated', 'logs', 'transcript_full.jsonl');
    return { root, session, path };
  } catch {
    return null;
  }
}

function readProcessIdentity(pid, procRoot = '/proc') {
  try {
    const statText = readFileSync(join(procRoot, String(pid), 'stat'), 'utf8');
    const rp = statText.lastIndexOf(')');
    if (rp < 0) return null;
    const fields = statText.slice(rp + 2).trim().split(/\s+/);
    // /proc/<pid>/stat after ") ": state(0), ppid(1), ..., starttime(19)
    const ticks = fields[19];
    if (!ticks || !/^\d+$/.test(ticks)) return null;
    let bootId = 'linux';
    try {
      bootId = readFileSync(join(procRoot, 'sys', 'kernel', 'random', 'boot_id'), 'utf8').trim() || 'linux';
    } catch { /* ignore */ }
    return `${bootId}:${ticks}`;
  } catch {
    return null;
  }
}

function readHeldFdPaths(pid, procRoot = '/proc') {
  const fdDir = join(procRoot, String(pid), 'fd');
  try {
    const dir = opendirSync(fdDir);
    const paths = [];
    try {
      let count = 0;
      for (let ent = dir.readSync(); ent; ent = dir.readSync()) {
        if (++count > 4096) return null;
        try {
          paths.push(readlinkSync(join(fdDir, ent.name)));
        } catch { /* fd closed during scan */ }
      }
    } finally {
      dir.closeSync();
    }
    return paths;
  } catch {
    return null;
  }
}

async function queryHcPaneInfo(paneId, runHc = hcRunAsync) {
  if (!paneId || typeof paneId !== 'string' || paneId.startsWith('-')) return null;
  const r = await runHc(['get', paneId], 3500);
  if (r.error || !r.out) return null;
  try {
    const j = JSON.parse(r.out);
    if (j?.error) return null;
    return j;
  } catch {
    return null;
  }
}

function extractAgyPidFromHcPane(paneJson) {
  if (!paneJson || paneJson.state !== 'live') return null;
  const fg = paneJson.foreground;
  if (!fg || !Number.isSafeInteger(fg.pid) || fg.pid <= 1) return null;
  const fgName = typeof fg.name === 'string' ? fg.name : '';
  const fgArgv0 = Array.isArray(fg.argv) && typeof fg.argv[0] === 'string' ? fg.argv[0] : '';
  const app = String(paneJson.agent || paneJson.status?.app || '').toLowerCase();
  if (isAgyProcessName(fgName) || isAgyProcessName(fgArgv0) || app === 'antigravity' || app === 'agy') {
    if (isAgyProcessName(fgName) || isAgyProcessName(fgArgv0)) return fg.pid;
  }
  return null;
}

/**
 * 从 agy 进程 argv 提取 `--conversation <uuid>` / `--conversation=<uuid>`；
 * 仅返回匹配 UUID_RE 的小写 UUID（session 永不含 `/` 或 `..`，杜绝路径穿越），否则 null。
 */
function extractConversationUuidFromArgv(argv) {
  if (!Array.isArray(argv)) return null;
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (typeof arg !== 'string') continue;
    let value = null;
    if (arg === '--conversation') {
      value = typeof argv[i + 1] === 'string' ? argv[i + 1] : null;
    } else if (arg.startsWith('--conversation=')) {
      value = arg.slice('--conversation='.length);
    }
    if (value && UUID_RE.test(value)) return value.toLowerCase();
  }
  return null;
}

/**
 * 由 agy 进程持有 fd 推导其根目录（agy 1.5.18 无 presence lock，I-042）：
 * ① 任一 fd 路径形如 `<root>/log/cli-*.log`（根目录存在即可）→ 返回 `<root>`；
 * ② 兜底读 `<procRoot>/<pid>/environ` 的 `HOME=` → 返回 `<HOME>/.gemini/antigravity-cli`；均失败返回 null。
 */
function agyRootFromFdsOrEnviron(paths, pid, procRoot) {
  if (Array.isArray(paths)) {
    for (const p of paths) {
      if (
        typeof p !== 'string' ||
        basename(dirname(p)) !== 'log' ||
        !/^cli-.*\.log$/i.test(basename(p))
      ) {
        continue;
      }
      const root = dirname(dirname(p));
      try {
        statSync(root);
        return root;
      } catch { /* stale fd link; try next */ }
    }
  }
  try {
    const environText = readFileSync(join(procRoot, String(pid), 'environ'), 'utf8');
    for (const entry of environText.split('\0')) {
      if (entry.startsWith('HOME=')) {
        const home = entry.slice('HOME='.length);
        if (home) return join(home, '.gemini', 'antigravity-cli');
      }
    }
  } catch { /* no readable environ */ }
  return null;
}

/** 构造 agy transcript_full.jsonl 候选 store（session 须先经 UUID_RE 严格校验）。 */
function buildAgyStore(root, session) {
  return {
    root,
    session,
    path: join(root, 'brain', session, '.system_generated', 'logs', 'transcript_full.jsonl'),
  };
}

/**
 * T129/I-046：仅读取日志文件尾部最多 `maxTailBytes`（默认 256 KiB，openSync/fstatSync/readSync 定位读，
 * 绝不整文件读入大日志），按行倒序扫描最新活跃对话 UUID：匹配 LOG_TAIL_UUID_RES 四种真实 agy 日志行模式
 * 并严格过 UUID_RE，排除 ListConversations 批量汇总行；尾窗起点落在行中间时跳过残行防误配。
 * 任何失败（文件不存在/空文件/无匹配/IO 异常）一律返回 null（Fail-safe 不抛）。
 */
export function extractLatestConversationUuidFromLogFile(logPath, maxTailBytes = 262144) {
  let fd = null;
  try {
    const want = Number.isSafeInteger(maxTailBytes) && maxTailBytes > 0 ? maxTailBytes : 262144;
    fd = openSync(logPath, 'r');
    const st = fstatSync(fd);
    if (!st.isFile() || st.size === 0) return null;
    const start = Math.max(0, st.size - want);
    const buf = Buffer.alloc(Math.min(want, st.size));
    let read = 0;
    while (read < buf.length) {
      const n = readSync(fd, buf, read, buf.length - read, start + read);
      if (!Number.isSafeInteger(n) || n <= 0) break;
      read += n;
    }
    if (read === 0) return null;
    const lines = buf.toString('utf8', 0, read).split('\n');
    const begin = start > 0 ? 1 : 0; // 首行可能被尾窗截断（前缀缺失），一律跳过
    for (let i = lines.length - 1; i >= begin; i--) {
      const line = lines[i].replace(/\r$/, '');
      if (!line || LIST_CONVERSATIONS_RE.test(line)) continue;
      for (const re of LOG_TAIL_UUID_RES) {
        const m = re.exec(line);
        if (m && UUID_RE.test(m[1])) return m[1].toLowerCase();
      }
    }
    return null;
  } catch {
    return null;
  } finally {
    if (fd !== null) { try { closeSync(fd); } catch { /* already closed */ } }
  }
}

/**
 * T129/I-046：从进程持有 fd 路径中找出 `<root>/log/cli-*.log`，取 `<root>` + 日志尾部最新对话 UUID
 * 构造 `buildAgyStore(root, uuid)`；仅当对应 transcript_full.jsonl 存在且 size > 0 才命中返回。
 * 无 cli 日志 fd / 尾扫无匹配 / transcript 未落盘或为空一律返回 null（Fail-safe 不抛）。
 */
export function agyStoreFromHeldLogFd(paths) {
  if (!Array.isArray(paths)) return null;
  for (const p of paths) {
    if (
      typeof p !== 'string' ||
      basename(dirname(p)) !== 'log' ||
      !/^cli-.*\.log$/i.test(basename(p))
    ) {
      continue;
    }
    const uuid = extractLatestConversationUuidFromLogFile(p);
    if (!uuid) continue;
    try {
      const store = buildAgyStore(dirname(dirname(p)), uuid);
      const st = statSync(store.path);
      if (st.isFile() && st.size > 0) return store;
    } catch { /* transcript 尚未落盘；尝试下一个 fd */ }
  }
  return null;
}

/**
 * 解析指定 pane_id 当前绑定的 agy transcript_full.jsonl（I-042：兼容 agy 1.5.18 无 presence/*.lock）。
 * 五级优先级（T129/I-046）：① 实时 presence lock 真身 → ② 进程独占 log/cli-*.log 尾扫最新对话
 * （覆盖纯新建闲置释锁与 /new、/resume 切换）→ ③ pidStoreCache 粘性缓存（键 `${pid}:${started}`）→
 * ④ foreground.argv `--conversation` UUID + agyRootFromFdsOrEnviron → ⑤ labels['agent_panel.session_id']（严格 UUID_RE）+ 同上。
 * 若非 agy 终端、五级皆不中、PID starttime 变更或 transcript_full.jsonl 尚未落盘/为空，返回 null（Fail-safe 交回上游 Ovis）。
 */
export async function resolveAgyStoreForPane(paneId, { runHc = hcRunAsync, procRoot = '/proc', useCache = true } = {}) {
  const now = Date.now();
  if (useCache) {
    const cached = paneStoreCache.get(paneId);
    if (cached && now - cached.at < PANE_STORE_TTL_MS) {
      if (!cached.store) return null;
      const curId = readProcessIdentity(cached.store.pid, procRoot);
      if (curId === cached.store.started) {
        try {
          const st = statSync(cached.store.path);
          if (st.isFile() && st.size > 0) return cached.store;
        } catch { /* fall through to re-resolve */ }
      }
    }
  }

  const info1 = await queryHcPaneInfo(paneId, runHc);
  const pid = extractAgyPidFromHcPane(info1);
  if (!pid) {
    if (useCache) paneStoreCache.set(paneId, { at: now, store: null });
    return null;
  }
  const beforeId = readProcessIdentity(pid, procRoot);
  if (!beforeId) {
    if (useCache) paneStoreCache.set(paneId, { at: now, store: null });
    return null;
  }
  const paths = readHeldFdPaths(pid, procRoot);

  // 五级候选（T129/I-046）：① 实时 presence lock 真身；② 进程独占 log/cli-*.log 尾扫（最新实时对话，
  // 覆盖纯新建闲置释锁与 /new、/resume 切换）；③ 粘性 pidStoreCache；④ argv --conversation；⑤ labels session_id
  let candidate = paths ? agyStoreFromLocks(paths) : null;
  if (!candidate && paths) {
    candidate = agyStoreFromHeldLogFd(paths);
  }
  if (!candidate) {
    candidate = pidStoreCache.get(`${pid}:${beforeId}`) ?? null;
  }
  if (!candidate) {
    const argvSession = extractConversationUuidFromArgv(info1?.foreground?.argv);
    const root = argvSession ? agyRootFromFdsOrEnviron(paths, pid, procRoot) : null;
    if (argvSession && root) candidate = buildAgyStore(root, argvSession);
  }
  if (!candidate) {
    const labelSession = info1?.labels?.['agent_panel.session_id'];
    if (typeof labelSession === 'string' && UUID_RE.test(labelSession)) {
      const root = agyRootFromFdsOrEnviron(paths, pid, procRoot);
      if (root) candidate = buildAgyStore(root, labelSession.toLowerCase());
    }
  }
  if (!candidate) {
    if (useCache) paneStoreCache.set(paneId, { at: now, store: null });
    return null;
  }

  // 校验三件套：PID 复用（afterId === beforeId）+ transcript 存在（isFile）+ 非空（size > 0）
  const afterId = readProcessIdentity(pid, procRoot);
  if (afterId !== beforeId) {
    return null;
  }
  try {
    const st = statSync(candidate.path);
    if (!st.isFile() || st.size === 0) {
      if (useCache) paneStoreCache.set(paneId, { at: now, store: null });
      return null;
    }
  } catch {
    if (useCache) paneStoreCache.set(paneId, { at: now, store: null });
    return null;
  }

  const resolved = { ...candidate, pid, started: beforeId };
  if (useCache) {
    paneStoreCache.delete(paneId);
    paneStoreCache.set(paneId, { at: now, store: resolved });
    if (paneStoreCache.size > 64) paneStoreCache.delete(paneStoreCache.keys().next().value);
    pidStoreCache.delete(`${pid}:${beforeId}`);
    pidStoreCache.set(`${pid}:${beforeId}`, {
      root: resolved.root,
      session: resolved.session,
      path: resolved.path,
    });
    if (pidStoreCache.size > 64) pidStoreCache.delete(pidStoreCache.keys().next().value);
  }
  return resolved;
}

// ---------- 2. 纯 JSONL 无总大小硬墙流式增量扫描与 rewind 剪枝 ----------

function parseEntryLine(line) {
  let value;
  try {
    value = asRecord(JSON.parse(line));
  } catch {
    throw new AgyUnavailable('invalid_json_line');
  }
  if (!Number.isSafeInteger(value.step_index) || value.step_index < 0 || typeof value.type !== 'string') {
    throw new AgyUnavailable('invalid_step_record');
  }
  return value;
}

/**
 * I-102：确定性 revision 辅助（取代旧「每次冷扫描/重启即换新 randomUUID()」行为）。
 * 取首条可见 step 的短摘要为基（visible 为空则 "empty"）：同一未回退 transcript_full.jsonl 即使
 * resetAgyProxyCaches() 后重新冷扫描（或 codinghub 服务重启后首次读取），生成的 stream.id（即
 * history_id）100% 确定且恒等；发生真实 step_index 回退时按行逐次递增 rewindGeneration（I-103：
 * 每次可见步回退事件恰好 +1，扫描边界无关、冷重启永不回退/碰撞）使 stream.id 必变，既有
 * HistoryChanged（409）机制完全保持。
 */
function computeStableRevision(visible, rewindGeneration = 0) {
  const head = visible.length > 0 ? visible[0].digest.slice(0, 12) : 'empty';
  return rewindGeneration > 0 ? `v1-${head}-r${rewindGeneration}` : `v1-${head}`;
}

/**
 * 增量扫描 transcript_full.jsonl（无总大小硬墙，支持任意体积、64KiB 分块读取、单行 16MiB 保护、step_index 回落自动剪枝）。
 */
export function scanAgyFile(filePath, fd) {
  const stat = fstatSync(fd);
  if (!stat.isFile()) throw new AgyUnavailable('not_a_file');
  const identity = `${stat.dev}:${stat.ino}`;
  const changed = `${stat.mtimeMs}:${stat.ctimeMs}`;
  let index = indexes.get(filePath);
  if (
    !index ||
    index.identity !== identity ||
    stat.size < index.size ||
    (stat.size === index.size && changed !== index.changed)
  ) {
    index = {
      identity,
      size: stat.size,
      changed,
      scanned: 0,
      rewindGen: 0,
      steps: [],
      visible: [],
    };
    index.revision = computeStableRevision(index.visible, index.rewindGen);
  }
  index.size = stat.size;
  index.changed = changed;
  indexes.delete(filePath);
  indexes.set(filePath, index);
  if (indexes.size > MAX_INDEX_CACHE) {
    indexes.delete(indexes.keys().next().value);
  }

  let position = index.scanned;
  let carry = [];
  let carried = 0;
  const buf = Buffer.allocUnsafe(CHUNK_BYTES);

  while (position < stat.size) {
    const want = Math.min(CHUNK_BYTES, stat.size - position);
    const read = readSync(fd, buf, 0, want, position);
    if (read <= 0) break;
    const bytes = buf.subarray(0, read);
    let start = 0;
    for (let nl = bytes.indexOf(10); nl !== -1; nl = bytes.indexOf(10, start)) {
      const lineLen = carried + (nl - start);
      if (lineLen > MAX_LINE_BYTES) throw new AgyUnavailable('line_too_large');
      const lineBuf = carried
        ? Buffer.concat([...carry, bytes.subarray(start, nl)])
        : bytes.subarray(start, nl);
      const line = lineBuf.toString('utf8');
      const lineStart = position + start - carried;
      const lineEnd = position + nl + 1;
      carry = [];
      carried = 0;
      if (line.trim()) {
        const value = parseEntryLine(line);
        const stepNum = value.step_index;
        if (index.steps.length > 0 && stepNum <= index.steps[index.steps.length - 1].index) {
          // I-103：rewindGen 递增精确下沉到逐行弹出循环——每当本行弹出至少一条已可见步
          // （pos < tailIdx 或弹出步已 DONE）时当场 +1。纯函数不变量：rewindGen 完全由 JSONL 行
          // 序列决定，与增量/冷扫切分边界彻底无关（N 次回退在线与冷扫恒等 -rN，永不与历史
          // 分支碰撞）；单条尾步 RUNNING→DONE（pos === tailIdx 且非 DONE）不算回退，不误增、
          // 不触发假 409 HistoryChanged。
          const tailIdx = index.steps.length - 1;
          let rewoundVisible = false;
          while (index.steps.length > 0 && index.steps[index.steps.length - 1].index >= stepNum) {
            const pos = index.steps.length - 1;
            const popped = index.steps.pop();
            if (pos < tailIdx || popped.status === 'DONE') {
              rewoundVisible = true;
            }
          }
          if (rewoundVisible) {
            index.rewindGen += 1;
          }
        }
        const activity =
          value.status !== 'DONE'
            ? undefined
            : value.type === 'USER_INPUT'
              ? 'working'
              : value.type === 'PLANNER_RESPONSE'
                ? (Array.isArray(value.tool_calls) && value.tool_calls.length > 0) ||
                  typeof value.content !== 'string' ||
                  !value.content.trim()
                  ? 'working'
                  : 'idle'
                : undefined;
        index.steps.push({
          index: stepNum,
          start: lineStart,
          end: lineEnd,
          type: value.type,
          status: String(value.status ?? ''),
          digest: sha256Base64Url(line),
          activity,
        });
        if (index.steps.length > MAX_ENTRIES) throw new AgyUnavailable('too_many_steps');
      }
      index.scanned = lineEnd;
      start = nl + 1;
    }
    if (start < bytes.length) {
      carry.push(Buffer.from(bytes.subarray(start)));
      carried += bytes.length - start;
      if (carried > MAX_LINE_BYTES) throw new AgyUnavailable('line_too_large');
    }
    position += read;
  }

  // 与 Ovis agyReduce 对齐：若最后一步尚未 DONE，则暂不暴露，避免未落完步撕裂
  const visible =
    index.steps.length > 0 && index.steps[index.steps.length - 1].status !== 'DONE'
      ? index.steps.slice(0, -1)
      : index.steps.slice();

  // I-103：revision 直接由（可见首步摘要，rewindGen）纯函数计算，尾部不再做布尔折叠/单次递增
  index.revision = computeStableRevision(visible, index.rewindGen);
  index.visible = visible;

  const segments = [];
  const promptStarts = [];
  let totalLength = 0;
  let activity = 'idle';
  for (const step of visible) {
    if (step.activity !== undefined) activity = step.activity;
    if (step.type === 'USER_INPUT' && step.status === 'DONE') {
      promptStarts.push(totalLength);
    }
    const prev = segments[segments.length - 1];
    if (prev && prev.end === step.start) {
      prev.end = step.end;
    } else {
      segments.push({ start: step.start, end: step.end });
    }
    totalLength += step.end - step.start;
  }

  const files = [];
  let logical = 0;
  for (const seg of segments) {
    const end = Math.min(seg.end, stat.size);
    const length = end - seg.start;
    if (length <= 0) continue;
    files.push({ start: logical, length, offset: seg.start });
    logical += length;
  }

  const streamId = `${stat.dev.toString(36)}-${stat.ino.toString(36)}-agy-${index.revision}`;
  return {
    index,
    stat,
    stream: {
      id: streamId,
      files,
      length: logical,
      floor: 0,
      promptStarts,
      activity,
    },
  };
}

function readLogicalRange(fd, stream, from, to) {
  if (to <= from) return Buffer.alloc(0);
  const chunks = [];
  for (const seg of stream.files) {
    const low = Math.max(from, seg.start);
    const high = Math.min(to, seg.start + seg.length);
    if (low >= high) continue;
    const len = high - low;
    const buf = Buffer.allocUnsafe(len);
    const got = readSync(fd, buf, 0, len, seg.offset + (low - seg.start));
    chunks.push(buf.subarray(0, got));
  }
  return chunks.length === 1 ? chunks[0] : Buffer.concat(chunks);
}

// ---------- 3. 解析 agy transcript 为 Ovis ConversationTurn[] ----------

const FIRST_SKILL_MENTION =
  /^\s*<ADDITIONAL_METADATA>\nThe current local time is: [^\n]*\n\nThe user has mentioned some items in the form @\[ITEM\]\. Here is extra information about the items that were mentioned by the user, in the order that they appear:\n\n\/([^\s()<>]{1,200}) is a \[Slash Command\]:\n<SKILL>The user has explicitly invoked the \(([^()\r\n<>]{1,200})\) skill\./;

function agyEnvelope(text) {
  if (!text.startsWith('<USER_REQUEST>')) return null;
  const end = text.lastIndexOf('</USER_REQUEST>');
  if (end < 0) return null;
  const metadata = text.slice(end + '</USER_REQUEST>'.length);
  if (!/^\s*<(?:ADDITIONAL_METADATA|USER_SETTINGS_CHANGE)>/.test(metadata)) return null;
  return {
    request: text.slice('<USER_REQUEST>'.length, end).replace(/^\n|\n$/g, ''),
    metadata,
  };
}

function agyInvokedSkills(request, metadata) {
  if (/<\/?(?:USER_REQUEST|ADDITIONAL_METADATA)>/.test(request)) return [];
  const m = FIRST_SKILL_MENTION.exec(metadata);
  if (!m || m[1] !== m[2]) return [];
  const typed = new RegExp(`(?:^|\\s)/${m[1].replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}(?=\\s|$)`);
  return typed.test(request) ? [{ name: m[1], evidence: 'instructions', status: 'loaded' }] : [];
}

function skillDocument(filePath) {
  if (typeof filePath !== 'string' || filePath.length > 4096 || /[\r\n]/.test(filePath)) return null;
  const normalized = filePath.replaceAll('\\', '/');
  if (!normalized.endsWith('/SKILL.md')) return null;
  const name = safeLabel(basename(dirname(normalized)));
  return name && name !== '.' ? { name, path: filePath, evidence: 'instructions', status: 'loaded' } : null;
}

function toolSummary(name, input) {
  if (name === 'task') {
    const items = Array.isArray(input.tasks) ? input.tasks.map(asRecord) : [input];
    const titles = items
      .map((item) => safeLabel(item.task_summary) ?? safeLabel(item.description))
      .filter((t) => t !== null);
    if (titles.length > 0) return titles.join(' · ').slice(0, 120);
  }
  const said =
    typeof input.code === 'string'
      ? safeLabel(input.summary)
      : typeof input.command === 'string' || typeof input.prompt === 'string'
        ? safeLabel(input.description)
        : null;
  if (said !== null) return said.slice(0, 120);
  const first =
    input.command ??
    input.file_path ??
    input.notebook_path ??
    input.path ??
    input.pattern ??
    input.description ??
    input.url;
  return typeof first === 'string' ? first.slice(0, 120) : name;
}

function trimToolOutput(toolPart, output, ref) {
  const size = output.length;
  if (size <= TOOL_OUTPUT_PREVIEW_CHARS) {
    toolPart.output = output;
    return;
  }
  toolPart.output = `${output.slice(0, TOOL_OUTPUT_PREVIEW_CHARS)}\n… trimmed`;
  toolPart.output_ref = ref;
  toolPart.output_size = size;
}

function hcNotes(text) {
  const notes = [];
  let depth = 0;
  let open = 0;
  let attrs = '';
  let after = 0;
  for (const tag of text.matchAll(/<(\/?)hc(\s[^<>]*)?>/g)) {
    if (tag[1]) {
      if (--depth < 0) return null;
      if (depth > 0) continue;
      const body = text.slice(open, tag.index).trim();
      if (body === '') return null;
      const from = /(?:^|\s)from="([^"]*)"/.exec(attrs)?.[1]?.trim();
      notes.push({ kind: 'notice', text: body, source: from ? `peer:${from}` : 'hc' });
      after = tag.index + tag[0].length;
    } else {
      if (depth++ > 0) continue;
      if (text.slice(after, tag.index).trim() !== '') return null;
      attrs = tag[2] ?? '';
      open = tag.index + tag[0].length;
    }
  }
  if (depth !== 0 || notes.length === 0 || text.slice(after).trim() !== '') return null;
  return notes.length === 1 || notes.every((n) => n.source === 'hc') ? notes : null;
}

function withHcNotes(turns) {
  return turns.flatMap((turn) => {
    const only = turn.role === 'user' && turn.parts.length === 1 ? turn.parts[0] : undefined;
    const notes = only?.kind === 'text' ? hcNotes(only.text) : null;
    return notes === null ? [turn] : notes.map((note) => ({ ...turn, parts: [note] }));
  });
}

function makeOutputRef(filePath, index, step) {
  return `agy:${sha256Base64Url(
    JSON.stringify([filePath, index.identity, index.revision, step.start, step.digest])
  )}`;
}

export function parseAgyTranscript(text, filePath, indexObj) {
  const turns = [];
  const stepMap = indexObj ? new Map(indexObj.visible.map((s) => [s.index, s])) : undefined;
  let idle = false;
  let woken = false;
  for (const line of text.split('\n')) {
    if (!line.trim()) continue;
    const value = parseEntryLine(line);
    if (value.status !== 'DONE') continue;
    const content = typeof value.content === 'string' ? value.content : '';
    const ts = typeof value.created_at === 'string' ? value.created_at : null;
    if (value.type === 'USER_INPUT') {
      const env = agyEnvelope(content);
      const skills =
        env === null
          ? []
          : agyInvokedSkills(env.request, env.metadata).map((skill) => ({ kind: 'skill', skill }));
      turns.push({
        role: 'user',
        ts,
        parts: [{ kind: 'text', text: env?.request ?? content }, ...skills],
      });
      idle = false;
      woken = false;
      continue;
    }
    if (value.type === 'SYSTEM_MESSAGE') {
      if (idle) {
        woken = true;
        idle = false;
      }
      continue;
    }
    if (value.type !== 'PLANNER_RESPONSE' && value.type !== 'GENERIC') continue;

    const parts = [];
    if (value.type === 'GENERIC') {
      if (!content) continue;
      const part = {
        kind: 'tool',
        name: 'Tool output',
        summary: `Step ${value.step_index}`,
        input: '',
        output: '',
      };
      const step = stepMap?.get(value.step_index);
      const ref = filePath && indexObj && step ? makeOutputRef(filePath, indexObj, step) : `agy:${sha256Base64Url(line)}`;
      trimToolOutput(part, content, ref);
      parts.push(part);
    } else {
      if (content) parts.push({ kind: 'text', text: content });
      for (const call of Array.isArray(value.tool_calls) ? value.tool_calls : []) {
        const tool = asRecord(call);
        const input = asRecord(tool.args);
        if (typeof tool.name !== 'string') continue;
        const mapped = {
          ...input,
          command: input.CommandLine,
          file_path: input.Path ?? input.AbsolutePath ?? input.TargetFile,
        };
        const part = {
          kind: 'tool',
          name: tool.name,
          summary: toolSummary(tool.name, mapped),
          input: JSON.stringify(input),
          output: '',
        };
        const skill = tool.name === 'read_file' ? skillDocument(input.Path) : null;
        if (skill) part.skill = { ...skill, status: 'requested' };
        parts.push(part);
      }
    }
    if (!parts.length) continue;
    if (value.type === 'PLANNER_RESPONSE') {
      idle = (!Array.isArray(value.tool_calls) || value.tool_calls.length === 0) && content.trim().length > 0;
    }
    const previous = turns[turns.length - 1];
    const opens = woken && value.type === 'PLANNER_RESPONSE';
    if (previous?.role === 'assistant' && !opens) {
      previous.parts.push(...parts);
      if (!woken && (!idle || value.type === 'PLANNER_RESPONSE')) previous.end_ts = ts ?? undefined;
    } else {
      turns.push({ role: 'assistant', ts, end_ts: ts ?? undefined, parts });
      woken = false;
    }
  }
  return withHcNotes(turns);
}

// ---------- 4. 分页窗口（16 MiB / 最多 50 轮，对齐 Claude/Codex） ----------

function clampPrompts(raw) {
  if (raw === undefined || raw === null) return DEFAULT_PAGE_PROMPTS;
  const n = Number(raw);
  if (!Number.isFinite(n) || n <= 0) return DEFAULT_PAGE_PROMPTS;
  return Math.min(MAX_PAGE_PROMPTS, Math.max(1, Math.floor(n)));
}

function formatCursor(stream, offset) {
  return offset > stream.floor ? `${stream.id}:${offset}` : null;
}

function parseCursor(stream, cursor) {
  const sep = String(cursor).lastIndexOf(':');
  const offset = Number(String(cursor).slice(sep + 1));
  if (
    sep <= 0 ||
    String(cursor).slice(0, sep) !== stream.id ||
    !Number.isSafeInteger(offset) ||
    offset < stream.floor ||
    offset > stream.length
  ) {
    throw new HistoryChanged();
  }
  return offset;
}

/**
 * 在逻辑区间 [floor, end) 内按 prompts 上限与 16 MiB 窗口计算本页起始逻辑偏移（始终对齐某条 step 边界，不会劈裂 JSON 行）。
 */
function selectPageStart(stream, index, end, { floor = stream.floor, prompts = DEFAULT_PAGE_PROMPTS } = {}) {
  if (end <= floor) return floor;
  // 1) 按 prompts 限制：取严格小于 end 的最后 `prompts` 个 promptStart
  const startsInRange = stream.promptStarts.filter((p) => p >= floor && p < end);
  let targetStart = floor;
  if (startsInRange.length > prompts) {
    targetStart = startsInRange[startsInRange.length - prompts];
  }

  // 2) 按 TRANSCRIPT_WINDOW_BYTES (16 MiB) 限制裁剪，对齐到不早于 minByte 的第一个 promptStart 或 step 起点
  const minByte = Math.max(floor, end - TRANSCRIPT_WINDOW_BYTES);
  if (targetStart < minByte) {
    const promptAfterMin = startsInRange.find((p) => p >= minByte);
    if (promptAfterMin !== undefined && promptAfterMin < end) {
      targetStart = promptAfterMin;
    } else {
      // 单个超大轮次超过 16 MiB：按 step 边界截断，至少保留紧邻 end 的最后一条 step 避免死循环
      let logical = 0;
      let aligned = minByte;
      let lastStepStartBeforeEnd = floor;
      for (const step of index.visible) {
        const len = step.end - step.start;
        if (logical < end) lastStepStartBeforeEnd = logical;
        if (logical >= minByte && logical < end) {
          aligned = logical;
          break;
        }
        logical += len;
      }
      targetStart = aligned < end ? aligned : Math.max(floor, lastStepStartBeforeEnd);
    }
  }
  return Math.max(floor, Math.min(targetStart, end));
}

export function readAgyConversationPage(filePath, page = {}) {
  const fd = openSync(filePath, 'r');
  try {
    const { index, stat, stream } = scanAgyFile(filePath, fd);
    if (page.history_id !== undefined && page.history_id !== stream.id) {
      throw new HistoryChanged();
    }
    const prompts = clampPrompts(page.prompts);
    const cacheKey =
      page.before !== undefined
        ? `${filePath}\0before:${page.before}:${page.since ?? ''}:${prompts}`
        : `${filePath}\0from:${page.from ?? ''}:${prompts}`;
    const signature =
      page.before !== undefined
        ? stream.id
        : `${stream.id}:${stream.length}:${stat.size}:${stat.mtimeMs}:${stat.ctimeMs}`;
    const version = answerVersion(cacheKey, signature);
    const sizeField = page.before === undefined ? { transcript_bytes: stat.size } : {};

    const cached = pageCache.get(cacheKey);
    if (cached && cached.signature === signature) {
      return {
        source: 'agy-transcript',
        turns: cached.turns,
        metadata: cached.metadata,
        cursor: cached.cursor,
        history_id: stream.id,
        activity: stream.activity,
        version,
        ...sizeField,
      };
    }

    let start;
    let end;
    if (page.before !== undefined) {
      end = parseCursor(stream, page.before);
      const floor = page.since === undefined ? stream.floor : parseCursor(stream, page.since);
      if (floor > end) throw new HistoryChanged();
      start = end === floor ? floor : selectPageStart(stream, index, end, { floor, prompts });
    } else {
      end = stream.length;
      const held = page.from === undefined ? null : parseCursor(stream, page.from);
      const naturalStart = selectPageStart(stream, index, end, { floor: stream.floor, prompts });
      start = held !== null && held >= naturalStart ? held : naturalStart;
    }

    const text = readLogicalRange(fd, stream, start, end).toString('utf8');
    const turns = parseAgyTranscript(text, filePath, index);
    const metadata = { model: null, reasoning_effort: null };
    const cursor = formatCursor(stream, start);

    pageCache.delete(cacheKey);
    pageCache.set(cacheKey, { signature, turns, metadata, cursor });
    if (pageCache.size > MAX_PAGE_CACHE) {
      pageCache.delete(pageCache.keys().next().value);
    }

    return {
      source: 'agy-transcript',
      turns,
      metadata,
      cursor,
      history_id: stream.id,
      activity: stream.activity,
      version,
      ...sizeField,
    };
  } finally {
    closeSync(fd);
  }
}

export function readAgyToolOutput(filePath, ref) {
  if (!AGY_TOOL_REF_RE.test(ref)) return null;
  const fd = openSync(filePath, 'r');
  try {
    const { index } = scanAgyFile(filePath, fd);
    for (const step of index.visible) {
      if (step.type !== 'GENERIC') continue;
      if (makeOutputRef(filePath, index, step) !== ref) continue;
      const len = step.end - step.start;
      if (len <= 0 || len > MAX_LINE_BYTES) return null;
      const buf = Buffer.allocUnsafe(len);
      if (readSync(fd, buf, 0, len, step.start) !== len) return null;
      const value = parseEntryLine(buf.toString('utf8'));
      const text = typeof value.content === 'string' ? value.content : '';
      return text.length > TOOL_OUTPUT_EXPAND_CHARS
        ? `${text.slice(0, TOOL_OUTPUT_EXPAND_CHARS)}\n… trimmed`
        : text;
    }
    return null;
  } catch {
    return null;
  } finally {
    closeSync(fd);
  }
}

// ---------- 5. 搜索与摘要（1:1 对标 Ovis shared/conversation-search.ts & pane-summary.ts） ----------

function linkLabels(text) {
  const pieces = [];
  let kept = 0;
  let open = text.indexOf('[');
  while (open >= 0) {
    let close = open + 1;
    while (close < text.length && text[close] !== ']' && text[close] !== '\n') close++;
    if (close === text.length) break;
    if (text[close] === '\n' || text[close + 1] !== '(') {
      open = text.indexOf('[', close + 1);
      continue;
    }
    let end = close + 2;
    while (end < text.length && text[end] !== ')' && text[end] !== '\n') end++;
    if (end === text.length) break;
    if (text[end] === '\n') {
      open = text.indexOf('[', end + 1);
      continue;
    }
    pieces.push(text.slice(kept, open > kept && text[open - 1] === '!' ? open - 1 : open), text.slice(open + 1, close));
    kept = end + 1;
    open = text.indexOf('[', kept);
  }
  return kept === 0 ? text : pieces.join('') + text.slice(kept);
}

const plainMarkdownText = (markdown) =>
  linkLabels(
    markdown
      .replace(/^ {0,3}(?:```|~~~).*$/gm, '')
      .replace(/^ {0,3}(?:#{1,6}|>|[-*+]|\d{1,9}[.)])[ \t]+/gm, '')
  ).replace(/\*\*|`/g, '');

function conversationTurnAnchor(turn) {
  const first = turn.parts.find((p) => p.kind !== 'image' || !String(p.ref || '').startsWith('codex-')) ?? turn.parts[0];
  const head = first === undefined ? '' : 'text' in first ? first.text.slice(0, 80) : JSON.stringify(first).slice(0, 80);
  return `${turn.role}|${turn.ts ?? ''}|${first?.kind ?? ''}|${head}`;
}

function searchableText(turn) {
  return turn.parts
    .flatMap((part) => (part.kind === 'text' && (turn.role === 'user' || part.phase !== 'commentary') ? [plainMarkdownText(part.text)] : []))
    .join('\n\n');
}

function textDigest(turn) {
  const text = turn.parts
    .flatMap((part) => (part.kind === 'text' && (turn.role === 'user' || part.phase !== 'commentary') ? [part.text] : []))
    .join('\n\n');
  let h = 0x811c9dc5;
  for (let i = 0; i < text.length; i++) h = Math.imul(h ^ text.charCodeAt(i), 0x01000193);
  return `${text.length.toString(36)}.${(h >>> 0).toString(36)}`;
}

export function searchPattern(query) {
  if (typeof query !== 'string' || query.length > MAX_SEARCH_QUERY) return null;
  const words = query.trim().split(/\s+/).filter((w) => w.length > 0);
  if (words.length === 0) return null;
  return new RegExp(words.map((w) => w.replace(/[\\^$.*+?()[\]{}|/]/g, '\\$&')).join('\\s+'), 'iu');
}

const SNIPPET_BEFORE = 32;
const SNIPPET_AFTER = 160;
const WORD_CUT = 16;
const squashWs = (t) => t.replace(/\s+/g, ' ');

function matchSnippet(text, pattern) {
  const found = pattern.exec(text);
  if (found === null) return null;
  const start = found.index;
  const end = start + found[0].length;
  const lead = Array.from(
    squashWs(text.slice(Math.max(0, start - SNIPPET_BEFORE * 4), start).replace(/^[\uDC00-\uDFFF]/, '')).trimStart()
  );
  const trail = Array.from(
    squashWs(text.slice(end, end + SNIPPET_AFTER * 4).replace(/[\uD800-\uDBFF]$/, '')).trimEnd()
  );
  const kept = lead.slice(-SNIPPET_BEFORE).join('');
  const sp = kept.indexOf(' ');
  const before =
    lead.length > SNIPPET_BEFORE || start > SNIPPET_BEFORE * 4
      ? `…${sp >= 0 && sp < WORD_CUT ? kept.slice(sp + 1) : kept}`
      : lead.join('');
  const shown = trail.slice(0, SNIPPET_AFTER).join('');
  const last = shown.lastIndexOf(' ');
  const after =
    trail.length > SNIPPET_AFTER || end + SNIPPET_AFTER * 4 < text.length
      ? `${last > shown.length - WORD_CUT ? shown.slice(0, last) : shown}…`
      : trail.join('');
  return { before, match: squashWs(found[0]), after };
}

function searchTurns(turns, pattern) {
  const matches = [];
  for (let i = turns.length - 1; i >= 0; i--) {
    const turn = turns[i];
    const snippet = matchSnippet(searchableText(turn), pattern);
    if (snippet === null) continue;
    matches.push({
      turn: conversationTurnAnchor(turn),
      role: turn.role,
      ts: turn.ts,
      text_digest: textDigest(turn),
      ...snippet,
    });
  }
  return matches;
}

export function searchAgyConversation(filePath, pattern, { before, historyId } = {}) {
  const started = performance.now();
  const matches = [];
  let cursor = before;
  let history = historyId;
  for (let pages = 1; ; pages++) {
    const page = readAgyConversationPage(filePath, {
      ...(cursor === undefined ? {} : { before: cursor }),
      ...(history === undefined ? {} : { history_id: history }),
      prompts: MAX_PAGE_PROMPTS,
    });
    if (history !== undefined && page.history_id !== history) throw new HistoryChanged();
    history = page.history_id;
    matches.push(...searchTurns(page.turns, pattern));
    if (page.cursor === null) return { history_id: history, matches, cursor: null };
    cursor = page.cursor;
    if (pages >= SEARCH_PAGES || matches.length >= SEARCH_MATCHES || performance.now() - started >= SEARCH_MS) {
      return { history_id: history, matches, cursor };
    }
  }
}

const SUMMARY_FENCE = /^\s*(?:`{3,}[^`]*|~{3,}.*)$/u;
const SUMMARY_LINK = /!?\[([^\]\n]{0,200})\]\(([^()\s]{1,2000})(?:\s+"[^"\n]{0,200}")?\)/gu;
const SUMMARY_LINK_TARGET = /[/.#:]/u;
const SUMMARY_BLOCK_MARK = /^\s*(?:#{1,6} |[-*+] |\d+[.)] |> )/u;
const RUNTIME_PARTS = new Set(['compact', 'notice', 'task_result', 'goal_wait']);
let graphemeSeg;

function plainSummary(text) {
  const words = [];
  let length = 0;
  for (const line of text.split('\n')) {
    if (length > PANE_SUMMARY_TEXT_MAX) break;
    if (SUMMARY_FENCE.test(line)) continue;
    const shown = line
      .replace(SUMMARY_BLOCK_MARK, '')
      .replace(SUMMARY_LINK, (link, label, target) => (SUMMARY_LINK_TARGET.test(target) ? label : link))
      .replace(/\s+/gu, ' ')
      .trim();
    if (!shown) continue;
    words.push(shown);
    length += shown.length + 1;
  }
  return words.join(' ');
}

function cutSummary(text) {
  if (text.length <= PANE_SUMMARY_TEXT_MAX) return text;
  if (typeof Intl.Segmenter === 'function') {
    graphemeSeg ??= new Intl.Segmenter(undefined, { granularity: 'grapheme' });
    let end = 0;
    for (const { segment } of graphemeSeg.segment(text)) {
      if (end + segment.length > PANE_SUMMARY_TEXT_MAX) break;
      end += segment.length;
    }
    return text.slice(0, end);
  }
  return text.slice(0, PANE_SUMMARY_TEXT_MAX);
}

export function summaryOfTurns(turns) {
  const userWrote = (turn) => turn.role === 'user' && !turn.parts.some((p) => RUNTIME_PARTS.has(p.kind));
  let newestUser = turns.length - 1;
  while (newestUser >= 0 && !userWrote(turns[newestUser])) newestUser--;
  const asked = newestUser >= 0 ? turns[newestUser].ts : null;

  for (let i = turns.length - 1; i >= 0; i--) {
    const turn = turns[i];
    const texts = turn.parts.flatMap((part) => {
      if (part.kind !== 'text') return [];
      const text = plainSummary(part.text);
      return text === '' ? [] : [{ part, text }];
    });
    let chosen;
    if (turn.role === 'user') {
      chosen = texts[0];
    } else {
      for (let j = texts.length - 1; j >= 0; j--) {
        if (texts[j].part.phase === 'final_answer') {
          chosen = texts[j];
          break;
        }
      }
      chosen ??= texts[texts.length - 1];
    }
    if (!chosen) continue;
    return {
      role: turn.role,
      text: cutSummary(chosen.text),
      at: turn.end_ts ?? turn.ts,
      asked_at: asked,
      ...(chosen.part.failed ? { failed: true } : {}),
    };
  }
  return null;
}

// ---------- 6. HTTP 路由拦截器 ----------

function pagePromptsParam(raw) {
  if (raw === null) return undefined;
  const parsed = Number(raw);
  return Number.isFinite(parsed) && parsed > 0 ? Math.floor(parsed) : undefined;
}

function sendJson(res, status, obj, extraHeaders = {}) {
  res.writeHead(status, {
    'Content-Type': 'application/json; charset=utf-8',
    ...extraHeaders,
  });
  res.end(JSON.stringify(obj));
}

export function createAgyProxy({
  resolveStore = resolveAgyStoreForPane,
  fetchUpstreamJson = null,
} = {}) {
  /**
   * 尝试接管 agy 只读聊天接口。
   * 返回 true 表示已接管并完成响应；返回 false 表示交回上游 Ovis 原样透传（Fail-safe）。
   */
  async function tryHandle(req, res, url) {
    if (req.method !== 'GET') return false;
    const pathname = url.pathname;

    // 1) GET /api/pane/conversation
    if (pathname === '/api/pane/conversation') {
      const paneId = url.searchParams.get('pane_id');
      if (!paneId) return false;
      const store = await resolveStore(paneId);
      if (!store) return false;
      const page = {
        before: url.searchParams.get('before') ?? undefined,
        since: url.searchParams.get('since') ?? undefined,
        from: url.searchParams.get('from') ?? undefined,
        history_id: url.searchParams.get('history_id') ?? undefined,
        prompts: pagePromptsParam(url.searchParams.get('prompts')),
      };
      try {
        const { version, ...conversation } = readAgyConversationPage(store.path, page);
        const etag = `W/"${version}"`;
        const serverTime = new Date().toISOString();
        const headers = {
          ETag: etag,
          'Cache-Control': 'no-store',
          'X-Server-Time': serverTime,
          'X-CodingHub-Agy-Proxy': 'jsonl',
        };
        const inm = String(req.headers['if-none-match'] || '').trim();
        if (inm && inm.replace(/^W\//, '') === etag.slice(2)) {
          res.writeHead(304, headers);
          res.end();
          return true;
        }
        sendJson(res, 200, { ...conversation, server_time: serverTime }, headers);
        return true;
      } catch (err) {
        if (err instanceof HistoryChanged) {
          sendJson(res, 409, { error: { code: 'history_changed', message: err.message } }, { 'Cache-Control': 'no-store' });
          return true;
        }
        return false; // Fail-safe 回退原版 Ovis
      }
    }

    // 2) GET /api/pane/conversation/tool-output
    if (pathname === '/api/pane/conversation/tool-output') {
      const paneId = url.searchParams.get('pane_id');
      const ref = url.searchParams.get('ref');
      if (!paneId || !ref || !AGY_TOOL_REF_RE.test(ref)) return false;
      const store = await resolveStore(paneId);
      if (!store) return false;
      try {
        const output = readAgyToolOutput(store.path, ref);
        if (output === null) {
          sendJson(res, 404, { error: { code: 'output_not_found', message: 'no such tool call in this pane\'s conversation' } });
          return true;
        }
        res.writeHead(200, {
          'Content-Type': 'text/plain; charset=utf-8',
          'Cache-Control': 'private, max-age=86400, immutable',
          'X-Content-Type-Options': 'nosniff',
          'X-CodingHub-Agy-Proxy': 'jsonl',
        });
        res.end(output);
        return true;
      } catch {
        return false;
      }
    }

    // 3) GET /api/pane/conversation/search
    if (pathname === '/api/pane/conversation/search') {
      const paneId = url.searchParams.get('pane_id');
      if (!paneId) return false;
      const store = await resolveStore(paneId);
      if (!store) return false;
      const query = url.searchParams.get('q') ?? '';
      const pattern = searchPattern(query);
      if (pattern === null) {
        sendJson(
          res,
          400,
          { error: { code: 'invalid_query', message: `q must hold a word and at most ${MAX_SEARCH_QUERY} characters` } },
          { 'Cache-Control': 'no-store' }
        );
        return true;
      }
      const before = url.searchParams.get('before') ?? undefined;
      const historyId = url.searchParams.get('history_id') ?? undefined;
      try {
        const result = searchAgyConversation(store.path, pattern, { before, historyId });
        sendJson(res, 200, result, { 'Cache-Control': 'no-store', 'X-CodingHub-Agy-Proxy': 'jsonl' });
        return true;
      } catch (err) {
        if (err instanceof HistoryChanged) {
          sendJson(res, 409, { error: { code: 'history_changed', message: err.message } }, { 'Cache-Control': 'no-store' });
          return true;
        }
        return false;
      }
    }

    // 4) GET /api/pane/summary（及兼容别名 /api/pane/conversation/summaries）
    if (pathname === '/api/pane/summary' || pathname === '/api/pane/conversation/summaries') {
      const paneIds = [...new Set(url.searchParams.getAll('pane_id').filter((id) => id.trim() !== ''))];
      if (paneIds.length === 0 || paneIds.length > PANE_SUMMARY_MAX_IDS) return false;
      const agyHandled = Object.create(null);
      const upstreamIds = [];
      let anyAgy = false;
      for (const paneId of paneIds) {
        const store = await resolveStore(paneId);
        if (!store) {
          upstreamIds.push(paneId);
          continue;
        }
        try {
          const conv = readAgyConversationPage(store.path, { prompts: 1 });
          agyHandled[paneId] = summaryOfTurns(conv.turns);
          anyAgy = true;
        } catch {
          upstreamIds.push(paneId);
        }
      }
      if (!anyAgy) return false;

      const merged = Object.create(null);
      let serverTime = new Date().toISOString();
      if (upstreamIds.length > 0 && typeof fetchUpstreamJson === 'function') {
        const qs = new URLSearchParams();
        for (const id of upstreamIds) qs.append('pane_id', id);
        const up = await fetchUpstreamJson(req, `${pathname}?${qs.toString()}`);
        if (up && up.status === 200 && up.json && isRecord(up.json.summaries)) {
          for (const [k, v] of Object.entries(up.json.summaries)) {
            merged[k] = v;
          }
          if (typeof up.json.server_time === 'string') serverTime = up.json.server_time;
        }
      }
      for (const [k, v] of Object.entries(agyHandled)) {
        merged[k] = v;
      }
      sendJson(
        res,
        200,
        { server_time: serverTime, summaries: merged },
        { 'Cache-Control': 'no-store', 'X-CodingHub-Agy-Proxy': 'jsonl' }
      );
      return true;
    }

    return false;
  }

  return { tryHandle };
}
