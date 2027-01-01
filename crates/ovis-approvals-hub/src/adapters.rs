//! Port of `server/approvals/adapters.ts` (pruned to the 9 supported Ovis engines).
//!
//! Keeps ONLY `claudeApprovals`, `piApprovals`, and `ompApprovals` (reusing `pi` and `omp`
//! directly from `ovis-approvals-ext`). Prunes `cmdApprovals`, `copilotApprovals`, and
//! `omoApprovals`.

use std::path::Path;
use std::sync::Arc;

use ovis_approvals_ext::extension::{ContextUsageResult, ExtensionApprovalAdapter};
use ovis_approvals_ext::omp::omp_approvals;
use ovis_approvals_ext::pi::pi_approvals;
use ovis_copilot_ops_and_skills::approvals::{
    ApprovalAdapter as CopilotInnerAdapter, COPILOT_APPROVALS, CopilotApprovalAdapter,
    CopilotSessionEvent, CopilotTurnEvent,
};
use serde_json::Value;

use crate::claude::claude_approvals;
use crate::error::ApprovalHubError;
use crate::hub::{
    ApprovalAdapter, ApprovalDecision, ApprovalRequest, ConversationDeltaEvent, HookCommand,
    QuestionAnswer, SessionEvent, TurnEvent,
};

/// Canonical adapter kinds registered in [`approval_adapters`] (D-083: `claude`, `pi`, `omp`, `copilot`).
pub const APPROVAL_ADAPTER_KINDS: [&str; 4] = ["claude", "pi", "omp", "copilot"];

/// Adapts an [`ExtensionApprovalAdapter`] from `ovis-approvals-ext` (`pi`, `omp`) to [`ApprovalAdapter`].
#[derive(Clone, Copy)]
pub struct ExtensionHubAdapter {
    inner: ExtensionApprovalAdapter,
}

impl ExtensionHubAdapter {
    #[must_use]
    pub const fn new(inner: ExtensionApprovalAdapter) -> Self {
        Self { inner }
    }

    #[must_use]
    pub const fn inner(&self) -> ExtensionApprovalAdapter {
        self.inner
    }
}

impl ApprovalAdapter for ExtensionHubAdapter {
    fn kind(&self) -> &str {
        self.inner.kind
    }

    fn supports(&self, version: &str) -> bool {
        self.inner.supports(version)
    }

    fn launch_args(
        &self,
        args: Option<&[String]>,
        hook: &HookCommand,
        dir: &Path,
        _cwd: Option<&Path>,
    ) -> Result<Option<Vec<String>>, ApprovalHubError> {
        Ok(self.inner.launch_args(args, hook, dir)?)
    }

    fn to_card(&self, event: &Value) -> Option<ApprovalRequest> {
        let req = self.inner.to_card(event)?;
        Some(ApprovalRequest::simple(req.command, req.description))
    }

    fn context(&self, event: &Value) -> Option<ContextUsageResult> {
        self.inner.context(event)
    }

    fn delta(&self, event: &Value) -> Option<ConversationDeltaEvent> {
        self.inner.delta(event)
    }

    fn decision(&self, label: &str) -> Option<ApprovalDecision> {
        self.inner.decision(label)
    }

    fn to_answer(
        &self,
        decision: Option<ApprovalDecision>,
        _answered: Option<&QuestionAnswer>,
    ) -> String {
        self.inner.to_answer(decision)
    }
}

/// Returns the `pi` approval adapter backed by `ovis-approvals-ext`.
#[must_use]
pub const fn pi_hub_adapter() -> ExtensionHubAdapter {
    ExtensionHubAdapter::new(pi_approvals())
}

/// Returns the `omp` approval adapter backed by `ovis-approvals-ext`.
#[must_use]
pub const fn omp_hub_adapter() -> ExtensionHubAdapter {
    ExtensionHubAdapter::new(omp_approvals())
}

/// Adapts [`CopilotApprovalAdapter`] from `ovis-copilot-ops-and-skills` to [`ApprovalAdapter`].
#[derive(Clone, Copy, Default)]
pub struct CopilotHubAdapter {
    inner: CopilotApprovalAdapter,
}

impl CopilotHubAdapter {
    #[must_use]
    pub const fn new(inner: CopilotApprovalAdapter) -> Self {
        Self { inner }
    }
}

impl ApprovalAdapter for CopilotHubAdapter {
    fn kind(&self) -> &str {
        self.inner.kind()
    }

    fn told_only(&self) -> bool {
        self.inner.told_only()
    }

    fn supports(&self, version: &str) -> bool {
        self.inner.supports(version)
    }

    fn launch_args(
        &self,
        args: Option<&[String]>,
        hook: &HookCommand,
        dir: &Path,
        _cwd: Option<&Path>,
    ) -> Result<Option<Vec<String>>, ApprovalHubError> {
        let out = self
            .inner
            .launch_args(args, hook, dir)
            .map_err(|err| ApprovalHubError::Io {
                path: dir.to_path_buf(),
                source: std::io::Error::other(err.to_string()),
            })?;
        Ok(Some(out))
    }

    fn to_card(&self, event: &Value) -> Option<ApprovalRequest> {
        let req = self.inner.to_card(event)?;
        Some(ApprovalRequest::simple(req.command, req.description))
    }

    fn turn(&self, event: &Value) -> Option<TurnEvent> {
        match self.inner.turn(event)? {
            CopilotTurnEvent::Began { prompt } => Some(TurnEvent::Began { prompt }),
            CopilotTurnEvent::Ended { prompt, transcript } => Some(TurnEvent::Ended {
                prompt,
                failed: None,
                transcript,
            }),
        }
    }

    fn session(&self, event: &Value) -> Option<SessionEvent> {
        match self.inner.session(event)? {
            CopilotSessionEvent::Session { session } => Some(SessionEvent::Session { session }),
            CopilotSessionEvent::Ended { ended } => Some(SessionEvent::Ended {
                ended: Some(ended),
            }),
        }
    }

    fn decision(&self, label: &str) -> Option<ApprovalDecision> {
        self.inner.decision(label)
    }

    fn to_answer(
        &self,
        decision: Option<ApprovalDecision>,
        _answered: Option<&QuestionAnswer>,
    ) -> String {
        self.inner.to_answer(decision).to_owned()
    }
}

/// Returns the `copilot` approval adapter backed by `ovis-copilot-ops-and-skills`.
#[must_use]
pub const fn copilot_hub_adapter() -> CopilotHubAdapter {
    CopilotHubAdapter::new(COPILOT_APPROVALS)
}

/// Every supported agent whose launch gets Ovis's hook (`APPROVAL_ADAPTERS` in `adapters.ts`:
/// `claude`, `pi`, `omp`, `copilot`).
#[must_use]
pub fn approval_adapters() -> Vec<Arc<dyn ApprovalAdapter>> {
    vec![
        Arc::new(claude_approvals()),
        Arc::new(pi_hub_adapter()),
        Arc::new(omp_hub_adapter()),
        Arc::new(copilot_hub_adapter()),
    ]
}
