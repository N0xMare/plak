use serde_json::json;

use super::*;

#[test]
fn replay_safety_treats_unclassified_tool_types_as_server_effects() {
    let client_tool = |tool: &Value| tool["type"] == "function";
    let classify =
        |body: Value| replay_safety(body.to_string().as_bytes(), &["model"], client_tool);
    assert_eq!(classify(json!({})), ReplaySafety::CostOnly);
    assert_eq!(
        classify(json!({
            "model": "m",
            "tools": [{"type": "function"}, {"type": "function"}],
            "plugins": [{"id": "web", "enabled": false}],
        })),
        ReplaySafety::CostOnly
    );
    for members in [
        json!({"tools": [{"type": "function"}, {"type": "code_interpreter"}]}),
        json!({"tools": [{"type": 7}]}),
        json!({"tools": [{"name": "f"}]}),
        json!({"tools": {"type": "function"}}),
        json!({"plugins": [{"id": "web"}]}),
        json!({"temperature": 0}),
        json!([]),
    ] {
        assert_eq!(
            classify(members.clone()),
            ReplaySafety::ServerEffect,
            "{members}"
        );
    }
}

#[test]
fn error_body_keeps_only_a_printable_code_and_prefers_code_over_type() {
    let facts = ProviderErrorFacts::from_error_body(
        br#"{"error":{"type":"invalid_request_error","code":"context_length_exceeded","message":"too long"}}"#,
    );
    assert_eq!(facts.code.as_deref(), Some("context_length_exceeded"));
    assert_eq!(
        facts.message.as_ref().map(SafeDiagnostic::as_str),
        Some("too long")
    );

    let smuggled = ProviderErrorFacts::from_error_body(
        br#"{"error":{"code":"has spaces and secrets","type":"overloaded_error"}}"#,
    );
    assert_eq!(smuggled.code.as_deref(), Some("overloaded_error"));

    assert_eq!(
        ProviderErrorFacts::from_error_body(b"upstream timed out"),
        ProviderErrorFacts::default()
    );
}
