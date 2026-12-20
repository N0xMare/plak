//! Paired read-only preparation never enters host custody or the operation tables.

use super::{RunnerService, context};
use crate::protocol::{Refusal, Request, RequestClass, VersionTriple};
use plakous::model::CancellationToken;
use plakous::tools::ToolPreempt;
use plakous::tools::runner::{RunnerVerb, ServeFailure, requested_workspace, serve};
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
        (!self.inner.policy.paired(host)).then(|| Refusal::NotPaired {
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
                crate::catalog::serve(self.inner.workspace_catalog.clone(), verb, payload).await
            }
            RunnerVerb::ProbeWorkspace => self.inner.policy.probe(payload).await,
            RunnerVerb::ReadInstructions => match &self.inner.extension {
                Some(extension) => extension.serve(verb, payload).await,
                None => Err(ServeFailure::Unsupported),
            },
            RunnerVerb::ReadWorkspace => {
                let (root, cwd) = requested_workspace(&payload).ok_or(ServeFailure::Unsupported)?;
                let environment = self.inner.policy.workspace(&root, &cwd)?;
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
        && request
            .operation
            .digest()
            .is_ok_and(|digest| digest == request.digest)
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
