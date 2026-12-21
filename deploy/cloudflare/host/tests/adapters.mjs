import assert from "node:assert/strict";
import { alarmWriter, openRunnerLeg, sqlHost } from "../adapters.mjs";

const writes = [];
const alarm = alarmWriter({
    setAlarm: async at => { if (writes.push(at) === 1) throw Error("write failed"); },
    deleteAlarm: async () => writes.push(null),
});
const failed = alarm.write(17);
assert.equal(alarm.write(17), failed);
await assert.rejects(failed, /write failed/);
await alarm.write(17);
await alarm.write(17);
alarm.fired();
await alarm.write(17);
await alarm.write(null);
await alarm.write(undefined);
assert.deepEqual(writes, [17, 17, 17, null]);

for (const text of ["💡", "界", "\0", "\\", "x"]) {
    const row = Array(65).fill(text.repeat(17_000));
    const host = sqlHost({ transactionSync: run => run(),
        sql: { exec: () => ({ columnNames: row, raw: () => [row] }) } });
    host("transaction", () => {
        const reply = host("query", "SELECT", 2);
        assert.ok(Buffer.byteLength(reply) <= 128 * 1024);
        const { rows, columns } = JSON.parse(reply);
        assert.ok([...columns, ...rows[0]].every(value => value.isWellFormed()));
        assert.ok(Buffer.byteLength(reply) > 64 * 1024);
        return true;
    });
}

let closed = 0;
const webSocket = { accept() {}, close() { closed++; }, addEventListener() {}, send() { throw Error("closed"); } };
const relay = { idFromName: name => name, get: () => ({ fetch: async () => ({ webSocket }) }) };
await openRunnerLeg(relay, "deployment", "machine", "route");
const leg = await openRunnerLeg(relay, "deployment", "machine", "route");
leg.listen(() => {}, () => {});
await new Promise(resolve => setTimeout(resolve, 5));
assert.equal(closed, 1);
assert.throws(() => leg.sendBytes(new Uint8Array(1)), /closed/);
assert.throws(() => leg.sendText("message"), /closed/);
