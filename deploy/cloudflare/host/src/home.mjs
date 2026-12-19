import { DurableObject } from "cloudflare:workers";
import {
    HomeActivation, HomeTreeRequest, SessionImport, initSync, list_runner_directories, prove_runner_pairing,
    read_session_workspace, validate_runner_workspace,
} from "../plakd_cloudflare.js";
import wasm from "../plakd_cloudflare_bg.wasm";
import { binaryId } from "../binary-id.mjs";
import { RedeliveryFailures, objectStub, openRunnerLeg, redeliveryDelay, socketHost, sqlHost } from "../adapters.mjs";
import { readGatewayAccount, readGatewayAccounts, readGatewayStatus } from "../gateway.mjs";
import { WireSockets, validMark } from "./wire.mjs";

const DECODER = new TextDecoder("utf-8", { fatal: true });

/**
 * Asks every Line in `targets` to stop its processes through `stop`, one
 * after another, and answers one wire kind for them all: the kind every
 * Line gave, `accepted` when there is none, else `unknown`. A refusal never
 * skips the Lines after it, and a stop some Lines took is never reported
 * as a refusal. A failed RPC may have reached its Line, so its outcome is
 * `unknown`, unless the Line does not serve stops yet (`not_served`).
 */
export async function stopEachLine(targets, stop) {
    const kinds = [];
    for (const line of targets) {
        try {
            const reply = await stop(line);
            kinds.push(reply?.kind === "accepted" || reply?.kind === "refused" ? reply.kind : "unknown");
        } catch (error) {
            kinds.push(/does not implement/i.test(String(error?.message ?? error)) ? "not_served" : "unknown");
        }
    }
    return kinds.every(kind => kind === kinds[0]) ? kinds[0] ?? "accepted" : "unknown";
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
const IMPORT_CHUNK = 128 * 1024;
// The largest document an import reads: an object RPC carries the history.
const IMPORT_BYTES = 32 * 1024 * 1024;
// Keys one storage get, put or delete may name.
const STORAGE_KEYS = 128;
const LIVE_BATCH_BYTES = 64 * 1024;
const LIVE_STREAM_LIMIT = 64;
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
const principalSet = principals => JSON.stringify([...new Set(principals)].sort());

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
        const chunks = [];
        for (;;) {
            const { value, done } = await reader.read();
            if (done) break;
            size += value.byteLength;
            if (size > limit) {
                await reader.cancel();
                return null;
            }
            chunks.push(value);
        }
        const bytes = new Uint8Array(size);
        let offset = 0;
        for (const chunk of chunks) {
            bytes.set(chunk, offset);
            offset += chunk.byteLength;
        }
        return DECODER.decode(bytes);
    } catch {
        return null;
    } finally {
        reader.releaseLock();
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

export class Home extends DurableObject {
    #ready;
    #activation;
    #wire;
    #liveDeltas = new Map();
    #liveWaits = new Map();
    #lineOwners = new Map();
    #catalogs = new SharedCatalogs();
    #failures;

    constructor(ctx, env) {
        super(ctx, env);
        this.#failures = new RedeliveryFailures(ctx.storage);
        this.#ready = ctx.blockConcurrencyWhile(async () => {
            initSync({ module: wasm });
            this.#activation = new HomeActivation(sqlHost(ctx.storage), crypto.randomUUID(), now());
            const result = JSON.parse(this.#activation.admission());
            result.revision = BigInt(result.revision);
            if (result.kind === "retry_later") {
                result.supportedRevision = BigInt(result.supportedRevision);
            } else {
                result.generation = BigInt(result.generation);
                this.#wire = new WireSockets(ctx, env, this, this.#activation, result.generation, HomeActivation,
                    deadline => this.#arm(BigInt(deadline)));
                this.#recheckSocketAllowlist();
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
        return this.#wire.open(identity);
    }

    async fetch(request) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return response(503);
        return this.ctx.blockConcurrencyWhile(async () => {
            const upgrade = await this.#wire.fetch(request, deadline => this.#arm(BigInt(deadline)));
            if (upgrade.status === 101) await this.#publishAlarm();
            return upgrade;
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
                const snapshot = JSON.parse(this.#activation.settings());
                return Response.json(snapshot.document, { headers: etag(snapshot.revision) });
            }
            case "putSettings": {
                if (typeof operation.expectedRevision !== "string"
                    || !/^(0|[1-9][0-9]{0,19})$/.test(operation.expectedRevision)) return response(428);
                const document = await readBody(body, SETTINGS_BYTES);
                if (!HomeActivation.is_owner(verified, owner, now())) return { kind: "refused" };
                if (document === null) return response(400);
                const result = JSON.parse(this.#activation.put_settings(operation.expectedRevision, document, true));
                if (result.kind === "stale") return response(412);
                if (result.kind === "invalid") return invalidSettings(result.reason);
                this.#wire?.settingsChanged();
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
        const pins = this.#runnerPins();
        const keys = pins.slice(0, STORAGE_KEYS).map(({ name }) => ROOTS_KEY + name);
        const [runners, gateway, failures, known] = await Promise.all([
            runnerPresence(this.env, pins),
            readGatewayAccounts(this.env.GATEWAY, this.env.GATEWAY_KEY)
                .catch(() => ({ ok: false, body: { gateway: "unreachable" } })),
            this.#failures.counts(),
            keys.length ? this.ctx.storage.get(keys) : new Map(),
        ]);
        const { sessions, ...home } = own;
        return Response.json({
            checked_at: Date.now(),
            binary_id: binaryId,
            home,
            gateway: { reachable: gateway.ok, ...gateway.body },
            runners: runners.map(row => {
                const seen = known.get(ROOTS_KEY + row.name);
                return { ...row, roots: seen?.machine === row.runner_id ? seen.roots : null };
            }),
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
            await this.#stageImport(document.stage_key, document.staged_reply(), tree);
            const result = await this.#sendTreeRequest(identity, {}, verified =>
                HomeTreeRequest.import(verified, request, document, workspace, tree, crypto.randomUUID()),
                false, () => HomeActivation.is_owner(JSON.stringify(identity), owner, now()));
            if (result.kind === "created") {
                return Response.json({ kind: "created", session: result.session_id, tree_id: result.tree_id });
            }
            if (result.kind === "pending" || result.kind === "reserved") {
                return Response.json({ kind: "pending", tree_id: result.tree_id ?? tree }, { status: 202 });
            }
            await this.releaseImport(tree);
            return refuse("import_refused", 409, result.message ?? "this home refused the import");
        } finally {
            document.free();
        }
    }

    /** Stages `reply` under `key` for `tree`, once per key. */
    async #stageImport(key, reply, tree) {
        await this.ctx.blockConcurrencyWhile(async () => {
            const meta = await this.ctx.storage.get(IMPORT_KEY + key) ?? { chunks: 0, trees: [] };
            if (!meta.chunks) {
                const bytes = ENCODER.encode(reply);
                const chunks = {};
                for (let at = 0; at < bytes.length; at += IMPORT_CHUNK) {
                    chunks[IMPORT_KEY + key + ":" + meta.chunks++] = bytes.slice(at, at + IMPORT_CHUNK);
                    if (Object.keys(chunks).length === STORAGE_KEYS) {
                        await this.ctx.storage.put(chunks);
                        for (const name of Object.keys(chunks)) delete chunks[name];
                    }
                }
                if (Object.keys(chunks).length) await this.ctx.storage.put(chunks);
            }
            meta.trees = [...new Set([...meta.trees, tree])];
            await this.ctx.storage.put({ [IMPORT_KEY + key]: meta, [IMPORT_TREE_KEY + tree]: key });
        });
    }

    /**
     * Internal Line RPC: a restored session's staged root history for the
     * seed `(line, head, digest)`, as the source line's export reply, or
     * null when nothing is staged for it.
     */
    async stagedExport(line, head, digest) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (![line, head, digest].every(part => typeof part === "string")) return null;
        const key = HomeActivation.import_stage_key(line, head, digest);
        const meta = await this.ctx.storage.get(IMPORT_KEY + key);
        if (!meta?.chunks) return null;
        const parts = [];
        for (let first = 0; first < meta.chunks; first += STORAGE_KEYS) {
            const names = [];
            for (let index = first; index < Math.min(meta.chunks, first + STORAGE_KEYS); index++) {
                names.push(IMPORT_KEY + key + ":" + index);
            }
            const read = await this.ctx.storage.get(names);
            for (const name of names) {
                const chunk = read.get(name);
                if (!(chunk instanceof Uint8Array)) return null;
                parts.push(chunk);
            }
        }
        const bytes = new Uint8Array(parts.reduce((size, part) => size + part.byteLength, 0));
        let offset = 0;
        for (const part of parts) {
            bytes.set(part, offset);
            offset += part.byteLength;
        }
        return DECODER.decode(bytes);
    }

    /** Drops `tree`'s hold on its staged history, and the history with its last hold. */
    async releaseImport(tree) {
        await this.ctx.blockConcurrencyWhile(async () => {
            const key = await this.ctx.storage.get(IMPORT_TREE_KEY + tree);
            if (typeof key !== "string") return;
            const meta = await this.ctx.storage.get(IMPORT_KEY + key) ?? { chunks: 0, trees: [] };
            const trees = meta.trees.filter(held => held !== tree);
            await this.ctx.storage.delete(IMPORT_TREE_KEY + tree);
            if (trees.length) {
                await this.ctx.storage.put(IMPORT_KEY + key, { ...meta, trees });
                return;
            }
            const names = [IMPORT_KEY + key];
            for (let index = 0; index < meta.chunks; index++) names.push(IMPORT_KEY + key + ":" + index);
            for (let first = 0; first < names.length; first += STORAGE_KEYS) {
                await this.ctx.storage.delete(names.slice(first, first + STORAGE_KEYS));
            }
        });
    }

    async projectDirectory(frame, closedLines = []) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        const value = frame.revision;
        if (!Object.hasOwn(frame, "body") || (typeof value !== "bigint" && !Number.isSafeInteger(value))
            || value < 0 || value > 0xffff_ffff_ffff_ffffn) return { kind: "refused" };
        const encoded = JSON.stringify({ ...frame, revision: JSON.rawJSON(String(value)) });
        const kind = JSON.parse(this.#activation.project_directory(encoded));
        if (kind === "applied") {
            if (frame.body === null || frame.body?.status === "closed") {
                for (const live of [this.#liveDeltas, this.#liveWaits]) {
                    for (const [key, held] of live) {
                        if (held.tree === frame.stream.src) live.delete(key);
                    }
                }
                for (const key of this.#lineOwners.keys()) {
                    if (JSON.parse(key)[0] === frame.stream.src) this.#lineOwners.delete(key);
                }
                this.#wire.forgetQueues(frame.stream.src);
            }
            for (const line of closedLines) this.closeLiveStream(frame.stream.src, line);
            this.#wire.refresh(frame.stream.src.slice(5), true);
        }
        return { kind };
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
        const [chunk] = deltas;
        if (deltas.length === 1 && (chunk?.kind === "queued" || chunk?.kind === "started")) {
            return { kind: this.#requestWait(tree, key, revision, chunk) };
        }
        const previous = this.#liveDeltas.get(key);
        if (previous && revision <= previous.revision) return { kind: "unchanged" };
        this.#liveDeltas.delete(key);
        if (this.#liveDeltas.size >= LIVE_STREAM_LIMIT) {
            this.#liveDeltas.delete(this.#liveDeltas.keys().next().value);
        }
        const oversized = ENCODER.encode(JSON.stringify(deltas)).byteLength > LIVE_BATCH_BYTES;
        let prefix;
        if (!oversized && deltas.length === 1 && chunk?.kind === "text"
            && typeof chunk.text === "string" && typeof chunk.turn === "string" && chunk.turn.length <= 128) {
            const prior = previous?.prefix;
            const size = ENCODER.encode(chunk.text).byteLength;
            // A Line numbers each model response's text as its own segment,
            // so a later round's text starts a new live row instead of
            // extending committed prose; a settled segment is committed or
            // about to be. An unnumbered chunk is a Line that predates
            // segments: a commit absorbs the text it sent before it.
            const segment = Number.isSafeInteger(chunk.segment) ? chunk.segment : null;
            const settled = chunk.settled === true;
            prefix = prior?.turn === chunk.turn && prior.segment === segment && revision === previous.revision + 1
                && prior.bytes + size <= LIVE_BATCH_BYTES
                ? { start: prior.start, turn: chunk.turn, segment, settled, text: prior.text + chunk.text,
                    bytes: prior.bytes + size }
                : { start: revision, turn: chunk.turn, segment, settled, text: chunk.text, bytes: size };
        }
        this.#liveDeltas.set(key, { tree, revision, deltas: oversized ? null : deltas, prefix });
        this.#wire.refresh(tree.slice(5), false, true);
        return { kind: oversized ? "snapshot_required" : "applied" };
    }

    /**
     * Whether a Line's turn waits for a slot in its account's request
     * budget (`queued`, with the budget's label) or went on (`started`).
     * Latest-wins per line, in a revision sequence apart from its text.
     */
    #requestWait(tree, key, revision, { kind, turn, slots }) {
        if (typeof turn !== "string" || turn.length > 128
            || (kind === "queued" && (typeof slots !== "string" || slots.length > 128))) return "refused";
        const previous = this.#liveWaits.get(key);
        if (previous && revision <= previous.revision) return "unchanged";
        this.#liveWaits.delete(key);
        if (this.#liveWaits.size >= LIVE_STREAM_LIMIT) {
            this.#liveWaits.delete(this.#liveWaits.keys().next().value);
        }
        this.#liveWaits.set(key, { tree, revision, turn, slots: kind === "queued" ? slots : null });
        this.#wire.refresh(tree.slice(5), false, true);
        return "applied";
    }

    /** The turn and budget label `line`'s model request waits on, or null. */
    liveWait(tree, line) {
        const wait = this.#liveWaits.get(liveKey(tree, line));
        return wait && wait.slots !== null ? { turn: wait.turn, slots: wait.slots } : null;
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
            || !validMark(mark) || !Array.isArray(queue?.items)) return { kind: "refused" };
        const key = JSON.stringify({ items: queue.items, paused: Boolean(queue.paused) });
        return { kind: this.#wire.queueChanged(tree, line, mark, key) ? "applied" : "unchanged" };
    }

    /** Internal hook for a closed line; a later attachment needs a fresh baseline. */
    closeLiveStream(tree, line) {
        this.#liveDeltas.delete(liveKey(tree, line));
        this.#liveWaits.delete(liveKey(tree, line));
        this.#lineOwners.delete(liveKey(tree, line));
        this.#wire.forgetQueues(tree, line);
    }

    /** W15 reads an attached line's newest batch; a missed sequence requires a snapshot. */
    async liveDeltas(identity, tree, line, after) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        const latest = this.#liveDeltas.get(liveKey(tree, line));
        if (!Number.isSafeInteger(after) || after < 0 || !latest) {
            return { kind: "snapshot_required" };
        }
        if (latest.revision <= after) return { kind: "unchanged" };
        // A gap may still have a bounded raw-text segment to re-seed against
        // the committed baseline.
        if (latest.revision > after + 1 || latest.deltas === null) {
            return { kind: "snapshot_required", revision: latest.revision, prefix: latest.prefix };
        }
        return { kind: "deltas", revision: latest.revision, deltas: latest.deltas, prefix: latest.prefix };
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
        if (admission.kind !== "admitted" || typeof commandId !== "string" || !commandId) return;
        try {
            this.#activation.delete_command_images(commandId);
        } catch { /* best-effort cleanup */ }
    }

    /** Broadcast a directory refresh after a Home-local session rename/archive/delete. */
    notifyDirectory(treeId) {
        this.#wire.refresh(treeId, true);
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
        if (typeof expectedRevision !== "string" || !REVISION.test(expectedRevision)) return response(428);
        const text = await readBody(body, SETTINGS_BYTES);
        if (!this.#allows(identity)) return { kind: "refused" };
        if (text === null) return response(400);
        let principals;
        try {
            principals = JSON.parse(text)?.principals;
        } catch {
            return response(400);
        }
        // No await from this read to the write, so the comparison is against
        // the revision the CAS accepts.
        const current = JSON.parse(this.#activation.settings());
        if (current.revision !== expectedRevision) return response(412);
        if (current.document === null || !Array.isArray(principals)
            || !principals.every(principal => typeof principal === "string")
            || principalSet(principals) !== principalSet(current.document.principals)) {
            return invalidSettings("only the owner may change principals");
        }
        const result = JSON.parse(this.#activation.put_settings(expectedRevision, text, false));
        if (result.kind === "stale") return response(412);
        if (result.kind === "invalid") return invalidSettings(result.reason);
        if (result.kind === "refused") return invalidSettings("only the owner may change line_tools");
        this.#wire?.settingsChanged();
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
        const pins = this.#runnerPins();
        const keys = pins.slice(0, 128).map(({ name }) => ROOTS_KEY + name);
        const [runners, known] = await Promise.all([
            runnerPresence(this.env, pins),
            keys.length ? this.ctx.storage.get(keys) : new Map(),
        ]);
        return Response.json({ checked_at: Date.now(), runners: runners.map(row => {
            const seen = known.get(ROOTS_KEY + row.name);
            return { ...row, roots: seen?.machine === row.runner_id ? seen.roots : null };
        }) });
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
        const topology = await stub.topology();
        const nodes = topology?.nodes ?? [];
        const selected = node === undefined ? nodes : nodes.filter(entry => entry.agent_id === node);
        if (!selected.length) return null;
        // Never a silent subset: a read or stop names every line or fails.
        if (selected.length > SESSION_LINE_LIMIT) throw new Error("tree exceeds its node bound");
        const lines = {};
        const targets = await Promise.all(selected.map(async entry => {
            const root = entry.agent_id === tree || entry.parent_agent_id === null;
            return [root ? "root" : entry.agent_id,
                await stub.callTarget(root ? null : entry.agent_id, "processes")];
        }));
        for (const [agent, target] of targets) {
            if (target?.kind === "line" && target.line.startsWith("line:")) lines[target.line.slice(5)] = agent;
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
        if (typeof node === "string" || route === "processes") {
            let lines;
            try {
                lines = await this.#sessionLines(found.tree, typeof node === "string" ? node : undefined);
            } catch {
                return refuse("io", 502);
            }
            if (lines === null) return refuse("unknown_node", 404);
            // A child works in its parent's placement, the session's own.
            if (route === "processes") placement.lines = lines;
        }
        // The name is an alias the owner may re-pair to another machine; a
        // session reads only the machine it was created on.
        const pin = JSON.parse(this.#activation.runner_pin(runner.name));
        if (pin === null || pin.machine !== runner.runner_id) return refuse("runner_unavailable", 503);
        let answer;
        try {
            answer = JSON.parse(await read_session_workspace(
                this.#runnerOpener(), this.env.HOME_ID ?? "", this.env.RUNNER_EDGE_KEY ?? "",
                this.#pairedRoute(runner.name, pin), runner.name, "home:" + crypto.randomUUID(),
                route, JSON.stringify(placement), request,
            ));
        } catch {
            return refuse("runner_unavailable", 503);
        }
        return Response.json(answer.body, { status: answer.status });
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

    /** Wire `session_options`: each runner's known presence by name; unknown is left out. */
    async runnerPresence() {
        const presence = {};
        for (const { name, online } of await runnerPresence(this.env, this.#runnerPins())) {
            if (online !== null) presence[name] = online;
        }
        return presence;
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

    submitSession(identity, request, images = null) {
        const encodedImages = Array.isArray(images) && images.length > 0 ? JSON.stringify(images) : null;
        return this.#sendTreeRequest(identity, request, (verified, input) =>
            HomeTreeRequest.submit(verified, input, encodedImages), true);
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

    async #sendTreeRequest(identity, request, parse, draft = false, admits = () => this.#allows(identity)) {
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
                    return reserve();
                } catch {
                    console.warn("home.tree_request.arm_failed");
                    return { kind: "refused" };
                }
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
            await this.ctx.storage.setAlarm(Number(deadline));
        }
    }

    #publishAlarm() {
        const { expiry, deadline: sockets } = this.#wire.deadlines();
        const due = this.#activation.schedule_socket_expiry(expiry === undefined ? undefined : BigInt(expiry));
        const deadline = sockets === undefined ? due : Math.min(Number(due ?? sockets), sockets);
        return deadline === undefined
            ? this.ctx.storage.deleteAlarm()
            : this.ctx.storage.setAlarm(Number(deadline));
    }

    async alarm() {
        const admitted = await this.#ready;
        if (admitted.kind !== "admitted") return;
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
