use plakous_test_support::vcs::git_repo;

use super::*;

/// A root with the bare repository `plak.git` in it.
fn root() -> (tempfile::TempDir, Repository) {
    let root = tempfile::tempdir().unwrap();
    let seed = git_repo();
    let made = Command::new("git")
        .args(["clone", "--quiet", "--bare"])
        .arg(seed.path())
        .arg(root.path().join("plak.git"))
        .status()
        .unwrap();
    assert!(made.success());
    let address = format!("file://{}/plak.git", root.path().display());
    (root, Repository::parse(&address).unwrap())
}

fn names(root: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[test]
fn a_clone_arrives_whole_and_a_repeated_one_finds_it() {
    let (root, repository) = root();
    let path = root.path().join("plak");
    // An empty folder is no obstacle.
    std::fs::create_dir(&path).unwrap();
    clone_repository(&repository, &path).unwrap();
    assert_eq!(names(root.path()), ["plak", "plak.git"]);
    assert_eq!(std::fs::read(path.join("SEED.txt")).unwrap(), b"seed\n");
    let roots = [root.path().canonicalize().unwrap()];
    let checkout = contained::checkout(&roots, &roots[0].join("plak"));
    let remotes = checkout.unwrap().unwrap().remotes;
    assert_eq!(
        (remotes[0].name.as_str(), &remotes[0].repository),
        ("origin", &repository)
    );

    std::fs::write(path.join("SEED.txt"), "edited").unwrap();
    clone_repository(&repository, &path).unwrap();
    assert_eq!(std::fs::read(path.join("SEED.txt")).unwrap(), b"edited");
}

#[test]
fn sessions_that_start_together_clone_once() {
    let (root, repository) = root();
    let path = root.path().join("plak");
    std::thread::scope(|scope| {
        let runs = [(); 4].map(|()| scope.spawn(|| clone_repository(&repository, &path)));
        for run in runs {
            run.join().unwrap().unwrap();
        }
    });
    assert_eq!(names(root.path()), ["plak", "plak.git"]);
}

#[test]
fn a_failed_clone_says_why_and_leaves_nothing() {
    let (root, _) = root();
    let missing = format!("file://{}/missing.git", root.path().display());
    let missing = Repository::parse(&missing).unwrap();
    let error = clone_repository(&missing, &root.path().join("missing")).unwrap_err();
    let expected = format!(
        "{} could not be cloned: there is no such repository, or this machine's login cannot see it",
        missing.as_str()
    );
    assert_eq!(error.detail, expected);
    assert_eq!(names(root.path()), ["plak.git"]);
}

/// Puts a pipe in place of an object of `plak.git`, so git waits in the
/// middle of a clone until the pipe is written. Answers the pipe and where
/// the object is now.
fn stall(root: &Path) -> (PathBuf, PathBuf) {
    let bare = root.join("plak.git");
    let object = Command::new("git")
        .args(["rev-parse", "HEAD^{tree}"])
        .current_dir(&bare)
        .output()
        .unwrap();
    let object = String::from_utf8(object.stdout).unwrap();
    let file = bare
        .join("objects")
        .join(&object[..2])
        .join(object[2..].trim());
    let aside = bare.join("aside");
    std::fs::rename(&file, &aside).unwrap();
    let made = Command::new("mkfifo").arg(&file).status().unwrap();
    assert!(made.success());
    (file, aside)
}

#[test]
fn a_clone_that_stops_partway_leaves_nothing() {
    let (root, repository) = root();
    let (file, _) = stall(root.path());
    let broken = root.path().join("plak.git/broken");
    std::fs::write(&broken, "broken").unwrap();
    std::thread::scope(|scope| {
        let clone = scope.spawn(|| clone_repository(&repository, &root.path().join("plak")));
        // Opens once git has opened the other end.
        let pipe = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        // A runner killed now leaves no folder that looks like a clone.
        let during = names(root.path());
        std::fs::rename(&broken, &file).unwrap();
        drop(pipe);
        clone.join().unwrap().unwrap_err();
        assert!(during[0].starts_with(".plak-clone-"), "{during:?}");
        assert_eq!(during[1..], ["plak.git"]);
    });
    assert_eq!(names(root.path()), ["plak.git"]);
}

/// The clone that is killed runs in this test's own binary.
#[test]
fn a_clone_is_made_after_a_runner_was_killed_during_one() {
    const ROOT: &str = "PLAK_TEST_KILLED_CLONE";
    let address = |root: &Path| format!("file://{}/plak.git", root.display());
    if let Some(root) = std::env::var_os(ROOT) {
        let root = Path::new(&root);
        let repository = Repository::parse(&address(root)).unwrap();
        let _ = clone_repository(&repository, &root.join("plak"));
        return;
    }
    let (root, repository) = root();
    let (file, aside) = stall(root.path());
    let test = "workspace::occupancy_vcs::clone::tests::\
                a_clone_is_made_after_a_runner_was_killed_during_one";
    let mut runner = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env(ROOT, root.path())
        .spawn()
        .unwrap();
    let pipe = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
    runner.kill().unwrap();
    runner.wait().unwrap();
    let left = names(root.path());
    assert_eq!(left[1..], ["plak.git"], "{left:?}");
    std::fs::rename(&aside, &file).unwrap();
    drop(pipe);
    clone_repository(&repository, &root.path().join("plak")).unwrap();
    assert!(cloned_before(&repository, &root.path().join("plak")));
    // What the killed one left is hidden, and nobody else's to remove.
    assert_eq!(names(root.path()), [left[0].as_str(), "plak", "plak.git"]);
}

#[test]
fn what_is_already_there_is_kept() {
    let (root, repository) = root();
    let path = root.path().join("plak");
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("mine"), "mine").unwrap();
    let error = clone_repository(&repository, &path).unwrap_err();
    assert!(error.detail.contains("already there"), "{error}");
    assert_eq!(names(&path), ["mine"]);

    let link = root.path().join("elsewhere");
    std::fs::rename(&path, &link).unwrap();
    std::os::unix::fs::symlink(&link, &path).unwrap();
    clone_repository(&repository, &path).unwrap_err();
    assert_eq!(names(&link), ["mine"]);
    assert_eq!(names(root.path()), ["elsewhere", "plak", "plak.git"]);
}

#[test]
fn git_gets_no_prompt_no_other_transport_and_the_address_as_an_operand() {
    let repository = Repository::parse("https://github.com/N0xMare/plak").unwrap();
    let command = command(&repository, Path::new("/root/plak"));
    let args = command
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        args[args.len() - 3..],
        ["--", "https://github.com/N0xMare/plak", "/root/plak"]
    );
    assert!(args.contains(&"protocol.allow=never"));
    // The machine may rewrite one of these into the other, never to a file.
    assert!(args.contains(&"protocol.https.allow=always"));
    assert!(args.contains(&"protocol.ssh.allow=always"));
    assert!(!args.contains(&"protocol.file.allow=always"));
    let local = Repository::parse("file:///srv/plak").unwrap();
    let local = super::command(&local, Path::new("/root/plak"));
    let allowed = local
        .get_args()
        .filter(|arg| arg.to_str().unwrap().ends_with("allow=always"));
    assert_eq!(allowed.collect::<Vec<_>>(), ["protocol.file.allow=always"]);
    assert!(args.contains(&"core.hooksPath=/dev/null"));
    let set = |name: &str| {
        command
            .get_envs()
            .find(|(key, _)| *key == name)
            .and_then(|(_, value)| value?.to_str())
            .unwrap()
    };
    assert_eq!(set("GIT_TERMINAL_PROMPT"), "0");
    assert!(set("GIT_SSH_COMMAND").ends_with(" -o BatchMode=yes"));
}

/// A folder Plak did not make is the user's, whatever it is called.
#[test]
fn a_clone_removes_nothing_it_did_not_make() {
    let (root, repository) = root();
    let lookalike = root.path().join(".plak-clone-plak");
    for kept in ["notes", "plak/notes"] {
        let kept = lookalike.join(kept);
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(kept, "mine").unwrap();
    }
    let kept = || {
        assert_eq!(names(&lookalike), ["notes", "plak"]);
        assert_eq!(names(&lookalike.join("plak")), ["notes"]);
    };
    clone_repository(&repository, &root.path().join("plak")).unwrap();
    kept();
    // Nor does a repeated one, or one that fails.
    clone_repository(&repository, &root.path().join("plak")).unwrap();
    std::fs::remove_dir_all(root.path().join("plak")).unwrap();
    std::fs::rename(root.path().join("plak.git"), root.path().join("gone")).unwrap();
    clone_repository(&repository, &root.path().join("plak")).unwrap_err();
    kept();
    assert_eq!(names(root.path()), [".plak-clone-plak", "gone"]);
}

#[test]
fn a_clone_whose_remote_changed_is_not_the_repositorys_any_more() {
    let (root, repository) = root();
    let path = root.path().join("plak");
    clone_repository(&repository, &path).unwrap();
    assert!(cloned_before(&repository, &path));
    let config = path.join(".git/config");
    let changed = std::fs::read_to_string(&config)
        .unwrap()
        .replace(repository.as_str(), "https://example.test/elsewhere");
    std::fs::write(&config, &changed).unwrap();
    let error = clone_repository(&repository, &path).unwrap_err();
    assert!(error.detail.contains("already there"), "{error}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), changed);
}

#[test]
fn a_clone_that_has_no_checkout_any_more_is_not_reused() {
    let (root, repository) = root();
    let path = root.path().join("plak");
    clone_repository(&repository, &path).unwrap();
    let config = path.join(".git/config");
    let own = std::fs::read_to_string(&config).unwrap();
    for added in ["bare = true", "worktree = ../../other"] {
        std::fs::write(&config, format!("{own}[core]\n\t{added}\n")).unwrap();
        let error = clone_repository(&repository, &path).unwrap_err();
        assert!(error.detail.contains("already there"), "{added}: {error}");
    }
    std::fs::write(&config, own).unwrap();
    clone_repository(&repository, &path).unwrap();
}

/// The mark is in the git directory, which a worktree shares with its clone.
#[test]
fn a_worktree_of_a_clone_inside_it_is_not_that_clone() {
    let (root, repository) = root();
    let path = root.path().join("plak");
    clone_repository(&repository, &path).unwrap();
    let inner = root.path().join("inner");
    std::fs::rename(&path, &inner).unwrap();
    let added = Command::new("git")
        .args(["worktree", "add", "-q", "--detach", "../plak"])
        .current_dir(&inner)
        .status()
        .unwrap();
    assert!(added.success());
    std::fs::rename(&inner, path.join("inner")).unwrap();
    std::fs::write(path.join(".git"), "gitdir: inner/.git/worktrees/plak\n").unwrap();
    assert!(!cloned_before(&repository, &path));
}

/// git repeats a setting it cannot read, whatever it holds.
#[test]
fn a_failed_clone_never_repeats_what_git_said() {
    let (root, repository) = root();
    for secret in [
        "https://x:gho_secret@h/r",
        "https://x:it's_secret@h/r",
        "a secret of its own",
    ] {
        let configured = Command::new("git")
            .args(["config", "uploadpack.allowFilter", secret])
            .current_dir(root.path().join("plak.git"))
            .status()
            .unwrap();
        assert!(configured.success());
        let error = clone_repository(&repository, &root.path().join("plak")).unwrap_err();
        let expected = format!(
            "{} could not be cloned: git failed; run `git clone` there to see why",
            repository.as_str()
        );
        assert_eq!(error.detail, expected);
    }
}

#[test]
fn a_failed_clone_tells_the_kind_of_failure() {
    for (said, told) in [
        (
            "remote: Repository not found.\nfatal: repository 'https://github.com/a/b/' not found",
            "no such repository",
        ),
        (
            "ERROR: Repository not found.\nfatal: Could not read from remote repository.",
            "no such repository",
        ),
        (
            "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
            "no login",
        ),
        (
            "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.",
            "no login",
        ),
        (
            "fatal: unable to access 'https://h/r/': The requested URL returned error: 403",
            "no login",
        ),
        (
            "Host key verification failed.\nfatal: Could not read from remote repository.",
            "does not know the SSH key",
        ),
        (
            "fatal: unable to access 'https://h/r/': Could not resolve host: h",
            "could not be reached",
        ),
        (
            "ssh: connect to host h port 22: Connection refused",
            "could not be reached",
        ),
        (
            "fatal: write error: No space left on device",
            "disk is full",
        ),
        ("fatal: transport 'http' not allowed", "does not allow"),
        ("fatal: early EOF", "git failed"),
    ] {
        assert!(why(said).contains(told), "{said}: {}", why(said));
    }
}
