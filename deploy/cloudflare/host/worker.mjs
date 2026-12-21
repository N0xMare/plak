import { DurableObject } from "cloudflare:workers";
import { LineObject, LineTools, RunnerOptions, TreeBinding, initSync } from "./plakd_cloudflare.js";
import wasm from "./plakd_cloudflare_bg.wasm";
import {
    RedeliveryFailures, alarmHost, alarmWriter, installMcpBindings, objectStub, openRunnerLeg, redeliveryDelay, sqlHost,
} from "./adapters.mjs";
import { installGatewayBinding } from "./gateway.mjs";
import { serveIngress } from "./src/ingress.mjs";
export { Home } from "./src/home.mjs";

/** @typedef {{kind: "admitted", revision: bigint, generation: bigint}} Admitted */
/** @typedef {{kind: "retry_later", revision: bigint, supportedRevision: bigint}} RetryLater */
/** @typedef {{kind: "refused", revision?: bigint, reason: string}} Refused */
/** @typedef {Admitted | RetryLater | Refused} Admission */
/** @typedef {{src: string, dst: string}} Stream */
/** @typedef {{proto: number, stream: Stream, seq: number, msg_id: string, expect: unknown, body: unknown}} Envelope */

// The KV marker of a deleted session's Tree, set once Home commits the
// deletion; the Tree's alarm then erases its lines and itself.
const FORGET = "plak:forget";
const FORGET_RETRY_MS = 2_000;
const FORGOTTEN = Object.freeze({ kind: "forgotten" });
// The KV record of a directory revision Home has not acknowledged and when
// the alarm publishes it again.
const OWED = "plak:publication_owed";
// The redelivery-failure key of the Tree's publications to Home.
const PUBLICATION = "home";
// While a VCS run is in flight, a step it has not yet re-armed stays due;
// the alarm waits this long instead of firing at once to find it running.
const VCS_BUSY_MS = 1_000;
// How long the Tree trusts its last read of Home's proven runner pairings.
const PAIRED_MS = 10_000;

function admissionReply(result) {
    try {
        const { revision, generation, supported_revision: supportedRevision, refusal } = result;
        // Storage this build never reads: only deleting the session ends it.
        if (refusal !== undefined) return { kind: "refused", revision, reason: refusal };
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
    // The owed publication `{ revision, at }`, null when none, undefined
    // until read; changes run one at a time.
    #owed;
    #owing = Promise.resolve();
    // When Home's runner pairings were last read, and the read in flight.
    #pairedAt = -Infinity;
    #pairing = null;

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
        // A refused store writes nothing and fences every delivery, so its
        // senders settle instead of retrying.
        if (admission.kind === "refused") return tree.refused_deliveries(batch);
        if (admission.kind !== "admitted") return { kind: "retry_later" };
        if (!Number.isSafeInteger(ack) || ack < 0) throw new Error("invalid tree delivery sequence");
        if (batch === "[]") return "[]";
        await this.#pairMachines(tree);
        const outcome = await this.ctx.blockConcurrencyWhile(async () => {
            await this.#armFallback();
            let outcome;
            try {
                outcome = { replies: tree.deliver(JSON.stringify(stream), batch, BigInt(ack), BigInt(Date.now())) };
            } catch (error) {
                outcome = { error };
            }
            // Home learns what committed, even when a later message failed.
            // Calling it here, where no other request can enter, makes the
            // call one hop deeper than this delivery and no more.
            const update = JSON.parse(tree.directory());
            if (update) {
                await this.#owe(tree, update.projection.revision, Date.now() + 1000);
                this.ctx.waitUntil(this.#projectDirectory(tree, update));
            }
            // Earlier messages may have committed even if a later one failed.
            await this.#schedule(tree);
            return outcome;
        });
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

    /** The admitted tree activation; throws while the tree is not admitted. */
    async #admitted() {
        const { tree, admission } = await this.#ready;
        if (admission.kind !== "admitted") throw new Error(admission.reason ?? "Tree not admitted");
        return tree;
    }

    async wireAttach(node, read) {
        const tree = await this.#admitted();
        return JSON.parse(tree.wire_attach(node, read));
    }

    /** Where a call-detail request reads its call, or null when the tree is gone. */
    async callTarget(agent, callId) {
        const tree = await this.#admitted();
        return JSON.parse(tree.call_target(agent ?? undefined, callId));
    }

    /** One committed snapshot, including nodes that have no Line yet. */
    async processTargets(node) {
        await this.#admitted();
        return this.ctx.storage.sql.exec(`SELECT n.agent_id, n.parent_agent_id, n.runner_id, h.line_id
            FROM agent_nodes n LEFT JOIN node_session_heads h USING(tree_id, agent_id)
            WHERE n.tree_id = (SELECT tree_id FROM coordinator_tree WHERE singleton = 1)
            AND (?1 IS NULL OR n.agent_id = ?1) ORDER BY n.depth, n.agent_id LIMIT 258`, node ?? null).toArray();
    }

    /** One child's transcript frames for a root attachment, or null. */
    async wireAgent(agent, read) {
        const tree = await this.#admitted();
        return JSON.parse(tree.wire_agent(agent, read));
    }

    /** The committed tree as the navigator's view, re-read on every call. */
    async topology() {
        const tree = await this.#admitted();
        await this.#pairMachines(tree);
        return JSON.parse(tree.topology());
    }

    async rootTurn() {
        const tree = await this.#admitted();
        return tree.root_turn() ?? null;
    }

    /** The root's fork source, or null while the session is busy. */
    async forkSource() {
        const tree = await this.#admitted();
        return JSON.parse(tree.fork_source());
    }

    /** The root's line object, or null before the root has one. */
    async rootLine() {
        const tree = await this.#admitted();
        return tree.root_line() ?? null;
    }

    async closeForDelete() {
        // A refused store does not read its lines or their turns, so its
        // delete does not wait for an active turn.
        if ((await this.#ready).admission.kind === "refused") return true;
        const tree = await this.#admitted();
        let closed = tree.close_for_delete(BigInt(Date.now()), []);
        if (!closed) {
            const line = tree.root_line();
            const closable = line && await objectStub(this.env.LINE, line).closableForDelete();
            if (Array.isArray(closable) && closable.length > 0) {
                closed = tree.close_for_delete(BigInt(Date.now()), closable);
            }
        }
        if (closed) await this.#armFallback();
        return closed;
    }

    /**
     * Home deleted this tree's session. Once every line's close settles, the
     * alarm erases each line's storage and then this object's.
     */
    async forget() {
        const { tree, admission } = await this.#ready;
        if (admission.kind === "refused") return this.#eraseRefused(tree);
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

    // An alarm starts a new chain of calls, and Cloudflare counts a call's
    // depth from the newest request this object received. So the alarm
    // makes its calls into Home and the lines before its first wait for a
    // reply, while no request can have reached it since: each is then one
    // hop deep however deep the calls that reached this object before. A
    // stream's later deliveries wait for its earlier ones.
    async alarm() {
        const { tree, admission } = await this.#ready;
        // A refused tree whose session was deleted before the deploy holds the
        // forget marker; a second delete finds no session, so no `forget`
        // comes again and the alarm finishes the erase.
        if (admission.kind === "refused" && await this.ctx.storage.get(FORGET)) {
            await this.#eraseRefused(tree);
            return;
        }
        // Any other unadmitted tree, refused or newer, does nothing and
        // re-arms nothing.
        if (admission.kind !== "admitted") return;
        await this.#armFallback();
        let published;
        try {
            const pending = JSON.parse(tree.alarm(BigInt(Date.now())));
            published = this.#projectDirectory(tree, JSON.parse(tree.directory()));
            const streams = Map.groupBy(pending, ({ envelope }) => envelope.stream.dst);
            await Promise.all([...streams.values()].map(async deliveries => {
                for (const delivery of deliveries) await this.#deliverToLine(tree, delivery);
            }));
            // A runner step may take minutes; deliveries do not wait on it.
            // Each step re-arms its own timer before it is sent, so a run
            // this object drops is recovered by replay.
            if (this.#vcs === null) {
                this.#vcs = this.#runVcs(tree).finally(() => { this.#vcs = null; });
                this.ctx.waitUntil(this.#vcs);
            }
        } finally {
            await published;
            await this.#publishLater(tree);
            await this.#schedule(tree);
        }
        if (await this.ctx.storage.get(FORGET) && await this.#erase(tree)) return;
        this.ctx.waitUntil(this.#pairMachines(tree));
    }

    /**
     * Re-reads the runners Home holds proven pins for once the last read is
     * stale, so a spawn can name only those. A failed read pairs none.
     */
    async #pairMachines(tree) {
        if (Date.now() - this.#pairedAt < PAIRED_MS) return;
        this.#pairing ??= (async () => {
            let paired = "null";
            try {
                if (this.env.HOME) paired = await objectStub(this.env.HOME, "home").pairedRunners();
            } catch {
                // An unreachable Home pairs nothing until the next read.
            }
            tree.pair_machines(typeof paired === "string" ? paired : "null");
            this.#pairedAt = Date.now();
        })().finally(() => { this.#pairing = null; });
        await this.#pairing;
    }

    async #deliverToLine(tree, { envelope, ack }) {
        const { stream, seq } = envelope;
        try {
            const replies = await objectStub(this.env.LINE, stream.dst).deliver(stream, [envelope], ack);
            const delivery = Array.isArray(replies) ? replies[0] : undefined;
            if (delivery?.kind === "receipt" && tree.acknowledge(JSON.stringify(delivery.body), BigInt(Date.now()))) {
                await this.#failures.settled(stream.dst);
                return;
            }
        } catch {
            // Transport and refused local publication both keep the exact envelope.
        }
        const failures = await this.#failures.failed(stream.dst);
        tree.retry_at(stream.dst, BigInt(seq), BigInt(Date.now() + redeliveryDelay(1000, failures)));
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
            await this.#publishLater(tree);
            await this.#schedule(tree, false);
        } catch (error) {
            console.error("tree vcs schedule:", error);
        }
    }

    // Erases a refused store. It does not read its lines, so it erases only
    // itself: their storage and any runner copies and pins stay.
    async #eraseRefused(tree) {
        this.#ready = Promise.resolve({ admission: FORGOTTEN });
        tree.free();
        await this.ctx.storage.deleteAlarm();
        await this.ctx.storage.deleteAll();
        return FORGOTTEN;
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

    // Publishes the latest directory snapshot to Home and returns its
    // revision. A publication Home did not acknowledge is owed: the alarm
    // publishes the snapshot again, with backoff, until Home does.
    async #projectDirectory(tree, update) {
        if (!update) return null;
        const { revision } = update.projection;
        let failure;
        try {
            const reply = await objectStub(this.env.HOME, "home").projectDirectory(update.projection, update.closed_lines);
            if (reply?.kind !== "applied" && reply?.kind !== "unchanged") failure = "home did not acknowledge";
        } catch (error) {
            failure = String(error?.message ?? error);
        }
        try {
            if (failure === undefined) {
                if (await this.#paid(revision)) await this.#schedule(tree);
            } else {
                console.error(`tree publication failed: ${update.projection.stream.src} revision ${revision}: ${failure}`);
                const failures = await this.#failures.failed(PUBLICATION);
                await this.#owe(tree, revision, Date.now() + redeliveryDelay(1000, failures), true);
            }
        } catch (error) {
            console.error("tree publication: record:", String(error?.message ?? error));
        }
        return revision;
    }

    // What changed since Home last acknowledged a snapshot is published by
    // the next alarm, which starts a new chain, rather than by this call.
    async #publishLater(tree) {
        const revision = JSON.parse(tree.directory())?.projection.revision;
        if (revision !== undefined && revision > this.#acknowledged) await this.#owe(tree, revision, Date.now());
    }

    // The highest revision Home acknowledged in this activation.
    #acknowledged = -1;

    #loadOwed() {
        return this.#owed !== undefined ? this.#owed
            : this.ctx.storage.get(OWED).then(owed => (this.#owed ??= owed ?? null));
    }

    // Records that `revision` is owed at `at`. A failed publication sets
    // its backoff; a newer revision is owed no later than `at`.
    #owe(tree, revision, at, failed = false) {
        const change = this.#owing.then(async () => {
            const { admission } = await this.#ready;
            if (admission.kind !== "admitted" || revision <= this.#acknowledged) return;
            const owed = await this.#loadOwed();
            if (!failed && owed && owed.revision >= revision) return;
            const next = { revision: Math.max(revision, owed?.revision ?? revision),
                at: failed ? at : Math.min(at, owed?.at ?? at) };
            if (owed?.revision === next.revision && owed.at === next.at) return;
            await this.ctx.storage.put(OWED, next);
            this.#owed = next;
            await this.#schedule(tree);
        });
        this.#owing = change.catch(() => {});
        return change;
    }

    // Home acknowledged `revision`; a publication owed at or below it is paid.
    #paid(revision) {
        this.#acknowledged = Math.max(this.#acknowledged, revision);
        const change = this.#owing.then(async () => {
            const owed = await this.#loadOwed();
            if (!owed || owed.revision > revision) return;
            await this.ctx.storage.delete(OWED);
            this.#owed = null;
            await this.#failures.settled(PUBLICATION);
            return true;
        });
        this.#owing = change.catch(() => {});
        return change;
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
        const owed = await this.#loadOwed();
        if (owed) at = Math.min(at ?? Infinity, owed.at);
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

/** The catalog Home shares under `key` through its `method`, or null on a miss or any failure. */
async function sharedCatalog(env, method, key) {
    if (!env.HOME) return null;
    try {
        const reply = await objectStub(env.HOME, "home")[method](key);
        return typeof reply === "string" ? reply : null;
    } catch {
        return null;
    }
}

/** Offers Home a catalog through its `method` in the background; a refusal or failure is dropped. */
function shareCatalog(ctx, env, method, key, snapshot) {
    if (!env.HOME) return;
    ctx.waitUntil(objectStub(env.HOME, "home")[method](key, snapshot).catch(() => {}));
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
export const lineHooks = { cut: Symbol("line cut"), ready: Symbol("line ready"), held: Symbol("line held"),
    warm: Symbol("line warm") };

// How long a settled root line keeps its open session in memory for the next
// turn: `LINE_WARM_MS`, 10 minutes when unset, at most 14 so the one timer
// holding it stays under the platform's 15 minutes per pending operation.
// `0`, or a value that is not a whole number of milliseconds, releases at once.
const LINE_WARM_MS = 600_000;
const LINE_WARM_CEILING_MS = 840_000;

function lineWarmMs(value) {
    if (value === undefined) return LINE_WARM_MS;
    const ms = Number(value);
    return Number.isSafeInteger(ms) && ms > 0 ? Math.min(ms, LINE_WARM_CEILING_MS) : 0;
}

// A Line holds one agent line's session store and drives its turns. The tree
// reaches it only through `deliver`; every reply is a stored receipt.
//
// Once background work ends and no runner owner holds a channel, the
// activation is released: committed state is durable and unsettled work is
// on the durable alarm, so the object can hibernate. The next call or alarm
// admits a new activation, as after an eviction. A settled root line holding
// its session is released only once it stays idle for its warm window, so a
// follow-up turn skips configuring and opening it; its runner channel is
// released apart from that, as on any line.
export class Line extends DurableObject {
    #alarm;
    #active;
    #object;
    #id;
    #calls = 0;
    #forgotten = false;
    // The warm window's release timer.
    #warm;
    // The owning tree, once a delivery names it.
    #tree;
    // The queue view last sent to Home, and the mark of the latest send.
    #queueSent;
    #queueMark = { generation: "0", seq: 0 };

    constructor(ctx, env) {
        super(ctx, env);
        this.#alarm = alarmWriter(ctx.storage);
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
                if (reply.refusal !== undefined) return { admission: { kind: "refused", reason: reply.refusal } };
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
    // release. No activation is released while a call is in flight. A
    // refused store refuses every call but those that answer it: a
    // delivery is fenced, `forget` erases it and an alarm does nothing.
    async #call(work, answersRefusal = false) {
        // An erased line admits nothing again in this activation.
        if (this.#forgotten) return work({ admission: FORGOTTEN });
        this.#calls++;
        try {
            const active = await (this.#active ??= this.#admit());
            const { admission } = active;
            if (admission.kind === "refused" && !answersRefusal) throw new Error(admission.reason);
            return await work(active);
        } finally {
            this.#calls--;
            queueMicrotask(() => this.#release());
        }
    }

    /**
     * Sends Home this line's queue when it changed since the last send, so
     * Home never calls back into a line for it while the line's own work
     * reaches Home. A failed send is retried at the next change check.
     */
    #queueChanged(object) {
        if (!this.env.HOME || !this.#tree || !object) return;
        let queue;
        try {
            queue = JSON.parse(object.queue());
        } catch {
            return;
        }
        const sent = JSON.stringify(queue);
        if (sent === this.#queueSent) return;
        this.#queueSent = sent;
        const mark = this.#nextQueueMark(object);
        this.ctx.waitUntil(objectStub(this.env.HOME, "home").projectQueue({
            tree: this.#tree, line: this.#id, mark, queue,
        }).then(reply => reply?.kind !== "retry_later", () => false).then(answered => {
            if (!answered && this.#queueSent === sent) this.#queueSent = undefined;
        }));
    }

    // Orders this line's queue views across sends and activations.
    #nextQueueMark(object) {
        const generation = String(object.generation);
        if (generation !== this.#queueMark.generation) this.#queueMark = { generation, seq: 0 };
        this.#queueMark = { generation, seq: this.#queueMark.seq + 1 };
        return this.#queueMark;
    }

    // Releases an idle activation, or restarts its warm window.
    #release() {
        clearTimeout(this.#warm);
        this.#warm = undefined;
        const object = this.#object;
        if (this.#calls !== 0 || !object?.idle()) return;
        const ms = this[lineHooks.warm]();
        if (ms > 0 && object.warm()) {
            this.#warm = setTimeout(() => {
                this.#warm = undefined;
                if (this.#calls === 0 && object.idle()) this.#free();
            }, ms);
            return;
        }
        this.#free();
    }

    #free() {
        clearTimeout(this.#warm);
        this.#warm = undefined;
        const object = this.#object;
        this.#object = undefined;
        this.#active = undefined;
        object?.free();
    }

    #platform() {
        const { ctx, env } = this;
        return {
            deliver: async (dst, batch, ack) => {
                const reply = await treeStub(env, dst).deliverFacts({ src: this.#id, dst }, batch, ack);
                if (reply?.kind === "retry_later") return JSON.stringify([{ kind: "retry_later" }]);
                if (typeof reply !== "string") throw new Error("tree did not accept line facts");
                // A turn that started or ended may have taken or paused a
                // queued follow-up.
                this.#tree ??= dst;
                this.#queueChanged(this.#object);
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
            deleteCommandImages: async commandId => objectStub(env.HOME, "home").deleteCommandImages(commandId),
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
            // Home's shared Codex and SuperGrok catalogs: a miss or a
            // failure only means the line reads its catalog live.
            codexCatalog: key => sharedCatalog(env, "codexCatalog", key),
            shareCodexCatalog: (key, snapshot) => shareCatalog(this.ctx, env, "shareCodexCatalog", key, snapshot),
            // Home's MCP listings: a miss or a failure only means the line
            // lists the server live.
            mcpListing: key => sharedCatalog(env, "mcpListing", key),
            recordMcpListing: (key, report) => shareCatalog(this.ctx, env, "recordMcpListing", key, report),
            grokCatalog: key => sharedCatalog(env, "grokCatalog", key),
            shareGrokCatalog: (key, snapshot) => shareCatalog(this.ctx, env, "shareGrokCatalog", key, snapshot),
            historyTool: async call => {
                if (!env.HOME) throw new Error("session history is not configured");
                const reply = await objectStub(env.HOME, "home").historyTool(JSON.parse(call));
                if (typeof reply !== "string") throw new Error("invalid history reply");
                return reply;
            },
            // A restored session's seed is staged in Home; any other is the
            // source line's export.
            exportHistory: async (line, head, digest) => {
                // A Home that fails leaves the seed transient, never refused.
                const staged = env.HOME ? await objectStub(env.HOME, "home").stagedExport(line, head, digest) : null;
                if (typeof staged === "string") return staged;
                if (staged !== null) throw new Error("Home did not resolve the staged history");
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
            alarm: at => ctx.waitUntil(this.#alarm.write(at).catch(() => ctx.abort("Line alarm write failed"))),
            report: message => console.error(message),
            openRunner: (deployment, machine, route) => openRunnerLeg(env.RUNNER_LINK, deployment, machine, route),
            cut: name => this[lineHooks.cut](name),
            // Rust still holds the actor while it reports; release after.
            quiet: () => queueMicrotask(() => this.#release()),
        };
    }

    /** @returns {Promise<Admission>} A refused line answers its refusal. */
    admission() {
        return this.#call(({ admission }) => admission, true);
    }

    /**
     * @param {Stream} stream
     * @param {Envelope[]} batch
     * @param {number} ack The sender's committed acknowledgement watermark.
     * @returns {Promise<object[] | RetryLater>} One delivery per envelope.
     */
    deliver(stream, batch, ack = 0) {
        return this.#call(({ object, admission }) => {
            if (!object && admission.kind !== "refused") return admission;
            if (stream?.dst !== this.#id || !Number.isSafeInteger(ack) || ack < 0) {
                throw new Error("misrouted line stream");
            }
            if (!object) {
                return batch.map(envelope => JSON.parse(LineObject.refused_delivery(JSON.stringify(envelope))));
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
            // fact announces.
            if (stream.src.startsWith("tree:")) {
                this.#tree ??= stream.src;
                if (batch.some(envelope => envelope.body?.op === undefined)) this.#queueChanged(object);
            }
            return deliveries;
        }, true);
    }

    async alarm() {
        // A refused line does nothing and re-arms nothing.
        this.#alarm.fired();
        await this.#call(({ object }) => object?.alarm(), true);
    }

    /**
     * Its tree's session was deleted: once the line ended, clears its alarm
     * and erases its storage. A closing line answers `busy`. A refused
     * store, which never admits, is erased as it is.
     */
    forget() {
        return this.#call(async ({ object, admission }) => {
            if (!object && admission.kind !== "refused") return admission;
            if (object && !object.ended()) return { kind: "busy" };
            this.#forgotten = true;
            this.#free();
            await this.ctx.storage.deleteAlarm();
            await this.ctx.storage.deleteAll();
            return { kind: "forgotten" };
        }, true);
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

    /**
     * The queued follow-ups behind the active turn, in delivery order, with
     * the mark of this view: Home ignores an earlier view sent after it.
     */
    queue() {
        return this.#call(({ object, admission }) => object
            ? { ...JSON.parse(object.queue()), mark: this.#nextQueueMark(object) } : admission);
    }

    /**
     * Unsettled root commands this line can close on session deletion without
     * dropping running or starting work: paused follow-ups and unstarted
     * prompts deferred on an outage or busy runner.
     */
    closableForDelete() {
        return this.#call(({ object, admission }) => object
            ? JSON.parse(object.closable_for_delete()) : admission, true);
    }

    /** One operator queue change, applied only at the revision it names. */
    editQueue(edit) {
        return this.#call(({ object, admission }) => {
            if (!object) return admission;
            const applied = object.edit_queue(JSON.stringify(edit));
            this.#queueChanged(object);
            return { kind: "edited", applied };
        });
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

    /** The warm window in milliseconds; the harness shortens it per object. */
    [lineHooks.warm]() {
        return lineWarmMs(this.env.LINE_WARM_MS);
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
