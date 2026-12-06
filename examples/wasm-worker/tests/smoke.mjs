import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { copyFile, mkdir, readdir, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";
import { checkLine } from "./line-proof.mjs";
import { assertTree } from "./assert-tree.mjs";

const [workerd, bundle] = process.argv.slice(2);
const example = new URL("../", import.meta.url);
await copyFile(new URL("worker.mjs", example), join(bundle, "worker.mjs"));
await copyFile(new URL("sql.mjs", example), join(bundle, "sql.mjs"));
await copyFile(new URL("chunk-proof.mjs", example), join(bundle, "chunk-proof.mjs"));
await copyFile(new URL("tree-proof.mjs", example), join(bundle, "tree-proof.mjs"));
await copyFile(new URL("tests/upstream.mjs", example), join(bundle, "upstream.mjs"));
await copyFile(new URL("tests/gateway.mjs", example), join(bundle, "gateway-fixture.mjs"));
await copyFile(new URL("tests/provider-fixture.mjs", example), join(bundle, "provider-fixture.mjs"));
const wasm = "plakous_wasm_worker_bg.wasm";
const snippets = (await readdir(join(bundle, "snippets"), { recursive: true }))
    .filter(name => name.endsWith(".mjs") || name.endsWith(".js"))
    .map(name => name.replaceAll("\\", "/"));
const modules = [
    ["worker.mjs", "esModule"],
    ["sql.mjs", "esModule"],
    ["chunk-proof.mjs", "esModule"],
    ["gateway.mjs", "esModule"],
    ["tree-proof.mjs", "esModule"],
    ["plakous_wasm_worker.js", "esModule"],
    [wasm, "wasm"],
    ...snippets.map(name => ["snippets/" + name, "esModule"]),
].map(([name, type]) => '(' + type + ' = embed "' + name + '", name = "' + name + '")').join(", ");

async function run(mode, checkDurable) {
    // Each transport proof runs in a fresh session object on its own disk.
    const directory = checkDurable ? "durable" : "proof-" + mode;
    if (!checkDurable) await mkdir(join(bundle, directory));
    const storage = 'durableObjectStorage = (localDisk = "disk"), durableObjectNamespaces = [' +
        '(className = "DurableSessionProof", uniqueKey = "offline-durable-session", enableSql = true), ' +
        '(className = "DurableTreeProof", uniqueKey = "offline-durable-tree", enableSql = true)], ';
    const binding = ', (name = "SESSIONS", durableObjectNamespace = "DurableSessionProof"), ' +
        '(name = "TREES", durableObjectNamespace = "DurableTreeProof")';
    const disk = '(name = "disk", disk = (path = "' + directory + '", writable = true)), ';
    const config = 'using Workerd = import "/workerd/workerd.capnp";\n' +
        "const config :Workerd.Config = (" +
        "services = [" + disk +
        '(name = "proof", worker = (compatibilityDate = "2026-11-29", globalOutbound = "fixture", ' +
        storage + 'bindings = [(name = "OFFLINE_PROOF", text = "enabled"), (name = "GATEWAY", service = "gateway")' + binding + '], modules = [' + modules + '])), ' +
        '(name = "gateway", worker = (compatibilityDate = "2026-11-29", ' +
        'modules = [(name = "gateway-fixture.mjs", esModule = embed "gateway-fixture.mjs"), ' +
        '(name = "provider-fixture.mjs", esModule = embed "provider-fixture.mjs"), ' +
        '(name = "upstream.mjs", esModule = embed "upstream.mjs")])), ' +
        '(name = "fixture", worker = (compatibilityDate = "2026-11-29", ' +
        'bindings = [(name = "CASE", text = "' + mode + '")], ' +
        'modules = [(name = "upstream.mjs", esModule = embed "upstream.mjs")]))], ' +
        'sockets = [(name = "proof", address = "127.0.0.1:0", http = (), service = "proof"), ' +
        '(name = "fixture", address = "127.0.0.1:0", http = (), service = "fixture")]);\n';
    await writeFile(join(bundle, "smoke.capnp"), config);

    const child = spawn(workerd, ["serve", "--control-fd", "3", "smoke.capnp", "config"], {
        cwd: bundle,
        stdio: ["ignore", "ignore", "pipe", "pipe"],
    });
    let stderr = "";
    child.stderr.setEncoding("utf8");
    child.stderr.on("data", text => { stderr = (stderr + text).slice(-8192); });
    const exited = new Promise((resolve, reject) => {
        child.once("error", reject);
        child.once("exit", resolve);
    });
    const startup = new AbortController();
    try {
        const ports = await Promise.race([
            (async () => {
                const ports = new Map();
                for await (const line of createInterface({ input: child.stdio[3] })) {
                    const event = JSON.parse(line);
                    if (event.event === "listen") ports.set(event.socket, event.port);
                    if (ports.has("proof") && ports.has("fixture")) return ports;
                }
                throw new Error("workerd control pipe closed");
            })(),
            exited.then(code => { throw new Error("workerd exited during setup: " + code); }),
            sleep(30_000, null, { signal: startup.signal }).then(() => { throw new Error("workerd listen timeout"); }),
        ]);
        startup.abort();
        const local = (service, pathname) => "http://127.0.0.1:" + ports.get(service) + pathname;
        if (checkDurable) {
            return await checkDurable(async (stage, locator, line) => {
                const query = new URLSearchParams({stage});
                if (locator) query.set("locator", locator);
                if (line) query.set("line", line.name);
                if (line?.seed) query.set("seed", line.seed);
                const response = await fetch(local("proof", "/durable?" + query), {
                    signal: AbortSignal.timeout(15000),
                    ...(line ? {method: "POST", body: JSON.stringify(line.input ?? null)} : {}),
                });
                const report = await response.text();
                assert.equal(response.status, 200, report);
                const value = JSON.parse(report);
                const {locator: _, history: _history, ...evidence} = value;
                console.log("workerd durable " + stage + " passed: " + JSON.stringify(evidence));
                return value;
            }, async () => (await fetch(local("fixture", "/counts"))).json(), async stage => {
                const response = await fetch(local("proof", "/tree?stage=" + stage), {signal: AbortSignal.timeout(15000)});
                const report = await response.text();
                assert.equal(response.status, 200, report);
                console.log("workerd coordinator tree " + stage + " passed");
                return JSON.parse(report);
            });
        }
        if (mode === "normal") {
            for (let i = 0; i < 2; i += 1) {
                const gateway = await fetch(local("proof", "/gateway-proof"), { signal: AbortSignal.timeout(15000) });
                const report = await gateway.text();
                assert.ok(!report.includes("offline-gateway-fixture"), "proof exposed a caller key");
                assert.equal(gateway.status, 200, report);
                assert.deepEqual(JSON.parse(report), { version: 3, relayed: true });
            }
            console.log("workerd gateway binding passed twice (v3, streamed relay)");
            const providers = await fetch(local("proof", "/provider-proof"), { signal: AbortSignal.timeout(30000) });
            const providerReport = await providers.text();
            assert.equal(providers.status, 200, providerReport);
            assert.deepEqual(JSON.parse(providerReport), {
                completed: 6, refused: 6, cancelled: 6, deadline: 2, wrongUrl: 1, invalid: 0,
            });
            const direct = await fetch(local("fixture", "/counts"), { signal: AbortSignal.timeout(1000) });
            assert.equal((await direct.json()).requests, 0, "provider routes used direct outbound Fetch");
            console.log("workerd gateway-custodied routes passed: " + providerReport);
        }
        const response = await fetch(local("proof", "/proof"), { signal: AbortSignal.timeout(15000) });
        const report = await response.text();
        assert.ok(!report.includes("offline-fixture-only"), "proof exposed credential material");
        const negative = ["malformed", "truncated", "redirect"].includes(mode);
        if (!negative) {
            assert.equal(response.status, 200, report);
            assert.deepEqual(JSON.parse(report), {
                created: true, completed: 2, readback: ["first question", "first café"],
                usage_reports: 2, cancelled: 1, observed_stream_before_cancel: true,
            });
        } else {
            assert.equal(response.status, 500, report);
            const expected = {
                malformed: /malformed Responses JSON event/,
                truncated: /stream|terminal/i,
                redirect: /Responses HTTP request failed/,
            };
            assert.match(report, expected[mode]);
        }
        let counts;
        for (let attempt = 0; attempt < 20; attempt++) {
            const response = await fetch(local("fixture", "/counts"), { signal: AbortSignal.timeout(1000) });
            counts = await response.json();
            if (negative || counts.cancelled === 1) break;
            await sleep(25);
        }
        const { retryDelayMs, ...requestCounts } = counts;
        if (mode === "retry") {
            assert.ok(retryDelayMs >= 2900, "HTTP-date retry dispatched after only " + retryDelayMs + " ms");
        }
        assert.deepEqual(requestCounts, {
            requests: negative ? 1 : mode === "retry" ? 4 : 3,
            cancelled: negative ? 0 : 1, rejected: 0,
        });
        const size = (await stat(join(bundle, wasm))).size;
        console.log("workerd " + mode + " passed: " + report + "; upstream " + JSON.stringify(counts) +
            "; linked WASM " + size + " bytes");
    } catch (error) {
        throw new Error((String(error) + "\n" + stderr).replaceAll("offline-fixture-only", "<redacted>"));
    } finally {
        startup.abort();
        if (child.exitCode === null && child.signalCode === null) child.kill();
        const settled = await Promise.race([exited.then(() => true), sleep(500).then(() => false)]);
        if (!settled) {
            child.kill("SIGKILL");
            await exited;
        }
    }
}

for (const mode of ["normal", "retry", "malformed", "truncated", "redirect"]) await run(mode);
await mkdir(join(bundle, "durable"));
await run("durable-gateway", async (request, counts) => {
    const turn = await request("gateway");
    assert.deepEqual(turn.readback, ["first question", "first café"]);
    assert.ok(turn.feed >= 3);
    assert.deepEqual(turn.relay, {
        completed: 1, refused: 0, cancelled: 0, deadline: 0, wrongUrl: 0, invalid: 0,
    });
    assert.equal((await counts()).requests, 0, "durable turn used direct outbound Fetch");
});
const {created, tree} = await run("durable-create", async (request, counts, treeRequest) => {
    const tree = await treeRequest("create");
    assertTree(tree);
    const rolledBack = await request("rollback");
    assert.equal(rolledBack.refused, true);
    assert.ok(rolledBack.rollbacks >= 1);
    assert.ok(rolledBack.injectedCheckpointFailures >= 1);
    const created = await request("create");
    assert.ok(created.feed >= 3);
    assert.equal(created.lostAcknowledgements, 1);
    assert.ok(created.receiptLookupsAfterLoss >= 1);
    assert.equal((await counts()).requests, 1);
    return {created, tree};
});
// The previous workerd process is gone. Reuse only the persisted database and
// the locator returned by the first request, never a JS or Wasm store handle.
await run("durable-reopen", async (request, counts, treeRequest) => {
    assert.deepEqual(await treeRequest("reopen"), {
        ...tree.wide, activation: "9007199254740995", fence: "9007199254740995",
    });
    const reopened = await request("reopen", created.locator);
    assert.deepEqual(reopened.readback, ["first question", "first café"]);
    assert.equal(reopened.before, created.feed);
    assert.ok(reopened.after > reopened.before);
    assert.equal((await counts()).requests, 1);
    const stale = await request("stale");
    assert.equal(stale.stale_release, "Ownership");
    assert.equal((await counts()).requests, 1);
});
const interrupted = await run("durable-reset", async (request, counts) => {
    const cut = await request("interrupt");
    assert.equal((await counts()).requests, 1);
    return cut;
});
await run("durable-reset", async (request, counts) => {
    const recovered = await request("recover", interrupted.locator);
    assert.equal(recovered.terminal, "cancelled");
    assert.equal(recovered.claim, "model_request");
    assert.equal(BigInt("0x" + recovered.fence), BigInt("0x" + interrupted.fence) + 1n);
    assert.equal((await counts()).requests, 0);

    const takeover = await request("takeover");
    assert.equal(takeover.stale_commit, true);
    assert.ok(takeover.rollbacks > 0);
    assert.equal(takeover.feed, recovered.feed);
    assert.equal(takeover.terminal, recovered.terminal);
    assert.equal(takeover.claim, recovered.claim);
    assert.equal((await counts()).requests, 1);
});
await run("durable-settle", async (request, counts) => {
    const chunks = await request("chunks");
    assert.ok(chunks.objectBytes > 8 * 1024 * 1024);
    assert.equal(chunks.orphanBytes, 51);
    assert.equal((await counts()).requests, 0);
    const settled = await request("settlement");
    assert.ok(settled.feed >= 3);
    assert.equal((await counts()).requests, 1);
});
await checkLine(phase => run("durable-line", (request, counts) =>
    phase((name, stage, input, seed) => request("line-" + stage, undefined, {name, input, seed}), counts)));
