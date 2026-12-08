// 目标项目 AGENTS.md 派生（单一真相源：从工具箱根 AGENTS.md 仅裁剪工具箱自身段落，完整保留目标项目三层布局、ref/download/release/.ovis/repo 规则与全部账本契约）

import { existsSync, readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url));
const TOOLBOX_ROOT = resolve(HERE, '../..');
const BUNDLED_AGENTS_SOURCE = resolve(HERE, '../templates/AGENTS.md.toolbox');

function resolveAgentsSourcePath(sourcePath) {
  if (sourcePath) return sourcePath;
  const repoRootAgents = join(TOOLBOX_ROOT, 'AGENTS.md');
  if (existsSync(repoRootAgents)) return repoRootAgents;
  const workspaceRootAgents = join(TOOLBOX_ROOT, '..', 'AGENTS.md');
  if (
    existsSync(workspaceRootAgents) &&
    existsSync(join(TOOLBOX_ROOT, '..', 'ledger')) &&
    readFileSync(workspaceRootAgents, 'utf8').includes('工具箱自身')
  ) {
    return workspaceRootAgents;
  }
  if (existsSync(BUNDLED_AGENTS_SOURCE)) return BUNDLED_AGENTS_SOURCE;
  return repoRootAgents;
}

/** 从工具箱 AGENTS.md 派生目标项目版 AGENTS.md：保留全部通用契约与目标项目三层布局，仅剔除工具箱自身段落。 */
export function deriveAgentsMd(sourcePath) {
  const src = readFileSync(resolveAgentsSourcePath(sourcePath), 'utf8');
  const lines = src.split('\n');
  const out = [];
  let skipToolboxBullet = false;

  for (const line of lines) {
    // 跳过「- **CodingHub 工具箱自身（十类）**」（及旧版 multi_cli）这一条及其续行（直到下一顶层列表项或空行/标题）
    if (/^-\s+\*\*(?:CodingHub|multi_cli) 工具箱自身/.test(line)) {
      skipToolboxBullet = true;
      continue;
    }
    if (skipToolboxBullet) {
      if (/^-\s+\*\*目标项目/.test(line) || /^#/.test(line) || line.trim() === '') {
        skipToolboxBullet = false;
      } else {
        continue;
      }
    }
    out.push(line);
  }

  return out
    .join('\n')
    .replace(/^# (?:CodingHub|multi_cli) 文件架构契约（AGENTS\.md）/m, '# 项目文件架构契约（AGENTS.md）')
    .replace(/（工具箱自身为 (?:`repo\/CHANGELOG\.md`|根 `CHANGELOG\.md`)，随产物分发）/g, '（随产物分发）')
    // 清除派生给目标项目的工具箱内部决策号：括号连同注释整段剥离（如「（D-022）」「（D-030，…）」），
    // 并兜底清除裸编号残留；绝不留下空括号或 `（D-###，…）` 形状。
    .replace(/[（(]\s*D-(?:\d{3}|###)(?:[，,、][^）)]*)?[）)]/g, '')
    .replace(/\bD-(?:\d{3}|###)\b/g, '')
    .replace(/\n{3,}/g, '\n\n')
    .trimEnd() + '\n';
}
