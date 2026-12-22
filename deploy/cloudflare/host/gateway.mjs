const ORIGIN = "http://gateway.invalid";
const POST_PATH = /^\/(?:v[23]\/(?:facts|refresh|relay|admin)|v3\/(?:reserve|attach|cancel))$/u;
const KEY = "plak-gateway-key";
const TRANSMISSION = "plak-gateway-transmission";
const LABEL = "plak-gateway-label";
const MAX_HEAD_BYTES = 64 * 1024;
const MAX_CHUNK_BYTES = 3 * 1024 * 1024;
let gateway;

// Install once in the Worker isolate from deployment bindings, not request data.
export function installGatewayBinding(binding) {
    if (gateway !== undefined || typeof binding?.fetch !== "function") {
        throw new Error("invalid gateway binding");
    }
    if (new Request(ORIGIN, { cache: "no-store" }).cache !== "no-store") {
        throw new Error("gateway binding requires RequestInit.cache support");
    }
    gateway = binding;
}

export function prepareGateway(method, url, fields, body, binding = gateway) {
    const path = url.slice(ORIGIN.length);
    const discovery = method === "GET" && path === "/versions";
    if (binding === undefined || url !== ORIGIN + path
        || !(discovery || (method === "POST" && POST_PATH.test(path)))) {
        throw new Error("invalid gateway request");
    }

    const headers = new Headers();
    for (const [name, value] of fields) {
        const journalProbe = name === "prefer" && value === "wait=0"
            && (path === "/v3/attach" || path === "/v3/cancel");
        if ((name !== KEY && name !== "content-type"
            && !(name === TRANSMISSION && path === "/v3/relay") && !(name === LABEL && path.endsWith("/relay"))
            && !journalProbe) || headers.has(name)) {
            throw new Error("invalid gateway header");
        }
        headers.set(name, value);
    }
    if (!headers.get(KEY) || (discovery && body.length !== 0)) {
        throw new Error("invalid gateway request");
    }

    const controller = new AbortController();
    const request = new Request(ORIGIN + path, {
        method,
        headers,
        body: discovery ? undefined : body.slice(),
        redirect: "manual",
        cache: "no-store",
        signal: controller.signal,
    });
    if (request.url !== url) throw new Error("invalid gateway request");
    return { binding, request, controller, reader: null, ended: false };
}

export async function gatewayHead(exchange) {
    const request = exchange.request;
    if (!request || exchange.ended) throw new Error("gateway exchange closed");
    exchange.request = null;
    const response = await exchange.binding.fetch(request);
    if (exchange.ended || response.redirected) {
        await response.body?.cancel();
        throw new Error("gateway exchange refused");
    }
    exchange.reader = response.body?.getReader() ?? null;
    const headers = [];
    let size = 0;
    for (const [name, value] of response.headers) {
        size += name.length + value.length + 4;
        if (headers.length === 32 || size > MAX_HEAD_BYTES) {
            throw new Error("gateway response headers exceed their bound");
        }
        headers.push([name, value]);
    }
    return [response.status, headers];
}

export async function gatewayChunk(exchange) {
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
    if (value.byteLength > MAX_CHUNK_BYTES) {
        throw new Error("gateway response chunk exceeds its bound");
    }
    return value;
}

export function abortGateway(exchange) {
    if (exchange.ended) return;
    exchange.ended = true;
    exchange.controller.abort();
    const reader = exchange.reader;
    exchange.reader = null;
    if (reader) void reader.cancel().catch(() => {}).finally(() => reader.releaseLock());
}

// Load the generated module only for readiness reads. The standalone VPC
// bridge can also run without a Worker or a wasm bundle.
async function reads() {
    const api = await import("./plakd_cloudflare.js");
    const { default: module } = await import("./plakd_cloudflare_bg.wasm");
    api.initSync({ module });
    return api;
}

function readKey(binding, key) {
    return typeof binding?.fetch === "function" && typeof key === "string" ? key : "";
}

export async function readGatewayAccounts(binding, key, now = Date.now) {
    return JSON.parse(await (await reads()).read_gateway_accounts(binding, readKey(binding, key), now));
}

export async function readGatewayStatus(binding, key, now = Date.now, options = {}) {
    return JSON.parse(await (await reads()).read_gateway_status(
        binding, readKey(binding, key), now, Boolean(options?.refreshDue),
    ));
}

export async function readGatewayAccount(binding, key, account, options = {}) {
    return JSON.parse(await (await reads()).read_gateway_account(
        binding, readKey(binding, key), typeof account === "string" ? account : "", Boolean(options?.refreshDue),
    ));
}
