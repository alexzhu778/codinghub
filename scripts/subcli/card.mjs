// Stage 083 S5 (D7): result.md 全文与 card.md（≤1200 字结果卡）生成

import { fileURLToPath } from 'node:url';
import { jobPaths, writeFileAtomic } from './jobs.mjs';

export const CARD_MAX_CHARS = 1200;
export const CONCLUSION_MAX_CHARS = 400;
export const DEFAULT_SUBCLI_SCRIPT_PATH = fileURLToPath(new URL('../subcli.mjs', import.meta.url));

function sanitizeSingleLine(text) {
  return String(text ?? '').replace(/[\r\n]+/g, ' ').replace(/\s+/g, ' ').trim();
}

function truncateText(text, maxChars) {
  const s = String(text ?? '');
  if (maxChars <= 0) return '';
  if (s.length <= maxChars) return s;
  if (maxChars === 1) return '…';
  return `${s.slice(0, maxChars - 1)}…`;
}

function formatDuration(startedAt, endedAt) {
  const startMs = startedAt ? Date.parse(startedAt) : NaN;
  const endMs = endedAt ? Date.parse(endedAt) : Date.now();
  const diffSec = Number.isFinite(startMs) && Number.isFinite(endMs) && endMs >= startMs
    ? Math.floor((endMs - startMs) / 1000)
    : 0;
  const mins = Math.floor(diffSec / 60);
  const secs = diffSec % 60;
  return `${mins}m${secs}s`;
}

function extractFirstParagraph(finalText, errorMessage, reason) {
  const raw = String(finalText ?? '').trim();
  if (raw) {
    const blocks = raw.split(/\r?\n\s*\r?\n/).map((b) => sanitizeSingleLine(b)).filter(Boolean);
    const first = blocks[0] || sanitizeSingleLine(raw);
    return truncateText(first, CONCLUSION_MAX_CHARS);
  }
  const err = sanitizeSingleLine(errorMessage);
  if (err) {
    return truncateText(err, CONCLUSION_MAX_CHARS);
  }
  return truncateText(sanitizeSingleLine(reason || '无正文输出'), CONCLUSION_MAX_CHARS);
}

function buildChangesLine(meta) {
  if (meta.role !== 'write') {
    return '改动：无（只读角色）';
  }
  const branch = meta.branch || `subcli/${meta.job}`;
  const baseSha7 = meta.baseSha ? String(meta.baseSha).slice(0, 7) : 'unknown';
  const statText = sanitizeSingleLine(meta.diffStat) || '无文件改动';
  const parts = [`分支 ${branch}（基于 ${baseSha7}）`, statText];

  const oos = Array.isArray(meta.outOfScopeFiles) ? meta.outOfScopeFiles : [];
  if (oos.length > 0) {
    parts.push(`越界 ⚠ ${oos.join(', ')}`);
  }
  if (meta.dirtyBase) {
    parts.push('⚠ 主树有未提交改动，worktree 基于 HEAD');
  }
  return `改动：${parts.join('；')}`;
}

function buildVerifyLine(meta) {
  const results = Array.isArray(meta.verifyResults) ? meta.verifyResults : [];
  if (results.length === 0) {
    return '验收（复跑）：无';
  }
  const items = results.map((r) => `${sanitizeSingleLine(r.cmd)} → exit ${r.exitCode}`);
  return `验收（复跑）：${items.join('；')}`;
}

function buildNextStepLine(meta, projectRoot, subcliPath) {
  const status = meta.status || 'failed';
  const job = meta.job;
  const attempts = Number(meta.attempts) || 0;
  const cmdBase = `node "${subcliPath}"`;
  const rootArg = `--project-root "${projectRoot}"`;

  if (status === 'done') {
    if (meta.role === 'write') {
      return `下一步：${cmdBase} merge ${job} ${rootArg} 或 ${cmdBase} discard ${job} ${rootArg}`;
    }
    return `下一步：无需合并；查看 ${cmdBase} status ${job} ${rootArg}`;
  }

  if (status === 'needs_context') {
    if (meta.role === 'write') {
      return `下一步：${cmdBase} resume ${job} --message "<答复>" ${rootArg} 或 ${cmdBase} discard ${job} ${rootArg}`;
    }
    return `下一步：${cmdBase} resume ${job} --message "<答复>" ${rootArg}`;
  }

  if (status === 'quota_exhausted') {
    if (meta.role === 'write') {
      return `下一步：额度已耗尽；${cmdBase} discard ${job} ${rootArg} 或 ${cmdBase} merge ${job} --force ${rootArg}`;
    }
    return `下一步：额度已耗尽，请更换模型/配额后重新派发`;
  }

  if (status === 'cancelled') {
    if (meta.role === 'write') {
      return `下一步：任务已取消；${cmdBase} discard ${job} ${rootArg}`;
    }
    return '下一步：任务已取消';
  }

  // failed
  const failedHint = `已自动尝试 ${attempts} 次；按 skill，改用原生子代理或拆小任务。`;
  if (meta.role === 'write') {
    return `下一步：${failedHint}${cmdBase} discard ${job} ${rootArg}（或 ${cmdBase} merge ${job} --force ${rootArg} / ${cmdBase} resume ${job} --message "<指示>" ${rootArg}）`;
  }
  return `下一步：${failedHint}${cmdBase} resume ${job} --message "<指示>" ${rootArg}`;
}

export function formatCardMarkdown(meta, {
  projectRoot,
  finalText = '',
  subcliScriptPath = DEFAULT_SUBCLI_SCRIPT_PATH,
} = {}) {
  const status = meta.status || 'failed';
  const reason = meta.reason || status;
  const effortPart = meta.effort ? ` ${meta.effort}` : '';
  const duration = formatDuration(meta.startedAt, meta.endedAt);
  const attempts = Number(meta.attempts) || 0;
  const maxAttempts = Number(meta.maxAttempts) || 1;

  const headerLine = `[from: ${meta.subcli}] [SUBCLI_DONE ${meta.job}] 状态=${status}（原因 ${reason}）｜角色=${meta.role}｜${meta.cli} ${meta.model}${effortPart}｜用时 ${duration}｜尝试 ${attempts}/${maxAttempts}`;
  const taskLine = `任务：${sanitizeSingleLine(meta.title)}`;
  const changesLine = buildChangesLine(meta);
  const verifyLine = buildVerifyLine(meta);
  const nextLine = buildNextStepLine(meta, projectRoot, subcliScriptPath);
  const footerLine = `全文：work/subcli/jobs/${meta.job}/result.md ｜ 日志：work/subcli/jobs/${meta.job}/pane.log`;

  let conclusion = extractFirstParagraph(finalText, meta.errorMessage, reason);

  const assemble = (c, chLine = changesLine, vLine = verifyLine) => [
    headerLine,
    taskLine,
    `结论：${c}`,
    chLine,
    vLine,
    nextLine,
    footerLine,
  ].join('\n');

  const maxBody = CARD_MAX_CHARS - 1; // 预留末尾 \n，保证含换行总长 ≤ 1200 字
  let card = assemble(conclusion);
  if (card.length > maxBody) {
    const fixedLen = assemble('').length;
    const budget = Math.max(0, maxBody - fixedLen);
    conclusion = truncateText(conclusion, Math.min(CONCLUSION_MAX_CHARS, budget));
    card = assemble(conclusion);
  }

  // 极端情况下（超长 verify 列表或超多越界文件导致不含结论行也超过 1200 字）：
  // 优先保住 header / task / next / footer 完整结构与命令行。
  if (card.length > maxBody) {
    let vLine = verifyLine;
    let chLine = changesLine;
    const baseWithoutVar = assemble(conclusion, '', '').length;
    const remaining = Math.max(0, maxBody - baseWithoutVar);
    const vBudget = Math.floor(remaining / 2);
    const chBudget = remaining - vBudget;
    if (vLine.length > vBudget) vLine = truncateText(vLine, Math.max(10, vBudget));
    if (chLine.length > chBudget) chLine = truncateText(chLine, Math.max(10, chBudget));
    card = assemble(conclusion, chLine, vLine);
  }

  if (card.length > maxBody) {
    const overflow = card.length - maxBody;
    const trimmedV = truncateText(verifyLine, Math.max(8, verifyLine.length - overflow));
    card = assemble(conclusion, changesLine, trimmedV);
  }

  return `${card}\n`;
}

export function formatResultMarkdown(meta, {
  finalText = '',
  verifyLogText = '',
} = {}) {
  const usage = meta.usage || {};
  const changed = Array.isArray(meta.changedFiles) ? meta.changedFiles : [];
  const oos = Array.isArray(meta.outOfScopeFiles) ? meta.outOfScopeFiles : [];
  const verifyResults = Array.isArray(meta.verifyResults) ? meta.verifyResults : [];

  const lines = [
    `# subcli 任务结果：${meta.job}`,
    '',
    '## 基本信息',
    `- **任务号**：\`${meta.job}\``,
    `- **subcli**：\`${meta.subcli}\`（父级：\`${meta.parentName}\`）`,
    `- **CLI / 模型 / 思考**：\`${meta.cli}\` / \`${meta.model}\` / \`${meta.effort || 'default'}\``,
    `- **角色**：\`${meta.role}\``,
    `- **标题**：${meta.title || ''}`,
    `- **状态**：\`${meta.status}\`（原因：\`${meta.reason || ''}\`）`,
    `- **尝试次数**：${meta.attempts ?? 0} / ${meta.maxAttempts ?? 0}`,
    `- **用时**：${formatDuration(meta.startedAt, meta.endedAt)}（${meta.startedAt || '—'} → ${meta.endedAt || '—'}）`,
    `- **sessionId**：\`${meta.sessionId || '—'}\``,
    '',
    '## 用量统计',
    `- input=${usage.input || 0}, output=${usage.output || 0}, cacheRead=${usage.cacheRead || 0}, cacheWrite=${usage.cacheWrite || 0}, reasoning=${usage.reasoning || 0}, totalTokens=${usage.totalTokens || 0}, cost=${usage.cost || 0}`,
    '',
  ];

  if (meta.role === 'write') {
    lines.push(
      '## 改动与范围核对',
      `- **分支**：\`${meta.branch || ''}\`（baseSha: \`${meta.baseSha || ''}\`）`,
      `- **worktree**：\`${meta.worktree || ''}\``,
      `- **dirtyBase**：${meta.dirtyBase ? '是（⚠ 主树有未提交改动，worktree 基于 HEAD）' : '否'}`,
      `- **diffStat**：${meta.diffStat || '无文件改动'}`,
      `- **改动文件（${changed.length}）**：`,
      ...(changed.length > 0 ? changed.map((f) => `  - \`${f}\``) : ['  - （无）']),
      `- **越界文件（${oos.length}）**：`,
      ...(oos.length > 0 ? oos.map((f) => `  - ⚠ \`${f}\``) : ['  - （无）']),
      '',
    );
  }

  lines.push('## 验收命令（复跑）');
  if (verifyResults.length === 0) {
    lines.push('- （无）', '');
  } else {
    for (const r of verifyResults) {
      lines.push(`- \`${r.cmd}\` → exit \`${r.exitCode}\`${r.timedOut ? ' (timeout)' : ''} (${r.durationMs ?? 0}ms)`);
    }
    lines.push('');
    if (verifyLogText && verifyLogText.trim()) {
      lines.push('### 验收输出明细', '```text', verifyLogText.trimEnd(), '```', '');
    }
  }

  if (meta.errorMessage) {
    lines.push('## 错误信息', '```text', String(meta.errorMessage), '```', '');
  }

  lines.push(
    '## 最终回答全文',
    '',
    finalText && finalText.trim() ? finalText.trim() : '（无最终回答输出）',
    '',
  );

  return lines.join('\n');
}

export function writeJobOutputs(projectRoot, meta, {
  finalText = '',
  verifyLogText = '',
  subcliScriptPath = DEFAULT_SUBCLI_SCRIPT_PATH,
} = {}) {
  const paths = jobPaths(projectRoot, meta.job);
  const resultText = formatResultMarkdown(meta, { finalText, verifyLogText });
  const cardText = formatCardMarkdown(meta, { projectRoot, finalText, subcliScriptPath });
  writeFileAtomic(paths.result, resultText, 'utf8');
  writeFileAtomic(paths.card, cardText, 'utf8');
  return { resultText, cardText, resultPath: paths.result, cardPath: paths.card };
}
