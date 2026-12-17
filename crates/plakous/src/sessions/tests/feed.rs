//! The change feed through the facade (spec 01 §5.11): pages and cursors,
//! the tail subscription, the bounded content reads at a record's checkpoint,
//! and the feed sequences that acknowledgements, results, events and
//! workflow outcomes name.

mod counts;

use super::portable_history::{account_reference, carried_segments};
use super::*;
use crate::sessions::SessionTranscriptPart;
use crate::sessions::feed::{
    FeedCall, FeedCallOutcome, FeedCallRequest, FeedCallTarget, FeedChange, FeedCursor, FeedFact,
    FeedItemsOutcome, FeedItemsRequest, FeedPage, FeedPageRequest, FeedRecord, FeedSeq,
    FeedTerminalOutcome, FeedTerminalRequest,
};
use plakous_model::ContentBlock;
use std::num::NonZeroUsize;
use std::time::Duration;

async fn read_all(sessions: &AgentSessions, session: SessionId) -> TestResult<Vec<FeedRecord>> {
    let mut cursor = FeedCursor::start(session);
    let mut all = Vec::new();
    loop {
        let FeedPage::Records { records, .. } =
            sessions.feed_page(FeedPageRequest::after(cursor)).await?
        else {
            return Err("a fresh feed is never behind retention".into());
        };
        if records.is_empty() {
            return Ok(all);
        }
        cursor = records.iter().fold(cursor, FeedCursor::advanced_past);
        all.extend(records);
    }
}

fn record_at(records: &[FeedRecord], seq: FeedSeq) -> TestResult<&FeedRecord> {
    records
        .iter()
        .find(|record| record.header().seq == seq)
        .ok_or_else(|| format!("no feed record {}", seq.get()).into())
}

fn checkpoint_of(record: &FeedRecord) -> TestResult<CheckpointId> {
    match record.header().change {
        FeedChange::Created { genesis, .. } => Ok(genesis),
        FeedChange::Advanced { checkpoint, .. } => Ok(checkpoint),
        FeedChange::Branched { target, .. } => Ok(target),
        _ => Err("the record names no published checkpoint".into()),
    }
}

fn accepted(record: &FeedRecord, command: &CommandId) -> bool {
    record.facts().iter().any(|fact| {
        matches!(fact, FeedFact::CommandAccepted { command_id, .. } if command_id == command)
    })
}

async fn completed_session(
    sessions: &AgentSessions,
    workspace: &Arc<WorkspacePolicy>,
    name: &str,
) -> TestResult<SessionLocator> {
    let binding =
        completing_runtime_binding_for(Arc::clone(workspace), descriptor()?, b"account-alpha")?;
    completed_with(sessions, binding, name).await
}

/// A released session that ran one completed turn under `binding`.
async fn completed_with(
    sessions: &AgentSessions,
    binding: SessionRuntimeBinding,
    name: &str,
) -> TestResult<SessionLocator> {
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new(format!("create:{name}"))?,
            binding,
        ))
        .await?;
    let result = session.agent().prompt("one turn").await?.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    Ok(session.release().await?)
}

#[tokio::test]
async fn subscribe_feed_wakes_after_each_acknowledged_mutation() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:feed-subscribe")?,
            completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"account-alpha",
            )?,
        ))
        .await?;
    let id = session.locator().session_id();
    let mut subscription = sessions.subscribe_feed(id).await?;
    let created = subscription.seen();
    assert!(created >= FeedSeq::new(1));

    let result = session.agent().prompt("wake").await?.result().await?;
    let changed = tokio::time::timeout(Duration::from_secs(10), subscription.changed()).await??;
    let terminal = result
        .feed_seq()
        .ok_or("a committed terminal names its record")?;
    assert!(changed > created);
    assert!(changed <= terminal);

    let released = session.release().await?;
    let changed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let tail = subscription.changed().await?;
            let records = read_all(&sessions, id).await?;
            if records.iter().any(|record| {
                matches!(
                    record.header().change,
                    FeedChange::LeaseReleased { head, .. } if head == released.checkpoint_id()
                ) && record.header().seq == tail
            }) {
                return TestResult::Ok(tail);
            }
        }
    })
    .await??;
    assert_eq!(subscription.seen(), changed);

    let unknown = SessionId::try_from(Uuid::from_u128(0xfeed))?;
    assert_eq!(
        sessions
            .subscribe_feed(unknown)
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::NotFound)
    );
    Ok(())
}

#[tokio::test]
async fn acks_results_and_events_name_the_records_that_made_them_durable() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:feed-seq")?,
            blocked_runtime_binding(
                workspace,
                descriptor()?,
                b"account-alpha",
                LocalDurabilityDisposition::Ephemeral,
            )?,
        ))
        .await?;
    let locator = session.locator();
    assert_eq!(sessions.head_running_turn(locator).await?, None);
    let root = CommandId::new("root:feed-seq")?;
    let submission = session.agent().start(root.clone(), "hold active").await?;
    let root_seq = submission
        .acknowledgement()
        .feed_seq()
        .ok_or("an accepted root names its admission record")?;
    let mut turn = submission.into_turn().ok_or("root turn")?;
    let turn_id = turn.id();
    let mut events = turn.take_events()?;
    loop {
        if matches!(
            events.recv().await?.kind(),
            plakous_agent::AgentEventKind::ModelDispatchStarted
        ) {
            break;
        }
    }
    // The head is stable once the blocked model has been dispatched.
    assert_eq!(
        sessions.head_running_turn(session.locator()).await?,
        Some(turn_id)
    );
    let steer = CommandId::new("steer:feed-seq")?;
    let steer_ack = turn
        .control()
        .steer_with_id(steer.clone(), "recorded steering")
        .await?;
    let steer_seq = steer_ack
        .feed_seq()
        .ok_or("an accepted steer names its record")?;
    turn.control().cancel().await?;
    let terminal_event = loop {
        let event = events.recv().await?;
        if matches!(
            event.kind(),
            plakous_agent::AgentEventKind::TurnCompleted { .. }
                | plakous_agent::AgentEventKind::TurnFailed { .. }
        ) {
            break event;
        }
    };
    let result = turn.result().await?;
    let terminal_seq = result
        .feed_seq()
        .ok_or("a committed terminal names its record")?;
    assert_eq!(terminal_event.feed_seq(), Some(terminal_seq));
    let duplicate = session.agent().start(root.clone(), "hold active").await?;
    assert_eq!(duplicate.acknowledgement().feed_seq(), Some(root_seq));

    let records = read_all(&sessions, locator.session_id()).await?;
    assert!(accepted(record_at(&records, root_seq)?, &root));
    assert!(accepted(record_at(&records, steer_seq)?, &steer));
    let terminal = record_at(&records, terminal_seq)?;
    assert!(terminal.facts().iter().any(|fact| matches!(
        fact,
        FeedFact::TurnTerminal { turn_id: terminal_turn, command_id, .. }
            if *terminal_turn == turn_id && *command_id == root
    )));

    let read = sessions
        .feed_terminal(FeedTerminalRequest {
            session: locator.session_id(),
            branch: locator.branch_id(),
            checkpoint: checkpoint_of(terminal)?,
            turn_id,
        })
        .await?;
    let FeedTerminalOutcome::Terminal(read) = read else {
        return Err("the terminal's own checkpoint holds its record".into());
    };
    assert_eq!(read.checkpoint(), checkpoint_of(terminal)?);
    assert_eq!(read.result().turn_id(), turn_id);
    assert!(matches!(
        read.result().outcome(),
        TurnResultOutcome::Cancelled(_)
    ));
    let genesis = checkpoint_of(&records[0])?;
    assert_eq!(
        sessions
            .feed_terminal(FeedTerminalRequest {
                session: locator.session_id(),
                branch: locator.branch_id(),
                checkpoint: genesis,
                turn_id,
            })
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::InvalidInput),
        "an exact checkpoint without the terminal is not a guess"
    );
    session.release().await?;
    Ok(())
}

#[tokio::test]
async fn recompiling_fork_publication_is_read_from_the_feed_without_a_runtime() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let instructed = |instructions: &str| {
        instructed_runtime_binding_for(
            Arc::clone(&workspace),
            descriptor()?,
            b"account-alpha",
            instructions,
        )
    };
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:fork-feed-source")?,
            instructed("original instructions")?,
        ))
        .await?;
    let result = session.agent().prompt("work").await?.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let source = session.release().await?;
    let before = store.usage().await?;
    assert!(
        read_all(&sessions, source.session_id())
            .await?
            .iter()
            .all(|record| !matches!(record.header().change, FeedChange::Branched { .. }))
    );
    assert_eq!(store.usage().await?, before);

    for (operation, instructions) in [
        ("fork:feed-unchanged", "original instructions"),
        ("fork:feed-edited", "edited instructions"),
    ] {
        let outcome = sessions
            .fork(ForkSessionRequest::recompiling(
                SessionOperationId::new(operation)?,
                source,
                instructed(instructions)?,
            ))
            .await?;
        let ForkSessionOutcome::Forked { target, .. } = &outcome else {
            return Err("the fork did not publish".into());
        };
        let before = store.usage().await?;
        let records = read_all(&sessions, source.session_id()).await?;
        let record = record_at(&records, outcome.feed_seq().ok_or("fork feed sequence")?)?;
        assert!(matches!(
            record.header().change,
            FeedChange::Branched { target: published, transition: kind, .. }
                if published == target.checkpoint_id() && kind == crate::sessions::feed::FeedBranchTransition::Fork
        ));
        assert_eq!(record.header().branch_id, source.branch_id());
        assert_ne!(target.session_id(), source.session_id());
        let fork = read_all(&sessions, target.session_id()).await?;
        assert!(
            matches!(fork[0].header().change, FeedChange::Created { genesis, .. } if genesis == target.checkpoint_id())
        );
        assert_eq!(
            store.usage().await?,
            before,
            "feed inspection writes nothing"
        );
    }
    Ok(())
}

#[tokio::test]
async fn feed_items_retain_exact_entry_identity_and_never_guess() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let released = completed_session(&sessions, &workspace, "feed-items").await?;
    let records = read_all(&sessions, released.session_id()).await?;
    let (record, first_ordinal, count, first_entry, last_entry) = records
        .iter()
        .find_map(|record| {
            record.facts().iter().find_map(|fact| match fact {
                FeedFact::HistoryAppended {
                    first_ordinal,
                    count,
                    first_entry,
                    last_entry,
                    ..
                } => Some((record, *first_ordinal, *count, *first_entry, *last_entry)),
                _ => None,
            })
        })
        .ok_or("the turn appended history")?;
    let request = FeedItemsRequest {
        session: released.session_id(),
        branch: released.branch_id(),
        checkpoint: checkpoint_of(record)?,
        first_ordinal,
        count,
        first_entry: Some(first_entry),
        last_entry: Some(last_entry),
    };
    let FeedItemsOutcome::Items { checkpoint, items } = sessions.feed_items(request).await? else {
        return Err("the record's own checkpoint holds its items".into());
    };
    assert_eq!(checkpoint, request.checkpoint);
    assert_eq!(u64::try_from(items.len())?, count);
    assert!(
        items[0]
            .parts()
            .iter()
            .any(|part| matches!(part, SessionTranscriptPart::Text(text) if text == "one turn"))
    );
    // A chunk of a split range names neither entry and is checked by its
    // ordinals against the record's own checkpoint.
    let anonymous = FeedItemsRequest {
        first_entry: None,
        last_entry: None,
        ..request
    };
    let FeedItemsOutcome::Items {
        items: anonymous_items,
        ..
    } = sessions.feed_items(anonymous).await?
    else {
        return Err("the record's own checkpoint holds an anonymous chunk".into());
    };
    assert_eq!(anonymous_items, items);
    let shifted = FeedItemsRequest {
        first_ordinal: first_ordinal + 1,
        ..request
    };
    assert_eq!(
        sessions
            .feed_items(shifted)
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::InvalidInput)
    );

    let PruneHistoryOutcome::Pruned(_) = sessions.prune_history(released).await? else {
        return Err("a quiescent head prunes".into());
    };
    let FeedItemsOutcome::Items {
        checkpoint: retained_checkpoint,
        items: retained,
    } = sessions.feed_items(request).await?
    else {
        return Err("the head still holds the appended items".into());
    };
    assert_eq!(retained_checkpoint, request.checkpoint);
    assert_eq!(retained, items);
    assert!(
        matches!(sessions.feed_items(anonymous).await?, FeedItemsOutcome::Items { items: after, .. } if after == items)
    );
    let removed = FeedItemsRequest {
        first_entry: Some(EntryId::try_from(Uuid::from_u128(0xdead))?),
        ..request
    };
    assert_eq!(
        sessions
            .feed_items(removed)
            .await
            .expect_err("false entry identity")
            .kind(),
        AgentSessionsErrorKind::InvalidInput
    );
    Ok(())
}

#[tokio::test]
async fn feed_call_returns_a_carried_call_and_its_result_whole() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let account = b"carry-account";
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(
            CreateSessionRequest::new(
                SessionOperationId::new("create:feed-call")?,
                completing_runtime_binding_for(workspace, descriptor()?, account)?,
            )
            .with_history(PortableSessionHistory::new(
                carried_segments()?,
                account_reference(account)?,
                ModelId::new("test.model")?,
            )),
        )
        .await?;
    let genesis = session.locator();
    let call_id = CallId::try_from(Uuid::from_u128(0xca11))?;
    let request = FeedCallRequest {
        session: genesis.session_id(),
        branch: genesis.branch_id(),
        checkpoint: genesis.checkpoint_id(),
        call: FeedCallTarget::Call(call_id),
    };
    let FeedCallOutcome::Call { checkpoint, call } = sessions.feed_call(request).await? else {
        return Err("the genesis holds the carried call".into());
    };
    assert_eq!(checkpoint, genesis.checkpoint_id());
    let FeedCall::Tool { call, result } = call else {
        return Err("a history call".into());
    };
    assert_eq!(call.call_id(), call_id);
    let expected = carried_segments()?
        .iter()
        .flat_map(|segment| segment.items().to_vec())
        .flat_map(|item| item.blocks().to_vec())
        .find_map(|block| match block {
            ContentBlock::ToolResult(result) if result.call_id() == call_id => Some(result),
            _ => None,
        })
        .ok_or("carried result")?;
    assert_eq!(result.as_deref(), Some(&expected), "the result is whole");

    let unknown = FeedCallRequest {
        call: FeedCallTarget::Call(CallId::try_from(Uuid::from_u128(0xdead))?),
        ..request
    };
    assert_eq!(
        sessions
            .feed_call(unknown)
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::InvalidInput)
    );
    assert_eq!(
        sessions
            .feed_call(FeedCallRequest {
                call: FeedCallTarget::Operation(u64::MAX),
                ..request
            })
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::InvalidInput)
    );
    session.release().await?;
    Ok(())
}

async fn sqlite_completed_session(
    sessions: &AgentSessions,
    workspace: &Arc<WorkspacePolicy>,
    name: &str,
) -> TestResult<SessionLocator> {
    let binding = durable_completing_runtime_binding_for(
        Arc::clone(workspace),
        descriptor()?,
        b"account-alpha",
    )?;
    completed_with(sessions, binding, name).await
}

#[tokio::test]
async fn pruned_terminal_lookup_does_not_compare_an_older_turn_with_later_history() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let database = directory.path().join("terminal-lookup.sqlite3");
    let store = Arc::new(SqliteRowStore::open(
        &database,
        MemoryStoreLimits::default(),
    )?);
    let sessions = AgentSessions::new(SessionBackend::from_store(
        store.clone(),
        RuntimeDurability::Required,
    ))?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:older-terminal")?,
            durable_completing_runtime_binding_for(workspace, descriptor()?, b"account-alpha")?,
        ))
        .await?;
    let first = session.agent().prompt("first turn").await?.result().await?;
    let records = read_all(&sessions, session.locator().session_id()).await?;
    let admitted = records
        .iter()
        .find(|record| {
            record.facts().iter().any(|fact| matches!(
        fact, FeedFact::CommandAccepted { turn_id: Some(turn), .. } if *turn == first.turn_id()
    ))
        })
        .ok_or("first turn admission")?;
    let request = FeedTerminalRequest {
        session: session.locator().session_id(),
        branch: session.locator().branch_id(),
        checkpoint: checkpoint_of(admitted)?,
        turn_id: first.turn_id(),
    };
    session
        .agent()
        .prompt("second turn changes history")
        .await?
        .result()
        .await?;
    let head = session.release().await?;
    sessions.prune_history(head).await?;
    // The terminal's own retained checkpoint still authenticates the first history.
    let exact = sessions
        .feed_terminal(FeedTerminalRequest {
            checkpoint: first.checkpoint_id(),
            ..request
        })
        .await?;
    let FeedTerminalOutcome::Terminal(read) = exact else {
        return Err("the first terminal is still retained".into());
    };
    assert_eq!(read.result().turn_id(), first.turn_id());
    assert_eq!(read.result().conversation(), first.conversation());
    let mut outcomes = sessions.feed_terminals(vec![request, request]).await;
    outcomes.push(sessions.feed_terminal(request).await);
    for outcome in outcomes {
        assert_eq!(
            outcome
                .expect_err("admission does not publish the terminal")
                .kind(),
            AgentSessionsErrorKind::InvalidInput
        );
    }
    Ok(())
}

#[cfg(feature = "test-support")]
fn sqlite_sessions_with_feed_limits(
    path: &Path,
    feed: store::MemoryFeedLimits,
) -> TestResult<AgentSessions> {
    let store = SqliteRowStore::open(path, MemoryStoreLimits::default().with_feed_limits(feed))?;
    Ok(AgentSessions::new(SessionBackend::from_store(
        Arc::new(store),
        RuntimeDurability::Required,
    ))?)
}

async fn inspected_records(
    sessions: &AgentSessions,
    request: FeedPageRequest,
) -> TestResult<Vec<FeedRecord>> {
    match sessions.feed_page(request).await? {
        FeedPage::Records { records, .. } => Ok(records),
        FeedPage::BehindRetention { .. } => Err("the inspected cursor fell behind".into()),
    }
}

#[tokio::test]
async fn sqlite_feed_pages_do_not_interrupt_attached_sessions() -> TestResult {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("feed.sqlite3");
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = sqlite_test_sessions(&database)?;
    let released = sqlite_completed_session(&sessions, &workspace, "inspect-pages").await?;
    let session = released.session_id();
    let records = read_all(&sessions, session).await?;
    let tail = FeedSeq::new(u64::try_from(records.len())?);
    assert!(tail.get() >= 3, "create, a turn and a release");

    let CreateSessionOutcome::Created { session: held, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:inspect-held")?,
            durable_completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"account-alpha",
            )?,
        ))
        .await?;
    let held_id = held.locator().session_id();

    let two = FeedPageRequest {
        cursor: FeedCursor::start(session),
        max_records: NonZeroUsize::new(2).ok_or("two")?,
    };
    let FeedPage::Records {
        records: first,
        retained_from,
        tail: observed,
    } = sessions.feed_page(two).await?
    else {
        return Err("records".into());
    };
    assert_eq!(first, records[..2]);
    assert_eq!(retained_from, FeedSeq::new(1));
    assert_eq!(observed, tail);
    let cursor = first
        .iter()
        .fold(FeedCursor::start(session), FeedCursor::advanced_past);
    assert_eq!(cursor.applied(), FeedSeq::new(2));
    assert_eq!(
        inspected_records(&sessions, FeedPageRequest::after(cursor)).await?,
        records[2..]
    );
    assert!(
        inspected_records(
            &sessions,
            FeedPageRequest::after(FeedCursor::new(session, tail))
        )
        .await?
        .is_empty(),
        "a cursor at the tail reads an empty page"
    );

    let held_records = inspected_records(
        &sessions,
        FeedPageRequest::after(FeedCursor::start(held_id)),
    )
    .await?;
    assert!(matches!(
        held_records.first().map(|record| &record.header().change),
        Some(FeedChange::Created { .. })
    ));

    let oversized = FeedPageRequest {
        cursor: FeedCursor::start(session),
        max_records: NonZeroUsize::new(257).ok_or("257")?,
    };
    assert_eq!(
        sessions
            .feed_page(oversized)
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::InvalidInput)
    );
    let unknown = SessionId::try_from(Uuid::from_u128(0xfeed))?;
    assert_eq!(
        sessions
            .feed_page(FeedPageRequest::after(FeedCursor::start(unknown)))
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::NotFound)
    );

    let result = held
        .agent()
        .prompt("after inspection")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    held.release().await?;
    assert_eq!(read_all(&sessions, session).await?, records);
    Ok(())
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn sqlite_feed_answers_behind_retention_below_the_window() -> TestResult {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("feed.sqlite3");
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = sqlite_sessions_with_feed_limits(
        &database,
        store::MemoryFeedLimits::new(2, u64::MAX, NonZeroUsize::MIN),
    )?;
    let released = sqlite_completed_session(&sessions, &workspace, "inspect-behind").await?;
    let session = released.session_id();

    let start = FeedPageRequest::after(FeedCursor::start(session));
    sessions.reclaim().await?;
    let inspected = sessions.feed_page(start).await?;
    let FeedPage::BehindRetention {
        retained_from,
        tail,
        heads,
    } = inspected
    else {
        return Err("a trimmed cursor read records".into());
    };
    assert!(retained_from.get() > 1);
    assert_eq!(heads, [released]);

    let resumed = FeedCursor::new(session, FeedSeq::new(retained_from.get() - 1));
    let retained = inspected_records(&sessions, FeedPageRequest::after(resumed)).await?;
    assert_eq!(
        retained
            .iter()
            .map(|record| record.header().seq)
            .collect::<Vec<_>>(),
        (retained_from.get()..=tail.get())
            .map(FeedSeq::new)
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_feed_content_reads_validate_ranges_and_identity() -> TestResult {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("feed.sqlite3");
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let sessions = sqlite_test_sessions(&database)?;
    let released = sqlite_completed_session(&sessions, &workspace, "inspect-content").await?;
    let records = read_all(&sessions, released.session_id()).await?;

    let (record, first_ordinal, count, first_entry, last_entry) = records
        .iter()
        .find_map(|record| {
            record.facts().iter().find_map(|fact| match fact {
                FeedFact::HistoryAppended {
                    first_ordinal,
                    count,
                    first_entry,
                    last_entry,
                    ..
                } => Some((record, *first_ordinal, *count, *first_entry, *last_entry)),
                _ => None,
            })
        })
        .ok_or("the turn appended history")?;
    let items = FeedItemsRequest {
        session: released.session_id(),
        branch: released.branch_id(),
        checkpoint: checkpoint_of(record)?,
        first_ordinal,
        count,
        first_entry: Some(first_entry),
        last_entry: Some(last_entry),
    };
    let inspected = sessions.feed_items(items).await?;
    let FeedItemsOutcome::Items { checkpoint, .. } = &inspected else {
        return Err("the record's own checkpoint holds its items".into());
    };
    assert_eq!(*checkpoint, items.checkpoint);
    let shifted = FeedItemsRequest {
        first_ordinal: first_ordinal + 1,
        ..items
    };
    assert_eq!(
        sessions
            .feed_items(shifted)
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::InvalidInput)
    );
    let unknown = FeedItemsRequest {
        session: SessionId::try_from(Uuid::from_u128(0xfeed))?,
        ..items
    };
    assert_eq!(
        sessions
            .feed_items(unknown)
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::NotFound)
    );

    let (terminal_record, turn_id) = records
        .iter()
        .find_map(|record| {
            record.facts().iter().find_map(|fact| match fact {
                FeedFact::TurnTerminal { turn_id, .. } => Some((record, *turn_id)),
                _ => None,
            })
        })
        .ok_or("the turn committed its terminal")?;
    let terminal = FeedTerminalRequest {
        session: released.session_id(),
        branch: released.branch_id(),
        checkpoint: checkpoint_of(terminal_record)?,
        turn_id,
    };
    let FeedTerminalOutcome::Terminal(read) = sessions.feed_terminal(terminal).await? else {
        return Err("the terminal's own checkpoint holds its record".into());
    };
    assert_eq!(read.checkpoint(), terminal.checkpoint);
    assert_eq!(read.result().turn_id(), turn_id);
    assert!(matches!(
        read.result().outcome(),
        TurnResultOutcome::Completed(_)
    ));
    assert!(read.abandoned_turn().is_none());
    assert_eq!(
        sessions
            .feed_terminal(FeedTerminalRequest {
                checkpoint: checkpoint_of(&records[0])?,
                ..terminal
            })
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::InvalidInput),
        "an exact checkpoint without the terminal is not a guess"
    );

    let PruneHistoryOutcome::Pruned(_) = sessions.prune_history(released).await? else {
        return Err("a quiescent head prunes".into());
    };
    assert_eq!(sessions.feed_items(items).await?, inspected);

    let account = b"carry-account";
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(
            CreateSessionRequest::new(
                SessionOperationId::new("create:inspect-call")?,
                durable_completing_runtime_binding_for(
                    Arc::clone(&workspace),
                    descriptor()?,
                    account,
                )?,
            )
            .with_history(PortableSessionHistory::new(
                carried_segments()?,
                account_reference(account)?,
                ModelId::new("test.model")?,
            )),
        )
        .await?;
    let genesis = session.locator();
    let call = FeedCallRequest {
        session: genesis.session_id(),
        branch: genesis.branch_id(),
        checkpoint: genesis.checkpoint_id(),
        call: FeedCallTarget::Call(CallId::try_from(Uuid::from_u128(0xca11))?),
    };
    let inspected = sessions.feed_call(call).await?;
    assert!(matches!(
        inspected,
        FeedCallOutcome::Call {
            checkpoint,
            call: FeedCall::Tool { result: Some(_), .. },
        } if checkpoint == genesis.checkpoint_id()
    ));
    assert_eq!(
        sessions
            .feed_call(FeedCallRequest {
                call: FeedCallTarget::Call(CallId::try_from(Uuid::from_u128(0xdead))?),
                ..call
            })
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::InvalidInput)
    );
    session.release().await?;
    Ok(())
}

#[tokio::test]
async fn abandonment_terminal_report_survives_pruning() -> TestResult {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("working-inspect.sqlite3");
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Probe::new(
        Arc::new(SqliteRowStore::open(
            &database,
            MemoryStoreLimits::default(),
        )?),
        Cut::Prepared,
    );
    let sessions = sessions_over(&store, RuntimeDurability::Required)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("inspect:working:create")?,
            durable_completing_runtime_binding_for(
                Arc::clone(&workspace),
                descriptor()?,
                b"working-inspect-account",
            )?,
        ))
        .await?;
    let (head, turn_id) = interrupt_prompt(session, &store).await?;
    assert_eq!(sessions.head_running_turn(head).await?, Some(turn_id));
    let status = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("context:recorded-abandonment")?,
            head,
            ContextQuery::Current,
        ))
        .await?;
    let SessionContextStatusKind::RecoveryRequired(report) = status.kind() else {
        return Err("detached working head must report recovery required".into());
    };
    assert_eq!(
        Some(report.clone()),
        sessions.load_exact(head, "test").await?.recovery_report()
    );
    let OpenSessionOutcome::Opened {
        session: reopened, ..
    } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:recorded-abandonment")?,
            head,
            durable_completing_runtime_binding_for(
                workspace,
                descriptor()?,
                b"working-inspect-account",
            )?,
        ))
        .await?
    else {
        return Err("unfinished root did not reopen".into());
    };
    let expected = reopened
        .agent()
        .abandoned_turn()
        .cloned()
        .ok_or("open report")?;
    let terminal = reopened.locator();
    let request = FeedTerminalRequest {
        session: terminal.session_id(),
        branch: terminal.branch_id(),
        checkpoint: terminal.checkpoint_id(),
        turn_id,
    };
    let assert_report = |outcome: FeedTerminalOutcome| -> TestResult {
        let FeedTerminalOutcome::Terminal(read) = outcome else {
            return Err("terminal not retained".into());
        };
        assert_eq!(read.abandoned_turn(), Some(&expected));
        assert_eq!(read.result().usage().model_operations(), 0);
        Ok(())
    };
    assert_report(sessions.feed_terminal(request).await?)?;
    let advanced = reopened
        .agent()
        .prompt("advance pruning horizon")
        .await?
        .result()
        .await?;
    assert!(!matches!(
        advanced.outcome(),
        TurnResultOutcome::RecoveryRequired(_)
    ));
    let released = reopened.release().await?;
    sessions.prune_history(released).await?;
    assert_report(sessions.feed_terminal(request).await?)?;
    Ok(())
}

fn blocked_runtime_binding(
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    account: &[u8],
    local_durability: LocalDurabilityDisposition,
) -> TestResult<SessionRuntimeBinding> {
    let authority = scripted_authority(&descriptor, account)?;
    let scenario = plakous_test_support::ModelScenario::new(
        plakous_test_support::ExpectedRequest::Any,
        plakous_test_support::ScenarioStart::AwaitCancellation,
        Vec::new(),
    );
    let model = Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), [scenario])
            .with_runtime_authority(authority.clone())
            .with_context_observation(crate::test_model::context_observation()?),
    );
    let registry = ToolRegistryBuilder::default().freeze();
    let configured = crate::test_model::configured_model(
        model,
        descriptor,
        authority,
        registry.definitions().iter().cloned(),
        local_durability,
        OutputBoundDisposition::Enforced(
            NonZeroU32::new(128).ok_or("nonzero session output bound")?,
        ),
    )?;
    Ok(SessionRuntimeBinding::new(session_builder(
        configured, registry, workspace,
    )?))
}
