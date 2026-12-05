use plakous_host_protocol::topology::AttemptId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::sql::{
    Bind::{I64, Text},
    Sql, sql_i64,
};
use super::{Error, Result, RevisionCodec};

/// A directional stream between two stable object IDs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Stream {
    /// Sending object.
    pub src: String,
    /// Receiving object.
    pub dst: String,
}

/// Receiver-side fences. The object checks the supplied fields against the
/// committed state it owns, not against the sender's generation.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Expectations {
    /// Expected line head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_head: Option<String>,
    /// Expected attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<AttemptId>,
    /// Expected tree revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_revision: Option<u64>,
}

/// An immutable committed message.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    /// Revision used to encode the body.
    pub proto: u32,
    /// Route independent of instance generation.
    pub stream: Stream,
    /// Sequence, starting at one.
    pub seq: i64,
    /// A stable ID chosen by the cause, never recycled for new work.
    pub msg_id: String,
    /// Fences that must hold before applying this message.
    pub expect: Expectations,
    /// Operation payload at `proto`.
    pub body: Value,
}

/// Terminal result for an incoming sequence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "body", rename_all = "snake_case")]
pub enum Settlement {
    /// The operation committed with this reply body.
    Applied(Value),
    /// Receiver expectations failed; reconcile without retrying this message.
    Fenced,
    /// The original receipt was pruned after acknowledgement.
    AlreadyApplied,
}

/// A terminal response tied to one envelope.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    /// Revision used to encode the settlement.
    pub proto: u32,
    /// Highest revision the receiver admitted when it made this receipt.
    pub admitted_revision: u32,
    /// Stream from the envelope.
    pub stream: Stream,
    /// Sequence from the envelope.
    pub seq: i64,
    /// ID from the envelope.
    pub msg_id: String,
    /// Result recorded by the receiver.
    pub settlement: Settlement,
}

/// The receiver's response to one delivery.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "body", rename_all = "snake_case")]
pub enum Delivery {
    /// A committed or previously acknowledged result.
    Receipt(Receipt),
    /// A prior sequence is missing. Retry from this sequence.
    Gap {
        /// The first missing sequence.
        expected: i64,
    },
    /// The receiver has not admitted the envelope's revision. No writes ran.
    RetryLater,
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS object_protocol_admission(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), id TEXT NOT NULL,
        revision INTEGER NOT NULL, generation INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS object_protocol_outbound(
        dst TEXT PRIMARY KEY, last_seq INTEGER NOT NULL, ack INTEGER NOT NULL,
        peer_revision INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS object_protocol_outbox(
        dst TEXT NOT NULL, seq INTEGER NOT NULL, msg_id TEXT NOT NULL, frame TEXT NOT NULL,
        PRIMARY KEY(dst,seq), UNIQUE(dst,msg_id)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS object_protocol_fenced(
        dst TEXT NOT NULL, msg_id TEXT NOT NULL, PRIMARY KEY(dst,msg_id)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS object_protocol_inbox(
        src TEXT PRIMARY KEY, last_seq INTEGER NOT NULL, ack INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS object_protocol_receipt(
        src TEXT NOT NULL, seq INTEGER NOT NULL, frame TEXT NOT NULL,
        PRIMARY KEY(src,seq)) WITHOUT ROWID",
];

/// A durable object instance admission. Keep this handle for one activation.
#[derive(Debug)]
pub struct Object {
    id: String,
    generation: i64,
    codec: RevisionCodec,
}

impl Object {
    /// Admit once per activation in a local SQL transaction. Rebuilds
    /// redelivery timers from committed outbox heads; callers derive their
    /// other timers from local state before committing admission.
    ///
    /// # Errors
    /// Returns an error for a mismatched object identity, unsupported stored
    /// revision, exhausted generation counter, or a failed SQL operation.
    pub fn admit(tx: &impl Sql, id: String, codec: RevisionCodec, now: i64) -> Result<Self> {
        for ddl in SCHEMA {
            tx.run(ddl, &[])?;
        }
        let stored = tx.optional(
            concat!(
                "SELECT id,",
                sql_i64!("revision"),
                ",",
                sql_i64!("generation"),
                " FROM object_protocol_admission WHERE singleton=1"
            ),
            &[],
            |row| Ok((row.text(0)?.to_owned(), row.i64(1)?, row.i64(2)?)),
        )?;
        let revision = i64::from(codec.writes());
        let generation = if let Some((stored_id, stored_revision, prior)) = stored {
            if id != stored_id {
                return Err(Error::Protocol("incorrect object identity"));
            }
            if !(i64::from(codec.previous)..=revision).contains(&stored_revision) {
                return Err(Error::StorageRevision(stored_revision));
            }
            let generation = next(prior)?;
            tx.run(
                "UPDATE object_protocol_admission SET revision=?1,generation=?2 WHERE singleton=1",
                &[I64(revision), I64(generation)],
            )?;
            generation
        } else {
            tx.run(
                "INSERT INTO object_protocol_admission VALUES(1,?1,?2,1)",
                &[Text(&id), I64(revision)],
            )?;
            1
        };
        super::timers::admit(tx, generation, now)?;
        Ok(Self {
            id,
            generation,
            codec,
        })
    }

    /// This activation's durable generation.
    #[must_use]
    pub const fn generation(&self) -> i64 {
        self.generation
    }

    /// Bind protocol operations and local state changes to the same transaction.
    /// Propagate operation errors out of the enclosing transaction to roll back.
    ///
    /// # Errors
    /// Returns an error if this handle is stale or the admission row is unreadable.
    pub fn bind<'a, S: Sql>(&'a self, tx: &'a S) -> Result<ObjectTransaction<'a, S>> {
        let current = tx.optional(
            concat!(
                "SELECT id,",
                sql_i64!("generation"),
                " FROM object_protocol_admission WHERE singleton=1"
            ),
            &[],
            |row| Ok(row.text(0)? == self.id && row.i64(1)? == self.generation),
        )?;
        if current != Some(true) {
            return Err(Error::StaleGeneration);
        }
        Ok(ObjectTransaction { object: self, tx })
    }
}

fn next(last: i64) -> Result<i64> {
    last.checked_add(1).ok_or(Error::CounterExhausted)
}

/// Protocol operations scoped to an admitted object and one local transaction.
pub struct ObjectTransaction<'a, S: Sql> {
    pub(super) object: &'a Object,
    pub(super) tx: &'a S,
}

impl<'a, S: Sql> ObjectTransaction<'a, S> {
    /// The same SQL transaction for the operation that causes, applies, or
    /// reconciles a message.
    #[must_use]
    pub const fn sql(&self) -> &'a S {
        self.tx
    }

    /// Queue a message with its cause. The encoder receives the lower of
    /// the local write ceiling and the peer's last admitted revision.
    pub fn enqueue(
        &self,
        dst: &str,
        msg_id: &str,
        expect: Expectations,
        now: i64,
        encode: impl FnOnce(u32) -> Result<Value>,
    ) -> Result<Envelope> {
        let tx = self.tx;
        let codec = self.object.codec;
        let exists = tx
            .optional(
                "SELECT 'present' FROM object_protocol_outbox WHERE dst=?1 AND msg_id=?2
             UNION ALL SELECT 'present' FROM object_protocol_fenced WHERE dst=?1 AND msg_id=?2 LIMIT 1",
                &[Text(dst), Text(msg_id)],
                |_| Ok(()),
            )?;
        if exists.is_some() {
            return Err(Error::MessageIdInUse);
        }
        let (last, ack, peer) = self.outbound(dst)?;
        let proto = codec.writes().min(peer);
        if !codec.reads(proto) {
            return Err(Error::WireRevision(proto));
        }
        let envelope = Envelope {
            proto,
            stream: Stream {
                src: self.object.id.clone(),
                dst: dst.to_owned(),
            },
            seq: next(last)?,
            msg_id: msg_id.to_owned(),
            expect,
            body: encode(proto)?,
        };
        tx.run(
            "INSERT INTO object_protocol_outbound VALUES(?1,?2,?3,?4)
             ON CONFLICT(dst) DO UPDATE SET last_seq=excluded.last_seq",
            &[Text(dst), I64(envelope.seq), I64(ack), I64(i64::from(peer))],
        )?;
        tx.run(
            "INSERT INTO object_protocol_outbox VALUES(?1,?2,?3,?4)",
            &[
                Text(dst),
                I64(envelope.seq),
                Text(msg_id),
                Text(&serde_json::to_string(&envelope)?),
            ],
        )?;
        if ack == last {
            self.arm_redelivery(dst, envelope.seq, now)?;
        }
        Ok(envelope)
    }

    fn outbound(&self, dst: &str) -> Result<(i64, i64, u32)> {
        let row = self.tx.optional(
            concat!(
                "SELECT ",
                sql_i64!("last_seq"),
                ",",
                sql_i64!("ack"),
                ",",
                sql_i64!("peer_revision"),
                " FROM object_protocol_outbound WHERE dst=?1"
            ),
            &[Text(dst)],
            |row| Ok((row.i64(0)?, row.i64(1)?, row.i64(2)?)),
        )?;
        row.map_or(
            Ok((0, 0, self.object.codec.previous)),
            |(last, ack, peer)| {
                let peer = u32::try_from(peer)
                    .map_err(|_| Error::Protocol("invalid stored peer revision"))?;
                Ok((last, ack, peer))
            },
        )
    }

    /// The contiguous sender acknowledgement watermark to send with deliveries
    /// and in a final prune call when the stream drains.
    pub fn ack_watermark(&self, dst: &str) -> Result<i64> {
        Ok(self.outbound(dst)?.1)
    }

    /// Read a bounded batch of committed frames in sequence order, starting
    /// at the first unacknowledged sequence. Never re-encode at a new revision.
    pub fn pending(&self, dst: &str, limit: u32) -> Result<Vec<Envelope>> {
        let mut frames = Vec::new();
        self.tx.visit(
            "SELECT frame FROM object_protocol_outbox WHERE dst=?1 ORDER BY seq LIMIT ?2",
            &[Text(dst), I64(i64::from(limit))],
            |row| {
                frames.push(serde_json::from_str(row.text(0)?));
                Ok(())
            },
        )?;
        frames
            .into_iter()
            .map(|frame| frame.map_err(Error::from))
            .collect()
    }

    /// Apply one delivery. Expectations are read-only. On a match, the effect,
    /// receipt, and inbox advance commit together. The effect encodes its reply
    /// at the revision given to it, which can be lower than the local ceiling.
    pub fn receive(
        &self,
        envelope: &Envelope,
        ack: i64,
        check: impl FnOnce(&S, &Expectations) -> Result<bool>,
        apply: impl FnOnce(&Self, &Envelope, u32) -> Result<Value>,
    ) -> Result<Delivery> {
        let codec = self.object.codec;
        if envelope.stream.dst != self.object.id || envelope.seq <= 0 {
            return Err(Error::Protocol("misrouted or invalid object sequence"));
        }
        if envelope.proto > codec.newest() {
            return Ok(Delivery::RetryLater);
        }
        if !codec.reads(envelope.proto) {
            return Err(Error::WireRevision(envelope.proto));
        }
        let src = &envelope.stream.src;
        let (last, watermark) = self.inbound(src)?;
        let watermark = self.prune(src, last, watermark, ack)?;
        let reply_proto = codec.writes().min(envelope.proto);
        let receipt = |settlement| Receipt {
            proto: reply_proto,
            admitted_revision: codec.newest(),
            stream: envelope.stream.clone(),
            seq: envelope.seq,
            msg_id: envelope.msg_id.clone(),
            settlement,
        };
        if envelope.seq <= last {
            if envelope.seq <= watermark {
                return Ok(Delivery::Receipt(receipt(Settlement::AlreadyApplied)));
            }
            let frame = self
                .tx
                .optional(
                    "SELECT frame FROM object_protocol_receipt WHERE src=?1 AND seq=?2",
                    &[Text(src), I64(envelope.seq)],
                    |row| Ok(row.text(0)?.to_owned()),
                )?
                .ok_or(Error::Protocol("missing committed receipt"))?;
            let stored: Receipt = serde_json::from_str(&frame)?;
            if stored.msg_id != envelope.msg_id {
                return Err(Error::Protocol(
                    "message ID changed at an existing sequence",
                ));
            }
            return Ok(Delivery::Receipt(stored));
        }
        let expected = next(last)?;
        if envelope.seq != expected {
            return Ok(Delivery::Gap { expected });
        }
        let result = if check(self.tx, &envelope.expect)? {
            Settlement::Applied(apply(self, envelope, reply_proto)?)
        } else {
            Settlement::Fenced
        };
        let receipt = receipt(result);
        self.tx.run(
            "INSERT INTO object_protocol_inbox VALUES(?1,?2,?3)
             ON CONFLICT(src) DO UPDATE SET last_seq=excluded.last_seq",
            &[Text(src), I64(envelope.seq), I64(watermark)],
        )?;
        self.tx.run(
            "INSERT INTO object_protocol_receipt VALUES(?1,?2,?3)",
            &[
                Text(src),
                I64(envelope.seq),
                Text(&serde_json::to_string(&receipt)?),
            ],
        )?;
        Ok(Delivery::Receipt(receipt))
    }

    fn inbound(&self, src: &str) -> Result<(i64, i64)> {
        Ok(self
            .tx
            .optional(
                concat!(
                    "SELECT ",
                    sql_i64!("last_seq"),
                    ",",
                    sql_i64!("ack"),
                    " FROM object_protocol_inbox WHERE src=?1"
                ),
                &[Text(src)],
                |row| Ok((row.i64(0)?, row.i64(1)?)),
            )?
            .unwrap_or_default())
    }

    /// Prune acknowledged receipts when no additional delivery will carry the
    /// watermark. An old watermark is ignored; an uncommitted one is refused.
    pub fn prune_receipts(&self, src: &str, ack: i64) -> Result<()> {
        let (last, watermark) = self.inbound(src)?;
        self.prune(src, last, watermark, ack)?;
        Ok(())
    }

    fn prune(&self, src: &str, last: i64, watermark: i64, ack: i64) -> Result<i64> {
        if !(0..=last).contains(&ack) {
            return Err(Error::Protocol(
                "ack watermark exceeds committed receiver state",
            ));
        }
        if ack > watermark {
            self.tx.run(
                "UPDATE object_protocol_inbox SET ack=?2 WHERE src=?1",
                &[Text(src), I64(ack)],
            )?;
            self.tx.run(
                "DELETE FROM object_protocol_receipt WHERE src=?1 AND seq<=?2",
                &[Text(src), I64(ack)],
            )?;
        }
        Ok(ack.max(watermark))
    }

    /// Acknowledge the next committed receipt, deleting that head and its
    /// timer. `settle` commits sender-side reconciliation (also for success
    /// replies) before the sender may advertise the resulting watermark.
    /// Duplicate acknowledgements do not invoke `settle` again.
    pub fn acknowledge(
        &self,
        receipt: &Receipt,
        now: i64,
        settle: impl FnOnce(&Self, &Envelope, &Receipt) -> Result<()>,
    ) -> Result<()> {
        if receipt.stream.src != self.object.id || receipt.seq <= 0 {
            return Err(Error::Protocol("misrouted or invalid object receipt"));
        }
        let dst = &receipt.stream.dst;
        let (last, ack, _) = self.outbound(dst)?;
        if receipt.seq <= ack {
            return Ok(());
        }
        if receipt.seq != next(ack)?
            || receipt.seq > last
            || receipt.settlement == Settlement::AlreadyApplied
        {
            return Err(Error::Protocol(
                "receipt does not settle the next pending sequence",
            ));
        }
        let codec = self.object.codec;
        if !codec.reads(receipt.proto) {
            return Err(Error::WireRevision(receipt.proto));
        }
        let frame = self
            .tx
            .optional(
                "SELECT frame FROM object_protocol_outbox WHERE dst=?1 AND seq=?2",
                &[Text(dst), I64(receipt.seq)],
                |row| Ok(row.text(0)?.to_owned()),
            )?
            .ok_or(Error::Protocol("missing pending outbox frame"))?;
        let envelope: Envelope = serde_json::from_str(&frame)?;
        if envelope.msg_id != receipt.msg_id
            || receipt.proto > envelope.proto
            || receipt.admitted_revision < envelope.proto
        {
            return Err(Error::Protocol(
                "receipt does not match the pending envelope",
            ));
        }
        if receipt.settlement == Settlement::Fenced {
            self.tx.run(
                "INSERT INTO object_protocol_fenced VALUES(?1,?2)",
                &[Text(dst), Text(&receipt.msg_id)],
            )?;
        }
        self.tx.run(
            "UPDATE object_protocol_outbound SET ack=?2,peer_revision=?3 WHERE dst=?1",
            &[
                Text(dst),
                I64(receipt.seq),
                I64(i64::from(receipt.admitted_revision)),
            ],
        )?;
        self.tx.run(
            "DELETE FROM object_protocol_outbox WHERE dst=?1 AND seq=?2",
            &[Text(dst), I64(receipt.seq)],
        )?;
        self.delete_redelivery(dst)?;
        if receipt.seq < last {
            self.arm_redelivery(dst, next(receipt.seq)?, now)?;
        }
        settle(self, &envelope, receipt)
    }

    /// Move the stream's redelivery deadline after a transport failure. A
    /// late failure for a head that was already acknowledged changes nothing.
    /// The caller supplies jittered backoff and performs no RPC inside SQL.
    pub fn retry_at(&self, dst: &str, seq: i64, deadline: i64) -> Result<bool> {
        let (last, ack, _) = self.outbound(dst)?;
        let current = ack < last && seq == next(ack)?;
        if current {
            self.arm_redelivery(dst, seq, deadline)?;
        }
        Ok(current)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "protocol_tests.rs"]
mod tests;
