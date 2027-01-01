use std::cell::{Cell, RefCell};
use std::rc::Rc;

use pending_input::{PendingIdentity, PendingInputs, PendingMessage, PendingRecord, Removed};

pub mod agent_turn;
pub mod bridge_a;
pub mod bridge_b;
pub mod identity;
pub mod others;
pub mod v2_fixes;

#[derive(Debug, Clone)]
pub struct Receipt {
    pub owner: String,
    pub pane: String,
    pub messages: Vec<PendingMessage>,
    pub removed: Option<Vec<Removed>>,
}

pub struct Fixture {
    pub queue: PendingInputs<String, String>,
    pub receipts: Rc<RefCell<Vec<Receipt>>>,
    pub now: Rc<Cell<i64>>,
}

impl Fixture {
    pub fn new() -> Self {
        let now = Rc::new(Cell::new(1_000_i64));
        let id = Rc::new(Cell::new(0_u64));
        let receipts: Rc<RefCell<Vec<Receipt>>> = Rc::new(RefCell::new(Vec::new()));

        let now_cb = Rc::clone(&now);
        let id_cb = Rc::clone(&id);
        let receipts_cb = Rc::clone(&receipts);

        let queue = PendingInputs::<String, String>::new(
            move |owner, pane, messages, removed| {
                receipts_cb.borrow_mut().push(Receipt {
                    owner: owner.clone(),
                    pane: pane.to_owned(),
                    messages,
                    removed,
                });
            },
            move || now_cb.get(),
        )
        .with_start_timeout_ms(100)
        .with_new_id(move || {
            let next = id_cb.get() + 1;
            id_cb.set(next);
            format!("pending-{next}")
        });

        Self {
            queue,
            receipts,
            now,
        }
    }

    pub fn enqueue(&mut self, request: i64) -> PendingRecord<String, String> {
        self.enqueue_full(request, "a", "p1", &format!("message {request}"))
    }

    pub fn enqueue_full(
        &mut self,
        request: i64,
        owner: &str,
        pane: &str,
        text: &str,
    ) -> PendingRecord<String, String> {
        self.queue
            .enqueue(
                owner.to_owned(),
                pane,
                request,
                text,
                "lease".to_owned(),
                PendingIdentity::new(Some("claude".to_owned()), "t1", None),
                false,
                false,
                None,
            )
            .expect("fixture enqueue failed")
    }

    pub fn advance(&mut self, ms: i64) {
        self.now.set(self.now.get() + ms);
        self.queue.expire();
    }

    pub fn live(&self, item: &PendingRecord<String, String>) -> PendingMessage {
        self.queue
            .record(&item.message.id)
            .expect("record still present")
            .message
            .clone()
    }
}
