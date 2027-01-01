use std::sync::OnceLock;

use regex::Regex;

use crate::shared::{
    HashedOverrides, ParsedPrompt, PromptDraft, PromptDraftOption, PromptInternal, PromptKind,
    cached_regex, finish_prompt, own,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustResponder {
    AgyTrust,
    DevinTrust,
}

impl TrustResponder {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgyTrust => "agy-trust",
            Self::DevinTrust => "devin-trust",
        }
    }
}

/// An agent's folder trust as its screen shows it: the folder, the agent's words on it, and its two rows in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderTrust {
    pub folder: String,
    pub note: String,
    pub labels: [String; 2],
    /// The row that trusts the folder (0 or 1); the other one quits the agent.
    pub trust_index: usize,
    /// The row under the agent's cursor, which Enter alone would pick.
    pub selected_index: usize,
}

pub fn folder_trust_prompt(
    agent: &str,
    responder: TrustResponder,
    trust: &FolderTrust,
) -> ParsedPrompt {
    let options = trust
        .labels
        .iter()
        .enumerate()
        .map(|(index, _)| {
            let label = if index == trust.trust_index {
                own("Trust this folder")
            } else {
                own("Cancel (exit)")
            };
            PromptDraftOption::new(label, None)
        })
        .collect();

    finish_prompt(
        agent,
        PromptDraft {
            kind: PromptKind::Approval,
            title: own("Folder access").into(),
            question: own("Trust this folder?").into(),
            body: Some(format!("{}\n{}", trust.folder, trust.note).into()),
            options,
            multi_select: false,
            custom_option_index: None,
            default_option_index: Some(trust.selected_index),
            ..Default::default()
        },
        PromptInternal {
            responder: responder.as_str().to_string(),
            menu_labels: trust.labels.to_vec(),
            selected_index: trust.selected_index as isize,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            ..Default::default()
        },
        HashedOverrides {
            default_option_index: Some(None),
            ..Default::default()
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustRows {
    pub labels: [String; 2],
    pub trust_index: usize,
}

/// The trust row and the quit row, in the screen's order, when the two rows are exactly those.
pub fn trust_rows(labels: &[String]) -> Option<TrustRows> {
    if labels.len() != 2 {
        return None;
    }
    static TRUST_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static QUIT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let trust_re = cached_regex(&TRUST_RE, r"(?i)^Yes\b.*\btrust\b")?;
    let quit_re = cached_regex(&QUIT_RE, r"(?i)^No\b")?;

    let t0 = trust_re.is_match(&labels[0]);
    let t1 = trust_re.is_match(&labels[1]);
    let q0 = quit_re.is_match(&labels[0]);
    let q1 = quit_re.is_match(&labels[1]);

    if t0 && q1 {
        Some(TrustRows {
            labels: [labels[0].clone(), labels[1].clone()],
            trust_index: 0,
        })
    } else if q0 && t1 {
        Some(TrustRows {
            labels: [labels[0].clone(), labels[1].clone()],
            trust_index: 1,
        })
    } else {
        None
    }
}
