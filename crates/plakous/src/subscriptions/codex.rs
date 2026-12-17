use super::login::{
    NativePendingLogin, PendingCompatibilityConsent, complete_pending_with_consent,
};
use super::online::{Dialect, Gate, LocalLogin, manager_operations};
use super::resolution::{ExactNativeEvidence, resolve_receipt, responses_configuration_error};
use super::vertical::{NativeFuture, NativeVertical, Operation, Resolution, compatibility_notice};
use super::{
    Arc, CompatibilityNotice, CompiledProviderConfiguration, ModelId, NativeAuthStatus,
    NativeDeviceCode, NativeLoginCompletion, NativeLoginInstructions, NativeLoginMode,
    NativeModelSummary, NativeModelVisibility, NativeProvider, NativeServiceTierSummary,
    NativeSubscriptionError, NativeSubscriptions, NativeToolMode, PendingNativeLogin,
    ResolvedNativeModel, RuntimeModelAuthority, SelectedProviderConfiguration, SessionLineage,
    SubscriptionRequestGate, SubscriptionResolutionEvidence, SubscriptionUsageRead, Timestamp,
    credential_refresh_observer, guidance, run_blocking, unix_now,
};
use plakous_providers::auth::{LoginReplacement, SecretString};
use plakous_providers::oauth::{OAuthError, device::Device, loopback::Browser};
use plakous_providers::routes::codex_oauth::{
    self as openai, CodexModelResolver, CodexSubscriptionCredentialManager as Manager,
    CodexSubscriptionLocalAdmin, NativeCodexAuthError as AuthError,
};
use plakous_providers::routes::openai_api::{
    OPENAI_RESPONSES_ADAPTER_REVISION, StandardOpenAiHttpConfig,
};
use plakous_providers::transport::Client;

pub(super) fn codex_native_http_config() -> Result<StandardOpenAiHttpConfig, NativeSubscriptionError>
{
    let defaults = StandardOpenAiHttpConfig::default();
    StandardOpenAiHttpConfig::new(
        super::responses_budget::NATIVE_INFERENCE_OPERATION_TIMEOUT,
        defaults.event_channel_capacity(),
        defaults.responses_limits(),
    )
    .map_err(|_| NativeSubscriptionError::Internal)
}

impl Dialect for Manager {
    const PROVIDER: NativeProvider = NativeProvider::Codex;
    type Acceptance = openai::CodexCompatibilityAcceptance;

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

    super::online::gateway_manager!(map_codex_error);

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
            NativeLoginMode::Browser => {
                let login = self.begin_browser_login().await.map_err(map_codex_error)?;
                PendingNativeLoginKind::CodexLocal {
                    url: login.authorization_url(),
                    login,
                    replacement: LoginReplacement::default(),
                }
            }
            NativeLoginMode::Remote => PendingNativeLoginKind::CodexDevice {
                login: self.begin_device_login().await.map_err(map_codex_error)?,
                replacement: LoginReplacement::default(),
            },
        }))
    }
}

async fn resolver(
    subscriptions: &NativeSubscriptions,
    gate: Arc<dyn SubscriptionRequestGate>,
    validation_error: NativeSubscriptionError,
) -> Result<CodexModelResolver, NativeSubscriptionError> {
    let online = subscriptions.online::<Manager>(Some(gate)).await?;
    let resolver = CodexModelResolver::new(
        online.manager,
        online
            .client
            .with_observer(subscriptions.exchange_observer.clone()),
        codex_native_http_config()?,
    )
    .map_err(|error| match error {
        AuthError::Validation => validation_error,
        other => map_codex_error(other),
    })?;
    Ok(if subscriptions.catalog_retries {
        resolver
    } else {
        resolver.without_catalog_retries()
    })
}

async fn catalog(
    subscriptions: &NativeSubscriptions,
    gate: Arc<dyn SubscriptionRequestGate>,
) -> Result<Vec<NativeModelSummary>, NativeSubscriptionError> {
    let resolver = resolver(
        subscriptions,
        gate,
        NativeSubscriptionError::AuthenticationValidation,
    )
    .await?;
    let catalog = resolver.refresh_catalog().await.map_err(map_codex_error)?;
    let mut models: Vec<_> = catalog
        .entries()
        .iter()
        .map(|entry| NativeModelSummary {
            unavailable_reason: None,
            exact_id: entry.model_id().to_owned(),
            visibility: entry
                .visibility()
                .map_or(NativeModelVisibility::None, facade_codex_visibility),
            native_tool_mode: facade_native_tool_mode(entry.tool_mode()),
            streaming: true,
            tools: true,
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

pub(super) use super::online::map_offline_lifecycle as map_codex_status;
#[allow(
    clippy::match_same_arms,
    reason = "unknown non-exhaustive provider failures map to one redacted internal category"
)]
pub(super) fn map_codex_error(error: AuthError) -> NativeSubscriptionError {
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

fn facade_codex_visibility(visibility: openai::CodexCatalogVisibility) -> NativeModelVisibility {
    match visibility {
        openai::CodexCatalogVisibility::List => NativeModelVisibility::List,
        openai::CodexCatalogVisibility::Hide => NativeModelVisibility::Hide,
        openai::CodexCatalogVisibility::None => NativeModelVisibility::None,
    }
}

pub(super) fn facade_native_tool_mode(
    mode: Option<openai::CodexCatalogToolMode>,
) -> Option<NativeToolMode> {
    mode.map(|mode| match mode {
        openai::CodexCatalogToolMode::Direct => NativeToolMode::Direct,
        openai::CodexCatalogToolMode::CodeMode => NativeToolMode::CodeMode,
        openai::CodexCatalogToolMode::CodeModeOnly => NativeToolMode::CodeModeOnly,
    })
}

enum PendingNativeLoginKind {
    CodexLocal {
        url: SecretString,
        login: Browser,
        replacement: LoginReplacement,
    },
    CodexDevice {
        login: Device,
        replacement: LoginReplacement,
    },
}
impl NativePendingLogin for PendingNativeLoginKind {
    fn keep_signed_in_account(&mut self) {
        match self {
            Self::CodexLocal { replacement, .. } | Self::CodexDevice { replacement, .. } => {
                *replacement = LoginReplacement::SameAccount;
            }
        }
    }
    fn instructions(&self) -> NativeLoginInstructions<'_> {
        match self {
            PendingNativeLoginKind::CodexLocal { url, .. } => NativeLoginInstructions {
                verification_uri: url.expose_secret(),
                completion: NativeLoginCompletion::Automatic,
                device_code: None,
            },
            PendingNativeLoginKind::CodexDevice { login, .. } => NativeLoginInstructions {
                verification_uri: Device::VERIFICATION_URL,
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
            match *self {
                PendingNativeLoginKind::CodexLocal {
                    replacement, login, ..
                } => {
                    complete_pending_with_consent(&consent, unix_now, || async move {
                        login
                            .complete(replacement)
                            .await
                            .map(|_| NativeAuthStatus::Ready)
                            .map_err(|error| map_codex_error(error.into()))
                    })
                    .await
                }
                PendingNativeLoginKind::CodexDevice { replacement, login } => {
                    Box::pin(complete_approved_with_consent(
                        &consent,
                        unix_now,
                        async move {
                            login.poll().await.map_err(|error| match error {
                                OAuthError::Expired => NativeSubscriptionError::DeviceCodeExpired,
                                _ => NativeSubscriptionError::AuthenticationProviderRejected,
                            })
                        },
                        |(login, authorization)| async move {
                            login
                                .complete(authorization, replacement)
                                .await
                                .map(|_| NativeAuthStatus::Ready)
                                .map_err(|error| map_codex_error(error.into()))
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
        _: &str,
    ) -> Operation<'_, NativeAuthStatus> {
        Box::pin(async move {
            complete_pending_with_consent(&consent, unix_now, || async {
                Err(NativeSubscriptionError::Internal)
            })
            .await
        })
    }
}

async fn admin(
    subscriptions: &NativeSubscriptions,
) -> Result<CodexSubscriptionLocalAdmin, NativeSubscriptionError> {
    CodexSubscriptionLocalAdmin::open(
        subscriptions.state.provider_record(Manager::PROVIDER),
        subscriptions.state.slot_id()?,
    )
    .await
    .map_err(map_codex_error)
}

pub(super) struct Vertical;

impl NativeVertical for Vertical {
    manager_operations!(map_codex_error, refresh_after_rejection, map_codex_status);

    fn route_ids(&self) -> super::provider::RoutePins {
        super::provider::RoutePins {
            protocol: openai::OPENAI_CODEX_RESPONSES_PROTOCOL_ID,
            route: openai::OPENAI_CODEX_SUBSCRIPTION_ROUTE_ID,
            adapter_revision: OPENAI_RESPONSES_ADAPTER_REVISION,
            source_revision: openai::OPENAI_CODEX_SOURCE_REVISION,
        }
    }
    fn hosted_retrieval(&self) -> plakous_model::HostedRetrievalTable {
        openai::CODEX_HOSTED_RETRIEVAL
    }
    fn maximum_output_tokens(&self, _model: &str) -> Option<u32> {
        None
    }
    compatibility_notice!(openai::CodexSubscriptionIntegrationProfile);
    fn upstream_account_fingerprint<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> Operation<'a, Option<plakous_model::Digest>> {
        Box::pin(async move {
            admin(subscriptions)
                .await?
                .upstream_account_fingerprint()
                .await
                .map_err(map_codex_error)
        })
    }

    fn offline_status<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> Operation<'a, NativeAuthStatus> {
        Box::pin(async move {
            admin(subscriptions)
                .await?
                .status()
                .await
                .map(map_codex_status)
                .map_err(map_codex_error)
        })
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
                .map(map_codex_status)
                .map_err(map_codex_error)
        })
    }
    fn logout<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> Operation<'a, NativeAuthStatus> {
        Box::pin(async move {
            admin(subscriptions)
                .await?
                .logout_local()
                .await
                .map(map_codex_status)
                .map_err(map_codex_error)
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
            let resolver = resolver(
                subscriptions,
                gate,
                NativeSubscriptionError::ProviderClientConstructionRejected,
            )
            .await?
            .with_inference_observer(subscriptions.exchange_observer.clone());
            let catalog = resolver
                .refresh_catalog()
                .await
                .map_err(|error| match error {
                    AuthError::Validation => NativeSubscriptionError::CatalogValidationRejected,
                    other => map_codex_error(other),
                })?;
            let (model, resolution, retrieval, images) = resolver
                .resolve_with_retrieval(selected_model.as_str())
                .map_err(|error| match error {
                    AuthError::Validation => NativeSubscriptionError::ResolutionEvidenceRejected,
                    other => map_codex_error(other),
                })?;
            let model =
                guidance::with_content_filter_guidance(model, resolution.content_filter_guidance());
            let (descriptor, evidence, compile_authority) =
                resolve_receipt!(Codex, resolution, attach);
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
        })
    }
    fn configure(
        &self,
        selected: &SelectedProviderConfiguration,
        resolved: &ResolvedNativeModel,
        authority: &RuntimeModelAuthority,
    ) -> Result<CompiledProviderConfiguration, NativeSubscriptionError> {
        let Some(ExactNativeEvidence::Codex(evidence)) = &resolved.evidence.exact else {
            return Err(NativeSubscriptionError::Internal);
        };
        openai::compile_codex_subscription_configuration(selected, authority, evidence)
            .map_err(responses_configuration_error)
    }
}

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
    use plakous_providers::routes::openai_api::ResponsesProviderConfigurationError as Responses;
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
