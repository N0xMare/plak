//! Native login: instructions, compatibility consent and completion.
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
use super::{
    CompatibilityNotice, LoginRecoveryOperation, PrivateFilesystemLock, SubscriptionState,
    run_blocking,
};
use super::{
    NativeAuthStatus, NativeLoginInstructions, NativeLoginMode, NativeProvider,
    NativeSubscriptionError, NativeSubscriptions, fmt,
};

/// One non-cloneable native login operation bound to its exact manager.
pub struct PendingNativeLogin {
    pub(super) inner: Box<dyn NativePendingLogin>,
    pub(super) consent: PendingCompatibilityConsent,
    pub(super) replaced_unusable: bool,
}

#[derive(Clone)]
pub(super) struct PendingCompatibilityConsent {
    pub(super) effects: super::NativeLoginEffects,
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) state: SubscriptionState,
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) notice: CompatibilityNotice,
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) exact_receipt: Vec<u8>,
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) generation: String,
}

#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
impl PendingCompatibilityConsent {
    pub(super) async fn validate_at(&self, now: u64) -> Result<(), NativeSubscriptionError> {
        let paths = self.state.clone();
        let notice = self.notice;
        let expected = self.exact_receipt.clone();
        let expected_generation = self.generation.clone();
        run_blocking(move || {
            let current = paths.load_acceptance_exact(notice, now)?;
            if current.exact_bytes != expected || current.generation != expected_generation {
                return Err(NativeSubscriptionError::AcceptanceRequired);
            }
            Ok(())
        })
        .await?
    }

    async fn revoke_local_after_change(&self) -> Result<(), NativeSubscriptionError> {
        let status = NativeSubscriptions::from_state(self.state.clone())
            .logout_local_unlocked(self.notice.provider())
            .await?;
        if status != NativeAuthStatus::Revoked {
            return Err(NativeSubscriptionError::CredentialUnavailable);
        }
        Ok(())
    }

    fn arm_recovery(&self) -> Result<LoginRecoveryOperation, NativeSubscriptionError> {
        self.state
            .arm_login_recovery(self.notice.provider(), &self.generation)
    }

    fn clear_recovery(
        &self,
        operation: &LoginRecoveryOperation,
        credential_generation: u64,
    ) -> Result<(), NativeSubscriptionError> {
        self.state
            .clear_login_recovery(self.notice.provider(), operation, credential_generation)
    }

    fn restore_recovery(
        &self,
        operation: &LoginRecoveryOperation,
    ) -> Result<(), NativeSubscriptionError> {
        self.state
            .restore_login_recovery(self.notice.provider(), operation)
    }
}

pub(super) trait NativePendingLogin: Send {
    /// Holds a signed-in slot to its provider account at commit.
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    fn keep_signed_in_account(&mut self);
    fn instructions(&self) -> NativeLoginInstructions<'_>;
    fn validate_remote_input(&self, _input: &str) -> Result<(), NativeSubscriptionError> {
        Err(NativeSubscriptionError::InvalidCallback)
    }
    fn complete(
        self: Box<Self>,
        _consent: PendingCompatibilityConsent,
    ) -> super::vertical::Operation<'static, NativeAuthStatus> {
        Box::pin(async { Err(NativeSubscriptionError::Internal) })
    }
    fn complete_remote(
        self: Box<Self>,
        consent: PendingCompatibilityConsent,
        authorization_input: &str,
    ) -> super::vertical::Operation<'_, NativeAuthStatus>;
}

impl PendingNativeLogin {
    /// Retains read-only effect-boundary evidence after completion consumes this token.
    #[must_use]
    pub fn effects(&self) -> super::NativeLoginEffects {
        self.consent.effects.clone()
    }
    /// Whether opening this login retired an unusable stored record.
    #[must_use]
    pub const fn replaced_unusable_record(&self) -> bool {
        self.replaced_unusable
    }

    /// Returns the exact instructions intended for the operator.
    #[must_use]
    pub fn instructions(&self) -> NativeLoginInstructions<'_> {
        self.inner.instructions()
    }

    /// Validates a paste without consuming pending authority or provider I/O.
    ///
    /// # Errors
    /// Returns the provider's redacted local callback, profile or deadline refusal.
    pub fn validate_remote_input(&self, input: &str) -> Result<(), NativeSubscriptionError> {
        self.inner.validate_remote_input(input)
    }

    /// Completes the admitted automatic or device login under its exact consent.
    ///
    /// # Errors
    /// Returns the provider's redacted authentication, profile or storage error.
    pub async fn complete(self) -> Result<NativeAuthStatus, NativeSubscriptionError> {
        self.inner.complete(self.consent).await
    }

    /// Completes the admitted paste-complete browser login under its exact consent.
    ///
    /// # Errors
    /// Returns the provider's redacted authentication, profile or storage error.
    pub async fn complete_remote(
        self,
        authorization_input: &str,
    ) -> Result<NativeAuthStatus, NativeSubscriptionError> {
        self.inner
            .complete_remote(self.consent, authorization_input)
            .await
    }
}

#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
pub(super) async fn complete_pending_with_consent<F, Fut, C>(
    consent: &PendingCompatibilityConsent,
    mut now: C,
    operation: F,
) -> Result<NativeAuthStatus, NativeSubscriptionError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<NativeAuthStatus, NativeSubscriptionError>>,
    C: FnMut() -> Result<u64, NativeSubscriptionError>,
{
    use plakous_providers::auth::PrivateCredentialStore;
    use std::sync::Arc;

    let subscriptions = NativeSubscriptions::from_state(consent.state.clone());
    let lock = subscriptions
        .acquire_compatibility_lock(consent.notice.provider())
        .await?;
    consent.validate_at(now()?).await?;
    lock.verify()?;
    if !consent.effects.enter_publication() {
        return Err(NativeSubscriptionError::Internal);
    }
    let mut armed = ArmedLoginRecovery {
        consent: consent.clone(),
        operation: Some(consent.arm_recovery()?),
    };
    if let Err(error) = consent.validate_at(now()?).await {
        lock.verify()?;
        consent.restore_recovery(&armed.settle())?;
        consent.effects.mark_recovery_restored();
        return Err(error);
    }
    lock.verify()?;
    // A running blocking write cannot be aborted. The last owner settles
    // recovery before releasing the lock, even if this future is dropped.
    let guard = Arc::new((armed, lock));
    let result = PrivateCredentialStore::with_login_guard(guard.clone(), operation()).await;
    let (mut armed, lock) =
        Arc::try_unwrap(guard).map_err(|_| NativeSubscriptionError::Internal)?;
    let recovery = armed.settle();
    let status = match result {
        Ok(status) => status,
        Err(error) => {
            lock.verify()?;
            if consent
                .state
                .current_credential_generation(consent.notice.provider())?
                == recovery.credential_generation_before
            {
                consent.restore_recovery(&recovery)?;
                lock.verify()?;
                consent.effects.mark_recovery_restored();
            }
            return Err(error);
        }
    };
    lock.verify()?;
    if let Err(error) = consent.validate_at(now()?).await {
        consent.revoke_local_after_change().await?;
        lock.verify()?;
        consent
            .state
            .retire_login_recovery(consent.notice.provider())?;
        return Err(error);
    }
    if status != NativeAuthStatus::Ready {
        return Err(NativeSubscriptionError::CredentialUnavailable);
    }
    lock.verify()?;
    let generation = consent
        .state
        .current_credential_generation(consent.notice.provider())?
        .ok_or(NativeSubscriptionError::CredentialUnavailable)?;
    consent.clear_recovery(&recovery, generation)?;
    lock.verify()?;
    Ok(NativeAuthStatus::Ready)
}

/// Login recovery armed for one in-flight completion.
///
/// A completion future dropped before its provider exchange settles (Ctrl-C
/// or a timeout while the browser callback is pending) restores the marker
/// exactly as the error path does: only while the credential generation is
/// still the one seen at arming, so a credential the exchange may already
/// have committed keeps its recovery marker. A killed process never runs
/// this, so crash recovery still sees the armed marker.
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
struct ArmedLoginRecovery {
    consent: PendingCompatibilityConsent,
    operation: Option<LoginRecoveryOperation>,
}

#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
impl ArmedLoginRecovery {
    fn settle(&mut self) -> LoginRecoveryOperation {
        self.operation
            .take()
            .unwrap_or_else(|| unreachable!("login recovery is settled exactly once"))
    }
}

#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
impl Drop for ArmedLoginRecovery {
    fn drop(&mut self) {
        let Some(operation) = self.operation.take() else {
            return;
        };
        if self
            .consent
            .state
            .current_credential_generation(self.consent.notice.provider())
            .is_ok_and(|current| current == operation.credential_generation_before)
        {
            let _ = self.consent.restore_recovery(&operation);
        }
    }
}

impl fmt::Debug for PendingNativeLogin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PendingNativeLogin(<redacted non-cloneable login>)")
    }
}

impl NativeSubscriptions {
    /// Starts one exact local or remote login after compatibility admission.
    ///
    /// # Errors
    ///
    /// Rejects missing consent, unsafe storage, unavailable profile, local
    /// binding failure, or provider transport failure.
    pub async fn begin_login(
        &self,
        provider: NativeProvider,
        mode: NativeLoginMode,
    ) -> Result<PendingNativeLogin, NativeSubscriptionError> {
        self.begin_login_with_policy(provider, mode, true).await
    }

    /// Starts a login into a vacant slot or for the same provider account.
    ///
    /// # Errors
    /// As for [`Self::begin_login`], but refuses to retire a login or clear recovery.
    pub async fn begin_login_preserving_account(
        &self,
        provider: NativeProvider,
        mode: NativeLoginMode,
    ) -> Result<PendingNativeLogin, NativeSubscriptionError> {
        self.begin_login_with_policy(provider, mode, false).await
    }

    async fn begin_login_with_policy(
        &self,
        provider: NativeProvider,
        mode: NativeLoginMode,
        allow_retirement: bool,
    ) -> Result<PendingNativeLogin, NativeSubscriptionError> {
        route!(
            provider,
            {
                let lock = self.acquire_compatibility_lock(provider).await?;
                let (replaced_unusable, keep_account) = if allow_retirement {
                    (self.retire_unusable_login(provider, &lock).await?, false)
                } else {
                    let keep = match self.status_unlocked(provider).await {
                        Ok(status) => match status.credential() {
                            NativeAuthStatus::SignedOut | NativeAuthStatus::Revoked => false,
                            NativeAuthStatus::Ready
                            | NativeAuthStatus::RefreshRequired
                            | NativeAuthStatus::Refreshing => true,
                            _ => return Err(NativeSubscriptionError::AccountReplacementRefused),
                        },
                        Err(
                            NativeSubscriptionError::CredentialProfileChanged
                            | NativeSubscriptionError::CredentialWrittenByNewerBuild,
                        ) => return Err(NativeSubscriptionError::AccountReplacementRefused),
                        Err(error) => return Err(error),
                    };
                    (false, keep)
                };
                let mut pending = super::vertical::require_vertical(provider)?
                    .begin_login(self, mode, replaced_unusable)
                    .await?;
                if keep_account {
                    pending.inner.keep_signed_in_account();
                }
                lock.verify()?;
                Ok(pending)
            },
            mode,
            allow_retirement
        )
    }

    /// Recovery can be armed even with no live credential. Clearing just the
    /// recovery markers must not trigger a warning about a provider grant.
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    async fn retire_unusable_login(
        &self,
        provider: NativeProvider,
        lock: &PrivateFilesystemLock,
    ) -> Result<bool, NativeSubscriptionError> {
        let replaced_unusable = match self.status_unlocked(provider).await {
            Ok(status) => match status.credential() {
                // Only the operator's confirmed replacement may retire it.
                NativeAuthStatus::WrittenByNewerBuild => {
                    return Err(NativeSubscriptionError::CredentialWrittenByNewerBuild);
                }
                NativeAuthStatus::Quarantined => !matches!(
                    self.offline_credential_unlocked(provider).await?,
                    NativeAuthStatus::SignedOut | NativeAuthStatus::Revoked
                ),
                NativeAuthStatus::LoginRequired => true,
                _ => return Ok(false),
            },
            Err(NativeSubscriptionError::CredentialProfileChanged) => true,
            Err(error) => return Err(error),
        };
        if replaced_unusable {
            let status = self.logout_local_unlocked(provider).await?;
            if !matches!(
                status,
                NativeAuthStatus::Revoked | NativeAuthStatus::SignedOut
            ) {
                return Err(NativeSubscriptionError::CredentialUnavailable);
            }
        }
        let paths = self.state.clone();
        run_blocking(move || paths.retire_login_recovery(provider)).await??;
        lock.verify()?;
        Ok(replaced_unusable)
    }
}
