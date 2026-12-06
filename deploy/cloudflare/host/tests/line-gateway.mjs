// Offline gateway v3 fixture for the Line object tests: OpenRouter Chat over
// relay frames with a synthetic upstream. Counters live in this service, so
// they survive Line object resets. No real credential or network is used.
const encoder = new TextEncoder();
const json = value => encoder.encode(JSON.stringify(value));
const instance = "00000000-0000-0000-0000-000000000001";
const binding = "11".repeat(32);
const caller = "offline-line-gateway";
const model = "vendor/model-v1";
const origin = "https://openrouter.ai/api/v1";
const counts = { facts: 0, reservations: 0, dispatches: 0, cancelled: 0, invalid: 0, prompts: [], toolResults: [] };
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

function response(status, media, parts, stall) {
    const frames = [frame(1, json({ status, headers: [
        ["content-type", btoa(media)], ["x-request-id", btoa("req-fixture")],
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
            if (accounts.length !== 1 || accounts[0] !== "openrouter") return invalid("facts account");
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
        if (envelope.account !== "openrouter" || envelope.expected.account_binding !== binding) {
            return invalid("custody envelope");
        }
        if (envelope.method === "GET") {
            const catalog = catalogs.get(envelope.url);
            if (!catalog) return invalid("catalog " + envelope.url);
            return response(200, "application/json", [JSON.stringify(catalog)], false);
        }
        const [seenInstance, id] = (request.headers.get("plak-gateway-transmission") || "").split(".");
        const reserved = reservations.get(id);
        if (seenInstance !== instance || !reserved || reserved.operation !== envelope.operation) {
            return invalid("relay reservation");
        }
        if (envelope.url !== origin + "/chat/completions") return invalid("inference url");
        const selected = JSON.parse(body);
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
