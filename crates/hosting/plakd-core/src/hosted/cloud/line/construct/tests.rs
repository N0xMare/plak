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
use plakous::tools::{McpServerName, ToolRegistryBuilder};
use serde_json::json;

use super::*;
use crate::hosted::binding::CompositionSelection;
use crate::hosted::cloud::line::topology::{topology_port, topology_registrations};
use crate::hosted::line_settings::Followed;
use crate::hosted::tool_plan::OptionalTool;
use plakous::subscriptions::NativeToolMode;

const DIRECT_ROW: CatalogFollow = CatalogFollow {
    followed: Followed::Row(NativeToolMode::Direct),
    cells_cannot_serve: false,
};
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
    let surface = prompt_surface(registry, target()?, host_wakes, None)?;
    let profile = line.prompt_profile(
        true,
        &surface,
        PromptWorkspace::new(Path::new("/w"), Path::new("/w"), "linux"),
    )?;
    Ok(profile.base_instructions().to_owned())
}

/// A spawned child's instructions: the tree host does not wake it.
fn instructions(registry: &FrozenToolRegistry) -> Result<String, Box<dyn std::error::Error>> {
    instructions_on("codex/work", registry, false)
}

/// A named account runs its kind's prompt byte for byte.
#[test]
fn a_named_account_renders_its_kinds_prompt() -> TestResult {
    let registry = registry(&["spawn_agent", "wait_agent"], false)?;
    assert_eq!(
        instructions_on("codex", &registry, true)?,
        instructions_on("codex/work", &registry, true)?
    );
    Ok(())
}

#[test]
fn the_line_prompt_carries_the_agreements_its_tools_earn() -> TestResult {
    let hub = instructions(&registry(
        &["spawn_agent", "wait_agent", "submit_result", "list_agents"],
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
    let registry = registry(&["spawn_agent", "wait_agent", "list_agents"], false)?;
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

/// The xAI routes and `OpenRouter`'s Responses wire refuse a request that
/// carries a freeform tool its projection does not cover, so a line on one
/// registers none. Every other line keeps the full pack registry its
/// sessions froze.
#[test]
fn a_route_that_refuses_freeform_tools_registers_none_it_does_not_present() -> TestResult {
    use ResolvedProtocol::{Chat, Messages, Responses};

    use crate::hosted::account::Vertical;
    use crate::hosted::cloud::line::policy::{presentation_for, registers_patch_envelope};
    let uncovered = |vertical, protocol| -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let presentation = presentation_for(vertical);
        let mut builder = ToolRegistryBuilder::default();
        register_coding(
            registers_patch_envelope(vertical, protocol),
            plakous::tools::FilesToolPack::default(),
            &mut builder,
        )?;
        let registry = builder.freeze();
        let surface = prompt_surface(
            &registry,
            target()?,
            false,
            Some(Coding {
                presentation,
                sources: &[],
                job_config: JobConfig::default(),
            }),
        )?;
        let view = surface.projection().compile_request_view_v2()?;
        Ok(registry
            .definitions()
            .iter()
            .filter(|definition| {
                matches!(
                    definition.input(),
                    plakous::model::ToolInputContract::Utf8(_)
                )
            })
            .map(plakous::model::ToolDefinition::name)
            .filter(|name| {
                !view
                    .definitions()
                    .iter()
                    .any(|entry| entry.covers_canonical_name(name))
            })
            .map(|name| name.as_str().to_owned())
            .collect())
    };
    let none: Vec<String> = Vec::new();
    let frozen = vec!["patch_envelope".to_owned()];
    for (vertical, protocol, expected) in [
        (Vertical::Grok, Responses, &none),
        (Vertical::XaiApi, Responses, &none),
        (Vertical::OpenRouter, Responses, &none),
        (Vertical::Codex, Responses, &none),
        (Vertical::OpenAi, Responses, &none),
        (Vertical::OpenRouter, Chat, &frozen),
        (Vertical::OpenRouter, Messages, &frozen),
        (Vertical::OpenAiCompat, Chat, &frozen),
        (Vertical::Claude, Messages, &frozen),
        (Vertical::Anthropic, Messages, &frozen),
    ] {
        assert_eq!(
            &uncovered(vertical, protocol)?,
            expected,
            "{vertical:?} {protocol:?}"
        );
    }
    Ok(())
}

/// What a hosted line on each route resolves for each optional tool, as the
/// native host served it, written out here rather than read from the tables
/// under test. A tool the route does not serve refuses the line by name.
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
                account: account.to_owned(),
                model: model.to_owned(),
                settings_revision: 1,
                template: Some("lead".into()),
                runner: Some("mac".into()),
                spawned_child: false,
                effort: None,
                tier: plakd_wire_types::topology::Tier::Mutate,
                tools: Vec::new(),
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
        account: "grok".to_owned(),
        model: "grok-code".to_owned(),
        settings_revision: 1,
        template: Some("lead".into()),
        runner: Some("mac".into()),
        spawned_child: false,
        effort: None,
        tier: plakd_wire_types::topology::Tier::Mutate,
        tools: Vec::new(),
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

/// A Codex Code Mode line's prompt is its family's Code Mode base, naming
/// the nested tools its cells call; a Direct line's is the Direct base. The
/// GPT-6 and GPT-6.3 families each have their own, on the subscription and
/// the API route alike.
#[test]
fn a_line_prompt_follows_its_composition() -> TestResult {
    let registry = registry(&["list_agents"], true)?;
    let surface = prompt_surface(&registry, target()?, true, None)?;
    for (account, model, code_mode) in [
        (
            "codex",
            "gpt-6.2-sol",
            "The provider-visible tools are exec and wait.",
        ),
        (
            "openai",
            "gpt-6.2-sol",
            "The provider-visible tools are exec and wait.",
        ),
        (
            "codex",
            "gpt-6.3-astra",
            "The complete provider-visible tool set is exec and wait.",
        ),
        (
            "openai",
            "gpt-6.3-astra",
            "The complete provider-visible tool set is exec and wait.",
        ),
        (
            "codex",
            "gpt-6-luna",
            "The provider-visible tools are exec and wait.",
        ),
        // GPT-5.6 keeps the earlier Codex parity base and its Code Mode
        // paragraph.
        (
            "codex",
            "gpt-5.6-luna",
            "The complete provider-visible tool set is exec and wait.",
        ),
        (
            "codex",
            "gpt-5.6-sol",
            "The complete provider-visible tool set is exec and wait.",
        ),
        (
            "openai",
            "gpt-5.6-terra",
            "The complete provider-visible tool set is exec and wait.",
        ),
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
                CompositionSelection::NativePtc,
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
                CatalogFollow {
                    followed,
                    cells_cannot_serve: false,
                },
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
            if expected == CompositionSelection::NativePtc {
                assert!(
                    instructions.contains(code_mode),
                    "{account} {model}: {instructions}"
                );
                assert!(
                    instructions.contains("list_agents") && instructions.contains("docs_search"),
                    "{account} {model}"
                );
            } else {
                assert!(
                    !instructions.contains("exec and wait"),
                    "{account} {model}: {instructions}"
                );
            }
        }
    }
    Ok(())
}
