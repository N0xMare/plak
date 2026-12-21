use super::*;
use crate::event::test_support::*;
use crate::event::{EventContext, EventPipeline, TurnEventError, TurnEvents};
use futures_util::FutureExt;
use uuid::Uuid;

fn next_ready(stream: &mut TurnEvents) -> TestResult<Arc<AgentEvent>> {
    Ok(stream
        .recv()
        .now_or_never()
        .ok_or("missing published event")??)
}

#[test]
fn turn_events_survive_the_terminal_fence_window() -> TestResult {
    let fixture = fixture_with_ids(4, 8, 64 * 1024, 17_000)?;
    let events = EventPipeline::new(fixture.hub.clone());
    let limits = SubscriptionLimits::new(4, 64 * 1024)?;
    let terminal = || AgentEventKind::TurnCompleted {
        usage: TurnUsage::default(),
    };
    let turn = |n| TurnId::try_from(Uuid::from_u128(n));
    for n in (1..=8193).rev() {
        let id = turn(n)?;
        let mut stream = fixture.hub.turn_events(id, limits)?;
        events.observe(EventContext::turn(id), AgentEventKind::TurnStarted);
        events.observe(EventContext::turn(id), terminal());
        assert!(matches!(
            next_ready(&mut stream)?.kind(),
            AgentEventKind::TurnStarted
        ));
        assert!(matches!(
            next_ready(&mut stream)?.kind(),
            AgentEventKind::TurnCompleted { .. }
        ));
        assert!(matches!(
            stream.recv().now_or_never(),
            Some(Err(TurnEventError::Closed))
        ));
    }
    // Ordered by completion, not by the numeric value of the ID.
    assert!(
        events
            .publish(EventContext::turn(turn(8192)?), terminal())
            .is_err()
    );
    events.publish(EventContext::turn(turn(8193)?), AgentEventKind::TurnStarted)?;
    Ok(())
}

#[test]
fn more_than_8192_calls_complete_in_one_turn_and_retain_duplicate_protection() -> TestResult {
    let fixture = fixture_with_ids(4, 8, 64 * 1024, 17_000)?;
    publish_started(&fixture)?;
    let digest = Digest::sha256(plakous_model::DigestDomain::Snapshot, 1, &[b"audit"])?;
    let identity = ToolAuditIdentity {
        canonical_name: ToolName::new("probe")?,
        exposed_name: None,
        exposure_map_digest: None,
        registered_tool_id: RegisteredToolId::new("probe")?,
        executor_id: ToolExecutorId::new("probe")?,
        definition_digest: digest,
        schema_digest: digest,
        effect_metadata_digest: digest,
        argument_limits_digest: digest,
    };
    let start = || AgentEventKind::ToolStarted {
        identity: identity.clone(),
        lineage: ToolCallerLineageView::direct(),
        observation: None,
    };
    let context = |n| -> TestResult<_> {
        Ok(EventContext::call(
            fixture.turn_id,
            fixture.attempt_id,
            CallId::try_from(Uuid::from_u128(n))?,
        ))
    };
    let mut stream = fixture
        .hub
        .turn_events(fixture.turn_id, SubscriptionLimits::new(4, 64 * 1024)?)?;
    let events = EventPipeline::new(fixture.hub.clone());
    for n in 1..=8193 {
        events.observe(context(n)?, start());
        events.observe(
            context(n)?,
            AgentEventKind::ToolCompleted {
                identity: identity.clone(),
                lineage: ToolCallerLineageView::direct(),
                observation: None,
            },
        );
        assert!(matches!(
            next_ready(&mut stream)?.kind(),
            AgentEventKind::ToolStarted { .. }
        ));
        assert!(matches!(
            next_ready(&mut stream)?.kind(),
            AgentEventKind::ToolCompleted { .. }
        ));
    }
    assert!(events.publish(context(1)?, start()).is_err());
    Ok(())
}

#[tokio::test]
async fn failed_terminal_observation_wakes_the_turn_without_closing_the_hub() -> TestResult {
    let fixture = fixture_with_ids(4, 8, 64 * 1024, 2)?;
    let events = EventPipeline::new(fixture.hub.clone());
    let mut stream = fixture
        .hub
        .turn_events(fixture.turn_id, SubscriptionLimits::new(4, 64 * 1024)?)?;
    let context = EventContext::turn(fixture.turn_id);
    events.publish(context, AgentEventKind::TurnStarted)?;
    stream.recv().await?;
    assert!(stream.recv().now_or_never().is_none());
    events.observe(
        context,
        AgentEventKind::TurnCompleted {
            usage: TurnUsage::default(),
        },
    );
    assert!(
        matches!(stream.recv().now_or_never(), Some(Err(TurnEventError::TerminalFailure { error })) if error.kind() == AgentErrorKind::Identity)
    );
    assert!(matches!(stream.recv().await, Err(TurnEventError::Closed)));
    Ok(())
}
