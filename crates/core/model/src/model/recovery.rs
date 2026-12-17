//! Prepared call records and dispatch revalidation.

use serde::Serialize;

use super::authority::{RuntimeModelAuthority, RuntimeModelAuthorityError};
use super::preparation::{
    ModelPreparationContext, ModelPreparationError, PreparedModelProjection,
    validate_prepared_digest,
};
use super::prepared_call::PreparedCallError;
use crate::{
    ContextAdmission, ContextAdmissionError, Digest, DigestDomain, ModelRequest,
    ResolvedModelDescriptor, Timestamp, ValidatedRequestPlan, ValidationMode,
};

mod prepared_context;
use prepared_context::LivePreparedContext;

/// Maximum serialized non-secret preparation record retained for recovery.
pub const MAX_PREPARED_CALL_RECORD_BYTES: usize = 4 * 1024 * 1024;

/// Current semantic/codec revision of [`PreparedCallRecord`].
pub const PREPARED_CALL_RECORD_SEMANTIC_REVISION: u32 = 5;

/// Current provider-operation digest revision for prepared and recovery records.
pub const PROVIDER_OPERATION_SEMANTIC_REVISION: u32 = 9;

/// Whether a record of `bytes` (counted with its item list embedded) is over
/// the recovery-record bound: exactly [`MAX_PREPARED_CALL_RECORD_BYTES`] fits.
pub(super) const fn exceeds_record_bound(bytes: usize) -> bool {
    bytes > MAX_PREPARED_CALL_RECORD_BYTES
}

validated_struct! {
    /// Bounded serializable recovery record for one exact prepared call.
    #[derive(Clone, Debug, Eq, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct PreparedCallRecord {
        semantic_revision: u32,
        pub(super) projection: PreparedModelProjection,
        authority_evidence: RuntimeModelAuthority,
        context_admission: Digest,
        context_status: Digest,
        // Epoch 42 binds this null slot into the v5 record identity.
        recovery_locator: (),
        identity: Digest,
        #[serde(skip)]
        live_context: LivePreparedContext,
    }
    |wire| {
        if wire.semantic_revision != PREPARED_CALL_RECORD_SEMANTIC_REVISION {
            return Err(serde::de::Error::custom(
                "unsupported prepared call record revision",
            ));
        }
        let value = Self::seal(
            wire.projection,
            wire.authority_evidence,
            wire.context_admission,
            wire.context_status,
        )
        .map_err(serde::de::Error::custom)?;
        if value.identity != wire.identity {
            return Err(serde::de::Error::custom(
                PreparedCallError::IntegrityMismatch,
            ));
        }
        Ok(value)
    }
}

impl PreparedCallRecord {
    /// Seals a bounded inert record around an inspected prepared projection.
    ///
    /// # Errors
    ///
    /// Rejects a record whose canonical JSON exceeds the recovery bound.
    pub fn for_prepared(
        descriptor: &ResolvedModelDescriptor,
        plan: &ValidatedRequestPlan,
        projection: PreparedModelProjection,
        context: &ModelPreparationContext,
    ) -> Result<Self, ModelPreparationError> {
        projection.validate_for_plan(descriptor, plan)?;
        context
            .authority
            .validate(descriptor, context.prepared_at)?;
        if context.authority.execution_authority_binding()? != projection.authority
            || context.authority.authority_class_binding()? != projection.authority_class
        {
            return Err(PreparedCallError::ScopeDrift {
                field: "runtime authority",
            }
            .into());
        }
        let status = descriptor
            .context_status(plan, &projection, context.prepared_at)
            .map_err(ContextAdmissionError::from)?;
        let admission = match status.admit_with_requirement(
            plan.request(),
            plan.request().context_admission_requirement(),
        ) {
            Ok(admission) => admission,
            Err(error) => {
                let parts = projection.token_projection().input_parts();
                return Err(ModelPreparationError::from_context_admission(
                    status.with_input_parts(parts),
                    error,
                ));
            }
        };
        Self::with_admission(
            projection,
            context.authority.clone(),
            admission,
            context.prepared_at,
        )
        .map_err(Into::into)
    }

    fn with_admission(
        projection: PreparedModelProjection,
        authority_evidence: RuntimeModelAuthority,
        admission: ContextAdmission,
        prepared_at: Timestamp,
    ) -> Result<Self, PreparedCallError> {
        if admission.request().identity() != projection.request
            || admission.status().model_input_identity() != projection.model_input
        {
            return Err(PreparedCallError::ScopeDrift {
                field: "context admission",
            });
        }
        if admission.status().scope().is_none_or(|scope| {
            scope.prepared_token_projection() != projection.token_projection.identity()
                || scope.lowering_revision() != projection.lowering_revision
        }) {
            return Err(PreparedCallError::ScopeDrift {
                field: "context admission projection",
            });
        }
        let mut record = Self::seal(
            projection,
            authority_evidence,
            admission.identity(),
            admission.status().identity(),
        )?;
        record.live_context = LivePreparedContext::new(prepared_at, admission.into_status());
        Ok(record)
    }

    fn seal(
        projection: PreparedModelProjection,
        authority_evidence: RuntimeModelAuthority,
        context_admission: Digest,
        context_status: Digest,
    ) -> Result<Self, PreparedCallError> {
        for digest in [context_admission, context_status] {
            validate_prepared_digest(digest, DigestDomain::ContextAdmission)?;
        }
        if authority_evidence.execution_authority_binding()? != projection.authority
            || authority_evidence.authority_class_binding()? != projection.authority_class
        {
            return Err(PreparedCallError::ScopeDrift {
                field: "runtime authority",
            });
        }
        let retained = (
            PREPARED_CALL_RECORD_SEMANTIC_REVISION,
            &projection,
            &authority_evidence,
            context_admission,
            context_status,
            (),
        );
        let retained_bytes =
            serde_json::to_vec(&retained).map_err(|_| PreparedCallError::Serialization)?;
        // The bound counts the measured item list as if embedded: that list
        // becomes the request anchor, whose context-state bound is the same.
        if exceeds_record_bound(
            projection
                .token_projection
                .embedded_record_bytes(retained_bytes.len())?,
        ) {
            return Err(PreparedCallError::RecordTooLarge);
        }
        let identity = Digest::sha256(
            DigestDomain::ProviderOperation,
            PROVIDER_OPERATION_SEMANTIC_REVISION,
            &[
                b"plakous-model/prepared-call-record-v5",
                &projection.identity.identity_bytes(),
                &retained_bytes,
            ],
        )?;
        Ok(Self {
            semantic_revision: PREPARED_CALL_RECORD_SEMANTIC_REVISION,
            projection,
            authority_evidence,
            context_admission,
            context_status,
            recovery_locator: (),
            identity,
            live_context: LivePreparedContext::default(),
        })
    }

    /// Returns the exact prepared-call semantic revision.
    #[must_use]
    pub const fn semantic_revision(&self) -> u32 {
        self.semantic_revision
    }

    /// Returns the complete non-secret prepared projection.
    #[must_use]
    pub const fn projection(&self) -> &PreparedModelProjection {
        &self.projection
    }

    /// Returns the exact runtime authority sealed at preparation.
    #[must_use]
    pub const fn authority_evidence(&self) -> &RuntimeModelAuthority {
        &self.authority_evidence
    }

    /// Returns the admitted whole-context identity.
    #[must_use]
    pub const fn context_admission_identity(&self) -> Digest {
        self.context_admission
    }

    /// Returns the admitted status identity.
    ///
    /// The digest proves which complete status was admitted; it cannot
    /// reconstruct that status.
    #[must_use]
    pub const fn context_status_identity(&self) -> Digest {
        self.context_status
    }

    /// Rechecks all neutral prepared and admission evidence at the final
    /// pre-dispatch fence without obtaining a provider call capability.
    /// A decoded record only references its measured items and anchor, so its
    /// revalidation always fails; only the live preparation revalidates.
    ///
    /// # Errors
    ///
    /// Fails on descriptor or plan drift, stale stored authority evidence, or a
    /// recomputed context admission/status identity different from the record.
    pub fn revalidate(
        &self,
        descriptor: &ResolvedModelDescriptor,
        plan: &ValidatedRequestPlan,
        now: Timestamp,
    ) -> Result<(), ModelPreparationError> {
        self.revalidate_selected_authority(&self.authority_evidence, descriptor, now)?;
        self.revalidate_projection(descriptor, plan, now)
    }

    /// Rechecks an undispatched request under a fresh same-class credential.
    /// Like [`Self::revalidate`], this always fails for a decoded record.
    ///
    /// # Errors
    ///
    /// Rejects projection/admission drift, expiry, or authority rollback. The
    /// historical credential's expiry does not invalidate its captured wire.
    pub fn revalidate_first_dispatch(
        &self,
        descriptor: &ResolvedModelDescriptor,
        plan: &ValidatedRequestPlan,
        authority: &RuntimeModelAuthority,
        now: Timestamp,
    ) -> Result<(), ModelPreparationError> {
        self.revalidate_first_dispatch_authority(authority, descriptor, now)?;
        self.revalidate_projection(descriptor, plan, now)
    }

    fn revalidate_projection(
        &self,
        descriptor: &ResolvedModelDescriptor,
        plan: &ValidatedRequestPlan,
        now: Timestamp,
    ) -> Result<(), ModelPreparationError> {
        self.projection.validate_for_plan(descriptor, plan)?;
        let status = descriptor
            .context_status(plan, &self.projection, now)
            .map_err(ContextAdmissionError::from)?;
        let admission = match status.admit_with_requirement(
            plan.request(),
            plan.request().context_admission_requirement(),
        ) {
            Ok(admission) => admission,
            Err(error) => {
                let parts = self.projection.token_projection().input_parts();
                return Err(ModelPreparationError::from_context_admission(
                    status.with_input_parts(parts),
                    error,
                ));
            }
        };
        let current = (admission.identity(), admission.status().identity());
        if current != (self.context_admission, self.context_status) {
            return Err(PreparedCallError::ScopeDrift {
                field: "context admission revalidation",
            }
            .into());
        }
        Ok(())
    }

    /// Checks a newly observed provider authority against this exact prepared
    /// execution binding while treating observation time only as freshness.
    ///
    /// # Errors
    ///
    /// Fails when evidence is stale/foreign or account, credential authority,
    /// or generation differs from the prepared call.
    pub fn revalidate_selected_authority(
        &self,
        authority: &RuntimeModelAuthority,
        descriptor: &ResolvedModelDescriptor,
        now: Timestamp,
    ) -> Result<(), ModelPreparationError> {
        authority.validate(descriptor, now)?;
        if authority.execution_authority_binding()? != self.projection.authority
            || authority.authority_class_binding()? != self.projection.authority_class
        {
            return Err(RuntimeModelAuthorityError::ForeignAuthority.into());
        }
        Ok(())
    }

    /// Checks fresh authority immediately before the call's first dispatch.
    ///
    /// A newer credential may authorize the exact captured wire on the same
    /// route/account/authority class. Historical prepared and Working evidence
    /// remains unchanged; recovery uses the strict selected-authority check.
    ///
    /// # Errors
    ///
    /// Rejects class drift, rollback, regressing observations or stale authority.
    fn revalidate_first_dispatch_authority(
        &self,
        authority: &RuntimeModelAuthority,
        descriptor: &ResolvedModelDescriptor,
        now: Timestamp,
    ) -> Result<(), ModelPreparationError> {
        authority.validate(descriptor, now)?;
        if authority.authority_class_binding()? != self.projection.authority_class
            || authority.credential_generation() < self.authority_evidence.credential_generation()
            || authority.observed_at() < self.authority_evidence.observed_at()
        {
            return Err(RuntimeModelAuthorityError::ForeignAuthority.into());
        }
        Ok(())
    }

    /// Rebuilds the exact plan this record prepared for `request` from another
    /// observation of the same semantic descriptor.
    ///
    /// A plan digest binds the freshness-sensitive descriptor binding, so a
    /// descriptor observed afresh (a reopen or a re-resolution) cannot
    /// recompute it. Capability decisions are recomputed from `descriptor`,
    /// whose dialect, route, requested and effective model and adapter must be
    /// the recorded ones; the plan keeps the descriptor binding this record and
    /// its authority evidence were prepared under, and must reproduce the
    /// recorded plan, request, model input, root and attempt. The caller proves
    /// the semantic descriptor binding through the effective provider
    /// configuration identity. The restored plan only commits or continues this
    /// record's response: [`ResolvedModelDescriptor::validate_plan_binding`]
    /// refuses it for any later dispatch under another observation.
    ///
    /// # Errors
    ///
    /// Fails when the authority evidence and projection disagree on the
    /// descriptor binding, the request does not validate under `mode`, or any
    /// projection axis differs.
    pub fn restore_plan(
        &self,
        descriptor: &ResolvedModelDescriptor,
        request: ModelRequest,
        mode: ValidationMode,
    ) -> Result<ValidatedRequestPlan, PreparedCallError> {
        let binding = self.projection.descriptor_binding;
        if self.authority_evidence.descriptor_binding() != binding {
            return Err(PreparedCallError::ScopeDrift {
                field: "runtime authority",
            });
        }
        let plan = descriptor
            .validate_request_for_binding(request, mode, binding)
            .map_err(|_| PreparedCallError::ScopeDrift { field: "plan" })?;
        self.projection.validate_plan_axes(descriptor, &plan)?;
        Ok(plan)
    }

    /// Returns the record integrity identity.
    #[must_use]
    pub const fn identity(&self) -> Digest {
        self.identity
    }
}
