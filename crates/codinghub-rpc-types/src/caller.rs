//! Core-verified caller identity (`contract.md` Erratum 15, `C1410`–`C1412`).
//!
//! Identity MUST be resolved and verified **once** inside `codinghub-core`
//! (from `pid` + `/proc` ancestor chain + live `herdr` terminals + `roster.md`).
//! Downstream crates (`codinghub-mail`, `codinghub-lifecycle`, `codinghub-subcli`,
//! `codinghub-scaffold`) receive `Option<&VerifiedCaller>` / `&VerifiedCaller`
//! and MUST NOT inspect `HC_TERMINAL_ID`, `/proc`, or assume "missing == human".
//!
//! [`VerifiedCaller`] intentionally does **not** implement `Default` so no
//! crate can accidentally fabricate an empty/human identity.

use crate::error::{CoreRpcError, codes};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Authoritative caller identity verified once by `codinghub-core`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedCaller {
    /// Seat name (unique member key in `ledger/roster.md`), when matched.
    pub seat: Option<String>,
    /// Position (`leader` | `architect` | `supervisor` | `verifier`), when matched.
    pub position: Option<String>,
    /// `true` ONLY when verified by core as host human:
    /// not a seat, not inside an `hc` terminal, not inside a `subcli` job,
    /// and not an external caller.
    pub is_host_human: bool,
    /// `true` when invoked from inside a `subcli` job (nested execution).
    pub is_subcli: bool,
    /// Active `subcli` job id when `is_subcli` is `true`.
    pub subcli_job: Option<String>,
    /// Active `subcli` slot name when `is_subcli` is `true`.
    pub subcli_name: Option<String>,
    /// Matched `hc` terminal address, if any (even when unmapped in roster).
    pub hc_term: Option<String>,
    /// Caller working directory. Relative paths MUST resolve against this
    /// directory — never against the daemon's own current directory.
    pub cwd: PathBuf,
    /// Validated project root resolved by core, if any.
    pub project_root: Option<PathBuf>,
    /// `true` for external callers (never treated as host human or local seat).
    pub is_external: bool,
    /// Provenance label from the core resolver (`explicit`, `env`, `roster_term`,
    /// `cwd_registry`, `cwd_prefix`, `unresolved`, `external`, ...).
    pub source: String,
    /// Verified caller process PID, if supplied.
    pub pid: Option<u32>,
    /// Normalized caller language (`"zh"` or `"en"`), if supplied.
    pub lang: Option<String>,
}

impl VerifiedCaller {
    /// `true` when this caller is a verified local `leader` (not subcli/external).
    pub fn is_leader(&self) -> bool {
        !self.is_subcli && !self.is_external && self.position.as_deref() == Some("leader")
    }

    /// `true` when this caller is a verified local `architect` (not subcli/external).
    pub fn is_architect(&self) -> bool {
        !self.is_subcli && !self.is_external && self.position.as_deref() == Some("architect")
    }

    /// `true` when this caller is a verified local `supervisor` (not subcli/external).
    pub fn is_supervisor(&self) -> bool {
        !self.is_subcli && !self.is_external && self.position.as_deref() == Some("supervisor")
    }

    /// `true` when this caller is a verified local `verifier` (not subcli/external).
    pub fn is_verifier(&self) -> bool {
        !self.is_subcli && !self.is_external && self.position.as_deref() == Some("verifier")
    }

    /// `true` when this caller is a verified host `human` (not subcli/external/hc/seat).
    pub fn is_verified_host_human(&self) -> bool {
        self.is_host_human
            && !self.is_subcli
            && !self.is_external
            && self.hc_term.is_none()
            && self.seat.is_none()
            && self.position.is_none()
    }

    /// Whether this caller may mutate `ledger/decisions.md`.
    pub fn can_write_decision(&self, roster_has_architect: bool) -> bool {
        if self.is_subcli || self.is_external {
            return false;
        }
        self.is_verified_host_human()
            || self.is_leader()
            || (self.is_architect() && roster_has_architect)
    }

    /// Display/owner identity label (seat name, else `"human"` for verified host
    /// human, else position, else `"unknown"`).
    pub fn owner_label(&self) -> &str {
        if let Some(seat) = self.seat.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return seat;
        }
        if self.is_verified_host_human() {
            return "human";
        }
        if let Some(pos) = self.position.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return pos;
        }
        "unknown"
    }

    /// Rejects callers running inside a `subcli` job with `SUBCLI_FORBIDDEN` (exit 2).
    pub fn require_not_subcli(&self) -> Result<(), CoreRpcError> {
        if self.is_subcli {
            return Err(CoreRpcError::new(
                codes::SUBCLI_FORBIDDEN,
                "subcli 子任务内禁止调用宿主协作命令（SUBCLI_FORBIDDEN）",
                2,
            ));
        }
        Ok(())
    }

    /// Returns the validated project root or `PROJECT_NOT_FOUND` (exit 3).
    pub fn require_project_root(&self) -> Result<&Path, CoreRpcError> {
        self.project_root.as_deref().ok_or_else(|| {
            CoreRpcError::new(
                codes::PROJECT_NOT_FOUND,
                "无法解析调用方所属项目根，请传 projectRoot 或设置 CODINGHUB_PROJECT_ROOT",
                3,
            )
        })
    }

    /// Resolves `raw` against the caller's working directory (`self.cwd`).
    /// Absolute paths are returned unchanged; relative paths fail with
    /// `INVALID_PARAMS` if `self.cwd` is empty (never falls back to daemon cwd).
    pub fn resolve_path_checked(&self, raw: &str) -> Result<PathBuf, CoreRpcError> {
        let p = Path::new(raw);
        if p.is_absolute() {
            return Ok(p.to_path_buf());
        }
        if self.cwd.as_os_str().is_empty() {
            return Err(CoreRpcError::new(
                codes::INVALID_PARAMS,
                format!("相对路径 \"{raw}\" 需要调用方提供 cwd，拒绝回退到服务当前目录"),
                2,
            ));
        }
        Ok(self.cwd.join(p))
    }
}

/// Guard helper for downstream crates: rejects `None` with `CALLER_UNVERIFIED` (exit 4).
pub fn require_verified_caller(caller: Option<&VerifiedCaller>) -> Result<&VerifiedCaller, CoreRpcError> {
    caller.ok_or_else(|| {
        CoreRpcError::new(
            codes::CALLER_UNVERIFIED,
            "缺少核心已验证的调用者身份（VerifiedCaller），拒绝执行",
            4,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(seat: Option<&str>, position: Option<&str>, is_host_human: bool, is_subcli: bool, is_external: bool, hc_term: Option<&str>, cwd: &str) -> VerifiedCaller {
        VerifiedCaller {
            seat: seat.map(str::to_string),
            position: position.map(str::to_string),
            is_host_human,
            is_subcli,
            subcli_job: if is_subcli { Some("subcli1-x".into()) } else { None },
            subcli_name: None,
            hc_term: hc_term.map(str::to_string),
            cwd: PathBuf::from(cwd),
            project_root: Some(PathBuf::from("/proj")),
            is_external,
            source: "test".into(),
            pid: Some(1234),
            lang: Some("en".into()),
        }
    }

    #[test]
    fn role_and_decision_guards() {
        let human = mk(None, None, true, false, false, None, "/caller");
        assert!(human.is_verified_host_human());
        assert!(human.can_write_decision(false));
        assert_eq!(human.owner_label(), "human");

        let leader = mk(Some("leader"), Some("leader"), false, false, false, Some("t1"), "/caller");
        assert!(leader.is_leader());
        assert!(!leader.is_verified_host_human());
        assert!(leader.can_write_decision(false));

        let arch = mk(Some("architect"), Some("architect"), false, false, false, Some("t2"), "/caller");
        assert!(arch.is_architect());
        assert!(arch.can_write_decision(true));
        assert!(!arch.can_write_decision(false));

        let sup = mk(Some("supervisor"), Some("supervisor"), false, false, false, Some("t3"), "/caller");
        assert!(sup.is_supervisor());
        assert!(!sup.can_write_decision(true));

        let sub = mk(Some("leader"), Some("leader"), false, true, false, Some("t1"), "/caller");
        assert!(!sub.is_leader());
        assert!(!sub.can_write_decision(true));
        assert_eq!(sub.require_not_subcli().unwrap_err().exit_code, 2);

        let ext = mk(None, None, true, false, true, None, "/caller");
        assert!(!ext.is_verified_host_human());
        assert!(!ext.can_write_decision(true));

        let unmapped_hc = mk(None, None, true, false, false, Some("t9"), "/caller");
        assert!(!unmapped_hc.is_verified_host_human());
    }

    #[test]
    fn resolve_path_uses_caller_cwd_never_daemon() {
        let c = mk(None, None, true, false, false, None, "/caller/dir");
        assert_eq!(c.resolve_path_checked("notes/d.md").unwrap(), PathBuf::from("/caller/dir/notes/d.md"));
        assert_eq!(c.resolve_path_checked("/abs/d.md").unwrap(), PathBuf::from("/abs/d.md"));
        let empty = mk(None, None, true, false, false, None, "");
        assert_eq!(empty.resolve_path_checked("notes/d.md").unwrap_err().code, codes::INVALID_PARAMS);
        assert_eq!(require_verified_caller(None).unwrap_err().code, codes::CALLER_UNVERIFIED);
    }
}
