#![expect(
    clippy::redundant_closure,
    reason = "a function path cannot name the transaction's higher-ranked lifetime"
)]

use std::cell::{Cell, RefCell};

use futures_channel::oneshot;
use futures_util::FutureExt as _;
use plakous::sessions::SessionBackend;

use super::*;
use crate::hosted::cloud::line::tests::{OPERATION, TREE, create, line_id};
use crate::hosted::cloud::sql::{NativeDatabase, Sql as _};
use crate::hosted::cloud::tree::TopologyTool;
use crate::hosted::cloud::{Expectations, Receipt, Settlement};
use crate::hosted::product::line_object;

/// A host whose first delivery waits on a gate the test controls.
struct FakeHost {
    db: NativeDatabase,
    gate: RefCell<Option<oneshot::Receiver<()>>>,
    delivered: RefCell<Vec<String>>,
    flush_wakes: Cell<u32>,
    now: Cell<i64>,
    configures: Cell<u32>,
    /// Deliveries left to fail.
    failing: Cell<u32>,
    delivery_failures: Cell<u32>,
}

impl LineHost for FakeHost {
    type Database = NativeDatabase;

    fn database(&self) -> &NativeDatabase {
        &self.db
    }

    fn now_ms(&self) -> i64 {
        self.now.get()
    }

    fn configure<'a>(
        &'a self,
        _: &'a LineBinding,
        _: RunnerTools,
    ) -> LocalFuture<'a, std::result::Result<AgentBuilder, ConfigureFailure>> {
        self.configures.set(self.configures.get() + 1);
        Box::pin(async { Err(ConfigureFailure::Transient("gateway unreachable".into())) })
    }

    fn runner(&self, _: &str) -> Option<RunnerRoute> {
        None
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
        let failing = self.failing.get();
        self.failing.set(failing.saturating_sub(1));
        Box::pin(async move {
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            if failing > 0 {
                return Err("tree unreachable".into());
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

    fn delivery_failed(&self) -> u32 {
        self.delivery_failures.set(self.delivery_failures.get() + 1);
        self.delivery_failures.get()
    }

    fn delivery_settled(&self) {
        self.delivery_failures.set(0);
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
        now: Cell::new(100),
        configures: Cell::new(0),
        failing: Cell::new(0),
        delivery_failures: Cell::new(0),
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

/// The head's armed redelivery delay from the host's clock.
fn redelivery_delay(actor: &LineActor<FakeHost>) -> i64 {
    let deadline = actor
        .transaction(|protocol| {
            Ok(protocol.sql().optional(
                "SELECT deadline FROM object_protocol_timer WHERE kind='redelivery'",
                &[],
                |row| row.i64(0),
            )?)
        })
        .unwrap()
        .unwrap();
    deadline - actor.host().now.get()
}

#[test]
fn failed_deliveries_back_off_to_the_cap_and_a_settled_one_resets() {
    let (open, gate) = oneshot::channel();
    drop(open);
    let actor = actor(gate);
    actor
        .transaction(|protocol| {
            super::super::topology_call(protocol, "topology:x", &TopologyTool::ListAgents, 100)
        })
        .unwrap();
    actor.host().failing.set(10);
    let mut delays = Vec::new();
    for _ in 0..10 {
        assert!(actor.flush().now_or_never().is_some());
        delays.push(redelivery_delay(&actor));
    }
    assert_eq!(
        delays,
        [
            2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 128_000, 256_000, 300_000, 300_000
        ]
    );
    // A settled delivery resets the backoff: the next failure is fast again.
    assert!(actor.flush().now_or_never().is_some());
    assert!(!actor.host().delivered.borrow().is_empty());
    actor
        .transaction(|protocol| {
            super::super::topology_call(protocol, "topology:y", &TopologyTool::ListAgents, 100)
        })
        .unwrap();
    actor.host().failing.set(1);
    assert!(actor.flush().now_or_never().is_some());
    assert_eq!(redelivery_delay(&actor), 2_000);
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

#[tokio::test(flavor = "current_thread")]
async fn transient_configure_failures_back_off_and_never_refuse() {
    let (_open, gate) = oneshot::channel();
    let actor = actor(gate);
    let mut previous = None;
    for attempt in 1..=20 {
        let not_before = actor
            .transaction(|protocol| super::super::configure_not_before(protocol))
            .unwrap();
        // A wake before the durable retry time does not configure.
        if let Some(not_before) = not_before {
            actor.host().now.set(not_before - 1);
            actor.drive().await;
            assert_eq!(actor.host().configures.get(), attempt - 1);
            actor.host().now.set(not_before);
            let delay = not_before - previous.unwrap_or(0);
            assert!(delay <= super::super::LINE_RETRY_MS.1, "{delay}");
        }
        previous = Some(actor.host().now.get());
        actor.drive().await;
        assert_eq!(actor.host().configures.get(), attempt);
    }
    let state = actor.state().unwrap().unwrap();
    assert_eq!(state.phase, Phase::Open);
    assert!(!state.created);
    let last = actor
        .transaction(|protocol| super::super::configure_not_before(protocol))
        .unwrap()
        .unwrap();
    assert_eq!(last - previous.unwrap(), super::super::LINE_RETRY_MS.1);
}
