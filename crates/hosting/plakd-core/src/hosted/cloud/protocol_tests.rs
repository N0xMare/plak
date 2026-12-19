use proptest::prelude::*;
use rusqlite::Connection;
use serde_json::{Value, json};

use super::*;
use crate::hosted::cloud::revision::WritePhase;
use crate::hosted::cloud::sql::{self, Database as _, NativeDatabase, NativeTransaction};
use crate::hosted::cloud::{DueTimer, LocalTimerKind, Timer};

type TestTransaction<'a, 'db> = ObjectTransaction<'a, NativeTransaction<'db>>;

struct Instance {
    db: NativeDatabase,
    object: Object,
}

impl Instance {
    fn open(id: &str) -> Self {
        Self::at(id, RevisionCodec::initial(1))
    }

    fn at(id: &str, codec: RevisionCodec) -> Self {
        let db = NativeDatabase::new(Connection::open_in_memory().unwrap());
        let object = db
            .transaction(|tx| {
                tx.run("CREATE TABLE effects (seq INTEGER NOT NULL UNIQUE)", &[])?;
                tx.run("CREATE TABLE causes (id TEXT PRIMARY KEY)", &[])?;
                tx.run("CREATE TABLE reconciled (id TEXT PRIMARY KEY)", &[])?;
                tx.run(
                    "CREATE TABLE settled (dst TEXT NOT NULL, seq INTEGER NOT NULL,
                        UNIQUE(dst,seq))",
                    &[],
                )?;
                Object::admit(tx, id.to_owned(), codec, 0, |_, _| Ok(()))
            })
            .unwrap();
        Self { db, object }
    }

    fn restart(&mut self, codec: RevisionCodec, now: i64) -> Object {
        let next = self
            .db
            .transaction(|tx| Object::admit(tx, self.object.id.clone(), codec, now, |_, _| Ok(())))
            .unwrap();
        std::mem::replace(&mut self.object, next)
    }

    fn transaction<T>(&self, run: impl FnOnce(&TestTransaction<'_, '_>) -> Result<T>) -> Result<T> {
        self.db.transaction(|tx| run(&self.object.bind(tx)?))
    }

    fn enqueue(&self, dst: &str, msg_id: &str) -> Envelope {
        self.enqueue_with(dst, msg_id, Expectations::default())
    }

    fn enqueue_with(&self, dst: &str, msg_id: &str, expect: Expectations) -> Envelope {
        self.transaction(|protocol| {
            protocol
                .sql()
                .run("INSERT INTO causes VALUES(?1)", &[Text(msg_id)])?;
            protocol.enqueue(dst, msg_id, expect, 50, |proto| Ok(json!(proto)))
        })
        .unwrap()
    }

    fn receive(&self, frame: &Envelope, ack: i64) -> Delivery {
        self.transaction(|protocol| {
            protocol.receive(
                frame,
                ack,
                |_, expect| Ok(expect.tree_revision != Some(8)),
                record_effect,
            )
        })
        .unwrap()
    }

    fn acknowledge(&self, receipt: &Receipt) -> Acknowledgement {
        self.transaction(|protocol| {
            protocol.acknowledge(receipt, 50, |p, frame, receipt| {
                p.sql().run(
                    "INSERT INTO settled VALUES(?1,?2)",
                    &[Text(&frame.stream.dst), I64(frame.seq)],
                )?;
                if receipt.settlement == Settlement::Fenced {
                    p.sql()
                        .run("INSERT INTO reconciled VALUES(?1)", &[Text(&frame.msg_id)])?;
                }
                Ok(())
            })
        })
        .unwrap()
    }

    fn watermark(&self, dst: &str) -> i64 {
        self.transaction(|protocol| protocol.ack_watermark(dst))
            .unwrap()
    }

    fn pending(&self, dst: &str) -> Vec<Envelope> {
        self.transaction(|protocol| protocol.pending(dst, 100))
            .unwrap()
    }

    fn effects(&self) -> Vec<i64> {
        self.sequence_log(concat!(
            "SELECT ",
            sql_i64!("seq"),
            " FROM effects ORDER BY rowid"
        ))
    }

    fn sequence_log(&self, query: &str) -> Vec<i64> {
        self.db
            .transaction::<_, sql::Error>(|tx| {
                let mut effects = Vec::new();
                tx.visit(query, &[], |row| {
                    effects.push(row.i64(0)?);
                    Ok(())
                })?;
                Ok(effects)
            })
            .unwrap()
    }
}

fn record_effect(
    protocol: &TestTransaction<'_, '_>,
    frame: &Envelope,
    revision: u32,
) -> Result<Value> {
    protocol
        .sql()
        .run("INSERT INTO effects VALUES(?1)", &[I64(frame.seq)])?;
    Ok(json!({"seq": frame.seq, "revision": revision}))
}

fn receipt(delivery: Delivery) -> Receipt {
    let Delivery::Receipt(receipt) = delivery else {
        panic!("expected receipt, got {delivery:?}");
    };
    receipt
}

#[test]
fn duplicate_returns_stored_receipt_without_checking_or_reapplying() {
    let sender = Instance::open("line");
    let mut receiver = Instance::open("tree");
    let envelope = sender.enqueue("tree", "effect");
    let original = receiver.receive(&envelope, 0);
    let prepare = RevisionCodec::upgrade(1, WritePhase::Prepare).unwrap();
    receiver.restart(prepare, 0);
    let duplicate = receiver
        .transaction(|protocol| {
            protocol.receive(
                &envelope,
                0,
                |_, _| panic!("duplicate checked expectations"),
                |_, _, _| panic!("duplicate applied"),
            )
        })
        .unwrap();
    assert_eq!(original, duplicate);
    assert_eq!(receiver.effects(), [1]);
}

#[test]
fn dropped_ack_after_apply_and_receiver_restart_replays_the_receipt() {
    let mut sender = Instance::open("line");
    let mut receiver = Instance::open("tree");
    let envelope = sender.enqueue("tree", "effect");
    let applied = receiver.receive(&envelope, 0);
    sender
        .transaction(|p| {
            assert_eq!(p.next_alarm()?, Some(50));
            Ok(())
        })
        .unwrap();
    receiver.restart(RevisionCodec::initial(1), 10);
    sender.restart(RevisionCodec::initial(1), 10);
    assert_eq!(sender.watermark("tree"), 0);
    let pending = sender.pending("tree");
    assert_eq!(pending, [envelope]);
    let replay = receiver.receive(&pending[0], sender.watermark("tree"));
    assert_eq!(applied, replay);
    sender.acknowledge(&receipt(replay));
    sender
        .transaction(|p| {
            assert_eq!(p.pending("tree", 1)?, []);
            assert_eq!(p.next_alarm()?, None);
            Ok(())
        })
        .unwrap();
    assert_eq!(receiver.effects(), [1]);
}

#[test]
fn cause_and_outbox_and_apply_and_receipt_rollback_together() {
    let sender = Instance::open("line");
    let receiver = Instance::open("tree");
    let cause = sender.transaction(|protocol| -> Result<()> {
        protocol
            .sql()
            .run("INSERT INTO causes VALUES('effect')", &[])?;
        protocol.enqueue("tree", "effect", Expectations::default(), 0, |_| {
            Ok(Value::Null)
        })?;
        Err(Error::Protocol("abort cause"))
    });
    assert!(cause.is_err());
    sender
        .transaction(|p| {
            assert_eq!(p.pending("tree", 1)?, []);
            assert_eq!(p.next_alarm()?, None);
            Ok(())
        })
        .unwrap();

    let envelope = sender.enqueue("tree", "effect");
    assert_eq!(envelope.seq, 1);
    let apply = receiver.transaction(|protocol| -> Result<()> {
        protocol.receive(&envelope, 0, |_, _| Ok(true), record_effect)?;
        Err(Error::Protocol("abort receive"))
    });
    assert!(apply.is_err());
    assert_eq!(receiver.effects(), [] as [i64; 0]);
    assert!(matches!(
        receipt(receiver.receive(&envelope, 0)).settlement,
        Settlement::Applied(_)
    ));
    assert_eq!(receiver.effects(), [1]);
}

#[test]
fn gap_reports_the_next_expected_sequence() {
    let sender = Instance::open("line");
    let receiver = Instance::open("tree");
    let first = sender.enqueue("tree", "first");
    let second = sender.enqueue("tree", "second");
    assert_eq!(receiver.receive(&second, 0), Delivery::Gap { expected: 1 });
    assert_eq!(receiver.effects(), [] as [i64; 0]);
    sender.acknowledge(&receipt(receiver.receive(&first, 0)));
    sender.acknowledge(&receipt(receiver.receive(&second, 1)));
    assert_eq!(receiver.effects(), [1, 2]);
}

#[test]
fn a_receipt_ahead_of_the_head_is_skipped_then_settles_in_order() {
    let sender = Instance::open("line");
    let receiver = Instance::open("tree");
    let first = sender.enqueue("tree", "first");
    let second = sender.enqueue("tree", "second");
    let first_reply = receipt(receiver.receive(&first, 0));
    let second_reply = receipt(receiver.receive(&second, 0));
    assert_eq!(sender.acknowledge(&second_reply), Acknowledgement::Skipped);
    assert_eq!(sender.watermark("tree"), 0);
    assert_eq!(sender.pending("tree"), [first, second]);
    assert_eq!(sender.acknowledge(&first_reply), Acknowledgement::Settled);
    assert_eq!(sender.acknowledge(&second_reply), Acknowledgement::Settled);
    assert_eq!(sender.acknowledge(&second_reply), Acknowledgement::Skipped);
}

#[test]
fn fenced_is_terminal_and_ack_reconciles_transactionally() {
    let mut sender = Instance::open("line");
    let receiver = Instance::open("tree");
    let envelope = sender
        .transaction(|p| {
            p.enqueue(
                "tree",
                "effect",
                Expectations {
                    tree_revision: Some(8),
                    ..Expectations::default()
                },
                0,
                |_| Ok(Value::Null),
            )
        })
        .unwrap();
    let fenced = receipt(
        receiver
            .transaction(|protocol| {
                protocol.receive(
                    &envelope,
                    0,
                    |_, expect| Ok(expect.tree_revision == Some(9)),
                    record_effect,
                )
            })
            .unwrap(),
    );
    assert_eq!(fenced.settlement, Settlement::Fenced);
    assert_eq!(receipt(receiver.receive(&envelope, 0)), fenced);
    assert_eq!(receiver.effects(), [] as [i64; 0]);

    let reconcile =
        |protocol: &TestTransaction<'_, '_>, frame: &Envelope, _: &Receipt| -> Result<()> {
            protocol
                .sql()
                .run("INSERT INTO reconciled VALUES(?1)", &[Text(&frame.msg_id)])?;
            Ok(())
        };
    assert!(
        sender
            .transaction(|p| p.acknowledge(&fenced, 0, |p, frame, receipt| {
                reconcile(p, frame, receipt)?;
                Err(Error::Protocol("abort reconciliation"))
            }))
            .is_err()
    );
    assert_eq!(sender.pending("tree"), [envelope]);
    assert_eq!(sender.watermark("tree"), 0);
    sender
        .transaction(|p| p.acknowledge(&fenced, 0, reconcile))
        .unwrap();
    sender
        .transaction(|p| p.acknowledge(&fenced, 0, |_, _, _| panic!("reconciled twice")))
        .unwrap();
    sender.restart(RevisionCodec::initial(1), 1);
    assert_eq!(sender.pending("tree"), []);
    assert!(matches!(
        sender.transaction(
            |p| p.enqueue("tree", "effect", Expectations::default(), 1, |_| Ok(
                Value::Null
            ),)
        ),
        Err(Error::MessageIdInUse)
    ));
    assert_eq!(sender.enqueue("tree", "new work").seq, 2);
}

/// An object whose storage was refused for good answers with
/// `fenced_delivery`; its sender settles the message on that receipt and
/// reconciles it as fenced, instead of retrying it.
#[test]
fn a_refused_objects_fenced_receipt_settles_its_sender() {
    let sender = Instance::at("line", RevisionCodec::initial(2));
    let envelope = sender.enqueue("tree", "effect");
    assert_eq!(envelope.proto, 2);
    let fenced = receipt(fenced_delivery(&envelope, 3));
    assert_eq!(fenced.proto, 2);
    assert_eq!(fenced.admitted_revision, 3);
    assert_eq!(fenced.settlement, Settlement::Fenced);
    assert_eq!(
        (fenced.stream.clone(), fenced.seq, fenced.msg_id.as_str()),
        (envelope.stream.clone(), envelope.seq, "effect")
    );

    assert_eq!(sender.acknowledge(&fenced), Acknowledgement::Settled);
    assert_eq!(sender.pending("tree"), []);
    assert_eq!(sender.watermark("tree"), envelope.seq);
    assert_eq!(
        sender.sequence_log(concat!(
            "SELECT ",
            sql_i64!("seq"),
            " FROM settled ORDER BY rowid"
        )),
        [envelope.seq]
    );
    let reconciled = sender
        .db
        .transaction::<_, sql::Error>(|tx| {
            tx.optional("SELECT id FROM reconciled", &[], |row| {
                Ok(row.text(0)?.to_owned())
            })
        })
        .unwrap();
    assert_eq!(reconciled.as_deref(), Some("effect"));
}

#[test]
fn pruned_sequence_returns_already_applied_even_with_an_old_watermark() {
    let sender = Instance::open("line");
    let receiver = Instance::open("tree");
    let envelope = sender.enqueue("tree", "effect");
    let committed = receipt(receiver.receive(&envelope, 0));
    assert!(
        receiver
            .transaction(|p| p.prune_receipts("line", 2))
            .is_err()
    );
    assert_eq!(receipt(receiver.receive(&envelope, 0)), committed);
    sender.acknowledge(&committed);
    receiver
        .transaction(|p| p.prune_receipts("line", sender.watermark("tree")))
        .unwrap();
    let retained = receiver
        .db
        .transaction::<_, sql::Error>(|tx| {
            tx.optional(
                "SELECT CAST(count(*) AS TEXT) FROM object_protocol_receipt",
                &[],
                |row| row.i64(0),
            )
        })
        .unwrap();
    assert_eq!(retained, Some(0));
    let repeated = receipt(receiver.receive(&envelope, 0));
    assert_eq!(repeated.settlement, Settlement::AlreadyApplied);
    sender.acknowledge(&repeated);
    assert_eq!(receiver.effects(), [1]);
}

#[test]
fn mixed_receivers_negotiated_per_stream_do_not_stall() {
    let prepare = RevisionCodec::upgrade(1, WritePhase::Prepare).unwrap();
    let flip = RevisionCodec::upgrade(1, WritePhase::Flip).unwrap();
    let mut sender = Instance::at("line", prepare);
    let mut old = Instance::open("old-tree");
    let new = Instance::at("new-tree", prepare);
    let first = sender.enqueue("new-tree", "negotiate");
    let admitted = receipt(new.receive(&first, 0));
    assert_eq!((admitted.proto, admitted.admitted_revision), (1, 2));
    sender.acknowledge(&admitted);
    let still_preparing = sender.enqueue("new-tree", "before-flip");
    assert_eq!(still_preparing.proto, 1);
    sender.acknowledge(&receipt(new.receive(&still_preparing, 1)));
    sender.restart(flip, 0);

    for id in ["initial-contact", "still-old"] {
        let message = sender.enqueue("old-tree", id);
        assert_eq!((message.proto, message.body.clone()), (1, json!(1)));
        let settled = receipt(old.receive(&message, sender.watermark("old-tree")));
        assert_eq!(settled.admitted_revision, 1);
        sender.acknowledge(&settled);
    }
    let upgraded = sender.enqueue("new-tree", "after-flip");
    assert_eq!((upgraded.proto, upgraded.body.clone()), (2, json!(2)));
    let response = receipt(new.receive(&upgraded, 2));
    assert_eq!(
        response.proto, 1,
        "prepared receiver still encodes replies at N"
    );
    sender.acknowledge(&response);

    old.restart(prepare, 0);
    let negotiate = sender.enqueue("old-tree", "receiver-restarted");
    assert_eq!(negotiate.proto, 1);
    let admitted = receipt(old.receive(&negotiate, 2));
    assert_eq!(admitted.admitted_revision, 2);
    sender.acknowledge(&admitted);
    let upgraded = sender.enqueue("old-tree", "finally-new");
    assert_eq!(upgraded.proto, 2);
    sender.acknowledge(&receipt(old.receive(&upgraded, 3)));
    assert_eq!(sender.pending("old-tree"), []);
    assert_eq!(sender.pending("new-tree"), []);
    assert_eq!(old.effects(), [1, 2, 3, 4]);
    assert_eq!(new.effects(), [1, 2, 3]);
}

#[test]
fn an_idle_stream_recovers_after_two_revision_cycles() {
    let mut sender = Instance::open("line");
    let mut receiver = Instance::open("tree");
    let first = sender.enqueue("tree", "first");
    sender.acknowledge(&receipt(receiver.receive(&first, 0)));
    for previous in [1, 2] {
        for phase in [WritePhase::Prepare, WritePhase::Flip] {
            let codec = RevisionCodec::upgrade(previous, phase).unwrap();
            sender.restart(codec, 0);
            receiver.restart(codec, 0);
        }
    }
    let idle = sender.enqueue("tree", "idle");
    assert_eq!(idle.proto, 2);
    assert_eq!(
        sender.acknowledge(&receipt(receiver.receive(&idle, 1))),
        Acknowledgement::Settled
    );
    let next = sender.enqueue("tree", "newest");
    assert_eq!(next.proto, 3);
    assert_eq!(
        sender.acknowledge(&receipt(receiver.receive(&next, 2))),
        Acknowledgement::Settled
    );
}

#[test]
fn admission_migrates_skipped_revisions_atomically_through_the_shared_row() {
    let instance = Instance::open("line");
    let flip = RevisionCodec::upgrade(3, WritePhase::Flip).unwrap();
    let migrate = |tx: &NativeTransaction<'_>, step| -> Result<()> {
        if let SchemaStep::MigrateTo(revision) = step {
            tx.run(
                "INSERT INTO settled VALUES('migration',?1)",
                &[I64(i64::try_from(revision).unwrap())],
            )?;
        }
        Ok(())
    };
    let refused = instance.db.transaction(|tx| {
        Object::admit(tx, "line".to_owned(), flip, 0, |tx, step| {
            migrate(tx, step)?;
            if step == SchemaStep::MigrateTo(3) {
                return Err(Error::Protocol("migration failed"));
            }
            Ok(())
        })
    });
    assert!(refused.is_err());
    let steps = concat!("SELECT ", sql_i64!("seq"), " FROM settled ORDER BY rowid");
    assert_eq!(instance.sequence_log(steps), [] as [i64; 0]);
    assert_eq!(
        instance.watermark("tree"),
        0,
        "the old admission still owns the object"
    );

    let migrated = instance
        .db
        .transaction(|tx| Object::admit(tx, "line".to_owned(), flip, 0, migrate))
        .unwrap();
    assert_eq!(instance.sequence_log(steps), [2, 3, 4]);
    assert_eq!(migrated.generation(), 2);
    let prepare = RevisionCodec::upgrade(3, WritePhase::Prepare).unwrap();
    let reopened = instance
        .db
        .transaction(|tx| {
            Object::admit(tx, "line".to_owned(), prepare, 0, |_, step| {
                assert_eq!(
                    step,
                    SchemaStep::Validate(4),
                    "storage revision went backward"
                );
                Ok(())
            })
        })
        .unwrap();
    assert_eq!(reopened.admission.schema_revision(), 4);
    assert_eq!(reopened.generation(), 3);
    let shared = instance
        .db
        .transaction(|tx| {
            sql::admit_in::<_, Error>(tx, "line", 4, 4, |_, step| {
                assert_eq!(step, SchemaStep::Validate(4));
                Ok(())
            })
        })
        .unwrap();
    assert_eq!(shared.generation(), 4);
    assert!(matches!(
        instance.db.transaction(|tx| reopened.bind(tx).map(|_| ())),
        Err(Error::StaleGeneration)
    ));
}

#[test]
fn recent_applied_and_fenced_ids_are_both_retained_in_a_bounded_window() {
    let sender = Instance::open("line");
    let receiver = Instance::open("tree");
    for index in 0..=SETTLED_IDS_PER_STREAM {
        let id = index.to_string();
        let expect = Expectations {
            tree_revision: (index % 2 == 0).then_some(8),
            ..Expectations::default()
        };
        let frame = sender.enqueue_with("tree", &id, expect);
        sender.acknowledge(&receipt(receiver.receive(&frame, index)));
    }
    let retained = sender
        .db
        .transaction::<_, sql::Error>(|tx| {
            tx.optional(
        "SELECT CAST(count(*) AS TEXT), CAST(MIN(seq) AS TEXT) FROM object_protocol_settled",
        &[], |row| Ok((row.i64(0)?, row.i64(1)?)),
    )
        })
        .unwrap();
    assert_eq!(retained, Some((SETTLED_IDS_PER_STREAM, 2)));
    for id in ["1", "2"] {
        assert!(matches!(
            sender.transaction(
                |p| p.enqueue("tree", id, Expectations::default(), 0, |_| Ok(Value::Null))
            ),
            Err(Error::MessageIdInUse)
        ));
    }
}

#[test]
fn a_newer_wire_revision_is_retry_later_without_pruning() {
    let sender = Instance::open("line");
    let receiver = Instance::open("tree");
    let first = sender.enqueue("tree", "first");
    let original = receiver.receive(&first, 0);
    let mut second = sender.enqueue("tree", "second");
    second.proto = 2;
    assert_eq!(receiver.receive(&second, 1), Delivery::RetryLater);
    assert_eq!(receiver.receive(&first, 0), original);
    assert_eq!(receiver.effects(), [1]);
}

#[test]
fn successor_delivers_predecessor_frames_unchanged_and_rebuilds_alarms() {
    let mut sender = Instance::open("line");
    let receiver = Instance::open("tree");
    let pending = sender.enqueue("tree", "effect");
    let previous_timer = sender
        .transaction(|p| {
            assert!(p.retry_at("tree", pending.seq, 500)?);
            p.set_timer(LocalTimerKind::OwnerRenewal, "job", 100)?;
            assert_eq!(p.next_alarm()?, Some(100));
            Ok(p.due_timers(100, 1)?.remove(0))
        })
        .unwrap();
    let flip = RevisionCodec::upgrade(1, WritePhase::Flip).unwrap();
    let previous = sender.restart(flip, 50);
    assert!(matches!(
        sender.db.transaction(|tx| previous.bind(tx).map(|_| ())),
        Err(Error::StaleGeneration)
    ));
    assert!(matches!(
        sender.db.transaction(|tx| Object::admit(
            tx,
            "line".to_owned(),
            RevisionCodec::initial(1),
            51,
            |_, _| panic!("unsupported newer stores cannot run migrations")
        )),
        Err(Error::Sql(sql::Error::NewerRevision {
            stored: 2,
            readable: 1
        }))
    ));
    sender
        .transaction(|p| {
            assert!(!p.take_timer(&previous_timer, 100)?);
            assert_eq!(p.next_alarm()?, Some(50));
            assert_eq!(
                p.due_timers(50, 10)?,
                [Timer {
                    generation: previous.generation() + 1,
                    deadline: 50,
                    effect: DueTimer::Redelivery {
                        dst: "tree".to_owned(),
                        seq: pending.seq
                    },
                }]
            );
            Ok(())
        })
        .unwrap();
    let committed = sender.pending("tree");
    assert_eq!(committed, [pending]);
    sender.acknowledge(&receipt(receiver.receive(&committed[0], 0)));
    sender
        .transaction(|p| {
            assert!(!p.retry_at("tree", 1, 200)?);
            assert_eq!(p.next_alarm()?, None);
            Ok(())
        })
        .unwrap();
}

#[test]
fn local_timer_claim_rolls_back_with_its_effect_and_cannot_be_replayed() {
    let instance = Instance::open("line");
    let kind = LocalTimerKind::WaitAgent;
    let timer = instance
        .transaction(|p| {
            p.set_timer(kind, "attempt", 100)?;
            Ok(p.due_timers(100, 1)?.remove(0))
        })
        .unwrap();
    assert!(
        instance
            .transaction(|p| -> Result<()> {
                assert!(p.take_timer(&timer, 100)?);
                Err(Error::Protocol("abort effect"))
            })
            .is_err()
    );
    assert!(instance.transaction(|p| p.take_timer(&timer, 100)).unwrap());
    assert!(!instance.transaction(|p| p.take_timer(&timer, 100)).unwrap());
}

#[derive(Clone, Debug)]
enum NetworkStep {
    Enqueue(bool),
    Deliver {
        index: usize,
        drop_delivery: bool,
        keep_receipt: bool,
    },
    OfferReceipt(usize),
    Restart(bool),
    AdvanceRevision,
}

fn network_step() -> impl Strategy<Value = NetworkStep> {
    prop_oneof![
        3 => any::<bool>().prop_map(NetworkStep::Enqueue),
        5 => (any::<usize>(), any::<bool>(), any::<bool>()).prop_map(|(index, drop_delivery, keep_receipt)|
            NetworkStep::Deliver { index, drop_delivery, keep_receipt }
        ),
        4 => any::<usize>().prop_map(NetworkStep::OfferReceipt),
        2 => any::<bool>().prop_map(NetworkStep::Restart),
        1 => Just(NetworkStep::AdvanceRevision),
    ]
}

fn assert_redelivery_head(sender: &Instance, count: i64) {
    sender
        .transaction(|p| {
            let (last, ack, _) = p.outbound("tree")?;
            assert_eq!(last, count);
            let expected: Vec<_> = (ack < last)
                .then(|| Timer {
                    generation: sender.object.generation(),
                    deadline: p.next_alarm().unwrap().unwrap(),
                    effect: DueTimer::Redelivery {
                        dst: "tree".to_owned(),
                        seq: ack + 1,
                    },
                })
                .into_iter()
                .collect();
            assert_eq!(p.due_timers(i64::MAX, 2)?, expected);
            Ok(())
        })
        .unwrap();
}

proptest! {
    #[test]
    fn drop_duplicate_and_reorder_converge(
        steps in proptest::collection::vec(network_step(), 1..96),
    ) {
        let mut sender = Instance::open("line");
        let mut receiver = Instance::open("tree");
        let mut envelopes = Vec::new();
        let mut receipts = Vec::new();
        let mut expected_effects = Vec::new();
        let mut expected_reconciled = Vec::new();
        let mut count = 0;
        let mut codec = RevisionCodec::initial(1);
        let mut preparing = false;
        for step in steps {
            let ack = sender.watermark("tree");
            match step {
                NetworkStep::Enqueue(fenced) => {
                    count += 1;
                    if fenced {
                        expected_reconciled.push(count);
                    } else {
                        expected_effects.push(count);
                    }
                    let expect = Expectations {
                        tree_revision: fenced.then_some(8),
                        ..Expectations::default()
                    };
                    envelopes.push(sender.enqueue_with("tree", &count.to_string(), expect));
                }
                NetworkStep::Deliver { index, drop_delivery: false, keep_receipt } if !envelopes.is_empty() => {
                    let envelope = &envelopes[index % envelopes.len()];
                    let delivery = receiver.receive(envelope, ack);
                    if let Delivery::Receipt(receipt) = delivery && keep_receipt {
                        receipts.push(receipt);
                    }
                }
                NetworkStep::OfferReceipt(index) if !receipts.is_empty() => {
                    sender.acknowledge(&receipts[index % receipts.len()]);
                }
                NetworkStep::Restart(true) => { sender.restart(codec, 100); }
                NetworkStep::Restart(false) => { receiver.restart(codec, 100); }
                // A flip keeps both readers. Only a move to the next
                // read window requires the retiring revision to be drained.
                NetworkStep::AdvanceRevision if preparing || ack == count => {
                    let (previous, phase) = if preparing {
                        (codec.previous, WritePhase::Flip)
                    } else {
                        (codec.newest(), WritePhase::Prepare)
                    };
                    codec = RevisionCodec::upgrade(previous, phase).unwrap();
                    sender.restart(codec, 100);
                    receiver.restart(codec, 100);
                    preparing = !preparing;
                }
                _ => {}
            }
            assert_redelivery_head(&sender, count);
        }
        for envelope in sender.pending("tree") {
            let settled = receipt(receiver.receive(&envelope, sender.watermark("tree")));
            prop_assert_eq!(sender.acknowledge(&settled), Acknowledgement::Settled);
            assert_redelivery_head(&sender, count);
        }
        prop_assert_eq!(sender.watermark("tree"), count);
        prop_assert!(sender.pending("tree").is_empty());
        prop_assert_eq!(receiver.effects(), expected_effects);
        prop_assert_eq!(
            sender.sequence_log("SELECT id FROM reconciled ORDER BY rowid"),
            expected_reconciled
        );
        let settled = sender.sequence_log(concat!("SELECT ", sql_i64!("seq"), " FROM settled ORDER BY rowid"));
        prop_assert_eq!(settled, (1..=count).collect::<Vec<_>>());
    }
}
