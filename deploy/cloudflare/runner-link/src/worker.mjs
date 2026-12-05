const ROUTE = /^\/v1\/([a-z0-9-]{1,63})\/([a-f0-9]{64})\/[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const ROLE = "plak-runner-role";
const PROBE = "edge-probe-v1";
const IDLE = "edge-idle-v1";
const READY = "edge-ready-v1";
const READ = "edge-read-v1:";
const CREDIT = "edge-credit-v1";
const WINDOW = 8;
const CHUNK = 32 * 1024;
const decoder = new TextDecoder("utf-8", { fatal: true });
const encoder = new TextEncoder();

function decode(value) {
    if (!/^[a-zA-Z0-9_-]+$/.test(value)) throw new Error("bad Access assertion");
    return Uint8Array.from(atob(value.replaceAll("-", "+").replaceAll("_", "/")), c => c.charCodeAt(0));
}

async function assertAccess(request, env, actor, audience) {
    const token = request.headers.get("cf-access-jwt-assertion");
    if (!token || token.length > 8192) throw new Error("missing Access assertion");
    const [header, payload, signature, rest] = token.split(".");
    if (!signature || rest !== undefined) throw new Error("bad Access assertion");
    const jose = JSON.parse(decoder.decode(decode(header)));
    const claims = JSON.parse(decoder.decode(decode(payload)));
    const issuer = env.ACCESS_ISSUER;
    const now = Math.floor(Date.now() / 1000);
    // Access issues a single audience as a string, several as an array.
    const audiences = typeof claims.aud === "string" ? [claims.aud] : claims.aud;
    if (!/^https:\/\/[a-z0-9-]+\.cloudflareaccess\.com$/.test(issuer)
        || jose.alg !== "RS256" || typeof jose.kid !== "string" || jose.kid.length > 128
        || claims.iss !== issuer || claims.type !== "app"
        || !Array.isArray(audiences) || !audiences.includes(audience)
        || claims.common_name !== actor
        || !Number.isSafeInteger(claims.exp) || claims.exp <= now
        || !Number.isSafeInteger(claims.iat) || claims.iat > now + 30
        || (claims.nbf !== undefined && (!Number.isSafeInteger(claims.nbf) || claims.nbf > now))) {
        throw new Error("Access assertion scope refused");
    }
    const response = await fetch(issuer + "/cdn-cgi/access/certs", {
        redirect: "manual", signal: AbortSignal.timeout(5000),
        cf: { cacheEverything: true, cacheTtl: 60 },
    });
    if (!response.ok) throw new Error("Access verification unavailable");
    const { keys } = await response.json();
    const jwk = keys.find(key => key.kid === jose.kid && key.kty === "RSA" && (key.alg ?? "RS256") === "RS256");
    if (!jwk) throw new Error("Access signing key unavailable");
    const algorithm = { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" };
    const key = await crypto.subtle.importKey("jwk", jwk, algorithm, false, ["verify"]);
    if (!await crypto.subtle.verify(algorithm, key, decode(signature), encoder.encode(header + "." + payload))) {
        throw new Error("Access signature refused");
    }
    return claims.exp * 1000;
}

export default {
    async fetch(request, env) {
        const url = new URL(request.url);
        const match = ROUTE.exec(url.pathname);
        const role = request.headers.get(ROLE);
        const reset = request.method === "POST" && request.headers.get("plak-runner-reset") === "1";
        if (!match || url.search || (role !== "runner" && role !== "host")
            || (!reset && (request.method !== "GET" || request.headers.get("upgrade")?.toLowerCase() !== "websocket"))) {
            return new Response(null, { status: 404 });
        }
        let admission;
        try {
            const policy = JSON.parse(env.LINK_POLICY);
            if (!Object.hasOwn(policy, url.pathname)) return new Response(null, { status: 403 });
            const rule = policy[url.pathname];
            if (!rule.host || !rule.runner || rule.host === rule.runner || !rule.audience
                || !Number.isSafeInteger(rule.generation) || rule.generation < 1) {
                throw new Error("unconfigured route");
            }
            const expires = await assertAccess(request, env, rule[role], rule.audience);
            admission = {
                role, route: url.pathname, generation: rule.generation, reset,
                expires, noReplace: role === "host" && request.headers.get("plak-runner-no-replace") === "1",
            };
        } catch {
            return new Response(null, { status: 403 });
        }
        const link = env.RUNNER_LINK.get(env.RUNNER_LINK.idFromName(match[1] + "/" + match[2]));
        // No Access credentials or caller-provided internal headers cross into the object.
        const headers = { "plak-link-admission": JSON.stringify(admission) };
        if (!reset) headers.upgrade = "websocket";
        return link.fetch("https://runner-link.invalid/admit", { method: reset ? "POST" : "GET", headers });
    },
};

export class RunnerLink {
    constructor(ctx) {
        this.ctx = ctx;
        ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair(PROBE, IDLE));
    }

    async fetch(request) {
        const admission = JSON.parse(request.headers.get("plak-link-admission"));
        return this.ctx.blockConcurrencyWhile(async () => {
            const { role, route, generation, expires, reset, noReplace } = admission;
            const scope = await this.ctx.storage.get("scope");
            if (expires <= Date.now() || generation < (scope?.generation ?? 0)
                || (generation === scope?.generation && route !== scope.route)) {
                return new Response(null, { status: 403 });
            }
            let current = this.ctx.getWebSockets().filter(socket => this.live(socket));
            const expired = current.some(socket => socket.deserializeAttachment().expires <= Date.now());
            const occupied = current.some(socket => socket.deserializeAttachment().role === role);
            if (occupied && noReplace && !expired && !reset) return new Response(null, { status: 409 });
            if (generation !== scope?.generation || reset) {
                await this.ctx.storage.put("scope", { route, generation });
            }
            if (occupied || expired || generation !== scope?.generation || reset) {
                for (const socket of current) this.close(socket);
                current = [];
            }
            if (reset) return new Response(null, { status: 204 });
            const [client, server] = Object.values(new WebSocketPair());
            const peer = current[0];
            const peerTag = peer?.deserializeAttachment();
            const tag = { role, generation, leg: crypto.randomUUID(), peer: peerTag?.leg ?? null, expires, pending: [] };
            this.ctx.acceptWebSocket(server);
            server.serializeAttachment(tag);
            if (peer) {
                if (peerTag.peer !== null) {
                    // An unpaired socket cannot inherit any outstanding bytes.
                    this.close(peer);
                    this.close(server);
                    return new Response(null, { status: 409 });
                }
                peer.serializeAttachment({ ...peerTag, peer: tag.leg });
                try {
                    peer.send(READY);
                    server.send(READY);
                } catch {
                    this.close(peer);
                    this.close(server);
                }
            }
            await this.ctx.storage.setAlarm(Math.min(expires, peerTag?.expires ?? expires));
            return new Response(null, { status: 101, webSocket: client });
        });
    }

    live(socket) {
        const tag = socket.deserializeAttachment();
        return socket.readyState === WebSocket.OPEN && tag !== null;
    }

    peer(tag) {
        return this.ctx.getWebSockets().find(socket => {
            const candidate = socket.deserializeAttachment();
            return this.live(socket) && candidate.generation === tag.generation
                && candidate.leg === tag.peer && candidate.peer === tag.leg
                && candidate.role !== tag.role;
        });
    }

    close(socket) {
        if (!socket) return;
        socket.serializeAttachment(null);
        try { socket.close(1008, "runner link closed"); } catch { /* Already closed. */ }
    }

    webSocketMessage(socket, message) {
        if (!this.live(socket)) return this.close(socket);
        const tag = socket.deserializeAttachment();
        const peer = this.peer(tag);
        try {
            if (!peer) throw new Error("missing peer");
            const peerTag = peer.deserializeAttachment();
            if (Math.min(tag.expires, peerTag.expires) <= Date.now()) throw new Error("expired leg");
            if (peerTag.pending.length > 0 && message === READ + peerTag.pending[0]) {
                peer.serializeAttachment({ ...peerTag, pending: peerTag.pending.slice(1) });
                peer.send(CREDIT);
            } else if (message instanceof ArrayBuffer && message.byteLength > 0
                && message.byteLength <= CHUNK && tag.pending.length < WINDOW) {
                // A peer has to receive the chunk before it can return its credit.
                const receipt = crypto.randomUUID();
                const chunk = new Uint8Array(36 + message.byteLength);
                chunk.set(encoder.encode(receipt));
                chunk.set(new Uint8Array(message), 36);
                socket.serializeAttachment({ ...tag, pending: [...tag.pending, receipt] });
                peer.send(chunk);
            } else {
                throw new Error("invalid or over-budget relay message");
            }
        } catch {
            this.close(peer);
            this.close(socket);
        }
    }

    webSocketClose(socket) {
        const tag = socket.deserializeAttachment();
        if (tag) this.close(this.peer(tag));
        this.close(socket);
    }

    webSocketError(socket) {
        this.webSocketClose(socket);
    }

    async alarm() {
        const sockets = this.ctx.getWebSockets().filter(socket => this.live(socket));
        if (!sockets.length) return;
        const deadline = Math.min(...sockets.map(socket => socket.deserializeAttachment().expires));
        if (deadline <= Date.now()) {
            for (const socket of sockets) this.close(socket);
        } else {
            await this.ctx.storage.setAlarm(deadline);
        }
    }
}
