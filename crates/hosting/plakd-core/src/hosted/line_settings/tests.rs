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
            display_name: None,
            summary: None,
            tags: Vec::new(),
        },
        profiles: BTreeMap::new(),
        templates: [(
            "lead".to_owned(),
            HostedTemplate {
                account: "openai".to_owned(),
                model: "example/model".to_owned(),
                effort: Some("none".to_owned()),
                processing_tier: None,
                composition: CompositionSelection::FollowCatalog.into(),
                protocol: plakous_host_protocol::ProtocolSelection::Auto,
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
                display_name: None,
                summary: None,
                tags: Vec::new(),
            },
        )]
        .into(),
        prompts: HostedPrompts {
            variant: HostedPromptVariant::Parity,
        },
        tools: HostedToolPolicy {
            web_search_max_uses: 5,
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
        "openai/work",
        "build",
        CompositionSelection::Direct,
        &available,
    )
    .expect("hosted line");
    assert_eq!(line.account.as_str(), "openai/work");
    assert_eq!(line.protocol, ResolvedProtocol::Responses);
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
            "openai/work",
            "local",
            CompositionSelection::Direct,
            &available
        )
        .is_err()
    );
    assert!(
        bind(
            "openai/work",
            "build",
            CompositionSelection::NativePtc,
            &available
        )
        .is_err()
    );
    let error =
        bind("openai/work", "build", CompositionSelection::Direct, &[]).expect_err("missing tool");
    assert_eq!(
        error,
        HostedSettingsError::Unsupported {
            feature: "image_gen".into()
        }
    );
}

#[test]
fn admission_refuses_invalid_hosted_settings() {
    type InvalidCase = (&'static str, fn(&mut HostedSettings));
    let valid = settings();
    assert!(admit_hosted_settings(&valid).is_ok());
    let cases: [InvalidCase; 12] = [
        ("allowed_domains", |s| {
            s.tools
                .web_search_allowed_domains
                .push("allowed.example".into());
            s.tools
                .web_search_blocked_domains
                .push("blocked.example".into());
        }),
        ("max_uses", |s| s.tools.web_search_max_uses = 0),
        ("max_uses", |s| s.tools.web_search_max_uses = 21),
        ("trigger_percent", |s| {
            s.compaction_trigger_percent = Some(0);
        }),
        ("trigger_percent", |s| {
            s.compaction_trigger_percent = Some(101);
        }),
        ("template", |s| {
            s.templates
                .get_mut("lead")
                .unwrap()
                .compaction_trigger_percent = Some(101);
        }),
        ("max_model_rounds", |s| s.max_model_rounds = 0),
        ("max_model_rounds", |s| s.max_model_rounds = u16::MAX),
        ("max_turns", |s| {
            s.templates.get_mut("lead").unwrap().max_turns = Some(0);
        }),
        ("template", |s| {
            let lead = s.templates.get("lead").unwrap().clone();
            s.templates.insert("root".into(), lead);
        }),
        ("principal", |s| s.principals.push("operator name".into())),
        ("principal", |s| {
            s.principals = vec!["operator@example.com".into(); 2];
        }),
    ];
    for (field, change) in cases {
        let mut invalid = valid.clone();
        change(&mut invalid);
        let Err(HostedSettingsError::InvalidInput(message)) = admit_hosted_settings(&invalid)
        else {
            panic!("the admission check must refuse invalid {field}");
        };
        assert!(message.contains(field), "{message}");
    }
}
