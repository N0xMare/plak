//! Scripted provider replies rendered in each wire grammar.

use std::fmt::Write as _;

use serde_json::{Value, json};

/// One function call in a reply.
#[derive(Clone, Debug)]
pub struct Call {
    /// Provider call id.
    pub id: &'static str,
    /// Tool name.
    pub name: &'static str,
    /// Raw JSON arguments.
    pub arguments: &'static str,
}

impl Call {
    /// A function call.
    pub const fn function(id: &'static str, name: &'static str, arguments: &'static str) -> Self {
        Self {
            id,
            name,
            arguments,
        }
    }
}

/// One scripted assistant reply.
#[derive(Clone, Debug, Default)]
pub struct Reply {
    /// Visible text, when any.
    pub text: Option<&'static str>,
    /// Whether the reply opens with replayable reasoning.
    pub reasoning: bool,
    /// Function calls after the text.
    pub calls: Vec<Call>,
}

impl Reply {
    /// A plain text reply.
    pub fn text(text: &'static str) -> Self {
        Self {
            text: Some(text),
            ..Self::default()
        }
    }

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

    /// `OpenAI` Responses events, numbered from zero.
    pub fn responses(&self, model: &str) -> String {
        let mut events = vec![
            json!({"type":"response.created","response":{"id":"resp_parity","object":"response","status":"in_progress","model":model,"output":[]}}),
        ];
        let mut output = Vec::new();
        if self.reasoning {
            let index = output.len();
            let item = json!({"type":"reasoning","id":"rs_parity","status":"completed","summary":[],"encrypted_content":"parity-ciphertext"});
            events.push(json!({"type":"response.output_item.added","output_index":index,"item":{"type":"reasoning","id":"rs_parity","status":"in_progress","summary":[]}}));
            events
                .push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
            output.push(item);
        }
        if let Some(text) = self.text {
            let index = output.len();
            let part = json!({"type":"output_text","text":text,"annotations":[]});
            let item = json!({"type":"message","id":"msg_parity","status":"completed","role":"assistant","content":[part]});
            events.push(json!({"type":"response.output_item.added","output_index":index,"item":{"type":"message","id":"msg_parity","status":"in_progress","role":"assistant","content":[]}}));
            events.push(json!({"type":"response.content_part.added","output_index":index,"item_id":"msg_parity","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}));
            events.push(json!({"type":"response.output_text.delta","output_index":index,"item_id":"msg_parity","content_index":0,"delta":text}));
            events.push(json!({"type":"response.output_text.done","output_index":index,"item_id":"msg_parity","content_index":0,"text":text}));
            events.push(json!({"type":"response.content_part.done","output_index":index,"item_id":"msg_parity","content_index":0,"part":part}));
            events
                .push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
            output.push(item);
        }
        for (ordinal, call) in self.calls.iter().enumerate() {
            let index = output.len();
            let id = format!("fc_parity_{ordinal}");
            let item = json!({"type":"function_call","id":id,"status":"completed","call_id":call.id,"name":call.name,"arguments":call.arguments});
            events.push(json!({"type":"response.output_item.added","output_index":index,"item":{"type":"function_call","id":id,"status":"in_progress","call_id":call.id,"name":call.name,"arguments":""}}));
            events.push(json!({"type":"response.function_call_arguments.delta","output_index":index,"item_id":id,"delta":call.arguments}));
            events.push(json!({"type":"response.function_call_arguments.done","output_index":index,"item_id":id,"arguments":call.arguments}));
            events
                .push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
            output.push(item);
        }
        events.push(json!({"type":"response.completed","response":{"id":"resp_parity","object":"response","status":"completed","model":model,"output":output,"usage":{"input_tokens":12,"output_tokens":5,"total_tokens":17}}}));
        let mut body = String::new();
        for (sequence, mut event) in events.into_iter().enumerate() {
            event["sequence_number"] = json!(sequence);
            let _ = write!(body, "data: {event}\n\n");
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
