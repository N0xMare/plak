// The `plak` command line against a running CLI-stage host (tests/cli.sh):
// pushes settings, pairs the fake runner, then runs the built binary through
// create, prompt, tool call, wait, log and delete, and checks its stdout,
// stderr and exit codes, including a refusal, a timeout and a failed connect.
// Usage: node cli.mjs <plak> <origin> <control origin> <work dir> <keys JSON>
import { spawnSync } from "node:child_process";
import { readFileSync, statSync, writeFileSync } from "node:fs";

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

const report = async () => (await fetch(control + "/report")).json();
const bash = command => "call:bash " + JSON.stringify({ command });

await setUp();

// Configuration: a default host with a default machine and workspace.
expectExit(cli(["host", "add", "local", origin, "--bearer-file", `${work}/browser-token`,
    "--machine", "fake", "--workspace", "/work", "--profile", "main"]), 0, "host add");
check((statSync(process.env.PLAK_CONFIG).mode & 0o777) === 0o600, "the config file is private");
const hosts = cli(["host", "ls"]);
expectExit(hosts, 0, "host ls");
check(hosts.stdout.startsWith("* local  " + origin), "host ls names the default", hosts.stdout);

const status = cli(["status"]);
expectExit(status, 0, "status");
check(status.stdout.includes("protocol 14") && /machine fake online/.test(status.stdout), "status", status.stdout);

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
const sent = cli(["send", prefix, "second prompt"]);
expectExit(sent, 0, "send");
check(sent.stdout === "echo second prompt\n", "send prints the answer", sent.stdout);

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

// Waiting on an idle session prints its last answer at once.
const waited = cli(["wait", first]);
expectExit(waited, 0, "wait");
check(waited.stdout === "echo second prompt\n", "wait prints the last answer", waited.stdout);
// The newest session by creation is the `-v` run's.
const newest = cli(["wait", "--last"]);
check(newest.code === 0 && newest.stdout === "tool done\n", "wait --last is the newest session", newest);

// A turn that outlasts --timeout: exit 5, and the session keeps running.
// The fake runner runs `sleep 30` for 30 seconds.
const stalled = cli(["run", "--json", "--timeout", "3s", bash("sleep 30")]);
expectExit(stalled, 5, "run --timeout");
oneLine(stalled, "the timeout");
const stall = stalled.lines();
check(stall[0].type === "session" && stall.at(-2)?.outcome === "timeout" && stall.at(-1).type === "error"
    && stall.at(-1).exit === 5, "the timeout's JSON lines", stall);
check(/timed out after 3s; session [0-9a-f-]{36} keeps running; try: plak wait /.test(stalled.stderr),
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

console.log("PASS cli: run, send, wait, log, ls, rm, status, host, refusal, timeout and connect failures");
console.log("TRANSCRIPT plak run --json " + JSON.stringify(bash("echo cli-one")));
process.stdout.write(readFileSync(`${work}/run.jsonl`, "utf8"));
