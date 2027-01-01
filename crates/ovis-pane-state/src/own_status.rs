use crate::types::SessionSnapshot;

/// What the status hub asks of one agent whose status is read from its own record.
pub trait OwnStatus {
    fn runs(&self, pane_id: &str) -> bool;
    fn tracks(&self, pane_id: &str) -> bool;
    fn apply(&self, snapshot: SessionSnapshot) -> SessionSnapshot;
    fn ended(&mut self, pane_id: &str);
    fn start(&mut self);
    fn background_of(&self, pane_id: &str) -> usize;
}

impl<T: OwnStatus + ?Sized> OwnStatus for Box<T> {
    fn runs(&self, pane_id: &str) -> bool {
        (**self).runs(pane_id)
    }

    fn tracks(&self, pane_id: &str) -> bool {
        (**self).tracks(pane_id)
    }

    fn apply(&self, snapshot: SessionSnapshot) -> SessionSnapshot {
        (**self).apply(snapshot)
    }

    fn ended(&mut self, pane_id: &str) {
        (**self).ended(pane_id);
    }

    fn start(&mut self) {
        (**self).start();
    }

    fn background_of(&self, pane_id: &str) -> usize {
        (**self).background_of(pane_id)
    }
}

pub struct OwnStatusKind<S = Box<dyn OwnStatus>> {
    /// The name `apply` gives its panes.
    pub agent: String,
    pub status: S,
    /// Whether it runs another agent's program in the pane.
    pub wraps: bool,
}

/// The agents that tell their own status, asked together in order.
pub struct OwnStatuses<S = Box<dyn OwnStatus>> {
    kinds: Vec<OwnStatusKind<S>>,
}

impl<S: OwnStatus> OwnStatuses<S> {
    pub fn new(kinds: Vec<OwnStatusKind<S>>) -> Self {
        Self { kinds }
    }

    /// The first wrapping agent that runs in the pane, whether or not its record is read yet.
    pub fn wrapper(&self, pane_id: &str) -> Option<&OwnStatusKind<S>> {
        self.kinds
            .iter()
            .find(|kind| kind.wraps && kind.status.runs(pane_id))
    }

    pub fn wraps(&self, pane_id: &str) -> bool {
        self.wrapper(pane_id).is_some()
    }

    /// Whether any own-status reader tracks the pane's status from its own record.
    pub fn tracks(&self, pane_id: &str) -> bool {
        self.kinds.iter().any(|kind| kind.status.tracks(pane_id))
    }

    pub fn apply(&self, snapshot: SessionSnapshot) -> SessionSnapshot {
        self.kinds
            .iter()
            .fold(snapshot, |applied, kind| kind.status.apply(applied))
    }

    pub fn ended(&mut self, pane_id: &str) {
        for kind in &mut self.kinds {
            kind.status.ended(pane_id);
        }
    }

    pub fn start(&mut self) {
        for kind in &mut self.kinds {
            kind.status.start();
        }
    }
}

pub fn own_statuses<S: OwnStatus>(kinds: Vec<OwnStatusKind<S>>) -> OwnStatuses<S> {
    OwnStatuses::new(kinds)
}
