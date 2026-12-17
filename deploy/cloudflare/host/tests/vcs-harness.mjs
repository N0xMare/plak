// Offline test of the hosted Tree's VCS stages under workerd (spec 03
// §14.4): the real Tree object runs its mint, seal, adopt, unmint and unpin
// steps on `FakeVcsRunner` through the real runner-link relay over the
// pinned edge carrier. The fake runner keys each tree step as the runner
// does and models version control over an in-memory file tree; the native
// tests prove the same stages against real git. Child lines are fakes that
// accept the Tree's controls, so a child's turn is facts this test sends.
import { DurableObject } from "cloudflare:workers";
import { Tree } from "./worker.mjs";
import { FakeRunner } from "./runner-harness.mjs";

const WORK = "/work";
const TREE_ID = "00000000-0000-4000-8000-000000000301";
const TREE_KEY = "tree:" + TREE_ID;
const CHECKPOINT = "00000000-0000-4000-8000-000000000302";

/** A stable digest of a file map: equal files, equal content. */
function contentOf(files) {
    const text = JSON.stringify(Object.keys(files).sort().map(name => [name, files[name]]));
    let a = 0x811c9dc5, b = 0x01000193;
    for (let at = 0; at < text.length; at++) {
        a = Math.imul(a ^ text.charCodeAt(at), 0x01000193) >>> 0;
        b = Math.imul(b ^ text.charCodeAt(at), 0x85ebca6b) >>> 0;
    }
    return a.toString(16).padStart(8, "0") + b.toString(16).padStart(8, "0");
}

/** The fake runner, also answering a tree's `vcs.read` and `vcs.effect`. */
export class FakeVcsRunner extends FakeRunner {
    #vcs = { fs: new Map([[WORK, { "SEED.txt": "seed\n" }]]), commits: new Map(), journal: new Map(),
        effects: [], reads: [], drop: null, hold: null, held: null };

    #snapshot(files) {
        const content = contentOf(files);
        const commit = "c" + content;
        this.#vcs.commits.set(commit, { ...files });
        return { history_left_base: false, commit, content, change_id: null };
    }

    /** Runs one call against the file tree; returns its serialized `Result`. */
    #answer(call) {
        const { fs, commits } = this.#vcs;
        switch (call.op) {
        case "path_exists":
            return { Ok: fs.has(call.path) };
        case "check_reclaimable":
            return { Ok: null };
        case "mint": {
            const { launch, agent_id: agent, parent_cwd: parent } = call.request;
            const path = launch + "/.plak/worktrees/" + agent;
            const files = { ...fs.get(parent) };
            fs.set(path, files);
            return { Ok: { path, branch: "plak/" + agent, base: this.#snapshot(files) } };
        }
        case "seal":
            return { Ok: this.#snapshot(fs.get(call.child_path)) };
        case "unpin":
            return { Ok: null };
        case "unmint":
            fs.delete(call.path);
            return { Ok: null };
        case "adopt": {
            const { target_path: target, base_commit: baseCommit, candidate } = call.request;
            const base = commits.get(baseCommit), work = commits.get(candidate.commit);
            const current = fs.get(target);
            const changed = [...new Set([...Object.keys(base), ...Object.keys(work)])]
                .filter(name => base[name] !== work[name]);
            const conflicts = changed.filter(name => current[name] !== base[name] && current[name] !== work[name]);
            if (conflicts.length) {
                return { Ok: { Err: { Conflict: {
                    paths: conflicts.map(path => ({ path, kind: "contents" })), candidate: null,
                } } } };
            }
            const before = this.#snapshot(current);
            const after = { ...current };
            for (const name of changed) {
                if (work[name] === undefined) delete after[name];
                else after[name] = work[name];
            }
            fs.set(target, after);
            const landed = this.#snapshot(after);
            return { Ok: { Ok: {
                target_before: before.commit + ":" + before.content,
                target_after: landed.commit + ":" + landed.content,
                files_changed: changed.length,
                files: changed.map(path => ({ status: "Modified", path, from: null })),
                child_base: null,
            } } };
        }
        default:
            throw new Error("unexpected vcs call " + call.op);
        }
    }

    // A tree step is keyed by the tree and its operation id and runs at
    // most once, as the runner's state.rs keys it; a read is unkeyed.
    vcsRequest(request, instance, send, drop) {
        const vcs = this.#vcs;
        const { request_id: id, class: klass, digest, replay, operation } = request;
        const call = operation.payload;
        if (klass.class === "build_read" && operation.verb === "vcs.read") {
            vcs.reads.push(call.op);
            return send({ kind: "result", request_id: id, payload: this.#answer(call) });
        }
        if (klass.class !== "tree_operation" || operation.verb !== "vcs.effect") {
            throw new Error("unexpected vcs request class");
        }
        const key = [klass.tree_id, klass.operation_id, operation.verb].join("/");
        const op = vcs.journal.get(key);
        if (op) {
            if (op.digest !== digest) return send({ kind: "stale_request", request_id: id });
            op.requests++;
            if (op.state === "answered") {
                op.requestId = id;
                op.instance = instance;
                return send({ kind: "result", request_id: id, payload: op.payload });
            }
            return send({ kind: op.state === "tombstone" ? "not_seen" : "spent", request_id: id });
        }
        if (replay) {
            vcs.journal.set(key, { digest, state: "tombstone", instance, requestId: id, requests: 1 });
            return send({ kind: "not_seen", request_id: id });
        }
        const agent = call.request?.agent_id ?? null;
        vcs.effects.push({ op: call.op, agent, key });
        const payload = this.#answer(call);
        vcs.journal.set(key, { digest, payload, state: "answered", instance, requestId: id, requests: 1 });
        // Ran, recorded, and the connection lost before the answer.
        if (vcs.drop && vcs.drop.op === call.op && vcs.drop.agent === agent) {
            vcs.drop = null;
            return drop();
        }
        // Ran, and the answer waits for `release`, as a long landing does.
        if (vcs.hold === call.op) {
            vcs.hold = null;
            vcs.held = () => send({ kind: "result", request_id: id, payload });
            return;
        }
        send({ kind: "result", request_id: id, payload });
    }

    /** The next `op` step runs and its answer is held until `release`. */
    holdNext(op) {
        this.#vcs.hold = op;
    }

    release() {
        const held = this.#vcs.held;
        this.#vcs.held = null;
        held?.();
    }

    vcsAck(requestId, instance) {
        for (const op of this.#vcs.journal.values()) {
            if (op.requestId === requestId && op.instance === instance && op.state === "answered") op.state = "spent";
        }
    }

    /** The next `op` step for `agent` runs, then its connection drops. */
    dropAfter(op, agent) {
        this.#vcs.drop = { op, agent };
    }

    /** A child agent's edit in its copy. */
    write(path, name, content) {
        const files = this.#vcs.fs.get(path);
        if (!files) throw new Error("no checkout at " + path);
        files[name] = content;
    }

    vcsReport() {
        const vcs = this.#vcs;
        return { effects: vcs.effects, reads: vcs.reads, paths: [...vcs.fs.keys()], work: vcs.fs.get(WORK),
            journal: [...vcs.journal].map(([key, op]) => ({ key, state: op.state, requests: op.requests })) };
    }
}

/** The real Tree, with a manual alarm and a reset. */
export class VcsTree extends Tree {
    tick() { return this.alarm(); }
    reset() { this.ctx.abort("vcs test reset"); }
}

/** A fake Home that pairs only the fake runner with its machine. */
export class VcsHome extends DurableObject {
    pairedRunners() { return JSON.stringify({ fake: "fixture-machine" }); }
}

/** A fake Line that accepts the Tree's controls and keeps its Start. */
export class VcsLine extends DurableObject {
    deliver(stream, batch) {
        const sql = this.ctx.storage.sql;
        return this.ctx.storage.transactionSync(() => {
            sql.exec("CREATE TABLE IF NOT EXISTS fake_receipts(seq INTEGER PRIMARY KEY, body TEXT NOT NULL)");
            sql.exec("CREATE TABLE IF NOT EXISTS fake_commands(body TEXT NOT NULL)");
            return batch.map(frame => {
                const prior = [...sql.exec("SELECT body FROM fake_receipts WHERE seq=?", frame.seq)][0];
                if (prior) return JSON.parse(prior.body);
                const { body, msg_id: msgId, seq } = frame;
                const settlement = body.op === "create"
                    ? { kind: "applied", body: { line: body.line, head: body.line + "/" + body.line + "/" + CHECKPOINT,
                        seed: body.seed } }
                    : { kind: "applied", body: "accepted" };
                if (!body.op) sql.exec("INSERT INTO fake_commands VALUES(?)", JSON.stringify(body));
                const result = { kind: "receipt", body: { proto: 1, admitted_revision: 1, stream, seq, msg_id: msgId,
                    settlement } };
                sql.exec("INSERT INTO fake_receipts VALUES(?,?)", seq, JSON.stringify(result));
                return result;
            });
        });
    }

    forget() {
        return { kind: "forgotten" };
    }

    commands() {
        const sql = this.ctx.storage.sql;
        sql.exec("CREATE TABLE IF NOT EXISTS fake_commands(body TEXT NOT NULL)");
        return [...sql.exec("SELECT body FROM fake_commands")].map(row => JSON.parse(row.body));
    }
}

function check(condition, message, detail) {
    if (!condition) throw new Error(message + (detail === undefined ? "" : " " + JSON.stringify(detail)));
}

async function epoch() {
    const body = {
        root_template: null, root_account: "fixture", root_tuple: "test", root_effort: null,
        writer_mode: "single_lease", max_depth: 2, max_children: 4, max_nodes: 8,
        workspace_idle_seconds: 600, workspace_budget_mib: 1024,
        child_retention_days: 30, child_retention_count: 50,
        max_attempts: 16, max_agents_per_cell: 8, require_review_evidence: false,
        transient_resumes: 0, working_set: ["implement"], templates_digest: "",
        root_delegation: "explicit", bind_hints: { pinnable: ["fixture"] },
        roster: { implement: {
            template: "implement", account: "fixture", tuple_id: "test", processing_tier: "Standard",
            description: "Implement", max_tier: "mutate", may_adopt: false,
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

const USAGE = {
    model: { input_tokens: 0, output_tokens: 0, reasoning_tokens: 0, cached_input_tokens: 0,
        cache_write_tokens: 0, cost_micros: null },
    model_operations: 0, model_operations_reporting_usage: 0, local_tool_attempts: 0,
    usage_reports_missing_cost: 0,
};

export const vcs = {
    async test(_ctrl, env) {
        const fake = env.FAKE_RUNNER.getByName("machine");
        await fake.start();
        const tree = () => env.TREE.getByName(TREE_KEY);
        const apply = async (src, seq, body) => {
            const stream = { src, dst: TREE_KEY };
            const [reply] = await tree().deliver(stream, [{
                proto: 1, stream, seq, msg_id: src + ":" + seq, expect: {}, body }], 0);
            check(reply?.kind === "receipt" && reply.body.settlement.kind === "applied", "applied tree receipt", reply);
            return reply.body.settlement.body;
        };
        const roster = async () => (await tree().attach({ node: TREE_ID, conn: "test", cursor: null })).roster;
        const node = async id => (await roster()).find(row => row.agent_id === id);
        const until = async (what, probe) => {
            for (let tries = 0; tries < 200; tries++) {
                const value = await probe();
                if (value) return value;
                await tree().tick();
                await scheduler.wait(25);
            }
            throw new Error("timed out: " + what + " " + JSON.stringify({ roster: await roster(),
                runner: await fake.vcsReport() }));
        };
        let rootSeq = 0;
        const rootCall = async (call, name, args) => {
            const [root] = await roster();
            return apply("line:" + root.line_id, ++rootSeq, { kind: "topology", call, attempt: null,
                tool: { name, args } });
        };
        // A parked adopt or discard answers its call once its stage settles.
        const settled = (call, name, args) => until(call, async () => {
            const reply = await rootCall(call, name, args);
            return reply.kind === "pending" ? undefined : reply;
        });

        await apply("home", 1, {
            kind: "create_tree", home_id: "00000000-0000-4000-8000-0000000000aa", tree_id: TREE_ID,
            session_id: TREE_ID, settings_revision: 1,
            profile: { name: null, epoch: await epoch(), composition: "direct" },
            runner: { name: "fake", runner_id: "fixture-machine", workspace_root: WORK, workspace_cwd: WORK },
        });
        await until("root line", async () => (await roster())[0].session_locator);

        // Two forked children; c1's mint runs on the runner, then its
        // connection is lost and the tree resets before it learns the copy.
        await fake.dropAfter("mint", "c1");
        for (const name of ["one", "two"]) {
            const spawned = await rootCall("spawn-" + name, "spawn_agent", {
                template: "implement", description: name, prompt: "edit SEED.txt as " + name, tier: "mutate",
                output_schema: '{"type":"object","properties":{}}', workspace: "fork",
            });
            check(spawned.result?.workspace?.mode === "fork", "fork receipt", spawned);
        }
        await until("c2 minted", async () => (await node("c2")).workspace_id === "ws-c2");
        check((await node("c1")).workspace_id !== "ws-c1", "c1's mint is unlearned before the reset");
        try { await tree().reset(); } catch { /* The reset breaks this call. */ }
        await until("c1 minted after the reset", async () => (await node("c1")).workspace_id === "ws-c1");
        let report = await fake.vcsReport();
        const mints = report.effects.filter(effect => effect.op === "mint");
        check(mints.length === 2 && mints.filter(mint => mint.agent === "c1").length === 1,
            "each copy is minted once", report);
        const c1Mint = report.journal.find(op => op.key === mints.find(mint => mint.agent === "c1").key);
        check(c1Mint.requests === 2, "the reset tree replays the mint's key", report);

        // Each child edits SEED.txt in its own copy and ends its turn.
        const children = { c1: "one\n", c2: "two\n" };
        let turnNo = 0;
        for (const [id, edit] of Object.entries(children)) {
            const child = await until(id + " started", async () => {
                const row = await node(id);
                const [start] = await env.LINE.getByName("line:" + row.line_id).commands();
                return start && { row, command: start.command.command_id };
            });
            const { row, command } = child;
            const turnId = "00000000-0000-4000-8000-0000000003a" + (++turnNo);
            const line = "line:" + row.line_id;
            const header = seq => ({ seq, session_id: row.line_id, branch_id: row.line_id, committed_at_ms: seq,
                change: { advanced: { parent: CHECKPOINT, checkpoint: CHECKPOINT, revision: seq, head: "working" } } });
            await apply(line, 1, { kind: "facts", reads: [], records: [{ header: header(1), facts: [{
                command_accepted: { command_id: command, kind: { root: { origin: "user_prompt" } }, turn_id: turnId,
                    sequence: 1, operation_id: null } }] }] });
            check(row.path.startsWith(WORK + "/.plak/worktrees/"), "the child runs in its copy", row);
            await fake.write(row.path, "SEED.txt", edit);
            await apply(line, 2, { kind: "facts", records: [{ header: header(2), facts: [{ turn_terminal: {
                turn_id: turnId, command_id: command, outcome: "refused", closed_exchange: true,
                steering_settled_unapplied: false, usage: USAGE } }] }],
            reads: [[{ Terminal: { branch: row.line_id, checkpoint: CHECKPOINT, turn_id: turnId } },
                { Terminal: "Other" }]] });
        }
        for (const id of Object.keys(children)) {
            await until(id + " sealed", async () => (await node(id)).status === "failed");
        }
        report = await fake.vcsReport();
        check(report.effects.filter(effect => effect.op === "seal").length === 2, "both copies seal", report);
        check(report.work["SEED.txt"] === "seed\n", "nothing lands before an adopt", report);

        // The parent lands c1's candidate; c2's then conflicts cleanly.
        // The runner sits on c1's landing, and the Tree's alarm does not
        // wait on it: its deliveries keep flowing meanwhile.
        await fake.holdNext("adopt");
        const parked = await rootCall("adopt-c1", "apply_agent_changes", { agent_id: "c1", action: "adopt" });
        check(parked.kind === "pending", "the adopt parks", parked);
        await until("c1's landing sent", async () =>
            (await fake.vcsReport()).effects.some(effect => effect.op === "adopt"));
        const stalled = await Promise.race([
            tree().tick().then(() => false), scheduler.wait(5_000).then(() => true)]);
        check(!stalled, "the alarm returns while a runner step is outstanding");
        await fake.release();
        const first = await settled("adopt-c1", "apply_agent_changes", { agent_id: "c1", action: "adopt" });
        check(first.result?.outcome === "adopted" && first.result.files[0] === "M SEED.txt", "c1 adopted", first);
        check((await fake.vcsReport()).work["SEED.txt"] === "one\n", "the adopt landed c1's edit");
        const second = await settled("adopt-c2", "apply_agent_changes", { agent_id: "c2", action: "adopt" });
        check(second.result?.outcome === "refused" && second.result.error.code === "merge_conflict"
            && second.result.conflicts[0].path === "SEED.txt", "c2 conflicts", second);
        report = await fake.vcsReport();
        check(report.work["SEED.txt"] === "one\n", "a conflict changes nothing", report);
        const c2Path = (await node("c2")).path;
        check(report.paths.includes(c2Path), "a conflict keeps the child's copy", report);

        // Discarding c2's copy removes it and drops its candidate's pin.
        const discarded = await settled("discard-c2", "apply_agent_changes", { agent_id: "c2", action: "discard" });
        check(discarded.result?.status === "discarded", "c2 discarded", discarded);
        report = await fake.vcsReport();
        check(!report.paths.includes(c2Path) && report.paths.includes((await node("c1")).path),
            "only the discarded copy is removed", report);
        const counts = {};
        for (const effect of report.effects) counts[effect.op] = (counts[effect.op] ?? 0) + 1;
        check(JSON.stringify(counts) === JSON.stringify({ mint: 2, seal: 2, adopt: 2, unmint: 1, unpin: 1 }),
            "one effect per stage", report);
        check(report.reads.filter(read => read === "path_exists").length === 2, "each adopt probes its target", report);

        // Deleting the session takes c1's copy and its candidate's pin off
        // the runner before the Tree erases itself.
        const c1Path = (await node("c1")).path;
        check((await tree().forget()).kind === "forgetting", "the tree forgets");
        await until("the tree erased", async () => (await tree().admission()).kind === "forgotten");
        report = await fake.vcsReport();
        check(!report.paths.includes(c1Path) && report.work["SEED.txt"] === "one\n",
            "only the copy is removed", report);
        const removals = report.effects.filter(effect => effect.op === "unmint" || effect.op === "unpin");
        check(removals.length === 4, "the copy and pin left are removed once", report);
    },
};
