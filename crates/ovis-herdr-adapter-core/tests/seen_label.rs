use std::cell::RefCell;
use std::collections::HashMap;

use indexmap::IndexMap;
use ovis_herdr_adapter_core::{HcError, SeenHcClient, SeenMarker, SEEN_LABEL};
use ovis_herdr_layout::types::HcTerminal;

#[derive(Default)]
struct MockSeenHc {
    terminals: RefCell<HashMap<String, HcTerminal>>,
    label_calls: RefCell<Vec<(String, IndexMap<String, String>)>>,
    fail_label: RefCell<bool>,
}

impl MockSeenHc {
    fn insert(&self, addr: &str, state: &str, turn: Option<u64>, seen: Option<&str>) {
        let mut t = HcTerminal::live(addr, "/work");
        t.state = state.to_owned();
        t.turn = turn;
        if let Some(s) = seen {
            let mut labels = IndexMap::new();
            labels.insert(SEEN_LABEL.to_owned(), s.to_owned());
            t.labels = Some(labels);
        }
        self.terminals.borrow_mut().insert(addr.to_owned(), t);
    }

    fn calls(&self) -> Vec<(String, IndexMap<String, String>)> {
        self.label_calls.borrow().clone()
    }
}

impl SeenHcClient for MockSeenHc {
    fn terminal_get(&self, terminal: &str) -> Result<HcTerminal, HcError> {
        self.terminals
            .borrow()
            .get(terminal)
            .cloned()
            .ok_or_else(|| HcError::reply("not_found", format!("no terminal {terminal}")))
    }

    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), HcError> {
        if *self.fail_label.borrow() {
            return Err(HcError::new("closed", "connection closed"));
        }
        self.label_calls
            .borrow_mut()
            .push((terminal.to_owned(), labels.clone()));
        if let Some(t) = self.terminals.borrow_mut().get_mut(terminal) {
            let map = t.labels.get_or_insert_with(IndexMap::new);
            for (k, v) in labels {
                map.insert(k.clone(), v.clone());
            }
        }
        Ok(())
    }
}

#[test]
fn observe_caps_seen_label_at_reported_turn() {
    let mut marker = SeenMarker::new();
    let mut labels = IndexMap::new();
    labels.insert(SEEN_LABEL.to_owned(), "9".to_owned());
    marker.observe("t1", 4, Some(&labels));
    assert_eq!(marker.known_read("t1"), Some(4));

    // Observing a lower turn never lowers the watermark.
    labels.insert(SEEN_LABEL.to_owned(), "2".to_owned());
    marker.observe("t1", 2, Some(&labels));
    assert_eq!(marker.known_read("t1"), Some(4));
}

#[test]
fn mark_writes_seen_label_and_skips_redundant_writes() {
    let hc = MockSeenHc::default();
    hc.insert("t1", "live", Some(3), None);
    let mut marker = SeenMarker::new();

    assert!(marker.mark(&hc, "t1", false, None).unwrap());
    assert_eq!(marker.known_read("t1"), Some(3));
    assert_eq!(hc.calls().len(), 1);
    assert_eq!(
        hc.calls()[0].1.get(SEEN_LABEL).map(String::as_str),
        Some("3")
    );

    // Second mark at same turn without `again` does not write.
    assert!(!marker.mark(&hc, "t1", false, None).unwrap());
    assert_eq!(hc.calls().len(), 1);
}

#[test]
fn mark_with_again_rewrites_when_core_label_was_lowered() {
    let hc = MockSeenHc::default();
    hc.insert("t1", "live", Some(5), Some("5"));
    let mut marker = SeenMarker::new();
    // First mark sees core already at 5: no label call, but watermark raised.
    assert!(!marker.mark(&hc, "t1", false, None).unwrap());
    assert_eq!(marker.known_read("t1"), Some(5));
    assert!(hc.calls().is_empty());

    // Another client marked unread (herdr.seen = 4); `again = true` re-raises it.
    hc.insert("t1", "live", Some(5), Some("4"));
    assert!(marker.mark(&hc, "t1", true, None).unwrap());
    assert_eq!(hc.calls().len(), 1);
    assert_eq!(
        hc.calls()[0].1.get(SEEN_LABEL).map(String::as_str),
        Some("5")
    );
}

#[test]
fn mark_with_looked_caps_at_looked_turn() {
    let hc = MockSeenHc::default();
    hc.insert("t1", "live", Some(7), Some("2"));
    let mut marker = SeenMarker::new();

    assert!(marker.mark(&hc, "t1", false, Some(4)).unwrap());
    assert_eq!(marker.known_read("t1"), Some(4));
    assert_eq!(
        hc.calls()[0].1.get(SEEN_LABEL).map(String::as_str),
        Some("4")
    );
}

#[test]
fn finish_mark_skips_when_in_flight_observe_advanced_past_turn() {
    let hc = MockSeenHc::default();
    hc.insert("t1", "live", Some(3), Some("1"));
    let mut marker = SeenMarker::new();

    let asked = marker.known_read("t1");
    let record = hc.terminal_get("t1").unwrap();

    // Simulate an event arriving while terminal.get was in flight marking turn 5 read.
    let mut labels = IndexMap::new();
    labels.insert(SEEN_LABEL.to_owned(), "5".to_owned());
    marker.observe("t1", 5, Some(&labels));

    // Even with `again = true`, the newer observed read stands.
    assert!(!marker
        .finish_mark(&hc, "t1", asked, &record, true, None)
        .unwrap());
    assert!(hc.calls().is_empty());
    assert_eq!(marker.known_read("t1"), Some(5));
}

#[test]
fn mark_ignores_finished_terminal_and_preserves_watermark_on_label_error() {
    let hc = MockSeenHc::default();
    hc.insert("t_done", "finished", Some(2), None);
    hc.insert("t_err", "live", Some(2), None);
    let mut marker = SeenMarker::new();

    assert!(!marker.mark(&hc, "t_done", false, None).unwrap());
    assert_eq!(marker.known_read("t_done"), None);

    *hc.fail_label.borrow_mut() = true;
    assert!(marker.mark(&hc, "t_err", false, None).is_err());
    assert_eq!(marker.known_read("t_err"), None);
}

#[test]
fn unread_lowers_seen_by_one_and_skips_turn_zero_or_already_unread() {
    let hc = MockSeenHc::default();
    hc.insert("t1", "live", Some(4), Some("4"));
    hc.insert("t0", "live", Some(0), Some("0"));
    hc.insert("t_already", "live", Some(4), Some("2"));
    hc.insert("t_dead", "finished", Some(4), Some("4"));
    let mut marker = SeenMarker::new();

    assert!(marker.unread(&hc, "t1").unwrap());
    assert_eq!(hc.calls().len(), 1);
    assert_eq!(
        hc.calls()[0].1.get(SEEN_LABEL).map(String::as_str),
        Some("3")
    );

    assert!(!marker.unread(&hc, "t0").unwrap());
    assert!(!marker.unread(&hc, "t_already").unwrap());
    assert!(!marker.unread(&hc, "t_dead").unwrap());
    assert_eq!(hc.calls().len(), 1);
}
