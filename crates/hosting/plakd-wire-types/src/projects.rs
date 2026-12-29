//! Projects: the bodies of the hosted Home's `/api/projects` and
//! `/api/runners/<name>/{clones,folder,repositories}` routes (chapter 02
//! section 4.5), and the `workspace.projects` payloads a runner answers
//! (chapter 01 section 8.4). One definition serves the client, the host and
//! the runner.
//!
//! A repository address reaches `git` as an argument, so nothing here holds
//! one that [`Repository::parse`] did not admit.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// The capability a client names in `hello.caps` to be sent project state,
/// and a host that serves projects then names in `welcome.caps`.
pub const CAPABILITY: &str = "projects";
/// Longest repository address, in bytes.
pub const ADDRESS_BYTES: usize = 1024;
/// Longest project name, in bytes.
pub const NAME_BYTES: usize = 128;
/// Longest folder path, in bytes.
pub const FOLDER_BYTES: usize = 4096;
/// Most machines one project names a main folder on.
pub const MAX_FOLDERS: usize = 64;
/// Most needs one project lists.
pub const MAX_NEEDS: usize = 16;
/// Most projects one host stores.
pub const MAX_PROJECTS: usize = 500;
/// Most clones one machine reports.
pub const MAX_CLONES: usize = 200;
/// Most linked checkouts one clone reports.
pub const MAX_CHECKOUTS: usize = 100;
/// Most remotes one clone reports.
pub const MAX_REMOTES: usize = 16;
/// Most GitHub repositories one machine lists.
pub const MAX_REPOSITORIES: usize = 300;

/// A repository address Plak passes to `git`: `https://`, `ssh://`,
/// `user@host:path`, or `file:///` for one on the machine itself. It never
/// holds a password, a token, a query, or anything `git` could read as an
/// option or a remote helper.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Repository(String);

impl Repository {
    /// Admits `address`, or says what is wrong with it.
    ///
    /// # Errors
    /// Returns why the address is refused, without repeating it: it may hold
    /// a credential.
    pub fn parse(address: &str) -> Result<Self, &'static str> {
        if address.is_empty() || address.len() > ADDRESS_BYTES {
            return Err("a repository address is between 1 and 1024 bytes");
        }
        if !address.bytes().all(|byte| byte.is_ascii_graphic())
            || address.contains(['\\', '"', '\'', '`', '<', '>', '|', '^', '{', '}'])
        {
            return Err("a repository address holds only plain URL characters");
        }
        if address.contains(['?', '#']) {
            return Err("a repository address has no query or fragment");
        }
        let (_, host, path) = split(address)
            .ok_or("use an https://, ssh://, user@host:path or file:/// repository address")?;
        if !host.is_empty() && !valid_host(host) {
            return Err("the repository address names no valid host");
        }
        let named = path
            .trim_end_matches('/')
            .split('/')
            .filter(|part| !part.is_empty());
        if named.clone().any(|part| part == "." || part == "..") {
            return Err("the repository address has a relative path segment");
        }
        let repository = Self(address.to_owned());
        if !valid_directory(repository.directory()) {
            return Err("the repository address ends in no usable folder name");
        }
        Ok(repository)
    }

    /// The exact address.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The folder a clone of it gets: its last path segment without `.git`.
    #[must_use]
    pub fn directory(&self) -> &str {
        let path = split(&self.0).map_or("", |(_, _, path)| path);
        let last = path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default();
        last.strip_suffix(".git").unwrap_or(last)
    }

    /// What two addresses of one repository share: `host/path`, whichever
    /// of HTTPS and SSH reaches it, without the port that scheme has anyway.
    /// The host's case is folded, and the path's too on github.com, which
    /// ignores it.
    #[must_use]
    pub fn key(&self) -> String {
        let (_, host, path) = split(&self.0).unwrap_or(("", "", ""));
        let host = host.to_ascii_lowercase();
        let port = if self.0.starts_with("https://") {
            ":443"
        } else {
            ":22"
        };
        let host = host.strip_suffix(port).unwrap_or(&host);
        let path = path.trim_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        if host == "github.com" {
            format!("{host}/{}", path.to_ascii_lowercase())
        } else {
            format!("{host}/{path}")
        }
    }

    /// The path of a repository on the machine itself.
    #[must_use]
    pub fn local_path(&self) -> Option<&Path> {
        self.0.strip_prefix("file://").map(Path::new)
    }
}

/// The user, host and path of an address in one of the admitted forms.
fn split(address: &str) -> Option<(&str, &str, &str)> {
    if let Some(path) = address.strip_prefix("file://") {
        // git decodes `%2e` here, after Plak checked the path as written.
        return (path.starts_with('/') && !path.contains('%')).then_some(("", "", path));
    }
    if let Some(rest) = address.strip_prefix("https://") {
        // User information, where a token would be, is no part of a host.
        let (host, path) = rest.split_once('/')?;
        return (!host.is_empty()).then_some(("", host, path));
    }
    let (authority, path) = match address.strip_prefix("ssh://") {
        Some(rest) => rest.split_once('/')?,
        // `transport::address` names a remote helper, and `scheme://` an
        // unlisted transport.
        None if address.contains("::") || address.contains("://") => return None,
        None => address
            .split_once(':')
            .filter(|(host, _)| host.contains('@'))?,
    };
    let (user, host) = authority.split_once('@').unwrap_or(("", authority));
    let plain = !authority.starts_with('@')
        && user
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
    (plain && !user.starts_with('-') && !host.is_empty() && !path.is_empty())
        .then_some((user, host, path))
}

fn valid_host(host: &str) -> bool {
    let (name, port) = host.split_once(':').unwrap_or((host, "1"));
    name.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
        && name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && port.parse::<u16>().is_ok_and(|port| port != 0)
}

fn valid_directory(name: &str) -> bool {
    (1..=100).contains(&name.len())
        && !name.starts_with(['.', '-'])
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

impl TryFrom<String> for Repository {
    type Error = &'static str;

    fn try_from(address: String) -> Result<Self, Self::Error> {
        Self::parse(&address)
    }
}

impl From<Repository> for String {
    fn from(repository: Repository) -> Self {
        repository.0
    }
}

/// A project's one main folder on one machine.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectFolder {
    /// The machine's stable id, as `runner_id` in `/api/runners/status`.
    pub runner_id: String,
    /// The canonical folder on it.
    pub path: String,
}

/// What a client saves: the body of `PUT /api/projects/<id>`, whole.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectDraft {
    /// Display name.
    pub name: String,
    /// The repository. No two projects share one ([`Repository::key`]).
    pub repository: Repository,
    /// At most one main folder per machine.
    #[serde(default)]
    pub folders: Vec<ProjectFolder>,
    /// The agent profile a session of it starts with unless it names another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// What it needs of a machine, such as `macos` or `nvidia-gpu`.
    #[serde(default)]
    pub needs: Vec<String>,
}

impl ProjectDraft {
    /// Checks every bound the types do not.
    ///
    /// # Errors
    /// Returns the first rule the draft breaks.
    pub fn validate(&self) -> Result<(), &'static str> {
        let plain = |text: &str, bytes: usize| {
            !text.trim().is_empty() && text.len() <= bytes && !text.chars().any(char::is_control)
        };
        if !plain(&self.name, NAME_BYTES) {
            return Err("a project name is one line of 1 to 128 bytes");
        }
        if self
            .profile
            .as_deref()
            .is_some_and(|profile| !plain(profile, NAME_BYTES))
        {
            return Err("a profile name is one line of 1 to 128 bytes");
        }
        if self.folders.len() > MAX_FOLDERS
            || self.folders.iter().any(|folder| {
                !plain(&folder.runner_id, NAME_BYTES)
                    || !folder.path.starts_with('/')
                    || !plain(&folder.path, FOLDER_BYTES)
            })
        {
            return Err("a folder names a machine and an absolute path");
        }
        let mut machines: Vec<_> = self
            .folders
            .iter()
            .map(|folder| &folder.runner_id)
            .collect();
        machines.sort_unstable();
        machines.dedup();
        if machines.len() != self.folders.len() {
            return Err("a project has one main folder per machine");
        }
        if self.needs.len() > MAX_NEEDS
            || !self.needs.iter().all(|need| {
                (1..=32).contains(&need.len())
                    && need.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                    })
            })
        {
            return Err("a need is 1 to 32 lowercase letters, digits and dashes");
        }
        Ok(())
    }
}

/// One stored project.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    /// The uuid the creating client drew.
    pub id: String,
    /// Raised by every change; `If-Match` names it.
    pub revision: u64,
    /// Display name.
    pub name: String,
    /// The repository.
    pub repository: Repository,
    /// Its main folders, by machine id.
    pub folders: Vec<ProjectFolder>,
    /// Default agent profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// What it needs of a machine.
    pub needs: Vec<String>,
    /// Unix milliseconds.
    pub created_at: u64,
    /// Unix milliseconds.
    pub updated_at: u64,
}

/// `GET /api/projects`, by name.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectList {
    /// Every project.
    pub projects: Vec<Project>,
}

/// Why a project was not saved.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectRefusalKind {
    /// The body breaks a rule its message names.
    Invalid,
    /// Another project has this repository.
    RepositoryTaken,
    /// Another project has this folder.
    FolderTaken,
    /// The host stores [`MAX_PROJECTS`].
    Full,
    /// No paired machine has the folder's `runner_id`.
    UnknownMachine,
    /// The machine could not be asked about the folder; try again.
    MachineUnavailable,
    /// The machine's runner is too old to be asked about projects.
    MachineUnsupported,
    /// The machine does not serve the folder, or its git data leads elsewhere.
    FolderRefused,
    /// The folder is no clone, or a worktree or workspace of another folder.
    NotMainFolder,
    /// No remote of the folder is the project's repository.
    OtherRepository,
}

/// The JSON body of a refused save.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRefusal {
    /// The closed reason.
    pub error: ProjectRefusalKind,
    /// A sentence for the user.
    pub message: String,
}

/// The project a session belongs to, on its directory row.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SessionProject {
    /// The project's id.
    pub id: String,
    /// Its display name.
    pub name: String,
}

/// One `workspace.projects` read, sent only to a runner that advertises the
/// `workspace-projects` capability. None of them changes a file.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProjectsRead {
    /// The clones below the machine's roots, as [`CloneListing`].
    Clones,
    /// The state of one folder, as [`FolderState`]; also the body of
    /// `POST /api/runners/<name>/folder` without its `op`.
    Folder {
        /// The folder, inside a root.
        path: String,
    },
    /// The main folder of the checkout that holds a folder, and its remotes,
    /// as [`FolderState`] without what git has to work out.
    MainFolder {
        /// The folder, inside a root.
        path: String,
    },
    /// Where a new clone goes, as [`CloneTarget`].
    CloneTarget {
        /// What would be cloned.
        repository: Repository,
    },
    /// The GitHub repositories of the machine's `gh` login, as
    /// [`GithubListing`].
    Repositories,
}

/// The body of `POST /api/runners/<name>/folder`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FolderRequest {
    /// The folder, inside one of the machine's roots.
    pub path: String,
}

/// One remote of a clone. A remote [`Repository::parse`] does not admit is
/// left out; user information is removed first.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CloneRemote {
    /// Its name, such as `origin`.
    pub name: String,
    /// Its address.
    pub repository: Repository,
}

/// How a checkout is linked to its main folder.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutKind {
    /// A git worktree.
    Worktree,
    /// A jj workspace.
    Workspace,
}

/// A git worktree or jj workspace of a clone.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkedCheckout {
    /// Its folder.
    pub path: String,
    /// What made it.
    pub kind: CheckoutKind,
}

/// One clone on a machine: a main folder, never a worktree or workspace.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FoundClone {
    /// Its canonical folder.
    pub path: String,
    /// Its remotes, by name.
    pub remotes: Vec<CloneRemote>,
    /// The worktrees and workspaces that belong to it, inside the roots.
    pub checkouts: Vec<LinkedCheckout>,
    /// The stored project whose repository one of the remotes is. The host
    /// adds it; a runner knows no projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// The clones a machine found.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CloneListing {
    /// By folder. One the machine refuses to read is left out.
    pub clones: Vec<FoundClone>,
    /// Whether a bound left some out.
    pub truncated: bool,
}

/// How far a folder is from its remote, as last fetched. Reading it fetches
/// nothing.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDistance {
    /// The remote branch compared with, such as `origin/main`: the
    /// branch's upstream, else the default branch of `origin`.
    pub branch: String,
    /// Commits on the remote branch that the folder lacks.
    pub behind: u64,
    /// Commits in the folder that the remote branch lacks.
    pub ahead: u64,
    /// When the clone last fetched, in Unix milliseconds; unknown before the
    /// first fetch after the clone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<u64>,
}

/// The state of one folder.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FolderState {
    /// The canonical folder.
    pub path: String,
    /// The main folder it belongs to: itself for a clone, another for a
    /// worktree or workspace, absent when it is no checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    /// The clone's remotes, by name.
    pub remotes: Vec<CloneRemote>,
    /// The branch checked out; absent when none is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// How many files have uncommitted changes, untracked ones included.
    /// Absent when git cannot say without running the repository's filters
    /// or following a repository inside the folder. jj leaves those out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncommitted: Option<u64>,
    /// The distance from the remote; absent without a fetched remote branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteDistance>,
}

/// Where a new clone would go.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CloneTarget {
    /// The repository's folder name inside the machine's first root.
    pub path: String,
    /// Whether something else is there already, so nothing can be cloned to
    /// it. A clone of the repository that Plak made there does not count.
    pub exists: bool,
}

/// One GitHub repository.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GithubRepository {
    /// `owner/name`.
    pub name: String,
    /// Its HTTPS address, which the machine's `gh` login can clone.
    pub https: Repository,
    /// Its SSH address, for a machine with an SSH key instead.
    pub ssh: Repository,
    /// Whether it is private.
    pub private: bool,
}

/// What the machine's `gh` answered. It never carries a token or `gh`'s own
/// error text.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum GithubListing {
    /// The repositories, most recently pushed first.
    Listed {
        /// Those the login owns, collaborates on or reaches through an
        /// organization.
        repositories: Vec<GithubRepository>,
        /// Whether a bound left some out.
        truncated: bool,
    },
    /// The machine has no `gh`.
    NotInstalled,
    /// `gh` has no login; `gh auth login` on the machine adds one.
    NotLoggedIn,
    /// `gh` could not list them, such as without a network.
    Failed,
}

/// A host route's answer to one read of one machine.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "answer", rename_all = "snake_case")]
pub enum MachineRead<T> {
    /// The machine answered.
    Answered(T),
    /// The machine does not serve the folder. The reason is its workspace
    /// refusal, such as `outside_roots` or `not_found`, or for a checkout
    /// whose git data leads elsewhere `linked_git`, `redirected_git`,
    /// `unchecked_git` or `no_checkout`.
    Refused(String),
    /// The machine's runner is too old for this read; update it.
    Unsupported,
    /// The machine did not answer.
    Unavailable,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
