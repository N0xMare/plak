//! The structural invariant matrix over every `(provider × mode × role)`
//! compilation: the prompt names only tools the node can call, every
//! description names only parameters its schema has, a read-only role
//! compiles no file mutation, Code Mode presents exactly `exec` and `wait`
//! with nested return types that match each tool's output contract, and
//! the base prompt and core schemas stay inside an explicit token budget.

use std::collections::BTreeSet;
use std::path::Path;

use plakous_model::{
    Digest, DigestDomain, EffectiveProviderConfigurationId, IntegrationClass, ToolEffect,
    ToolOutputContract,
};
use plakous_tools::{CompiledSurface, ToolRegistryBuilder, ToolRuntimeError};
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

fn tokens(text: &str) -> usize {
    text.len().div_ceil(4)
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
/// them whatever role a node compiles.
fn registry() -> Result<FrozenToolRegistry, ToolRuntimeError> {
    let mut builder = ToolRegistryBuilder::default();
    plakous_tools::register_packs(&standard_coding_packs_in_memory()?, &mut builder)?;
    Ok(builder.freeze())
}

/// The node's callable surface for `role`: the coding menus and the product
/// agreements, whose paragraphs the presented tools earn.
fn surface(
    role: CodingRole,
    protocol: &str,
) -> Result<(CompiledSurface, FrozenToolRegistry), Box<dyn std::error::Error>> {
    let registry = registry()?;
    let mut packs = standard_coding_menus(plakous_tools::JobConfig::default(), role);
    packs.push(Arc::new(ProductAgreementPack::new()));
    let surface = compile_over(&packs, registry.clone(), target(protocol)?)?;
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
    for name in PROCESS_TOOLS
        .into_iter()
        .chain(["read", "edit", "write", "exec", "wait"])
    {
        if references(prompt, name) {
            assert!(
                callable.contains(name),
                "{label}: the prompt names {name}, which the node cannot call"
            );
        }
    }
}

#[test]
fn direct_matrix_holds_every_invariant() -> TestResult {
    let universe = parameter_universe()?;
    for (protocol, _) in PROVIDERS {
        for role in ROLES {
            let label = format!("{protocol} direct {role:?}");
            let (surface, registry) = surface(role, protocol)?;
            let tools = presented(&surface)?;
            let callable = tools
                .iter()
                .map(|(name, _, _)| name.clone())
                .collect::<BTreeSet<_>>();
            let expected: &[&str] = match role {
                CodingRole::Mutate => &[
                    "bash",
                    "edit",
                    "process_stop",
                    "process_wait",
                    "read",
                    "write",
                ],
                CodingRole::ReadOnly => &["bash", "process_stop", "process_wait", "read"],
            };
            assert_eq!(
                surface
                    .exposed_names()
                    .iter()
                    .map(ToolName::as_str)
                    .collect::<Vec<_>>(),
                expected,
                "{label}"
            );

            // 1. The prompt names only callable tools.
            let prompt = prompt(Composition::Direct, &surface);
            assert_prompt_names_only(&prompt, &callable, &label);
            assert!(prompt.starts_with(PLAK_BASE_INSTRUCTIONS), "{label}");

            // 2. Descriptions name only their own parameters.
            for (name, description, schema) in &tools {
                assert_parameters_exist(name, description, schema, &universe);
            }

            // 3. A read-only role compiles no mutation but its process tools.
            for name in surface.exposed_names() {
                for definition in canonical(&surface, &registry, name) {
                    if role == CodingRole::ReadOnly && definition.effect() == ToolEffect::Mutating {
                        assert!(
                            PROCESS_TOOLS.contains(&name.as_str()),
                            "{label}: {name} lowers to mutating {}",
                            definition.name()
                        );
                    }
                }
            }

            // 5. The base and the core Direct schemas stay inside the budget.
            assert!(tokens(PLAK_BASE_INSTRUCTIONS) <= BASE_PROMPT_TOKENS);
            let schemas = tools
                .iter()
                .map(|(name, description, schema)| {
                    name.len() + description.len() + schema.to_string().len()
                })
                .sum::<usize>();
            let total = tokens(&prompt) + schemas.div_ceil(4);
            assert!(total <= DIRECT_CORE_TOKENS, "{label}: {total} tokens");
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
            for role in ROLES {
                let label = format!("{protocol} {mode:?} {role:?}");
                let (nested, registry) = surface(role, protocol)?;
                let tools = nested
                    .exposed_names()
                    .iter()
                    .map(|name| NestedTool::projected(nested.projection(), name, &registry))
                    .collect::<Result<Vec<_>, _>>()?;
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
                assert!(
                    references(&prompt, "exec") && references(&prompt, "wait"),
                    "{label}"
                );

                for tool in &catalog {
                    let name = ToolName::new(tool.name.clone())?;
                    let definitions = canonical(&nested, &registry, &name);

                    // 2. Each nested description names only its own parameters.
                    let schema = match &tool.input {
                        crate::codemode::presentation::CatalogInput::Structured(schema) => {
                            schema.clone()
                        }
                        crate::codemode::presentation::CatalogInput::Text => Value::Null,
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
