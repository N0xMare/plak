//! Home's workspace picker read: one bounded directory listing from a
//! paired runner over the relay (chapter 02 section 4.5).

use plakd_core::hosted::cloud::runner::directories::{DirectoryQuery, list_directories};
use serde_json::json;
use wasm_bindgen::prelude::*;

use super::RunnerConfig;

/// Lists directories on the paired runner `name`, as JSON tagged by `kind`:
/// `listed` with the runner's `roots`, `entries` and `truncated`; `refused`
/// with the runner's `reason` for the prefix; `unsupported` when the runner
/// does not implement the listing; `invalid` for a request outside its
/// bounds, which is never sent; and `unavailable` when the deployment
/// configures no usable route or the runner did not answer.
///
/// `opener` opens the relay leg through the runner-link binding, `home`,
/// `key` and `runners` are the deployment's runner configuration, and
/// `instance` is this read's own host instance.
#[wasm_bindgen]
pub async fn list_runner_directories(
    opener: JsValue,
    home: String,
    key: String,
    runners: String,
    name: String,
    instance: String,
    request: String,
) -> String {
    crate::install_panic_hook();
    let kind = |kind: &str| json!({ "kind": kind }).to_string();
    let Some(query) = DirectoryQuery::parse(&request) else {
        return kind("invalid");
    };
    let Some(route) = RunnerConfig::parse(&home, &key, &runners).route(&opener, &name) else {
        return kind("unavailable");
    };
    let expected = route.expected(instance);
    match list_directories(route.host.as_ref(), expected, &query).await {
        Ok(directories) => {
            serde_json::to_string(&directories).unwrap_or_else(|_| kind("unavailable"))
        }
        Err(_) => kind("unavailable"),
    }
}
