import { sqlHost } from "./sql.mjs";

// Both harnesses drive the same Rust tree and inspect the committed SQL
// boundary. Only the test sets counters directly, past Number's exact range.
export function testTree(storage, TreeProof, stage) {
    let injected = 0;
    let rollback = false;
    const {host, metrics} = sqlHost(storage, statement => {
        if (rollback && statement.startsWith("INSERT INTO agent_tree_epochs")) {
            injected++;
            throw new Error("injected epoch-row failure after the mail write");
        }
    }, () => false);
    const proof = new TreeProof(host);
    try {
        if (stage === "reopen") return JSON.parse(proof.inspect());
        const seeded = JSON.parse(proof.seed());
        rollback = true;
        const rolledBack = JSON.parse(proof.modify(true, false));
        rollback = false;
        const oversized = JSON.parse(proof.modify(true, true));
        const alongside = JSON.parse(proof.rollback_alongside());
        const committed = JSON.parse(proof.modify(false, false));
        const takeover = new TreeProof(host);
        try {
            const stale = proof.refuses_stale(takeover);
            storage.transactionSync(() => {
                for (const _ of storage.sql.exec(
                    "UPDATE cloud_admission SET generation=X'0020000000000001'"
                ).raw()) { /* drain cursor */ }
            });
            const wide = new TreeProof(host);
            try {
                return {
                    seeded, rolledBack, oversized, alongside, committed, stale,
                    wide: JSON.parse(wide.inspect()),
                    injected, rollbacks: metrics.rollbacks,
                };
            } finally {
                wide.free();
            }
        } finally {
            takeover.free();
        }
    } finally {
        proof.free();
    }
}
