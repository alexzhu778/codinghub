// 历史会话首句与末句只读预览（阶段 133 · S2a）：
// 从各引擎原生会话 JSONL 中读取第一条与最后一条用户/助手文本（空白折叠后截断），
// 供门户的历史会话列表展示。全程只读：只打开会话文件读取，绝不改动任何文件；
// 路径严格限定在对应引擎的会话根目录内，软链逃逸直接拒绝。

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { StringDecoder } from 'node:string_decoder';

export const MAX_PREVIEW_CHARS = 120;
export const MAX_PREVIEW_IDS = 50;

const AGENT_RE = /^[a-z0-9_-]{1,24}$/i;
const SESSION_ID_RE = /^[A-Za-z0-9._-]{1,128}$/;
const ALLOWED_ROLES = new Set(['user', 'assistant', 'model', 'human']);
const SKIPPED_CONTENT_ITEM_TYPES = new Set([
  'thinking',
  'reasoning',
  'redacted_thinking',
  'tool_use',
  'toolcall',
  'function_call',
  'tool_result',
  'toolresult',
  'function_call_output',
  'custom_tool_call',
  'tool',
]);
const KNOWN_ENGINES = ['claude', 'codex', 'agy', 'pi', 'omp', 'kimi'];
const ENGINE_ALIASES = new Map([
  ['claude-code', 'claude'],
  ['claudecode', 'claude'],
  ['antigravity', 'agy'],
  ['antigravity-cli', 'agy'],
  ['kimi-code', 'kimi'],
]);

function previewError(code, statusCode, message) {
  const error = new Error(message);
  error.code = code;
  error.statusCode = statusCode;
  return error;
}

function invalidSessionIdResult(error) {
  return { ok: false, code: 'invalid_session_id', error, agent: null, id: null };
}

function normalizeMaxChars(maxChars) {
  const raw = maxChars && typeof maxChars === 'object'
    ? (maxChars.maxChars ?? maxChars.maxPreviewChars ?? maxChars.limit)
    : maxChars;
  const value = Number(raw);
  if (Number.isFinite(value) && value > 0) return Math.max(1, Math.floor(value));
  return MAX_PREVIEW_CHARS;
}

function isValidSessionId(sessionId) {
  if (typeof sessionId !== 'string' || sessionId.length === 0) return false;
  if (sessionId === '.' || sessionId === '..') return false;
  if (sessionId.includes('..')) return false;
  if (sessionId.includes('/') || sessionId.includes('\\') || sessionId.includes('\0')) return false;
  return SESSION_ID_RE.test(sessionId);
}

/**
 * 校验单个预览条目：支持字符串 `agent:sessionId` / 纯 `sessionId`，
 * 也支持对象 `{ agent, id }` / `{ agent, sessionId }`。
 * 返回 `{ ok: true, agent, id, raw }` 或 `{ ok: false, code: 'invalid_session_id', error, agent: null, id: null }`。
 */
export function validateSessionPreviewId(raw) {
  let agent = null;
  let sessionId = null;
  let rawText = '';

  if (raw && typeof raw === 'object' && !Array.isArray(raw)) {
    agent = raw.agent ?? null;
    sessionId = raw.id ?? raw.sessionId ?? null;
    if (agent === '') agent = null;
    if (typeof sessionId !== 'string') return invalidSessionIdResult('session id 非法');
    if (agent !== null && (typeof agent !== 'string' || !AGENT_RE.test(agent))) {
      return invalidSessionIdResult('agent 非法：仅允许 [A-Za-z0-9_-]{1,24}');
    }
    rawText = agent ? `${agent}:${sessionId}` : sessionId;
  } else {
    if (typeof raw !== 'string') return invalidSessionIdResult('session id 非法');
    rawText = raw;
    if (raw.includes('\0')) return invalidSessionIdResult('session id 非法');
    const colonIndex = raw.indexOf(':');
    if (colonIndex >= 0) {
      agent = raw.slice(0, colonIndex);
      const sepLen = raw.slice(colonIndex, colonIndex + 2) === '::' ? 2 : 1;
      sessionId = raw.slice(colonIndex + sepLen);
    } else {
      sessionId = raw;
    }
    if (agent !== null && !AGENT_RE.test(agent)) {
      return invalidSessionIdResult('agent 非法：仅允许 [A-Za-z0-9_-]{1,24}');
    }
  }

  if (!isValidSessionId(sessionId)) return invalidSessionIdResult('session id 非法');
  return { ok: true, agent: agent || null, id: sessionId, sessionId, raw: rawText };
}

/**
 * 解析 `ids` 查询参数：接受逗号分隔字符串、字符串/对象数组、`URLSearchParams`、
 * `URL`，或 `{ ids }` / `{ items }` 形态。空输入返回空清单；
 * 任一条目非法或超过上限返回 `{ ok: false, code: 'invalid_session_id', error }`。
 */
export function parseSessionPreviewIdsParam(rawParam) {
  const entries = [];

  const consumeString = (value) => {
    for (const part of String(value).split(',')) {
      const trimmed = part.trim();
      if (trimmed !== '') entries.push(trimmed);
    }
  };
  const consumeValue = (value) => {
    if (value === null || value === undefined) return;
    if (typeof value === 'string') {
      consumeString(value);
      return;
    }
    if (Array.isArray(value)) {
      for (const item of value) consumeValue(item);
      return;
    }
    if (typeof value === 'object') {
      if (value.searchParams && typeof value.searchParams.getAll === 'function') {
        consumeValue(value.searchParams.getAll('ids'));
        return;
      }
      if (typeof value.getAll === 'function') {
        consumeValue(value.getAll('ids'));
        return;
      }
      if (typeof value.get === 'function') {
        consumeValue(value.get('ids'));
        return;
      }
      if (Array.isArray(value.items)) {
        consumeValue(value.items);
        return;
      }
      if (typeof value.ids === 'string' || Array.isArray(value.ids)) {
        consumeValue(value.ids);
        return;
      }
      entries.push(value);
    }
  };

  consumeValue(rawParam);

  if (entries.length > MAX_PREVIEW_IDS) {
    return {
      ok: false,
      code: 'invalid_session_id',
      error: `ids 最多允许 ${MAX_PREVIEW_IDS} 个`,
      items: [],
    };
  }

  const items = [];
  for (const entry of entries) {
    const validated = validateSessionPreviewId(entry);
    if (!validated.ok) {
      return { ok: false, code: validated.code, error: validated.error, items: [] };
    }
    items.push({ agent: validated.agent, id: validated.id, raw: validated.raw });
  }
  return { ok: true, items };
}

function normalizePreviewItems(items) {
  if (items === null || items === undefined) return [];
  const parsed = parseSessionPreviewIdsParam(items);
  if (!parsed.ok) throw previewError('invalid_session_id', 400, parsed.error || 'session id 非法');
  return parsed.items;
}

/** 空白折叠并截断：超过上限时保留前 `maxChars - 1` 字符加省略号，总长严格不超过上限。 */
export function truncatePreviewText(text, maxChars = MAX_PREVIEW_CHARS) {
  const limit = normalizeMaxChars(maxChars);
  const collapsed = String(text ?? '').replace(/\s+/g, ' ').trim();
  if (collapsed.length <= limit) return collapsed;
  if (limit === 1) return '…';
  return `${collapsed.slice(0, limit - 1)}…`;
}

function isSkippedContentItem(item) {
  if (!item || typeof item !== 'object') return false;
  const type = String(item.type ?? item.role ?? '').toLowerCase();
  return SKIPPED_CONTENT_ITEM_TYPES.has(type);
}

function collectContentTexts(content, out) {
  if (content === null || content === undefined) return;
  if (typeof content === 'string') {
    out.push(content);
    return;
  }
  if (Array.isArray(content)) {
    for (const item of content) {
      if (isSkippedContentItem(item)) continue;
      collectContentTexts(item, out);
    }
    return;
  }
  if (typeof content === 'object') {
    if (isSkippedContentItem(content)) return;
    if (typeof content.text === 'string') {
      out.push(content.text);
      return;
    }
    if (content.content !== undefined) {
      collectContentTexts(content.content, out);
      return;
    }
    if (Array.isArray(content.parts)) {
      collectContentTexts(content.parts, out);
      return;
    }
    if (content.message !== undefined) {
      collectContentTexts(content.message, out);
    }
  }
}

function joinedTexts(parts) {
  return parts.length > 0 ? [parts.join('\n')] : [];
}

/** 与既有 agy 清洗口径一致：剥离 USER_INPUT 的 `<USER_REQUEST>` 信封。 */
function stripAgyEnvelope(text) {
  if (typeof text !== 'string' || !text.startsWith('<USER_REQUEST>')) return text;
  const end = text.lastIndexOf('</USER_REQUEST>');
  return end > 0 ? text.slice('<USER_REQUEST>'.length, end).replace(/^\n|\n$/g, '') : text;
}

function collectFromPayloadMessage(payload, out) {
  if (typeof payload.message === 'string') out.push(payload.message);
  else collectContentTexts(payload.message ?? payload.content ?? payload.text, out);
}

function extractTextsFromRecord(rec) {
  if (!rec || typeof rec !== 'object') return [];
  if (Array.isArray(rec)) {
    const out = [];
    for (const item of rec) out.push(...extractTextsFromRecord(item));
    return out;
  }

  // —— agy transcript_full.jsonl：USER_INPUT / PLANNER_RESPONSE 携 content
  if (rec.type === 'USER_INPUT') {
    const parts = [];
    collectContentTexts(rec.content ?? rec.text ?? rec.parts, parts);
    return parts.length > 0 ? [stripAgyEnvelope(parts.join('\n'))] : [];
  }
  if (rec.type === 'PLANNER_RESPONSE') {
    const parts = [];
    collectContentTexts(rec.content ?? rec.text ?? rec.parts, parts);
    return joinedTexts(parts);
  }
  if (rec.type === 'GENERIC' || rec.type === 'SYSTEM_MESSAGE') return [];

  // —— codex rollout 的 event_msg
  if (rec.type === 'event_msg' && rec.payload && typeof rec.payload === 'object') {
    const payload = rec.payload;
    if (payload.type === 'user_message' || payload.type === 'agent_message' || payload.type === 'assistant_message') {
      const parts = [];
      collectFromPayloadMessage(payload, parts);
      return joinedTexts(parts);
    }
    if (payload.type === 'message') {
      const role = String(payload.role || '').toLowerCase();
      if (role === '' || ALLOWED_ROLES.has(role)) {
        const parts = [];
        collectContentTexts(payload.content ?? payload.message ?? payload.text, parts);
        return joinedTexts(parts);
      }
      return [];
    }
    if (!payload.type) {
      const parts = [];
      collectFromPayloadMessage(payload, parts);
      return joinedTexts(parts);
    }
    return [];
  }

  // —— codex rollout 的 response_item
  if (rec.type === 'response_item' && rec.payload && typeof rec.payload === 'object') {
    const payload = rec.payload;
    if (payload.type === 'message') {
      const role = String(payload.role || '').toLowerCase();
      if (role === '' || ALLOWED_ROLES.has(role)) {
        const parts = [];
        collectContentTexts(payload.content ?? payload.message ?? payload.text, parts);
        return joinedTexts(parts);
      }
      return [];
    }
    if (payload.type === 'user_message' || payload.type === 'agent_message' || payload.type === 'assistant_message' || !payload.type) {
      const parts = [];
      collectFromPayloadMessage(payload, parts);
      return joinedTexts(parts);
    }
    return [];
  }

  // —— kimi wire.jsonl：context.append_message 携 { role, content } 信封
  if (rec.type === 'context.append_message' && rec.message && typeof rec.message === 'object') {
    const role = String(rec.message.role || 'user').toLowerCase();
    if (!ALLOWED_ROLES.has(role)) return [];
    const parts = [];
    collectContentTexts(rec.message.content ?? rec.message.text ?? rec.message.parts, parts);
    return joinedTexts(parts);
  }

  // —— claude / pi / omp 的 message 信封：{ message: { role, content } }
  if (rec.message && typeof rec.message === 'object' && !Array.isArray(rec.message)) {
    const role = String(rec.message.role || '').toLowerCase();
    const typeRole = String(rec.type || '').toLowerCase();
    if (ALLOWED_ROLES.has(role) || ALLOWED_ROLES.has(typeRole)) {
      const parts = [];
      collectContentTexts(rec.message.content ?? rec.message.text ?? rec.message.parts ?? rec.message.message, parts);
      return joinedTexts(parts);
    }
  }
  if (typeof rec.message === 'string') {
    const role = String(rec.role || rec.type || '').toLowerCase();
    if (ALLOWED_ROLES.has(role)) return [rec.message];
  }

  // —— 顶层 type 为 user / assistant（claude 等）
  if (rec.type === 'user' || rec.type === 'assistant') {
    const parts = [];
    collectContentTexts(rec.content ?? rec.text ?? rec.parts ?? rec.message, parts);
    return joinedTexts(parts);
  }

  // —— 顶层 role（agy / pi / omp 等简化行形）
  const topRole = String(rec.role || '').toLowerCase();
  if (ALLOWED_ROLES.has(topRole)) {
    const parts = [];
    if ('content' in rec || 'text' in rec || 'parts' in rec) {
      collectContentTexts(rec.content ?? rec.text ?? rec.parts, parts);
    } else if ('message' in rec) {
      collectContentTexts(rec.message, parts);
    }
    return joinedTexts(parts);
  }

  // —— pi 的 { type: 'message', content } 行形
  if (rec.type === 'message') {
    if (topRole === '' || ALLOWED_ROLES.has(topRole)) {
      const parts = [];
      collectContentTexts(rec.content ?? rec.text ?? rec.parts ?? rec.message, parts);
      return joinedTexts(parts);
    }
    return [];
  }

  // —— 通用 payload 信封兜底：{ payload: { message | content | text } }
  if (rec.payload && typeof rec.payload === 'object' && !Array.isArray(rec.payload)) {
    const payload = rec.payload;
    const payloadType = String(payload.type || '').toLowerCase();
    const role = String(payload.role || '').toLowerCase();
    const looksLikeConversation = payloadType === '' ||
      payloadType === 'user_message' || payloadType === 'agent_message' ||
      payloadType === 'assistant_message' || payloadType === 'message';
    if (looksLikeConversation && (role === '' || ALLOWED_ROLES.has(role))) {
      const parts = [];
      collectFromPayloadMessage(payload, parts);
      if (parts.length > 0) return joinedTexts(parts);
    }
  }

  // —— 纯 { content | text } 行形兜底：无角色且非工具/会话元信息行才收
  const typeLower = String(rec.type || '').toLowerCase();
  const blockedRole = topRole === 'system' || topRole === 'tool' || topRole === 'developer' || topRole === 'function';
  const blockedType = /tool|session|summary|compact|thinking|reasoning|status|meta/.test(typeLower);
  if (!blockedRole && !blockedType) {
    const parts = [];
    if (typeof rec.content === 'string' && rec.content !== '') parts.push(rec.content);
    else if (Array.isArray(rec.content) || Array.isArray(rec.parts)) collectContentTexts(rec.content ?? rec.parts, parts);
    else if (typeof rec.text === 'string') parts.push(rec.text);
    else if (typeof rec.message === 'string' && typeLower === '') parts.push(rec.message);
    if (parts.length > 0) return joinedTexts(parts);
  }

  return [];
}

/**
 * 只读解析单个 JSONL 文件，返回首条与末条用户/助手文本（空白折叠后截断到上限）。
 * 仅一条时 `lastLine` 为空字符串；坏行跳过不崩；读失败返回空预览。
 */
export async function extractPreviewFromJsonl(filePath, maxChars = MAX_PREVIEW_CHARS) {
  const limit = normalizeMaxChars(maxChars);
  const empty = { firstLine: '', lastLine: '' };
  if (typeof filePath !== 'string' || filePath === '') return empty;

  let handle;
  try {
    handle = await fs.promises.open(filePath, 'r');
  } catch {
    return empty;
  }

  let firstLine = null;
  let lastLine = null;
  let textCount = 0;
  const processLine = (line) => {
    const trimmed = String(line ?? '').trim();
    if (trimmed === '') return;
    let parsed;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      return;
    }
    const texts = typeof parsed === 'string' ? [parsed] : extractTextsFromRecord(parsed);
    for (const text of texts) {
      const preview = truncatePreviewText(text, limit);
      if (preview === '') continue;
      if (firstLine === null) firstLine = preview;
      lastLine = preview;
      textCount += 1;
    }
  };

  try {
    const decoder = new StringDecoder('utf8');
    const buffer = Buffer.allocUnsafe(64 * 1024);
    let position = 0;
    let partial = '';
    for (;;) {
      const { bytesRead } = await handle.read(buffer, 0, buffer.length, position);
      if (!bytesRead) break;
      position += bytesRead;
      partial += decoder.write(buffer.subarray(0, bytesRead));
      let newlineIndex = partial.indexOf('\n');
      while (newlineIndex >= 0) {
        processLine(partial.slice(0, newlineIndex));
        partial = partial.slice(newlineIndex + 1);
        newlineIndex = partial.indexOf('\n');
      }
      if (partial.length > 8 * 1024 * 1024) {
        processLine(partial);
        partial = '';
      }
    }
    partial += decoder.end();
    if (partial !== '') processLine(partial);
  } catch {
    return { firstLine: firstLine ?? '', lastLine: textCount > 1 ? (lastLine ?? '') : '' };
  } finally {
    try { await handle.close(); } catch { /* 已关闭 */ }
  }

  return { firstLine: firstLine ?? '', lastLine: textCount > 1 ? (lastLine ?? '') : '' };
}

function resolveHomeDir(opts = {}) {
  const candidate = [opts?.homeDir, opts?.home].find((v) => typeof v === 'string' && v.trim() !== '');
  if (!candidate) return os.homedir();
  const trimmed = candidate.trim();
  if (trimmed === '~') return os.homedir();
  if (trimmed.startsWith('~/')) return path.join(os.homedir(), trimmed.slice(2));
  return trimmed;
}

function normalizeEngine(agent) {
  if (!agent) return null;
  const lowered = String(agent).toLowerCase();
  return ENGINE_ALIASES.get(lowered) || lowered;
}

function engineRoots(homeDir, engine) {
  switch (engine) {
    case 'claude':
      return [path.join(homeDir, '.claude', 'projects')];
    case 'codex':
      return [path.join(homeDir, '.codex', 'sessions')];
    case 'agy':
      return [path.join(homeDir, '.gemini', 'antigravity-cli', 'brain')];
    case 'pi':
      return [path.join(homeDir, '.pi', 'agent', 'sessions')];
    case 'omp':
      return [path.join(homeDir, '.omp', 'agent', 'sessions')];
    case 'kimi':
      return [
        path.join(homeDir, '.kimi', 'sessions'),
        path.join(homeDir, '.kimi-code', 'sessions'),
      ];
    default:
      return [];
  }
}

function collectCandidateFiles(root, matchFn, maxDepth) {
  const out = [];
  if (!root) return out;
  let rootStat;
  try {
    rootStat = fs.statSync(root);
  } catch {
    return out;
  }
  if (!rootStat.isDirectory()) return out;

  const visitedRealDirs = new Set();
  const stack = [{ dir: root, depth: 0 }];
  while (stack.length > 0) {
    const { dir, depth } = stack.pop();
    let realDir;
    try {
      realDir = fs.realpathSync(dir);
    } catch {
      continue;
    }
    if (visitedRealDirs.has(realDir)) continue;
    visitedRealDirs.add(realDir);

    let entries;
    try {
      entries = fs.readdirSync(dir, { withFileTypes: true });
    } catch {
      continue;
    }
    entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));

    for (const entry of entries) {
      const full = path.join(dir, entry.name);
      if (entry.isSymbolicLink()) {
        let targetIsDirectory = false;
        let targetIsFile = false;
        try {
          const targetStat = fs.statSync(full);
          targetIsDirectory = targetStat.isDirectory();
          targetIsFile = targetStat.isFile();
        } catch {
          targetIsFile = entry.name.endsWith('.jsonl');
        }
        if (targetIsDirectory) {
          if (depth < maxDepth) stack.push({ dir: full, depth: depth + 1 });
        } else if (targetIsFile && matchFn(full, entry.name)) {
          out.push(full);
        }
        continue;
      }
      if (entry.isDirectory()) {
        if (depth < maxDepth) stack.push({ dir: full, depth: depth + 1 });
      } else if (entry.isFile() && matchFn(full, entry.name)) {
        out.push(full);
      }
    }
  }
  return out;
}

function locateCandidates(engine, sessionId, homeDir) {
  const candidates = [];
  for (const root of engineRoots(homeDir, engine)) {
    if (engine === 'agy') {
      for (const name of ['transcript.jsonl', 'transcript_full.jsonl']) {
        const candidate = path.join(root, sessionId, '.system_generated', 'logs', name);
        try {
          fs.lstatSync(candidate);
          candidates.push({ candidate, root });
        } catch { /* 不存在的候选跳过 */ }
      }
      continue;
    }
    const matchFn = engine === 'claude'
      ? (_full, name) => name === `${sessionId}.jsonl`
      : (full, name) => name.endsWith('.jsonl') && (name.includes(sessionId) || full.includes(sessionId));
    const maxDepth = engine === 'claude' ? 3 : 6;
    for (const candidate of collectCandidateFiles(root, matchFn, maxDepth)) {
      candidates.push({ candidate, root });
    }
  }
  return candidates;
}

function isPathInside(candidateReal, rootReal) {
  return candidateReal === rootReal || candidateReal.startsWith(rootReal + path.sep);
}

function selectValidatedCandidate(candidates) {
  const validated = [];
  for (const { candidate, root } of candidates) {
    let stat;
    try {
      stat = fs.lstatSync(candidate);
    } catch {
      continue;
    }
    // 候选文件本身必须是普通文件：软链文件一律拒绝打开（逃逸防线，且绝不读取）。
    if (stat.isSymbolicLink()) {
      throw previewError('forbidden_path', 403, '会话文件为软链，已拒绝读取');
    }
    if (!stat.isFile()) continue;

    let rootReal;
    let real;
    let dirReal;
    try {
      rootReal = fs.realpathSync(root);
      real = fs.realpathSync(candidate);
      dirReal = fs.realpathSync(path.dirname(candidate));
    } catch {
      continue;
    }
    if (!isPathInside(real, rootReal) || real === rootReal || !isPathInside(dirReal, rootReal)) {
      throw previewError('forbidden_path', 403, '会话文件路径越界，已拒绝读取');
    }

    let mtimeMs = 0;
    try {
      mtimeMs = fs.statSync(real).mtimeMs;
    } catch { /* 时间仅作择优排序 */ }
    validated.push({ real, mtimeMs });
  }
  validated.sort((a, b) => (b.mtimeMs - a.mtimeMs) || (a.real < b.real ? -1 : a.real > b.real ? 1 : 0));
  return validated[0]?.real || null;
}

function locateValidatedFile(engine, sessionId, homeDir) {
  const candidates = locateCandidates(engine, sessionId, homeDir);
  if (candidates.length === 0) return null;
  return selectValidatedCandidate(candidates);
}

/**
 * 读取单个历史会话的首句与末句：`readSessionPreview({ agent, id }, opts)`。
 * `opts.homeDir`（或 `opts.home`）缺省回落当前用户家目录；未命中返回空预览；
 * 软链逃逸抛 `forbidden_path`（403）错误，绝不读取；非法 id 抛 `invalid_session_id`（400）。
 */
export async function readSessionPreview(input, opts = {}) {
  const validated = validateSessionPreviewId(input);
  if (!validated.ok) throw previewError('invalid_session_id', 400, validated.error || 'session id 非法');

  const homeDir = resolveHomeDir(opts);
  const maxChars = normalizeMaxChars(opts?.maxChars ?? opts?.maxPreviewChars ?? opts?.limit);
  const engine = normalizeEngine(validated.agent);

  let fileReal = null;
  if (engine) {
    if (KNOWN_ENGINES.includes(engine)) {
      fileReal = locateValidatedFile(engine, validated.id, homeDir);
    }
  } else {
    for (const knownEngine of KNOWN_ENGINES) {
      fileReal = locateValidatedFile(knownEngine, validated.id, homeDir);
      if (fileReal) break;
    }
  }

  const preview = fileReal
    ? await extractPreviewFromJsonl(fileReal, maxChars)
    : { firstLine: '', lastLine: '' };
  return {
    ok: true,
    agent: validated.agent,
    id: validated.id,
    sessionId: validated.id,
    firstLine: preview.firstLine,
    lastLine: preview.lastLine,
    preview: { firstLine: preview.firstLine, lastLine: preview.lastLine },
  };
}

/**
 * 批量读取历史会话预览：`items` 可为条目数组、逗号分隔字符串或 `ids` 参数形态。
 * 返回 `{ ok: true, previews }`，键同时提供完整条目（`agent:id`）与纯 id 两种形态；
 * 任一条目非法抛 `invalid_session_id`（400），软链逃逸抛 `forbidden_path`（403）。
 */
export async function readSessionPreviews(items, opts = {}) {
  const normalized = normalizePreviewItems(items);
  const previews = {};
  for (const item of normalized) {
    const result = await readSessionPreview(item, opts);
    const entry = { firstLine: result.firstLine, lastLine: result.lastLine };
    previews[item.raw] = entry;
    if (item.raw !== item.id) previews[item.id] = entry;
  }
  return { ok: true, previews };
}
