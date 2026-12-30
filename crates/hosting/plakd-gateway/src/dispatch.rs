//! One authenticated gateway call. The relay server routes it and the
//! product gateway answers custodied accounts itself; this dispatcher is the
//! admin, facts and refresh path for everything else, and the policy both
//! share. It never relays.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use plakous::auth::private_fs::WriteError;
use plakous::gateway::protocol::Endpoint;
use plakous::gateway::protocol::admin::{AdminRefusal, AdminRequest, AdminResponse, DisableTarget};
use plakous::gateway::protocol::call::{self, CallError};
use plakous::gateway::protocol::facts::{FactsReply, FactsRequest, RefreshReply, RefreshRequest};
use plakous::gateway::protocol::refusal::GatewayRefusal;
use plakous::gateway::protocol::scope::{AccountGlob, CallerId, Capability, ScopeSet, SourceNet};
use plakous::gateway::protocol::{GatewayAccount, SecretText};

use super::audit::{Audit, AuditEvent};
use super::auth::Principal;
use super::callers::{CallerError, CallerRecord, Callers};
use super::flags::Flags;
use super::server_config::ServerConfig;
use super::worker::AccountWorker;

pub(crate) struct GatewayState {
    pub instance: plakous::gateway::protocol::UuidText,
    pub config: ServerConfig,
    pub callers: Mutex<Callers>,
    pub flags: Mutex<Flags>,
    pub audit: Arc<Audit>,
    pub accounts: AccountWorker,
    pub inflight: AtomicU32,
    pub caller_inflight: Mutex<std::collections::HashMap<String, u32>>,
    pub draining: AtomicBool,
    pub listeners: Mutex<Vec<String>>,
    pub shutdown: tokio::sync::Notify,
    /// Server-generated monotonic relay id for `relays`, never derived from
    /// untrusted caller envelope fields.
    pub next_relay_id: AtomicU64,
    /// Each streaming relay's cut, keyed by its unique server-generated id,
    /// for `disable --cut`.
    pub relays: Mutex<std::collections::HashMap<u64, RelayCut>>,
    /// Model relays in flight and waiting, per gateway account.
    pub account_limit: Arc<super::account_limit::AccountLimit>,
}

/// Who one in-flight relay runs for and how to end it.
pub(crate) struct RelayCut {
    pub principal: Principal,
    pub account: GatewayAccount,
    pub token: plakous::gateway::server::CancellationToken,
}

impl RelayCut {
    fn matches(&self, target: &DisableTarget) -> bool {
        match target {
            DisableTarget::All {} => true,
            DisableTarget::Account { account } => self.account == *account,
            DisableTarget::Caller { caller } => {
                matches!(&self.principal, Principal::Caller(id) if id == caller)
            }
        }
    }
}

/// One call counted in flight, overall and for its caller, until dropped.
pub(crate) struct CallHold {
    state: Arc<GatewayState>,
    principal: Principal,
}

impl CallHold {
    /// Count local admin work for shutdown without locking out emergency calls.
    fn admin(
        state: &Arc<GatewayState>,
        principal: &Principal,
        request: &AdminRequest,
    ) -> Result<Self, GatewayRefusal> {
        if !principal.is_local_admin() || !emergency(request) {
            return Self::acquire(state, principal);
        }
        state.inflight.fetch_add(1, Ordering::AcqRel);
        Ok(Self {
            state: Arc::clone(state),
            principal: Principal::LocalAdmin,
        })
    }

    /// Admits a call unless the gateway drains or a cap is reached.
    pub(crate) fn acquire(
        state: &Arc<GatewayState>,
        principal: &Principal,
    ) -> Result<Self, GatewayRefusal> {
        let busy = |retry_after_ms| GatewayRefusal::Busy { retry_after_ms };
        if state.draining.load(Ordering::Relaxed) {
            return Err(busy(1000));
        }
        let max = state.config.max_inflight;
        if state
            .inflight
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < max).then_some(current + 1)
            })
            .is_err()
        {
            return Err(busy(1000));
        }
        if !admit_caller(state, principal) {
            state.inflight.fetch_sub(1, Ordering::AcqRel);
            return Err(busy(500));
        }
        Ok(Self {
            state: Arc::clone(state),
            principal: principal.clone(),
        })
    }
}

impl Drop for CallHold {
    fn drop(&mut self) {
        self.state.inflight.fetch_sub(1, Ordering::AcqRel);
        release_caller(&self.state, &self.principal);
    }
}

/// Answers one admin, facts or refresh call for a principal the gateway has
/// already authenticated, counted in flight while it runs.
pub(crate) fn serve_authed(
    state: &Arc<GatewayState>,
    principal: &Principal,
    record: Option<&CallerRecord>,
    (version, endpoint): (u16, Endpoint),
    body: &[u8],
    started: std::time::Instant,
) -> Result<Vec<u8>, GatewayRefusal> {
    if endpoint == Endpoint::Admin {
        return admin(state, principal, record, version, body, started);
    }
    let scopes = record.map(|record| &record.scopes);
    let _hold = CallHold::acquire(state, principal)?;
    if let Some(blocked) = killed(state, principal) {
        audit(
            state,
            &principal.audit_name(),
            "killed",
            None,
            Some(blocked.code()),
            started,
        );
        return Err(blocked);
    }
    match endpoint {
        Endpoint::Facts => facts(state, principal, scopes, body, started),
        Endpoint::Refresh => refresh(state, principal, scopes, body, started),
        _ => Err(GatewayRefusal::EnvelopeInvalid {}),
    }
}

fn admit_caller(state: &GatewayState, principal: &Principal) -> bool {
    let Principal::Caller(id) = principal else {
        return true;
    };
    let mut inflight = lock(&state.caller_inflight);
    let count = inflight.entry(id.as_str().to_owned()).or_insert(0);
    if *count >= state.config.max_inflight_per_caller {
        return false;
    }
    *count += 1;
    true
}

fn release_caller(state: &GatewayState, principal: &Principal) {
    let Principal::Caller(id) = principal else {
        return;
    };
    let mut inflight = lock(&state.caller_inflight);
    if let Some(count) = inflight.get_mut(id.as_str()) {
        *count = count.saturating_sub(1);
    }
}

fn admin(
    state: &Arc<GatewayState>,
    principal: &Principal,
    record: Option<&CallerRecord>,
    version: u16,
    body: &[u8],
    started: std::time::Instant,
) -> Result<Vec<u8>, GatewayRefusal> {
    let call: AdminRequest = decode(body)?;
    if version < 4 && since_v4(&call) {
        return Err(GatewayRefusal::EnvelopeInvalid {});
    }
    let scopes = record.map(|record| &record.scopes);
    let _hold = CallHold::admin(state, principal, &call)?;
    let verb = admin_verb(&call);
    // Resolve pending-login attempt ownership and account before scope & flag
    // checks so cross-caller hijack and account-disable bypass are impossible.
    let deadline = started + super::worker::WORKER_WAIT;
    let attempt_meta = match &call {
        AdminRequest::LoginComplete { attempt, .. }
        | AdminRequest::LoginPoll { attempt }
        | AdminRequest::LoginCancel { attempt } => {
            match state.accounts.attempt_info(deadline, attempt) {
                Ok(info) => info,
                Err(refusal) => {
                    audit(
                        state,
                        &principal.audit_name(),
                        verb,
                        None,
                        refusal_name(&refusal).as_deref(),
                        started,
                    );
                    return encode(&refused_admin(refusal));
                }
            }
        }
        _ => None,
    };
    let account =
        admin_account(&call).or_else(|| attempt_meta.as_ref().map(|(_, account)| account.clone()));
    let deny = |account: Option<&GatewayAccount>, refusal: GatewayRefusal| {
        let name = principal.audit_name();
        audit(state, &name, verb, account, Some(refusal.code()), started);
        Err(refusal)
    };
    if !principal.is_local_admin() && local_only(&call) {
        audit(
            state,
            &principal.audit_name(),
            verb,
            account.as_ref(),
            Some("local_admin_required"),
            started,
        );
        return encode(&AdminResponse::Refused {
            refusal: AdminRefusal::LocalAdminRequired {},
        });
    }
    if let Err(refusal) = permit(state, principal, scopes, &call, attempt_meta.as_ref()) {
        return deny(account.as_ref(), refusal);
    }
    let response = match call {
        AdminRequest::CallerAdd {
            caller,
            scopes,
            sources,
        } => caller_add(state, &caller, &scopes, &sources),
        AdminRequest::CallerList {} => caller_list(state, version),
        AdminRequest::CallerRotate { caller } => caller_rotate(state, &caller),
        AdminRequest::CallerLogin { caller, accounts } => caller_login(state, caller, accounts),
        AdminRequest::CallerRemove { caller } => caller_remove(state, &caller),
        AdminRequest::Disable { target, cut } => disable(state, &target, cut),
        AdminRequest::Enable { target } => enable(state, &target),
        AdminRequest::Drain {} => {
            state.draining.store(true, Ordering::Relaxed);
            state.account_limit.drain();
            state.shutdown.notify_one();
            AdminResponse::Draining {}
        }
        other => {
            let (held, owner, record) = (Arc::clone(state), principal.clone(), record.cloned());
            // Asked right before the call takes effect, so that what is
            // withdrawn later finds the login in the book.
            let permitted = move |call: &AdminRequest| {
                let scopes = record.map(|record| scopes_now(&held, &record, call));
                let scopes = scopes.transpose()?;
                permit(&held, &owner, scopes.as_ref(), call, attempt_meta.as_ref())?;
                Ok(scopes)
            };
            let answer = state.accounts.call(deadline, principal, other, permitted);
            match answer {
                // A report names no account, so each row is asked here.
                Ok(AdminResponse::LoginReport { mut logins }) => {
                    logins.retain(|row| blocked(state, principal, Some(&row.account)).is_none());
                    AdminResponse::LoginReport { logins }
                }
                Ok(response) => filter_admin_response(principal, scopes, response),
                Err(refusal) => return deny(account.as_ref(), refusal),
            }
        }
    };
    let error = match &response {
        AdminResponse::Refused { refusal } => refusal_name(refusal),
        _ => None,
    };
    audit(
        state,
        &principal.audit_name(),
        verb,
        account.as_ref(),
        error.as_deref(),
        started,
    );
    encode(&response)
}

fn filter_admin_response(
    principal: &Principal,
    scopes: Option<&ScopeSet>,
    response: AdminResponse,
) -> AdminResponse {
    if principal.is_local_admin() {
        return response;
    }
    match response {
        AdminResponse::Accounts { accounts } => AdminResponse::Accounts {
            accounts: accounts
                .into_iter()
                .filter(|account| scopes.is_some_and(|set| set.allows(Capability::Relay, account)))
                .collect(),
        },
        AdminResponse::Status { rows } => AdminResponse::Status {
            rows: rows
                .into_iter()
                .filter(|row| {
                    scopes.is_some_and(|set| set.allows(Capability::Relay, &row.facts.account))
                })
                .collect(),
        },
        other => other,
    }
}

fn facts(
    state: &GatewayState,
    principal: &Principal,
    scopes: Option<&ScopeSet>,
    body: &[u8],
    started: std::time::Instant,
) -> Result<Vec<u8>, GatewayRefusal> {
    let FactsRequest { accounts } = decode(body)?;
    if accounts.len() > call::MAX_FACTS_ACCOUNTS {
        return Err(GatewayRefusal::LimitExceeded {});
    }
    if let Some(refusal) = accounts_scope(principal, scopes, Capability::Relay, &accounts) {
        return Err(refusal);
    }
    if let Some(refusal) = accounts
        .iter()
        .find_map(|account| blocked(state, principal, Some(account)))
    {
        return Err(refusal);
    }
    let result = state.accounts.facts(&accounts);
    let error = result.as_ref().err().map(GatewayRefusal::code);
    audit(
        state,
        &principal.audit_name(),
        "facts",
        None,
        error,
        started,
    );
    encode(&FactsReply { facts: result? })
}

fn refresh(
    state: &GatewayState,
    principal: &Principal,
    scopes: Option<&ScopeSet>,
    body: &[u8],
    started: std::time::Instant,
) -> Result<Vec<u8>, GatewayRefusal> {
    let call: RefreshRequest = decode(body)?;
    if let Some(refusal) = accounts_scope(
        principal,
        scopes,
        Capability::Relay,
        std::slice::from_ref(&call.account),
    ) {
        return Err(refusal);
    }
    if let Some(refusal) = blocked(state, principal, Some(&call.account)) {
        return Err(refusal);
    }
    let result = state.accounts.refresh(&call);
    let error = result.as_ref().err().map(GatewayRefusal::code);
    let caller = principal.audit_name();
    audit(
        state,
        &caller,
        "refresh",
        Some(&call.account),
        error,
        started,
    );
    encode(&RefreshReply { facts: result? })
}

fn admin_scope(
    principal: &Principal,
    scopes: Option<&ScopeSet>,
    request: &AdminRequest,
) -> Option<GatewayRefusal> {
    if principal.is_local_admin() {
        return None;
    }
    let Some(scopes) = scopes else {
        return Some(GatewayRefusal::ScopeDenied {});
    };
    let relay = |accounts| accounts_scope(principal, Some(scopes), Capability::Relay, accounts);
    match request {
        AdminRequest::List {} => any_scope(scopes, Capability::Relay),
        AdminRequest::Status { accounts } if accounts.is_empty() => {
            any_scope(scopes, Capability::Relay)
        }
        AdminRequest::Status { accounts } => relay(accounts),
        AdminRequest::Allowance { account } => relay(std::slice::from_ref(account)),
        AdminRequest::CallerAdd { .. }
        | AdminRequest::CallerList {}
        | AdminRequest::CallerRotate { .. }
        | AdminRequest::CallerLogin { .. }
        | AdminRequest::CallerRemove { .. }
        | AdminRequest::Enable { .. }
        | AdminRequest::Drain {} => None,
        AdminRequest::Disable { target, .. } => disable_scope(principal, scopes, target),
        AdminRequest::KeySet { account, .. }
        | AdminRequest::KeyClear { account }
        | AdminRequest::Logout { account, .. }
        | AdminRequest::Refresh { account }
        | AdminRequest::Remove { account } => {
            (!scopes.allows(Capability::Admin, account)).then_some(GatewayRefusal::ScopeDenied {})
        }
        AdminRequest::LoginOffer { account } | AdminRequest::LoginStart { account, .. } => {
            (!login_allowed(scopes, account)).then_some(GatewayRefusal::ScopeDenied {})
        }
        // The attempt's own account is checked once it is known.
        AdminRequest::LoginComplete { .. }
        | AdminRequest::LoginPoll { .. }
        | AdminRequest::LoginCancel { .. }
        | AdminRequest::LoginReport {} => {
            any_scope(scopes, Capability::Login).and(any_scope(scopes, Capability::Admin))
        }
    }
}

/// Whether `request` is one that protocol 4 added.
fn since_v4(request: &AdminRequest) -> bool {
    match request {
        AdminRequest::LoginOffer { .. }
        | AdminRequest::LoginReport {}
        | AdminRequest::CallerLogin { .. } => true,
        AdminRequest::CallerAdd { scopes, .. } => scopes.without_login() != *scopes,
        _ => false,
    }
}

/// Whether `scopes` permit signing in to `account`.
pub(crate) fn login_allowed(scopes: &ScopeSet, account: &GatewayAccount) -> bool {
    scopes.allows(Capability::Login, account) || scopes.allows(Capability::Admin, account)
}

/// Refuses `call` unless `principal` may make it with `scopes`: the kill
/// switch, then the verb's scope, then whose `attempt` it is, then the
/// account's flag. A call for the account worker is asked twice, when it is
/// admitted and when its turn comes.
pub(crate) fn permit(
    state: &GatewayState,
    principal: &Principal,
    scopes: Option<&ScopeSet>,
    call: &AdminRequest,
    attempt: Option<&(Principal, GatewayAccount)>,
) -> Result<(), GatewayRefusal> {
    let exempt = admin_exempt(principal, call);
    if let Some(blocked) = killed(state, principal).filter(|_| !exempt) {
        return Err(blocked);
    }
    if let Some(refusal) = admin_scope(principal, scopes, call) {
        return Err(refusal);
    }
    if let Some((owner, account)) = attempt {
        let scope_ok =
            principal.is_local_admin() || scopes.is_some_and(|set| login_allowed(set, account));
        if owner != principal || !scope_ok {
            return Err(GatewayRefusal::ScopeDenied {});
        }
    }
    // A flag verb names its target; that account's flag does not block it.
    let flag_verb = matches!(
        call,
        AdminRequest::Disable { .. } | AdminRequest::Enable { .. }
    );
    let account = admin_account(call).or_else(|| attempt.map(|(_, account)| account.clone()));
    account
        .filter(|_| !exempt && !flag_verb)
        .and_then(|account| blocked(state, principal, Some(&account)))
        .map_or(Ok(()), Err)
}

/// The scopes `call` runs with now, when it was admitted with `record`.
fn scopes_now(
    state: &GatewayState,
    record: &CallerRecord,
    call: &AdminRequest,
) -> Result<ScopeSet, GatewayRefusal> {
    let starts = matches!(call, AdminRequest::LoginStart { .. });
    lock(&state.callers)
        .scopes_now(record, starts)
        .cloned()
        .ok_or(GatewayRefusal::ScopeDenied {})
}

/// Ends the pending logins of callers that `ends` names. A device login would
/// otherwise complete by itself. It does not wait for the account worker,
/// which must not delay a kill switch, so `ends` holds what was withdrawn and
/// never asks for the state: that may be another one when the worker gets to
/// it. Call it under the lock of what changed, to keep the order of changes.
fn end_logins(
    state: &GatewayState,
    ends: impl Fn(&CallerId, &GatewayAccount) -> bool + Send + 'static,
) {
    state.accounts.post(move |accounts| {
        accounts.retain_logins(|owner, account| match owner {
            Principal::LocalAdmin => true,
            Principal::Caller(caller) => !ends(caller, account),
        });
    });
}

/// Ends the pending logins that `caller` may not finish with what it holds
/// now, whether or not its last change was reported as saved.
fn end_withdrawn_logins(state: &GatewayState, callers: &Callers, caller: &CallerId) {
    let left = callers.scopes(caller).cloned();
    let caller = caller.clone();
    end_logins(state, move |owner, account| {
        *owner == caller
            && !left
                .as_ref()
                .is_some_and(|scopes| login_allowed(scopes, account))
    });
}

/// Refuses unless some scope grants `capability`, on any account.
fn any_scope(scopes: &ScopeSet, capability: Capability) -> Option<GatewayRefusal> {
    let granted = scopes
        .scopes()
        .iter()
        .any(|scope| scope.capability == capability);
    (!granted).then_some(GatewayRefusal::ScopeDenied {})
}

fn disable_scope(
    principal: &Principal,
    scopes: &ScopeSet,
    target: &DisableTarget,
) -> Option<GatewayRefusal> {
    let has_any_admin = scopes.scopes().iter().any(|scope| {
        scope.capability == Capability::Admin && matches!(scope.accounts, AccountGlob::Any)
    });
    match target {
        DisableTarget::Account { account } if scopes.allows(Capability::Admin, account) => None,
        DisableTarget::All {} if has_any_admin => None,
        DisableTarget::Caller { caller }
            if has_any_admin
                || (scopes
                    .scopes()
                    .iter()
                    .any(|scope| scope.capability == Capability::Admin)
                    && matches!(principal, Principal::Caller(self_id) if self_id == caller)) =>
        {
            None
        }
        _ => Some(GatewayRefusal::ScopeDenied {}),
    }
}

fn accounts_scope(
    principal: &Principal,
    scopes: Option<&ScopeSet>,
    capability: Capability,
    accounts: &[GatewayAccount],
) -> Option<GatewayRefusal> {
    if principal.is_local_admin() {
        return None;
    }
    let Some(scopes) = scopes else {
        return Some(GatewayRefusal::ScopeDenied {});
    };
    if accounts
        .iter()
        .all(|account| scopes.allows(capability, account))
    {
        None
    } else {
        Some(GatewayRefusal::ScopeDenied {})
    }
}

/// The local administrator's verbs that a kill switch never blocks: without
/// them a global disable could not be cleared, tightened with `--cut`, or the
/// service drained.
/// Relays, facts and refresh stay blocked for everyone.
fn admin_exempt(principal: &Principal, request: &AdminRequest) -> bool {
    principal.is_local_admin()
        && (emergency(request) || matches!(request, AdminRequest::CallerList {}))
}

pub(crate) fn emergency(request: &AdminRequest) -> bool {
    matches!(
        request,
        AdminRequest::Enable { .. }
            | AdminRequest::Disable { .. }
            | AdminRequest::Drain {}
            | AdminRequest::Status { .. }
    )
}

/// A global or per-caller kill switch applies to every call, including
/// versions, except the local administrator's exempt admin verbs.
pub(crate) fn killed(state: &GatewayState, principal: &Principal) -> Option<GatewayRefusal> {
    blocked(state, principal, None)
}

/// The kill switch's refusal, then `account`'s flag's, read under one lock.
fn blocked(
    state: &GatewayState,
    principal: &Principal,
    account: Option<&GatewayAccount>,
) -> Option<GatewayRefusal> {
    let flags = lock(&state.flags);
    if flags.disabled_all() {
        return Some(GatewayRefusal::GatewayDisabled {});
    }
    if let Principal::Caller(id) = principal
        && flags.caller_disabled(id)
    {
        return Some(GatewayRefusal::ScopeDenied {});
    }
    account
        .filter(|account| flags.account_disabled(account))
        .map(|_| GatewayRefusal::AccountDisabled {})
}

/// Locks `mutex`, taking over a guard a panicked holder left behind.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn caller_add(
    state: &GatewayState,
    caller: &CallerId,
    scopes: &ScopeSet,
    sources: &[SourceNet],
) -> AdminResponse {
    let mut callers = lock(&state.callers);
    match callers.add(caller.clone(), scopes.clone(), sources.to_vec()) {
        Ok(key) => issued(caller.clone(), &key.expose()),
        Err(CallerError::Exists) => refused_admin(AdminRefusal::CallerExists {}),
        Err(CallerError::Malformed(message)) if message.contains("source") => {
            refused_admin(AdminRefusal::ProviderRejected {})
        }
        Err(error) => caller_refusal(error),
    }
}

fn caller_refusal(error: CallerError) -> AdminResponse {
    refused_admin(match error {
        CallerError::Unknown => AdminRefusal::CallerUnknown {},
        CallerError::ScopeLimit => AdminRefusal::ScopeLimit {},
        CallerError::Write(WriteError::Published(_)) => AdminRefusal::OutcomeUnknown {},
        _ => AdminRefusal::Unavailable {},
    })
}

fn caller_list(state: &GatewayState, version: u16) -> AdminResponse {
    AdminResponse::Callers {
        callers: lock(&state.callers).rows(version),
    }
}

/// A key may be replaced because it leaked, so the logins of whoever had it end
/// too.
fn caller_rotate(state: &GatewayState, caller: &CallerId) -> AdminResponse {
    let mut callers = lock(&state.callers);
    let rotated = callers.rotate(caller);
    if matches!(
        rotated,
        Ok(_) | Err(CallerError::Write(WriteError::Published(_)))
    ) {
        let rotated = caller.clone();
        end_logins(state, move |owner, _| *owner == rotated);
    }
    match rotated {
        Ok(key) => issued(caller.clone(), &key.expose()),
        Err(error) => caller_refusal(error),
    }
}

fn caller_login(
    state: &GatewayState,
    caller: CallerId,
    accounts: Vec<AccountGlob>,
) -> AdminResponse {
    let mut callers = lock(&state.callers);
    let changed = callers.set_login(&caller, accounts);
    end_withdrawn_logins(state, &callers, &caller);
    match changed {
        Ok(scopes) => AdminResponse::CallerChanged { caller, scopes },
        Err(error) => caller_refusal(error),
    }
}

fn caller_remove(state: &GatewayState, caller: &CallerId) -> AdminResponse {
    let mut callers = lock(&state.callers);
    let removed = callers.remove(caller);
    end_withdrawn_logins(state, &callers, caller);
    match removed {
        Ok(()) => AdminResponse::CallerRemoved {
            caller: caller.clone(),
        },
        Err(error) => caller_refusal(error),
    }
}

/// Sets the flag; with `cut`, also ends every matching relay in flight.
/// The flag takes effect first, so a relay that starts after the cut is
/// refused rather than missed.
fn disable(state: &GatewayState, target: &DisableTarget, cut: bool) -> AdminResponse {
    let saved = {
        let mut flags = lock(&state.flags);
        // What was stopped already is not withdrawn again.
        let stopped = match target {
            DisableTarget::All {} => flags.disabled_all(),
            DisableTarget::Account { account } => flags.account_disabled(account),
            DisableTarget::Caller { caller } => flags.caller_disabled(caller),
        };
        let saved = match target {
            DisableTarget::All {} => flags.disable_all(),
            DisableTarget::Account { account } => flags.disable_account(account.clone()),
            DisableTarget::Caller { caller } => flags.disable_caller(caller.clone()),
        };
        if !stopped {
            lock(&state.callers).note_stopped(target);
        }
        let target = target.clone();
        end_logins(state, move |owner, on| match &target {
            DisableTarget::All {} => true,
            DisableTarget::Account { account } => on == account,
            DisableTarget::Caller { caller } => owner == caller,
        });
        saved
    };
    if cut {
        for relay in lock(&state.relays)
            .values()
            .filter(|relay| relay.matches(target))
        {
            relay.token.cancel();
        }
    }
    match saved {
        Ok(()) => AdminResponse::Disabled {},
        Err(_) => refused_admin(AdminRefusal::OutcomeUnknown {}),
    }
}

fn enable(state: &GatewayState, target: &DisableTarget) -> AdminResponse {
    let mut flags = lock(&state.flags);
    let saved = match target {
        DisableTarget::All {} => flags.enable_all(),
        DisableTarget::Account { account } => flags.enable_account(account),
        DisableTarget::Caller { caller } => flags.enable_caller(caller),
    };
    match saved {
        Ok(()) => AdminResponse::Enabled {},
        Err(WriteError::Published(_)) => refused_admin(AdminRefusal::OutcomeUnknown {}),
        Err(WriteError::Refused(_)) => refused_admin(AdminRefusal::Unavailable {}),
    }
}

fn issued(caller: CallerId, key: &str) -> AdminResponse {
    let Ok(key) = SecretText::new(zeroize::Zeroizing::new(key.to_owned())) else {
        return refused_admin(AdminRefusal::Unavailable {});
    };
    AdminResponse::CallerKeyIssued { caller, key }
}

fn refused_admin(refusal: AdminRefusal) -> AdminResponse {
    AdminResponse::Refused { refusal }
}

/// One call body, refused as the relay server refuses a bad envelope.
pub(crate) fn decode<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, GatewayRefusal> {
    call::decode(body).map_err(|error| match error {
        CallError::TooLarge => GatewayRefusal::LimitExceeded {},
        CallError::Json | CallError::Encode => GatewayRefusal::EnvelopeInvalid {},
    })
}

pub(crate) fn encode(value: &impl serde::Serialize) -> Result<Vec<u8>, GatewayRefusal> {
    call::encode(value).map_err(|_| GatewayRefusal::Internal {})
}

pub(crate) fn gate_relay(
    state: &GatewayState,
    principal: &Principal,
    scopes: Option<&ScopeSet>,
    account: &GatewayAccount,
) -> Result<(), GatewayRefusal> {
    if let Some(refusal) = killed(state, principal) {
        return Err(refusal);
    }
    if let Some(refusal) = accounts_scope(
        principal,
        scopes,
        Capability::Relay,
        std::slice::from_ref(account),
    ) {
        return Err(refusal);
    }
    blocked(state, principal, Some(account)).map_or(Ok(()), Err)
}

pub(crate) fn audit(
    state: &GatewayState,
    caller: &str,
    verb: &str,
    account: Option<&GatewayAccount>,
    gateway_error: Option<&str>,
    started: std::time::Instant,
) {
    state.audit.record(&AuditEvent {
        ts: super::audit::stamp(),
        instance: state.instance.as_str().to_owned(),
        caller: caller.to_owned(),
        verb: verb.to_owned(),
        account: account.map(ToString::to_string),
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        gateway_error: gateway_error.map(str::to_owned),
        ..AuditEvent::default()
    });
}

fn admin_verb(request: &AdminRequest) -> &'static str {
    match request {
        AdminRequest::List {} => "list",
        AdminRequest::Status { .. } => "status",
        AdminRequest::KeySet { .. } => "key_set",
        AdminRequest::KeyClear { .. } => "key_clear",
        AdminRequest::Logout { .. } => "logout",
        AdminRequest::Refresh { .. } => "refresh",
        AdminRequest::Remove { .. } => "remove",
        AdminRequest::LoginOffer { .. } => "login_offer",
        AdminRequest::LoginReport {} => "login_report",
        AdminRequest::LoginStart { .. } => "login_start",
        AdminRequest::LoginComplete { .. } => "login_complete",
        AdminRequest::LoginPoll { .. } => "login_poll",
        AdminRequest::LoginCancel { .. } => "login_cancel",
        AdminRequest::Allowance { .. } => "allowance",
        AdminRequest::Disable { .. } => "disable",
        AdminRequest::Enable { .. } => "enable",
        AdminRequest::CallerAdd { .. } => "caller_add",
        AdminRequest::CallerList {} => "caller_list",
        AdminRequest::CallerRotate { .. } => "caller_rotate",
        AdminRequest::CallerLogin { .. } => "caller_login",
        AdminRequest::CallerRemove { .. } => "caller_remove",
        AdminRequest::Drain {} => "drain",
    }
}

fn admin_account(request: &AdminRequest) -> Option<GatewayAccount> {
    match request {
        AdminRequest::KeySet { account, .. }
        | AdminRequest::KeyClear { account }
        | AdminRequest::Logout { account, .. }
        | AdminRequest::Refresh { account }
        | AdminRequest::Remove { account }
        | AdminRequest::LoginOffer { account }
        | AdminRequest::LoginStart { account, .. }
        | AdminRequest::Allowance { account } => Some(account.clone()),
        AdminRequest::Disable {
            target: DisableTarget::Account { account },
            ..
        }
        | AdminRequest::Enable {
            target: DisableTarget::Account { account },
        } => Some(account.clone()),
        _ => None,
    }
}

fn local_only(request: &AdminRequest) -> bool {
    matches!(
        request,
        AdminRequest::CallerAdd { .. }
            | AdminRequest::CallerList {}
            | AdminRequest::CallerRotate { .. }
            | AdminRequest::CallerLogin { .. }
            | AdminRequest::CallerRemove { .. }
            | AdminRequest::Enable { .. }
            | AdminRequest::Drain {}
    )
}

/// The refusal's wire `reason`, which the audit records.
pub(crate) fn refusal_name(refusal: &AdminRefusal) -> Option<String> {
    let value = serde_json::to_value(refusal).ok()?;
    Some(value.get("reason")?.as_str()?.to_owned())
}
