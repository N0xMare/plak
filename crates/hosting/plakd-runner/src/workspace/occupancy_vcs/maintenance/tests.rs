fn target_fixture() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(repo.path().join(".gitignore"), "target/\n").unwrap();
    std::fs::create_dir(repo.path().join("target")).unwrap();
    std::fs::write(repo.path().join("target/cache"), "disposable").unwrap();
    repo
}

#[test]
fn target_trim_retains_tracked_case_aliases_and_nested_repositories() {
    let repo = target_fixture();
    assert!(
        std::process::Command::new("git")
            .args(["config", "core.ignorecase", "true"])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success()
    );
    std::fs::rename(repo.path().join("target"), repo.path().join("Target")).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["add", "-f", "Target/cache"])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(!super::trim_disposable_target(repo.path()).unwrap());
    assert!(repo.path().join("Target/cache").exists());
    for worktree_marker in [false, true] {
        let repo = target_fixture();
        let nested = repo.path().join("target/nested");
        std::fs::create_dir(&nested).unwrap();
        if worktree_marker {
            std::fs::write(nested.join(".git"), "gitdir: synthetic-worktree").unwrap();
        } else {
            assert!(
                std::process::Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(&nested)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        assert!(!super::trim_disposable_target(repo.path()).unwrap());
        assert!(nested.join(".git").exists());
    }
}

#[test]
fn target_trim_removes_only_ignored_untracked_real_directory() {
    let repo = target_fixture();
    assert!(super::trim_disposable_target(repo.path()).unwrap());
    assert!(!repo.path().join("target").exists());
    for tracked in [false, true] {
        let repo = target_fixture();
        if tracked {
            assert!(
                std::process::Command::new("git")
                    .args(["add", "-f", "target/cache"])
                    .current_dir(repo.path())
                    .status()
                    .unwrap()
                    .success()
            );
        } else {
            std::fs::write(repo.path().join(".gitignore"), "").unwrap();
        }
        assert!(!super::trim_disposable_target(repo.path()).unwrap());
        assert!(repo.path().join("target/cache").exists());
    }
}

#[test]
fn target_trim_never_follows_a_symlink_or_removes_secret_content() {
    let repo = target_fixture();
    std::fs::write(repo.path().join("target/.env"), "synthetic").unwrap();
    assert!(!super::trim_disposable_target(repo.path()).unwrap());
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("sentinel"), "retained").unwrap();
    std::fs::remove_dir_all(repo.path().join("target")).unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.path().join("target")).unwrap();
    assert!(!super::trim_disposable_target(repo.path()).unwrap());
    assert!(outside.path().join("sentinel").exists());
}

#[test]
fn check_reclaimable_refuses_embedded_repo_and_symlink_in_target() {
    let repo = target_fixture();
    git_commit(repo.path(), ".gitignore");
    let nested = repo.path().join("target/nested");
    std::fs::create_dir(&nested).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&nested)
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(nested.join(".env"), "SECRET=1\n").unwrap();
    let error = super::check_reclaimable(repo.path(), None).unwrap_err();
    assert_eq!(
        error.reclamation_refusal,
        Some(super::ReclamationRefusal::StaticCoverage)
    );

    let linked = target_fixture();
    git_commit(linked.path(), ".gitignore");
    let outside = tempfile::tempdir().unwrap();
    std::fs::remove_dir_all(linked.path().join("target")).unwrap();
    std::os::unix::fs::symlink(outside.path(), linked.path().join("target")).unwrap();
    let error = super::check_reclaimable(linked.path(), None).unwrap_err();
    assert_eq!(
        error.reclamation_refusal,
        Some(super::ReclamationRefusal::StaticCoverage)
    );

    // Embedded `.jj` inside `target/` must also be refused by both checks.
    let nested_jj = target_fixture();
    git_commit(nested_jj.path(), ".gitignore");
    let jj_dir = nested_jj.path().join("target/nested/.jj");
    std::fs::create_dir_all(&jj_dir).unwrap();
    std::fs::write(jj_dir.join("repo"), "synthetic").unwrap();
    let error = super::check_reclaimable(nested_jj.path(), None).unwrap_err();
    assert_eq!(
        error.reclamation_refusal,
        Some(super::ReclamationRefusal::StaticCoverage)
    );
    assert!(!super::trim_disposable_target(nested_jj.path()).unwrap());
    assert!(jj_dir.join("repo").is_file());

    // Bare Git repository inside `target/` must also be refused by both checks.
    let bare = target_fixture();
    git_commit(bare.path(), ".gitignore");
    let bare_dir = bare.path().join("target/bare.git");
    std::fs::create_dir(&bare_dir).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "--bare", "-q"])
            .current_dir(&bare_dir)
            .status()
            .unwrap()
            .success()
    );
    let error = super::check_reclaimable(bare.path(), None).unwrap_err();
    assert_eq!(
        error.reclamation_refusal,
        Some(super::ReclamationRefusal::StaticCoverage)
    );
    assert!(!super::trim_disposable_target(bare.path()).unwrap());
    assert!(bare_dir.join("HEAD").is_file());

    // A tracked `Target` symlink (uppercase T) must not trigger a false positive
    // on case-insensitive filesystems such as macOS APFS.
    let case_repo = tempfile::tempdir().unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(case_repo.path())
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(case_repo.path().join(".gitignore"), "target/\n").unwrap();
    std::fs::write(case_repo.path().join("README.md"), "hello\n").unwrap();
    std::os::unix::fs::symlink("README.md", case_repo.path().join("Target")).unwrap();
    git_commit(case_repo.path(), ".");
    super::check_reclaimable(case_repo.path(), None).unwrap();
}

fn git_commit(repo: &std::path::Path, file: &str) {
    for args in [
        &["add", file][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            "init",
        ][..],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .status()
                .unwrap()
                .success()
        );
    }
}
