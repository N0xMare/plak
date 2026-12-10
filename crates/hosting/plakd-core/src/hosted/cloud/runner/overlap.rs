//! Same-machine root overlap (chapter 04 §2.9): two runner identities on one
//! machine may not consent to nested or equal roots, and a session may not
//! place a workspace another runner on its machine consents to. Home reads
//! its pins and checks them inside the SQL transaction that commits the pin
//! or the session, which serializes every admission; no lock file is needed.

use plakd_wire_types::wire::PlacementReason;

/// One paired runner's consent, as Home records it.
#[derive(Clone, Copy, Debug)]
pub struct PinnedRoots<'a> {
    /// The runner's alias in this home.
    pub runner: &'a str,
    /// The machine identity its pairing proved.
    pub machine: &'a str,
    /// Its daemon's canonical roots at pairing.
    pub roots: &'a [String],
}

/// The components of an absolute path without `.` or `..`, or `None` for
/// any other spelling.
fn components(path: &str) -> Option<Vec<&str>> {
    let parts: Vec<&str> = path
        .strip_prefix('/')?
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    (!parts.iter().any(|part| matches!(*part, "." | ".."))).then_some(parts)
}

/// Whether a root is an absolute path without `.` or `..`.
#[must_use]
pub fn valid_root(path: &str) -> bool {
    components(path).is_some()
}

/// Whether either path contains the other, component by component. An
/// invalid spelling overlaps nothing; callers admit only valid roots.
#[must_use]
pub fn overlaps(left: &str, right: &str) -> bool {
    match (components(left), components(right)) {
        (Some(left), Some(right)) => left.starts_with(&right) || right.starts_with(&left),
        _ => false,
    }
}

fn conflict(machine: &str, runner: &str, path: &str) -> PlacementReason {
    PlacementReason::RunnerRootsOverlap {
        machine_id: machine.to_owned(),
        conflicting_runner: runner.to_owned(),
        path: path.to_owned(),
    }
}

/// Every paired runner's consent, read fresh in the admitting transaction.
#[derive(Debug, Default)]
pub struct MachineOverlapGuard<'a> {
    pins: Vec<PinnedRoots<'a>>,
}

impl<'a> MachineOverlapGuard<'a> {
    /// A guard over the home's current pins.
    pub fn new(pins: impl IntoIterator<Item = PinnedRoots<'a>>) -> Self {
        Self {
            pins: pins.into_iter().collect(),
        }
    }

    /// The other runners on `pin`'s machine.
    fn neighbours<'b>(
        &'b self,
        runner: &'b str,
        machine: &'b str,
    ) -> impl Iterator<Item = &'b PinnedRoots<'a>> {
        self.pins
            .iter()
            .filter(move |other| other.runner != runner && other.machine == machine)
    }

    /// Admits a pin whose roots nest in no other runner's on its machine.
    ///
    /// # Errors
    /// `RunnerNotPaired` for a pin without a machine or with an invalid
    /// root; `RunnerRootsOverlap` naming the first conflicting runner.
    pub fn admit_pin(&self, pin: &PinnedRoots<'_>) -> Result<(), PlacementReason> {
        if pin.machine.is_empty() || !pin.roots.iter().all(|root| valid_root(root)) {
            return Err(PlacementReason::RunnerNotPaired);
        }
        for root in pin.roots {
            if let Some(other) = self
                .neighbours(pin.runner, pin.machine)
                .find(|other| other.roots.iter().any(|theirs| overlaps(root, theirs)))
            {
                return Err(conflict(pin.machine, other.runner, root));
            }
        }
        Ok(())
    }

    /// Admits a session workspace on `runner` that no other runner on its
    /// machine consents to.
    ///
    /// # Errors
    /// `RunnerRootsOverlap` naming the first conflicting runner.
    pub fn admit_workspace(
        &self,
        runner: &str,
        machine: &str,
        workspace: &str,
    ) -> Result<(), PlacementReason> {
        match self
            .neighbours(runner, machine)
            .find(|other| other.roots.iter().any(|root| overlaps(workspace, root)))
        {
            Some(other) => Err(conflict(machine, other.runner, workspace)),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
