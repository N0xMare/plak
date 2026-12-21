//! The Workers side of a hosted runner channel: the WebSocket leg the
//! object holds on the machine's runner-link object, the relay leg framing,
//! and the host end of the pinned carrier. Any leg, carrier or backpressure
//! failure closes the channel; nothing is buffered without bound or replayed.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::Duration;

use futures_util::future::{Either, select};
use js_sys::{Promise, Uint8Array};
use plakd_core::line::actor::{HostError, LocalFuture};
use plakd_core::runner::{RunnerBusy, RunnerChannel, RunnerHost, RunnerPin, RunnerRoute};
use plakous::runner::protocol::VersionTriple;
use rustls::sign::CertifiedKey;
use serde::Deserialize;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use super::carrier::{Carrier, private_key, public_key};
use super::leg::{Leg, Message};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn report(message: &str);

    /// The object's opener of relay legs through the runner-link binding.
    pub type RelayOpener;
    #[wasm_bindgen(method, catch, js_name = openRunner)]
    fn open_runner(
        this: &RelayOpener,
        deployment: &str,
        machine: &str,
        route: &str,
    ) -> Result<Promise, JsValue>;

    /// One accepted WebSocket leg.
    pub type RelaySocket;
    #[wasm_bindgen(method, catch, js_name = sendText)]
    fn send_text(this: &RelaySocket, text: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(method, catch, js_name = sendBytes)]
    fn send_bytes(this: &RelaySocket, bytes: &[u8]) -> Result<(), JsValue>;
    #[wasm_bindgen(method)]
    fn close(this: &RelaySocket);
    #[wasm_bindgen(method)]
    fn listen(
        this: &RelaySocket,
        message: &Closure<dyn FnMut(JsValue)>,
        closed: &Closure<dyn FnMut()>,
    );
}

/// The version triple of this build. Runners bind on its protocol; the
/// revision and flavor are evidence. A runner built before protocol binding
/// compares the whole triple, so `PLAK_SOURCE_REVISION` and
/// `PLAK_HOSTED_FLAVOR` stamp those runners' values until they upgrade.
#[must_use]
pub fn version() -> VersionTriple {
    VersionTriple::current(
        option_env!("PLAK_SOURCE_REVISION").unwrap_or("unknown"),
        option_env!("PLAK_HOSTED_FLAVOR").unwrap_or("release"),
    )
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
/// (a Worker secret) and the proven pairings.
pub struct RunnerConfig {
    home: String,
    key: Option<Arc<CertifiedKey>>,
    runners: HashMap<String, Paired>,
}

/// The deployment, machine fingerprint and route path of a relay URL.
fn route(url: &str, home: &str) -> Option<(String, String, String)> {
    let rest = url.strip_prefix("wss://")?;
    let (_, path) = rest.split_once('/')?;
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

    /// The OS the deployment records for runner `name`.
    #[must_use]
    pub fn os(&self, name: &str) -> Option<String> {
        self.runners.get(name).and_then(|paired| paired.os.clone())
    }

    /// The route to the paired runner `name`.
    #[must_use]
    pub fn route(&self, opener: &JsValue, name: &str) -> Option<RunnerRoute> {
        let paired = self.runners.get(name)?;
        let key = self.key.clone()?;
        let (deployment, machine, path) = route(&paired.relay, &self.home)?;
        let runner_key = public_key(&paired.runner_key).ok()?;
        let host = RelayHost {
            opener: opener.clone().unchecked_into(),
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
            version: version(),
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
    opener: RelayOpener,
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
        opener: &JsValue,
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
                opener: opener.clone().unchecked_into(),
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
        super::carrier::printed_public_key(&self.key)
    }
}

impl RunnerHost for RelayHost {
    fn open(&self) -> LocalFuture<'_, Result<Rc<dyn RunnerChannel>, HostError>> {
        Box::pin(async move {
            let carrier = Carrier::host(self.key.clone(), self.runner_key.clone(), &self.relay)?;
            let deadline = self.sleep(16_000);
            let promise = self
                .opener
                .open_runner(&self.deployment, &self.machine, &self.path)
                .map_err(|_| "runner relay refused the leg")?;
            let (opened, deadline) = match select(JsFuture::from(promise), deadline).await {
                Either::Left(pair) => pair,
                Either::Right(_) => return Err("runner relay timed out".into()),
            };
            let socket: RelaySocket = opened
                .map_err(|error| -> HostError {
                    let error = error.dyn_ref::<js_sys::Error>();
                    let detail =
                        error.map_or_else(String::new, |error| String::from(error.message()));
                    if error.is_some_and(|error| error.name() == "RunnerBusy") {
                        return Box::new(RunnerBusy(detail));
                    }
                    format!("runner relay is unavailable: {detail}").into()
                })?
                .unchecked_into();
            Ok(Channel::attach(socket, carrier, deadline) as Rc<dyn RunnerChannel>)
        })
    }

    fn spawn(&self, task: LocalFuture<'static, ()>) {
        wasm_bindgen_futures::spawn_local(task);
    }

    fn sleep(&self, ms: u64) -> LocalFuture<'static, ()> {
        Box::pin(plakous::runtime::sleep(Duration::from_millis(ms)))
    }

    fn nonce(&self) -> String {
        use ring::rand::SecureRandom as _;
        let mut bytes = [0_u8; 8];
        if ring::rand::SystemRandom::new().fill(&mut bytes).is_err() {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the wall clock is a nonnegative millisecond count"
            )]
            let now = js_sys::Date::now() as u64;
            bytes = now.to_be_bytes();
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

type Listeners = (Closure<dyn FnMut(JsValue)>, Closure<dyn FnMut()>);

/// One authenticated channel on one relay leg.
struct Channel {
    // The same timer covers opening the leg and every fragment of Hello.
    hello: RefCell<Option<LocalFuture<'static, ()>>>,
    intent_sent: std::cell::Cell<bool>,
    socket: Rc<RelaySocket>,
    state: Rc<RefCell<State>>,
    _listeners: Listeners,
}

impl Channel {
    fn attach(
        socket: RelaySocket,
        carrier: Carrier,
        deadline: LocalFuture<'static, ()>,
    ) -> Rc<Self> {
        let socket = Rc::new(socket);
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
        let (on_socket, on_state) = (Rc::clone(&socket), Rc::clone(&state));
        let message = Closure::<dyn FnMut(JsValue)>::new(move |value: JsValue| {
            let result = receive(&mut on_state.borrow_mut(), &value);
            if let Err(error) = &result {
                report(&format!("runner channel failed: {error}"));
                fail(&on_socket, &on_state);
            } else {
                flush(&on_socket, &on_state);
            }
        });
        let closed_state = Rc::clone(&state);
        let closed = Closure::<dyn FnMut()>::new(move || {
            let mut state = closed_state.borrow_mut();
            state.closed = true;
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
            state.writers.drain(..).for_each(Waker::wake);
        });
        socket.listen(&message, &closed);
        Rc::new(Self {
            hello: RefCell::new(Some(deadline)),
            intent_sent: std::cell::Cell::new(false),
            socket,
            state,
            _listeners: (message, closed),
        })
    }
}

fn receive(state: &mut State, value: &JsValue) -> Result<(), HostError> {
    if let Some(text) = value.as_string() {
        state.leg.receive_text(&text)?;
        return Ok(());
    }
    if !value.is_object() {
        return Err("unexpected relay message type".into());
    }
    // Binary messages arrive as an ArrayBuffer, possibly from another realm.
    let bytes = Uint8Array::new(value).to_vec();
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
fn flush(socket: &RelaySocket, state: &Rc<RefCell<State>>) {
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

fn fail(socket: &RelaySocket, state: &Rc<RefCell<State>>) {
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
            fail(&self.socket, &self.state);
            return Err("runner channel send queue exceeds its bound".into());
        }
        flush(&self.socket, &self.state);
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
            let limit = Duration::from_secs(120);
            if let Either::Right(_) = select(ready, Box::pin(plakous::runtime::sleep(limit))).await
            {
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
        fail(&self.socket, &self.state);
    }
}
