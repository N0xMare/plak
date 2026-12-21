#![allow(clippy::unwrap_used, reason = "isolated runner restart fixture")]

use super::*;
use crate::fixture::WorkspaceFactory;
use crate::{ClientWindows, Loopback};
use plakous_tools::internal::runner::{
    RunnerCall, RunnerSessions, runner_environment, runner_environment_validated,
};
use plakous_tools::{
    ExecutionBackendErrorKind, ExecutionEnvironmentConfig, ExecutionEnvironmentScope,
    JoinedProcessCommand, JoinedProcessOutputCursor, JoinedProcessShellProfile,
    JoinedProcessStartRequest, JoinedProcessTerminalMode,
};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_loss_reopens_process_line_in_its_workspace() {
    let directory = tempfile::tempdir().unwrap();
    let runner_root = directory.path().canonicalize().unwrap();
    let workspace = runner_root.join("checkout");
    let other = runner_root.join("other");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&other).unwrap();
    let scope =
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000001".parse().unwrap());
    let version = VersionTriple::current("workspace-restart", "test");
    let daemon = |boot| daemon(&runner_root, scope, version.clone(), boot, true);
    let bind = |instance: &str| Bind {
        host_id: "host".into(),
        host_instance: instance.into(),
        version: version.clone(),
        inspect: false,
    };
    let owner = |generation, fence| {
        plakous_tools::LineOwner::new(
            "00000000-0000-0000-0000-0000000000a1".parse().unwrap(),
            generation,
            "00000000-0000-0000-0000-0000000000b1".parse().unwrap(),
            fence,
        )
    };
    let port = |link: &Loopback, workspace: &Path, cwd: &Path, owner| {
        let backend = link.backend();
        let environment = runner_environment(
            scope,
            workspace,
            cwd,
            ExecutionEnvironmentConfig::default(),
            backend.clone(),
        )
        .unwrap();
        RunnerSessions::new(&backend, &environment, owner)
    };
    let before = daemon("first-boot");
    let first = Loopback::join(before.clone(), bind("first"), ClientWindows::default())
        .await
        .unwrap();
    let cwd = Path::new(".");
    let expected = workspace.to_str().unwrap();
    assert_shell(
        &port(&first, &workspace, cwd, owner(1, 1)),
        "pwd",
        expected,
        1,
    )
    .await;
    first.sever();
    before.shutdown().await;

    let restarted = daemon("second-boot");
    let second = Loopback::join(
        restarted.clone(),
        bind("after-loss"),
        ClientWindows::default(),
    )
    .await
    .unwrap();
    let recovery_owner = owner(2, 2);
    // Lease-only recovery can settle a stop before full open has a tool environment.
    second
        .backend()
        .link()
        .call(RunnerCall::recorded_control(
            RunnerVerb::JobsStop,
            json!({"session": null, "reason": "user", "grace_ms": 200}),
            recovery_owner,
            "recorded-stop".into(),
        ))
        .await
        .unwrap();
    let continued = port(&second, &workspace, cwd, owner(2, 3));
    assert_eq!(continued.jobs().await.unwrap(), Vec::new());
    assert_shell(&continued, "pwd", expected, 2).await;
    let outside = other.join("marker");
    std::fs::write(&outside, "outside").unwrap();
    assert_shell(
        &continued,
        &format!("cat '{}'", outside.display()),
        "outside",
        3,
    )
    .await;
    second.sever();

    let third = Loopback::join(
        restarted.clone(),
        bind("after-handoff"),
        ClientWindows::default(),
    )
    .await
    .unwrap();
    let followup_owner = owner(3, 4);
    let followup = port(&third, &workspace, cwd, followup_owner);
    assert_shell(&followup, "pwd", expected, 4).await;
    std::fs::create_dir(workspace.join("subdir")).unwrap();
    for (sequence, root, cwd, field) in [
        (
            5,
            other.as_path(),
            cwd,
            "workspace root and working directory",
        ),
        (
            6,
            workspace.as_path(),
            Path::new("subdir"),
            "workspace working directory",
        ),
    ] {
        let wrong = port(&third, root, cwd, followup_owner);
        let refusal = wrong
            .start(shell("pwd"), effect(sequence))
            .await
            .unwrap_err();
        assert_eq!(refusal.kind(), ExecutionBackendErrorKind::WorkspacePolicy);
        assert!(refusal.proven_no_effect());
        let message = refusal.message().as_str();
        assert!(message.contains(&format!("canonical {field}")));
        assert!(message.contains(&format!("presented a different {field}")));
        assert!(!message.contains(runner_root.to_str().unwrap()));
    }
    third.sever();
    restarted.shutdown().await;
}

#[tokio::test]
async fn workspace_observations_validate_an_existing_line() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let checkout = root.join("checkout");
    std::fs::create_dir(&checkout).unwrap();
    let service = observation_runner(&root, true);
    snapshot(&service, envelope(&checkout, &checkout))
        .await
        .unwrap();

    // Both roots could serve this working directory, but only one owns the line.
    let wrong = envelope(&root, &checkout);
    assert_workspace_refusal(snapshot(&service, wrong.clone()).await, "workspace root");
    assert_workspace_refusal(
        service
            .watch_jobs(
                "host",
                0,
                "line",
                &wrong,
                OperationContext::new(CancellationToken::new()),
            )
            .await,
        "workspace root",
    );
    snapshot(&service, envelope(&checkout, &checkout))
        .await
        .unwrap();
}

#[tokio::test]
async fn workspace_observations_cannot_bind_a_cold_line_to_a_mismatch() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let checkout = root.join("checkout");
    std::fs::create_dir(&checkout).unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&checkout, &alias).unwrap();

    let factory = observation_runner(&root, true);
    assert_workspace_refusal(
        snapshot(&factory, envelope(&alias, &checkout)).await,
        "workspace root",
    );
    assert_eq!(factory.lines(Some("host")).await, Vec::new());
    snapshot(&factory, envelope(&checkout, &checkout))
        .await
        .unwrap();

    let default_only = observation_runner(&root, false);
    assert_workspace_refusal(
        snapshot(&default_only, envelope(&checkout, &checkout)).await,
        "workspace root and working directory",
    );
    assert_eq!(default_only.lines(Some("host")).await, Vec::new());
    snapshot(&default_only, envelope(&root, &root))
        .await
        .unwrap();
}

/// A workspace deleted and recreated at the same path is a new root: a new
/// line there opens on it, while a line bound to the old root still refuses
/// to touch it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recreated_workspace_opens_a_new_line_and_refuses_the_old_one() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let checkout = root.join("checkout");
    std::fs::create_dir(&checkout).unwrap();
    let scope =
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000001".parse().unwrap());
    let version = VersionTriple::current("workspace-recreated", "test");
    let service = daemon(&root, scope, version.clone(), "boot", true);
    let bind = Bind {
        host_id: "host".into(),
        host_instance: "first".into(),
        version,
        inspect: false,
    };
    let link = Loopback::join(service.clone(), bind, ClientWindows::default())
        .await
        .unwrap();
    let owner = |line: &str, fence| {
        plakous_tools::LineOwner::new(
            line.parse().unwrap(),
            1,
            "00000000-0000-0000-0000-0000000000b1".parse().unwrap(),
            fence,
        )
    };
    let port = |owner| {
        let backend = link.backend();
        let environment = runner_environment(
            scope,
            &checkout,
            Path::new("."),
            ExecutionEnvironmentConfig::default(),
            backend.clone(),
        )
        .unwrap();
        RunnerSessions::new(&backend, &environment, owner)
    };
    // As a hosted Tree reads a file: the runner alone checks the root.
    let read = |owner| {
        let environment = runner_environment_validated(
            scope,
            &checkout,
            Path::new("."),
            ExecutionEnvironmentConfig::default(),
            link.backend(),
        )
        .unwrap()
        .with_line_owner(owner);
        let request = plakous_tools::WorkspaceReadSliceRequest::start("marker", 64).unwrap();
        let control = OperationContext::new(CancellationToken::new()).with_owner(owner);
        environment.read_workspace(request, control)
    };
    let expected = checkout.to_str().unwrap().to_owned();
    let first = owner("00000000-0000-0000-0000-0000000000a1", 1);
    let old = port(first);
    assert_shell(&old, "pwd", &expected, 1).await;
    let running = old.start(shell("sleep 30"), effect(3)).await.unwrap();

    // The old root stays, so the new one cannot reuse its inode.
    std::fs::rename(&checkout, root.join("old")).unwrap();
    std::fs::create_dir(&checkout).unwrap();
    std::fs::write(checkout.join("marker"), "new root").unwrap();

    let refused_start = old.start(shell("pwd"), effect(4)).await.unwrap_err();
    let polled = old
        .poll_from(
            running,
            JoinedProcessOutputCursor::new(0),
            4096,
            8,
            Duration::ZERO,
            OperationContext::new(CancellationToken::new()),
        )
        .await
        .unwrap();
    assert!(!polled.status().is_terminal());
    old.stop_jobs(plakous_tools::JobStopReason::User, Duration::ZERO)
        .await
        .unwrap();

    let second = owner("00000000-0000-0000-0000-0000000000a2", 2);
    let new = port(second);
    assert_eq!(new.jobs().await.unwrap(), Vec::new());
    assert_shell(&new, "pwd", &expected, 2).await;
    assert_eq!(&**read(second).await.unwrap().bytes(), b"new root");
    let refused = read(first).await.unwrap_err();
    assert_eq!(refused.kind(), ExecutionBackendErrorKind::IdentityMismatch);
    assert_eq!(refused_start, refused);
    link.sever();
    service.shutdown().await;
}

#[tokio::test]
async fn workspace_free_watch_refuses_on_cold_and_bound_lines() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let service = observation_runner(&root, true);
    assert_eq!(
        service
            .watch_jobs(
                "host",
                0,
                "line",
                &json!({}),
                OperationContext::new(CancellationToken::new())
            )
            .await,
        Err(ServeFailure::Unsupported)
    );
    assert_eq!(service.lines(Some("host")).await, Vec::new());
    snapshot(&service, envelope(&root, &root)).await.unwrap();
    assert_eq!(
        service
            .watch_jobs(
                "host",
                0,
                "line",
                &json!({}),
                OperationContext::new(CancellationToken::new())
            )
            .await,
        Err(ServeFailure::Unsupported)
    );
}

fn observation_runner(root: &Path, with_factory: bool) -> RunnerService {
    daemon(
        root,
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000001".parse().unwrap()),
        VersionTriple::current("workspace-observations", "test"),
        "boot",
        with_factory,
    )
}

fn envelope(root: &Path, cwd: &Path) -> Value {
    json!({"root": root, "cwd": cwd, "request": {}})
}

async fn snapshot(service: &RunnerService, payload: Value) -> Result<Value, ServeFailure> {
    service
        .sessions(
            "host",
            "line",
            RunnerVerb::JobsSnapshot,
            payload,
            OperationContext::new(CancellationToken::new()),
        )
        .await
}

fn assert_workspace_refusal(result: Result<Value, ServeFailure>, field: &str) {
    let Err(ServeFailure::Backend {
        error,
        proven_no_effect,
    }) = result
    else {
        panic!("expected a workspace mismatch, got {result:?}");
    };
    assert!(proven_no_effect);
    assert_eq!(error["kind"], "workspace_policy");
    assert_eq!(
        error["message"],
        format!(
            "workspace identity mismatch: expected the runner's canonical {field}, but the request presented a different {field}; check the session's runner placement and workspace"
        )
    );
}

fn daemon(
    root: &Path,
    scope: ExecutionEnvironmentScope,
    version: VersionTriple,
    boot: &str,
    with_factory: bool,
) -> RunnerService {
    let workspaces = with_factory.then(|| {
        let admitted = root.to_path_buf();
        let factory: Arc<WorkspaceFactory> = Arc::new(move |root, cwd| {
            if !root.starts_with(&admitted) {
                return Err(plakous_tools::internal::runner::workspace_refusal());
            }
            ExecutionEnvironment::host(scope, root, cwd, ExecutionEnvironmentConfig::default())
        });
        factory
    });
    RunnerService::with_options(
        ExecutionEnvironment::host(scope, root, ".", ExecutionEnvironmentConfig::default())
            .unwrap(),
        RunnerIdentity {
            runner_id: RunnerId::new("paired").unwrap(),
            version,
            boot_id: boot.into(),
            binary_id: None,
        },
        RunnerOptions {
            workspaces,
            ..RunnerOptions::default()
        },
    )
    .unwrap()
}

fn shell(script: &str) -> JoinedProcessStartRequest {
    JoinedProcessStartRequest::new(
        JoinedProcessCommand::shell(
            JoinedProcessShellProfile::new("/bin/sh", ["-c".to_owned()]).unwrap(),
            script,
        )
        .unwrap(),
        ".",
        Vec::new(),
        false,
        JoinedProcessTerminalMode::Pipes,
    )
    .unwrap()
}

fn effect(sequence: u128) -> OperationContext {
    OperationContext::new(CancellationToken::new()).with_class(OperationClass::EffectCall {
        call_id: CallId::from_str(&format!("00000000-0000-0000-0000-{sequence:012x}")).unwrap(),
        attempt_id: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
    })
}

async fn assert_shell(port: &RunnerSessions, script: &str, expected: &str, sequence: u128) {
    let process = port.start(shell(script), effect(sequence)).await.unwrap();
    let output = tokio::time::timeout(Duration::from_secs(5), async {
        let mut cursor = JoinedProcessOutputCursor::new(0);
        let mut output = Vec::new();
        loop {
            let polled = port
                .poll_from(
                    process,
                    cursor,
                    4096,
                    8,
                    Duration::from_millis(20),
                    OperationContext::new(CancellationToken::new()),
                )
                .await
                .unwrap();
            for record in polled.records() {
                output.extend_from_slice(record.bytes());
            }
            cursor = polled.next_cursor();
            if polled.status().is_terminal() {
                return output;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(std::str::from_utf8(&output).unwrap().trim(), expected);
}
