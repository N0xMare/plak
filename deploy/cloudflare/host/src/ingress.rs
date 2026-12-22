//! The adapter keeps streams, credentials and bindings on the Worker side.
use plakd_core::ingress::{self, AuthOutcome, IngressConfig, IngressRequest};
use serde::Serialize;
use wasm_bindgen::prelude::*;

fn json(value: &impl Serialize) -> Result<String, JsValue> {
    serde_json::to_string(value).map_err(|_| JsValue::from_str("invalid ingress verdict"))
}

#[wasm_bindgen]
pub fn ingress_decide(input: &str) -> Result<String, JsValue> {
    let (request, config, outcome): (IngressRequest, IngressConfig, Option<AuthOutcome>) =
        serde_json::from_str(input).map_err(|_| JsValue::from_str("invalid ingress descriptor"))?;
    json(&ingress::decide(&request, &config, |_| outcome))
}

#[wasm_bindgen]
pub fn ingress_headers() -> Result<String, JsValue> {
    json(&ingress::security_headers())
}

#[wasm_bindgen]
pub fn ingress_retain_header(name: &str) -> bool {
    ingress::retain_home_header(name)
}

#[wasm_bindgen]
pub fn ingress_ticket(ticket: &str) -> Option<String> {
    ingress::wire_upgrade(ticket)
}

#[wasm_bindgen]
pub fn ingress_asset(
    origin: &str,
    worker: bool,
    status: Option<u16>,
    location: &str,
    content_type: &str,
) -> Result<String, JsValue> {
    let Some(status) = status else {
        return json(&ingress::kill_switch());
    };
    json(&ingress::asset_response(
        origin,
        worker,
        status,
        (!location.is_empty()).then_some(location),
        content_type,
    ))
}

#[wasm_bindgen]
pub fn ingress_etag(tag: &str) -> bool {
    ingress::revision(tag).is_some()
}
