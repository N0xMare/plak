//! Home's placement read on a paired runner (chapter 01 §8.4, chapter 04
//! §2.9): a fresh `workspace.validate` when a session is created on it, one
//! unkeyed read sent only to a runner that advertises the workspace verbs.
//! The runner owns the verdict.

use std::rc::Rc;

use plakd_wire_types::wire::WorkspaceRefusalKind;
use plakous::runner::protocol::{
    HostFrame, Operation, Refusal, Request, RequestClass, RunnerFrame, VersionTriple, capabilities,
    verbs,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::channel::{RelayLegOpener, RunnerConfig};
use super::directories::PATH_BYTES;
use super::{Expected, Link, LinkError, RunnerHost, digest};

/// How long the runner may take to validate a workspace.
pub const WORKSPACE_WINDOW_MS: u64 = 10_000;

/// The runner's verdict on a new session's workspace.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkspaceVerdict {
    /// The runner admits the path as spelled.
    Valid,
    /// The runner refused the path.
    Refused {
        /// The runner's closed verdict.
        refusal: WorkspaceRefusalKind,
        /// The spelling to resubmit, for `not_canonical`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        canonical: Option<String>,
    },
    /// The runner was not asked or did not answer: it is offline, has no
    /// route in this deployment, or serves no workspace verbs.
    Unchecked,
}

/// Whether a root is an absolute path without `.` or `..`.
fn valid_root(path: &str) -> bool {
    path.strip_prefix('/')
        .is_some_and(|path| !path.split('/').any(|part| matches!(part, "." | "..")))
}

/// The verdict in a `workspace.validate` answer for `path`.
fn decode_verdict(payload: Value, path: &str) -> Result<WorkspaceVerdict, LinkError> {
    #[derive(Deserialize)]
    enum Answer {
        Ok(String),
        Err(Refused),
    }
    #[derive(Deserialize)]
    struct Refused {
        kind: WorkspaceRefusalKind,
        #[serde(default)]
        canonical: Option<String>,
    }
    // A suggestion is kept only where it can help: a different, clean,
    // valid spelling for a not_canonical refusal.
    let suggestion = |kind: WorkspaceRefusalKind, canonical: Option<String>| {
        canonical.filter(|canonical| {
            kind == WorkspaceRefusalKind::NotCanonical
                && canonical != path
                && canonical.len() <= PATH_BYTES
                && valid_root(canonical)
                && !canonical.chars().any(char::is_control)
        })
    };
    Ok(
        match serde_json::from_value(payload)
            .map_err(|_| LinkError::Refused("malformed workspace verdict"))?
        {
            Answer::Ok(canonical) if canonical == path => WorkspaceVerdict::Valid,
            Answer::Ok(canonical) => WorkspaceVerdict::Refused {
                refusal: WorkspaceRefusalKind::NotCanonical,
                canonical: suggestion(WorkspaceRefusalKind::NotCanonical, Some(canonical)),
            },
            Answer::Err(Refused { kind, canonical }) => WorkspaceVerdict::Refused {
                refusal: kind,
                canonical: suggestion(kind, canonical),
            },
        },
    )
}

/// Binds a fresh connection as `expected`, asks the runner whether `path`
/// may be a new session's workspace as spelled, and closes the connection.
///
/// # Errors
/// Returns a runner that is unreachable, is not the paired runner, did not
/// answer in its window or answered with something other than a verdict.
pub async fn validate(
    host: &dyn RunnerHost,
    expected: Expected,
    path: &str,
) -> Result<WorkspaceVerdict, LinkError> {
    let link = Link::connect(host, expected).await?;
    let verdict = ask(host, &link, path).await;
    link.close();
    verdict
}

async fn ask(
    host: &dyn RunnerHost,
    link: &Link,
    path: &str,
) -> Result<WorkspaceVerdict, LinkError> {
    if !link
        .hello()
        .capabilities
        .iter()
        .any(|capability| capability == capabilities::WORKSPACE_VERBS)
    {
        return Ok(WorkspaceVerdict::Unchecked);
    }
    let operation = Operation {
        verb: verbs::WORKSPACE_VALIDATE.to_owned(),
        payload: json!({ "path": path, "require_canonical": true }),
    };
    let request = Request {
        request_id: link.next_id(),
        class: RequestClass::BuildRead,
        owner: None,
        deadline_ms: Some(WORKSPACE_WINDOW_MS),
        digest: digest(&operation)?,
        replay: false,
        age_ms: None,
        operation,
    };
    match link
        .exchange(host, HostFrame::Request(request), WORKSPACE_WINDOW_MS)
        .await?
    {
        RunnerFrame::Result { payload, .. } => decode_verdict(payload, path),
        RunnerFrame::Refused {
            refusal: Refusal::Unsupported { .. },
            ..
        } => Ok(WorkspaceVerdict::Unchecked),
        _ => Err(LinkError::Refused("runner did not validate the workspace")),
    }
}

/// Resolves the paired runner `name` in `config`, validates `path` and
/// returns the [`WorkspaceVerdict`] as JSON (defaulting to `unchecked` when
/// the runner has no route or did not answer).
pub async fn validate_workspace_json(
    opener: Rc<dyn RelayLegOpener>,
    config: &RunnerConfig,
    version: VersionTriple,
    name: &str,
    instance: String,
    path: &str,
) -> String {
    let verdict = match config.route(opener, version, name) {
        Some(route) => validate(route.host.as_ref(), route.expected(instance), path)
            .await
            .unwrap_or(WorkspaceVerdict::Unchecked),
        None => WorkspaceVerdict::Unchecked,
    };
    serde_json::to_string(&verdict).unwrap_or_else(|_| r#"{"kind":"unchecked"}"#.to_owned())
}

#[cfg(test)]
mod tests;
