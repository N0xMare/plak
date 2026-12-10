//! Home's workspace check before a new session: one `workspace.validate`
//! read on the paired runner over the relay (chapter 01 section 8.4).

use plakd_core::hosted::cloud::runner::workspace::{WorkspaceVerdict, validate};
use wasm_bindgen::prelude::*;

use super::RunnerConfig;

/// Asks the paired runner `name` whether `path` may be a new session's
/// workspace as spelled, and returns the verdict as JSON. A deployment
/// without a usable route, a runner that did not answer and one without the
/// workspace verbs read as `unchecked`: the runner still refuses the path
/// when the session opens it.
///
/// `opener` opens the relay leg through the runner-link binding, `home`,
/// `key` and `runners` are the deployment's runner configuration, and
/// `instance` is this read's own host instance.
#[wasm_bindgen]
pub async fn validate_runner_workspace(
    opener: JsValue,
    home: String,
    key: String,
    runners: String,
    name: String,
    instance: String,
    path: String,
) -> String {
    crate::install_panic_hook();
    let verdict = match RunnerConfig::parse(&home, &key, &runners).route(&opener, &name) {
        Some(route) => validate(route.host.as_ref(), route.expected(instance), &path)
            .await
            .unwrap_or(WorkspaceVerdict::Unchecked),
        None => WorkspaceVerdict::Unchecked,
    };
    serde_json::to_string(&verdict).unwrap_or_else(|_| r#"{"kind":"unchecked"}"#.to_owned())
}
