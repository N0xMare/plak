use super::{
    AgentError, AgentErrorKind, CompiledProviderConfiguration, Digest, DigestDomain,
    FrozenToolRegistry, HarnessProfileSpec, LanguageModel, ReconstructiveComponent,
    ResolvedContextSourceFact, ResolvedHarnessPlan, RuntimeComponentKind, ToolRuntime,
    WorkspacePolicy, profile_construction_error, runtime_component,
};
use plakous_tools::ExecutionBackendDescriptor;

#[cfg(test)]
mod tests;

const JOB_CONFIG_ENVIRONMENT_TAG: &[u8] = b"\0plakous-agent/job-limits-v1\0";

// v0.0.5 inserted a local-composition attachment between the workspace facts
// and the job limits; no build writes it now.
const COMPOSITION_ENVIRONMENT_TAG: &[u8] = b"\0plakous-agent/local-composition-attachment-v2\0";

// v2: the runner follows the operating system.
const WORKSPACE_ENVIRONMENT_TAG: &[u8] = b"plakous-agent/workspace-environment-v2\0";

pub(super) fn stable_workspace_environment_digest(
    workspace: &WorkspacePolicy,
    backend: &ExecutionBackendDescriptor,
) -> Result<Digest, AgentError> {
    let bytes = stable_workspace_environment_bytes(workspace, backend)?;
    Digest::sha256(
        DigestDomain::ExecutionEnvironment,
        1,
        &[b"plakous-agent/workspace-facts-v1", &bytes],
    )
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::InvalidInput,
            "workspace environment facts could not be digested",
        )
    })
}

/// Compiles an explicit profile from the exact tool registry, workspace
/// policy and execution backend that an [`AgentBuilder`](crate::AgentBuilder)
/// will consume.
///
/// `backend` is the descriptor of the backend the builder's environment runs
/// on: [`ExecutionBackendDescriptor::local_runner`] for the local runner, or
/// the selected runner's descriptor. The plan binds the run-stable workspace
/// facts of that backend (its OS and runner), so a plan compiled for one
/// backend is refused on another as an execution-environment change.
///
/// This is the safe consumer seam for explicit product profiles: callers do
/// not reconstruct private tool or execution-environment identity encodings.
/// The resulting plan can be supplied directly to
/// [`AgentBuilder::harness_plan`](crate::AgentBuilder::harness_plan).
///
/// # Errors
///
/// Returns a typed construction error when the registry or workspace cannot
/// be identified, or when the profile does not compile for the selected model.
pub fn compile_explicit_runtime_profile(
    spec: &HarnessProfileSpec,
    model: &dyn LanguageModel,
    provider_configuration: &CompiledProviderConfiguration,
    tools: &FrozenToolRegistry,
    workspace: &WorkspacePolicy,
    backend: &ExecutionBackendDescriptor,
    context_sources: Vec<ResolvedContextSourceFact>,
) -> Result<ResolvedHarnessPlan, AgentError> {
    let registry_digest = tools.registry_identity_digest().map_err(|error| {
        AgentError::new(
            AgentErrorKind::InvalidInput,
            format!("frozen tool registry could not be digested: {error}"),
        )
    })?;
    let canonical_tool_names = tools
        .definitions()
        .iter()
        .map(|definition| definition.name().as_str().to_owned())
        .collect();
    // An explicit profile is compiled before any environment exists, against
    // the backend the caller names (spec 01 §12).
    let environment_digest = stable_workspace_environment_digest(workspace, backend)?;
    crate::compile_explicit_profile(
        spec,
        model,
        provider_configuration,
        registry_digest,
        canonical_tool_names,
        environment_digest,
        context_sources,
    )
    .map_err(|error| profile_construction_error(&error))
}

pub(in crate::runtime) fn stable_runtime_environment_component(
    workspace: &WorkspacePolicy,
    backend: &ExecutionBackendDescriptor,
    job_config: plakous_tools::JobConfig,
) -> Result<ReconstructiveComponent, AgentError> {
    let mut bytes = stable_workspace_environment_bytes(workspace, backend)?;
    append_job_config(&mut bytes, job_config);
    runtime_component(RuntimeComponentKind::ExecutionEnvironment, bytes)
}

/// Whether recorded environment bytes carry the retired local-composition
/// attachment suffix. Workspace paths hold no NUL, so the tag cannot occur
/// anywhere else.
pub(crate) fn environment_has_composition(bytes: &[u8]) -> bool {
    bytes
        .windows(COMPOSITION_ENVIRONMENT_TAG.len())
        .any(|window| window == COMPOSITION_ENVIRONMENT_TAG)
}

fn append_job_config(bytes: &mut Vec<u8>, config: plakous_tools::JobConfig) {
    bytes.extend_from_slice(JOB_CONFIG_ENVIRONMENT_TAG);
    bytes.extend_from_slice(&config.foreground_seconds().to_be_bytes());
    bytes.extend_from_slice(&config.max_runtime_hours().to_be_bytes());
}

pub(crate) fn stored_job_config(bytes: &[u8]) -> Result<plakous_tools::JobConfig, AgentError> {
    let invalid = || {
        AgentError::new(
            AgentErrorKind::IncompatibleSession,
            "stored job environment is invalid",
        )
    };
    let start = bytes
        .len()
        .checked_sub(JOB_CONFIG_ENVIRONMENT_TAG.len() + 16)
        .ok_or_else(invalid)?;
    if &bytes[start..start + JOB_CONFIG_ENVIRONMENT_TAG.len()] != JOB_CONFIG_ENVIRONMENT_TAG {
        return Err(invalid());
    }
    let values = &bytes[start + JOB_CONFIG_ENVIRONMENT_TAG.len()..];
    let budget = u64::from_be_bytes(values[..8].try_into().map_err(|_| invalid())?);
    let hours = u64::from_be_bytes(values[8..].try_into().map_err(|_| invalid())?);
    plakous_tools::JobConfig::new(budget, hours).map_err(|_| invalid())
}

pub(in crate::runtime) fn live_job_config(
    tools: &ToolRuntime,
) -> Result<plakous_tools::JobConfig, AgentError> {
    let limits = tools.environment().config().limits();
    plakous_tools::JobConfig::new(
        limits.foreground_seconds(),
        limits.session_duration().as_secs() / 3600,
    )
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::InvalidInput,
            "live job environment is invalid",
        )
    })
}

/// Refuses a branch transition onto another runner than the one the source
/// recorded: every rebind of a line keeps its runner (spec 01 §5.7). The
/// refusal names both runners as a [`BindingChange::Runner`].
///
/// [`BindingChange::Runner`]: crate::BindingChange::Runner
pub(in crate::runtime) fn require_same_runner(
    transition: &str,
    recorded_environment: &[u8],
    target: &ExecutionBackendDescriptor,
) -> Result<(), AgentError> {
    let current = target
        .runner_id()
        .map_or("", plakous_tools::RunnerId::as_str);
    match stored_runner(recorded_environment) {
        Some(recorded) if recorded != current => Err(AgentError::new(
            AgentErrorKind::InvalidInput,
            format!("{transition} changed the runner; every rebind of a line keeps its runner"),
        )
        .with_binding_change(crate::BindingChange::Runner {
            recorded: recorded.to_owned(),
            current: current.to_owned(),
        })),
        _ => Ok(()),
    }
}

/// The runner recorded in run-stable workspace facts, or `None` when the
/// bytes are not workspace facts this build writes. An empty runner is the
/// deterministic fake's.
fn stored_runner(bytes: &[u8]) -> Option<&str> {
    let rest = bytes.strip_prefix(WORKSPACE_ENVIRONMENT_TAG)?;
    let os_end = rest.iter().position(|byte| *byte == 0)?;
    let rest = &rest[os_end + 1..];
    let runner_end = rest.iter().position(|byte| *byte == 0)?;
    std::str::from_utf8(&rest[..runner_end]).ok()
}

/// The run-stable workspace facts: the workspace OS and the runner the
/// backend descriptor names, then the canonical root and cwd.
pub(in crate::runtime) fn stable_workspace_environment_bytes(
    workspace: &WorkspacePolicy,
    backend: &ExecutionBackendDescriptor,
) -> Result<Vec<u8>, AgentError> {
    let root = workspace.root().as_os_str().as_encoded_bytes();
    let cwd = workspace.cwd().as_os_str().as_encoded_bytes();
    let root_len = u64::try_from(root.len()).map_err(|_| {
        AgentError::new(
            AgentErrorKind::InvalidInput,
            "workspace root identity exceeds the runtime bound",
        )
    })?;
    let cwd_len = u64::try_from(cwd.len()).map_err(|_| {
        AgentError::new(
            AgentErrorKind::InvalidInput,
            "workspace current-directory identity exceeds the runtime bound",
        )
    })?;
    let mut bytes = Vec::with_capacity(
        64_usize
            .saturating_add(root.len())
            .saturating_add(cwd.len()),
    );
    bytes.extend_from_slice(WORKSPACE_ENVIRONMENT_TAG);
    bytes.extend_from_slice(backend.operating_system().as_bytes());
    bytes.push(0);
    if let Some(runner) = backend.runner_id() {
        bytes.extend_from_slice(runner.as_str().as_bytes());
    }
    bytes.push(0);
    bytes.extend_from_slice(b"host-path-policy-only\0");
    bytes.extend_from_slice(&root_len.to_be_bytes());
    bytes.extend_from_slice(root);
    bytes.extend_from_slice(&cwd_len.to_be_bytes());
    bytes.extend_from_slice(cwd);
    Ok(bytes)
}
