import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { DatabaseSync } from "node:sqlite";
import { sqlHost } from "../sql.mjs";

const maxValue = 8 * 1024 * 1024;
const readCell = value => typeof value === "bigint" ? Number(value) :
    value instanceof Uint8Array ? value.slice().buffer : value;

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
                        return Object.fromEntries(Object.entries(stmt.get(...args)).map(([key, value]) => [key, readCell(value)]));
                    },
                    *raw() {
                        stmt.setReturnArrays(true);
                        for (const row of stmt.iterate(...args)) yield row.map(readCell);
                    },
                };
            },
        },
    };
}

export async function testSqlPort(bundle) {
    const {default: init, run_durable} = await import(pathToFileURL(join(bundle, "plakous_wasm_worker.js")));
    await init({module_or_path: await readFile(join(bundle, "plakous_wasm_worker_bg.wasm"))});
    // Any dispatch here is a fixture failure, not permission to use Fetch.
    const originalFetch = globalThis.fetch;
    let requests = 0;
    globalThis.fetch = () => { requests++; throw new Error("unexpected dispatch"); };
    const db = new DatabaseSync(":memory:");
    try {
        const storage = inMemoryStorage(db);
        let injectedCheckpointFailures = 0;
        const rollback = sqlHost(storage, sql => {
            if (sql.startsWith("INSERT INTO checkpoints")) {
                injectedCheckpointFailures++;
                throw new Error("injected failure");
            }
        }, false);
        assert.deepEqual(JSON.parse(await run_durable(rollback.host, "rollback")), {refused: true});
        assert.ok(rollback.metrics.rollbacks > 0);
        assert.ok(injectedCheckpointFailures > 0);
        for (const table of ["sessions", "checkpoints", "runtime_objects", "create_receipts", "session_feed"]) {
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
        }, false);
        const {stale_release} = JSON.parse(await run_durable(wide.host, "stale"));
        assert.equal(stale_release, "Ownership");
        const sequence = db.prepare("SELECT CAST(seq AS TEXT) AS seq FROM session_feed ORDER BY seq LIMIT 1").get().seq;
        assert.equal(sequence, "9007199254740993");
        assert.ok(releaseCountBeforeReset > 0);
        assert.equal(releases(), releaseCountBeforeReset);
        assert.equal(db.prepare("SELECT CAST(feed_seq AS TEXT) AS seq FROM create_receipts").get().seq, sequence);
        assert.equal(requests, 0);
    } finally {
        globalThis.fetch = originalFetch;
        db.close();
    }
}
