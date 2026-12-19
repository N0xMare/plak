use super::{
    ImageSelectionKind, ImageTotals, POLICY_REVISION, ResidencyPlan, ResidencySuccessor, invalid,
};
use crate::manifest::ResidencySelectionAudit;
use crate::{
    AgentError, CheckpointId, ContextEvaluationAudit, DriverState, SemanticCompactionPublication,
    SessionWorkflowId,
};
use plakous_model::{BranchId, Digest, DigestDomain, SessionId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct ResidencyRequest {
    pub version: u32,
    #[serde(with = "crate::runtime::operation_record::typed::stored_bytes::fixed")]
    pub workflow_id: SessionWorkflowId,
    pub operation_id: String,
    pub source_session: SessionId,
    pub source_branch: BranchId,
    pub source_checkpoint: CheckpointId,
    pub source_history: Digest,
    pub source_projection: Digest,
    pub source_harness_plan: Digest,
    pub admission: bool,
    pub plan: ResidencyPlan,
    pub before_measurement: Digest,
    pub before_status: Digest,
    pub before_input_tokens: u64,
}

impl ResidencyRequest {
    /// Whether a decoded request is one this build writes for `workflow`.
    pub(in crate::runtime) fn admits(&self, workflow: SessionWorkflowId) -> bool {
        let selected = &self.plan.selection;
        let keys: Vec<_> = selected
            .iter()
            .map(|image| (image.segment, image.item, image.block, image.part))
            .collect();
        self.version == 3
            && self.workflow_id == workflow
            && self.plan.policy_revision == POLICY_REVISION
            && !selected.is_empty()
            && valid_plan_shape(&self.plan)
            && self.plan.incoming.unknown_bytes <= self.plan.incoming.count
            && (self.admission || self.plan.incoming == ImageTotals::ZERO)
            && keys.windows(2).all(|pair| pair[0] < pair[1])
    }

    pub(in crate::runtime) fn selection_audit(
        &self,
        source_segments: u32,
    ) -> Result<ResidencySelectionAudit, AgentError> {
        let start = self
            .plan
            .selection
            .first()
            .ok_or_else(|| invalid("empty image residency selection"))?
            .segment;
        let end = self
            .plan
            .selection
            .last()
            .ok_or_else(|| invalid("empty image residency selection"))?
            .segment
            + 1;
        Ok(ResidencySelectionAudit {
            source_history: self.source_history,
            source_projection: self.source_projection,
            source_segments,
            start,
            end,
            images: super::checked_count(self.plan.selection.len())?,
            segments: super::checked_count(
                self.plan
                    .selection
                    .iter()
                    .map(|image| image.segment)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
            )?,
            identity: self.plan.identity()?,
        })
    }
}

fn valid_plan_shape(plan: &ResidencyPlan) -> bool {
    let Ok(budget) =
        plakous_model::ResidentImageBudget::new(plan.max_images, plan.max_encoded_bytes)
    else {
        return false;
    };
    let mut after = plan.before;
    for image in &plan.selection {
        if image.segment as usize >= crate::MAX_RUNTIME_RECORDS
            || !matches!(
                (image.kind, image.part, image.call_id),
                (ImageSelectionKind::UserImage, None, None)
                    | (ImageSelectionKind::ToolResultImage, Some(_), Some(_))
            )
            || image.raw_bytes.is_some() != image.sha256.is_some()
            || image
                .sha256
                .as_deref()
                .is_some_and(|hex| plakous_model::parse_hex_lower32(hex).is_none())
        {
            return false;
        }
        let Some(count) = after.count.checked_sub(1) else {
            return false;
        };
        after.count = count;
        if let Some(bytes) = image.encoded_bytes {
            let Some(bytes) = after.encoded_bytes.checked_sub(bytes) else {
                return false;
            };
            after.encoded_bytes = bytes;
        } else {
            let Some(count) = after.unknown_bytes.checked_sub(1) else {
                return false;
            };
            after.unknown_bytes = count;
        }
    }
    !plan.before.fits(budget)
        && plan.after.fits(budget)
        && after == plan.after
        && plan.before.unknown_bytes <= plan.before.count
        && plan.after.unknown_bytes <= plan.after.count
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct ResidencyEvidence {
    pub version: u32,
    #[serde(with = "crate::runtime::operation_record::typed::stored_bytes::fixed")]
    pub workflow_id: SessionWorkflowId,
    pub source_checkpoint: CheckpointId,
    pub operation: Digest,
    pub selection: Digest,
    pub successor_history: Digest,
    pub notice_segment: Digest,
    pub replaced_images: u32,
    pub before: ImageTotals,
    pub after: ImageTotals,
    pub after_measurement: Digest,
    pub after_status: Digest,
    pub after_input_tokens: u64,
}

impl ResidencyEvidence {
    /// Whether decoded evidence is one this build writes for `workflow`.
    pub(in crate::runtime) fn admits(&self, workflow: SessionWorkflowId) -> bool {
        self.version == 3
            && self.workflow_id == workflow
            && self.replaced_images > 0
            && self.before.count.checked_sub(self.replaced_images) == Some(self.after.count)
            && self.after.encoded_bytes <= self.before.encoded_bytes
            && self.after.unknown_bytes <= self.before.unknown_bytes
    }
}

pub(in crate::runtime) fn operation_identity(
    workflow: SessionWorkflowId,
    plan: &ResidencyPlan,
    source: Digest,
    successor: &ResidencySuccessor,
) -> Result<Digest, AgentError> {
    Digest::sha256(
        DigestDomain::ProviderOperation,
        3,
        &[
            b"plakous-agent/session-image-residency-publication-v1",
            workflow.as_bytes(),
            &source.identity_bytes(),
            &plan.identity()?.identity_bytes(),
            &successor.history.identity().identity_bytes(),
            &successor.notice.identity().identity_bytes(),
        ],
    )
    .map_err(|_| invalid("image residency publication identity failed"))
}

pub(in crate::runtime) fn publication(
    source: &DriverState,
    request: &ResidencyRequest,
    evidence: &ResidencyEvidence,
) -> Result<SemanticCompactionPublication, AgentError> {
    let convert = crate::runtime::continuation::runtime_manifest_error;
    SemanticCompactionPublication::new(
        source.id(),
        evidence.operation,
        source.binding().route_binding_identity().map_err(convert)?,
        source.binding().model_binding(),
        request.source_harness_plan,
        ContextEvaluationAudit::new(
            request.before_measurement,
            request.before_status,
            request.before_input_tokens,
        )
        .map_err(convert)?,
        ContextEvaluationAudit::new(
            evidence.after_measurement,
            evidence.after_status,
            evidence.after_input_tokens,
        )
        .map_err(convert)?,
        None,
    )
    .map_err(convert)
}

pub(in crate::runtime) fn is_publication(
    record: &crate::runtime::LedgerOperation,
    workflow: SessionWorkflowId,
) -> bool {
    use crate::runtime::operation_record::typed::{
        CompactionClose, CompactionRequest, Publication, WorkflowPhase,
    };
    // The publication is the workflow's one phase: it is decided and
    // published in one commit at its success checkpoint.
    let Some(op) = record.operation().as_workflow() else {
        return false;
    };
    let CompactionRequest::Residency(request) = &op.request else {
        return false;
    };
    let [WorkflowPhase::Closed(CompactionClose::Published(Publication::Residency(evidence)))] =
        op.phases.as_slice()
    else {
        return false;
    };
    if !request.admits(workflow) || !evidence.admits(workflow) {
        return false;
    }
    let source = crate::runtime::durable::DurableSessionAddress::new(
        request.source_session,
        request.source_branch,
        request.source_checkpoint,
    );
    let Ok(identity) =
        crate::runtime::compaction::DurableCompactionIdentity::new(&request.operation_id, source)
    else {
        return false;
    };
    request.plan.identity().ok() == Some(evidence.selection)
        && identity.workflow_id == workflow
        && request.source_checkpoint == evidence.source_checkpoint
        && request.plan.before == evidence.before
        && request.plan.after == evidence.after
        && request.plan.selection.len() == evidence.replaced_images as usize
        && request.before_input_tokens > evidence.after_input_tokens
        && ContextEvaluationAudit::new(
            request.before_measurement,
            request.before_status,
            request.before_input_tokens,
        )
        .is_ok()
        && ContextEvaluationAudit::new(
            evidence.after_measurement,
            evidence.after_status,
            evidence.after_input_tokens,
        )
        .is_ok()
}
