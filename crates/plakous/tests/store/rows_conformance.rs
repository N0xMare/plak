//! Epoch-42 row store conformance, run against the native store.

use std::error::Error;
use std::num::NonZeroUsize;
use std::path::Path;
use std::str::FromStr;

use futures::executor::block_on;
use plakous::sessions::test_support::{MemoryFeedLimits, MemoryStoreLimits, SqliteRowStore};
use plakous_agent::internal::rows::{
    AttemptOutcome, AttemptPhase, AttemptPhaseRow, AttemptPurpose, CallIntent, CallKind,
    CallOutcome, CallPhase, CallPhaseRow, CommandRow, Commit, Committed, FeedRows, ForkSession,
    Frame, FrameKind, ITEM_PART_BYTES, ItemsRead, JobRow, JobWrite, MAX_NAMED_STATE_KEYS,
    MAX_ROW_BODY_BYTES, NamedStateWrite, NewSession, ProviderStateRow, ProviderStateWrite,
    PruneSession, RootId, RowDelta, RowStore, RowTarget, RowsAt, RowsRead, SegmentRow,
};
use plakous_agent::internal::{
    ArchiveSession, CommandId, DeleteSession, FeedChange, FeedFact, FeedHeadKind, FeedSeq,
    LineOrigin, RuntimeDurability, SessionQuery, SessionRevision, SessionStoreError,
    StoreAdmission, StoreCapacityBound, StoreInvalidReason, StoreReclaimMode,
};
use plakous_model::{
    Actor, AttemptId, CallId, CheckpointId, ContentBlock, ConversationItem, EntryId,
    HistorySegment, HistorySegmentKind, Provenance, SessionId, TextBlock, Timestamp,
    ToolCorrelation, ToolExecutionOwner, ToolResultBlock, ToolResultKind, ToolResultPart, TurnId,
};
use rusqlite::Connection;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The Durable Object cell limit in `sql/limits.rs::MAX_VALUE`.
const MAX_VALUE: usize = 2_000_000;
const _: () = assert!(ITEM_PART_BYTES <= MAX_VALUE);

fn id<T>(value: u128) -> TestResult<T>
where
    T: FromStr,
    T::Err: Error + 'static,
{
    Ok(format!("00000000-0000-4000-8000-{value:012x}").parse()?)
}

fn segment(entry: u128, text: &str) -> TestResult<HistorySegment> {
    let item = ConversationItem::new(
        id::<EntryId>(entry)?,
        Actor::User,
        vec![ContentBlock::Text(TextBlock::new(text, None)?)],
        Provenance::UserInput,
    )?;
    Ok(HistorySegment::new(
        HistorySegmentKind::Conversation,
        vec![item],
    )?)
}

fn rows(first: u64, segments: Vec<HistorySegment>) -> Vec<SegmentRow> {
    let mut ordinal = first;
    segments
        .into_iter()
        .map(|segment| {
            let row = SegmentRow {
                ordinal,
                root: None,
                segment,
            };
            ordinal += row.segment.items().len() as u64;
            row
        })
        .collect()
}

fn limits() -> MemoryStoreLimits {
    MemoryStoreLimits::default()
}

fn new_session(session: u128, items: Vec<SegmentRow>) -> TestResult<NewSession> {
    Ok(NewSession {
        session: id(session)?,
        branch: id(session + 1)?,
        genesis: id(session + 2)?,
        durability: RuntimeDurability::Required,
        created_at: Timestamp::new(1_700_000_000, 5)?,
        origin: LineOrigin::Created,
        binding: b"binding".to_vec(),
        context: b"context".to_vec(),
        items,
        rows: Vec::new(),
        facts: vec![FeedFact::SessionCreated {
            operation_id: "create-1".into(),
            seeded: false,
        }],
    })
}

/// One session with one seeded segment.
fn seeded(store: &SqliteRowStore, session: u128) -> TestResult<Committed> {
    let request = new_session(session, rows(0, vec![segment(session, "seed")?]))?;
    Ok(block_on(store.create(request))?)
}

fn commit(at: &Committed, id_value: u128, rows: Vec<RowDelta>) -> TestResult<Commit> {
    Ok(Commit {
        session: at.session,
        expected: at.head,
        id: id(id_value)?,
        head_kind: FeedHeadKind::Working,
        next_op: 1,
        rows,
        facts: Vec::new(),
    })
}

fn turn(value: u128) -> TestResult<RootId> {
    Ok(RootId::Turn(id::<TurnId>(value)?))
}

fn admit(root: RootId, command: &str) -> TestResult<RowDelta> {
    Ok(RowDelta::AdmitRoot {
        root,
        command: CommandId::new(command)?,
    })
}

fn close(root: RootId) -> RowDelta {
    RowDelta::CloseRoot {
        root,
        terminal: b"terminal".to_vec(),
        usage: b"usage".to_vec(),
    }
}

fn tail(store: &SqliteRowStore, session: SessionId) -> TestResult<u64> {
    Ok(block_on(store.feed_tail(session))?.tail().get())
}

fn refused<T: std::fmt::Debug>(
    result: Result<T, SessionStoreError>,
    expected: SessionStoreError,
) -> TestResult {
    match result {
        Err(error) if error == expected => Ok(()),
        other => Err(format!("expected {expected:?}, got {other:?}").into()),
    }
}

fn file_store(dir: &Path) -> TestResult<SqliteRowStore> {
    Ok(SqliteRowStore::open(
        &dir.join("runtime.sqlite3"),
        limits(),
    )?)
}

#[test]
fn schema_is_twelve_strict_tables_six_indexes_and_no_triggers() -> TestResult {
    let dir = tempfile::tempdir()?;
    drop(file_store(dir.path())?);
    let c = Connection::open(dir.path().join("runtime.sqlite3"))?;
    assert_eq!(
        c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
        29
    );
    assert_eq!(
        c.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))?,
        2
    );
    assert_eq!(
        c.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?,
        "wal"
    );
    let count = |kind: &str| -> rusqlite::Result<i64> {
        c.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = ?1 AND name NOT LIKE 'sqlite_%'",
            [kind],
            |row| row.get(0),
        )
    };
    assert_eq!(count("table")?, 12);
    assert_eq!(count("index")?, 6);
    assert_eq!(count("trigger")?, 0);
    let strict: i64 = c.query_row(
        "SELECT count(*) FROM pragma_table_list WHERE schema = 'main' AND strict = 1
            AND name NOT LIKE 'sqlite_%'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(strict, 12);
    let meta: (i64, i64, i64) = c.query_row(
        "SELECT format_epoch, schema_rev, generation FROM store_meta",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(meta, (42, 29, 1));
    Ok(())
}

#[test]
fn an_epoch_41_store_is_refused_unchanged() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("runtime.sqlite3");
    Connection::open(&path)?.execute_batch("CREATE TABLE runtime_objects (id INTEGER);")?;
    refused(
        SqliteRowStore::open(&path, limits()),
        SessionStoreError::UnsupportedSchema,
    )?;
    let tables: i64 = Connection::open(&path)?.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(tables, 1);
    Ok(())
}

#[test]
fn a_repeated_commit_returns_the_first_receipt() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let genesis = seeded(&store, 0x100)?;
    let request = commit(&genesis, 0x110, vec![admit(turn(0x111)?, "c1")?])?;
    let first = block_on(store.commit(request.clone()))?;
    assert_eq!(first.head.revision.get(), 1);
    assert_eq!(first.seq, FeedSeq::new(2));
    let again = block_on(store.commit(request))?;
    assert_eq!(again, first);
    assert_eq!(tail(&store, genesis.session)?, 2);
    let mut moved = commit(&genesis, 0x110, Vec::new())?;
    moved.expected.revision = first.head.revision;
    refused(
        block_on(store.commit(moved)),
        SessionStoreError::IdentityConflict,
    )?;
    let mut forged = commit(&genesis, 0x110, Vec::new())?;
    forged.expected.checkpoint = first.head.checkpoint;
    refused(
        block_on(store.commit(forged)),
        SessionStoreError::IdentityConflict,
    )?;
    assert_eq!(tail(&store, genesis.session)?, 2);
    Ok(())
}

#[test]
fn a_stale_head_is_refused_and_writes_nothing() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let genesis = seeded(&store, 0x200)?;
    block_on(store.commit(commit(&genesis, 0x210, Vec::new())?))?;
    let stale = commit(&genesis, 0x220, vec![admit(turn(0x221)?, "c1")?])?;
    refused(block_on(store.commit(stale)), SessionStoreError::Conflict)?;
    assert_eq!(tail(&store, genesis.session)?, 2);
    assert!(block_on(store.open(genesis.session))?.open_root.is_none());
    // A matching revision with another checkpoint is stale too.
    let mut forged = commit(&genesis, 0x230, Vec::new())?;
    forged.expected.revision = forged.expected.revision.checked_next().ok_or("revision")?;
    refused(block_on(store.commit(forged)), SessionStoreError::Conflict)?;
    Ok(())
}

#[test]
fn an_unsafe_integer_is_a_capacity_refusal() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let genesis = seeded(&store, 0x280)?;
    let mut request = commit(&genesis, 0x281, Vec::new())?;
    request.next_op = 1 << 53;
    match block_on(store.commit(request)) {
        Err(SessionStoreError::Capacity(capacity)) => {
            assert_eq!(capacity.bound, StoreCapacityBound::SqliteInteger);
        }
        other => return Err(format!("expected capacity, got {other:?}").into()),
    }
    assert_eq!(tail(&store, genesis.session)?, 1);
    Ok(())
}

#[test]
fn a_second_open_supersedes_the_first_handle() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = file_store(dir.path())?;
    assert_eq!(store.generation(), 1);
    let genesis = seeded(&store, 0x300)?;
    // A second open takes the next generation. On the Durable Object a
    // later activation does exactly this; natively the process lock keeps
    // a second handle out, so the test performs that open's one statement.
    Connection::open(dir.path().join("runtime.sqlite3"))?
        .execute("UPDATE store_meta SET generation = generation + 1", [])?;
    let request = commit(&genesis, 0x310, Vec::new())?;
    refused(
        block_on(store.commit(request.clone())),
        SessionStoreError::FenceSuperseded,
    )?;
    refused(
        block_on(store.release(genesis.session, genesis.head)),
        SessionStoreError::FenceSuperseded,
    )?;
    // Reads stay available to the superseded handle.
    assert_eq!(tail(&store, genesis.session)?, 1);
    drop(store);
    let reopened = file_store(dir.path())?;
    assert_eq!(reopened.generation(), 3);
    block_on(reopened.commit(request))?;
    Ok(())
}

#[test]
fn a_second_native_handle_is_store_owned() -> TestResult {
    let dir = tempfile::tempdir()?;
    let first = file_store(dir.path())?;
    refused(
        SqliteRowStore::open(&dir.path().join("runtime.sqlite3"), limits()),
        SessionStoreError::StoreOwned,
    )?;
    // The refused open changed nothing: the first handle still writes.
    let genesis = seeded(&first, 0x350)?;
    block_on(first.commit(commit(&genesis, 0x351, Vec::new())?))?;
    drop(first);
    let second = file_store(dir.path())?;
    assert_eq!(second.generation(), 2);
    assert_eq!(tail(&second, genesis.session)?, 2);
    // In-memory stores take no lock.
    let _a = SqliteRowStore::in_memory(limits())?;
    let _b = SqliteRowStore::in_memory(limits())?;
    Ok(())
}

#[test]
fn a_fork_starts_its_own_line_and_a_rebind_stales_the_earlier_head() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let source = seeded(&store, 0x400)?;
    let target = block_on(store.fork(ForkSession {
        source: source.session,
        expected: source.head,
        target: id(0x410)?,
        branch: id(0x411)?,
        genesis: id(0x412)?,
        created_at: Timestamp::new(1_700_000_001, 0)?,
        binding: None,
        context: None,
        rows: Vec::new(),
        facts: Vec::new(),
    }))?;
    let opened = block_on(store.open(target.session))?;
    let origin = block_on(store.open(source.session))?;
    assert_ne!(opened.session.line, origin.session.line);
    assert_eq!(opened.session.line_generation, 1);
    // The source's head moved by the Branched record; a continuing rebind
    // commits there and moves the line within the session.
    let at = Committed {
        head: origin.session.head,
        ..source
    };
    let rebound = block_on(store.commit(commit(
        &at,
        0x420,
        vec![RowDelta::Binding {
            binding: vec![2],
            branch: id(0x421)?,
            line_generation: origin.session.line_generation + 1,
        }],
    )?))?;
    refused(
        block_on(store.commit(commit(&at, 0x430, Vec::new())?)),
        SessionStoreError::Conflict,
    )?;
    block_on(store.commit(commit(&rebound, 0x440, Vec::new())?))?;
    block_on(store.commit(commit(&target, 0x450, Vec::new())?))?;
    Ok(())
}

#[test]
fn one_root_is_open_at_a_time_and_closes_once() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = file_store(dir.path())?;
    let genesis = seeded(&store, 0x500)?;
    let (first, second) = (turn(0x501)?, turn(0x502)?);
    let admitted = block_on(store.commit(commit(&genesis, 0x510, vec![admit(first, "c1")?])?))?;
    refused(
        block_on(store.commit(commit(&admitted, 0x520, vec![admit(second, "c2")?])?)),
        SessionStoreError::Conflict,
    )?;
    // The partial unique index refuses a second open row on its own.
    let raw = Connection::open(dir.path().join("runtime.sqlite3"))?;
    let session = genesis.session.to_string();
    let inserted = raw.execute(
        "INSERT INTO turns (session_id, root_id, kind, command_id, admitted_seq)
         VALUES (?1, 'turn:other', 1, 'c9', 2)",
        [&session],
    );
    assert!(inserted.is_err(), "turns_open admitted a second open root");
    drop(raw);

    let closed = block_on(store.commit(commit(&admitted, 0x530, vec![close(first)])?))?;
    let tail_after_close = tail(&store, genesis.session)?;
    refused(
        block_on(store.commit(commit(&closed, 0x540, vec![close(first)])?)),
        SessionStoreError::Conflict,
    )?;
    assert_eq!(tail(&store, genesis.session)?, tail_after_close);
    let terminal = block_on(store.rows_at(RowsRead {
        session: genesis.session,
        at: closed.head.checkpoint,
        target: RowTarget::Terminal(first),
    }))?;
    let RowsAt::Terminal(Some(terminal)) = terminal else {
        return Err("terminal missing".into());
    };
    assert_eq!(terminal.seq, closed.seq);
    assert_eq!(terminal.terminal, b"terminal");
    // A closed root's id cannot be admitted again; another root can.
    refused(
        block_on(store.commit(commit(&closed, 0x550, vec![admit(first, "c3")?])?)),
        SessionStoreError::Conflict,
    )?;
    block_on(store.commit(commit(&closed, 0x560, vec![admit(second, "c4")?])?))?;
    Ok(())
}

type Canonical = Vec<Vec<u8>>;

fn canonical(segments: &[HistorySegment]) -> Canonical {
    segments
        .iter()
        .map(|segment| segment.canonical_bytes().to_vec())
        .collect()
}

fn read_items(
    store: &SqliteRowStore,
    session: SessionId,
    at: Option<CheckpointId>,
) -> TestResult<Option<Canonical>> {
    Ok(block_on(store.items(ItemsRead {
        session,
        at,
        first_ordinal: 0,
        count: u64::MAX,
    }))?
    .map(|segments| canonical(&segments)))
}

fn call_phases(store: &SqliteRowStore, at: &Committed, op: u64) -> TestResult<Vec<u8>> {
    let RowsAt::Call(rows) = block_on(store.rows_at(RowsRead {
        session: at.session,
        at: at.head.checkpoint,
        target: RowTarget::Call(op),
    }))?
    else {
        return Err("call read answered another shape".into());
    };
    Ok(rows.iter().map(|row| row.phase.number()).collect())
}

fn has_terminal(store: &SqliteRowStore, at: &Committed, root: RootId) -> TestResult<bool> {
    let RowsAt::Terminal(terminal) = block_on(store.rows_at(RowsRead {
        session: at.session,
        at: at.head.checkpoint,
        target: RowTarget::Terminal(root),
    }))?
    else {
        return Err("terminal read answered another shape".into());
    };
    Ok(terminal.is_some())
}

fn call(root: RootId, phase: CallPhase) -> RowDelta {
    RowDelta::Call(CallPhaseRow {
        op: 1,
        root,
        phase,
        body: Some(b"body".to_vec()),
    })
}

fn attempt(attempt: AttemptId, root: RootId, phase: AttemptPhase) -> RowDelta {
    RowDelta::Attempt(AttemptPhaseRow {
        attempt,
        root,
        phase,
        body: None,
    })
}

#[test]
fn reads_as_of_a_checkpoint_survive_rewrites_epochs_and_prune() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let genesis = seeded(&store, 0x600)?;
    let session = genesis.session;
    let root = turn(0x601)?;
    let round = id::<AttemptId>(0x602)?;
    let intent = CallIntent {
        attempt: round,
        call: id::<CallId>(0x603)?,
        source_index: Some(0),
        kind: CallKind::Effect,
        mutating: true,
        parent: None,
    };
    let prepared = AttemptPhase::Prepared {
        op: 2,
        purpose: AttemptPurpose::Round,
        round: Some(0),
    };
    let (seed, tool) = (segment(0x600, "seed")?, segment(0x611, "tool output")?);
    let mut first = commit(
        &genesis,
        0x610,
        vec![
            admit(root, "c1")?,
            attempt(round, root, prepared.clone()),
            RowDelta::AppendItems(rows(1, vec![tool.clone()])),
            call(root, CallPhase::Prepared(intent)),
        ],
    )?;
    first.next_op = 3;
    let appended = block_on(store.commit(first))?;
    // One deterministic attempt id dispatches once.
    refused(
        block_on(store.commit(commit(
            &appended,
            0x615,
            vec![attempt(round, root, prepared)],
        )?)),
        SessionStoreError::Conflict,
    )?;

    let masked = segment(0x600, "[masked]")?;
    let masked_at = block_on(store.commit(commit(
        &appended,
        0x620,
        vec![
            call(root, CallPhase::Dispatched),
            RowDelta::RewriteItems(rows(0, vec![masked.clone()])),
        ],
    )?))?;
    let summary = segment(0x630, "summary")?;
    let compacted_at = block_on(store.commit(commit(
        &masked_at,
        0x630,
        vec![
            call(root, CallPhase::Settled(CallOutcome::Completed)),
            RowDelta::OpenEpoch {
                epoch: 1,
                items: rows(0, vec![summary.clone(), tool.clone()]),
            },
        ],
    )?))?;
    let closed_at = block_on(store.commit(commit(&compacted_at, 0x640, vec![close(root)])?))?;

    let before = canonical(&[seed, tool.clone()]);
    let rewritten = canonical(&[masked, tool.clone()]);
    let compacted = canonical(&[summary, tool]);
    let check = |pruned: bool| -> TestResult {
        let old = |rows: &Canonical| (!pruned).then(|| rows.clone());
        assert_eq!(
            read_items(&store, session, Some(appended.head.checkpoint))?,
            old(&before)
        );
        assert_eq!(
            read_items(&store, session, Some(masked_at.head.checkpoint))?,
            old(&rewritten)
        );
        assert_eq!(
            read_items(&store, session, Some(compacted_at.head.checkpoint))?,
            Some(compacted.clone())
        );
        Ok(())
    };
    assert_eq!(read_items(&store, session, None)?, Some(compacted.clone()));
    check(false)?;
    assert_eq!(call_phases(&store, &appended, 1)?, [1]);
    assert_eq!(call_phases(&store, &masked_at, 1)?, [1, 4]);
    assert_eq!(call_phases(&store, &compacted_at, 1)?, [1, 4, 5]);
    assert!(!has_terminal(&store, &compacted_at, root)?);
    assert!(has_terminal(&store, &closed_at, root)?);
    assert_eq!(block_on(store.open(session))?.history.len(), 2);

    // Four newer passes leave the masking and epoch passes unprotected.
    let mut later = block_on(store.commit(commit(&closed_at, 0x650, Vec::new())?))?;
    let mut latest = compacted.clone();
    for pass in 0..4_u8 {
        let summary = segment(0x630, &format!("summary {pass}"))?;
        latest[0] = summary.canonical_bytes().to_vec();
        later = block_on(store.commit(commit(
            &later,
            0x660 + u128::from(pass),
            vec![RowDelta::RewriteItems(rows(0, vec![summary]))],
        )?))?;
    }
    let pruned = block_on(store.prune(PruneSession {
        session,
        expected: later.head,
        below: later.seq,
    }))?;
    // Epoch 0 held the seed at revisions 0 and 1 and the tool segment.
    assert_eq!(pruned.items, 3);
    assert_eq!((pruned.calls, pruned.attempts), (3, 1));
    check(true)?;
    assert_eq!(read_items(&store, session, None)?, Some(latest));
    // Reads after the prune at checkpoints that keep their rows still answer.
    assert!(has_terminal(&store, &closed_at, root)?);
    assert_eq!(call_phases(&store, &compacted_at, 1)?, Vec::<u8>::new());
    Ok(())
}

#[test]
fn a_count_preserving_rewrite_round_trips_its_fact() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let genesis = seeded(&store, 0x700)?;
    let root = turn(0x701)?;
    let admitted = block_on(store.commit(commit(&genesis, 0x710, vec![admit(root, "c1")?])?))?;
    let fact = FeedFact::HistoryRewritten {
        turn_id: root.turn_id(),
        first_ordinal: 0,
        count: 1,
    };
    let masked = segment(0x700, "[replaced tool result]")?;
    let mut request = commit(
        &admitted,
        0x720,
        vec![RowDelta::RewriteItems(rows(0, vec![masked.clone()]))],
    )?;
    request.facts = vec![fact.clone()];
    let rewritten = block_on(store.commit(request))?;
    let FeedRows::Records { records, .. } =
        block_on(store.read_feed(genesis.session, admitted.seq, NonZeroUsize::MIN))?
    else {
        return Err("feed behind retention".into());
    };
    assert_eq!(records[0].facts(), [fact]);
    assert_eq!(
        read_items(&store, genesis.session, Some(rewritten.head.checkpoint))?,
        Some(canonical(&[masked]))
    );
    // A rewrite that changes an entry count, or names no segment, is a new
    // epoch's job and is refused without a write.
    let two = HistorySegment::new(
        HistorySegmentKind::Conversation,
        [segment(0x730, "x")?, segment(0x731, "y")?]
            .iter()
            .flat_map(|segment| segment.items().to_vec())
            .collect(),
    )?;
    let topology = SessionStoreError::Invalid(StoreInvalidReason::CheckpointCommitTopology);
    for rows in [rows(0, vec![two]), rows(1, vec![segment(0x740, "z")?])] {
        refused(
            block_on(store.commit(commit(
                &rewritten,
                0x750,
                vec![RowDelta::RewriteItems(rows)],
            )?)),
            topology,
        )?;
    }
    assert_eq!(tail(&store, genesis.session)?, rewritten.seq.get());
    Ok(())
}

fn text_segment(entry: u128, blocks: &[usize]) -> TestResult<HistorySegment> {
    let blocks = blocks
        .iter()
        .map(|&len| Ok(ContentBlock::Text(TextBlock::new("a".repeat(len), None)?)))
        .collect::<TestResult<Vec<_>>>()?;
    let item = ConversationItem::new(
        id::<EntryId>(entry)?,
        Actor::User,
        blocks,
        Provenance::UserInput,
    )?;
    Ok(HistorySegment::new(
        HistorySegmentKind::Conversation,
        vec![item],
    )?)
}

/// Every stored part length of one session, by ordinal then part.
fn part_lengths(path: &Path, session: SessionId) -> TestResult<Vec<(i64, i64, usize)>> {
    let c = Connection::open(path)?;
    let mut statement = c.prepare(
        "SELECT ordinal, part, length(bytes) FROM items WHERE session_id = ?1
         ORDER BY ordinal, part",
    )?;
    let rows = statement
        .query_map([session.to_string()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .map(|(ordinal, part, len)| (ordinal, part, usize::try_from(len).unwrap_or(usize::MAX)))
        .collect())
}

/// The largest text or blob cell in any column of any table.
fn largest_cell(path: &Path) -> TestResult<usize> {
    let c = Connection::open(path)?;
    let tables = c
        .prepare(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut largest = 0_i64;
    for table in tables {
        let columns = c
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for column in columns {
            let cell: i64 = c.query_row(
                &format!("SELECT COALESCE(max(length(CAST({column} AS BLOB))), 0) FROM {table}"),
                [],
                |row| row.get(0),
            )?;
            largest = largest.max(cell);
        }
    }
    Ok(usize::try_from(largest)?)
}

#[test]
fn segments_split_at_exactly_256_kib() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("runtime.sqlite3");
    let store = file_store(dir.path())?;
    let overhead = text_segment(1, &[1])?.canonical_bytes().len() - 1;
    let exact = text_segment(0x800, &[ITEM_PART_BYTES - overhead])?;
    let over = text_segment(0x801, &[ITEM_PART_BYTES - overhead + 1])?;
    assert_eq!(exact.canonical_bytes().len(), ITEM_PART_BYTES);
    assert_eq!(over.canonical_bytes().len(), ITEM_PART_BYTES + 1);
    let genesis = block_on(store.create(new_session(
        0x800,
        rows(0, vec![exact.clone(), over.clone()]),
    )?))?;
    assert_eq!(
        part_lengths(&path, genesis.session)?,
        [(0, 0, ITEM_PART_BYTES), (1, 0, ITEM_PART_BYTES), (1, 1, 1)]
    );
    assert_eq!(
        read_items(&store, genesis.session, None)?,
        Some(canonical(&[exact, over]))
    );
    Ok(())
}

#[test]
fn a_64_mib_segment_round_trips_in_256_kib_parts() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("runtime.sqlite3");
    let store = file_store(dir.path())?;
    // Four blocks just under the 16 MiB block bound: as close to the 64 MiB
    // segment bound as one canonical segment reaches.
    let block = 16 * 1024 * 1024 - 4096;
    let big = text_segment(0x900, &[block; 4])?;
    let len = big.canonical_bytes().len();
    assert!(len > 63 * 1024 * 1024 && len <= 64 * 1024 * 1024, "{len}");
    let genesis = seeded(&store, 0x900)?;
    let root = turn(0x901)?;
    let appended = block_on(store.commit(commit(
        &genesis,
        0x910,
        vec![
            admit(root, "c1")?,
            RowDelta::AppendItems(rows(1, vec![big.clone()])),
        ],
    )?))?;
    let parts = part_lengths(&path, genesis.session)?;
    let big_parts: Vec<_> = parts.iter().filter(|(ordinal, ..)| *ordinal == 1).collect();
    assert_eq!(big_parts.len(), len.div_ceil(ITEM_PART_BYTES));
    assert!(big_parts.iter().all(|(.., part)| *part <= ITEM_PART_BYTES));
    let largest = largest_cell(&path)?;
    assert!(largest <= ITEM_PART_BYTES, "{largest}");
    let read = block_on(store.items(ItemsRead {
        session: genesis.session,
        at: Some(appended.head.checkpoint),
        first_ordinal: 1,
        count: 1,
    }))?
    .ok_or("segment pruned")?;
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].identity(), big.identity());
    Ok(())
}

#[test]
fn multi_megabyte_tool_settlement_reopens_in_bounded_parts_and_is_reclaimed() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("runtime.sqlite3");
    let store = file_store(dir.path())?;
    let genesis = seeded(&store, 0x990)?;
    let session = genesis.session;
    let root = turn(0x991)?;
    let intent = CallIntent {
        attempt: id(0x992)?,
        call: id(0x993)?,
        source_index: Some(0),
        kind: CallKind::Effect,
        mutating: false,
        parent: None,
    };
    let result = ToolResultBlock::new(
        intent.call,
        ToolExecutionOwner::Local,
        ToolResultKind::Success,
        vec![ToolResultPart::Text(TextBlock::new(
            "0123".repeat(524_289),
            None,
        )?)],
        ToolCorrelation::default(),
    )?;
    let mut request = commit(
        &genesis,
        0x994,
        vec![
            admit(root, "large")?,
            call(root, CallPhase::Prepared(intent)),
            call(root, CallPhase::Dispatched),
            RowDelta::Call(CallPhaseRow {
                op: 1,
                root,
                phase: CallPhase::Settled(CallOutcome::Completed),
                body: Some(serde_json::to_vec(&result)?),
            }),
            close(root),
        ],
    )?;
    request.next_op = 2;
    request.head_kind = FeedHeadKind::Quiescent;
    let closed = block_on(store.commit(request))?;
    drop(store);
    let store = file_store(dir.path())?;
    assert!(block_on(store.open(session))?.open_root.is_none());
    assert_eq!(largest_cell(&path)?, ITEM_PART_BYTES);
    let read = RowsRead {
        session,
        at: closed.head.checkpoint,
        target: RowTarget::Call(1),
    };
    let RowsAt::Call(phases) = block_on(store.rows_at(read))? else {
        return Err("missing call".into());
    };
    let body = phases[2].body.as_deref().ok_or("missing settlement")?;
    assert_eq!(serde_json::from_slice::<ToolResultBlock>(body)?, result);
    let c = Connection::open(path)?;
    assert_eq!(c.execute("DELETE FROM body_parts WHERE part = 2", [])?, 1);
    refused(block_on(store.rows_at(read)), SessionStoreError::corrupt())?;
    let later = block_on(store.commit(commit(&closed, 0x995, Vec::new())?))?;
    block_on(store.prune(PruneSession {
        session,
        expected: later.head,
        below: later.seq,
    }))?;
    assert_eq!(
        c.query_row("SELECT count(*) FROM body_parts", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn a_fork_copies_the_live_epoch_without_provider_state() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let genesis = seeded(&store, 0xa00)?;
    let session = genesis.session;
    let root = turn(0xa01)?;
    let state = ProviderStateRow {
        kind: "responses".into(),
        version: 1,
        epoch: 1,
        covered: 2,
        state: b"opaque".to_vec(),
    };
    let summary = segment(0xa10, "summary")?;
    let masked = segment(0xa11, "[masked]")?;
    let worked = block_on(store.commit(commit(
        &genesis,
        0xa10,
        vec![
            admit(root, "c1")?,
            RowDelta::OpenEpoch {
                epoch: 1,
                items: rows(0, vec![summary.clone(), segment(0xa12, "tail")?]),
            },
            RowDelta::RewriteItems(rows(1, vec![masked.clone()])),
            RowDelta::ProviderState(ProviderStateWrite::Put(state.clone())),
            RowDelta::NamedState(NamedStateWrite::Put {
                key: "todo".into(),
                value: b"[]".to_vec(),
            }),
            close(root),
        ],
    )?))?;
    assert_eq!(block_on(store.open(session))?.provider_state, [state]);
    let fork = ForkSession {
        source: session,
        expected: worked.head,
        target: id(0xa20)?,
        branch: id(0xa21)?,
        genesis: id(0xa22)?,
        created_at: Timestamp::new(1_700_000_002, 0)?,
        binding: None,
        context: None,
        rows: Vec::new(),
        facts: Vec::new(),
    };
    let target = block_on(store.fork(fork.clone()))?;
    assert_eq!(block_on(store.fork(fork))?, target);
    let opened = block_on(store.open(target.session))?;
    let source = block_on(store.open(session))?;
    assert_eq!(canonical(&opened.history), canonical(&[summary, masked]));
    assert_eq!(opened.session.history_epoch, 0);
    assert_eq!(opened.provider_state, []);
    assert_eq!(opened.session.binding, source.session.binding);
    assert_eq!(opened.session.context, source.session.context);
    assert_eq!(opened.session.line_generation, 1);
    assert_ne!(opened.session.line, source.session.line);
    assert_eq!(
        opened.session.origin,
        LineOrigin::Forked {
            line: source.session.line,
            source: plakous_agent::internal::SessionRef::new(session, source.session.branch),
            checkpoint: worked.head.checkpoint,
        }
    );
    // The source carries a Branched record and its topology moved.
    assert_eq!(source.session.topology, SessionRevision::from_store(1));
    let FeedRows::Records { records, .. } =
        block_on(store.read_feed(session, worked.seq, NonZeroUsize::MIN))?
    else {
        return Err("feed behind retention".into());
    };
    let genesis_id: CheckpointId = id(0xa22)?;
    refused(
        block_on(store.items(ItemsRead {
            session,
            at: Some(genesis_id),
            first_ordinal: 0,
            count: 1,
        })),
        SessionStoreError::NotFound,
    )?;
    assert!(matches!(
        records[0].header().change,
        FeedChange::Branched { new_head: false, target, .. } if target == genesis_id
    ));
    assert_eq!(opened.named_state, [("todo".to_owned(), b"[]".to_vec())]);
    block_on(store.commit(commit(
        &target,
        0xa30,
        vec![RowDelta::NamedState(NamedStateWrite::Remove {
            key: "todo".into(),
        })],
    )?))?;
    assert_eq!(block_on(store.open(target.session))?.named_state, []);
    assert_eq!(
        block_on(store.open(session))?.named_state,
        opened.named_state
    );
    // A source with an open root cannot be forked.
    let busy = block_on(store.commit(Commit {
        expected: source.session.head,
        ..commit(&worked, 0xa40, vec![admit(turn(0xa41)?, "c2")?])?
    }))?;
    refused(
        block_on(store.fork(ForkSession {
            source: session,
            expected: busy.head,
            target: id(0xa50)?,
            branch: id(0xa51)?,
            genesis: id(0xa52)?,
            created_at: Timestamp::new(1_700_000_003, 0)?,
            binding: None,
            context: None,
            rows: Vec::new(),
            facts: Vec::new(),
        })),
        SessionStoreError::Invalid(StoreInvalidReason::ForkSourceNotQuiescent),
    )?;
    Ok(())
}

#[test]
fn archive_and_delete_are_idempotent_and_leave_a_tombstone() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let genesis = seeded(&store, 0xb00)?;
    let session = genesis.session;
    let root = turn(0xb01)?;
    let open = block_on(store.commit(commit(&genesis, 0xb10, vec![admit(root, "c1")?])?))?;
    let archive = ArchiveSession::new(session, SessionRevision::INITIAL);
    refused(
        block_on(store.archive(archive)),
        SessionStoreError::Conflict,
    )?;
    refused(
        block_on(store.delete(DeleteSession::new(session, SessionRevision::INITIAL))),
        SessionStoreError::Invalid(StoreInvalidReason::SessionNotArchived),
    )?;
    block_on(store.commit(commit(&open, 0xb20, vec![close(root)])?))?;
    let archived = block_on(store.archive(archive))?;
    assert!(archived.session().is_archived());
    assert_eq!(
        archived.session().revision(),
        SessionRevision::from_store(1)
    );
    assert_eq!(block_on(store.archive(archive))?, archived);
    refused(block_on(store.open(session)), SessionStoreError::Archived)?;
    let listed = block_on(store.list(SessionQuery::new(NonZeroUsize::MIN)))?;
    assert_eq!(listed.items(), []);
    let listed = block_on(store.list(SessionQuery::new(NonZeroUsize::MIN).include_archived(true)))?;
    assert_eq!(listed.items().len(), 1);

    let delete = DeleteSession::new(session, SessionRevision::from_store(1));
    let deleted = block_on(store.delete(delete))?;
    assert_eq!(block_on(store.delete(delete))?, deleted);
    assert_eq!(deleted.reclaimed_checkpoints(), 3);
    refused(block_on(store.open(session)), SessionStoreError::NotFound)?;
    refused(
        block_on(store.feed_tail(session)),
        SessionStoreError::NotFound,
    )?;
    // The tombstone keeps the identity reserved.
    // A retried create meets no feed record and is refused, like a new one.
    refused(
        block_on(store.create(new_session(0xb00, Vec::new())?)),
        SessionStoreError::IdentityConflict,
    )?;
    let mut reused = new_session(0xb00, Vec::new())?;
    reused.genesis = id(0xb99)?;
    refused(
        block_on(store.create(reused)),
        SessionStoreError::IdentityConflict,
    )?;
    let usage = block_on(store.usage())?;
    assert_eq!(usage.bounds()[1].used(), 0);
    Ok(())
}

#[test]
fn session_pages_respect_the_store_limit_and_archives_count_until_deletion() -> TestResult {
    let defaults = limits();
    let three = NonZeroUsize::new(3).ok_or("three")?;
    let store = SqliteRowStore::in_memory(MemoryStoreLimits::new(
        three,
        defaults.max_branches_per_session(),
        defaults.max_checkpoints(),
        defaults.max_objects(),
        defaults.max_object_bytes(),
        NonZeroUsize::MIN,
    ))?;
    let last = seeded(&store, 0xb60)?;
    let first = seeded(&store, 0xb40)?;
    let middle = seeded(&store, 0xb50)?;
    let archive = block_on(store.archive(ArchiveSession::new(
        middle.session,
        SessionRevision::INITIAL,
    )))?;
    let pending = new_session(0xb70, Vec::new())?;
    assert!(matches!(
        block_on(store.create(pending.clone())),
        Err(SessionStoreError::Capacity(capacity)) if capacity.bound == StoreCapacityBound::Sessions
    ));
    refused(
        block_on(store.open(pending.session)),
        SessionStoreError::NotFound,
    )?;
    for archived in [false, true] {
        let mut query = SessionQuery::new(three).include_archived(archived);
        for expected in [
            Some(first.session),
            archived.then_some(middle.session),
            Some(last.session),
        ]
        .into_iter()
        .flatten()
        {
            let page = block_on(store.list(query))?;
            assert_eq!(page.items().len(), 1);
            let head = page.items()[0].head();
            assert_eq!(head.session_id(), expected);
            assert_eq!(head.is_archived(), expected == middle.session);
            assert_eq!(
                page.next_after(),
                (expected != last.session).then_some(expected)
            );
            query = query.after(expected);
        }
    }
    block_on(store.delete(DeleteSession::new(
        middle.session,
        archive.session().revision(),
    )))?;
    block_on(store.create(pending))?;
    Ok(())
}

#[test]
fn reclaim_keeps_the_head_receipt_before_nonpublishing_records() -> TestResult {
    let feed = MemoryFeedLimits::new(1, u64::MAX, NonZeroUsize::MIN);
    let store = SqliteRowStore::in_memory(limits().with_feed_limits(feed))?;
    let genesis = seeded(&store, 0xb50)?;
    let request = commit(&genesis, 0xb51, Vec::new())?;
    let at = block_on(store.commit(request.clone()))?;
    block_on(store.release(at.session, at.head))?;
    block_on(store.prune(PruneSession {
        session: at.session,
        expected: at.head,
        below: at.seq,
    }))?;
    block_on(store.reclaim(StoreReclaimMode::Drain))?;
    assert_eq!(
        block_on(store.feed_tail(at.session))?.retained_from(),
        at.seq
    );
    assert_eq!(block_on(store.commit(request))?, at);
    assert!(read_items(&store, at.session, Some(at.head.checkpoint))?.is_some());
    Ok(())
}

#[test]
fn feed_records_keep_their_encoding_and_reclaim_trims_them() -> TestResult {
    let feed = MemoryFeedLimits::new(8, u64::MAX, NonZeroUsize::MIN.saturating_add(63));
    let store = SqliteRowStore::in_memory(limits().with_feed_limits(feed))?;
    let mut at = seeded(&store, 0xc00)?;
    let session = at.session;
    for step in 0..8 {
        at = block_on(store.commit(commit(&at, 0xc10 + step, Vec::new())?))?;
    }
    block_on(store.release(session, at.head))?;
    // An exact repetition appends nothing.
    block_on(store.release(session, at.head))?;
    assert_eq!(tail(&store, session)?, 10);
    let FeedRows::Records { records, window } = block_on(store.read_feed(
        session,
        FeedSeq::ZERO,
        NonZeroUsize::new(64).ok_or("limit")?,
    ))?
    else {
        return Err("feed behind retention".into());
    };
    assert_eq!(window.tail().get(), 10);
    assert_eq!(records.len(), 10);
    assert_eq!(
        records[9].header().change,
        FeedChange::LeaseReleased {
            head: at.head.checkpoint,
            fence: store.generation(),
        }
    );
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record.header().seq.get(), index as u64 + 1);
        let bytes = record.encode()?;
        assert_eq!(
            plakous_agent::internal::FeedRecord::decode(&bytes)?,
            *record
        );
    }
    let report = block_on(store.reclaim(StoreReclaimMode::Drain))?;
    assert_eq!(report.objects(), 3);
    assert!(!report.pending());
    let window = block_on(store.feed_tail(session))?;
    assert_eq!((window.retained_from().get(), window.tail().get()), (4, 10));
    let behind = block_on(store.read_feed(session, FeedSeq::new(1), NonZeroUsize::MIN))?;
    assert!(matches!(behind, FeedRows::BehindRetention { head, .. } if head == at.head));
    let FeedRows::Records { records: kept, .. } = block_on(store.read_feed(
        session,
        FeedSeq::new(3),
        NonZeroUsize::new(8).ok_or("limit")?,
    ))?
    else {
        return Err("feed behind retention".into());
    };
    assert_eq!(kept, records[3..]);
    Ok(())
}

/// A fork publishes the target and advances the source topology in one WAL
/// transaction. Lose the acknowledgement at the native post-commit hook.
#[cfg(unix)]
#[test]
fn fork_survives_sigkill_after_commit_without_a_second_publication() -> TestResult {
    use plakous::sessions::test_support::commit_trace::{KILL_ENV, TRACE_ENV};
    use std::os::unix::process::ExitStatusExt as _;

    const CHILD: &str = "PLAK_ROW_FORK_CRASH_DIRECTORY";
    let fork = |source: &Committed| -> TestResult<_> {
        Ok(ForkSession {
            source: source.session,
            expected: source.head,
            target: id(0xc10)?,
            branch: id(0xc11)?,
            genesis: id(0xc12)?,
            created_at: Timestamp::new(1_700_000_002, 0)?,
            binding: Some(b"target binding".to_vec()),
            context: Some(b"target context".to_vec()),
            rows: vec![RowDelta::NamedState(NamedStateWrite::Put {
                key: "task".into(),
                value: b"forked".to_vec(),
            })],
            facts: Vec::new(),
        })
    };
    if let Some(dir) = std::env::var_os(CHILD) {
        let store = file_store(Path::new(&dir))?;
        let source = seeded(&store, 0xc00)?;
        block_on(store.fork(fork(&source)?))?;
        return Err("post-commit hook did not fire".into());
    }
    let dir = tempfile::tempdir()?;
    let result = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "rows_conformance::fork_survives_sigkill_after_commit_without_a_second_publication",
        ])
        .env(CHILD, dir.path())
        .env(TRACE_ENV, dir.path().join("commits.jsonl"))
        .env(KILL_ENV, "runtime:2")
        .output()?;
    assert_eq!(result.status.signal(), Some(9), "{result:?}");
    let store = file_store(dir.path())?;
    let source = block_on(store.open(id(0xc00)?))?;
    let target = block_on(store.open(id(0xc10)?))?;
    assert_eq!(source.session.topology, SessionRevision::from_store(1));
    assert_eq!(source.session.feed.tail(), FeedSeq::new(2));
    assert_eq!(target.session.feed.tail(), FeedSeq::new(1));
    assert_eq!(source.history, target.history);
    assert_eq!(target.session.binding, b"target binding");
    assert_eq!(target.session.context, b"target context");
    assert_eq!(
        target.named_state,
        [("task".to_owned(), b"forked".to_vec())]
    );
    assert_eq!(source.named_state, []);
    let receipt = block_on(store.fork(fork(&seeded(&store, 0xc00)?)?))?;
    assert_eq!(receipt.head, target.session.head);
    assert_eq!(block_on(store.open(source.session.session))?, source);
    assert_eq!(block_on(store.open(target.session.session))?, target);
    Ok(())
}

#[test]
fn genesis_and_rebind_preserve_jobs_and_named_state_across_reopen() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = file_store(dir.path())?;
    let mut create = new_session(0xd00, vec![])?;
    let mut job = JobRow {
        job: 7,
        record: b"running".to_vec(),
        terminal: None,
    };
    create.rows = vec![
        RowDelta::Job(JobWrite::Put(job.clone())),
        RowDelta::NamedState(NamedStateWrite::Put {
            key: "answer".into(),
            value: br#"{"n":42}"#.to_vec(),
        }),
    ];
    let genesis = block_on(store.create(create.clone()))?;
    let initial = block_on(store.open(genesis.session))?;
    assert_eq!(initial.jobs, [job.clone()]);
    assert_eq!(
        initial.named_state,
        [("answer".to_string(), br#"{"n":42}"#.to_vec())]
    );
    job.terminal = Some(b"exited".to_vec());
    let settled = block_on(store.commit(commit(
        &genesis,
        0xd10,
        vec![
            RowDelta::Job(JobWrite::Put(job.clone())),
            RowDelta::ProviderState(ProviderStateWrite::Put(ProviderStateRow {
                kind: "response".into(),
                version: 1,
                epoch: 0,
                covered: 0,
                state: vec![1],
            })),
        ],
    )?))?;
    let rebind = commit(
        &settled,
        0xd11,
        vec![
            RowDelta::Binding {
                binding: vec![2],
                branch: id(0xd12)?,
                line_generation: 2,
            },
            RowDelta::Context(vec![3]),
        ],
    )?;
    let rebound = block_on(store.commit(rebind.clone()))?;
    drop(store);
    let store = file_store(dir.path())?;
    assert_eq!(block_on(store.create(create))?, genesis);
    assert_eq!(block_on(store.commit(rebind))?, rebound);
    let opened = block_on(store.open(genesis.session))?;
    assert_eq!(opened.session.head, rebound.head);
    assert_eq!(opened.session.branch, id(0xd12)?);
    assert_eq!(opened.session.line, initial.session.line);
    assert_eq!(opened.session.line_generation, 2);
    assert_eq!(opened.session.binding, [2]);
    assert_eq!(opened.session.context, [3]);
    assert_eq!(opened.session.feed.tail(), rebound.seq);
    assert_eq!(opened.provider_state, []);
    assert_eq!(opened.named_state, initial.named_state);
    assert_eq!(opened.jobs, [job]);
    assert_eq!(rebound.head.revision.get(), 2);
    block_on(store.prune(PruneSession {
        session: rebound.session,
        expected: rebound.head,
        below: rebound.seq,
    }))?;
    let FeedRows::Records { records, .. } =
        block_on(store.read_feed(rebound.session, rebound.seq, NonZeroUsize::MIN))?
    else {
        return Err("missing prune".into());
    };
    assert!(
        matches!(records[0].header().change, FeedChange::Pruned { horizon, .. } if horizon == rebound.head.revision)
    );
    block_on(store.commit(commit(
        &rebound,
        0xd13,
        vec![RowDelta::Job(JobWrite::Remove(7))],
    )?))?;
    assert_eq!(block_on(store.open(genesis.session))?.jobs, []);
    Ok(())
}

#[test]
fn command_progress_frame_and_latest_attempt_locator_survive_reopen() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = file_store(dir.path())?;
    let genesis = seeded(&store, 0xe00)?;
    let root = turn(0xe01)?;
    let round = id(0xe02)?;
    let frame = Frame {
        kind: FrameKind::ServerPause,
        bytes: vec![5],
    };
    let mut command = CommandRow {
        command: "root".into(),
        op: Some(1),
        record: vec![1],
    };
    let bound = |locator| {
        RowDelta::Attempt(AttemptPhaseRow {
            attempt: round,
            root,
            phase: AttemptPhase::Bound,
            body: Some(vec![locator]),
        })
    };
    let mut start = commit(
        &genesis,
        0xe03,
        vec![
            admit(root, "root")?,
            RowDelta::Command(command.clone()),
            attempt(
                round,
                root,
                AttemptPhase::Prepared {
                    op: 2,
                    purpose: AttemptPurpose::Round,
                    round: Some(1),
                },
            ),
            attempt(round, root, AttemptPhase::Dispatched),
            bound(1),
            RowDelta::SetFrame {
                root,
                frame: Some(frame.clone()),
            },
        ],
    )?;
    start.next_op = 3;
    let admitted = block_on(store.commit(start))?;
    command.record = vec![2];
    let progress = block_on(store.commit(commit(
        &admitted,
        0xe04,
        vec![RowDelta::Command(command.clone()), bound(2)],
    )?))?;
    drop(store);
    let store = file_store(dir.path())?;
    let opened = block_on(store.open(genesis.session))?;
    assert_eq!(opened.commands, [command]);
    assert_eq!(opened.session.next_op, 3);
    let working = opened.open_root.ok_or("missing continuation")?;
    assert_eq!(working.root.admitted, admitted.seq);
    assert_eq!(working.frame, Some(frame));
    assert_eq!(working.attempts.len(), 3);
    assert_eq!(RowDelta::Attempt(working.attempts[2].clone()), bound(2));
    for (at, locator) in [(admitted.head.checkpoint, 1), (progress.head.checkpoint, 2)] {
        let RowsAt::Attempt(phases) = block_on(store.rows_at(RowsRead {
            session: genesis.session,
            at,
            target: RowTarget::Attempt(round),
        }))?
        else {
            return Err("missing attempt".into());
        };
        assert_eq!(phases.len(), 3);
        assert_eq!(RowDelta::Attempt(phases[2].clone()), bound(locator));
    }
    let settle = attempt(
        round,
        root,
        AttemptPhase::Settled {
            outcome: AttemptOutcome::Completed,
            usage: Some(vec![42]),
        },
    );
    let settled = block_on(store.commit(commit(&progress, 0xe05, vec![settle.clone()])?))?;
    refused(
        block_on(store.commit(commit(&settled, 0xe06, vec![bound(3)])?)),
        SessionStoreError::Conflict,
    )?;
    refused(
        block_on(store.commit(commit(&settled, 0xe06, vec![settle])?)),
        SessionStoreError::Conflict,
    )?;
    let closed = block_on(store.commit(commit(&settled, 0xe07, vec![close(root)])?))?;
    assert!(block_on(store.open(genesis.session))?.open_root.is_none());
    assert!(!has_terminal(&store, &settled, root)?);
    assert!(has_terminal(&store, &closed, root)?);
    Ok(())
}

#[test]
fn rejected_command_id_is_reusable_only_after_retirement() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let genesis = seeded(&store, 0xe10)?;
    let id = CommandId::new("retired")?;
    let mut receipt = CommandRow {
        command: id.as_str().to_owned(),
        op: None,
        record: vec![1],
    };
    let rejected = block_on(store.commit(commit(
        &genesis,
        0xe11,
        vec![RowDelta::Command(receipt.clone())],
    )?))?;
    receipt.op = Some(1);
    receipt.record = vec![2];
    let mut next = commit(&rejected, 0xe13, vec![RowDelta::Command(receipt.clone())])?;
    next.next_op = 2;
    refused(
        block_on(store.commit(next.clone())),
        SessionStoreError::Conflict,
    )?;
    next.rows.insert(0, RowDelta::ForgetCommand(id));
    block_on(store.commit(next))?;
    assert_eq!(block_on(store.open(genesis.session))?.commands, [receipt]);
    Ok(())
}

#[test]
fn exceeding_named_state_bounds_rolls_back_the_entire_write() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let mut create = new_session(0xf00, Vec::new())?;
    let put = |index: usize, size| {
        RowDelta::NamedState(NamedStateWrite::Put {
            key: index.to_string(),
            value: vec![7; size],
        })
    };
    create.rows = (0..MAX_NAMED_STATE_KEYS).map(|i| put(i, 1)).collect();
    create.rows.push(put(MAX_NAMED_STATE_KEYS, 1));
    assert!(matches!(
        block_on(store.create(create.clone())),
        Err(SessionStoreError::Capacity(_))
    ));
    refused(
        block_on(store.open(create.session)),
        SessionStoreError::NotFound,
    )?;
    create.rows.pop();
    let genesis = block_on(store.create(create))?;
    let before = block_on(store.open(genesis.session))?;
    assert_eq!(before.named_state.len(), MAX_NAMED_STATE_KEYS);
    for excess in [put(MAX_NAMED_STATE_KEYS, 1), put(1, MAX_ROW_BODY_BYTES + 1)] {
        let request = commit(
            &genesis,
            0xf01,
            vec![
                RowDelta::Context(vec![42]),
                put(0, MAX_ROW_BODY_BYTES),
                excess,
            ],
        )?;
        assert!(matches!(
            block_on(store.commit(request)),
            Err(SessionStoreError::Capacity(_))
        ));
        assert_eq!(block_on(store.open(genesis.session))?, before);
    }
    block_on(store.commit(commit(&genesis, 0xf01, vec![put(0, MAX_ROW_BODY_BYTES)])?))?;
    assert_eq!(
        block_on(store.open(genesis.session))?.named_state[0]
            .1
            .len(),
        MAX_ROW_BODY_BYTES
    );
    Ok(())
}

#[test]
fn shutdown_is_idempotent_and_fences_writes_but_preserves_reads() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let genesis = seeded(&store, 0xf10)?;
    let before = block_on(store.open(genesis.session))?;
    let report = block_on(store.flush())?;
    assert_eq!(block_on(store.shutdown())?, report);
    assert_eq!(block_on(store.shutdown())?, report);
    refused(
        block_on(store.commit(commit(&genesis, 0xf11, vec![])?)),
        SessionStoreError::Shutdown,
    )?;
    refused(
        block_on(store.release(genesis.session, genesis.head)),
        SessionStoreError::Shutdown,
    )?;
    assert_eq!(block_on(store.open(genesis.session))?, before);
    Ok(())
}

#[test]
fn a_gap_or_corrupt_record_is_not_an_empty_feed_page() -> TestResult {
    for sql in [
        "DELETE FROM feed WHERE seq = 2",
        "UPDATE feed SET record = (SELECT record FROM feed WHERE seq = 1) WHERE seq = 2",
        "UPDATE feed SET record = zeroblob(1) WHERE seq = 2",
    ] {
        let dir = tempfile::tempdir()?;
        let store = file_store(dir.path())?;
        let genesis = seeded(&store, 0xf20)?;
        block_on(store.commit(commit(&genesis, 0xf21, vec![])?))?;
        drop(store);
        Connection::open(dir.path().join("runtime.sqlite3"))?.execute_batch(sql)?;
        let store = file_store(dir.path())?;
        assert!(
            matches!(
                block_on(store.read_feed(genesis.session, genesis.seq, NonZeroUsize::MIN)),
                Err(SessionStoreError::Corrupt(_))
            ),
            "{sql}"
        );
    }
    Ok(())
}

/// One commit that opens history epoch `epoch` with a one-segment summary.
fn open_epoch(at: &Committed, id_value: u128, epoch: u64) -> TestResult<Commit> {
    commit(
        at,
        id_value,
        vec![RowDelta::OpenEpoch {
            epoch,
            items: rows(0, vec![segment(id_value, "summary")?]),
        }],
    )
}

fn items_rows(path: &Path) -> TestResult<i64> {
    Ok(Connection::open(path)?.query_row("SELECT count(*) FROM items", [], |r| r.get(0))?)
}

/// A prune whose horizon lies in an earlier epoch keeps that epoch: a
/// checkpoint at seq 2 still reads after compaction opened epoch 1 at seq 5
/// and a prune below seq 2. The checkpoint each compaction pass read from
/// also survives a prune at the tail.
#[test]
fn a_prune_keeps_the_epoch_at_its_horizon_and_compaction_sources() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let genesis = seeded(&store, 0x1100)?;
    let session = genesis.session;
    let second = block_on(store.commit(commit(&genesis, 0x1111, Vec::new())?))?;
    assert_eq!(second.seq.get(), 2);
    let third = block_on(store.commit(commit(&second, 0x1112, Vec::new())?))?;
    let source = block_on(store.commit(commit(&third, 0x1113, Vec::new())?))?;
    let compacted = block_on(store.commit(open_epoch(&source, 0x1114, 1)?))?;
    assert_eq!(compacted.seq.get(), 5);
    let before = read_items(&store, session, Some(second.head.checkpoint))?;
    assert!(before.is_some());
    block_on(store.prune(PruneSession {
        session,
        expected: compacted.head,
        below: second.seq,
    }))?;
    assert_eq!(
        read_items(&store, session, Some(second.head.checkpoint))?,
        before
    );
    block_on(store.prune(PruneSession {
        session,
        expected: compacted.head,
        below: FeedSeq::new(tail(&store, session)?),
    }))?;
    assert_eq!(
        read_items(&store, session, Some(source.head.checkpoint))?,
        before
    );
    Ok(())
}

/// Rows retained beyond the four newest compaction passes are pruned; a
/// prune interrupted after it committed its horizon is finished by the
/// next open.
#[test]
fn an_interrupted_prune_resumes_at_open() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("runtime.sqlite3");
    let store = file_store(dir.path())?;
    let request = new_session(
        0x1200,
        rows(
            0,
            (0..300)
                .map(|n| segment(0x2000 + n, "old"))
                .collect::<TestResult<_>>()?,
        ),
    )?;
    let genesis = block_on(store.create(request))?;
    let session = genesis.session;
    let mut at = genesis;
    for epoch in 1..=5 {
        at = block_on(store.commit(open_epoch(&at, 0x1200 + u128::from(epoch) * 16, epoch)?))?;
    }
    assert_eq!(items_rows(&path)?, 305);
    let raw = Connection::open(&path)?;
    raw.execute_batch(
        "CREATE TRIGGER stop_prune BEFORE DELETE ON items BEGIN SELECT RAISE(ABORT, 'crash'); END;",
    )?;
    assert!(
        block_on(store.prune(PruneSession {
            session,
            expected: at.head,
            below: at.seq,
        }))
        .is_err()
    );
    // The horizon committed; its rows did not go.
    assert!(matches!(
        block_on(store.read_feed(session, at.seq, NonZeroUsize::MIN))?,
        FeedRows::Records { records, .. }
            if matches!(records[0].header().change, FeedChange::Pruned { .. })
    ));
    assert_eq!(items_rows(&path)?, 305);
    raw.execute_batch("DROP TRIGGER stop_prune;")?;
    drop(store);
    let store = file_store(dir.path())?;
    // Epoch 0 (300 parts, two batches) went; epochs 1 to 5 hold the four
    // newest passes' sources.
    assert_eq!(items_rows(&path)?, 5);
    assert_eq!(
        read_items(&store, session, Some(genesis.head.checkpoint))?,
        None
    );
    assert!(read_items(&store, session, None)?.is_some());
    Ok(())
}

/// Delete commits its tombstone first; a crash before its rows went
/// leaves them for the next open to reclaim in bounded batches.
#[test]
fn an_interrupted_delete_is_reclaimed_at_open() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("runtime.sqlite3");
    let store = file_store(dir.path())?;
    let request = new_session(
        0x1300,
        rows(
            0,
            (0..300)
                .map(|n| segment(0x3000 + n, "row"))
                .collect::<TestResult<_>>()?,
        ),
    )?;
    let genesis = block_on(store.create(request))?;
    let session = genesis.session;
    let archived = block_on(store.archive(ArchiveSession::new(session, SessionRevision::INITIAL)))?;
    let raw = Connection::open(&path)?;
    raw.execute_batch(
        "CREATE TRIGGER stop_delete BEFORE DELETE ON items BEGIN SELECT RAISE(ABORT, 'crash'); END;",
    )?;
    let delete = DeleteSession::new(session, archived.session().revision());
    assert!(block_on(store.delete(delete)).is_err());
    refused(block_on(store.open(session)), SessionStoreError::NotFound)?;
    assert_eq!(items_rows(&path)?, 300);
    raw.execute_batch("DROP TRIGGER stop_delete;")?;
    drop(store);
    let store = file_store(dir.path())?;
    assert_eq!(items_rows(&path)?, 0);
    let rows: i64 = raw.query_row(
        "SELECT (SELECT count(*) FROM feed) + (SELECT count(*) FROM named_state)",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(rows, 0);
    block_on(store.delete(delete))?;
    Ok(())
}

/// Each write is held to its admission class inside its transaction:
/// ordinary work stops at the limit minus its eighth, settlement at half
/// the reserve, and a refusal writes nothing. Call bodies count as bytes.
#[test]
fn commits_are_held_to_their_admission_class() -> TestResult {
    let defaults = limits();
    let nonzero = |n: usize| NonZeroUsize::new(n).ok_or("nonzero");
    let store = SqliteRowStore::in_memory(MemoryStoreLimits::new(
        defaults.max_sessions(),
        defaults.max_branches_per_session(),
        nonzero(16)?,
        defaults.max_objects(),
        defaults.max_object_bytes(),
        defaults.max_page_size(),
    ))?;
    let genesis = seeded(&store, 0x1400)?;
    let root = turn(0x1401)?;
    let bytes = block_on(store.usage())?.bounds()[2].used();
    let mut at = block_on(store.commit(commit(
        &genesis,
        0x1410,
        vec![
            admit(root, "c1")?,
            call(
                root,
                CallPhase::Prepared(CallIntent {
                    attempt: id(0x1402)?,
                    call: id(0x1403)?,
                    source_index: Some(0),
                    kind: CallKind::Effect,
                    mutating: true,
                    parent: None,
                }),
            ),
        ],
    )?))?;
    assert_eq!(block_on(store.usage())?.bounds()[2].used(), bytes + 4);
    for n in 0..12 {
        at = block_on(store.commit(commit(&at, 0x1420 + n, Vec::new())?))?;
    }
    assert_eq!(block_on(store.usage())?.bounds()[0].used(), 14);
    let refusal = |admission, current, max| {
        move |result: Result<Committed, SessionStoreError>| match result {
            Err(SessionStoreError::Capacity(capacity))
                if capacity.bound == StoreCapacityBound::Checkpoints
                    && capacity.admission == Some(admission)
                    && (capacity.current, capacity.max, capacity.limit) == (current, max, 16) =>
            {
                Ok(())
            }
            other => Err(format!("expected a {admission} refusal, got {other:?}")),
        }
    };
    refusal(StoreAdmission::Ordinary, 15, 14)(block_on(store.commit(commit(
        &at,
        0x1440,
        Vec::new(),
    )?)))?;
    refusal(StoreAdmission::Ordinary, 15, 14)(block_on(
        store.create(new_session(0x1500, Vec::new())?),
    ))?;
    assert_eq!(block_on(store.usage())?.bounds()[0].used(), 14);
    at = block_on(store.commit(commit(&at, 0x1450, vec![close(root)])?))?;
    let masked = RowDelta::RewriteItems(rows(0, vec![segment(0x1400, "[masked]")?]));
    refusal(StoreAdmission::Settlement, 16, 15)(block_on(store.commit(commit(
        &at,
        0x1460,
        vec![masked],
    )?)))?;
    assert_eq!(block_on(store.usage())?.bounds()[0].used(), 15);
    Ok(())
}

/// A passive checkpoint copies committed frames into the database file.
#[test]
fn passive_checkpoint_moves_the_wal_into_the_database_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = file_store(dir.path())?;
    seeded(&store, 0x1600)?;
    let sessions_in_file = || -> TestResult<i64> {
        let copy = tempfile::tempdir()?;
        let file = copy.path().join("copy.sqlite3");
        std::fs::copy(dir.path().join("runtime.sqlite3"), &file)?;
        let c = Connection::open(file)?;
        let tables: i64 = c.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name = 'sessions'",
            [],
            |r| r.get(0),
        )?;
        if tables == 0 {
            return Ok(0);
        }
        Ok(c.query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))?)
    };
    assert_eq!(sessions_in_file()?, 0);
    block_on(store.flush())?;
    assert_eq!(sessions_in_file()?, 1);
    Ok(())
}

/// Aggregate usage counted from every row, as the store counted it before
/// it kept running totals.
fn recount(path: &Path) -> TestResult<[u64; 3]> {
    let c = Connection::open(path)?;
    let (checkpoints, objects, bytes): (i64, i64, i64) = c.query_row(
        "SELECT (SELECT count(*) FROM feed WHERE checkpoint_id IS NOT NULL),
            (SELECT count(*) FROM items)
              + (SELECT count(*) FROM body_parts WHERE kind IN ('call', 'attempt')),
            (SELECT COALESCE(sum(length(bytes)), 0) FROM items)
              + (SELECT COALESCE(sum(length(body)), 0) FROM tool_calls)
              + (SELECT COALESCE(sum(length(body)), 0) + COALESCE(sum(length(usage)), 0)
                 FROM attempts)
              + (SELECT COALESCE(sum(length(bytes)), 0) FROM body_parts
                 WHERE kind IN ('call', 'attempt'))",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok([
        u64::try_from(checkpoints)?,
        u64::try_from(objects)?,
        u64::try_from(bytes)?,
    ])
}

fn kept(store: &SqliteRowStore) -> TestResult<[u64; 3]> {
    let usage = block_on(store.usage())?;
    Ok(usage
        .bounds()
        .map(plakous_agent::internal::StoreBoundUsage::used))
}

/// The totals each write keeps equal a full recount after every kind of
/// write: commits with large call and attempt bodies, rewrites, epoch
/// openings, forks, prunes, feed trims and deletes, and across a reopen.
#[test]
fn kept_usage_totals_equal_a_full_recount() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("runtime.sqlite3");
    let feed = MemoryFeedLimits::new(6, u64::MAX, NonZeroUsize::MIN.saturating_add(1));
    let store = SqliteRowStore::open(&path, limits().with_feed_limits(feed))?;
    let check = |store: &SqliteRowStore, step: &str| -> TestResult {
        assert_eq!(kept(store)?, recount(&path)?, "after {step}");
        Ok(())
    };
    let genesis = seeded(&store, 0x1700)?;
    let session = genesis.session;
    check(&store, "create")?;
    let root = turn(0x1701)?;
    let round = id::<AttemptId>(0x1702)?;
    let big = vec![7_u8; ITEM_PART_BYTES * 2 + 5];
    let mut first = commit(
        &genesis,
        0x1710,
        vec![
            admit(root, "c1")?,
            RowDelta::Attempt(AttemptPhaseRow {
                attempt: round,
                root,
                phase: AttemptPhase::Prepared {
                    op: 2,
                    purpose: AttemptPurpose::Round,
                    round: Some(0),
                },
                body: Some(big.clone()),
            }),
            RowDelta::AppendItems(rows(1, vec![segment(0x1711, "tool output")?])),
            RowDelta::Call(CallPhaseRow {
                op: 1,
                root,
                phase: CallPhase::Prepared(CallIntent {
                    attempt: round,
                    call: id(0x1703)?,
                    source_index: Some(0),
                    kind: CallKind::Effect,
                    mutating: true,
                    parent: None,
                }),
                body: Some(big.clone()),
            }),
        ],
    )?;
    first.next_op = 3;
    let mut at = block_on(store.commit(first))?;
    check(&store, "bodies")?;
    at = block_on(store.commit(commit(
        &at,
        0x1720,
        vec![
            call(root, CallPhase::Dispatched),
            RowDelta::Attempt(AttemptPhaseRow {
                attempt: round,
                root,
                phase: AttemptPhase::Settled {
                    outcome: AttemptOutcome::Completed,
                    usage: Some(b"usage".to_vec()),
                },
                body: None,
            }),
            RowDelta::RewriteItems(rows(0, vec![segment(0x1700, "[masked]")?])),
        ],
    )?))?;
    check(&store, "rewrite")?;
    at = block_on(store.commit(commit(
        &at,
        0x1730,
        vec![
            call(root, CallPhase::Settled(CallOutcome::Completed)),
            RowDelta::OpenEpoch {
                epoch: 1,
                items: rows(0, vec![segment(0x1731, "summary")?]),
            },
            close(root),
        ],
    )?))?;
    at.head = block_on(store.open(session))?.session.head;
    check(&store, "epoch")?;
    let mut request = commit(&at, 0x1740, Vec::new())?;
    request.head_kind = FeedHeadKind::Quiescent;
    at = block_on(store.commit(request))?;
    let fork = block_on(store.fork(ForkSession {
        source: session,
        expected: at.head,
        target: id(0x1750)?,
        branch: id(0x1751)?,
        genesis: id(0x1752)?,
        created_at: Timestamp::new(1_700_000_100, 0)?,
        binding: None,
        context: None,
        rows: Vec::new(),
        facts: Vec::new(),
    }))?;
    check(&store, "fork")?;
    at.head = block_on(store.open(session))?.session.head;
    for n in 0..6 {
        at = block_on(store.commit(commit(
            &at,
            0x1760 + n,
            vec![RowDelta::RewriteItems(rows(
                0,
                vec![segment(0x1731, &format!("summary {n}"))?],
            ))],
        )?))?;
    }
    block_on(store.prune(PruneSession {
        session,
        expected: at.head,
        below: at.seq,
    }))?;
    check(&store, "prune")?;
    block_on(store.reclaim(StoreReclaimMode::Drain))?;
    check(&store, "feed trim")?;
    let archived =
        block_on(store.archive(ArchiveSession::new(fork.session, SessionRevision::INITIAL)))?;
    block_on(store.delete(DeleteSession::new(
        fork.session,
        archived.session().revision(),
    )))?;
    check(&store, "delete")?;
    drop(store);
    let store = file_store(dir.path())?;
    check(&store, "reopen")?;
    // Nothing is owed, so the next open resumes nothing.
    let owed: (i64, i64) = Connection::open(&path)?.query_row(
        "SELECT deleting, pruning FROM store_meta",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(owed, (0, 0));
    Ok(())
}

/// A masked tool result whose append checkpoint is pruned keeps its
/// original on its owning call while a live placeholder still refers to
/// that call's root.
#[test]
fn a_masked_original_outlives_its_pruned_source_on_its_call() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let genesis = seeded(&store, 0x1500)?;
    let session = genesis.session;
    let root = turn(0x1501)?;
    let round = id::<AttemptId>(0x1502)?;
    let intent = CallIntent {
        attempt: round,
        call: id::<CallId>(0x1503)?,
        source_index: Some(0),
        kind: CallKind::Effect,
        mutating: true,
        parent: None,
    };
    let prepared = AttemptPhase::Prepared {
        op: 2,
        purpose: AttemptPurpose::Round,
        round: Some(0),
    };
    let owned = |segment: HistorySegment| SegmentRow {
        ordinal: 1,
        root: Some(root),
        segment,
    };
    let mut first = commit(
        &genesis,
        0x1510,
        vec![
            admit(root, "c1")?,
            attempt(round, root, prepared),
            RowDelta::AppendItems(vec![owned(segment(0x1511, "tool output")?)]),
            call(root, CallPhase::Prepared(intent)),
        ],
    )?;
    first.next_op = 3;
    let appended = block_on(store.commit(first))?;
    let masked = segment(0x1511, "[masked]")?;
    let masked_at = block_on(store.commit(commit(
        &appended,
        0x1520,
        vec![
            call(root, CallPhase::Dispatched),
            call(root, CallPhase::Settled(CallOutcome::Completed)),
            RowDelta::RewriteItems(vec![owned(masked.clone())]),
        ],
    )?))?;
    let mut at = block_on(store.commit(commit(&masked_at, 0x1530, vec![close(root)])?))?;
    // Five newer compaction passes each carry the placeholder forward.
    for epoch in 1..=5_u64 {
        let id_value = 0x1540 + u128::from(epoch) * 16;
        let mut items = rows(0, vec![segment(id_value, "summary")?]);
        items.push(owned(masked.clone()));
        at = block_on(store.commit(commit(
            &at,
            id_value,
            vec![RowDelta::OpenEpoch { epoch, items }],
        )?))?;
    }
    let settled = call_phases(&store, &at, 1)?;
    assert_eq!(settled, [1, 4, 5]);
    block_on(store.prune(PruneSession {
        session,
        expected: at.head,
        below: at.seq,
    }))?;
    assert_eq!(
        read_items(&store, session, Some(appended.head.checkpoint))?,
        None
    );
    let RowsAt::Call(calls) = block_on(store.rows_at(RowsRead {
        session,
        at: at.head.checkpoint,
        target: RowTarget::Call(1),
    }))?
    else {
        return Err("call read answered another shape".into());
    };
    let phases: Vec<u8> = calls.iter().map(|row| row.phase.number()).collect();
    assert_eq!(phases, settled);
    assert!(
        calls
            .iter()
            .all(|row| row.body.as_deref() == Some(b"body".as_slice()))
    );
    Ok(())
}
