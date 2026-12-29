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
    // What a runner that stopped partway left.
    std::fs::create_dir_all(root.path().join(".plak-clone-plak/plak/.git")).unwrap();
    clone_repository(&repository, &path).unwrap();
    assert_eq!(names(root.path()), ["plak", "plak.git"]);
    assert_eq!(std::fs::read(path.join("SEED.txt")).unwrap(), b"seed\n");
    let remotes = super::super::folder::remotes(&path.join(".git/config"));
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
    assert!(error.detail.contains("missing.git"), "{error}");
    assert!(
        error
            .detail
            .contains("does not appear to be a git repository"),
        "{error}"
    );
    assert_eq!(names(root.path()), ["plak.git"]);
}

#[test]
fn a_clone_that_stops_partway_leaves_nothing() {
    let (root, repository) = root();
    // An object is a pipe, so git waits in the middle of the clone until the
    // pipe is written, and then finds the object broken.
    let objects = root.path().join("plak.git/objects");
    let object = Command::new("git")
        .args(["rev-parse", "HEAD^{tree}"])
        .current_dir(root.path().join("plak.git"))
        .output()
        .unwrap();
    let object = String::from_utf8(object.stdout).unwrap();
    let file = objects.join(&object[..2]).join(object[2..].trim());
    std::fs::remove_file(&file).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&file)
            .status()
            .unwrap()
            .success()
    );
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
        assert_eq!(during, [".plak-clone-plak", "plak.git"]);
    });
    assert_eq!(names(root.path()), ["plak.git"]);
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
    let command = command(&repository, Path::new("/"), &PathBuf::from("/root/plak"));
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
    let local = super::command(&local, Path::new("/"), &PathBuf::from("/root/plak"));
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

#[test]
fn an_error_never_repeats_a_token_the_machine_configured() {
    // git repeats a setting it cannot read, address and all.
    let (root, repository) = root();
    let configured = Command::new("git")
        .args([
            "config",
            "uploadpack.allowFilter",
            "https://x:gho_secret@h/r",
        ])
        .current_dir(root.path().join("plak.git"))
        .status()
        .unwrap();
    assert!(configured.success());
    let error = clone_repository(&repository, &root.path().join("plak")).unwrap_err();
    assert!(error.detail.contains("https://h/r"), "{error}");
    assert!(!error.detail.contains("gho_secret"), "{error}");

    assert_eq!(
        without_user_information(
            "fatal: unable to access 'https://x:gho_secret@github.com/a/b.git/': (403) \
             see https://docs.github.com/a@b and ssh://git@host/x"
        ),
        "fatal: unable to access 'https://github.com/a/b.git/': (403) \
         see https://docs.github.com/a@b and ssh://host/x"
    );
}
