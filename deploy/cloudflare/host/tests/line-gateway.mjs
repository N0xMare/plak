// Offline gateway v3 fixture for the Line object tests: OpenRouter Chat,
// Anthropic Messages, OpenAI and xAI Responses with OpenAI API images, the Claude, Codex and SuperGrok
// subscription routes and an operator-configured OpenAI-compatible Chat
// server on the LAN, over relay frames with a synthetic upstream, plus the
// custodied `amp` token's Threads API v2 upstream. It is also the Lines'
// global outbound, serving `docs.example` as the public web `fetch_url`
// reaches. Counters live in this service, so they survive Line object
// resets. No real credential or network is used.
const encoder = new TextEncoder();
const json = value => encoder.encode(JSON.stringify(value));
const instance = "00000000-0000-0000-0000-000000000001";
const binding = "11".repeat(32);
const caller = "offline-line-gateway";
const model = "vendor/model-v1";
// A wide-window model for lines whose tool results need room.
const wide = "vendor/model-wide";
const origin = "https://openrouter.ai/api/v1";
const counts = { facts: 0, refreshes: 0, reservations: 0, dispatches: 0, cancelled: 0, invalid: 0, prompts: [], histories: [], toolResults: [],
    notices: [], routes: [], models: [], dispatchedAt: [], amp: [], factsFor: [], filtered: [], tools: [], pages: [], codexTools: [], messagesToolResults: [],
    searches: [], catalogReads: [], attaches: 0, attached: [], relayed: [], assistants: [] };
// OpenRouter catalog reads still to fail with 503, as a discovery outage.
let catalogOutages = 0;
// Gateway calls left before the fixture plays an outage; null while it is up.
let outageAfter = null;
// The `amp` token is unset until a test sets it, as on a fresh gateway.
let ampReady = false;
const ampThreads = new Map();
// The next `POST /threads` creates its thread at once and answers only
// after `ampHoldMs`, so a test can reset the line while the spawn is out.
let ampHoldMs = 0;
// Each account's exact inference endpoint.
const inference = new Map([
    ["openrouter", origin + "/chat/completions"],
    ["anthropic", "https://api.anthropic.com/v1/messages"],
    ["openai", "https://api.openai.com/v1/responses"],
    ["xai-api", "https://api.x.ai/v1/responses"],
    ["claude", "https://api.anthropic.com/v1/messages?beta=true"],
    ["codex", "https://chatgpt.com/backend-api/codex/responses"],
    ["grok", "https://cli-chat-proxy.grok.com/v1/responses"],
    // The gateway's `[openai_compat]` pin: a plain-HTTP server on the LAN.
    ["openai-compat", "http://192.168.50.3:8080/v1/chat/completions"],
]);
// The digest a gateway reports for its configured compatible Chat pin: the
// exact POST URL under the route's domain. The line derives the same value
// from its settings and refuses a gateway that reports another.
let compatPin;
async function compatPinBinding() {
    compatPin ??= Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256",
        encoder.encode("plakous.openai-compat.exact-post.v1\0" + inference.get("openai-compat")))),
        byte => byte.toString(16).padStart(2, "0")).join("");
    return compatPin;
}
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
// Relayed inference transmissions by id, so an attach after a reset
// replays what the gateway sent.
const transmissions = new Map();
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
            supported_parameters: ["tools", "tool_choice"] },
        { id: wide, canonical_slug: wide, context_length: 131072,
            supported_parameters: ["tools", "tool_choice"] }], links: {}, total_count: 2,
    }],
    [origin + "/models/vendor/model-v1/endpoints", {
        data: { id: model, endpoints: [{ tag: "provider/model-v1", provider_name: "Provider",
            context_length: 8192, max_completion_tokens: 8192,
            supported_parameters: ["tools", "tool_choice", "max_tokens"] }] },
    }],
    [origin + "/models/vendor/model-wide/endpoints", {
        data: { id: wide, endpoints: [{ tag: "provider/model-wide", provider_name: "Provider",
            context_length: 131072, max_completion_tokens: 8192,
            supported_parameters: ["tools", "tool_choice", "max_tokens"] }] },
    }],
]);

// A Codex prompt the upstream content-filters until a retry carries the
// catalog's content-filter guidance override.
const codexFiltered = "filter: hello codex";
const codexGuidance = "Offer the fixture's permitted alternative.";
// A Direct Codex model with a low effort, as the Codex catalog lists it,
// advertising its content-filter guidance, and a `code_mode_only` one.
const codexRow = (slug, tool_mode) => ({
    slug, visibility: "list", priority: 1, supported_in_api: true, tool_mode,
    supported_reasoning_levels: [{ effort: "low" }], shell_type: "shell_command", input_modalities: ["text"],
    context_window: 272000, max_context_window: 1000000, effective_context_window_percent: 95,
    auto_compact_token_limit: 240000, model_messages: { content_filter_guidance: codexGuidance },
});
const codexCatalog = { models: [codexRow("gpt-5.6-luna", "direct"), codexRow("gpt-6.2-sol", "code_mode_only")] };
// How both compaction instructions begin. Only a fenced ordinary round
// reserves its relay; a compaction summary relays unreserved.
const summarize = "Summarize the conversation above so the work can continue from your summary alone.";

function facts(account) {
    if (account === "amp" && !ampReady) {
        return {
            account, instance, observed_at_unix_ms: Date.now(),
            credential: { status: "signed_out", generation: null, access_expires_at_unix_ms: null,
                selection_epoch_digest: null },
            identity: null, wire_identity: {}, profile: null,
            key: { source: "missing", fingerprint: null, env_var: "AMP_PAT" },
        };
    }
    // A configured compatible endpoint with no key stored: ready, and the
    // gateway drops the custodied `authorization` entry at relay.
    if (account === "openai-compat") {
        return {
            account, instance, observed_at_unix_ms: Date.now(),
            credential: { status: "ready", generation: 1, access_expires_at_unix_ms: null,
                selection_epoch_digest: null },
            identity: { account_binding: binding, credential_authority: "22".repeat(32), email: null, plan: null },
            wire_identity: { configured_post_binding: compatPin }, profile: null,
            key: { source: "missing", fingerprint: null, env_var: null },
        };
    }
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

function chunks(text, served = model) {
    const event = extra => "data: " + JSON.stringify({ id: "chat-exact", object: "chat.completion.chunk",
        created: 1, model: served, ...extra }) + "\n\n";
    return [
        event({ choices: [{ index: 0, delta: { role: "assistant", content: text.slice(0, 4) }, finish_reason: null }] }),
        event({ choices: [{ index: 0, delta: { content: text.slice(4) }, finish_reason: null }] }),
        event({ choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }),
        event({ choices: [], usage: { prompt_tokens: 8, completion_tokens: 4, total_tokens: 12 } }),
        "data: [DONE]\n\n",
    ];
}

// A `call:<tool> <json>` prompt asks for one call of that tool; the tool's
// result is recorded.
function toolChunks(name, args, served = model) {
    const event = extra => "data: " + JSON.stringify({ id: "chat-tool", object: "chat.completion.chunk",
        created: 1, model: served, ...extra }) + "\n\n";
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

// One Anthropic Messages stream that calls one tool, its input in two deltas.
function messagesToolEvents(model, name, args) {
    const event = (type, body) => `event: ${type}\ndata: ${JSON.stringify({ type, ...body })}\n\n`;
    const input = JSON.stringify(args);
    const delta = part => event("content_block_delta", { index: 0, delta: { type: "input_json_delta", partial_json: part } });
    return [
        event("message_start", { message: { id: "msg_fixture_tool", type: "message", role: "assistant", model,
            content: [], stop_reason: null, usage: { input_tokens: 8, output_tokens: 0 } } }),
        event("content_block_start", { index: 0,
            content_block: { type: "tool_use", id: "toolu_fixture_" + (++nextId), name, input: {} } }),
        delta(input.slice(0, 4)),
        delta(input.slice(4)),
        event("content_block_stop", { index: 0 }),
        event("message_delta", { delta: { stop_reason: "tool_use", stop_sequence: null }, usage: { output_tokens: 4 } }),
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

// The Responses stream that answers a web search side request: one search
// call with its source, then an answer citing it.
function searchEvents(model, prompt) {
    const url = "https://docs.example/page";
    const call = { type: "web_search_call", id: "ws_fixture", status: "completed",
        action: { type: "search", query: prompt, sources: [{ type: "url", url }] } };
    const text = "Fixture search answer for: " + prompt;
    const message = { type: "message", id: "msg_search", status: "completed", role: "assistant",
        content: [{ type: "output_text", text,
            annotations: [{ type: "url_citation", url, title: "Fixture page", start_index: 0, end_index: 7 }] }] };
    return [
        { type: "response.created", response: { id: "resp_search", object: "response", status: "in_progress", model } },
        { type: "response.output_item.done", output_index: 0, item: call },
        { type: "response.output_item.done", output_index: 1, item: message },
        { type: "response.completed", response: { id: "resp_search", object: "response", status: "completed", model,
            output: [call, message], usage: { input_tokens: 8, output_tokens: 6, total_tokens: 14 } } },
    ].map((event, index) => "data: " + JSON.stringify({ ...event, sequence_number: index }) + "\n\n");
}

// A Responses stream with one function call per `[name, args]`, for a
// `call:<tool> <json>` or `calls:[[<tool>, <args>], ...]` prompt on a
// Responses route.
function responsesToolEvents(model, calls) {
    const done = [];
    const events = [
        { type: "response.created", response: { id: "resp_tool", object: "response", status: "in_progress", model } },
    ];
    calls.forEach(([name, args], index) => {
        const id = ++nextId;
        const item = { id: "fc_" + id, type: "function_call", call_id: "call_" + id, name,
            arguments: JSON.stringify(args) };
        done.push({ ...item, status: "completed" });
        events.push(
            { type: "response.output_item.added", output_index: index, item: { ...item, arguments: "" } },
            { type: "response.function_call_arguments.delta", item_id: item.id, output_index: index,
                delta: item.arguments },
            { type: "response.function_call_arguments.done", item_id: item.id, output_index: index,
                arguments: item.arguments },
            { type: "response.output_item.done", output_index: index, item: done.at(-1) },
        );
    });
    events.push({ type: "response.completed", response: { id: "resp_tool", object: "response",
        status: "completed", model, output: done, usage: { input_tokens: 8, output_tokens: 4, total_tokens: 12 } } });
    return events.map((event, index) => "data: " + JSON.stringify({ ...event, sequence_number: index }) + "\n\n");
}

// A Responses stream with one custom tool call of `name` on raw `input`,
// for a `custom:<tool> <input>` prompt on a Responses route.
function responsesCustomEvents(model, name, input) {
    const id = ++nextId;
    const item = { id: "ctc_" + id, type: "custom_tool_call", call_id: "call_" + id, name, input };
    const done = { ...item, status: "completed" };
    return [
        { type: "response.created", response: { id: "resp_custom", object: "response", status: "in_progress", model } },
        { type: "response.output_item.added", output_index: 0, item: { ...item, input: "" } },
        { type: "response.custom_tool_call_input.delta", item_id: item.id, output_index: 0, delta: input },
        { type: "response.custom_tool_call_input.done", item_id: item.id, output_index: 0, input },
        { type: "response.output_item.done", output_index: 0, item: done },
        { type: "response.completed", response: { id: "resp_custom", object: "response", status: "completed",
            model, output: [done], usage: { input_tokens: 8, output_tokens: 4, total_tokens: 12 } } },
    ].map((event, index) => "data: " + JSON.stringify({ ...event, sequence_number: index }) + "\n\n");
}

// The PNG an OpenAI API images request returns: a valid header and
// `IMAGE_BYTES` bytes in all, as large as a real 1024x1024 image.
const IMAGE_BYTES = 3_000_000;
function fixtureImage() {
    const bytes = new Uint8Array(IMAGE_BYTES).fill(0x5a);
    bytes.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52,
        0, 0, 4, 0, 0, 0, 4, 0]);
    let binary = "";
    for (let at = 0; at < bytes.length; at += 0x8000) {
        binary += String.fromCharCode(...bytes.subarray(at, at + 0x8000));
    }
    const body = JSON.stringify({ data: [{ b64_json: btoa(binary) }] });
    const parts = [];
    for (let at = 0; at < body.length; at += 65_536) parts.push(body.slice(at, at + 65_536));
    return parts;
}

// A Responses stream the upstream ends incomplete for its content filter.
function filteredEvents(model) {
    return [
        { type: "response.created", response: { id: "resp_filtered", object: "response", status: "in_progress", model } },
        { type: "response.incomplete", response: { id: "resp_filtered", object: "response", status: "incomplete", model,
            incomplete_details: { reason: "content_filter" }, output: [],
            usage: { input_tokens: 8, output_tokens: 0, total_tokens: 8 } } },
    ].map((event, index) => "data: " + JSON.stringify({ ...event, sequence_number: index }) + "\n\n");
}

// The tool names a Chat, Messages or Responses request offers the model.
const toolNames = request => (request.tools ?? []).map(tool => tool.name ?? tool.function?.name ?? tool.type).sort();

// The public web: `docs.example` serves a page and a redirect to a private
// address that `fetch_url` must refuse to follow. Every request is recorded,
// so a followed redirect shows.
function publicWeb(request, url) {
    counts.pages.push({ url: url.href, agent: request.headers.get("user-agent") });
    if (url.origin !== "https://docs.example") return new Response("unreachable", { status: 502 });
    if (url.pathname === "/page") {
        return new Response("<html><body><h1>Fixture page</h1><p>Public fixture body.</p></body></html>",
            { headers: { "content-type": "text/html; charset=utf-8" } });
    }
    if (url.pathname === "/hop") {
        return new Response(null, { status: 302, headers: { location: "http://10.0.0.1/secret" } });
    }
    return new Response("not found", { status: 404 });
}

// The last user message's text in a Chat, Messages or Responses request.
function userText(request) {
    const users = (request.messages ?? request.input ?? []).filter(item => item.role === "user");
    const content = users.at(-1)?.content;
    return typeof content === "string" ? content : content?.map(part => part.text).join("");
}

// The End a gateway writes when the upstream body stalls past its timeout.
const bodyTimeout = { outcome: "upstream_failed", phase: "response_body", transmission: "may_have_transmitted",
    kind: "deadline_exceeded", timeout: true };

// A reply's frames from byte `cursor` of its body. A stall carries no End
// frame and holds the stream open; otherwise `end` closes it.
function response(status, media, parts, stall, cursor = 0, end = { outcome: "complete" }) {
    const frames = [frame(1, json({ status, headers: [
        ["content-type", btoa(media)], ["x-request-id", btoa("req-fixture")], ["request-id", btoa("req-fixture")],
    ] }))];
    let seq = 0;
    let offset = 0;
    for (const part of parts) {
        const bytes = encoder.encode(part);
        if (offset >= cursor) frames.push(dataFrame(seq, offset, bytes));
        seq++;
        offset += bytes.length;
    }
    if (!stall) frames.push(frame(4, json(end)));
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
    return new Response(stream, { headers: {
        "content-type": "application/vnd.plak.relay-frames", "plak-gateway-cursor": String(cursor),
    } });
}

// The Threads API v2 answers for one relayed `amp` request. Only the
// pinned calls are answered; the credential must be the custodied field.
function amp(envelope, body, transmission) {
    const prefix = "https://ampcode.com/api/v2";
    const authorization = envelope.headers.filter(([name]) => name === "authorization");
    if (authorization.length !== 1 || authorization[0][1] !== null) return invalid("amp credential header");
    if (!envelope.url.startsWith(prefix + "/")) return invalid("amp url " + envelope.url);
    const url = new URL(envelope.url);
    const path = url.pathname.slice("/api/v2".length);
    const answer = (status, value) => response(status, "application/json", [JSON.stringify(value)], false);
    counts.amp.push({ method: envelope.method, url: envelope.url, body: body ? JSON.parse(body) : null,
        reserved: transmission !== null });
    const threadUrl = id => "https://ampcode.com/threads/" + id;
    if (envelope.method === "POST" && path === "/threads") {
        const request = JSON.parse(body);
        const id = "T-fixture-" + (ampThreads.size + 1);
        ampThreads.set(id, { request, messages: [
            { messageID: "m1", role: "user", content: [{ type: "text", text: request.message }] },
            { messageID: "m2", role: "assistant", content: [{ type: "thinking", thinking: "private plan" },
                { type: "text", text: "Fixture agent wants to run a command." }, { type: "tool_use", name: "Bash" }] },
        ] });
        return answer(201, { thread: { id, url: threadUrl(id), agentMode: request.agentMode ?? "smart" } });
    }
    if (envelope.method === "GET" && path === "/user/threads") {
        const threads = [...ampThreads].reverse().map(([id, thread]) => ({ id, title: thread.request.title ?? null,
            archived: false, agentState: { state: "awaiting_approval", updatedAt: "2026-12-08T00:00:00Z" },
            labels: thread.request.labels ?? [], stats: { messageCount: thread.messages.length }, subThreads: [] }));
        return answer(200, { threads, nextCursor: null });
    }
    const [, id, leaf] = /^\/threads\/([^/]+)\/(metadata|messages)$/u.exec(path) ?? [];
    const thread = ampThreads.get(id);
    if (!thread) return answer(404, { error: "thread not found" });
    if (envelope.method === "GET" && leaf === "metadata") {
        return answer(200, { id, title: thread.request.title ?? null, archived: false,
            agentState: { state: "awaiting_approval", updatedAt: "2026-12-08T00:00:00Z" },
            labels: thread.request.labels ?? [], stats: { messageCount: thread.messages.length }, subThreads: [] });
    }
    if (envelope.method === "GET" && leaf === "messages") {
        const limit = Number(url.searchParams.get("limit") ?? 20);
        return answer(200, { messages: thread.messages.slice(0, limit), nextCursor: null });
    }
    if (envelope.method === "POST" && leaf === "messages") {
        const request = JSON.parse(body);
        const messageID = "m" + (thread.messages.length + 1);
        thread.messages.push({ messageID, role: "user", content: [{ type: "text", text: request.message }] });
        return answer(202, { thread: { id, url: threadUrl(id) }, messageID });
    }
    return invalid("amp request " + envelope.method + " " + path);
}

// A relay the per-account limit holds: refused busy, as the gateway does.
function busy() {
    counts.busy = (counts.busy ?? 0) + 1;
    return new Response(JSON.stringify({ gateway_error: { code: "busy", retry_after_ms: 0 } }),
        { status: 503, headers: { "content-type": "application/json", "plak-gateway-error": "busy" } });
}
const refusedBusy = new Set();

function invalid(reason) {
    counts.invalid++;
    console.error("line gateway fixture declined: " + reason);
    return new Response("unexpected gateway fixture request", { status: 400 });
}

export default {
    async fetch(request) {
        const url = new URL(request.url);
        if (url.origin !== "http://gateway.invalid") return publicWeb(request, url);
        if (url.origin !== "http://gateway.invalid" || request.headers.get("plak-gateway-key") !== caller) {
            return new Response(null, { status: 403 });
        }
        if (request.method === "GET" && url.pathname === "/versions") {
            return Response.json({ versions: [2, 3], instance });
        }
        if (request.method === "GET" && url.pathname === "/fixture-counts") {
            return Response.json({ ...counts, open: streams.size });
        }
        if (request.method === "POST" && url.pathname === "/fixture-catalog-outage") {
            catalogOutages = Number(url.searchParams.get("count"));
            return Response.json({ outages: catalogOutages });
        }
        if (request.method === "POST" && url.pathname === "/fixture-codex-window") {
            // OpenAI changes the served model row: its context window.
            codexCatalog.models[0].context_window = Number(url.searchParams.get("tokens"));
            return Response.json({ context_window: codexCatalog.models[0].context_window });
        }
        if (request.method === "POST" && url.pathname === "/fixture-amp") {
            ampReady = true;
            return Response.json({ ready: ampReady });
        }
        if (request.method === "POST" && url.pathname === "/fixture-amp-hold") {
            ampHoldMs = Number(url.searchParams.get("ms"));
            return Response.json({ hold: ampHoldMs });
        }
        if (request.method === "POST" && url.pathname === "/fixture-outage") {
            // The gateway goes down after `after` more calls, or comes back.
            const after = url.searchParams.get("after");
            outageAfter = after === null ? null : Number(after);
            return Response.json({ after: outageAfter });
        }
        if (outageAfter !== null) {
            if (outageAfter > 0) outageAfter--;
            else {
                counts.outage = (counts.outage ?? 0) + 1;
                throw new Error("connection refused");
            }
        }
        if (request.method !== "POST") return invalid("method");
        if (url.pathname === "/v3/facts") {
            const { accounts } = await request.json();
            counts.facts++;
            counts.factsFor.push(...accounts);
            if (accounts.length !== 1 || !(inference.has(accounts[0]) || accounts[0] === "amp")) {
                return invalid("facts account");
            }
            await compatPinBinding();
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
        if (url.pathname === "/v3/attach") {
            const attach = await request.json();
            const sent = transmissions.get(attach.transmission?.id);
            if (attach.transmission?.instance !== instance || !sent) return invalid("attach identity");
            counts.attaches = (counts.attaches ?? 0) + 1;
            counts.attached.push(attach.transmission.id);
            // The journal holds what the producer wrote, ended as it ended.
            const { status, media, journal } = sent;
            return response(status, media, journal.parts, false, attach.cursor ?? 0, journal.end);
        }
        if (url.pathname !== "/v3/relay") return invalid("path " + url.pathname);
        const bytes = await request.arrayBuffer();
        const size = new DataView(bytes).getUint32(0);
        const decoder = new TextDecoder();
        const envelope = JSON.parse(decoder.decode(bytes.slice(4, 4 + size)));
        const body = decoder.decode(bytes.slice(4 + size));
        if (envelope.account === "amp") {
            if (!ampReady || envelope.expected.account_binding !== binding) return invalid("amp custody envelope");
            const answered = amp(envelope, body, request.headers.get("plak-gateway-transmission"));
            if (ampHoldMs > 0 && envelope.method === "POST" && envelope.url.endsWith("/api/v2/threads")) {
                const hold = ampHoldMs;
                ampHoldMs = 0;
                await new Promise(resolve => setTimeout(resolve, hold));
            }
            return answered;
        }
        const expected = subscriptions[envelope.account]?.identity.account_binding ?? binding;
        if (!inference.has(envelope.account) || envelope.expected.account_binding !== expected) {
            return invalid("custody envelope");
        }
        if (envelope.method === "GET") {
            const catalog = envelope.url.startsWith("https://chatgpt.com/backend-api/codex/models?")
                ? codexCatalog : catalogs.get(envelope.url);
            if (!catalog) return invalid("catalog " + envelope.url);
            counts.catalogReads.push(envelope.account);
            if (envelope.account === "openrouter" && catalogOutages > 0) {
                catalogOutages--;
                counts.outages = (counts.outages ?? 0) + 1;
                return response(503, "application/json", ['{"error":"fixture outage"}'], false);
            }
            return response(200, "application/json", [JSON.stringify(catalog)], false);
        }
        // An images request is a side exchange of the turn's tool call.
        if (envelope.account === "openai" && envelope.url === "https://api.openai.com/v1/images/generations") {
            counts.images = (counts.images ?? 0) + 1;
            return response(200, "application/json", fixtureImage(), false);
        }
        // A `web_search` side request is a side exchange of the turn's tool
        // call too: it requires its one search tool, and is answered with
        // one search and a cited answer.
        if (envelope.url === inference.get(envelope.account) && body.includes('"tool_choice":"required"')) {
            const selected = JSON.parse(body);
            if (selected.tools?.length === 1 && selected.tools[0].type === "web_search") {
                const prompt = userText(selected);
                counts.searches.push(prompt);
                return response(200, "text/event-stream", searchEvents(selected.model, prompt), false);
            }
        }
        const [seenInstance, id] = (request.headers.get("plak-gateway-transmission") || "").split(".");
        const reserved = reservations.get(id);
        if (!body.includes(summarize)
            && (seenInstance !== instance || !reserved || reserved.operation !== envelope.operation)) {
            return invalid("relay reservation");
        }
        if (envelope.url !== inference.get(envelope.account)) return invalid("inference url");
        counts.relayed.push({ id, prompt: userText(JSON.parse(body)) });
        // A stalled upstream body times out at the gateway, which ends the
        // journal with that failure; `journal` overrides what it recorded.
        const recorded = (status, media, parts, stall, journal = { parts, end: stall ? bodyTimeout : undefined }) => {
            transmissions.set(id, { status, media, journal });
            return response(status, media, parts, stall);
        };
        const selected = JSON.parse(body);
        if (envelope.account !== "openrouter") {
            const text = userText(selected);
            if (selected.stream !== true || typeof selected.model !== "string" || typeof text !== "string") {
                return invalid(envelope.account + " lowering");
            }
            if (["openai", "xai-api", "codex", "grok"].includes(envelope.account) && selected.store !== false) {
                return invalid(envelope.account + " storage");
            }
            if (["codex", "grok"].includes(envelope.account)) {
                // The Worker names itself Plak, never the library. The envelope
                // carries header values as base64.
                const agent = envelope.headers.find(([name]) => name === "user-agent")?.[1];
                if (!/^plak\/\d+\.\d+\.\d+$/u.test(agent ? atob(agent) : "")) {
                    return invalid(envelope.account + " client identity");
                }
            }
            if (envelope.account === "openai-compat") {
                // The route holds no bearer: its one credential header is the
                // custodied entry, and the body is plain Chat Completions.
                const authorization = envelope.headers.filter(([name]) => name === "authorization");
                if (authorization.length !== 1 || authorization[0][1] !== null) {
                    return invalid("openai-compat credential header");
                }
                if (selected.max_tokens !== 512 || selected.provider !== undefined) {
                    return invalid("openai-compat lowering");
                }
            }
            counts.dispatches++;
            counts.prompts.push(text);
            counts.dispatchedAt.push({ at: Date.now(), prompt: text, label: request.headers.get("plak-gateway-label") });
            // Every user message the request carries, earliest first.
            counts.histories.push((selected.messages ?? selected.input ?? []).filter(item => item.role === "user")
                .map(item => typeof item.content === "string" ? item.content
                    : item.content?.map(part => part.text).join("")));
            counts.routes.push(envelope.account);
            counts.models.push(selected.model);
            counts.tools.push({ account: envelope.account, prompt: text, names: toolNames(selected) });
            // Each Codex request's tools as the route lowered them.
            if (envelope.account === "codex") {
                // The request apart from its tools, where the system prompt is.
                const { tools: _, ...rest } = selected;
                counts.codexTools.push({ tools: selected.tools ?? [], instructions: JSON.stringify(rest) });
            }
            reservations.delete(id);
            const responses = ["openai", "xai-api", "codex", "grok"].includes(envelope.account);
            const input = selected.input ?? [];
            const output = item => ["function_call_output", "custom_tool_call_output"].includes(item?.type);
            if (responses && output(input.at(-1))) {
                // Every result of the round, in order.
                let first = input.length;
                while (output(input[first - 1])) first--;
                for (const { output } of input.slice(first)) {
                    counts.toolResults.push(typeof output === "string" ? output : JSON.stringify(output));
                }
                return recorded(200, "text/event-stream", responsesEvents(selected.model, "tool done"), false);
            }
            if (responses && text.startsWith("custom:")) {
                const [, name, raw] = /^custom:(\S+) (.*)$/su.exec(text) ?? [];
                return recorded(200, "text/event-stream", responsesCustomEvents(selected.model, name, raw), false);
            }
            if (responses && text.startsWith("call:")) {
                const [, name, args] = /^call:(\S+) (.*)$/su.exec(text) ?? [];
                return recorded(200, "text/event-stream", responsesToolEvents(selected.model, [[name, JSON.parse(args)]]),
                    false);
            }
            const messages = ["anthropic", "claude"].includes(envelope.account);
            const last = messages ? selected.messages?.at(-1)?.content : null;
            if (Array.isArray(last) && last.some(part => part.type === "tool_result")) {
                // Each Messages tool result's content as the request carried it.
                for (const part of last.filter(part => part.type === "tool_result")) {
                    counts.messagesToolResults.push(JSON.stringify(part.content));
                }
                return recorded(200, "text/event-stream", messagesEvents(selected.model, "tool done"), false);
            }
            if (messages && text.startsWith("call:")) {
                const [, name, args] = /^call:(\S+) (.*)$/su.exec(text) ?? [];
                return recorded(200, "text/event-stream", messagesToolEvents(selected.model, name, JSON.parse(args)), false);
            }
            if (responses && text.startsWith("calls:")) {
                return recorded(200, "text/event-stream",
                    responsesToolEvents(selected.model, JSON.parse(text.slice("calls:".length))), false);
            }
            if (envelope.account === "openai-compat") {
                return recorded(200, "text/event-stream", chunks("echo " + text, selected.model), false);
            }
            if (envelope.account === "codex" && body.includes(codexFiltered)) {
                const guided = body.includes(codexGuidance);
                counts.filtered.push(guided);
                if (!guided) return recorded(200, "text/event-stream", filteredEvents(selected.model), false);
            }
            return ["anthropic", "claude"].includes(envelope.account)
                ? recorded(200, "text/event-stream", messagesEvents(selected.model, "echo " + text), false)
                : recorded(200, "text/event-stream", responsesEvents(selected.model, "echo " + text), false);
        }
        const users = selected.messages.filter(message => message.role === "user");
        const prompt = users.at(-1)?.content;
        const text = typeof prompt === "string" ? prompt : prompt?.map(part => part.text).join("");
        // Gateway-default retention: no ZDR or data-collection restriction,
        // with Plak's attribution as the native route sent it.
        if (![model, wide].includes(selected.model) || selected.stream !== true
            || selected.provider?.zdr !== undefined || selected.provider?.data_collection !== undefined) {
            return invalid("chat lowering");
        }
        if (!envelope.headers.some(([name]) => name === "http-referer")) return invalid("openrouter attribution");
        if (text?.startsWith(summarize)) {
            return response(200, "text/event-stream", chunks("Summary of earlier work:\nRequests: done.", selected.model),
                false);
        }
        // A `wait:` prompt's first relay is refused busy.
        if (text?.startsWith("wait:") && !refusedBusy.has(text)) {
            refusedBusy.add(text);
            return busy();
        }
        counts.dispatches++;
        counts.prompts.push(text);
        counts.dispatchedAt.push({ at: Date.now(), prompt: text, label: request.headers.get("plak-gateway-label") });
        counts.tools.push({ account: envelope.account, prompt: text, names: toolNames(selected) });
        // Each request's assistant texts, earliest first.
        counts.assistants.push({ prompt: text, texts: selected.messages.filter(message => message.role === "assistant")
            .map(message => typeof message.content === "string" ? message.content
                : message.content?.map(part => part.text ?? "").join("") ?? "") });
        // Each request's process notices, wherever the history carries them.
        counts.notices.push(selected.messages.map(message => typeof message.content === "string" ? message.content
            : message.content?.map(part => part.text ?? "").join("") ?? "")
            .filter(content => content.includes("<process_notice")).join("\n"));
        const last = selected.messages.at(-1);
        // `call:<tool> <json>`, then one `then:<tool> <json>` line per later
        // call of the same turn; `$cell` names the cell id the previous
        // result reported.
        const steps = text?.startsWith("call:") ? text.slice(5).split("\nthen:") : [];
        const results = selected.messages.slice(selected.messages.lastIndexOf(users.at(-1)) + 1)
            .filter(message => message.role === "tool");
        if (last?.role === "tool") {
            const result = typeof last.content === "string" ? last.content
                : last.content?.map(part => part.text).join("");
            counts.toolResults.push(result);
            reservations.delete(id);
            if (results.length < steps.length) {
                const [, name, args] = /^(\S+) (.*)$/su.exec(steps[results.length]) ?? [];
                const cell = /cell ID (\S+)/u.exec(result)?.[1] ?? "";
                return recorded(200, "text/event-stream",
                    toolChunks(name, JSON.parse(args.replaceAll("$cell", cell)), selected.model), false);
            }
            return recorded(200, "text/event-stream", chunks("tool done", selected.model), false);
        }
        if (steps.length > 0) {
            const [, name, args] = /^(\S+) (.*)$/su.exec(steps[0]) ?? [];
            reservations.delete(id);
            return recorded(200, "text/event-stream", toolChunks(name, JSON.parse(args), selected.model), false);
        }
        // The relay stalls after the first chunk, but the gateway's journal
        // holds the whole completed response for an attach to recover.
        if (text.startsWith("stall then finish")) {
            const whole = chunks("echo " + text, selected.model);
            return recorded(200, "text/event-stream", whole.slice(0, 1), true, { parts: whole, end: undefined });
        }
        if (text.startsWith("stall")) {
            return recorded(200, "text/event-stream", chunks("streaming...").slice(0, 1), true);
        }
        reservations.delete(id);
        return recorded(200, "text/event-stream", chunks("echo " + text, selected.model), false);
    },
};
