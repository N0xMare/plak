use super::common_error::{map_credential_status, map_optional_credential_status};
use super::login::{PendingCompatibilityConsent, complete_pending_with_consent};
use super::online::{Dialect, Gate, LocalLogin, manager_operations, map_offline_lifecycle};
use super::resolution::{ExactNativeEvidence, resolve_receipt, responses_configuration_error};
use super::vertical::{NativeFuture, NativeVertical, NativeVerticalEntry, compatibility_notice};
use super::{
    Arc, CompatibilityNotice, CompiledProviderConfiguration, NativeAuthStatus,
    NativeLoginCompletion, NativeLoginInstructions, NativeLoginMode, NativeModelResolutionError,
    NativeModelSelector, NativeModelSummary, NativeModelVisibility, NativeProvider,
    NativeSubscriptionError, NativeSubscriptions, PendingNativeLogin, ResolvedNativeModel,
    RuntimeModelAuthority, SelectedProviderConfiguration, SessionLineage, SubscriptionRequestGate,
    SubscriptionResolutionEvidence, SubscriptionUsageRead, Timestamp, credential_refresh_observer,
    run_blocking, unix_now,
};
use plakous_providers::auth::{
    PrivateStoreError as StoreError,
    custody::{CredentialCustodian, CustodySlot},
};
use plakous_providers::transport::Client;
use plakous_providers::xai::{XaiNativeAuthError as AuthError, XaiNativeAuthManager as Manager};

pub(super) fn xai_native_http_config()
-> Result<plakous_providers::xai::StandardXaiHttpConfig, NativeSubscriptionError> {
    plakous_providers::xai::StandardXaiHttpConfig::new(
        super::responses_budget::NATIVE_INFERENCE_OPERATION_TIMEOUT,
        plakous_providers::xai::StandardXaiHttpConfig::default().event_channel_capacity(),
        plakous_providers::xai::StandardXaiHttpConfig::default().responses_limits(),
    )
    .map_err(|_| NativeSubscriptionError::Internal)
}

pub(super) fn xai_inference_client(
    observer: Option<Arc<dyn plakous_providers::transport::ExchangeObserver>>,
) -> Result<Client, NativeSubscriptionError> {
    Client::new_http1(plakous_providers::transport::Limits::for_streaming_inference())
        .map(|client| client.pooled().with_observer(observer))
        .map_err(|_| NativeSubscriptionError::Internal)
}

impl Dialect for Manager {
    const PROVIDER: NativeProvider = NativeProvider::Xai;
    type Acceptance = plakous_providers::xai::XaiCompatibilityAcceptance;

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

    async fn gateway(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
        acceptance: Self::Acceptance,
    ) -> Result<Self, NativeSubscriptionError> {
        Self::custodied(custodian, slot, client, acceptance)
            .await
            .map_err(map_xai_error)
    }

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
    ) -> impl Future<Output = Result<Box<dyn super::login::NativePendingLogin>, NativeSubscriptionError>>
    {
        // Grok Build always presents a paste code, even on the local machine.
        std::future::ready(
            self.begin_remote_browser_login()
                .map(|login| {
                    Box::new(PendingLogin(login)) as Box<dyn super::login::NativePendingLogin>
                })
                .map_err(map_xai_error),
        )
    }
}

impl NativeSubscriptions {
    /// The selectable models of a fresh SuperGrok catalog.
    pub(super) async fn xai_catalog_models(
        &self,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> Result<Vec<NativeModelSummary>, NativeSubscriptionError> {
        {
            let online = self.online::<Manager>(None).await?;
            online
                .manager
                .refresh_if_needed()
                .await
                .map_err(map_xai_error)?;
        }
        let online = self.online::<Manager>(Some(gate)).await?;
        let receipt = online
            .manager
            .refresh_catalog()
            .await
            .map_err(map_xai_error)?;
        Ok(receipt
            .entries()
            .iter()
            .filter(|entry| facade_xai_model_is_selectable(entry.model().as_str()))
            .map(|entry| NativeModelSummary {
                unavailable_reason: None,
                exact_id: entry.model().as_str().to_owned(),
                visibility: NativeModelVisibility::List,
                native_tool_mode: None,
                streaming: true,
                tools: true,
                reasoning_efforts:
                    plakous_providers::xai::subscription_model_reasoning_effort_options(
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
}

pub(super) fn map_xai_offline_status(
    status: plakous_providers::xai::XaiOfflineCredentialStatus,
) -> NativeAuthStatus {
    if status == plakous_providers::xai::XaiOfflineCredentialStatus::LoginRequired {
        NativeAuthStatus::Quarantined
    } else {
        map_offline_lifecycle(status)
    }
}
#[allow(
    clippy::match_same_arms,
    reason = "unknown non-exhaustive provider failures map to one redacted internal category"
)]
pub(super) fn map_xai_error(
    error: plakous_providers::xai::XaiNativeAuthError,
) -> NativeSubscriptionError {
    let mapped = match &error {
        AuthError::CompatibilityDrift(reason) => NativeSubscriptionError::CompatibilityDrift {
            provider: NativeProvider::Xai,
            reason: reason.clone(),
        },
        AuthError::CompatibilityNotAccepted => NativeSubscriptionError::AcceptanceRequired,
        AuthError::CompatibilityInactive => NativeSubscriptionError::ProfileInactive,
        AuthError::Store(StoreError::ForeignProfile) | AuthError::StoredCredentialFormatRetired => {
            NativeSubscriptionError::CredentialProfileChanged
        }
        AuthError::Store(StoreError::WrittenByNewerBuild)
        | AuthError::StoredCredentialWrittenByNewerBuild => {
            NativeSubscriptionError::CredentialWrittenByNewerBuild
        }
        AuthError::Store(StoreError::StoreBusy) => NativeSubscriptionError::AccountBusy,
        AuthError::Store(_) => NativeSubscriptionError::UnsafeStorage,
        AuthError::Custodied => NativeSubscriptionError::GatewayCustody,
        AuthError::NotLoggedIn | AuthError::NotReady | AuthError::RefreshQuarantined => {
            NativeSubscriptionError::CredentialUnavailable
        }
        AuthError::CatalogUnavailable
        | AuthError::RequestedModelNotAdmitted
        | AuthError::Model(_)
        | AuthError::LanguageModel(_) => NativeSubscriptionError::ModelUnavailable,
        AuthError::Request | AuthError::HttpRequest(_) => NativeSubscriptionError::Transport(None),
        AuthError::Lookup(error) => error.exhaustion().map_or(
            NativeSubscriptionError::Internal,
            |(attempts, cause, retry_after)| NativeSubscriptionError::ModelLookup {
                attempts,
                cause,
                retry_after,
            },
        ),
        AuthError::Transport(cause) => NativeSubscriptionError::Transport(*cause),
        AuthError::LoginTokenExchange => NativeSubscriptionError::LoginTokenExchange,
        AuthError::LoginSigningKeys => NativeSubscriptionError::LoginSigningKeys,
        AuthError::LoginAccountVerification => NativeSubscriptionError::LoginAccountVerification,
        AuthError::LoginPersistence => NativeSubscriptionError::LoginPersistence,
        AuthError::AccountReplacementRefused => NativeSubscriptionError::AccountReplacementRefused,
        AuthError::InvalidCallback => NativeSubscriptionError::InvalidCallback,
        AuthError::LoginExpired => NativeSubscriptionError::InvalidCallback,
        AuthError::RandomnessUnavailable
        | AuthError::LoopbackUnavailable
        | AuthError::AuthorizationDenied
        | AuthError::InvalidTokenResponse(_)
        | AuthError::InvalidIdToken(_)
        | AuthError::InvalidJwks
        | AuthError::UnknownSigningKey
        | AuthError::AccountChanged
        | AuthError::SelectionChanged
        | AuthError::InvalidStoredCredential
        | AuthError::HttpStatus(_) => NativeSubscriptionError::Authentication,
        AuthError::Binding(_)
        | AuthError::CredentialValue(_)
        | AuthError::Route(_)
        | AuthError::Identity(_) => NativeSubscriptionError::Internal,
        _ => NativeSubscriptionError::Internal,
    };
    drop(error);
    mapped
}
pub(super) fn facade_xai_model_is_selectable(model_id: &str) -> bool {
    plakous_providers::xai::is_subscription_coding_model_id(model_id)
}
struct PendingLogin(plakous_providers::xai::XaiRemoteBrowserLogin);
impl super::login::NativePendingLogin for PendingLogin {
    fn keep_signed_in_account(&mut self) {
        self.0
            .set_replacement(plakous_providers::auth::LoginReplacement::SameAccount);
    }
    fn validate_remote_input(&self, input: &str) -> Result<(), NativeSubscriptionError> {
        self.0
            .validate_authorization_input(input)
            .map_err(map_xai_error)
    }
    fn instructions(&self) -> NativeLoginInstructions<'_> {
        NativeLoginInstructions {
            verification_uri: self.0.authorization_url(),
            completion: NativeLoginCompletion::AuthorizationCodeOrRedirectUrl,
            device_code: None,
        }
    }
    fn complete(
        self: Box<Self>,
        _consent: PendingCompatibilityConsent,
    ) -> NativeFuture<'static, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async { Err(NativeSubscriptionError::Internal) })
    }
    fn complete_remote(
        self: Box<Self>,
        consent: PendingCompatibilityConsent,
        authorization_input: &str,
    ) -> NativeFuture<'_, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            complete_pending_with_consent(&consent, unix_now, || async move {
                self.0
                    .complete(authorization_input)
                    .await
                    .map(|status| map_credential_status(status.status()))
                    .map_err(map_xai_error)
            })
            .await
        })
    }
}
impl NativeVertical for Vertical {
    manager_operations!(Manager, map_xai_error, refresh_now, |manager| manager
        .status()
        .map(|status| map_optional_credential_status(
            status.map(|value| value.status())
        )));

    fn route_ids(&self) -> super::provider::RoutePins {
        use plakous_providers::xai;
        super::provider::RoutePins {
            protocol: xai::SUPERGROK_RESPONSES_DIALECT.protocol_id(),
            route: xai::SUPERGROK_RESPONSES_DIALECT.route().route_id(),
            adapter_revision: xai::XAI_RESPONSES_ADAPTER_REVISION,
            source_revision: xai::XAI_GROK_BUILD_SOURCE_REVISION,
        }
    }
    fn hosted_retrieval(&self) -> plakous_model::HostedRetrievalTable {
        plakous_providers::xai::SUPERGROK_HOSTED_RETRIEVAL
    }
    fn maximum_output_tokens(&self, model: &str) -> Option<u32> {
        plakous_providers::xai::grok_max_output_tokens(model)
    }
    compatibility_notice!(
        plakous_providers::xai::XaiSubscriptionIntegrationProfile,
        official_model_source_revision
    );
    super::online::offline_operations!(
        plakous_providers::xai::XaiOfflineSelectedSlot,
        map_xai_error,
        map_xai_offline_status
    );
    fn revoke<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<'a, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            {
                subscriptions
                    .online::<Manager>(None)
                    .await?
                    .manager
                    .revoke()
                    .await
                    .map_err(map_xai_error)?;
                Ok(NativeAuthStatus::Revoked)
            }
        })
    }
    fn catalog<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> NativeFuture<'a, Result<Vec<NativeModelSummary>, NativeSubscriptionError>> {
        Box::pin(async move { subscriptions.xai_catalog_models(gate).await })
    }
    fn resolve<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        model_selector: &'a NativeModelSelector,
        gate: Arc<dyn SubscriptionRequestGate>,
        attach: bool,
        _lineage: SessionLineage,
    ) -> NativeFuture<
        'a,
        Result<(ResolvedNativeModel, Option<RuntimeModelAuthority>), NativeModelResolutionError>,
    > {
        Box::pin(async move {
            {
                let NativeModelSelector::Exact(selected_model) = model_selector else {
                    return Err(NativeModelResolutionError::before_selection(
                        NativeSubscriptionError::ModelUnavailable,
                    ));
                };
                let selected_model = selected_model.clone();
                let online =
                    subscriptions
                        .online::<Manager>(Some(gate))
                        .await
                        .map_err(|error| {
                            NativeModelResolutionError::after_selection(
                                selected_model.clone(),
                                error,
                            )
                        })?;
                let config = xai_native_http_config().map_err(|error| {
                    NativeModelResolutionError::after_selection(selected_model.clone(), error)
                })?;
                let inference_client = subscriptions.route_client(
                    xai_inference_client(subscriptions.exchange_observer.clone()).map_err(
                        |error| {
                            NativeModelResolutionError::after_selection(
                                selected_model.clone(),
                                error,
                            )
                        },
                    )?,
                );
                #[cfg(test)]
                let inference_client = subscriptions
                    .xai_test_transport
                    .clone()
                    .unwrap_or(inference_client);
                let (model, resolution, retrieval, images) = online
                    .manager
                    .resolve_model_with_retrieval(selected_model.as_str(), inference_client, config)
                    .await
                    .map_err(|error| {
                        NativeModelResolutionError::after_selection(
                            selected_model.clone(),
                            map_xai_error(error),
                        )
                    })?;
                let (descriptor, evidence, compile_authority) =
                    resolve_receipt!(Xai, resolution, selected_model, attach);
                Ok((
                    ResolvedNativeModel {
                        service_tiers: Vec::new(),
                        selected_model,
                        descriptor,
                        model,
                        evidence,
                        retrieval: Some(Arc::new(
                            crate::responses_retrieval::XaiRetrievalPort::new(retrieval),
                        )),
                        image_gen: Some(Arc::new(crate::responses_images::XaiImagePort::new(
                            images,
                        ))),
                    },
                    compile_authority,
                ))
            }
        })
    }
    fn configure(
        &self,
        selected: &SelectedProviderConfiguration,
        resolved: &ResolvedNativeModel,
        authority: &RuntimeModelAuthority,
    ) -> Result<CompiledProviderConfiguration, NativeModelResolutionError> {
        let requested_model = selected.route().requested_model().clone();
        let Some(ExactNativeEvidence::Xai(evidence)) = &resolved.evidence.exact else {
            return Err(NativeModelResolutionError::after_selection(
                requested_model,
                NativeSubscriptionError::Internal,
            ));
        };
        plakous_providers::xai::compile_supergrok_subscription_configuration(
            selected, authority, evidence,
        )
        .map_err(|error| {
            NativeModelResolutionError::after_selection(
                requested_model,
                responses_configuration_error(error),
            )
        })
    }
}

struct Vertical;
pub(super) static ENTRY: NativeVerticalEntry = NativeVerticalEntry {
    provider: NativeProvider::Xai,
    vertical: &Vertical,
};
