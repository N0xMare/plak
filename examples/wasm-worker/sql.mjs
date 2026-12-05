// All calls are synchronous. A Rust refusal becomes a host exception only
// after the callback returns, so it rolls back without unwinding into Wasm.
export function sqlHost(storage, afterRun, loseAck) {
    const {sql} = storage;
    const metrics = {operations: 0, rollbacks: 0, lostAcknowledgements: 0, receiptLookupsAfterLoss: 0};
    let active = false;
    let committedCheckpoint;
    let lostCheckpoint;
    const host = (kind, statement, bindings) => {
        if (kind === "transaction") {
            if (active) throw new Error("recursive SQL transaction");
            active = true;
            committedCheckpoint = undefined;
            try {
                const committed = storage.transactionSync(() => {
                    if (statement() !== true) {
                        metrics.rollbacks++;
                        throw new Error("Rust SQL transaction refused");
                    }
                    return true;
                });
                if (committedCheckpoint && metrics.lostAcknowledgements === 0 && loseAck()) {
                    lostCheckpoint = committedCheckpoint;
                    metrics.lostAcknowledgements++;
                    throw new Error("injected lost acknowledgement");
                }
                return committed;
            } finally {
                active = false;
            }
        }
        if (kind !== "select" && !active) throw new Error("mutation outside transaction");
        metrics.operations++;
        const cursor = sql.exec(statement, ...bindings);
        if (kind === "select") {
            if (lostCheckpoint && bindings[0] === lostCheckpoint && statement.includes("FROM commit_receipts WHERE checkpoint_id=?1")) {
                metrics.receiptLookupsAfterLoss++;
            }
            return cursor.raw();
        }
        // Drain batched DDL and finish mutations before asking for changes.
        for (const _ of cursor.raw()) { /* no result values */ }
        if (kind === "batch") return null;
        if (kind !== "run") throw new Error("unknown SQL operation");
        const changed = sql.exec("SELECT changes() AS changed").one().changed;
        afterRun(statement, bindings);
        if (statement.startsWith("INSERT INTO commit_receipts")) committedCheckpoint = bindings[0];
        return changed;
    };
    return {host, metrics};
}
