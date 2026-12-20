use std::sync::{Arc, Barrier};

use super::*;

const RACE_HOME: &str = "PLAK_TEST_HOST_ID_RACE_HOME";
const RACE_CHILD: &str = "home::tests::host_id_race_child";

#[test]
fn runner_state_identity_stays_in_the_open_directory() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("runner");
    let moved = root.path().join("moved");
    let directory = private_directory(&home, &home).unwrap();
    std::fs::rename(&home, &moved).unwrap();
    std::os::unix::fs::symlink(root.path(), &home).unwrap();
    stage_and_link(&directory, "runner-id", b"id").unwrap();
    assert!(!root.path().join("runner-id").exists());
    assert_eq!(std::fs::read(moved.join("runner-id")).unwrap(), b"id");
    assert_eq!(moved.read_dir().unwrap().count(), 1);
}

/// The second process of the race: waits for the go file, then makes or
/// reads the home's host id and prints it.
#[test]
#[ignore = "process child entrypoint used only by the host-id race"]
fn host_id_race_child() {
    let Some(home) = std::env::var_os(RACE_HOME).map(PathBuf::from) else {
        return;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !home.join("go").exists() && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    let id = host_id(&home).unwrap();
    println!("host-id={id}");
}

/// First uses racing on a fresh home, in threads and in a second process,
/// all succeed and all return the one id the file holds, leaving no staged
/// file behind.
#[test]
fn racing_first_uses_agree_on_one_host_id() {
    const THREADS: usize = 16;
    for _ in 0..20 {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                RACE_CHILD,
                "--nocapture",
                "--test-threads=1",
            ])
            .env(RACE_HOME, &home)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let start = Arc::new(Barrier::new(THREADS + 1));
        let racers: Vec<_> = (0..THREADS)
            .map(|_| {
                let (start, home) = (Arc::clone(&start), home.clone());
                std::thread::spawn(move || {
                    start.wait();
                    host_id(&home)
                })
            })
            .collect();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("go"), "").unwrap();
        start.wait();
        let mut ids: Vec<String> = racers
            .into_iter()
            .map(|racer| racer.join().unwrap().expect("no first use is refused"))
            .collect();
        let output = child.wait_with_output().unwrap();
        let printed = String::from_utf8(output.stdout).unwrap();
        let complaint = format!("{printed}{}", String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success(), "{complaint}");
        ids.push(
            printed
                .split("host-id=")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .unwrap_or_else(|| panic!("the second process printed no id: {complaint}"))
                .to_owned(),
        );
        let file = std::fs::read_to_string(home.join("host-id")).unwrap();
        assert!(ids.iter().all(|id| *id == file.trim()), "{ids:?} != {file}");
        let staged: Vec<_> = std::fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with(".host-id"))
            .collect();
        assert!(staged.is_empty(), "{staged:?}");
    }
}

/// A directory another user owns is never taken for a private one, even
/// where its mode could not be changed anyway.
#[test]
fn another_users_directory_is_never_private() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let path = Path::new("/usr");
    let refused = private_directory(path, path).unwrap_err();
    assert!(
        refused.to_string().contains("belongs to another user"),
        "{refused}"
    );
}

#[test]
fn runner_state_config_defaults_only_when_missing() {
    let root = tempfile::tempdir().unwrap();
    let home = RunnerHome::of(root.path(), &VersionTriple::current("test", "debug"));
    assert_eq!(home.config().unwrap().hosts, Vec::<String>::new());
    assert!(!home.root().exists());
    std::fs::create_dir(home.root()).unwrap();
    assert_eq!(home.config().unwrap().hosts, Vec::<String>::new());
    let host = uuid::Uuid::new_v4().to_string();
    let target = root.path().join("target");
    std::fs::write(&target, format!("hosts = ['{host}']")).unwrap();
    std::os::unix::fs::symlink(target, home.config_path()).unwrap();
    assert!(home.config().is_err());
    assert!(home.allow(&host, None).is_err());
}

#[test]
fn an_invalid_runner_toml_names_where_without_echoing_the_line() {
    for (text, at) in [
        (
            "roots = [\"/work\"]\n\nhosts = \"sk-secret-value\"\n",
            "line 3, column 9",
        ),
        (
            "roots = [\"/work\"]\npath = \"sk-secret-value\n",
            "line 2, column ",
        ),
    ] {
        let message = parse_config(text).unwrap_err().message().to_owned();
        assert!(message.contains(at), "{message}");
        assert!(!message.contains("sk-secret"), "{message}");
    }
}
