// A session-wide process stop asks every Line, whatever the Lines before it
// answered, and reports a refusal only when every Line refused.
import * as nodeModule from "node:module";
import assert from "node:assert/strict";

// Home's module loads without the Workers runtime or the wasm build: only
// its stop aggregation runs here.
const STUBS = {
    "cloudflare:workers": "export class DurableObject {}",
    "../plakd_cloudflare.js": "const absent = () => { throw new Error('no wasm in this test'); };" +
        "export { absent as HomeActivation, absent as HomeTreeRequest, absent as SessionImport," +
        " absent as initSync, absent as list_runner_directories, absent as prove_runner_pairing," +
        " absent as read_session_workspace, absent as validate_runner_workspace };",
    "../plakd_cloudflare_bg.wasm": "export default null;",
    "../binary-id.mjs": "export const binaryId = () => null;",
};
const hooks = stubs => ({
    resolve(specifier, context, next) {
        if (Object.hasOwn(stubs, specifier)) return { url: "stub:" + specifier, shortCircuit: true };
        return next(specifier, context);
    },
    load(url, context, next) {
        if (url.startsWith("stub:")) return { format: "module", source: stubs[url.slice(5)], shortCircuit: true };
        return next(url, context);
    },
});
if (nodeModule.registerHooks) {
    nodeModule.registerHooks(hooks(STUBS));
} else {
    // Older Node runs loader hooks off thread, from their own source.
    const source = `const hooks = ${hooks.toString()};
        const { resolve, load } = hooks(${JSON.stringify(STUBS)});
        export { resolve, load };`;
    nodeModule.register("data:text/javascript," + encodeURIComponent(source));
}
const { ImportStages, stopEachLine, processGroups, publishDirectory } = await import("../src/home.mjs");

function testPublicationRetry() {
    let revision = 0, fail = true;
    const events = [];
    const activation = { project_directory(encoded) {
        const next = JSON.parse(encoded).revision;
        if (next <= revision) return JSON.stringify(next === revision ? "current" : "unchanged");
        revision = next;
        return JSON.stringify("applied");
    } };
    const wire = { tree_changed(tree) {
        if (fail) { fail = false; throw Error("socket enumeration failed"); }
        events.push(`notified:${tree}`);
    } };
    const publish = revision => {
        const frame = { stream: { src: "tree:a" }, revision, body: {} };
        const reply = publishDirectory(activation, wire, frame, () => events.push("applied"));
        if (["applied", "unchanged"].includes(reply.kind)) events.push(`paid:${revision}`);
    };
    assert.throws(() => publish(2), /socket enumeration/);
    assert.deepEqual(events, ["applied"]);
    publish(2);
    publish(1);
    assert.deepEqual(events, ["applied", "notified:a", "paid:2", "paid:1"]);
}
testPublicationRetry();

async function testImportRecovery() {
    const saved = new Map(), reserved = new Set();
    let interrupt = "stage";
    const storage = {
        sql: { exec: (_, tree) => ({ toArray: () => reserved.has(tree) ? [1] : [] }) },
        get: async key => Array.isArray(key) ? new Map(key.map(k => [k, saved.get(k)])) : saved.get(key),
        async put(key, value) {
            if (typeof key === "string") return saved.set(key, value);
            for (const [k, v] of Object.entries(key)) saved.set(k, v);
            if (interrupt === "stage" && Object.keys(key).length === 8) throw Error("reset");
        },
        async delete(key) {
            if (!Array.isArray(key)) return saved.delete(key);
            for (const k of key) saved.delete(k);
            if (interrupt === "delete") throw Error("reset");
        },
    };
    const text = "a".repeat(128 * 1024 - 1) + "💡" + "b".repeat(1024 * 1024);
    const stage = tree => new ImportStages(storage).stage({ tree, key: "seed", bytes: new TextEncoder().encode(text) },
        () => { reserved.add(tree); if (interrupt === "commit") throw Error("reset"); });
    await assert.rejects(stage("a"), /reset/);
    const imports = new ImportStages(storage);
    await imports.resume();
    assert.equal(saved.size, 0);
    interrupt = "commit";
    await assert.rejects(stage("b"), /reset/);
    await imports.resume();
    interrupt = null;
    await stage("c");
    await imports.release("b");
    assert.equal(await imports.read("seed"), text);
    saved.delete("plak:import:seed:1");
    await assert.rejects(imports.read("seed"), /missing import chunk/);
    interrupt = "delete";
    await assert.rejects(imports.release("c"), /reset/);
    assert.ok(saved.has("plak:import-tree:c"));
    interrupt = null;
    await new ImportStages(storage).resume();
    assert.equal(saved.size, 0);
    assert.equal(await imports.read("seed"), null);
}

await testImportRecovery();

function check(condition, message, value) {
    if (!condition) throw new Error(message + (value === undefined ? "" : ": " + JSON.stringify(value)));
}

/** Stops `lines`, each answering as `answers` says, and returns the kind and the Lines asked. */
async function stop(lines, answers) {
    const asked = [];
    const kind = await stopEachLine(lines, async line => {
        asked.push(line);
        const answer = answers[line];
        if (answer instanceof Error) throw answer;
        return { kind: answer };
    });
    return { kind, asked };
}

export async function testHomeStops() {
    const root = { name: "root-alias", runner_id: "m1" };
    const targets = { one: { agent: "root", machine: "m1" }, two: { agent: "c1", machine: "m2" },
        three: { agent: "c2", machine: "m1" } };
    const groups = processGroups(targets, root, [{ name: "other", machine: "m2" }]);
    check(groups.length === 2 && groups[0].lines.three === "c2" && !groups[0].lines.two
        && groups[1].name === "other" && groups[1].lines.two === "c1", "grouped by pin", groups);
    let refusedMissing = false;
    try { processGroups(targets, root, []); } catch { refusedMissing = true; }
    check(refusedMissing, "never omit a missing machine");
    let active = 0, peak = 0;
    await stopEachLine(Array(257).fill("line"), async () => {
        peak = Math.max(peak, ++active);
        await Promise.resolve();
        active--;
        return { kind: "accepted" };
    });
    check(peak > 1 && peak <= 6, "bounded concurrency", peak);
    const lines = ["a", "b", "c"];
    // Line 2 of 3 refuses: the third is still asked, and the stop the
    // others took is not reported as a refusal.
    const partial = await stop(lines, { a: "accepted", b: "refused", c: "accepted" });
    check(partial.kind === "unknown" && partial.asked.join() === "a,b,c", "a refusal on line 2", partial);
    const first = await stop(lines, { a: "refused", b: "accepted", c: "accepted" });
    check(first.kind === "unknown" && first.asked.length === 3, "a refusal on line 1", first);
    // Only definite refusals from every Line are a refusal.
    const refused = await stop(lines, { a: "refused", b: "refused", c: "refused" });
    check(refused.kind === "refused" && refused.asked.length === 3, "every Line refused", refused);
    // A failed RPC may have reached its Line.
    const lost = await stop(lines, { a: "refused", b: new Error("connection reset"), c: "refused" });
    check(lost.kind === "unknown" && lost.asked.length === 3, "a lost stop is unknown", lost);
    const old = await stop(lines, {
        a: new Error("does not implement stopProcesses"), b: new Error("does not implement"),
        c: new Error("Does not implement it"),
    });
    check(old.kind === "not_served", "no Line serves stops", old);
    check((await stop(lines, { a: "accepted", b: "accepted", c: "accepted" })).kind === "accepted",
        "every Line stopped");
    check((await stop([], {})).kind === "accepted", "no Line to stop");
}

await testHomeStops();
console.log("PASS cloudflare-host session-wide process stop (Node)");
