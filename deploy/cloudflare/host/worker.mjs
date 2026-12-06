import { DurableObject } from "cloudflare:workers";
import { ObjectKind, TreeBinding, admit_object, initSync } from "./plakd_cloudflare.js";
import wasm from "./plakd_cloudflare_bg.wasm";
import { alarmHost, objectStub, sqlHost } from "./adapters.mjs";
import { serveIngress } from "./src/ingress.mjs";

/** @typedef {{kind: "admitted", revision: bigint, generation: bigint}} Admitted */
/** @typedef {{kind: "retry_later", revision: bigint, supportedRevision: bigint}} RetryLater */
/** @typedef {Admitted | RetryLater} Admission */
/** @typedef {RetryLater | {kind: "unsupported"}} StubReply */
/** @typedef {{src: string, dst: string}} Stream */
/** @typedef {{proto: number, stream: Stream, seq: number, msg_id: string, expect: unknown, body: unknown}} Envelope */

/** @returns {Admission} */
function admit(storage, objectKind) {
    initSync({ module: wasm });
    return admissionReply(admit_object(sqlHost(storage), objectKind));
}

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

class HostedObject extends DurableObject {
    #ready;

    constructor(ctx, env, objectKind) {
        super(ctx, env);
        this.#ready = ctx.blockConcurrencyWhile(async () => admit(ctx.storage, objectKind));
    }

    /** @returns {Promise<Admission>} */
    admission() {
        return this.#ready;
    }
}

/** @returns {Promise<StubReply>} */
async function unsupported(object) {
    const admission = await object.admission();
    return admission.kind === "retry_later" ? admission : { kind: "unsupported" };
}

export class Home extends HostedObject {
    constructor(ctx, env) { super(ctx, env, ObjectKind.Home); }

    /** @param {Stream} stream @param {Envelope[]} batch */
    deliver(stream, batch) { return unsupported(this); }

    /** @param {{principal: string, exp: number}} identity Verified Access expiry in Unix seconds. */
    openWire(identity) { return unsupported(this); }

    /**
     * @param {{principal: string, exp: number}} identity Verified owner service-token admission.
     * @param {object} operation Parsed operation and expected revision, when required.
     * @param {ReadableStream | null} body Untrusted document stream.
     */
    admin(identity, operation, body) { return unsupported(this); }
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
        return admission.kind === "admitted" ? JSON.parse(tree.directory()) : null;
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
            const projection = JSON.parse(tree.directory());
            if (projection) await objectStub(this.env.HOME, "home").projectDirectory(projection);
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

export class Line extends HostedObject {
    constructor(ctx, env) { super(ctx, env, ObjectKind.Line); }

    /** @param {Stream} stream @param {Envelope[]} batch */
    deliver(stream, batch) { return unsupported(this); }
}

export default {
    fetch(request, env) {
        return serveIngress(request, env);
    },
};
