//! The structural invariant matrix over every `(provider × mode × role)`
//! compilation: the prompt names only tools the node can call, every
//! description names only parameters its schema has, a read-only role
//! compiles no file mutation, Code Mode presents exactly `exec` and `wait`
//! with nested return types that match each tool's output contract, and
//! the base prompt and core schemas stay inside an explicit token budget.
//!
//! Each compilation runs with no deferred capability, with the default
//! deferred catalog, and with one pack (`web`) opted in as eager: optional
//! tools stay out of the Turn-0 catalog behind one inventory line, Direct
//! adds `tool_search` and `tool_call` only when something is deferred, Code
//! Mode stays exactly `exec` and `wait`, and a read-only role's catalog names
//! no mutating tool.

use std::collections::BTreeSet;
use std::path::Path;

use plakous_model::{
    Digest, DigestDomain, EffectiveProviderConfigurationId, IntegrationClass, ToolEffect,
    ToolOutputContract,
};
use plakous_tools::deferred::ToolExposure;
use plakous_tools::{
    CompiledSurface, DeferredCatalog, DeferredTool, ToolRegistryBuilder, ToolRuntimeError,
};
use serde_json::Value;

use super::*;
use crate::prompt_impl::bases::PLAK_BASE_INSTRUCTIONS;
use crate::prompt_impl::identity::{ProductAgreementPack, PromptWorkspace};
use crate::prompt_impl::plan::target_instructions;
use crate::prompt_impl::vocabulary::Composition;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// The three wire kernels, with whether each carries `exec` as a custom
/// raw-UTF-8 tool: the only provider difference a surface sees.
const PROVIDERS: [(&str, bool); 3] = [
    ("openai.responses", true),
    ("anthropic.messages", false),
    ("openai.chat", false),
];

const ROLES: [CodingRole; 2] = [CodingRole::Mutate, CodingRole::ReadOnly];

/// Tool names no route presents any more. None may reach a prompt.
const RETIRED: [&str; 22] = [
    "apply_patch",
    "view_image",
    "grep",
    "list_dir",
    "update_plan",
    "todo_write",
    "exec_command",
    "write_stdin",
    "read_file",
    "write_file",
    "search_repository",
    "run_terminal_command",
    "get_command_or_subagent_output",
    "kill_command_or_subagent",
    "exec_js",
    "wait_js",
    "exec_py",
    "wait_py",
    "Read",
    "Bash",
    "WebSearch",
    "WebFetch",
];

/// Parameters retired with their tools. No description may name them.
const RETIRED_PARAMETERS: [&str; 7] = [
    "cmd",
    "file_path",
    "old_string",
    "new_string",
    "task_id",
    "edits",
    "patch",
];

/// The process tools a read-only role keeps: it may run commands, which the
/// line's occupancy policy fences. Nothing else it compiles may mutate.
const PROCESS_TOOLS: [&str; 3] = ["bash", "process_wait", "process_stop"];

/// Base prompt budget, in estimated tokens (four bytes a token).
const BASE_PROMPT_TOKENS: usize = 350;
/// Base prompt plus every derived line and the core Direct schemas.
const DIRECT_CORE_TOKENS: usize = 1_600;
/// [`DIRECT_CORE_TOKENS`] plus the inventory line and the two discovery
/// tools: deferring is cheaper than presenting even one optional pack.
const DIRECT_DEFERRED_TOKENS: usize = 1_900;
/// A basic single node's harness environment, which must stay under it
/// (spec 02 §6.7).
const SINGLE_NODE_TOKENS: usize = 4_000;

/// Which optional capabilities a node has.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Optional {
    /// None at all.
    None,
    /// Every optional pack and MCP server, deferred by default.
    Deferred,
    /// The same with `web` opted in as eager.
    WebEager,
}

const OPTIONAL: [Optional; 3] = [Optional::None, Optional::Deferred, Optional::WebEager];

/// Echoes its arguments; the matrix never runs it.
struct Echo;

impl plakous_tools::ToolExecutor for Echo {
    fn execute(
        self: Arc<Self>,
        invocation: plakous_tools::ToolInvocation,
        _context: plakous_tools::ToolContext,
    ) -> plakous_tools::ToolFuture {
        Box::pin(async move {
            plakous_tools::ToolOutcome::success_text(invocation.arguments().value().to_string())
        })
    }
}

/// The optional tools, by namespace: two of each kind a line composes.
fn optional_tools() -> Result<Vec<DeferredTool>, Box<dyn std::error::Error>> {
    [
        (
            "sessions",
            "sessions_search",
            "Search earlier sessions.",
            ToolEffect::ReadOnly,
        ),
        (
            "sessions",
            "sessions_read",
            "Read one earlier session.",
            ToolEffect::ReadOnly,
        ),
        ("web", "web_search", "Search the web.", ToolEffect::ReadOnly),
        ("web", "fetch_url", "Fetch one page.", ToolEffect::ReadOnly),
        (
            "amp",
            "external_agent_spawn",
            "Start a cloud sub-agent.",
            ToolEffect::Mutating,
        ),
        (
            "amp",
            "external_agent_wait",
            "Wait on cloud sub-agents.",
            ToolEffect::ReadOnly,
        ),
        (
            "mcp:linear",
            "mcp__linear__list_issues",
            "List issues.",
            ToolEffect::ReadOnly,
        ),
        (
            "mcp:linear",
            "mcp__linear__create_issue",
            "Create an issue.",
            ToolEffect::Mutating,
        ),
    ]
    .into_iter()
    .map(|(namespace, name, description, effect)| {
        let definition = plakous_model::ToolDefinition::new(
            ToolName::new(name)?,
            "matrix.v1",
            description,
            plakous_model::ToolInputContract::structured(plakous_tools::object_schema(
                serde_json::json!({ "q": { "type": "string" } }),
                &["q"],
            ))?,
            ToolOutputContract::portable_model_content(),
            plakous_model::ToolConcurrency::Serial,
            effect,
        )?;
        let mut registration = plakous_tools::ToolRegistration::new(
            plakous_tools::RegisteredToolId::new(format!("matrix.{name}.v1"))?,
            plakous_tools::ToolExecutorId::new(format!("matrix.{name}.executor.v1"))?,
            plakous_tools::ToolExecutorBindingIdentity::new(1, &[name.as_bytes()])?,
            definition,
            Arc::new(Echo),
        )
        .nested_eligible();
        if let Some(server) = namespace.strip_prefix("mcp:") {
            registration = registration.with_owner(plakous_tools::ToolOwnerClass::Mcp(
                plakous_tools::McpServerName::new(server)?,
            ));
        }
        Ok(DeferredTool::new(namespace, registration))
    })
    .collect()
}

/// A node's optional tools for `role`: the eager registrations it presents
/// and the deferred catalog it reaches on demand.
fn optional(
    optional: Optional,
    role: CodingRole,
) -> Result<(Vec<plakous_tools::ToolRegistration>, Arc<DeferredCatalog>), Box<dyn std::error::Error>>
{
    let tools = match optional {
        Optional::None => Vec::new(),
        Optional::Deferred | Optional::WebEager => optional_tools()?,
    };
    let exposure = match optional {
        Optional::WebEager => [("web".to_owned(), ToolExposure::Eager)].into(),
        Optional::None | Optional::Deferred => std::collections::BTreeMap::new(),
    };
    let (eager, deferred) = plakous_tools::partition_by_exposure(tools, &exposure);
    let eager = eager
        .into_iter()
        .filter(|registration| {
            role == CodingRole::Mutate || registration.definition().effect() == ToolEffect::ReadOnly
        })
        .collect();
    let catalog = deferred_for_role(
        DeferredCatalog::new(deferred, Arc::new(plakous_tools::AlwaysAllowPolicy))?,
        role,
    )?;
    Ok((eager, Arc::new(catalog)))
}

fn tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

/// The harness environment: `prompt` plus the compact `tools[]` JSON.
fn harness_tokens(prompt: &str, tools: &[(String, String, Value)]) -> usize {
    let tools = tools
        .iter()
        .map(|(name, description, schema)| {
            serde_json::json!({"name": name, "description": description, "input_schema": schema})
        })
        .collect::<Vec<_>>();
    tokens(&(prompt.to_owned() + &Value::from(tools).to_string()))
}

fn target(protocol: &str) -> Result<ProviderModelProjectionIdentityV2, Box<dyn std::error::Error>> {
    let effective: EffectiveProviderConfigurationId =
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::EffectiveProviderConfiguration,
            5,
            &[b"coding-matrix", protocol.as_bytes()],
        )?)?)?;
    Ok(ProviderModelProjectionIdentityV2::new(
        IntegrationClass::Standard,
        protocol,
        "matrix.route",
        "matrix.profile",
        "matrix-family",
        "matrix-model",
        "matrix-model",
        effective,
        plakous_tools::PROCESS_TOOL_PROJECTION_REVISION,
    )?)
}

/// Every standard coding tool registered, as a session's registry holds
/// them whatever role a node compiles, with `extra` beside them.
fn registry(
    extra: Vec<plakous_tools::ToolRegistration>,
) -> Result<FrozenToolRegistry, ToolRuntimeError> {
    let mut builder = ToolRegistryBuilder::default();
    plakous_tools::register_packs(&standard_coding_packs_in_memory()?, &mut builder)?;
    for registration in extra {
        builder.register(registration)?;
    }
    Ok(builder.freeze())
}

/// The node's callable surface for `role`: the coding menus, its eager
/// optional tools, its deferred catalog's discovery (Direct only) and
/// inventory, and the product agreements, whose paragraphs the presented
/// tools earn.
fn surface_with(
    role: CodingRole,
    protocol: &str,
    optional: Optional,
    code_mode: bool,
) -> Result<(CompiledSurface, FrozenToolRegistry, Arc<DeferredCatalog>), Box<dyn std::error::Error>>
{
    let (eager, catalog) = self::optional(optional, role)?;
    let names = eager
        .iter()
        .map(|registration| registration.name().clone())
        .collect::<Vec<_>>();
    let mut extra = eager;
    if !code_mode && !catalog.is_empty() {
        extra.extend(catalog.registrations()?);
    }
    let registry = registry(extra)?;
    let mut packs = surface_packs(
        plakous_tools::JobConfig::default(),
        role,
        &names,
        &catalog,
        code_mode,
    )?;
    packs.push(Arc::new(ProductAgreementPack::new()));
    let surface = compile_over(&packs, registry.clone(), target(protocol)?)?;
    Ok((surface, registry, catalog))
}

fn surface(
    role: CodingRole,
    protocol: &str,
) -> Result<(CompiledSurface, FrozenToolRegistry), Box<dyn std::error::Error>> {
    let (surface, registry, _) = surface_with(role, protocol, Optional::None, false)?;
    Ok((surface, registry))
}

fn prompt(composition: Composition, surface: &CompiledSurface) -> String {
    target_instructions(
        composition,
        surface,
        PromptWorkspace::new(Path::new("/repo"), Path::new("/repo"), "linux"),
        "matrix-model",
        None,
    )
}

/// Whether `prompt` names the tool `name`. A name that is also an English
/// word counts whenever the prompt cites it in code, calls it, or instructs
/// the model to use it as a tool.
fn references(prompt: &str, name: &str) -> bool {
    const ENGLISH: [&str; 4] = ["read", "edit", "write", "wait"];
    if !ENGLISH.contains(&name) {
        return whole_word(prompt, name);
    }
    [
        format!("`{name}`"),
        format!("tools.{name}("),
        format!("await {name}("),
        format!("{name} pages"),
        format!("{name} replaces"),
        format!("{name} creates"),
        format!("call {name} "),
        format!("use {name} "),
        format!("with {name} "),
        format!("via {name} "),
        format!("exec and {name}"),
    ]
    .iter()
    .any(|probe| prompt.contains(probe.as_str()))
}

fn whole_word(text: &str, word: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

fn properties(schema: &Value) -> BTreeSet<String> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map_or_else(BTreeSet::new, |properties| {
            properties.keys().cloned().collect()
        })
}

/// Every `(name, description, schema)` the compiled surface presents.
fn presented(surface: &CompiledSurface) -> Result<Vec<(String, String, Value)>, ToolRuntimeError> {
    let view = surface.projection().compile_request_view_v2()?;
    Ok(view
        .definitions()
        .iter()
        .map(|definition| {
            (
                definition.exposed_name().as_str().to_owned(),
                definition.description().to_owned(),
                definition.input_schema().map_or(
                    Value::Null,
                    plakous_model::PortableToolSchemaV2::wire_document,
                ),
            )
        })
        .collect())
}

/// The canonical definitions `name` lowers to.
fn canonical(
    surface: &CompiledSurface,
    registry: &FrozenToolRegistry,
    name: &ToolName,
) -> Vec<plakous_model::ToolDefinition> {
    surface
        .projection()
        .by_exposed(name)
        .into_iter()
        .flat_map(|entry| entry.canonical_operations().values())
        .filter_map(|identity| registry.definition(identity.name()).cloned())
        .collect()
}

/// Invariant 2 over one presented tool.
fn assert_parameters_exist(
    name: &str,
    description: &str,
    schema: &Value,
    universe: &BTreeSet<String>,
) {
    let own = properties(schema);
    for parameter in universe {
        if whole_word(description, parameter) {
            assert!(
                own.contains(parameter),
                "{name} names {parameter}, which its schema lacks: {description}"
            );
        }
    }
    for parameter in RETIRED_PARAMETERS {
        assert!(
            !whole_word(description, parameter),
            "{name} names the retired parameter {parameter}"
        );
    }
}

/// Every parameter any coding tool or Code Mode tool takes.
fn parameter_universe() -> Result<BTreeSet<String>, Box<dyn std::error::Error>> {
    let (surface, _) = surface(CodingRole::Mutate, "openai.chat")?;
    let mut universe = BTreeSet::new();
    for (_, _, schema) in presented(&surface)? {
        universe.extend(properties(&schema));
    }
    #[cfg(feature = "codemode")]
    {
        universe.extend(properties(&crate::codemode::presentation::exec_schema()));
        universe.extend(properties(&crate::codemode::presentation::wait_schema()));
    }
    Ok(universe)
}

/// Invariants 1 and 5 over one compiled prompt.
fn assert_prompt_names_only(prompt: &str, callable: &BTreeSet<String>, label: &str) {
    for name in RETIRED {
        assert!(
            !whole_word(prompt, name),
            "{label}: the prompt names the retired tool {name}"
        );
    }
    for name in PROCESS_TOOLS.into_iter().chain([
        "read",
        "edit",
        "write",
        "exec",
        "wait",
        "tool_search",
        "tool_call",
    ]) {
        if references(prompt, name) {
            assert!(
                callable.contains(name),
                "{label}: the prompt names {name}, which the node cannot call"
            );
        }
    }
}

/// The inventory line a node with every optional tool deferred shows.
fn inventory(role: CodingRole, optional: Optional) -> Option<&'static str> {
    match (optional, role) {
        (Optional::None, _) => None,
        (Optional::Deferred, CodingRole::Mutate) => Some(
            "Deferred capabilities (inspect before calling): sessions (2), web (2), amp (2), mcp:linear (2)",
        ),
        (Optional::Deferred, CodingRole::ReadOnly) => Some(
            "Deferred capabilities (inspect before calling): sessions (2), web (2), amp (1), mcp:linear (1)",
        ),
        (Optional::WebEager, CodingRole::Mutate) => Some(
            "Deferred capabilities (inspect before calling): sessions (2), amp (2), mcp:linear (2)",
        ),
        (Optional::WebEager, CodingRole::ReadOnly) => Some(
            "Deferred capabilities (inspect before calling): sessions (2), amp (1), mcp:linear (1)",
        ),
    }
}

#[test]
fn direct_matrix_holds_every_invariant() -> TestResult {
    let universe = parameter_universe()?;
    for (protocol, _) in PROVIDERS {
        for role in ROLES {
            for optional in OPTIONAL {
                let label = format!("{protocol} direct {role:?} {optional:?}");
                let (surface, registry, catalog) = surface_with(role, protocol, optional, false)?;
                let tools = presented(&surface)?;
                let callable = tools
                    .iter()
                    .map(|(name, _, _)| name.clone())
                    .collect::<BTreeSet<_>>();
                let mut expected: Vec<&str> = match role {
                    CodingRole::Mutate => vec![
                        "bash",
                        "edit",
                        "process_stop",
                        "process_wait",
                        "read",
                        "write",
                    ],
                    CodingRole::ReadOnly => vec!["bash", "process_stop", "process_wait", "read"],
                };
                match optional {
                    Optional::None => {}
                    Optional::Deferred => expected.extend(["tool_search", "tool_call"]),
                    Optional::WebEager => {
                        expected.extend(["web_search", "fetch_url", "tool_search", "tool_call"]);
                    }
                }
                assert_eq!(
                    surface
                        .exposed_names()
                        .iter()
                        .map(ToolName::as_str)
                        .collect::<Vec<_>>(),
                    expected,
                    "{label}"
                );

                // 1. The prompt names only callable tools, and lists the
                // deferred namespaces in one line only when there are any.
                let prompt = prompt(Composition::Direct, &surface);
                assert_prompt_names_only(&prompt, &callable, &label);
                assert!(prompt.starts_with(PLAK_BASE_INSTRUCTIONS), "{label}");
                match inventory(role, optional) {
                    Some(line) => {
                        assert_eq!(prompt.matches(line).count(), 1, "{label}: {prompt}");
                        assert!(whole_word(&prompt, "tool_search"), "{label}");
                    }
                    None => assert!(!prompt.contains("Deferred capabilities"), "{label}"),
                }

                // 2. Descriptions name only their own parameters.
                for (name, description, schema) in &tools {
                    assert_parameters_exist(name, description, schema, &universe);
                }

                // 3. A read-only role compiles no mutation but its process
                // tools and `tool_call`, whose catalog holds none.
                for name in surface.exposed_names() {
                    for definition in canonical(&surface, &registry, name) {
                        if role == CodingRole::ReadOnly
                            && definition.effect() == ToolEffect::Mutating
                        {
                            assert!(
                                PROCESS_TOOLS.contains(&name.as_str())
                                    || name.as_str() == "tool_call",
                                "{label}: {name} lowers to mutating {}",
                                definition.name()
                            );
                        }
                    }
                }
                let listed = catalog.search("").to_string();
                for mutating in ["external_agent_spawn", "mcp__linear__create_issue"] {
                    assert_eq!(
                        listed.contains(mutating),
                        role == CodingRole::Mutate && optional != Optional::None,
                        "{label}: {mutating}"
                    );
                    assert_eq!(
                        catalog.tool(mutating).is_some(),
                        role == CodingRole::Mutate && optional != Optional::None,
                        "{label}: tool_call reaches {mutating}"
                    );
                }

                // 5. The base and the Turn-0 Direct schemas stay inside the budget.
                assert!(tokens(PLAK_BASE_INSTRUCTIONS) <= BASE_PROMPT_TOKENS);
                let schemas = tools
                    .iter()
                    .map(|(name, description, schema)| {
                        name.len() + description.len() + schema.to_string().len()
                    })
                    .sum::<usize>();
                let total = tokens(&prompt) + schemas.div_ceil(4);
                let budget = match optional {
                    Optional::None => DIRECT_CORE_TOKENS,
                    Optional::Deferred | Optional::WebEager => {
                        DIRECT_DEFERRED_TOKENS
                            + match optional {
                                // The eager pack pays its own schemas.
                                Optional::WebEager => 200,
                                _ => 0,
                            }
                    }
                };
                assert!(total <= budget, "{label}: {total} tokens");
                let harness = harness_tokens(&prompt, &tools);
                assert!(harness < SINGLE_NODE_TOKENS, "{label}: {harness} tokens");
            }
        }
    }
    Ok(())
}

/// The type a cell receives for a tool whose result `contract` declares, as
/// the TypeScript and Python stubs must name it. Projected tools may raise
/// their result first; `raised` is then the object schema they raise to.
#[cfg(feature = "codemode")]
fn contract_types(contract: &ToolOutputContract, raised: Option<&Value>) -> (String, &'static str) {
    if raised.is_some() {
        return ("object".to_owned(), "dict");
    }
    match contract {
        ToolOutputContract::Utf8(_) => ("string".to_owned(), "str"),
        ToolOutputContract::Structured(_) => ("object".to_owned(), "dict"),
        _ => (
            "string | { image_url: string; detail: string | null }".to_owned(),
            "str | dict",
        ),
    }
}

#[cfg(feature = "codemode")]
#[test]
fn code_mode_matrix_holds_every_invariant() -> TestResult {
    use crate::codemode::presentation::CatalogReturns;
    use crate::codemode::{
        CodeMode, CodeModeCells, CodeModeTools, NestedTool, code_mode_pack, code_mode_registrations,
    };
    let universe = parameter_universe()?;
    for (protocol, custom) in PROVIDERS {
        for (mode, composition) in [
            (CodeMode::Js, Composition::CodeModeJs),
            (CodeMode::Py, Composition::CodeModePy),
        ] {
            for (role, optional) in ROLES
                .into_iter()
                .flat_map(|role| OPTIONAL.map(|optional| (role, optional)))
            {
                let label = format!("{protocol} {mode:?} {role:?} {optional:?}");
                let (nested, registry, deferred) = surface_with(role, protocol, optional, true)?;
                let mut tools = nested
                    .exposed_names()
                    .iter()
                    .map(|name| NestedTool::projected(nested.projection(), name, &registry))
                    .collect::<Result<Vec<_>, _>>()?;
                // The cells reach the deferred catalog as `tools.search` and
                // `tools.call`, appended after the surface.
                tools.extend(NestedTool::deferred(&deferred)?);
                let catalog = tools.iter().map(NestedTool::catalog).collect::<Vec<_>>();

                // 4. The top level is exactly exec and wait.
                let code_mode = CodeModeTools { mode, custom };
                let mut outer = ToolRegistryBuilder::default();
                for registration in code_mode_registrations(
                    code_mode,
                    &CodeModeCells::default(),
                    "matrix.code-mode",
                    b"matrix",
                )? {
                    outer.register(registration)?;
                }
                let top = compile_over(
                    &[code_mode_pack(code_mode, catalog.clone())],
                    outer.freeze(),
                    target(protocol)?,
                )?;
                let top_tools = presented(&top)?;
                assert_eq!(
                    top_tools
                        .iter()
                        .map(|(name, _, _)| name.as_str())
                        .collect::<Vec<_>>(),
                    ["exec", "wait"],
                    "{label}"
                );
                let view = top.projection().compile_request_view_v2()?;
                assert_eq!(
                    view.definitions()[0]
                        .presentation()
                        .custom_format()
                        .is_some(),
                    custom,
                    "{label}: exec's encoding is the provider wire switch"
                );
                let exec_description = &top_tools[0].1;
                let (search, call) = match mode {
                    CodeMode::Js => (
                        "tools.search(query?: string): Promise<{",
                        "tools.call(name: string, args?: Record<string, unknown>): Promise<unknown>",
                    ),
                    CodeMode::Py => (
                        "async def tools.search(query: str = \"\") -> {",
                        "async def tools.call(name: str, args: dict = {}) -> object",
                    ),
                };
                for declaration in [search, call] {
                    assert_eq!(
                        exec_description.contains(declaration),
                        !deferred.is_empty(),
                        "{label}: {declaration}"
                    );
                }
                let (_, wait_description, wait_schema) = &top_tools[1];
                assert_parameters_exist("wait", wait_description, wait_schema, &universe);

                // 1. The prompt names only exec, wait and the nested tools.
                let mut callable = catalog
                    .iter()
                    .map(|tool| tool.name.clone())
                    .collect::<BTreeSet<_>>();
                callable.extend(["exec".to_owned(), "wait".to_owned()]);
                let prompt = prompt(composition, &nested);
                assert_prompt_names_only(&prompt, &callable, &label);
                let harness = harness_tokens(&prompt, &top_tools);
                assert!(harness < SINGLE_NODE_TOKENS, "{label}: {harness} tokens");
                assert!(
                    references(&prompt, "exec") && references(&prompt, "wait"),
                    "{label}"
                );
                match inventory(role, optional) {
                    Some(line) => {
                        assert_eq!(prompt.matches(line).count(), 1, "{label}");
                        assert!(prompt.contains("`tools.search(query)`"), "{label}");
                    }
                    None => assert!(!prompt.contains("Deferred capabilities"), "{label}"),
                }

                for tool in &catalog {
                    if matches!(
                        tool.input,
                        crate::codemode::presentation::CatalogInput::Search
                            | crate::codemode::presentation::CatalogInput::Call
                    ) {
                        continue;
                    }
                    let name = ToolName::new(tool.name.clone())?;
                    let definitions = canonical(&nested, &registry, &name);

                    // 2. Each nested description names only its own parameters.
                    let schema = match &tool.input {
                        crate::codemode::presentation::CatalogInput::Structured(schema) => {
                            schema.clone()
                        }
                        crate::codemode::presentation::CatalogInput::Text
                        | crate::codemode::presentation::CatalogInput::Search
                        | crate::codemode::presentation::CatalogInput::Call => Value::Null,
                    };
                    assert_parameters_exist(&tool.name, &tool.description, &schema, &universe);

                    // 3. A read-only role's stubs name no file mutation.
                    if role == CodingRole::ReadOnly {
                        for definition in &definitions {
                            assert!(
                                definition.effect() != ToolEffect::Mutating
                                    || PROCESS_TOOLS.contains(&tool.name.as_str()),
                                "{label}: the stubs name mutating {}",
                                tool.name
                            );
                        }
                    }

                    // 4. Each stub's return type is its output contract's.
                    let [definition] = definitions.as_slice() else {
                        return Err(
                            format!("{label}: {} lowers to several tools", tool.name).into()
                        );
                    };
                    let entry = nested
                        .projection()
                        .by_exposed(&name)
                        .ok_or("not presented")?;
                    let raised = matches!(
                        entry.raising(),
                        plakous_tools::ToolProjectionRaisingV2::ProcessResult
                            | plakous_tools::ToolProjectionRaisingV2::Identity
                    )
                    .then(|| entry.output_schema().wire_document());
                    let (typescript, python) = contract_types(definition.output(), raised.as_ref());
                    match (&tool.returns, typescript.as_str()) {
                        (CatalogReturns::Json(Some(schema)), "object") => {
                            assert_eq!(schema.get("type"), Some(&Value::from("object")), "{label}");
                        }
                        (CatalogReturns::Text, "string") | (CatalogReturns::Content, _)
                            if typescript != "object" => {}
                        (returns, _) => {
                            return Err(format!(
                                "{label}: {} returns {returns:?}, its contract {typescript}",
                                tool.name
                            )
                            .into());
                        }
                    }
                    match mode {
                        CodeMode::Js => {
                            let declared = exec_description
                                .split(&format!("- {}: ", tool.name))
                                .nth(1)
                                .and_then(|rest| rest.split("\n- ").next())
                                .ok_or_else(|| format!("{label}: {} is not declared", tool.name))?;
                            let promise = declared
                                .rsplit_once(": Promise<")
                                .map(|(_, returns)| returns.trim_end().trim_end_matches('>'))
                                .ok_or_else(|| format!("{label}: {} has no return", tool.name))?;
                            if typescript == "object" {
                                assert!(
                                    promise.starts_with('{'),
                                    "{label}: {}: {promise}",
                                    tool.name
                                );
                            } else {
                                assert_eq!(promise, typescript, "{label}: {}", tool.name);
                            }
                        }
                        CodeMode::Py => {
                            let signature = exec_description
                                .lines()
                                .find(|line| {
                                    line.trim_start()
                                        .starts_with(&format!("async def {}(", tool.name))
                                })
                                .ok_or_else(|| format!("{label}: {} is not declared", tool.name))?;
                            let returns = signature
                                .rsplit_once(" -> ")
                                .map(|(_, returns)| returns.trim())
                                .ok_or_else(|| format!("{label}: {} has no return", tool.name))?;
                            if python == "dict" {
                                // A dict renders as its field literal.
                                assert!(
                                    returns.starts_with('{') || returns.starts_with("dict"),
                                    "{label}: {}: {returns}",
                                    tool.name
                                );
                            } else {
                                assert_eq!(returns, python, "{label}: {}", tool.name);
                            }
                        }
                    }
                }
                // `read` is the Wave 0 trap: a page is a plain string, an
                // image an object, never a JSON string to parse.
                let read = catalog
                    .iter()
                    .find(|tool| tool.name == "read")
                    .ok_or("read is not nested")?;
                assert_eq!(read.returns, CatalogReturns::Content, "{label}");
            }
        }
    }
    Ok(())
}
