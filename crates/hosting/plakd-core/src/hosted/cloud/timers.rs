use super::sql::{
    self,
    Bind::{I64, Null, Text, U64},
    Sql, sql_i64,
};
use super::{Error, ObjectTransaction, Result};

const REDELIVERY: &str = "redelivery";

/// A timer consumed in the transaction that records its local effect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalTimerKind {
    /// Renew the current generation's runner owner.
    OwnerRenewal,
    /// Settle a wait-agent deadline.
    WaitAgent,
    /// Stage a child's initial Start after its genesis receipt.
    ChildStart,
    /// Release an idle session.
    IdleRelease,
    /// Run retention or garbage collection.
    Retention,
    /// Release one consumed or withdrawn command's images in Home.
    ImageRelease,
    /// Sweep expired browser socket credentials.
    SocketExpiry,
    /// Resume or keep alive a line's unsettled work.
    LineDrive,
    /// Send, resend or schedule one tree VCS stage step.
    VcsStep,
    /// Ask a line's runner whether a promoted job ended while it was idle.
    JobWatch,
    /// Resubmit a root turn once its account's usage limit resets.
    LimitReset,
    /// Ask the gateway how a login of an app went. The key is the time Home
    /// stops asking, then the account, then a hash of the attempt.
    SignInWatch,
}

impl LocalTimerKind {
    const fn name(self) -> &'static str {
        match self {
            Self::OwnerRenewal => "owner_renewal",
            Self::WaitAgent => "wait_agent",
            Self::ChildStart => "child_start",
            Self::IdleRelease => "idle_release",
            Self::Retention => "retention",
            Self::ImageRelease => "image_release",
            Self::SocketExpiry => "socket_expiry",
            Self::LineDrive => "line_drive",
            Self::VcsStep => "vcs_step",
            Self::JobWatch => "job_watch",
            Self::LimitReset => "limit_reset",
            Self::SignInWatch => "sign_in_watch",
        }
    }

    fn parse(name: &str) -> std::result::Result<Self, sql::Error> {
        match name {
            "owner_renewal" => Ok(Self::OwnerRenewal),
            "wait_agent" => Ok(Self::WaitAgent),
            "child_start" => Ok(Self::ChildStart),
            "idle_release" => Ok(Self::IdleRelease),
            "retention" => Ok(Self::Retention),
            "image_release" => Ok(Self::ImageRelease),
            "socket_expiry" => Ok(Self::SocketExpiry),
            "line_drive" => Ok(Self::LineDrive),
            "vcs_step" => Ok(Self::VcsStep),
            "job_watch" => Ok(Self::JobWatch),
            "limit_reset" => Ok(Self::LimitReset),
            "sign_in_watch" => Ok(Self::SignInWatch),
            _ => Err(sql::Error::Shape),
        }
    }
}

/// The effect due for a durable timer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DueTimer {
    /// Retry from this outbox head. Only its acknowledgement deletes it.
    Redelivery {
        /// Destination object.
        dst: String,
        /// First pending sequence.
        seq: i64,
    },
    /// Run an object-local effect.
    Local {
        /// The local effect to run.
        kind: LocalTimerKind,
        /// Object-local resource identifier.
        key: String,
    },
}

/// One alarm input, valid only for the generation that scheduled it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Timer {
    /// Generation that owns the timer.
    pub generation: u64,
    /// Unix time in milliseconds.
    pub deadline: i64,
    /// The work due.
    pub effect: DueTimer,
}

impl Timer {
    /// The key of a local timer of `kind`.
    pub(super) fn local(&self, kind: LocalTimerKind) -> Option<&str> {
        match &self.effect {
            DueTimer::Local { kind: held, key } if *held == kind => Some(key),
            _ => None,
        }
    }
}

pub(super) const SCHEMA: &[(&str, &str)] = &[
    (
        "object_protocol_timer",
        "CREATE TABLE object_protocol_timer(
            kind TEXT NOT NULL, key TEXT NOT NULL, generation BLOB NOT NULL,
            deadline INTEGER NOT NULL, seq INTEGER, PRIMARY KEY(kind,key)) WITHOUT ROWID",
    ),
    (
        "object_protocol_timer_due",
        "CREATE INDEX object_protocol_timer_due
         ON object_protocol_timer(generation,deadline,kind,key)",
    ),
];

pub(super) fn rebuild(tx: &impl Sql, generation: u64, now: i64) -> Result<()> {
    // Image releases and sign-in watches are themselves the durable work
    // record. Unlike the drive timer they cannot be inferred from the
    // remaining queue.
    let release = Text(LocalTimerKind::ImageRelease.name());
    let watch = Text(LocalTimerKind::SignInWatch.name());
    tx.run(
        "DELETE FROM object_protocol_timer WHERE kind NOT IN (?1,?2)",
        &[release, watch],
    )?;
    tx.run(
        "UPDATE object_protocol_timer SET generation=?1",
        &[U64(generation)],
    )?;
    tx.run(
        "INSERT INTO object_protocol_timer
         SELECT ?1,dst,?2,?3,ack+1 FROM object_protocol_outbound WHERE ack<last_seq",
        &[Text(REDELIVERY), U64(generation), I64(now)],
    )?;
    Ok(())
}

impl<S: Sql> ObjectTransaction<'_, S> {
    /// The time to program the object's one alarm, or none to clear it.
    /// Publish this after committing the local transaction.
    pub fn next_alarm(&self) -> Result<Option<i64>> {
        self.tx
            .optional(
                concat!(
                    "SELECT ",
                    sql_i64!("deadline"),
                    " FROM object_protocol_timer WHERE generation=?1 ORDER BY deadline LIMIT 1"
                ),
                &[U64(self.object.generation())],
                |row| row.i64(0),
            )
            .map_err(Error::from)
    }

    /// Read the next due work in alarm order, bounded by the caller's limit.
    pub fn due_timers(&self, now: i64, limit: u32) -> Result<Vec<Timer>> {
        let generation = self.object.generation();
        let mut timers = Vec::new();
        self.tx.visit(
            concat!("SELECT kind,key,", sql_i64!("deadline"), ",", sql_i64!("seq"),
                " FROM object_protocol_timer WHERE generation=?1 AND deadline<=?2 ORDER BY deadline,kind,key LIMIT ?3"),
            &[U64(generation), I64(now), I64(i64::from(limit))],
            |row| {
                let kind = row.text(0)?;
                let key = row.text(1)?.to_owned();
                let effect = if kind == REDELIVERY {
                    DueTimer::Redelivery { dst: key, seq: row.i64(3)? }
                } else {
                    DueTimer::Local { kind: LocalTimerKind::parse(kind)?, key }
                };
                timers.push(Timer { generation, deadline: row.i64(2)?, effect });
                Ok(())
            },
        )?;
        Ok(timers)
    }

    /// Move an existing deadline forward only when the new timer is earlier.
    pub(super) fn arm_earlier(&self, kind: LocalTimerKind, key: &str, deadline: i64) -> Result<()> {
        self.tx.run("INSERT INTO object_protocol_timer VALUES(?1,?2,?3,?4,NULL)
             ON CONFLICT(kind,key) DO UPDATE SET generation=excluded.generation,
             deadline=excluded.deadline,seq=NULL WHERE generation<>excluded.generation OR deadline>excluded.deadline",
             &[Text(kind.name()), Text(key), U64(self.object.generation()), I64(deadline)])?;
        Ok(())
    }

    /// Insert or replace an object-local timer for this generation.
    pub fn set_timer(&self, kind: LocalTimerKind, key: &str, deadline: i64) -> Result<()> {
        self.set(kind.name(), key, deadline, None)
    }

    /// Cancel an object-local timer when its committed cause no longer holds.
    pub fn cancel_timer(&self, kind: LocalTimerKind, key: &str) -> Result<()> {
        self.delete(kind.name(), key)?;
        Ok(())
    }

    /// Claim a previously read local timer before executing its effect in the
    /// same transaction. If false, do not execute it. An obsolete generation,
    /// deadline, or already consumed row cannot claim the effect again.
    pub fn take_timer(&self, timer: &Timer, now: i64) -> Result<bool> {
        let DueTimer::Local { kind, key } = &timer.effect else {
            return Err(Error::Protocol(
                "redelivery timers are removed by acknowledgement",
            ));
        };
        if timer.generation != self.object.generation() || timer.deadline > now {
            return Ok(false);
        }
        let deleted = self.tx.run(
            "DELETE FROM object_protocol_timer WHERE kind=?1 AND key=?2 AND generation=?3 AND deadline=?4",
            &[Text(kind.name()), Text(key), U64(timer.generation), I64(timer.deadline)],
        )?;
        Ok(deleted == 1)
    }

    /// The deadline of one local timer for this activation, if armed.
    pub(super) fn timer_deadline(&self, kind: LocalTimerKind, key: &str) -> Result<Option<i64>> {
        Ok(self.tx.optional(
            concat!(
                "SELECT ",
                sql_i64!("deadline"),
                " FROM object_protocol_timer WHERE kind=?1 AND key=?2 AND generation=?3"
            ),
            &[Text(kind.name()), Text(key), U64(self.object.generation())],
            |row| row.i64(0),
        )?)
    }

    /// Whether the stream's redelivery is due at `now`, or none is armed.
    pub(super) fn redelivery_due(&self, dst: &str, now: i64) -> Result<bool> {
        let deadline = self.tx.optional(
            concat!(
                "SELECT ",
                sql_i64!("deadline"),
                " FROM object_protocol_timer WHERE kind=?1 AND key=?2 AND generation=?3"
            ),
            &[Text(REDELIVERY), Text(dst), U64(self.object.generation())],
            |row| row.i64(0),
        )?;
        Ok(deadline.is_none_or(|deadline| deadline <= now))
    }

    pub(super) fn arm_redelivery(&self, dst: &str, seq: i64, deadline: i64) -> Result<()> {
        self.set(REDELIVERY, dst, deadline, Some(seq))
    }

    pub(super) fn delete_redelivery(&self, dst: &str) -> Result<()> {
        self.delete(REDELIVERY, dst)?;
        Ok(())
    }

    fn set(&self, kind: &str, key: &str, deadline: i64, seq: Option<i64>) -> Result<()> {
        self.tx.run(
            "INSERT INTO object_protocol_timer VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(kind,key) DO UPDATE SET generation=excluded.generation,
             deadline=excluded.deadline,seq=excluded.seq",
            &[
                Text(kind),
                Text(key),
                U64(self.object.generation()),
                I64(deadline),
                seq.map_or(Null, I64),
            ],
        )?;
        Ok(())
    }

    fn delete(&self, kind: &str, key: &str) -> Result<usize> {
        Ok(self.tx.run(
            "DELETE FROM object_protocol_timer WHERE kind=?1 AND key=?2 AND generation=?3",
            &[Text(kind), Text(key), U64(self.object.generation())],
        )?)
    }
}
