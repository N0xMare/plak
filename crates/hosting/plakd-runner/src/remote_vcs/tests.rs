use std::collections::BTreeMap;
use std::path::Path;

use crate::fixture::{ClientWindows, Loopback};
use crate::{RunnerIdentity, RunnerOptions, RunnerService};
use plakous::runner::protocol::{Bind, VersionTriple};
use plakous::tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, RunnerId,
};

use super::*;
use crate::workspace::occupancy_vcs::VcsErrorKind;
use plakous::tools::runner::{RunnerCall, RunnerFailure, RunnerLink};

/// A loopback runner serving the tree's version control for the paths
/// `admits` accepts, and its link.
fn runner(
    root: &Path,
    admits: Arc<VcsPathAdmission>,
) -> (tokio::runtime::Runtime, Loopback, Arc<dyn RunnerLink>) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let scope =
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000082".parse().unwrap());
    let service = RunnerService::with_options(
        ExecutionEnvironment::host(scope, root, ".", ExecutionEnvironmentConfig::default())
            .unwrap(),
        RunnerIdentity {
            runner_id: RunnerId::new("loopback").unwrap(),
            version: VersionTriple::current("remote-vcs", "test"),
            boot_id: "boot-1".into(),
            binary_id: None,
        },
        RunnerOptions {
            extension: Some(vcs_runner_extension(admits, None)),
            ..RunnerOptions::default()
        },
    )
    .unwrap();
    let loopback = runtime
        .block_on(Loopback::join(
            service,
            Bind {
                host_id: "host-1".into(),
                host_instance: "instance-1".into(),
                version: VersionTriple::current("remote-vcs", "test"),
                inspect: false,
            },
            ClientWindows::default(),
        ))
        .unwrap();
    let link = loopback.backend().link();
    (runtime, loopback, link)
}

/// Each effect step runs at most once per key: the same key sent again
/// after its answer runs nothing, and another key runs again.
#[test]
fn an_effect_step_runs_once_per_key() {
    let root = tempfile::tempdir().unwrap();
    let (runtime, _loopback, link) = runner(root.path(), Arc::new(|_| true));
    let hook = |key: &str| {
        RunnerCall::tree(
            RunnerVerb::VcsEffect,
            serde_json::to_value(VcsCall::MintHook {
                cwd: root.path().to_owned(),
                command: "echo ran >> count".to_owned(),
                env: BTreeMap::new(),
            })
            .unwrap(),
            "tree1",
            key,
        )
    };
    runtime.block_on(async {
        link.call(hook("plak:vcs_stage:a/0")).await.unwrap();
        // The answer was taken, so the key is spent: sent again it runs
        // nothing, and says so rather than running a second time.
        assert!(matches!(
            link.call(hook("plak:vcs_stage:a/0")).await,
            Err(RunnerFailure::Spent)
        ));
        link.call(hook("plak:vcs_stage:b/0")).await.unwrap();
    });
    assert_eq!(
        std::fs::read_to_string(root.path().join("count")).unwrap(),
        "ran\nran\n"
    );
}

/// The runner answers only about the paths it admits; any other is
/// unavailable, and an effect there runs nothing. A question sent as an
/// effect is not a call it answers.
#[test]
fn the_runner_answers_only_about_admitted_paths() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let inside = root.path().to_owned();
    let (runtime, _loopback, link) = runner(
        root.path(),
        Arc::new(move |path: &Path| path.starts_with(&inside)),
    );
    let exists = |path: &Path| {
        let link = Arc::clone(&link);
        let call = VcsCall::PathExists {
            path: path.to_owned(),
        };
        async move {
            let answer = link
                .call(RunnerCall::unkeyed(
                    RunnerVerb::VcsRead,
                    serde_json::to_value(call).unwrap(),
                ))
                .await
                .unwrap();
            serde_json::from_value::<Result<bool, VcsError>>(answer).unwrap()
        }
    };
    runtime.block_on(async {
        assert_eq!(exists(root.path()).await, Ok(true));
        let refused = exists(Path::new("/etc")).await.unwrap_err();
        assert_eq!(refused.kind, VcsErrorKind::MintUnavailable);
        assert!(refused.detail.contains("does not serve"), "{refused}");
        // A path that walks out of a root, or a relative one, never reaches
        // the admission.
        let walked = root
            .path()
            .join("..")
            .join(outside.path().file_name().unwrap());
        for path in [walked.as_path(), Path::new("relative")] {
            let refused = exists(path).await.unwrap_err();
            assert_eq!(refused.kind, VcsErrorKind::MintUnavailable, "{path:?}");
        }
        let hook = link
            .call(RunnerCall::tree(
                RunnerVerb::VcsEffect,
                serde_json::to_value(VcsCall::MintHook {
                    cwd: outside.path().to_owned(),
                    command: "touch ran".to_owned(),
                    env: BTreeMap::new(),
                })
                .unwrap(),
                "tree1",
                "plak:vcs:hook",
            ))
            .await
            .unwrap();
        let hook = serde_json::from_value::<Result<(), VcsError>>(hook)
            .unwrap()
            .unwrap_err();
        assert_eq!(hook.kind, VcsErrorKind::MintUnavailable);
        let question = link
            .call(RunnerCall::tree(
                RunnerVerb::VcsEffect,
                serde_json::to_value(VcsCall::PathExists {
                    path: root.path().to_owned(),
                })
                .unwrap(),
                "tree1",
                "plak:vcs:question",
            ))
            .await;
        assert!(question.is_err());
    });
    assert!(
        !outside.path().join("ran").exists(),
        "nothing ran outside the roots"
    );
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// A clone reads its source and writes its folder, so both must lie inside
/// the roots, and a repository on the machine cannot be copied out of a
/// folder the host may not see.
#[test]
fn a_clone_stays_inside_the_roots_at_both_ends() {
    let home = tempfile::tempdir().unwrap();
    let base = home.path().canonicalize().unwrap();
    let root = base.join("root");
    std::fs::create_dir(&root).unwrap();
    let seed = plakous_test_support::vcs::git_repo();
    for bare in [base.join("plak.git"), root.join("plak.git")] {
        let made = std::process::Command::new("git")
            .args(["clone", "--quiet", "--bare"])
            .arg(seed.path())
            .arg(bare)
            .status()
            .unwrap();
        assert!(made.success());
    }
    let served = root.clone();
    let admits = Arc::new(move |path: &Path| {
        crate::home::admitted(std::slice::from_ref(&served), &[], path)
    });
    let (runtime, _loopback, link) = runner(&root, admits);
    let clone = |source: &Path, path: PathBuf| {
        let source = format!("file://{}", source.display());
        let call = VcsCall::Clone {
            repository: plakd_wire_types::projects::Repository::parse(&source).unwrap(),
            path,
        };
        let key = format!("{call:?}");
        let answer = runtime
            .block_on(link.call(RunnerCall::tree(
                RunnerVerb::VcsEffect,
                serde_json::to_value(call).unwrap(),
                "tree1",
                key,
            )))
            .unwrap();
        serde_json::from_value::<Result<(), VcsError>>(answer).unwrap()
    };
    // Sources inside the roots whose repository, or part of it, is not.
    let link = |target: &Path, at: &str| {
        std::os::unix::fs::symlink(target, root.join(at)).unwrap();
    };
    let outside = base.join("plak.git");
    let copy = |at: &str| {
        let copied = std::process::Command::new("cp")
            .arg("-R")
            .args([root.join("plak.git"), root.join(at)])
            .status()
            .unwrap();
        assert!(copied.success());
    };
    link(&outside, "suffixed.git");
    for name in ["linked", "pointed"] {
        std::fs::create_dir(root.join(name)).unwrap();
    }
    link(&outside, "linked/.git");
    std::fs::write(
        root.join("pointed/.git"),
        format!("gitdir: {}\n", outside.display()),
    )
    .unwrap();
    for name in ["objects", "refs"] {
        copy(name);
        std::fs::remove_dir_all(root.join(name).join(name)).unwrap();
        link(&outside.join(name), &format!("{name}/{name}"));
    }
    copy("common");
    std::fs::write(root.join("common/commondir"), text(&outside)).unwrap();
    copy("alternates");
    std::fs::write(
        root.join("alternates/objects/info/alternates"),
        text(&outside.join("objects")),
    )
    .unwrap();
    for name in [
        "suffixed",
        "linked",
        "pointed",
        "objects",
        "refs",
        "common",
        "alternates",
    ] {
        let path = root.join("taken").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        clone(&root.join(name), path.clone()).unwrap_err();
        assert!(!path.exists(), "{name}");
    }
    for (source, path) in [
        (base.join("plak.git"), root.join("plak")),
        (root.join("plak.git"), base.join("plak")),
        (root.join("plak.git"), root.join("other")),
    ] {
        clone(&source, path.clone()).unwrap_err();
        assert!(!path.exists(), "{}", path.display());
    }
    clone(&root.join("plak.git"), root.join("plak")).unwrap();
    assert!(root.join("plak/SEED.txt").is_file());
    // A checkout is a source too, unless it has a link, wherever that leads.
    std::fs::create_dir(root.join("again")).unwrap();
    clone(&root.join("plak"), root.join("again/plak")).unwrap();
    assert!(root.join("again/plak/SEED.txt").is_file());
    link(&root.join("plak/SEED.txt"), "plak/.git/note");
    std::fs::create_dir(root.join("third")).unwrap();
    clone(&root.join("plak"), root.join("third/plak")).unwrap_err();
    assert!(!root.join("third/plak").exists());
}
