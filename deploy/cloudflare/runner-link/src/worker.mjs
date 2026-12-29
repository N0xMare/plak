import { KeysUnavailable, verifyAccess } from "../../host/src/access.mjs";

const ROUTE = /^\/v1\/([a-z0-9-]{1,63})\/([a-f0-9]{64})\/[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const ROLE = "plak-runner-role";
const PROBE = "edge-probe-v1";
const IDLE = "edge-idle-v1";
const READY = "edge-ready-v1";
const READ = "edge-read-v1:";
const CREDIT = "edge-credit-v1";
const OPEN = "edge-open-v2:";
// A runner's primary leg reports its machine's load only after this relay
// asks with a `plak-runner-load` header on the upgrade. `2` asks for the
// machine's readings with it; an older runner reads any value as the load.
const LOAD = "edge-load-v1:";
const CHANNEL = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
// Hosted host channels per machine: `MAX_CHANNELS` when it is a positive
// integer, clamped to 256, else 128. A runner's primary leg also declares
// how many channels its uplink serves (`plak-runner-channels`); a runner
// that declares none serves 32, as uplinks before the declaration did.
// And how long one leg may live before the hosted object binds anew.
const DEFAULT_CHANNELS = 128;
const CHANNEL_LIMIT = 256;
const UNDECLARED_RUNNER_CHANNELS = 32;
const HOSTED_TTL = 15 * 60 * 1000;
const WINDOW = 8;
const CHUNK = 32 * 1024;
const encoder = new TextEncoder();
const MAX_LOAD_BYTES = 4096;

// The hosted Worker owns the Access verifier; wrangler bundles it from there.
async function assertAccess(request, env, actor, audience) {
    const claims = await verifyAccess(request, env.ACCESS_ISSUER,
        (claims, audiences) => audiences.includes(audience) && claims.common_name === actor);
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
                channels: role === "runner" && channel === null
                    ? declaredChannels(request.headers.get("plak-runner-channels")) : undefined,
            };
        } catch (error) {
            return new Response(null, { status: error instanceof KeysUnavailable ? 503 : 403 });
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

// The channels a runner's primary leg says its uplink serves: a whole
// number from 1 to the relay's limit, else none.
function declaredChannels(value) {
    if (value === null || !/^[1-9][0-9]{0,2}$/u.test(value)) return undefined;
    const channels = Number(value);
    return channels <= CHANNEL_LIMIT ? channels : undefined;
}

// Hosted channels a runner leg admits: the lower of the deployment's cap
// and the runner's declared one.
function channelCap(env, runnerTag) {
    return Math.min(maxChannels(env), runnerTag.channels ?? UNDECLARED_RUNNER_CHANNELS);
}

// A primary leg's load report: running jobs, the one-minute load average and
// memory in use and in total in bytes, each null when the machine reports
// none. Anything else is not a load report. The readings a newer runner adds
// pass through for Home to decode.
function machineLoad(message) {
    if (typeof message !== "string" || !message.startsWith(LOAD)) return undefined;
    // In bytes, as the native relay counts. No character is less than one.
    if (message.length > MAX_LOAD_BYTES || encoder.encode(message).byteLength > MAX_LOAD_BYTES) return undefined;
    let load;
    try {
        load = JSON.parse(message.slice(LOAD.length));
    } catch {
        return undefined;
    }
    const count = value => value === null || (Number.isSafeInteger(value) && value >= 0);
    const { jobs, load1, mem_used, mem_total, readings } = load ?? {};
    if (!count(jobs) || !count(mem_used) || !count(mem_total)
        || !(load1 === null || (Number.isFinite(load1) && load1 >= 0))) return undefined;
    return { jobs, load1, mem_used, mem_total, sampled_at: Date.now(), readings };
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
            const tag = { role, channel: null, generation, leg: crypto.randomUUID(), peer: peerTag?.leg ?? null, expires,
                pending: [], ...(admission.channels === undefined ? {} : { channels: admission.channels }) };
            this.ctx.acceptWebSocket(server, [tag.leg]);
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
            const headers = role === "runner" ? { "plak-runner-load": "2" } : {};
            return new Response(null, { status: 101, webSocket: client, headers });
        });
    }

    reservations(generation, now) {
        const sockets = this.ctx.getWebSockets().filter(socket => this.live(socket))
            .map(socket => [socket, socket.deserializeAttachment()])
            .filter(([, tag]) => tag.generation === generation && tag.expires > now);
        return {
            runner: sockets.find(([, tag]) => tag.role === "runner" && tag.channel == null),
            hosts: sockets.filter(([, tag]) => tag.role === "host" && tag.channel != null),
        };
    }

    // Hosted presence, admitted like a hosted leg but without one: whether
    // the runner's control leg for this route and generation is live, how
    // many hosted channels it carries, and the load it last reported.
    // Another route's legs read as offline.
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
        const { runner: primary, hosts } = scope?.route === admission.route && scope.generation === admission.generation
            ? this.reservations(admission.generation, now) : { hosts: [] };
        const runner = primary?.[1];
        return Response.json({
            online: runner !== undefined,
            channels: hosts.length,
            cap: runner === undefined ? null : channelCap(this.env, runner),
            load: runner?.load ?? null,
            checked_at: now,
        });
    }

    // A hosted host leg waits for the runner to dial its channel; a runner
    // channel leg pairs with exactly that waiting leg. A host leg past the
    // channel cap is refused at once with `429` and `{used, cap}`, so the
    // hosted object retries shortly instead of waiting for a dial that the
    // runner would never make.
    channel(admission) {
        const { role, generation, expires, channel } = admission;
        const { runner, hosts } = this.reservations(generation, Date.now());
        let peer;
        if (role === "host") {
            if (!runner) return new Response(null, { status: 503 });
            const used = hosts.length;
            const cap = channelCap(this.env, runner[1]);
            if (used >= cap) return Response.json({ used, cap }, { status: 429 });
            peer = runner;
        } else {
            peer = hosts.find(([, tag]) => tag.channel === channel && tag.peer === null
                && runner && (tag.primary ?? runner[1].leg) === runner[1].leg);
            if (!peer) return new Response(null, { status: 404 });
        }
        const [client, server] = Object.values(new WebSocketPair());
        const leg = crypto.randomUUID();
        this.ctx.acceptWebSocket(server, [leg]);
        try {
            if (role === "host") {
                server.serializeAttachment({ role, channel, generation, leg, primary: peer[1].leg,
                    peer: null, expires, pending: [] });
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
            if (role === "runner") this.close(peer[0]);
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

    // Each leg is accepted under its own id as its socket tag, so a relayed
    // chunk reads only its peer's attachment.
    peer(tag) {
        if (tag.peer === null) return undefined;
        return this.ctx.getWebSockets(tag.peer).find(socket => {
            const candidate = socket.deserializeAttachment();
            return socket.readyState === WebSocket.OPEN && candidate !== null
                && candidate.generation === tag.generation
                && candidate.leg === tag.peer && candidate.peer === tag.leg
                && candidate.role !== tag.role;
        });
    }

    close(socket) {
        if (!socket) return;
        const tag = socket.deserializeAttachment();
        if (tag?.role === "runner" && tag.channel == null) {
            for (const waiting of this.ctx.getWebSockets()) {
                const host = waiting.deserializeAttachment();
                if (host?.role === "host" && host.channel != null && host.peer === null
                    && host.generation === tag.generation && (host.primary ?? tag.leg) === tag.leg) {
                    this.close(waiting);
                }
            }
        }
        socket.serializeAttachment(null);
        try { socket.close(1008, "runner link closed"); } catch { /* Already closed. */ }
    }

    webSocketMessage(socket, message) {
        if (!this.live(socket)) return this.close(socket);
        const tag = socket.deserializeAttachment();
        const load = tag.role === "runner" && tag.channel == null ? machineLoad(message) : undefined;
        if (load) return socket.serializeAttachment({ ...tag, load });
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
