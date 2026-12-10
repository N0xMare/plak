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
use crate::hosted::cloud::line::topology::{topology_port, topology_registrations};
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
        CompositionSelection::Direct,
        &[],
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

/// The home's settings with one `lead` template on `account`, enabling
/// `web_search`.
fn web_settings(account: &str, model: &str) -> Result<HostedSettings, serde_json::Error> {
    let mut value = serde_json::to_value(settings(true)?)?;
    let template = &mut value["templates"]["lead"];
    template["account"] = json!(account);
    template["model"] = json!(model);
    template["effort"] = json!(null);
    template["tools"] = json!(["web_search"]);
    serde_json::from_value(value)
}

#[test]
fn web_search_resolves_on_the_api_key_routes_only() -> TestResult {
    for (account, model, carried) in [
        ("anthropic", "claude-sonnet-4-6", true),
        ("openai", "gpt-5.4", true),
        ("xai-api", "grok-4", true),
        ("openrouter", "openai/gpt-5.4", true),
        ("codex", "gpt-5.4", false),
    ] {
        let settings = web_settings(account, model)?;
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
        match resolve(&settings, &binding, account.parse()?) {
            Ok(line) => {
                assert!(carried, "{account} carried web_search");
                assert_eq!(line.optional_tools, [OptionalTool::WebSearch], "{account}");
            }
            Err(error) => {
                assert!(!carried, "{account}: {error}");
                assert!(
                    error.to_string().contains("web_search"),
                    "{account}: {error}"
                );
            }
        }
    }
    Ok(())
}
