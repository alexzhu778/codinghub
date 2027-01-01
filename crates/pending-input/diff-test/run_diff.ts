#!/usr/bin/env bun
/**
 * Differential equivalence test harness:
 * Generates deterministic random operation sequences across N seeds, feeds each
 * sequence to both the original Ovis TypeScript implementation (`server/pending-input.ts`)
 * and the Rust `diff_driver` binary, and compares return values, `changed` notifications,
 * and full visible state at every single step.
 */

import { spawn } from "bun";
import { resolve } from "node:path";

function parseArgs(argv: string[]) {
  const opts = {
    ovis: resolve(import.meta.dir, "../../../work/ovis"),
    bin: resolve(import.meta.dir, "../target/release/examples/diff_driver"),
    seeds: 100,
    steps: 5000,
    startSeed: 1,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--ovis" && argv[i + 1]) opts.ovis = resolve(argv[++i]);
    else if (a === "--bin" && argv[i + 1]) opts.bin = resolve(argv[++i]);
    else if (a === "--seeds" && argv[i + 1]) opts.seeds = Number(argv[++i]);
    else if (a === "--steps" && argv[i + 1]) opts.steps = Number(argv[++i]);
    else if (a === "--start-seed" && argv[i + 1]) opts.startSeed = Number(argv[++i]);
  }
  return opts;
}

const OPTS = parseArgs(process.argv.slice(2));
const tsMod = await import(resolve(OPTS.ovis, "server/pending-input.ts"));
const outcomeMod = await import(resolve(OPTS.ovis, "shared/submit-outcome.ts"));

const { PendingInputs, PendingInputError, samePendingIdentity, sameProcessBirth } = tsMod;
const { submitNotTyped } = outcomeMod;

// Deterministic PRNG (Mulberry32)
function makeRng(seed: number) {
  let s = seed >>> 0;
  return () => {
    s = (s + 0x6d2b79f5) >>> 0;
    let t = Math.imul(s ^ (s >>> 15), 1 | s);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function pick<T>(rng: () => number, arr: readonly T[]): T {
  return arr[Math.floor(rng() * arr.length)]!;
}

function randInt(rng: () => number, min: number, max: number): number {
  return min + Math.floor(rng() * (max - min + 1));
}

const OWNERS = ["a", "b", "bridge"] as const;
const PANES = ["p1", "p2", "p3"] as const;
const STATUSES = ["idle", "done", "working", "blocked", "unknown", "custom_status"] as const;
const FAULT_CODES = [
  "agent_blocked",
  "input_not_ready",
  "submit_changed",
  "submit_partial",
  "submit_failed",
  "pasted_not_sent",
  "pane_moved",
  "pending_lease_lost",
  "typed_while_waiting",
  "unknown_failure",
  "timeout",
  "disconnected",
] as const;
const ALL_SUBMIT_CODES = [
  ...FAULT_CODES,
  "read_only",
  "submit_timeout",
  "agent_not_ready",
  "pending_input_unsupported",
  "invalid_delivery",
  "invalid_submit_text",
  "invalid_submit_id",
  "pending_limit",
  "pending_not_found",
  "pending_busy",
  "invalid_pending_action",
  "pending_target_changed",
  "first_message_launch_ended",
  "not_attached",
  "attach_held",
  "pane_not_found",
  "retired_submit_id",
  "input_draft",
  "rewind_dialog_open",
  "held_input",
  "not_transmitted",
  "capabilities_unknown",
  "agent_only_unsupported",
  "pending_hold_unsupported",
  "some_other_code",
] as const;

const EDGE_TEXTS = [
  "hello",
  "second msg",
  "\u0085", // NEL: NOT whitespace in JS trim(), IS whitespace in Rust char::is_whitespace()
  " \t\n\r\u00A0\u2028\u2029\u3000\uFEFF",
  "",
  "a".repeat(20001),
  "😀".repeat(10001), // 20002 UTF-16 code units, 10001 Unicode scalars
  "😀".repeat(10000), // 20000 UTF-16 code units (exact boundary)
] as const;

function randomIdentity(rng: () => number) {
  const agents = ["claude", "codex", null] as const;
  const terms = ["t1", "t2"] as const;
  const optStr = [null, "s1", "s2"] as const;
  const optPid = [null, 10, 11] as const;
  const optBirth = [null, 100_000, 100_500, 101_000, 101_001] as const;
  const id: Record<string, unknown> = {
    agent: pick(rng, agents),
    terminalId: pick(rng, terms),
    session: pick(rng, optStr),
  };
  if (rng() < 0.7) id.processPid = pick(rng, optPid);
  if (rng() < 0.7) id.processBirth = pick(rng, optBirth);
  if (rng() < 0.5) id.omoSession = pick(rng, optStr);
  if (rng() < 0.5) id.claudeSession = pick(rng, optStr);
  return id;
}

function generateOps(seed: number, steps: number) {
  const rng = makeRng(seed);
  const ops: Array<Record<string, unknown>> = [];
  let reqSeq = 1;
  let maxRecords = 0;
  let maxWaits = 0;
  let maxResends = 0;
  let approxNow = 10_000;
  const activeResendIndices: number[] = [];

  for (let step = 0; step < steps; step++) {
    const r = rng();
    if (r < 0.08) {
      // AdvanceTime (sometimes wall clock jumps backward/forward while elapsed is monotonic)
      const deltaElapsed = pick(rng, [0, 1, 10, 50, 100, 150, 30_000, 60_001]);
      const deltaNow = rng() < 0.15 ? randInt(rng, -500, 500) : deltaElapsed;
      approxNow += deltaNow;
      ops.push({ op: "advance_time", delta_now: deltaNow, delta_elapsed: deltaElapsed });
    } else if (r < 0.22) {
      // Enqueue
      const owner = pick(rng, OWNERS);
      const pane = pick(rng, PANES);
      const reuseReq = rng() < 0.12 && reqSeq > 1;
      const request_id = reuseReq ? randInt(rng, 1, reqSeq - 1) : reqSeq++;
      const text = rng() < 0.2 ? pick(rng, EDGE_TEXTS) : `msg-${request_id}-${randInt(rng, 0, 2)}`;
      const held = rng() < 0.25;
      const agent_only = rng() < 0.2;
      const fault = rng() < 0.15 ? { code: pick(rng, FAULT_CODES), message: "enq fault" } : null;
      ops.push({ op: "enqueue", owner, pane, request_id, text, held, agent_only, fault });
      maxRecords++;
    } else if (r < 0.29 && maxRecords > 0) {
      ops.push({ op: "claim", rec_idx: randInt(rng, 0, maxRecords - 1), automatic: rng() < 0.5 });
    } else if (r < 0.34 && maxRecords > 0) {
      ops.push({
        op: "committing",
        rec_idx: randInt(rng, 0, maxRecords - 1),
        steering: rng() < 0.4,
        restarting: rng() < 0.25,
        read_mark: rng() < 0.5 ? randInt(rng, 0, 10) : null,
      });
    } else if (r < 0.37) {
      ops.push({ op: "typed_at_once", pane: pick(rng, PANES), steering: rng() < 0.5 });
    } else if (r < 0.40) {
      ops.push({ op: "await_turn", pane: pick(rng, PANES) });
      maxWaits++;
    } else if (r < 0.43 && maxWaits > 0) {
      ops.push({
        op: "turn_over",
        pane: pick(rng, PANES),
        wait_idx: randInt(rng, 0, maxWaits - 1),
        told: rng() < 0.5,
      });
    } else if (r < 0.50 && maxRecords > 0) {
      const hasFault = rng() < 0.55;
      ops.push({
        op: "settle",
        rec_idx: randInt(rng, 0, maxRecords - 1),
        fault: hasFault ? { code: pick(rng, FAULT_CODES), message: "settle fault" } : null,
        uncertain: pick(rng, ["none", "uncertain", "preserve-turn"]),
        retry_when_ready: rng() < 0.4,
        with_turn: rng() < 0.3,
      });
    } else if (r < 0.53 && maxRecords > 0) {
      ops.push({ op: "confirm_recorded", rec_idx: randInt(rng, 0, maxRecords - 1), remember: rng() < 0.6 });
    } else if (r < 0.58 && maxRecords > 0) {
      ops.push({ op: "discard", rec_idx: randInt(rng, 0, maxRecords - 1), withdrawal_only: rng() < 0.4 });
    } else if (r < 0.65) {
      ops.push({ op: "status", pane: pick(rng, PANES), status: pick(rng, STATUSES) });
    } else if (r < 0.69) {
      ops.push({
        op: "baseline",
        pane: pick(rng, PANES),
        status: pick(rng, STATUSES),
        asked_at: approxNow + randInt(rng, -200, 200),
      });
    } else if (r < 0.72) {
      ops.push({
        op: "observe",
        pane: pick(rng, PANES),
        status: pick(rng, STATUSES),
        mark: randInt(rng, 0, 8),
      });
    } else if (r < 0.74) {
      ops.push({ op: "forget", pane: pick(rng, PANES) });
    } else if (r < 0.77) {
      ops.push({
        op: "hold",
        owner: pick(rng, OWNERS),
        pane: rng() < 0.5 ? pick(rng, PANES) : null,
        fault: rng() < 0.5 ? { code: pick(rng, FAULT_CODES), message: "hold fault" } : null,
      });
    } else if (r < 0.79 && maxRecords > 0) {
      ops.push({
        op: "hold_item",
        rec_idx: randInt(rng, 0, maxRecords - 1),
        fault: { code: pick(rng, FAULT_CODES), message: "hold item" },
      });
    } else if (r < 0.81 && maxRecords > 0) {
      ops.push({
        op: "rehold",
        rec_idx: randInt(rng, 0, maxRecords - 1),
        fault: { code: pick(rng, FAULT_CODES), message: "rehold" },
      });
    } else if (r < 0.83) {
      ops.push({
        op: "hold_pane",
        pane: pick(rng, PANES),
        fault: { code: pick(rng, FAULT_CODES), message: "hold pane" },
      });
    } else if (r < 0.85) {
      ops.push({
        op: "hold_queued",
        pane: pick(rng, PANES),
        fault: { code: pick(rng, FAULT_CODES), message: "hold queued" },
      });
    } else if (r < 0.87) {
      ops.push({
        op: "waiting_for",
        pane: pick(rng, PANES),
        waiting: rng() < 0.5 ? "omp_starting" : null,
      });
    } else if (r < 0.885 && maxRecords > 0) {
      ops.push({
        op: "sending_waits_for",
        rec_idx: randInt(rng, 0, maxRecords - 1),
        waiting: rng() < 0.5 ? "omp_starting" : null,
      });
    } else if (r < 0.915) {
      ops.push({
        op: "move_pane",
        from: pick(rng, PANES),
        to: pick(rng, PANES),
        fault: { code: "pane_moved", message: "moved" },
      });
    } else if (r < 0.93) {
      ops.push({ op: "close", owner: pick(rng, OWNERS) });
    } else if (r < 0.95) {
      ops.push({ op: "expire" });
    } else if (r < 0.975) {
      // BeginResend (intentionally reuses existing pending IDs across panes to stress move collisions)
      const idNum = maxRecords > 0 && rng() < 0.8 ? randInt(rng, 1, Math.min(maxRecords, 12)) : randInt(rng, 1, 5);
      const id = rng() < 0.85 ? `pending-${idNum}` : `saved-${idNum}`;
      ops.push({
        op: "begin_resend",
        pane: pick(rng, PANES),
        id,
        fingerprint: pick(rng, ["fp1", "fp2"]),
        generation: randInt(rng, 0, 2),
      });
      activeResendIndices.push(maxResends);
      maxResends++;
    } else if (r < 0.985 && activeResendIndices.length > 0) {
      const idx = pick(rng, activeResendIndices);
      const ok = rng() < 0.45;
      const reply = ok
        ? { ok: true }
        : { ok: false, code: pick(rng, FAULT_CODES), message: rng() < 0.5 ? "err msg" : undefined };
      ops.push({ op: "complete_resend", handle_idx: idx, reply });
    } else if (r < 0.990 && activeResendIndices.length > 0) {
      ops.push({ op: "fail_resend", handle_idx: pick(rng, activeResendIndices) });
    } else if (r < 0.994 && maxResends > 0) {
      ops.push({ op: "resend_reply", handle_idx: randInt(rng, 0, maxResends - 1) });
    } else if (r < 0.996) {
      ops.push({
        op: "get_record",
        owner: pick(rng, OWNERS),
        pane: pick(rng, PANES),
        id: `pending-${randInt(rng, 1, Math.max(1, maxRecords))}`,
      });
    } else if (r < 0.998) {
      ops.push({
        op: "check_identity",
        before: randomIdentity(rng),
        after: randomIdentity(rng),
        platform: pick(rng, ["darwin", "linux", "win32"]),
      });
    } else if (r < 0.999) {
      ops.push({
        op: "check_birth",
        before: 100_000,
        after: pick(rng, [99_000, 100_000, 100_500, 101_000, 101_001]),
        platform: pick(rng, ["darwin", "linux", "win32"]),
      });
    } else {
      ops.push({ op: "check_submit_not_typed", code: pick(rng, ALL_SUBMIT_CODES) });
    }
  }
  return ops;
}

function captureTsState(queue: any, owners: readonly string[], panes: readonly string[], knownIds: string[]) {
  const lists: Record<string, Record<string, unknown>> = {};
  for (const owner of owners) {
    lists[owner] = {};
    for (const pane of panes) lists[owner][pane] = queue.list(owner, pane);
  }
  const paneState: Record<string, unknown> = {};
  for (const pane of panes) {
    const n = queue.next(pane);
    paneState[pane] = {
      next: n ? n.message.id : null,
      waiting: queue.waiting(pane),
      holds: queue.holds(pane),
      current: queue.current(pane) ?? null,
      mark: queue.mark(pane),
    };
  }
  const idState: Record<string, unknown> = {};
  for (const id of knownIds) {
    const outcomes: Record<string, Record<string, unknown>> = {};
    const retains: Record<string, boolean> = {};
    for (const owner of owners) {
      retains[owner] = queue.retains(owner, id);
      outcomes[owner] = {};
      for (const pane of panes) outcomes[owner][pane] = queue.outcome(owner, pane, id) ?? null;
    }
    const agent_only: Record<string, boolean> = {};
    for (const pane of panes) agent_only[pane] = queue.agentOnly(pane, id);
    idState[id] = { outcomes, retains, agent_only };
  }
  return { lists, panes: paneState, ids: idState };
}

function normalize(v: unknown): unknown {
  if (v === undefined) return null;
  if (v === null || typeof v !== "object") return v;
  if (Array.isArray(v)) return v.map(normalize);
  const obj = v as Record<string, unknown>;
  const out: Record<string, unknown> = {};
  for (const k of Object.keys(obj).sort()) {
    if (obj[k] !== undefined) out[k] = normalize(obj[k]);
  }
  return out;
}

function deepEqual(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (a === undefined) return b === null || b === undefined;
  if (b === undefined) return a === null;
  if (a === null || b === null || typeof a !== "object" || typeof b !== "object") return false;
  if (Array.isArray(a)) {
    if (!Array.isArray(b) || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) if (!deepEqual(a[i], b[i])) return false;
    return true;
  }
  if (Array.isArray(b)) return false;
  const ao = a as Record<string, unknown>;
  const bo = b as Record<string, unknown>;
  let aCount = 0;
  for (const k in ao) {
    const av = ao[k];
    if (av === undefined) continue;
    aCount++;
    if (!deepEqual(av, bo[k])) return false;
  }
  let bCount = 0;
  for (const k in bo) {
    if (bo[k] !== undefined) bCount++;
  }
  return aCount === bCount;
}

interface ResendTrack {
  resolve?: (reply: any) => void;
  reject?: (err: Error) => void;
  settledReply: any | null;
  settledAt?: number;
  expired: boolean;
  settled: boolean;
  failed: boolean;
  promise: Promise<any>;
}

async function runTsBatch(ops: Array<Record<string, unknown>>, startTimeoutMs: number) {
  let now = 10_000;
  let elapsed = 10_000;
  let idSeq = 0;
  const notifications: Array<Record<string, unknown>> = [];
  const queue = new PendingInputs(
    (owner: string, pane: string, messages: unknown[], removed?: unknown[]) => {
      notifications.push({ owner, pane, messages, removed: removed ?? null });
    },
    () => now,
    startTimeoutMs,
    () => `pending-${++idSeq}`,
    (owner: string) => owner === "bridge",
    () => elapsed,
  );

  const records: any[] = [];
  const knownIds: string[] = [];
  const knownIdSet = new Set<string>();
  const waits: any[] = [];
  const resendTracks: Array<ResendTrack | null> = [];
  const promiseToTrack = new Map<Promise<any>, ResendTrack>();
  const results: Array<{ ret: unknown; notifications: unknown[]; state: unknown }> = [];

  for (const op of ops) {
    notifications.length = 0;
    let ret: unknown = null;

    switch (op.op) {
      case "advance_time":
        now += op.delta_now as number;
        elapsed += op.delta_elapsed as number;
        ret = { now, elapsed };
        break;
      case "enqueue": {
        try {
          const rec = queue.enqueue(
            op.owner,
            op.pane,
            op.request_id,
            op.text,
            "lease",
            { agent: "claude", terminalId: "t1", session: null },
            op.held,
            op.agent_only,
            op.fault ?? undefined,
          );
          const id = rec.message.id;
          if (!knownIdSet.has(id)) {
            knownIdSet.add(id);
            knownIds.push(id);
          }
          records.push(rec);
          ret = { ok: true, id, message: { ...rec.message } };
        } catch (e: any) {
          if (e instanceof PendingInputError) ret = { ok: false, code: e.code, message: e.message };
          else throw e;
        }
        break;
      }
      case "claim":
        ret = (op.rec_idx as number) < records.length ? queue.claim(records[op.rec_idx as number], op.automatic) : null;
        break;
      case "committing":
        if ((op.rec_idx as number) < records.length) {
          queue.committing(records[op.rec_idx as number], op.steering, op.restarting, op.read_mark ?? undefined);
        }
        break;
      case "typed_at_once":
        queue.typedAtOnce(op.pane, op.steering);
        break;
      case "await_turn":
        waits.push(queue.awaitTurn(op.pane));
        ret = waits.length - 1;
        break;
      case "turn_over":
        if ((op.wait_idx as number) < waits.length) queue.turnOver(op.pane, waits[op.wait_idx as number], op.told);
        break;
      case "settle":
        if ((op.rec_idx as number) < records.length) {
          const unc = op.uncertain === "preserve-turn" ? "preserve-turn" : op.uncertain === "uncertain";
          const turn = op.with_turn ? { turn_id: "turn-1", receipt: { k: "v" } } : undefined;
          queue.settle(records[op.rec_idx as number], op.fault ?? undefined, unc, op.retry_when_ready, turn);
        }
        break;
      case "confirm_recorded":
        ret = (op.rec_idx as number) < records.length ? queue.confirmRecorded(records[op.rec_idx as number], () => op.remember) : null;
        break;
      case "discard":
        ret = (op.rec_idx as number) < records.length ? queue.discard(records[op.rec_idx as number], op.withdrawal_only) : null;
        break;
      case "status":
        queue.status(op.pane, op.status);
        break;
      case "baseline":
        queue.baseline(op.pane, op.status, op.asked_at);
        break;
      case "observe":
        queue.observe(op.pane, op.status, op.mark);
        break;
      case "forget":
        queue.forget(op.pane);
        break;
      case "hold":
        queue.hold(op.owner, op.pane ?? undefined, op.fault ?? undefined);
        break;
      case "hold_item":
        if ((op.rec_idx as number) < records.length) queue.holdItem(records[op.rec_idx as number], op.fault);
        break;
      case "rehold":
        if ((op.rec_idx as number) < records.length) queue.rehold(records[op.rec_idx as number], op.fault);
        break;
      case "hold_pane":
        queue.holdPane(op.pane, op.fault);
        break;
      case "hold_queued":
        queue.holdQueued(op.pane, op.fault);
        break;
      case "waiting_for":
        queue.waitingFor(op.pane, op.waiting ?? undefined);
        break;
      case "sending_waits_for":
        if ((op.rec_idx as number) < records.length) queue.sendingWaitsFor(records[op.rec_idx as number], op.waiting ?? undefined);
        break;
      case "move_pane":
        queue.move(op.from, op.to, op.fault);
        break;
      case "close":
        queue.close(op.owner);
        break;
      case "expire":
        for (const t of resendTracks) {
          if (t && t.settled && t.settledAt !== undefined && elapsed - t.settledAt >= 60_000) t.expired = true;
        }
        ret = queue.expire();
        break;
      case "begin_resend": {
        for (const t of resendTracks) {
          if (t && t.settled && t.settledAt !== undefined && elapsed - t.settledAt >= 60_000) t.expired = true;
        }
        const id = op.id as string;
        if (!knownIdSet.has(id)) {
          knownIdSet.add(id);
          knownIds.push(id);
        }
        let taskInvoked = false;
        let resolver!: (v: any) => void;
        let rejecter!: (e: Error) => void;
        const deferred = new Promise<any>((res, rej) => {
          resolver = res;
          rejecter = rej;
        });
        try {
          const p: Promise<any> = queue.resend(
            op.pane,
            id,
            op.fingerprint,
            () => {
              taskInvoked = true;
              return deferred;
            },
            op.generation,
          );
          // Flush one microtask tick so Promise.resolve().then(task) runs if a new entry was created
          await Promise.resolve();
          const existing = promiseToTrack.get(p);
          if (existing) {
            if (existing.settled) {
              resendTracks.push(null);
              ret = { kind: "immediate", reply: existing.settledReply };
            } else if (existing.failed) {
              resendTracks.push(null);
              ret = { kind: "failed" };
            } else {
              resendTracks.push(existing);
              ret = { kind: "in_flight" };
            }
          } else if (taskInvoked) {
            const track: ResendTrack = {
              resolve: resolver,
              reject: rejecter,
              settledReply: null,
              settled: false,
              failed: false,
              promise: p,
            };
            p.then(
              (r) => {
                track.settled = true;
                track.settledReply = r;
                track.settledAt = elapsed;
              },
              () => {
                track.failed = true;
              },
            );
            promiseToTrack.set(p, track);
            resendTracks.push(track);
            ret = { kind: "started" };
          } else {
            const immediateReply = await p;
            resendTracks.push(null);
            ret = { kind: "immediate", reply: immediateReply };
          }
        } catch (e: any) {
          resendTracks.push(null);
          if (e instanceof PendingInputError) ret = { kind: "error", code: e.code, message: e.message };
          else throw e;
        }
        break;
      }
      case "complete_resend": {
        const track = resendTracks[op.handle_idx as number];
        if (track && !track.settled && !track.failed && track.resolve) {
          track.resolve(op.reply);
          const settled = await track.promise;
          ret = settled;
        } else {
          ret = null;
        }
        break;
      }
      case "fail_resend": {
        const track = resendTracks[op.handle_idx as number];
        if (track && !track.settled && !track.failed && track.reject) {
          track.reject(new Error("boom"));
          try {
            await track.promise;
          } catch {}
        }
        break;
      }
      case "resend_reply": {
        const track = resendTracks[op.handle_idx as number];
        ret = track && track.settled ? { __resendReplyCheck: true, reply: track.settledReply, expired: !!track.expired } : null;
        break;
      }
      case "get_record": {
        const got = queue.get(op.owner, op.pane, op.id);
        ret = got ? { ...got.message } : null;
        break;
      }
      case "check_identity":
        ret = samePendingIdentity(op.before, op.after, op.platform);
        break;
      case "check_birth":
        ret = sameProcessBirth(op.before, op.after, op.platform);
        break;
      case "check_submit_not_typed":
        ret = submitNotTyped(op.code);
        break;
    }

    results.push({
      ret,
      notifications: [...notifications],
      state: captureTsState(queue, OWNERS, PANES, knownIds),
    });
  }
  return results;
}

const t0 = performance.now();
const opCounts = new Map<string, number>();

const proc = spawn([OPTS.bin], {
  stdin: "pipe",
  stdout: "pipe",
  stderr: "inherit",
});

const reader = proc.stdout.getReader();
const decoder = new TextDecoder();
let stdoutBuf = "";

async function readLine(): Promise<string> {
  while (true) {
    const nl = stdoutBuf.indexOf("\n");
    if (nl !== -1) {
      const line = stdoutBuf.slice(0, nl);
      stdoutBuf = stdoutBuf.slice(nl + 1);
      return line;
    }
    const { value, done } = await reader.read();
    if (done) throw new Error("Rust diff_driver exited unexpectedly");
    stdoutBuf += decoder.decode(value, { stream: true });
  }
}

let totalSteps = 0;
for (let i = 0; i < OPTS.seeds; i++) {
  const seed = OPTS.startSeed + i;
  const startTimeoutMs = 100;
  const ops = generateOps(seed, OPTS.steps);
  for (const op of ops) {
    const name = op.op as string;
    opCounts.set(name, (opCounts.get(name) ?? 0) + 1);
  }

  // Send batch to Rust driver
  const batchLine = JSON.stringify({
    owners: OWNERS,
    panes: PANES,
    start_timeout_ms: startTimeoutMs,
    ops,
  });
  proc.stdin.write(batchLine + "\n");
  await proc.stdin.flush();

  // Run TS side
  const tsResults = await runTsBatch(ops, startTimeoutMs);

  // Compare step-by-step against Rust stdout
  for (let step = 0; step < ops.length; step++) {
    const rustRaw = await readLine();
    const rustStep = JSON.parse(rustRaw) as { ret: unknown; notifications: unknown[]; state: unknown };
    const tsStep = tsResults[step]!;

    const isResendReplyCheck =
      tsStep.ret !== null &&
      typeof tsStep.ret === "object" &&
      (tsStep.ret as Record<string, unknown>).__resendReplyCheck === true;
    const retMatches = isResendReplyCheck
      ? ((tsStep.ret as Record<string, unknown>).expired
          ? rustStep.ret === null || deepEqual((tsStep.ret as Record<string, unknown>).reply, rustStep.ret)
          : deepEqual((tsStep.ret as Record<string, unknown>).reply, rustStep.ret))
      : deepEqual(tsStep.ret, rustStep.ret);
    if (!retMatches) {
      console.error(`MISMATCH in ret at seed=${seed} step=${step} op=${JSON.stringify(ops[step])}`);
      console.error("TS  :", JSON.stringify(tsStep.ret));
      console.error("RUST:", JSON.stringify(rustStep.ret));
      process.exit(1);
    }
    if (!deepEqual(tsStep.notifications, rustStep.notifications)) {
      console.error(`MISMATCH in notifications at seed=${seed} step=${step} op=${JSON.stringify(ops[step])}`);
      console.error("TS  :", JSON.stringify(tsStep.notifications));
      console.error("RUST:", JSON.stringify(rustStep.notifications));
      process.exit(1);
    }
    if (!deepEqual(tsStep.state, rustStep.state)) {
      console.error(`MISMATCH in state at seed=${seed} step=${step} op=${JSON.stringify(ops[step])}`);
      console.error("TS  :", JSON.stringify(tsStep.state));
      console.error("RUST:", JSON.stringify(rustStep.state));
      process.exit(1);
    }
    totalSteps++;
  }
}

proc.stdin.end();
await proc.exited;
const elapsedSec = ((performance.now() - t0) / 1000).toFixed(2);

console.log(`Differential check PASSED: ${OPTS.seeds} seeds (seeds ${OPTS.startSeed}..${OPTS.startSeed + OPTS.seeds - 1}), ${totalSteps} total steps, 0 mismatches in ${elapsedSec}s`);
console.log("Operation coverage:");
for (const [k, v] of [...opCounts.entries()].sort((a, b) => a[0].localeCompare(b[0]))) {
  console.log(`  ${k}: ${v}`);
}
