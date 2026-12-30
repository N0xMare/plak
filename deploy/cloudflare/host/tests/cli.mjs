// The `plak` command line against a running CLI-stage host (tests/cli.sh):
// pushes settings, pairs the fake runner, then runs the built binary through
// create, prompt, tool call, wait, log, queue, steer, controls, catalog and
// delete, and checks its stdout, stderr and exit codes: every documented
// exit, a dropped connection mid-turn, and an answer longer than a page row.
// Usage: node cli.mjs <plak> <origin> <control origin> <work dir> <keys JSON>
import { spawn, spawnSync } from "node:child_process";
import { readFileSync, statSync, writeFileSync } from "node:fs";
import { createServer, request as httpRequest } from "node:http";
import { connect } from "node:net";

const [plak, origin, control, work, keysText] = process.argv.slice(2);
const keys = JSON.parse(keysText);
const RELAY = "wss://relay.test/v1/test/c2860307d791f8c906d07dff32e4db814e37106010fd655ae217a4dbba8c3063/00000000-0000-4000-8000-0000000000aa";
const owner = { authorization: "Bearer " + readFileSync(`${work}/owner-token`, "utf8").trim() };
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

function check(condition, message, detail) {
    if (!condition) throw new Error("cli test: " + message + (detail === undefined ? "" : ": " + JSON.stringify(detail)));
}

/** Runs plak; returns `{ code, stdout, stderr, lines }`, `lines` parsed when JSON. */
function cli(args, { timeout = 90_000, input } = {}) {
    const started = Date.now();
    const result = spawnSync(plak, args, { encoding: "utf8", timeout, input, env: { ...process.env, NO_COLOR: "1" } });
    check(result.error === undefined, "plak " + args.join(" ") + " ran", String(result.error));
    const run = { args, code: result.status, stdout: result.stdout, stderr: result.stderr, ms: Date.now() - started };
    run.lines = () => run.stdout.split("\n").filter(Boolean).map(line => JSON.parse(line));
    return run;
}

/** Starts plak without blocking; `done` settles like `cli` once it exits. */
function start(args) {
    const child = spawn(plak, args, { env: { ...process.env, NO_COLOR: "1" } });
    const run = { args, stdout: "", stderr: "" };
    child.stdout.on("data", data => { run.stdout += data; });
    child.stderr.on("data", data => { run.stderr += data; });
    run.lines = () => run.stdout.split("\n").filter(Boolean).map(line => JSON.parse(line));
    run.done = new Promise(resolve => child.on("close", code => { run.code = code; resolve(run); }));
    run.child = child;
    return run;
}

/** Waits until `ready()` holds, polling. */
async function until(what, ready, ms = 60_000) {
    const deadline = Date.now() + ms;
    for (;;) {
        const value = await ready();
        if (value) return value;
        check(Date.now() < deadline, what);
        await sleep(200);
    }
}

/** The first WebSocket frame a client sent in `buffer`, unmasked, if whole. */
function clientFrame(buffer) {
    if (buffer.length < 2) return null;
    let length = buffer[1] & 0x7f;
    let at = 2;
    if (length === 126) {
        if (buffer.length < 4) return null;
        length = buffer.readUInt16BE(2);
        at = 4;
    } else if (length === 127) {
        if (buffer.length < 10) return null;
        length = Number(buffer.readBigUInt64BE(2));
        at = 10;
    }
    const key = (buffer[1] & 0x80) === 0 ? null : buffer.subarray(at, at + 4);
    if (key !== null) at += 4;
    if (buffer.length < at + length) return null;
    const payload = Buffer.from(buffer.subarray(at, at + length));
    if (key !== null) for (let index = 0; index < payload.length; index++) payload[index] ^= key[index % 4];
    return { size: at + length, text: payload.toString("latin1") };
}

/**
 * A proxy in front of the host that the test can cut: it rewrites `Host`
 * and `Origin` to the host's own, so the host sees its web origin. `sever()`
 * drops every open connection; with `deny` set, upgrades answer HTTP 401.
 * With `cutOn` set, the first client frame containing it severs instead of
 * reaching the host, and sets `deny` when `denyOnCut` is set.
 */
async function proxy() {
    const target = new URL(origin);
    const open = new Set();
    const state = { deny: false, cutOn: null, denyOnCut: false };
    const sever = () => { for (const end of open) end.destroy(); };
    const headers = raw => {
        const out = { ...raw, host: target.host };
        if (out.origin !== undefined) out.origin = origin;
        return out;
    };
    const server = createServer((req, res) => {
        const upstream = httpRequest({ host: target.hostname, port: target.port, path: req.url, method: req.method,
            headers: headers(req.headers) }, reply => {
            res.writeHead(reply.statusCode, reply.headers);
            reply.pipe(res);
        });
        req.pipe(upstream);
    });
    server.on("upgrade", (req, socket, head) => {
        if (state.deny) {
            socket.end("HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n");
            return;
        }
        const upstream = connect(Number(target.port), target.hostname, () => {
            const lines = [`${req.method} ${req.url} HTTP/1.1`];
            for (const [name, value] of Object.entries(headers(req.headers))) lines.push(`${name}: ${value}`);
            upstream.write(lines.join("\r\n") + "\r\n\r\n");
            upstream.write(head);
            upstream.pipe(socket);
            let pending = Buffer.alloc(0);
            socket.on("data", chunk => {
                pending = Buffer.concat([pending, chunk]);
                for (let frame = clientFrame(pending); frame !== null; frame = clientFrame(pending)) {
                    pending = pending.subarray(frame.size);
                    if (state.cutOn !== null && frame.text.includes(state.cutOn)) {
                        state.cutOn = null;
                        state.deny = state.denyOnCut;
                        sever();
                        return;
                    }
                }
                upstream.write(chunk);
            });
        });
        for (const end of [socket, upstream]) {
            open.add(end);
            end.on("close", () => open.delete(end));
            end.on("error", () => {});
        }
    });
    await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
    return {
        origin: `http://127.0.0.1:${server.address().port}`,
        state,
        sever,
        close: () => new Promise(resolve => server.close(resolve)),
    };
}

function expectExit(run, code, what) {
    check(run.code === code, `${what}: exit ${run.code}, expected ${code}`, { stdout: run.stdout, stderr: run.stderr });
}

/** A failure prints exactly one line on stderr. */
function oneLine(run, what) {
    check(run.stderr.endsWith("\n") && run.stderr.split("\n").length === 2, what + " is one stderr line", run.stderr);
}

const template = { account: "openrouter", model: "vendor/model-wide", composition: "direct", protocol: "auto",
    description: "Root", max_tier: "mutate", tools: [], spawns: [], may_adopt: false, delegation: "explicit",
    requires_native_mint: false, show_model: false };
// A template named `root` is refused; the root role takes any other name.
const settings = { revision: 1, default_profile: { root: "coder", working_set: [] },
    profiles: { main: { root: "coder", working_set: [], display_name: "Main" } }, templates: { coder: template },
    prompts: { variant: "parity" }, principals: ["cli@localhost"], subagents: false, max_model_rounds: 16,
    compaction_enabled: false,
    tools: { web_search_max_uses: 1, web_search_allowed_domains: [], web_search_blocked_domains: [],
        x_search_allowed_handles: [] } };

async function setUp() {
    for (let tries = 0; ; tries++) {
        try {
            await fetch(origin + "/api/settings");
            break;
        } catch {
            check(tries < 300, "the host became ready");
            await sleep(100);
        }
    }
    const put = await fetch(origin + "/admin/settings", { method: "PUT",
        headers: { ...owner, "if-match": '"0"', "content-type": "application/json" }, body: JSON.stringify(settings) });
    check(put.status === 204, "settings pushed", { status: put.status, body: await put.text() });
    const started = await fetch(control + "/start", { method: "POST" });
    check(started.status === 200, "the fake runner started", started.status);
    const pair = await fetch(origin + "/admin/runners/fake/pair", { method: "POST",
        headers: { ...owner, "content-type": "application/json" },
        body: JSON.stringify({ relay: RELAY, runner_key: keys.RUNNER_PUBLIC }) });
    check(pair.status === 200, "the fake runner paired", { status: pair.status, body: await pair.text() });
}

/** Polls `plak log --full` until it shows `text`; returns the log. */
async function logShows(session, text, ms = 60_000) {
    const until = Date.now() + ms;
    for (;;) {
        const log = cli(["log", session, "--full"]).stdout;
        if (log.includes(text)) return log;
        check(Date.now() < until, "the log shows " + JSON.stringify(text), log);
        await sleep(1000);
    }
}

const report = async () => (await fetch(control + "/report")).json();
/** Waits until the fake runner has started `command`. */
const ran = command => until("the runner started " + command,
    async () => (await report()).executions.includes(command));
const bash = command => "call:bash " + JSON.stringify({ command });

await setUp();

// Configuration: a default host with a default machine and workspace.
expectExit(cli(["host", "add", "local", origin, "--bearer-file", `${work}/browser-token`,
    "--admin-file", `${work}/owner-token`, "--machine", "fake", "--workspace", "/work", "--profile", "main"]), 0,
    "host add");
check((statSync(process.env.PLAK_CONFIG).mode & 0o777) === 0o600, "the config file is private");
const hosts = cli(["host", "ls"]);
expectExit(hosts, 0, "host ls");
check(hosts.stdout.startsWith("* local  " + origin), "host ls names the default", hosts.stdout);

const status = cli(["status"]);
expectExit(status, 0, "status");
check(status.stdout.includes("protocol 14") && /machine fake online/.test(status.stdout), "status", status.stdout);
const statusJson = cli(["status", "--json"]).lines()[0];
check(typeof statusJson.host_generation === "string" && /^[0-9]+$/.test(statusJson.host_generation),
    "status --json keeps the host generation exact as text", statusJson);

// One-shot run with a tool call, in JSON.
const run = cli(["run", "--json", bash("echo cli-one")]);
expectExit(run, 0, "run --json");
const objects = run.lines();
const [opened] = objects;
const result = objects.at(-1);
check(opened.type === "session" && opened.machine === "fake" && opened.profile === "main", "session line", opened);
const tool = objects.find(object => object.type === "row" && object.row.kind === "tool");
check(tool?.row.exposed_name === "bash" && tool.row.state === "succeeded" && tool.row.subject?.includes("echo cli-one"), "the tool call row", tool);
check(objects.some(object => object.type === "row" && object.row.kind === "user"), "the prompt row");
check(result.type === "result" && result.session === opened.session && result.outcome === "completed"
    && result.text === "tool done" && Number.isSafeInteger(result.duration_ms), "the result line", result);
check(run.stdout.split("\n").filter(Boolean).every(line => !line.includes("\n  ")), "compact JSON");
check((await report()).executions.filter(command => command === "echo cli-one").length === 1,
    "the command ran once on the runner");
writeFileSync(`${work}/run.jsonl`, run.stdout);
const first = opened.session;
// The timeline of that turn: when its line took it and configured, each
// model request and the tool call between them, and its end. The last
// request's own end may fall to the turn's.
const timed = cli(["show", first, "--timing", "--json"]).lines()[0];
const phases = (timed.agents?.[0]?.last_turn?.marks ?? [])
    .map(mark => mark.phase + (mark.detail ? " " + mark.detail : "")).join(", ");
check(timed.type === "timing" && timed.session === first && /^admitted, configured (warm|tools=\d+ms settings=\d+ms route=\d+ms (create|open)=\d+ms), model_started, first_token, model_ended, tool_started bash, tool_ended bash, model_started, .*turn_ended$/.test(phases),
"show --timing --json has the turn's phases in order", timed);
const timing = cli(["show", first, "--timing"]).stdout;
check(/^agent \S+\n  \+ +0 ms  admitted\n/.test(timing) && /^  \+ +\d+ ms  tool_ended bash  \(\d+ ms\)$/m.test(timing)
    && /^  \+ +\d+ ms  turn_ended  \(\d+ ms\)$/m.test(timing), "show --timing prints offsets and durations", timing);

// Human output: only the answer on stdout, nothing on stderr off a terminal.
const plain = cli(["run", "hello plain"]);
expectExit(plain, 0, "run");
check(plain.stdout === "echo hello plain\n" && plain.stderr === "", "run prints only the answer", plain);
const piped = cli(["run", "-"], { input: "from stdin\n" });
expectExit(piped, 0, "run -");
check(piped.stdout === "echo from stdin\n", "run reads the prompt from stdin", piped.stdout);
const verbose = cli(["run", "-v", bash("echo cli-two")]);
expectExit(verbose, 0, "run -v");
check(verbose.stdout === "tool done\n" && /^session [0-9a-f-]{36}$/m.test(verbose.stderr)
    && /^· bash echo cli-two \[/m.test(verbose.stderr) && /completed in/.test(verbose.stderr),
"-v shows progress on stderr", verbose);

// The directory, then a second prompt to the first session.
const listed = cli(["ls", "--json"]).lines();
check(listed.length >= 4 && listed.some(row => row.session === first && row.machine === "fake"
    && row.activity === "idle" && row.workspace === "/work"), "ls lists the sessions", listed);
const prefix = first.slice(0, 8);
// -v shows only what the wait brings, never an earlier turn's tool row.
const progressed = cli(["send", "-v", prefix, "progress check"]);
expectExit(progressed, 0, "send -v");
check(/completed in/.test(progressed.stderr) && !progressed.stderr.includes("echo cli-one"),
    "send -v shows no earlier turn's tool row as progress", progressed.stderr);
// The directory orders by its one-second `updated_at`; this turn makes the
// first session the most recently active, ahead of the newer ones.
await sleep(1100);
const sent = cli(["send", prefix, "second prompt"]);
expectExit(sent, 0, "send");
check(sent.stdout === "echo second prompt\n", "send prints the answer", sent.stdout);
// Every fixture model call reports 8 input and 4 output tokens and no cost.
const used = cli(["show", first, "--json"]).lines()[0];
check(used.usage?.turns === 3 && used.usage.model_calls === 4 && used.usage.input_tokens === 32
    && used.usage.output_tokens === 16 && used.usage.cost_micros === null
    && JSON.stringify(used.agents[0].usage) === JSON.stringify(used.usage) && used.waiting_for_slot === false,
"show sums the session's recorded usage", used);
check(/^usage 3 turns, 32 in \/ 16 out tokens, cost not reported$/m.test(cli(["show", first]).stdout),
    "show prints the recorded usage");

// The log: the last turn by default, every turn with --full.
const last = cli(["log", first]);
expectExit(last, 0, "log");
check(last.stdout === "> second prompt\necho second prompt\n", "log prints the last turn", last.stdout);
const full = cli(["log", first, "--full"]);
expectExit(full, 0, "log --full");
check(full.stdout.includes(`> ${bash("echo cli-one")}\n`) && /^· bash echo cli-one \[[a-z_]+\]$/m.test(full.stdout)
    && full.stdout.includes("\ntool done\n") && full.stdout.endsWith("> second prompt\necho second prompt\n"),
"log --full prints every turn and a line per tool call", full.stdout);
const capped = cli(["log", first, "--full", "--max-bytes", "40"]);
check(capped.stdout.startsWith("· (") && capped.stdout.endsWith("echo second prompt\n")
    && capped.stdout.split("\n").length <= 4, "log --max-bytes keeps the tail", capped.stdout);
const keyed = cli(["log", first, "--full", "--json"]).lines();
const since = keyed.find(object => object.row.kind === "tool").key;
const after = cli(["log", first, "--since", since]);
check(!after.stdout.includes("echo cli-one") && after.stdout.endsWith("echo second prompt\n"),
    "log --since starts after the row", after.stdout);

// The root's line says what it is doing, not its lifecycle `running`.
const idleAgents = cli(["agents", first]);
check(/^\S+  idle  /.test(idleAgents.stdout), "agents prints an idle root as idle", idleAgents.stdout);
check(/^  \S+  idle  /m.test(cli(["show", first]).stdout), "show prints an idle root as idle");

// Waiting on an idle session prints its last answer at once.
const waited = cli(["wait", first]);
expectExit(waited, 0, "wait");
check(waited.stdout === "echo second prompt\n", "wait prints the last answer", waited.stdout);
const latest = cli(["wait", "--last"]);
check(latest.code === 0 && latest.stdout === "echo second prompt\n", "wait --last is the most recently active", latest);
// A relay the gateway's per-account limit refuses busy waits for a slot.
const parked = cli(["run", "-v", "wait: for a slot"]);
expectExit(parked, 0, "run past a busy gateway");
check(parked.stdout === "echo wait: for a slot\n" && /^· waiting for an account slot$/m.test(parked.stderr),
    "-v shows a request waiting for an account slot", parked);

// A turn that outlasts --timeout: exit 5, and the session keeps running.
// The fake runner runs `sleep 30` for 30 seconds.
const stalled = cli(["run", "--json", "--timeout", "3s", bash("sleep 30")]);
expectExit(stalled, 5, "run --timeout");
oneLine(stalled, "the timeout");
const stall = stalled.lines();
check(stall[0].type === "session" && stall.at(-2)?.outcome === "timeout" && stall.at(-1).type === "error"
    && stall.at(-1).exit === 5, "the timeout's JSON lines", stall);
check(/timed out after 3s; session [0-9a-f-]{36} was not asked to stop; try: plak wait /.test(stalled.stderr),
    "the timeout names the session and the next command", stalled.stderr);
const busy = cli(["ls", "--json"]).lines().find(row => row.session === stall[0].session);
check(busy?.activity === "busy", "the timed-out session is still running", busy);

// The host refuses to delete a busy session: exit 3 with its refusal's name.
const refused = cli(["rm", stall[0].session]);
expectExit(refused, 3, "rm of a busy session");
oneLine(refused, "the refusal");
check(refused.stderr.includes("session_lifecycle_refused") && refused.stderr.includes("busy")
    && refused.stderr.includes("; try: plak interrupt"), "the refusal names itself and the next step", refused.stderr);
const waitShort = cli(["wait", stall[0].session, "--timeout", "1s"]);
expectExit(waitShort, 5, "wait --timeout on a busy session");
const busyAgents = cli(["agents", stall[0].session]);
check(/^\S+  busy  /.test(busyAgents.stdout), "agents prints a busy root as busy", busyAgents.stdout);
const shown = cli(["show", stall[0].session, "--json"]).lines()[0];
check(shown.busy === true && shown.agents.length === 1 && shown.agents[0].parent === null, "show a busy session", shown);

// Interrupt the stalled turn, then delete it once it is idle. The runner
// answers the stop late, as a real one does after its kill grace.
await fetch(control + "/arm?mode=slow_stop", { method: "POST" });
const interrupted = cli(["interrupt", stall[0].session]);
expectExit(interrupted, 0, "interrupt");
check(interrupted.stdout === `interrupted ${stall[0].session}\n`, "interrupt reports itself", interrupted.stdout);
const settled = cli(["show", stall[0].session, "--json"]).lines()[0];
check(settled.busy === false, "interrupt returns once the session is idle", settled);
const removedLater = cli(["rm", stall[0].session, "--wait", "--timeout", "30s"]);
expectExit(removedLater, 0, "rm --wait");

// A root interrupt holds the queue for the operator, so with a follow-up
// queued the session goes idle and interrupt returns when its turn ends;
// deleting the session drops the held follow-up.
const behind = cli(["run", "--detach", bash("sleep 30")]).stdout.trim();
expectExit(cli(["send", behind, "--queue", "--detach", bash("sleep 30")]), 0, "queue behind a running turn");
await fetch(control + "/arm?mode=slow_stop", { method: "POST" });
const cutAhead = cli(["interrupt", behind]);
expectExit(cutAhead, 0, "interrupt with a follow-up queued");
check(cutAhead.ms < 20_000, "interrupt with a follow-up queued returns when its turn ends", cutAhead);
await sleep(1000);
const held = cli(["show", behind, "--json"]).lines()[0];
check(held.busy === false && held.queue?.length === 1, "the interrupt holds the queued follow-up", held);
expectExit(cli(["rm", behind]), 0, "rm of an idle session holding a queue");
check(!cli(["ls", "--all", "--json"]).lines().some(row => row.session === behind), "the session holding a queue is gone");

// Stop a running turn.
const running = cli(["run", "--detach", bash("sleep 30")]);
expectExit(running, 0, "run --detach");
const runningId = running.stdout.trim();
await sleep(2000);
expectExit(cli(["stop", runningId]), 0, "stop");
const stopped = cli(["wait", runningId, "--timeout", "30s"]);
expectExit(stopped, 4, "wait on a stopped turn");

// A plain prompt to a busy session is refused before anything is sent;
// a steer joins the running turn, a non-detached follow-up waits for its own.
const steered = cli(["run", "--detach", bash("sleep 6")]).stdout.trim();
const busySend = cli(["send", steered, "not now"]);
expectExit(busySend, 3, "send to a busy session");
oneLine(busySend, "the busy refusal");
check(busySend.stderr.includes("is busy; nothing was sent") && busySend.stderr.includes("--queue"),
    "the busy refusal names --queue and --steer", busySend.stderr);
const queuedRun = start(["send", steered, "--queue", "--json", "after the steer"]);
await sleep(500);
const steer = cli(["send", steered, "--steer", "--json", "steer now"]);
expectExit(steer, 0, "send --steer");
const steerLines = steer.lines();
check(steerLines[0].row.kind === "steer" && steerLines.at(-1).text === "echo steer now",
    "a steer reports the turn it steered", steerLines);
const queuedDone = await queuedRun.done;
expectExit(queuedDone, 0, "send --queue without --detach");
const queuedLines = queuedDone.lines();
check(queuedLines[0].row.text === "after the steer" && queuedLines.at(-1).text === "echo after the steer",
    "a follow-up answers from its own turn", queuedLines);
check(!cli(["log", steered, "--full"]).stdout.includes("not now"), "the refused prompt was never sent");

// A turn the gateway breaks mid-turn fails: exit 1, and --rm still deletes.
const broken = start(["run", "--json", "--rm", bash("sleep 4; echo broken")]);
await ran("sleep 4; echo broken");
await fetch(control + "/gateway/fixture-outage?after=0", { method: "POST" });
const brokenDone = await broken.done;
await fetch(control + "/gateway/fixture-outage", { method: "POST" });
expectExit(brokenDone, 1, "a failed turn");
const brokenLines = brokenDone.lines();
check(brokenLines.some(line => line.type === "row" && line.row.kind === "notice" && line.row.tone === "error")
    && brokenLines.at(-2).outcome === "failed" && brokenLines.at(-1).exit === 1, "the failed turn's JSON", brokenLines);
check(!cli(["ls", "--all", "--json"]).lines().some(row => row.session === brokenLines[0].session),
    "--rm deleted the failed turn's session");

// An interrupted run exits 4.
const cut = start(["run", "--json", bash("sleep 30; echo cut")]);
await ran("sleep 30; echo cut");
expectExit(cli(["interrupt", cut.lines()[0].session]), 0, "interrupt a waiting run");
const cutDone = await cut.done;
expectExit(cutDone, 4, "an interrupted run");
check(cutDone.lines().at(-2).outcome === "cancelled", "the interrupted run's result", cutDone.stdout);

// A prompt the session refuses before its turn starts exits 3 with the
// host's notice: the fixture's model accepts no image input.
writeFileSync(`${work}/dot.png`, Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==", "base64"));
const pictured = cli(["run", "--json", "--image", `${work}/dot.png`, "look at this"]);
expectExit(pictured, 3, "a refused image prompt");
oneLine(pictured, "the prompt refusal");
const picturedLines = pictured.lines();
check(picturedLines.at(-2).outcome === "rejected" && picturedLines.at(-1).refusal === "prompt_not_admitted"
    && pictured.stderr.includes("prompt was not admitted"), "the refusal carries the host's notice", picturedLines);

// An answer longer than a page row arrives whole.
const long = "x".repeat(30_000) + " END";
const big = cli(["run", "--json", "-"], { input: long });
expectExit(big, 0, "a long answer");
const bigResult = big.lines().at(-1);
check(bigResult.text === "echo " + long, "the long answer is whole", bigResult.text?.length);
const bigPlain = cli(["log", bigResult.session]);
check(bigPlain.stdout.endsWith(`echo ${long}\n`), "log prints the long answer whole", bigPlain.stdout.length);

// A connection dropped mid-turn is replaced: the command ran once and the
// answer still arrives. Lost for good, the outcome is unknown: exit 7.
const cutter = await proxy();
expectExit(cli(["host", "add", "proxied", cutter.origin, "--bearer-file", `${work}/browser-token`,
    "--machine", "fake", "--workspace", "/work", "--profile", "main"]), 0, "host add proxied");
const dropped = start(["--host", "proxied", "run", "--json", bash("sleep 3; echo dropped")]);
await ran("sleep 3; echo dropped");
cutter.sever();
const droppedDone = await dropped.done;
expectExit(droppedDone, 0, "a run whose connection dropped");
check(droppedDone.lines().at(-1).text === "tool done", "the answer arrived after the drop", droppedDone.stdout);
check((await report()).executions.filter(command => command === "sleep 3; echo dropped").length === 1,
    "the dropped run's command ran once on the runner");
const lost = start(["--host", "proxied", "run", "--json", bash("sleep 3; echo lost")]);
await ran("sleep 3; echo lost");
cutter.state.deny = true;
cutter.sever();
const lostDone = await lost.done;
expectExit(lostDone, 7, "a run whose connection is lost");
oneLine(lostDone, "the unknown outcome");
check(lostDone.stderr.includes("do not resend") && lostDone.stderr.includes("; try: plak log "),
    "the unknown outcome says not to resend", lostDone.stderr);
check(!lostDone.stderr.includes("--request-id"), "a delivered prompt has no create retry hint", lostDone.stderr);
// A connection lost while the cut answer is read: read again after a new
// attach. Lost for good, the turn's own outcome, with the answer unread.
cutter.state.deny = false;
cutter.state.cutOn = "read_transcript_row";
const rereadRun = start(["--host", "proxied", "run", "--json", "-"]);
rereadRun.child.stdin.end(long);
const reread = await rereadRun.done;
expectExit(reread, 0, "a run whose connection dropped while reading the answer");
check(cutter.state.cutOn === null && reread.lines().at(-1).text === "echo " + long,
    "the answer is read again after the drop", reread.stderr);
cutter.state.cutOn = "read_transcript_row";
cutter.state.denyOnCut = true;
const unreadRun = start(["--host", "proxied", "run", "--json", "-"]);
unreadRun.child.stdin.end(long);
const unread = await unreadRun.done;
cutter.state.denyOnCut = false;
cutter.state.deny = false;
expectExit(unread, 0, "a completed run whose answer could not be read");
oneLine(unread, "the unread answer");
const unreadResult = unread.lines().at(-1);
check(unreadResult.outcome === "completed" && unreadResult.text === null && typeof unreadResult.answer_error === "string"
    && unread.stderr.includes("the turn completed, but its answer could not be read")
    && unread.stderr.includes("; try: plak log "), "the unread answer names the outcome and plak log", unread);
await cutter.close();
expectExit(cli(["host", "rm", "proxied"]), 0, "host rm proxied");

// log -f prints new turns as they end; ls --watch prints directory changes.
const followed = start(["log", first, "-f"]);
const watched = start(["ls", "--watch", "--json"]);
await sleep(1500);
expectExit(cli(["send", first, "followed"]), 0, "send while following");
await until("log -f shows the new turn", () => followed.stdout.includes("> followed\necho followed\n"));
const appeared = cli(["new"]).stdout.trim();
await until("ls --watch shows the new session", () => watched.stdout.includes(appeared));
followed.child.kill();
watched.child.kill();
await Promise.all([followed.done, watched.done]);
check(watched.lines().every(row => typeof row.session === "string"), "ls --watch prints JSON rows", watched.stdout);
expectExit(cli(["rm", appeared]), 0, "rm the watched session");

// Queued follow-ups: listed, then edited behind two long ones, so each
// edit lands while its item still waits. The queue, empty or not, arrives
// with the attach.
expectExit(cli(["send", runningId, "--detach", bash("sleep 4")]), 0, "send --detach");
for (const text of [bash("sleep 8"), bash("sleep 9"), "queued two", "queued three"]) {
    expectExit(cli(["send", runningId, "--queue", "--detach", text]), 0, "send --queue");
}
const queued = cli(["queue", runningId, "--json"]);
expectExit(queued, 0, "queue ls");
check(queued.ms < 5000, "a busy session's queue arrives with the attach", queued.ms);
const idleQueue = cli(["queue", first, "--json"]);
check(idleQueue.code === 0 && idleQueue.stdout === "" && idleQueue.ms < 5000, "an idle session's queue is empty at once",
    idleQueue);
const items = queued.lines();
const two = items.find(item => item.text === "queued two");
const three = items.find(item => item.text === "queued three");
check(two && three && items.every(item => Number.isSafeInteger(item.revision)), "queue ls lists the follow-ups", items);
expectExit(cli(["queue", runningId, "rm", two.id]), 0, "queue rm");
const edited = cli(["queue", runningId, "edit", three.id.slice(0, 8), "queued three edited"]);
expectExit(edited, 0, "queue edit");
check(edited.stdout === `edited ${three.id}\n`, "queue edit reports the item", edited.stdout);
const moved = cli(["queue", runningId, "mv", three.id, "1", "--json"]);
expectExit(moved, 0, "queue mv");
check(moved.lines()[0].edit === "moved", "queue mv reports the move", moved.stdout);
const queueLog = await logShows(runningId, "> queued three edited\necho queued three edited\n");
check(!queueLog.includes("> queued two"), "the removed follow-up did not run", queueLog);

// Mail to the root starts a turn; the hosted host refuses mail to anyone else.
const agents = cli(["agents", runningId, "--json"]).lines();
check(agents.length === 1 && agents[0].type === "agent" && agents[0].parent === null, "agents lists the root", agents);
expectExit(cli(["agents", runningId, "mail", "root", "by mail"]), 0, "agents mail root");
await logShows(runningId, "> by mail\necho by mail\n");
expectExit(cli(["agents", runningId, "close", "nobody"]), 2, "agents close of an unknown agent");

// Directory changes.
const titled = cli(["new", "--title", "titled at creation"]);
expectExit(titled, 0, "new --title");
const titledId = titled.stdout.trim();
check(cli(["ls"]).stdout.includes(`${titledId}  idle  fake  titled at creation\n`), "new --title names the session");
expectExit(cli(["rm", titledId]), 0, "rm the titled session");
const created = cli(["new"]);
expectExit(created, 0, "new");
const fresh = created.stdout.trim();
check(/^[0-9a-f-]{36}$/.test(fresh), "new prints the session", created.stdout);
expectExit(cli(["rename", fresh, "--title", "cli title"]), 0, "rename");
check(cli(["ls"]).stdout.includes(`${fresh}  idle  fake  cli title\n`), "ls shows the title");
expectExit(cli(["archive", fresh]), 0, "archive");
check(!cli(["ls"]).stdout.includes(fresh) && cli(["ls", "--all"]).stdout.includes(`${fresh}  idle archived`),
    "an archived session is listed only with --all");
expectExit(cli(["archive", fresh, "--undo"]), 0, "archive --undo");
const forked = cli(["fork", runningId, "--json"]);
expectExit(forked, 0, "fork");
const fork = forked.lines()[0];
check(fork.type === "forked" && fork.session === runningId
    && cli(["ls", "--json"]).lines().some(row => row.session === fork.fork), "fork names a listed session", fork);
// A fresh fork has nothing new to compact; the session with turns has, and
// its compaction runs to the end.
expectExit(cli(["compact", runningId]), 0, "compact");
const compacted = await logShows(runningId, "summary pass");
check(/^· compact .+ \[succeeded\]$/mu.test(compacted), "the compaction succeeded", compacted);

// A backup: export an idle session, delete it, restore it and keep going.
const backup = cli(["run", "--json", "backed up prompt"]).lines();
const backedUp = backup[0].session;
const exported = cli(["export", backedUp, "-o", `${work}/backup.json`, "--json"]);
expectExit(exported, 0, "export");
check((statSync(`${work}/backup.json`).mode & 0o777) === 0o600, "the backup file is private");
const backupDocument = JSON.parse(readFileSync(`${work}/backup.json`, "utf8"));
check(backupDocument.format === "plak-session-export" && backupDocument.version === 16
    && backupDocument.kind === "portable_session" && backupDocument.session === backedUp
    && backupDocument.source.runner.name === "fake" && backupDocument.export.history.segments.length > 0,
"the backup is a version 16 document of the session's root", Object.keys(backupDocument));
const again = cli(["export", backedUp, "-o", `${work}/backup.json`]);
expectExit(again, 2, "export over an existing file");
check(readFileSync(`${work}/backup.json`, "utf8") === JSON.stringify(backupDocument), "the backup was not replaced");
expectExit(cli(["rm", backedUp]), 0, "rm the backed-up session");
const restored = cli(["import", `${work}/backup.json`]);
expectExit(restored, 0, "import");
const restoredId = restored.stdout.trim();
check(/^[0-9a-f-]{36}$/.test(restoredId) && restoredId !== backedUp, "import prints the new session", restored);
// A pending import names only its tree, so the list must say whose it is.
const restoredAgain = cli(["import", `${work}/backup.json`, "--json"]).lines()[0];
check(cli(["ls", "--json"]).lines().some(row => row.tree_id === restoredAgain.tree_id
    && row.session === restoredAgain.session), "ls names the tree of an import", restoredAgain);
expectExit(cli(["rm", restoredAgain.session]), 0, "rm the second import");
// The restored root answers from its seeded history after its source is gone.
expectExit(cli(["send", restoredId, "after restore"]), 0, "send to the restored session");
const restoredLog = await logShows(restoredId, "> after restore\necho after restore\n");
check(restoredLog.includes("> backed up prompt\n"), "the restored transcript keeps the earlier turn", restoredLog);
for (const [label, edit] of [
    ["another home's backup", document => { document.home_id = "other-home"; }],
    ["a workspace the runner no longer admits", document => { document.source.runner.workspace_root = "/gone"; }],
]) {
    const changed = JSON.parse(JSON.stringify(backupDocument));
    edit(changed);
    writeFileSync(`${work}/changed.json`, JSON.stringify(changed), { mode: 0o600 });
    const refusedImport = cli(["import", `${work}/changed.json`]);
    expectExit(refusedImport, 3, "import of " + label);
    oneLine(refusedImport, label);
}
writeFileSync(`${work}/changed.json`, JSON.stringify({ ...backupDocument, version: 14 }), { mode: 0o600 });
expectExit(cli(["import", `${work}/changed.json`]), 2, "import of an unreadable version");
// The previous version passes the command line's envelope check; the host's
// import route refuses to restore it.
writeFileSync(`${work}/changed.json`, JSON.stringify({ ...backupDocument, version: 15 }), { mode: 0o600 });
const previous = cli(["import", `${work}/changed.json`]);
expectExit(previous, 3, "import of a version 15 document");
oneLine(previous, "the version 15 refusal");
check(previous.stderr.includes("version 15 documents were written before the runtime format cut, and this host cannot restore them"),
    "the host names why a version 15 document does not restore", previous.stderr);

// The owner's diagnostics.
const diagnosed = cli(["diagnostics", "--json"]);
expectExit(diagnosed, 0, "diagnostics");
const diagnosis = diagnosed.lines()[0].report;
check(diagnosis.home.wire_proto === 14 && diagnosis.home.export_version === 16 && typeof diagnosis.binary_id === "string"
    && diagnosis.runners.some(row => row.name === "fake" && row.online === true)
    && diagnosis.sessions.some(row => row.session === restoredId && row.undelivered === false)
    && !diagnosis.sessions.some(row => row.session === backedUp), "diagnostics", diagnosis);
const diagnosedText = cli(["diagnostics"]).stdout;
check(/^protocols: wire 14 runner \d+ export 16; settings revision \d+$/m.test(diagnosedText)
    && /^machine fake online /m.test(diagnosedText) && new RegExp(`^session ${restoredId} idle fake /work rev \\d+$`, "m").test(diagnosedText),
"diagnostics prints the report", diagnosedText);

// What the host offers.
const machines = cli(["machines", "--json"]).lines();
check(machines.length === 1 && machines[0].name === "fake" && machines[0].online === true
    && machines[0].channels >= 0 && machines[0].channel_cap === 32 && machines[0].load?.load1 === 0.42, "machines", machines);
const machineLine = cli(["machines"]).stdout;
check(/^fake  online  channels \d+\/32  jobs 0  load 0\.42  mem 3\.0\/16\.0 GiB  roots /mu.test(machineLine),
    "machines shows channels used of the cap and the machine's load", machineLine);
// The machine's directories, as its runner lists them.
const listing = await fetch(control + "/listing", { method: "POST", body: JSON.stringify({ Ok: { roots: ["/work"],
    truncated: false, entries: [{ path: "/work/app", name: "app", root: "/work", is_git: true, is_jj: true },
        { path: "/work/notes", name: "notes", root: "/work", is_git: false, is_jj: false }] } }) });
check(listing.status === 204, "the fake runner's listing scripted", listing.status);
const dirs = cli(["machines", "dirs", "fake"]);
expectExit(dirs, 0, "machines dirs");
check(dirs.stdout === "/work/app  git jj\n/work/notes\n", "machines dirs lists the entries", dirs.stdout);
expectExit(cli(["machines", "dirs", "nosuch"]), 3, "machines dirs of an unpaired machine");
const profiles = cli(["profiles"]);
expectExit(profiles, 0, "profiles");
check(profiles.stdout.includes("* profile main  openrouter/vendor/model-wide\n"), "profiles", profiles.stdout);
// This fixture gateway answers no account status, so no template is evaluated.
check(profiles.stdout.includes("  template coder  openrouter/vendor/model-wide  not_evaluated\n"),
    "profiles list each template with its readiness", profiles.stdout);
// The fixture gateway answers but refuses its account list.
const accounts = cli(["accounts"]);
expectExit(accounts, 3, "accounts on a refusing gateway");
oneLine(accounts, "the gateway refusal");
const read = cli(["settings", "get", "--json"]);
expectExit(read, 0, "settings get");
const document = read.lines()[0];
check(document.revision === "1" && document.document.default_profile.root === "coder", "settings get", document);
writeFileSync(`${work}/settings.json`, read.stdout);
const put = cli(["settings", "put", `${work}/settings.json`]);
expectExit(put, 0, "settings put");
check(put.stdout === "settings revision 2\n", "settings put names the new revision", put.stdout);
const stale = cli(["settings", "put", `${work}/settings.json`]);
expectExit(stale, 3, "settings put over a stale revision");
check(stale.stderr.includes("HTTP 412"), "a stale put says why", stale.stderr);
// A refused document says why: the admission's reason, and the decoder's.
for (const [label, edit, reason] of [
    ["an out-of-range bound", document => { document.max_model_rounds = 0; }, "max_model_rounds is out of range"],
    ["an unknown key", document => { document.unknown_key = true; }, "unknown field `unknown_key`"],
]) {
    const refused = { revision: "2", document: structuredClone(document.document) };
    edit(refused.document);
    writeFileSync(`${work}/refused.json`, JSON.stringify(refused));
    const run = cli(["settings", "put", `${work}/refused.json`]);
    expectExit(run, 3, "settings put of " + label);
    check(run.stderr.includes("HTTP 400") && run.stderr.includes(reason), "settings put of " + label + " says why",
        run.stderr);
}
const schema = cli(["wire", "schema", "--json"]).lines()[0];
check(schema.$schema.includes("2020-12") && schema.binary_id.startsWith("plak/"), "wire schema", Object.keys(schema));
check(cli(["skill"]).stdout.startsWith("---\nname: plak\n"), "skill prints the skill");

// Delete an idle session.
const removed = cli(["rm", first]);
expectExit(removed, 0, "rm");
check(removed.stdout === `deleted ${first}\n`, "rm reports the deletion", removed.stdout);
check(!cli(["ls", "--all", "--json"]).lines().some(row => row.session === first), "the session is gone");
const gone = cli(["log", first]);
expectExit(gone, 2, "log of a deleted session");
oneLine(gone, "an unknown session");

// Bad arguments, an unreachable host and a wrong credential.
const bad = cli(["run", "--bogus", "x"]);
expectExit(bad, 2, "an unknown flag");
oneLine(bad, "the usage error");
expectExit(cli(["log"]), 2, "log without a session");
const closed = await new Promise(resolve => {
    import("node:net").then(({ createServer }) => {
        const server = createServer().listen(0, "127.0.0.1", () => {
            const { port } = server.address();
            server.close(() => resolve(port));
        });
    });
});
expectExit(cli(["host", "add", "down", `http://127.0.0.1:${closed}`, "--bearer-file", `${work}/browser-token`]), 0,
    "host add down");
const down = cli(["--host", "down", "ls"]);
expectExit(down, 6, "an unreachable host");
oneLine(down, "the connect failure");
writeFileSync(`${work}/wrong-token`, "x".repeat(43) + "\n", { mode: 0o600 });
expectExit(cli(["host", "add", "wrong", origin, "--bearer-file", `${work}/wrong-token`]), 0, "host add wrong");
const denied = cli(["--host", "wrong", "status"]);
expectExit(denied, 6, "a wrong credential");
check(denied.stderr.includes("refused the credentials"), "the auth failure says so", denied.stderr);
expectExit(cli(["host", "rm", "down"]), 0, "host rm");
const noOwner = cli(["--host", "wrong", "diagnostics"]);
expectExit(noOwner, 2, "diagnostics without an admin_file");
check(noOwner.stderr.includes("set admin_file"), "the missing owner credential says how to add it", noOwner.stderr);

console.log("PASS cli: every command, a refusal, a timeout and connect failures");
console.log("TRANSCRIPT plak run --json " + JSON.stringify(bash("echo cli-one")));
process.stdout.write(readFileSync(`${work}/run.jsonl`, "utf8"));
