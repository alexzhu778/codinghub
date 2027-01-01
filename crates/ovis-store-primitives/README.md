# `ovis-store-primitives`

Ovis `v0.5.16` 基础存储原语的 1:1 纯 Rust 移植（`#![forbid(unsafe_code)]`，零 FFI，零 `build.rs`，完全离线可注入）。

## 做什么 / 不做什么

**做什么**：
- `state_document`：共享状态 JSON 文档的读取（区分 `Missing` / `Json` / `Malformed`）、损坏副本隔离（`<path>.corrupt-<ts>` / `<path>.bad`）与独占临时文件原子替换。
- `private_state`：私有安全状态文件的 POSIX 属主/权限审计与修复（含 `private_group` / `is_harmless_group`）、原子写入及父目录 `fsync`。
- `preferences`：共享偏好存储 `PreferenceStore`（乐观锁 `expected_revision`、独立 `muted-panes.json` / `tab-labels.json` / `preferences-id.json` / `agent-harness-policy.json`、主题规范化、64 KiB 容量保护与 `/api/preferences` 请求处理器）。
- `retention_budget`：兼容 JS `Object.entries` 与 UTF-16 长度估算的内存保留预算与最大深度（100）检查。
- `output_zstd`：通过可注入 `ZstdCompressor` trait 抽象终端输出流式 Zstd 压缩（内置纯 Rust RFC 8878 Raw+RLE 离线实现），包含阈值门控、压缩收益检查与明文降级。
- `file_attributes`：通过可注入 `AttributeBackend` trait 抽象扩展属性（xattr）与 POSIX/macOS ACL 复制，保持 ACL 失败即中止、非 ACL 属性尽力而为的语义。
- `project_favicon`：按优先级探测项目图标，直接复用基线库 `ovis-file-view-edit::find_file`。
- `session_resume`：会话恢复参数解析、会话 ID/路径提取（直接复用 `ovis-agent-rules::AgentSessionInfo`）与 RAII 恢复锁；严格按 **9 引擎红线**裁剪，仅支持 `agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`。

**不做什么**：
- 不直接调用 `libc`/`bun:ffi` 或任何 `unsafe` 代码，不绑定特定 HTTP 框架或异步运行时，不访问网络，不硬编码容器或用户宿主目录。

## 主要输入、返回值与前置条件

| 子模块 | 主要输入 | 返回值 | 前置条件 |
| --- | --- | --- | --- |
| `state_document` | 文件路径、JSON 文本、`keep_damaged`、可选 `StateDocumentOps` | `Result<StateDocument, StorePrimitivesError>` / `Result<PathBuf, _>` | 目标父目录可创建/可写 |
| `private_state` | 文件路径、序列化值、平台名、`uid`、`repair` | `Option<String>` / `Result<PrivateStateWrite, StorePrimitivesError>` | POSIX 权限检查在 `win32` 下跳过 |
| `preferences` | 状态目录、`PreferencesChange`、`expected_revision`、`PreferencesHttpRequest` | `Result<SharedPreferences, StorePrimitivesError>` / `PreferencesHttpResponse` | 单个序列化文档不超过 `64 KiB` |
| `retention_budget` | `serde_json::Value` 或 `BudgetNode`、字节上限 `limit` | `bool` / `Result<usize, StorePrimitivesError>` | 嵌套深度不超过 `100` |
| `output_zstd` | UTF-8 文本、`min_bytes`、可注入 `ZstdCompressor` | `Result<String, StorePrimitivesError>` / `EncodedOutputFrame` | 流关闭前调用 |
| `file_attributes` | `AttributeBackend`、`from`/`to` fd、平台名 | `Result<(), StorePrimitivesError>` / `bool` | 平台支持 `linux` 或 `darwin` |
| `project_favicon` | 绝对或 `~/…` 项目根目录 | `Option<FileInfo>` / `Result<Option<FileInfo>, StorePrimitivesError>` | 相对路径无 pane cwd 时返回 `None` |
| `session_resume` | 引擎名、CLI 参数或 `AgentSessionInfo`、会话 ID | `Option<String>` / `Option<ResumeLock>` / `Result<ResumeLock, StorePrimitivesError>` | 引擎必须在 9 引擎白名单内 |

## 错误列表（`StorePrimitivesError`）

- `InvalidArgument`：参数为空、状态 ID 非法或引擎不在 9 引擎白名单内。
- `PermissionDenied`：私有状态文件或目录属主/权限不安全且无法修复。
- `AttributeError`：扩展属性列举失败或 ACL 复制/清除失败。
- `BudgetExceeded`：对象估算字节数或嵌套深度超出限制。
- `InvalidFormat`：JSON 序列化失败或非法 harness 策略。
- `RevisionConflict`：`expected_revision` 与当前存储版本不一致。
- `TooLarge`：偏好设置超过 `64 KiB` 上限。
- `CompressionError`：Zstd 编解码失败或流已关闭。
- `DamagedPreservationFailed`：损坏文档无法隔离为 `.corrupt-*` 或 `.bad`。
- `ListenerFailed`：订阅监听器在保存后回调失败。
- `ResumeLockHeld`：目标 `(harness, session)` 恢复锁已被占用。
- `Io`：底层文件系统 I/O 错误。

## 最小可运行示例

```rust
use ovis_store_primitives::{
    OutputZstd, PreferenceStore, PreferencesChange, TERMINAL_ZSTD_MIN_BYTES,
    within_retention_budget, stored_session_of_launch,
};
use serde_json::json;

let dir = tempfile::tempdir().expect("tempdir");
let mut store = PreferenceStore::new(dir.path());
let mut change = PreferencesChange::default();
change.settings.insert("theme".to_string(), json!("dark"));
change.pins = Some(vec!["local:w1:p1".to_string()]);

let saved = store.set(change, Some(0)).expect("save preferences");
assert_eq!(saved.revision, 1);
assert!(within_retention_budget(&json!({"theme": "dark"}), 256));

let args = vec!["--resume".to_string(), "sess_12345678".to_string()];
assert_eq!(
    stored_session_of_launch("claude", &args).as_deref(),
    Some("sess_12345678")
);

let mut encoder = OutputZstd::new();
let frame = encoder.encode_frame(&"A".repeat(512), TERMINAL_ZSTD_MIN_BYTES);
assert!(matches!(frame, ovis_store_primitives::EncodedOutputFrame::Zstd { .. }));
```
