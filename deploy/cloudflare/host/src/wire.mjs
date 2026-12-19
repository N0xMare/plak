import { objectStub } from "../adapters.mjs";
import { binaryId } from "../binary-id.mjs";

const HELLO_MS = 10_000;
const MAX_CONNECTIONS = 64;
const MAX_TICKETS = 64;
const MAX_QUEUED = 16;
const MAX_MESSAGE = 16 * 1024 * 1024;
const MAX_ID_RANGES = 9;
const encoder = new TextEncoder();
const revoked = socket => socket.close(1008, "access revoked");
const identity = ({ principal, exp }) => ({ principal, exp });
const encode = JSON.stringify;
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
function decode(json) {
    return JSON.parse(json, (_, value, context) =>
        typeof value === "number" && !Number.isSafeInteger(value)
            ? JSON.rawJSON(context.source) : value);
}

function remember(state, id) {
    const value = BigInt(id);
    const ranges = state.ids;
    let at = ranges.findIndex(([, end]) => BigInt(end) + 1n >= value);
    if (at === -1) at = ranges.length;
    const range = ranges[at];
    if (range && BigInt(range[0]) <= value && value <= BigInt(range[1])) return false;
    if (range && BigInt(range[1]) + 1n === value) {
        range[1] = id;
        const next = ranges[at + 1];
        if (next && BigInt(next[0]) === value + 1n) {
            range[1] = next[1];
            ranges.splice(at + 1, 1);
        }
    } else if (range && BigInt(range[0]) === value + 1n) {
        range[0] = id;
    } else {
        ranges.splice(at, 0, [id, id]);
        if (ranges.length > MAX_ID_RANGES) {
            // Reserve the oldest hole rather than disconnecting the client
            // or forgetting the identities that surrounded it.
            ranges.splice(0, 2, [ranges[0][0], ranges[1][1]]);
        }
    }
    return true;
}

export class WireSockets {
    // Identities the current settings admit; a settings write clears it.
    #admitted = new Set();
    #work = new WeakMap();

    constructor(ctx, env, home, activation, generation, Binding, arm) {
        this.ctx = ctx;
        this.env = env;
        this.home = home;
        this.activation = activation;
        this.generation = String(generation);
        this.Binding = Binding;
        this.arm = arm;
        this.sockets = activation.sockets({
            attachment: socket => {
                const state = socket.deserializeAttachment();
                return state == null ? undefined : encode(state);
            },
            save: (socket, connection) => socket.serializeAttachment(JSON.parse(connection)),
            buffered: socket => socket.readyState === WebSocket.OPEN ? socket.bufferedAmount ?? 0 : undefined,
            send: (socket, frames) => { for (const frame of frames) socket.send(frame); },
            close: (socket, code, reason) => socket.close(code, reason),
            directoryChanged: tree => home.notifyDirectory(tree),
            runnerPresence: async () => encode(await home.runnerPresence()),
            optionAccounts: async () => encode(await home.optionAccounts()),
            rootTurn: async tree => this.#tree(tree).rootTurn(),
            editQueue: async (line, edit) => encode(await objectStub(env.LINE, line).editQueue(JSON.parse(edit))),
            sleep: ms => new Promise(resolve => setTimeout(resolve, ms)),
            sockets: () => ctx.getWebSockets(),
            arm: at => arm(at),
            call: async (binding, name, method, args) => {
                const value = await objectStub(env[binding], name)[method](...args);
                return value == null || typeof value === "string" ? value ?? null : encode(value);
            },
            treeRequest: async (kind, verified, request) =>
                encode(await TREE_REQUESTS[kind](home, JSON.parse(verified), JSON.parse(request))),
            stopProcesses: async (verified, stop) =>
                (await home.stopProcesses(JSON.parse(verified), JSON.parse(stop)))?.kind ?? "",
            released: (socket, tree) => this.#releasePeers(socket, tree),
            releaseImport: tree => home.releaseImport(tree),
            submitSession: async (verified, request, images) => encode(await home.submitSession(
                JSON.parse(verified), JSON.parse(request), images ?? null)),
        }, binaryId);
        // Protocol Ping requests retain their v14 request id. This separate
        // transport keepalive can be handled without waking the object.
        ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
    }

    open(verified) {
        if (typeof verified.principal !== "string" || encoder.encode(encode(verified.principal)).byteLength > 322
            || !this.#allows(verified)) return { kind: "refused" };
        // Tickets are in SQLite so the upgrade finds one across hibernation.
        const now = Date.now();
        const sql = this.ctx.storage.sql;
        sql.exec("DELETE FROM home_wire_ticket WHERE until<=?", now);
        if (sql.exec("SELECT count(*) AS count FROM home_wire_ticket").one().count >= MAX_TICKETS) {
            return { kind: "retry_later" };
        }
        const ticket = crypto.randomUUID();
        sql.exec("INSERT INTO home_wire_ticket VALUES(?,?,?)", ticket, encode(identity(verified)), now + HELLO_MS);
        return { kind: "upgrade", ticket };
    }

    async fetch(request, arm) {
        const path = new URL(request.url).pathname;
        const ticket = path.slice("/wire/".length);
        const sql = this.ctx.storage.sql;
        const row = sql.exec("SELECT verified,until FROM home_wire_ticket WHERE ticket=?", ticket).toArray()[0];
        sql.exec("DELETE FROM home_wire_ticket WHERE ticket=?", ticket);
        const entry = row && { verified: JSON.parse(row.verified), until: row.until };
        const now = Date.now();
        if (!path.startsWith("/wire/") || request.method !== "GET"
            || request.headers.get("upgrade")?.toLowerCase() !== "websocket"
            || !entry || entry.until <= now || !this.#allows(entry.verified)) {
            return new Response(null, { status: 403 });
        }
        await arm(Math.min(now + HELLO_MS, entry.verified.exp * 1000));
        if (!this.#allows(entry.verified) || this.ctx.getWebSockets().length >= MAX_CONNECTIONS) {
            return new Response(null, { status: 503 });
        }
        const [client, server] = Object.values(new WebSocketPair());
        this.ctx.acceptWebSocket(server, [this.Binding.principal_tag(entry.verified.principal)]);
        server.serializeAttachment({
            conn: crypto.randomUUID(), ...entry.verified, helloBy: now + HELLO_MS,
            generation: null, checked: this.generation, ids: [], next: 1, node: null, watch: null,
            rateAt: now, rate: 60,
            outputAt: now, outputBytes: 0,
        });
        return new Response(null, { status: 101, webSocket: client });
    }

    deadlines() {
        let expiry;
        let deadline;
        for (const socket of this.ctx.getWebSockets()) {
            if (socket.readyState !== WebSocket.OPEN) continue;
            const state = socket.deserializeAttachment();
            if (!state) continue;
            expiry = Math.min(expiry ?? Infinity, state.exp * 1000);
            const next = Math.min(state.helloBy ?? Infinity, state.retry ?? Infinity);
            if (Number.isFinite(next)) deadline = Math.min(deadline ?? Infinity, next);
        }
        return { expiry, deadline };
    }

    /** A closed socket's uploads go with it. */
    closed(socket) {
        this.sockets.closed(socket);
    }

    sweep() {
        const now = Date.now();
        this.ctx.storage.sql.exec("DELETE FROM home_wire_ticket WHERE until<=?", now);
        this.sockets.sweep();
        for (const socket of this.ctx.getWebSockets()) {
            if (socket.readyState !== WebSocket.OPEN) continue;
            const state = socket.deserializeAttachment();
            if (!state || state.exp * 1000 <= now) revoked(socket);
            else if (state.helloBy <= now) this.#helloTimeout(socket);
        }
    }

    #helloTimeout(socket) {
        try { this.sockets.hello_timeout(socket); }
        catch { if (socket.readyState === WebSocket.OPEN) socket.close(1011, "wire delivery failed"); }
    }

    async retry() {
        const now = Date.now();
        await Promise.all(this.ctx.getWebSockets().map(socket => {
            if (socket.readyState !== WebSocket.OPEN || !(socket.deserializeAttachment()?.retry <= now)) return;
            return this.#drain(socket, this.#pending(socket));
        }));
    }

    message(socket, message) {
        const state = socket.deserializeAttachment();
        if (!state || state.exp * 1000 <= Date.now()) {
            revoked(socket);
            return;
        }
        if (typeof message !== "string") {
            socket.close(1003, "text messages only");
            return;
        }
        const work = this.#pending(socket);
        // Check length before an encoding allocation.
        const bytes = message.length > MAX_MESSAGE ? Infinity : encoder.encode(message).byteLength;
        if (work.messages.length === MAX_QUEUED || work.bytes + bytes > MAX_MESSAGE) {
            socket.close(1008, "input queue full");
            return;
        }
        let request;
        if (state.generation) {
            try { request = decode(this.activation.wire_input(message, false)); }
            catch { socket.close(1008, "bad wire frame"); return; }
        }
        const id = request?.id;
        const duplicate = id != null && work.ids.has(id);
        if (id != null) work.ids.add(id);
        work.messages.push({ message, bytes, request, duplicate });
        work.bytes += bytes;
        return this.#drain(socket, work);
    }

    /**
     * A root line's queue view at `mark`; sockets attached to `tree` are
     * sent it when it is kept. Answers the Line's reply kind.
     */
    queueChanged(tree, line, mark, queue) {
        const kind = this.sockets.queue_changed(tree, line, encode(mark),
            encode({ items: queue.items, paused: Boolean(queue.paused) }));
        if (kind === "applied") this.refresh(tree.slice("tree:".length), false, false, true);
        return kind;
    }

    /**
     * A line's live batch of `revision`; sockets attached to `tree` are
     * sent what changed. Answers the Line's reply kind.
     */
    deltasChanged(tree, line, revision, deltas) {
        const kind = this.sockets.project_deltas(tree, line, BigInt(revision), encode(deltas));
        if (kind === "applied" || kind === "snapshot_required") this.refresh(tree.slice("tree:".length), false, true);
        return kind;
    }

    /** What a line streamed past `after`; a missed revision needs a snapshot. */
    liveDeltas(tree, line, after) {
        const known = Number.isSafeInteger(after) && after >= 0;
        return decode(this.sockets.live_deltas(tree, line, known ? BigInt(after) : undefined));
    }

    /** The turn and budget label a line's model request waits on, or null. */
    liveWait(tree, line) {
        const wait = JSON.parse(this.sockets.live_wait(tree, line));
        return wait && { turn: wait.turn, slots: wait.slots };
    }

    /** A closed line's, or tree's, live state goes with it. */
    forgetLive(tree, line) {
        this.sockets.forget_live(tree, line);
    }

    refresh(tree, changed, live = false, queue = false) {
        for (const socket of this.ctx.getWebSockets()) {
            const saved = socket.deserializeAttachment();
            if (socket.readyState !== WebSocket.OPEN || !saved?.generation) continue;
            const work = this.#pending(socket);
            if (saved.node?.tree_id === tree || work.running) {
                // The request in flight may itself be attaching this tree.
                work.node ||= !live && !queue;
                work.live ||= live;
                work.queue ||= queue;
            }
            if (changed && (saved.watch || work.running)) {
                work.changed = work.changed === undefined || work.changed === tree ? tree : null;
            }
            this.ctx.waitUntil(this.#drain(socket, work));
        }
    }

    #pending(socket) {
        let work = this.#work.get(socket);
        if (!work) {
            work = { messages: [], ids: new Set(), bytes: 0, node: false, live: false, queue: false,
                changed: undefined, releases: new Set() };
            this.#work.set(socket, work);
        }
        return work;
    }

    #drain(socket, work) {
        work.running ??= this.#run(socket, work).catch(() => {
            if (socket.readyState === WebSocket.OPEN) socket.close(1011, "wire delivery failed");
        }).finally(() => { work.running = null; });
        return work.running;
    }

    async #run(socket, work) {
        while (socket.readyState === WebSocket.OPEN) {
            const state = socket.deserializeAttachment();
            if (!state || !this.#allows(identity(state))) {
                revoked(socket);
                return;
            }
            if (state.helloBy <= Date.now()) {
                this.#helloTimeout(socket);
                return;
            }
            const queued = work.messages.shift();
            if (queued) {
                await this.#message(socket, state, queued);
                if (!queued.duplicate) work.ids.delete(queued.request?.id);
                work.bytes -= queued.bytes;
                continue;
            }
            const { node, live, queue, changed } = work;
            work.node = false;
            work.live = false;
            work.queue = false;
            work.changed = undefined;
            const released = work.releases.delete(state.node?.tree_id);
            work.releases.clear();
            // Home refreshes the socket and arms its retry; nothing to do,
            // or a failure, ends this drain.
            if (!await this.sockets.refresh(socket, node, live, queue, changed !== undefined,
                changed ?? undefined, released)) return;
        }
    }

    // Every outbound frame rechecks admission. Within one settings revision
    // an admitted identity stays admitted until its assertion expires, so
    // only a miss reads SQLite.
    #allows(verified) {
        const now = Date.now();
        const key = verified.principal + "\n" + verified.exp;
        if (this.#admitted.has(key) && now < verified.exp * 1000) return true;
        const allowed = this.activation.allows(encode(verified), BigInt(now));
        if (allowed) {
            if (this.#admitted.size >= MAX_CONNECTIONS) this.#admitted.clear();
            this.#admitted.add(key);
        }
        return allowed;
    }

    /** Called after a committed settings write. */
    settingsChanged() {
        this.#admitted.clear();
        this.sockets.settings_changed();
    }

    #tree(tree) { return objectStub(this.env.TREE, "tree:" + tree); }

    async #message(socket, state, queued) {
        const hello = state.generation === null;
        let id;
        try {
            id = (queued.request ?? decode(this.activation.wire_input(queued.message, hello))).id;
            if (!queued.duplicate && id !== null && !remember(state, id)) return;
        } catch {
            socket.close(1008, "bad wire frame");
            return;
        }
        if (!hello) {
            const now = Date.now();
            state.rate = Math.min(60, state.rate + (now - state.rateAt) * 0.02) - 1;
            state.rateAt = now;
            if (state.rate < 0) {
                socket.close(1008, "message rate");
                return;
            }
        }
        // Fence the id before any await or durable command. A connection that
        // lost its reply can reread or recover a domain receipt on reconnect.
        socket.serializeAttachment(state);
        // Home routes each request and saves the connection it changed; one
        // it cannot answer closes the socket.
        await this.sockets.route(socket, queued.message, hello, queued.duplicate);
    }

    #releasePeers(socket, tree) {
        for (const peer of this.ctx.getWebSockets()) {
            if (peer === socket || peer.deserializeAttachment()?.node?.tree_id !== tree) continue;
            const work = this.#pending(peer);
            work.releases.add(tree);
            this.ctx.waitUntil(this.#drain(peer, work));
        }
    }
}
