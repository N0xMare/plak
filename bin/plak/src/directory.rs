//! The session directory, the host's status and configured hosts.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Subcommand};
use plak_client::config::HostConfig;
use plak_client::{Config, Connection, Error, Host, routes};
use plakd_wire_types::v14::{AttentionReason, SessionRow};
use plakd_wire_types::wire;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{Exit, Failure, Out, Target};

#[derive(Args)]
pub struct LsArgs {
    /// Include archived sessions.
    #[arg(long)]
    pub all: bool,
    /// Keep printing rows as they change.
    #[arg(long)]
    pub watch: bool,
}

#[derive(Args)]
pub struct RmArgs {
    #[command(flatten)]
    pub target: Target,
    /// Retry while the session is busy.
    #[arg(long)]
    pub wait: bool,
    /// How long --wait retries.
    #[arg(long, value_parser = crate::duration, value_name = "DUR", default_value = "5m", requires = "wait")]
    pub timeout: Duration,
}

#[derive(Subcommand)]
pub enum HostCommand {
    /// Add or replace a host.
    #[command(
        after_help = "Example: plak host add local http://127.0.0.1:8788 --bearer-file ~/.local/state/plak-local/browser-token --default"
    )]
    Add(HostAdd),
    /// List configured hosts.
    Ls,
    /// Make a host the default.
    Use { name: String },
    /// Remove a host.
    Rm { name: String },
}

#[derive(Args)]
pub struct HostAdd {
    pub name: String,
    /// The host's web origin.
    pub url: String,
    /// The self-hosted host's browser token file.
    #[arg(long, value_parser = crate::absolute, conflicts_with = "access_file")]
    pub bearer_file: Option<PathBuf>,
    /// The Access service token file: client ID and secret on two lines.
    #[arg(long, value_parser = crate::absolute, conflicts_with = "access_env")]
    pub access_file: Option<PathBuf>,
    /// Take the Access service token from `PLAK_ACCESS_CLIENT_ID` and
    /// `PLAK_ACCESS_CLIENT_SECRET`.
    #[arg(long, conflicts_with = "bearer_file")]
    pub access_env: bool,
    /// The owner's credential file for export, import and diagnostics: the
    /// owner token, or the owner's Access service token ID and secret.
    #[arg(long, value_parser = crate::absolute)]
    pub admin_file: Option<PathBuf>,
    /// The default machine for new sessions.
    #[arg(long)]
    pub machine: Option<String>,
    /// The default workspace for new sessions.
    #[arg(long)]
    pub workspace: Option<String>,
    /// The default profile for new sessions.
    #[arg(long)]
    pub profile: Option<String>,
    /// Make it the default host.
    #[arg(long)]
    pub default: bool,
}

/// The fields of a directory row a listing shows.
pub fn row_object(row: &SessionRow) -> Value {
    json!({"session": row.session, "tree_id": row.node.tree_id, "title": row.title,
        "activity": row.activity, "residency": row.residency, "machine": row.runner.name,
        "workspace": row.workspace, "profile": row.profile, "archived": row.archived,
        "attention": row.attention, "preview": row.preview.as_ref().map(plakd_wire_types::v14::SessionPreview::as_str),
        "updated_at": row.updated_at})
}

/// What a line adds to the activity of a session that waits for a recovery.
pub fn recovery(row: &SessionRow) -> &'static str {
    let needed =
        |reason: &AttentionReason| matches!(reason, AttentionReason::RecoveryRequired { .. });
    if row.attention.iter().any(needed) {
        ", needs recovery"
    } else {
        ""
    }
}

fn row_line(row: &SessionRow) -> String {
    let activity = serde_json::to_value(row.activity)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    let label = row
        .title
        .clone()
        .or_else(|| {
            row.preview
                .as_ref()
                .map(|preview| preview.as_str().to_owned())
        })
        .unwrap_or_default();
    let label: String = label.chars().take(60).collect();
    let archived = if row.archived { " archived" } else { "" };
    format!(
        "{}  {activity}{}{archived}  {}  {label}",
        row.session,
        recovery(row),
        row.runner.name
    )
}

pub async fn ls(out: &Out, host: Option<&str>, args: LsArgs) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let print = |row: &SessionRow| {
        if out.json {
            out.object(&row_object(row));
        } else {
            out.line(&row_line(row));
        }
    };
    if !args.watch {
        let rows = connection
            .sessions(args.all)
            .await
            .map_err(|error| Failure::from_error("list sessions", &error))?;
        rows.iter().for_each(print);
        return Ok(Exit::Completed);
    }
    let attachment = connection
        .watch(args.all)
        .await
        .map_err(|error| Failure::from_error("watch sessions", &error))?;
    loop {
        let frame = connection
            .next()
            .await
            .map_err(|error| Failure::from_error("watch sessions", &error))?;
        if let plakd_wire_types::v14::HostFrame::Shared(shared) = &frame
            && let wire::HostFrame::Detached { attachment: seen } = shared.as_inner()
            && *seen == attachment
        {
            return Err(Failure::new(
                Exit::Refused,
                "the host ended the directory watch",
            ));
        }
        if let plakd_wire_types::v14::HostFrame::Draft(draft) = &frame
            && let plakd_wire_types::v14::HostFrameV14::Directory {
                attachment: seen,
                rows,
                ..
            } = &**draft
            && *seen == attachment
        {
            rows.iter().for_each(print);
        }
    }
}

/// Deletes `session`, retrying a busy refusal until `wait` passes.
pub async fn delete(
    connection: &mut Connection,
    session: &str,
    wait: Option<Duration>,
) -> Result<(), Error> {
    let deadline = wait.map(|wait| Instant::now() + wait);
    loop {
        let result = connection
            .call(wire::Op::DeleteSession {
                session: session.to_owned(),
                abandon_children: false,
                abandon_jobs: false,
            })
            .await;
        match result {
            Err(Error::Refused(refusal))
                if refusal.busy() && deadline.is_some_and(|deadline| Instant::now() < deadline) =>
            {
                if let Some(at) = deadline {
                    tokio::time::sleep_until(at.min(Instant::now() + Duration::from_secs(1))).await;
                    if Instant::now() >= at {
                        return Err(Error::Refused(refusal));
                    }
                }
            }
            Err(error) => return Err(error),
            Ok(_) => return Ok(()),
        }
    }
}

pub async fn rm(out: &Out, host: Option<&str>, args: RmArgs) -> Result<Exit, Failure> {
    let (mut connection, row) = crate::session(host, &args.target).await?;
    delete(
        &mut connection,
        &row.session,
        args.wait.then_some(args.timeout),
    )
    .await
    .map_err(|error| {
        let failure = Failure::after_send("delete the session", &error);
        match &error {
            Error::Refused(refusal) if refusal.busy() => failure.hint(format!(
                "plak interrupt {0}, or plak rm {0} --wait",
                row.session
            )),
            _ => failure,
        }
    })?;
    if out.json {
        out.object(&json!({"type": "deleted", "session": row.session}));
    } else {
        out.line(&format!("deleted {}", row.session));
    }
    Ok(Exit::Completed)
}

pub async fn status(out: &Out, host: Option<&str>) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let connection = crate::connect(&host).await?;
    let welcome = connection.welcome().clone();
    let gateway = routes::get(&host, "/api/gateway/accounts")
        .await
        .map_err(|error| Failure::from_error("read the gateway", &error))?;
    let runners = routes::get(&host, "/api/runners/status")
        .await
        .map_err(|error| Failure::from_error("read the machines", &error))?;
    if out.json {
        out.object(&json!({"type": "status", "host": host.name, "url": host.origin(),
            "proto": welcome.proto, "binary_id": welcome.binary_id,
            "host_generation": welcome.host_generation.to_string(), "gateway": gateway, "runners": runners["runners"]}));
        return Ok(Exit::Completed);
    }
    out.line(&format!(
        "host {} {} protocol {} build {}",
        host.name,
        host.origin(),
        welcome.proto,
        welcome.binary_id
    ));
    let accounts = gateway["accounts"].as_array().cloned().unwrap_or_default();
    let ready = accounts
        .iter()
        .filter(|account| account["ready"] == true)
        .count();
    out.line(&format!(
        "gateway {}: {} accounts, {ready} ready",
        gateway["gateway"].as_str().unwrap_or("unknown"),
        accounts.len()
    ));
    for runner in runners["runners"].as_array().into_iter().flatten() {
        let presence = match runner["online"].as_bool() {
            Some(true) => "online",
            Some(false) => "offline",
            None => "unknown",
        };
        out.line(&format!(
            "machine {} {presence} ({})",
            runner["name"].as_str().unwrap_or_default(),
            runner["runner_id"].as_str().unwrap_or_default()
        ));
    }
    Ok(Exit::Completed)
}

pub fn host_command(out: &Out, command: HostCommand) -> Result<Exit, Failure> {
    let failed = |error| Failure::from_error("config", &error);
    let path = Config::path().map_err(failed)?;
    match command {
        HostCommand::Add(add) => {
            let entry = HostConfig {
                url: add.url.trim_end_matches('/').to_owned(),
                bearer_file: add.bearer_file,
                access_file: add.access_file,
                access_env: add.access_env,
                admin_file: add.admin_file,
                machine: add.machine,
                workspace: add.workspace,
                profile: add.profile,
            };
            Host::new(add.name.clone(), entry.clone())
                .map_err(|error| Failure::from_error("host add", &error))?;
            let mut edit = Config::edit(&path).map_err(failed)?;
            edit.config.hosts.insert(add.name.clone(), entry);
            if add.default || edit.config.default.is_none() {
                edit.config.default = Some(add.name);
            }
            edit.save().map_err(failed)?;
        }
        HostCommand::Ls => {
            let config = Config::load(&path).map_err(failed)?;
            for (name, entry) in &config.hosts {
                let default = config.default.as_deref() == Some(name.as_str());
                if out.json {
                    out.object(&json!({"name": name, "default": default, "url": entry.url,
                        "machine": entry.machine, "workspace": entry.workspace, "profile": entry.profile}));
                } else {
                    let mark = if default { "*" } else { " " };
                    let defaults: Vec<String> = [
                        entry
                            .machine
                            .as_ref()
                            .map(|value| format!("machine={value}")),
                        entry
                            .workspace
                            .as_ref()
                            .map(|value| format!("workspace={value}")),
                        entry
                            .profile
                            .as_ref()
                            .map(|value| format!("profile={value}")),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    out.line(
                        format!("{mark} {name}  {}  {}", entry.url, defaults.join(" ")).trim_end(),
                    );
                }
            }
        }
        HostCommand::Use { name } => {
            let mut edit = Config::edit(&path).map_err(failed)?;
            if !edit.config.hosts.contains_key(&name) {
                return Err(Failure::usage(format!("no host named {name}")).hint("plak host ls"));
            }
            edit.config.default = Some(name);
            edit.save().map_err(failed)?;
        }
        HostCommand::Rm { name } => {
            let mut edit = Config::edit(&path).map_err(failed)?;
            if edit.config.hosts.remove(&name).is_none() {
                return Err(Failure::usage(format!("no host named {name}")).hint("plak host ls"));
            }
            if edit.config.default.as_deref() == Some(name.as_str()) {
                edit.config.default = None;
            }
            edit.save().map_err(failed)?;
        }
    }
    Ok(Exit::Completed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;

    #[test]
    fn a_session_that_waits_for_a_recovery_says_so() {
        let row = |attention: Value| -> SessionRow {
            serde_json::from_value(json!({
                "session": "s", "node": {"tree_id": "t", "agent_id": "t"}, "title": "fix it",
                "workspace": "/w", "runner": {"name": "box", "runner_id": "r"},
                "runner_status": {"status": "unknown"}, "attention": attention,
                "cost_root": {"status": "unknown"},
                "cost_tree": {"cost": {"status": "unknown"}, "complete": false},
                "activity_seq": 1, "archived": false, "superseded_by": null, "differences": [],
                "created_at": 1, "updated_at": 2, "residency": "dormant", "activity": "idle",
                "live_work": plakd_wire_types::v14::LiveWork::default(), "environment": "host"
            }))
            .unwrap()
        };
        let stuck = json!([{"reason": "recovery_required", "since": 1}]);
        assert_eq!(
            row_line(&row(stuck)),
            "s  idle, needs recovery  box  fix it"
        );
        assert_eq!(row_line(&row(json!([]))), "s  idle  box  fix it");
    }
}
