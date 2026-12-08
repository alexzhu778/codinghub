// 打开已有项目（承 v2 project/status/import 职责，T009）：读取初始化状态 + roster + manifest

import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { parseRosterText } from './render.mjs';

export function readProject(dir) {
  const rosterPath = join(dir, 'ledger', 'roster.md');
  if (!existsSync(rosterPath)) return { initialized: false };
  const roster = parseRosterText(readFileSync(rosterPath, 'utf8'));
  return {
    initialized: true,
    dir,
    mode: roster.mode,
    fullAccess: roster.fullAccess,
    members: roster.members,
    roleDefs: roster.roleDefs,
    subcliConfig: roster.subcliConfig,
    subclis: roster.subclis,
    // 阶段 098（T449）：透出既有 `## 席位环境`，/api/save 重新渲染 roster.md 时原样保留未改席位。
    seatEnvs: roster.seatEnvs,
    files: {
      agentsMd: existsSync(join(dir, 'AGENTS.md')),
      claudeMd: existsSync(join(dir, 'CLAUDE.md')),
      stagesTemplate: existsSync(join(dir, 'work', 'stages', '_template', 'contract.md')),
    },
  };
}
