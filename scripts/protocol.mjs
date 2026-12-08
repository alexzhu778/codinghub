// 传话桥强类型协议引擎（T033 / G-011 / I-016）
// 目标：M 模式 agent 之间严禁传递自由正文（物理封死“私货”），一律由 --type + 锚点参数合成固定短指针，
// 并现场校验发送方角色权限、防身份伪造、以及目标文件真身已在磁盘落盘非空。

import {
  closeSync, existsSync, fstatSync, fsyncSync, mkdirSync, openSync, readdirSync, readFileSync,
  renameSync, statSync, unlinkSync, writeSync,
} from 'node:fs';
import { join } from 'node:path';
import { parseRoster } from './roster.mjs';
import { assertWritableRoot } from './test-guard.mjs';

const TEMPLATE_UNEDITED_RE = /^#\s*(?:T###|NNN)-<slug>/;

/**
 * 多 supervisor 阶段交付文件命名（085 S4 / D6）：
 *   - 名字为 'supervisor'（单 supervisor 现状）→ execution.md / submission.md（逐字不变）；
 *   - 职位为 supervisor 但名字不同（如 'supervisor2'）→ execution-<名字>.md / submission-<名字>.md。
 * 纯函数，供 protocol.mjs / watchdog.mjs 共用。
 */
export function supervisorStageFiles(role) {
  return role === 'supervisor'
    ? { execFile: 'execution.md', subFile: 'submission.md' }
    : { execFile: `execution-${role}.md`, subFile: `submission-${role}.md` };
}

/** 从 roster 按成员名字（role 字段即名字）解析职位；成员不在册 / 无 roster 时返回 null。 */
function resolveRosterPosition(root, name) {
  if (!root || !name) return null;
  try {
    if (!existsSync(join(root, 'ledger', 'roster.md'))) return null;
    const roster = parseRoster(root);
    const hit = roster.members.find((m) => m.name === name || m.role === name);
    return hit?.position || null;
  } catch {
    return null;
  }
}

export function normalizeStage(raw) {
  const m = /^0*(\d{1,3})$/.exec(String(raw ?? '').trim());
  if (!m) return null;
  const n = Number(m[1]);
  return n >= 1 && n <= 999 ? String(n).padStart(3, '0') : null;
}

export function normalizeCoordId(raw) {
  const m = /^c?0*(\d{1,4})$/i.exec(String(raw ?? '').trim());
  if (!m) return null;
  const n = Number(m[1]);
  return n >= 1 ? `C${String(n).padStart(3, '0')}` : null;
}

// ---------- 协调编号原子领号（I-206） ----------
// 并发进程通过 work/coordination/.coord-id.lock（O_EXCL）串行化：持锁期间读取 .coord-id.seq
// 与既有 C###-* 文件名取最大号，+1 后原子回写序号（临时文件 + rename），finally 释放锁。
const COORD_LOCK_STALE_MS = 15_000;
const COORD_LOCK_WAIT_MS = 15_000;

const coordSleep = (ms) => {
  if (ms > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
};

function coordBackoffMs() {
  return 2 + Math.floor(Math.random() * 9); // 2–10ms 抖动
}

function coordLockOwnerAlive(lockPath) {
  try {
    const info = JSON.parse(readFileSync(lockPath, 'utf8').trim() || '{}');
    const pid = Number(info.pid);
    if (!Number.isInteger(pid) || pid <= 0) return false;
    try {
      process.kill(pid, 0);
      return true;
    } catch (e) {
      return e?.code === 'EPERM';
    }
  } catch {
    return false;
  }
}

/**
 * 清理超时锁：仅当锁文件 mtime 超过 staleMs 且（锁主已死或已超时）才删除。
 * 返回 true 表示锁已不存在/已清理，可立即重新抢锁。
 */
function removeStaleCoordLock(lockPath, staleMs) {
  let before;
  try {
    before = statSync(lockPath);
  } catch (e) {
    return e?.code === 'ENOENT';
  }
  const age = Date.now() - before.mtimeMs;
  if (age <= staleMs) return false;
  // 锁主已死或等待已超时（age > staleMs）均视为陈旧锁；进程号复用/锁主挂死由超时兜底。
  const alive = coordLockOwnerAlive(lockPath);
  if (!alive || age > staleMs) {
    // 删除前复核锁未被其他 waiter 替换（mtime/inode 变化则放弃本次清理，直接重试抢锁）。
    try {
      const after = statSync(lockPath);
      if (after.mtimeMs !== before.mtimeMs || after.ino !== before.ino) return true;
      unlinkSync(lockPath);
      return true;
    } catch (e) {
      return e?.code === 'ENOENT';
    }
  }
  return false;
}

function readCoordSeq(dir) {
  try {
    const m = /^C?0*(\d+)$/i.exec(readFileSync(join(dir, '.coord-id.seq'), 'utf8').trim());
    return m ? Number(m[1]) : 0;
  } catch {
    return 0;
  }
}

function scanMaxCoordId(dir) {
  let max = 0;
  for (const name of readdirSync(dir)) {
    const m = /^C(\d+)-/.exec(name);
    if (m) max = Math.max(max, Number(m[1]));
  }
  return max;
}

function coordClaimsDir(coordDir) {
  return join(coordDir, '.coord-claims');
}

function scanMaxCoordClaim(coordDir) {
  let max = 0;
  let names;
  try {
    names = readdirSync(coordClaimsDir(coordDir));
  } catch {
    return 0;
  }
  for (const name of names) {
    const m = /^C(\d+)\.json$/i.exec(name);
    if (m) max = Math.max(max, Number(m[1]));
  }
  return max;
}

function writeCoordClaim(claimPath, claim) {
  const fd = openSync(claimPath, 'wx', 0o644);
  try {
    writeSync(fd, JSON.stringify(claim));
    fsyncSync(fd);
  } finally {
    try { closeSync(fd); } catch { /* ignore */ }
  }
}

function createCoordReservation(reservedPath) {
  const fd = openSync(reservedPath, 'wx', 0o644);
  try { fsyncSync(fd); } finally {
    try { closeSync(fd); } catch { /* ignore */ }
  }
}

function writeCoordSeqAtomic(dir, value) {
  const seqPath = join(dir, '.coord-id.seq');
  const tmpPath = join(dir, `.coord-id.seq.${process.pid}.${Math.random().toString(36).slice(2)}.tmp`);
  let fd;
  try {
    fd = openSync(tmpPath, 'wx', 0o644);
    writeSync(fd, `${value}\n`);
    fsyncSync(fd);
    closeSync(fd);
    fd = undefined;
    renameSync(tmpPath, seqPath);
  } catch (e) {
    if (fd !== undefined) {
      try { closeSync(fd); } catch { /* ignore */ }
    }
    try { unlinkSync(tmpPath); } catch { /* ignore */ }
    throw e;
  }
}

/**
 * 原子领取下一个协调编号（如 C001 / C232 / C1009）。
 * 多进程并发安全：O_EXCL 锁 + 序号文件原子回写，绝不重号。
 */
export function allocateNextCoordId(root, opts = {}) {
  if (!root) throw new Error('allocateNextCoordId 需要项目根目录');
  assertWritableRoot(root, 'protocol.allocateNextCoordId');
  const coordDir = opts.coordinationDir || join(root, 'work', 'coordination');
  const staleMs = Number.isFinite(opts.staleLockMs) ? opts.staleLockMs : COORD_LOCK_STALE_MS;
  const waitMs = Number.isFinite(opts.lockWaitMs) ? opts.lockWaitMs : COORD_LOCK_WAIT_MS;
  const owner = opts.owner == null ? null : (String(opts.owner).trim() || null);
  mkdirSync(coordDir, { recursive: true });
  const claimsDir = coordClaimsDir(coordDir);
  mkdirSync(claimsDir, { recursive: true });

  const lockPath = join(coordDir, '.coord-id.lock');
  const deadline = Date.now() + waitMs;
  let fd;
  let lockIno;
  for (;;) {
    try {
      fd = openSync(lockPath, 'wx', 0o644);
      lockIno = fstatSync(fd).ino;
      break;
    } catch (e) {
      if (e?.code !== 'EEXIST') throw e;
      if (removeStaleCoordLock(lockPath, staleMs)) continue;
      if (Date.now() >= deadline) {
        throw new Error(`协调编号领取超时：锁文件 ${lockPath} 被占用超过 ${waitMs}ms`);
      }
      coordSleep(coordBackoffMs());
    }
  }

  try {
    writeSync(fd, JSON.stringify({ pid: process.pid, createdAt: Date.now() }));
    fsyncSync(fd);
    const base = Math.max(scanMaxCoordId(coordDir), readCoordSeq(coordDir), scanMaxCoordClaim(coordDir));
    let next = base + 1;
    let coordId;
    for (let attempt = 0; ; attempt += 1) {
      if (attempt >= 10_000) {
        throw new Error(`协调编号分配失败：连续 ${attempt} 次冲突（${coordDir}）`);
      }
      coordId = `C${String(next).padStart(3, '0')}`;
      const claimPath = join(claimsDir, `${coordId}.json`);
      const reservedPath = join(coordDir, `${coordId}-.reserved`);
      try {
        writeCoordClaim(claimPath, { id: coordId, owner, pid: process.pid, createdAt: Date.now() });
      } catch (e) {
        if (e?.code === 'EEXIST') { next += 1; continue; }
        throw e;
      }
      try {
        createCoordReservation(reservedPath);
      } catch (e) {
        // 占位已存在：本次 claim 是刚由自己创建的，先撤回再自增重试，绝不复用他人编号。
        try { unlinkSync(claimPath); } catch { /* ignore */ }
        if (e?.code === 'EEXIST') { next += 1; continue; }
        throw e;
      }
      break;
    }
    writeCoordSeqAtomic(coordDir, next);
    return coordId;
  } finally {
    try { closeSync(fd); } catch { /* ignore */ }
    // 陈旧锁可能已被其他 waiter 清理并由新持锁者重建：inode 不一致时绝不误删新锁。
    try {
      if (statSync(lockPath).ino === lockIno) unlinkSync(lockPath);
    } catch { /* ignore */ }
  }
}

const COORD_OWNERSHIP_GUARDED_TYPES = new Set(['ask', 'query', 'notify']);

/** 读取协调编号归属记录；无记录 / 编号非法 / JSON 损坏时返回 null。 */
export function readCoordClaim(root, coordId) {
  const cid = normalizeCoordId(coordId);
  if (!root || !cid) return null;
  try {
    const parsed = JSON.parse(readFileSync(join(root, 'work', 'coordination', '.coord-claims', `${cid}.json`), 'utf8'));
    return parsed && typeof parsed === 'object' ? parsed : null;
  } catch {
    return null;
  }
}

/**
 * 跨角色归属护栏：hc 终端内代理发送 ask / query / notify 时，若该 C### 已有非空 owner
 * 且与当前角色不一致，则拒绝（exitCode 2）。reply / response 与宿主机 human 不受限。
 */
export function assertCoordOwnership(root, coordId, fromRole, type, { inHcTerminal = false } = {}) {
  if (inHcTerminal !== true) return { ok: true };
  if (!COORD_OWNERSHIP_GUARDED_TYPES.has(String(type ?? ''))) return { ok: true };
  const cid = normalizeCoordId(coordId);
  if (!cid) return { ok: true };
  const claim = readCoordClaim(root, cid);
  const owner = claim && typeof claim.owner === 'string' ? claim.owner.trim() : '';
  if (!owner) return { ok: true, claim };
  const sender = String(fromRole ?? '').trim();
  if (owner !== sender) {
    return { exitCode: 2, error: `协调编号 ${cid} 已由 ${owner} 领取，禁止 ${sender} 冒用或覆盖`, claim };
  }
  return { ok: true, claim };
}

/** 正式协调文件通过校验后清理可见占位（保留 .coord-claims/C###.json 审计记录）。 */
export function cleanupCoordReservation(root, coordId) {
  const cid = normalizeCoordId(coordId);
  if (!root || !cid) return false;
  try {
    unlinkSync(join(root, 'work', 'coordination', `${cid}-.reserved`));
    return true;
  } catch {
    return false;
  }
}

export function normalizeRound(raw) {
  const s = String(raw ?? '').trim().toUpperCase();
  return /^R[12]$/.test(s) ? s : null;
}

export function resolveStageDir(root, stageArg) {
  const nnn = normalizeStage(stageArg);
  if (!nnn) return { error: `非法阶段编号 "${stageArg}"（期望三位数字如 008）` };
  const stagesRoot = join(root, 'work', 'stages');
  if (!existsSync(stagesRoot)) return { error: `缺少阶段目录根: work/stages/` };
  const hits = readdirSync(stagesRoot, { withFileTypes: true })
    .filter((d) => d.isDirectory() && d.name.startsWith(`${nnn}-`))
    .map((d) => d.name);
  if (hits.length === 0) return { error: `未找到阶段目录 work/stages/${nnn}-*` };
  if (hits.length > 1) return { error: `阶段 ${nnn} 命中多个目录（${hits.join(', ')}），违反单活跃阶段契约` };
  return { nnn, slugDir: hits[0], relDir: `work/stages/${hits[0]}` };
}

export function assertNonEmptyDoc(root, relPath, desc, { rejectUneditedTemplate = true } = {}) {
  const full = join(root, relPath);
  if (!existsSync(full)) return { error: `协议前置失败：缺少 ${desc}（${relPath}），禁止发送空指针` };
  const text = readFileSync(full, 'utf8').trim();
  if (!text) return { error: `协议前置失败：${relPath} 内容为空，请先落盘实质内容再通知` };
  if (rejectUneditedTemplate && TEMPLATE_UNEDITED_RE.test(text)) {
    return {
      error: `协议前置失败：${relPath} 首行仍为未替换的模板占位（# NNN-<slug> / # T###-<slug>），请改写标题为当前阶段编号与名称并填入实质内容`,
    };
  }
  return { ok: true, relPath, text };
}

export function assertContractConclusionFilled(root, relPath) {
  const chk = assertNonEmptyDoc(root, relPath, '阶段契约');
  if (chk.error) return chk;
  const m = /^##\s*验收结论[^\n]*\n([\s\S]*)$/m.exec(chk.text);
  if (!m) {
    return { error: `协议前置失败：${relPath} 缺少「## 验收结论」小节，请先写入验收结论再发 stage_pass` };
  }
  const body = m[1].replace(/<!--[\s\S]*?-->/g, '').trim();
  if (!body) {
    return { error: `协议前置失败：${relPath} 的「## 验收结论」小节为空，请先补齐验收结论与证据后再发 stage_pass` };
  }
  return { ok: true, relPath };
}

export function resolveVerificationDoc(root, round) {
  const verDir = join(root, 'work', 'verification');
  if (!existsSync(verDir)) return { error: '缺少独立验收目录 work/verification/' };
  const candidates = readdirSync(verDir, { withFileTypes: true })
    .filter((e) => e.isFile() && e.name.endsWith('.md') && new RegExp(`^${round}(?:-|\\.md$)`, 'i').test(e.name))
    .map((e) => ({ name: e.name, mtime: statSync(join(verDir, e.name)).mtimeMs }))
    .sort((a, b) => b.mtime - a.mtime);
  if (candidates.length === 0) {
    return { error: `协议前置失败：未找到验收报告 work/verification/${round}-*.md` };
  }
  const relPath = `work/verification/${candidates[0].name}`;
  const chk = assertNonEmptyDoc(root, relPath, `${round} 验收报告`, { rejectUneditedTemplate: false });
  return chk.error ? chk : { relPath };
}

function sanitizeMetric(raw) {
  if (raw == null || raw === '') return '';
  const s = String(raw).replace(/[\r\n\t]+/g, ' ').trim();
  if (!s) return '';
  if (s.length > 64) return s.slice(0, 61) + '...';
  return s;
}

const VALID_VERDICTS = new Set(['pass', 'fail', 'block']);
const COORD_SPECS = {
  ask:      { senders: ['supervisor', 'verifier'], receivers: ['leader'],                 suffix: 'request',  desc: '请示单', label: 'ASK',      msg: '请示阻塞/设计缺口' },
  reply:    { senders: ['leader'],                 receivers: ['supervisor', 'verifier'], suffix: 'reply',    desc: '答复单', label: 'REPLY',    msg: '请示已裁决答复' },
  query:    { senders: ['leader'],                 receivers: ['supervisor', 'verifier'], suffix: 'query',    desc: '问询单', label: 'QUERY',    msg: '发起主动问询/核查' },
  response: { senders: ['supervisor', 'verifier'], receivers: ['leader'],                 suffix: 'response', desc: '回复单', label: 'RESPONSE', msg: '问询回复已落盘' },
  notify:   { senders: ['supervisor', 'verifier'], receivers: ['leader'],                 suffix: 'notify',   desc: '知会单', label: 'NOTIFY',   msg: '阶段进展/里程碑知会（免答复）' },
};
const AGENT_TYPES_USAGE = [
  '可用 --type 结构化指令（M 模式 agent 禁传自由正文）：',
  '  leader:     stage_dispatch --stage NNN | stage_pass --stage NNN | stage_reject --stage NNN [--id C###]',
  '              reply --id C### | query --id C### | verify_start --round R1|R2 | nudge (--stage NNN | --id C###)',
  '  supervisor: stage_done --stage NNN | ask --id C### | response --id C### | notify --id C###',
  '  verifier:   verify_done --round R1|R2 --verdict pass|fail|block --pass N --fail N --block N',
  '              ask --id C### | response --id C### | notify --id C###',
].join('\n');

export { AGENT_TYPES_USAGE };

/**
 * 校验并合成带 [from: <role>] 的最终投递消息。
 * 返回 { ok, signed, isWatchdog, isHumanFreeText } 或 { error, exitCode }。
 */
export function buildProtocolMessage(opts) {
  const {
    root,
    mode = 'M',
    fromRole,
    toRole,
    fromPosition = null,
    toPosition = null,
    inHcTerminal = false,
    explicitFrom = null,
    type = null,
    stage = null,
    id = null,
    round = null,
    verdict = null,
    passCount = null,
    failCount = null,
    blockCount = null,
    code = null,
    metric = null,
    role = null,
    freeTextParts = [],
  } = opts;

  // 1) 防身份伪造：在 hc 托管终端内绝不允许假冒 watchdog、human 或其他角色
  if (inHcTerminal && (explicitFrom === 'watchdog' || explicitFrom === 'human')) {
    return { exitCode: 2, error: `权限越界：hc 终端内代理禁止伪造 --from ${explicitFrom}` };
  }
  if (inHcTerminal && explicitFrom && fromRole && explicitFrom !== fromRole) {
    return { exitCode: 2, error: `权限越界：hc 终端内代理（当前职位 "${fromRole}"）禁止伪造 --from ${explicitFrom}` };
  }

  // 1.5) 邮局死信通知系统通道（D-022 D1 / 阶段 079 S3）：watchdog / 宿主 human → leader，
  // 正文只含死信 ID、原收件人、原因码；由 mail.mjs::expireAndNotify 自动入队（system:true）。
  if (type === 'mail_dead') {
    const allowed = fromRole === 'watchdog' || (fromRole === 'human' && !inHcTerminal);
    if (!allowed) {
      return { exitCode: 2, error: `权限越界：--type mail_dead 仅限 watchdog 系统通道与宿主机 human 发往 leader（当前 "${fromRole}"）` };
    }
    if (toRole !== 'leader') {
      return { exitCode: 2, error: `路由越界：--type mail_dead 只能发给 leader，不能发给 "${toRole}"` };
    }
    const deadId = String(id ?? '').trim();
    if (!/^\d{13}-\d{6}-[A-Za-z0-9_-]+$/.test(deadId)) {
      return { exitCode: 2, error: '--type mail_dead 必须提供合法死信 ID（--id <ts13>-<seq6>-<发件人>）' };
    }
    const reason = sanitizeMetric(code) || 'expired';
    const origTo = sanitizeMetric(metric) || 'unknown';
    return {
      ok: true,
      isWatchdog: true,
      signed: `[from: ${fromRole}] [MAIL_DEAD ${deadId}] 死信通知：信件 ${deadId}（原收件人 ${origTo}）已过期转入死信盒（原因 ${reason}）。核查: node scripts/mail.mjs show ${toRole} ${deadId}；重投: node scripts/mail.mjs retry ${toRole} ${deadId}`,
    };
  }

  // 2) watchdog 系统通道
  if (fromRole === 'watchdog') {
    if (freeTextParts.length > 0 && !type) {
      return { exitCode: 2, error: 'watchdog 调用须使用 --type watchdog_inquiry | watchdog_alert | watchdog_revived' };
    }
    if (type === 'watchdog_inquiry') {
      const targetName = role || toRole;
      return {
        ok: true,
        isWatchdog: true,
        signed: `[from: watchdog] [WATCHDOG 质询] 确认你在正常工作吗？请更新 work/status/${targetName}.md 并继续；处理本消息即视为回应。`,
      };
    }
    if (type === 'watchdog_revived') {
      const targetName = role || toRole;
      return {
        ok: true,
        isWatchdog: true,
        signed: `[from: watchdog] [WATCHDOG 自愈恢复] 你的会话已从断点恢复，请按角色 skill「开局与上下文压缩恢复巡检」核对 ledger/tasks.md 与 work/status/${targetName}.md 并继续推进。`,
      };
    }
    if (type === 'watchdog_alert') {
      const targetName = role || toRole;
      const m = sanitizeMetric(metric);
      const templates = {
        broken: `[WATCHDOG] ${targetName} 映射断裂，详见 work/status/watchdog.md`,
        survivor: `[WATCHDOG] ${targetName} 原生进程幸存未入宿，详见 work/status/watchdog.md`,
        down: `[WATCHDOG] ${targetName} 死且自愈失败，详见 work/status/watchdog.md`,
        revived: `[WATCHDOG] ${targetName} 已自愈复活，请核对当前阶段或未决请示并按需续推（详见 work/status/watchdog.md）`,
        reconcile: `[WATCHDOG 对账提醒] ${m || '检测到待处理交付/请示且当前空闲'}，请核对阶段目录或 work/coordination/（详见 work/status/watchdog.md）`,
        all_paused: `全员死且自愈失败，项目已暂停（详见 work/status/watchdog.md）`,
        blocked: `[WATCHDOG] ${targetName} blocked${m ? `：${m}` : ''}（详见 work/status/watchdog.md）`,
        stuck: `[WATCHDOG] ${targetName} 疑似卡死/死循环，详见 work/status/watchdog.md`,
        false_idle: `[WATCHDOG] ${targetName} 疑似假闲置${m ? `（${m}）` : ''}：建议 hc read 核实并按需续推`,
        rss_high: `[WATCHDOG] ${targetName} 进程 RSS 达 ${m || '阈值'}，建议在🟢闲空档运行 revive.mjs ${targetName} --recycle 回收`,
        // 会话新生联动（阶段 021 / D-014）：体积警示与新生阻塞告警，模板文字与契约逐字一致
        rotate_warn: `[WATCHDOG 会话体积警示] ${targetName} 当前会话存储达 ${m || '阈值'}，建议在本轮任务告一段落后执行会话新生（rotate.mjs ${targetName} --prepare → 写 .pending-handoff.md → --exec）`,
        rotate_blocked: `[WATCHDOG 会话新生阻塞] ${targetName} rotating_blocked${m ? `（${m}）` : ''}，已暂停自动重试待人工/leader 介入`,
        // preparing 超时同壳重试的写作提示（watchdog retryCount<maxPrepareRetries 分支专用；契约留白由 S3 保守补齐）
        rotate_retry: `[WATCHDOG 会话新生重试] ${targetName} .pending-handoff.md 写作超时（第 ${m || '?'} 次重试），已同壳拉活并重计时长，请立即写 work/handoffs/${targetName}/.pending-handoff.md（核心段：目标断点/口头偏好/已改与验证/死胡同/硬护栏）完成后执行 rotate.mjs ${targetName} --exec`,
      };
      const body = templates[code];
      if (!body) return { exitCode: 2, error: `未知 watchdog_alert --code "${code}"` };
      return { ok: true, isWatchdog: true, signed: code === 'all_paused' ? body : `[from: watchdog] ${body}` };
    }
    return { exitCode: 2, error: `watchdog 不支持的 --type "${type}"` };
  }

  // 3) human 自由文本逃生口（仅宿主机无 hc 终端且未传 --type 时放行）
  if (fromRole === 'human' && !inHcTerminal && !type) {
    if (freeTextParts.length === 0) {
      return { exitCode: 2, error: `缺少消息内容或 --type 参数。\n${AGENT_TYPES_USAGE}` };
    }
    const text = freeTextParts.join(' ').trim();
    if (!text) return { exitCode: 2, error: '消息正文不能为空' };
    return { ok: true, isHumanFreeText: true, signed: `[from: human] ${text}` };
  }

  // 4) 其余（M 模式代理，或明确带 --type 的人工/S 模式代理）走硬类型白名单
  if (freeTextParts.length > 0) {
    return {
      exitCode: 2,
      error: `协议拒绝：${mode === 'M' ? 'M 模式代理' : '结构化调用'}禁止传入自由正文（"${freeTextParts.join(' ').slice(0, 40)}"）——一切细则须先写入文件，再以 --type 发指针。\n${AGENT_TYPES_USAGE}`,
    };
  }
  if (!type) {
    return { exitCode: 2, error: `缺少 --type 参数。\n${AGENT_TYPES_USAGE}` };
  }

  // 发送方能力矩阵：防止 supervisor 冒发 pass，防止 leader 冒发 stage_done。
  // 085 S4（D6）：白名单按“职位”比对；未显式传入 fromPosition/toPosition 时按 roster 名字解析职位，
  // 成员不在册 / 无 roster 时回落名字，保证旧单测与单 supervisor 行为零变化。
  const fromPos = fromPosition || resolveRosterPosition(root, fromRole) || fromRole;
  const toPos = toPosition || resolveRosterPosition(root, toRole) || toRole;
  const allowHumanBypass = fromRole === 'human' && !inHcTerminal;
  const checkPerm = (allowedSenders, allowedReceivers) => {
    if (!allowHumanBypass && !allowedSenders.includes(fromPos)) {
      return `权限越界：发送方 "${fromRole}" 无权发送 --type ${type}（仅允许: ${allowedSenders.join(', ')}）`;
    }
    if (allowedReceivers && !allowedReceivers.includes(toPos)) {
      return `路由越界：--type ${type} 只能发给 ${allowedReceivers.join('/')}，不能发给 "${toRole}"`;
    }
    return null;
  };

  if (type === 'stage_dispatch') {
    const err = checkPerm(['leader'], ['supervisor']);
    if (err) return { exitCode: 2, error: err };
    const st = resolveStageDir(root, stage);
    if (st.error) return { exitCode: 4, error: st.error };
    const doc = assertNonEmptyDoc(root, `${st.relDir}/contract.md`, '阶段契约');
    if (doc.error) return { exitCode: 4, error: doc.error };
    return { ok: true, signed: `[from: ${fromRole}] [STAGE ${st.nnn}] 新阶段契约已立，见 ${doc.relPath}` };
  }

  if (type === 'stage_done') {
    const err = checkPerm(['supervisor'], ['leader']);
    if (err) return { exitCode: 2, error: err };
    const st = resolveStageDir(root, stage);
    if (st.error) return { exitCode: 4, error: st.error };
    // 单 supervisor 名字 'supervisor'：submission.md / execution.md（与改前逐字节一致）；
    // 第二 supervisor（如 supervisor2）：submission-<名字>.md / execution-<名字>.md。
    const { execFile, subFile } = supervisorStageFiles(fromRole);
    const sub = assertNonEmptyDoc(root, `${st.relDir}/${subFile}`, '阶段提交');
    if (sub.error) return { exitCode: 4, error: sub.error };
    const exe = assertNonEmptyDoc(root, `${st.relDir}/${execFile}`, '阶段执行账');
    if (exe.error) return { exitCode: 4, error: exe.error };
    return { ok: true, signed: `[from: ${fromRole}] [STAGE_DONE ${st.nnn}] 阶段自检已提交，见 ${sub.relPath}` };
  }

  if (type === 'stage_pass') {
    const err = checkPerm(['leader'], ['supervisor']);
    if (err) return { exitCode: 2, error: err };
    const st = resolveStageDir(root, stage);
    if (st.error) return { exitCode: 4, error: st.error };
    const doc = assertContractConclusionFilled(root, `${st.relDir}/contract.md`);
    if (doc.error) return { exitCode: 4, error: doc.error };
    return { ok: true, signed: `[from: ${fromRole}] [STAGE_PASS ${st.nnn}] 阶段验收通过并已收口，见 ${doc.relPath}` };
  }

  if (type === 'stage_reject') {
    const err = checkPerm(['leader'], ['supervisor']);
    if (err) return { exitCode: 2, error: err };
    const st = resolveStageDir(root, stage);
    if (st.error) return { exitCode: 4, error: st.error };
    const doc = assertNonEmptyDoc(root, `${st.relDir}/contract.md`, '阶段契约');
    if (doc.error) return { exitCode: 4, error: doc.error };
    let ptr = doc.relPath;
    if (id != null) {
      const cid = normalizeCoordId(id);
      if (!cid) return { exitCode: 2, error: `非法请示编号 "${id}"（期望 C###）` };
      const rep = assertNonEmptyDoc(root, `work/coordination/${cid}-reply.md`, '返工说明');
      if (rep.error) return { exitCode: 4, error: rep.error };
      ptr = `${doc.relPath} 与 ${rep.relPath}`;
    }
    return { ok: true, signed: `[from: ${fromRole}] [STAGE_REJECT ${st.nnn}] 未通过需返工，差项与整改要求已落盘，见 ${ptr}` };
  }

  if (Object.hasOwn(COORD_SPECS, type)) {
    const spec = COORD_SPECS[type];
    const err = checkPerm(spec.senders, spec.receivers);
    if (err) return { exitCode: 2, error: err };
    const cid = normalizeCoordId(id);
    if (!cid) return { exitCode: 2, error: `--type ${type} 必须提供合法 --id C###` };
    const ownership = assertCoordOwnership(root, cid, fromRole, type, { inHcTerminal });
    if (ownership.error) return ownership;
    const doc = assertNonEmptyDoc(root, `work/coordination/${cid}-${spec.suffix}.md`, spec.desc);
    if (doc.error) return { exitCode: 4, error: doc.error };
    cleanupCoordReservation(root, cid);
    return { ok: true, signed: `[from: ${fromRole}] [${spec.label} ${cid}] ${spec.msg}，见 ${doc.relPath}` };
  }

  if (type === 'verify_start') {
    const err = checkPerm(['leader'], ['verifier']);
    if (err) return { exitCode: 2, error: err };
    const rnd = normalizeRound(round);
    if (!rnd) return { exitCode: 2, error: `--type verify_start 必须提供 --round R1 或 R2` };
    const tasksDoc = assertNonEmptyDoc(root, 'ledger/tasks.md', '任务总表', { rejectUneditedTemplate: false });
    if (tasksDoc.error) return { exitCode: 4, error: tasksDoc.error };
    return { ok: true, signed: `[from: ${fromRole}] [PROJECT_VERIFY ${rnd}] 请按 ledger/tasks.md 与 work/stages/*/contract.md 启动独立验收` };
  }

  if (type === 'verify_done') {
    const err = checkPerm(['verifier'], ['leader']);
    if (err) return { exitCode: 2, error: err };
    const rnd = normalizeRound(round);
    if (!rnd) return { exitCode: 2, error: `--type verify_done 必须提供 --round R1 或 R2` };
    const v = String(verdict ?? '').trim().toLowerCase();
    if (!VALID_VERDICTS.has(v)) return { exitCode: 2, error: `--verdict 必须为 pass | fail | block` };
    for (const [k, raw] of [['--pass', passCount], ['--fail', failCount], ['--block', blockCount]]) {
      if (raw == null || !/^\d+$/.test(String(raw))) {
        return { exitCode: 2, error: `--type verify_done 必须提供非负整数 ${k}` };
      }
    }
    if (v === 'pass' && (Number(failCount) > 0 || Number(blockCount) > 0)) {
      return { exitCode: 2, error: `协议拒绝：--verdict pass 时 --fail 与 --block 必须均为 0（当前 fail=${failCount}, block=${blockCount}）` };
    }
    const verDoc = resolveVerificationDoc(root, rnd);
    if (verDoc.error) return { exitCode: 4, error: verDoc.error };
    return {
      ok: true,
      signed: `[from: ${fromRole}] [VERIFY_DONE ${rnd}] verdict=${v} (pass=${passCount} fail=${failCount} block=${blockCount})，见 ${verDoc.relPath}`,
    };
  }

  if (type === 'nudge') {
    const err = checkPerm(['leader'], ['supervisor', 'verifier']);
    if (err) return { exitCode: 2, error: err };
    if (stage != null) {
      const st = resolveStageDir(root, stage);
      if (st.error) return { exitCode: 4, error: st.error };
      const doc = assertNonEmptyDoc(root, `${st.relDir}/contract.md`, '阶段契约');
      if (doc.error) return { exitCode: 4, error: doc.error };
      return { ok: true, signed: `[from: ${fromRole}] [RESUME] 请核对 ${doc.relPath} 并继续推进当前阶段` };
    }
    if (id != null) {
      const cid = normalizeCoordId(id);
      if (!cid) return { exitCode: 2, error: `非法协调编号 "${id}"` };
      const qRel = `work/coordination/${cid}-query.md`;
      const rRel = `work/coordination/${cid}-reply.md`;
      const useQuery = !existsSync(join(root, rRel)) && existsSync(join(root, qRel));
      const repDoc = assertNonEmptyDoc(root, useQuery ? qRel : rRel, useQuery ? '问询单' : '答复单');
      if (repDoc.error) return { exitCode: 4, error: repDoc.error };
      return { ok: true, signed: `[from: ${fromRole}] [RESUME] 请核对 ${repDoc.relPath} 并继续推进` };
    }
    return { exitCode: 2, error: `--type nudge 必须指定 --stage NNN 或 --id C###` };
  }

  return { exitCode: 2, error: `未知 --type "${type}"。\n${AGENT_TYPES_USAGE}` };
}
