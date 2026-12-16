//! Cancelling an in-flight turn, then shutting the agent down.
//!
//! Run it with:
//!
//! ```sh
//! cargo run -p plakous --example cancellation_shutdown
//! ```
//!
//! Cancellation settles the turn as cancelled and leaves the agent usable.
//! Shutdown is terminal: it cancels whatever is in flight, joins it, and
//! refuses every later prompt. Neither is a best-effort signal.

use std::sync::Arc;

use plakous::agent::TurnResultOutcome;
use plakous::faux::{self, FauxModel, FauxReply};
use plakous::tools::{ToolRegistryBuilder, WorkspacePolicy};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    // Stores and workspaces refuse symlinked ancestors, and macOS temp paths
    // start at the /var and /tmp symlinks.
    let root = std::fs::canonicalize(directory.path())?;
    // The faux model streams scripted replies; a parked reply waits for
    // cancellation.
    let model = FauxModel::new([
        FauxReply::await_cancellation(),
        faux::text("settled after cancellation").into(),
        FauxReply::await_cancellation(),
    ])?;
    let agent = model
        .agent_builder(
            ToolRegistryBuilder::default().freeze(),
            Arc::new(WorkspacePolicy::host(&root, ".")?),
        )?
        .build()?;

    // Cancelling one turn settles it as cancelled and leaves the agent live.
    let turn = agent.prompt("start a long turn").await?;
    model.parked().await;
    turn.control().cancel().await?;
    let cancelled = turn.result().await?;
    assert!(matches!(
        cancelled.outcome(),
        TurnResultOutcome::Cancelled(_)
    ));
    assert_eq!(cancelled.text(), None);
    assert!(matches!(
        agent
            .prompt("still usable")
            .await?
            .result()
            .await?
            .outcome(),
        TurnResultOutcome::Completed(_)
    ));

    // Shutdown is terminal: it cancels the active turn, joins it, and refuses
    // every later prompt.
    let active = agent.prompt("start another long turn").await?;
    model.parked().await;
    agent.shutdown().await?;
    assert!(matches!(
        active.result().await?.outcome(),
        TurnResultOutcome::Cancelled(_)
    ));
    assert!(agent.prompt("after shutdown").await.is_err());
    assert_eq!(model.requests().len(), 3);
    println!("cancellation settled one turn; shutdown joined the next and closed the agent");
    Ok(())
}
