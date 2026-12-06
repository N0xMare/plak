import { DurableObject } from "cloudflare:workers";
import { ObjectKind, admit_object, initSync } from "./plakd_cloudflare.js";
import wasm from "./plakd_cloudflare_bg.wasm";
import { sqlHost } from "./adapters.mjs";

/** @typedef {{kind: "admitted", revision: bigint, generation: bigint}} Admitted */
/** @typedef {{kind: "retry_later", revision: bigint, supportedRevision: bigint}} RetryLater */
/** @typedef {Admitted | RetryLater} Admission */
/** @typedef {RetryLater | {kind: "unsupported"}} StubReply */
/** @typedef {{src: string, dst: string}} Stream */
/** @typedef {{proto: number, stream: Stream, seq: number, msg_id: string, expect: unknown, body: unknown}} Envelope */

/** @returns {Admission} */
function admit(storage, objectKind) {
    initSync({ module: wasm });
    const result = admit_object(sqlHost(storage), objectKind);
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

    /** @param {{principal: string, exp: number}} identity */
    openWire(identity) { return unsupported(this); }
}

export class Tree extends HostedObject {
    constructor(ctx, env) { super(ctx, env, ObjectKind.Tree); }

    /** @param {Stream} stream @param {Envelope[]} batch */
    deliver(stream, batch) { return unsupported(this); }

    /** @param {{conn: string, node: string, cursor: string | null}} attachment */
    attach(attachment) { return unsupported(this); }
}

export class Line extends HostedObject {
    constructor(ctx, env) { super(ctx, env, ObjectKind.Line); }

    /** @param {Stream} stream @param {Envelope[]} batch */
    deliver(stream, batch) { return unsupported(this); }
}

export default {
    fetch() {
        // W16 owns authenticated ingress. Do not route any request yet.
        return new Response(null, { status: 404 });
    },
};
