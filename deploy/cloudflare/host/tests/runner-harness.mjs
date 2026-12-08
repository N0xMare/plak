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
        jobs: [], binds: [], transfers: [], renewals: [], closed: 0, mode: new Set(), notSeen: 0 };
    #primary;
    #key;

    constructor(ctx, env) {
        super(ctx, env);
        initSync({ module: wasm });
        this.version = JSON.parse(fixture_version());
        this.#key = env.FAKE_RUNNER_KEY;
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
        if (!conn.intent) {
            if (rest[0] !== 1) throw new Error("host did not declare a bind");
            conn.intent = true;
            rest = rest.subarray(1);
            this.#send(conn, { kind: "hello", version: this.version, binary_id: null, runner_id: "fake-runner",
                instance: "fake-runner-instance", boot_id: "boot", machine_id: MACHINE, descriptor: {},
                capabilities: ["workspace-verbs"], path: null, home: null, job_bound: 4 });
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
            return this.#send(conn, { kind: "lines", request_id: message.request_id, lines: this.lines() });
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
        return { executions: state.executions, binds: state.binds, transfers: state.transfers,
            renewals: state.renewals, closed: state.closed, notSeen: state.notSeen, lines: this.lines(),
            journal: [...state.journal].map(([key, entry]) => ({ key, acked: entry.acked, requests: entry.requests })) };
    }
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
