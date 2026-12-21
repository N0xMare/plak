use super::*;
use crate::fixture::{ClientWindows, Loopback};
use crate::{RunnerIdentity, RunnerOptions, RunnerService, RunnerServices};
use plakous::runner::protocol::{Bind, VersionTriple};
use plakous::tools::runner::{RunnerCall, RunnerFailure};
use plakous::tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, RunnerId,
};
use std::path::Path;
use std::sync::Arc;

#[test]
fn instruction_chain_requires_single_normal_names() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("sub")).unwrap();
    let read = |name: &str| {
        answer_node(
            &json!({
                "op": "read_instruction_chain", "path": bytes(root.path()),
                "components": [hex(name.as_bytes())], "limit": 1024,
            }),
            None,
            &|path| path == root.path(),
        )
    };
    assert!(read("sub").is_ok());
    for name in [
        "", ".", "..", "/", "/sub", "sub/", "sub/.", "sub/file", "a\0b",
    ] {
        assert!(
            matches!(read(name), Err(ServeFailure::Unsupported)),
            "{name:?}"
        );
    }
}

fn runner_serving(
    runtime: &tokio::runtime::Runtime,
    workspace: &Path,
    login_home: Option<&Path>,
) -> (RunnerServices, Loopback) {
    let admitted = workspace.to_path_buf();
    let admits: Arc<dyn Fn(&Path) -> bool + Send + Sync> =
        Arc::new(move |path: &Path| path.is_absolute() && path.starts_with(&admitted));
    let extension = runner_extension(
        crate::remote_vcs::vcs_runner_extension(admits.clone(), None),
        admits,
        login_home.map(Path::to_path_buf),
    );
    let version = VersionTriple::current("remote-skills", "debug");
    let service = RunnerService::with_options(
        ExecutionEnvironment::host(
            ExecutionEnvironmentScope::Run(uuid::Uuid::new_v4().try_into().unwrap()),
            workspace,
            ".",
            ExecutionEnvironmentConfig::default(),
        )
        .unwrap(),
        RunnerIdentity {
            runner_id: RunnerId::new("remote").unwrap(),
            version: version.clone(),
            boot_id: "boot".into(),
            binary_id: None,
        },
        RunnerOptions {
            extension: Some(extension),
            ..RunnerOptions::default()
        },
    )
    .unwrap();
    let client = runtime
        .block_on(Loopback::join(
            service,
            Bind {
                host_id: "host".into(),
                host_instance: "instance".into(),
                version,
                inspect: false,
            },
            ClientWindows::default(),
        ))
        .unwrap();
    (
        RunnerServices::new(client.backend(), runtime.handle().clone()),
        client,
    )
}

fn write_skill(root: &Path, name: &str) {
    let directory = root.join(".agents/skills").join(name);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: The {name} skill.\n---\nSteps.\n"),
    )
    .unwrap();
}

#[test]
fn remote_skills_raw_instruction_reads_refuse_escaping_links_and_non_root_paths() {
    let root = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root.path()).unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let home = root.join("runner-home");
    write_skill(&home, "inside");
    let outside = root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("SKILL.md"), "not served").unwrap();
    let user_root = home.join(".agents/skills");
    std::os::unix::fs::symlink(&outside, user_root.join("escape")).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (services, client) = runner_serving(&runtime, &workspace, Some(&home));
    for (path, reason) in [
        (
            user_root.join("escape/SKILL.md"),
            "outside the skills directory",
        ),
        (outside.join("SKILL.md"), "does not serve this workspace"),
    ] {
        for op in ["read_file", "directory_entries"] {
            let payload = json!({"op": op, "path": bytes(&path), "max_len": 1024, "limit": 1024});
            let failure = runtime
                .block_on(
                    services
                        .backend()
                        .link()
                        .call(RunnerCall::unkeyed(RunnerVerb::ReadInstructions, payload)),
                )
                .unwrap_err();
            assert!(
                matches!(failure, RunnerFailure::Backend(ref error)
                if error["message"].as_str().is_some_and(|message| message.contains(reason))),
                "{op}: {failure:?}"
            );
        }
    }
    drop(client);
}
