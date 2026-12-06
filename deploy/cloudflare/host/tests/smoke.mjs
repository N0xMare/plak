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

export const Home = inspectable(WorkerHome);
export class Tree extends inspectable(WorkerTree) {
    tick() { return this.alarm(); }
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
            response.kind === "unsupported", name + " RPC");
        if (name === "HOME") {
            const admin = await stub.admin({ principal: "test", exp: 0 }, { kind: "getSettings" }, null);
            check(admin.kind === "unsupported", "Home admin stub");
        }
        check((await stub.admission()).generation === generation, name + " repeated admission lookup");
        const row = await stub.row();
        check(row.app === (name === "TREE" ? "plakd.tree" : name.toLowerCase()) && row.generation === generation &&
            row.revision === reply.revision, name + " persisted row");
        if (stageRevision !== undefined) await stub.stageRevision(stageRevision);
    }
}

export const initial = {
    async test(_ctrl, env) {
        check((await worker.fetch(new Request("https://host.invalid"), env)).status === 503,
            "unconfigured ingress must fail closed");
        await admitted(env, 1n, 1n);
    },
};

export const reopen = {
    async test(_ctrl, env) {
        await admitted(env, 2n, 1n, 2n);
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
        check((await topology(stub, 6, "close_agent", { agent_id: "c1" })).result.agent_ids[0] === "c1", "close receipt");
        const [, current] = await roster(stub);
        await objectStub(env.LINE, "line:" + current.line_id).advanceHead();
        await stub.tick();
        await stub.tick();
        const [, child] = await roster(stub);
        const facts = await objectStub(env.LINE, "line:" + child.line_id).facts();
        check(facts.interrupted === 1 && facts.closed === 1, "controls reached exact line");
    },
};
