//! Session construction over an injected runtime.

use super::session::{
    AttachedCodingSession, CodingSessionOpenFailure, RuntimeWording, SeededHistory, SessionSource,
    build_or_open,
};
use super::tools::bind_node_tool_plan;
use crate::hosted::agent::ProductStateRoots;
use crate::hosted::tools::ProductToolExtensions;
use plakous::sessions::{
    AgentSessions, AgentSessionsError, PortableSessionHistory, SessionLocator, SessionOperationId,
    SessionRuntimeBinding,
};
use plakous::subscriptions::NativeProvider;
use std::sync::Arc;

/// The registrations a root session's frozen optional tools bind to, for an
/// injected offline runtime that compiles its own registry over them: the
/// same plan a native Codex runtime binds, MCP tools rebuilt from their
/// frozen records when the record has them. `mcp_binding` is how its MCP
/// servers are reached: leased, or (for an exact-reopen probe) rebuilt from
/// the frozen records with no server started.
///
/// # Errors
///
/// Returns the bind refusal's one line.
pub fn injected_root_tool_registrations(
    frozen: &crate::hosted::frozen_tools::FrozenRootTools,
    session: &crate::hosted::sessions::SessionRecord,
    state_roots: &ProductStateRoots,
    mcp_binding: crate::hosted::mcp_binding::McpBinding,
) -> Result<Vec<plakous::tools::ToolRegistration>, String> {
    let tools = frozen.selection();
    tools
        .admit_composition(session.composition)
        .map_err(|failure| failure.message().to_owned())?;
    let plan = bind_node_tool_plan(
        &tools,
        crate::hosted::tool_plan::ToolRoute::native(NativeProvider::Codex),
        state_roots
            .roster_source()
            .account_name(NativeProvider::Codex),
        &session.workspace_root,
        state_roots,
        mcp_binding,
    )
    .map_err(|failure| failure.message().to_owned())?;
    let extensions = ProductToolExtensions::empty()
        .with_plan(&plan)
        .map_err(|failure| failure.message().to_owned())?;
    if session.composition == crate::hosted::binding::CompositionSelection::PySdk {
        extensions
            .admit_sdk()
            .map_err(|failure| failure.message().to_owned())?;
    }
    Ok(extensions.registrations().to_vec())
}

/// Create or reopen a canonical session using the supplied runtime and optional exact head.
///
/// # Errors
/// Refuses invalid creation/open inputs, binding mismatches, unavailable storage or lost
/// ownership. Open failures retain their typed refusal facts.
pub async fn build_or_open_bound_session(
    sessions: Arc<AgentSessions>,
    locator: Option<SessionLocator>,
    seed: Option<PortableSessionHistory>,
    operation_id: SessionOperationId,
    runtime: SessionRuntimeBinding,
) -> Result<AttachedCodingSession, CodingSessionOpenFailure> {
    Box::pin(build_or_open(
        SessionSource::Runtime {
            sessions,
            runtime: Box::new(runtime),
            topology_owner: None,
            output_bound_rederived: None,
            wording: &INJECTED_WORDING,
        },
        locator.into(),
        seed.map(SeededHistory::new),
        operation_id,
    ))
    .await
}

/// Creates one seeded session over an injected `runtime`, joining the agent
/// line its seed names (a same-store carry) like a production create.
///
/// # Errors
///
/// Returns the create's typed refusal.
pub async fn create_seeded_bound_session(
    sessions: Arc<AgentSessions>,
    seed: Option<SeededHistory>,
    operation_id: SessionOperationId,
    runtime: SessionRuntimeBinding,
) -> Result<AttachedCodingSession, CodingSessionOpenFailure> {
    Box::pin(build_or_open(
        SessionSource::Runtime {
            sessions,
            runtime: Box::new(runtime),
            topology_owner: None,
            output_bound_rederived: None,
            wording: &INJECTED_WORDING,
        },
        None::<SessionLocator>.into(),
        seed,
        operation_id,
    ))
    .await
}

/// Answers whether opening `locator` under an injected `runtime` would attach,
/// without owning or attaching it.
///
/// # Errors
/// Refuses invalid reconstruction or a canonical verification failure. Verification does
/// not acquire an execution lease or recover admitted work.
pub async fn verify_bound_session(
    sessions: Arc<AgentSessions>,
    locator: SessionLocator,
    runtime: SessionRuntimeBinding,
) -> Result<(), CodingSessionOpenFailure> {
    let operation_id = SessionOperationId::new(format!("plak:verify:{}", uuid::Uuid::new_v4()))
        .map_err(|_| {
            crate::hosted::CliFailure::new("injected verify operation identity is invalid")
        })?;
    Box::pin(build_or_open(
        SessionSource::Runtime {
            sessions,
            runtime: Box::new(runtime),
            topology_owner: None,
            output_bound_rederived: None,
            wording: &INJECTED_WORDING,
        },
        super::session::RuntimeTarget::Verify(locator),
        None,
        operation_id,
    ))
    .await
    .map(drop)
}

/// An injected runtime is not checked against the product's tool
/// projection, and its refusals name the injection.
const INJECTED_WORDING: RuntimeWording = RuntimeWording {
    checked: false,
    reopen_failed: injected_reopen_failed,
    reopen_needs_recovery: "injected exact reopen requires recovery",
    reopen_unavailable: "injected exact reopen was unavailable",
    create_failed: "injected session create failed",
    create_unavailable: "injected session create was unavailable",
};

fn injected_reopen_failed(error: &AgentSessionsError) -> String {
    format!("injected exact reopen failed: {error}")
}
