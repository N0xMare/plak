use super::*;

#[test]
fn hosted_settings_round_trip_and_refuse_shape_or_revision_drift() -> serde_json::Result<()> {
    let document = serde_json::json!({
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
    });
    let settings: HostedSettings = serde_json::from_value(document)?;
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
