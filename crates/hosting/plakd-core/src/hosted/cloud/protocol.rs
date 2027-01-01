use plakd_wire_types::topology::AttemptId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::sql::{
    self, Admission,
    Bind::{I64, Text},
    SchemaStep, Sql, sql_i64,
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
    /// The operation settled with this reply body, which may be a domain refusal.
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

/// The fenced receipt an object whose storage was refused for good answers
/// `envelope` with, having written nothing: its sender settles the message
/// instead of retrying it forever. `revision` is the object's wire revision.
#[must_use]
pub fn fenced_delivery(envelope: &Envelope, revision: u32) -> Delivery {
    Delivery::Receipt(Receipt {
        proto: revision.min(envelope.proto),
        admitted_revision: revision,
        stream: envelope.stream.clone(),
        seq: envelope.seq,
        msg_id: envelope.msg_id.clone(),
        settlement: Settlement::Fenced,
    })
}

/// The result of offering a receipt to the sender.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Acknowledgement {
    /// The outbox head and reconciliation settled in this transaction.
    Settled,
    /// No outbox head was settled. A future receipt can be offered again
    /// once its predecessors have settled.
    Skipped,
}

const DELIVERY_WINDOW: u32 = 256;
const SETTLED_IDS_PER_STREAM: i64 = 256;

const SCHEMA: &[(&str, &str)] = &[
    (
        "object_protocol_outbound",
        "CREATE TABLE object_protocol_outbound(
        dst TEXT PRIMARY KEY, last_seq INTEGER NOT NULL, ack INTEGER NOT NULL,
        peer_revision INTEGER NOT NULL) WITHOUT ROWID",
    ),
    (
        "object_protocol_outbox",
        "CREATE TABLE object_protocol_outbox(
        dst TEXT NOT NULL, seq INTEGER NOT NULL, msg_id TEXT NOT NULL, frame TEXT NOT NULL,
        PRIMARY KEY(dst,seq), UNIQUE(dst,msg_id)) WITHOUT ROWID",
    ),
    (
        "object_protocol_settled",
        "CREATE TABLE object_protocol_settled(
        dst TEXT NOT NULL, seq INTEGER NOT NULL, msg_id TEXT NOT NULL,
        PRIMARY KEY(dst,seq), UNIQUE(dst,msg_id)) WITHOUT ROWID",
    ),
    (
        "object_protocol_inbox",
        "CREATE TABLE object_protocol_inbox(
        src TEXT PRIMARY KEY, last_seq INTEGER NOT NULL, ack INTEGER NOT NULL) WITHOUT ROWID",
    ),
    (
        "object_protocol_receipt",
        "CREATE TABLE object_protocol_receipt(
        src TEXT NOT NULL, seq INTEGER NOT NULL, frame TEXT NOT NULL,
        PRIMARY KEY(src,seq)) WITHOUT ROWID",
    ),
];

fn protocol_schema(tx: &impl Sql, step: SchemaStep) -> Result<()> {
    let schema = SCHEMA.iter().chain(super::timers::SCHEMA);
    match step {
        SchemaStep::Create(_) => {
            for (_, ddl) in schema {
                tx.run(ddl, &[])?;
            }
        }
        SchemaStep::Validate(_) => {
            if !sql::has_schema(tx, schema)? {
                return Err(Error::Protocol("unexpected object protocol schema"));
            }
        }
        SchemaStep::MigrateTo(_) => {}
    }
    Ok(())
}

/// A durable object instance admission. Keep this handle for one activation.
#[derive(Debug)]
pub struct Object {
    id: String,
    admission: Admission,
    codec: RevisionCodec,
}

impl Object {
    /// Admit once per activation in the enclosing local transaction. It
    /// migrates each crossed storage revision, advances the shared generation
    /// and rebuilds redelivery timers from committed outbox heads. Derive
    /// other timers from local state in that transaction, and publish this
    /// handle only after it commits.
    ///
    /// `schema` runs the object-specific create, validate, and migration
    /// steps alongside the kernel's schema in the same transaction.
    ///
    /// # Errors
    /// Returns an error for a mismatched object identity, unsupported stored
    /// revision, exhausted generation counter, or a failed SQL operation.
    #[cfg(test)]
    pub fn admit<S: Sql>(
        tx: &S,
        id: String,
        codec: RevisionCodec,
        now: i64,
        mut schema: impl FnMut(&S, SchemaStep) -> Result<()>,
    ) -> Result<Self> {
        let admission = sql::admit_in(
            tx,
            &id,
            u64::from(codec.writes()),
            u64::from(codec.newest()),
            |tx, step| {
                protocol_schema(tx, step)?;
                schema(tx, step)
            },
        )?;
        Self::attach(tx, id, admission, codec, now)
    }

    /// The kernel's tables, for an owner whose storage admission also
    /// covers this object.
    pub fn tables() -> impl Iterator<Item = &'static str> {
        SCHEMA
            .iter()
            .chain(super::timers::SCHEMA)
            .map(|(name, _)| *name)
    }

    /// Runs the kernel's schema step inside an owner's storage admission.
    ///
    /// # Errors
    /// Returns an error if a validated kernel table differs or SQL fails.
    pub fn schema<S: Sql>(tx: &S, step: SchemaStep) -> Result<()> {
        protocol_schema(tx, step)
    }

    /// Binds the kernel to an admission another storage owner ran in this
    /// transaction, after [`Object::schema`] took part in its schema steps.
    /// The admission generation fences both. Publish the handle only after
    /// the transaction commits.
    ///
    /// # Errors
    /// Returns an error if the admission is not current or timers cannot be rebuilt.
    pub fn attach<S: Sql>(
        tx: &S,
        id: String,
        admission: Admission,
        codec: RevisionCodec,
        now: i64,
    ) -> Result<Self> {
        admission.require_current(tx)?;
        super::timers::rebuild(tx, admission.generation(), now)?;
        Ok(Self {
            id,
            admission,
            codec,
        })
    }

    /// The stable object ID that names this object's streams.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// This activation's durable generation.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.admission.generation()
    }

    /// Bind protocol operations and local state changes to the same transaction.
    /// Propagate operation errors out of the enclosing transaction to roll back.
    ///
    /// # Errors
    /// Returns an error if this handle is stale or the admission row is unreadable.
    pub fn bind<'a, S: Sql>(&'a self, tx: &'a S) -> Result<ObjectTransaction<'a, S>> {
        self.admission
            .require_current(tx)
            .map_err(|error| match error {
                sql::Error::Fenced => Error::StaleGeneration,
                other => Error::Sql(other),
            })?;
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

    /// The last message to `dst` whose ID starts with `prefix`, among those
    /// pending or recently settled: its ID, and whether it is pending.
    pub fn last_sent(&self, dst: &str, prefix: &str) -> Result<Option<(String, bool)>> {
        Ok(self.tx.optional(
            "SELECT msg_id,pending FROM (
                SELECT seq,msg_id,'pending' AS pending FROM object_protocol_outbox WHERE dst=?1
                UNION ALL SELECT seq,msg_id,'' FROM object_protocol_settled WHERE dst=?1)
             WHERE substr(msg_id,1,length(?2))=?2 ORDER BY seq DESC LIMIT 1",
            &[Text(dst), Text(prefix)],
            |row| Ok((row.text(0)?.to_owned(), !row.text(1)?.is_empty())),
        )?)
    }

    /// Queue a message with its cause. The encoder receives the peer's last
    /// admitted revision clamped to the local write range. When starting an
    /// idle stream, its timer uses the caller's `first_retry_at` deadline.
    /// The cause must deduplicate stable message IDs beyond the bounded
    /// recent-settlement window.
    pub fn enqueue(
        &self,
        dst: &str,
        msg_id: &str,
        expect: Expectations,
        first_retry_at: i64,
        encode: impl FnOnce(u32) -> Result<Value>,
    ) -> Result<Envelope> {
        let tx = self.tx;
        let codec = self.object.codec;
        let exists = tx
            .optional(
                "SELECT 'present' FROM object_protocol_outbox WHERE dst=?1 AND msg_id=?2
             UNION ALL SELECT 'present' FROM object_protocol_settled WHERE dst=?1 AND msg_id=?2 LIMIT 1",
                &[Text(dst), Text(msg_id)],
                |_| Ok(()),
            )?;
        if exists.is_some() {
            return Err(Error::MessageIdInUse);
        }
        let (last, ack, peer) = self.outbound(dst)?;
        let proto = codec.writes().min(peer).max(codec.previous);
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
            self.arm_redelivery(dst, envelope.seq, first_retry_at)?;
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

    /// The contiguous sender acknowledgement watermark. Read it with
    /// `pending` and send both only after the reading transaction commits.
    /// Send the final committed watermark in a prune call when the stream drains.
    pub fn ack_watermark(&self, dst: &str) -> Result<i64> {
        Ok(self.outbound(dst)?.1)
    }

    /// Whether `msg_id` is still pending acknowledgement in the outbox to `dst`.
    pub fn is_pending(&self, dst: &str, msg_id: &str) -> Result<bool> {
        Ok(self
            .tx
            .optional(
                "SELECT msg_id FROM object_protocol_outbox WHERE dst=?1 AND msg_id=?2",
                &[Text(dst), Text(msg_id)],
                |_| Ok(()),
            )?
            .is_some())
    }

    /// Read a bounded batch of committed frames in sequence order, starting
    /// at the first unacknowledged sequence. The delivery window caps the
    /// eligible in-flight sequences so a missed final prune leaves at most
    /// one window of receipts per stream. Never re-encode at a new revision.
    pub fn pending(&self, dst: &str, limit: u32) -> Result<Vec<Envelope>> {
        let mut frames = Vec::new();
        self.tx.visit(
            "SELECT frame FROM object_protocol_outbox WHERE dst=?1 ORDER BY seq LIMIT ?2",
            &[Text(dst), I64(i64::from(limit.min(DELIVERY_WINDOW)))],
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
    /// Domain refusals belong in the applied reply body; errors roll back the
    /// operation and leave the sequence pending. The sender's watermark must
    /// already be committed on the sender before it is advertised here.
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
        let src = &envelope.stream.src;
        let (last, watermark) = self.inbound(src)?;
        if envelope.seq > last && !codec.reads(envelope.proto) {
            return Err(Error::WireRevision(envelope.proto));
        }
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
    /// Duplicate and out-of-order receipts are skipped without invoking
    /// `settle`. A successor head uses the supplied `next_retry_at` deadline.
    pub fn acknowledge(
        &self,
        receipt: &Receipt,
        next_retry_at: i64,
        settle: impl FnOnce(&Self, &Envelope, &Receipt) -> Result<()>,
    ) -> Result<Acknowledgement> {
        if receipt.stream.src != self.object.id || receipt.seq <= 0 {
            return Ok(Acknowledgement::Skipped);
        }
        let dst = &receipt.stream.dst;
        let (last, ack, _) = self.outbound(dst)?;
        if receipt.seq <= ack || receipt.seq > last || receipt.seq != next(ack)? {
            return Ok(Acknowledgement::Skipped);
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
        // A legitimately pruned receipt can only be for a sequence the
        // sender already acknowledged; it cannot settle a pending head.
        if receipt.settlement == Settlement::AlreadyApplied {
            return Ok(Acknowledgement::Skipped);
        }
        self.tx.run(
            "INSERT INTO object_protocol_settled VALUES(?1,?2,?3)",
            &[Text(dst), I64(receipt.seq), Text(&receipt.msg_id)],
        )?;
        self.tx.run(
            "DELETE FROM object_protocol_settled WHERE dst=?1 AND seq<=?2",
            &[
                Text(dst),
                I64(receipt.seq.saturating_sub(SETTLED_IDS_PER_STREAM)),
            ],
        )?;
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
            self.arm_redelivery(dst, next(receipt.seq)?, next_retry_at)?;
        }
        settle(self, &envelope, receipt)?;
        Ok(Acknowledgement::Settled)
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
