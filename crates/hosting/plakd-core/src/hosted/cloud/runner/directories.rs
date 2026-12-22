//! The workspace picker's directory read (chapter 01 §8.4): one unkeyed
//! `workspace.directories` request on a fresh bound connection, sent only to
//! a runner that advertises the capability. The runner owns the roots and the
//! traversal bounds; this end bounds what it sends and passes on.

use std::rc::Rc;

use plakous::runner::protocol::{
    HostFrame, Operation, Refusal, Request, RequestClass, RunnerFrame, VersionTriple, capabilities,
    verbs,
};
use serde::{Deserialize, Serialize};

use super::channel::{RelayLegOpener, RunnerConfig};
use super::{Expected, Link, LinkError, RunnerHost, digest};

/// Longest query a picker may send, in bytes.
pub const QUERY_BYTES: usize = 256;
/// Longest path this end sends or passes on, in bytes.
pub const PATH_BYTES: usize = 4096;
/// How long the runner may take to answer the listing.
pub const DIRECTORIES_WINDOW_MS: u64 = 10_000;
/// Roots one listing passes on.
const ROOT_LIMIT: usize = 64;
/// Entries one listing passes on: the runner's own bound.
const ENTRY_LIMIT: usize = 200;

/// What a picker asks for. Both fields are optional.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DirectoryQuery {
    /// Case-insensitive filter on each directory's path below its root.
    #[serde(default)]
    pub query: Option<String>,
    /// The directory to list below instead of every root.
    #[serde(default)]
    pub prefix: Option<String>,
}

impl DirectoryQuery {
    /// Decodes a picker's JSON object and checks its bounds: no unknown
    /// key, no control character, and a prefix that is an absolute path.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        // The derived decoder would also take an array as the fields in order.
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        let query: Self = serde_json::from_value(value.is_object().then_some(value)?).ok()?;
        let bounded =
            query.query.as_deref().is_none_or(|query| {
                query.len() <= QUERY_BYTES && !query.chars().any(char::is_control)
            }) && query.prefix.as_deref().is_none_or(absolute_path);
        bounded.then_some(query)
    }
}

fn absolute_path(path: &str) -> bool {
    path.starts_with('/') && path.len() <= PATH_BYTES && !path.chars().any(char::is_control)
}

/// One directory strictly inside a runner root.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryEntry {
    /// Canonical path on the runner.
    pub path: String,
    /// The path's last component.
    pub name: String,
    /// The runner root that holds it.
    pub root: String,
    /// Whether it holds a `.git` entry.
    pub is_git: bool,
    /// Whether it holds a `.jj` directory.
    pub is_jj: bool,
}

/// The runner's bounded listing.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryListing {
    /// The runner's canonical roots.
    pub roots: Vec<String>,
    /// The listed directories, in the runner's order.
    pub entries: Vec<DirectoryEntry>,
    /// Whether the runner reached a bound.
    pub truncated: bool,
}

/// How a directory read ended on a runner that answered.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Directories {
    /// The runner listed directories.
    Listed(DirectoryListing),
    /// The runner refused the prefix.
    Refused {
        /// The runner's workspace refusal, such as `outside_roots`.
        reason: String,
    },
    /// The runner does not implement the listing.
    Unsupported,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
enum Answer {
    Ok(DirectoryListing),
    Err(Refused),
}

/// A workspace refusal: only its kind is passed on.
#[derive(Deserialize)]
struct Refused {
    kind: String,
}

/// Keeps what is well formed: an entry outside the listed roots, or with a
/// path this end would not send back, is dropped rather than passed on.
fn bounded(mut listing: DirectoryListing) -> Result<Directories, LinkError> {
    if listing.entries.len() > ENTRY_LIMIT {
        return Err(LinkError::Refused("directory listing exceeds its bound"));
    }
    listing.roots.retain(|root| absolute_path(root));
    listing.roots.truncate(ROOT_LIMIT);
    let roots = &listing.roots;
    listing.entries.retain(|entry| {
        let below = entry
            .path
            .strip_prefix(entry.root.trim_end_matches('/'))
            .and_then(|below| below.strip_prefix('/'));
        absolute_path(&entry.path)
            && roots.contains(&entry.root)
            && below.is_some_and(|below| below.rsplit('/').next() == Some(entry.name.as_str()))
            && !entry.name.is_empty()
    });
    Ok(Directories::Listed(listing))
}

fn decode(payload: serde_json::Value) -> Result<Directories, LinkError> {
    match serde_json::from_value(payload) {
        Ok(Answer::Ok(listing)) => bounded(listing),
        Ok(Answer::Err(Refused { kind }))
            if !kind.is_empty()
                && kind.len() <= 32
                && kind
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_') =>
        {
            Ok(Directories::Refused { reason: kind })
        }
        _ => Err(LinkError::Refused("malformed directory listing")),
    }
}

/// Binds a fresh connection as `expected`, asks the runner for one listing
/// and closes the connection. A runner that does not advertise the listing
/// is sent no request.
///
/// # Errors
/// Returns a runner that is unreachable, is not the paired runner, did not
/// answer in its window or answered with something other than a listing.
pub async fn list_directories(
    host: &dyn RunnerHost,
    expected: Expected,
    query: &DirectoryQuery,
) -> Result<Directories, LinkError> {
    let link = Link::connect(host, expected).await?;
    let answer = ask(host, &link, query).await;
    link.close();
    answer
}

async fn ask(
    host: &dyn RunnerHost,
    link: &Link,
    query: &DirectoryQuery,
) -> Result<Directories, LinkError> {
    let advertised = &link.hello().capabilities;
    if !advertised
        .iter()
        .any(|capability| capability == capabilities::WORKSPACE_DIRECTORIES)
    {
        return Ok(Directories::Unsupported);
    }
    let operation = Operation {
        verb: verbs::WORKSPACE_DIRECTORIES.to_owned(),
        payload: serde_json::json!({"query": query.query, "prefix": query.prefix}),
    };
    let request = Request {
        request_id: link.next_id(),
        class: RequestClass::BuildRead,
        owner: None,
        deadline_ms: Some(DIRECTORIES_WINDOW_MS),
        digest: digest(&operation)?,
        replay: false,
        age_ms: None,
        operation,
    };
    let frame = HostFrame::Request(request);
    match link.exchange(host, frame, DIRECTORIES_WINDOW_MS).await? {
        RunnerFrame::Result { payload, .. } => decode(payload),
        RunnerFrame::Refused {
            refusal: Refusal::Unsupported { .. },
            ..
        } => Ok(Directories::Unsupported),
        _ => Err(LinkError::Refused("runner did not list directories")),
    }
}

/// Parses `request` and `config`, resolves the paired runner `name`, runs
/// one bounded directory listing and returns the tagged JSON reply.
pub async fn list_directories_json(
    opener: Rc<dyn RelayLegOpener>,
    config: &RunnerConfig,
    version: VersionTriple,
    name: &str,
    instance: String,
    request: &str,
) -> String {
    let kind = |kind: &str| serde_json::json!({ "kind": kind }).to_string();
    let Some(query) = DirectoryQuery::parse(request) else {
        return kind("invalid");
    };
    let Some(route) = config.route(opener, version, name) else {
        return kind("unavailable");
    };
    let expected = route.expected(instance);
    match list_directories(route.host.as_ref(), expected, &query).await {
        Ok(directories) => {
            serde_json::to_string(&directories).unwrap_or_else(|_| kind("unavailable"))
        }
        Err(_) => kind("unavailable"),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
