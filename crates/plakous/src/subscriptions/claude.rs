use super::online::{Dialect, Gate, LocalLogin, inference_client, map_offline_lifecycle};
use super::vertical::{NativeFuture, NativeVertical, Operation, Resolution, compatibility_notice};
use super::{
    Arc, CompatibilityNotice, CompiledProviderConfiguration, ModelId, NativeAuthStatus,
    NativeLoginMode, NativeModelSummary, NativeModelVisibility, NativeProvider,
    NativeSubscriptionError, NativeSubscriptions, PendingNativeLogin, ResolvedNativeModel,
    RuntimeModelAuthority, SelectedProviderConfiguration, SessionLineage, SubscriptionRequestClass,
    SubscriptionRequestGate, SubscriptionResolutionEvidence, SubscriptionUsageRead, Timestamp,
};
use plakous_model::{
    ResolvedProviderAuthorityBinding, subscription_limit::SubscriptionRequestPermit,
};
use plakous_providers::anthropic::{
    self, ClaudeNativeAuthError as AuthError, ClaudeNativeAuthManager,
    MessagesProviderConfigurationError as Messages,
};
use plakous_providers::auth::custody::{
    AccountFacts, CredentialFields, CustodyError, CustodyFuture, CustodySlot, CustodyStatus,
    ExpectedFence, IdentityDigest, RefreshRequest,
};
use plakous_providers::transport::Client;

/// The facade's handle on one opened Claude login.
pub(super) struct Manager(ClaudeNativeAuthManager);

impl Manager {
    async fn facts(&self) -> Result<AccountFacts, NativeSubscriptionError> {
        self.0.facts().await.map_err(map_claude_error)
    }
}

impl Dialect for Manager {
    const PROVIDER: NativeProvider = NativeProvider::Claude;
    type Acceptance = anthropic::ClaudeCompatibilityAcceptance;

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
        ClaudeNativeAuthManager::open_selected_slot(
            &login.path,
            login.slot.clone(),
            subscriptions.custody_slot(Self::PROVIDER)?,
            client,
            acceptance,
            &subscriptions.state.claude_client_device_id()?,
        )
        .map(Self)
        .map_err(map_claude_error)
    }

    async fn gateway(
        custodian: Arc<dyn plakous_providers::auth::custody::CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
        acceptance: Self::Acceptance,
    ) -> Result<Self, NativeSubscriptionError> {
        ClaudeNativeAuthManager::custodied(custodian, slot, client, acceptance)
            .await
            .map(Self)
            .map_err(map_claude_error)
    }

    fn bind(
        mut self,
        subscriptions: &NativeSubscriptions,
        gate: Gate,
    ) -> Result<Self, NativeSubscriptionError> {
        if let Some(scope) = subscriptions.state.source_scope() {
            self.0 = self.0.with_credential_source_scope(scope);
        }
        if let Some(gate) = gate {
            self.0 = self.0.with_subscription_request_gate(gate);
        }
        Ok(self)
    }

    fn begin(
        self: Arc<Self>,
        _: NativeLoginMode,
    ) -> impl Future<Output = super::online::StartedLogin> {
        std::future::ready(
            self.0
                .begin_login()
                .map(|login| Box::new(login) as _)
                .map_err(map_claude_error),
        )
    }
}

impl super::custody::LoginCustody for Manager {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        let custodian = self.0.custodian();
        Box::pin(async move { custodian.facts(slot).await })
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        let custodian = self.0.custodian();
        Box::pin(async move { custodian.fields(slot, expected).await })
    }

    fn refresh_after_rejection<'a>(
        &'a self,
        slot: &'a CustodySlot,
        rejected: &'a ExpectedFence,
        selection_epoch_digest: Option<IdentityDigest>,
    ) -> CustodyFuture<'a, AccountFacts> {
        let custodian = self.0.custodian();
        let request = RefreshRequest::AfterRejection {
            rejected: *rejected,
            selection_epoch_digest,
        };
        Box::pin(async move { custodian.refresh(slot, request).await })
    }
}

impl super::login::NativePendingLogin for anthropic::ClaudeOAuthLogin {
    fn keep_signed_in_account(&mut self) {
        self.set_replacement(plakous_providers::auth::LoginReplacement::SameAccount);
    }

    fn validate_remote_input(&self, input: &str) -> Result<(), NativeSubscriptionError> {
        self.validate_authorization_input(input)
            .map_err(map_claude_error)
    }

    fn instructions(&self) -> super::NativeLoginInstructions<'_> {
        super::NativeLoginInstructions {
            verification_uri: self.authorization_url(),
            completion: super::NativeLoginCompletion::AuthorizationCodeOrRedirectUrl,
            device_code: None,
        }
    }

    fn complete_remote(
        self: Box<Self>,
        consent: super::login::PendingCompatibilityConsent,
        input: &str,
    ) -> Operation<'_, NativeAuthStatus> {
        Box::pin(async move {
            super::login::complete_pending_with_consent(
                &consent,
                || consent.state.now(),
                || async move {
                    (*self)
                        .complete(input)
                        .await
                        .map(|facts| auth_status(facts.status))
                        .map_err(|error| match error {
                            AuthError::Custody(CustodyError::Unavailable) => {
                                NativeSubscriptionError::LoginTokenExchange
                            }
                            AuthError::Custody(CustodyError::Store) => {
                                NativeSubscriptionError::LoginPersistence
                            }
                            error => map_claude_error(error),
                        })
                },
            )
            .await
        })
    }
}

const fn auth_status(status: CustodyStatus) -> NativeAuthStatus {
    match status {
        CustodyStatus::SignedOut => NativeAuthStatus::SignedOut,
        CustodyStatus::Ready => NativeAuthStatus::Ready,
        CustodyStatus::RefreshRequired => NativeAuthStatus::RefreshRequired,
        CustodyStatus::Refreshing => NativeAuthStatus::Refreshing,
        CustodyStatus::Quarantined => NativeAuthStatus::Quarantined,
        CustodyStatus::LoginRequired | CustodyStatus::ProfileChanged => {
            NativeAuthStatus::LoginRequired
        }
        CustodyStatus::WrittenByNewerBuild => NativeAuthStatus::WrittenByNewerBuild,
        CustodyStatus::Revoked => NativeAuthStatus::Revoked,
    }
}

fn map_custody_error(error: &CustodyError) -> NativeSubscriptionError {
    match error {
        CustodyError::Unavailable => NativeSubscriptionError::Transport(None),
        CustodyError::Busy { .. } => NativeSubscriptionError::AccountBusy,
        CustodyError::AccountChanged => NativeSubscriptionError::AuthenticationAccountChanged,
        CustodyError::VersionMismatch { .. } => NativeSubscriptionError::GatewayProtocolMismatch,
        CustodyError::NotReady { .. }
        | CustodyError::FenceMoved { .. }
        | CustodyError::UnknownAccount
        | CustodyError::Disabled
        | CustodyError::ScopeDenied => NativeSubscriptionError::CredentialUnavailable,
        CustodyError::Store => NativeSubscriptionError::UnsafeStorage,
        _ => NativeSubscriptionError::Internal,
    }
}

fn map_claude_error(error: AuthError) -> NativeSubscriptionError {
    use plakous_providers::auth::PrivateStoreError as Store;
    match error {
        AuthError::CompatibilityNotAccepted => NativeSubscriptionError::AcceptanceRequired,
        AuthError::NotReady => NativeSubscriptionError::CredentialUnavailable,
        AuthError::AccountIdentityUnavailable | AuthError::InvalidStoredCredential => {
            NativeSubscriptionError::Authentication
        }
        AuthError::Custody(error) => map_custody_error(&error),
        AuthError::Store(Store::ForeignProfile) => {
            NativeSubscriptionError::CredentialProfileChanged
        }
        AuthError::Store(Store::WrittenByNewerBuild) => {
            NativeSubscriptionError::CredentialWrittenByNewerBuild
        }
        AuthError::Store(Store::StoreBusy) => NativeSubscriptionError::AccountBusy,
        AuthError::Store(Store::AccountReplacementRefused) => {
            NativeSubscriptionError::AccountReplacementRefused
        }
        AuthError::Store(Store::ForeignAccount) => {
            NativeSubscriptionError::AuthenticationAccountChanged
        }
        AuthError::Store(_) => NativeSubscriptionError::UnsafeStorage,
        AuthError::Login(plakous_providers::oauth::OAuthError::Malformed) => {
            NativeSubscriptionError::InvalidCallback
        }
        AuthError::Connect(plakous_providers::seam::ConnectError::Credential(_)) => {
            NativeSubscriptionError::CredentialUnavailable
        }
        _ => NativeSubscriptionError::Internal,
    }
}

fn catalog_permit(
    gate: &dyn SubscriptionRequestGate,
) -> Result<Box<dyn SubscriptionRequestPermit>, NativeSubscriptionError> {
    let mut permit = gate
        .acquire(SubscriptionRequestClass::Catalog)
        .map_err(|_| NativeSubscriptionError::Internal)?;
    permit
        .authorize_dispatch()
        .map_err(|_| NativeSubscriptionError::Internal)?;
    Ok(permit)
}

async fn catalog(
    subscriptions: &NativeSubscriptions,
    gate: Arc<dyn SubscriptionRequestGate>,
) -> Result<Vec<NativeModelSummary>, NativeSubscriptionError> {
    let online = subscriptions.online::<Manager>(Some(gate.clone())).await?;
    let _permit = catalog_permit(gate.as_ref())?;
    if online.manager.facts().await?.status != CustodyStatus::Ready {
        return Err(NativeSubscriptionError::CredentialUnavailable);
    }
    Ok(anthropic::claude_oauth_enrolled_models()
        .filter_map(anthropic::claude_enrollment)
        .map(|row| NativeModelSummary {
            unavailable_reason: None,
            exact_id: row.id.clone(),
            visibility: NativeModelVisibility::List,
            native_tool_mode: None,
            streaming: true,
            tools: true,
            reasoning_efforts: row.efforts.clone(),
            default_reasoning_effort: None,
            service_tiers: Vec::new(),
            default_service_tier: None,
            // Claude publishes no OAuth catalog window; use the enrolled row's window.
            reported_context_length: Some(row.max_input_tokens),
        })
        .collect())
}

pub(super) struct Vertical;

impl NativeVertical for Vertical {
    compatibility_notice!(anthropic::ClaudeSubscriptionIntegrationProfile);
    super::online::offline_operations!(
        anthropic::ClaudeOfflineSelectedSlot,
        map_claude_error,
        map_offline_lifecycle
    );

    fn catalog<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> Operation<'a, Vec<NativeModelSummary>> {
        Box::pin(catalog(subscriptions, gate))
    }

    fn access_expires_at<'a>(&self, subscriptions: &'a NativeSubscriptions) -> Operation<'a, u64> {
        Box::pin(async move {
            let manager = subscriptions.online::<Manager>(None).await?.manager;
            manager
                .facts()
                .await?
                .access_expires_at_unix_ms
                .map(|at| at / 1000)
                .ok_or(NativeSubscriptionError::CredentialUnavailable)
        })
    }

    fn refresh<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        force: bool,
    ) -> Operation<'a, NativeAuthStatus> {
        Box::pin(async move {
            let manager = subscriptions.online::<Manager>(None).await?.manager;
            if force {
                let claimed = Arc::clone(&manager);
                super::detached(Box::pin(async move {
                    claimed.0.refresh_after_rejection().await
                }))
                .await?
            } else {
                manager.0.refresh_if_needed().await
            }
            .map_err(map_claude_error)?;
            Ok(auth_status(manager.facts().await?.status))
        })
    }

    fn begin_login<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        mode: NativeLoginMode,
        replaced: bool,
    ) -> Operation<'a, PendingNativeLogin> {
        Box::pin(subscriptions.start_login::<Manager>(mode, replaced))
    }

    fn login_custody<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> Operation<'a, Arc<dyn super::custody::LoginCustody>> {
        Box::pin(async move {
            let (local, _) = subscriptions.local_manager::<Manager>(None, true).await?;
            Ok(local.manager as Arc<dyn super::custody::LoginCustody>)
        })
    }

    fn usage_reader<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> Operation<'a, NativeFuture<'static, SubscriptionUsageRead>> {
        Box::pin(async move {
            let manager = subscriptions.online::<Manager>(None).await?.manager;
            let read: NativeFuture<'static, SubscriptionUsageRead> =
                Box::pin(async move { manager.0.subscription_usage().await });
            Ok(read)
        })
    }

    fn route_ids(&self) -> super::provider::RoutePins {
        super::provider::RoutePins {
            protocol: anthropic::CLAUDE_OAUTH_PROTOCOL_ID,
            route: anthropic::CLAUDE_OAUTH_ROUTE_ID,
            adapter_revision: anthropic::CLAUDE_OAUTH_ADAPTER_REVISION,
            source_revision: anthropic::CLAUDE_OAUTH_SOURCE_REVISION,
        }
    }

    fn hosted_retrieval(&self) -> plakous_model::HostedRetrievalTable {
        anthropic::CLAUDE_OAUTH_HOSTED_RETRIEVAL
    }

    fn maximum_output_tokens(&self, model: &str) -> Option<u32> {
        Some(anthropic::claude_max_output_tokens(model))
    }

    fn revoke<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
    ) -> Operation<'a, NativeAuthStatus> {
        Box::pin(async move {
            let manager = subscriptions.online::<Manager>(None).await?.manager;
            manager.0.revoke().await.map_err(map_claude_error)?;
            Ok(NativeAuthStatus::Revoked)
        })
    }

    fn resolve<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        selected_model: ModelId,
        gate: Arc<dyn SubscriptionRequestGate>,
        attach: bool,
        lineage: SessionLineage,
    ) -> Operation<'a, Resolution> {
        Box::pin(async move {
            let online = subscriptions
                .online::<Manager>(Some(Arc::clone(&gate)))
                .await?;
            let client = subscriptions
                .route_client(inference_client(subscriptions.exchange_observer.clone())?);
            #[cfg(test)]
            let client = subscriptions
                .claude_test_transport
                .clone()
                .unwrap_or(client);
            if !attach {
                online
                    .manager
                    .0
                    .refresh_if_needed()
                    .await
                    .map_err(map_claude_error)?;
            }
            let permit = catalog_permit(gate.as_ref())?;
            let session_id = plakous_model::SessionId::generate(
                &plakous_model::SystemClock,
                &plakous_model::SystemIdGenerator,
            )
            .map_err(|_| NativeSubscriptionError::Internal)?;
            #[cfg(test)]
            let session_id = subscriptions.claude_test_session.unwrap_or(session_id);
            let (model, authority, descriptor, retrieval) = online
                .manager
                .0
                .resolve_model_with_retrieval(selected_model.as_str(), client, lineage, session_id)
                .await
                .map_err(map_claude_error)?;
            drop(permit);
            let catalog_expires_at = authority
                .valid_until()
                .filter(|end| authority.observed_at() < *end)
                .ok_or(NativeSubscriptionError::ResolutionEvidenceRejected)?;
            let evidence = SubscriptionResolutionEvidence {
                credential_selection_epoch: subscriptions.state.slot_id()?.as_str().to_owned(),
                route_fingerprint: anthropic::CLAUDE_OAUTH_ROUTE_ID.to_owned(),
                adapter_revision: anthropic::CLAUDE_OAUTH_ADAPTER_REVISION.to_owned(),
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
            Ok((resolved, attach.then_some(authority)))
        })
    }

    fn configure(
        &self,
        selected: &SelectedProviderConfiguration,
        resolved: &ResolvedNativeModel,
        authority: &RuntimeModelAuthority,
    ) -> Result<CompiledProviderConfiguration, NativeSubscriptionError> {
        let beta = anthropic::claude_oauth_beta_header(selected.route().requested_model().as_str());
        let evidence = plakous_model::ProviderSemanticEvidence::new(
            1,
            b"plakous-anthropic/claude-oauth-semantic-evidence-v1".to_vec(),
        )
        .map_err(|_| NativeSubscriptionError::ProviderConfigurationIdentityRejected)?;
        let binding =
            ResolvedProviderAuthorityBinding::new(&resolved.descriptor, authority, evidence)
                .map_err(|_| NativeSubscriptionError::ProviderConfigurationIdentityRejected)?;
        anthropic::compile_messages_oauth_configuration(
            selected,
            resolved.descriptor.clone(),
            binding,
            anthropic::ANTHROPIC_API_VERSION,
            beta,
        )
        .map_err(|error| match error {
            Messages::Identity => NativeSubscriptionError::ProviderConfigurationIdentityRejected,
            Messages::PolicyMismatch | Messages::Provider(_) => {
                NativeSubscriptionError::ProviderConfigurationRejected
            }
        })
    }
}
