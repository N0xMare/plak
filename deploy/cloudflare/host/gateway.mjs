const ORIGIN = "http://gateway.invalid";
const POST_PATH = /^\/(?:v[23]\/(?:facts|refresh|relay|admin)|v3\/(?:reserve|attach|cancel))$/u;
const KEY = "plak-gateway-key";
const TRANSMISSION = "plak-gateway-transmission";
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

export function prepareGateway(method, url, fields, body) {
    const path = url.slice(ORIGIN.length);
    const discovery = method === "GET" && path === "/versions";
    if (gateway === undefined || url !== ORIGIN + path
        || !(discovery || (method === "POST" && POST_PATH.test(path)))) {
        throw new Error("invalid gateway request");
    }

    const headers = new Headers();
    for (const [name, value] of fields) {
        const journalProbe = name === "prefer" && value === "wait=0"
            && (path === "/v3/attach" || path === "/v3/cancel");
        if ((name !== KEY && name !== "content-type"
            && !(name === TRANSMISSION && path === "/v3/relay") && !journalProbe) || headers.has(name)) {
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
    return { request, controller, reader: null, ended: false };
}

export async function gatewayHead(exchange) {
    const request = exchange.request;
    if (!request || exchange.ended) throw new Error("gateway exchange closed");
    exchange.request = null;
    const response = await gateway.fetch(request);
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

const STATUS_TIMEOUT_MS = 5000;
const STATUS_BODY_BYTES = 64 * 1024;
const STATUS_ROWS = 64;
const ACCOUNT = /^[a-z][a-z0-9-]{0,31}(?:\/[a-z][a-z0-9-]{0,31})?$/u;
const CODE = /^[a-z][a-z0-9_]{0,63}$/u;
const CREDENTIAL_STATES = new Set(["signed_out", "ready", "refresh_required", "refreshing", "quarantined",
    "login_required", "profile_changed", "written_by_newer_build", "revoked"]);
const CONSENT_STATES = new Set(["current", "required", "inactive"]);

// One bounded JSON call to the gateway with the deployment key.
async function statusCall(binding, key, method, path, body) {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), STATUS_TIMEOUT_MS);
    try {
        const headers = new Headers({ [KEY]: key });
        if (body !== undefined) headers.set("content-type", "application/json");
        const response = await binding.fetch(new Request(ORIGIN + path, {
            method, headers, body: body === undefined ? undefined : JSON.stringify(body),
            redirect: "manual", cache: "no-store", signal: controller.signal,
        }));
        const reader = response.body?.getReader();
        const chunks = [];
        let size = 0;
        for (;;) {
            const { done, value } = reader ? await reader.read() : { done: true };
            if (done) break;
            size += value.byteLength;
            if (size > STATUS_BODY_BYTES) {
                await reader.cancel();
                return { status: response.status, value: null };
            }
            chunks.push(value);
        }
        let value = null;
        try {
            value = JSON.parse(await new Blob(chunks).text());
        } catch { /* Not JSON: only the status is kept. */ }
        return { status: response.status, value };
    } finally {
        clearTimeout(timeout);
    }
}

const refusalCode = value => {
    const code = value?.gateway_error?.code;
    return typeof code === "string" && CODE.test(code) ? code : "refused";
};

// The non-secret view of one status row. Only these enumerated fields leave:
// never identity digests, email, plan, wire identity, key fingerprints or
// environment names, and never anything the gateway adds later.
function accountStatus(row) {
    const facts = row?.facts;
    const account = facts?.account;
    if (typeof account !== "string" || !ACCOUNT.test(account)) return null;
    const status = CREDENTIAL_STATES.has(facts.credential?.status) ? facts.credential.status : "unknown";
    const consent = CONSENT_STATES.has(facts.profile?.consent) ? facts.profile.consent : null;
    const credential = facts.key ? "api_key" : facts.profile ? "subscription" : null;
    return {
        account, provider: account.split("/")[0], credential, status, consent,
        ready: status === "ready" && (credential !== "subscription" || consent === "current"),
    };
}

/**
 * Read-only gateway status for Home: reachability, latency and each
 * custodied account's readiness, as the deployment's caller key sees them.
 * It sends only `GET /versions` and a v3 admin `status` read. Without both
 * the binding and the key it sends nothing.
 * @returns {Promise<{ok: boolean, body: object}>}
 */
export async function readGatewayStatus(binding, key, now = Date.now) {
    if (typeof binding?.fetch !== "function" || typeof key !== "string" || !key) {
        return { ok: false, body: { gateway: "unconfigured" } };
    }
    const started = now();
    let versions;
    try {
        versions = await statusCall(binding, key, "GET", "/versions");
    } catch {
        return { ok: false, body: { gateway: "unreachable" } };
    }
    const latency = Math.max(0, now() - started);
    if (versions.status !== 200) {
        return { ok: false, body: { gateway: "refused", latency_ms: latency, error: refusalCode(versions.value) } };
    }
    const supported = Array.isArray(versions.value?.versions)
        ? versions.value.versions.filter(version => Number.isSafeInteger(version)).slice(0, 8) : [];
    if (!supported.includes(3)) {
        return { ok: false, body: { gateway: "incompatible", latency_ms: latency, versions: supported } };
    }
    const body = { gateway: "reachable", latency_ms: latency, versions: supported, accounts: null };
    let status;
    try {
        status = await statusCall(binding, key, "POST", "/v3/admin", { request: "status", accounts: [] });
    } catch {
        return { ok: false, body: { ...body, gateway: "unreachable" } };
    }
    const reply = status.value;
    if (status.status !== 200) {
        body.accounts_error = refusalCode(reply);
    } else if (reply?.response === "status" && Array.isArray(reply.rows)) {
        body.accounts = reply.rows.slice(0, STATUS_ROWS).map(accountStatus).filter(row => row !== null);
    } else {
        const reason = reply?.response === "refused" ? reply.refusal?.reason : undefined;
        body.accounts_error = typeof reason === "string" && CODE.test(reason) ? reason : "invalid_reply";
    }
    return { ok: true, body };
}
