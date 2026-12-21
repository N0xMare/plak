use std::collections::BTreeMap;

use super::*;
use plakd_wire_types::hosted_settings::HostedToolPolicy;
use plakous::subscriptions::NativeToolMode;

/// What every line before the catalog follow resolved against: a Direct row.
const DIRECT_ROW: Followed = row(NativeToolMode::Direct);

const fn row(mode: NativeToolMode) -> Followed {
    Followed::Row(mode)
}
use plakd_wire_types::hosted_settings::{
    HostedApiSettings, HostedOrchestrationSettings, HostedProfile, HostedPromptVariant,
    HostedPrompts, HostedSettingsRevision,
};
use plakd_wire_types::topology::{Delegation, Tier};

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
                composition: CompositionSelection::FollowCatalog,
                protocol: plakd_wire_types::ProtocolSelection::Auto,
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
        openai_compat: None,
        api: HostedApiSettings::default(),
        orchestration: HostedOrchestrationSettings::default(),
        line_tools: None,
    }
}

#[test]
fn admission_refuses_out_of_range_orchestration_naming_the_key() {
    // Each bound at its edges: the range ends admit, one past refuses.
    type Set = fn(&mut HostedOrchestrationSettings, u32);
    let cases: [(&str, Set, u32); 5] = [
        ("max_depth", |o, v| o.max_depth = v, 4),
        ("max_children", |o, v| o.max_children = v, 64),
        ("max_nodes", |o, v| o.max_nodes = v, 65),
        (
            "workspace_idle_seconds",
            |o, v| o.workspace_idle_seconds = v,
            65_535,
        ),
        (
            "workspace_budget_mib",
            |o, v| o.workspace_budget_mib = v,
            65_535,
        ),
    ];
    for (key, set, ceiling) in cases {
        for (value, admitted) in [(0, false), (1, true), (ceiling, true), (ceiling + 1, false)] {
            let mut settings = settings();
            set(&mut settings.orchestration, value);
            match admit_hosted_settings(&settings) {
                Ok(()) => assert!(admitted, "{key} = {value} admitted"),
                Err(HostedSettingsError::InvalidInput(message)) => {
                    assert!(!admitted, "{key} = {value} refused: {message}");
                    assert_eq!(
                        message,
                        format!("orchestration.{key} must be in 1..={ceiling}")
                    );
                }
                Err(other) => panic!("{key} = {value}: {other}"),
            }
        }
    }
}

#[test]
fn admission_checks_settings_line_tools_against_templates_servers_and_secrets() {
    use plakd_wire_types::hosted_settings::{
        HostedLineTools, HostedMcpServer, HostedTemplateTools, HostedToolExposure,
    };
    let tools =
        |template: &str, server: &str, header: &str, secret: Option<&str>| HostedLineTools {
            templates: [(
                template.to_owned(),
                HostedTemplateTools {
                    external_agents: None,
                    mcp: vec![server.to_owned()],
                    exposure: [
                        ("web".to_owned(), HostedToolExposure::Eager),
                        (format!("mcp:{server}"), HostedToolExposure::Eager),
                    ]
                    .into(),
                },
            )]
            .into(),
            mcp: [(
                "docs".to_owned(),
                HostedMcpServer {
                    url: "https://docs.example/mcp".into(),
                    bearer_secret: secret.map(str::to_owned),
                    headers: [(header.to_owned(), "ws-1".to_owned())].into(),
                    ..HostedMcpServer::default()
                },
            )]
            .into(),
            ..HostedLineTools::default()
        };
    let mut settings = settings();
    settings.line_tools = Some(tools("lead", "docs", "X-Workspace", Some("DOCS_TOKEN")));
    assert_eq!(admit_hosted_settings(&settings), Ok(()));
    for (wrong, needle) in [
        (
            tools("ghost", "docs", "X-Workspace", None),
            "`ghost` is not a settings template",
        ),
        (
            tools("lead", "wiki", "X-Workspace", None),
            "unconfigured mcp server `wiki`",
        ),
        (
            tools("lead", "docs", "Authorization", None),
            "carries a credential",
        ),
        (
            tools("lead", "docs", "X-Workspace", Some("")),
            "must name a secret",
        ),
        (
            {
                let mut tools = tools("lead", "docs", "X-Workspace", None);
                let template = tools.templates.get_mut("lead").expect("lead");
                template
                    .exposure
                    .insert("mcp:wiki".into(), HostedToolExposure::Eager);
                tools
            },
            "exposure names `mcp:wiki`",
        ),
        (
            {
                let mut tools = tools("lead", "docs", "X-Workspace", None);
                let template = tools.templates.get_mut("lead").expect("lead");
                template
                    .exposure
                    .insert("browser".into(), HostedToolExposure::Eager);
                tools
            },
            "exposure names `browser`",
        ),
    ] {
        settings.line_tools = Some(wrong);
        let Err(HostedSettingsError::InvalidInput(message)) = admit_hosted_settings(&settings)
        else {
            panic!("admitted settings that should refuse with {needle}");
        };
        assert!(message.contains(needle), "{message}");
    }

    // A browser that could store any of these would send a deployment
    // secret to its own server or reach a platform binding.
    let server = |edit: &dyn Fn(&mut HostedMcpServer)| {
        let mut tools = tools("lead", "docs", "X-Workspace", None);
        edit(tools.mcp.get_mut("docs").expect("docs"));
        tools
    };
    for url in [
        "https://docs.example:8443/mcp",
        "https://[2001:db8::1]/mcp?x=1",
    ] {
        settings.line_tools = Some(server(&|server| server.url = url.into()));
        assert_eq!(admit_hosted_settings(&settings), Ok(()), "{url}");
    }
    for (url, needle) in [
        ("http://docs.example/mcp", "must be https://"),
        ("http://127.0.0.1/mcp", "must be https://"),
        ("docs.example/mcp", "must be https://"),
        (
            "https://user:pw@docs.example/mcp",
            "cannot carry credentials",
        ),
        ("https://docs.example/mcp#x", "cannot carry a fragment"),
        ("https:///mcp", "is not a valid URL"),
        ("https://docs.example:/mcp", "is not a valid URL"),
        ("https://docs.example:99999/mcp", "is not a valid URL"),
        ("https://docs example/mcp", "is not a valid URL"),
    ] {
        settings.line_tools = Some(server(&|server| server.url = url.into()));
        let Err(HostedSettingsError::InvalidInput(message)) = admit_hosted_settings(&settings)
        else {
            panic!("admitted url {url}");
        };
        assert!(message.contains(needle), "{url}: {message}");
    }
    for header in ["Host", "proxy-authorization", "Mcp-Session-Id"] {
        settings.line_tools = Some(tools("lead", "docs", header, None));
        assert!(
            matches!(
                admit_hosted_settings(&settings),
                Err(HostedSettingsError::InvalidInput(message)) if message.contains(header)
            ),
            "admitted header {header}"
        );
    }
    for name in [
        "RUNNER_EDGE_KEY",
        "LINE_WARM_MS",
        "GATEWAY_KEY",
        "HOME_ID",
        "RUNNERS",
        "LOCAL_ADMIN_TOKEN",
    ] {
        settings.line_tools = Some(tools("lead", "docs", "X-Workspace", Some(name)));
        assert!(
            matches!(
                admit_hosted_settings(&settings),
                Err(HostedSettingsError::InvalidInput(message))
                    if message.contains(&format!("deployment's own `{name}`"))
            ),
            "admitted bearer_secret {name}"
        );
    }
    for binding in ["GATEWAY", "RUNNER_LINK", "HOME"] {
        settings.line_tools = Some(server(&|server| server.binding = binding.into()));
        assert!(
            admit_hosted_settings(&settings).is_err(),
            "admitted binding {binding}"
        );
    }

    // A gateway-held bearer names no secret or binding of its own.
    settings.line_tools = Some(server(&|server| server.gateway = true));
    assert_eq!(admit_hosted_settings(&settings), Ok(()));
    for (secret, binding) in [(Some("DOCS_TOKEN"), ""), (None, "DOCS")] {
        let edit = |server: &mut HostedMcpServer| {
            server.gateway = true;
            server.bearer_secret = secret.map(str::to_owned);
            server.binding = binding.into();
        };
        settings.line_tools = Some(server(&edit));
        assert!(
            matches!(
                admit_hosted_settings(&settings),
                Err(HostedSettingsError::InvalidInput(message)) if message.contains("gateway bearer")
            ),
            "admitted a gateway bearer beside its own"
        );
    }
}

#[test]
fn full_window_reaches_the_line_from_the_api_settings() {
    let mut settings = settings();
    let template = settings.templates["lead"].clone();
    let bind = |settings: &HostedSettings| {
        resolve_line(
            settings,
            &template,
            "openai".parse().expect("account"),
            "build",
            None,
            false,
            DIRECT_ROW,
        )
        .map(|line| line.full_window)
    };
    assert_eq!(bind(&settings), Ok(false));
    settings.api.full_window = true;
    assert_eq!(bind(&settings), Ok(true));
}

#[test]
fn exact_profile_and_line_preserve_account_wire_effort_and_tool_order() {
    let settings = settings();
    assert!(resolve_profile(&settings, Some("missing")).is_err());
    let profile = resolve_profile(&settings, None).expect("default profile");
    let (name, template) = profile.root.expect("root");
    assert_eq!(name, "lead");
    let bind = |account: &str, runner, composition| {
        resolve_line(
            &settings,
            template,
            account.parse().expect("account"),
            runner,
            profile.root_composition,
            false,
            row(composition),
        )
    };
    let line = bind("openai/work", "build", NativeToolMode::Direct).expect("hosted line");
    assert_eq!(line.account.as_str(), "openai/work");
    assert_eq!(line.protocol, ResolvedProtocol::Responses);
    assert_eq!(line.effort, Some(ReasoningEffort::None));
    assert_eq!(
        line.optional_tools,
        [OptionalTool::WebSearch, OptionalTool::ImageGen]
    );
    assert!(bind("codex/work", "build", NativeToolMode::Direct).is_err());
    assert!(bind("openai/work", "local", NativeToolMode::Direct).is_err());
}

#[test]
fn admission_refuses_invalid_hosted_settings() {
    type InvalidCase = (&'static str, fn(&mut HostedSettings));
    let valid = settings();
    assert!(admit_hosted_settings(&valid).is_ok());
    let cases: [InvalidCase; 13] = [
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
        ("names an account", |s| {
            s.templates.get_mut("lead").unwrap().account = "openai/work".into();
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

#[test]
fn admission_refuses_an_undescribed_reachable_template_and_a_duplicate_spawn() {
    let mut valid = settings();
    let lead = valid.templates["lead"].clone();
    let template = |description: &str, spawns: &[&str]| HostedTemplate {
        description: description.to_owned(),
        spawns: spawns.iter().map(|name| (*name).to_owned()).collect(),
        ..lead.clone()
    };
    valid.default_profile.working_set = vec!["scout".to_owned()];
    valid
        .templates
        .insert("scout".into(), template("Scouts.", &["helper"]));
    valid
        .templates
        .insert("helper".into(), template("Helps.", &["scout"]));
    // Reached by nothing: neither the root template nor an unused one
    // needs a card.
    valid.templates.insert("idle".into(), template("", &[]));
    assert_eq!(admit_hosted_settings(&valid), Ok(()));
    let named = |change: fn(&mut HostedSettings)| {
        let mut invalid = valid.clone();
        change(&mut invalid);
        admit_hosted_settings(&invalid)
    };
    for (expected, change) in [
        (
            "template `helper` needs a description",
            (|s: &mut HostedSettings| {
                s.templates.get_mut("helper").unwrap().description = " ".into();
            }) as fn(&mut HostedSettings),
        ),
        ("template `helper` needs a description", |s| {
            s.templates.get_mut("helper").unwrap().description.clear();
            s.default_profile.working_set.clear();
            s.profiles.insert("team".into(), s.default_profile.clone());
            s.profiles.get_mut("team").unwrap().working_set = vec!["scout".into()];
        }),
        ("template `scout` spawns `helper` twice", |s| {
            s.templates
                .get_mut("scout")
                .unwrap()
                .spawns
                .push("helper".into());
        }),
    ] {
        let Err(HostedSettingsError::InvalidInput(message)) = named(change) else {
            panic!("admitted: {expected}");
        };
        assert!(message.contains(expected), "{message}");
    }
}

fn compat_settings() -> HostedSettings {
    let mut settings = settings();
    settings.openai_compat = Some(HostedOpenAiCompat {
        base_url: "http://192.168.50.3:8080/v1".into(),
        context_window: 32_768,
        max_output_tokens: None,
        reasoning_field: true,
        strict_tool_schemas: false,
    });
    let lead = settings.templates.get_mut("lead").unwrap();
    lead.account = "openai-compat".into();
    lead.model = "qwen3-coder".into();
    lead.effort = None;
    lead.tools = Vec::new();
    settings
}

fn bind_compat(
    settings: &HostedSettings,
    account: &str,
) -> Result<LineSettings, HostedSettingsError> {
    resolve_line(
        settings,
        &settings.templates["lead"],
        account.parse().expect("account"),
        "build",
        None,
        false,
        // A catalog row never applies: the endpoint has no catalog.
        row(NativeToolMode::CodeModeOnly),
    )
}

#[test]
fn an_openai_compat_line_binds_the_configured_endpoint_and_a_literal_model() {
    let settings = compat_settings();
    assert!(admit_hosted_settings(&settings).is_ok());
    let line = bind_compat(&settings, "openai-compat").expect("compatible Chat line");
    assert_eq!(line.account.as_str(), "openai-compat");
    assert_eq!(line.model.as_str(), "qwen3-coder");
    assert_eq!(line.effort, None);
    assert_eq!(line.protocol, ResolvedProtocol::Chat);
    assert_eq!(line.processing_tier, None);
    let route = line.openai_compat.expect("configured endpoint");
    assert_eq!(
        route.endpoint.request_url(),
        "http://192.168.50.3:8080/v1/chat/completions"
    );
    assert_eq!(route.context_window, 32_768);
    assert_eq!(
        route.max_output_tokens.get(),
        OPENAI_COMPAT_DEFAULT_OUTPUT_TOKENS
    );
    assert!(route.profile.reasoning_field);
    assert!(!route.profile.strict_tool_schemas);
    // Every other route carries no endpoint.
    let mut other = settings.clone();
    let lead = other.templates.get_mut("lead").unwrap();
    lead.account = "openrouter".into();
    lead.composition = CompositionSelection::Direct;
    assert!(
        bind_compat(&other, "openrouter")
            .expect("openrouter line")
            .openai_compat
            .is_none()
    );
}

#[test]
fn an_openai_compat_line_refuses_a_missing_endpoint_and_an_off_contract_template() {
    type Change = fn(&mut HostedTemplate);
    let configured = compat_settings();
    // Without the table the route stays refused, as on every earlier home.
    let mut unset = configured.clone();
    unset.openai_compat = None;
    assert_eq!(
        bind_compat(&unset, "openai-compat").unwrap_err(),
        HostedSettingsError::Unsupported {
            feature: "openai-compat without a configured openai_compat endpoint".into()
        }
    );
    let cases: [(&str, Change); 6] = [
        ("requires a model", |lead| lead.model = " ".into()),
        ("does not accept an effort", |lead| {
            lead.effort = Some("low".into());
        }),
        ("does not accept an effort", |lead| {
            lead.effort = Some("none".into());
        }),
        ("direct or plakous-default", |lead| {
            lead.composition = CompositionSelection::CodeModeJs;
        }),
        ("direct or plakous-default", |lead| {
            lead.composition = CompositionSelection::CodeModePy;
        }),
        ("not configurable on this route", |lead| {
            lead.protocol = plakd_wire_types::ProtocolSelection::Responses;
        }),
    ];
    for (expected, change) in cases {
        let mut settings = configured.clone();
        change(settings.templates.get_mut("lead").unwrap());
        let Err(HostedSettingsError::InvalidInput(message)) =
            bind_compat(&settings, "openai-compat")
        else {
            panic!("the line must refuse a template that {expected}");
        };
        assert!(message.contains(expected), "{message}");
    }
    // `plakous-default` binds Direct on the endpoint whatever a row says.
    let template = configured.templates["lead"].clone();
    let line = resolve_line(
        &configured,
        &template,
        "openai-compat".parse().expect("account"),
        "build",
        None,
        false,
        row(NativeToolMode::CodeModeOnly),
    )
    .expect("compatible Chat line");
    assert_eq!(line.composition, CompositionSelection::Direct);
    // `direct` binds like `plakous-default`; a named account does not exist.
    let mut direct = configured.clone();
    direct.templates.get_mut("lead").unwrap().composition = CompositionSelection::Direct;
    assert!(bind_compat(&direct, "openai-compat").is_ok());
    assert!("openai-compat/work".parse::<AccountRef>().is_err());
    assert_eq!(
        bind_compat(&configured, "openrouter").unwrap_err(),
        HostedSettingsError::RouteMismatch
    );
}

#[test]
fn admission_refuses_an_invalid_openai_compat_endpoint() {
    type Change = fn(&mut HostedOpenAiCompat);
    let valid = compat_settings();
    let cases: [(&str, Change); 9] = [
        ("base_url", |compat| {
            compat.base_url = "http://8.8.8.8:8080/v1".into();
        }),
        ("base_url", |compat| {
            compat.base_url = "http://llm.internal:8080/v1".into();
        }),
        ("base_url", |compat| {
            compat.base_url = "http://localhost:8080/v1".into();
        }),
        ("base_url", |compat| {
            compat.base_url = "http://169.254.169.254/v1".into();
        }),
        ("base_url", |compat| {
            compat.base_url = "https://user:secret@llm.example.test/v1".into();
        }),
        ("base_url", |compat| compat.base_url = String::new()),
        ("context_window", |compat| compat.context_window = 4096),
        ("context_window", |compat| {
            compat.max_output_tokens = Some(32_768);
        }),
        ("max_output_tokens", |compat| {
            compat.max_output_tokens = Some(0);
        }),
    ];
    for (field, change) in cases {
        let mut invalid = valid.clone();
        change(invalid.openai_compat.as_mut().unwrap());
        let Err(HostedSettingsError::InvalidInput(message)) = admit_hosted_settings(&invalid)
        else {
            panic!("the admission check must refuse invalid openai_compat {field}");
        };
        assert!(message.contains(field), "{message}");
        // A line never binds a document admission would refuse.
        assert!(bind_compat(&invalid, "openai-compat").is_err());
    }
    for base_url in [
        "http://127.0.0.1:8080/v1",
        "http://[::1]:11434/v1",
        "http://10.0.0.7:8000",
        "http://172.20.1.9:8000/v1",
        "http://100.101.102.103:8080/v1",
        "http://[fd7a:115c:a1e0::53]:8080/v1",
        "https://llm.example.test/v1",
    ] {
        let mut settings = valid.clone();
        settings.openai_compat.as_mut().unwrap().base_url = base_url.into();
        assert!(admit_hosted_settings(&settings).is_ok(), "{base_url}");
    }
}

fn bind_lead(
    settings: &HostedSettings,
    account: &str,
) -> Result<LineSettings, HostedSettingsError> {
    resolve_line(
        settings,
        &settings.templates["lead"],
        account.parse().expect("account"),
        "build",
        None,
        false,
        DIRECT_ROW,
    )
}

/// A template names a provider kind; the session's bare or named account of
/// that kind binds it, and a template naming an account is refused as such
/// rather than as a route mismatch.
#[test]
fn a_kind_template_binds_bare_and_named_accounts_and_refuses_a_named_template() {
    let settings = settings();
    for account in ["openai", "openai/work"] {
        let line = bind_lead(&settings, account).expect("kind template binds");
        assert_eq!(line.account.as_str(), account);
    }
    assert_eq!(
        bind_lead(&settings, "anthropic/work").unwrap_err(),
        HostedSettingsError::RouteMismatch
    );
    let mut named = settings.clone();
    named.templates.get_mut("lead").unwrap().account = "openai/work".into();
    let HostedSettingsError::InvalidInput(message) = bind_lead(&named, "openai/work").unwrap_err()
    else {
        panic!("a named template account is invalid input");
    };
    assert!(
        message.contains("name its provider kind `openai`"),
        "{message}"
    );
}

#[test]
fn a_codex_template_tier_reaches_the_line_and_other_routes_run_standard() {
    let mut settings = settings();
    let lead = settings.templates.get_mut("lead").unwrap();
    lead.account = "codex".into();
    lead.effort = Some("high".into());
    lead.tools = Vec::new();
    for (tier, expected) in [
        (None, ProcessingTierDisposition::Standard),
        (
            Some("priority"),
            ProcessingTierDisposition::ProviderNamed(
                ProviderServiceTierId::new("priority").unwrap(),
            ),
        ),
        (
            Some("ultrafast"),
            ProcessingTierDisposition::ProviderNamed(
                ProviderServiceTierId::new("ultrafast").unwrap(),
            ),
        ),
    ] {
        settings.templates.get_mut("lead").unwrap().processing_tier = tier.map(str::to_owned);
        let line = bind_lead(&settings, "codex/work").expect("codex line");
        assert_eq!(line.processing_tier().unwrap(), expected, "{tier:?}");
    }
    settings.templates.get_mut("lead").unwrap().processing_tier = Some("flex".into());
    assert!(bind_lead(&settings, "codex").is_err());
    let api = self::settings();
    let line = bind_lead(&api, "openai").expect("API line");
    assert_eq!(
        line.processing_tier().unwrap(),
        ProcessingTierDisposition::Standard
    );
}

#[test]
fn the_template_compaction_trigger_overrides_the_home_trigger() {
    let mut settings = settings();
    for (home, template, expected) in [
        (None, None, None),
        (Some(80), None, Some(80)),
        (Some(80), Some(60), Some(60)),
        (None, Some(60), Some(60)),
    ] {
        settings.compaction_trigger_percent = home;
        settings
            .templates
            .get_mut("lead")
            .unwrap()
            .compaction_trigger_percent = template;
        let line = bind_lead(&settings, "openai").expect("line");
        assert_eq!(line.compaction_trigger_percent, expected);
    }
}

#[test]
fn an_openrouter_template_keeps_its_selected_wire() {
    let mut settings = settings();
    let lead = settings.templates.get_mut("lead").unwrap();
    lead.account = "openrouter".into();
    lead.effort = None;
    lead.tools = Vec::new();
    for (selection, wire) in [
        (
            plakd_wire_types::ProtocolSelection::Auto,
            ResolvedProtocol::Chat,
        ),
        (
            plakd_wire_types::ProtocolSelection::Chat,
            ResolvedProtocol::Chat,
        ),
        (
            plakd_wire_types::ProtocolSelection::Responses,
            ResolvedProtocol::Responses,
        ),
        (
            plakd_wire_types::ProtocolSelection::Messages,
            ResolvedProtocol::Messages,
        ),
    ] {
        settings.templates.get_mut("lead").unwrap().protocol = selection;
        let line = bind_lead(&settings, "openrouter").expect("openrouter line");
        assert_eq!(line.protocol, wire, "{selection:?}");
        assert_eq!(line.processing_tier, None);
    }
}

#[test]
fn a_line_binds_both_code_mode_runtimes_on_every_row() {
    let bind = |composition: CompositionSelection,
                account: &str,
                root: Option<CompositionSelection>,
                child: bool,
                follow: Followed| {
        let mut settings = settings();
        let lead = settings.templates.get_mut("lead").unwrap();
        lead.composition = composition;
        if account == "openrouter" {
            lead.account = "openrouter".into();
            lead.effort = None;
            lead.tools.clear();
        }
        let template = settings.templates["lead"].clone();
        resolve_line(
            &settings,
            &template,
            account.parse().expect("account"),
            "build",
            root,
            child,
            follow,
        )
        .map(|line| line.composition)
    };
    let code_mode = row(NativeToolMode::CodeModeOnly);
    for account in ["openai", "openrouter"] {
        for follow in [DIRECT_ROW, code_mode, row(NativeToolMode::CodeMode)] {
            for composition in [
                CompositionSelection::Direct,
                CompositionSelection::CodeModeJs,
                CompositionSelection::CodeModePy,
            ] {
                // A child binds its own template's composition too.
                for child in [false, true] {
                    assert_eq!(
                        bind(composition, account, None, child, follow),
                        Ok(composition),
                        "{account} {composition:?} {follow:?}"
                    );
                }
            }
        }
        // `plakous-default` is Direct on a Direct or hybrid row and
        // JavaScript Code Mode on a `CodeModeOnly` row.
        for (follow, expected) in [
            (DIRECT_ROW, CompositionSelection::Direct),
            (row(NativeToolMode::CodeMode), CompositionSelection::Direct),
            (code_mode, CompositionSelection::CodeModeJs),
        ] {
            for child in [false, true] {
                assert_eq!(
                    bind(
                        CompositionSelection::FollowCatalog,
                        account,
                        None,
                        child,
                        follow
                    ),
                    Ok(expected),
                    "{account} {follow:?}"
                );
            }
        }
    }
    // A root's profile composition replaces its template's; a child's never.
    let py = Some(CompositionSelection::CodeModePy);
    assert_eq!(
        bind(
            CompositionSelection::Direct,
            "openai",
            py,
            false,
            DIRECT_ROW
        ),
        Ok(CompositionSelection::CodeModePy)
    );
    assert_eq!(
        bind(CompositionSelection::Direct, "openai", py, true, DIRECT_ROW),
        Ok(CompositionSelection::Direct)
    );
    // The composition a line recorded replaces the row.
    for pinned in [
        CompositionSelection::Direct,
        CompositionSelection::CodeModeJs,
        CompositionSelection::CodeModePy,
    ] {
        assert_eq!(
            bind(
                CompositionSelection::FollowCatalog,
                "openai",
                None,
                false,
                Followed::Pinned(pinned)
            ),
            Ok(pinned)
        );
    }
}

/// A Codex `plakous-default` root whose settings give every root line the
/// external agent tools binds JavaScript Code Mode on a `CodeModeOnly` row: its
/// cells call those tools.
#[test]
fn a_codex_root_with_the_external_agent_tools_follows_a_code_mode_only_row() {
    let mut settings = settings();
    settings.line_tools = Some(HostedLineTools {
        root_external_agents: true,
        ..Default::default()
    });
    let lead = settings.templates.get_mut("lead").unwrap();
    lead.account = "codex".to_owned();
    lead.model = "gpt-6.2-sol".to_owned();
    lead.effort = Some("low".to_owned());
    lead.tools = Vec::new();
    let template = settings.templates["lead"].clone();
    let bound = resolve_line(
        &settings,
        &template,
        "codex".parse().expect("account"),
        "build",
        None,
        false,
        row(NativeToolMode::CodeModeOnly),
    )
    .map(|line| line.composition);
    assert_eq!(bound, Ok(CompositionSelection::CodeModeJs));
}

/// The OpenAI API table names only reviewed API models.
#[test]
fn the_openai_api_code_mode_rows_are_reviewed_api_models() {
    for facts in plakous::openai::OpenAiPlatformModelFacts::ALL {
        let model = facts.model_id();
        assert_eq!(
            api_row_mode(Vertical::OpenAi, model),
            NativeToolMode::CodeModeOnly
        );
    }
    assert_eq!(
        api_row_mode(Vertical::OpenAi, "gpt-4o"),
        NativeToolMode::Direct
    );
    assert_eq!(
        api_row_mode(Vertical::Anthropic, "gpt-6.2-sol"),
        NativeToolMode::Direct
    );
}

#[test]
fn omitted_subscription_effort_is_shared_but_none_is_explicit() {
    let settings = settings();
    let mut template = settings.templates.values().next().unwrap().clone();
    template.tools.clear();
    template.processing_tier = None;
    for (account, level) in [
        ("codex", ReasoningEffort::High),
        ("grok", ReasoningEffort::Low),
    ] {
        template.account = account.into();
        for (input, expected) in [(None, level), (Some("none"), ReasoningEffort::None)] {
            template.effort = input.map(str::to_owned);
            let line = resolve_line(
                &settings,
                &template,
                account.parse().unwrap(),
                "runner",
                None,
                true,
                row(NativeToolMode::Direct),
            )
            .unwrap();
            assert_eq!(line.effort, Some(expected));
        }
    }
}
