import { events } from "./upstream.mjs";
import { frame, dataFrame, providerFixture } from "./provider-fixture.mjs";

const encoder = new TextEncoder();
const json = (value) => encoder.encode(JSON.stringify(value));
const caller = "offline-gateway-fixture";
let relayRequests = 0;

function data(seq, offset, text) {
    const chunk = typeof text === "string" ? encoder.encode(text) : text;
    return dataFrame(seq, offset, chunk);
}

export function journalGateway() {
    const instance = "00000000-0000-4000-8000-000000000001";
    const transmission = { instance, id: "00000000-0000-4000-8000-000000000002" };
    const account = "openai";
    const accountBinding = "11".repeat(32);
    const counts = { reserve: 0, relay: 0, attach: 0, cancel: 0 };
    let frames;
    let finishReader;
    function response(parts, cursor, pending = false) {
        return new Response(new ReadableStream({
            async pull(controller) {
                const part = parts.shift();
                if (part) controller.enqueue(part);
                else if (pending) await new Promise(resolve => { finishReader = resolve; });
                else controller.close();
            },
            cancel() { finishReader?.(); },
        }), { headers: {
            "content-type": "application/vnd.plak.relay-frames",
            "plak-gateway-cursor": String(cursor),
        } });
    }
    return {
        counts,
        async fetch(request) {
            const { pathname } = new URL(request.url);
            if (request.headers.get("plak-gateway-key") !== caller) return new Response(null, {status: 403});
            const refused = () => new Response(null, {status: 400});
            if (pathname === "/versions") return Response.json({ versions: [2, 3], instance });
            if (pathname === "/v3/facts") {
                const { accounts } = await request.json();
                if (accounts.length !== 1 || accounts[0] !== account) return refused();
                return Response.json({ facts: [{
                    account, instance, observed_at_unix_ms: Date.now(),
                    credential: {
                        status: "ready", generation: 1, access_expires_at_unix_ms: null,
                        selection_epoch_digest: null,
                    },
                    identity: {
                        account_binding: accountBinding, credential_authority: "22".repeat(32),
                        email: null, plan: null,
                    },
                    wire_identity: { key_binding: "33".repeat(32) },
                    profile: null,
                    key: { source: "file", fingerprint: "44".repeat(32), env_var: null },
                }] });
            }
            if (pathname === "/v3/reserve") {
                const reservation = await request.json();
                if (++counts.reserve !== 1 || reservation.account !== account ||
                    reservation.deadline_unix_ms <= Date.now()) return refused();
                return Response.json(transmission);
            }
            if (pathname === "/v3/relay") {
                if (++counts.relay !== 1 || counts.reserve !== 1 ||
                    request.headers.get("plak-gateway-transmission") !== instance + "." + transmission.id)
                    return refused();
                const bytes = await request.arrayBuffer();
                const size = new DataView(bytes).getUint32(0);
                const decoder = new TextDecoder();
                const envelope = JSON.parse(decoder.decode(bytes.slice(4, 4 + size)));
                const body = JSON.parse(decoder.decode(bytes.slice(4 + size)));
                if (envelope.account !== account || envelope.expected.account_binding !== accountBinding ||
                    envelope.expected.generation !== 1 || envelope.url !== "https://api.openai.com/v1/responses" ||
                    !envelope.headers.some(([name, value]) => name === "authorization" && value === null) ||
                    body.model !== "gpt-5.6-luna" || !body.stream || body.store ||
                    !JSON.stringify(body.input).includes("first question")) return refused();
                const head = frame(1, json({ status: 200, headers: [
                    ["content-type", btoa("text/event-stream")],
                    ["x-request-id", btoa("req_fixture_1")],
                ] }));
                let offset = 0;
                const chunks = events(body.model, "first café", 1).map((chunk, seq) => {
                    const encoded = data(seq, offset, chunk);
                    offset += chunk.byteLength;
                    return encoded;
                });
                frames = [head, ...chunks, frame(4, json({ outcome: "complete" }))];
                return response(frames.slice(0, 5), 0, true);
            }
            if (pathname === "/v3/attach") {
                const attach = await request.json();
                if (++counts.attach !== 1 || !frames || attach.cursor !== 0 ||
                    attach.transmission.instance !== instance || attach.transmission.id !== transmission.id ||
                    request.headers.get("prefer") !== "wait=0") return refused();
                return response(frames.slice(), 0);
            }
            // The old in-process reader can be cancelled during harness
            // cleanup. Count only a cold owner's conditional cancel.
            if (pathname === "/v3/cancel" && request.headers.get("prefer") === "wait=0") counts.cancel++;
            return refused();
        },
    };
}

export default {
    async fetch(request) {
        const url = new URL(request.url);
        if (url.origin !== "http://gateway.invalid" || request.redirect !== "manual"
            || request.headers.get("plak-gateway-key") !== caller) {
            return new Response(null, { status: 403 });
        }
        if (request.method === "GET" && url.pathname === "/versions") {
            return Response.json({ versions: [2, 3], instance: "00000000-0000-0000-0000-000000000001" });
        }
        if (request.method === "GET" && url.pathname === "/fixture-relay-count") {
            return Response.json(relayRequests);
        }
        if (url.pathname !== "/v3/relay") return providerFixture(request, url);
        relayRequests++;
        if (request.method !== "POST" || url.pathname !== "/v3/relay") {
            return new Response(null, { status: 404 });
        }
        const bytes = await request.arrayBuffer();
        const size = new DataView(bytes).getUint32(0);
        const decoder = new TextDecoder();
        const envelope = JSON.parse(decoder.decode(bytes.slice(4, 4 + size)));
        const mode = decoder.decode(bytes.slice(4 + size));
        if (envelope.account !== "fixture") return providerFixture(request, url, envelope, mode);
        if (envelope.account !== "fixture" || envelope.expected.account_binding !== "11".repeat(32)
            || envelope.expected.generation !== 1 || envelope.method !== "POST"
            || envelope.url !== "https://upstream.invalid/stream" || envelope.body_len !== mode.length
            || JSON.stringify(envelope.headers) !== '[["authorization",null]]') {
            return new Response(null, { status: 400 });
        }
        const head = frame(1, json({ status: mode === "bad-head" ? 101 : 201,
            headers: [["content-type", btoa("text/plain")]] }));
        const frames = [head, data(0, 0, mode === "chunk-limit" ? "longer" : "first")];
        if (mode === "complete") frames.push(data(1, 5, "last"));
        if (mode !== "missing-end") frames.push(frame(4, json({ outcome: "complete" })));
        if (mode === "trailing-bytes") frames.push(Uint8Array.of(0));
        const parts = frames.flatMap(bytes => [bytes.subarray(0, 3), bytes.subarray(3)]);
        return new Response(new ReadableStream({
            async pull(controller) {
                await new Promise(resolve => setTimeout(resolve, 1));
                const part = parts.shift();
                if (part) controller.enqueue(part);
                else controller.close();
            },
        }), { headers: { "content-type": "application/vnd.plak.relay-frames" } });
    },
};
