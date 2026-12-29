use std::time::{Duration, Instant};

use super::*;
use std::path::Path;

#[tokio::test]
async fn ps_inspects_an_unpaired_daemon_only_on_the_same_protocol() {
    let root = tempfile::tempdir().unwrap();
    let service = RunnerService::new(
        ExecutionEnvironment::host(
            ExecutionEnvironmentScope::Run(uuid::Uuid::new_v4().try_into().unwrap()),
            root.path(),
            ".",
            ExecutionEnvironmentConfig::default(),
        )
        .unwrap(),
        RunnerIdentity {
            runner_id: RunnerId::new("machine").unwrap(),
            version: version(),
            boot_id: "boot".into(),
            binary_id: None,
        },
    )
    .unwrap();
    let mut bind = Bind {
        host_id: "inspector".into(),
        host_instance: "ps".into(),
        version: version(),
        inspect: true,
    };
    let inspect = |bind| async {
        let (client, daemon) = tokio::net::UnixStream::pair().unwrap();
        let ask = HostFrame::Lines {
            request_id: "ps".into(),
        };
        let (result, ()) = tokio::join!(
            ask_daemon(client, bind, ask),
            service.serve_connection(daemon)
        );
        result
    };
    bind.version.source_revision = "different".into();
    assert_eq!(
        inspect(bind.clone()).await.unwrap(),
        (
            version(),
            RunnerFrame::Lines {
                request_id: "ps".into(),
                lines: Vec::new()
            }
        )
    );
    bind.version.protocol += 1;
    assert!(
        inspect(bind)
            .await
            .unwrap_err()
            .to_string()
            .contains("incompatible runner protocol")
    );
}

/// An answer that names another request says nothing about this one.
#[tokio::test]
async fn an_inspection_takes_only_the_answer_to_its_own_request() {
    use tokio::io::AsyncWriteExt as _;

    let bind = Bind {
        host_id: "inspector".into(),
        host_instance: "ps".into(),
        version: version(),
        inspect: true,
    };
    let hello: plakous::runner::protocol::Hello = serde_json::from_value(serde_json::json!({
        "version": version(), "binary_id": null, "runner_id": "machine", "instance": "i",
        "boot_id": "boot", "machine_id": null, "descriptor": null, "capabilities": [],
        "path": null, "home": null, "job_bound": 1,
    }))
    .unwrap();
    for id in ["ps", "another"] {
        let (request_id, asked) = (id.to_owned(), INSPECTION.to_owned());
        let lines = RunnerFrame::Lines {
            request_id: request_id.clone(),
            lines: Vec::new(),
        };
        let processes = RunnerFrame::Processes {
            request_id,
            processes: Vec::new(),
        };
        for (ask, answer) in [
            (
                HostFrame::Lines {
                    request_id: asked.clone(),
                },
                lines,
            ),
            (HostFrame::Processes { request_id: asked }, processes),
        ] {
            let (client, mut daemon) = tokio::net::UnixStream::pair().unwrap();
            for frame in [RunnerFrame::Hello(hello.clone()), answer.clone()] {
                let bytes = frame::encode(&frame).unwrap();
                daemon.write_all(&bytes).await.unwrap();
            }
            let taken = ask_daemon(client, bind.clone(), ask).await;
            match id {
                "ps" => assert_eq!(taken.unwrap().1, answer),
                _ => assert!(taken.is_err(), "{taken:?}"),
            }
        }
    }
}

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
        args[..7],
        [
            "--user",
            "--collect",
            "--property=Type=exec",
            "--property=KillMode=mixed",
            "--property=OOMPolicy=continue",
            "--expand-environment=no",
            "--unit"
        ]
    );
    assert!(args[7].to_str().unwrap().starts_with("plak-edge-runner-"));
    assert_eq!(
        args[8..],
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

/// A home whose daemon socket does not fit is refused by name before a
/// daemon is started, not left to answer a bridge with a bare refusal.
#[test]
fn an_overlong_daemon_socket_is_refused_before_a_daemon_starts() {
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

    let socket = |home: &Path| {
        RunnerHome::of(home, &version())
            .run_directory()
            .join("s.sock")
    };
    let paths = padded(&socket(&probe));
    let fitting = root.join("h".repeat(paths.as_os_str().len() - root.as_os_str().len() - 2));
    assert!(checked_socket(&RunnerHome::of(&fitting, &version())).is_ok());
    let overlong = socket(&paths);
    assert_eq!(overlong.as_os_str().len(), LIMIT);
    let refused = checked_socket(&RunnerHome::of(&paths, &version())).unwrap_err();
    assert!(refused.message().contains(&overlong.display().to_string()));
}

#[test]
fn runner_state_refuses_linked_builds() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let home = RunnerHome::of(root.path(), &version());
    std::fs::create_dir(home.root()).unwrap();
    std::os::unix::fs::symlink(outside.path(), home.root().join("builds")).unwrap();
    let result = home.prepare_build();
    assert!(outside.path().read_dir().unwrap().next().is_none());
    assert!(result.is_err());

    // A link above the home, such as macOS's /var or a linked $HOME, is not
    // the runner's to refuse.
    let linked = outside.path().join("linked");
    std::os::unix::fs::symlink(tempfile::tempdir_in(root.path()).unwrap().keep(), &linked).unwrap();
    RunnerHome::of(&linked, &version()).prepare_build().unwrap();
}

#[test]
fn runner_state_closes_existing_builds() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let home = RunnerHome::of(root.path(), &version());
    let builds = home.root().join("builds");
    std::fs::create_dir_all(&builds).unwrap();
    std::fs::set_permissions(&builds, std::fs::Permissions::from_mode(0o755)).unwrap();
    home.prepare_build().unwrap();
    assert_eq!(
        builds.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn runner_state_refuses_linked_logs_before_chmod() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let home = RunnerHome::of(root.path(), &version());
    let build = home.prepare_build().unwrap();
    let target = root.path().join("target");
    std::fs::write(&target, "").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    let log = home.log_path();
    for link in [
        std::os::unix::fs::symlink::<&Path, &Path>,
        std::fs::hard_link,
    ] {
        link(&target, &log).unwrap();
        assert!(home::open_private_append(&build, Path::new("serve.log")).is_err());
        assert_eq!(
            target.metadata().unwrap().permissions().mode() & 0o777,
            0o644
        );
        std::fs::remove_file(&log).unwrap();
    }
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
            admitted_environment(
                scope,
                &roots,
                &[product.clone(), state.clone()],
                &candidate,
                &candidate
            )
            .is_err()
        );
    }
    assert!(
        admitted_environment(
            scope,
            &roots,
            &[product.clone(), state.clone()],
            &safe,
            &safe
        )
        .is_ok()
    );
}

#[tokio::test]
async fn a_forked_copy_runs_its_own_git_and_jj_shims_under_the_jj_ceiling() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root.path()).unwrap();
    let product = root.join("product");
    let state = root.join("xdg/plak");
    let scope = ExecutionEnvironmentScope::Run(uuid::Uuid::new_v4().try_into().unwrap());
    let roots = vec![root.clone()];
    let environment = |workspace: &Path| {
        admitted_environment(
            scope,
            &roots,
            &[product.clone(), state.clone()],
            workspace,
            workspace,
        )
    };
    let ordinary = root.join("launch");
    let worktree = ordinary.join(".plak/worktrees/child");
    let workspace = ordinary.join(".plak/workspaces/child");
    for copy in [&worktree, &workspace] {
        std::fs::create_dir_all(copy.join(".plak/bin")).unwrap();
        // A known copy without its fence is never served.
        assert!(environment(copy).is_err());
        for shim in ["git", "jj"] {
            let path = copy.join(".plak/bin").join(shim);
            std::fs::write(
                &path,
                "#!/bin/sh\nprintf \"FENCED:$GIT_CEILING_DIRECTORIES\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let run = |workspace: PathBuf, program: &'static str| async move {
        let request = plakous::tools::LiteralProcessRequest::new(
            program,
            Vec::<String>::new(),
            ".",
            [],
            plakous::tools::LiteralProcessIntent::default(),
        )
        .unwrap();
        let control =
            plakous::tools::OperationContext::new(plakous::model::CancellationToken::new());
        let result = environment(&workspace)
            .unwrap()
            .execute_literal_process(request, control)
            .await
            .unwrap();
        String::from_utf8(result.stdout().to_vec()).unwrap()
    };
    for program in ["git", "jj"] {
        assert_eq!(run(worktree.clone(), program).await, "FENCED:");
        assert_eq!(
            run(workspace.clone(), program).await,
            format!("FENCED:{}", ordinary.join(".plak/workspaces").display())
        );
    }
    // The launch checkout keeps the host's own tools.
    std::fs::create_dir_all(&ordinary).unwrap();
    assert!(environment(&ordinary).is_ok());
}

fn version() -> VersionTriple {
    VersionTriple::current("machine-tests", "debug")
}
