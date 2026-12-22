//! Home's session-scoped workspace and process reads: thin `wasm-bindgen`
//! entry point over `plakd-core`.

use plakd_core::runner::channel::RunnerConfig;
use plakd_core::runner::workspace_view::read_session_workspace_json;
use wasm_bindgen::prelude::*;

use super::{opener, version};

/// Answers one session read from the paired runner `name`, as JSON
/// `{status, body}`.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments, reason = "one flat JS call")]
pub async fn read_session_workspace(
    relay_opener: JsValue,
    home: String,
    key: String,
    runners: String,
    name: String,
    instance: String,
    route: String,
    placement: String,
    request: String,
) -> String {
    let config = RunnerConfig::parse(&home, &key, &runners);
    read_session_workspace_json(
        opener(&relay_opener),
        &config,
        version(),
        &name,
        instance,
        &route,
        &placement,
        &request,
    )
    .await
}
