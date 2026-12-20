//! `runner stop`: signals the daemon of every protocol in this runner home
//! and waits for each to release its lock (spec 01 §8.4).
//!
//! A daemon holds its build's `run/s.lock` for its whole life and records
//! its process id there once it holds it, so a held lock proves the recorded
//! id current; a lock nobody holds names a daemon that is gone.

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
    for (build, file) in locks {
        let protocol: Option<u32> = build
            .to_str()
            .and_then(|name| name.strip_prefix('v')?.split_once('-')?.0.parse().ok());
        let lock = root.join("builds").join(build).join("run/s.lock");
        let label = protocol.map_or_else(
            || format!("runner of {}", lock.display()),
            |protocol| format!("protocol {protocol} runner"),
        );
        let older = protocol.is_some_and(|protocol| protocol < FIRST_STOPPING_PROTOCOL);
        match stop_daemon(&file, &lock, wait)? {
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
    if running > 0 {
        return Err(Failure::new("a runner did not stop"));
    }
    Ok(())
}

/// Verify every lock before signalling any daemon. The build names are
/// only for ordering and reporting; never reopen a discovered path.
fn locks(root: &Path) -> io::Result<Vec<(PathBuf, File)>> {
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
            Ok(file) => locks.push((build.to_owned(), file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    locks.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(locks)
}

fn open_lock(builds: &File, build: &Path) -> io::Result<File> {
    let directory = open_private_directory_at(builds, build)?;
    let run = open_private_directory_at(directory, Path::new("run"))?;
    let name = Path::new("s.lock");
    let file = File::from(fs::openat(
        run,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    crate::home::check_private_file(&file, name)?;
    Ok(file)
}

fn stop_daemon(file: &File, lock: &Path, wait: Duration) -> Result<Outcome> {
    let failure = |error: io::Error| Failure::new(format!("{}: {error}", lock.display()));
    if !held(file).map_err(failure)? {
        return Ok(Outcome::Gone);
    }
    let pid = read_pid(file, lock)?;
    if let Some(process) = Pid::from_raw(pid) {
        let _ = rustix::process::kill_process(process, Signal::TERM);
    }
    let deadline = Instant::now() + wait;
    while held(file).map_err(failure)? {
        if Instant::now() >= deadline {
            return Ok(Outcome::Running { pid });
        }
        std::thread::sleep(Duration::from_millis(50));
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
