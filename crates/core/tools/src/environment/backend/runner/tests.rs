use std::str::FromStr;
use std::sync::Arc;

use plakous_model::{CancellationToken, RunId};
use serde_json::json;

use super::*;
use crate::{
    ExecutionEnvironmentConfig, ExecutionEnvironmentLimits, LiteralProcessIntent,
    LiteralProcessRequest, RepositoryMatchCase, RepositoryQueryLimits, WorkspaceExpectedFileState,
    WorkspaceMutation, WorkspaceReplacement,
};

mod hold;
mod services;

#[test]
fn instruction_read_preserves_the_callers_complete_operation_context() {
    use plakous_model::{BranchId, CallId, LineId, Timestamp};
    let id = "00000000-0000-0000-0000-000000000041";
    let owner = LineOwner::new(
        LineId::from_str(id).unwrap(),
        3,
        BranchId::from_str(id).unwrap(),
        7,
    );
    let cancellation = CancellationToken::new();
    let (preempt, receiver) = tokio::sync::watch::channel(ToolPreempt::None);
    let deadline = Timestamp::new(123, 456).unwrap();
    let control = OperationContext::new(cancellation.clone())
        .with_owner(owner)
        .with_class(OperationClass::EffectCall {
            call_id: CallId::from_str(id).unwrap(),
            attempt_id: AttemptId::from_str(id).unwrap(),
        })
        .with_budget(deadline)
        .with_preempt(receiver);
    let call = RunnerCall::read_instructions(json!({"op": "read_skill_slice"}), &control);
    assert_eq!(call.verb(), RunnerVerb::ReadInstructions);
    assert_eq!(call.owner(), Some(&owner));
    assert_eq!(call.class(), &RunnerClass::from(control.class()));
    assert_eq!(call.budget(), Some(deadline));
    cancellation.cancel();
    assert!(call.cancellation().is_cancelled());
    preempt.send(ToolPreempt::Notice(true)).unwrap();
    assert_eq!(*call.preempt().borrow(), ToolPreempt::Notice(true));
}

#[test]
fn runner_backend_accepts_each_os_and_rejects_crossed_containment() {
    struct NoCalls;
    impl RunnerLink for NoCalls {
        fn call(&self, _: RunnerCall) -> RunnerCallFuture {
            panic!("descriptor admission must not call the runner")
        }
    }
    for (os, filesystem, crossed) in [
        (
            "macos",
            "HostPathPolicyOnly",
            "LinuxDescriptorRelativeNoFollow",
        ),
        (
            "linux",
            "LinuxDescriptorRelativeNoFollow",
            "HostPathPolicyOnly",
        ),
    ] {
        let mut wire = serde_json::to_value(ExecutionBackendDescriptor::local_runner()).unwrap();
        wire["runner_id"] = json!("remote");
        wire["operating_system"] = json!(os);
        wire["containment"]["filesystem"] = json!(filesystem);
        let backend = RunnerBackend::new(wire.clone(), Arc::new(NoCalls)).unwrap();
        assert_eq!(backend.identity().descriptor().operating_system(), os);
        let persisted = serde_json::to_value(backend.identity().descriptor()).unwrap();
        assert_eq!(persisted, wire);
        assert_eq!(
            serde_json::from_value::<ExecutionBackendDescriptor>(persisted).unwrap(),
            *backend.identity().descriptor()
        );
        wire["containment"]["filesystem"] = json!(crossed);
        assert!(RunnerBackend::new(wire.clone(), Arc::new(NoCalls)).is_err());
        wire["containment"]["filesystem"] = json!(filesystem);
        wire["path_format"] = json!("WindowsUtf8");
        assert!(RunnerBackend::new(wire.clone(), Arc::new(NoCalls)).is_err());
        wire["path_format"] = json!("UnixUtf8");
        wire["semantic_revision"] = json!(999);
        assert!(RunnerBackend::new(wire, Arc::new(NoCalls)).is_err());
    }
    // A runner on an unsupported platform is refused, consistent containment
    // or not: the OS tag the prompt states is linux or macos.
    let mut wire = serde_json::to_value(ExecutionBackendDescriptor::local_runner()).unwrap();
    wire["runner_id"] = json!("remote");
    wire["operating_system"] = json!("freebsd");
    wire["containment"]["filesystem"] = json!("HostPathPolicyOnly");
    assert!(RunnerBackend::new(wire, Arc::new(NoCalls)).is_err());
}

/// A link that answers each call by serving it from `runner`, in process.
struct DirectLink {
    runner: ExecutionEnvironment,
}

impl RunnerLink for DirectLink {
    fn call(&self, call: RunnerCall) -> RunnerCallFuture {
        let served = if call.verb() == RunnerVerb::ProbeWorkspace {
            serve_probe(call.payload().clone(), &|_| true)
        } else {
            serve(
                &self.runner,
                call.verb().as_str(),
                call.payload().clone(),
                OperationContext::new(call.cancellation().clone()),
            )
        };
        Box::pin(async move {
            served.await.map_err(|failure| match failure {
                ServeFailure::Unsupported => RunnerFailure::Unsupported,
                ServeFailure::Backend { error, .. } => RunnerFailure::Backend(error),
            })
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_workspace_identity_never_requires_a_host_path_and_local_bytes_stay_identical() {
    struct RemoteProbe;
    impl RunnerLink for RemoteProbe {
        fn call(&self, call: RunnerCall) -> RunnerCallFuture {
            let answer = match call.payload()["op"].as_str() {
                Some("canonicalize") => {
                    let path = Path::new(call.payload()["path"].as_str().unwrap())
                        .components()
                        .collect::<std::path::PathBuf>();
                    Ok(json!({"path": path}))
                }
                Some("filesystem_identity") => Ok(json!({"device": 123, "inode": 456})),
                _ => Err(RunnerFailure::Unsupported),
            };
            Box::pin(std::future::ready(answer))
        }
    }
    let root = tempfile::tempdir().unwrap();
    let direct = ExecutionEnvironment::host(scope(), root.path(), ".", config()).unwrap();
    let old_policy = crate::WorkspacePolicy::host(root.path(), ".").unwrap();
    let probed_policy =
        crate::WorkspacePolicy::on_runner(root.path(), Path::new("."), &crate::LocalWorkspaceProbe)
            .unwrap();
    let old = ExecutionEnvironment::from_workspace_and_backend(
        scope(),
        old_policy,
        config(),
        direct.operation_backend.clone(),
    )
    .unwrap();
    let probed = ExecutionEnvironment::from_workspace_and_backend(
        scope(),
        probed_policy,
        config(),
        direct.operation_backend.clone(),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_vec(old.descriptor()).unwrap(),
        serde_json::to_vec(probed.descriptor()).unwrap()
    );
    let absent = root.path().join("remote-only");
    assert!(!absent.exists());
    for (os, filesystem) in [
        ("macos", "HostPathPolicyOnly"),
        ("linux", "LinuxDescriptorRelativeNoFollow"),
    ] {
        let mut descriptor =
            runner_descriptor(&direct, RunnerId::new("remote-probe").unwrap()).unwrap();
        descriptor["operating_system"] = json!(os);
        descriptor["containment"]["filesystem"] = json!(filesystem);
        let backend = Arc::new(RunnerBackend::new(descriptor, Arc::new(RemoteProbe)).unwrap());
        let remote = runner_environment(scope(), &absent, ".", config(), backend).unwrap();
        assert_eq!(remote.descriptor().root_object().device(), 123);
        assert_eq!(remote.descriptor().root_object().inode(), 456);
        let bytes = serde_json::to_vec(remote.descriptor()).unwrap();
        let restored = serde_json::from_slice(&bytes).unwrap();
        assert!(remote.matches_descriptor(&restored));
        assert_eq!(bytes, serde_json::to_vec(&restored).unwrap());
        assert_eq!(restored.backend().operating_system(), os);
    }
    assert!(!absent.exists());
}

fn scope() -> ExecutionEnvironmentScope {
    ExecutionEnvironmentScope::Run(RunId::from_str("00000000-0000-0000-0000-000000000041").unwrap())
}

fn config() -> ExecutionEnvironmentConfig {
    ExecutionEnvironmentConfig::new(ExecutionEnvironmentLimits::default())
}

/// The direct environment and one whose operations run through the seam on
/// a second environment over the same workspace.
fn pair(root: &Path) -> (ExecutionEnvironment, ExecutionEnvironment) {
    let direct = ExecutionEnvironment::host(scope(), root, ".", config()).unwrap();
    let runner = ExecutionEnvironment::host(scope(), root, ".", config()).unwrap();
    let descriptor = runner_descriptor(&runner, RunnerId::new("loopback").unwrap()).unwrap();
    let backend = RunnerBackend::new(descriptor, Arc::new(DirectLink { runner })).unwrap();
    let remote = runner_environment(scope(), root, ".", config(), Arc::new(backend)).unwrap();
    (direct, remote)
}

fn control() -> OperationContext {
    OperationContext::new(CancellationToken::new())
}

fn limits() -> RepositoryQueryLimits {
    RepositoryQueryLimits::new(100, 100, 1 << 20, 1 << 22, 100, 4096, 1 << 20).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_seam_answers_each_verb_as_the_direct_backend_does() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("a.txt"), "alpha\nbeta needle\n").unwrap();
    let (direct, remote) = pair(workspace.path());
    assert_eq!(
        remote
            .descriptor()
            .backend()
            .runner_id()
            .map(RunnerId::as_str),
        Some("loopback")
    );

    let read = || WorkspaceReadSliceRequest::start("a.txt", 4).unwrap();
    let (left, right) = (
        direct.read_workspace(read(), control()).await.unwrap(),
        remote.read_workspace(read(), control()).await.unwrap(),
    );
    assert_eq!(left, right);
    let resume = || WorkspaceReadSliceRequest::resume(left.next().unwrap().clone(), 64).unwrap();
    assert_eq!(
        direct.read_workspace(resume(), control()).await.unwrap(),
        remote.read_workspace(resume(), control()).await.unwrap()
    );

    for query in [
        RepositoryQuery::new(".", "needle", RepositoryMatchCase::Sensitive, limits()).unwrap(),
        RepositoryQuery::regex(".", "^be", RepositoryMatchCase::AsciiInsensitive, limits())
            .unwrap()
            .with_path_glob("*.txt")
            .unwrap(),
        RepositoryQuery::list(".", None, 2, limits()).unwrap(),
    ] {
        assert_eq!(
            direct
                .query_repository(query.clone(), control())
                .await
                .unwrap(),
            remote.query_repository(query, control()).await.unwrap()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_seam_runs_processes_and_mutations_as_the_direct_backend_does() {
    let workspace = tempfile::tempdir().unwrap();
    let (direct, remote) = pair(workspace.path());
    let process = LiteralProcessRequest::new(
        "/bin/sh",
        [
            "-c".to_owned(),
            "cat; echo out; echo err >&2; exit 3".to_owned(),
        ],
        ".",
        b"in\n".to_vec(),
        LiteralProcessIntent::default(),
    )
    .unwrap();
    assert_eq!(
        direct
            .execute_literal_process(process.clone(), control())
            .await
            .unwrap(),
        remote
            .execute_literal_process(process, control())
            .await
            .unwrap()
    );

    let created = WorkspaceMutationTransaction::new([WorkspaceMutation::new(
        "b.txt",
        WorkspaceExpectedFileState::Missing,
        WorkspaceReplacement::content("bee"),
    )
    .unwrap()])
    .unwrap();
    let result = remote
        .mutate_workspace(created.clone(), control())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(workspace.path().join("b.txt")).unwrap(),
        b"bee"
    );
    let conflict = remote
        .mutate_workspace(created.clone(), control())
        .await
        .unwrap_err();
    let direct_conflict = direct
        .mutate_workspace(created, control())
        .await
        .unwrap_err();
    assert_eq!(conflict.kind(), direct_conflict.kind());
    assert_eq!(
        conflict.proven_no_effect(),
        direct_conflict.proven_no_effect()
    );
    assert_eq!(
        conflict.workspace_conflict_path(),
        direct_conflict.workspace_conflict_path()
    );
    assert_eq!(result.items().len(), 1);

    let missing = || WorkspaceReadSliceRequest::start("absent.txt", 4).unwrap();
    let (left, right) = (
        direct
            .read_workspace(missing(), control())
            .await
            .unwrap_err(),
        remote
            .read_workspace(missing(), control())
            .await
            .unwrap_err(),
    );
    assert_eq!(
        (left.kind(), left.message()),
        (right.kind(), right.message())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_without_streams_carries_no_services() {
    let workspace = tempfile::tempdir().unwrap();
    let (_, remote) = pair(workspace.path());
    let request = crate::ServiceProcessRequest::new(
        "/bin/cat",
        Vec::<String>::new(),
        Vec::<(crate::EnvironmentVariableName, String)>::new(),
        Vec::<(crate::EnvironmentVariableName, crate::ServiceSecretValue)>::new(),
        1024,
    )
    .unwrap();
    let error = remote.spawn_service(request, control()).await.unwrap_err();
    assert_eq!(error.kind(), ExecutionBackendErrorKind::Unsupported);
    assert!(error.proven_no_effect());
}

#[test]
fn a_runner_backend_presents_only_a_named_runner() {
    let workspace = tempfile::tempdir().unwrap();
    let runner = ExecutionEnvironment::host(scope(), workspace.path(), ".", config()).unwrap();
    let link = || -> Arc<dyn RunnerLink> {
        Arc::new(DirectLink {
            runner: runner.clone(),
        })
    };
    assert!(runner_descriptor(&runner, RunnerId::local()).is_err());
    let mut local = serde_json::to_value(runner.descriptor().backend()).unwrap();
    assert!(RunnerBackend::new(local.clone(), link()).is_err());
    local["kind"] = json!("deterministic_fake");
    assert!(RunnerBackend::new(local, link()).is_err());
    assert!(RunnerBackend::new(json!({"kind": "runner"}), link()).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_runner_side_refuses_another_workspace_and_unknown_verbs() {
    let workspace = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let runner = ExecutionEnvironment::host(scope(), workspace.path(), ".", config()).unwrap();
    let request = wire::to_value(&WorkspaceReadSliceRequest::start("a", 1).unwrap()).unwrap();
    let payload = json!({
        "root": other.path().canonicalize().unwrap().to_str().unwrap(),
        "cwd": other.path().canonicalize().unwrap().to_str().unwrap(),
        "request": request,
    });
    match serve(&runner, "workspace.read", payload.clone(), control()).await {
        Err(ServeFailure::Backend {
            error,
            proven_no_effect,
        }) => {
            assert!(proven_no_effect);
            assert_eq!(
                wire::decode_error(error).kind(),
                ExecutionBackendErrorKind::WorkspacePolicy
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        serve(&runner, "process.start", payload, control()).await,
        Err(ServeFailure::Unsupported)
    );
}

#[test]
fn every_verb_has_one_wire_name() {
    for verb in RunnerVerb::ALL {
        assert_eq!(RunnerVerb::parse(verb.as_str()), Some(verb));
    }
    assert_eq!(RunnerVerb::parse("process.spawn"), None);
    assert_eq!(
        RunnerVerb::ALL
            .iter()
            .filter(|verb| verb.family() == RunnerVerbFamily::Environment)
            .count(),
        5
    );
}

#[test]
fn wire_values_refuse_what_no_constructor_produces() {
    let query = wire::to_value(
        &RepositoryQuery::new(".", "x", RepositoryMatchCase::Sensitive, limits()).unwrap(),
    )
    .unwrap();
    let mut listed = query.clone();
    listed["list_only"] = json!(true);
    assert!(wire::decode_query(&listed).is_err());
    let mut traversal = query;
    traversal["root"] = json!("../outside");
    assert!(wire::decode_query(&traversal).is_err());
    assert!(
        wire::decode_read_request(
            json!({"path": "a", "expected": null, "offset": 3, "max_bytes": 1})
        )
        .is_err()
    );
    assert!(
        wire::decode_read_slice(json!({
            "content": {"byte_len": 1, "digest": null}, "offset": 0, "bytes": "", "next": null
        }))
        .is_err()
    );
    let error = wire::decode_error(json!({"kind": "teleported", "message": "x",
        "proven_no_effect": true, "conflict_path": null}));
    assert_eq!(error.kind(), ExecutionBackendErrorKind::RecoveryRequired);
    assert!(!error.proven_no_effect());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_environment_refuses_every_process_start() {
    let workspace = tempfile::tempdir().unwrap();
    let (_, remote) = pair(workspace.path());
    let sessions = remote.joined_process_sessions().unwrap();
    let request = crate::JoinedProcessStartRequest::new(
        crate::JoinedProcessCommand::literal(
            "/bin/sh",
            ["-c".to_owned(), "printf ran > ran.txt".to_owned()],
        )
        .unwrap(),
        ".",
        Vec::new(),
        false,
        crate::JoinedProcessTerminalMode::Pipes,
    )
    .unwrap();
    let error = sessions.start(request, control()).unwrap_err();
    assert_eq!(error.kind(), ExecutionBackendErrorKind::Unsupported);
    assert!(error.proven_no_effect());
    assert!(!workspace.path().join("ran.txt").exists());
    assert_eq!(sessions.jobs(), Vec::new());
}

#[tokio::test(flavor = "current_thread")]
async fn validated_runner_backend_builds_without_blocking_probe_and_supports_async_sessions() {
    use plakous_model::{BranchId, LineId};

    struct NoCalls;
    impl RunnerLink for NoCalls {
        fn call(&self, _: RunnerCall) -> RunnerCallFuture {
            panic!("validated construction must not call the runner")
        }
    }

    let mut descriptor = serde_json::to_value(ExecutionBackendDescriptor::local_runner()).unwrap();
    descriptor["runner_id"] = json!("remote-validated");
    let backend = Arc::new(
        RunnerBackend::new(descriptor.clone(), Arc::new(NoCalls))
            .unwrap()
            .validated(),
    );
    assert!(backend.is_validated());
    assert!(backend.runtime.is_none());

    // Calling `running_on` after `validated` must clear the validated flag so the two modes
    // never conflict.
    let reattached = RunnerBackend::new(descriptor, Arc::new(NoCalls))
        .unwrap()
        .validated()
        .running_on(tokio::runtime::Handle::current());
    assert!(!reattached.is_validated());
    assert!(reattached.runtime.is_some());

    let id = "00000000-0000-0000-0000-000000000041";
    let env = runner_environment_validated(
        scope(),
        "/virtual/validated-workspace",
        "/virtual/validated-workspace",
        config(),
        backend,
    )
    .unwrap()
    .with_line_owner(LineOwner::new(
        LineId::from_str(id).unwrap(),
        1,
        BranchId::from_str(id).unwrap(),
        1,
    ));
    assert!(env.pins_runner_root());
    // Must succeed without blocking on a separate runtime and without starting background watch_jobs.
    let sessions = env.joined_process_sessions().unwrap();
    assert!(!sessions.follows_job_events());
    assert!(crate::internal::awaits_runner_in_place(&sessions));
    assert!(sessions.join_all().is_ok());
}
