// The redelivery backoff Tree and Home share: exponential from the fast
// first retry to the five-minute cap. Durable failure counters live in
// SQLite (`plakd-core` unit tests cover persistence and settlement reset).
import { REDELIVERY_CAP_MS, redeliveryDelay } from "../adapters.mjs";

function check(condition, message, value) {
    if (!condition) throw new Error(message + (value === undefined ? "" : ": " + JSON.stringify(value)));
}

export function testBackoff() {
    const delays = Array.from({ length: 11 }, (_, index) => redeliveryDelay(1000, index + 1, () => 0));
    check(JSON.stringify(delays) === JSON.stringify(
        [1000, 2000, 4000, 8000, 16000, 32000, 64000, 128000, 256000, 300000, 300000]), "doubling to the cap", delays);
    check(redeliveryDelay(2000, 1, () => 0.9999) === 3999, "the first retry keeps its jitter");
    check(redeliveryDelay(1000, 10, () => 0.9999) === REDELIVERY_CAP_MS, "jitter never passes the cap");
    check(redeliveryDelay(1000, 1_000_000, () => 0) === REDELIVERY_CAP_MS, "a long outage stays at the cap");
    console.log("PASS cloudflare-host redelivery backoff");
}

testBackoff();
