use super::*;

#[test]
fn openrouter_numeric_payment_required_is_quota_without_a_synthesized_code() {
    let value = serde_json::json!({"code":402,"message":"fixture billing refusal"});
    let Ok(error) = parse_provider_error_with_policy(
        &value,
        ResponsesResponseLimits::default(),
        ResponsesProviderErrorPolicy::OpenRouter,
    ) else {
        panic!("numeric payment-required evidence must decode");
    };
    assert_eq!(error.class(), ResponsesProviderErrorClass::Quota);
    assert_eq!(error.code(), None);
    assert_eq!(error.native(), &value);
}

#[test]
fn openai_overload_code_is_a_typed_server_failure() {
    let Ok(error) = parse_provider_error_with_policy(
        &serde_json::json!({
            "code": "server_is_overloaded",
            "message": "bounded provider detail"
        }),
        ResponsesResponseLimits::default(),
        ResponsesProviderErrorPolicy::OpenAiCompatible,
    ) else {
        panic!("observed Codex overload terminal must decode");
    };
    assert_eq!(error.class(), ResponsesProviderErrorClass::Server);
    assert_eq!(error.code(), Some("server_is_overloaded"));
    assert_eq!(error.message(), Some("bounded provider detail"));
}

#[test]
fn openrouter_failed_response_prefers_canonical_type_and_retains_native_code() {
    let value = serde_json::json!({
        "id": "resp_openrouter_failed",
        "model": "openai/o4-mini",
        "status": "failed",
        "error": {"code": "server_error", "message": "redacted"},
        "error_type": "authentication"
    });
    let Ok(response) = ResponsesResponse::parse_with_error_policy(
        &value,
        ResponsesUsagePolicy::RequireTotal,
        ResponsesProviderErrorPolicy::OpenRouter,
        ResponsesResponseLimits::default(),
    ) else {
        panic!("documented OpenRouter failed response must decode");
    };
    let Some(error) = response.error() else {
        panic!("failed response must retain error");
    };
    assert_eq!(error.class(), ResponsesProviderErrorClass::Authentication);
    assert_eq!(error.kind(), Some("authentication"));
    assert_eq!(error.code(), Some("server_error"));
    assert_eq!(error.native(), &value["error"]);
}

#[test]
fn openrouter_unknown_canonical_type_does_not_inherit_lossy_native_class() {
    let Ok(error) = parse_provider_error_with_canonical_type(
        &serde_json::json!({"code": "server_error", "message": "redacted"}),
        ResponsesResponseLimits::default(),
        ResponsesProviderErrorPolicy::OpenRouter,
        Some("future_error_type"),
    ) else {
        panic!("bounded future canonical type must be retained");
    };
    assert_eq!(error.class(), ResponsesProviderErrorClass::Unknown);
    assert_eq!(error.kind(), Some("future_error_type"));
    assert_eq!(error.code(), Some("server_error"));
}

#[test]
fn opaque_output_items_may_omit_status() {
    let value = serde_json::json!({
        "id": "opaque_1",
        "type": "codex_something",
        "encrypted_content": "ciphertext"
    });
    let Ok(item) = parse_output_item(&value) else {
        panic!("opaque item without status must parse");
    };
    assert!(matches!(
        item,
        ResponsesOutputItem::Opaque { kind, .. } if kind == "codex_something"
    ));
}

#[test]
fn only_direct_tool_calls_decode() {
    use serde_json::json;

    for item in [
        json!({"type":"program","id":"p","call_id":"c","code":"x","fingerprint":"fp"}),
        json!({"type":"program_output","id":"o","call_id":"c","result":"ok","status":"completed"}),
    ] {
        assert!(parse_output_item(&item).is_err());
    }
    for mut item in [
        json!({"type":"function_call","call_id":"f","name":"lookup","arguments":"{}"}),
        json!({"type":"custom_tool_call","call_id":"c","name":"exec","input":""}),
    ] {
        assert!(parse_output_item(&item).is_ok());
        for caller in [Value::Null, json!({"type":"direct"})] {
            item["caller"] = caller;
            assert!(parse_output_item(&item).is_ok());
        }
        for caller in [
            json!({"type":"program","caller_id":"c"}),
            json!({"type":"direct","extra":true}),
            json!("direct"),
        ] {
            item["caller"] = caller;
            assert!(parse_output_item(&item).is_err());
        }
    }
}

#[test]
fn unknown_output_item_is_opaque_and_member_preserving() {
    let native = serde_json::json!({
        "type":"future_provider_item","id":"future_1","future_member":{"nested":true}
    });
    let Ok(item) = parse_output_item(&native) else {
        panic!("bounded unknown output item must decode");
    };
    assert!(
        matches!(&item, ResponsesOutputItem::Opaque { kind, .. } if kind == "future_provider_item")
    );
    assert_eq!(item.native(), &native);
}
