//! The workerd tests' fake runner end: the native runner's side of the
//! pinned carrier, so a scripted runner in JavaScript can speak the runner
//! protocol to a hosted object through the relay. Built only with
//! `runner-fixture`.

use wasm_bindgen::prelude::*;

use crate::runner::carrier::{Carrier, printed_public_key, private_key, public_key};

fn js_error(error: impl std::fmt::Display) -> JsError {
    JsError::new(&error.to_string())
}

/// The runner end of one channel.
#[wasm_bindgen]
pub struct FixtureCarrier {
    carrier: Carrier,
}

#[wasm_bindgen]
impl FixtureCarrier {
    /// The runner end pinned to the host's printed public key.
    #[wasm_bindgen(constructor)]
    pub fn new(key: &str, host_key: &str, relay: &str) -> Result<Self, JsError> {
        crate::install_panic_hook();
        let carrier = Carrier::runner(
            private_key(key).map_err(js_error)?,
            public_key(host_key).map_err(js_error)?,
            relay,
        )
        .map_err(js_error)?;
        Ok(Self { carrier })
    }

    /// Feeds ciphertext; returns the plaintext it authenticated.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<Vec<u8>, JsError> {
        self.carrier.receive(bytes).map_err(js_error)?;
        Ok(self.carrier.take_plaintext())
    }

    /// Seals plaintext.
    pub fn send(&mut self, bytes: &[u8]) -> Result<(), JsError> {
        self.carrier.send(bytes).map_err(js_error)
    }

    /// Ciphertext to send.
    pub fn outgoing(&mut self) -> Vec<u8> {
        self.carrier.take_outgoing()
    }

    /// Whether the pinned handshake completed.
    pub fn established(&self) -> bool {
        self.carrier.established()
    }
}

/// A fresh endpoint key: the base64url PKCS#8 document a Worker secret or
/// the fake runner holds. Test keys are generated per run, never stored.
#[wasm_bindgen]
pub fn fixture_generate_key() -> Result<String, JsError> {
    use base64::Engine as _;
    let document =
        ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
            .map_err(|_| JsError::new("key generation failed"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(document.as_ref()))
}

/// The printed public key of a base64url PKCS#8 Ed25519 private key.
#[wasm_bindgen]
pub fn fixture_public_key(key: &str) -> Result<String, JsError> {
    let key = private_key(key).map_err(js_error)?;
    Ok(printed_public_key(&key))
}

/// This build's runner version triple, as JSON.
#[wasm_bindgen]
pub fn fixture_version() -> String {
    serde_json::to_string(&crate::runner::version()).unwrap_or_default()
}

/// The content identity a runner names `bytes` by on the wire, as JSON
/// `{byte_len, digest}`, so the fake runner presents real digests.
#[wasm_bindgen]
pub fn fixture_content(bytes: &[u8]) -> Result<String, JsError> {
    let content = plakous::tools::WorkspaceContentIdentity::from_bytes(bytes).map_err(js_error)?;
    Ok(
        serde_json::json!({ "byte_len": content.byte_len(), "digest": content.digest() })
            .to_string(),
    )
}
