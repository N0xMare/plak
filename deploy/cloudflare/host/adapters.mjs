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

// One hosted channel leg on the machine's runner-link object, through the
// cross-script binding. The leg carries only carrier ciphertext.
export async function openRunnerLeg(namespace, deployment, machine, route) {
    if (namespace === undefined) throw new Error("no runner-link binding");
    const stub = namespace.get(namespace.idFromName(deployment + "/" + machine));
    const response = await stub.fetch("https://runner-link.invalid/hosted", {
        headers: { upgrade: "websocket", "plak-link-hosted": JSON.stringify({ route }) },
    });
    const socket = response.webSocket;
    if (!socket) throw new Error("runner relay refused the leg: " + response.status);
    socket.accept();
    // Binary chunks must arrive synchronously and in order, not as Blobs.
    socket.binaryType = "arraybuffer";
    const guarded = callback => (...args) => {
        try { callback(...args); } catch { /* The channel was released. */ }
    };
    return {
        sendText: text => socket.send(text),
        sendBytes: bytes => socket.send(bytes.slice()),
        close: () => {
            try { socket.close(1000, "runner channel closed"); } catch { /* Already closed. */ }
        },
        listen(message, closed) {
            socket.addEventListener("message", guarded(event => message(event.data)));
            socket.addEventListener("close", guarded(() => closed()));
            socket.addEventListener("error", guarded(() => closed()));
        },
    };
}
