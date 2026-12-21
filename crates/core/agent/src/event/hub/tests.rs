#![allow(clippy::expect_used, reason = "unit tests may assert directly")]

use uuid::Uuid;

use super::*;
use crate::event::hub::subscription::*;
use crate::event::projection::*;
use crate::event::test_support::*;
use crate::event::types::*;
use crate::{AgentErrorKind, TurnUsage};

#[test]
fn attach_starts_at_the_current_epoch() -> TestResult {
    let fixture = fixture_with_run(4, 8, 64 * 1024)?;
    let content = fixture.hub.attach(ViewRequest::content())?;
    assert_eq!(
        content.snapshot().cursor().run_id(),
        RunId::try_from(Uuid::from_u128(4))?
    );
    assert_eq!(
        content.snapshot().cursor().sequence(),
        EventSequence::INITIAL
    );
    assert_eq!(content.snapshot().turns(), []);
    assert_eq!(content.snapshot().pending_effect_decisions(), []);
    let metadata = fixture.hub.attach(ViewRequest::metadata())?;
    assert_eq!(content.snapshot().turns(), metadata.snapshot().turns());
    Ok(())
}

#[tokio::test]
async fn failed_terminal_observation_frees_the_only_running_slot() -> TestResult {
    let fixture = fixture(1, 64 * 1024)?;
    publish_started(&fixture)?;
    let pipeline = EventPipeline::new(fixture.hub.clone());
    let (before, mut stale_tail) = fixture.hub.attach(ViewRequest::metadata())?.into_parts();
    // An attempt-scoped terminal is rejected without exhausting the ID source.
    pipeline.observe(
        EventContext::attempt(fixture.turn_id, fixture.attempt_id),
        AgentEventKind::TurnCompleted {
            usage: TurnUsage::default(),
        },
    );
    let (after, mut fresh_tail) = fixture.hub.attach(ViewRequest::metadata())?.into_parts();
    assert!(after.cursor().sequence() > before.cursor().sequence());
    assert_eq!(after.turns(), []);
    assert_eq!(
        stale_tail.recv().await,
        Err(SubscriptionEnd::SubscriberLagged {
            last_delivered: before.cursor(),
            next_available: EventSequence(after.cursor().sequence().get() + 1),
        })
    );
    let ResumeOutcome::RangeUnavailable(resumed) = fixture
        .hub
        .resume(before.cursor(), ViewRequest::metadata())?
    else {
        panic!("resuming across an unpublished terminal must require a fresh snapshot");
    };
    assert_eq!(resumed.snapshot().turns(), []);
    assert_eq!(resumed.snapshot().cursor(), after.cursor());
    {
        let state = lock(&fixture.hub.inner.state);
        assert!(state.turn_parents.is_empty());
        assert!(state.attempt_parents.is_empty());
        assert!(state.turn_evicted_through.is_empty());
    }
    let next = TurnId::try_from(Uuid::from_u128(7))?;
    pipeline.publish(EventContext::turn(next), AgentEventKind::TurnStarted)?;
    let started = fresh_tail.recv().await?;
    let mut reducer = AgentViewReducer::from_snapshot(after);
    reducer.apply(&started)?;
    assert_eq!(reducer.snapshot().turns().len(), 1);
    assert_eq!(reducer.snapshot().turns()[0].turn_id(), next);
    assert_eq!(
        reducer.snapshot().turns()[0].state(),
        TurnViewState::Running
    );
    Ok(())
}

#[test]
fn rejected_event_preserves_projection_indexes_and_cursor_exactly() -> TestResult {
    let fixture = fixture(16, 256 * 1024)?;
    publish_started(&fixture)?;
    let before_snapshot = fixture.hub.attach(ViewRequest::metadata())?.snapshot;
    let before = {
        let state = lock(&fixture.hub.inner.state);
        (
            (
                state.branch_sequence,
                state.last_timestamp,
                state.retained.clone(),
                state.retained_bytes,
                state.closed,
                state.turn_parents.clone(),
                state.attempt_parents.clone(),
            ),
            (
                state.call_parents.clone(),
                state.completed_turn_parents.clone(),
                state.turn_evicted_through.clone(),
                state
                    .turn_subscribers
                    .iter()
                    .map(|(turn, entry)| (*turn, entry.count, entry.failure.borrow().clone()))
                    .collect::<Vec<_>>(),
                state.completed_turns.clone(),
                state.last_event,
            ),
        )
    };

    assert_eq!(
        fixture.hub.publish(
            EventContext::turn(fixture.turn_id),
            AgentEventKind::TurnStarted,
        ),
        Err(ViewError::InvalidEvent)
    );

    let after_snapshot = fixture.hub.attach(ViewRequest::metadata())?.snapshot;
    let after = {
        let state = lock(&fixture.hub.inner.state);
        (
            (
                state.branch_sequence,
                state.last_timestamp,
                state.retained.clone(),
                state.retained_bytes,
                state.closed,
                state.turn_parents.clone(),
                state.attempt_parents.clone(),
            ),
            (
                state.call_parents.clone(),
                state.completed_turn_parents.clone(),
                state.turn_evicted_through.clone(),
                state
                    .turn_subscribers
                    .iter()
                    .map(|(turn, entry)| (*turn, entry.count, entry.failure.borrow().clone()))
                    .collect::<Vec<_>>(),
                state.completed_turns.clone(),
                state.last_event,
            ),
        )
    };
    assert_eq!(after_snapshot, before_snapshot);
    assert_eq!(after, before);
    Ok(())
}

#[test]
fn predecessor_epoch_cursor_is_rejected_after_reopen() -> TestResult {
    let predecessor = fixture_with_run(4, 8, 64 * 1024)?;
    let cursor = predecessor
        .hub
        .attach(ViewRequest::metadata())?
        .snapshot()
        .cursor();
    let reopened = fixture_with_run(44, 8, 64 * 1024)?;

    assert_eq!(cursor.session_id(), reopened.hub.inner.session_id);
    assert_eq!(cursor.branch_id(), reopened.hub.inner.branch_id);
    assert_ne!(cursor.run_id(), reopened.hub.inner.run_id);
    assert!(matches!(
        reopened.hub.resume(cursor, ViewRequest::metadata()),
        Err(ViewError::IncompatibleCursor)
    ));
    Ok(())
}

#[tokio::test]
async fn retention_gap_requires_atomic_resnapshot() -> TestResult {
    let fixture = fixture(2, 64 * 1024)?;
    let request = ViewRequest::new(
        EventVisibility::Metadata,
        SubscriptionLimits::new(8, 64 * 1024)?,
    );
    let (initial, mut events) = fixture.hub.attach(request)?.into_parts();

    publish_started(&fixture)?;
    fixture.hub.publish(
        EventContext::attempt(fixture.turn_id, fixture.attempt_id),
        delta(b'a'),
    )?;
    fixture.hub.publish(
        EventContext::attempt(fixture.turn_id, fixture.attempt_id),
        delta(b'b'),
    )?;

    assert!(matches!(
        events.recv().await,
        Err(SubscriptionEnd::SubscriberLagged {
            last_delivered,
            next_available: EventSequence(3),
        }) if last_delivered == initial.cursor()
    ));

    let ResumeOutcome::RangeUnavailable(resync) = fixture.hub.resume(initial.cursor(), request)?
    else {
        return Err("evicted cursor unexpectedly replayed".into());
    };
    let fresh = fixture.hub.attach(request)?;
    assert_eq!(resync.snapshot(), fresh.snapshot());
    assert_eq!(resync.snapshot().cursor().sequence(), EventSequence(4));
    Ok(())
}

#[tokio::test]
async fn droppable_loss_advances_cursor_then_fresh_snapshot_resyncs() -> TestResult {
    let fixture = fixture(16, 64 * 1024)?;
    publish_started(&fixture)?;
    let request = ViewRequest::new(
        EventVisibility::Metadata,
        SubscriptionLimits::new(1, 64 * 1024)?,
    );
    let (snapshot, mut events) = fixture.hub.attach(request)?.into_parts();
    let mut reducer = AgentViewReducer::from_snapshot(snapshot);

    fixture.hub.publish(
        EventContext::attempt(fixture.turn_id, fixture.attempt_id),
        delta(b'a'),
    )?;
    fixture.hub.publish(
        EventContext::attempt(fixture.turn_id, fixture.attempt_id),
        delta(b'b'),
    )?;
    fixture.hub.publish(
        EventContext::turn(fixture.turn_id),
        AgentEventKind::TurnCompleted {
            usage: TurnUsage::default(),
        },
    )?;

    let lost = events.recv_delivery().await?;
    let EventDelivery::Lost(range) = &lost else {
        return Err("subscriber pressure did not produce an explicit loss range".into());
    };
    assert_eq!(range.first(), EventSequence(3));
    assert_eq!(range.through(), EventSequence(4));
    assert_eq!(range.kind(), EventLossKind::ModelDelta);
    reducer.apply_delivery(&lost)?;
    reducer.apply_delivery(&events.recv_delivery().await?)?;
    assert!(reducer.snapshot().presentation_incomplete());
    assert_eq!(reducer.snapshot().cursor().sequence(), EventSequence(5));
    assert_eq!(reducer.snapshot().state(), AgentViewState::Running);
    assert_eq!(
        reducer.snapshot().turns()[0].state(),
        TurnViewState::Completed
    );

    let resynced = fixture.hub.attach(request)?;
    assert!(!resynced.snapshot().presentation_incomplete());
    assert_eq!(resynced.snapshot().cursor(), reducer.snapshot().cursor());
    assert_eq!(resynced.snapshot().turns(), reducer.snapshot().turns());
    Ok(())
}

fn publish_terminal_projection(pipeline: &EventPipeline, fixture: &Fixture) -> TestResult {
    pipeline.publish(
        EventContext::turn(fixture.turn_id),
        AgentEventKind::TurnStarted,
    )?;
    pipeline.publish(
        EventContext::attempt(fixture.turn_id, fixture.attempt_id),
        AgentEventKind::ModelStarted,
    )?;
    pipeline.publish(
        EventContext::turn(fixture.turn_id),
        AgentEventKind::TurnCompleted {
            usage: TurnUsage::default(),
        },
    )?;
    Ok(())
}

#[tokio::test]
async fn turn_delivery_reports_droppable_loss_without_claiming_filtered_events() -> TestResult {
    let fixture = fixture(16, 64 * 1024)?;
    publish_started(&fixture)?;
    let mut events = fixture
        .hub
        .turn_events(fixture.turn_id, SubscriptionLimits::new(1, 64 * 1024)?)?;
    for byte in *b"ab" {
        fixture.hub.publish(
            EventContext::attempt(fixture.turn_id, fixture.attempt_id),
            delta(byte),
        )?;
    }
    fixture.hub.publish(
        EventContext::turn(fixture.turn_id),
        AgentEventKind::TurnCompleted {
            usage: TurnUsage::default(),
        },
    )?;
    let EventDelivery::Lost(lost) = events.recv_delivery().await? else {
        return Err("missing explicit turn loss".into());
    };
    assert_eq!(lost.first(), EventSequence(3));
    assert_eq!(lost.through(), EventSequence(4));
    let EventDelivery::Event(terminal) = events.recv_delivery().await? else {
        return Err("terminal was dropped".into());
    };
    assert!(matches!(
        terminal.kind(),
        AgentEventKind::TurnCompleted { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn dropped_subscriber_does_not_change_terminal_projection() -> TestResult {
    let fixture = fixture(8, 64 * 1024)?;
    let pipeline = EventPipeline::new(fixture.hub.clone());
    let attachment = fixture.hub.attach(ViewRequest::content())?;
    drop(attachment);

    publish_terminal_projection(&pipeline, &fixture)?;
    let snapshot = fixture.hub.attach(ViewRequest::content())?;
    assert_eq!(
        snapshot.snapshot().turns()[0].state(),
        TurnViewState::Completed
    );
    assert_eq!(snapshot.snapshot().cursor().sequence(), EventSequence(3));
    Ok(())
}

#[test]
fn retained_suffix_starts_at_the_requested_sequence_after_eviction() -> TestResult {
    let fixture = fixture(4, 256 * 1024)?;
    publish_started(&fixture)?;
    let context = EventContext::attempt(fixture.turn_id, fixture.attempt_id);
    for byte in 0..6 {
        fixture.hub.publish(context, delta(byte))?;
    }
    let state = lock(&fixture.hub.inner.state);
    let sequences = |from| {
        state
            .retained_from(from)
            .map(|event| event.branch_sequence.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(sequences(0), [5, 6, 7, 8]);
    assert_eq!(sequences(6), [6, 7, 8]);
    assert_eq!(sequences(8), [8]);
    assert_eq!(sequences(9), [] as [u64; 0]);
    Ok(())
}

#[tokio::test]
async fn attachment_racing_publication_has_one_contiguous_snapshot_tail() -> TestResult {
    let fixture = fixture(16, 256 * 1024)?;
    let pipeline = EventPipeline::new(fixture.hub.clone());
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let hub = fixture.hub.clone();
    let attach_barrier = Arc::clone(&barrier);
    let attaching = std::thread::spawn(move || {
        attach_barrier.wait();
        hub.attach(ViewRequest::metadata())
    });
    barrier.wait();
    pipeline.publish(
        EventContext::turn(fixture.turn_id),
        AgentEventKind::TurnStarted,
    )?;
    let (snapshot, mut events) = attaching
        .join()
        .expect("attachment thread panicked")?
        .into_parts();
    assert!(snapshot.cursor().sequence().get() <= 1);
    let mut reducer = AgentViewReducer::from_snapshot(snapshot);
    pipeline.close()?;
    loop {
        match events.recv().await {
            Ok(event) => reducer.apply(&event)?,
            Err(SubscriptionEnd::AgentClosed { last_delivered }) => {
                assert_eq!(last_delivered, reducer.snapshot().cursor());
                break;
            }
            Err(error) => return Err(error.into()),
        }
    }
    assert_eq!(reducer.snapshot().cursor().sequence().get(), 2);
    assert_eq!(reducer.snapshot().state(), AgentViewState::Closed);
    assert_eq!(reducer.snapshot().turns().len(), 1);
    Ok(())
}

#[test]
fn publication_in_progress_linearizes_before_competing_close() -> TestResult {
    let fixture = fixture(16, 256 * 1024)?;
    let pipeline = EventPipeline::new(fixture.hub.clone());
    let publishing = pipeline.clone();
    let closing = pipeline.clone();
    let turn_id = fixture.turn_id;
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let publication = std::thread::spawn(move || {
        publishing.publish_with(EventContext::turn(turn_id), |_| {
            entered_tx.send(()).expect("test observer disappeared");
            release_rx.recv().expect("test release disappeared");
            AgentEventKind::TurnStarted
        })
    });
    entered_rx.recv()?;
    let close = std::thread::spawn(move || closing.close());
    release_tx.send(())?;
    let published = publication.join().expect("publication thread panicked")?;
    close.join().expect("close thread panicked")?;
    assert_eq!(published.branch_sequence().get(), 1);
    let before = fixture.hub.attach(ViewRequest::metadata())?.into_parts().0;
    assert_eq!(before.cursor().sequence().get(), 2);
    assert_eq!(before.state(), AgentViewState::Closed);
    assert_eq!(
        pipeline
            .publish(EventContext::turn(turn_id), AgentEventKind::TurnStarted)
            .expect_err("closed pipeline accepted publication")
            .kind(),
        AgentErrorKind::Shutdown
    );
    pipeline.close()?;
    assert_eq!(
        fixture.hub.attach(ViewRequest::metadata())?.into_parts().0,
        before
    );
    Ok(())
}
