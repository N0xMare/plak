//! Home's project reads on a paired runner (chapter 01 §8.4): one unkeyed
//! `workspace.projects` request on a fresh bound connection, sent only to a
//! runner that advertises the capability.

use plakd_wire_types::projects::{MachineRead, ProjectsRead};
use plakous::runner::protocol::{capabilities, verbs};
use serde::de::DeserializeOwned;

use super::read::Read;
use super::{Expected, RunnerHost};

/// How long the runner may take to answer `read`: longer than its own bound
/// on a clone search (10 s) and on `gh` (40 s).
const fn window_ms(read: &ProjectsRead) -> u64 {
    match read {
        ProjectsRead::MainFolder { .. } | ProjectsRead::CloneTarget { .. } => 10_000,
        ProjectsRead::Clones => 20_000,
        ProjectsRead::Folder { .. } => 30_000,
        ProjectsRead::Repositories => 50_000,
    }
}

/// Asks the runner for one read. A runner that is unreachable, is not the
/// paired one or answers with something else counts as unavailable.
pub async fn read<T: DeserializeOwned>(
    host: &dyn RunnerHost,
    expected: Expected,
    read: &ProjectsRead,
) -> MachineRead<T> {
    let Ok(payload) = serde_json::to_value(read) else {
        return MachineRead::Unavailable;
    };
    let ask = Read {
        capability: capabilities::WORKSPACE_PROJECTS,
        verb: verbs::WORKSPACE_PROJECTS,
        window_ms: window_ms(read),
    };
    ask.ask(host, expected, payload)
        .await
        .unwrap_or(MachineRead::Unavailable)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
