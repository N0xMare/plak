import { DurableObject } from "cloudflare:workers";
import { LineObject, LineTools, RunnerOptions, TreeBinding, initSync } from "./plakd_cloudflare.js";
import wasm from "./plakd_cloudflare_bg.wasm";
import {
    RedeliveryFailures, alarmHost, installMcpBindings, objectStub, openRunnerLeg, redeliveryDelay, sqlHost,
} from "./adapters.mjs";
import { installGatewayBinding } from "./gateway.mjs";
import { serveIngress } from "./src/ingress.mjs";
export { Home } from "./src/home.mjs";

/** @typedef {{kind: "admitted", revision: bigint, generation: bigint}} Admitted */
/** @typedef {{kind: "retry_later", revision: bigint, supportedRevision: bigint}} RetryLater */
/** @typedef {Admitted | RetryLater} Admission */
/** @typedef {{src: string, dst: string}} Stream */
/** @typedef {{proto: number, stream: Stream, seq: number, msg_id: string, expect: unknown, body: unknown}} Envelope */

// The KV marker of a deleted session's Tree, set once Home commits the
// deletion; the Tree's alarm then erases its lines and itself.
const FORGET = "plak:forget";
const FORGET_RETRY_MS = 2_000;
const FORGOTTEN = Object.freeze({ kind: "forgotten" });
// While a VCS run is in flight, a step it has not yet re-armed stays due;
// the alarm waits this long instead of firing at once to find it running.
const VCS_BUSY_MS = 1_000;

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
    #failures;
    // The tree's one VCS run in flight, or null.
    #vcs = null;
    // The last alarm write; writes run one at a time.
    #scheduled = Promise.resolve();

    constructor(ctx, env) {
        super(ctx, env);
        this.#alarm = alarmHost(ctx.storage);
        this.#failures = new RedeliveryFailures(ctx.storage);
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
            return { tree, admission, key: "tree:" + id };
        });
    }

    async admission() {
        return (await this.#ready).admission;
    }

    /** @param {Stream} stream @param {Envelope[]} batch @param {number} ack */
    async deliver(stream, batch, ack = 0) {
        if (batch.some(frame => !Number.isSafeInteger(frame.seq))) {
            throw new Error("invalid tree delivery sequence");
        }
        const replies = await this.#deliver(stream, JSON.stringify(batch), ack);
        return typeof replies === "string" ? JSON.parse(replies) : replies;
    }

    /**
     * A Line's facts: the batch and its replies stay the JSON text Rust
     * encoded on both sides.
     * @param {Stream} stream @param {string} batch @param {number} ack
     */
    async deliverFacts(stream, batch, ack) {
        if (typeof batch !== "string") throw new Error("invalid tree delivery batch");
        return this.#deliver(stream, batch, ack);
    }

    async #deliver(stream, batch, ack) {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") return { kind: "retry_later" };
        if (!Number.isSafeInteger(ack) || ack < 0) throw new Error("invalid tree delivery sequence");
        if (batch === "[]") return "[]";
        const outcome = await this.ctx.blockConcurrencyWhile(async () => {
            await this.#armFallback();
            try {
                return { replies: tree.deliver(JSON.stringify(stream), batch, BigInt(ack), BigInt(Date.now())) };
            } catch (error) {
                return { error };
            } finally {
                // Earlier messages may have committed even if a later one failed.
                await this.#schedule(tree);
            }
        });
        // Home learns what committed even when a later message failed.
        this.ctx.waitUntil(this.#projectDirectory(tree));
        if ("error" in outcome) throw outcome.error;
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

    /** Where a call-detail request reads its call, or null when the tree is gone. */
    async callTarget(agent, callId) {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("Tree not admitted");
        return JSON.parse(tree.call_target(agent ?? undefined, callId));
    }

    /** One child's transcript frames for a root attachment, or null. */
    async wireAgent(agent, read) {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("Tree not admitted");
        return JSON.parse(tree.wire_agent(agent, read));
    }

    /** The committed tree as the navigator's view, re-read on every call. */
    async topology() {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("Tree not admitted");
        return JSON.parse(tree.topology());
    }

    async rootTurn() {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("Tree not admitted");
        return tree.root_turn() ?? null;
    }

    /** The root's fork source, or null while the session is busy. */
    async forkSource() {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("Tree not admitted");
        return JSON.parse(tree.fork_source());
    }

    /** The root's line object, or null before the root has one. */
    async rootLine() {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("Tree not admitted");
        return tree.root_line() ?? null;
    }

    async closeForDelete() {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") throw new Error("Tree not admitted");
        const closed = Boolean(tree.close_for_delete(BigInt(Date.now())));
        if (closed) await this.#armFallback();
        return closed;
    }

    /**
     * Home deleted this tree's session. Once every line's close settles, the
     * alarm erases each line's storage and then this object's.
     */
    async forget() {
        const { admission } = await this.#ready;
        if (admission.kind !== "admitted") return admission;
        await this.ctx.storage.put(FORGET, true);
        await this.#armFallback();
        return { kind: "forgetting" };
    }

    /**
     * Whether `line` is a bound, open line of this tree. Home asks once per
     * line before it buffers that line's live deltas, which Lines send to
     * Home directly so this object stays idle while they stream.
     * @param {string} line
     */
    async hasLine(line) {
        const { tree, admission } = await this.#ready;
        return admission.kind === "admitted" && typeof line === "string" && tree.has_line(line);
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
                        await this.#failures.settled(stream.dst);
                        continue;
                    }
                } catch {
                    // Transport and refused local publication both keep the exact envelope.
                }
                const failures = await this.#failures.failed(stream.dst);
                tree.retry_at(stream.dst, BigInt(seq), BigInt(Date.now() + redeliveryDelay(1000, failures)));
            }
            // A runner step may take minutes; deliveries do not wait on it.
            // Each step re-arms its own timer before it is sent, so a run
            // this object drops is recovered by replay.
            if (this.#vcs === null) {
                this.#vcs = this.#runVcs(tree).finally(() => { this.#vcs = null; });
                this.ctx.waitUntil(this.#vcs);
            }
        } finally {
            await this.#schedule(tree);
        }
        if (await this.ctx.storage.get(FORGET) && await this.#erase(tree)) return;
        this.ctx.waitUntil(this.#projectDirectory(tree));
    }

    // Runs the tree's due VCS stages on its runner; each stage records its
    // own retry, so a failure here only waits for the next alarm.
    async #runVcs(tree) {
        const { key } = await this.#ready;
        const env = this.env;
        const opener = {
            openRunner: (deployment, machine, route) => openRunnerLeg(env.RUNNER_LINK, deployment, machine, route),
        };
        try {
            await tree.run_vcs(key, opener, env.HOME_ID ?? "", env.RUNNER_EDGE_KEY ?? "", env.RUNNERS ?? "");
        } catch (error) {
            console.error("tree vcs stages:", error);
        }
        // What the run settled may owe deliveries now.
        try {
            await this.#schedule(tree, false);
        } catch (error) {
            console.error("tree vcs schedule:", error);
        }
        this.ctx.waitUntil(this.#projectDirectory(tree));
    }

    // Erases the lines, then this object, once the runner no longer holds
    // the tree's copies and pins and no line control is outstanding; a
    // line still releasing its session retries later.
    async #erase(tree) {
        // A deleted session has no turn left to hold up, so its erase
        // waits for the run in flight, which may still settle a stage.
        await this.#vcs;
        const lines = JSON.parse(tree.lines_after_close(BigInt(Date.now())));
        // An undelivered close keeps its own redelivery alarm, and each
        // removal stage its own step timer.
        if (lines === null) {
            await this.#schedule(tree);
            return false;
        }
        for (const line of lines) {
            let reply;
            try {
                reply = await objectStub(this.env.LINE, line).forget();
            } catch {
                // Retried below.
            }
            if (reply?.kind !== "forgotten") {
                // A line that never reports ended is retried with the
                // shared redelivery backoff, up to five minutes apart.
                const failures = await this.#failures.failed(FORGET);
                await this.#alarm.set(Date.now() + redeliveryDelay(FORGET_RETRY_MS, failures));
                return false;
            }
        }
        this.#ready = Promise.resolve({ admission: FORGOTTEN });
        tree.free();
        await this.ctx.storage.deleteAlarm();
        await this.ctx.storage.deleteAll();
        return true;
    }

    async #projectDirectory(tree) {
        try {
            const update = JSON.parse(tree.directory());
            if (!update) return;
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

    // Alarm writes run one at a time and each reads the tree's next
    // deadline when it runs, so a background VCS run and the alarm handler
    // never leave a stale alarm behind.
    #schedule(tree, busy) {
        const write = this.#scheduled.then(() => this.#writeAlarm(tree, busy ?? this.#vcs !== null));
        this.#scheduled = write.catch(() => {});
        return write;
    }

    // The alarm read is cached by the object; only a changed alarm is written.
    async #writeAlarm(tree, busy) {
        const deadline = tree.next_alarm();
        const earliest = Date.now() + (busy ? VCS_BUSY_MS : 0);
        let at = deadline === undefined ? null : Math.max(earliest, Number(deadline));
        // A deleted tree keeps an alarm until it has erased itself.
        if (at === null && await this.ctx.storage.get(FORGET)) at = Date.now() + FORGET_RETRY_MS;
        if (await this.#alarm.get() === at) return;
        if (at === null) await this.#alarm.clear();
        else await this.#alarm.set(at);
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
export const lineHooks = { cut: Symbol("line cut"), ready: Symbol("line ready"), held: Symbol("line held") };

// A Line holds one agent line's session store and drives its turns. The tree
// reaches it only through `deliver`; every reply is a stored receipt.
//
// An open session keeps facade timers (its lease heartbeat) and a runner
// owner keeps its channel, and either holds the object in memory, billed.
// Once background work ends, an activation holding only such timers is
// released: committed state is durable and unsettled work is on the durable
// alarm, so the object can hibernate. The next call or alarm admits a new
// activation, as after an eviction.
export class Line extends DurableObject {
    #active;
    #object;
    #id;
    #calls = 0;
    #forgotten = false;

    constructor(ctx, env) {
        super(ctx, env);
        this.#active = this.#admit();
    }

    #admit() {
        const { ctx, env } = this;
        return ctx.blockConcurrencyWhile(async () => {
            this.#id ??= lineKey(ctx);
            initSync({ module: wasm });
            useGateway(env.GATEWAY);
            // Runner pairings and the hosted endpoint key come from deployment
            // configuration and secrets, never from RPC or wire input.
            const runners = new RunnerOptions(env.HOME_ID ?? "", env.RUNNER_EDGE_KEY ?? "", env.RUNNERS ?? "");
            // MCP servers and Code Mode per template, with the service bindings
            // and bearer secrets the deployment names (`LINE_TOOLS`).
            installMcpBindings(env);
            const tools = new LineTools(env.LINE_TOOLS ?? "", env);
            const reply = LineObject.admit(sqlHost(ctx.storage), this.#platform(), this.#id,
                env.GATEWAY_KEY ?? "", runners, tools);
            try {
                if (reply.revision !== undefined) {
                    return { admission: { kind: "retry_later", revision: reply.revision,
                        supportedRevision: reply.supported_revision } };
                }
                const object = reply.take();
                this.#object = object;
                object.wake();
                return { object, admission: { kind: "admitted", revision: object.revision,
                    generation: object.generation } };
            } finally {
                reply.free();
            }
        });
    }

    // Runs one call over the current activation, admitting one after a
    // release. No activation is released while a call is in flight.
    async #call(work) {
        // An erased line admits nothing again in this activation.
        if (this.#forgotten) return work({ admission: FORGOTTEN });
        this.#calls++;
        try {
            return await work(await (this.#active ??= this.#admit()));
        } finally {
            this.#calls--;
            queueMicrotask(() => this.#release());
        }
    }

    #release() {
        const object = this.#object;
        if (this.#calls !== 0 || !object?.idle()) return;
        this.#object = undefined;
        this.#active = undefined;
        object.free();
    }

    #platform() {
        const { ctx, env } = this;
        return {
            deliver: async (dst, batch, ack) => {
                const reply = await treeStub(env, dst).deliverFacts({ src: this.#id, dst }, batch, ack);
                if (reply?.kind === "retry_later") return JSON.stringify([{ kind: "retry_later" }]);
                if (typeof reply !== "string") throw new Error("tree did not accept line facts");
                return reply;
            },
            settingsAt: async revision => JSON.stringify(
                await objectStub(env.HOME, "home").settingsAt(revision) ?? null),
            commandImages: async commandId => {
                if (!env.HOME) return "[]";
                const reply = await objectStub(env.HOME, "home").commandImages(commandId);
                if (typeof reply !== "string") throw new Error("invalid commandImages reply");
                return reply;
            },
            deleteCommandImages: commandId => {
                if (!env.HOME || !commandId) return;
                this.ctx.waitUntil(
                    objectStub(env.HOME, "home").deleteCommandImages(commandId).catch(() => {}),
                );
            },
            recordUsage: event => {
                if (!env.HOME) return;
                try {
                    const parsed = JSON.parse(event);
                    this.ctx.waitUntil(
                        objectStub(env.HOME, "home").recordUsage(parsed).catch(() => {}),
                    );
                } catch { /* ignore */ }
            },
            indexHistory: batch => {
                if (!env.HOME) return;
                try {
                    this.ctx.waitUntil(
                        objectStub(env.HOME, "home").indexHistory(JSON.parse(batch)).catch(() => {}),
                    );
                } catch { /* best-effort: the turns stay unsearchable */ }
            },
            historyTool: async call => {
                if (!env.HOME) throw new Error("session history is not configured");
                const reply = await objectStub(env.HOME, "home").historyTool(JSON.parse(call));
                if (typeof reply !== "string") throw new Error("invalid history reply");
                return reply;
            },
            exportHistory: async (line, head) => {
                const reply = await objectStub(env.LINE, "line:" + line).exportHistory(head);
                if (typeof reply !== "string") throw new Error("source line did not export");
                return reply;
            },
            // Live text goes straight to Home, which checks once per line
            // that `tree` owns it; the Tree is not woken per batch.
            live: (tree, projection) => {
                const { proto, stream, revision, body } = JSON.parse(projection);
                if (!tree.startsWith("tree:") || stream?.src !== this.#id || stream.dst !== tree) return;
                objectStub(env.HOME, "home").projectDeltas({
                    proto, stream: { src: this.#id, dst: "home" }, revision, body: { tree, deltas: body },
                }).catch(() => {});
            },
            alarm: at => (at === undefined || at === null ? ctx.storage.deleteAlarm()
                : ctx.storage.setAlarm(at)),
            report: message => console.error(message),
            openRunner: (deployment, machine, route) => openRunnerLeg(env.RUNNER_LINK, deployment, machine, route),
            cut: name => this[lineHooks.cut](name),
            // Rust still holds the actor while it reports; release after.
            quiet: () => queueMicrotask(() => this.#release()),
        };
    }

    /** @returns {Promise<Admission>} */
    admission() {
        return this.#call(({ admission }) => admission);
    }

    /**
     * @param {Stream} stream
     * @param {Envelope[]} batch
     * @param {number} ack The sender's committed acknowledgement watermark.
     * @returns {Promise<object[] | RetryLater>} One delivery per envelope.
     */
    deliver(stream, batch, ack = 0) {
        return this.#call(({ object, admission }) => {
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
            // A command effect may have queued a follow-up, which no feed
            // fact announces; Home re-reads attached sockets' queue views.
            if (this.env.HOME && stream.src.startsWith("tree:")
                && batch.some(envelope => envelope.body?.op === undefined)) {
                this.ctx.waitUntil(objectStub(this.env.HOME, "home")
                    .notifyDirectory(stream.src.slice("tree:".length)).catch(() => {}));
            }
            return deliveries;
        });
    }

    /** @param {Stream} stream @param {number} ack */
    prune(stream, ack) {
        return this.#call(({ object, admission }) => {
            if (!object) return admission;
            if (stream?.dst !== this.#id || !Number.isSafeInteger(ack) || ack < 0) {
                throw new Error("misrouted line stream");
            }
            object.prune(stream.src, ack);
            return { kind: "pruned" };
        });
    }

    async alarm() {
        await this.#call(({ object }) => object?.alarm());
    }

    /**
     * Its tree's session was deleted: once the line ended, clears its alarm
     * and erases its storage. A closing line answers `busy`.
     */
    forget() {
        return this.#call(async ({ object, admission }) => {
            if (!object) return admission;
            if (!object.ended()) return { kind: "busy" };
            this.#forgotten = true;
            this.#object = undefined;
            this.#active = undefined;
            object.free();
            await this.ctx.storage.deleteAlarm();
            await this.ctx.storage.deleteAll();
            return { kind: "forgotten" };
        });
    }

    /**
     * Portable history at one exact quiescent head, for a seeded fork or
     * rebind recorded by the tree. The destination admits it only against
     * its recorded seed.
     * @param {string} head
     */
    exportHistory(head) {
        return this.#call(({ object, admission }) => object ? object.export_history(head) : admission);
    }

    /** One call from this line's canonical history; null when not admitted. */
    callDetail(callId) {
        return this.#call(async ({ object }) => object ? JSON.parse(await object.call_detail(callId)) : null);
    }

    /** Delivers this line's committed facts to its tree now; `idle` when no turn runs. */
    deliverNow() {
        return this.#call(async ({ object, admission }) =>
            object ? { kind: "delivered", idle: await object.deliver_now() } : admission);
    }

    /** The queued follow-ups behind the active turn, in delivery order. */
    queue() {
        return this.#call(({ object, admission }) => object ? JSON.parse(object.queue()) : admission);
    }

    /** One operator queue change, applied only at the revision it names. */
    editQueue(edit) {
        return this.#call(({ object, admission }) =>
            object ? { kind: "edited", applied: object.edit_queue(JSON.stringify(edit)) } : admission);
    }

    /** Records one manual compaction under `operation` and drives it. */
    compact(operation) {
        return this.#call(({ object, admission }) =>
            object ? { kind: JSON.parse(object.compact(operation)) } : admission);
    }

    /**
     * Stops the user's processes on this line's runner: `id` names one
     * (`<line>:p<n>`), or null every job of the line; `interrupt` also
     * cancels the running turn. Answers `{kind: "accepted" | "refused"}`.
     */
    stopProcesses({ id = null, interrupt = false } = {}) {
        return this.#call(async ({ object, admission }) => {
            if (!object) return admission;
            return JSON.parse(await object.stop_processes(id ?? undefined, interrupt === true));
        });
    }

    /** Recorded manual compactions and the facade's outcome for each. */
    compactions() {
        return this.#call(({ object, admission }) => object ? JSON.parse(object.compactions()) : admission);
    }

    /** A reset point; production never resets. @param {string} _name */
    [lineHooks.cut](_name) {
        return false;
    }

    /** Runs `work` over the current activation, admitting one if it was released. */
    [lineHooks.ready](work) {
        return this.#call(work);
    }

    /** The held activation's object, without admitting one. */
    [lineHooks.held]() {
        return this.#object;
    }
}

export default {
    fetch(request, env) {
        return serveIngress(request, env);
    },
};
