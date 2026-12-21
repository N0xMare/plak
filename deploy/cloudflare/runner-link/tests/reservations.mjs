import assert from "node:assert/strict";
import worker, { RunnerLink } from "../src/worker.mjs";

const route = `/v1/test/${"a".repeat(64)}/${crypto.randomUUID()}`;
const issuer = "https://team.cloudflareaccess.com";
const env = { ACCESS_ISSUER: issuer, LINK_POLICY: JSON.stringify({
    [route]: { host: "host", runner: "runner", audience: "relay", generation: 1 },
}) };
const now = Math.floor(Date.now() / 1000);
const encode = value => Buffer.from(JSON.stringify(value)).toString("base64url");
const assertion = [encode({ kid: "test", alg: "RS256" }), encode({ iss: issuer, aud: "relay", type: "app",
    common_name: "runner", iat: now, exp: now + 60 }), "AA"].join(".");
const admit = token => worker.fetch(new Request("https://example.invalid" + route, { headers: {
    upgrade: "websocket", "plak-runner-role": "runner", "cf-access-jwt-assertion": token,
} }), env);
globalThis.fetch = async () => new Response(null, { status: 503 });
assert.equal((await admit("invalid")).status, 403);
assert.equal((await admit(assertion)).status, 503);

class Socket {
    readyState = WebSocket.OPEN;
    serializeAttachment(tag) { this.tag = tag; }
    deserializeAttachment() { return this.tag; }
    send() { throw new Error("send failed"); }
    close() { this.readyState = WebSocket.CLOSED; }
}
globalThis.WebSocketPair = class { client = {}; server = new Socket(); };
const sockets = [];
const link = Object.assign(Object.create(RunnerLink.prototype), {
    env: { MAX_CHANNELS: 1 },
    ctx: { getWebSockets: () => sockets, acceptWebSocket: socket => sockets.push(socket) },
});
const admission = { generation: 1, expires: Date.now() + 60000, peer: null };
function add(tag) {
    const socket = new Socket();
    socket.serializeAttachment({ ...admission, ...tag });
    sockets.push(socket);
    return socket;
}
const primary = add({ role: "runner", leg: "primary" });
const host = { role: "host", primary: "primary", channel: "channel" };
add({ ...host, expires: 0 });
const dial = { ...admission, role: "runner", channel: host.channel };
assert.equal(link.channel(dial).status, 404);
assert.equal(link.channel({ ...admission, ...host }).status, 409);
assert.equal(sockets.at(-1).tag, null);
assert.ok(link.live(primary));
const waiting = add(host);
assert.equal(link.channel(dial).status, 409);
assert.equal(waiting.tag, null);
assert.equal(sockets.at(-1).tag, null);
const ready = add(host);
ready.send = () => {};
assert.equal(link.channel(dial).status, 409);
assert.equal(ready.tag, null);
assert.equal(sockets.at(-1).tag, null);
const next = add(host);
const paired = add({ ...host, peer: "other" });
link.webSocketClose(primary);
assert.equal(next.tag, null);
assert.ok(link.live(paired));
