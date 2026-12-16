//! Dispatch admission, refresh, revoke and local logout.
use super::dispatch_credential_admitted;

use super::{
    Duration, ForcedRefresh, Instant, NativeAuthStatus, NativeProvider, NativeSubscriptionError,
    NativeSubscriptionStatus, NativeSubscriptions, run_blocking,
};

/// Bound on how long dispatch admission waits for another owner's claimed
/// refresh to settle; a refresh exchange is bounded well inside it.
const REFRESH_IN_FLIGHT_WAIT: Duration = Duration::from_secs(30);
const REFRESH_IN_FLIGHT_POLL: Duration = Duration::from_millis(200);

impl NativeSubscriptions {
    /// Admits one provider for a dispatch-shaped use (child spawn) exactly as
    /// the model-catalog and inference paths do: refresh first, then read the
    /// durable status, then apply [`dispatch_credential_admitted`].
    ///
    /// The refresh is best effort: its failure is reported through the
    /// fail-closed status read that follows, never swallowed into Ready. A
    /// durable xAI Unknown is reclaimed on the stored refresh token here, so a
    /// crash mid-refresh does not refuse the next child.
    ///
    /// # Errors
    ///
    /// Returns [`NativeSubscriptionError::CredentialUnavailable`] when the
    /// admission rule refuses the credential, and the status read's own
    /// storage errors otherwise.
    pub async fn admit_for_dispatch(
        &self,
        provider: NativeProvider,
    ) -> Result<NativeSubscriptionStatus, NativeSubscriptionError> {
        self.await_refresh_in_flight(provider).await?;
        let _ = self.refresh(provider).await;
        let status = self.await_refresh_in_flight(provider).await?;
        if !dispatch_credential_admitted(provider, status.credential()) {
            return Err(NativeSubscriptionError::CredentialUnavailable);
        }
        Ok(status)
    }

    /// Reads the status, waiting a bounded time while a refresh another task
    /// or process claimed is in flight, so admission judges its outcome
    /// rather than the transient Unknown record it writes first.
    async fn await_refresh_in_flight(
        &self,
        provider: NativeProvider,
    ) -> Result<NativeSubscriptionStatus, NativeSubscriptionError> {
        let deadline = Instant::now() + REFRESH_IN_FLIGHT_WAIT;
        loop {
            let status = self.status(provider).await?;
            if status.credential() != NativeAuthStatus::Refreshing || Instant::now() >= deadline {
                return Ok(status);
            }
            run_blocking(|| std::thread::sleep(REFRESH_IN_FLIGHT_POLL)).await?;
        }
    }

    /// Ensures the exact selected subscription credential is fresh enough for
    /// inference, without claiming that an already-fresh credential rotated.
    ///
    /// # Errors
    ///
    /// Codex/Claude leave an ambiguous rotating-token result quarantined.
    /// xAI retries the still-stored refresh token on a new claimed generation.
    ///
    pub async fn refresh(
        &self,
        provider: NativeProvider,
    ) -> Result<NativeAuthStatus, NativeSubscriptionError> {
        route!(provider, {
            if let Some(gateway) = &self.gateway {
                super::vertical::require_vertical(provider)?;
                return Ok(self.gateway_refresh(gateway, provider, false).await?.0);
            }
            let lock = self.acquire_compatibility_lock(provider).await?;
            let status = self.refresh_locked(provider, false).await?;
            lock.verify()?;
            Ok(status)
        })
    }

    /// Claims one refresh grant regardless of the stored expiry and reports
    /// the new access-token expiry. It never reports success without a grant.
    ///
    /// # Errors
    ///
    /// The same fail-closed failures as [`Self::refresh`].
    pub async fn refresh_now(
        &self,
        provider: NativeProvider,
    ) -> Result<ForcedRefresh, NativeSubscriptionError> {
        route!(provider, {
            if let Some(gateway) = &self.gateway {
                super::vertical::require_vertical(provider)?;
                return self.gateway_refresh_now(gateway, provider).await;
            }
            let lock = self.acquire_compatibility_lock(provider).await?;
            let status = self.refresh_locked(provider, true).await?;
            let access_expires_at = self.access_expires_at_locked(provider).await?;
            lock.verify()?;
            Ok(ForcedRefresh {
                status,
                access_expires_at,
            })
        })
    }

    /// Reports whether the stored access token of a `Ready` credential has
    /// expired, from local state only: no provider network I/O and no claim.
    /// The offline status stays `Ready` for such a token because the next
    /// refresh renews it.
    ///
    /// # Errors
    ///
    /// Fails closed for a missing, non-`Ready`, or unreadable record.
    pub async fn access_token_expired(
        &self,
        provider: NativeProvider,
    ) -> Result<bool, NativeSubscriptionError> {
        self.access_token_expires_within(provider, Duration::ZERO)
            .await
    }

    /// Reports whether a `Ready` credential's stored access token expires
    /// within `window`, from local state only: no provider network I/O and no
    /// claim. A caller that must never renew (an exact-reopen probe the
    /// source may kill at its deadline) asks this before resolving a route.
    ///
    /// # Errors
    ///
    /// Fails closed like [`Self::access_token_expired`].
    pub async fn access_token_expires_within(
        &self,
        provider: NativeProvider,
        window: Duration,
    ) -> Result<bool, NativeSubscriptionError> {
        route!(
            provider,
            {
                let access_expires_at = if let Some(gateway) = &self.gateway {
                    let facts = self.gateway_facts(gateway, provider).await?;
                    if facts.status != plakous_providers::auth::custody::CustodyStatus::Ready {
                        return Err(NativeSubscriptionError::CredentialUnavailable);
                    }
                    facts
                        .access_expires_at_unix_ms
                        .ok_or(NativeSubscriptionError::CredentialUnavailable)?
                        / 1000
                } else {
                    let lock = self.acquire_compatibility_lock(provider).await?;
                    let access_expires_at = self.access_expires_at_locked(provider).await?;
                    lock.verify()?;
                    access_expires_at
                };
                Ok(access_expires_at <= self.state.now()?.saturating_add(window.as_secs()))
            },
            window
        )
    }

    /// Stored access-token expiry under the held compatibility lock; opening
    /// the provider manager performs no network I/O.
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    async fn access_expires_at_locked(
        &self,
        provider: NativeProvider,
    ) -> Result<u64, NativeSubscriptionError> {
        super::vertical::require_vertical(provider)?
            .access_expires_at(self)
            .await
    }

    /// Runs one refresh under the held compatibility lock; `force` claims a
    /// grant even when the stored access token is still fresh.
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) async fn refresh_locked(
        &self,
        provider: NativeProvider,
        force: bool,
    ) -> Result<NativeAuthStatus, NativeSubscriptionError> {
        let status = super::vertical::require_vertical(provider)?
            .refresh(self, force)
            .await?;
        // Refresh legitimately advances durable credential generations. Re-pin
        // the cleared login-recovery marker so the recovery gate does not treat
        // the owner-managed rotation as a foreign slot takeover.
        if matches!(
            status,
            NativeAuthStatus::Ready | NativeAuthStatus::RefreshRequired
        ) {
            let paths = self.state.clone();
            let notice = Self::notice(provider)?;
            run_blocking(move || {
                let consent = paths.load_acceptance_exact(notice, paths.now()?)?;
                paths.repin_after_refresh(provider, &consent.generation)
            })
            .await??;
        }
        Ok(status)
    }

    /// Attempts exact remote revocation and commits the provider-defined local
    /// tombstone only after the claimed transaction reaches that terminal.
    ///
    /// # Errors
    ///
    /// Ambiguous remote outcomes remain quarantined; they are not reported as
    /// local logout success.
    pub async fn revoke(
        &self,
        provider: NativeProvider,
    ) -> Result<NativeAuthStatus, NativeSubscriptionError> {
        route!(provider, {
            let lock = self.acquire_compatibility_lock(provider).await?;
            let status = super::vertical::require_vertical(provider)?
                .revoke(self)
                .await?;
            lock.verify()?;
            Ok(status)
        })
    }

    /// Retires local credential and login-recovery state without acceptance or
    /// network I/O.
    ///
    /// An existing credential is replaced by a revoked tombstone; an absent
    /// credential remains signed out. In both cases, any paired login-recovery
    /// marker is retired. No remote revocation claim is made.
    ///
    /// # Errors
    ///
    /// Fails closed for unsafe, malformed, or stale selected-slot state.
    pub async fn logout_local(
        &self,
        provider: NativeProvider,
    ) -> Result<NativeAuthStatus, NativeSubscriptionError> {
        route!(provider, {
            let lock = self.acquire_compatibility_lock(provider).await?;
            let status = self.logout_local_unlocked(provider).await?;
            lock.verify()?;
            if matches!(
                status,
                NativeAuthStatus::Revoked | NativeAuthStatus::SignedOut
            ) {
                let paths = self.state.clone();
                run_blocking(move || paths.retire_login_recovery(provider)).await??;
            }
            lock.verify()?;
            Ok(status)
        })
    }

    /// Replaces a newer build's login state after the operator explicitly
    /// confirmed it: the stored login is retired locally (that build must log
    /// in again), its recovery state is cleared and a newer receipt removed.
    /// A receipt this build wrote is kept.
    ///
    /// # Errors
    ///
    /// Fails closed for unsafe or stale selected-slot state.
    pub async fn replace_newer_build_state(
        &self,
        provider: NativeProvider,
    ) -> Result<NativeAuthStatus, NativeSubscriptionError> {
        route!(provider, {
            let lock = self.acquire_compatibility_lock(provider).await?;
            if !self.written_by_newer_build_unlocked(provider).await? {
                let status = self.status_unlocked(provider).await?.credential();
                lock.verify()?;
                return Ok(status);
            }
            let status = if self.offline_credential_unlocked(provider).await?
                == NativeAuthStatus::WrittenByNewerBuild
            {
                self.logout_local_unlocked(provider).await?
            } else {
                self.offline_credential_unlocked(provider).await?
            };
            lock.verify()?;
            let paths = self.state.clone();
            let notice = Self::notice(provider)?;
            run_blocking(move || {
                paths.retire_login_recovery(provider)?;
                paths.retire_newer_receipt(notice)
            })
            .await??;
            lock.verify()?;
            Ok(status)
        })
    }

    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) async fn logout_local_unlocked(
        &self,
        provider: NativeProvider,
    ) -> Result<NativeAuthStatus, NativeSubscriptionError> {
        let paths = self.state.clone();
        run_blocking(move || paths.prepare()).await??;
        super::vertical::require_vertical(provider)?
            .logout(self)
            .await
    }
}
