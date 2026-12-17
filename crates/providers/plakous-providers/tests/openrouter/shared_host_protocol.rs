//! `OpenRouter` Responses lowering and sparse terminal projection.
#[path = "../responses/fixture.rs"]
mod fixture;
use plakous_model::ContentBlock;
use plakous_providers::routes::openrouter::RESPONSES;
use serde_json::json;
type TestResult = Result<(), Box<dyn std::error::Error>>;
const SPARSE: &str = concat!(
    include_str!("../../fixtures/openrouter/responses-basic-usage-sparse.sse"),
    "\n"
);
const MODEL: &str = "openai/o4-mini";

#[test]
fn gateway_managed_lowering_makes_no_endpoint_or_provider_claim() -> TestResult {
    let (body, _) = fixture::bind(&RESPONSES, MODEL)?;
    assert_eq!(
        body,
        json!({
            "model": MODEL,
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "Route exactly once."}]
            }],
            "stream": true,
            "store": false,
            "max_output_tokens": 128,
        })
    );
    Ok(())
}

#[test]
fn sparse_terminal_uses_prepared_model_and_completed_items() -> TestResult {
    let response = fixture::decode(&RESPONSES, MODEL, SPARSE)?;
    assert_eq!(response.response_id(), Some("resp_exact"));
    assert_eq!(
        response.actual_model().map(plakous_model::ModelId::as_str),
        Some(MODEL)
    );
    assert_eq!(response.output().len(), 1);
    assert!(
        matches!(response.output()[0].blocks(), [ContentBlock::Text(text), ..] if text.text() == "Hello")
    );
    let usage = response.usage().ok_or("missing sparse usage")?;
    assert_eq!((usage.input_tokens(), usage.output_tokens()), (3, 2));
    Ok(())
}

#[test]
fn sparse_stream_requires_a_consistent_terminal_and_completed_item() {
    for stream in [
        SPARSE.replace(
            "\"status\":\"in_progress\"",
            "\"status\":\"in_progress\",\"model\":\"foreign/model\"",
        ),
        SPARSE.replace("\"usage\":", "\"model\":\"foreign/model\",\"usage\":"),
        SPARSE.replace(
            "\"id\":\"resp_exact\"",
            "\"id\":\"resp_exact\",\"id\":\"other\"",
        ),
        SPARSE.replace("response.output_item.done", "response.output_item.future"),
        SPARSE.replace("response.done", "response.future"),
        SPARSE.replace("\"output_index\":0", "\"output_index\":1"),
        format!("data: [DONE]\n\n{SPARSE}"),
    ] {
        assert!(fixture::decode(&RESPONSES, MODEL, &stream).is_err());
    }
}
