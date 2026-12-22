//! Home's workspace check before a new session: thin `wasm-bindgen` entry
//! point over `plakd-core`.

use plakd_core::runner::channel::RunnerConfig;
use plakd_core::runner::workspace::validate_workspace_json;
use wasm_bindgen::prelude::*;

use super::{opener, version};

/// Asks the paired runner `name` whether `path` may be a new session's
/// workspace as spelled, and returns the verdict as JSON.
#[wasm_bindgen]
pub async fn validate_runner_workspace(
    relay_opener: JsValue,
    home: String,
    key: String,
    runners: String,
    name: String,
    instance: String,
    path: String,
) -> String {
    let config = RunnerConfig::parse(&home, &key, &runners);
    validate_workspace_json(
        opener(&relay_opener),
        &config,
        version(),
        &name,
        instance,
        &path,
    )
    .await
}
