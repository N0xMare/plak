use super::{
    CheckpointId, Digest, DurableCommandDisposition, DurableCommandRecord, DurableOperationKind,
    DurableOperationRecord, DurableOperationState, DurableOperationTransition,
    MAX_DURABLE_OPERATION_TRANSITIONS, NonZeroU64, OperationStateClass, PROCESS_SESSION_ID_BYTES,
    PendingEffectDecisionState, ProcessSessionId, ProcessSessionOwnerGeneration,
    ReconstructiveComponent, RecoveryObligationKind, RuntimeComponentKind, RuntimeOperationRoot,
    RuntimeWorkingRoot, StateError, TurnId, expect_component, fmt, portable_id,
    validate_operation_transitions,
};

impl DurableCommandRecord {
    /// Creates one exact command/idempotency record.
    pub fn new(
        command_id: impl Into<String>,
        sequence: u64,
        turn_id: Option<TurnId>,
        binding: Digest,
        command: ReconstructiveComponent,
        disposition: DurableCommandDisposition,
        rejection_code: Option<String>,
    ) -> Result<Self, StateError> {
        if sequence == 0 {
            return Err(StateError::InvalidLedger);
        }
        expect_component(&command, RuntimeComponentKind::Command)?;
        let rejection_code = rejection_code
            .map(|code| portable_id(code, "command rejection code"))
            .transpose()?;
        if matches!(disposition, DurableCommandDisposition::Accepted) != rejection_code.is_none() {
            return Err(StateError::InvalidLedger);
        }
        Ok(Self {
            command_id: portable_id(command_id.into(), "command identity")?,
            sequence,
            turn_id,
            binding,
            command,
            disposition,
            rejection_code,
        })
    }

    /// Returns the stable command identity.
    #[must_use]
    pub fn command_id(&self) -> &str {
        &self.command_id
    }

    /// Returns the deterministic driver sequence.
    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns the bound root turn, when this command has one.
    #[must_use]
    pub const fn turn_id(&self) -> Option<TurnId> {
        self.turn_id
    }

    /// Returns the exact canonical command binding.
    #[must_use]
    pub const fn binding(&self) -> Digest {
        self.binding
    }

    /// Returns the durable command disposition.
    #[must_use]
    pub const fn disposition(&self) -> DurableCommandDisposition {
        self.disposition
    }

    /// Returns the stable rejection code, when rejected.
    #[must_use]
    pub fn rejection_code(&self) -> Option<&str> {
        self.rejection_code.as_deref()
    }

    pub(crate) const fn command_component(&self) -> &ReconstructiveComponent {
        &self.command
    }
}

impl TryFrom<[u8; PROCESS_SESSION_ID_BYTES]> for ProcessSessionId {
    type Error = StateError;
    fn try_from(bytes: [u8; PROCESS_SESSION_ID_BYTES]) -> Result<Self, Self::Error> {
        Self::new(bytes)
    }
}

impl ProcessSessionId {
    /// Creates one nonzero opaque identity.
    pub fn new(bytes: [u8; PROCESS_SESSION_ID_BYTES]) -> Result<Self, StateError> {
        if bytes == [0; PROCESS_SESSION_ID_BYTES] {
            return Err(StateError::InvalidLedger);
        }
        Ok(Self(bytes))
    }

    /// Returns the exact canonical bytes.
    #[must_use]
    pub const fn as_bytes(self) -> [u8; PROCESS_SESSION_ID_BYTES] {
        self.0
    }
}

impl fmt::Debug for ProcessSessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ProcessSessionId(<opaque>)")
    }
}

impl ProcessSessionOwnerGeneration {
    /// Creates one nonzero owner generation.
    pub fn new(value: u64) -> Result<Self, StateError> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or(StateError::InvalidLedger)
    }

    /// Returns the exact canonical generation.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl RuntimeWorkingRoot {
    /// Returns the stable root independent of mutable round progress.
    #[must_use]
    pub const fn operation_root(self) -> RuntimeOperationRoot {
        match self {
            Self::Turn { turn_id, .. } => RuntimeOperationRoot::Turn(turn_id),
            Self::SessionWorkflow(workflow_id) => {
                RuntimeOperationRoot::SessionWorkflow(workflow_id)
            }
        }
    }

    /// Returns next-round progress only for an ordinary turn root.
    #[must_use]
    pub const fn next_round(self) -> Option<u32> {
        match self {
            Self::Turn { next_round, .. } => Some(next_round),
            Self::SessionWorkflow(_) => None,
        }
    }
}

impl DurableOperationKind {
    /// The logical root the operation belongs to. A command that names no
    /// turn has none here; its request may still name one.
    pub(crate) fn operation_root(&self) -> Option<RuntimeOperationRoot> {
        match self {
            Self::Command { turn_id } => turn_id.map(RuntimeOperationRoot::Turn),
            Self::Provider { root, .. } | Self::Commit { root } => Some(*root),
            Self::EffectDecision { turn_id, .. }
            | Self::Effect { turn_id, .. }
            | Self::ToolBatchContinuation { turn_id, .. }
            | Self::ServerPauseContinuation { turn_id, .. }
            | Self::ProcessSession { turn_id, .. } => Some(RuntimeOperationRoot::Turn(*turn_id)),
            Self::Compaction { workflow_id } => {
                Some(RuntimeOperationRoot::SessionWorkflow(*workflow_id))
            }
        }
    }

    /// The turn the operation belongs to, if its root is a turn.
    pub(crate) fn turn_id(&self) -> Option<TurnId> {
        self.operation_root()
            .and_then(RuntimeOperationRoot::turn_id)
    }

    pub(crate) fn obligation_kind(&self) -> RecoveryObligationKind {
        match self {
            Self::Command { .. } => RecoveryObligationKind::Command,
            Self::Provider { .. } => RecoveryObligationKind::ProviderAttempt,
            Self::EffectDecision { .. } => RecoveryObligationKind::EffectDecision,
            Self::Effect { .. } => RecoveryObligationKind::Effect,
            Self::ToolBatchContinuation { .. } | Self::ServerPauseContinuation { .. } => {
                RecoveryObligationKind::HostedContinuation
            }
            Self::ProcessSession { .. } => RecoveryObligationKind::ProcessSession,
            Self::Commit { .. } => RecoveryObligationKind::Commit,
            Self::Compaction { .. } => RecoveryObligationKind::Compaction,
        }
    }
}

impl DurableOperationState {
    pub(super) fn class(&self) -> OperationStateClass {
        match self {
            Self::Prepared => OperationStateClass::Prepared,
            Self::DecisionRequired(_) => OperationStateClass::DecisionRequired,
            Self::ContinuationRequired(_) => OperationStateClass::ContinuationRequired,
            Self::Claimed(_) => OperationStateClass::Claimed,
            Self::Dispatched => OperationStateClass::Dispatched,
            Self::LocatorBound(_) => OperationStateClass::LocatorBound,
            Self::Completed(_) => OperationStateClass::Completed,
            Self::ProvenNotDispatched(_) => OperationStateClass::ProvenNotDispatched,
            Self::OutcomeUnknown(_) => OperationStateClass::OutcomeUnknown,
            Self::Finalized(_) => OperationStateClass::Finalized,
        }
    }
}

impl PendingEffectDecisionState {
    /// Captures one exact request while proving that no dispatch capability exists.
    pub fn new(request: ReconstructiveComponent) -> Result<Self, StateError> {
        if request.kind() != RuntimeComponentKind::Operation {
            return Err(StateError::InvalidLedger);
        }
        Ok(Self {
            request,
            dispatch_capability_minted: false,
        })
    }

    /// Returns the complete bounded authorization request.
    #[must_use]
    pub const fn request(&self) -> &ReconstructiveComponent {
        &self.request
    }

    /// Reports the durable negative dispatch-capability fence.
    #[must_use]
    pub const fn dispatch_capability_minted(&self) -> bool {
        self.dispatch_capability_minted
    }
}

impl DurableOperationTransition {
    /// Creates an exact operation transition.
    #[must_use]
    pub const fn new(checkpoint_id: CheckpointId, state: DurableOperationState) -> Self {
        Self {
            checkpoint_id,
            state,
            relay_transmission: None,
            relay_retry: None,
        }
    }

    pub(crate) const fn relay_dispatch(
        checkpoint_id: CheckpointId,
        relay_transmission: ReconstructiveComponent,
    ) -> Self {
        Self {
            checkpoint_id,
            state: DurableOperationState::Dispatched,
            relay_transmission: Some(relay_transmission),
            relay_retry: None,
        }
    }

    pub(crate) const fn with_relay_retry(
        mut self,
        retry: plakous_model::ModelDispatchRetry,
    ) -> Self {
        self.relay_retry = Some(retry);
        self
    }

    pub(crate) const fn relay_retry(&self) -> Option<plakous_model::ModelDispatchRetry> {
        self.relay_retry
    }

    pub(crate) const fn relay_transmission(&self) -> Option<&ReconstructiveComponent> {
        self.relay_transmission.as_ref()
    }

    /// Returns the committed state.
    #[must_use]
    pub const fn state(&self) -> &DurableOperationState {
        &self.state
    }

    pub(crate) const fn checkpoint_id(&self) -> CheckpointId {
        self.checkpoint_id
    }
}

impl DurableOperationRecord {
    /// Creates and validates one closed operation history.
    pub fn new(
        operation_id: u64,
        kind: DurableOperationKind,
        request: ReconstructiveComponent,
        transitions: Vec<DurableOperationTransition>,
    ) -> Result<Self, StateError> {
        let limit = if transitions
            .iter()
            .any(|transition| transition.relay_retry().is_some())
        {
            MAX_DURABLE_OPERATION_TRANSITIONS
        } else {
            super::MAX_ORDINARY_OPERATION_TRANSITIONS
        };
        if operation_id == 0 || transitions.is_empty() || transitions.len() > limit {
            return Err(StateError::InvalidLedger);
        }
        expect_component(&request, RuntimeComponentKind::Operation)?;
        validate_operation_transitions(&kind, &transitions)?;
        if transitions.iter().any(|transition| {
            matches!(
                &transition.state,
                DurableOperationState::DecisionRequired(pending)
                    if pending.request() != &request
            )
        }) {
            return Err(StateError::InvalidLedger);
        }
        if transitions
            .iter()
            .any(|transition| matches!(transition.state, DurableOperationState::LocatorBound(_)))
            && !matches!(
                &kind,
                DurableOperationKind::Provider { .. } | DurableOperationKind::Compaction { .. }
            )
        {
            return Err(StateError::InvalidLedger);
        }
        Ok(Self {
            operation_id,
            kind,
            request,
            transitions,
        })
    }

    /// Returns a new record with several transitions appended, validated once.
    pub fn append_transitions(
        &self,
        appended: impl IntoIterator<Item = DurableOperationTransition>,
    ) -> Result<Self, StateError> {
        let mut transitions = self.transitions.clone();
        transitions.extend(appended);
        Self::new(
            self.operation_id,
            self.kind.clone(),
            self.request.clone(),
            transitions,
        )
    }

    /// Returns a new record with one validated transition appended.
    pub fn append_transition(
        &self,
        transition: DurableOperationTransition,
    ) -> Result<Self, StateError> {
        let mut transitions = self.transitions.clone();
        transitions.push(transition);
        Self::new(
            self.operation_id,
            self.kind.clone(),
            self.request.clone(),
            transitions,
        )
    }

    /// Returns the exact operation identity.
    #[must_use]
    pub const fn operation_id(&self) -> u64 {
        self.operation_id
    }

    /// Returns the operation kind.
    #[must_use]
    pub const fn kind(&self) -> &DurableOperationKind {
        &self.kind
    }

    /// Returns its current state.
    #[must_use]
    #[allow(
        clippy::expect_used,
        clippy::missing_panics_doc,
        reason = "construction proves the private transition vector is nonempty"
    )]
    pub fn state(&self) -> &DurableOperationState {
        &self
            .transitions
            .last()
            .expect("validated operation transitions are nonempty")
            .state
    }

    /// Returns the exact canonical request identity without exposing request bytes.
    #[must_use]
    pub const fn request_identity(&self) -> Digest {
        self.request.integrity()
    }

    pub(crate) const fn request(&self) -> &ReconstructiveComponent {
        &self.request
    }

    pub(crate) fn transitions(&self) -> &[DurableOperationTransition] {
        &self.transitions
    }
}
