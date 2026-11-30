const HEAD_MS = 3000;
const IDLE_MS = 2000;
const TOTAL_MS = 8000;
const MAX_CHUNK = 64 * 1024;
const MAX_BODY = 512 * 1024;
const MAX_ERROR_BODY = 16 * 1024;

export const monotonicMillis = () => performance.now();
export const installTimer = (callback, delay) => setTimeout(callback, delay);
export const clearTimer = (id) => clearTimeout(id);

export function prepareFetch(method, url, headers, body) {
    const controller = new AbortController();
    const request = new Request(url, {
        method,
        headers,
        body: body.slice(),
        redirect: "manual",
        signal: controller.signal,
    });
    return { controller, request, start: monotonicMillis(), bytes: 0, reader: null, ended: false };
}

async function bounded(exchange, wait, limit) {
    const left = TOTAL_MS - (monotonicMillis() - exchange.start);
    if (left <= 0 || exchange.ended) {
        abortFetch(exchange);
        throw new Error("Fetch deadline");
    }
    let id;
    try {
        return await Promise.race([
            wait(),
            new Promise((_, reject) => {
                id = setTimeout(() => {
                    abortFetch(exchange);
                    reject(new Error("Fetch deadline"));
                }, Math.min(left, limit));
            }),
        ]);
    } finally {
        clearTimeout(id);
    }
}

export async function responseHead(exchange) {
    const response = await bounded(exchange, () => fetch(exchange.request), HEAD_MS);
    exchange.reader = response.body?.getReader() ?? null;
    exchange.limit = response.ok ? MAX_BODY : MAX_ERROR_BODY;
    const headers = [];
    let size = 0;
    for (const [name, value] of response.headers) {
        size += name.length + value.length + 4;
        if (headers.length === 64 || size > 8192) throw new Error("head limit");
        headers.push([name, value]);
    }
    return [response.status, headers];
}

export async function nextChunk(exchange) {
    if (exchange.reader === null) return null;
    const { done, value } = await bounded(exchange, () => exchange.reader.read(), IDLE_MS);
    if (done) {
        exchange.ended = true;
        exchange.reader.releaseLock();
        exchange.reader = null;
        return null;
    }
    exchange.bytes += value.byteLength;
    if (value.byteLength > MAX_CHUNK || exchange.bytes > exchange.limit) throw new Error("body limit");
    return value;
}

export function abortFetch(exchange) {
    if (!exchange.ended) {
        exchange.ended = true;
        exchange.controller.abort();
        if (exchange.reader !== null) void exchange.reader.cancel().catch(() => {});
    }
}
