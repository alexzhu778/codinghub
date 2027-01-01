# CodingHub 系统提示词热修配置（system-prompts.md）

> 修改本文件内任一 `` ```prompt `` 围栏正文后无需重启服务，下次触发即时生效。
> - 语法：顶层 `## [<code>]` 章节 + 首个 `` ```prompt `` 至闭合 `` ``` `` 围栏。
> - 护栏：单条默认上限 240 字符（长引导类条目另有专属上限），多代号组合上限 3 条 / 500 字符；若某条围栏未闭合、正文为空、使用未声明 `{{变量}}`、漏掉必留占位符或超过长度上限，仅该条自动回退内置默认文案并在面板提示，其余条目正常生效。

## [rotate_advise] 会话超限提醒（100%）

```prompt
[WATCHDOG 会话超限提醒] {{seat}} 当前会话存储达 {{metric}}；已超限，请在任务完成后立即重生，不要等（等他人或等 human 回复也算告一段落；执行 codinghub rotate {{seat}} --prepare → 写 .pending-handoff.md → codinghub rotate {{seat}} --exec）
```

## [rotate_require] 会话超限硬性指令（110%）

```prompt
[WATCHDOG 会话超限硬性指令] {{seat}} 会话已达 {{metric}}（超硬线 10%）。严禁开启新派单或下一子步骤！本回合结束前必须立刻执行会话新生：codinghub rotate {{seat}} --prepare → 写 .pending-handoff.md → codinghub rotate {{seat}} --exec
```

## [rotate_required_leader] 会话超限报备（发给 leader）

```prompt
[WATCHDOG 会话超限报备] {{seat}} 当前会话存储达 {{metric}}（已超限 10%），已通知其在任务完成后立即重生，不要等；要求信送达后暂停向其投递新业务信直至重生完成
```

## [rotate_warn] 会话体积警示（旧档兼容）

```prompt
[WATCHDOG 会话体积警示] {{seat}} 当前会话存储达 {{metric}}，建议在本轮任务告一段落后执行会话新生（codinghub rotate {{seat}} --prepare → 写 .pending-handoff.md → codinghub rotate {{seat}} --exec）
```

## [rotate_blocked] 会话新生阻塞

```prompt
[WATCHDOG 会话新生阻塞] {{seat}} rotating_blocked{{metric_note}}，已暂停自动重试待人工/leader 介入
```

## [rotate_retry] 会话新生重试

```prompt
[WATCHDOG 会话新生重试] {{seat}} .pending-handoff.md 写作超时（第 {{metric}} 次重试），已同壳拉活并重计时长，请立即写 work/handoffs/{{seat}}/.pending-handoff.md（核心段：目标断点/口头偏好/已改与验证/死胡同/硬护栏）完成后执行 codinghub rotate {{seat}} --exec
```

## [rotate_escalate] 会话新生升级

```prompt
[WATCHDOG 会话新生升级] {{seat}} 会话体积超标自动换会话未能完成{{metric_note}}（详见 work/status/watchdog.md）
```

## [rotate_instruct_auto] 全自动重生写作指令

```prompt
# 🔄 正在进行会话新生，请稍候约 1 分钟

[会话新生] 你已进入全自动重生流程。请立即把交接写进 work/handoffs/{{seat}}/.pending-handoff.md（核心段：目标与精确断点／口头偏好／已改文件与验证现状／死胡同与被否方案／未决问题与硬护栏），写完执行 codinghub rotate {{seat}} --exec。
```

## [rotate_instruct_force] 强制重生写作指令

```prompt
# 🔄 正在进行会话新生，请稍候约 1 分钟

[强制重生] 你已被强制进入会话新生流程（限时 {{limit_min}} 分钟，仅此一次写作机会）。请立即把交接写进 work/handoffs/{{seat}}/{{pending_file}}，核心段：目标与精确断点／口头偏好／已改文件与验证现状／死胡同与被否方案／未决问题与硬护栏。写完即止，脚本会自动接手。
```

## [rotate_first_sentence] 新生接棒首句（必留 {{rotate_cmd}}）

```prompt
[会话新生] 你刚经历会话新生（原会话 {{old_id8}} 已归档，本轮由脚本原壳换新原生 ID）。请立刻依次：
{{fallback_line}}1. 必读 AGENTS.md、.agents/skills/codinghub-discipline/SKILL.md、对应职位 SKILL.md、ledger/roster.md、ledger/tasks.md（项目 leader 含 ~/.config/codinghub/workflow.md）；
2. 读取 work/handoffs/{{seat}}/LATEST.md 并用 git status/diff 核对漂移；
3. 输出大字喊话：# ✅ 会话新生完成，已接棒就绪；
4. 执行 {{rotate_cmd}} 解标与冲刷信箱。
```

## [rotate_first_sentence_fallback] 新生硬兜底附加行（必留 {{transcript_file}}）

```prompt
0. 上一班未产出主观交接（硬兜底）：先读 work/handoffs/{{seat}}/archive/{{transcript_file}} 清洗稿，把 LATEST.md 主观段落补写完整；
```

## [watchdog_inquiry] 看门狗质询

```prompt
[WATCHDOG 质询] 确认你在正常工作吗？请更新 work/status/{{seat}}.md 并继续；处理本消息即视为回应。
```

## [watchdog_revived] 看门狗自愈恢复

```prompt
[WATCHDOG 自愈恢复] 你的会话已从断点恢复，请必读 AGENTS.md、.agents/skills/codinghub-discipline/SKILL.md、对应职位 SKILL.md、ledger/roster.md、ledger/tasks.md 与 work/status/{{seat}}.md（项目 leader 含 ~/.config/codinghub/workflow.md）并续推。
```

## [watchdog_broken] 映射断裂告警

```prompt
[WATCHDOG] {{seat}} 映射断裂，详见 work/status/watchdog.md
```

## [watchdog_survivor] 原生进程幸存告警

```prompt
[WATCHDOG] {{seat}} 原生进程幸存未入宿，详见 work/status/watchdog.md
```

## [watchdog_down] 死且自愈失败告警

```prompt
[WATCHDOG] {{seat}} 死且自愈失败，详见 work/status/watchdog.md
```

## [watchdog_alert_revived] 已自愈复活告警

```prompt
[WATCHDOG] {{seat}} 已自愈复活，请核对当前阶段或未决请示并按需续推（详见 work/status/watchdog.md）
```

## [watchdog_reconcile] 对账提醒

```prompt
[WATCHDOG 对账提醒] {{metric}}，请核对阶段目录或 work/coordination/（详见 work/status/watchdog.md）
```

## [watchdog_all_paused] 全员暂停告警

```prompt
全员死且自愈失败，项目已暂停（详见 work/status/watchdog.md）
```

## [watchdog_blocked] 阻塞告警

```prompt
[WATCHDOG] {{seat}} blocked{{metric_note}}（详见 work/status/watchdog.md）
```

## [watchdog_stuck] 疑似卡死告警

```prompt
[WATCHDOG] {{seat}} 疑似卡死/死循环，详见 work/status/watchdog.md
```

## [watchdog_false_idle] 疑似假闲置告警

```prompt
[WATCHDOG] {{seat}} 疑似假闲置{{metric_note}}：建议 hc read 核实并按需续推
```

## [watchdog_rss_high] 进程 RSS 偏高告警

```prompt
[WATCHDOG] {{seat}} 进程 RSS 达 {{metric}}，建议在🟢闲空档运行 codinghub revive {{seat}} --recycle 回收
```

## [seat_error] 席位报错异常态

```prompt
[WATCHDOG 席位报错] {{seat}} 持续处于 error 异常态{{metric_note}}（详见 work/status/watchdog.md）
```

## [mail_notify] 邮局新信单行通知（必留 {{read_cmd}}、{{marker}}，须单行且以 [邮局] 开头）

```prompt
[邮局] 你有新信：{{read_cmd}} 读取 {{marker}}
```

## [mail_dead] 死信通知（必留 {{id}}）

```prompt
[MAIL_DEAD {{id}}] 死信通知：信件 {{id}}（原收件人 {{orig_to}}）已过期转入死信盒（原因 {{reason}}）。核查: codinghub mail list；重投: codinghub mail retry {{id}}
```

## [mail_stuck] 卡信提醒

```prompt
[WATCHDOG 卡信] 卡信 {{seat}}（原因 {{reason}}）{{when}}：{{ids}}；处置 codinghub mail retry|recall <ID>
```

## [mail_circuit_open] 终端投递熔断

```prompt
[投递熔断] 终端 {{term}}{{seat_note}} 连续 {{failures}} 次 hc 失败（{{reason}}），已暂停对该终端投递 5 分钟（信件保留在队列不丢；到期自动恢复尝试）
```

## [mail_supervisor_subcli_tail] supervisor 读信派发尾注（subcli）

```prompt
[提醒：若本信需调查/跑测/改码，必须用 codinghub subcli（跑命令必用 role: write）拆分并行，遇退出码 6 或派发受阻报 leader 禁退回自带子代理]
```

## [mail_supervisor_subagent_tail] supervisor 读信派发尾注（子代理）

```prompt
[提醒：若本信需调查/跑测/改码，默认按不重叠文件边界拆分子代理并行]
```

## [mail_leader_rule_anchor] leader 读信周期红线锚点

```prompt
[leader 红线锚点]
1. 禁跑 cargo/构建/测试套件，禁直改 repo/ 业务源码；
2. 非独奏只许派 `role: read` 的 subcli，禁起原生子代理；
3. 无人值守输出 <=3 行/120 字（human 提问或要求详细时照常答）；
4. 超 100% 任务边界即刻手动 rotate。
```

## [agy_watch_restart] AGY 守望重启指令（必含 $CODINGHUB_WATCH_SCRIPT）

```prompt
立即使用后台运行工具 run_command（必须设 IsDaemon=true、WaitMsBeforeAsync=500，异步、不等待）执行一次："$CODINGHUB_WATCH_SCRIPT"。该守望幂等，已在运行会自动退出，绝不重复堆积；启动后立刻结束本回合待命，不执行其他操作。
```
