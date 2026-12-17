//! Compaction identities and request records.

use crate::runtime::compaction::fold::NativeSuccessorShape;
use crate::runtime::compaction::{DurableCompactionIdentity, DurableCompactionRequestRecord};
use crate::runtime::continuation::{runtime_component, runtime_manifest_error};
use crate::runtime::durable::DurableSessionAddress;
use crate::runtime::durable::branch::validate_session_operation_id;
use crate::{
    AgentError, AgentErrorKind, CheckpointId, ContextEvaluationAudit, ReconstructiveComponent,
    RuntimeComponentKind, SessionWorkflowId,
};
use plakous_model::{AttemptId, Digest, DigestDomain};

/// Encodes exact operation evidence with a bounded encoded buffer.
pub(in crate::runtime) fn compaction_operation_component(
    value: &impl serde::Serialize,
) -> Result<ReconstructiveComponent, AgentError> {
    struct BoundedJson {
        bytes: Vec<u8>,
        exceeded: bool,
    }
    impl std::io::Write for BoundedJson {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len()
                > crate::manifest::MAX_RUNTIME_OPERATION_COMPONENT_BYTES - self.bytes.len()
            {
                self.exceeded = true;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "operation byte budget exceeded",
                ));
            }
            let required = self.bytes.len() + bytes.len();
            if required > self.bytes.capacity() {
                let capacity = required
                    .max(self.bytes.capacity() * 2)
                    .min(crate::manifest::MAX_RUNTIME_OPERATION_COMPONENT_BYTES);
                self.bytes.reserve_exact(capacity - self.bytes.len());
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut encoded = BoundedJson {
        bytes: Vec::new(),
        exceeded: false,
    };
    if serde_json::to_writer(&mut encoded, value).is_err() {
        return Err(AgentError::new(
            AgentErrorKind::Internal,
            if encoded.exceeded {
                "runtime reconstruction component violates its byte bound: compaction operation exceeds 67108864 bytes"
            } else {
                "compaction operation JSON could not be encoded"
            },
        ));
    }
    runtime_component(RuntimeComponentKind::Operation, encoded.bytes)
}

impl DurableCompactionRequestRecord {
    pub(super) fn legacy_paid_policy(&self) -> bool {
        self.target_affinity_entropy != [0; 32]
    }

    pub(super) fn native_successor_shapes(&self) -> impl Iterator<Item = NativeSuccessorShape> {
        [
            NativeSuccessorShape::WithTail(super::request::compaction_recency_ceiling(
                &self.provider_configuration,
            )),
            NativeSuccessorShape::WithNewestExchange,
            NativeSuccessorShape::WithoutTail,
        ]
        .into_iter()
        .skip(usize::from(self.legacy_paid_policy()))
    }
}

impl DurableCompactionIdentity {
    pub(in crate::runtime) fn new(
        operation_id: &str,
        source: DurableSessionAddress,
    ) -> Result<Self, AgentError> {
        validate_session_operation_id(operation_id)?;
        let workflow = Digest::sha256(
            DigestDomain::ProviderOperation,
            3,
            &[
                b"plakous-agent/session-compaction-workflow-v1",
                operation_id.as_bytes(),
                source.session_id.as_uuid().as_bytes(),
                source.branch_id.as_uuid().as_bytes(),
                source.checkpoint_id.as_uuid().as_bytes(),
            ],
        )
        .map_err(|_| {
            AgentError::new(
                AgentErrorKind::Identity,
                "compaction workflow identity failed",
            )
        })?;
        let workflow_id = SessionWorkflowId::new(*workflow.bytes()).map_err(|_| {
            AgentError::new(
                AgentErrorKind::Identity,
                "compaction workflow identity was reserved",
            )
        })?;
        Ok(Self {
            source,
            workflow_id,
            attempt_id: AttemptId::try_from(compaction_uuid(workflow_id, b"provider-attempt")?)
                .map_err(|error| AgentError::from_identity(&error))?,
            prepared_checkpoint: compaction_checkpoint_id(workflow_id, b"prepared")?,
            prepared_locator_checkpoint: compaction_checkpoint_id(
                workflow_id,
                b"prepared-locator-bound",
            )?,
            dispatched_checkpoint: compaction_checkpoint_id(workflow_id, b"dispatched")?,
            learned_locator_checkpoint: compaction_checkpoint_id(
                workflow_id,
                b"learned-locator-bound",
            )?,
            completed_checkpoint: compaction_checkpoint_id(workflow_id, b"completed")?,
            failure_evidence_checkpoint: compaction_checkpoint_id(
                workflow_id,
                b"failure-evidence",
            )?,
            abandonment_evidence_checkpoint: compaction_checkpoint_id(
                workflow_id,
                b"abandonment-evidence",
            )?,
            success_checkpoint: compaction_checkpoint_id(workflow_id, b"success")?,
            failure_checkpoint: compaction_checkpoint_id(workflow_id, b"failed")?,
        })
    }
}

pub(super) fn compaction_uuid(
    workflow_id: SessionWorkflowId,
    role: &[u8],
) -> Result<uuid::Uuid, AgentError> {
    let digest = Digest::sha256(
        DigestDomain::ProviderOperation,
        3,
        &[
            b"plakous-agent/session-compaction-derived-id-v1",
            workflow_id.as_bytes(),
            role,
        ],
    )
    .map_err(|_| AgentError::new(AgentErrorKind::Identity, "compaction identity failed"))?;
    let bytes = crate::derived_id::bytes(digest);
    Ok(uuid::Uuid::from_bytes(bytes))
}

pub(in crate::runtime) fn compaction_checkpoint_id(
    workflow_id: SessionWorkflowId,
    role: &[u8],
) -> Result<CheckpointId, AgentError> {
    CheckpointId::try_from(compaction_uuid(workflow_id, role)?)
        .map_err(|error| AgentError::from_identity(&error))
}

pub(in crate::runtime) fn compaction_attempt_id(
    workflow_id: SessionWorkflowId,
    role: &[u8],
) -> Result<AttemptId, AgentError> {
    AttemptId::try_from(compaction_uuid(workflow_id, role)?)
        .map_err(|error| AgentError::from_identity(&error))
}

impl DurableCompactionRequestRecord {
    pub(in crate::runtime) fn source(&self) -> DurableSessionAddress {
        DurableSessionAddress::new(
            self.source_session,
            self.source_branch,
            self.source_checkpoint,
        )
    }

    pub(in crate::runtime) fn before_audit(&self) -> Result<ContextEvaluationAudit, AgentError> {
        ContextEvaluationAudit::new(
            self.before_measurement,
            self.before_status,
            self.before_input_tokens,
        )
        .map_err(runtime_manifest_error)
    }
}

#[cfg(test)]
mod encoding_tests {
    use super::compaction_operation_component;

    #[test]
    fn bounded_operation_encoding_preserves_exact_json() -> Result<(), Box<dyn std::error::Error>> {
        let value = serde_json::json!({"text": "quotes: \"; escaped: \0; Unicode: λ"});
        let component = compaction_operation_component(&value)?;
        assert_eq!(component.bytes(), serde_json::to_vec(&value)?);
        Ok(())
    }

    #[test]
    fn operation_encoding_failure_does_not_disclose_serializer_details()
    -> Result<(), Box<dyn std::error::Error>> {
        struct Failing;
        impl serde::Serialize for Failing {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("private serializer detail"))
            }
        }
        let error = compaction_operation_component(&Failing)
            .err()
            .ok_or("serializer must fail")?;
        assert_eq!(
            error.message(),
            "compaction operation JSON could not be encoded"
        );
        Ok(())
    }
}
