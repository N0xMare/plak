const ROUTE = /^\/v1\/([a-z0-9-]{1,63})\/([a-f0-9]{64})\/[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const ROLE = "plak-runner-role";
const PROBE = "edge-probe-v1";
const IDLE = "edge-idle-v1";
const READY = "edge-ready-v1";
const READ = "edge-read-v1:";
const CREDIT = "edge-credit-v1";
const OPEN = "edge-open-v2:";
const CHANNEL = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
// Hosted host channels per machine: `MAX_CHANNELS` when it is a positive
// integer, clamped to 256, else 64. And how long one leg may live before the
// hosted object binds anew.
const DEFAULT_CHANNELS = 64;
const CHANNEL_LIMIT = 256;
const HOSTED_TTL = 15 * 60 * 1000;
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
            const channel = request.headers.get("plak-runner-channel");
            if (channel !== null && (role !== "runner" || reset || !CHANNEL.test(channel))) {
                return new Response(null, { status: 404 });
            }
            admission = {
                role, route: url.pathname, generation: rule.generation, reset, channel,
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

// Hosted host objects reach this object only through a Durable Object
// binding in the hosted Worker. Bind this namespace to no other script: any
// script holding the binding is relay ingress for hosted channels. The
// binding carries no endpoint key; endpoints still authenticate each other.
// A deployment may shorten, never lengthen, a hosted leg's lifetime.
function hostedTtl(env) {
    const ttl = Number(env.HOSTED_TTL_MS);
    return Number.isSafeInteger(ttl) && ttl > 0 ? Math.min(ttl, HOSTED_TTL) : HOSTED_TTL;
}

function maxChannels(env) {
    const channels = Number(env.MAX_CHANNELS);
    return Number.isSafeInteger(channels) && channels > 0 ? Math.min(channels, CHANNEL_LIMIT) : DEFAULT_CHANNELS;
}

function hostedAdmission(request, env) {
    const { route } = JSON.parse(request.headers.get("plak-link-hosted"));
    const policy = JSON.parse(env.LINK_POLICY);
    const rule = typeof route === "string" && ROUTE.test(route) && Object.hasOwn(policy, route)
        ? policy[route] : undefined;
    if (rule?.hosted !== true || !Number.isSafeInteger(rule.generation) || rule.generation < 1) return undefined;
    return { role: "host", route, generation: rule.generation, reset: false, channel: crypto.randomUUID(),
        hosted: true, expires: Date.now() + hostedTtl(env), noReplace: true };
}

export class RunnerLink {
    constructor(ctx, env) {
        this.ctx = ctx;
        this.env = env;
        ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair(PROBE, IDLE));
    }

    async fetch(request) {
        const path = new URL(request.url).pathname;
        if (path === "/hosted-status") return this.hostedStatus(request);
        let admission;
        try {
            admission = path === "/hosted"
                ? hostedAdmission(request, this.env)
                : JSON.parse(request.headers.get("plak-link-admission"));
        } catch {
            admission = undefined;
        }
        if (!admission || request.headers.get("upgrade")?.toLowerCase() !== "websocket" && !admission.reset) {
            return new Response(null, { status: 403 });
        }
        return this.ctx.blockConcurrencyWhile(async () => {
            const { role, route, generation, expires, reset, noReplace } = admission;
            const scope = await this.ctx.storage.get("scope");
            if (expires <= Date.now() || generation < (scope?.generation ?? 0)
                || (generation === scope?.generation && route !== scope.route)) {
                return new Response(null, { status: 403 });
            }
            if (admission.channel && generation === scope?.generation && !reset) {
                return this.channel(admission);
            }
            if (admission.channel) return new Response(null, { status: 409 });
            const all = this.ctx.getWebSockets().filter(socket => this.live(socket));
            let current = all.filter(socket => socket.deserializeAttachment().channel == null);
            const expired = current.some(socket => socket.deserializeAttachment().expires <= Date.now());
            const occupied = current.some(socket => socket.deserializeAttachment().role === role);
            if (occupied && noReplace && !expired && !reset) return new Response(null, { status: 409 });
            if (generation !== scope?.generation || reset) {
                await this.ctx.storage.put("scope", { route, generation });
                // A new generation or reset retires every leg, channels too.
                for (const socket of all) this.close(socket);
                current = [];
            }
            if (occupied || expired) {
                for (const socket of current) this.close(socket);
                current = [];
            }
            if (reset) return new Response(null, { status: 204 });
            const [client, server] = Object.values(new WebSocketPair());
            const peer = current[0];
            const peerTag = peer?.deserializeAttachment();
            const tag = { role, channel: null, generation, leg: crypto.randomUUID(), peer: peerTag?.leg ?? null, expires, pending: [] };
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
            await this.lowerAlarm(Math.min(expires, peerTag?.expires ?? expires));
            return new Response(null, { status: 101, webSocket: client });
        });
    }

    // Hosted presence, admitted like a hosted leg but without one: whether
    // the runner's control leg for this route and generation is live, and how
    // many hosted channels it carries. Another route's legs read as offline.
    async hostedStatus(request) {
        let admission;
        try {
            admission = hostedAdmission(request, this.env);
        } catch {
            admission = undefined;
        }
        if (!admission || request.method !== "GET" || request.headers.has("upgrade")) {
            return new Response(null, { status: 403 });
        }
        const scope = await this.ctx.storage.get("scope");
        const now = Date.now();
        const tags = scope?.route === admission.route && scope.generation === admission.generation
            ? this.ctx.getWebSockets().filter(socket => this.live(socket))
                .map(socket => socket.deserializeAttachment())
                .filter(tag => tag.generation === admission.generation && tag.expires > now)
            : [];
        return Response.json({
            online: tags.some(tag => tag.role === "runner" && tag.channel == null),
            channels: new Set(tags.filter(tag => tag.channel != null).map(tag => tag.channel)).size,
            checked_at: now,
        });
    }

    // A hosted host leg waits for the runner to dial its channel; a runner
    // channel leg pairs with exactly that waiting leg.
    channel(admission) {
        const { role, generation, expires, channel } = admission;
        const live = this.ctx.getWebSockets().filter(socket => this.live(socket));
        const tags = live.map(socket => [socket, socket.deserializeAttachment()]);
        let peer;
        if (role === "host") {
            // Legs admitted before channels existed carry no channel field.
            const runner = tags.find(([, tag]) => tag.role === "runner" && tag.channel == null
                && tag.expires > Date.now());
            if (!runner) return new Response(null, { status: 503 });
            if (tags.filter(([, tag]) => tag.channel != null && tag.role === "host").length >= maxChannels(this.env)) {
                return new Response(null, { status: 429 });
            }
            peer = runner;
        } else {
            peer = tags.find(([, tag]) => tag.role === "host" && tag.channel === channel && tag.peer === null);
            if (!peer) return new Response(null, { status: 404 });
        }
        const [client, server] = Object.values(new WebSocketPair());
        const leg = crypto.randomUUID();
        this.ctx.acceptWebSocket(server);
        try {
            if (role === "host") {
                server.serializeAttachment({ role, channel, generation, leg, peer: null, expires, pending: [] });
                peer[0].send(OPEN + channel);
            } else {
                const [hostSocket, hostTag] = peer;
                server.serializeAttachment({ role, channel, generation, leg, peer: hostTag.leg,
                    expires: Math.min(expires, hostTag.expires), pending: [] });
                hostSocket.serializeAttachment({ ...hostTag, peer: leg });
                hostSocket.send(READY);
                server.send(READY);
            }
        } catch {
            this.close(server);
            return new Response(null, { status: 409 });
        }
        return this.lowerAlarm(Math.min(expires, peer[1].expires))
            .then(() => new Response(null, { status: 101, webSocket: client }));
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

    // The one alarm is the earliest leg expiry: a new leg only lowers it.
    async lowerAlarm(at) {
        const current = await this.ctx.storage.getAlarm();
        if (current === null || at < current) await this.ctx.storage.setAlarm(at);
    }

    // Retire only the expired legs and their peers; other pairs, such as
    // the primary pair and live channels, keep running.
    async alarm() {
        const now = Date.now();
        for (const socket of this.ctx.getWebSockets().filter(socket => this.live(socket))) {
            const tag = socket.deserializeAttachment();
            if (tag && tag.expires <= now) {
                this.close(this.peer(tag));
                this.close(socket);
            }
        }
        const remaining = this.ctx.getWebSockets().filter(socket => this.live(socket));
        if (remaining.length) {
            await this.ctx.storage.setAlarm(Math.min(...remaining.map(socket => socket.deserializeAttachment().expires)));
        }
    }
}
