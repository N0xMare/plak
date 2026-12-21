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
        if (kind === "query") return queryRows(storage, statement, bindings, active);
        if (kind !== "batch" && kind !== "run") throw new Error("unknown SQL operation");
        if (!active) throw new Error("SQL mutation outside transaction");
        const rows = storage.sql.exec(statement, ...bindings).raw();
        for (const _ of rows) { /* Drain batched DDL and finish writes. */ }
        if (kind === "batch") return null;
        return storage.sql.exec("SELECT changes() AS changed").one().changed;
    };
}

// One statement Rust already admitted as read-only, inside a transaction
// that rolls back: its column names and at most `limit` rows, or the
// engine's refusal. A BLOB reads as its length. Enforce streaming column,
// per-cell, and total byte caps before serialization so an adversarial query
// cannot exhaust the isolate heap.
function queryRows(storage, statement, limit, active) {
    if (!active) throw new Error("SQL query outside transaction");
    const MAX_COLUMNS = 65;
    const MAX_COLUMN_NAME_CHARS = 129;
    const MAX_CELL_CHARS = 16 * 1024 + 1;
    const MAX_QUERY_BYTES = 128 * 1024;
    const encoder = new TextEncoder();
    const size = value => encoder.encode(JSON.stringify(value)).length;
    const clip = (value, length) => value.slice(0, length).replace(/[\uD800-\uDBFF]$/, "");
    try {
        const cursor = storage.sql.exec(statement);
        const columns = cursor.columnNames
            .slice(0, MAX_COLUMNS)
            .map(name => clip(String(name), MAX_COLUMN_NAME_CHARS));
        const colCount = columns.length;
        const rows = [];
        let remaining = MAX_QUERY_BYTES - size({ kind: "rows", columns, rows });
        for (const row of cursor.raw()) {
            if (rows.length >= limit || remaining < 3) break;
            remaining -= 3;
            const out = [];
            for (let i = 0; i < colCount; i++) {
                const cell = row[i];
                let value = cell instanceof ArrayBuffer ? { blob_bytes: cell.byteLength }
                    : typeof cell === "string" ? clip(cell, MAX_CELL_CHARS) : cell;
                // Leave more than Rust's 64 KiB output budget on overflow,
                // so it still detects and reports truncation.
                let bytes = size(value) + 1;
                if (bytes > remaining && typeof value === "string") {
                    value = clip(value, Math.max(0, Math.floor((remaining - 3) / 6)));
                    bytes = size(value) + 1;
                }
                if (bytes > remaining) { remaining = 0; break; }
                out.push(value);
                remaining -= bytes;
            }
            rows.push(out);
        }
        return JSON.stringify({ kind: "rows", columns, rows });
    } catch (error) {
        return JSON.stringify({ kind: "failed", message: clip(String(error?.message ?? error), 512) });
    }
}

/** Most milliseconds between redeliveries to one destination. */
export const REDELIVERY_CAP_MS = 300_000;

/**
 * The delay before redelivery after `failures` consecutive failures: the
 * first retry stays as fast as before (`base` plus up to `base` of jitter),
 * then each doubles up to five minutes, so an unreachable or refusing peer
 * costs a few alarms an hour rather than one a second.
 */
export function redeliveryDelay(base, failures, random = Math.random) {
    const doubled = base * 2 ** Math.min(Math.max(failures, 1) - 1, 16);
    return Math.min(doubled + Math.floor(random() * base), REDELIVERY_CAP_MS);
}

const REDELIVERY_FAILURES = "plak.redelivery_failures";

/**
 * Consecutive failed deliveries per destination, in the object's key-value
 * storage so the backoff survives eviction; a settled delivery clears its
 * destination. Read once per activation and written only on a change.
 */
export class RedeliveryFailures {
    #storage;
    #counts;

    constructor(storage) {
        this.#storage = storage;
    }

    // Concurrent deliveries share one read.
    #load() {
        this.#counts ??= this.#storage.get(REDELIVERY_FAILURES)
            .then(counts => new Map(Object.entries(counts ?? {})));
        return this.#counts;
    }

    #save(counts) {
        return counts.size ? this.#storage.put(REDELIVERY_FAILURES, Object.fromEntries(counts))
            : this.#storage.delete(REDELIVERY_FAILURES);
    }

    /** Counts one failure for `dst`; the consecutive failures so far. */
    async failed(dst) {
        const counts = await this.#load();
        const failures = (counts.get(dst) ?? 0) + 1;
        counts.set(dst, failures);
        await this.#save(counts);
        return failures;
    }

    /** Each destination's consecutive failures so far. */
    async counts() {
        return new Map(await this.#load());
    }

    /** Clears `dst` after a settled delivery. */
    async settled(dst) {
        const counts = await this.#load();
        if (counts.delete(dst)) await this.#save(counts);
    }
}

// Duplicate deadlines share the in-flight write, including its failure.
export function alarmWriter(storage) {
    let last, pending;
    return {
        fired() { last = undefined; },
        write(at) {
            at ??= null;
            if (last === at) return pending;
            const write = at === null ? storage.deleteAlarm() : storage.setAlarm(at);
            last = at;
            const result = write.catch(error => {
                if (pending === result) last = undefined;
                throw error;
            });
            pending = result;
            return result;
        },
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

// One hosted channel leg on the machine's runner-link object, through the
// cross-script binding. The leg carries only carrier ciphertext.
export async function openRunnerLeg(namespace, deployment, machine, route) {
    if (namespace === undefined) throw new Error("no runner-link binding");
    const stub = namespace.get(namespace.idFromName(deployment + "/" + machine));
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), 16_000);
    const response = await stub.fetch("https://runner-link.invalid/hosted", {
        signal: controller.signal,
        headers: { upgrade: "websocket", "plak-link-hosted": JSON.stringify({ route }) },
    }).finally(() => clearTimeout(timer));
    const socket = response.webSocket;
    if (response.status === 429) {
        // The runner's channels are all in use: a refusal the line retries
        // shortly, apart from its failures.
        const { used, cap } = await response.json().catch(() => ({}));
        const busy = new Error(Number.isSafeInteger(used) && Number.isSafeInteger(cap)
            ? `the runner has no free channel (${used} of ${cap} in use)` : "the runner has no free channel");
        busy.name = "RunnerBusy";
        throw busy;
    }
    if (!socket) throw new Error("runner relay refused the leg: " + response.status);
    socket.accept();
    // Binary chunks must arrive synchronously and in order, not as Blobs.
    socket.binaryType = "arraybuffer";
    // Rust attaches listeners in the promise continuation. A timed-out or
    // cancelled open leaves the socket unclaimed at the next task.
    const unclaimed = setTimeout(() => socket.close(1000, "runner open cancelled"), 0);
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
            clearTimeout(unclaimed);
            socket.addEventListener("message", guarded(event => message(event.data)));
            socket.addEventListener("close", guarded(() => closed()));
            socket.addEventListener("error", guarded(() => closed()));
        },
    };
}
