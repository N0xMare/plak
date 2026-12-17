//! Source-derived context for an offline placeholder publication.

use super::DurableCompactionIdentity;
use super::placeholder::PlaceholderSuccessor;
use crate::manifest::RuntimeContextState;
use crate::runtime::continuation::runtime_manifest_error;
use crate::{
    AgentError, AgentErrorKind, ContextEvaluationAudit, DriverState, SemanticCompactionPublication,
};
use plakous_model::{Digest, DigestDomain};

impl PlaceholderSuccessor {
    /// Publication and replay must bind the same input
    /// while recording the exact, unprojected source in the context.
    pub(in crate::runtime) fn publication(
        &self,
        source: &DriverState,
        identity: DurableCompactionIdentity,
        input: Digest,
        harness_plan: Digest,
        before: ContextEvaluationAudit,
        after: ContextEvaluationAudit,
    ) -> Result<(Digest, RuntimeContextState), AgentError> {
        let canonical = source.canonical();
        let history = canonical.history();
        let operation = Digest::sha256(
            DigestDomain::ProviderOperation,
            3,
            &[
                b"plakous-agent/session-tool-result-placeholders-publication-v1",
                identity.workflow_id.as_bytes(),
                &input.identity_bytes(),
                &self.history.identity().identity_bytes(),
                &self.notice.identity().identity_bytes(),
            ],
        )
        .map_err(|_| {
            AgentError::new(
                AgentErrorKind::Identity,
                "tool-result placeholders publication identity failed",
            )
        })?;
        let publication = SemanticCompactionPublication::new(
            source.id(),
            operation,
            source
                .binding()
                .route_binding_identity()
                .map_err(runtime_manifest_error)?,
            source.binding().model_binding(),
            harness_plan,
            before,
            after,
            None,
        )
        .map_err(runtime_manifest_error)?;
        let context = canonical
            .context()
            .retained_for_exact_resume()
            .successful_tool_result_placeholders(
                &publication,
                &self.notice,
                &self.history,
                history.identity(),
                canonical.projection().identity(),
                self.selected_start,
                self.selected_end,
                self.replaced_results,
                u32::try_from(history.segments().len()).map_err(|_| {
                    AgentError::new(
                        AgentErrorKind::Internal,
                        "placeholders source segment count is out of range",
                    )
                })?,
            )
            .map_err(runtime_manifest_error)?;
        Ok((operation, context))
    }
}
