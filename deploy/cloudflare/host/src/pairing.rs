//! The Home pairing proof (chapter 04 §2.9): thin `wasm-bindgen` entry
//! point over `plakd-core`.

use plakd_core::runner::pairing::prove_pairing;
use wasm_bindgen::prelude::*;

use crate::runner::{opener, version};

fn js_error(error: impl std::fmt::Display) -> JsError {
    JsError::new(&error.to_string())
}

/// Proves a candidate pairing over the relay and returns the pin to save:
/// `{pin: {machine, runner_key, host_key}, runner_id, relay}`.
#[wasm_bindgen]
pub async fn prove_runner_pairing(
    relay_opener: JsValue,
    home: String,
    instance: String,
    key: String,
    relay: String,
    runner_key: String,
) -> Result<String, JsError> {
    let proven = prove_pairing(
        opener(&relay_opener),
        home,
        instance,
        version(),
        &key,
        &relay,
        &runner_key,
    )
    .await
    .map_err(js_error)?;
    serde_json::to_string(&proven).map_err(js_error)
}
