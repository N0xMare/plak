//! Account verbs against the gateway's [`NativeAccounts`]. Caller keys, flags and
//! drain never come through here. Login completion for a device code is polled:
//! the provider wait runs on the application executor, and each poll only
//! observes it.

use plakd_accounts::home::AccountHome;
use plakd_accounts::{AccountRef, ServiceKey};
use plakous::gateway::protocol::admin::{
    AccountStatusRow, AdminRefusal, AdminRequest, AdminResponse, LoginMethod, LoginPhase,
    LogoutMode,
};
use plakous::gateway::protocol::facts::{
    AccountFacts, CredentialFacts, CredentialStatus, KeyFacts, KeySource, RefreshRequest,
    WireIdentity,
};
use plakous::gateway::protocol::refusal::GatewayRefusal;
use plakous::gateway::protocol::scope::{Capability, ScopeSet};
use plakous::gateway::protocol::{BoundedText, UuidText};
use plakous::gateway::protocol::{GatewayAccount, SecretText};
use plakous::subscriptions::{
    NativeAuthStatus, NativeLoginCompletion, NativeLoginMode, NativeSubscriptionError,
};
use tokio::sync::oneshot;

use super::accounts::{AccountError, LoginPrepError, LogoutError, NativeAccounts, RemoveError};
use super::auth::Principal;
use super::bridge::{AccountBridge, AttemptBook};

struct LiveLogin {
    method: LoginMethod,
    pending: Option<plakous::subscriptions::PendingNativeLogin>,
    device: Option<DeviceLogin>,
}

struct DeviceLogin {
    result: oneshot::Receiver<Result<NativeAuthStatus, NativeSubscriptionError>>,
    task: tokio::task::AbortHandle,
}

impl Drop for DeviceLogin {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl DeviceLogin {
    fn outcome(&mut self, attempt: &UuidText) -> Option<AdminResponse> {
        Some(match self.result.try_recv() {
            Ok(Ok(_)) => progress(attempt.clone(), LoginPhase::Succeeded),
            Ok(Err(NativeSubscriptionError::AccountReplacementRefused)) => {
                refused(AdminRefusal::LocalAdminRequired {})
            }
            Ok(Err(_)) => refused(AdminRefusal::ProviderRejected {}),
            Err(oneshot::error::TryRecvError::Closed) => refused(AdminRefusal::OutcomeUnknown {}),
            Err(oneshot::error::TryRecvError::Empty) => return None,
        })
    }
}

pub(crate) struct OpsBridge {
    app: NativeAccounts,
    attempts: AttemptBook<LiveLogin>,
    instance: UuidText,
    /// Whether `gateway.toml` names a compatible Chat endpoint.
    openai_compat: bool,
    /// The MCP bearer accounts `gateway.toml` configures.
    mcp: Vec<String>,
}

impl OpsBridge {
    pub(crate) fn new(app: NativeAccounts, instance: UuidText) -> Self {
        Self {
            app,
            attempts: AttemptBook::new(),
            instance,
            openai_compat: false,
            mcp: Vec::new(),
        }
    }

    /// Lists the `openai-compat` account, ready with or without a key,
    /// because the service relays it to its configured endpoint.
    pub(crate) const fn with_openai_compat(mut self, configured: bool) -> Self {
        self.openai_compat = configured;
        self
    }

    /// Lists the MCP bearer accounts `gateway.toml` configures.
    pub(crate) fn with_mcp(mut self, accounts: impl IntoIterator<Item = String>) -> Self {
        self.mcp = accounts.into_iter().collect();
        self
    }

    fn account(text: &GatewayAccount) -> Result<AccountRef, AdminRefusal> {
        text.as_str()
            .parse()
            .map_err(|_| AdminRefusal::WrongAccountClass {})
    }

    fn facts_for(&mut self, account: &GatewayAccount) -> Result<AccountFacts, GatewayRefusal> {
        let service = is_service_key(account);
        let parsed = if service {
            None
        } else {
            Some(Self::account(account).map_err(|_| GatewayRefusal::AccountUnknown {})?)
        };
        // An API-key account has no login state: it is ready exactly when a
        // key resolves.
        let (status, key) =
            if let Some(parsed) = parsed.filter(|parsed| !parsed.vertical().is_api()) {
                let status = self
                    .app
                    .offline_status(&parsed)
                    .map_err(|_| GatewayRefusal::Internal {})?;
                (credential_status(status.credential), None)
            } else {
                let key = key_facts(account.as_str(), self.app.home())?;
                let compat = account.as_str() == super::custody::OPENAI_COMPAT;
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
            observed_at_unix_ms: super::callers::now_ms(),
            credential: CredentialFacts {
                status,
                generation: None,
                access_expires_at_unix_ms: None,
                selection_epoch_digest: None,
            },
            identity: None,
            wire_identity: WireIdentity::default(),
            profile: None,
            key,
        })
    }

    /// The model routes' accounts, then each service key's one account.
    fn accounts(&mut self) -> Result<Vec<GatewayAccount>, AdminRefusal> {
        self.app
            .accounts()
            .map_err(|_| AdminRefusal::Unavailable {})?
            .into_iter()
            .map(|account| account.to_string())
            .chain(
                self.openai_compat
                    .then(|| super::custody::OPENAI_COMPAT.to_owned()),
            )
            .chain(ServiceKey::ALL.map(|key| key.as_str().to_owned()))
            .chain(self.mcp.iter().cloned())
            .map(|account| GatewayAccount::new(account).map_err(|_| AdminRefusal::Unavailable {}))
            .collect()
    }

    fn authorized_accounts(
        &mut self,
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
}

impl AccountBridge for OpsBridge {
    fn call(
        &mut self,
        caller: &Principal,
        scopes: Option<&ScopeSet>,
        request: AdminRequest,
    ) -> AdminResponse {
        match request {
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
            AdminRequest::LoginStart {
                account,
                notice_revision,
                replace_newer,
            } => self.login_start(caller, account, notice_revision.as_str(), replace_newer),
            AdminRequest::LoginComplete { attempt, pasted } => {
                self.login_complete(caller, &attempt, pasted.expose())
            }
            AdminRequest::LoginPoll { attempt } => self.login_poll(caller, &attempt),
            AdminRequest::LoginCancel { attempt } => self.login_cancel(caller, &attempt),
            AdminRequest::Allowance { account } => self.allowance(&account),
            AdminRequest::Disable { .. }
            | AdminRequest::Enable { .. }
            | AdminRequest::CallerAdd { .. }
            | AdminRequest::CallerList {}
            | AdminRequest::CallerRotate { .. }
            | AdminRequest::CallerRemove { .. }
            | AdminRequest::Drain {} => refused(AdminRefusal::Unavailable {}),
        }
    }

    fn attempt_info(&mut self, attempt: &UuidText) -> Option<(Principal, GatewayAccount)> {
        self.attempts.info(attempt)
    }

    fn facts(&mut self, accounts: &[GatewayAccount]) -> Result<Vec<AccountFacts>, GatewayRefusal> {
        accounts
            .iter()
            .map(|account| self.facts_for(account))
            .collect()
    }

    fn refresh(&mut self, request: &RefreshRequest) -> Result<AccountFacts, GatewayRefusal> {
        let account =
            Self::account(&request.account).map_err(|_| GatewayRefusal::AccountUnknown {})?;
        let due = match &request.mode {
            plakous::gateway::protocol::facts::RefreshMode::IfDue { .. } => {
                self.app.access_token_expired(&account).unwrap_or(true)
            }
            plakous::gateway::protocol::facts::RefreshMode::AfterRejection { .. } => true,
        };
        if due {
            self.app
                .refresh_now(&account)
                .map_err(|_| GatewayRefusal::Internal {})?;
        }
        self.facts_for(&request.account)
    }
}

impl OpsBridge {
    /// Whether the slot holds a login: anything but signed out or revoked.
    /// A record this build cannot read counts as signed in.
    fn signed_in(&mut self, account: &AccountRef) -> bool {
        self.app
            .offline_status(account)
            .map_or(true, super::accounts::OfflineStatus::signed_in)
    }

    fn key_set(&mut self, account: &GatewayAccount, secret: &str) -> AdminResponse {
        if let Some(variable) = plakd_accounts::secrets::overriding_env_var(account.as_str()) {
            return match BoundedText::new(variable.to_owned()) {
                Ok(variable) => refused(AdminRefusal::EnvironmentOverride { variable }),
                Err(_) => refused(AdminRefusal::Unavailable {}),
            };
        }
        if !plakd_accounts::secrets::is_api_key_account(account.as_str()) {
            return refused(AdminRefusal::WrongAccountClass {});
        }
        match plakd_accounts::secrets::set_api_key(
            self.app.home(),
            account.as_str(),
            zeroize::Zeroizing::new(secret.to_owned()),
        ) {
            Ok(()) => changed(account.clone(), None),
            Err(_) => refused(AdminRefusal::ProviderRejected {}),
        }
    }

    fn key_clear(&mut self, account: &GatewayAccount) -> AdminResponse {
        if let Some(variable) = plakd_accounts::secrets::overriding_env_var(account.as_str()) {
            return match BoundedText::new(variable.to_owned()) {
                Ok(variable) => refused(AdminRefusal::EnvironmentOverride { variable }),
                Err(_) => refused(AdminRefusal::Unavailable {}),
            };
        }
        if !plakd_accounts::secrets::is_api_key_account(account.as_str()) {
            return refused(AdminRefusal::WrongAccountClass {});
        }
        match plakd_accounts::secrets::clear_api_key(self.app.home(), account.as_str()) {
            Ok(_) => changed(account.clone(), None),
            Err(_) => refused(AdminRefusal::Unavailable {}),
        }
    }

    fn logout(&mut self, account: &GatewayAccount, mode: LogoutMode) -> AdminResponse {
        let Ok(parsed) = Self::account(account) else {
            return refused(AdminRefusal::WrongAccountClass {});
        };
        if parsed.vertical().is_api() {
            return refused(AdminRefusal::WrongAccountClass {});
        }
        match self.app.logout(&parsed, mode == LogoutMode::Local) {
            Ok(remain) => changed(account.clone(), remain),
            Err(LogoutError::Refused(_)) => refused(AdminRefusal::Unavailable {}),
            Err(LogoutError::OutcomeUnknown) => refused(AdminRefusal::OutcomeUnknown {}),
        }
    }

    fn refresh_account(&mut self, account: &GatewayAccount) -> AdminResponse {
        let Ok(parsed) = Self::account(account) else {
            return refused(AdminRefusal::WrongAccountClass {});
        };
        if self.app.refresh_now(&parsed).is_err() {
            return refused(AdminRefusal::Unavailable {});
        }
        match self.facts_for(account) {
            Ok(facts) => AdminResponse::Refreshed {
                facts: Box::new(facts),
            },
            Err(_) => refused(AdminRefusal::Unavailable {}),
        }
    }

    fn remove(&mut self, account: &GatewayAccount) -> AdminResponse {
        if is_service_key(account) {
            return refused(AdminRefusal::DefaultNotRemovable {});
        }
        let Ok(parsed) = Self::account(account) else {
            return refused(AdminRefusal::WrongAccountClass {});
        };
        match self.app.remove(&parsed) {
            Ok(()) => changed(account.clone(), None),
            Err(RemoveError::SignedIn) => refused(AdminRefusal::AccountSignedIn {}),
            Err(RemoveError::DefaultAccount) => refused(AdminRefusal::DefaultNotRemovable {}),
            Err(RemoveError::Account(_)) => refused(AdminRefusal::Unavailable {}),
        }
    }

    fn login_start(
        &mut self,
        caller: &Principal,
        account: GatewayAccount,
        notice_revision: &str,
        replace_newer: bool,
    ) -> AdminResponse {
        let Ok(parsed) = Self::account(&account) else {
            return refused(AdminRefusal::WrongAccountClass {});
        };
        if let Err(refusal) = self.attempts.check_start(&account) {
            return refused(refusal);
        }
        // Captured before the login can retire an unusable record: a remote
        // admin may only re-login the account this slot held (spec 04 §2.11).
        let keep_account = !caller.is_local_admin() && self.signed_in(&parsed);
        if let Err(error) = self
            .app
            .prepare_login(&parsed, notice_revision, replace_newer)
        {
            self.app.end_login_attempt(&parsed);
            return refused(login_prep(&error));
        }
        let pending = self.app.begin_login(&parsed, NativeLoginMode::Remote);
        self.app.end_login_attempt(&parsed);
        let Ok(mut pending) = pending else {
            return refused(AdminRefusal::ProviderRejected {});
        };
        if keep_account {
            pending.keep_signed_in_account();
        }
        let instructions = pending.instructions();
        let completion = instructions.completion();
        let authorize_url = zeroize::Zeroizing::new(instructions.verification_uri().to_owned());
        let device_code = instructions.device_code().map(|code| {
            (
                zeroize::Zeroizing::new(code.user_code().to_owned()),
                code.expires_in(),
            )
        });
        let method = match completion {
            NativeLoginCompletion::DeviceCode => LoginMethod::DeviceCode,
            NativeLoginCompletion::AuthorizationCodeOrRedirectUrl => LoginMethod::Paste,
            NativeLoginCompletion::Automatic => {
                return refused(AdminRefusal::DeviceLoginUnavailable {});
            }
        };
        let Ok(authorize_url) = SecretText::new(authorize_url) else {
            return refused(AdminRefusal::Unavailable {});
        };
        let user_code = device_code
            .as_ref()
            .and_then(|(code, _)| SecretText::new(code.clone()).ok());
        let expires_in_ms = device_code
            .as_ref()
            .map_or(15 * 60 * 1000, |(_, expires_in)| {
                u64::try_from(expires_in.as_millis()).unwrap_or(0)
            });
        let (stored_pending, device) = if method == LoginMethod::DeviceCode {
            let (tx, result) = oneshot::channel();
            let Ok(task) = self.app.executor().block_on(async move {
                let task = tokio::spawn(async move {
                    let _ = tx.send(pending.complete().await);
                });
                task.abort_handle()
            }) else {
                return refused(AdminRefusal::Unavailable {});
            };
            (None, Some(DeviceLogin { result, task }))
        } else {
            (Some(pending), None)
        };
        let id = match self.attempts.begin(
            caller.clone(),
            account,
            LiveLogin {
                method,
                pending: stored_pending,
                device,
            },
        ) {
            Ok(id) => id,
            Err(refusal) => return refused(refusal),
        };
        AdminResponse::Challenge {
            attempt: id,
            method,
            authorize_url,
            user_code,
            expires_in_ms,
            warning: None,
        }
    }

    fn login_complete(
        &mut self,
        caller: &Principal,
        attempt: &UuidText,
        pasted: &str,
    ) -> AdminResponse {
        let Ok(found) = self.attempts.get_mut_for(caller, attempt) else {
            return refused(AdminRefusal::AttemptUnknown {});
        };
        if found.payload.method != LoginMethod::Paste {
            return refused(AdminRefusal::PasteInvalid {});
        }
        let Some(pending) = &found.payload.pending else {
            return refused(AdminRefusal::AttemptUnknown {});
        };
        if pending.validate_remote_input(pasted).is_err() {
            return refused(AdminRefusal::PasteInvalid {});
        }
        let Ok(found) = self.attempts.take_for(caller, attempt) else {
            return refused(AdminRefusal::AttemptUnknown {});
        };
        let Some(pending) = found.payload.pending else {
            return refused(AdminRefusal::AttemptUnknown {});
        };
        match self.app.finish_pasted(pending, pasted) {
            Ok(_) => progress(found.id, LoginPhase::Succeeded),
            Err(AccountError::Subscription(NativeSubscriptionError::AccountReplacementRefused)) => {
                refused(AdminRefusal::LocalAdminRequired {})
            }
            Err(_) => refused(AdminRefusal::ProviderRejected {}),
        }
    }

    fn login_poll(&mut self, caller: &Principal, attempt: &UuidText) -> AdminResponse {
        if let Err(refusal) = self.attempts.poll_allowed_for(caller, attempt) {
            return refused(refusal);
        }
        let Ok(found) = self.attempts.get_mut_for(caller, attempt) else {
            return refused(AdminRefusal::AttemptUnknown {});
        };
        if let Some(outcome) = found
            .payload
            .device
            .as_mut()
            .and_then(|device| device.outcome(attempt))
        {
            let _ = self.attempts.take_for(caller, attempt);
            return outcome;
        }
        progress(found.id.clone(), LoginPhase::AwaitingInput)
    }

    fn login_cancel(&mut self, caller: &Principal, attempt: &UuidText) -> AdminResponse {
        let Ok(mut found) = self.attempts.take_for(caller, attempt) else {
            return refused(AdminRefusal::AttemptUnknown {});
        };
        if let Some(outcome) = found
            .payload
            .device
            .as_mut()
            .and_then(|device| device.outcome(attempt))
        {
            return outcome;
        }
        progress(found.id, LoginPhase::Cancelled)
    }

    fn allowance(&mut self, account: &GatewayAccount) -> AdminResponse {
        if is_service_key(account) {
            return super::allowance::not_observed(account);
        }
        let Ok(parsed) = Self::account(account) else {
            return refused(AdminRefusal::WrongAccountClass {});
        };
        if parsed.vertical().is_api() {
            return super::allowance::not_observed(account);
        }
        self.app.subscription_usage(&parsed).map_or_else(
            |_| refused(AdminRefusal::Unavailable {}),
            |observation| super::allowance::subscription(account, observation),
        )
    }
}

/// Whether `account` is a service's one key account: a [`ServiceKey`] or an
/// MCP server's bearer, with no login and no named accounts.
fn is_service_key(account: &GatewayAccount) -> bool {
    ServiceKey::parse(account.as_str()).is_some()
        || plakd_accounts::secrets::is_mcp_key_account(account.as_str())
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

const fn login_prep(error: &LoginPrepError) -> AdminRefusal {
    match error {
        LoginPrepError::NoticeMismatch => AdminRefusal::NoticeMismatch {},
        LoginPrepError::NewerBuild => AdminRefusal::WrittenByNewerBuild {},
        LoginPrepError::Inactive => AdminRefusal::Unavailable {},
        LoginPrepError::Account(_) => AdminRefusal::ProviderRejected {},
    }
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

    fn bridge(directory: &tempfile::TempDir) -> OpsBridge {
        let home = AccountHome::new(directory.path().join("home"));
        let app = NativeAccounts::open(directory.path().join("state"), home).unwrap();
        let instance = UuidText::new(uuid::Uuid::new_v4().to_string()).unwrap();
        OpsBridge::new(app, instance)
    }

    #[test]
    fn cancelling_a_settled_device_login_returns_its_result() {
        let directory = tempfile::tempdir().unwrap();
        let mut bridge = bridge(&directory);
        let (send, result) = oneshot::channel();
        let task = bridge
            .app
            .executor()
            .block_on(async { tokio::spawn(std::future::pending::<()>()).abort_handle() })
            .unwrap();
        let attempt = bridge
            .attempts
            .begin(
                Principal::LocalAdmin,
                GatewayAccount::new("codex".to_owned()).unwrap(),
                LiveLogin {
                    method: LoginMethod::DeviceCode,
                    pending: None,
                    device: Some(DeviceLogin { result, task }),
                },
            )
            .unwrap();
        send.send(Ok(NativeAuthStatus::Ready)).unwrap();
        assert_eq!(
            bridge.login_cancel(&Principal::LocalAdmin, &attempt),
            progress(attempt, LoginPhase::Succeeded)
        );
    }

    /// An empty slot has no account to keep: a remote login into it is not
    /// held to one.
    #[test]
    fn an_empty_slot_is_not_signed_in() {
        let directory = tempfile::tempdir().unwrap();
        let mut bridge = bridge(&directory);
        assert!(!bridge.signed_in(&"claude".parse().unwrap()));
    }

    /// A default account is never removed, and a removal reaches the admin
    /// caller as its typed refusal rather than a matched message.
    #[test]
    fn removing_a_default_account_is_refused_as_such() {
        let directory = tempfile::tempdir().unwrap();
        let mut bridge = bridge(&directory);
        for account in ["claude", "openai", "amp"] {
            assert_eq!(
                bridge.remove(&GatewayAccount::new(account.to_owned()).unwrap()),
                refused(AdminRefusal::DefaultNotRemovable {})
            );
        }
    }

    /// The Amp token is one more listed account, signed out until a key is
    /// set and ready after, with the model routes' accounts unchanged.
    #[test]
    fn the_amp_token_is_listed_after_the_model_routes() {
        let directory = tempfile::tempdir().unwrap();
        let mut bridge = bridge(&directory);
        let amp = GatewayAccount::new("amp".to_owned()).unwrap();
        let accounts = bridge.accounts().unwrap();
        let models = bridge.app.accounts().unwrap();
        assert_eq!(accounts.len(), models.len() + 1);
        assert!(
            models
                .iter()
                .zip(&accounts)
                .all(|(model, listed)| listed.as_str() == model.to_string())
        );
        assert_eq!(accounts.last(), Some(&amp));
        assert_eq!(
            bridge.facts_for(&amp).unwrap().credential.status,
            CredentialStatus::SignedOut
        );
        assert_eq!(
            bridge
                .facts_for(&GatewayAccount::new("openai".to_owned()).unwrap())
                .unwrap()
                .credential
                .status,
            CredentialStatus::SignedOut
        );
        assert_eq!(
            bridge.key_set(&amp, "sgamp_user_synthetic"),
            changed(amp.clone(), None)
        );
        let facts = bridge.facts_for(&amp).unwrap();
        assert_eq!(facts.credential.status, CredentialStatus::Ready);
        assert!(facts.key.is_some());
        assert_eq!(bridge.key_clear(&amp), changed(amp.clone(), None));
        assert!(matches!(
            bridge.key_set(&GatewayAccount::new("amp/work".to_owned()).unwrap(), "x"),
            AdminResponse::Refused { .. }
        ));
    }
}
