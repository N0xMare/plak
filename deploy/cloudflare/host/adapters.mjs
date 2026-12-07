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

const MCP_HEAD_BYTES = 64 * 1024;
let mcpBindings;

// The deployment's bindings, installed once per isolate, so an MCP server
// named by `LINE_TOOLS` reaches its configured service binding.
export function installMcpBindings(env) {
    mcpBindings ??= env;
}

// One Streamable HTTP exchange with an MCP server: over the named service
// binding, or over Fetch when the server names none.
export function prepareMcp(binding, method, url, fields, body) {
    const target = binding === "" ? globalThis : mcpBindings?.[binding];
    if (typeof target?.fetch !== "function") throw new Error("mcp server binding is not configured");
    const controller = new AbortController();
    const request = new Request(url, {
        method,
        headers: new Headers(fields),
        body: body.length === 0 ? undefined : body.slice(),
        redirect: "manual",
        signal: controller.signal,
    });
    return { target, request, controller, reader: null, ended: false };
}

export async function mcpHead(exchange) {
    const request = exchange.request;
    if (!request || exchange.ended) throw new Error("mcp exchange closed");
    exchange.request = null;
    const response = await exchange.target.fetch(request);
    if (exchange.ended) {
        await response.body?.cancel();
        throw new Error("mcp exchange closed");
    }
    exchange.reader = response.body?.getReader() ?? null;
    const headers = [];
    let size = 0;
    for (const [name, value] of response.headers) {
        size += name.length + value.length + 4;
        if (size > MCP_HEAD_BYTES) throw new Error("mcp response headers exceed their bound");
        headers.push([name, value]);
    }
    return [response.status, headers];
}

export async function mcpChunk(exchange) {
    const reader = exchange.reader;
    if (!reader) return null;
    const { done, value } = await reader.read();
    if (exchange.ended) return null;
    if (done) {
        reader.releaseLock();
        exchange.reader = null;
        exchange.ended = true;
        return null;
    }
    return value;
}

export function abortMcp(exchange) {
    if (exchange.ended) return;
    exchange.ended = true;
    exchange.controller.abort();
    const reader = exchange.reader;
    exchange.reader = null;
    if (reader) void reader.cancel().catch(() => {}).finally(() => reader.releaseLock());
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
