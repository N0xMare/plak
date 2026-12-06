use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use crate::exchange::attempt::{
    ExchangeBreak, FailureRisk, PhysicalRequestOutcome, ProviderRefusal,
};
use crate::exchange::family::{Client, Response};
use crate::families::chat_completions::{
    ChatAttempt, ChatAttemptError, ChatAttemptProtocolError, ChatHttpAttemptService,
    ChatHttpErrorHead, ChatHttpHooks, ChatHttpResponseHead, ChatHttpSafety, ChatOperationBinding,
    ChatOutputLimitField, ChatReasoningReplay, ChatRequestPolicy, ChatStreamError,
    ChatStreamExtensions, PreparedChatHttpOperation, PreparedChatStreamBinding,
    ReasoningAliasPolicy, call_chat_operation, lower_request,
};
use crate::transport::{
    HeaderMap, HeaderName, HeaderValue, Method, Origin, Request, SensitiveBytes,
};
use futures_util::{Stream, stream};
use plakous_model::{
    Clock, CompiledProviderConfiguration, CountObservation, Digest, DigestDomain, LanguageModel,
    ModelError, ModelErrorContext, ModelErrorKind, ModelErrorPhase, ModelHttpStatus,
    ModelPreparationContext, ModelPreparationError, ModelPreparationErrorKind, ModelRetryRisk,
    ModelRetryability, ModelStream, PreparedCacheUse, PreparedCallRecord, PreparedModelCall,
    PreparedModelProjection, PreparedOutputLimit, PreparedTokenProjection, ProtocolId,
    ResolvedModelDescriptor, RuntimeModelAuthority, RuntimeModelAuthorityOperation,
    SystemIdGenerator, Timestamp, ValidatedRequestPlan,
};

use super::{ACCOUNTING, ChatProfile, Endpoint, FAMILY, LOWERING, PROJECTION};

pub(super) struct ChatModel {
    pub(super) clock: Arc<dyn Clock>,
    pub(super) endpoint: Endpoint,
    pub(super) client: Client,
    pub(super) authorization: Option<HeaderValue>,
    pub(super) descriptor: ResolvedModelDescriptor,
    pub(super) authority: RuntimeModelAuthority,
    pub(super) configuration: CompiledProviderConfiguration,
    pub(super) profile: ChatProfile,
}

impl std::fmt::Debug for ChatModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompatibleChatModel")
            .field("descriptor", &self.descriptor)
            .finish_non_exhaustive()
    }
}

impl LanguageModel for ChatModel {
    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        Box::pin(async move {
            RuntimeModelAuthority::new(
                &self.descriptor,
                self.authority.account_binding(),
                self.authority.credential_authority_binding(),
                self.authority.credential_generation(),
                checked_at,
                None,
            )
        })
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        let descriptor = &self.descriptor;
        let request = plan.request();
        descriptor.validate_plan_binding(&plan)?;
        descriptor.validate_plan_admission(request, &plan)?;
        context
            .authority()
            .validate(descriptor, context.prepared_at())?;
        let behavior = self.configuration.selected().behavior();
        let output = request.limits().max_output_tokens().filter(|bound| {
            behavior
                .output_bound
                .bound()
                .is_some_and(|maximum| *bound <= maximum)
        });
        let invalid = || {
            ModelPreparationError::rejected(
                ModelPreparationErrorKind::InvalidConfiguration,
                "foreign compatible Chat request",
            )
        };
        if context.authority().account_binding() != self.authority.account_binding()
            || context.authority().credential_authority_binding()
                != self.authority.credential_authority_binding()
            || context.authority().credential_generation() != self.authority.credential_generation()
            || request.selected_provider_configuration_id()
                != self.configuration.selected_identity()
            || request.effective_provider_configuration_id()
                != self.configuration.effective_identity()
            || request.reasoning() != plakous_model::ReasoningPolicy::Disabled
            || request.cache() != behavior.cache
            || request.output() != &behavior.output
            || (request.tool_choice() != &behavior.tool_choice
                && *request.tool_choice() != plakous_model::ToolChoice::None)
            || request.tools() != behavior.tools
            || !request.hosted_tools().is_empty()
            || !request.native().entries().is_empty()
            || !request.limits().stop_sequences().is_empty()
            || context.active_family_artifact().is_some()
        {
            return Err(invalid());
        }
        let output = output.ok_or_else(invalid)?;
        let policy = ChatRequestPolicy::new(
            descriptor.protocol().clone(),
            descriptor.requested_model().clone(),
            plan.binding_digest(),
            self.authority.account_binding(),
            self.configuration.selected_identity(),
            self.configuration.effective_identity(),
            output.get(),
            ChatOutputLimitField::MaxTokens,
            ChatReasoningReplay::VisibleOnly,
            None,
            request.reasoning(),
            ReasoningAliasPolicy::EitherBindFirst,
        )
        .map_err(|_| invalid())?
        .with_tool_choice_none_omits_tools(true)
        .with_tool_choice_auto_uses_default(true)
        .with_tool_strict_field(self.profile.strict_tool_schemas);
        let lowered = lower_request(&plan, &policy).map_err(|error| {
            use crate::families::chat_completions::ChatRequestErrorKind as Kind;
            let kind = match error.kind() {
                Kind::InvalidRequest => ModelPreparationErrorKind::InvalidRequest,
                Kind::UnsupportedSemantic => ModelPreparationErrorKind::UnsupportedCapability,
                Kind::ProtectedHistory => ModelPreparationErrorKind::ProtectedHistory,
            };
            ModelPreparationError::rejected(kind, error.message())
        })?;
        let body = lowered.body();
        let digest = Digest::sha256(DigestDomain::Blob, 1, &[LOWERING.as_bytes(), body])
            .map_err(|_| invalid())?;
        let size = body.len() as u64;
        let measurement = descriptor
            .context_contract()
            .and_then(|contract| contract.measurements().first())
            .ok_or_else(invalid)?;
        let observed =
            CountObservation::new(measurement.certificate_id(), measurement.revision(), size)
                .map_err(|_| invalid())?;
        let tokens = PreparedTokenProjection::new(digest, size, Some(observed))?
            .with_wire_analysis(body, None, &context)?;
        let output =
            PreparedOutputLimit::enforced_wire_maximum(output, "max_tokens", digest, LOWERING)?;
        let projection = PreparedModelProjection::new(
            descriptor,
            &plan,
            &context,
            ProtocolId::new(FAMILY).map_err(|_| invalid())?,
            LOWERING,
            PROJECTION,
            ACCOUNTING,
            digest,
            size,
            tokens,
            PreparedCacheUse::None,
            Some(output),
        )?;
        let record = PreparedCallRecord::for_prepared(descriptor, &plan, projection, &context)?;
        let stream_binding = PreparedChatStreamBinding::new(
            plan.digest(),
            descriptor.protocol().clone(),
            descriptor.requested_model().clone(),
            policy.replay_target(),
            policy.reasoning(),
            policy.reasoning_replay(),
            policy.reasoning_alias(),
            crate::families::chat_completions::ChatStreamLimits::default(),
        )
        .with_extensions(ChatStreamExtensions::Compatible {
            reasoning_field: self.profile.reasoning_field,
        });
        let operation = PreparedChatHttpOperation::new(
            ChatOperationBinding::new(
                self.authority.account_binding(),
                plan.digest(),
                lowered.operation_digest(),
                lowered.replay_safety(),
            ),
            Arc::<[u8]>::from(body),
            stream_binding,
        );
        Ok(PreparedModelCall::new(record, move |call_context| {
            Box::pin(async move {
                let (attempt, receiver) = ChatAttempt::with_event_channel(
                    operation.binding().clone(),
                    call_context,
                    std::num::NonZeroUsize::MIN,
                );
                let mut service = ChatHttpAttemptService::new(
                    self.client.clone(),
                    self.endpoint.origin.clone(),
                    operation,
                    Hooks(Arc::clone(&self)),
                    Arc::clone(&self.clock),
                    Arc::new(SystemIdGenerator),
                    Duration::from_secs(300),
                    8192,
                    false,
                );
                let future =
                    Box::pin(async move { call_chat_operation(&mut service, attempt).await });
                let joined = stream::unfold(
                    (Some(future), receiver, None, None, self),
                    |mut state| async move {
                        let item = poll_fn(|cx| {
                            if let Some(future) = &mut state.0
                                && let Poll::Ready(result) = future.as_mut().poll(cx)
                            {
                                state.0 = None;
                                state.2 = result.err();
                            }
                            loop {
                                match Pin::new(&mut state.1).poll_next(cx) {
                                    Poll::Ready(Some(Ok(event))) => {
                                        return Poll::Ready(Some(Ok(event)));
                                    }
                                    Poll::Ready(Some(Err(error))) => state.3 = Some(error),
                                    _ => break,
                                }
                            }
                            if state.0.is_some() {
                                return Poll::Pending;
                            }
                            Poll::Ready(
                                state
                                    .2
                                    .take()
                                    .map(|error| attempt_error(&state.4.descriptor, &error))
                                    .or_else(|| {
                                        state.3.take().map(|error| {
                                            model_error(
                                                &state.4.descriptor,
                                                ModelErrorKind::Protocol,
                                                error.http_status(),
                                                None,
                                            )
                                        })
                                    })
                                    .map(Err),
                            )
                        })
                        .await;
                        item.map(|event| (event, state))
                    },
                );
                Ok(Box::pin(joined) as ModelStream)
            })
        }))
    }
}

#[derive(Clone)]
struct Hooks(Arc<ChatModel>);

impl ChatHttpHooks<crate::families::chat_completions::ChatWire> for Hooks {
    type ErrorMetadata = u16;

    fn build_request(
        &self,
        client: &Client,
        origin: Origin,
        _attempt: &ChatAttempt,
        operation: &PreparedChatHttpOperation,
    ) -> Result<Request, ChatAttemptProtocolError> {
        if origin != self.0.endpoint.origin
            || operation.binding().target() != self.0.authority.account_binding()
        {
            return Err(ChatAttemptProtocolError::new(
                "foreign compatible Chat endpoint",
            ));
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("accept"),
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/json"),
        );
        if let Some(authorization) = &self.0.authorization {
            headers.insert(
                HeaderName::from_static("authorization"),
                authorization.clone(),
            );
        }
        Request::new(
            origin,
            Method::POST,
            &self.0.endpoint.path,
            headers,
            SensitiveBytes::new(operation.body().to_vec()).into_bytes(),
            client.limits(),
        )
        .map_err(|_| ChatAttemptProtocolError::new("invalid compatible Chat HTTP request"))
    }

    fn classify_response_head(
        &self,
        response: &Response,
    ) -> Result<ChatHttpResponseHead<u16>, ChatAttemptProtocolError> {
        let status = response.status().as_u16();
        if status != 200 {
            return Ok(ChatHttpResponseHead::Error(ChatHttpErrorHead {
                metadata: status,
                outcome: if matches!(status, 400 | 401 | 403 | 404 | 422 | 429) {
                    PhysicalRequestOutcome::DefiniteRejection
                } else {
                    PhysicalRequestOutcome::AmbiguousPostSend
                },
                provider_accepted: false,
            }));
        }
        if !response
            .headers()
            .get(&HeaderName::from_static("content-type"))
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"))
        {
            return Err(ChatAttemptProtocolError::new(
                "compatible Chat response was not SSE",
            ));
        }
        Ok(ChatHttpResponseHead::StreamWithoutRequestId)
    }

    fn classify_error_response(
        &self,
        status: u16,
        body: &[u8],
        _safety: ChatHttpSafety,
    ) -> ChatAttemptProtocolError {
        let error = status_error(status);
        if status == 400
            && serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|value| {
                value
                    .pointer("/error/code")
                    .and_then(serde_json::Value::as_str)
                    == Some("context_length_exceeded")
            })
        {
            return error.with_context_overflow();
        }
        error
    }

    fn classify_transport_failure(
        &self,
        _: crate::transport::Failure,
        _: Option<&str>,
    ) -> ChatAttemptProtocolError {
        ChatAttemptProtocolError::new("compatible Chat transport failed")
    }

    fn cancellation_error(&self) -> ChatAttemptProtocolError {
        ChatAttemptProtocolError::new("compatible Chat operation cancelled")
    }

    fn classify_stream_error(&self, error: ChatStreamError) -> ChatAttemptProtocolError {
        error.http_status().map_or_else(
            || ChatAttemptProtocolError::new("invalid compatible Chat stream"),
            status_error,
        )
    }
}

fn status_error(status: u16) -> ChatAttemptProtocolError {
    let mut error = ChatAttemptProtocolError::new("compatible Chat provider rejected the request");
    if let Ok(status) = ModelHttpStatus::new(status) {
        error = error.with_http_status(status);
    }
    if let Some(refusal) = ProviderRefusal::from_http_status(status) {
        error = error.with_refusal(refusal);
    }
    error
}

fn attempt_error(descriptor: &ResolvedModelDescriptor, error: &ChatAttemptError) -> ModelError {
    let status = error.http_status();
    let kind = match (error, status.map(ModelHttpStatus::get)) {
        (ChatAttemptError::Cancelled { .. }, _) => ModelErrorKind::Cancelled,
        _ if error.context_overflow() => ModelErrorKind::ContextLimit,
        _ if error.usage_limit() => ModelErrorKind::QuotaExceeded,
        (ChatAttemptError::Unavailable, _) | (_, Some(404 | 500..=503 | 505..=599)) => {
            ModelErrorKind::Unavailable
        }
        (_, Some(400 | 422)) => ModelErrorKind::InvalidRequest,
        (_, Some(401)) => ModelErrorKind::Authentication,
        (_, Some(403)) => ModelErrorKind::Authorization,
        (_, Some(408 | 504)) => ModelErrorKind::Timeout,
        (_, Some(429)) => ModelErrorKind::RateLimited,
        _ if error.exchange_break() == ExchangeBreak::Transport => ModelErrorKind::Transport,
        _ => ModelErrorKind::Protocol,
    };
    model_error(
        descriptor,
        kind,
        status,
        error
            .facts()
            .map(crate::exchange::attempt::TerminalFacts::failure_risk),
    )
}

fn model_error(
    descriptor: &ResolvedModelDescriptor,
    kind: ModelErrorKind,
    status: Option<ModelHttpStatus>,
    risk: Option<FailureRisk>,
) -> ModelError {
    let message = "compatible Chat operation failed";
    let retry = match risk {
        Some(FailureRisk::DuplicateInferenceOrBilling) => ModelRetryability::Unsafe {
            risk: ModelRetryRisk::DuplicateInferenceOrBilling,
        },
        Some(FailureRisk::HostedEffect) => ModelRetryability::Unsafe {
            risk: ModelRetryRisk::ProviderHostedEffect,
        },
        _ => ModelRetryability::Permanent,
    };
    ModelErrorContext::new(
        descriptor.protocol().clone(),
        descriptor.route().clone(),
        descriptor.requested_model().clone(),
        ModelErrorPhase::Terminal,
        retry,
    )
    .map(|context| match status {
        Some(status) => context.with_http_status(status),
        None => context,
    })
    .and_then(|context| ModelError::contextual(kind, message, context))
    .unwrap_or_else(|_| ModelError::new(kind, message))
}
