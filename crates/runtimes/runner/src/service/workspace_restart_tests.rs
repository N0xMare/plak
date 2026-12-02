#![allow(clippy::unwrap_used, reason = "isolated runner restart fixture")]

use super::*;
use crate::{ClientWindows, Loopback};
use plakous_tools::internal::runner::{RunnerCall, RunnerSessions, runner_environment};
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
    let daemon = |boot| daemon(&runner_root, scope, version.clone(), boot);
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

fn daemon(
    root: &Path,
    scope: ExecutionEnvironmentScope,
    version: VersionTriple,
    boot: &str,
) -> RunnerService {
    let admitted = root.to_path_buf();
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
            workspaces: Some(Arc::new(move |root, cwd| {
                if !root.starts_with(&admitted) {
                    return Err(plakous_tools::internal::runner::workspace_refusal());
                }
                ExecutionEnvironment::host(scope, root, cwd, ExecutionEnvironmentConfig::default())
            })),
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
