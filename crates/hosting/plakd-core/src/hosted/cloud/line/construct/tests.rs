use std::sync::Arc;
use std::time::Duration;

use plakous::model::{
    Digest, DigestDomain, EffectiveProviderConfigurationId, IntegrationClass, ReplayDisposition,
};
use plakous::prompts::identity::{
    PLAK_PRODUCT_ASSIGNMENT_AGREEMENTS, PLAK_PRODUCT_CHILD_WAIT_AGREEMENTS,
    PLAK_PRODUCT_CHILD_WAKE_AGREEMENTS, PLAK_PRODUCT_TOPOLOGY_AGREEMENTS,
    UNTRUSTED_TOOL_DATA_AGREEMENTS,
};
use plakous::subscriptions::{
    SubscriptionInferenceScope, SubscriptionRequestGate as _, SystemSubscriptionGateClock,
    TurnScopedSubscriptionRequestGate,
};
use plakous::tools::{McpServerName, PROCESS_TOOL_PROJECTION_REVISION, ToolRegistryBuilder};
use serde_json::json;

use super::*;
use crate::hosted::cloud::line::topology::{topology_port, topology_registrations};
use crate::hosted::line_settings::Followed;
use crate::hosted::tool_plan::OptionalTool;
use plakd_wire_types::CompositionSelection;
use plakous::subscriptions::NativeToolMode;

const DIRECT_ROW: Followed = Followed::Row(NativeToolMode::Direct);
use crate::orchestration::tree::tool_surface::ToolContract;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn settings(compaction_enabled: bool) -> Result<HostedSettings, serde_json::Error> {
    serde_json::from_value(json!({
        "revision": 1,
        "default_profile": {"root": "lead", "working_set": [], "root_composition": null},
        "profiles": {},
        "templates": {"lead": {
            "account": "codex", "model": "gpt-5.4", "effort": "high",
            "processing_tier": null, "composition": "direct", "protocol": "auto",
            "description": "", "max_tier": "mutate", "tools": [], "spawns": [],
            "runner": null, "may_adopt": false, "delegation": "explicit",
            "cost_tier": null, "max_turns": null, "compaction_trigger_percent": null,
            "requires_native_mint": false, "show_model": false
        }},
        "prompts": {"variant": "parity"},
        "tools": {
            "web_search_max_uses": 5, "web_search_allowed_domains": [],
            "web_search_blocked_domains": [], "x_search_allowed_handles": []
        },
        "principals": [],
        "subagents": true,
        "max_model_rounds": 40,
        "compaction_enabled": compaction_enabled,
        "compaction_trigger_percent": null
    }))
}

/// The bounds a native `plakd` session ran under, spelled out here rather
/// than read from the constants under test.
fn native(rounds: usize, compaction: bool) -> AgentConfig {
    AgentConfig::default()
        .with_max_model_rounds(rounds)
        .with_model_cleanup_timeout(Duration::from_secs(15))
        .with_model_operation_timeout(Duration::from_secs(300))
        .with_event_capacity(4_096)
        .with_event_byte_capacity(16 << 20)
        .with_scheduled_compaction_enabled(compaction)
}

#[test]
fn a_line_runs_under_the_native_bounds_and_the_home_compaction_switch() -> TestResult {
    for enabled in [true, false] {
        let config = agent_config(&settings(enabled)?, None);
        assert_eq!(config.scheduled_compaction_enabled(), enabled);
        assert_eq!(config, native(40, enabled));
    }
    // Subscription routes cap the observation budget at 32% of the input
    // ceiling, held between 32 KiB and 256 KiB.
    let settings = settings(true)?;
    for (ceiling, cap) in [(272_000, 87_040), (2_000_000, 256 * 1024), (0, 32 * 1024)] {
        assert_eq!(
            agent_config(&settings, Some(ceiling)),
            native(40, true).with_observation_budget_cap_bytes(Some(cap)),
            "{ceiling}"
        );
    }
    Ok(())
}

#[test]
fn each_turn_claims_its_own_inference_allowance() -> TestResult {
    let gate = Arc::new(TurnScopedSubscriptionRequestGate::new(
        subscription_request_limits()?,
        Arc::new(SystemSubscriptionGateClock::default()),
    ));
    // The round cap at its 1024 ceiling, the tool-free wrap-up round and 64
    // replays.
    let allowance = 1_024 + 1 + 64;
    let first = gate.claim_scope(SubscriptionInferenceScope::turn([1; 16])?)?;
    let permits = (0..allowance)
        .map(|_| gate.acquire_inference(1_000))
        .collect::<Result<Vec<_>, _>>()?;
    assert!(gate.acquire_inference(1_000).is_err(), "the turn is spent");
    drop(permits);
    drop(first);
    // A later turn of the same long-lived object starts with a fresh
    // allowance instead of the spent one.
    let _second = gate.claim_scope(SubscriptionInferenceScope::turn([2; 16])?)?;
    let permits = (0..allowance)
        .map(|_| gate.acquire_inference(1_000))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(permits.len(), allowance);
    Ok(())
}

#[test]
fn each_openrouter_wire_keeps_its_retention_contract_and_replay() {
    let chat = openrouter_wire(ResolvedProtocol::Chat, false);
    assert_eq!(
        (chat.profile, chat.revision, chat.replay),
        (
            "openrouter.chat.dynamic-v1",
            "openrouter-chat-gateway-retention-v1",
            ReplayDisposition::Disabled
        )
    );
    assert_eq!(
        openrouter_wire(ResolvedProtocol::Chat, true).replay,
        ReplayDisposition::DropUnreplayableReasoning
    );
    let messages = openrouter_wire(ResolvedProtocol::Messages, true);
    assert_eq!(
        (messages.profile, messages.revision, messages.replay),
        (
            "openrouter.messages.dynamic-custom-v1",
            "openrouter-messages-integration-v1",
            ReplayDisposition::Disabled
        )
    );
    let responses = openrouter_wire(ResolvedProtocol::Responses, false);
    assert_eq!(
        (responses.profile, responses.revision, responses.replay),
        (
            "openrouter.responses.dynamic-custom-v1",
            "openrouter-responses-integration-v1",
            ReplayDisposition::DropUnreplayableReasoning
        )
    );
}

#[test]
fn an_openrouter_effort_must_be_one_the_model_attests() {
    use plakous::model::ReasoningEffort::{High, Low, None as NoReasoning, TokenBudget, XHigh};
    let enumerated = ["low".to_owned(), "xhigh".to_owned()];
    // No effort needs no attestation.
    assert_eq!(openrouter_effort(None, None, false), Ok(()));
    assert_eq!(
        openrouter_effort(Some(XHigh), Some(&enumerated), false),
        Ok(())
    );
    assert!(
        openrouter_effort(Some(High), Some(&enumerated), true)
            .is_err_and(|error| error.contains("\"high\"") && error.contains("low, xhigh")),
        "an enumeration wins over the budget mapping"
    );
    // A budget-only model takes the three mapped efforts and nothing else.
    assert_eq!(openrouter_effort(Some(High), None, true), Ok(()));
    assert!(openrouter_effort(Some(XHigh), None, true).is_err());
    assert!(openrouter_effort(Some(Low), None, false).is_err());
    for effort in [NoReasoning, TokenBudget(std::num::NonZeroU32::MIN)] {
        assert!(openrouter_effort(Some(effort), Some(&enumerated), true).is_err());
    }
}

fn target() -> Result<ProviderModelProjectionIdentityV2, Box<dyn std::error::Error>> {
    let digest = Digest::sha256(
        DigestDomain::EffectiveProviderConfiguration,
        5,
        &[b"plakd-core-line-construct"],
    )?;
    let effective: EffectiveProviderConfigurationId =
        serde_json::from_value(serde_json::to_value(digest)?)?;
    Ok(ProviderModelProjectionIdentityV2::new(
        IntegrationClass::Standard,
        "test.responses",
        "test.oauth",
        "test.line-construct.v1",
        "test-family",
        "test-model",
        "test-model",
        effective,
        PROCESS_TOOL_PROJECTION_REVISION,
    )?)
}

/// A registry of the named tree tools, plus one tool an MCP server runs.
fn registry(tools: &[&str], mcp: bool) -> Result<FrozenToolRegistry, Box<dyn std::error::Error>> {
    let contract = |name: &str| ToolContract {
        name: name.to_owned(),
        description: format!("The {name} tool."),
        schema: json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": false
        }),
    };
    let (port, _requests) = topology_port();
    let mut builder = ToolRegistryBuilder::default();
    for registration in topology_registrations(
        &tools.iter().map(|name| contract(name)).collect::<Vec<_>>(),
        &port,
    )? {
        builder.register(registration)?;
    }
    if mcp {
        for registration in topology_registrations(&[contract("docs_search")], &port)? {
            builder.register(
                registration.with_owner(ToolOwnerClass::Mcp(McpServerName::new("docs")?)),
            )?;
        }
    }
    Ok(builder.freeze())
}

/// An empty deferred catalog, which adds nothing.
fn empty_deferred() -> DeferredCatalog {
    DeferredCatalog::new(Vec::new(), Arc::new(plakous::tools::AlwaysAllowPolicy))
        .expect("an empty catalog")
}

/// The first-turn instructions of a hosted Codex line on `account` over
/// `registry`.
fn instructions_on(
    account: &str,
    registry: &FrozenToolRegistry,
    host_wakes: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    let settings = settings(true)?;
    let line = resolve_line(
        &settings,
        &settings.templates["lead"],
        account.parse()?,
        "build",
        None,
        false,
        DIRECT_ROW,
    )?;
    let surface = prompt_surface(
        registry,
        target()?,
        host_wakes,
        None,
        &empty_deferred(),
        false,
    )?;
    let profile = line.prompt_profile(
        true,
        &surface,
        PromptWorkspace::new(Path::new("/w"), Path::new("/w"), "linux"),
    )?;
    Ok(profile.base_instructions().to_owned())
}

/// An Anthropic API line keeps the stable-prefix cache a Claude
/// subscription line keeps; another API line caches nothing.
#[test]
fn an_anthropic_api_line_prefers_the_stable_prefix_cache() -> TestResult {
    use plakous::agent::CachePreferenceStrategy;

    let registry = registry(&["spawn_agent", "wait_agents"], false)?;
    for (kind, model, cache) in [
        (
            "anthropic",
            plakous::anthropic::CLAUDE_SONNET_5_MODEL_ID,
            CachePreferenceStrategy::PreferStablePrefix,
        ),
        ("openai", "gpt-5.5", CachePreferenceStrategy::Disabled),
    ] {
        let mut settings = settings(true)?;
        let lead = settings.templates.get_mut("lead").ok_or("lead")?;
        kind.clone_into(&mut lead.account);
        model.clone_into(&mut lead.model);
        let line = resolve_line(
            &settings,
            &settings.templates["lead"],
            kind.parse()?,
            "build",
            None,
            false,
            DIRECT_ROW,
        )?;
        let surface = prompt_surface(&registry, target()?, false, None, &empty_deferred(), false)?;
        let profile = line.prompt_profile(
            true,
            &surface,
            PromptWorkspace::new(Path::new("/w"), Path::new("/w"), "linux"),
        )?;
        assert_eq!(profile.cache_strategy(), cache, "{kind}");
    }
    Ok(())
}

/// A spawned child's instructions: the tree host does not wake it.
fn instructions(registry: &FrozenToolRegistry) -> Result<String, Box<dyn std::error::Error>> {
    instructions_on("codex/work", registry, false)
}

/// A named account runs its kind's prompt byte for byte.
#[test]
fn a_named_account_renders_its_kinds_prompt() -> TestResult {
    let registry = registry(&["spawn_agent", "wait_agents"], false)?;
    assert_eq!(
        instructions_on("codex", &registry, true)?,
        instructions_on("codex/work", &registry, true)?
    );
    Ok(())
}

#[test]
fn the_line_prompt_carries_the_agreements_its_tools_earn() -> TestResult {
    let hub = instructions(&registry(
        &["spawn_agent", "wait_agents", "submit_result", "list_agents"],
        true,
    )?)?;
    for paragraph in [
        PLAK_PRODUCT_TOPOLOGY_AGREEMENTS,
        PLAK_PRODUCT_CHILD_WAIT_AGREEMENTS,
        PLAK_PRODUCT_ASSIGNMENT_AGREEMENTS,
        UNTRUSTED_TOOL_DATA_AGREEMENTS,
    ] {
        assert_eq!(hub.matches(paragraph).count(), 1, "{paragraph}");
    }
    // The tree host does not wake a child, so no wake wording; no process
    // tool is presented, so no process paragraph.
    assert!(!hub.contains("end your turn while children run"));
    assert!(!hub.contains("sleep-poll"));

    // An external agent tool earns the untrusted-data paragraph without MCP.
    let external = instructions(&registry(&["submit_result", "external_agent_read"], false)?)?;
    assert_eq!(
        external.matches(UNTRUSTED_TOOL_DATA_AGREEMENTS).count(),
        1,
        "{external}"
    );

    let leaf = instructions(&registry(&["submit_result", "list_agents"], false)?)?;
    assert!(leaf.contains(PLAK_PRODUCT_ASSIGNMENT_AGREEMENTS));
    for paragraph in [
        PLAK_PRODUCT_TOPOLOGY_AGREEMENTS,
        PLAK_PRODUCT_CHILD_WAIT_AGREEMENTS,
        UNTRUSTED_TOOL_DATA_AGREEMENTS,
    ] {
        assert!(!leaf.contains(paragraph), "{paragraph}");
    }
    Ok(())
}

/// The tree host wakes an idle root on its children's results and
/// questions, so a root that spawns is told it may end its turn.
#[test]
fn only_a_root_line_is_told_the_host_wakes_it() -> TestResult {
    let registry = registry(&["spawn_agent", "wait_agents", "list_agents"], false)?;
    let root = instructions_on("codex/work", &registry, true)?;
    assert_eq!(root.matches(PLAK_PRODUCT_CHILD_WAKE_AGREEMENTS).count(), 1);
    let child = instructions_on("codex/work", &registry, false)?;
    assert!(!child.contains("end your turn while children run"));
    assert!(child.contains(PLAK_PRODUCT_CHILD_WAIT_AGREEMENTS));
    Ok(())
}

/// The home's settings with one `lead` template on `account` listing
/// `tools`, and a compatible Chat endpoint for the `openai-compat` route.
fn tool_settings(
    account: &str,
    model: &str,
    tools: &[&str],
) -> Result<HostedSettings, serde_json::Error> {
    let mut value = serde_json::to_value(settings(true)?)?;
    let template = &mut value["templates"]["lead"];
    template["account"] = json!(account);
    template["model"] = json!(model);
    template["effort"] = json!(null);
    template["tools"] = json!(tools);
    value["openai_compat"] = json!({
        "base_url": "http://192.168.50.3:8080/v1", "context_window": 32768
    });
    serde_json::from_value(value)
}

/// A fenced tier's line compiles its coding surface without `edit` and
/// `write`, so neither its Direct catalog nor its cells offer them; the
/// process tools stay. A `mutate` line presents all six.
#[test]
fn a_read_only_line_compiles_no_file_mutation() -> TestResult {
    let mut builder = ToolRegistryBuilder::default();
    register_coding(FilesToolPack::default(), &mut builder)?;
    let registry = builder.freeze();
    let names = |role| -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let surface = prompt_surface(
            &registry,
            target()?,
            false,
            Some(Coding {
                role,
                sources: &[],
                job_config: JobConfig::default(),
            }),
            &empty_deferred(),
            false,
        )?;
        Ok(surface
            .exposed_names()
            .iter()
            .map(|name| name.as_str().to_owned())
            .collect())
    };
    assert_eq!(
        names(CodingRole::Mutate)?,
        [
            "bash",
            "edit",
            "process_stop",
            "process_wait",
            "read",
            "write"
        ]
    );
    assert_eq!(
        names(CodingRole::ReadOnly)?,
        ["bash", "process_stop", "process_wait", "read"]
    );
    Ok(())
}

#[test]
fn each_route_resolves_exactly_its_native_optional_tools() -> TestResult {
    // web_search, web_fetch, x_search, fetch_url, image_gen
    let matrix = [
        (
            "claude",
            "claude-sonnet-5",
            [true, true, false, true, false],
        ),
        (
            "anthropic",
            "claude-sonnet-4-6",
            [true, true, false, true, false],
        ),
        ("codex", "gpt-5.4", [true, false, false, true, true]),
        ("openai", "gpt-5.4", [true, false, false, true, true]),
        ("grok", "grok-code", [true, false, true, true, true]),
        ("xai-api", "grok-4", [true, false, true, true, true]),
        (
            "openrouter",
            "openai/gpt-5.4",
            [true, false, false, true, false],
        ),
        (
            "openai-compat",
            "qwen3-coder",
            [false, false, false, true, false],
        ),
    ];
    for (account, model, served) in matrix {
        for (tool, served) in OptionalTool::ALL.into_iter().zip(served) {
            let settings = tool_settings(account, model, &[tool.name()])?;
            let binding = LineBinding {
                composition: None,
                account: account.to_owned(),
                model: model.to_owned(),
                settings_revision: 1,
                template: Some("lead".into()),
                runner: Some("mac".into()),
                spawned_child: false,
                effort: None,
                tier: plakd_wire_types::topology::Tier::Mutate,
                tools: Vec::new(),
                label: String::new(),
            };
            match resolve(&settings, &binding, account.parse()?, DIRECT_ROW) {
                Ok(line) => {
                    assert!(served, "{account} resolved {}", tool.name());
                    assert_eq!(line.optional_tools, [tool], "{account}");
                }
                Err(error) => {
                    assert!(!served, "{account} refused {}: {error}", tool.name());
                    assert_eq!(
                        error,
                        HostedSettingsError::Unsupported {
                            feature: tool.name().into()
                        },
                        "{account}"
                    );
                }
            }
        }
    }
    // Every tool a route serves resolves together, in the native plan order.
    let settings = tool_settings(
        "grok",
        "grok-code",
        &["image_gen", "fetch_url", "x_search", "web_search"],
    )?;
    let binding = LineBinding {
        composition: None,
        account: "grok".to_owned(),
        model: "grok-code".to_owned(),
        settings_revision: 1,
        template: Some("lead".into()),
        runner: Some("mac".into()),
        spawned_child: false,
        effort: None,
        tier: plakd_wire_types::topology::Tier::Mutate,
        tools: Vec::new(),
        label: String::new(),
    };
    assert_eq!(
        resolve(&settings, &binding, "grok".parse()?, DIRECT_ROW)?.optional_tools,
        [
            OptionalTool::WebSearch,
            OptionalTool::XSearch,
            OptionalTool::FetchUrl,
            OptionalTool::ImageGen
        ]
    );
    Ok(())
}

/// A line that follows a Code Mode row compiles as `code-mode-js` and its
/// prompt carries the JavaScript cell lines; a Direct line does not. The
/// nested tools are declared in `exec`'s description, not in the prompt. Every route and family gets
/// the same text.
#[test]
fn a_line_prompt_follows_its_composition() -> TestResult {
    let registry = registry(&["list_agents"], true)?;
    let surface = prompt_surface(&registry, target()?, true, None, &empty_deferred(), false)?;
    for (account, model) in [
        ("codex", "gpt-6.3-astra"),
        ("codex", "gpt-6-luna"),
        ("openai", "gpt-6.2-sol"),
        ("openai", "gpt-5.6-terra"),
    ] {
        let mut settings = settings(true)?;
        let lead = settings.templates.get_mut("lead").ok_or("lead")?;
        lead.account = account.to_owned();
        lead.model = model.to_owned();
        lead.composition = plakd_wire_types::CompositionSelection::FollowCatalog;
        let template = settings.templates["lead"].clone();
        for (followed, expected) in [
            (
                Followed::Row(NativeToolMode::CodeModeOnly),
                CompositionSelection::CodeModeJs,
            ),
            (
                Followed::Pinned(CompositionSelection::Direct),
                CompositionSelection::Direct,
            ),
        ] {
            let line = resolve_line(
                &settings,
                &template,
                account.parse()?,
                "build",
                None,
                false,
                followed,
            )?;
            assert_eq!(line.composition, expected, "{account} {model}");
            let instructions = line
                .prompt_profile(
                    true,
                    &surface,
                    PromptWorkspace::new(Path::new("/w"), Path::new("/w"), "linux"),
                )?
                .base_instructions()
                .to_owned();
            let code_mode = instructions.contains("Your only tools are exec and wait.");
            assert_eq!(
                code_mode,
                expected == CompositionSelection::CodeModeJs,
                "{account} {model}: {instructions}"
            );
        }
    }
    Ok(())
}

/// A line with deferred tools names their namespaces once in its prompt and,
/// in Direct, presents `tool_search` and `tool_call`; a Code Mode line's
/// prompt names `tools.search` and `tools.call` instead, and a line without
/// deferred tools says nothing of them.
#[test]
fn a_lines_deferred_catalog_earns_its_inventory_line() -> TestResult {
    let (port, _requests) = topology_port();
    let docs = ToolContract {
        name: "docs_search".into(),
        description: "Searches the docs.".into(),
        schema: json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object", "properties": {}, "required": [], "additionalProperties": false
        }),
    };
    let deferred = topology_registrations(std::slice::from_ref(&docs), &port)?
        .into_iter()
        .map(|registration| plakous::tools::DeferredTool::new("mcp:docs", registration))
        .collect();
    let catalog = Arc::new(DeferredCatalog::new(
        deferred,
        Arc::new(plakous::tools::AlwaysAllowPolicy),
    )?);
    let mut builder = ToolRegistryBuilder::default();
    for registration in topology_registrations(&[], &port)?
        .into_iter()
        .chain(catalog.registrations()?)
    {
        builder.register(registration)?;
    }
    let registry = builder.freeze();
    let settings = settings(true)?;
    let line = resolve_line(
        &settings,
        &settings.templates["lead"],
        "codex/work".parse()?,
        "build",
        None,
        false,
        DIRECT_ROW,
    )?;
    let instructions = |deferred: &DeferredCatalog,
                        code_mode: bool|
     -> Result<(String, Vec<String>), Box<dyn std::error::Error>> {
        let surface = prompt_surface(&registry, target()?, false, None, deferred, code_mode)?;
        let profile = line.prompt_profile(
            true,
            &surface,
            PromptWorkspace::new(Path::new("/w"), Path::new("/w"), "linux"),
        )?;
        let names = surface
            .exposed_names()
            .iter()
            .map(|name| name.as_str().to_owned())
            .collect();
        Ok((profile.base_instructions().to_owned(), names))
    };
    let line_text = "Deferred capabilities (inspect before calling): mcp:docs (1).";
    let (direct, names) = instructions(&catalog, false)?;
    assert_eq!(direct.matches(line_text).count(), 1, "{direct}");
    assert!(direct.contains("tool_search returns matching tools"));
    assert!(names.contains(&"tool_search".to_owned()) && names.contains(&"tool_call".to_owned()));
    assert!(!names.contains(&"docs_search".to_owned()));
    let (cells, _) = instructions(&catalog, true)?;
    assert!(cells.contains(line_text) && cells.contains("`tools.search(query)`"));
    let empty = empty_deferred();
    let (none, _) = instructions(&empty, false)?;
    assert!(!none.contains("Deferred capabilities"));
    // A deferred MCP tool still earns the untrusted-data warning paragraph.
    let mcp_deferred = topology_registrations(&[docs], &port)?
        .into_iter()
        .map(|registration| {
            Ok::<_, Box<dyn std::error::Error>>(plakous::tools::DeferredTool::new(
                "mcp:docs",
                registration.with_owner(ToolOwnerClass::Mcp(McpServerName::new("docs")?)),
            ))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mcp_catalog =
        DeferredCatalog::new(mcp_deferred, Arc::new(plakous::tools::AlwaysAllowPolicy))?;
    let (with_mcp, _) = instructions(&mcp_catalog, false)?;
    assert!(
        with_mcp.contains(UNTRUSTED_TOOL_DATA_AGREEMENTS),
        "deferred MCP must earn untrusted-tool-data warning: {with_mcp}"
    );
    Ok(())
}

/// Answers no retrieval: the fullest-surface budget reads only the web
/// wrappers' definitions.
struct NoRetrieval;

impl plakous::tools::web::RetrievalPort for NoRetrieval {
    fn kinds(&self) -> &[plakous::tools::web::RetrievalKind] {
        &[
            plakous::tools::web::RetrievalKind::WebSearch,
            plakous::tools::web::RetrievalKind::PageFetch,
        ]
    }

    fn retrieve(
        &self,
        _request: plakous::tools::web::RetrievalRequest,
        _control: plakous::tools::OperationContext,
    ) -> plakous::tools::web::RetrievalFuture {
        Box::pin(std::future::ready(Err(
            plakous::tools::web::RetrievalError::new(
                plakous::tools::web::RetrievalErrorKind::Unavailable,
                "unused",
            ),
        )))
    }
}

/// The fullest surface stays at or under 8,000 approximate tokens (spec 02
/// §6.7): a Claude OAuth Code Mode JS line on its runner with the web tools
/// eager and an MCP tool, as a nested parent granted all seven topology
/// tools and as the root the host wakes, between them earning every
/// agreement paragraph. Its harness environment is the costume, the
/// instructions and the compact `tools[]` JSON, at UTF-8 bytes over four.
#[test]
fn the_fullest_surface_stays_inside_its_budget() -> TestResult {
    use crate::orchestration::epoch::{OrchestrationSnapshot, RosterInput};
    use crate::orchestration::protocol::TopologyError;
    use crate::orchestration::tree::hosted::HostedRunners;
    use crate::orchestration::tree::{NodePlacement, ProductAgentTree};
    use plakd_wire_types::topology::{SpawnAgentRequest, Tier};
    use plakous::codemode::{
        CodeMode, CodeModeCells, CodeModeTools, NestedTool, code_mode_pack, code_mode_registrations,
    };
    use plakous::tools::web::{FetchUrlLimits, FetchUrlPack, WebTool, WebToolPack};

    const FULLEST_SURFACE_TOKENS: usize = 8_000;
    let topology_error = |error: TopologyError| format!("{error:?}");
    // The Claude OAuth system blocks before the instructions: the billing
    // header at its longest for a spawned child, then the identity line.
    let costume = concat!(
        "x-anthropic-billing-header: cc_version=2.1.341.f6f; cc_entrypoint=cli; cch=00000; ",
        "cc_is_subagent=true; cc_prev_req=req_011CXabcdefghijklmnopqrstuvwxyz0123; ",
        "cc_prompt_id=00000000-0000-0000-0000-000000000000;",
        "You are Claude Code, Anthropic's official CLI for Claude.",
    );

    // A roster as deep as a tree goes, whose `orchestrate` cards three
    // leaves and may mutate.
    let mut input = RosterInput::test_working_set("model");
    input.bounds.max_depth = u16::from(plakd_wire_types::topology::MAX_TREE_DEPTH);
    for (name, binding) in &mut input.templates {
        binding.description = format!(
            "Use {name} for a focused part of the task; it reports what it found, \
             changed and could not finish."
        );
        if name.as_str() == "orchestrate" {
            binding.max_tier = Tier::Mutate;
        }
    }
    let mut tree = ProductAgentTree::bootstrap_root_at(
        "tree".to_owned(),
        "root".to_owned(),
        "root".to_owned(),
        std::path::PathBuf::from("/work"),
        "model".to_owned(),
        NodePlacement {
            runner_id: None,
            workspace: None,
        },
    )
    .map_err(topology_error)?;
    tree.append_epoch(OrchestrationSnapshot::freeze(input))
        .map_err(topology_error)?;
    let request: SpawnAgentRequest = serde_json::from_value(json!({
        "template": "orchestrate",
        "description": "Coordinate the review",
        "prompt": "Coordinate the review.",
        "tier": "mutate",
        "output_schema": r#"{"type":"object","properties":{"summary":{"type":"string"}},"required":["summary"]}"#,
    }))?;
    let (spawned, _) = tree
        .hosted_spawn(
            "root",
            &request,
            HostedRunners {
                session: None,
                paired: None,
            },
            0,
            0,
        )
        .map_err(topology_error)?;
    let parent = spawned.agent_id;

    let mut settings = tool_settings(
        "claude",
        "claude-sonnet-5",
        &["web_search", "web_fetch", "fetch_url"],
    )?;
    settings
        .templates
        .get_mut("lead")
        .ok_or("lead")?
        .composition = plakd_wire_types::CompositionSelection::CodeModeJs;
    let line = resolve_line(
        &settings,
        &settings.templates["lead"],
        "claude".parse()?,
        "build",
        None,
        false,
        Followed::Pinned(CompositionSelection::CodeModeJs),
    )?;
    assert_eq!(line.composition, CompositionSelection::CodeModeJs);
    let (port, _requests) = topology_port();
    for (agent, host_wakes, tools, earned) in [
        (
            parent.as_str(),
            false,
            7,
            PLAK_PRODUCT_ASSIGNMENT_AGREEMENTS,
        ),
        ("root", true, 6, PLAK_PRODUCT_CHILD_WAKE_AGREEMENTS),
    ] {
        let contracts = tree.line_tool_contracts(agent).map_err(topology_error)?;
        assert_eq!(contracts.len(), tools, "{agent}");
        // The registry a Code Mode line's cells nest.
        let mut builder = ToolRegistryBuilder::default();
        register_coding(FilesToolPack::default(), &mut builder)?;
        let topology = topology_registrations(&contracts, &port)?;
        for registration in &topology {
            builder.register(registration.clone())?;
        }
        let web = WebToolPack::new(
            [WebTool::WebSearch, WebTool::WebFetch],
            Arc::new(NoRetrieval),
        )?;
        let fetch = FetchUrlPack::new(FetchUrlLimits::default(), "plak/test")?;
        for registration in web
            .registrations()?
            .into_iter()
            .chain(fetch.registrations()?)
        {
            builder.register(registration)?;
        }
        let docs = ToolContract {
            name: "docs_search".into(),
            description: "Searches the docs.".into(),
            schema: json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"],
                "additionalProperties": false
            }),
        };
        for registration in topology_registrations(&[docs], &port)? {
            builder.register(
                registration.with_owner(ToolOwnerClass::Mcp(McpServerName::new("docs")?)),
            )?;
        }
        let cells = builder.freeze();
        let surface = prompt_surface(
            &cells,
            target()?,
            host_wakes,
            Some(Coding {
                role: CodingRole::Mutate,
                sources: &[],
                job_config: JobConfig::default(),
            }),
            &empty_deferred(),
            true,
        )?;
        let instructions = line
            .prompt_profile(
                true,
                &surface,
                PromptWorkspace::new(Path::new("/work"), Path::new("/work"), "linux"),
            )?
            .base_instructions()
            .to_owned();
        for paragraph in [
            PLAK_PRODUCT_TOPOLOGY_AGREEMENTS,
            UNTRUSTED_TOOL_DATA_AGREEMENTS,
            earned,
        ] {
            assert!(instructions.contains(paragraph), "{agent}");
        }
        // The cells' catalog, as the line binds it: topology tools by their
        // own names, every other tool as the surface projects it.
        let catalog = surface
            .exposed_names()
            .iter()
            .map(|name| {
                Ok(match topology.iter().find(|tool| tool.name() == name) {
                    Some(tool) => super::super::codemode::topology_tool(tool.definition(), &port),
                    None => NestedTool::projected(surface.projection(), name, surface.registry())?,
                })
            })
            .collect::<Result<Vec<_>, ToolRuntimeError>>()?
            .iter()
            .map(NestedTool::catalog)
            .collect();
        let mode = CodeModeTools {
            mode: CodeMode::Js,
            custom: false,
        };
        let mut outer = ToolRegistryBuilder::default();
        for registration in
            code_mode_registrations(mode, &CodeModeCells::default(), "plak.test.cells", b"cells")?
        {
            outer.register(registration)?;
        }
        let presented = compile_over(&[code_mode_pack(mode, catalog)], outer.freeze(), target()?)?;
        let tools = presented
            .projection()
            .compile_request_view_v2()?
            .definitions()
            .iter()
            .map(|definition| {
                json!({
                    "name": definition.exposed_name().as_str(),
                    "description": definition.description(),
                    "input_schema": definition
                        .input_schema()
                        .map(plakous::model::PortableToolSchemaV2::wire_document),
                })
            })
            .collect::<Vec<_>>();
        let bytes = costume.len() + instructions.len() + Value::from(tools).to_string().len();
        let total = bytes.div_ceil(4);
        assert!(total <= FULLEST_SURFACE_TOKENS, "{agent}: {total} tokens");
    }
    Ok(())
}
