use super::{IngressRequest, Verdict, method, reject};
use plakd_wire_types::workspace_view::SessionRoute;
use serde::Serialize;

/// Browser operations. HEAD uses the corresponding read without a body.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum BrowserApiRoute {
    /// Read settings and revision.
    GetSettings,
    /// Replace settings conditionally.
    PutSettings {
        /// Canonical decimal revision without quotes.
        expected_revision: String,
    },
    /// Read gateway readiness.
    GatewayStatus,
    /// Request fresh gateway readiness.
    RefreshGatewayStatus,
    /// List gateway accounts.
    GatewayAccounts,
    /// Inspect one gateway account.
    GatewayAccount {
        /// Provider with optional named account.
        account: String,
        /// Explicit refresh rather than a cached read.
        refresh: bool,
    },
    /// One step of signing in to a provider account.
    SignIn {
        /// `offer`, `start`, `complete`, `poll` or `cancel`.
        step: String,
    },
    /// Read paired runner availability.
    RunnersStatus,
    /// Read what every paired machine is doing.
    Machines,
    /// Read what one paired machine is doing, with detail.
    Machine {
        /// Logical runner name.
        runner: String,
    },
    /// Browse one runner's workspace roots.
    RunnerDirectories {
        /// Logical runner name.
        runner: String,
    },
    /// List the projects.
    ListProjects,
    /// Create or replace a project conditionally.
    PutProject {
        /// Project uuid.
        project: String,
        /// Canonical decimal revision without quotes; 0 creates.
        expected_revision: String,
    },
    /// Forget a project conditionally.
    DeleteProject {
        /// Project uuid.
        project: String,
        /// Canonical decimal revision without quotes.
        expected_revision: String,
    },
    /// Find the clones on one runner.
    RunnerClones {
        /// Logical runner name.
        runner: String,
    },
    /// Read the state of one folder on one runner.
    RunnerFolder {
        /// Logical runner name.
        runner: String,
    },
    /// List the GitHub repositories of one runner's `gh` login.
    RunnerRepositories {
        /// Logical runner name.
        runner: String,
    },
    /// Read files, changes or processes in a session.
    SessionRead {
        /// Session identifier.
        session: String,
        /// Validated operation.
        route: String,
    },
}

/// Owner operations passed to Home.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AdminRoute {
    /// Read settings and revision.
    GetSettings,
    /// Replace settings conditionally.
    PutSettings {
        /// Canonical decimal revision without quotes.
        expected_revision: String,
    },
    /// Read gateway readiness.
    GatewayStatus,
    /// Request fresh gateway readiness.
    RefreshGatewayStatus,
    /// Read host diagnostics.
    Diagnostics,
    /// Import a settled session.
    ImportSession {
        /// Rebind a cross-home export to this home's paired runner and latest settings revision.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        adopt: bool,
    },
    /// Export a settled session.
    ExportSession {
        /// Session identifier.
        session: String,
    },
    /// Pair a runner.
    Pair {
        /// Logical runner name.
        runner: String,
    },
    /// Remove a pairing.
    Unpair {
        /// Logical runner name.
        runner: String,
    },
    /// Stage a preview runner pin.
    TestRunnerPin {
        /// Logical runner name.
        runner: String,
    },
}

/// Parse a single strong, canonical settings ETag.
pub fn revision(tag: &str) -> Option<&str> {
    let n = tag.strip_prefix('"')?.strip_suffix('"')?;
    ((1..=20).contains(&n.len())
        && (n == "0" || !n.starts_with('0'))
        && n.bytes().all(|b| b.is_ascii_digit()))
    .then_some(n)
}

fn expected(req: &IngressRequest) -> Verdict<String> {
    req.if_match
        .as_deref()
        .and_then(revision)
        .map(str::to_owned)
        .ok_or_else(|| reject(428, "precondition"))
}

// Match the escaped spelling, not a normalized alias. All API and owner
// segments use closed ASCII grammars, so no percent escape is legal.
fn name(s: &str) -> bool {
    s.len() <= 32
        && s.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn session(s: &str) -> bool {
    s.len() <= 128
        && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(super) enum Endpoint<'a> {
    Settings,
    Status,
    Accounts,
    Account(&'a str),
    SignIn(&'a str),
    Runners,
    Machines,
    Machine(&'a str),
    Directories(&'a str),
    Clones(&'a str),
    Folder(&'a str),
    Repositories(&'a str),
    Projects,
    Project(&'a str),
    Read(&'a str, &'a str),
    Other,
}

pub(super) fn browser(path: &str) -> Endpoint<'_> {
    if let Some(account) = path.strip_prefix("/api/gateway/account/")
        && account.split_once('/').map_or_else(
            || name(account),
            |(provider, label)| name(provider) && name(label),
        )
    {
        return Endpoint::Account(account);
    }
    if let Some(step) = path.strip_prefix("/api/gateway/sign-in/")
        && ["offer", "start", "complete", "poll", "cancel"].contains(&step)
    {
        return Endpoint::SignIn(step);
    }
    if let Some((id, route)) = path
        .strip_prefix("/api/sessions/")
        .and_then(|p| p.split_once('/'))
        && session(id)
        && SessionRoute::parse(route).is_some()
    {
        return Endpoint::Read(id, route);
    }
    if let Some((runner, read)) = path
        .strip_prefix("/api/runners/")
        .and_then(|p| p.split_once('/'))
        && name(runner)
    {
        match read {
            "dirs" => return Endpoint::Directories(runner),
            "clones" => return Endpoint::Clones(runner),
            "folder" => return Endpoint::Folder(runner),
            "repositories" => return Endpoint::Repositories(runner),
            _ => {}
        }
    }
    if let Some(id) = path.strip_prefix("/api/projects/")
        && uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
    {
        return Endpoint::Project(id);
    }
    if let Some(runner) = path.strip_prefix("/api/machines/")
        && name(runner)
    {
        return Endpoint::Machine(runner);
    }
    match path {
        "/api/settings" => Endpoint::Settings,
        "/api/gateway/status" => Endpoint::Status,
        "/api/gateway/accounts" => Endpoint::Accounts,
        "/api/runners/status" => Endpoint::Runners,
        "/api/machines" => Endpoint::Machines,
        "/api/projects" => Endpoint::Projects,
        _ => Endpoint::Other,
    }
}

impl Endpoint<'_> {
    pub(super) fn check_method(&self, verb: &str) -> Verdict<()> {
        let allow = match self {
            Self::Directories(_) | Self::Folder(_) | Self::Read(..) | Self::SignIn(_) => "POST",
            Self::Project(_) => "PUT, DELETE",
            Self::Settings => "GET, HEAD, PUT",
            Self::Status | Self::Account(_) => "GET, HEAD, POST",
            _ => "GET, HEAD",
        };
        check(verb, allow)
    }

    pub(super) fn operation(self, req: &IngressRequest) -> Verdict<BrowserApiRoute> {
        use BrowserApiRoute as Api;
        let refresh = req.method == "POST";
        Ok(match self {
            Self::Settings if req.method == "PUT" => Api::PutSettings {
                expected_revision: expected(req)?,
            },
            Self::Settings => Api::GetSettings,
            Self::Status if refresh => Api::RefreshGatewayStatus,
            Self::Status => Api::GatewayStatus,
            Self::Accounts => Api::GatewayAccounts,
            Self::Account(account) => Api::GatewayAccount {
                account: account.into(),
                refresh,
            },
            Self::SignIn(step) => Api::SignIn { step: step.into() },
            Self::Runners => Api::RunnersStatus,
            Self::Machines => Api::Machines,
            Self::Machine(runner) => Api::Machine {
                runner: runner.into(),
            },
            Self::Directories(runner) => Api::RunnerDirectories {
                runner: runner.into(),
            },
            Self::Clones(runner) => Api::RunnerClones {
                runner: runner.into(),
            },
            Self::Folder(runner) => Api::RunnerFolder {
                runner: runner.into(),
            },
            Self::Repositories(runner) => Api::RunnerRepositories {
                runner: runner.into(),
            },
            Self::Projects => Api::ListProjects,
            Self::Project(project) if req.method == "PUT" => Api::PutProject {
                project: project.into(),
                expected_revision: expected(req)?,
            },
            Self::Project(project) => Api::DeleteProject {
                project: project.into(),
                expected_revision: expected(req)?,
            },
            Self::Read(session, route) => Api::SessionRead {
                session: session.into(),
                route: route.into(),
            },
            Self::Other => return Err(reject(404, "route")),
        })
    }
}

fn check(verb: &str, allow: &'static str) -> Verdict<()> {
    if allow.split(", ").any(|v| v == verb) {
        Ok(())
    } else {
        Err(method(allow))
    }
}

pub(super) fn admin(req: &IngressRequest, preview: bool) -> Verdict<AdminRoute> {
    let verb = req.method.as_str();
    let fields: Vec<_> = req.path.split('/').skip(2).take(4).collect();
    let (allow, operation) = match fields.as_slice() {
        ["settings"] => (
            "GET, PUT",
            if verb == "PUT" {
                AdminRoute::PutSettings {
                    expected_revision: expected(req)?,
                }
            } else {
                AdminRoute::GetSettings
            },
        ),
        ["gateway", "status"] => (
            "GET, POST",
            if verb == "POST" {
                AdminRoute::RefreshGatewayStatus
            } else {
                AdminRoute::GatewayStatus
            },
        ),
        ["diagnostics"] => ("GET", AdminRoute::Diagnostics),
        ["import"] => ("POST", AdminRoute::ImportSession { adopt: false }),
        ["import", "adopt"] => ("POST", AdminRoute::ImportSession { adopt: true }),
        ["sessions", id, "export"] if session(id) => (
            "GET",
            AdminRoute::ExportSession {
                session: (*id).into(),
            },
        ),
        ["runners", r, "pair"] if name(r) => (
            "POST",
            AdminRoute::Pair {
                runner: (*r).into(),
            },
        ),
        ["runners", r, "unpair"] if name(r) => (
            "POST, DELETE",
            AdminRoute::Unpair {
                runner: (*r).into(),
            },
        ),
        ["test", "runner-pins", r] if preview && name(r) => (
            "PUT",
            AdminRoute::TestRunnerPin {
                runner: (*r).into(),
            },
        ),
        _ => return Err(reject(403, "origin")),
    };
    check(verb, allow)?;
    Ok(operation)
}
