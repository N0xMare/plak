//! The process pack.

use super::{
    Arc, CanonicalProcessOperationV2, FrozenToolRegistry, MenuEntry,
    PROCESS_SESSION_CAPABILITY_NAME, PROCESS_SESSION_CAPABILITY_REVISION,
    PROCESS_SESSION_EXECUTOR_ID, PROCESS_SESSION_POLL_NAME,
    PROCESS_SESSION_POLL_REGISTERED_TOOL_ID, PROCESS_SESSION_REGISTERED_TOOL_ID,
    PROCESS_SESSION_TERMINATE_NAME, PROCESS_SESSION_TERMINATE_REGISTERED_TOOL_ID,
    PROCESS_SESSION_WRITE_NAME, PROCESS_SESSION_WRITE_REGISTERED_TOOL_ID, ProcessSessionTools,
    RegisteredToolIdentity, ToolName, ToolPack, ToolRegistration, ToolRuntimeError,
    ToolRuntimeErrorKind, fmt, projection,
};

/// Host guarantees and opt-in presentation for process results.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessPackConfig {
    /// The host reports process completion without another model poll.
    pub completion_notices: bool,
    /// A foreground `cargo` build, check, clippy or test, `pytest`,
    /// `git status`, `git diff --stat`, or JavaScript test or lint run that
    /// finished drops its progress and passing-test lines. Errors, warnings,
    /// failures and summaries stay. The complete page is spilled to an issued
    /// output file first and named on a `full output:` line; when it cannot
    /// be spilled, the page is returned unchanged. Off by default.
    pub minimize_output: bool,
}

/// The one exclusive-resource executor: joined process sessions, their four
/// canonical operations, and `bash`, `process_wait` and `process_stop` over
/// them.
#[derive(Clone, Default)]
pub struct ProcessToolPack {
    pub(crate) job_config: plakous_tools::JobConfig,
    pub(crate) process: Option<Arc<ProcessSessionTools>>,
}

impl fmt::Debug for ProcessToolPack {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcessToolPack")
            .field("job_config", &self.job_config)
            .field("registers", &self.process.is_some())
            .finish()
    }
}

impl ProcessToolPack {
    /// The pack over one process service. The service must satisfy the fixed
    /// registration shell profile, so durable executor identity cannot change
    /// with application shell selection.
    #[must_use]
    pub fn new(process: Arc<ProcessSessionTools>, job_config: plakous_tools::JobConfig) -> Self {
        Self {
            job_config,
            process: Some(process),
        }
    }

    /// The pack as a menu over already registered process operations.
    #[must_use]
    pub fn menu_only(job_config: plakous_tools::JobConfig) -> Self {
        Self {
            job_config,
            process: None,
        }
    }
}

impl ToolPack for ProcessToolPack {
    fn id(&self) -> &'static str {
        "plakous.process.v4"
    }

    fn registrations(&self) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
        match self.process.as_ref() {
            Some(process) => Arc::clone(process).registrations(),
            None => Ok(Vec::new()),
        }
    }

    fn menu(&self) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
        projection::process_menu(self.job_config)
    }

    fn verify(&self, registry: &FrozenToolRegistry) -> Result<(), ToolRuntimeError> {
        canonical_process_identities(registry).map(|_| ())
    }
}

/// The four canonical joined-process operations, checked against their exact
/// durable identities.
///
/// # Errors
///
/// Rejects an absent operation and every tool-id, executor, or revision drift.
pub(crate) fn canonical_process_identities(
    registry: &FrozenToolRegistry,
) -> Result<Vec<(CanonicalProcessOperationV2, RegisteredToolIdentity)>, ToolRuntimeError> {
    let specifications = [
        (
            CanonicalProcessOperationV2::Start,
            PROCESS_SESSION_CAPABILITY_NAME,
            PROCESS_SESSION_REGISTERED_TOOL_ID,
        ),
        (
            CanonicalProcessOperationV2::Write,
            PROCESS_SESSION_WRITE_NAME,
            PROCESS_SESSION_WRITE_REGISTERED_TOOL_ID,
        ),
        (
            CanonicalProcessOperationV2::Poll,
            PROCESS_SESSION_POLL_NAME,
            PROCESS_SESSION_POLL_REGISTERED_TOOL_ID,
        ),
        (
            CanonicalProcessOperationV2::Terminate,
            PROCESS_SESSION_TERMINATE_NAME,
            PROCESS_SESSION_TERMINATE_REGISTERED_TOOL_ID,
        ),
    ];
    specifications
        .into_iter()
        .map(|(operation, name, tool_id)| {
            let name = ToolName::new(name.to_owned()).map_err(|error| {
                ToolRuntimeError::from_sensitive_source(
                    ToolRuntimeErrorKind::InvalidDefinition,
                    "canonical process operation name is invalid",
                    &error,
                )
            })?;
            let identity = registry.identity(&name).cloned().ok_or_else(|| {
                ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Registration,
                    "canonical process operation is not registered",
                )
            })?;
            if identity.tool_id().as_str() != tool_id
                || identity.executor_id().as_str() != PROCESS_SESSION_EXECUTOR_ID
                || identity.semantic_version() != PROCESS_SESSION_CAPABILITY_REVISION
            {
                return Err(ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Registration,
                    "canonical process operation identity is not enrolled",
                ));
            }
            Ok((operation, identity))
        })
        .collect::<Result<Vec<_>, _>>()
}
