//! Home's project reads on a paired runner (chapter 01 §8.4): one unkeyed
//! `workspace.projects` request on a fresh bound connection, sent only to a
//! runner that advertises the capability.

use plakd_wire_types::projects::{MachineRead, ProjectsRead};
use plakous::runner::protocol::{
    HostFrame, Refusal, RequestClass, RunnerFrame, capabilities, verbs,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::directories::refusal_kind;
use super::{Expected, Link, LinkError, Rpc, RunnerHost};

/// How long the runner may take to answer `read`: longer than its own bound
/// on a clone search (10 s) and on `gh` (30 s).
const fn window_ms(read: &ProjectsRead) -> u64 {
    match read {
        ProjectsRead::MainFolder { .. } | ProjectsRead::CloneTarget { .. } => 10_000,
        ProjectsRead::Clones => 20_000,
        ProjectsRead::Folder { .. } => 30_000,
        ProjectsRead::Repositories => 40_000,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
enum Answer<T> {
    Ok(T),
    Err(Refused),
}

#[derive(Deserialize)]
struct Refused {
    kind: String,
}

/// Binds a fresh connection as `expected`, asks the runner for one read and
/// closes the connection. A runner that is unreachable, is not the paired
/// one or answers with something else counts as unavailable.
pub async fn read<T: DeserializeOwned>(
    host: &dyn RunnerHost,
    expected: Expected,
    read: &ProjectsRead,
) -> MachineRead<T> {
    let Ok(link) = Link::connect(host, expected).await else {
        return MachineRead::Unavailable;
    };
    let answer = ask(host, &link, read).await;
    link.close();
    answer.unwrap_or(MachineRead::Unavailable)
}

async fn ask<T: DeserializeOwned>(
    host: &dyn RunnerHost,
    link: &Link,
    read: &ProjectsRead,
) -> Result<MachineRead<T>, LinkError> {
    if !link
        .hello()
        .capabilities
        .iter()
        .any(|capability| capability == capabilities::WORKSPACE_PROJECTS)
    {
        return Ok(MachineRead::Unsupported);
    }
    let window = window_ms(read);
    let payload =
        serde_json::to_value(read).map_err(|_| LinkError::Refused("unencodable project read"))?;
    let request = Rpc::new(verbs::WORKSPACE_PROJECTS, payload)?.request(
        link,
        RequestClass::BuildRead,
        None,
        window,
    );
    match link
        .exchange(host, HostFrame::Request(request), window)
        .await?
    {
        RunnerFrame::Result { payload, .. } => match serde_json::from_value(payload) {
            Ok(Answer::Ok(answer)) => Ok(MachineRead::Answered(answer)),
            Ok(Answer::Err(Refused { kind })) if refusal_kind(&kind) => {
                Ok(MachineRead::Refused(kind))
            }
            _ => Err(LinkError::Refused("malformed project read")),
        },
        RunnerFrame::Refused {
            refusal: Refusal::Unsupported { .. },
            ..
        } => Ok(MachineRead::Unsupported),
        _ => Err(LinkError::Refused("runner did not answer the project read")),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
