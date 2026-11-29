// 传话桥强类型协议引擎（T033 / G-011 / I-016）
// 目标：M 模式 agent 之间严禁传递自由正文（物理封死“私货”），一律由 --type + 锚点参数合成固定短指针，
// 并现场校验发送方角色权限、防身份伪造、以及目标文件真身已在磁盘落盘非空。

import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { join } from 'node:path';

const TEMPLATE_UNEDITED_RE = /^#\s*(?:T###|NNN)-<slug>/;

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

  // 发送方能力矩阵：防止 supervisor 冒发 pass，防止 leader 冒发 stage_done
  const allowHumanBypass = fromRole === 'human' && !inHcTerminal;
  const checkPerm = (allowedSenders, allowedReceivers) => {
    if (!allowHumanBypass && !allowedSenders.includes(fromRole)) {
      return `权限越界：发送方 "${fromRole}" 无权发送 --type ${type}（仅允许: ${allowedSenders.join(', ')}）`;
    }
    if (allowedReceivers && !allowedReceivers.includes(toRole)) {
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
    const sub = assertNonEmptyDoc(root, `${st.relDir}/submission.md`, '阶段提交');
    if (sub.error) return { exitCode: 4, error: sub.error };
    const exe = assertNonEmptyDoc(root, `${st.relDir}/execution.md`, '阶段执行账');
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
    const doc = assertNonEmptyDoc(root, `work/coordination/${cid}-${spec.suffix}.md`, spec.desc);
    if (doc.error) return { exitCode: 4, error: doc.error };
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
