use super::{
    AgentSessions, AgentSessionsError, DurableEffectEvidenceRecoveryOutcome,
    DurableEffectEvidenceRecoveryRequest, RecoverEffectEvidenceOutcome,
    RecoverEffectEvidenceRequest, SessionLocator, runtime_error, validate_compaction_publication,
    validate_compaction_source,
};

impl AgentSessions {
    /// Finalizes one exact Working effect from executor-owned terminal evidence.
    ///
    /// The private driver validates the original claim/dispatch evidence and
    /// executor identity, then completes that same effect without executing the
    /// tool. Identical evidence returns the first committed target. Conflicting
    /// evidence leaves the caller turn [`RecoverEffectEvidenceOutcome::RecoveryRequired`]
    /// and never dispatches under a new identity.
    ///
    /// # Errors
    ///
    /// Returns typed lookup, identity, ownership, integrity, or backend failure.
    pub async fn recover_effect_evidence(
        &self,
        request: RecoverEffectEvidenceRequest,
    ) -> Result<RecoverEffectEvidenceOutcome, AgentSessionsError> {
        let RecoverEffectEvidenceRequest {
            operation_id,
            locator,
            recovery_operation,
            evidence,
            executor,
            outcome,
        } = request;
        let request = DurableEffectEvidenceRecoveryRequest::new(
            operation_id.as_str(),
            locator.durable(),
            recovery_operation,
            evidence.claim_digest,
            evidence.was_dispatched(),
            executor,
            outcome,
        )
        .map_err(|error| runtime_error(&error))?;
        let _session = self.drivers.reserve_session(locator.session_id)?;
        let outcome = self
            .runtime
            .recover_effect_evidence(request)
            .await
            .map_err(|error| runtime_error(&error))?;
        Ok(match outcome {
            DurableEffectEvidenceRecoveryOutcome::NotRequired(source) => {
                RecoverEffectEvidenceOutcome::NotRequired {
                    operation_id,
                    source: validate_compaction_source(locator, source)?,
                }
            }
            DurableEffectEvidenceRecoveryOutcome::Finalized { source, target } => {
                let (source, target) = validate_compaction_publication(locator, source, target)?;
                RecoverEffectEvidenceOutcome::Finalized {
                    operation_id,
                    source,
                    target,
                }
            }
            DurableEffectEvidenceRecoveryOutcome::RecoveryRequired(address) => {
                RecoverEffectEvidenceOutcome::RecoveryRequired {
                    operation_id,
                    recovery: self
                        .load_recovery_required(SessionLocator::from_durable(address))
                        .await?,
                }
            }
        })
    }
}
