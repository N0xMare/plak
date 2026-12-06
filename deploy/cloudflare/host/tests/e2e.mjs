// End-to-end hosted host test under workerd: the real Home, Tree and Line
// objects, a v14 wire client on Home's socket and a scripted OpenAI gateway.
// It creates a session, streams a prompt, stops a turn mid-stream, reconnects,
// spawns a child that submits, mails it, and waits for it.
import { Home, Tree, Line } from "./worker.mjs";
import { objectStub } from "./adapters.mjs";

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

export const e2e = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        const put = await home.admin(owner(), { kind: "putSettings", expectedRevision: "0" },
            new Response(JSON.stringify(SETTINGS)).body);
        check(put.status === 204, "settings pushed", put.status);
        const staged = await home.admin(owner(), { kind: "testRunnerPin", runner: "remote" },
            new Response(JSON.stringify(pin)).body);
        check(staged.status === 204, "preview runner pin staged", staged.status);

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
