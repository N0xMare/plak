//! What a host offers: machines, profiles, accounts and settings, plus the
//! protocol schema and the agent skill this build carries.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use jiff::{Timestamp, tz::TimeZone};
use plak_client::routes;
use serde_json::{Value, json};

use crate::{Exit, Failure, Out};

/// The `plak` agent skill, compiled in so it matches this build.
const SKILL: &str = include_str!("../skills/plak/SKILL.md");

#[derive(Subcommand)]
pub enum MachinesCommand {
    /// List directories on a machine to find a workspace.
    #[command(after_help = "Example: plak machines dirs worker-1 /home/me/dev")]
    Dirs {
        machine: String,
        /// An absolute path inside one of its roots; none lists every root.
        #[arg(value_parser = crate::absolute)]
        path: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum AccountsCommand {
    /// Refresh due subscription tokens, then read again.
    #[command(after_help = "Example: plak accounts refresh claude")]
    Refresh { account: Option<String> },
}

#[derive(Subcommand)]
pub enum SettingsCommand {
    /// Print `{"revision", "document"}`.
    #[command(after_help = "Example: plak settings get > settings.json")]
    Get,
    /// Push a file in the same shape; refused if the revision moved.
    #[command(
        alias = "push",
        after_help = "Example: plak settings put settings.json"
    )]
    Put {
        file: PathBuf,
        /// Keep the target host's current `principals` and push against its current revision.
        #[arg(long)]
        preserve_principals: bool,
    },
}

#[derive(Subcommand)]
pub enum WireCommand {
    /// Print the protocol 14 JSON Schema of this build.
    Schema,
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

/// Why a directory listing came back without entries: the host answers a
/// listing the runner refused, cannot give or did not answer with an empty
/// `entries` and one of these fields.
fn listing_failure(machine: &str, listing: &Value) -> Option<Failure> {
    if let Some(reason) = listing.get("refused").filter(|reason| !reason.is_null()) {
        let reason = reason
            .as_str()
            .map_or_else(|| reason.to_string(), str::to_owned);
        return Some(
            Failure::new(
                Exit::Refused,
                format!("list directories: {machine} refused the path: {reason}"),
            )
            .hint(format!("plak machines dirs {machine}")),
        );
    }
    if listing["unsupported"] == true {
        return Some(Failure::new(
            Exit::Refused,
            format!("list directories: {machine} cannot list directories"),
        ));
    }
    if listing["unavailable"] == true {
        return Some(
            Failure::new(
                Exit::Connect,
                format!("list directories: {machine} did not answer"),
            )
            .hint("plak machines"),
        );
    }
    None
}

pub async fn machines(
    out: &Out,
    host: Option<&str>,
    command: Option<MachinesCommand>,
) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    if let Some(MachinesCommand::Dirs { machine, path }) = command {
        let body = path.map_or_else(|| json!({}), |path| json!({"prefix": path}));
        let listing = routes::post(&host, &format!("/api/runners/{machine}/dirs"), &body)
            .await
            .map_err(|error| {
                Failure::from_error("list directories", &error).hint("plak machines")
            })?;
        if let Some(failure) = listing_failure(&machine, &listing) {
            return Err(failure);
        }
        for entry in listing["entries"].as_array().into_iter().flatten() {
            if out.json {
                out.object(entry);
            } else {
                let vcs = [("git", "is_git"), ("jj", "is_jj")]
                    .iter()
                    .filter(|(_, key)| entry[*key] == true)
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
                    .join(" ");
                out.line(format!("{}  {vcs}", text(entry, "path")).trim_end());
            }
        }
        if listing["truncated"] == true {
            out.note("the listing was truncated; give a deeper PATH");
        }
        return Ok(Exit::Completed);
    }
    let status = routes::get(&host, "/api/runners/status")
        .await
        .map_err(|error| Failure::from_error("read the machines", &error))?;
    for runner in status["runners"].as_array().into_iter().flatten() {
        if out.json {
            out.object(runner);
            continue;
        }
        let presence = match runner["online"].as_bool() {
            Some(true) => "online",
            Some(false) => "offline",
            None => "unknown",
        };
        let roots = runner["roots"].as_array().map_or_else(
            || "roots unknown".to_owned(),
            |roots| {
                let roots: Vec<&str> = roots.iter().filter_map(Value::as_str).collect();
                format!("roots {}", roots.join(", "))
            },
        );
        // Hosted channels in use, of those the runner admits, while online.
        let channels = match (runner["channels"].as_u64(), runner["channel_cap"].as_u64()) {
            (Some(used), Some(cap)) if presence == "online" => format!("  channels {used}/{cap}"),
            (Some(used), None) if presence == "online" => format!("  channels {used}"),
            _ => String::new(),
        };
        out.line(&format!(
            "{}  {presence}{channels}{}  {roots}",
            text(runner, "name"),
            load_text(&runner["load"])
        ));
    }
    Ok(Exit::Completed)
}

/// What a runner last reported of its machine: running jobs, the one-minute
/// load average and memory in use of the total, each left out when unknown.
fn load_text(load: &Value) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    if let Some(jobs) = load["jobs"].as_u64() {
        let _ = write!(text, "  jobs {jobs}");
    }
    if let Some(load1) = load["load1"].as_f64() {
        let _ = write!(text, "  load {load1:.2}");
    }
    if let (Some(used), Some(total)) = (load["mem_used"].as_f64(), load["mem_total"].as_f64()) {
        let gib = f64::from(1u32 << 30);
        let _ = write!(text, "  mem {:.1}/{:.1} GiB", used / gib, total / gib);
    }
    text
}

/// A template's readiness as one word, with the reason a not-ready one gives.
pub fn readiness(readiness: &plakd_wire_types::v14::TemplateReadiness) -> String {
    use plakd_wire_types::v14::TemplateReadiness;
    match readiness {
        TemplateReadiness::Ready => "ready".to_owned(),
        TemplateReadiness::NotEvaluated => "not_evaluated".to_owned(),
        TemplateReadiness::NotReady { reason } => format!("not_ready: {reason}"),
    }
}

pub async fn profiles(out: &Out, host: Option<&str>) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let options = connection
        .options()
        .await
        .map_err(|error| Failure::from_error("read the session options", &error))?;
    let current = options.profiles.current.as_deref();
    for profile in &options.profiles.rows {
        let root = &profile.root;
        if out.json {
            let mut object = serde_json::to_value(profile).unwrap_or_default();
            object["type"] = "profile".into();
            object["current"] = (current == Some(profile.id.as_str())).into();
            out.object(&object);
        } else {
            let mark = if current == Some(profile.id.as_str()) {
                "*"
            } else {
                " "
            };
            out.line(&format!(
                "{mark} profile {}  {}/{}",
                profile.id, root.account, root.model
            ));
        }
    }
    for template in &options.templates {
        let readiness = readiness(&template.readiness);
        if out.json {
            let mut object = serde_json::to_value(template).unwrap_or_default();
            object["type"] = "template".into();
            out.object(&object);
        } else {
            out.line(&format!(
                "  template {}  {}/{}  {readiness}",
                template.name, template.account, template.model
            ));
        }
    }
    for kind in &options.accounts {
        for account in &kind.rows {
            if out.json {
                out.object(&json!({"type": "account", "kind": kind.kind,
                    "account": account.account, "ready": account.ready}));
            } else {
                let ready = if account.ready { "ready" } else { "not ready" };
                out.line(&format!(
                    "  account {}={}  {ready}",
                    kind.kind, account.account
                ));
            }
        }
    }
    if !options.profiles.diagnostics.is_empty() && !out.json {
        for diagnostic in &options.profiles.diagnostics {
            out.note(diagnostic);
        }
    }
    Ok(Exit::Completed)
}

/// A limit's reset on the clock of `zone`, labelled UTC when the machine's
/// zone is unknown. Text that is no instant prints as it came: a gateway
/// older than this build sends a time already written out.
fn reset_text(sent: &str, zone: &TimeZone) -> String {
    let Ok(at) = sent.parse::<Timestamp>() else {
        return sent.to_owned();
    };
    let label = if zone.is_unknown() { " UTC" } else { "" };
    let at = at.to_zoned(zone.clone());
    format!("{}{label}", at.strftime("%H:%M on %-d %b"))
}

/// One account row with its allowance meters.
fn account_line(row: &Value, zone: &TimeZone) -> String {
    let ready = if row["ready"] == true {
        "ready"
    } else {
        "not ready"
    };
    let mut line = format!(
        "{}  {}  {}  {ready}",
        text(row, "account"),
        text(row, "provider"),
        text(row, "status")
    );
    // Readiness is the credential's; an allowance with nothing left is its
    // own fact.
    if exhausted(&row["allowance"]) {
        line.push_str("  exhausted");
    }
    for meter in row["allowance"]["meters"].as_array().into_iter().flatten() {
        if let Some(group) = meter["group"].as_str() {
            let _ = write!(line, "  {group}:");
        }
        let _ = write!(line, "  {}", text(meter, "label"));
        if let Some(used) = meter["percent_used"].as_u64() {
            let _ = write!(line, " {used}% used");
        }
        if let Some(resets) = meter["resets_at"].as_str() {
            let _ = write!(line, " resets {}", reset_text(resets, zone));
        }
    }
    line
}

/// Whether an account's allowance has nothing left: a meter at its limit,
/// or a key with none of its credit limit left.
fn exhausted(allowance: &Value) -> bool {
    let at_limit = allowance["meters"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|meter| {
            meter["percent_used"].as_u64().map_or_else(
                || meter["percent_left"].as_u64() == Some(0),
                |used| used >= 100,
            )
        });
    at_limit
        || allowance["remaining_usd"]
            .as_f64()
            .is_some_and(|left| left <= 0.0)
}

pub async fn accounts(
    out: &Out,
    host: Option<&str>,
    command: Option<AccountsCommand>,
) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let (reply, rows) = match command {
        None => {
            let reply = routes::get(&host, "/api/gateway/status").await;
            let reply = reply.map_err(|error| Failure::from_error("read the accounts", &error))?;
            let rows = reply["accounts"].as_array().cloned();
            (reply, rows)
        }
        Some(AccountsCommand::Refresh { account: None }) => {
            let reply = routes::post(&host, "/api/gateway/status", &json!({})).await;
            let reply =
                reply.map_err(|error| Failure::after_send("refresh the accounts", &error))?;
            let rows = reply["accounts"].as_array().cloned();
            (reply, rows)
        }
        Some(AccountsCommand::Refresh {
            account: Some(account),
        }) => {
            let path = format!("/api/gateway/account/{account}");
            let reply = routes::post(&host, &path, &json!({}))
                .await
                .map_err(|error| {
                    Failure::after_send(&format!("refresh {account}"), &error).hint("plak accounts")
                })?;
            let rows = reply.get("account").map(|row| vec![row.clone()]);
            (reply, rows)
        }
    };
    let Some(rows) = rows else {
        let error = reply["accounts_error"]
            .as_str()
            .or_else(|| reply["error"].as_str())
            .unwrap_or("unavailable");
        // A reachable gateway that refuses the read is a refusal, not a
        // failed connection.
        let gateway = reply["gateway"].as_str().unwrap_or("unreachable");
        let exit = if gateway == "reachable" {
            Exit::Refused
        } else {
            Exit::Connect
        };
        return Err(Failure {
            refusal: (exit == Exit::Refused).then(|| error.to_owned()),
            ..Failure::new(
                exit,
                format!("the gateway is {gateway} and listed no accounts: {error}"),
            )
            .hint("plak status")
        });
    };
    let zone = TimeZone::system();
    for row in &rows {
        if out.json {
            out.object(row);
        } else {
            out.line(&account_line(row, &zone));
        }
    }
    Ok(Exit::Completed)
}

pub async fn settings(
    out: &Out,
    host: Option<&str>,
    command: SettingsCommand,
) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    match command {
        SettingsCommand::Get => {
            let settings = routes::settings(&host)
                .await
                .map_err(|error| Failure::from_error("read the settings", &error))?;
            if out.json {
                out.object(&settings);
            } else {
                out.answer(&serde_json::to_string_pretty(&settings).unwrap_or_default());
            }
        }
        SettingsCommand::Put {
            file,
            preserve_principals,
        } => {
            let read = std::fs::read_to_string(&file)
                .map_err(|error| Failure::usage(format!("read {}: {error}", file.display())))?;
            let settings: Value = serde_json::from_str(&read)
                .map_err(|error| Failure::usage(format!("{}: {error}", file.display())))?;
            let (revision, document) = if preserve_principals {
                let incoming = incoming_settings_document(settings, &file)?;
                let (target_revision, current) = routes::settings_with_revision(&host)
                    .await
                    .map_err(|error| Failure::from_error("read the settings", &error))?;
                let merged =
                    plak_client::fleet::preserve_principals(incoming, &current["document"])
                        .map_err(|error| Failure::from_error("preserve principals", &error))?;
                (target_revision, merged)
            } else {
                let revision = match &settings["revision"] {
                    Value::String(revision) => revision.clone(),
                    Value::Number(revision) => revision.to_string(),
                    _ => {
                        return Err(Failure::usage(format!(
                            "{} has no revision; it holds what plak settings get prints",
                            file.display()
                        ))
                        .hint("plak settings get > FILE"));
                    }
                };
                (revision, settings["document"].clone())
            };
            let revision = routes::put_settings(&host, &revision, &document)
                .await
                .map_err(|error| {
                    Failure::after_send("push the settings", &error).hint("plak settings get")
                })?;
            if out.json {
                out.object(&json!({"type": "settings", "revision": revision}));
            } else {
                out.line(&format!("settings revision {revision}"));
            }
        }
    }
    Ok(Exit::Completed)
}

/// Accepts either a `plak settings get` envelope (`{"revision", "document"}`) or a raw
/// `HostedSettings` JSON object for `--preserve-principals`, refusing non-objects and
/// unexpected wrapper envelopes.
fn incoming_settings_document(value: Value, file: &Path) -> Result<Value, Failure> {
    let Value::Object(mut obj) = value else {
        return Err(Failure::usage(format!(
            "{} must be a JSON object",
            file.display()
        )));
    };
    if obj.contains_key("document") {
        let valid_envelope = obj.len() == 2
            && matches!(
                obj.get("revision"),
                Some(Value::String(_) | Value::Number(_))
            )
            && obj.get("document").is_some_and(Value::is_object);
        if !valid_envelope {
            return Err(Failure::usage(format!(
                "{} has an unexpected settings envelope; expected {{\"revision\", \"document\"}} or a settings JSON object",
                file.display()
            )));
        }
        return Ok(obj.remove("document").unwrap_or(Value::Null));
    }
    Ok(Value::Object(obj))
}

pub fn schema(out: &Out) -> Result<Exit, Failure> {
    let mut schema: Value = serde_json::from_str(plakd_wire_types::v14::PINNED_SCHEMA)
        .map_err(|error| Failure::new(Exit::TurnError, format!("embedded wire schema: {error}")))?;
    schema["binary_id"] = crate::BINARY_ID.into();
    if out.json {
        out.object(&schema);
    } else {
        out.answer(&serde_json::to_string_pretty(&schema).unwrap_or_default());
    }
    Ok(Exit::Completed)
}

pub fn skill(out: &Out) -> Exit {
    out.answer(SKILL);
    Exit::Completed
}

#[cfg(test)]
mod tests {
    use jiff::tz::{TimeZone, offset};
    use serde_json::{Value, json};

    use super::{account_line, listing_failure};
    use crate::Exit;

    /// Each empty listing the host can answer fails with its own exit code;
    /// a real listing, even an empty one, does not.
    #[test]
    fn a_listing_without_entries_fails_by_its_reason() -> Result<(), &'static str> {
        let reply = |field: Option<(&str, Value)>| {
            let mut listing = json!({"runner": "worker-1", "roots": [], "entries": [],
                "truncated": false});
            if let Some((key, value)) = field {
                listing[key] = value;
            }
            listing
        };
        let refused = listing_failure(
            "worker-1",
            &reply(Some(("refused", json!("outside_roots")))),
        );
        let refused = refused.ok_or("refused fails")?;
        assert_eq!(refused.exit, Exit::Refused);
        assert!(
            refused.message.contains("outside_roots"),
            "{}",
            refused.message
        );
        let unsupported = listing_failure("worker-1", &reply(Some(("unsupported", json!(true)))));
        assert_eq!(unsupported.map(|failure| failure.exit), Some(Exit::Refused));
        let unavailable = listing_failure("worker-1", &reply(Some(("unavailable", json!(true)))));
        assert_eq!(unavailable.map(|failure| failure.exit), Some(Exit::Connect));
        assert!(listing_failure("worker-1", &reply(None)).is_none());
        let listed = json!({"roots": ["/src"], "entries": [{"path": "/src/app"}],
            "truncated": false});
        assert!(listing_failure("worker-1", &listed).is_none());
        Ok(())
    }

    /// A ready credential whose allowance has nothing left reads exhausted;
    /// one with some left does not. A reset reads on the operator's clock,
    /// where it can fall on another day, and an older gateway's text as sent.
    #[test]
    fn an_account_with_nothing_left_reads_exhausted_beside_ready() {
        let zone = TimeZone::fixed(offset(-5));
        let account_line = |row: &Value| account_line(row, &zone);
        let row = |allowance| {
            json!({"account": "claude", "provider": "claude", "status": "ready",
                "ready": true, "allowance": allowance})
        };
        let weekly = |used, left| {
            json!({"kind": "meters", "meters": [
                {"label": "5h limit", "percent_used": 3, "percent_left": 97,
                    "resets_at": "05:46 on 15 Jan"},
                {"label": "Weekly limit", "percent_used": used, "percent_left": left,
                    "resets_at": "2027-01-15T03:30:00Z"},
            ]})
        };
        assert_eq!(
            account_line(&row(weekly(100, 0))),
            "claude  claude  ready  ready  exhausted  5h limit 3% used resets 05:46 on 15 Jan  \
             Weekly limit 100% used resets 22:30 on 14 Jan"
        );
        assert!(!account_line(&row(weekly(99, 1))).contains("exhausted"));
        assert!(!account_line(&row(weekly(99, 0))).contains("exhausted"));
        let credit =
            |left: f64| json!({"kind": "openrouter", "limit_usd": 10.0, "remaining_usd": left});
        assert!(account_line(&row(credit(0.0))).contains("ready  exhausted"));
        assert!(!account_line(&row(credit(2.5))).contains("exhausted"));
        assert!(!account_line(&row(json!(null))).contains("exhausted"));
    }
}
