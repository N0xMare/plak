//! Epoch-42 row store conformance, run against the native store.

use std::error::Error;
use std::num::NonZeroUsize;
use std::path::Path;
use std::str::FromStr;

use futures::executor::block_on;
use plakous::sessions::test_support::{MemoryFeedLimits, MemoryStoreLimits, SqliteRowStore};
use plakous_agent::internal::rows::{
    AttemptPhase, AttemptPhaseRow, AttemptPurpose, CallIntent, CallKind, CallOutcome, CallPhase,
    CallPhaseRow, Commit, Committed, FeedRows, ForkSession, ITEM_PART_BYTES, ItemsRead,
    NamedStateWrite, NewSession, ProviderStateRow, ProviderStateWrite, PruneSession, RootId,
    RowDelta, RowStore, RowTarget, RowsAt, RowsRead, SegmentRow,
};
use plakous_agent::internal::{
    ArchiveSession, CommandId, DeleteSession, FeedChange, FeedFact, FeedHeadKind, FeedSeq,
    LineOrigin, RuntimeDurability, SessionQuery, SessionRevision, SessionStoreError,
    StoreCapacityBound, StoreInvalidReason, StoreReclaimMode,
};
use plakous_model::{
    Actor, AttemptId, CallId, CheckpointId, ContentBlock, ConversationItem, EntryId,
    HistorySegment, HistorySegmentKind, Provenance, SessionId, TextBlock, Timestamp, TurnId,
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
fn schema_is_eleven_strict_tables_six_indexes_and_no_triggers() -> TestResult {
    let dir = tempfile::tempdir()?;
    drop(file_store(dir.path())?);
    let c = Connection::open(dir.path().join("runtime.sqlite3"))?;
    let count = |kind: &str| -> rusqlite::Result<i64> {
        c.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = ?1 AND name NOT LIKE 'sqlite_%'",
            [kind],
            |row| row.get(0),
        )
    };
    assert_eq!(count("table")?, 11);
    assert_eq!(count("index")?, 6);
    assert_eq!(count("trigger")?, 0);
    let strict: i64 = c.query_row(
        "SELECT count(*) FROM pragma_table_list WHERE schema = 'main' AND strict = 1
            AND name NOT LIKE 'sqlite_%'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(strict, 11);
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
    // The same id with another expected head is still the first receipt:
    // the id is the idempotence key.
    let mut moved = commit(&first, 0x110, Vec::new())?;
    moved.expected = first.head;
    assert_eq!(block_on(store.commit(moved))?, first);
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
fn a_session_whose_line_moved_on_is_not_line_head() -> TestResult {
    let store = SqliteRowStore::in_memory(limits())?;
    let source = seeded(&store, 0x400)?;
    let target = block_on(store.fork(ForkSession {
        source: source.session,
        expected: source.head,
        target: id(0x410)?,
        branch: id(0x411)?,
        genesis: id(0x412)?,
        created_at: Timestamp::new(1_700_000_001, 0)?,
        continue_line: true,
        facts: Vec::new(),
    }))?;
    let opened = block_on(store.open(target.session))?;
    let origin = block_on(store.open(source.session))?;
    assert_eq!(opened.session.line, origin.session.line);
    assert_eq!(opened.session.line_generation, 2);
    // The source's head moved by the Branched record; commit at it.
    let at = Committed {
        head: origin.session.head,
        ..source
    };
    refused(
        block_on(store.commit(commit(&at, 0x420, Vec::new())?)),
        SessionStoreError::NotLineHead,
    )?;
    block_on(store.commit(commit(&target, 0x430, Vec::new())?))?;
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
        assert_eq!(read_items(&store, session, None)?, Some(compacted.clone()));
        Ok(())
    };
    check(false)?;
    assert_eq!(call_phases(&store, &appended, 1)?, [1]);
    assert_eq!(call_phases(&store, &masked_at, 1)?, [1, 4]);
    assert_eq!(call_phases(&store, &compacted_at, 1)?, [1, 4, 5]);
    assert!(!has_terminal(&store, &compacted_at, root)?);
    assert!(has_terminal(&store, &closed_at, root)?);
    assert_eq!(block_on(store.open(session))?.history.len(), 2);

    let later = block_on(store.commit(commit(&closed_at, 0x650, Vec::new())?))?;
    let pruned = block_on(store.prune(PruneSession {
        session,
        expected: later.head,
        below: later.seq,
    }))?;
    // Epoch 0 held the seed at revisions 0 and 1 and the tool segment.
    assert_eq!(pruned.items, 3);
    assert_eq!((pruned.calls, pruned.attempts), (3, 1));
    check(true)?;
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
        continue_line: false,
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
    assert!(matches!(
        records[0].header().change,
        FeedChange::Branched { new_head: false, target, .. } if target == genesis_id
    ));
    // Named state was copied: a commit on the target that removes it works.
    block_on(store.commit(commit(
        &target,
        0xa30,
        vec![RowDelta::NamedState(NamedStateWrite::Remove {
            key: "todo".into(),
        })],
    )?))?;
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
            continue_line: false,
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
