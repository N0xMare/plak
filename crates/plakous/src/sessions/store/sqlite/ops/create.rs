//! Create-session transaction.

#![allow(
    clippy::wildcard_imports,
    reason = "a split of the sqlite module that shares its vocabulary"
)]

use super::super::*;
use crate::sessions::store::receipts::create_matches;

#[cfg(not(target_arch = "wasm32"))]
pub(in super::super) fn create(
    b: &mut Backend,
    r: &CreateSession,
) -> Result<CreateReceipt, SessionStoreError> {
    b.require_open()?;
    let x = prepare_create(r, b.durability)?;
    let mut claimed = false;
    let result = b.connection.write(|tx| {
        let write = create_in(tx, r, &x, b.limits, b.clock.as_ref(), b.domain)?;
        if let CreateWrite::New(ref receipt) = write {
            let lease = receipt.lease();
            b.holders
                .claim(r.session(), lease.fence(), r.owner())
                .map_err(|_| SessionStoreError::BackendUnavailable)?;
            claimed = true;
        }
        Ok(write)
    });
    if claimed && result.is_err() {
        b.holders.release(r.session());
    }
    b.holders.sweep_if_pending();
    let receipt = result?.receipt()?;
    #[cfg(test)]
    if claimed && r.continuation().is_some() {
        test_crash_cut(CrashCut::CarryAfterCommit);
    }
    Ok(receipt)
}

pub(in super::super) enum CreateWrite {
    Replay(Result<CreateReceipt, SessionStoreError>),
    New(CreateReceipt),
}

impl CreateWrite {
    pub(in super::super) fn receipt(self) -> Result<CreateReceipt, SessionStoreError> {
        match self {
            Self::Replay(receipt) => receipt,
            Self::New(receipt) => Ok(receipt),
        }
    }
}

/// Validates a create's genesis. Only a store that itself provides
/// `Disabled` durability, a private `:memory:` one, admits a session without
/// durability.
pub(in super::super) fn prepare_create(
    r: &CreateSession,
    store: RuntimeDurability,
) -> Result<Candidate, SessionStoreError> {
    let x = candidate(r.initial())?;
    validate_genesis(&x, r)?;
    if store != RuntimeDurability::Disabled
        && x.checkpoint.manifest().durability() == RuntimeDurability::Disabled
    {
        return Err(SessionStoreError::Invalid(
            StoreInvalidReason::DisabledDurabilityRequiresMemoryStore,
        ));
    }
    Ok(x)
}

pub(in super::super) fn create_in(
    tx: &Connection,
    r: &CreateSession,
    x: &Candidate,
    limits: MemoryStoreLimits,
    clock: &dyn LeaseClock,
    domain: LeaseDomain,
) -> Result<CreateWrite, SessionStoreError> {
    let reference = bundle_ref(r.initial());
    require_writer_epoch(tx)?;
    require_bound_domain(tx, domain)?;
    let now = sample_clock(clock, domain)?;
    let expires = expiry(now, r.lease_seconds())?;
    if let Some(old) = load_create(tx, r.session().session_id())? {
        let result = if create_matches(
            &old,
            r,
            reference,
            x.checkpoint.checkpoint_commit_identity(),
        ) {
            Ok(old)
        } else {
            Err(SessionStoreError::IdentityConflict)
        };
        return Ok(CreateWrite::Replay(result));
    }
    require_unused_session_identity(tx, r.session().session_id())?;
    let stats = read_stats(tx)?;
    enforce(
        StoreCapacityBound::Sessions,
        stats.sessions + 1,
        limits.max_sessions().get(),
    )?;
    insert_candidate(tx, x, limits, r.admission())?;
    let d = x.checkpoint.manifest().durability();
    let lease_fence = NonZeroU64::MIN;
    let lease = BranchLease::from_store(
        r.session(),
        r.owner(),
        lease_fence,
        expires,
        r.lease_seconds(),
    );
    let head = BranchHead::from_store(r.session(), BranchRevision::INITIAL, x.reference);
    let session = SessionHead::from_store(
        r.session().session_id(),
        r.session().branch_id(),
        SessionRevision::INITIAL,
        r.created_at(),
        d,
        false,
    );
    tx.run(
        "INSERT INTO sessions VALUES(?1,?2,?3,?4,?5,?6,0,0,1,0)",
        bind![
            id(session.session_id()),
            id(session.initial_branch()),
            u64b(0),
            u64b(session.created_at().seconds()),
            i64::from(session.created_at().nanoseconds()),
            durability_tag(d)
        ],
    )
    .map_err(map_sqlite)?;
    let topology = x.checkpoint.manifest().topology();
    insert_branch(
        tx,
        head,
        None,
        1,
        Some(&lease),
        (topology.line, topology.line_generation),
    )?;
    // A carry continues its line only by taking over the current head.
    let source = match (
        r.continuation(),
        LineStep::of(
            r.session().branch_id(),
            topology.line,
            topology.line_generation,
        ),
    ) {
        (Some(continuation), Some(LineStep::Advance { .. })) => {
            Some(lines::require_carry_source(tx, continuation, now)?)
        }
        (None, Some(LineStep::NewLine)) => None,
        _ => {
            return Err(SessionStoreError::Invalid(
                StoreInvalidReason::GenesisCheckpointTopology,
            ));
        }
    };
    lines::apply_step(
        tx,
        &lines::Step {
            target: r.session(),
            line: topology.line,
            generation: topology.line_generation,
            source,
            consumed: r
                .continuation()
                .map_or(&[], |continuation| continuation.consumed_terminals()),
            origin: r.line_origin(),
            invalid: StoreInvalidReason::GenesisCheckpointTopology,
        },
    )?;
    #[cfg(test)]
    if r.continuation().is_some() {
        test_crash_cut(CrashCut::CarryBeforeCommit);
    }
    let feed_seq = feed::append(
        tx,
        r.session(),
        FeedChange::Created {
            genesis: x.reference.checkpoint_id(),
            revision: BranchRevision::INITIAL,
            line: topology.line,
            generation: topology.line_generation,
        },
        r.feed_facts(),
    )?;
    let receipt = CreateReceipt::from_store(
        CreateOperation::from_store(
            r.session(),
            r.created_at(),
            r.owner(),
            r.lease_seconds(),
            reference,
            x.checkpoint.checkpoint_commit_identity(),
        ),
        session,
        head,
        lease,
        feed_seq,
    );
    let receipt_integrity = create_receipt_integrity(&receipt)?;
    exactly_one(
        tx.run(
            "INSERT INTO create_receipts VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            bind![
                id(r.session().session_id()),
                id(r.session().branch_id()),
                u64b(r.created_at().seconds()),
                i64::from(r.created_at().nanoseconds()),
                durability_tag(d),
                id(r.owner()),
                u64b(r.lease_seconds().get()),
                id(reference.checkpoint_id()),
                u64b(1),
                lease_time_bytes(expires),
                i64::from(expires.nanoseconds()),
                receipt_integrity,
                i64n(feed_seq.get())?
            ],
        )
        .map_err(map_sqlite)?,
    )?;
    meta(tx, 1, 1)?;
    Ok(CreateWrite::New(receipt))
}

fn validate_genesis(x: &Candidate, r: &CreateSession) -> Result<(), SessionStoreError> {
    let m = x.checkpoint.manifest();
    let t = m.topology();
    if x.checkpoint.kind() != RuntimeCheckpointKind::Quiescent
        || x.base.is_some()
        || t.session_id != r.session().session_id()
        || t.branch_id != r.session().branch_id()
        || t.checkpoint_id != x.reference.checkpoint_id()
        || t.parent_checkpoint_id.is_some()
        || t.branch_revision != 0
        || t.fork.is_some()
        || t.lease_fence != 1
    {
        return Err(SessionStoreError::Invalid(
            StoreInvalidReason::GenesisCheckpointTopology,
        ));
    }
    Ok(())
}

pub(in super::super) fn recover_create(
    c: &Connection,
    r: &CreateSession,
) -> Result<CreateReceipt, SessionStoreError> {
    let reference = bundle_ref(r.initial());
    let checkpoint_commit_identity = r
        .initial()
        .validated_checkpoint()
        .map_err(bundle_error)?
        .checkpoint_commit_identity();
    match load_create(c, r.session().session_id())? {
        Some(v) if create_matches(&v, r, reference, checkpoint_commit_identity) => Ok(v),
        Some(_) => Err(SessionStoreError::IdentityConflict),
        None => Err(SessionStoreError::NotFound),
    }
}

pub(in super::super) fn load_create(
    c: &Connection,
    sid: SessionId,
) -> Result<Option<CreateReceipt>, SessionStoreError> {
    c.one(
        "SELECT branch_id,created_s,created_ns,durability,owner,duration,checkpoint_id,
        fence,expires_time,expires_ns,receipt_integrity,CAST(feed_seq AS TEXT) FROM create_receipts WHERE session_id=?1",
        bind![id(sid)],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Vec<u8>>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Vec<u8>>(7)?,
                r.get::<_, Vec<u8>>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, Vec<u8>>(10)?,
                sql::exact_integer(r, 11)?,
            ))
        },
    )
    .optional()
    .map_err(map_sqlite)?
    .map(|v| {
        let selector = SessionRef::new(sid, parse(&v.0)?);
        let created = timestamp(&v.1, v.2)?;
        let d = decode_durability(v.3)?;
        let owner = parse(&v.4)?;
        let duration = nz(&v.5)?;
        let row = checkpoint_row(c, parse(&v.6)?)?.ok_or(SessionStoreError::corrupt())?;
        let lease =
            BranchLease::from_store(selector, owner, nz(&v.7)?, lease_time(&v.8, v.9)?, duration);
        let persisted_session = session_head(c, sid)?.ok_or(SessionStoreError::corrupt())?;
        let persisted_branch = branch_row(c, selector)?.ok_or(SessionStoreError::corrupt())?;
        if row.selector != selector
            || row.revision != BranchRevision::INITIAL
            || row.parent.is_some()
            || row.lineage.is_some()
            || row.fence != lease.fence().get()
            || row.kind != RuntimeCheckpointKind::Quiescent
            || row.durability != d
            || persisted_session.initial_branch() != selector.branch_id()
            || persisted_session.created_at() != created
            || persisted_session.durability() != d
            || persisted_branch.lineage.is_some()
        {
            return Err(SessionStoreError::corrupt());
        }
        let session = SessionHead::from_store(
            sid,
            selector.branch_id(),
            SessionRevision::INITIAL,
            created,
            d,
            false,
        );
        let head = BranchHead::from_store(selector, BranchRevision::INITIAL, row.reference);
        let receipt = CreateReceipt::from_store(
            CreateOperation::from_store(
                selector,
                created,
                owner,
                duration,
                row.reference,
                row.commit,
            ),
            session,
            head,
            lease.clone(),
            feed::receipt_seq(v.11)?,
        );
        if create_receipt_integrity(&receipt)? != v.10 {
            return Err(SessionStoreError::corrupt());
        }
        Ok(receipt)
    })
    .transpose()
}
