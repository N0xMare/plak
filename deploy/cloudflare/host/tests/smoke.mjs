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
    socketExpiry() {
        return this.ctx.storage.sql.exec(
            "SELECT deadline FROM object_protocol_timer WHERE kind='socket_expiry'",
        ).one().deadline;
    }

    socketMetadata() {
        const socket = this.ctx.getWebSockets().find(socket => socket.deserializeAttachment()?.node);
        const state = socket.deserializeAttachment();
        const tag = this.ctx.getTags(socket)[0];
        // Every saved field at the largest value Home saves: a u64 or i64
        // crosses JavaScript as a number, ids and generations as decimal
        // text, and the open agent's mark as the JSON text Rust wrote.
        const u64 = 18446744073709551615;
        const i64 = 9223372036854775807;
        const wide = "18446744073709551615";
        const hex = length => "f".repeat(length);
        const rowKey = `{"anchor":${wide},"lane":"runtime","ordinal":4294967295}`;
        const mark = `{"revision":${wide},"session":"${crypto.randomUUID()}","cursor":${wide},`
            + `"nested":${wide},"start":${rowKey},"end":${rowKey},"sealed":"${hex(32)}",`
            + `"keys":"${hex(32)}","tail":"${hex(32)}"}`;
        Object.assign(state, { principal: "p".repeat(320), exp: i64, retry: i64,
            generation: wide, checked: wide, next: u64, rateAt: i64, outputAt: i64,
            rate: 59.99999999999999, outputBytes: 8388607.999999999,
            ids: Array.from({ length: 9 }, () => [wide, wide]),
            watch: { attachment: u64, seq: u64, include_archived: true } });
        // A wait label is at most 128 UTF-16 units; control characters
        // escape to six bytes each.
        Object.assign(state.node, { agent_id: "a".repeat(128), tree_id: "t".repeat(128), line: "l".repeat(64),
            attachment: u64, seq: u64, cursor: wide, turn, terminal: turn, live: u64,
            liveStart: u64, liveBytes: Number.MAX_SAFE_INTEGER, liveOffset: 65_536, baselines: u64,
            waiting: "\u0001".repeat(128), queue: hex(64), topologyRev: u64,
            agent: { id: "a".repeat(128), mark } });
        return { tag, bytes: new TextEncoder().encode(JSON.stringify(state)).byteLength };
    }
    primeLegacySettings(text) {
        this.ctx.storage.sql.exec("UPDATE home_settings SET document=? WHERE revision=(SELECT max(revision) FROM home_settings)", text);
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

    /** Leaves each welcomed socket a connection Home cannot read. */
    breakConnections() {
        for (const socket of this.ctx.getWebSockets()) {
            const state = socket.deserializeAttachment();
            if (state?.generation) socket.serializeAttachment({ ...state, outputAt: "broken" });
        }
    }

    wireTickets() {
        return this.ctx.storage.sql.exec("SELECT count(*) AS count FROM home_wire_ticket").one().count;
    }

    uploadParts() {
        return this.ctx.storage.sql.exec("SELECT count(*) AS count FROM home_wire_upload").one().count;
    }

    historyRows(tree) {
        const sql = this.ctx.storage.sql;
        return {
            turns: sql.exec("SELECT count(*) AS count FROM home_history_turn WHERE tree=?", tree).one().count,
            fts: sql.exec("SELECT count(*) AS count FROM home_history_fts WHERE tree=?", tree).one().count,
        };
    }
}

export class Tree extends inspectable(WorkerTree) {
    #failNextSeed = false;

    tick() { return this.alarm(); }
    failNextSeed() { this.#failNextSeed = true; }

    // Home's ownership checks, counted durably. The live-cache case's lines
    // belong to no real tree.
    async hasLine(line) {
        await this.ctx.storage.put("has-line-calls", await this.hasLineCalls() + 1);
        return this.ctx.id.name === "tree:lru" || super.hasLine(line);
    }

    async hasLineCalls() { return await this.ctx.storage.get("has-line-calls") ?? 0; }

    async wireAttach(node, read) {
        const { id, seed } = JSON.parse(read);
        if (seed && this.#failNextSeed) {
            this.#failNextSeed = false;
            throw new Error("fixture live refresh failed");
        }
        if (id === "97") throw new Error("fixture attach RPC failed");
        if (id === "98") return { frames: ["x".repeat(2 * 1024 * 1024 + 1)] };
        if (id === "99") await new Promise(resolve => setTimeout(resolve, 300));
        return super.wireAttach(node, read);
    }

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
        // The admission cases use the real Line; tree cases use this fake.
        if (ctx.id.name === "line:smoke") this.#entry = new InspectableLine(ctx, env);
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
    stopProcesses(request) {
        const sql = this.ctx.storage.sql;
        sql.exec("CREATE TABLE IF NOT EXISTS fake_stops(body TEXT NOT NULL)");
        sql.exec("INSERT INTO fake_stops VALUES(?)", JSON.stringify(request));
        return { kind: "accepted" };
    }
    stops() {
        const sql = this.ctx.storage.sql;
        sql.exec("CREATE TABLE IF NOT EXISTS fake_stops(body TEXT NOT NULL)");
        return [...sql.exec("SELECT body FROM fake_stops")].map(row => JSON.parse(row.body));
    }
    commands() {
        return [...this.ctx.storage.sql.exec("SELECT body FROM fake_receipts")]
            .map(row => JSON.parse(row.body).body.msg_id);
    }
    advanceHead() { this.ctx.storage.sql.exec("UPDATE fake_line SET head=head || ':advanced'"); }

    // A queue only the refresh stage turns on; other lines answer as a
    // line without one.
    #queue() {
        const sql = this.ctx.storage.sql;
        sql.exec("CREATE TABLE IF NOT EXISTS fake_queue(body TEXT NOT NULL, seq INTEGER NOT NULL)");
        const row = [...sql.exec("SELECT body, seq FROM fake_queue")][0];
        if (!row) return null;
        return { view: JSON.parse(row.body), seq: row.seq };
    }
    holdQueue(view) {
        const sql = this.ctx.storage.sql;
        sql.exec("CREATE TABLE IF NOT EXISTS fake_queue(body TEXT NOT NULL, seq INTEGER NOT NULL)");
        sql.exec("DELETE FROM fake_queue");
        sql.exec("INSERT INTO fake_queue VALUES(?, 100)", JSON.stringify(view));
    }
    queue() {
        const held = this.#queue();
        return held && { ...held.view, mark: { generation: "2", seq: held.seq } };
    }
    closableForDelete() {
        if (this.#entry) return this.#entry.closableForDelete();
        const held = this.#queue();
        return held?.view?.paused ? held.view.items.map(item => item.id) : [];
    }
    editQueue(edit) {
        const held = this.#queue();
        if (!held) return { kind: "edited", applied: false };
        const { view, seq } = held;
        if (edit.id === "refused") return { kind: "refused" };
        this.ctx.storage.sql.exec("UPDATE fake_queue SET seq=?", seq + 1);
        return { kind: "edited", applied: edit.op === "resume" || view.items.some(item => item.id === edit.id) };
    }
}

const stream = { src: "tree:test", dst: "line:smoke" };
const cases = [
    ["HOME", "smoke", stub => stub.openWire({ principal: "test", exp: 0 })],
    ["TREE", "tree:smoke", stub => stub.deliver({ src: "home", dst: "tree:smoke" }, [])],
    ["LINE", "line:smoke", stub => stub.deliver(stream, [])],
];

function check(condition, message) {
    if (!condition) throw new Error(message);
}

// Home is at revision 7 (SQLite-only: lifecycle/usage/blobs, session history,
// aged control fences, durable wire tickets and uploads, MCP listings, runner
// roots, staged imports, redelivery failures and projects); Line is at revision
// 10 and Tree at revision 3.
const storeOffset = name => (name === "LINE" ? 9n : name === "HOME" ? 6n : 2n);

async function admitted(env, generation, baseRevision, baseStage) {
    for (const [name, key, rpc] of cases) {
        const revision = baseRevision + storeOffset(name);
        // This build already reads the next Tree revision.
        const read = name === "TREE" ? 1n : 0n;
        const stageRevision = baseStage === undefined ? undefined : baseStage + storeOffset(name) + read;
        const stub = objectStub(env[name], key);
        const reply = await stub.admission();
        check(reply.kind === "admitted" && reply.generation === generation, name + " admission");
        check(reply.revision === revision, name + " admitted revision");
        const response = await rpc(stub);
        check(name === "HOME" ? response.kind === "refused" : Array.isArray(response) && response.length === 0,
            name + " RPC");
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
    check((await home.openWire(browser())).kind === "upgrade", "allowlisted principal can open wire");
    // This deployment has a gateway key but no GATEWAY binding: fail closed.
    const unconfigured = await home.gatewayStatus(browser());
    const status = await unconfigured.json();
    check(unconfigured.status === 503 && status.gateway === "unconfigured" && Object.keys(status).length === 2
        && !JSON.stringify(status).includes("offline-smoke-placeholder"), "gateway status fails closed", status);
    check((await home.gatewayStatus(owner())).kind === "refused", "gateway status needs the Home allowlist");
    const adminGateway = await home.admin(owner(), { kind: "gatewayStatus" }, null);
    const adminGatewayBody = await adminGateway.json();
    check(adminGateway.status === 503 && adminGatewayBody.gateway === "unconfigured",
        "admin gateway status fails closed", adminGatewayBody);
    check((await home.admin(owner(), { kind: "pair", runner: "remote" }, null)).kind === "unsupported", "pair proof stub");
    check((await home.admin(owner(), { kind: "unpair", runner: "remote" }, null)).status === 404, "unpair without a pin");
    check((await home.admin(owner(), { kind: "import" }, null)).status === 404, "no import operation");
    await home.primeRunner();
    const mutate = settings([browser().principal]);
    mutate.runner_pins = { remote: { ...pin, runner_key: "different-public" } };
    check((await put("1", mutate)).status === 400, "settings cannot change the runner pin");
    check((await home.readPin()).runner_key === pin.runner_key, "runner pin survived refusal");
    check((await put("0", settings([]))).status === 412, "stale settings CAS");
    const legacy = JSON.stringify({ ...settings([browser().principal]), obsolete: true }, null, 2);
    await home.primeLegacySettings(legacy);
    const stored = await home.admin(owner(), get, null);
    check(stored.status === 200 && stored.headers.get("etag") === '"1"' && await stored.text() === legacy,
        "owner can inspect the exact obsolete document and revision before replacement");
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

    const socket = await openSocket(home);
    const client = wireClient(socket);
    client.hello();
    await client.read(frame => frame.frame === "welcome");
    const close = new Promise(resolve => socket.addEventListener("close", resolve));
    check((await put("2", settings(["revoked-next"]))).status === 204, "allowlist updated");
    check((await close).code === 1008, "removed principal's socket closed");
    check((await home.openWire(browser())).kind === "refused", "removed principal cannot reopen");
    check((await put("3", settings([browser().principal]))).headers.get("etag") === '"4"', "settings revision monotonic");

    const pending = await home.newSession(browser(), request);
    check(pending.kind === "pending", "Home cannot report created without a receipt");
    const admission = await home.admission();
    await home.remember({ tree: pending.tree_id, homeId: admission.homeId });
}

async function openSocket(home, verified = browser()) {
    const { kind, ticket } = await home.openWire(verified);
    check(kind === "upgrade", "Home issued a wire ticket");
    const url = "https://home.invalid/wire/" + ticket;
    const init = { headers: { upgrade: "websocket" } };
    const upgrade = await home.fetch(url, init);
    check(upgrade.status === 101 && upgrade.webSocket, "Home upgraded the socket");
    check((await home.fetch(url, init)).status === 403, "upgrade ticket is single-use");
    const socket = upgrade.webSocket;
    socket.accept();
    return socket;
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
        // A Line sends live text straight to Home, naming its tree.
        const live = (revision, deltas, src = line) => stub.projectDeltas({
            proto: 1, stream: { src, dst: "home" }, revision, body: { tree, deltas },
        });
        const checks = await treeObject.hasLineCalls();
        check((await live(2, [{ text: "new delta" }])).kind === "applied", "Home applied a bound line's deltas");
        const older = await live(1, ["old delta"]);
        const latest = await stub.liveDeltas(browser(), tree, line, 1);
        check(older.kind === "unchanged" && latest.kind === "deltas" && latest.deltas[0].text === "new delta",
            "live projection is latest-wins");
        const gap = await stub.liveDeltas(browser(), tree, line, 0);
        check(gap.kind === "snapshot_required" && gap.revision === 2,
            "lagging live cursor requires snapshot and supplies its next live cursor");
        check((await live(3, ["x".repeat(65_536)])).kind === "snapshot_required", "oversized live delta is not buffered");
        check((await stub.liveDeltas(browser(), tree, line, 2)).kind === "snapshot_required",
            "oversized latest batch cannot look like a complete stream");
        check(await treeObject.hasLineCalls() === checks + 1, "Home asked the Tree once for a streaming line");
        check((await live(4, ["stray"], "line:" + crypto.randomUUID())).kind === "refused"
            && await treeObject.hasLineCalls() === checks + 2, "Home refused a line its tree does not hold");
        // A turn's wait for an account slot is latest-wins in its own sequence.
        const wait = (revision, chunk) => live(revision, [{ turn: "turn-1", ...chunk }]);
        check((await wait(1, { kind: "queued", slots: "" })).kind === "applied"
            && JSON.stringify(await stub.liveWait(tree, line)) === JSON.stringify({ turn: "turn-1", slots: "" })
            && (await stub.liveDeltas(browser(), tree, line, 2)).revision === 3,
        "a wait is held apart from the line's text");
        check((await wait(1, { kind: "started" })).kind === "unchanged"
            && (await wait(2, { kind: "started" })).kind === "applied"
            && await stub.liveWait(tree, line) === null,
        "a request that went on no longer waits");

        const cacheTree = "tree:lru";
        const cacheFrame = (id, revision) => ({
            proto: 1, stream: { src: "line:" + id, dst: "home" }, revision,
            body: { tree: cacheTree, deltas: ["update"] },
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
        await stub.projectDirectory({ proto: 1, stream: { src: cacheTree, dst: "home" }, revision: 9, body: null });
        check((await stub.liveDeltas(browser(), cacheTree, "line:64", 0)).kind === "snapshot_required",
            "closing a tree drops remaining line buffers");

        const stop = { request_id: crypto.randomUUID(), tree_id: created.tree_id, turn: "not-the-current-turn" };
        const stopped = await stub.stopSession(browser(), stop);
        check(stopped.kind === "rejected" && stopped.code === "attempt_mismatch",
            "real Tree refused an exact-turn stop against an idle root");
        check(JSON.stringify(await stub.stopSession(browser(), stop)) === JSON.stringify(stopped),
            "the same request replays its refusal");
        check((await stub.stopSession(browser(), { ...stop, turn: "another-turn" })).kind === "conflict",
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
        max_depth: 2, max_children: 4, max_nodes: 8, workspace_idle_seconds: 600,
        max_attempts: 16, working_set: ["review"], root_delegation: "explicit",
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
            runner: { name: "remote", runner_id: pin.machine, workspace_root: "/repo", workspace_cwd: "/repo" },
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
            output_schema: '{"type":"object","properties":{}}',
        });
        check(result.result.agent_id === "c1", "spawn child");
        const targets = await stub.processTargets(null);
        check(targets.length === 2 && targets.every(target => target.runner_id === pin.machine && target.line_id),
            "one snapshot holds both pinned lines", targets);
        check((await stub.processTargets("c1")).length === 1, "one child target");
        await stub.tick();
    },
};

export const treeMail = {
    async test(_ctrl, env) {
        const stub = treeStub(env);
        // A parent's mail waits in its unstarted child's inbox.
        const mail = await topology(stub, 2, "message_agent", {
            agent_id: "c1", message: "check the results",
        });
        check(mail.result?.message_id === "m1" && mail.result.disposition === "queued",
            "mail to an unstarted child is queued");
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
        const wait = { agent_ids: ["c1"], timeout_ms: 60000 };
        check((await topology(stub, 3, "wait_agents", wait)).kind === "pending", "the wait parks");
        check((await apply(stub, "line:" + child.line_id, 2, {
            kind: "topology", call: "send-root", attempt: child.attempt_id,
            tool: { name: "message_agent", args: {
                agent_id: root.agent_id, message: "which results?", purpose: "question",
            } },
        })).result.message_id === "m2", "mail receipt");
        // The question ended the parked wait; its call now answers with it.
        check((await apply(stub, "line:" + root.line_id, 4, {
            kind: "topology", call: "wait_agents:3", attempt: null, tool: { name: "wait_agents", args: wait },
        })).result.mail[0].message_id === "m2", "a question ends the wait");
    },
};

export const treeInterrupt = {
    async test(_ctrl, env) {
        const stub = treeStub(env);
        check((await topology(stub, 5, "wait_agents", {
            agent_ids: ["c1"], timeout_ms: 60000,
        })).kind === "pending", "second wait parks after draining mail");
        check((await topology(stub, 6, "stop_agent", { agent_id: "c1", mode: "interrupt" })).result.agent_ids[0] === "c1", "interrupt receipt");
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
        const frame = { proto: 1, stream: { src: line, dst: "home" }, revision: 1,
            body: { tree: treeKey, deltas: ["live child"] } };
        check((await home.projectDeltas(frame)).kind === "applied"
            && (await home.liveDeltas(browser(), treeKey, line, 0)).kind === "deltas",
        "bound child has live deltas before closure");
        check((await topology(stub, 7, "stop_agent", { agent_id: "c1", mode: "close" })).result.agent_ids[0] === "c1", "close receipt");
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
            && (await home.projectDeltas({ ...frame, revision: 2 })).kind === "refused",
        "Tree closure clears the child buffer and fences later deltas");
    },
};

function wireClient(socket) {
    const frames = [];
    let wake;
    socket.addEventListener("message", event => {
        frames.push(event.data === "pong" ? "pong" : JSON.parse(event.data));
        wake?.();
    });
    socket.addEventListener("close", () => wake?.());
    return {
        socket,
        frames,
        req(id, op) { socket.send(JSON.stringify({ frame: "request", id, op })); },
        hello(proto = 14, caps = []) { socket.send(JSON.stringify({ frame: "hello", proto, binary_id: "fixture", caps })); },
        async read(predicate) {
            const end = Date.now() + 8_000;
            for (;;) {
                const at = frames.findIndex(predicate);
                if (at >= 0) return frames.splice(at, 1)[0];
                check(socket.readyState === WebSocket.OPEN && Date.now() < end, "timed out waiting for wire frame");
                await new Promise(resolve => {
                    const handle = setTimeout(resolve, end - Date.now());
                    wake = () => { clearTimeout(handle); resolve(); };
                });
                wake = null;
            }
        },
    };
}

function equal(actual, expected, description) {
    const normalize = value => Array.isArray(value) ? value.map(normalize) :
        value && typeof value === "object" ? Object.fromEntries(
            Object.keys(value).sort().map(key => [key, normalize(value[key])])) : value;
    check(JSON.stringify(normalize(actual)) === JSON.stringify(normalize(expected)), description);
}

export const wire = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        const opened = [];
        const connect = async verified => {
            const socket = await openSocket(home, verified);
            opened.push(socket);
            return socket;
        };
        try {
            await wire.exercise(env, home, connect);
        } finally {
            for (const socket of opened) if (socket.readyState === WebSocket.OPEN) socket.close(1000);
        }
    },
    async exercise(env, home, connect) {
        const native = JSON.parse(env.NATIVE_WIRE);
        const old = wireClient(await connect());
        old.hello(13);
        equal(await old.read(frame => frame.frame === "refused"), native.version_mismatch, "native version refusal");

        const client = wireClient(await connect());
        client.hello();
        const welcome = await client.read(frame => frame.frame === "welcome");
        const before = await home.admission();
        check(welcome.proto === 14 && /^[a-f0-9]{12}$/.test(welcome.binary_id) && welcome.state_key === "hosted:" + before.homeId
            && BigInt(welcome.host_generation) === before.generation, "hosted welcome identity");

        const request_id = crypto.randomUUID();
        client.req(2, { op: "new_session", ...request, request_id });
        const created = (await client.read(frame => frame.id === 2)).outcome.ok;
        const id = created?.session;
        check(created?.answer === "created" && /^[0-9a-f-]{36}$/.test(id)
            && id !== request_id && created.environment === "host", "created with a server UUID after Tree receipt");
        const node = created.node;
        const tree = objectStub(env.TREE, "tree:" + node.tree_id);
        const wireTree = "tree:" + node.tree_id;
        check((await home.indexHistory({ tree: wireTree, entries: [
            { turn_id: "wire-turn", ord: 0, role: "user", text: "remember the zebra crossing", created_at: Date.now() },
        ] })).inserted === 1, "Home indexed the session's history");
        const zebra = await historyTool(home, "sessions_search", { query: "zebra" });
        check(zebra.ok?.matches?.[0]?.session_id === id, "history search finds the live session");
        await tree.tick();
        const { roster: [root] } = await tree.attach({ node: node.agent_id, conn: "fixture", cursor: null });
        const lineKey = "line:" + root.line_id;
        const line = objectStub(env.LINE, lineKey);

        client.req(1, { op: "attach", node });
        const attached = await client.read(frame => frame.id === 1);
        equal(attached, native.attach, "native first-page attach response");
        const first = await client.read(frame => frame.frame === "snapshot");
        const attachment = attached.outcome.ok.attachment;
        const metadata = await home.socketMetadata();
        check(/^[a-f0-9]{64}$/.test(metadata.tag), "principal is tagged by digest");
        // The platform keeps at most 16,384 bytes per socket. A quarter of it
        // leaves a field that grows without a cap failing here long before
        // a socket's save could close it.
        check(metadata.bytes < 4096, "worst-case attachment stays under a quarter of the 16,384-byte limit: "
            + metadata.bytes);

        client.req(3, { op: "watch_sessions" });
        const watch = (await client.read(frame => frame.id === 3)).outcome.ok.attachment;
        const directory = await client.read(frame => frame.frame === "directory");
        check(directory.seq === 1 && directory.snapshot && directory.attachment === watch
            && directory.rows.some(row => row.session === id && row.environment === "host" && !Object.hasOwn(row, "hosted_elsewhere")),
        "wire directory snapshot");
        client.req(4, { op: "list_sessions", runner: "bad" });
        equal((await client.read(frame => frame.id === 4)).outcome.ok.rows, [], "directory filters");
        client.req(5, { op: "unwatch_sessions", attachment: watch });
        check((await client.read(frame => frame.id === 5)).outcome.ok.answer === "detached", "directory unwatch");

        const second = wireClient(await connect());
        second.hello();
        await second.read(frame => frame.frame === "welcome");
        second.req(1, { op: "attach", node, retained: first.revision });
        check((await second.read(frame => frame.id === 1)).outcome.ok.transcript.mode === "replay", "exact reconnect cursor");
        second.socket.close(1000);

        const draft = crypto.randomUUID();
        const prompt = { op: "intent", attachment, client_id: draft, blobs: [], intent: { kind: "prompt", body: { text: "hello", images: [] } } };
        client.req(6, prompt);
        check((await client.read(frame => frame.id === 6)).outcome.ok?.answer === "accepted", "durable prompt receipt");
        await client.read(frame => frame.client_id === draft && frame.observation?.kind === "draft_accepted");
        await tree.tick();
        check(JSON.parse((await line.facts()).command).command.command_id === draft, "exact Line submission identity");
        const stream = { src: lineKey, dst: "tree:" + node.tree_id };
        const fact = async (seq, facts, change, reads = []) => {
            const [reply] = await tree.deliver(stream, [{
                proto: 1, stream, seq, msg_id: lineKey + ":" + seq, expect: {},
                body: { kind: "facts", reads, records: [{
                    header: { seq, session_id: root.line_id, branch_id: root.line_id, committed_at_ms: seq, change },
                    facts,
                }] },
            }], 0);
            const settlement = reply?.body?.settlement;
            check(settlement?.kind === "applied" && settlement.body === seq,
                "Tree did not publish Line facts: " + JSON.stringify(settlement));
        };
        await fact(1, [{ session_created: { operation_id: "fixture-genesis", seeded: false } }],
            { created: { genesis: checkpoint, revision: 1, line: root.line_id, generation: 1 } });
        const advanced = (revision, head) => ({ advanced: { parent: checkpoint, checkpoint, revision, head } });
        await fact(2, [{ command_accepted: { command_id: draft, kind: { root: { origin: "user_prompt" } },
            turn_id: turn, sequence: 1, operation_id: null } }], advanced(2, "working"));
        await client.read(frame => frame.observation?.body?.turn_id === turn && frame.observation.body.phase === "admitted");
        const delta = async (counter, text) => (await home.projectDeltas({
            proto: 1, stream: { src: lineKey, dst: "home" }, revision: 0x1000000 + counter,
            body: { tree: stream.dst, deltas: [{ kind: "text", turn, text }] },
        })).kind === "applied";
        check(await delta(1, "Café ☕"), "Home applied the first Line text chunk");
        const provisional = await client.read(frame => frame.frame === "snapshot" && frame.live_rows.length === 1);
        check(provisional.live_rows[0].len === 9, "initial provisional row reports UTF-8 length");
        // The live ordinal identifies this turn and segment, not a fixed slot.
        native.stream.body.row.ordinal = provisional.live_rows[0].row.ordinal;
        check(await delta(2, "!"), "Home applied the contiguous Line text chunk");
        equal((await client.read(frame => frame.observation?.kind === "transcript_stream")).observation,
            native.stream, "native UTF-8 live append");
        client.frames.splice(0, client.frames.length);
        check(await delta(4, "not contiguous"), "Home applied a live batch with a gap");
        await client.read(frame => frame.frame === "snapshot" && frame.items.some(item => item.row.text === "not contiguous"));
        check(!client.frames.some(frame => frame.observation?.kind === "transcript_stream"), "gapped delta re-seeded, not appended");

        const first_entry = crypto.randomUUID();
        const range = { first_ordinal: 0, count: 1, first_entry, last_entry: first_entry };
        await fact(3, [{ history_appended: {
            turn_id: turn, segment: "conversation", ...range, tool_results: [],
        } }], advanced(3, "working"), [[
            { Items: { branch: root.line_id, checkpoint, ...range } },
            { Items: [{ actor: "Assistant", harness_authored: false, parts: [{ Text: "Café ☕!" }] }] },
        ]]);
        const transcript = await client.read(frame => frame.frame === "snapshot"
            && frame.items.some(item => item.row.text === "Café ☕!"));
        const key = transcript.items.find(item => item.row.text === "Café ☕!").key;
        client.req(8, { op: "read_transcript_row", attachment, row: key, offset: 3 });
        equal(await client.read(frame => frame.id === 8), {
            ...native.row_read, id: 8,
        }, "native UTF-8 row-read response");
        await tree.failNextSeed();
        check(await delta(5, "after commit"), "Tree forwarded text after a mid-turn commit");
        await client.read(frame => frame.frame === "snapshot"
            && frame.items.some(item => item.row.text === "after commit"));
        let after = before;
        let ping = 10;
        for (const quiet of [2_000, 4_000, 8_000, 12_000, 16_000]) {
            await new Promise(resolve => setTimeout(resolve, quiet));
            client.socket.send("ping");
            await client.read(frame => frame === "pong");
            client.req(ping, { op: "ping" });
            check((await client.read(frame => frame.id === ping)).outcome.ok.answer === "pong", "v14 ping after idle");
            ping++;
            after = await home.admission();
            if (after.generation > before.generation) break;
        }
        check(after.generation > before.generation && after.homeId === before.homeId, "Home hibernated with an open wire socket");
        check(await delta(6, "after wake"), "Tree forwarded text after hibernation");
        await client.read(frame => frame.frame === "snapshot"
            && frame.items.some(item => item.row.text === "after wake"));
        client.req(6, prompt); // exact same connection id, including after hibernation
        client.req(20, prompt); // a fresh wire id, but the same durable draft
        check((await client.read(frame => frame.id === 20)).outcome.ok?.duplicate === true, "draft replay recovered receipt");
        await tree.tick();
        check((await line.commands()).filter(msg => msg === draft).length === 1
            && !client.frames.some(frame => frame.id === 6), "no duplicate dispatch or wire response");

        client.req(21, { op: "intent", attachment, intent: { kind: "interrupt" }, blobs: [] });
        check((await client.read(frame => frame.id === 21)).outcome.ok?.answer === "accepted", "rehydrated exact-turn interrupt");
        await tree.tick();
        check((await line.facts()).interrupted === 1, "exact interrupt reached Line");
        const outcome = { turn_terminal: { turn_id: turn, command_id: draft, outcome: { cancelled: { cause: "requested" } },
            closed_exchange: true, steering_settled_unapplied: false, usage: {
                model: { input_tokens: 0, output_tokens: 0, reasoning_tokens: 0, cached_input_tokens: 0, cache_write_tokens: 0 },
                model_operations: 0, model_operations_reporting_usage: 0, local_tool_attempts: 0, usage_reports_missing_cost: 0,
            } } };
        await fact(4, [outcome], advanced(4, "quiescent"));
        check(await tree.rootTurn() === null, "terminal cleared the exact root turn");
        const terminal = frame => frame.observation?.body?.phase === "cancelled";
        check((await client.read(terminal)).observation.body.turn_id === turn, "one exact terminal");
        await fact(4, [outcome], advanced(4, "quiescent")); // transport replay of the same terminal
        client.req(22, { op: "ping" });
        await client.read(frame => frame.id === 22);
        check(!client.frames.some(terminal), "terminal is not re-emitted");

        const gap = wireClient(await connect());
        gap.hello();
        await gap.read(frame => frame.frame === "welcome");
        gap.req(1, { op: "attach", node, retained: first.revision });
        check((await gap.read(frame => frame.id === 1)).outcome.ok.transcript.mode === "first_page", "stale cursor replaced");
        check((await gap.read(frame => frame.frame === "snapshot")).revision.revision > first.revision.revision, "fresh snapshot after gap");
        gap.socket.close(1000);

        client.req(23, { op: "stop_session", session: id });
        check((await client.read(frame => frame.id === 23)).outcome.ok?.answer === "stopped", "idle session stop");
        // A stop, unlike an interrupt, also stops the session's processes.
        check(JSON.stringify(await line.stops()) === JSON.stringify([{ id: null, interrupt: false }]),
            "a session stop stops every process", await line.stops());

        // Pass 1 + Pass 2: verify rename, archive, unarchive, follow-up, image blob staging, usage rollup, and delete.
        client.req(25, { op: "rename_session", session: id, title: "Renamed in workerd" });
        const renamed = (await client.read(frame => frame.id === 25)).outcome.ok;
        check(renamed?.answer === "renamed" && renamed.title === "Renamed in workerd", "rename_session works");
        client.req(26, { op: "archive_session", session: id, archived: true });
        check((await client.read(frame => frame.id === 26)).outcome.ok?.archived === true, "archive_session works");
        client.req(27, { op: "list_sessions", include_archived: false });
        check(!(await client.read(frame => frame.id === 27)).outcome.ok.rows.some(r => r.session === id), "archived hidden from default list");
        client.req(28, { op: "archive_session", session: id, archived: false });
        check((await client.read(frame => frame.id === 28)).outcome.ok?.archived === false, "unarchive_session works");

        // Blob upload + image-bearing prompt staging.
        // The two chunks are held in Home SQLite, not the isolate.
        const blobId = crypto.randomUUID();
        const imgDraft = crypto.randomUUID();
        client.socket.send(JSON.stringify({ frame: "blob", id: blobId, offset: 0, data: btoa("\x89PNG\r\n\x1a\n"), last: false }));
        client.socket.send(JSON.stringify({ frame: "blob", id: blobId, offset: 8, data: btoa("\x00\x00\x00\rIHDR"), last: true }));
        for (let n = 0; n < 50 && await home.uploadParts() < 2; n++) await new Promise(resolve => setTimeout(resolve, 10));
        check(await home.uploadParts() === 2, "upload chunks persist in Home SQLite");
        // A chunk above one row's worth is refused before it reaches storage.
        const bigId = crypto.randomUUID();
        client.socket.send(JSON.stringify({ frame: "blob", id: bigId, offset: 0, data: btoa("\0".repeat(1024 * 1024 + 1)), last: true }));
        const bigRefusal = await client.read(frame => frame.frame === "blob_refused" && frame.id === bigId);
        check(bigRefusal.reason === "malformed" && await home.uploadParts() === 2, "an oversized chunk is refused");
        client.req(29, {
            op: "intent",
            attachment,
            client_id: imgDraft,
            blobs: [blobId],
            intent: {
                kind: "follow_up",
                body: {
                    text: "look at this screenshot",
                    images: [{ name: "shot.png", media_type: "image/png", bytes: "", source_dimensions: null }],
                },
            },
        });
        const imgResp = await client.read(frame => frame.id === 29);
        check(imgResp.outcome.ok?.answer === "accepted", "image-bearing follow_up accepted");
        const stagedImages = JSON.parse(await home.commandImages(imgDraft));
        check(
            stagedImages.length === 1
                && stagedImages[0].media_type === "image/png"
                && typeof stagedImages[0].bytes === "string"
                && atob(stagedImages[0].bytes).length === 16,
            "Home staged and reassembled base64 image bytes for Line",
        );
        check(await home.uploadParts() === 0, "a taken upload leaves no chunks");
        await home.deleteCommandImages(imgDraft);
        check(JSON.parse(await home.commandImages(imgDraft)).length === 0, "deleteCommandImages reclaims staged blobs");

        // Usage recording & rollup aggregation.
        const recorded = await home.recordUsage({
            id: "line-smoke:turn-1",
            account: "openai",
            recorded_at: Date.now() - 1000,
            input_tokens: 1200,
            output_tokens: 340,
            reasoning_tokens: 50,
            cached_input_tokens: 600,
            cache_write_tokens: 0,
            model_calls: 2,
            cost_micros: 12345,
        });
        check(recorded.kind === "applied" && recorded.inserted === true, "usage event recorded");
        const gwRes = await home.gatewayStatus(browser());
        const gwBody = await gwRes.json();
        check(gwBody.usage?.["24h"]?.openai?.input_tokens === 1200 && gwBody.usage?.["24h"]?.openai?.cost_micros === 12345,
            "gatewayStatus includes 24h usage rollups");

        // Delete session removes it from directory (run after exerciseWireBounds, which attaches to `node`).
        client.req(24, { op: "release_session", session: id });
        check((await client.read(frame => frame.id === 24)).outcome.ok?.answer === "released", "release only unloads");
        await client.read(frame => frame.frame === "detached" && frame.attachment === attachment);
        client.socket.close(1000);

        const expiry = Math.floor(Date.now() / 1000) + 3;
        const expiring = await connect({ ...browser(), exp: expiry });
        const idle = wireClient(expiring);
        idle.hello();
        await idle.read(frame => frame.frame === "welcome");
        check(await home.socketExpiry() === expiry * 1000, "earliest JWT expiry has a durable timer row");
        const closed = await new Promise(resolve => expiring.addEventListener("close", resolve, { once: true }));
        check(closed.code === 1008, "idle socket closed at Access expiry");

        await exerciseWireBounds(connect, node);

        const cleanup = wireClient(await connect());
        cleanup.hello();
        await cleanup.read(frame => frame.frame === "welcome");
        cleanup.req(29, { op: "delete_session", session: id });
        const busyDelete = await cleanup.read(frame => frame.id === 29);
        check(
            busyDelete.outcome.refused?.refusal === "session_lifecycle_refused"
                && busyDelete.outcome.refused?.reason?.reason === "busy",
            "delete_session refuses while unresolved follow-up command exists",
        );
        const imgTurn = crypto.randomUUID();
        await tree.tick();
        await fact(5, [{
            command_accepted: {
                command_id: imgDraft,
                kind: { root: { origin: "user_prompt" } },
                turn_id: imgTurn,
                sequence: 2,
                operation_id: null,
            },
        }], advanced(5, "working"));
        const imgOutcome = {
            turn_terminal: {
                turn_id: imgTurn,
                command_id: imgDraft,
                outcome: { cancelled: { cause: "requested" } },
                closed_exchange: true,
                steering_settled_unapplied: false,
                usage: {
                    model: { input_tokens: 0, output_tokens: 0, reasoning_tokens: 0, cached_input_tokens: 0, cache_write_tokens: 0 },
                    model_operations: 0, model_operations_reporting_usage: 0, local_tool_attempts: 0, usage_reports_missing_cost: 0,
                },
            },
        };
        await fact(6, [imgOutcome], advanced(6, "quiescent"));
        cleanup.req(30, { op: "delete_session", session: id });
        check((await cleanup.read(frame => frame.id === 30)).outcome.ok?.answer === "deleted", "delete_session works once quiescent");
        cleanup.req(31, { op: "list_sessions", include_archived: true });
        check(!(await cleanup.read(frame => frame.id === 31)).outcome.ok.rows.some(r => r.session === id), "deleted omitted from directory");
        const leftover = await home.historyRows(wireTree);
        check(leftover.turns === 0 && leftover.fts === 0, "delete_session removed its history and FTS rows");
        check((await historyTool(home, "sessions_search", { query: "zebra" })).ok?.matches?.length === 0,
            "a deleted session is no longer searchable");
        check((await historyTool(home, "sessions_read", { session: id })).error?.code === "unknown_session",
            "a deleted session cannot be read");
        cleanup.socket.close(1000);
    },
};

async function historyTool(home, tool, args) {
    return JSON.parse(await home.historyTool({ tool, arguments: args }));
}

// Session history and its read-only tools against a real DO SQLite: FTS5,
// the views and the query guard.
export const history = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        const admission = await home.admission();
        check(admission.kind === "admitted" && admission.revision === 7n, "Home reopens at revision 7");
        check((await home.browserSettings(browser())).status === 200, "settings survive a reopen");
        const usage = await historyTool(home, "sessions_query",
            { sql: "SELECT input_tokens, cost_micros FROM usage_events_v WHERE id = 'line-smoke:turn-1'" });
        check(JSON.stringify(usage.ok?.rows) === "[[1200,12345]]", "usage survives and is queryable: " + JSON.stringify(usage));

        const row = (name, title, workspace, updated) => home.projectDirectory({
            proto: 1, stream: { src: "tree:" + name, dst: "home" }, revision: updated,
            body: { session: name, title, workspace, runner: { name: "mac", runner_id: "m1" }, status: "idle",
                archived: false, created_at: 1000, updated_at: updated },
        });
        check((await row("hist-a", "Fix the login redirect", "/hist/a", 2000)).kind === "applied", "row a");
        check((await row("hist-b", "Benchmark parser", "/hist/b", 3000)).kind === "applied", "row b");
        const entries = [
            { turn_id: "t1", ord: 0, role: "user", text: "Why does the login redirect loop?", created_at: 10 },
            { turn_id: "t1", ord: 1, role: "assistant", text: "The session cookie in src/auth/cookie.rs expires early.", created_at: 11 },
            { turn_id: "t2", ord: 2, role: "user", text: "   ", created_at: 12 },
            { turn_id: "t2", ord: 3, role: "user", text: "Check foo/bar:baz and a-b handling", created_at: 13 },
        ];
        check((await home.indexHistory({ tree: "tree:hist-a", entries })).inserted === 3, "blank entry skipped");
        check((await home.indexHistory({ tree: "tree:hist-a", entries })).inserted === 0, "indexing is idempotent");
        await home.indexHistory({ tree: "tree:hist-b", entries: [
            { turn_id: "t9", ord: 0, role: "user", text: "Profile the café parser", created_at: 20 }] });
        check((await home.indexHistory({ tree: "no-tree", entries: [] })).kind === "refused", "malformed batch refused");

        const listed = await historyTool(home, "sessions_list", { workspace: "/hist/a" });
        const a = listed.ok?.sessions?.[0];
        check(listed.ok.sessions.length === 1 && a.session_id === "hist-a" && a.indexed_turns === 3
            && a.runner === "mac" && a.updated_at === 2000, "sessions_list: " + JSON.stringify(listed));
        const both = (await historyTool(home, "sessions_list", { limit: 100 })).ok.sessions.map(s => s.session_id);
        check(both.indexOf("hist-b") < both.indexOf("hist-a"), "sessions_list newest first");

        const search = async query => (await historyTool(home, "sessions_search", { query })).ok?.matches;
        const cookie = await search("cookie");
        check(cookie?.[0]?.session_id === "hist-a" && cookie[0].turn_id === "t1" && cookie[0].role === "assistant"
            && cookie[0].snippet.includes("[cookie]"), "FTS5 MATCH and snippet: " + JSON.stringify(cookie));
        check((await search("login AND loop"))?.length === 1, "FTS5 operators work");
        check((await search("foo/bar:baz"))?.[0]?.turn_id === "t2", "punctuation falls back to a phrase");
        for (const literal of ["a-b", "src/auth/cookie.rs", "\"unbalanced", "NEAR(", "*", "AND"]) {
            check(Array.isArray(await search(literal)), "search survives " + literal);
        }
        check((await search("CAFÉ"))?.[0]?.session_id === "hist-b", "unicode61 folds case");
        const titled = await search("Benchmark");
        check(titled?.[0]?.role === "title" && titled[0].session_id === "hist-b", "titles are searched");

        const read = (await historyTool(home, "sessions_read", { session: "hist-a" })).ok;
        check(read?.total_turns === 3 && read.truncated === false
            && JSON.stringify(read.turns.map(turn => turn.ord)) === "[0,1,3]", "sessions_read: " + JSON.stringify(read));
        const page = (await historyTool(home, "sessions_read", { session: "hist-a", limit: 1, offset: 1 })).ok;
        check(page?.turns?.length === 1 && page.turns[0].role === "assistant", "sessions_read pages");

        const query = sql => historyTool(home, "sessions_query", { sql });
        // Filter turns so SQLite scans them and looks up each session by primary key.
        const join = "FROM sessions_v s JOIN history_turns_v t ON t.tree = s.tree WHERE t.tree LIKE 'tree:hist-%'";
        const joined = (await query(`SELECT s.session_id, count(t.id) AS n ${join} GROUP BY s.session_id ORDER BY s.session_id;`)).ok;
        check(JSON.stringify(joined?.columns) === '["session_id","n"]'
            && JSON.stringify(joined.rows) === '[["hist-a",3],["hist-b",1]]' && joined.truncated === false,
            "sessions_query joins the views: " + JSON.stringify(joined));
        const recent = (await query(`SELECT t.created_at ${join} ORDER BY t.created_at DESC LIMIT 20`)).ok;
        check(JSON.stringify(recent?.rows) === '[[20],[13],[11],[10]]', "sessions_query sorts a primary-key join");
        const counts = (await query("SELECT count(*) FROM sessions_v WHERE workspace LIKE '/hist/%' "
            + "UNION ALL SELECT count(*) FROM history_turns_v WHERE tree LIKE 'tree:hist-%'")).ok;
        check(JSON.stringify(counts?.rows) === '[[2],[4]]', "sessions_query bounds each UNION ALL arm separately");
        const fts = (await query("select t.turn_id from home_history_fts join history_turns_v t "
            + "on t.id = home_history_fts.rowid where home_history_fts match 'cookie'")).ok;
        check(JSON.stringify(fts?.rows) === '[["t1"]]', "sessions_query over FTS5");
        for (const attack of [
            "SELECT count(*) FROM history_turns_v a, history_turns_v b, history_turns_v c",
            "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b USING(tree) JOIN history_turns_v c USING(tree)",
            "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b USING(role) JOIN history_turns_v c USING(role)",
            "WITH home_settings AS (SELECT 1 AS harmless) SELECT * FROM home_settings",
            "SELECT * FROM home_settings",
            "SELECT pin FROM home_runner_pin",
            "SELECT * FROM \"home_settings\"",
            "SELECT * FROM [home_settings]",
            "SELECT * FROM sessions_v/**/, home_settings",
            "SELECT document FROM sessions_v window, home_settings",
            "SELECT document \uFEFFFROM home_settings",
            "WITH history_turns_v(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM history_turns_v) SELECT * FROM history_turns_v",
            "SELECT hex('abc')",
            "WITH a AS (SELECT 1) SELECT 1, hex('abc') FROM sessions_v",
            "SELECT 1 FROM (VALUES(1)),(VALUES(1)),(VALUES(1)),(VALUES(1)),(VALUES(1)),(VALUES(1)),(VALUES(1))",
            "SELECT (SELECT document FROM home_settings) FROM sessions_v",
            "WITH x AS (SELECT * FROM home_settings) SELECT * FROM x",
            "SELECT sql FROM sqlite_master",
            "SELECT * FROM pragma_table_info('home_settings')",
            "PRAGMA table_list",
            "ATTACH DATABASE 'x' AS x",
            "SELECT 1; DELETE FROM home_history_turn",
            "SELECT 1 /* ; */ ; DROP VIEW sessions_v",
            "INSERT INTO home_history_fts(home_history_fts) VALUES('delete-all')",
            "WITH RECURSIVE x(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM x) SELECT n FROM x",
            "SELECT * FROM _cf_KV",
        ]) {
            check((await query(attack)).error?.code === "query_refused", "sessions_query refused " + attack);
        }
        check((await query("SELECT nope FROM sessions_v")).error?.code === "query_failed", "engine errors are refusals");
        const rows = await home.historyRows("tree:hist-a");
        check(rows.turns === 3 && rows.fts === 3, "no history tool changed the store");
    },
};

function wireClosed(socket) {
    return new Promise(resolve => {
        const timeout = setTimeout(() => resolve({ code: -1, reason: "timeout" }), 12_000);
        socket.addEventListener("close", event => { clearTimeout(timeout); resolve(event); }, { once: true });
    });
}

async function exerciseWireBounds(connect, node) {
    const welcome = async () => {
        const client = wireClient(await connect());
        client.hello();
        await client.read(frame => frame.frame === "welcome");
        return client;
    };
    const silent = wireClient(await connect());
    const timeout = wireClosed(silent.socket);
    const client = await welcome();
    for (let id = 10; id < 90; id += 4) {
        client.req(id, { op: "ping" });
        check((await client.read(frame => frame.id === id)).outcome.ok?.answer === "pong", "holes do not close the wire");
    }
    client.req(97, { op: "attach", node });
    check((await client.read(frame => frame.id === 97)).outcome.refused?.refusal === "session_unavailable",
        "attach RPC failure answers its request");
    client.req(99, { op: "attach", node });
    client.req(99, { op: "attach", node });
    const first = await client.read(frame => frame.id === 99);
    const second = await client.read(frame => frame.id === 99);
    check([first, second].some(frame => frame.outcome.ok?.answer === "attached")
        && [first, second].some(frame => frame.outcome.refused?.refusal === "malformed"), "in-flight duplicate is malformed");
    client.socket.close(1000);

    const longInput = await welcome();
    const limit = wireClosed(longInput.socket);
    longInput.socket.send("x".repeat(16 * 1024 * 1024 + 1));
    check((await limit).reason === "input queue full", "input byte limit");

    const flood = await welcome();
    const queued = wireClosed(flood.socket);
    flood.req(99, { op: "attach", node });
    for (let id = 100; id < 120; id++) flood.req(id, { op: "ping" });
    check((await queued).reason === "input queue full", "input queue count limit");

    const output = await welcome();
    const backlog = wireClosed(output.socket);
    output.req(98, { op: "attach", node });
    check((await backlog).reason === "output queue full", "output byte limit");

    const rate = await welcome();
    const throttled = wireClosed(rate.socket);
    for (let id = 1; id <= 80 && rate.socket.readyState === WebSocket.OPEN; id++) {
        rate.req(id, { op: "ping" });
        const response = await Promise.race([rate.read(frame => frame.id === id).catch(() => null), throttled]);
        if (!response?.outcome?.ok) break;
    }
    check((await throttled).reason === "message rate", "message rate limit");
    check((await timeout).code === 1008 && silent.frames.some(frame => frame.frame === "refused" && frame.kind === "malformed"),
        "hello deadline sends a malformed refusal");
}

// The Home's refresh of an attached client, pinned frame by frame: live
// text and keyed deltas, request waits, a streaming segment across a
// commit, topology, queue views and edits, resyncs and release fan-out.
export const refresh = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        const opened = [];
        const connect = async caps => {
            const socket = await openSocket(home);
            opened.push(socket);
            const client = wireClient(socket);
            client.hello(14, caps);
            await client.read(frame => frame.frame === "welcome");
            return client;
        };
        try {
            await refresh.exercise(env, home, connect);
        } finally {
            for (const socket of opened) if (socket.readyState === WebSocket.OPEN) socket.close(1000);
        }
    },
    async exercise(env, home, connect) {
        const native = JSON.parse(env.NATIVE_WIRE);
        const client = await connect();
        client.req(1, { op: "new_session", ...request, request_id: crypto.randomUUID() });
        const created = (await client.read(frame => frame.id === 1)).outcome.ok;
        check(created?.answer === "created", "refresh session created");
        const { node, session } = created;
        const tree = objectStub(env.TREE, "tree:" + node.tree_id);
        await tree.tick();
        const { roster: [root] } = await tree.attach({ node: node.agent_id, conn: "fixture", cursor: null });
        const lineKey = "line:" + root.line_id;
        const line = objectStub(env.LINE, lineKey);

        client.req(2, { op: "attach", node });
        const attachment = (await client.read(frame => frame.id === 2)).outcome.ok.attachment;
        await client.read(frame => frame.frame === "snapshot");
        // An attach naming a tree this Home does not hold is an unknown node.
        const other = crypto.randomUUID();
        client.req(3, { op: "attach", node: { tree_id: other, agent_id: other } });
        equal((await client.read(frame => frame.id === 3)).outcome, { refused: { refusal: "unknown_node" } },
            "an unowned tree is an unknown node");

        const draft = crypto.randomUUID();
        client.req(4, { op: "intent", attachment, client_id: draft, blobs: [],
            intent: { kind: "prompt", body: { text: "hello", images: [] } } });
        check((await client.read(frame => frame.id === 4)).outcome.ok?.answer === "accepted", "refresh prompt");
        await tree.tick();
        const stream = { src: lineKey, dst: "tree:" + node.tree_id };
        const fact = async (seq, facts, change, reads = []) => {
            const [reply] = await tree.deliver(stream, [{
                proto: 1, stream, seq, msg_id: lineKey + ":" + seq, expect: {},
                body: { kind: "facts", reads, records: [{
                    header: { seq, session_id: root.line_id, branch_id: root.line_id, committed_at_ms: seq, change },
                    facts,
                }] },
            }], 0);
            check(reply?.body?.settlement?.kind === "applied", "Tree published refresh facts");
        };
        await fact(1, [{ session_created: { operation_id: "refresh-genesis", seeded: false } }],
            { created: { genesis: checkpoint, revision: 1, line: root.line_id, generation: 1 } });
        const advanced = (revision, head) => ({ advanced: { parent: checkpoint, checkpoint, revision, head } });
        const liveTurn = crypto.randomUUID();
        await fact(2, [{ command_accepted: { command_id: draft, kind: { root: { origin: "user_prompt" } },
            turn_id: liveTurn, sequence: 1, operation_id: null } }], advanced(2, "working"));
        await client.read(frame => frame.observation?.body?.turn_id === liveTurn
            && frame.observation.body.phase === "admitted");

        // Waits keep a revision sequence apart from the line's text.
        let revision = 0x2000000;
        let waits = 0x3000000;
        const project = async deltas => (await home.projectDeltas({
            proto: 1, stream: { src: lineKey, dst: "home" },
            revision: ["queued", "started", "activity"].includes(deltas[0]?.kind) ? ++waits : ++revision,
            body: { tree: stream.dst, deltas },
        })).kind;
        const text = (body, extra = {}) => project([{ kind: "text", turn: liveTurn, text: body, ...extra }]);
        const streams = () => client.frames.filter(frame => frame.observation?.kind === "transcript_stream");

        // Live text: a seed, then each contiguous chunk's unsent bytes from
        // the length already sent.
        check(await text("Café ☕") === "applied", "first chunk applied");
        const seeded = await client.read(frame => frame.frame === "snapshot" && frame.live_rows.length === 1);
        check(seeded.live_rows[0].len === 9, "the seed's UTF-8 length");
        native.stream.body.row.ordinal = seeded.live_rows[0].row.ordinal;
        check(await text("!") === "applied" && await text("é") === "applied", "contiguous chunks applied");
        const second = await client.read(frame => frame.observation?.kind === "transcript_stream"
            && frame.observation.body.text === "é");
        const firstAppend = client.frames.find(frame => frame.observation?.body?.text === "!");
        equal(firstAppend?.observation, native.stream, "the first append starts at the seed's length");
        check(second.observation.body.offset === 10 && second.observation.body.end === 12
            && second.seq === firstAppend.seq + 1, "the second append continues from the first");
        client.frames.splice(0, client.frames.length);

        // A model request waiting on an account budget, then going on.
        check(await project([{ kind: "queued", turn: liveTurn, slots: "pro" }]) === "applied", "a wait applied");
        equal((await client.read(frame => frame.observation?.kind === "model_request_queued")).observation.body,
            { slots: "pro" }, "the wait names its budget");
        check(await project([{ kind: "started", turn: liveTurn }]) === "applied", "a start applied");
        await client.read(frame => frame.observation?.kind === "model_request_started");

        // Keyed deltas are framed one event each; a batch that cannot be
        // framed is answered with a baseline.
        check(await project([native.stream, native.stream]) === "applied", "a keyed batch applied");
        const keyed = [await client.read(frame => frame.observation?.kind === "transcript_stream"),
            await client.read(frame => frame.observation?.kind === "transcript_stream")];
        check(keyed[1].seq === keyed[0].seq + 1, "keyed deltas take consecutive sequence numbers");
        client.frames.splice(0, client.frames.length);
        check(await project(["x"]) === "applied", "an unframable batch applied");
        await client.read(frame => frame.frame === "snapshot");
        check(streams().length === 0, "an unframable batch sends no delta");

        // A commit while a numbered segment streams carries that segment in
        // its baseline; a settled segment is left to its committed row.
        check(await text("streaming", { segment: 7 }) === "applied", "a numbered segment applied");
        await client.read(frame => frame.frame === "snapshot" && frame.items.some(item => item.row.text === "streaming"));
        let ordinal = 0;
        const commit = async (seq, said) => {
            const first_entry = crypto.randomUUID();
            const range = { first_ordinal: ordinal++, count: 1, first_entry, last_entry: first_entry };
            await fact(seq, [{ history_appended: { turn_id: liveTurn, segment: "conversation", ...range,
                tool_results: [] } }], advanced(seq, "working"), [[
                { Items: { branch: root.line_id, checkpoint, ...range } },
                { Items: [{ actor: "Assistant", harness_authored: false, parts: [{ Text: said }] }] },
            ]]);
            return client.read(frame => frame.frame === "snapshot" && frame.items.some(item => item.row.text === said));
        };
        const carried = await commit(3, "committed one");
        check(carried.items.some(item => item.row.text === "streaming") && carried.live_rows.length === 1,
            "the baseline after a commit carries the streaming segment");
        check(await text("settled", { segment: 8, settled: true }) === "applied", "a settled segment applied");
        const settled = await commit(4, "committed two");
        check(!settled.items.some(item => item.row.text === "settled") && settled.live_rows.length === 0,
            "a settled segment is not seeded");
        check(!client.frames.some(frame => frame.frame === "snapshot" && frame.items?.some(item => item.row.text === "settled")),
            "a settled segment sends no snapshot of its own");

        // Topology is re-sent on a commit once the client asked for it.
        client.req(5, { op: "intent", attachment, blobs: [], intent: { kind: "refresh_topology_tree" } });
        check((await client.read(frame => frame.id === 5)).outcome.ok?.answer === "accepted", "topology refresh");
        const asked = await client.read(frame => frame.observation?.kind === "topology_navigator_snapshot");
        await commit(5, "committed three");
        const moved = await client.read(frame => frame.observation?.kind === "topology_navigator_snapshot");
        check(moved.observation.body.revision > asked.observation.body.revision && moved.seq > asked.seq,
            "a commit re-sends the moved topology");

        // What an agent does now goes to a client that names `agent_updates`
        // and has the tree, and to no other.
        const watcher = await connect(["agent_updates"]);
        watcher.req(1, { op: "attach", node });
        const watching = (await watcher.read(frame => frame.id === 1)).outcome.ok.attachment;
        watcher.req(2, { op: "intent", attachment: watching, blobs: [], intent: { kind: "refresh_topology_tree" } });
        await watcher.read(frame => frame.observation?.kind === "topology_navigator_snapshot");
        const progress = { turn_id: liveTurn, activity: "Thinking", credential_wait: null, tool_calls: 0,
            last_activity_unix_ms: 1, input_tokens: 0, output_tokens: 0, reasoning_tokens: 0, cached_input_tokens: 0,
            cache_write_tokens: 0 };
        check(await project([{ kind: "activity", agent: node.agent_id, progress }]) === "applied", "an activity applied");
        const doing = await watcher.read(frame => frame.observation?.kind === "agent_activity");
        check(JSON.stringify(doing.observation.body).includes('"activity":"Thinking"'), "the activity is sent");
        client.req(41, { op: "ping" });
        await client.read(frame => frame.id === 41);
        check(!client.frames.some(frame => frame.observation?.kind === "agent_activity"),
            "a client that names nothing gets no activity");
        watcher.socket.close(1000);

        // Queue previews keep their mark and item IDs even when text is cut.
        const queueView = (id, text) => ({ items: [{ id, revision: 1, text }], paused: false });
        let generation = "1";
        const projectQueue = (seq, queue) => home.projectQueue({ tree: stream.dst, line: lineKey,
            mark: { generation, seq }, queue }).then(reply => reply.kind);
        check(await projectQueue(2, queueView("q1", "later")) === "applied", "a queue view applied");
        const firstQueue = await client.read(frame => frame.observation?.kind === "queue_snapshot");
        check(firstQueue.observation.body.items[0].id === "q1", "the queue view is sent");
        check(await projectQueue(1, queueView("q0", "stale")) === "unchanged", "a stale mark is not kept");
        check(await projectQueue(3, queueView("q1", "later")) === "applied", "the same view at a later mark");
        check(await projectQueue(4, queueView("q2", "next")) === "applied", "a changed view");
        const nextQueue = await client.read(frame => frame.observation?.kind === "queue_snapshot");
        check(nextQueue.observation.body.items[0].id === "q2" && nextQueue.seq > firstQueue.seq
            && !client.frames.some(frame => frame.observation?.kind === "queue_snapshot"),
        "an unchanged view is not sent again");
        check(await projectQueue(9, queueView("big", "x".repeat(1024 * 1024 + 1))) === "applied",
            "a view too large for a frame becomes a preview");
        const preview = await client.read(frame => frame.observation?.kind === "queue_snapshot");
        const [item] = preview.observation.body.items;
        check(item.id === "big" && item.text.endsWith("…") && item.text.length < 1024 * 1024,
            "the bounded preview keeps the submission ID");
        check(await projectQueue(5, queueView("q3", "stale")) === "unchanged", "the preview fences stale views");
        check(await projectQueue(10, queueView("q3", "after")) === "applied", "a later view replaces the preview");
        await client.read(frame => frame.observation?.kind === "queue_snapshot" && frame.observation.body.items[0].id === "q3");
        await home.closeLiveStream(stream.dst, lineKey);
        // A line that opens again counts in a later generation.
        generation = "2";
        check(await projectQueue(1, queueView("q4", "reopened")) === "applied", "a closed line's view is forgotten");
        await client.read(frame => frame.observation?.kind === "queue_snapshot" && frame.observation.body.items[0].id === "q4");
        // A queue larger than the socket's attachment is sent and kept open.
        const followUps = Array.from({ length: 8 }, (_, i) => ({ id: "f" + i, revision: 1, text: "x".repeat(2_000) }));
        check(await projectQueue(2, { items: followUps, paused: false }) === "applied", "a large queue view applied");
        const large = await client.read(frame => frame.observation?.kind === "queue_snapshot" && frame.observation.body.items.length === 8);
        client.req(40, { op: "ping" });
        await client.read(frame => frame.id === 40);
        check(large.observation.body.items[7].text.length === 2_000 && client.socket.readyState === WebSocket.OPEN,
            "a queue larger than the socket attachment keeps the socket open");

        // Home drops a queue for 64 others, and one from before it arrives
        // late. A client that attaches then gets the line's own.
        await line.holdQueue(queueView("held", "from the line"));
        await projectQueue(99, queueView("held", "from the line"));
        const isQueue = frame => frame.observation?.kind === "queue_snapshot";
        await client.read(frame => isQueue(frame) && frame.observation.body.items[0].id === "held");
        for (let n = 0; n < 64; n++) {
            const other = await home.projectQueue({ tree: "tree:" + crypto.randomUUID(), line: "line:" + crypto.randomUUID(),
                mark: { generation: "1", seq: 1 }, queue: queueView("other", "other") });
            check(other.kind === "applied", "another line's queue applied");
        }
        check(await projectQueue(98, queueView("stale", "earlier")) === "applied", "Home cannot tell the late queue");
        const peer = await connect();
        peer.req(1, { op: "attach", node });
        const peerAttachment = (await peer.read(frame => frame.id === 1)).outcome.ok.attachment;
        const attached = await peer.read(isQueue);
        await scheduler.wait(200);
        const queues = [attached, ...[...peer.frames, ...client.frames].filter(isQueue)];
        check(queues.every(frame => frame.observation.body.items[0].id === "held"), "an attach reads the queue from the line");

        // Queue edits: the new queue lands before the item's verdict; a
        // resume names no item; a refused edit is refused.
        client.frames.splice(0, client.frames.length);
        client.req(6, { op: "intent", attachment, blobs: [],
            intent: { kind: "edit_queued", body: { id: "held", revision: 1, text: "edited" } } });
        check((await client.read(frame => frame.id === 6)).outcome.ok?.answer === "accepted", "queue edit accepted");
        const verdict = await client.read(frame => frame.observation?.kind === "queue_edit_applied");
        const reread = await client.read(frame => frame.observation?.kind === "queue_snapshot");
        check(reread.seq < verdict.seq && verdict.observation.body.id === "held",
            "the queue is re-read and sent before the edit's verdict");
        client.frames.splice(0, client.frames.length);
        client.req(7, { op: "intent", attachment, blobs: [], intent: { kind: "resume_queue_drain" } });
        check((await client.read(frame => frame.id === 7)).outcome.ok?.answer === "accepted", "resume accepted");
        client.req(8, { op: "intent", attachment, blobs: [],
            intent: { kind: "delete_queued", body: { id: "refused", revision: 1 } } });
        check((await client.read(frame => frame.id === 8)).outcome.refused !== undefined, "a refused edit is refused");
        check(!client.frames.some(frame => frame.observation?.kind?.startsWith("queue_edit")),
            "a resume sends no item verdict");

        // Resyncs: the root from a baseline, and only an open child.
        client.frames.splice(0, client.frames.length);
        client.req(9, { op: "intent", attachment, blobs: [], intent: { kind: "resync_transcript", body: { scope: "root" } } });
        check((await client.read(frame => frame.id === 9)).outcome.ok?.answer === "accepted", "root resync accepted");
        await client.read(frame => frame.frame === "snapshot");
        client.req(10, { op: "intent", attachment, blobs: [],
            intent: { kind: "resync_transcript", body: { scope: { agent: "c1" } } } });
        equal((await client.read(frame => frame.id === 10)).outcome, { refused: { refusal: "unknown_node" } },
            "a resync of a child not open is an unknown node");

        // A release detaches every client attached to the session.
        await fact(6, [{ turn_terminal: { turn_id: liveTurn, command_id: draft,
            outcome: { cancelled: { cause: "requested" } }, closed_exchange: true, steering_settled_unapplied: false,
            usage: {
                model: { input_tokens: 0, output_tokens: 0, reasoning_tokens: 0, cached_input_tokens: 0, cache_write_tokens: 0 },
                model_operations: 0, model_operations_reporting_usage: 0, local_tool_attempts: 0, usage_reports_missing_cost: 0,
            } } }], advanced(6, "quiescent"));
        check(await tree.rootTurn() === null, "the refresh turn ended");
        client.req(11, { op: "release_session", session });
        const released = (await client.read(frame => frame.id === 11)).outcome;
        check(released.ok?.answer === "released", "release: " + JSON.stringify(released));
        await client.read(frame => frame.frame === "detached" && frame.attachment === attachment);
        await peer.read(frame => frame.frame === "detached" && frame.attachment === peerAttachment);
    },
};

// A request Home routes but cannot answer closes the socket, as a failed
// delivery, rather than leaving it waiting.
export const wireFaults = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        const client = wireClient(await openSocket(home));
        client.hello();
        await client.read(frame => frame.frame === "welcome");
        await home.breakConnections();
        const closed = wireClosed(client.socket);
        client.req(1, { op: "ping" });
        const { code, reason } = await closed;
        check(code === 1011 && reason === "wire delivery failed", `unreadable connection closed ${code} ${reason}`);
        check(!client.frames.some(frame => frame.id === 1), "nothing answered the request");
    },
};

// The wire's intake, pinned before it moved to Rust: upgrade tickets and
// their cap, the connection cap, frames Home refuses to read, replayed and
// reserved request ids, and the transport keepalive.
export const intake = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        const opened = [];
        const open = async () => {
            const socket = await openSocket(home);
            opened.push(socket);
            return socket;
        };
        try {
            await intakeChecks(home, open);
        } finally {
            for (const socket of opened) if (socket.readyState === WebSocket.OPEN) socket.close(1000);
        }
    },
};

async function intakeChecks(home, open) {
    const url = ticket => "https://home.invalid/wire/" + ticket;
    const upgrade = { headers: { upgrade: "websocket" } };
    const welcomed = async () => {
        const client = wireClient(await open());
        client.hello();
        await client.read(frame => frame.frame === "welcome");
        return client;
    };
    const quiet = () => new Promise(resolve => setTimeout(resolve, 300));

    // An upgrade needs the upgrade header, and a refused upgrade spends
    // its ticket.
    const spent = await home.openWire(browser());
    const plain = await home.fetch(url(spent.ticket));
    check(plain.status === 403, `upgrade refused without its header: ${plain.status}`);
    check((await home.fetch(url(spent.ticket), upgrade)).status === 403, "a refused upgrade spends its ticket");
    check((await home.fetch(url(crypto.randomUUID()), upgrade)).status === 403, "an unknown ticket is refused");
    const elsewhere = await home.openWire(browser());
    check((await home.fetch("https://home.invalid/other/" + elsewhere.ticket, upgrade)).status === 403,
        "only /wire/ upgrades");
    check((await home.openWire({ ...browser(), principal: "p".repeat(321) })).kind === "refused",
        "an overlong principal is refused a ticket");

    // At most 64 tickets wait for their upgrade.
    const waiting = await home.wireTickets();
    const tickets = [];
    for (let at = 0; at < 65; at++) {
        const reply = await home.openWire(browser());
        if (reply.kind !== "upgrade") break;
        tickets.push(reply.ticket);
    }
    check(waiting > 0 && waiting + tickets.length === 64 && (await home.openWire(browser())).kind === "retry_later",
        `the 65th waiting ticket is retry_later after ${waiting} + ${tickets.length}`);
    for (const ticket of tickets) await home.fetch(url(ticket), { method: "POST" });
    check((await home.openWire(browser())).kind === "upgrade", "spent tickets free their slots");

    // Only text frames, and only frames Home can read.
    const binary = wireClient(await open());
    const binaryClosed = wireClosed(binary.socket);
    binary.socket.send(new Uint8Array([1, 2, 3]));
    const binaryClose = await binaryClosed;
    check(binaryClose.code === 1003 && binaryClose.reason === "text messages only",
        `binary frame closed ${binaryClose.code} ${binaryClose.reason}`);
    const garbled = await welcomed();
    const garbledClosed = wireClosed(garbled.socket);
    garbled.socket.send("{");
    const garbledClose = await garbledClosed;
    check(garbledClose.code === 1008 && garbledClose.reason === "bad wire frame",
        `unreadable frame closed ${garbledClose.code} ${garbledClose.reason}`);
    const early = wireClient(await open());
    const earlyClosed = wireClosed(early.socket);
    early.req(1, { op: "ping" });
    const earlyClose = await earlyClosed;
    equal(early.frames, [{ frame: "refused", kind: "malformed", detail: "expected hello" }],
        "a request before hello is refused");
    check(earlyClose.code === 1008 && earlyClose.reason === "",
        `request before hello closed ${earlyClose.code} ${earlyClose.reason} after ${JSON.stringify(early.frames)}`);

    // The keepalive is answered outside the protocol.
    const client = await welcomed();
    client.socket.send("ping");
    check(await client.read(frame => frame === "pong") === "pong", "transport ping answered pong");

    // An answered id is not answered again; past nine ranges the oldest
    // hole is reserved as seen.
    client.req(1, { op: "ping" });
    await client.read(frame => frame.id === 1);
    client.req(1, { op: "ping" });
    for (let id = 3; id <= 21; id += 2) {
        client.req(id, { op: "ping" });
        await client.read(frame => frame.id === id);
    }
    for (const id of [2, 4, 6, 1000]) client.req(id, { op: "ping" });
    await client.read(frame => frame.id === 1000);
    check(client.frames.some(frame => frame.id === 6) && !client.frames.some(frame => [1, 2, 4].includes(frame.id)),
        `replayed and reserved ids go unanswered: ${JSON.stringify(client.frames)}`);
    client.frames.length = 0;
    client.req(5, { op: "ping" });
    client.req(1001, { op: "ping" });
    await client.read(frame => frame.id === 1001);
    await quiet();
    check(client.frames.length === 0, "a seen id inside a merged range goes unanswered");
    for (const done of [binary, garbled, early, client]) {
        if (done.socket.readyState === WebSocket.OPEN) done.socket.close(1000);
    }
    await quiet();

    // At most 64 sockets are open at once.
    const sockets = [];
    for (let at = 0; at < 64; at++) sockets.push(await open());
    const { ticket } = await home.openWire(browser());
    const full = await home.fetch(url(ticket), upgrade);
    check(full.status === 503, `the 65th socket is refused ${full.status}`);
    for (const socket of sockets) socket.close(1000);
}
