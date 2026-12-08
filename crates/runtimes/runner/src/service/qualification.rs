//! Paired read-only preparation never enters host custody or the operation tables.

use super::{RunnerService, context};
use crate::protocol::{Refusal, Request, RequestClass, VersionTriple};
use plakous_model::CancellationToken;
use plakous_tools::ToolPreempt;
use plakous_tools::internal::runner::{
    RunnerVerb, ServeFailure, environment_failure, requested_workspace, serve, serve_probe,
};
use serde_json::Value;
use tokio::sync::watch;

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "isolated qualification streams"
)]
mod tests;

impl RunnerService {
    pub(super) fn qualification_refusal(
        &self,
        host: &str,
        version: &VersionTriple,
    ) -> Option<Refusal> {
        if version.protocol != self.inner.hello.version.protocol {
            return Some(Refusal::VersionMismatch {
                runner: self.inner.hello.version.clone(),
            });
        }
        if self.inner.home_local.is_some() {
            return Some(Refusal::Unsupported {
                what: "home-local qualification".into(),
            });
        }
        let paired = self
            .inner
            .hosts_allowed
            .as_ref()
            .is_some_and(|allowed| allowed(host));
        (!paired).then(|| Refusal::NotPaired {
            host_id: host.to_owned(),
        })
    }

    pub(super) async fn qualification_read(&self, request: Request) -> Result<Value, ServeFailure> {
        let verb = RunnerVerb::parse(&request.operation.verb).ok_or(ServeFailure::Unsupported)?;
        let cancellation = CancellationToken::new();
        let (_, yields) = watch::channel(ToolPreempt::None);
        let control =
            context(&request, cancellation, yields).map_err(|_| ServeFailure::Unsupported)?;
        let payload = request.operation.payload;
        match verb {
            RunnerVerb::WorkspaceOptions | RunnerVerb::WorkspaceValidate => {
                crate::workspace::serve(self.inner.workspace_catalog.clone(), verb, payload).await
            }
            RunnerVerb::ProbeWorkspace => match &self.inner.probe_paths {
                Some(admits) => serve_probe(payload, admits.as_ref()).await,
                None => Err(ServeFailure::Unsupported),
            },
            RunnerVerb::ReadInstructions => match &self.inner.extension {
                Some(extension) => extension.serve(verb, payload).await,
                None => Err(ServeFailure::Unsupported),
            },
            RunnerVerb::ReadWorkspace => {
                let environment = match requested_workspace(&payload) {
                    Some((root, cwd)) => match &self.inner.workspaces {
                        Some(workspaces) => {
                            workspaces(&root, &cwd).map_err(|error| environment_failure(&error))?
                        }
                        None => return Err(ServeFailure::Unsupported),
                    },
                    None => return Err(ServeFailure::Unsupported),
                };
                serve(&environment, verb.as_str(), payload, control).await
            }
            _ => Err(ServeFailure::Unsupported),
        }
    }
}

pub(crate) fn request_allowed(request: &Request) -> bool {
    request.class == RequestClass::BuildRead
        && request.owner.is_none()
        && !request.replay
        && request.age_ms.is_none()
        && request.digest == crate::client::digest(&request.operation)
        && RunnerVerb::parse(&request.operation.verb).is_some_and(|verb| {
            matches!(
                verb,
                RunnerVerb::WorkspaceOptions
                    | RunnerVerb::WorkspaceValidate
                    | RunnerVerb::ProbeWorkspace
                    | RunnerVerb::ReadWorkspace
                    | RunnerVerb::ReadInstructions
            )
        })
}
