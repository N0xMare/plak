// Offline gateway v3 fixture for the Line object tests: OpenRouter Chat,
// Anthropic Messages and xAI Responses over relay frames with a synthetic
// upstream. Counters live in this service, so they survive Line object
// resets. No real credential or network is used.
const encoder = new TextEncoder();
const json = value => encoder.encode(JSON.stringify(value));
const instance = "00000000-0000-0000-0000-000000000001";
const binding = "11".repeat(32);
const caller = "offline-line-gateway";
const model = "vendor/model-v1";
const origin = "https://openrouter.ai/api/v1";
const counts = { facts: 0, reservations: 0, dispatches: 0, cancelled: 0, invalid: 0, prompts: [], toolResults: [],
    routes: [], models: [] };
// Each account's exact inference endpoint.
const inference = new Map([
    ["openrouter", origin + "/chat/completions"],
    ["anthropic", "https://api.anthropic.com/v1/messages"],
    ["xai-api", "https://api.x.ai/v1/responses"],
]);
const reservations = new Map();
const streams = new Set();
let nextId = 0;

function frame(kind, payload) {
    const bytes = new Uint8Array(5 + payload.length);
    bytes[0] = kind;
    new DataView(bytes.buffer).setUint32(1, payload.length);
    bytes.set(payload, 5);
    return bytes;
}

function dataFrame(seq, offset, bytes) {
    const payload = new Uint8Array(16 + bytes.length);
    const view = new DataView(payload.buffer);
    view.setBigUint64(0, BigInt(seq));
    view.setBigUint64(8, BigInt(offset));
    payload.set(bytes, 16);
    return frame(2, payload);
}

const catalogs = new Map([
    [origin + "/models", {
        data: [{ id: model, canonical_slug: model, context_length: 8192,
            supported_parameters: ["tools", "tool_choice"] }], links: {}, total_count: 1,
    }],
    [origin + "/models/vendor/model-v1/endpoints", {
        data: { id: model, endpoints: [{ tag: "provider/model-v1", provider_name: "Provider",
            context_length: 8192, max_completion_tokens: 8192,
            supported_parameters: ["tools", "tool_choice", "max_tokens"] }] },
    }],
]);

function facts(account) {
    return {
        account, instance, observed_at_unix_ms: Date.now(),
        credential: { status: "ready", generation: 1, access_expires_at_unix_ms: null, selection_epoch_digest: null },
        identity: { account_binding: binding, credential_authority: "22".repeat(32), email: null, plan: null },
        wire_identity: { key_binding: "33".repeat(32) },
        profile: null, key: { source: "environment", fingerprint: "44".repeat(32), env_var: null },
    };
}

function chunks(text) {
    const event = extra => "data: " + JSON.stringify({ id: "chat-exact", object: "chat.completion.chunk",
        created: 1, model, ...extra }) + "\n\n";
    return [
        event({ choices: [{ index: 0, delta: { role: "assistant", content: text.slice(0, 4) }, finish_reason: null }] }),
        event({ choices: [{ index: 0, delta: { content: text.slice(4) }, finish_reason: null }] }),
        event({ choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }),
        event({ choices: [], usage: { prompt_tokens: 8, completion_tokens: 4, total_tokens: 12 } }),
        "data: [DONE]\n\n",
    ];
}

// A `run:` prompt asks for one shell tool call; the tool's result is echoed.
function toolChunks(command) {
    const event = extra => "data: " + JSON.stringify({ id: "chat-tool", object: "chat.completion.chunk",
        created: 1, model, ...extra }) + "\n\n";
    return [
        event({ choices: [{ index: 0, delta: { role: "assistant", tool_calls: [{ index: 0,
            id: "call_" + (++nextId), type: "function",
            function: { name: "shell", arguments: JSON.stringify({ command }) } }] }, finish_reason: null }] }),
        event({ choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }] }),
        event({ choices: [], usage: { prompt_tokens: 8, completion_tokens: 4, total_tokens: 12 } }),
        "data: [DONE]\n\n",
    ];
}

// One Anthropic Messages stream whose text arrives in two deltas.
function messagesEvents(model, text) {
    const event = (type, body) => `event: ${type}\ndata: ${JSON.stringify({ type, ...body })}\n\n`;
    const delta = part => event("content_block_delta", { index: 0, delta: { type: "text_delta", text: part } });
    return [
        event("message_start", { message: { id: "msg_fixture", type: "message", role: "assistant", model,
            content: [], stop_reason: null, usage: { input_tokens: 8, output_tokens: 0 } } }),
        event("content_block_start", { index: 0, content_block: { type: "text", text: "" } }),
        delta(text.slice(0, 4)),
        delta(text.slice(4)),
        event("content_block_stop", { index: 0 }),
        event("message_delta", { delta: { stop_reason: "end_turn", stop_sequence: null }, usage: { output_tokens: 4 } }),
        event("message_stop", {}),
    ];
}

// One xAI Responses stream whose text arrives in two deltas.
function responsesEvents(model, text) {
    const message = { type: "message", id: "msg_fixture", status: "completed", role: "assistant",
        content: [{ type: "output_text", text, annotations: [] }] };
    const part = { output_index: 0, content_index: 0, item_id: message.id };
    return [
        { type: "response.created", response: { id: "resp_fixture", object: "response", status: "in_progress", model } },
        { type: "response.output_item.added", output_index: 0, item: { ...message, status: "in_progress", content: [] } },
        { type: "response.content_part.added", ...part, part: { type: "output_text", text: "", annotations: [] } },
        { type: "response.output_text.delta", ...part, delta: text.slice(0, 4) },
        { type: "response.output_text.delta", ...part, delta: text.slice(4) },
        { type: "response.output_text.done", ...part, text },
        { type: "response.content_part.done", ...part, part: message.content[0] },
        { type: "response.output_item.done", output_index: 0, item: message },
        { type: "response.completed", response: { id: "resp_fixture", object: "response", status: "completed", model,
            output: [message], usage: { input_tokens: 8, output_tokens: 4, total_tokens: 12 } } },
    ].map((event, index) => "data: " + JSON.stringify({ ...event, sequence_number: index }) + "\n\n");
}

// The last user message's text in a Chat, Messages or Responses request.
function userText(request) {
    const users = (request.messages ?? request.input ?? []).filter(item => item.role === "user");
    const content = users.at(-1)?.content;
    return typeof content === "string" ? content : content?.map(part => part.text).join("");
}

function response(status, media, parts, stall) {
    const frames = [frame(1, json({ status, headers: [
        ["content-type", btoa(media)], ["x-request-id", btoa("req-fixture")], ["request-id", btoa("req-fixture")],
    ] }))];
    let seq = 0;
    let offset = 0;
    for (const part of parts) {
        const bytes = encoder.encode(part);
        frames.push(dataFrame(seq++, offset, bytes));
        offset += bytes.length;
    }
    if (!stall) frames.push(frame(4, json({ outcome: "complete" })));
    let release;
    const stream = new ReadableStream({
        async pull(controller) {
            const bytes = frames.shift();
            if (bytes) {
                controller.enqueue(bytes);
                await new Promise(resolve => setTimeout(resolve, 2));
            } else if (stall) {
                streams.add(stream);
                await new Promise(resolve => { release = resolve; setTimeout(resolve, 60_000); });
            } else {
                controller.close();
            }
        },
        cancel() { streams.delete(stream); release?.(); },
    });
    return new Response(stream, { headers: { "content-type": "application/vnd.plak.relay-frames" } });
}

function invalid(reason) {
    counts.invalid++;
    console.error("line gateway fixture declined: " + reason);
    return new Response("unexpected gateway fixture request", { status: 400 });
}

export default {
    async fetch(request) {
        const url = new URL(request.url);
        if (url.origin !== "http://gateway.invalid" || request.headers.get("plak-gateway-key") !== caller) {
            return new Response(null, { status: 403 });
        }
        if (request.method === "GET" && url.pathname === "/versions") {
            return Response.json({ versions: [2, 3], instance });
        }
        if (request.method === "GET" && url.pathname === "/fixture-counts") {
            return Response.json({ ...counts, open: streams.size });
        }
        if (request.method !== "POST") return invalid("method");
        if (url.pathname === "/v3/facts") {
            const { accounts } = await request.json();
            counts.facts++;
            if (accounts.length !== 1 || !inference.has(accounts[0])) return invalid("facts account");
            return Response.json({ facts: accounts.map(facts) });
        }
        if (url.pathname === "/v3/reserve") {
            const { account, operation, attempt } = await request.json();
            const id = "00000000-0000-4000-8000-" + String(++nextId).padStart(12, "0");
            counts.reservations++;
            reservations.set(id, { account, operation, attempt });
            return Response.json({ instance, id });
        }
        if (url.pathname === "/v3/cancel") {
            const token = await request.json();
            if (token.instance !== instance || !reservations.delete(token.id)) return invalid("cancel identity");
            counts.cancelled++;
            return Response.json("claimed");
        }
        if (url.pathname !== "/v3/relay") return invalid("path " + url.pathname);
        const bytes = await request.arrayBuffer();
        const size = new DataView(bytes).getUint32(0);
        const decoder = new TextDecoder();
        const envelope = JSON.parse(decoder.decode(bytes.slice(4, 4 + size)));
        const body = decoder.decode(bytes.slice(4 + size));
        if (!inference.has(envelope.account) || envelope.expected.account_binding !== binding) {
            return invalid("custody envelope");
        }
        if (envelope.method === "GET" && envelope.account === "openrouter") {
            const catalog = catalogs.get(envelope.url);
            if (!catalog) return invalid("catalog " + envelope.url);
            return response(200, "application/json", [JSON.stringify(catalog)], false);
        }
        const [seenInstance, id] = (request.headers.get("plak-gateway-transmission") || "").split(".");
        const reserved = reservations.get(id);
        if (seenInstance !== instance || !reserved || reserved.operation !== envelope.operation) {
            return invalid("relay reservation");
        }
        if (envelope.url !== inference.get(envelope.account)) return invalid("inference url");
        const selected = JSON.parse(body);
        if (envelope.account !== "openrouter") {
            const text = userText(selected);
            if (selected.stream !== true || typeof selected.model !== "string" || typeof text !== "string") {
                return invalid(envelope.account + " lowering");
            }
            if (envelope.account === "xai-api" && selected.store !== false) return invalid("xai storage");
            counts.dispatches++;
            counts.prompts.push(text);
            counts.routes.push(envelope.account);
            counts.models.push(selected.model);
            reservations.delete(id);
            return envelope.account === "anthropic"
                ? response(200, "text/event-stream", messagesEvents(selected.model, "echo " + text), false)
                : response(200, "text/event-stream", responsesEvents(selected.model, "echo " + text), false);
        }
        const users = selected.messages.filter(message => message.role === "user");
        const prompt = users.at(-1)?.content;
        const text = typeof prompt === "string" ? prompt : prompt?.map(part => part.text).join("");
        if (selected.model !== model || selected.stream !== true || selected.provider?.zdr !== true) {
            return invalid("chat lowering");
        }
        counts.dispatches++;
        counts.prompts.push(text);
        const last = selected.messages.at(-1);
        if (last?.role === "tool") {
            counts.toolResults.push(typeof last.content === "string" ? last.content
                : last.content?.map(part => part.text).join(""));
            reservations.delete(id);
            return response(200, "text/event-stream", chunks("tool done"), false);
        }
        if (text.startsWith("run:")) {
            reservations.delete(id);
            return response(200, "text/event-stream", toolChunks(text.slice(4).trim()), false);
        }
        if (text.startsWith("stall")) {
            return response(200, "text/event-stream", chunks("streaming...").slice(0, 1), true);
        }
        reservations.delete(id);
        return response(200, "text/event-stream", chunks("echo " + text), false);
    },
};
