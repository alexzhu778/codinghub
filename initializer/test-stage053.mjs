#!/usr/bin/env node
/**
 * 阶段 053（I-075 / I-076 / I-077 / I-078 / I-079 / I-080 / I-081）静态 + 动态隔离契约核验
 * （T193 · 验收标准 AT5 第 1 条：全面覆盖 I-075–I-081，含动态测试；含 C039 增补 startManaged/listen 断言）
 * - [G1 I-081+I-080（AT1 静态）] providers/pi 源（Rust 扩展名运行时拼接）两 prune 函数窗口：
 *   纯内存 prune（enabled_models / model_thinking_levels / model_compact_overrides retain 归属剔除、
 *   default_model / subagent_model 归属置 None）与落盘 prune（enabledModels / modelThinkingLevels /
 *   compaction.modelOverrides 删空删键、defaultProvider+defaultModel 双键同删、subagents.defaultModel 归属移除）；
 *   api/profiles 级联包装器（remove_pi_provider_in → 全局配置 load/prune/save → settings.json prune）；
 *   pi_detach_profile / delete_profile 级联接线（is_live 经 annotate_pi_live_status_with + 快照刷新）；
 *   049 不变式（create/update/attach 三函数零 prune 调用）；codex 五项官方对齐
 *   （BASE_INSTRUCTIONS 空串 + apply_patch_tool_type freeform + env_key/experimental_bearer_token
 *   互斥两 remove + Kimi Coding web_search live / GLM disabled + 残留顶层 model_context_window 清除）
 * - [G2 I-076+I-077（AT2 静态）] api/instances 双表三定义（DENY=Pi/Omp/Opencode、ALLOW 9 平台、
 *   supports_isolated_profile_switch 的 !DENY.contains && ALLOW.contains，zcode 不入两表）；
 *   switch_instance_profile / resume_session 两入口守卫（命中 bad_request 中文提示）；
 *   STRIP_ENV_KEYS 10 新键逐一；wait_for_fresh_bash_ready 恰两处调用且 send_text 带
 *   wrap_shell_reset_command、失败 kill+rm 清壳；find_herdr_space_for_cwd 的 projects.json /
 *   multi-cli 回落（read_active_project_dirs 单源）+ 对应单测在位；restart_instance 窗口内
 *   old_isolated_dir 孤儿清理 ≥2 处（重建 + 原壳复用）
 * - [G3 I-075+I-076（AT3 静态）] constants/agents.ts 双表三导出（Deny>Allow 严格表达式）；
 *   InstancesPage 「恢复会话」（历史未运行）/「重启会话」（运行中保持）两对文案 + 原壳换号 /
 *   换号续聊 / 选鉴权恢复 三入口 supportsIsolatedProfileSwitch 门控 + SESSION_AGENTS 零 zcode +
 *   toast/锁定提示同步；ResumeSessionModal api.refreshAllQuotas({ agent 静默刷新（cancelled 防竞态）
 *   + quotaRefreshing 手动刷新钮（animate-spin）+ 「5h 」/「周 」双窗口后缀与徽标 +
 *   Gemini 池识别 group.includes('gemini') || id.startsWith('gemini')
 * - [G4 I-078+I-079（AT4 静态）] scripts/watchdog.mjs 宕机短路先置 machine.hcCoreDown=true 再记事件保存、
 *   健康 tick（标记 true 或首条历史事件为陈年宕机行）置 false + 落「hc core 恢复」+ saveLedger
 *   持久化布尔；initializer/src/server.mjs RESOLVED_RE 增恢复事件、isRowStillActive 机器级判定
 *   （hcCoreDown===true 才活跃 / 旧账本缺字段且 state normal 且全员 normal 视为已恢复 / 全员死行仅
 *   paused 活跃）+ skipWait 严格布尔 → 常量 '1000' 注入与「立即硬切」文案；
 *   initializer/web/index.html 强制重生红钮（{force:true,currentEngine}）+ ROT_PICKER.force =
 *   opts?.force === true + skipWait 勾选框 + force 分支 mode:'force' 提交
 * - [G4d C039 增补（AT4）] server.mjs 中 agentPanel.startManaged() 必须位于 server.listen( 的
 *   绑定成功回调函数体内（出现在 server.listen( 行之后且在回调块内，绝不先于 listen 执行——
 *   防托管 panel 在端口占用早期误 unlink 现网 unix socket）
 * - [D1 I-078 动态] watchdog.mjs 真 tick 子进程（隔离 env + 假 hc + WATCHDOG_NO_SEND）：
 *   宕机 tick 记「hc core 不可达」并持久化 hcCoreDown=true → 健康 tick 落「hc core 恢复」并置
 *   false → 第二健康 tick 零重复；旧账本（machine 缺字段 + 陈年宕机行）健康 tick 仍补恢复
 * - [D2 I-078 动态] collectWatchdogAlerts 过滤矩阵：经 mkdtemp 内 driver 子进程动态 import
 *   server.mjs（本进程绝不 import），hcCoreDown=true 活跃 / =false + 恢复行消警 / 仅陈年行也消警 /
 *   旧账本缺字段+全员 normal 消警 / 成员 st=down 保持活跃 / 全员死行仅 paused 活跃 /
 *   成员级 blocked 判定零回归
 * - [D3 I-079 动态] /api/rotate/trigger force skipWait 透传链：隔离 server 子进程（随机空闲端口，
 *   绝不为 7320）→ 假项目本地 rotate.mjs 读回子进程 env：无 skipWait 零注入 + 文案 prepareTimeoutMin /
 *   skipWait:true 注入恒等 '1000' + 文案立即硬切 / skipWait:'true'（字符串）严格布尔零注入；
 *   收尾 server SIGKILL + 等待退出 + /proc 扫描零残留 + mkdtemp 清理
 * - [G5 隐私红线（AT5）] git diff 新增行（跳过 *.snap）+ 未跟踪新文件全文 + 本测试源码自身：
 *   零绝对家目录硬编码（needle 运行时拼接）
 * - [X1 049/052 锚点零回归（非契约补充）] agents.ts MAX_GLOBAL_ENABLED_MODELS=10 / AGENT_ORDER 零
 *   zcode / opencode supportsApiPreset:false；pi 源（Rust 扩展名运行时拼接）C038 R1a 门控与 remove("enabledModels")；
 *   profiles 源 update_global_runtime_settings Some(Vec::new())；两页 PiGlobalRuntimeCard /
 *   ApiVendorBanner 在位
 *
 * 隔离红线（沿 test-stage052 头注释 + C039 紧急加固）：静态核验不 import 任何 repo 模块；
 * 全程 mkdtempSync 隔离目录；所有动态用例（含子进程）在 import/执行任何 repo 模块前钉死完整隔离
 * env（五项缺一不可，全部指向 mkdtemp 内，绝不指向 /run/user/**）：
 *   CODINGHUB_NO_LISTEN='1' · AGENT_PANEL_MANAGED='0' · CODINGHUB_PANEL_AUTOSTART='0' ·
 *   CODINGHUB_PROJECTS_FILE=<mkdtemp 文件> · AGENT_PANEL_UNIX_SOCKET=<mkdtemp 路径> ·
 *   CODINGHUB_ROTATE_SETTINGS_FILE / HOME / HC_BIN / WATCHDOG_NO_SEND 同样指向 mkdtemp 或假值；
 *   collectWatchdogAlerts 经 driver 子进程动态 import（本测试进程零 repo 模块 import）；
 *   server.mjs 动态用例为唯一例外（skipWait 需真实监听）：仅去掉 CODINGHUB_NO_LISTEN、绑随机空闲
 *   端口（绝不为 7320），其余隔离 env 全数保留（startManaged 被 AGENT_PANEL_MANAGED='0' +
 *   CODINGHUB_PANEL_AUTOSTART='0' 短路，且 AGENT_PANEL_UNIX_SOCKET 钉在 mkdtemp 内双保险）；
 *   git 一律 -C repo 根只读子进程调用（diff / ls-files --others，零写入零暂存）；
 *   绝不读写真实 ~/.config/codinghub/**、work/status/*.md、work/handoffs/**；绝不监听 :7320、
 *   绝不对任何真实 hc 终端发命令、不启动常驻调度器；收尾确认无残留 node 进程 + mkdtemp 清理；
 *   Rust/TS 源文件扩展名一律运行时拼接（本文件自身零该字面量）；隐私 needle 一律运行时拼接
 *   （本文件自身零绝对家目录字面）；无调试输出。
 */
import assert from 'node:assert/strict';
import { spawnSync, spawn } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import net from 'node:net';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const PANEL_SRC = join(REPO_ROOT, 'agent-panel', 'src');
const WEB_SRC = join(REPO_ROOT, 'agent-panel', 'web', 'src');
const SERVER_MJS = join(REPO_ROOT, 'initializer', 'src', 'server.mjs');
const WATCHDOG_MJS = join(REPO_ROOT, 'scripts', 'watchdog.mjs');

// Rust/TS 源文件扩展名运行时拼接（本文件自身零该字面量；派发书红线）
const RS_EXT = '.r' + 's';
const TS_EXT = '.t' + 's';
const TSX_EXT = TS_EXT + 'x';

const PI_RS = join(PANEL_SRC, 'providers', 'pi' + RS_EXT);
const PROFILES_RS = join(PANEL_SRC, 'api', 'profiles' + RS_EXT);
const CODEX_RS = join(PANEL_SRC, 'providers', 'codex' + RS_EXT);
const INSTANCES_RS = join(PANEL_SRC, 'api', 'instances' + RS_EXT);
const AGENTS_TS = join(WEB_SRC, 'constants', 'agents' + TS_EXT);
const INSTANCES_TSX = join(WEB_SRC, 'pages', 'InstancesPage' + TSX_EXT);
const RESUME_MODAL_TSX = join(WEB_SRC, 'components', 'modals', 'ResumeSessionModal' + TSX_EXT);
const INDEX_HTML = join(REPO_ROOT, 'initializer', 'web', 'index.html');
const PROFILES_PAGE_TSX = join(WEB_SRC, 'pages', 'ProfilesPage' + TSX_EXT);
const OVERVIEW_PAGE_TSX = join(WEB_SRC, 'pages', 'OverviewPage' + TSX_EXT);

// 隔离运行根（动态用例的工作区；静态核验零读写）
const RUN = mkdtempSync(join(tmpdir(), 's053-s5-'));
const ISO_HOME = join(RUN, 'home-iso');
mkdirSync(ISO_HOME, { recursive: true });

// ---------------- 动态用例统一隔离 env（C039 红线：五项缺一不可，全部指向 mkdtemp 内） ----------------

/** 返回一份全新隔离 env 对象（防调用方篡改共享对象）；watchdog 账本/注册表相关 env 全部指向 mkdtemp。 */
const isolationEnv = () => ({
  HOME: ISO_HOME,
  PATH: '/usr/local/bin:/usr/bin:/bin',
  CODINGHUB_NO_LISTEN: '1',
  AGENT_PANEL_MANAGED: '0',
  CODINGHUB_PANEL_AUTOSTART: '0',
  CODINGHUB_PROJECTS_FILE: join(RUN, 'projects.json'),
  AGENT_PANEL_UNIX_SOCKET: join(RUN, 'agent-panel.sock'),
  CODINGHUB_ROTATE_SETTINGS_FILE: join(RUN, 'rotate-settings.json'),
  CODINGHUB_AUTH_FILE: join(RUN, 'auth.json'),
  CODINGHUB_DEVICES_FILE: join(RUN, 'devices.json'),
  HC_BIN: join(RUN, 'no-such-hc'),
  WATCHDOG_NO_SEND: '1',
});
// 本测试进程自身同样钉死（防任何意外 import 次序问题；静态部分零副作用）
for (const [k, v] of Object.entries(isolationEnv())) process.env[k] = v;
writeFileSync(process.env.CODINGHUB_PROJECTS_FILE, JSON.stringify({ version: 3, projects: [] }));
writeFileSync(process.env.CODINGHUB_ROTATE_SETTINGS_FILE, JSON.stringify({ warnEnabled: false }));

// ---------------- 断言骨架（沿 test-stage052：逐项 PASS，失败不中断） ----------------

let passed = 0;
const failures = [];
async function check(name, fn) {
  try {
    await fn();
    passed += 1;
    console.log(`PASS ${name}`);
  } catch (e) {
    failures.push(`${name}: ${e.message}`);
    console.log(`FAIL ${name}: ${e.message}`);
  }
}
const readText = (p) => readFileSync(p, 'utf8');
const linesOf = (src) => src.split('\n');
const countOf = (src, needle) => src.split(needle).length - 1;

/** src 中 anchor 首次出现行号（1-based；未找到抛错）。 */
function lineOf(src, anchor, label = anchor) {
  const i = src.indexOf(anchor);
  assert.ok(i >= 0, `应含锚点 ${JSON.stringify(label)}`);
  return src.slice(0, i).split('\n').length;
}

/** 从 anchor 起取 n 行窗口文本。 */
function windowFrom(src, anchor, n, label = anchor) {
  const start = lineOf(src, anchor, label);
  return linesOf(src).slice(start - 1, start - 1 + n).join('\n');
}

/** anchor 上方 k 行 + 本行的窗口文本。 */
function windowAroundLine(lines, oneBasedLineNo, kAbove) {
  return lines.slice(Math.max(0, oneBasedLineNo - 1 - kAbove), oneBasedLineNo).join('\n');
}

/** 花括号配平：返回从 openIdx 的 { 起到配平 } 的块文本（范本 test-stage049）。 */
function balancedBraceBlock(src, openIdx) {
  let depth = 0;
  for (let i = openIdx; i < src.length; i++) {
    if (src[i] === '{') depth += 1;
    else if (src[i] === '}') {
      depth -= 1;
      if (depth === 0) return src.slice(openIdx, i + 1);
    }
  }
  throw new Error(`花括号未闭合（idx=${openIdx}）`);
}

/** 提取 anchor 之后到首个 endRe 命中行（不含）之间的文本（范本 test-stage052）。 */
function blockUntil(src, anchor, endRe, label = anchor) {
  const lines = linesOf(src);
  const start = lineOf(src, anchor, label);
  for (let i = start; i < lines.length; i++) {
    if (endRe.test(lines[i])) return { text: lines.slice(start - 1, i).join('\n'), endLine: i + 1 };
  }
  return { text: lines.slice(start - 1).join('\n'), endLine: lines.length };
}

// =====================================================================
console.log('==> [G1] I-081 Pi 撤卡级联清理 + I-080 Codex 官方对齐（AT1，Rust 静态窗口核验）');

await check('G1a I-081（AT1）：prune_pi_provider_from_runtime_settings 窗口含 enabled_models/model_thinking_levels/model_compact_overrides 归属 retain + default_model/subagent_model 归属置 None', () => {
  const { text: win } = blockUntil(readText(PI_RS), 'pub fn prune_pi_provider_from_runtime_settings(', /^\}/);
  assert.ok(win.includes('enabled_models'), '应处理 enabled_models');
  assert.ok(win.includes('model_thinking_levels'), '应处理 model_thinking_levels');
  assert.ok(win.includes('model_compact_overrides'), '应处理 model_compact_overrides');
  assert.ok(win.includes('model_id_belongs_to_provider'), '归属判定应统一走 model_id_belongs_to_provider（<pid>/ 前缀）');
  assert.ok((win.match(/\.retain\(/g) || []).length >= 3, `三个集合应各自 retain 剔除（实得 ${(win.match(/\.retain\(/g) || []).length}）`);
  const iDefault = win.indexOf('default_model = None');
  const iSub = win.indexOf('subagent_model = None');
  assert.ok(iDefault >= 0, 'default_model 归属被撤厂商应置 None（留空交 Pi/OMP CLI 自动默认）');
  assert.ok(iSub >= 0, 'subagent_model 归属被撤厂商应置 None');
  assert.ok(win.includes('-> bool'), '纯函数应返回 bool（是否有变更）');
});

await check('G1b I-081（AT1）双窗口：prune_pi_provider_from_settings_path 对外 2 参纯委托 _with + prune_pi_provider_from_settings_path_with 窗口含 enabledModels/modelThinkingLevels/compaction.modelOverrides 删空删键 + defaultProvider/defaultModel 双键同删 + subagents.defaultModel 归属移除', () => {
  const { text: delegate } = blockUntil(readText(PI_RS), 'pub fn prune_pi_provider_from_settings_path(', /^\}/);
  assert.ok(delegate.includes('prune_pi_provider_from_settings_path_with('), '对外 2 参兼容签名应纯委托 prune_pi_provider_from_settings_path_with（C040 方案 B）');
  assert.ok(!delegate.includes('obj.remove('), '对外入口应零内联删除逻辑（纯委托）');
  const { text: win } = blockUntil(readText(PI_RS), 'pub fn prune_pi_provider_from_settings_path_with(', /^\}/);
  assert.ok(win.includes('"enabledModels"'), '应 prune enabledModels');
  assert.ok(win.includes('"modelThinkingLevels"'), '应 prune modelThinkingLevels');
  assert.ok(win.includes('compaction'), '应下钻 compaction');
  assert.ok(win.includes('"modelOverrides"'), '应 prune compaction.modelOverrides');
  assert.ok(win.includes('prune_provider_entries_under_key'), '数组/映射两态应共用删空删键核心');
  const iDp = win.indexOf('obj.remove("defaultProvider")');
  const iDm = win.indexOf('obj.remove("defaultModel")');
  assert.ok(iDp >= 0 && iDm >= 0, 'defaultProvider == pid 或 defaultModel 带 <pid>/ 前缀时双键同删（留空交 CLI 自动默认）');
  assert.ok(Math.abs(iDp - iDm) < 60, `双键应紧邻同删（相距 ${Math.abs(iDp - iDm)} 字符）`);
  assert.ok(win.includes('subagents'), '应处理 subagents');
  assert.ok(/subagents[\s\S]{0,80}defaultModel|defaultModel[\s\S]{0,80}subagents/.test(win), 'subagents.defaultModel 归属被撤厂商应移除');
});

await check('G1c I-081（AT1）：prune_pi_family_provider_cascade 窗口含 remove_pi_provider_in → 全局配置 load/prune/save → settings.json prune', () => {
  const { text: win } = blockUntil(readText(PROFILES_RS), 'fn prune_pi_family_provider_cascade(', /^\}/);
  assert.ok(win.includes('remove_pi_provider_in'), '应先清 auth.json[pid] / models.json.providers[pid]');
  assert.ok(win.includes('load_global_pi_family_runtime_settings'), '应读全局运行配置');
  assert.ok(win.includes('prune_pi_provider_from_runtime_settings'), '应对全局配置做内存 prune');
  assert.ok(win.includes('save_global_pi_family_runtime_settings'), 'prune 有变更才回写全局配置');
  assert.ok(win.includes('prune_pi_provider_from_settings_path'), '应同步 prune <agent_dir>/settings.json');
  const iRemove = win.indexOf('remove_pi_provider_in');
  const iPrune = win.indexOf('prune_pi_provider_from_settings_path');
  assert.ok(iPrune > iRemove, '顺序应为先清 auth/models 再级联配置 prune');
});

await check('G1d I-081（AT1）：pi_detach_profile / delete_profile 窗口含级联接线（annotate is_live + prune cascade + 快照刷新）；create/update/attach 三函数零 prune 调用（049 不变式）', () => {
  for (const [label, anchor] of [
    ['pi_detach_profile', 'pub async fn pi_detach_profile('],
    ['delete_profile', 'pub async fn delete_profile('],
  ]) {
    const { text: win } = blockUntil(readText(PROFILES_RS), anchor, /^\}/);
    assert.ok(win.includes('annotate_pi_live_status_with'), `${label} 应经 annotate_pi_live_status_with 判 is_live`);
    assert.ok(win.includes('pi_live_enabled'), `${label} 应读 pi_live_enabled 判定`);
    assert.ok(win.includes('prune_pi_family_provider_cascade'), `${label} 应接线撤卡级联清理`);
    assert.ok(win.includes('refresh_rotate_snapshot_best_effort'), `${label} 级联后应刷新 rotate 快照`);
  }
  for (const [label, anchor] of [
    ['create_profile', 'pub async fn create_profile('],
    ['update_profile', 'pub async fn update_profile('],
    ['pi_attach_profile', 'pub async fn pi_attach_profile('],
  ]) {
    const { text: win } = blockUntil(readText(PROFILES_RS), anchor, /^\}/);
    assert.ok(!win.includes('prune_pi_family_provider_cascade'), `${label} 绝不调用撤卡级联（049 不变式）`);
    assert.ok(!win.includes('prune_pi_provider_from_settings_path'), `${label} 绝不触碰 settings.json prune（049 不变式）`);
  }
});

await check('G1e I-080（AT1）：codex 五项 —— BASE_INSTRUCTIONS 空串 + apply_patch_tool_type freeform + env_key/bearer 互斥两 remove + Kimi web_search live（GLM disabled）+ 残留顶层 model_context_window 清除', () => {
  const src = readText(CODEX_RS);
  assert.ok(src.includes('const CODEX_CATALOG_BASE_INSTRUCTIONS: &str = "";'), 'CODEX_CATALOG_BASE_INSTRUCTIONS 应为空串（官方对齐）');
  const catWin = windowAroundLine(linesOf(src), lineOf(src, '"apply_patch_tool_type": "freeform"'), 6);
  assert.ok(catWin.includes('"apply_patch_tool_type": "freeform"'), '每条目录对象应新增 apply_patch_tool_type: freeform');
  assert.ok(catWin.includes('"base_instructions": CODEX_CATALOG_BASE_INSTRUCTIONS'), 'base_instructions 应引用空串常量');
  const mutWin = windowFrom(src, 'let explicit_env_key = Self::custom_env_key(payload);', 80);
  assert.ok(mutWin.includes('provider_tbl.remove("experimental_bearer_token")'), '显式 codexEnvKey 分支应移除残留 bearer（严格互斥）');
  assert.ok(mutWin.includes('provider_tbl.remove("env_key")'), '无显式 env_key 分支应移除 env_key（严格互斥）');
  assert.ok(mutWin.includes('provider_tbl["experimental_bearer_token"] = value(api_key)'), '无显式 env_key 分支应内联 bearer');
  assert.ok(mutWin.includes('requires_openai_auth'), 'bearer 分支应写默认 requires_openai_auth = false');
  const iRmBearer = mutWin.indexOf('provider_tbl.remove("experimental_bearer_token")');
  const iRmEnvKey = mutWin.indexOf('provider_tbl.remove("env_key")');
  assert.ok(iRmBearer < iRmEnvKey, 'Some(env_key) 分支应先于 else 分支（互斥两 remove 各在其分支内）');
  const iCtxRm = lineOf(src, 'doc.remove("model_context_window")');
  const ctxWin = windowAroundLine(linesOf(src), iCtxRm, 12);
  assert.ok(ctxWin.includes('codexContextWindow'), '残留顶层 model_context_window 清除应有 codexContextWindow 显式门控');
  assert.ok(ctxWin.includes('is_none()'), '仅未显式配置 codexContextWindow 时清除');
  assert.ok(ctxWin.indexOf('is_none()') < ctxWin.indexOf('doc.remove("model_context_window")'), '门控判定应先于 remove');
  const wsWin = windowFrom(src, 'let web_search_explicit = payload', 45);
  assert.ok(wsWin.includes('codexWebSearch'), '显式 codexWebSearch 优先');
  assert.ok(wsWin.includes('!= Some("enabled")'), 'enabled 语义 = Codex 自身默认 → 键不落盘');
  assert.ok(wsWin.includes('api.kimi.com/coding') && wsWin.includes('api.kimi.ai/coding'), 'Kimi Coding 双端点应识别');
  assert.ok(wsWin.includes('doc["web_search"] = value("live")'), 'Kimi Coding 应默认 web_search = live');
  assert.ok(wsWin.includes('doc["web_search"] = value("disabled")'), 'GLM（bigmodel.cn/z.ai/glm*）应维持 disabled');
});

// =====================================================================
console.log('==> [G2] I-076 双表守卫 + I-077 重启/恢复加固（AT2，Rust 静态窗口核验）');

await check('G2a I-076（AT2）：双表三定义（DENY=Pi/Omp/Opencode、ALLOW 9 平台）+ supports_isolated_profile_switch 的 !DENY.contains && ALLOW.contains + zcode 不入两表', () => {
  const src = readText(INSTANCES_RS);
  const denyWin = windowFrom(src, 'pub(crate) const ISOLATED_SWITCH_DENY_AGENTS', 2);
  for (const must of ['AgentKind::Pi', 'AgentKind::Omp', 'AgentKind::Opencode']) {
    assert.ok(denyWin.includes(must), `DENY 表应含 ${must}`);
  }
  assert.ok(!denyWin.includes('Zcode'), 'DENY 表零 zcode（049 收口）');
  const { text: allowBlock } = blockUntil(src, 'pub(crate) const ISOLATED_SWITCH_ALLOW_AGENTS', /^\];/);
  for (const must of ['Antigravity', 'Claude', 'Codex', 'Gemini', 'Copilot', 'Grok', 'Kimi', 'Devin', 'Muse']) {
    assert.ok(allowBlock.includes(`AgentKind::${must}`), `ALLOW 表应含 ${must}`);
  }
  assert.ok(!allowBlock.includes('Zcode') && !allowBlock.includes('AgentKind::Pi') && !allowBlock.includes('AgentKind::Omp') && !allowBlock.includes('AgentKind::Opencode'), 'ALLOW 表零 zcode/Pi/Omp/Opencode（与前端 DENY 同源）');
  const { text: guardWin } = blockUntil(src, 'pub(crate) fn supports_isolated_profile_switch', /^\}/);
  assert.ok(guardWin.includes('!ISOLATED_SWITCH_DENY_AGENTS.contains(&agent) && ISOLATED_SWITCH_ALLOW_AGENTS.contains(&agent)'), 'Deny 绝对优先于 Allow 的严格表达式');
});

await check('G2b I-076（AT2）：switch_instance_profile / resume_session 两入口守卫（!supports_isolated_profile_switch → bad_request 中文提示）', () => {
  const src = readText(INSTANCES_RS);
  const { text: switchWin } = blockUntil(src, 'pub async fn switch_instance_profile(', /^\}/);
  assert.ok(switchWin.includes('!supports_isolated_profile_switch('), 'switch_instance_profile 应调用双表守卫');
  assert.ok(switchWin.includes('bad_request'), '命中不可用表应返 400 bad_request');
  assert.ok(switchWin.includes('「重启会话」'), '守卫提示应指引运行中「重启会话」');
  const { text: resumeWin } = blockUntil(src, 'pub async fn resume_session(', /^\}/);
  assert.ok(resumeWin.includes('!supports_isolated_profile_switch('), 'resume_session 应调用双表守卫');
  assert.ok(resumeWin.includes('bad_request'), '命中不可用表应返 400 bad_request');
  assert.ok(resumeWin.includes('「恢复会话」'), '守卫提示应指引宿主默认「恢复会话」');
});

await check('G2c I-077（AT2）：STRIP_ENV_KEYS 补入 10 新隔离键逐一在位', () => {
  const { text: win } = blockUntil(readText(INSTANCES_RS), 'const STRIP_ENV_KEYS: &[&str] = &[', /^\];/);
  for (const key of [
    'PI_CODING_AGENT_DIR',
    'OMP_AGENT_DIR',
    'OMP_CODING_AGENT_DIR',
    'KIMI_CODE_HOME',
    'AGENT_PANEL_INSTANCE_DIR',
    'AGY_SHIM_BYPASS',
    'AGY_CLI_FORCE_FILE_TOKEN_STORAGE',
    'KIMI_API_KEY',
    'DEEPSEEK_API_KEY',
    'OPENAI_BASE_URL',
  ]) {
    assert.ok(win.includes(`"${key}"`), `STRIP_ENV_KEYS 应含 ${key}`);
  }
});

await check('G2d I-077（AT2）：wait_for_fresh_bash_ready 恰两处调用，每处 send_text 带 wrap_shell_reset_command 且失败 kill+rm 清壳；定义窗口含轮询/上限', () => {
  const src = readText(INSTANCES_RS);
  const defWin = blockUntil(src, 'async fn wait_for_fresh_bash_ready(', /^\}/).text;
  assert.ok(defWin.includes('fresh_bash_shell_ready'), '定义应轮询 fresh_bash_shell_ready 判据');
  assert.ok(defWin.includes('deadline'), '应带上限超时（deadline）');
  const callLines = [];
  linesOf(src).forEach((l, i) => {
    if (l.includes('wait_for_fresh_bash_ready(&state.herdr')) callLines.push(i + 1);
  });
  assert.equal(callLines.length, 2, `空壳就绪等待应恰两处调用（resume 宿主默认 + restart 重建，实得 ${callLines.length}：L${callLines.join(', L')}）`);
  const all = linesOf(src);
  for (const no of callLines) {
    const win = all.slice(no - 1, no + 34).join('\n');
    assert.ok(win.includes('wrap_shell_reset_command('), `L${no} 调用后的 send_text 应套 PTY 复位前缀`);
    assert.ok(/\.kill\(/.test(win), `L${no} 调用后发送失败应 kill 刚建空壳`);
    assert.ok(/\.rm\(/.test(win), `L${no} 调用后发送失败应 rm 刚建空壳`);
    assert.ok(win.includes('ApiError::internal'), `L${no} 失败路径应返回错误（不留孤儿 bash 终端）`);
  }
});

await check('G2e I-077（AT2）：find_herdr_space_for_cwd 回落读 projects.json / multi-cli（read_active_project_dirs 单源）+ 对应 Rust 单测在位', () => {
  const src = readText(INSTANCES_RS);
  const { text: win } = blockUntil(src, 'async fn find_herdr_space_for_cwd(', /^\}/);
  assert.ok(win.includes('read_active_project_dirs'), '回落应经 sessions::read_active_project_dirs 单源解析');
  assert.ok(win.includes('projects.json'), '回落注释/实现应含总台在管项目记录表');
  assert.ok(/multi-cli/.test(win), '应兼容 legacy multi-cli 回落');
  assert.ok(/starts_with\(&proj\)|== proj/.test(win), '项目根或子路径命中均应返回目录名');
  assert.ok(src.includes('async fn find_herdr_space_for_cwd_falls_back_to_projects_registry'), 'AT2 要求的 projects.json 回落单测应在位');
});

await check('G2f I-077（AT2）：restart_instance 窗口内 old_isolated_dir 孤儿清理 ≥2 处（重建 + 原壳复用），均接 terminate_orphaned_dir_processes', () => {
  const src = readText(INSTANCES_RS);
  const { text: win } = blockUntil(src, 'pub async fn restart_instance(', /^\}/);
  assert.ok(win.includes('let old_isolated_dir = db_rec'), '应先解析旧隔离目录');
  const cleanups = (win.match(/if let Some\(dir\) = old_isolated_dir \{/g) || []).length;
  assert.ok(cleanups >= 2, `old_isolated_dir 清理应 ≥2 处（重建 + 原壳复用，实得 ${cleanups}）`);
  assert.ok(win.includes('原壳复用分支与重建分支同款') || (win.match(/terminate_orphaned_dir_processes\(&dir\)/g) || []).length >= 2, '复用分支应与重建分支同款清理（terminate_orphaned_dir_processes）');
  assert.ok((win.match(/terminate_orphaned_dir_processes\(&dir\)/g) || []).length >= 2, `孤儿进程清理调用应 ≥2 处（实得 ${(win.match(/terminate_orphaned_dir_processes\(&dir\)/g) || []).length}）`);
  assert.ok(win.includes('wait_for_fresh_bash_ready(&state.herdr, &new_term.address)'), '重建分支应经空壳就绪等待');
});

// =====================================================================
console.log('==> [G3] I-075 换号双窗口刷新 + I-076 前端双表与两对文案（AT3，静态源码核验）');

await check('G3a I-076（AT3）：agents.ts 双表三导出（DENY pi/omp/opencode、ALLOW 9 平台）+ supportsIsolatedProfileSwitch 严格 !DENY.includes && ALLOW.includes', () => {
  const src = readText(AGENTS_TS);
  assert.ok(src.includes('export const ISOLATED_SWITCH_DENY_AGENTS: readonly AgentKind[]'), '应导出 DENY 双表');
  const { text: denyBlock } = blockUntil(src, 'export const ISOLATED_SWITCH_DENY_AGENTS', /^\];/);
  for (const must of ["'pi'", "'omp'", "'opencode'"]) {
    assert.ok(denyBlock.includes(must), `DENY 表应含 ${must}`);
  }
  assert.ok(!denyBlock.includes("'zcode'"), 'DENY 表零 zcode');
  assert.ok(src.includes('export const ISOLATED_SWITCH_ALLOW_AGENTS: readonly AgentKind[]'), '应导出 ALLOW 双表');
  const { text: allowBlock } = blockUntil(src, 'export const ISOLATED_SWITCH_ALLOW_AGENTS', /^\];/);
  for (const must of ["'antigravity'", "'claude'", "'codex'", "'gemini'", "'copilot'", "'grok'", "'kimi'", "'devin'", "'muse'"]) {
    assert.ok(allowBlock.includes(must), `ALLOW 表应含 ${must}`);
  }
  assert.ok(!allowBlock.includes("'zcode'") && !allowBlock.includes("'pi'") && !allowBlock.includes("'omp'") && !allowBlock.includes("'opencode'"), 'ALLOW 表零 zcode/Pi 家族（与后端同源）');
  const { text: guardWin } = blockUntil(src, 'export function supportsIsolatedProfileSwitch(', /^\}/);
  const flatGuard = guardWin.replace(/\s+/g, ' ');
  assert.ok(flatGuard.includes('!ISOLATED_SWITCH_DENY_AGENTS.includes(agent) && ISOLATED_SWITCH_ALLOW_AGENTS.includes(agent)'), 'Deny 绝对优先于 Allow（严格表达式）');
});

await check('G3b I-076（AT3）：InstancesPage「恢复会话」（历史未运行）/「重启会话」（运行中保持）两对文案 + 三入口 supportsIsolatedProfileSwitch 门控 + SESSION_AGENTS 零 zcode + toast/锁定提示同步', () => {
  const src = readText(INSTANCES_TSX);
  const lines = linesOf(src);
  assert.ok(src.includes('恢复会话'), '历史未运行宿主默认按钮应改「恢复会话」');
  assert.ok(src.includes("'已以宿主默认鉴权恢复原会话'"), '成功 toast 应同步为恢复语义');
  assert.ok(src.includes("'恢复会话失败'"), '失败 toast 应同步为恢复语义');
  assert.ok(src.includes("lifecycleLockTitle(s.lifecycle, '「恢复会话」')"), 'rotating 锁定 title 应同步「恢复会话」');
  assert.ok(src.includes('仅「重启会话 / 恢复会话」放行'), 'rotating_blocked 提示应双动作放行');
  assert.ok((src.match(/重启会话/g) || []).length >= 2, '运行中「重启会话」应保留（运行卡 + 历史运行中）');
  // 三入口门控：instAgentKind（换号续聊）+ s.agent ×2（原壳换号 / 选鉴权恢复）
  const gates = [];
  lines.forEach((l, i) => {
    if (l.includes('supportsIsolatedProfileSwitch(')) gates.push({ no: i + 1, line: l });
  });
  assert.ok(gates.length >= 3, `三入口应各自经 supportsIsolatedProfileSwitch 门控（实得 ${gates.length}）`);
  assert.ok(gates.some((g) => g.line.includes('instAgentKind')), '运行卡「换号续聊」应经 instAgentKind 门控');
  const sGates = gates.filter((g) => g.line.includes('s.agent'));
  assert.ok(sGates.length >= 2, `历史卡「原壳换号」与「选鉴权恢复」应各经 s.agent 门控（实得 ${sGates.length}）`);
  const win1 = lines.slice(sGates[0].no - 1, sGates[0].no + 60).join('\n');
  const win2 = lines.slice(sGates[1].no - 1, sGates[1].no + 60).join('\n');
  assert.ok(win1.includes('原壳换号'), '第一处 s.agent 门控应包裹「原壳换号」');
  assert.ok(win2.includes('选鉴权恢复'), '第二处 s.agent 门控应包裹「选鉴权恢复」');
  assert.ok(win2.includes('恢复会话'), '「选鉴权恢复」else 分支应保留宿主默认「恢复会话」');
  const switchWin = lines.slice(gates[0].no - 1, gates[0].no + 160).join('\n');
  assert.ok(switchWin.includes('换号续聊') && switchWin.includes('重启会话'), '运行卡窗口应同时含「换号续聊」（门控内）与「重启会话」（恒显示）');
  const { text: sessBlock } = blockUntil(src, 'const SESSION_AGENTS: AgentKind[] = [', /^\];/);
  assert.ok(!sessBlock.includes("'zcode'"), 'SESSION_AGENTS 零 zcode（049 收口零回归）');
});

await check('G3c I-075（AT3）：ResumeSessionModal 静默刷新 api.refreshAllQuotas({ agent + cancelled 防竞态 + quotaRefreshing 手动刷新钮（animate-spin）+ 5h/周 双窗口 + Gemini 池识别', () => {
  const src = readText(RESUME_MODAL_TSX);
  assert.ok(src.includes('api.refreshAllQuotas({ agent'), '应经可用配额刷新接口静默刷新该 agent 最新配额');
  const refreshWin = blockUntil(src, 'const refreshQuotasSilently = useCallback(', /^\);/).text;
  assert.ok(refreshWin.includes('mergeFreshQuotas(freshList)'), '刷新结果应原地合并 profiles（不阻塞弹窗打开）');
  assert.ok(refreshWin.includes('return false'), '失败应静默返回 false');
  const effectIdx = src.indexOf('let cancelled = false;');
  assert.ok(effectIdx >= 0, '静默刷新应带 cancelled 旗标防竞态');
  assert.ok(src.includes('const [quotaRefreshing, setQuotaRefreshing] = useState(false);'), '应含 quotaRefreshing 状态');
  assert.ok(/disabled=\{quotaRefreshing\}/.test(src), '手动刷新钮刷新中应禁用');
  assert.ok(src.includes("quotaRefreshing ? 'animate-spin' : ''"), '手动刷新钮应带 loading 转圈');
  assert.ok(src.includes('刷新该平台最新配额'), '手动刷新钮应有可读 title/aria');
  const dualWin = blockUntil(src, 'function getDualWindowPercents(', /^\}/).text;
  assert.ok(dualWin.includes('isAgyGeminiPoolWindow'), 'Antigravity 应专项过滤仅保留自家 Gemini 池子');
  const agyWin = blockUntil(src, 'function isAgyGeminiPoolWindow(', /^\}/).text;
  assert.ok(agyWin.includes("group.includes('gemini') || id.startsWith('gemini')"), 'Gemini 池识别应 = group 含 gemini 或窗口 id 以 gemini 开头');
  const suffixWin = blockUntil(src, 'function formatQuotaOptionSuffix(', /^\}/).text;
  assert.ok(suffixWin.includes('`5h ${'), '下拉后缀应展示 5h 额度');
  assert.ok(suffixWin.includes('`周 ${'), '下拉后缀应展示周额度');
  const badgeWin = windowFrom(src, '5h {formatQuotaPct(selectedDualQuota.fiveHour)}', 8);
  assert.ok(badgeWin.includes('周 {formatQuotaPct(selectedDualQuota.weekly)}'), '选中卡徽标应展示 5h + 周双窗口');
});

// =====================================================================
console.log('==> [G4] I-078 看门狗自动消警 + I-079 强制重生弹窗（AT4 静态锚点）');

await check('G4a I-078（AT4）：watchdog.mjs 宕机短路先置 machine.hcCoreDown=true 再记事件保存；健康 tick（标记 true 或首条历史事件陈年宕机行）置 false + 落恢复事件；saveLedger 持久化布尔', () => {
  const src = readText(WATCHDOG_MJS);
  const iDown = lineOf(src, 'if (hcCoreDown && process.env.WATCHDOG_FORCE_HEAL_ON_ALL_ERR');
  const downWin = linesOf(src).slice(iDown - 1, iDown + 5).join('\n');
  const iSetTrue = downWin.indexOf('L.machine.hcCoreDown = true');
  const iEv = downWin.indexOf("ev(L, 'hc core 不可达'");
  assert.ok(iSetTrue >= 0, '宕机短路分支应先置机器级 hcCoreDown = true');
  assert.ok(iEv > iSetTrue, `契约顺序「置标记 → 记事件 → 保存」（置 ${iSetTrue} → 事件 ${iEv}）`);
  assert.ok(iEv >= 0 && downWin.includes('saveLedger'), '记事件后应 saveLedger 持久化');
  const iHealthy = lineOf(src, "if (!hcCoreDown && (L.machine.hcCoreDown === true || String(L.events[0] ?? '').includes('hc core 不可达')))");
  const healthyWin = linesOf(src).slice(iHealthy - 1, iHealthy + 3).join('\n');
  const saveCalls = [];
  linesOf(src).forEach((l, i) => { if (/saveLedger\(L\)/.test(l) && !l.includes('function saveLedger')) saveCalls.push(i + 1); });
  assert.ok(healthyWin.includes('L.machine.hcCoreDown = false'), '健康 tick 应置 hcCoreDown = false');
  assert.ok(healthyWin.includes("ev(L, 'hc core 恢复', 'herdr-core 通信恢复正常，告警自动解除')"), '健康 tick 应落「hc core 恢复」事件');
  assert.ok(saveCalls.some((n) => n > iHealthy + 3), `恢复标记应随 tick 收尾 saveLedger 持久化（saveLedger 调用行：L${saveCalls.join(', L')}；持久化行为另由 D1b/D1c 动态实证）`);
  const { text: saveWin } = blockUntil(src, 'function saveLedger(', /^\}/);
  assert.ok(saveWin.includes('hcCoreDown'), 'saveLedger 应持久化机器级 hcCoreDown');
  assert.ok(saveWin.includes('"hcCoreDown": '), 'machine 块应以 JSON 字段写出 hcCoreDown 布尔');
});

await check('G4b I-078+I-079（AT4）：server.mjs RESOLVED_RE 含恢复事件 + isRowStillActive 机器级判定（hcCoreDown===true 才活跃 / 旧账本缺字段全员 normal 视为已恢复 / 全员死仅 paused）+ skipWait 严格布尔注入常量', () => {
  const src = readText(SERVER_MJS);
  const warnLine = windowAroundLine(linesOf(src), lineOf(src, 'const WARN_RE = /'), 0);
  assert.ok(warnLine.includes('hc core 不可达'), 'WARN_RE 应含 hc core 不可达');
  const resolvedLine = windowAroundLine(linesOf(src), lineOf(src, 'const RESOLVED_RE = /'), 0);
  assert.ok(resolvedLine.includes('hc core 恢复'), 'RESOLVED_RE 应增 hc core 恢复（消警依据）');
  const { text: alertsWin } = blockUntil(src, 'export async function collectWatchdogAlerts(', /\n}/);
  assert.ok(alertsWin.includes('/hc core 不可达/'), 'isRowStillActive 应机器级判定陈年宕机行');
  assert.ok(alertsWin.includes('machineObj.hcCoreDown === true'), 'hcCoreDown === true 才保持活跃');
  assert.ok(alertsWin.includes("state === 'normal' && membersArr && membersArr.length > 0 && membersArr.every((m) => m?.st === 'normal')"), '旧账本缺字段：state normal 且全员 normal 视为已恢复');
  assert.ok(alertsWin.includes("if (/全员死|项目暂停/.test(row)) return state === 'paused';"), '全员死…项目暂停行仅 paused 态活跃');
  const iSkip = lineOf(src, 'const skipWait = body?.skipWait === true;');
  const skipWin = linesOf(src).slice(iSkip - 1, iSkip + 40).join('\n');
  assert.ok(skipWin.includes("childEnv.ROTATE_FORCE_WAIT_MS = '1000';"), 'skipWait === true 应注入固定常量 1000（绝不透传任意用户输入）');
  assert.ok(skipWin.indexOf('childEnv.ROTATE_FORCE_WAIT_MS') > skipWin.indexOf('body?.skipWait === true'), '注入应在严格布尔判定之后');
  assert.ok(skipWin.includes('已跳过写作等待，立即硬切新会话') && skipWin.includes('写作限时取全局 prepareTimeoutMin'), '返回文案应分态注明立即硬切 / prepareTimeoutMin');
  assert.ok(skipWin.includes('skipWait,'), '响应应回显 skipWait');
});

await check('G4c I-079（AT4）：index.html 强制重生红钮 {force:true,currentEngine} + ROT_PICKER.force = opts?.force === true + skipWait 勾选框（默认开启）+ force 分支提交 mode force 与 skipWait', () => {
  const src = readText(INDEX_HTML);
  assert.ok(/onclick="openRotatePicker\('\$\{escJs\(dir\)\}','\$\{escJs\(m\.role\)\}',\{force:true,currentEngine:'\$\{escJs\(m\.engine\)\}'\}\)"/.test(src), '红钮应调 openRotatePicker(dir, role, {force:true, currentEngine})');
  assert.ok(src.includes('>强制重生…</button>'), '红钮文案应为「强制重生…」');
  assert.ok(src.includes("ROT_PICKER.force = opts?.force === true;"), 'openRotatePicker 应支持 force 模式（严格布尔）');
  assert.ok(src.includes("ROT_PICKER.currentEngine = String(opts?.currentEngine || '');"), 'force 模式应默认预选成员当前引擎');
  assert.ok(src.includes('跳过写作等待立即硬切（原会话故障/卡死时勾选，默认开启）'), '应含 skipWait 勾选框（默认开启）');
  assert.ok(src.includes("ROT_PICKER.skipWait = true;"), '弹窗打开默认跳过写作等待');
  const iPayload = lineOf(src, 'skipWait: ROT_PICKER.skipWait !== false');
  const forceWin = linesOf(src).slice(iPayload - 7, iPayload + 5).join('\n');
  assert.ok(forceWin.includes('if (ROT_PICKER.force) {'), 'skipWait 提交应位于 force 分支内（confirmRotatePicker）');
  assert.ok(forceWin.includes("skipWait: ROT_PICKER.skipWait !== false"), 'force 提交应带 skipWait');
  assert.ok(forceWin.includes("await triggerRotate(dir, role, 'force', payload"), 'force 提交 mode 应为 force');
  assert.ok(src.includes("if (m.lifecycle === 'rotating' || m.lifecycle === 'rotating_blocked') {\n    return forceBtn + btn('cancel', 'ghost', '取消新生');"), 'rotating/rotating_blocked 态红钮应保留强制重生 + 取消新生');
  assert.ok(src.includes("return btn('auto', 'ghost', '按原 Agent 重生') + pickBtn + forceBtn;"), '正常态应保留按原 Agent 重生 + 换 Agent 重生… + 强制重生…');
});

await check('G4d C039（AT4 增补）：server.mjs 中 agentPanel.startManaged() 恰好全部位于 server.listen( 绑定成功回调体内（绝不先于 listen 执行）', () => {
  const src = readText(SERVER_MJS);
  const iListen = src.indexOf('server.listen(');
  assert.ok(iListen >= 0, '应含 server.listen(');
  const cbOpen = src.indexOf('{', iListen);
  assert.ok(cbOpen > iListen, 'listen 调用应带回调函数体');
  const cbBlock = balancedBraceBlock(src, cbOpen);
  const total = countOf(src, 'agentPanel.startManaged()');
  const inside = countOf(cbBlock, 'agentPanel.startManaged()');
  assert.ok(total >= 1, '应存在 agentPanel.startManaged() 调用');
  assert.equal(total, inside, `startManaged 必须全部在 listen 回调体内（总 ${total} / 回调内 ${inside}）——托管 panel 绝不可在端口绑定前触碰 unix socket`);
  assert.ok(src.indexOf('agentPanel.startManaged()') > iListen, 'startManaged 应出现在 server.listen( 行之后');
});

// =====================================================================
console.log('==> [D1] I-078 动态：watchdog.mjs 真 tick 恢复路径（隔离 env + 假 hc + WATCHDOG_NO_SEND）');

const rosterMd = (rows, mode) => [
  `mode: ${mode}`,
  'full_access: true',
  '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
  '|---|---|---|---|---|---|---|---|',
  '| human | — | — | — | — | — | — | 决策者 |',
  ...rows,
  '',
].join('\n');

/** 健康假 hc（mkdtemp 内）：get 回 live+idle 终端、ls 回空表，其余子命令零副作用。 */
const writeFakeHc = (dir, terms) => {
  mkdirSync(dir, { recursive: true });
  const p = join(dir, 'fake-hc.cjs');
  writeFileSync(p, [
    '#!/usr/bin/env node',
    `const TERM = ${JSON.stringify(terms)};`,
    'const args = process.argv.slice(2);',
    'const cmd = args[0] || "";',
    'if (cmd === "get") {',
    '  const t = TERM[args[1]];',
    '  if (t) { console.log(JSON.stringify(t)); process.exit(0); }',
    '  console.error("terminal not found"); process.exit(1);',
    '}',
    'if (cmd === "ls") { console.log(JSON.stringify({ terminals: Object.values(TERM) })); process.exit(0); }',
    'process.exit(0);',
    '',
  ].join('\n'));
  chmodSync(p, 0o755);
  return p;
};

const ledgerMachine = (ledgerPath) => {
  const m = /<!-- machine\n([\s\S]*?)\n-->/.exec(readText(ledgerPath));
  try { return JSON.parse(m?.[1] ?? '{}'); } catch { return {}; }
};
const ledgerEvents = (ledgerPath) => readText(ledgerPath).split('\n').filter((l) => l.startsWith('| 2'));

// 宕机用不存在 HC_BIN；健康 tick 换假 hc（live + idle + 前台 claude --resume）
const fakeHcA = writeFakeHc(join(RUN, 'binA'), {
  't-a1': { address: 't-a1', name: 't-a1', state: 'live', pid: 3000001, foreground: { pid: 3000001, argv: ['claude', '--resume', 'old-id-1'] }, labels: {}, cwd: RUN, agent: 'claude-code', status: { state: 'idle', msg: '' }, status_ms: 1000 },
});
const watchdogTick = (projDir, extraEnv = {}) => spawnSync(process.execPath, [WATCHDOG_MJS, '--tick', '--project-root', projDir], {
  env: { ...isolationEnv(), ...extraEnv },
  encoding: 'utf8',
});

await check('D1a I-078 动态（AT4①宕机侧）：HC_BIN 不可达 tick 记「hc core 不可达」并持久化 machine.hcCoreDown=true', () => {
  const dir = join(RUN, 'projA');
  mkdirSync(join(dir, 'ledger'), { recursive: true });
  mkdirSync(join(dir, 'work', 'runtime'), { recursive: true });
  writeFileSync(join(dir, 'ledger', 'roster.md'), rosterMd(['| agent | claude | t-a1 | old-id-1 | ' + dir + ' | sp1 | 🟢 |  |'], 'S'));
  const ledgerPath = join(dir, 'work', 'runtime', 'watchdog.md');
  const r = watchdogTick(dir, { WATCHDOG_NOW_MS: '1700000000000' });
  assert.equal(r.status, 0, `宕机 tick 应 exit 0（stderr: ${r.stderr?.slice(0, 160)}）`);
  const evs = ledgerEvents(ledgerPath);
  assert.ok(evs.some((l) => l.includes('hc core 不可达')), `应记「hc core 不可达」事件（实得：${evs.join(' ⏎ ')}）`);
  assert.equal(ledgerMachine(ledgerPath).hcCoreDown, true, 'machine.hcCoreDown=true 应已随账本持久化');
});

await check('D1b I-078 动态（AT4②恢复侧）：健康 tick 落「hc core 恢复｜herdr-core 通信恢复正常，告警自动解除」并置 hcCoreDown=false', () => {
  const ledgerPath = join(RUN, 'projA', 'work', 'runtime', 'watchdog.md');
  const r = watchdogTick(join(RUN, 'projA'), { HC_BIN: fakeHcA, WATCHDOG_NOW_MS: '1700000060000' });
  assert.equal(r.status, 0, `健康 tick 应 exit 0（stderr: ${r.stderr?.slice(0, 160)}）`);
  const evs = ledgerEvents(ledgerPath);
  assert.ok(evs[0]?.includes('hc core 恢复') && evs[0]?.includes('herdr-core 通信恢复正常，告警自动解除'), `恢复事件应在新在上首行（实得首行：${evs[0]}）`);
  assert.equal(ledgerMachine(ledgerPath).hcCoreDown, false, 'machine.hcCoreDown=false 应已持久化');
  assert.equal(evs.filter((l) => l.includes('hc core 恢复')).length, 1, '恢复事件应恰一条');
});

await check('D1c I-078 动态（AT4②去重+旧账本）：第二健康 tick 零重复恢复；旧账本（machine 缺字段+陈年宕机行）健康 tick 仍补恢复并回写 hcCoreDown=false', () => {
  const ledgerPath = join(RUN, 'projA', 'work', 'runtime', 'watchdog.md');
  const r2 = watchdogTick(join(RUN, 'projA'), { HC_BIN: fakeHcA, WATCHDOG_NOW_MS: '1700000120000' });
  assert.equal(r2.status, 0, '第二健康 tick 应 exit 0');
  assert.equal(ledgerEvents(ledgerPath).filter((l) => l.includes('hc core 恢复')).length, 1, '连续健康零重复恢复事件');
  const dirL = join(RUN, 'projA-legacy');
  mkdirSync(join(dirL, 'ledger'), { recursive: true });
  mkdirSync(join(dirL, 'work', 'runtime'), { recursive: true });
  writeFileSync(join(dirL, 'ledger', 'roster.md'), rosterMd(['| agent | claude | t-a1 | old-id-1 | ' + dirL + ' | sp1 | 🟢 |  |'], 'S'));
  writeFileSync(join(dirL, 'work', 'runtime', 'watchdog.md'), [
    '# watchdog 账本（程序独占写——agent 勿手编；human 可读）',
    '',
    '> params: suspiciousMin=30 inquiryWindowMin=10 workingTimeoutMin=120 rssWarnMb=2500',
    '',
    'state: normal',
    '',
    '<!-- machine',
    '{"members":{\n    "agent": {"st":"normal","inquiryAt":null,"inquiryStatusMs":null}\n}}',
    '-->',
    '',
    '## 事件（新在上）',
    '| 时间 | 事件 | 明细 |',
    '|---|---|---|---|',
    '| 2026-11-27 08:00 | hc core 不可达 | 本次 tick 全员 hc 通信失败，短路跳过自愈与暂停判定；若持续失败查 herdr-core 安装 |',
    '',
  ].join('\n').replace('|---|---|---|---|', '|---|---|---|'));
  const rl = watchdogTick(dirL, { HC_BIN: fakeHcA, WATCHDOG_NOW_MS: '1700000180000' });
  assert.equal(rl.status, 0, `旧账本健康 tick 应 exit 0（stderr: ${rl.stderr?.slice(0, 160)}）`);
  const legacyLedger = join(dirL, 'work', 'runtime', 'watchdog.md');
  assert.ok(ledgerEvents(legacyLedger)[0]?.includes('hc core 恢复'), '旧账本（无标记字段）健康 tick 仍应补「hc core 恢复」');
  assert.ok(/"hcCoreDown": false/.test(readText(legacyLedger)), '旧账本应补写 hcCoreDown=false');
});

// =====================================================================
console.log('==> [D2] I-078 动态：collectWatchdogAlerts 陈年告警过滤矩阵（driver 子进程动态 import，本进程零 import）');

// collectWatchdogAlerts driver（运行时生成于 mkdtemp 内）：先钉 env 再动态 import server.mjs，
// 调 collectWatchdogAlerts() 并以 ALERTS_JSON: 前缀输出（本测试进程绝不 import repo 模块）
const DRIVER_MJS = join(RUN, 'alerts-driver.mjs');
writeFileSync(DRIVER_MJS, [
  '// collectWatchdogAlerts 隔离 driver（运行时生成于 mkdtemp 内；C039 隔离红线）',
  'process.env.CODINGHUB_NO_LISTEN = \'1\';',
  'process.env.AGENT_PANEL_MANAGED = \'0\';',
  'process.env.CODINGHUB_PANEL_AUTOSTART = \'0\';',
  'const mod = await import(process.argv[2]);',
  'const alerts = await mod.collectWatchdogAlerts();',
  'process.stdout.write("ALERTS_JSON:" + JSON.stringify(alerts));',
  '',
].join('\n'));

const runAlertsDriver = () => {
  const r = spawnSync(process.execPath, [DRIVER_MJS, SERVER_MJS], {
    env: { ...isolationEnv(), WATCHDOG_NO_SEND: undefined },
    encoding: 'utf8',
    timeout: 60_000,
  });
  const marker = r.stdout.indexOf('ALERTS_JSON:');
  assert.ok(marker >= 0, `driver 应输出 ALERTS_JSON（stderr: ${r.stderr?.slice(0, 200)}）`);
  return JSON.parse(r.stdout.slice(marker + 'ALERTS_JSON:'.length));
};

await check('D2a I-078 动态（AT4①）：hcCoreDown=true 陈年宕机行活跃；hcCoreDown=false + 恢复行（或恢复行已被挤出前 8 行）消警', () => {
  const dir = join(RUN, 'projW');
  mkdirSync(join(dir, 'ledger'), { recursive: true });
  mkdirSync(join(dir, 'work', 'status'), { recursive: true });
  writeFileSync(join(dir, 'ledger', 'roster.md'), rosterMd([
    '| supervisor | claude | t_w1 | t_w1-native | — | — | 🟢 |  |',
    '| verifier | claude | t_w2 | t_w2-native | — | — | 🟢 |  |',
  ], 'M'));
  // 仅登记被测项目（registry 于本进程 env 钉死指向 mkdtemp）
  writeFileSync(process.env.CODINGHUB_PROJECTS_FILE, JSON.stringify({ version: 3, projects: [{ dir, mode: 'M', time: '2026-11-28T00:00:00Z' }] }));
  const wd = join(dir, 'work', 'status', 'watchdog.md');
  const staleRow = '| 2026-11-28 09:00 | hc core 不可达 | 本次 tick 全员 hc 通信失败，短路跳过自愈与暂停判定；若持续失败查 herdr-core 安装 |';
  writeFileSync(wd, [
    'state: normal',
    '<!-- machine {"hcCoreDown": true, "members":{"supervisor":{"st":"normal"},"verifier":{"st":"normal"}}} -->',
    staleRow,
    '',
  ].join('\n'));
  const n1 = runAlertsDriver().filter((a) => a.dir === dir).length;
  assert.equal(n1, 1, 'hcCoreDown=true 时陈年宕机行应保持活跃（恰 1 告警）');
  writeFileSync(wd, [
    'state: normal',
    '<!-- machine {"hcCoreDown": false, "members":{"supervisor":{"st":"normal"},"verifier":{"st":"normal"}}} -->',
    '| 2026-11-28 09:05 | hc core 恢复 | herdr-core 通信恢复正常，告警自动解除 |',
    staleRow,
    '',
  ].join('\n'));
  const n2 = runAlertsDriver().filter((a) => a.dir === dir).length;
  assert.equal(n2, 0, `hcCoreDown=false + 恢复行在顶应消警（实得 ${n2}）`);
  writeFileSync(wd, [
    'state: normal',
    '<!-- machine {"hcCoreDown": false, "members":{"supervisor":{"st":"normal"},"verifier":{"st":"normal"}}} -->',
    '| 2026-11-28 09:05 | supervisor .inbox 遗留队列补发 | 投递 1 封 |',
    staleRow,
    '',
  ].join('\n'));
  const n2b = runAlertsDriver().filter((a) => a.dir === dir).length;
  assert.equal(n2b, 0, `仅陈年行（恢复行不在前 8 行场景同构）也应按机器标记过滤（实得 ${n2b}）`);
});

await check('D2b I-078 动态（AT4①旧账本）：machine 缺 hcCoreDown 字段 + state normal + 全员 st normal → 过滤；成员 st=down → 保持活跃', () => {
  const dir = join(RUN, 'projW');
  const wd = join(dir, 'work', 'status', 'watchdog.md');
  const staleRow = '| 2026-11-28 09:00 | hc core 不可达 | 陈年行 |';
  writeFileSync(wd, [
    'state: normal',
    '<!-- machine {"members":{"supervisor":{"st":"normal"},"verifier":{"st":"normal"}}} -->',
    '| 2026-11-28 09:05 | supervisor .inbox 遗留队列补发 | 投递 1 封 |',
    staleRow,
    '',
  ].join('\n'));
  const n3 = runAlertsDriver().filter((a) => a.dir === dir).length;
  assert.equal(n3, 0, `旧账本缺字段 + 全员 normal 应视为已恢复过滤（实得 ${n3}）`);
  writeFileSync(wd, [
    'state: normal',
    '<!-- machine {"members":{"supervisor":{"st":"down"},"verifier":{"st":"normal"}}} -->',
    staleRow,
    '',
  ].join('\n'));
  const n3b = runAlertsDriver().filter((a) => a.dir === dir).length;
  assert.equal(n3b, 1, `旧账本缺字段但成员 st=down 应保持活跃（实得 ${n3b}）`);
});

await check('D2c I-078 动态（AT4①暂停行+成员级零回归）：全员死…项目暂停仅 paused 活跃、恢复后过滤；成员级 rotating_blocked 判定零回归', () => {
  const dir = join(RUN, 'projW');
  const wd = join(dir, 'work', 'status', 'watchdog.md');
  const allDeadRow = '| 2026-11-28 09:00 | 全员死且自愈全败→项目暂停 | 停测停报，恰此一次。人工排查：hc 状态/映射表/磁盘。 |';
  writeFileSync(wd, ['state: paused', '<!-- machine {"members":{}} -->', allDeadRow, ''].join('\n'));
  const n4 = runAlertsDriver().filter((a) => a.dir === dir).length;
  assert.equal(n4, 1, `paused 态全员死行应活跃（实得 ${n4}）`);
  writeFileSync(wd, [
    'state: normal',
    '<!-- machine {"members":{"supervisor":{"st":"normal"},"verifier":{"st":"normal"}}} -->',
    '| 2026-11-28 09:05 | 成员复活→恢复监控 | 自愈 1 席 |',
    allDeadRow,
    '',
  ].join('\n'));
  const n5 = runAlertsDriver().filter((a) => a.dir === dir).length;
  assert.equal(n5, 0, `非 paused 态全员死行应被过滤（实得 ${n5}）`);
  writeFileSync(wd, [
    'state: running',
    '<!-- machine {"members":{"supervisor":{"rotateBlocked":true},"verifier":{"rotateBlocked":true}}} -->',
    '| 2026-11-25 10:00:00 | supervisor 会话新生阻塞（rotating_blocked） | blocked｜preparing 超 3min |',
    '',
  ].join('\n'));
  const n6 = runAlertsDriver().filter((a) => a.dir === dir).length;
  assert.equal(n6, 1, `成员级 blocked 行 + rotateBlocked=true 应保持活跃（零回归，实得 ${n6}）`);
  writeFileSync(wd, [
    'state: running',
    '<!-- machine {"members":{"supervisor":{"rotateBlocked":false},"verifier":{"rotateBlocked":false}}} -->',
    '| 2026-11-25 10:05:00 | supervisor 会话新生阻塞告警解除 | lifecycle 标签已清，恢复正常监控 |',
    '| 2026-11-25 10:00:00 | supervisor 会话新生阻塞（rotating_blocked） | blocked｜preparing 超 3min |',
    '',
  ].join('\n'));
  const n7 = runAlertsDriver().filter((a) => a.dir === dir).length;
  assert.equal(n7, 0, `成员级 blocked 行 + rotateBlocked=false 应自动解除（零回归，实得 ${n7}）`);
});

// =====================================================================
console.log('==> [D3] I-079 动态：/api/rotate/trigger force skipWait 透传链（隔离 server 随机端口 + 假 rotate.mjs 读回 env）');

import http from 'node:http';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

await check('D3a-c I-079 动态（AT4③）：force 无 skipWait 零注入 + skipWait:true 注入恒等 "1000" + skipWait:"true"（字符串）严格布尔零注入；收尾 server 退出零残留', async () => {
  const srvRoot = join(RUN, 'srv');
  const projR = join(srvRoot, 'proj');
  mkdirSync(join(projR, 'ledger'), { recursive: true });
  mkdirSync(join(projR, 'work', 'status'), { recursive: true });
  mkdirSync(join(projR, 'scripts'), { recursive: true });
  writeFileSync(join(projR, 'ledger', 'roster.md'), rosterMd([
    '| leader | claude | t_r1 | t_r1-native | — | — | 🟢 |  |',
    '| supervisor | claude | t_r2 | t_r2-native | — | — | 🟢 |  |',
    '| verifier | claude | t_r3 | t_r3-native | — | — | 🟢 |  |',
  ], 'M'));
  const FAKE_ROTATE_LOG = join(srvRoot, 'fake-rotate.log');
  // 项目自有假 rotate.mjs（force 分支 detached 拉起）：记录 argv 与 ROTATE_FORCE_WAIT_MS 即退
  writeFileSync(join(projR, 'scripts', 'rotate.mjs'), [
    '// 伪造项目本地 rotate.mjs（053-S5 动态隔离验证专用，位于 mkdtemp 内）：记录 argv 与 force 等待 env 即退',
    "import { appendFileSync } from 'node:fs';",
    `appendFileSync(${JSON.stringify(FAKE_ROTATE_LOG)}, JSON.stringify({ argv: process.argv.slice(2), waitMs: process.env.ROTATE_FORCE_WAIT_MS ?? null }) + "\\n");`,
    '',
  ].join('\n'));
  const fakeHcR = writeFakeHc(srvRoot, {
    t_r1: { address: 't_r1', name: 't_r1', state: 'live', pid: 3000002, foreground: { pid: 3000002, argv: ['claude', '--resume', 't_r1-native'] }, labels: {}, cwd: projR, agent: 'claude-code', status: { state: 'idle', msg: '' }, status_ms: 1000 },
    t_r2: { address: 't_r2', name: 't_r2', state: 'live', pid: 3000003, foreground: { pid: 3000003, argv: ['claude', '--resume', 't_r2-native'] }, labels: {}, cwd: projR, agent: 'claude-code', status: { state: 'idle', msg: '' }, status_ms: 1000 },
    t_r3: { address: 't_r3', name: 't_r3', state: 'live', pid: 3000004, foreground: { pid: 3000004, argv: ['claude', '--resume', 't_r3-native'] }, labels: {}, cwd: projR, agent: 'claude-code', status: { state: 'idle', msg: '' }, status_ms: 1000 },
  });
  const srvRegistry = join(srvRoot, 'projects.json');
  writeFileSync(srvRegistry, JSON.stringify({ version: 3, projects: [{ dir: projR, mode: 'M', time: '2026-11-28T00:00:00Z' }] }));
  const driveToken = 's053-s5-drive-token-0123456789abcdef';
  const devicesFile = join(srvRoot, 'devices.json');
  writeFileSync(devicesFile, JSON.stringify({
    version: 1,
    devices: [
      { id: 'dev-s5-1', label: 'S5 Drive', role: 'drive', source: 'codinghub', token_hash: (await import('node:crypto')).createHash('sha256').update(driveToken).digest('hex'), created_at: '2026-11-28T00:00:00Z' },
    ],
    revoked: {},
  }));
  writeFileSync(join(srvRoot, 'ovis-env'), '');
  writeFileSync(join(srvRoot, 'ovis-devices.json'), JSON.stringify({ devices: [] }));
  // 随机空闲端口（绝不为 7320）
  const port = await new Promise((res) => {
    const s = net.createServer();
    s.listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => res(p)); });
  });
  // 唯一监听例外：skipWait 需真实 HTTP——去掉 CODINGHUB_NO_LISTEN，其余隔离 env 全保留
  // （startManaged 被 AGENT_PANEL_MANAGED='0' + CODINGHUB_PANEL_AUTOSTART='0' 短路，
  //  且 AGENT_PANEL_UNIX_SOCKET 钉在 mkdtemp 内，绝不触碰 /run/user/** 现网 socket）
  const serverEnv = { ...isolationEnv(), HC_BIN: fakeHcR, CODINGHUB_PROJECTS_FILE: srvRegistry, CODINGHUB_DEVICES_FILE: devicesFile, OVIS_URL: 'http://127.0.0.1:1', OVIS_ENV_FILE: join(srvRoot, 'ovis-env'), OVIS_DEVICES_FILE: join(srvRoot, 'ovis-devices.json'), INITIALIZER_PORT: String(port), INITIALIZER_ALLOWED_ROOTS: srvRoot, CODINGHUB_WATCHDOG_INTERVAL_MS: '3600000' };
  delete serverEnv.CODINGHUB_NO_LISTEN;
  assert.notEqual(String(port), '7320', '随机端口绝不为 7320');
  const serverProc = spawn(process.execPath, [SERVER_MJS], { cwd: srvRoot, env: serverEnv, stdio: ['ignore', 'pipe', 'pipe'] });
  let srvErr = '';
  serverProc.stderr.on('data', (c) => { srvErr += c.toString(); });
  const exited = new Promise((res) => serverProc.on('exit', (code, sig) => res({ code, sig })));
  try {
    const httpReq = (path, extra = {}) => new Promise((res, rej) => {
      const req = http.request({ host: '127.0.0.1', port, path, method: extra.method || 'GET', headers: extra.headers || {} }, (r) => {
        let b = ''; r.on('data', (c) => { b += c; }); r.on('end', () => res({ status: r.statusCode, body: b }));
      });
      req.on('error', rej);
      if (extra.body) req.write(extra.body);
      req.end();
    });
    let up = false;
    for (let i = 0; i < 60 && !up; i++) {
      await sleep(200);
      try { const r = await httpReq('/_init/api/rotate/settings'); if (r.status >= 200) up = true; } catch { /* 未就绪 */ }
    }
    assert.ok(up, `隔离 server 应就绪（随机端口 ${port}；stderr: ${srvErr.slice(0, 200)}）`);
    await sleep(1500); // 等启动期在册项目 watchdog tick 收尾（HC_BIN=假 hc，零真实投递）
    const hdrs = {
      Host: `127.0.0.1:${port}`,
      Origin: `http://127.0.0.1:${port}`,
      'Sec-Fetch-Site': 'same-origin',
      'Content-Type': 'application/json',
      Cookie: `ch_device=${driveToken}`,
    };
    const post = (body) => httpReq('/_init/api/rotate/trigger', { method: 'POST', headers: hdrs, body: JSON.stringify(body) });
    const waitForRotateLog = async (needle) => {
      for (let i = 0; i < 40; i++) {
        await sleep(150);
        try {
          if (!existsSync(FAKE_ROTATE_LOG)) continue;
          const hit = readText(FAKE_ROTATE_LOG).trim().split('\n').find((l) => l.includes(needle));
          if (hit) return JSON.parse(hit);
        } catch { /* 重试 */ }
      }
      return null;
    };
    // ① force 无 skipWait：零注入 + 文案取 prepareTimeoutMin
    const r1 = await post({ dir: projR, role: 'leader', mode: 'force' });
    const j1 = JSON.parse(r1.body);
    assert.equal(r1.status, 200, `force 无 skipWait 应 200（${r1.body.slice(0, 160)}）`);
    assert.equal(j1.started, true, 'force 应立即返回 started');
    assert.equal(j1.skipWait, false, '无 skipWait 应回显 false');
    assert.ok(j1.message.includes('prepareTimeoutMin') && !j1.message.includes('立即硬切'), `无 skipWait 文案应取 prepareTimeoutMin（${j1.message}）`);
    const c1 = await waitForRotateLog('"leader"');
    assert.ok(c1 && c1.argv.includes('--force') && c1.waitMs === null, `无 skipWait 子进程 env 应零注入 ROTATE_FORCE_WAIT_MS（${JSON.stringify(c1)}）`);
    // ② force + skipWait:true：注入恒等常量 '1000' + 文案立即硬切
    const r2 = await post({ dir: projR, role: 'supervisor', mode: 'force', skipWait: true });
    const j2 = JSON.parse(r2.body);
    assert.equal(r2.status, 200, `force skipWait:true 应 200（${r2.body.slice(0, 160)}）`);
    assert.equal(j2.skipWait, true, 'skipWait:true 应回显 true');
    assert.ok(j2.message.includes('立即硬切'), `文案应注明立即硬切（${j2.message}）`);
    const c2 = await waitForRotateLog('"supervisor"');
    assert.ok(c2 && c2.argv.includes('--force') && c2.waitMs === '1000', `skipWait:true 子进程 env ROTATE_FORCE_WAIT_MS 应恒等 "1000"（${JSON.stringify(c2)}）`);
    // ③ skipWait:'true'（字符串）：严格布尔 → 零注入
    const r3 = await post({ dir: projR, role: 'verifier', mode: 'force', skipWait: 'true' });
    const j3 = JSON.parse(r3.body);
    assert.equal(r3.status, 200, `字符串 skipWait 应 200（${r3.body.slice(0, 160)}）`);
    assert.equal(j3.skipWait, false, '字符串 "true" 应视同未提供（严格布尔白名单）');
    const c3 = await waitForRotateLog('"verifier"');
    assert.ok(c3 && c3.waitMs === null, `字符串 skipWait 子进程 env 应零注入（${JSON.stringify(c3)}）`);
  } finally {
    serverProc.kill('SIGKILL');
    const exit = await Promise.race([exited, sleep(5000).then(() => null)]);
    assert.ok(exit, 'server 子进程应在清理等待窗内退出（零残留）');
  }
});

await check('D3d 动态收尾：/proc 扫描零残留子进程（cmdline 含隔离目录路径者应为空）', () => {
  const strays = [];
  const procDir = readdirSync('/proc'); // 不吞 ReferenceError/系统错误：漏导或 /proc 异常必须真红
  assert.ok(procDir.length > 0, '/proc 应真实扫描到非空条目');
  for (const entry of procDir) {
    if (!/^\d+$/.test(entry) || Number(entry) === process.pid) continue;
    let cmd;
    try {
      cmd = readFileSync(join('/proc', entry, 'cmdline'), 'utf8');
    } catch (err) {
      if (err && ['ENOENT', 'ESRCH', 'EACCES'].includes(err.code)) continue; // 仅忽略短生命周期进程消失/权限错误
      throw err;
    }
    if (cmd.includes(RUN)) strays.push({ pid: entry, cmd: cmd.replace(/\0/g, ' ').slice(0, 120) });
  }
  assert.equal(strays.length, 0, `不应残留引用隔离目录的子进程（${JSON.stringify(strays)}）`);
});

// =====================================================================
console.log('==> [G5] 隐私红线自检（needle 运行时拼接）');

await check('G5 隐私红线（AT5）：git diff 新增行（排除 *.snap）+ 未跟踪新文件全文 + 本测试源码 零绝对家目录硬编码', () => {
  const needle = `/home/${'alex'}`; // 运行时拼 needle，避免本文件自身字面出现该绝对路径
  const diff = spawnSync('git', ['-C', REPO_ROOT, 'diff', '--unified=0'], { encoding: 'utf8' });
  assert.equal(diff.status, 0, `git diff 应 exit 0（stderr: ${diff.stderr?.slice(0, 120)}）`);
  let addedLines = 0;
  let currentFile = '';
  let skippedSnap = false;
  for (const line of diff.stdout.split('\n')) {
    const h = /^\+\+\+ b\/(.+)$/.exec(line);
    if (h) { currentFile = h[1]; continue; }
    if (currentFile.endsWith('.snap')) { skippedSnap = true; continue; }
    if (line.startsWith('+') && !line.startsWith('+++')) {
      addedLines += 1;
      assert.ok(!line.includes(needle), `git diff 新增行含隐私硬编码（${currentFile}）：${line.slice(0, 120)}`);
    }
  }
  const untracked = spawnSync('git', ['-C', REPO_ROOT, 'ls-files', '--others', '--exclude-standard'], { encoding: 'utf8' });
  assert.equal(untracked.status, 0, 'git ls-files --others 应 exit 0');
  const untrackedFiles = untracked.stdout.split('\n').filter(Boolean);
  for (const f of untrackedFiles) {
    const content = readFileSync(join(REPO_ROOT, f), 'utf8');
    assert.ok(!content.includes(needle), `未跟踪新文件 ${f} 含隐私硬编码`);
  }
  const self = readFileSync(fileURLToPath(import.meta.url), 'utf8');
  assert.ok(!self.includes(needle), '本测试源码零绝对家目录硬编码（needle 运行时拼接）');
  console.log(`  · G5 扫描范围：diff 新增 ${addedLines} 行${skippedSnap ? '（含 *.snap 跳过）' : ''} + 未跟踪 ${untrackedFiles.length} 文件（含本测试）`);
});

// =====================================================================
console.log('==> [X1] 非契约补充：049/052 静态锚点零回归');

await check('X1a 049 锚点零回归：agents.ts MAX_GLOBAL_ENABLED_MODELS=10 / AGENT_ORDER 零 zcode / opencode supportsApiPreset:false', () => {
  const src = readText(AGENTS_TS);
  assert.ok(/export const MAX_GLOBAL_ENABLED_MODELS = 10;/.test(src), 'MAX_GLOBAL_ENABLED_MODELS 应为 10（049 锚点）');
  const { text: orderBlock } = blockUntil(src, 'export const AGENT_ORDER: AgentKind[] = [', /^\];/);
  assert.ok(!orderBlock.includes("'zcode'"), 'AGENT_ORDER 零 zcode（049 锚点）');
  for (const must of ["'pi'", "'omp'", "'opencode'"]) {
    assert.ok(orderBlock.includes(must), `AGENT_ORDER 应仍含 ${must}`);
  }
  const lines = linesOf(src);
  const start = lineOf(src, '  opencode: {', 'AGENTS.opencode 块起点');
  let end = lines.length;
  for (let i = start; i < lines.length; i++) {
    if (/^  [a-z]+: \{/.test(lines[i]) || /^\};/.test(lines[i])) { end = i; break; }
  }
  const block = lines.slice(start - 1, end).join('\n');
  assert.ok(block.includes('supportsApiPreset: false'), 'opencode 块应保持 supportsApiPreset: false（049 锚点）');
  assert.ok(!block.includes('supportsApiPreset: true'), 'opencode 块零 true 残留');
});

await check('X1b 052 锚点零回归：pi 源（Rust 扩展名运行时拼接）C038 R1a 门控与 remove("enabledModels") + profiles 源 Some(Vec::new()) + 两页常驻卡/厂商横幅在位', () => {
  const { text: applyWin } = blockUntil(readText(PI_RS), 'pub fn apply_runtime_settings_to_settings_path(', /^\}/);
  assert.ok(applyWin.includes('if !ctx.is_third_party_api && ctx.provider_id.is_none() {'), 'C038 R1a 门控逐字保留（052 锚点）');
  assert.ok(applyWin.includes('remove("enabledModels")'), '空列表移除 enabledModels 锚点保留');
  const { text: globalWin } = blockUntil(readText(PROFILES_RS), 'pub async fn update_global_runtime_settings(', /^\}/);
  assert.ok(globalWin.includes('Some(Vec::new())'), '全局 enabledModels 归一化 Some(Vec::new()) 保留（052 锚点）');
  for (const [label, path] of [['ProfilesPage', PROFILES_PAGE_TSX], ['OverviewPage', OVERVIEW_PAGE_TSX]]) {
    const src = readText(path);
    assert.ok(src.includes('<PiGlobalRuntimeCard'), `${label} 常驻卡在位（052 锚点）`);
    assert.ok(src.includes('<ApiVendorBanner profile={profile}'), `${label} 厂商横幅在位（052 锚点）`);
  }
});

// ---------------- 收尾：mkdtemp 清理 + 汇总横幅（先证零残留进程再清理） ----------------

const total = passed + failures.length;
let cleaned = false;
try {
  rmSync(RUN, { recursive: true, force: true });
  cleaned = !existsSync(RUN);
} catch {
  console.log(`（提示：隔离目录清理失败，保留现场：${RUN}）`);
}
console.log('');
console.log(`SUMMARY passed=${passed} failed=${failures.length} total=${total}`);
if (failures.length > 0) {
  console.log(`STAGE_053_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  process.exit(1);
}
console.log(`✓ STAGE_053_TESTS_ALL_GREEN：共 ${total} 项全部通过（动态用例隔离 env 五项钉死于 mkdtemp；零残留子进程；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}：${RUN}${cleaned ? '（已删除）' : ''}）`);
