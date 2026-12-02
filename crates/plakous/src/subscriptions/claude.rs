use super::common_error::{map_credential_status, map_optional_credential_status};
use super::login::{PendingCompatibilityConsent, complete_pending_with_consent};
use super::online::{LocalLogin, auth_client, refresh_status};
use super::vertical::{NativeFuture, NativeVertical, NativeVerticalEntry};
use super::{
    Arc, CompatibilityNotice, CompiledProviderConfiguration, LoadedAcceptance, NativeAuthStatus,
    NativeLoginCompletion, NativeLoginInstructions, NativeLoginMode, NativeModelResolutionError,
    NativeModelSelector, NativeModelSummary, NativeModelVisibility, NativeProvider,
    NativeSubscriptionError, NativeSubscriptions, NativeToolMode, PendingNativeLogin,
    ResolvedNativeModel, RuntimeModelAuthority, SelectedProviderConfiguration, SessionLineage,
    SubscriptionRequestClass, SubscriptionRequestGate, SubscriptionResolutionEvidence,
    SubscriptionUsageRead, Timestamp, credential_refresh_observer, run_blocking,
};
use plakous_model::ResolvedProviderAuthorityBinding;

pub(super) struct ClaudeOnline {
    pub(super) manager: Arc<plakous_providers::anthropic::ClaudeNativeAuthManager>,
    /// The local consent receipt; `None` under gateway custody.
    pub(super) acceptance: Option<LoadedAcceptance>,
}

impl NativeSubscriptions {
    pub(super) async fn claude_online(&self) -> Result<ClaudeOnline, NativeSubscriptionError> {
        self.claude_online_with_gate(None, true).await
    }

    pub(super) async fn claude_online_for_login(
        &self,
    ) -> Result<ClaudeOnline, NativeSubscriptionError> {
        self.claude_online_with_gate(None, false).await
    }

    pub(super) async fn claude_online_with_gate(
        &self,
        request_gate: Option<Arc<dyn SubscriptionRequestGate>>,
        enforce_login_recovery: bool,
    ) -> Result<ClaudeOnline, NativeSubscriptionError> {
        match &self.gateway {
            Some(gateway) => self.claude_custodied(gateway, request_gate).await,
            None => {
                self.claude_online_local(request_gate, enforce_login_recovery)
                    .await
            }
        }
    }

    /// The Claude surface of a login a credential gateway holds: consent is
    /// the gateway's, the manager answers from its facts and its client
    /// relays through it.
    async fn claude_custodied(
        &self,
        gateway: &super::custody::SubscriptionGateway,
        request_gate: Option<Arc<dyn SubscriptionRequestGate>>,
    ) -> Result<ClaudeOnline, NativeSubscriptionError> {
        let provider = NativeProvider::Claude;
        let (notice, timestamp) = self.gateway_login_consent(gateway, provider).await?;
        let acceptance = plakous_providers::anthropic::ClaudeCompatibilityAcceptance::accept_exact(
            notice.profile_id,
            notice.source_revision,
            notice.notice_revision,
            notice.kill_switch_revision,
            timestamp,
        )
        .map_err(map_claude_error)?;
        let client = gateway.transport.client(auth_client()?);
        let mut manager = plakous_providers::anthropic::ClaudeNativeAuthManager::custodied(
            Arc::clone(&gateway.custodian),
            self.custody_slot(provider)?,
            client,
            acceptance,
        )
        .await
        .map_err(map_claude_error)?;
        if let Some(scope) = self.state.source_scope() {
            manager = manager.with_credential_source_scope(scope);
        }
        if let Some(gate) = request_gate {
            manager = manager.with_subscription_request_gate(gate);
        }
        if let Some(observer) = credential_refresh_observer(provider, self.state.source_scope()) {
            manager = manager.with_credential_refresh_observer(observer);
        }
        Ok(ClaudeOnline {
            manager: Arc::new(manager),
            acceptance: None,
        })
    }

    /// The token and usage client of a local login.
    #[cfg_attr(
        not(test),
        allow(clippy::unused_self, reason = "only tests read the fixture transport")
    )]
    fn claude_auth_client(
        &self,
    ) -> Result<plakous_providers::transport::Client, NativeSubscriptionError> {
        let client = auth_client()?;
        #[cfg(test)]
        let client = self.claude_test_transport.clone().unwrap_or(client);
        Ok(client)
    }

    async fn claude_online_local(
        &self,
        request_gate: Option<Arc<dyn SubscriptionRequestGate>>,
        enforce_login_recovery: bool,
    ) -> Result<ClaudeOnline, NativeSubscriptionError> {
        let LocalLogin {
            notice,
            acceptance: loaded_acceptance,
            path,
            slot,
        } = self
            .prepare_local_login(NativeProvider::Claude, enforce_login_recovery)
            .await?;
        let accepted_at = loaded_acceptance.accepted_at;
        let identity_paths = self.state.clone();
        let client = self.claude_auth_client()?;
        run_blocking(move || {
            let timestamp =
                Timestamp::new(accepted_at, 0).map_err(|_| NativeSubscriptionError::Internal)?;
            let provider_acceptance =
                plakous_providers::anthropic::ClaudeCompatibilityAcceptance::accept_exact(
                    notice.profile_id,
                    notice.source_revision,
                    notice.notice_revision,
                    notice.kill_switch_revision,
                    timestamp,
                )
                .map_err(map_claude_error)?;
            let mut manager =
                plakous_providers::anthropic::ClaudeNativeAuthManager::open_selected_slot(
                    path,
                    slot,
                    client,
                    provider_acceptance,
                    identity_paths.claude_client_device_id()?,
                )
                .map_err(map_claude_error)?;
            if let Some(scope) = identity_paths.source_scope() {
                manager = manager.with_credential_source_scope(scope);
            }
            if let Some(gate) = request_gate {
                manager = manager.with_subscription_request_gate(gate);
            }
            if let Some(observer) =
                credential_refresh_observer(NativeProvider::Claude, identity_paths.source_scope())
            {
                manager = manager.with_credential_refresh_observer(observer);
            }
            Ok(ClaudeOnline {
                manager: Arc::new(manager),
                acceptance: Some(loaded_acceptance),
            })
        })
        .await?
    }

    /// The enrolled Claude OAuth models, behind one catalog permit.
    pub(super) async fn claude_catalog_models(
        &self,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> Result<Vec<NativeModelSummary>, NativeSubscriptionError> {
        let online = self
            .claude_online_with_gate(Some(gate.clone()), true)
            .await?;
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
        plakous_providers::anthropic::ClaudeNativeAuthError::CompatibilityDrift(reason) => {
            NativeSubscriptionError::CompatibilityDrift {
                provider: NativeProvider::Claude,
                reason: reason.clone(),
            }
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::CompatibilityNotAccepted => {
            NativeSubscriptionError::AcceptanceRequired
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::CompatibilityInactive => {
            NativeSubscriptionError::ProfileInactive
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::Store(
            plakous_providers::auth::PrivateStoreError::ForeignProfile,
        )
        | plakous_providers::anthropic::ClaudeNativeAuthError::StoredCredentialFormatRetired => {
            NativeSubscriptionError::CredentialProfileChanged
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::Store(
            plakous_providers::auth::PrivateStoreError::WrittenByNewerBuild,
        )
        | plakous_providers::anthropic::ClaudeNativeAuthError::StoredCredentialWrittenByNewerBuild => {
            NativeSubscriptionError::CredentialWrittenByNewerBuild
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::Store(
            plakous_providers::auth::PrivateStoreError::AccountReplacementRefused,
        ) => NativeSubscriptionError::AccountReplacementRefused,
        plakous_providers::anthropic::ClaudeNativeAuthError::Store(
            plakous_providers::auth::PrivateStoreError::StoreBusy,
        ) => NativeSubscriptionError::AccountBusy,
        plakous_providers::anthropic::ClaudeNativeAuthError::Store(
            plakous_providers::auth::PrivateStoreError::ForeignAccount,
        ) => NativeSubscriptionError::AuthenticationAccountChanged,
        plakous_providers::anthropic::ClaudeNativeAuthError::Store(_) => {
            NativeSubscriptionError::UnsafeStorage
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::NotLoggedIn
        | plakous_providers::anthropic::ClaudeNativeAuthError::NotReady
        | plakous_providers::anthropic::ClaudeNativeAuthError::RefreshQuarantined => {
            NativeSubscriptionError::CredentialUnavailable
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::Transport(cause) => {
            NativeSubscriptionError::Transport(*cause)
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::HttpRequest(_) => {
            NativeSubscriptionError::Transport(None)
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::LoginTokenExchange => {
            NativeSubscriptionError::LoginTokenExchange
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::LoginAccountVerification => {
            NativeSubscriptionError::LoginAccountVerification
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::LoginPersistence => {
            NativeSubscriptionError::LoginPersistence
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::InvalidCallback
        | plakous_providers::anthropic::ClaudeNativeAuthError::LoginExpired => {
            NativeSubscriptionError::InvalidCallback
        }
        plakous_providers::anthropic::ClaudeNativeAuthError::AccountIdentityUnavailable
        | plakous_providers::anthropic::ClaudeNativeAuthError::InvalidTokenResponse
        | plakous_providers::anthropic::ClaudeNativeAuthError::InvalidStoredCredential
        | plakous_providers::anthropic::ClaudeNativeAuthError::Binding(_)
        | plakous_providers::anthropic::ClaudeNativeAuthError::CredentialValue(_) => {
            NativeSubscriptionError::Authentication
        }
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
    fn enrolled_models(&self) -> Vec<&'static str> {
        plakous_providers::anthropic::claude_oauth_enrolled_models().collect()
    }
    fn enrolled_tool_mode(&self, _model: &str) -> Option<NativeToolMode> {
        None
    }
    fn enrolls(&self, model: &str) -> bool {
        plakous_providers::anthropic::claude_oauth_enrolled_model(model)
    }
    fn route_ids(
        &self,
    ) -> (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    ) {
        (
            plakous_providers::anthropic::CLAUDE_OAUTH_PROTOCOL_ID,
            plakous_providers::anthropic::CLAUDE_OAUTH_ROUTE_ID,
            plakous_providers::anthropic::CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
            plakous_providers::anthropic::CLAUDE_OAUTH_ADAPTER_REVISION,
            plakous_providers::anthropic::CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
            plakous_providers::anthropic::CLAUDE_OAUTH_SOURCE_REVISION,
        )
    }
    fn hosted_retrieval(&self) -> plakous_model::HostedRetrievalTable {
        plakous_providers::anthropic::CLAUDE_OAUTH_HOSTED_RETRIEVAL
    }
    fn maximum_output_tokens(&self, model: &str) -> Option<u32> {
        Some(plakous_providers::anthropic::claude_max_output_tokens(
            model,
        ))
    }
    fn notice(&self) -> CompatibilityNotice {
        let provider = NativeProvider::Claude;
        {
            let profile = plakous_providers::anthropic::ClaudeSubscriptionIntegrationProfile;
            CompatibilityNotice {
                provider,
                profile_id: profile.id(),
                source_revision: profile.source_revision(),
                secondary_source_revision: None,
                notice_revision: profile.notice_revision(),
                provenance: "pinned_compatibility",
                reviewed_at: profile.reviewed_at(),
                review_due_at: profile.review_due_at(),
                kill_switch_revision: profile.kill_switch_revision(),
                killed: profile.is_killed(),
            }
        }
    }
    fn upstream_account_fingerprint<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<'a, Result<Option<plakous_model::Digest>, NativeSubscriptionError>> {
        let state = subscriptions.state.clone();
        Box::pin(async move {
            run_blocking(move || {
                plakous_providers::anthropic::ClaudeOfflineSelectedSlot::open_explicit(
                    state.provider_record(NativeProvider::Claude),
                    state.slot_id()?,
                )
                .map_err(map_claude_error)?
                .upstream_account_fingerprint()
                .map_err(map_claude_error)
            })
            .await?
        })
    }

    fn offline_status<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<'a, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            let provider = NativeProvider::Claude;
            Ok({
                let path = subscriptions.state.provider_record(provider);
                let slot = subscriptions.state.slot_id()?;
                run_blocking(move || {
                    let admin =
                        plakous_providers::anthropic::ClaudeOfflineSelectedSlot::open_explicit(
                            path, slot,
                        )
                        .map_err(map_claude_error)?;
                    admin
                        .status()
                        .map(map_claude_offline_status)
                        .map_err(map_claude_error)
                })
                .await??
            })
        })
    }
    fn access_expires_at<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<'a, Result<u64, NativeSubscriptionError>> {
        Box::pin(async move {
            let manager = subscriptions.claude_online().await?.manager;
            run_blocking(move || manager.access_expires_at().map_err(map_claude_error)).await?
        })
    }
    fn refresh<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        force: bool,
    ) -> NativeFuture<'a, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            refresh_status(
                subscriptions.claude_online().await?.manager,
                force,
                |manager| async move { manager.refresh_after_rejection().await },
                |manager| async move { manager.refresh_if_needed().await },
                |manager| {
                    manager.status().map(|status| {
                        map_optional_credential_status(status.map(|value| value.status()))
                    })
                },
                map_claude_error,
            )
            .await
        })
    }
    fn revoke<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<'a, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            let manager = subscriptions.claude_online().await?.manager;
            run_blocking(move || manager.revoke().map_err(map_claude_error)).await??;
            Ok(NativeAuthStatus::Revoked)
        })
    }
    fn logout<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<'a, Result<NativeAuthStatus, NativeSubscriptionError>> {
        Box::pin(async move {
            let provider = NativeProvider::Claude;
            {
                let path = subscriptions.state.provider_record(provider);
                let slot = subscriptions.state.slot_id()?;
                run_blocking(move || {
                    plakous_providers::anthropic::ClaudeOfflineSelectedSlot::open_explicit(
                        path, slot,
                    )
                    .map_err(map_claude_error)?
                    .logout_local()
                    .map(map_claude_offline_status)
                    .map_err(map_claude_error)
                })
                .await?
            }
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
                    .claude_online_with_gate(Some(Arc::clone(&gate)), true)
                    .await
                    .map_err(|error| {
                        NativeModelResolutionError::after_selection(selected_model.clone(), error)
                    })?;
                let client = plakous_providers::transport::Client::new_http1(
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
                    account_fingerprint: authority.account_binding().to_string(),
                    credential_authority_binding: authority
                        .credential_authority_binding()
                        .to_string(),
                    credential_generation: authority.credential_generation(),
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
                    descriptor_digest: descriptor.binding_digest().map_or_else(
                        |_| "claude-oauth-descriptor".to_owned(),
                        |digest| digest.to_string(),
                    ),
                    dialect: descriptor.protocol().as_str().to_owned(),
                    adapter_revision: plakous_providers::anthropic::CLAUDE_OAUTH_ADAPTER_REVISION
                        .to_owned(),
                    catalog_observed_at: authority.observed_at(),
                    catalog_expires_at,
                    runtime_admission_witness: None,
                    profile_revision:
                        plakous_providers::anthropic::CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID
                            .to_owned(),
                    exact: None,
                    exact_provider: None,
                };
                let resolved = ResolvedNativeModel {
                    service_tiers: Vec::new(),
                    selected_model,
                    descriptor,
                    model,
                    #[cfg(all(feature = "openai", feature = "codex"))]
                    codex_model: None,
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
    fn begin_login<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        _mode: NativeLoginMode,
        replaced_unusable: bool,
    ) -> NativeFuture<'a, Result<PendingNativeLogin, NativeSubscriptionError>> {
        Box::pin(async move {
            let provider = NativeProvider::Claude;
            {
                let online = subscriptions.claude_online_for_login().await?;
                let acceptance = online
                    .acceptance
                    .as_ref()
                    .ok_or(NativeSubscriptionError::GatewayCustody)?;
                let consent = PendingCompatibilityConsent {
                    effects: crate::subscriptions::NativeLoginEffects(Arc::default()),
                    state: subscriptions.state.clone(),
                    notice: NativeSubscriptions::notice(provider)?,
                    exact_receipt: acceptance.exact_bytes.clone(),
                    generation: acceptance.generation.clone(),
                };
                Ok(PendingNativeLogin {
                    inner: Box::new(PendingLogin(
                        online.manager.begin_login().map_err(map_claude_error)?,
                    )),
                    consent,
                    replaced_unusable,
                })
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
    fn tool_mode(&self, _resolved: &ResolvedNativeModel) -> Option<NativeToolMode> {
        None
    }
    fn login_custody<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        _gateway_v1_authority: bool,
    ) -> NativeFuture<'a, Result<Arc<dyn super::custody::LoginCustody>, NativeSubscriptionError>>
    {
        Box::pin(async move {
            let manager: Arc<dyn super::custody::LoginCustody> =
                subscriptions.claude_online().await?.manager;
            Ok(manager)
        })
    }
    fn usage_reader<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> NativeFuture<
        'a,
        Result<NativeFuture<'static, SubscriptionUsageRead>, NativeSubscriptionError>,
    > {
        Box::pin(async move {
            let manager = subscriptions.claude_online().await?.manager;
            let read: NativeFuture<'static, SubscriptionUsageRead> =
                Box::pin(async move { manager.subscription_usage().await });
            Ok(read)
        })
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
