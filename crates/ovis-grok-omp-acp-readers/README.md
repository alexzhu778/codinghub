# `ovis-grok-omp-acp-readers`

Ovis `v0.5.16` Grok、OpenCode、OMP、Skills、Commands 与 ACP 读层 9 个核心模块的 1:1 Rust 移植库。

## 做什么 / 不做什么

**做什么**
- **Grok 读层 (`grok`)**：解析 Grok JSONL 事务日志、状态机投影、增量读取、倒带检测、分页、截断工具输出按引用回读及内联图片按引用解码。
- **Grok 队列识别 (`core::grok_queue`)**：从 Grok 终端屏幕解析排队提示行、提示符清空判断、消息回显检测与 send-now 步骤判定。
- **OpenCode Skill 附着 (`opencode_skill_attach`)**：解析 OpenCode 自动补全弹层选中行、验收（accepted）状态判定及输入文本中的 `/skill` 词元提取。
- **OMP 状态栏解析 (`omp_status`)**：解析 OMP 状态栏上下文占用率与窗口大小（`K`/`M` 单位换算）。
- **Skills 与 Commands 目录 (`skills`, `commands`)**：发现 Grok 技能与命令、维护 9 引擎内置命令目录及按工作区/环境变量缓存的面板命令扫描。
- **ACP 更新与历史 (`acp::updates`, `acp::history`)**：将 ACP 事件流投影为对话轮次与计划步骤、提取图片资源摘要，并维护支持分页、倒带检测与离线资产读取的 `AcpHistory`。

**不做什么**
- **不执行任何网络请求、进程派生或终端写入**（纯只读/纯函数与本地文件读取）。
- **不支持 9 引擎之外的旧引擎或扩展引擎**：严格限定于 `agy`、`claude`、`codex`、`grok`、`kimi`、`omp`、`opencode`、`pi`、`zcode` 共 9 个引擎；`hermes`、`dsh`、`kiro`、`letta`、`cmd`、`devin`、`omo*`、`muse`、`copilot`、`gjc` 等均已彻底剔除，传入将返回 `ReaderError::UnsupportedEngine`。
- **不依赖 `unsafe`、不提供 `build.rs`**，且 `src/` 严禁使用 `unwrap`/`expect`/`panic` 与 `char::is_whitespace()`（统一使用 JS 语义空白判断 `js_blank`）。

## 主要输入与返回值

| 模块 | 主要输入 | 主要返回值 |
|---|---|---|
| `grok` | JSONL 行、`Path`、`FileStat`、`ConversationPage`、`ref` | `Result<Option<GrokEvent>, ReaderError>`、`Result<GrokProjection, ReaderError>`、`Result<GrokTranscript, ReaderError>` |
| `core::grok_queue` | 终端屏幕纯文本 `screen: &str`、`before`/`message` | `Option<GrokQueueRow>`、`bool`、`SendNowStep` |
| `opencode_skill_attach` | 终端屏幕/样式行、`skill_id`、`agent`、`text` | `bool`、`Vec<SkillToken>` |
| `omp_status` | 状态栏文本 `screen: &str` | `Option<OmpStatusContext>`（`used`, `window`） |
| `skills::grok` / `skills::index` | `SkillDiscoveryContext`（可注入 `home`/`cwd`/`env`）、`engine` | `Result<Vec<SlashCommand>, ReaderError>`、`Result<Option<AgentSource>, ReaderError>` |
| `commands` | `agent`、`version`、`cwd`、`home`、`process`、`server_env` | `Result<Vec<SlashCommand>, ReaderError>` |
| `acp::updates` / `acp::history` | ACP JSON 事件流、原始 JSONL 行、`ConversationPage`、`ref` | `ProjectUpdatesResult`、`Result<RecognizedConversation, ReaderError>`、`Vec<PlanStep>` |

## 错误类型 (`ReaderError`)

所有失败均通过强类型 `thiserror` 枚举 `ReaderError` 显式返回，绝不静默吞错：
- `GrokUnavailable`：Grok 日志或 ACP 流无法干净重建。
- `HistoryChanged`：会话日志发生倒带或代次变化，分页游标已失效。
- `ConversationUnavailable(String)`：底层会话归档或日志不可读。
- `ConversationReadPending`：并发读取检测到半写或文件身份切换，需稍后重试。
- `UnsupportedEngine(String)`：请求的引擎不在 9 个支持引擎集合内。
- `InvalidInput(String)`：调用方传入非法参数、空路径或格式错误标识符。
- `InvalidConfig(String)`：技能/命令发现期间遇到非法配置文件。
- `SubmitChanged(String)` / `Cancelled(String)`：提交状态变化或发送已取消（对应 Herdr 错误码）。
- `FileBusy(String)`：目录扫描或文件池操作超时/被取消。
- `Io { path, source }`：本地文件系统 I/O 失败（附带路径上下文）。
- `Json(serde_json::Error)`：JSON 序列化或反序列化错误。

## 前置条件

- Rust toolchain `1.94.1`（Edition 2024），离线依赖由工作区 `Cargo.lock` 锁定。
- 所有本地目录（`home`、`cwd`、会话日志路径、ACP 资产目录）均通过参数显式注入，无需依赖宿主机真实配置目录。

## 最小可运行示例

以下示例与 `src/lib.rs` 顶层 doc-test 保持一致，已通过 `cargo +1.94.1 test --doc` 编译并运行验证：

```rust
use ovis_grok_omp_acp_readers::commands::builtin_commands;
use ovis_grok_omp_acp_readers::omp_status::omp_status_context;

let ctx = omp_status_context("⠋ 46s · ◒ deepseek-flash · ◫ 48.1%/1M ⟲ · $105.66")
    .expect("status bar should parse");
assert_eq!(ctx.used, 481_000);
assert_eq!(ctx.window, 1_000_000);

let grok_cmds = builtin_commands("grok", Some("1.0.62")).expect("grok is supported");
assert!(grok_cmds.iter().any(|c| c.name == "model"));
assert!(builtin_commands("hermes", None).is_err());
```
