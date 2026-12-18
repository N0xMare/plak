//! Canonical state and topology.

use super::{
    CanonicalHistory, ConversationView, OutputBoundRederived, RuntimeCanonicalState,
    RuntimeContextState, RuntimeTopology, StableRequestPrefix, StateError, WorkingProjection,
};

impl RuntimeTopology {
    pub(super) fn validate(self) -> Result<Self, StateError> {
        if self.line_generation == 0
            || (self.line_generation == 1 && self.line.as_uuid() != self.branch_id.as_uuid())
            || self.parent_checkpoint_id == Some(self.checkpoint_id)
            || self.fork.is_some_and(|fork| {
                fork.session_id == self.session_id
                    && fork.branch_id == self.branch_id
                    && fork.checkpoint_id == self.checkpoint_id
            })
        {
            return Err(StateError::InvalidTopology);
        }
        Ok(self)
    }
}

impl RuntimeCanonicalState {
    /// Captures exact canonical/model-visible reconstruction data.
    pub fn new(
        stable_prefix: StableRequestPrefix,
        history: CanonicalHistory,
        working: WorkingProjection,
        context: RuntimeContextState,
    ) -> Result<Self, StateError> {
        context.validate_history(&history)?;
        Ok(Self {
            stable_prefix,
            history,
            working,
            context,
        })
    }

    /// Returns the exact stable request prefix.
    #[must_use]
    pub const fn stable_prefix(&self) -> &StableRequestPrefix {
        &self.stable_prefix
    }

    /// Returns committed canonical history.
    #[must_use]
    pub const fn history(&self) -> &CanonicalHistory {
        &self.history
    }

    /// Returns the bounded working projection.
    #[must_use]
    pub const fn working(&self) -> &WorkingProjection {
        &self.working
    }

    /// Returns exact context/compaction facts.
    #[must_use]
    pub const fn context(&self) -> &RuntimeContextState {
        &self.context
    }

    /// Returns the exact committed-plus-working model-visible projection.
    #[must_use]
    pub fn projection(&self) -> ConversationView {
        ConversationView::from_shared(self.history.clone(), self.working.clone())
    }
}

impl OutputBoundRederived {
    /// The bound the session was created under.
    #[must_use]
    pub const fn previous(self) -> Option<std::num::NonZeroU32> {
        self.previous
    }

    /// The bound this reopen derived and will use.
    #[must_use]
    pub const fn current(self) -> Option<std::num::NonZeroU32> {
        self.current
    }
}
