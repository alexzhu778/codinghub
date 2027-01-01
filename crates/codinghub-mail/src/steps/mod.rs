//! Mail delivery steps (`scripts/mail/steps/*.mjs`).
//!
//! - `m1b`: [`screen`], [`stash`], [`lock`], [`slash_probe`].
//! - `m1e`: [`identity`], [`dispatch`], [`confirm`].

pub mod confirm;
pub mod dispatch;
pub mod identity;
pub mod lock;
pub mod screen;
pub mod slash_probe;
pub mod stash;
pub mod unread_ladder;
