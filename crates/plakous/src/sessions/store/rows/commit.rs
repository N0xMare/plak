//! `create`, `commit` and `release`: the hot-path writers, each one
//! transaction behind the writer fence.

use plakous_agent::internal::rows::{
    AttemptPhase, AttemptPhaseRow, CallPhase, CallPhaseRow, Commit, Committed, Head, JobWrite,
    MAX_NAMED_STATE_KEYS, NamedStateWrite, NewSession, ProviderStateWrite, RowDelta, SessionRow,
    SessionState,
};
use plakous_agent::internal::{
    BranchRevision, FeedBranchTransition, FeedChange, FeedFact, FeedHeader, FeedLocator,
    FeedRecord, FeedSeq, FeedTail, LineOrigin, RuntimeDurability, SessionId, SessionRef,
    SessionRevision, SessionStoreError, StoreAdmission, StoreCapacityBound, StoreInvalidReason,
    StoreReclaimMode,
};
use plakous_model::{BranchId, CheckpointId, LineId};

use super::Meta;
use super::admission::{admit, classify, reclaimable, usage_counts};
use super::codec::{
    Body, Result, account, all, attempt_outcome_code, body_fits, call_kind_code, call_outcome_code,
    contiguous, corrupt, decode_record, delta, exactly_one, exec, feed_change_code, frame_code,
    insert_segment, insert_session, int, load_session, one, purpose_code, root_kind, root_text,
    superseded, topology, unsigned,
};
use super::schema::require_writer_epoch;
use crate::sessions::store::limits::encode_feed_record;
use crate::sessions::store::sql::{Sql, bind, wall_clock_ms};

/// Opens a write: the store is still ours and not shut down.
pub(super) fn fenced<C: Sql>(c: &C, meta: &Meta) -> Result<()> {
    if meta.stopped() {
        return Err(SessionStoreError::Shutdown);
    }
    require_writer_epoch(c, meta.generation)
}

/// The receipt a stored feed record carries, for an idempotent retry.
pub(super) fn receipt_of<C: Sql>(
    c: &C,
    session: SessionId,
    checkpoint: CheckpointId,
) -> Result<Option<(FeedRecord, Committed)>> {
    let Some((bytes, revision)) = one(
        c,
        "SELECT record, head_revision FROM feed WHERE session_id = ?1 AND checkpoint_id = ?2",
        bind![session.to_string(), checkpoint.to_string()],
        |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
    )?
    else {
        return Ok(None);
    };
    let record = decode_record(&bytes)?;
    let header = *record.header();
    let head = match header.change {
        FeedChange::Created {
            genesis, revision, ..
        } => Head {
            revision,
            checkpoint: genesis,
        },
        FeedChange::Advanced {
            checkpoint,
            revision,
            ..
        } => Head {
            revision,
            checkpoint,
        },
        FeedChange::Branched {
            target,
            transition: FeedBranchTransition::Rebind,
            ..
        } => Head {
            revision: BranchRevision::from_store(unsigned(revision)?),
            checkpoint: target,
        },
        _ => return Err(corrupt()),
    };
    if header.session_id != session || head.checkpoint != checkpoint {
        return Err(corrupt());
    }
    Ok(Some((
        record,
        Committed {
            session,
            branch: header.branch_id,
            head,
            seq: header.seq,
        },
    )))
}

/// Appends one feed record at `seq`, which the caller already reserved by
/// advancing `feed_tail`.
pub(super) fn append_feed<C: Sql>(
    c: &C,
    row: &SessionRow,
    seq: u64,
    change: FeedChange,
    checkpoint: Option<CheckpointId>,
    facts: Vec<FeedFact>,
) -> Result<()> {
    let code = feed_change_code(&change)?;
    let record = FeedRecord::from_store(
        FeedHeader {
            session_id: row.session,
            seq: FeedSeq::new(seq),
            branch_id: row.branch,
            committed_at_ms: wall_clock_ms(),
            change,
        },
        facts,
    );
    let bytes = encode_feed_record(&record)?;
    exactly_one(exec(
        c,
        "INSERT INTO feed (session_id, seq, change, checkpoint_id, history_epoch, record, head_revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        bind![
            row.session.to_string(),
            int(seq)?,
            code,
            checkpoint.map(|id| id.to_string()),
            int(row.history_epoch)?,
            bytes,
            int(row.head.revision.get())?
        ],
    )?)?;
    account(c, [i64::from(checkpoint.is_some()), 0, 0])
}

/// Reserves the next feed sequence of a session that is not deleted.
pub(super) fn advance_tail<C: Sql>(c: &C, session: SessionId) -> Result<u64> {
    exactly_one(exec(
        c,
        "UPDATE sessions SET feed_tail = feed_tail + 1 WHERE session_id = ?1 AND state IN (1, 2)",
        bind![session.to_string()],
    )?)?;
    let row = load_session(c, session, false)?.ok_or_else(corrupt)?;
    Ok(row.feed.tail().get())
}

pub(super) fn require_session_capacity<C: Sql>(c: &C, meta: &Meta) -> Result<()> {
    let live = one(
        c,
        "SELECT count(*) FROM sessions WHERE state IN (1, 2)",
        bind![],
        |row| row.get::<_, i64>(0),
    )?
    .unwrap_or(0);
    let max = meta.limits.max_sessions().get() as u64;
    let live = u64::try_from(live).map_err(|_| corrupt())?;
    if live >= max {
        return Err(SessionStoreError::capacity(
            StoreCapacityBound::Sessions,
            live,
            max,
        ));
    }
    Ok(())
}

pub(super) fn seed_rows<C: Sql>(c: &C, session: &SessionRow, rows: &[RowDelta]) -> Result<()> {
    for delta in rows {
        if !matches!(delta, RowDelta::Job(_) | RowDelta::NamedState(_)) {
            return Err(topology());
        }
        apply(c, session, 1, delta)?;
    }
    Ok(())
}

pub(in crate::sessions::store) fn create<C: Sql>(
    c: &mut C,
    meta: &Meta,
    request: &NewSession,
) -> Result<Committed> {
    #[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
    let _trace = super::trace::label("create");
    reclaiming(c, meta, |c| create_once(c, meta, request))
}

/// Runs `write`; under aggregate pressure reclaims one bounded batch and
/// runs it once more.
pub(super) fn reclaiming<C: Sql, T>(
    c: &mut C,
    meta: &Meta,
    mut write: impl FnMut(&mut C) -> Result<T>,
) -> Result<T> {
    match write(c) {
        Err(error) if reclaimable(&error) => {
            // The refusal stands when reclaim cannot run.
            if super::topology::reclaim(c, meta, StoreReclaimMode::Bounded).is_err() {
                return Err(error);
            }
            write(c)
        }
        result => result,
    }
}

fn create_once<C: Sql>(c: &mut C, meta: &Meta, request: &NewSession) -> Result<Committed> {
    c.write(|c| {
        fenced(c, meta)?;
        if let Some((record, receipt)) = receipt_of(c, request.session, request.genesis)? {
            if !matches!(record.header().change, FeedChange::Created { .. }) {
                return Err(SessionStoreError::IdentityConflict);
            }
            return Ok(receipt);
        }
        if load_session(c, request.session, false)?.is_some() {
            return Err(SessionStoreError::IdentityConflict);
        }
        if request.durability == RuntimeDurability::Disabled
            && meta.durability != RuntimeDurability::Disabled
        {
            return Err(SessionStoreError::Invalid(
                StoreInvalidReason::DisabledDurabilityRequiresMemoryStore,
            ));
        }
        require_session_capacity(c, meta)?;
        let before = usage_counts(c)?;
        contiguous(0, &request.items)?;
        let line = LineId::started_by(request.branch);
        let row = SessionRow {
            session: request.session,
            state: SessionState::Live,
            durability: request.durability,
            created_at: request.created_at,
            branch: request.branch,
            line,
            line_generation: 1,
            origin: request.origin.clone(),
            head: Head {
                revision: BranchRevision::INITIAL,
                checkpoint: request.genesis,
            },
            topology: SessionRevision::INITIAL,
            feed: FeedTail::from_store(FeedSeq::new(1), FeedSeq::new(1)),
            history_epoch: 0,
            next_op: 1,
            binding: request.binding.clone(),
            context: request.context.clone(),
        };
        insert_session(c, &row)?;
        for item in &request.items {
            insert_segment(c, request.session, 0, 0, 1, item)?;
        }
        seed_rows(c, &row, &request.rows)?;
        append_feed(
            c,
            &row,
            1,
            FeedChange::Created {
                genesis: request.genesis,
                revision: BranchRevision::INITIAL,
                line,
                generation: 1,
            },
            Some(request.genesis),
            request.facts.clone(),
        )?;
        admit(c, meta, before, StoreAdmission::Ordinary)?;
        Ok(Committed {
            session: request.session,
            branch: request.branch,
            head: row.head,
            seq: FeedSeq::new(1),
        })
    })
}

/// Why a compare-and-swap on the head changed nothing.
fn head_refusal<C: Sql>(c: &C, session: SessionId) -> Result<SessionStoreError> {
    let Some(row) = load_session(c, session, false)? else {
        return Ok(SessionStoreError::NotFound);
    };
    Ok(match row.state {
        SessionState::Deleted => SessionStoreError::NotFound,
        SessionState::Archived => SessionStoreError::Archived,
        SessionState::Live if superseded(c, &row)? => SessionStoreError::NotLineHead,
        SessionState::Live => SessionStoreError::Conflict,
    })
}

pub(in crate::sessions::store) fn commit<C: Sql>(
    c: &mut C,
    meta: &Meta,
    request: &Commit,
) -> Result<Committed> {
    #[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
    let _trace = super::trace::label("commit");
    reclaiming(c, meta, |c| commit_once(c, meta, request))
}

fn commit_once<C: Sql>(c: &mut C, meta: &Meta, request: &Commit) -> Result<Committed> {
    c.write(|c| {
        fenced(c, meta)?;
        if let Some((record, receipt)) = receipt_of(c, request.session, request.id)? {
            let parent = match record.header().change {
                FeedChange::Advanced { parent, .. } => parent,
                FeedChange::Branched {
                    source,
                    transition: FeedBranchTransition::Rebind,
                    ..
                } => source.checkpoint_id,
                _ => return Err(SessionStoreError::IdentityConflict),
            };
            if request.expected.revision.checked_next() != Some(receipt.head.revision)
                || request.expected.checkpoint != parent
            {
                return Err(SessionStoreError::IdentityConflict);
            }
            return Ok(receipt);
        }
        let next = request
            .expected
            .revision
            .checked_next()
            .ok_or(SessionStoreError::capacity(
                StoreCapacityBound::BranchRevision,
                request.expected.revision.get(),
                0,
            ))?;
        int(next.get())?;
        let admission = classify(c, request)?;
        let used = usage_counts(c)?;
        let changed = exec(
            c,
            "UPDATE sessions SET revision = revision + 1, head = ?3, feed_tail = feed_tail + 1,
                next_op = max(next_op, ?5)
             WHERE session_id = ?1 AND state = 1 AND revision = ?2 AND head = ?4
               AND NOT EXISTS (SELECT 1 FROM sessions n WHERE n.line_id = sessions.line_id
                   AND n.line_generation > sessions.line_generation)",
            bind![
                request.session.to_string(),
                int(request.expected.revision.get())?,
                request.id.to_string(),
                request.expected.checkpoint.to_string(),
                int(request.next_op.max(1))?
            ],
        )?;
        if changed != 1 {
            return Err(head_refusal(c, request.session)?);
        }
        let before = load_session(c, request.session, false)?.ok_or_else(corrupt)?;
        let seq = before.feed.tail().get();
        let mut rebound = None;
        for delta in &request.rows {
            if let Some(rebind) = apply(c, &before, seq, delta)?
                && rebound.replace(rebind).is_some()
            {
                return Err(topology());
            }
        }
        let after = load_session(c, request.session, false)?.ok_or_else(corrupt)?;
        let change = if rebound.is_some() {
            FeedChange::Branched {
                source: FeedLocator {
                    session_id: request.session,
                    branch_id: before.branch,
                    checkpoint_id: request.expected.checkpoint,
                },
                target: request.id,
                revision: after.topology,
                transition: FeedBranchTransition::Rebind,
                line: after.line,
                new_head: true,
                generation: after.line_generation,
            }
        } else {
            FeedChange::Advanced {
                parent: request.expected.checkpoint,
                checkpoint: request.id,
                revision: after.head.revision,
                head: request.head_kind,
            }
        };
        append_feed(
            c,
            &after,
            seq,
            change,
            Some(request.id),
            request.facts.clone(),
        )?;
        admit(c, meta, used, admission)?;
        Ok(Committed {
            session: request.session,
            branch: after.branch,
            head: after.head,
            seq: FeedSeq::new(seq),
        })
    })
}

/// The end ordinal of the live epoch: where the next appended segment
/// starts.
fn live_end<C: Sql>(c: &C, session: SessionId, epoch: u64) -> Result<u64> {
    let end = one(
        c,
        "SELECT COALESCE(max(ordinal + count), 0) FROM items
         WHERE session_id = ?1 AND epoch = ?2 AND part = 0",
        bind![session.to_string(), int(epoch)?],
        |row| row.get::<_, i64>(0),
    )?
    .unwrap_or(0);
    u64::try_from(end).map_err(|_| corrupt())
}

fn require_open_root<C: Sql>(c: &C, session: SessionId, root: &str) -> Result<()> {
    let open = one(
        c,
        "SELECT EXISTS(SELECT 1 FROM turns WHERE session_id = ?1 AND root_id = ?2
            AND terminal_seq IS NULL)",
        bind![session.to_string(), root],
        |row| row.get::<_, bool>(0),
    )?;
    if open == Some(true) {
        Ok(())
    } else {
        Err(SessionStoreError::Conflict)
    }
}

/// Applies one delta at feed sequence `seq`; returns the new branch of a
/// rebind.
fn apply<C: Sql>(
    c: &C,
    session: &SessionRow,
    seq: u64,
    delta: &RowDelta,
) -> Result<Option<BranchId>> {
    let id = session.session.to_string();
    let seq_i = int(seq)?;
    match delta {
        RowDelta::AdmitRoot { root, command } => {
            let text = root_text(*root);
            let busy = one(
                c,
                "SELECT EXISTS(SELECT 1 FROM turns WHERE session_id = ?1
                    AND (terminal_seq IS NULL OR root_id = ?2))",
                bind![id, text],
                |row| row.get::<_, bool>(0),
            )?;
            if busy == Some(true) {
                return Err(SessionStoreError::Conflict);
            }
            exactly_one(exec(
                c,
                "INSERT INTO turns (session_id, root_id, kind, command_id, admitted_seq)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                bind![id, text, root_kind(*root), command.as_str(), seq_i],
            )?)?;
        }
        RowDelta::CloseRoot {
            root,
            terminal,
            usage,
        } => {
            let root = root_text(*root);
            Body::Frame(&root).clear(c, &id)?;
            let (terminal, len) = Body::Terminal(&root).write(c, &id, terminal)?;
            let changed = exec(
                c,
                "UPDATE turns SET terminal_seq = ?3, terminal = ?4, usage = ?5, frame_kind = NULL,
                    frame = NULL, frame_len = NULL, terminal_len = ?6
                 WHERE session_id = ?1 AND root_id = ?2 AND terminal_seq IS NULL",
                bind![id, root, seq_i, terminal, usage.as_slice(), len],
            )?;
            if changed != 1 {
                return Err(SessionStoreError::Conflict);
            }
        }
        RowDelta::SetFrame { root, frame } => {
            let root = root_text(*root);
            let body = Body::Frame(&root);
            let (bytes, len) = if let Some(frame) = frame {
                let (bytes, len) = body.write(c, &id, &frame.bytes)?;
                (Some(bytes), Some(len))
            } else {
                body.clear(c, &id)?;
                (None, None)
            };
            let changed = exec(
                c,
                "UPDATE turns SET frame_kind = ?3, frame = ?4, frame_len = ?5
                 WHERE session_id = ?1 AND root_id = ?2 AND terminal_seq IS NULL",
                bind![
                    id,
                    root,
                    frame.as_ref().map(|frame| frame_code(frame.kind)),
                    bytes,
                    len
                ],
            )?;
            if changed != 1 {
                return Err(SessionStoreError::Conflict);
            }
        }
        RowDelta::AppendItems(rows) => {
            let epoch = current_epoch(c, session.session)?;
            contiguous(live_end(c, session.session, epoch)?, rows)?;
            for row in rows {
                insert_segment(c, session.session, epoch, 0, seq, row)?;
            }
        }
        RowDelta::RewriteItems(rows) => {
            let epoch = current_epoch(c, session.session)?;
            for row in rows {
                let current = one(
                    c,
                    "SELECT rev, count, root_id FROM items WHERE session_id = ?1 AND epoch = ?2
                        AND ordinal = ?3 AND part = 0 ORDER BY rev DESC LIMIT 1",
                    bind![id, int(epoch)?, int(row.ordinal)?],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    },
                )?;
                // A rewrite keeps each segment's entry count; one that does
                // not is a new epoch.
                let Some((rev, count, owner)) = current else {
                    return Err(topology());
                };
                if u64::try_from(count).ok() != Some(row.segment.items().len() as u64) {
                    return Err(topology());
                }
                let rev = u64::try_from(rev).map_err(|_| corrupt())? + 1;
                // Masking changes the contents, not which turn supplied them.
                let mut rewritten = row.clone();
                rewritten.root = owner.as_deref().map(super::codec::parse_root).transpose()?;
                insert_segment(c, session.session, epoch, rev, seq, &rewritten)?;
            }
        }
        RowDelta::OpenEpoch { epoch, items } => {
            if Some(*epoch) != current_epoch(c, session.session)?.checked_add(1) || items.is_empty()
            {
                return Err(topology());
            }
            contiguous(0, items)?;
            // A masking notice can shift ordinals into a new epoch. Entries
            // that survive the move still belong to their original turns.
            let owners: std::collections::BTreeMap<_, _> = all(
                c,
                "SELECT first_entry, root_id FROM items WHERE session_id = ?1 AND epoch = ?2
                 AND part = 0 ORDER BY rev",
                bind![id, int(epoch - 1)?],
                |r| {
                    Ok((
                        super::codec::text_at(r, 0)?,
                        super::codec::opt_text_at(r, 1)?,
                    ))
                },
            )?
            .into_iter()
            .collect();
            for row in items {
                let mut next = row.clone();
                if let Some(owner) = owners.get(&row.segment.items()[0].id().to_string()) {
                    next.root = owner.as_deref().map(super::codec::parse_root).transpose()?;
                }
                insert_segment(c, session.session, *epoch, 0, seq, &next)?;
            }
            exactly_one(exec(
                c,
                "UPDATE sessions SET history_epoch = ?2 WHERE session_id = ?1",
                bind![id, int(*epoch)?],
            )?)?;
        }
        RowDelta::Call(row) => insert_call(c, session.session, seq, row)?,
        RowDelta::Attempt(row) => insert_attempt(c, session.session, seq, row)?,
        RowDelta::ForgetCommand(command) => {
            Body::Command(command.as_str()).clear(c, &id)?;
            exactly_one(exec(
                c,
                "DELETE FROM commands WHERE session_id = ?1 AND command_id = ?2",
                bind![id, command.as_str()],
            )?)?;
        }
        RowDelta::Command(row) => {
            let (record, len) = Body::Command(&row.command).write(c, &id, &row.record)?;
            // Keep the admission sequence and identity fixed. A command
            // without an operation has no further progress to publish.
            let changed = exec(
                c,
                "INSERT INTO commands (session_id, command_id, seq, op_id, record, record_len)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (session_id, command_id) DO UPDATE SET record = excluded.record,
                    record_len = excluded.record_len
                 WHERE commands.op_id = excluded.op_id",
                bind![
                    id,
                    row.command.as_str(),
                    seq_i,
                    row.op.map(int).transpose()?,
                    record,
                    len
                ],
            )?;
            if changed != 1 {
                return Err(SessionStoreError::Conflict);
            }
        }
        RowDelta::ProviderState(write) => match write {
            ProviderStateWrite::Put(state) => {
                if state.kind.is_empty() || state.kind.len() > 64 || state.version == 0 {
                    return Err(topology());
                }
                body_fits(state.state.len())?;
                exactly_one(exec(
                    c,
                    "INSERT INTO provider_state (session_id, kind, version, epoch, covered, seq,
                        state) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT (session_id, kind) DO UPDATE SET version = excluded.version,
                        epoch = excluded.epoch, covered = excluded.covered, seq = excluded.seq,
                        state = excluded.state",
                    bind![
                        id,
                        state.kind,
                        i64::from(state.version),
                        int(state.epoch)?,
                        int(state.covered)?,
                        seq_i,
                        state.state.as_slice()
                    ],
                )?)?;
            }
            ProviderStateWrite::Clear(kind) => {
                exec(
                    c,
                    "DELETE FROM provider_state WHERE session_id = ?1 AND kind = ?2",
                    bind![id, kind],
                )?;
            }
            ProviderStateWrite::ClearAll => {
                exec(
                    c,
                    "DELETE FROM provider_state WHERE session_id = ?1",
                    bind![id],
                )?;
            }
        },
        RowDelta::Context(context) => {
            exactly_one(exec(
                c,
                "UPDATE sessions SET context = ?2 WHERE session_id = ?1",
                bind![id, context.as_slice()],
            )?)?;
        }
        RowDelta::Binding {
            binding,
            branch,
            line_generation,
        } => {
            if *branch == session.branch
                || Some(*line_generation) != session.line_generation.checked_add(1)
            {
                return Err(topology());
            }
            exactly_one(exec(
                c,
                "UPDATE sessions SET binding = ?2, branch_id = ?3, line_generation = ?4,
                    topology_rev = topology_rev + 1
                 WHERE session_id = ?1",
                bind![
                    id,
                    binding.as_slice(),
                    branch.to_string(),
                    int(*line_generation)?
                ],
            )?)?;
            exec(
                c,
                "DELETE FROM provider_state WHERE session_id = ?1",
                bind![id],
            )?;
            return Ok(Some(*branch));
        }
        RowDelta::Job(write) => match write {
            JobWrite::Put(job) => {
                if job.job == 0 {
                    return Err(topology());
                }
                body_fits(job.record.len())?;
                exactly_one(exec(
                    c,
                    "INSERT INTO jobs (session_id, job, record, terminal) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (session_id, job) DO UPDATE SET record = excluded.record,
                        terminal = excluded.terminal",
                    bind![
                        id,
                        i64::from(job.job),
                        job.record.as_slice(),
                        job.terminal.as_deref()
                    ],
                )?)?;
            }
            JobWrite::Remove(job) => {
                exec(
                    c,
                    "DELETE FROM jobs WHERE session_id = ?1 AND job = ?2",
                    bind![id, i64::from(*job)],
                )?;
            }
        },
        RowDelta::NamedState(write) => match write {
            NamedStateWrite::Put { key, value } => {
                if key.is_empty() || key.len() > 256 {
                    return Err(topology());
                }
                body_fits(value.len())?;
                exactly_one(exec(
                    c,
                    "INSERT INTO named_state (session_id, key, value) VALUES (?1, ?2, ?3)
                     ON CONFLICT (session_id, key) DO UPDATE SET value = excluded.value",
                    bind![id, key, value.as_slice()],
                )?)?;
                let keys = one(
                    c,
                    "SELECT count(*) FROM named_state WHERE session_id = ?1",
                    bind![id],
                    |r| r.get::<_, i64>(0),
                )?
                .unwrap_or(0);
                let keys = u64::try_from(keys).map_err(|_| corrupt())?;
                if keys > MAX_NAMED_STATE_KEYS as u64 {
                    return Err(SessionStoreError::capacity(
                        StoreCapacityBound::Objects,
                        keys,
                        MAX_NAMED_STATE_KEYS as u64,
                    ));
                }
            }
            NamedStateWrite::Remove { key } => {
                exec(
                    c,
                    "DELETE FROM named_state WHERE session_id = ?1 AND key = ?2",
                    bind![id, key],
                )?;
            }
        },
    }
    Ok(None)
}

fn current_epoch<C: Sql>(c: &C, session: SessionId) -> Result<u64> {
    Ok(load_session(c, session, false)?
        .ok_or_else(corrupt)?
        .history_epoch)
}

fn insert_call<C: Sql>(c: &C, session: SessionId, seq: u64, row: &CallPhaseRow) -> Result<()> {
    let id = session.to_string();
    let root = root_text(row.root);
    let op = int(row.op)?;
    let phase = i64::from(row.phase.number());
    require_open_root(c, session, &root)?;
    let exists = one(
        c,
        "SELECT EXISTS(SELECT 1 FROM tool_calls WHERE session_id = ?1 AND op_id = ?2
            AND phase = ?3)",
        bind![id, op, phase],
        |r| r.get::<_, bool>(0),
    )?;
    if exists == Some(true) {
        return Err(SessionStoreError::Conflict);
    }
    // Identity sits on phase 1 only, so a later phase needs it.
    let (kind, intent) = if let CallPhase::Prepared(intent) = row.phase {
        (intent.kind, Some(intent))
    } else {
        let kind = one(
            c,
            "SELECT kind FROM tool_calls WHERE session_id = ?1 AND op_id = ?2
             AND phase = 1 AND root_id = ?3",
            bind![id, op, root],
            |r| r.get::<_, i64>(0),
        )?
        .ok_or_else(topology)?;
        (super::codec::call_kind(kind)?, None)
    };
    #[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
    super::trace::call(kind, row.phase);
    let outcome = match row.phase {
        CallPhase::Settled(outcome) => Some(call_outcome_code(outcome)),
        _ => None,
    };
    let (body, len) = row
        .body
        .as_deref()
        .map(|bytes| Body::Call(row.op, phase).write(c, &id, bytes))
        .transpose()?
        .unzip();
    exactly_one(exec(
        c,
        "INSERT INTO tool_calls (session_id, op_id, phase, root_id, seq, attempt_id, call_id,
            source_index, kind, mutating, parent_op, outcome, body, body_len)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        bind![
            id,
            op,
            phase,
            root,
            int(seq)?,
            intent.map(|intent| intent.attempt.to_string()),
            intent.map(|intent| intent.call.to_string()),
            intent.and_then(|intent| intent.source_index).map(i64::from),
            intent.map(|_| call_kind_code(kind)),
            intent.map(|intent| intent.mutating),
            intent
                .and_then(|intent| intent.parent)
                .map(int)
                .transpose()?,
            outcome,
            body,
            len
        ],
    )?)
}

fn insert_attempt<C: Sql>(
    c: &C,
    session: SessionId,
    seq: u64,
    row: &AttemptPhaseRow,
) -> Result<()> {
    let id = session.to_string();
    let attempt = row.attempt.to_string();
    let root = root_text(row.root);
    let phase = i64::from(row.phase.number());
    require_open_root(c, session, &root)?;
    if !matches!(row.phase, AttemptPhase::Prepared { .. }) {
        let prepared = one(
            c,
            "SELECT root_id FROM attempts WHERE session_id = ?1 AND attempt_id = ?2 AND phase = 1",
            bind![id, attempt],
            |r| r.get::<_, String>(0),
        )?;
        if prepared.as_deref() != Some(root.as_str()) {
            return Err(topology());
        }
    }
    let (op, purpose, round) = match &row.phase {
        AttemptPhase::Prepared { op, purpose, round } => (
            Some(int(*op)?),
            Some(purpose_code(*purpose)),
            round.map(i64::from),
        ),
        _ => (None, None, None),
    };
    let (outcome, usage) = match &row.phase {
        AttemptPhase::Settled { outcome, usage } => {
            (Some(attempt_outcome_code(*outcome)), usage.as_deref())
        }
        _ => (None, None),
    };
    // A locator may precede dispatch. Settlement closes both fences;
    // a later locator never overwrites an earlier checkpoint's binding.
    let seq = int(seq)?;
    let conflict = one(
        c,
        "SELECT EXISTS(SELECT 1 FROM attempts WHERE session_id = ?1
        AND attempt_id = ?2 AND (phase = 4 OR (phase = ?3 AND (phase != 3 OR seq = ?4))))",
        bind![id, attempt, phase, seq],
        |r| r.get::<_, bool>(0),
    )?;
    if conflict == Some(true) {
        return Err(SessionStoreError::Conflict);
    }
    let (body, len) = row
        .body
        .as_deref()
        .map(|bytes| Body::Attempt(&attempt, phase, seq).write(c, &id, bytes))
        .transpose()?
        .unzip();
    account(c, [0, 0, delta(usage.map_or(0, <[u8]>::len))?])?;
    exactly_one(exec(
        c,
        "INSERT INTO attempts (session_id, attempt_id, phase, root_id, seq, op_id, purpose,
            round, outcome, usage, body, body_len) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        bind![
            id,
            attempt,
            phase,
            root,
            seq,
            op,
            purpose,
            round,
            outcome,
            usage,
            body, len
        ],
    )?)
}

pub(in crate::sessions::store) fn release<C: Sql>(
    c: &mut C,
    meta: &Meta,
    session: SessionId,
    head: Head,
) -> Result<()> {
    #[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
    let _trace = super::trace::label("release");
    c.write(|c| {
        fenced(c, meta)?;
        let row = match load_session(c, session, false)? {
            Some(row) if row.state != SessionState::Deleted => row,
            _ => return Err(SessionStoreError::NotFound),
        };
        if row.head != head {
            return Err(SessionStoreError::Conflict);
        }
        let change = FeedChange::LeaseReleased {
            head: head.checkpoint,
            fence: meta.generation,
        };
        // An exact repetition finds its own record at the tail.
        let last = one(
            c,
            "SELECT record FROM feed WHERE session_id = ?1 AND seq = ?2 AND change = 4",
            bind![session.to_string(), int(row.feed.tail().get())?],
            |r| r.get::<_, Vec<u8>>(0),
        )?;
        if let Some(bytes) = last
            && decode_record(&bytes)?.header().change == change
        {
            return Ok(());
        }
        let seq = advance_tail(c, session)?;
        append_feed(c, &row, seq, change, None, Vec::new())
    })
}

/// The origin text of a session forked from `source` at `checkpoint`.
pub(super) fn forked_origin(source: &SessionRow, checkpoint: CheckpointId) -> LineOrigin {
    LineOrigin::Forked {
        line: source.line,
        source: SessionRef::new(source.session, source.branch),
        checkpoint,
    }
}
