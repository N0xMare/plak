//! The account worker's store: the home's subscription logins under the
//! gateway's state root, and its API-key files. Every call blocks on one
//! executor; the worker thread owns it.

use std::future::Future;

use plakd_accounts::home::{AccountHome, SecretShelf};
use plakd_accounts::{AccountRef, Vertical};
use plakous::application::ApplicationExecutor;
use plakous::model::SubscriptionUsageRead;
use plakous::subscriptions::{
    CompatibilityStatus, NativeAuthStatus, NativeLoginMode, NativeProvider,
    NativeSubscriptionError, NativeSubscriptions, PendingNativeLogin, SubscriptionPaths,
};

/// The routes the account roster lists, in registry order. A configured
/// compatible endpoint is the host's, not an account here.
const ROSTER: [Vertical; 7] = [
    Vertical::Codex,
    Vertical::Grok,
    Vertical::Claude,
    Vertical::OpenAi,
    Vertical::XaiApi,
    Vertical::Anthropic,
    Vertical::OpenRouter,
];

/// Why an account call failed.
#[derive(Debug, Eq, PartialEq)]
pub enum AccountError {
    /// The account is not a subscription login.
    NotSubscription,
    /// The executor could not run the call; its effect is unknown.
    Execution,
    /// The store's answer.
    Subscription(NativeSubscriptionError),
    /// The home's API-key store refused.
    KeyStore(String),
}

impl std::fmt::Display for AccountError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSubscription => formatter.write_str("not a subscription account"),
            Self::Execution => formatter.write_str("application execution failed"),
            Self::Subscription(error) => write!(formatter, "{error}"),
            Self::KeyStore(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for AccountError {}

/// Why a login could not be prepared.
#[derive(Debug, Eq, PartialEq)]
pub enum LoginPrepError {
    /// The caller consented to another notice revision.
    NoticeMismatch,
    /// The compiled compatibility profile is inactive or unsupported.
    Inactive,
    /// A newer build wrote the slot and the caller did not consent to
    /// replacing it.
    NewerBuild,
    /// The store refused.
    Account(AccountError),
}

impl From<AccountError> for LoginPrepError {
    fn from(error: AccountError) -> Self {
        Self::Account(error)
    }
}

/// Why a logout did not settle.
#[derive(Debug, Eq, PartialEq)]
pub enum LogoutError {
    /// Nothing was changed.
    Refused(AccountError),
    /// A provider or store call ran and its outcome is unknown.
    OutcomeUnknown,
}

/// One offline read of a stored subscription login.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OfflineStatus {
    pub compatibility: CompatibilityStatus,
    /// `None` for a record this build refuses as another profile's.
    pub credential: Option<NativeAuthStatus>,
}

impl OfflineStatus {
    /// Whether the slot holds a login: anything but signed out or revoked.
    #[must_use]
    pub const fn signed_in(self) -> bool {
        !matches!(
            self.credential,
            Some(NativeAuthStatus::SignedOut | NativeAuthStatus::Revoked)
        )
    }
}

/// What a logout finds stored.
enum Stored {
    Absent,
    Usable(CompatibilityStatus),
    Unusable,
}

/// The subscription logins and API keys this gateway holds.
pub struct NativeAccounts {
    executor: ApplicationExecutor,
    subscriptions: NativeSubscriptions,
    login: Option<(AccountRef, NativeSubscriptions)>,
    home: AccountHome,
    before_refresh: Option<Box<dyn FnMut() + Send>>,
}

impl NativeAccounts {
    /// The logins under `state_root` and the keys in `home`.
    ///
    /// # Errors
    /// The state root is unsafe or the executor cannot start.
    pub fn open(state_root: std::path::PathBuf, home: AccountHome) -> Result<Self, String> {
        let paths = SubscriptionPaths::from_xdg_state_home(state_root)
            .map_err(|error| format!("subscription store: {error}"))?;
        let executor = ApplicationExecutor::new()
            .map_err(|_| "application executor construction failed".to_owned())?;
        Ok(Self {
            executor,
            subscriptions: NativeSubscriptions::new(paths),
            login: None,
            home,
            before_refresh: None,
        })
    }

    /// Runs `hook` before each credential refresh.
    #[must_use]
    pub fn with_before_refresh(mut self, hook: Option<Box<dyn FnMut() + Send>>) -> Self {
        self.before_refresh = hook;
        self
    }

    pub(crate) const fn executor(&self) -> &ApplicationExecutor {
        &self.executor
    }

    pub(crate) const fn home(&self) -> &AccountHome {
        &self.home
    }

    fn block_on<F: Future>(&self, future: F) -> Result<F::Output, AccountError> {
        self.executor
            .block_on(future)
            .map_err(|_| AccountError::Execution)
    }

    fn selected(
        &self,
        account: &AccountRef,
    ) -> Result<(NativeProvider, NativeSubscriptions), AccountError> {
        let provider = native_provider(account)?;
        if let Some((selected, subscriptions)) = &self.login
            && selected == account
        {
            return Ok((provider, subscriptions.clone()));
        }
        let subscriptions = match account.name() {
            Some(name) => self
                .subscriptions
                .for_named_account(provider, name.as_str())
                .map_err(AccountError::Subscription)?,
            None => self.subscriptions.clone(),
        };
        Ok((provider, subscriptions))
    }

    /// Runs one store call for `account`.
    fn call<T, F>(
        &self,
        account: &AccountRef,
        call: impl FnOnce(NativeSubscriptions, NativeProvider) -> F,
    ) -> Result<T, AccountError>
    where
        F: Future<Output = Result<T, NativeSubscriptionError>>,
    {
        let (provider, subscriptions) = self.selected(account)?;
        self.block_on(call(subscriptions, provider))?
            .map_err(AccountError::Subscription)
    }

    /// Every default account and every named account the store or the
    /// home's API-key shelves hold.
    ///
    /// # Errors
    /// The store or a shelf cannot be listed.
    pub fn accounts(&self) -> Result<Vec<AccountRef>, AccountError> {
        let mut accounts = Vec::new();
        for vertical in ROSTER {
            if vertical.require().is_err() {
                continue;
            }
            accounts.push(AccountRef::default_for(vertical));
            let names = match subscription_provider(vertical) {
                Some(provider) => self
                    .block_on(self.subscriptions.named_accounts(provider))?
                    .map_err(AccountError::Subscription)?,
                None => plakd_accounts::secrets::list_shelf_secrets(
                    &self.home,
                    SecretShelf::Api(vertical),
                )
                .map_err(AccountError::KeyStore)?,
            };
            for name in names {
                if let Ok(account) = format!("{}/{name}", vertical.as_str()).parse() {
                    accounts.push(account);
                }
            }
        }
        Ok(accounts)
    }

    /// The stored login's state without touching the provider.
    ///
    /// # Errors
    /// The store cannot be read, or a named account does not exist.
    pub fn offline_status(&self, account: &AccountRef) -> Result<OfflineStatus, AccountError> {
        let (provider, subscriptions) = self.selected(account)?;
        self.block_on(async move {
            if account.is_named() && !subscriptions.account_exists(provider).await? {
                return Err(NativeSubscriptionError::CredentialUnavailable);
            }
            match subscriptions.status(provider).await {
                Ok(status) => Ok(OfflineStatus {
                    compatibility: status.compatibility(),
                    credential: Some(status.credential()),
                }),
                Err(NativeSubscriptionError::CredentialProfileChanged) => {
                    let compatibility = match subscriptions.compatibility_status(provider).await {
                        Ok(compatibility) => compatibility,
                        Err(NativeSubscriptionError::InvalidReceipt) => {
                            CompatibilityStatus::Required
                        }
                        Err(error) => return Err(error),
                    };
                    Ok(OfflineStatus {
                        compatibility,
                        credential: None,
                    })
                }
                Err(error) => Err(error),
            }
        })?
        .map_err(AccountError::Subscription)
    }

    fn stored(&self, account: &AccountRef) -> Result<Stored, AccountError> {
        let status = match self.offline_status(account) {
            Ok(status) => status,
            Err(AccountError::Subscription(
                NativeSubscriptionError::CredentialProfileChanged
                | NativeSubscriptionError::CredentialWrittenByNewerBuild,
            )) => return Ok(Stored::Unusable),
            Err(error) => return Err(error),
        };
        let inactive = status.compatibility == CompatibilityStatus::Inactive;
        Ok(match status.credential {
            Some(NativeAuthStatus::SignedOut | NativeAuthStatus::Revoked) => Stored::Absent,
            Some(
                NativeAuthStatus::Ready
                | NativeAuthStatus::Refreshing
                | NativeAuthStatus::RefreshRequired,
            ) if !inactive => Stored::Usable(status.compatibility),
            _ => Stored::Unusable,
        })
    }

    /// Whether the access token has expired.
    ///
    /// # Errors
    /// The store cannot be read.
    pub fn access_token_expired(&self, account: &AccountRef) -> Result<bool, AccountError> {
        self.call(account, |subscriptions, provider| async move {
            subscriptions.access_token_expired(provider).await
        })
    }

    /// Refreshes the credential now.
    ///
    /// # Errors
    /// The refresh failed or its outcome is unknown.
    pub fn refresh_now(&mut self, account: &AccountRef) -> Result<NativeAuthStatus, AccountError> {
        if let Some(hook) = self.before_refresh.as_mut() {
            hook();
        }
        self.call(account, |subscriptions, provider| async move {
            subscriptions
                .refresh_now(provider)
                .await
                .map(plakous::subscriptions::ForcedRefresh::status)
        })
    }

    /// The provider's allowance read for the login.
    ///
    /// # Errors
    /// The account is not a subscription login, or the executor failed.
    pub fn subscription_usage(
        &self,
        account: &AccountRef,
    ) -> Result<SubscriptionUsageRead, AccountError> {
        let (provider, subscriptions) = self.selected(account)?;
        self.block_on(async move { subscriptions.subscription_usage(provider).await })
    }

    /// Removes a named, signed-out account: its key file for an API-key
    /// account, its store slot for a subscription.
    ///
    /// # Errors
    /// The account is a default account, still signed in, or the store
    /// refused.
    pub fn remove(&self, account: &AccountRef) -> Result<(), RemoveError> {
        if !account.is_named() {
            return Err(RemoveError::DefaultAccount);
        }
        if account.vertical().is_api() {
            return plakd_accounts::secrets::clear_api_key(&self.home, account.as_str())
                .map(|_| ())
                .map_err(|error| RemoveError::Account(AccountError::KeyStore(error.to_string())));
        }
        self.call(account, |subscriptions, provider| async move {
            subscriptions.remove_signed_out_account(provider).await
        })
        .map_err(|error| match error {
            AccountError::Subscription(NativeSubscriptionError::AccountSignedIn) => {
                RemoveError::SignedIn
            }
            error => RemoveError::Account(error),
        })
    }

    /// Prepares a login after the caller's exact consent: selects (creating
    /// when named) the slot, checks the profile and replaces a newer build's
    /// record only when asked. End the attempt with [`Self::end_login_attempt`].
    ///
    /// # Errors
    /// A consent is missing or the store refused.
    pub fn prepare_login(
        &mut self,
        account: &AccountRef,
        notice_revision: &str,
        replace_newer: bool,
    ) -> Result<(), LoginPrepError> {
        let provider = native_provider(account)?;
        let notice = NativeSubscriptions::notice(provider).map_err(AccountError::Subscription)?;
        if notice.notice_revision() != notice_revision {
            return Err(LoginPrepError::NoticeMismatch);
        }
        let selected = self.call(account, |subscriptions, provider| async move {
            subscriptions.create_account_for_login(provider).await
        })?;
        self.login = Some((account.clone(), selected));
        let status = self.offline_status(account)?;
        if !matches!(
            status.compatibility,
            CompatibilityStatus::Required | CompatibilityStatus::Current
        ) {
            return Err(LoginPrepError::Inactive);
        }
        if status.credential == Some(NativeAuthStatus::WrittenByNewerBuild) {
            if !replace_newer {
                return Err(LoginPrepError::NewerBuild);
            }
            self.call(account, |subscriptions, provider| async move {
                subscriptions.replace_newer_build_state(provider).await
            })?;
        }
        let revision = notice_revision.to_owned();
        self.call(account, |subscriptions, provider| async move {
            subscriptions.acknowledge_exact(provider, &revision).await
        })?;
        Ok(())
    }

    /// Starts the provider login prepared for `account`.
    ///
    /// # Errors
    /// The provider or store refused.
    pub fn begin_login(
        &self,
        account: &AccountRef,
        mode: NativeLoginMode,
    ) -> Result<PendingNativeLogin, AccountError> {
        self.call(account, |subscriptions, provider| async move {
            subscriptions.begin_login(provider, mode).await
        })
    }

    /// Forgets the slot a login prepared.
    pub fn end_login_attempt(&mut self, account: &AccountRef) {
        if self
            .login
            .as_ref()
            .is_some_and(|(selected, _)| selected == account)
        {
            self.login = None;
        }
    }

    /// Completes a pasted login.
    ///
    /// # Errors
    /// The provider or store refused, or the executor failed.
    pub fn finish_pasted(
        &self,
        pending: PendingNativeLogin,
        pasted: &str,
    ) -> Result<NativeAuthStatus, AccountError> {
        self.block_on(pending.complete_remote(pasted))?
            .map_err(AccountError::Subscription)
    }

    /// Logs out: revokes at the provider unless `local_only` or the stored
    /// record cannot be revoked, then retires it locally. Returns whether the
    /// remote grant may remain, `None` when nothing was stored.
    ///
    /// # Errors
    /// Nothing changed, or the outcome is unknown.
    pub fn logout(
        &self,
        account: &AccountRef,
        local_only: bool,
    ) -> Result<Option<bool>, LogoutError> {
        let stored = self.stored(account).map_err(LogoutError::Refused)?;
        match stored {
            Stored::Absent => {
                self.retire(account)?;
                Ok(None)
            }
            Stored::Unusable | Stored::Usable(_) if local_only => {
                self.retire(account)?;
                Ok(Some(true))
            }
            Stored::Unusable => {
                self.retire(account)?;
                Ok(Some(true))
            }
            Stored::Usable(CompatibilityStatus::Current) => {
                match self.call(account, |subscriptions, provider| async move {
                    subscriptions.revoke(provider).await
                }) {
                    Ok(NativeAuthStatus::Revoked | NativeAuthStatus::SignedOut) => Ok(Some(false)),
                    Ok(_) => Err(LogoutError::OutcomeUnknown),
                    Err(AccountError::Subscription(
                        NativeSubscriptionError::CredentialProfileChanged
                        | NativeSubscriptionError::CredentialWrittenByNewerBuild,
                    )) => {
                        self.retire(account)?;
                        Ok(Some(true))
                    }
                    Err(error) => Err(effect(error)),
                }
            }
            Stored::Usable(_) => Err(LogoutError::Refused(AccountError::Subscription(
                NativeSubscriptionError::AcceptanceRequired,
            ))),
        }
    }

    fn retire(&self, account: &AccountRef) -> Result<(), LogoutError> {
        let status = self
            .call(account, |subscriptions, provider| async move {
                subscriptions.logout_local(provider).await
            })
            .map_err(effect)?;
        if matches!(
            status,
            NativeAuthStatus::Revoked | NativeAuthStatus::SignedOut
        ) {
            Ok(())
        } else {
            Err(LogoutError::OutcomeUnknown)
        }
    }
}

/// Why an account was not removed.
#[derive(Debug, Eq, PartialEq)]
pub enum RemoveError {
    /// A default account is never removed.
    DefaultAccount,
    /// The account still holds a login.
    SignedIn,
    /// The store refused.
    Account(AccountError),
}

/// An effectful call's failure: a refusal the store made before any change,
/// or an unknown outcome.
fn effect(error: AccountError) -> LogoutError {
    match error {
        AccountError::NotSubscription
        | AccountError::Subscription(
            NativeSubscriptionError::AccountBusy
            | NativeSubscriptionError::AccountSignedIn
            | NativeSubscriptionError::CredentialUnavailable,
        ) => LogoutError::Refused(error),
        _ => LogoutError::OutcomeUnknown,
    }
}

const fn subscription_provider(vertical: Vertical) -> Option<NativeProvider> {
    match vertical {
        Vertical::Claude => Some(NativeProvider::Claude),
        Vertical::Codex => Some(NativeProvider::Codex),
        Vertical::Grok => Some(NativeProvider::Xai),
        _ => None,
    }
}

pub(crate) fn native_provider(account: &AccountRef) -> Result<NativeProvider, AccountError> {
    subscription_provider(account.vertical()).ok_or(AccountError::NotSubscription)
}
