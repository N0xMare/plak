use super::*;
use crate::auth::CompatibilityDrift;

#[tokio::test]
async fn login_jwks_without_rs256_is_typed_before_account_or_storage() -> TestResult {
    let endpoint = test_endpoint().await?;
    let (_directory, slot) = private_slot()?;
    let manager = manager_for_endpoint(&slot, &endpoint)?;
    let body = serde_json::json!({"keys":[{"kty":"EC","alg":"ES256","use":"sig","kid":"fixture-key","crv":"P-256","x":"fixture-x","y":"fixture-y"}]}).to_string();
    let server = spawn_sequence(
        endpoint,
        vec![response("200 OK", "application/json", body.as_bytes(), "")],
    );
    let token = id_token(TEST_KID, "fixture-subject", "fixture-account")?;
    let tokens = parse_strict_json(&token_body(
        &token,
        "fixture-access",
        "fixture-refresh",
        3600,
    )?)?;
    let failure = manager
        .validate_token_response(tokens, None, true, Instant::now() + Duration::from_secs(5))
        .await
        .err()
        .ok_or("unsupported signing algorithm admitted")?;
    assert!(matches!(
        failure,
        NativeCodexAuthError::CompatibilityDrift(CompatibilityDrift::SigningAlgorithm)
    ));
    assert!(failure.to_string().contains("install a newer build"));
    assert!(manager.store()?.load()?.is_none());
    assert_eq!(server.await??.len(), 1);
    Ok(())
}

#[tokio::test]
async fn mixed_jwks_ignores_other_algorithms_on_login_and_refresh() -> TestResult {
    for login in [true, false] {
        let endpoint = test_endpoint().await?;
        let (_directory, slot) = private_slot()?;
        let manager = manager_for_endpoint(&slot, &endpoint)?;
        let mut body: serde_json::Value =
            serde_json::from_slice(&jwks_body(TEST_KID, TEST_MODULUS)?)?;
        body["keys"].as_array_mut().ok_or("keys")?.insert(
            0,
            serde_json::json!({"kty":"EC","alg":"ES256","kid":"other"}),
        );
        let server = spawn_sequence(
            endpoint,
            vec![response(
                "200 OK",
                "application/json",
                body.to_string().as_bytes(),
                "",
            )],
        );
        assert_eq!(
            manager
                .jwk_for(TEST_KID, login, Instant::now() + Duration::from_secs(5))
                .await?
                .key_id(),
            TEST_KID
        );
        assert_eq!(server.await??.len(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn reviewed_0177_catalog_extensions_do_not_change_admission() -> TestResult {
    let mut extended = catalog_model_value("gpt-5.6-luna");
    extended["minimal_client_version"] = serde_json::json!("0.177.0");
    extended["web_search_provider"] = serde_json::json!("search_mcp");
    extended["multi_agent_tools_in_code_mode"] = serde_json::json!(true);
    extended["deferred_message_user_tools"] = serde_json::json!(true);
    extended["code_mode_all_tools_schema"] = serde_json::json!(true);
    extended["compress_skill_paths"] = serde_json::json!(true);
    extended["model_messages"] = serde_json::json!({
        "apps": {"usage_instructions": "Unenrolled Apps wording"},
        "plugins": {"usage_instructions": "Unenrolled plugin wording"},
        "persistent_turn_budget": {
            "instructions": "Unenrolled persistent wording",
            "deadline_template": "Finish by {{ deadline }}.",
            "budget_seconds": 3600
        }
    });
    // The 0.177 server catalog delivers `gpt-reserve` (2026-12-11 cache).
    // A drivable row is admitted by format; its unknown `persistent` level
    // and unread fields neither refuse it nor grant anything.
    let mut unlisted = catalog_model_value("gpt-reserve");
    unlisted["minimal_client_version"] = serde_json::json!("0.177.0");
    unlisted["tool_mode"] = serde_json::json!("code_mode_only");
    unlisted["supported_reasoning_levels"] =
        serde_json::json!([{"effort": "max"}, {"effort": "persistent"}]);
    let (_dir, resolver, catalog) =
        resolver_for_catalog_values("account-extensions", vec![extended, unlisted]).await?;
    assert!(catalog.drifted_models().is_empty());
    assert!(resolver.resolve("gpt-5.6-luna").is_ok());
    let (_, evidence) = resolver.resolve_with_evidence("gpt-reserve")?;
    assert_eq!(
        evidence.tool_mode(),
        Some(CodexCatalogToolMode::CodeModeOnly)
    );
    assert!(matches!(
        resolver.resolve("gpt-6.1-terra"),
        Err(NativeCodexAuthError::Catalog)
    ));
    Ok(())
}

/// The `gpt-6.3-astra` row the server delivered to a 0.177.1 client on
/// 2026-12-11 (`~/.codex/models_cache.json`, sanitized to the admitted
/// fields). Its seventh level, `persistent`, and its audio input are carried
/// by no Plak capability; the named levels and Code Mode only are.
fn gpt63_astra_live_row() -> serde_json::Value {
    serde_json::json!({
        "slug": "gpt-6.3-astra",
        "visibility": "list",
        "priority": 1,
        "supported_in_api": true,
        "minimal_client_version": "0.177.0",
        "tool_mode": "code_mode_only",
        "use_responses_lite": true,
        "apply_patch_tool_type": "freeform",
        "shell_type": "unified_exec",
        "input_modalities": ["text", "image", "audio"],
        "supports_parallel_tool_calls": true,
        "context_window": 272_000,
        "max_context_window": 872_000,
        "effective_context_window_percent": 95,
        "default_reasoning_level": "medium",
        "supported_reasoning_levels": [
            {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
            {"effort": "xhigh"}, {"effort": "max"}, {"effort": "ultra"},
            {"effort": "persistent", "description": "Keep working on long-running tasks"}
        ],
        "model_messages": {
            "persistent_turn_budget": {
                "instructions": "Unenrolled persistent wording",
                "budget_seconds": 86_400,
                "refresh_interval_seconds": 43_200
            }
        }
    })
}

#[tokio::test]
async fn gpt63_astra_live_row_is_admitted_with_its_named_levels() -> TestResult {
    let rows = vec![gpt63_astra_live_row(), catalog_model_value("gpt-6.2-sol")];
    let (_dir, resolver, catalog) = resolver_for_catalog_values("account-astra-63", rows).await?;
    assert!(catalog.drifted_models().is_empty());
    let entry = catalog
        .entries()
        .iter()
        .find(|entry| entry.model_id() == "gpt-6.3-astra")
        .ok_or("gpt-6.3-astra is listed")?;
    assert_eq!(entry.tool_mode(), Some(CodexCatalogToolMode::CodeModeOnly));
    assert!(entry.uses_responses_lite());
    assert_eq!(
        entry.reasoning_effort_options(),
        [
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
        ]
    );
    // Ultra is admitted but, as on every Codex row, not a picker option.
    assert!(entry.supports_reasoning_effort(ReasoningEffort::Ultra));
    assert_eq!(
        entry.default_reasoning_effort(),
        Some(ReasoningEffort::Medium)
    );
    let (_, evidence) = resolver.resolve_with_evidence("gpt-6.3-astra")?;
    assert_eq!(
        evidence.tool_mode(),
        Some(CodexCatalogToolMode::CodeModeOnly)
    );
    let capacity = evidence.capacity_facts();
    assert_eq!(
        capacity.context_window().map(NonZeroU32::get),
        Some(272_000)
    );
    assert_eq!(
        capacity.max_context_window().map(NonZeroU32::get),
        Some(872_000)
    );
    Ok(())
}

/// Semantic provider evidence identity of the Direct `gpt-5.6-luna` fixture
/// row, printed by the build at `4b56e2dfe` (reference pin 0.173.0).
const PIN_0173_LUNA_DIRECT_IDENTITY: &str =
    "fa1e2968744885138f52f3e55bcce21bfc770878b42602e5273b0ac194c6ad84";

async fn semantic_identity(row: serde_json::Value) -> TestResult<String> {
    let slug = row["slug"].as_str().ok_or("row slug")?.to_owned();
    let (_dir, resolver, _) = resolver_for_catalog_values("account-binding", vec![row]).await?;
    let (_, evidence) = resolver.resolve_with_evidence(&slug)?;
    Ok(evidence
        .semantic_provider_evidence()?
        .identity()
        .to_string())
}

/// A Codex session freezes this provider evidence. Its value for a fixed row
/// was recorded by the build at reference pin 0.173.0, so a reference-pin
/// move leaves it, and the sessions bound to it, unchanged. Each mirrored
/// behavior input still moves it.
#[tokio::test]
async fn codex_binding_ignores_the_reference_pin_and_binds_behavior() -> TestResult {
    let base = || {
        let mut row = catalog_model_value("gpt-5.6-luna");
        row["tool_mode"] = serde_json::json!("direct");
        row
    };
    let recorded = semantic_identity(base()).await?;
    assert_eq!(recorded, PIN_0173_LUNA_DIRECT_IDENTITY);
    for (field, value) in [
        ("context_window", serde_json::json!(200_000)),
        ("max_context_window", serde_json::json!(900_000)),
        (
            "supported_reasoning_levels",
            serde_json::json!([{"effort": "medium"}]),
        ),
        ("tool_mode", serde_json::json!("code_mode_only")),
        ("use_responses_lite", serde_json::json!(true)),
    ] {
        let mut row = base();
        row[field] = value;
        assert_ne!(semantic_identity(row).await?, recorded, "{field}");
    }
    Ok(())
}

/// Semantic provider evidence identity of the fixture row served as
/// `code_mode_only`, printed by the name-enrolled build at `4d179a7ae`.
const ENROLLED_CODE_MODE_ONLY_IDENTITY: &str =
    "437c06d18a22266e3bd9f68e6926be4c312274b76c99bc379cc72eda3a793c0c";

/// Format admission leaves the session binding of every model the
/// name-enrolled build admitted unchanged, so their sessions still reopen.
#[tokio::test]
async fn format_admission_keeps_reviewed_model_bindings() -> TestResult {
    for slug in [
        "gpt-6.3-astra",
        "gpt-6.2-sol",
        "gpt-6.2-astra",
        "gpt-6-astra",
        "gpt-6.1-sol",
        "gpt-6-sol",
        "gpt-6-luna",
        "gpt-5.6-sol",
        "gpt-5.6-terra",
        "gpt-5.6-luna",
    ] {
        let mut row = catalog_model_value(slug);
        row["tool_mode"] = serde_json::json!("code_mode_only");
        assert_eq!(
            semantic_identity(row).await?,
            ENROLLED_CODE_MODE_ONLY_IDENTITY,
            "{slug}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn catalog_drift_refuses_only_the_changed_enrolled_row() -> TestResult {
    for (field, value) in [
        ("minimal_client_version", serde_json::json!("0.178.0")),
        ("tool_mode", serde_json::json!("future_mode")),
        ("visibility", serde_json::json!("future_visibility")),
        ("use_responses_lite", serde_json::json!("future_wire")),
        ("input_modalities", serde_json::json!(["image"])),
        ("shell_type", serde_json::json!("disabled")),
        ("supported_reasoning_levels", serde_json::json!([])),
    ] {
        let mut changed = catalog_model_value("gpt-6.1-sol");
        changed[field] = value;
        let (_dir, resolver, catalog) = resolver_for_catalog_values(
            "account-drift",
            vec![changed, catalog_model_value("gpt-5.6-luna")],
        )
        .await?;
        assert_eq!(catalog.entries().len(), 1, "{field}");
        assert_eq!(catalog.drifted_models().len(), 1, "{field}");
        let error = resolver
            .resolve("gpt-6.1-sol")
            .err()
            .ok_or("drifted model admitted")?;
        assert!(
            matches!(error, NativeCodexAuthError::CompatibilityDrift(_)),
            "{field}: {error}"
        );
        assert!(error.to_string().contains("install a newer build"));
        assert!(resolver.resolve("gpt-5.6-luna").is_ok());
    }
    Ok(())
}

#[tokio::test]
async fn catalog_drift_refuses_route_when_no_enrolled_row_is_admissible() -> TestResult {
    let mut changed = catalog_model_value("gpt-5.6-luna");
    changed["minimal_client_version"] = serde_json::json!("0.178.0");
    let failure = resolver_for_catalog_values("account-drift-only", vec![changed])
        .await
        .err()
        .ok_or("drifted route admitted")?;
    assert!(matches!(
        failure.downcast_ref::<NativeCodexAuthError>(),
        Some(NativeCodexAuthError::CompatibilityDrift(
            CompatibilityDrift::ClientVersion { .. }
        ))
    ));
    assert!(failure.to_string().contains("install a newer build"));
    Ok(())
}

#[tokio::test]
async fn drifted_rows_retain_provider_visibility() -> TestResult {
    for (visibility, expected) in [
        ("list", Some(CodexCatalogVisibility::List)),
        ("hide", Some(CodexCatalogVisibility::Hide)),
        ("none", None),
    ] {
        let mut changed = catalog_model_value("gpt-6.1-sol");
        changed["minimal_client_version"] = serde_json::json!("99.0.0");
        changed["visibility"] = serde_json::json!(visibility);
        let (_dir, _resolver, catalog) = resolver_for_catalog_values(
            "account-visibility",
            vec![changed, catalog_model_value("gpt-5.6-luna")],
        )
        .await?;
        assert_eq!(catalog.drifted_visibility("gpt-6.1-sol"), expected);
        // A `none` row is refused outright, never reported as drift.
        assert_eq!(
            catalog.drifted_models().contains_key("gpt-6.1-sol"),
            expected.is_some()
        );
    }
    Ok(())
}

/// `list` rows are offered, `hide` rows resolve by exact id with their
/// visibility for the picker to omit, and `none` rows are refused.
#[tokio::test]
async fn row_visibility_decides_listing_and_resolution() -> TestResult {
    let row = |slug: &str, visibility: &str| {
        let mut row = catalog_model_value(slug);
        row["visibility"] = serde_json::json!(visibility);
        row
    };
    let (_dir, resolver, catalog) = resolver_for_catalog_values(
        "account-row-visibility",
        vec![
            row("gpt-listed", "list"),
            row("gpt-hidden", "hide"),
            row("gpt-unpresented", "none"),
        ],
    )
    .await?;
    let visibility = |slug: &str| {
        catalog
            .entries()
            .iter()
            .find(|entry| entry.model_id() == slug)
            .and_then(CodexCatalogEntry::visibility)
    };
    assert_eq!(visibility("gpt-listed"), Some(CodexCatalogVisibility::List));
    assert_eq!(visibility("gpt-hidden"), Some(CodexCatalogVisibility::Hide));
    assert_eq!(visibility("gpt-unpresented"), None);
    assert!(resolver.resolve("gpt-hidden").is_ok());
    assert!(matches!(
        resolver.resolve("gpt-unpresented"),
        Err(NativeCodexAuthError::Catalog)
    ));
    assert!(catalog.drifted_models().is_empty());
    Ok(())
}

#[tokio::test]
async fn catalog_served_authority_changes_are_not_drift() -> TestResult {
    let mut valid = catalog_model_value("gpt-5.6-luna");
    valid["minimal_client_version"] =
        serde_json::json!(crate::openai::OPENAI_CODEX_REFERENCE_CLIENT_VERSION);
    valid["context_window"] = serde_json::json!(999_000);
    valid["supported_reasoning_levels"] =
        serde_json::json!([{"effort":"high"},{"effort":"future"}]);
    valid["future_field"] = serde_json::json!({"new":"authority"});
    let (_dir, resolver, catalog) =
        resolver_for_catalog_values("account-served", vec![valid]).await?;
    assert!(catalog.drifted_models().is_empty());
    assert!(resolver.resolve("gpt-5.6-luna").is_ok());
    Ok(())
}

/// A name no build has seen is held to the same format rule as a reviewed
/// one: it drifts on a newer minimum client version, as `gpt-6.3-astra`
/// would have under the 0.173.0 pin.
#[tokio::test]
async fn an_unseen_name_needing_a_newer_client_is_drift() -> TestResult {
    let mut unseen = catalog_model_value("gpt-unseen-future");
    unseen["minimal_client_version"] = serde_json::json!("99.0.0");
    let (_dir, resolver, catalog) = resolver_for_catalog_values(
        "account-unseen",
        vec![unseen, catalog_model_value("gpt-5.6-luna")],
    )
    .await?;
    assert!(matches!(
        catalog.drifted_models().get("gpt-unseen-future"),
        Some(CompatibilityDrift::ClientVersion { .. })
    ));
    assert!(matches!(
        resolver.resolve("gpt-unseen-future"),
        Err(NativeCodexAuthError::CompatibilityDrift(_))
    ));
    assert!(resolver.resolve("gpt-5.6-luna").is_ok());
    Ok(())
}

/// Semantic provider evidence identity of the live hidden row shape
/// (`hide`, `code_mode_only`, `unified_exec`), printed at `2d59c5b99`.
const HIDDEN_REVIEWED_ROW_IDENTITY: &str =
    "20ee9df854518077d8578d5b27421ab5e81862c321679cf0a84ae7f2a7eeb30a";

/// The live catalog serves the reviewed `gpt-5.6-sol` and `gpt-5.6-terra` as
/// `hide` rows (2026-12-12). Sessions and templates that name them resolve
/// them by exact id, unlisted, and keep a binding that sessions reopen under.
#[tokio::test]
async fn hidden_reviewed_rows_resolve_by_exact_id() -> TestResult {
    let hidden = |slug: &str| {
        let mut row = catalog_model_value(slug);
        row["visibility"] = serde_json::json!("hide");
        row["tool_mode"] = serde_json::json!("code_mode_only");
        row["shell_type"] = serde_json::json!("unified_exec");
        row
    };
    for slug in ["gpt-5.6-sol", "gpt-5.6-terra"] {
        let (_dir, resolver, catalog) = resolver_for_catalog_values(
            "account-hidden",
            vec![hidden(slug), catalog_model_value("gpt-6.2-sol")],
        )
        .await?;
        let entry = catalog
            .entries()
            .iter()
            .find(|entry| entry.model_id() == slug)
            .ok_or("hidden row admitted")?;
        assert_eq!(entry.visibility(), Some(CodexCatalogVisibility::Hide));
        let (_, evidence) = resolver.resolve_with_evidence(slug)?;
        assert_eq!(
            evidence.tool_mode(),
            Some(CodexCatalogToolMode::CodeModeOnly)
        );
        assert_eq!(
            semantic_identity(hidden(slug)).await?,
            HIDDEN_REVIEWED_ROW_IDENTITY,
            "{slug}"
        );
    }
    Ok(())
}
