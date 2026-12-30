import { DurableObject } from "cloudflare:workers";
import {
    HomeActivation, CatalogCache, home_body_limit, home_probe_route, home_probe_status,
    home_process_groups, home_publication, home_stop_each, initSync,
} from "../plakd_cloudflare.js";
import wasm from "../plakd_cloudflare_bg.wasm";
import { binaryId } from "../binary-id.mjs";
import { alarmWriter, objectStub, openRunnerLeg, sqlHost } from "../adapters.mjs";

const init = () => initSync({ module: wasm });
const now = () => BigInt(Date.now());
const encode = JSON.stringify;
const decode = JSON.parse;
const refused = () => ({ kind: "refused" });
const stopFailure = error => /does not implement/i.test(String(error?.message ?? error)) ? "not_served" : "unknown";

// The offline harnesses call the same Rust operations outside a Home DO.
export async function stopEachLine(lines, stop) {
    init();
    return decode(await home_stop_each(lines, async line => {
        try { return encode((await stop(line))?.kind); } catch (error) { return encode(stopFailure(error)); }
    }));
}
export function processGroups(lines, runner, pins) {
    init();
    const targets = Object.entries(lines).map(([line_id, { agent, machine }]) =>
        ({ line_id, agent_id: agent, parent_agent_id: agent === "root" ? null : "root", runner_id: machine }));
    return decode(home_process_groups(encode(targets), runner.name, runner.runner_id,
        encode(Object.fromEntries(pins.map(pin => [pin.machine, pin.name])))));
}
const directoryFrame = frame => encode({ ...frame, revision: JSON.rawJSON(String(frame.revision)) });
export function publishDirectory(activation, wire, frame, applied) {
    init();
    return { kind: decode(home_publication(activation.project_directory(directoryFrame(frame)), applied,
        () => wire.tree_changed(frame.stream.src.slice(5)))) };
}
export class SharedCatalogs {
    #cache;
    constructor() { init(); this.#cache = new CatalogCache(); }
    get(kind, key) { return this.#cache.get(kind, key, now()) ?? null; }
    put(kind, key, snapshot) { this.#cache.put(kind, key, snapshot, now()); }
    clear() { this.#cache.clear(); }
}

// The relay probe is a namespace fetch, not a runner channel.
async function probe(env, name, machine) {
    const namespace = env.RUNNER_LINK;
    if (!namespace || !env.HOME_ID) return null;
    const relay = decode(env.RUNNERS ?? "{}")?.[name]?.relay;
    if (typeof relay !== "string") return null;
    const target = decode(home_probe_route(relay, env.HOME_ID, machine));
    if (!target) return null;
    const [key, route] = target;
    const reply = await namespace.get(namespace.idFromName(key)).fetch("https://runner-link.invalid/hosted-status", {
        headers: { "plak-link-hosted": encode({ route }) },
    });
    return reply.status === 200 ? reply.text() : null;
}

// The e2e harness probes a scripted namespace outside the object.
export async function runnerPresence(env, pins, timeout = 2_000) {
    init();
    return Promise.all(pins.map(async ({ name, machine }) => {
        let timer;
        try {
            const raw = await Promise.race([probe(env, name, machine).catch(() => null),
                new Promise(resolve => { timer = setTimeout(resolve, timeout); })]);
            const status = decode(home_probe_status(raw ?? ""));
            return { name, runner_id: machine, online: status?.online ?? null, channels: status?.channels ?? 0,
                channel_cap: status?.channel_cap ?? null, load: status?.load ?? null };
        } finally { clearTimeout(timer); }
    }));
}

function ports(ctx, env, alarm, upgraded) {
    return {
        attachment: socket => encode(socket.deserializeAttachment() ?? undefined),
        save: (socket, state) => socket.serializeAttachment(decode(state)),
        buffered: socket => socket.readyState === WebSocket.OPEN ? socket.bufferedAmount ?? 0 : undefined,
        send: (socket, frames) => { for (const frame of frames) socket.send(frame); },
        close: (socket, code, reason) => socket.close(code, reason),
        accept: tag => {
            const [client, server] = Object.values(new WebSocketPair());
            ctx.acceptWebSocket(server, [tag]);
            upgraded(client);
            return server;
        },
        sockets: () => ctx.getWebSockets(),
        revoke: tag => {
            for (const socket of ctx.getWebSockets(tag)) {
                if (socket.readyState === WebSocket.OPEN) socket.close(1008, "access revoked");
            }
        },
        randomId: () => crypto.randomUUID(),
        jitter: base => Math.floor(Math.random() * base),
        keep: work => ctx.waitUntil(work),
        sleep: ms => new Promise(resolve => setTimeout(resolve, ms)),
        arm: async at => {
            const current = await ctx.storage.getAlarm();
            if (current === null || current > at) await alarm.write(at);
        },
        write: at => alarm.write(at),
        gateway: env.GATEWAY,
        openRunner: (...args) => openRunnerLeg(env.RUNNER_LINK, ...args),
        presence: (name, machine) => probe(env, name, machine),
        call: async (binding, name, method, args) => {
            try {
                const value = await objectStub(env[binding], name)[method](...args);
                return value == null || typeof value === "string" ? value ?? null : encode(value);
            } catch (error) {
                if (method === "stopProcesses") return encode({ kind: stopFailure(error) });
                throw error;
            }
        },
    };
}

async function readBody(body, limit) {
    if (!body) return null;
    const reader = body.getReader();
    try {
        let size = 0;
        const utf8 = new TextDecoder("utf-8", { fatal: true });
        let text = "";
        for (;;) {
            const { value, done } = await reader.read();
            if (done) break;
            size += value.byteLength;
            if (size > limit) {
                await reader.cancel();
                return null;
            }
            text += utf8.decode(value, { stream: true });
        }
        return text + utf8.decode();
    } catch {
        return null;
    } finally {
        reader.releaseLock();
    }
}

export class Home extends DurableObject {
    #ready;
    #actor;
    #alarm;
    #upgraded;

    constructor(ctx, env) {
        super(ctx, env);
        this.#alarm = alarmWriter(ctx.storage);
        this.#ready = ctx.blockConcurrencyWhile(async () => {
            init();
            const platform = ports(ctx, env, this.#alarm, client => { this.#upgraded = client; });
            try {
                this.#actor = new HomeActivation(sqlHost(ctx.storage), platform, encode({
                    binary: binaryId, owner: env.ACCESS_ADMIN_CLIENT_ID ?? "", preview: env.HOME_TEST_HOOKS === "enabled",
                    home: env.HOME_ID ?? "", edge: env.RUNNER_EDGE_KEY ?? "", relay: Boolean(env.RUNNER_LINK),
                    gateway: typeof env.GATEWAY?.fetch === "function" ? env.GATEWAY_KEY ?? "" : "",
                }), env.RUNNERS ?? "");
            } catch (error) {
                console.error(`home admission failed: ${String(error?.message ?? error)}`);
                throw error;
            }
            const result = decode(this.#actor.admission());
            result.revision = BigInt(result.revision);
            if (result.kind === "retry_later") result.supportedRevision = BigInt(result.supportedRevision);
            else {
                result.generation = BigInt(result.generation);
                ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
                await this.#actor.start();
            }
            return result;
        });
    }

    admission() { return this.#ready; }
    async #run(call, fallback) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return fallback === undefined ? admission : fallback;
        return call(this.#actor);
    }
    openWire(identity) { return this.#run(a => decode(a.open(encode(identity)))); }
    async fetch(request) {
        if ((await this.#ready).kind !== "admitted") return new Response(null, { status: 503 });
        return this.ctx.blockConcurrencyWhile(async () => {
            const status = await this.#actor.upgrade(new URL(request.url).pathname, request.method,
                request.headers.get("upgrade") ?? undefined);
            if (status !== 101) return new Response(null, { status });
            const webSocket = this.#upgraded;
            this.#upgraded = undefined;
            await this.#actor.publish_alarm();
            return new Response(null, { status, webSocket });
        });
    }
    async webSocketMessage(socket, message) {
        if ((await this.#ready).kind !== "admitted") return socket.close(1012, "");
        return this.#actor.message(socket, message);
    }
    async webSocketClose(socket, code) {
        if (socket.readyState !== WebSocket.CLOSED) socket.close(code === 1005 || code === 1006 ? 1000 : code, "");
        if ((await this.#ready).kind !== "admitted") return;
        this.#actor.closed(socket);
        await this.#actor.publish_alarm();
    }
    webSocketError(socket) { if (socket.readyState === WebSocket.OPEN) socket.close(1011, ""); }
    alarm() { this.#alarm.fired(); return this.#run(a => a.alarm()); }

    #http(identity, operation, body, admin = false) {
        return this.#run(async actor => {
            const verified = encode(identity);
            if (!actor.authorizes(verified, admin)) return refused();
            const limit = home_body_limit(operation.kind ?? "");
            const input = limit ? await readBody(body, limit) : null;
            const [metadata, content] = await actor.http(admin, verified, encode(operation), input);
            const reply = decode(metadata);
            if (reply.kind !== "http") return reply;
            const headers = new Headers();
            if (reply.revision !== null) headers.set("etag", `"${reply.revision}"`);
            if (content !== null) headers.set("content-type", reply.plain ? "text/plain; charset=utf-8" : "application/json");
            return new Response(content, { status: reply.status, headers });
        });
    }
    admin(id, op, body) { return this.#http(id, op, body, true); }
    browserSettings(id) { return this.#http(id, { kind: "getSettings" }); }
    putBrowserSettings(id, expectedRevision, body) { return this.#http(id, { kind: "putSettings", expectedRevision }, body); }
    gatewayStatus(id) { return this.#http(id, { kind: "gatewayStatus" }); }
    refreshGatewayStatus(id) { return this.#http(id, { kind: "refreshGatewayStatus" }); }
    gatewayAccounts(id) { return this.#http(id, { kind: "gatewayAccounts" }); }
    gatewayAccount(id, account, refresh = false) { return this.#http(id, { kind: "gatewayAccount", account, refresh }); }
    signIn(id, step, body) { return this.#http(id, { kind: "signIn", step }, body); }
    runnersStatus(id) { return this.#http(id, { kind: "runnersStatus" }); }
    machines(id) { return this.#http(id, { kind: "machines" }); }
    machine(id, runner) { return this.#http(id, { kind: "machine", runner }); }
    runnerDirectories(id, runner, body) { return this.#http(id, { kind: "runnerDirectories", runner }, body); }
    // One of the project operations the ingress decided: its kind and fields.
    projects(id, op, body) { return this.#http(id, op, body); }
    sessionRead(id, session, route, body) { return this.#http(id, { kind: "sessionRead", session, route }, body); }

    stagedExport(line, head, digest) { return this.#run(a => a.staged_export(line, head, digest) ?? null); }
    releaseImport(tree) { return this.#run(a => a.release_import(tree)); }
    projectDirectory(frame, closed = []) {
        return this.#run(a => {
            const n = frame.revision;
            if (!Object.hasOwn(frame, "body") || (typeof n !== "bigint" && !Number.isSafeInteger(n))
                || n < 0 || n > 0xffff_ffff_ffff_ffffn) return refused();
            return { kind: decode(a.project_directory(directoryFrame(frame), encode(closed))) };
        });
    }
    projectDeltas(frame) { return this.#run(async a => ({ kind: await a.project_deltas(encode(frame)) })); }
    projectQueue(frame) { return this.#run(a => ({ kind: a.project_queue(encode(frame)) })); }
    liveWait(tree, line) {
        const wait = decode(this.#actor.live_wait(tree, line));
        return wait && { turn: wait.turn, slots: wait.slots };
    }
    closeLiveStream(tree, line) { this.#actor.close_live_stream(tree, line); }
    liveDeltas(id, tree, line, after) {
        const known = Number.isSafeInteger(after) && after >= 0;
        return this.#run(a => decode(a.live_deltas(encode(id), tree, line, known ? BigInt(after) : undefined),
            (_, v, ctx) => typeof v === "number" && !Number.isSafeInteger(v) ? JSON.rawJSON(ctx.source) : v));
    }
    #insert(method, input) {
        return this.#run(a => {
            try { return { kind: "applied", inserted: a[method](encode(input)) }; } catch { return refused(); }
        });
    }
    recordUsage(event) { return this.#insert("record_usage", event); }
    indexHistory(batch) { return this.#insert("index_history", batch); }
    historyTool(call) { return this.#run(a => a.history_tool(encode(call))); }
    codexCatalog(key) { return this.#run(a => a.catalog("codex", key) ?? null, null); }
    shareCodexCatalog(key, snapshot) { return this.#run(a => a.share_catalog("codex", key, snapshot)); }
    grokCatalog(key) { return this.#run(a => a.catalog("grok", key) ?? null, null); }
    shareGrokCatalog(key, snapshot) { return this.#run(a => a.share_catalog("grok", key, snapshot)); }
    mcpListing(key) { return this.#run(a => a.mcp_listing(key) ?? null, null); }
    recordMcpListing(key, report) { return this.#run(a => a.record_mcp_listing(key, report), false); }
    commandImages(id) { return this.#run(a => a.command_images(id)); }
    deleteCommandImages(id) { return this.#run(a => a.delete_command_images(id)); }
    runnerPresence() { return this.#run(async a => decode(await a.runner_presence())); }
    optionAccounts(timeout = 2_000) { return this.#run(async a => decode(await a.option_accounts(timeout))); }
    pairedRunners() { return this.#run(a => a.paired_runners(), "null"); }
    settingsAt(revision) { return this.#run(a => decode(a.settings_at(BigInt(revision)))); }
    directory(id) {
        return this.#run(a => decode(a.directory(encode(id)), (key, v, ctx) => key === "revision"
            && !Number.isSafeInteger(v) && /^\d+$/.test(ctx?.source ?? "") ? BigInt(ctx.source) : v));
    }
    #request(kind, id, request, images) {
        return this.#run(async a => {
            try { return decode(await a.request(kind, encode(id), encode(request), images)); } catch { return refused(); }
        });
    }
    newSession(id, request) { return this.#request("new", id, request); }
    forkSession(id, request) { return this.#request("fork", id, request); }
    stopSession(id, request) { return this.#request("stop", id, request); }
    submitSession(id, request, images = null) { return this.#request("submit", id, request, images); }
    closeNode(id, request) { return this.#request("close", id, request); }
    interruptNode(id, request) { return this.#request("interrupt", id, request); }
    stopAllTopology(id, request) { return this.#request("all", id, request); }
    stopProcesses(id, request) { return this.#request("processes", id, request); }
}
