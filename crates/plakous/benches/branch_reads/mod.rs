use std::time::Instant;

use plakous_agent::internal::rows::{ForkSession, ItemsRead, RowStore};
use plakous_agent::internal::{ArchiveSession, RuntimeDurability, SessionRevision};
use plakous_model::Timestamp;
use serde_json::json;

use super::{BenchResult, Database, SCHEMA, elapsed_ns, id, new_session, segment, turn_commit};

const SESSIONS: usize = 84;
const PEERS: usize = 40;
const ARCHIVED: usize = 28;

pub(super) async fn run() -> BenchResult<()> {
    let db = Database::new()?;
    let store = db.open()?;
    let mut sessions = Vec::new();
    let payload = "x".repeat(4_600);
    for index in 0..SESSIONS {
        let segments = match index {
            0 => 4_096,
            1..=PEERS => 1_024 + u64::try_from(index % 4)? * 256,
            _ => 32,
        };
        let request = new_session(index, RuntimeDurability::Required, segments, &payload)?;
        let created = store.create(request).await?;
        if index >= SESSIONS - ARCHIVED {
            let archive = ArchiveSession::new(created.session, SessionRevision::INITIAL);
            assert!(store.archive(archive).await?.session().is_archived());
        }
        sessions.push(created);
    }
    store.shutdown().await?;
    drop(store);
    let database_bytes = std::fs::metadata(&db.path)?.len();
    let started = Instant::now();
    let store = db.open()?;
    let reopen_ns = elapsed_ns(started);
    let root = sessions[0];
    let started = Instant::now();
    let loaded = store.open(root.session).await?;
    let cold_open_ns = elapsed_ns(started);
    assert_eq!(loaded.session.head, root.head);
    assert_eq!(loaded.history.len(), 4_096);
    println!(
        "{}",
        json!({"schema": SCHEMA, "kind": "branch-read-fixture",
            "sessions": sessions.len(), "peer_sessions": PEERS, "archived_sessions": ARCHIVED,
            "database_bytes": database_bytes, "reopen_ns": reopen_ns,
            "history_segments": loaded.history.len(), "cold_session_open_ns": cold_open_ns,
        })
    );
    drop(loaded);
    for (operation, targets, repetitions, metadata_only) in [
        ("warm_root", &sessions[..1], 1, false),
        ("peer_feed_tail", &sessions[1..=PEERS], 1, true),
        ("root_feed_tail", &sessions[..1], PEERS, true),
        ("warm_root_after_observations", &sessions[..1], 1, false),
    ] {
        let started = Instant::now();
        for _ in 0..repetitions {
            for &target in targets {
                if metadata_only {
                    assert_eq!(store.feed_tail(target.session).await?.tail(), target.seq);
                } else {
                    let opened = store.open(target.session).await?;
                    assert_eq!(opened.session.head, target.head);
                    assert_eq!(opened.history.len(), 4_096);
                }
            }
        }
        let elapsed_ns = elapsed_ns(started);
        let observations = repetitions * targets.len();
        let full_loads = if metadata_only { 0 } else { observations };
        println!(
            "{}",
            json!({"schema": SCHEMA, "kind": "branch-read-operation",
                "operation": operation, "observations": observations,
                "full_loads": full_loads, "elapsed_ns": elapsed_ns,
            })
        );
    }
    store.shutdown().await?;
    Ok(())
}

pub(super) async fn cold_lineage() -> BenchResult<()> {
    let db = Database::new()?;
    let store = db.open()?;
    let payload = "x".repeat(4_600);
    let request = new_session(0, RuntimeDurability::Required, 4_088, &payload)?;
    let mut at = store.create(request).await?;
    for ordinal in 4_088..4_096 {
        let item = segment(0, ordinal, &payload)?;
        at = store.commit(turn_commit(0, at, ordinal, item)?).await?;
    }
    store.shutdown().await?;
    drop(store);
    let started = Instant::now();
    let store = db.open()?;
    let reopen_ns = elapsed_ns(started);
    let started = Instant::now();
    let loaded = store.open(at.session).await?;
    let cold_open_ns = elapsed_ns(started);
    assert_eq!(loaded.session.head, at.head);
    assert_eq!(loaded.history.len(), 4_096);
    let started = Instant::now();
    let tail = store.feed_tail(at.session).await?;
    let feed_tail_ns = elapsed_ns(started);
    assert_eq!(tail.tail(), at.seq);

    let read = ItemsRead {
        session: at.session,
        at: Some(id(0, 4_088)?),
        first_ordinal: 4_088,
        count: 8,
    };
    let started = Instant::now();
    let items = store
        .items(read)
        .await?
        .ok_or("missing historical segment")?;
    let exact_items_ns = elapsed_ns(started);
    assert_eq!(items, [segment(0, 4_088, &payload)?]);

    let fork = ForkSession {
        source: at.session,
        expected: at.head,
        target: id(1, 0)?,
        branch: id(1, 1)?,
        genesis: id(1, 0)?,
        created_at: Timestamp::new(1_700_000_001, 0)?,
        continue_line: false,
        binding: None,
        context: None,
        rows: Vec::new(),
        facts: Vec::new(),
    };
    let started = Instant::now();
    let forked = store.fork(fork).await?;
    let fork_commit_ns = elapsed_ns(started);
    let target = store.open(forked.session).await?;
    assert_eq!(target.session.head, forked.head);
    assert_eq!(target.history, loaded.history);
    println!(
        "{}",
        json!({
            "schema": SCHEMA, "kind": "long-lineage-cold-load", "history_segments": loaded.history.len(),
            "history_bytes": loaded.history.iter().map(|item| item.canonical_bytes().len()).sum::<usize>(),
            "reopen_ns": reopen_ns, "cold_session_open_ns": cold_open_ns, "feed_tail_ns": feed_tail_ns,
            "exact_items_ns": exact_items_ns, "fork_commit_ns": fork_commit_ns,
        })
    );
    store.shutdown().await?;
    Ok(())
}
