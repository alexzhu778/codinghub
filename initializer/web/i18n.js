// CodingHub 全局中英双语引擎（阶段 069 · S1 / T242）。
// 供 portal.html（经 /_portal/i18n.js）与 index.html（经 /_init/i18n.js）共用：
//   - 统一语言真源：localStorage['codinghub:lang']（'zh' | 'en'；未设时按 navigator.language 判定）
//   - t(zhText, vars)：中文态插值返回原串；英文态查 EN_DICT 后插值（{var} 占位符）
//   - syncOvisLanguage(lang, frameWin)：零侵入联动 Ovis 原生语言（安全合并 localStorage['ovis:settings']，
//     只写 language 字段保留其余全部设置键，并向 frameWin 派发 StorageEvent 触发 Ovis 原生 storage 监听）
//   - applyDomI18n(root, lang)：按 data-i18n / data-i18n-placeholder / data-i18n-title 切换静态文案，
//     首次记录原中文至 data-i18n-zh（属性文案记至 data-i18n-zh-placeholder / data-i18n-zh-title），
//     仅替换直属文本节点，绝不破坏节点内子元素（图标/徽章 <span> 等）
//   - swapTextIn(root)：英文态对动态渲染内容做「全文精确匹配」文本替换（仅供测试锚点强制保留中文
//     原字的少量按钮，如「强制重生…」；重渲染即还原中文，再由本函数按当前语言替换）
// 红线：本文件严禁任何 setInterval 定时器调用（前端零新增轮询）。
(function (global) {
  'use strict';

  const STORAGE_KEY = 'codinghub:lang';
  const OVIS_SETTINGS_KEY = 'ovis:settings';

  // 英文词典：键 = 中文原串（即 zh 态原文），值 = 英文译文。
  // 覆盖 portal.html 与 index.html 的全部静态文本、placeholder、title、动态状态与弹窗文案；
  // 品牌词与术语（CodingHub / Ovis / herdr / GitHub / PAT / Device Flow / SSH / PTY / scrypt / hc）不译。
  const EN_DICT = {
    // ===== portal.html：顶栏 =====
    'CodingHub · 统一 AI 工作台': 'CodingHub · Unified AI Workbench',
    'Ovis 面板': 'Ovis Panel',
    '项目配置面板': 'Project Panel',
    'Agent 面板': 'Agent Panel',
    'CodingHub 面板选择': 'CodingHub Panels',
    '项目': 'Project',
    '点击打开项目配置面板查看会话新生详情': 'Click to open the Project Panel for session-rotate details',
    '⚡ 立即插话': '⚡ Steer',
    '向当前选中的终端发送插话快捷键（agy→Alt+M / codex→Esc），绕过浏览器快捷键拦截': 'Send the steer shortcut to the selected terminal (agy→Alt+M / codex→Esc), bypassing browser shortcut blocking',
    '检测中': 'Detecting…',
    '未选中': 'None selected',
    '透传常用 TUI 快捷键到当前终端': 'Pass common TUI shortcuts through to the current terminal',
    'agy 插话': 'agy steer',
    '中断 / codex 插话': 'Interrupt / codex steer',
    '终止当前操作': 'Abort current operation',
    '展开工具详情': 'Expand tool details',
    '切换模式': 'Switch mode',
    '清空输入行': 'Clear input line',
    '账号密码、10 分钟一次性配对 Token 与白名单设备管理': 'Admin password, 10-minute one-time pairing tokens, and allow-list device management',
    '安全与配对': 'Security & Pairing',
    '安全': 'Sec',
    '↻ 刷新': '↻ Refresh',
    '刷新当前标签页': 'Reload the current tab',
    'Ovis 工作台': 'Ovis Workbench',

    // ===== portal.html：登录门（两步认证 + 首次免 SSH 引导） =====
    '🔒 门户设备认证': '🔒 Portal Device Authentication',
    '步骤 1 / 2': 'Step 1 / 2',
    '步骤 {step} / 2': 'Step {step} / 2',
    '首次登录': 'First sign-in',
    '当前设备尚未加入永久白名单。完成「账号密码 + 一次性 Token」两步校验后，本设备将自动写入白名单并永久生效，后续访问免密免 Token。': 'This device is not on the permanent allow-list yet. After the two-step "password + one-time token" verification, this device is written into the allow-list permanently — later visits need neither password nor token.',
    '全新安装首次登录免配对码：输入默认账号 admin 与初始密码 111111 即可直接加入永久白名单（后续新设备须经已授权设备在顶栏「🔐 安全与配对」或宿主机 SSH 生成一次性配对码）。': 'First sign-in on a fresh install needs no pairing code: use the default admin account and initial password 111111 to join the permanent allow-list directly (new devices afterwards need a one-time pairing code generated on an authorized device via the top-bar "🔐 Security & Pairing" or via SSH on the host).',
    '全新安装首次登录：输入默认账号 admin 与初始密码 111111 后，必须先设置新的管理密码，再免配对码加入永久白名单；若管理员已通过 SSH 预先改密，则可直接一步加入。后续新设备须经已授权设备在顶栏「🔐 安全与配对」或宿主机 SSH 生成一次性配对码。': 'First sign-in on a fresh install: after entering the default admin account and initial password 111111 you must set a new admin password before this device joins the permanent allow-list without a pairing code. If the admin already changed the password over SSH, the one-step path stays available. New devices afterwards need a one-time pairing code generated on an authorized device via the top-bar "🔐 Security & Pairing" or via SSH on the host.',
    '首次登录 · 强制改密': 'First sign-in · forced password change',
    '全新安装首次登录必须先修改管理密码：保存成功后本设备免配对码加入永久白名单，初始密码 111111 将永久失效。': 'First sign-in on a fresh install requires changing the admin password first: after saving, this device joins the permanent allow-list without a pairing code and the initial password 111111 stops working forever.',
    '新管理密码（6–128 位，不能为 111111）': 'New admin password (6–128 characters, not 111111)',
    '请输入新的管理密码（6–128 位，不能为 111111）': 'Enter the new admin password (6–128 characters, not 111111)',
    '确认新管理密码': 'Confirm new admin password',
    '再次输入新的管理密码': 'Enter the new admin password again',
    '保存新密码并加入永久白名单': 'Save new password and join the permanent allow-list',
    '新密码长度需在 6 到 128 位之间': 'The new password must be between 6 and 128 characters',
    '新密码不能仍为默认初始密码（111111），请设置新的管理密码': 'The new password cannot stay at the default initial password (111111); set a different admin password',
    '两次输入的新密码不一致': 'The two new passwords do not match',
    '保存新密码失败': 'Failed to save the new password',
    '登录并直接加入白名单': 'Sign in and join the allow-list',
    '下一步：输入一次性 Token': 'Next: enter one-time token',
    '管理员账号': 'Admin username',
    '管理密码': 'Admin password',
    '请输入管理密码（新安装初始为 111111）': 'Enter the admin password (fresh installs start with 111111)',
    '一次性配对 Token（10 分钟有效，使用一次后自动销毁并关闭通道）': 'One-time pairing token (valid 10 minutes; auto-destroyed and the channel closed after a single use)',
    '设备名称（可选，便于白名单管理识别）': 'Device name (optional, helps identify the device in allow-list management)',
    '例如：办公室 Chrome / iPad': 'e.g. Office Chrome / iPad',
    '验证并加入永久白名单': 'Verify and join the permanent allow-list',
    '返回上一步': 'Back to previous step',
    '已有白名单设备可直接在顶栏「🔐 安全与配对」点击「生成 10 分钟一次性 Token」；首次无白名单设备时请 SSH 登录宿主机运行：': 'Existing allow-listed devices can click "Generate 10-minute one-time token" in the top-bar "🔐 Security & Pairing"; for the very first device, SSH into the host and run: ',
    '，复制粘贴到上方。': ' then copy-paste it above.',
    '✓ 配对窗口已开启（剩余约 {min} 分钟），请粘贴一次性 Token 完成白名单录入。': '✓ Pairing window is open (about {min} minutes left). Paste the one-time token to finish allow-list enrollment.',
    '⏸ 当前白名单配对通道处于关闭状态。请先在 SSH 执行 codinghub-auth token（或在已信任设备网页点击「生成一次性 Token」）后再提交。': '⏸ The allow-list pairing channel is currently closed. Run codinghub-auth token over SSH first (or click "Generate one-time token" on a trusted device\'s web page) before submitting.',

    // ===== portal.html：安全与配对弹窗 =====
    '🔐 安全与白名单配对管理': '🔐 Security & Allow-list Pairing',
    '⚠ 当前仍在使用新安装初始默认密码（111111），建议立即在下方修改为个人管理密码（改密仅存本机 ~/.config/codinghub/auth.json，绝不随发布产物外泄）。': '⚠ The fresh-install default password (111111) is still in use. Change it to your own admin password below right away (stored only in local ~/.config/codinghub/auth.json and never shipped with releases).',
    '1. 新设备一次性 Token（10 分钟有效 · 用完即关闭）': '1. One-time token for new devices (valid 10 minutes · closes after one use)',
    '当前通道状态：': 'Channel status: ',
    '已关闭': 'Closed',
    '开启中（限 1 次）': 'Open (single use)',
    '剩余 {time}': '{time} left',
    '生成 10 分钟一次性 Token': 'Generate 10-minute one-time token',
    '立即关闭通道': 'Close channel now',
    '用于 Ovis 手机 App 专属配对；CodingHub 与 Ovis 两份名单各自独立': 'For pairing the Ovis mobile app only; the CodingHub and Ovis allow-lists stay independent',
    '📱 Ovis 手机配对码': '📱 Ovis mobile pairing code',
    '2. 修改管理密码（scrypt 非明文哈希）': '2. Change admin password (scrypt hashed, never plaintext)',
    '当前密码': 'Current password',
    '新密码（至少 6 位）': 'New password (min 6 characters)',
    '确认新密码': 'Confirm new password',
    '保存新密码': 'Save new password',
    '3. 永久白名单设备（CodingHub 与 Ovis 两份名单各自独立）': '3. Permanent allow-list devices (CodingHub and Ovis lists stay independent)',
    '加载中…': 'Loading…',
    '暂无已登记设备。': 'No registered devices yet.',
    '撤销': 'Revoke',
    '生成中…': 'Generating…',
    '✓ 已生成 10 分钟一次性配对 Token。新设备通过账号密码后粘贴此 Token 即可永久入白名单，用完立即自动销毁并关闭通道。': '✓ 10-minute one-time pairing token generated. After the password step the new device pastes this token to join the allow-list permanently; it is destroyed and the channel closed right after use.',
    '✓ 配对通道已手动关闭，未使用的 Token 已销毁。': '✓ Pairing channel closed manually; unused tokens destroyed.',
    '正在向 Ovis 请求手机配对码…': 'Requesting a mobile pairing code from Ovis…',
    '生成失败': 'generation failed',
    'Ovis 10 分钟一次性手机配对码，配对后仅写入 Ovis 原生名单；CodingHub 与 Ovis 两份名单各自独立。': 'Ovis one-time mobile pairing code, valid 10 minutes; it only writes into the native Ovis list — the CodingHub and Ovis allow-lists stay independent.',
    '✗ 两次输入的新密码不一致': '✗ The two new passwords do not match',
    '✓ 密码已更新（非明文 scrypt 哈希落盘）': '✓ Password updated (persisted as a non-plaintext scrypt hash)',

    // ===== portal.html：插话/快捷键 toast 与告警条 =====
    '⚠ 未检测到当前选中的 Ovis 终端，请先点击目标会话': '⚠ No selected Ovis terminal detected — click the target session first',
    '发送失败': 'send failed',
    '✗ [{pane}] {err}': '✗ [{pane}] {err}',
    '无需发送快捷键': 'no shortcut needed',
    'ℹ [{pane}] {msg}': 'ℹ [{pane}] {msg}',
    '✓ 已向 {pane} 发送 {key}': '✓ Sent {key} to {pane}',
    '✗ 发送失败：{msg}': '✗ Send failed: {msg}',
    '⚠ 看门狗告警 [{head}] {body}': '⚠ Watchdog alert [{head}] {body}',
    '已暂停': 'Paused',

    // ===== portal.html：会话新生徽标 / 大号悬浮牌 / 锁屏遮罩 =====
    '⚠ 当前会话新生阻塞（{role}）': '⚠ Session rotate blocked on the current terminal ({role})',
    '🔄 当前会话新生中（{role} · {phase}）': '🔄 Session rotating on the current terminal ({role} · {phase})',
    '🔄 {count} 个会话新生中（{target}）': '🔄 {count} sessions rotating ({target})',
    '当前会话重生已阻塞，请前往项目配置面板介入处理': 'Rotation of the current session is blocked — open the Project Panel to intervene',
    '当前会话正在重生中，请等待完成后进行其他操作': 'The current session is rotating — wait for it to finish before doing anything else',
    '当前会话正在重生中': 'This session is rotating',
    '当前会话已锁定': 'This session is locked',
    '已锁定本会话界面（禁输入），完成后自动恢复（终端未发草稿将在解锁后自动还回输入框）。已将终端未发草稿暂存至聊天输入框': 'This session\'s UI is locked (input disabled) and resumes automatically when done (unsent terminal drafts return to the input box after unlock). Unsent terminal drafts were stashed into the chat composer',
    '已锁定本会话界面（禁输入），完成后自动恢复（终端未发草稿将在解锁后自动还回输入框）': 'This session\'s UI is locked (input disabled) and resumes automatically when done (unsent terminal drafts return to the input box after unlock)',
    '可随时点击左侧栏切换到其他会话继续工作': 'Switch to another session from the left sidebar at any time to keep working',

    // ===== portal.html：邮局投递兜底界面（079 S6：preview 倒计时 / 锁定遮罩 / manual_clear 横幅 / 复制卡片） =====
    '信件投递中': 'Delivering mail',
    '邮局正在向本会话投递信件，期间输入暂停，完成后自动解锁并还回原稿': 'The mail office is delivering a letter to this session — input is paused and it unlocks automatically (with the original draft restored) when done',
    '投递为自动过程，无需任何操作；可点击左侧栏切换到其他会话': 'Delivery is automatic — no action needed; switch to another session from the left sidebar',
    '✉ {sec}s 后投递信件': '✉ Delivering in {sec}s',
    '请手动清空输入框后点【投递信件】': 'Please clear the terminal input box manually, then click "Deliver Mail"',
    '输入框仍未清空，请清空后重试': 'The input box is still not empty — clear it and retry',
    '投递信件': 'Deliver Mail',
    '草稿未贴回': 'Draft not restored',

    // ===== index.html：页头与鉴权横幅 =====
    '项目配置面板 · CodingHub': 'Project Panel · CodingHub',
    '统一工作台 · 动态席位编排 · 总台看门狗 · 独立白名单鉴权': 'Unified workbench · dynamic seat lineup · watchdog HQ · independent allow-list auth',
    '🔒 需要先完成门户设备白名单认证': '🔒 Portal device allow-list authentication required first',
    '当前设备尚未完成「账号密码 + 一次性 Token」白名单认证。请在顶层门户完成认证后点击下方刷新（认证后永久免密免 Token）。': 'This device has not completed "password + one-time token" allow-list authentication. Authenticate in the top-level portal and then refresh below (authentication is permanent — no password or token needed afterwards).',
    '→ 前往门户认证': '→ Go to portal authentication',
    '我已认证，刷新状态': 'I\'ve authenticated — refresh status',

    // ===== index.html：首页门控（初始化 / 打开 双入口） =====
    '选择动作': 'Choose an action',
    '✚ 初始化新项目': '✚ Initialize a new project',
    '铺设统一 ledger / work / repo 骨架并编排席位（自动入总台看门狗表）': 'Scaffold the unified ledger / work / repo skeleton and arrange seats (auto-enrolls in the HQ watchdog table)',
    '📂 打开已有项目': '📂 Open an existing project',
    '从进行中项目列表快速选择或手填目录，动态增减席位、改绑定并保存': 'Pick from the in-progress list or type a directory; add/remove seats, rebind terminals, and save',

    // ===== index.html：总台看门狗列表与全局阈值设置 =====
    '🐕 进行中的项目与会话列表（看门狗总台）': '🐕 In-progress projects & sessions (watchdog HQ)',
    '旧版 S': 'Legacy S',
    '⚙ 全局会话新生阈值设置': '⚙ Global session-rotate thresholds',
    '↻ 刷新总表': '↻ Refresh table',
    'watchdog 体积警示与新生超时统一阈值（宿主机全局配置，落盘 ': 'Unified watchdog size-warning and rotate-timeout thresholds (host-global config stored at ',
    '，对所有项目生效）。': '; applies to all projects).',
    '启用会话体积警示（warnEnabled：超标且过冷却期才提醒，不强杀）': 'Enable session size warning (warnEnabled: reminds only when over the limit and past the cooldown; never kills)',
    '保存全局设置': 'Save global settings',
    '恢复默认': 'Restore defaults',
    '收起': 'Collapse',
    'agy .db 警示阈值 (MB)': 'agy .db warning threshold (MB)',
    'agy jsonl 警示阈值 (MB)': 'agy jsonl warning threshold (MB)',
    'claude/codex/pi jsonl 阈值 (MB)': 'claude/codex/pi jsonl threshold (MB)',
    'zcode RSS 阈值 (MB)': 'zcode RSS threshold (MB)',
    '警示冷却间隔 (分钟)': 'Warning cooldown interval (minutes)',
    '交接写作限时 (分钟)': 'Handoff writing time limit (minutes)',
    'preparing 重试上限 (次)': 'preparing retry limit (attempts)',
    '切换死锁判定 (分钟)': 'Switch deadlock detection (minutes)',
    '读取失败：{err}': 'Load failed: {err}',
    '读取异常：{msg}': 'Load error: {msg}',
    '「{label}」不能为空（留空请先恢复默认或填入数值）': '"{label}" must not be empty (restore defaults or fill in a number first)',
    '「{label}」不是有效数字：{raw}': '"{label}" is not a valid number: {raw}',
    '✓ 已保存（越界数值已按上下限钳制）：{settings}': '✓ Saved (out-of-range values clamped to limits): {settings}',
    '全局会话新生阈值已保存': 'Global session-rotate thresholds saved',
    '保存失败：{err}': 'Save failed: {err}',
    '全局会话新生阈值保存失败：{err}': 'Failed to save global session-rotate thresholds: {err}',
    '保存异常：{msg}': 'Save error: {msg}',
    '确认恢复全局会话新生阈值为默认值？（宿主机全局生效）': 'Restore global session-rotate thresholds to defaults? (applies host-wide)',
    '✓ 已恢复默认阈值': '✓ Thresholds restored to defaults',
    '全局会话新生阈值已恢复默认': 'Global session-rotate thresholds restored to defaults',
    '恢复失败：{err}': 'Restore failed: {err}',
    '恢复异常：{msg}': 'Restore error: {msg}',

    // ===== index.html：打开已有项目 =====
    '← 返回首页': '← Back to home',
    '打开已有项目 · 修改角色映射': 'Open existing project · edit role bindings',
    '打开：项目目录': 'Open: project directory',
    '浏览': 'Browse',
    '打开': 'Open',
    '手动填写项目目录，例如 ~/project/某项目': 'Type a project directory manually, e.g. ~/project/my-project',
    '项目现状': 'Project state',
    '席位编排与成员绑定（hc 终端 → 后端自动补齐原生 id / space）': 'Seat lineup & member bindings (hc terminal → native id / space auto-completed by the backend)',
    'watchdog 复活时授予全权限（': 'Grant full permissions on watchdog revival (',
    '：--dangerously-*，默认开启）': ': --dangerously-*, enabled by default)',
    '刷新会话列表': 'Refresh session list',
    '同步模板/脚本/skills': 'Sync templates/scripts/skills',
    '增减 supervisor / verifier 自下一个立项的阶段生效（work/stages 与 repo/ 零搬迁）。保存自动备份 roster 至 ~/.cache/codinghub/backups/。': 'Adding or removing supervisor / verifier seats takes effect from the next opened stage (work/stages and repo/ stay untouched). Saving auto-backs up the roster to ~/.cache/codinghub/backups/.',
    '请先从下拉菜单选择项目或手动填写目录': 'Pick a project from the dropdown or type a directory first',
    '打开失败：{err}': 'Open failed: {err}',
    '未初始化项目（无 ledger/roster.md）——请走「初始化新项目」': 'Not an initialized project (no ledger/roster.md) — use "Initialize a new project"',
    '阶段模板': 'stage template',
    '角色定义（roster 内）': 'role definitions (in roster)',
    '✓ {n} 角色': '✓ {n} roles',
    '已打开：{dir}（{lineup}，{n} 成员）': 'Opened: {dir} ({lineup}, {n} members)',
    '⚠ 检测到旧版 S 模式项目：已自动将原 agent 终端（{term}）映射为 leader（0 位 supervisor 独奏阵容）。点击下方「保存修改」即可无损升级为统一架构并补齐根 scripts/、角色 skills 与标准模板。': '⚠ Legacy S-mode project detected: the original agent terminal ({term}) has been mapped to leader (0-supervisor solo lineup). Click "Save changes" below to upgrade losslessly to the unified architecture and install root scripts/, role skills, and standard templates.',
    '✓ 已从旧版 S 模式无损升级为统一架构，并补齐根 scripts/、角色 skills 与标准模板': '✓ Losslessly upgraded from legacy S mode to the unified architecture (root scripts/, role skills, and standard templates synced)',
    '待从旧版 S 升级': 'pending upgrade from legacy S',
    'roster 已写入缓存备份': 'roster written with a cache backup',
    '已备份至 {path}': 'Backed up to {path}',
    '✓ 已保存（{note}；原生会话 id 与 space 已自动同步）': '✓ Saved ({note}; native session id and space synced automatically)',
    '总台看门狗表在册：{dir}': 'In the HQ watchdog table: {dir}',
    '保存成功：{dir}': 'Saved: {dir}',
    '✓ 已同步：{list}（ledger/ 与已开展阶段未动）': '✓ Synced: {list} (ledger/ and opened stages untouched)',
    '同步 AGENTS.md、模板、.gitignore 与脚本/skills 成功：{dir}': 'Synced AGENTS.md, templates, .gitignore and scripts/skills: {dir}',
    '同步失败：{err}': 'Sync failed: {err}',

    // ===== index.html：初始化向导 =====
    '初始化新项目': 'Initialize a new project',
    '① 目标目录': '① Target directory',
    '~/project/新项目': '~/project/new-project',
    '白名单内才可铺设；自动建好纯净业务仓目录 ': 'Scaffolding is allowed inside allow-listed roots only; a clean repo/ business root is created automatically ',
    '；目标已有 ledger/ 会转入「打开」模式。': '; if ledger/ already exists the target switches to "Open" mode.',
    '② 席位编排（hc 终端 → roster 映射）': '② Seat lineup (hc terminal → roster mapping)',
    '③ 预览': '③ Preview',
    '生成铺设计划（干跑）': 'Generate scaffold plan (dry run)',
    '④ 执行': '④ Apply',
    '执行铺设': 'Run scaffolding',
    '日志': 'Log',
    '进入：初始化新项目': 'Entering: initialize a new project',
    '进入：打开已有项目': 'Entering: open an existing project',
    'hc 终端发现：向导目录 {n} / 全机 {total}': 'hc terminals found: {n} in the wizard directory / {total} machine-wide',
    '槽位 {role}：未选择 hc 终端': 'Slot {role}: no hc terminal selected',
    '已初始化：{err}': 'Already initialized: {err}',
    '→ 转打开该项目': '→ Switch to opening this project',
    '预览 OK：{n} 项': 'Preview OK: {n} entries',
    '预览失败：{msg}': 'Preview failed: {msg}',
    '先通过预览再执行': 'Run a preview before applying',
    '✓ 落盘 {n} 项（含纯净业务仓 repo/），回读校验全过。{wd}': '✓ Wrote {n} entries (incl. the clean repo/ business root); read-back verification passed.{wd}',
    '已写入总台看门狗表并启动首检：{dir}': 'Registered in the HQ watchdog table with first check started: {dir}',
    '目标项目可开工：先读 AGENTS.md，再立第一个阶段（复制 work/stages/_template/）。': 'The target project is ready to work: read AGENTS.md first, then open the first stage (copy work/stages/_template/).',
    '铺设完成：{dir}': 'Scaffolding finished: {dir}',
    '已初始化。': 'Already initialized.',
    '→ 转打开': '→ Switch to open',
    '铺设失败': 'Scaffolding failed',
    '执行失败：{msg}': 'Apply failed: {msg}',

    // ===== index.html：目录浏览 / 项目下拉 / 通用 =====
    '— 点击选择进行中的项目，或手填目录 —': '— Pick an in-progress project or type a directory —',
    '✏️ 手动填写：{dir}': '✏️ Manual: {dir}',
    '✏️ 手动填写项目目录（空白项）': '✏️ Type a project directory manually (blank entry)',
    '无会话': 'no sessions',
    '（当前总台无进行中项目）': '(no in-progress projects at HQ)',
    '✏️ 空白项：手动填写项目目录…': '✏️ Blank entry: type a project directory…',
    '自定义路径': 'custom path',
    '↑ 上级': '↑ Up',
    '🏠 主目录': '🏠 Home',
    '✕ 关闭': '✕ Close',
    '（无子目录）': '(no subdirectories)',
    '已复制 {label}：{txt}': 'Copied {label}: {txt}',

    // ===== index.html：统一席位编排组件（向导 & 打开视图共用） =====
    'leader · 台账单写 / contract设计 / 终验': 'leader · sole ledger writer / contract design / final acceptance',
    'supervisor · 依表调度 / 亲测 / submission': 'supervisor · dispatches per roster / hands-on verification / submission',
    '第二位 supervisor · 分轨道并行施工（supervisor2）': 'Second supervisor · parallel track execution (supervisor2)',
    '第三位 supervisor · 分轨道并行施工（supervisor3）': 'Third supervisor · parallel track execution (supervisor3)',
    'verifier · 可选（human 启用才上岗）': 'verifier · optional (on duty only when enabled by the human)',
    '阵容：1 leader（独奏）': 'Lineup: 1 leader (solo)',
    '阵容：{parts}': 'Lineup: {parts}',
    'Leader（必选）': 'Leader (required)',
    'Supervisor 执行监督（动态 0–3 位）': 'Supervisor execution leads (dynamic 0–3)',
    '+ 添加 Supervisor': '+ Add Supervisor',
    '✕ 移除': '✕ Remove',
    '当前为 0 位 supervisor（独奏阵容）：由 leader 直接派发 subcli / 子代理并维护 execution.md，无需 submission.md 与 work/coordination/；需要多轨并行时点击「+ 添加 Supervisor」': '0 supervisors (solo lineup): leader dispatches subcli / subagents directly and maintains execution.md, without submission.md or work/coordination/; click "+ Add Supervisor" for parallel tracks',
    '已达上限 3 位（超过 3 位建议引入独立架构师角色，留待后续版本支持）': 'Limit reached (3 supervisors max; beyond 3 an independent architect role is recommended, reserved for a future release)',
    '可选独立验收': 'Optional independent verification',
    '启用 Verifier（独立只读对抗验收，最多两轮）': 'Enable Verifier (independent read-only adversarial acceptance, up to 2 rounds)',
    '写任务用 subcli worktree 副本': 'Use subcli worktree copy for write tasks',
    '— 选择本目录 hc 终端 —': '— Pick an hc terminal for this directory —',
    '— 清空 / 未选择 —': '— Clear / none —',
    '✏️ 手动输入终端名…': '✏️ Enter terminal name manually…',
    '手动输入：{term}': 'Manual input: {term}',
    '（待填）': '(to fill)',
    '● 在线': '● online',
    '✕ 离线': '✕ offline',
    '○ 离线': '○ offline',
    '· 未探测': '· unprobed',
    '已选：{term}': 'Selected: {term}',
    '当前：{term}（未在本目录活列表）': 'Current: {term} (not in this directory\'s live list)',
    '未绑定': 'Unbound',
    '原生ID:': 'Native ID:',
    '待对账': 'pending',
    '无': 'none',
    '待识别': 'unidentified',
    '只读映射：': 'Read-only mapping: ',
    '保存时自动反查原生 id 与 space': 'native id and space auto-resolved on save',
    'hc 终端名（engine / space 等由后端自动识别）': 'hc terminal name (engine / space etc. auto-detected by the backend)',
    'hc 终端已按目标目录过滤：本目录 {n} 个（全机 {total} 个）。': 'hc terminals filtered by target directory: {n} here ({total} machine-wide).',
    '本目录暂无 hc 终端——先在 Ovis 里于该目录开会话，或切到「手动输入终端名…」。': 'No hc terminals in this directory yet — open a session in Ovis in that directory, or switch to "Enter terminal name manually…".',
    'hc：{err}': 'hc: {err}',

    // ===== index.html：会话新生状态灯 / 重生按钮 / triggerRotate =====
    '会话新生阻塞（rotating_blocked）：自动重试已暂停，等待 human/leader 介入（强制重生 / 取消新生 / 重启会话）': 'Session rotate blocked (rotating_blocked): automatic retries paused, waiting for human/leader intervention (force rotate / cancel rotate / restart session)',
    '会话新生进行中（rotating）：交接写作与原壳切换全程，完成后自动解标': 'Session rotate in progress (rotating): covers handoff writing and the shell switch; the flag clears automatically when done',
    '新生阻塞': 'Rotate blocked',
    '新生中': 'Rotating',
    '换 Agent 重生…': 'Rotate with another Agent…',
    '强制重生…': 'Force rotate…',
    '取消新生': 'Cancel rotate',
    '按原 Agent 重生': 'Rotate with same Agent',
    '换 Agent 重生…（{role}，选目标 Agent → 模型 → 思考等级）': 'Rotate with another Agent… ({role}: pick target Agent → model → reasoning effort)',
    '强制重生…（{role}，默认当前 Agent 立即硬切，可改选目标 Agent → 模型 → 思考）': 'Force rotate… ({role}: hard-cuts with the current Agent by default; a target Agent → model → reasoning effort can be chosen)',
    '确认对 {role} 执行「按原 Agent 重生」？\n将给该席位挂 rotating 并通知其择机写交接，期间来信自动入信箱，可用「取消新生」撤回。': 'Rotate {role} with the same Agent?\nThis flags the seat rotating and asks it to write its handoff when ready; incoming letters queue in the inbox meanwhile. "Cancel rotate" can undo it.',
    '确认对 {role} 执行「强制重生」？\n将立即中断当前任务（hc interrupt），仅给一次限时交接写作机会，超时由脚本硬切新会话。': 'Force-rotate {role}?\nThe current task is interrupted right away (hc interrupt) with a single time-boxed handoff-writing chance; on timeout the script hard-cuts to a new session.',
    '确认取消 {role} 的新生？\n将清除新生标签、删除锁与草稿，并把 .inbox 信件按 FIFO 回投原会话。': 'Cancel the rotation of {role}?\nThis clears the rotating flag, deletes the lock and drafts, and re-delivers .inbox letters to the original session in FIFO order.',
    '强制重生已启动：{role}（pid={pid}{extra}）': 'Force rotation started: {role} (pid={pid}{extra})',
    '，跳过写作等待立即硬切': ', skipping the handoff wait for an immediate hard cut',
    '按原 Agent 重生已启动：{role}{extra}': 'Rotation with the same Agent started: {role}{extra}',
    '（写作喊话投递失败，watchdog 会跟进重发）': ' (handoff shout delivery failed; the watchdog will re-send)',
    '（已挂 rotating 并发送写作喊话）': ' (flagged rotating and handoff shout sent)',
    '新生已取消：{role}': 'Rotation cancelled: {role}',
    'rotate：{out}': 'rotate: {out}',
    '会话新生 {mode} 失败（{role}）：{detail}': 'Session rotate {mode} failed ({role}): {detail}',
    '会话新生 {mode} 请求异常：{msg}': 'Session rotate {mode} request error: {msg}',

    // ===== index.html：换 Agent 重生三级联动弹窗 =====
    '🔄 换 Agent 重生…': '🔄 Rotate with another Agent…',
    '取消': 'Cancel',
    '确认并开始新生（按目标 Agent 当前生效默认拉起）': 'Confirm and start rotation (launch with the target Agent\'s current effective defaults)',
    '目标：{dir} · 角色 {role}（保留当前终端壳；跨 Agent 重生将清理旧隔离标签并按目标 Agent 当前生效默认配置拉起）': 'Target: {dir} · role {role} (keeps the current terminal shell; a cross-Agent rotation cleans up old isolation labels and launches with the target Agent\'s current effective defaults)',
    '读取 Agent 能力清单中…': 'Reading the Agent capability list…',
    '读取失败（HTTP {code}）': 'Read failed (HTTP {code})',
    '暂无可用 Agent：本机未检测到「已安装且已启用默认鉴权 / API」的 Agent。请先在 7320 的「设置 → Agent」完成对应 CLI 安装并激活默认档案，再回来重试。': 'No usable Agent: no CLI with default auth / API installed-and-enabled was detected on this machine. Install the CLI and activate its default profile in 7320 Settings → Agent first, then come back and retry.',
    '{agent}（当前档案：{profile}）': '{agent} (active profile: {profile})',
    '未命名档案': 'unnamed profile',
    '跟随该 Agent 默认（{model}）': 'Follow this Agent\'s default ({model})',
    '跟随该 Agent 默认': 'Follow this Agent\'s default',
    '跟随配置默认（该 CLI 无思考参数）': 'Follow config default (this CLI has no reasoning-effort parameter)',
    '该模型无可用思考档位': 'No reasoning-effort levels available for this model',
    '① Agent': '① Agent',
    '② 模型': '② Model',
    '③ 思考等级': '③ Reasoning effort',
    '席位引擎（配置文件）：{engines}': 'Seat engines (config files): {engines}',
    '待后端下发': 'pending from backend',
    '将使用当前默认鉴权：{profile}': 'Will use active default auth: {profile}',
    '🚨 强制重生：将立即中断当前任务（hc interrupt）并硬切新会话；默认按当前 Agent 拉起（100% 兼容），如需换目标在上方改选。': '🚨 Force rotate: interrupts the current task right away (hc interrupt) and hard-cuts to a new session; it launches with the current Agent by default (100% compatible) — pick another target above if needed.',
    '跳过写作等待立即硬切（原会话故障/卡死时勾选，默认开启）': 'Skip the handoff wait and hard-cut immediately (for broken/stuck sessions; on by default)',
    '确认并立即硬切（强制重生）': 'Confirm and hard-cut now (force rotate)',

    // ===== index.html：看门狗项目卡片与会话行 =====
    '保存修改': 'Save changes',
    '{n} 项': '{n} entries',
    '原生会话ID': 'native session id',
    '当前无进行中的在管项目（初始化新项目或运行 ': 'No managed in-progress projects right now (projects auto-register when initialized or when ',
    '时自动入表，完结时点击「完结删表」销账）。': ' runs; settle a finished project via "Close & deregister").',
    '目录缺失': 'Directory missing',
    '监控中': 'Monitored',
    '入表 {time}': 'Registered {time}',
    '打开配置': 'Open config',
    '完结删表': 'Close & deregister',
    '暂无已绑定成员会话': 'No bound member sessions yet',
    '复制': 'Copy',
    '复制完整原生会话ID': 'Copy the full native session id',
    '原生:': 'Native:',
    '存储:': 'Storage:',
    'measureSessionStorage 实测的当前会话存储体积': 'Current session storage size measured by measureSessionStorage',
    '📨 待发 {n}': '📨 Outbox {n}',
    'work/handoffs/{role}/.inbox 待发信件（新生完成后按 FIFO 自动投递）': 'Pending letters in work/handoffs/{role}/.inbox (auto-delivered FIFO after the rotation completes)',
    '已从总台看门狗表删除：{dir}': 'Removed from the HQ watchdog table: {dir}',
    '删除失败：{err}': 'Delete failed: {err}',
    '删除异常：{msg}': 'Delete error: {msg}',
    '尚未完成设备白名单认证——请先在门户登录': 'Device allow-list authentication incomplete — sign in at the portal first',
    '项目配置面板 v{v} 就绪': 'Project Panel v{v} ready',
    '健康检查失败：{msg}': 'Health check failed: {msg}',

    // ===== index.html：subcli 席位配置（阶段 083 · S6） =====
    '启用 subcli': 'Enable subcli',
    '该引擎使用自带子代理': 'This engine uses its built-in subagent',
    'CLI': 'CLI',
    '模型': 'Model',
    '思考档位': 'Reasoning effort',
    '跟随默认（不指定）': 'Follow default (unspecified)',
    '{model}（自定义）': '{model} (custom)',
    '输入模型 ID（如 provider/model）': 'Enter model ID (e.g. provider/model)',
    '⚠ 合规提示：使用 Kimi 套餐 key 跑无人值守 subcli 属黄档风险，建议改用按量或开源模型（不阻止保存）。': '⚠ Compliance notice: running unattended subcli with a Kimi subscription key carries yellow-tier risk; consider pay-as-you-go or open-source models (does not block saving).',

    // ===== index.html：计划任务（定时发信）（阶段 113 · S2b） =====
    '⏰ 计划任务（定时发信）': '⏰ Scheduled Tasks (Timed Mail)',
    '刷新': 'Refresh',
    '+ 新建计划任务': '+ New Schedule',
    '请先在上方打开一个已初始化项目，即可管理该项目的计划任务。': 'Open an initialized project above to manage its scheduled tasks.',
    '暂无计划任务。点击右上角「+ 新建计划任务」即可创建定时发信任务。': 'No scheduled tasks yet. Click "+ New Schedule" above to create a timed mail task.',
    '新建计划任务': 'New Scheduled Task',
    '编辑计划任务': 'Edit Scheduled Task',
    '任务名称': 'Task name',
    '例如：每日站会提醒': 'e.g. Daily standup reminder',
    '发信目标（席位）': 'Target recipient (seat)',
    '暂无可选目标席位': 'No target seats available',
    '发信内容': 'Message content',
    '输入到点后通过 codinghub send 投递给目标席位的消息内容…': 'Enter the message to deliver to the target seat via codinghub send when triggered…',
    '触发规则': 'Trigger schedule',
    '单次 · 指定日期时间': 'Once · Specific date & time',
    '单次 · 倒计时': 'Once · Countdown',
    '循环 · 每天': 'Recurring · Daily',
    '循环 · 每周': 'Recurring · Weekly',
    '循环 · 每月': 'Recurring · Monthly',
    '执行日期': 'Run date',
    '执行时间': 'Run time',
    '小时数（0–8760）': 'Hours (0–8760)',
    '分钟数（0–59）': 'Minutes (0–59)',
    '倒计时合计须至少 1 分钟（最多 8760 小时 / 525600 分钟）。': 'Countdown total must be at least 1 minute (up to 8760 hours / 525600 minutes).',
    '每周执行日（可多选）': 'Days of week (multi-select)',
    '周日': 'Sun',
    '周一': 'Mon',
    '周二': 'Tue',
    '周三': 'Wed',
    '周四': 'Thu',
    '周五': 'Fri',
    '周六': 'Sat',
    '每月几日（1–31）': 'Day of month (1–31)',
    '小月自动按月末执行': 'In shorter months, runs automatically on the last day of the month',
    '创建后立即启用该计划任务': 'Enable this scheduled task immediately',
    '保存计划任务': 'Save schedule',
    '保存中…': 'Saving…',
    '单次 · {time}': 'Once · {time}',
    '倒计时 · {h} 小时 {m} 分后': 'Countdown · in {h}h {m}m',
    '倒计时 · {h} 小时后': 'Countdown · in {h}h',
    '倒计时 · {m} 分钟后': 'Countdown · in {m}m',
    '每天 {time}': 'Daily {time}',
    '每周{days} {time}': 'Weekly {days} {time}',
    '每月 {day} 日 {time}': 'Monthly day {day} at {time}',
    '发往 {to}': 'To {to}',
    '席位已撤': 'Seat removed',
    '已启用': 'Enabled',
    '已停用': 'Disabled',
    '已完成': 'Completed',
    '成功': 'OK',
    '失败': 'Failed',
    '未执行': 'Never run',
    '未计划': 'Not scheduled',
    '下次执行:': 'Next run:',
    '上次执行:': 'Last run:',
    '已执行:': 'Runs:',
    '{n} 次': '{n}',
    '最近信件:': 'Last mail:',
    '最近错误：{err}': 'Last error: {err}',
    '立即执行': 'Run now',
    '编辑': 'Edit',
    '删除': 'Delete',
    '请填写任务名称': 'Please enter a task name',
    '请选择发信目标席位': 'Please select a target seat',
    '请填写发信内容': 'Please enter message content',
    '请选择执行日期与时间': 'Please select both run date and time',
    '请选择有效的执行时间（HH:MM）': 'Please select a valid run time (HH:MM)',
    '倒计时小时数须为 0–8760 的整数': 'Countdown hours must be an integer between 0 and 8760',
    '倒计时分钟数须为 0–59 的整数': 'Countdown minutes must be an integer between 0 and 59',
    '倒计时合计须至少 1 分钟且不超过 525600 分钟': 'Countdown total must be between 1 and 525600 minutes',
    '请至少选择一个星期几': 'Please select at least one day of the week',
    '每月日期须为 1–31 的整数': 'Day of month must be an integer between 1 and 31',
    '加载计划任务失败：{err}': 'Failed to load scheduled tasks: {err}',
    '加载计划任务异常：{msg}': 'Error loading scheduled tasks: {msg}',
    '✓ 计划任务已保存：{name}': '✓ Scheduled task saved: {name}',
    '保存计划任务失败：{err}': 'Failed to save scheduled task: {err}',
    '保存计划任务异常：{msg}': 'Error saving scheduled task: {msg}',
    '✓ 已启用计划任务': '✓ Scheduled task enabled',
    '✓ 已停用计划任务': '✓ Scheduled task disabled',
    '切换状态失败：{err}': 'Failed to toggle task status: {err}',
    '切换状态异常：{msg}': 'Error toggling task status: {msg}',
    '✓ 已立即执行并投递（信件 {mailId}）': '✓ Executed immediately and delivered (mail {mailId})',
    '✓ 已立即执行计划任务': '✓ Scheduled task executed immediately',
    '立即执行失败：{err}': 'Run-now failed: {err}',
    '立即执行异常：{msg}': 'Run-now error: {msg}',
    '确认删除计划任务「{name}」？此操作不可撤销。': 'Delete scheduled task "{name}"? This cannot be undone.',
    '✓ 已删除计划任务：{name}': '✓ Deleted scheduled task: {name}',
    '删除计划任务失败：{err}': 'Failed to delete scheduled task: {err}',
    '删除计划任务异常：{msg}': 'Error deleting scheduled task: {msg}',

    // ===== 阶段 117：Subcli 与 Worktree 巡检卡片（D-056 #4） =====
    '🧰 Subcli 与 Worktree 巡检': '🧰 Subcli & Worktree Inspector',
    '一键安全清理 GC': 'Safe GC',
    '请先在上方打开一个已初始化项目，即可查看该项目的 Subcli 任务、Worktree 占用与端口状态。': 'Open an initialized project above to inspect its subcli jobs, worktree storage, and ports.',
    '在跑': 'Running',
    '活跃 Worktree': 'Active worktrees',
    '受保护': 'Protected',
    '孤儿目录': 'Orphan dirs',
    'Worktrees 体积': 'Worktrees size',
    'Cargo 缓存': 'Cargo cache',
    '总占用': 'Total storage',
    '暂无 Subcli 任务或 Worktree 目录。': 'No subcli jobs or worktree directories.',
    '确认执行一键安全清理（GC）？\n仅清理已过期且非活跃的任务与孤儿目录，未合并写任务受保护不会删除。': 'Run safe garbage collection (GC)?\nOnly expired inactive jobs and orphan directories will be removed; unmerged write jobs are protected and will not be deleted.',
    '清理中…': 'Cleaning…',
    '加载 Subcli / Worktree 状态失败：{err}': 'Failed to load subcli/worktree status: {err}',
    '加载 Subcli / Worktree 状态异常：{msg}': 'Error loading subcli/worktree status: {msg}',
    '✓ 安全 GC 完成（保留阈值 {days} 天）': '✓ Safe GC finished (retention {days} days)',
    '✓ 安全 GC 完成（保留阈值 {days} 天）：{out}': '✓ Safe GC finished (retention {days} days): {out}',
    '安全 GC 失败：{err}': 'Safe GC failed: {err}',
    '安全 GC 异常：{msg}': 'Safe GC error: {msg}',
    '任务列表（{n}）': 'Jobs ({n})',
    '孤儿 Worktree 目录（{n}）': 'Orphan worktree directories ({n})',
    '端口': 'Port',
    '分支': 'Branch',
    '体积': 'Size',
    '改动文件': 'Changed files',
    '{n} 个文件': '{n} files',
    '查看改动详情（diffStat / 文件列表）': 'View diff details (diffStat / changed files)',
    '无 diffStat 摘要': 'No diffStat summary',
    '未记录改动文件': 'No changed files recorded',
    '修改时间': 'Modified',
    '孤儿': 'Orphan',
    '目录存在': 'Worktree present',
    '已清理': 'Cleaned',
  };

  /** 规范化语言值：仅接受 'zh' | 'en'，其余返回 null。 */
  function normalizeLang(v) {
    if (v === 'zh' || v === 'en') return v;
    return null;
  }

  /** 未持久化时按 navigator.language 判定：zh* → 'zh'，否则 'en'。 */
  function detectLang() {
    try {
      const nav = global.navigator;
      let tags = [];
      if (nav && Array.isArray(nav.languages) && nav.languages.length) tags = nav.languages;
      else if (nav && nav.language) tags = [nav.language];
      for (const tag of tags) {
        const s = String(tag).toLowerCase();
        if (/^zh([-\s_]|$)/.test(s)) return 'zh';
        if (/^en([-\s_]|$)/.test(s)) return 'en';
      }
    } catch { /* navigator 不可用（Node 探针等） */ }
    return 'en';
  }

  /** 读取统一语言真源 localStorage['codinghub:lang']；未设/非法时按浏览器语言判定。 */
  function getLang() {
    try {
      const store = global.localStorage;
      if (store) {
        const n = normalizeLang(store.getItem(STORAGE_KEY));
        if (n) return n;
      }
    } catch { /* storage 被禁（隐私模式等） */ }
    return detectLang();
  }

  /** 持久化语言真源（'zh' | 'en'；非法值回落 'zh'）。返回规范化后的语言。 */
  function setLang(lang) {
    const next = normalizeLang(lang) || 'zh';
    try {
      if (global.localStorage) global.localStorage.setItem(STORAGE_KEY, next);
    } catch { /* 写失败不阻塞切换（本页内存态仍生效） */ }
    return next;
  }

  /** {var} 占位符插值：仅替换 vars 中显式给出的键，其余占位符原样保留。 */
  function interpolate(text, vars) {
    if (!vars) return String(text);
    return String(text).replace(/\{(\w+)\}/g, (m, name) => (Object.prototype.hasOwnProperty.call(vars, name) ? String(vars[name]) : m));
  }

  /**
   * 翻译入口：中文态插值返回原串；英文态查 EN_DICT（未命中回落原串，绝不出现键名或空白）后插值。
   * 与 Ovis t("…") 同范式：中文原串即键，保证既有中文静态锚点 100% 零回归。
   */
  function t(zhText, vars) {
    const lang = getLang();
    let base = String(zhText);
    if (lang === 'en' && Object.prototype.hasOwnProperty.call(EN_DICT, base)) base = EN_DICT[base];
    return interpolate(base, vars);
  }

  /** 解析用于 ovis:settings 读写的存储区：优先 frameWin.localStorage（同源即同一存储），回落本页 localStorage。 */
  function resolveStore(frameWin) {
    const candidates = [];
    if (frameWin) {
      try { if (frameWin.localStorage) candidates.push(frameWin.localStorage); } catch { /* 跨域不可访问 */ }
    }
    try { if (global.localStorage) candidates.push(global.localStorage); } catch { /* ignore */ }
    for (const store of candidates) {
      try { store.getItem(OVIS_SETTINGS_KEY); return store; } catch { /* 不可用则试下一个 */ }
    }
    return null;
  }

  /**
   * 零侵入联动 Ovis 原生语言（经实证 ref/ovis-src/src/lib/{i18n,settings}.ts：
   * Ovis 原生词典完整覆盖 en/zh，设置存放于同源 localStorage['ovis:settings'] 的 language 字段，
   * 且 Ovis 主动监听 window storage 事件（event.key === 'ovis:settings' && event.storageArea === window.localStorage））。
   * 做法：安全合并写入（解析 JSON 保留全部原有字段，仅写 language: 'en'|'zh'；原值非法 JSON 时以 {language} 治愈），
   * 并向 frameWin 派发 StorageEvent('storage', { key: 'ovis:settings', newValue, storageArea: frameWin.localStorage })，
   * Ovis 整个界面 0 刷新、0 侵入 DOM、瞬间切换。返回写回的 JSON 串（失败返回 ''）。
   */
  function syncOvisLanguage(lang, frameWin) {
    const target = lang === 'en' ? 'en' : 'zh';
    const store = resolveStore(frameWin);
    if (!store) return '';
    let next = '';
    try {
      let merged = null;
      const raw = store.getItem(OVIS_SETTINGS_KEY);
      if (typeof raw === 'string' && raw.trim() !== '') {
        try {
          const parsed = JSON.parse(raw);
          if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) merged = parsed;
        } catch { merged = null; } // 原值非法 JSON：以最小治愈对象覆盖（Ovis 自身 loadSettings 对非法 JSON 同样回落默认）
      }
      if (!merged) merged = {};
      merged.language = target;
      next = JSON.stringify(merged);
      store.setItem(OVIS_SETTINGS_KEY, next);
    } catch { return ''; }
    if (frameWin) {
      try {
        const Ctor = frameWin.StorageEvent || (typeof StorageEvent === 'function' ? StorageEvent : null);
        if (Ctor && typeof frameWin.dispatchEvent === 'function') {
          frameWin.dispatchEvent(new Ctor('storage', { key: OVIS_SETTINGS_KEY, newValue: next, storageArea: frameWin.localStorage }));
        }
      } catch { /* 派发失败静默（下次 load / 切换再对齐） */ }
    }
    return next;
  }

  const MEMO_TEXT = 'data-i18n-zh';
  const MEMO_PLACEHOLDER = 'data-i18n-zh-placeholder';
  const MEMO_TITLE = 'data-i18n-zh-title';

  /** 英文态查词典（未命中回落中文原串），中文态恒返回原串。 */
  function dictFor(zh, lang) {
    return lang === 'en' && zh && Object.prototype.hasOwnProperty.call(EN_DICT, zh) ? EN_DICT[zh] : zh;
  }

  /** 首个非空白直属文本节点（供 data-i18n 只换文本、不碰子元素）。 */
  function firstNonEmptyTextNode(el) {
    for (const n of el.childNodes) {
      if (n.nodeType === 3 && String(n.nodeValue).trim() !== '') return n;
    }
    return null;
  }

  /** data-i18n：首次记录原中文至 data-i18n-zh，按语言渲染；只替换直属非空白文本节点，绝不破坏元素子节点。 */
  function applyTextToEl(el, lang) {
    let zh = el.getAttribute(MEMO_TEXT);
    if (zh === null) {
      const first = firstNonEmptyTextNode(el);
      if (first) zh = String(first.nodeValue);
      else if (el.children && el.children.length === 0) zh = String(el.textContent);
      else zh = '';
      el.setAttribute(MEMO_TEXT, zh);
    }
    const target = dictFor(zh, lang);
    const nodes = [];
    for (const n of el.childNodes) {
      if (n.nodeType === 3 && String(n.nodeValue).trim() !== '') nodes.push(n);
    }
    if (nodes.length === 0) {
      if (el.children && el.children.length === 0) el.textContent = target;
      return;
    }
    nodes[0].nodeValue = target;
    for (let i = 1; i < nodes.length; i++) nodes[i].nodeValue = '';
  }

  /** data-i18n-placeholder / data-i18n-title：首次记录原中文至对应 memo 属性，按语言回写属性。 */
  function applyAttrToEl(el, lang, srcAttr, memoAttr) {
    if (!el.hasAttribute(memoAttr)) el.setAttribute(memoAttr, el.getAttribute(srcAttr) || '');
    el.setAttribute(srcAttr, dictFor(el.getAttribute(memoAttr) || '', lang));
  }

  /**
   * 扫描 root（document / 元素均可）内带 data-i18n / data-i18n-placeholder / data-i18n-title 的节点，
   * 按语言渲染；幂等（重复调用安全），中文态还原首次记录的原中文。
   */
  function applyDomI18n(root, lang) {
    if (!root) return;
    const scope = root.querySelectorAll ? root : (root.body || root.documentElement);
    if (!scope || !scope.querySelectorAll) return;
    const l = normalizeLang(lang) || getLang();
    for (const el of scope.querySelectorAll('[data-i18n]')) applyTextToEl(el, l);
    for (const el of scope.querySelectorAll('[data-i18n-placeholder]')) applyAttrToEl(el, l, 'placeholder', MEMO_PLACEHOLDER);
    for (const el of scope.querySelectorAll('[data-i18n-title]')) applyAttrToEl(el, l, 'title', MEMO_TITLE);
  }

  /**
   * 英文态对动态渲染容器做「文本节点全文精确匹配」替换（trim 后整段命中 EN_DICT 才换）。
   * 仅供少数因静态测试锚点必须保留中文原字的模板（如 rotateActionButtonsHtml 的「强制重生…」按钮）；
   * 动态内容每次重渲染均为中文原文，语言切回中文时重渲染即还原，无需反向查找。
   */
  function swapTextIn(root, lang) {
    if (!root) return;
    const l = normalizeLang(lang) || getLang();
    if (l !== 'en') return;
    const start = root.nodeType === 1 || root.nodeType === 11 ? root : (root.body || root.documentElement);
    if (!start) return;
    const walk = (node) => {
      const children = node.childNodes || [];
      for (const child of children) {
        if (child.nodeType === 3) {
          const v = String(child.nodeValue ?? '');
          const trimmed = v.trim();
          if (trimmed && Object.prototype.hasOwnProperty.call(EN_DICT, trimmed) && typeof EN_DICT[trimmed] === 'string') {
            const idx = v.indexOf(trimmed);
            child.nodeValue = idx >= 0 ? (v.slice(0, idx) + EN_DICT[trimmed] + v.slice(idx + trimmed.length)) : EN_DICT[trimmed];
          }
        } else if (child.nodeType === 1 && child.nodeName !== 'SCRIPT' && child.nodeName !== 'STYLE') {
          walk(child);
        }
      }
    };
    walk(start);
  }

  const api = {
    STORAGE_KEY,
    OVIS_SETTINGS_KEY,
    EN_DICT,
    normalizeLang,
    detectLang,
    getLang,
    setLang,
    t,
    syncOvisLanguage,
    applyDomI18n,
    swapTextIn,
  };

  global.CodingHubI18n = api;
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})(typeof window === 'undefined' ? globalThis : window);
