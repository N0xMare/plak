const encoder = new TextEncoder();
const json = value => encoder.encode(JSON.stringify(value));
const instance = "00000000-0000-0000-0000-000000000001";
const binding = "11".repeat(32);
const providerModel = "vendor/model-v1:free";
const anthropic = "claude-sonnet-5";
const xai = "grok-4.6";
const openai = "gpt-5.6-luna";
const routerOrigin = "https://openrouter.ai/api/v1";
const compatUrl = "https://compat.invalid/configured/v1/chat/completions";
const counts = { completed: 0, refused: 0, cancelled: 0, deadline: 0, wrongUrl: 0, invalid: 0 };
const reservations = new Map();
let nextId = 0;

export function frame(kind, payload) {
    const bytes = new Uint8Array(5 + payload.length);
    bytes[0] = kind;
    new DataView(bytes.buffer).setUint32(1, payload.length);
    bytes.set(payload, 5);
    return bytes;
}

export function dataFrame(seq, offset, bytes) {
    const payload = new Uint8Array(16 + bytes.length);
    const view = new DataView(payload.buffer);
    view.setBigUint64(0, BigInt(seq));
    view.setBigUint64(8, BigInt(offset));
    payload.set(bytes, 16);
    return frame(2, payload);
}

const routes = new Map([
    ["https://api.anthropic.com/v1/messages", ["anthropic-api", "messages", anthropic]],
    [compatUrl, ["openai-compat", "chat", "fixture-chat"]],
    [routerOrigin + "/chat/completions", ["openrouter", "chat", providerModel]],
    [routerOrigin + "/messages", ["openrouter", "messages", providerModel]],
    [routerOrigin + "/responses", ["openrouter", "responses", providerModel]],
    ["https://api.x.ai/v1/responses", ["xai-api", "responses", xai]],
    ["https://api.openai.com/v1/responses", ["openai-api", "responses", openai]],
]);

const catalogs = new Map([
    ["https://api.anthropic.com/v1/models?limit=1000", ["anthropic-api", {
        data: [{ id: anthropic }], has_more: true, last_id: anthropic,
    }]],
    ["https://api.anthropic.com/v1/models?limit=1000&after_id=" + anthropic, ["anthropic-api", {
        data: [{ id: "claude-sonnet-4-6" }], has_more: false,
    }]],
    ["https://api.x.ai/v1/models", ["xai-api", { data: [{ id: xai, created: 1 }] }]],
    [routerOrigin + "/models", ["openrouter", {
        data: [{ id: providerModel, canonical_slug: providerModel, context_length: 4096,
            supported_parameters: ["tools", "tool_choice"] }], links: {}, total_count: 1,
    }]],
    [routerOrigin + "/models/vendor/model-v1%3Afree/endpoints", ["openrouter", {
        data: { id: providerModel, endpoints: [{ tag: "provider/model-v1", provider_name: "Provider",
            supported_parameters: ["tools", "tool_choice"] }] },
    }]],
]);

function facts(account) {
    return {
        account, instance, observed_at_unix_ms: Date.now(),
        credential: { status: "ready", generation: 1, access_expires_at_unix_ms: null, selection_epoch_digest: null },
        identity: { account_binding: binding, credential_authority: "22".repeat(32), email: null, plan: null },
        wire_identity: account === "openai-compat" ? { configured_post_binding: "fixture-chat-pin" }
            : { key_binding: "33".repeat(32) },
        profile: null, key: { source: "environment", fingerprint: "44".repeat(32), env_var: null },
    };
}

function stream(wire, model) {
    const event = (value, named = false) =>
        (named ? "event: " + value.type + "\n" : "") + "data: " + JSON.stringify(value) + "\n\n";
    if (wire === "chat") {
        const chunk = extra => event({ id: "chat-exact", object: "chat.completion.chunk",
            created: 1, model, ...extra });
        return [
            chunk({ choices: [{ index: 0, delta: { role: "assistant", content: "café" }, finish_reason: null }] }),
            chunk({ choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }),
            chunk({ choices: [], usage: { prompt_tokens: 8, completion_tokens: 4, total_tokens: 12 } }),
            "data: [DONE]\n\n",
        ];
    }
    if (wire === "messages") {
        return [
            { type: "message_start", message: { id: "msg-exact", type: "message", role: "assistant",
                model, content: [], stop_reason: null, stop_sequence: null,
                usage: { input_tokens: 8, output_tokens: 0 } } },
            { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
            { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "café" } },
            { type: "content_block_stop", index: 0 },
            { type: "message_delta", delta: { stop_reason: "end_turn", stop_sequence: null }, usage: { output_tokens: 4 } },
            { type: "message_stop" },
        ].map(value => event(value, true));
    }
    const head = { id: "resp-exact", object: "response", model };
    const router = model === providerModel;
    const part = { type: "output_text", text: model === openai ? "first café" : "café",
        ...(router ? { annotations: [] } : {}) };
    const message = { type: "message", id: "msg-exact", role: "assistant", status: "completed", content: [part] };
    const content = { output_index: 0, content_index: 0, ...(router ? { item_id: message.id } : {}) };
    const events = [
        { type: "response.created", response: { ...head, status: "in_progress", output: [] } },
        { type: "response.output_item.added", output_index: 0, item: { ...message, status: "in_progress", content: [] } },
        { type: "response.content_part.added", ...content, part: { ...part, text: "" } },
        { type: router ? "response.content_part.delta" : "response.output_text.delta", ...content, delta: part.text },
        { type: "response.output_text.done", ...content, text: part.text },
        { type: "response.content_part.done", ...content, part },
        { type: "response.output_item.done", output_index: 0, item: message },
        { type: router ? "response.done" : "response.completed",
            response: { ...head, status: "completed", output: [message], error: null, incomplete_details: null,
                usage: { input_tokens: 8, output_tokens: 4, total_tokens: 12 } } },
    ].map((value, sequence_number) => event({ ...value, sequence_number }));
    if (router) events.push("data: [DONE]\n\n");
    return events;
}

function response(status, media, chunks, stall) {
    const frames = [frame(1, json({ status, headers: [
        ["content-type", btoa(media)], ["x-request-id", btoa("req-fixture")],
        ["request-id", btoa("req-fixture")],
        ["x-should-retry", btoa("false")],
    ] }))];
    let seq = 0, offset = 0;
    for (const chunk of chunks) {
        const bytes = encoder.encode(chunk);
        const split = bytes.indexOf(0xc3) + 1;
        for (const part of split ? [bytes.subarray(0, split), bytes.subarray(split)] : [bytes]) {
            frames.push(dataFrame(seq++, offset, part));
            offset += part.length;
        }
    }
    if (!stall) frames.push(frame(4, json({ outcome: "complete" })));
    let pending;
    return new Response(new ReadableStream({
        async pull(controller) {
            const bytes = frames.shift();
            if (bytes) {
                controller.enqueue(bytes);
                await new Promise(resolve => setTimeout(resolve, 1));
            } else if (stall) {
                await new Promise(resolve => {
                    const timer = setTimeout(resolve, 5000);
                    pending = () => { clearTimeout(timer); resolve(); };
                });
            } else {
                controller.close();
            }
        },
        cancel() { pending?.(); },
    }), { headers: { "content-type": "application/vnd.plak.relay-frames" } });
}

export async function providerFixture(request, url, envelope, body) {
    const invalid = (reason) => {
        counts.invalid++;
        console.error("provider fixture declined: " + reason);
        return new Response("unexpected provider fixture request", { status: 400 });
    };
    if (request.method === "GET" && url.pathname === "/fixture-counts") return Response.json(counts);
    if (request.method !== "POST") return invalid("gateway method");
    if (url.pathname === "/v3/facts") {
        const { accounts } = await request.json();
        if (accounts.length !== 1 || !["anthropic-api", "openai-api", "openai-compat", "openrouter", "xai-api"].includes(accounts[0])) {
            return invalid("facts account");
        }
        return Response.json({ facts: accounts.map(facts) });
    }
    if (url.pathname === "/v3/reserve") {
        const { account, operation, attempt, relay_scope } = await request.json();
        if (!/^[a-f0-9]{64}$/.test(relay_scope)) return invalid("reservation scope");
        const id = "00000000-0000-4000-8000-" + String(++nextId).padStart(12, "0");
        reservations.set(id, { account, operation, attempt, stalled: false });
        return Response.json({ instance, id });
    }
    if (url.pathname === "/v3/cancel") {
        const token = await request.json();
        if (token.instance !== instance || !reservations.get(token.id)?.stalled) return invalid("cancellation identity");
        const reserved = reservations.get(token.id);
        reservations.delete(token.id);
        if (reserved.stalled === "cancel this stream") counts.cancelled++;
        return Response.json("claimed");
    }
    if (url.pathname !== "/v3/relay") return invalid("gateway path " + url.pathname);
    const { account, expected, headers, method } = envelope;
    const credential = account === "anthropic-api" ? "x-api-key" : "authorization";
    const fields = headers.filter(([name, field]) => field === null || ["authorization", "x-api-key"].includes(name));
    if (expected.account_binding !== binding || expected.generation !== 1 ||
        JSON.stringify(fields) !== JSON.stringify([[credential, null]]) ||
        envelope.body_len !== encoder.encode(body).length) return invalid("custody envelope");
    if (method === "GET") {
        const catalog = catalogs.get(envelope.url);
        if (!catalog || catalog[0] !== account || body !== "") return invalid("exact catalog binding");
        return response(200, "application/json", [JSON.stringify(catalog[1])], false);
    }
    if (method !== "POST") return invalid("upstream method");
    const [seenInstance, id] = (request.headers.get("plak-gateway-transmission") || "").split(".");
    const reserved = reservations.get(id);
    if (seenInstance !== instance || !reserved || reserved.account !== account ||
        reserved.operation !== envelope.operation || reserved.attempt !== envelope.attempt) return invalid("relay reservation");
    if (account === "openai-compat" && envelope.url === "https://compat.invalid/foreign/v1/chat/completions") {
        reservations.delete(id);
        counts.wrongUrl++;
        return Response.json({ gateway_error: { code: "upstream_not_pinned" } }, {
            status: 422, headers: { "plak-gateway-error": "upstream_not_pinned" },
        });
    }
    const route = routes.get(envelope.url);
    if (!route || route[0] !== account) return invalid("exact inference binding");
    const [, wire, model] = route;
    const selected = JSON.parse(body);
    const user = (selected.input || selected.messages || []).find(item => item.role === "user");
    const prompt = typeof user?.content === "string" ? user.content : user?.content?.map(part => part.text).join("");
    if (selected.model !== model || selected.stream !== true ||
        (selected.max_completion_tokens ?? selected.max_tokens ?? selected.max_output_tokens) !==
            (model === openai ? 128 : 64) ||
        (wire === "responses" && selected.store !== false) ||
        (account === "openrouter" && (selected.provider?.data_collection !== "deny" || selected.provider?.zdr !== true
            || selected.provider?.allow_fallbacks !== false))) {
        return invalid(account + " " + wire + " lowering");
    }
    if (prompt === "refuse credential") {
        reservations.delete(id);
        counts.refused++;
        return response(401, "application/json", [
            JSON.stringify({ type: "error", error: { type: "authentication_error", code: 401,
                ...(account === "xai-api" ? { message: "fixture refusal" } : {}) } }),
        ], false);
    }
    const events = stream(wire, model);
    if (prompt === "cancel this stream" || prompt === "time out this stream") {
        reserved.stalled = prompt;
        if (prompt === "time out this stream") counts.deadline++;
        return response(200, "text/event-stream", events.slice(0, { chat: 1, messages: 3, responses: 4 }[wire]), true);
    }
    if (prompt !== (model === openai ? "first question" : "complete normally")) return invalid("prompt lowering");
    reservations.delete(id);
    counts.completed++;
    return response(200, "text/event-stream", events, false);
}
