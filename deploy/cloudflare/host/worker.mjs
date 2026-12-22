import { DurableObject } from "cloudflare:workers";
import {
    LineObject, LineQueueTracker, LineTools, RunnerOptions, TreeBinding, initSync, line_warm_ms,
} from "./plakd_cloudflare.js";
import wasm from "./plakd_cloudflare_bg.wasm";
import { alarmHost, alarmWriter, installMcpBindings, objectStub, openRunnerLeg, sqlHost } from "./adapters.mjs";
import { installGatewayBinding } from "./gateway.mjs";
import { serveIngress } from "./src/ingress.mjs";
export { Home } from "./src/home.mjs";

const FORGOTTEN = Object.freeze({ kind: "forgotten" });

function admissionReply(result) {
    try {
        const { kind, revision, generation, supported_revision: supportedRevision, refusal } = result;
        if (kind === "forgotten") return FORGOTTEN;
        if (kind === "refused") return { kind, revision, reason: refusal };
        if (kind === "retry_later") return { kind, revision, supportedRevision };
        return { kind, revision, generation };
    } finally {
        result.free();
    }
}

function forgetReply(result) {
    try {
        const { kind, revision, supported_revision: supportedRevision } = result;
        if (kind === "retry_later") return { kind, revision, supportedRevision };
        return { kind };
    } finally {
        result.free();
    }
}

export class Tree extends DurableObject {
    #ready;
    #alarm;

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
            const tree = new TreeBinding(
                sqlHost(ctx.storage), this.#platform(), id,
                env.HOME_ID ?? "", env.RUNNER_EDGE_KEY ?? "", env.RUNNERS ?? "",
            );
            await tree.init();
            return tree;
        });
    }

    #platform() {
        const { ctx, env } = this;
        return {
            pairedRunners: async () => {
                if (!env.HOME) return null;
                try {
                    const paired = await objectStub(env.HOME, "home").pairedRunners();
                    return typeof paired === "string" ? paired : null;
                } catch {
                    return null;
                }
            },
            deliverToLine: async (line, stream, batch, ack) => {
                const replies = await objectStub(env.LINE, line).deliver(JSON.parse(stream), JSON.parse(batch), ack);
                return Array.isArray(replies) && replies.length > 0 ? JSON.stringify(replies[0]) : null;
            },
            projectDirectory: async (projection, closedLines) => {
                const reply = await objectStub(env.HOME, "home").projectDirectory(
                    JSON.parse(projection), JSON.parse(closedLines),
                );
                return reply?.kind === "applied" || reply?.kind === "unchanged";
            },
            closableForDelete: async line => {
                const closable = await objectStub(env.LINE, line).closableForDelete();
                return Array.isArray(closable) ? JSON.stringify(closable) : null;
            },
            forgetLine: async line => (await objectStub(env.LINE, line).forget())?.kind === "forgotten",
            getAlarm: () => this.#alarm.get(),
            setAlarm: at => at == null ? this.#alarm.clear() : this.#alarm.set(at),
            eraseStorage: async () => {
                await ctx.storage.deleteAll();
                await ctx.storage.deleteAlarm();
            },
            openRunner: (deployment, machine, route) => openRunnerLeg(env.RUNNER_LINK, deployment, machine, route),
            waitUntil: promise => ctx.waitUntil(promise),
            report: message => console.error(message),
        };
    }

    async admission() { return admissionReply((await this.#ready).admission()); }

    async deliver(stream, batch, ack = 0) {
        if (batch.some(frame => !Number.isSafeInteger(frame.seq))) throw new Error("invalid tree delivery sequence");
        const replies = await this.#deliver(stream, JSON.stringify(batch), ack);
        return typeof replies === "string" ? JSON.parse(replies) : replies;
    }

    async deliverFacts(stream, batch, ack) {
        if (typeof batch !== "string") throw new Error("invalid tree delivery batch");
        return this.#deliver(stream, batch, ack);
    }

    async #deliver(stream, batch, ack) {
        const tree = await this.#ready;
        const admission = admissionReply(tree.admission());
        if (admission.kind === "refused") return tree.refused_deliveries(batch);
        if (admission.kind !== "admitted") return { kind: "retry_later" };
        if (!Number.isSafeInteger(ack) || ack < 0) throw new Error("invalid tree delivery sequence");
        if (batch === "[]") return "[]";
        await tree.prepare_deliver();
        // Catch errors inside blockConcurrencyWhile so a delivery error never
        // breaks the Durable Object input gate (dropping background publication).
        const outcome = await this.ctx.blockConcurrencyWhile(async () => {
            try {
                return { replies: await tree.deliver(JSON.stringify(stream), batch, BigInt(ack)) };
            } catch (error) {
                return { error };
            }
        });
        if ("error" in outcome) throw outcome.error;
        return outcome.replies ?? { kind: "retry_later" };
    }

    async attach(attachment) {
        const tree = await this.#ready;
        if (admissionReply(tree.admission()).kind !== "admitted") return { kind: "retry_later" };
        const cursor = attachment.cursor === null ? undefined : BigInt(attachment.cursor);
        if (cursor !== undefined && (cursor < 0n || cursor > 0xffffffffffffffffn)) {
            throw new Error("invalid tree frame cursor");
        }
        const frame = tree.attach(attachment.node, cursor);
        return frame === undefined ? { kind: "retry_later" } : JSON.parse(frame);
    }

    async directory() { return JSON.parse((await this.#ready).directory()); }
    async wireAttach(node, read) { return JSON.parse((await this.#ready).wire_attach(node, read)); }
    async callTarget(agent, callId) { return JSON.parse((await this.#ready).call_target(agent ?? undefined, callId)); }
    async processTargets(node) { return JSON.parse((await this.#ready).process_targets(node ?? undefined)); }
    async wireAgent(agent, read) { return JSON.parse((await this.#ready).wire_agent(agent, read)); }
    async topology() { return JSON.parse(await (await this.#ready).topology()); }
    async rootTurn() { return (await this.#ready).root_turn() ?? null; }
    async forkSource() { return JSON.parse((await this.#ready).fork_source()); }
    async rootLine() { return (await this.#ready).root_line() ?? null; }
    async closeForDelete() { return (await this.#ready).close_for_delete(); }
    async forget() { return forgetReply(await (await this.#ready).forget()); }
    async hasLine(line) { return typeof line === "string" && (await this.#ready).has_line(line); }
    async alarm() { await (await this.#ready).alarm(); }
}

let gatewayInstalled = false;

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

async function sharedCatalog(env, method, key) {
    if (!env.HOME) return null;
    try {
        const reply = await objectStub(env.HOME, "home")[method](key);
        return typeof reply === "string" ? reply : null;
    } catch {
        return null;
    }
}

function shareCatalog(ctx, env, method, key, snapshot) {
    if (!env.HOME) return;
    ctx.waitUntil(objectStub(env.HOME, "home")[method](key, snapshot).catch(() => {}));
}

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

// Symbol-keyed members are not RPC methods; only the offline harness overrides them.
export const lineHooks = {
    cut: Symbol("line cut"),
    ready: Symbol("line ready"),
    held: Symbol("line held"),
    warm: Symbol("line warm"),
};

export class Line extends DurableObject {
    #alarm;
    #active;
    #object;
    #id;
    #calls = 0;
    #forgotten = false;
    #warm;
    #tree;
    #queue;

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
            this.#queue ??= new LineQueueTracker();
            useGateway(env.GATEWAY);
            const runners = new RunnerOptions(env.HOME_ID ?? "", env.RUNNER_EDGE_KEY ?? "", env.RUNNERS ?? "");
            installMcpBindings(env);
            const tools = new LineTools(env.LINE_TOOLS ?? "", env);
            const reply = LineObject.admit(
                sqlHost(ctx.storage), this.#platform(), this.#id, env.GATEWAY_KEY ?? "", runners, tools,
            );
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

    async #call(work, answersRefusal = false) {
        if (this.#forgotten) return work({ admission: FORGOTTEN });
        this.#calls++;
        try {
            const active = await (this.#active ??= this.#admit());
            if (active.admission.kind === "refused" && !answersRefusal) throw new Error(active.admission.reason);
            return await work(active);
        } finally {
            this.#calls--;
            queueMicrotask(() => this.#release());
        }
    }

    #queueChanged(object) {
        if (!this.env.HOME || !this.#tree || !object || !this.#queue) return;
        let push;
        try {
            push = this.#queue.prepare_push(object.generation, object.queue());
        } catch {
            return;
        }
        if (push === undefined) return;
        const { mark, queue, serialized } = JSON.parse(push);
        this.ctx.waitUntil(objectStub(this.env.HOME, "home").projectQueue({
            tree: this.#tree, line: this.#id, mark, queue,
        }).then(reply => reply?.kind !== "retry_later", () => false).then(answered => {
            if (!answered) this.#queue?.send_failed(serialized);
        }));
    }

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
            deleteCommandImages: commandId => objectStub(env.HOME, "home").deleteCommandImages(commandId),
            recordUsage: event => {
                if (!env.HOME) return;
                try {
                    ctx.waitUntil(objectStub(env.HOME, "home").recordUsage(JSON.parse(event)).catch(() => {}));
                } catch { /* ignore */ }
            },
            indexHistory: batch => {
                if (!env.HOME) return;
                try {
                    ctx.waitUntil(objectStub(env.HOME, "home").indexHistory(JSON.parse(batch)).catch(() => {}));
                } catch { /* best-effort */ }
            },
            codexCatalog: key => sharedCatalog(env, "codexCatalog", key),
            shareCodexCatalog: (key, snapshot) => shareCatalog(ctx, env, "shareCodexCatalog", key, snapshot),
            mcpListing: key => sharedCatalog(env, "mcpListing", key),
            recordMcpListing: (key, report) => shareCatalog(ctx, env, "recordMcpListing", key, report),
            grokCatalog: key => sharedCatalog(env, "grokCatalog", key),
            shareGrokCatalog: (key, snapshot) => shareCatalog(ctx, env, "shareGrokCatalog", key, snapshot),
            historyTool: async call => {
                if (!env.HOME) throw new Error("session history is not configured");
                const reply = await objectStub(env.HOME, "home").historyTool(JSON.parse(call));
                if (typeof reply !== "string") throw new Error("invalid history reply");
                return reply;
            },
            exportHistory: async (line, head, digest) => {
                const staged = env.HOME ? await objectStub(env.HOME, "home").stagedExport(line, head, digest) : null;
                if (typeof staged === "string") return staged;
                if (staged !== null) throw new Error("Home did not resolve the staged history");
                const reply = await objectStub(env.LINE, "line:" + line).exportHistory(head);
                if (typeof reply !== "string") throw new Error("source line did not export");
                return reply;
            },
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
            quiet: () => queueMicrotask(() => this.#release()),
        };
    }

    admission() { return this.#call(({ admission }) => admission, true); }

    deliver(stream, batch, ack = 0) {
        return this.#call(({ object, admission }) => {
            if (!object && admission.kind !== "refused") return admission;
            if (!Number.isSafeInteger(ack)) throw new Error("misrouted line stream");
            const streamJson = JSON.stringify(stream ?? null);
            if (!object) {
                return JSON.parse(LineObject.refused_deliveries(this.#id, streamJson, JSON.stringify(batch), ack));
            }
            object.validate_stream(streamJson, ack);
            const deliveries = [];
            for (const envelope of batch) {
                const frame = JSON.stringify(envelope);
                object.validate_envelope(streamJson, frame);
                this[lineHooks.cut]("before_receive");
                deliveries.push(JSON.parse(object.receive(frame, ack)));
                this[lineHooks.cut]("after_receive");
            }
            object.wake();
            if (stream.src.startsWith("tree:")) {
                this.#tree ??= stream.src;
                if (batch.some(envelope => envelope.body?.op === undefined)) this.#queueChanged(object);
            }
            return deliveries;
        }, true);
    }

    async alarm() {
        this.#alarm.fired();
        await this.#call(({ object }) => object?.alarm(), true);
    }

    forget() {
        return this.#call(async ({ object, admission }) => {
            if (!object && admission.kind !== "refused") return admission;
            if (object && !object.ended()) return { kind: "busy" };
            this.#forgotten = true;
            this.#free();
            this.#queue?.free();
            this.#queue = undefined;
            await this.ctx.storage.deleteAlarm();
            await this.ctx.storage.deleteAll();
            return FORGOTTEN;
        }, true);
    }

    exportHistory(head) {
        return this.#call(({ object, admission }) => object ? object.export_history(head) : admission);
    }

    callDetail(callId) {
        return this.#call(async ({ object }) => object ? JSON.parse(await object.call_detail(callId)) : null);
    }

    deliverNow() {
        return this.#call(async ({ object, admission }) =>
            object ? { kind: "delivered", idle: await object.deliver_now() } : admission);
    }

    queue() {
        return this.#call(({ object, admission }) => object
            ? { ...JSON.parse(object.queue()), mark: JSON.parse(this.#queue.next_mark(object.generation)) } : admission);
    }

    closableForDelete() {
        return this.#call(({ object, admission }) => object
            ? JSON.parse(object.closable_for_delete()) : admission, true);
    }

    editQueue(edit) {
        return this.#call(({ object, admission }) => {
            if (!object) return admission;
            const applied = object.edit_queue(JSON.stringify(edit));
            this.#queueChanged(object);
            return { kind: "edited", applied };
        });
    }

    compact(operation) {
        return this.#call(({ object, admission }) =>
            object ? { kind: JSON.parse(object.compact(operation)) } : admission);
    }

    stopProcesses({ id = null, interrupt = false } = {}) {
        return this.#call(async ({ object, admission }) =>
            object ? JSON.parse(await object.stop_processes(id ?? undefined, interrupt === true)) : admission);
    }

    compactions() {
        return this.#call(({ object, admission }) => object ? JSON.parse(object.compactions()) : admission);
    }

    [lineHooks.warm]() {
        const value = this.env.LINE_WARM_MS;
        return line_warm_ms(value === undefined ? undefined : String(value));
    }

    [lineHooks.cut](_name) { return false; }
    [lineHooks.ready](work) { return this.#call(work); }
    [lineHooks.held]() { return this.#object; }
}

export default {
    fetch(request, env) { return serveIngress(request, env); },
};
