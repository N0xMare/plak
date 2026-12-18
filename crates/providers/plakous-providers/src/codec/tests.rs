use serde_json::json;

use super::*;

#[test]
fn replay_safety_treats_unclassified_tool_types_as_server_effects() {
    let classify = |members: Value| {
        let Value::Object(members) = members else {
            panic!("members are an object");
        };
        replay_safety(&members, &["model"], typed_client_tool)
    };
    assert_eq!(classify(json!({})), ReplaySafety::CostOnly);
    assert_eq!(
        classify(json!({
            "model": "m",
            "tools": [{"type": "custom"}, {"type": "function"}],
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

#[test]
fn tool_calls_assemble_interleaved_fragments_per_index() {
    let mut calls = ToolCallAssembler::default();
    calls.start(3, "b".into(), "second".into()).unwrap();
    calls.start(1, "a".into(), "first".into()).unwrap();
    calls.append(1, "{\"x\":").unwrap();
    calls.append(3, "{}").unwrap();
    calls.append(1, "1}").unwrap();
    assert!(calls.start(1, "again".into(), "first".into()).is_err());
    assert!(calls.append(2, "{}").is_err());

    let first = calls.finish(1).unwrap();
    assert_eq!(
        first.arguments().unwrap(),
        json!({"x": 1}).as_object().unwrap().clone()
    );
    assert!(!calls.is_open(1));
    let rest = calls.drain();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].name, "second");

    let empty = AssembledToolCall {
        id: "c".into(),
        name: "n".into(),
        input: " ".into(),
    };
    assert!(empty.arguments().unwrap().is_empty());
    let array = AssembledToolCall {
        input: "[1]".into(),
        ..empty
    };
    assert!(array.arguments().is_err());
}
