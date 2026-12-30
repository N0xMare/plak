//! The product gateway: callers, scopes, the kill switch and audit around
//! [`LocalCustody`](plakous::gateway::server::LocalCustody). The relay server
//! core dials; this type decides who may ask and records the result.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use plakous::gateway::protocol::Endpoint;
use plakous::gateway::protocol::admin::{AdminRequest, AdminResponse};
use plakous::gateway::protocol::call;
use plakous::gateway::protocol::envelope::RelayEnvelope;
use plakous::gateway::protocol::facts::{FactsReply, FactsRequest, RefreshRequest};
use plakous::gateway::protocol::refusal::GatewayRefusal;
use plakous::gateway::protocol::scope::ScopeSet;
use plakous::gateway::protocol::{GatewayAccount, UuidText};
use plakous::gateway::server::{
    DeliveryEvent, GatewayService, Injection, Peer as ServerPeer, RelayOutcome, RelayRecord,
    ServiceFuture,
};

use super::account_limit::TicketKey;
use super::audit::{AuditEvent, stamp};
use super::auth::{self, Peer, Principal};
use super::callers::CallerRecord;
use super::custody::{self, local_custody};
use super::dispatch::{self, CallHold, GatewayState, decode, encode};
use plakd_accounts::home::AccountHome;

pub(crate) struct ProductGateway {
    state: Arc<GatewayState>,
    home: AccountHome,
    custody: Arc<plakous::gateway::server::LocalCustody>,
}

#[derive(Clone)]
pub(crate) struct Authed {
    started: std::time::Instant,
    principal: Principal,
    record: Option<CallerRecord>,
}

impl Authed {
    fn scopes(&self) -> Option<&ScopeSet> {
        self.record.as_ref().map(|record| &record.scopes)
    }
}

struct RelayCutGuard {
    state: Arc<GatewayState>,
    id: u64,
}

impl Drop for RelayCutGuard {
    fn drop(&mut self) {
        dispatch::lock(&self.state.relays).remove(&self.id);
    }
}

impl ProductGateway {
    pub(crate) fn new(home: &AccountHome, state: Arc<GatewayState>) -> Self {
        let custody = Arc::new(local_custody(
            home,
            state.instance.clone(),
            &state.config.state_root,
            state.config.openai_compat.as_ref(),
            &state.config.mcp,
        ));
        Self {
            state,
            home: home.clone(),
            custody,
        }
    }

    fn custodied(&self, account: &GatewayAccount) -> bool {
        custody::custodied(
            account,
            self.state.config.openai_compat.is_some(),
            &self.state.config.mcp,
        )
    }
}

impl GatewayService for ProductGateway {
    type Principal = Authed;

    fn authenticate(
        &self,
        peer: &ServerPeer,
        key: Option<&[u8]>,
    ) -> Result<Authed, GatewayRefusal> {
        let authed = self.authenticate_control(peer, key)?;
        if !authed.principal.is_local_admin()
            && (self.state.draining.load(Ordering::Relaxed)
                || self.state.inflight.load(Ordering::Relaxed) >= self.state.config.max_inflight)
        {
            return Err(busy(1000));
        }
        Ok(authed)
    }

    fn authenticate_control(
        &self,
        peer: &ServerPeer,
        key: Option<&[u8]>,
    ) -> Result<Authed, GatewayRefusal> {
        let started = std::time::Instant::now();
        let presented = match key {
            Some(bytes) => {
                Some(std::str::from_utf8(bytes).map_err(|_| GatewayRefusal::Unauthenticated {})?)
            }
            None => None,
        };
        let (principal, record) = {
            let callers = dispatch::lock(&self.state.callers);
            let (principal, record) = auth::authenticate_key(&callers, &map_peer(peer), presented)?;
            (principal, record.cloned())
        };
        // Every relay, facts and refresh path checks the switch again; the
        // local administrator's admin calls are decided per verb.
        if !principal.is_local_admin()
            && let Some(refusal) = dispatch::killed(&self.state, &principal)
        {
            return Err(refusal);
        }
        Ok(Authed {
            started,
            principal,
            record,
        })
    }

    fn relay_caller(
        &self,
        principal: &Authed,
        account: &GatewayAccount,
    ) -> Result<String, GatewayRefusal> {
        dispatch::gate_relay(
            &self.state,
            &principal.principal,
            principal.scopes(),
            account,
        )?;
        Ok(match &principal.principal {
            Principal::LocalAdmin => String::new(),
            Principal::Caller(id) => id.as_str().to_owned(),
        })
    }

    fn watch_relay_cut(
        &self,
        principal: &Authed,
        account: &GatewayAccount,
        cut: plakous::gateway::server::CancellationToken,
    ) -> Result<Option<Box<dyn std::any::Any + Send + Sync>>, GatewayRefusal> {
        let id = self.state.next_relay_id.fetch_add(1, Ordering::Relaxed);
        dispatch::lock(&self.state.relays).insert(
            id,
            dispatch::RelayCut {
                principal: principal.principal.clone(),
                account: account.clone(),
                token: cut,
            },
        );
        let guard = RelayCutGuard {
            state: self.state.clone(),
            id,
        };
        self.relay_caller(principal, account)?;
        if self.state.draining.load(Ordering::Relaxed) {
            return Err(busy(1000));
        }
        Ok(Some(Box::new(guard)))
    }

    fn admit_relay(
        &self,
        principal: &Authed,
    ) -> Result<Option<Box<dyn std::any::Any + Send>>, GatewayRefusal> {
        let hold = CallHold::acquire(&self.state, &principal.principal)?;
        Ok(Some(Box::new(hold)))
    }

    fn inject<'a>(
        &'a self,
        principal: &'a Authed,
        version: u16,
        envelope: &'a RelayEnvelope,
    ) -> ServiceFuture<'a, Injection> {
        Box::pin(async move {
            if self.state.draining.load(Ordering::Relaxed) {
                return Err(busy(1000));
            }
            let caller = self.relay_caller(principal, &envelope.account)?;
            // The account's slot is taken before the credential is leased,
            // so a waiting relay holds no lease, and is kept until the relay
            // ends: complete, failed, cut or abandoned.
            let slot = Arc::clone(&self.state.account_limit)
                .acquire(
                    TicketKey {
                        account: envelope.account.clone(),
                        caller,
                        operation: envelope.operation.clone(),
                    },
                    envelope.body_len,
                )
                .await?;
            let injection = self.custody.inject(version, envelope).await?;
            let relay_id = self.state.next_relay_id.fetch_add(1, Ordering::Relaxed);
            let token = plakous::gateway::server::CancellationToken::new();
            dispatch::lock(&self.state.relays).insert(
                relay_id,
                dispatch::RelayCut {
                    principal: principal.principal.clone(),
                    account: envelope.account.clone(),
                    token: token.clone(),
                },
            );
            let cut_guard = RelayCutGuard {
                state: Arc::clone(&self.state),
                id: relay_id,
            };
            // A disable saves its flag before it cuts: one that landed while
            // this relay registered is seen here, so no relay escapes a cut.
            // On refusal, `cut_guard` drops and removes `relay_id`.
            dispatch::gate_relay(
                &self.state,
                &principal.principal,
                principal.scopes(),
                &envelope.account,
            )?;
            Ok(injection
                .cut_by(token)
                .guarded_by(Box::new((cut_guard, slot))))
        })
    }

    fn call<'a>(
        &'a self,
        principal: &'a Authed,
        version: u16,
        endpoint: Endpoint,
        body: &'a [u8],
    ) -> ServiceFuture<'a, Vec<u8>> {
        Box::pin(async move {
            match endpoint {
                Endpoint::Facts => self.facts(principal, version, body).await,
                Endpoint::Refresh => self.refresh(principal, version, body).await,
                Endpoint::Admin => self.admin(principal, version, body).await,
                _ => Err(GatewayRefusal::EnvelopeInvalid {}),
            }
        })
    }

    fn audit(&self, record: RelayRecord) {
        self.state
            .audit
            .record(&relay_event(&self.state, "unknown", &record));
    }

    fn audit_for(&self, principal: &Authed, record: RelayRecord) {
        let caller = principal.principal.audit_name();
        self.state
            .audit
            .record(&relay_event(&self.state, &caller, &record));
    }

    fn audit_delivery(
        &self,
        caller: &str,
        account: &GatewayAccount,
        (operation, attempt): (&UuidText, u32),
        event: DeliveryEvent,
    ) {
        let caller = if caller.is_empty() {
            "local-admin"
        } else {
            caller
        };
        let verb = match event {
            DeliveryEvent::Detach => "relay_detach",
            DeliveryEvent::Reattach => "relay_reattach",
            DeliveryEvent::Cancel => "relay_cancel",
            DeliveryEvent::Expire => "relay_expire",
        };
        self.state.audit.record(&AuditEvent {
            ts: stamp(),
            instance: self.state.instance.as_str().to_owned(),
            caller: caller.to_owned(),
            verb: verb.to_owned(),
            account: Some(account.to_string()),
            operation: Some(operation.as_str().to_owned()),
            attempt: Some(attempt),
            ..AuditEvent::default()
        });
    }
}

impl ProductGateway {
    async fn facts(
        &self,
        principal: &Authed,
        version: u16,
        body: &[u8],
    ) -> Result<Vec<u8>, GatewayRefusal> {
        let FactsRequest { accounts } = decode(body)?;
        if !accounts.iter().any(|account| self.custodied(account)) {
            return self
                .forward(principal, version, Endpoint::Facts, body)
                .await;
        }
        if accounts.len() > call::MAX_FACTS_ACCOUNTS {
            return Err(GatewayRefusal::LimitExceeded {});
        }
        let _hold = CallHold::acquire(&self.state, &principal.principal)?;
        let mut facts = Vec::with_capacity(accounts.len());
        for account in &accounts {
            dispatch::gate_relay(
                &self.state,
                &principal.principal,
                principal.scopes(),
                account,
            )?;
            facts.extend(self.one_facts(version, account).await?);
        }
        self.record(principal, "facts", None, None);
        encode(&FactsReply { facts })
    }

    async fn one_facts(
        &self,
        version: u16,
        account: &GatewayAccount,
    ) -> Result<Vec<plakous::gateway::protocol::facts::AccountFacts>, GatewayRefusal> {
        if self.custodied(account) {
            let reply = self
                .custody
                .facts(
                    version,
                    &FactsRequest {
                        accounts: vec![account.clone()],
                    },
                )
                .await?;
            return Ok(reply.facts);
        }
        let state = Arc::clone(&self.state);
        let account = account.clone();
        tokio::task::spawn_blocking(move || state.accounts.facts(&[account]))
            .await
            .map_err(|_| GatewayRefusal::Internal {})?
    }

    async fn refresh(
        &self,
        principal: &Authed,
        version: u16,
        body: &[u8],
    ) -> Result<Vec<u8>, GatewayRefusal> {
        let request: RefreshRequest = decode(body)?;
        if !self.custodied(&request.account) {
            return self
                .forward(principal, version, Endpoint::Refresh, body)
                .await;
        }
        let hold = CallHold::acquire(&self.state, &principal.principal)?;
        dispatch::gate_relay(
            &self.state,
            &principal.principal,
            principal.scopes(),
            &request.account,
        )?;
        let account = request.account.clone();
        let custody = Arc::clone(&self.custody);
        let reply = claim(
            hold,
            async move { custody.refresh(version, &request).await },
        )
        .await?;
        self.record(principal, "refresh", Some(&account), None);
        encode(&reply)
    }

    async fn admin(
        &self,
        principal: &Authed,
        version: u16,
        body: &[u8],
    ) -> Result<Vec<u8>, GatewayRefusal> {
        // Only a custodied account's refresh and an API-key allowance are
        // answered here; everything else is the account worker's.
        match decode(body) {
            Ok(AdminRequest::Allowance { account }) if custody::custodied_api_key(&account) => {
                self.allowance(principal, &account).await
            }
            Ok(AdminRequest::Refresh { account }) if self.custodied(&account) => {
                self.operator_refresh(principal, version, account).await
            }
            _ => {
                self.forward(principal, version, Endpoint::Admin, body)
                    .await
            }
        }
    }

    async fn operator_refresh(
        &self,
        principal: &Authed,
        version: u16,
        account: GatewayAccount,
    ) -> Result<Vec<u8>, GatewayRefusal> {
        let hold = CallHold::acquire(&self.state, &principal.principal)?;
        let request = AdminRequest::Refresh {
            account: account.clone(),
        };
        let scopes = principal.scopes();
        dispatch::gate_admin(
            &self.state,
            &principal.principal,
            scopes,
            &request,
            &account,
        )?;
        let custody = Arc::clone(&self.custody);
        let claimed = account.clone();
        let facts = claim(hold, async move {
            custody.operator_refresh(version, &claimed).await
        })
        .await?;
        self.record(principal, "refresh", Some(&account), None);
        encode(&AdminResponse::Refreshed {
            facts: Box::new(facts),
        })
    }

    async fn allowance(
        &self,
        principal: &Authed,
        account: &GatewayAccount,
    ) -> Result<Vec<u8>, GatewayRefusal> {
        let _hold = CallHold::acquire(&self.state, &principal.principal)?;
        let request = AdminRequest::Allowance {
            account: account.clone(),
        };
        dispatch::gate_admin(
            &self.state,
            &principal.principal,
            principal.scopes(),
            &request,
            account,
        )?;
        let response = super::allowance::read(&self.home, account).await;
        self.record(principal, "allowance", Some(account), None);
        encode(&response)
    }

    /// Hands a call the account worker answers to the blocking dispatcher.
    async fn forward(
        &self,
        principal: &Authed,
        version: u16,
        endpoint: Endpoint,
        body: &[u8],
    ) -> Result<Vec<u8>, GatewayRefusal> {
        let state = Arc::clone(&self.state);
        let started = principal.started;
        let inner = principal.principal.clone();
        let record = principal.record.clone();
        let body = body.to_vec();
        tokio::task::spawn_blocking(move || {
            let call = (version, endpoint);
            dispatch::serve_authed(&state, &inner, record.as_ref(), call, &body, started)
        })
        .await
        .map_err(|_| GatewayRefusal::Internal {})?
    }

    fn record(
        &self,
        principal: &Authed,
        verb: &str,
        account: Option<&GatewayAccount>,
        gateway_error: Option<&str>,
    ) {
        dispatch::audit(
            &self.state,
            &principal.principal.audit_name(),
            verb,
            account,
            gateway_error,
            principal.started,
        );
    }
}

/// Runs one refresh claim on its own task, counted in flight until it
/// settles: a caller that leaves must not drop a claim mid-exchange, and
/// drain waits for it before the holder lock is released.
async fn claim<T: Send + 'static>(
    hold: CallHold,
    refresh: impl Future<Output = Result<T, GatewayRefusal>> + Send + 'static,
) -> Result<T, GatewayRefusal> {
    tokio::spawn(async move {
        let _hold = hold;
        refresh.await
    })
    .await
    .map_err(|_| GatewayRefusal::Internal {})?
}

#[allow(
    clippy::redundant_closure_for_method_calls,
    reason = "the gateway facade lets audit code read these facts without exposing their HTTP types"
)]
fn relay_event(state: &GatewayState, caller: &str, record: &RelayRecord) -> AuditEvent {
    let (origin, path) = record
        .upstream
        .clone()
        .map_or((None, None), |(origin, path)| (Some(origin), Some(path)));
    AuditEvent {
        ts: stamp(),
        instance: state.instance.as_str().to_owned(),
        caller: caller.to_owned(),
        verb: "relay".to_owned(),
        account: record.account.as_ref().map(ToString::to_string),
        upstream_origin: origin,
        upstream_path: path,
        method: record.method.clone(),
        operation: record
            .operation
            .as_ref()
            .map(|(operation, _)| operation.as_str().to_owned()),
        attempt: record.operation.as_ref().map(|(_, attempt)| *attempt),
        label: record.label.clone(),
        upstream_status: record.upstream_status,
        bytes_up: record.bytes_up,
        bytes_down: record.bytes_down,
        duration_ms: u64::try_from(record.duration.as_millis()).unwrap_or(u64::MAX),
        gateway_error: relay_error(&record.outcome),
        upstream_failure: record
            .upstream_failure
            .map(|failure| super::audit::UpstreamFailure {
                connection_use: failure.connection_use().map(|use_| use_.label()),
                idle_age_ms: failure
                    .idle_age()
                    .map(|age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX)),
                http_version: failure
                    .wire_protocol()
                    .map(|protocol| protocol.http_version()),
                request_body_bytes_written: failure.request_body_bytes_written(),
                error_class: failure.transport_error_class(),
                tls_alert: failure.tls_cause().and_then(|cause| cause.alert()),
                http2_reason: failure.http2_reason(),
            }),
        ..AuditEvent::default()
    }
}

fn relay_error(outcome: &RelayOutcome) -> Option<String> {
    match outcome {
        RelayOutcome::Refused(code) => Some((*code).to_owned()),
        RelayOutcome::Complete => None,
        RelayOutcome::UpstreamFailed(_) => Some("upstream_failed".to_owned()),
        RelayOutcome::Abandoned => Some("abandoned".to_owned()),
        RelayOutcome::Cut => Some("cut".to_owned()),
        RelayOutcome::Cancelled => Some("cancelled".to_owned()),
    }
}

fn map_peer(peer: &ServerPeer) -> Peer {
    match peer {
        ServerPeer::Unix { same_user } => Peer {
            uid_matches: *same_user,
            address: None,
        },
        ServerPeer::Tcp(addr) => Peer {
            uid_matches: false,
            address: Some(addr.ip()),
        },
        ServerPeer::InProcess => Peer {
            uid_matches: true,
            address: None,
        },
    }
}

fn busy(retry_after_ms: u64) -> GatewayRefusal {
    GatewayRefusal::Busy { retry_after_ms }
}
