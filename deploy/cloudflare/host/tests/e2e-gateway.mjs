// Offline gateway v3 fixture for the end-to-end host test: OpenAI Platform
// Responses over relay frames with a scripted model. The script decides the
// next output from the request's own input, so a replayed or recovered round
// gets the same answer. Counters live in this service and survive object
// resets. No real credential or network is used.
const encoder = new TextEncoder();
const json = value => encoder.encode(JSON.stringify(value));
const instance = "00000000-0000-0000-0000-000000000002";
const binding = "11".repeat(32);
const caller = "offline-e2e-gateway";
const account = "openai";
const counts = { facts: 0, reservations: 0, dispatches: 0, invalid: 0, rounds: [] };
const reservations = new Map();
const stalls = new Set();
// Which child model rounds stream their status and then wait for the test
// to release them, so the child is observably mid-turn: "all", "final" (the
// round after its submit_result) or none; "tools" holds a root "tools"
// turn's last round after its first text chunk. Each held stream polls this in its
// own request: workerd drops a promise settled from another request.
let hold = null;
// How both compaction instructions begin. Only a fenced ordinary round
// reserves its relay; a compaction summary relays unreserved.
const summarize = "Summarize the conversation above so the work can continue from your summary alone.";
// Whether the fixture plays a gateway outage (`/fixture-outage`).
let down = false;
// How long `/versions` waits before it answers (`/fixture-slow-status`).
let slowStatusMs = 0;
// A second account the gateway serves once `/fixture-limit` was called, and
// when the first account's usage limit resets, in whole Unix seconds.
const second = "openai/second";
const secondBinding = "99".repeat(32);
let limitResetsAt = null;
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

function facts(named = account) {
    return {
        account: named, instance, observed_at_unix_ms: Date.now(),
        credential: { status: "ready", generation: 1, access_expires_at_unix_ms: null, selection_epoch_digest: null },
        identity: { account_binding: named === second ? secondBinding : binding, credential_authority: "22".repeat(32), email: null, plan: null },
        wire_identity: { key_binding: "33".repeat(32) },
        profile: null, key: { source: "environment", fingerprint: "44".repeat(32), env_var: null },
    };
}

let responses = 0;

// One Responses stream: optional text, then an optional function call or
// custom tool call (`custom`: a name and raw input); or a failure (`error`).
function events(model, { text, call, custom, error }) {
    const id = "resp_e2e_" + ++responses;
    const output = [];
    const stream = [{ type: "response.created", response: { id, object: "response", status: "in_progress", model } }];
    if (text !== undefined) {
        const part = { type: "output_text", text, annotations: [] };
        const message = { type: "message", id: "msg_" + id, role: "assistant", status: "completed", content: [part] };
        const index = output.length;
        stream.push(
            { type: "response.output_item.added", output_index: index, item: { ...message, status: "in_progress", content: [] } },
            { type: "response.content_part.added", output_index: index, content_index: 0, item_id: message.id, part: { ...part, text: "" } },
            { type: "response.output_text.delta", output_index: index, content_index: 0, item_id: message.id, delta: text.slice(0, 3) },
            { type: "response.output_text.delta", output_index: index, content_index: 0, item_id: message.id, delta: text.slice(3) },
            { type: "response.output_text.done", output_index: index, content_index: 0, item_id: message.id, text },
            { type: "response.content_part.done", output_index: index, content_index: 0, item_id: message.id, part },
            { type: "response.output_item.done", output_index: index, item: message },
        );
        output.push(message);
    }
    if (call !== undefined) {
        const args = JSON.stringify(call.args);
        const item = { type: "function_call", id: "fc_" + id, status: "completed", call_id: "call_" + id,
            name: call.name, arguments: args };
        const index = output.length;
        stream.push(
            { type: "response.output_item.added", output_index: index, item: { ...item, status: "in_progress", arguments: "" } },
            { type: "response.function_call_arguments.delta", output_index: index, item_id: item.id, delta: args },
            { type: "response.function_call_arguments.done", output_index: index, item_id: item.id, arguments: args },
            { type: "response.output_item.done", output_index: index, item },
        );
        output.push(item);
    }
    if (custom !== undefined) {
        const item = { type: "custom_tool_call", id: "ctc_" + id, status: "completed", call_id: "call_" + id,
            name: custom.name, input: custom.input };
        const index = output.length;
        stream.push(
            { type: "response.output_item.added", output_index: index, item: { ...item, status: "in_progress", input: "" } },
            { type: "response.custom_tool_call_input.delta", output_index: index, item_id: item.id, delta: custom.input },
            { type: "response.custom_tool_call_input.done", output_index: index, item_id: item.id, input: custom.input },
            { type: "response.output_item.done", output_index: index, item },
        );
        output.push(item);
    }
    stream.push(error ? { type: "response.failed", response: { id, object: "response", status: "failed", model, output, error } }
        : { type: "response.completed", response: { id, object: "response", status: "completed", model, output,
            usage: { input_tokens: 10, output_tokens: 5, total_tokens: 15 } } });
    return stream.map((event, sequence_number) => "data: " + JSON.stringify({ ...event, sequence_number }) + "\n\n");
}

const textOf = item => typeof item.content === "string" ? item.content
    : (item.content ?? []).map(part => part.text ?? "").join("");

// The scripted model. A root asked to "spawn" runs spawn, mail and wait; a
// child submits its assignment; "stall" streams and never ends; "quota"
// fails as an exhausted account.
function script(input) {
    const users = input.filter(item => item.role === "user").map(textOf);
    const prompt = users.at(-1) ?? "";
    const last = input.at(-1);
    const calls = input.filter(item => ["function_call", "custom_tool_call"].includes(item.type));
    const lastCall = calls.at(-1);
    const outputOf = name => {
        const call = calls.findLast(item => item.name === name);
        const result = call && input.find(item => ["function_call_output", "custom_tool_call_output"]
            .includes(item.type) && item.call_id === call.call_id);
        return result && (typeof result.output === "string" ? result.output : JSON.stringify(result.output));
    };
    if (users.join("\n").includes("Result schema:")) {
        // A child: find its parent, mail it, then submit its result. It says
        // when the user's own message reached it.
        if (prompt.endsWith("hi child")) return { text: "heard hi child" };
        if (!calls.length) return { call: { name: "list_agents", args: {} } };
        if (lastCall.name === "list_agents") {
            const ids = [...(outputOf("list_agents") ?? "").matchAll(/"agent_id":"([^"]+)"/g)].map(match => match[1]);
            const parent = ids.find(id => !/^c\d/.test(id)) ?? ids[0];
            return { call: { name: "message_agent", args: { agent_id: parent, message: "hello from the child" } } };
        }
        if (lastCall.name === "message_agent") {
            return { call: { name: "submit_result", args: { answer: "pong" } } };
        }
        return { text: "submitted" };
    }
    if (users.at(-1)?.startsWith("spawn")) {
        if (last?.type !== "function_call_output") {
            return { call: { name: "spawn_agent", args: { template: "helper", description: "pong", prompt: "answer pong",
                output_schema: "{\"type\":\"object\",\"properties\":{\"answer\":{\"type\":\"string\"}},\"required\":[\"answer\"]}",
                tier: "read_only" } } };
        }
        let child = "c1";
        try {
            child = JSON.parse(outputOf("spawn_agent") ?? "{}").agent_id ?? child;
        } catch {
            return { text: "spawn failed: " + outputOf("spawn_agent") };
        }
        if (lastCall.name === "spawn_agent") {
            return { call: { name: "wait_agents", args: { agent_ids: [child], timeout_ms: 30000 } } };
        }
        return { text: "child answered: " + (outputOf("wait_agents") ?? "").slice(0, 200) };
    }
    if (users.at(-1)?.startsWith("cellwait")) {
        // One `code-mode-js` cell spawns a child, lists the tree and waits
        // for the child; it yields before the child answers and `wait`
        // continues it. The OpenAI route carries `exec` as a custom tool.
        if (!calls.length) {
            const schema = JSON.stringify({ type: "object", properties: { answer: { type: "string" } },
                required: ["answer"] });
            return { custom: { name: "exec", input: [
                "// @exec: {\"yield_time_ms\": 500}",
                "const spawned = await tools.spawn_agent({ template: \"helper\", description: \"pong\",",
                "    prompt: \"answer pong\", output_schema: " + JSON.stringify(schema) + ", tier: \"read_only\" });",
                "const agents = await tools.list_agents({});",
                "text(`listed ${agents.agents.length}`);",
                "const r = await tools.wait_agents({ agent_ids: [spawned.agent_id], timeout_ms: 30000 });",
                "text(JSON.stringify(r).slice(0, 300));",
            ].join("\n") } };
        }
        const cell = /cell ID (\S+)/u.exec(outputOf(lastCall.name) ?? "")?.[1];
        if (cell) return { call: { name: "wait", args: { cell_id: cell, yield_time_ms: 30000 } } };
        return { text: "cell waited: " + (outputOf(lastCall.name) ?? "").slice(0, 200) };
    }
    if (users.at(-1)?.startsWith("recall")) {
        // Session history: search past turns, then report what came back.
        // The history tools are deferred, so the model calls one through
        // `tool_call`.
        if (last?.type !== "function_call_output") {
            return { call: { name: "tool_call", args: { name: "sessions_search",
                arguments: JSON.stringify({ query: "hello" }) } } };
        }
        let found = [];
        try {
            found = JSON.parse(outputOf("tool_call") ?? "{}").matches ?? [];
        } catch {
            return { text: "recall failed: " + outputOf("tool_call") };
        }
        return { text: "recalled " + found.length + ": " + found.map(match => match.snippet).join(" | ") };
    }
    if (users.at(-1)?.startsWith("tools")) {
        // One turn of three rounds: prose and a tool call twice, then prose.
        const round = input.slice(input.findLastIndex(item => item.role === "user") + 1)
            .filter(item => item.type === "function_call").length;
        if (round === 0) return { text: "Looking around.", call: { name: "list_agents", args: {} } };
        if (round === 1) {
            return { text: "Second look.", call: { name: "tool_call", args: { name: "sessions_search",
                arguments: JSON.stringify({ query: "hello" }) } } };
        }
        return { text: "all tools done" };
    }
    if (prompt.startsWith("quota")) return { error: { code: "insufficient_quota", message: "fixture quota" } };
    if (prompt.startsWith("history")) {
        // The user turns this request carries before its own, as received.
        return { text: "history: " + users.slice(0, -1).join(" | ") };
    }
    return { text: "echo " + prompt };
}

// Transmissions by id, so an attach after a reset replays the same body.
const transmissions = new Map();

// A held stream waits after its frame at index `holdAt` (the status line
// is index 0) until the test releases it.
function respond(parts, stall, cursor = 0, held = () => false, holdAt = 0, status = 200) {
    const frames = [frame(1, json({ status, headers: [
        ["content-type", btoa("text/event-stream")], ["x-request-id", btoa("req-e2e")],
    ] }))];
    let seq = 0;
    let offset = 0;
    for (const part of parts) {
        const bytes = encoder.encode(part);
        if (offset >= cursor) frames.push(dataFrame(seq, offset, bytes));
        seq++;
        offset += bytes.length;
    }
    if (!stall) frames.push(frame(4, json({ outcome: "complete" })));
    let release;
    let sent = 0;
    const stream = new ReadableStream({
        async pull(controller) {
            const bytes = frames.shift();
            if (bytes) {
                controller.enqueue(bytes);
                if (sent++ >= holdAt) {
                    while (held()) await new Promise(resolve => setTimeout(resolve, 20));
                    held = () => false;
                }
                await new Promise(resolve => setTimeout(resolve, 5));
            } else if (stall) {
                stalls.add(stream);
                await new Promise(resolve => { release = resolve; setTimeout(resolve, 60_000); });
            } else {
                controller.close();
            }
        },
        cancel() { stalls.delete(stream); release?.(); },
    });
    return new Response(stream, { headers: {
        "content-type": "application/vnd.plak.relay-frames", "plak-gateway-cursor": String(cursor),
    } });
}

function invalid(reason) {
    counts.invalid++;
    console.error("e2e gateway fixture declined: " + reason);
    return new Response("unexpected gateway fixture request", { status: 400 });
}

export default {
    async fetch(request) {
        const url = new URL(request.url);
        if (url.origin !== "http://gateway.invalid" || request.headers.get("plak-gateway-key") !== caller) {
            return new Response(null, { status: 403 });
        }
        if (request.method === "GET" && url.pathname === "/versions") {
            if (slowStatusMs > 0) await new Promise(resolve => setTimeout(resolve, slowStatusMs));
            return Response.json({ versions: [2, 3], instance });
        }
        if (request.method === "GET" && url.pathname === "/fixture-counts") {
            return Response.json({ ...counts, open: stalls.size });
        }
        if (request.method !== "POST") return invalid("method");
        if (url.pathname === "/fixture-hold") {
            const { held } = await request.json();
            hold = held === "all" || held === "final" || held === "tools" ? held : null;
            return Response.json({ held: hold });
        }
        if (url.pathname === "/fixture-slow-status") {
            slowStatusMs = (await request.json()).delay_ms;
            return Response.json({ delay_ms: slowStatusMs });
        }
        if (url.pathname === "/fixture-limit") {
            limitResetsAt = (await request.json()).resets_at;
            return Response.json({ resets_at: limitResetsAt });
        }
        if (url.pathname === "/fixture-outage") {
            down = (await request.json()).down === true;
            return Response.json({ down });
        }
        // While the gateway is down every call fails as a lost connection.
        if (down) {
            counts.outage = (counts.outage ?? 0) + 1;
            throw new Error("connection refused");
        }
        // The read-only status call Home makes: one row per account the
        // caller key may relay, or only the one account it names, with
        // fields Home must not pass on.
        if (url.pathname === "/v3/admin") {
            const call = await request.json();
            const named = Array.isArray(call?.accounts) ? call.accounts : null;
            if (JSON.stringify(call) !== JSON.stringify({ request: "status", accounts: named ?? [] })
                || named.length > 1) return invalid("admin call");
            if (named.length === 0) counts.statusReads = (counts.statusReads ?? 0) + 1;
            else (counts.accountReads ??= []).push(named[0]);
            const subscription = {
                ...facts(), account: "claude/work", key: null,
                identity: { account_binding: "55".repeat(32), credential_authority: "66".repeat(32),
                    email: "owner@example.invalid", plan: "max" },
                wire_identity: { claude_device_id: "77".repeat(32) },
                profile: { id: "fixture.profile", contract_revision: "r1", consent: "required",
                    review_expires_at_unix_ms: null },
                credential: { status: "ready", generation: 4, access_expires_at_unix_ms: 1,
                    selection_epoch_digest: "88".repeat(32) },
                token: "fixture-not-a-token",
            };
            const rows = [
                { facts: facts(), last_refresh: null },
                { facts: subscription, last_refresh: { outcome: "completed", observed_at_unix_ms: 1, failure_class: null } },
                { facts: { ...facts(), account: "Not An Account" }, last_refresh: null },
            ];
            if (limitResetsAt !== null) rows.push({ facts: facts(second), last_refresh: null });
            if (named.length === 0) return Response.json({ response: "status", rows });
            // The gateway refuses an account it does not custody as the wrong class.
            const row = rows.find(row => row.facts.account === named[0]);
            return Response.json(row ? { response: "status", rows: [row] }
                : { response: "refused", refusal: { reason: "wrong_account_class" } });
        }
        if (url.pathname === "/v3/facts") {
            const { accounts } = await request.json();
            counts.facts++;
            if (accounts.length !== 1 || ![account, second].includes(accounts[0])) return invalid("facts account");
            return Response.json({ facts: [facts(accounts[0])] });
        }
        if (url.pathname === "/v3/reserve") {
            const reservation = await request.json();
            const id = "00000000-0000-4000-8000-" + String(++nextId).padStart(12, "0");
            counts.reservations++;
            reservations.set(id, reservation);
            return Response.json({ instance, id });
        }
        if (url.pathname === "/v3/cancel") {
            const token = await request.json();
            reservations.delete(token.id);
            return Response.json("claimed");
        }
        if (url.pathname === "/v3/attach") {
            const attach = await request.json();
            const sent = transmissions.get(attach.transmission?.id);
            if (attach.transmission?.instance !== instance || !sent) return invalid("attach identity");
            counts.attaches = (counts.attaches ?? 0) + 1;
            return respond(sent.parts, sent.stall, attach.cursor ?? 0);
        }
        if (url.pathname !== "/v3/relay") return invalid("path " + url.pathname);
        const bytes = await request.arrayBuffer();
        const size = new DataView(bytes).getUint32(0);
        const decoder = new TextDecoder();
        const envelope = JSON.parse(decoder.decode(bytes.slice(4, 4 + size)));
        const body = JSON.parse(decoder.decode(bytes.slice(4 + size)));
        const bound = envelope.account === second ? secondBinding : binding;
        if (![account, second].includes(envelope.account) || envelope.expected.account_binding !== bound
            || envelope.url !== "https://api.openai.com/v1/responses") return invalid("custody envelope");
        const [seenInstance, id] = (request.headers.get("plak-gateway-transmission") || "").split(".");
        const summary = body.input.filter(item => item.role === "user").map(textOf).at(-1)?.startsWith(summarize);
        if (!summary && (seenInstance !== instance || !reservations.delete(id))) return invalid("relay reservation");
        if (body.stream !== true || body.store !== false) return invalid("responses lowering");
        if (summary) {
            counts.summaries = (counts.summaries ?? 0) + 1;
            return respond(events(body.model, { text: "Summary of earlier work:\nRequests: done." }), false);
        }
        counts.dispatches++;
        const prompt = body.input.filter(item => item.role === "user").map(textOf).at(-1) ?? "";
        const limited = envelope.account === account && Date.now() < (limitResetsAt ?? 0) * 1000;
        (counts.relayed ??= []).push({ account: envelope.account, limited, prompt });
        if (limited) {
            return respond([JSON.stringify({ error: { type: "usage_limit_reached",
                message: "The usage limit has been reached", resets_at: limitResetsAt } })], false, 0, undefined, 0, 429);
        }
        const step = script(body.input);
        counts.rounds.push({ prompt: prompt.slice(0, 60), tools: (body.tools ?? []).map(tool => tool.name),
            call: step.call?.name ?? step.custom?.name ?? null, output: (() => {
                const item = body.input.at(-1);
                return ["function_call_output", "custom_tool_call_output"].includes(item?.type)
                    ? String(typeof item.output === "string" ? item.output : JSON.stringify(item.output)).slice(0, 300)
                    : null;
            })() });
        const stall = prompt.startsWith("stall");
        const parts = stall ? events(body.model, { text: "streaming..." }).slice(0, 4) : events(body.model, step);
        transmissions.set(id, { parts, stall });
        const child = /Result schema:/.test(body.input.filter(item => item.role === "user").map(textOf).join("\n"));
        const final = body.input.filter(item => item.type === "function_call").at(-1)?.name === "submit_result";
        // The last round of a "tools" turn streams its first text chunk
        // (frame 4: status, created, item, part, delta) and then waits.
        const tools = prompt.startsWith("tools") && step.call === undefined && step.custom === undefined;
        const held = () => (child && (hold === "all" || (hold === "final" && final)))
            || (tools && hold === "tools");
        // Child holds are counted apart: the test waits for one of them.
        const counter = tools ? "heldTools" : "held";
        if (held()) counts[counter] = (counts[counter] ?? 0) + 1;
        return respond(parts, stall, 0, held, tools ? 4 : 0);
    },
};
