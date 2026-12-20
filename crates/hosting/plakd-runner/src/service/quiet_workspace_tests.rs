//! An extension call that needs a quiet workspace is answered busy while a
//! line rooted in that workspace has a process running.

#![allow(clippy::unwrap_used, reason = "isolated runner fixture")]

use super::*;
use crate::protocol::{Bind, VersionTriple};
use crate::{ClientWindows, Loopback, RunnerIdentity};
use plakous_tools::internal::runner::{RunnerSessions, runner_environment};
use plakous_tools::{
    ExecutionEnvironmentConfig, ExecutionEnvironmentScope, JoinedProcessCommand,
    JoinedProcessStartRequest, JoinedProcessTerminalMode, OperationClass, RunnerId,
};
use serde_json::json;
use std::time::Duration;

/// Needs `path` quiet; answers `"served"` when it is.
struct Quiet(PathBuf);

impl RunnerExtension for Quiet {
    fn quiet_workspace(&self, _verb: RunnerVerb, _payload: &Value) -> Option<(PathBuf, Value)> {
        Some((self.0.clone(), json!("busy")))
    }

    fn serve(&self, _verb: RunnerVerb, _payload: Value) -> ServeFuture {
        Box::pin(std::future::ready(Ok(json!("served"))))
    }
}

/// A runner whose lines work in `root`, whose extension needs `quiet`, and
/// one of its lines running a background job.
async fn running_job(root: &Path, quiet: &Path) -> (RunnerService, RunnerSessions, Loopback) {
    let scope =
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000001".parse().unwrap());
    let version = VersionTriple::current("quiet-workspace", "test");
    let service = RunnerService::with_options(
        ExecutionEnvironment::host(scope, root, ".", ExecutionEnvironmentConfig::default())
            .unwrap(),
        RunnerIdentity {
            runner_id: RunnerId::new("quiet").unwrap(),
            version: version.clone(),
            boot_id: "boot".into(),
            binary_id: None,
        },
        RunnerOptions {
            extension: Some(Arc::new(Quiet(quiet.to_owned()))),
            ..RunnerOptions::default()
        },
    )
    .unwrap();
    let link = Loopback::join(
        service.clone(),
        Bind {
            host_id: "home".into(),
            host_instance: "before".into(),
            version,
            inspect: false,
        },
        ClientWindows::default(),
    )
    .await
    .unwrap();
    let backend = link.backend();
    let environment = runner_environment(
        scope,
        root,
        ".",
        ExecutionEnvironmentConfig::default(),
        backend.clone(),
    )
    .unwrap();
    let owner = plakous_tools::LineOwner::new(
        "00000000-0000-0000-0000-0000000000a1".parse().unwrap(),
        1,
        "00000000-0000-0000-0000-0000000000b1".parse().unwrap(),
        1,
    );
    let sessions = RunnerSessions::new(&backend, &environment, owner);
    let id = sessions
        .start(
            JoinedProcessStartRequest::new(
                JoinedProcessCommand::literal("/bin/sh", ["-c".into(), "read line".into()])
                    .unwrap(),
                ".",
                Vec::new(),
                true,
                JoinedProcessTerminalMode::Pipes,
            )
            .unwrap(),
            OperationContext::new(CancellationToken::new()).with_class(
                OperationClass::EffectCall {
                    call_id: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                    attempt_id: "00000000-0000-0000-0000-000000000002".parse().unwrap(),
                },
            ),
        )
        .await
        .unwrap();
    sessions.promote(id).await.unwrap();
    (service, sessions, link)
}

async fn answer(service: &RunnerService) -> Value {
    service
        .serve_extension(RunnerVerb::VcsRead, json!({}))
        .await
        .unwrap()
}

/// A background job on a line rooted in the quiet workspace answers the
/// call busy until the job ends; a job on a line rooted above it, as a
/// parent's checkout is above its child's copy, does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_job_in_the_workspace_answers_busy_until_it_ends() {
    let parent = tempfile::tempdir().unwrap();
    let copy = parent.path().join("copy");
    std::fs::create_dir(&copy).unwrap();

    let (service, sessions, _link) = running_job(&copy, &copy).await;
    assert_eq!(answer(&service).await, "busy");
    sessions
        .stop_jobs(plakous_tools::JobStopReason::User, Duration::ZERO)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while answer(&service).await != "served" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let (service, sessions, _link) = running_job(parent.path(), &copy).await;
    assert_eq!(answer(&service).await, "served");
    sessions
        .stop_jobs(plakous_tools::JobStopReason::User, Duration::ZERO)
        .await
        .unwrap();
}
