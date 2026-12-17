//! Credential-free `OpenAI` Platform Responses codec/projector evidence.

use plakous_model::ContentBlock;
use plakous_providers::routes::openai_api::OPENAI_API;
use std::error::Error;
#[path = "../../responses/fixture.rs"]
mod fixture;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const MODEL: &str = "gpt-5.6-sol";

#[test]
fn platform_codec_projects_exact_terminal_without_dispatch() -> TestResult {
    let native = serde_json::json!({
        "id": "resp_platform_golden",
        "object": "response",
        "status": "completed",
        "model": MODEL,
        "output": [{
            "id": "msg_platform_golden",
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "codec ok"}]
        }],
        "usage": {
            "input_tokens": 11,
            "output_tokens": 3,
            "total_tokens": 14,
            "input_tokens_details": {"cached_tokens": 2},
            "output_tokens_details": {"reasoning_tokens": 1}
        }
    });
    let stream = format!(
        concat!(
            "data: {{\"type\":\"response.created\",\"sequence_number\":0,\"response\":{{\"id\":\"resp_platform_golden\",\"object\":\"response\",\"status\":\"in_progress\",\"model\":\"{}\"}}}}\n\n",
            "data: {{\"type\":\"response.output_item.added\",\"sequence_number\":1,\"output_index\":0,\"item\":{{\"id\":\"msg_platform_golden\",\"type\":\"message\",\"status\":\"in_progress\",\"role\":\"assistant\",\"content\":[]}}}}\n\n",
            "data: {{\"type\":\"response.content_part.added\",\"sequence_number\":2,\"output_index\":0,\"content_index\":0,\"part\":{{\"type\":\"output_text\",\"text\":\"\"}}}}\n\n",
            "data: {{\"type\":\"response.output_text.delta\",\"sequence_number\":3,\"output_index\":0,\"content_index\":0,\"delta\":\"codec ok\"}}\n\n",
            "data: {{\"type\":\"response.output_text.done\",\"sequence_number\":4,\"output_index\":0,\"content_index\":0,\"text\":\"codec ok\"}}\n\n",
            "data: {{\"type\":\"response.content_part.done\",\"sequence_number\":5,\"output_index\":0,\"content_index\":0,\"part\":{{\"type\":\"output_text\",\"text\":\"codec ok\"}}}}\n\n",
            "data: {{\"type\":\"response.output_item.done\",\"sequence_number\":6,\"output_index\":0,\"item\":{{\"id\":\"msg_platform_golden\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"codec ok\"}}]}}}}\n\n",
            "data: {{\"type\":\"response.completed\",\"sequence_number\":7,\"response\":{}}}\n\n"
        ),
        MODEL, native
    );
    let response = fixture::decode(&OPENAI_API, MODEL, &stream)?;
    assert_eq!(
        response.actual_model().map(plakous_model::ModelId::as_str),
        Some(MODEL)
    );
    assert_eq!(response.response_id(), Some("resp_platform_golden"));
    assert!(
        matches!(response.output()[0].blocks(), [ContentBlock::Text(text), ..] if text.text() == "codec ok")
    );
    assert_eq!(replay(&response)?, native["output"][0]);
    let usage = response.usage().ok_or("OpenAI golden omitted usage")?;
    assert_eq!((usage.input_tokens(), usage.output_tokens()), (11, 3));
    assert_eq!(
        (usage.cached_input_tokens(), usage.reasoning_tokens()),
        (2, 1)
    );
    let wrong = stream
        .replace(MODEL, "foreign-model")
        .replacen("foreign-model", MODEL, 1);
    assert!(fixture::decode(&OPENAI_API, MODEL, &wrong).is_err());
    Ok(())
}

fn replay(response: &plakous_model::ModelResponse) -> TestResult<serde_json::Value> {
    let envelope = match response.output()[0].blocks().last() {
        Some(ContentBlock::Opaque(item)) => item.replay(),
        Some(ContentBlock::Reasoning(item)) => item.replay().ok_or("missing reasoning replay")?,
        _ => return Err("missing native replay".into()),
    };
    Ok(serde_json::from_str(envelope.payload().get())?)
}

const STREAMED_CIPHERTEXT: &str = "synthetic-streamed-ciphertext";
const TERMINAL_CIPHERTEXT: &str = "synthetic-terminal-ciphertext";

fn sse_event(value: &serde_json::Value) -> String {
    let mut out = format!("data: {value}");
    out.push('\n');
    out.push('\n');
    out
}

fn reasoning_item(ciphertext: &str, summary: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "id": "rs_fixture",
        "type": "reasoning",
        "status": "completed",
        "summary": summary,
        "encrypted_content": ciphertext
    })
}

fn platform_reasoning_stream(terminal_item: &serde_json::Value) -> String {
    let created = serde_json::json!({
        "type": "response.created",
        "sequence_number": 0,
        "response": {
            "id": "resp_reencrypt",
            "object": "response",
            "status": "in_progress",
            "model": MODEL
        }
    });
    let added = serde_json::json!({
        "type": "response.output_item.added",
        "sequence_number": 1,
        "output_index": 0,
        "item": {
            "id": "rs_fixture",
            "type": "reasoning",
            "summary": [],
            "encrypted_content": STREAMED_CIPHERTEXT
        }
    });
    let done = serde_json::json!({
        "type": "response.output_item.done",
        "sequence_number": 2,
        "output_index": 0,
        "item": reasoning_item(STREAMED_CIPHERTEXT, &serde_json::json!([]))
    });
    let completed = serde_json::json!({
        "type": "response.completed",
        "sequence_number": 3,
        "response": {
            "id": "resp_reencrypt",
            "object": "response",
            "status": "completed",
            "model": MODEL,
            "output": [terminal_item],
            "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
        }
    });
    [created, added, done, completed]
        .iter()
        .map(sse_event)
        .collect()
}

#[test]
fn platform_stream_keeps_terminal_reasoning_ciphertext_when_only_that_field_changes() -> TestResult
{
    let stream =
        platform_reasoning_stream(&reasoning_item(TERMINAL_CIPHERTEXT, &serde_json::json!([])));
    let response = fixture::decode(&OPENAI_API, MODEL, &stream)?;
    assert_eq!(replay(&response)?["encrypted_content"], TERMINAL_CIPHERTEXT);
    Ok(())
}

#[test]
fn platform_stream_rejects_reasoning_terminal_that_changes_another_field() {
    let terminal = reasoning_item(
        TERMINAL_CIPHERTEXT,
        &serde_json::json!([{"type":"summary_text", "text":"changed"}]),
    );
    assert!(fixture::decode(&OPENAI_API, MODEL, &platform_reasoning_stream(&terminal)).is_err());
}
