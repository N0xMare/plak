//! The account verbs behind the admin endpoint: the home's subscription
//! logins under the gateway's state root, its API-key files, and the logins
//! in flight. Caller keys, flags and drain never come through here. The
//! account worker owns the attempt book. Its executor runs provider waits
//! independently so local reads can proceed during a login or usage probe.

use std::future::Future;
use std::time::{Duration, Instant};

use plakd_accounts::home::AccountHome;
use plakd_accounts::secrets::ApiKeyWriteError;
use plakd_accounts::{AccountRef, ServiceKey, Vertical};
use plakous::application::ApplicationExecutor;
use plakous::gateway::protocol::admin::{
    AccountStatusRow, AdminRefusal, AdminRequest, AdminResponse, LoginMethod, LoginPhase, LoginRow,
    LogoutMode,
};
use plakous::gateway::protocol::facts::{
    AccountFacts, Consent, CredentialFacts, CredentialStatus, KeyFacts, KeySource, ProfileFacts,
    RefreshMode, RefreshRequest, WireIdentity,
};
use plakous::gateway::protocol::refusal::GatewayRefusal;
use plakous::gateway::protocol::scope::{Capability, ScopeSet};
use plakous::gateway::protocol::{BoundedText, GatewayAccount, SecretText, UuidText};
use plakous::subscriptions::{
    CompatibilityStatus, NativeAuthStatus, NativeLoginCompletion, NativeLoginMode, NativeProvider,
    NativeSubscriptionError, NativeSubscriptions, PendingNativeLogin,
};
use tokio::sync::oneshot;

use crate::audit::Audit;
use crate::auth::Principal;
use crate::login_log::LoginLog;
use crate::server_config::ServerConfig;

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

const MAX_PENDING_LOGINS: usize = 3;
pub(crate) const LOGIN_LIFETIME: Duration = Duration::from_secs(15 * 60);
/// A paste login takes no code after this, so it ends with it.
const PASTE_LIFETIME: Duration = Duration::from_secs(10 * 60);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const PROVIDER_WAIT: Duration = Duration::from_secs(20);

pub(crate) enum AccountReply {
    Ready(AdminResponse),
    Pending(std::sync::mpsc::Receiver<AdminResponse>, AdminRefusal),
}

impl AccountReply {
    pub(crate) fn wait(self) -> AdminResponse {
        self.wait_for(PROVIDER_WAIT)
    }

    fn wait_for(self, timeout: Duration) -> AdminResponse {
        match self {
            Self::Ready(response) => response,
            Self::Pending(result, failure) => result
                .recv_timeout(timeout)
                .unwrap_or_else(|_| refused(failure)),
        }
    }
}

/// Why a store call failed.
#[derive(Debug)]
enum AccountError {
    /// The account is not a subscription login.
    NotSubscription,
    /// The executor could not run the call; its effect is unknown.
    Execution,
    /// The store's answer.
    Subscription(NativeSubscriptionError),
    /// The home's API-key shelves could not be listed.
    KeyStore,
}

/// One offline read of a stored subscription login.
#[derive(Clone, Copy)]
struct OfflineStatus {
    compatibility: CompatibilityStatus,
    /// `None` for a record this build refuses as another profile's.
    credential: Option<NativeAuthStatus>,
}

/// What login and logout find stored.
enum Stored {
    Absent,
    Usable(CompatibilityStatus),
    Unusable,
}

impl OfflineStatus {
    fn stored(self) -> Stored {
        match self.credential {
            Some(NativeAuthStatus::SignedOut | NativeAuthStatus::Revoked) => Stored::Absent,
            Some(
                NativeAuthStatus::Ready
                | NativeAuthStatus::Refreshing
                | NativeAuthStatus::RefreshRequired,
            ) if self.compatibility != CompatibilityStatus::Inactive => {
                Stored::Usable(self.compatibility)
            }
            _ => Stored::Unusable,
        }
    }
}

/// One login in flight, bound to the caller and account that started it.
struct Attempt {
    id: UuidText,
    owner: Principal,
    account: GatewayAccount,
    started: Instant,
    last_poll: Option<Instant>,
    method: LoginMethod,
    pending: Option<PendingNativeLogin>,
    device: Option<DeviceLogin>,
    retired: bool,
    completing: Option<std::sync::Weak<()>>,
}

impl Attempt {
    /// The provider task, not the waiting caller, releases this reservation.
    fn reserve_completion(&mut self) -> std::sync::Arc<()> {
        let reservation = std::sync::Arc::new(());
        self.completing = Some(std::sync::Arc::downgrade(&reservation));
        reservation
    }

    fn phase(&self) -> LoginPhase {
        let publishing = |device: &DeviceLogin| device.effects.publication_started();
        if self.completing.is_some() || self.device.as_ref().is_some_and(publishing) {
            LoginPhase::Exchanging
        } else {
            LoginPhase::AwaitingInput
        }
    }

    const fn lifetime(&self) -> Duration {
        match self.method {
            LoginMethod::Paste => PASTE_LIFETIME,
            LoginMethod::DeviceCode => LOGIN_LIFETIME,
        }
    }

    /// Notes `response` as its end, unless its task did.
    fn end(&self, log: &LoginLog, response: &AdminResponse) {
        log.settle(&self.id, &self.owner, &self.account, response);
    }
}

#[derive(Debug)]
struct DeviceOutcome {
    result: Result<NativeAuthStatus, NativeSubscriptionError>,
    retired: bool,
    effects: bool,
    recovery_restored: bool,
}

enum DeviceEffects {
    Native(plakous::subscriptions::NativeLoginEffects),
    #[cfg(test)]
    Publishing(std::sync::Arc<std::sync::atomic::AtomicBool>),
}

impl DeviceEffects {
    fn publication_started(&self) -> bool {
        match self {
            Self::Native(effects) => effects.publication_started(),
            #[cfg(test)]
            Self::Publishing(flag) => flag.load(std::sync::atomic::Ordering::Acquire),
        }
    }

    fn try_cancel_before_publication(&self) -> bool {
        match self {
            Self::Native(effects) => effects.try_cancel_before_publication(),
            #[cfg(test)]
            Self::Publishing(flag) => !flag.load(std::sync::atomic::Ordering::Acquire),
        }
    }
}

struct DeviceLogin {
    result: oneshot::Receiver<DeviceOutcome>,
    effects: DeviceEffects,
    running: std::sync::Weak<()>,
    task: tokio::task::AbortHandle,
}

impl Drop for DeviceLogin {
    fn drop(&mut self) {
        // Only abort before publication starts; once local publication is
        // underway, let the task settle its recovery marker cleanly.
        if self.effects.try_cancel_before_publication() {
            self.task.abort();
        }
    }
}

impl DeviceLogin {
    fn outcome(&mut self, attempt: &UuidText) -> Option<AdminResponse> {
        Some(match self.result.try_recv() {
            Ok(done) => completed(
                attempt.clone(),
                done.result,
                done.retired,
                done.effects,
                done.recovery_restored,
            ),
            Err(oneshot::error::TryRecvError::Closed) => refused(AdminRefusal::OutcomeUnknown {}),
            Err(oneshot::error::TryRecvError::Empty) => return None,
        })
    }
}

/// The logins in flight, at most [`MAX_PENDING_LOGINS`] and one per account,
/// each for its [`Attempt::lifetime`] or until an admitted completion settles.
struct AttemptBook {
    entries: Vec<Attempt>,
    log: std::sync::Arc<LoginLog>,
}

impl AttemptBook {
    const fn new(log: std::sync::Arc<LoginLog>) -> Self {
        Self {
            entries: Vec::new(),
            log,
        }
    }

    fn expire(&mut self) {
        let log = &self.log;
        self.entries.retain(|attempt| {
            if let Some(work) = &attempt.completing {
                if work.strong_count() == 0 {
                    attempt.end(log, &refused(AdminRefusal::OutcomeUnknown {}));
                }
                return work.strong_count() != 0;
            }
            if attempt.started.elapsed() < attempt.lifetime() {
                return true;
            }
            if let Some(device) = &attempt.device {
                // Arbitrate expiry atomically against publication entry:
                // if cancellation wins, dropping DeviceLogin aborts the
                // polling task; if publication already won, keep the slot
                // reserved until the publishing task settles.
                if !device.effects.try_cancel_before_publication() {
                    return device.running.strong_count() != 0;
                }
            }
            attempt.end(log, &progress(attempt.id.clone(), LoginPhase::Expired));
            false
        });
    }

    /// Cancels every attempt `keep` refuses that has not reached the store.
    fn retain(&mut self, keep: impl Fn(&Principal, &GatewayAccount) -> bool) {
        let log = &self.log;
        self.entries.retain(|attempt| {
            if keep(&attempt.owner, &attempt.account) || attempt.completing.is_some() {
                return true;
            }
            let device = attempt.device.as_ref();
            if device.is_some_and(|device| !device.effects.try_cancel_before_publication()) {
                return true;
            }
            attempt.end(log, &progress(attempt.id.clone(), LoginPhase::Cancelled));
            false
        });
    }

    /// `owner`'s logins that go on, then those that ended unseen.
    fn report(&mut self, owner: &Principal, seen: &[UuidText]) -> Vec<LoginRow> {
        self.expire();
        // One nobody polled is over all the same, and its account free again.
        let log = &self.log;
        self.entries.retain(|attempt| {
            let over = |device: &DeviceLogin| device.running.strong_count() == 0;
            if attempt.owner != *owner || !attempt.device.as_ref().is_some_and(over) {
                return true;
            }
            attempt.end(log, &refused(AdminRefusal::OutcomeUnknown {}));
            false
        });
        let pending = self
            .entries
            .iter()
            .filter(|attempt| attempt.owner == *owner);
        let mut logins: Vec<_> = pending
            .map(|attempt| LoginRow {
                attempt: attempt.id.clone(),
                account: attempt.account.clone(),
                phase: attempt.phase(),
            })
            .collect();
        logins.extend(self.log.report(owner, seen));
        logins
    }

    fn check_start(&mut self, account: &GatewayAccount) -> Result<(), AdminRefusal> {
        self.expire();
        if self.entries.len() >= MAX_PENDING_LOGINS
            || self
                .entries
                .iter()
                .any(|attempt| &attempt.account == account)
        {
            return Err(AdminRefusal::AttemptLimit {});
        }
        Ok(())
    }

    #[expect(clippy::too_many_arguments, reason = "one call builds the attempt")]
    fn begin(
        &mut self,
        id: UuidText,
        owner: Principal,
        account: GatewayAccount,
        method: LoginMethod,
        pending: Option<PendingNativeLogin>,
        device: Option<DeviceLogin>,
        retired: bool,
    ) -> Result<UuidText, AdminRefusal> {
        self.check_start(&account)?;
        self.entries.push(Attempt {
            id: id.clone(),
            owner,
            account,
            started: Instant::now(),
            last_poll: None,
            method,
            pending,
            device,
            retired,
            completing: None,
        });
        Ok(id)
    }

    fn info(&mut self, id: &UuidText) -> Option<(Principal, GatewayAccount)> {
        self.expire();
        self.entries
            .iter()
            .find(|attempt| attempt.id == *id)
            .map(|attempt| (attempt.owner.clone(), attempt.account.clone()))
            .or_else(|| self.log.info(id))
    }

    fn get_mut_for(
        &mut self,
        owner: &Principal,
        id: &UuidText,
    ) -> Result<&mut Attempt, AdminRefusal> {
        self.expire();
        self.entries
            .iter_mut()
            .find(|attempt| attempt.id == *id && attempt.owner == *owner)
            .ok_or(AdminRefusal::AttemptUnknown {})
    }

    fn take_for(&mut self, owner: &Principal, id: &UuidText) -> Result<Attempt, AdminRefusal> {
        self.expire();
        let index = self
            .entries
            .iter()
            .position(|attempt| {
                attempt.id == *id && attempt.owner == *owner && attempt.completing.is_none()
            })
            .ok_or(AdminRefusal::AttemptUnknown {})?;
        Ok(self.entries.remove(index))
    }

    fn poll_allowed_for(&mut self, owner: &Principal, id: &UuidText) -> Result<(), AdminRefusal> {
        let attempt = self.get_mut_for(owner, id)?;
        if attempt
            .last_poll
            .is_some_and(|last| last.elapsed() < POLL_INTERVAL)
        {
            return Err(AdminRefusal::AttemptLimit {});
        }
        attempt.last_poll = Some(Instant::now());
        Ok(())
    }
}

/// The subscription logins, API keys and logins in flight this gateway holds.
pub(crate) struct GatewayAccounts {
    executor: ApplicationExecutor,
    subscriptions: NativeSubscriptions,
    /// The slot a login being prepared selected.
    login: Option<(AccountRef, NativeSubscriptions)>,
    home: AccountHome,
    attempts: AttemptBook,
    log: std::sync::Arc<LoginLog>,
    instance: UuidText,
    /// Whether `gateway.toml` names a compatible Chat endpoint.
    openai_compat: bool,
    /// The MCP bearer accounts `gateway.toml` configures.
    mcp: Vec<String>,
}

impl GatewayAccounts {
    /// The logins under `config`'s state root and the keys in `home`, with
    /// the compatible endpoint and MCP accounts `config` names.
    ///
    /// # Errors
    /// The state root is unsafe or the executor cannot start.
    pub(crate) fn open(
        config: &ServerConfig,
        home: AccountHome,
        instance: UuidText,
        audit: std::sync::Arc<Audit>,
    ) -> Result<Self, String> {
        let paths = crate::custody::subscription_paths(config.state_root.clone())
            .map_err(|error| format!("subscription store: {error}"))?;
        let executor = ApplicationExecutor::new()
            .map_err(|_| "application executor construction failed".to_owned())?;
        let log = std::sync::Arc::new(LoginLog::new(audit, instance.clone()));
        Ok(Self {
            executor,
            subscriptions: NativeSubscriptions::new(paths),
            login: None,
            home,
            attempts: AttemptBook::new(std::sync::Arc::clone(&log)),
            log,
            instance,
            openai_compat: config.openai_compat.is_some(),
            mcp: config.mcp.keys().cloned().collect(),
        })
    }

    /// Runs one admin account verb. Caller keys, flags and drain are the
    /// gateway's own and refused here.
    pub(crate) fn call(
        &mut self,
        caller: &Principal,
        scopes: Option<&ScopeSet>,
        request: AdminRequest,
    ) -> AccountReply {
        AccountReply::Ready(match request {
            AdminRequest::List {} => self
                .authorized_accounts(caller, scopes)
                .map_or_else(refused, |accounts| AdminResponse::Accounts { accounts }),
            AdminRequest::Status { accounts } => self
                .status(caller, scopes, accounts)
                .map_or_else(refused, |rows| AdminResponse::Status { rows }),
            AdminRequest::KeySet { account, secret } => self.key_set(&account, secret.expose()),
            AdminRequest::KeyClear { account } => self.key_clear(&account),
            AdminRequest::Logout { account, mode } => self.logout(&account, mode),
            AdminRequest::Refresh { account } => self.refresh_account(&account),
            AdminRequest::Remove { account } => self.remove(&account),
            AdminRequest::LoginOffer { account } => self
                .login_offer(caller, scopes, account)
                .unwrap_or_else(refused),
            AdminRequest::LoginReport { seen } => AdminResponse::LoginReport {
                logins: self.attempts.report(caller, &seen),
            },
            AdminRequest::LoginStart {
                account,
                notice_revision,
                replace_newer,
            } => match self.opens_no_slot(caller, scopes, &account) {
                Ok(()) => {
                    self.login_start(caller, account, notice_revision.as_str(), replace_newer)
                }
                Err(refusal) => refused(refusal),
            },
            AdminRequest::LoginComplete { attempt, pasted } => {
                return self.login_complete(caller, &attempt, pasted);
            }
            AdminRequest::LoginPoll { attempt } => self.login_poll(caller, &attempt),
            AdminRequest::LoginCancel { attempt } => self.login_cancel(caller, &attempt),
            AdminRequest::Allowance { account } => return self.allowance(account),
            AdminRequest::Disable { .. }
            | AdminRequest::Enable { .. }
            | AdminRequest::CallerAdd { .. }
            | AdminRequest::CallerList {}
            | AdminRequest::CallerRotate { .. }
            | AdminRequest::CallerLogin { .. }
            | AdminRequest::CallerRemove { .. }
            | AdminRequest::Drain {} => refused(AdminRefusal::Unavailable {}),
        })
    }

    fn provider_call(
        &self,
        failure: AdminRefusal,
        work: impl Future<Output = AdminResponse> + Send + 'static,
    ) -> AccountReply {
        let (reply, result) = std::sync::mpsc::sync_channel(1);
        if self
            .block_on(async move {
                tokio::spawn(async move {
                    // The caller's wait may end while a login is publishing locally.
                    let _ = reply.send(work.await);
                });
            })
            .is_err()
        {
            return AccountReply::Ready(refused(failure));
        }
        AccountReply::Pending(result, failure)
    }

    /// Who started login `attempt`, and for which account.
    pub(crate) fn attempt_info(
        &mut self,
        attempt: &UuidText,
    ) -> Option<(Principal, GatewayAccount)> {
        self.attempts.info(attempt)
    }

    pub(crate) fn facts(
        &mut self,
        accounts: &[GatewayAccount],
    ) -> Result<Vec<AccountFacts>, GatewayRefusal> {
        accounts
            .iter()
            .map(|account| self.facts_for(account))
            .collect()
    }

    pub(crate) fn refresh(
        &mut self,
        request: &RefreshRequest,
    ) -> Result<AccountFacts, GatewayRefusal> {
        let account =
            account_ref(&request.account).map_err(|_| GatewayRefusal::AccountUnknown {})?;
        let due = match &request.mode {
            RefreshMode::IfDue { .. } => self.access_token_expired(&account).unwrap_or(true),
            RefreshMode::AfterRejection { .. } => true,
        };
        if due {
            self.refresh_now(&account)
                .map_err(|_| GatewayRefusal::Internal {})?;
        }
        self.facts_for(&request.account)
    }

    fn facts_for(&mut self, account: &GatewayAccount) -> Result<AccountFacts, GatewayRefusal> {
        let parsed = if is_service_key(account) {
            None
        } else {
            Some(account_ref(account).map_err(|_| GatewayRefusal::AccountUnknown {})?)
        };
        // An API-key account has no login state: it is ready exactly when a
        // key resolves.
        let mut profile = None;
        let (status, key) =
            if let Some(parsed) = parsed.filter(|parsed| !parsed.vertical().is_api()) {
                let status = self
                    .offline_status(&parsed)
                    .map_err(|_| GatewayRefusal::Internal {})?;
                profile = Some(profile_facts(&parsed, status.compatibility)?);
                (credential_status(status.credential), None)
            } else {
                let key = key_facts(account.as_str(), &self.home)?;
                let compat = account.as_str() == crate::custody::OPENAI_COMPAT;
                let status = match key.source {
                    // A compatible endpoint is the operator's own: it is
                    // usable only once configured, and its key is optional.
                    _ if compat && !self.openai_compat => CredentialStatus::SignedOut,
                    KeySource::Missing if compat => CredentialStatus::Ready,
                    KeySource::Environment | KeySource::File => CredentialStatus::Ready,
                    KeySource::Missing => CredentialStatus::SignedOut,
                };
                (status, Some(key))
            };
        Ok(AccountFacts {
            account: account.clone(),
            instance: self.instance.clone(),
            observed_at_unix_ms: crate::callers::now_ms(),
            credential: CredentialFacts {
                status,
                generation: None,
                access_expires_at_unix_ms: None,
                selection_epoch_digest: None,
            },
            identity: None,
            wire_identity: WireIdentity::default(),
            profile,
            key,
        })
    }

    /// The model routes' accounts, then each service key's one account.
    fn accounts(&self) -> Result<Vec<GatewayAccount>, AdminRefusal> {
        self.model_accounts()
            .map_err(|_| AdminRefusal::Unavailable {})?
            .into_iter()
            .map(|account| account.to_string())
            .chain(
                self.openai_compat
                    .then(|| crate::custody::OPENAI_COMPAT.to_owned()),
            )
            .chain(ServiceKey::ALL.map(|key| key.as_str().to_owned()))
            .chain(self.mcp.iter().cloned())
            .map(|account| GatewayAccount::new(account).map_err(|_| AdminRefusal::Unavailable {}))
            .collect()
    }

    /// Every default account and every named account the store or the
    /// home's API-key shelves hold.
    fn model_accounts(&self) -> Result<Vec<AccountRef>, AccountError> {
        let mut accounts = Vec::new();
        for vertical in ROSTER {
            if !plakous::gateway::ROUTES
                .iter()
                .any(|route| route.account_kind == vertical.as_str())
            {
                continue;
            }
            accounts.push(AccountRef::default_for(vertical));
            let names = match subscription_provider(vertical) {
                Some(provider) => self
                    .block_on(self.subscriptions.named_accounts(provider))?
                    .map_err(AccountError::Subscription)?,
                None => plakd_accounts::secrets::list_shelf_secrets(&self.home, vertical)
                    .map_err(|_| AccountError::KeyStore)?,
            };
            for name in names {
                if let Ok(account) = format!("{}/{name}", vertical.as_str()).parse() {
                    accounts.push(account);
                }
            }
        }
        Ok(accounts)
    }

    fn authorized_accounts(
        &self,
        caller: &Principal,
        scopes: Option<&ScopeSet>,
    ) -> Result<Vec<GatewayAccount>, AdminRefusal> {
        let all = self.accounts()?;
        if caller.is_local_admin() {
            return Ok(all);
        }
        let Some(scopes) = scopes else {
            return Ok(Vec::new());
        };
        Ok(all
            .into_iter()
            .filter(|account| scopes.allows(Capability::Relay, account))
            .collect())
    }

    fn status(
        &mut self,
        caller: &Principal,
        scopes: Option<&ScopeSet>,
        accounts: Vec<GatewayAccount>,
    ) -> Result<Vec<AccountStatusRow>, AdminRefusal> {
        let selected = if accounts.is_empty() {
            self.authorized_accounts(caller, scopes)?
        } else {
            accounts
        };
        self.facts(&selected)
            .map_err(|refusal| match refusal {
                GatewayRefusal::AccountUnknown {} => AdminRefusal::WrongAccountClass {},
                _ => AdminRefusal::Unavailable {},
            })
            .map(|facts| {
                facts
                    .into_iter()
                    .map(|facts| AccountStatusRow {
                        facts,
                        last_refresh: None,
                    })
                    .collect()
            })
    }

    fn key_set(&self, account: &GatewayAccount, secret: &str) -> AdminResponse {
        if let Err(refusal) = key_account(account) {
            return refused(refusal);
        }
        let result = plakd_accounts::secrets::set_api_key(
            &self.home,
            account.as_str(),
            zeroize::Zeroizing::new(secret.to_owned()),
        );
        #[cfg(test)]
        let result = result.and_then(tests::after_publication);
        match result {
            Ok(()) => changed(account.clone(), None),
            Err(error) => refused(key_refusal(error, AdminRefusal::ProviderRejected {})),
        }
    }

    fn key_clear(&self, account: &GatewayAccount) -> AdminResponse {
        if let Err(refusal) = key_account(account) {
            return refused(refusal);
        }
        let result = plakd_accounts::secrets::clear_api_key(&self.home, account.as_str());
        #[cfg(test)]
        let result = result.and_then(tests::after_publication);
        match result {
            Ok(_) => changed(account.clone(), None),
            Err(error) => refused(key_refusal(error, AdminRefusal::Unavailable {})),
        }
    }

    /// Logs out: revokes at the provider unless local only or the stored
    /// record cannot be revoked, then retires it locally. Answers whether
    /// the remote grant may remain, `None` when nothing was stored.
    fn logout(&self, account: &GatewayAccount, mode: LogoutMode) -> AdminResponse {
        let parsed = match account_ref(account) {
            Ok(parsed) if !parsed.vertical().is_api() => parsed,
            _ => return refused(AdminRefusal::WrongAccountClass {}),
        };
        self.logout_login(&parsed, mode == LogoutMode::Local)
            .map_or_else(refused, |remain| changed(account.clone(), remain))
    }

    fn logout_login(
        &self,
        account: &AccountRef,
        local_only: bool,
    ) -> Result<Option<bool>, AdminRefusal> {
        let stored = self
            .stored(account)
            .map_err(|_| AdminRefusal::Unavailable {})?;
        match stored {
            Stored::Absent => {
                self.retire(account)?;
                Ok(None)
            }
            // A local-only logout never reaches the provider.
            Stored::Usable(CompatibilityStatus::Current) if !local_only => {
                match self.call_store(account, |subscriptions, provider| async move {
                    subscriptions.revoke(provider).await
                }) {
                    Ok(NativeAuthStatus::Revoked | NativeAuthStatus::SignedOut) => Ok(Some(false)),
                    Ok(_) => Err(AdminRefusal::OutcomeUnknown {}),
                    Err(AccountError::Subscription(
                        NativeSubscriptionError::CredentialProfileChanged
                        | NativeSubscriptionError::CredentialWrittenByNewerBuild,
                    )) => {
                        self.retire(account)?;
                        Ok(Some(true))
                    }
                    Err(error) => Err(effect(&error)),
                }
            }
            Stored::Usable(_) if !local_only => Err(AdminRefusal::Unavailable {}),
            Stored::Unusable | Stored::Usable(_) => {
                self.retire(account)?;
                Ok(Some(true))
            }
        }
    }

    fn retire(&self, account: &AccountRef) -> Result<(), AdminRefusal> {
        let status = self
            .call_store(account, |subscriptions, provider| async move {
                subscriptions.logout_local(provider).await
            })
            .map_err(|error| effect(&error))?;
        if matches!(
            status,
            NativeAuthStatus::Revoked | NativeAuthStatus::SignedOut
        ) {
            Ok(())
        } else {
            Err(AdminRefusal::OutcomeUnknown {})
        }
    }

    fn refresh_account(&mut self, account: &GatewayAccount) -> AdminResponse {
        let Ok(parsed) = account_ref(account) else {
            return refused(AdminRefusal::WrongAccountClass {});
        };
        if self.refresh_now(&parsed).is_err() {
            return refused(AdminRefusal::Unavailable {});
        }
        match self.facts_for(account) {
            Ok(facts) => AdminResponse::Refreshed {
                facts: Box::new(facts),
            },
            Err(_) => refused(AdminRefusal::Unavailable {}),
        }
    }

    /// Removes a named, signed-out account: its key file for an API-key
    /// account, its store slot for a subscription. A default account is never
    /// removed.
    fn remove(&self, account: &GatewayAccount) -> AdminResponse {
        if is_service_key(account) {
            return refused(AdminRefusal::DefaultNotRemovable {});
        }
        let Ok(parsed) = account_ref(account) else {
            return refused(AdminRefusal::WrongAccountClass {});
        };
        if !parsed.is_named() {
            return refused(AdminRefusal::DefaultNotRemovable {});
        }
        if parsed.vertical().is_api() {
            return self.key_clear(account);
        }
        let removed = self
            .call_store(&parsed, |subscriptions, provider| async move {
                subscriptions.remove_signed_out_account(provider).await
            })
            .map_err(|error| match error {
                AccountError::Subscription(NativeSubscriptionError::AccountSignedIn) => {
                    AdminRefusal::AccountSignedIn {}
                }
                _ => AdminRefusal::Unavailable {},
            });
        removed.map_or_else(refused, |()| changed(account.clone(), None))
    }

    /// Refuses a named account the store does not hold, unless `caller` may
    /// add one: the permission to sign in is not one to add accounts.
    fn opens_no_slot(
        &self,
        caller: &Principal,
        scopes: Option<&ScopeSet>,
        account: &GatewayAccount,
    ) -> Result<(), AdminRefusal> {
        let adds = |scopes: &ScopeSet| scopes.allows(Capability::Admin, account);
        let parsed = account_ref(account)?;
        if caller.is_local_admin() || !parsed.is_named() || scopes.is_some_and(adds) {
            return Ok(());
        }
        let exists = self.call_store(&parsed, |subscriptions, provider| async move {
            subscriptions.account_exists(provider).await
        });
        match exists {
            Ok(true) => Ok(()),
            Ok(false) => Err(AdminRefusal::LocalAdminRequired {}),
            Err(AccountError::NotSubscription) => Err(AdminRefusal::WrongAccountClass {}),
            Err(_) => Err(AdminRefusal::Unavailable {}),
        }
    }

    /// The notice a login of `account` accepts, when `caller` may start one.
    fn login_offer(
        &self,
        caller: &Principal,
        scopes: Option<&ScopeSet>,
        account: GatewayAccount,
    ) -> Result<AdminResponse, AdminRefusal> {
        self.opens_no_slot(caller, scopes, &account)?;
        let parsed = account_ref(&account)?;
        let provider =
            subscription_provider(parsed.vertical()).ok_or(AdminRefusal::WrongAccountClass {})?;
        if !caller.is_local_admin() && matches!(self.stored(&parsed), Ok(Stored::Unusable) | Err(_))
        {
            return Err(AdminRefusal::LocalAdminRequired {});
        }
        let notice =
            NativeSubscriptions::notice(provider).map_err(|_| AdminRefusal::ProviderRejected {})?;
        let text = |text: &str| {
            BoundedText::new(text.to_owned()).map_err(|_| AdminRefusal::Unavailable {})
        };
        Ok(AdminResponse::LoginOffer {
            account,
            profile: text(notice.profile_id())?,
            notice_revision: text(notice.notice_revision())?,
        })
    }

    fn login_start(
        &mut self,
        caller: &Principal,
        account: GatewayAccount,
        notice_revision: &str,
        replace_newer: bool,
    ) -> AdminResponse {
        let Ok(parsed) = account_ref(&account) else {
            return refused(AdminRefusal::WrongAccountClass {});
        };
        if let Err(refusal) = self.attempts.check_start(&account) {
            return refused(refusal);
        }
        let Ok(id) = UuidText::new(uuid::Uuid::new_v4().to_string()) else {
            return refused(AdminRefusal::Unavailable {});
        };
        let pending = self.prepare_login(caller, &parsed, notice_revision, replace_newer);
        // Forget the slot the login prepared.
        self.login = None;
        let (pending, retired_newer) = match pending {
            Ok(pending) => pending,
            Err(refusal) => return refused(refusal),
        };
        let retired = retired_newer || pending.replaced_unusable_record();
        let failure = if retired {
            AdminRefusal::OutcomeUnknown {}
        } else {
            AdminRefusal::Unavailable {}
        };
        let warning = if retired {
            BoundedText::new("Removed an unusable login locally. The old grant may still be active at the provider.").ok()
        } else {
            None
        };
        let instructions = pending.instructions();
        let method = match instructions.completion() {
            NativeLoginCompletion::DeviceCode => LoginMethod::DeviceCode,
            NativeLoginCompletion::AuthorizationCodeOrRedirectUrl => LoginMethod::Paste,
            NativeLoginCompletion::Automatic => {
                return refused(if retired {
                    failure
                } else {
                    AdminRefusal::DeviceLoginUnavailable {}
                });
            }
        };
        let Ok(authorize_url) = SecretText::new(zeroize::Zeroizing::new(
            instructions.verification_uri().to_owned(),
        )) else {
            return refused(failure);
        };
        let device_code = instructions.device_code();
        let user_code = device_code.and_then(|code| {
            SecretText::new(zeroize::Zeroizing::new(code.user_code().to_owned())).ok()
        });
        let expires_in = device_code.map_or(PASTE_LIFETIME, |code| code.expires_in());
        let expires_in_ms = u64::try_from(expires_in.as_millis()).unwrap_or(0);
        let (pending, device) = if method == LoginMethod::DeviceCode {
            let (tx, result) = oneshot::channel();
            let effects = pending.effects();
            let task_effects = effects.clone();
            let reservation = std::sync::Arc::new(());
            let running = std::sync::Arc::downgrade(&reservation);
            let log = std::sync::Arc::clone(&self.log);
            let (attempt, owner, signed_in) = (id.clone(), caller.clone(), account.clone());
            let Ok(task) = self.executor.block_on(async move {
                let task = tokio::spawn(async move {
                    let result = pending.complete().await;
                    let response = completed(
                        attempt.clone(),
                        result.clone(),
                        retired,
                        task_effects.may_have_started(),
                        task_effects.recovery_restored(),
                    );
                    log.settle(&attempt, &owner, &signed_in, &response);
                    drop(reservation);
                    let _ = tx.send(DeviceOutcome {
                        result,
                        retired,
                        effects: task_effects.may_have_started(),
                        recovery_restored: task_effects.recovery_restored(),
                    });
                });
                task.abort_handle()
            }) else {
                return refused(failure);
            };
            (
                None,
                Some(DeviceLogin {
                    result,
                    effects: DeviceEffects::Native(effects),
                    running,
                    task,
                }),
            )
        } else {
            (Some(pending), None)
        };
        match self.attempts.begin(
            id,
            caller.clone(),
            account,
            method,
            pending,
            device,
            retired,
        ) {
            Ok(attempt) => AdminResponse::Challenge {
                attempt,
                method,
                authorize_url,
                user_code,
                expires_in_ms,
                warning,
            },
            Err(_) if retired => refused(failure),
            Err(refusal) => refused(refusal),
        }
    }

    /// Prepares a login after the caller's exact consent: selects (creating
    /// when named) the slot, checks the profile and replaces a newer build's
    /// record only when asked.
    fn prepare_login(
        &mut self,
        caller: &Principal,
        account: &AccountRef,
        notice_revision: &str,
        replace_newer: bool,
    ) -> Result<(PendingNativeLogin, bool), AdminRefusal> {
        let rejected = |_| AdminRefusal::ProviderRejected {};
        let provider =
            subscription_provider(account.vertical()).ok_or(AdminRefusal::ProviderRejected {})?;
        let notice =
            NativeSubscriptions::notice(provider).map_err(|_| AdminRefusal::ProviderRejected {})?;
        if notice.notice_revision() != notice_revision {
            return Err(AdminRefusal::NoticeMismatch {});
        }
        let selected = self
            .call_store(account, |subscriptions, provider| async move {
                subscriptions.create_account_for_login(provider).await
            })
            .map_err(rejected)?;
        self.login = Some((account.clone(), selected));
        let status = self.offline_status(account).map_err(|error| {
            if caller.is_local_admin() {
                rejected(error)
            } else {
                AdminRefusal::LocalAdminRequired {}
            }
        })?;
        if !matches!(
            status.compatibility,
            CompatibilityStatus::Required | CompatibilityStatus::Current
        ) {
            return Err(AdminRefusal::Unavailable {});
        }
        // Both explicit replacement and ordinary login can retire a record.
        if !caller.is_local_admin() && matches!(status.stored(), Stored::Unusable) {
            return Err(AdminRefusal::LocalAdminRequired {});
        }
        let retired_newer = if status.credential == Some(NativeAuthStatus::WrittenByNewerBuild) {
            if !replace_newer {
                return Err(AdminRefusal::WrittenByNewerBuild {});
            }
            self.call_store(account, |subscriptions, provider| async move {
                subscriptions.replace_newer_build_state(provider).await
            })
            .map_err(|_| AdminRefusal::OutcomeUnknown {})?
        } else {
            false
        };
        #[cfg(test)]
        if let Some(hook) = tests::AFTER_PREFLIGHT.take() {
            hook();
        }
        self.call_store(account, |subscriptions, provider| async move {
            subscriptions
                .acknowledge_exact(provider, notice_revision)
                .await?;
            tokio::time::timeout(Duration::from_secs(5), async {
                if caller.is_local_admin() {
                    subscriptions
                        .begin_login(provider, NativeLoginMode::Remote)
                        .await
                } else {
                    subscriptions
                        .begin_login_preserving_account(provider, NativeLoginMode::Remote)
                        .await
                }
            })
            .await
            .unwrap_or(Err(NativeSubscriptionError::LoginTokenTransport))
        })
        .map(|pending| (pending, retired_newer))
        .map_err(|error| match error {
            _ if retired_newer => AdminRefusal::OutcomeUnknown {},
            AccountError::Subscription(NativeSubscriptionError::AccountReplacementRefused) => {
                AdminRefusal::LocalAdminRequired {}
            }
            // Local begin can retire a record that became unusable after preflight.
            _ if caller.is_local_admin() => AdminRefusal::OutcomeUnknown {},
            AccountError::Subscription(NativeSubscriptionError::LoginTokenTransport) => {
                AdminRefusal::Unavailable {}
            }
            _ => rejected(error),
        })
    }

    fn login_complete(
        &mut self,
        caller: &Principal,
        attempt: &UuidText,
        pasted: SecretText,
    ) -> AccountReply {
        let reject = |reason| AccountReply::Ready(refused(reason));
        let Ok(found) = self.attempts.get_mut_for(caller, attempt) else {
            return reject(AdminRefusal::AttemptUnknown {});
        };
        if found.method != LoginMethod::Paste {
            return reject(AdminRefusal::PasteInvalid {});
        }
        let Some(pending) = &found.pending else {
            return reject(AdminRefusal::AttemptUnknown {});
        };
        if pending.validate_remote_input(pasted.expose()).is_err() {
            return reject(AdminRefusal::PasteInvalid {});
        }
        let Some(pending) = found.pending.take() else {
            return reject(AdminRefusal::AttemptUnknown {});
        };
        let id = attempt.clone();
        let retired = found.retired;
        let account = found.account.clone();
        let reservation = found.reserve_completion();
        let log = std::sync::Arc::clone(&self.log);
        let owner = caller.clone();
        self.provider_call(AdminRefusal::OutcomeUnknown {}, async move {
            let effects = pending.effects();
            let result = pending.complete_remote(pasted.expose()).await;
            let response = completed(
                id.clone(),
                result,
                retired,
                effects.may_have_started(),
                effects.recovery_restored(),
            );
            log.settle(&id, &owner, &account, &response);
            drop(reservation);
            response
        })
    }

    fn login_poll(&mut self, caller: &Principal, attempt: &UuidText) -> AdminResponse {
        if let Err(refusal) = self.attempts.poll_allowed_for(caller, attempt) {
            let ended = self.log.response(caller, attempt);
            return ended.unwrap_or_else(|| refused(refusal));
        }
        let Ok(found) = self.attempts.get_mut_for(caller, attempt) else {
            return refused(AdminRefusal::AttemptUnknown {});
        };
        if let Some(outcome) = found
            .device
            .as_mut()
            .and_then(|device| device.outcome(attempt))
        {
            let _ = self.attempts.take_for(caller, attempt);
            return outcome;
        }
        progress(found.id.clone(), found.phase())
    }

    fn login_cancel(&mut self, caller: &Principal, attempt: &UuidText) -> AdminResponse {
        let Ok(found) = self.attempts.get_mut_for(caller, attempt) else {
            return refused(AdminRefusal::AttemptUnknown {});
        };
        if found.completing.is_some() {
            return refused(AdminRefusal::AttemptUnknown {});
        }
        if let Some(device) = found.device.as_mut() {
            if let Some(outcome) = device.outcome(attempt) {
                let _ = self.attempts.take_for(caller, attempt);
                return outcome;
            }
            if device.effects.try_cancel_before_publication() {
                device.task.abort();
                return self.cancelled(caller, attempt);
            }
            if let Some(outcome) = device.outcome(attempt) {
                let _ = self.attempts.take_for(caller, attempt);
                return outcome;
            }
            // Publication is already underway: keep the capacity reservation
            // until the publishing task settles.
            found.completing = Some(device.running.clone());
            found.device = None;
            return refused(AdminRefusal::OutcomeUnknown {});
        }
        self.cancelled(caller, attempt)
    }

    fn cancelled(&mut self, caller: &Principal, attempt: &UuidText) -> AdminResponse {
        let Ok(found) = self.attempts.take_for(caller, attempt) else {
            return refused(AdminRefusal::AttemptUnknown {});
        };
        let response = progress(attempt.clone(), LoginPhase::Cancelled);
        found.end(&self.log, &response);
        response
    }

    /// Cancels every login `keep` refuses.
    pub(crate) fn retain_logins(&mut self, keep: impl Fn(&Principal, &GatewayAccount) -> bool) {
        self.attempts.retain(keep);
    }

    fn allowance(&self, account: GatewayAccount) -> AccountReply {
        let parsed = match account_ref(&account) {
            _ if is_service_key(&account) => {
                return AccountReply::Ready(crate::allowance::not_observed(&account));
            }
            Err(refusal) => return AccountReply::Ready(refused(refusal)),
            Ok(parsed) if parsed.vertical().is_api() => {
                return AccountReply::Ready(crate::allowance::not_observed(&account));
            }
            Ok(parsed) => parsed,
        };
        let Ok((provider, subscriptions)) = self.selected(&parsed) else {
            return AccountReply::Ready(refused(AdminRefusal::Unavailable {}));
        };
        self.provider_call(AdminRefusal::Unavailable {}, async move {
            match tokio::time::timeout(PROVIDER_WAIT, subscriptions.subscription_usage(provider))
                .await
            {
                Ok(usage) => crate::allowance::subscription(&account, usage),
                Err(_) => refused(AdminRefusal::Unavailable {}),
            }
        })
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
        let provider =
            subscription_provider(account.vertical()).ok_or(AccountError::NotSubscription)?;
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
    fn call_store<T, F>(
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

    /// The stored login's state without touching the provider.
    fn offline_status(&self, account: &AccountRef) -> Result<OfflineStatus, AccountError> {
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
        Ok(status.stored())
    }

    fn access_token_expired(&self, account: &AccountRef) -> Result<bool, AccountError> {
        self.call_store(account, |subscriptions, provider| async move {
            subscriptions.access_token_expired(provider).await
        })
    }

    fn refresh_now(&mut self, account: &AccountRef) -> Result<NativeAuthStatus, AccountError> {
        self.call_store(account, |subscriptions, provider| async move {
            subscriptions
                .refresh_now(provider)
                .await
                .map(plakous::subscriptions::ForcedRefresh::status)
        })
    }
}

fn account_ref(account: &GatewayAccount) -> Result<AccountRef, AdminRefusal> {
    account
        .as_str()
        .parse()
        .map_err(|_| AdminRefusal::WrongAccountClass {})
}

/// What a login of `account` accepted, or has to accept again.
fn profile_facts(
    account: &AccountRef,
    compatibility: CompatibilityStatus,
) -> Result<ProfileFacts, GatewayRefusal> {
    let internal = || GatewayRefusal::Internal {};
    let provider = subscription_provider(account.vertical()).ok_or_else(internal)?;
    let notice = NativeSubscriptions::notice(provider).map_err(|_| internal())?;
    Ok(ProfileFacts {
        id: BoundedText::new(notice.profile_id()).map_err(|_| internal())?,
        contract_revision: BoundedText::new(notice.notice_revision()).map_err(|_| internal())?,
        consent: match compatibility {
            CompatibilityStatus::Current => Consent::Current,
            CompatibilityStatus::Required => Consent::Required,
            _ => Consent::Inactive,
        },
        review_expires_at_unix_ms: None,
    })
}

/// Whether `account` is a service's one key account: a [`ServiceKey`] or an
/// MCP server's bearer, with no login and no named accounts.
fn is_service_key(account: &GatewayAccount) -> bool {
    ServiceKey::parse(account.as_str()).is_some()
        || plakd_accounts::secrets::is_mcp_key_account(account.as_str())
}

fn key_refusal(error: ApiKeyWriteError, rejected: AdminRefusal) -> AdminRefusal {
    match error {
        ApiKeyWriteError::OutcomeUnknown(_) => AdminRefusal::OutcomeUnknown {},
        ApiKeyWriteError::Refused(_) => rejected,
    }
}

/// Refuses a key verb for an account whose key an environment variable
/// overrides, or that holds no API key.
fn key_account(account: &GatewayAccount) -> Result<(), AdminRefusal> {
    if let Some(variable) = plakd_accounts::secrets::overriding_env_var(account.as_str()) {
        return Err(match BoundedText::new(variable.to_owned()) {
            Ok(variable) => AdminRefusal::EnvironmentOverride { variable },
            Err(_) => AdminRefusal::Unavailable {},
        });
    }
    if !plakd_accounts::secrets::is_api_key_account(account.as_str()) {
        return Err(AdminRefusal::WrongAccountClass {});
    }
    Ok(())
}

/// An effectful call's failure: a refusal the store made before any change,
/// or an unknown outcome.
const fn effect(error: &AccountError) -> AdminRefusal {
    match error {
        AccountError::NotSubscription
        | AccountError::Subscription(
            NativeSubscriptionError::AccountBusy
            | NativeSubscriptionError::AccountSignedIn
            | NativeSubscriptionError::CredentialUnavailable,
        ) => AdminRefusal::Unavailable {},
        _ => AdminRefusal::OutcomeUnknown {},
    }
}

/// The subscription provider `vertical` logs in to, if any.
pub(crate) fn subscription_provider(vertical: Vertical) -> Option<NativeProvider> {
    crate::custody::native_provider(vertical.as_str())
}

/// `None` is a record this build refuses as another profile's.
const fn credential_status(state: Option<NativeAuthStatus>) -> CredentialStatus {
    match state {
        None => CredentialStatus::ProfileChanged,
        Some(NativeAuthStatus::SignedOut) => CredentialStatus::SignedOut,
        Some(NativeAuthStatus::Ready) => CredentialStatus::Ready,
        Some(NativeAuthStatus::RefreshRequired) => CredentialStatus::RefreshRequired,
        Some(NativeAuthStatus::Refreshing) => CredentialStatus::Refreshing,
        Some(NativeAuthStatus::Quarantined) => CredentialStatus::Quarantined,
        Some(NativeAuthStatus::WrittenByNewerBuild) => CredentialStatus::WrittenByNewerBuild,
        Some(NativeAuthStatus::Revoked) => CredentialStatus::Revoked,
        Some(_) => CredentialStatus::LoginRequired,
    }
}

fn key_facts(account: &str, home: &AccountHome) -> Result<KeyFacts, GatewayRefusal> {
    use plakd_accounts::secrets::{self, KeySource as HomeKeySource};
    let status = secrets::key_status(home, account).map_err(|_| GatewayRefusal::Internal {})?;
    let source = match status.source {
        HomeKeySource::Env => KeySource::Environment,
        HomeKeySource::File => KeySource::File,
        HomeKeySource::Missing => KeySource::Missing,
    };
    Ok(KeyFacts {
        source,
        fingerprint: status
            .fingerprint
            .and_then(|text| BoundedText::new(text).ok()),
        env_var: status
            .env_var
            .and_then(|text| BoundedText::new(text.to_owned()).ok()),
    })
}

fn changed(account: GatewayAccount, remote_grant_may_remain: Option<bool>) -> AdminResponse {
    AdminResponse::Changed {
        account,
        remote_grant_may_remain,
    }
}

fn refused(refusal: AdminRefusal) -> AdminResponse {
    AdminResponse::Refused { refusal }
}

/// A finished login's answer: success, a replacement only the local
/// administrator may make, or the provider's refusal.
fn completed(
    attempt: UuidText,
    result: Result<NativeAuthStatus, NativeSubscriptionError>,
    retired: bool,
    effects: bool,
    recovery_restored: bool,
) -> AdminResponse {
    match result {
        Ok(_) => progress(attempt, LoginPhase::Succeeded),
        Err(NativeSubscriptionError::AccountReplacementRefused)
            if !retired && (!effects || recovery_restored) =>
        {
            refused(AdminRefusal::LocalAdminRequired {})
        }
        Err(_) if retired || effects => refused(AdminRefusal::OutcomeUnknown {}),
        Err(NativeSubscriptionError::AccountReplacementRefused) => {
            refused(AdminRefusal::LocalAdminRequired {})
        }
        Err(NativeSubscriptionError::LoginPersistence | NativeSubscriptionError::Internal) => {
            refused(AdminRefusal::OutcomeUnknown {})
        }
        Err(
            NativeSubscriptionError::UnsafeStorage
            | NativeSubscriptionError::AccountBusy
            | NativeSubscriptionError::CredentialUnavailable
            | NativeSubscriptionError::GatewayCustody
            | NativeSubscriptionError::GatewayUnavailable
            | NativeSubscriptionError::CredentialProfileChanged
            | NativeSubscriptionError::CredentialWrittenByNewerBuild
            | NativeSubscriptionError::Transport(_)
            | NativeSubscriptionError::LoginTokenTransport,
        ) => refused(AdminRefusal::Unavailable {}),
        Err(_) => refused(AdminRefusal::ProviderRejected {}),
    }
}

fn progress(attempt: UuidText, phase: LoginPhase) -> AdminResponse {
    AdminResponse::Progress {
        attempt,
        phase,
        warning: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl GatewayAccounts {
        /// Starts a paste login `owner` holds for `account`, with no
        /// provider exchange behind it.
        pub(crate) fn seed_login(&mut self, owner: Principal, account: GatewayAccount) -> UuidText {
            self.attempts
                .begin(
                    attempt_id(),
                    owner,
                    account,
                    LoginMethod::Paste,
                    None,
                    None,
                    false,
                )
                .unwrap()
        }
    }

    fn attempt_id() -> UuidText {
        UuidText::new(uuid::Uuid::new_v4().to_string()).unwrap()
    }

    fn account(text: &str) -> GatewayAccount {
        GatewayAccount::new(text.to_owned()).unwrap()
    }

    #[test]
    fn completion_distinguishes_local_failures_from_provider_rejection() {
        use NativeSubscriptionError as Error;
        let id = UuidText::new(uuid::Uuid::new_v4().to_string()).unwrap();
        for (error, expected) in [
            (Error::LoginPersistence, AdminRefusal::OutcomeUnknown {}),
            (Error::GatewayCustody, AdminRefusal::Unavailable {}),
            (Error::UnsafeStorage, AdminRefusal::Unavailable {}),
            (Error::LoginTokenRejected, AdminRefusal::ProviderRejected {}),
            (
                Error::AccountReplacementRefused,
                AdminRefusal::LocalAdminRequired {},
            ),
        ] {
            assert_eq!(
                completed(id.clone(), Err(error), false, false, false),
                refused(expected)
            );
        }
        // Same-account refusal after normal completion without retirement or
        // recovery failure must still surface as LocalAdminRequired.
        assert_eq!(
            completed(
                id.clone(),
                Err(Error::AccountReplacementRefused),
                false,
                true,
                true,
            ),
            refused(AdminRefusal::LocalAdminRequired {})
        );
        // Retirement or unrestored recovery turns even replacement refusal into OutcomeUnknown.
        assert_eq!(
            completed(
                id.clone(),
                Err(Error::AccountReplacementRefused),
                true,
                true,
                true,
            ),
            refused(AdminRefusal::OutcomeUnknown {})
        );
        assert_eq!(
            completed(
                id.clone(),
                Err(Error::AccountReplacementRefused),
                false,
                true,
                false,
            ),
            refused(AdminRefusal::OutcomeUnknown {})
        );
        for error in [
            Error::LoginTokenTransport,
            Error::UnsafeStorage,
            Error::CredentialUnavailable,
        ] {
            assert_eq!(
                completed(id.clone(), Err(error), false, true, true),
                refused(AdminRefusal::OutcomeUnknown {})
            );
        }
    }

    #[test]
    fn device_cancel_during_publication_reports_outcome_unknown() {
        use plakous::auth::{
            AccountBinding, CredentialRecord, CredentialSlotId, CredentialStatus,
            PrivateCredentialStore, SecretBytes, SubscriptionIntegrationProfileId,
        };
        let (_dir, home) = crate::tests::home();
        let (mut accounts, path) = seeded_claude(&home);
        let notice = NativeSubscriptions::notice(NativeProvider::Claude).unwrap();
        let store = PrivateCredentialStore::open_slot(
            &path,
            SubscriptionIntegrationProfileId::new(notice.profile_id()).unwrap(),
            CredentialSlotId::new("primary").unwrap(),
        )
        .unwrap();
        let baseline = store.load().unwrap().unwrap();
        let next = baseline.generation().next().unwrap();
        let record = CredentialRecord::new(
            SubscriptionIntegrationProfileId::new(notice.profile_id()).unwrap(),
            AccountBinding::new(baseline.account_binding().as_str()).unwrap(),
            next,
            CredentialStatus::Ready,
            SecretBytes::new(br#"{"written":true}"#.to_vec()),
        )
        .unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (tx, result) = oneshot::channel();
        let publishing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_publishing = std::sync::Arc::clone(&publishing);
        let reservation = std::sync::Arc::new(());
        let running = std::sync::Arc::downgrade(&reservation);
        let task_store = store.clone();
        let task = accounts
            .executor
            .block_on(async move {
                let task = tokio::spawn(async move {
                    task_publishing.store(true, std::sync::atomic::Ordering::Release);
                    let res = task_store
                        .on_disk(move |s| {
                            entered_tx.send(()).unwrap();
                            release_rx.recv().unwrap();
                            s.replace_selected_login(&baseline, record)
                        })
                        .await;
                    let _ = tx.send(DeviceOutcome {
                        result: res
                            .map(|_| NativeAuthStatus::Ready)
                            .map_err(|_| NativeSubscriptionError::LoginPersistence),
                        retired: false,
                        effects: true,
                        recovery_restored: false,
                    });
                    drop(reservation);
                    let _ = done_tx.send(());
                });
                task.abort_handle()
            })
            .unwrap();
        let owner = Principal::LocalAdmin;
        let id = accounts
            .attempts
            .begin(
                attempt_id(),
                owner.clone(),
                account("codex"),
                LoginMethod::DeviceCode,
                None,
                Some(DeviceLogin {
                    result,
                    effects: DeviceEffects::Publishing(publishing),
                    running,
                    task,
                }),
                false,
            )
            .unwrap();
        accounts.seed_login(owner.clone(), account("claude"));
        accounts.seed_login(owner.clone(), account("grok"));
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        // Publishing device login survives LOGIN_LIFETIME expiry.
        accounts.attempts.get_mut_for(&owner, &id).unwrap().started -= LOGIN_LIFETIME;
        assert_eq!(
            accounts.attempts.check_start(&account("codex/work")),
            Err(AdminRefusal::AttemptLimit {})
        );
        assert_eq!(
            accounts.login_poll(&owner, &id),
            progress(id.clone(), LoginPhase::Exchanging)
        );
        // Cancel while the blocking on_disk credential write is underway:
        // reports OutcomeUnknown and retains the attempt slot until settlement.
        assert_eq!(
            accounts.login_cancel(&owner, &id),
            refused(AdminRefusal::OutcomeUnknown {})
        );
        assert_eq!(
            accounts.attempts.check_start(&account("codex/work")),
            Err(AdminRefusal::AttemptLimit {})
        );
        assert_eq!(
            accounts.attempts.check_start(&account("codex")),
            Err(AdminRefusal::AttemptLimit {})
        );
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(store.load().unwrap().unwrap().generation(), next);
        assert!(
            accounts
                .attempts
                .check_start(&account("codex/work"))
                .is_ok()
        );
    }

    #[test]
    fn expired_device_login_aborts_before_publication_and_frees_slot() {
        let (_dir, home) = crate::tests::home();
        let mut accounts = crate::tests::open_accounts(&home);
        let owner = Principal::LocalAdmin;
        let (_tx, result) = oneshot::channel();
        let publishing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reservation = std::sync::Arc::new(());
        let running = std::sync::Arc::downgrade(&reservation);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        let task = accounts
            .executor
            .block_on(async move {
                struct DropNotify {
                    _reservation: std::sync::Arc<()>,
                    tx: std::sync::mpsc::Sender<()>,
                }
                impl Drop for DropNotify {
                    fn drop(&mut self) {
                        let _ = self.tx.send(());
                    }
                }
                let task = tokio::spawn(async move {
                    let _guard = DropNotify {
                        _reservation: reservation,
                        tx: dropped_tx,
                    };
                    let _ = started_tx.send(());
                    std::future::pending::<()>().await;
                });
                task.abort_handle()
            })
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let id = accounts
            .attempts
            .begin(
                attempt_id(),
                owner.clone(),
                account("codex"),
                LoginMethod::DeviceCode,
                None,
                Some(DeviceLogin {
                    result,
                    effects: DeviceEffects::Publishing(publishing),
                    running,
                    task,
                }),
                false,
            )
            .unwrap();
        accounts.attempts.get_mut_for(&owner, &id).unwrap().started -= LOGIN_LIFETIME;
        assert!(accounts.attempts.check_start(&account("codex")).is_ok());
        dropped_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            accounts.login_poll(&owner, &id),
            progress(id.clone(), LoginPhase::Expired)
        );
    }

    /// Later the provider's attempt refuses every code, also the right one.
    #[test]
    fn a_paste_login_ends_when_its_code_is_no_longer_taken() {
        let (_dir, home) = crate::tests::home();
        let mut accounts = crate::tests::open_accounts(&home);
        let owner = Principal::LocalAdmin;
        let id = accounts.seed_login(owner.clone(), account("claude"));
        let started = &mut accounts.attempts.get_mut_for(&owner, &id).unwrap().started;
        *started -= Duration::from_secs(9 * 60);
        assert_eq!(
            accounts.login_poll(&owner, &id),
            progress(id.clone(), LoginPhase::AwaitingInput)
        );
        let started = &mut accounts.attempts.get_mut_for(&owner, &id).unwrap().started;
        *started -= Duration::from_secs(60);
        assert_eq!(
            accounts.login_poll(&owner, &id),
            progress(id.clone(), LoginPhase::Expired)
        );
    }

    #[test]
    fn paste_reservation_outlives_the_waiter_and_expires_on_settlement() {
        let (_dir, home) = crate::tests::home();
        let mut accounts = crate::tests::open_accounts(&home);
        let owner = Principal::LocalAdmin;
        let id = accounts.seed_login(owner.clone(), account("claude"));
        let entry = accounts.attempts.get_mut_for(&owner, &id).unwrap();
        let reservation = entry.reserve_completion();
        entry.started -= LOGIN_LIFETIME;
        let (release, wait) = oneshot::channel();
        let (settle, settled) = std::sync::mpsc::channel();
        let reply = accounts.provider_call(AdminRefusal::OutcomeUnknown {}, async move {
            wait.await.unwrap();
            drop(reservation);
            settle.send(()).unwrap();
            refused(AdminRefusal::ProviderRejected {})
        });
        assert_eq!(
            reply.wait_for(Duration::ZERO),
            refused(AdminRefusal::OutcomeUnknown {})
        );
        assert_eq!(
            accounts.login_poll(&owner, &id),
            progress(id.clone(), LoginPhase::Exchanging)
        );
        let paste = SecretText::new(zeroize::Zeroizing::new("fixture".to_owned())).unwrap();
        assert_eq!(
            accounts.login_complete(&owner, &id, paste).wait(),
            refused(AdminRefusal::AttemptUnknown {})
        );
        assert_eq!(
            accounts.login_cancel(&owner, &id),
            refused(AdminRefusal::AttemptUnknown {})
        );
        assert_eq!(
            accounts.attempts.check_start(&account("claude")),
            Err(AdminRefusal::AttemptLimit {})
        );
        accounts.seed_login(owner.clone(), account("codex"));
        accounts.seed_login(owner, account("grok"));
        assert_eq!(
            accounts.attempts.check_start(&account("claude/other")),
            Err(AdminRefusal::AttemptLimit {})
        );
        release.send(()).unwrap();
        settled.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(accounts.attempts.check_start(&account("claude")).is_ok());
    }

    #[test]
    fn account_worker_serves_list_while_provider_waits() {
        let (_dir, home) = crate::tests::home();
        let state = crate::tests::state_for(&home);
        let (release, wait) = oneshot::channel();
        let reply = state
            .accounts
            .run(move |accounts| {
                accounts.provider_call(AdminRefusal::Unavailable {}, async move {
                    wait.await.unwrap();
                    refused(AdminRefusal::ProviderRejected {})
                })
            })
            .unwrap();
        assert!(matches!(
            state.accounts.call(
                Instant::now() + crate::worker::WORKER_WAIT,
                &Principal::LocalAdmin,
                None,
                AdminRequest::List {}
            ),
            AdminResponse::Accounts { .. }
        ));
        release.send(()).unwrap();
        assert_eq!(reply.wait(), refused(AdminRefusal::ProviderRejected {}));
    }

    // The account store is a dependency, so inject its sync error at the
    // return boundary after the real rename or unlink is visible.
    pub(super) fn after_publication<T>(value: T) -> Result<T, ApiKeyWriteError> {
        if crate::io_file::FAIL_SYNC.replace(false) {
            return Err(ApiKeyWriteError::OutcomeUnknown(
                "directory sync failed".into(),
            ));
        }
        Ok(value)
    }

    #[test]
    fn key_verbs_report_unknown_outcome_after_publication() {
        let (_dir, home) = crate::tests::home();
        let mut accounts = crate::tests::open_accounts(&home);
        let account = account("openai/work");
        let set = || AdminRequest::KeySet {
            account: account.clone(),
            secret: SecretText::new(zeroize::Zeroizing::new("fixture".into())).unwrap(),
        };
        for request in [
            set(),
            AdminRequest::KeyClear {
                account: account.clone(),
            },
            set(),
            AdminRequest::Remove {
                account: account.clone(),
            },
        ] {
            let present = matches!(request, AdminRequest::KeySet { .. });
            crate::io_file::FAIL_SYNC.set(true);
            let response = accounts.call(&Principal::LocalAdmin, None, request).wait();
            assert_eq!(
                plakd_accounts::secrets::resolve_api_key(&home, account.as_str())
                    .unwrap()
                    .is_some(),
                present
            );
            assert_eq!(response, refused(AdminRefusal::OutcomeUnknown {}));
        }
    }

    thread_local! {
        pub(super) static AFTER_PREFLIGHT: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn remote_login_cannot_retire_a_refresh_quarantined_after_preflight() {
        use plakous::auth::{
            CredentialSlotId, PrivateCredentialStore, SubscriptionIntegrationProfileId,
        };
        let (_dir, home) = crate::tests::home();
        let (mut accounts, path) = seeded_claude(&home);
        let notice = NativeSubscriptions::notice(NativeProvider::Claude).unwrap();
        let store = PrivateCredentialStore::open_slot(
            &path,
            SubscriptionIntegrationProfileId::new(notice.profile_id()).unwrap(),
            CredentialSlotId::new("primary").unwrap(),
        )
        .unwrap();
        let claim = store
            .begin_refresh(&store.load().unwrap().unwrap())
            .unwrap()
            .start();
        let before = store.load().unwrap();
        AFTER_PREFLIGHT.set(Some(Box::new(move || drop(claim))));
        let caller =
            Principal::Caller(plakous::gateway::protocol::scope::CallerId::new("remote").unwrap());
        let response =
            accounts.login_start(&caller, account("claude"), notice.notice_revision(), false);
        assert!(AFTER_PREFLIGHT.take().is_none());
        assert_eq!(store.load().unwrap(), before);
        assert_eq!(response, refused(AdminRefusal::LocalAdminRequired {}));
        assert!(local_challenge_warns(&mut accounts, false));
    }

    fn seeded_claude(home: &AccountHome) -> (GatewayAccounts, std::path::PathBuf) {
        use crate::tests::gateway_seed;
        use plakd_accounts::home::SecretHome as _;

        let mut accounts = crate::tests::open_accounts(home);
        let state = home.home().join("state");
        let provider = NativeProvider::Claude;
        let notice = NativeSubscriptions::notice(provider).unwrap();
        gateway_seed::seed(&state, provider, None, notice.reviewed_at() + 3600);
        let path = gateway_seed::primary_record(&state, provider);
        accounts.subscriptions = accounts.subscriptions.with_clock(std::sync::Arc::new(
            plakous::model::FixedClock::new(
                plakous::model::Timestamp::new(notice.reviewed_at() + 60, 0).unwrap(),
            ),
        ));
        (accounts, path)
    }

    /// Its record stays usable, so without this it would look ready.
    #[test]
    fn a_login_whose_notice_changed_is_told_and_offered_to_a_caller() {
        let (_dir, home) = crate::tests::home();
        let (mut accounts, path) = seeded_claude(&home);
        let consent = |accounts: &mut GatewayAccounts| {
            let facts = accounts.facts_for(&account("claude")).unwrap();
            assert_eq!(facts.credential.status, CredentialStatus::Ready);
            facts.profile.unwrap().consent
        };
        assert_eq!(consent(&mut accounts), Consent::Current);

        let subscriptions = path.parent().unwrap().parent().unwrap();
        let receipt = subscriptions.join("compatibility/claude.json");
        let notice = NativeSubscriptions::notice(NativeProvider::Claude).unwrap();
        let stored = std::fs::read_to_string(&receipt).unwrap();
        let before = stored.replace(notice.notice_revision(), "the one before");
        std::fs::write(&receipt, before).unwrap();
        assert_eq!(consent(&mut accounts), Consent::Required);
        let id = plakous::gateway::protocol::scope::CallerId::new("remote").unwrap();
        let scopes = ScopeSet::parse("relay:grok,login:claude").unwrap();
        let offer = accounts.login_offer(&Principal::Caller(id), Some(&scopes), account("claude"));
        assert!(matches!(offer, Ok(AdminResponse::LoginOffer { .. })));
    }

    #[test]
    fn failed_preparation_after_retiring_a_newer_record_is_uncertain() {
        let (_dir, home) = crate::tests::home();
        let (mut accounts, path) = seeded_claude(&home);
        std::fs::write(&path, br#"{"format_version":999}"#).unwrap();
        let receipt = path
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("compatibility/claude.json");
        AFTER_PREFLIGHT.set(Some(Box::new(move || {
            assert!(!path.exists());
            if receipt.exists() {
                std::fs::remove_file(&receipt).unwrap();
            }
            std::fs::create_dir_all(receipt).unwrap();
        })));
        let notice = NativeSubscriptions::notice(NativeProvider::Claude).unwrap();
        let response = accounts.login_start(
            &Principal::LocalAdmin,
            account("claude"),
            notice.notice_revision(),
            true,
        );
        assert!(AFTER_PREFLIGHT.take().is_none());
        assert_eq!(response, refused(AdminRefusal::OutcomeUnknown {}));
    }

    #[test]
    fn replacing_a_newer_login_warns_but_replacing_only_a_receipt_does_not() {
        for receipt_only in [true, false] {
            let (_dir, home) = crate::tests::home();
            let (mut accounts, path) = seeded_claude(&home);
            if receipt_only {
                std::fs::remove_file(&path).unwrap();
                let receipt = path
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("compatibility/claude.json");
                std::fs::write(
                    receipt,
                    br#"{"schema":3,"profile_id":"anthropic.claude.oauth.compat.2099-01-01.r1"}"#,
                )
                .unwrap();
            } else {
                std::fs::write(path, br#"{"format_version":999}"#).unwrap();
            }
            assert_eq!(local_challenge_warns(&mut accounts, true), !receipt_only);
        }
    }

    #[test]
    fn only_local_login_can_retire_an_unusable_record_and_warns() {
        let (_dir, home) = crate::tests::home();
        let (mut accounts, path) = seeded_claude(&home);
        let notice = NativeSubscriptions::notice(NativeProvider::Claude).unwrap();
        let caller =
            Principal::Caller(plakous::gateway::protocol::scope::CallerId::new("remote").unwrap());
        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let (prefix, _) = notice.profile_id().rsplit_once(".compat.").unwrap();
        record["profile_id"] = serde_json::json!(format!("{prefix}.compat.2020-01-01.r1"));
        for (bytes, replace) in [
            (br#"{"format_version":999}"#.to_vec(), true),
            (serde_json::to_vec(&record).unwrap(), false),
        ] {
            std::fs::write(&path, &bytes).unwrap();
            let response = accounts.login_start(
                &caller,
                account("claude"),
                notice.notice_revision(),
                replace,
            );
            assert!(
                std::fs::read(&path).unwrap() == bytes,
                "remote login changed the record"
            );
            assert_eq!(response, refused(AdminRefusal::LocalAdminRequired {}));
        }
        assert!(local_challenge_warns(&mut accounts, false));
    }

    fn local_challenge_warns(accounts: &mut GatewayAccounts, replace: bool) -> bool {
        let notice = NativeSubscriptions::notice(NativeProvider::Claude).unwrap();
        let response = accounts.login_start(
            &Principal::LocalAdmin,
            account("claude"),
            notice.notice_revision(),
            replace,
        );
        let AdminResponse::Challenge { warning, .. } = response else {
            panic!("expected a challenge, got {response:?}");
        };
        warning.is_some_and(|text| text.as_str().contains("grant"))
    }

    #[test]
    fn cancelling_a_settled_device_login_returns_its_result() {
        let (_dir, home) = crate::tests::home();
        let mut accounts = crate::tests::open_accounts(&home);
        let (send, result) = oneshot::channel();
        let task = accounts
            .executor
            .block_on(async { tokio::spawn(std::future::pending::<()>()).abort_handle() })
            .unwrap();
        let attempt = accounts
            .attempts
            .begin(
                attempt_id(),
                Principal::LocalAdmin,
                account("codex"),
                LoginMethod::DeviceCode,
                None,
                Some(DeviceLogin {
                    result,
                    effects: DeviceEffects::Publishing(std::sync::Arc::new(
                        std::sync::atomic::AtomicBool::new(true),
                    )),
                    running: std::sync::Weak::new(),
                    task,
                }),
                false,
            )
            .unwrap();
        send.send(DeviceOutcome {
            result: Ok(NativeAuthStatus::Ready),
            retired: false,
            effects: true,
            recovery_restored: false,
        })
        .unwrap();
        assert_eq!(
            accounts.login_cancel(&Principal::LocalAdmin, &attempt),
            progress(attempt, LoginPhase::Succeeded)
        );
    }

    /// An empty slot has no account to keep: a remote login into it is not
    /// held to one.
    #[test]
    fn an_empty_slot_is_not_signed_in() {
        let (_dir, home) = crate::tests::home();
        let accounts = crate::tests::open_accounts(&home);
        assert!(matches!(
            accounts.stored(&"claude".parse().unwrap()),
            Ok(Stored::Absent)
        ));
    }

    /// A default account is never removed, and a removal reaches the admin
    /// caller as its typed refusal rather than a matched message.
    #[test]
    fn removing_a_default_account_is_refused_as_such() {
        let (_dir, home) = crate::tests::home();
        let accounts = crate::tests::open_accounts(&home);
        for name in ["claude", "openai", "amp"] {
            assert_eq!(
                accounts.remove(&account(name)),
                refused(AdminRefusal::DefaultNotRemovable {})
            );
        }
    }

    /// A login started with another notice revision is refused before any
    /// store or provider call, and an owner's paste login is polled then
    /// cancelled.
    #[test]
    fn a_stale_notice_is_refused_and_an_attempt_answers_only_its_owner() {
        let (_dir, home) = crate::tests::home();
        let mut accounts = crate::tests::open_accounts(&home);
        let owner = Principal::LocalAdmin;
        assert_eq!(
            accounts.login_start(&owner, account("claude"), "stale", false),
            refused(AdminRefusal::NoticeMismatch {})
        );
        let attempt = accounts.seed_login(owner.clone(), account("claude"));
        let other = Principal::Caller(
            plakous::gateway::protocol::scope::CallerId::new("other".to_owned()).unwrap(),
        );
        assert_eq!(
            accounts.login_poll(&other, &attempt),
            refused(AdminRefusal::AttemptUnknown {})
        );
        assert_eq!(
            accounts.login_poll(&owner, &attempt),
            progress(attempt.clone(), LoginPhase::AwaitingInput)
        );
        assert_eq!(
            accounts.login_start(&owner, account("claude"), "stale", false),
            refused(AdminRefusal::AttemptLimit {})
        );
        assert_eq!(
            accounts.login_cancel(&owner, &attempt),
            progress(attempt.clone(), LoginPhase::Cancelled)
        );
        assert_eq!(
            accounts.login_cancel(&owner, &attempt),
            refused(AdminRefusal::AttemptUnknown {})
        );
    }

    /// The Amp token is one more listed account, signed out until a key is
    /// set and ready after, with the model routes' accounts unchanged.
    #[test]
    fn the_amp_token_is_listed_after_the_model_routes() {
        let (_dir, home) = crate::tests::home();
        let mut accounts = crate::tests::open_accounts(&home);
        let amp = account("amp");
        let listed = accounts.accounts().unwrap();
        let models = accounts.model_accounts().unwrap();
        assert_eq!(listed.len(), models.len() + 1);
        assert!(
            models
                .iter()
                .zip(&listed)
                .all(|(model, listed)| listed.as_str() == model.to_string())
        );
        assert_eq!(listed.last(), Some(&amp));
        assert_eq!(
            accounts.facts_for(&amp).unwrap().credential.status,
            CredentialStatus::SignedOut
        );
        assert_eq!(
            accounts
                .facts_for(&account("openai"))
                .unwrap()
                .credential
                .status,
            CredentialStatus::SignedOut
        );
        assert_eq!(
            accounts.key_set(&amp, "sgamp_user_synthetic"),
            changed(amp.clone(), None)
        );
        let facts = accounts.facts_for(&amp).unwrap();
        assert_eq!(facts.credential.status, CredentialStatus::Ready);
        assert!(facts.key.is_some());
        assert_eq!(accounts.key_clear(&amp), changed(amp.clone(), None));
        assert!(matches!(
            accounts.key_set(&account("amp/work"), "x"),
            AdminResponse::Refused { .. }
        ));
    }
}
