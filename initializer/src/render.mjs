// 渲染与解析：roster.md —— 项目唯一配置文件（v3.5）
// 成员表双地址列：「hc终端」（投递寻址）+「原生会话id」（watchdog resume 映射）；
// 首列为「名字」，次列为「职位」；文末含 `## subcli` 章节（参数行 + subcli 表格）。
import {
  defaultSubcliConfig,
  parseRosterContent,
  renderSeatEnvSection,
  SUBCLI_TABLE_HEADER,
  SUBCLI_TABLE_SEP,
} from '../../scripts/roster.mjs';

/**
 * 表格单元格 / 单行标量统一净化：折叠 \r\n 为空格、把 ASCII `|` 换成全角 `｜`
 * （与 watchdog sanitizeCell 同规则，避免破表与注入新行；解析器按 `|` 切分时不增列），并去首尾空白。
 * 合法数据（无换行、无 `|`、无首尾空白）逐字不变。
 */
export function sanitizeTableCell(value) {
  return String(value ?? '').replace(/[\r\n]+/g, ' ').replace(/\|/g, '｜').trim();
}

export const sanitizeSingleLine = sanitizeTableCell;

const DEFAULT_WRITE = {
  leader: ['ledger/', 'work/stages/*/contract.md', 'work/status/leader.md', 'work/coordination/*-{reply,query}.md', 'work/handoffs/leader/'],
  supervisor: ['work/stages/*/execution*.md', 'work/stages/*/submission*.md', 'work/status/<名字>.md', 'work/coordination/*-{request,response,notify}.md', 'work/handoffs/<名字>/'],
  verifier: ['work/status/verifier.md', 'work/verification/', 'work/coordination/*-{request,response,notify}.md', 'work/handoffs/verifier/'],
};

function formatWorktreeSeed(seedList) {
  if (!Array.isArray(seedList) || seedList.length === 0) return 'worktree_seed:';
  const items = seedList
    .filter((s) => s && (s.mode === 'link' || s.mode === 'copy') && s.path)
    .map((s) => `${s.mode} ${sanitizeSingleLine(s.path)}`);
  return items.length > 0 ? `worktree_seed: ${items.join(' · ')}` : 'worktree_seed:';
}

export function rosterMd(mode, members, roleDefs = [], opts = {}) {
  const effMode = mode ? String(mode).toUpperCase() : 'M';
  const legacyS = effMode === 'S';
  const fullAccess = opts.fullAccess !== false;
  const rows = [
    '| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|---|',
    '| human | human | — | — | — | — | — | — | 决策者 |',
  ];
  for (const m of members) {
    const name = sanitizeTableCell(m.name || m.role);
    const position = sanitizeTableCell(m.position || m.role);
    const note = sanitizeTableCell(legacyS ? 'S 模式唯一执行者' : m.note || '');
    const st = sanitizeTableCell(m.status && String(m.status).trim() ? String(m.status).trim() : '🟢');
    rows.push(`| ${name} | ${position} | ${sanitizeTableCell(m.engine)} | ${sanitizeTableCell(m.hcTerm || '—')} | ${sanitizeTableCell(m.nativeId || '—')} | ${sanitizeTableCell(m.home || '—')} | ${sanitizeTableCell(m.space || '—')} | ${st} | ${note} |`);
  }
  let defs = '';
  if (!legacyS) {
    const blocks = members
      .map((m) => {
        const mName = m.name || m.role;
        const mPos = m.position || m.role;
        // 088 S18（D6 / C159）：同名职位可能有多人（supervisor + supervisor2）。非同名席位不得继承
        // 「同名职位」那条已展开的写权限（里面写的是 work/status/supervisor.md、work/handoffs/supervisor/），
        // 只认按名字定义的条目；无则回落到按职位的模板默认值（DEFAULT_WRITE 带 <名字> 占位，展开成本人）。
        const canonicalSeat = mName === mPos;
        const d = roleDefs.find((x) => x.role === mName)
          ?? (canonicalSeat ? roleDefs.find((x) => x.role === mPos) : null)
          ?? {};
        const safeName = sanitizeSingleLine(mName);
        const write = sanitizeSingleLine((d.write ?? DEFAULT_WRITE[mPos] ?? DEFAULT_WRITE[mName] ?? [])
          .map((p) => String(p).replaceAll('<名字>', safeName))
          .join(' · '));
        return `### ${safeName}\n- model: ${sanitizeSingleLine(d.model ?? '')}\n- write: ${write}\n`;
      })
      .join('\n');
    defs = `\n## 角色定义（写权限 / 模型档位；地址只在上方成员表，此处不放地址）\n\n${blocks}`;
  }

  const defCfg = defaultSubcliConfig();
  const cfg = opts.subcliConfig && typeof opts.subcliConfig === 'object' ? opts.subcliConfig : {};
  const maxRunning = Number.isInteger(Number(cfg.maxRunning)) && Number(cfg.maxRunning) > 0 ? Number(cfg.maxRunning) : defCfg.maxRunning;
  const timeoutMinutes = Number.isInteger(Number(cfg.timeoutMinutes)) && Number(cfg.timeoutMinutes) > 0 ? Number(cfg.timeoutMinutes) : defCfg.timeoutMinutes;
  const stallMinutes = Number.isInteger(Number(cfg.stallMinutes)) && Number(cfg.stallMinutes) > 0 ? Number(cfg.stallMinutes) : defCfg.stallMinutes;
  const maxAttempts = Number.isInteger(Number(cfg.maxAttempts)) && Number(cfg.maxAttempts) > 0 ? Number(cfg.maxAttempts) : defCfg.maxAttempts;
  const maxWrite = Number.isInteger(Number(cfg.maxWrite)) && Number(cfg.maxWrite) > 0 ? Number(cfg.maxWrite) : defCfg.maxWrite;
  const gcDays = Number.isInteger(Number(cfg.gcDays)) && Number(cfg.gcDays) > 0 ? Number(cfg.gcDays) : defCfg.gcDays;
  const seedLine = formatWorktreeSeed(cfg.worktreeSeed);
  const setupLine = typeof cfg.worktreeSetup === 'string' && cfg.worktreeSetup.trim()
    ? `worktree_setup: ${sanitizeSingleLine(cfg.worktreeSetup)}\n`
    : '';
  const teardownLine = typeof cfg.worktreeTeardown === 'string' && cfg.worktreeTeardown.trim()
    ? `worktree_teardown: ${sanitizeSingleLine(cfg.worktreeTeardown)}\n`
    : '';

  const subcliRows = [SUBCLI_TABLE_HEADER, SUBCLI_TABLE_SEP];
  for (const s of opts.subclis ?? []) {
    if (!s || !s.name) continue;
    const st = sanitizeTableCell(s.status && String(s.status).trim() ? String(s.status).trim() : '🟢');
    subcliRows.push(
      `| ${sanitizeTableCell(s.name)} | ${sanitizeTableCell(s.parentName || '')} | ${sanitizeTableCell(s.parentTerm || '—')} | ${sanitizeTableCell(s.cli || '')} | ${sanitizeTableCell(s.model || '')} | ${sanitizeTableCell(s.effort || '')} | ${st} | ${sanitizeTableCell(s.note || '')} |`
    );
  }
  const subcliSec =
    `\n## subcli\n\n` +
    `max_running: ${maxRunning}\n` +
    `timeout_minutes: ${timeoutMinutes}\n` +
    `stall_minutes: ${stallMinutes}\n` +
    `max_attempts: ${maxAttempts}\n` +
    `max_write: ${maxWrite}\n` +
    `gc_days: ${gcDays}\n` +
    `${seedLine}\n` +
    `${setupLine}` +
    `${teardownLine}\n` +
    `${subcliRows.join('\n')}\n`;

  // 阶段 098（T449）：可选 `## 席位环境` 透传。仅在显式传入 opts.seatEnvs 且过滤后非空时追加，
  // 空/未传保持逐字节向后兼容；只保留仍在 members 中的非 human 在职席位（离职成员自动清行）。
  const seatEnvSec = (() => {
    if (!Array.isArray(opts.seatEnvs) || opts.seatEnvs.length === 0) return '';
    const active = new Set();
    for (const m of members) {
      const n = String(m?.name || m?.role || '').trim();
      if (n && n !== 'human') active.add(n);
    }
    const kept = opts.seatEnvs.filter((s) => s && typeof s === 'object' && active.has(String(s.name ?? '').trim()));
    return renderSeatEnvSection(kept, opts.homeDir ? { homeDir: opts.homeDir } : {});
  })();

  const header = legacyS
    ? `# roster（唯一配置文件 · 花名册 · 模式开关 · hc 终端地址簿 · 角色定义）\n\n` +
      `> initializer 初始化时写入（选定 S/M 并锁定各成员 hc 终端名；原生会话 id 由 initializer 反查回填，` +
      `专职 T020 watchdog 的 resume 映射）。\n` +
      `> 模式切换自**下一个立项的阶段**生效；\`work/stages/\` 零搬迁，仅 submission/coordination/status 启停。\n` +
      `> 传话桥路由依据（v3：投递走 hc 终端名）；事实校验用 \`env -i HOME="$HOME" PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin" hc ls\`（M 模式亦可用 \`node scripts/hc.mjs ls\`）。\n\n`
    : `# roster（唯一配置文件 · 花名册 · hc 终端地址簿 · 角色定义）\n\n` +
      `> initializer 初始化时写入（统一席位架构并锁定各成员 hc 终端名；原生会话 id 由 initializer 反查回填，` +
      `专职 T020 watchdog 的 resume 映射）。\n` +
      `> 统一席位编排：增减 supervisor/verifier 自下一个立项的阶段生效；\`work/stages/\` 零搬迁，仅 submission/coordination/status 启停。\n` +
      `> 传话桥路由依据（v3：投递走 hc 终端名）；事实校验用 \`env -i HOME="$HOME" PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin" hc ls\`（统一架构亦可用 \`node scripts/hc.mjs ls\`）。\n\n`;
  return (
    `${header}` +
    `## 模式\n\nmode: ${effMode}\nfull_access: ${fullAccess}\n\n## 成员\n\n${rows.join('\n')}\n${defs}${subcliSec}` +
    (seatEnvSec ? `\n${seatEnvSec}` : '')
  );
}

/** 解析既有 roster.md → { mode, fullAccess, members:[…], roleDefs:[{role,model,write[]}], subcliConfig, subclis, seatEnvs }
 * （注释块跳过；`seatEnvs` 由共享内核 `parseRosterContent` 解析 `## 席位环境` 透出，路径统一展开为绝对路径。）
 * 兼容 v2 / v3.2 / v3.3 / v3.4 与 v3.5。 */
export function parseRosterText(text) {
  return parseRosterContent(text, {
    includeHuman: false,
    requireEngine: true,
    defaultMode: null,
    stripParens: true,
    includeRoleDefs: true,
  });
}
