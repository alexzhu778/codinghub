// 渲染与解析：roster.md —— 项目唯一配置文件
// 成员表双地址列：「hc终端」（投递寻址）+「原生会话id」（watchdog resume 映射）。
import { hasEngine } from '../../scripts/engines.mjs';

const DEFAULT_WRITE = {
  leader: ['ledger/', 'work/stages/*/contract.md', 'work/status/leader.md', 'work/coordination/*-{reply,query}.md', 'work/handoffs/leader/'],
  supervisor: ['work/stages/*/execution.md', 'work/stages/*/submission.md', 'work/status/supervisor.md', 'work/coordination/*-{request,response,notify}.md', 'work/handoffs/supervisor/'],
  verifier: ['work/status/verifier.md', 'work/verification/', 'work/coordination/*-{request,response,notify}.md', 'work/handoffs/verifier/'],
};

export function rosterMd(mode, members, roleDefs = [], opts = {}) {
  const fullAccess = opts.fullAccess !== false;
  const rows = [
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| human | — | — | — | — | — | — | 决策者 |',
  ];
  for (const m of members) {
    const note = mode === 'S' ? 'S 模式唯一执行者' : m.note || '';
    const st = m.status && String(m.status).trim() ? String(m.status).trim() : '🟢';
    rows.push(`| ${m.role} | ${m.engine} | ${m.hcTerm || '—'} | ${m.nativeId || '—'} | ${m.home || '—'} | ${m.space || '—'} | ${st} | ${note} |`);
  }
  let defs = '';
  if (mode === 'M') {
    const blocks = members
      .map((m) => {
        const d = roleDefs.find((x) => x.role === m.role) ?? {};
        const write = (d.write ?? DEFAULT_WRITE[m.role] ?? []).join(' · ');
        return `### ${m.role}\n- model: ${d.model ?? ''}\n- write: ${write}\n`;
      })
      .join('\n');
    defs = `\n## 角色定义（写权限 / 模型档位；地址只在上方成员表，此处不放地址）\n\n${blocks}`;
  }
  return (
    `# roster（唯一配置文件 · 花名册 · 模式开关 · hc 终端地址簿 · 角色定义）\n\n` +
    `> initializer 初始化时写入（选定 S/M 并锁定各成员 hc 终端名；原生会话 id 由 initializer 反查回填，` +
    `专职 T020 watchdog 的 resume 映射）。\n` +
    `> 模式切换自**下一个立项的阶段**生效；\`work/stages/\` 零搬迁，仅 submission/coordination/status 启停。\n` +
    `> 传话桥路由依据（v3：投递走 hc 终端名）；事实校验用 \`env -i HOME="$HOME" PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin" hc ls\`（M 模式亦可用 \`node scripts/hc.mjs ls\`）。\n\n` +
    `## 模式\n\nmode: ${mode}\nfull_access: ${fullAccess}\n\n## 成员\n\n${rows.join('\n')}\n${defs}`
  );
}

/** 解析既有 roster.md → { mode, fullAccess, members:[…], roleDefs:[{role,model,write[]}] }（注释块跳过）
 * 兼容 v2 单地址列（三列引擎后直取 id）与 v3.2 双地址列。 */
export function parseRosterText(text) {
  const mode = /^mode:\s*([SM])\s*$/m.exec(text)?.[1] ?? null;
  const faRaw = /^full_access:\s*(true|false)\s*$/m.exec(text)?.[1];
  const fullAccess = faRaw ? faRaw === 'true' : true;
  const members = [];
  const roleDefs = [];
  let inComment = false;
  let inDefs = false;
  let curDef = null;
  for (const line of text.split('\n')) {
    if (line.includes('<!--')) inComment = true;
    const effective = inComment ? '' : line;
    if (line.includes('-->')) inComment = false;
    if (/^##\s/.test(effective)) {
      inDefs = /角色定义/.test(effective);
      if (inDefs) continue;
    }
    if (inDefs) {
      const h = /^###\s+(.+?)\s*$/.exec(effective);
      if (h) {
        if (curDef) roleDefs.push(curDef);
        curDef = { role: h[1].trim(), model: '', write: [] };
        continue;
      }
      const mm = /^-\s+model:\s*(.*)$/.exec(effective);
      if (mm && curDef) curDef.model = mm[1].trim();
      const ww = /^-\s+write:\s*(.*)$/.exec(effective);
      if (ww && curDef) curDef.write = ww[1].split('·').map((s) => s.trim()).filter(Boolean);
      continue;
    }
    const cells = effective.trim().replace(/^\|/, '').replace(/\|$/, '').split('|').map((c) => c.trim());
    if (cells.length < 5) continue;
    const [role, engine, c3, c4, c5, c6, c7, ...rest] = cells;
    if (role === '职位' || /^-+$/.test(role) || !role || role === 'human') continue;
    if (!hasEngine(engine)) continue;
    let hcTerm, nativeId, home, space, status, note;
    if (cells.length >= 8) {
      // v3.4（8列）：| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |
      [hcTerm, nativeId, home, space, status] = [c3, c4, c5, c6, c7];
      note = rest.join(' | ');
    } else if (cells.length >= 7) {
      // v3.3（7列）：| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | 状态 | 备注 |
      [hcTerm, nativeId, home, status] = [c3, c4, c5, c6];
      note = rest.join(' | ') || c7 || '';
      space = null;
    } else if (cells.length >= 6) {
      // v3.2（6列）：| 职位 | 引擎 | hc终端 | 原生会话id | 状态 | 备注 |
      [hcTerm, nativeId, status] = [c3, c4, c5];
      note = rest.join(' | ') || c6 || '';
      home = null;
      space = null;
    } else {
      // v2（5列）：| 职位 | 引擎 | 会话地址 | 状态 | 备注 |
      [nativeId, status] = [c3, c4];
      note = rest.join(' | ') || c5 || '';
      hcTerm = '—'; home = null; space = null;
    }
    members.push({
      role, engine,
      hcTerm: String(hcTerm).replace(/（.*）/, '').trim() || '—',
      nativeId: String(nativeId).replace(/（.*）/, '').trim() || '—',
      home: String(home || '').replace(/（.*）/, '').trim() || null,
      space: String(space || '').replace(/（.*）/, '').trim() || null,
      status, note,
    });
  }
  if (curDef) roleDefs.push(curDef);
  return { mode, fullAccess, members, roleDefs };
}
