// roster 解析 v3 —— hc 时代地址簿（CodingHub T018，2026-11-21）
//
// ledger/roster.md 成员表的极小解析：mode 开关 + markdown 表。
// v3 语义变更（对 v2，ref/scripts-v2/roster.mjs）：
//   三地址列：投递走「hc终端」；「原生会话id」供 T020 resume；「主目录」=复活落位依据（agy 无原生 cwd 源，2026-11-21 错位事故后补）。
//   M 模式约定：终端以职位命名（leader/supervisor/verifier），roster 映射退化为可读性冗余。
// 导出 API 与 v2 兼容（parseRoster/findProjectRoot），watchdog/read/who 等消费方无感。

import { existsSync, readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

export function findProjectRoot(startDir) {
  let d = startDir || dirname(fileURLToPath(import.meta.url));
  for (;;) {
    if (existsSync(join(d, 'ledger', 'roster.md'))) return d;
    const up = dirname(d);
    if (up === d) return null;
    d = up;
  }
}

export function parseRoster(root) {
  const text = readFileSync(join(root, 'ledger', 'roster.md'), 'utf8');
  const mode = /^mode:\s*(S|M)\s*$/m.exec(text)?.[1] ?? 'S';
  const faRaw = /^full_access:\s*(true|false)\s*$/m.exec(text)?.[1];
  const fullAccess = faRaw ? faRaw === 'true' : true; // 默认开启全权限复活
  const members = [];
  let inComment = false;
  for (const line of text.split('\n')) {
    if (inComment) { if (line.includes('-->')) inComment = /^[\s|]*<!--.*-->/.test(line) ? false : !line.includes('<!--'); continue; }
    if (line.includes('<!--')) { if (!line.includes('-->')) inComment = true; continue; } // 示例行/注释不解析
    if (!line.startsWith('|')) continue;
    const cells = line.split('|').map((c) => c.trim());
    if (cells.length < 6) continue; // | 职位 | 引擎 | hc终端 | 状态 | 备注 |
    // v3.4：| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |
    //   space=Ovis 工作区实例 id（herdr.space）——标签的唯一持久真身（2026-11-20 净空实测：全灭后
    //   终端标签源尽灭，复活裸奔掉 Other terminals；工作区归属必须存映射表）
    let [role, engine, hcTerm, nativeId, c5, c6, c7, ...rest] = cells.slice(1, -1);
    if (!role || role === '职位' || /^-+$/.test(role) || role === 'human') {
      if (role === 'human') members.push({ role, engine: null, hcTerm: null, nativeId: null, home: null, space: null, status: null, note: rest.join(' | ') });
      continue;
    }
    let home, space, status, note;
    if (cells.length >= 10) { [home, space, status] = [c5, c6, c7]; note = rest.join(' | '); }
    else if (cells.length >= 9) { [home, status] = [c5, c6]; note = rest.join(' | ') || c7 || ''; space = null; }
    else if (cells.length >= 8) { [status] = [c5]; note = rest.join(' | ') || c6 || ''; home = null; space = null; }
    else { [nativeId, status, note] = [hcTerm, nativeId, c5 || '']; hcTerm = '—'; home = null; space = null; }
    members.push({ role, engine, hcTerm, nativeId, home, space, status, note });
  }
  return { mode, fullAccess, members };
}
