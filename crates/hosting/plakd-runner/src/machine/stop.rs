//! `runner stop`: signals the daemon of every protocol in this runner home
//! and waits for each to release its lock (spec 01 §8.4).
//!
//! A daemon holds its build's `run/s.lock` for its whole life and records
//! its process id there once it holds it, so a held lock proves the recorded
//! id current; a lock nobody holds names a daemon that is gone.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::daemon::STOP_CLEANUP_BOUND;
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
    stop_daemons(
        &machine.runner_home().root().join("builds"),
        STOP_WAIT,
        stdout,
    )
}

fn stop_daemons(builds: &Path, wait: Duration, stdout: &mut dyn Write) -> Result<()> {
    let locks = locks(builds)?;
    let mut print =
        |line: String| writeln!(stdout, "{line}").map_err(|_| Failure::new("stdout failed"));
    if locks.is_empty() {
        return print("no runner is running".into());
    }
    let mut running = 0;
    for (protocol, lock) in locks {
        let label = protocol.map_or_else(
            || format!("runner of {}", lock.display()),
            |protocol| format!("protocol {protocol} runner"),
        );
        let older = protocol.is_some_and(|protocol| protocol < FIRST_STOPPING_PROTOCOL);
        match stop_daemon(&lock, wait)? {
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

/// Every build directory's daemon lock, with its protocol when the
/// directory's name says it, in name order.
fn locks(builds: &Path) -> Result<Vec<(Option<u32>, PathBuf)>> {
    let entries = match std::fs::read_dir(builds) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Failure::new(format!("{}: {error}", builds.display()))),
    };
    let mut locks = entries
        .filter_map(std::result::Result::ok)
        .map(|entry| {
            let protocol = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix('v')?.split_once('-')?.0.parse().ok());
            (protocol, entry.path().join("run/s.lock"))
        })
        .filter(|(_, lock)| lock.exists())
        .collect::<Vec<_>>();
    locks.sort_by(|left, right| left.1.cmp(&right.1));
    Ok(locks)
}

fn stop_daemon(lock: &Path, wait: Duration) -> Result<Outcome> {
    let failure = |error: std::io::Error| Failure::new(format!("{}: {error}", lock.display()));
    let file = std::fs::File::open(lock).map_err(failure)?;
    if !held(&file).map_err(failure)? {
        return Ok(Outcome::Gone);
    }
    let pid = read_pid(&file, lock)?;
    if let Some(process) = Pid::from_raw(pid) {
        let _ = rustix::process::kill_process(process, Signal::TERM);
    }
    let deadline = Instant::now() + wait;
    while held(&file).map_err(failure)? {
        if Instant::now() >= deadline {
            return Ok(Outcome::Running { pid });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(Outcome::Stopped { pid })
}

fn read_pid(file: &std::fs::File, lock: &Path) -> Result<i32> {
    std::io::read_to_string(file)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .filter(|pid| *pid > 1)
        .ok_or_else(|| Failure::new(format!("{} names no runner process", lock.display())))
}

/// Whether another process holds `file`'s lock; a lock taken here to find
/// out is released at once.
fn held(file: &std::fs::File) -> std::io::Result<bool> {
    match file.try_lock() {
        Ok(()) => file.unlock().map(|()| false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}
