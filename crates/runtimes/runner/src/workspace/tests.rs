use super::*;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

#[test]
fn current_workspace_payloads_are_pinned() {
    assert_eq!(crate::protocol::PROTOCOL_VERSION, 10);
    let mut samples = vec![
        serde_json::to_value(WorkspaceOptions {
            roots: Some(vec!["/workspace".into()]),
            default_workspace: Some("/workspace".into()),
            copies: true,
        })
        .unwrap(),
        serde_json::to_value(WorkspaceOptions {
            roots: None,
            default_workspace: Some("/startup".into()),
            copies: false,
        })
        .unwrap(),
        serde_json::to_value(ValidationRequest {
            path: "/workspace".into(),
            require_canonical: true,
        })
        .unwrap(),
        serde_json::to_value(Ok::<_, WorkspaceRefusal>("/workspace")).unwrap(),
    ];
    for head in [
        RepositoryHead::Branch {
            name: "topic".into(),
        },
        RepositoryHead::Detached,
        RepositoryHead::Unborn { name: "new".into() },
        RepositoryHead::Unavailable,
    ] {
        let commit = matches!(
            head,
            RepositoryHead::Branch { .. } | RepositoryHead::Detached
        )
        .then(|| COMMIT.into());
        samples.push(
            serde_json::to_value(WorkspaceDiscovery {
                workspaces: vec![DiscoveredWorkspace {
                    path: "/workspace/repo".into(),
                    repo: Some(RepositoryMetadata {
                        name: "repo".into(),
                        head,
                        commit,
                    }),
                }],
                truncated: false,
            })
            .unwrap(),
        );
    }
    for refusal in [
        WorkspaceRefusal::InvalidPath,
        WorkspaceRefusal::NotCanonical {
            canonical: "/workspace".into(),
        },
        WorkspaceRefusal::NotFound,
        WorkspaceRefusal::NotDirectory,
        WorkspaceRefusal::OutsideRoots,
        WorkspaceRefusal::ProductHome,
        WorkspaceRefusal::PermissionDenied,
    ] {
        samples.push(serde_json::to_value(Err::<String, _>(refusal)).unwrap());
    }
    let pinned = include_str!("pinned/v10.jsonl")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        samples, pinned,
        "workspace payload changes require a runner protocol bump, never editing an existing version pin"
    );
}

fn directory(parent: &Path, name: &str) -> PathBuf {
    let path = parent.join(name);
    std::fs::create_dir_all(&path).unwrap();
    path.canonicalize().unwrap()
}

fn checkout(parent: &Path, name: &str, head: &str) -> PathBuf {
    let path = directory(parent, name);
    let git = directory(&path, ".git");
    std::fs::write(git.join("HEAD"), head).unwrap();
    path
}

#[test]
fn inadmissible_recents_never_add_discovery_parents() {
    let root = tempfile::tempdir().unwrap();
    let missing_parent = directory(root.path(), "missing-parent");
    checkout(&missing_parent, "unrelated", COMMIT);
    let containing = directory(root.path(), "containing");
    let home = directory(&containing, "home");
    checkout(root.path(), "outside", COMMIT);
    let admitted_parent = directory(root.path(), "admitted-parent");
    let admitted = checkout(&admitted_parent, "recent", COMMIT);
    let sibling = checkout(&admitted_parent, "sibling", COMMIT);
    let catalog = WorkspaceCatalog::local(
        None,
        &[missing_parent.join("missing"), containing, admitted.clone()],
        &home,
    )
    .unwrap();
    assert_eq!(catalog.bases, [admitted_parent]);
    let found = catalog
        .discover()
        .workspaces
        .into_iter()
        .map(|row| row.path)
        .collect::<Vec<_>>();
    assert_eq!(
        found,
        [admitted.to_str().unwrap(), sibling.to_str().unwrap()]
    );
}

#[test]
fn explicit_local_defaults_preserve_typed_home_and_alias_refusals() {
    let root = tempfile::tempdir().unwrap();
    let home = directory(root.path(), "home");
    assert!(matches!(
        WorkspaceCatalog::local(Some(&home), &[], &home),
        Err(WorkspaceRefusal::ProductHome)
    ));
    let workspace = directory(root.path(), "workspace");
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&workspace, &alias).unwrap();
    assert!(
        matches!(WorkspaceCatalog::local(Some(&alias), &[], &home), Err(WorkspaceRefusal::NotCanonical { canonical }) if canonical == workspace.to_str().unwrap())
    );
}

#[test]
fn discovery_reports_closed_head_states_and_does_not_descend_into_checkouts() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let root = directory(home.path(), "root");
    let branch = checkout(&root, "branch", "ref: refs/heads/topic\n");
    directory(&branch.join(".git"), "refs/heads");
    std::fs::write(branch.join(".git/refs/heads/topic"), COMMIT).unwrap();
    checkout(&root, "detached", COMMIT);
    checkout(&root, "unborn", "ref: refs/heads/new\n");
    checkout(&root, "unavailable", "invalid");
    checkout(&branch, "nested", COMMIT);
    let catalog = WorkspaceCatalog::machine(vec![root], &protected, true).unwrap();
    let discovery = catalog.discover();
    assert_eq!(discovery.workspaces.len(), 4);
    let metadata = discovery
        .workspaces
        .iter()
        .map(|workspace| workspace.repo.as_ref().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        metadata[0].head,
        RepositoryHead::Branch {
            name: "topic".into()
        }
    );
    assert_eq!(metadata[0].commit.as_deref(), Some(COMMIT));
    assert_eq!(metadata[1].head, RepositoryHead::Detached);
    assert_eq!(metadata[2].head, RepositoryHead::Unavailable);
    assert_eq!(
        metadata[3].head,
        RepositoryHead::Unborn { name: "new".into() }
    );
    assert!(metadata[2].commit.is_none() && metadata[3].commit.is_none());
}

#[test]
fn discovery_gitdir_and_commondir_cannot_escape_roots() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let root = directory(home.path(), "root");
    let outside = directory(home.path(), "outside");
    std::fs::write(outside.join("HEAD"), COMMIT).unwrap();
    let worktree = directory(&root, "worktree");
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", outside.display()),
    )
    .unwrap();
    let catalog = WorkspaceCatalog::machine(vec![root.clone()], &protected, false).unwrap();
    let discovery = catalog.discover();
    assert_eq!(
        discovery.workspaces[0].repo.as_ref().unwrap().head,
        RepositoryHead::Unavailable
    );
    let git = directory(&root, "metadata");
    std::fs::write(git.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
    std::fs::write(
        git.join("commondir"),
        outside.as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", git.display()),
    )
    .unwrap();
    let catalog = WorkspaceCatalog::machine(vec![root], &protected, false).unwrap();
    assert_eq!(
        catalog.discover().workspaces[0].repo.as_ref().unwrap().head,
        RepositoryHead::Unavailable
    );
}

#[cfg(unix)]
#[test]
fn discovery_never_waits_for_a_writer_of_special_git_metadata() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let root = directory(home.path(), "root");
    let repository = checkout(&root, "fifo", "unused");
    let head = repository.join(".git/HEAD");
    std::fs::remove_file(&head).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&head)
            .status()
            .unwrap()
            .success()
    );
    let catalog = WorkspaceCatalog::machine(vec![root], &protected, false).unwrap();
    let discovery = catalog.discover();
    assert_eq!(
        discovery.workspaces[0].repo.as_ref().unwrap().head,
        RepositoryHead::Unavailable
    );
}

#[test]
fn validation_checks_containment_before_missing_symlink_target() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let root = directory(home.path(), "root");
    let catalog = WorkspaceCatalog::machine(vec![root.clone()], &protected, false).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(home.path().join("missing"), root.join("escape")).unwrap();
        assert_eq!(
            catalog.validate(root.join("escape").to_str().unwrap(), true),
            Err(WorkspaceRefusal::OutsideRoots)
        );
        std::os::unix::fs::symlink(&root, root.join("alias")).unwrap();
        assert_eq!(
            catalog.validate(root.join("alias").to_str().unwrap(), true),
            Err(WorkspaceRefusal::NotCanonical {
                canonical: root.to_str().unwrap().into()
            })
        );
        assert_eq!(
            catalog.validate(root.join("alias").to_str().unwrap(), false),
            Ok(root.to_str().unwrap().into())
        );
    }
    assert_eq!(
        catalog.validate(root.join("missing").to_str().unwrap(), true),
        Err(WorkspaceRefusal::NotFound)
    );
    assert_eq!(
        catalog.validate("relative", true),
        Err(WorkspaceRefusal::InvalidPath)
    );
    assert_eq!(
        catalog.validate(root.join("../root").to_str().unwrap(), true),
        Err(WorkspaceRefusal::InvalidPath)
    );
    assert!(WorkspaceCatalog::machine(vec![home.path().to_owned()], &protected, false).is_err());
}

#[test]
fn discovery_bounds_depth_count_and_cache_without_changing_admission() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let root = directory(home.path(), "root");
    for number in 0..205 {
        checkout(&root, &format!("repo-{number:03}"), COMMIT);
    }
    checkout(&root, "one/two/three", COMMIT);
    let catalog = WorkspaceCatalog::machine(vec![root.clone()], &protected, false).unwrap();
    let snapshot = catalog.discover();
    assert!(snapshot.truncated);
    assert_eq!(snapshot.workspaces.len(), 200);
    assert!(
        snapshot
            .workspaces
            .windows(2)
            .all(|pair| pair[0].path < pair[1].path)
    );
    assert!(
        !snapshot
            .workspaces
            .iter()
            .any(|workspace| workspace.path.ends_with("three"))
    );
    checkout(&root, "aaa", COMMIT);
    assert_eq!(catalog.discover(), snapshot);
    assert!(
        catalog
            .validate(root.join("aaa").to_str().unwrap(), true)
            .is_ok()
    );
    let local =
        WorkspaceCatalog::local(Some(&root), &[protected.join("recent")], &protected).unwrap();
    assert_eq!(local.options().roots, None);
    assert_eq!(
        local.validate(protected.to_str().unwrap(), true),
        Err(WorkspaceRefusal::ProductHome)
    );
    assert!(local.validate(home.path().to_str().unwrap(), true).is_err());
}

#[test]
fn roots_and_default_are_daemon_facts_and_gitfiles_inside_roots_work() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let root = directory(home.path(), "root");
    let git = directory(&root, "metadata");
    std::fs::write(git.join("HEAD"), COMMIT).unwrap();
    let worktree = directory(&root, "worktree");
    std::fs::write(worktree.join(".git"), "gitdir: ../metadata\n").unwrap();
    let catalog = WorkspaceCatalog::machine(vec![root.clone()], &protected, true).unwrap();
    assert_eq!(
        catalog.options(),
        WorkspaceOptions {
            roots: Some(vec![root.to_str().unwrap().into()]),
            default_workspace: Some(root.to_str().unwrap().into()),
            copies: true
        }
    );
    assert_eq!(
        catalog.discover().workspaces[0].repo.as_ref().unwrap().head,
        RepositoryHead::Detached
    );
}

#[test]
fn a_home_started_service_has_no_implicit_workspace_and_keeps_the_home_protected() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let workspace = directory(home.path(), "workspace");
    let catalog = WorkspaceCatalog::local(None, &[], &protected).unwrap();
    assert_eq!(catalog.options().default_workspace, None);
    assert_eq!(catalog.options().roots, None);
    assert_eq!(catalog.discover().workspaces, []);
    assert_eq!(
        catalog.validate(protected.to_str().unwrap(), true),
        Err(WorkspaceRefusal::ProductHome)
    );
    assert_eq!(
        catalog.validate(workspace.to_str().unwrap(), true),
        Ok(workspace.to_str().unwrap().into())
    );
}

fn listed(listing: &DirectoryListing, root: &Path) -> Vec<String> {
    listing
        .entries
        .iter()
        .map(|entry| {
            let below = Path::new(&entry.path).strip_prefix(root).unwrap();
            below.to_str().unwrap().to_owned()
        })
        .collect()
}

fn list(
    catalog: &WorkspaceCatalog,
    query: Option<&str>,
    prefix: Option<&Path>,
) -> DirectoryListing {
    catalog
        .directories(&DirectoryRequest {
            query: query.map(str::to_owned),
            prefix: prefix.map(|prefix| prefix.to_str().unwrap().to_owned()),
        })
        .unwrap()
}

/// Added under the `workspace-directories` capability, so it is pinned apart
/// from the protocol's own payloads, as `carry-lines` is.
#[test]
fn directory_listing_payloads_are_pinned_separately() {
    assert_eq!(
        crate::protocol::capabilities::WORKSPACE_DIRECTORIES,
        "workspace-directories"
    );
    assert_eq!(
        crate::protocol::verbs::WORKSPACE_DIRECTORIES,
        plakous_tools::internal::runner::RunnerVerb::WorkspaceDirectories.as_str()
    );
    let request = serde_json::json!({"query": "plak", "prefix": "/workspace/dev"});
    let decoded: DirectoryRequest = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), request);
    assert_eq!(
        serde_json::from_value::<DirectoryRequest>(serde_json::json!({})).unwrap(),
        DirectoryRequest::default()
    );
    assert!(serde_json::from_value::<DirectoryRequest>(serde_json::json!({"depth": 9})).is_err());
    let listing = DirectoryListing {
        roots: vec!["/workspace".into()],
        entries: vec![ListedDirectory {
            path: "/workspace/dev/plak".into(),
            name: "plak".into(),
            root: "/workspace".into(),
            is_git: true,
            is_jj: false,
        }],
        truncated: false,
    };
    assert_eq!(
        serde_json::to_value(Ok::<_, WorkspaceRefusal>(listing)).unwrap(),
        serde_json::json!({"Ok": {
            "roots": ["/workspace"],
            "entries": [{"path": "/workspace/dev/plak", "name": "plak", "root": "/workspace",
                "is_git": true, "is_jj": false}],
            "truncated": false,
        }})
    );
    assert_eq!(
        serde_json::to_value(Err::<DirectoryListing, _>(WorkspaceRefusal::OutsideRoots)).unwrap(),
        serde_json::json!({"Err": {"kind": "outside_roots"}})
    );
}

#[test]
fn directories_list_nearest_first_with_markers_and_without_noise() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let root = directory(home.path(), "root");
    let second = directory(home.path(), "second");
    directory(&root, "b/deep/deeper/deepest");
    checkout(&root, "a", COMMIT);
    directory(&root, "a/src");
    directory(&root, "a/.jj");
    // A linked worktree's `.git` is a file; `.jj` counts only as a directory.
    std::fs::write(directory(&root, "worktree").join(".git"), "gitdir: x\n").unwrap();
    std::fs::write(root.join("worktree/.jj"), "").unwrap();
    directory(&root, ".config");
    std::fs::write(root.join("file"), "").unwrap();
    for noisy in NOISY_DIRECTORIES {
        directory(&root, noisy);
        directory(&root, &format!("{noisy}/inside"));
        directory(&root, &format!("c/{noisy}"));
    }
    directory(&second, "only");
    let catalog =
        WorkspaceCatalog::machine(vec![root.clone(), second.clone()], &protected, false).unwrap();
    let listing = list(&catalog, None, None);
    assert!(!listing.truncated);
    assert_eq!(
        listing.roots,
        [root.to_str().unwrap(), second.to_str().unwrap()]
    );
    // Each level in path order, the first root before the second; the
    // fourth level and every noisy directory are absent.
    assert_eq!(
        listing
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        [
            root.join(".config"),
            root.join("a"),
            root.join("b"),
            root.join("c"),
            root.join("worktree"),
            second.join("only"),
            root.join("a/src"),
            root.join("b/deep"),
            root.join("b/deep/deeper"),
        ]
        .iter()
        .map(|path| path.to_str().unwrap())
        .collect::<Vec<_>>()
    );
    let entry = |name: &str| {
        let found = listing.entries.iter().find(|entry| entry.name == name);
        found.unwrap().clone()
    };
    assert_eq!(
        entry("a"),
        ListedDirectory {
            path: root.join("a").to_str().unwrap().into(),
            name: "a".into(),
            root: root.to_str().unwrap().into(),
            is_git: true,
            is_jj: true,
        }
    );
    assert!(entry("worktree").is_git && !entry("worktree").is_jj);
    assert!(!entry("b").is_git && !entry("b").is_jj);
    // The markers are read even though neither is listed or entered.
    assert!(entry("c").is_git && entry("c").is_jj);
    assert_eq!(entry("only").root, second.to_str().unwrap());
    // A prefix lists three levels below itself and nothing beside it.
    let below = list(&catalog, None, Some(&root.join("b/deep")));
    assert_eq!(
        listed(&below, &root),
        ["b/deep/deeper", "b/deep/deeper/deepest"]
    );
    assert_eq!(below.roots, listing.roots);
    assert_eq!(
        listed(&list(&catalog, None, Some(&second)), &second),
        ["only"]
    );
}

#[test]
fn directories_stop_at_the_count_bound_and_report_truncation() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let root = directory(home.path(), "root");
    for index in 0..DIRECTORY_LIMIT {
        directory(&root, &format!("d{index:03}"));
    }
    let catalog = WorkspaceCatalog::machine(vec![root.clone()], &protected, false).unwrap();
    let exact = list(&catalog, None, None);
    assert_eq!(exact.entries.len(), DIRECTORY_LIMIT);
    assert!(!exact.truncated);
    directory(&root, "d000/nested");
    let over = list(&catalog, None, None);
    assert!(over.truncated);
    assert_eq!(listed(&over, &root), listed(&exact, &root));
    // A query ranks every match before it cuts: the nested match is kept.
    let matched = list(&catalog, Some("D"), None);
    assert!(matched.truncated);
    assert_eq!(matched.entries.len(), DIRECTORY_LIMIT);
    assert_eq!(matched.entries[0].name, "d000");
    assert!(!listed(&matched, &root).contains(&"d000/nested".to_owned()));
    let narrow = list(&catalog, Some("nest"), None);
    assert_eq!(listed(&narrow, &root), ["d000/nested"]);
    assert!(!narrow.truncated);
}

#[test]
fn directory_queries_match_case_insensitively_and_rank_names_first() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let root = directory(home.path(), "root");
    for path in [
        "dev/Plak-Clients",
        "dev/other",
        "plak",
        "p/l/a-k",
        "zzz/dev",
    ] {
        directory(&root, path);
    }
    let catalog = WorkspaceCatalog::machine(vec![root.clone()], &protected, false).unwrap();
    // A name match, then a path match, then the characters in order.
    assert_eq!(
        listed(&list(&catalog, Some(" PLAK "), None), &root),
        ["plak", "dev/Plak-Clients", "p/l/a-k"]
    );
    assert_eq!(
        listed(&list(&catalog, Some("dev/o"), None), &root),
        ["dev/other"]
    );
    assert_eq!(
        listed(&list(&catalog, Some("dev"), None), &root),
        ["dev", "zzz/dev", "dev/Plak-Clients", "dev/other"]
    );
    let none: [&str; 0] = [];
    assert_eq!(
        listed(&list(&catalog, Some("nothing-here"), None), &root),
        none
    );
    // The root's own path is never matched: only what lies below it.
    assert_eq!(listed(&list(&catalog, Some("root"), None), &root), none);
    // A blank query lists everything.
    assert_eq!(list(&catalog, Some("  "), None), list(&catalog, None, None));
}

#[cfg(unix)]
#[test]
fn directories_never_leave_the_roots_through_a_link_or_a_prefix() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let root = directory(home.path(), "root");
    let outside = directory(home.path(), "outside");
    directory(&outside, "secret/deeper");
    directory(&root, "real/inner");
    std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("real/escape")).unwrap();
    std::os::unix::fs::symlink(root.join("real"), root.join("alias")).unwrap();
    std::os::unix::fs::symlink(home.path().join("missing"), root.join("dangling")).unwrap();
    let catalog = WorkspaceCatalog::machine(vec![root.clone()], &protected, false).unwrap();
    // No link is listed or entered, whether it points outside or inside.
    let listing = list(&catalog, None, None);
    assert_eq!(listed(&listing, &root), ["real", "real/inner"]);
    let none: [&str; 0] = [];
    assert_eq!(listed(&list(&catalog, Some("secret"), None), &root), none);
    assert_eq!(listed(&list(&catalog, Some("escape"), None), &root), none);
    let refused = |prefix: &Path| {
        catalog.directories(&DirectoryRequest {
            query: None,
            prefix: Some(prefix.to_str().unwrap().to_owned()),
        })
    };
    for prefix in [
        root.join("escape"),
        root.join("escape/secret"),
        root.join("real/escape"),
        root.join("dangling"),
        outside.clone(),
        home.path().to_path_buf(),
        protected.clone(),
        PathBuf::from("/"),
    ] {
        assert_eq!(
            refused(&prefix),
            Err(WorkspaceRefusal::OutsideRoots),
            "{}",
            prefix.display()
        );
    }
    assert_eq!(
        refused(&root.join("real/../../outside")),
        Err(WorkspaceRefusal::InvalidPath)
    );
    assert_eq!(
        refused(Path::new("root/real")),
        Err(WorkspaceRefusal::InvalidPath)
    );
    assert_eq!(
        refused(&root.join("missing")),
        Err(WorkspaceRefusal::NotFound)
    );
    // A link that stays inside the roots lists its target by its real path.
    assert_eq!(
        listed(&list(&catalog, None, Some(&root.join("alias"))), &root),
        ["real/inner"]
    );
    // A root that became a link after startup is no longer listed.
    let moved = home.path().join("moved");
    std::fs::rename(&root, &moved).unwrap();
    std::os::unix::fs::symlink(&outside, &root).unwrap();
    let swapped = list(&catalog, None, None);
    assert!(swapped.roots.is_empty() && swapped.entries.is_empty());
}

#[test]
fn a_catalog_without_configured_roots_lists_no_directories() {
    let home = tempfile::tempdir().unwrap();
    let protected = directory(home.path(), "protected");
    let startup = directory(home.path(), "startup");
    directory(&startup, "child");
    let catalog = WorkspaceCatalog::local(Some(&startup), &[], &protected).unwrap();
    assert_eq!(list(&catalog, None, None), DirectoryListing::default());
    assert_eq!(
        list(&catalog, None, Some(&startup)),
        DirectoryListing::default()
    );
}
