use std::path::{Path, PathBuf};

use plakous_test_support::vcs::{Command, git_repo, jj_available, jj_in, jj_repo};

use plakd_wire_types::projects::CloneRemote;

use super::*;
use crate::catalog::RepositoryHead;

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

    /// A clone beside the root. Its files are its own: git links those of a
    /// clone on one disk.
    fn outside(&self) -> PathBuf {
        let outside = self.remote.with_file_name("outside");
        let (from, to) = (text(&self.remote), text(&outside));
        git(
            self.home.path(),
            &["clone", "--quiet", "--no-hardlinks", &from, &to],
        );
        outside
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
        let clones = machine.catalog().clones().clones;
        assert_eq!(clones.len(), 1, "{what}: only the sibling is listed");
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
    refused("an extension of a later format", NoCheckout, &|main| {
        git(main, &["config", "extensions.objectFormat", "sha1"]);
    });
    refused("a repository of a later git", NoCheckout, &|main| {
        git(main, &["config", "extensions.later", "true"]);
        git(main, &["config", "core.repositoryFormatVersion", "1"]);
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
    // A record without a `HEAD` is none to git, nor in the list of clones.
    let listed = || machine.catalog().clones().clones[0].checkouts.len();
    assert_eq!(listed(), 1);
    std::fs::rename(record.join("HEAD"), record.join("aside")).unwrap();
    assert_eq!((refusal(), listed()), (WorkspaceRefusal::NoCheckout, 0));
    std::fs::rename(record.join("aside"), record.join("HEAD")).unwrap();

    // A record git did not put there may hold links nobody looked for.
    let apart = machine.root.join("record");
    std::fs::rename(&record, &apart).unwrap();
    std::fs::write(apart.join("commondir"), text(&main.join(".git"))).unwrap();
    std::fs::write(topic.join(".git"), format!("gitdir: {}\n", apart.display())).unwrap();
    assert_eq!(refusal(), WorkspaceRefusal::LinkedGit);
}

/// jj opens the `.git` beside its own files, so that is the clone's own too.
#[test]
fn a_jj_folder_with_the_git_directory_of_another_is_refused() {
    if !jj_available() {
        return;
    }
    let machine = Machine::new();
    let other = machine.clone_to("other");
    let remote = text(&machine.remote);
    jj_in(
        &machine.root,
        &["git", "clone", "--colocate", &remote, "plak"],
    );
    let side = machine.root.join("side");
    jj_in(
        &machine.root.join("plak"),
        &["workspace", "add", &text(&side)],
    );
    assert!(main_folder(&machine, &side).is_ok());
    let pointer = format!("gitdir: {}\n", other.join(".git").display());
    std::fs::write(side.join(".git"), pointer).unwrap();
    assert_eq!(
        main_folder(&machine, &side),
        Err(WorkspaceRefusal::LinkedGit)
    );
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
    // Made by way of a link, and what git keeps after it tidied up.
    std::os::unix::fs::symlink(&main, machine.root.join("link")).unwrap();
    let detached = ["worktree", "add", "-q", "--detach", "../linked"];
    git(&machine.root.join("link"), &detached);
    let linked = machine.root.join("linked");
    git(&main, &["repack", "-a", "-d", "-q"]);
    git(&main, &["multi-pack-index", "write"]);
    for (folder, belongs) in [
        (&main, &main),
        (&shallow, &shallow),
        (&topic, &main),
        (&linked, &main),
    ] {
        let state = machine.catalog().folder(&text(folder), true).unwrap();
        assert_eq!(state.main, Some(text(belongs)));
        // git would follow the `.git` of the submodule checked out in `main`.
        assert_eq!(state.uncommitted.is_none(), folder == &main);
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

/// A pointer from one root to another leads over the folder that holds both.
#[test]
fn a_worktree_may_be_in_another_root() {
    let machine = Machine::new();
    let main = machine.clone_to("a/plak");
    let (a, b) = (machine.root.join("a"), machine.root.join("b"));
    std::fs::create_dir(&b).unwrap();
    git(
        &main,
        &["worktree", "add", "-q", "--detach", "../../b/side"],
    );
    let record = "gitdir: ../../a/plak/.git/worktrees/side\n";
    std::fs::write(b.join("side/.git"), record).unwrap();
    let mut sides = vec![(b.join("side"), main)];
    if jj_available() {
        jj_in(&a, &["git", "clone", &text(&machine.remote), "jj"]);
        jj_in(&a.join("jj"), &["workspace", "add", "../../b/jj-side"]);
        sides.push((b.join("jj-side"), a.join("jj")));
    }
    let protected = machine.home.path().join("protected");
    for (side, main) in sides {
        let catalog = |roots| WorkspaceCatalog::machine(roots, &protected, false).unwrap();
        let both = catalog(vec![a.clone(), b.clone()]);
        let state = both.folder(&text(&side), true).unwrap();
        assert_eq!(state.main, Some(text(&main)));
        let clones = both.clones().clones;
        let clone = clones.iter().find(|clone| clone.path == text(&main));
        assert_eq!(clone.unwrap().checkouts[0].path, text(&side));
        assert_eq!(
            catalog(vec![b.clone()]).folder(&text(&side), true),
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

/// git follows the `.git` of a repository inside another even to list files,
/// so there is no count unless git is told to ignore that folder.
#[test]
fn a_repository_inside_another_leaves_the_count_unknown() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    commit(&main, "own");
    std::fs::write(main.join("own"), "edited").unwrap();
    let count = || {
        let state = machine.catalog().folder(&text(&main), true).unwrap();
        assert_eq!(state.branch.as_deref(), Some("main"));
        state.uncommitted
    };
    assert_eq!(count(), Some(1));
    // Plak's own copies are ignored once it made one.
    std::fs::write(main.join(".git/info/exclude"), ".plak/worktrees/\n/build\n").unwrap();
    git(&main, &["worktree", "add", "-q", ".plak/worktrees/c1"]);
    machine.clone_to("plak/build/deep/fetched");
    assert_eq!(count(), Some(1), "ignored");
    // To git the second name also means the ignored `build` at the top.
    for name in ["new/deep", ":/build"] {
        let inner = main.join(name);
        git(&main, &["init", "--quiet", &text(&inner)]);
        assert_eq!(count(), None, "{name}");
        std::fs::remove_dir_all(inner).unwrap();
        assert_eq!(count(), Some(1));
    }
    // A tracked one counts as seen whatever the patterns say.
    let head = git(&main, &["rev-parse", "HEAD"]);
    let link = format!("160000,{head},build/deep/fetched");
    git(&main, &["update-index", "--add", "--cacheinfo", &link]);
    assert_eq!(count(), None, "a tracked one");
}

/// Every folder and file at `path` and below it.
fn everything(path: &Path) -> Vec<PathBuf> {
    let mut all = vec![path.to_path_buf()];
    let mut next = 0;
    while let Some(path) = all.get(next).cloned() {
        if path.symlink_metadata().unwrap().is_dir() {
            all.extend(
                std::fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
        }
        next += 1;
    }
    all
}

/// What `act` opened or made at `path` and below it, by access time.
fn opened(path: &Path, act: impl FnOnce()) -> Vec<PathBuf> {
    let long_ago = std::time::SystemTime::UNIX_EPOCH;
    let before = everything(path);
    for path in &before {
        let times = std::fs::FileTimes::new().set_accessed(long_ago);
        std::fs::File::open(path).unwrap().set_times(times).unwrap();
    }
    act();
    let read = |path: &PathBuf| path.metadata().unwrap().accessed().unwrap() != long_ago;
    let read: Vec<_> = before.iter().filter(|path| read(path)).cloned().collect();
    let made = everything(path)
        .into_iter()
        .filter(|path| !before.contains(path));
    made.chain(read).collect()
}

/// Every pointer of git and jj, leading out in every way there is. Whatever
/// asks about the checkout, nothing there is opened, made or changed.
#[test]
fn no_read_follows_a_checkout_out_of_the_roots() {
    let machine = Machine::new();
    let root = &machine.root;
    let link = |to: &Path, at: &str| std::os::unix::fs::symlink(to, root.join(at)).unwrap();
    let source = format!("file://{}", machine.remote.display());
    let repository = Repository::parse(&source).unwrap();
    let plak = root.join("plak");
    clone::clone_repository(&repository, &plak).unwrap();
    git(&plak, &["worktree", "add", "-q", "../side"]);
    // The file, the checkout it belongs to, and where it leads.
    let mut pointers = vec![
        ("plak/.git", "plak", "plak/.git"),
        ("side/.git", "side", "plak/.git/worktrees/side"),
        ("plak/.git/worktrees/side/commondir", "side", "plak/.git"),
        ("plak/.git/worktrees/side/gitdir", "side", "side/.git"),
    ];
    if jj_available() {
        for (name, option) in [("shown", "--colocate"), ("hidden", "--no-colocate")] {
            jj_in(
                root,
                &["git", "clone", option, &text(&machine.remote), name],
            );
            let side = text(&root.join(format!("{name}-side")));
            jj_in(&root.join(name), &["workspace", "add", &side]);
        }
        let record = "shown/.git/worktrees/shown-side";
        pointers.extend([
            ("shown-side/.git", "shown-side", record),
            (
                "shown/.git/worktrees/shown-side/commondir",
                "shown-side",
                "shown/.git",
            ),
            ("shown-side/.jj/repo", "shown-side", "shown/.jj/repo"),
            ("shown/.jj/repo/store/git_target", "shown", "shown/.git"),
            ("hidden-side/.jj/repo", "hidden-side", "hidden/.jj/repo"),
            (
                "hidden/.jj/repo/store/git_target",
                "hidden",
                "hidden/.jj/repo/store/git",
            ),
        ]);
    }
    for (_, top, _) in &pointers {
        std::fs::create_dir_all(root.join(top).join("inner")).unwrap();
    }
    // What a pointer that is followed looks for is there too.
    let outside = root.with_file_name("outside");
    let copied = Command::new("cp")
        .args(["-a", &text(root), &text(&outside)])
        .status()
        .unwrap();
    assert!(copied.success());
    std::fs::create_dir(outside.join("step")).unwrap();
    link(&outside.join("step"), "step");
    link(&outside, "away");
    link(root, "here");

    for (at, top, target) in pointers {
        let what = at;
        let (at, top) = (root.join(at), root.join(top));
        let aside = root.join("aside");
        std::fs::rename(&at, &aside).unwrap();
        let own = std::fs::read_to_string(&aside).ok();
        let prefix = if at.ends_with(".git") { "gitdir: " } else { "" };
        let point = |to: &str| std::fs::write(&at, format!("{prefix}{to}")).unwrap();
        if own.is_some() {
            point(&text(&root.join(target)));
            assert!(
                machine.catalog().folder(&text(&top), true).is_ok(),
                "{what}"
            );
        }
        let up = "../".repeat(at.strip_prefix(root).unwrap().components().count());
        for (way, to) in [
            ("a path", text(&outside.join(target))),
            ("`..`", format!("{up}outside/{target}")),
            ("a link", text(&root.join("away").join(target))),
            // To one who folds the path first, this is the right one.
            (
                "a link, then `..`",
                format!("{}/../{target}", root.join("step").display()),
            ),
            ("a link back", text(&root.join("here").join(target))),
            ("out and back", format!("{up}outside/../root/{target}")),
        ] {
            point(&to);
            let what = format!("{what} by {way}");
            // Only a listing reads this one, to find worktrees.
            let harmless = at.ends_with("gitdir");
            let before = contents(&outside);
            let read = opened(&outside, || {
                for (path, observe) in [(&top, true), (&top, false), (&top.join("inner"), false)] {
                    let state = machine.catalog().folder(&text(path), observe);
                    if harmless {
                        assert!(state.is_ok(), "{what}: {state:?}");
                    } else {
                        assert_eq!(state, Err(WorkspaceRefusal::LinkedGit), "{what}");
                    }
                }
                let clones = machine.catalog().clones().clones;
                let listed = clones.iter().flat_map(|clone| {
                    let linked = clone.checkouts.iter().map(|linked| &linked.path);
                    linked.chain([&clone.path])
                });
                let listed: Vec<_> = listed.collect();
                assert_eq!(listed.contains(&&text(&top)), harmless, "{what}");
                assert!(listed.iter().all(|path| path.starts_with(&text(root))));
                // The older list of folders reads the same pointers.
                let folders = machine.catalog().discover().workspaces;
                let folder = folders.iter().find(|folder| folder.path == text(&top));
                let head = folder.and_then(|folder| Some(&folder.repo.as_ref()?.head));
                if !harmless && [&plak, &root.join("side")].contains(&&top) {
                    assert_eq!(head, Some(&RepositoryHead::Unavailable), "{what}");
                }
                let target = machine.catalog().clone_target(&repository).unwrap();
                assert_eq!(target.exists, top == plak, "{what}");
                let again = clone::clone_repository(&repository, &plak);
                assert_eq!(again.is_err(), top == plak, "{what}");
            });
            assert_eq!(read, Vec::<PathBuf>::new(), "{what}");
            assert_eq!(contents(&outside), before, "{what}");
        }
        std::fs::remove_file(&at).unwrap();
        std::fs::rename(&aside, &at).unwrap();
    }
}

/// git drops line ends from its pointers and jj nothing, so anything else at
/// the end is part of the path they open.
#[test]
fn a_pointer_ends_where_the_tool_that_reads_it_ends_it() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    let side = machine.root.join("side");
    git(&main, &["worktree", "add", "-q", "--detach", "../side"]);
    let mut pointers = vec![
        (side.join(".git"), side.clone(), true),
        (
            main.join(".git/worktrees/side/commondir"),
            side.clone(),
            true,
        ),
    ];
    if jj_available() {
        let remote = text(&machine.remote);
        jj_in(&machine.root, &["git", "clone", &remote, "jj"]);
        let (jj, side) = (machine.root.join("jj"), machine.root.join("jj-side"));
        jj_in(&jj, &["workspace", "add", &text(&side)]);
        pointers.push((side.join(".jj/repo"), side, false));
        pointers.push((jj.join(".jj/repo/store/git_target"), jj, false));
    }
    for (at, top, git) in pointers {
        let own = std::fs::read_to_string(&at).unwrap();
        for (end, fits) in [("", true), ("\r\n\n", git), (" \n", false), ("\t", false)] {
            std::fs::write(&at, format!("{}{end}", own.trim_end())).unwrap();
            let found = main_folder(&machine, &top).map(drop);
            let want = fits.then_some(()).ok_or(WorkspaceRefusal::LinkedGit);
            assert_eq!(found, want, "{} and {end:?}", at.display());
        }
        std::fs::write(&at, own).unwrap();
    }
}

/// git and jj also keep lists of files beside each list, and open whatever a
/// name there leads to.
#[test]
fn a_list_that_names_a_file_elsewhere_is_refused() {
    let machine = Machine::new();
    let refused = |top: &Path, change: &dyn Fn()| {
        assert_eq!(main_folder(&machine, top), Ok(Some(text(top))));
        change();
        let state = main_folder(&machine, top);
        assert_eq!(state, Err(WorkspaceRefusal::LinkedGit));
    };
    let remote = text(&machine.remote);
    git(
        &machine.root,
        &["clone", "-q", "--ref-format=reftable", &remote, "tables"],
    );
    let tables = machine.root.join("tables");
    refused(&tables, &|| {
        let list = tables.join(".git/reftable/tables.list");
        let own = std::fs::read_to_string(&list).unwrap();
        std::fs::write(&list, format!("{own}../../../table.ref\n")).unwrap();
    });
    // git reads all of a list, so one too long to check is refused as well.
    let list = tables.join(".git/reftable/tables.list");
    let padding = "\n".repeat(16 << 20);
    std::fs::write(&list, format!("{padding}../../../table.ref\n")).unwrap();
    let state = main_folder(&machine, &tables);
    assert_eq!(state, Err(WorkspaceRefusal::UncheckedGit));

    let packed = machine.clone_to("packed");
    git(&packed, &["repack", "-a", "-d", "-q"]);
    git(&packed, &["multi-pack-index", "write"]);
    let list = packed.join(".git/objects/pack/multi-pack-index");
    let own = std::fs::read(&list).unwrap();
    let mut changed = own.clone();
    let name = own.windows(5).position(|bytes| bytes == b"pack-").unwrap();
    changed[name..name + 3].copy_from_slice(b"../");
    let replace = |list: &Path, with: &[u8]| {
        let _ = std::fs::remove_file(list);
        std::fs::write(list, with).unwrap();
    };
    refused(&packed, &|| replace(&list, &changed));
    replace(&list, &own);
    refused(&packed, &|| {
        let parts = list.with_extension("d");
        std::fs::create_dir(&parts).unwrap();
        std::fs::write(parts.join("multi-pack-index-1.midx"), &changed).unwrap();
    });

    if jj_available() {
        jj_in(&machine.root, &["git", "clone", &remote, "jj"]);
        let jj = machine.root.join("jj");
        refused(&jj, &|| {
            let table = [&[9, 0, 0, 0][..], b"../../out", &[0; 8]].concat();
            std::fs::write(jj.join(".jj/repo/store/extra/table"), table).unwrap();
        });
    }
}

/// git looks at the file of each name in its index, also when it could not
/// have put the name there.
#[test]
fn an_index_that_names_a_file_elsewhere_gives_no_count() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    let (own, other) = ("-1/-2/away/file", "../../away/file");
    let absolute = "/no/where/afile";
    std::fs::create_dir_all(main.join("-1/-2/away")).unwrap();
    commit(&main, own);
    let away = machine.root.with_file_name("away");
    std::fs::create_dir(&away).unwrap();
    std::fs::write(away.join("file"), other).unwrap();
    let count = || {
        let state = machine.catalog().folder(&text(&main), true).unwrap();
        state.uncommitted
    };
    assert_eq!(count(), Some(0));
    let index = main.join(".git/index");
    let bytes = std::fs::read(&index).unwrap();
    let name = bytes
        .windows(own.len())
        .position(|name| name == own.as_bytes());
    let name = name.unwrap();
    for other in [other, absolute] {
        let mut bytes = bytes.clone();
        bytes[name..name + own.len()].copy_from_slice(other.as_bytes());
        std::fs::write(&index, bytes).unwrap();
        let read = opened(&away, || assert_eq!(count(), None, "{other}"));
        assert_eq!(read, Vec::<PathBuf>::new());
    }
}

/// Links, and repositories inside a checkout, lead no read out either.
#[test]
fn no_read_follows_a_link_out_of_the_roots() {
    use WorkspaceRefusal::LinkedGit;
    let machine = Machine::new();
    let outside = machine.outside();
    for folder in ["workspaces/c1", ".git/worktrees/topic"] {
        std::fs::create_dir_all(outside.join(folder)).unwrap();
    }
    std::fs::write(outside.join("workspaces/c1/file"), "").unwrap();
    let away = outside.join(".git");
    // The filesystem has to record what the test asks about.
    let entry = outside.join("workspaces/c1/file");
    assert_eq!(
        opened(&outside, || drop(std::fs::read(&entry))),
        std::slice::from_ref(&entry)
    );

    let link = |to: &Path, at: PathBuf| {
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(to, at).unwrap();
    };
    let point = |at: &Path| {
        std::fs::create_dir_all(at).unwrap();
        std::fs::write(at.join("file"), "").unwrap();
        std::fs::write(at.join(".git"), format!("gitdir: {}\n", away.display())).unwrap();
    };
    // Reads `top`, and its folder `inner` as a session's folder is.
    let check = |what: &str,
                 top: &Path,
                 listed: bool,
                 change: &dyn Fn(),
                 want: Result<(), WorkspaceRefusal>| {
        let inner = top.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        let known = machine.catalog().folder(&text(top), true).unwrap();
        change();
        let read = opened(&outside, || {
            for (path, observe) in [(top, true), (top, false), (&inner, false)] {
                let state = machine.catalog().folder(&text(path), observe);
                assert_eq!(
                    state.as_ref().map(|state| &state.main),
                    want.as_ref().map(|()| &known.main),
                    "{what}"
                );
            }
            let clones = machine.catalog().clones().clones;
            assert_eq!(
                clones.iter().any(|clone| clone.path == text(top)),
                listed,
                "{what}"
            );
            assert!(
                clones.iter().all(|clone| clone.checkouts.is_empty()),
                "{what}"
            );
        });
        assert_eq!(read, Vec::<PathBuf>::new(), "{what}");
    };
    let mut fresh = 0;
    let mut clone = || {
        fresh += 1;
        machine.clone_to(&format!("plak-{fresh}"))
    };
    let main = clone();
    check(
        "a `.git` link",
        &main,
        false,
        &|| {
            std::fs::remove_dir_all(main.join(".git")).unwrap();
            link(&away, main.join(".git"));
        },
        Err(LinkedGit),
    );
    let main = clone();
    check(
        "a `.git` file",
        &main,
        false,
        &|| {
            std::fs::remove_dir_all(main.join(".git")).unwrap();
            point(&main);
        },
        Err(LinkedGit),
    );
    for name in ["worktrees", "config", "HEAD", "refs", "objects"] {
        let main = clone();
        let at = main.join(".git").join(name);
        check(
            name,
            &main,
            false,
            &|| {
                let _ = std::fs::rename(&at, main.join("aside"));
                link(&away.join(name), at.clone());
            },
            Err(LinkedGit),
        );
    }
    let main = clone();
    check(
        "a `.jj` link",
        &main,
        false,
        &|| link(&outside, main.join(".jj")),
        Err(LinkedGit),
    );
    let main = clone();
    check(
        "Plak's own folder",
        &main,
        true,
        &|| link(&outside, main.join(".plak")),
        Ok(()),
    );
    let main = clone();
    check(
        "a repository inside",
        &main,
        true,
        &|| point(&main.join("part")),
        Ok(()),
    );
    let main = clone();
    check(
        "a link inside",
        &main,
        true,
        &|| link(&away, main.join("part/.git")),
        Ok(()),
    );
    let main = clone();
    check(
        "a submodule",
        &main,
        true,
        &|| {
            let head = git(&main, &["rev-parse", "HEAD"]);
            git(
                &main,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{head},part"),
                ],
            );
            point(&main.join("part"));
        },
        Ok(()),
    );
    if !jj_available() {
        return;
    }
    jj_in(
        machine.home.path(),
        &[
            "git",
            "clone",
            "--no-colocate",
            &text(&machine.remote),
            "jj",
        ],
    );
    std::fs::rename(machine.home.path().join("jj/.jj"), outside.join(".jj")).unwrap();
    let main = clone();
    check(
        "a `.jj` link to a repository",
        &main,
        false,
        &|| link(&outside.join(".jj"), main.join(".jj")),
        Err(LinkedGit),
    );
    // A link below `.jj`, of a workspace and of the clone it came from.
    let main = machine.root.join("linked");
    let side = machine.root.join("linked-side");
    jj_in(
        &machine.root,
        &[
            "git",
            "clone",
            "--no-colocate",
            &text(&machine.remote),
            "linked",
        ],
    );
    jj_in(&main, &["workspace", "add", &text(&side)]);
    for (top, at) in [(&side, "working_copy"), (&main, "repo/op_heads")] {
        let away = outside.join(at.replace('/', "-"));
        let at = top.join(".jj").join(at);
        let change = || link_away(&at, &away);
        check(&text(&at), top, false, &change, Err(LinkedGit));
    }
    // jj opens a `.git` beside its own files.
    for (name, option) in [("hidden", "--no-colocate"), ("shown", "--colocate")] {
        jj_in(
            &machine.root,
            &["git", "clone", option, &text(&machine.remote), name],
        );
        let main = machine.root.join(name);
        let side = machine.root.join(format!("{name}-side"));
        jj_in(&main, &["workspace", "add", &text(&side)]);
        check(
            name,
            &side,
            false,
            &|| {
                let _ = std::fs::remove_file(side.join(".git"));
                point(&side);
            },
            Err(LinkedGit),
        );
    }
    let main = machine.root.join("hidden");
    check(
        "a `.git` link beside `.jj`",
        &main,
        false,
        &|| link(&away, main.join(".git")),
        Err(LinkedGit),
    );
    let main = machine.root.join("shown");
    check(
        "jj with a repository inside",
        &main,
        true,
        &|| point(&main.join("part")),
        Ok(()),
    );
}

/// A root may be a checkout itself, and nobody asked about that one.
#[test]
fn a_clone_reads_nothing_of_the_root_it_goes_to() {
    let machine = Machine::new();
    let outside = machine.outside();
    std::os::unix::fs::symlink(outside.join(".git"), machine.root.join(".git")).unwrap();
    let source = format!("file://{}", machine.remote.display());
    let source = Repository::parse(&source).unwrap();
    let path = machine.root.join("plak");
    let read = opened(&outside, || {
        clone::clone_repository(&source, &path).unwrap();
    });
    assert_eq!(read, Vec::<PathBuf>::new());
    assert_eq!(main_folder(&machine, &path), Ok(Some(text(&path))));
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
    // git alone would still say that this is the clone it was.
    std::os::unix::fs::symlink(machine.home.path(), main.join(".jj")).unwrap();
    assert_eq!(catalog.clone_target(&repository), Ok(target(true)), "jj");
    std::fs::remove_file(main.join(".jj")).unwrap();
    for (name, at) in [
        ("the marker", marker),
        ("the configuration", main.join(".git/config")),
        ("the git directory", main.join(".git")),
        ("the clone", main.clone()),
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

/// A listing goes by what an ordinary clone's settings say. git itself is
/// asked before anything else is read of a folder.
#[test]
fn a_folder_git_cannot_read_is_listed_but_not_used() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    git(&main, &["config", "core.compression", "none"]);
    let clones = machine.catalog().clones().clones;
    assert_eq!(clones[0].path, text(&main));
    let refused = Err(WorkspaceRefusal::NoCheckout);
    assert_eq!(main_folder(&machine, &main), refused);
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
