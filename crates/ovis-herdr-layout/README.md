# `ovis-herdr-layout`

Ovis `v0.5.16` `herdr-core` 快照归一化与布局引擎（`snapshot.ts`、`layout-doc.ts`、`layout-ops.ts`）的 1:1 Rust 移植实现。

## 做什么 / 不做什么

- **做什么**：
  - 将 `herdr-core` 终端列表与布局文档归一化为前端消费的 `SessionSnapshot`（工作区、标签页、分屏几何矩形、焦点/缩放/穿透状态、Agent 身份与状态聚合、worktree 元数据及登出告警）。
  - 解析、校验、持久化与修复 `ovis-layout`（`schema: 1`）布局文档，执行分屏、重排、交换、比例调整、方向缩放、邻格查找等纯函数布局树变换。
  - 提供面向 `HcClient` 抽象接口的布局编辑引擎与冲突单次重试机制（`edit_layout`、`LayoutStore`），并内置 9 引擎目录（`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`）。
- **不做什么**：
  - 不发起任何网络连接，不包含真实 WebSocket/RPC 客户端或 PTY 进程管理。
  - 不包含非 9 引擎范围的专用识别分支（未支持的外部引擎统一裁剪或走通用兜底）。
  - 不包含 `unsafe` 代码、不依赖 `build.rs`，也不假定固定宿主路径（文件读写路径由调用方注入）。

## 主要输入与返回值

| 子模块 | 核心入口 | 主要输入 | 返回值 |
| --- | --- | --- | --- |
| `snapshot` | `build_snapshot`, `process_info_of`, `key_bytes` | `&[HcTerminal]`, `Option<&Value>` (layout doc), `core_version: &str`, `SnapshotOptions` | `SessionSnapshot`, `Option<PaneProcessInfo>`, `Option<Vec<u8>>` |
| `layout_doc` | `parse_ovis_layout`, `parse_ovis_layout_checked`, `reconcile`, `split_leaf`, `resize_leaf`, `place`, `load_ovis_layout_file`, `save_ovis_layout_file` | `&Value` / `&OvisLayoutDoc` / `&LayoutNode` / `&Path`, 终端 ID、方向、比例 | `Option<OvisLayoutDoc>` / `Result<OvisLayoutDoc, LayoutError>` / `PlacedLayout` |
| `layout_ops` | `split_edit`, `move_beside_edit`, `swap_edit`, `resize_edit`, `close_targets`, `edit_layout`, `LayoutStore` | `&OvisLayoutDoc`, `&[HcTerminal]`, `&mut impl HcClient`, 操作参数 | `LayoutEditOutcome` / `Result<OvisLayoutDoc, LayoutError>` / `Result<SessionSnapshot, LayoutError>` |

## 错误类型（`LayoutError`）

- `InvalidParams(String)`：空终端列表、空名称、越界索引或非法输入参数。
- `Io(std::io::Error)` / `Json(serde_json::Error)`：本地布局文件读写或 JSON 解析失败。
- `InvalidLayout(String)`：布局文档非对象、Schema 版本不匹配或内部结构损坏。
- `PaneNotFound(String)` / `TabNotFound(String)` / `WorkspaceNotFound(String)`：目标面板、标签页或工作区不存在。
- `Unsupported(String)`：当前布局文档属于桌面端或其他宿主所有，拒绝由服务端覆盖。
- `WorkspaceGroupCloseRequired(String)`：关闭 worktree 工作区的受保护标签页时需使用工作区组关闭。
- `Conflict(String)`：并发写入冲突且自动重试后仍失败。
- `LayoutNotSaved(String)` / `PaneNotMoved(String)` / `Core(String)` / `Internal(String)`：持久化失败、移动未生效或底层客户端错误。

## 前置条件

- Rust 工具链（edition 2021，无 `unsafe`，生产代码禁用 `unwrap`/`expect`/`panic`）。
- 调用 `load_ovis_layout_file` / `save_ovis_layout_file` 时需由调用方提供可写路径（如临时目录）。

## 最小可运行示例

```rust
use ovis_herdr_layout::layout_doc::{
    LAYOUT_AREA, LayoutNode, SplitDirection, place, split_leaf,
};
use ovis_herdr_layout::snapshot::{SnapshotOptions, build_snapshot};
use ovis_herdr_layout::types::HcTerminal;

fn main() -> Result<(), ovis_herdr_layout::LayoutError> {
    let t1 = HcTerminal::live("t1", "/work/app");
    let t2 = HcTerminal::live("t2", "/work/app");

    let root = LayoutNode::leaf("t1");
    let split = split_leaf(&root, "t1", "t2", SplitDirection::Right)
        .ok_or_else(|| ovis_herdr_layout::LayoutError::pane_not_found("t1"))?;
    let placed = place(&split, LAYOUT_AREA);
    assert_eq!(placed.panes[0].rect.width, 500);
    assert_eq!(placed.panes[1].rect.x, 500);

    let snap = build_snapshot(&[t1, t2], None, "0.1.23", SnapshotOptions::default());
    assert_eq!(snap.workspaces.len(), 1);
    assert_eq!(snap.panes.len(), 2);
    Ok(())
}
```
