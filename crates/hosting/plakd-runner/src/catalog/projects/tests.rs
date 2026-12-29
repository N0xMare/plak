use std::path::{Path, PathBuf};

use plakous_test_support::vcs::{Command, git_repo, jj_available, jj_in, jj_repo};

use plakd_wire_types::projects::CloneRemote;

use super::*;

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.name=plak", "-c", "user.email=plak@example.test"])
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn commit(cwd: &Path, file: &str) {
    std::fs::write(cwd.join(file), file).unwrap();
    git(cwd, &["add", "--", file]);
    git(cwd, &["commit", "--quiet", "-m", file]);
}

/// A machine with one root, and a bare repository with one commit that lies
/// outside it.
struct Machine {
    home: tempfile::TempDir,
    root: PathBuf,
    remote: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        for name in ["protected", "root"] {
            std::fs::create_dir(home.path().join(name)).unwrap();
        }
        let base = home.path().canonicalize().unwrap();
        let seed = git_repo();
        git(
            &base,
            &[
                "clone",
                "--quiet",
                "--bare",
                seed.path().to_str().unwrap(),
                "plak.git",
            ],
        );
        Self {
            root: base.join("root"),
            remote: base.join("plak.git"),
            home,
        }
    }

    fn catalog(&self) -> WorkspaceCatalog {
        let protected = self.home.path().join("protected");
        WorkspaceCatalog::machine(vec![self.root.clone()], &protected, false).unwrap()
    }

    fn clone_to(&self, path: &str) -> PathBuf {
        let path = self.root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        git(
            &self.root,
            &[
                "clone",
                "--quiet",
                self.remote.to_str().unwrap(),
                path.to_str().unwrap(),
            ],
        );
        path
    }

    /// Adds `count` commits to the remote from another clone.
    fn advance(&self, count: usize) {
        let other = tempfile::tempdir().unwrap();
        git(
            other.path(),
            &["clone", "--quiet", self.remote.to_str().unwrap(), "work"],
        );
        let work = other.path().join("work");
        for _ in 0..count {
            let head = git(&work, &["rev-parse", "HEAD"]);
            commit(&work, &format!("after-{head}"));
        }
        git(&work, &["push", "--quiet", "origin", "HEAD:main"]);
    }
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

fn remote(name: &str, address: &str) -> CloneRemote {
    CloneRemote {
        name: name.to_owned(),
        repository: Repository::parse(address).unwrap(),
    }
}

/// The main folder of the checkout that holds `path`, asked for alone.
fn main_folder(machine: &Machine, path: &Path) -> Result<Option<String>, WorkspaceRefusal> {
    let state = machine.catalog().folder(&text(path), false)?;
    assert_eq!(
        (state.branch, state.uncommitted, state.remote),
        (None, None, None)
    );
    Ok(state.main)
}

/// Every file below `path` with its bytes.
fn contents(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            } else {
                found.insert(entry.path(), std::fs::read(entry.path()).unwrap());
            }
        }
    }
    found
}

#[test]
fn clones_are_found_by_remote_with_the_worktrees_that_belong_to_each() {
    let machine = Machine::new();
    let main = machine.clone_to("src/github.com/owner/plak");
    git(
        &main,
        &[
            "remote",
            "set-url",
            "origin",
            "https://user:secret-token@github.com/N0xMare/plak.git",
        ],
    );
    git(
        &main,
        &["remote", "add", "fork", "git@github.com:other/plak.git"],
    );
    git(&main, &["remote", "add", "helper", "ext::sh -c touch"]);
    // One worktree the search passes, one only git's own record names, and
    // one outside the roots.
    let sibling = machine.root.join("plak-topic");
    let hidden = machine.root.join(".cache/plak-hidden");
    let outside = machine.home.path().join("plak-outside");
    for (path, branch) in [
        (&sibling, "topic"),
        (&hidden, "hidden"),
        (&outside, "outside"),
    ] {
        git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                branch,
                path.to_str().unwrap(),
            ],
        );
    }
    let gone = machine.root.join("plak-gone");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "gone",
            gone.to_str().unwrap(),
        ],
    );
    std::fs::remove_dir_all(&gone).unwrap();
    // A second full clone is one of its own; a clone inside a clone, a
    // linked one and a bare one are not searched for.
    let second = machine.clone_to("second");
    machine.clone_to("second/nested");
    std::os::unix::fs::symlink(&machine.remote, machine.root.join("linked")).unwrap();

    let listing = machine.catalog().clones();
    assert!(!listing.truncated);
    let worktree = |path: &Path| LinkedCheckout {
        path: text(path),
        kind: CheckoutKind::Worktree,
    };
    assert_eq!(
        listing.clones,
        [
            FoundClone {
                path: text(&second),
                remotes: vec![remote(
                    "origin",
                    &format!("file://{}", machine.remote.display())
                )],
                checkouts: Vec::new(),
                project: None,
            },
            FoundClone {
                path: text(&main),
                remotes: vec![
                    remote("fork", "git@github.com:other/plak.git"),
                    remote("origin", "https://github.com/N0xMare/plak.git"),
                ],
                checkouts: vec![worktree(&hidden), worktree(&sibling)],
                project: None,
            },
        ]
    );
}

#[test]
fn jj_workspaces_belong_to_the_repository_they_came_from() {
    if !jj_available() {
        return;
    }
    let machine = Machine::new();
    let main = machine.root.join("plak");
    std::fs::rename(jj_repo().keep(), &main).unwrap();
    git(
        &main,
        &["remote", "add", "origin", "https://github.com/N0xMare/plak"],
    );
    let side = machine.root.join("plak-side");
    let copy = main.join(".plak/workspaces/c1");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    for path in [&side, &copy] {
        jj_in(&main, &["workspace", "add", path.to_str().unwrap()]);
    }
    // jj makes no git worktree for a workspace of a repository that shows no
    // `.git`, so only the search finds this one.
    let apart = machine.root.join("apart");
    jj_in(&machine.root, &["git", "init", "--no-colocate", "apart"]);
    let origin = "https://github.com/N0xMare/apart";
    jj_in(&apart, &["git", "remote", "add", "origin", origin]);
    let apart_side = machine.root.join("apart-side");
    jj_in(&apart, &["workspace", "add", apart_side.to_str().unwrap()]);
    let workspace = |path: &Path| LinkedCheckout {
        path: text(path),
        kind: CheckoutKind::Workspace,
    };
    assert_eq!(
        machine.catalog().clones().clones,
        [
            FoundClone {
                path: text(&apart),
                remotes: vec![remote("origin", origin)],
                checkouts: vec![workspace(&apart_side)],
                project: None,
            },
            FoundClone {
                path: text(&main),
                remotes: vec![remote("origin", "https://github.com/N0xMare/plak")],
                // By path, compared one folder name at a time.
                checkouts: vec![workspace(&copy), workspace(&side)],
                project: None,
            },
        ]
    );
    let state = machine.catalog().folder(&text(&side), true).unwrap();
    assert_eq!(state.main, Some(text(&main)));
    assert_eq!(main_folder(&machine, &side), Ok(Some(text(&main))));
}

#[test]
fn a_folder_reports_its_branch_edits_and_distance_and_changes_nothing() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    commit(&main, "own");
    machine.advance(3);
    git(&main, &["fetch", "--quiet"]);
    // Unfetched, so not known here.
    machine.advance(1);
    git(&main, &["stash", "list"]);
    std::fs::write(main.join("SEED.txt"), "edited").unwrap();
    std::fs::create_dir(main.join("new")).unwrap();
    std::fs::write(main.join("new/one"), "1").unwrap();
    std::fs::write(main.join("new/two"), "2").unwrap();
    let before = contents(&machine.root);

    let state = machine.catalog().folder(&text(&main), true).unwrap();
    assert_eq!(contents(&machine.root), before);
    let distance = state.remote.unwrap();
    assert_eq!((distance.behind, distance.ahead), (3, 1));
    assert_eq!(distance.branch, "origin/main");
    assert!(distance.fetched_at.unwrap() > 1_600_000_000_000);
    assert_eq!(state.branch.as_deref(), Some("main"));
    assert_eq!(state.uncommitted, Some(3));
    assert_eq!(state.main, Some(text(&main)));

    // A branch without an upstream is compared with the default branch.
    let topic = machine.root.join("topic");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "topic",
            topic.to_str().unwrap(),
            "HEAD~1",
        ],
    );
    let state = machine.catalog().folder(&text(&topic), true).unwrap();
    assert_eq!(state.main, Some(text(&main)));
    assert_eq!(state.branch.as_deref(), Some("topic"));
    assert_eq!(state.uncommitted, Some(0));
    let distance = state.remote.unwrap();
    assert_eq!((distance.behind, distance.ahead), (3, 0));
    git(&topic, &["checkout", "--quiet", "--detach"]);
    assert_eq!(
        machine
            .catalog()
            .folder(&text(&topic), true)
            .unwrap()
            .branch,
        None
    );

    // Below the top folder the whole checkout is described.
    let inside = machine
        .catalog()
        .folder(&text(&main.join("new")), true)
        .unwrap();
    assert_eq!(
        (inside.main, inside.uncommitted),
        (Some(text(&main)), Some(3))
    );
    for folder in [&main, &main.join("new"), &topic] {
        assert_eq!(main_folder(&machine, folder), Ok(Some(text(&main))));
    }
}

#[test]
fn a_folder_with_filters_reports_no_count_and_runs_none_of_them() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    let ran = machine.root.join("ran");
    let filter = format!("touch {}; cat", ran.display());
    git(&main, &["config", "filter.spy.clean", &filter]);
    std::fs::write(main.join(".gitattributes"), "* filter=spy\n").unwrap();
    std::fs::write(main.join("SEED.txt"), "edited").unwrap();
    let state = machine.catalog().folder(&text(&main), true).unwrap();
    assert_eq!(
        (state.uncommitted, state.branch.as_deref()),
        (None, Some("main"))
    );
    assert!(!ran.exists());
}

#[test]
fn a_jj_folder_reports_its_nearest_bookmark_edits_and_distance() {
    if !jj_available() {
        return;
    }
    let machine = Machine::new();
    let main = machine.root.join("plak");
    jj_in(
        &machine.root,
        &["git", "clone", machine.remote.to_str().unwrap(), "plak"],
    );
    std::fs::write(main.join("own"), "own").unwrap();
    jj_in(&main, &["commit", "-m", "own"]);
    machine.advance(2);
    jj_in(&main, &["git", "fetch"]);
    jj_in(
        &main,
        &["bookmark", "set", "main", "-r", "@-", "--allow-backwards"],
    );
    std::fs::write(main.join("edit"), "edit").unwrap();
    let state = machine.catalog().folder(&text(&main), true).unwrap();
    assert_eq!(state.branch.as_deref(), Some("main"));
    assert_eq!(state.uncommitted, Some(1));
    let distance = state.remote.unwrap();
    assert_eq!(
        (distance.branch.as_str(), distance.behind, distance.ahead),
        ("origin/main", 2, 1)
    );
}

#[test]
fn a_folder_outside_the_roots_or_a_checkout_is_told_apart() {
    let machine = Machine::new();
    let plain = machine.root.join("notes");
    std::fs::create_dir(&plain).unwrap();
    let state = machine.catalog().folder(&text(&plain), true).unwrap();
    assert_eq!((state.main, state.remotes.len()), (None, 0));
    assert_eq!(
        machine.catalog().folder(&text(&machine.remote), true),
        Err(WorkspaceRefusal::OutsideRoots)
    );
    assert_eq!(
        machine
            .catalog()
            .folder(&text(&machine.root.join("gone")), true),
        Err(WorkspaceRefusal::NotFound)
    );
    // A pointer out of the roots is not followed.
    std::fs::write(
        plain.join(".git"),
        format!("gitdir: {}\n", machine.remote.display()),
    )
    .unwrap();
    assert_eq!(
        machine.catalog().folder(&text(&plain), true).unwrap().main,
        None
    );
    assert_eq!(main_folder(&machine, &plain), Ok(None));
    assert_eq!(machine.catalog().clones().clones, []);
}

/// Replaces `path` with a link to where its content is now.
fn link_away(path: &Path, to: &Path) {
    std::fs::rename(path, to).unwrap();
    std::os::unix::fs::symlink(to, path).unwrap();
}

/// A repository's own files can lead git anywhere. One that has a link or a
/// redirect is refused, wherever that goes, and says which.
#[test]
fn a_repository_that_leads_git_elsewhere_is_refused() {
    use WorkspaceRefusal::{LinkedGit, NoCheckout, RedirectedGit};
    let machine = Machine::new();
    let inside = machine.root.join("inside");
    let sibling = text(&machine.clone_to("sibling"));
    let refused = |what: &str, why: WorkspaceRefusal, change: &dyn Fn(&Path)| {
        let main = machine.clone_to("plak");
        std::fs::create_dir(&inside).unwrap();
        assert!(machine.catalog().folder(&text(&main), true).is_ok());
        change(&main);
        for observe in [false, true] {
            let state = machine.catalog().folder(&text(&main), observe);
            assert_eq!(state, Err(why.clone()), "{what}");
        }
        std::fs::remove_dir_all(&main).unwrap();
        std::fs::remove_dir_all(&inside).unwrap();
    };
    for (key, value) in [
        ("core.worktree", sibling.as_str()),
        ("core.worktree", "../../sibling"),
        ("include.path", "../shared"),
        ("includeIf.gitdir:/.path", "/etc/gitconfig"),
        ("core.excludesFile", "ignore"),
        ("core.attributesFile", "/etc/attributes"),
        ("extensions.refStorage", "files:///elsewhere"),
    ] {
        refused(key, RedirectedGit, &|main| {
            // Written as text: git refuses to run with some of them.
            let (section, name) = key.rsplit_once('.').unwrap();
            let section = section
                .split_once('.')
                .map_or(section.to_owned(), |(section, of)| {
                    format!("{section} \"{of}\"")
                });
            let config = main.join(".git/config");
            let own = std::fs::read_to_string(&config).unwrap();
            let added = format!("{own}[{section}]\n\t{name} = {value}\n");
            std::fs::write(&config, added).unwrap();
        });
    }
    refused("a worktree's own configuration", RedirectedGit, &|main| {
        git(main, &["config", "extensions.worktreeConfig", "true"]);
        git(
            main,
            &["config", "--worktree", "core.worktree", "../../sibling"],
        );
    });
    for name in [
        "config",
        "index",
        "info",
        "info/exclude",
        "refs/remotes/origin",
    ] {
        refused(name, LinkedGit, &|main| {
            link_away(&main.join(".git").join(name), &inside.join("moved"));
        });
    }
    refused("a linked git directory", LinkedGit, &|main| {
        link_away(&main.join(".git"), &inside.join("moved"));
    });
    refused("a git directory kept apart", LinkedGit, &|main| {
        let apart = inside.join("apart");
        std::fs::rename(main.join(".git"), &apart).unwrap();
        std::fs::write(main.join(".git"), format!("gitdir: {}\n", apart.display())).unwrap();
    });
    refused("shared objects", LinkedGit, &|main| {
        let objects = format!("{sibling}/.git/objects\n");
        std::fs::write(main.join(".git/objects/info/alternates"), objects).unwrap();
    });
    refused("a commondir", LinkedGit, &|main| {
        std::fs::write(main.join(".git/commondir"), ".\n").unwrap();
    });
    refused("a bare repository", NoCheckout, &|main| {
        git(main, &["config", "core.bare", "true"]);
    });
}

#[test]
fn a_worktree_that_leads_git_elsewhere_is_refused() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    let topic = machine.root.join("topic");
    git(&main, &["worktree", "add", "-q", "../topic"]);
    git(&main, &["config", "extensions.worktreeConfig", "true"]);
    let refusal = || main_folder(&machine, &topic).unwrap_err();
    let record = main.join(".git/worktrees/topic");
    let config = record.join("config.worktree");
    std::fs::write(&config, "[core]\n\tworktree = ../../../../plak\n").unwrap();
    assert_eq!(refusal(), WorkspaceRefusal::RedirectedGit);
    std::fs::remove_file(&config).unwrap();
    assert_eq!(main_folder(&machine, &topic), Ok(Some(text(&main))));

    // A record git did not put there may hold links nobody looked for.
    let apart = machine.root.join("record");
    std::fs::rename(&record, &apart).unwrap();
    std::fs::write(apart.join("commondir"), text(&main.join(".git"))).unwrap();
    std::fs::write(topic.join(".git"), format!("gitdir: {}\n", apart.display())).unwrap();
    assert_eq!(refusal(), WorkspaceRefusal::LinkedGit);
}

/// The configuration a link leads to is not read for remotes either.
#[test]
fn a_found_clone_with_a_linked_configuration_names_no_remote() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    link_away(&main.join(".git/config"), &machine.root.join("moved"));
    let clones = machine.catalog().clones().clones;
    assert_eq!((clones.len(), &clones[0].remotes), (1, &Vec::new()));
}

/// What git, its users and other tools make of a clone every day.
#[test]
fn an_everyday_checkout_is_not_refused() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    std::os::unix::fs::symlink("../../SEED.txt", main.join(".git/hooks/pre-commit")).unwrap();
    let shallow = machine.root.join("shallow");
    let source = format!("file://{}", machine.remote.display());
    git(
        &machine.root,
        &["clone", "-q", "--depth", "1", &source, "shallow"],
    );
    git(&main, &["submodule", "add", "-q", &source, "part"]);
    git(&main, &["worktree", "add", "-q", "../topic"]);
    let topic = machine.root.join("topic");
    git(&main, &["sparse-checkout", "set", "docs"]);
    git(&topic, &["sparse-checkout", "set", "docs"]);
    // A worktree of a relative address, as jj writes them.
    std::fs::write(topic.join(".git"), "gitdir: ../plak/.git/worktrees/topic\n").unwrap();
    for (folder, belongs) in [(&main, &main), (&shallow, &shallow), (&topic, &main)] {
        let state = machine.catalog().folder(&text(folder), true).unwrap();
        assert_eq!(state.main, Some(text(belongs)));
        assert!(state.uncommitted.is_some(), "{}", folder.display());
    }
    // A submodule's git data is in the repository that has it.
    assert_eq!(
        main_folder(&machine, &main.join("part")),
        Err(WorkspaceRefusal::LinkedGit)
    );
    if jj_available() {
        for (name, option) in [("shown", "--colocate"), ("hidden", "--no-colocate")] {
            jj_in(
                &machine.root,
                &["git", "clone", option, &text(&machine.remote), name],
            );
            let clone = machine.root.join(name);
            let side = machine.root.join(format!("{name}-side"));
            jj_in(&clone, &["workspace", "add", &text(&side)]);
            for folder in [&clone, &side] {
                let state = machine.catalog().folder(&text(folder), true).unwrap();
                assert_eq!(state.main, Some(text(&clone)));
                assert_eq!(state.uncommitted, Some(0), "{}", folder.display());
            }
            let config = if name == "shown" {
                clone.join(".git/config")
            } else {
                clone.join(".jj/repo/store/git/config")
            };
            link_away(&config, &machine.root.join(format!("{name}-config")));
            for folder in [&clone, &side] {
                assert_eq!(
                    main_folder(&machine, folder),
                    Err(WorkspaceRefusal::LinkedGit)
                );
            }
        }
        // jj over the clone of another folder.
        let source = text(&main);
        jj_in(
            &machine.root,
            &["git", "init", "--git-repo", &source, "over"],
        );
        assert_eq!(
            main_folder(&machine, &machine.root.join("over")),
            Err(WorkspaceRefusal::LinkedGit)
        );
    }
}

/// A partial clone fetches what it lacks from a remote its configuration
/// names. Reading a folder does not.
#[test]
fn reading_a_folder_fetches_no_missing_commit() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    machine.advance(1);
    let later = git(&machine.remote, &["rev-parse", "main"]);
    for allowed in ["uploadpack.allowFilter", "uploadpack.allowAnySHA1InWant"] {
        git(&machine.remote, &["config", allowed, "true"]);
    }
    git(&main, &["config", "remote.origin.promisor", "true"]);
    std::fs::write(main.join(".git/refs/remotes/origin/main"), later).unwrap();
    let before = contents(&main);
    let state = machine.catalog().folder(&text(&main), true).unwrap();
    assert_eq!((state.remote, state.uncommitted), (None, Some(0)));
    assert_eq!(contents(&main), before);
}

/// A checkout inside another is a folder of its own, so what git makes of
/// where it leads does not change the count.
#[test]
fn a_checkout_inside_another_does_not_count() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    let outside = machine.home.path().canonicalize().unwrap().join("outside");
    git(
        machine.home.path(),
        &["clone", "--quiet", &text(&machine.remote), "outside"],
    );
    let head = git(&main, &["rev-parse", "HEAD"]);
    let link = format!("160000,{head},linked");
    git(&main, &["update-index", "--add", "--cacheinfo", &link]);
    git(&main, &["commit", "--quiet", "-m", "linked"]);
    let pointer = format!("gitdir: {}\n", outside.join(".git").display());
    for name in ["linked", "untracked", "untracked/deep"] {
        std::fs::create_dir(main.join(name)).unwrap();
        std::fs::write(main.join(name).join(".git"), &pointer).unwrap();
        std::fs::write(main.join(name).join("file"), "").unwrap();
    }
    machine.clone_to("plak/own");
    std::fs::create_dir(main.join("new")).unwrap();
    std::fs::write(main.join("new/file"), "").unwrap();
    let count = || {
        let state = machine.catalog().folder(&text(&main), true).unwrap();
        state.uncommitted
    };
    assert_eq!(count(), Some(1));
    commit(&outside, "more");
    assert_eq!(count(), Some(1), "a commit outside");
    std::fs::remove_dir_all(&outside).unwrap();
    assert_eq!(count(), Some(1), "nothing outside");
}

#[test]
fn a_clone_goes_to_the_first_root_unless_something_is_there() {
    let machine = Machine::new();
    let repository = Repository::parse("https://github.com/N0xMare/plak.git").unwrap();
    let target = |exists| CloneTarget {
        path: text(&machine.root.join("plak")),
        exists,
    };
    let catalog = machine.catalog();
    assert_eq!(catalog.clone_target(&repository), Ok(target(false)));
    std::fs::create_dir(machine.root.join("plak")).unwrap();
    assert_eq!(catalog.clone_target(&repository), Ok(target(false)));
    std::fs::write(machine.root.join("plak/file"), "").unwrap();
    assert_eq!(catalog.clone_target(&repository), Ok(target(true)));
    std::fs::remove_dir_all(machine.root.join("plak")).unwrap();

    // One Plak cloned there is what a session of the repository is given,
    // while it is still that.
    let main = machine.clone_to("plak");
    git(
        &main,
        &["remote", "set-url", "origin", "git@github.com:n0xmare/plak"],
    );
    assert_eq!(
        catalog.clone_target(&repository),
        Ok(target(true)),
        "the user's own"
    );
    let marker = main.join(".git/plak-clone");
    std::fs::write(&marker, "").unwrap();
    assert_eq!(catalog.clone_target(&repository), Ok(target(false)));
    git(
        &main,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/N0xMare/rune",
        ],
    );
    assert_eq!(
        catalog.clone_target(&repository),
        Ok(target(true)),
        "another repository"
    );
    git(&main, &["remote", "set-url", "origin", repository.as_str()]);
    assert_eq!(catalog.clone_target(&repository), Ok(target(false)));
    for (name, at) in [
        ("the marker", marker),
        ("the configuration", main.join(".git/config")),
        ("the git directory", main.join(".git")),
    ] {
        let outside = machine.home.path().join("moved");
        std::fs::rename(&at, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &at).unwrap();
        assert_eq!(
            catalog.clone_target(&repository),
            Ok(target(true)),
            "a link for {name}"
        );
        std::fs::remove_file(&at).unwrap();
        std::fs::rename(&outside, &at).unwrap();
    }
    std::fs::remove_file(main.join(".git/HEAD")).unwrap();
    assert_eq!(
        catalog.clone_target(&repository),
        Ok(target(true)),
        "no repository"
    );
}

/// A folder that only looks like a clone is none.
#[test]
fn a_configuration_alone_is_no_clone() {
    let machine = Machine::new();
    let origin = "https://github.com/N0xMare/plak";
    let config = format!("[remote \"origin\"]\n\turl = {origin}\n");
    let fake = machine.root.join("fake");
    std::fs::create_dir_all(fake.join(".git")).unwrap();
    std::fs::write(fake.join(".git/config"), config).unwrap();
    assert_eq!(main_folder(&machine, &fake), Ok(None));
    let state = machine.catalog().folder(&text(&fake), true).unwrap();
    assert_eq!((state.main, state.remotes), (None, Vec::new()));
    assert_eq!(machine.catalog().clones().clones, []);

    let main = machine.clone_to("plak");
    git(&main, &["remote", "set-url", "origin", origin]);
    let state = machine.catalog().folder(&text(&main), false).unwrap();
    assert_eq!(
        (state.main, state.remotes),
        (Some(text(&main)), vec![remote("origin", origin)])
    );
    // A commit checked out by its id is as good a HEAD as a branch.
    git(&main, &["checkout", "--quiet", "--detach"]);
    assert_eq!(main_folder(&machine, &main), Ok(Some(text(&main))));
    for name in ["HEAD", "objects", "refs"] {
        let part = main.join(".git").join(name);
        let aside = machine.root.join("aside");
        std::fs::rename(&part, &aside).unwrap();
        assert_eq!(main_folder(&machine, &main), Ok(None), "without {name}");
        std::fs::rename(&aside, &part).unwrap();
    }
}
