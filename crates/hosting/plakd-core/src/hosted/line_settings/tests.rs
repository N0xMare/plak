use std::collections::BTreeMap;

use super::*;
use plakd_wire_types::hosted_settings::{HostedProfile, HostedPrompts, HostedSettingsRevision};
use plakous_host_protocol::topology::{Delegation, Tier};

fn settings() -> HostedSettings {
    HostedSettings {
        revision: HostedSettingsRevision,
        default_profile: HostedProfile {
            root: Some("lead".to_owned()),
            working_set: Vec::new(),
            root_composition: None,
        },
        profiles: BTreeMap::new(),
        templates: [(
            "lead".to_owned(),
            HostedTemplate {
                account: "openrouter".to_owned(),
                model: "example/model".to_owned(),
                effort: Some("none".to_owned()),
                processing_tier: None,
                composition: CompositionSelection::FollowCatalog.into(),
                protocol: plakous_host_protocol::ProtocolSelection::Messages,
                description: String::new(),
                max_tier: Tier::Mutate,
                tools: vec!["image_gen".to_owned(), "web_search".to_owned()],
                spawns: Vec::new(),
                runner: None,
                may_adopt: false,
                delegation: Delegation::Explicit,
                cost_tier: None,
                max_turns: None,
                compaction_trigger_percent: None,
                requires_native_mint: false,
                show_model: false,
            },
        )]
        .into(),
        prompts: HostedPrompts {
            variant: HostedPromptVariant::Parity,
        },
        tools: HostedToolPolicy {
            web_search_max_uses: 1,
            web_search_allowed_domains: Vec::new(),
            web_search_blocked_domains: Vec::new(),
            x_search_allowed_handles: Vec::new(),
        },
        principals: Vec::new(),
        subagents: true,
        max_model_rounds: 16,
        compaction_enabled: false,
        compaction_trigger_percent: None,
    }
}

#[test]
fn exact_profile_and_line_preserve_account_wire_effort_and_tool_order() {
    let settings = settings();
    assert!(resolve_profile(&settings, Some("missing")).is_err());
    let profile = resolve_profile(&settings, None).expect("default profile");
    let (name, template) = profile.root.expect("root");
    assert_eq!(name, "lead");
    let available = [OptionalTool::ImageGen, OptionalTool::WebSearch];
    let bind = |account: &str, runner, composition, tools: &[OptionalTool]| {
        resolve_line(
            &settings,
            template,
            account.parse().expect("account"),
            runner,
            profile.root_composition,
            false,
            composition,
            tools,
        )
    };
    let line = bind(
        "openrouter/work",
        "build",
        CompositionSelection::Direct,
        &available,
    )
    .expect("hosted line");
    assert_eq!(line.account.as_str(), "openrouter/work");
    assert_eq!(line.protocol, ResolvedProtocol::Messages);
    assert_eq!(line.effort, Some(ReasoningEffort::None));
    assert_eq!(
        line.optional_tools,
        [OptionalTool::WebSearch, OptionalTool::ImageGen]
    );
    assert!(
        bind(
            "codex/work",
            "build",
            CompositionSelection::Direct,
            &available
        )
        .is_err()
    );
    assert!(
        bind(
            "openrouter/work",
            "local",
            CompositionSelection::Direct,
            &available
        )
        .is_err()
    );
    assert!(
        bind(
            "openrouter/work",
            "build",
            CompositionSelection::NativePtc,
            &available
        )
        .is_err()
    );
    let error = bind(
        "openrouter/work",
        "build",
        CompositionSelection::Direct,
        &[],
    )
    .expect_err("missing tool");
    assert!(error.contains("image_gen"), "{error}");
}
