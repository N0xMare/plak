//! Column encodings, segment chunking, bounded statements and the session
//! row, shared by every row operation.

use plakous_agent::internal::rows::{
    AttemptOutcome, AttemptPurpose, CallKind, CallOutcome, Head, ITEM_PART_BYTES,
    MAX_ROW_BODY_BYTES, RootId, SegmentRow, SessionRow, SessionState,
};
use plakous_agent::internal::{
    BranchRevision, FeedChange, FeedCodecError, FeedRecord, FeedSeq, FeedTail, LineOrigin,
    RuntimeDurability, SessionHead, SessionRevision, SessionStoreError, SessionWorkflowId,
    StoreCapacityBound, StoreInvalidReason, Timestamp,
};
use plakous_model::{HistorySegment, HistorySegmentKind, SessionId};

use crate::sessions::store::sql::{
    self, Bindings, MAX_SAFE_INTEGER, OptionalExtension, Row, Sql, SqlError, bind, bound_row_fits,
    exact_bindings, within_limits,
};

pub(super) type Result<T> = std::result::Result<T, SessionStoreError>;

pub(super) fn map(error: SqlError) -> SessionStoreError {
    sql::map_error(error)
}

pub(super) const fn corrupt() -> SessionStoreError {
    SessionStoreError::corrupt()
}

pub(super) const fn topology() -> SessionStoreError {
    SessionStoreError::Invalid(StoreInvalidReason::CheckpointCommitTopology)
}

/// A stored integer: below 2^53, so the Durable Object host carries it
/// exactly as a double.
pub(super) fn int(value: u64) -> Result<i64> {
    i64::try_from(value)
        .ok()
        .filter(|value| *value <= MAX_SAFE_INTEGER)
        .ok_or_else(|| {
            SessionStoreError::capacity(
                StoreCapacityBound::SqliteInteger,
                value,
                MAX_SAFE_INTEGER.unsigned_abs(),
            )
        })
}

pub(super) fn unsigned(value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|_| corrupt())
}

pub(super) fn body_fits(bytes: usize) -> Result<()> {
    if bytes <= MAX_ROW_BODY_BYTES {
        return Ok(());
    }
    Err(SessionStoreError::capacity(
        StoreCapacityBound::ObjectBytes,
        u64::try_from(bytes).unwrap_or(u64::MAX),
        MAX_ROW_BODY_BYTES as u64,
    ))
}

/// Moves the stored aggregate usage by `[checkpoints, objects, bytes]`,
/// in the transaction of the rows that changed it.
pub(super) fn account<C: Sql>(c: &C, delta: [i64; 3]) -> Result<()> {
    if delta == [0; 3] {
        return Ok(());
    }
    exactly_one(exec(
        c,
        "UPDATE store_meta SET checkpoints = checkpoints + ?1, objects = objects + ?2,
            object_bytes = object_bytes + ?3 WHERE id = 1",
        bind![delta[0], delta[1], delta[2]],
    )?)
}

/// A count or length as a usage delta.
pub(super) fn delta(value: usize) -> Result<i64> {
    i64::try_from(value).map_err(|_| corrupt())
}

pub(super) fn exactly_one(changed: usize) -> Result<()> {
    if changed == 1 { Ok(()) } else { Err(corrupt()) }
}

// The largest stored body. The runtime holds operation requests to 64 MiB
// and command receipts to 4 MiB; phase evidence has no bound below this one.
const MAX_RECORD_BYTES: usize = 256 * 1024 * 1024;

/// Part zero lives on the owning row. Only journal bindings have more
/// than one version of the same phase.
pub(super) enum Body<'a> {
    Command(&'a str),
    Terminal(&'a str),
    Call(u64, i64),
    Attempt(&'a str, i64, i64),
}

impl Body<'_> {
    fn key(&self) -> (&'static str, std::borrow::Cow<'_, str>, i64, i64) {
        match *self {
            Self::Command(id) => ("command", id.into(), 0, 0),
            Self::Terminal(id) => ("terminal", id.into(), 0, 0),
            Self::Call(op, phase) => ("call", op.to_string().into(), phase, 0),
            Self::Attempt(id, phase, seq) => ("attempt", id.into(), phase, seq),
        }
    }

    pub(super) fn clear(&self, c: &impl Sql, session: &str) -> Result<()> {
        let (kind, owner, phase, seq) = self.key();
        exec(
            c,
            "DELETE FROM body_parts WHERE session_id = ?1 AND kind = ?2
            AND owner = ?3 AND phase = ?4 AND seq = ?5",
            bind![session, kind, owner.as_ref(), phase, seq],
        )?;
        Ok(())
    }

    pub(super) fn write<'b>(
        &self,
        c: &impl Sql,
        session: &str,
        bytes: &'b [u8],
    ) -> Result<(&'b [u8], i64)> {
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(SessionStoreError::capacity(
                StoreCapacityBound::ObjectBytes,
                bytes.len() as u64,
                MAX_RECORD_BYTES as u64,
            ));
        }
        if matches!(self, Self::Command(_)) {
            self.clear(c, session)?;
        }
        if matches!(self, Self::Call(..) | Self::Attempt(..)) {
            // Part zero lives on the owning row; usage counts every byte.
            let overflow = bytes.len().div_ceil(ITEM_PART_BYTES).saturating_sub(1);
            account(c, [0, delta(overflow)?, delta(bytes.len())?])?;
        }
        if bytes.len() > ITEM_PART_BYTES {
            let (kind, owner, phase, seq) = self.key();
            for (part, chunk) in bytes.chunks(ITEM_PART_BYTES).enumerate().skip(1) {
                exactly_one(exec(
                    c,
                    "INSERT INTO body_parts (session_id, kind, owner, phase, seq, part, bytes)
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    bind![
                        session,
                        kind,
                        owner.as_ref(),
                        phase,
                        seq,
                        int(part as u64)?,
                        chunk
                    ],
                )?)?;
            }
        }
        Ok((
            &bytes[..bytes.len().min(ITEM_PART_BYTES)],
            int(bytes.len() as u64)?,
        ))
    }

    pub(super) fn read(
        &self,
        c: &impl Sql,
        session: &str,
        row: &Row<'_>,
        index: usize,
    ) -> Result<Option<Vec<u8>>> {
        let Some(mut bytes) = opt_blob_at(row, index)? else {
            return if opt_int_at(row, index + 1)?.is_none() {
                Ok(None)
            } else {
                Err(corrupt())
            };
        };
        let len = usize::try_from(int_at(row, index + 1)?).map_err(|_| corrupt())?;
        if len > MAX_RECORD_BYTES || bytes.len() != len.min(ITEM_PART_BYTES) {
            return Err(corrupt());
        }
        if len > ITEM_PART_BYTES {
            let (kind, owner, phase, seq) = self.key();
            let mut query = c
                .select(
                    "SELECT part, bytes FROM body_parts WHERE session_id = ?1
                AND kind = ?2 AND owner = ?3 AND phase = ?4 AND seq = ?5 ORDER BY part",
                )
                .map_err(map)?;
            let mut parts = query
                .scan(bind![session, kind, owner.as_ref(), phase, seq])
                .map_err(map)?;
            while let Some(part) = parts.next().map_err(map)? {
                let chunk = blob_at(part, 1)?;
                if uint_at(part, 0)? != (bytes.len() / ITEM_PART_BYTES) as u64
                    || chunk.len() != (len - bytes.len()).min(ITEM_PART_BYTES)
                {
                    return Err(corrupt());
                }
                bytes.extend_from_slice(&chunk);
            }
            if bytes.len() != len {
                return Err(corrupt());
            }
        }
        Ok(Some(bytes))
    }
}

/// Runs one statement under the Durable Object transport limits on every
/// backend, so a write the hosted store would refuse is refused natively.
pub(super) fn exec<C: Sql>(c: &C, statement: &str, bindings: Bindings<'_>) -> Result<usize> {
    if !within_limits(statement, bindings) || !bound_row_fits(bindings) {
        let bytes = bindings.iter().map(|bind| match bind.value() {
            sql::Value::Text(text) => text.len(),
            sql::Value::Blob(bytes) => bytes.len(),
            _ => 8,
        });
        return Err(SessionStoreError::capacity(
            StoreCapacityBound::ObjectBytes,
            u64::try_from(bytes.sum::<usize>()).unwrap_or(u64::MAX),
            sql::MAX_VALUE as u64,
        ));
    }
    let changed = c
        .run(&exact_bindings(statement, bindings), bindings)
        .map_err(map)?;
    #[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
    if changed != 0 {
        super::trace::changed(statement);
    }
    Ok(changed)
}

/// Reads at most one row.
pub(super) fn one<C: Sql, T>(
    c: &C,
    statement: &str,
    bindings: Bindings<'_>,
    read: impl FnOnce(&Row<'_>) -> std::result::Result<T, SqlError>,
) -> Result<Option<T>> {
    c.one(&exact_bindings(statement, bindings), bindings, read)
        .optional()
        .map_err(map)
}

/// Reads every row.
pub(super) fn all<C: Sql, T>(
    c: &C,
    statement: &str,
    bindings: Bindings<'_>,
    mut read: impl FnMut(&Row<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    let statement = exact_bindings(statement, bindings);
    let mut prepared = c.select(&statement).map_err(map)?;
    let mut rows = prepared.scan(bindings).map_err(map)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(map)? {
        out.push(read(row)?);
    }
    Ok(out)
}

pub(super) fn int_at(row: &Row<'_>, index: usize) -> Result<i64> {
    row.get::<_, i64>(index).map_err(map)
}

pub(super) fn uint_at(row: &Row<'_>, index: usize) -> Result<u64> {
    unsigned(int_at(row, index)?)
}

pub(super) fn opt_int_at(row: &Row<'_>, index: usize) -> Result<Option<i64>> {
    row.get::<_, Option<i64>>(index).map_err(map)
}

pub(super) fn text_at(row: &Row<'_>, index: usize) -> Result<String> {
    row.get::<_, String>(index).map_err(map)
}

pub(super) fn opt_text_at(row: &Row<'_>, index: usize) -> Result<Option<String>> {
    row.get::<_, Option<String>>(index).map_err(map)
}

pub(super) fn blob_at(row: &Row<'_>, index: usize) -> Result<Vec<u8>> {
    row.get::<_, Vec<u8>>(index).map_err(map)
}

pub(super) fn opt_blob_at(row: &Row<'_>, index: usize) -> Result<Option<Vec<u8>>> {
    row.get::<_, Option<Vec<u8>>>(index).map_err(map)
}

pub(super) fn parse<T: std::str::FromStr>(text: &str) -> Result<T> {
    text.parse().map_err(|_| corrupt())
}

pub(super) fn root_text(root: RootId) -> String {
    match root {
        RootId::Turn(turn) => format!("turn:{turn}"),
        RootId::SessionWorkflow(workflow) => {
            use std::fmt::Write as _;
            let mut text = String::from("workflow:");
            for byte in workflow.as_bytes() {
                let _ = write!(text, "{byte:02x}");
            }
            text
        }
    }
}

pub(super) fn parse_root(text: &str) -> Result<RootId> {
    if let Some(turn) = text.strip_prefix("turn:") {
        return Ok(RootId::Turn(parse(turn)?));
    }
    let hex = text.strip_prefix("workflow:").ok_or_else(corrupt)?;
    if hex.len() != 64 {
        return Err(corrupt());
    }
    let mut bytes = [0_u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).map_err(|_| corrupt())?;
    }
    SessionWorkflowId::new(bytes)
        .map(RootId::SessionWorkflow)
        .map_err(|_| corrupt())
}

pub(super) const fn root_kind(root: RootId) -> i64 {
    match root {
        RootId::Turn(_) => 1,
        RootId::SessionWorkflow(_) => 2,
    }
}

pub(super) const fn durability_code(durability: RuntimeDurability) -> i64 {
    match durability {
        RuntimeDurability::Required => 1,
        RuntimeDurability::BestEffort => 2,
        RuntimeDurability::Disabled => 3,
    }
}

fn durability(code: i64) -> Result<RuntimeDurability> {
    Ok(match code {
        1 => RuntimeDurability::Required,
        2 => RuntimeDurability::BestEffort,
        3 => RuntimeDurability::Disabled,
        _ => return Err(corrupt()),
    })
}

pub(super) const fn state_code(state: SessionState) -> i64 {
    match state {
        SessionState::Live => 1,
        SessionState::Archived => 2,
        SessionState::Deleted => 3,
    }
}

fn state(code: i64) -> Result<SessionState> {
    Ok(match code {
        1 => SessionState::Live,
        2 => SessionState::Archived,
        3 => SessionState::Deleted,
        _ => return Err(corrupt()),
    })
}

pub(super) fn segment_kind(kind: HistorySegmentKind) -> Result<i64> {
    Ok(match kind {
        HistorySegmentKind::Conversation => 0,
        HistorySegmentKind::RecentIntent => 1,
        HistorySegmentKind::Steering => 2,
        HistorySegmentKind::ToolExchange => 3,
        HistorySegmentKind::ReasoningReplay => 4,
        HistorySegmentKind::Compaction => 5,
        _ => return Err(SessionStoreError::UnsupportedCodec),
    })
}

pub(super) const fn call_kind_code(kind: CallKind) -> i64 {
    match kind {
        CallKind::Effect => 1,
        CallKind::Decision => 2,
        CallKind::ProcessSession => 3,
    }
}

pub(super) fn call_kind(code: i64) -> Result<CallKind> {
    Ok(match code {
        1 => CallKind::Effect,
        2 => CallKind::Decision,
        3 => CallKind::ProcessSession,
        _ => return Err(corrupt()),
    })
}

pub(super) const fn call_outcome_code(outcome: CallOutcome) -> i64 {
    match outcome {
        CallOutcome::Completed => 1,
        CallOutcome::Failed => 2,
        CallOutcome::NotRun => 3,
    }
}

pub(super) fn call_outcome(code: i64) -> Result<CallOutcome> {
    Ok(match code {
        1 => CallOutcome::Completed,
        2 => CallOutcome::Failed,
        3 => CallOutcome::NotRun,
        _ => return Err(corrupt()),
    })
}

pub(super) const fn purpose_code(purpose: AttemptPurpose) -> i64 {
    match purpose {
        AttemptPurpose::Round => 1,
        AttemptPurpose::InTurnCompaction => 2,
        AttemptPurpose::WorkflowCompaction => 3,
    }
}

pub(super) fn purpose(code: i64) -> Result<AttemptPurpose> {
    Ok(match code {
        1 => AttemptPurpose::Round,
        2 => AttemptPurpose::InTurnCompaction,
        3 => AttemptPurpose::WorkflowCompaction,
        _ => return Err(corrupt()),
    })
}

pub(super) const fn attempt_outcome_code(outcome: AttemptOutcome) -> i64 {
    match outcome {
        AttemptOutcome::Completed => 1,
        AttemptOutcome::Failed => 2,
        AttemptOutcome::NotDispatched => 3,
    }
}

pub(super) fn attempt_outcome(code: i64) -> Result<AttemptOutcome> {
    Ok(match code {
        1 => AttemptOutcome::Completed,
        2 => AttemptOutcome::Failed,
        3 => AttemptOutcome::NotDispatched,
        _ => return Err(corrupt()),
    })
}

pub(super) fn feed_change_code(change: &FeedChange) -> Result<i64> {
    Ok(match change {
        FeedChange::Created { .. } => 1,
        FeedChange::Advanced { .. } => 2,
        FeedChange::LeaseReleased { .. } => 4,
        FeedChange::Pruned { .. } => 5,
        FeedChange::LineJobTerminals { .. } => 6,
        FeedChange::Archived { .. } => 7,
        _ => return Err(SessionStoreError::UnsupportedCodec),
    })
}

pub(super) fn decode_record(bytes: &[u8]) -> Result<FeedRecord> {
    FeedRecord::decode(bytes).map_err(|error| match error {
        FeedCodecError::UnsupportedVersion(version) => {
            SessionStoreError::UnsupportedFeedVersion(version)
        }
        _ => corrupt(),
    })
}

/// Inserts one segment in parts of at most [`ITEM_PART_BYTES`]. Part 0
/// carries the count, kind, length and owning root.
pub(super) fn insert_segment<C: Sql>(
    c: &C,
    session: SessionId,
    epoch: u64,
    rev: u64,
    seq: u64,
    row: &SegmentRow,
) -> Result<()> {
    let bytes = row.segment.canonical_bytes();
    let count = int(row.segment.items().len() as u64)?;
    let kind = segment_kind(row.segment.kind())?;
    let byte_len = int(bytes.len() as u64)?;
    let entry = row.segment.items()[0].id().to_string();
    let root = row.root.map(root_text);
    let (session, epoch, ordinal, rev, seq) = (
        session.to_string(),
        int(epoch)?,
        int(row.ordinal)?,
        int(rev)?,
        int(seq)?,
    );
    for (part, chunk) in bytes.chunks(ITEM_PART_BYTES).enumerate() {
        let part = int(part as u64)?;
        let head = part == 0;
        exactly_one(exec(
            c,
            "INSERT INTO items (session_id, epoch, ordinal, rev, part, seq, count, kind, byte_len,
                root_id, bytes, first_entry) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            bind![
                session,
                epoch,
                ordinal,
                rev,
                part,
                seq,
                head.then_some(count),
                head.then_some(kind),
                head.then_some(byte_len),
                if head { root.as_deref() } else { None },
                chunk,
                head.then_some(entry.as_str())
            ],
        )?)?;
    }
    account(
        c,
        [
            0,
            delta(bytes.len().div_ceil(ITEM_PART_BYTES))?,
            delta(bytes.len())?,
        ],
    )
}

/// Validates that segments run contiguously from `start`; returns the end.
pub(super) fn contiguous(start: u64, rows: &[SegmentRow]) -> Result<u64> {
    rows.iter().try_fold(start, |next, row| {
        if row.ordinal != next {
            return Err(topology());
        }
        next.checked_add(row.segment.items().len() as u64)
            .ok_or_else(topology)
    })
}

/// Reads ordered (ordinal, part, bytes, count, kind, byte_len) rows. Only
/// part zero carries metadata. A single-part segment borrows the cursor row.
pub(super) fn read_segments(
    c: &impl Sql,
    statement: &str,
    bindings: Bindings<'_>,
    segments: &mut Vec<HistorySegment>,
) -> Result<()> {
    let statement = exact_bindings(statement, bindings);
    let mut prepared = c.select(&statement).map_err(map)?;
    let mut rows = prepared.scan(bindings).map_err(map)?;
    while let Some(head) = rows.next().map_err(map)? {
        let ordinal = uint_at(head, 0)?;
        let count = uint_at(head, 3)?;
        let kind = int_at(head, 4)?;
        let len = usize::try_from(uint_at(head, 5)?).map_err(|_| corrupt())?;
        let first = borrowed_blob(head, 2)?;
        if uint_at(head, 1)? != 0 || len > 64 * 1024 * 1024 || first.is_empty() || first.len() > len
        {
            return Err(corrupt());
        }
        let mut joined;
        let bytes = if first.len() == len {
            first
        } else {
            joined = Vec::with_capacity(len);
            joined.extend_from_slice(first);
            let mut expected = 1;
            while joined.len() < len {
                let part = rows.next().map_err(map)?.ok_or_else(corrupt)?;
                let chunk = borrowed_blob(part, 2)?;
                if uint_at(part, 0)? != ordinal
                    || uint_at(part, 1)? != expected
                    || chunk.is_empty()
                    || chunk.len() > len - joined.len()
                {
                    return Err(corrupt());
                }
                joined.extend_from_slice(chunk);
                expected += 1;
            }
            joined.as_slice()
        };
        let segment = HistorySegment::from_canonical(bytes).map_err(|_| corrupt())?;
        if segment.items().len() as u64 != count || segment_kind(segment.kind())? != kind {
            return Err(corrupt());
        }
        segments.push(segment);
    }
    Ok(())
}

pub(super) fn borrowed_blob<'a>(row: &'a Row<'_>, index: usize) -> Result<&'a [u8]> {
    #[cfg(not(target_arch = "wasm32"))]
    return row
        .get_ref(index)
        .map_err(map)?
        .as_blob()
        .map_err(|_| corrupt());
    #[cfg(target_arch = "wasm32")]
    return row.blob(index).map_err(map);
}

const SESSION_COLUMNS: &str = "session_id, state, durability, created_s, created_ns, branch_id,
    line_id, line_generation, origin, revision, topology_rev, head, feed_tail, feed_floor,
    history_epoch, next_op";

/// Reads one session row, with its binding and context blobs only when
/// `blobs` is set; otherwise both are empty.
pub(super) fn load_session<C: Sql>(
    c: &C,
    session: SessionId,
    blobs: bool,
) -> Result<Option<SessionRow>> {
    let statement = format!(
        "SELECT {SESSION_COLUMNS}, {} FROM sessions WHERE session_id = ?1",
        if blobs {
            "binding, context"
        } else {
            "x'', x''"
        }
    );
    let raw = all(c, &statement, bind![session.to_string()], decode_session)?;
    Ok(raw.into_iter().next())
}

fn decode_session(row: &Row<'_>) -> Result<SessionRow> {
    let tail = uint_at(row, 12)?;
    let floor = uint_at(row, 13)?;
    if floor == 0 || floor > tail.saturating_add(1) {
        return Err(corrupt());
    }
    Ok(SessionRow {
        session: parse(&text_at(row, 0)?)?,
        state: state(int_at(row, 1)?)?,
        durability: durability(int_at(row, 2)?)?,
        created_at: Timestamp::new(
            uint_at(row, 3)?,
            u32::try_from(int_at(row, 4)?).map_err(|_| corrupt())?,
        )
        .map_err(|_| corrupt())?,
        branch: parse(&text_at(row, 5)?)?,
        line: parse(&text_at(row, 6)?)?,
        line_generation: uint_at(row, 7)?,
        origin: LineOrigin::decode(opt_text_at(row, 8)?.as_deref()).ok_or_else(corrupt)?,
        head: Head {
            revision: BranchRevision::from_store(uint_at(row, 9)?),
            checkpoint: parse(&text_at(row, 11)?)?,
        },
        topology: SessionRevision::from_store(uint_at(row, 10)?),
        feed: FeedTail::from_store(FeedSeq::new(floor), FeedSeq::new(tail)),
        history_epoch: uint_at(row, 14)?,
        next_op: uint_at(row, 15)?,
        binding: blob_at(row, 16)?,
        context: blob_at(row, 17)?,
    })
}

/// Inserts one session row.
pub(super) fn insert_session<C: Sql>(c: &C, row: &SessionRow) -> Result<()> {
    exactly_one(exec(
        c,
        &format!(
            "INSERT INTO sessions ({SESSION_COLUMNS}, binding, context)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)"
        ),
        bind![
            row.session.to_string(),
            state_code(row.state),
            durability_code(row.durability),
            int(row.created_at.seconds())?,
            i64::from(row.created_at.nanoseconds()),
            row.branch.to_string(),
            row.line.to_string(),
            int(row.line_generation)?,
            row.origin.encode(),
            int(row.head.revision.get())?,
            int(row.topology.get())?,
            row.head.checkpoint.to_string(),
            int(row.feed.tail().get())?,
            int(row.feed.retained_from().get())?,
            int(row.history_epoch)?,
            int(row.next_op)?,
            row.binding.as_slice(),
            row.context.as_slice()
        ],
    )?)
}

/// The metadata view of a session row.
pub(super) fn session_head(row: &SessionRow) -> SessionHead {
    SessionHead::from_store(
        row.session,
        row.branch,
        row.topology,
        row.created_at,
        row.durability,
        row.state != SessionState::Live,
    )
}
