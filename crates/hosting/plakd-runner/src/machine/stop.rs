//! `runner stop`: signals the daemon of every protocol in this runner home
//! and waits for each to release its lock (spec 01 §8.4).
//!
//! A publication guard serializes startup and probes. Check the recorded
//! process holds this exact lock before signalling it.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::daemon::{STOP_CLEANUP_BOUND, open_private_directory_at};
use rustix::fs::{self, Mode, OFlags};
use rustix::process::{Pid, Signal};

use super::Machine;
use crate::{Failure, Result};

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "isolated lock and process fixtures")]
mod tests;

/// How long `stop` waits for a signalled daemon: past its cleanup bound.
const STOP_WAIT: Duration = STOP_CLEANUP_BOUND.saturating_add(Duration::from_secs(5));

/// The first runner protocol whose daemon stops its jobs on SIGTERM.
const FIRST_STOPPING_PROTOCOL: u32 = 11;

/// What `stop` found for one build directory's daemon.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Nothing held the lock.
    Gone,
    /// The daemon released its lock.
    Stopped { pid: i32 },
    /// The daemon still held its lock when the wait ran out.
    Running { pid: i32 },
}

/// `runner stop`: stops the daemon of every protocol in this runner home.
///
/// # Errors
///
/// A lock cannot be read, or a daemon did not exit within the wait.
pub fn stop(machine: &Machine, stdout: &mut dyn Write) -> Result<()> {
    stop_daemons(machine.runner_home().root(), STOP_WAIT, stdout)
}

fn stop_daemons(root: &Path, wait: Duration, stdout: &mut dyn Write) -> Result<()> {
    let locks =
        locks(root).map_err(|error| Failure::new(format!("{}: {error}", root.display())))?;
    let mut print =
        |line: String| writeln!(stdout, "{line}").map_err(|_| Failure::new("stdout failed"));
    if locks.is_empty() {
        return print("no runner is running".into());
    }
    let mut running = 0;
    let deadline = Instant::now() + wait;
    let mut pending = Vec::new();
    let mut failure = None;
    for (build, record) in locks {
        let lock = root.join("builds").join(&build).join("run/s.lock");
        let result = record
            .map_err(|error| Failure::new(format!("{}: {error}", lock.display())))
            .and_then(|(file, publication)| {
                let pid = signal(&file, &publication, &lock)?;
                Ok((file, publication, pid))
            });
        match result {
            Ok(held) => pending.push((build, lock, held)),
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    for (build, lock, (file, _publication, pid)) in pending {
        let protocol: Option<u32> = build
            .to_str()
            .and_then(|name| name.strip_prefix('v')?.split_once('-')?.0.parse().ok());
        let label = protocol.map_or_else(
            || format!("runner of {}", lock.display()),
            |protocol| format!("protocol {protocol} runner"),
        );
        let older = protocol.is_some_and(|protocol| protocol < FIRST_STOPPING_PROTOCOL);
        match wait_for(&file, pid, deadline)? {
            Outcome::Gone => print(format!("the {label} was already gone"))?,
            Outcome::Stopped { pid } => {
                print(format!("stopped the {label} (pid {pid})"))?;
                if older {
                    print(
                        "  it was built before a runner stopped its jobs on a stop, so any job \
                         it ran keeps running; stop each with `kill -- -<job pid>`"
                            .into(),
                    )?;
                }
            }
            Outcome::Running { pid } => {
                running += 1;
                print(format!(
                    "the {label} (pid {pid}) did not exit within {} s",
                    wait.as_secs()
                ))?;
            }
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    if running > 0 {
        return Err(Failure::new("a runner did not stop"));
    }
    Ok(())
}

/// Verify every lock before signalling any daemon. The build names are
/// only for ordering and reporting; never reopen a discovered path.
type LockRecord = (PathBuf, io::Result<(File, File)>);
fn locks(root: &Path) -> io::Result<Vec<LockRecord>> {
    let builds = match open_private_directory_at(fs::CWD, root)
        .and_then(|runner| open_private_directory_at(runner, Path::new("builds")))
    {
        Ok(builds) => builds,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut locks = Vec::new();
    for entry in fs::Dir::read_from(&builds)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if matches!(name, b"." | b"..") {
            continue;
        }
        let build = Path::new(OsStr::from_bytes(name));
        // A plain file beside the builds, such as Finder's `.DS_Store`, is
        // not a build; a link still fails the no-follow open below.
        let stat = match fs::statat(&builds, build, fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(rustix::io::Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        };
        if fs::FileType::from_raw_mode(stat.st_mode) == fs::FileType::RegularFile {
            continue;
        }
        match open_lock(&builds, build) {
            Ok(file) => locks.push((build.to_owned(), Ok(file))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => locks.push((build.to_owned(), Err(error))),
        }
    }
    locks.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(locks)
}

fn open_lock(builds: &File, build: &Path) -> io::Result<(File, File)> {
    let directory = open_private_directory_at(builds, build)?;
    let run = open_private_directory_at(directory, Path::new("run"))?;
    let name = Path::new("s.lock");
    let file = File::from(fs::openat(
        &run,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    crate::home::check_private_file(&file, name)?;
    let publication = crate::home::open_private_append(&run, Path::new("s.publish"))?;
    Ok((file, publication))
}

fn signal(file: &File, publication: &File, lock: &Path) -> Result<Option<i32>> {
    publication
        .try_lock()
        .map_err(|_| Failure::new(format!("{}: runner PID publication busy", lock.display())))?;
    let failure = |error: io::Error| Failure::new(format!("{}: {error}", lock.display()));
    if !held(file).map_err(failure)? {
        return Ok(None);
    }
    let pid = read_pid(file, lock)?;
    signal_holder(file, lock, pid).map_err(failure)?;
    Ok(Some(pid))
}

#[cfg(target_os = "linux")]
fn signal_holder(file: &File, _: &Path, pid: i32) -> io::Result<()> {
    use rustix::process::{PidfdFlags, pidfd_open, pidfd_send_signal};
    use std::os::unix::fs::MetadataExt as _;
    let process = pidfd_open(
        Pid::from_raw(pid).ok_or(io::ErrorKind::InvalidData)?,
        PidfdFlags::empty(),
    )?;
    let lock = file.metadata()?;
    for entry in std::fs::read_dir(format!("/proc/{pid}/fd"))? {
        let entry = entry?;
        if std::fs::metadata(entry.path())
            .is_ok_and(|fd| fd.dev() == lock.dev() && fd.ino() == lock.ino())
        {
            let info = std::fs::read_to_string(
                PathBuf::from(format!("/proc/{pid}/fdinfo")).join(entry.file_name()),
            )?;
            if info.lines().any(|line| {
                line.starts_with("lock:") && line.contains("FLOCK") && line.contains("WRITE")
            }) {
                return Ok(pidfd_send_signal(process, Signal::TERM)?);
            }
        }
    }
    Err(io::Error::other(
        "recorded pid does not hold the runner lock",
    ))
}

#[cfg(target_os = "macos")]
fn signal_holder(file: &File, path: &Path, pid: i32) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::MetadataExt as _;
    // macOS lsof prints `l ` (without `W`) for BSD flock(2) locks, so inspect
    // every open descriptor on this exact private lock inode. Refuse whenever
    // any other opener besides our own probe descriptor exists, or `pid` lacks
    // a writable descriptor, while our `flock` probe confirms the lock is held.
    let info = std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", "-Ffa"])
        .arg(path)
        .output()?;
    let lock = file.metadata()?;
    let current = path.symlink_metadata()?;
    let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    let probe_fd = file.as_raw_fd();
    let stdout = String::from_utf8_lossy(&info.stdout);
    let mut current_pid: Option<i32> = None;
    let mut current_fd: Option<i32> = None;
    let mut pid_has_writable_fd = false;
    let mut other_opener = false;
    for line in stdout.lines() {
        if let Some(raw) = line.strip_prefix('p') {
            current_pid = raw.parse::<i32>().ok();
            current_fd = None;
        } else if let Some(raw) = line.strip_prefix('f') {
            current_fd = raw.parse::<i32>().ok();
            if let (Some(owner), Some(fd)) = (current_pid, current_fd)
                && !(owner == self_pid && fd == probe_fd)
                && owner != pid
            {
                other_opener = true;
            }
        } else if let (Some(owner), Some(fd)) = (current_pid, current_fd)
            && !(owner == self_pid && fd == probe_fd)
            && owner == pid
            && matches!(line, "aw" | "au")
        {
            pid_has_writable_fd = true;
        }
    }
    if !info.status.success()
        || lock.dev() != current.dev()
        || lock.ino() != current.ino()
        || other_opener
        || !pid_has_writable_fd
        || !held(file)?
    {
        return Err(io::Error::other(
            "recorded pid does not hold the runner lock",
        ));
    }
    Ok(rustix::process::kill_process(
        Pid::from_raw(pid).ok_or(io::ErrorKind::InvalidData)?,
        Signal::TERM,
    )?)
}

fn wait_for(file: &File, pid: Option<i32>, deadline: Instant) -> Result<Outcome> {
    let Some(pid) = pid else {
        return Ok(Outcome::Gone);
    };
    let failure = |error: io::Error| Failure::new(error.to_string());
    while held(file).map_err(failure)? {
        if Instant::now() >= deadline {
            return Ok(Outcome::Running { pid });
        }
        std::thread::sleep(
            Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    Ok(Outcome::Stopped { pid })
}

fn read_pid(file: &File, lock: &Path) -> Result<i32> {
    io::read_to_string(file)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .filter(|pid| *pid > 1)
        .ok_or_else(|| Failure::new(format!("{} names no runner process", lock.display())))
}

/// Whether another process holds `file`'s lock; a lock taken here to find
/// out is released at once.
fn held(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => file.unlock().map(|()| false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}
