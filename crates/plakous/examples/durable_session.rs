//! Creating a durable session, releasing it, and reopening it exactly.
//!
//! Run it with:
//!
//! ```sh
//! cargo run -p plakous --example durable_session --features sessions-sqlite
//! ```
//!
//! A released session is reopened by its locator, not recreated. The reopened
//! conversation is the same canonical history, byte for byte, and the agent
//! continues from it.

use std::sync::Arc;

use plakous::agent::AgentBuilder;
use plakous::construction::AgentBuilderSessionExt;
use plakous::model::{ConfiguredLanguageModel, LocalDurabilityDisposition, ToolPresentationMode};
use plakous::sessions::{
    AgentSessions, CreateSessionOutcome, OpenSessionOutcome, OpenSessionRequest, SessionBackend,
    SessionOperationId, SessionRuntimeBinding,
};
use plakous::tools::{ToolRegistryBuilder, WorkspacePolicy};

#[path = "common/scripted.rs"]
mod scripted;

use scripted::{Fallible, ScriptedModel, Turn, Vocabulary};

/// Configures the same model, tools and workspace for create and reopen.
fn builder(model: &Arc<ScriptedModel>, root: &std::path::Path) -> Fallible<AgentBuilder> {
    let configuration = model.provider_configuration(
        ToolPresentationMode::Direct,
        LocalDurabilityDisposition::DurableRequired,
        &[],
    )?;
    let configured =
        ConfiguredLanguageModel::custom(model.clone(), configuration, model.authority.clone())?;
    Ok(AgentBuilder::new(
        configured,
        ToolRegistryBuilder::default().freeze(),
        Arc::new(WorkspacePolicy::host(root, ".")?),
    ))
}

#[tokio::main]
async fn main() -> Fallible<()> {
    let directory = tempfile::tempdir()?;
    // Stores and workspaces refuse symlinked ancestors, and macOS temp paths
    // start at the /var and /tmp symlinks.
    let root = std::fs::canonicalize(directory.path())?;
    let database = root.join("sessions.sqlite3");
    let model = Arc::new(ScriptedModel::new(
        &Vocabulary::direct(),
        vec![Turn::Text("first answer"), Turn::Text("second answer")],
    )?);

    let sessions = AgentSessions::new(SessionBackend::sqlite(&database)?)?;
    let CreateSessionOutcome::Created { session, .. } = builder(&model, &root)?
        .create_session(&sessions, SessionOperationId::new("example-create")?)
        .await?
    else {
        return Err("create did not produce a new session".into());
    };
    assert_eq!(
        session
            .agent()
            .prompt("first question")
            .await?
            .result()
            .await?
            .text()
            .as_deref(),
        Some("first answer")
    );
    let before = serde_json::to_string(
        &session
            .agent()
            .conversation()
            .items()
            .iter()
            .collect::<Vec<_>>(),
    )?;

    // The locator is the only handle the reopen needs.
    let locator = session.release().await?;
    drop(sessions);

    let sessions = AgentSessions::new(SessionBackend::sqlite(&database)?)?;
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("example-reopen")?,
            locator,
            SessionRuntimeBinding::new(builder(&model, &root)?),
        ))
        .await?
    else {
        return Err("reopen did not restore a quiescent session".into());
    };
    let after = serde_json::to_string(
        &session
            .agent()
            .conversation()
            .items()
            .iter()
            .collect::<Vec<_>>(),
    )?;
    assert_eq!(before, after, "the reopened history must be identical");
    assert_eq!(
        session
            .agent()
            .prompt("second question")
            .await?
            .result()
            .await?
            .text()
            .as_deref(),
        Some("second answer")
    );
    session.release().await?;
    println!("durable session: created, released, reopened by locator with identical history");
    Ok(())
}
