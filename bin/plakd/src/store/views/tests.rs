use std::path::{Path, PathBuf};

use crate::hosted::sessions::projector::{
    CallView, Counters, OpenTurn, ProcessTrack, SessionViewState, SubmissionKind,
};
use crate::hosted::sessions::{
    NoticeScope, ProductCompactReason, SessionRecord, SessionWorkflowKind,
};
use tempfile::tempdir;

use super::*;
use crate::home::paths::PlakPaths;

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn store_with_session(root: &Path) -> (ProductStore, String) {
    let mut store = ProductStore::open(&PlakPaths::explicit(root.join("p"))).unwrap();
    let mut session = SessionRecord::new(PathBuf::from("/work"));
    store.commit(&mut session).unwrap();
    (store, session.id)
}

#[test]
fn every_notice_remedy_survives_store_reopen_and_disposable_view_rebuild() {
    use crate::notice_text::{Frontend, RemedyContext, with_remedy};
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let remedies = crate::notice_text::tests::all_remedies();
    let mut record = store.load(&id).unwrap();
    for remedy in &remedies {
        record.record_notice(
            TranscriptRow::info(NoticeScope::Host, "neutral facts").with_remedy(remedy.clone()),
        );
    }
    store.commit(&mut record).unwrap();
    let first = store.load_intents(&id).unwrap();
    let expected = SessionViews::empty().transcript(&first);
    assert_eq!(expected.len(), remedies.len());
    store.delete_views(&id).unwrap();
    drop(store);
    let mut store = ProductStore::open(&PlakPaths::explicit(root.path().join("p"))).unwrap();
    assert!(store.load_views(&id).unwrap().is_none());
    let rebuilt = SessionViews::empty().transcript(&store.load_intents(&id).unwrap());
    assert_eq!(rebuilt, expected);
    for ((_, row), remedy) in rebuilt.iter().zip(&remedies) {
        let TranscriptRow::Notice(notice) = row else {
            panic!("notice lost")
        };
        assert_eq!(notice.remedy.as_ref(), Some(remedy));
        for frontend in [Frontend::Wire, Frontend::Run, Frontend::Jsonl] {
            assert_eq!(
                with_remedy(
                    &notice.text,
                    notice.remedy.as_ref(),
                    RemedyContext {
                        frontend,
                        session_id: Some(&id)
                    }
                ),
                with_remedy(
                    "neutral facts",
                    Some(remedy),
                    RemedyContext {
                        frontend,
                        session_id: Some(&id)
                    }
                )
            );
        }
    }
}

#[test]
fn queue_command_join_does_not_decode_transcript_rows() {
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let views = views_at(1, &[]);
    store
        .commit_projection_views(
            &id,
            &ViewWrites::between(&SessionViews::empty(), &views),
            &views.state,
        )
        .unwrap();
    let expected = store.load_queue_commands(&id).unwrap();
    store.connection.lock().unwrap().execute("INSERT INTO transcript_rows(session_id,anchor,lane,ordinal,row) VALUES(?1,1,0,0,'{\"kind\":\"invalid\"}')", [&id]).unwrap();
    assert!(store.load_views(&id).is_err());
    assert_eq!(store.load_queue_commands(&id).unwrap(), expected);
}

#[test]
fn runner_probe_reads_stop_and_placement_without_decoding_history() {
    use crate::hosted::sessions::projector::{RootInterruptCause, RootStopAnchor};
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let mut views = views_at(1, &[]);
    let locator: SessionLocator = format!("{}/{}/{}", uuid(1), uuid(2), uuid(3))
        .parse()
        .unwrap();
    views.state.head = Some(plakous::sessions::feed::FeedLocator {
        session_id: locator.session_id(),
        branch_id: locator.branch_id(),
        checkpoint_id: locator.checkpoint_id(),
    });
    store
        .commit_projection_views(
            &id,
            &ViewWrites::between(&SessionViews::empty(), &views),
            &views.state,
        )
        .unwrap();
    store
        .write_root_loss_at_cursor(
            &id,
            &crate::hosted::sessions::projector::RootLossIntent::Interrupt(RootInterrupt {
                anchor: RootStopAnchor::Turn {
                    turn_id: "turn-1".to_owned(),
                },
                cause: RootInterruptCause::Stopped,
            }),
        )
        .unwrap();
    store
        .connection
        .lock()
        .unwrap()
        .authorizer(Some(|ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Read {
                    table_name: "transcript_rows" | "operator_notices" | "prompt_history",
                    ..
                }
            ) {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }))
        .unwrap();
    assert!(
        store.load(&id).is_err(),
        "fixture blocks a full record read"
    );
    let placement = store.runner_placement_rows().unwrap();
    assert_eq!(placement.len(), 1);
    assert_eq!(placement[0].workspace, Path::new("/work"));
    assert_eq!(placement[0].runner_id, "local");
    assert!(placement[0].recorded_stop);
    let stops = store.runner_stop_rows().unwrap();
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0].session_id, id);
    assert_eq!(stops[0].root_stop, Some((locator, 1, 0)));
}

#[test]
#[ignore = "times runner probe reads against a copy of a synthetic store"]
fn measure_runner_probe_read_on_large_store() {
    let home = std::env::var_os("PLAK_SYNTHETIC_PROBE_HOME").unwrap();
    let paths = PlakPaths::explicit(PathBuf::from(home));
    let mut store = ProductStore::open(&paths).unwrap();
    let ids = store.session_ids().unwrap();
    assert!(!ids.is_empty(), "expected a populated synthetic store");
    let rows: i64 = store
        .connection
        .lock()
        .unwrap()
        .query_row("SELECT count(*) FROM transcript_rows", [], |row| row.get(0))
        .unwrap();
    let bytes = std::fs::metadata(paths.product_database()).unwrap().len();
    let start = std::time::Instant::now();
    for id in &ids {
        std::hint::black_box(store.load(id).unwrap());
    }
    let full = start.elapsed();
    let start = std::time::Instant::now();
    for _ in 0..20 {
        assert_eq!(store.runner_placement_rows().unwrap().len(), ids.len());
        assert_eq!(store.runner_stop_rows().unwrap().len(), ids.len());
    }
    let metadata = start.elapsed() / 20;
    eprintln!(
        "{bytes} product bytes, {} sessions, {rows} transcript rows: full load {full:?}; placement and stop reads {metadata:?}",
        ids.len()
    );
}

#[test]
fn projected_root_count_uses_the_committed_header_without_loading_details() {
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    assert_eq!(store.load_projected_root_turn_count(&id).unwrap(), None);

    let mut views = views_at(1, &[]);
    views.state.counters.root_turns = 37;
    store
        .commit_projection_views(
            &id,
            &ViewWrites::between(&SessionViews::empty(), &views),
            &views.state,
        )
        .unwrap();
    let expected = store
        .load_views(&id)
        .unwrap()
        .unwrap()
        .state
        .counters
        .root_turns;

    // Neither the listing scalar nor a damaged presentation row is count
    // authority. The persisted projector state is.
    store
        .connection
        .lock()
        .unwrap()
        .execute(
            "UPDATE session_views SET root_turn_count=99 WHERE session_id=?1",
            [&id],
        )
        .unwrap();
    store.connection.lock().unwrap().execute(
        "INSERT INTO transcript_rows(session_id,anchor,lane,ordinal,row) VALUES(?1,1,0,0,'{\"kind\":\"invalid\"}')",
        [&id],
    ).unwrap();
    assert!(store.load_views(&id).is_err());
    assert_eq!(
        store.load_projected_root_turn_count(&id).unwrap(),
        Some(expected)
    );

    store
        .connection
        .lock()
        .unwrap()
        .execute(
            "UPDATE session_views SET state='null' WHERE session_id=?1",
            [&id],
        )
        .unwrap();
    assert_eq!(
        store.load_projected_root_turn_count(&id),
        Err("product session views are invalid".to_owned())
    );
    store
        .connection
        .lock()
        .unwrap()
        .execute("DELETE FROM session_views WHERE session_id=?1", [&id])
        .unwrap();
    assert_eq!(
        store.load_projected_root_turn_count(&id),
        Err("product session views are missing their state".to_owned())
    );
}

#[test]
fn inherited_submissions_do_not_hydrate_ancestor_transcripts_or_other_intents() {
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let mut source = store.load(&id).unwrap();
    let locator = SessionLocator::new(id_from(1), id_from(2), id_from(3));
    source.bind_plakous_locator(locator).unwrap();
    store.commit(&mut source).unwrap();
    let mut child = SessionRecord::new(source.workspace_root.clone());
    child.bind_plakous_locator(locator).unwrap();
    child.source_product_session_id = Some(id.clone());
    child.source_workflow_operation_id = Some("plak:fork:narrow-read".into());
    store.commit(&mut child).unwrap();
    let views = views_at(1, &[]);
    store
        .commit_projection_views(
            &id,
            &ViewWrites::between(&SessionViews::empty(), &views),
            &views.state,
        )
        .unwrap();
    // Valid SQLite rows with invalid presentation/workflow encodings would
    // fail a full record load. An ancestry read does not need either.
    store.connection.lock().unwrap().execute("INSERT INTO transcript_rows(session_id,anchor,lane,ordinal,row) VALUES(?1,1,0,0,'{\"kind\":\"invalid\"}')", [&id]).unwrap();
    assert!(store.load(&id).is_err());
    assert_eq!(
        store.load_inherited_submissions(&child.id).unwrap(),
        [] as [Submission; 0]
    );
    store
        .connection
        .lock()
        .unwrap()
        .execute("DELETE FROM transcript_rows WHERE session_id=?1", [&id])
        .unwrap();
    store.connection.lock().unwrap().execute("INSERT INTO workflow_requests(session_id,operation_id,source_locator,kind,anchor) VALUES(?1,'unrelated','invalid','fork',0)", [&id]).unwrap();
    assert!(store.load(&id).is_err());
    assert_eq!(
        store.load_inherited_submissions(&child.id).unwrap(),
        [] as [Submission; 0]
    );
}

#[test]
fn a_cross_connection_writer_moves_the_projection_cursor_without_store_failure() {
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let paths = PlakPaths::explicit(root.path().join("p"));
    let mut other = ProductStore::open(&paths).unwrap();
    store
        .connection
        .lock()
        .unwrap()
        .busy_timeout(std::time::Duration::ZERO)
        .unwrap();
    let mut external = Connection::open(paths.product_database()).unwrap();
    let tx = external
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    let views = views_at(1, &[(1, TranscriptRow::user("once"))]);
    let writes = ViewWrites::between(&SessionViews::empty(), &views);
    assert_eq!(
        store
            .commit_projection_views(&id, &writes, &views.state)
            .unwrap(),
        ProjectionCommit::CursorMoved
    );
    assert!(store.load_views(&id).unwrap().is_none());
    tx.rollback().unwrap();
    assert_eq!(
        other
            .commit_projection_views(&id, &writes, &views.state)
            .unwrap(),
        ProjectionCommit::Applied
    );
    assert_eq!(
        store
            .commit_projection_views(&id, &writes, &views.state)
            .unwrap(),
        ProjectionCommit::CursorMoved
    );
    assert_eq!(store.load_views(&id).unwrap(), Some(views));
    store.delete_views(&id).unwrap();
    assert!(other.load_views(&id).unwrap().is_none());
}

#[test]
fn historical_clear_and_submissions_are_consumed_without_withdrawal_after_retention() {
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let mut source = store.load(&id).unwrap();
    let locator = SessionLocator::new(id_from(1), id_from(2), id_from(3));
    source.bind_plakous_locator(locator).unwrap();
    store.commit(&mut source).unwrap();
    let request = WorkflowRequest {
        operation_id: "plak:new:retained".into(),
        source_locator: locator,
        kind: SessionWorkflowKind::New,
    };
    store
        .submit_workflow_request(&mut source, &request)
        .unwrap();
    let submission = Submission {
        command_id: "old-root".into(),
        kind: SubmissionKind::RootStart,
        queue_item_id: "old-item".into(),
        queue_item_revision: 1,
        target_turn_id: None,
        canonical_command: "exact command".into(),
        submitted_at_ms: 42,
    };
    store.write_submission(&id, &submission).unwrap();
    // The target's creation fact is gone too. Its nonempty views prove
    // this is a historical clear, not an unadmitted empty reservation.
    let target = views_at(8, &[(8, TranscriptRow::user("target history"))]);
    store
        .commit_projection_views(
            &request.successor_product_id(),
            &ViewWrites::between(&SessionViews::empty(), &target),
            &target.state,
        )
        .unwrap();
    for deleted in [false, true] {
        if deleted {
            store.delete_views(&id).unwrap();
        }
        let previous = store
            .load_views(&id)
            .unwrap()
            .unwrap_or_else(SessionViews::empty);
        let mut retained = views_at(10, &[(10, TranscriptRow::user("head history"))]);
        retained.state.retained_from = Some(9);
        store
            .commit_projection_views(
                &id,
                &ViewWrites::between(&previous, &retained),
                &retained.state,
            )
            .unwrap();
        let views = store.load_views(&id).unwrap().unwrap();
        store.write_submission(&id, &submission).unwrap();
        store.write_workflow_request(&id, &request).unwrap();
        let intents = store.load_intents(&id).unwrap();
        assert_eq!(intents.submission_anchors[&submission.command_id], 0);
        assert_eq!(intents.workflow_anchors[&request.operation_id], 0);
        assert_eq!(
            crate::hosted::sessions::projector::pending_command_ids(&views, &intents),
            [] as [String; 0]
        );
        assert_eq!(
            crate::hosted::sessions::projector::pending_workflow_operation_ids(&views, &intents),
            [] as [String; 0]
        );
        assert_eq!(
            store.withdraw_unadmitted_workflows(&mut source).unwrap(),
            [] as [TranscriptRow; 0]
        );
        assert_eq!(
            store.load_intents(&id).unwrap().notices,
            [] as [OperatorNotice; 0]
        );
        assert!(store.load(&request.successor_product_id()).is_ok());
        assert!(store.load(&id).unwrap().queue_commands.is_consumed(
            &crate::hosted::sessions::QueueItem {
                id: submission.queue_item_id.clone(),
                revision: 1,
                text: "old item".into(),
                submitted_at_ms: 42,
                images: std::sync::Arc::default(),
            }
        ));
    }
    let newer = WorkflowRequest {
        operation_id: "plak:compact:newer-than-retention".into(),
        kind: SessionWorkflowKind::Compact(ProductCompactReason::Manual),
        source_locator: locator,
    };
    store.write_workflow_request(&id, &newer).unwrap();
    let intents = store.load_intents(&id).unwrap();
    assert_eq!(intents.workflow_anchors[&newer.operation_id], 10);
    assert_eq!(
        crate::hosted::sessions::projector::pending_workflow_operation_ids(
            &store.load_views(&id).unwrap().unwrap(),
            &intents,
        ),
        vec![newer.operation_id],
    );
}

fn views_at(cursor: u64, rows: &[(u64, TranscriptRow)]) -> SessionViews {
    let mut views = SessionViews::empty();
    views.cursor = FeedSeq::new(cursor);
    views.state = SessionViewState {
        runtime_session_id: Some(uuid(1).parse().unwrap()),
        counters: Counters {
            root_turns: cursor,
            tool_calls: 1,
            compactions: 0,
        },
        ..SessionViewState::default()
    };
    for (anchor, row) in rows {
        views
            .rows
            .insert(RowKey::new(*anchor, Lane::Runtime, 0), row.clone());
    }
    views
}

#[test]
fn clear_intent_and_genesis_successor_are_one_atomic_cas_write() {
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let mut source = store.load(&id).unwrap();
    let locator = SessionLocator::new(id_from(1), id_from(2), id_from(3));
    source.bind_plakous_locator(locator).unwrap();
    store.commit(&mut source).unwrap();
    let request = WorkflowRequest {
        operation_id: "plak:new:atomic-intent".into(),
        source_locator: locator,
        kind: SessionWorkflowKind::New,
    };
    let target_id = request.successor_product_id();
    store.connection.lock().unwrap().execute_batch(&format!(
        "CREATE TEMP TRIGGER refuse_clear BEFORE INSERT ON sessions WHEN NEW.id='{target_id}' BEGIN SELECT RAISE(ABORT, 'cut'); END;"
    )).unwrap();
    let revision = source.store_revision;
    assert!(
        store
            .submit_workflow_request(&mut source, &request)
            .is_err()
    );
    assert_eq!(source.store_revision, revision);
    assert_eq!(store.load(&id).unwrap().store_revision, revision);
    assert_eq!(
        store.load_intents(&id).unwrap().workflow_requests,
        [] as [WorkflowRequest; 0]
    );
    assert!(store.load(&target_id).is_err());
    store
        .connection
        .lock()
        .unwrap()
        .execute_batch("DROP TRIGGER refuse_clear")
        .unwrap();
    store
        .submit_workflow_request(&mut source, &request)
        .unwrap();
    let target = store.load(&target_id).unwrap();
    assert_eq!(
        target.plakous_locator,
        Some(
            plakous::sessions::AgentSessions::genesis_locator_for(
                &plakous::sessions::SessionOperationId::new(&target.create_operation_id).unwrap(),
            )
            .unwrap()
        )
    );
    assert!(target.transcript.is_empty());
    assert_eq!(target.prompt_history, [] as [String; 0]);
}

fn id_from<T: std::str::FromStr>(n: u64) -> T
where
    T::Err: std::fmt::Debug,
{
    uuid(n).parse().unwrap()
}

#[test]
fn clear_withdrawal_rolls_back_reservation_deletion_and_keeps_identity_bindings() {
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let mut source = store.load(&id).unwrap();
    let locator = SessionLocator::new(id_from(1), id_from(2), id_from(3));
    source.bind_plakous_locator(locator).unwrap();
    store.commit(&mut source).unwrap();
    let request = WorkflowRequest {
        operation_id: "plak:new:withdrawal-cut".into(),
        source_locator: locator,
        kind: SessionWorkflowKind::New,
    };
    store
        .submit_workflow_request(&mut source, &request)
        .unwrap();
    let target = store.load(&request.successor_product_id()).unwrap();
    let empty = SessionViews::empty();
    store
        .commit_projection_views(&id, &ViewWrites::between(&empty, &empty), &empty.state)
        .unwrap();
    store.connection.lock().unwrap().execute_batch("CREATE TEMP TRIGGER refuse_clear_notice BEFORE INSERT ON operator_notices BEGIN SELECT RAISE(ABORT, 'cut'); END;").unwrap();
    let revision = source.store_revision;
    assert!(store.withdraw_unadmitted_workflows(&mut source).is_err());
    assert_eq!(source.store_revision, revision);
    assert_eq!(store.load(&id).unwrap().store_revision, revision);
    assert!(store.load(&target.id).is_ok());
    assert_eq!(
        store.load_intents(&id).unwrap().workflow_requests,
        vec![request]
    );
    assert_eq!(
        store.load_intents(&id).unwrap().notices,
        [] as [OperatorNotice; 0]
    );
    store
        .connection
        .lock()
        .unwrap()
        .execute_batch("DROP TRIGGER refuse_clear_notice")
        .unwrap();
    assert_eq!(
        store
            .withdraw_unadmitted_workflows(&mut source)
            .unwrap()
            .len(),
        1
    );
    assert!(store.load(&target.id).is_err());
    let bound: bool = store.connection.lock().unwrap().query_row(
        "SELECT EXISTS(SELECT 1 FROM identity_bindings WHERE identity=?1 AND owner_session_id=?2)",
        params![target.create_operation_id, target.id], |row| row.get(0),
    ).unwrap();
    assert!(
        bound,
        "deleting an uncreated reservation never releases its identity"
    );
}

#[test]
fn clear_creation_join_is_atomic_rebuildable_and_survives_same_cursor_writers() {
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let mut source = store.load(&id).unwrap();
    let locator = SessionLocator::new(id_from(1), id_from(2), id_from(3));
    source.bind_plakous_locator(locator).unwrap();
    store.commit(&mut source).unwrap();
    let request = WorkflowRequest {
        operation_id: "plak:new:atomic-join".into(),
        source_locator: locator,
        kind: SessionWorkflowKind::New,
    };
    store
        .submit_workflow_request(&mut source, &request)
        .unwrap();
    let target = store.load(&request.successor_product_id()).unwrap();
    let mut views = SessionViews::empty();
    views.cursor = FeedSeq::new(1);
    views.state.created_operation_id = Some(target.create_operation_id.clone());
    views.state.runtime_session_id = target.plakous_locator.map(SessionLocator::session_id);
    let writes = ViewWrites::between(&SessionViews::empty(), &views);
    store.connection.lock().unwrap().execute_batch(&format!(
        "CREATE TEMP TRIGGER refuse_clear_join BEFORE INSERT ON session_views WHEN NEW.session_id='{id}' BEGIN SELECT RAISE(ABORT, 'cut'); END;"
    )).unwrap();
    assert!(
        store
            .commit_projection_views(&target.id, &writes, &views.state)
            .is_err()
    );
    assert!(store.load_views(&target.id).unwrap().is_none());
    assert!(store.load_views(&id).unwrap().is_none());
    store
        .connection
        .lock()
        .unwrap()
        .execute_batch("DROP TRIGGER refuse_clear_join")
        .unwrap();
    store
        .commit_projection_views(&target.id, &writes, &views.state)
        .unwrap();
    let source_views = store.load_views(&id).unwrap().unwrap();
    assert!(
        source_views.state.workflows[&request.operation_id]
            .settled
            .is_some()
    );
    let stale = SessionViews::empty();
    store
        .commit_projection_views(
            &id,
            &ViewWrites::between(&source_views, &stale),
            &stale.state,
        )
        .unwrap();
    assert_eq!(store.load_views(&id).unwrap().unwrap(), source_views);
    store.delete_views(&id).unwrap();
    store
        .commit_projection_views(
            &target.id,
            &ViewWrites::between(&views, &views),
            &views.state,
        )
        .unwrap();
    assert_eq!(store.load_views(&id).unwrap().unwrap(), source_views);
    assert_eq!(
        store.withdraw_unadmitted_workflows(&mut source).unwrap(),
        [] as [TranscriptRow; 0]
    );
}

#[test]
fn fork_successor_publication_is_atomic_idempotent_and_copies_only_prefix_notices() {
    use crate::hosted::sessions::projector::Successor;
    use plakous::sessions::feed::{FeedBranchTransition, FeedLocator};

    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let source = SessionLocator::new(
        uuid(1).parse().unwrap(),
        uuid(2).parse().unwrap(),
        uuid(3).parse().unwrap(),
    );
    let mut record = store.load(&id).unwrap();
    record.bind_plakous_locator(source).unwrap();
    store.commit(&mut record).unwrap();
    let request = WorkflowRequest {
        operation_id: "plak:fork:atomic".into(),
        source_locator: source,
        kind: SessionWorkflowKind::Fork,
    };
    store
        .submit_workflow_request(&mut record, &request)
        .unwrap();
    for anchor in [2, 5, 6] {
        insert_notice(
            &store.connection.lock().unwrap(),
            &id,
            &OperatorNotice {
                notice_id: format!("notice-{anchor}"),
                anchor,
                ordinal: 0,
                row: TranscriptRow::info(NoticeScope::Session, format!("notice {anchor}")),
            },
        )
        .unwrap();
    }
    let source_views = views_at(5, &[(1, TranscriptRow::user("prefix"))]);
    let mut target_views = source_views.clone();
    target_views.state.head = Some(FeedLocator {
        session_id: source.session_id(),
        branch_id: uuid(4).parse().unwrap(),
        checkpoint_id: uuid(5).parse().unwrap(),
    });
    let mut writes = ViewWrites::between(&SessionViews::empty(), &source_views);
    writes.successors.push(Successor {
        operation_id: Some(request.operation_id.clone()),
        transition: FeedBranchTransition::Fork,
        target: target_views.state.head.unwrap(),
        published_seq: source_views.cursor,
        created_at_unix: 42,
        seed: Some(target_views.clone()),
    });
    let target_id = request.successor_product_id();
    store.connection.lock().unwrap().execute_batch(&format!(
        "CREATE TEMP TRIGGER refuse_successor BEFORE INSERT ON sessions WHEN NEW.id='{target_id}' BEGIN SELECT RAISE(ABORT, 'cut'); END;"
    )).unwrap();
    assert!(
        store
            .commit_projection_views(&id, &writes, &source_views.state)
            .is_err()
    );
    assert!(store.load_views(&id).unwrap().is_none());
    assert!(store.load(&target_id).is_err());
    store
        .connection
        .lock()
        .unwrap()
        .execute_batch("DROP TRIGGER refuse_successor")
        .unwrap();
    store.connection.lock().unwrap().execute_batch(&format!(
        "CREATE TEMP TRIGGER refuse_seed BEFORE INSERT ON session_views WHEN NEW.session_id='{target_id}' BEGIN SELECT RAISE(ABORT, 'seed cut'); END;"
    )).unwrap();
    assert!(
        store
            .commit_projection_views(&id, &writes, &source_views.state)
            .is_err()
    );
    assert!(store.load_views(&id).unwrap().is_none());
    assert!(store.load(&target_id).is_err());
    store
        .connection
        .lock()
        .unwrap()
        .execute_batch("DROP TRIGGER refuse_seed")
        .unwrap();
    assert_eq!(
        store
            .commit_projection_views(&id, &writes, &source_views.state)
            .unwrap(),
        ProjectionCommit::Applied
    );
    assert_eq!(
        store
            .commit_projection_views(&id, &writes, &source_views.state)
            .unwrap(),
        ProjectionCommit::CursorMoved
    );
    let target = store.load(&target_id).unwrap();
    assert_eq!(target.created_at_unix, 42);
    assert_eq!(
        target.source_product_session_id.as_deref(),
        Some(id.as_str())
    );

    assert_eq!(
        store.load_views(&target_id).unwrap().as_ref(),
        Some(&target_views)
    );
    let notices = store.load_intents(&target_id).unwrap().notices;
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].anchor, 2);
    store.delete_views(&id).unwrap();
    assert_eq!(
        store
            .commit_projection_views(&id, &writes, &source_views.state)
            .unwrap(),
        ProjectionCommit::Applied
    );
    assert_eq!(
        store.load_views(&target_id).unwrap().as_ref(),
        Some(&target_views)
    );
    assert_eq!(store.load_intents(&target_id).unwrap().notices, notices);
    assert_eq!(
        store.load(&target_id).unwrap().store_revision,
        target.store_revision
    );
}

#[test]
fn successor_publication_skips_an_existing_target_cursor_even_at_zero() {
    use crate::hosted::sessions::projector::Successor;
    use plakous::sessions::feed::{FeedBranchTransition, FeedLocator};
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let source = SessionLocator::new(
        uuid(1).parse().unwrap(),
        uuid(2).parse().unwrap(),
        uuid(3).parse().unwrap(),
    );
    let mut record = store.load(&id).unwrap();
    record.bind_plakous_locator(source).unwrap();
    store.commit(&mut record).unwrap();
    let request = WorkflowRequest {
        operation_id: "plak:fork:existing-cursor".into(),
        source_locator: source,
        kind: SessionWorkflowKind::Fork,
    };
    store
        .submit_workflow_request(&mut record, &request)
        .unwrap();
    let target_id = request.successor_product_id();
    // Model a target cursor already installed by another projection path.
    let state = serde_json::to_string(&SessionViews::empty().state).unwrap();
    store.connection.lock().unwrap().execute_batch(&format!(
        "CREATE TEMP TRIGGER existing_cursor AFTER INSERT ON sessions WHEN NEW.id='{target_id}' BEGIN INSERT INTO projector_cursors(session_id,runtime_session_id,applied_seq) VALUES(NEW.id,'',0); INSERT INTO session_views(session_id,head_locator,root_turn_count,tool_call_count,compaction_count,state) VALUES(NEW.id,NULL,0,0,0,'{state}'); END;"
    )).unwrap();
    let source_views = views_at(5, &[]);
    let mut seed = source_views.clone();
    seed.state.head = Some(FeedLocator {
        session_id: source.session_id(),
        branch_id: uuid(4).parse().unwrap(),
        checkpoint_id: uuid(5).parse().unwrap(),
    });
    let mut writes = ViewWrites::between(&SessionViews::empty(), &source_views);
    writes.successors.push(Successor {
        operation_id: Some(request.operation_id),
        transition: FeedBranchTransition::Fork,
        target: seed.state.head.unwrap(),
        published_seq: seed.cursor,
        created_at_unix: 42,
        seed: Some(seed),
    });
    assert_eq!(
        store
            .commit_projection_views(&id, &writes, &source_views.state)
            .unwrap(),
        ProjectionCommit::Applied
    );
    let cursor: i64 = store
        .connection
        .lock()
        .unwrap()
        .query_row(
            "SELECT applied_seq FROM projector_cursors WHERE session_id=?1",
            [&target_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cursor, 0);
    assert!(store.load(&target_id).is_ok());
}

fn writes(from: &SessionViews, to: &SessionViews) -> ViewWrites {
    ViewWrites::between(from, to)
}

#[test]
fn long_session_projection_write_measurement() {
    use crate::hosted::sessions::projector::CallView;
    let root = tempdir().unwrap();
    let (mut store, session) = store_with_session(root.path());
    let mut views = views_at(1, &[]);
    for n in 0..2_000 {
        views.state.calls.insert(
            format!("call-{n}"),
            CallView {
                key: RowKey::new(n + 1, Lane::Runtime, 0),
                turn_id: Some("turn-1".to_owned()),
                counted: true,
                operated: true,
                settled: true,
            },
        );
    }
    store
        .commit_projection_views(
            &session,
            &writes(&SessionViews::empty(), &views),
            &views.state,
        )
        .unwrap();
    let start = std::time::Instant::now();
    let mut state_bytes = 0;
    let before = store.connection.lock().unwrap().total_changes();
    for _ in 0..100 {
        let from = views.clone();
        views.cursor = FeedSeq::new(views.cursor.get() + 1);
        views.state.calls.get_mut("call-1999").unwrap().settled ^= true;
        store
            .commit_projection_views(&session, &writes(&from, &views), &views.state)
            .unwrap();
        state_bytes = store
            .connection
            .lock()
            .unwrap()
            .query_row(
                "SELECT length(state) FROM session_views WHERE session_id=?1",
                [&session],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
    }
    eprintln!(
        "L5_MEASUREMENT calls=2000 commits=100 elapsed_us={} rows_changed={} state_bytes={state_bytes}",
        start.elapsed().as_micros(),
        store.connection.lock().unwrap().total_changes() - before
    );
}

#[test]
fn keyed_bookkeeping_is_not_in_the_session_state_document() {
    let state = serde_json::to_value(SessionViewState::default()).unwrap();
    for field in ["calls", "open_turns", "processes"] {
        assert!(state.get(field).is_none(), "{field} must be a keyed table");
    }
}

fn with_bookkeeping(mut views: SessionViews) -> SessionViews {
    for n in 0..2 {
        views.state.calls.insert(
            format!("call-{n}"),
            CallView {
                key: RowKey::new(n + 1, Lane::Runtime, 0),
                turn_id: Some(format!("turn-{n}")),
                counted: true,
                operated: true,
                settled: false,
            },
        );
        views.state.open_turns.insert(
            format!("turn-{n}"),
            OpenTurn {
                command_id: format!("command-{n}"),
                host_wake: false,
                round_anchor: Some(n + 1),
                cancel_requested: false,
            },
        );
        views.state.processes.insert(
            n,
            ProcessTrack {
                dispatched_at_ms: Some(n * 100),
                reported: false,
            },
        );
    }
    views
}

#[test]
fn keyed_views_round_trip_change_only_touched_keys_and_rebuild_under_cas() {
    let root = tempdir().unwrap();
    let paths = PlakPaths::explicit(root.path().join("p"));
    let (mut store, session) = store_with_session(root.path());
    let empty = SessionViews::empty();
    let first = with_bookkeeping(views_at(1, &[]));
    store
        .commit_projection_views(&session, &writes(&empty, &first), &first.state)
        .unwrap();
    assert_eq!(store.load_views(&session).unwrap(), Some(first.clone()));
    let mut second = first.clone();
    second.cursor = FeedSeq::new(2);
    second.state.calls.remove("call-0");
    second.state.calls.get_mut("call-1").unwrap().settled = true;
    second.state.open_turns.remove("turn-0");
    second
        .state
        .open_turns
        .get_mut("turn-1")
        .unwrap()
        .cancel_requested = true;
    second.state.processes.remove(&0);
    second.state.processes.get_mut(&1).unwrap().reported = true;
    let before = store.connection.lock().unwrap().total_changes();
    store
        .commit_projection_views(&session, &writes(&first, &second), &second.state)
        .unwrap();
    assert_eq!(store.connection.lock().unwrap().total_changes() - before, 8);
    let before = store.connection.lock().unwrap().total_changes();
    assert_eq!(
        store
            .commit_projection_views(&session, &writes(&first, &second), &second.state)
            .unwrap(),
        ProjectionCommit::CursorMoved
    );
    assert_eq!(store.connection.lock().unwrap().total_changes(), before);
    drop(store);
    let mut store = ProductStore::open(&paths).unwrap();
    assert_eq!(store.load_views(&session).unwrap(), Some(second.clone()));
    store.delete_views(&session).unwrap();
    for table in [
        "session_call_views",
        "session_open_turn_views",
        "session_process_views",
    ] {
        assert_eq!(
            store
                .connection
                .lock()
                .unwrap()
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE session_id=?1"),
                    [&session],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }
    store
        .commit_projection_views(&session, &writes(&empty, &second), &second.state)
        .unwrap();
    assert_eq!(store.load_views(&session).unwrap(), Some(second));
}

#[test]
fn a_failed_keyed_write_rolls_back_the_cursor_and_all_views() {
    let root = tempdir().unwrap();
    let (mut store, session) = store_with_session(root.path());
    let empty = SessionViews::empty();
    let first = with_bookkeeping(views_at(1, &[]));
    store
        .commit_projection_views(&session, &writes(&empty, &first), &first.state)
        .unwrap();
    store.connection.lock().unwrap().execute_batch("CREATE TEMP TRIGGER fail_process_update BEFORE UPDATE ON session_process_views BEGIN SELECT RAISE(ABORT,'fixture'); END").unwrap();
    let mut second = first.clone();
    second.cursor = FeedSeq::new(2);
    second.state.calls.get_mut("call-1").unwrap().settled = true;
    second.state.processes.get_mut(&1).unwrap().reported = true;
    assert!(
        store
            .commit_projection_views(&session, &writes(&first, &second), &second.state)
            .is_err()
    );
    assert_eq!(store.load_views(&session).unwrap(), Some(first));
}

#[test]
fn keyed_views_are_session_scoped_and_cascade_on_session_deletion() {
    let root = tempdir().unwrap();
    let (mut store, first) = store_with_session(root.path());
    let mut second = SessionRecord::new(PathBuf::from("/work"));
    store.commit(&mut second).unwrap();
    let views = with_bookkeeping(views_at(1, &[]));
    let writes = writes(&SessionViews::empty(), &views);
    for session in [&first, &second.id] {
        store
            .commit_projection_views(session, &writes, &views.state)
            .unwrap();
    }
    // Schema 31 rejects the obsolete JSON shape even through raw SQL.
    for field in ["calls", "open_turns", "processes"] {
        assert!(store.connection.lock().unwrap().execute(
            "UPDATE session_views SET state=json_set(state,?2,json('{}')) WHERE session_id=?1",
            params![first, format!("$.{field}")],
        ).is_err());
    }
    let revision = store.load(&first).unwrap().store_revision;
    store.delete_session(&first, revision).unwrap();
    assert_eq!(store.load_views(&first).unwrap(), None);
    assert_eq!(store.load_views(&second.id).unwrap(), Some(views));
    for table in [
        "session_call_views",
        "session_open_turn_views",
        "session_process_views",
    ] {
        assert_eq!(
            store
                .connection
                .lock()
                .unwrap()
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE session_id=?1"),
                    [&first],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }
}

#[test]
fn warm_projection_and_queue_join_do_not_reread_verified_submission_bodies() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let submission = Submission {
        command_id: "exact-root".into(),
        kind: SubmissionKind::RootStart,
        queue_item_id: "exact-item".into(),
        queue_item_revision: 1,
        target_turn_id: None,
        canonical_command: "exact prompt".into(),
        submitted_at_ms: 42,
    };
    store.write_submission(&id, &submission).unwrap();
    assert_eq!(store.load_intents(&id).unwrap().submissions, [submission]);
    let expected = store.load_queue_commands(&id).unwrap();
    assert!(expected.has_pending());

    store
        .connection
        .lock()
        .unwrap()
        .authorizer(Some(|ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Read {
                    table_name: "submissions",
                    column_name: "canonical_command"
                }
            ) {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }))
        .unwrap();
    assert_eq!(store.load_queue_commands(&id).unwrap(), expected);
    let views = views_at(1, &[]);
    assert_eq!(
        store
            .commit_projection_views(
                &id,
                &ViewWrites::between(&SessionViews::empty(), &views),
                &views.state,
            )
            .unwrap(),
        ProjectionCommit::Applied
    );
    assert_eq!(store.load_queue_commands(&id).unwrap(), expected);
    store
        .connection
        .lock()
        .unwrap()
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();

    let tamper = "UPDATE submissions SET canonical_command='changed' WHERE session_id=?1";
    let peer = ProductStore::open(&PlakPaths::explicit(root.path().join("p"))).unwrap();
    {
        let connection = peer.connection.lock().unwrap();
        let tx = connection.unchecked_transaction().unwrap();
        tx.execute(tamper, [&id]).unwrap();
        tx.rollback().unwrap();
    }
    assert_eq!(store.load_queue_commands(&id).unwrap(), expected);
    peer.connection
        .lock()
        .unwrap()
        .execute(tamper, [&id])
        .unwrap();
    assert_eq!(
        store.load_queue_commands(&id).unwrap_err(),
        "submission contradicts its permanent identity binding"
    );
    peer.connection
        .lock()
        .unwrap()
        .execute(
            "UPDATE submissions SET canonical_command='exact prompt' WHERE session_id=?1",
            [&id],
        )
        .unwrap();
    assert_eq!(store.load_queue_commands(&id).unwrap(), expected);
    store
        .connection
        .lock()
        .unwrap()
        .execute(tamper, [&id])
        .unwrap();
    assert_eq!(
        store.load_queue_commands(&id).unwrap_err(),
        "submission contradicts its permanent identity binding"
    );
}

#[test]
fn local_submission_rollback_invalidates_the_warm_body() {
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let expected = seed_submission(&mut store, &id, "root");
    let reads = submission_body_reads(&mut store.connection.lock().unwrap());
    assert_eq!(
        store.load_intents(&id).unwrap().submissions.as_slice(),
        std::slice::from_ref(&expected)
    );
    let versions = sqlite_versions(&store.connection.lock().unwrap());
    reads.store(0, std::sync::atomic::Ordering::Relaxed);
    {
        let mut connection = store.connection.lock().unwrap();
        let tx = connection.transaction().unwrap();
        tx.execute(
            "UPDATE submissions SET canonical_command='rolled back' WHERE session_id=?1",
            [&id],
        )
        .unwrap();
        tx.rollback().unwrap();
    }
    assert_eq!(sqlite_versions(&store.connection.lock().unwrap()), versions);
    assert_eq!(store.load_intents(&id).unwrap().submissions, [expected]);
    assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[test]
fn a_submission_read_in_a_write_transaction_cannot_seed_the_index() {
    use std::sync::atomic::Ordering;

    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let expected = seed_submission(&mut store, &id, "root");
    assert_eq!(
        store.load_intents(&id).unwrap().submissions.as_slice(),
        std::slice::from_ref(&expected)
    );
    let reads = submission_body_reads(&mut store.connection.lock().unwrap());
    let provisional = Submission {
        canonical_command: "uncommitted".into(),
        ..expected.clone()
    };
    let mut connection = store.connection.lock().unwrap();
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    tx.execute(
        "UPDATE submissions SET canonical_command=?2 WHERE session_id=?1",
        params![id, provisional.canonical_command],
    )
    .unwrap();
    tx.execute(
        "UPDATE identity_bindings SET binding_digest=?2 WHERE identity=?1",
        params![
            provisional.binding_identity(),
            provisional.binding_digest(&id)
        ],
    )
    .unwrap();
    let read =
        load_submissions_where(&tx, &mut store.verified_submissions, "session_id=?1", &id).unwrap();
    assert_eq!(read, [(id.clone(), provisional)]);
    assert_eq!(reads.swap(0, Ordering::Relaxed), 1);
    tx.rollback().unwrap();
    drop(connection);

    assert_eq!(store.load_intents(&id).unwrap().submissions, [expected]);
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

#[test]
fn local_ddl_invalidates_the_index_without_submission_updates() {
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let expected = seed_submission(&mut store, &id, "root");
    assert_eq!(
        store.load_intents(&id).unwrap().submissions.as_slice(),
        std::slice::from_ref(&expected)
    );
    let reads = submission_body_reads(&mut store.connection.lock().unwrap());
    let (data, schema) = sqlite_versions(&store.connection.lock().unwrap());
    store
        .connection
        .lock()
        .unwrap()
        .execute_batch("CREATE TABLE schema_change (entry INTEGER)")
        .unwrap();
    assert_eq!(
        sqlite_versions(&store.connection.lock().unwrap()),
        (data, schema + 1)
    );
    assert_eq!(store.load_intents(&id).unwrap().submissions, [expected]);
    assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[test]
fn vacuum_schema_cookie_invalidates_renumbered_rowids() {
    let root = tempdir().unwrap();
    let (mut store, id) = store_with_session(root.path());
    let first = seed_submission(&mut store, &id, "first");
    let second = seed_submission(&mut store, &id, "second");
    // SQLite preserves rowids of the indexed product table today. Use an
    // unindexed copy with holes so VACUUM really reuses the first row's key.
    store
        .connection
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TABLE unindexed AS SELECT * FROM submissions ORDER BY rowid;
         UPDATE unindexed SET rowid=-rowid;
         UPDATE unindexed SET rowid=-2*rowid;
         DROP TABLE submissions;
         ALTER TABLE unindexed RENAME TO submissions;",
        )
        .unwrap();
    let rowid = |store: &ProductStore, command: &str| {
        store
            .connection
            .lock()
            .unwrap()
            .query_row(
                "SELECT rowid FROM submissions WHERE command_id=?1",
                [command],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(rowid(&store, "first"), 2);
    assert_eq!(rowid(&store, "second"), 4);
    assert_eq!(
        store.load_intents(&id).unwrap().submissions,
        [first.clone(), second.clone()]
    );
    let (data, schema) = sqlite_versions(&store.connection.lock().unwrap());
    store
        .connection
        .lock()
        .unwrap()
        .execute_batch("VACUUM")
        .unwrap();
    assert_eq!(
        sqlite_versions(&store.connection.lock().unwrap()),
        (data, schema + 1)
    );
    assert_eq!(rowid(&store, "second"), 2);
    assert_eq!(
        store.load_intents(&id).unwrap().submissions,
        [first, second]
    );
}

fn seed_submission(store: &mut ProductStore, id: &str, command: &str) -> Submission {
    let submission = Submission {
        command_id: command.into(),
        kind: SubmissionKind::RootStart,
        queue_item_id: "item".into(),
        queue_item_revision: 1,
        target_turn_id: None,
        canonical_command: format!("prompt for {command}"),
        submitted_at_ms: 42,
    };
    store.write_submission(id, &submission).unwrap();
    submission
}

fn submission_body_reads(
    connection: &mut Connection,
) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let reads = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&reads);
    connection
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Read {
                    table_name: "submissions",
                    column_name: "canonical_command"
                }
            ) {
                count.fetch_add(1, Ordering::Relaxed);
            }
            Authorization::Allow
        }))
        .unwrap();
    reads
}

fn sqlite_versions(connection: &Connection) -> (i64, i64) {
    (
        connection
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .unwrap(),
        connection
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .unwrap(),
    )
}

#[test]
fn intents_round_trip_by_session() {
    let root = tempdir().unwrap();
    let (mut store, session) = store_with_session(root.path());
    let submission = Submission {
        command_id: "cmd-1".to_owned(),
        kind: SubmissionKind::RootStart,
        queue_item_id: "item-1".to_owned(),
        queue_item_revision: 2,
        target_turn_id: None,
        canonical_command: "{\"prompt\":\"hi\"}".to_owned(),
        submitted_at_ms: 1_234,
    };
    store.write_submission(&session, &submission).unwrap();
    store.write_submission(&session, &submission).unwrap();
    let conflicting = Submission {
        canonical_command: "other".to_owned(),
        ..submission.clone()
    };
    assert!(store.write_submission(&session, &conflicting).is_err());
    let request = WorkflowRequest {
        operation_id: "plak:compact:1".to_owned(),
        kind: SessionWorkflowKind::Compact(ProductCompactReason::Manual),
        source_locator: SessionLocator::new(
            uuid(1).parse().unwrap(),
            uuid(2).parse().unwrap(),
            uuid(3).parse().unwrap(),
        ),
    };
    store.write_workflow_request(&session, &request).unwrap();
    store.write_workflow_request(&session, &request).unwrap();
    write_import_intents(
        &store.connection.lock().unwrap(),
        &session,
        &[TranscriptRow::user("carried")],
    )
    .unwrap();
    let notice = OperatorNotice {
        notice_id: "n-1".to_owned(),
        anchor: 4,
        ordinal: 0,
        row: TranscriptRow::warning(NoticeScope::Queue, "compaction did not start"),
    };
    insert_notice(&store.connection.lock().unwrap(), &session, &notice).unwrap();
    store
        .write_wake_suppression(
            &session,
            &AnchoredIntent {
                anchor: 4,
                ordinal: 1,
                value: (),
            },
        )
        .unwrap();
    let pause = AnchoredIntent {
        anchor: 5,
        ordinal: 0,
        value: HostPauseCause::WakePreflightFailed {
            reason: "tree store unavailable".to_owned(),
        },
    };
    store.write_pause_cause(&session, &pause).unwrap();
    let intents = store.load_intents(&session).unwrap();
    assert_eq!(intents.submissions, vec![submission]);
    assert_eq!(intents.workflow_requests, vec![request]);
    assert_eq!(intents.notices.len(), 2);
    assert_eq!(intents.notices[0].anchor, 0);
    assert_eq!(intents.notices[1], notice);
    assert_eq!(intents.wake_suppressions.len(), 1);
    assert_eq!(intents.pause_causes, vec![pause]);
    let mut record = store.load(&session).unwrap();
    store
        .discard_submission(&mut record, "cmd-1", None)
        .unwrap();
    store
        .commit_projection_views(
            &session,
            &ViewWrites::between(&SessionViews::empty(), &views_at(0, &[])),
            &views_at(0, &[]).state,
        )
        .unwrap();
    let notices = store.withdraw_unadmitted_workflows(&mut record).unwrap();
    assert_eq!(notices.len(), 1);
    let intents = store.load_intents(&session).unwrap();
    assert!(intents.submissions.is_empty() && intents.workflow_requests.is_empty());
    assert_eq!(intents.notices.len(), 3);
    assert_eq!(
        store.withdraw_unadmitted_workflows(&mut record).unwrap(),
        [] as [TranscriptRow; 0]
    );
}

/// Spec 02 §2.6: the counters are views. The live record's counters are
/// display state; load and listing read only the committed views.
#[test]
fn counters_load_and_list_only_from_committed_views() {
    let root = tempdir().unwrap();
    let mut store = ProductStore::open(&PlakPaths::explicit(root.path().join("p"))).unwrap();
    let mut session = SessionRecord::new(PathBuf::from("/work"));
    session.root_turn_count = 9;
    session.tool_call_count = 9;
    session.compaction_count = 9;
    store.commit(&mut session).unwrap();
    let counters = |record: &SessionRecord| {
        (
            record.root_turn_count,
            record.tool_call_count,
            record.compaction_count,
        )
    };
    assert_eq!(counters(&store.load(&session.id).unwrap()), (0, 0, 0));
    let views = views_at(2, &[(1, TranscriptRow::user("hello"))]);
    store
        .commit_projection_views(
            &session.id,
            &writes(&SessionViews::empty(), &views),
            &views.state,
        )
        .unwrap();
    assert_eq!(counters(&store.load(&session.id).unwrap()), (2, 1, 0));
    let listed = store.list_for_workspace(Path::new("/work")).unwrap();
    assert_eq!(counters(&listed[0]), (2, 1, 0));
}

#[test]
fn a_projection_commits_by_cursor_cas_and_a_stale_applier_changes_nothing() {
    let root = tempdir().unwrap();
    let (mut store, session) = store_with_session(root.path());
    assert_eq!(store.load_views(&session).unwrap(), None);
    let empty = SessionViews::empty();
    let first = views_at(
        2,
        &[
            (1, TranscriptRow::user("hello")),
            (2, TranscriptRow::assistant("hi")),
        ],
    );
    assert_eq!(
        store
            .commit_projection_views(&session, &writes(&empty, &first), &first.state)
            .unwrap(),
        ProjectionCommit::Applied
    );
    assert_eq!(store.load_views(&session).unwrap().as_ref(), Some(&first));
    // A concurrent applier that read the empty cursor loses the CAS.
    let other = views_at(1, &[(1, TranscriptRow::user("stale"))]);
    assert_eq!(
        store
            .commit_projection_views(&session, &writes(&empty, &other), &other.state)
            .unwrap(),
        ProjectionCommit::CursorMoved
    );
    let mut second = views_at(3, &[(3, TranscriptRow::assistant("more"))]);
    second.rows.insert(
        RowKey::new(2, Lane::Runtime, 0),
        TranscriptRow::assistant("hi"),
    );
    assert_eq!(
        store
            .commit_projection_views(&session, &writes(&first, &second), &second.state)
            .unwrap(),
        ProjectionCommit::Applied
    );
    assert_eq!(store.load_views(&session).unwrap(), Some(second.clone()));
    // Deleting the views is always safe; a rebuild from empty writes the
    // same views.
    store.delete_views(&session).unwrap();
    assert_eq!(store.load_views(&session).unwrap(), None);
    store
        .commit_projection_views(&session, &writes(&empty, &second), &second.state)
        .unwrap();
    assert_eq!(store.load_views(&session).unwrap(), Some(second));
}

/// Spec 02 §2.6: nothing but the projector writes views. Every statement
/// that writes a view table lives in the shared product view codec, behind
/// `commit_projection_views` and `delete_views`.
#[test]
fn only_the_projector_commit_writes_view_tables() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let own = manifest.join("../../crates/hosting/plakd-core/src/hosted/product/views.rs");
    let own_tests = manifest.join("src/store/views/tests.rs");
    let offline_source_fixture = manifest.join("src/store_cut/tests.rs");
    let mut offenders = Vec::new();
    let mut stack = vec![
        manifest.join("src"),
        manifest.join("../../crates/hosting/plakd-core/src"),
    ];
    while let Some(path) = stack.pop() {
        if path.is_dir() {
            for entry in std::fs::read_dir(&path).unwrap() {
                stack.push(entry.unwrap().path());
            }
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs")
            || path.canonicalize().unwrap() == own.canonicalize().unwrap()
            || path == own_tests
            || path == offline_source_fixture
        {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for table in [
            "transcript_rows",
            "session_views",
            "projector_cursors",
            "session_call_views",
            "session_open_turn_views",
            "session_process_views",
        ] {
            for verb in ["INSERT INTO ", "UPDATE ", "DELETE FROM ", "REPLACE INTO "] {
                if text.contains(&format!("{verb}{table}")) {
                    offenders.push(format!("{}: {verb}{table}", path.display()));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "view writers outside the projector commit: {offenders:?}"
    );
}

/// The host writes the root's loss intents at the applied cursor,
/// each after the host intents already there.
#[test]
fn root_loss_intents_are_written_at_the_applied_cursor_in_order() {
    use crate::hosted::sessions::projector::{
        RootContinuation, RootContinuationCause, RootContinuationDecision, RootInterrupt,
        RootInterruptCause, RootLossIntent, RootStopAnchor,
    };
    let root = tempdir().unwrap();
    let (mut store, session) = store_with_session(root.path());
    let anchor = RootStopAnchor::Turn {
        turn_id: "turn-1".to_owned(),
    };
    let interrupt = RootLossIntent::Interrupt(RootInterrupt {
        anchor: anchor.clone(),
        cause: RootInterruptCause::OwnerLost,
    });
    assert!(
        !store
            .write_root_loss(&session, &interrupt, Some(1))
            .unwrap()
    );
    assert!(
        store
            .write_root_loss(&session, &interrupt, Some(0))
            .unwrap()
    );
    store
        .write_root_loss_at_cursor(
            &session,
            &RootLossIntent::Continuation(RootContinuation {
                anchor,
                host_generation: 1,
                cause: RootContinuationCause::OwnerLost,
                round: 1,
                decided_at_ms: 1,
                decision: RootContinuationDecision::NewTurn {
                    command_id: "plak:resume-loss:root:x".to_owned(),
                    withdrawn: Vec::new(),
                },
            }),
        )
        .unwrap();
    let intents = store.load_intents(&session).unwrap();
    assert_eq!(
        (
            intents.root_interrupts[0].anchor,
            intents.root_interrupts[0].ordinal
        ),
        (0, 0)
    );
    assert_eq!(
        (
            intents.root_continuations[0].anchor,
            intents.root_continuations[0].ordinal
        ),
        (0, 1)
    );
}

/// The root interrupt cause and continuation decision of a virtual tree are
/// host intents that no flow writes before the recovery switch: they round
/// trip, and a malformed row refuses the load.
#[test]
fn root_interrupt_and_continuation_intents_round_trip_and_refuse_malformed_rows() {
    use crate::hosted::sessions::projector::{
        RootContinuation, RootContinuationCause, RootContinuationDecision, RootInterrupt,
        RootInterruptCause, RootStopAnchor,
    };
    let root = tempdir().unwrap();
    let (mut store, session) = store_with_session(root.path());
    assert_eq!(host_intent_kinds(&store, &session), [] as [String; 0]);
    let interrupt = AnchoredIntent {
        anchor: 3,
        ordinal: 0,
        value: RootInterrupt {
            anchor: RootStopAnchor::Turn {
                turn_id: "turn-1".to_owned(),
            },
            cause: RootInterruptCause::OwnerLost,
        },
    };
    let continuation = AnchoredIntent {
        anchor: 3,
        ordinal: 1,
        value: RootContinuation {
            anchor: RootStopAnchor::Turn {
                turn_id: "turn-1".to_owned(),
            },
            host_generation: 2,
            cause: RootContinuationCause::OwnerLost,
            round: 1,
            decided_at_ms: 1_790_000_000_000,
            decision: RootContinuationDecision::NewTurn {
                command_id: "plak:continue:1".to_owned(),
                withdrawn: vec!["cmd-1".to_owned()],
            },
        },
    };
    store.write_root_interrupt(&session, &interrupt).unwrap();
    store
        .write_root_continuation(&session, &continuation)
        .unwrap();
    let intents = store.load_intents(&session).unwrap();
    assert_eq!(intents.root_interrupts, vec![interrupt.clone()]);
    assert_eq!(intents.root_continuations, vec![continuation.clone()]);
    // Readers ignore them until their step: the record loads unchanged.
    assert_eq!(
        store.load(&session).unwrap().queue_drain_state,
        crate::hosted::sessions::QueueDrainState::LiveAutoDrain
    );

    let mut incoherent = continuation.clone();
    incoherent.ordinal = 2;
    incoherent.value.round = 0;
    assert!(
        store
            .write_root_continuation(&session, &incoherent)
            .is_err()
    );
    let mut repeated = continuation;
    repeated.ordinal = 3;
    repeated.value.decision = RootContinuationDecision::NewTurn {
        command_id: "cmd-1".to_owned(),
        withdrawn: vec!["cmd-1".to_owned()],
    };
    assert!(store.write_root_continuation(&session, &repeated).is_err());
    let mut empty = interrupt;
    empty.ordinal = 4;
    empty.value.anchor = RootStopAnchor::Command {
        command_id: String::new(),
    };
    assert!(store.write_root_interrupt(&session, &empty).is_err());

    for (kind, value) in [
        (
            "interrupt_cause",
            r#"{"anchor":{"turn":{"turn_id":"t"}},"cause":"parent"}"#,
        ),
        ("interrupt_cause", r#"{"anchor":{"turn":{"turn_id":"t"}}}"#),
        (
            "continuation_decision",
            r#"{"anchor":{"turn":{"turn_id":"t"}},"host_generation":1,"cause":"stopped","round":1,"decided_at_ms":0,"decision":{"resubmit":{"command_id":"c"}}}"#,
        ),
    ] {
        store
            .connection.lock().unwrap()
            .execute(
                "INSERT INTO host_intents(session_id,kind,anchor,ordinal,value) VALUES(?1,?2,9,0,?3)",
                params![session, kind, value],
            )
            .unwrap();
        assert!(store.load_intents(&session).is_err(), "{kind} {value}");
        store
            .connection
            .lock()
            .unwrap()
            .execute("DELETE FROM host_intents WHERE anchor=9", [])
            .unwrap();
    }
    assert!(store.load_intents(&session).is_ok());
}

fn host_intent_kinds(store: &ProductStore, session: &str) -> Vec<String> {
    let connection = store.connection.lock().unwrap();
    let mut statement = connection
        .prepare("SELECT kind FROM host_intents WHERE session_id=?1 ORDER BY kind")
        .unwrap();
    statement
        .query_map([session], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// A switch request (decoded today; live succession writes it) round trips
/// with its pending snapshot bytes, and a corrupt selection refuses the
/// load.
#[test]
fn a_switch_request_round_trips_and_a_corrupt_selection_refuses_the_load() {
    use crate::hosted::sessions::{RebindSelection, RootProfile, SwitchSelection};
    let root = tempdir().unwrap();
    let (mut store, session) = store_with_session(root.path());
    let snapshot = crate::orchestration::epoch::OrchestrationSnapshot::freeze(
        crate::orchestration::epoch::RosterInput::unpinned("gpt-5.6-sol"),
    );
    let request = WorkflowRequest {
        operation_id: "plak:switch:one".to_owned(),
        source_locator: SessionLocator::new(
            uuid(1).parse().unwrap(),
            uuid(2).parse().unwrap(),
            uuid(3).parse().unwrap(),
        ),
        kind: SessionWorkflowKind::Switch(Box::new(SwitchSelection {
            rebind: RebindSelection {
                provider: "codex".to_owned(),
                account: "codex".to_owned(),
                model: "gpt-5.6-sol".to_owned(),
                effort: Some("high".to_owned()),
                composition: crate::product_config::ProductCompositionSelection::FollowCatalog,
                target_selection: crate::product_config::ProductTargetSelection::Native,
                protocol: "responses".to_owned(),
                route: "codex:oauth:responses".to_owned(),
                requested_model: "gpt-5.6-sol".to_owned(),
                selected_configuration: "{}".to_owned(),
                effective_configuration: "{}".to_owned(),
                account_binding: "{}".to_owned(),
                own_tree: Some(RootProfile::default()),
                account_choices: None,
            },
            profile: "codex-default".to_owned(),
            root: RootProfile {
                root_template: Some("codex-default-lead".to_owned()),
                working_set: vec!["codex-default-worker".to_owned()],
            },
            roster_digest: snapshot.digest.clone(),
            pending_snapshot: Some(serde_json::to_string(&snapshot).unwrap()),
        })),
    };
    store.write_workflow_request(&session, &request).unwrap();
    assert_eq!(
        store.load_intents(&session).unwrap().workflow_requests,
        vec![request]
    );
    store
        .connection
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_requests SET selection=json_set(selection,'$.roster_digest',?1)",
            ["0".repeat(64)],
        )
        .unwrap();
    assert!(store.load_intents(&session).is_err());
}

/// A process row as a build before the escaped-command redaction stored it:
/// the runtime's displayed command, newlines escaped, through the subject
/// bound alone, so the heredoc's token on its own line was kept.
fn stale_process_row() -> TranscriptRow {
    use plakous_host_protocol::views::transcript::{ProcessNotice, ProcessOutcome};
    TranscriptRow::Process(ProcessNotice {
        job_id: "p1".to_owned(),
        outcome: ProcessOutcome::Exited { code: Some(0) },
        duration_ms: Some(5),
        subject: Some(
            "gh auth login --with-token <<EOF\\nghp_abcdefghijklmnopqrstuvwxyz0123\\nEOF"
                .to_owned(),
        ),
    })
}

fn stored_rows(paths: &PlakPaths) -> Vec<(i64, String)> {
    let connection = Connection::open(paths.product_database()).unwrap();
    let mut statement = connection
        .prepare("SELECT anchor,row FROM transcript_rows ORDER BY anchor")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Rows an older bound stored (whatever build wrote them, whenever) are
/// shown as this build bounds them, by a writable load and a read-only
/// inspection alike; the stored rows are not written.
#[test]
fn rows_an_older_bound_stored_are_redacted_on_read() {
    use super::super::transcript_history::{body_mut, read};

    let root = tempdir().unwrap();
    let paths = PlakPaths::explicit(root.path().join("p"));
    let (mut store, session) = store_with_session(root.path());
    let stale = views_at(2, &[(2, stale_process_row())]);
    store
        .commit_projection_views(
            &session,
            &writes(&SessionViews::empty(), &stale),
            &stale.state,
        )
        .unwrap();
    let stored = stored_rows(&paths);
    assert!(stored[0].1.contains("ghp_"));

    let loaded = store.load(&session).unwrap();
    assert!(!format!("{:?}", loaded.transcript).contains("ghp_"));
    drop(store);
    let rendered = loaded.transcript.items();
    let mut expected = rendered[0].row.clone();
    read(&paths, &session, |history| {
        assert!(
            history.items(0, None)? == rendered,
            "history must use restore-time redaction"
        );
        assert!(
            history.row(rendered[0].key)? == expected,
            "row reads must use restore-time redaction"
        );
        assert_eq!(
            history.totals(0, None)?.bytes,
            body_mut(&mut expected).unwrap().len() as u64
        );
        Ok(())
    })
    .unwrap();
    let inspected = ProductStore::inspect_session_read_only(&paths, &session).unwrap();
    assert!(!format!("{:?}", inspected.transcript).contains("ghp_"));
    assert_eq!(stored_rows(&paths), stored);
}

/// A directory row's locator is its views' head once a face projected it, so
/// a head branch that moved is the one whose holder is named; before that it
/// is the record's.
#[test]
fn a_directory_rows_locator_is_its_views_head_once_projected() {
    let root = tempdir().unwrap();
    let paths = PlakPaths::explicit(root.path().join("home"));
    let workspace = root.path().join("w");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut store = ProductStore::open(&paths).unwrap();
    let locator = |n: u8| -> SessionLocator {
        format!(
            "00000000-0000-4000-8000-0000000000a1/00000000-0000-4000-8000-0000000000b{n}/00000000-0000-4000-8000-0000000000c{n}"
        )
        .parse()
        .unwrap()
    };
    let mut record = SessionRecord::new(workspace);
    record.plakous_locator = Some(locator(1));
    store.commit(&mut record).unwrap();
    assert_eq!(store.directory(None).unwrap()[0].locator, Some(locator(1)));
    store
        .connection.lock().unwrap()
        .execute(
            "INSERT INTO session_views(session_id,head_locator,root_turn_count,tool_call_count,compaction_count,state) VALUES(?1,?2,0,0,0,'{}')",
            (&record.id, locator(2).to_string()),
        )
        .unwrap();
    assert_eq!(store.directory(None).unwrap()[0].locator, Some(locator(2)));
}
