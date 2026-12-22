//! Home's workspace picker read: thin `wasm-bindgen` entry point over
//! `plakd-core`.

use plakd_core::runner::channel::RunnerConfig;
use plakd_core::runner::directories::list_directories_json;
use wasm_bindgen::prelude::*;

use super::{opener, version};

/// Lists directories on the paired runner `name`, as JSON tagged by `kind`.
#[wasm_bindgen]
pub async fn list_runner_directories(
    relay_opener: JsValue,
    home: String,
    key: String,
    runners: String,
    name: String,
    instance: String,
    request: String,
) -> String {
    let config = RunnerConfig::parse(&home, &key, &runners);
    list_directories_json(
        opener(&relay_opener),
        &config,
        version(),
        &name,
        instance,
        &request,
    )
    .await
}
