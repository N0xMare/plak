use std::path::PathBuf;
use std::sync::Arc;

use plakous_providers::auth::CredentialSlotId;
use plakous_providers::auth::custody::{CredentialCustodian, CustodySlot};
use plakous_providers::transport::Client;

use super::login::{NativePendingLogin, PendingCompatibilityConsent};
use super::{
    LoadedAcceptance, NativeAuthStatus, NativeLoginMode, NativeProvider, NativeSubscriptionError,
    NativeSubscriptions, PendingNativeLogin, SubscriptionRequestGate, run_blocking,
};

pub(super) type Gate = Option<Arc<dyn SubscriptionRequestGate>>;
pub(super) type StartedLogin = Result<Box<dyn NativePendingLogin>, NativeSubscriptionError>;

#[cfg(any(feature = "codex", feature = "grok"))]
macro_rules! gateway_manager {
    ($error:path) => {
        async fn gateway(
            custodian: Arc<dyn plakous_providers::auth::custody::CredentialCustodian>,
            slot: plakous_providers::auth::custody::CustodySlot,
            client: Client,
        ) -> Result<Self, NativeSubscriptionError> {
            Self::custodied(custodian, slot, client)
                .await
                .map_err($error)
        }
    };
}
#[cfg(any(feature = "codex", feature = "grok"))]
pub(super) use gateway_manager;

#[cfg(any(feature = "grok", feature = "claude"))]
pub(super) fn inference_client(
    observer: Option<Arc<dyn plakous_providers::transport::ExchangeObserver>>,
) -> Result<Client, NativeSubscriptionError> {
    Client::new_http1(plakous_providers::transport::Limits::for_streaming_inference())
        .map(|client| client.pooled().with_observer(observer))
        .map_err(|_| NativeSubscriptionError::Internal)
}

// Keep the object-safe vertical boundary separate from concrete manager futures.
#[cfg(any(feature = "codex", feature = "grok"))]
macro_rules! manager_operations {
    ($error:path, $force:ident, $status:expr) => {
        fn catalog<'a>(
            &self,
            subscriptions: &'a NativeSubscriptions,
            gate: Arc<dyn SubscriptionRequestGate>,
        ) -> Operation<'a, Vec<NativeModelSummary>> {
            Box::pin(catalog(subscriptions, gate))
        }

        fn access_expires_at<'a>(
            &self,
            subscriptions: &'a NativeSubscriptions,
        ) -> Operation<'a, u64> {
            Box::pin(async move {
                let manager = subscriptions.online::<Manager>(None).await?.manager;
                run_blocking(move || manager.access_expires_at().map_err($error)).await?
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
                    super::detached(Box::pin(async move { claimed.$force().await })).await?
                } else {
                    Box::pin(manager.refresh_if_needed()).await
                }
                .map_err($error)?;
                run_blocking(move || manager.status().map($status).map_err($error)).await?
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
        ) -> Operation<'a, Arc<dyn plakous_providers::auth::custody::CredentialCustodian>> {
            Box::pin(async move {
                let (local, _) = subscriptions.local_manager::<Manager>(None, true).await?;
                local.manager.custodian().map_err($error)
            })
        }

        fn usage_reader<'a>(
            &self,
            subscriptions: &'a NativeSubscriptions,
        ) -> Operation<'a, NativeFuture<'static, SubscriptionUsageRead>> {
            Box::pin(async move {
                let manager = subscriptions.online::<Manager>(None).await?.manager;
                let read: NativeFuture<'static, SubscriptionUsageRead> =
                    Box::pin(async move { manager.subscription_usage().await });
                Ok(read)
            })
        }
    };
}
#[cfg(any(feature = "codex", feature = "grok"))]
pub(super) use manager_operations;

// Codex runs its own blocking tasks. The synchronous slot APIs must instead
// open and operate on the selected slot together off the executor.
#[cfg(any(feature = "grok", feature = "claude"))]
macro_rules! offline_operations {
    ($slot:ty, $error:path, $status:path) => {
        fn upstream_account_fingerprint<'a>(
            &self,
            subscriptions: &'a NativeSubscriptions,
        ) -> Operation<'a, Option<plakous_model::Digest>> {
            subscriptions.offline(Manager::PROVIDER, |path, slot| {
                <$slot>::open_explicit(path, slot)
                    .and_then(|admin| admin.upstream_account_fingerprint())
                    .map_err($error)
            })
        }

        fn offline_status<'a>(
            &self,
            subscriptions: &'a NativeSubscriptions,
        ) -> Operation<'a, NativeAuthStatus> {
            subscriptions.offline(Manager::PROVIDER, |path, slot| {
                <$slot>::open_explicit(path, slot)
                    .and_then(|admin| admin.status())
                    .map($status)
                    .map_err($error)
            })
        }

        fn logout<'a>(
            &self,
            subscriptions: &'a NativeSubscriptions,
        ) -> Operation<'a, NativeAuthStatus> {
            subscriptions.offline(Manager::PROVIDER, |path, slot| {
                <$slot>::open_explicit(path, slot)
                    .and_then(|admin| admin.logout_local())
                    .map($status)
                    .map_err($error)
            })
        }
    };
}
#[cfg(any(feature = "grok", feature = "claude"))]
pub(super) use offline_operations;

pub(super) trait Dialect: Sized + Send + Sync + 'static {
    const PROVIDER: NativeProvider;

    fn local(
        subscriptions: &NativeSubscriptions,
        login: &LocalLogin,
        client: Client,
    ) -> Result<Self, NativeSubscriptionError>;
    fn gateway(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
    ) -> impl Future<Output = Result<Self, NativeSubscriptionError>> + Send;
    fn bind(
        self,
        subscriptions: &NativeSubscriptions,
        gate: Gate,
    ) -> Result<Self, NativeSubscriptionError>;
    fn begin(self: Arc<Self>, mode: NativeLoginMode) -> impl Future<Output = StartedLogin> + Send;
}

pub(super) struct Online<M> {
    pub(super) manager: Arc<M>,
    #[cfg(feature = "codex")]
    pub(super) client: Client,
}

pub(super) struct LocalLogin {
    pub(super) acceptance: LoadedAcceptance,
    pub(super) path: PathBuf,
    pub(super) slot: CredentialSlotId,
}

impl NativeSubscriptions {
    #[cfg(any(feature = "grok", feature = "claude"))]
    pub(super) fn offline<T: Send + 'static>(
        &self,
        provider: NativeProvider,
        operation: impl FnOnce(PathBuf, CredentialSlotId) -> Result<T, NativeSubscriptionError>
        + Send
        + 'static,
    ) -> super::vertical::NativeFuture<'_, Result<T, NativeSubscriptionError>> {
        let state = self.state.clone();
        Box::pin(async move {
            run_blocking(move || operation(state.provider_record(provider), state.slot_id()?))
                .await?
        })
    }

    pub(super) async fn online<M: Dialect>(
        &self,
        gate: Gate,
    ) -> Result<Online<M>, NativeSubscriptionError> {
        let Some(gateway) = &self.gateway else {
            return Ok(self.local_manager::<M>(gate, true).await?.0);
        };
        self.require_gateway_consent(gateway, M::PROVIDER).await?;
        let client = gateway.transport.client(auth_client()?);
        let manager = M::gateway(
            Arc::clone(&gateway.custodian),
            self.custody_slot(M::PROVIDER)?,
            client.clone(),
        )
        .await?;
        Ok(Online {
            manager: Arc::new(manager.bind(self, gate)?),
            #[cfg(feature = "codex")]
            client,
        })
    }

    pub(super) async fn local_manager<M: Dialect>(
        &self,
        gate: Gate,
        recover: bool,
    ) -> Result<(Online<M>, LoadedAcceptance), NativeSubscriptionError> {
        self.require_local_custody()?;
        let login = self.prepare_local_login(M::PROVIDER, recover).await?;
        let subscriptions = self.clone();
        run_blocking(move || {
            let client = auth_client()?;
            #[cfg(test)]
            let client = match M::PROVIDER {
                #[cfg(feature = "codex")]
                NativeProvider::Codex => subscriptions
                    .codex_test_transport
                    .as_ref()
                    .map(|(client, _)| client.clone()),
                #[cfg(feature = "claude")]
                NativeProvider::Claude => subscriptions.claude_test_transport.clone(),
                #[cfg(feature = "grok")]
                NativeProvider::Xai => subscriptions.xai_test_transport.clone(),
                #[cfg(not(all(feature = "codex", feature = "claude", feature = "grok")))]
                _ => None,
            }
            .unwrap_or(client);
            let manager = M::local(&subscriptions, &login, client.clone())?;
            let online = Online {
                manager: Arc::new(manager.bind(&subscriptions, gate)?),
                #[cfg(feature = "codex")]
                client,
            };
            Ok((online, login.acceptance))
        })
        .await?
    }

    // Only an explicit login may open local state without enforcing recovery.
    pub(super) async fn start_login<M: Dialect>(
        &self,
        mode: NativeLoginMode,
        replaced_unusable: bool,
    ) -> Result<PendingNativeLogin, NativeSubscriptionError> {
        let (online, acceptance) = self.local_manager::<M>(None, false).await?;
        let consent = PendingCompatibilityConsent {
            effects: super::NativeLoginEffects(Arc::default()),
            state: self.state.clone(),
            notice: Self::notice(M::PROVIDER)?,
            exact_receipt: acceptance.exact_bytes,
            generation: acceptance.generation,
        };
        Ok(PendingNativeLogin {
            inner: online.manager.begin(mode).await?,
            consent,
            replaced_unusable,
        })
    }

    async fn prepare_local_login(
        &self,
        provider: NativeProvider,
        enforce_login_recovery: bool,
    ) -> Result<LocalLogin, NativeSubscriptionError> {
        let paths = self.state.clone();
        let notice = Self::notice(provider)?;
        let now = self.state.now()?;
        run_blocking(move || paths.prepare()).await??;
        // Refuse before reading consent or opening a provider manager:
        // an online path must not write over a newer build's state.
        if self.written_by_newer_build_unlocked(provider).await? {
            return Err(NativeSubscriptionError::CredentialWrittenByNewerBuild);
        }
        let paths = self.state.clone();
        let acceptance = run_blocking(move || paths.load_acceptance_exact(notice, now)).await??;
        let path = self.state.provider_record(provider);
        let slot = self.state.slot_id()?;
        let status = super::vertical::require_vertical(provider)?
            .offline_status(self)
            .await?;
        if enforce_login_recovery {
            self.require_recovered_login(provider, &acceptance.generation, status)
                .await?;
        }
        Ok(LocalLogin {
            acceptance,
            path,
            slot,
        })
    }
}

pub(super) fn auth_client() -> Result<Client, NativeSubscriptionError> {
    // A claimed OAuth POST cannot safely retry after an HTTP/2 stream reset.
    let client = Client::new_http1(plakous_providers::transport::Limits::default())
        .map_err(|_| NativeSubscriptionError::Internal)?;
    #[cfg(all(feature = "test-support", not(target_arch = "wasm32")))]
    let client = scripted_providers(client)?;
    Ok(client)
}

/// Dials the providers' account services at the loopback port that the
/// repository's scripted sign-ins name in `PLAK_TEST_PROVIDER_PORT`.
#[cfg(all(feature = "test-support", not(target_arch = "wasm32")))]
fn scripted_providers(client: Client) -> Result<Client, NativeSubscriptionError> {
    use plakous_providers::transport::Origin;
    let Some(port) = std::env::var_os("PLAK_TEST_PROVIDER_PORT") else {
        return Ok(client);
    };
    let port = port.to_str().and_then(|port| port.parse().ok());
    let port = port.ok_or(NativeSubscriptionError::Internal)?;
    let scripted = Origin::loopback_http(std::net::Ipv4Addr::LOCALHOST.into(), port);
    let scripted = scripted.map_err(|_| NativeSubscriptionError::Internal)?;
    [
        "https://api.anthropic.com",
        "https://auth.openai.com",
        "https://auth.x.ai",
        "https://chatgpt.com",
        "https://cli-chat-proxy.grok.com",
        "https://platform.claude.com",
    ]
    .into_iter()
    .try_fold(client, |client, provider| {
        let provider = Origin::parse(provider).map_err(|_| NativeSubscriptionError::Internal)?;
        Ok(client.with_test_dial_override(provider, scripted.clone(), client.clone()))
    })
}

#[allow(
    clippy::match_same_arms,
    reason = "unknown non-exhaustive lifecycle states fail closed as quarantined"
)]
pub(super) fn map_offline_lifecycle(
    status: plakous_providers::auth::OfflineCredentialLifecycle,
) -> NativeAuthStatus {
    use plakous_providers::auth::OfflineCredentialLifecycle as Lifecycle;
    match status {
        Lifecycle::SignedOut => NativeAuthStatus::SignedOut,
        Lifecycle::Ready => NativeAuthStatus::Ready,
        Lifecycle::RefreshRequired => NativeAuthStatus::RefreshRequired,
        Lifecycle::Quarantined => NativeAuthStatus::Quarantined,
        Lifecycle::Refreshing => NativeAuthStatus::Refreshing,
        Lifecycle::Revoked => NativeAuthStatus::Revoked,
        Lifecycle::LoginRequired => NativeAuthStatus::LoginRequired,
        Lifecycle::WrittenByNewerBuild => NativeAuthStatus::WrittenByNewerBuild,
        _ => NativeAuthStatus::Quarantined,
    }
}
