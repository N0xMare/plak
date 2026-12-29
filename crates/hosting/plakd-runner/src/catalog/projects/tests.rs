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

/// A repository's own files can name files outside the roots. Neither what
/// those hold nor what git makes of them is answered.
#[test]
fn a_repository_that_points_out_of_the_roots_answers_nothing_from_there() {
    let machine = Machine::new();
    let main = machine.clone_to("plak");
    let outside = machine.home.path().canonicalize().unwrap().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let origin = "https://github.com/N0xMare/plak";
    git(&main, &["remote", "set-url", "origin", origin]);
    let folder = || machine.catalog().folder(&text(&main), true).unwrap();
    let known = folder();
    assert_eq!(
        (known.uncommitted, known.branch.as_deref()),
        (Some(0), Some("main"))
    );
    assert!(known.remote.is_some());

    let config = main.join(".git/config");
    let own = std::fs::read_to_string(&config).unwrap();
    std::fs::write(outside.join("ignore"), "guess\n").unwrap();
    let secret = outside.join("config");
    std::fs::write(
        &secret,
        format!("{own}[remote \"secret\"]\n\turl = https://example.com/secret/r\n"),
    )
    .unwrap();
    let blank = |what: &str, state: FolderState| {
        assert_eq!(
            (state.branch, state.uncommitted, state.remote),
            (None, None, None),
            "{what}"
        );
        assert_eq!(state.main, Some(text(&main)), "{what}");
    };
    std::fs::write(main.join("guess"), "").unwrap();
    let named = [remote("origin", origin)];
    for added in [
        format!("[include]\n\tpath = {}\n", secret.display()),
        "[include]\n\tpath = ../../../outside/config\n".to_owned(),
        format!("[includeIf \"gitdir:/\"]\n\tpath = {}\n", secret.display()),
        format!(
            "[core]\n\texcludesFile = {}\n",
            outside.join("ignore").display()
        ),
        format!("[core]\n\tattributesFile = {}\n", secret.display()),
        // git starts these two at the top folder, not at the configuration.
        "[core]\n\texcludesFile = ../../outside/ignore\n".to_owned(),
        "[core]\n\tattributesFile = ../../outside/ignore\n".to_owned(),
        format!("[core]\n\tworktree = {}\n", outside.display()),
    ] {
        std::fs::write(&config, format!("{own}{added}")).unwrap();
        let state = folder();
        assert_eq!(state.remotes, named, "{added}");
        blank(&added, state);
    }
    std::fs::write(&config, &own).unwrap();
    for name in ["info/exclude", "commondir", "refs/remotes/secret"] {
        let path = main.join(".git").join(name);
        let kept = std::fs::read(&path);
        let _ = std::fs::remove_file(&path);
        std::os::unix::fs::symlink(&secret, &path).unwrap();
        blank(name, folder());
        std::fs::remove_file(&path).unwrap();
        if let Ok(kept) = kept {
            std::fs::write(&path, kept).unwrap();
        }
    }
    std::fs::write(main.join(".git/commondir"), text(&machine.remote)).unwrap();
    blank("a commondir file", folder());
    std::fs::remove_file(main.join(".git/commondir")).unwrap();

    // Read as text this pointer names the clone beside it. git enters the
    // link first, and turns back into another one outside.
    let odd = machine.root.join("odd");
    std::fs::create_dir_all(outside.join("hop")).unwrap();
    machine.clone_to("odd/plak");
    let remote_path = text(&machine.remote);
    git(&outside, &["clone", "--quiet", &remote_path, "plak"]);
    std::os::unix::fs::symlink(outside.join("hop"), odd.join("hop")).unwrap();
    std::fs::write(odd.join(".git"), "gitdir: hop/../plak/.git\n").unwrap();
    let state = machine.catalog().folder(&text(&odd), true).unwrap();
    assert_eq!(
        (state.branch, state.uncommitted, state.remote),
        (None, None, None)
    );

    // What stays inside is followed.
    let shared = main.join("shared");
    let excludes = format!("[core]\n\texcludesFile = {}\n", shared.display());
    std::fs::write(&shared, excludes).unwrap();
    std::fs::write(&config, format!("{own}[include]\n\tpath = ../shared\n")).unwrap();
    std::os::unix::fs::symlink(main.join("shared"), main.join(".git/hooks/pre-push")).unwrap();
    assert_eq!(folder().uncommitted, Some(2));

    std::fs::remove_file(&config).unwrap();
    std::os::unix::fs::symlink(&secret, &config).unwrap();
    let state = folder();
    assert_eq!(state.remotes, []);
    blank("a linked config", state);
    let clones = machine.catalog().clones().clones;
    let listed = clones.iter().find(|clone| clone.path == text(&main));
    assert_eq!(listed.unwrap().remotes, []);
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
