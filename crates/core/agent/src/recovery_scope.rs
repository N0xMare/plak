//! The working checkpoints this build can recover, and exact reopen rehydration.
//!
//! A quiescent checkpoint of the current format epoch reopens unless it holds
//! retired local-composition state. A working checkpoint reopens when a newly
//! opened owner abandons its unfinished turn — the abandonment fold is the
//! one authority for that — or restores its recorded continuation. There are
//! no ranges, wildcards or checkpoint-supplied authority.

use plakous_model::{Digest, Timestamp, ToolPresentationMode};
use thiserror::Error;

use crate::{
    BindingReference, DurableOperationKind, DurableOperationState, RecoveryObligationKind,
    ResolvedHarnessPlan, RevalidationFact, RuntimeCheckpoint, RuntimeCheckpointKind,
    RuntimeManifest, RuntimeManifestError,
};

/// A working checkpoint whose phase and obligations this build cannot recover.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("runtime working recovery scope is not recoverable by this build")]
pub struct UnsupportedRecoveryScope;

/// Accepts every head the one recovery predicate does not refuse (spec 01
/// §5.5) and that holds no retired local-composition state.
pub(crate) fn require_recoverable(
    checkpoint: &RuntimeCheckpoint,
) -> Result<(), UnsupportedRecoveryScope> {
    if holds_retired_composition(checkpoint) || crate::runtime::recovery_verdict_refuses(checkpoint)
    {
        Err(UnsupportedRecoveryScope)
    } else {
        Ok(())
    }
}

/// Whether a checkpoint holds state only the retired local-composition stack
/// of v0.0.5 wrote: a composition tool mode, a marker in its tool registry,
/// the attachment suffix in its execution environment, an interpreter
/// observation, a Code Cell obligation, or a composition operation that never
/// finalized. The session still decodes and reads; no build resumes it.
pub(crate) fn holds_retired_composition(checkpoint: &RuntimeCheckpoint) -> bool {
    let manifest = checkpoint.manifest();
    let tools = manifest.tools();
    manifest
        .provider_configuration()
        .effective()
        .behavior()
        .tool_mode
        != ToolPresentationMode::Direct
        || crate::runtime::environment_has_composition(tools.environment().bytes())
        || crate::runtime::tool_registry_descriptor(tools.registry())
            .is_ok_and(|registry| registry.holds_composition_marker())
        || manifest.interpreter_observation().is_some()
        || manifest
            .lifecycle()
            .obligations()
            .iter()
            .any(|obligation| obligation.kind() == RecoveryObligationKind::CodeCell)
        || manifest.ledger().operations().into_iter().any(|record| {
            matches!(
                record.kind(),
                DurableOperationKind::CompositionEvaluation { .. }
                    | DurableOperationKind::CompositionChild { .. }
                    | DurableOperationKind::CompositionContinuation { .. }
            ) && !matches!(record.state(), DurableOperationState::Finalized(_))
        })
}

/// Fresh externally owned facts a reopen must match.
#[derive(Clone, Debug)]
pub struct RuntimeRevalidationWitness {
    checked_at: Timestamp,
    account: BindingReference,
    profile: BindingReference,
    model_binding: Digest,
    descriptor: Digest,
    admission: RevalidationFact,
    tool_registry: Digest,
    tool_exposure: Digest,
    environment: Digest,
    effect_policy: Digest,
    policy: BindingReference,
}

impl RuntimeRevalidationWitness {
    /// Creates a complete fresh binding witness.
    #[must_use]
    pub const fn new(
        checked_at: Timestamp,
        account: BindingReference,
        profile: BindingReference,
        model_binding: Digest,
        descriptor: Digest,
        admission: RevalidationFact,
        tool_registry: Digest,
        tool_exposure: Digest,
        environment: Digest,
        effect_policy: Digest,
        policy: BindingReference,
    ) -> Self {
        Self {
            checked_at,
            account,
            profile,
            model_binding,
            descriptor,
            admission,
            tool_registry,
            tool_exposure,
            environment,
            effect_policy,
            policy,
        }
    }

    fn verify(&self, manifest: &RuntimeManifest) -> Result<(), RevalidationError> {
        let binding = manifest.binding();
        let tools = manifest.tools();
        if self.account != *binding.account()
            || self.profile != *binding.profile()
            || self.model_binding != binding.model_binding()
            || self.descriptor != binding.model_binding()
            || self.admission.reference() != binding.admission().reference()
            || self.admission.observed_at() < binding.admission().observed_at()
            || self.admission.observed_at() > self.checked_at
            || self
                .admission
                .valid_until()
                .is_some_and(|until| until <= self.checked_at)
        {
            return Err(RevalidationError::BindingMismatch);
        }
        if self.tool_registry != tools.registry().integrity()
            || self.tool_exposure != tools.exposure().integrity()
            || self.environment != tools.environment().integrity()
            || self.effect_policy != tools.effect_policy().integrity()
            || self.policy != *tools.policy()
        {
            return Err(RevalidationError::SemanticsDrift);
        }
        Ok(())
    }
}

/// Result of exact reconstruction.
#[derive(Clone, Debug)]
pub enum RuntimeRehydration {
    /// Safe ordinary resume under the recorded semantics.
    Quiescent {
        /// Reconstructed immutable checkpoint.
        checkpoint: RuntimeCheckpoint,
        /// Exactly reconstructed harness plan.
        harness_plan: ResolvedHarnessPlan,
    },
    /// Recovery-only opening; no ordinary turn work is authorized.
    WorkingRecovery {
        /// Reconstructed immutable checkpoint.
        checkpoint: RuntimeCheckpoint,
        /// Exactly reconstructed harness plan.
        harness_plan: ResolvedHarnessPlan,
    },
}

impl RuntimeCheckpoint {
    /// Requires a recoverable scope, revalidates all external bindings, and
    /// reconstructs the exact plan. Working checkpoints remain recovery-only.
    ///
    /// # Errors
    ///
    /// Returns a typed recovery-scope, revalidation, or reconstruction failure.
    pub fn rehydrate(
        &self,
        witness: &RuntimeRevalidationWitness,
    ) -> Result<RuntimeRehydration, RuntimeRehydrationError> {
        require_recoverable(self)?;
        witness.verify(self.manifest())?;
        let harness_plan = self.manifest().rehydrate_harness_plan()?;
        if self
            .manifest()
            .canonical()
            .stable_prefix()
            .resolved_harness_plan_identity()
            != Some(*harness_plan.plan_digest())
        {
            return Err(RuntimeManifestError::RevisionDisagreement.into());
        }
        Ok(match self.kind() {
            RuntimeCheckpointKind::Quiescent => RuntimeRehydration::Quiescent {
                checkpoint: self.clone(),
                harness_plan,
            },
            RuntimeCheckpointKind::Working => RuntimeRehydration::WorkingRecovery {
                checkpoint: self.clone(),
                harness_plan,
            },
        })
    }
}

/// Current external authority/binding mismatch.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum RevalidationError {
    /// The account, profile, model binding or admission drifted or expired.
    #[error("runtime external binding revalidation failed")]
    BindingMismatch,
    /// This build rebuilds different tool, environment or policy semantics.
    #[error("runtime tool, environment or policy semantics differ from the stored session")]
    SemanticsDrift,
}

/// Combined exact reconstruction failure.
#[derive(Debug, Error)]
pub enum RuntimeRehydrationError {
    /// A working checkpoint's recovery shape is not in this build's table.
    #[error(transparent)]
    UnsupportedRecoveryScope(#[from] UnsupportedRecoveryScope),
    /// External authority or binding did not revalidate.
    #[error(transparent)]
    Revalidation(#[from] RevalidationError),
    /// Exact canonical reconstruction failed.
    #[error(transparent)]
    Manifest(#[from] RuntimeManifestError),
}
