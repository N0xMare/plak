use std::time::{Duration, Instant};

use super::*;
use std::path::Path;

#[test]
fn managed_edge_daemon_is_a_separate_user_service_with_a_clean_environment() {
    let root = tempfile::tempdir().unwrap();
    let home = RunnerHome::of(root.path(), &version());
    let mut daemon = std::process::Command::new("/fixture/plakd");
    daemon
        .args(["runner", "serve"])
        .env_clear()
        .env("HOME", "/fixture/$literal");
    let manager = managed_edge_command(&home, &daemon);
    let args: Vec<_> = manager.as_std().get_args().collect();
    assert_eq!(
        args[..5],
        [
            "--user",
            "--collect",
            "--property=Type=exec",
            "--expand-environment=no",
            "--unit"
        ]
    );
    assert!(args[5].to_str().unwrap().starts_with("plak-edge-runner-"));
    assert_eq!(
        args[6..],
        [
            "--",
            "/usr/bin/env",
            "-i",
            "HOME=/fixture/$literal",
            "/fixture/plakd",
            "runner",
            "serve"
        ]
    );
}

#[test]
fn systemd_run_resolution_prefers_system_locations_including_nixos_then_path() {
    let root = tempfile::tempdir().unwrap();
    let fhs = root.path().join("usr/bin/systemd-run");
    let nixos = root.path().join("run/current-system/sw/bin/systemd-run");
    let extra_dir = root.path().join("custom/bin");
    let extra = extra_dir.join("systemd-run");
    std::fs::create_dir_all(nixos.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&extra_dir).unwrap();
    std::fs::write(&nixos, "#!/bin/sh\n").unwrap();
    std::fs::write(&extra, "#!/bin/sh\n").unwrap();

    // On NixOS (no /usr/bin/systemd-run), picks /run/current-system/sw/bin/systemd-run
    // ahead of PATH entries.
    assert_eq!(
        resolve_systemd_run_in(&[&fhs, &nixos], Some(extra_dir.as_os_str())),
        nixos
    );

    // When no standard system location exists, falls back to PATH.
    std::fs::remove_file(&nixos).unwrap();
    assert_eq!(
        resolve_systemd_run_in(&[&fhs, &nixos], Some(extra_dir.as_os_str())),
        extra
    );

    // When /usr/bin/systemd-run exists, it wins first.
    std::fs::create_dir_all(fhs.parent().unwrap()).unwrap();
    std::fs::write(&fhs, "#!/bin/sh\n").unwrap();
    assert_eq!(
        resolve_systemd_run_in(&[&fhs, &nixos], Some(extra_dir.as_os_str())),
        fhs
    );
}

/// A stand-in login shell: `body` is its whole script, whatever arguments
/// it is given.
fn shell(root: &Path, name: &str, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt as _;
    let path = root.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// A startup file that leaves a job in the background still holds the
/// pipe; the answer comes as soon as the shell exits, and the job is
/// killed with the shell's process group.
#[test]
fn a_background_job_neither_delays_the_answer_nor_outlives_it() {
    let root = tempfile::tempdir().unwrap();
    let pid_file = root.path().join("job.pid");
    let shell = shell(
        root.path(),
        "background",
        &format!(
            "sleep 20 &\necho $! > {}\nprintf %s /opt/tools/bin:/usr/bin",
            pid_file.display()
        ),
    );
    let started = Instant::now();
    let answer = login_shell_answer(&shell, Duration::from_secs(5));
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(answer.as_deref(), Some("/opt/tools/bin:/usr/bin"));
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(pid.trim()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(pid.trim()), "the background job outlived the probe");
}

/// A shell that never answers is given up on at the deadline, with its
/// whole group; a failing or multi-line answer is no answer.
#[test]
fn a_shell_that_hangs_or_fails_gives_no_answer_within_the_deadline() {
    let root = tempfile::tempdir().unwrap();
    let hanging = shell(root.path(), "hanging", "sleep 20 &\nsleep 20");
    let started = Instant::now();
    assert_eq!(
        login_shell_answer(&hanging, Duration::from_millis(300)),
        None
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    let failing = shell(root.path(), "failing", "printf %s /usr/bin; exit 3");
    assert_eq!(login_shell_answer(&failing, Duration::from_secs(5)), None);
    let lines = shell(root.path(), "lines", "printf '/a\\n/b'");
    assert_eq!(login_shell_answer(&lines, Duration::from_secs(5)), None);
}

const REGROUP: &str = "PLAK_TEST_REGROUPING_SHELL";
const REGROUP_CHILD: &str = "machine::tests::regrouping_shell_child";

/// The stand-in shell's body: it moves itself into its parent's process
/// group, out of the one the probe made for it, and never answers.
#[test]
#[ignore = "process child entrypoint used only by the regrouping-shell probe"]
fn regrouping_shell_child() {
    if std::env::var_os(REGROUP).is_none() {
        return;
    }
    let parent = rustix::process::getppid().unwrap();
    let group = rustix::process::getpgid(Some(parent)).unwrap();
    rustix::process::setpgid(None, Some(group)).unwrap();
    std::thread::sleep(Duration::from_secs(20));
}

/// A shell that leaves the probe's process group escapes the group's kill;
/// it is still killed by pid, so the probe returns at its deadline.
#[test]
fn a_shell_that_leaves_its_group_is_still_given_up_on_at_the_deadline() {
    let root = tempfile::tempdir().unwrap();
    let shell = shell(
        root.path(),
        "regrouping",
        &format!(
            "{REGROUP}=1 exec {} --ignored --exact {REGROUP_CHILD} --nocapture --test-threads=1",
            std::env::current_exe().unwrap().display()
        ),
    );
    let started = Instant::now();
    assert_eq!(login_shell_answer(&shell, Duration::from_millis(500)), None);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
}

/// A home whose native sockets fit but whose retention endpoints do not is
/// refused by name before a daemon is started, not left to answer a bridge
/// with a bare refusal.
#[test]
fn an_overlong_retention_endpoint_is_refused_before_a_daemon_starts() {
    // `sockaddr_un`'s path size with its NUL: a path this long is refused.
    const LIMIT: usize = if cfg!(target_os = "macos") { 104 } else { 108 };
    // Only paths are computed, so a short fixed root keeps the budget
    // independent of the platform's TMPDIR.
    let root = Path::new("/plak");
    let probe = root.to_path_buf();
    // A home one directory longer than `probe` whose `longest` path is
    // exactly the limit.
    let padded = |longest: &Path| {
        let padding = LIMIT
            .checked_sub(longest.as_os_str().len() + 1)
            .filter(|padding| *padding > 0)
            .unwrap_or_else(|| panic!("{} leaves no room to pad", longest.display()));
        root.join("h".repeat(padding))
    };

    let paths = padded(&daemon::retention_socket_path(
        &RunnerHome::of(&probe, &version()).build_directory(),
    ));
    let home = RunnerHome::of(&paths, &version());
    let retention = daemon::retention_socket_path(&home.build_directory());
    assert_eq!(retention.as_os_str().len(), LIMIT);
    assert!(daemon::check_socket_path(&home.run_directory().join("s.sock")).is_ok());
    let refused = checked_socket(&home).unwrap_err();
    assert!(refused.message().contains(&retention.display().to_string()));

    let paths = padded(&daemon::retention_socket_path(
        LocalRunnerHome::of(&probe, &version()).retention_directory(),
    ));
    let local = LocalRunnerHome::of(&paths, &version());
    let retention = daemon::retention_socket_path(local.retention_directory());
    assert_eq!(retention.as_os_str().len(), LIMIT);
    assert!(daemon::check_socket_path(&local.socket_path()).is_ok());
    let refused = checked_local_socket(&local).unwrap_err();
    assert!(refused.message().contains(&retention.display().to_string()));
}

/// `connect --stdio`, which a host's ssh runs, bridges only to the machine
/// runner; the home-local runner has a separate per-protocol namespace.
#[test]
fn connect_never_reaches_the_home_local_runner() {
    let home = tempfile::tempdir().unwrap();
    let paths = home.path().to_path_buf();
    let bridged = checked_socket(&RunnerHome::of(&paths, &version())).unwrap();
    let local = LocalRunnerHome::of(&paths, &version());
    assert!(bridged.starts_with(home.path().join("runner").join("builds")));
    assert!(!bridged.starts_with(home.path().join("host")));
    assert_eq!(
        local.socket_path(),
        home.path()
            .join("host/runner")
            .join(daemon::protocol_key(&version()))
            .join("run/r.sock")
    );
}

#[test]
fn a_symlinked_home_admits_the_local_runners_empty_workspace() {
    let directory = tempfile::tempdir().unwrap();
    let real_parent = directory.path().join("real");
    std::fs::create_dir_all(real_parent.join("product")).unwrap();
    let alias = directory.path().join("alias");
    std::os::unix::fs::symlink(&real_parent, &alias).unwrap();
    let paths = alias.join("product");
    let home = LocalRunnerHome::of(&paths, &version());
    home::private_below(&paths, home.root()).unwrap();
    let empty = home.empty_directory();
    home::private_below(&paths, &empty).unwrap();
    let scope = ExecutionEnvironmentScope::Run(uuid::Uuid::new_v4().try_into().unwrap());
    let environment = initial_environment(scope, &empty).unwrap();
    assert_eq!(environment.root(), empty.canonicalize().unwrap());
    assert_eq!(environment.cwd(), environment.root());
}

#[test]
fn machine_build_identity_is_atomic_and_cannot_be_reinterpreted() {
    let directory = tempfile::tempdir().unwrap();
    let paths = directory.path().to_path_buf();
    let home = RunnerHome::of(&paths, &version());
    home.prepare_build().unwrap();
    home.prepare_build().unwrap();
    // Another build of the protocol shares the directory.
    let mut rebuilt = version();
    rebuilt.source_revision.push_str("-different");
    RunnerHome::of(&paths, &rebuilt).prepare_build().unwrap();
    let mut other = version();
    other.protocol += 1;
    std::fs::write(
        home.build_directory().join("version.json"),
        serde_json::to_vec(&other).unwrap(),
    )
    .unwrap();
    assert!(home.prepare_build().is_err());
    assert!(home.floors_path().starts_with(home.build_directory()));
    assert!(home.log_path().starts_with(home.build_directory()));
    assert!(
        checked_socket(&home)
            .unwrap()
            .starts_with(home.build_directory())
    );
}
#[test]
fn workspace_admission_excludes_xdg_state_in_both_directions() {
    let root = tempfile::tempdir().unwrap();
    let product = root.path().join("product");
    let state = root.path().join("xdg/plak");
    let safe = root.path().join("work");
    for path in [&product, &state, &safe, &state.join("inner")] {
        std::fs::create_dir_all(path).unwrap();
    }
    let scope = ExecutionEnvironmentScope::Run(uuid::Uuid::new_v4().try_into().unwrap());
    let roots = vec![std::fs::canonicalize(root.path()).unwrap()];
    for candidate in [
        state.join("inner"),
        state.clone(),
        state.parent().unwrap().to_path_buf(),
    ] {
        assert!(
            admitted_environment(scope, &roots, &product, &state, &candidate, &candidate).is_err()
        );
    }
    assert!(admitted_environment(scope, &roots, &product, &state, &safe, &safe).is_ok());
}

fn version() -> VersionTriple {
    VersionTriple::current("machine-tests", "debug")
}
