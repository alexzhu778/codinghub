use std::collections::HashSet;
use std::hash::Hash;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttachmentKind {
    Pty,
    Mirror,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenAttachment<Client, AttachId = u64, ProcessId = u64>
where
    Client: Eq + Hash,
{
    pub id: AttachId,
    pub clients: HashSet<Client>,
    pub ready: bool,
    pub held: bool,
    pub process: ProcessId,
    pub kind: AttachmentKind,
    pub cols: u32,
}

pub struct SeenSighting<'a, Client, AttachId = u64, ProcessId = u64, ClaimId = u64>
where
    Client: Eq + Hash,
{
    pub attachment: Option<&'a SeenAttachment<Client, AttachId, ProcessId>>,
    pub process: Option<ProcessId>,
    pub claim: Option<ClaimId>,
    pub member: bool,
}

pub struct CurrentSighting<'a, Client, AttachId = u64, ProcessId = u64, ClaimId = u64>
where
    Client: Eq + Hash,
{
    pub attachment: Option<&'a SeenAttachment<Client, AttachId, ProcessId>>,
    pub claim: Option<ClaimId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SightingFacts {
    pub attached: bool,
    /// The connection was in the attachment it saw: what it typed belongs to that attach.
    pub origin: bool,
    pub same_attachment: bool,
    /// The seen attachment still runs the session seen: no retry, take-over or handoff replaced it.
    pub same_pty: bool,
    pub same_claim: bool,
    pub claimed: bool,
    pub member: bool,
    pub ready: bool,
    pub held: bool,
    pub current_held: bool,
    pub mirror: bool,
    pub cols: Option<u32>,
}

pub fn sighting_facts<Client, AttachId, ProcessId, ClaimId>(
    seen: &SeenSighting<'_, Client, AttachId, ProcessId, ClaimId>,
    now: &CurrentSighting<'_, Client, AttachId, ProcessId, ClaimId>,
    client: &Client,
) -> SightingFacts
where
    Client: Eq + Hash,
    AttachId: PartialEq,
    ProcessId: PartialEq,
    ClaimId: PartialEq,
{
    let same_attachment = match (now.attachment, seen.attachment) {
        (Some(a), Some(b)) => a.id == b.id,
        (None, None) => true,
        _ => false,
    };
    let same_pty = match (seen.attachment, &seen.process) {
        (Some(a), Some(p)) => &a.process == p,
        (None, None) => true,
        _ => false,
    };
    SightingFacts {
        attached: now.attachment.is_some(),
        origin: seen.member,
        same_attachment,
        same_pty,
        same_claim: now.claim == seen.claim,
        claimed: now.claim.is_some(),
        member: seen.attachment.is_some_and(|a| a.clients.contains(client)),
        ready: seen.attachment.is_some_and(|a| a.ready),
        held: seen.attachment.is_some_and(|a| a.held),
        current_held: now.attachment.is_some_and(|a| a.held),
        mirror: seen
            .attachment
            .is_some_and(|a| a.kind == AttachmentKind::Mirror),
        cols: seen.attachment.map(|a| a.cols),
    }
}

/// Whether typing taken while the connection saw the pane may still be written.
pub fn same_origin(facts: &SightingFacts) -> bool {
    if facts.origin {
        facts.same_attachment && facts.member
    } else {
        !facts.attached
    }
}

pub mod typing_guards {
    use super::{same_origin, SightingFacts};

    pub fn herdr_typing(facts: &SightingFacts) -> bool {
        facts.same_claim && same_origin(facts)
    }

    /// Typing queued behind a message into the attach's pty: the same pty, still ready and this bridge's.
    pub fn queued_typing(facts: &SightingFacts) -> bool {
        facts.same_attachment
            && facts.same_pty
            && facts.same_claim
            && facts.member
            && facts.ready
            && !facts.held
    }

    /// Keys: a chord pressed in an attach goes to that attach while it is ready; keys pressed with none, to a pane no other bridge holds.
    pub fn keys(facts: &SightingFacts) -> bool {
        !facts.current_held
            && (!facts.origin
                || (facts.same_attachment
                    && facts.same_pty
                    && facts.ready
                    && facts.same_claim
                    && facts.member))
    }

    /// A mirrored pane's secret: the same attach and session, still this connection's.
    pub fn mirror_secret(facts: &SightingFacts) -> bool {
        facts.same_attachment && facts.same_pty && facts.same_claim && facts.member
    }

    /// A pending message's lease, once its terminal is not held: the same attach and session, still claimed, joined and ready.
    pub fn pending_lease(facts: &SightingFacts) -> bool {
        facts.same_attachment && facts.same_pty && facts.claimed && facts.member && facts.ready
    }
}

/// Whether `text` is nothing but mouse reports (SGR or default CSI M + 3 chars).
pub fn is_mouse_report(text: &str) -> bool {
    static MOUSE_REPORTS: OnceLock<Option<Regex>> = OnceLock::new();
    MOUSE_REPORTS
        .get_or_init(|| Regex::new(r"^(?:\x1b\[<[0-9]+;[0-9]+;[0-9]+[Mm]|\x1b\[M(?s:.){3})+$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(text))
}

/// Whether `text` is nothing but the terminal's own answers to what its attach asked.
pub fn is_terminal_reply(text: &str) -> bool {
    static TERMINAL_REPLIES: OnceLock<Option<Regex>> = OnceLock::new();
    TERMINAL_REPLIES
        .get_or_init(|| {
            Regex::new(
                r"^(?:\x1b\]1[012];[^\x07\x1b\r\n?]*(?:\x07|\x1b\\)|\x1b\[6;[0-9]+;[0-9]+t|\x1b\[\?[0-9;]*c|\x1b\[[IO])+$",
            )
            .ok()
        })
        .as_ref()
        .is_some_and(|re| re.is_match(text))
}
