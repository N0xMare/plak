// Match the example SQL port's synchronous operation dispatch. A Rust callback
// reports refusal before JS throws to roll back the transaction.
export function sqlHost(storage) {
    let active = false;
    return (kind, statement, bindings = []) => {
        if (kind === "transaction") {
            if (active) throw new Error("recursive SQL transaction");
            active = true;
            try {
                return storage.transactionSync(() => {
                    if (statement() !== true) throw new Error("SQL transaction refused");
                    return true;
                });
            } finally {
                active = false;
            }
        }
        if (kind === "select") return storage.sql.exec(statement, ...bindings).raw();
        if (kind !== "batch" && kind !== "run") throw new Error("unknown SQL operation");
        if (!active) throw new Error("SQL mutation outside transaction");
        const rows = storage.sql.exec(statement, ...bindings).raw();
        for (const _ of rows) { /* Drain batched DDL and finish writes. */ }
        if (kind === "batch") return null;
        return storage.sql.exec("SELECT changes() AS changed").one().changed;
    };
}

export function alarmHost(storage) {
    return {
        get: () => storage.getAlarm(),
        set: time => storage.setAlarm(time),
        clear: () => storage.deleteAlarm(),
    };
}

export function socketHost(ctx) {
    return {
        accept(socket, attachment, tags) {
            ctx.acceptWebSocket(socket, tags);
            socket.serializeAttachment(attachment);
        },
        sockets: tag => ctx.getWebSockets(tag),
        attachment: socket => socket.deserializeAttachment(),
    };
}

export function objectStub(namespace, objectKey) {
    return namespace.getByName(objectKey);
}

// The binding and endpoint are fixed by host configuration, not RPC or wire
// input. Only the binding has a route to the gateway; never fall back to fetch.
export function gatewayHost(binding, endpoint) {
    return init => binding.fetch(new Request(endpoint, { ...init, redirect: "manual" }));
}

// Facade runtime scheduling: the isolate's monotonic clock and timers.
export const monotonicMillis = () => performance.now();
export const installTimer = (callback, delay) => setTimeout(callback, delay);
export const clearTimer = id => clearTimeout(id);
