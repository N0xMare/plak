use super::online::{
    Dialect, Gate, LocalLogin, inference_client, manager_operations, map_offline_lifecycle,
};
use super::paste::{login_error, map_optional_credential_status, paste_login};
use super::vertical::{NativeFuture, NativeVertical, Operation, Resolution, compatibility_notice};
use super::{
    Arc, CompatibilityNotice, CompiledProviderConfiguration, ModelId, NativeAuthStatus,
    NativeLoginMode, NativeModelSummary, NativeModelVisibility, NativeProvider,
    NativeSubscriptionError, NativeSubscriptions, PendingNativeLogin, ResolvedNativeModel,
    RuntimeModelAuthority, SelectedProviderConfiguration, SessionLineage, SubscriptionRequestClass,
    SubscriptionRequestGate, SubscriptionResolutionEvidence, SubscriptionUsageRead, Timestamp,
    credential_refresh_observer, run_blocking,
};
use plakous_model::{
    ResolvedProviderAuthorityBinding, subscription_limit::SubscriptionRequestPermit,
};
use plakous_providers::anthropic::{
    self, ClaudeNativeAuthError as AuthError, ClaudeNativeAuthManager as Manager,
    MessagesProviderConfigurationError as Messages,
};
use plakous_providers::transport::Client;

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
        Self::open_selected_slot(
            &login.path,
            login.slot.clone(),
            client,
            acceptance,
            subscriptions.state.claude_client_device_id()?,
        )
        .map_err(map_claude_error)
    }

    super::online::gateway_manager!(map_claude_error);

    fn bind(
        mut self,
        subscriptions: &NativeSubscriptions,
        gate: Gate,
    ) -> Result<Self, NativeSubscriptionError> {
        let scope = subscriptions.state.source_scope();
        if let Some(scope) = scope.clone() {
            self = self.with_credential_source_scope(scope);
        }
        if let Some(gate) = gate {
            self = self.with_subscription_request_gate(gate);
        }
        if let Some(observer) = credential_refresh_observer(Self::PROVIDER, scope) {
            self = self.with_credential_refresh_observer(observer);
        }
        Ok(self)
    }

    fn begin(
        self: Arc<Self>,
        _: NativeLoginMode,
    ) -> impl Future<Output = super::online::StartedLogin> {
        std::future::ready(
            self.begin_login()
                .map(|login| Box::new(login) as _)
                .map_err(map_claude_error),
        )
    }
}

paste_login!(
    anthropic::ClaudeOAuthLogin,
    map_claude_error,
    |consent: &super::login::PendingCompatibilityConsent| consent.state.now()
);

fn map_claude_error(error: AuthError) -> NativeSubscriptionError {
    login_error!(error,
        AuthError::Store(Store::AccountReplacementRefused) => Refusal::AccountReplacementRefused,
        AuthError::Store(Store::ForeignAccount) => Refusal::AuthenticationAccountChanged,
        AuthError::AccountIdentityUnavailable | AuthError::InvalidTokenResponse
            | AuthError::InvalidStoredCredential | AuthError::Binding(_) | AuthError::CredentialValue(_) => Refusal::Authentication,
    )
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
            reasoning_efforts: anthropic::claude_oauth_reasoning_effort_options(entry.exact_id())
                .to_vec(),
            default_reasoning_effort: None,
            service_tiers: Vec::new(),
            default_service_tier: None,
            // Claude publishes no OAuth catalog window; use the enrolled row's window.
            reported_context_length: Some(entry.input_tokens()),
        })
        .collect())
}

pub(super) struct Vertical;

impl NativeVertical for Vertical {
    manager_operations!(map_claude_error, refresh_after_rejection, |status| {
        map_optional_credential_status(status.map(|value| value.status()))
    });
    compatibility_notice!(anthropic::ClaudeSubscriptionIntegrationProfile);
    super::online::offline_operations!(
        anthropic::ClaudeOfflineSelectedSlot,
        map_claude_error,
        map_offline_lifecycle
    );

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
            run_blocking(move || manager.revoke().map_err(map_claude_error)).await??;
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
