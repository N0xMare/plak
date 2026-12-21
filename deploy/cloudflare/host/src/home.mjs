import { DurableObject } from "cloudflare:workers";
import {
    HomeActivation, HomeTreeRequest, SessionImport, initSync, list_runner_directories, prove_runner_pairing,
    read_session_workspace, validate_runner_workspace,
} from "../plakd_cloudflare.js";
import wasm from "../plakd_cloudflare_bg.wasm";
import { binaryId } from "../binary-id.mjs";
import { RedeliveryFailures, alarmWriter, objectStub, openRunnerLeg, redeliveryDelay, socketHost, sqlHost } from "../adapters.mjs";
import { readGatewayAccount, readGatewayAccounts, readGatewayStatus } from "../gateway.mjs";

const decoder = () => new TextDecoder("utf-8", { fatal: true });

/**
 * Asks every Line in `targets` to stop its processes through `stop` in
 * bounded batches, and answers one wire kind for them all: the kind every
 * Line gave, `accepted` when there is none, else `unknown`. A refusal never
 * skips the Lines after it, and a stop some Lines took is never reported
 * as a refusal. A failed RPC may have reached its Line, so its outcome is
 * `unknown`, unless the Line does not serve stops yet (`not_served`).
 */
export async function stopEachLine(targets, stop) {
    const kinds = [];
    const ask = async line => {
        try {
            const reply = await stop(line);
            kinds.push(reply?.kind === "accepted" || reply?.kind === "refused" ? reply.kind : "unknown");
        } catch (error) {
            kinds.push(/does not implement/i.test(String(error?.message ?? error)) ? "not_served" : "unknown");
        }
    };
    for (let first = 0; first < targets.length; first += 6) {
        await Promise.all(targets.slice(first, first + 6).map(ask));
    }
    return kinds.every(kind => kind === kinds[0]) ? kinds[0] ?? "accepted" : "unknown";
}

/** Partition by saved machine, never by a runner alias that can be re-paired. */
export function processGroups(lines, runner, pins) {
    const groups = new Map();
    for (const [line, { agent, machine }] of Object.entries(lines)) {
        if (!machine) throw new Error("missing process placement");
        if (!groups.has(machine)) {
            const name = machine === runner.runner_id ? runner.name : pins.find(pin => pin.machine === machine)?.name;
            if (!name) throw new Error("unpaired process placement");
            groups.set(machine, { name, runner_id: machine, lines: {} });
        }
        groups.get(machine).lines[line] = agent;
    }
    return groups.size ? [...groups.values()] : [{ ...runner, lines: {} }];
}
const SETTINGS_BYTES = 1_000_000;
const PAIR_BYTES = 4_096;
const DIRECTORIES_BYTES = 16 * 1024;
// A diff echo carries a repository, an observation and one entry.
const SESSION_READ_BYTES = 64 * 1024;
// Nodes one process read or stop asks the Tree about: every node a tree can
// hold, since each child takes one of its 256 attempts, and the root.
const SESSION_LINE_LIMIT = 257;
// Home's own key-value entry per runner: the roots its last listing named.
const ROOTS_KEY = "plak:runner-roots:";
// A restored session's staged root history: `{chunks, trees}` under the
// stage key, its UTF-8 bytes in `<key>:<n>` chunks, and each restored tree's
// stage key under IMPORT_TREE_KEY, so deleting the last such session drops it.
const IMPORT_KEY = "plak:import:";
const IMPORT_TREE_KEY = "plak:import-tree:";
const IMPORT_WORK = "plak:import-work";
const IMPORT_CHUNK = 128 * 1024;
// The largest document an import reads: an object RPC carries the history.
const IMPORT_BYTES = 32 * 1024 * 1024;
// Keys one storage get, put or delete may name.
const STORAGE_KEYS = 128;
const LINE_OWNER_LIMIT = 256;
const ENCODER = new TextEncoder();
const RETRY_MS = 2_000;
const now = () => BigInt(Date.now());
const etag = revision => ({ etag: '"' + revision + '"' });
const response = (status, headers) => new Response(null, { status, headers });
// A refused settings write: 400 with the refusal's reason as its text body.
const invalidSettings = reason => new Response(reason, { status: 400, headers: { "content-type": "text/plain; charset=utf-8" } });
const liveKey = (tree, line) => JSON.stringify([tree, line]);
const PRESENCE_MS = 2_000;
// How long `session_options` waits for the gateway's account list.
const ACCOUNTS_MS = 2_000;
const REVISION = /^(0|[1-9][0-9]{0,19})$/;
const validRevision = value => typeof value === "string" && REVISION.test(value) && BigInt(value) <= 0xffff_ffff_ffff_ffffn;
// The Home methods behind each Tree request Home's sockets route.
const TREE_REQUESTS = {
    new_session: (home, verified, request) => home.newSession(verified, request),
    stop_session: (home, verified, request) => home.stopSession(verified, request),
    close_node: (home, verified, request) => home.closeNode(verified, request),
    interrupt_node: (home, verified, request) => home.interruptNode(verified, request),
    stop_all: (home, verified, request) => home.stopAllTopology(verified, request),
    fork_session: (home, verified, request) => home.forkSession(verified, request),
};

// Retained revisions and row keys cross JS unchanged, even above 2^53.
function decodeWide(json) {
    return JSON.parse(json, (_, value, context) =>
        typeof value === "number" && !Number.isSafeInteger(value)
            ? JSON.rawJSON(context.source) : value);
}

/**
 * The platform under Home's sockets: socket state, sends and closes, the
 * accepted upgrade, the alarm, and calls to Home, Tree and Line objects.
 * `upgraded` receives the client end of each socket accepted.
 */
function wirePlatform(ctx, env, home, arm, upgraded) {
    const encode = JSON.stringify;
    return {
        attachment: socket => {
            const state = socket.deserializeAttachment();
            return state == null ? undefined : encode(state);
        },
        save: (socket, connection) => socket.serializeAttachment(JSON.parse(connection)),
        buffered: socket => socket.readyState === WebSocket.OPEN ? socket.bufferedAmount ?? 0 : undefined,
        send: (socket, frames) => { for (const frame of frames) socket.send(frame); },
        close: (socket, code, reason) => socket.close(code, reason),
        accept: tag => {
            const [client, server] = Object.values(new WebSocketPair());
            ctx.acceptWebSocket(server, [tag]);
            upgraded(client);
            return server;
        },
        randomId: () => crypto.randomUUID(),
        keep: work => ctx.waitUntil(work),
        runnerPresence: async () => encode(await home.runnerPresence()),
        optionAccounts: async () => encode(await home.optionAccounts()),
        sleep: ms => new Promise(resolve => setTimeout(resolve, ms)),
        sockets: () => ctx.getWebSockets(),
        arm: at => arm(BigInt(at)),
        call: async (binding, name, method, args) => {
            const value = await objectStub(env[binding], name)[method](...args);
            return value == null || typeof value === "string" ? value ?? null : encode(value);
        },
        treeRequest: async (kind, verified, request) =>
            encode(await TREE_REQUESTS[kind](home, JSON.parse(verified), JSON.parse(request))),
        stopProcesses: async (verified, stop) =>
            (await home.stopProcesses(JSON.parse(verified), JSON.parse(stop)))?.kind ?? "",
        releaseImport: tree => home.releaseImport(tree),
        submitSession: async (verified, request, images) => encode(await home.submitSession(
            JSON.parse(verified), JSON.parse(request), images ?? null)),
    };
}

function settingsReply(snapshot) {
    return Response.json({ revision: snapshot.revision, document: snapshot.document },
        { headers: etag(snapshot.revision) });
}

/**
 * Live relay presence of each paired runner `{name, machine}`: whether it is
 * online, the hosted channels it carries and, while online, how many it
 * admits (`channel_cap`) and the load the runner last reported (`load`:
 * running jobs, the one-minute load average and memory in use and in total,
 * or null). The route
 * comes from the deployment's `RUNNERS` relay for that name, which must name
 * this home and the pin's machine; anything else, an error or a slow relay
 * reads as offline. Without a relay binding presence is unknown (`null`).
 */
export async function runnerPresence(env, pins, timeout = PRESENCE_MS) {
    const namespace = env.RUNNER_LINK;
    if (!namespace || !env.HOME_ID) {
        return pins.map(({ name, machine }) => ({ name, runner_id: machine, online: null, channels: 0,
            channel_cap: null, load: null }));
    }
    let paired;
    try {
        paired = JSON.parse(env.RUNNERS ?? "{}") ?? {};
    } catch {
        paired = {};
    }
    return Promise.all(pins.map(async ({ name, machine }) => {
        const unknown = { name, runner_id: machine, online: null, channels: 0, channel_cap: null, load: null };
        const offline = { name, runner_id: machine, online: false, channels: 0, channel_cap: null, load: null };
        let timer;
        try {
            const relay = Object.hasOwn(paired, name) ? new URL(paired[name].relay) : null;
            const [, v1, deployment, hashed, home, rest] = relay?.pathname.split("/") ?? [];
            const digest = await crypto.subtle.digest("SHA-256", ENCODER.encode(machine));
            const expected = [...new Uint8Array(digest)].map(byte => byte.toString(16).padStart(2, "0")).join("");
            if (relay?.protocol !== "wss:" || v1 !== "v1" || !deployment || hashed !== expected
                || home !== env.HOME_ID || rest !== undefined) return unknown;
            const stub = namespace.get(namespace.idFromName(deployment + "/" + hashed));
            const reply = await Promise.race([
                stub.fetch("https://runner-link.invalid/hosted-status", {
                    headers: { "plak-link-hosted": JSON.stringify({ route: relay.pathname }) },
                }),
                new Promise((_, reject) => { timer = setTimeout(() => reject(new Error("timeout")), timeout); }),
            ]);
            if (reply.status !== 200) return unknown;
            const { online, channels, cap, load } = await reply.json();
            if (online === true && Number.isSafeInteger(channels) && channels >= 0) {
                // A relay from before the cap or the load was reported names none.
                const channel_cap = Number.isSafeInteger(cap) && cap > 0 ? cap : null;
                return { name, runner_id: machine, online: true, channels, channel_cap,
                    load: load !== null && typeof load === "object" ? load : null };
            }
            return online === false ? offline : unknown;
        } catch {
            return unknown;
        } finally {
            clearTimeout(timer);
        }
    }));
}

async function readBody(body, limit) {
    if (!body) return null;
    const reader = body.getReader();
    try {
        let size = 0;
        const utf8 = decoder();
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

// Home serializes these operations under blockConcurrencyWhile with a fallback
// alarm already armed. One durable intent covers every idempotent chunk batch.
export class ImportStages {
    constructor(storage) { this.storage = storage; }

    async stage({ tree, key, bytes }, reserve) {
        const name = IMPORT_KEY + key;
        const meta = await this.storage.get(name);
        const chunks = meta?.chunks ?? Math.ceil(bytes.length / IMPORT_CHUNK);
        await this.storage.put({ [IMPORT_WORK]: { tree, staging: true }, [IMPORT_TREE_KEY + tree]: key,
            [name]: meta ?? { chunks, trees: [], size: bytes.length } });
        if (!meta) {
            for (let first = 0; first < chunks; first += 8) {
                const batch = {};
                for (let i = first; i < Math.min(chunks, first + 8); i++) {
                    batch[name + ":" + i] = bytes.slice(i * IMPORT_CHUNK, (i + 1) * IMPORT_CHUNK);
                }
                await this.storage.put(batch);
            }
        }
        await this.storage.put(name, { ...meta, chunks, size: meta?.size ?? bytes.length,
            trees: [...(meta?.trees ?? []), tree] });
        const result = reserve();
        await this.resume();
        return result;
    }

    async read(key) {
        const name = IMPORT_KEY + key;
        const meta = await this.storage.get(name);
        if (meta === undefined) return null;
        if (!meta?.chunks || !meta.trees.length) throw new Error("incomplete import");
        const utf8 = decoder();
        let text = "", size = 0;
        for (let first = 0; first < meta.chunks; first += 8) {
            const names = [];
            for (let i = first; i < Math.min(meta.chunks, first + 8); i++) names.push(name + ":" + i);
            const batch = await this.storage.get(names);
            for (const chunkName of names) {
                const chunk = batch.get(chunkName);
                if (!(chunk instanceof Uint8Array) || !chunk.length) throw new Error("missing import chunk");
                size += chunk.length;
                if (size > IMPORT_BYTES - 1024) throw new Error("history exceeds the object RPC limit");
                text += utf8.decode(chunk, { stream: true });
            }
        }
        if (meta.size !== undefined && size !== meta.size) throw new Error("incomplete import");
        return text + utf8.decode();
    }

    async release(tree) {
        await this.storage.put(IMPORT_WORK, { tree, staging: false });
        await this.resume();
    }

    async resume() {
        const work = await this.storage.get(IMPORT_WORK);
        if (!work) return;
        const { tree, staging } = work;
        // A reset after the SQL reservation must preserve its hold. Before
        // that commit no Tree can have received the seed, so undo the stage.
        const reserved = staging && this.storage.sql.exec(
            "SELECT 1 FROM home_new_session WHERE tree_id = ?", tree).toArray().length;
        const reverse = IMPORT_TREE_KEY + tree;
        const key = await this.storage.get(reverse);
        if (!reserved && key !== undefined) {
            const name = IMPORT_KEY + key;
            const meta = await this.storage.get(name);
            const trees = meta?.trees.filter(held => held !== tree);
            if (trees?.length) {
                await this.storage.put(name, { ...meta, trees });
            } else if (meta) {
                const names = Array.from({ length: meta.chunks }, (_, i) => name + ":" + i);
                for (let first = 0; first < names.length; first += STORAGE_KEYS) {
                    await this.storage.delete(names.slice(first, first + STORAGE_KEYS));
                }
                await this.storage.delete(name);
            }
            await this.storage.delete(reverse);
        }
        await this.storage.delete(IMPORT_WORK);
    }
}

/** How many shared catalog documents Home keeps, of every kind, and how large each may be. */
const SHARED_CATALOGS = 32;
const SHARED_CATALOG_BYTES = 1024 * 1024;

/**
 * The Codex and SuperGrok catalog documents Home's lines share (spec 02
 * §4.7), in memory only: an evicted Home or a dropped document only means a
 * live read. The key names the catalog kind, gateway account, account
 * binding, login selection and catalog revision; each document lasts until
 * its catalog window ends. The line that reads one admits it again under
 * its own Ready login.
 */
export class SharedCatalogs {
    #entries = new Map();

    /** The `kind` document kept under `key` while its window lasts, else null. */
    get(kind, key) {
        if (typeof key !== "string") return null;
        key = `${kind}\n${key}`;
        const entry = this.#entries.get(key);
        if (!entry) return null;
        if (entry.expiresAtMs <= Date.now()) {
            this.#entries.delete(key);
            return null;
        }
        return entry.snapshot;
    }

    /** Keeps the `kind` document `snapshot` under `key`, the oldest giving way past the bound. */
    put(kind, key, snapshot) {
        if (typeof key !== "string" || typeof snapshot !== "string") return;
        if (key.length > 1024 || snapshot.length > SHARED_CATALOG_BYTES) return;
        key = `${kind}\n${key}`;
        let expiresAt;
        try {
            expiresAt = JSON.parse(snapshot).expires_at;
        } catch {
            return;
        }
        if (!Number.isSafeInteger(expiresAt) || expiresAt * 1000 <= Date.now()) return;
        this.#entries.delete(key);
        if (this.#entries.size >= SHARED_CATALOGS) this.#entries.delete(this.#entries.keys().next().value);
        this.#entries.set(key, { snapshot, expiresAtMs: expiresAt * 1000 });
    }

    clear() {
        this.#entries.clear();
    }
}

// A retry after the SQL commit must finish notification before Tree can
// retire its publication debt. Never replay stale closure side effects.
export function publishDirectory(activation, wire, frame, applied) {
    const encoded = JSON.stringify({ ...frame, revision: JSON.rawJSON(String(frame.revision)) });
    const kind = JSON.parse(activation.project_directory(encoded));
    if (kind === "applied") applied();
    if (kind === "applied" || kind === "current") wire.tree_changed(frame.stream.src.slice(5));
    return { kind: kind === "current" ? "unchanged" : kind };
}

export class Home extends DurableObject {
    #ready;
    #activation;
    #wire;
    #upgraded;
    #lineOwners = new Map();
    #catalogs = new SharedCatalogs();
    #failures;
    #imports;
    #alarm;

    constructor(ctx, env) {
        super(ctx, env);
        this.#failures = new RedeliveryFailures(ctx.storage);
        this.#imports = new ImportStages(ctx.storage);
        this.#alarm = alarmWriter(ctx.storage);
        this.#ready = ctx.blockConcurrencyWhile(async () => {
            initSync({ module: wasm });
            try {
                this.#activation = new HomeActivation(sqlHost(ctx.storage), crypto.randomUUID(), now());
            } catch (error) {
                // Ingress answers callers a bare 503; the reason, such as
                // storage older than this build reads, is for the operator.
                console.error(`home admission failed: ${String(error?.message ?? error)}`);
                throw error;
            }
            const result = JSON.parse(this.#activation.admission());
            result.revision = BigInt(result.revision);
            if (result.kind === "retry_later") {
                result.supportedRevision = BigInt(result.supportedRevision);
            } else {
                result.generation = BigInt(result.generation);
                this.#wire = this.#activation.sockets(wirePlatform(ctx, env, this,
                    deadline => this.#arm(deadline), client => { this.#upgraded = client; }), binaryId);
                // Protocol Ping requests retain their v14 request id. This
                // separate transport keepalive is answered without waking
                // the object.
                ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
                this.#recheckSocketAllowlist();
                await this.#imports.resume();
                await this.#publishAlarm();
            }
            return result;
        });
    }

    admission() { return this.#ready; }

    #allows(identity) {
        return this.#activation.allows(JSON.stringify(identity), now());
    }

    /** The Worker passes only a verified RPC argument, never client headers. */
    async openWire(identity) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        return JSON.parse(this.#wire.open(JSON.stringify(identity)));
    }

    async fetch(request) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return response(503);
        return this.ctx.blockConcurrencyWhile(async () => {
            const status = await this.#wire.upgrade(new URL(request.url).pathname, request.method,
                request.headers.get("upgrade") ?? undefined);
            if (status !== 101) return response(status);
            const webSocket = this.#upgraded;
            this.#upgraded = undefined;
            await this.#publishAlarm();
            return new Response(null, { status, webSocket });
        });
    }

    async webSocketMessage(socket, message) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return socket.close(1012, "");
        return this.#wire.message(socket, message);
    }

    async webSocketClose(socket, code) {
        if (socket.readyState !== WebSocket.CLOSED) socket.close(code === 1005 || code === 1006 ? 1000 : code, "");
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return;
        this.#wire.closed(socket);
        await this.ctx.blockConcurrencyWhile(() => this.#publishAlarm());
    }

    webSocketError(socket) {
        if (socket.readyState === WebSocket.OPEN) socket.close(1011, "");
    }

    /** Internal socket-registry hook; never independently routed from ingress. */
    closePrincipal(principal) {
        for (const socket of socketHost(this.ctx).sockets(HomeActivation.principal_tag(principal))) {
            this.#closeSocket(socket);
        }
    }

    #closeSocket(socket) {
        // A closing socket may still be returned by getWebSockets.
        if (socket.readyState === WebSocket.OPEN) socket.close(1008, "access revoked");
    }

    #recheckSocketAllowlist() {
        const registry = socketHost(this.ctx);
        const sockets = registry.sockets();
        if (!sockets.length) return;
        const { document } = JSON.parse(this.#activation.settings());
        const principals = new Set(document?.principals);
        for (const socket of sockets) {
            const identity = registry.attachment(socket);
            if (!principals.has(identity?.principal)) this.#closeSocket(socket);
        }
    }

    /** Owner and expiry are separate from browser allowlist admission. */
    async admin(identity, operation, body) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        const owner = this.env.ACCESS_ADMIN_CLIENT_ID ?? "";
        const verified = JSON.stringify(identity);
        if (!HomeActivation.is_owner(verified, owner, now())) return { kind: "refused" };
        switch (operation.kind) {
            case "getSettings": {
                const { revision, text } = JSON.parse(this.#activation.stored_settings());
                return new Response(text ?? "null", { headers: { ...etag(revision), "content-type": "application/json" } });
            }
            case "putSettings": {
                if (!validRevision(operation.expectedRevision)) return response(428);
                const document = await readBody(body, SETTINGS_BYTES);
                if (!HomeActivation.is_owner(verified, owner, now())) return { kind: "refused" };
                if (document === null) return response(400);
                const result = JSON.parse(this.#activation.put_settings(operation.expectedRevision, document, true));
                if (result.kind === "stale") return response(412);
                if (result.kind === "invalid") return invalidSettings(result.reason);
                this.#wire?.settings_changed();
                for (const principal of result.removed) this.closePrincipal(principal);
                return response(204, etag(result.revision));
            }
            case "gatewayStatus":
                return this.#gatewayStatusResponse(false);
            case "refreshGatewayStatus":
                return this.#gatewayStatusResponse(true);
            case "pair":
                return this.#pairRunner(operation.runner, body, admission, verified, owner);
            case "unpair": {
                const { kind } = JSON.parse(this.#activation.unpair_runner(operation.runner));
                if (kind === "unpaired") await this.ctx.storage.delete(ROOTS_KEY + operation.runner);
                return response(kind === "unpaired" ? 204 : kind === "unknown" ? 404 : 409);
            }
            case "testRunnerPin":
                return this.#stageRunnerPin(operation.runner, body);
            case "diagnostics":
                return this.#diagnostics();
            case "exportSession":
                return this.#exportSession(operation.session);
            case "importSession":
                return this.#importSession(identity, body, owner);
            default:
                return response(404);
        }
    }

    /**
     * Proves a candidate runner pairing over the live runner-link relay and
     * records the pin atomically if the pin has not changed since proof start.
     */
    async #pairRunner(runner, body, admission, verified, owner) {
        if (!this.env.RUNNER_LINK || !this.env.HOME_ID || !this.env.RUNNER_EDGE_KEY) {
            return { kind: "unsupported" };
        }
        const raw = await readBody(body, PAIR_BYTES);
        if (raw === null) return response(400);
        let parsed;
        try {
            parsed = JSON.parse(raw);
        } catch {
            return response(400);
        }
        if (typeof parsed?.relay !== "string" || !parsed.relay
            || typeof parsed?.runner_key !== "string" || !parsed.runner_key) {
            return response(400);
        }
        const expected = this.#activation.runner_pin(runner);
        const opener = {
            openRunner: (deployment, machine, route) =>
                openRunnerLeg(this.env.RUNNER_LINK, deployment, machine, route),
        };
        let proved;
        try {
            proved = JSON.parse(await prove_runner_pairing(
                opener,
                this.env.HOME_ID,
                admission.homeId,
                this.env.RUNNER_EDGE_KEY,
                parsed.relay,
                parsed.runner_key,
            ));
        } catch (error) {
            return Response.json({ error: String(error?.message ?? error) }, { status: 422 });
        }
        if (!HomeActivation.is_owner(verified, owner, now())) return { kind: "refused" };
        const applied = this.#activation.apply_pair_proof(runner, expected, JSON.stringify(proved.pin));
        if (!applied) return response(409);
        return Response.json(proved, { status: 200 });
    }

    /**
     * Preview environments only: records a runner pin without the pairing
     * proof, for hosted sessions that never reach the runner (no runner
     * tools). Production builds leave HOME_TEST_HOOKS unset.
     */
    async #stageRunnerPin(runner, body) {
        if (this.env.HOME_TEST_HOOKS !== "enabled") return response(404);
        let pin;
        try {
            pin = await new Response(body).json();
        } catch {
            return response(400);
        }
        if (typeof pin?.machine !== "string" || typeof pin.runner_key !== "string"
            || typeof pin.host_key !== "string" || !/^[A-Za-z0-9._:-]{1,128}$/.test(pin.machine)) {
            return response(400);
        }
        const value = { machine: pin.machine, runner_key: pin.runner_key, host_key: pin.host_key };
        this.ctx.storage.transactionSync(() => this.ctx.storage.sql.exec(
            "INSERT INTO home_runner_pin VALUES(?,?,?) ON CONFLICT DO NOTHING",
            runner, value.machine, JSON.stringify(value),
        ));
        return response(204);
    }

    /**
     * The owner's diagnostics: this build and Home's identity, the gateway's
     * reachability and accounts, each paired runner's presence and last
     * known roots, and each listed session's directory state, undelivered
     * tree requests and consecutive redelivery failures. Reads Home's own
     * state and the same bounded gateway and relay reads as the browser's;
     * no tree or line is woken.
     */
    async #diagnostics() {
        const own = JSON.parse(this.#activation.diagnostics());
        const [runners, gateway, failures] = await Promise.all([
            this.#runnerRows(),
            readGatewayAccounts(this.env.GATEWAY, this.env.GATEWAY_KEY)
                .catch(() => ({ ok: false, body: { gateway: "unreachable" } })),
            this.#failures.counts(),
        ]);
        const { sessions, ...home } = own;
        return Response.json({
            checked_at: Date.now(),
            binary_id: binaryId,
            home,
            gateway: { reachable: gateway.ok, ...gateway.body },
            runners,
            sessions: sessions.map(row => ({ ...row, redelivery_failures: failures.get("tree:" + row.tree_id) ?? 0 })),
        });
    }

    /**
     * The session export document of `session`: its root line's history at
     * the committed head, with the binding, placement and transcript rows a
     * fork copies. Answers 404 for a session this home does not list and 409
     * while a turn or background process holds the root's head.
     */
    async #exportSession(session) {
        const refuse = (error, status, message) => Response.json({ error, message }, { status });
        const found = this.#sessionRow(session);
        if (!found) return refuse("unknown_session", 404, "no such session");
        const source = await objectStub(this.env.TREE, "tree:" + found.tree).forkSource();
        if (!source) return refuse("session_busy", 409, "the session is running; export it once it is idle");
        const reply = await objectStub(this.env.LINE, "line:" + source.source_line).exportHistory(source.source_head);
        if (typeof reply !== "string") return refuse("export_failed", 503, "the root line did not export");
        const exported = this.#activation.export_document(
            session, found.row.title ?? undefined, JSON.stringify(source), reply);
        try {
            const document = exported.document();
            if (document === undefined) {
                return refuse(exported.processes ? "session_processes" : "session_busy", 409, exported.refusal);
            }
            return new Response(document, { headers: { "content-type": "application/json" } });
        } finally {
            exported.free();
        }
    }

    /**
     * Restores a session export document as a new session of this home: its
     * runner must still be paired with the same machine and still admit its
     * workspace, and its settings revision must still be here. The new
     * session's root line seeds from the document's history, staged in Home
     * until that session is deleted. Answers 200 `{kind: "created",
     * session}`, 202 `{kind: "pending", tree_id}` while the tree has not
     * acknowledged its genesis, 409 with the refusal, 413 for an empty or
     * oversized body and 422 for a document this home cannot restore.
     */
    async #importSession(identity, body, owner) {
        const refuse = (error, status, message) => Response.json({ error, message }, { status });
        const text = await readBody(body, IMPORT_BYTES);
        if (text === null) {
            return refuse("invalid_document", 413, `the document is empty or larger than ${IMPORT_BYTES} bytes`);
        }
        let document;
        try {
            document = SessionImport.read(text);
        } catch (error) {
            return refuse("invalid_document", 422, String(error?.message ?? error));
        }
        try {
            const workspace = await this.#placementVerdict(document.runner, document.machine, document.workspace);
            const tree = crypto.randomUUID();
            const request = crypto.randomUUID();
            let stage;
            try {
                stage = { tree, key: document.stage_key, bytes: document.staged_reply() };
            } catch {
                return refuse("invalid_document", 413, "history exceeds the object RPC limit");
            }
            const result = await this.#sendTreeRequest(identity, {}, verified => {
                const moved = document;
                document = undefined;
                return HomeTreeRequest.import(verified, request, moved, workspace, tree, crypto.randomUUID());
            }, false, () => HomeActivation.is_owner(JSON.stringify(identity), owner, now()), stage);
            if (result.kind === "created") {
                return Response.json({ kind: "created", session: result.session_id, tree_id: result.tree_id });
            }
            if (result.kind === "pending" || result.kind === "reserved") {
                return Response.json({ kind: "pending", tree_id: result.tree_id ?? tree }, { status: 202 });
            }
            await this.releaseImport(tree);
            return refuse("import_refused", 409, result.message ?? "this home refused the import");
        } finally {
            document?.free();
        }
    }

    /**
     * Internal Line RPC: a restored session's staged root history for the
     * seed `(line, head, digest)`, as the source line's export reply, or
     * null when nothing is staged for it.
     */
    async stagedExport(line, head, digest) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("Home not admitted");
        if (![line, head, digest].every(part => typeof part === "string")) throw new Error("invalid seed");
        const key = HomeActivation.import_stage_key(line, head, digest);
        return this.#imports.read(key);
    }

    /** Drops `tree`'s hold on its staged history, and the history with its last hold. */
    async releaseImport(tree) {
        await this.ctx.blockConcurrencyWhile(async () => {
            if (await this.ctx.storage.get(IMPORT_TREE_KEY + tree) === undefined) return;
            await this.#arm(now() + BigInt(RETRY_MS));
            await this.#imports.release(tree);
            await this.#publishAlarm();
        });
    }

    async projectDirectory(frame, closedLines = []) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        const value = frame.revision;
        if (!Object.hasOwn(frame, "body") || (typeof value !== "bigint" && !Number.isSafeInteger(value))
            || value < 0 || value > 0xffff_ffff_ffff_ffffn) return { kind: "refused" };
        return publishDirectory(this.#activation, this.#wire, frame, () => {
            if (frame.body === null || frame.body?.status === "closed") {
                for (const key of this.#lineOwners.keys()) {
                    if (JSON.parse(key)[0] === frame.stream.src) this.#lineOwners.delete(key);
                }
                this.#wire.forget_live(frame.stream.src);
            }
            for (const line of closedLines) this.closeLiveStream(frame.stream.src, line);
        });
    }

    /**
     * Whether `tree` owns `line`: asked of the Tree once and kept until the
     * line or tree closes, so a streaming line never wakes its Tree. A
     * refusal or failed check is asked again with the next batch.
     */
    #owns(key, tree, line) {
        let owned = this.#lineOwners.get(key);
        if (owned) return owned;
        if (this.#lineOwners.size >= LINE_OWNER_LIMIT) {
            this.#lineOwners.delete(this.#lineOwners.keys().next().value);
        }
        owned = objectStub(this.env.TREE, tree).hasLine(line).then(found => found === true, error => {
            console.error(`home line check failed: ${tree} ${line}: ${String(error?.message ?? error)}`);
            return false;
        });
        this.#lineOwners.set(key, owned);
        owned.then(found => {
            if (!found && this.#lineOwners.get(key) === owned) this.#lineOwners.delete(key);
        });
        return owned;
    }

    /**
     * A Line's live text, sent directly by the Line. A live observation is
     * not durable evidence. W15 repairs gaps with a Tree snapshot.
     */
    async projectDeltas({ proto, stream, revision, body }) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (proto > 1) return { kind: "retry_later" };
        const line = stream?.src;
        const { tree, deltas } = body ?? {};
        if (proto !== 1 || stream?.dst !== "home"
            || typeof tree !== "string" || !tree.startsWith("tree:") || tree.length <= 5 || tree.length > 64
            || typeof line !== "string" || !line.startsWith("line:") || line.length <= 5 || line.length > 64
            || !Number.isSafeInteger(revision) || revision <= 0
            || !Array.isArray(deltas) || deltas.length > 32) return { kind: "refused" };
        const key = liveKey(tree, line);
        const owned = this.#owns(key, tree, line);
        // A closure while the check was pending also refuses.
        if (!await owned || this.#lineOwners.get(key) !== owned) return { kind: "refused" };
        return { kind: this.#wire.deltas_changed(tree, line, BigInt(revision), JSON.stringify(deltas)) };
    }

    /** The turn and budget label `line`'s model request waits on, or null. */
    liveWait(tree, line) {
        const wait = JSON.parse(this.#wire.live_wait(tree, line));
        return wait && { turn: wait.turn, slots: wait.slots };
    }

    /**
     * A root line's queue view, sent by the line whenever it changes. A
     * later view already held is kept.
     */
    async projectQueue({ tree, line, mark, queue }) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (typeof tree !== "string" || !tree.startsWith("tree:") || tree.length <= 5 || tree.length > 64
            || typeof line !== "string" || !line.startsWith("line:") || line.length <= 5 || line.length > 64
            || !Array.isArray(queue?.items)) return { kind: "refused" };
        return { kind: this.#wire.queue_changed(tree, line, JSON.stringify(mark),
            JSON.stringify({ items: queue.items, paused: Boolean(queue.paused) })) };
    }

    /** Internal hook for a closed line; a later attachment needs a fresh baseline. */
    closeLiveStream(tree, line) {
        this.#lineOwners.delete(liveKey(tree, line));
        this.#wire.forget_live(tree, line);
    }

    /** W15 reads an attached line's newest batch; a missed sequence requires a snapshot. */
    async liveDeltas(identity, tree, line, after) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        const known = Number.isSafeInteger(after) && after >= 0;
        return decodeWide(this.#wire.live_deltas(tree, line, known ? BigInt(after) : undefined));
    }

    async #gatewayStatusResponse(refreshDue = false) {
        return this.#gatewayResponse(await readGatewayStatus(
            this.env.GATEWAY, this.env.GATEWAY_KEY, Date.now, { refreshDue: Boolean(refreshDue) },
        ));
    }

    /** A gateway read with Home's usage rollups and the time it was made. */
    #gatewayResponse({ ok, body }) {
        let usage = null;
        try {
            usage = JSON.parse(this.#activation.usage_rollups(now()));
        } catch { /* degrade cleanly if usage query fails */ }
        const hasUsage = usage && Object.keys(usage["30d"] ?? {}).length > 0;
        const payload = usage && (ok || hasUsage)
            ? { ...body, usage, checked_at: Date.now() }
            : { ...body, checked_at: Date.now() };
        return Response.json(payload, { status: ok ? 200 : 503 });
    }

    /** Internal Line RPC: idempotently record one settled turn's usage rollup. */
    async recordUsage(event) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!event || typeof event !== "object") return { kind: "refused" };
        try {
            return { kind: "applied", inserted: this.#activation.record_usage(JSON.stringify(event), now()) };
        } catch {
            return { kind: "refused" };
        }
    }

    /** Internal Line RPC: idempotently index one root line's committed prose for session search. */
    async indexHistory(batch) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!batch || typeof batch !== "object") return { kind: "refused" };
        try {
            return { kind: "applied", inserted: this.#activation.index_history(JSON.stringify(batch)) };
        } catch {
            return { kind: "refused" };
        }
    }

    /**
     * Internal Line RPC: one read-only session history tool call. Home
     * answers it in a transaction it rolls back; the reply is JSON text.
     */
    async historyTool(call) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("home is not admitted");
        if (typeof call?.tool !== "string") throw new Error("invalid history call");
        return this.#activation.history_tool(JSON.stringify({ tool: call.tool, arguments: call.arguments ?? null }));
    }

    /** Internal Line RPC: the Codex catalog another line of the same login shared under `key`, or null. */
    async codexCatalog(key) {
        const admission = await this.#ready;
        return admission.kind === "admitted" ? this.#catalogs.get("codex", key) : null;
    }

    /** Internal Line RPC: keeps one line's live Codex catalog for the other lines of its login. */
    async shareCodexCatalog(key, snapshot) {
        const admission = await this.#ready;
        if (admission.kind === "admitted") this.#catalogs.put("codex", key, snapshot);
    }

    /** Internal Line RPC: the MCP listing kept under `key` with its health, as JSON text, or null. */
    async mcpListing(key) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted" || typeof key !== "string") return null;
        try {
            return this.#activation.mcp_listing(key, now());
        } catch {
            return null;
        }
    }

    /** Internal Line RPC: records one line's listing of an MCP server, or why it could not list it. */
    async recordMcpListing(key, report) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted" || typeof key !== "string" || typeof report !== "string") return false;
        try {
            return this.#activation.record_mcp_listing(key, report, now());
        } catch {
            return false;
        }
    }

    /** Internal Line RPC: the SuperGrok catalog another line of the same login shared under `key`, or null. */
    async grokCatalog(key) {
        const admission = await this.#ready;
        return admission.kind === "admitted" ? this.#catalogs.get("grok", key) : null;
    }

    /** Internal Line RPC: keeps one line's live SuperGrok catalog for the other lines of its login. */
    async shareGrokCatalog(key, snapshot) {
        const admission = await this.#ready;
        if (admission.kind === "admitted") this.#catalogs.put("grok", key, snapshot);
    }

    /** Internal Line RPC: read staged image attachments for a submitted command. */
    async commandImages(commandId) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("home is not admitted");
        if (typeof commandId !== "string" || !commandId) return "[]";
        return this.#activation.read_command_images(commandId);
    }

    /** Internal Line RPC: reclaim staged image blobs after a command settles. */
    async deleteCommandImages(commandId) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("home is not admitted");
        this.#activation.delete_command_images(commandId);
    }

    /**
     * Read-only gateway reachability and account readiness for an
     * allowlisted browser principal. The deployment's gateway key stays here;
     * the reply carries only enumerated, non-secret status fields.
     */
    async gatewayStatus(identity) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        return this.#gatewayStatusResponse(false);
    }

    /**
     * Explicit browser Refresh: renews due OAuth subscription credentials via
     * fenced `if_due` refresh on the gateway and returns fresh status + live limits.
     */
    async refreshGatewayStatus(identity) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        return this.#gatewayStatusResponse(true);
    }

    /**
     * The fast account list: gateway reachability and each account's
     * readiness from one status read, with no allowance read, so a slow
     * provider cannot delay it. `gatewayAccount` reads each account's limits.
     */
    async gatewayAccounts(identity) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        return this.#gatewayResponse(await readGatewayAccounts(this.env.GATEWAY, this.env.GATEWAY_KEY));
    }

    /**
     * One account's status row and live allowance. `refresh` is the explicit
     * browser Refresh for that account alone: its fenced `if_due` renewal.
     */
    async gatewayAccount(identity, account, refresh = false) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        const { status, body } = await readGatewayAccount(
            this.env.GATEWAY, this.env.GATEWAY_KEY, account, { refreshDue: refresh === true },
        );
        return Response.json({ ...body, checked_at: Date.now() }, { status });
    }

    /** The settings document and its CAS revision, for an allowlisted browser principal. */
    async browserSettings(identity) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        return settingsReply(JSON.parse(this.#activation.settings()));
    }

    /**
     * A browser settings push. It may change everything but `principals` and
     * `line_tools`: both change only through the owner's `PUT /admin/settings`,
     * so a browser session can neither lock itself out, widen access, nor
     * point an MCP server's bearer secret or binding at a server of its own.
     */
    async putBrowserSettings(identity, expectedRevision, body) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        if (!validRevision(expectedRevision)) return response(428);
        const text = await readBody(body, SETTINGS_BYTES);
        if (!this.#allows(identity)) return { kind: "refused" };
        if (text === null) return response(400);
        try {
            // Malformed JSON precedes CAS. Typed edits are checked after CAS.
            JSON.parse(text);
        } catch {
            return response(400);
        }
        const result = JSON.parse(this.#activation.put_settings(expectedRevision, text, false));
        if (result.kind === "stale") return response(412);
        if (result.kind === "invalid") return invalidSettings(result.reason);
        if (result.kind === "refused") return invalidSettings("only the owner may change line_tools");
        this.#wire?.settings_changed();
        return settingsReply(JSON.parse(this.#activation.settings()));
    }

    #runnerPins() {
        return this.ctx.storage.sql.exec("SELECT name, machine FROM home_runner_pin ORDER BY name").toArray()
            .map(({ name, machine }) => ({ name, machine }));
    }

    /**
     * Live relay presence of each paired runner, for an allowlisted browser
     * principal, with the roots that runner's last directory listing named,
     * or `null` when this home has not listed it since it was paired.
     */
    async runnersStatus(identity) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        const runners = await this.#runnerRows();
        return Response.json({ checked_at: Date.now(), runners });
    }

    async #runnerRows() {
        const pins = this.#runnerPins();
        const reads = [];
        for (let i = 0; i < pins.length; i += STORAGE_KEYS) {
            const keys = pins.slice(i, i + STORAGE_KEYS).map(({ name }) => ROOTS_KEY + name);
            reads.push(this.ctx.storage.get(keys));
        }
        const [runners, known] = await Promise.all([runnerPresence(this.env, pins), Promise.all(reads)]);
        return runners.map((row, i) => {
            const seen = known[Math.floor(i / STORAGE_KEYS)].get(ROOTS_KEY + row.name);
            return { ...row, roots: seen?.machine === row.runner_id ? seen.roots : null };
        });
    }

    /**
     * The workspace picker's read, for an allowlisted browser principal: the
     * paired runner `name` lists directories inside its own roots, bounded
     * and read-only, over the relay. `body` is the JSON `{query?, prefix?}`.
     * Answers 404 for a runner this home has not paired and 400 for a body
     * outside its bounds. Every other answer is 200 with the same shape; a
     * runner that cannot list sets `unsupported`, one that did not answer
     * `unavailable`, and a prefix the runner refuses `refused`.
     */
    async runnerDirectories(identity, name, body) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        const request = await readBody(body, DIRECTORIES_BYTES);
        if (!this.#allows(identity)) return { kind: "refused" };
        if (request === null) return response(400);
        const pin = typeof name === "string" ? JSON.parse(this.#activation.runner_pin(name)) : null;
        if (pin === null) return response(404);
        let listed;
        try {
            // A bound connection of its own: concurrent reads never displace each other.
            listed = JSON.parse(await list_runner_directories(
                this.#runnerOpener(), this.env.HOME_ID ?? "", this.env.RUNNER_EDGE_KEY ?? "",
                this.#pairedRoute(name, pin), name, "home:" + crypto.randomUUID(), request,
            ));
        } catch {
            listed = { kind: "unavailable" };
        }
        const reply = fields => Response.json({ runner: name, roots: [], entries: [], truncated: false, ...fields });
        switch (listed.kind) {
            case "invalid":
                return response(400);
            case "listed": {
                const { roots, entries, truncated } = listed;
                const seen = { machine: pin.machine, roots };
                if (JSON.stringify(await this.ctx.storage.get(ROOTS_KEY + name)) !== JSON.stringify(seen)) {
                    await this.ctx.storage.put(ROOTS_KEY + name, seen);
                }
                return reply({ roots, entries, truncated });
            }
            case "refused":
                return reply({ refused: listed.reason });
            case "unsupported":
                return reply({ unsupported: true });
            default:
                return reply({ unavailable: true });
        }
    }

    #runnerOpener() {
        return {
            openRunner: (deployment, machine, route) =>
                openRunnerLeg(this.env.RUNNER_LINK, deployment, machine, route),
        };
    }

    /**
     * The deployment's `RUNNERS` route for `name` as a one-runner document,
     * or "" when it no longer names the machine this home pinned.
     */
    #pairedRoute(name, pin) {
        try {
            const configured = JSON.parse(this.env.RUNNERS ?? "{}");
            if (Object.hasOwn(configured ?? {}, name) && configured[name]?.machine_id === pin.machine) {
                return JSON.stringify({ [name]: configured[name] });
            }
        } catch { /* No usable route: the runner is unavailable. */ }
        return "";
    }

    /**
     * The paired runner's `workspace.validate` verdict on a creation
     * request's workspace, read before the reservation; `unchecked` for a
     * caller Home would refuse, an unpaired runner or no answer.
     */
    async #workspaceVerdict(identity, request) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted" || !this.#allows(identity)) return JSON.stringify({ kind: "unchecked" });
        return this.#placementVerdict(request?.runner?.name, request?.runner?.runner_id, request?.workspace);
    }

    /**
     * Runner `name`'s `workspace.validate` verdict on `workspace`; `unchecked`
     * when `name` is not paired with `machine` or the runner did not answer.
     */
    async #placementVerdict(name, machine, workspace) {
        const unchecked = JSON.stringify({ kind: "unchecked" });
        try {
            const pin = typeof name === "string" ? JSON.parse(this.#activation.runner_pin(name)) : null;
            if (pin === null || pin.machine !== machine || typeof workspace !== "string") return unchecked;
            return await validate_runner_workspace(
                this.#runnerOpener(), this.env.HOME_ID ?? "", this.env.RUNNER_EDGE_KEY ?? "",
                this.#pairedRoute(name, pin), name, "home:" + crypto.randomUUID(), workspace,
            );
        } catch {
            return unchecked;
        }
    }

    /** The session's tree id and its directory row, or null for a session this home does not hold. */
    #sessionRow(session) {
        const tree = typeof session === "string" ? this.#activation.find_session_tree(session) : null;
        if (!tree) return null;
        const row = JSON.parse(this.#activation.directory())
            .find(entry => entry.stream?.src === "tree:" + tree)?.body;
        return row?.session === session ? { tree, row } : null;
    }

    /**
     * The runner line of each node of `tree` that `node` selects, keyed by
     * line id, with the agent it belongs to: `root` or the child's id. A
     * node the tree does not hold is `null`.
     */
    async #sessionLines(tree, node) {
        const stub = objectStub(this.env.TREE, "tree:" + tree);
        const selected = await stub.processTargets(node ?? null);
        if (!Array.isArray(selected)) throw new Error("missing process targets");
        if (!selected.length) return null;
        // Never a silent subset: a read or stop names every line or fails.
        if (selected.length > SESSION_LINE_LIMIT) throw new Error("tree exceeds its node bound");
        const lines = {};
        for (const entry of selected) {
            if (entry.line_id === null) continue;
            const agent = entry.parent_agent_id === null ? "root" : entry.agent_id;
            lines[entry.line_id] = { agent, machine: entry.runner_id };
        }
        return lines;
    }

    /**
     * A session-scoped workspace or process read for an allowlisted browser
     * principal: `route` is one of `files/list`, `files/read`,
     * `files/search`, `changes/status`, `changes/diff` and `processes`,
     * and `body` the browser's JSON. Home resolves the runner and the
     * workspace from the session record, and a child `node` through the
     * session's Tree; the browser never names either. The answer is JSON:
     * `200` with the route's body, or a refusal status with `{error}`.
     */
    async sessionRead(identity, session, route, body) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        const request = await readBody(body, SESSION_READ_BYTES);
        if (!this.#allows(identity)) return { kind: "refused" };
        const refuse = (error, status) => Response.json({ error }, { status });
        if (request === null) return refuse("invalid_request", 400);
        const found = this.#sessionRow(session);
        if (!found) return refuse("unknown_session", 404);
        const runner = found.row.runner;
        if (typeof runner?.name !== "string" || typeof runner.workspace_root !== "string"
            || typeof runner.workspace_cwd !== "string") return refuse("no_workspace", 422);
        let node;
        try {
            node = JSON.parse(request)?.node;
        } catch { /* The read itself refuses the body. */ }
        const placement = { root: runner.workspace_root, cwd: runner.workspace_cwd };
        let lines;
        if (typeof node === "string" || route === "processes") {
            try {
                lines = await this.#sessionLines(found.tree, typeof node === "string" ? node : undefined);
            } catch {
                return refuse("io", 502);
            }
            if (lines === null) return refuse("unknown_node", 404);
        }
        const read = async ({ name, runner_id, lines }) => {
            const pin = JSON.parse(this.#activation.runner_pin(name));
            if (pin === null || pin.machine !== runner_id) throw new Error("runner unavailable");
            return JSON.parse(await read_session_workspace(
                this.#runnerOpener(), this.env.HOME_ID ?? "", this.env.RUNNER_EDGE_KEY ?? "",
                this.#pairedRoute(name, pin), name, "home:" + crypto.randomUUID(),
                route, JSON.stringify({ ...placement, lines }), request,
            ));
        };
        try {
            if (route !== "processes") {
                const answer = await read(runner);
                return Response.json(answer.body, { status: answer.status });
            }
            const groups = processGroups(lines, runner, this.#runnerPins());
            const processes = [];
            let bytes = ENCODER.encode('{"processes":[]}').length;
            for (let first = 0; first < groups.length; first += 6) {
                const batch = await Promise.all(groups.slice(first, first + 6).map(read));
                for (const answer of batch) {
                    if (answer.status !== 200) return Response.json(answer.body, { status: answer.status });
                    for (const process of answer.body.processes) {
                        bytes += ENCODER.encode(JSON.stringify(process)).length + (processes.length ? 1 : 0);
                        if (bytes > 256 * 1024) return refuse("too_large", 422);
                        processes.push(process);
                    }
                }
            }
            return Response.json({ processes });
        } catch {
            return refuse("runner_unavailable", 503);
        }
    }

    /**
     * The wire's `stop_processes` and `stop_topology_node_processes`:
     * `{tree_id, agent, id, interrupt}` from the attachment, where `agent`
     * is null for the root and `id` a process `<line>:p<n>`, or null for
     * every process of the node (of the whole session for the root). Home
     * finds each line through the Tree and asks that Line's
     * `stopProcesses({id, interrupt})`, which owns the stop. Answers a wire
     * reply kind: `accepted`, `unknown_node`, `refused`, `unknown`, or
     * `not_served` while a Line does not stop processes yet.
     */
    async stopProcesses(identity, request) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        const { tree_id: tree, agent = null, id = null, interrupt = false } = request ?? {};
        const listed = typeof tree === "string"
            && JSON.parse(this.#activation.directory()).some(entry => entry.stream?.src === "tree:" + tree);
        if (!listed) return { kind: "unknown_node" };
        let lines;
        try {
            lines = await this.#sessionLines(tree, agent ?? undefined);
        } catch {
            return { kind: "unknown" };
        }
        if (lines === null) return { kind: "unknown_node" };
        let targets = Object.keys(lines);
        if (id !== null) {
            const line = typeof id === "string" ? /^(.+):p[1-9][0-9]{0,9}$/.exec(id)?.[1] : undefined;
            if (!line || !Object.hasOwn(lines, line)) return { kind: "unknown_node" };
            targets = [line];
        }
        const kind = await stopEachLine(targets,
            line => objectStub(this.env.LINE, "line:" + line).stopProcesses({ id, interrupt }));
        return { kind };
    }

    /** Wire `session_options`: presence and last reported roots by runner name. */
    async runnerPresence() {
        const rows = await this.#runnerRows();
        return Object.fromEntries(rows.map(({ name, runner_id, online, roots }) => [name, { runner_id, online, roots }]));
    }

    /**
     * Wire `session_options`: each gateway account and whether it is ready,
     * from the fast account list. `null` when the gateway is unconfigured,
     * refuses or does not answer within `timeout`, so a slow gateway never
     * delays the answer by more than that.
     */
    async optionAccounts(timeout = ACCOUNTS_MS) {
        let timer;
        try {
            const read = await Promise.race([
                readGatewayAccounts(this.env.GATEWAY, this.env.GATEWAY_KEY),
                new Promise(resolve => { timer = setTimeout(() => resolve(null), timeout); }),
            ]);
            const rows = read?.ok ? read.body.accounts : null;
            return Array.isArray(rows) ? rows.map(({ account, ready }) => ({ account, ready })) : null;
        } catch {
            return null;
        } finally {
            clearTimeout(timer);
        }
    }

    /**
     * Internal Tree RPC: each runner Home holds a proven pin for that the
     * deployment still routes to the pinned machine, as JSON
     * `{name: stable runner id}`, or `null` when Home is not admitted.
     */
    async pairedRunners() {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return "null";
        const paired = {};
        for (const { name, machine } of this.#runnerPins()) {
            if (this.#pairedRoute(name, { machine })) paired[name] = machine;
        }
        return JSON.stringify(paired);
    }

    /** Internal Tree/Line RPC. This is not a browser or admin ingress route. */
    async settingsAt(revision) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        return JSON.parse(this.#activation.settings_at(BigInt(revision)));
    }

    /**
     * The session directory for an admitted identity. Only the workerd test
     * harnesses call it; wire clients read it through Home's socket routing.
     */
    async directory(identity) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        const rows = JSON.parse(this.#activation.directory(), (key, value, context) =>
            key === "revision" && !Number.isSafeInteger(value) && /^\d+$/.test(context?.source ?? "")
                ? BigInt(context.source) : value);
        return { kind: "directory", rows };
    }

    async newSession(identity, request) {
        const workspace = await this.#workspaceVerdict(identity, request);
        return this.#sendTreeRequest(identity, request, (verified, input) =>
            HomeTreeRequest.create(verified, input, crypto.randomUUID(), crypto.randomUUID(), workspace));
    }

    /** The wire supplies the source Tree's fork source and its line's export digest. */
    forkSession(identity, request) {
        return this.#sendTreeRequest(identity, request, (verified, input) =>
            HomeTreeRequest.fork(verified, input, crypto.randomUUID(), crypto.randomUUID()));
    }

    /** W15 supplies the verified identity and the exact turn from the attachment. */
    stopSession(identity, request) {
        return this.#sendTreeRequest(identity, request, (verified, input) => HomeTreeRequest.stop(verified, input));
    }

    /** `images` is the staged images' JSON text, or null without any. */
    submitSession(identity, request, images = null) {
        return this.#sendTreeRequest(identity, request, (verified, input) =>
            HomeTreeRequest.submit(verified, input, images), true);
    }

    closeNode(identity, request) {
        return this.#sendTreeRequest(identity, request, (verified, input) =>
            HomeTreeRequest.close_node(verified, input));
    }

    interruptNode(identity, request) {
        return this.#sendTreeRequest(identity, request, (verified, input) =>
            HomeTreeRequest.interrupt_node(verified, input));
    }

    stopAllTopology(identity, request) {
        return this.#sendTreeRequest(identity, request, (verified, input) =>
            HomeTreeRequest.stop_all(verified, input));
    }

    async #sendTreeRequest(identity, request, parse, draft = false, admits = () => this.#allows(identity), stage) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        let input;
        try {
            if (!admits()) return { kind: "refused" };
            input = parse(JSON.stringify(identity), JSON.stringify(request));
        } catch {
            return { kind: "refused" };
        }
        try {
            const reserve = () => {
                try {
                    return JSON.parse(this.#activation.reserve(input, now()));
                } catch {
                    console.warn("home.tree_request.reserve_failed");
                    return { kind: "refused" };
                }
            };
            const result = await this.ctx.blockConcurrencyWhile(async () => {
                try {
                    // Arm before committing an outbox entry that must survive a reset.
                    await this.#arm(now() + BigInt(RETRY_MS));
                } catch {
                    console.warn("home.tree_request.arm_failed");
                    return { kind: "refused" };
                }
                return stage ? this.#imports.stage(stage, () => admits() ? reserve() : { kind: "refused" }) : reserve();
            });
            const sending = result.kind === "pending" || result.kind === "reserved";
            if (sending) await this.#deliverToTree("tree:" + (result.tree_id ?? request.tree_id));
            await this.ctx.blockConcurrencyWhile(async () => {
                try {
                    await this.#publishAlarm();
                } catch {
                    console.warn("home.tree_request.publish_alarm_failed");
                }
            });
            if (sending) {
                const receipt = reserve();
                return receipt.kind === "pending" && result.kind === "reserved" ? result : receipt;
            }
            return draft ? { ...result, duplicate: true } : result;
        } finally {
            input.free();
        }
    }

    async #deliverToTree(dst) {
        const { batch, ack } = JSON.parse(this.#activation.pending_delivery(dst));
        if (!batch.length) return;
        const frame = batch[0];
        let response;
        try {
            response = await objectStub(this.env.TREE, dst).deliver(frame.stream, batch, ack);
        } catch {
            // The Tree may have committed even though its reply did not arrive.
            response = { kind: "retry_later" };
        }
        const reply = Array.isArray(response) ? response[0] : response;
        if (reply?.kind === "receipt") {
            try {
                const receipt = reply.body;
                if (receipt?.settlement?.kind === "applied" && !Object.hasOwn(receipt.settlement, "body")) {
                    receipt.settlement.body = null;
                }
                const result = JSON.parse(this.#activation.settle_delivery(JSON.stringify(receipt), now()));
                if (result.invalid_applied) console.warn("home.tree_delivery.invalid_applied_body");
                if (result.settled) {
                    await this.#failures.settled(dst);
                    return;
                }
            } catch {
                // An invalid receipt envelope cannot acknowledge the outbox head.
                console.warn("home.tree_delivery.receipt_settlement_failed");
            }
        } else if (reply?.kind !== "gap" && reply?.kind !== "retry_later") {
            console.warn("home.tree_delivery.unexpected_reply");
        }
        const delay = redeliveryDelay(RETRY_MS, await this.#failures.failed(dst));
        this.#activation.retry_delivery(dst, BigInt(frame.seq), now() + BigInt(delay));
    }

    async #arm(deadline) {
        const current = await this.ctx.storage.getAlarm();
        if (current === null || BigInt(current) > deadline) {
            await this.#alarm.write(Number(deadline));
        }
    }

    #publishAlarm() {
        const deadline = this.#wire.alarm();
        return this.#alarm.write(deadline === undefined ? null : Number(deadline));
    }

    async alarm() {
        this.#alarm.fired();
        const admitted = await this.#ready;
        if (admitted.kind !== "admitted") return;
        await this.ctx.blockConcurrencyWhile(() => this.#imports.resume());
        this.#recheckSocketAllowlist();
        this.#wire.sweep();
        try {
            this.#activation.sweep(now());
        } catch {
            console.warn("home.retention.sweep_failed");
        }
        const due = JSON.parse(this.#activation.due_deliveries(now()));
        if (due.length) {
            // Every delivery starts before the first reply, so each is one hop
            // deeper than this alarm, not than a request that arrived since.
            await this.ctx.blockConcurrencyWhile(async () => {
                await this.#arm(now() + BigInt(RETRY_MS));
                return { sent: Promise.all(due.map(dst => this.#deliverToTree(dst))) };
            }).then(({ sent }) => sent);
        }
        await this.#wire.retry();
        await this.ctx.blockConcurrencyWhile(() => this.#publishAlarm());
    }
}
