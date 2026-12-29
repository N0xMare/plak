// Offline runner-link tests for the hosted Line under workerd: the Line's
// coding tools reach `FakeRunner` through the real runner-link relay object
// over the pinned edge carrier. The fake runner speaks runner protocol v11
// from JavaScript: a keyed journal of effects and owner controls, owner
// leases, instruction reads, process sessions with foreground calls and
// promoted jobs, and their terminals. Only its carrier end is the Rust
// fixture. It is never reset, like a runner process across host resets.
import { DurableObject } from "cloudflare:workers";
import { FixtureCarrier, fixture_content, fixture_version, initSync, line_for_operation } from "./plakd_cloudflare.js";
import wasm from "./plakd_cloudflare_bg.wasm";

export { SettingsHome, TestLine, TreeDriver } from "./line-harness.mjs";
export { Home } from "./src/home.mjs";

const encoder = new TextEncoder();
const decoder = new TextDecoder();
const ATTEMPT = "c1-a1";
const LEASE_MS = 2_000;
const MACHINE = "fixture-machine";
const INSTANCE = "fake-runner-instance";
// The machine load the fake runner reports to a relay that asks for it.
const LOAD = { jobs: 0, load1: 0.42, mem_used: 3 * 2 ** 30, mem_total: 16 * 2 ** 30 };
// The readings it adds to that report, and one live report.
const READINGS = { sampled_at: 1, cpu_percent: 12.5, temperature_c: null,
    state: { kind: "free", reason: "Little CPU use in the last hour" } };
const REPORT = { readings: { ...READINGS, sampled_at: 2, cpu_percent: 80 }, detail: { cpu_threads: [80], processes: [
    { pid: 7, name: "cargo", plak: { line: "elsewhere", command: "cargo test" } }] } };
const STOPS = new Set(["process.stop", "process.foreground_stop", "jobs.stop"]);
// The runner's hello descriptor, as `runner_descriptor` encodes a Linux host's.
const DESCRIPTOR = { containment: { filesystem: "LinuxDescriptorRelativeNoFollow", network: "InheritsHostAuthority",
    process: "InheritsHostAuthority" }, kind: "Runner", operating_system: "linux", path_format: "UnixUtf8",
runner_id: "fake-runner", semantic_revision: 15 };
// Verbs that read: never journaled, sent again freely.
const READ_VERBS = ["workspace.read", "repository.query", "process.poll", "jobs.snapshot", "instructions.read",
    "workspace.directories", "workspace.changes"];

function hex(bytes) {
    return [...bytes].map(byte => byte.toString(16).padStart(2, "0")).join("");
}

function frame(value) {
    const body = encoder.encode(JSON.stringify(value));
    const bytes = new Uint8Array(4 + body.length);
    new DataView(bytes.buffer).setUint32(0, body.length);
    bytes.set(body, 4);
    return bytes;
}

export class FakeRunner extends DurableObject {
    // Each line's accepted owner, the instance holding it and its lease.
    #state = { owners: new Map(), journal: new Map(), executions: [],
        jobs: [], binds: [], transfers: [], renewals: [], closed: 0, mode: new Set(), notSeen: 0, leaseMs: LEASE_MS,
        capabilities: ["workspace-verbs"], listing: null, directories: [], projects: {}, reads: [], lineTable: null,
        processes: new Map(), nextNumber: 1, sources: [], fenced: [], controls: [], acks: [], terminals: [], writes: [],
        files: new Map(Object.entries(LINE_FILES).map(([path, text]) => [path, encoder.encode(text)])) };
    #primary;
    #key;
    // The channels this runner serves at once, as its primary leg declares
    // them, and those it serves and has queued; none when it declares none.
    #cap;
    #active = 0;
    #queued = [];
    /** Ends each waiting poll early, by request id. */
    #yields = new Map();

    constructor(ctx, env) {
        super(ctx, env);
        initSync({ module: wasm });
        this.version = JSON.parse(fixture_version());
        this.#key = env.FAKE_RUNNER_KEY;
    }

    /** What later channels' Hello advertises. */
    advertise(capabilities) {
        this.#state.capabilities = capabilities;
    }

    /** The owner lease later transfers grant. */
    lease(ms) {
        this.#state.leaseMs = ms;
    }

    /** Forgets every key it ran, as a runner restarted since then, or past
     * its retention, has. */
    forgetKeys() {
        this.#state.journal.clear();
    }

    /** Stores a workspace file of `size` bytes that starts with `head`. */
    seed(path, head, size) {
        this.#state.files.set(path, encoder.encode(head + "x".repeat(size - head.length)));
    }

    /** Stores a workspace file of exactly these bytes, given in base64. */
    seedBytes(path, base64) {
        this.#state.files.set(path, Uint8Array.from(atob(base64), char => char.charCodeAt(0)));
    }

    /** A workspace file's size, its first bytes and how many mutations wrote it. */
    file(path) {
        const bytes = this.#state.files.get(path);
        return { size: bytes?.length ?? null, head: decoder.decode(bytes?.subarray(0, 32) ?? new Uint8Array()),
            writes: this.#state.writes.filter(written => written === path).length };
    }

    /** The payload that answers `workspace.directories`; `null` refuses the verb. */
    script(listing) {
        this.#state.listing = listing;
    }

    /** The payload that answers each `workspace.projects` read, by its op. */
    scriptProjects(projects) {
        this.#state.projects = projects;
    }

    /** The line table a `lines` question answers in place of the transferred line's. */
    scriptLines(lines) {
        this.#state.lineTable = lines;
    }

    /** Later channels present the second runner key, as after a key rotation. */
    rekey() {
        this.#key = this.env.FAKE_RUNNER_KEY_2;
    }

    #admit(channel, channels) {
        const namespace = this.env.RUNNER_LINK;
        const route = new URL(this.env.RELAY_URL).pathname;
        const [, , deployment, machine] = route.split("/");
        const stub = namespace.get(namespace.idFromName(deployment + "/" + machine));
        return stub.fetch("https://runner-link.invalid/admit", {
            headers: {
                upgrade: "websocket",
                "plak-link-admission": JSON.stringify({ role: "runner", route, generation: 1, reset: false,
                    channel, expires: Date.now() + 3_600_000, noReplace: false,
                    ...(channels === undefined ? {} : { channels }) }),
            },
        });
    }

    /**
     * Opens the primary leg. With `channels`, it declares that many and
     * serves them as the real uplink does: past them it queues as many
     * requests again and drops any further one, which then times out.
     */
    async start(channels) {
        if (this.#primary) return true;
        this.#cap = channels;
        const response = await this.#admit(null, channels);
        const socket = response.webSocket;
        socket.accept();
        socket.binaryType = "arraybuffer";
        // Sent only to a relay that asks, as the uplink does.
        if (response.headers.has("plak-runner-load")) {
            const readings = response.headers.get("plak-runner-load") === "2" ? { readings: READINGS } : {};
            socket.send("edge-load-v1:" + JSON.stringify({ ...LOAD, ...readings }));
        }
        socket.addEventListener("message", event => {
            if (typeof event.data === "string" && event.data.startsWith("edge-open-v2:")) {
                const channel = event.data.slice("edge-open-v2:".length);
                if (this.#cap === undefined || this.#active < this.#cap) this.#serve(channel);
                else if (this.#queued.length < this.#cap) this.#queued.push(channel);
                else this.#state.dropped = (this.#state.dropped ?? 0) + 1;
            }
        });
        this.#primary = socket;
        return true;
    }

    #serve(channel) {
        this.#active++;
        this.#dial(channel).catch(error => {
            console.error("fake runner dial", error);
            this.#ended();
        });
    }

    // One served channel ended: the next queued request takes its place.
    #ended() {
        this.#active--;
        const next = this.#queued.shift();
        if (next !== undefined) this.#serve(next);
    }

    async #dial(channel) {
        const response = await this.#admit(channel);
        const socket = response.webSocket;
        if (!socket) throw new Error("channel leg refused " + response.status);
        socket.accept();
        socket.binaryType = "arraybuffer";
        const conn = { socket, channel, ready: false, outstanding: 0, queue: [], buffered: new Uint8Array(),
            intent: false, bound: null, dead: false,
            carrier: new FixtureCarrier(this.#key, this.env.HOST_PUBLIC_KEY, this.env.RELAY_URL) };
        socket.addEventListener("message", event => {
            try {
                this.#message(conn, event.data);
            } catch (error) {
                console.error("fake runner channel", String(error));
                this.#drop(conn);
            }
        });
        socket.addEventListener("close", () => this.#drop(conn));
    }

    #drop(conn) {
        if (conn.dead) return;
        conn.dead = true;
        this.#state.closed++;
        this.#ended();
        try { conn.socket.close(1000, "fake runner closed"); } catch { /* Closed. */ }
    }

    #message(conn, data) {
        if (typeof data === "string") {
            if (data === "edge-ready-v1") conn.ready = true;
            else if (data === "edge-credit-v1") conn.outstanding--;
            else throw new Error("unexpected relay text " + data);
            return this.#flush(conn);
        }
        const bytes = new Uint8Array(data);
        conn.socket.send("edge-read-v1:" + decoder.decode(bytes.subarray(0, 36)));
        const plaintext = conn.carrier.receive(bytes.subarray(36));
        if (plaintext.length) this.#feed(conn, plaintext);
        this.#flush(conn);
    }

    #flush(conn) {
        let out = conn.carrier.outgoing();
        if (out.length && conn.carrier.established() && this.#state.mode.delete("tamper")) {
            out = out.slice();
            out[out.length - 1] ^= 1;
        }
        for (let at = 0; at < out.length; at += 32 * 1024) conn.queue.push(out.slice(at, at + 32 * 1024));
        if (conn.ready && this.#state.mode.delete("flood")) {
            // Ignore the relay window: the relay must fail both legs.
            for (let n = 0; n < 10; n++) conn.socket.send(new Uint8Array(16));
            return;
        }
        while (conn.ready && conn.outstanding < 8 && conn.queue.length) {
            conn.socket.send(conn.queue.shift());
            conn.outstanding++;
        }
    }

    #send(conn, value) {
        if (conn.dead) return;
        conn.carrier.send(frame(value));
        this.#flush(conn);
    }

    #feed(conn, bytes) {
        const joined = new Uint8Array(conn.buffered.length + bytes.length);
        joined.set(conn.buffered);
        joined.set(bytes, conn.buffered.length);
        let rest = joined;
        const state = this.#state;
        if (!conn.intent && rest[0] === 3) {
            // Readings for as long as the host keeps the channel open.
            const send = () => {
                if (conn.dead) return;
                this.#send(conn, REPORT);
                setTimeout(send, 200);
            };
            return send();
        }
        if (!conn.intent) {
            if (rest[0] !== 1) throw new Error("host did not declare a bind");
            conn.intent = true;
            rest = rest.subarray(1);
            this.#send(conn, { kind: "hello", version: this.version, binary_id: null, runner_id: "fake-runner",
                instance: INSTANCE, boot_id: "boot", machine_id: MACHINE, descriptor: DESCRIPTOR,
                capabilities: state.capabilities, path: null, home: null, job_bound: 4 });
        }
        while (rest.length >= 4) {
            const size = new DataView(rest.buffer, rest.byteOffset).getUint32(0);
            if (rest.length < 4 + size) break;
            this.#handle(conn, JSON.parse(decoder.decode(rest.subarray(4, 4 + size))));
            rest = rest.subarray(4 + size);
        }
        conn.buffered = rest.slice();
    }

    // The rules below mirror plakous-runner's state.rs: the holder fence,
    // `held_elsewhere`, the stale-owner CAS and the replay holder check.
    #owner(line) {
        let owner = this.#state.owners.get(line);
        if (!owner) this.#state.owners.set(line, owner = { accepted: null, holder: null, leaseUntil: 0 });
        return owner;
    }

    #adopted(owner) {
        return owner.holder !== null && Date.now() < owner.leaseUntil;
    }

    #handle(conn, message) {
        const state = this.#state;
        const newer = (a, b) => a.line === b.line && (a.generation > b.generation
            || (a.generation === b.generation && a.fence > b.fence));
        const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
        switch (message.kind) {
        case "bind":
            if (message.host_id !== this.env.HOME_ID) throw new Error("bind from another home");
            conn.bound = message;
            state.binds.push(message.host_instance);
            return;
        case "transfer_owner": {
            const { control_id, from, to } = message;
            const instance = conn.bound.host_instance;
            const line = this.#owner(to.line);
            const current = line.accepted;
            const heldElsewhere = current !== null && line.holder !== instance;
            if (current !== null && !(same(current, to) && !heldElsewhere)
                && (same(current, to) || !newer(to, current) || !same(from, current))) {
                return this.#send(conn, { kind: "stale_owner", request_id: null, control_id, current });
            }
            line.accepted = to;
            line.holder = instance;
            line.leaseUntil = Date.now() + state.leaseMs;
            state.transfers.push({ instance, fence: to.fence });
            const unpromoted = [...state.processes.values()]
                .filter(process => process.line === to.line && !process.promoted && this.#running(process))
                .map(({ callKey, pid }) => ({ call_key: callKey, pid }));
            return this.#send(conn, { kind: "transfer_accepted", control_id, owner_lease_ms: state.leaseMs,
                stopped: [], unpromoted });
        }
        case "renew_owner_lease": {
            // The lease is the instance's: it renews every line it holds.
            const held = [...state.owners.values()]
                .filter(owner => owner.holder === conn.bound?.host_instance && this.#adopted(owner));
            for (const owner of held) owner.leaseUntil = Date.now() + state.leaseMs;
            const renewed = held.length > 0;
            state.renewals.push({ instance: conn.bound?.host_instance, renewed });
            return this.#send(conn, { kind: "owner_lease_renewed", nonce: message.nonce, renewed });
        }
        case "ack": {
            this.vcsAck?.(message.request_id, conn.bound?.host_instance);
            for (const op of state.journal.values()) {
                if (op.instance === conn.bound?.host_instance && op.requestId === message.request_id
                    && op.state === "answered") {
                    op.state = "spent";
                    op.acked = true;
                }
            }
            return;
        }
        case "job_terminals": {
            // A read of the accepted owner's ended jobs; it consumes nothing.
            const { request_id, owner, after } = message;
            const { accepted } = this.#owner(owner.line);
            if (!accepted || !same(accepted, owner)) {
                return this.#send(conn, { kind: "stale_owner", request_id, control_id: null,
                    current: accepted ?? owner });
            }
            const jobs = [...state.processes.values()]
                .filter(process => process.line === owner.line && process.promoted && !process.acked
                    && !this.#running(process) && process.number > after)
                .map(process => this.#terminal(process));
            state.terminals.push({ instance: conn.bound?.host_instance, numbers: jobs.map(job => job.number) });
            return this.#send(conn, { kind: "job_terminals", request_id, owner, jobs, next: null });
        }
        case "lines":
            return this.#send(conn, { kind: "lines", request_id: message.request_id,
                lines: state.lineTable ?? this.lines() });
        case "ping":
            return this.#send(conn, { kind: "pong", nonce: message.nonce });
        case "request":
            return this.#request(conn, message);
        case "cancel":
        case "preempt":
            // A yield or a cancel ends a waiting poll, as the runner's does.
            if (message.kind === "cancel" || message.value !== "none") this.#yields.get(message.request_id)?.();
            return;
        default:
            throw new Error("unexpected host frame " + message.kind);
        }
    }

    #request(conn, request) {
        const state = this.#state;
        const instance = conn.bound.host_instance;
        const { request_id: id, class: klass, owner, digest, replay, operation } = request;
        // A tree's VCS calls are answered by a subclass that models them.
        if (operation.verb === "vcs.read" || operation.verb === "vcs.effect") {
            return this.vcsRequest(request, instance, frame => this.#send(conn, frame), () => this.#drop(conn));
        }
        // The picker's read: unkeyed, ownerless, and answered as scripted.
        if (klass.class === "build_read" && operation.verb === "workspace.directories") {
            state.directories.push({ instance, owner, replay, age: request.age_ms ?? null, payload: operation.payload });
            return this.#send(conn, state.listing === null
                ? { kind: "refused", request_id: id, refusal: { refusal: "unsupported", what: "verb" } }
                : { kind: "result", request_id: id, payload: state.listing });
        }
        // A project read, answered as scripted.
        if (klass.class === "build_read" && operation.verb === "workspace.projects") {
            const payload = state.projects[operation.payload.op];
            if (!payload) throw new Error("unexpected project read " + operation.payload.op);
            return this.#send(conn, { kind: "result", request_id: id, payload });
        }
        // A session read: unkeyed, ownerless, answered from the fixture workspace.
        if (klass.class === "build_read" && WORKSPACE_VERBS.includes(operation.verb)) {
            state.reads.push({ instance, owner, replay, age: request.age_ms ?? null,
                deadline: request.deadline_ms, verb: operation.verb, payload: operation.payload });
            return this.#send(conn, workspaceAnswer(id, operation));
        }
        // Home's placement check: only the fixture workspace exists.
        if (klass.class === "build_read" && operation.verb === "workspace.validate") {
            const path = operation.payload?.path;
            return this.#send(conn, { kind: "result", request_id: id,
                payload: path === "/work" ? { Ok: path } : { Err: { kind: "not_found" } } });
        }
        // The Line's prompt sources: unkeyed, ownerless, never journaled.
        if (klass.class === "build_read" && operation.verb === "instructions.read") {
            state.sources.push({ instance, owner, op: operation.payload.op });
            return this.#send(conn, { kind: "result", request_id: id, payload: instructionAnswer(operation.payload) });
        }
        if (!owner) throw new Error("unexpected ownerless request " + operation.verb);
        const refused = () => this.#send(conn, { kind: "refused", request_id: id,
            refusal: { refusal: "owner_not_transferred" } });
        const line = this.#owner(owner.line);
        const holder = line.holder;
        const fenced = () => {
            const current = line.accepted;
            if (current !== null && JSON.stringify(current) !== JSON.stringify(owner)) {
                const newer = owner.line === current.line && (owner.generation > current.generation
                    || (owner.generation === current.generation && owner.fence > current.fence));
                if (!newer) return this.#send(conn, { kind: "stale_owner", request_id: id, control_id: null, current }), false;
            }
            if (current === null || JSON.stringify(current) !== JSON.stringify(owner)
                || !this.#adopted(line) || holder !== instance) return refused(), false;
            return true;
        };
        // A read under the line's owner: fenced, never journaled.
        if (READ_VERBS.includes(operation.verb) && klass.class !== "owner_control") {
            if (!fenced()) return;
            state.fenced.push({ instance, class: klass.class, verb: operation.verb });
            return void this.#read(conn, id, owner, operation).catch(error => {
                console.error("fake runner read", String(error));
                this.#drop(conn);
            });
        }
        if (klass.class !== "effect_call" && klass.class !== "owner_control") {
            throw new Error("unexpected request class " + klass.class);
        }
        const key = klass.class === "effect_call"
            ? [owner.line, owner.generation, klass.call_id, klass.attempt_id, operation.verb].join("/")
            : [owner.line, "control", klass.control_id, operation.verb].join("/");
        const op = state.journal.get(key);
        if (op) {
            if (op.instance !== instance && holder !== instance) return refused();
            if (op.digest !== digest) return this.#send(conn, { kind: "stale_request", request_id: id });
            op.requests++;
            switch (op.state) {
            case "answered":
                op.requestId = id;
                op.instance = instance;
                return this.#send(conn, { kind: "result", request_id: id, payload: op.payload });
            case "tombstone":
                return this.#send(conn, { kind: "not_seen", request_id: id });
            default:
                return this.#send(conn, { kind: "spent", request_id: id });
            }
        }
        // Only the line's holder may replay a key: its tombstone would
        // otherwise refuse the holder's own first send.
        if (replay) {
            if (holder !== instance) return refused();
            state.notSeen++;
            state.journal.set(key, { digest, state: "tombstone", instance, requestId: id, requests: 1, acked: true });
            return this.#send(conn, { kind: "not_seen", request_id: id });
        }
        if (!fenced()) return;
        if (state.mode.delete("drop_before_accept")) return this.#drop(conn);
        const callKey = klass.class === "effect_call" ? klass.call_id + ":" + klass.attempt_id : null;
        const payload = this.#effect(owner, operation, callKey, klass.control_id ?? null);
        state.journal.set(key, { digest, payload, state: "answered", instance, requestId: id, requests: 1, acked: false,
            verb: operation.verb });
        if (state.mode.delete("drop_after_accept")) return this.#drop(conn);
        if (state.resetOnAccept !== undefined && klass.class === "effect_call") {
            const line = state.resetOnAccept;
            state.resetOnAccept = undefined;
            return void this.#resetLine(conn, line, { call: klass.call_id, attempt: klass.attempt_id,
                verb: operation.verb }, key);
        }
        // `slow_stop` answers the next stop after a real runner's kill grace.
        if (STOPS.has(operation.verb) && state.mode.delete("slow_stop")) {
            setTimeout(() => this.#send(conn, { kind: "result", request_id: id, payload }), 3_000);
            return;
        }
        this.#send(conn, { kind: "result", request_id: id, payload });
    }

    #running(process) {
        return process.stopped === null && Date.now() < process.endsAt;
    }

    #status(process) {
        if (process.stopped) return { status: "terminated" };
        return this.#running(process) ? { status: "running" } : { status: "exited", code: 0 };
    }

    #output(process) {
        if (this.#running(process)) return new Uint8Array();
        return encoder.encode("out:" + (process.large ? "y".repeat(2_500_000) : process.command) + "\n");
    }

    #terminal(process) {
        const output = decoder.decode(this.#output(process));
        return { session: process.session, number: process.number, command: process.command,
            started_at_ms: process.startedAt, attribution: "driver",
            elapsed_ms: Math.max(0, Math.min(Date.now(), process.endsAt) - process.startedAt),
            status: process.stopped ? { status: "stopped", reason: process.stopped } : { status: "exited", code: 0 },
            output, owner_generation: process.generation };
    }

    #snapshot(owner) {
        const jobs = [...this.#state.processes.values()]
            .filter(process => process.line === owner.line && process.promoted && !process.acked)
            .map(process => ({ number: process.number, command: process.command,
                started_at: { seconds: Math.floor(process.startedAt / 1000), nanoseconds: 0 }, owner: "driver",
                elapsed_ms: Math.max(0, Math.min(Date.now(), process.endsAt) - process.startedAt),
                status: process.stopped ? { status: "stopped", reason: process.stopped }
                    : this.#running(process) ? { status: "running" } : { status: "exited", code: 0 },
                output: decoder.decode(this.#output(process)), session_id: process.session,
                owner_generation: process.generation }));
        return { instance: INSTANCE, jobs };
    }

    /** Runs one keyed effect or owner control once, and returns its answer. */
    #effect(owner, { verb, payload }, callKey, controlId) {
        const state = this.#state;
        const bySession = session => [...state.processes.values()].find(process => process.session === session);
        switch (verb) {
        case "process.execute": {
            const command = payload.request.arguments[1];
            state.executions.push(command);
            if (command === "promote") state.jobs.push({ line: owner.line, job: state.jobs.length + 1, promoted: true });
            return { exit_code: 0, stdout: hex(encoder.encode("out:" + command)), stderr: "" };
        }
        case "process.start": {
            const { command: wire, next_number } = payload.request;
            const command = wire.kind === "shell" ? wire.command : [wire.executable, ...wire.arguments].join(" ");
            const number = Math.max(state.nextNumber, next_number);
            state.nextNumber = number + 1;
            state.executions.push(command);
            // `sleep <s>` runs that long, `serve` until stopped; anything else ends at once.
            const seconds = /^sleep (\d+(?:\.\d+)?)/u.exec(command)?.[1];
            const runs = command === "serve" ? 3_600_000 : seconds ? Number(seconds) * 1000 : 0;
            const session = "a1b2c3d4e5f60718" + number.toString(16).padStart(16, "0");
            state.processes.set(number, { number, session, command, line: owner.line, generation: owner.generation,
                callKey, pid: 1000 + number, promoted: false, acked: false, stopped: null, startedAt: Date.now(),
                endsAt: Date.now() + runs, large: state.mode.delete("large_output") });
            return { session, instance: INSTANCE };
        }
        case "process.write":
            return {};
        case "process.promote": {
            const process = bySession(payload.session);
            if (process) process.promoted = true;
            state.controls.push({ verb, control: controlId, session: payload.session });
            return {};
        }
        case "process.stop": {
            const process = bySession(payload.session);
            if (process && this.#running(process)) process.stopped = payload.reason;
            state.controls.push({ verb, control: controlId, session: payload.session, reason: payload.reason,
                grace: payload.grace_ms });
            return process ? this.#status(process) : { status: "released" };
        }
        case "jobs.stop":
            for (const process of state.processes.values()) {
                if (process.line === owner.line && process.promoted && this.#running(process)) {
                    process.stopped = payload.reason;
                }
            }
            state.controls.push({ verb, control: controlId, reason: payload.reason, grace: payload.grace_ms });
            return {};
        case "jobs.ack":
            for (const number of payload.numbers) {
                const process = state.processes.get(number);
                if (process && !this.#running(process)) process.acked = true;
            }
            state.acks.push(...payload.numbers);
            return {};
        case "process.foreground_stop": {
            const process = [...state.processes.values()].find(entry => entry.callKey === payload.call_key);
            if (process && !process.promoted && this.#running(process)) process.stopped = "attempt_ended";
            state.controls.push({ verb, control: controlId, callKey: payload.call_key });
            return {};
        }
        case "workspace.mutate": {
            const { root, request } = payload;
            if (root !== LINE_ROOT) throw new Error("mutation outside the line workspace");
            const items = request.mutations.map(({ path, replacement }) => {
                const existed = state.files.has(path);
                if (replacement.state === "missing") state.files.delete(path);
                else state.files.set(path, unhexBytes(replacement.bytes));
                state.writes.push(path);
                return { path, disposition: replacement.state === "missing" ? "deleted"
                    : existed ? "updated" : "created" };
            });
            return { items };
        }
        default:
            throw new Error("unexpected keyed verb " + verb);
        }
    }

    /** One fenced read; a poll waits for output or an exit, as a runner does. */
    async #read(conn, id, owner, { verb, payload }) {
        const state = this.#state;
        if (verb === "jobs.snapshot") return this.#send(conn, { kind: "result", request_id: id, payload: this.#snapshot(owner) });
        if (verb === "process.poll") {
            const process = [...state.processes.values()].find(entry => entry.session === payload.session);
            if (!process) {
                return this.#send(conn, { kind: "error", request_id: id, error: { proven_no_effect: true,
                    error: { kind: "not_found", message: "no such session", proven_no_effect: true, conflict_path: null } } });
            }
            const until = Math.min(Date.now() + Math.min(payload.wait_ms, 25_000), process.endsAt);
            let yielded = false;
            this.#yields.set(id, () => { yielded = true; });
            while (this.#running(process) && Date.now() < until && !yielded) {
                await new Promise(resolve => setTimeout(resolve, Math.min(20, until - Date.now())));
            }
            this.#yields.delete(id);
            const output = this.#output(process);
            const records = payload.cursor < output.length ? [{ sequence: 0, cursor: payload.cursor, stream: "stdout",
                bytes: hex(output.subarray(payload.cursor)) }] : [];
            return this.#send(conn, { kind: "result", request_id: id, payload: { records, status: this.#status(process),
                next_cursor: Math.max(payload.cursor, output.length), more_output: false, skipped_bytes: 0 } });
        }
        return this.#send(conn, lineWorkspaceAnswer(id, verb, payload, state.files));
    }

    lines() {
        const state = this.#state;
        return [...state.owners.values()].filter(({ accepted }) => accepted).map(line => {
            const owner = line.accepted;
            return { host_id: this.env.HOME_ID, line: owner.line, owner, adopted: this.#adopted(line),
                jobs: this.#snapshot(owner), foreground: [...state.processes.values()]
                    .some(process => process.line === owner.line && !process.promoted && this.#running(process)) };
        });
    }

    arm(mode) {
        this.#state.mode.add(mode);
    }

    /**
     * The next effect call runs and is retained, then, unanswered, resets
     * the Line object `line` that sent it, as a host crash right after the
     * request left it. The successor's record of the call is reported.
     */
    resetOnAccept(line) {
        this.#state.resetOnAccept = line;
    }

    async #resetLine(conn, line, call, key) {
        const reset = { call, key };
        (this.#state.resets ??= []).push(reset);
        try {
            await this.env.LINE.getByName(line).testEvict();
        } catch { /* The reset breaks this call. */ }
        try {
            reset.kept = await this.env.LINE.getByName(line).testRunnerEffect(call);
        } catch (error) {
            reset.error = String(error);
        }
        this.#drop(conn);
    }

    report() {
        const state = this.#state;
        return { reads: state.reads, executions: state.executions, binds: state.binds, transfers: state.transfers,
            renewals: state.renewals, closed: state.closed, channels: this.#active, notSeen: state.notSeen,
            lines: this.lines(),
            dropped: state.dropped ?? 0,
            directories: state.directories, sources: state.sources, fenced: state.fenced, controls: state.controls,
            acks: state.acks, terminals: state.terminals, resets: state.resets ?? [],
            // A large file is reported by its size; `file` reads it.
            files: Object.fromEntries([...state.files].map(([path, bytes]) => [path,
                bytes.length > 65_536 ? bytes.length + " bytes" : decoder.decode(bytes)])),
            processes: [...state.processes.values()].map(process => ({ number: process.number,
                command: process.command, promoted: process.promoted, acked: process.acked,
                stopped: process.stopped, running: this.#running(process), callKey: process.callKey })),
            journal: [...state.journal].map(([key, entry]) => ({ key, acked: entry.acked, requests: entry.requests })) };
    }
}

// The Line's workspace on the runner, as its node placement names it.
const LINE_ROOT = "/work";
const LINE_FILES = {
    "AGENTS.md": "Fixture rules: answer briefly.\n",
    ".agents/skills/deploy/SKILL.md": "---\nname: deploy\ndescription: Ships the fixture app.\n---\nRun the release.\n",
    // Truncated front matter: left out of the listing, and told to the Tree once.
    ".agents/skills/broken/SKILL.md": "---\nname: broken\n",
    "notes.txt": "alpha\nneedle here\nomega\n",
};

const unhexBytes = text => Uint8Array.from(text.match(/../g) ?? [], pair => parseInt(pair, 16));
const hexText = text => hex(encoder.encode(text));
const textOf = value => decoder.decode(unhexBytes(value));

// The directories the Line's files imply, absolute.
function lineDirectories() {
    const directories = new Set([LINE_ROOT]);
    for (const path of Object.keys(LINE_FILES)) {
        const parts = path.split("/");
        for (let at = 1; at < parts.length; at++) directories.add(LINE_ROOT + "/" + parts.slice(0, at).join("/"));
    }
    return directories;
}

/** One instruction-source read, in the runner extension's wire (plakd-runner's runner_reader.rs). */
function instructionAnswer(question) {
    const directories = lineDirectories();
    const files = new Map(Object.entries(LINE_FILES).map(([path, text]) => [LINE_ROOT + "/" + path,
        encoder.encode(text)]));
    const path = textOf(question.path);
    const file = (at, max = Infinity) => {
        const bytes = files.get(at);
        if (!bytes) return directories.has(at) ? { answer: "not_regular" } : { answer: "missing" };
        return bytes.length > max ? { answer: "too_large" } : { answer: "bytes", bytes: hex(bytes) };
    };
    switch (question.op) {
    case "canonicalize":
        return directories.has(path) || files.has(path) ? { answer: "resolved", path: hexText(path) }
            : { answer: "not_found" };
    case "anchored_directory":
        return { answer: directories.has(path) ? "directory" : "not_directory" };
    case "read_instruction_chain": {
        const entries = [];
        let at = path;
        const components = question.components.map(textOf);
        for (let index = 0; index <= components.length; index++) {
            if (!directories.has(at)) {
                entries.push({ answer: "unopened", refusal: { answer: "unreadable" } });
                break;
            }
            entries.push({ answer: "file", file: file(at + "/AGENTS.md", question.limit) });
            if (index < components.length) at += "/" + components[index];
        }
        return { entries };
    }
    case "is_directory":
        return { directory: directories.has(path) };
    case "entry_kind":
        return { kind: directories.has(path) ? "directory" : files.has(path) ? "other" : null };
    case "directory_entries": {
        if (!directories.has(path)) return { entries: null };
        const names = new Set();
        for (const entry of [...directories, ...files.keys()]) {
            if (entry.startsWith(path + "/")) names.add(entry.slice(path.length + 1).split("/")[0]);
        }
        return { entries: [...names].map(hexText) };
    }
    case "read_file":
        return file(path, question.max_len);
    default:
        throw new Error("unexpected instruction read " + question.op);
    }
}

/** A fenced workspace read of the Line's files, in the runner's own wire schema. */
function lineWorkspaceAnswer(id, verb, payload, files) {
    const result = value => ({ kind: "result", request_id: id, payload: value });
    const error = kind => ({ kind: "error", request_id: id, error: { proven_no_effect: true,
        error: { kind, message: kind, proven_no_effect: true, conflict_path: null } } });
    const { root, request } = payload;
    if (root !== LINE_ROOT) return error("workspace_policy");
    const identity = bytes => JSON.parse(fixture_content(bytes));
    if (verb === "workspace.read") {
        const bytes = files.get(request.path);
        if (!bytes) return error("not_found");
        const now = identity(bytes);
        if (request.expected && canonical(request.expected) !== canonical(now)) return error("conflict");
        const end = Math.min(bytes.length, request.offset + request.max_bytes);
        return result({ content: now, offset: request.offset, bytes: hex(bytes.subarray(request.offset, end)),
            next: end < bytes.length ? { path: request.path, content: now, offset: end } : null });
    }
    if (verb === "repository.query") {
        const prefix = request.root ? request.root + "/" : "";
        const row = (path, bytes, extra) => ({ is_directory: false, entry_size: bytes.length, path, line: 0,
            column: 0, bytes: "", truncated: false, content: identity(bytes), ...extra });
        const matches = [];
        if (request.list_only) {
            const seen = new Set();
            for (const [path, bytes] of files) {
                if (!path.startsWith(prefix)) continue;
                const [head, ...rest] = path.slice(prefix.length).split("/");
                if (seen.has(head)) continue;
                seen.add(head);
                matches.push(rest.length ? row(prefix + head, new Uint8Array(), { is_directory: true, entry_size: 0 })
                    : row(prefix + head, bytes));
            }
        } else {
            const literal = textOf(request.literal);
            for (const [path, bytes] of files) {
                if (!path.startsWith(prefix)) continue;
                decoder.decode(bytes).split("\n").forEach((line, at) => {
                    const column = line.indexOf(literal);
                    if (column >= 0) matches.push(row(path, bytes, { line: at + 1, column: column + 1,
                        bytes: hexText(line) }));
                });
            }
        }
        return result({ matches, files_considered: files.size, files_scanned: files.size, bytes_scanned: 0,
            skipped_binary: 0, skipped_oversize: 0, skipped_changed: 0, entries_skipped: 0, lossy_lines: 0,
            stop_reason: null });
    }
    return error("unsupported");
}

const canonical = value => JSON.stringify(value, (_, v) => v && typeof v === "object" && !Array.isArray(v)
    ? Object.fromEntries(Object.entries(v).sort(([x], [y]) => (x < y ? -1 : 1))) : v);

// The session reads' fixture workspace on the runner, in the runner's own
// wire schema (crates/core/tools/src/environment/backend/runner/wire.rs).
const WORK = "/work/plak";
const WORKSPACE_VERBS = ["workspace.read", "repository.query", "workspace.changes"];
const workFiles = {
    "README.md": encoder.encode("# Plak\nfind the needle\n"),
    "src/lib.rs": encoder.encode("pub fn needle() {}\n"),
    "big.bin": new Uint8Array(300_000).fill(7),
};
const fixtureDigest = bytes => {
    const out = new Array(32).fill(0);
    bytes.forEach((byte, at) => { out[at % 32] = (out[at % 32] * 31 + byte + at) & 0xff; });
    return "sha-256:blob:1:" + out.map(byte => byte.toString(16).padStart(2, "0")).join("");
};
const content = bytes => ({ byte_len: bytes.length, digest: fixtureDigest(bytes) });
const REPOSITORY = { workspace: WORK, toplevel: WORK, git_dir: WORK + "/.git", common_dir: WORK + "/.git",
    identity: "a".repeat(64), git_view: true };
const OBSERVATION = { head: "b".repeat(40), index: "c".repeat(64) };
const CHANGES = [
    { path: "src/lib.rs", state: ".M", head_object: "d".repeat(40), index_object: "d".repeat(40),
        content: { state: "file", size: 19, digest: "e".repeat(64) } },
    { path: "notes.txt", state: "??", head_object: null, index_object: null,
        content: { state: "file", size: 5, digest: "f".repeat(64) } },
];
const PATCH = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-fn one() {}\n+pub fn needle() {}\n";

function workspaceAnswer(id, { verb, payload }) {
    const result = value => ({ kind: "result", request_id: id, payload: value });
    const error = kind => ({ kind: "error", request_id: id, error: { proven_no_effect: true,
        error: { kind, message: kind, proven_no_effect: true, conflict_path: null } } });
    const { root, cwd, request } = payload;
    if (root !== WORK || cwd !== WORK) return error("workspace_policy");
    if (verb === "workspace.read") {
        const bytes = workFiles[request.path];
        if (!bytes) return error("not_found");
        const now = content(bytes);
        if (request.expected && canonical(request.expected) !== canonical(now)) return error("conflict");
        const end = Math.min(bytes.length, request.offset + request.max_bytes);
        return result({ content: now, offset: request.offset, bytes: hex(bytes.subarray(request.offset, end)),
            next: end < bytes.length ? { path: request.path, content: now, offset: end } : null });
    }
    if (verb === "repository.query") {
        const prefix = request.root ? request.root + "/" : "";
        const matches = [];
        const row = (path, extra) => ({ is_directory: false, entry_size: 0, path, line: 0, column: 0, bytes: "",
            truncated: false, content: content(new Uint8Array()), ...extra });
        if (request.list_only) {
            const seen = new Set();
            for (const [path, bytes] of Object.entries(workFiles)) {
                if (!path.startsWith(prefix)) continue;
                const [head, ...rest] = path.slice(prefix.length).split("/");
                if (seen.has(head)) continue;
                seen.add(head);
                matches.push(row(prefix + head, rest.length ? { is_directory: true }
                    : { entry_size: bytes.length, content: content(bytes) }));
            }
        } else {
            const literal = decoder.decode(Uint8Array.from(request.literal.match(/../g).map(pair => parseInt(pair, 16))));
            const fold = text => request.match_case === "sensitive" ? text : text.toLowerCase();
            for (const [path, bytes] of Object.entries(workFiles)) {
                if (!path.startsWith(prefix) || path === "big.bin") continue;
                decoder.decode(bytes).split("\n").forEach((line, at) => {
                    const column = fold(line).indexOf(fold(literal));
                    if (column >= 0) matches.push(row(path, { line: at + 1, column: column + 1,
                        bytes: hex(encoder.encode(line)), content: content(bytes) }));
                });
            }
        }
        return result({ matches, files_considered: 3, files_scanned: 2, bytes_scanned: 40, skipped_binary: 1,
            skipped_oversize: 0, skipped_changed: 0, entries_skipped: 0, lossy_lines: 0, stop_reason: null });
    }
    if (request.query === "status") {
        return result({ answer: "status", value: { repository: REPOSITORY, observation: OBSERVATION,
            base_label: "work tree vs HEAD", entries: CHANGES } });
    }
    if (canonical(request.repository) !== canonical(REPOSITORY)
        || canonical(request.observation) !== canonical(OBSERVATION)) {
        return result({ answer: "refused", value: "conflict" });
    }
    return result({ answer: "diff", value: { kind: "patch", text: PATCH } });
}

function check(condition, message, detail) {
    if (!condition) throw new Error(message + (detail === undefined ? "" : ": " + JSON.stringify(detail)));
}

async function waitFor(what, probe, timeout = 30_000) {
    const deadline = Date.now() + timeout;
    for (;;) {
        const value = await probe();
        if (value) return value;
        if (Date.now() > deadline) throw new Error("timed out waiting for " + what);
        await new Promise(resolve => setTimeout(resolve, 50));
    }
}

const factsOf = facts => facts.flatMap(body => body.kind === "facts" ? body.records : [])
    .flatMap(record => record.facts);
const terminals = (facts, command) => factsOf(facts)
    .filter(fact => fact.turn_terminal?.command_id === command).map(fact => fact.turn_terminal);

function submit(line, command, text) {
    return {
        command: { accepted_seq: null, attempt_id: ATTEMPT, command_id: command, fact: null, kind: "start",
            message_ids: [], recipient: "c1", text, turn_id: null, withdrawn: false },
        expected_attempt: null, expected_locator: null, line_id: line, root: null,
    };
}

function create(line, operation, template = "root", model = "vendor/model-v1") {
    return {
        op: "create", line, operation_id: operation, home_id: "home-test", settings_revision: 1, seed: null,
        template, runner: "fake", tools: [],
        node: { agent_id: "root", parent_agent_id: null, depth: 0, description: "", prompt: "",
            output_schema_json: "", schema_digest: "", template: null, tuple_id: model,
            account: "openrouter", effort: null, status: "running", workspace_id: "w", tier: "mutate",
            attempt_id: ATTEMPT, session_locator: null, path: "/work", branch: null, active_turn: false,
            fold_order: 0, line_id: line, epoch_no: 0,
            placement: { runner_id: MACHINE, workspace: { root: "/work", cwd: "/work" } },
            parent_composition: null, abandoned_turn: null },
    };
}

const applied = reply => reply.delivery?.kind === "receipt" && reply.delivery.body.settlement.kind === "applied"
    ? reply.delivery.body.settlement.body : undefined;

// A prompt the fixture gateway answers with one Pi `bash` call; `timeout: 0`
// starts the command in the background.
const bash = (command, background = false) =>
    "call:bash " + JSON.stringify(background ? { command, timeout: 0 } : { command });

export const runner = {
    async test(_ctrl, env) {
        initSync({ module: wasm });
        const operation = "tree:t1:runner:create";
        const id = line_for_operation(operation);
        const key = "line:" + id;
        const tree = env.TREE.getByName("tree:t1");
        const fake = env.FAKE_RUNNER.getByName("machine");
        const stub = () => env.LINE.getByName(key);
        const probe = async () => {
            try { return await stub().testState(); } catch { return { state: {}, runner: { calls: [] } }; }
        };
        const counts = async () => (await env.GATEWAY.fetch("http://gateway.invalid/fixture-counts", {
            headers: { "plak-gateway-key": "offline-line-gateway" } })).json();
        const expect = { attempt: ATTEMPT };
        let n = 0;
        const turn = async (text, cut) => {
            const command = "cmd-" + (++n);
            if (cut) await stub().testCut(cut);
            const reply = await tree.send(key, command, expect, submit(id, command, text));
            check(applied(reply) === "accepted", "accepted " + command, reply);
            const facts = await waitFor("terminal " + command, async () => {
                await probe();
                const facts = await tree.facts();
                return terminals(facts, command).length > 0 && facts;
            }, 60_000);
            let last;
            await waitFor("settled " + command, async () => {
                last = await probe();
                return last.state.turn === null;
            }).catch(async error => {
                const facts = factsOf(await tree.facts()).slice(-12);
                throw new Error(error.message + " " + JSON.stringify({ last, counts: await counts(),
                    fake: await fake.report(), facts }));
            });
            check(terminals(await tree.facts(), command).length === 1, "one terminal for " + command);
            return terminals(facts, command)[0];
        };
        const executions = async command => (await fake.report()).executions.filter(run => run === command).length;

        await fake.start();
        // Through the local relay the 5 MB answer below outlasts the
        // fixture's 2 s owner lease; a real runner grants 300 s.
        await fake.lease(60_000);
        check(applied(await tree.send(key, "create", {}, create(id, operation)))?.line === id, "create");
        await waitFor("created", async () => (await probe()).state.created);

        // The first configure binds once, unowned, to freeze the runner's
        // descriptor and read its AGENTS.md and skills; nothing is journaled.
        // Opening the session then reads the line's jobs as its owner.
        await turn("hello");
        let report = await fake.report();
        const configured = await stub().testState();
        check(configured.runner.descriptor && configured.runner.sources?.length === 2, "runner facts frozen",
            configured.runner);
        check(report.binds.length === 1 && report.journal.length === 0
            && report.sources.length > 0 && report.sources.every(read => read.owner === null),
        "the sources were read unkeyed and ownerless", report);
        check(report.fenced.every(read => read.verb === "jobs.snapshot") && report.transfers.length <= 1,
            "the open read only its jobs", report);
        const skillNotices = (await tree.facts()).filter(body => JSON.stringify(body).includes('"notices":'));
        check(skillNotices.length === 1 && JSON.stringify(skillNotices[0]).includes("front matter is not closed"),
            "the malformed skill was told to the tree once", skillNotices);
        check((await counts()).prompts.length > 0, "the turn ran");
        // A plain turn after it has no runner work: the line does not bind again.
        await turn("hello again first");
        check((await fake.report()).binds.length === 1, "no bind without runner work", await fake.report());

        // One bash call: bound as `<key>:<generation>`, transferred, answered and acknowledged.
        const first = await turn(bash("echo one"));
        check(JSON.stringify(first.outcome).includes("complet"), "tool turn", first);
        report = await fake.report();
        const { hostInstance } = await stub().testState();
        check(report.binds.at(-1) === hostInstance && hostInstance.startsWith(key + ":"), "host instance bind", report);
        check(await executions("echo one") === 1, "ran once", report);
        check((await counts()).toolResults.at(-1)?.includes("out:echo one"), "tool result reached the model", await counts());
        check(report.journal.every(entry => entry.acked), "answers acknowledged", report);

        // A call over the relay leg's queue and an answer over the channel's
        // inbox: an edit writes back a 700 KB file whole, also across a
        // reset after it was sent, and a command prints 2.5 MB, also across
        // a reset after its start was answered. The `images` stage writes a
        // 3 MB PNG, a call over one SQL value.
        const MB = 700_000;
        for (const [n, cut] of [[1, undefined], [2, "runner_answered"]]) {
            await fake.arm("large_output");
            const printed = await turn(bash("echo large " + n), cut);
            check(JSON.stringify(printed.outcome).includes("complet"), "large output turn " + n, printed.outcome);
            check(await executions("echo large " + n) === 1, "the large command ran once " + n,
                await executions("echo large " + n));
            // The whole answer reaches the tool; the agent then withholds
            // 2.5 MB from the model's context.
            check((await counts()).toolResults.at(-1)?.includes('"exit_code":0'), "the large output completed " + n,
                (await counts()).toolResults.at(-1)?.slice(0, 200));
            if (cut) await turn("after the large output " + n);
        }
        await fake.lease(LEASE_MS);
        for (const [n, cut] of [[1, undefined], [2, "runner_sent"]]) {
            const path = "large-" + n + ".txt";
            await fake.seed(path, "needle " + n + "\n", MB);
            const edited = await turn("call:edit " + JSON.stringify({ path,
                old_text: "needle " + n, new_text: "pinned " + n }), cut);
            check(JSON.stringify(edited.outcome).includes("complet"), "large edit turn " + n, edited.outcome);
            const file = await fake.file(path);
            check(file.size === MB && file.head.startsWith("pinned " + n) && file.writes === 1,
                "the large file was written once " + n, { file, result: (await counts()).toolResults.at(-1) });
            // A reset's late answer reaches the next turn as a steer.
            if (cut) await turn("after the large edit " + n);
        }

        // Cut before the runner accepts the job: the replay is not seen and nothing runs.
        await fake.arm("drop_before_accept");
        await turn(bash("echo never"));
        report = await fake.report();
        check(await executions("echo never") === 0 && report.notSeen >= 1, "no run before accept", report);

        // Cut after accept, before the answer: the replay returns the retained result.
        await fake.arm("drop_after_accept");
        await turn(bash("echo kept"));
        check(await executions("echo kept") === 1, "retained after accept", await fake.report());
        check((await counts()).toolResults.at(-1)?.includes("out:echo kept"), "retained outcome returned");

        // Reset after the answer is recorded, before it is acknowledged.
        await turn(bash("echo answered"), "runner_answered");
        check(await executions("echo answered") === 1, "no rerun after the answer", await fake.report());
        await waitFor("successor acknowledged", async () =>
            (await fake.report()).journal.every(entry => entry.acked));

        // Reset after the call is sent: no rerun; the successor re-adopts because it has runner work.
        const before = (await fake.report()).binds.length;
        await turn(bash("echo reset"), "runner_sent");
        report = await fake.report();
        check(await executions("echo reset") === 1, "no rerun on reset", report);
        check(report.binds.length > before, "successor bound for its runner work", report);
        const { hostInstance: successor } = await stub().testState();
        check(successor !== hostInstance && report.transfers.some(t => t.instance === successor),
            "successor re-adopted by transfer", report);

        // A reset without runner work only reads the line's jobs as it
        // reopens: nothing is journaled or run again.
        const quiet = await fake.report();
        await turn("hello again", "before_start");
        report = await fake.report();
        check(report.binds.length <= quiet.binds.length + 1 && report.journal.length === quiet.journal.length
            && report.executions.length === quiet.executions.length
            && report.fenced.slice(quiet.fenced.length).every(read => read.verb === "jobs.snapshot"),
        "no runner work without a tool call", report);

        // Tampered runner records close the channel; the call is replayed on a fresh channel.
        const closed = (await fake.report()).closed;
        await fake.arm("tamper");
        await turn(bash("echo tamper"));
        report = await fake.report();
        check(report.closed > closed, "tamper closed the channel", report);
        check(await executions("echo tamper") <= 1, "tamper never reran", report);

        // A runner that ignores the relay window fails its channel cleanly.
        const before2 = (await fake.report()).closed;
        await fake.arm("flood");
        await turn(bash("echo flood"));
        report = await fake.report();
        check(report.closed > before2, "backpressure failed the channel", report);
        check(await executions("echo flood") <= 1, "backpressure never reran", report);
        const state = await stub().testState();
        check(state.runner.calls.every(call => call.answered || call.call === undefined), "journal settled", state.runner);
        console.log("runner link passed: " + JSON.stringify({ executions: report.executions.length,
            binds: report.binds.length, transfers: report.transfers.length, closed: report.closed }));
    },
};

// A runner call's record is committed before its request leaves the Line:
// the fake runner, on receiving the request, resets the Line that sent it
// and reads the call's record in the successor instead of answering. The
// record is there, unanswered, so the successor looks the call up and never
// runs it again. Under workerd the reset is in-process: this proves the ordering
// against an object reset, not against a process crash or power loss.
export const durable_send = {
    async test(_ctrl, env) {
        initSync({ module: wasm });
        const operation = "tree:t1:durable:create";
        const id = line_for_operation(operation);
        const key = "line:" + id;
        const tree = env.TREE.getByName("tree:t1");
        const fake = env.FAKE_RUNNER.getByName("machine");
        const stub = () => env.LINE.getByName(key);
        const state = async () => {
            try { return (await stub().testState()).state; } catch { return {}; }
        };
        const executions = async command => (await fake.report()).executions.filter(run => run === command).length;

        await fake.start();
        check(applied(await tree.send(key, "create", {}, create(id, operation)))?.line === id, "create");
        await waitFor("created", async () => (await state()).created);

        await fake.resetOnAccept(key);
        const command = "durable-cmd";
        check(applied(await tree.send(key, command, { attempt: ATTEMPT }, submit(id, command, bash("echo durable"))))
            === "accepted", command);
        await waitFor("terminal " + command, async () => terminals(await tree.facts(), command).length > 0, 60_000);
        await waitFor("settled " + command, async () => (await state()).turn === null);

        const report = await fake.report();
        const [reset] = report.resets;
        check(report.resets.length === 1 && reset.call.verb === "process.start", "the call reset its line", report.resets);
        check(reset.kept !== null && reset.kept !== undefined && reset.error === undefined,
            "the line's record of the call was committed before the runner saw it", reset);
        check(reset.kept.runner === "fake-runner-instance" && reset.kept.answered === 0,
            "the record names this runner and has no answer yet", reset);
        check(await executions("echo durable") === 1, "the call ran once across the reset", report.executions);
        check(terminals(await tree.facts(), command).length === 1, "one terminal for " + command);
        console.log("runner durable send passed: " + JSON.stringify(reset));
    },
};

// image_gen on the OpenAI route writes the gateway's 3 MB PNG through the
// real relay as one keyed mutation, over one SQL value and the relay leg's
// queue: journaled whole and written once, also across a reset after the
// write was sent.
export const images = {
    async test(_ctrl, env) {
        initSync({ module: wasm });
        const operation = "tree:t1:image:create";
        const id = line_for_operation(operation);
        const key = "line:" + id;
        const tree = env.TREE.getByName("tree:t1");
        const fake = env.FAKE_RUNNER.getByName("machine");
        const stub = () => env.LINE.getByName(key);
        const counts = async () => (await env.GATEWAY.fetch("http://gateway.invalid/fixture-counts", {
            headers: { "plak-gateway-key": "offline-line-gateway" } })).json();
        await fake.start();
        // The 6 MB write can outlast the fixture's 2 s owner lease.
        await fake.lease(60_000);
        const created = create(id, operation);
        created.template = "tools_openai";
        Object.assign(created.node, { account: "openai", tuple_id: "gpt-5.6-luna", effort: "low" });
        check(applied(await tree.send(key, "create", {}, created))?.line === id, "image line created");
        await waitFor("created", async () => {
            try { return (await stub().testState()).state.created; } catch { return false; }
        });
        for (const [n, cut] of [[1, undefined], [2, "runner_sent"]]) {
            if (cut) await stub().testCut(cut);
            const command = "img-cmd-" + n;
            const path = "fox-" + n + ".png";
            check(applied(await tree.send(key, command, { attempt: ATTEMPT }, submit(id, command,
                "call:image_gen " + JSON.stringify({ prompt: "a red fox", path })))) === "accepted", command);
            const [terminal] = await waitFor("terminal " + command, async () => {
                const found = terminals(await tree.facts(), command);
                return found.length > 0 && found;
            }, 60_000).catch(async error => {
                const { images, prompts, toolResults } = await counts();
                throw new Error(error.message + " " + JSON.stringify({ images, prompts: prompts.slice(-2),
                    result: toolResults.at(-1)?.slice(0, 300) }));
            });
            check(JSON.stringify(terminal.outcome).includes("complet"), "image turn " + n, terminal.outcome);
            const image = await fake.file(path);
            const result = (await counts()).toolResults.at(-1);
            check(image.size === 3_000_000 && image.head.startsWith("\ufffdPNG") && image.writes === 1,
                "the image was written once " + n, { image, result });
            check(result?.includes("bytes=3000000"), "image_gen reported the write " + n, result);
            // A reset's late answer reaches the next turn as a steer.
            if (cut) {
                const after = "img-after-" + n;
                check(applied(await tree.send(key, after, { attempt: ATTEMPT }, submit(id, after, "after " + n)))
                    === "accepted", after);
                await waitFor("terminal " + after, async () => terminals(await tree.facts(), after).length > 0, 60_000);
            }
        }
        // Three large writes requested in one round: each 6 MB call waits
        // for the channel to take it and all complete.
        const command = "img-cmd-3";
        const paths = ["fox-3a.png", "fox-3b.png", "fox-3c.png"];
        check(applied(await tree.send(key, command, { attempt: ATTEMPT }, submit(id, command,
            "calls:" + JSON.stringify(paths.map(path => ["image_gen", { prompt: "a red fox", path }]))))) === "accepted",
        command);
        const [terminal] = await waitFor("terminal " + command, async () => {
            const found = terminals(await tree.facts(), command);
            return found.length > 0 && found;
        }, 120_000);
        check(JSON.stringify(terminal.outcome).includes("complet"), "three image turn", terminal.outcome);
        const results = (await counts()).toolResults.slice(-3);
        for (const path of paths) {
            const image = await fake.file(path);
            check(image.size === 3_000_000 && image.writes === 1, "the image was written once " + path,
                { image, results });
        }
        check(results.length === 3 && results.every(result => result.includes("bytes=3000000")),
            "image_gen reported each write", results);
        check((await counts()).images === 5, "one image request per call", (await counts()).images);
        // The OpenAI route's `bash` runs on the runner from a Responses round
        // that carries a family artifact, and the round still commits.
        const shell = "img-shell";
        check(applied(await tree.send(key, shell, { attempt: ATTEMPT }, submit(id, shell,
            "call:bash " + JSON.stringify({ command: "rm fox-1.png" })))) === "accepted", shell);
        const [shellTerminal] = await waitFor("terminal " + shell, async () => {
            const found = terminals(await tree.facts(), shell);
            return found.length > 0 && found;
        }, 60_000);
        check(JSON.stringify(shellTerminal.outcome).includes("complet"), "bash turn", shellTerminal.outcome);
        check((await counts()).toolResults.at(-1)?.includes("out:rm fox-1.png"), "bash ran on the runner",
            (await counts()).toolResults.at(-1));
        console.log("runner images passed");
    },
};

// A promoted job's whole life on a hosted line: the Pi coding tools read,
// edit and run in the foreground; a background command is promoted; the line
// is evicted and its owner lease lapses; the job watch alarm finds the
// terminal and wakes a turn that acknowledges it; and the user stops a job
// through Home, which publishes it as a session process.
export const jobs = {
    async test(_ctrl, env) {
        initSync({ module: wasm });
        const treeId = "00000000-0000-4000-8000-0000000000f1";
        const session = "00000000-0000-4000-8000-0000000000f2";
        const operation = "tree:" + treeId + ":root:create";
        const id = line_for_operation(operation);
        const key = "line:" + id;
        // The driver sends as `tree:t1`, where the line delivers its facts;
        // Home reads the session's own tree.
        const tree = env.TREE.getByName("tree:t1");
        const scripted = env.TREE.getByName("tree:" + treeId);
        const fake = env.FAKE_RUNNER.getByName("machine");
        const home = env.PAIR_HOME.getByName("home");
        const stub = () => env.LINE.getByName(key);
        const probe = async () => {
            try { return await stub().testState(); } catch { return { state: {}, runner: { calls: [] } }; }
        };
        const counts = async () => (await env.GATEWAY.fetch("http://gateway.invalid/fixture-counts", {
            headers: { "plak-gateway-key": "offline-line-gateway" } })).json();
        const allTerminals = async () => factsOf(await tree.facts()).filter(fact => fact.turn_terminal);
        let n = 0;
        const turn = async text => {
            const command = "job-cmd-" + (++n);
            const reply = await tree.send(key, command, { attempt: ATTEMPT }, submit(id, command, text));
            check(applied(reply) === "accepted", "accepted " + command, reply);
            await waitFor("terminal " + command, async () => {
                await probe();
                return terminals(await tree.facts(), command).length > 0;
            }, 60_000).catch(async error => {
                throw new Error(error.message + " " + JSON.stringify({ fake: await fake.report(),
                    line: await probe(), counts: await counts(), facts: factsOf(await tree.facts()).slice(-8) }));
            });
            await waitFor("settled " + command, async () => (await probe()).state.turn === null).catch(async error => {
                throw new Error(error.message + " " + JSON.stringify({ fake: await fake.report(), counts: await counts() }));
            });
            return terminals(await tree.facts(), command)[0];
        };
        const result = async () => (await counts()).toolResults.at(-1) ?? "";
        const exp = Math.floor(Date.now() / 1000) + 600;
        const owner = { principal: "pair-owner", exp };
        const member = { principal: "member@example.invalid", exp };
        const body = value => new Response(JSON.stringify(value)).body;

        await fake.start();
        const template = { account: "openai", model: "gpt-5.6-luna", effort: "low", composition: "direct",
            protocol: "auto", description: "Root coder", max_tier: "mutate", tools: [], spawns: [], may_adopt: false,
            delegation: "explicit", requires_native_mint: false, show_model: false };
        check((await home.admin(owner, { kind: "putSettings", expectedRevision: "0" }, body({ revision: 1,
            default_profile: { root: "coder", working_set: [] }, profiles: {}, templates: { coder: template },
            prompts: { variant: "parity" }, principals: [member.principal], subagents: true, max_model_rounds: 16,
            compaction_enabled: false, tools: { web_search_max_uses: 1, web_search_allowed_domains: [],
                web_search_blocked_domains: [], x_search_allowed_handles: [] } }))).status === 204, "home settings");
        // Home reads the session's processes from the paired runner itself.
        check((await home.admin(owner, { kind: "pair", runner: "fake" },
            body({ relay: env.RELAY_URL, runner_key: env.FAKE_RUNNER_PUBLIC }))).status === 200, "paired");
        check((await home.projectDirectory({ proto: 1, stream: { src: "tree:" + treeId, dst: "home" }, revision: 1,
            body: { session, busy: false, runner: { name: "fake", runner_id: MACHINE, workspace_root: LINE_ROOT,
                workspace_cwd: LINE_ROOT } } })).kind === "applied", "the session's directory row");
        // The fake tree keeps its view in memory only: script it again
        // before each Home read, since a long idle may recreate it.
        const script = () => scripted.script({
            topology: { tree_id: treeId, nodes: [{ agent_id: treeId, parent_agent_id: null }] }, lines: { root: key } });
        await script();
        check(applied(await tree.send(key, "create", {}, create(id, operation)))?.line === id, "create");
        await waitFor("created", async () => (await probe()).state.created).catch(async error => {
            let line;
            try { line = await stub().testState(); } catch (cause) { line = String(cause); }
            throw new Error(error.message + " " + JSON.stringify({ line, fake: await fake.report() }));
        });

        // `read` and `edit` reach the runner as a fenced read and a keyed mutation.
        await turn("call:read " + JSON.stringify({ path: "notes.txt" }));
        check((await result()).includes("needle here"), "read returned the file", await result());
        await turn("call:edit " + JSON.stringify({ path: "notes.txt",
            old_text: "needle here", new_text: "needle patched" }));
        let report = await fake.report();
        check(report.files["notes.txt"].includes("needle patched"), "edit patched the file",
            { files: report.files, result: await result() });
        check(report.fenced.some(read => read.verb === "workspace.read" && read.class === "effect_call"),
            "a read under the call's key is owner-fenced", report.fenced);
        let state = await stub().testState();
        check(state.runner.calls.some(call => call.verb === "workspace.mutate" && call.acked)
            && !state.runner.calls.some(call => call.verb === "workspace.read"),
        "only the mutation is journaled", state.runner.calls);

        // A foreground command runs to its end inside the call; nothing is promoted.
        await turn(bash("echo fg"));
        check((await result()).includes("out:echo fg"), "foreground output", await result());
        check((await fake.report()).processes.every(process => !process.promoted), "nothing promoted");

        // A background start is promoted; the turn settles with it running,
        // which arms the job watch.
        const started = await turn(bash("sleep 3", true));
        report = await fake.report();
        const job = report.processes.find(process => process.command === "sleep 3");
        check(job?.promoted && job.running, "promoted job", { processes: report.processes, started,
            counts: await counts(), controls: report.controls, fenced: report.fenced.slice(-6) });
        state = await stub().testState();
        check(state.runner.watched.includes(job.number) && state.runner.watch_ms === 5_000, "job watch armed",
            state.runner);
        check((await stub().testAlarm()) !== null, "the watch is a durable alarm");

        // The line is evicted between the promotion and the terminal, and its
        // owner lease lapses: the runner keeps the job.
        await stub().testEvict().catch(() => {});
        await waitFor("lease lapse", async () => (await fake.report()).lines[0]?.adopted === false, 20_000);
        report = await fake.report();
        check(report.processes.find(process => process.number === job.number)?.promoted, "job kept", report);
        // workerd's test abort can drop a pending alarm, which an eviction
        // keeps; admitting the line again rebuilds it from the durable timer.
        state = await probe();
        check(state.runner.watched.includes(job.number), "the watch survived the eviction", state.runner);

        // The alarm reads the terminal and wakes a turn, which carries the
        // job's notice and acknowledges it once committed.
        const woken = (await allTerminals()).length;
        await waitFor("job ack", async () => (await fake.report()).acks.includes(job.number), 60_000).catch(async error => {
            throw new Error(error.message + " " + JSON.stringify({ fake: await fake.report(), line: await probe(),
                counts: await counts() }));
        });
        report = await fake.report();
        check(report.terminals.some(read => read.numbers.includes(job.number)), "JobTerminals named the job", report);
        await waitFor("a wake turn's terminal", async () => {
            await probe();
            return (await allTerminals()).length > woken;
        });
        const after = await counts();
        const at = after.prompts.findIndex(text => text?.includes("Background processes finished"));
        check(at >= 0, "the wake turn's prompt", after.prompts.slice(-3));
        const notice = after.notices[at];
        check(notice.includes(`id="p${job.number}"`) && notice.includes("command: sleep 3"),
            "the wake turn carries the job's notice", notice);
        console.log("jobs: wake notice " + JSON.stringify(notice).slice(0, 600));
        await waitFor("wake settled", async () => (await probe()).state.turn === null);
        state = await stub().testState();
        check(!state.runner.watched.includes(job.number) && state.runner.woken.includes(job.number),
            "the watch let go of the woken job", state.runner);

        // The user stops one running job through Home: the Line sends a
        // journaled `process.stop` with the user's reason and a 2-second grace.
        // The stop comes well after the turn's idle release and the lease it
        // would have let lapse: a line whose job runs keeps its channel and
        // renews, so the stop reaches the runner from the job's holder.
        await turn(bash("serve", true));
        report = await fake.report();
        const served = report.processes.find(process => process.command === "serve" && process.running);
        check(served?.promoted, "a second promoted job", report.processes);
        await new Promise(resolve => setTimeout(resolve, 3 * LEASE_MS));
        await script();
        const processes = await (await home.sessionRead(member, session, "processes", body({}))).json();
        const view = processes.processes?.find(process => process.id === id + ":p" + served.number);
        check(view?.status === "running" && view.owner === "root", "the job is a session process", processes);
        const stop = await home.stopProcesses(member, { tree_id: treeId, agent: null, id: id + ":p" + served.number,
            interrupt: false });
        check(stop.kind === "accepted", "Home routed the stop to the Line", stop);
        report = await fake.report();
        check(report.controls.some(control => control.verb === "process.stop" && control.reason === "user"
            && control.grace === 2_000 && control.control.startsWith("user-stop:")), "a user stop", report.controls);
        check(report.processes.find(process => process.number === served.number)?.stopped === "user", "stopped",
            report.processes);
        state = await stub().testState();
        check(state.runner.calls.some(call => call.verb === "process.stop" && call.acked), "journaled", state.runner);

        // Every job at once is one `jobs.stop`; another line's process is refused.
        await turn(bash("serve", true));
        await script();
        check((await home.stopProcesses(member, { tree_id: treeId, agent: null, id: null })).kind === "accepted",
            "stop every job");
        report = await fake.report();
        check(report.controls.some(control => control.verb === "jobs.stop" && control.reason === "user"),
            "a jobs.stop", report.controls);
        check(report.processes.every(process => !process.running), "nothing runs", report.processes);
        // With no job left, the line's wake turn settles and the line lets
        // its channel and lease go.
        await waitFor("release once no job runs", async () => (await fake.report()).lines[0]?.adopted === false,
            60_000).catch(async error => {
            throw new Error(error.message + " " + JSON.stringify({ line: await probe(), fake: await fake.report() }));
        });
        check((await home.stopProcesses(member, { tree_id: treeId, agent: null,
            id: "00000000-0000-4000-8000-0000000000e9:p1" })).kind === "unknown_node", "another line's process");
        console.log("jobs passed: " + JSON.stringify({ acks: report.acks, controls: report.controls.length,
            processes: report.processes.length }));
    },
};

// A settled root line stays warm for its window: a follow-up turn finds its
// session open in the same activation, while the line gives its runner
// channel back 2 s after each turn as any line does, and the next turn binds
// again and adopts its owner from the same instance after the lease lapsed.
// Once the window ends the line releases its activation and holds no timer
// or alarm. A spawned child releases at once, whatever its window.
export const warm = {
    async test(_ctrl, env) {
        initSync({ module: wasm });
        const tree = env.TREE.getByName("tree:t1");
        const fake = env.FAKE_RUNNER.getByName("machine");
        const generation = instance => BigInt(instance.slice(instance.lastIndexOf(":") + 1));
        const configured = (facts, command) => facts.find(body => body.kind === "facts" && body.timing
            && body.records.some(record => record.facts.some(fact => fact.turn_terminal?.command_id === command)))
            ?.timing.marks.find(mark => mark.phase === "configured")?.detail;
        const open = async (name, parent = null) => {
            const operation = "tree:t1:" + name + ":create";
            const id = line_for_operation(operation);
            const key = "line:" + id;
            const stub = () => env.LINE.getByName(key);
            await stub().testWarm(60_000);
            const created = create(id, operation);
            if (parent) Object.assign(created.node, { agent_id: name, parent_agent_id: parent, depth: 1 });
            check(applied(await tree.send(key, "create", {}, created))?.line === id, name + " create");
            await waitFor(name + " created", async () => (await stub().testState()).state.created);
            let n = 0;
            // Runs one turn to its settlement and answers its `configured` detail.
            const turn = async text => {
                const command = name + "-" + (++n);
                check(applied(await tree.send(key, command, { attempt: ATTEMPT }, submit(id, command, text)))
                    === "accepted", "accepted " + command);
                const [ended] = await waitFor("terminal " + command, async () => {
                    const found = terminals(await tree.facts(), command);
                    return found.length > 0 && found;
                }, 60_000);
                check(JSON.stringify(ended.outcome).includes("complet"), command + " completed", ended);
                await waitFor("settled " + command, async () => (await stub().testState()).state.turn === null);
                return configured(await tree.facts(), command);
            };
            // The line holds no runner owner and the runner serves it no channel.
            const unbound = () => waitFor(name + " channel released", async () =>
                (await stub().testState()).runner.owner === null && (await fake.report()).channels === 0, 10_000);
            return { stub, turn, unbound };
        };
        await fake.start();

        const root = await open("warm");
        const setups = [await root.turn(bash("echo warm one"))];
        const { hostInstance } = await root.stub().testState();
        await root.unbound();
        await waitFor("lease lapsed", async () => (await fake.report()).lines.every(line => !line.adopted));
        check(await root.stub().testActive(), "the settled root holds its session in memory");

        // The next turn binds again as the same instance, which re-adopts its owner.
        const binds = (await fake.report()).binds.length;
        setups.push(await root.turn(bash("echo warm two")));
        const report = await fake.report();
        check(setups[1] === "warm" && report.executions.filter(run => run === "echo warm two").length === 1,
            "the warm tool turn ran once", { setups, report });
        check(report.binds.length === binds + 1 && report.binds.at(-1) === hostInstance
            && report.transfers.at(-1).instance === hostInstance
            && (await root.stub().testState()).hostInstance === hostInstance,
        "the same activation bound and adopted its owner again", report);
        await root.unbound();
        // A turn without runner work is warm too, and gives its channel back.
        setups.push(await root.turn("hello warm"));
        check(setups[2] === "warm", "a warm turn without runner work", setups);
        await root.unbound();
        // The turn's drive keepalive fires once more; the warm activation takes it.
        await waitFor("keepalive taken", async () => await root.stub().testAlarm() === null, 30_000);
        check(await root.stub().testActive() && (await root.stub().testState()).hostInstance === hostInstance,
            "the keepalive found the warm activation");

        // The window ends: the activation goes, with every timer and the alarm.
        await root.stub().testWarm(1_500);
        // Any call restarts the window, now at its new length.
        await root.stub().testState();
        const since = Date.now();
        await waitFor("warm window ended", async () => !(await root.stub().testActive()), 10_000);
        const held = Date.now() - since;
        check(held >= 1_000 && await root.stub().testQuiet() && await root.stub().testAlarm() === null,
            "the root released once its window ended, with no timer or alarm", { held });
        setups.push(await root.turn("after the window"));
        check(/^tools=\d+ms settings=\d+ms route=\d+ms open=\d+ms$/.test(setups[3])
            && generation((await root.stub().testState()).hostInstance) > generation(hostInstance),
        "the next turn opens the session in a new activation", setups);

        // A child releases as soon as its runner channel does.
        const child = await open("warm-child", "root");
        const childSetup = await child.turn("hello child");
        await waitFor("child released within its window", async () => !(await child.stub().testActive()), 15_000);
        console.log("runner warm passed: " + JSON.stringify({ setups, child: childSetup, held,
            binds: report.binds.length, transfers: report.transfers.length }));
    },
};

// The owner pairs the fake runner through the real Home and relay, unpairs
// it once no session placed on it is busy, and pairs its rotated key.
export const pairing = {
    async test(_ctrl, env) {
        const home = env.PAIR_HOME.getByName("home");
        const fake = env.FAKE_RUNNER.getByName("machine");
        const owner = { principal: "pair-owner", exp: Math.floor(Date.now() / 1000) + 300 };
        const relay = env.RELAY_URL;
        const admin = (kind, runner, body) => home.admin(owner, { kind, runner },
            body === undefined ? null : new Response(JSON.stringify(body)).body);
        const pair = async runner_key => {
            const reply = await admin("pair", "fake", { relay, runner_key });
            return { status: reply.status, body: reply.status === 200 ? await reply.json() : await reply.text() };
        };
        const project = (revision, busy) => home.projectDirectory({ proto: 1,
            stream: { src: "tree:00000000-0000-4000-8000-0000000000b1", dst: "home" }, revision,
            body: { session: "on-fake", runner: { name: "fake", runner_id: "fake-runner" }, busy } });
        await fake.start();

        const first = await pair(env.FAKE_RUNNER_PUBLIC);
        check(first.status === 200 && first.body.pin.runner_key === env.FAKE_RUNNER_PUBLIC
            && first.body.pin.machine === MACHINE, "paired the runner's first key", first);
        await fake.rekey();
        const stale = await pair(env.FAKE_RUNNER_PUBLIC_2);
        check(stale.status === 409, "a rotated key needs an unpair first", stale);

        check((await project(1, true)).kind === "applied", "a busy session on the runner");
        check((await admin("unpair", "fake")).status === 409, "unpair waits for the busy session");
        check((await project(2, false)).kind === "applied", "the session went idle");
        check((await admin("unpair", "fake")).status === 204, "unpaired");
        check((await admin("unpair", "fake")).status === 404, "a second unpair finds no pin");

        const second = await pair(env.FAKE_RUNNER_PUBLIC_2);
        check(second.status === 200 && second.body.pin.runner_key === env.FAKE_RUNNER_PUBLIC_2,
            "re-paired with the rotated key", second);
        console.log("runner pairing passed: pair, unpair and re-pair with a new key");
    },
};

// The workspace picker's read through the real Home and relay: an allowlisted
// principal lists a paired runner's directories, a runner that cannot list
// degrades to an empty listing, and the roots it named reach runner status.
export const dirs = {
    async test(_ctrl, env) {
        const home = env.PAIR_HOME.getByName("home");
        const fake = env.FAKE_RUNNER.getByName("machine");
        const exp = Math.floor(Date.now() / 1000) + 300;
        const owner = { principal: "pair-owner", exp };
        const member = { principal: "member@example.invalid", exp };
        const template = { account: "openai", model: "gpt-5.6-luna", effort: "low", composition: "direct",
            protocol: "auto", description: "Root coder", max_tier: "mutate", tools: [], spawns: [], may_adopt: false,
            delegation: "explicit", requires_native_mint: false, show_model: false };
        const settings = { revision: 1, default_profile: { root: "coder", working_set: [] }, profiles: {},
            templates: { coder: template }, prompts: { variant: "parity" }, principals: [member.principal],
            subagents: true, max_model_rounds: 16, compaction_enabled: false,
            tools: { web_search_max_uses: 1, web_search_allowed_domains: [], web_search_blocked_domains: [],
                x_search_allowed_handles: [] } };
        const body = value => new Response(typeof value === "string" ? value : JSON.stringify(value)).body;
        const put = await home.admin(owner, { kind: "putSettings", expectedRevision: "0" }, body(settings));
        check(put.status === 204, "settings pushed", put.status);
        const list = async (request = {}, name = "fake", identity = member) => {
            const reply = await home.runnerDirectories(identity, name, body(request));
            return reply instanceof Response
                ? { status: reply.status, body: reply.status === 200 ? await reply.json() : await reply.text() } : reply;
        };
        const empty = { runner: "fake", roots: [], entries: [], truncated: false };
        const same = (actual, expected) => JSON.stringify(actual) === JSON.stringify(expected);
        await fake.start();

        check((await list({}, "fake", { principal: "stranger@example.invalid", exp })).kind === "refused",
            "a directory listing needs the Home allowlist");
        check((await list({}, "fake", { ...member, exp: 0 })).kind === "refused", "an expired principal is refused");
        const unpaired = await list();
        check(unpaired.status === 404 && unpaired.body === "", "a runner this home has not paired", unpaired);
        const pair = await home.admin(owner, { kind: "pair", runner: "fake" },
            body({ relay: env.RELAY_URL, runner_key: env.FAKE_RUNNER_PUBLIC }));
        check(pair.status === 200, "paired", pair.status);
        // The load's sample time is the relay's clock.
        const status = async () => (await (await home.runnersStatus(member)).json()).runners
            .map(row => ({ ...row, load: row.load && { ...row.load, sampled_at: 0 } }));
        const load = { ...LOAD, sampled_at: 0 };
        check(same(await status(), [{ name: "fake", runner_id: MACHINE, online: true, channels: 0, channel_cap: 32, load, roots: null }]),
            "an unlisted runner's roots are unknown", await status());

        // The machine's readings: the relay's last report, then live ones over
        // one channel for as long as someone asks.
        const machines = async () => (await home.machines(member)).json();
        const machine = async name => {
            const reply = await home.machine(member, name);
            return reply.status === 200 ? reply.json() : reply.status;
        };
        check((await home.machines({ principal: "stranger@example.invalid", exp })).kind === "refused",
            "readings need the Home allowlist");
        check(await machine("absent") === 404, "a machine this home has not paired");
        const channels = async () => (await status())[0].channels;
        const listedMachine = JSON.parse(await home.historyTool({ tool: "list_machines", arguments: {} })).ok.machines[0];
        check(listedMachine.machine === "fake" && listedMachine.state === "free" && listedMachine.cpu_busy_percent === 12.5
            && listedMachine.memory_free_gib === null && await channels() === 0, "the tool watches nothing", listedMachine);
        let seen = (await machines()).machines[0];
        check(seen.name === "fake" && seen.online && !seen.live && seen.readings.cpu_percent === 12.5
            && seen.readings.temperature_c === null && seen.readings.memory_used === null
            && seen.readings.state.reason === "Little CPU use in the last hour, no sessions working",
        "the last report of once a minute", seen);
        for (let n = 0; n < 60 && !seen.live; n++) {
            await new Promise(resolve => setTimeout(resolve, 50));
            seen = await machine("fake");
        }
        check(seen.live && seen.readings.cpu_percent === 80 && seen.detail.processes[0].name === "cargo"
            && seen.detail.processes[0].plak.session === null, "live readings with detail", seen);
        check(await channels() === 1 && !("detail" in (await machines()).machines[0]), "one channel for every view");
        for (let n = 0; n < 150 && await channels() > 0; n++) await new Promise(resolve => setTimeout(resolve, 100));
        check(await channels() === 0, "the channel closes once nobody asks");

        // A runner without the capability is bound, asked nothing, and degrades.
        const before = (await fake.report()).binds.length;
        const old = await list({ query: "plak" });
        let report = await fake.report();
        check(old.status === 200 && same(old.body, { ...empty, unsupported: true }),
            "a runner that does not advertise the listing", old);
        check(report.binds.length === before + 1 && report.binds.at(-1).startsWith("home:")
            && report.directories.length === 0, "an older runner is sent no listing request", report);
        // One that advertises it and then refuses the verb degrades the same way.
        await fake.advertise(["workspace-verbs", "workspace-directories"]);
        const refusing = await list();
        check(same(refusing.body, { ...empty, unsupported: true }) && (await fake.report()).directories.length === 1,
            "a runner that refuses the verb", refusing);
        check(same(await status(), [{ name: "fake", runner_id: MACHINE, online: true, channels: 0, channel_cap: 32, load, roots: null }]),
            "an unsupported listing records no roots");

        const entries = [
            { path: "/work/dev/plak", name: "plak", root: "/work", is_git: true, is_jj: true },
            { path: "/work/dev/plak-clients", name: "plak-clients", root: "/work", is_git: true, is_jj: false },
            { path: "/srv/notes", name: "notes", root: "/srv", is_git: false, is_jj: false },
        ];
        await fake.script({ Ok: { roots: ["/work", "/srv"], truncated: true, entries: [...entries,
            { path: "/elsewhere/escape", name: "escape", root: "/work", is_git: false, is_jj: false }] } });
        const listed = await list({ query: "plak", prefix: "/work/dev" });
        check(listed.status === 200 && same(listed.body,
            { runner: "fake", roots: ["/work", "/srv"], entries, truncated: true }),
        "the runner's listing, without the entry outside its roots", listed);
        report = await fake.report();
        const sent = report.directories.at(-1);
        const asked = ({ query, prefix, ...rest }) => JSON.stringify([query, prefix, Object.keys(rest)]);
        check(asked(sent.payload) === '["plak","/work/dev",[]]' && sent.owner === null && sent.replay === false
            && sent.age === null && sent.instance.startsWith("home:") && sent.instance === report.binds.at(-1),
        "one unkeyed ownerless read on the listing's own bind", sent);
        check(new Set(report.binds).size === report.binds.length, "each listing binds as its own host instance", report);
        check(report.transfers.length === 0 && report.journal.length === 0 && report.lines.length === 0,
            "a listing transfers no owner and journals nothing", report);
        check(same((await list()).body.entries, entries)
            && asked((await fake.report()).directories.at(-1).payload) === "[null,null,[]]",
        "an empty body lists every root");
        check(same(await status(),
            [{ name: "fake", runner_id: MACHINE, online: true, channels: 0, channel_cap: 32, load, roots: ["/work", "/srv"] }]),
        "runner status carries the roots the listing named", await status());

        await fake.script({ Err: { kind: "not_canonical", canonical: "/work/real" } });
        const refused = await list({ prefix: "/work/alias" });
        check(refused.status === 200 && same(refused.body, { ...empty, refused: "not_canonical" }),
            "a refused prefix passes on only its reason", refused);
        await fake.script({ Ok: { roots: ["/work"], entries: [], truncated: false, extra: 1 } });
        check(same((await list()).body, { ...empty, unavailable: true }), "a malformed listing is not passed on");
        check(same((await status())[0].roots, ["/work", "/srv"]), "a failed listing keeps the last roots");

        // A body outside its bounds is refused before anything is sent.
        const bound = (await fake.report()).binds.length;
        for (const invalid of [{ query: 7 }, { prefix: "relative" }, { depth: 9 }, { query: "q".repeat(257) }, [],
            "not json", JSON.stringify({ query: "x".repeat(17 * 1024) })]) {
            const bad = await list(invalid);
            check(bad.status === 400 && bad.body === "", "a listing body outside its bounds", { invalid, bad });
        }
        check((await fake.report()).binds.length === bound, "a refused body opens no channel");

        // A runner that no longer proves the pinned key is unavailable, not an error.
        await fake.rekey();
        const gone = await list();
        check(gone.status === 200 && same(gone.body, { ...empty, unavailable: true }), "a runner that fails its pin", gone);

        // Unpairing forgets the roots: a new pairing starts unknown.
        check((await home.admin(owner, { kind: "unpair", runner: "fake" }, null)).status === 204, "unpaired");
        check((await list()).status === 404 && same(await status(), []), "an unpaired runner lists nothing");
        const again = await home.admin(owner, { kind: "pair", runner: "fake" },
            body({ relay: env.RELAY_URL, runner_key: env.FAKE_RUNNER_PUBLIC_2 }));
        check(again.status === 200 && (await status())[0].roots === null, "a new pairing has no known roots",
            await status());
        console.log("runner directories passed: " + JSON.stringify(listed.body));
    },
};

// The session-scoped workspace and process reads through the real Home and
// relay: Home resolves the runner and workspace from the session's directory
// row, pins every request to them, and the browser names only relative paths.
export const sessions = {
    async test(_ctrl, env) {
        const home = env.PAIR_HOME.getByName("home");
        const fake = env.FAKE_RUNNER.getByName("machine");
        const exp = Math.floor(Date.now() / 1000) + 300;
        const owner = { principal: "pair-owner", exp };
        const member = { principal: "member@example.invalid", exp };
        const template = { account: "openai", model: "gpt-5.6-luna", effort: "low", composition: "direct",
            protocol: "auto", description: "Root coder", max_tier: "mutate", tools: [], spawns: [], may_adopt: false,
            delegation: "explicit", requires_native_mint: false, show_model: false };
        const settings = { revision: 1, default_profile: { root: "coder", working_set: [] }, profiles: {},
            templates: { coder: template }, prompts: { variant: "parity" }, principals: [member.principal],
            subagents: true, max_model_rounds: 16, compaction_enabled: false,
            tools: { web_search_max_uses: 1, web_search_allowed_domains: [], web_search_blocked_domains: [],
                x_search_allowed_handles: [] } };
        const body = value => new Response(typeof value === "string" ? value : JSON.stringify(value)).body;
        check((await home.admin(owner, { kind: "putSettings", expectedRevision: "0" }, body(settings))).status === 204,
            "settings pushed");
        await fake.start();
        check((await home.admin(owner, { kind: "pair", runner: "fake" },
            body({ relay: env.RELAY_URL, runner_key: env.FAKE_RUNNER_PUBLIC }))).status === 200, "paired");

        const tree = "00000000-0000-4000-8000-0000000000c1";
        const session = "00000000-0000-4000-8000-0000000000d1";
        const rootLine = "00000000-0000-4000-8000-0000000000e1";
        const childLine = "00000000-0000-4000-8000-0000000000e2";
        check((await home.projectDirectory({ proto: 1, stream: { src: "tree:" + tree, dst: "home" }, revision: 1,
            body: { session, busy: false, runner: { name: "fake", runner_id: MACHINE, workspace_root: WORK,
                workspace_cwd: WORK } } })).kind === "applied", "the session's directory row");
        await env.TREE.getByName("tree:" + tree).script({
            topology: { tree_id: tree, nodes: [{ agent_id: tree, parent_agent_id: null },
                { agent_id: "c1", parent_agent_id: tree }] },
            lines: { root: "line:" + rootLine, c1: "line:" + childLine },
        });

        const read = async (route, request, identity = member, id = session) => {
            const reply = await home.sessionRead(identity, id, route, body(request));
            return reply instanceof Response ? { status: reply.status, body: await reply.json() } : reply;
        };
        const sent = async () => (await fake.report()).reads;
        const b64 = text => Uint8Array.from(atob(text), char => char.charCodeAt(0));

        check((await read("files/list", { path: "." }, { principal: "stranger@example.invalid", exp })).kind
            === "refused", "a session read needs the Home allowlist");
        const unknown = await read("files/list", { path: "." }, member, "00000000-0000-4000-8000-0000000000ff");
        check(unknown.status === 404 && unknown.body.error === "unknown_session", "an unknown session", unknown);

        const listed = await read("files/list", { path: "." });
        check(listed.status === 200 && JSON.stringify(listed.body.entries.map(e => [e.path, e.kind, e.size ?? null]))
            === JSON.stringify([["README.md", "file", 23], ["src", "directory", null], ["big.bin", "file", 300_000]])
            && listed.body.summary.skipped_binary === 1,
        "one level of the session workspace", listed);
        let last = (await sent()).at(-1);
        check(last.verb === "repository.query" && last.payload.root === WORK && last.payload.cwd === WORK
            && last.payload.request.root === "" && last.payload.request.list_depth === 1 && last.owner === null
            && last.replay === false && last.age === null && last.deadline === 10_000
            && last.instance.startsWith("home:"), "one unkeyed read pinned to the session root", last);

        // Two pages of one revision; a third against a changed file is refused.
        const first = await read("files/read", { path: "big.bin", offset: 0, max_bytes: 262_144 });
        check(first.status === 200 && first.body.size === 300_000 && first.body.revision.byte_len === 300_000
            && first.body.offset === 0 && first.body.next === 262_144 && b64(first.body.bytes_b64).length === 262_144
            && first.body.revision.digest.startsWith("sha256:v1:"), "the first page", { ...first.body, bytes_b64: 0 });
        const second = await read("files/read", { path: "./big.bin", offset: 262_144, max_bytes: 262_144,
            expected: first.body.revision });
        check(second.status === 200 && canonical(second.body.revision) === canonical(first.body.revision)
            && second.body.next === null && b64(second.body.bytes_b64).length === 300_000 - 262_144,
        "the last page echoes the first page's revision", { ...second.body, bytes_b64: 0 });
        check(canonical((await sent()).at(-1).payload.request.expected) === canonical(content(workFiles["big.bin"])),
            "the browser's revision reaches the runner in its own digest form");
        const stale = await read("files/read", { path: "big.bin", offset: 4, max_bytes: 10,
            expected: { byte_len: 300_000, digest: "sha256:v1:" + "0".repeat(64) } });
        check(stale.status === 409 && stale.body.error === "content_changed", "a changed file", stale);
        const missing = await read("files/read", { path: "gone.txt", offset: 0, max_bytes: 10 });
        check(missing.status === 404 && missing.body.error === "not_found", "a missing file", missing);

        // Refused here, before anything is sent.
        const before = (await sent()).length;
        for (const [route, request, status, error] of [
            ["files/read", { path: "big.bin", offset: 0, max_bytes: 262_145 }, 400, "invalid_request"],
            ["files/read", { path: ".git/config", offset: 0, max_bytes: 10 }, 422, "protected_path"],
            ["files/list", { path: "src/.jj" }, 422, "protected_path"],
            ["files/list", { path: "../etc" }, 400, "invalid_path"],
            ["files/list", { path: "/etc" }, 400, "invalid_path"],
            ["files/list", { path: ".", runner: "fake" }, 400, "invalid_request"],
            ["files/search", { path: ".", literal: "x".repeat(1025) }, 400, "invalid_request"],
            ["files/list", { path: ".", node: "c9" }, 404, "unknown_node"],
        ]) {
            const refused = await read(route, request);
            check(refused.status === status && refused.body.error === error, "refused " + JSON.stringify(request), refused);
        }
        check((await sent()).length === before, "a refused read sends nothing");

        const found = await read("files/search", { path: ".", literal: "NEEDLE", match_case: false, node: "c1" });
        check(found.status === 200 && JSON.stringify(found.body.matches.map(hit => [hit.path, hit.line, hit.column,
            decoder.decode(b64(hit.bytes_b64))])) === JSON.stringify([["README.md", 2, 10, "find the needle"],
            ["src/lib.rs", 1, 8, "pub fn needle() {}"]]), "a child's search of the session workspace", found);
        check((await sent()).at(-1).payload.request.match_case === "ascii_insensitive", "case folding asked");

        const status = await read("changes/status", {});
        check(status.status === 200 && status.body.base === "work tree vs HEAD" && status.body.git_view === true
            && status.body.truncated === false && canonical(status.body.entries) === canonical(CHANGES)
            && (await sent()).at(-1).deadline === 15_000, "the changes status", status);
        const echo = { repository: { ...status.body.repository, workspace: "/etc" },
            observation: status.body.observation, entry: status.body.entries[0] };
        const diff = await read("changes/diff", echo);
        check(diff.status === 200 && diff.body.binary === false && decoder.decode(b64(diff.body.bytes_b64)) === PATCH,
            "a diff of the echoed entry", diff);
        check((await sent()).at(-1).payload.request.repository.workspace === WORK,
            "a diff is pinned to the session root, not the echoed workspace");
        const moved = await read("changes/diff", { ...echo, observation: { ...OBSERVATION, index: "9".repeat(64) } });
        check(moved.status === 409 && moved.body.error === "conflict", "a moved repository", moved);

        const job = (number, command) => ({ number, command, started_at: { seconds: 1_700_000_000, nanoseconds: 0 },
            owner: "driver", elapsed_ms: 10, status: { status: "running" }, output: "out", session_id: "00".repeat(16),
            owner_generation: 1 });
        const lineOf = (line, jobs) => ({ host_id: env.HOME_ID, line, owner: null, adopted: true, foreground: false,
            jobs: { instance: "fake-runner-instance", jobs } });
        await fake.scriptLines([lineOf(rootLine, [job(1, "npm run dev")]), lineOf(childLine, [job(1, "cargo test")]),
            lineOf("00000000-0000-4000-8000-0000000000e9", [job(1, "another session")])]);
        const all = await read("processes", {});
        check(all.status === 200 && JSON.stringify(all.body.processes.map(p => [p.id, p.owner, p.command, p.status]))
            === JSON.stringify([[rootLine + ":p1", "root", "npm run dev", "running"],
                [childLine + ":p1", "c1", "cargo test", "running"]]), "the session's processes only", all);
        const child = await read("processes", { node: "c1" });
        check(child.status === 200 && child.body.processes.length === 1 && child.body.processes[0].owner === "c1",
            "one child's processes", child);
        check((await read("processes", { node: "c9" })).status === 404, "an unknown child's processes");
        const report = await fake.report();
        check(report.transfers.length === 0 && report.journal.length === 0, "reads transfer no owner, journal nothing",
            report);

        // A stop is routed to the owning Line; an uncreated Line has no
        // runner owner to stop under, so it refuses.
        const stop = await home.stopProcesses(member, { tree_id: tree, agent: "c1", id: childLine + ":p1",
            interrupt: false });
        check(stop.kind === "refused" || stop.kind === "unknown", "a stop reaches the Line", stop);
        check((await home.stopProcesses(member, { tree_id: tree, agent: "c1", id: rootLine + ":p1" })).kind
            === "unknown_node", "a child stops only its own processes");

        // A session created on another machine than the one its runner name
        // is now paired to reads nothing from the new machine.
        const earlier = "00000000-0000-4000-8000-0000000000d2";
        check((await home.projectDirectory({ proto: 1, stream: { src: "tree:00000000-0000-4000-8000-0000000000c2",
            dst: "home" }, revision: 1, body: { session: earlier, busy: false, runner: { name: "fake",
                runner_id: "an-earlier-machine", workspace_root: WORK, workspace_cwd: WORK } } })).kind
            === "applied", "a session on the alias's earlier machine");
        const asked = (await sent()).length;
        const refusedRead = await read("files/read", { path: "README.md" }, member, earlier);
        check(refusedRead.status === 503 && refusedRead.body.error === "runner_unavailable",
            "a re-paired alias does not serve an older session", refusedRead);
        check((await sent()).length === asked, "the new machine was never asked");
        console.log("session reads passed: " + (await sent()).length + " runner reads");
    },
};

// A Pi-route line's Code Mode cells on its runner. Each cell runs two
// commands through the route's `bash`; the line resets after the first is
// sent, and a `wait` in a later turn finishes the cell, each command having
// run once under its own derived call id. In the `forgotten` variant the
// line's journal has dropped the first call's settled row and the runner
// has forgotten its key before the `wait`: the restored cell may only look
// the call up, so it learns the outcome is unknown and nothing runs again.
const CELLS_ON_RUNNER = {
    js: { template: "cells", exec: "exec", wait: "wait", running: "Script running",
        source: (one, two) => ({ yield_time_ms: 10_000, code: [
            `const one = await tools.bash({ command: "${one}" });`,
            `const two = await tools.bash({ command: "${two}" });`,
            "text(`one ${one.output}`); text(`two ${two.output}`);",
        ].join("\n") }) },
    py: { template: "cells_py", exec: "exec", wait: "wait", running: "Python cell running",
        source: (one, two) => ({ yield_time_ms: 10_000, code: [
            `one = await bash(command="${one}")`,
            `two = await bash({"command": "${two}"})`,
            "print('one', one)", "print('two', two)",
        ].join("\n") }) },
};

/** A runner line of `template` on `model` and the turns it is driven by. */
async function runnerLine(env, label, template, model = "vendor/model-wide", node = {}) {
    const tree = env.TREE.getByName("tree:t1");
    const fake = env.FAKE_RUNNER.getByName("machine");
    const counts = async () => (await env.GATEWAY.fetch("http://gateway.invalid/fixture-counts", {
        headers: { "plak-gateway-key": "offline-line-gateway" } })).json();
    const executions = async command => (await fake.report()).executions.filter(run => run === command).length;
    await fake.start();
    await fake.lease(60_000);
    const operation = `tree:t1:cells-runner-${label}:create`;
    const id = line_for_operation(operation);
    const key = "line:" + id;
    const stub = () => env.LINE.getByName(key);
    const probe = async () => {
        try { return await stub().testState(); } catch { return { state: {}, runner: { calls: [] } }; }
    };
    let n = 0;
    const turn = async (text, cut) => {
        const command = `cells-${label}-cmd-` + (++n);
        if (cut) await stub().testCut(cut);
        const reply = await tree.send(key, command, { attempt: ATTEMPT }, submit(id, command, text));
        check(applied(reply) === "accepted", "accepted " + command, reply);
        await waitFor("terminal " + command, async () => {
            await probe();
            return terminals(await tree.facts(), command).length > 0;
        }, 60_000).catch(async error => {
            throw new Error(error.message + " " + JSON.stringify({ fake: await fake.report(),
                line: await probe(), counts: await counts(), facts: factsOf(await tree.facts()).slice(-8) }));
        });
        await waitFor("settled " + command, async () => (await probe()).state.turn === null);
        return (await counts()).toolResults.at(-1) ?? "";
    };
    const created = create(id, operation, template, model);
    Object.assign(created.node, node);
    check(applied(await tree.send(key, "create", {}, created))?.line === id, label + " create");
    await waitFor(label + " created", async () => (await probe()).state.created);
    await turn("hello");
    return { stub, probe, turn, fake, counts, executions };
}

/** The process starts the line journaled, by derived call id. */
const starts = async line => (await line.probe()).runner.calls.filter(call => call.verb === "process.start");

const cellsOnRunner = (label, { forgotten = false } = {}) => ({
    async test(_ctrl, env) {
        initSync({ module: wasm });
        const { template, exec, wait, running, source } = CELLS_ON_RUNNER[label];
        const name = label + (forgotten ? "-forgotten" : "");
        const line = await runnerLine(env, name, template);
        const { stub, turn, fake, counts, executions } = line;
        const [one, two] = [`echo ${name} cell one`, `echo ${name} cell two`];

        await turn(`call:${exec} ` + JSON.stringify(source(one, two)), "runner_sent");
        const cells = (await stub().testCells()).map(row => row.call);
        const cell = cells.find(call => call.startsWith("cell:"))?.slice(5);
        check(cell !== undefined && cells.includes(`sent:${cell}:1`) && !cells.includes(`sent:${cell}:2`),
            name + ": the cell was kept with its first call sent", cells);
        check(await executions(one) === 1 && await executions(two) === 0,
            name + ": only the first command ran before the reset", (await fake.report()).executions);

        // Recovery finalized the first call as unknown; its late answer
        // reaches the next turn as a steer that names the nested call.
        await turn("after the reset");
        const steer = (await counts()).prompts.findLast(text => text.includes("The runner has since answered"));
        check(steer?.includes("process.start") && steer.includes("a1b2c3d4e5f60718"),
            name + ": the late answer was steered", (await counts()).prompts.slice(-3));
        if (forgotten) {
            check(await stub().testPruneSettledRunnerCalls() === 1, name + ": the settled row was pruned",
                await starts(line));
            await fake.forgetKeys();
            const result = await turn(`call:${wait} ` + JSON.stringify({ cell_id: cell, yield_time_ms: 20_000 }));
            check(result.includes("outcome is unknown") && !result.includes("two "),
                name + ": the restored cell learned the first call's outcome is unknown", result);
            check(await executions(one) === 1 && await executions(two) === 0,
                name + ": no command ran again", (await fake.report()).executions);
            console.log(`code mode runner ${name} passed: ` + JSON.stringify({ cell, result }));
            return;
        }
        let result = "";
        for (let waits = 0; waits < 5 && !result.includes("two "); waits++) {
            result = await turn(`call:${wait} ` + JSON.stringify({ cell_id: cell, yield_time_ms: 20_000 }));
            check(result.startsWith(running) || result.includes("two "), name + ": wait", result);
        }
        check(result.includes("one ") && result.includes(`out:${one}`) && result.includes(`out:${two}`),
            name + ": the restored cell got both answers", (await counts()).toolResults.slice(-3));
        check(await executions(one) === 1 && await executions(two) === 1,
            name + ": each command ran once", (await fake.report()).executions);
        const started = await starts(line);
        check(started.length === 2 && new Set(started.map(call => call.call)).size === 2
            && started.every(call => call.answered), name + ": two journal rows under two derived call ids",
            started);
        // A Python session keeps the globals a finished cell left.
        check((await stub().testCells()).every(row => row.call === "index" || row.call === "state:python"),
            name + ": the finished cell left storage", await stub().testCells());
        console.log(`code mode runner ${name} passed: ` + JSON.stringify({ cell, starts: started, result }));
    },
});

// A Codex-route line on `plakous-default` over a `code_mode_only` row
// presents only JavaScript Code Mode's `exec` and `wait`, `exec` as a
// custom tool on raw source under the Lark grammar. Its `exec` cell runs two
// commands on the runner through `bash`; the line resets while the first
// is out, and a `wait` in a later turn finishes the cell with both answers,
// each run once under its own derived call id.
export const codemode_runner_codex = {
    async test(_ctrl, env) {
        initSync({ module: wasm });
        const name = "codex";
        const line = await runnerLine(env, name, "codex_cells", "gpt-6.2-sol",
            { account: "codex", effort: "low" });
        const { stub, turn, fake, counts, executions } = line;
        const { tools, instructions } = (await counts()).codexTools.at(-1);
        check(tools.map(tool => tool.name).join() === "exec,wait", name + ": exactly exec and wait", tools);
        const [exec, wait] = tools;
        check(exec.type === "custom" && exec.format?.syntax === "lark"
            && exec.format.definition.includes("@exec:") && exec.description.startsWith("Run JavaScript.")
            && exec.description.includes("- bash: "), name + ": exec is the custom JavaScript cell tool", exec);
        check(wait.type === "function" && wait.description.startsWith("Wait on a running exec cell")
            && JSON.stringify(wait.parameters.required) === JSON.stringify(["cell_id"]),
            name + ": wait carries its text and schema", wait);
        check(instructions.includes("Your only tools are exec and wait."),
            name + ": the code-mode prompt", instructions.slice(0, 400));
        const [read, command] = ["cat notes.txt", "echo codex cell"];
        const source = [
            '// @exec: {"yield_time_ms": 10000}',
            `const notes = await tools.bash({ command: "${read}" });`,
            `const ran = await tools.bash({ command: "${command}" });`,
            "text(`read ${notes.output}`); text(`ran ${ran.output}`);",
        ].join("\n");
        await turn("custom:exec " + source, "runner_sent");
        const cells = (await stub().testCells()).map(row => row.call);
        const cell = cells.find(call => call.startsWith("cell:"))?.slice(5);
        check(cell !== undefined && cells.includes(`sent:${cell}:1`) && !cells.includes(`sent:${cell}:2`),
            name + ": the cell was kept with its first call sent", cells);
        check(await executions(read) === 1 && await executions(command) === 0,
            name + ": only the read ran before the reset", (await fake.report()).executions);
        await turn("after the reset");
        let result = "";
        for (let waits = 0; waits < 5 && !result.includes("ran "); waits++) {
            result = await turn("call:wait " + JSON.stringify({ cell_id: cell, yield_time_ms: 20_000 }));
            check(result.startsWith("Script running") || result.includes("ran "), name + ": wait", result);
        }
        check(result.includes(`read out:${read}`) && result.includes(`ran out:${command}`),
            name + ": the restored cell got both answers", (await counts()).toolResults.slice(-3));
        check(await executions(read) === 1 && await executions(command) === 1,
            name + ": each command ran once", (await fake.report()).executions);
        const started = await starts(line);
        check(started.length === 2 && new Set(started.map(call => call.call)).size === 2
            && started.every(call => call.answered), name + ": two journal rows under two derived call ids",
            started);
        console.log(`code mode runner ${name} passed: ` + JSON.stringify({ cell, starts: started, result }));
    },
};

// A `code-mode-js` line's cell calls `image_gen` and gets its text, and the image
// is written once; the cell's own `image(...)` output reaches the model, as
// the route's model takes image input. A reset while a second
// cell's write is out sends nothing again: the restored cell learns the
// call's outcome is unknown, and that image too is requested and written
// once.
export const codemode_runner_images = {
    async test(_ctrl, env) {
        initSync({ module: wasm });
        const name = "images";
        const line = await runnerLine(env, name, "cells_image", "gpt-5.6-luna",
            { account: "openai", effort: "low" });
        const { stub, turn, fake, counts } = line;
        const images = async () => (await counts()).images ?? 0;
        const dot = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        // The OpenAI route carries exec as a custom tool on raw source.
        const draw = path => "custom:exec " + [
            '// @exec: {"yield_time_ms": 10000}',
            `const drawn = await tools.image_gen({ prompt: "a red fox", path: "${path}" });`,
            "text(`drawn ${typeof drawn}: ${drawn}`);",
            `image("${dot}");`,
        ].join("\n");

        const result = await turn(draw("cell-fox-1.png"));
        check(result.includes("Script completed") && result.includes("drawn string: image_gen wrote cell-fox-1.png")
            && result.includes("bytes=3000000"), name + ": the cell got image_gen's text", result);
        check(result.includes("input_image") && result.includes(dot) && !result.includes("omitted"),
            name + ": the cell's image reached the model", result);
        const first = await fake.file("cell-fox-1.png");
        check(first.size === 3_000_000 && first.writes === 1 && await images() === 1,
            name + ": one image, written once", { first, images: await images() });

        await turn(draw("cell-fox-2.png"), "runner_sent");
        const cells = (await stub().testCells()).map(row => row.call);
        const cell = cells.find(call => call.startsWith("cell:"))?.slice(5);
        check(cell !== undefined && cells.includes(`sent:${cell}:1`), name + ": the cell was kept with its call sent",
            cells);
        await turn("after the reset");
        let waited = "";
        for (let waits = 0; waits < 5 && !waited.startsWith("Script failed"); waits++) {
            waited = await turn("call:wait " + JSON.stringify({ cell_id: cell, yield_time_ms: 20_000 }));
            check(waited.startsWith("Script running") || waited.startsWith("Script failed"), name + ": wait", waited);
        }
        check(waited.includes("image_gen call is unknown") && !waited.includes("drawn "),
            name + ": the restored cell learned the call's outcome is unknown", waited);
        const second = await waitFor(name + ": second write", async () => {
            const file = await fake.file("cell-fox-2.png");
            return file.writes > 0 && file;
        });
        check(second.size === 3_000_000 && second.writes === 1 && await images() === 2,
            name + ": the reset sent nothing again", { second, images: await images() });
        console.log(`code mode runner ${name} passed: ` + JSON.stringify({ cell, result, waited }));
    },
};

// Workspace images on the runner, read in the isolate. The 64 x 64 PNG
// passes through unchanged, the 3000-pixel-wide one is downscaled to the
// 2048-pixel edge, and both reach the model, from a direct `read` and from
// a `code-mode-js` cell's `image(await tools.read(...))`. The 9000 x 9000
// header is refused by its size before any decode, and bytes that only
// start like a PNG are refused as unsupported. A route whose model lacks
// image input refuses an image `read` and omits a cell's image. A `read`
// of the PNG on an Anthropic line is an image block in the Messages
// request.
const IMAGES = {
    "small.png": "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAIAAAAlC+aJAAAAS0lEQVR42u3PMQ0AAAwDoEqv9ErYvQQckD4XAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAYHLAB8+AWnmfUycAAAAAElFTkSuQmCC",
    "wide.png": "iVBORw0KGgoAAAANSUhEUgAAC7gAAAAoCAIAAADhFiCXAAABvElEQVR42u3aQQ0AAAjEsJOCNKQhFRuENKmCvZfqAQAAAAAAAACA9yIBAAAAAAAAAABGGQAAAAAAAAAAMMoAAAAAAAAAAIBRBgAAAAAAAAAAjDIAAAAAAAAAAGCUAQAAAAAAAAAAowwAAAAAAAAAABhlAAAAAAAAAADAKAMAAAAAAAAAgFEGAAAAAAAAAACMMgAAAAAAAAAAYJQBAAAAAAAAAACjDAAAAAAAAAAAGGUAAAAAAAAAAMAoAwAAAAAAAAAARhkAAAAAAAAAADDKAAAAAAAAAACAUQYAAAAAAAAAAKMMAAAAAAAAAAAYZQAAAAAAAAAAwCgDAAAAAAAAAABGGQAAAAAAAAAAMMoAAAAAAAAAAIBRBgAAAAAAAAAAjDIAAAAAAAAAAGCUAQAAAAAAAAAAowwAAAAAAAAAAEYZAAAAAAAAAAAwygAAAAAAAAAAgFEGAAAAAAAAAACMMgAAAAAAAAAAYJQBAAAAAAAAAACjDAAAAAAAAAAAGGUAAAAAAAAAAMAoAwAAAAAAAAAARhkAAAAAAAAAAIwyAAAAAAAAAABglAEAAAAAAAAAAKMMAAAAAAAAAADctjkCduLZx0OmAAAAAElFTkSuQmCC",
    "huge.png": "iVBORw0KGgoAAAANSUhEUgAAIygAACMoCAYAAABt1XK6AAAAC0lEQVR42mNggAAAAAgAAST8BHIAAAAASUVORK5CYII=",
    "bad.png": "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAIAAAAlC+aJBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcH",
};
export const runner_view_image = {
    async test(_ctrl, env) {
        initSync({ module: wasm });
        const name = "view-image";
        const fake = env.FAKE_RUNNER.getByName("machine");
        await fake.start();
        for (const [path, base64] of Object.entries(IMAGES)) await fake.seedBytes(path, base64);
        const view = path => "call:read " + JSON.stringify({ path });
        // The image part a Responses tool result carries, as a data URL.
        const imageOf = result => {
            try { return JSON.parse(result).find(part => part.type === "input_image")?.image_url ?? null; } catch {
                return null;
            }
        };
        const pixels = async url => {
            const bytes = Uint8Array.from(atob(url.split(",")[1]), char => char.charCodeAt(0));
            const view = new DataView(bytes.buffer);
            return [view.getUint32(16), view.getUint32(20)];
        };

        const direct = await runnerLine(env, name, "tools_openai", "gpt-5.6-luna",
            { account: "openai", effort: "low" });
        const small = await direct.turn(view("small.png"));
        check(imageOf(small) === "data:image/png;base64," + IMAGES["small.png"],
            name + ": a fitting PNG reaches the model unchanged", small);
        const wide = await direct.turn(view("wide.png"));
        const downscaled = imageOf(wide);
        check(downscaled?.startsWith("data:image/png;base64,") && downscaled !== "data:image/png;base64,"
            + IMAGES["wide.png"] && JSON.stringify(await pixels(downscaled)) === "[2048,27]",
            name + ": a wide PNG is downscaled to the edge", { wide: wide.slice(0, 200) });
        const huge = await direct.turn(view("huge.png"));
        check(huge === "image is 9000x9000 pixels and needs 309 MiB to decode, over the 60 MiB limit",
            name + ": an oversize image is refused by its size", huge);
        const bad = await direct.turn(view("bad.png"));
        check(bad === "unable to process image: invalid or unsupported image data",
            name + ": undecodable bytes are refused", bad);

        const cells = await runnerLine(env, name + "-cells", "cells_image", "gpt-5.6-luna",
            { account: "openai", effort: "low" });
        const cell = await cells.turn("custom:exec " + [
            '// @exec: {"yield_time_ms": 10000}',
            'image(await tools.read({ path: "small.png" })); text("viewed");',
        ].join("\n"));
        check(cell.includes("viewed") && cell.includes("data:image/png;base64," + IMAGES["small.png"])
            && !cell.includes("omitted"), name + ": a cell's image reaches the model", cell);

        // The fixture's Codex rows take text only.
        const text = await runnerLine(env, name + "-codex", "codex_cells", "gpt-6.2-sol",
            { account: "codex", effort: "low" });
        const omitted = await text.turn("custom:exec " + [
            'const viewed = await tools.read({ path: "small.png" }).catch(error => String(error));',
            'text("viewed " + (typeof viewed === "string" ? viewed : JSON.stringify(viewed)));',
            'image("data:image/png;base64,' + IMAGES["small.png"] + '");',
        ].join("\n"));
        check(omitted.includes("[1 image(s) omitted: this tool's result carries text only here]")
            && omitted.includes("does not accept image input") && !omitted.includes("input_image"),
            name + ": a text-only model omits the cell's image and refuses an image read", omitted);
        // A `read` of an image on an Anthropic line puts an image block in
        // the Messages request.
        const claude = await runnerLine(env, name + "-claude", "anthropic", "claude-sonnet-5",
            { account: "anthropic", effort: "low" });
        await claude.turn("call:read " + JSON.stringify({ path: "small.png" }));
        const read = (await claude.counts()).messagesToolResults.at(-1) ?? "";
        const block = (() => {
            try { return JSON.parse(read).find(part => part.type === "image") ?? null; } catch { return null; }
        })();
        check(block?.source?.type === "base64" && block.source.media_type === "image/png"
            && block.source.data === IMAGES["small.png"], name + ": an Anthropic read puts the image in the request", read);
        console.log(`runner ${name} passed: ` + JSON.stringify({ small, huge, bad, cell: cell.slice(0, 160),
            omitted: omitted.slice(0, 300), read: read.slice(0, 160) }));
    },
};

export const codemode_runner = cellsOnRunner("js");
export const codemode_runner_py = cellsOnRunner("py");
export const codemode_runner_forgotten = cellsOnRunner("js", { forgotten: true });
