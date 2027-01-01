# `ovis-pi-omp-stores`

Ovis `v0.5.16` 的 Pi 与 OMP 会话读层、提问桥接、子代理追踪与进程识别 5 个核心模块的 1:1 Rust 移植库（并配套提供 Pi 流式会话标签与元数据缓存读层）。

## 做什么

- **`pi`**：解析 Pi 会话存储路径、启动参数与环境变量、终端窗格路由、会话历史列表、上下文占用窗口计算，以及斜杠命令列表。
- **`pi_ask_bridge`**：读取与校验 Pi 扩展提问快照（`pi-ask` / `ovis-pi-ask`），维护草稿生命周期，生成标准 `ParsedPrompt` 卡片，并封装安全应答提交流程。
- **`pi_subagents`**：扫描 Pi 子代理运行快照目录，识别活跃/结束态、进度摘要与失败原因，并支持可注入的 PID/时间戳探测。
- **`omp`**：解析 OMP 会话布局（`omp` / `agent` 双目录、`--session` / `--session-dir` / `--no-session` / `--continue` / `--resume`）、监督启动路由、Blob 外部存储解析与 macOS 打开文件缓存。
- **`omp_process`**：解析 OMP 进程命令行与工作目录，通过可注入 `OmpProcessBackend` trait 实现零宿主进程依赖的进程识别。
- **`pi_session_label` & `pi_session_metadata`**：流式投影 Pi JSONL 会话头与标题，提供带 LRU 缓存和超时控制的描述符读取器。

## 不做什么

- 不拉起外部宿主进程（`ps`、`lsof`、Unix Socket 传输等均通过 trait 注入）。
- 不发起任何网络请求，不使用 `build.rs`，不包含 `unsafe` 代码。
- 不支持 9 引擎之外的已裁剪分支（仅保留 `agy`、`claude`、`codex`、`grok`、`kimi`、`omp`、`opencode`、`pi`、`zcode`，已移除 `omo` / `gjc` 等）。

## 主要输入与返回值

| 模块 | 主要输入 | 主要返回值 |
| --- | --- | --- |
| `pi` | 窗格进程/环境变量、`PiProvider` 实现 | `PiLaunch`、`PiPaneRouteResult`、`Result<Vec<PiSessionSummary>>` |
| `pi_ask_bridge` | 提问桥接快照 JSON、`PromptAnswer`、实现 `PiAskSubmitter` 的传输层 | `Option<ParsedPrompt>`、`Result<PiAskAnswerOutcome>` |
| `pi_subagents` | 运行目录路径 (`Path`)、可选时间/存活检查器 (`RunChecks`) | `Vec<PiSubagentRun>` |
| `omp` | 进程参数/环境变量、`OmpPaneProvider`、`DarwinLsofBackend` | `Option<OmpLayout>`、`OmpPaneRouteResult`、`Option<OmpLaunch>` |
| `omp_process` | 进程号、实现 `OmpProcessBackend` 的后端 | `OmpProcessProbe` 检测结果（`Option<OmpProcess>` / `Vec<OmpProcess>`） |

## 错误列表 (`StoreError`)

- `StoreError::InvalidArgument(String)`：调用方传入非法路径、空标识或无效参数。
- `StoreError::UnsupportedEngine(String)`：请求了 9 引擎范围之外的引擎名称。
- `StoreError::InvalidFormat(String)`：JSONL、桥接协议或布局配置格式非法。
- `StoreError::Io { path, source }`：读取本地会话、快照或元数据文件时发生 I/O 错误。
- `StoreError::Bridge(String)`：与 Pi 扩展桥接通信失败或返回异常载荷。
- `StoreError::Process(String)`：进程探测后端返回错误。
- `StoreError::PromptChanged(String)`：提交答案时远端提示已变更（对应 HTTP 409）。
- `StoreError::InvalidAnswer(String)`：用户提交的答案与当前问题不匹配（对应 HTTP 400）。
- `StoreError::BridgeUnconfirmed(String)`：桥接未在超时前确认应答（对应 HTTP 504）。
- `StoreError::ReplyFailed(String)`：`pi-ask` 拒绝了应答（对应 HTTP 502）。
- `StoreError::MetadataBusy(MetadataBusyReason)`：元数据读取器正忙、队列已满或已停止。
- `StoreError::MetadataDeadline { partial }`：元数据读取超时（可选携带已校验的会话头）。

## 前置条件

- Rust 1.94.1+（edition 2021），所有依赖均为离线本地 workspace / 基线 crate。
- 所有本地路径、环境变量、进程检查与桥接 I/O 均可按需通过 trait 注入，无需真实 Pi/OMP 进程即可运行。

## 最小可运行示例

```rust
use ovis_pi_omp_stores::common::{parse_supported_engine, session_file_in_store};
use ovis_pi_omp_stores::omp::omp_store_layout;
use ovis_pi_omp_stores::pi_session_label::PiLabelParser;

// 1. 校验 9 引擎裁剪边界
assert!(parse_supported_engine("pi").is_ok());
assert!(parse_supported_engine("omp").is_ok());
assert!(parse_supported_engine("omo").is_err());

// 2. 流式解析 Pi JSONL 会话头与标题
let mut parser = PiLabelParser::new();
parser.feed(
    concat!(
        r#"{"type":"session","version":3,"id":"sess-1","cwd":"/work/demo","timestamp":"2026-01-01T00:00:00Z"}"#,
        "\n",
        r#"{"type":"session_info","name":"Refactor stores"}"#,
        "\n",
    )
    .as_bytes(),
);
let label = parser.finish();
assert_eq!(label.header.as_ref().map(|h| h.id.as_str()), Some("sess-1"));
assert_eq!(label.title.as_deref(), Some("Refactor stores"));

// 3. 解析 OMP 存储布局（完全纯函数、零宿主依赖）
let argv = vec!["omp".to_string()];
let env = vec!["HOME=/home/user".to_string()];
let layout = omp_store_layout(&argv, Some(&env), "linux", Some("/home/user"))
    .expect("default omp launch yields a store layout");
assert_eq!(layout.sessions, "/home/user/.omp/agent/sessions");
assert!(session_file_in_store(
    &layout.sessions,
    &format!("{}/--work-demo--/s1.jsonl", layout.sessions),
    layout.depth,
)
.is_some());
```
