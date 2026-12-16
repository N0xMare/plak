//! Shared lifecycle for subscription routes backed by a renewable Responses service.

use crate::families::responses::{
    CanonicalIdSources, PreparedResponsesAttempt, PreparedResponsesModelExecution,
    ResponsesCanonicalDialectData, ResponsesHttpService, ResponsesModelErrorHook,
    start_prepared_responses_model_call,
};
use plakous_model::{
    Clock, ModelPreparationError, ModelPreparationErrorKind, PreparedCallRecord, PreparedModelCall,
    ResolvedModelDescriptor, RuntimeModelAuthorityError as AuthorityError, ValidatedRequestPlan,
};
use std::{sync::Arc, time::Duration};

#[cfg(test)]
pub(crate) mod fixture;

pub(crate) fn validate_tool_target(
    descriptor: &ResolvedModelDescriptor,
    plan: &ValidatedRequestPlan,
    label: &str,
) -> Result<(), ModelPreparationError> {
    let Some(projection) = plan.request().tool_projection() else {
        return Ok(());
    };
    let target = projection.target();
    if target.protocol() != descriptor.protocol().as_str()
        || target.integration_profile() != descriptor.profile().as_str()
        || target.family()
            != descriptor
                .model_family()
                .map_or("", plakous_model::ModelFamilyId::as_str)
        || target.requested_model() != descriptor.requested_model().as_str()
        || target.effective_model() != descriptor.requested_model().as_str()
    {
        return Err(ModelPreparationError::rejected(
            ModelPreparationErrorKind::InvalidConfiguration,
            format!("{label} compiled tool projection does not match the admitted exact target"),
        ));
    }
    Ok(())
}

// Observing the custodian can itself fail. Only a successfully read stale
// selection is waitable, and renewal still rechecks the target under its lock.
pub(crate) async fn wait_for_ready<S, Observe, Renew>(
    replaced: impl Fn() -> Result<bool, AuthorityError>,
    observe: impl Fn() -> Observe,
    renew: impl Fn(S) -> Renew,
) -> Result<(), AuthorityError>
where
    S: PartialEq + Clone,
    Observe: Future<Output = Result<Result<S, AuthorityError>, AuthorityError>>,
    Renew: Future<Output = Result<bool, AuthorityError>>,
{
    let initial = Duration::from_millis(250);
    let mut delay = initial;
    let mut previous = None;
    while !replaced()? {
        let observation = observe().await?;
        if previous.as_ref() != Some(&observation) {
            delay = initial;
        }
        previous = Some(observation.clone());
        match observation {
            Ok(selection) => {
                if renew(selection).await? {
                    return Ok(());
                }
            }
            Err(AuthorityError::AwaitingCredential | AuthorityError::Stale) => {}
            Err(error) => return Err(error),
        }
        crate::exchange::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(2));
    }
    Ok(())
}

pub(crate) struct Execution {
    pub(crate) attempt: PreparedResponsesAttempt,
    pub(crate) canonical: ResponsesCanonicalDialectData,
    pub(crate) plan: ValidatedRequestPlan,
    pub(crate) descriptor: ResolvedModelDescriptor,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) capacity: usize,
    pub(crate) error_hook: Option<ResponsesModelErrorHook>,
    pub(crate) content_filter_retry: Option<bool>,
    pub(crate) invalid_binding: &'static str,
    pub(crate) deferred: bool,
}

impl Execution {
    // Capture the prepared attempt now, but pick up the current service only
    // on first poll: an intervening renewal may have replaced its receipt.
    pub(crate) fn prepare_call<D: Send + Sync + 'static, G: Send + 'static>(
        self,
        record: PreparedCallRecord,
        deadline: impl FnOnce() -> crate::exchange::time::Instant + Send + 'static,
        current_service: impl FnOnce() -> Result<Arc<ResponsesHttpService<D, G>>, AuthorityError>
        + Send
        + 'static,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        let binding = self.attempt.authority().artifact_binding().clone();
        let mut execution = PreparedResponsesModelExecution::new(
            self.attempt,
            self.canonical,
            CanonicalIdSources::with_clock(Arc::clone(&self.clock)),
            CanonicalIdSources::with_clock(Arc::clone(&self.clock)),
            self.plan,
            binding,
            self.clock,
            self.descriptor,
            self.capacity,
            self.error_hook,
        )
        .map_err(|_| {
            ModelPreparationError::rejected(
                ModelPreparationErrorKind::InvalidConfiguration,
                self.invalid_binding,
            )
        })?;
        if let Some(sampling) = self.content_filter_retry {
            execution = execution.with_content_filter_retry(sampling);
        }
        Ok(PreparedModelCall::new(record, move |context| {
            Box::pin(async move {
                let service = current_service().map_err(ModelPreparationError::from)?;
                start_prepared_responses_model_call(execution, service, context, deadline()).await
            })
        })
        .with_deferred_dispatch(self.deferred))
    }
}
