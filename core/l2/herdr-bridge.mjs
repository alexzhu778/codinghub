// L2 herdr snapshot bridges (stage 108 S1 / T480).
//
// Two adapters sit between the event-driven L1 herdr client and the rest of
// the core:
//   · createEventDrivenCourierBridge: coalesces terminal events into a bounded
//     (40ms) `courier tick` so the mail courier reacts immediately instead of
//     waiting for its periodic sweep.
//   · createSnapshotHcAsync: serves read-only `hc ls` / `hc get` from the L1
//     in-memory snapshot (zero child processes) and transparently falls back to
//     the regular async hc runner for writes, an explicit HC_BIN, or outages.
//
// Layer red line: only Node globals are used here.  This module has no imports
// at all, never spawns synchronous child processes, and never terminates the
// host process.

/** Event kinds that should wake the mail courier immediately. */
export const DEFAULT_COURIER_TRIGGER_KINDS = Object.freeze(['status', 'turn', 'created', 'labels', 'missed']);

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function toText(value) {
  if (value === null || value === undefined) return '';
  if (typeof value === 'string') return value;
  if (typeof value === 'number' || typeof value === 'boolean' || typeof value === 'bigint') {
    return String(value);
  }
  return '';
}

function firstText(...values) {
  for (const value of values) {
    if (typeof value === 'string' && value !== '') return value;
  }
  return '';
}

/**
 * Extract the event kind from the supported listener shapes:
 *   ('missed', params) / ('event', params) / ({ kind | type })
 * The `('event', params)` form prefers `params.type` (herdr wire format) while
 * the single-object form prefers `kind` (bridge contract).
 */
function eventKindOf(methodOrEvent, maybeParams) {
  if (typeof methodOrEvent === 'string') {
    if (methodOrEvent === 'missed') return 'missed';
    const params = isPlainObject(maybeParams) ? maybeParams : {};
    if (methodOrEvent === 'event') return firstText(params.type, params.kind);
    return firstText(params.kind, params.type, methodOrEvent);
  }
  if (isPlainObject(methodOrEvent)) {
    if (methodOrEvent.method === 'missed') return 'missed';
    if (methodOrEvent.method === 'event' && isPlainObject(methodOrEvent.params)) {
      return firstText(methodOrEvent.params.type, methodOrEvent.params.kind);
    }
    return firstText(methodOrEvent.kind, methodOrEvent.type);
  }
  return '';
}

/**
 * Event-driven courier bridge.
 *
 * Every relevant herdr event starts one short timer.  Further events that
 * arrive while that timer is pending are counted as debounced and reuse the
 * same wake-up, bounding courier kicks to at most one per `debounceMs`.
 */
export function createEventDrivenCourierBridge({
  herdrClient,
  scheduleTick,
  debounceMs = 40,
  triggerKinds = DEFAULT_COURIER_TRIGGER_KINDS,
  now = () => Date.now(),
} = {}) {
  const allowedKinds = new Set();
  for (const kind of Array.isArray(triggerKinds) ? triggerKinds : []) {
    if (typeof kind === 'string' && kind !== '') allowedKinds.add(kind);
  }
  const delayMs = Math.max(0, Number(debounceMs) || 0);

  let timer = null;
  let stopped = false;
  let eventTriggeredTicks = 0;
  let debouncedEvents = 0;
  let lastEventAt = null;
  let lastEventKind = null;

  function fireTick() {
    if (stopped) return;
    eventTriggeredTicks += 1;
    try {
      const result = typeof scheduleTick === 'function' ? scheduleTick('herdr_event') : undefined;
      if (result && typeof result.catch === 'function') result.catch(() => {});
    } catch {
      /* The scheduler must never break event ingestion. */
    }
  }

  function onHerdrEvent(methodOrEvent, maybeParams) {
    if (stopped) return;
    const kind = eventKindOf(methodOrEvent, maybeParams);
    if (kind === '') return;
    if (kind !== 'missed' && !allowedKinds.has(kind)) return;

    lastEventAt = now();
    lastEventKind = kind;

    if (timer !== null) {
      debouncedEvents += 1;
      return;
    }

    timer = setTimeout(() => {
      timer = null;
      fireTick();
    }, delayMs);
    timer.unref?.();
  }

  let unsubscribe = null;
  try {
    const result = herdrClient?.subscribe?.(onHerdrEvent);
    if (typeof result === 'function') unsubscribe = result;
  } catch {
    unsubscribe = null;
  }

  function stop() {
    if (stopped) return;
    stopped = true;
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
    const off = unsubscribe;
    unsubscribe = null;
    if (typeof off === 'function') {
      try {
        off();
      } catch {
        /* Unsubscribe failures are harmless. */
      }
    }
  }

  function getMetrics() {
    return { eventTriggeredTicks, debouncedEvents, lastEventAt, lastEventKind };
  }

  return { stop, getMetrics };
}

function parseLsArgs(args) {
  if (!Array.isArray(args) || args.length === 0 || args[0] !== 'ls') return null;
  let all = false;
  for (let index = 1; index < args.length; index += 1) {
    const arg = args[index];
    if (arg === '--all') {
      all = true;
      continue;
    }
    if (arg === '--json') continue;
    // Unknown flags may change semantics (or be writes): never intercept.
    return null;
  }
  return { all };
}

function parseGetArgs(args) {
  if (!Array.isArray(args) || args.length === 0 || args[0] !== 'get') return null;
  const rest = args.slice(1).filter((arg) => arg !== '--json');
  if (rest.length !== 1) return null;
  const term = String(rest[0] ?? '').trim();
  if (term === '' || term.startsWith('-')) return null;
  return { term };
}

function rawOf(entry) {
  if (!isPlainObject(entry)) return null;
  return isPlainObject(entry.raw) ? entry.raw : entry;
}

function isLiveRaw(raw) {
  const state = toText(raw?.state).trim();
  return state === '' || state === 'live';
}

/**
 * Read-only `hc` adapter backed by the L1 snapshot.
 *
 * Snapshot hits serve `hc ls` / `hc get` with zero subprocesses.  Everything
 * else — writes, unknown flags, an explicit HC_BIN, a disconnected client, or
 * a failing fresh RPC — falls back to `fallbackHcAsync(args, timeoutMs)`
 * unchanged so callers cannot observe a behavioural difference.
 */
export function createSnapshotHcAsync({
  herdrClient,
  fallbackHcAsync,
  allowSnapshot = () => !String(process.env.HC_BIN ?? '').trim(),
} = {}) {
  let snapshotHits = 0;
  let fallbackCalls = 0;

  function fallback(args, timeoutMs) {
    fallbackCalls += 1;
    return fallbackHcAsync(args, timeoutMs);
  }

  function snapshotAllowed() {
    try {
      return Boolean(allowSnapshot());
    } catch {
      return false;
    }
  }

  function clientConnected() {
    try {
      const health = herdrClient?.getHealth?.();
      if (isPlainObject(health) && typeof health.connected === 'boolean') return health.connected;
    } catch {
      /* fall through to the next probe */
    }
    try {
      const stats = herdrClient?.getStats?.();
      if (isPlainObject(stats) && typeof stats.connected === 'boolean') return stats.connected;
    } catch {
      /* fall through to the next probe */
    }
    try {
      const connected = herdrClient?.isConnected?.();
      if (typeof connected === 'boolean') return connected;
    } catch {
      /* treat as disconnected */
    }
    return false;
  }

  async function snapshotLs({ all }) {
    let raws = [];
    if (typeof herdrClient?.listRawTerminals === 'function') {
      const listed = herdrClient.listRawTerminals();
      if (Array.isArray(listed)) raws = listed.filter(isPlainObject);
    }
    if (raws.length === 0) {
      if (typeof herdrClient?.listTerminals !== 'function') {
        throw new Error('herdr snapshot client cannot list terminals');
      }
      const result = await herdrClient.listTerminals({ all: true, fresh: true });
      const list = Array.isArray(result)
        ? result
        : (Array.isArray(result?.terminals) ? result.terminals : []);
      raws = list.map((entry) => rawOf(entry)).filter(isPlainObject);
    }
    const selected = all ? raws : raws.filter(isLiveRaw);
    snapshotHits += 1;
    return { status: 0, out: JSON.stringify({ terminals: selected }), err: '', error: null };
  }

  async function snapshotGet(term) {
    let raw = null;
    if (typeof herdrClient?.getRawTerminal === 'function') {
      const hit = herdrClient.getRawTerminal(term);
      if (isPlainObject(hit)) raw = hit;
    }
    if (raw === null) {
      if (typeof herdrClient?.getTerminal !== 'function') {
        throw new Error('herdr snapshot client cannot get terminal');
      }
      const result = await herdrClient.getTerminal(term, { fresh: true });
      const terminal = isPlainObject(result?.terminal) ? result.terminal : null;
      if (terminal !== null) raw = isPlainObject(terminal.raw) ? terminal.raw : terminal;
    }
    if (raw === null) {
      return { status: 1, out: '', err: 'not found', error: 'not_found' };
    }
    snapshotHits += 1;
    return { status: 0, out: JSON.stringify(raw), err: '', error: null };
  }

  async function hcAsync(args, timeoutMs) {
    if (!snapshotAllowed() || !clientConnected()) {
      return fallback(args, timeoutMs);
    }

    const ls = parseLsArgs(args);
    if (ls !== null) {
      try {
        return await snapshotLs(ls);
      } catch {
        return fallback(args, timeoutMs);
      }
    }

    const get = parseGetArgs(args);
    if (get !== null) {
      try {
        return await snapshotGet(get.term);
      } catch {
        return fallback(args, timeoutMs);
      }
    }

    return fallback(args, timeoutMs);
  }

  function getMetrics() {
    return { snapshotHits, fallbackCalls };
  }

  return { hcAsync, getMetrics };
}
