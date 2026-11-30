//! Background reaping of leaders whose groups outlived their cleanup.

use std::time::Duration;

use super::super::{Mutex, lock};
use super::{GroupProbe, LeaderExit, peek_leader_exit};

/// A leader the reaper owns until it reaps it.
///
/// The reaper holds the only handle, so nothing else can reap the leader:
/// its pid stays pinned to this process while unreaped, and the reap below
/// cannot take a reused pid's exit.
pub(in crate::environment::backend) trait OwnedLeader:
    Send
{
    /// Reaps the exited leader. True once it is reaped or cannot be waited.
    fn reap(&mut self) -> bool;
}

impl OwnedLeader for std::process::Child {
    fn reap(&mut self) -> bool {
        !matches!(self.try_wait(), Ok(None))
    }
}

impl OwnedLeader for Box<dyn portable_pty::Child + Send + Sync> {
    fn reap(&mut self) -> bool {
        !matches!(self.try_wait(), Ok(None))
    }
}

impl OwnedLeader for tokio::process::Child {
    fn reap(&mut self) -> bool {
        !matches!(self.try_wait(), Ok(None))
    }
}

struct Pending {
    leaders: Vec<(rustix::process::Pid, Box<dyn OwnedLeader>)>,
    running: bool,
}

static PENDING: Mutex<Pending> = Mutex::new(Pending {
    leaders: Vec::new(),
    running: false,
});

/// Takes an unreaped leader whose group outlived its cleanup and reaps it in
/// the background once its group reads empty.
///
/// Reaping frees the PGID for reuse, so a leader whose group still has live
/// members stays unreaped, pinning it, and is retried about once a second.
/// Nothing is signalled here. Without this a long-lived host would keep one
/// zombie per failed cleanup.
pub(in crate::environment::backend) fn reap_when_group_empty(
    group: rustix::process::Pid,
    leader: Box<dyn OwnedLeader>,
) {
    let mut pending = lock(&PENDING);
    pending.leaders.push((group, leader));
    if pending.running {
        return;
    }
    let reaper = std::thread::Builder::new()
        .name(String::from("plak-reaper"))
        .spawn(reap_pending);
    // Without a reaper the leaders stay zombies that pin their PGIDs.
    pending.running = reaper.is_ok();
}

fn reap_pending() {
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let leaders = std::mem::take(&mut lock(&PENDING).leaders);
        let unreaped = leaders
            .into_iter()
            .filter_map(|(group, mut leader)| {
                let reaped = reap_if_ready(&peek_leader_exit(group), leader.as_mut(), || {
                    GroupProbe::new(group).members() == 0
                });
                (!reaped).then_some((group, leader))
            })
            .collect::<Vec<_>>();
        let mut pending = lock(&PENDING);
        pending.leaders.extend(unreaped);
        if pending.leaders.is_empty() {
            pending.running = false;
            return;
        }
    }
}

fn reap_if_ready(
    exit: &rustix::io::Result<Option<LeaderExit>>,
    leader: &mut dyn OwnedLeader,
    group_empty: impl FnOnce() -> bool,
) -> bool {
    match exit {
        // waitid can report ECHILD for a still-owned leader. Only the
        // handle's own wait decides whether to retire it.
        Ok(Some(_)) | Err(rustix::io::Errno::CHILD) => group_empty() && leader.reap(),
        Ok(None) | Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{OwnedLeader, reap_if_ready};
    use rustix::io::Errno;

    #[test]
    fn an_echild_exit_probe_leaves_the_reap_to_the_owned_handle() {
        #[derive(Default)]
        struct Leader {
            waits: usize,
        }

        impl OwnedLeader for Leader {
            fn reap(&mut self) -> bool {
                self.waits += 1;
                self.waits == 2
            }
        }

        let mut leader = Leader::default();
        assert!(!reap_if_ready(&Err(Errno::CHILD), &mut leader, || false));
        assert_eq!(leader.waits, 0);
        assert!(!reap_if_ready(&Err(Errno::CHILD), &mut leader, || true));
        assert_eq!(leader.waits, 1);
        assert!(reap_if_ready(&Err(Errno::CHILD), &mut leader, || true));
        assert_eq!(leader.waits, 2);
    }
}
