// Offline runner-link tests for the hosted Line under workerd: the Line's
// shell tool reaches `FakeRunner` through the real runner-link relay object
// over the pinned edge carrier. The fake runner speaks runner protocol v10
// from JavaScript with a keyed effect journal, owner leases and promoted
// jobs; only its carrier end is the Rust fixture. It is never reset, like a
// runner process across host resets.
import { DurableObject } from "cloudflare:workers";
import { FixtureCarrier, fixture_version, initSync, line_for_operation } from "./plakd_cloudflare.js";
import wasm from "./plakd_cloudflare_bg.wasm";

export { SettingsHome, TestLine, TreeDriver } from "./line-harness.mjs";
export { Home } from "./src/home.mjs";

const encoder = new TextEncoder();
const decoder = new TextDecoder();
const ATTEMPT = "c1-a1";
const LEASE_MS = 2_000;
const MACHINE = "fixture-machine";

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
    #state = { accepted: null, holder: null, leaseUntil: 0, journal: new Map(), executions: [],
        jobs: [], binds: [], transfers: [], renewals: [], closed: 0, mode: new Set(), notSeen: 0,
        capabilities: ["workspace-verbs"], listing: null, directories: [], reads: [], lineTable: null };
    #primary;
    #key;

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

    /** The payload that answers `workspace.directories`; `null` refuses the verb. */
    script(listing) {
        this.#state.listing = listing;
    }

    /** The line table a `lines` question answers in place of the transferred line's. */
    scriptLines(lines) {
        this.#state.lineTable = lines;
    }

    /** Later channels present the second runner key, as after a key rotation. */
    rekey() {
        this.#key = this.env.FAKE_RUNNER_KEY_2;
    }

    #admit(channel) {
        const namespace = this.env.RUNNER_LINK;
        const route = new URL(this.env.RELAY_URL).pathname;
        const [, , deployment, machine] = route.split("/");
        const stub = namespace.get(namespace.idFromName(deployment + "/" + machine));
        return stub.fetch("https://runner-link.invalid/admit", {
            headers: {
                upgrade: "websocket",
                "plak-link-admission": JSON.stringify({ role: "runner", route, generation: 1, reset: false,
                    channel, expires: Date.now() + 3_600_000, noReplace: false }),
            },
        });
    }

    async start() {
        if (this.#primary) return true;
        const response = await this.#admit(null);
        const socket = response.webSocket;
        socket.accept();
        socket.binaryType = "arraybuffer";
        socket.addEventListener("message", event => {
            if (typeof event.data === "string" && event.data.startsWith("edge-open-v2:")) {
                this.#dial(event.data.slice("edge-open-v2:".length)).catch(error => console.error("fake runner dial", error));
            }
        });
        this.#primary = socket;
        return true;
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
        if (!conn.intent) {
            if (rest[0] !== 1) throw new Error("host did not declare a bind");
            conn.intent = true;
            rest = rest.subarray(1);
            this.#send(conn, { kind: "hello", version: this.version, binary_id: null, runner_id: "fake-runner",
                instance: "fake-runner-instance", boot_id: "boot", machine_id: MACHINE, descriptor: {},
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
    #adopted() {
        const state = this.#state;
        return state.holder !== null && Date.now() < state.leaseUntil;
    }

    #held(conn) {
        return this.#state.holder === conn.bound?.host_instance && this.#adopted();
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
            const current = state.accepted;
            const heldElsewhere = current !== null && state.holder !== instance;
            if (current !== null && !(same(current, to) && !heldElsewhere)
                && (same(current, to) || !newer(to, current) || !same(from, current))) {
                return this.#send(conn, { kind: "stale_owner", request_id: null, control_id, current });
            }
            state.accepted = to;
            state.holder = instance;
            state.leaseUntil = Date.now() + LEASE_MS;
            state.transfers.push({ instance, fence: to.fence });
            return this.#send(conn, { kind: "transfer_accepted", control_id, owner_lease_ms: LEASE_MS,
                stopped: [], unpromoted: [] });
        }
        case "renew_owner_lease": {
            const renewed = this.#held(conn);
            if (renewed) state.leaseUntil = Date.now() + LEASE_MS;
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
        case "lines":
            return this.#send(conn, { kind: "lines", request_id: message.request_id,
                lines: state.lineTable ?? this.lines() });
        case "ping":
            return this.#send(conn, { kind: "pong", nonce: message.nonce });
        case "request":
            return this.#request(conn, message);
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
        // A session read: unkeyed, ownerless, answered from the fixture workspace.
        if (klass.class === "build_read" && WORKSPACE_VERBS.includes(operation.verb)) {
            state.reads.push({ instance, owner, replay, age: request.age_ms ?? null,
                deadline: request.deadline_ms, verb: operation.verb, payload: operation.payload });
            return this.#send(conn, workspaceAnswer(id, operation));
        }
        if (klass.class !== "effect_call" || !owner) throw new Error("unexpected request class");
        const refused = () => this.#send(conn, { kind: "refused", request_id: id,
            refusal: { refusal: "owner_not_transferred" } });
        const key = [owner.line, owner.generation, klass.call_id, klass.attempt_id, operation.verb].join("/");
        const holder = state.accepted?.line === owner.line ? state.holder : null;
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
        const current = state.accepted;
        const same = JSON.stringify(current) === JSON.stringify(owner);
        if (current === null || !same) {
            const newer = current !== null && owner.line === current.line && (owner.generation > current.generation
                || (owner.generation === current.generation && owner.fence > current.fence));
            if (current !== null && !newer) {
                return this.#send(conn, { kind: "stale_owner", request_id: id, control_id: null, current });
            }
            return refused();
        }
        if (!this.#adopted() || holder !== instance) return refused();
        if (state.mode.delete("drop_before_accept")) return this.#drop(conn);
        const command = operation.payload.request.arguments[1];
        state.executions.push(command);
        if (command === "promote") state.jobs.push({ line: owner.line, job: state.jobs.length + 1, promoted: true });
        const payload = { exit_code: 0, stdout: hex(encoder.encode("out:" + command)), stderr: "" };
        state.journal.set(key, { digest, payload, state: "answered", instance, requestId: id, requests: 1, acked: false });
        if (state.mode.delete("drop_after_accept")) return this.#drop(conn);
        this.#send(conn, { kind: "result", request_id: id, payload });
    }

    lines() {
        const state = this.#state;
        if (!state.accepted) return [];
        return [{ host_id: this.env.HOME_ID, line: state.accepted.line, owner: state.accepted,
            adopted: this.#adopted(),
            jobs: state.jobs.filter(job => job.line === state.accepted.line), foreground: false }];
    }

    arm(mode) {
        this.#state.mode.add(mode);
    }

    report() {
        const state = this.#state;
        return { reads: state.reads, executions: state.executions, binds: state.binds, transfers: state.transfers,
            renewals: state.renewals, closed: state.closed, notSeen: state.notSeen, lines: this.lines(),
            directories: state.directories,
            journal: [...state.journal].map(([key, entry]) => ({ key, acked: entry.acked, requests: entry.requests })) };
    }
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
    return { algorithm: "Sha256", domain: "Blob", version: 1, bytes: out };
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

function create(line, operation) {
    return {
        op: "create", line, operation_id: operation, home_id: "home-test", settings_revision: 1, seed: null,
        template: "root", runner: "fake", tools: [],
        node: { agent_id: "root", parent_agent_id: null, depth: 0, description: "", prompt: "",
            output_schema_json: "", schema_digest: "", template: null, tuple_id: "vendor/model-v1",
            account: "openrouter", effort: null, status: "running", workspace_id: "w", tier: "mutate",
            attempt_id: ATTEMPT, session_locator: null, path: "/work", branch: null, active_turn: false,
            fold_order: 0, line_id: line, epoch_no: 0,
            placement: { runner_id: "fake", workspace: { root: "/work", cwd: "/work" } },
            parent_composition: null, abandoned_turn: null },
    };
}

const applied = reply => reply.delivery?.kind === "receipt" && reply.delivery.body.settlement.kind === "applied"
    ? reply.delivery.body.settlement.body : undefined;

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
        check(applied(await tree.send(key, "create", {}, create(id, operation)))?.line === id, "create");
        await waitFor("created", async () => (await probe()).state.created);

        // A plain turn has no runner work: the line does not bind.
        await turn("hello");
        check((await fake.report()).binds.length === 0, "no bind without runner work");

        // One shell call: bound as `<key>:<generation>`, transferred, answered and acknowledged.
        const first = await turn("run: echo one");
        check(JSON.stringify(first.outcome).includes("complet"), "tool turn", first);
        let report = await fake.report();
        const { hostInstance } = await stub().testState();
        check(report.binds.at(-1) === hostInstance && hostInstance.startsWith(key + ":"), "host instance bind", report);
        check(await executions("echo one") === 1, "ran once", report);
        check((await counts()).toolResults.at(-1)?.includes("out:echo one"), "tool result reached the model", await counts());
        check(report.journal.every(entry => entry.acked), "answers acknowledged", report);

        // Cut before the runner accepts the job: the replay is not seen and nothing runs.
        await fake.arm("drop_before_accept");
        await turn("run: echo never");
        report = await fake.report();
        check(await executions("echo never") === 0 && report.notSeen >= 1, "no run before accept", report);

        // Cut after accept, before the answer: the replay returns the retained result.
        await fake.arm("drop_after_accept");
        await turn("run: echo kept");
        check(await executions("echo kept") === 1, "retained after accept", await fake.report());
        check((await counts()).toolResults.at(-1)?.includes("out:echo kept"), "retained outcome returned");

        // Reset after the answer is recorded, before it is acknowledged.
        await turn("run: echo answered", "runner_answered");
        check(await executions("echo answered") === 1, "no rerun after the answer", await fake.report());
        await waitFor("successor acknowledged", async () =>
            (await fake.report()).journal.every(entry => entry.acked));

        // Reset after the call is sent: no rerun; the successor re-adopts because it has runner work.
        const before = (await fake.report()).binds.length;
        await turn("run: echo reset", "runner_sent");
        report = await fake.report();
        check(await executions("echo reset") === 1, "no rerun on reset", report);
        check(report.binds.length > before, "successor bound for its runner work", report);
        const { hostInstance: successor } = await stub().testState();
        check(successor !== hostInstance && report.transfers.some(t => t.instance === successor),
            "successor re-adopted by transfer", report);

        // A reset without runner work does not re-adopt.
        const quiet = (await fake.report()).binds.length;
        await turn("hello again", "before_start");
        check((await fake.report()).binds.length === quiet, "no re-adoption without runner work", await fake.report());

        // Promote a job, then go idle: renewal stops, the lease lapses, the
        // line is orphaned and the promoted job is kept.
        await turn("run: promote");
        await waitFor("lease lapse", async () => (await fake.report()).lines[0]?.adopted === false, 20_000);
        report = await fake.report();
        check(report.lines[0].jobs.length === 1 && report.lines[0].jobs[0].promoted, "promoted job kept", report);

        // Tampered runner records close the channel; the call is replayed on a fresh channel.
        const closed = (await fake.report()).closed;
        await fake.arm("tamper");
        await turn("run: echo tamper");
        report = await fake.report();
        check(report.closed > closed, "tamper closed the channel", report);
        check(await executions("echo tamper") <= 1, "tamper never reran", report);

        // A runner that ignores the relay window fails its channel cleanly.
        const before2 = (await fake.report()).closed;
        await fake.arm("flood");
        await turn("run: echo flood");
        report = await fake.report();
        check(report.closed > before2, "backpressure failed the channel", report);
        check(await executions("echo flood") <= 1, "backpressure never reran", report);
        const state = await stub().testState();
        check(state.runner.calls.every(call => call.answered || call.call === undefined), "journal settled", state.runner);
        console.log("runner link passed: " + JSON.stringify({ executions: report.executions.length,
            binds: report.binds.length, transfers: report.transfers.length, closed: report.closed }));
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
        const status = async () => (await (await home.runnersStatus(member)).json()).runners;
        check(same(await status(), [{ name: "fake", runner_id: MACHINE, online: true, channels: 0, roots: null }]),
            "an unlisted runner's roots are unknown", await status());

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
        check(same(await status(), [{ name: "fake", runner_id: MACHINE, online: true, channels: 0, roots: null }]),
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
            [{ name: "fake", runner_id: MACHINE, online: true, channels: 0, roots: ["/work", "/srv"] }]),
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
            && last.replay === false && last.age === null && last.deadline === 2_000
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
            && (await sent()).at(-1).deadline === 5_000, "the changes status", status);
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

        // A stop is routed to the owning Line, which does not stop jobs yet.
        const stop = await home.stopProcesses(member, { tree_id: tree, agent: "c1", id: childLine + ":p1",
            interrupt: false });
        check(stop.kind === "not_served", "a stop reaches the Line's boundary", stop);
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
