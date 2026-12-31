// `plak mcp` against a running CLI-stage host (tests/cli.sh), after cli.mjs
// set it up: drives the built binary over stdio through initialize,
// tools/list and every tool, including a turn that outlasts its wait, a
// busy session's refused prompt and a prompt the session refuses.
// Usage: node mcp.mjs <plak> <control origin> <a PNG image>
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

const [plak, control, dot] = process.argv.slice(2);
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const report = async () => (await fetch(control + "/report")).json();
const bash = command => "call:bash " + JSON.stringify({ command });

function check(condition, message, detail) {
    if (!condition) throw new Error("mcp test: " + message + (detail === undefined ? "" : ": " + JSON.stringify(detail)));
}

const server = spawn(plak, ["mcp"], { env: { ...process.env, NO_COLOR: "1" } });
let stderr = "";
server.stderr.on("data", data => { stderr += data; });
const waiting = new Map();
const unsolicited = [];
createInterface({ input: server.stdout }).on("line", line => {
    const message = JSON.parse(line);
    const resolve = waiting.get(message.id);
    if (resolve === undefined) unsolicited.push(message);
    else {
        waiting.delete(message.id);
        resolve(message);
    }
});
const exited = new Promise(resolve => server.on("close", code => resolve(code)));

let next = 1;
/** Sends one request; resolves with its whole response. */
function request(method, params) {
    const id = next++;
    const answer = new Promise(resolve => waiting.set(id, resolve));
    server.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    return answer;
}

/** Calls a tool; returns `{ error, text, value, ms }`, `value` parsed on success. */
async function tool(name, args = {}) {
    const started = Date.now();
    const response = await request("tools/call", { name, arguments: args });
    check(response.result !== undefined, name + " answered a result", response);
    const { content, isError } = response.result;
    check(content.length === 1 && content[0].type === "text", name + " answered one text block", content);
    const text = content[0].text;
    const error = isError === true;
    if (error) check(!text.includes("\n"), name + "'s error is one line", text);
    return { error, text, value: error ? null : JSON.parse(text), ms: Date.now() - started };
}

// The handshake and the tool list.
const init = await request("initialize", { protocolVersion: "2025-06-18", capabilities: {},
    clientInfo: { name: "mcp-test", version: "0" } });
check(init.result.protocolVersion === "2025-06-18" && init.result.capabilities.tools !== undefined
    && init.result.serverInfo.name === "plak" && init.result.instructions.includes("plak_wait"), "initialize", init);
const older = await request("initialize", { protocolVersion: "2024-11-05", capabilities: {} });
check(older.result.protocolVersion === "2024-11-05", "an older revision is answered in kind", older);
server.stdin.write(JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n");
const listed = await request("tools/list", {});
const names = listed.result.tools.map(item => item.name);
check(JSON.stringify(names) === JSON.stringify(["plak_run", "plak_send", "plak_wait", "plak_read",
    "plak_inspect", "plak_list", "plak_stop", "plak_catalog"]), "tools/list names the eight tools", names);
check(listed.result.tools.every(item => item.inputSchema.type === "object" && item.description.length < 400),
    "each tool has a short description and an object schema", listed.result.tools);
check((await request("ping")).result !== undefined, "ping");
check((await request("nope")).error.code === -32601, "an unknown method");
check((await request("tools/call", { name: "plak_nope" })).error.code === -32602, "an unknown tool");

// What a run can use, with the configured defaults.
const catalog = await tool("plak_catalog");
check(!catalog.error && catalog.value.defaults.machine === "fake" && catalog.value.defaults.workspace === "/work"
    && catalog.value.machines.some(machine => machine.name === "fake" && machine.online === true)
    && catalog.value.profiles.some(profile => profile.id === "main"), "plak_catalog", catalog);
check(JSON.stringify(catalog.value.templates.map(row => [row.name, row.model, row.readiness])) === JSON.stringify(
    [["coder", "openrouter=vendor/model-wide", "not_evaluated"]]),
"plak_catalog lists each template with its readiness", catalog.value.templates);

// A run on the defaults with a title that finishes within its wait.
const done = await tool("plak_run", { prompt: bash("echo mcp-one"), title: "MCP run one" });
check(!done.error && done.value.state === "idle" && done.value.outcome === "completed"
    && done.value.text === "tool done" && /^[0-9a-f-]{36}$/.test(done.value.session), "plak_run completes", done);
const first = done.value.session;
check((await report()).executions.filter(command => command === "echo mcp-one").length === 1,
    "the run's command ran once");
const inspected = await tool("plak_inspect", { session: first, include: ["agents"] });
check(!inspected.error && inspected.value.session === first
    && inspected.value.agents.length === 1 && inspected.value.agents[0].state === "idle"
    && /^[0-9a-f-]{36}$/.test(inspected.value.agents[0].agent), "plak_inspect reads agents", inspected);

// A second prompt, then the transcript: the last turn, then pages forward.
const sent = await tool("plak_send", { session: first.slice(0, 8), prompt: "mcp second" });
check(!sent.error && sent.value.state === "idle" && sent.value.text === "echo mcp second", "plak_send", sent);
const lastTurn = await tool("plak_read", { session: first });
check(!lastTurn.error && lastTurn.value.text === "> mcp second\necho mcp second", "plak_read the last turn", lastTurn);
const whole = await tool("plak_read", { session: first, since: "start" });
check(!whole.error && /^· bash echo mcp-one \[[a-z_]+\]$/m.test(whole.value.text)
    && whole.value.text.endsWith("echo mcp second") && typeof whole.value.next === "string"
    && whole.value.more === undefined, "plak_read from the start", whole);
const full = await tool("plak_read", { session: first, since: "start", detail: "full" });
check(!full.error && full.value.text.includes("out:echo mcp-one"), "plak_read detail full shows tool detail", full);
const after = await tool("plak_read", { session: first, since: whole.value.next });
check(!after.error && after.value.text === "", "nothing after the last row", after);

// A turn that outlasts its wait returns `running`; plak_wait follows it.
const slow = await tool("plak_run", { prompt: bash("sleep 8; echo mcp-slow"), wait_seconds: 2 });
check(!slow.error && slow.value.state === "running" && slow.value.outcome === undefined && slow.ms < 10_000,
    "a turn outlasting wait_seconds returns running", slow);
const busy = slow.value.session;
const short = await tool("plak_wait", { session: busy, timeout_seconds: 1 });
check(!short.error && short.value.state === "running", "plak_wait before the turn ends", short);
const listing = await tool("plak_list");
check(!listing.error && listing.value.sessions.some(row => row.session === busy && row.activity === "busy")
    && listing.value.sessions.some(row => row.session === first && row.activity === "idle"
        && row.title === "MCP run one"), "plak_list", listing);
const active = await tool("plak_list", { machine: "fake", active_only: true });
check(!active.error && active.value.sessions.some(row => row.session === busy)
    && !active.value.sessions.some(row => row.session === first), "plak_list filters active", active);

// A plain prompt to the busy session is refused before anything is sent.
const refused = await tool("plak_send", { session: busy, prompt: "mcp not now" });
check(refused.error && refused.text.includes("is busy; nothing was sent") && refused.text.includes("plak_send with mode queue"),
    "a busy session refuses a plain prompt", refused);
const queued = await tool("plak_send", { session: busy, prompt: "mcp queued", mode: "queue", wait_seconds: 0 });
check(!queued.error && queued.value.state === "running", "a queued prompt is admitted", queued);
const ended = await tool("plak_wait", { session: busy, timeout_seconds: 40 });
check(!ended.error && ended.value.state === "idle" && ended.value.outcome === "completed"
    && ended.value.text === "echo mcp queued", "plak_wait returns the session's final answer", ended);
check((await report()).executions.filter(command => command === "sleep 8; echo mcp-slow").length === 1, "the slow command ran once");
const log = (await tool("plak_read", { session: busy, since: "start" })).value.text;
check(!log.includes("mcp not now") && log.includes("> mcp queued"), "the refused prompt never reached the session", log);
const idle = await tool("plak_wait", { session: busy });
check(!idle.error && idle.value.state === "idle" && idle.value.text === "echo mcp queued" && idle.ms < 10_000,
    "plak_wait on an idle session answers at once", idle);

// Steer a running turn; interrupt one; stop one. Calls run side by side.
const steering = await tool("plak_run", { prompt: bash("sleep 6"), wait_seconds: 0 });
check(!steering.error && steering.value.state === "running", "wait_seconds 0 returns once the turn starts", steering);
const steered = await tool("plak_send", { session: steering.value.session, prompt: "mcp steer", mode: "steer" });
check(!steered.error && steered.value.state === "idle" && steered.value.text === "echo mcp steer", "plak_send steer", steered);
const [cut, halted] = await Promise.all([
    tool("plak_run", { prompt: bash("sleep 30; echo mcp-cut"), wait_seconds: 0 }),
    tool("plak_run", { prompt: bash("sleep 30; echo mcp-halt"), wait_seconds: 0 }),
]);
check(!cut.error && !halted.error && cut.value.session !== halted.value.session, "two runs at once", [cut, halted]);
await sleep(1500);
const interrupted = await tool("plak_stop", { session: cut.value.session });
check(!interrupted.error && interrupted.value.state === "idle", "plak_stop interrupts", interrupted);
const cutWait = await tool("plak_wait", { session: cut.value.session });
check(!cutWait.error && cutWait.value.outcome === "cancelled", "the interrupted turn reads cancelled", cutWait);
const stopped = await tool("plak_stop", { session: halted.value.session, mode: "stop" });
check(!stopped.error && stopped.value.state === "idle", "plak_stop stops", stopped);
const archived = await tool("plak_stop", { session: halted.value.session, mode: "archive" });
check(!archived.error && archived.value.archived === true && archived.value.state === "archived",
    "plak_stop archives an idle session", archived);
const multi = await tool("plak_wait", { sessions: [first, cut.value.session], wait_for: "all" });
check(!multi.error && multi.value.timed_out === false && multi.value.running.length === 0
    && multi.value.settled.length === 2, "plak_wait watches multiple sessions", multi);

// A prompt the session refuses before its turn starts: the fixture's model
// accepts no image input.
const pictured = await tool("plak_run", { prompt: "mcp look", images: [dot] });
check(pictured.error && pictured.text.includes("prompt was not admitted") && pictured.text.includes("prompt_not_admitted")
    && /session [0-9a-f-]{36}/.test(pictured.text), "a refused prompt is one error line naming the session", pictured);

// Bad arguments and an unknown session, each one line naming what to try.
const typo = await tool("plak_run", { promt: "x" });
check(typo.error && typo.text.startsWith("unknown argument promt"), "an unknown argument", typo);
const both = await tool("plak_run", { prompt: "x", profile: "main", template: "coder" });
check(both.error && both.text.includes("not both"), "profile and template together", both);
const unknown = await tool("plak_wait", { session: "ffffffff-nope" });
check(unknown.error && unknown.text.includes("no session matches") && unknown.text.endsWith("try: plak_list"),
    "an unknown session names plak_list", unknown);
const badKey = await tool("plak_read", { session: first, since: "bogus" });
check(badKey.error && badKey.text.includes("is not a row key"), "a bad row key", badKey);
const overCap = await tool("plak_wait", { session: first, timeout_seconds: 9999 });
check(overCap.error && overCap.text.includes("integer from 0 to 50"), "a wait above the cap is refused", overCap);
const floatWait = await tool("plak_wait", { session: first, timeout_seconds: 1.5 });
check(floatWait.error && floatWait.text.includes("integer from 0 to 50"), "a fractional wait is refused", floatWait);

// The server answers its calls in flight, then exits when stdin ends.
const pending = request("tools/call", { name: "plak_list", arguments: {} });
server.stdin.end();
check((await pending).result !== undefined, "a call in flight at end of input is answered");
check(await exited === 0, "the server exits 0 at end of input", stderr);
check(unsolicited.length === 0 && stderr === "", "nothing unsolicited on stdout and nothing on stderr", { unsolicited, stderr });

console.log("PASS mcp: initialize, tools/list, eight tools, a turn past its wait and refused prompts");
