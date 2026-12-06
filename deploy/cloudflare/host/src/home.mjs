import { DurableObject } from "cloudflare:workers";
import { HomeActivation, initSync } from "../plakd_cloudflare.js";
import wasm from "../plakd_cloudflare_bg.wasm";
import { objectStub, socketHost, sqlHost } from "../adapters.mjs";

const DECODER = new TextDecoder("utf-8", { fatal: true });
const SETTINGS_BYTES = 1_000_000;
const LIVE_BATCH_BYTES = 64 * 1024;
const LIVE_STREAM_LIMIT = 64;
const ENCODER = new TextEncoder();
const RETRY_MS = 2_000;
const now = () => BigInt(Date.now());
const etag = revision => ({ etag: '"' + revision + '"' });
const response = (status, headers) => new Response(null, { status, headers });
const liveKey = (tree, line) => JSON.stringify([tree, line]);

async function readSettings(body) {
    if (!body) return null;
    const reader = body.getReader();
    try {
        let size = 0;
        const chunks = [];
        for (;;) {
            const { value, done } = await reader.read();
            if (done) break;
            size += value.byteLength;
            if (size > SETTINGS_BYTES) {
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

// W18 supplies an edge bind / terminal-job proof hook here. This route has
// no way to manufacture such evidence from a request or mutate a pin yet.
function beginPairing(_operation, _body) {
    return { kind: "unsupported" };
}

export class Home extends DurableObject {
    #ready;
    #activation;
    #liveDeltas = new Map();

    constructor(ctx, env) {
        super(ctx, env);
        this.#ready = ctx.blockConcurrencyWhile(async () => {
            initSync({ module: wasm });
            this.#activation = new HomeActivation(sqlHost(ctx.storage), crypto.randomUUID(), now());
            const result = JSON.parse(this.#activation.admission());
            result.revision = BigInt(result.revision);
            if (result.kind === "retry_later") {
                result.supportedRevision = BigInt(result.supportedRevision);
            } else {
                result.generation = BigInt(result.generation);
                this.#recheckSockets();
                await this.#publishAlarm();
            }
            return result;
        });
    }

    admission() { return this.#ready; }

    #allows(identity) {
        return this.#activation.allows(JSON.stringify(identity), now());
    }

    /** Verified Worker RPC argument. W15 implements ticket and wire handling. */
    async openWire(identity) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        return { kind: this.#allows(identity) ? "unsupported" : "refused" };
    }

    /** W15 calls this with the ticket's saved identity, never request headers. */
    async registerSocket(socket, identity, attachment) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted" || !this.#allows(identity)) return false;
        socketHost(this.ctx).accept(socket, { ...attachment, ...identity }, [identity.principal]);
        return true;
    }

    /** Internal socket-registry hook; never independently routed from ingress. */
    closePrincipal(principal) {
        for (const socket of socketHost(this.ctx).sockets(principal)) {
            this.#closeSocket(socket);
        }
    }

    #closeSocket(socket) {
        // A closing socket may still be returned by getWebSockets.
        if (socket.readyState === WebSocket.OPEN) socket.close(1008, "access revoked");
    }

    #recheckSockets() {
        const registry = socketHost(this.ctx);
        const sockets = registry.sockets();
        if (!sockets.length) return;
        const { document } = JSON.parse(this.#activation.settings());
        const principals = new Set(document?.principals);
        const time = Math.floor(Date.now() / 1000);
        for (const socket of sockets) {
            const identity = registry.attachment(socket);
            if (!principals.has(identity?.principal) || !(time < identity.exp)) this.#closeSocket(socket);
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
                const document = await readSettings(body);
                if (!HomeActivation.is_owner(verified, owner, now())) return { kind: "refused" };
                if (document === null) return response(400);
                const result = JSON.parse(this.#activation.put_settings(operation.expectedRevision, document));
                if (result.kind === "stale") return response(412);
                if (result.kind === "invalid") return response(400);
                for (const principal of result.removed) this.closePrincipal(principal);
                return response(204, etag(result.revision));
            }
            case "pair":
            case "unpair":
                return beginPairing(operation, body);
            case "import": // The settled-session import transition belongs to W21.
                return { kind: "unsupported" };
            default:
                return response(404);
        }
    }

    async projectDirectory(frame) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        const value = frame.revision;
        if (!Object.hasOwn(frame, "body") || (typeof value !== "bigint" && !Number.isSafeInteger(value))
            || value < 0 || value > 0xffff_ffff_ffff_ffffn) return { kind: "refused" };
        const encoded = JSON.stringify({ ...frame, revision: JSON.rawJSON(String(value)) });
        return { kind: JSON.parse(this.#activation.project_directory(encoded)) };
    }

    /** A live observation is not durable evidence. W15 repairs gaps with a Tree snapshot. */
    async projectDeltas({ proto, stream, revision, body }) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (proto > 1) return { kind: "retry_later" };
        const tree = stream?.src;
        const { line, deltas } = body ?? {};
        if (proto !== 1 || stream?.dst !== "home"
            || typeof tree !== "string" || !tree.startsWith("tree:") || tree.length <= 5 || tree.length > 64
            || typeof line !== "string" || !line.startsWith("line:") || line.length <= 5 || line.length > 64
            || !Number.isSafeInteger(revision) || revision <= 0
            || !Array.isArray(deltas) || deltas.length > 32) return { kind: "refused" };
        const key = liveKey(tree, line);
        const previous = this.#liveDeltas.get(key);
        if (previous && revision <= previous.revision) return { kind: "unchanged" };
        if (!previous && this.#liveDeltas.size >= LIVE_STREAM_LIMIT) return { kind: "snapshot_required" };
        if (ENCODER.encode(JSON.stringify(deltas)).byteLength > LIVE_BATCH_BYTES) {
            this.#liveDeltas.set(key, { revision, deltas: null });
            return { kind: "snapshot_required" };
        }
        // Do not evict a retained stream's fence to make space for another.
        this.#liveDeltas.set(key, { revision, deltas });
        return { kind: "applied" };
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
        // Recover the durable baseline before using this live cursor again.
        if (latest.revision > after + 1 || latest.deltas === null) {
            return { kind: "snapshot_required", revision: latest.revision };
        }
        return { kind: "deltas", ...latest };
    }

    /** Internal Tree/Line RPC. This is not a browser or admin ingress route. */
    async settingsAt(revision) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        return JSON.parse(this.#activation.settings_at(BigInt(revision)));
    }

    /** The wire dispatcher checks identity on each read, including after a wake. */
    async directory(identity) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        const rows = JSON.parse(this.#activation.directory(), (key, value, context) =>
            key === "revision" && !Number.isSafeInteger(value) && /^\d+$/.test(context?.source ?? "")
                ? BigInt(context.source) : value);
        return { kind: "directory", rows };
    }

    newSession(identity, request) {
        const candidate = crypto.randomUUID();
        return this.#sendTreeRequest(identity, request, (verified, input) =>
            this.#activation.new_session(verified, input, candidate, now()));
    }

    /** W15 supplies the verified identity and the exact turn from the attachment. */
    stopSession(identity, request) {
        return this.#sendTreeRequest(identity, request, (verified, input) =>
            this.#activation.stop_session(verified, input, now()));
    }

    async #sendTreeRequest(identity, request, begin) {
        const admission = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        if (!this.#allows(identity)) return { kind: "refused" };
        const input = JSON.stringify(request);
        const verified = JSON.stringify(identity);
        const reserve = () => JSON.parse(begin(verified, input));
        const result = await this.ctx.blockConcurrencyWhile(async () => {
            // Schedule before enqueuing. A reset between SQL commit
            // and RPC must still wake the sender; an extra alarm is harmless.
            await this.#arm(now() + BigInt(RETRY_MS));
            return reserve();
        });
        if (result.kind === "pending") await this.#deliverToTree("tree:" + (result.tree_id ?? request.tree_id));
        await this.ctx.blockConcurrencyWhile(() => this.#publishAlarm());
        return result.kind === "pending" ? reserve() : result;
    }

    async #deliverToTree(dst) {
        const { batch, ack } = JSON.parse(this.#activation.pending_delivery(dst));
        if (!batch.length) return;
        const frame = batch[0];
        try {
            const [reply] = await objectStub(this.env.TREE, dst).deliver(frame.stream, batch, ack);
            if (reply?.kind === "receipt" && this.#activation.settle_delivery(JSON.stringify(reply.body), now())) return;
        } catch {
            // A Tree receipt may have been lost or failed local settlement.
        }
        const delay = RETRY_MS + Math.floor(Math.random() * RETRY_MS);
        this.#activation.retry_delivery(dst, BigInt(frame.seq), now() + BigInt(delay));
    }

    async #arm(deadline) {
        const current = await this.ctx.storage.getAlarm();
        if (current === null || BigInt(current) > deadline) {
            await this.ctx.storage.setAlarm(Number(deadline));
        }
    }

    #publishAlarm() {
        const deadline = this.#activation.next_alarm();
        return deadline === undefined
            ? this.ctx.storage.deleteAlarm()
            : this.ctx.storage.setAlarm(Number(deadline));
    }

    async alarm() {
        const admitted = await this.#ready;
        if (admitted.kind !== "admitted") return;
        const due = JSON.parse(this.#activation.due_deliveries(now()));
        if (due.length) {
            await this.ctx.blockConcurrencyWhile(() => this.#arm(now() + BigInt(RETRY_MS)));
            for (const dst of due) await this.#deliverToTree(dst);
        }
        await this.ctx.blockConcurrencyWhile(() => this.#publishAlarm());
    }
}
