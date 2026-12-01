import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { copyFile, readdir, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";

const [workerd, bundle] = process.argv.slice(2);
const example = new URL("../", import.meta.url);
await copyFile(new URL("worker.mjs", example), join(bundle, "worker.mjs"));
await copyFile(new URL("tests/upstream.mjs", example), join(bundle, "upstream.mjs"));
const wasm = "plakous_wasm_worker_bg.wasm";
const snippets = (await readdir(join(bundle, "snippets"), { recursive: true }))
    .filter(name => name.endsWith(".mjs") || name.endsWith(".js"))
    .map(name => name.replaceAll("\\", "/"));
const modules = [
    ["worker.mjs", "esModule"],
    ["plakous_wasm_worker.js", "esModule"],
    [wasm, "wasm"],
    ...snippets.map(name => ["snippets/" + name, "esModule"]),
].map(([name, type]) => '(' + type + ' = embed "' + name + '", name = "' + name + '")').join(", ");

async function run(mode) {
    const config = 'using Workerd = import "/workerd/workerd.capnp";\n' +
        "const config :Workerd.Config = (" +
        "services = [" +
        '(name = "proof", worker = (compatibilityDate = "2026-11-29", globalOutbound = "fixture", ' +
        'bindings = [(name = "OFFLINE_PROOF", text = "enabled")], modules = [' + modules + '])), ' +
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
