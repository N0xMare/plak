//! Tool definition and tool-choice lowering for request bodies.

use super::{
    BTreeSet, CompiledToolProjectionV2, ConfiguredTool, CustomToolPolicy, FunctionStrictPolicy,
    FunctionToolChoiceWire, ModelRequest, ProjectedToolDefinitionV2, ResponsesCanonicalTool,
    ResponsesRequestConfig, ResponsesRequestError, ResponsesRequestOptionError,
    ResponsesRequestPolicy, ToolChoice, ToolDefinition, ToolInputContract, ToolName, Value, json,
};
use crate::families::responses::{ResponsesCanonicalToolKind, ResponsesCanonicalToolOwner};

/// Reports whether a definition explicitly declares free-form UTF-8 input.
#[must_use]
pub fn is_string_custom_tool_definition(tool: &ToolDefinition) -> bool {
    matches!(tool.input(), ToolInputContract::Utf8(_))
}

/// Reports whether a canonical definition remains a provider-visible custom
/// tool after applying an exact V2 projection.
#[must_use]
pub fn is_unprojected_string_custom_tool_definition(
    request: &ModelRequest,
    tool: &ToolDefinition,
) -> bool {
    is_string_custom_tool_definition(tool)
        && !request.tool_projection().is_some_and(|projection| {
            projection
                .definitions()
                .iter()
                .any(|entry| entry.covers_canonical_name(tool.name()))
        })
}

/// Builds the exact provider-visible local-tool table used by canonical
/// Responses decoding after an optional V2 projection. Each tool carries the
/// owner its configured tool names, so a call decodes with it from the first
/// parse.
#[must_use]
pub fn canonical_local_tools(request: &ModelRequest) -> Vec<ResponsesCanonicalTool> {
    let tool = |name: &ToolName, custom: bool| {
        let owner = match request.local_tool_owner(name) {
            plakous_model::ToolExecutionOwner::Mcp { server } => {
                ResponsesCanonicalToolOwner::Mcp(server)
            }
            _ => ResponsesCanonicalToolOwner::Local,
        };
        let kind = if custom {
            ResponsesCanonicalToolKind::Custom
        } else {
            ResponsesCanonicalToolKind::Function
        };
        ResponsesCanonicalTool::new(name.clone(), kind, owner)
    };
    if let Some(projection) = request.tool_projection() {
        return projection
            .definitions()
            .iter()
            .map(|entry| {
                // Landing resolves an exposure covering several operations by
                // its arguments, to the exposure's declared canonical name for
                // every call that lowers to it or does not prepare. The
                // protocol cannot read arguments, so it records that name: an
                // artifact's covered projection then binds the name landing
                // commits. The exposed name is never a landed name.
                tool(
                    entry.exposed_name(),
                    matches!(
                        entry.presentation(),
                        plakous_model::ProjectedToolPresentationV2::CustomUtf8 { .. }
                    ),
                )
                .with_canonical_name(entry.canonical_name().clone())
            })
            .collect();
    }
    request
        .tools()
        .iter()
        .map(|configured| {
            let canonical = configured.definition();
            tool(
                canonical.name(),
                is_string_custom_tool_definition(canonical),
            )
        })
        .collect()
}

fn function_definition(
    name: &ToolName,
    description: &str,
    parameters: Value,
    strict: FunctionStrictPolicy,
) -> Value {
    let mut wire = json!({
        "type": "function",
        "name": name.as_str(),
        "description": description,
    });
    wire["parameters"] = parameters;
    match strict {
        FunctionStrictPolicy::IncludeTrue => wire["strict"] = Value::Bool(true),
        FunctionStrictPolicy::IncludeFalse => wire["strict"] = Value::Bool(false),
        FunctionStrictPolicy::IncludeNull => wire["strict"] = Value::Null,
        FunctionStrictPolicy::Omit => {}
    }
    wire
}

fn lower_projected_tool_definition(
    tool: &ProjectedToolDefinitionV2,
    policy: ResponsesRequestPolicy,
) -> Result<Value, ResponsesRequestError> {
    match tool.presentation() {
        plakous_model::ProjectedToolPresentationV2::StructuredFunction { input_schema } => {
            Ok(function_definition(
                tool.exposed_name(),
                tool.description(),
                input_schema.wire_document(),
                policy.function_strict,
            ))
        }
        plakous_model::ProjectedToolPresentationV2::CustomUtf8 { format, .. } => {
            if policy.custom_tools == CustomToolPolicy::Reject {
                return Err(ResponsesRequestOptionError::CustomTools.into());
            }
            Ok(json!({
                "type": "custom",
                "name": tool.exposed_name().as_str(),
                "description": tool.description(),
                "format": {
                    "type": "grammar",
                    "syntax": match format.syntax() {
                        plakous_model::ProjectedCustomToolGrammarSyntaxV2::Lark => "lark",
                    },
                    "definition": format.definition(),
                }
            }))
        }
    }
}

pub(super) fn lower_tool_definitions(
    tools: &[ConfiguredTool],
    projection: Option<&CompiledToolProjectionV2>,
    config: ResponsesRequestConfig<'_>,
) -> Result<Vec<Value>, ResponsesRequestError> {
    if let Some(projection) = projection {
        return projection
            .definitions()
            .iter()
            .map(|entry| {
                if !tools
                    .iter()
                    .any(|tool| entry.covers_canonical_name(tool.definition().name()))
                {
                    return Err(ResponsesRequestOptionError::ProcessProjectionUnavailable.into());
                }
                lower_projected_tool_definition(entry, config.policy)
            })
            .collect();
    }
    tools
        .iter()
        .map(|configured| {
            let tool = configured.definition();
            match tool.input() {
                ToolInputContract::Structured(schema) => Ok(function_definition(
                    tool.name(),
                    tool.description(),
                    schema.wire_document(),
                    config.policy.function_strict,
                )),
                ToolInputContract::Utf8(_)
                    if config.policy.custom_tools != CustomToolPolicy::Reject =>
                {
                    Ok(json!({
                        "type": "custom",
                        "name": tool.name().as_str(),
                        "description": tool.description(),
                    }))
                }
                _ => Err(ResponsesRequestOptionError::CustomTools.into()),
            }
        })
        .collect()
}

pub(super) fn lower_tool_choice(
    choice: &ToolChoice,
    tools: &[ConfiguredTool],
    custom_tools: &BTreeSet<ToolName>,
) -> Result<Value, ResponsesRequestError> {
    match choice {
        ToolChoice::None => Ok(FunctionToolChoiceWire::None.to_value()),
        ToolChoice::Required => Ok(FunctionToolChoiceWire::Required.to_value()),
        ToolChoice::Specific(name) => {
            let mut selected = tools.iter().filter(|tool| tool.definition().name() == name);
            let tool = selected
                .next()
                .ok_or(ResponsesRequestOptionError::SpecificToolNotAdvertised)?;
            if selected.next().is_some() {
                return Err(ResponsesRequestOptionError::SpecificToolAmbiguous.into());
            }
            if custom_tools.contains(tool.definition().name()) {
                Ok(json!({"type": "custom", "name": name.as_str()}))
            } else {
                Ok(FunctionToolChoiceWire::Function(name.as_str().to_owned()).to_value())
            }
        }
        ToolChoice::Auto => Ok(FunctionToolChoiceWire::Auto.to_value()),
        _ => Err(ResponsesRequestOptionError::UnknownToolChoice.into()),
    }
}

pub(super) fn lower_projected_tool_choice(
    request: &ModelRequest,
    custom_tools: &BTreeSet<ToolName>,
) -> Result<Value, ResponsesRequestError> {
    if let ToolChoice::Specific(name) = request.tool_choice()
        && let Some(projection) = request.tool_projection()
    {
        let mut matches = projection
            .definitions()
            .iter()
            .filter(|entry| entry.covers_canonical_name(name));
        if let Some(entry) = matches.next() {
            if matches.next().is_some() {
                return Err(ResponsesRequestOptionError::SpecificToolAmbiguous.into());
            }
            let kind = if matches!(
                entry.presentation(),
                plakous_model::ProjectedToolPresentationV2::CustomUtf8 { .. }
            ) {
                "custom"
            } else {
                "function"
            };
            return Ok(json!({"type":kind,"name":entry.exposed_name().as_str()}));
        }
    }
    lower_tool_choice(request.tool_choice(), request.tools(), custom_tools)
}
