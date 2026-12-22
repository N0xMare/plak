//! Cloudflare Workers WebSocket adapter for `plakd-core`'s portable
//! [`RelayLegOpener`] and [`RelaySocket`] traits.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use js_sys::{Promise, Uint8Array};
use plakd_core::line::actor::{HostError, LocalFuture};
use plakd_core::runner::RunnerBusy;
use plakd_core::runner::channel::{RelayGuard, RelayLegOpener, RelayMessage, RelaySocket};
use plakous::model::Clock;
use plakous::runner::protocol::VersionTriple;
use plakous::runtime::WasmUtcClock;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn report(message: &str);

    /// The object's opener of relay legs through the runner-link binding.
    pub type JsRelayOpener;
    #[wasm_bindgen(method, catch, js_name = openRunner)]
    fn open_runner(
        this: &JsRelayOpener,
        deployment: &str,
        machine: &str,
        route: &str,
    ) -> Result<Promise, JsValue>;

    /// One accepted WebSocket leg.
    pub type JsRelaySocket;
    #[wasm_bindgen(method, catch, js_name = sendText)]
    fn send_text(this: &JsRelaySocket, text: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(method, catch, js_name = sendBytes)]
    fn send_bytes(this: &JsRelaySocket, bytes: &[u8]) -> Result<(), JsValue>;
    #[wasm_bindgen(method)]
    fn close(this: &JsRelaySocket);
    #[wasm_bindgen(method)]
    fn listen(
        this: &JsRelaySocket,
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

/// Wraps a Workers JS platform object implementing `openRunner` as a portable
/// [`RelayLegOpener`].
#[must_use]
pub fn opener(value: &JsValue) -> Rc<dyn RelayLegOpener> {
    Rc::new(CloudflareOpener(value.clone().unchecked_into()))
}

struct CloudflareOpener(JsRelayOpener);

impl RelayLegOpener for CloudflareOpener {
    fn open_leg<'a>(
        &'a self,
        deployment: &'a str,
        machine: &'a str,
        path: &'a str,
    ) -> LocalFuture<'a, Result<Rc<dyn RelaySocket>, HostError>> {
        Box::pin(async move {
            let promise = self
                .0
                .open_runner(deployment, machine, path)
                .map_err(|_| -> HostError { "runner relay refused the leg".into() })?;
            let opened = JsFuture::from(promise)
                .await
                .map_err(|error| -> HostError {
                    let error = error.dyn_ref::<js_sys::Error>();
                    let detail =
                        error.map_or_else(String::new, |error| String::from(error.message()));
                    if error.is_some_and(|error| error.name() == "RunnerBusy") {
                        return Box::new(RunnerBusy(detail));
                    }
                    format!("runner relay is unavailable: {detail}").into()
                })?;
            let socket: JsRelaySocket = opened.unchecked_into();
            Ok(Rc::new(CloudflareSocket(socket)) as Rc<dyn RelaySocket>)
        })
    }

    fn spawn(&self, task: LocalFuture<'static, ()>) {
        wasm_bindgen_futures::spawn_local(task);
    }

    fn sleep(&self, ms: u64) -> LocalFuture<'static, ()> {
        Box::pin(plakous::runtime::sleep(Duration::from_millis(ms)))
    }

    fn clock(&self) -> Arc<dyn Clock> {
        Arc::new(WasmUtcClock)
    }

    fn report(&self, message: &str) {
        report(message);
    }
}

struct CloudflareSocket(JsRelaySocket);

impl RelaySocket for CloudflareSocket {
    fn send_text(&self, text: &str) -> Result<(), HostError> {
        self.0
            .send_text(text)
            .map_err(|_| "relay socket text send failed".into())
    }

    fn send_bytes(&self, bytes: &[u8]) -> Result<(), HostError> {
        self.0
            .send_bytes(bytes)
            .map_err(|_| "relay socket binary send failed".into())
    }

    fn close(&self) {
        self.0.close();
    }

    fn listen(
        &self,
        mut on_message: Box<dyn FnMut(Result<RelayMessage, HostError>)>,
        mut on_closed: Box<dyn FnMut()>,
    ) -> RelayGuard {
        let message = Closure::<dyn FnMut(JsValue)>::new(move |value: JsValue| {
            let parsed = if let Some(text) = value.as_string() {
                Ok(RelayMessage::Text(text))
            } else if value.is_object() {
                // Binary messages arrive as an ArrayBuffer, possibly from another realm.
                Ok(RelayMessage::Binary(Uint8Array::new(&value).to_vec()))
            } else {
                Err("unexpected relay message type".into())
            };
            on_message(parsed);
        });
        let closed = Closure::<dyn FnMut()>::new(move || {
            on_closed();
        });
        self.0.listen(&message, &closed);
        RelayGuard::new((message, closed))
    }
}
