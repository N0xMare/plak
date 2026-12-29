// Deleting a session right after its turn ended, through the real Home,
// Tree and Line, whose shell calls reach `FakeRunner` through the real
// runner-link relay. The turn's terminal fails to reach the Tree for a
// while, as canceled Tree calls do; the delete still succeeds. A connection that
// moves from one session to another attaches the second without the first
// being reported as gone from the host. A Claude turn whose terminal the
// Tree commits and then fails to answer still reaches the attached socket.
// A tool turn with many transcript updates stays under Cloudflare's limit
// on how deep a chain of calls between objects may go.
//
// Every object here counts call depth as Cloudflare does, which local
// workerd does not: a call is one hop deeper than the newest request its
// object received, an alarm, socket event or fetch starts a chain at 1, and
// a call deeper than 16 is refused with Cloudflare's error.
import { Home as E2eHome, Tree as E2eTree, Line as E2eLine, wireClient } from "./e2e.mjs";
import { TreeBinding } from "./plakd_cloudflare.js";
import { FakeRunner as BaseRunner } from "./runner-harness.mjs";

/** The fake runner, also answering a tree's clone of a repository. */
export class FakeRunner extends BaseRunner {
    #clone;
    #clones = [];

    scriptClone(answer) { this.#clone = answer; }

    clones() { return this.#clones; }

    vcsRequest(request, _instance, send) {
        this.#clones.push(request.operation.payload);
        send({ kind: "result", request_id: request.request_id, payload: this.#clone });
    }
}

const DEPTH_LIMIT = 16;
const DEPTH_ERROR = "Subrequest depth limit exceeded. This request looped back into the Workers runtime too many "
    + "times. This can happen e.g. if you have a Worker or Durable Object that calls other Workers or objects "
    + "recursively.";
const CHAIN = Symbol("call chain");
// Every call the limit refused, and each tree's applied directory rows.
const refused = [];
const published = new Map();
// Home fails the Tree's publications of an idle session for `FAIL_MS` from
// the first once armed, as when the depth limit refused them.
let failIdle = false;
let failedIdleAt = 0;

// The namespaces an object calls through, each call carrying its depth.
function chained(env, chain) {
    const namespace = (inner, kind) => ({
        getByName(name) {
            const stub = inner.getByName(name);
            return new Proxy({}, {
                get: (_, method) => method === "then" ? undefined : (...args) => {
                    const depth = chain.depth + 1;
                    if (depth > DEPTH_LIMIT) {
                        refused.push({ to: kind + " " + name, method, depth });
                        return Promise.reject(new Error(DEPTH_ERROR));
                    }
                    return stub.chainedCall(depth, method, args);
                },
            });
        },
    });
    return { ...env, HOME: namespace(env.HOME, "Home"), TREE: namespace(env.TREE, "Tree"),
        LINE: namespace(env.LINE, "Line") };
}

// Adds depth counting to one object class.
function counted(Base) {
    return class extends Base {
        constructor(ctx, env) {
            const chain = { depth: 1 };
            super(ctx, chained(env, chain));
            this[CHAIN] = chain;
        }

        /** One call from another object, `depth` hops into its chain. */
        chainedCall(depth, method, args) {
            this[CHAIN].depth = depth;
            return this[method](...args);
        }

        alarm(...args) {
            this[CHAIN].depth = 1;
            return super.alarm(...args);
        }
    };
}

export class Home extends counted(E2eHome) {
    fetch(request) {
        this[CHAIN].depth = 1;
        return super.fetch(request);
    }

    webSocketMessage(socket, message) {
        this[CHAIN].depth = 1;
        return super.webSocketMessage(socket, message);
    }

    webSocketClose(socket, code) {
        this[CHAIN].depth = 1;
        return super.webSocketClose(socket, code);
    }

    async projectDirectory(frame, closedLines) {
        if ((failIdle || Date.now() < failedIdleAt + FAIL_MS) && frame.body?.busy === false) {
            if (failIdle) failedIdleAt = Date.now();
            failIdle = false;
            throw new Error(DEPTH_ERROR);
        }
        const reply = await super.projectDirectory(frame, closedLines);
        if (reply?.kind === "applied") published.set(frame.stream.src, (published.get(frame.stream.src) ?? 0) + 1);
        return reply;
    }
}

export class Line extends counted(E2eLine) {}

// Fails deliveries of a turn's terminal for `FAIL_MS` from the first, as
// canceled Tree calls do; the Line then waits out its redelivery backoff.
const FAIL_MS = 3_000;
let failTerminal = false;
let failUntil = 0;
export class Tree extends counted(E2eTree) {
    async deliverFacts(stream, batch, ack) {
        if ((failTerminal || Date.now() < failUntil) && batch.includes("\"turn_terminal\"")) {
            if (failTerminal) failUntil = Date.now() + FAIL_MS;
            failTerminal = false;
            throw new Error("injected tree delivery failure");
        }
        return super.deliverFacts(stream, batch, ack);
    }
}

// Fails the Tree's delivery calls that carry a turn's terminal for
// `FAIL_MS` from the first, after the Tree committed them: the Line sees a
// failed delivery and redelivers, as with a later message the Tree rejects.
let failAfterCommit = false;
let failedAt = 0;
const deliver = TreeBinding.prototype.deliver;
TreeBinding.prototype.deliver = async function (stream, batch, ack) {
    const replies = await deliver.call(this, stream, batch, ack);
    if ((failAfterCommit || Date.now() < failedAt + FAIL_MS) && batch.includes("\"turn_terminal\"")) {
        if (failAfterCommit) failedAt = Date.now();
        failAfterCommit = false;
        throw new Error("injected failure after the tree committed");
    }
    return replies;
};

const MACHINE = "fixture-machine";
const WORK = "/work";

function check(condition, message, detail) {
    if (!condition) throw new Error(message + (detail === undefined ? "" : ": " + JSON.stringify(detail)));
}

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

// The hosted channels the relay counts open on the fake runner's machine,
// as `plak machines` reads them.
async function legs(env) {
    const route = new URL(env.RELAY_URL).pathname;
    const [, , deployment, machine] = route.split("/");
    const relay = env.RUNNER_LINK.get(env.RUNNER_LINK.idFromName(deployment + "/" + machine));
    const reply = await relay.fetch("https://runner-link.invalid/hosted-status",
        { headers: { "plak-link-hosted": JSON.stringify({ route }) } });
    return (await reply.json()).channels;
}

// Settings with one root template on `route`, a paired fake runner that
// serves `channels` channels at once (as many as it likes when omitted), and
// wire helpers whose shell prompts call `tool`.
async function host(env, route, tool, channels) {
    const home = env.HOME.getByName("home");
    const fake = env.FAKE_RUNNER.getByName("machine");
    const exp = Math.floor(Date.now() / 1000) + 600;
    const owner = { principal: "pair-owner", exp };
    const member = { principal: "member@example.invalid", exp };
    const template = { ...route, composition: "direct", protocol: "auto", description: "Root coder",
        max_tier: "mutate", tools: [], spawns: [], may_adopt: false, delegation: "explicit",
        requires_native_mint: false, show_model: false };
    const settings = { revision: 1, default_profile: { root: "coder", working_set: [] }, profiles: {},
        templates: { coder: template }, prompts: { variant: "parity" }, principals: [member.principal],
        subagents: true, max_model_rounds: 16, compaction_enabled: false,
        tools: { web_search_max_uses: 1, web_search_allowed_domains: [], web_search_blocked_domains: [],
            x_search_allowed_handles: [] } };
    const body = value => new Response(JSON.stringify(value)).body;
    check((await home.admin(owner, { kind: "putSettings", expectedRevision: "0" }, body(settings))).status === 204,
        "settings pushed");
    await fake.start(channels);
    check((await home.admin(owner, { kind: "pair", runner: "fake" },
        body({ relay: env.RELAY_URL, runner_key: env.FAKE_RUNNER_PUBLIC }))).status === 200, "paired");

    const connect = async caps => {
        const { kind, ticket } = await home.openWire(member);
        check(kind === "upgrade", "Home issued a wire ticket", kind);
        const upgrade = await home.fetch("https://home.invalid/wire/" + ticket, { headers: { upgrade: "websocket" } });
        check(upgrade.status === 101, "Home upgraded the socket", upgrade.status);
        upgrade.webSocket.accept();
        const client = wireClient(upgrade.webSocket);
        client.hello(caps);
        await client.read(frame => frame.frame === "welcome", "welcome");
        return client;
    };
    let id = 0;
    const ask = async (client, op, what, timeout) => {
        const at = ++id;
        client.req(at, op);
        return (await client.read(frame => frame.id === at, what, timeout)).outcome;
    };
    const start = async client => {
        const created = (await ask(client, { op: "new_session", request_id: crypto.randomUUID(),
            runner: { name: "fake", runner_id: MACHINE }, workspace: WORK }, "created")).ok;
        check(created?.answer === "created", "session created", created);
        const attached = await ask(client, { op: "attach", node: created.node }, "attach", 15_000);
        check(attached.ok?.answer === "attached", "the session attached", attached);
        return { ...created, attachment: attached.ok.attachment };
    };
    // `extra` adds tool arguments, such as `timeout: 0` for a background start.
    const shell = async (client, session, command, extra = {}) => {
        const prompt = await ask(client, { op: "intent", attachment: session.attachment,
            client_id: crypto.randomUUID(), blobs: [],
            intent: { kind: "prompt", body: { text: "call:" + tool + " " + JSON.stringify({ command, ...extra }),
                images: [] } } },
        "prompt receipt");
        check(prompt.ok?.answer === "accepted", "prompt accepted", prompt);
    };
    return { home, member, connect, ask, start, shell };
}

export const deletion = {
    async test(_ctrl, env) {
        const { home, member, connect, ask, start, shell } =
            await host(env, { account: "openrouter", model: "vendor/model-wide" }, "bash");

        // A turn leaves a background job running, so its line holds its
        // runner channel. Deleting the session closes that channel at once,
        // though the job still runs.
        let client = await connect();
        const held = await start(client);
        await shell(client, held, "serve", { timeout: 0 });
        await client.read(frame => frame.observation?.body?.phase === "completed", "terminal", 60_000);
        check(await legs(env) >= 1, "the line holds its channel while its job runs");
        const dropped = await ask(client, { op: "delete_session", session: held.session }, "delete", 30_000);
        check(dropped.ok?.answer === "deleted", "a session whose job runs deletes", dropped);
        for (const end = Date.now() + 5_000; await legs(env) > 0; await sleep(100)) {
            check(Date.now() < end, "the deleted session's runner channel closed", await legs(env));
        }
        client.socket.close(1000);
        console.log("deletion: a deleted session's running job left no runner channel open");

        // The Line ends a shell turn; its terminal's deliveries fail for a
        // while. The delete is sent at once, before the Line's redelivery.
        client = await connect();
        const first = await start(client);
        failTerminal = true;
        await shell(client, first, "echo first");
        for (const end = Date.now() + 60_000; !failUntil; await sleep(10)) {
            check(Date.now() < end, "the terminal's delivery failed");
        }
        const deleted = await ask(client, { op: "delete_session", session: first.session }, "delete", 30_000);
        check(deleted.ok?.answer === "deleted", "a session whose turn ended deletes", deleted);
        check((await home.directory(member)).rows.every(row => row.body?.session !== first.session),
            "the deleted session left the directory");
        client.socket.close(1000);
        console.log("deletion: a turn whose terminal had not reached the tree deleted");

        // A second shell turn, delivered normally, deletes as soon as it ends.
        client = await connect();
        const second = await start(client);
        await shell(client, second, "echo second");
        await client.read(frame => frame.observation?.body?.phase === "completed", "terminal", 60_000);
        const again = await ask(client, { op: "delete_session", session: second.session }, "delete", 30_000);
        check(again.ok?.answer === "deleted", "a settled session deletes", again);
        client.socket.close(1000);

        // A page that reopened one session creates and attaches another on
        // the same connection: the first attachment is replaced, and the
        // host never says that session left it.
        client = await connect();
        const kept = await start(client);
        const next = await start(client);
        check(next.attachment !== kept.attachment, "the second session has its own attachment");
        check(!client.all.some(frame => frame.frame === "detached"),
            "attaching another session never reports the first as gone",
            client.all.filter(frame => frame.frame === "detached"));
        client.socket.close(1000);
        console.log("deletion passed: sessions with runner work delete, and the next session attaches");
    },
};

// Projects through the real Home, Tree and Line: an older runner is named as
// one, a session is started in a clone it makes first, and one whose clone
// fails says why.
export const projects = {
    async test(_ctrl, env) {
        const { home, member, connect, ask, shell } =
            await host(env, { account: "openrouter", model: "vendor/model-wide" }, "bash");
        const fake = env.FAKE_RUNNER.getByName("machine");
        const repository = "https://github.com/n0xmare/plak";
        const id = "00000000-0000-4000-8000-0000000000a1";
        const same = (actual, expected) => JSON.stringify(actual) === JSON.stringify(expected);
        const api = async (op, body) => {
            const reply = await home.projects(member, op, body && new Response(JSON.stringify(body)).body);
            const text = await reply.text();
            return { status: reply.status, body: text && JSON.parse(text) };
        };
        const put = (expectedRevision, folders) => api({ kind: "putProject", project: id, expectedRevision },
            { name: "Plak", repository, folders });
        const folder = { runner_id: MACHINE, path: WORK };
        const create = client => ask(client, { op: "new_project_session", request_id: crypto.randomUUID(),
            runner: { name: "fake", runner_id: MACHINE }, project: id }, "created");
        const first = async client => (await client.read(frame => frame.frame === "snapshot", "snapshot")).items[0].row;

        // The runner advertises no project reads yet: it is asked nothing.
        const refused = await put("0", [folder]);
        check(refused.status === 422 && refused.body.error === "machine_unsupported"
            && refused.body.message.includes("too old"), "a folder an older runner cannot confirm", refused);
        check(same((await api({ kind: "runnerClones", runner: "fake" })).body, { kind: "unsupported" }),
            "an older runner's clones are unsupported");
        check((await put("0", [])).status === 200, "a project without a folder");
        const client = await connect(["projects"]);
        check(client.all[0].caps.includes("projects"), "the host answers the capability", client.all[0]);
        const old = await create(client);
        check(JSON.stringify(old.refused).includes("too old"), "a clone on an older runner is refused", old);
        check((await fake.clones()).length === 0, "an older runner is asked to clone nothing");

        // The session clones the repository first, then runs its prompt in it.
        await fake.advertise(["workspace-verbs", "workspace-projects"]);
        await fake.scriptProjects({ clone_target: { Ok: { path: WORK, exists: false } }, clones: { Ok: { clones: [
            { path: WORK, remotes: [{ name: "origin", repository }], checkouts: [] }], truncated: false } } });
        await fake.scriptClone({ Ok: null });
        const found = await api({ kind: "runnerClones", runner: "fake" });
        check(found.body.answer.clones[0].project === id, "a clone names its project", found);
        const created = (await create(client)).ok;
        check(created?.answer === "created", "session created", created);
        const attached = await ask(client, { op: "attach", node: created.node }, "attach", 15_000);
        await shell(client, { attachment: attached.ok.attachment }, "echo cloned");
        await client.read(frame => frame.observation?.body?.phase === "completed", "terminal", 60_000);
        const clones = await fake.clones();
        check(clones.length === 1 && clones[0].path === WORK && clones[0].repository === repository, "one clone", clones);
        const fresh = await connect();
        await ask(fresh, { op: "attach", node: created.node }, "attach", 15_000);
        const cloned = await first(fresh);
        check(cloned.name === "clone_repository" && cloned.state === "done", "the clone is the first row", cloned);
        const stored = (await api({ kind: "listProjects" })).body.projects[0];
        check(stored.revision === 2 && same(stored.folders, [folder]), "the clone is the project's folder", stored);
        const listed = async client => (await ask(client, { op: "list_sessions", include_archived: true }, "list"))
            .ok.rows.find(row => row.session === created.session).project;
        check(same(await listed(client), { id, name: "Plak" }), "the list names the project");
        check(await listed(fresh) === undefined, "a client that did not ask is not told");
        fresh.socket.close(1000);

        // Another repository lies in the folder now: nothing starts there.
        await fake.scriptProjects({ main_folder: { Ok: { path: WORK, main: WORK,
            remotes: [{ name: "origin", repository: "https://github.com/n0xmare/rune" }] } } });
        const other = await create(client);
        check(JSON.stringify(other.refused).includes("a clone of another repository"),
            "a folder that holds another repository is refused", other);
        await fake.scriptProjects({ clone_target: { Ok: { path: WORK, exists: false } } });

        // A failed clone says why; the session still deletes.
        check((await put("2", [])).status === 200, "the folder is forgotten");
        await fake.scriptClone({ Err: { kind: "MintFailed", detail: "repository not found", reclamation_refusal: null } });
        const failing = (await create(client)).ok;
        let row;
        for (const end = Date.now() + 15_000; row?.state !== "failed"; await sleep(100)) {
            check(Date.now() < end, "the clone failed", row);
            const reader = await connect();
            await ask(reader, { op: "attach", node: failing.node }, "attach", 15_000);
            row = await first(reader);
            reader.socket.close(1000);
        }
        check(row.detail.includes("repository not found"), "the failed clone says why", row);
        const deleted = await ask(client, { op: "delete_session", session: failing.session }, "delete", 30_000);
        check(deleted.ok?.answer === "deleted", "a session whose clone failed deletes", deleted);
        check((await api({ kind: "deleteProject", project: id, expectedRevision: "3" })).status === 204, "deleted");
        client.socket.close(1000);
        console.log("projects passed: an older runner is named, a session clones first, a failed clone says why");
    },
};

export const publication = {
    async test(_ctrl, env) {
        const { connect, start, shell } =
            await host(env, { account: "claude", model: "claude-sonnet-5", effort: "low" }, "bash");
        // A Claude turn with one bash call; the Tree commits its terminal and
        // then fails the Line's delivery calls for a while. The attached
        // socket still shows the committed turn end at once.
        const client = await connect();
        const session = await start(client);
        failAfterCommit = true;
        await shell(client, session, "pwd");
        for (const end = Date.now() + 60_000; !failedAt; await sleep(10)) {
            check(Date.now() < end, "the terminal's delivery failed after its commit");
        }
        await client.read(frame => frame.observation?.body?.phase === "completed", "terminal", 60_000);
        const late = Date.now() - failedAt;
        check(late < 1_000, "the committed terminal reached the socket while its delivery failed", late);
        client.socket.close(1000);
        console.log("publication passed: a terminal the Tree committed reached the socket in " + late + " ms");
    },
};

export const depth = {
    async test(_ctrl, env) {
        const { connect, start, shell } =
            await host(env, { account: "claude", model: "claude-sonnet-5", effort: "low" }, "bash");
        // A Claude turn with one bash call: its admission, the call's
        // start and result, the answer and the end are transcript updates
        // the Tree publishes and the socket shows.
        const client = await connect();
        const session = await start(client);
        await shell(client, session, "echo depth");
        const sent = Date.now();
        try {
            await client.read(frame => frame.observation?.body?.phase === "completed", "terminal", 15_000);
        } catch {
            check(false, "the socket showed the turn's end; calls refused for depth", refused);
        }
        const took = Date.now() - sent;
        const updates = published.get("tree:" + session.node.tree_id) ?? 0;
        check(refused.length === 0, "no call went deeper than Cloudflare allows", refused);
        check(updates >= 8, "the turn published at least eight transcript updates", updates);
        check(took < 10_000, "the socket showed the turn's end promptly", took);
        client.socket.close(1000);
        console.log(`depth passed: ${updates} transcript updates, no call over ${DEPTH_LIMIT} deep, end shown in ${took} ms`);
    },
};

export const repair = {
    async test(_ctrl, env) {
        const { connect, start, shell } =
            await host(env, { account: "claude", model: "claude-sonnet-5", effort: "low" }, "bash");
        // Home refuses the Tree's publications of the ended turn for a
        // while and nothing else reaches the Tree: its alarm publishes the
        // row again, and the socket shows the end.
        const client = await connect();
        const session = await start(client);
        failIdle = true;
        await shell(client, session, "echo repair");
        await client.read(frame => frame.observation?.body?.phase === "completed", "terminal", 15_000);
        check(failedIdleAt > 0, "Home refused the ended turn's publication");
        const late = Date.now() - failedIdleAt;
        check(late >= FAIL_MS, "the end reached the socket only after the refusals", late);
        check(late < FAIL_MS + 8_000, "the Tree published the ended turn again soon after", late);
        client.socket.close(1000);
        console.log("repair passed: a refused publication reached the socket " + late + " ms after the first refusal");
    },
};

export const fork = {
    async test(_ctrl, env) {
        const { connect, ask, start } = await host(env, { account: "openrouter", model: "vendor/model-wide" }, "bash");
        // A turn that leaves a job running, as a steer that ends a turn
        // during a foreground command promotes it: the fork says the job
        // holds it, then forks once the job watch has delivered its end.
        const client = await connect();
        const session = await start(client);
        const prompt = await ask(client, { op: "intent", attachment: session.attachment, client_id: crypto.randomUUID(),
            blobs: [], intent: { kind: "prompt", body: {
                text: "call:bash " + JSON.stringify({ command: "sleep 3", timeout: 0 }), images: [] } } },
        "prompt receipt");
        check(prompt.ok?.answer === "accepted", "prompt accepted", prompt);
        await client.read(frame => frame.observation?.body?.phase === "completed", "terminal", 30_000);
        const forkOnce = () => ask(client, { op: "intent", attachment: session.attachment,
            client_id: crypto.randomUUID(), blobs: [],
            intent: { kind: "fork_session", body: { account: null, compact: false } } }, "fork receipt", 30_000);
        const held = await forkOnce();
        check(held.refused?.refusal === "session_unavailable"
            && held.refused.detail === "fork waits for the session's background processes to end",
        "a fork while a job runs says the job holds it", held);
        let forked = held;
        for (const end = Date.now() + 30_000; !forked.ok && Date.now() < end; await sleep(500)) {
            forked = await forkOnce();
            check(forked.ok || forked.refused?.refusal === "session_unavailable", "the fork waits or forks", forked);
        }
        check(forked.ok?.answer === "moved", "the session forks once its job ended", forked);
        client.socket.close(1000);
        console.log("fork passed: a running job held the fork with its own refusal, then the session forked");
    },
};

// More lines than their runner serves channels start at once. Each line the
// runner has no room for is refused a channel at once, waits for one at a
// short pace and says why, and starts once a finished line gives its channel
// back, which a line does as its turn settles, not a third of a lease later.
// No channel request is left for the runner to drop and the line to time
// out after the 16 s Hello window.
//
// It is also the hosted host's offline benchmark: it reports the burst's
// start-up times, then times a no-tool turn and a one-tool turn on every
// line. It fails only past bounds several times the usual numbers, so noise
// passes and a stall does not.
export const channels = {
    async test(_ctrl, env) {
        const CAP = 2;
        const LINES = 6;
        const fake = env.FAKE_RUNNER.getByName("machine");
        const { connect, ask, start } = await host(env,
            { account: "openrouter", model: "vendor/model-wide" }, "bash", CAP);
        // Leases long enough that only an idle release frees a channel in time.
        await fake.lease(300_000);
        const began = Date.now();
        const sessions = await Promise.all(Array.from({ length: LINES }, async (_, n) => {
            const client = await connect();
            return { client, session: await start(client), prompt: "channel burst " + n };
        }));
        console.log("channels: " + LINES + " sessions created in " + (Date.now() - began) + " ms");
        await Promise.all(sessions.map(async line => {
            const reply = await ask(line.client, { op: "intent", attachment: line.session.attachment,
                client_id: crypto.randomUUID(), blobs: [],
                intent: { kind: "prompt", body: { text: line.prompt, images: [] } } }, "prompt receipt");
            check(reply.ok?.answer === "accepted", "prompt accepted", reply);
            line.accepted = Date.now();
        }));
        const counts = async () => (await env.GATEWAY.fetch("http://gateway.invalid/fixture-counts", {
            headers: { "plak-gateway-key": "offline-line-gateway" } })).json();
        let first;
        for (const end = Date.now() + 60_000; ; await sleep(100)) {
            first = new Map();
            for (const { at, prompt, label } of (await counts()).dispatchedAt) {
                const line = sessions.find(line => prompt.includes(line.prompt));
                if (line && !first.has(line.prompt)) {
                    first.set(line.prompt, at);
                    check(label === "tree:" + line.session.node.tree_id + "/agent:" + line.session.node.agent_id,
                        "the gateway sees which session and agent each relay is for", label);
                }
            }
            if (sessions.every(line => first.has(line.prompt))) break;
            check(Date.now() < end, "every line started", Object.fromEntries(first));
        }
        const starts = sessions.map(line => first.get(line.prompt) - line.accepted);
        console.log("channels: " + LINES + " lines on " + CAP + " channels started after " + JSON.stringify(starts) + " ms");
        check((await fake.report()).dropped === 0, "no channel request reached a full runner");
        check(Math.max(...starts) < 15_000, "every line started before a Hello window could lapse", starts);
        check(sessions.some(line => line.client.all.some(frame =>
            JSON.stringify(frame).includes("waiting for a free channel on the line's runner"))),
        "a waiting line shows why it waits");
        // A turn's completion, not a busy state that creating the session
        // may also have cleared.
        const settled = frame => frame.observation?.body?.phase === "completed";
        await Promise.all(sessions.map(line => line.client.read(settled, "the turn settled", 30_000)));
        // Every line's next turn starts at once and takes a channel again,
        // so the lines past the runner's channels wait for one again. Each is
        // timed from its prompt's acceptance to its turn's completion.
        const burst = text => Promise.all(sessions.map(async (line, n) => {
            line.client.frames.length = 0;
            const reply = await ask(line.client, { op: "intent", attachment: line.session.attachment,
                client_id: crypto.randomUUID(), blobs: [],
                intent: { kind: "prompt", body: { text: text(n), images: [] } } }, "prompt receipt");
            check(reply.ok?.answer === "accepted", "prompt accepted", reply);
            const accepted = Date.now();
            await line.client.read(settled, "the turn settled", 30_000);
            return Date.now() - accepted;
        }));
        const plain = await burst(n => "bench plain " + n);
        const tool = await burst(n => "call:bash " + JSON.stringify({ command: "echo bench " + n }));
        const ran = (await fake.report()).executions;
        const asked = (await counts()).dispatchedAt.map(({ prompt }) => prompt);
        check(sessions.every((_, n) => asked.some(prompt => prompt.includes("bench plain " + n))
            && ran.includes("echo bench " + n)), "every timed turn reached the model and ran its tool", { asked, ran });
        const spread = times => {
            const sorted = [...times].sort((a, b) => a - b);
            return "p50 " + sorted[(sorted.length - 1) >> 1] + " ms, max " + sorted.at(-1) + " ms";
        };
        console.log("bench: " + LINES + " lines on " + CAP + " channels: start-up " + spread(starts)
            + "; no-tool turn " + spread(plain) + "; one-tool turn " + spread(tool));
        // A burst turn's time includes its wait for a channel: the lines
        // run in rounds of the runner's channels, each about a turn, the 2 s
        // idle release and the 1 s pace long, so the last takes about 10 s.
        check(Math.max(...plain) < 30_000, "no-tool turns settle well within their usual time", plain);
        check(Math.max(...tool) < 30_000, "one-tool turns settle well within their usual time", tool);
        for (const line of sessions) line.client.socket.close(1000);
        console.log("channels passed: lines past the runner's channels waited for one and all started");
    },
};
