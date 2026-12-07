// The redelivery backoff Tree and Home share: exponential from the fast
// first retry to the five-minute cap, a count that survives eviction, and a
// reset once a delivery settles.
import { REDELIVERY_CAP_MS, RedeliveryFailures, redeliveryDelay } from "../adapters.mjs";

function check(condition, message, value) {
    if (!condition) throw new Error(message + (value === undefined ? "" : ": " + JSON.stringify(value)));
}

function storage() {
    const map = new Map();
    return {
        map,
        get: async key => structuredClone(map.get(key)),
        put: async (key, value) => void map.set(key, structuredClone(value)),
        delete: async key => map.delete(key),
    };
}

export async function testBackoff() {
    const delays = Array.from({ length: 11 }, (_, index) => redeliveryDelay(1000, index + 1, () => 0));
    check(JSON.stringify(delays) === JSON.stringify(
        [1000, 2000, 4000, 8000, 16000, 32000, 64000, 128000, 256000, 300000, 300000]), "doubling to the cap", delays);
    check(redeliveryDelay(2000, 1, () => 0.9999) === 3999, "the first retry keeps its jitter");
    check(redeliveryDelay(1000, 10, () => 0.9999) === REDELIVERY_CAP_MS, "jitter never passes the cap");
    check(redeliveryDelay(1000, 1_000_000, () => 0) === REDELIVERY_CAP_MS, "a long outage stays at the cap");

    const store = storage();
    let failures = new RedeliveryFailures(store);
    check(await failures.failed("tree:a") === 1 && await failures.failed("tree:a") === 2, "counts per failure");
    check(await failures.failed("line:b") === 1, "counts per destination");
    // An evicted object reads its count back and keeps backing off.
    failures = new RedeliveryFailures(store);
    check(await failures.failed("tree:a") === 3, "the count survives eviction");
    await failures.settled("tree:a");
    check(await failures.failed("tree:a") === 1, "a settled delivery resets its destination");
    await failures.settled("tree:a");
    await failures.settled("line:b");
    check(store.map.size === 0, "no failures leave no stored record", [...store.map]);
    console.log("PASS cloudflare-host redelivery backoff");
}

await testBackoff();
