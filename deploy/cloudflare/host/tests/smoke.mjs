import worker, {
    Home as WorkerHome, Tree as WorkerTree, Line as WorkerLine,
} from "./worker.mjs";
import { DurableObject } from "cloudflare:workers";
import { objectStub } from "./adapters.mjs";

// These fixture RPCs never ship in the Worker bundle.
function inspectable(Base) {
    return class extends Base {
        row() {
            const row = this.ctx.storage.sql.exec(
                "SELECT app, schema_revision AS revision, generation FROM cloud_admission"
            ).one();
            return {
                app: row.app,
                revision: new DataView(row.revision).getBigUint64(0),
                generation: new DataView(row.generation).getBigUint64(0),
            };
        }

        stageRevision(revision) {
            const bytes = new ArrayBuffer(8);
            new DataView(bytes).setBigUint64(0, revision);
            this.ctx.storage.transactionSync(() => {
                this.ctx.storage.sql.exec("UPDATE cloud_admission SET schema_revision = ?", bytes);
            });
        }
    };
}

export class Home extends inspectable(WorkerHome) {
    async fetch() {
        const [client, server] = Object.values(new WebSocketPair());
        check(await this.registerSocket(server, browser(), {}), "allowed socket registered");
        const [tag] = this.ctx.getTags(server);
        check(/^[a-f0-9]{64}$/.test(tag), "socket is tagged with a fixed-length digest");
        return new Response(null, { status: 101, webSocket: client });
    }

    primeRunner() {
        this.ctx.storage.transactionSync(() => this.ctx.storage.sql.exec(
            "INSERT INTO home_runner_pin VALUES(?,?,?)", "remote", pin.machine, JSON.stringify(pin),
        ));
    }

    readPin() {
        return JSON.parse(this.ctx.storage.sql.exec("SELECT pin FROM home_runner_pin").one().pin);
    }

    remember(value) { return this.ctx.storage.put("test-creation", value); }
    rememberCreation() { return this.ctx.storage.get("test-creation"); }

    pendingDeliveries() {
        return this.ctx.storage.sql.exec("SELECT count(*) AS count FROM object_protocol_outbox").one().count;
    }

    alarmDeadline() { return this.ctx.storage.getAlarm(); }
}

export class Tree extends inspectable(WorkerTree) {
    tick() { return this.alarm(); }

    async deliver(stream, batch, ack) {
        if (batch[0]?.msg_id === refusedRequestId) {
            const [frame] = batch;
            return super.deliver(stream, [{ ...frame, body: { ...frame.body, home_id: "" } }], ack);
        }
        if (batch[0]?.msg_id === malformedRequestId) {
            const replies = await super.deliver(stream, batch, ack);
            replies[0].body.settlement.body = { kind: "pending" };
            return replies;
        }
        const replies = await super.deliver(stream, batch, ack);
        if (batch[0]?.msg_id === mismatchedRequestId && !await this.ctx.storage.get("mismatched-receipt")) {
            await this.ctx.storage.put("mismatched-receipt", true);
            replies[0].body.msg_id = "not-the-request";
            return replies;
        }
        if (batch[0]?.msg_id !== request.request_id) return replies;
        // The real Tree and its inbox commit before the fixture loses the reply.
        const [frame] = batch;
        check(ack === 0 && batch.length === 1 && stream.dst.startsWith("tree:"), "creation stream");
        check(frame.proto === 1 && frame.seq === 1 && frame.msg_id === request.request_id
            && frame.body.kind === "create_tree" && frame.body.session_id !== frame.msg_id
            && frame.body.session_id !== frame.body.tree_id
            && stream.dst === "tree:" + frame.body.tree_id && frame.body.runner.runner_id === pin.machine
            && frame.body.profile.epoch.root_template === "coder",
        "creation seed and request identity");
        const previous = await this.ctx.storage.get("create");
        if (!previous) {
            check(replies[0]?.body.settlement.body.kind === "created", "real Tree committed genesis");
            await this.ctx.storage.put("create", frame);
            return [{ kind: "retry_later" }];
        }
        check(JSON.stringify(previous) === JSON.stringify(frame), "creation replay unchanged");
        return replies;
    }
}

const InspectableLine = inspectable(WorkerLine);

export class Line extends DurableObject {
    #entry;

    constructor(ctx, env) {
        super(ctx, env);
        if (!ctx.id.name?.startsWith("line:")) this.#entry = new InspectableLine(ctx, env);
    }

    admission() { return this.#entry.admission(); }
    row() { return this.#entry.row(); }
    stageRevision(revision) { return this.#entry.stageRevision(revision); }

    async deliver(stream, batch, ack) {
        if (this.#entry) return this.#entry.deliver(stream, batch, ack);
        const sql = this.ctx.storage.sql;
        return this.ctx.storage.transactionSync(() => {
            sql.exec("CREATE TABLE IF NOT EXISTS fake_receipts(seq INTEGER PRIMARY KEY, body TEXT NOT NULL)");
            sql.exec("CREATE TABLE IF NOT EXISTS fake_line(head TEXT NOT NULL, attempt TEXT, command TEXT, interrupted INTEGER DEFAULT 0, closed INTEGER DEFAULT 0)");
            return batch.map(frame => {
                const prior = [...sql.exec("SELECT body FROM fake_receipts WHERE seq=?", frame.seq)][0];
                if (prior) return JSON.parse(prior.body);
                const { body, msg_id, seq, expect } = frame;
                const line = [...sql.exec("SELECT * FROM fake_line")][0];
                let settlement;
                if (body.op === "create") {
                    check(stream.dst === "line:" + body.line && !line, "exact line create");
                    const head = body.line + "/" + body.line + "/" + checkpoint;
                    sql.exec("INSERT INTO fake_line(head,attempt) VALUES(?,?)", head, body.node.attempt_id);
                    settlement = { kind: "applied", body: { line: body.line, head, seed: body.seed } };
                } else if ((expect.line_head && expect.line_head !== line?.head) ||
                    (expect.attempt && expect.attempt !== line?.attempt)) {
                    settlement = { kind: "fenced" };
                } else {
                    if (body.op === "interrupt") {
                        check(body.turn === turn, "exact interrupt");
                        sql.exec("UPDATE fake_line SET interrupted=1");
                    } else if (body.op === "close") {
                        sql.exec("UPDATE fake_line SET closed=1");
                    } else if (!body.op) {
                        sql.exec("UPDATE fake_line SET command=?", JSON.stringify(body));
                    }
                    settlement = { kind: "applied", body: "accepted" };
                }
                const result = { kind: "receipt", body: { proto: 1, admitted_revision: 1, stream, seq, msg_id, settlement } };
                sql.exec("INSERT INTO fake_receipts VALUES(?,?)", seq, JSON.stringify(result));
                return result;
            });
        });
    }

    facts() { return this.ctx.storage.sql.exec("SELECT * FROM fake_line").one(); }
    advanceHead() { this.ctx.storage.sql.exec("UPDATE fake_line SET head=head || ':advanced'"); }
}

const stream = { src: "tree:test", dst: "line:test" };
const cases = [
    ["HOME", "smoke", stub => stub.openWire({ principal: "test", exp: 0 })],
    ["TREE", "tree:smoke", stub => stub.deliver({ src: "home", dst: "tree:smoke" }, [])],
    ["LINE", "smoke", stub => stub.deliver(stream, [])],
];

function check(condition, message) {
    if (!condition) throw new Error(message);
}

async function admitted(env, generation, revision, stageRevision) {
    for (const [name, key, rpc] of cases) {
        const stub = objectStub(env[name], key);
        const reply = await stub.admission();
        check(reply.kind === "admitted" && reply.generation === generation, name + " admission");
        check(reply.revision === revision, name + " admitted revision");
        const response = await rpc(stub);
        check(name === "TREE" ? Array.isArray(response) && response.length === 0 :
            response.kind === (name === "HOME" ? "refused" : "unsupported"), name + " RPC");
        if (name === "HOME") {
            const admin = await stub.admin({ principal: "test", exp: 0 }, { kind: "getSettings" }, null);
            check(admin.kind === "refused", "expired non-owner refused");
        }
        check((await stub.admission()).generation === generation, name + " repeated admission lookup");
        const row = await stub.row();
        check(row.app === (name === "TREE" ? "plakd.tree" : name.toLowerCase()) && row.generation === generation &&
            row.revision === reply.revision, name + " persisted row");
        if (stageRevision !== undefined) await stub.stageRevision(stageRevision);
    }
}

const identity = principal => ({ principal, exp: Math.floor(Date.now() / 1000) + 300 });
const browser = () => identity("test-browser");
const refusedRequestId = "de68993b-29f6-4b8f-9d26-bfc5d5775b27";
const malformedRequestId = "bb02163a-3b08-4239-af97-b7769bd2fedd";
const mismatchedRequestId = "9b27caee-7b0d-43f7-a51e-d5acfdbed503";
const owner = () => identity("test-owner");
const pin = { machine: "test-machine", runner_key: "runner-public", host_key: "host-public" };
const request = {
    request_id: "00000000-0000-4000-8000-000000000001",
    runner: { name: "remote", runner_id: pin.machine }, workspace: "/work",
};
const settings = principals => ({
    revision: 1, default_profile: { root: "coder", working_set: [] }, profiles: {},
    templates: { coder: {
        account: "openai-api", model: "example-model", composition: "direct", protocol: "auto",
        description: "Root", max_tier: "mutate", tools: [], spawns: [], may_adopt: false,
        delegation: "explicit", requires_native_mint: false, show_model: false,
    } },
    prompts: { variant: "parity" }, principals, subagents: false, max_model_rounds: 1,
    compaction_enabled: false,
    tools: {
        web_search_max_uses: 1, web_search_allowed_domains: [],
        web_search_blocked_domains: [], x_search_allowed_handles: [],
    },
});

async function homeInitial(env) {
    const home = objectStub(env.HOME, "home");
    const get = { kind: "getSettings" };
    const put = (expectedRevision, document) => home.admin(owner(), {
        kind: "putSettings", expectedRevision,
    }, new Response(JSON.stringify(document)).body);
    const empty = await home.admin(owner(), get, null);
    check(empty.status === 200 && empty.headers.get("etag") === '"0"' && await empty.json() === null,
        "unconfigured settings at initial revision");
    const first = await put("0", settings([browser().principal]));
    check(first.status === 204 && first.headers.get("etag") === '"1"', "initial settings CAS");
    check((await home.admin(browser(), get, null)).kind === "refused", "allowlisted browser is not owner");
    check((await home.admin({ principal: owner().principal, exp: 0 }, get, null)).kind === "refused",
        "expired owner refused");
    check((await home.openWire(browser())).kind === "unsupported", "allowlisted principal reaches W15 seam");
    check((await home.admin(owner(), { kind: "pair", runner: "remote" }, null)).kind === "unsupported", "pair proof stub");
    await home.primeRunner();
    check((await home.admin(owner(), { kind: "unpair", runner: "remote" }, null)).kind === "unsupported", "unpair proof stub");
    check((await home.admin(owner(), { kind: "import" }, null)).kind === "unsupported", "W21 import stub");
    const mutate = settings([browser().principal]);
    mutate.runner_pins = { remote: { ...pin, runner_key: "different-public" } };
    check((await put("1", mutate)).status === 400, "settings cannot change the runner pin");
    check((await home.readPin()).runner_key === pin.runner_key, "runner pin survived refusal");
    check((await put("0", settings([]))).status === 412, "stale settings CAS");
    const second = await put("1", settings([browser().principal, "revoked-next"]));
    check(second.status === 204 && second.headers.get("etag") === '"2"', "next settings revision");

    const projection = (revision, body) => home.projectDirectory({
        proto: 1, stream: { src: "tree:directory-test", dst: "home" }, revision, body,
    });
    check((await projection(2, { title: "new" })).kind === "applied", "directory projection applied");
    check((await projection(1, { title: "old" })).kind === "unchanged", "older directory projection ignored");
    check((await home.directory(browser())).rows[0].body.title === "new", "latest directory row retained");
    const wide = 0xffff_ffff_ffff_ffffn;
    check((await projection(wide, { title: "wide counter" })).kind === "applied"
        && (await home.directory(browser())).rows[0].revision === wide, "directory revision survives RPC exactly");

    const upgrade = await home.fetch("https://home.invalid/test-socket", {
        headers: { upgrade: "websocket" },
    });
    const socket = upgrade.webSocket;
    const close = new Promise(resolve => socket.addEventListener("close", resolve));
    socket.accept();
    check((await put("2", settings(["revoked-next"]))).status === 204, "allowlist updated");
    check((await close).code === 1008, "removed principal's socket closed");
    check((await home.openWire(browser())).kind === "refused", "removed principal cannot reopen");
    check((await put("3", settings([browser().principal]))).headers.get("etag") === '"4"', "settings revision monotonic");

    const pending = await home.newSession(browser(), request);
    check(pending.kind === "pending", "Home cannot report created without a receipt");
    const admission = await home.admission();
    await home.remember({ tree: pending.tree_id, homeId: admission.homeId });
}

export const initial = {
    async test(_ctrl, env) {
        check((await worker.fetch(new Request("https://host.invalid"), env)).status === 503,
            "unconfigured ingress must fail closed");
        await admitted(env, 1n, 1n);
        await homeInitial(env);
    },
};

export const reopen = {
    async test(_ctrl, env) {
        await admitted(env, 2n, 1n, 2n);
        const stub = objectStub(env.HOME, "home");
        const previous = await stub.rememberCreation();
        const admission = await stub.admission();
        check(admission.generation === 2n && admission.homeId === previous.homeId, "one admission, stable Home ID");
        const created = await stub.newSession(browser(), request);
        check(created.kind === "created" && created.tree_id === previous.tree && created.session_id !== request.request_id,
            "request resumed the same tree after reset");
        const replay = await stub.newSession(browser(), request);
        check(replay.kind === "created" && replay.tree_id === created.tree_id && replay.session_id === created.session_id,
            "settled request replayed both allocated IDs");
        const invalid = await stub.newSession(browser(), { ...request, request_id: "invalid" });
        check(invalid.kind === "refused" && (await stub.admission()).generation === admission.generation,
            "invalid input does not reset Home");
        const refused = { ...request, request_id: refusedRequestId };
        const refusal = await stub.newSession(browser(), refused);
        check(refusal.kind === "refused" && refusal.code === "schema_mismatch" && refusal.message === "invalid tree genesis",
            "real Tree's genesis refusal retains code and message");
        check(JSON.stringify(await stub.newSession(browser(), refused)) === JSON.stringify(refusal),
            "typed genesis refusal is replayed");
        const malformed = { ...request, request_id: malformedRequestId };
        check((await stub.newSession(browser(), malformed)).kind === "refused"
            && (await stub.newSession(browser(), malformed)).kind === "refused"
            && await stub.pendingDeliveries() === 0,
        "unexpected Applied body settles terminally without retrying");
        const tree = "tree:" + created.tree_id;
        const treeObject = objectStub(env.TREE, tree);
        await treeObject.tick(); // Bind the root Line before it can publish observations.
        const { roster: [root] } = await treeObject.attach({ node: created.tree_id, conn: "test", cursor: null });
        const line = "line:" + root.line_id;
        check(await treeObject.projectDeltas({
            proto: 1, stream: { src: line, dst: tree }, revision: 2, body: [{ text: "new delta" }],
        }), "real Tree forwarded live deltas");
        const older = await stub.projectDeltas({
            proto: 1, stream: { src: tree, dst: "home" }, revision: 1, body: { line, deltas: ["old delta"] },
        });
        const latest = await stub.liveDeltas(browser(), tree, line, 1);
        check(older.kind === "unchanged" && latest.kind === "deltas" && latest.deltas[0].text === "new delta",
            "live projection is latest-wins");
        const gap = await stub.liveDeltas(browser(), tree, line, 0);
        check(gap.kind === "snapshot_required" && gap.revision === 2,
            "lagging live cursor requires snapshot and supplies its next live cursor");
        check((await stub.projectDeltas({
            proto: 1, stream: { src: tree, dst: "home" }, revision: 3,
            body: { line, deltas: ["x".repeat(65_536)] },
        })).kind === "snapshot_required", "oversized live delta is not buffered");
        check((await stub.liveDeltas(browser(), tree, line, 2)).kind === "snapshot_required",
            "oversized latest batch cannot look like a complete stream");

        const cacheTree = "tree:lru";
        const cacheFrame = (id, revision) => ({
            proto: 1, stream: { src: cacheTree, dst: "home" }, revision,
            body: { line: "line:" + id, deltas: ["update"] },
        });
        await stub.closeLiveStream(tree, line);
        for (let id = 0; id < 64; id++) await stub.projectDeltas(cacheFrame(id, 1));
        await stub.projectDeltas(cacheFrame(0, 2));
        await stub.liveDeltas(browser(), cacheTree, "line:1", 0);
        check((await stub.projectDeltas(cacheFrame(64, 1))).kind === "applied", "LRU admits a new stream");
        check((await stub.liveDeltas(browser(), cacheTree, "line:1", 0)).kind === "snapshot_required"
            && (await stub.liveDeltas(browser(), cacheTree, "line:0", 1)).kind === "deltas",
        "only updates, not reads, refresh LRU recency");
        await stub.closeLiveStream(cacheTree, "line:0");
        check((await stub.liveDeltas(browser(), cacheTree, "line:0", 1)).kind === "snapshot_required",
            "closing a line drops its buffer");
        await stub.projectDirectory({ ...cacheFrame(64, 9), body: null });
        check((await stub.liveDeltas(browser(), cacheTree, "line:64", 0)).kind === "snapshot_required",
            "closing a tree drops remaining line buffers");

        const stop = { request_id: crypto.randomUUID(), tree_id: created.tree_id, turn: "not-the-current-turn" };
        const stopped = await stub.stopSession(browser(), stop);
        check(stopped.kind === "rejected" && stopped.code === "attempt_mismatch",
            "real Tree refused an exact-turn stop against an idle root");
        check(JSON.stringify(await stub.stopSession(browser(), stop)) === JSON.stringify(stopped),
            "the same request replays its refusal");
        check((await stub.stopSession(browser(), { ...stop, turn: "another-turn" })).kind === "refused",
            "a retry cannot retarget the stop");

        const mismatched = { ...request, request_id: mismatchedRequestId };
        const before = Date.now();
        const pending = await stub.newSession(browser(), mismatched);
        const deadline = await stub.alarmDeadline();
        check(pending.kind === "pending" && deadline !== null && deadline >= before + 2_000,
            "mismatched receipt leaves the request pending and moves its alarm forward");
        const retried = await stub.newSession(browser(), mismatched);
        check(retried.kind === "created" && retried.tree_id === pending.tree_id,
            "a matching replay settles the same creation after the bad receipt");
    },
};


export const newer = {
    async test(_ctrl, env) {
        for (const [name, key, rpc] of cases) {
            const stub = objectStub(env[name], key);
            const reply = await stub.admission();
            check(reply.kind === "retry_later" && reply.revision === reply.supportedRevision + 1n,
                name + " newer admission");
            check((await rpc(stub)).kind === "retry_later", name + " newer RPC admission");
            const row = await stub.row();
            check(row.generation === 2n && row.revision === reply.revision, name + " changed newer row");
        }
        const stub = objectStub(env.HOME, "home");
        const previous = await stub.rememberCreation();
        const admission = await stub.admission();
        const replay = await stub.newSession(browser(), request);
        check(admission.generation === 3n && replay.kind === "created" && replay.tree_id === previous.tree,
            "settled request survived another reset");
    },
};

const treeId = "00000000-0000-4000-8000-000000000201";
const checkpoint = "00000000-0000-4000-8000-000000000202";
const turn = "00000000-0000-4000-8000-000000000203";
const treeKey = "tree:" + treeId;

function treeStub(env) { return objectStub(env.TREE, treeKey); }

async function apply(stub, src, seq, body) {
    const stream = { src, dst: treeKey };
    const [reply] = await stub.deliver(stream, [{
        proto: 1, stream, seq, msg_id: src + ":" + seq, expect: {}, body,
    }], 0);
    check(reply?.kind === "receipt" && reply.body.settlement.kind === "applied", "applied tree receipt");
    return reply.body.settlement.body;
}

async function roster(stub) {
    return (await stub.attach({ node: treeId, conn: "test", cursor: null })).roster;
}

async function topology(stub, seq, name, args) {
    const [root] = await roster(stub);
    return apply(stub, "line:" + root.line_id, seq, {
        kind: "topology", call: name + ":" + seq, attempt: null, tool: { name, args },
    });
}

async function epoch() {
    const body = {
        root_template: null, root_account: "fixture", root_tuple: "test", root_effort: null,
        writer_mode: "single_lease", max_depth: 2, max_children: 4, max_nodes: 8,
        workspace_idle_seconds: 600, workspace_budget_mib: 1024,
        child_retention_days: 30, child_retention_count: 50,
        max_attempts: 16, max_agents_per_cell: 8, require_review_evidence: false,
        transient_resumes: 0, working_set: ["review"], templates_digest: "",
        root_delegation: "explicit", bind_hints: { pinnable: ["fixture"] },
        roster: { review: {
            template: "review", account: "fixture", tuple_id: "test", processing_tier: "Standard",
            description: "Review", max_tier: "read_only", may_adopt: false,
            delegation: "explicit",
            show_model: false,
        } },
    };
    const ordered = value => {
        if (Array.isArray(value)) return value.map(ordered);
        if (value !== null && typeof value === "object") {
            return Object.fromEntries(Object.keys(value).sort().map(key => [key, ordered(value[key])]));
        }
        return value;
    };
    const bytes = new TextEncoder().encode(JSON.stringify(ordered(body)));
    const hash = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
    return { ...body, digest: [...hash].map(byte => byte.toString(16).padStart(2, "0")).join("") };
}

export const treeCreate = {
    async test(_ctrl, env) {
        const stub = treeStub(env);
        const result = await apply(stub, "home", 1, {
            kind: "create_tree", home_id: "fixture-home", tree_id: treeId, session_id: treeId,
            settings_revision: 1, profile: { name: null, epoch: await epoch(), composition: "direct" },
            runner: { name: "fixture", runner_id: "fixture", workspace_root: "/repo", workspace_cwd: "/repo" },
        });
        check(result.kind === "created", "tree genesis receipt");
        await stub.tick();
    },
};

export const treeSpawn = {
    async test(_ctrl, env) {
        const stub = treeStub(env);
        check((await stub.admission()).generation > 1n, "reopened tree");
        const result = await topology(stub, 1, "spawn_agent", {
            template: "review", prompt: "review the fixture", tier: "read_only",
            output_schema_json: '{"type":"object","properties":{}}',
        });
        check(result.result.agent_id === "c1", "spawn child");
        await stub.tick();
    },
};

export const treeMail = {
    async test(_ctrl, env) {
        const stub = treeStub(env);
        check((await topology(stub, 2, "send_agent_message", {
            agent_id: "c1", message: "check the results",
        })).kind === "refused", "mail to an unreachable child must be refused");
        await stub.tick();
    },
};

export const treeWait = {
    async test(_ctrl, env) {
        const stub = treeStub(env);
        const [, child] = await roster(stub);
        const line = objectStub(env.LINE, "line:" + child.line_id);
        const { command } = await line.facts();
        await apply(stub, "line:" + child.line_id, 1, {
            kind: "facts", reads: [], records: [{
                header: {
                    seq: 1, session_id: child.line_id, branch_id: child.line_id, committed_at_ms: 1,
                    change: { advanced: { parent: checkpoint, checkpoint, revision: 1, head: "working" } },
                },
                facts: [{ command_accepted: {
                    command_id: JSON.parse(command).command.command_id, kind: { root: { origin: "user_prompt" } },
                    turn_id: turn, sequence: 1, operation_id: null,
                } }],
            }],
        });
        const [root] = await roster(stub);
        check((await apply(stub, "line:" + child.line_id, 2, {
            kind: "topology", call: "send-root", attempt: child.attempt_id,
            tool: { name: "send_agent_message", args: { agent_id: root.agent_id, message: "check the results" } },
        })).result.message_id === "m1", "mail receipt");
        check((await topology(stub, 3, "wait_agent", {
            agent_ids: ["c1"], timeout_ms: 60000,
        })).result.mail[0].message_id === "m1", "returned mail");
    },
};

export const treeInterrupt = {
    async test(_ctrl, env) {
        const stub = treeStub(env);
        check((await topology(stub, 4, "wait_agent", {
            agent_ids: ["c1"], timeout_ms: 60000,
        })).kind === "pending", "second wait parks after draining mail");
        check((await topology(stub, 5, "interrupt_agent", { agent_id: "c1" })).result.agent_ids[0] === "c1", "interrupt receipt");
        const [, child] = await roster(stub);
        await objectStub(env.LINE, "line:" + child.line_id).advanceHead();
        await stub.tick();
    },
};

export const treeClose = {
    async test(_ctrl, env) {
        const stub = treeStub(env);
        const [, current] = await roster(stub);
        const line = "line:" + current.line_id;
        const home = objectStub(env.HOME, "home");
        const frame = { proto: 1, stream: { src: line, dst: treeKey }, revision: 1, body: ["live child"] };
        check(await stub.projectDeltas(frame) && (await home.liveDeltas(browser(), treeKey, line, 0)).kind === "deltas",
            "bound child has live deltas before closure");
        check((await topology(stub, 6, "close_agent", { agent_id: "c1" })).result.agent_ids[0] === "c1", "close receipt");
        await objectStub(env.LINE, line).advanceHead();
        await stub.tick();
        await stub.tick();
        const [, child] = await roster(stub);
        const facts = await objectStub(env.LINE, "line:" + child.line_id).facts();
        check(facts.interrupted === 1 && facts.closed === 1, "controls reached exact line");
        await apply(stub, line, 3, {
            kind: "facts",
            records: [{
                header: {
                    seq: 2, session_id: child.line_id, branch_id: child.line_id, committed_at_ms: 2,
                    change: { advanced: { parent: checkpoint, checkpoint, revision: 2, head: "working" } },
                },
                facts: [{ turn_terminal: {
                    turn_id: turn, command_id: JSON.parse(facts.command).command.command_id,
                    outcome: { cancelled: { cause: "requested" } },
                    closed_exchange: true, steering_settled_unapplied: false,
                    usage: {
                        model: {
                            input_tokens: 0, output_tokens: 0, reasoning_tokens: 0,
                            cached_input_tokens: 0, cache_write_tokens: 0, cost_micros: null,
                        },
                        model_operations: 0, model_operations_reporting_usage: 0,
                        local_tool_attempts: 0, usage_reports_missing_cost: 0,
                    },
                } }],
            }],
            reads: [[{ Terminal: { branch: child.line_id, checkpoint, turn_id: turn } }, { Terminal: "Other" }]],
        });
        check((await roster(stub))[1].status === "closed", "terminal fact finishes the child's closure");
        for (let attempt = 0; attempt < 10; attempt++) {
            if ((await home.liveDeltas(browser(), treeKey, line, 0)).kind === "snapshot_required") break;
            await scheduler.wait(10);
        }
        check((await home.liveDeltas(browser(), treeKey, line, 0)).kind === "snapshot_required"
            && !await stub.projectDeltas({ ...frame, revision: 2 }),
        "Tree closure clears the child buffer and fences later deltas");
    },
};
