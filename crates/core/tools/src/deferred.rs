//! Deferred capabilities: optional tools a node does not see up front.
//!
//! Every optional pack and every MCP server is [`ToolExposure::Deferred`]
//! unless its configuration opts it into [`ToolExposure::Eager`]. A deferred
//! tool is kept out of the node's presented catalog and out of its Turn-0
//! prompt, except for one inventory line that names each namespace and how
//! many tools it holds. The node finds one with [`DeferredCatalog::search`]
//! and runs it with [`DeferredCatalog::call`]: in Direct as the `tool_search`
//! and `tool_call` tools ([`DeferredCatalog::registrations`]), in Code Mode as
//! `tools.search` and `tools.call` inside a cell, over the same handlers.
//!
//! A call is admitted as a direct call of the tool is: its arguments are
//! validated against its definition, the catalog's policy evaluates it under
//! that definition (a `read_only` node's fence denies a mutating tool), and
//! it runs under the calling context's cancellation, deadline and
//! environment with a grant bound to the inner invocation. Its outcome is the
//! tool's own, so untrusted-data framing and images pass through unchanged.

use std::collections::BTreeMap;
use std::sync::Arc;

use plakous_model::{
    ToolConcurrency, ToolCorrelation, ToolDefinition, ToolEffect, ToolInputContract, ToolName,
    ToolOutputContract,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::policy::{EffectAuthorizationBinding, EffectAuthorizationGrant};
use crate::{
    Earned, EffectAuthorizationGrantSource, FrozenToolRegistry, MenuEntry, PromptContribution,
    RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId,
    ToolFuture, ToolInvocation, ToolInvocationRequest, ToolOutcome, ToolOwnerClass, ToolPack,
    ToolPolicy, ToolPolicyDecision, ToolPolicyRequest, ToolRegistration, ToolRegistryBuilder,
    ToolRegistryLimits, ToolRuntimeError, ToolRuntimeErrorKind, object_schema,
};

/// The Direct name of [`DeferredCatalog::search`].
pub const TOOL_SEARCH_NAME: &str = "tool_search";
/// The Direct name of [`DeferredCatalog::call`].
pub const TOOL_CALL_NAME: &str = "tool_call";
/// The registered id of the line's `tool_call`.
pub const TOOL_CALL_ID: &str = "plakous.deferred.tool_call.v1";
/// The registered id a Code Mode cell admits `tools.call` under.
pub const NESTED_CALL_ID: &str = "plakous.code-mode.nested.call.v1";

/// Whether a policy request for the registered tool `id` named `name` is
/// the catalog's `tool_call`, from the line's registry or a cell's
/// `tools.call`. The catalog admits each inner call under the same policy
/// and the inner tool's own definition, so a fence that denies mutating
/// tools may admit this one by its id.
#[must_use]
pub fn is_tool_call(id: &str, name: &str) -> bool {
    name == TOOL_CALL_NAME && (id == TOOL_CALL_ID || id == NESTED_CALL_ID)
}

/// Most tools one search returns.
const MAX_SEARCH_RESULTS: usize = 10;
/// Most bytes of one search result.
const MAX_SEARCH_BYTES: usize = 48 * 1024;
/// Most bytes of a search result's listed tools: the bound less the room
/// its query and counts take.
const MAX_SEARCH_ENTRY_BYTES: usize = MAX_SEARCH_BYTES - 1024;
/// Most bytes of the description a compacted entry keeps.
const MAX_COMPACT_DESCRIPTION_BYTES: usize = 1024;
const ISSUER: &[u8] = b"plakous.deferred.v1";

/// Whether an optional pack or MCP server is presented up front or found on
/// demand. Configuration documents spell it `"deferred"` or `"eager"`; an
/// absent value is `deferred`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExposure {
    /// Kept out of the catalog and the prompt; found with `tool_search`.
    #[default]
    Deferred,
    /// Presented in the catalog like a core tool.
    Eager,
}

/// What a deferred tool's result holds beyond its output contract.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DeferredReturns {
    /// The output contract says it all.
    #[default]
    Contract,
    /// The text is always one JSON value.
    Json,
}

/// One deferred tool: its registration and the namespace it is listed under.
#[derive(Clone)]
pub struct DeferredTool {
    namespace: Arc<str>,
    registration: ToolRegistration,
    returns: DeferredReturns,
}

impl std::fmt::Debug for DeferredTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeferredTool")
            .field("namespace", &self.namespace)
            .field("name", self.registration.name())
            .finish_non_exhaustive()
    }
}

impl DeferredTool {
    /// `registration` listed under `namespace`, such as `web` or `mcp:linear`.
    #[must_use]
    pub fn new(namespace: impl Into<Arc<str>>, registration: ToolRegistration) -> Self {
        Self {
            namespace: namespace.into(),
            registration,
            returns: DeferredReturns::Contract,
        }
    }

    /// Declares that the tool's text is always one JSON value.
    #[must_use]
    pub const fn returning_json(mut self) -> Self {
        self.returns = DeferredReturns::Json;
        self
    }

    /// The namespace it is listed under.
    #[must_use]
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Its registration.
    #[must_use]
    pub const fn registration(&self) -> &ToolRegistration {
        &self.registration
    }

    /// Its definition.
    #[must_use]
    pub const fn definition(&self) -> &ToolDefinition {
        self.registration.definition()
    }

    /// What its result holds.
    #[must_use]
    pub const fn returns(&self) -> DeferredReturns {
        self.returns
    }

    /// Whether an MCP server owns it, whose results are untrusted text.
    #[must_use]
    pub const fn is_mcp(&self) -> bool {
        matches!(self.registration.owner(), ToolOwnerClass::Mcp(_))
    }
}

/// The deferred tools of one node, searched and called on demand.
pub struct DeferredCatalog {
    tools: Vec<DeferredTool>,
    registry: FrozenToolRegistry,
    policy: Arc<dyn ToolPolicy>,
    /// One lock per resource key an inner call claimed, so calls a cell
    /// runs at once still run one at a time per key (per MCP server), as
    /// the scheduler runs direct calls.
    resources: std::sync::Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl std::fmt::Debug for DeferredCatalog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeferredCatalog")
            .field("tools", &self.tools)
            .finish_non_exhaustive()
    }
}

impl DeferredCatalog {
    /// A catalog of `tools`, in order, each call admitted by `policy`.
    ///
    /// # Errors
    ///
    /// Returns the registry's error for a duplicate name, and refuses a
    /// namespace that is empty or not printable.
    pub fn new(
        tools: Vec<DeferredTool>,
        policy: Arc<dyn ToolPolicy>,
    ) -> Result<Self, ToolRuntimeError> {
        // A full 512-tool MCP listing can coexist with deferred packs.
        let mut builder = ToolRegistryBuilder::new(ToolRegistryLimits {
            max_tools: 1024,
            ..ToolRegistryLimits::default()
        });
        for tool in &tools {
            if tool.namespace.is_empty()
                || tool
                    .namespace
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control() || ch == ',')
            {
                return Err(ToolRuntimeError::new(
                    ToolRuntimeErrorKind::InvalidDefinition,
                    "a deferred namespace must be one printable word",
                ));
            }
            builder.register(tool.registration.clone())?;
        }
        Ok(Self {
            tools,
            registry: builder.freeze(),
            policy,
            resources: std::sync::Mutex::default(),
        })
    }

    /// The same catalog without its mutating tools, for a `read_only` node:
    /// neither search nor call ever names them.
    ///
    /// # Errors
    ///
    /// Never fails for a catalog [`Self::new`] admitted.
    pub fn without_mutating(self) -> Result<Self, ToolRuntimeError> {
        let tools = self
            .tools
            .into_iter()
            .filter(|tool| tool.definition().effect() == ToolEffect::ReadOnly)
            .collect();
        Self::new(tools, self.policy)
    }

    /// The content-addressed identity of the catalog's tools, which every
    /// binding that reaches them names.
    ///
    /// # Errors
    ///
    /// Returns a resource-limit error when identity encoding exceeds digest bounds.
    pub fn identity_digest(&self) -> Result<plakous_model::Digest, ToolRuntimeError> {
        self.registry.registry_identity_digest()
    }

    /// Whether it holds no tool; such a node gets no inventory line and no
    /// discovery tool.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Its tools, in order.
    #[must_use]
    pub fn tools(&self) -> &[DeferredTool] {
        &self.tools
    }

    /// The tool named `name`.
    #[must_use]
    pub fn tool(&self, name: &str) -> Option<&DeferredTool> {
        self.tools
            .iter()
            .find(|tool| tool.registration.name().as_str() == name)
    }

    /// Each namespace with how many tools it holds, in first-listed order.
    #[must_use]
    pub fn namespaces(&self) -> Vec<(&str, usize)> {
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for tool in &self.tools {
            match counts
                .iter_mut()
                .find(|(namespace, _)| *namespace == tool.namespace())
            {
                Some((_, count)) => *count += 1,
                None => counts.push((tool.namespace(), 1)),
            }
        }
        counts
    }

    /// The one prompt line naming each namespace and its count, or `None`
    /// for an empty catalog.
    #[must_use]
    pub fn inventory_line(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let listed = self
            .namespaces()
            .into_iter()
            .map(|(namespace, count)| format!("{namespace} ({count})"))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "Deferred capabilities (inspect before calling): {listed}"
        ))
    }

    /// The pack that earns the inventory line and how to reach the tools:
    /// with `tool_search` and `tool_call`, or in Code Mode with `tools.search`
    /// and `tools.call` inside a cell. It presents no tool of its own; an
    /// empty catalog earns nothing.
    #[must_use]
    pub fn prompt_pack(&self, code_mode: bool) -> Arc<dyn ToolPack> {
        let contribution = self.inventory_line().map(|line| {
            let how = if code_mode {
                "Inside exec, `tools.search(query)` returns matching tools with their exact input schemas, and `tools.call(name, args)` runs one."
            } else {
                "tool_search returns matching tools with their exact input schemas; run one with tool_call."
            };
            PromptContribution::new("deferred.inventory", Earned::Always, &format!("{line}. {how}"))
        });
        Arc::new(DeferredPromptPack {
            contributions: contribution.into_iter().collect(),
        })
    }

    /// Searches the catalog. An empty query lists each namespace with its
    /// tool names; a query naming a namespace or a tool lists those tools;
    /// any other query ranks tools by the words it shares with their name,
    /// namespace and description. Each listed tool carries its description,
    /// whether it may mutate, its exact JSON input schema and what it returns.
    #[must_use]
    pub fn search(&self, query: &str) -> Value {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            let namespaces = self
                .namespaces()
                .into_iter()
                .map(|(namespace, count)| {
                    let names = self
                        .tools
                        .iter()
                        .filter(|tool| tool.namespace() == namespace)
                        .map(|tool| tool.registration.name().as_str())
                        .collect::<Vec<_>>();
                    json!({ "namespace": namespace, "tools": count, "names": names })
                })
                .collect::<Vec<_>>();
            return json!({
                "namespaces": namespaces,
                "next": "Search a namespace or a word for tools with their input schemas.",
            });
        }
        let exact = self
            .tools
            .iter()
            .filter(|tool| {
                tool.registration
                    .name()
                    .as_str()
                    .eq_ignore_ascii_case(&query)
                    || tool.namespace().eq_ignore_ascii_case(&query)
            })
            .collect::<Vec<_>>();
        let matched = if exact.is_empty() {
            let words = query
                .split(|ch: char| ch.is_whitespace() || ch == ',')
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>();
            let mut scored = self
                .tools
                .iter()
                .enumerate()
                .filter_map(|(index, tool)| {
                    let name = tool.registration.name().as_str().to_lowercase();
                    let namespace = tool.namespace().to_lowercase();
                    let description = tool.definition().description().to_lowercase();
                    let score = words
                        .iter()
                        .map(|word| {
                            usize::from(name.contains(word)) * 3
                                + usize::from(namespace.contains(word)) * 2
                                + usize::from(description.contains(word))
                        })
                        .sum::<usize>();
                    (score > 0).then_some((score, index, tool))
                })
                .collect::<Vec<_>>();
            scored.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
            scored.into_iter().map(|(_, _, tool)| tool).collect()
        } else {
            exact
        };
        let total = matched.len();
        let mut listed = Vec::new();
        let mut bytes = 0;
        let mut truncated = total > MAX_SEARCH_RESULTS;
        for tool in matched.into_iter().take(MAX_SEARCH_RESULTS) {
            let mut entry = describe(tool);
            let mut size = entry.to_string().len() + 1;
            // A first entry too large for the bound alone is listed without
            // its schema, so the result stays within the bound.
            if listed.is_empty() && size > MAX_SEARCH_ENTRY_BYTES {
                entry = compact(tool);
                size = entry.to_string().len() + 1;
            }
            if bytes + size > MAX_SEARCH_ENTRY_BYTES {
                truncated = true;
                break;
            }
            bytes += size;
            listed.push(entry);
        }
        let mut result = json!({ "query": query, "tools": listed, "matched": total });
        if truncated {
            result["truncated"] = Value::Bool(true);
        }
        if total == 0 {
            result["next"] =
                Value::from("No tool matched; search with an empty query to list the namespaces.");
        }
        result
    }

    /// Runs the deferred tool `name` with `arguments` under `context`, as a
    /// direct call of it runs: arguments validated against its definition,
    /// admitted by the catalog's policy under that definition, and executed
    /// under the calling context with a grant for the inner invocation.
    /// A refusal the model can correct is a failed outcome.
    ///
    /// # Errors
    ///
    /// Returns the policy's own failure, and the tool's runtime error.
    pub async fn call(
        &self,
        name: &str,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutcome, ToolRuntimeError> {
        let Some(tool) = self.tool(name) else {
            return ToolOutcome::failure_text(format!(
                "no deferred tool {name}; search with tool_search first"
            ));
        };
        context.check_cancelled()?;
        let definition = tool.definition();
        let raw = match (definition.input(), arguments) {
            (ToolInputContract::Utf8(_), Value::String(text)) => text,
            (_, Value::Null) => "{}".to_owned(),
            // `tool_call` carries the arguments as JSON text.
            (_, Value::String(text)) if text.trim().is_empty() => "{}".to_owned(),
            (_, Value::String(text)) => text,
            (_, arguments) => arguments.to_string(),
        };
        let invocation = match self.registry.prepare(ToolInvocationRequest::new(
            context.run_id(),
            context.turn_id(),
            context.attempt_id(),
            context.call_id(),
            definition.name().clone(),
            ToolCorrelation::default(),
            raw,
        )) {
            Ok(invocation) => invocation,
            Err(error) => {
                return ToolOutcome::failure_text(format!("{name}: {error}"));
            }
        };
        let revision = self.policy.revision();
        let environment = Arc::clone(context.environment());
        let binding = EffectAuthorizationBinding::for_invocation(
            &invocation,
            environment.descriptor().clone(),
            revision.clone(),
        )?;
        let request = ToolPolicyRequest::new(
            invocation.clone(),
            definition.clone(),
            environment,
            revision,
            binding.clone(),
        );
        match self.policy.evaluate(request).await? {
            ToolPolicyDecision::Allowed => {}
            ToolPolicyDecision::Denied(denial) => {
                return ToolOutcome::failure_text(format!(
                    "{name} was denied: {}",
                    denial.reason()
                ));
            }
            ToolPolicyDecision::DecisionRequired(_) => {
                return ToolOutcome::failure_text(format!(
                    "{name} needs an operator decision, which tool_call cannot wait for"
                ));
            }
        }
        let inner = context
            .clone()
            .with_authorization_grant(EffectAuthorizationGrant::new(
                binding,
                EffectAuthorizationGrantSource::Policy,
            ));
        let executor = self.registry.executor(&invocation)?;
        // Hold the inner call's resource keys, sorted, for its whole run.
        let mut keys = match executor.dispatch_concurrency(&invocation, context.environment()) {
            Some(ToolConcurrency::ResourceExclusive(keys)) => keys
                .iter()
                .map(|key| key.as_str().to_owned())
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        keys.sort();
        keys.dedup();
        let locks = {
            let mut resources = self
                .resources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            keys.into_iter()
                .map(|key| Arc::clone(resources.entry(key).or_default()))
                .collect::<Vec<_>>()
        };
        let mut held = Vec::with_capacity(locks.len());
        for lock in &locks {
            held.push(lock.lock().await);
        }
        let outcome = executor.execute(invocation, inner).await?;
        drop(held);
        Ok(outcome.enforce_completed_output_contract(definition.output(), definition.effect()))
    }

    /// The Direct discovery tools over this catalog, `tool_search` then
    /// `tool_call`, nested-eligible so a passthrough menu may present them.
    /// Their binding identity names every deferred tool's identity, so a
    /// changed catalog is a changed registry.
    ///
    /// # Errors
    ///
    /// Returns a definition error when a fixed definition cannot freeze.
    pub fn registrations(self: &Arc<Self>) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
        let digest = self.identity_digest()?;
        [(TOOL_SEARCH_NAME, false), (TOOL_CALL_NAME, true)]
            .into_iter()
            .map(|(name, call)| {
                let definition = if call {
                    call_definition()?
                } else {
                    search_definition()?
                };
                Ok(ToolRegistration::new(
                    RegisteredToolId::new(if call {
                        TOOL_CALL_ID.to_owned()
                    } else {
                        format!("plakous.deferred.{name}.v1")
                    })?,
                    ToolExecutorId::new(format!("plakous.deferred.{name}.executor.v1"))?,
                    ToolExecutorBindingIdentity::new(
                        1,
                        &[ISSUER, name.as_bytes(), &digest.identity_bytes()],
                    )?,
                    definition,
                    Arc::new(MetaExecutor {
                        catalog: Arc::clone(self),
                        call,
                    }),
                )
                .nested_eligible())
            })
            .collect()
    }
}

/// One listed tool as a search returns it.
fn describe(tool: &DeferredTool) -> Value {
    let definition = tool.definition();
    let input = match definition.input() {
        ToolInputContract::Structured(schema) => schema.wire_document(),
        _ => json!({ "type": "string" }),
    };
    let returns = match (definition.output(), tool.returns()) {
        (_, DeferredReturns::Json) => Value::from("json"),
        (ToolOutputContract::Utf8(_), _) => Value::from("text"),
        (ToolOutputContract::Structured(schema), _) => schema.document().value().as_ref().clone(),
        _ if tool.is_mcp() => Value::from("untrusted text, with any images"),
        _ => Value::from("text, or images"),
    };
    json!({
        "name": definition.name().as_str(),
        "namespace": tool.namespace(),
        "description": definition.description(),
        "mutability": match definition.effect() {
            ToolEffect::ReadOnly => "read_only",
            _ => "mutating",
        },
        "input_schema": input,
        "returns": returns,
    })
}

/// A listed tool whose full entry does not fit one search result: its
/// description bounded and its schema left out.
fn compact(tool: &DeferredTool) -> Value {
    let definition = tool.definition();
    let description = definition.description();
    let mut end = description.len().min(MAX_COMPACT_DESCRIPTION_BYTES);
    while !description.is_char_boundary(end) {
        end -= 1;
    }
    json!({
        "name": definition.name().as_str(),
        "namespace": tool.namespace(),
        "description": &description[..end],
        "mutability": match definition.effect() {
            ToolEffect::ReadOnly => "read_only",
            _ => "mutating",
        },
        "input_schema": { "type": "object" },
        "returns": "text",
        "schema_omitted": true,
    })
}

fn invalid(error: impl std::fmt::Display) -> ToolRuntimeError {
    ToolRuntimeError::new(
        ToolRuntimeErrorKind::InvalidDefinition,
        format!("deferred tool definition is invalid: {error}"),
    )
}

/// The definition of `tool_search`.
///
/// # Errors
///
/// Never fails; the fallible shape matches [`ToolDefinition::new`].
pub fn search_definition() -> Result<ToolDefinition, ToolRuntimeError> {
    ToolDefinition::new(
        ToolName::new(TOOL_SEARCH_NAME).map_err(invalid)?,
        "plakous.deferred.v1",
        "Search the deferred capabilities by keyword or namespace. An empty query lists the \
         namespaces; a query returns matching tools with their description, mutability, exact \
         JSON input schema and result.",
        ToolInputContract::structured(object_schema(
            json!({ "query": { "type": "string", "maxLength": 256,
                "description": "Words, a namespace or a tool name; empty lists the namespaces." } }),
            &["query"],
        ))
        .map_err(invalid)?,
        ToolOutputContract::portable_model_content(),
        ToolConcurrency::Parallel,
        ToolEffect::ReadOnly,
    )
    .map_err(invalid)
}

/// The definition of `tool_call`. It may run a mutating tool, so it is
/// mutating itself; the catalog admits the inner call under the inner
/// tool's own definition.
///
/// # Errors
///
/// Never fails; the fallible shape matches [`ToolDefinition::new`].
pub fn call_definition() -> Result<ToolDefinition, ToolRuntimeError> {
    ToolDefinition::new(
        ToolName::new(TOOL_CALL_NAME).map_err(invalid)?,
        "plakous.deferred.v1",
        "Run one deferred tool that tool_search returned, by its exact name, with arguments \
         (JSON text) matching its input schema.",
        ToolInputContract::structured(object_schema(
            json!({
                "name": { "type": "string", "minLength": 1, "maxLength": 128,
                    "description": "The tool's exact name." },
                "arguments": { "type": "string", "maxLength": 262_144,
                    "description": "The tool's arguments as one JSON object, such as {\"query\":\"x\"}; {} when it takes none." }
            }),
            &["name"],
        ))
        .map_err(invalid)?,
        ToolOutputContract::portable_model_content(),
        ToolConcurrency::Serial,
        ToolEffect::Mutating,
    )
    .map_err(invalid)
}

struct MetaExecutor {
    catalog: Arc<DeferredCatalog>,
    call: bool,
}

impl ToolExecutor for MetaExecutor {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            let input = invocation.arguments().value();
            if !self.call {
                let query = input
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                return ToolOutcome::success_text(self.catalog.search(query).to_string());
            }
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let arguments = input.get("arguments").cloned().unwrap_or(Value::Null);
            self.catalog.call(name, arguments, &context).await
        })
    }
}

/// A pack with instruction text only.
struct DeferredPromptPack {
    contributions: Vec<PromptContribution>,
}

impl ToolPack for DeferredPromptPack {
    fn id(&self) -> &'static str {
        "plakous.deferred.v1"
    }

    fn menu(&self) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
        Ok(Vec::new())
    }

    fn contributions(&self) -> &[PromptContribution] {
        &self.contributions
    }
}

/// The JSON Schema of a search result, as a cell's declaration names it.
#[must_use]
pub fn search_result_schema() -> Value {
    let string = json!({ "type": "string" });
    json!({
        "type": "object",
        "properties": {
            "query": string,
            "matched": { "type": "integer" },
            "truncated": { "type": "boolean" },
            "next": string,
            "namespaces": { "type": "array", "items": {
                "type": "object",
                "properties": {
                    "namespace": string,
                    "tools": { "type": "integer" },
                    "names": { "type": "array", "items": string }
                },
                "required": ["namespace", "tools", "names"]
            } },
            "tools": { "type": "array", "items": {
                "type": "object",
                "properties": {
                    "name": string,
                    "namespace": string,
                    "description": string,
                    "mutability": { "type": "string", "enum": ["read_only", "mutating"] },
                    "input_schema": { "type": "object" },
                    "returns": {},
                    "schema_omitted": { "type": "boolean" }
                },
                "required": ["name", "namespace", "description", "mutability", "input_schema", "returns"]
            } }
        },
        "required": []
    })
}

/// The deferred namespace of an MCP server's tools.
#[must_use]
pub fn mcp_namespace(server: &str) -> String {
    format!("mcp:{server}")
}

/// Splits `tools` by `exposure` per namespace: an eager namespace's tools
/// are returned to present, a deferred one's become catalog entries.
#[must_use]
pub fn partition_by_exposure(
    tools: Vec<DeferredTool>,
    exposure: &BTreeMap<String, ToolExposure>,
) -> (Vec<ToolRegistration>, Vec<DeferredTool>) {
    let mut eager = Vec::new();
    let mut deferred = Vec::new();
    for tool in tools {
        match exposure.get(tool.namespace()).copied().unwrap_or_default() {
            ToolExposure::Eager => eager.push(tool.registration),
            ToolExposure::Deferred => deferred.push(tool),
        }
    }
    (eager, deferred)
}

#[cfg(test)]
#[path = "deferred/tests.rs"]
mod tests;
