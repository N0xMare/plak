import { objectStub } from "../adapters.mjs";
import { binaryId } from "../binary-id.mjs";

const HELLO_MS = 10_000;
/** The reply kinds `Home.stopProcesses` answers a process stop with. */
const STOP_REPLIES = new Set(["accepted", "unknown_node", "refused", "unknown", "not_served"]);
const MAX_CONNECTIONS = 64;
const MAX_TICKETS = 64;
const MAX_QUEUED = 16;
const MAX_MESSAGE = 16 * 1024 * 1024;
const MAX_OUTPUT = 2 * 1024 * 1024;
const MAX_OUTPUT_RATE = 4 * MAX_OUTPUT;
const MAX_ID_RANGES = 9;
const REFRESH_RETRY_MS = 500;
const MAX_PENDING_BLOBS = 8;
const MAX_BLOB_BYTES = 3_932_160;
// One chunk is one Home SQLite row, which Durable Object storage caps at
// 2 MiB; a larger chunk is refused before it reaches storage.
const MAX_PART_BYTES = 1024 * 1024;
const MAX_PENDING_BLOB_BYTES = 16 * 1024 * 1024;
const MAX_GLOBAL_PENDING_BLOB_BYTES = 32 * 1024 * 1024;
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });
const revoked = socket => socket.close(1008, "access revoked");
const identity = ({ principal, exp }) => ({ principal, exp });
const encode = JSON.stringify;
// Lines whose latest queue view Home keeps.
const QUEUE_LIMIT = 64;

// How long an upload chunk or upgrade ticket outlives its last write.
const UPLOAD_TTL_MS = 10 * 60 * 1000;

const bytesOf = text => Uint8Array.from(text, c => c.charCodeAt(0));

function base64(parts) {
    let text = "";
    for (const part of parts) {
        const bytes = new Uint8Array(part);
        for (let at = 0; at < bytes.length; at += 0x8000) {
            text += String.fromCharCode(...bytes.subarray(at, at + 0x8000));
        }
    }
    return btoa(text);
}

// Image uploads in Home SQLite, by connection and blob, one row per chunk,
// so a Home that hibernates mid-upload keeps them. A connection's rows go
// when it closes; any left behind expire after `UPLOAD_TTL_MS`.
class UploadBlobs {
    #sql;

    constructor(sql) {
        this.#sql = sql;
    }

    #held(conn, id) {
        return this.#sql.exec(`SELECT count(*) AS parts, coalesce(sum(length(bytes)),0) AS bytes,
            coalesce(max(complete),0) AS complete FROM home_wire_upload WHERE conn=? AND blob=?`, conn, id).one();
    }

    push(conn, { blob_id: id, offset, data, last }, now) {
        if (typeof id !== "string" || !id || id.length > 128 || !Number.isSafeInteger(offset) || offset < 0) {
            return [{ id: String(id ?? ""), reason: "malformed" }];
        }
        let part;
        try {
            part = atob(data);
            if (btoa(part) !== data) return [{ id, reason: "malformed" }];
        } catch {
            return [{ id, reason: "malformed" }];
        }
        if (part.length > MAX_PART_BYTES) return [{ id, reason: "malformed" }];
        this.sweep(now);
        const existing = this.#held(conn, id);
        if (existing.complete || offset !== existing.bytes) {
            this.discard(conn, [id]);
            return [{ id, reason: "malformed" }];
        }
        if (existing.bytes + part.length > MAX_BLOB_BYTES) {
            this.discard(conn, [id]);
            return [{ id, reason: "too_large" }];
        }
        const ours = this.#sql.exec(`SELECT count(DISTINCT blob) AS blobs, coalesce(sum(length(bytes)),0) AS bytes
            FROM home_wire_upload WHERE conn=?`, conn).one();
        const all = this.#sql.exec("SELECT coalesce(sum(length(bytes)),0) AS bytes FROM home_wire_upload").one();
        if ((!existing.parts && ours.blobs >= MAX_PENDING_BLOBS)
            || ours.bytes + part.length > MAX_PENDING_BLOB_BYTES
            || all.bytes + part.length > MAX_GLOBAL_PENDING_BLOB_BYTES) {
            const rejected = [{ id, reason: "pending_limit" }];
            for (const { blob } of this.#sql.exec("SELECT DISTINCT blob FROM home_wire_upload WHERE conn=?", conn)) {
                if (blob !== id) rejected.push({ id: blob, reason: "pending_limit" });
            }
            this.forget(conn);
            return rejected;
        }
        this.#sql.exec("INSERT INTO home_wire_upload VALUES(?,?,?,?,?,?)",
            conn, id, offset, last ? 1 : 0, now, bytesOf(part).buffer);
        return [];
    }

    discard(conn, ids) {
        if (!Array.isArray(ids)) return;
        for (const id of ids) this.#sql.exec("DELETE FROM home_wire_upload WHERE conn=? AND blob=?", conn, id);
    }

    take(conn, ids) {
        if (new Set(ids).size !== ids.length) return null;
        const out = [];
        for (const id of ids) {
            if (!this.#held(conn, id).complete) return null;
            out.push(base64(this.#sql.exec("SELECT bytes FROM home_wire_upload WHERE conn=? AND blob=? ORDER BY start",
                conn, id).toArray().map(row => row.bytes)));
        }
        this.discard(conn, ids);
        return out;
    }

    forget(conn) {
        this.#sql.exec("DELETE FROM home_wire_upload WHERE conn=?", conn);
    }

    sweep(now) {
        this.#sql.exec(`DELETE FROM home_wire_upload WHERE (conn,blob) IN (SELECT conn,blob FROM home_wire_upload
            GROUP BY conn,blob HAVING max(at) <= ?)`, now - UPLOAD_TTL_MS);
    }
}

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

// A v14 wire id is scoped to a connection. Domain ids supplied by the
// browser (creation/draft) already have a wider retry scope.
async function operationId(conn, id) {
    const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", encoder.encode(conn + ":" + id)));
    const hex = [...digest.subarray(0, 16)].map(byte => byte.toString(16).padStart(2, "0")).join("");
    return hex.replace(/^(........)(....)(....)(....)(............)$/, "$1-$2-$3-$4-$5");
}

// Whether queue view mark `a` is later than `b`.
function laterMark(a, b) {
    if (!b) return true;
    const [left, right] = [BigInt(a.generation), BigInt(b.generation)];
    return left > right || (left === right && a.seq > b.seq);
}

export function validMark(mark) {
    return typeof mark?.generation === "string" && /^[0-9]{1,20}$/.test(mark.generation)
        && Number.isSafeInteger(mark.seq) && mark.seq > 0;
}

export class WireSockets {
    // Identities the current settings admit; a settings write clears it.
    #admitted = new Set();
    #work = new WeakMap();
    #blobs;
    // Each root line's latest queue view, `{ tree, mark, key }` by line.
    // Lines send it when it changes, so Home never reads a line's queue on
    // a path that work in that line started.
    #queues = new Map();

    constructor(ctx, env, home, activation, generation, Binding, arm) {
        this.ctx = ctx;
        this.env = env;
        this.home = home;
        this.activation = activation;
        this.generation = String(generation);
        this.Binding = Binding;
        this.arm = arm;
        this.#blobs = new UploadBlobs(ctx.storage.sql);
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
        const conn = socket.deserializeAttachment()?.conn;
        if (conn) this.#blobs.forget(conn);
    }

    sweep() {
        const now = Date.now();
        this.ctx.storage.sql.exec("DELETE FROM home_wire_ticket WHERE until<=?", now);
        this.#blobs.sweep(now);
        for (const socket of this.ctx.getWebSockets()) {
            if (socket.readyState !== WebSocket.OPEN) continue;
            const state = socket.deserializeAttachment();
            if (!state || state.exp * 1000 <= now) revoked(socket);
            else if (state.helloBy <= now) this.#helloTimeout(socket, state);
        }
    }

    #helloTimeout(socket, state) {
        const { text, code } = decode(this.activation.wire_input("", true, binaryId));
        if (this.#send(socket, state, [text])) socket.close(code, "");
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
        let action;
        if (state.generation) {
            try { action = decode(this.activation.wire_input(message, false, binaryId)); }
            catch { socket.close(1008, "bad wire frame"); return; }
        }
        const id = action?.id;
        const duplicate = id != null && work.ids.has(id);
        if (id != null) work.ids.add(id);
        work.messages.push({ message, bytes, action, duplicate });
        work.bytes += bytes;
        return this.#drain(socket, work);
    }

    /**
     * A line's queue view, kept unless a later one is already held. Sockets
     * attached to `tree` are sent it. Answers whether it was kept.
     */
    queueChanged(tree, line, mark, key) {
        if (!this.#rememberQueue(tree, line, mark, key)) return false;
        this.refresh(tree.slice("tree:".length), false, false, true);
        return true;
    }

    #rememberQueue(tree, line, mark, key) {
        const held = this.#queues.get(line);
        if (!validMark(mark) || !laterMark(mark, held?.mark)) return false;
        this.#queues.delete(line);
        // A view too large for its frame is not kept; clients keep theirs.
        if (encoder.encode(key).byteLength > MAX_OUTPUT / 2) return false;
        if (this.#queues.size >= QUEUE_LIMIT) this.#queues.delete(this.#queues.keys().next().value);
        this.#queues.set(line, { tree, mark, key });
        return true;
    }

    /** A closed line's or tree's queue views go with it. */
    forgetQueues(tree, line) {
        for (const [key, held] of this.#queues) {
            if (key === line || (line === undefined && held.tree === tree)) this.#queues.delete(key);
        }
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
                this.#helloTimeout(socket, state);
                return;
            }
            const queued = work.messages.shift();
            if (queued) {
                await this.#message(socket, state, queued);
                if (!queued.duplicate) work.ids.delete(queued.action?.id);
                work.bytes -= queued.bytes;
                continue;
            }
            const { node, live, queue, changed } = work;
            work.node = false;
            work.live = false;
            work.queue = false;
            work.changed = undefined;
            const woke = state.checked !== this.generation;
            const retry = state.retry <= Date.now();
            const released = work.releases.delete(state.node?.tree_id);
            work.releases.clear();
            if (!node && !live && !queue && changed === undefined && !woke && !released && !retry) return;
            if (released) this.#detach(socket, state);
            let unread = false;
            try {
                if (woke || node || live || retry) {
                    unread = await this.#refreshNode(socket, state, node || retry, live || retry, woke, retry);
                }
                if (queue && state.node) await this.#publishQueue(socket, state, state.node, false);
                if (state.watch && (woke || changed !== undefined || retry)) {
                    this.#publishWatch(socket, state, woke || retry ? null : changed);
                }
                state.checked = this.generation;
                delete state.retry;
                // Home's alarm starts a new chain of calls, so the queue the
                // client needs is read from its line there.
                if (unread) {
                    state.retry = Date.now();
                    socket.serializeAttachment(state);
                    await this.arm(state.retry);
                }
            } catch {
                state.retry = Date.now() + REFRESH_RETRY_MS;
                socket.serializeAttachment(state);
                await this.arm(state.retry);
                return;
            }
            socket.serializeAttachment(state);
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
    }

    #send(socket, state, frames) {
        if (socket.readyState !== WebSocket.OPEN) return false;
        if (!this.#allows(identity(state))) {
            revoked(socket);
            return false;
        }
        const bytes = frames.reduce((total, frame) => total + encoder.encode(frame).byteLength, 0);
        const now = Date.now();
        state.outputBytes = Math.max(0, state.outputBytes - (now - state.outputAt) * (MAX_OUTPUT_RATE / 1000)) + bytes;
        state.outputAt = now;
        if (bytes > MAX_OUTPUT || (socket.bufferedAmount ?? 0) + bytes > MAX_OUTPUT || state.outputBytes > MAX_OUTPUT_RATE) {
            socket.close(1008, "output queue full");
            return false;
        }
        for (const frame of frames) socket.send(frame);
        return true;
    }

    #reply(socket, state, id, kind, fields = {}) {
        return this.#send(socket, state, [this.Binding.wire_reply(BigInt(id), encode({ kind, ...fields }))]);
    }

    #publishWatch(socket, state, changed) {
        const watch = state.watch;
        const seq = watch.seq + 1;
        if (this.#send(socket, state, [this.activation.wire_watch(encode({ ...watch, seq, changed }))])) watch.seq = seq;
    }

    #tree(tree) { return objectStub(this.env.TREE, "tree:" + tree); }

    #read(state, attached, extra = {}) {
        const { attachment, cursor, seq, turn, terminal } = attached;
        return this.#tree(attached.tree_id).wireAttach(attached.agent_id, encode({
            attachment, cursor, seq, turn, terminal, generation: state.generation, ...extra,
        }));
    }

    #applyView(socket, state, attached, view) {
        if (!view || !this.#send(socket, state, view.frames)) return false;
        // A client forgets a wait when its turn ends.
        if (attached.turn !== view.turn) {
            Object.assign(attached, { liveBytes: null, liveStart: null, liveOffset: 0, waiting: null });
        }
        else if (view.baseline) attached.liveBytes = null;
        if (Number.isSafeInteger(view.live_bytes)) attached.liveBytes = view.live_bytes;
        Object.assign(attached, { cursor: view.cursor, seq: view.seq,
            turn: validTurn(view.turn), terminal: validTurn(view.terminal), line: view.line });
        attached.baselines += Number(view.baseline);
        return true;
    }

    // Answers whether the client needs a queue Home does not hold and may
    // not read here: only `read`, Home's own alarm, reads a line.
    async #refreshNode(socket, state, committed, live, woke, read) {
        const attached = state.node;
        if (!attached) return false;
        let baseline = false;
        let unread = false;
        if (committed || woke) {
            // A baseline replaces the live row too. Mid-turn commits land
            // while a later response streams, so the baseline carries the
            // segment still streaming; a settled one is committed or about
            // to be, and is left to its committed row.
            const open = committed && !woke ? await this.#streaming(state, attached) : null;
            const view = await this.#read(state, attached,
                open ? { seed: { kind: "text", turn: open.prefix.turn, text: open.prefix.text } } : {});
            if (!this.#applyView(socket, state, attached, view)) return false;
            baseline = view.baseline;
            if (open && Number.isSafeInteger(view.live_bytes)) {
                attached.liveStart = open.prefix.start;
                attached.liveOffset = open.prefix.bytes;
                attached.liveChars = open.prefix.text.length;
                attached.live = open.revision;
            }
            unread = await this.#publishQueue(socket, state, attached, woke || view.baseline, read);
            if (attached.topologyRev !== undefined) {
                await this.#publishTopology(socket, state, attached, false);
            }
            await this.#publishAgent(socket, state, attached, false);
        }
        this.#publishWait(socket, state, attached);
        if (!live && !(woke && attached.live > 0)) return unread;
        const observed = attached.line && await this.home.liveDeltas(
            identity(state), "tree:" + attached.tree_id, attached.line, woke ? 0 : attached.live);
        if (observed?.kind === "unchanged") return unread;
        if (observed?.prefix) {
            await this.#liveText(socket, state, attached, observed.prefix, woke);
        } else if (!baseline && !this.#keyedFrames(socket, state, attached, observed, woke)) {
            this.#applyView(socket, state, attached, await this.#read(state, attached, { cursor: null }));
        }
        attached.live = observed?.revision ?? 0;
        return unread;
    }

    // Whether the attached turn's model request waits for an account slot,
    // sent when that changes. Home holds the line's latest wait.
    #publishWait(socket, state, attached) {
        if (!attached.line) return;
        const wait = this.home.liveWait("tree:" + attached.tree_id, attached.line);
        const slots = wait && wait.turn === attached.turn ? wait.slots : null;
        if ((attached.waiting ?? null) === slots) return;
        const seq = attached.seq + 1;
        const frame = this.Binding.wire_request_wait(BigInt(attached.attachment), BigInt(seq), slots ?? undefined);
        if (this.#send(socket, state, [frame])) Object.assign(attached, { seq, waiting: slots });
    }

    // The root line's queued follow-ups, sent when they changed or with a
    // new baseline. The Line holds the queue and sends Home each change.
    // Only `read`, a client's request or Home's alarm, reads it from the
    // Line: a call into a line on a path its own work started would make
    // that line's next calls deeper each time. Answers whether a forced
    // view is unknown here and must be read.
    async #publishQueue(socket, state, attached, force, read = false) {
        if (attached.tree_id !== attached.agent_id || !attached.line) return false;
        let key = this.#queues.get(attached.line)?.key;
        if (key === undefined && force && !read) return true;
        if (read) {
            let view;
            try { view = await objectStub(this.env.LINE, attached.line).queue(); }
            catch { return false; }
            if (!Array.isArray(view?.items)) return false;
            key = encode({ items: view.items, paused: Boolean(view.paused) });
            // A view the line sent after this read is the later one.
            if (!this.#rememberQueue("tree:" + attached.tree_id, attached.line, view.mark, key)) {
                key = this.#queues.get(attached.line)?.key ?? key;
            }
        }
        if (key === undefined || (!force && attached.queue === key)) return false;
        const seq = attached.seq + 1;
        const frame = this.Binding.wire_queue(BigInt(attached.attachment), BigInt(seq), key);
        if (encoder.encode(frame).byteLength > MAX_OUTPUT / 2) return false;
        if (this.#send(socket, state, [frame])) {
            attached.seq = seq;
            attached.queue = key;
        }
        return false;
    }

    // Re-emits the committed tree snapshot when its revision moves so a root
    // attachment's subagent view and Stop-all state stay current without polling.
    async #publishTopology(socket, state, attached, force) {
        if (attached.tree_id !== attached.agent_id) return false;
        let tree;
        try { tree = await this.#tree(attached.tree_id).topology(); }
        catch { return false; }
        if (!tree) return false;
        if (!force && attached.topologyRev === tree.revision) return true;
        const seq = attached.seq + 1;
        const frame = this.Binding.wire_topology(BigInt(attached.attachment), BigInt(seq), encode(tree));
        if (encoder.encode(frame).byteLength > MAX_OUTPUT / 2) return true;
        if (this.#send(socket, state, [frame])) {
            attached.seq = seq;
            attached.topologyRev = tree.revision;
        }
        return true;
    }

    // The child transcript a root attachment has open: a baseline, or a
    // patch from the revision the client holds, scoped to that agent. The
    // root's own cursor, turn and queue are not touched. A child that is no
    // longer in the tree closes the view.
    async #publishAgent(socket, state, attached, reset) {
        const open = attached.agent;
        if (!open) return;
        const view = await this.#tree(attached.tree_id).wireAgent(open.id, encode({
            attachment: attached.attachment, generation: state.generation, seq: attached.seq,
            mark: reset ? null : open.mark,
        }));
        if (state.node !== attached || attached.agent !== open) return;
        if (!view) {
            attached.agent = null;
            return;
        }
        if (view.frames.length > 0 && !this.#send(socket, state, view.frames)) return;
        attached.seq = view.seq;
        open.mark = view.mark;
    }

    // Whether another open socket shows `agent` of `tree`.
    #viewing(socket, tree, agent) {
        return this.ctx.getWebSockets().some(peer => {
            if (peer === socket || peer.readyState !== WebSocket.OPEN) return false;
            const node = peer.deserializeAttachment()?.node;
            return node?.tree_id === tree && node.agent?.id === agent;
        });
    }

    #keyedFrames(socket, state, attached, observed, woke) {
        if (observed?.kind !== "deltas" || woke) return false;
        let frames;
        try {
            frames = JSON.parse(this.Binding.wire_live(BigInt(attached.attachment), BigInt(attached.seq), encode(observed.deltas)));
        } catch {
            return false;
        }
        if (this.#send(socket, state, frames)) attached.seq += frames.length;
        return true;
    }

    // The attached line's numbered live segment while it still streams,
    // with the live revision it was read at; null when there is none.
    async #streaming(state, attached) {
        if (!attached.line || attached.turn === null) return null;
        const observed = await this.home.liveDeltas(
            identity(state), "tree:" + attached.tree_id, attached.line, 0);
        const prefix = observed?.prefix;
        return prefix && Number.isSafeInteger(prefix.segment) && !prefix.settled && prefix.turn === attached.turn
            ? { prefix, revision: observed.revision } : null;
    }

    async #liveText(socket, state, attached, prefix, woke) {
        if (prefix.turn !== attached.turn) {
            // Acceptance and its directory notification may be crossing the
            // first chunk. Read the committed turn before seeding a row.
            const view = await this.#read(state, attached);
            if (!this.#applyView(socket, state, attached, view) || prefix.turn !== attached.turn) return;
        }
        const sameSegment = prefix.start === attached.liveStart;
        const reseed = woke || !sameSegment || attached.liveBytes === null;
        // A settled segment is committed or about to be, and its committed
        // row shows it: no live row is seeded for it.
        if (prefix.settled && reseed) return;
        const offset = sameSegment && !woke ? attached.liveOffset : 0;
        // A segment only grows by appending, so the unsent suffix starts at
        // the UTF-16 length already sent; the prefix is not re-encoded.
        const sent = offset === 0 ? 0 : attached.liveChars;
        const text = sent === undefined
            ? decoder.decode(encoder.encode(prefix.text).subarray(offset))
            : prefix.text.slice(sent);
        const delta = { kind: "text", turn: prefix.turn, text };
        if (reseed) {
            const view = await this.#read(state, attached, { seed: delta });
            if (!this.#applyView(socket, state, attached, view) || !Number.isSafeInteger(view.live_bytes)) return;
        } else if (text !== "") {
            const seq = attached.seq + 1;
            const frame = this.Binding.wire_live_text(BigInt(attached.attachment), BigInt(seq),
                BigInt(attached.liveBytes), encode(delta));
            if (!this.#send(socket, state, [frame])) return;
            attached.seq = seq;
            attached.liveBytes += prefix.bytes - offset;
        }
        attached.liveStart = prefix.start;
        attached.liveOffset = prefix.bytes;
        attached.liveChars = prefix.text.length;
    }

    async #message(socket, state, queued) {
        const hello = state.generation === null;
        let op;
        try {
            op = queued.action ?? decode(this.activation.wire_input(queued.message, hello, binaryId));
            if (!queued.duplicate && op.id !== null && !remember(state, op.id)) return;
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
        try {
            if (queued.duplicate) this.#reply(socket, state, op.id, "duplicate_pending");
            else await this.#dispatch(socket, state, op);
        } catch (error) {
            if (op.id === null) throw error;
            if (!op.answered) this.#reply(socket, state, op.id, "refused");
        } finally {
            socket.serializeAttachment(state);
        }
    }

    async #dispatch(socket, state, op) {
        const reply = (kind, fields) => {
            const sent = this.#reply(socket, state, op.id, kind, fields);
            op.answered = sent;
            return sent;
        };
        const send = (...frames) => this.#send(socket, state, frames);
        const attached = state.node;
        switch (op.kind) {
            case "close":
                if (send(op.text)) socket.close(op.code, "");
                return;
            case "welcome":
                if (send(op.text)) {
                    state.generation = this.generation;
                    delete state.helloBy;
                }
                return;
            case "blob": {
                const rejected = this.#blobs.push(state.conn, op, Date.now());
                if (rejected.length) {
                    send(...rejected.map(({ id, reason }) => this.Binding.wire_blob_refused(id, reason)));
                }
                return;
            }
            case "reply":
                if (Array.isArray(op.discard_blobs) && op.discard_blobs.length > 0) {
                    this.#blobs.discard(state.conn, op.discard_blobs);
                    send(...op.discard_blobs.map(id => this.Binding.wire_blob_refused(id, "discarded")));
                }
                send(op.text);
                return;
            case "list": send(this.activation.wire_list(BigInt(op.id), encode(op))); return;
            case "rename": {
                const res = JSON.parse(this.activation.rename_session(
                    op.session,
                    op.title ?? undefined,
                    BigInt(Date.now()),
                ));
                if (res.kind === "renamed") {
                    this.home.notifyDirectory(res.tree_id);
                    reply("renamed", { session: res.session, title: res.title });
                } else if (res.kind === "unknown_session") {
                    reply("unknown_session");
                } else if (res.kind === "invalid_title") {
                    reply("invalid_title", { session: op.session, reason: res.reason });
                } else {
                    reply("malformed");
                }
                return;
            }
            case "archive": {
                const res = JSON.parse(this.activation.archive_session(
                    op.session,
                    Boolean(op.archived),
                    BigInt(Date.now()),
                ));
                if (res.kind === "archive_updated") {
                    this.home.notifyDirectory(res.tree_id);
                    reply("archive_updated", { session: res.session, archived: res.archived });
                } else {
                    reply("unknown_session");
                }
                return;
            }
            case "delete": {
                const tree_id = this.activation.find_session_tree(op.session);
                if (!tree_id) { reply("unknown_session"); return; }
                if (this.activation.has_pending_tree_outbox(tree_id)) {
                    reply("busy_session", { session: op.session });
                    return;
                }
                const tree = this.#tree(tree_id);
                let closed = typeof tree.closeForDelete === "function"
                    ? await tree.closeForDelete()
                    : (await tree.rootTurn()) === null;
                // A root prompt its line has not started, say while a
                // gateway outage holds it, is withdrawn so the session closes.
                // A turn the line already ended may not have reached the
                // tree yet: its terminal waits out a failed delivery's
                // backoff. Either way the line delivers now, briefly.
                if (!closed && typeof tree.rootLine === "function") {
                    const line = await tree.rootLine();
                    const stub = line ? objectStub(this.env.LINE, line) : null;
                    // A line that cannot answer leaves the session busy.
                    const withdrawn = stub ? await stub.editQueue({ op: "withdraw" }).catch(() => null) : null;
                    // Follow-ups a paused drain holds start only if the
                    // operator resumes it; deleting the session drops them.
                    const discarded = stub ? await stub.editQueue({ op: "discard_held" }).catch(() => null) : null;
                    const applied = [withdrawn, discarded].some(edit => edit?.kind === "edited" && edit.applied);
                    for (const end = Date.now() + 5_000; stub && !closed && Date.now() < end;) {
                        const idle = (await stub.deliverNow().catch(() => null))?.idle === true;
                        // A turn still running keeps the session busy.
                        if (!applied && !idle) break;
                        closed = await tree.closeForDelete();
                        if (!closed) await new Promise(resolve => setTimeout(resolve, 100));
                    }
                }
                if (!closed) {
                    reply("busy_session", { session: op.session });
                    return;
                }
                const res = JSON.parse(this.activation.delete_session(op.session, BigInt(Date.now())));
                if (res.kind === "deleted") {
                    // Only a committed deletion erases the Tree and its Lines.
                    try { await tree.forget(); } catch { /* The session stays deleted; storage is kept. */ }
                    await this.home.releaseImport(res.tree_id).catch(() => {});
                    this.#release(socket, state, tree_id);
                    this.home.notifyDirectory(res.tree_id);
                    reply("deleted", { session: res.session });
                } else if (res.kind === "busy") {
                    reply("busy_session", { session: op.session });
                } else {
                    reply("unknown_session");
                }
                return;
            }
            case "options": {
                // Both reads are bounded, and run together.
                const [presence, accounts] = await Promise.all([
                    this.home.runnerPresence(), this.home.optionAccounts(),
                ]);
                send(this.activation.wire_options(
                    BigInt(op.id),
                    encode(op.workspace ?? null),
                    BigInt(Math.floor(Date.now() / 1000)),
                    encode(presence),
                    encode(accounts),
                ));
                return;
            }
            case "watch":
                if (state.watch) { reply("one_in_flight"); return; }
                state.watch = { attachment: state.next++, seq: 0, include_archived: op.include_archived };
                if (reply("watching", { attachment: state.watch.attachment })) this.#publishWatch(socket, state, null);
                return;
            case "unwatch":
                if (state.watch?.attachment !== op.attachment) { reply("not_attached"); return; }
                state.watch = null;
                reply("detached");
                return;
            case "attach": {
                if (!this.activation.owns_tree(op.node.tree_id)) { reply("unknown_node"); return; }
                const node = { ...op.node, attachment: state.next++, cursor: null, seq: 0, turn: null,
                    live: 0, liveBytes: null, liveStart: null, liveOffset: 0, baselines: 0 };
                let view;
                try { view = await this.#read(state, node, { id: op.id, retained: op.retained }); }
                catch { reply("refused"); return; }
                if (!view) { reply("unknown_node"); return; }
                // The new attachment replaces the old without a `detached`
                // frame: that frame tells the client its session left the host.
                state.node = this.#applyView(socket, state, node, view) ? node : null;
                // The client asked for this session, so its queue may be read
                // from the line when Home holds none; the attachment is saved
                // first, as without the read.
                if (state.node) {
                    this.#publishWait(socket, state, node);
                    socket.serializeAttachment(state);
                    await this.#publishQueue(socket, state, node, true, !this.#queues.has(node.line));
                }
                return;
            }
            case "create": {
                const { id: _id, kind: _kind, ...request } = op;
                const result = await this.home.newSession(identity(state), request);
                reply("creation", { result });
                return;
            }
            case "stop":
            case "release": {
                const directory = await this.home.directory(identity(state));
                const row = directory.rows?.find(entry => entry.body?.session === op.session)?.body;
                if (!row) { reply("unknown_session"); return; }
                if (op.kind === "release") {
                    const turn = await this.#tree(row.node.tree_id).rootTurn();
                    this.#release(socket, state, row.node.tree_id);
                    reply(turn === null ? "released" : "resident");
                } else {
                    const turn = await this.#tree(row.node.tree_id).rootTurn();
                    if (turn === null) {
                        await this.#stopProcesses(state, row.node.tree_id);
                        reply("stopped");
                    } else await this.#stop(state, op.id, row.node.tree_id, turn, true, reply);
                }
                return;
            }
            default: break;
        }
        if (!attached || attached.attachment !== op.attachment) {
            if (Array.isArray(op.blobs) && op.blobs.length > 0) {
                this.#blobs.discard(state.conn, op.blobs);
                send(...op.blobs.map(id => this.Binding.wire_blob_refused(id, "discarded")));
            }
            reply("not_attached");
            return;
        }
        switch (op.kind) {
            case "detach": state.node = null; reply("detached"); break;
            case "quit": reply("accepted"); this.#detach(socket, state); break;
            case "submit":
                await this.#submit(socket, state, attached, op, reply, send);
                break;
            case "mail": {
                // Hosted operator mail reaches the root as a root submission:
                // urgent steers its running turn, otherwise it queues a
                // follow-up or starts a turn when idle. Child mail has no
                // hosted delivery path, so it is refused before any write.
                if (attached.tree_id !== attached.agent_id) { reply("unsupported"); break; }
                if (op.target !== attached.tree_id) {
                    reply("mail_refused", { detail: "hosted operator mail reaches only the root" });
                    break;
                }
                if (!op.client_id) { reply("malformed"); break; }
                const mode = attached.turn === null ? "prompt" : op.urgent ? "steer" : "follow_up";
                await this.#submit(socket, state, attached, {
                    ...op, kind: "submit", blobs: [], images: [],
                    request: { request_id: op.client_id, tree_id: "", text: op.text, mode },
                }, reply, send);
                break;
            }
            case "interrupt_node": {
                if (attached.tree_id !== attached.agent_id) { reply("unsupported"); break; }
                if (op.target === attached.tree_id) {
                    // The root's own turn keeps its exact-turn interrupt.
                    if (attached.turn === null) await this.#withdraw(attached, reply, send);
                    else await this.#stop(state, op.id, attached.tree_id, attached.turn, false, reply);
                    break;
                }
                const request_id = await operationId(state.conn, op.id);
                const result = await this.home.interruptNode(identity(state), {
                    request_id, tree_id: attached.tree_id, caller: attached.agent_id, target: op.target,
                });
                reply("control", { result, stop: false, client_id: null });
                break;
            }
            case "stop_all": {
                if (attached.tree_id !== attached.agent_id) { reply("unsupported"); break; }
                const request_id = await operationId(state.conn, op.id);
                const result = await this.home.stopAllTopology(identity(state), {
                    request_id, tree_id: attached.tree_id, caller: attached.agent_id, target: attached.agent_id,
                });
                reply("control", { result, stop: false, client_id: null });
                break;
            }
            case "topology": {
                const tree = await this.#tree(attached.tree_id).topology();
                if (!tree) { reply("unknown_node"); break; }
                if (!reply("accepted")) break;
                const seq = attached.seq + 1;
                const frame = this.Binding.wire_topology(BigInt(attached.attachment), BigInt(seq), encode(tree));
                if (encoder.encode(frame).byteLength <= MAX_OUTPUT / 2 && send(frame)) {
                    attached.seq = seq;
                    attached.topologyRev = tree.revision;
                }
                break;
            }
            case "fork": {
                if (attached.tree_id !== attached.agent_id) { reply("unsupported"); break; }
                // The root line exports its committed head; the fork's line
                // admits only a history matching that export's commitment.
                const source = await this.#tree(attached.tree_id).forkSource();
                if (!source) { reply("fork_busy"); break; }
                const exported = JSON.parse(await objectStub(this.env.LINE, "line:" + source.source_line)
                    .exportHistory(source.source_head));
                if (exported?.refused?.processes === true) { reply("fork_processes"); break; }
                if (!exported?.export) { reply("fork_busy"); break; }
                const result = await this.home.forkSession(identity(state), {
                    request_id: op.client_id, tree_id: attached.tree_id, source,
                    history_digest: exported.export.history_digest, ...(op.account ? { account: op.account } : {}),
                });
                if (result?.kind !== "created") { reply("creation", { result }); break; }
                if (reply("forked", { tree_id: result.tree_id })) {
                    send(this.Binding.wire_moved(BigInt(attached.attachment), result.tree_id, op.client_id));
                    state.node = null;
                }
                break;
            }
            case "compact": {
                if (attached.tree_id !== attached.agent_id || !attached.line) { reply("unsupported"); break; }
                // The operation is fixed by this request, so a retried
                // request names the same single paid compaction.
                const operation = "compact:" + await operationId(state.conn, op.id);
                const result = await objectStub(this.env.LINE, attached.line).compact(operation);
                if (result?.kind === "accepted") reply("accepted");
                else if (result?.kind === "busy" || result?.kind === "in_flight") reply("compact_busy");
                else if (result?.kind === "nothing") reply("nothing_to_compact");
                else reply("refused");
                break;
            }
            case "queue": {
                if (attached.tree_id !== attached.agent_id || !attached.line) { reply("unsupported"); break; }
                const result = await objectStub(this.env.LINE, attached.line).editQueue(op.edit);
                if (result?.kind !== "edited") { reply("refused"); break; }
                if (!reply("accepted")) break;
                // The new revisions land before the verdict that names them.
                await this.#publishQueue(socket, state, attached, true, true);
                // Resume and recover name no item, so no item verdict follows.
                if (op.edit.id === undefined) break;
                const seq = attached.seq + 1;
                if (send(this.Binding.wire_queue_edit(BigInt(attached.attachment), BigInt(seq),
                    op.edit.id, Boolean(result.applied)))) {
                    attached.seq = seq;
                }
                break;
            }
            case "interrupt":
                if (attached.tree_id !== attached.agent_id) reply("unsupported");
                else if (attached.turn === null) await this.#withdraw(attached, reply, send);
                else await this.#stop(state, op.id, attached.tree_id, attached.turn, false, reply);
                break;
            case "stop_processes": {
                if (attached.tree_id !== attached.agent_id) { reply("unsupported"); break; }
                // Home resolves each named node's Line through the Tree; the
                // Line stops its own jobs on its runner.
                const result = await this.home.stopProcesses(identity(state), {
                    tree_id: attached.tree_id, agent: op.agent ?? null, id: op.process ?? null,
                    interrupt: op.interrupt === true,
                });
                reply(STOP_REPLIES.has(result?.kind) ? result.kind : "unknown");
                break;
            }
            case "close_node": {
                if (attached.tree_id !== attached.agent_id) { reply("unsupported"); break; }
                const request_id = await operationId(state.conn, op.id);
                const result = await this.home.closeNode(identity(state), {
                    request_id, tree_id: attached.tree_id, caller: attached.agent_id, target: op.target,
                });
                reply("control", { result, stop: false, client_id: null });
                break;
            }
            case "resync":
                if (op.agent != null) {
                    if (attached.agent?.id !== op.agent) { reply("unknown_node"); break; }
                    if (reply("accepted")) await this.#publishAgent(socket, state, attached, true);
                    break;
                }
                {
                    const view = await this.#read(state, attached, { cursor: null });
                    reply("accepted");
                    this.#applyView(socket, state, attached, view);
                }
                break;
            case "call_detail": {
                if (attached.tree_id !== attached.agent_id) { reply("unsupported"); break; }
                if (op.call_id.length > 128 || (op.agent_id?.length ?? 0) > 128) {
                    reply("malformed");
                    break;
                }
                if (this.activation.find_session_tree(op.session_id) !== attached.tree_id) {
                    reply("unknown_session");
                    break;
                }
                if (!reply("accepted")) break;
                // Each read that fails leaves its part of the answer empty;
                // the answer then says why nothing was readable.
                let target = null;
                let canonical = null;
                try { target = await this.#tree(attached.tree_id).callTarget(op.agent_id, op.call_id); }
                catch { /* answered unavailable */ }
                if (target?.kind === "line") {
                    try { canonical = await objectStub(this.env.LINE, target.line).callDetail(op.call_id); }
                    catch { /* answered from the preview, or unavailable */ }
                }
                if (state.node !== attached) break;
                const seq = attached.seq + 1;
                const frame = this.Binding.wire_call_detail(BigInt(attached.attachment), BigInt(seq), encode({
                    session_id: op.session_id, call_id: op.call_id, agent_id: op.agent_id ?? null,
                    target, canonical,
                }));
                if (send(frame)) attached.seq = seq;
                break;
            }
            case "open_agent": {
                if (attached.tree_id !== attached.agent_id) { reply("unsupported"); break; }
                if (this.#viewing(socket, attached.tree_id, op.agent)) {
                    reply("refused_for_role", { row: "transcript" });
                    break;
                }
                // Claim the view before reading it, so a peer opening the
                // same agent meanwhile is refused.
                const prior = attached.agent ?? null;
                const open = { id: op.agent, mark: null };
                attached.agent = open;
                socket.serializeAttachment(state);
                let view;
                try {
                    view = await this.#tree(attached.tree_id).wireAgent(op.agent, encode({
                        attachment: attached.attachment, generation: state.generation, seq: attached.seq,
                        mark: null,
                    }));
                } catch {
                    view = undefined;
                }
                if (!view) {
                    if (attached.agent === open) attached.agent = prior;
                    reply(view === null ? "unknown_node" : "refused");
                    break;
                }
                if (!reply("accepted") || state.node !== attached || attached.agent !== open) break;
                if (send(...view.frames)) {
                    attached.seq = view.seq;
                    open.mark = view.mark;
                }
                break;
            }
            case "close_agent":
                attached.agent = null;
                reply("accepted");
                break;
            case "older":
            case "row": {
                const view = await this.#read(state, attached, { id: op.id, history: op });
                if (view) send(...view.frames);
                else reply("unknown_node");
                break;
            }
            case "status":
                send(...JSON.parse(this.Binding.wire_status(BigInt(op.id), BigInt(attached.attachment),
                    BigInt(attached.baselines))));
                break;
            default: throw new Error("unrecognized wire action");
        }
    }

    async #submit(socket, state, attached, op, reply, send) {
        const discardBlobs = (reason = "discarded") => {
            if (Array.isArray(op.blobs) && op.blobs.length > 0) {
                this.#blobs.discard(state.conn, op.blobs);
                send(...op.blobs.map(id => this.Binding.wire_blob_refused(id, reason)));
            }
        };
        if (attached.tree_id !== attached.agent_id) {
            discardBlobs();
            reply("unsupported");
            return;
        }
        const mode = op.request.mode ?? "prompt";
        let target_turn_id = op.request.target_turn_id ?? null;
        if (mode === "steer") {
            target_turn_id = attached.turn ?? await this.#tree(attached.tree_id).rootTurn();
            if (!target_turn_id) {
                discardBlobs();
                reply("refused");
                return;
            }
        } else if (mode === "follow_up") {
            target_turn_id = attached.turn ?? "queue";
        }
        let staged = null;
        if (Array.isArray(op.blobs) && op.blobs.length > 0) {
            const taken = this.#blobs.take(state.conn, op.blobs);
            if (!taken || taken.length !== (op.images?.length ?? 0)) {
                discardBlobs("discarded");
                reply("malformed");
                return;
            }
            staged = op.images.map((meta, idx) => ({
                name: meta.name,
                media_type: meta.media_type,
                data_base64: taken[idx],
            }));
        }
        const payload = {
            ...op.request,
            tree_id: attached.tree_id,
            mode,
            ...(target_turn_id ? { target_turn_id } : {}),
        };
        const result = await this.home.submitSession(identity(state), payload, staged);
        const { duplicate = false, ...receipt } = result;
        const client_id = op.request.request_id;
        if (reply("control", { result: receipt, stop: false, client_id, duplicate }) &&
            result.kind === "settled" && result.outcome === "accepted" && !duplicate) {
            const seq = attached.seq + 1;
            if (send(this.Binding.wire_draft_accepted(BigInt(attached.attachment), BigInt(seq), client_id, op.request.text, mode))) {
                attached.seq = seq;
            }
        }
    }

    /**
     * An interrupt while no root turn runs withdraws the prompt the root's
     * line has not started; the composer stops showing it as sending.
     */
    async #withdraw(attached, reply, send) {
        const result = attached.line
            ? await objectStub(this.env.LINE, attached.line).editQueue({ op: "withdraw" }).catch(() => null)
            : null;
        if (!reply("accepted") || result?.kind !== "edited" || !result.applied) return;
        const seq = attached.seq + 1;
        if (send(this.Binding.wire_prompt_correlation_reset(BigInt(attached.attachment), BigInt(seq)))) {
            attached.seq = seq;
        }
    }

    async #stop(state, id, tree_id, turn, stop, reply) {
        const request_id = await operationId(state.conn, id);
        const result = await this.home.stopSession(identity(state), { request_id, tree_id, turn });
        if (stop) await this.#stopProcesses(state, tree_id);
        if (stop && result.kind === "settled" && result.outcome === "accepted") {
            // A Tree receipt proves that it queued the exact interrupt,
            // not that the Line's turn already ended.
            const until = Date.now() + 2_000;
            const tree = this.#tree(tree_id);
            try {
                do {
                    if (await tree.rootTurn() !== turn) { reply("stopped"); return; }
                    await new Promise(resolve => setTimeout(resolve, 100));
                } while (Date.now() < until);
            } catch {
                // Do not turn loss of the observation into proof of a stop.
            }
            reply("unknown");
            return;
        }
        reply("control", { result, stop, client_id: null });
    }

    // A session stop also stops every process of the session, its
    // subagents' too, running turn or not; an interrupt leaves them. A
    // session placed on no runner has none, and its lines refuse.
    async #stopProcesses(state, tree_id) {
        try {
            await this.home.stopProcesses(identity(state), { tree_id, agent: null, id: null, interrupt: false });
        } catch {
            // The turn's stop stands; a process left running stays listed.
        }
    }

    #detach(socket, state) {
        this.#send(socket, state, [this.Binding.wire_detached(BigInt(state.node.attachment))]);
        state.node = null;
    }

    #release(socket, state, tree) {
        if (state.node?.tree_id === tree) this.#detach(socket, state);
        for (const peer of this.ctx.getWebSockets()) {
            if (peer === socket || peer.deserializeAttachment()?.node?.tree_id !== tree) continue;
            const work = this.#pending(peer);
            work.releases.add(tree);
            this.ctx.waitUntil(this.#drain(peer, work));
        }
    }
}

function validTurn(turn) {
    return typeof turn === "string" && /^[0-9a-f-]{36}$/.test(turn) ? turn : null;
}
