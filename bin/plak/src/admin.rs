//! The owner's routes: session export and import, and the host's
//! diagnostics. They authenticate with the host's `admin_file`.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::Args;
use plak_client::routes;
use plakd_wire_types::session_export::{Envelope, PREVIOUS_VERSION, VERSION};
use serde_json::{Value, json};

use crate::{Exit, Failure, Out, Target};

#[derive(Args)]
pub struct ExportArgs {
    #[command(flatten)]
    pub target: Target,
    /// The file to write; it must not exist yet.
    #[arg(long, short, value_name = "FILE")]
    pub output: PathBuf,
}

#[derive(Args)]
pub struct ImportArgs {
    /// A document plak export wrote.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,
    /// Adopt a document exported by another home onto this home's paired runner
    /// (matched by name) and latest settings revision.
    #[arg(long)]
    pub adopt: bool,
}

/// The documents this build admits, for messages.
fn versions() -> String {
    format!("version {VERSION} or {PREVIOUS_VERSION}")
}

pub async fn export(out: &Out, host: Option<&str>, args: ExportArgs) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let row = crate::turn::resolve(&mut connection, &args.target).await?;
    let document = routes::export(&host, &row.session).await.map_err(|error| {
        let failure = Failure::from_error("export the session", &error);
        match &error {
            plak_client::Error::Http { status: 409, .. } => {
                failure.hint(format!("plak wait {}, then export again", row.session))
            }
            _ => failure,
        }
    })?;
    let admitted = Envelope::read(&document).is_ok_and(|envelope| envelope.admitted());
    if !admitted {
        return Err(Failure::new(
            Exit::TurnError,
            format!(
                "the host wrote a document this build cannot read; it reads {}",
                versions()
            ),
        ));
    }
    write_new(&args.output, &document).map_err(|error| {
        Failure::new(
            Exit::Usage,
            format!("write {}: {error}", args.output.display()),
        )
    })?;
    if out.json {
        out.object(&json!({"type": "exported", "session": row.session,
            "file": args.output, "bytes": document.len()}));
    } else {
        out.line(&format!(
            "exported {} to {} ({} bytes)",
            row.session,
            args.output.display(),
            document.len()
        ));
    }
    Ok(Exit::Completed)
}

/// Writes `bytes` to a new file only its owner can read, never replacing
/// one that exists.
fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let temp = path.with_file_name(format!(".plak-{}", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::hard_link(&temp, path));
    let _ = std::fs::remove_file(temp);
    result
}

#[test]
fn an_export_never_replaces_an_existing_file() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&dir)?;
    let path = dir.join("export");
    write_new(&path, b"original")?;
    assert_eq!(
        std::fs::metadata(&path)?.permissions().mode() & 0o777,
        0o600
    );
    assert!(write_new(&path, b"other").is_err());
    assert_eq!(std::fs::read(&path)?, b"original");
    assert_eq!(std::fs::read_dir(&dir)?.count(), 1);
    std::fs::remove_dir_all(dir)
}

/// Warns that a pending import may have made its session, so that nobody does
/// `again`.
pub fn may_exist(tree: &str, again: &str) -> String {
    format!(
        "the session may exist already (tree {tree}), but the host does not list it yet; do not \
         {again}, which would make a second one: plak ls --json shows its tree_id once it is \
         listed"
    )
}

pub async fn import(out: &Out, host: Option<&str>, args: ImportArgs) -> Result<Exit, Failure> {
    let document = std::fs::read(&args.file)
        .map_err(|error| Failure::usage(format!("read {}: {error}", args.file.display())))?;
    if !Envelope::read(&document).is_ok_and(|envelope| envelope.admitted()) {
        return Err(Failure::usage(format!(
            "{} is not a session export of {}",
            args.file.display(),
            versions()
        )));
    }
    let host = crate::host(host)?;
    let reply = if args.adopt {
        routes::import_adopt(&host, document).await
    } else {
        routes::import(&host, document).await
    }
    .map_err(|error| Failure::after_send("import the session", &error))?;
    let tree = reply["tree_id"].as_str().unwrap_or_default();
    match reply["session"].as_str() {
        Some(session) if out.json => {
            out.object(&json!({"type": "imported", "session": session, "tree_id": tree}));
        }
        Some(session) => out.answer(session),
        None => {
            if out.json {
                out.object(&json!({"type": "pending", "tree_id": tree}));
            }
            out.warn(&may_exist(tree, "import it again"));
            return Ok(Exit::Unknown);
        }
    }
    Ok(Exit::Completed)
}

pub async fn diagnostics(out: &Out, host: Option<&str>) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let report = routes::diagnostics(&host)
        .await
        .map_err(|error| Failure::from_error("read the diagnostics", &error))?;
    if out.json {
        out.object(&json!({"type": "diagnostics", "host": host.name, "report": report}));
        return Ok(Exit::Completed);
    }
    let text = |value: &Value| match value {
        Value::String(text) => text.clone(),
        Value::Null => "-".to_owned(),
        other => other.to_string(),
    };
    let home = &report["home"];
    out.line(&format!(
        "host {} build {} home {} generation {} store revision {}",
        host.name,
        text(&report["binary_id"]),
        text(&home["home_id"]),
        text(&home["generation"]),
        text(&home["schema_revision"])
    ));
    out.line(&format!(
        "protocols: wire {} runner {} export {}; settings revision {}",
        text(&home["wire_proto"]),
        text(&home["runner_protocol"]),
        text(&home["export_version"]),
        text(&home["settings_revision"])
    ));
    let gateway = &report["gateway"];
    let accounts = gateway["accounts"].as_array().map_or(0, Vec::len);
    out.line(&format!(
        "gateway {}: {accounts} accounts",
        text(&gateway["gateway"])
    ));
    for runner in report["runners"].as_array().into_iter().flatten() {
        let presence = match runner["online"].as_bool() {
            Some(true) => "online",
            Some(false) => "offline",
            None => "unknown",
        };
        let roots = runner["roots"]
            .as_array()
            .map(|roots| roots.iter().map(text).collect::<Vec<_>>().join(","));
        out.line(&format!(
            "machine {} {presence} ({}) channels {} roots {}",
            text(&runner["name"]),
            text(&runner["runner_id"]),
            text(&runner["channels"]),
            roots.as_deref().unwrap_or("-")
        ));
    }
    for session in report["sessions"].as_array().into_iter().flatten() {
        let row = &session["row"];
        let mut flags = Vec::new();
        if row["archived"] == true {
            flags.push("archived".to_owned());
        }
        if session["undelivered"] == true {
            flags.push("undelivered".to_owned());
        }
        if let Some(failures) = session["redelivery_failures"].as_u64().filter(|n| *n > 0) {
            flags.push(format!("{failures} redelivery failures"));
        }
        // As the directory reads it: an idle root's status stays `running`.
        let running = row["status"] == "running";
        let activity = match (row["busy"].as_bool().unwrap_or(running), &row["status"]) {
            (true, _) => "busy",
            (false, status) if status == "interrupted" => "stopped",
            (false, _) => "idle",
        };
        out.line(
            format!(
                "session {} {activity} {} {} rev {} {}",
                text(&session["session"]),
                text(&row["runner"]["name"]),
                text(&row["workspace"]),
                text(&session["revision"]),
                flags.join(" ")
            )
            .trim_end(),
        );
    }
    Ok(Exit::Completed)
}
