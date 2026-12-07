// Offline gateway v3 fixture for the Line object tests: OpenRouter Chat,
// Anthropic Messages, xAI Responses and the Claude, Codex and SuperGrok
// subscription routes over relay frames with a synthetic upstream. Counters live in this service, so they survive Line object
// resets. No real credential or network is used.
const encoder = new TextEncoder();
const json = value => encoder.encode(JSON.stringify(value));
const instance = "00000000-0000-0000-0000-000000000001";
const binding = "11".repeat(32);
const caller = "offline-line-gateway";
const model = "vendor/model-v1";
const origin = "https://openrouter.ai/api/v1";
const counts = { facts: 0, refreshes: 0, reservations: 0, dispatches: 0, cancelled: 0, invalid: 0, prompts: [], toolResults: [],
    routes: [], models: [] };
// Each account's exact inference endpoint.
const inference = new Map([
    ["openrouter", origin + "/chat/completions"],
    ["anthropic", "https://api.anthropic.com/v1/messages"],
    ["xai-api", "https://api.x.ai/v1/responses"],
    ["claude", "https://api.anthropic.com/v1/messages?beta=true"],
    ["codex", "https://chatgpt.com/backend-api/codex/responses"],
    ["grok", "https://cli-chat-proxy.grok.com/v1/responses"],
]);
// Ready subscription logins a gateway holds: the wire facts the facade's
// subscription custodian answers for the custody tests' seeded fixture logins
// (`subscriptions::state::tests::child_catalog`), so each identity digest is
// the route's own derivation of its wire identity. Consent is current.
const subscriptions = {
    claude: {"selection": "8222dca15283e3317025eda59a61ff4bba8c9481b4293024aa2d2613513121b2", "identity": {"account_binding": "abb01437be49f81ab9e62e6475d2cac86499142eae3d4ff5f490f10e9a4df32c", "credential_authority": "ebb0b8fe54cb45c61676eaeea82120cbd482ff81ae38fb9ea2cfe6af31e9bab9", "email": null, "plan": null}, "profile": {"consent": "current", "contract_revision": "anthropic.claude.oauth.notice.2026-08-20.r1", "id": "anthropic.claude.oauth.compat.2026-09-22.r2", "review_expires_at_unix_ms": null}, "wire_identity": {"claude_account_uuid": "12345678-1234-4234-8234-123456789abc", "claude_device_id": "65daf5602500a87377439eae8a3c3a225a3e340ec833199a03e74ca703c3b5fb"}},
    codex: {"selection": "98bc175c9fe8b76e1cba0cf51f34b2faf534c3328c7416cc6bd420a918776511", "identity": {"account_binding": "bca3d3a6eee9b187568b4dd2c555d546580862757e8644ddad1d54de09007baf", "credential_authority": "404333c7c1ccd1bfbd7f3a8aa19ccdc2689394288a03e34d92d2aef0ea250708", "email": null, "plan": null}, "profile": {"consent": "current", "contract_revision": "openai.codex.compat.notice.2026-07-31.r1", "id": "openai.codex.compat.2026-07-31.r1", "review_expires_at_unix_ms": null}, "wire_identity": {}},
    grok: {"selection": "f7a4d24d9671e19e4646322934094a5ca11b3533b4695e6229d018f2edc5d979", "identity": {"account_binding": "85dbcf5cacb2c589ee01691043b7d3d2bfdf8a61970c8039985672850cb9a1c0", "credential_authority": "1ef7ebd7a11a2cd5917c7077fb29322d9f6306c79b487c16a6509f6a951b883d", "email": null, "plan": null}, "profile": {"consent": "current", "contract_revision": "xai.grok.compat.notice.2026-07-31.r1", "id": "xai.grok.compat.2026-07-31.r1", "review_expires_at_unix_ms": null}, "wire_identity": {"grok_authority_id": "plak-native-xai-route:e94245e878a1b73325b8e97068101069f3bb7c017bbbb326016322774e8b5440", "grok_selection_epoch": "QChEsrZ2yY2oz3v5EKGF4-ZNYYYrBDG1Hv4ZCmXgBbo", "grok_subject": "fixture-grok-subject"}},
};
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
    ["https://cli-chat-proxy.grok.com/v1/models", {
        object: "list", data: [{ id: "grok-4.6", object: "model", created: 1, owned_by: "xai",
            contextWindow: 256000 }],
    }],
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

// One Direct Codex model with a low effort, as the Codex catalog lists it.
const codexCatalog = { models: [{
    slug: "gpt-5.6-luna", visibility: "list", priority: 1, supported_in_api: true, tool_mode: "direct",
    supported_reasoning_levels: [{ effort: "low" }], shell_type: "shell_command", input_modalities: ["text"],
    context_window: 272000, max_context_window: 1000000, effective_context_window_percent: 95,
    auto_compact_token_limit: 240000,
}] };

function facts(account) {
    const login = subscriptions[account];
    if (login) {
        return {
            account, instance, observed_at_unix_ms: Date.now(),
            credential: { status: "ready", generation: 1, access_expires_at_unix_ms: Date.now() + 3_600_000,
                selection_epoch_digest: login.selection },
            identity: login.identity, wire_identity: login.wire_identity, profile: login.profile, key: null,
        };
    }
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

// A `run:` prompt asks for one shell tool call and a `call:<tool> <json>`
// prompt for one call of that tool; the tool's result is recorded.
function toolChunks(name, args) {
    const event = extra => "data: " + JSON.stringify({ id: "chat-tool", object: "chat.completion.chunk",
        created: 1, model, ...extra }) + "\n\n";
    return [
        event({ choices: [{ index: 0, delta: { role: "assistant", tool_calls: [{ index: 0,
            id: "call_" + (++nextId), type: "function",
            function: { name, arguments: JSON.stringify(args) } }] }, finish_reason: null }] }),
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
        // A conditional refresh of a login that is not due answers its facts.
        if (url.pathname === "/v3/refresh") {
            const { account, mode } = await request.json();
            counts.refreshes++;
            if (!subscriptions[account] || !["if_due", "after_rejection"].includes(mode?.mode)) return invalid("refresh");
            return Response.json({ facts: facts(account) });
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
        const expected = subscriptions[envelope.account]?.identity.account_binding ?? binding;
        if (!inference.has(envelope.account) || envelope.expected.account_binding !== expected) {
            return invalid("custody envelope");
        }
        if (envelope.method === "GET") {
            const catalog = envelope.url.startsWith("https://chatgpt.com/backend-api/codex/models?")
                ? codexCatalog : catalogs.get(envelope.url);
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
            if (["xai-api", "codex", "grok"].includes(envelope.account) && selected.store !== false) {
                return invalid(envelope.account + " storage");
            }
            counts.dispatches++;
            counts.prompts.push(text);
            counts.routes.push(envelope.account);
            counts.models.push(selected.model);
            reservations.delete(id);
            return ["anthropic", "claude"].includes(envelope.account)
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
            return response(200, "text/event-stream", toolChunks("shell", { command: text.slice(4).trim() }), false);
        }
        if (text.startsWith("call:")) {
            const [, name, args] = /^call:(\S+) (.*)$/su.exec(text) ?? [];
            reservations.delete(id);
            return response(200, "text/event-stream", toolChunks(name, JSON.parse(args)), false);
        }
        if (text.startsWith("stall")) {
            return response(200, "text/event-stream", chunks("streaming...").slice(0, 1), true);
        }
        reservations.delete(id);
        return response(200, "text/event-stream", chunks("echo " + text), false);
    },
};
