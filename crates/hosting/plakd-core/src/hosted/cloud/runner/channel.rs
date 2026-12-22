//! Portable hosted runner channel over a platform-supplied relay leg:
//! parses the home's runner pairings, opens relay legs through
//! [`RelayLegOpener`], frames the relay leg protocol ([`Leg`]) and runs the
//! host end of the pinned RFC 7250 TLS 1.3 carrier ([`Carrier`]). Any leg,
//! carrier or backpressure failure closes the channel; nothing is buffered
//! without bound or replayed.

use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};

use futures_util::future::{Either, select};
use plakous::model::Clock;
use plakous::runner::protocol::VersionTriple;
use rustls::sign::CertifiedKey;
use serde::Deserialize;

use super::carrier::{Carrier, printed_public_key, private_key, public_key};
use super::leg::{Leg, Message};
use super::{EFFECT_WINDOW_MS, HELLO_WINDOW_MS, RunnerChannel, RunnerHost, RunnerPin, RunnerRoute};
use crate::hosted::cloud::line::actor::{HostError, LocalFuture};

/// One inbound frame delivered by a [`RelaySocket`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RelayMessage {
    /// A text control message from the relay.
    Text(String),
    /// A binary chunk from the relay.
    Binary(Vec<u8>),
}

/// Keeps a platform socket's listener closures or pump task alive until the
/// channel drops.
pub struct RelayGuard(#[allow(dead_code, reason = "dropped with the channel")] Box<dyn Any>);

impl RelayGuard {
    /// Wraps a platform-owned listener guard.
    #[must_use]
    pub fn new(guard: impl Any + 'static) -> Self {
        Self(Box::new(guard))
    }
}

/// Callback invoked for each inbound frame (or decode error) from a relay leg.
pub type RelayMessageHandler = Box<dyn FnMut(Result<RelayMessage, HostError>)>;
/// Callback invoked once when a relay leg closes.
pub type RelayCloseHandler = Box<dyn FnMut()>;

/// One opened WebSocket or in-process relay leg.
pub trait RelaySocket {
    /// Sends a text control message toward the relay.
    fn send_text(&self, text: &str) -> Result<(), HostError>;
    /// Sends a binary chunk toward the relay.
    fn send_bytes(&self, bytes: &[u8]) -> Result<(), HostError>;
    /// Closes the leg.
    fn close(&self);
    /// Attaches message and close callbacks; the returned [`RelayGuard`]
    /// keeps them alive until the channel drops.
    fn listen(&self, on_message: RelayMessageHandler, on_closed: RelayCloseHandler) -> RelayGuard;
}

/// Platform services for opening and driving relay legs to a paired runner.
pub trait RelayLegOpener {
    /// Opens one relay leg for `(deployment, machine, path)`.
    /// Implementations SHOULD return `Box::new(RunnerBusy(...))` when the
    /// relay or runner has no free slot.
    fn open_leg<'a>(
        &'a self,
        deployment: &'a str,
        machine: &'a str,
        path: &'a str,
    ) -> LocalFuture<'a, Result<Rc<dyn RelaySocket>, HostError>>;
    /// Runs a task on the host's event loop.
    fn spawn(&self, task: LocalFuture<'static, ()>);
    /// Resolves after `ms` milliseconds.
    fn sleep(&self, ms: u64) -> LocalFuture<'static, ()>;
    /// Wall clock for the TLS carrier and nonce fallback.
    fn clock(&self) -> Arc<dyn Clock>;
    /// Reports a carrier or leg failure to the host log.
    fn report(&self, message: &str);
}

/// One proven runner pairing as the deployment configures it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Paired {
    /// The relay route URL exactly as the runner's consent names it.
    relay: String,
    /// The runner's printed public endpoint key.
    runner_key: String,
    /// The runner's stable identity.
    runner_id: String,
    /// The runner's machine identity.
    machine_id: String,
    /// The runner's OS, for the line prompt, when the deployment records it.
    #[serde(default)]
    os: Option<String>,
}

/// The home's runner configuration: its identity, the hosted endpoint key
/// and the proven pairings.
pub struct RunnerConfig {
    home: String,
    key: Option<Arc<CertifiedKey>>,
    runners: HashMap<String, Paired>,
}

fn is_loopback_ws_authority(authority: &str) -> bool {
    let port_ok = |port: &str| {
        !port.is_empty()
            && port.bytes().all(|byte| byte.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|p| p > 0)
    };
    if authority == "127.0.0.1" || authority == "[::1]" {
        return true;
    }
    if let Some(port) = authority.strip_prefix("127.0.0.1:") {
        return port_ok(port);
    }
    if let Some(port) = authority.strip_prefix("[::1]:") {
        return port_ok(port);
    }
    false
}

/// The deployment, machine fingerprint and route path of a relay URL.
///
/// Admits `wss://` relay routes and loopback `ws://127.0.0.1[:port]` /
/// `ws://[::1][:port]` routes for local native hosts (matching
/// `plakd-runner`'s edge uplink policy).
pub(crate) fn route(url: &str, home: &str) -> Option<(String, String, String)> {
    let path = if let Some(rest) = url.strip_prefix("wss://") {
        let (authority, path) = rest.split_once('/')?;
        if authority.is_empty()
            || authority
                .bytes()
                .any(|byte| byte.is_ascii_whitespace() || matches!(byte, b'@' | b'?' | b'#'))
        {
            return None;
        }
        path
    } else {
        let rest = url.strip_prefix("ws://")?;
        let (authority, path) = rest.split_once('/')?;
        if !is_loopback_ws_authority(authority) {
            return None;
        }
        path
    };
    if path.contains(['?', '#']) {
        return None;
    }
    let parts: Vec<_> = path.split('/').collect();
    let ["v1", deployment, machine, routed_home] = parts.as_slice() else {
        return None;
    };
    if *routed_home != home
        || machine.len() != 64
        || !machine
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        || deployment.is_empty()
        || deployment.len() > 63
        || !deployment
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return None;
    }
    Some((
        (*deployment).to_owned(),
        (*machine).to_owned(),
        format!("/{path}"),
    ))
}

impl RunnerConfig {
    /// Parses the deployment configuration. A malformed entry or key leaves
    /// the home without runners: placements then refuse unsent.
    #[must_use]
    pub fn parse(home: &str, key: &str, runners: &str) -> Self {
        let key = (!key.is_empty()).then(|| private_key(key).ok()).flatten();
        let runners = if runners.is_empty() {
            HashMap::new()
        } else {
            serde_json::from_str(runners).unwrap_or_default()
        };
        Self {
            home: home.to_owned(),
            key,
            runners,
        }
    }

    /// Whether a deployment alias still names the machine Home paired.
    pub(crate) fn paired(&self, name: &str, machine: &str) -> bool {
        self.runners
            .get(name)
            .is_some_and(|row| row.machine_id == machine)
    }

    /// The OS the deployment records for runner `name`.
    #[must_use]
    pub fn os(&self, name: &str) -> Option<String> {
        self.runners.get(name).and_then(|paired| paired.os.clone())
    }

    /// The route to the paired runner `name`.
    #[must_use]
    pub fn route(
        &self,
        opener: Rc<dyn RelayLegOpener>,
        version: VersionTriple,
        name: &str,
    ) -> Option<RunnerRoute> {
        let paired = self.runners.get(name)?;
        let key = self.key.clone()?;
        let (deployment, machine, path) = route(&paired.relay, &self.home)?;
        let runner_key = public_key(&paired.runner_key).ok()?;
        let host = RelayHost {
            opener,
            relay: paired.relay.clone(),
            deployment,
            machine: machine.clone(),
            path,
            key,
            runner_key,
        };
        Some(RunnerRoute {
            host: Rc::new(host),
            home: self.home.clone(),
            version,
            machine,
            pin: Some(RunnerPin {
                runner_id: paired.runner_id.clone(),
                machine_id: paired.machine_id.clone(),
            }),
        })
    }
}

/// Opens relay legs to one machine and authenticates them.
pub struct RelayHost {
    opener: Rc<dyn RelayLegOpener>,
    relay: String,
    deployment: String,
    machine: String,
    path: String,
    key: Arc<CertifiedKey>,
    runner_key: Vec<u8>,
}

impl RelayHost {
    /// A host for proving a pairing: the runner key is the candidate.
    ///
    /// # Errors
    /// Refuses a malformed relay URL or key.
    pub fn candidate(
        opener: Rc<dyn RelayLegOpener>,
        home: &str,
        relay: &str,
        key: &str,
        runner_key: &str,
    ) -> Result<(Self, String), HostError> {
        let (deployment, machine, path) =
            route(relay, home).ok_or("relay URL does not name this home's route")?;
        let key = private_key(key)?;
        Ok((
            Self {
                opener,
                relay: relay.to_owned(),
                deployment,
                machine: machine.clone(),
                path,
                key,
                runner_key: public_key(runner_key)?,
            },
            machine,
        ))
    }

    /// The printed public key of the hosted endpoint.
    #[must_use]
    pub fn host_key(&self) -> String {
        printed_public_key(&self.key)
    }
}

impl RunnerHost for RelayHost {
    fn open(&self) -> LocalFuture<'_, Result<Rc<dyn RunnerChannel>, HostError>> {
        Box::pin(async move {
            let carrier = Carrier::host(
                self.key.clone(),
                self.runner_key.clone(),
                &self.relay,
                self.opener.clock(),
            )?;
            let deadline = self.sleep(HELLO_WINDOW_MS);
            let (opened, deadline) = match select(
                self.opener
                    .open_leg(&self.deployment, &self.machine, &self.path),
                deadline,
            )
            .await
            {
                Either::Left(pair) => pair,
                Either::Right(_) => return Err("runner relay timed out".into()),
            };
            let socket = opened?;
            Ok(
                Channel::attach(socket, carrier, deadline, Rc::clone(&self.opener))
                    as Rc<dyn RunnerChannel>,
            )
        })
    }

    fn spawn(&self, task: LocalFuture<'static, ()>) {
        self.opener.spawn(task);
    }

    fn sleep(&self, ms: u64) -> LocalFuture<'static, ()> {
        self.opener.sleep(ms)
    }

    fn nonce(&self) -> String {
        use ring::rand::SecureRandom as _;
        let mut bytes = [0_u8; 8];
        if ring::rand::SystemRandom::new().fill(&mut bytes).is_err() {
            let now = self.opener.clock().now();
            let millis = now
                .seconds()
                .saturating_mul(1_000)
                .saturating_add(u64::from(now.nanoseconds() / 1_000_000));
            bytes = millis.to_be_bytes();
        }
        bytes.iter().fold(String::new(), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        })
    }
}

/// Authenticated bytes held for the link reader.
const INBOX_BYTES: usize = 4 * 1024 * 1024;
/// Plaintext held before it is sealed. A request waits until nothing is
/// unsent ([`RunnerChannel::writable`]), so this is one maximal runner frame
/// and its header, plus room for the small frames sent without waiting
/// (acknowledgements, cancels and preempts). More fails the channel.
const UNSENT_BYTES: usize = plakous::runner::protocol::frame::MAX_FRAME_BYTES + 5 + UNWAITED_BYTES;
/// Room for frames sent beside a queued request without waiting.
const UNWAITED_BYTES: usize = 256 * 1024;
/// Plaintext sealed at a time, as the leg's queue drains.
const SEAL_BYTES: usize = 64 * 1024;
/// Leg queue room one sealed slice needs: TLS adds a header and tag to each
/// record.
const SEALED_BYTES: usize = SEAL_BYTES + SEAL_BYTES / 64 + 1024;

struct State {
    leg: Leg,
    carrier: Carrier,
    inbox: VecDeque<Vec<u8>>,
    /// Plaintext not yet sealed, oldest first; `sealed` bytes of the first
    /// are already sealed.
    unsent: VecDeque<Vec<u8>>,
    sealed: usize,
    unsent_bytes: usize,
    closed: bool,
    waker: Option<Waker>,
    /// Requests waiting for the unsent queue to empty.
    writers: Vec<Waker>,
}

/// One authenticated channel on one relay leg.
struct Channel {
    // The same timer covers opening the leg and every fragment of Hello.
    hello: RefCell<Option<LocalFuture<'static, ()>>>,
    intent_sent: std::cell::Cell<bool>,
    socket: Rc<dyn RelaySocket>,
    opener: Rc<dyn RelayLegOpener>,
    state: Rc<RefCell<State>>,
    _guard: RelayGuard,
}

impl Channel {
    fn attach(
        socket: Rc<dyn RelaySocket>,
        carrier: Carrier,
        deadline: LocalFuture<'static, ()>,
        opener: Rc<dyn RelayLegOpener>,
    ) -> Rc<Self> {
        let state = Rc::new(RefCell::new(State {
            leg: Leg::default(),
            carrier,
            inbox: VecDeque::new(),
            unsent: VecDeque::new(),
            sealed: 0,
            unsent_bytes: 0,
            closed: false,
            waker: None,
            writers: Vec::new(),
        }));
        let (on_socket, on_state, on_opener) =
            (Rc::clone(&socket), Rc::clone(&state), Rc::clone(&opener));
        let on_message = Box::new(move |message: Result<RelayMessage, HostError>| {
            let result = receive(&mut on_state.borrow_mut(), message);
            if let Err(error) = &result {
                on_opener.report(&format!("runner channel failed: {error}"));
                fail(on_socket.as_ref(), &on_state);
            } else {
                flush(on_socket.as_ref(), &on_state);
            }
        });
        let closed_state = Rc::clone(&state);
        let on_closed = Box::new(move || {
            let mut state = closed_state.borrow_mut();
            state.closed = true;
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
            state.writers.drain(..).for_each(Waker::wake);
        });
        let guard = socket.listen(on_message, on_closed);
        Rc::new(Self {
            hello: RefCell::new(Some(deadline)),
            intent_sent: std::cell::Cell::new(false),
            socket,
            opener,
            state,
            _guard: guard,
        })
    }
}

fn receive(state: &mut State, message: Result<RelayMessage, HostError>) -> Result<(), HostError> {
    match message? {
        RelayMessage::Text(text) => {
            state.leg.receive_text(&text)?;
            Ok(())
        }
        RelayMessage::Binary(bytes) => {
            let payload = state.leg.receive_binary(&bytes)?;
            state.carrier.receive(&payload)?;
            let plaintext = state.carrier.take_plaintext();
            if !plaintext.is_empty() {
                // The link reader drains the inbox as it fills; one that falls this
                // far behind fails the channel rather than buffering without bound.
                let held: usize = state.inbox.iter().map(Vec::len).sum();
                if held + plaintext.len() > INBOX_BYTES {
                    return Err("runner channel inbox exceeds its bound".into());
                }
                state.inbox.push_back(plaintext);
            }
            if state.carrier.closed() {
                state.closed = true;
            }
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
            Ok(())
        }
    }
}

/// Moves what the carrier wrote onto the leg, then seals unsent plaintext a
/// slice at a time while the leg's queue has room for it, so a frame of any
/// admitted size leaves as the relay window drains.
fn seal(state: &mut State) -> Result<(), HostError> {
    loop {
        let outgoing = state.carrier.take_outgoing();
        if !outgoing.is_empty() {
            state.leg.send(&outgoing)?;
        }
        if state.unsent.is_empty() {
            state.writers.drain(..).for_each(Waker::wake);
            return Ok(());
        }
        if !state.carrier.established() || state.leg.room() < SEALED_BYTES {
            return Ok(());
        }
        let Some(front) = state.unsent.front() else {
            return Ok(());
        };
        let end = front.len().min(state.sealed + SEAL_BYTES);
        state.carrier.send(&front[state.sealed..end])?;
        state.unsent_bytes -= end - state.sealed;
        if end == front.len() {
            state.unsent.pop_front();
            state.sealed = 0;
        } else {
            state.sealed = end;
        }
    }
}

/// Seals what the leg has room for and sends what the window admits.
fn flush(socket: &dyn RelaySocket, state: &Rc<RefCell<State>>) {
    let messages = {
        let mut guard = state.borrow_mut();
        seal(&mut guard).is_ok().then(|| guard.leg.drain())
    };
    let Some(messages) = messages else {
        fail(socket, state);
        return;
    };
    for message in messages {
        let sent = match message {
            Message::Text(text) => socket.send_text(&text),
            Message::Binary(bytes) => socket.send_bytes(&bytes),
        };
        if sent.is_err() {
            fail(socket, state);
            return;
        }
    }
}

fn fail(socket: &dyn RelaySocket, state: &Rc<RefCell<State>>) {
    let waker = {
        let mut state = state.borrow_mut();
        state.closed = true;
        state.inbox.clear();
        state.unsent.clear();
        state.unsent_bytes = 0;
        state.writers.drain(..).for_each(Waker::wake);
        state.waker.take()
    };
    socket.close();
    if let Some(waker) = waker {
        waker.wake();
    }
}

impl RunnerChannel for Channel {
    fn send(&self, bytes: Vec<u8>) -> Result<(), HostError> {
        // Link sends intent first, then Bind only after verifying Hello.
        if self.intent_sent.replace(true) {
            self.hello.take();
        }
        let admitted = {
            let mut state = self.state.borrow_mut();
            if state.closed {
                return Err("runner channel closed".into());
            }
            let admitted = state.unsent_bytes + bytes.len() <= UNSENT_BYTES;
            if admitted && !bytes.is_empty() {
                state.unsent_bytes += bytes.len();
                state.unsent.push_back(bytes);
            }
            admitted
        };
        if !admitted {
            fail(self.socket.as_ref(), &self.state);
            return Err("runner channel send queue exceeds its bound".into());
        }
        flush(self.socket.as_ref(), &self.state);
        if self.state.borrow().closed {
            return Err("runner channel failed".into());
        }
        Ok(())
    }

    fn writable(&self) -> LocalFuture<'_, ()> {
        let ready = std::future::poll_fn(move |context| {
            let mut state = self.state.borrow_mut();
            if state.closed || state.unsent.is_empty() {
                return Poll::Ready(());
            }
            if !state
                .writers
                .iter()
                .any(|writer| writer.will_wake(context.waker()))
            {
                state.writers.push(context.waker().clone());
            }
            Poll::Pending
        });
        Box::pin(async move {
            if self.state.borrow().unsent.is_empty() {
                return;
            }
            if let Either::Right(_) = select(ready, self.opener.sleep(EFFECT_WINDOW_MS)).await {
                self.close();
            }
        })
    }

    fn recv(&self) -> LocalFuture<'_, Option<Vec<u8>>> {
        Box::pin(std::future::poll_fn(move |context| {
            if self
                .hello
                .borrow_mut()
                .as_mut()
                .is_some_and(|timer| timer.as_mut().poll(context).is_ready())
            {
                self.close();
                return Poll::Ready(None);
            }
            let mut state = self.state.borrow_mut();
            if let Some(bytes) = state.inbox.pop_front() {
                return Poll::Ready(Some(bytes));
            }
            if state.closed {
                return Poll::Ready(None);
            }
            state.waker = Some(context.waker().clone());
            Poll::Pending
        }))
    }

    fn close(&self) {
        fail(self.socket.as_ref(), &self.state);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::hosted::cloud::runner::RunnerBusy;
    use crate::hosted::cloud::runner::carrier::{generate_key, printed_public_key, private_key};
    use plakous::model::SystemClock;

    const HOME: &str = "home-1";
    const MACHINE_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const RECEIPT: &str = "00000000-0000-4000-8000-000000000001";

    fn relay_url() -> String {
        format!("wss://relay.example/v1/prod-1/{MACHINE_HEX}/{HOME}")
    }

    fn test_version() -> VersionTriple {
        VersionTriple::current("rev", "test")
    }

    struct MockSocket {
        sent: RefCell<Vec<Message>>,
        closed: std::cell::Cell<bool>,
        on_message: RefCell<Option<RelayMessageHandler>>,
        on_closed: RefCell<Option<RelayCloseHandler>>,
    }

    impl MockSocket {
        fn new() -> Rc<Self> {
            Rc::new(Self {
                sent: RefCell::new(Vec::new()),
                closed: std::cell::Cell::new(false),
                on_message: RefCell::new(None),
                on_closed: RefCell::new(None),
            })
        }

        fn deliver(&self, message: Result<RelayMessage, HostError>) {
            let mut cb = self.on_message.borrow_mut().take();
            if let Some(cb) = &mut cb {
                cb(message);
            }
            if self.on_message.borrow().is_none() {
                *self.on_message.borrow_mut() = cb;
            }
        }

        fn take_sent(&self) -> Vec<Message> {
            std::mem::take(&mut *self.sent.borrow_mut())
        }
    }

    impl RelaySocket for MockSocket {
        fn send_text(&self, text: &str) -> Result<(), HostError> {
            self.sent.borrow_mut().push(Message::Text(text.to_owned()));
            Ok(())
        }

        fn send_bytes(&self, bytes: &[u8]) -> Result<(), HostError> {
            self.sent.borrow_mut().push(Message::Binary(bytes.to_vec()));
            Ok(())
        }

        fn close(&self) {
            self.closed.set(true);
        }

        fn listen(
            &self,
            on_message: Box<dyn FnMut(Result<RelayMessage, HostError>)>,
            on_closed: Box<dyn FnMut()>,
        ) -> RelayGuard {
            *self.on_message.borrow_mut() = Some(on_message);
            *self.on_closed.borrow_mut() = Some(on_closed);
            RelayGuard::new(())
        }
    }

    struct MockOpener {
        open_result: RefCell<Option<Result<Rc<dyn RelaySocket>, HostError>>>,
        reported: RefCell<Vec<String>>,
    }

    impl MockOpener {
        fn with_socket(socket: Rc<MockSocket>) -> Rc<Self> {
            Rc::new(Self {
                open_result: RefCell::new(Some(Ok(socket))),
                reported: RefCell::new(Vec::new()),
            })
        }

        fn busy(detail: &str) -> Rc<Self> {
            Rc::new(Self {
                open_result: RefCell::new(Some(Err(Box::new(RunnerBusy(detail.to_owned()))))),
                reported: RefCell::new(Vec::new()),
            })
        }
    }

    impl RelayLegOpener for MockOpener {
        fn open_leg<'a>(
            &'a self,
            _deployment: &'a str,
            _machine: &'a str,
            _path: &'a str,
        ) -> LocalFuture<'a, Result<Rc<dyn RelaySocket>, HostError>> {
            let result = self
                .open_result
                .borrow_mut()
                .take()
                .unwrap_or_else(|| Err("no mock socket".into()));
            Box::pin(async move { result })
        }

        fn spawn(&self, task: LocalFuture<'static, ()>) {
            tokio::task::spawn_local(task);
        }

        fn sleep(&self, ms: u64) -> LocalFuture<'static, ()> {
            Box::pin(tokio::time::sleep(std::time::Duration::from_millis(ms)))
        }

        fn clock(&self) -> Arc<dyn Clock> {
            Arc::new(SystemClock)
        }

        fn report(&self, message: &str) {
            self.reported.borrow_mut().push(message.to_owned());
        }
    }

    #[test]
    fn route_validates_scheme_deployment_machine_and_home() {
        assert_eq!(
            route(&relay_url(), HOME),
            Some((
                "prod-1".to_owned(),
                MACHINE_HEX.to_owned(),
                format!("/v1/prod-1/{MACHINE_HEX}/{HOME}"),
            ))
        );
        // Loopback ws:// routes for local native hosts are admitted; non-loopback ws:// is refused.
        assert_eq!(
            route(
                &format!("ws://127.0.0.1:8787/v1/local/{MACHINE_HEX}/{HOME}"),
                HOME
            ),
            Some((
                "local".to_owned(),
                MACHINE_HEX.to_owned(),
                format!("/v1/local/{MACHINE_HEX}/{HOME}"),
            ))
        );
        assert_eq!(
            route(
                &format!("ws://[::1]:8787/v1/local/{MACHINE_HEX}/{HOME}"),
                HOME
            ),
            Some((
                "local".to_owned(),
                MACHINE_HEX.to_owned(),
                format!("/v1/local/{MACHINE_HEX}/{HOME}"),
            ))
        );
        // Wrong scheme, home, machine length, uppercase hex, or bad deployment.
        assert_eq!(
            route(
                &format!("ws://relay.example/v1/prod-1/{MACHINE_HEX}/{HOME}"),
                HOME
            ),
            None
        );
        assert_eq!(
            route(
                &format!("ws://127.0.0.1:0/v1/local/{MACHINE_HEX}/{HOME}"),
                HOME
            ),
            None
        );
        assert_eq!(route(&relay_url(), "other-home"), None);
        assert_eq!(
            route("wss://relay.example/v1/prod-1/abcd/home-1", HOME),
            None
        );
        assert_eq!(
            route(
                &format!("wss://relay.example/v1/Prod/{MACHINE_HEX}/{HOME}"),
                HOME
            ),
            None
        );
        let too_long = "a".repeat(64);
        assert_eq!(
            route(
                &format!("wss://relay.example/v1/{too_long}/{MACHINE_HEX}/{HOME}"),
                HOME
            ),
            None
        );
    }

    #[test]
    fn runner_config_parses_and_resolves_route_and_os() {
        let host_priv = generate_key().unwrap();
        let runner_priv = generate_key().unwrap();
        let runner_pub = printed_public_key(&private_key(&runner_priv).unwrap());
        let runners = serde_json::json!({
            "box": {
                "relay": relay_url(),
                "runner_key": runner_pub,
                "runner_id": "runner-1",
                "machine_id": "machine-1",
                "os": "linux"
            }
        })
        .to_string();
        let config = RunnerConfig::parse(HOME, &host_priv, &runners);
        assert_eq!(config.os("box").as_deref(), Some("linux"));
        assert_eq!(config.os("missing"), None);

        let opener = MockOpener::with_socket(MockSocket::new());
        let resolved = config
            .route(opener.clone(), test_version(), "box")
            .expect("route resolves");
        assert_eq!(resolved.home, HOME);
        assert_eq!(resolved.machine, MACHINE_HEX);
        assert_eq!(
            resolved.pin,
            Some(RunnerPin {
                runner_id: "runner-1".to_owned(),
                machine_id: "machine-1".to_owned(),
            })
        );
        assert!(config.route(opener, test_version(), "missing").is_none());

        // Malformed runners JSON or key fails closed.
        let bad = RunnerConfig::parse(HOME, "not-a-key", &runners);
        assert!(
            bad.route(
                MockOpener::with_socket(MockSocket::new()),
                test_version(),
                "box"
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn relay_host_propagates_busy_and_exchanges_tls_plaintext() {
        let host_priv = generate_key().unwrap();
        let runner_priv = generate_key().unwrap();
        let host_cert = private_key(&host_priv).unwrap();
        let runner_cert = private_key(&runner_priv).unwrap();
        let runner_pub = printed_public_key(&runner_cert);
        let host_spki = public_key(&printed_public_key(&host_cert)).unwrap();
        let url = relay_url();

        // Busy propagates intact for Link::connect downcasting.
        let (busy_host, _) = RelayHost::candidate(
            MockOpener::busy("full"),
            HOME,
            &url,
            &host_priv,
            &runner_pub,
        )
        .unwrap();
        let err = busy_host.open().await.err().unwrap();
        assert_eq!(
            err.downcast_ref::<RunnerBusy>(),
            Some(&RunnerBusy("full".to_owned()))
        );

        // Full TLS handshake and plaintext exchange through RelaySocket.
        let socket = MockSocket::new();
        let opener = MockOpener::with_socket(Rc::clone(&socket));
        let (host, _) = RelayHost::candidate(opener, HOME, &url, &host_priv, &runner_pub).unwrap();
        let channel = host.open().await.unwrap();
        channel.send(vec![1]).unwrap();

        let mut runner =
            Carrier::runner(runner_cert, host_spki, &url, Arc::new(SystemClock)).unwrap();
        socket.deliver(Ok(RelayMessage::Text("edge-ready-v1".to_owned())));
        for _ in 0..8 {
            let up = runner.take_outgoing();
            if !up.is_empty() {
                let framed = [RECEIPT.as_bytes(), &up].concat();
                socket.deliver(Ok(RelayMessage::Binary(framed)));
            }
            for message in socket.take_sent() {
                if let Message::Binary(bytes) = message {
                    runner.receive(&bytes).unwrap();
                    socket.deliver(Ok(RelayMessage::Text("edge-credit-v1".to_owned())));
                }
            }
        }
        assert!(runner.established());
        assert_eq!(runner.take_plaintext(), [1]);

        runner.send(b"hello-host").unwrap();
        let framed = [RECEIPT.as_bytes(), &runner.take_outgoing()].concat();
        socket.deliver(Ok(RelayMessage::Binary(framed)));
        assert_eq!(channel.recv().await, Some(b"hello-host".to_vec()));
        channel.close();
        assert!(socket.closed.get());
    }
}
