import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { DatabaseSync } from "node:sqlite";
import { sqlHost } from "../sql.mjs";
import upstream from "./upstream.mjs";
import { journalGateway } from "./gateway.mjs";
import { checkChunks, fillOrdinaryBudget } from "../chunk-proof.mjs";
import { testTree } from "../tree-proof.mjs";
import { assertTree } from "./assert-tree.mjs";
import { checkLine } from "./line-proof.mjs";

// Transport-limit and wide-integer harness, not an emulation of the DO engine.
const maxValue = 2_000_000;
const readCell = value => typeof value === "bigint" ? Number(value) :
    value instanceof Uint8Array ? value.slice().buffer : value;

function cellBytes(value) {
    if (typeof value === "string") return Buffer.byteLength(value);
    if (value instanceof ArrayBuffer || value instanceof Uint8Array) return value.byteLength;
    return value === null ? 0 : 8;
}

function checkCells(cells) {
    assert.ok(cells.every(value => cellBytes(value) <= maxValue));
}

function inMemoryStorage(db) {
    return {
        transactionSync(callback) {
            db.exec("BEGIN IMMEDIATE");
            try {
                const result = callback();
                db.exec("COMMIT");
                return result;
            } catch (error) {
                db.exec("ROLLBACK");
                throw error;
            }
        },
        sql: {
            exec(sql, ...bindings) {
                assert.doesNotMatch(sql.trimStart(), /^(BEGIN|COMMIT|ROLLBACK|SAVEPOINT|RELEASE|END)\b/i);
                assert.ok(Buffer.byteLength(sql) <= 100_000);
                assert.ok(bindings.length <= 100);
                assert.ok(bindings.every(value => {
                    if (value === null) return true;
                    if (typeof value === "string") return Buffer.byteLength(value) <= maxValue;
                    if (value instanceof ArrayBuffer) return value.byteLength <= maxValue;
                    return Number.isSafeInteger(value);
                }));
                if (sql.trimEnd().endsWith(";") && bindings.length === 0) {
                    db.exec(sql);
                    return {raw: () => []};
                }
                const stmt = db.prepare(sql);
                const args = bindings.map(value => value instanceof ArrayBuffer ? new Uint8Array(value) : value);
                stmt.setReadBigInts(true);
                return {
                    one() {
                        const row = stmt.get(...args);
                        checkCells(Object.values(row));
                        return Object.fromEntries(Object.entries(row).map(([key, value]) => [key, readCell(value)]));
                    },
                    *raw() {
                        stmt.setReturnArrays(true);
                        for (const row of stmt.iterate(...args)) {
                            checkCells(row);
                            yield row.map(readCell);
                        }
                    },
                };
            },
        },
    };
}

async function testSqlPort(bundle) {
    const {default: init, DurableProof, TreeProof} = await import(pathToFileURL(join(bundle, "plakous_wasm_worker.js")));
    await init({module_or_path: await readFile(join(bundle, "plakous_wasm_worker_bg.wasm"))});
    const treeDb = new DatabaseSync(":memory:");
    try {
        const storage = inMemoryStorage(treeDb);
        const proof = testTree(storage, TreeProof, "create");
        assertTree(proof);
        assert.deepEqual(testTree(storage, TreeProof, "reopen"), {
            ...proof.wide, activation: "9007199254740995", fence: "9007199254740995",
        });
    } finally {
        treeDb.close();
    }
    // Any dispatch here is a fixture failure, not permission to use Fetch.
    const originalFetch = globalThis.fetch;
    let requests = 0;
    globalThis.fetch = () => { requests++; throw new Error("unexpected dispatch"); };
    const db = new DatabaseSync(":memory:");
    const interrupted = new DatabaseSync(":memory:");
    const journal = new DatabaseSync(":memory:");
    const cancelledJournal = new DatabaseSync(":memory:");
    const chunks = new DatabaseSync(":memory:");
    const saturated = new DatabaseSync(":memory:");
    const lineStores = new Map(["source", "target"].map(name => [name, new DatabaseSync(":memory:")]));
    try {
        const storage = inMemoryStorage(db);
        // Host-owned tables must not prevent fresh session-schema admission.
        db.exec('CREATE TABLE "_cf_KV"(key TEXT PRIMARY KEY);');
        assert.equal(Array.from(storage.sql.exec(
            "SELECT zeroblob(1000000), zeroblob(1000000)"
        ).raw()).length, 1);
        let injectedCheckpointFailures = 0;
        const rollback = sqlHost(storage, sql => {
            if (sql.startsWith("INSERT INTO checkpoints")) {
                injectedCheckpointFailures++;
                throw new Error("injected failure");
            }
        }, () => false);
        assert.deepEqual(JSON.parse(await new DurableProof(rollback.host).run("rollback")), {refused: true});
        assert.ok(rollback.metrics.rollbacks > 0);
        assert.ok(injectedCheckpointFailures > 0);
        for (const table of ["sessions", "checkpoints", "runtime_objects", "create_receipts", "session_feed"]) {
            assert.equal(db.prepare("SELECT count(*) AS count FROM " + table).get().count, 0);
        }
        let checkpointWritten = false;
        let oversizedReads = 0;
        const oversize = sqlHost(storage, sql => {
            if (sql.startsWith("INSERT INTO checkpoints")) checkpointWritten = true;
        }, () => false);
        function oversizedCell(kind, statement, bindings) {
            const result = oversize.host(kind, statement, bindings);
            if (kind === "select" && statement.includes("CAST(sessions AS TEXT)")) {
                // This projected row exceeds the write budget, but every cell fits.
                return (function* () {
                    for (const row of result) yield [...row, new ArrayBuffer(maxValue)];
                })();
            }
            if (checkpointWritten && kind === "select" && statement.includes("CAST(feed_retained_from AS TEXT)")) {
                return (function* () {
                    for (const row of result) {
                        oversizedReads++;
                        yield [...row, new ArrayBuffer(maxValue + 1)];
                    }
                })();
            }
            return result;
        }
        assert.deepEqual(JSON.parse(await new DurableProof(oversizedCell).run("rollback")), {refused: true});
        assert.ok(oversizedReads > 0);
        assert.ok(oversize.metrics.rollbacks > 0);
        for (const table of ["sessions", "branches", "checkpoints", "runtime_objects",
            "runtime_object_chunks", "create_receipts", "session_feed"]) {
            assert.equal(db.prepare("SELECT count(*) AS count FROM " + table).get().count, 0);
        }
        // SQLite schema counters and the feed sequence cross the JS precision
        // limit; the host converts raw integer cells to Number like workerd.
        let releaseCountBeforeReset;
        const releases = () => db.prepare("SELECT count(*) AS count FROM session_feed WHERE change=4").get().count;
        const wide = sqlHost(storage, sql => {
            if (sql.startsWith("INSERT INTO sessions")) {
                db.exec("UPDATE sessions SET feed_retained_from=9007199254740993,feed_tail=9007199254740992");
            }
            if (sql.startsWith("UPDATE session_sql_proof SET generation")) releaseCountBeforeReset = releases();
        }, () => false);
        const {stale_release} = JSON.parse(await new DurableProof(wide.host).run("stale"));
        assert.equal(stale_release, "Ownership");
        const sequence = db.prepare("SELECT CAST(seq AS TEXT) AS seq FROM session_feed ORDER BY seq LIMIT 1").get().seq;
        assert.equal(sequence, "9007199254740993");
        assert.ok(releaseCountBeforeReset > 0);
        assert.equal(releases(), releaseCountBeforeReset);
        assert.equal(db.prepare("SELECT CAST(feed_seq AS TEXT) AS seq FROM create_receipts").get().seq, sequence);
        assert.equal(requests, 0);

        globalThis.fetch = request => {
            requests++;
            return upstream.fetch(request, {CASE: "durable-reset"});
        };
        let oldFence;
        let mutationsBeforeRetirement, retirementDelta;
        const fence = () => interrupted.prepare("SELECT hex(last_fence) AS fence FROM branches").get()?.fence;
        const mutations = () => interrupted.prepare("SELECT semantic_mutations AS n FROM store_meta").get().n;
        const takeover = sqlHost(inMemoryStorage(interrupted), sql => {
            if (sql.startsWith("UPDATE branches SET active_owner=NULL,active_fence=NULL,active_time=NULL,") &&
                sql.includes("WHERE active_owner IS NOT NULL OR released_owner IS NOT NULL")) {
                mutationsBeforeRetirement = mutations();
            }
            if (sql.startsWith("UPDATE session_sql_proof SET generation")) {
                oldFence = fence();
                retirementDelta = mutations() - mutationsBeforeRetirement;
            }
        }, () => false);
        const recovered = JSON.parse(await new DurableProof(takeover.host).run("takeover"));
        assert.equal(recovered.stale_commit, true);
        assert.ok(takeover.metrics.rollbacks > 0);
        assert.equal(recovered.terminal, "cancelled");
        assert.equal(recovered.claim, "model_request");
        assert.equal(interrupted.prepare("SELECT epoch FROM runtime_writer").get().epoch, 39);
        assert.equal(requests, 1);
        assert.equal(BigInt("0x" + fence()), BigInt("0x" + oldFence) + 1n);
        assert.equal(retirementDelta, 1);

        let gateway = journalGateway();
        const { installGatewayBinding } = await import(pathToFileURL(join(bundle, "gateway.mjs")));
        installGatewayBinding({fetch(request) { return gateway.fetch(request); }});
        const reset = new DurableProof(sqlHost(inMemoryStorage(journal), () => {}, () => false).host);
        const recoveredJournal = JSON.parse(await reset.run("journal-takeover"));
        assert.deepEqual(recoveredJournal, {
            terminal: "completed", readback: ["first question", "first café"],
        });
        assert.equal(journal.prepare("SELECT epoch FROM runtime_writer").get().epoch, 40);
        assert.equal(requests, 1);
        assert.deepEqual(gateway.counts, {reserve: 1, relay: 1, attach: 1, cancel: 0});
        gateway = journalGateway();
        const cancelled = new DurableProof(sqlHost(inMemoryStorage(cancelledJournal), () => {}, () => false).host);
        assert.deepEqual(JSON.parse(await cancelled.run("journal-cancel")), {
            terminal: "cancelled", claim: "model_request",
        });
        assert.deepEqual(gateway.counts, {reserve: 1, relay: 1, attach: 1, cancel: 0});

        const chunkStorage = inMemoryStorage(chunks);
        let orphanInjected = false;
        const chunked = new DurableProof(sqlHost(chunkStorage, (sql, bindings) => {
            if (!orphanInjected && sql.startsWith("INSERT INTO runtime_objects(")) {
                const [kind, codec, digest] = bindings;
                // Simulate leftover chunks for the address about to publish.
                const insert = chunks.prepare("INSERT INTO runtime_object_chunks VALUES(?,?,?,?,zeroblob(1))");
                for (const position of [0, 10_000]) {
                    insert.run(kind, codec, new Uint8Array(digest), position);
                }
                orphanInjected = true;
            }
        }, () => false).host);
        const report = await checkChunks(chunkStorage.sql,
            async (stage, locator) => JSON.parse(await chunked.run(stage, locator)));
        assert.ok(report.objectBytes > 8 * 1024 * 1024);
        assert.equal(orphanInjected, true);
        assert.equal(requests, 1);

        const full = inMemoryStorage(saturated);
        let threshold, pressured;
        const settlement = new DurableProof(sqlHost(full, (statement, bindings) => {
            if (fillOrdinaryBudget(full.sql, statement, bindings, threshold)) {
                threshold = undefined;
                pressured = true;
            }
        }, () => false).host);
        threshold = JSON.parse(await settlement.run("limits")).ordinary;
        globalThis.fetch = request => {
            requests++;
            return upstream.fetch(request, {CASE: "durable-settle"});
        };
        const settled = JSON.parse(await settlement.run("settlement"));
        assert.ok(settled.feed >= 3);
        assert.equal(pressured, true);
        assert.equal(requests, 2);

        let lineDispatches = 0;
        globalThis.fetch = request => {
            lineDispatches++;
            return upstream.fetch(request, {CASE: "durable-line"});
        };
        await checkLine(phase => phase(async (name, stage, input, seed) => {
            const db = lineStores.get(name);
            const proof = new DurableProof(sqlHost(inMemoryStorage(db), () => {}, () => false).host, seed);
            try {
                const report = JSON.parse(await proof.run_line(stage, JSON.stringify(input ?? null)));
                if (stage === "prune" && report.removed > 0) {
                    const count = table => db.prepare("SELECT count(*) AS count FROM " + table).get().count;
                    assert.equal(count("pruned_checkpoints"), report.removed);
                    assert.equal(count("branch_horizons"), 1);
                    assert.ok(count("gc_candidates") > 0);
                    assert.ok(db.prepare(`
                        SELECT 1 FROM create_receipts r
                        JOIN checkpoints c USING (checkpoint_id)
                    `).get(), "prune must retain the create receipt's checkpoint");
                }
                if (stage === "reclaim" && db.prepare("SELECT count(*) AS count FROM sessions").get().count === 0) {
                    for (const table of ["runtime_objects", "runtime_object_edges", "runtime_object_chunks",
                        "gc_candidates", "checkpoints", "session_feed", "branch_horizons", "pruned_checkpoints"]) {
                        assert.equal(db.prepare("SELECT count(*) AS count FROM " + table).get().count, 0, table);
                    }
                }
                return report;
            } finally {
                proof.free();
            }
        }));
        assert.equal(lineDispatches, 1);
    } finally {
        globalThis.fetch = originalFetch;
        db.close();
        interrupted.close();
        journal.close();
        cancelledJournal.close();
        chunks.close();
        saturated.close();
        for (const db of lineStores.values()) db.close();
    }
}

await testSqlPort(process.argv[2]);
console.log("Node SQL transport, recovery, checkpoint chunks, settlement reserve, and tree store passed");
