use super::login::{
    NativePendingLogin, PendingCompatibilityConsent, complete_pending_with_consent,
};
use super::online::{Dialect, Gate, LocalLogin, manager_operations};
use super::resolution::{ExactNativeEvidence, resolve_receipt, responses_configuration_error};
use super::vertical::{NativeFuture, NativeVertical, NativeVerticalEntry, compatibility_notice};
use super::{
    Arc, CompatibilityNotice, CompiledProviderConfiguration, ModelId, NativeAuthStatus,
    NativeDeviceCode, NativeLoginCompletion, NativeLoginInstructions, NativeLoginMode,
    NativeModelResolutionError, NativeModelSelector, NativeModelSummary, NativeModelVisibility,
    NativeProvider, NativeServiceTierSummary, NativeSubscriptionError, NativeSubscriptions,
    NativeToolMode, PendingNativeLogin, ResolvedNativeModel, RuntimeModelAuthority,
    SelectedProviderConfiguration, SessionLineage, SubscriptionRequestGate,
    SubscriptionResolutionEvidence, SubscriptionUsageRead, Timestamp, credential_refresh_observer,
    guidance, run_blocking, unix_now,
};
use plakous_providers::auth::custody::{CredentialCustodian, CustodySlot};
use plakous_providers::openai::{
    CodexSubscriptionCredentialManager as Manager, NativeCodexAuthError as AuthError,
};
use plakous_providers::transport::Client;

pub(super) fn codex_native_http_config()
-> Result<plakous_providers::openai::StandardOpenAiHttpConfig, NativeSubscriptionError> {
    plakous_providers::openai::StandardOpenAiHttpConfig::new(
        super::responses_budget::NATIVE_INFERENCE_OPERATION_TIMEOUT,
        plakous_providers::openai::StandardOpenAiHttpConfig::default().event_channel_capacity(),
        plakous_providers::openai::StandardOpenAiHttpConfig::default().responses_limits(),
    )
    .map_err(|_| NativeSubscriptionError::Internal)
}

impl Dialect for Manager {
    const PROVIDER: NativeProvider = NativeProvider::Codex;
    type Acceptance = plakous_providers::openai::CodexCompatibilityAcceptance;

    fn accept(
        notice: CompatibilityNotice,
        at: Timestamp,
    ) -> Result<Self::Acceptance, NativeSubscriptionError> {
        Self::Acceptance::accept_exact(
            notice.profile_id,
            notice.source_revision,
            notice.notice_revision,
            at,
        )
        .map_err(map_codex_error)
    }

    fn local(
        subscriptions: &NativeSubscriptions,
        login: &LocalLogin,
        client: Client,
        acceptance: Self::Acceptance,
    ) -> Result<Self, NativeSubscriptionError> {
        #[cfg(any(test, feature = "test-support"))]
        let manager = Self::new_with_clock(
            &login.path,
            login.slot.clone(),
            client,
            acceptance,
            subscriptions.state.clock(),
        );
        #[cfg(not(any(test, feature = "test-support")))]
        let _ = subscriptions;
        #[cfg(not(any(test, feature = "test-support")))]
        let manager = Self::new(&login.path, login.slot.clone(), client, acceptance);
        let manager = manager.map_err(map_codex_error)?;
        #[cfg(test)]
        let manager = manager.with_fixture_endpoints_for_tests(
            subscriptions
                .codex_test_transport
                .as_ref()
                .map(|(_, origin)| origin.clone()),
        );
        Ok(manager)
    }

    async fn gateway(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
        acceptance: Self::Acceptance,
    ) -> Result<Self, NativeSubscriptionError> {
        Self::custodied(custodian, slot, client, acceptance)
            .await
            .map_err(map_codex_error)
    }

    fn bind(
        mut self,
        subscriptions: &NativeSubscriptions,
        gate: Gate,
    ) -> Result<Self, NativeSubscriptionError> {
        if let Some(gate) = gate {
            self = self.with_subscription_request_gate(gate);
        }
        if let Some(observer) =
            credential_refresh_observer(Self::PROVIDER, subscriptions.state.source_scope())
        {
            self = self.with_credential_refresh_observer(observer);
        }
        Ok(self)
    }

    async fn begin(
        self: Arc<Self>,
        mode: NativeLoginMode,
    ) -> Result<Box<dyn NativePendingLogin>, NativeSubscriptionError> {
        Ok(Box::new(match mode {
            NativeLoginMode::Browser => PendingNativeLoginKind::CodexLocal {
                login: self.begin_browser_login().await.map_err(map_codex_error)?,
                manager: self,
            },
            NativeLoginMode::Remote => PendingNativeLoginKind::CodexDevice {
                login: self.begin_device_login().await.map_err(map_codex_error)?,
                manager: self,
            },
        }))
    }
}

impl NativeSubscriptions {
    /// The account-admitted text models of a fresh Codex catalog.
    pub(super) async fn codex_catalog_models(
        &self,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> Result<Vec<NativeModelSummary>, NativeSubscriptionError> {
        let online = self.online::<Manager>(Some(gate)).await?;
        let resolver = plakous_providers::openai::CodexModelResolver::new(
            Arc::clone(&online.manager),
            online.client.with_observer(self.exchange_observer.clone()),
            codex_native_http_config()?,
        )
        .map_err(map_codex_error)?;
        let resolver = if self.catalog_retries {
            resolver
        } else {
            resolver.without_catalog_retries()
        };
        let catalog = resolver.refresh_catalog().await.map_err(map_codex_error)?;
        let mut models: Vec<_> = catalog
            .entries()
            .iter()
            .filter(|entry| entry.supports_text())
            .map(|entry| NativeModelSummary {
                unavailable_reason: None,
                exact_id: entry.model_id().to_owned(),
                visibility: entry
                    .visibility()
                    .map_or(NativeModelVisibility::None, facade_codex_visibility),
                native_tool_mode: facade_native_tool_mode(entry.tool_mode()),
                streaming: true,
                tools: entry.supports_tools(),
                reasoning_efforts: entry.reasoning_effort_options().to_vec(),
                default_reasoning_effort: entry.default_reasoning_effort(),
                service_tiers: entry
                    .service_tiers()
                    .iter()
                    .map(|tier| NativeServiceTierSummary {
                        id: tier.id().to_owned(),
                        name: tier.name().to_owned(),
                        description: tier.description().to_owned(),
                    })
                    .collect(),
                default_service_tier: entry.default_service_tier().map(str::to_owned),
                reported_context_length: entry
                    .capacity_facts()
                    .context_window()
                    .map(|window| u64::from(window.get())),
            })
            .collect();
        models.extend(catalog.drifted_models().iter().map(|(model, reason)| {
            NativeModelSummary::unavailable(
                model.clone(),
                catalog
                    .drifted_visibility(model)
                    .map_or(NativeModelVisibility::None, facade_codex_visibility),
                reason.message("Codex"),
            )
        }));
        Ok(models)
    }
}

pub(super) use super::online::map_offline_lifecycle as map_codex_status;
#[allow(
    clippy::match_same_arms,
    reason = "unknown non-exhaustive provider failures map to one redacted internal category"
)]
pub(super) fn map_codex_error(
    error: plakous_providers::openai::NativeCodexAuthError,
) -> NativeSubscriptionError {
    match error {
        AuthError::CompatibilityDrift(reason) => NativeSubscriptionError::CompatibilityDrift {
            provider: NativeProvider::Codex,
            reason,
        },
        AuthError::ProfileNotAccepted => NativeSubscriptionError::AcceptanceRequired,
        AuthError::ProfileNotCurrent => NativeSubscriptionError::ProfileInactive,
        AuthError::StoreBusy => NativeSubscriptionError::AccountBusy,
        AuthError::Store => NativeSubscriptionError::UnsafeStorage,
        AuthError::WrittenByNewerBuild => NativeSubscriptionError::CredentialWrittenByNewerBuild,
        AuthError::ProfileChanged => NativeSubscriptionError::CredentialProfileChanged,
        // A login stored by an earlier build (no selection epoch) needs a new login.
        AuthError::Unavailable | AuthError::LoginRequired => {
            NativeSubscriptionError::CredentialUnavailable
        }
        AuthError::Catalog => NativeSubscriptionError::ModelUnavailable,
        AuthError::CatalogCredential => NativeSubscriptionError::CatalogCredentialRejected,
        AuthError::CatalogAuthorizationHeader => {
            NativeSubscriptionError::CatalogAuthorizationHeaderRejected
        }
        AuthError::CatalogAccountHeader => NativeSubscriptionError::CatalogAccountHeaderRejected,
        AuthError::CatalogRefresh => NativeSubscriptionError::CatalogRefreshRejected,
        AuthError::CatalogMediaType => NativeSubscriptionError::CatalogMediaTypeRejected,
        AuthError::CatalogDocument => NativeSubscriptionError::CatalogDocumentRejected,
        AuthError::CatalogIdentifier => NativeSubscriptionError::CatalogIdentifierRejected,
        AuthError::LoginTokenTransport => NativeSubscriptionError::LoginTokenTransport,
        AuthError::LoginTokenRejected => NativeSubscriptionError::LoginTokenRejected,
        AuthError::LoginTokenResponseInvalid => NativeSubscriptionError::LoginTokenResponseInvalid,
        AuthError::LoginSigningKeys => NativeSubscriptionError::LoginSigningKeys,
        AuthError::LoginAccountVerification => NativeSubscriptionError::LoginAccountVerification,
        AuthError::LoginPersistence => NativeSubscriptionError::LoginPersistence,
        AuthError::AccountReplacementRefused => NativeSubscriptionError::AccountReplacementRefused,
        AuthError::Lookup(error) => error.exhaustion().map_or(
            NativeSubscriptionError::Internal,
            |(attempts, cause, retry_after)| NativeSubscriptionError::ModelLookup {
                attempts,
                cause,
                retry_after,
            },
        ),
        AuthError::Transport(cause) => NativeSubscriptionError::Transport(cause),
        AuthError::Coordination => NativeSubscriptionError::Internal,
        AuthError::Callback => NativeSubscriptionError::InvalidCallback,
        AuthError::DeviceLoginUnavailable => NativeSubscriptionError::DeviceLoginUnavailable,
        AuthError::DeviceCodeExpired => NativeSubscriptionError::DeviceCodeExpired,
        AuthError::LoopbackBusy => NativeSubscriptionError::AccountBusy,
        AuthError::Binding => NativeSubscriptionError::AuthenticationBinding,
        AuthError::Provider => NativeSubscriptionError::AuthenticationProviderRejected,
        AuthError::Validation => NativeSubscriptionError::AuthenticationValidation,
        AuthError::AccountChanged | AuthError::SelectionChanged => {
            NativeSubscriptionError::AuthenticationAccountChanged
        }
        _ => NativeSubscriptionError::Internal,
    }
}
pub(super) fn facade_codex_visibility(
    visibility: plakous_providers::openai::CodexCatalogVisibility,
) -> NativeModelVisibility {
    match visibility {
        plakous_providers::openai::CodexCatalogVisibility::List => NativeModelVisibility::List,
        plakous_providers::openai::CodexCatalogVisibility::Hide => NativeModelVisibility::Hide,
        plakous_providers::openai::CodexCatalogVisibility::None => NativeModelVisibility::None,
    }
}
pub(super) fn facade_native_tool_mode(
    mode: Option<plakous_providers::openai::CodexCatalogToolMode>,
) -> Option<NativeToolMode> {
    mode.map(|mode| match mode {
        plakous_providers::openai::CodexCatalogToolMode::Direct => NativeToolMode::Direct,
        plakous_providers::openai::CodexCatalogToolMode::CodeMode => NativeToolMode::CodeMode,
        plakous_providers::openai::CodexCatalogToolMode::CodeModeOnly => {
            NativeToolMode::CodeModeOnly
        }
    })
}
pub(super) fn first_codex_compatible_model<'a>(
    entries: impl IntoIterator<Item = (&'a str, bool, bool, bool)>,
) -> Option<&'a str> {
    entries
        .into_iter()
        .find_map(|(model, text, tools, reasoning)| (text && tools && reasoning).then_some(model))
}
enum PendingNativeLoginKind {
    CodexLocal {
        manager: Arc<plakous_providers::openai::CodexSubscriptionCredentialManager>,
        login: plakous_providers::openai::CodexBrowserLogin,
    },
    CodexDevice {
        manager: Arc<plakous_providers::openai::CodexSubscriptionCredentialManager>,
        login: plakous_providers::openai::CodexDeviceLogin,
    },
}
impl NativePendingLogin for PendingNativeLoginKind {
    fn keep_signed_in_account(&mut self) {
        let same = plakous_providers::auth::LoginReplacement::SameAccount;
        match self {
            PendingNativeLoginKind::CodexLocal { login, .. } => login.set_replacement(same),
            PendingNativeLoginKind::CodexDevice { login, .. } => login.set_replacement(same),
        }
    }
    fn instructions(&self) -> NativeLoginInstructions<'_> {
        match self {
            PendingNativeLoginKind::CodexLocal { login, .. } => NativeLoginInstructions {
                verification_uri: login.authorization_url(),
                completion: NativeLoginCompletion::Automatic,
                device_code: None,
            },
            PendingNativeLoginKind::CodexDevice { login, .. } => NativeLoginInstructions {
                verification_uri: login.verification_url(),
                completion: NativeLoginCompletion::DeviceCode,
                device_code: Some(NativeDeviceCode {
                    user_code: login.user_code(),
                    deadline: login.deadline(),
                }),
            },
        }
    }
    fn complete(
        self: Box<Self>,
        consent: PendingCompatibilityConsent,
    ) -> NativeFuture<'static, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            let inner = *self;
            match inner {
                PendingNativeLoginKind::CodexLocal { manager, login } => {
                    complete_pending_with_consent(&consent, unix_now, || async move {
                        manager
                            .complete_browser_login(login)
                            .await
                            .map(map_codex_status)
                            .map_err(map_codex_error)
                    })
                    .await
                }
                PendingNativeLoginKind::CodexDevice { manager, login } => {
                    let poller = Arc::clone(&manager);
                    Box::pin(complete_approved_with_consent(
                        &consent,
                        unix_now,
                        async move {
                            poller
                                .poll_device_authorization(login)
                                .await
                                .map_err(map_codex_error)
                        },
                        |authorization| async move {
                            manager
                                .complete_device_authorization(authorization)
                                .await
                                .map(map_codex_status)
                                .map_err(map_codex_error)
                        },
                    ))
                    .await
                }
            }
        })
    }
    fn complete_remote(
        self: Box<Self>,
        consent: PendingCompatibilityConsent,
        _authorization_input: &str,
    ) -> NativeFuture<'_, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            complete_pending_with_consent(&consent, unix_now, || async move {
                match *self {
                    Self::CodexLocal { .. } | Self::CodexDevice { .. } => {
                        Err(NativeSubscriptionError::Internal)
                    }
                }
            })
            .await
        })
    }
}
impl NativeVertical for Vertical {
    manager_operations!(
        Manager,
        map_codex_error,
        refresh_after_rejection,
        |manager| manager.status().map(map_codex_status)
    );

    fn route_ids(&self) -> super::provider::RoutePins {
        use plakous_providers::openai;
        super::provider::RoutePins {
            protocol: openai::OPENAI_CODEX_RESPONSES_PROTOCOL_ID,
            route: openai::OPENAI_CODEX_SUBSCRIPTION_ROUTE_ID,
            adapter_revision: openai::OPENAI_RESPONSES_ADAPTER_REVISION,
            source_revision: openai::OPENAI_CODEX_SOURCE_REVISION,
        }
    }
    fn hosted_retrieval(&self) -> plakous_model::HostedRetrievalTable {
        plakous_providers::openai::CODEX_HOSTED_RETRIEVAL
    }
    fn maximum_output_tokens(&self, _model: &str) -> Option<u32> {
        None
    }
    compatibility_notice!(plakous_providers::openai::CodexSubscriptionIntegrationProfile);
    fn upstream_account_fingerprint<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<'a, Result<Option<plakous_model::Digest>, NativeSubscriptionError>> {
        Box::pin(async move {
            plakous_providers::openai::CodexSubscriptionLocalAdmin::open(
                subscriptions.state.provider_record(NativeProvider::Codex),
                subscriptions.state.slot_id()?,
            )
            .await
            .map_err(map_codex_error)?
            .upstream_account_fingerprint()
            .await
            .map_err(map_codex_error)
        })
    }

    fn offline_status<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<'a, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            let provider = NativeProvider::Codex;
            plakous_providers::openai::CodexSubscriptionLocalAdmin::open(
                subscriptions.state.provider_record(provider),
                subscriptions.state.slot_id()?,
            )
            .await
            .map_err(map_codex_error)?
            .status()
            .await
            .map(map_codex_status)
            .map_err(map_codex_error)
        })
    }
    fn revoke<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<'a, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            subscriptions
                .online::<Manager>(None)
                .await?
                .manager
                .revoke()
                .await
                .map(map_codex_status)
                .map_err(map_codex_error)
        })
    }
    fn logout<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<'a, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            let provider = NativeProvider::Codex;
            plakous_providers::openai::CodexSubscriptionLocalAdmin::open(
                subscriptions.state.provider_record(provider),
                subscriptions.state.slot_id()?,
            )
            .await
            .map_err(map_codex_error)?
            .logout_local()
            .await
            .map(map_codex_status)
            .map_err(map_codex_error)
        })
    }
    fn catalog<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> NativeFuture<'a, Result<Vec<NativeModelSummary>, NativeSubscriptionError>> {
        Box::pin(async move { subscriptions.codex_catalog_models(gate).await })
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
                let exact_selection = model_selector.exact_model().cloned();
                let online =
                    subscriptions
                        .online::<Manager>(Some(gate))
                        .await
                        .map_err(|error| match exact_selection.clone() {
                            Some(selected) => {
                                NativeModelResolutionError::after_selection(selected, error)
                            }
                            None => NativeModelResolutionError::before_selection(error),
                        })?;
                let resolver = plakous_providers::openai::CodexModelResolver::new(
                    Arc::clone(&online.manager),
                    online
                        .client
                        .with_observer(subscriptions.exchange_observer.clone()),
                    codex_native_http_config().map_err(|error| match exact_selection.clone() {
                        Some(selected) => {
                            NativeModelResolutionError::after_selection(selected, error)
                        }
                        None => NativeModelResolutionError::before_selection(error),
                    })?,
                )
                .map_err(|error| {
                    let error = match error {
                        AuthError::Validation => {
                            NativeSubscriptionError::ProviderClientConstructionRejected
                        }
                        other => map_codex_error(other),
                    };
                    match exact_selection.clone() {
                        Some(selected) => {
                            NativeModelResolutionError::after_selection(selected, error)
                        }
                        None => NativeModelResolutionError::before_selection(error),
                    }
                })?
                .with_inference_observer(subscriptions.exchange_observer.clone());
                let resolver = if subscriptions.catalog_retries {
                    resolver
                } else {
                    resolver.without_catalog_retries()
                };
                let catalog = resolver.refresh_catalog().await.map_err(|error| {
                    let error = match error {
                        AuthError::Validation => NativeSubscriptionError::CatalogValidationRejected,
                        other => map_codex_error(other),
                    };
                    match exact_selection.clone() {
                        Some(selected) => {
                            NativeModelResolutionError::after_selection(selected, error)
                        }
                        None => NativeModelResolutionError::before_selection(error),
                    }
                })?;
                let selected_model = match model_selector {
                    NativeModelSelector::Exact(model) => model.clone(),
                    NativeModelSelector::CodexFirstCompatible => {
                        let selected =
                            first_codex_compatible_model(catalog.entries().iter().map(|entry| {
                                (
                                    entry.model_id(),
                                    entry.supports_text(),
                                    entry.supports_tools(),
                                    entry.supports_reasoning(),
                                )
                            }))
                            .ok_or_else(|| {
                                NativeModelResolutionError::before_selection(
                                    NativeSubscriptionError::ModelUnavailable,
                                )
                            })?;
                        ModelId::new(selected.to_owned()).map_err(|_| {
                            NativeModelResolutionError::before_selection(
                                NativeSubscriptionError::ModelUnavailable,
                            )
                        })?
                    }
                };
                let (model, resolution, retrieval, images) = resolver
                    .resolve_with_retrieval(selected_model.as_str())
                    .map_err(|error| {
                        let error = match error {
                            AuthError::Validation => {
                                NativeSubscriptionError::ResolutionEvidenceRejected
                            }
                            other => map_codex_error(other),
                        };
                        NativeModelResolutionError::after_selection(selected_model.clone(), error)
                    })?;
                let model = guidance::with_content_filter_guidance(
                    model,
                    resolution.content_filter_guidance(),
                );
                let (descriptor, evidence, compile_authority) =
                    resolve_receipt!(Codex, resolution, selected_model, attach);
                Ok((
                    ResolvedNativeModel {
                        service_tiers: catalog
                            .entries()
                            .iter()
                            .find(|entry| entry.model_id() == selected_model.as_str())
                            .map_or_default(|entry| {
                                entry
                                    .service_tiers()
                                    .iter()
                                    .map(|tier| tier.id().to_owned())
                                    .collect()
                            }),
                        selected_model,
                        descriptor,
                        model,
                        evidence,
                        retrieval: Some(Arc::new(
                            crate::responses_retrieval::CodexRetrievalPort::new(retrieval),
                        )),
                        image_gen: Some(Arc::new(crate::responses_images::CodexImagePort::new(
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
        let Some(ExactNativeEvidence::Codex(evidence)) = &resolved.evidence.exact else {
            return Err(NativeModelResolutionError::after_selection(
                requested_model,
                NativeSubscriptionError::Internal,
            ));
        };
        plakous_providers::openai::compile_codex_subscription_configuration(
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
    provider: NativeProvider::Codex,
    vertical: &Vertical,
};

/// Waits for an out-of-band approval before any local state changes, then
/// completes it under the same consent, lock and recovery rules as every login.
pub(super) async fn complete_approved_with_consent<A, T, F, Fut, C>(
    consent: &PendingCompatibilityConsent,
    now: C,
    approval: A,
    operation: F,
) -> Result<NativeAuthStatus, NativeSubscriptionError>
where
    A: Future<Output = Result<T, NativeSubscriptionError>>,
    F: FnOnce(T) -> Fut,
    Fut: Future<Output = Result<NativeAuthStatus, NativeSubscriptionError>>,
    C: FnMut() -> Result<u64, NativeSubscriptionError>,
{
    consent
        .effects
        .0
        .store(true, std::sync::atomic::Ordering::Release);
    let approved = approval.await?;
    complete_pending_with_consent(consent, now, || operation(approved)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use plakous_model::ProviderConfigurationError;
    use plakous_providers::openai::ResponsesProviderConfigurationError as Responses;
    #[test]
    fn policy_compilation_errors_map_to_their_resolution_failures() {
        assert_eq!(
            responses_configuration_error(Responses::PolicyMismatch("cache")),
            NativeSubscriptionError::ProviderConfigurationPolicyMismatch("cache")
        );
        assert_eq!(
            responses_configuration_error(Responses::Identity),
            NativeSubscriptionError::ProviderConfigurationIdentityRejected
        );
        assert_eq!(
            responses_configuration_error(Responses::ProviderConfiguration(
                ProviderConfigurationError::ForeignTarget
            )),
            NativeSubscriptionError::ProviderConfigurationCompileRejected(
                ProviderConfigurationError::ForeignTarget
            )
        );
    }
}
