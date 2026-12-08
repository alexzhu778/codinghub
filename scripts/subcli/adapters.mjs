// Stage 083 S3: 无头子 CLI JSONL 事件解析、错误分类与 NEEDS_CONTEXT 检测
// 纯数据解析，绝不依赖进程退出码判终态。

import { getSubcliSpec } from '../engines.mjs';

const GENERIC_RATE_LIMIT_RE = /\b429\b|rate[_ -]?limit|too many requests/i;
const GENERIC_QUOTA_RE = /quota|insufficient_quota|billing|credit balance|exhausted/i;
const GENERIC_CONFIG_RE =
  /\b(?:400|401|403|404)\b|model.*not found|model unavailable|provider\.no-route|invalid[_ -]?api[_ -]?key|invalid credential|authentication_error|unauthorized|forbidden|permission_error|no api key/i;

function toEpochMs(ts) {
  if (typeof ts === 'number' && Number.isFinite(ts)) return ts;
  if (typeof ts === 'string' && ts.trim()) {
    const parsed = Date.parse(ts);
    if (Number.isFinite(parsed)) return parsed;
  }
  return null;
}

function normalizeLines(linesOrText) {
  if (Array.isArray(linesOrText)) return linesOrText;
  if (typeof linesOrText === 'string') return linesOrText.split(/\r?\n/);
  return [];
}

function createInitialState() {
  return {
    sessionId: null,
    finalText: '',
    stopReason: null,
    errorMessage: null,
    usage: {
      input: 0,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      totalTokens: 0,
      cost: 0,
    },
    autoRetryExhausted: false,
    settled: false,
    aborted: false,
    toolCalls: [],
    eventCount: 0,
    lastEventAt: null,
  };
}

function upsertToolCall(toolMap, toolCalls, entry) {
  const id = entry.id || `tool_${toolCalls.length + 1}`;
  const existing = toolMap.get(id);
  if (existing) {
    if (entry.name) existing.name = entry.name;
    if (entry.status) existing.status = entry.status;
    if (typeof entry.isError === 'boolean') existing.isError = entry.isError;
    return;
  }
  const rec = {
    id,
    name: entry.name || 'unknown',
    status: entry.status || 'running',
    isError: Boolean(entry.isError),
  };
  toolMap.set(id, rec);
  toolCalls.push(rec);
}

function accumulatePiUsage(usage, raw) {
  if (!raw || typeof raw !== 'object') return;
  usage.input += Number(raw.input) || 0;
  usage.output += Number(raw.output) || 0;
  usage.cacheRead += Number(raw.cacheRead) || 0;
  usage.cacheWrite += Number(raw.cacheWrite) || 0;
  usage.reasoning += Number(raw.reasoning ?? raw.reasoningTokens) || 0;
  usage.totalTokens += Number(raw.totalTokens) || 0;
  if (typeof raw.cost === 'number') {
    usage.cost += Number.isFinite(raw.cost) ? raw.cost : 0;
  } else if (raw.cost && typeof raw.cost === 'object') {
    usage.cost += Number(raw.cost.total) || 0;
  }
}

function extractPiAssistantText(content) {
  if (!Array.isArray(content)) return '';
  const parts = [];
  for (const item of content) {
    if (item && item.type === 'text' && typeof item.text === 'string') {
      parts.push(item.text);
    }
  }
  return parts.join('');
}

function parsePiOrOmpEvent(ev, state, toolMap, adapter) {
  const ts = toEpochMs(ev.timestamp) ?? toEpochMs(ev.message?.timestamp);
  if (ts !== null) state.lastEventAt = ts;

  if (ev.type === 'session' && typeof ev.id === 'string' && ev.id) {
    state.sessionId = ev.id;
    return;
  }

  if (ev.type === 'tool_execution_start') {
    upsertToolCall(toolMap, state.toolCalls, {
      id: ev.toolCallId,
      name: ev.toolName,
      status: 'running',
      isError: false,
    });
    return;
  }

  if (ev.type === 'tool_execution_end') {
    upsertToolCall(toolMap, state.toolCalls, {
      id: ev.toolCallId,
      name: ev.toolName,
      status: ev.isError ? 'error' : 'completed',
      isError: Boolean(ev.isError),
    });
    return;
  }

  if (ev.type === 'message_end' && ev.message && typeof ev.message === 'object') {
    const msg = ev.message;
    if (msg.role === 'toolResult') {
      upsertToolCall(toolMap, state.toolCalls, {
        id: msg.toolCallId,
        name: msg.toolName,
        status: msg.isError ? 'error' : 'completed',
        isError: Boolean(msg.isError),
      });
      return;
    }

    if (msg.role === 'assistant') {
      accumulatePiUsage(state.usage, msg.usage);
      if (Array.isArray(msg.content)) {
        for (const item of msg.content) {
          if (item && item.type === 'toolCall') {
            upsertToolCall(toolMap, state.toolCalls, {
              id: item.id,
              name: item.name,
              status: 'running',
              isError: false,
            });
          }
        }
      }
      const txt = extractPiAssistantText(msg.content);
      if (txt) state.finalText = txt;

      if (typeof msg.stopReason === 'string' && msg.stopReason) {
        state.stopReason = msg.stopReason;
        if (msg.stopReason === 'aborted') state.aborted = true;
      }

      if (typeof msg.errorMessage === 'string' && msg.errorMessage) {
        const prefix = msg.errorStatus && !msg.errorMessage.includes(String(msg.errorStatus))
          ? `${msg.errorStatus} `
          : '';
        state.errorMessage = `${prefix}${msg.errorMessage}`;
      }
    }
    return;
  }

  if (ev.type === 'auto_retry_start') {
    state.autoRetryExhausted = false;
    return;
  }

  if (ev.type === 'auto_retry_end') {
    if (ev.success === false) {
      state.autoRetryExhausted = true;
      if (typeof ev.finalError === 'string' && ev.finalError) {
        state.errorMessage = ev.finalError;
      }
      if (!state.stopReason) state.stopReason = 'error';
    } else if (ev.success === true) {
      state.autoRetryExhausted = false;
    }
    return;
  }

  if (ev.type === 'agent_end') {
    if (adapter === 'omp' && ev.isTerminal !== false) {
      state.settled = true;
    }
    if (ev.aborted === true) {
      state.aborted = true;
      state.stopReason = 'aborted';
    }
    return;
  }

  if (ev.type === 'agent_settled') {
    state.settled = true;
    if (ev.aborted === true) {
      state.aborted = true;
      state.stopReason = 'aborted';
    }
  }
}

function parseOpencodeEvent(ev, state, toolMap, textCtx) {
  const ts = toEpochMs(ev.timestamp);
  if (ts !== null) state.lastEventAt = ts;
  if (typeof ev.sessionID === 'string' && ev.sessionID) {
    state.sessionId = ev.sessionID;
  }

  if (ev.type === 'tool_use' && ev.part && typeof ev.part === 'object') {
    const part = ev.part;
    const status = part.state?.status || 'completed';
    upsertToolCall(toolMap, state.toolCalls, {
      id: part.id || part.partID,
      name: part.tool,
      status,
      isError: status === 'error',
    });
    return;
  }

  if (ev.type === 'text' && ev.part && typeof ev.part === 'object') {
    const msgId = ev.part.messageID || '';
    const txt = typeof ev.part.text === 'string' ? ev.part.text : '';
    if (msgId && msgId === textCtx.lastMessageId) {
      textCtx.buffer += txt;
    } else {
      textCtx.lastMessageId = msgId;
      textCtx.buffer = txt;
    }
    state.finalText = textCtx.buffer;
    return;
  }

  if (ev.type === 'step_finish' && ev.part && typeof ev.part === 'object') {
    const part = ev.part;
    const tokens = part.tokens || {};
    const input = Number(tokens.input) || 0;
    const output = Number(tokens.output) || 0;
    const cacheRead = Number(tokens.cache?.read) || 0;
    const cacheWrite = Number(tokens.cache?.write) || 0;
    const reasoning = Number(tokens.reasoning) || 0;
    state.usage.input += input;
    state.usage.output += output;
    state.usage.cacheRead += cacheRead;
    state.usage.cacheWrite += cacheWrite;
    state.usage.reasoning += reasoning;
    state.usage.totalTokens += input + output + cacheRead + cacheWrite + reasoning;
    state.usage.cost += Number(part.cost) || 0;

    const reason = part.reason;
    if (reason === 'tool-calls') {
      state.stopReason = 'toolUse';
      state.settled = false;
    } else if (reason === 'stop') {
      state.stopReason = 'stop';
      state.settled = true;
    } else if (reason === 'length' || reason === 'max_tokens') {
      state.stopReason = 'length';
      state.settled = true;
    } else if (reason === 'aborted' || reason === 'cancelled') {
      state.stopReason = 'aborted';
      state.aborted = true;
      state.settled = true;
    } else if (reason === 'error') {
      state.stopReason = 'error';
      state.settled = true;
    }
    return;
  }

  if (ev.type === 'error') {
    state.stopReason = 'error';
    state.settled = true;
    if (ev.error && typeof ev.error === 'object') {
      const msg = [ev.error.type, ev.error.message].filter(Boolean).join(': ');
      if (msg) state.errorMessage = msg;
    } else if (typeof ev.error === 'string' && ev.error) {
      state.errorMessage = ev.error;
    } else if (typeof ev.message === 'string' && ev.message) {
      state.errorMessage = ev.message;
    }
  }
}

export function parseEvents(cli, linesOrText) {
  const spec = getSubcliSpec(cli);
  const adapter = spec?.adapter || cli;
  if (adapter !== 'pi' && adapter !== 'omp' && adapter !== 'opencode') {
    throw new Error(`Unsupported subcli adapter: ${cli}`);
  }

  const state = createInitialState();
  const toolMap = new Map();
  const textCtx = { lastMessageId: '', buffer: '' };

  for (const item of normalizeLines(linesOrText)) {
    let ev = null;
    if (item && typeof item === 'object') {
      ev = item;
    } else if (typeof item === 'string') {
      const trimmed = item.trim();
      if (!trimmed || !trimmed.startsWith('{')) continue;
      try {
        ev = JSON.parse(trimmed);
      } catch {
        continue; // 坏 JSON 行容错跳过
      }
    }
    if (!ev || typeof ev !== 'object' || Array.isArray(ev)) continue;
    state.eventCount += 1;

    if (adapter === 'opencode') {
      parseOpencodeEvent(ev, state, toolMap, textCtx);
    } else {
      parsePiOrOmpEvent(ev, state, toolMap, adapter);
    }
  }

  return state;
}

function matchPatterns(patterns, msg) {
  if (!Array.isArray(patterns)) return false;
  for (const pat of patterns) {
    if (typeof pat !== 'string' || !pat) continue;
    try {
      if (new RegExp(pat, 'i').test(msg)) return true;
    } catch { /* ignore invalid pattern */ }
  }
  return false;
}

/**
 * 429 / 速率限制判定：硬性额度/账单耗尽（quota/billing/credit balance/exhausted）优先，
 * 其余命中 rateLimit 自定义模式或通用 429 / rate limit 文案的，一律视为可等待重派的 rate_limit。
 */
export function isRateLimitMessage(cli, errorMessage) {
  const msg = String(errorMessage ?? '').trim();
  if (!msg) return false;
  if (GENERIC_QUOTA_RE.test(msg)) return false;

  const patterns = getSubcliSpec(cli)?.errorPatterns;
  if (matchPatterns(patterns?.rateLimit, msg)) return true;
  return GENERIC_RATE_LIMIT_RE.test(msg);
}

export function classifyError(cli, errorMessage) {
  const msg = String(errorMessage ?? '').trim();
  if (!msg) return 'transient';

  const patterns = getSubcliSpec(cli)?.errorPatterns;
  // 429 / rate limit 优先于 patterns.quota 中的 429 / rate limit 冗余条目，
  // 但硬性 quota/billing/credit balance/exhausted 文案仍保持 quota。
  if (isRateLimitMessage(cli, msg)) return 'rate_limit';
  if (matchPatterns(patterns?.quota, msg)) return 'quota';
  if (matchPatterns(patterns?.config, msg)) return 'config';

  if (GENERIC_QUOTA_RE.test(msg)) return 'quota';
  if (GENERIC_CONFIG_RE.test(msg)) return 'config';
  return 'transient';
}

export function detectNeedsContext(finalText) {
  const trimmed = String(finalText ?? '').trimStart();
  if (!trimmed.startsWith('NEEDS_CONTEXT:')) return null;
  return trimmed.slice('NEEDS_CONTEXT:'.length).trim();
}
