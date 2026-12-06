import { DurableObject } from "cloudflare:workers";
import { LineObject, RunnerOptions, TreeBinding, initSync } from "./plakd_cloudflare.js";
import wasm from "./plakd_cloudflare_bg.wasm";
import { alarmHost, objectStub, openRunnerLeg, sqlHost } from "./adapters.mjs";
import { installGatewayBinding } from "./gateway.mjs";
import { serveIngress } from "./src/ingress.mjs";
export { Home } from "./src/home.mjs";

/** @typedef {{kind: "admitted", revision: bigint, generation: bigint}} Admitted */
/** @typedef {{kind: "retry_later", revision: bigint, supportedRevision: bigint}} RetryLater */
/** @typedef {Admitted | RetryLater} Admission */
/** @typedef {{src: string, dst: string}} Stream */
/** @typedef {{proto: number, stream: Stream, seq: number, msg_id: string, expect: unknown, body: unknown}} Envelope */

function admissionReply(result) {
    try {
        const { revision, generation, supported_revision: supportedRevision } = result;
        return supportedRevision === undefined
            ? { kind: "admitted", revision, generation }
            : { kind: "retry_later", revision, supportedRevision };
    } finally {
        result.free();
    }
}

export class Tree extends DurableObject {
    #ready;
    #alarm;
    #liveRevisions = new Map();

    constructor(ctx, env) {
        super(ctx, env);
        this.#alarm = alarmHost(ctx.storage);
        this.#ready = ctx.blockConcurrencyWhile(async () => {
            const key = ctx.id.name;
            let id;
            if (key?.startsWith("tree:")) {
                id = key.slice("tree:".length);
            } else if (key === undefined) {
                // Alarm activations may only have the opaque platform id.
                id = ctx.storage.sql.exec("SELECT tree_id FROM coordinator_tree WHERE singleton=1").one().tree_id;
            } else {
                throw new Error("invalid tree object name");
            }
            initSync({ module: wasm });
            const tree = new TreeBinding(sqlHost(ctx.storage), id, BigInt(Date.now()));
            const admission = admissionReply(tree.admission());
            if (admission.kind === "admitted") await this.#schedule(tree);
            return { tree, admission, key: `tree:${id}` };
        });
    }

    async admission() {
        return (await this.#ready).admission;
    }

    /** @param {Stream} stream @param {Envelope[]} batch @param {number} ack */
    async deliver(stream, batch, ack = 0) {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") return { kind: "retry_later" };
        if (!Number.isSafeInteger(ack) || ack < 0 ||
            batch.some(frame => !Number.isSafeInteger(frame.seq))) {
            throw new Error("invalid tree delivery sequence");
        }
        if (batch.length === 0) return [];
        const outcome = await this.ctx.blockConcurrencyWhile(async () => {
            await this.#armFallback();
            try {
                return { replies: JSON.parse(tree.deliver(JSON.stringify(stream), JSON.stringify(batch), BigInt(ack), BigInt(Date.now()))) };
            } catch (error) {
                return { error };
            } finally {
                // Earlier messages may have committed even if a later one failed.
                await this.#schedule(tree);
            }
        });
        if ("error" in outcome) throw outcome.error;
        this.ctx.waitUntil(this.#projectDirectory(tree));
        return outcome.replies;
    }

    /** @param {{conn: string, node: string, cursor: string | null}} attachment */
    async attach(attachment) {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") return { kind: "retry_later" };
        const cursor = attachment.cursor === null ? undefined : BigInt(attachment.cursor);
        if (cursor !== undefined && (cursor < 0n || cursor > 0xffffffffffffffffn)) {
            throw new Error("invalid tree frame cursor");
        }
        return JSON.parse(tree.attach(attachment.node, cursor));
    }

    async directory() {
        const { tree, admission } = await this.#ready;
        return admission.kind === "admitted" ? JSON.parse(tree.directory())?.projection ?? null : null;
    }

    async wireAttach(node, read) {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("Tree not admitted");
        return JSON.parse(tree.wire_attach(node, read));
    }

    async rootTurn() {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("Tree not admitted");
        return tree.root_turn() ?? null;
    }

    async projectDeltas(projection) {
        const { tree, admission, key } = await this.#ready;
        const { proto, stream, revision, body } = projection;
        if (admission.kind !== "admitted" || proto !== 1 || stream.dst !== key ||
            !Number.isSafeInteger(revision) || revision <= 0 || !Array.isArray(body) || body.length > 32 ||
            !tree.has_line(stream.src) || revision <= (this.#liveRevisions.get(stream.src) ?? 0)) {
            return false;
        }
        this.#liveRevisions.set(stream.src, revision);
        try {
            await objectStub(this.env.HOME, "home").projectDeltas({
                proto, stream: { src: key, dst: "home" }, revision, body: { line: stream.src, deltas: body },
            });
            return true;
        } catch {
            return false;
        }
    }

    async alarm() {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") return;
        await this.#armFallback();
        try {
            const pending = JSON.parse(tree.alarm(BigInt(Date.now())));
            for (const { envelope, ack } of pending) {
                const { stream, seq } = envelope;
                try {
                    const replies = await objectStub(this.env.LINE, stream.dst).deliver(stream, [envelope], ack);
                    const delivery = Array.isArray(replies) ? replies[0] : undefined;
                    if (delivery?.kind === "receipt" && tree.acknowledge(JSON.stringify(delivery.body), BigInt(Date.now()))) {
                        continue;
                    }
                } catch {
                    // Transport and refused local publication both keep the exact envelope.
                }
                tree.retry_at(stream.dst, BigInt(seq), BigInt(Date.now() + 1000 + Math.floor(Math.random() * 1000)));
            }
        } finally {
            await this.#schedule(tree);
        }
        this.ctx.waitUntil(this.#projectDirectory(tree));
    }

    async #projectDirectory(tree) {
        try {
            const update = JSON.parse(tree.directory());
            if (!update) return;
            for (const line of update.closed_lines) this.#liveRevisions.delete(line);
            await objectStub(this.env.HOME, "home").projectDirectory(update.projection, update.closed_lines);
        } catch {
            // Latest-wins observation. Home can read the durable snapshot again.
        }
    }

    async #armFallback() {
        const fallback = Date.now() + 1000;
        const previous = await this.#alarm.get();
        if (previous === null || previous <= Date.now() || previous > fallback) {
            await this.#alarm.set(fallback);
        }
    }

    async #schedule(tree) {
        const deadline = tree.next_alarm();
        if (deadline === undefined) await this.#alarm.clear();
        else await this.#alarm.set(Math.max(Date.now(), Number(deadline)));
    }
}

let gatewayInstalled = false;

// The deployment binding is installed once per isolate, never from request data.
function useGateway(binding) {
    if (binding !== undefined && !gatewayInstalled) {
        installGatewayBinding(binding);
        gatewayInstalled = true;
    }
}

function treeStub(env, dst) {
    if (!dst.startsWith("tree:")) throw new Error("line facts go only to the owning tree");
    return objectStub(env.TREE, dst);
}

// An alarm activation may carry only the opaque platform id; a created line
// recorded its own identity.
function lineKey(ctx) {
    const name = ctx.id.name;
    if (name !== undefined) {
        if (!name.startsWith("line:")) throw new Error("invalid line object name");
        return name;
    }
    const { sql } = ctx.storage;
    const created = [...sql.exec("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='line_state'")];
    const row = created.length === 0 ? undefined : [...sql.exec("SELECT line FROM line_state")][0];
    if (row === undefined) throw new Error("unnamed line object has no recorded identity");
    return "line:" + row.line;
}

// Symbol-keyed members are not RPC methods. Only the offline harness's
// subclass overrides them.
export const lineHooks = { cut: Symbol("line cut"), ready: Symbol("line ready") };

// A Line holds one agent line's session store and drives its turns. The tree
// reaches it only through `deliver`; every reply is a stored receipt.
export class Line extends DurableObject {
    #ready;
    #id;

    constructor(ctx, env) {
        super(ctx, env);
        this.#ready = ctx.blockConcurrencyWhile(async () => {
            this.#id = lineKey(ctx);
            initSync({ module: wasm });
            useGateway(env.GATEWAY);
            // Runner pairings and the hosted endpoint key come from deployment
            // configuration and secrets, never from RPC or wire input.
            const runners = new RunnerOptions(env.HOME_ID ?? "", env.RUNNER_EDGE_KEY ?? "", env.RUNNERS ?? "");
            const reply = LineObject.admit(sqlHost(ctx.storage), this.#platform(), this.#id,
                env.GATEWAY_KEY ?? "", runners);
            try {
                if (reply.revision !== undefined) {
                    return { admission: { kind: "retry_later", revision: reply.revision,
                        supportedRevision: reply.supported_revision } };
                }
                const object = reply.take();
                object.wake();
                return { object, admission: { kind: "admitted", revision: object.revision,
                    generation: object.generation } };
            } finally {
                reply.free();
            }
        });
    }

    #platform() {
        const { ctx, env } = this;
        return {
            deliver: async (dst, batch, ack) => {
                const reply = await treeStub(env, dst).deliver({ src: this.#id, dst }, JSON.parse(batch), ack);
                if (reply?.kind === "retry_later") return JSON.stringify([{ kind: "retry_later" }]);
                if (!Array.isArray(reply)) throw new Error("tree did not accept line facts");
                return JSON.stringify(reply);
            },
            settingsAt: async revision => JSON.stringify(
                await objectStub(env.HOME, "home").settingsAt(revision) ?? null),
            exportHistory: async (line, head) => {
                const reply = await objectStub(env.LINE, "line:" + line).exportHistory(head);
                if (typeof reply !== "string") throw new Error("source line did not export");
                return reply;
            },
            live: (dst, projection) => {
                treeStub(env, dst).projectDeltas(JSON.parse(projection)).catch(() => {});
            },
            alarm: at => (at === undefined || at === null ? ctx.storage.deleteAlarm()
                : ctx.storage.setAlarm(at)),
            report: message => console.error(message),
            openRunner: (deployment, machine, route) => openRunnerLeg(env.RUNNER_LINK, deployment, machine, route),
            cut: name => this[lineHooks.cut](name),
        };
    }

    /** @returns {Promise<Admission>} */
    async admission() {
        return (await this.#ready).admission;
    }

    /**
     * @param {Stream} stream
     * @param {Envelope[]} batch
     * @param {number} ack The sender's committed acknowledgement watermark.
     * @returns {Promise<object[] | RetryLater>} One delivery per envelope.
     */
    async deliver(stream, batch, ack = 0) {
        const { object, admission } = await this.#ready;
        if (!object) return admission;
        if (stream?.dst !== this.#id || !Number.isSafeInteger(ack) || ack < 0) {
            throw new Error("misrouted line stream");
        }
        const deliveries = [];
        for (const envelope of batch) {
            if (envelope.stream?.src !== stream.src || envelope.stream?.dst !== stream.dst) {
                throw new Error("envelope does not match its stream");
            }
            this[lineHooks.cut]("before_receive");
            deliveries.push(JSON.parse(object.receive(JSON.stringify(envelope), ack)));
            this[lineHooks.cut]("after_receive");
        }
        object.wake();
        return deliveries;
    }

    /** @param {Stream} stream @param {number} ack */
    async prune(stream, ack) {
        const { object, admission } = await this.#ready;
        if (!object) return admission;
        if (stream?.dst !== this.#id || !Number.isSafeInteger(ack) || ack < 0) {
            throw new Error("misrouted line stream");
        }
        object.prune(stream.src, ack);
        return { kind: "pruned" };
    }

    async alarm() {
        const { object } = await this.#ready;
        object?.alarm();
    }

    /**
     * Portable history at one exact quiescent head, for a seeded fork or
     * rebind recorded by the tree. The destination admits it only against
     * its recorded seed.
     * @param {string} head
     */
    async exportHistory(head) {
        const { object, admission } = await this.#ready;
        if (!object) return admission;
        return object.export_history(head);
    }

    /** A reset point; production never resets. @param {string} _name */
    [lineHooks.cut](_name) {
        return false;
    }

    [lineHooks.ready]() {
        return this.#ready;
    }
}

export default {
    fetch(request, env) {
        return serveIngress(request, env);
    },
};
