# `ovis-file-view-edit`

Ovis `v0.5.16` 文件浏览（`file-view.ts`）与原子文本编辑（`file-edit.ts`）模块的 1:1 纯安全 Rust（`#![forbid(unsafe_code)]`）移植。

## 做什么 / 不做什么

**做什么：**
- **路径解析与安全边界（`file_view`）**：支持绝对路径、`~`、相对路径与跨平台 Win32/UNC 共享拦截；按目录边界校验并防符号链接逃逸、TOCTOU 替换与 `.git` 访问；支持 Unicode NFC/NFD 等价查找、目录/Git 索引定位、`MIME`/`FileKind` 嗅探、HTTP `Range` 解析、沙箱化 HTML 本地资源内联以及按渲染周期授时的媒体流式响应。
- **原子安全文本编辑（`file_edit`）**：限制在指定 pane 根目录内的 UTF-8 文本读取与原子写入，提供 SHA-256 修订版冲突检测、UTF-8 BOM 与 LF/CRLF 行尾保留、只读/硬链接/混合行尾/超大文件拒绝，以及 Linux `/proc/self/fd` 描述符锚定临时文件原子重命名。

**不做什么：**
- 不启动 HTTP 服务器、不管理网络套接字或用户鉴权会话（仅提供无状态的请求策略判断与响应构造）。
- 不支持在无法证明描述符真实路径的平台（如 Win32）执行原子文本保存（显式返回 `FileEditError::UnsupportedPlatform`）。
- 不允许静默忽略越界、冲突或 I/O 错误。

## 主要输入与返回值

| 模块 | 核心函数 | 主要输入 | 返回值 |
| --- | --- | --- | --- |
| `file_view` | `resolve_file_path`, `resolve_file_path_with` | `raw: &str`, `cwd: Option<&str>`, `rules: &PathRules` | `Option<String>` |
| `file_view` | `file_info`, `file_info_checked` | `path: &str` | `Option<FileInfo>` / `Result<FileInfo, FileViewError>` |
| `file_view` | `locate_file`, `locate_file_in_folder`, `find_file` | `requested: &str`, `cwd`/`folder` | `Option<LocatedFile>` |
| `file_view` | `open_authorized` | `path: &str`, `roots: &[String]`, `allow_leaf_link: bool` | `Result<AuthorizedFile, FileViewError>` |
| `file_view` | `byte_range`, `file_headers`, `page_with_local_files`, `file_response` | 路径/`FileInfo`/请求头/`PageMediaStore` | `ByteRange` / `FileHeaders` / `FileResponse` |
| `file_edit` | `text_edit_allowed` | `access: &Access`, `bridge: bool`, `proxied: bool` | `bool` |
| `file_edit` | `read_editable_text` | `raw_path: &str`, `cwd: &str` | `Result<EditableText, FileEditError>` |
| `file_edit` | `save_editable_text` | `raw_path: &str`, `cwd: &str`, `revision: &str`, `text: &str` | `Result<TextSaved, FileEditError>` |

## 错误类型列表

- **`FileViewError`**（`thiserror` 枚举）：`EmptyPath`、`OutsideBoundary`、`SymlinkEscape`、`WindowsShareBlocked`、`NotFound`、`NotRegularFile`、`InvalidDescriptor`、`FileChanged`、`InvalidRange`、`SizeLimitExceeded`、`UnexpectedEof`、`UnsupportedPlatform`、`Io`
- **`FileEditError`**（`thiserror` 枚举，附带 `.status()` HTTP 状态码与 `.code()` 机器码）：`MissingPath` (400)、`InvalidText` (400)、`InvalidRevision` (400)、`OutsidePane` (403)、`NotWritable` (403)、`LinkedFile` (403)、`NotFound` (404)、`StaleRevision` (409，携带最新 `revision`)、`TooLarge` (413)、`NotText` (415)、`MixedLineEndings` (415)、`AttributePreservationFailed` (500)、`UnsupportedPlatform` (501)、`View`、`Io`

## 前置条件

- Rust `1.94.1`（Edition 2024），无 `unsafe` 代码、无 `build.rs`、无需联网。
- 所有本地路径均由调用方显式注入；在 Linux 上 `open_authorized` 与 `save_editable_text` 依赖 `/proc/self/fd` 以防路径竞态。

## 最小可运行示例

```rust
use std::fs;
use ovis_file_view_edit::{
    FileEditError, FileKind, file_info_checked, read_editable_text, save_editable_text,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!(
        "ovis-file-view-edit-doc-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let cwd = dir.to_string_lossy().into_owned();

    let note = dir.join("note.md");
    fs::write(&note, "hello\r\nworld\r\n")?;

    // 1. 浏览文件元信息
    let info = file_info_checked(&note.to_string_lossy())?;
    assert_eq!(info.kind, FileKind::Text);

    // 2. 读取可编辑文本（自动规范为 LF 并返回 SHA-256 修订号）
    let opened = read_editable_text("note.md", &cwd)?;
    assert_eq!(opened.text, "hello\nworld\n");

    // 3. 基于修订号原子保存（保留原 CRLF 行尾），过期修订号触发 409 冲突
    let saved = save_editable_text("note.md", &cwd, &opened.revision, "updated\nworld\n")?;
    assert_ne!(saved.revision, opened.revision);
    assert_eq!(fs::read(&note)?, b"updated\r\nworld\r\n");

    let conflict = save_editable_text("note.md", &cwd, &opened.revision, "stale\n");
    assert!(matches!(conflict, Err(FileEditError::StaleRevision { .. })));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
```
