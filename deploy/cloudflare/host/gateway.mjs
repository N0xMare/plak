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
const REFRESH_TIMEOUT_MS = 15000;
const STATUS_BODY_BYTES = 64 * 1024;
const STATUS_ROWS = 64;
const ACCOUNT = /^[a-z][a-z0-9-]{0,31}(?:\/[a-z][a-z0-9-]{0,31})?$/u;
const CODE = /^[a-z][a-z0-9_]{0,63}$/u;
const CREDENTIAL_STATES = new Set(["signed_out", "ready", "refresh_required", "refreshing", "quarantined",
    "login_required", "profile_changed", "written_by_newer_build", "revoked"]);
const CONSENT_STATES = new Set(["current", "required", "inactive"]);
const NEEDS_REFRESH = new Set(["refresh-required", "refresh_required"]);

// One bounded JSON call to the gateway with the deployment key.
async function statusCall(binding, key, method, path, body, timeoutMs = STATUS_TIMEOUT_MS) {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), timeoutMs);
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

const EMAIL_TEXT = /^[^\x00-\x1f\x7f]{1,320}$/u;
const PLAN_TEXT = /^[^\x00-\x1f\x7f]{1,64}$/u;
const presentation = (value, pattern) =>
    typeof value === "string" && pattern.test(value.trim()) ? value.trim() : null;

// The non-secret view of one status row. Only these enumerated fields leave,
// with the signed-in email and plan as bounded presentation text: never
// identity digests, wire identity, key fingerprints or environment names, and
// never anything the gateway adds later.
function accountStatus(row) {
    const facts = row?.facts;
    const account = facts?.account;
    if (typeof account !== "string" || !ACCOUNT.test(account)) return null;
    const status = CREDENTIAL_STATES.has(facts.credential?.status) ? facts.credential.status : "unknown";
    const consent = CONSENT_STATES.has(facts.profile?.consent) ? facts.profile.consent : null;
    // Real plakd-gateway emits `key: Some(...)` for API-key accounts and `key: None, profile: None`
    // for subscription accounts (`claude`, `codex`, `grok`). Treat any non-key account with a known
    // credential status as a subscription so live allowance meters are requested in production.
    const credential = facts.key
        ? "api_key"
        : facts.profile || status !== "unknown"
            ? "subscription"
            : null;
    return {
        account, provider: account.split("/")[0], credential, status, consent,
        ready: status === "ready" && (consent === null || consent === "current"),
        email: presentation(facts.identity?.email, EMAIL_TEXT),
        plan: presentation(facts.identity?.plan, PLAN_TEXT),
    };
}

const ALLOWANCE_ACCOUNTS = 16;
const ALLOWANCE_METERS = 16;
const ALLOWANCE_BALANCES = 8;
const ALLOWANCE_AMOUNTS = 8;
const SAFE_TEXT = /^[^\x00-\x1f\x7f]{1,128}$/u;
const UNAVAILABLE_CODE = /^[a-z][a-z0-9_-]{0,63}$/u;

const boundedText = value =>
    typeof value === "string" && SAFE_TEXT.test(value.trim()) ? value.trim() : null;
const nonNegNumber = value =>
    typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : null;
const pctInt = value =>
    typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && value <= 100 ? value : null;
const unixMs = value =>
    typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : null;
const unavailableCode = value =>
    typeof value === "string" && UNAVAILABLE_CODE.test(value) ? value : null;

// Strictly enumerated, non-secret projection of a subscription VerticalUsageView.
// Never copies account_email, plan_label, repair URLs, or unknown keys.
function sanitizeSubscriptionAllowance(observedAt, view, unavailable) {
    const out = { kind: "meters", observed_at: unixMs(observedAt), meters: [], balances: [], unavailable };
    if (!view || typeof view !== "object" || Array.isArray(view)) return out;
    const state = view.state;
    const rawMeters = Array.isArray(state?.ready?.meters) ? state.ready.meters : [];
    for (const meter of rawMeters.slice(0, ALLOWANCE_METERS)) {
        if (!meter || typeof meter !== "object") continue;
        const label = boundedText(meter.label);
        if (!label) continue;
        const group = boundedText(meter.group);
        const resets_at = boundedText(meter.resets_at);
        const reading = meter.reading;
        let percent_used = null;
        let percent_left = null;
        let exact_percent = null;
        let amounts = null;
        if (reading && typeof reading === "object") {
            if (reading.percent && typeof reading.percent === "object") {
                percent_used = pctInt(reading.percent.floored_percent);
                percent_left = pctInt(reading.percent.percent_left);
                if (percent_left === null && percent_used !== null) percent_left = 100 - percent_used;
                exact_percent = boundedText(reading.percent.exact_percent);
            } else if (Array.isArray(reading.amounts?.entries)) {
                const pairs = [];
                for (const entry of reading.amounts.entries.slice(0, ALLOWANCE_AMOUNTS)) {
                    const k = boundedText(entry?.label);
                    const v = boundedText(entry?.value);
                    if (k && v) pairs.push({ label: k, value: v });
                }
                if (pairs.length) amounts = pairs;
            }
        }
        out.meters.push({ label, group, percent_used, percent_left, exact_percent, amounts, resets_at });
    }
    const rawBalances = Array.isArray(view.balances) ? view.balances : [];
    for (const bal of rawBalances.slice(0, ALLOWANCE_BALANCES)) {
        const label = boundedText(bal?.label);
        const value = boundedText(bal?.value);
        if (label && value) out.balances.push({ label, value });
    }
    if (!out.meters.length && !out.balances.length && !out.unavailable) {
        const reason = boundedText(state?.unavailable?.reason);
        if (reason) out.unavailable = "unavailable";
    }
    return out;
}

// Strictly enumerated, non-secret projection of OpenRouter key usage.
function sanitizeOpenRouterAllowance(observedAt, view, unavailable) {
    const v = view && typeof view === "object" && !Array.isArray(view) ? view : {};
    return {
        kind: "openrouter",
        observed_at: unixMs(observedAt),
        limit_usd: nonNegNumber(v.limit),
        remaining_usd: nonNegNumber(v.limit_remaining),
        limit_reset: boundedText(v.limit_reset),
        usage_usd: nonNegNumber(v.usage),
        usage_daily_usd: nonNegNumber(v.usage_daily),
        usage_weekly_usd: nonNegNumber(v.usage_weekly),
        usage_monthly_usd: nonNegNumber(v.usage_monthly),
        is_free_tier: typeof v.is_free_tier === "boolean" ? v.is_free_tier : null,
        unavailable,
    };
}

// The sanitized allowance plus the view's signed-in email and plan, which
// fill only an account row that status left without them.
async function readAccountAllowance(binding, key, row) {
    const isOpenRouter = row.provider === "openrouter";
    if (!row.ready || (!isOpenRouter && row.credential !== "subscription")) return { allowance: null };
    const failed = unavailable => ({
        allowance: { kind: isOpenRouter ? "openrouter" : "meters", observed_at: null, unavailable },
    });
    let reply;
    try {
        reply = await statusCall(binding, key, "POST", "/v3/admin", {
            request: "allowance",
            account: row.account,
        });
    } catch {
        return failed("unreachable");
    }
    if (reply.status !== 200 || reply.value?.response !== "allowance") {
        return failed(reply.value?.response === "refused"
            ? unavailableCode(reply.value?.refusal?.reason) ?? "refused"
            : refusalCode(reply.value));
    }
    const observedAt = reply.value.observed_at_unix_ms ?? null;
    const unavail = unavailableCode(reply.value.unavailable);
    const view = reply.value.view;
    if (isOpenRouter) return { allowance: sanitizeOpenRouterAllowance(observedAt, view, unavail) };
    return {
        allowance: sanitizeSubscriptionAllowance(observedAt, view, unavail),
        email: presentation(view?.account_email, EMAIL_TEXT),
        plan: presentation(view?.plan_label, PLAN_TEXT),
    };
}

async function refreshAccountIfDue(binding, key, account) {
    let factsReply;
    try {
        factsReply = await statusCall(binding, key, "POST", "/v3/facts", { accounts: [account] });
    } catch {
        return null;
    }
    if (factsReply.status !== 200 || !Array.isArray(factsReply.value?.facts)) return null;
    const facts = factsReply.value.facts.find(row => row?.account === account);
    const accountBinding = facts?.identity?.account_binding;
    const generation = facts?.credential?.generation;
    if (typeof accountBinding !== "string" || !accountBinding
        || typeof generation !== "number" || !Number.isSafeInteger(generation) || generation < 0) {
        return null;
    }
    let refreshed;
    try {
        refreshed = await statusCall(binding, key, "POST", "/v3/refresh", {
            account,
            mode: {
                mode: "if_due",
                expected: { account_binding: accountBinding, generation },
            },
        }, REFRESH_TIMEOUT_MS);
    } catch {
        return null;
    }
    if (refreshed.status !== 200 || refreshed.value?.facts?.account !== account) return null;
    return refreshed.value.facts;
}

// Refreshed facts may omit what the status row or the allowance view named.
const withIdentity = (current, row, read) => ({
    ...current,
    email: current.email ?? row.email ?? read?.email ?? null,
    plan: current.plan ?? row.plan ?? read?.plan ?? null,
});

// One v3 admin `status` read: every account the key may relay when `accounts`
// is empty, else exactly the named ones. Throws when the gateway is unreachable.
async function statusRows(binding, key, accounts) {
    const status = await statusCall(binding, key, "POST", "/v3/admin", { request: "status", accounts });
    const reply = status.value;
    if (status.status !== 200) return { error: refusalCode(reply) };
    if (reply?.response === "status" && Array.isArray(reply.rows)) {
        return { rows: reply.rows.slice(0, STATUS_ROWS).map(accountStatus).filter(row => row !== null) };
    }
    const reason = reply?.response === "refused" ? reply.refusal?.reason : undefined;
    return { error: typeof reason === "string" && CODE.test(reason) ? reason : "invalid_reply" };
}

const currentSubscription = row =>
    row.credential === "subscription" && (row.consent === null || row.consent === "current");
const dueBeforeRead = (row, refreshDue) =>
    refreshDue && currentSubscription(row) && row.status === "refresh_required";
// Whether a row has a live view to read: a ready subscription or OpenRouter
// key, or on an explicit refresh a subscription whose token is due.
const hasLiveView = (row, refreshDue) =>
    (row.ready && (row.credential === "subscription" || row.provider === "openrouter"))
    || dueBeforeRead(row, refreshDue);

async function settledAllowance(binding, key, row) {
    const read = await readAccountAllowance(binding, key, row);
    if (read.allowance?.unavailable !== "busy") return read;
    await new Promise(resolve => setTimeout(resolve, 250));
    return readAccountAllowance(binding, key, row);
}

// One row with its live allowance. With `refreshDue`, a subscription whose
// token is due, or whose allowance reports `refresh-required`, runs the fenced
// `if_due` refresh first and is read again.
async function liveAccount(binding, key, row, refreshDue) {
    const due = dueBeforeRead(row, refreshDue);
    let current = row;
    if (due) {
        const facts = await refreshAccountIfDue(binding, key, current.account);
        if (facts) current = accountStatus({ facts }) ?? current;
        if (!current.ready) return withIdentity(current, row);
    }
    let read = due ? await settledAllowance(binding, key, current)
        : await readAccountAllowance(binding, key, current);
    if (refreshDue && currentSubscription(row) && !due && NEEDS_REFRESH.has(read.allowance?.unavailable)) {
        const facts = await refreshAccountIfDue(binding, key, current.account);
        if (facts) {
            current = accountStatus({ facts }) ?? current;
            read = await settledAllowance(binding, key, current);
        }
    }
    const shown = withIdentity(current, row, read);
    return read.allowance ? { ...shown, allowance: read.allowance } : shown;
}

const configured = (binding, key) => typeof binding?.fetch === "function" && typeof key === "string" && !!key;

/**
 * The fast account list for Home: reachability, latency, versions and each
 * custodied account's readiness from `GET /versions` and one v3 admin
 * `status` read. It reads no allowance and refreshes nothing, so no provider
 * can delay it. Without both the binding and the key it sends nothing.
 * @returns {Promise<{ok: boolean, body: object}>}
 */
export async function readGatewayAccounts(binding, key, now = Date.now) {
    if (!configured(binding, key)) return { ok: false, body: { gateway: "unconfigured" } };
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
    let read;
    try {
        read = await statusRows(binding, key, []);
    } catch {
        return { ok: false, body: { ...body, gateway: "unreachable" } };
    }
    if (read.error === undefined) body.accounts = read.rows;
    else body.accounts_error = read.error;
    return { ok: true, body };
}

/**
 * Gateway status for Home: reachability, latency, each custodied account's
 * readiness, and live provider allowance meters/limits where supported.
 * By default (`refreshDue: false`), sends only read-only `GET /versions` and
 * v3 admin `status` / `allowance` reads. When `options.refreshDue` is true
 * (explicit user Refresh), subscription accounts whose token is due or whose
 * allowance reports `refresh-required` run a fenced `POST /v3/refresh`
 * (`mode: "if_due"`) and re-read their allowance.
 * Without both the binding and the key it sends nothing.
 * @returns {Promise<{ok: boolean, body: object}>}
 */
export async function readGatewayStatus(binding, key, now = Date.now, options = {}) {
    const refreshDue = Boolean(options?.refreshDue);
    const read = await readGatewayAccounts(binding, key, now);
    if (!read.ok || read.body.accounts === null) return read;
    let budget = ALLOWANCE_ACCOUNTS;
    read.body.accounts = await Promise.all(read.body.accounts.map(row => {
        if (budget <= 0 || !hasLiveView(row, refreshDue)) return row;
        budget--;
        return liveAccount(binding, key, row, refreshDue);
    }));
    return read;
}

/**
 * One account's status row with its live allowance, from one v3 admin
 * `status` read naming only that account and its own `allowance` read. With
 * `options.refreshDue` it also runs that account's fenced `if_due` refresh
 * when due. No other account is read, so none can delay this one.
 * `status` is 200 with `{account}`, 404 `{error: "unknown_account"}` when the
 * gateway knows no such account or this key may not relay it, or 503 with the
 * degraded `{gateway}` answer and, from a reachable gateway, its `error` code.
 * @returns {Promise<{status: 200 | 404 | 503, body: object}>}
 */
export async function readGatewayAccount(binding, key, account, options = {}) {
    const refreshDue = Boolean(options?.refreshDue);
    if (!configured(binding, key)) return { status: 503, body: { gateway: "unconfigured" } };
    const unknown = { status: 404, body: { error: "unknown_account" } };
    if (typeof account !== "string" || !ACCOUNT.test(account)) return unknown;
    let read;
    try {
        read = await statusRows(binding, key, [account]);
    } catch {
        return { status: 503, body: { gateway: "unreachable" } };
    }
    // The gateway refuses a name that is no account as the wrong class, and
    // an account outside this key's scopes as a scope denial.
    if (read.error === "wrong_account_class" || read.error === "scope_denied") return unknown;
    if (read.error !== undefined) return { status: 503, body: { gateway: "reachable", error: read.error } };
    const row = read.rows.find(row => row.account === account);
    if (!row) return unknown;
    return {
        status: 200,
        body: { account: hasLiveView(row, refreshDue) ? await liveAccount(binding, key, row, refreshDue) : row },
    };
}
