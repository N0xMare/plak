import { frame, dataFrame, providerFixture } from "./provider-fixture.mjs";

const encoder = new TextEncoder();
const json = (value) => encoder.encode(JSON.stringify(value));
const caller = "offline-gateway-fixture";
let relayRequests = 0;

function data(seq, offset, text) {
    return dataFrame(seq, offset, encoder.encode(text));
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
