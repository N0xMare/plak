use std::path::Path;

use plakous_host_protocol::topology::WorkspaceMode;

use super::{adopt, jj_ahead_behind, jj_snapshot, validate_jj_copy_base};
use crate::workspace::occupancy_vcs::{
    AdoptFailure, AdoptLanding, AdoptRequest, ConflictPin, MintRequest, MintedCopy, VcsError,
    VcsErrorKind, VcsSnapshot, candidate_ref, copy_base_ref, copy_names, digest_text,
};
use crate::workspace::vcs_fixtures::{jj_available, jj_in, jj_repo};

fn namespace() -> String {
    digest_text("cli-fixture")
}

fn mint(launch: &Path, id: &str, base: Option<&VcsSnapshot>) -> Result<MintedCopy, VcsError> {
    super::mint(&MintRequest {
        launch,
        agent_id: id,
        namespace: &namespace(),
        parent_cwd: launch,
        mode: WorkspaceMode::Fork,
        base,
    })
}

fn forget(launch: &Path, id: &str) -> Result<(), VcsError> {
    let namespace = namespace();
    let names = copy_names(&namespace[..8], id);
    super::forget(
        launch,
        &launch.join(".plak/workspaces").join(names.dir),
        &namespace,
    )
}

fn adopt_into(
    target: &Path,
    child: &Path,
    base: &str,
    candidate: &VcsSnapshot,
    expected: Option<&str>,
    pin: Option<&ConflictPin>,
) -> Result<AdoptLanding, AdoptFailure> {
    adopt::adopt(&AdoptRequest {
        resolution_refusal: None,
        revert: None,
        accept_conflicts: false,
        conflict_pin: pin,
        resolver_paths: &[],
        resolved_source: None,
        target_path: target,
        child_path: child,
        base_commit: base,
        base_change_id: None,
        candidate,
        expected_target: expected,
        namespace: &namespace(),
        candidate_id: "cand-1",
        source_agent_id: None,
    })
}

fn jj_out(path: &Path, args: &[&str]) -> String {
    let output =
        std::process::Command::new(std::env::var_os("PLAK_TEST_JJ").unwrap_or_else(|| "jj".into()))
            .args(["--no-pager", "--ignore-working-copy"])
            .args(args)
            .env("JJ_CONFIG", "/dev/null")
            .current_dir(path)
            .output()
            .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn git_ref(path: &Path, reference: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", reference])
        .current_dir(path)
        .output()
        .unwrap();
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[test]
fn tree_identity_matches_the_previous_native_framing() {
    // Vectors recorded from the jj-lib backend this replaces: a resolved tree
    // and a three-term conflict with labels.
    assert_eq!(
        super::tree_content(&["b8b54fddedface944c89952b5912dcb02f4c54b8"], &[]),
        "jj-tree-v1:28de027e05752f6420500b700ceeac10569f238506ed0d73f25b7b4f5be51d4e"
    );
    let ids = ["01".repeat(20), "02".repeat(20), "03".repeat(20)];
    let ids = ids.iter().map(String::as_str).collect::<Vec<_>>();
    let labels = ["left", "base", "right"];
    let first = super::tree_content(&ids, &labels);
    assert_eq!(
        first,
        "jj-tree-v1:b97ecdb4836cc06c05cd4317369828a992fdaef4564aac688ec6446642d2506a"
    );
    assert_ne!(
        first,
        super::tree_content(&[ids[2], ids[1], ids[0]], &labels)
    );
    assert_ne!(
        first,
        super::tree_content(&ids, &["other", "base", "right"])
    );
}

#[test]
fn snapshot_content_matches_the_previous_native_backend() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    std::fs::write(root.path().join("A.txt"), "alpha\n").unwrap();
    assert_eq!(
        jj_snapshot(root.path()).unwrap().content,
        "jj-tree-v1:28de027e05752f6420500b700ceeac10569f238506ed0d73f25b7b4f5be51d4e"
    );
}

#[test]
fn quoting_keeps_paths_and_identities_out_of_revset_syntax() {
    assert_eq!(
        super::file(r#"a "b"\c"#).unwrap(),
        r#"root-file:"a \"b\"\\c""#
    );
    assert!(super::file("a\nb").is_err());
    assert!(super::exact("abc|root()").is_err());
    assert!(super::exact(&"0".repeat(40)).is_ok());
    assert!(super::change("zzzz").is_err());
}

#[test]
fn counts_exclude_empty_commits_and_the_copied_mint_tree() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    let clean = mint(root.path(), "clean-count", None).unwrap();
    assert_eq!(
        jj_ahead_behind(&clean.path, root.path(), Some(&clean.base.commit)),
        Some((0, 0))
    );
    std::fs::write(root.path().join("dirty.txt"), "at mint").unwrap();
    let child = mint(root.path(), "dirty-count", None).unwrap();
    assert_eq!(
        jj_ahead_behind(&child.path, root.path(), Some(&child.base.commit)),
        Some((0, 0))
    );
    std::fs::write(root.path().join("dirty.txt"), "after mint").unwrap();
    jj_snapshot(root.path()).unwrap();
    assert_eq!(
        jj_ahead_behind(&child.path, root.path(), Some(&child.base.commit)),
        Some((0, 1))
    );
    for n in 1..=2 {
        std::fs::write(child.path.join(format!("child-{n}.txt")), "child").unwrap();
        jj_in(&child.path, &["commit", "-m", "child work"]);
        assert_eq!(
            jj_ahead_behind(&child.path, root.path(), Some(&child.base.commit)),
            Some((n, 1))
        );
    }
}

#[test]
fn copy_requires_a_matching_base_pin() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    let child = mint(root.path(), "base-validation", None).unwrap();
    assert!(validate_jj_copy_base(&child.path, &child.base.commit).is_ok());
    std::fs::write(child.path.join("work.txt"), "work").unwrap();
    let head = jj_snapshot(&child.path).unwrap();
    assert!(
        validate_jj_copy_base(&child.path, &head.commit)
            .unwrap_err()
            .detail
            .contains("jj copy base provenance is missing or differs")
    );
    super::pin_references(
        &child.path,
        &namespace(),
        &[(copy_base_ref(&namespace(), "base-validation"), None)],
        false,
    )
    .unwrap();
    assert_eq!(
        validate_jj_copy_base(&child.path, &child.base.commit)
            .unwrap_err()
            .kind,
        VcsErrorKind::RecoveryRequired
    );
}

#[test]
fn mint_base_is_a_sibling_and_forget_abandons_it_and_its_pin() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    let stale = jj_snapshot(root.path()).unwrap();
    super::pin_references(
        root.path(),
        &namespace(),
        &[(copy_base_ref(&namespace(), "sibling"), Some(&stale.commit))],
        false,
    )
    .unwrap();
    std::fs::write(root.path().join("parent.txt"), "uncommitted parent work").unwrap();
    let child = mint(root.path(), "sibling", None).unwrap();
    let parent = jj_out(
        root.path(),
        &[
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "commit_id ++ \" \" ++ parents.map(|c| c.commit_id()).join(\",\")",
        ],
    );
    let base = jj_out(
        root.path(),
        &[
            "log",
            "--no-graph",
            "-r",
            &child.base.commit,
            "-T",
            "commit_id ++ \" \" ++ parents.map(|c| c.commit_id()).join(\",\") ++ \" \" ++ description.first_line()",
        ],
    );
    assert_ne!(base.split(' ').next(), parent.split(' ').next());
    assert_eq!(base.split(' ').nth(1), parent.split(' ').nth(1));
    assert!(base.contains(" plak base "), "{base}");
    assert_eq!(
        std::fs::read_to_string(child.path.join("parent.txt")).unwrap(),
        "uncommitted parent work"
    );
    let reference = copy_base_ref(&namespace(), "sibling");
    assert_eq!(
        git_ref(root.path(), &reference),
        Some(child.base.commit.clone())
    );
    forget(root.path(), "sibling").unwrap();
    assert!(!child.path.exists());
    assert_eq!(git_ref(root.path(), &reference), None);
    assert_eq!(
        jj_out(
            root.path(),
            &[
                "log",
                "--no-graph",
                "-r",
                &format!("{} & ::visible_heads()", child.base.commit),
                "-T",
                "commit_id"
            ],
        ),
        ""
    );
    assert!(!jj_out(root.path(), &["workspace", "list"]).contains("plak-"));
}

#[test]
fn running_forks_survive_owner_edits_and_commands() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let first = mint(repo.path(), "first", None).unwrap();
    let second = mint(repo.path(), "second", None).unwrap();
    std::fs::write(first.path.join("SEED.txt"), "first work").unwrap();
    std::fs::write(second.path.join("new.txt"), "second work").unwrap();
    std::fs::write(repo.path().join("SEED.txt"), "parent work").unwrap();
    jj_snapshot(repo.path()).unwrap();
    for args in [
        vec!["describe", "-m", "owner"],
        vec!["commit", "-m", "owner"],
        vec!["new"],
    ] {
        jj_in(repo.path(), &args);
        for child in [&first, &second] {
            assert_ne!(
                jj_snapshot(&child.path).unwrap().content,
                child.base.content
            );
            assert_eq!(
                super::resolve(repo.path(), &child.base.commit).as_deref(),
                Some(child.base.commit.as_str())
            );
        }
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
fn adoption_preserves_the_child_and_supports_followup() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let child = mint(repo.path(), "followup", None).unwrap();
    std::fs::write(child.path.join("first.txt"), "first\n").unwrap();
    let first = jj_snapshot(&child.path).unwrap();
    let landing = adopt_into(
        repo.path(),
        &child.path,
        &child.base.commit,
        &first,
        None,
        None,
    )
    .unwrap();
    assert!(landing.child_base.is_none());
    assert_eq!(landing.receipt_files(), (vec!["A first.txt".into()], false));
    assert_eq!(
        std::fs::read_to_string(repo.path().join("first.txt")).unwrap(),
        "first\n"
    );
    assert_eq!(jj_snapshot(&child.path).unwrap().content, first.content);
    std::fs::write(child.path.join("second.txt"), "second\n").unwrap();
    let second = jj_snapshot(&child.path).unwrap();
    adopt_into(repo.path(), &child.path, &first.commit, &second, None, None).unwrap();
    assert_eq!(
        std::fs::read_to_string(repo.path().join("second.txt")).unwrap(),
        "second\n"
    );
    // Scratch merge commits never outlive the adoption.
    assert_eq!(
        jj_out(
            repo.path(),
            &[
                "log",
                "--no-graph",
                "-r",
                "description(substring:'plak adopt')",
                "-T",
                "commit_id"
            ],
        ),
        ""
    );
    jj_in(repo.path(), &["status"]);
    jj_in(&child.path, &["status"]);
}

#[test]
fn parent_rewrite_requires_recovery_and_preserves_files() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let child = mint(repo.path(), "preserve", None).unwrap();
    std::fs::write(child.path.join("SEED.txt"), "private child edit\n").unwrap();
    std::fs::write(child.path.join("untracked.txt"), "untracked child work\n").unwrap();
    jj_in(repo.path(), &["abandon", "-r", &child.base.commit]);
    let result = jj_snapshot(&child.path);
    assert_eq!(
        std::fs::read_to_string(child.path.join("SEED.txt")).unwrap(),
        "private child edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(child.path.join("untracked.txt")).unwrap(),
        "untracked child work\n"
    );
    // JJ may adopt a rewrite that needs no file change; anything else is
    // refused for recovery.
    match result {
        Err(error) => assert_eq!(error.kind, VcsErrorKind::RecoveryRequired),
        Ok(saved) => assert_eq!(jj_snapshot(&child.path).unwrap().content, saved.content),
    }
}

#[test]
fn secrets_are_never_auto_tracked_and_tracked_ones_are_refused_unstored() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let before = jj_snapshot(repo.path()).unwrap();
    for name in [
        ".env",
        ".ENV.production",
        "credentials.json",
        "id_ed25519",
        "private.pfx",
        ".plak/state.json",
    ] {
        let path = repo.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "fixture only").unwrap();
    }
    assert_eq!(jj_snapshot(repo.path()).unwrap().content, before.content);
    std::fs::write(repo.path().join(".env.example"), "example").unwrap();
    let example = jj_snapshot(repo.path()).unwrap();
    assert_ne!(example.content, before.content);

    // A secret the owner tracked by hand is never re-recorded with new bytes.
    jj_in(
        repo.path(),
        &[
            "--config",
            "snapshot.auto-track='all()'",
            "file",
            "track",
            "root-file:\".env\"",
        ],
    );
    let tracked = jj_out(
        repo.path(),
        &["log", "--no-graph", "-r", "@", "-T", "commit_id"],
    );
    std::fs::write(repo.path().join(".env"), "refused fixture\n").unwrap();
    let error = jj_snapshot(repo.path()).unwrap_err();
    assert!(
        error.detail.contains("tracked secret path"),
        "{}",
        error.detail
    );
    assert_eq!(
        jj_out(
            repo.path(),
            &["log", "--no-graph", "-r", "@", "-T", "commit_id"]
        ),
        tracked
    );
}

#[test]
fn candidate_ref_stays_exact_after_rewrite_and_workspace_removal() {
    if !jj_available() {
        return;
    }
    let repo = jj_repo();
    let child = mint(repo.path(), "pinned", None).unwrap();
    std::fs::write(child.path.join("candidate.txt"), "candidate").unwrap();
    let candidate = super::seal(
        &child.path,
        &digest_text("fixture"),
        "failed-pinned",
        &child.base.commit,
    )
    .unwrap();
    std::fs::write(child.path.join("candidate.txt"), "later work").unwrap();
    let error = super::seal(
        &child.path,
        &digest_text("fixture"),
        "failed-pinned",
        &child.base.commit,
    )
    .unwrap_err();
    let reference = candidate_ref(&digest_text("fixture"), "failed-pinned");
    assert!(error.detail.contains(&reference), "{}", error.detail);
    forget(repo.path(), "pinned").unwrap();
    assert_eq!(git_ref(repo.path(), &reference), Some(candidate.commit));
}

#[test]
fn adopting_the_same_tree_changes_nothing() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    let copy = mint(root.path(), "no-op", None).unwrap();
    let sealed = jj_snapshot(&copy.path).unwrap();
    let landing = adopt_into(
        root.path(),
        &copy.path,
        &copy.base.commit,
        &sealed,
        None,
        None,
    )
    .unwrap();
    assert_eq!(landing.files_changed, 0);
    assert_eq!(landing.target_before, landing.target_after);
}

#[test]
fn target_mismatch_refuses_without_landing() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    let copy = mint(root.path(), "mismatch", None).unwrap();
    std::fs::write(copy.path.join("source"), "child only").unwrap();
    let sealed = jj_snapshot(&copy.path).unwrap();
    let target = jj_snapshot(root.path()).unwrap();
    std::fs::write(root.path().join("target"), "local edit").unwrap();
    let result = adopt_into(
        root.path(),
        &copy.path,
        &copy.base.commit,
        &sealed,
        Some(&target.token()),
        None,
    );
    assert!(
        matches!(result, Err(AdoptFailure::TargetChanged(current)) if current != target.token())
    );
    assert_eq!(
        std::fs::read(root.path().join("target")).unwrap(),
        b"local edit"
    );
    assert!(!root.path().join("source").exists());
}

#[test]
fn adoption_receipt_distinguishes_mode_and_type_changes() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    std::fs::write(root.path().join("mode"), "content").unwrap();
    let copy = mint(root.path(), "type-change", None).unwrap();
    std::fs::set_permissions(
        copy.path.join("mode"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::remove_file(copy.path.join("SEED.txt")).unwrap();
    symlink("mode", copy.path.join("SEED.txt")).unwrap();
    let sealed = jj_snapshot(&copy.path).unwrap();
    let landing = adopt_into(
        root.path(),
        &copy.path,
        &copy.base.commit,
        &sealed,
        None,
        None,
    )
    .unwrap();
    assert_eq!(landing.files_changed, 2);
    assert_eq!(
        landing.receipt_files(),
        (vec!["T SEED.txt".into(), "M mode".into()], false)
    );
    assert_eq!(
        std::fs::read_link(root.path().join("SEED.txt")).unwrap(),
        Path::new("mode")
    );
}

#[test]
fn adoption_refuses_to_overwrite_an_untracked_target_entry() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    let copy = mint(root.path(), "collide", None).unwrap();
    std::fs::write(copy.path.join(".env.example"), "child").unwrap();
    let sealed = jj_snapshot(&copy.path).unwrap();
    // Ignored by the target, so its snapshot never records it.
    std::fs::write(root.path().join(".gitignore"), ".env.example\n").unwrap();
    std::fs::write(root.path().join(".env.example"), "untracked target").unwrap();
    let result = adopt_into(
        root.path(),
        &copy.path,
        &copy.base.commit,
        &sealed,
        None,
        None,
    );
    assert!(
        matches!(result, Err(AdoptFailure::RecoveryRequired(_))),
        "{result:?}"
    );
    assert_eq!(
        std::fs::read(root.path().join(".env.example")).unwrap(),
        b"untracked target"
    );
}

#[test]
fn a_textual_conflict_is_pinned_without_touching_the_target() {
    if !jj_available() {
        return;
    }
    let root = jj_repo();
    let copy = mint(root.path(), "conflict", None).unwrap();
    std::fs::write(copy.path.join("SEED.txt"), "child\n").unwrap();
    let sealed = jj_snapshot(&copy.path).unwrap();
    std::fs::write(root.path().join("SEED.txt"), "parent\n").unwrap();
    let target = jj_snapshot(root.path()).unwrap();
    let pin = ConflictPin {
        id: "cand-1-conflict-1".into(),
        label: "plak conflict cand-1".into(),
    };
    let Err(AdoptFailure::Conflict { paths, candidate }) = adopt_into(
        root.path(),
        &copy.path,
        &copy.base.commit,
        &sealed,
        None,
        Some(&pin),
    ) else {
        panic!("expected a conflict");
    };
    assert_eq!(paths[0].path, "SEED.txt");
    let candidate = candidate.unwrap();
    assert_eq!(jj_snapshot(root.path()).unwrap(), target);
    assert_eq!(
        std::fs::read(root.path().join("SEED.txt")).unwrap(),
        b"parent\n"
    );
    assert_eq!(
        git_ref(root.path(), &candidate_ref(&namespace(), &pin.id)),
        Some(candidate.snapshot.commit.clone())
    );
    assert_eq!(
        jj_out(
            root.path(),
            &[
                "log",
                "--no-graph",
                "-r",
                &candidate.snapshot.commit,
                "-T",
                "parents.map(|c| c.commit_id()).join(\",\") ++ \" \" ++ conflict ++ \" \" ++ description.first_line()",
            ],
        ),
        format!("{} true {}", candidate.base.commit, pin.label)
    );
    // The pinned commits are hidden; only working copies remain heads.
    assert_eq!(
        jj_out(
            root.path(),
            &[
                "log",
                "--no-graph",
                "-r",
                "visible_heads() ~ working_copies()",
                "-T",
                "commit_id"
            ],
        ),
        ""
    );
    // A resolver can still start from the hidden pinned conflict.
    let resolver = mint(root.path(), "resolver", Some(&candidate.snapshot)).unwrap();
    assert!(
        std::fs::read_to_string(resolver.path.join("SEED.txt"))
            .unwrap()
            .contains("<<<<<<<")
    );
}
