use super::*;

fn document() -> serde_json::Value {
    serde_json::json!({
        "revision": HOSTED_SETTINGS_REVISION,
        "default_profile": {"root": "lead", "working_set": [], "root_composition": "direct"},
        "profiles": {},
        "templates": {
            "lead": {
                "account": "openai",
                "model": "example-model",
                "effort": "none",
                "composition": "direct",
                "protocol": "auto",
                "description": "Lead",
                "max_tier": "mutate",
                "tools": ["web_search"],
                "spawns": [],
                "runner": "build",
                "may_adopt": false,
                "delegation": "explicit",
                "requires_native_mint": false,
                "show_model": false
            }
        },
        "prompts": {"variant": "parity"},
        "tools": {
            "web_search_max_uses": 1,
            "web_search_allowed_domains": [],
            "web_search_blocked_domains": [],
            "x_search_allowed_handles": []
        },
        "principals": ["operator@example.test"],
        "subagents": true,
        "max_model_rounds": 16,
        "compaction_enabled": false
    })
}

#[test]
fn hosted_settings_round_trip_and_refuse_shape_or_revision_drift() -> serde_json::Result<()> {
    let settings: HostedSettings = serde_json::from_value(document())?;
    let encoded = serde_json::to_value(&settings)?;
    assert_eq!(encoded["revision"], HOSTED_SETTINGS_REVISION);
    assert_eq!(
        serde_json::from_value::<HostedSettings>(encoded.clone())?,
        settings
    );
    for revision in [0, HOSTED_SETTINGS_REVISION + 1] {
        let mut wrong = encoded.clone();
        wrong["revision"] = revision.into();
        let Err(error) = serde_json::from_value::<HostedSettings>(wrong) else {
            panic!("accepted unsupported revision {revision}");
        };
        assert!(
            error
                .to_string()
                .contains("unsupported hosted settings revision")
        );
    }
    for path in [
        "",
        "/default_profile",
        "/templates/lead",
        "/prompts",
        "/tools",
    ] {
        let mut wrong = encoded.clone();
        let Some(object) = wrong
            .pointer_mut(path)
            .and_then(serde_json::Value::as_object_mut)
        else {
            panic!("fixture has no object at {path}");
        };
        object.insert("unknown".into(), false.into());
        let Err(error) = serde_json::from_value::<HostedSettings>(wrong) else {
            panic!("accepted unknown field at {path}");
        };
        assert!(error.to_string().contains("unknown field"));
    }
    Ok(())
}

/// A document saved before the metadata existed decodes to absent metadata
/// and encodes back without a new key, so no stored revision needs migration.
#[test]
fn documents_without_human_metadata_decode_and_encode_unchanged() -> serde_json::Result<()> {
    let settings: HostedSettings = serde_json::from_value(document())?;
    let lead = &settings.templates["lead"];
    assert_eq!((&lead.display_name, &lead.summary), (&None, &None));
    assert!(lead.tags.is_empty() && settings.default_profile.tags.is_empty());
    let encoded = serde_json::to_value(&settings)?;
    for path in ["/default_profile", "/templates/lead"] {
        let object = encoded.pointer(path).and_then(serde_json::Value::as_object);
        assert!(object.is_some_and(|object| {
            ["display_name", "summary", "tags"]
                .iter()
                .all(|key| !object.contains_key(*key))
        }));
    }
    // The stored text of such a document is byte-identical after a round trip.
    let stored = serde_json::to_string(&settings)?;
    let reread: HostedSettings = serde_json::from_str(&stored)?;
    assert_eq!(serde_json::to_string(&reread)?, stored);
    Ok(())
}

#[test]
fn human_metadata_round_trips_at_its_bounds() -> serde_json::Result<()> {
    let metadata = serde_json::json!({
        "display_name": "é".repeat(DISPLAY_NAME_CHARS),
        "summary": "s".repeat(SUMMARY_CHARS),
        "tags": vec!["t".repeat(TAG_CHARS); TAG_LIMIT],
    });
    let mut document = document();
    document["profiles"]["review"] =
        serde_json::json!({"root": "lead", "working_set": [], "root_composition": null});
    for path in ["/default_profile", "/profiles/review", "/templates/lead"] {
        let object = document
            .pointer_mut(path)
            .and_then(serde_json::Value::as_object_mut);
        let Some(object) = object else {
            panic!("fixture has no object at {path}");
        };
        object.extend(metadata.as_object().cloned().unwrap_or_default());
    }
    let settings: HostedSettings = serde_json::from_value(document.clone())?;
    assert_eq!(
        settings.templates["lead"].display_name.as_deref(),
        metadata["display_name"].as_str()
    );
    assert_eq!(settings.profiles["review"].tags.len(), TAG_LIMIT);
    let encoded = serde_json::to_value(&settings)?;
    for path in ["/default_profile", "/profiles/review", "/templates/lead"] {
        for key in ["display_name", "summary", "tags"] {
            assert_eq!(
                encoded.pointer(&format!("{path}/{key}")),
                Some(&metadata[key])
            );
        }
    }
    assert_eq!(serde_json::from_value::<HostedSettings>(encoded)?, settings);
    // An explicit null is the absent value, as for the older optional fields.
    document["templates"]["lead"]["display_name"] = serde_json::Value::Null;
    let cleared: HostedSettings = serde_json::from_value(document)?;
    assert_eq!(cleared.templates["lead"].display_name, None);
    Ok(())
}

#[test]
fn human_metadata_out_of_bounds_refuses_the_document() {
    let refused = [
        ("display_name", serde_json::json!("")),
        (
            "display_name",
            serde_json::json!("n".repeat(DISPLAY_NAME_CHARS + 1)),
        ),
        ("display_name", serde_json::json!("line\nbreak")),
        ("display_name", serde_json::json!("bell\u{7}")),
        ("display_name", serde_json::json!("delete\u{7f}")),
        ("display_name", serde_json::json!("c1\u{85}")),
        ("display_name", serde_json::json!(7)),
        ("summary", serde_json::json!("")),
        ("summary", serde_json::json!("s".repeat(SUMMARY_CHARS + 1))),
        ("summary", serde_json::json!("tab\there")),
        ("tags", serde_json::json!(vec!["t"; TAG_LIMIT + 1])),
        ("tags", serde_json::json!(["t".repeat(TAG_CHARS + 1)])),
        ("tags", serde_json::json!([""])),
        ("tags", serde_json::json!(["ok", "nul\u{0}"])),
        ("tags", serde_json::json!("not-a-list")),
        ("tags", serde_json::Value::Null),
    ];
    for path in ["/default_profile", "/templates/lead"] {
        for (key, value) in &refused {
            let mut document = document();
            let object = document
                .pointer_mut(path)
                .and_then(serde_json::Value::as_object_mut);
            let Some(object) = object else {
                panic!("fixture has no object at {path}");
            };
            object.insert((*key).to_owned(), value.clone());
            assert!(
                serde_json::from_value::<HostedSettings>(document).is_err(),
                "accepted {key} = {value} at {path}"
            );
        }
    }
}

#[test]
fn openai_compat_is_optional_and_absent_documents_encode_unchanged() -> serde_json::Result<()> {
    // A document without the table decodes to none and encodes byte-identically.
    let plain = document();
    let settings: HostedSettings = serde_json::from_value(plain.clone())?;
    assert_eq!(settings.openai_compat, None);
    let mut expected = plain.clone();
    // The fixture omits the one always-present optional of the base shape.
    expected["compaction_trigger_percent"] = serde_json::Value::Null;
    expected["templates"]["lead"]["processing_tier"] = serde_json::Value::Null;
    expected["templates"]["lead"]["cost_tier"] = serde_json::Value::Null;
    expected["templates"]["lead"]["max_turns"] = serde_json::Value::Null;
    expected["templates"]["lead"]["compaction_trigger_percent"] = serde_json::Value::Null;
    let encoded = serde_json::to_value(&settings)?;
    assert_eq!(encoded, expected);
    assert!(encoded.get("openai_compat").is_none());
    assert!(!serde_json::to_string(&settings)?.contains("openai_compat"));

    let mut configured = plain;
    configured["openai_compat"] = serde_json::json!({
        "base_url": "http://192.168.50.3:8080/v1",
        "context_window": 32768,
    });
    let settings: HostedSettings = serde_json::from_value(configured.clone())?;
    assert_eq!(
        settings.openai_compat,
        Some(HostedOpenAiCompat {
            base_url: "http://192.168.50.3:8080/v1".into(),
            context_window: 32_768,
            max_output_tokens: None,
            reasoning_field: false,
            strict_tool_schemas: false,
        })
    );
    // Defaults stay omitted; set values round-trip.
    assert_eq!(
        serde_json::to_value(&settings)?["openai_compat"],
        configured["openai_compat"]
    );
    configured["openai_compat"]["max_output_tokens"] = 2048.into();
    configured["openai_compat"]["reasoning_field"] = true.into();
    configured["openai_compat"]["strict_tool_schemas"] = true.into();
    let settings: HostedSettings = serde_json::from_value(configured.clone())?;
    assert_eq!(
        serde_json::to_value(&settings)?["openai_compat"],
        configured["openai_compat"]
    );
    for wrong in [
        serde_json::json!({"context_window": 32768}),
        serde_json::json!({"base_url": "http://192.168.50.3:8080/v1"}),
        serde_json::json!({"base_url": "http://192.168.50.3:8080/v1", "context_window": 32768,
            "api_key": "literal"}),
        serde_json::json!({"base_url": "http://192.168.50.3:8080/v1", "context_window": -1}),
    ] {
        let mut document = configured.clone();
        document["openai_compat"] = wrong;
        assert!(serde_json::from_value::<HostedSettings>(document).is_err());
    }
    Ok(())
}

/// `api`, `orchestration` and `line_tools` are omitted at their defaults,
/// so every stored document encodes exactly as before they existed.
#[test]
fn new_sections_default_when_absent_and_round_trip_when_set()
-> Result<(), Box<dyn std::error::Error>> {
    let plain: HostedSettings = serde_json::from_value(document())?;
    assert_eq!(plain.api, HostedApiSettings { full_window: false });
    assert_eq!(
        plain.orchestration,
        HostedOrchestrationSettings {
            max_depth: 1,
            max_children: 8,
            max_nodes: 32,
            workspace_idle_seconds: 600,
            workspace_budget_mib: 4096,
        }
    );
    assert_eq!(plain.line_tools, None);
    let encoded = serde_json::to_value(&plain)?;
    for key in ["api", "orchestration", "line_tools"] {
        assert!(encoded.get(key).is_none(), "{key} is encoded");
    }

    let mut configured = document();
    configured["api"] = serde_json::json!({"full_window": true});
    // A partial table keeps the other defaults.
    configured["orchestration"] = serde_json::json!({"max_depth": 3, "workspace_budget_mib": 512});
    // The deployment's `LINE_TOOLS` document, verbatim.
    configured["line_tools"] = serde_json::json!({
        "templates": {"lead": {"mcp": ["lebop"],
            "exposure": {"web": "eager", "mcp:lebop": "deferred"}}},
        "mcp": {"lebop": {"url": "https://lebop.example/mcp", "binding": "LEBOP",
            "bearer_secret": "LEBOP_TOKEN", "headers": {"X-Lebop-Workspace": "ws-1"},
            "tools": ["search"], "exposure": "eager"},
            "wiki": {"url": "https://wiki.example/mcp", "gateway": true}}
    });
    let settings: HostedSettings = serde_json::from_value(configured.clone())?;
    assert!(settings.api.full_window);
    assert_eq!(
        (
            settings.orchestration.max_depth,
            settings.orchestration.max_children
        ),
        (3, 8)
    );
    let tools = settings.line_tools.as_ref().ok_or("line tools")?;
    assert_eq!(
        tools.mcp["lebop"].bearer_secret.as_deref(),
        Some("LEBOP_TOKEN")
    );
    assert_eq!(tools.mcp["lebop"].exposure, HostedToolExposure::Eager);
    assert!(tools.mcp["wiki"].gateway && !tools.mcp["lebop"].gateway);
    assert_eq!(
        tools.templates["lead"].exposure["web"],
        HostedToolExposure::Eager
    );
    let encoded = serde_json::to_value(&settings)?;
    assert_eq!(encoded["api"], configured["api"]);
    assert_eq!(encoded["line_tools"], configured["line_tools"]);
    assert_eq!(encoded["orchestration"]["max_children"], 8);
    assert_eq!(serde_json::from_value::<HostedSettings>(encoded)?, settings);

    for (path, wrong) in [
        ("api", serde_json::json!({"full_window": true, "other": 1})),
        ("orchestration", serde_json::json!({"max_turns": 1})),
        (
            "line_tools",
            serde_json::json!({"mcp": {"x": {"url": "https://x", "token": "t"}}}),
        ),
        (
            "line_tools",
            serde_json::json!({"mcp": {"x": {"binding": "X"}}}),
        ),
        (
            "line_tools",
            serde_json::json!({"templates": {"lead": {"code_mode": true}}}),
        ),
        (
            "line_tools",
            serde_json::json!({"root_external_agents": true}),
        ),
        (
            "line_tools",
            serde_json::json!({"external_agent_default_mode": "smart"}),
        ),
        (
            "line_tools",
            serde_json::json!({"templates": {"lead": {"external_agents": true}}}),
        ),
        (
            "line_tools",
            serde_json::json!({"templates": {"lead": {"exposure": {"web": "lazy"}}}}),
        ),
        (
            "line_tools",
            serde_json::json!({"mcp": {"x": {"url": "https://x", "exposure": "always"}}}),
        ),
    ] {
        let mut document = document();
        document[path] = wrong.clone();
        assert!(
            serde_json::from_value::<HostedSettings>(document).is_err(),
            "accepted {path} = {wrong}"
        );
    }
    Ok(())
}

#[test]
fn orchestration_validation_names_the_first_key_out_of_range() {
    assert_eq!(HostedOrchestrationSettings::default().validate(), Ok(()));
    let wrong = HostedOrchestrationSettings {
        max_children: 65,
        workspace_idle_seconds: 0,
        ..HostedOrchestrationSettings::default()
    };
    assert_eq!(
        wrong.validate(),
        Err("orchestration.max_children must be in 1..=64".to_owned())
    );
}
