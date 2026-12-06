use std::cell::{Cell, RefCell};

use futures_channel::oneshot;
use futures_util::FutureExt as _;
use plakous::sessions::SessionBackend;

use super::*;
use crate::hosted::cloud::line::tests::{OPERATION, TREE, create, line_id};
use crate::hosted::cloud::sql::NativeDatabase;
use crate::hosted::cloud::tree::TopologyTool;
use crate::hosted::cloud::{Expectations, Receipt, Settlement};
use crate::hosted::product::line_object;

/// A host whose first delivery waits on a gate the test controls.
struct FakeHost {
    db: NativeDatabase,
    gate: RefCell<Option<oneshot::Receiver<()>>>,
    delivered: RefCell<Vec<String>>,
    flush_wakes: Cell<u32>,
}

impl LineHost for FakeHost {
    type Database = NativeDatabase;

    fn database(&self) -> &NativeDatabase {
        &self.db
    }

    fn now_ms(&self) -> i64 {
        100
    }

    fn configure<'a>(
        &'a self,
        _: &'a LineBinding,
    ) -> LocalFuture<'a, std::result::Result<AgentBuilder, ConfigureFailure>> {
        Box::pin(async { Err(ConfigureFailure::Refused("not under test".to_owned())) })
    }

    fn seed<'a>(
        &'a self,
        _: &'a HistorySeed,
        _: &'a str,
        _: AgentBuilder,
    ) -> LocalFuture<'a, std::result::Result<(AgentSessions, OpenedSession), SeedFailure>> {
        Box::pin(async { Err(SeedFailure::Refused("not under test".to_owned())) })
    }

    fn deliver<'a>(
        &'a self,
        _: &'a str,
        batch: &'a [Envelope],
        _: i64,
    ) -> LocalFuture<'a, std::result::Result<Vec<Delivery>, HostError>> {
        let gate = self.gate.borrow_mut().take();
        Box::pin(async move {
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            self.delivered
                .borrow_mut()
                .extend(batch.iter().map(|frame| frame.msg_id.clone()));
            Ok(batch
                .iter()
                .map(|frame| {
                    Delivery::Receipt(Receipt {
                        proto: frame.proto,
                        admitted_revision: 1,
                        stream: frame.stream.clone(),
                        seq: frame.seq,
                        msg_id: frame.msg_id.clone(),
                        settlement: Settlement::Applied(serde_json::Value::Null),
                    })
                })
                .collect())
        })
    }

    fn live(&self, _: &LineDeltas) {}

    fn alarm(&self, _: Option<i64>) {}

    fn report(&self, _: &str) {}

    fn cut(&self, _: LineCut) -> LocalFuture<'_, ()> {
        Box::pin(async {})
    }

    fn wake_flush(&self) {
        self.flush_wakes.set(self.flush_wakes.get() + 1);
    }
}

fn actor(gate: oneshot::Receiver<()>) -> LineActor<FakeHost> {
    let db = NativeDatabase::new(rusqlite::Connection::open_in_memory().unwrap());
    let object = db
        .transaction(|tx| super::super::admit(tx, line_object(&line_id()), 0))
        .unwrap();
    let host = FakeHost {
        db,
        gate: RefCell::new(Some(gate)),
        delivered: RefCell::new(Vec::new()),
        flush_wakes: Cell::new(0),
    };
    let sessions = SessionBackend::memory()
        .and_then(AgentSessions::new)
        .unwrap();
    let actor = LineActor::new(host, object, sessions);
    let envelope = Envelope {
        proto: LINE_REVISION,
        stream: Stream {
            src: TREE.to_owned(),
            dst: line_object(&line_id()),
        },
        seq: 1,
        msg_id: "create".to_owned(),
        expect: Expectations::default(),
        body: serde_json::to_value(create(OPERATION)).unwrap(),
    };
    actor.receive(&envelope, 0).unwrap();
    actor
}

#[test]
fn a_dropped_flush_leaves_the_outbox_deliverable() {
    let (_open, gate) = oneshot::channel();
    let actor = actor(gate);
    actor
        .transaction(|protocol| {
            super::super::topology_call(protocol, "topology:x", &TopologyTool::ListAgents, 100)
        })
        .unwrap();
    // The first delivery never completes; the turn that awaited it ends.
    assert!(actor.flush().now_or_never().is_none());
    assert!(actor.host().delivered.borrow().is_empty());
    // Without the gate, delivery completes on the first poll.
    assert!(actor.flush().now_or_never().is_some());
    assert_eq!(*actor.host().delivered.borrow(), ["topology:x"]);
}

#[test]
fn a_served_topology_call_asks_for_a_detached_flush() {
    let (_open, gate) = oneshot::channel();
    let actor = actor(gate);
    let (port, requests) = super::super::topology::topology_port();
    actor.attach_topology(requests);
    let (reply, _answer) = oneshot::channel();
    port.send_for_test(TopologyRequest {
        call: "topology:y".to_owned(),
        tool: TopologyTool::ListAgents,
        reply,
    });
    // Serving never completes; one poll records the call and wakes a flush.
    assert!(actor.serve_topology().now_or_never().is_none());
    assert_eq!(actor.host().flush_wakes.get(), 1);
    assert!(actor.host().delivered.borrow().is_empty());
}
