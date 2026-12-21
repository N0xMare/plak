use super::*;

use std::process::{Child, Command, Stdio};

/// A stand-in daemon of `protocol` under `builds`: `program` holds the
/// build's lock through its standard input, as the daemon holds it through
/// its lock file, and the lock records its process id.
fn daemon(builds: &Path, protocol: u32, mut program: Command) -> Child {
    let run = builds.join(format!("v{protocol}-0123456789ab/run"));
    std::fs::create_dir_all(&run).unwrap();
    let lock = run.join("s.lock");
    let file = File::create(&lock).unwrap();
    file.lock().unwrap();
    let child = program.stdin(Stdio::from(file)).spawn().unwrap();
    drop(program);
    std::fs::write(&lock, child.id().to_string()).unwrap();
    child
}

fn stopped(builds: &Path, wait: Duration) -> (Result<()>, String) {
    let mut out = Vec::new();
    let result = stop_daemons(builds.parent().unwrap(), wait, &mut out);
    (result, String::from_utf8(out).unwrap())
}

fn sleeper() -> Command {
    let mut command = Command::new("sleep");
    command.arg("30");
    command
}

#[test]
fn stop_refuses_links_to_another_runner_home() {
    let root = tempfile::tempdir().unwrap();
    let machine = |name| Machine {
        home: root.path().join(name),
        version: crate::protocol::VersionTriple::current("test", "debug"),
        host_instance: String::new(),
    };
    let local = machine("local");
    let other = machine("other");
    let mut child = daemon(&other.runner_home().root().join("builds"), 11, sleeper());
    let lock = Path::new("runner/builds/v11-0123456789ab/run/s.lock");
    for part in lock.ancestors().filter(|path| !path.as_os_str().is_empty()) {
        let link = local.home.join(part);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(other.home.join(part), &link).unwrap();
        let result = stop(&local, &mut Vec::new());
        assert!(child.try_wait().unwrap().is_none(), "{}", part.display());
        assert!(result.is_err());
        std::fs::remove_dir_all(&local.home).unwrap();
    }
    let link = local.home.join(lock);
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::fs::hard_link(other.home.join(lock), &link).unwrap();
    assert!(stop(&local, &mut Vec::new()).is_err());
    assert!(child.try_wait().unwrap().is_none());
    std::fs::remove_file(link).unwrap();
    stop(&other, &mut Vec::new()).unwrap();
    assert!(!child.wait().unwrap().success());
}

#[test]
fn stop_reads_the_pid_from_the_lock_it_checked() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("s.lock");
    std::fs::write(&path, "123").unwrap();
    let holder = File::open(&path).unwrap();
    holder.lock().unwrap();
    let file = File::open(&path).unwrap();
    assert!(held(&file).unwrap());
    std::fs::rename(&path, root.path().join("old")).unwrap();
    std::fs::write(&path, "456").unwrap();
    assert_eq!(read_pid(&file, &path).unwrap(), 123);
}

#[test]
fn no_daemon_is_reported_as_none_running() {
    let home = tempfile::tempdir().unwrap();
    let builds = home.path().join("builds");
    let (result, out) = stopped(&builds, Duration::from_secs(1));
    result.unwrap();
    assert_eq!(out, "no runner is running\n");
    std::fs::create_dir_all(builds.join("v11-0123456789ab/run")).unwrap();
    let (result, out) = stopped(&builds, Duration::from_secs(1));
    result.unwrap();
    assert_eq!(out, "no runner is running\n");
}

/// A lock nobody holds names a daemon that is gone; the process its stale id
/// now names is not signalled.
#[test]
fn a_stale_lock_is_reported_gone_and_its_pid_is_not_signalled() {
    let home = tempfile::tempdir().unwrap();
    let builds = home.path().join("builds");
    let run = builds.join("v11-0123456789ab/run");
    std::fs::create_dir_all(&run).unwrap();
    let mut unrelated = sleeper().spawn().unwrap();
    std::fs::write(run.join("s.lock"), unrelated.id().to_string()).unwrap();
    let (result, out) = stopped(&builds, Duration::from_secs(1));
    result.unwrap();
    assert_eq!(out, "the protocol 11 runner was already gone\n");
    assert!(
        unrelated.try_wait().unwrap().is_none(),
        "a stale pid was signalled"
    );
    unrelated.kill().unwrap();
    unrelated.wait().unwrap();
}

/// `stop` reaches the daemon of every protocol, waits for each to release
/// its lock, and says a daemon of an older build left its jobs running.
#[test]
fn running_daemons_of_every_protocol_are_stopped() {
    use std::os::unix::process::ExitStatusExt as _;
    let home = tempfile::tempdir().unwrap();
    let builds = home.path().join("builds");
    let job = home.path().join("job.pid");
    let mut older = Command::new("sh");
    older.args([
        "-c",
        &format!("sleep 30 & echo $! > '{}'; wait", job.display()),
    ]);
    let mut older = daemon(&builds, 10, older);
    let mut current = daemon(&builds, 11, sleeper());
    // A file beside the builds, such as Finder's, is not a build.
    std::fs::write(builds.join(".DS_Store"), "").unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    let job = loop {
        if let Some(pid) = std::fs::read_to_string(&job)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
        {
            break pid;
        }
        assert!(
            Instant::now() < until,
            "the older daemon's job did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let (result, out) = stopped(&builds, Duration::from_secs(5));
    result.unwrap();
    for protocol in [10, 11] {
        let lock = builds.join(format!("v{protocol}-0123456789ab/run/s.lock"));
        assert!(!held(&File::open(lock).unwrap()).unwrap());
    }
    assert_eq!(
        out,
        format!(
            "stopped the protocol 10 runner (pid {})\n  it was built before a runner stopped its \
             jobs on a stop, so any job it ran keeps running; stop each with `kill -- -<job \
             pid>`\nstopped the protocol 11 runner (pid {})\n",
            older.id(),
            current.id()
        )
    );
    for daemon in [&mut older, &mut current] {
        assert_eq!(daemon.wait().unwrap().signal(), Some(Signal::TERM.as_raw()));
    }
    let job = Pid::from_raw(job).unwrap();
    assert!(rustix::process::test_kill_process(job).is_ok());
    rustix::process::kill_process(job, Signal::KILL).unwrap();
}

/// A daemon that outlives the wait is reported by pid and fails the stop.
#[test]
fn a_daemon_that_does_not_exit_within_the_wait_fails_the_stop() {
    let home = tempfile::tempdir().unwrap();
    let builds = home.path().join("builds");
    let ready = home.path().join("ready");
    let mut stubborn = Command::new("sh");
    stubborn.args([
        "-c",
        &format!("trap '' TERM; : > '{}'; exec sleep 30", ready.display()),
    ]);
    let mut stubborn = daemon(&builds, 11, stubborn);
    // The trap must be set before the signal comes.
    let until = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(Instant::now() < until, "the stand-in daemon did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let started = Instant::now();
    let (result, out) = stopped(&builds, Duration::from_secs(1));
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(result.is_err());
    assert_eq!(
        out,
        format!(
            "the protocol 11 runner (pid {}) did not exit within 1 s\n",
            stubborn.id()
        )
    );
    assert!(stubborn.try_wait().unwrap().is_none());
    stubborn.kill().unwrap();
    stubborn.wait().unwrap();
}

#[test]
fn a_contended_stale_pid_cannot_stop_an_unrelated_process_or_block_other_protocols() {
    let home = tempfile::tempdir().unwrap();
    let builds = home.path().join("builds");
    let run = builds.join("v10-old/run");
    std::fs::create_dir_all(&run).unwrap();
    let path = run.join("s.lock");
    let unlocked_writer = File::create(&path).unwrap();
    let mut unrelated = sleeper()
        .stdin(Stdio::from(unlocked_writer))
        .spawn()
        .unwrap();
    std::fs::write(&path, unrelated.id().to_string()).unwrap();
    let probe = File::open(&path).unwrap();
    probe.lock().unwrap();
    let mut current = daemon(&builds, 11, sleeper());
    let (result, out) = stopped(&builds, Duration::from_secs(3));
    assert!(result.is_err());
    assert!(out.contains("stopped the protocol 11 runner"));
    assert!(unrelated.try_wait().unwrap().is_none());
    unrelated.kill().unwrap();
    unrelated.wait().unwrap();
    assert!(!current.wait().unwrap().success());
}
