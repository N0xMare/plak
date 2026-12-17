//! Canonical state, topology and interpreter observations.

use super::{
    CanonicalHistory, ConversationView, InterpreterAcknowledgedBoundary, InterpreterAvailability,
    InterpreterObservation, InterpreterResetReason, MAX_ID_BYTES, OutputBoundRederived,
    RuntimeCanonicalState, RuntimeContextState, RuntimeTopology, StableRequestPrefix, StateError,
    WorkingProjection, bounded_text,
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

impl InterpreterObservation {
    /// Creates one validated closed observation.
    pub fn new(
        generation: u64,
        availability: InterpreterAvailability,
        reset_reason: Option<InterpreterResetReason>,
        affected_cell: Option<String>,
        last_acknowledged: Option<InterpreterAcknowledgedBoundary>,
    ) -> Result<Self, StateError> {
        if generation == 0
            || matches!(availability, InterpreterAvailability::Available) != reset_reason.is_none()
        {
            return Err(StateError::InvalidInterpreterObservation);
        }
        let affected_cell = affected_cell
            .map(|cell| bounded_text(cell, MAX_ID_BYTES, "interpreter affected cell"))
            .transpose()?;
        let cell_boundary = matches!(
            last_acknowledged,
            Some(
                InterpreterAcknowledgedBoundary::SourceAccepted
                    | InterpreterAcknowledgedBoundary::ChildResultAccepted
            )
        );
        let cell_consistent = cell_boundary == affected_cell.is_some()
            || matches!(availability, InterpreterAvailability::Reset)
                && last_acknowledged.is_none();
        let availability_consistent = match availability {
            InterpreterAvailability::Available => last_acknowledged
                .is_some_and(|boundary| !matches!(boundary, InterpreterAcknowledgedBoundary::Join)),
            InterpreterAvailability::Reset => true,
        };
        if !cell_consistent || !availability_consistent {
            return Err(StateError::InvalidInterpreterObservation);
        }
        Ok(Self {
            generation,
            availability,
            reset_reason,
            affected_cell,
            last_acknowledged,
        })
    }

    /// Last observed interpreter generation; reopening must not reuse it.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }
    /// Whether the observed external generation remains available.
    #[must_use]
    pub const fn availability(&self) -> InterpreterAvailability {
        self.availability
    }
    /// Why an unavailable interpreter generation was reset.
    #[must_use]
    pub const fn reset_reason(&self) -> Option<InterpreterResetReason> {
        self.reset_reason
    }
    /// Cell affected by the reset, without its source or evaluator state.
    #[must_use]
    pub fn affected_cell(&self) -> Option<&str> {
        self.affected_cell.as_deref()
    }
    /// Last external acknowledgement, not authority to replay the cell.
    #[must_use]
    pub const fn last_acknowledged(&self) -> Option<InterpreterAcknowledgedBoundary> {
        self.last_acknowledged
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
