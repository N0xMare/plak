use super::online::{
    Dialect, Gate, LocalLogin, inference_client, manager_operations, map_offline_lifecycle,
};
use super::paste::{login_error, map_optional_credential_status, paste_login};
use super::resolution::{ExactNativeEvidence, resolve_receipt, responses_configuration_error};
use super::vertical::{NativeFuture, NativeVertical, Operation, Resolution, compatibility_notice};
use super::{
    Arc, CompatibilityNotice, CompiledProviderConfiguration, ModelId, NativeAuthStatus,
    NativeLoginMode, NativeModelSummary, NativeModelVisibility, NativeProvider,
    NativeSubscriptionError, NativeSubscriptions, PendingNativeLogin, ResolvedNativeModel,
    RuntimeModelAuthority, SelectedProviderConfiguration, SessionLineage, SubscriptionRequestGate,
    SubscriptionResolutionEvidence, SubscriptionUsageRead, Timestamp, credential_refresh_observer,
    run_blocking, unix_now,
};
use plakous_providers::transport::Client;
use plakous_providers::xai::{
    self, StandardXaiHttpConfig, XaiNativeAuthError as AuthError, XaiNativeAuthManager as Manager,
};

pub(super) fn xai_native_http_config() -> Result<StandardXaiHttpConfig, NativeSubscriptionError> {
    let defaults = StandardXaiHttpConfig::default();
    StandardXaiHttpConfig::new(
        super::responses_budget::NATIVE_INFERENCE_OPERATION_TIMEOUT,
        defaults.event_channel_capacity(),
        defaults.responses_limits(),
    )
    .map_err(|_| NativeSubscriptionError::Internal)
}

impl Dialect for Manager {
    const PROVIDER: NativeProvider = NativeProvider::Xai;
    type Acceptance = xai::XaiCompatibilityAcceptance;

    fn accept(
        notice: CompatibilityNotice,
        at: Timestamp,
    ) -> Result<Self::Acceptance, NativeSubscriptionError> {
        let secondary = notice
            .secondary_source_revision
            .ok_or(NativeSubscriptionError::Internal)?;
        Self::Acceptance::accept_exact(
            notice.profile_id,
            notice.source_revision,
            secondary,
            notice.notice_revision,
            notice.kill_switch_revision,
            at,
        )
        .map_err(map_xai_error)
    }

    fn local(
        _: &NativeSubscriptions,
        login: &LocalLogin,
        client: Client,
        acceptance: Self::Acceptance,
    ) -> Result<Self, NativeSubscriptionError> {
        Self::open_selected_slot(&login.path, login.slot.clone(), client, acceptance)
            .map_err(map_xai_error)
    }

    super::online::gateway_manager!(map_xai_error);

    fn bind(
        mut self,
        subscriptions: &NativeSubscriptions,
        gate: Gate,
    ) -> Result<Self, NativeSubscriptionError> {
        if subscriptions.gateway.is_none() {
            let scope = subscriptions.state.source_scope();
            if let Some(observer) = credential_refresh_observer(Self::PROVIDER, scope.clone()) {
                self = self
                    .with_credential_refresh_observer(observer)
                    .map_err(map_xai_error)?;
            }
            if let Some(scope) = scope {
                self = self
                    .with_credential_source_scope(scope)
                    .map_err(map_xai_error)?;
            }
        }
        self = self
            .with_catalog_observer(subscriptions.exchange_observer.clone())
            .map_err(map_xai_error)?;
        if !subscriptions.catalog_retries {
            self = self.without_catalog_retries().map_err(map_xai_error)?;
        }
        if let Some(gate) = gate {
            self = self
                .with_subscription_request_gate(gate)
                .map_err(map_xai_error)?;
        }
        Ok(self)
    }

    fn begin(
        self: Arc<Self>,
        _: NativeLoginMode,
    ) -> impl Future<Output = super::online::StartedLogin> {
        // Grok Build always presents a paste code, even on the local machine.
        std::future::ready(
            self.begin_remote_browser_login()
                .map(|login| Box::new(login) as _)
                .map_err(map_xai_error),
        )
    }
}

paste_login!(xai::XaiRemoteBrowserLogin, map_xai_error, |_| unix_now());

fn map_xai_offline_status(status: xai::XaiOfflineCredentialStatus) -> NativeAuthStatus {
    if status == xai::XaiOfflineCredentialStatus::LoginRequired {
        NativeAuthStatus::Quarantined
    } else {
        map_offline_lifecycle(status)
    }
}

pub(super) fn map_xai_error(error: AuthError) -> NativeSubscriptionError {
    login_error!(error,
        AuthError::Custodied => Refusal::GatewayCustody,
        AuthError::CatalogUnavailable | AuthError::RequestedModelNotAdmitted
            | AuthError::Model(_) | AuthError::LanguageModel(_) => Refusal::ModelUnavailable,
        AuthError::Request => Refusal::Transport(None),
        AuthError::Lookup(error) => error.exhaustion().map_or(Refusal::Internal, |(attempts, cause, retry_after)| Refusal::ModelLookup { attempts, cause, retry_after }),
        AuthError::LoginSigningKeys => Refusal::LoginSigningKeys,
        AuthError::AccountReplacementRefused => Refusal::AccountReplacementRefused,
        AuthError::RandomnessUnavailable | AuthError::LoopbackUnavailable | AuthError::AuthorizationDenied
            | AuthError::InvalidTokenResponse(_) | AuthError::InvalidIdToken(_) | AuthError::InvalidJwks
            | AuthError::UnknownSigningKey | AuthError::AccountChanged | AuthError::SelectionChanged
            | AuthError::InvalidStoredCredential | AuthError::HttpStatus(_) => Refusal::Authentication,
    )
}

async fn catalog(
    subscriptions: &NativeSubscriptions,
    gate: Arc<dyn SubscriptionRequestGate>,
) -> Result<Vec<NativeModelSummary>, NativeSubscriptionError> {
    // The catalog gate grants no refresh requests.
    subscriptions
        .online::<Manager>(None)
        .await?
        .manager
        .refresh_if_needed()
        .await
        .map_err(map_xai_error)?;
    let online = subscriptions.online::<Manager>(Some(gate)).await?;
    let receipt = online
        .manager
        .refresh_catalog()
        .await
        .map_err(map_xai_error)?;
    Ok(receipt
        .entries()
        .iter()
        .filter(|entry| xai::is_subscription_coding_model_id(entry.model().as_str()))
        .map(|entry| NativeModelSummary {
            unavailable_reason: None,
            exact_id: entry.model().as_str().to_owned(),
            visibility: NativeModelVisibility::List,
            native_tool_mode: None,
            streaming: true,
            tools: true,
            reasoning_efforts: xai::subscription_model_reasoning_effort_options(
                entry.model().as_str(),
            )
            .to_vec(),
            default_reasoning_effort: None,
            service_tiers: Vec::new(),
            default_service_tier: None,
            reported_context_length: Some(u64::from(
                entry.diagnostics().reported_context_length().get(),
            )),
        })
        .collect())
}

pub(super) struct Vertical;

impl NativeVertical for Vertical {
    manager_operations!(map_xai_error, refresh_now, |status| {
        map_optional_credential_status(status.map(|value| value.status()))
    });
    compatibility_notice!(
        xai::XaiSubscriptionIntegrationProfile,
        official_model_source_revision
    );
    super::online::offline_operations!(
        xai::XaiOfflineSelectedSlot,
        map_xai_error,
        map_xai_offline_status
    );

    fn route_ids(&self) -> super::provider::RoutePins {
        super::provider::RoutePins {
            protocol: xai::SUPERGROK_RESPONSES_DIALECT.protocol_id(),
            route: xai::SUPERGROK_RESPONSES_DIALECT.route().route_id(),
            adapter_revision: xai::XAI_RESPONSES_ADAPTER_REVISION,
            source_revision: xai::XAI_GROK_BUILD_SOURCE_REVISION,
        }
    }

    fn hosted_retrieval(&self) -> plakous_model::HostedRetrievalTable {
        xai::SUPERGROK_HOSTED_RETRIEVAL
    }

    fn maximum_output_tokens(&self, model: &str) -> Option<u32> {
        xai::grok_max_output_tokens(model)
    }

    fn revoke<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> Operation<'a, NativeAuthStatus> {
        Box::pin(async move {
            subscriptions
                .online::<Manager>(None)
                .await?
                .manager
                .revoke()
                .await
                .map_err(map_xai_error)?;
            Ok(NativeAuthStatus::Revoked)
        })
    }

    fn resolve<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        selected_model: ModelId,
        gate: Arc<dyn SubscriptionRequestGate>,
        attach: bool,
        _lineage: SessionLineage,
    ) -> Operation<'a, Resolution> {
        Box::pin(async move {
            let online = subscriptions.online::<Manager>(Some(gate)).await?;
            let config = xai_native_http_config()?;
            let client = subscriptions
                .route_client(inference_client(subscriptions.exchange_observer.clone())?);
            #[cfg(test)]
            let client = subscriptions.xai_test_transport.clone().unwrap_or(client);
            let (model, resolution, retrieval, images) = online
                .manager
                .resolve_model_with_retrieval(selected_model.as_str(), client, config)
                .await
                .map_err(map_xai_error)?;
            let (descriptor, evidence, authority) = resolve_receipt!(Xai, resolution, attach);
            Ok((
                ResolvedNativeModel {
                    service_tiers: Vec::new(),
                    selected_model,
                    descriptor,
                    model,
                    evidence,
                    retrieval: Some(Arc::new(crate::responses_retrieval::XaiRetrievalPort::new(
                        retrieval,
                    ))),
                    image_gen: Some(Arc::new(crate::responses_images::XaiImagePort::new(images))),
                },
                authority,
            ))
        })
    }

    fn configure(
        &self,
        selected: &SelectedProviderConfiguration,
        resolved: &ResolvedNativeModel,
        authority: &RuntimeModelAuthority,
    ) -> Result<CompiledProviderConfiguration, NativeSubscriptionError> {
        let Some(ExactNativeEvidence::Xai(evidence)) = &resolved.evidence.exact else {
            return Err(NativeSubscriptionError::Internal);
        };
        xai::compile_supergrok_subscription_configuration(selected, authority, evidence)
            .map_err(responses_configuration_error)
    }
}
