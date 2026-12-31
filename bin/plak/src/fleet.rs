//! Fleet migration: verify offline and report only public IDs and counts.
use crate::{Exit, Failure, Out};
use clap::Args;
use plak_client::fleet::{self, Archive};
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Args)]
#[allow(clippy::struct_excessive_bools, reason = "command line flags")]
pub struct ExportArgs {
    dir: PathBuf,
    /// Include archived sessions (the default).
    #[arg(long, conflicts_with = "active_only")]
    include_archived: bool,
    /// Exclude archived sessions.
    #[arg(long)]
    active_only: bool,
    /// Record busy IDs instead of refusing the export.
    #[arg(long)]
    skip_busy: bool,
    /// Allow replacement of archive files in a nonempty directory.
    #[arg(long)]
    force: bool,
}
#[derive(Args)]
#[allow(clippy::struct_excessive_bools, reason = "command line flags")]
pub struct ImportArgs {
    dir: PathBuf,
    /// Keep the target's settings.
    #[arg(long, conflicts_with_all = ["overwrite_settings", "preserve_principals"])]
    skip_settings: bool,
    /// Replace existing settings using the target's current `ETag`.
    #[arg(long)]
    overwrite_settings: bool,
    /// Keep the target host's current `principals` while replacing the rest of its settings.
    #[arg(long)]
    preserve_principals: bool,
    /// Adopt sessions exported by another home onto this home's paired runners
    /// (matched by name) and latest settings revision.
    #[arg(long)]
    adopt: bool,
    /// Verify all checksums and print the plan without contacting a host.
    #[arg(long)]
    dry_run: bool,
}

pub async fn export(out: &Out, host: Option<&str>, args: ExportArgs) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let manifest = fleet::export_all(
        &mut connection,
        &args.dir,
        args.include_archived || !args.active_only,
        args.skip_busy,
        args.force,
    )
    .await
    .map_err(|e| Failure::from_error("export fleet", &e))?;
    let count = manifest.sessions.len();
    if out.json {
        out.object(&json!({"type":"exported_all","sessions":count,"settings_present":manifest.settings_present,"skipped_busy":manifest.skipped_busy}));
    } else {
        out.line(&format!(
            "exported {count} sessions to {}",
            args.dir.display()
        ));
        if !manifest.skipped_busy.is_empty() {
            out.warn(&format!(
                "skipped busy sessions: {}",
                manifest.skipped_busy.join(", ")
            ));
        }
    }
    Ok(Exit::Completed)
}

pub async fn import(out: &Out, host: Option<&str>, args: ImportArgs) -> Result<Exit, Failure> {
    let archive = Archive::open(&args.dir).map_err(|e| Failure::from_error("verify fleet", &e))?;
    let manifest = archive.manifest();
    let settings = manifest.settings_present && !args.skip_settings;
    let ids: Vec<_> = manifest.sessions.iter().map(|entry| &entry.id).collect();
    let count = ids.len();
    if args.dry_run {
        if out.json {
            out.object(&json!({
                "type": "import_plan",
                "push_settings": settings,
                "overwrite_settings": args.overwrite_settings,
                "preserve_principals": args.preserve_principals,
                "adopt": args.adopt,
                "sessions": count,
                "ids": ids,
                "skipped_busy": manifest.skipped_busy,
            }));
        } else {
            let action = if settings {
                if args.preserve_principals {
                    "push (preserving principals)"
                } else {
                    "push"
                }
            } else {
                "skip"
            };
            let mode = if args.adopt { " (adopt)" } else { "" };
            out.line(&format!("{action} settings; import {count} sessions{mode}"));
            for id in ids {
                out.line(id);
            }
        }
        return Ok(Exit::Completed);
    }
    let host = crate::host(host)?;
    if settings {
        archive
            .push_settings_with_options(&host, args.overwrite_settings, args.preserve_principals)
            .await
            .map_err(|e| Failure::after_send("push fleet settings", &e))?;
    }
    let mut connection = None;
    let mut exit = Exit::Completed;
    let mut results: Vec<Value> = Vec::new();
    for entry in &manifest.sessions {
        let id = &entry.id;
        let result = archive
            .import_session_with_adopt(&host, entry, args.adopt)
            .await
            .map_err(|e| {
                if out.json && !results.is_empty() {
                    out.object(&json!({"type":"partial_import","results":results}));
                }
                let mut failure = Failure::after_send(
                    &format!(
                        "import {id} after {} imports; do not replay completed imports",
                        results.len()
                    ),
                    &e,
                );
                if exit == Exit::Unknown {
                    failure.exit = exit;
                }
                failure
            })?;
        let mut metadata_pending = entry.has_metadata();
        if metadata_pending && let Some(session) = result.session.as_deref() {
            if connection.is_none() {
                connection = crate::connect(&host).await.ok();
            }
            if let Some(wire) = &mut connection {
                metadata_pending = entry.restore_metadata(wire, session).await.is_err();
                if metadata_pending {
                    connection = None;
                }
            }
        }
        if !out.json {
            out.line(&format!(
                "{id}: {} tree {} session {}",
                result.kind,
                result.tree_id,
                result.session.as_deref().unwrap_or("pending")
            ));
            if metadata_pending && result.session.is_some() {
                out.warn(&format!("{id}: directory metadata not confirmed; check title and archive state against manifest.json"));
            }
        }
        if result.session.is_none() {
            exit = Exit::Unknown;
            let mut warning = crate::admin::may_exist(&result.tree_id, "run import-all again");
            if metadata_pending {
                warning.push_str("; its title and archived state were not restored");
            }
            out.warn(&format!("{id}: {warning}"));
        }
        results.push(json!({"id":id,"tree_id":result.tree_id,"session":result.session,"kind":result.kind,"metadata_pending":metadata_pending}));
    }
    if out.json {
        out.object(&json!({"type":"imported_all","settings_pushed":settings,"sessions":count,"results":results,"skipped_busy":manifest.skipped_busy}));
    } else {
        out.line(&format!("submitted {count} sessions"));
    }
    Ok(exit)
}
