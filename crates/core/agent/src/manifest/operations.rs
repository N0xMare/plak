use super::{
    Arc, Digest, DurableActorCommandEffect, DurableCommandDisposition, DurableCommandKind,
    DurableCommandRecord, DurableControlRejection, DurableOperationKind,
    MAX_RUNTIME_COMPONENT_BYTES, NonZeroU64, PROCESS_SESSION_ID_BYTES, ProcessSessionId,
    ProcessSessionOwnerGeneration, RecoveryObligationKind, RuntimeOperationRoot,
    RuntimeWorkingRoot, StateError, TurnId, fmt, portable_id,
};

impl DurableCommandRecord {
    /// Creates one exact command/idempotency record. A rejected command, and
    /// only one, records the rejection effect and its rejection.
    #[allow(
        clippy::too_many_arguments,
        reason = "one argument per stored receipt field"
    )]
    pub(crate) fn new(
        command_id: impl Into<String>,
        sequence: u64,
        turn_id: Option<TurnId>,
        binding: Digest,
        kind: DurableCommandKind,
        input: impl Into<Arc<[u8]>>,
        effect: DurableActorCommandEffect,
        rejection: Option<DurableControlRejection>,
    ) -> Result<Self, StateError> {
        if sequence == 0
            || rejection.is_some() != matches!(effect, DurableActorCommandEffect::Rejected)
        {
            return Err(StateError::InvalidLedger);
        }
        let input = input.into();
        if input.is_empty() || input.len() > MAX_RUNTIME_COMPONENT_BYTES {
            return Err(StateError::ComponentSize);
        }
        let record = Self {
            command_id: portable_id(command_id.into(), "command identity")?,
            sequence,
            turn_id,
            binding,
            kind,
            input,
            effect,
            rejection,
            op: None,
        };
        // The whole stored receipt keeps the bound its envelope had.
        if super::json(&record)?.len() > MAX_RUNTIME_COMPONENT_BYTES {
            return Err(StateError::ComponentSize);
        }
        Ok(record)
    }

    /// Links an accepted command to the operation it admitted.
    pub(crate) fn with_op(mut self, op: u64) -> Result<Self, StateError> {
        if op == 0 || self.rejection.is_some() {
            return Err(StateError::InvalidLedger);
        }
        self.op = Some(op);
        Ok(self)
    }

    /// The operation this command admitted, when it was accepted.
    #[must_use]
    pub(crate) const fn op(&self) -> Option<u64> {
        self.op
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
        if self.rejection.is_some() {
            DurableCommandDisposition::Rejected
        } else {
            DurableCommandDisposition::Accepted
        }
    }

    /// The command's class.
    pub(crate) const fn kind(&self) -> DurableCommandKind {
        self.kind
    }

    /// The exact canonical command bytes the binding digests.
    pub(crate) fn input(&self) -> &[u8] {
        &self.input
    }

    /// What the command did.
    pub(crate) const fn effect(&self) -> &DurableActorCommandEffect {
        &self.effect
    }

    /// Why the command was rejected, when it was.
    pub(crate) const fn rejection(&self) -> Option<&DurableControlRejection> {
        self.rejection.as_ref()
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
            Self::Provider { root, .. } => Some(*root),
            Self::EffectDecision { turn_id, .. }
            | Self::Effect { turn_id, .. }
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
            Self::ProcessSession { .. } => RecoveryObligationKind::ProcessSession,
            Self::Compaction { .. } => RecoveryObligationKind::Compaction,
        }
    }
}
