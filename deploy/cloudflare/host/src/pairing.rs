//! The Home pairing proof (chapter 04 §2.9): a pin is saved only after an
//! authenticated edge bind as this home proves the runner's endpoint key,
//! machine and exact version triple, and the runner admits the bound host.

use plakd_core::hosted::cloud::runner::{CONTROL_WINDOW_MS, Expected, Link, LinkError};
use plakous::runner::protocol::{HostFrame, RunnerFrame};
use wasm_bindgen::prelude::*;

use crate::runner::{RelayHost, version};

fn js_error(error: impl std::fmt::Display) -> JsError {
    JsError::new(&error.to_string())
}

/// Proves a candidate pairing over the relay and returns the pin to save:
/// `{pin: {machine, runner_key, host_key}, runner_id, relay}`. `opener`
/// opens the relay leg through the runner-link binding; `instance` is the
/// proving object's host instance.
#[wasm_bindgen]
pub async fn prove_runner_pairing(
    opener: JsValue,
    home: String,
    instance: String,
    key: String,
    relay: String,
    runner_key: String,
) -> Result<String, JsError> {
    crate::install_panic_hook();
    let (host, machine) =
        RelayHost::candidate(&opener, &home, &relay, &key, &runner_key).map_err(js_error)?;
    let expected = Expected {
        home,
        instance,
        version: version(),
        machine,
        pin: None,
    };
    let link = Link::connect(&host, expected).await.map_err(js_error)?;
    let request_id = link.next_id();
    let admitted = link
        .exchange(&host, HostFrame::Lines { request_id }, CONTROL_WINDOW_MS)
        .await;
    let hello = link.hello().clone();
    link.close();
    match admitted {
        Ok(RunnerFrame::Lines { .. }) => {}
        Ok(_) => return Err(js_error("the runner did not admit this home's bind")),
        Err(error) => return Err(js_error(error)),
    }
    let machine = hello
        .machine_id
        .ok_or_else(|| js_error(LinkError::Refused("runner has no machine identity")))?;
    Ok(serde_json::json!({
        "pin": {"machine": machine, "runner_key": runner_key, "host_key": host.host_key()},
        "runner_id": hello.runner_id,
        "relay": relay,
    })
    .to_string())
}
