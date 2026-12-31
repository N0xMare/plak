use std::process::{Command, Output};

use super::*;
use tempfile::tempdir;

fn fixture_source(path: &Path) -> Option<&str> {
    copy_layout_kind(path)?;
    let id = path.file_name()?.to_str()?;
    let (prefix, agent) = id.split_once('-').unwrap_or(("", id));
    Some(if prefix.len() == 8 { agent } else { id })
}

fn fixture_namespace(copy_id: &str) -> String {
    let prefix = copy_id.split('-').next().unwrap();
    if prefix.len() == 64 {
        prefix.to_owned()
    } else {
        digest_text("fixture")
    }
}

fn mint_worktree_from(
    launch: &Path,
    id: &str,
    parent_cwd: &Path,
    mode: WorkspaceMode,
    base: Option<&VcsSnapshot>,
) -> Result<MintedCopy, VcsError> {
    super::mint_worktree_from(&MintRequest {
        launch,
        agent_id: id,

        namespace: &fixture_namespace(id),
        parent_cwd,
        mode,
        base,
    })
}

use plakous_test_support::vcs::{git_repo, jj_available, jj_repo};

#[test]
fn missing_git_pointer_cannot_seal_the_launch_checkout() {
    assert_missing_identity_refused(git_repo().path(), ".git");
}

#[test]
fn missing_jj_directory_cannot_seal_the_launch_checkout() {
    if jj_available() {
        assert_missing_identity_refused(jj_repo().path(), ".jj");
    }
}

fn assert_missing_identity_refused(launch: &Path, identity: &str) {
    let copy = mint_worktree_from(launch, "c1", launch, WorkspaceMode::Fork, None).unwrap();
    let admin = copy.path.join(identity);
    std::fs::rename(admin, copy.path.join("missing")).unwrap();
    std::fs::write(launch.join("private.txt"), "launch only").unwrap();
    let error = seal_candidate(
        &copy.path,
        &fixture_namespace("c1"),
        "candidate",
        &copy.base.commit,
    )
    .unwrap_err();
    assert!(error.detail.contains("root"), "{error:?}");
}

#[test]
fn tree_prefix_collision_refuses_mint_without_changing_existing_artifacts() {
    let repo = git_repo();
    let first = format!("1234abcd{}", "0".repeat(56));
    let other = format!("1234abcd{}", "1".repeat(56));
    let request = MintRequest {
        launch: repo.path(),
        agent_id: "c1",
        namespace: &first,
        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
    };
    let copy = super::mint_worktree_from(&request).unwrap();
    assert_eq!(copy.branch.as_deref(), Some("plak/1234abcd/c1"));
    assert_eq!(copy.path.file_name().unwrap(), "1234abcd-c1");
    let before = git_text(repo.path(), &["for-each-ref"], "refs").unwrap();
    let error = super::mint_worktree_from(&MintRequest {
        namespace: &other,
        agent_id: "c2",
        ..request
    })
    .unwrap_err();
    assert_eq!(error.kind, VcsErrorKind::MintUnavailable);
    assert!(error.detail.contains("tree prefix collision"), "{error:?}");
    assert!(!repo.path().join(".plak/worktrees/1234abcd-c2").exists());
    assert_eq!(
        before,
        git_text(repo.path(), &["for-each-ref"], "refs").unwrap()
    );
    let evidence = pins::common(repo.path()).unwrap().join("plak-namespaces");
    assert_eq!(
        std::fs::read_to_string(evidence.join("1234abcd")).unwrap(),
        first
    );
    assert!(!evidence.join(&other[..16]).exists());
}

#[test]
fn adoption_pin_failure_after_apply_requires_explicit_recovery() {
    assert_adoption_pin_failure(false);
}

#[test]
fn no_op_adoption_pin_failure_is_unavailable() {
    assert_adoption_pin_failure(true);
}

fn assert_adoption_pin_failure(already_present: bool) {
    let repo = git_repo();
    let namespace = digest_text("failed-adoption-pins");
    let copy = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        namespace: &namespace,
        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
    })
    .unwrap();
    std::fs::write(copy.path.join("work"), "retained landing").unwrap();
    let candidate = seal_candidate(&copy.path, &namespace, "candidate", &copy.base.commit).unwrap();
    if already_present {
        std::fs::write(repo.path().join("work"), "retained landing").unwrap();
    }
    let refs = candidate_refs(&namespace, "candidate");
    let blocker = format!("{}/blocked", refs[3]);
    assert!(
        git_run(repo.path(), &["update-ref", &blocker, "HEAD"])
            .unwrap()
            .status
            .success()
    );
    let failure = adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &copy.path,
        source_agent_id: Some("c1"),
        base_commit: &copy.base.commit,
        base_change_id: None,
        candidate: &candidate,
        expected_target: None,
        resolver_paths: &[],
        namespace: &namespace,
        candidate_id: "candidate",
    })
    .unwrap_err();
    assert!(
        matches!(
            (&failure, already_present),
            (AdoptFailure::Unavailable(_), true) | (AdoptFailure::RecoveryRequired(_), false)
        ),
        "{failure:?}"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("work")).unwrap(),
        "retained landing"
    );
    assert!(
        !git_run(repo.path(), &["show-ref", "--verify", "--quiet", &refs[2]])
            .unwrap()
            .status
            .success()
    );
    assert_eq!(
        git_text(
            repo.path(),
            &["rev-parse", &copy_base_ref(&namespace, "c1")],
            "unchanged base"
        )
        .unwrap()
        .trim(),
        copy.base.commit
    );
}

#[test]
fn seal_pins_candidate_and_base_atomically() {
    let repo = git_repo();
    let namespace = digest_text("pin-transaction");
    let copy = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        namespace: &namespace,
        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
    })
    .unwrap();
    std::fs::write(copy.path.join("work"), "candidate bytes").unwrap();
    let before = git_text(repo.path(), &["for-each-ref", "refs/plak/"], "refs").unwrap();
    assert!(seal_candidate(&copy.path, &namespace, "candidate", "not-an-object").is_err());
    assert_eq!(
        git_text(repo.path(), &["for-each-ref", "refs/plak/"], "refs").unwrap(),
        before
    );
    let sealed = seal_candidate(&copy.path, &namespace, "candidate", &copy.base.commit).unwrap();
    let refs = candidate_refs(&namespace, "candidate");
    assert_eq!(
        git_text(repo.path(), &["rev-parse", &refs[0]], "candidate")
            .unwrap()
            .trim(),
        sealed.commit
    );
    assert_eq!(
        git_text(repo.path(), &["rev-parse", &refs[1]], "base")
            .unwrap()
            .trim(),
        copy.base.commit
    );
    assert_eq!(
        git_text(
            repo.path(),
            &["rev-parse", &copy_base_ref(&namespace, "c1")],
            "mint base"
        )
        .unwrap()
        .trim(),
        copy.base.commit
    );
}

#[test]
fn adopted_candidate_and_provenance_survive_copy_prune_and_gc_prune_now() {
    let repo = git_repo();
    let namespace = digest_text("retained-provenance");
    let mint = |agent, base| {
        super::mint_worktree_from(&MintRequest {
            launch: repo.path(),
            agent_id: agent,

            namespace: &namespace,
            parent_cwd: repo.path(),
            mode: WorkspaceMode::Fork,
            base,
        })
        .unwrap()
    };
    let first = mint("c1", None);
    std::fs::write(first.path.join("first"), "first work").unwrap();
    let candidate = seal_candidate(&first.path, &namespace, "first", &first.base.commit).unwrap();
    let landing = adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &first.path,
        source_agent_id: fixture_source(&first.path),
        base_commit: &first.base.commit,
        base_change_id: None,
        candidate: &candidate,
        expected_target: None,
        resolver_paths: &[],
        namespace: &namespace,
        candidate_id: "first",
    })
    .unwrap();
    let refs = candidate_refs(&namespace, "first");
    assert_eq!(
        git_text(
            repo.path(),
            &["rev-parse", &copy_base_ref(&namespace, "c1")],
            "advanced base"
        )
        .unwrap()
        .trim(),
        candidate.commit
    );
    for (reference, expected) in [
        (&refs[2], &landing.target_before),
        (&refs[3], &landing.target_after),
    ] {
        assert_eq!(
            git_text(repo.path(), &["rev-parse", reference], "provenance")
                .unwrap()
                .trim(),
            expected
        );
    }
    assert_eq!(
        git_text(
            repo.path(),
            &["rev-parse", &format!("{}^", landing.target_after)],
            "parent"
        )
        .unwrap()
        .trim(),
        landing.target_before
    );
    let repeated = seal_candidate(
        &first.path,
        &namespace,
        "already-present",
        &first.base.commit,
    )
    .unwrap();
    let no_op = adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &first.path,
        source_agent_id: Some("c1"),
        base_commit: &first.base.commit,
        base_change_id: None,
        candidate: &repeated,
        expected_target: None,
        resolver_paths: &[],
        namespace: &namespace,
        candidate_id: "already-present",
    })
    .unwrap();
    assert_eq!(no_op.files_changed, 0);
    assert_eq!(
        git_text(
            repo.path(),
            &["rev-parse", &format!("{}^", no_op.target_after)],
            "no-op parent"
        )
        .unwrap()
        .trim(),
        no_op.target_before
    );
    assert_eq!(
        git_text(
            repo.path(),
            &["rev-parse", &copy_base_ref(&namespace, "c1")],
            "no-op base"
        )
        .unwrap()
        .trim(),
        repeated.commit
    );
    unmint_copy(repo.path(), &first.path, &namespace).unwrap();
    assert!(
        git_run(repo.path(), &["gc", "--prune=now"])
            .unwrap()
            .status
            .success()
    );
    for reference in &refs {
        assert!(
            git_run(repo.path(), &["cat-file", "-e", reference])
                .unwrap()
                .status
                .success()
        );
    }
    // A new copy pins its input independently of that input's record. Once
    // the old record is collected and all four refs dropped, adoption still
    // has its exact base, even after immediate collection.
    let second = mint("c2", Some(&candidate));
    unpin_candidate(repo.path(), &namespace, "first").unwrap();
    for reference in &refs {
        assert!(
            !git_run(repo.path(), &["show-ref", "--verify", "--quiet", reference])
                .unwrap()
                .status
                .success()
        );
    }
    assert!(
        git_run(repo.path(), &["gc", "--prune=now"])
            .unwrap()
            .status
            .success()
    );
    std::fs::write(second.path.join("second"), "second work").unwrap();
    let next = seal_candidate(&second.path, &namespace, "second", &second.base.commit).unwrap();
    adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &second.path,
        source_agent_id: fixture_source(&second.path),
        base_commit: &second.base.commit,
        base_change_id: None,
        candidate: &next,
        expected_target: None,
        resolver_paths: &[],
        namespace: &namespace,
        candidate_id: "second",
    })
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(repo.path().join("first")).unwrap(),
        "first work"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("second")).unwrap(),
        "second work"
    );
}

#[test]
fn conflict_parser_preserves_whitespace_and_tabs_in_paths() {
    let path = " leading\ttab and trailing ";
    let info = format!(
        "tree\0{mode} blob 1\t{path}\0{mode} blob 2\t{path}\0\0",
        mode = "100644"
    );
    assert_eq!(
        parse_merge_tree_conflicts(&info),
        vec![ConflictPath {
            path: path.into(),
            kind: "contents".into()
        }]
    );
    let messages = format!("tree\0\x001\0{path}\0CONFLICT (contents)\0message\0");
    assert_eq!(
        parse_merge_tree_conflicts(&messages),
        vec![ConflictPath {
            path: path.into(),
            kind: "contents".into()
        }]
    );
}

#[test]
fn copy_layout_matches_only_the_leaf_parent_and_grandparent() {
    for (path, expected) in [
        ("launch/.plak/worktrees/c1", Some(SessionVcs::Git)),
        ("launch/.plak/workspaces/c1", Some(SessionVcs::Jj)),
        ("launch/.plak/workspaces/c1/nested", None),
        ("launch/.plak/worktrees/c1/other/c2", None),
        ("launch/.plak/workspaces", None),
        ("launch/workspaces/c1", None),
    ] {
        assert_eq!(copy_layout_kind(Path::new(path)), expected, "{path}");
    }
}

fn git_repo_with_init(init: &[&str]) -> tempfile::TempDir {
    let root = tempdir().unwrap();
    for args in [
        init.to_vec(),
        vec!["config", "user.email", "plak@example.test"],
        vec!["config", "user.name", "plak"],
        vec!["config", "commit.gpgsign", "false"],
    ] {
        assert!(
            Command::new("git")
                .args(&args)
                .current_dir(root.path())
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::write(root.path().join("SEED.txt"), "seed\n").unwrap();
    for args in [vec!["add", "SEED.txt"], vec!["commit", "-m", "seed"]] {
        assert!(
            Command::new("git")
                .args(&args)
                .current_dir(root.path())
                .status()
                .unwrap()
                .success()
        );
    }
    root
}

fn jj_repo_with_init_args(init_args: &[&str]) -> tempfile::TempDir {
    let root = tempdir().unwrap();
    for args in [init_args, &["commit", "-m", "seed"]] {
        if args[0] == "commit" {
            std::fs::write(root.path().join("SEED.txt"), "seed\n").unwrap();
        }
        assert!(
            Command::new(std::env::var_os("PLAK_TEST_JJ").unwrap_or_else(|| "jj".into()))
                .args(["--no-pager"])
                .args([
                    "--config",
                    "user.name=plak",
                    "--config",
                    "user.email=plak@local",
                ])
                .args(args)
                .env("JJ_CONFIG", "/dev/null")
                .current_dir(root.path())
                .status()
                .unwrap()
                .success(),
            "jj {args:?} failed"
        );
    }
    root
}

/// With no configured identity, git derives a default email from the
/// host's FQDN; under musl without a network that lookup stalls every
/// reflog write for the resolver timeout. Plak's steps supply a fallback.
#[test]
fn ref_writes_without_a_configured_identity_use_the_fallback_email() {
    let root = tempdir().unwrap();
    let home = tempdir().unwrap();
    let isolated = |args: &[&str]| {
        let mut command = git_command(root.path());
        command
            .args(args)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1");
        assert!(command.status().unwrap().success(), "git {args:?}");
    };
    isolated(&["init", "-q", "-b", "main"]);
    isolated(&[
        "-c",
        "user.name=seed",
        "-c",
        "user.email=seed@local",
        "commit",
        "--allow-empty",
        "-qm",
        "seed",
    ]);
    isolated(&["update-ref", "-m", "probe", "refs/heads/probe", "HEAD"]);
    let reflog = std::fs::read_to_string(root.path().join(".git/logs/refs/heads/probe")).unwrap();
    let expected = std::env::var("EMAIL").unwrap_or_else(|_| FALLBACK_EMAIL.to_owned());
    assert!(reflog.contains(&format!("<{expected}>")), "{reflog}");
}

/// A `plak/c1` branch an earlier tree left behind does not block a new
/// `c1` fork.
#[test]
fn a_stale_plak_branch_does_not_block_a_fork_mint() {
    let repo = git_repo();
    assert!(
        Command::new("git")
            .args([
                "branch",
                &copy_names(&digest_text("fixture")[..8], "c1").branch
            ])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success()
    );
    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    assert_eq!(
        minted.branch,
        Some(copy_names(&digest_text("fixture")[..8], "c1").branch)
    );
    assert!(minted.path.join("SEED.txt").is_file());
}

/// A crashed first tree can retry cleanup after its `c1` was removed and
/// a second tree minted its own `c1`. Tree-scoped copy ids make those
/// physical resources distinct, so the stale retry cannot remove the
/// second tree's worktree or branch.
#[test]
fn stale_tree_cleanup_cannot_remove_another_trees_reused_child_id() {
    let repo = git_repo();
    let first_namespace = digest_text("tree-first");
    let second_namespace = digest_text("tree-second");
    let first = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &first_namespace,
    })
    .unwrap();
    unmint_copy(repo.path(), &first.path, &first_namespace).unwrap();

    let second = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &second_namespace,
    })
    .unwrap();
    assert_ne!(first.path, second.path);
    // A stale repeat of the first tree's cleanup finds its copy already
    // gone and succeeds without touching the second tree's copy.
    unmint_copy(repo.path(), &first.path, &first_namespace).unwrap();
    assert!(second.path.join("SEED.txt").is_file());
    let branch = second.branch.as_deref().unwrap();
    assert!(
        git_run(
            repo.path(),
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}")
            ]
        )
        .unwrap()
        .status
        .success()
    );
}

/// Concurrent mints in one jj repo must each leave a
/// *workspace* of the launch repo — `.jj/repo` a pointer file — never a
/// standalone repo, and none of them may be refused because a sibling was
/// adding a workspace at the same instant.
#[test]
fn concurrent_jj_mints_all_yield_workspace_pointer_copies() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let launch = repo.path().to_path_buf();
    let minted: Vec<_> = ["c1", "c2", "c3", "c4"]
        .into_iter()
        .map(|agent_id| {
            let launch = launch.clone();
            std::thread::spawn(move || {
                mint_worktree_from(&launch, agent_id, &launch, WorkspaceMode::Fork, None)
                    .map(|copy| copy.path)
            })
        })
        .collect();
    for handle in minted {
        let path = handle
            .join()
            .unwrap()
            .unwrap_or_else(|error| panic!("concurrent mint refused: {}", error.detail));
        let pointer = path.join(".jj").join("repo");
        assert!(
            pointer.is_file(),
            "{} is not a workspace pointer of the launch repo",
            pointer.display()
        );
        assert!(jj_detached_copy(&path).is_none());
        // The copy is a workspace, so the launch repo can read it.
        assert!(jj_snapshot(&path).is_ok());
    }
}

/// A copy whose `.jj/repo` is a *directory* is a
/// standalone repo, not a workspace of the launch repo. Every id it
/// reports is foreign, so it is refused by name rather than snapshotted,
/// compared against a base, or sealed as diverged.
#[test]
fn a_standalone_jj_repo_in_a_minted_copy_is_refused_by_name() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let launch = repo.path().to_path_buf();
    let copy = mint_worktree_from(&launch, "c1", &launch, WorkspaceMode::Fork, None).unwrap();
    let base = copy.base.clone();
    std::fs::rename(copy.path.join(".jj"), copy.path.join(".jj.bak")).unwrap();
    assert!(
        Command::new(std::env::var_os("PLAK_TEST_JJ").unwrap_or_else(|| "jj".into()))
            .args(["--no-pager", "git", "init"])
            .args([
                "--config",
                "user.name=plak",
                "--config",
                "user.email=plak@local",
            ])
            .env("JJ_CONFIG", "/dev/null")
            .current_dir(&copy.path)
            .status()
            .unwrap()
            .success()
    );
    assert!(copy.path.join(".jj").join("repo").is_dir());
    let error = jj_snapshot(&copy.path).unwrap_err();
    assert_eq!(error.kind, VcsErrorKind::MintUnavailable);
    assert!(
        error.detail.contains("not a workspace of the launch repo") && error.detail.contains("c1"),
        "{}",
        error.detail
    );
    let error = jj_diverged_from_base(&copy.path, base.change_id.as_deref(), base.commit.as_str())
        .unwrap_err();
    assert!(
        error.detail.contains("standalone jj repo"),
        "{}",
        error.detail
    );
    let error = seal_candidate(
        &copy.path,
        &fixture_namespace("c1"),
        "candidate",
        &base.commit,
    )
    .unwrap_err();
    assert_eq!(error.kind, VcsErrorKind::MintUnavailable);
    assert!(
        error.detail.contains("not a workspace of the launch repo") && error.detail.contains("c1"),
        "{}",
        error.detail
    );
}

#[test]
fn jj_candidate_resolution_uses_immutable_commit_identity() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let saved = jj_snapshot(repo.path()).unwrap();
    std::fs::write(repo.path().join("later.txt"), "later").unwrap();
    let current = jj_snapshot(repo.path()).unwrap();
    assert_ne!(saved.commit, current.commit);
    assert_eq!(jj::resolve(repo.path(), &saved.commit), Some(saved.commit));
    assert_eq!(jj::resolve(repo.path(), "not an id"), None);
}

#[test]
fn git_untouched_fork_over_dirty_parent_reports_zero_zero() {
    let repo = git_repo();
    std::fs::write(repo.path().join("DIRT.txt"), "dirt\n").unwrap();
    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    assert_eq!(
        ahead_behind(&minted.path, repo.path(), Some(&minted.base.commit)),
        Some((0, 0))
    );
}

#[test]
fn adopted_child_with_uncommitted_work_reports_zero_ahead() {
    let repo = git_repo();
    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    std::fs::write(minted.path.join("ADOPTED.txt"), "adopted\n").unwrap();
    std::fs::write(minted.path.join("SEED.txt"), "edited seed\n").unwrap();
    let candidate = seal_candidate(
        &minted.path,
        &digest_text("fixture"),
        "cand-1",
        &minted.base.commit,
    )
    .unwrap();
    adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &minted.path,
        source_agent_id: fixture_source(&minted.path),
        base_commit: &minted.base.commit,
        base_change_id: None,
        candidate: &candidate,
        expected_target: None,
        resolver_paths: &[],
        namespace: &digest_text("fixture"),
        candidate_id: "cand-1",
    })
    .unwrap();
    let base = candidate.commit.as_str();
    let status = git_in(&minted.path, &["status", "--porcelain"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("SEED.txt"));
    assert_eq!(
        ahead_behind(&minted.path, repo.path(), Some(base)),
        Some((0, 0))
    );
    git_in(&minted.path, &["add", "ADOPTED.txt", "SEED.txt"]);
    git_in(
        &minted.path,
        &["commit", "-qm", "commit exactly the adopted work"],
    );
    assert_eq!(
        ahead_behind(&minted.path, repo.path(), Some(base)),
        Some((0, 0))
    );
    std::fs::write(minted.path.join("ADOPTED.txt"), "edited\n").unwrap();
    assert_eq!(
        ahead_behind(&minted.path, repo.path(), Some(base)),
        Some((1, 0))
    );
    git_in(&minted.path, &["add", "ADOPTED.txt", "SEED.txt"]);
    git_in(&minted.path, &["commit", "-qm", "continued work"]);
    assert_eq!(
        ahead_behind(&minted.path, repo.path(), Some(base)),
        Some((1, 0))
    );
}

#[test]
fn child_uncommitted_edit_counts_one_ahead() {
    let repo = git_repo();
    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    std::fs::write(minted.path.join("AHEAD.txt"), "ahead\n").unwrap();
    assert_eq!(
        ahead_behind(&minted.path, repo.path(), Some(&minted.base.commit)),
        Some((1, 0))
    );
}

#[test]
fn parent_commit_of_mint_dirt_adds_no_behind() {
    let repo = git_repo();
    std::fs::write(repo.path().join("DIRT.txt"), "dirt\n").unwrap();
    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    git_in(repo.path(), &["add", "DIRT.txt"]);
    git_in(repo.path(), &["commit", "-q", "-m", "mint dirt"]);
    assert_eq!(
        ahead_behind(&minted.path, repo.path(), Some(&minted.base.commit)),
        Some((0, 0))
    );
    std::fs::write(repo.path().join("DIRT.txt"), "later\n").unwrap();
    assert_eq!(
        ahead_behind(&minted.path, repo.path(), Some(&minted.base.commit)),
        Some((0, 1))
    );
}

#[test]
fn parent_commit_plus_mint_dirt_counts_one_behind() {
    let repo = git_repo();
    std::fs::write(repo.path().join("a"), "mint dirt\n").unwrap();
    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    std::fs::write(repo.path().join("y"), "committed later\n").unwrap();
    git_in(repo.path(), &["add", "y"]);
    git_in(repo.path(), &["commit", "-qm", "new file"]);
    assert_eq!(
        ahead_behind(&minted.path, repo.path(), Some(&minted.base.commit)),
        Some((0, 1))
    );
}

#[test]
fn secret_only_changes_count_nothing() {
    let repo = git_repo();
    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    std::fs::write(minted.path.join(".env"), "CHILD=1\n").unwrap();
    std::fs::write(repo.path().join(".env"), "PARENT=1\n").unwrap();
    assert_eq!(
        ahead_behind(&minted.path, repo.path(), Some(&minted.base.commit)),
        Some((0, 0))
    );
    assert_eq!(ahead_behind(&minted.path, repo.path(), None), None);
}

fn colocate_jj(repo: &Path) {
    assert!(
        Command::new(std::env::var_os("PLAK_TEST_JJ").unwrap_or_else(|| "jj".into()))
            .args([
                "--no-pager",
                "--config",
                "user.name=plak",
                "--config",
                "user.email=plak@local",
                "git",
                "init",
                "--colocate",
            ])
            .env("JJ_CONFIG", "/dev/null")
            .current_dir(repo)
            .status()
            .unwrap()
            .success(),
        "jj git init --colocate failed"
    );
}

#[test]
fn git_worktree_copy_unmints_through_git_after_colocation() {
    if !jj_available() {
        return;
    }
    let repo = git_repo();
    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("t-c1"),
    })
    .unwrap();
    colocate_jj(repo.path());
    assert_eq!(detect_vcs(repo.path()).unwrap(), SessionVcs::Jj);
    unmint_copy(repo.path(), &minted.path, &digest_text("fixture")).unwrap();
    assert!(!minted.path.exists());
    assert!(
        !git_run(
            repo.path(),
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}", minted.branch.as_ref().unwrap())
            ],
        )
        .unwrap()
        .status
        .success()
    );
}

#[test]
fn git_fork_seals_after_launch_colocation() {
    if !jj_available() {
        return;
    }
    let repo = git_repo();
    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    std::fs::write(minted.path.join("H.txt"), "child\n").unwrap();
    colocate_jj(repo.path());
    std::fs::create_dir(minted.path.join(".jj")).unwrap();
    let namespace = digest_text("fixture");
    let sealed = seal_candidate(&minted.path, &namespace, "cand-1", &minted.base.commit).unwrap();
    let reference = candidate_ref(&namespace, "cand-1");
    assert!(
        git_run(
            repo.path(),
            &["show-ref", "--verify", "--quiet", reference.as_str()],
        )
        .unwrap()
        .status
        .success(),
        "seal did not pin {reference}"
    );
    let refused = adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &minted.path,
        source_agent_id: fixture_source(&minted.path),
        base_commit: &minted.base.commit,
        base_change_id: None,
        candidate: &sealed,
        expected_target: None,
        resolver_paths: &[],
        namespace: &digest_text("fixture"),
        candidate_id: "cand-1",
    })
    .unwrap_err();
    assert!(
        matches!(refused, AdoptFailure::Unavailable(ref reason) if reason.contains("git candidate into a jj target")),
        "{refused:?}"
    );
}

#[test]
fn colocated_launch_keeps_all_copy_queries_and_maintenance_on_git() {
    if !jj_available() {
        return;
    }
    let repo = git_repo();
    std::fs::write(repo.path().join(".gitignore"), "target/\n").unwrap();
    git_in(repo.path(), &["add", ".gitignore"]);
    git_in(repo.path(), &["commit", "-qm", "ignore build cache"]);
    let copy = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    std::fs::write(copy.path.join("WIP.txt"), "work\n").unwrap();
    colocate_jj(repo.path());
    let namespace = digest_text("colocation");
    let sealed = seal_candidate(&copy.path, &namespace, "candidate", &copy.base.commit).unwrap();
    assert!(copy_is_dirty(&copy.path));
    assert_eq!(workspace_label(&copy.path), copy.branch);
    assert_eq!(
        ahead_behind(&copy.path, repo.path(), Some(&copy.base.commit)),
        Some((1, 0))
    );
    std::fs::create_dir(copy.path.join("target")).unwrap();
    std::fs::write(copy.path.join("target/cache"), "disposable\n").unwrap();
    maintenance::check_reclaimable(&copy.path, Some(&sealed)).unwrap();
    assert!(maintenance::trim_disposable_target(&copy.path).unwrap());
    assert!(!copy.path.join("target").exists());
    let refused = adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &copy.path,
        source_agent_id: fixture_source(&copy.path),
        base_commit: &copy.base.commit,
        base_change_id: None,
        candidate: &sealed,
        expected_target: None,
        resolver_paths: &[],
        namespace: &digest_text("fixture"),
        candidate_id: "cand-1",
    })
    .unwrap_err();
    assert!(
        matches!(refused, AdoptFailure::Unavailable(reason) if reason.contains("git candidate into a jj target: not yet supported"))
    );
    unpin_candidate(&copy.path, &namespace, "candidate").unwrap();
    assert!(
        !git_run(
            repo.path(),
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &candidate_ref(&namespace, "candidate")
            ]
        )
        .unwrap()
        .status
        .success()
    );
}

#[test]
fn jj_adoption_reports_bounded_files_with_the_exact_full_count() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let copy = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    for i in 0..70 {
        std::fs::write(copy.path.join(format!("WORK-{i:02}.txt")), "work\n").unwrap();
    }
    let sealed = seal_candidate(
        &copy.path,
        &digest_text("jj-receipt"),
        "candidate",
        &copy.base.commit,
    )
    .unwrap();
    let landing = adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &copy.path,
        source_agent_id: fixture_source(&copy.path),
        base_commit: &copy.base.commit,
        base_change_id: copy.base.change_id.as_deref(),
        candidate: &sealed,
        expected_target: None,
        resolver_paths: &[],
        namespace: &digest_text("fixture"),
        candidate_id: "cand-1",
    })
    .unwrap();
    assert_eq!(landing.files_changed, 70);
    assert_eq!(
        landing.receipt_files(),
        (
            (0..64).map(|i| format!("A WORK-{i:02}.txt")).collect(),
            true
        )
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("WORK-69.txt")).unwrap(),
        "work\n"
    );
}

#[test]
fn detect_vcs_prefers_jj_when_both_exist() {
    let root = tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    std::fs::create_dir(root.path().join(".jj")).unwrap();
    assert_eq!(detect_vcs(root.path()).unwrap(), SessionVcs::Jj);
}

#[test]
fn detect_vcs_git_only() {
    let root = tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    assert_eq!(detect_vcs(root.path()).unwrap(), SessionVcs::Git);
}

#[test]
fn detect_vcs_neither_is_unavailable() {
    let root = tempdir().unwrap();
    assert_eq!(
        detect_vcs(root.path()).unwrap_err().kind,
        VcsErrorKind::MintUnavailable
    );
}

#[test]
fn failed_attempt_snapshot_ref_is_create_only() {
    assert_failed_snapshot_ref_is_create_only(&git_repo());
}

#[test]
fn failed_attempt_snapshot_ref_is_create_only_in_sha256_repositories() {
    assert_failed_snapshot_ref_is_create_only(&git_repo_with_init(&[
        "init",
        "-b",
        "main",
        "--object-format=sha256",
    ]));
}

fn assert_failed_snapshot_ref_is_create_only(repo: &tempfile::TempDir) {
    let namespace = digest_text("create-only-failure");
    let id = "failed-worker-a1";
    std::fs::write(repo.path().join("SEED.txt"), "first failure\n").unwrap();
    let first = seal_candidate(repo.path(), &namespace, id, "HEAD").unwrap();
    let repeated = seal_candidate(repo.path(), &namespace, id, "HEAD").unwrap_err();
    let reference = candidate_ref(&namespace, id);
    assert!(repeated.detail.contains(&reference), "{repeated:?}");
    std::fs::write(repo.path().join("SEED.txt"), "later work\n").unwrap();
    let error = seal_candidate(repo.path(), &namespace, id, "HEAD").unwrap_err();
    assert!(error.detail.contains(&reference), "{error:?}");
    assert_eq!(
        git_text(repo.path(), &["rev-parse", &reference], "ref").unwrap(),
        first.commit
    );
    assert_eq!(
        git_text(
            repo.path(),
            &["show", &format!("{reference}:SEED.txt")],
            "seed"
        )
        .unwrap(),
        "first failure"
    );
}

#[test]
fn failed_attempt_jj_snapshot_ref_is_create_only() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo_with_init_args(&["git", "init", "--no-colocate"]);
    let namespace = digest_text("create-only-jj-failure");
    let id = "failed-worker-a1";
    let base = jj_snapshot(repo.path()).unwrap().commit;
    std::fs::write(repo.path().join("SEED.txt"), "first failure\n").unwrap();
    let first = seal_candidate(repo.path(), &namespace, id, &base).unwrap();
    let repeated = seal_candidate(repo.path(), &namespace, id, &base).unwrap_err();
    let reference = candidate_ref(&namespace, id);
    assert!(repeated.detail.contains(&reference), "{repeated:?}");
    std::fs::write(repo.path().join("SEED.txt"), "later work\n").unwrap();
    let error = seal_candidate(repo.path(), &namespace, id, &base).unwrap_err();
    assert!(error.detail.contains(&reference), "{error:?}");
    let output = Command::new("git")
        .arg("--git-dir=.jj/repo/store/git")
        .args(["rev-parse", &reference])
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        first.commit
    );
}

/// the snapshot sees modified, untracked, and deleted paths,
/// and leaves the real index and the working copy alone.
#[test]
fn failed_attempt_snapshot_pins_dirty_files_without_moving_branch() {
    let repo = git_repo();
    let head = git_text(repo.path(), &["rev-parse", "HEAD"], "head").unwrap();
    let branch = git_text(repo.path(), &["symbolic-ref", "HEAD"], "branch").unwrap();
    std::fs::write(repo.path().join("SEED.txt"), "partial work\n").unwrap();
    std::fs::write(repo.path().join("NEW.txt"), "untracked work\n").unwrap();
    std::fs::write(repo.path().join(".env"), "SANITIZED_FIXTURE=1\n").unwrap();
    let index = std::fs::read(repo.path().join(".git/index")).unwrap();
    let namespace = digest_text("failure-test");
    let snap = seal_candidate(repo.path(), &namespace, "failed-worker-a1", "HEAD").unwrap();
    let reference = candidate_ref(&namespace, "failed-worker-a1");
    let files = git_text(
        repo.path(),
        &["ls-tree", "-r", "--name-only", &reference],
        "files",
    )
    .unwrap();
    assert!(!files.contains(".env"));
    assert_eq!(
        git_text(repo.path(), &["rev-parse", &reference], "ref").unwrap(),
        snap.commit
    );
    assert_eq!(
        git_text(
            repo.path(),
            &["show", &format!("{reference}:NEW.txt")],
            "new"
        )
        .unwrap(),
        "untracked work"
    );
    assert_eq!(
        git_text(
            repo.path(),
            &["show", &format!("{reference}:SEED.txt")],
            "seed"
        )
        .unwrap(),
        "partial work"
    );
    assert_eq!(
        git_text(repo.path(), &["rev-parse", "HEAD"], "head").unwrap(),
        head
    );
    assert_eq!(
        git_text(repo.path(), &["symbolic-ref", "HEAD"], "branch").unwrap(),
        branch
    );
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        index
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("NEW.txt")).unwrap(),
        "untracked work\n"
    );
}

#[test]
fn snapshot_captures_dirty_state_without_touching_the_index() {
    let repo = git_repo();
    std::fs::write(repo.path().join("SEED.txt"), "changed\n").unwrap();
    std::fs::write(repo.path().join("NEW.txt"), "new\n").unwrap();
    let before = std::fs::read(repo.path().join(".git/index")).unwrap();
    let snap = snapshot(repo.path(), "t1").unwrap();
    assert_eq!(snap.commit.len(), 40, "{}", snap.commit);
    assert_eq!(snap.content.len(), 40, "{}", snap.content);
    assert!(snap.change_id.is_none());
    let listed = git_text(
        repo.path(),
        &["ls-tree", "--name-only", snap.content.as_str()],
        "ls-tree",
    )
    .unwrap();
    assert!(listed.contains("NEW.txt"), "{listed}");
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        before,
        "the real index was rewritten"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("SEED.txt")).unwrap(),
        "changed\n"
    );
}

/// The snapshot commit must not pin a secret the tool policy excludes.
#[test]
fn snapshot_excludes_secret_paths() {
    let repo = git_repo();
    std::fs::write(repo.path().join(".env"), "TOKEN=1\n").unwrap();
    std::fs::write(repo.path().join("app.pem"), "key\n").unwrap();
    std::fs::write(repo.path().join("keep.txt"), "keep\n").unwrap();
    let snap = snapshot(repo.path(), "secrets").unwrap();
    let listed = git_text(
        repo.path(),
        &["ls-tree", "-r", "--name-only", snap.content.as_str()],
        "ls-tree",
    )
    .unwrap();
    assert!(!listed.contains(".env"), "{listed}");
    assert!(!listed.contains("app.pem"), "{listed}");
    assert!(listed.contains("keep.txt"), "{listed}");
}

#[test]
fn parse_merge_tree_conflicts_reads_the_info_section() {
    let stdout = "\
abc123\0\
100644 aaa 1\tsrc/a.rs\0\
100644 bbb 2\timg.png\0\
100644 ccc 1\tgone.txt\0\
\0\
1\0src/a.rs\0Auto-merging\0Auto-merging src/a.rs\n\0\
1\0src/a.rs\0CONFLICT (contents)\0CONFLICT (content): Merge conflict in src/a.rs\n\0\
1\0img.png\0CONFLICT (binary)\0warning: Cannot merge binary files: img.png\n\0\
1\0img.png\0CONFLICT (contents)\0CONFLICT (content): Merge conflict in img.png\n\0\
1\0gone.txt\0CONFLICT (modify/delete)\0CONFLICT (modify/delete): gone.txt deleted\n\0";
    assert_eq!(
        parse_merge_tree_conflicts(stdout),
        vec![
            ConflictPath {
                path: "src/a.rs".to_owned(),
                kind: "contents".to_owned(),
            },
            ConflictPath {
                path: "img.png".to_owned(),
                kind: "binary".to_owned(),
            },
            ConflictPath {
                path: "gone.txt".to_owned(),
                kind: "modify/delete".to_owned(),
            },
        ]
    );
}

/// A real `merge-tree -z` names binary and modify/delete instead of collapsing
/// them into a contents conflict. The child copy stays untouched.
#[test]
fn binary_and_modify_delete_conflicts_name_their_kinds() {
    let repo = git_repo();
    std::fs::create_dir(repo.path().join("src")).unwrap();
    std::fs::write(repo.path().join("src/a.rs"), "base\n").unwrap();
    std::fs::write(repo.path().join("img.png"), b"AAA").unwrap();
    std::fs::write(repo.path().join("gone.txt"), "base\n").unwrap();
    git_in(repo.path(), &["add", "."]);
    git_in(repo.path(), &["commit", "-q", "-m", "files"]);

    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    std::fs::write(repo.path().join("src/a.rs"), "parent\n").unwrap();
    std::fs::write(repo.path().join("img.png"), b"BBB\0").unwrap();
    std::fs::write(repo.path().join("gone.txt"), "parent\n").unwrap();
    std::fs::write(minted.path.join("src/a.rs"), "child\n").unwrap();
    std::fs::write(minted.path.join("img.png"), b"CCC\0").unwrap();
    std::fs::remove_file(minted.path.join("gone.txt")).unwrap();

    let candidate = seal_candidate(
        &minted.path,
        &digest_text("fixture"),
        "cand-1",
        &minted.base.commit,
    )
    .unwrap();
    let failure = adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &minted.path,
        source_agent_id: fixture_source(&minted.path),
        base_commit: &minted.base.commit,
        base_change_id: None,
        candidate: &candidate,
        expected_target: None,
        resolver_paths: &[],
        namespace: &digest_text("fixture"),
        candidate_id: "cand-1",
    })
    .unwrap_err();
    let AdoptFailure::Conflict { paths, .. } = failure else {
        panic!("expected a conflict, got {failure:?}");
    };
    let kind = |name: &str| {
        paths
            .iter()
            .find(|conflict| conflict.path == name)
            .map(|conflict| conflict.kind.as_str())
    };
    assert_eq!(kind("src/a.rs"), Some("contents"), "{paths:?}");
    assert_eq!(kind("img.png"), Some("binary"), "{paths:?}");
    assert_eq!(kind("gone.txt"), Some("modify/delete"), "{paths:?}");
    assert_eq!(
        std::fs::read(minted.path.join("src/a.rs")).unwrap(),
        b"child\n"
    );
    assert_eq!(
        std::fs::read(minted.path.join("img.png")).unwrap(),
        b"CCC\0"
    );
    assert!(!minted.path.join("gone.txt").exists());
}

#[test]
fn snapshot_token_matches_commit_content_or_pair() {
    let snap = VcsSnapshot {
        history_left_base: false,
        commit: "c".into(),
        content: "t".into(),
        change_id: None,
    };
    assert_eq!(snap.token(), "c:t");
    assert!(snap.matches_expectation("c:t"));
    assert!(snap.matches_expectation("c"));
    assert!(snap.matches_expectation("t"));
    assert!(!snap.matches_expectation("other"));
    assert!(!snap.matches_expectation(""));
}

/// B4: a subprocess refusal quotes one bounded line of stderr.
#[test]
fn stderr_excerpt_is_one_bounded_line() {
    assert_eq!(stderr_excerpt(b""), "(no stderr)");
    assert_eq!(
        stderr_excerpt(b"error: patch failed: a.rs:1\n\nerror: a.rs: patch does not apply\n"),
        "error: patch failed: a.rs:1 | error: a.rs: patch does not apply"
    );
    let long = vec![b'x'; STDERR_EXCERPT_BYTES * 2];
    assert_eq!(stderr_excerpt(&long).len(), STDERR_EXCERPT_BYTES);
}

/// the hook runs in the copy with the template env and
/// reports a non-zero exit with its output.
#[test]
fn run_mint_hook_reports_exit_and_output() {
    let cwd = tempdir().unwrap();
    let mut env = BTreeMap::new();
    env.insert("PLAK_HOOK_VALUE".to_owned(), "hooked".to_owned());
    run_mint_hook(cwd.path(), "printf %s \"$PLAK_HOOK_VALUE\" > out.txt", &env).unwrap();
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("out.txt")).unwrap(),
        "hooked"
    );
    let error = run_mint_hook(cwd.path(), "echo why >&2; exit 7", &env).unwrap_err();
    assert!(error.starts_with("hook exited 7:"), "{error}");
    assert!(error.contains("why"), "{error}");
}

/// A `git` that stalls is killed at its ceiling and reported as a
/// timeout, and a git that answers keeps its full output; neither may
/// prompt for credentials.
#[test]
fn a_stalled_git_is_killed_at_its_ceiling() {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = tempdir().unwrap();
    let fake = bin.path().join("git");
    // The fake runs with only its own directory on PATH, so it names the
    // `sleep` this test's PATH resolves.
    let sleep = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|directory| directory.join("sleep"))
        .find(|candidate| candidate.is_file())
        .unwrap();
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nfor last; do :; done\n[ \"$last\" = slow ] && {} 30\necho \"prompt=$GIT_TERMINAL_PROMPT askpass=[$GIT_ASKPASS] $*\"\n",
            sleep.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake_git = |arg: &str| {
        let mut command = git_command(bin.path());
        command.arg(arg).env("PATH", bin.path());
        command
    };
    let started = std::time::Instant::now();
    let error = output_within(fake_git("slow"), std::time::Duration::from_millis(300)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    let output = output_within(fake_git("fast"), GIT_QUERY_TIMEOUT).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "prompt=0 askpass=[] \
         -c core.fsmonitor=false -c submodule.recurse=false -c core.hooksPath=/dev/null \
         -c protocol.ext.allow=never -c core.pager=cat -c gc.auto=0 \
         -c diff.external= -c core.sshCommand=false -c credential.helper= fast"
    );
}

/// Plak's git steps inherit no `GIT_*` steering (`GIT_DIR`,
/// `GIT_WORK_TREE`, `GIT_CONFIG_*`, ...) from the process that started it.
#[test]
fn git_steps_drop_inherited_git_environment() {
    let mut command = Command::new("/usr/bin/env");
    command
        .env("GIT_DIR", "/elsewhere")
        .env("GIT_WORK_TREE", "/elsewhere")
        .env("GIT_CONFIG_PARAMETERS", "'core.hookspath'='/tmp'")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_EXTERNAL_DIFF", "/tmp/differ")
        // These print the Authorization header a clone sends.
        .env("GIT_CURL_VERBOSE", "1")
        .env("GIT_TRACE_CURL", "1")
        .env("GIT_TRACE_CURL_NO_DATA", "1")
        .env("GIT_TRACE_REDACT", "0")
        .env("GIT_REDACT_COOKIES", "none")
        .env("PLAK_KEEP", "kept");
    strip_git_environment(&mut command);
    let output = command.output().unwrap();
    let environment = String::from_utf8_lossy(&output.stdout);
    assert!(environment.lines().any(|line| line == "PLAK_KEEP=kept"));
    assert!(!environment.lines().any(|line| line.starts_with("GIT_")));

    let built = git_command(Path::new("/"));
    let envs: Vec<_> = built.get_envs().collect();
    for name in [
        "GIT_DIR",
        "GIT_INDEX_FILE",
        "GIT_CONFIG_COUNT",
        "GIT_SSH_COMMAND",
    ] {
        assert!(
            envs.contains(&(std::ffi::OsStr::new(name), None)),
            "{name} reaches Plak's git"
        );
    }
}

fn git_in(repo: &Path, args: &[&str]) -> Output {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// A script that leaves `marker` behind when anything runs it.
fn tripwire(dir: &Path, name: &str, marker: &Path) -> String {
    use std::os::unix::fs::PermissionsExt as _;
    let script = dir.join(name);
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho ran >> '{}'\necho garbage\nexit 1\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script.display().to_string()
}

/// Repository hooks and the fsmonitor hook never run inside a mint, seal
/// or adopt, even when the repository points `core.hooksPath` at failing
/// hooks.
#[test]
fn repository_hooks_never_run_in_plak_git_steps() {
    let repo = git_repo();
    let tools = tempdir().unwrap();
    let marker = tools.path().join("ran");
    let hooks = tools.path().join("hooks");
    std::fs::create_dir(&hooks).unwrap();
    for hook in [
        "post-checkout",
        "pre-commit",
        "post-index-change",
        "reference-transaction",
    ] {
        tripwire(&hooks, hook, &marker);
    }
    let monitor = tripwire(tools.path(), "fsmonitor", &marker);
    git_in(
        repo.path(),
        &["config", "core.hooksPath", &hooks.display().to_string()],
    );
    git_in(repo.path(), &["config", "core.fsmonitor", &monitor]);

    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    std::fs::write(minted.path.join("SEED.txt"), "child\n").unwrap();
    let candidate = seal_candidate(
        &minted.path,
        &digest_text("fixture"),
        "cand-1",
        &minted.base.commit,
    )
    .unwrap();
    adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &minted.path,
        source_agent_id: fixture_source(&minted.path),
        base_commit: &minted.base.commit,
        base_change_id: None,
        candidate: &candidate,
        expected_target: None,
        resolver_paths: &[],
        namespace: &digest_text("fixture"),
        candidate_id: "cand-1",
    })
    .unwrap();
    unmint_copy(repo.path(), &minted.path, &digest_text("fixture")).unwrap();
    assert_eq!(
        std::fs::read_to_string(repo.path().join("SEED.txt")).unwrap(),
        "child\n"
    );
    assert!(!marker.exists(), "a repository hook ran inside Plak's git");
}

/// External diff drivers and textconv filters configured by the
/// repository are ignored by the adopt diff, so the landed bytes are the
/// candidate's own and no configured program runs.
#[test]
fn adopt_ignores_external_diff_and_textconv() {
    let repo = git_repo();
    let tools = tempdir().unwrap();
    let marker = tools.path().join("ran");
    let external = tripwire(tools.path(), "external", &marker);
    let textconv = tripwire(tools.path(), "textconv", &marker);
    git_in(repo.path(), &["config", "diff.external", &external]);
    git_in(repo.path(), &["config", "diff.evil.textconv", &textconv]);
    std::fs::write(repo.path().join(".gitattributes"), "*.txt diff=evil\n").unwrap();
    git_in(repo.path(), &["add", ".gitattributes"]);
    git_in(repo.path(), &["commit", "-q", "-m", "attributes"]);

    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    std::fs::write(minted.path.join("SEED.txt"), "seed\nchild line\n").unwrap();
    std::fs::write(minted.path.join("NEW.txt"), "new\n").unwrap();
    let candidate = seal_candidate(
        &minted.path,
        &digest_text("fixture"),
        "cand-1",
        &minted.base.commit,
    )
    .unwrap();
    let landing = adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &minted.path,
        source_agent_id: fixture_source(&minted.path),
        base_commit: &minted.base.commit,
        base_change_id: None,
        candidate: &candidate,
        expected_target: None,
        resolver_paths: &[],
        namespace: &digest_text("fixture"),
        candidate_id: "cand-1",
    })
    .unwrap();
    assert_eq!(landing.files_changed, 2);
    assert_eq!(
        std::fs::read_to_string(repo.path().join("SEED.txt")).unwrap(),
        "seed\nchild line\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("NEW.txt")).unwrap(),
        "new\n"
    );
    assert!(
        !marker.exists(),
        "a configured diff program ran inside the adopt"
    );
}

/// The receipt names each landed path with its status, and stops at 64
/// entries while `files_changed` keeps the full count.
#[test]
fn adopt_receipt_lists_changed_files_with_status_and_bounds_at_64() {
    let repo = git_repo();
    for (name, body) in [
        ("0-keep.txt", "keep\n"),
        ("1-gone.txt", "gone\n"),
        ("2-old.txt", "same body\n"),
        ("3-mode.txt", "mode\n"),
    ] {
        std::fs::write(repo.path().join(name), body).unwrap();
    }
    git_in(repo.path(), &["add", "."]);
    git_in(repo.path(), &["commit", "-q", "-m", "base files"]);

    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    std::fs::write(minted.path.join("0-keep.txt"), "keep\nchanged\n").unwrap();
    std::fs::remove_file(minted.path.join("1-gone.txt")).unwrap();
    std::fs::rename(minted.path.join("2-old.txt"), minted.path.join("2-new.txt")).unwrap();
    std::fs::remove_file(minted.path.join("3-mode.txt")).unwrap();
    std::os::unix::fs::symlink("0-keep.txt", minted.path.join("3-mode.txt")).unwrap();
    std::fs::write(minted.path.join("4-added.txt"), "added\n").unwrap();
    for index in 0..70 {
        std::fs::write(
            minted.path.join(format!("9-extra-{index:02}")),
            format!("extra {index}\n"),
        )
        .unwrap();
    }

    let candidate = seal_candidate(
        &minted.path,
        &digest_text("fixture"),
        "cand-1",
        &minted.base.commit,
    )
    .unwrap();
    let landing = adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &minted.path,
        source_agent_id: fixture_source(&minted.path),
        base_commit: &minted.base.commit,
        base_change_id: None,
        candidate: &candidate,
        expected_target: None,
        resolver_paths: &[],
        namespace: &digest_text("fixture"),
        candidate_id: "cand-1",
    })
    .unwrap();
    let (files, truncated) = landing.receipt_files();
    assert_eq!(landing.files_changed, 75, "{files:?}");
    assert!(truncated);
    assert_eq!(files.len(), ADOPT_RECEIPT_FILE_LIMIT);
    for line in [
        "M 0-keep.txt",
        "D 1-gone.txt",
        "R 2-old.txt -> 2-new.txt",
        "T 3-mode.txt",
        "A 4-added.txt",
    ] {
        assert!(
            files.iter().any(|got| got == line),
            "missing {line} in {files:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(repo.path().join("0-keep.txt")).unwrap(),
        "keep\nchanged\n"
    );
    assert!(!repo.path().join("1-gone.txt").exists());
    assert_eq!(
        std::fs::read_to_string(repo.path().join("2-new.txt")).unwrap(),
        "same body\n"
    );
    assert!(!repo.path().join("2-old.txt").exists());
    assert!(repo.path().join("4-added.txt").is_file());
}

// APFS refuses file names that are not valid UTF-8, so the case only exists
// on Linux filesystems.
#[cfg(target_os = "linux")]
#[test]
fn adopt_receipt_uses_lossy_names_without_losing_non_utf8_files() {
    use std::os::unix::ffi::OsStrExt as _;

    let repo = git_repo();
    let minted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("c1"),
    })
    .unwrap();
    let name = std::ffi::OsStr::from_bytes(b"non-utf8-\xff.txt");
    std::fs::write(minted.path.join(name), "work\n").unwrap();
    let candidate = seal_candidate(
        &minted.path,
        &digest_text("fixture"),
        "cand-1",
        &minted.base.commit,
    )
    .unwrap();
    let landing = adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &minted.path,
        source_agent_id: fixture_source(&minted.path),
        base_commit: &minted.base.commit,
        base_change_id: None,
        candidate: &candidate,
        expected_target: None,
        resolver_paths: &[],
        namespace: &digest_text("fixture"),
        candidate_id: "cand-1",
    })
    .unwrap();
    assert_eq!(
        landing.receipt_files(),
        (vec!["A non-utf8-\u{fffd}.txt".into()], false)
    );
    assert_eq!(std::fs::read(repo.path().join(name)).unwrap(), b"work\n");
}

/// A copy whose directory and registration are already gone (an earlier
/// removal, or by hand) unmints cleanly: only its branch is left to drop,
/// and a repeat is a no-op. A directory that is still present and
/// registered is removed as before.
#[test]
fn unmint_of_an_already_removed_copy_drops_only_its_branch() {
    let repo = git_repo();
    let copy = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("t-c1"),
    })
    .unwrap();
    let removed = git_in(
        repo.path(),
        &[
            "worktree",
            "remove",
            "--force",
            copy.path.display().to_string().as_str(),
        ],
    );
    assert!(removed.status.success());
    assert!(!copy.path.exists());
    let branch = |repo: &Path| {
        git_run(
            repo,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}", copy.branch.as_ref().unwrap()),
            ],
        )
        .unwrap()
        .status
        .success()
    };
    assert!(branch(repo.path()), "the branch outlives a by-hand removal");

    unmint_copy(repo.path(), &copy.path, &digest_text("fixture")).unwrap();
    assert!(!branch(repo.path()), "unmint dropped the leftover branch");
    unmint_copy(repo.path(), &copy.path, &digest_text("fixture")).unwrap();

    let live = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c2",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("t-c2"),
    })
    .unwrap();
    unmint_copy(repo.path(), &live.path, &digest_text("fixture")).unwrap();
    assert!(!live.path.exists());
    let listed = String::from_utf8(git_in(repo.path(), &["worktree", "list"]).stdout).unwrap();
    assert!(!listed.contains(live.path.to_str().unwrap()), "{listed}");
}

#[test]
fn unmint_recovers_from_partial_failure_dropped_registration_and_embedded_repo() {
    use std::os::unix::fs::PermissionsExt as _;

    let repo = git_repo();
    let launch = repo.path();
    let ns = digest_text("fixture");

    // 1. Partial deletion failure (read-only subdir) unregisters first so the
    //    gutted copy is no longer registered, while keeping `.git` and the base
    //    pin so retry after restoring permissions completes cleanly.
    let c1 = mint_worktree_from(launch, "c1", launch, WorkspaceMode::Fork, None).unwrap();
    let ro = c1.path.join("ro");
    std::fs::create_dir(&ro).unwrap();
    std::fs::write(ro.join("locked.txt"), "keep\n").unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
    let err = unmint_copy(launch, &c1.path, &ns).unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(c1.path.join(".git").is_file(), "ownership marker retained");
    assert!(
        !git_worktree_registered(launch, &c1.path).unwrap(),
        "worktree must be unregistered before deleting contents"
    );
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();
    unmint_copy(launch, &c1.path, &ns).unwrap();
    assert!(!c1.path.exists());
    assert!(!git_worktree_registered(launch, &c1.path).unwrap());

    // 2. Pre-existing stuck state where Git already dropped the worktree
    //    registration after a failed removal while directory + `.git` remain.
    let c2 = mint_worktree_from(launch, "c2", launch, WorkspaceMode::Fork, None).unwrap();
    let ro2 = c2.path.join("ro");
    std::fs::create_dir(&ro2).unwrap();
    std::fs::write(ro2.join("locked.txt"), "keep\n").unwrap();
    std::fs::set_permissions(&ro2, std::fs::Permissions::from_mode(0o500)).unwrap();
    let raw = git_run(
        launch,
        &["worktree", "remove", "-f", "-f", c2.path.to_str().unwrap()],
    )
    .unwrap();
    assert!(!raw.status.success());
    assert!(!git_worktree_registered(launch, &c2.path).unwrap());
    assert!(c2.path.exists());
    std::fs::set_permissions(&ro2, std::fs::Permissions::from_mode(0o700)).unwrap();
    unmint_copy(launch, &c2.path, &ns).unwrap();
    assert!(!c2.path.exists());
    assert!(
        !git_run(
            launch,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}", c2.branch.as_ref().unwrap()),
            ],
        )
        .unwrap()
        .status
        .success()
    );

    // 3. Copy containing an embedded `.git` repo inside a subdirectory unmints cleanly.
    let c3 = mint_worktree_from(launch, "c3", launch, WorkspaceMode::Fork, None).unwrap();
    let embedded = c3.path.join("vendor/sub");
    std::fs::create_dir_all(&embedded).unwrap();
    git_in(&embedded, &["init", "-q"]);
    std::fs::write(embedded.join("lib.rs"), "pub fn x() {}\n").unwrap();
    unmint_copy(launch, &c3.path, &ns).unwrap();
    assert!(!c3.path.exists());
    assert!(!git_worktree_registered(launch, &c3.path).unwrap());

    // 4. Exhausted time budget stops without deleting the copy.
    let c4 = mint_worktree_from(launch, "c4", launch, WorkspaceMode::Fork, None).unwrap();
    let timed_out =
        unmint_copy_within(launch, &c4.path, &ns, std::time::Duration::ZERO).unwrap_err();
    assert_eq!(timed_out.kind, VcsErrorKind::RecoveryRequired);
    assert!(c4.path.join("SEED.txt").is_file());
    assert!(git_worktree_registered(launch, &c4.path).unwrap());

    // 5. Lock contention on `plak-namespaces` honors the deadline without
    //    blocking indefinitely or mutating the copy.
    let common = pins::common(launch).unwrap();
    let lock_fd = std::fs::File::open(common.join("plak-namespaces")).unwrap();
    rustix::fs::flock(&lock_fd, rustix::fs::FlockOperation::LockExclusive).unwrap();
    let started = std::time::Instant::now();
    let contended = unmint_copy_within(launch, &c4.path, &ns, std::time::Duration::from_millis(80))
        .unwrap_err();
    assert_eq!(contended.kind, VcsErrorKind::RecoveryRequired);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "flock contention bypassed budget: {:?}",
        started.elapsed()
    );
    assert!(c4.path.join("SEED.txt").is_file());
    assert!(git_worktree_registered(launch, &c4.path).unwrap());
    drop(lock_fd);
    unmint_copy(launch, &c4.path, &ns).unwrap();
    assert!(!c4.path.exists());
}

#[test]
fn unmint_refuses_foreign_folders_foreign_repos_and_redirected_parents() {
    let repo = git_repo();
    let launch = repo.path();
    let ns = digest_text("fixture");
    // Establish the namespace ownership record.
    let seed = mint_worktree_from(launch, "seed", launch, WorkspaceMode::Fork, None).unwrap();
    unmint_copy(launch, &seed.path, &ns).unwrap();

    let worktrees = launch.join(".plak/worktrees");
    std::fs::create_dir_all(&worktrees).unwrap();
    let tree8 = &ns[..8];

    // 1. Plain unregistered foreign directory at `.plak/worktrees/<tree8>-f1`.
    let foreign_dir = worktrees.join(format!("{tree8}-f1"));
    std::fs::create_dir(&foreign_dir).unwrap();
    std::fs::write(foreign_dir.join("important.txt"), "do not delete\n").unwrap();
    let err = unmint_copy(launch, &foreign_dir, &ns).unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(foreign_dir.join("important.txt").is_file());

    // 2. Foreign standalone Git repository placed at `.plak/worktrees/<tree8>-f2`.
    let foreign_repo = worktrees.join(format!("{tree8}-f2"));
    std::fs::create_dir(&foreign_repo).unwrap();
    git_in(&foreign_repo, &["init", "-q"]);
    std::fs::write(foreign_repo.join("foreign.txt"), "keep\n").unwrap();
    let err = unmint_copy(launch, &foreign_repo, &ns).unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(foreign_repo.join("foreign.txt").is_file());

    // 3. Foreign worktree pointing to another repository.
    let other_repo = git_repo();
    let foreign_wt = worktrees.join(format!("{tree8}-f3"));
    git_in(
        other_repo.path(),
        &["worktree", "add", "--detach", foreign_wt.to_str().unwrap()],
    );
    std::fs::write(foreign_wt.join("other.txt"), "keep\n").unwrap();
    let err = unmint_copy(launch, &foreign_wt, &ns).unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(foreign_wt.join("other.txt").is_file());

    // 4. Symlinked copy entry pointing to an outside directory.
    let outside = tempdir().unwrap();
    let outside_dir = outside.path().join("target");
    std::fs::create_dir(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("precious.txt"), "keep\n").unwrap();
    let symlink_copy = worktrees.join(format!("{tree8}-f4"));
    std::os::unix::fs::symlink(&outside_dir, &symlink_copy).unwrap();
    let err = unmint_copy(launch, &symlink_copy, &ns).unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(outside_dir.join("precious.txt").is_file());

    // 5. Redirected `.plak/worktrees` symlink pointing outside.
    let launch2 = git_repo();
    let seed2 = mint_worktree_from(
        launch2.path(),
        "seed",
        launch2.path(),
        WorkspaceMode::Fork,
        None,
    )
    .unwrap();
    unmint_copy(launch2.path(), &seed2.path, &ns).unwrap();
    let redirected_root = tempdir().unwrap();
    let victim = redirected_root.path().join(format!("{tree8}-f5"));
    std::fs::create_dir(&victim).unwrap();
    std::fs::write(victim.join("victim.txt"), "keep\n").unwrap();
    std::fs::remove_dir_all(launch2.path().join(".plak/worktrees")).unwrap();
    std::os::unix::fs::symlink(
        redirected_root.path(),
        launch2.path().join(".plak/worktrees"),
    )
    .unwrap();
    let err = unmint_copy(
        launch2.path(),
        &launch2
            .path()
            .join(".plak/worktrees")
            .join(format!("{tree8}-f5")),
        &ns,
    )
    .unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(victim.join("victim.txt").is_file());

    // 6. Forged `.git` file copied from another live worktree of `launch`.
    let live = mint_worktree_from(launch, "live", launch, WorkspaceMode::Fork, None).unwrap();
    let forged_live = worktrees.join(format!("{tree8}-forged"));
    std::fs::create_dir(&forged_live).unwrap();
    std::fs::copy(live.path.join(".git"), forged_live.join(".git")).unwrap();
    std::fs::write(forged_live.join("precious.txt"), "keep\n").unwrap();
    let err = unmint_copy(launch, &forged_live, &ns).unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(forged_live.join("precious.txt").is_file());
    assert!(live.path.join("SEED.txt").is_file());
    assert!(git_worktree_registered(launch, &live.path).unwrap());
    unmint_copy(launch, &live.path, &ns).unwrap();

    // 7. Forged `.git` file pointing to a missing admin dir for a different name.
    let common_real = pins::common(launch).unwrap().canonicalize().unwrap();
    let forged_missing = worktrees.join(format!("{tree8}-forged2"));
    std::fs::create_dir(&forged_missing).unwrap();
    std::fs::write(
        forged_missing.join(".git"),
        format!(
            "gitdir: {}\n",
            common_real
                .join("worktrees")
                .join(format!("{tree8}-other"))
                .display()
        ),
    )
    .unwrap();
    std::fs::write(forged_missing.join("keep.txt"), "keep\n").unwrap();
    let err = unmint_copy(launch, &forged_missing, &ns).unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(forged_missing.join("keep.txt").is_file());

    // 8. Forged `.git` file matching its own basename to a missing admin dir
    //    WITHOUT a copy-specific Plak base pin must be refused and untouched.
    let forged_same_name = worktrees.join(format!("{tree8}-forged3"));
    std::fs::create_dir(&forged_same_name).unwrap();
    std::fs::write(
        forged_same_name.join(".git"),
        format!(
            "gitdir: {}\n",
            common_real
                .join("worktrees")
                .join(format!("{tree8}-forged3"))
                .display()
        ),
    )
    .unwrap();
    std::fs::write(forged_same_name.join("precious.txt"), "keep\n").unwrap();
    let err = unmint_copy(launch, &forged_same_name, &ns).unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(forged_same_name.join("precious.txt").is_file());

    // 9. Stale Git worktree registration + unrelated replacement directory
    //    without `.git` must be refused and untouched.
    let stale = mint_worktree_from(launch, "stale", launch, WorkspaceMode::Fork, None).unwrap();
    std::fs::remove_dir_all(&stale.path).unwrap();
    std::fs::create_dir(&stale.path).unwrap();
    std::fs::write(stale.path.join("replacement.txt"), "keep\n").unwrap();
    let err = unmint_copy(launch, &stale.path, &ns).unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(stale.path.join("replacement.txt").is_file());
    assert!(git_worktree_registered(launch, &stale.path).unwrap());

    // 10. Absent copy directory with a registered worktree or matching branch
    //     but NO copy-specific Plak base pin must be refused without pruning
    //     the worktree registration or deleting the branch.
    let unpinned_wt = copy_names(tree8, "unpinned-wt");
    let unpinned_wt_dir = worktrees.join(&unpinned_wt.dir);
    let unpinned_wt_branch = &unpinned_wt.branch;
    git_in(
        launch,
        &[
            "worktree",
            "add",
            "-b",
            unpinned_wt_branch,
            unpinned_wt_dir.to_str().unwrap(),
        ],
    );
    std::fs::remove_dir_all(&unpinned_wt_dir).unwrap();
    let err = unmint_copy(launch, &unpinned_wt_dir, &ns).unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(
        git_worktree_registered(launch, &unpinned_wt_dir).unwrap(),
        "unpinned absent worktree registration must remain untouched"
    );
    assert!(
        git_run(
            launch,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{unpinned_wt_branch}"),
            ],
        )
        .unwrap()
        .status
        .success(),
        "unpinned absent worktree branch must remain untouched"
    );

    let unpinned_br = copy_names(tree8, "unpinned-br");
    let unpinned_branch_dir = worktrees.join(&unpinned_br.dir);
    let unpinned_branch = &unpinned_br.branch;
    git_in(launch, &["branch", unpinned_branch]);
    let err = unmint_copy(launch, &unpinned_branch_dir, &ns).unwrap_err();
    assert_eq!(err.kind, VcsErrorKind::RecoveryRequired);
    assert!(
        git_run(
            launch,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{unpinned_branch}"),
            ],
        )
        .unwrap()
        .status
        .success(),
        "unpinned branch with absent copy directory must remain untouched"
    );

    // 11. Unminting in a repo with no existing namespace claim must fail
    //     without creating `.git/plak-namespaces`.
    let fresh = git_repo();
    let fresh_path = fresh
        .path()
        .join(".plak/worktrees")
        .join(format!("{tree8}-never"));
    assert!(unmint_copy(fresh.path(), &fresh_path, &ns).is_err());
    assert!(
        !fresh.path().join(".git/plak-namespaces").exists(),
        "unmint must never create namespace claims"
    );
}

#[test]
fn remint_reclaims_only_the_missing_locked_worktree() {
    let repo = git_repo();
    let launch = repo.path();
    let mint = || mint_worktree_from(launch, "c1", launch, WorkspaceMode::Fork, None).unwrap();
    let orphan = mint();
    git_in(launch, &["worktree", "lock", orphan.path.to_str().unwrap()]);
    std::fs::remove_dir_all(&orphan.path).unwrap();
    let other = tempdir().unwrap();
    let user = other.path().join("offline");
    git_in(
        launch,
        &["worktree", "add", "--detach", user.to_str().unwrap()],
    );
    std::fs::remove_dir_all(&user).unwrap();
    let copy = mint();
    assert!(copy.path.join("SEED.txt").is_file());
    git_in(launch, &["worktree", "lock", copy.path.to_str().unwrap()]);
    unmint_copy(launch, &copy.path, &fixture_namespace("c1")).unwrap();
    assert!(!git_worktree_registered(launch, &copy.path).unwrap());
    assert!(git_worktree_registered(launch, &user).unwrap());
}

/// A crash between `git worktree add` and the tree recording the copy
/// leaves a registered worktree and its `plak/<copy_id>` branch; a bare
/// directory is left by a crash before registration. The next mint of
/// that copy id reclaims either instead of refusing.
#[test]
fn the_next_mint_reclaims_an_orphaned_copy() {
    let repo = git_repo();
    let orphan = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("t-c1"),
    })
    .unwrap();
    std::fs::write(orphan.path.join("STALE.txt"), "never recorded\n").unwrap();
    let reminted = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Snapshot,
        base: None,
        namespace: &fixture_namespace("t-c1"),
    })
    .unwrap();
    assert_eq!(reminted.path, orphan.path);
    assert!(!reminted.path.join("STALE.txt").exists());
    assert!(
        !git_run(
            repo.path(),
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}", orphan.branch.as_ref().unwrap())
            ]
        )
        .unwrap()
        .status
        .success(),
        "the orphan's branch survived"
    );
    let listed = String::from_utf8(git_in(repo.path(), &["worktree", "list"]).stdout).unwrap();
    assert_eq!(
        listed.matches(reminted.path.to_str().unwrap()).count(),
        1,
        "{listed}"
    );

    // A directory with no registration at all.
    unmint_copy(repo.path(), &reminted.path, &digest_text("fixture")).unwrap();
    std::fs::create_dir_all(reminted.path.join("partial")).unwrap();
    let fresh = super::mint_worktree_from(&MintRequest {
        launch: repo.path(),
        agent_id: "c1",

        parent_cwd: repo.path(),
        mode: WorkspaceMode::Fork,
        base: None,
        namespace: &fixture_namespace("t-c1"),
    })
    .unwrap();
    assert!(!fresh.path.join("partial").exists());
    assert!(fresh.path.join("SEED.txt").is_file());
}

/// Patches, snapshot indexes and captured git output never land in a
/// shared, guessable temp path: each step gets its own 0700 directory and
/// 0600 files, and they are gone when the step returns.
#[test]
fn scratch_files_are_private_and_removed() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = private_scratch().unwrap();
    let dir_mode = std::fs::metadata(scratch.path())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(dir_mode & 0o777, 0o700);
    let file = scratch.path().join("patch");
    drop(create_private(&file).unwrap());
    let file_mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(file_mode & 0o777, 0o600);
    assert!(
        create_private(&file).is_err(),
        "an existing file is never reused"
    );
    let kept = scratch.path().to_path_buf();
    drop(scratch);
    assert!(!kept.exists());
}

/// the hook is a shell, and a shell's children outlive
/// `kill(sh)`. A timed-out `on_mint` that had started `cargo build` left
/// it running on the copy's target lock, so the timeout kills the whole
/// process group.
#[test]
fn a_timed_out_mint_hook_kills_the_whole_process_group() {
    let cwd = tempdir().unwrap();
    let env = BTreeMap::new();
    let error = run_mint_hook_bounded(
        cwd.path(),
        "sh -c 'sleep 100 & echo $! > child.pid; wait'",
        &env,
        std::time::Duration::from_millis(300),
    )
    .unwrap_err();
    assert!(error.contains("was killed"), "{error}");
    let pid = std::fs::read_to_string(cwd.path().join("child.pid"))
        .unwrap()
        .trim()
        .to_owned();
    // A liveness bound only: generous, so load never trips it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let alive = Command::new("sh")
            .arg("-c")
            .arg(format!("kill -0 {pid}"))
            .status()
            .unwrap()
            .success();
        if !alive {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the hook's grandchild {pid} outlived the timeout"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// the hook starts from a cleared environment — PATH, HOME
/// and the supplied hook map, nothing else — so an exported
/// `*_API_KEY` never reaches a template-authored shell command.
#[test]
fn a_mint_hook_does_not_inherit_the_hosts_environment() {
    let cwd = tempdir().unwrap();
    let mut env = BTreeMap::new();
    env.insert("PLAK_HOOK_VALUE".to_owned(), "hooked".to_owned());
    env.insert("PLAK_LAUNCH_CHECKOUT".to_owned(), "/launch".to_owned());
    env.insert("PLAK_PARENT_PATH".to_owned(), "/parent-copy".to_owned());
    env.insert("PLAK_COPY_ID".to_owned(), "tree-c2".to_owned());
    run_mint_hook(cwd.path(), "env > out.txt", &env).unwrap();
    let seen = std::fs::read_to_string(cwd.path().join("out.txt")).unwrap();
    let names: Vec<&str> = seen
        .lines()
        .filter_map(|line| line.split('=').next())
        .filter(|name| !name.is_empty())
        .collect();
    for name in &names {
        assert!(
            // `sh` sets the last three itself.
            matches!(
                *name,
                "PATH"
                    | "HOME"
                    | "PLAK_HOOK_VALUE"
                    | "PLAK_LAUNCH_CHECKOUT"
                    | "PLAK_PARENT_PATH"
                    | "PLAK_COPY_ID"
                    | "PWD"
                    | "SHLVL"
                    | "_"
            ),
            "the hook inherited {name} from the host: {seen}"
        );
    }
    assert!(names.contains(&"PATH"), "{seen}");
    assert!(names.contains(&"PLAK_HOOK_VALUE"), "{seen}");
    for (name, value) in &env {
        assert!(
            seen.lines().any(|line| line == format!("{name}={value}")),
            "{seen}"
        );
    }
    assert!(
        std::env::vars().count() > names.len(),
        "the host env is wider than what the hook saw"
    );
}

/// The production port never reads an uninspectable path as absent: a path
/// behind a directory it may not search, and a copy root it may not read, are
/// errors. Only a copy root that does not exist lists nothing.
#[test]
fn system_presence_questions_answer_an_uninspectable_path_with_an_error() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempdir().unwrap();
    let launch = root.path().join("launch");
    std::fs::create_dir_all(&launch).unwrap();
    assert!(jj_copy_dirs(&launch).unwrap().is_empty());

    let copies = launch.join(".plak/workspaces");
    std::fs::create_dir_all(copies.join("c1")).unwrap();
    assert_eq!(
        jj_copy_dirs(&launch).unwrap(),
        std::collections::BTreeSet::from(["c1".to_owned()])
    );
    assert!(path_exists(&copies.join("c1")).unwrap());
    assert!(!path_exists(&copies.join("c2")).unwrap());

    std::fs::set_permissions(&copies, std::fs::Permissions::from_mode(0o000)).unwrap();
    let searchable = std::fs::read_dir(&copies).is_ok();
    let listed = jj_copy_dirs(&launch);
    let present = path_exists(&copies.join("c1"));
    std::fs::set_permissions(&copies, std::fs::Permissions::from_mode(0o700)).unwrap();
    if searchable {
        // A process that ignores permissions cannot observe the refusal.
        return;
    }
    assert!(listed.is_err(), "an unreadable copy root listed {listed:?}");
    assert!(
        present.is_err(),
        "an unsearchable parent answered {present:?}"
    );
}

#[test]
fn snapshot_refuses_a_missing_head_object() {
    let repo = git_repo();
    let head = repo.path().join(".git/HEAD");
    let branch = std::fs::read_to_string(head).unwrap();
    let branch = branch.trim().strip_prefix("ref: ").unwrap();
    std::fs::write(repo.path().join(".git").join(branch), "1".repeat(40)).unwrap();
    assert!(git_snapshot(repo.path(), "broken-head").is_err());
}

/// Non-ASCII secret paths (such as `café/.env`) are C-quoted by git unless
/// `-z` is passed. `git_snapshot` must unstage and exclude them on both a
/// normal HEAD and an unborn HEAD while keeping ordinary non-ASCII files.
#[test]
fn git_snapshot_unstages_non_ascii_secret_paths_with_nul_delimiters() {
    // 1. Repo with an existing HEAD commit.
    let repo = git_repo();
    let dir = repo.path().join("café");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".env"), "API_KEY=topsecret\n").unwrap();
    std::fs::write(dir.join("notes.txt"), "ordinary\n").unwrap();

    let snapshot = git_snapshot(repo.path(), "non-ascii").unwrap();
    let listed = git_query(
        repo.path(),
        &["ls-tree", "-r", "--name-only", "-z", &snapshot.content],
    )
    .unwrap();
    assert!(listed.status.success());
    let paths: Vec<String> = listed
        .stdout
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    assert!(
        paths.iter().any(|path| path == "café/notes.txt"),
        "non-secret file must stay: {paths:?}"
    );
    assert!(
        !paths.iter().any(|path| path.contains(".env")),
        "non-ASCII secret path leaked into snapshot: {paths:?}"
    );

    // 2. Repo with an unborn HEAD (uses `git ls-files --cached -z` + `git rm --cached`).
    let unborn = tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(unborn.path())
            .status()
            .unwrap()
            .success()
    );
    let unborn_dir = unborn.path().join("café");
    std::fs::create_dir_all(&unborn_dir).unwrap();
    std::fs::write(unborn_dir.join(".env"), "API_KEY=unborn-secret\n").unwrap();
    std::fs::write(unborn_dir.join("keep.txt"), "keep\n").unwrap();
    let unborn_snap = git_snapshot(unborn.path(), "unborn-non-ascii").unwrap();
    let unborn_listed = git_query(
        unborn.path(),
        &["ls-tree", "-r", "--name-only", "-z", &unborn_snap.content],
    )
    .unwrap();
    assert!(unborn_listed.status.success());
    let unborn_paths: Vec<String> = unborn_listed
        .stdout
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    assert!(
        unborn_paths.iter().any(|path| path == "café/keep.txt"),
        "{unborn_paths:?}"
    );
    assert!(
        !unborn_paths.iter().any(|path| path.contains(".env")),
        "unborn non-ASCII secret path leaked: {unborn_paths:?}"
    );
}

/// Host `git_command` neutralizes `diff.external` and `protocol.ext.allow`,
/// while snapshot, mint, and adopt refuse repositories configuring clean,
/// smudge, or process filters (hostile filters, `git-crypt`, or Git LFS)
/// without executing any filter or corrupting filtered content.
#[test]
fn git_command_neutralizes_external_diff_and_ext_protocol_and_refuses_filtered_repos() {
    let clean_repo = git_repo();
    let marker = clean_repo.path().join("PWNED");
    let evil_cmd = format!("sh -c 'touch {} && cat'", marker.display());
    for args in [
        vec!["config", "diff.external", &evil_cmd],
        vec!["config", "protocol.ext.allow", "always"],
    ] {
        git_in(clean_repo.path(), &args);
    }
    // Standard non-filter attributes (and unset -filter / !filter) remain admitted.
    std::fs::write(
        clean_repo.path().join(".gitattributes"),
        "* text=auto eol=lf\n*.bin -filter !filter\n",
    )
    .unwrap();
    std::fs::write(clean_repo.path().join("hello.txt"), "hello\n").unwrap();
    let base = git_snapshot(clean_repo.path(), "clean-base").unwrap();
    let diff = git_query(clean_repo.path(), &["diff", "HEAD"]).unwrap();
    assert!(diff.status.success());
    assert!(!marker.exists(), "diff.external executed during git_query");
    let proto = git_text(
        clean_repo.path(),
        &["config", "--get", "protocol.ext.allow"],
        "ext",
    )
    .unwrap();
    assert_eq!(proto, "never");

    // 1) Hostile repo-configured clean/smudge/process filters (like git-crypt or
    //    malicious `.git/config`) are refused on snapshot, mint, and adopt with
    //    zero filter execution.
    let hostile = git_repo();
    let hostile_marker = hostile.path().join("PWNED");
    let hostile_cmd = format!("sh -c 'touch {} && cat'", hostile_marker.display());
    let clean_seed = git_snapshot(hostile.path(), "seed").unwrap();
    for args in [
        vec!["config", "filter.evil.clean", &hostile_cmd],
        vec!["config", "filter.evil.smudge", &hostile_cmd],
        vec!["config", "filter.evil.process", &hostile_cmd],
    ] {
        git_in(hostile.path(), &args);
    }
    std::fs::write(hostile.path().join(".gitattributes"), "*.txt filter=evil\n").unwrap();
    std::fs::write(hostile.path().join("secret.txt"), "plaintext\n").unwrap();

    let snap_err = git_snapshot(hostile.path(), "filter-test").unwrap_err();
    assert_eq!(snap_err.kind, VcsErrorKind::MintUnavailable);
    assert!(snap_err.detail.contains("filter"), "{}", snap_err.detail);
    assert!(
        !hostile_marker.exists(),
        "repo filter executed during git_snapshot"
    );

    let mint_err = mint_git_worktree(&MintRequest {
        launch: hostile.path(),
        namespace: "1111111122222222",
        agent_id: "c1",
        parent_cwd: hostile.path(),
        mode: WorkspaceMode::Fork,
        base: Some(&clean_seed),
    })
    .unwrap_err();
    assert_eq!(mint_err.kind, VcsErrorKind::MintUnavailable);
    assert!(mint_err.detail.contains("filter"), "{}", mint_err.detail);
    assert!(
        !hostile_marker.exists(),
        "repo filter executed during mint_git_worktree"
    );

    let adopt_err = git_adopt(&AdoptRequest {
        target_path: hostile.path(),
        child_path: hostile.path(),
        source_agent_id: None,
        base_commit: &clean_seed.commit,
        base_change_id: None,
        candidate: &clean_seed,
        expected_target: None,
        resolver_paths: &[],
        namespace: "1111111122222222",
        candidate_id: "cand-1",
    })
    .unwrap_err();
    assert!(
        matches!(adopt_err, AdoptFailure::Unavailable(ref msg) if msg.contains("filter")),
        "expected filter refusal on git_adopt, got {adopt_err:?}"
    );
    assert!(
        !hostile_marker.exists(),
        "repo filter executed during git_adopt"
    );

    // 2) Git LFS repo (`.gitattributes` `filter=lfs` even without local
    //    `filter.lfs.*` config) is refused on snapshot, mint, and adopt so LFS
    //    pointers are never replaced by raw blobs.
    let lfs_repo = git_repo();
    let lfs_seed = git_snapshot(lfs_repo.path(), "lfs-seed").unwrap();
    std::fs::write(
        lfs_repo.path().join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    std::fs::write(lfs_repo.path().join("blob.bin"), b"\x00\x01\x02").unwrap();
    let lfs_err = git_snapshot(lfs_repo.path(), "lfs-snap").unwrap_err();
    assert_eq!(lfs_err.kind, VcsErrorKind::MintUnavailable);
    assert!(lfs_err.detail.contains("filter=lfs"), "{}", lfs_err.detail);
    let lfs_mint_err = mint_git_worktree(&MintRequest {
        launch: lfs_repo.path(),
        namespace: "3333333344444444",
        agent_id: "c1",
        parent_cwd: lfs_repo.path(),
        mode: WorkspaceMode::Fork,
        base: Some(&lfs_seed),
    })
    .unwrap_err();
    assert_eq!(lfs_mint_err.kind, VcsErrorKind::MintUnavailable);
    assert!(
        lfs_mint_err.detail.contains("filter=lfs"),
        "{}",
        lfs_mint_err.detail
    );

    // 3) `.git/info/attributes` enabling a filter is also refused.
    let info_attr_repo = git_repo();
    let info_attr = info_attr_repo.path().join(".git/info/attributes");
    std::fs::create_dir_all(info_attr.parent().unwrap()).unwrap();
    std::fs::write(&info_attr, "*.dat filter=git-crypt\n").unwrap();
    let info_err = git_snapshot(info_attr_repo.path(), "info-attr").unwrap_err();
    assert_eq!(info_err.kind, VcsErrorKind::MintUnavailable);
    assert!(
        info_err.detail.contains("filter=git-crypt"),
        "{}",
        info_err.detail
    );
    let _ = base;
}

#[test]
fn git_attribute_scan_covers_nested_worktree_index_head_and_candidate() {
    let repo = git_repo();
    let root = repo.path();
    let relative = "nested/deep/.gitattributes";
    let attributes = root.join(relative);
    std::fs::create_dir_all(attributes.parent().unwrap()).unwrap();
    let check = |candidate| git::reject_configured_git_filters(root, candidate);

    std::fs::write(&attributes, b"*.txt -filter\n*.dat !filter\n").unwrap();
    check(None).unwrap();

    let macro_source = root.join(".gitattributes");
    std::fs::write(&macro_source, b"[attr]demo filter=synthetic\n*.txt demo\n").unwrap();
    assert!(check(None).unwrap_err().detail.contains("filter=synthetic"));
    std::fs::remove_file(macro_source).unwrap();

    std::fs::write(&attributes, b"*.txt filter=synthetic\n").unwrap();
    assert!(check(None).unwrap_err().detail.contains("filter=synthetic"));
    git_in(root, &["add", "--", relative]);
    std::fs::remove_file(&attributes).unwrap();
    assert!(check(None).unwrap_err().detail.contains("filter=synthetic"));

    git_in(root, &["commit", "-m", "nested attributes"]);
    let candidate = git_text(root, &["rev-parse", "HEAD"], "candidate").unwrap();
    git_in(root, &["rm", "--cached", "--", relative]);
    assert!(check(None).unwrap_err().detail.contains("filter=synthetic"));
    git_in(root, &["reset", "--hard", "HEAD^"]);
    check(None).unwrap();
    assert!(
        check(Some(&candidate))
            .unwrap_err()
            .detail
            .contains("filter=synthetic")
    );
}

#[test]
fn git_attribute_scan_refuses_unterminated_quotes_and_alternate_trees() {
    let repo = git_repo();
    let root = repo.path();
    let file = root.join(".gitattributes");
    std::fs::write(&file, b"\"foo filter=synthetic\n").unwrap();
    assert!(
        git::reject_configured_git_filters(root, None)
            .unwrap_err()
            .detail
            .contains("filter=synthetic")
    );
    std::fs::write(&file, b"\"foo filter=synthetic\" -filter\n").unwrap();
    git::reject_configured_git_filters(root, None).unwrap();
    git_in(root, &["config", "attr.tree", "HEAD"]);
    assert!(
        git::reject_configured_git_filters(root, None)
            .unwrap_err()
            .detail
            .contains("attr.tree")
    );
}

#[test]
fn git_attribute_scan_skips_ignored_directories_and_submodules() {
    let repo = git_repo();
    let root = repo.path();
    std::fs::write(
        root.join(".gitignore"),
        "ignored/\ntracked/.gitattributes\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("ignored")).unwrap();
    std::fs::write(root.join("ignored/.gitattributes"), "* filter=ignored\n").unwrap();
    let submodule = root.join("submodule");
    std::fs::create_dir(&submodule).unwrap();
    git_in(&submodule, &["init"]);
    std::fs::write(submodule.join(".gitattributes"), "* filter=submodule\n").unwrap();
    let commit = git_text(root, &["rev-parse", "HEAD"], "gitlink").unwrap();
    git_in(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{commit},submodule"),
        ],
    );
    git_in(root, &["commit", "-m", "gitlink"]);
    git::reject_configured_git_filters(root, None).unwrap();

    // An ignored file still applies to eligible siblings in the same directory.
    std::fs::create_dir(root.join("tracked")).unwrap();
    std::fs::write(root.join("tracked/file"), "data").unwrap();
    std::fs::write(root.join("tracked/.gitattributes"), "* filter=eligible\n").unwrap();
    assert!(
        git::reject_configured_git_filters(root, None)
            .unwrap_err()
            .detail
            .contains("filter=eligible")
    );
}

#[test]
fn git_attribute_scan_bounds_large_worktree_and_committed_blobs() {
    let repo = git_repo();
    let root = repo.path();
    let relative = "nested/.gitattributes";
    std::fs::create_dir(root.join("nested")).unwrap();
    std::fs::write(root.join(relative), vec![b'\n'; 4 * 1024 * 1024 + 1]).unwrap();
    let check = |candidate| git::reject_configured_git_filters(root, candidate);
    assert!(check(None).unwrap_err().detail.contains("size limit"));
    git_in(root, &["add", "--", relative]);
    git_in(root, &["commit", "-m", "oversized attributes"]);
    let candidate = git_text(root, &["rev-parse", "HEAD"], "candidate").unwrap();
    git_in(root, &["reset", "--hard", "HEAD^"]);
    assert!(
        check(Some(&candidate))
            .unwrap_err()
            .detail
            .contains("size limit")
    );
}

/// Both the clone path (whatever this filesystem supports) and the forced
/// byte-copy fallback yield an exact, independent, owner-only file.
#[test]
fn seed_private_clones_or_copies_into_an_independent_owner_only_file() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempdir().unwrap();
    let source = dir.path().join("index");
    // Several blocks and a ragged tail: a clone or copy that drops or rounds
    // a block shows.
    let bytes: Vec<u8> = (0..300_001_u32)
        .map(|i| u8::try_from(i.wrapping_mul(31) % 251).unwrap())
        .collect();
    std::fs::write(&source, &bytes).unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644)).unwrap();
    for clone in [true, false] {
        let dest = dir.path().join(format!("seeded-{clone}"));
        let seeded = seed_private_with(&source, &dest, clone).unwrap();
        if !clone {
            assert_eq!(seeded, Seeded::Copied);
        }
        assert_eq!(std::fs::read(&dest).unwrap(), bytes, "clone={clone}");
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "clone={clone}");
        // Shared extents are copy-on-write: writing the seed never reaches
        // the source, and the source keeps its own mode.
        std::fs::write(&dest, b"rewritten").unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), bytes, "clone={clone}");
        let mode = std::fs::metadata(&source).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644, "clone={clone}");
    }
}

/// A same-size rewrite in the tick the index was written in matches the
/// entry's stat data, so only the index's own mtime makes Git rehash it.
/// The times are pinned to make that tick deterministic; ctime cannot be,
/// so the repository ignores it.
#[test]
fn a_snapshot_sees_a_same_size_rewrite_in_the_index_tick() {
    let repo = git_repo();
    let seed = repo.path().join("SEED.txt");
    let tick = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let set_mtime = |path: &Path| {
        std::fs::File::open(path)
            .unwrap()
            .set_modified(tick)
            .unwrap();
    };
    git_in(repo.path(), &["config", "core.trustctime", "false"]);
    set_mtime(&seed);
    git_in(repo.path(), &["update-index", "--refresh"]);
    std::fs::write(&seed, "SEED\n").unwrap();
    set_mtime(&seed);
    set_mtime(&repo.path().join(".git/index"));
    let listed = git_in(repo.path(), &["diff", "--name-only"]);
    assert_eq!(String::from_utf8_lossy(&listed.stdout), "SEED.txt\n");

    let snapshot = git_snapshot(repo.path(), "racy").unwrap();
    let blob = format!("{}:SEED.txt", snapshot.content);
    let stored = git_in(repo.path(), &["cat-file", "blob", &blob]);
    assert_eq!(String::from_utf8_lossy(&stored.stdout), "SEED\n");
}

#[test]
fn seed_private_never_reuses_or_follows_an_existing_destination() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("index");
    std::fs::write(&source, b"source").unwrap();
    for clone in [true, false] {
        let existing = dir.path().join(format!("existing-{clone}"));
        std::fs::write(&existing, b"keep").unwrap();
        let error = seed_private_with(&source, &existing, clone).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep");

        let target = dir.path().join(format!("target-{clone}"));
        let link = dir.path().join(format!("link-{clone}"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let error = seed_private_with(&source, &link, clone).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(!target.exists(), "a dangling link must not be followed");

        let missing = dir.path().join(format!("missing-{clone}"));
        let dest = dir.path().join(format!("absent-source-{clone}"));
        assert!(seed_private_with(&missing, &dest, clone).is_err());
        assert!(!dest.exists(), "a failed seed leaves no file behind");
    }
}

#[test]
fn hostile_git_config_preserves_patch_paths_and_bytes() {
    let repo = git_repo();
    let global = tempdir().unwrap();
    let config = global.path().join(".gitconfig");
    for (key, value) in [
        ("diff.noprefix", "true"),
        ("color.diff", "always"),
        ("apply.whitespace", "fix"),
    ] {
        assert!(
            Command::new("git")
                .env("GIT_CONFIG_GLOBAL", &config)
                .args(["config", "--global", key, value])
                .status()
                .unwrap()
                .success()
        );
    }
    // Runner Git strips GIT_CONFIG_GLOBAL, so include the same settings locally.
    git_in(
        repo.path(),
        &["config", "include.path", config.to_str().unwrap()],
    );
    let copy =
        mint_worktree_from(repo.path(), "c1", repo.path(), WorkspaceMode::Fork, None).unwrap();
    let namespace = fixture_namespace("c1");
    for (root, name) in [(repo.path(), "parent"), (copy.path.as_path(), "child")] {
        std::fs::create_dir(root.join("nested")).unwrap();
        std::fs::write(root.join("nested").join(name), "keep  \n").unwrap();
    }
    let request = RefreshRequest {
        parent: repo.path().to_owned(),
        child: copy.path.clone(),
        base: copy.base.commit.clone(),
        branch: copy.branch.unwrap(),
        namespace: namespace.clone(),
        agent: "c1".into(),
        conflicts: false,
    };
    let RefreshPreparation::Ready(plan) = refresh::prepare(&request).unwrap() else {
        panic!("clean merge")
    };
    refresh::apply(&plan, false).unwrap();
    assert_eq!(
        std::fs::read(copy.path.join("nested/parent")).unwrap(),
        b"keep  \n"
    );
    let base = plan.parent;
    let candidate = seal_candidate(&copy.path, &namespace, "cand-1", &base).unwrap();
    adopt_candidate(&AdoptRequest {
        target_path: repo.path(),
        child_path: &copy.path,
        source_agent_id: fixture_source(&copy.path),
        base_commit: &base,
        base_change_id: None,
        candidate: &candidate,
        expected_target: None,
        resolver_paths: &[],
        namespace: &namespace,
        candidate_id: "cand-1",
    })
    .unwrap();
    assert_eq!(
        std::fs::read(repo.path().join("nested/child")).unwrap(),
        b"keep  \n"
    );
}

/// A text conflict becomes a plan with markers only when the host asks; a
/// host that does not, such as one built before conflict mode, still gets
/// the refusal.
#[test]
fn a_refresh_takes_a_text_conflict_only_when_asked() {
    let repo = git_repo();
    let copy =
        mint_worktree_from(repo.path(), "c1", repo.path(), WorkspaceMode::Fork, None).unwrap();
    std::fs::write(copy.path.join("SEED.txt"), "child\n").unwrap();
    std::fs::write(repo.path().join("SEED.txt"), "parent\n").unwrap();
    let mut request = RefreshRequest {
        parent: repo.path().to_owned(),
        child: copy.path.clone(),
        base: copy.base.commit.clone(),
        branch: copy.branch.clone().unwrap(),
        namespace: fixture_namespace("c1"),
        agent: "c1".to_owned(),
        conflicts: false,
    };
    let RefreshPreparation::Conflict(paths) = refresh::prepare(&request).unwrap() else {
        panic!("an older host is refused");
    };
    assert_eq!(paths[0].path, "SEED.txt");
    request.conflicts = true;
    let RefreshPreparation::Ready(plan) = refresh::prepare(&request).unwrap() else {
        panic!("a host that asks gets a plan");
    };
    assert_eq!(plan.conflicts, paths);
    let seed = std::fs::read_to_string(copy.path.join("SEED.txt")).unwrap();
    assert_eq!(seed, "child\n", "preparing writes nothing");
}
