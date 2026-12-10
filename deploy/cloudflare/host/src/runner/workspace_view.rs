//! Home's session-scoped workspace and process reads: one bounded read of
//! the session's paired runner over the relay (chapter 02 section 4.5).

use plakd_core::hosted::cloud::runner::workspace_view::{Placement, SessionRead, read};
use plakd_wire_types::workspace_view::{SessionRoute, WorkspaceReadError, WorkspaceRefusal};
use serde_json::json;
use wasm_bindgen::prelude::*;

use super::RunnerConfig;

/// Answers one session read from the paired runner `name`, as JSON
/// `{status, body}`: `200` with the route's answer, or a refusal status with
/// `{error}`. `placement` is Home's `{root, cwd, lines?}` from the session
/// record, never the browser's; `request` is the browser's body, checked
/// here before anything is sent.
///
/// `opener` opens the relay leg through the runner-link binding, `home`,
/// `key` and `runners` are the deployment's runner configuration, and
/// `instance` is this read's own host instance.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments, reason = "one flat JS call")]
pub async fn read_session_workspace(
    opener: JsValue,
    home: String,
    key: String,
    runners: String,
    name: String,
    instance: String,
    route: String,
    placement: String,
    request: String,
) -> String {
    crate::install_panic_hook();
    let refusal = |error: WorkspaceReadError| {
        json!({ "status": error.status(), "body": WorkspaceRefusal { error } }).to_string()
    };
    let Some(route) = SessionRoute::parse(&route) else {
        return refusal(WorkspaceReadError::InvalidRequest);
    };
    let session = match SessionRead::parse(route, &request) {
        Ok(session) => session,
        Err(error) => return refusal(error),
    };
    let Ok(placement) = serde_json::from_str::<Placement>(&placement) else {
        return refusal(WorkspaceReadError::NoWorkspace);
    };
    let Some(route) = RunnerConfig::parse(&home, &key, &runners).route(&opener, &name) else {
        return refusal(WorkspaceReadError::RunnerUnavailable);
    };
    let expected = route.expected(instance);
    match read(route.host.as_ref(), expected, &placement, &session).await {
        Ok(body) => json!({ "status": 200, "body": body }).to_string(),
        Err(error) => refusal(error),
    }
}
