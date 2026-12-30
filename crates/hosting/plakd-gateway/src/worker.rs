//! The account worker: one thread that owns [`GatewayAccounts`] and its
//! executor, and runs the admin, facts and refresh calls the gateway hands it
//! one at a time. Caller keys, the kill switch and drain stay in the gateway;
//! it is their only writer.

use std::io::Write as _;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Mutex, Once, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use plakous::gateway::protocol::admin::{AdminRefusal, AdminRequest, AdminResponse};
use plakous::gateway::protocol::facts::{AccountFacts, RefreshRequest};
use plakous::gateway::protocol::refusal::GatewayRefusal;
use plakous::gateway::protocol::scope::ScopeSet;
use plakous::gateway::protocol::{GatewayAccount, UuidText};

use crate::accounts::GatewayAccounts;
use crate::auth::Principal;
use crate::holder::HolderLock;

type Call = Box<dyn FnOnce(&mut GatewayAccounts) + Send>;
type CallQueue = Arc<Mutex<Option<mpsc::Sender<Call>>>>;
// Leave room for a deferred provider reply within the client's 30-second wait.
pub(crate) const WORKER_WAIT: Duration = Duration::from_secs(8);

/// Hands calls to the account worker thread.
pub(crate) struct AccountWorker {
    calls: CallQueue,
}

/// The worker thread, closed and joined when the service stops.
pub(crate) struct AccountThread {
    calls: CallQueue,
    thread: JoinHandle<()>,
}

impl AccountWorker {
    /// Starts the thread; it holds `lock` until it exits.
    pub(crate) fn start(
        accounts: GatewayAccounts,
        lock: Arc<HolderLock>,
    ) -> std::io::Result<(Self, AccountThread)> {
        redact_worker_panics();
        let (sender, receiver) = mpsc::channel::<Call>();
        let calls = Arc::new(Mutex::new(Some(sender)));
        // Tokio's spawn_blocking still enters a runtime. The synchronous
        // application edge owns its own executor and must run outside it.
        let thread = thread::Builder::new()
            .name("gateway-accounts".to_owned())
            .stack_size(plakous::agent::RUNTIME_EXECUTOR_STACK_BYTES)
            .spawn(move || {
                let _hold = lock;
                let mut accounts = accounts;
                for call in receiver {
                    IN_WORKER_CALL.with(|active| active.set(true));
                    if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| {
                        call(&mut accounts);
                    })) {
                        // Dropping the reply sender already refused this call.
                        // A custom panic payload may itself panic on drop.
                        if let Err(nested) = panic::catch_unwind(AssertUnwindSafe(|| drop(payload)))
                        {
                            std::mem::forget(nested);
                        }
                        let _ = writeln!(std::io::stderr(), "gateway account call panicked");
                    }
                    IN_WORKER_CALL.with(|active| active.set(false));
                }
            })?;
        Ok((
            Self {
                calls: Arc::clone(&calls),
            },
            AccountThread { calls, thread },
        ))
    }

    /// Runs `operation` on the worker; `None` once the worker closed or the
    /// call panicked or exceeded its deadline.
    pub(crate) fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut GatewayAccounts) -> T + Send + 'static,
    ) -> Option<T> {
        self.run_until(Instant::now() + WORKER_WAIT, operation).ok()
    }

    /// Hands `operation` to the worker without waiting for it.
    pub(crate) fn post(&self, operation: impl FnOnce(&mut GatewayAccounts) + Send + 'static) {
        let calls = crate::dispatch::lock(&self.calls);
        if let Some(calls) = calls.as_ref() {
            let _ = calls.send(Box::new(operation));
        }
    }

    fn run_until<T: Send + 'static>(
        &self,
        deadline: Instant,
        operation: impl FnOnce(&mut GatewayAccounts) -> T + Send + 'static,
    ) -> Result<T, AdminRefusal> {
        let (reply, result) = mpsc::sync_channel(1);
        self.calls
            .lock()
            .map_err(|_| AdminRefusal::Unavailable {})?
            .as_ref()
            .ok_or(AdminRefusal::Unavailable {})?
            .send(Box::new(move |accounts| {
                if Instant::now() < deadline {
                    let _ = reply.send(operation(accounts));
                }
            }))
            .map_err(|_| AdminRefusal::Unavailable {})?;
        result
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                // A mutation may already have started on the worker.
                mpsc::RecvTimeoutError::Timeout => AdminRefusal::OutcomeUnknown {},
                mpsc::RecvTimeoutError::Disconnected => AdminRefusal::Unavailable {},
            })
    }

    /// Runs `request` with the scopes that `permitted` gives it when its turn
    /// comes, unless that refuses it: what `caller` may do can change while it
    /// waits.
    pub(crate) fn call(
        &self,
        deadline: Instant,
        caller: &Principal,
        request: AdminRequest,
        permitted: impl FnOnce(&AdminRequest) -> Result<Option<ScopeSet>, GatewayRefusal>
        + Send
        + 'static,
    ) -> Result<AdminResponse, GatewayRefusal> {
        let caller = caller.clone();
        let ran = self.run_until(deadline, move |accounts| {
            let scopes = permitted(&request)?;
            Ok(accounts.call(&caller, scopes.as_ref(), request))
        });
        match ran {
            Ok(reply) => reply.map(crate::accounts::AccountReply::wait),
            Err(refusal) => Ok(AdminResponse::Refused { refusal }),
        }
    }

    pub(crate) fn attempt_info(
        &self,
        deadline: Instant,
        attempt: &UuidText,
    ) -> Result<Option<(Principal, GatewayAccount)>, AdminRefusal> {
        let attempt = attempt.clone();
        self.run_until(deadline, move |accounts| accounts.attempt_info(&attempt))
    }

    pub(crate) fn facts(
        &self,
        accounts: &[GatewayAccount],
    ) -> Result<Vec<AccountFacts>, GatewayRefusal> {
        let requested = accounts.to_vec();
        self.run(move |accounts| accounts.facts(&requested))
            .ok_or(GatewayRefusal::Internal {})?
    }

    pub(crate) fn refresh(&self, request: &RefreshRequest) -> Result<AccountFacts, GatewayRefusal> {
        let request = request.clone();
        self.run(move |accounts| accounts.refresh(&request))
            .ok_or(GatewayRefusal::Internal {})?
    }
}

impl AccountThread {
    pub(crate) fn close(&self) {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    pub(crate) fn join_until(self, deadline: Instant) -> bool {
        while !self.thread.is_finished() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
        let _ = self.thread.join();
        true
    }
}

thread_local! {
    static IN_WORKER_CALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A panic on the worker may carry account data: its message is not printed.
fn redact_worker_panics() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if !IN_WORKER_CALL
                .try_with(std::cell::Cell::get)
                .unwrap_or(false)
            {
                previous(info);
            }
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_lookup_cannot_dispatch_a_disabled_login() {
        use crate::dispatch::{decode, encode, serve_authed};
        use plakous::gateway::protocol::{Endpoint, SecretText};

        let (_dir, home) = crate::tests::home();
        let state = crate::tests::state_for(&home);
        let account = GatewayAccount::new("claude").unwrap();
        let seeded = account.clone();
        let id = state
            .accounts
            .run(move |accounts| accounts.seed_login(Principal::LocalAdmin, seeded))
            .unwrap();
        state
            .flags
            .lock()
            .unwrap()
            .disable_account(account.clone())
            .unwrap();
        let (release, wait) = mpsc::channel();
        state
            .accounts
            .calls
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(Box::new(move |_| wait.recv().unwrap()))
            .unwrap();
        for request in [
            AdminRequest::LoginCancel {
                attempt: id.clone(),
            },
            AdminRequest::LoginComplete {
                attempt: id.clone(),
                pasted: SecretText::new(zeroize::Zeroizing::new("fixture".to_owned())).unwrap(),
            },
        ] {
            let response = serve_authed(
                &state,
                &Principal::LocalAdmin,
                None,
                (4, Endpoint::Admin),
                &encode(&request).unwrap(),
                Instant::now().checked_sub(WORKER_WAIT).unwrap(),
            )
            .unwrap();
            assert_eq!(
                decode::<AdminResponse>(&response).unwrap(),
                AdminResponse::Refused {
                    refusal: AdminRefusal::OutcomeUnknown {}
                }
            );
        }
        release.send(()).unwrap();
        assert_eq!(
            state
                .accounts
                .attempt_info(Instant::now() + WORKER_WAIT, &id)
                .unwrap(),
            Some((Principal::LocalAdmin, account))
        );
    }

    #[test]
    fn expired_waiter_does_not_run_a_queued_mutation_later() {
        let (_dir, home) = crate::tests::home();
        let state = crate::tests::state_for(&home);
        let (release, wait) = mpsc::channel();
        let (ran, observed) = mpsc::channel();
        state
            .accounts
            .calls
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(Box::new(move |_| wait.recv().unwrap()))
            .unwrap();
        let result = state
            .accounts
            .run_until(Instant::now(), move |_| ran.send(()).unwrap());
        assert_eq!(result, Err(AdminRefusal::OutcomeUnknown {}));
        release.send(()).unwrap();
        assert_eq!(state.accounts.run(|_| ()), Some(()));
        assert!(observed.try_recv().is_err());
    }

    #[test]
    fn a_panicking_call_refuses_then_the_worker_serves_status() {
        let (_dir, home) = crate::tests::home();
        let (worker, thread) = AccountWorker::start(
            crate::tests::open_accounts(&home),
            Arc::new(HolderLock::vacant()),
        )
        .unwrap();
        assert_eq!(
            worker.run(|_| -> AdminResponse { panic!("fixture panic") }),
            None
        );
        assert!(matches!(
            worker.call(
                Instant::now() + WORKER_WAIT,
                &Principal::LocalAdmin,
                AdminRequest::Status {
                    accounts: Vec::new()
                },
                |_| Ok(None),
            ),
            Ok(AdminResponse::Status { .. })
        ));
        thread.close();
        assert!(thread.join_until(Instant::now() + Duration::from_secs(2)));
        assert_eq!(
            worker.call(
                Instant::now() + WORKER_WAIT,
                &Principal::LocalAdmin,
                AdminRequest::List {},
                |_| Ok(None),
            ),
            Ok(AdminResponse::Refused {
                refusal: AdminRefusal::Unavailable {}
            })
        );
    }
}
