//! The durable registration identity of a standard coding capability.
//!
//! `plakous.standard.<suffix>` and `plakous.standard.<suffix>.v3` are persisted
//! in session descriptors, and `durable.rs` rebuilds the expected registration
//! to compare against a reopened one. That makes the *shape* of a standard
//! registration — its id, its executor binding, the definition's version and
//! output contract — core business, even though the executors that carry it
//! live in the pack crates.

use std::sync::Arc;

use plakous_model::{
    ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
    ToolResourceKey,
};
use serde_json::Value;

use crate::capabilities::STANDARD_CODING_TOOL_VERSION;
use crate::{
    RegisteredToolId, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId, ToolRegistration,
    ToolRuntimeError, ToolRuntimeErrorKind,
};

/// One standard coding registration under its exact durable identity.
///
/// `stable_suffix` is the persisted half of `plakous.standard.<suffix>` and
/// `plakous.standard.<suffix>.v3`; it is durable-format state, not a label.
///
/// # Errors
///
/// Returns the pack's own definition error, or an invalid id.
pub fn standard_registration<T: ToolExecutor + 'static>(
    stable_suffix: &str,
    parts: Result<(ToolDefinition, T), ToolRuntimeError>,
) -> Result<ToolRegistration, ToolRuntimeError> {
    let (definition, executor) = parts?;
    let executor_id = standard_executor_id(stable_suffix)?;
    standard_registration_with_executor(stable_suffix, definition, Arc::new(executor), &executor_id)
}

/// The exact durable executor identity of one standard coding capability.
///
/// # Errors
///
/// Returns an invalid-identity error when the suffix is not a valid id.
pub fn standard_executor_id(stable_suffix: &str) -> Result<ToolExecutorId, ToolRuntimeError> {
    ToolExecutorId::new(format!("plakous.standard.{stable_suffix}.v3"))
}

/// One standard coding registration over an executor another registration owns.
///
/// # Errors
///
/// Returns an invalid-identity error when an id or binding cannot freeze.
pub fn standard_registration_with_executor(
    stable_suffix: &str,
    definition: ToolDefinition,
    executor: Arc<dyn ToolExecutor>,
    executor_id: &ToolExecutorId,
) -> Result<ToolRegistration, ToolRuntimeError> {
    Ok(ToolRegistration::new(
        RegisteredToolId::new(format!("plakous.standard.{stable_suffix}"))?,
        executor_id.clone(),
        ToolExecutorBindingIdentity::new(
            4,
            &[b"standard-coding-tool", executor_id.as_str().as_bytes()],
        )?,
        definition,
        executor,
    )
    .nested_eligible())
}

/// The output contract a standard capability declares.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StandardOutput {
    /// One bounded UTF-8 text result.
    Text,
    /// Ordered model content: text, or images such as a `read` of an image.
    ModelContent,
}

/// One standard coding capability definition under the shared version.
///
/// The definition is the tool's spec: its name, description, schema, effect
/// and `output` contract reach the model as they are written here, Direct or
/// nested in a Code Mode cell.
///
/// # Errors
///
/// Returns an invalid-definition error when a built-in invariant cannot freeze.
pub fn standard_definition(
    canonical_name: &'static str,
    description: &'static str,
    schema: Value,
    output: StandardOutput,
    concurrency: ToolConcurrency,
    effect: ToolEffect,
) -> Result<ToolDefinition, ToolRuntimeError> {
    let name = ToolName::new(canonical_name.to_owned()).map_err(|error| {
        ToolRuntimeError::from_sensitive_source(
            ToolRuntimeErrorKind::InvalidDefinition,
            "standard tool name is invalid",
            &error,
        )
    })?;
    ToolDefinition::new(
        name,
        STANDARD_CODING_TOOL_VERSION,
        description,
        ToolInputContract::structured(schema).map_err(|error| {
            ToolRuntimeError::from_sensitive_source(
                ToolRuntimeErrorKind::InvalidDefinition,
                "standard tool input contract is invalid",
                &error,
            )
        })?,
        match output {
            StandardOutput::Text => ToolOutputContract::utf8(1_048_576),
            StandardOutput::ModelContent => ToolOutputContract::model_content(128, 1_048_576),
        }
        .map_err(|error| {
            ToolRuntimeError::from_sensitive_source(
                ToolRuntimeErrorKind::InvalidDefinition,
                "standard tool output contract is invalid",
                &error,
            )
        })?,
        concurrency,
        effect,
    )
    .map_err(|error| {
        ToolRuntimeError::from_sensitive_source(
            ToolRuntimeErrorKind::InvalidDefinition,
            "standard tool definition is invalid",
            &error,
        )
    })
}

/// Exclusive concurrency over the named workspace resources.
///
/// # Errors
///
/// Returns an invalid-definition error when a resource key is not valid.
pub fn workspace_concurrency(keys: &[&str]) -> Result<ToolConcurrency, ToolRuntimeError> {
    keys.iter()
        .map(|key| ToolResourceKey::new((*key).to_owned()))
        .collect::<Result<Vec<_>, _>>()
        .map(ToolConcurrency::ResourceExclusive)
        .map_err(|error| {
            ToolRuntimeError::from_sensitive_source(
                ToolRuntimeErrorKind::InvalidDefinition,
                "standard tool resource identity is invalid",
                &error,
            )
        })
}
