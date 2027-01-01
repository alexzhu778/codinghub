#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! `ovis-herdr-layout`: 1:1 Rust port of Ovis `v0.5.16` `herdr-core` snapshot normalization,
//! layout document engine (`layout-doc`), and layout operations (`layout-ops`).
//!
//! # Quick Start
//!
//! ```rust
//! use ovis_herdr_layout::layout_doc::{
//!     LAYOUT_AREA, LayoutNode, SplitDirection, place, split_leaf,
//! };
//! use ovis_herdr_layout::snapshot::{SnapshotOptions, build_snapshot};
//! use ovis_herdr_layout::types::HcTerminal;
//!
//! # fn main() -> Result<(), ovis_herdr_layout::LayoutError> {
//! let t1 = HcTerminal::live("t1", "/work/api");
//! let t2 = HcTerminal::live("t2", "/work/api");
//! let snapshot = build_snapshot(&[t1, t2], None, "0.1.23", SnapshotOptions::default());
//! assert_eq!(snapshot.panes.len(), 2);
//!
//! let root = LayoutNode::leaf("t1");
//! let split = split_leaf(&root, "t1", "t2", SplitDirection::Right)
//!     .ok_or_else(|| ovis_herdr_layout::LayoutError::pane_not_found("t1"))?;
//! let placed = place(&split, LAYOUT_AREA);
//! assert_eq!(placed.panes[0].rect.width, 500);
//! assert_eq!(placed.panes[1].rect.x, 500);
//! # Ok(())
//! # }
//! ```

pub mod agent;
pub mod error;
pub mod js_blank;
pub mod layout_doc;
pub mod layout_ops;
pub mod snapshot;
pub mod types;

pub use error::LayoutError;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub mod _readme_doctest {}
