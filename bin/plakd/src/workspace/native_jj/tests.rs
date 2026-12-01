pub(super) fn mint(
    launch: &std::path::Path,
    id: &str,
    parent_cwd: &std::path::Path,
    base: Option<&crate::workspace::occupancy_vcs::VcsSnapshot>,
) -> Result<crate::workspace::occupancy_vcs::MintedCopy, crate::workspace::occupancy_vcs::VcsError>
{
    super::mint(&crate::workspace::occupancy_vcs::MintRequest {
        launch,
        agent_id: id,
        namespace: &crate::workspace::occupancy_vcs::digest_text("native-fixture"),
        parent_cwd,
        mode: plakous_host_protocol::topology::WorkspaceMode::Fork,
        base,
    })
}
fn forget(
    launch: &std::path::Path,
    id: &str,
) -> Result<(), crate::workspace::occupancy_vcs::VcsError> {
    let namespace = crate::workspace::occupancy_vcs::digest_text("native-fixture");
    let names = crate::workspace::occupancy_vcs::copy_names(&namespace[..8], id);
    super::forget(
        launch,
        &launch.join(".plak/workspaces").join(names.dir),
        &namespace,
    )
}

fn set_base_pin(path: &std::path::Path, agent: &str, commit: Option<&str>) {
    let namespace = crate::workspace::occupancy_vcs::digest_text("native-fixture");
    super::pin_references(
        path,
        &namespace,
        &[(
            crate::workspace::occupancy_vcs::copy_base_ref(&namespace, agent),
            commit,
        )],
        false,
    )
    .unwrap();
}

use super::{adopt, snapshot};
use crate::workspace::vcs_fixtures::{jj_available, jj_in, jj_repo};
use jj_lib::object_id::ObjectId;
use jj_lib::repo::Repo;
#[test]
fn jj_counts_exclude_empty_commits_and_the_copied_mint_tree() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    let clean = mint(root.path(), "clean-count", root.path(), None).unwrap();
    assert_eq!(
        super::ahead_behind(&clean.path, root.path(), Some(&clean.base.commit)),
        Some((0, 0))
    );
    std::fs::write(root.path().join("dirty.txt"), "at mint").unwrap();
    let child = mint(root.path(), "dirty-count", root.path(), None).unwrap();
    assert_eq!(
        super::ahead_behind(&child.path, root.path(), Some(&child.base.commit)),
        Some((0, 0))
    );
    std::fs::write(root.path().join("dirty.txt"), "after mint").unwrap();
    snapshot(root.path()).unwrap();
    assert_eq!(
        super::ahead_behind(&child.path, root.path(), Some(&child.base.commit)),
        Some((0, 1))
    );
    for n in 1..=3 {
        std::fs::write(child.path.join(format!("child-{n}.txt")), "child").unwrap();
        jj_in(&child.path, &["commit", "-m", "child work"]);
        assert_eq!(
            super::ahead_behind(&child.path, root.path(), Some(&child.base.commit)),
            Some((n, 1))
        );
    }
}

#[test]
fn jj_copy_requires_a_matching_base_pin_and_a_recorded_row() {
    let root = native_repo();
    let child = mint(root.path(), "base-validation", root.path(), None).unwrap();
    assert!(super::validate_copy_base(&child.path, &child.base.commit).is_ok());
    let head = snapshot(&child.path).unwrap();
    assert!(
        super::validate_copy_base(&child.path, &head.commit)
            .unwrap_err()
            .detail
            .contains("jj copy base provenance is missing or differs")
    );
    let missing =
        crate::workspace::git_redirect_fence::install_for_copy(&child.path, None).unwrap_err();
    assert!(missing.contains("no recorded tree row"));
    assert!(
        super::validate_copy_base(&child.path, &snapshot(root.path()).unwrap().commit).is_err()
    );
    set_base_pin(&child.path, "base-validation", None);
    assert!(
        super::validate_copy_base(&child.path, &child.base.commit)
            .unwrap_err()
            .detail
            .contains("jj copy base provenance is missing or differs")
    );
}

#[test]
fn stale_base_pin_is_replaced_and_unused_frozen_base_is_abandoned() {
    let root = native_repo();
    let stale = snapshot(root.path()).unwrap();
    set_base_pin(root.path(), "reused-pin", Some(&stale.commit));
    let child = mint(root.path(), "reused-pin", root.path(), None).unwrap();
    assert_ne!(child.base.commit, stale.commit);
    forget(root.path(), "reused-pin").unwrap();
    super::drive(async {
        let ws = super::load(root.path()).unwrap();
        let repo = ws.load_at_head().await.unwrap();
        assert!(
            super::pinned_base(&repo, child.path.file_name().unwrap().to_str().unwrap()).is_none()
        );
        assert!(
            !repo
                .view()
                .heads()
                .contains(&jj_lib::backend::CommitId::try_from_hex(&child.base.commit).unwrap())
        );
    });
}

#[test]
fn git_discovery_ceiling_is_honored_by_environment_aware_gix() {
    if std::env::var_os("PLAK_TEST_GIX_CEILING_PROBE").is_some() {
        assert!(
            gix::ThreadSafeRepository::discover_with_environment_overrides_opts(
                ".",
                gix::discover::upwards::Options::default(),
                gix::sec::trust::Mapping::default(),
            )
            .is_err()
        );
        return;
    }
    let launch = crate::workspace::vcs_fixtures::git_repo();
    let copy = launch.path().join("copies/child");
    std::fs::create_dir_all(copy.join("sub")).unwrap();
    assert!(gix::discover(&copy).is_ok());
    assert!(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "workspace::native_jj::tests::git_discovery_ceiling_is_honored_by_environment_aware_gix"
            ])
            .current_dir(copy.join("sub"))
            .env_clear()
            .env("GIT_CEILING_DIRECTORIES", copy.parent().unwrap())
            .env("PLAK_TEST_GIX_CEILING_PROBE", "1")
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn running_forks_survive_parent_edit_and_snapshot() {
    let repo = native_repo();
    let first = mint(repo.path(), "first", repo.path(), None).unwrap();
    let second = mint(repo.path(), "second", repo.path(), None).unwrap();
    std::fs::write(first.path.join("SEED.txt"), "first work").unwrap();
    std::fs::write(second.path.join("new.txt"), "second work").unwrap();
    std::fs::write(repo.path().join("SEED.txt"), "parent work").unwrap();
    snapshot(repo.path()).unwrap();
    for child in [&first, &second] {
        assert_ne!(snapshot(&child.path).unwrap().content, child.base.content);
        assert_eq!(
            super::resolve(repo.path(), &child.base.commit).as_deref(),
            Some(child.base.commit.as_str())
        );
    }
    assert_eq!(
        std::fs::read_to_string(first.path.join("SEED.txt")).unwrap(),
        "first work"
    );
    assert_eq!(
        std::fs::read_to_string(second.path.join("new.txt")).unwrap(),
        "second work"
    );
}

#[test]
fn owner_describe_commit_and_new_do_not_stale_forks() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let child = mint(repo.path(), "owner-commands", repo.path(), None).unwrap();
    std::fs::write(child.path.join("new.txt"), "child work").unwrap();
    for args in [
        vec!["describe", "-m", "owner"],
        vec!["commit", "-m", "owner"],
        vec!["new"],
    ] {
        jj_in(repo.path(), &args);
        snapshot(&child.path).unwrap();
        assert_eq!(
            std::fs::read_to_string(child.path.join("new.txt")).unwrap(),
            "child work"
        );
    }
}

#[test]
fn mint_base_is_a_sibling_of_parent_working_copy() {
    let root = native_repo();
    let child = mint(root.path(), "sibling-base", root.path(), None).unwrap();
    super::drive(async {
        let ws = super::load(root.path()).unwrap();
        let repo = ws.load_at_head().await.unwrap();
        let parent = super::current(&repo, &ws).await.unwrap();
        let base = repo
            .store()
            .get_commit_async(&jj_lib::backend::CommitId::try_from_hex(&child.base.commit).unwrap())
            .await
            .unwrap();
        let child_ws = super::load(&child.path).unwrap();
        let head = super::current(&repo, &child_ws).await.unwrap();
        assert_eq!(base.parent_ids(), parent.parent_ids());
        assert_ne!(base.id(), parent.id());
        assert_eq!(base.tree().tree_ids(), parent.tree().tree_ids());
        assert_eq!(head.parent_ids(), &[base.id().clone()]);
        let git = repo
            .store()
            .backend()
            .downcast_ref::<jj_lib::git_backend::GitBackend>()
            .unwrap()
            .git_repo();
        let namespace = crate::workspace::occupancy_vcs::digest_text("native-fixture");
        let reference = format!("refs/plak/{}/bases/sibling-base", &namespace[..16]);
        assert!(git.try_find_reference(&reference).unwrap().is_some());
    });
    forget(root.path(), "sibling-base").unwrap();
    super::drive(async {
        let ws = super::load(root.path()).unwrap();
        let repo = ws.load_at_head().await.unwrap();
        let git = repo
            .store()
            .backend()
            .downcast_ref::<jj_lib::git_backend::GitBackend>()
            .unwrap()
            .git_repo();
        let namespace = crate::workspace::occupancy_vcs::digest_text("native-fixture");
        assert!(
            git.try_find_reference(
                format!("refs/plak/{}/bases/sibling-base", &namespace[..16]).as_str()
            )
            .unwrap()
            .is_none()
        );
    });
}
#[test]
fn native_adoption_preserves_child_and_supports_followup() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let child = mint(repo.path(), "native", repo.path(), None).unwrap();
    std::fs::write(child.path.join("first.txt"), "first\n").unwrap();
    let first = snapshot(&child.path).unwrap();
    let landing = adopt(repo.path(), &child.path, &child.base.commit, &first, None).unwrap();
    assert!(landing.child_base.is_none());
    assert_eq!(
        std::fs::read_to_string(repo.path().join("first.txt")).unwrap(),
        "first\n"
    );
    assert_eq!(snapshot(&child.path).unwrap().content, first.content);
    std::fs::write(child.path.join("second.txt"), "second\n").unwrap();
    let second = snapshot(&child.path).unwrap();
    adopt(repo.path(), &child.path, &first.commit, &second, None).unwrap();
    assert_eq!(
        std::fs::read_to_string(repo.path().join("second.txt")).unwrap(),
        "second\n"
    );
    jj_in(repo.path(), &["status"]);
    jj_in(&child.path, &["status"]);
}
#[test]
fn parent_rewrite_refuses_recovery_and_preserves_dirty_and_untracked_files() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let child = mint(repo.path(), "preserve", repo.path(), None).unwrap();
    std::fs::write(child.path.join("SEED.txt"), "private child edit\n").unwrap();
    std::fs::write(child.path.join("untracked.txt"), "untracked child work\n").unwrap();
    jj_in(repo.path(), &["abandon", "-r", &child.base.commit]);
    let result = snapshot(&child.path);
    assert_eq!(
        std::fs::read_to_string(child.path.join("SEED.txt")).unwrap(),
        "private child edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(child.path.join("untracked.txt")).unwrap(),
        "untracked child work\n"
    );
    match result {
        Err(error) => assert_eq!(
            error.kind,
            crate::workspace::occupancy_vcs::VcsErrorKind::RecoveryRequired
        ),
        Ok(saved) => assert_eq!(snapshot(&child.path).unwrap().content, saved.content),
    }
}
pub(super) fn native_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    super::drive(jj_lib::workspace::Workspace::init_internal_git(
        &super::settings().unwrap(),
        repo.path(),
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        "sha1".parse().unwrap(),
    ))
    .unwrap();
    std::fs::write(repo.path().join("SEED.txt"), "seed\n").unwrap();
    snapshot(repo.path()).unwrap();
    repo
}
#[test]
fn native_repository_snapshot_mint_and_adopt_need_no_cli_commands() {
    let repo = native_repo();
    let child = mint(repo.path(), "native-only", repo.path(), None).unwrap();
    std::fs::write(child.path.join("result.txt"), "done").unwrap();
    let result = snapshot(&child.path).unwrap();
    adopt(repo.path(), &child.path, &child.base.commit, &result, None).unwrap();
    assert_eq!(
        std::fs::read_to_string(repo.path().join("result.txt")).unwrap(),
        "done"
    );
}
#[test]
fn ancestor_rewrite_still_refuses_and_preserves_files() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let child = mint(repo.path(), "stale", repo.path(), None).unwrap();
    std::fs::write(child.path.join("SEED.txt"), "child dirty").unwrap();
    std::fs::write(child.path.join("untracked.txt"), "child untracked").unwrap();
    jj_in(repo.path(), &["edit", &child.base.commit]);
    std::fs::write(repo.path().join("SEED.txt"), "ancestor tree rewrite").unwrap();
    jj_in(repo.path(), &["status"]);
    for _ in 0..2 {
        let error = snapshot(&child.path).unwrap_err();
        assert_eq!(
            error.kind,
            crate::workspace::occupancy_vcs::VcsErrorKind::RecoveryRequired
        );
        assert_eq!(
            std::fs::read_to_string(child.path.join("SEED.txt")).unwrap(),
            "child dirty"
        );
        assert_eq!(
            std::fs::read_to_string(child.path.join("untracked.txt")).unwrap(),
            "child untracked"
        );
    }
}
#[test]
fn external_git_commit_import_and_native_adopt_preserve_staging() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    snapshot(repo.path()).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@local",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let original_head = git(&["rev-parse", "HEAD"]);
    std::fs::write(repo.path().join("external.txt"), "external commit").unwrap();
    git(&["add", "external.txt"]);
    git(&["commit", "-m", "external"]);
    let git_head = git(&["rev-parse", "HEAD"]);
    std::fs::write(repo.path().join("staged.txt"), "staged").unwrap();
    git(&["add", "staged.txt"]);
    std::fs::write(repo.path().join("staged.txt"), "unstaged remainder").unwrap();
    let index = std::fs::read(repo.path().join(".git/index")).unwrap();
    let imported = snapshot(repo.path()).unwrap();
    super::drive(async {
        let ws = super::load(repo.path()).unwrap();
        let view = ws.load_at_head().await.unwrap();
        let head = super::current(&view, &ws).await.unwrap();
        assert_eq!(
            head.parent_ids()[0].hex(),
            String::from_utf8(git_head.clone()).unwrap().trim()
        );
    });
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        index
    );
    let child = mint(repo.path(), "gitinterop", repo.path(), Some(&imported)).unwrap();
    std::fs::write(child.path.join("result.txt"), "child result").unwrap();
    let result = snapshot(&child.path).unwrap();
    adopt(repo.path(), &child.path, &child.base.commit, &result, None).unwrap();
    assert_eq!(git(&["rev-parse", "HEAD"]), git_head);
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        index
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("staged.txt")).unwrap(),
        "unstaged remainder"
    );
    let original = std::str::from_utf8(&original_head).unwrap().trim();
    git(&["branch", "external-head", original]);
    git(&["symbolic-ref", "HEAD", "refs/heads/external-head"]);
    snapshot(repo.path()).unwrap();
    super::drive(async {
        let workspace = super::JjWorkspaceHandle::admit(repo.path()).unwrap();
        let handle = workspace.open(false).unwrap();
        let ws = handle.workspace().unwrap();
        let view = handle.head().await.unwrap();
        assert_eq!(
            super::current(&view, &ws).await.unwrap().parent_ids()[0].hex(),
            original
        );
    });
    assert_eq!(
        git(&["symbolic-ref", "HEAD"]),
        b"refs/heads/external-head\n"
    );
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        index
    );
}
#[test]
fn publication_refuses_an_external_operation_after_evaluation() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    super::drive(async {
        let ws = super::load(repo.path()).unwrap();
        let view = ws.load_at_head().await.unwrap();
        let tx = view.start_transaction();
        jj_in(repo.path(), &["describe", "-m", "external operation wins"]);
        let error = super::publish_checked(tx, "must not overwrite external operation", || Ok(()))
            .await
            .unwrap_err();
        assert!(error.is::<super::RecoveryRequired>());
        let after = ws.load_at_head().await.unwrap();
        assert_eq!(
            super::current(&after, &ws).await.unwrap().description(),
            "external operation wins\n"
        );
    });
}

#[test]
fn jj_cached_view_is_reused_only_for_the_live_sole_operation() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    super::drive(async {
        let workspace = super::JjWorkspaceHandle::admit(root.path()).unwrap();
        // Migrate pre-workspace-store CLI fixtures on the materializing path.
        let handle = workspace.open(false).unwrap();
        let first = handle.head().await.unwrap();
        let second = handle.head().await.unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        jj_in(root.path(), &["describe", "-m", "external advance"]);
        let fresh = super::JjWorkspaceHandle::admit(root.path()).unwrap();
        let handle = fresh.open(false).unwrap();
        let advanced = handle.head().await.unwrap();
        assert_ne!(advanced.op_id(), first.op_id());
        let ws = handle.workspace().unwrap();
        assert_eq!(
            super::current(&advanced, &ws).await.unwrap().description(),
            "external advance\n"
        );
    });
}

#[test]
fn jj_admitted_blocking_work_outlives_the_reply_and_runtime_drives_no_io() {
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let (finished, result) = std::sync::mpsc::channel();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        let waiter = tokio::spawn(super::bridge::run(move || {
            entered.send(()).unwrap();
            wait.recv().unwrap();
            super::drive(async { finished.send(()).unwrap() });
        }));
        started.await.unwrap();
        waiter.abort();
    });
    release.send(()).unwrap();
    drop(rt);
    result.try_recv().unwrap();
}
#[test]
fn jj_repository_queue_does_not_consume_other_repositories_workers() {
    use std::sync::mpsc;
    use std::time::Duration;

    let first = native_repo();
    let second = native_repo();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        let (release, wait) = mpsc::channel();
        let (entered, started) = tokio::sync::oneshot::channel();
        let job = tokio::spawn(super::bridge::run_for(first.path().to_owned(), move || {
            entered.send(()).unwrap();
            let _ = wait.recv();
        }));
        started.await.unwrap();
        let mut queued: Vec<_> = (0..16)
            .map(|_| {
                let handle = super::JjWorkspaceHandle::admit(first.path()).unwrap();
                Box::pin(super::bridge::run_admitted(Some(handle), || ()))
            })
            .collect();
        for contender in &mut queued {
            assert!(futures::poll!(contender.as_mut()).is_pending());
        }
        let (answer, result) = mpsc::channel();
        let other = tokio::spawn(super::bridge::run_for(
            second.path().to_owned(),
            move || {
                answer.send(42).unwrap();
            },
        ));
        let (result, release) = tokio::task::spawn_blocking(move || {
            (result.recv_timeout(Duration::from_secs(5)), release)
        })
        .await
        .unwrap();
        release.send(()).unwrap();
        job.await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(5), other)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result.unwrap(), 42);
    });
}

#[test]
fn secret_policy_allows_example_and_excludes_new_credentials() {
    let repo = native_repo();
    let before = snapshot(repo.path()).unwrap();
    for name in [
        ".env",
        ".ENV.production",
        "credentials.json",
        "id_ed25519",
        "private.pfx",
    ] {
        std::fs::write(repo.path().join(name), "fixture only").unwrap();
    }
    assert_eq!(snapshot(repo.path()).unwrap().content, before.content);
    std::fs::write(repo.path().join(".env.example"), "example").unwrap();
    assert_ne!(snapshot(repo.path()).unwrap().content, before.content);
}
#[test]
fn native_tree_identity_frames_order_and_conflict_labels() {
    let repo = native_repo();
    super::drive(async {
        let ws = super::load(repo.path()).unwrap();
        let repo = ws.load_at_head().await.unwrap();
        let ids = vec![
            jj_lib::backend::TreeId::from_bytes(&[1; 20]),
            jj_lib::backend::TreeId::from_bytes(&[2; 20]),
            jj_lib::backend::TreeId::from_bytes(&[3; 20]),
        ];
        let tree = |ids: Vec<jj_lib::backend::TreeId>, labels: Vec<String>| {
            jj_lib::merged_tree::MergedTree::new(
                repo.store().clone(),
                jj_lib::merge::Merge::from_vec(ids),
                jj_lib::conflict_labels::ConflictLabels::from_vec(labels),
            )
        };
        let labels = vec!["left".into(), "base".into(), "right".into()];
        let first = super::tree_content(&tree(ids.clone(), labels.clone()));
        let mut reordered = ids.clone();
        reordered.swap(0, 2);
        assert_ne!(first, super::tree_content(&tree(reordered, labels)));
        assert_ne!(
            first,
            super::tree_content(&tree(
                ids,
                vec!["other".into(), "base".into(), "right".into()]
            ))
        );
        assert_eq!(
            first,
            "jj-tree-v1:b97ecdb4836cc06c05cd4317369828a992fdaef4564aac688ec6446642d2506a"
        );
    });
}
#[test]
fn candidate_ref_stays_exact_after_rewrite_and_workspace_removal() {
    let repo = native_repo();
    let child = mint(repo.path(), "pinned", repo.path(), None).unwrap();
    std::fs::write(child.path.join("candidate.txt"), "candidate").unwrap();
    let candidate = crate::workspace::occupancy_vcs::seal_candidate(
        &child.path,
        &super::super::occupancy_vcs::digest_text("fixture"),
        "candidate-pinned",
        &child.base.commit,
    )
    .unwrap();
    std::fs::write(child.path.join("candidate.txt"), "later work").unwrap();
    let changed = snapshot(&child.path).unwrap();
    assert!(
        super::pin(
            &child.path,
            &super::super::occupancy_vcs::digest_text("fixture"),
            "candidate-pinned",
            Some(&changed.commit)
        )
        .is_err()
    );
    forget(repo.path(), "pinned").unwrap();
    super::drive(async {
        let ws = super::load(repo.path()).unwrap();
        let repo = ws.load_at_head().await.unwrap();
        let backend = repo
            .store()
            .backend()
            .downcast_ref::<jj_lib::git_backend::GitBackend>()
            .unwrap();
        let git = backend.git_repo();
        let reference = git
            .find_reference(
                super::super::occupancy_vcs::candidate_ref(
                    &super::super::occupancy_vcs::digest_text("fixture"),
                    "candidate-pinned",
                )
                .as_str(),
            )
            .unwrap();
        assert_eq!(
            reference.target().try_id().unwrap().to_string(),
            candidate.commit
        );
    });
}

fn repository_bytes(
    root: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    fn collect(
        root: &std::path::Path,
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
    ) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            let path = entry.path();
            if kind.is_dir() {
                collect(root, &path, out);
            } else {
                assert!(kind.is_file(), "fixture only contains regular files");
                out.insert(
                    path.strip_prefix(root).unwrap().to_owned(),
                    std::fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    collect(root, root, &mut out);
    out
}

fn repository_stamps(
    root: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, super::handles::Stamp> {
    fn collect(
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<std::path::PathBuf, super::handles::Stamp>,
    ) {
        let metadata = dir.symlink_metadata().unwrap();
        out.insert(dir.to_owned(), super::handles::Stamp::of(&metadata));
        if metadata.is_dir() {
            for entry in std::fs::read_dir(dir).unwrap() {
                collect(&entry.unwrap().path(), out);
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    collect(root, &mut out);
    out
}

#[test]
fn jj_status_proves_a_clean_copy_and_never_snapshots_unknown_bytes() {
    let root = native_repo();
    let copy = mint(root.path(), "status-proof", root.path(), None).unwrap();
    let before = repository_bytes(root.path());
    let stamps = repository_stamps(root.path());
    assert!(!super::dirty(&copy.path));
    assert!(!super::diverged(&copy.path, &copy.base.commit).unwrap());
    assert_eq!(repository_bytes(root.path()), before);
    assert_eq!(repository_stamps(root.path()), stamps);

    std::fs::write(copy.path.join("untracked"), "not a JJ object").unwrap();
    let before = repository_bytes(root.path());
    let stamps = repository_stamps(root.path());
    assert!(super::dirty(&copy.path));
    assert!(super::diverged(&copy.path, &copy.base.commit).is_err());
    assert_eq!(repository_bytes(root.path()), before);
    assert_eq!(repository_stamps(root.path()), stamps);
}

#[test]
fn jj_status_does_not_trust_restored_mtime_on_changed_bytes() {
    let root = native_repo();
    let copy = mint(root.path(), "restored-mtime", root.path(), None).unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(copy.path.join("SEED.txt"))
        .unwrap();
    let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    file.set_modified(mtime).unwrap();
    snapshot(&copy.path).unwrap();
    assert!(!super::dirty(&copy.path));
    std::fs::write(copy.path.join("SEED.txt"), "evil\n").unwrap();
    file.set_modified(mtime).unwrap();
    let before = repository_stamps(root.path());
    assert!(super::dirty(&copy.path));
    assert!(super::diverged(&copy.path, &copy.base.commit).is_err());
    assert_eq!(repository_stamps(root.path()), before);
}

#[test]
fn jj_status_rechecks_a_cached_symlink_after_replacement() {
    let root = native_repo();
    std::os::unix::fs::symlink("SEED.txt", root.path().join("link")).unwrap();
    let copy = mint(root.path(), "symlink-status", root.path(), None).unwrap();
    assert!(!super::dirty(&copy.path));
    assert!(!super::diverged(&copy.path, &copy.base.commit).unwrap());

    let link = copy.path.join("link");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("new.txt!", &link).unwrap();
    let before = repository_stamps(root.path());
    assert!(super::dirty(&copy.path));
    assert!(super::diverged(&copy.path, &copy.base.commit).is_err());
    assert_eq!(repository_stamps(root.path()), before);
}

#[test]
fn jj_status_refuses_an_external_soft_reset_with_unchanged_files() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    snapshot(root.path()).unwrap();
    // Make a different Git HEAD with the very same tree and no working-file
    // or index change, then import it through the normal JJ path.
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(root.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let original = git(&["rev-parse", "HEAD"]);
    git(&[
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@local",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--allow-empty",
        "-m",
        "same tree",
    ]);
    snapshot(root.path()).unwrap();
    assert!(!super::dirty(root.path()));
    git(&["reset", "--soft", &original]);
    let before = repository_stamps(root.path());
    assert!(super::dirty(root.path()));
    assert_eq!(repository_stamps(root.path()), before);
}

#[test]
fn jj_status_refuses_an_executable_bit_change_without_writing() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = native_repo();
    assert!(!super::diverged(root.path(), &snapshot(root.path()).unwrap().commit).unwrap());
    let path = root.path().join("SEED.txt");
    let base = snapshot(root.path()).unwrap();
    let mut permissions = path.metadata().unwrap().permissions();
    permissions.set_mode(permissions.mode() | 0o100);
    std::fs::set_permissions(path, permissions).unwrap();
    let before = repository_stamps(root.path());
    assert!(super::diverged(root.path(), &base.commit).is_err());
    assert_eq!(repository_stamps(root.path()), before);
}

#[test]
fn jj_status_distinguishes_rewritten_working_copy_with_same_tree() {
    let root = native_repo();
    let base = snapshot(root.path()).unwrap();
    super::drive(async {
        let ws = super::load(root.path()).unwrap();
        let repo = ws.load_at_head().await.unwrap();
        let old = super::current(&repo, &ws).await.unwrap();
        let mut tx = repo.start_transaction();
        let rewritten = tx
            .repo_mut()
            .rewrite_commit(&old)
            .set_description("same tree, rewritten commit")
            .write()
            .await
            .unwrap();
        tx.repo_mut()
            .set_wc_commit(ws.workspace_name().to_owned(), rewritten.id().clone())
            .unwrap();
        tx.repo_mut().rebase_descendants().await.unwrap();
        tx.commit("rewrite without changing the checkout")
            .await
            .unwrap();
    });
    let before = repository_stamps(root.path());
    assert!(super::diverged(root.path(), &base.commit).is_err());
    assert_eq!(repository_stamps(root.path()), before);
}

#[test]
fn jj_status_refuses_sparse_even_when_the_tree_is_empty() {
    let root = native_repo();
    std::fs::remove_file(root.path().join("SEED.txt")).unwrap();
    let base = snapshot(root.path()).unwrap();
    assert!(!super::diverged(root.path(), &base.commit).unwrap());
    super::drive(async {
        let mut ws = super::load(root.path()).unwrap();
        let repo = ws.load_at_head().await.unwrap();
        let mut locked = ws.start_working_copy_mutation().await.unwrap();
        locked
            .locked_wc()
            .set_sparse_patterns(vec![])
            .await
            .unwrap();
        locked.finish(repo.op_id().clone()).await.unwrap();
    });
    let before = repository_stamps(root.path());
    assert!(super::diverged(root.path(), &base.commit).is_err());
    assert_eq!(repository_stamps(root.path()), before);
}

#[test]
fn jj_dirty_refuses_to_use_one_parent_of_a_merge() {
    let root = native_repo();
    let base = snapshot(root.path()).unwrap();
    super::drive(async {
        let mut ws = super::load(root.path()).unwrap();
        let repo = ws.load_at_head().await.unwrap();
        let first = super::current(&repo, &ws).await.unwrap();
        let name = ws.workspace_name().to_owned();
        let locked = ws.start_working_copy_mutation().await.unwrap();
        let mut tx = repo.start_transaction();
        let second = tx
            .repo_mut()
            .new_commit(first.parent_ids().to_vec(), first.tree())
            .set_description("other merge parent")
            .write()
            .await
            .unwrap();
        let merge = tx
            .repo_mut()
            .new_commit(vec![first.id().clone(), second.id().clone()], first.tree())
            .write()
            .await
            .unwrap();
        tx.repo_mut()
            .set_wc_commit(name, merge.id().clone())
            .unwrap();
        let repo = tx.commit("same-tree merge checkout").await.unwrap();
        locked.finish(repo.op_id().clone()).await.unwrap();
    });
    let before = repository_stamps(root.path());
    assert!(
        !super::diverged(root.path(), &base.commit).unwrap(),
        "the checkout itself is provable"
    );
    assert!(super::dirty(root.path()));
    assert_eq!(repository_stamps(root.path()), before);
}

#[test]
fn jj_status_never_initializes_missing_tree_state() {
    let root = native_repo();
    let base = snapshot(root.path()).unwrap();
    let state = root.path().join(".jj/working_copy/tree_state");
    std::fs::remove_file(&state).unwrap();
    let before = repository_stamps(root.path());

    assert!(super::dirty(root.path()));
    assert!(super::diverged(root.path(), &base.commit).is_err());
    assert!(!state.exists());
    assert_eq!(repository_stamps(root.path()), before);
}

#[test]
fn jj_status_never_recreates_a_missing_workspace_index() {
    let root = native_repo();
    let copy = mint(root.path(), "missing-index", root.path(), None).unwrap();
    std::fs::remove_file(root.path().join(".jj/repo/workspace_store/index")).unwrap();
    let before = repository_bytes(root.path());
    assert!(super::dirty(&copy.path));
    assert!(super::diverged(&copy.path, &copy.base.commit).is_err());
    assert_eq!(repository_bytes(root.path()), before);
}

#[test]
fn jj_status_refuses_a_missing_local_blob_without_fetching_it() {
    let root = native_repo();
    let copy = mint(root.path(), "missing-blob", root.path(), None).unwrap();
    let blob = super::drive(async {
        let ws = super::load(&copy.path).unwrap();
        let repo = ws.load_at_head().await.unwrap();
        let head = super::current(&repo, &ws).await.unwrap();
        let path = jj_lib::repo_path::RepoPathBuf::from_internal_string("SEED.txt").unwrap();
        let value = head.tree().path_value(&path).await.unwrap();
        match value.as_normal().unwrap() {
            jj_lib::backend::TreeValue::File { id, .. } => id.hex(),
            _ => panic!("expected regular file"),
        }
    });
    let git = root.path().join(".jj/repo/store/git");
    std::fs::remove_file(git.join("objects").join(&blob[..2]).join(&blob[2..])).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let config = git.join("config");
    let original = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            "{original}\n[remote \"fixture\"]\n\turl = http://{}/missing\n",
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let before = repository_bytes(root.path());
    assert!(super::dirty(&copy.path));
    assert!(super::diverged(&copy.path, &copy.base.commit).is_err());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(repository_bytes(root.path()), before);
}

#[test]
fn jj_status_agrees_with_cli_for_a_resolved_unmodified_checkout() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    let copy = mint(root.path(), "oracle", root.path(), None).unwrap();
    // The fixture is disposable: the CLI may write its own snapshot.
    let output =
        std::process::Command::new(std::env::var_os("PLAK_TEST_JJ").unwrap_or_else(|| "jj".into()))
            .args(["--no-pager", "diff", "--summary"])
            .env("JJ_CONFIG", "/dev/null")
            .current_dir(&copy.path)
            .output()
            .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, [] as [u8; 0]);
    let before = repository_stamps(root.path());
    assert!(!super::dirty(&copy.path));
    assert_eq!(repository_stamps(root.path()), before);
}

#[test]
fn jj_rolling_reader_round_trips_a_previous_minor_checkout() {
    let Some(writer) = std::env::var_os("PLAK_TEST_JJ_WRITER") else {
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let run_writer = |args: &[&str]| {
        let result = std::process::Command::new(&writer)
            .args([
                "--no-pager",
                "--config",
                "user.name=plak",
                "--config",
                "user.email=plak@local",
            ])
            .args(args)
            .env("JJ_CONFIG", "/dev/null")
            .current_dir(root.path())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    run_writer(&["git", "init"]);
    std::fs::write(root.path().join("tracked"), "previous minor\n").unwrap();
    run_writer(&["commit", "-m", "previous minor"]);
    let copy = mint(root.path(), "rolling", root.path(), None).unwrap();
    std::fs::write(copy.path.join("tracked"), "library edit\n").unwrap();
    let saved = snapshot(&copy.path).unwrap();
    jj_in(&copy.path, &["commit", "-m", "supported reader"]);
    assert_eq!(snapshot(&copy.path).unwrap().content, saved.content);
}

#[test]
fn jj_divergent_heads_remain_untouched_by_probes_and_snapshot() {
    let root = native_repo();
    let copy = mint(root.path(), "divergent", root.path(), None).unwrap();
    super::drive(async {
        let workspace = super::JjWorkspaceHandle::admit(root.path()).unwrap();
        let handle = workspace.open(false).unwrap();
        let repo = handle.head().await.unwrap();
        let prepared = repo
            .start_transaction()
            .write("simulated competing operation")
            .await
            .unwrap();
        let id = prepared.leave_unpublished().op_id().clone();
        repo.op_heads_store()
            .update_op_heads(&[], &id)
            .await
            .unwrap();
        assert_eq!(repo.op_heads_store().get_op_heads().await.unwrap().len(), 2);
    });
    let before = repository_bytes(root.path());
    assert!(super::dirty(&copy.path));
    assert!(super::diverged(&copy.path, &copy.base.commit).is_err());
    let detail = snapshot(root.path()).unwrap_err().detail;
    assert!(detail.contains("divergent operations"), "{detail}");
    assert_eq!(repository_bytes(root.path()), before);
}

#[test]
fn jj_ancestry_requires_both_exact_objects_in_the_live_operation() {
    use crate::workspace::occupancy_vcs::{SystemVcs, VcsOps};

    let root = native_repo();
    let copy = mint(root.path(), "ancestry", root.path(), None).unwrap();
    let id = copy.path.file_name().unwrap().to_str().unwrap();
    // Exercise the public async port on the runtime whose reactor it must
    // not block or recursively enter.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let vcs: &dyn VcsOps = &SystemVcs;
    assert!(
        runtime
            .block_on(vcs.copy_is_over_candidate(root.path(), id, &copy.base))
            .unwrap()
    );
    let unindexed = super::drive(async {
        let ws = super::load(root.path()).unwrap();
        let repo = ws.load_at_head().await.unwrap();
        let head = super::current(&repo, &ws).await.unwrap();
        let mut tx = repo.start_transaction();
        let commit = tx
            .repo_mut()
            .new_commit(vec![head.id().clone()], head.tree())
            .set_description("unpublished fixture")
            .write()
            .await
            .unwrap();
        assert!(!repo.index().has_id(commit.id()).await.unwrap());
        for (ancestor, child) in [(commit.id(), head.id()), (head.id(), commit.id())] {
            let error = super::is_ancestor(&repo, ancestor, child)
                .await
                .unwrap_err();
            assert!(super::is_recovery(&error));
            assert!(error.to_string().contains("missing from operation index"));
        }
        commit.id().hex()
    });
    let mut unknown = copy.base;
    unknown.commit = unindexed;
    assert!(
        runtime
            .block_on(vcs.copy_is_over_candidate(root.path(), id, &unknown))
            .is_err()
    );
    unknown.commit = "a".repeat(40);
    assert!(
        runtime
            .block_on(vcs.copy_is_over_candidate(root.path(), id, &unknown))
            .is_err()
    );
}

#[test]
fn jj_warming_a_workspace_does_not_authorize_a_replaced_pointer() {
    let root = native_repo();
    let copy = mint(root.path(), "repoint", root.path(), None).unwrap();
    assert!(!super::dirty(&copy.path));
    let other = native_repo();
    let pointer = copy.path.join(".jj/repo");
    std::fs::write(
        &pointer,
        other.path().join(".jj/repo").as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    assert!(super::dirty(&copy.path));
    assert!(snapshot(&copy.path).is_err());
}

#[test]
fn jj_aliases_share_one_mutation_gate() {
    let root = native_repo();
    let aliases = tempfile::tempdir().unwrap();
    let alias = aliases.path().join("alias");
    std::os::unix::fs::symlink(root.path(), &alias).unwrap();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            start.wait();
            mint(root.path(), "physical", root.path(), None).unwrap()
        });
        let second = scope.spawn(|| {
            start.wait();
            mint(&alias, "alias", &alias, None).unwrap()
        });
        let first = first.join().unwrap();
        let second = second.join().unwrap();
        assert!(first.path.join("SEED.txt").is_file());
        assert!(second.path.join("SEED.txt").is_file());
        assert_eq!(first.base.content, second.base.content);
    });
}

#[test]
fn jj_snapshot_refuses_already_tracked_protected_bytes_before_storing_them() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    snapshot(root.path()).unwrap();
    std::fs::write(root.path().join(".env"), "tracked fixture\n").unwrap();
    jj_in(root.path(), &["describe", "-m", "tracked fixture"]);
    std::fs::write(root.path().join(".env"), "refused fixture\n").unwrap();
    let before = repository_bytes(root.path());
    assert!(snapshot(root.path()).is_err());
    assert!(
        repository_bytes(root.path()) == before,
        "protected scan changed repository bytes"
    );
}

#[test]
fn jj_hostile_git_policy_never_materializes_through_filters() {
    let root = native_repo();
    let config = root.path().join(".jj/repo/store/git/config");
    let original = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!("{original}\n[filter \"fixture\"]\n\tprocess = false\n"),
    )
    .unwrap();
    let before = repository_bytes(root.path());
    assert!(snapshot(root.path()).is_err());
    assert_eq!(repository_bytes(root.path()), before);
}

#[test]
fn jj_adoption_of_the_same_tree_does_not_publish_a_target_rewrite() {
    let root = native_repo();
    let copy = mint(root.path(), "no-op", root.path(), None).unwrap();
    let sealed = snapshot(&copy.path).unwrap();
    let before = repository_bytes(root.path());
    let landing = adopt(root.path(), &copy.path, &copy.base.commit, &sealed, None).unwrap();
    assert_eq!(landing.files_changed, 0);
    assert_eq!(landing.target_before, landing.target_after);
    assert_eq!(repository_bytes(root.path()), before);
}

#[test]
fn jj_target_mismatch_does_not_publish_the_staged_target_snapshot() {
    let root = native_repo();
    let copy = mint(root.path(), "mismatch", root.path(), None).unwrap();
    std::fs::write(copy.path.join("source"), "child only").unwrap();
    let sealed = snapshot(&copy.path).unwrap();
    let target = snapshot(root.path()).unwrap();
    std::fs::write(root.path().join("target"), "local edit").unwrap();
    let admin = root.path().join(".jj");
    let heads = repository_bytes(&admin.join("repo/op_heads"));
    let checkout = repository_bytes(&admin.join("working_copy"));
    let result = adopt(
        root.path(),
        &copy.path,
        &copy.base.commit,
        &sealed,
        Some(&target.token()),
    );
    assert!(
        matches!(result, Err(super::AdoptFailure::TargetChanged(current)) if current != target.token())
    );
    assert_eq!(repository_bytes(&admin.join("repo/op_heads")), heads);
    assert_eq!(repository_bytes(&admin.join("working_copy")), checkout);
    assert_eq!(
        std::fs::read(root.path().join("target")).unwrap(),
        b"local edit"
    );
    assert!(!root.path().join("source").exists());
}

#[test]
fn jj_adoption_receipt_distinguishes_mode_and_type_changes() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = native_repo();
    std::fs::write(root.path().join("mode"), "content").unwrap();
    let copy = mint(root.path(), "type-change", root.path(), None).unwrap();
    std::fs::set_permissions(
        copy.path.join("mode"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::remove_file(copy.path.join("SEED.txt")).unwrap();
    symlink("mode", copy.path.join("SEED.txt")).unwrap();
    let sealed = snapshot(&copy.path).unwrap();
    let landing = adopt(root.path(), &copy.path, &copy.base.commit, &sealed, None).unwrap();
    assert_eq!(landing.files_changed, 2);
    assert_eq!(
        landing.receipt_files(),
        (vec!["T SEED.txt".into(), "M mode".into()], false)
    );
    assert_eq!(
        std::fs::read_link(root.path().join("SEED.txt")).unwrap(),
        std::path::Path::new("mode")
    );
}
