//! Serialized observation publication.

use super::{
    AgentEvent, AgentEventKind, Arc, EventContext, EventHub, EventId, Mutex, PreparedAgentEvent,
    ViewError, lock,
};

use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::{AgentError, AgentErrorKind};

/// Bounded best-effort process-local observation publication.
#[derive(Clone)]
pub(crate) struct EventPipeline {
    hub: EventHub,
    publication: Arc<Mutex<()>>,
}

impl EventPipeline {
    pub(crate) fn new(hub: EventHub) -> Self {
        Self {
            hub,
            publication: Arc::new(Mutex::new(())),
        }
    }

    pub(crate) fn publish(
        &self,
        context: EventContext,
        kind: AgentEventKind,
    ) -> Result<Arc<AgentEvent>, AgentError> {
        let _publication = lock(&self.publication);
        self.publish_locked(context, kind)
    }

    fn publish_locked(
        &self,
        context: EventContext,
        kind: AgentEventKind,
    ) -> Result<Arc<AgentEvent>, AgentError> {
        let event_id = self.hub.reserve_event_id().map_err(pipeline_view_error)?;
        let prepared = self
            .hub
            .prepare_reserved(context, event_id, kind)
            .map_err(pipeline_view_error)?;
        self.publish_prepared_locked(prepared, false)
    }

    /// A missing structural event ends observation, not the authoritative turn,
    /// also when the embedder's clock or identity source panics for it.
    pub(crate) fn observe(&self, context: EventContext, kind: AgentEventKind) {
        let terminal = matches!(
            kind,
            AgentEventKind::TurnCompleted { .. } | AgentEventKind::TurnFailed { .. }
        );
        let publication = lock(&self.publication);
        let published = catch_unwind(AssertUnwindSafe(|| self.publish_locked(context, kind)));
        let published = published.unwrap_or_else(|_| {
            Err(AgentError::new(
                AgentErrorKind::Internal,
                "the source of an event's identity panicked",
            ))
        });
        if let Err(error) = published
            && let Some(turn) = context.turn_id
        {
            let mut state = lock(&self.hub.inner.state);
            let mut discontinuity = None;
            if !state.closed && terminal && state.view.retire_unpublished_turn(turn) {
                state.turn_parents.remove(&turn);
                state.attempt_parents.retain(|(owner, _), _| *owner != turn);
                state.call_parents.retain(|(owner, _, _), _| *owner != turn);
                state.turn_evicted_through.remove(&turn);
                // Retiring a turn without an event breaks contiguous replay;
                // advance the sequence and clear retention so existing tails
                // and resumed cursors reattach to a fresh snapshot.
                while let Some(evicted) = state.retained.pop_front() {
                    if let Some(turn_id) = evicted.turn_id
                        && (state
                            .view
                            .attach
                            .turns
                            .binary_search_by_key(
                                &turn_id,
                                crate::event::projection::TurnView::turn_id,
                            )
                            .is_ok()
                            || state.turn_subscribers.contains_key(&turn_id))
                    {
                        state
                            .turn_evicted_through
                            .entry(turn_id)
                            .and_modify(|sequence| {
                                *sequence = (*sequence).max(evicted.branch_sequence.0);
                            })
                            .or_insert(evicted.branch_sequence.0);
                    }
                }
                state.retained_bytes = 0;
                if let Some(next) = state.branch_sequence.checked_add(1) {
                    state.branch_sequence = next;
                    discontinuity = Some(next);
                } else {
                    state.closed = true;
                    discontinuity = Some(state.branch_sequence);
                }
            }
            let failure = state
                .turn_subscribers
                .get(&turn)
                .map(|subscribers| subscribers.failure.clone());
            drop(state);
            drop(publication);
            if let Some(failure) = failure {
                failure.send_replace(Some(error));
            }
            if let Some(sequence) = discontinuity {
                self.hub.inner.changed.send_replace(sequence);
            }
        }
    }

    pub(crate) fn publish_with(
        &self,
        context: EventContext,
        create: impl FnOnce(EventId) -> AgentEventKind,
    ) -> Result<Arc<AgentEvent>, AgentError> {
        let _publication = lock(&self.publication);
        let event_id = self.hub.reserve_event_id().map_err(pipeline_view_error)?;
        let prepared = self
            .hub
            .prepare_reserved(context, event_id, create(event_id))
            .map_err(pipeline_view_error)?;
        self.publish_prepared_locked(prepared, false)
    }

    pub(crate) fn close(&self) -> Result<(), AgentError> {
        let _publication = lock(&self.publication);
        if lock(&self.hub.inner.state).closed {
            return Ok(());
        }
        let prepared = self
            .hub
            .prepare_reserved(
                EventContext::agent(),
                self.hub.inner.close_event_id,
                AgentEventKind::AgentClosed,
            )
            .map_err(pipeline_view_error)?;
        self.publish_prepared_locked(prepared, true)?;
        Ok(())
    }

    fn publish_prepared_locked(
        &self,
        prepared: PreparedAgentEvent,
        closes: bool,
    ) -> Result<Arc<AgentEvent>, AgentError> {
        self.hub
            .publish_prepared(prepared, closes)
            .map_err(pipeline_view_error)
    }
}

fn pipeline_view_error(error: ViewError) -> AgentError {
    let kind = match error {
        ViewError::Identity => AgentErrorKind::Identity,
        ViewError::Closed => AgentErrorKind::Shutdown,
        ViewError::SubscriberLimit
        | ViewError::IncompatibleCursor
        | ViewError::CursorAhead
        | ViewError::InvalidEvent
        | ViewError::FenceSaturated => AgentErrorKind::Internal,
    };
    AgentError::new(kind, error.to_string())
}
