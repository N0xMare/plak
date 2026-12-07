// End-to-end hosted host test under workerd: the real Home, Tree and Line
// objects, a v14 wire client on Home's socket and a scripted OpenAI gateway.
// It creates a session, streams a prompt, stops a turn mid-stream, reconnects,
// spawns a child that submits, mails it, and waits for it.
import { Home, Tree, Line } from "./worker.mjs";
import { objectStub } from "./adapters.mjs";
import { readGatewayStatus } from "./gateway.mjs";

export { Home, Tree, Line };

const owner = () => ({ principal: "e2e-owner", exp: Math.floor(Date.now() / 1000) + 600 });
const browser = () => ({ principal: "e2e@example.invalid", exp: Math.floor(Date.now() / 1000) + 600 });
const pin = { machine: "e2e-machine", runner_key: "runner-public", host_key: "host-public" };

const template = (description, spawns) => ({
    account: "openai", model: "gpt-5.6-luna", effort: "low", composition: "direct", protocol: "auto",
    description, max_tier: "mutate", tools: [], spawns, may_adopt: false, delegation: "explicit",
    requires_native_mint: false, show_model: false,
});

export const SETTINGS = {
    revision: 1, default_profile: { root: "coder", working_set: ["helper"] }, profiles: {},
    templates: { coder: template("Root coder", ["helper"]), helper: template("Answers one question", []) },
    prompts: { variant: "parity" }, principals: [browser().principal], subagents: true, max_model_rounds: 16,
    compaction_enabled: false,
    tools: { web_search_max_uses: 1, web_search_allowed_domains: [], web_search_blocked_domains: [],
        x_search_allowed_handles: [] },
};

function check(condition, message, detail) {
    if (!condition) throw new Error(message + (detail === undefined ? "" : ": " + JSON.stringify(detail)));
}

async function openSocket(home) {
    const { kind, ticket } = await home.openWire(browser());
    check(kind === "upgrade", "Home issued a wire ticket", kind);
    const upgrade = await home.fetch("https://home.invalid/wire/" + ticket, { headers: { upgrade: "websocket" } });
    check(upgrade.status === 101 && upgrade.webSocket, "Home upgraded the socket");
    const socket = upgrade.webSocket;
    socket.accept();
    return socket;
}

export function wireClient(socket) {
    const frames = [];
    const all = [];
    let wake;
    socket.addEventListener("message", event => {
        const frame = event.data === "pong" ? "pong" : JSON.parse(event.data);
        frames.push(frame);
        all.push(frame);
        wake?.();
    });
    socket.addEventListener("close", () => wake?.());
    return {
        socket, frames, all,
        req(id, op) { socket.send(JSON.stringify({ frame: "request", id, op })); },
        hello() { socket.send(JSON.stringify({ frame: "hello", proto: 14, binary_id: "e2e", caps: [] })); },
        async read(predicate, what, timeout = 30_000) {
            const end = Date.now() + timeout;
            for (;;) {
                const at = frames.findIndex(predicate);
                if (at >= 0) return frames.splice(at, 1)[0];
                check(socket.readyState === WebSocket.OPEN && Date.now() < end, "timed out waiting for " + what,
                    all.slice(-6).map(frame => JSON.stringify(frame).slice(0, 400)));
                await new Promise(resolve => {
                    const handle = setTimeout(resolve, Math.min(500, end - Date.now()));
                    wake = () => { clearTimeout(handle); resolve(); };
                });
                wake = null;
            }
        },
    };
}

const hasText = text => frame => frame.frame === "snapshot"
    && (frame.items ?? []).some(item => item.row?.text?.includes(text));

async function counts(env) {
    return (await env.GATEWAY.fetch("http://gateway.invalid/fixture-counts", {
        headers: { "plak-gateway-key": "offline-e2e-gateway" },
    })).json();
}

// Home's read-only gateway status: allowlist, the non-secret projection and
// the degraded answers when the gateway is missing, unreachable or refuses.
async function gatewayStatus(env, home) {
    check((await home.gatewayStatus({ principal: "stranger@example.invalid", exp: browser().exp })).kind
        === "refused", "gateway status needs the Home allowlist");
    const reply = await home.gatewayStatus(browser());
    const text = await reply.text();
    const status = JSON.parse(text);
    check(reply.status === 200 && status.gateway === "reachable" && Number.isSafeInteger(status.latency_ms)
        && status.versions.includes(3) && Number.isSafeInteger(status.checked_at), "gateway reachable", status);
    check(JSON.stringify(status.accounts) === JSON.stringify([
        { account: "openai", provider: "openai", credential: "api_key", status: "ready", consent: null, ready: true },
        { account: "claude/work", provider: "claude", credential: "subscription", status: "ready",
            consent: "required", ready: false },
    ]), "account readiness projection", status.accounts);
    for (const secret of ["offline-e2e-gateway", "plak-gateway-key", "owner@example.invalid", "fixture-not-a-token",
        "max", "fixture.profile", "11".repeat(8), "22".repeat(8), "33".repeat(8), "44".repeat(8), "55".repeat(8),
        "66".repeat(8), "77".repeat(8), "88".repeat(8), "instance", "Not An Account"]) {
        check(!text.includes(secret), "gateway status leaks nothing: " + secret);
    }
    check((await counts(env)).statusReads === 1, "one read-only status call");

    const key = "fixture-status-key";
    const fake = respond => ({ fetch: async request => {
        check(request.headers.get("plak-gateway-key") === key && request.redirect === "manual", "keyed request");
        return respond(new URL(request.url).pathname);
    } });
    const sent = [];
    const counted = { fetch: request => { sent.push(request.url); return Response.json({}); } };
    for (const [binding, secret] of [[undefined, key], [counted, ""], [counted, undefined], [{}, key]]) {
        const { ok, body } = await readGatewayStatus(binding, secret);
        check(!ok && JSON.stringify(body) === '{"gateway":"unconfigured"}', "fails closed unconfigured", body);
    }
    check(sent.length === 0, "an unconfigured status sends nothing");
    const down = await readGatewayStatus(fake(() => { throw new Error("connect ECONNREFUSED 10.0.0.1"); }), key);
    check(!down.ok && JSON.stringify(down.body) === '{"gateway":"unreachable"}', "unreachable gateway", down);
    const refused = await readGatewayStatus(fake(() => Response.json(
        { gateway_error: { code: "unauthenticated" }, detail: key }, { status: 401 })), key);
    check(!refused.ok && refused.body.gateway === "refused" && refused.body.error === "unauthenticated"
        && !JSON.stringify(refused.body).includes(key), "refused key", refused);
    const old = await readGatewayStatus(fake(() => Response.json({ versions: [2] })), key);
    check(!old.ok && old.body.gateway === "incompatible", "gateway without v3", old);
    const scoped = await readGatewayStatus(fake(path => path === "/versions" ? Response.json({ versions: [2, 3] })
        : Response.json({ gateway_error: { code: "scope_denied" } }, { status: 403 })), key);
    check(scoped.ok && scoped.body.accounts === null && scoped.body.accounts_error === "scope_denied",
        "reachable gateway that refuses the status read", scoped);
    const huge = await readGatewayStatus(fake(path => path === "/versions" ? Response.json({ versions: [3] })
        : new Response("x".repeat(70 * 1024), { status: 200 })), key);
    check(huge.ok && huge.body.accounts === null && huge.body.accounts_error === "invalid_reply",
        "oversized status reply", huge);
    const allowanceBinding = { fetch: async request => {
        const path = new URL(request.url).pathname;
        if (path === "/versions") return Response.json({ versions: [3] });
        const body = await request.json();
        if (body.request === "status") {
            return Response.json({
                response: "status",
                rows: [
                    { facts: { account: "claude", credential: { status: "ready" }, profile: null, key: null } },
                    { facts: { account: "openrouter", credential: { status: "ready" }, key: { fingerprint: "sha256:secret" } } },
                ],
            });
        }
        if (body.request === "allowance" && body.account === "claude") {
            return Response.json({
                response: "allowance",
                account: "claude",
                observed_at_unix_ms: 1796667000000,
                view: {
                    account_email: "private-email@example.com",
                    plan_label: "Secret Max Plan",
                    state: { ready: { meters: [{ label: "5-hour limit", reading: { percent: { floored_percent: 25, exact_percent: "25%", percent_left: 75 } }, resets_at: "2026-12-08T00:00:00Z" }] } },
                    balances: [{ label: "Extra usage", value: "$1.25 / $50.00" }],
                },
            });
        }
        if (body.request === "allowance" && body.account === "openrouter") {
            return Response.json({
                response: "allowance",
                account: "openrouter",
                observed_at_unix_ms: 1796667000000,
                view: { limit: 50, limit_remaining: 42.5, limit_reset: "monthly", usage: 7.5, usage_daily: 0.5, usage_weekly: 2.0, usage_monthly: 7.5, is_free_tier: false },
            });
        }
        return Response.json({ response: "refused", refusal: { reason: "unknown" } }, { status: 400 });
    } };
    const withAllowance = await readGatewayStatus(allowanceBinding, key);
    const serialized = JSON.stringify(withAllowance.body);
    check(withAllowance.ok && !serialized.includes("private-email") && !serialized.includes("Secret Max Plan")
        && withAllowance.body.accounts[0].allowance?.meters?.[0]?.percent_left === 75
        && withAllowance.body.accounts[1].allowance?.remaining_usd === 42.5,
    "allowance meters and openrouter limits are projected without leaking account_email/plan_label", withAllowance.body);
    console.log("e2e: gateway status " + JSON.stringify(status));
}

export const e2e = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        const put = await home.admin(owner(), { kind: "putSettings", expectedRevision: "0" },
            new Response(JSON.stringify(SETTINGS)).body);
        check(put.status === 204, "settings pushed", put.status);
        const staged = await home.admin(owner(), { kind: "testRunnerPin", runner: "remote" },
            new Response(JSON.stringify(pin)).body);
        check(staged.status === 204, "preview runner pin staged", staged.status);

        await gatewayStatus(env, home);

        const client = wireClient(await openSocket(home));
        client.hello();
        await client.read(frame => frame.frame === "welcome", "welcome");
        client.req(1, { op: "new_session", request_id: crypto.randomUUID(),
            runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
        const created = (await client.read(frame => frame.id === 1, "created")).outcome.ok;
        check(created?.answer === "created", "session created", created);
        const node = created.node;
        client.req(2, { op: "attach", node });
        const attachment = (await client.read(frame => frame.id === 2, "attach")).outcome.ok.attachment;

        const prompt = (id, text) => client.req(id, { op: "intent", attachment, client_id: crypto.randomUUID(),
            blobs: [], intent: { kind: "prompt", body: { text, images: [] } } });
        prompt(3, "hello there");
        check((await client.read(frame => frame.id === 3, "prompt receipt")).outcome.ok?.answer === "accepted",
            "prompt accepted");
        await client.read(hasText("echo hello there"), "committed answer");
        check(client.all.some(frame => frame.observation?.kind === "transcript_stream"
            || (frame.frame === "snapshot" && (frame.live_rows ?? []).length > 0)), "transcript streamed live");
        console.log("e2e: prompt answered");

        await client.read(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false, "first turn idle");
        client.frames.splice(0, client.frames.length);
        prompt(4, "stall please");
        await client.read(frame => frame.id === 4, "stall receipt");
        await client.read(frame => frame.observation?.body?.phase === "admitted", "stalled turn admitted");
        await client.read(frame => frame.observation?.kind === "transcript_stream"
            || (frame.frame === "snapshot" && (frame.live_rows ?? []).some(row => row.len > 0)), "live stream before stop");
        client.req(5, { op: "intent", attachment, intent: { kind: "interrupt" }, blobs: [] });
        check((await client.read(frame => frame.id === 5, "stop receipt")).outcome.ok?.answer === "accepted", "stop accepted");
        await client.read(frame => frame.observation?.body?.phase === "cancelled", "cancelled terminal");
        console.log("e2e: stopped mid-turn");

        const again = wireClient(await openSocket(home));
        again.hello();
        await again.read(frame => frame.frame === "welcome", "reconnect welcome");
        again.req(1, { op: "attach", node });
        check((await again.read(frame => frame.id === 1, "reattach")).outcome.ok?.answer === "attached", "reattached");
        await again.read(hasText("echo hello there"), "reconnected transcript");
        again.socket.close(1000);
        console.log("e2e: reconnected");

        prompt(6, "spawn a helper and wait for it");
        await client.read(frame => frame.id === 6, "spawn receipt");
        try {
            await client.read(hasText("child answered"), "root answer after the child", 60_000);
        } catch (error) {
            console.log("e2e: gateway rounds " + JSON.stringify(await counts(env)));
            throw error;
        }
        const tree = objectStub(env.TREE, "tree:" + node.tree_id);
        const { roster } = await tree.attach({ node: node.agent_id, conn: "e2e", cursor: null });
        const child = roster.find(row => row.agent_id !== node.agent_id);
        check(child, "child is in the roster", roster);
        const seen = await counts(env);
        const calls = seen.rounds.map(round => round.call).filter(Boolean);
        for (const name of ["spawn_agent", "send_agent_message", "wait_agent", "submit_result"]) {
            check(calls.includes(name), "model called " + name, seen.rounds);
        }
        check(seen.invalid === 0, "gateway saw only valid requests", seen);
        check(seen.dispatches === seen.rounds.length && seen.reservations >= seen.dispatches,
            "one dispatch per round", seen);
        console.log("e2e: child spawned, mailed and waited: " + JSON.stringify(seen.rounds));
        client.socket.close(1000);
    },
};
