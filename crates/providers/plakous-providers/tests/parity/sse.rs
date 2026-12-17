//! Scripted provider replies rendered in each wire grammar.

use std::fmt::Write as _;

use super::replies::Reply;
use serde_json::{Value, json};

impl Reply {
    /// Anthropic Messages events.
    pub fn messages(&self, model: &str) -> String {
        let mut events = vec![(
            "message_start",
            json!({"type":"message_start","message":{"id":"msg_parity","type":"message","role":"assistant","model":model,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":0}}}),
        )];
        let mut index = 0;
        let mut block =
            |events: &mut Vec<(&'static str, Value)>, start: Value, deltas: Vec<Value>| {
                events.push((
                    "content_block_start",
                    json!({"type":"content_block_start","index":index,"content_block":start}),
                ));
                for delta in deltas {
                    events.push((
                        "content_block_delta",
                        json!({"type":"content_block_delta","index":index,"delta":delta}),
                    ));
                }
                events.push((
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":index}),
                ));
                index += 1;
            };
        if self.reasoning {
            block(
                &mut events,
                json!({"type":"thinking","thinking":"","signature":""}),
                vec![
                    json!({"type":"thinking_delta","thinking":"parity reasoning"}),
                    json!({"type":"signature_delta","signature":"parity-signature"}),
                ],
            );
        }
        if let Some(text) = self.text {
            block(
                &mut events,
                json!({"type":"text","text":""}),
                vec![json!({"type":"text_delta","text":text})],
            );
        }
        for call in &self.calls {
            block(
                &mut events,
                json!({"type":"tool_use","id":call.id,"name":call.name,"input":{}}),
                vec![json!({"type":"input_json_delta","partial_json":call.arguments})],
            );
        }
        let stop = if self.calls.is_empty() {
            "end_turn"
        } else {
            "tool_use"
        };
        events.push((
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":5}}),
        ));
        events.push(("message_stop", json!({"type":"message_stop"})));
        let mut body = String::new();
        for (name, data) in events {
            let _ = write!(body, "event: {name}\ndata: {data}\n\n");
        }
        body
    }

    /// Chat Completions chunks, then usage and `[DONE]`.
    pub fn chat(&self, model: &str) -> String {
        let chunk = |choices: Value| json!({"id":"chat_parity","object":"chat.completion.chunk","created":1_787_623_695,"model":model,"choices":choices});
        let mut chunks = vec![chunk(
            json!([{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]),
        )];
        if self.reasoning {
            chunks.push(chunk(
                json!([{"index":0,"delta":{"reasoning_content":"parity reasoning"},"finish_reason":null}]),
            ));
        }
        if let Some(text) = self.text {
            chunks.push(chunk(
                json!([{"index":0,"delta":{"content":text},"finish_reason":null}]),
            ));
        }
        for (index, call) in self.calls.iter().enumerate() {
            chunks.push(chunk(json!([{"index":0,"delta":{"tool_calls":[{"index":index,"id":call.id,"type":"function","function":{"name":call.name,"arguments":call.arguments}}]},"finish_reason":null}])));
        }
        let finish = if self.calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        };
        chunks.push(chunk(
            json!([{"index":0,"delta":{},"finish_reason":finish}]),
        ));
        let mut usage = chunk(json!([]));
        usage["usage"] = json!({"prompt_tokens":12,"completion_tokens":5,"total_tokens":17});
        chunks.push(usage);
        let mut body = String::new();
        for chunk in chunks {
            let _ = write!(body, "data: {chunk}\n\n");
        }
        body.push_str("data: [DONE]\n\n");
        body
    }
}
