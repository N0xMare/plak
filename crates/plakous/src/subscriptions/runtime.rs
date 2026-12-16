#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
use super::SubscriptionState;
#[cfg(all(test, any(feature = "codex", feature = "grok", feature = "claude")))]
use super::child;
use super::{Duration, NativeProvider, NativeSubscriptionError, SubscriptionPaths, Timestamp, fmt};
use std::time::{SystemTime, UNIX_EPOCH};

// Refresh/setup plus the bounded catalog lookup and cleanup margin.
pub(super) const MODEL_CATALOG_DEADLINE: Duration = Duration::from_secs(120);
/// Curated owner of Plak's native subscription operations.
///
/// Construction is offline and accepts only fixed Plak-owned paths. Every
/// online operation validates exact persisted compatibility consent, creates a
/// provider-blind bounded client internally, and exposes no credential or
/// provider-native route object.
#[derive(Clone)]
pub struct NativeSubscriptions {
    #[cfg(all(
        feature = "test-support",
        any(feature = "codex", feature = "grok", feature = "claude")
    ))]
    pub(super) usage_fixture: Option<std::sync::Arc<super::usage::test_usage::Read>>,
    #[cfg(all(test, any(feature = "codex", feature = "grok", feature = "claude")))]
    pub(super) child_backoff: Option<child::BackoffHook>,
    #[cfg(all(test, feature = "codex"))]
    pub(super) codex_test_transport: Option<(
        plakous_providers::transport::Client,
        plakous_providers::openai::EndpointOrigin,
    )>,
    /// The client every SuperGrok exchange dials through, in tests.
    #[cfg(all(test, feature = "grok"))]
    pub(super) xai_test_transport: Option<plakous_providers::transport::Client>,
    /// The client every Claude exchange dials through, in tests.
    #[cfg(all(test, feature = "claude"))]
    pub(super) claude_test_transport: Option<plakous_providers::transport::Client>,
    /// The session Claude requests name, in tests.
    #[cfg(all(test, feature = "claude"))]
    pub(super) claude_test_session: Option<plakous_model::SessionId>,
    pub(super) catalog_retries: bool,
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) state: SubscriptionState,
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) exchange_observer:
        Option<std::sync::Arc<dyn plakous_providers::transport::ExchangeObserver>>,
    /// The credential gateway holding these logins, under gateway custody.
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) gateway: Option<super::custody::SubscriptionGateway>,
}

impl NativeSubscriptions {
    /// Reads only an authenticated upstream-account digest for local comparison.
    /// This never refreshes, contacts a provider or exposes account/token text.
    /// Missing, busy or unreadable evidence cannot establish account equality.
    ///
    /// # Errors
    /// Refuses an omitted/different vertical and unsafe or foreign state.
    pub async fn upstream_account_fingerprint(
        &self,
        provider: NativeProvider,
    ) -> Result<Option<plakous_model::Digest>, NativeSubscriptionError> {
        route!(provider, {
            let vertical = super::vertical::require_vertical(provider)?;
            self.state.require_provider(provider)?;
            self.require_local_custody()?;
            let state = self.state.clone();
            if !run_blocking(move || state.layout_exists()).await?? {
                return Ok(None);
            }
            let Some(lock) = self.try_acquire_compatibility_lock(provider).await? else {
                return Ok(None);
            };
            let fingerprint = vertical.upstream_account_fingerprint(self).await?;
            lock.verify()?;
            Ok(fingerprint)
        })
    }
    /// Lists local names from the exact vertical's private account directory.
    /// Hidden trash and invalid names are not accounts. No credentials are read.
    ///
    /// # Errors
    /// Refuses an omitted vertical and unsafe directory ancestors.
    pub async fn named_accounts(
        &self,
        provider: NativeProvider,
    ) -> Result<Vec<String>, NativeSubscriptionError> {
        self.named_accounts_bounded(provider, usize::MAX)
            .await
            .map(|(names, _, _)| names)
    }

    /// Lists at most `maximum` directory entries, reporting a truncated scan.
    /// Invalid names count toward the scan bound and no credentials are read.
    ///
    /// # Errors
    /// Refuses an omitted vertical and unsafe directory ancestors.
    pub async fn named_accounts_bounded(
        &self,
        provider: NativeProvider,
        maximum: usize,
    ) -> Result<(Vec<String>, usize, bool), NativeSubscriptionError> {
        route!(
            provider,
            {
                super::vertical::require_vertical(provider)?;
                self.state.require_provider(provider)?;
                self.require_local_custody()?;
                let state = self.state.clone();
                run_blocking(move || state.named_accounts_bounded(provider, maximum)).await?
            },
            maximum
        )
    }
    /// Reports whether this selected named account exists, without creating it.
    /// Bare defaults always exist as selections, even when signed out.
    ///
    /// # Errors
    /// Refuses an omitted/different vertical and unsafe storage.
    pub async fn account_exists(
        &self,
        provider: NativeProvider,
    ) -> Result<bool, NativeSubscriptionError> {
        route!(provider, {
            super::vertical::require_vertical(provider)?;
            self.state.require_provider(provider)?;
            if !self.state.is_named() {
                return Ok(true);
            }
            if let Some(gateway) = &self.gateway {
                return match self.gateway_facts(gateway, provider).await {
                    Ok(_) => Ok(true),
                    Err(NativeSubscriptionError::CredentialUnavailable) => Ok(false),
                    Err(error) => Err(error),
                };
            }
            let state = self.state.clone();
            run_blocking(move || state.layout_exists()).await?
        })
    }
    /// Selects one named account without creating its directory or reading credentials.
    ///
    /// # Errors
    /// Rejects invalid names and mismatched subscription selections.
    pub fn for_named_account(
        &self,
        provider: NativeProvider,
        name: &str,
    ) -> Result<Self, NativeSubscriptionError> {
        native!(
            {
                let mut selected = self.clone();
                selected.state = self.state.for_named_account(provider, name)?;
                Ok(selected)
            },
            {
                let _ = name;
                Err(NativeSubscriptionError::NotCompiled(provider))
            }
        )
    }

    /// Creates a missing named directory for an explicit login attempt.
    /// An abandoned new directory is removed after its last pending authority
    /// is dropped, unless a later writer or credential publication won.
    /// Defaults and pre-existing directories are never removed by this attempt.
    ///
    /// # Errors
    /// Refuses unsafe paths or a different selected vertical.
    pub async fn create_account_for_login(
        &self,
        provider: NativeProvider,
    ) -> Result<Self, NativeSubscriptionError> {
        route!(provider, {
            super::vertical::require_vertical(provider)?;
            self.state.require_provider(provider)?;
            self.require_local_custody()?;
            let mut selected = self.clone();
            let state = self.state.clone();
            selected.state = run_blocking(move || state.create_account_for_login()).await??;
            Ok(selected)
        })
    }

    /// Removes only a named slot proved signed out, under its compatibility lock.
    ///
    /// # Errors
    /// Defaults, credential-bearing slots, unsafe paths and busy writers refuse.
    pub async fn remove_signed_out_account(
        &self,
        provider: NativeProvider,
    ) -> Result<(), NativeSubscriptionError> {
        route!(provider, {
            self.state.require_named()?;
            let lock = self
                .try_acquire_compatibility_lock(provider)
                .await?
                .ok_or(NativeSubscriptionError::AccountBusy)?;
            let state = self.state.clone();
            let profile = Self::notice(provider)?.profile_id();
            run_blocking(move || state.require_signed_out_for_removal(provider, profile)).await??;
            let state = self.state.clone();
            run_blocking(move || state.remove_named_directory(&lock)).await?
        })
    }

    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) const fn from_state(state: SubscriptionState) -> Self {
        Self {
            #[cfg(feature = "test-support")]
            usage_fixture: None,
            #[cfg(test)]
            child_backoff: None,
            #[cfg(all(test, feature = "codex"))]
            codex_test_transport: None,
            #[cfg(all(test, feature = "grok"))]
            xai_test_transport: None,
            #[cfg(all(test, feature = "claude"))]
            claude_test_transport: None,
            #[cfg(all(test, feature = "claude"))]
            claude_test_session: None,
            state,
            exchange_observer: None,
            catalog_retries: true,
            gateway: None,
        }
    }
    /// Creates the curated facade without filesystem or network I/O.
    #[must_use]
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub const fn new(paths: SubscriptionPaths) -> Self {
        Self::from_state(SubscriptionState::new(paths))
    }

    /// Creates the curated facade without filesystem or network I/O.
    #[must_use]
    #[cfg(not(any(feature = "codex", feature = "grok", feature = "claude")))]
    pub fn new(_paths: SubscriptionPaths) -> Self {
        Self {
            catalog_retries: true,
        }
    }

    /// Test-only replacement for compatibility and credential time.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    #[must_use]
    pub fn with_clock(self, clock: std::sync::Arc<dyn plakous_model::Clock>) -> Self {
        native!(
            Self {
                state: self.state.with_clock(clock),
                ..self
            },
            {
                drop(clock);
                self
            }
        )
    }

    /// Uses one physical attempt per model lookup, including background refresh.
    /// Child binding may retry the whole operation after releasing its authority;
    /// receipt renewals are always single-attempt.
    #[must_use]
    pub const fn without_model_lookup_retries(mut self) -> Self {
        self.catalog_retries = false;
        self
    }

    /// Attaches passive observation to Claude and Grok inference, never auth exchanges.
    #[cfg(any(
        feature = "codex",
        feature = "grok",
        feature = "claude",
        feature = "openai",
        feature = "xai",
        feature = "anthropic",
        feature = "openrouter",
        feature = "web-fetch"
    ))]
    #[must_use]
    pub fn with_exchange_observer(
        self,
        observer: Option<std::sync::Arc<dyn plakous_providers::transport::ExchangeObserver>>,
    ) -> Self {
        native!(
            Self {
                exchange_observer: observer,
                ..self
            },
            {
                drop(observer);
                self
            }
        )
    }
}

impl fmt::Debug for NativeSubscriptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("NativeSubscriptions(<redacted fixed Plak paths>)")
    }
}

#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
pub(super) fn unix_now() -> Result<u64, NativeSubscriptionError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| NativeSubscriptionError::Internal)
}

pub(super) fn timestamp_now() -> Result<Timestamp, NativeSubscriptionError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| NativeSubscriptionError::Internal)?;
    Timestamp::new(duration.as_secs(), duration.subsec_nanos())
        .map_err(|_| NativeSubscriptionError::Internal)
}

/// Runs a claimed refresh as its own task: a dropped caller (a usage-read
/// timeout, a closed menu) never strands a started claim mid-exchange.
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
pub(super) async fn detached<F>(refresh: F) -> Result<F::Output, NativeSubscriptionError>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(refresh)
        .await
        .map_err(|_| NativeSubscriptionError::Internal)
}

pub(super) async fn run_blocking<F, T>(operation: F) -> Result<T, NativeSubscriptionError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| NativeSubscriptionError::Internal)
}
