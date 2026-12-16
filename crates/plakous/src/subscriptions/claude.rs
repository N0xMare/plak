use super::common_error::{map_credential_status, map_optional_credential_status};
use super::login::{PendingCompatibilityConsent, complete_pending_with_consent};
use super::online::{Dialect, Gate, LocalLogin, manager_operations};
use super::vertical::{NativeFuture, NativeVertical, NativeVerticalEntry, compatibility_notice};
use super::{
    Arc, CompatibilityNotice, CompiledProviderConfiguration, NativeAuthStatus,
    NativeLoginCompletion, NativeLoginInstructions, NativeLoginMode, NativeModelResolutionError,
    NativeModelSelector, NativeModelSummary, NativeModelVisibility, NativeProvider,
    NativeSubscriptionError, NativeSubscriptions, PendingNativeLogin, ResolvedNativeModel,
    RuntimeModelAuthority, SelectedProviderConfiguration, SessionLineage, SubscriptionRequestClass,
    SubscriptionRequestGate, SubscriptionResolutionEvidence, SubscriptionUsageRead, Timestamp,
    credential_refresh_observer, run_blocking,
};
use plakous_model::ResolvedProviderAuthorityBinding;
use plakous_providers::anthropic::{
    ClaudeNativeAuthError as AuthError, ClaudeNativeAuthManager as Manager,
};
use plakous_providers::auth::{
    PrivateStoreError as StoreError,
    custody::{CredentialCustodian, CustodySlot},
};
use plakous_providers::transport::Client;

impl Dialect for Manager {
    const PROVIDER: NativeProvider = NativeProvider::Claude;
    type Acceptance = plakous_providers::anthropic::ClaudeCompatibilityAcceptance;

    fn accept(
        notice: CompatibilityNotice,
        at: Timestamp,
    ) -> Result<Self::Acceptance, NativeSubscriptionError> {
        Self::Acceptance::accept_exact(
            notice.profile_id,
            notice.source_revision,
            notice.notice_revision,
            notice.kill_switch_revision,
            at,
        )
        .map_err(map_claude_error)
    }

    fn local(
        subscriptions: &NativeSubscriptions,
        login: &LocalLogin,
        client: Client,
        acceptance: Self::Acceptance,
    ) -> Result<Self, NativeSubscriptionError> {
        Self::open_selected_slot(
            &login.path,
            login.slot.clone(),
            client,
            acceptance,
            subscriptions.state.claude_client_device_id()?,
        )
        .map_err(map_claude_error)
    }

    async fn gateway(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
        acceptance: Self::Acceptance,
    ) -> Result<Self, NativeSubscriptionError> {
        Self::custodied(custodian, slot, client, acceptance)
            .await
            .map_err(map_claude_error)
    }

    fn bind(
        mut self,
        subscriptions: &NativeSubscriptions,
        gate: Gate,
    ) -> Result<Self, NativeSubscriptionError> {
        if let Some(scope) = subscriptions.state.source_scope() {
            self = self.with_credential_source_scope(scope);
        }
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

    fn begin(
        self: Arc<Self>,
        _: NativeLoginMode,
    ) -> impl Future<Output = Result<Box<dyn super::login::NativePendingLogin>, NativeSubscriptionError>>
    {
        std::future::ready(
            self.begin_login()
                .map(|login| {
                    Box::new(PendingLogin(login)) as Box<dyn super::login::NativePendingLogin>
                })
                .map_err(map_claude_error),
        )
    }
}

impl NativeSubscriptions {
    /// The enrolled Claude OAuth models, behind one catalog permit.
    pub(super) async fn claude_catalog_models(
        &self,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> Result<Vec<NativeModelSummary>, NativeSubscriptionError> {
        let online = self.online::<Manager>(Some(gate.clone())).await?;
        let mut permit = gate
            .acquire(SubscriptionRequestClass::Catalog)
            .map_err(|_| NativeSubscriptionError::Internal)?;
        permit
            .authorize_dispatch()
            .map_err(|_| NativeSubscriptionError::Internal)?;
        Ok(online
            .manager
            .enrolled_catalog()
            .map_err(map_claude_error)?
            .into_iter()
            .map(|entry| NativeModelSummary {
                unavailable_reason: None,
                exact_id: entry.exact_id().to_owned(),
                visibility: NativeModelVisibility::List,
                native_tool_mode: None,
                streaming: true,
                tools: true,
                reasoning_efforts:
                    plakous_providers::anthropic::claude_oauth_reasoning_effort_options(
                        entry.exact_id(),
                    )
                    .to_vec(),
                default_reasoning_effort: None,
                service_tiers: Vec::new(),
                default_service_tier: None,
                // Claude publishes no OAuth catalog window; this is
                // the enrolled row's window, the one the session runs at.
                reported_context_length: Some(entry.input_tokens()),
            })
            .collect())
    }
}

pub(super) use super::online::map_offline_lifecycle as map_claude_offline_status;
#[allow(
    clippy::match_same_arms,
    reason = "unknown non-exhaustive provider failures map to one redacted internal category"
)]
pub(super) fn map_claude_error(
    error: plakous_providers::anthropic::ClaudeNativeAuthError,
) -> NativeSubscriptionError {
    let mapped = match &error {
        AuthError::CompatibilityDrift(reason) => NativeSubscriptionError::CompatibilityDrift {
            provider: NativeProvider::Claude,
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
        AuthError::Store(StoreError::AccountReplacementRefused) => {
            NativeSubscriptionError::AccountReplacementRefused
        }
        AuthError::Store(StoreError::StoreBusy) => NativeSubscriptionError::AccountBusy,
        AuthError::Store(StoreError::ForeignAccount) => {
            NativeSubscriptionError::AuthenticationAccountChanged
        }
        AuthError::Store(_) => NativeSubscriptionError::UnsafeStorage,
        AuthError::NotLoggedIn | AuthError::NotReady | AuthError::RefreshQuarantined => {
            NativeSubscriptionError::CredentialUnavailable
        }
        AuthError::Transport(cause) => NativeSubscriptionError::Transport(*cause),
        AuthError::HttpRequest(_) => NativeSubscriptionError::Transport(None),
        AuthError::LoginTokenExchange => NativeSubscriptionError::LoginTokenExchange,
        AuthError::LoginAccountVerification => NativeSubscriptionError::LoginAccountVerification,
        AuthError::LoginPersistence => NativeSubscriptionError::LoginPersistence,
        AuthError::InvalidCallback | AuthError::LoginExpired => {
            NativeSubscriptionError::InvalidCallback
        }
        AuthError::AccountIdentityUnavailable
        | AuthError::InvalidTokenResponse
        | AuthError::InvalidStoredCredential
        | AuthError::Binding(_)
        | AuthError::CredentialValue(_) => NativeSubscriptionError::Authentication,
        _ => NativeSubscriptionError::Internal,
    };
    drop(error);
    mapped
}
fn messages_configuration_error(
    error: plakous_providers::anthropic::MessagesProviderConfigurationError,
) -> NativeSubscriptionError {
    match error {
        plakous_providers::anthropic::MessagesProviderConfigurationError::Identity => {
            NativeSubscriptionError::ProviderConfigurationIdentityRejected
        }
        plakous_providers::anthropic::MessagesProviderConfigurationError::PolicyMismatch
        | plakous_providers::anthropic::MessagesProviderConfigurationError::Provider(_) => {
            NativeSubscriptionError::ProviderConfigurationRejected
        }
    }
}
struct PendingLogin(plakous_providers::anthropic::ClaudeOAuthLogin);
impl super::login::NativePendingLogin for PendingLogin {
    fn keep_signed_in_account(&mut self) {
        self.0
            .set_replacement(plakous_providers::auth::LoginReplacement::SameAccount);
    }
    fn validate_remote_input(&self, input: &str) -> Result<(), NativeSubscriptionError> {
        self.0
            .validate_authorization_input(input)
            .map_err(map_claude_error)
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
            complete_pending_with_consent(
                &consent,
                || consent.state.now(),
                || async move {
                    self.0
                        .complete(authorization_input)
                        .await
                        .map(|status| map_credential_status(status.status()))
                        .map_err(map_claude_error)
                },
            )
            .await
        })
    }
}
impl NativeVertical for Vertical {
    manager_operations!(
        Manager,
        map_claude_error,
        refresh_after_rejection,
        |manager| manager
            .status()
            .map(|status| map_optional_credential_status(status.map(|value| value.status())))
    );

    fn route_ids(&self) -> super::provider::RoutePins {
        use plakous_providers::anthropic;
        super::provider::RoutePins {
            protocol: anthropic::CLAUDE_OAUTH_PROTOCOL_ID,
            route: anthropic::CLAUDE_OAUTH_ROUTE_ID,
            adapter_revision: anthropic::CLAUDE_OAUTH_ADAPTER_REVISION,
            source_revision: anthropic::CLAUDE_OAUTH_SOURCE_REVISION,
        }
    }
    fn hosted_retrieval(&self) -> plakous_model::HostedRetrievalTable {
        plakous_providers::anthropic::CLAUDE_OAUTH_HOSTED_RETRIEVAL
    }
    fn maximum_output_tokens(&self, model: &str) -> Option<u32> {
        Some(plakous_providers::anthropic::claude_max_output_tokens(
            model,
        ))
    }
    compatibility_notice!(plakous_providers::anthropic::ClaudeSubscriptionIntegrationProfile);
    super::online::offline_operations!(
        plakous_providers::anthropic::ClaudeOfflineSelectedSlot,
        map_claude_error,
        map_claude_offline_status
    );
    fn revoke<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<'a, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            let manager = subscriptions.online::<Manager>(None).await?.manager;
            run_blocking(move || manager.revoke().map_err(map_claude_error)).await??;
            Ok(NativeAuthStatus::Revoked)
        })
    }
    fn catalog<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> NativeFuture<'a, Result<Vec<NativeModelSummary>, NativeSubscriptionError>> {
        Box::pin(async move { subscriptions.claude_catalog_models(gate).await })
    }
    fn resolve<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        model_selector: &'a NativeModelSelector,
        gate: Arc<dyn SubscriptionRequestGate>,
        attach: bool,
        lineage: SessionLineage,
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
                let online = subscriptions
                    .online::<Manager>(Some(Arc::clone(&gate)))
                    .await
                    .map_err(|error| {
                        NativeModelResolutionError::after_selection(selected_model.clone(), error)
                    })?;
                let client = Client::new_http1(
                    plakous_providers::transport::Limits::for_streaming_inference(),
                )
                .map_err(|_| {
                    NativeModelResolutionError::after_selection(
                        selected_model.clone(),
                        NativeSubscriptionError::Internal,
                    )
                })?;
                let client = subscriptions.route_client(
                    client
                        .pooled()
                        .with_observer(subscriptions.exchange_observer.clone()),
                );
                #[cfg(test)]
                let client = subscriptions
                    .claude_test_transport
                    .clone()
                    .unwrap_or(client);
                if !attach {
                    online.manager.refresh_if_needed().await.map_err(|error| {
                        NativeModelResolutionError::after_selection(
                            selected_model.clone(),
                            map_claude_error(error),
                        )
                    })?;
                }
                let mut permit = gate
                    .acquire(SubscriptionRequestClass::Catalog)
                    .map_err(|_| {
                        NativeModelResolutionError::after_selection(
                            selected_model.clone(),
                            NativeSubscriptionError::Internal,
                        )
                    })?;
                permit.authorize_dispatch().map_err(|_| {
                    NativeModelResolutionError::after_selection(
                        selected_model.clone(),
                        NativeSubscriptionError::Internal,
                    )
                })?;
                let session_id = plakous_model::SessionId::generate(
                    &plakous_model::SystemClock,
                    &plakous_model::SystemIdGenerator,
                )
                .map_err(|_| {
                    NativeModelResolutionError::after_selection(
                        selected_model.clone(),
                        NativeSubscriptionError::Internal,
                    )
                })?;
                #[cfg(test)]
                let session_id = subscriptions.claude_test_session.unwrap_or(session_id);
                let (model, authority, descriptor, retrieval) = online
                    .manager
                    .resolve_model_with_retrieval(
                        selected_model.as_str(),
                        client,
                        lineage,
                        session_id,
                    )
                    .await
                    .map_err(|error| {
                        NativeModelResolutionError::after_selection(
                            selected_model.clone(),
                            map_claude_error(error),
                        )
                    })?;
                drop(permit);
                let catalog_expires_at = authority.valid_until().ok_or_else(|| {
                    NativeModelResolutionError::after_selection(
                        selected_model.clone(),
                        NativeSubscriptionError::ResolutionEvidenceRejected,
                    )
                })?;
                if authority.observed_at() >= catalog_expires_at {
                    return Err(NativeModelResolutionError::after_selection(
                        selected_model.clone(),
                        NativeSubscriptionError::ResolutionEvidenceRejected,
                    ));
                }
                let evidence = SubscriptionResolutionEvidence {
                    credential_selection_epoch: subscriptions
                        .state
                        .slot_id()
                        .map_err(|error| {
                            NativeModelResolutionError::after_selection(
                                selected_model.clone(),
                                error,
                            )
                        })?
                        .as_str()
                        .to_owned(),
                    route_fingerprint: plakous_providers::anthropic::CLAUDE_OAUTH_ROUTE_ID
                        .to_owned(),
                    adapter_revision: plakous_providers::anthropic::CLAUDE_OAUTH_ADAPTER_REVISION
                        .to_owned(),
                    catalog_expires_at,
                    exact: None,
                };
                let resolved = ResolvedNativeModel {
                    service_tiers: Vec::new(),
                    selected_model,
                    descriptor,
                    model,
                    evidence,
                    retrieval: Some(Arc::new(
                        crate::anthropic_retrieval::AnthropicRetrievalPort::new(retrieval),
                    )),
                    image_gen: None,
                };
                let compile_authority = attach.then_some(authority);
                Ok((resolved, compile_authority))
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
        let beta = plakous_providers::anthropic::claude_oauth_beta_header(requested_model.as_str());
        let evidence = plakous_model::ProviderSemanticEvidence::new(
            1,
            b"plakous-anthropic/claude-oauth-semantic-evidence-v1".to_vec(),
        )
        .map_err(|_| {
            NativeModelResolutionError::after_selection(
                requested_model.clone(),
                NativeSubscriptionError::ProviderConfigurationIdentityRejected,
            )
        })?;
        let binding =
            ResolvedProviderAuthorityBinding::new(&resolved.descriptor, authority, evidence)
                .map_err(|_| {
                    NativeModelResolutionError::after_selection(
                        requested_model.clone(),
                        NativeSubscriptionError::ProviderConfigurationIdentityRejected,
                    )
                })?;
        let configuration = plakous_providers::anthropic::compile_messages_oauth_configuration(
            selected,
            resolved.descriptor.clone(),
            binding,
            plakous_providers::anthropic::ANTHROPIC_API_VERSION,
            beta,
        )
        .map_err(|error| {
            NativeModelResolutionError::after_selection(
                requested_model.clone(),
                messages_configuration_error(error),
            )
        })?;

        Ok(configuration)
    }
}

struct Vertical;
pub(super) static ENTRY: NativeVerticalEntry = NativeVerticalEntry {
    provider: NativeProvider::Claude,
    vertical: &Vertical,
};

#[cfg(test)]
mod tests {
    use super::*;
    use plakous_model::ProviderConfigurationError;
    use plakous_providers::anthropic::MessagesProviderConfigurationError as Messages;
    #[test]
    fn policy_compilation_errors_map_to_their_resolution_failures() {
        assert_eq!(
            messages_configuration_error(Messages::Identity),
            NativeSubscriptionError::ProviderConfigurationIdentityRejected
        );
        for error in [
            Messages::PolicyMismatch,
            Messages::Provider(ProviderConfigurationError::ForeignTarget),
        ] {
            assert_eq!(
                messages_configuration_error(error),
                NativeSubscriptionError::ProviderConfigurationRejected
            );
        }
    }
}
